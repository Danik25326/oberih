//! Windows: запуск програми в AppContainer (опційно: `--os-sandbox=appcontainer`).
//!
//! AppContainer — єдиний спосіб, яким Windows справді закриває файли й мережу для звичайного
//! процесу, але його можна задати лише ПРИ СТВОРЕННІ процесу. Тому `enforce()` перезапускає сам
//! `oberih` дитиною в контейнері (з тими самими аргументами, але `--os-sandbox=auto`, щоб у дитини
//! додався Job Object), чекає й повторює її код виходу.
//!
//! Як це влаштовано (і чого це коштує):
//!  * на кожен запуск — унікальний профіль AppContainer (`oberih.sandbox.<pid>.<час>`), який
//!    видаляється наприкінці; його SID не має доступу ні до чого, окрім «ALL APPLICATION PACKAGES»
//!    (системні теки);
//!  * копія `oberih.exe` у приватній staging-теці (щоб не чіпати ACL теки зі справжнім exe);
//!  * ТИМЧАСОВІ ACE для SID контейнера: читання теки програми (або поточної теки), теки пакетів
//!    маніфесту, `--allow-read`; зміна — `--allow-write`. Наприкінці ACE знімаються. Якщо процес-
//!    батько вбито, ACE лишаються, але вказують на SID профілю, якого вже ніхто не використає;
//!  * мережа: з `--allow-net` контейнер отримує capability `internetClient`; без нього — жодної.
//!    Loopback (127.0.0.1) AppContainer не бачить без окремого винятку, тож локальні сервери й
//!    клієнти в цьому режимі не працюють — це обмеження Windows, а не Oberih.
//!
//! Режим НЕ типовий: будь-яка помилка налаштування — це помилка запуску (код 2), а не мовчазне
//! послаблення.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::os_sandbox::{child_args, quote_arg, OsPolicy};

type Handle = *mut c_void;
type Psid = *mut c_void;

#[repr(C)]
struct SidAndAttributes { sid: Psid, attributes: u32 }

#[repr(C)]
struct SecurityCapabilities { app_container_sid: Psid, capabilities: *mut SidAndAttributes, capability_count: u32, reserved: u32 }

#[repr(C)]
struct TrusteeW { multiple_trustee: *mut TrusteeW, multiple_trustee_operation: u32, trustee_form: u32, trustee_type: u32, name: *mut u16 }

#[repr(C)]
struct ExplicitAccessW { permissions: u32, mode: u32, inheritance: u32, trustee: TrusteeW }

#[repr(C)]
struct StartupInfoW {
    cb: u32, reserved: *mut u16, desktop: *mut u16, title: *mut u16,
    x: u32, y: u32, x_size: u32, y_size: u32, x_chars: u32, y_chars: u32, fill_attribute: u32,
    flags: u32, show_window: u16, cb_reserved2: u16, reserved2: *mut u8,
    std_input: Handle, std_output: Handle, std_error: Handle,
}

#[repr(C)]
struct StartupInfoExW { startup_info: StartupInfoW, attribute_list: *mut c_void }

#[repr(C)]
struct ProcessInformation { process: Handle, thread: Handle, process_id: u32, thread_id: u32 }

#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(which: u32) -> Handle;
    fn SetHandleInformation(h: Handle, mask: u32, flags: u32) -> i32;
    fn InitializeProcThreadAttributeList(list: *mut c_void, count: u32, flags: u32, size: *mut usize) -> i32;
    fn UpdateProcThreadAttribute(list: *mut c_void, flags: u32, attribute: usize, value: *mut c_void, size: usize, previous: *mut c_void, return_size: *mut usize) -> i32;
    fn DeleteProcThreadAttributeList(list: *mut c_void);
    fn CreateProcessW(app: *const u16, cmdline: *mut u16, pattrs: *mut c_void, tattrs: *mut c_void, inherit: i32, flags: u32,
                      env: *mut c_void, cwd: *const u16, si: *mut StartupInfoExW, pi: *mut ProcessInformation) -> i32;
    fn WaitForSingleObject(h: Handle, ms: u32) -> u32;
    fn GetExitCodeProcess(h: Handle, code: *mut u32) -> i32;
    fn CloseHandle(h: Handle) -> i32;
    fn LocalFree(h: *mut c_void) -> *mut c_void;
    fn GetLastError() -> u32;
}

#[link(name = "advapi32")]
extern "system" {
    fn GetNamedSecurityInfoW(name: *const u16, object_type: u32, info: u32, owner: *mut Psid, group: *mut Psid,
                             dacl: *mut *mut c_void, sacl: *mut *mut c_void, sd: *mut *mut c_void) -> u32;
    fn SetEntriesInAclW(count: u32, entries: *mut ExplicitAccessW, old_acl: *mut c_void, new_acl: *mut *mut c_void) -> u32;
    fn SetNamedSecurityInfoW(name: *mut u16, object_type: u32, info: u32, owner: Psid, group: Psid, dacl: *mut c_void, sacl: *mut c_void) -> u32;
    fn ConvertStringSidToSidW(s: *const u16, sid: *mut Psid) -> i32;
}

#[link(name = "userenv")]
extern "system" {
    fn CreateAppContainerProfile(name: *const u16, display: *const u16, description: *const u16,
                                 caps: *mut SidAndAttributes, cap_count: u32, sid: *mut Psid) -> i32;
    fn DeleteAppContainerProfile(name: *const u16) -> i32;
}

const STD_INPUT_HANDLE: u32 = -10i32 as u32;
const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const STD_ERROR_HANDLE: u32 = -12i32 as u32;
const HANDLE_FLAG_INHERIT: u32 = 1;
const STARTF_USESTDHANDLES: u32 = 0x100;
const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
const PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES: usize = 0x0002_0009;
const SE_FILE_OBJECT: u32 = 1;
const DACL_SECURITY_INFORMATION: u32 = 4;
const GRANT_ACCESS: u32 = 1;
const REVOKE_ACCESS: u32 = 4;
const TRUSTEE_IS_SID: u32 = 0;
const SE_GROUP_ENABLED: u32 = 4;
const INFINITE: u32 = 0xFFFF_FFFF;
/// FILE_GENERIC_READ | FILE_GENERIC_EXECUTE
const MASK_READ: u32 = 0x0012_00A9;
/// FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE
const MASK_MODIFY: u32 = 0x0013_01BF;
/// FILE_ALL_ACCESS
const MASK_FULL: u32 = 0x001F_01FF;
const INHERIT_TREE: u32 = 3; // OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
const ERROR_ALREADY_EXISTS_HR: i32 = 0x8007_00B7u32 as i32;

fn wide(s: &std::ffi::OsStr) -> Vec<u16> { s.encode_wide().chain(std::iter::once(0)).collect() }
fn wide_str(s: &str) -> Vec<u16> { wide(std::ffi::OsStr::new(s)) }

/// Додає/знімає ACE для SID контейнера на файлі чи теці (зі збереженням решти DACL).
fn edit_ace(path: &Path, sid: Psid, mask: u32, inherit: u32, mode: u32) -> Result<(), String> {
    let mut wpath = wide(path.as_os_str());
    unsafe {
        let mut dacl: *mut c_void = std::ptr::null_mut();
        let mut sd: *mut c_void = std::ptr::null_mut();
        let rc = GetNamedSecurityInfoW(wpath.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, std::ptr::null_mut(), std::ptr::null_mut(), &mut dacl, std::ptr::null_mut(), &mut sd);
        if rc != 0 { return Err(format!("GetNamedSecurityInfoW({}): помилка {}", path.display(), rc)); }
        let mut ea = ExplicitAccessW {
            permissions: mask, mode, inheritance: inherit,
            trustee: TrusteeW { multiple_trustee: std::ptr::null_mut(), multiple_trustee_operation: 0, trustee_form: TRUSTEE_IS_SID, trustee_type: 0, name: sid as *mut u16 },
        };
        let mut new_dacl: *mut c_void = std::ptr::null_mut();
        let rc = SetEntriesInAclW(1, &mut ea, dacl, &mut new_dacl);
        if rc != 0 { LocalFree(sd); return Err(format!("SetEntriesInAclW({}): помилка {}", path.display(), rc)); }
        let rc = SetNamedSecurityInfoW(wpath.as_mut_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, std::ptr::null_mut(), std::ptr::null_mut(), new_dacl, std::ptr::null_mut());
        LocalFree(new_dacl);
        LocalFree(sd);
        if rc != 0 { return Err(format!("SetNamedSecurityInfoW({}): помилка {}", path.display(), rc)); }
    }
    Ok(())
}

/// Усе, що треба прибрати наприкінці: тимчасові ACE, staging-тека, профіль.
struct Cleanup { sid: Psid, granted: Vec<PathBuf>, staging: Option<PathBuf>, profile: Vec<u16> }

impl Drop for Cleanup {
    fn drop(&mut self) {
        for p in self.granted.iter().rev() { let _ = edit_ace(p, self.sid, 0, 0, REVOKE_ACCESS); }
        if let Some(s) = &self.staging { let _ = std::fs::remove_dir_all(s); }
        unsafe { DeleteAppContainerProfile(self.profile.as_ptr()); }
    }
}

/// Теку програми для читання: перший не-прапорцевий аргумент після `run`, якщо це існуючий файл/тека.
fn program_dir(args: &[String]) -> Option<PathBuf> {
    if args.first().map(String::as_str) != Some("run") { return None; }
    let a = args.iter().skip(1).find(|a| !a.starts_with("--"))?;
    let p = std::fs::canonicalize(a).ok()?;
    if p.is_dir() { Some(p) } else { p.parent().map(Path::to_path_buf) }
}

fn is_safe_to_grant(p: &Path) -> bool { p.parent().is_some() } // не корінь диска

/// Запускає `oberih` у AppContainer і повертає код виходу дитини.
pub fn relaunch(policy: &OsPolicy, package_roots: &[PathBuf]) -> Result<i32, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;
    let args: Vec<String> = std::env::args().skip(1).collect();

    // профіль
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let name = wide_str(&format!("oberih.sandbox.{}.{}", std::process::id(), nanos));
    let display = wide_str("Oberih sandbox");
    let mut sid: Psid = std::ptr::null_mut();
    let hr = unsafe { CreateAppContainerProfile(name.as_ptr(), display.as_ptr(), display.as_ptr(), std::ptr::null_mut(), 0, &mut sid) };
    if hr != 0 || sid.is_null() {
        return Err(if hr == ERROR_ALREADY_EXISTS_HR { "профіль AppContainer уже існує".to_string() } else { format!("CreateAppContainerProfile: HRESULT 0x{:08X}", hr as u32) });
    }
    let mut cleanup = Cleanup { sid, granted: Vec::new(), staging: None, profile: name };

    // staging: приватна тека з копією exe; контейнеру — повний доступ лише сюди
    let staging = std::env::temp_dir().join(format!("oberih-appc-{}-{}", std::process::id(), nanos));
    std::fs::create_dir_all(&staging).map_err(|e| format!("staging {}: {}", staging.display(), e))?;
    cleanup.staging = Some(staging.clone());
    edit_ace(&staging, sid, MASK_FULL, INHERIT_TREE, GRANT_ACCESS)?;
    let child_exe = staging.join("oberih.exe");
    std::fs::copy(&exe, &child_exe).map_err(|e| format!("копія {} -> {}: {}", exe.display(), child_exe.display(), e))?;

    // тимчасові права: що саме дозволено
    let mut grant = |p: &Path, mask: u32| -> Result<(), String> {
        if !p.exists() { return Ok(()); }
        if !is_safe_to_grant(p) { return Err(format!("відмовляюсь видавати доступ до кореня диска: {}", p.display())); }
        let inherit = if p.is_dir() { INHERIT_TREE } else { 0 };
        edit_ace(p, sid, mask, inherit, GRANT_ACCESS)?;
        cleanup.granted.push(p.to_path_buf());
        Ok(())
    };
    match program_dir(&args) {
        Some(d) => grant(&d, MASK_READ)?,
        None if args.first().map(String::as_str) == Some("run") => {
            if let Ok(cwd) = std::env::current_dir() { grant(&cwd, MASK_READ)?; }
        }
        None => {}
    }
    for r in package_roots { grant(r, MASK_READ)?; }
    if !policy.read_all { for r in &policy.read { grant(r, MASK_READ)?; } }
    if !policy.write_all { for w in &policy.write { grant(w, MASK_MODIFY)?; } }
    // ---- (read_all/write_all означають «усе», чого AppContainer не вміє: лишаємо лише явні теки)

    // capabilities: мережа
    let mut net_sid: Psid = std::ptr::null_mut();
    let mut caps: Vec<SidAndAttributes> = Vec::new();
    if policy.net {
        let s = wide_str("S-1-15-3-1"); // internetClient
        if unsafe { ConvertStringSidToSidW(s.as_ptr(), &mut net_sid) } == 0 { return Err(format!("ConvertStringSidToSidW: помилка {}", unsafe { GetLastError() })); }
        caps.push(SidAndAttributes { sid: net_sid, attributes: SE_GROUP_ENABLED });
    }
    let mut sc = SecurityCapabilities {
        app_container_sid: sid,
        capabilities: if caps.is_empty() { std::ptr::null_mut() } else { caps.as_mut_ptr() },
        capability_count: caps.len() as u32,
        reserved: 0,
    };

    // атрибути процесу
    let mut size: usize = 0;
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size); }
    let mut attr_buf = vec![0u8; size.max(1)];
    let attr_list = attr_buf.as_mut_ptr() as *mut c_void;
    if unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &mut size) } == 0 {
        return Err(format!("InitializeProcThreadAttributeList: помилка {}", unsafe { GetLastError() }));
    }
    let upd = unsafe { UpdateProcThreadAttribute(attr_list, 0, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &mut sc as *mut _ as *mut c_void,
                                                 std::mem::size_of::<SecurityCapabilities>(), std::ptr::null_mut(), std::ptr::null_mut()) };
    if upd == 0 { let e = unsafe { GetLastError() }; unsafe { DeleteProcThreadAttributeList(attr_list); } return Err(format!("UpdateProcThreadAttribute: помилка {}", e)); }

    // стандартні дескриптори батька успадковуються дитиною
    let (hin, hout, herr) = unsafe { (GetStdHandle(STD_INPUT_HANDLE), GetStdHandle(STD_OUTPUT_HANDLE), GetStdHandle(STD_ERROR_HANDLE)) };
    for h in [hin, hout, herr] {
        if !h.is_null() && h as isize != -1 { unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT); } }
    }
    let mut si: StartupInfoExW = unsafe { std::mem::zeroed() };
    si.startup_info.cb = std::mem::size_of::<StartupInfoExW>() as u32;
    si.startup_info.flags = STARTF_USESTDHANDLES;
    si.startup_info.std_input = hin; si.startup_info.std_output = hout; si.startup_info.std_error = herr;
    si.attribute_list = attr_list;

    let cmdline_text = std::iter::once(quote_arg(&child_exe.to_string_lossy())).chain(child_args(&args).iter().map(|a| quote_arg(a))).collect::<Vec<_>>().join(" ");
    let cwd = std::env::current_dir().ok();

    let try_start = |cwd: Option<&Path>, si: &mut StartupInfoExW| -> Result<ProcessInformation, u32> {
        let mut cmd = wide_str(&cmdline_text);
        let wcwd = cwd.map(|c| wide(c.as_os_str()));
        let mut pi: ProcessInformation = unsafe { std::mem::zeroed() };
        let ok = unsafe { CreateProcessW(std::ptr::null(), cmd.as_mut_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), 1, EXTENDED_STARTUPINFO_PRESENT,
                                         std::ptr::null_mut(), wcwd.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()), si, &mut pi) };
        if ok == 0 { Err(unsafe { GetLastError() }) } else { Ok(pi) }
    };
    // Поточна тека батька може бути недоступна контейнеру — тоді стартуємо зі staging.
    let started = match try_start(cwd.as_deref(), &mut si) {
        Ok(pi) => Ok(pi),
        Err(_) => try_start(Some(&staging), &mut si),
    };
    unsafe { DeleteProcThreadAttributeList(attr_list); }
    if !net_sid.is_null() { unsafe { LocalFree(net_sid); } }
    let pi = started.map_err(|e| format!("CreateProcessW у AppContainer: помилка {}", e))?;

    let code = unsafe {
        WaitForSingleObject(pi.process, INFINITE);
        let mut c: u32 = 1;
        GetExitCodeProcess(pi.process, &mut c);
        CloseHandle(pi.thread);
        CloseHandle(pi.process);
        c
    };
    drop(cleanup);
    Ok(code as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_struct_layouts_match_the_sdk() {
        let w = std::mem::size_of::<usize>();
        assert_eq!(std::mem::size_of::<TrusteeW>(), if w == 8 { 32 } else { 20 });
        assert_eq!(std::mem::size_of::<ExplicitAccessW>(), if w == 8 { 48 } else { 32 });
        assert_eq!(std::mem::size_of::<StartupInfoW>(), if w == 8 { 104 } else { 68 });
        assert_eq!(std::mem::size_of::<StartupInfoExW>(), if w == 8 { 112 } else { 72 });
        assert_eq!(std::mem::size_of::<ProcessInformation>(), if w == 8 { 24 } else { 16 });
        assert_eq!(std::mem::size_of::<SecurityCapabilities>(), if w == 8 { 24 } else { 16 });
        assert_eq!(std::mem::size_of::<SidAndAttributes>(), if w == 8 { 16 } else { 8 });
    }
}
