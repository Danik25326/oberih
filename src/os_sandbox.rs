//! Ізоляція на рівні ОС: другий, незалежний від мови шар поверх `sandbox.rs`.
//! Linux — Landlock + seccomp (найповніше); macOS — Seatbelt; Windows — Job Object (див. кінець файлу).
//!
//! Мовна пісочниця (`sandbox.rs`) перевіряє виклики вбудованих функцій. Вона не захищає від
//! помилки в самій VM чи стандартній бібліотеці: один пропущений шлях — і програма читає чужий
//! файл. Тому після завантаження й компіляції програми, ПЕРЕД її виконанням, процес сам себе
//! замикає засобами ядра, і це вже не залежить від коректності інтерпретатора:
//!
//!   * `PR_SET_NO_NEW_PRIVS` — жодного підвищення привілеїв (setuid-бінарники тощо);
//!   * **Landlock** — файлова система: читання/запис лише там, куди дозволено прапорцями
//!     (`--allow-read`, `--allow-write`) плюс мінімум системних тек для рантайму; без
//!     `--allow-net` ядро забороняє будь-який TCP `bind`/`connect` (потрібне ядро ≥ 6.7);
//!   * **seccomp-bpf** — заборона небезпечних системних викликів: `execve*`/`fork`
//!     (жодних дочірніх процесів), `ptrace`, `mount`, `bpf`, `io_uring`, `unshare`/`setns`,
//!     завантаження модулів ядра, зміна годинника тощо; сокети — лише дозволених сімейств
//!     (без `--allow-net` — лише `AF_UNIX`);
//!   * `PR_SET_DUMPABLE=0` і `RLIMIT_CORE=0` — без дампів пам'яті.
//!
//! Застосовується до потоку, що викликає `apply`, і до всіх потоків, створених ПІСЛЯ нього
//! (VM працює саме в таких). Вартовий (`--timeout`/`--max-memory`) запущений раніше й лишається
//! вільним — йому потрібно читати `/proc` і завершувати процес.
//!
//! macOS: профіль Seatbelt (`sandbox_init`, діє на весь процес): читання лише системних тек і
//! дозволених прапорцями, запис лише в дозволені теки, без `--allow-net` — жодної мережі, без
//! запуску процесів. Windows: Job Object з `ActiveProcessLimit = 1` (дочірні процеси неможливі) і
//! обмеженнями UI; файлів і мережі на Windows ядро для звичайного процесу не обмежує — лише мовний шар.
//!
//! ЧЕСНІ МЕЖІ. Landlock не вміє фільтрувати мережу за ім'ям хоста (лише за портом), тож за
//! `--allow-net=хост` відбір хостів лишається на мовному рівні (так само на macOS). На Windows
//! `--os-sandbox=require` повертає помилку замість мовчазного послаблення: файлів і мережі там ядром не закрито. `clone3` з прапорцями просторів імен фільтр не бачить (прапорці лежать у
//! структурі за вказівником), але seccomp і Landlock успадковуються й там. Для ворожого коду
//! контейнер/VM усе одно надійніші.
#![allow(dead_code)] // macOS/Windows-специфічний код компілюється на всіх платформах

/// Режим (`--os-sandbox=auto|require|off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OsMode {
    /// Застосувати все, що можна; якщо на Linux чогось бракує — попередження в stderr (типово).
    #[default]
    Auto,
    /// Будь-яка відсутня частина (чи не-Linux) — помилка запуску (код 2).
    Require,
    /// Не застосовувати (налагодження).
    Off,
    /// Лише Windows, опційно: перезапуск у AppContainer (файли й мережа закриті ядром). Будь-яка
    /// помилка — помилка запуску, без мовчазного послаблення.
    AppContainer,
}

impl OsMode {
    pub fn parse(v: Option<&str>) -> Result<OsMode, String> {
        match v {
            Some("auto") | None => Ok(OsMode::Auto),
            Some("require")     => Ok(OsMode::Require),
            Some("off")         => Ok(OsMode::Off),
            Some("appcontainer") => Ok(OsMode::AppContainer),
            Some(o) => Err(format!("--os-sandbox=auto|require|off|appcontainer, отримано `{}`", o)),
        }
    }
}

/// Що саме дозволено процесові на рівні ОС.
#[derive(Debug, Clone, Default)]
pub struct OsPolicy {
    /// `true` — читати можна все.
    pub read_all: bool,
    pub read: Vec<std::path::PathBuf>,
    pub write_all: bool,
    pub write: Vec<std::path::PathBuf>,
    /// Мережа дозволена (будь-яка форма `--allow-net`).
    pub net: bool,
}

/// Результат: які шари застосовано, чого бракує.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub applied: Vec<String>,
    /// Чого НЕ вдалось застосувати, хоча мало б (на екран у режимі auto — попередження).
    pub missing: Vec<String>,
    /// Відомі постійні прогалини платформи (напр. Windows без ядерного фільтра файлів): auto мовчить,
    /// `require` вважає це відмовою.
    pub partial: Vec<String>,
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn apply(_p: &OsPolicy) -> Report {
    Report { applied: vec![], missing: vec![], partial: vec!["на цій ОС ОС-ізоляції немає (лише мовна пісочниця)".to_string()] }
}

static MODE: std::sync::OnceLock<OsMode> = std::sync::OnceLock::new();
pub fn set_mode(m: OsMode) { let _ = MODE.set(m); }

/// Замикає процес перед виконанням програми, якщо ввімкнено мовну пісочницю.
/// Викликати ПІСЛЯ завантаження й компіляції програми та ДО створення потоку виконання.
pub fn enforce() {
    let Some(policy) = crate::sandbox::os_policy() else { return };
    let mode = MODE.get().copied().unwrap_or_default();
    if mode == OsMode::Off { return; }
    if mode == OsMode::AppContainer {
        #[cfg(windows)]
        {
            let roots = crate::sandbox::package_roots();
            match crate::appcontainer::relaunch(&policy, &roots) {
                Ok(code) => std::process::exit(code),
                Err(e) => { eprintln!("[sandbox] --os-sandbox=appcontainer: {}", e); std::process::exit(2); }
            }
        }
        #[cfg(not(windows))]
        {
            eprintln!("[sandbox] --os-sandbox=appcontainer працює лише на Windows");
            std::process::exit(2);
        }
    }
    let rep = apply(&policy);
    if mode == OsMode::Require && (!rep.missing.is_empty() || !rep.partial.is_empty()) {
        let what: Vec<String> = rep.missing.iter().chain(rep.partial.iter()).cloned().collect();
        eprintln!("[sandbox] --os-sandbox=require: ОС-ізоляція неповна: {}", what.join("; "));
        std::process::exit(2);
    }
    if !rep.missing.is_empty() {
        eprintln!("[sandbox] увага: ОС-ізоляція неповна ({}); застосовано: {}. Діє мовна пісочниця.", rep.missing.join("; "), rep.applied.join(", "));
    }
}


#[cfg(target_os = "linux")]
pub use linux::apply;

#[cfg(target_os = "linux")]
mod linux {
    use super::{OsPolicy, Report};
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    // ---------------------------------------------------------------- Landlock
    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_ulong = 1;
    const LANDLOCK_RULE_PATH_BENEATH: libc::c_int = 1;

    // права файлової системи (ABI 1..3)
    const FS_EXECUTE: u64 = 1 << 0;
    const FS_WRITE_FILE: u64 = 1 << 1;
    const FS_READ_FILE: u64 = 1 << 2;
    const FS_READ_DIR: u64 = 1 << 3;
    const FS_REMOVE_DIR: u64 = 1 << 4;
    const FS_REMOVE_FILE: u64 = 1 << 5;
    const FS_MAKE_CHAR: u64 = 1 << 6;
    const FS_MAKE_DIR: u64 = 1 << 7;
    const FS_MAKE_REG: u64 = 1 << 8;
    const FS_MAKE_SOCK: u64 = 1 << 9;
    const FS_MAKE_FIFO: u64 = 1 << 10;
    const FS_MAKE_BLOCK: u64 = 1 << 11;
    const FS_MAKE_SYM: u64 = 1 << 12;
    const FS_REFER: u64 = 1 << 13;     // ABI 2
    const FS_TRUNCATE: u64 = 1 << 14;  // ABI 3
    // мережа (ABI 4)
    const NET_BIND_TCP: u64 = 1 << 0;
    const NET_CONNECT_TCP: u64 = 1 << 1;

    #[repr(C)]
    struct RulesetAttr { handled_access_fs: u64, handled_access_net: u64 }

    #[repr(C, packed)]
    struct PathBeneathAttr { allowed_access: u64, parent_fd: i32 }

    fn handled_fs(abi: i64) -> u64 {
        let mut m = FS_WRITE_FILE | FS_READ_FILE | FS_READ_DIR | FS_REMOVE_DIR | FS_REMOVE_FILE
            | FS_MAKE_CHAR | FS_MAKE_DIR | FS_MAKE_REG | FS_MAKE_SOCK | FS_MAKE_FIFO | FS_MAKE_BLOCK | FS_MAKE_SYM;
        if abi >= 2 { m |= FS_REFER; }
        if abi >= 3 { m |= FS_TRUNCATE; }
        m
    }

    fn read_rights() -> u64 { FS_READ_FILE | FS_READ_DIR }

    fn write_rights(abi: i64) -> u64 {
        let mut m = FS_WRITE_FILE | FS_REMOVE_DIR | FS_REMOVE_FILE | FS_MAKE_CHAR | FS_MAKE_DIR | FS_MAKE_REG
            | FS_MAKE_SOCK | FS_MAKE_FIFO | FS_MAKE_BLOCK | FS_MAKE_SYM;
        if abi >= 2 { m |= FS_REFER; }
        if abi >= 3 { m |= FS_TRUNCATE; }
        m
    }

    fn errno() -> i32 { std::io::Error::last_os_error().raw_os_error().unwrap_or(0) }

    fn landlock_abi() -> Result<i64, String> {
        let v = unsafe { libc::syscall(SYS_LANDLOCK_CREATE_RULESET, std::ptr::null::<RulesetAttr>(), 0usize, LANDLOCK_CREATE_RULESET_VERSION) };
        if v < 0 {
            return Err(match errno() {
                libc::ENOSYS => "ядро без Landlock".to_string(),
                libc::EOPNOTSUPP => "Landlock вимкнено в ядрі (немає в lsm=)".to_string(),
                e => format!("Landlock недоступний (errno {})", e),
            });
        }
        Ok(v as i64)
    }

    fn add_path_rule(ruleset: i32, path: &Path, rights: u64) {
        let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return };
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 { return; } // такого шляху немає — нічого дозволяти
        let is_dir = std::fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false);
        // Для НЕ-директорії ядро відхиляє «директорні» права (EINVAL): лишаємо файлові.
        let rights = if is_dir { rights } else { rights & (FS_READ_FILE | FS_WRITE_FILE | FS_TRUNCATE | FS_EXECUTE) };
        if rights != 0 {
            let attr = PathBeneathAttr { allowed_access: rights, parent_fd: fd };
            unsafe { libc::syscall(SYS_LANDLOCK_ADD_RULE, ruleset, LANDLOCK_RULE_PATH_BENEATH, &attr as *const PathBeneathAttr, 0u32); }
        }
        unsafe { libc::close(fd); }
    }

    fn apply_landlock(p: &OsPolicy, rep: &mut Report) {
        let abi = match landlock_abi() { Ok(v) => v, Err(e) => { rep.missing.push(e); return; } };
        let mut handled_net = 0u64;
        if !p.net {
            if abi >= 4 { handled_net = NET_BIND_TCP | NET_CONNECT_TCP; }
            // ABI < 4: мережу закриває лише seccomp (сімейства сокетів) — це не прогалина.
        }
        let attr = RulesetAttr { handled_access_fs: handled_fs(abi), handled_access_net: handled_net };
        let size = if abi >= 4 { std::mem::size_of::<RulesetAttr>() } else { 8 };
        let fd = unsafe { libc::syscall(SYS_LANDLOCK_CREATE_RULESET, &attr as *const RulesetAttr, size, 0u32) } as i32;
        if fd < 0 { rep.missing.push(format!("landlock_create_ruleset: errno {}", errno())); return; }

        // Мінімум, без якого рантайм не живе: системні бібліотеки, /proc, /dev/{null,zero,urandom}.
        let mut system_read: Vec<&str> = vec!["/usr", "/lib", "/lib64", "/lib32", "/proc", "/sys/fs/cgroup", "/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"];
        if p.net { system_read.extend(["/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/etc/host.conf", "/etc/gai.conf", "/etc/ld.so.cache", "/etc/ssl", "/etc/ca-certificates", "/etc/services"]); }
        for s in system_read { add_path_rule(fd, Path::new(s), read_rights()); }
        add_path_rule(fd, Path::new("/dev/null"), FS_WRITE_FILE | FS_TRUNCATE);

        if p.read_all { add_path_rule(fd, Path::new("/"), read_rights()); }
        for d in &p.read { add_path_rule(fd, d, read_rights()); }
        if p.write_all { add_path_rule(fd, Path::new("/"), read_rights() | write_rights(abi)); }
        // Запис дозволяє й читання записаного (як і мовний рівень, див. `check_path`).
        for d in &p.write { add_path_rule(fd, d, read_rights() | write_rights(abi)); }

        let r = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, fd, 0u32) };
        unsafe { libc::close(fd); }
        if r != 0 { rep.missing.push(format!("landlock_restrict_self: errno {}", errno())); return; }
        rep.applied.push(format!("landlock(ABI {}{})", abi, if handled_net != 0 { ", мережа" } else { "" }));
    }

    // ---------------------------------------------------------------- seccomp
    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;

    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JEQ_K: u16 = 0x15;
    #[cfg(target_arch = "x86_64")]
    const BPF_JGE_K: u16 = 0x35;
    const BPF_JSET_K: u16 = 0x45;
    const BPF_RET_K: u16 = 0x06;
    const RET_ALLOW: u32 = 0x7fff_0000;
    const RET_EPERM: u32 = 0x0005_0000 | libc::EPERM as u32;

    const OFF_NR: u32 = 0;
    const OFF_ARCH: u32 = 4;
    const OFF_ARG0: u32 = 16;

    #[derive(Clone, Copy)]
    enum T { Allow, Deny, Skip(u8) }

    #[derive(Clone, Copy)]
    struct I { code: u16, jt: T, jf: T, k: u32 }

    fn ld(off: u32) -> I { I { code: BPF_LD_W_ABS, jt: T::Skip(0), jf: T::Skip(0), k: off } }
    fn jeq(k: u32, jt: T, jf: T) -> I { I { code: BPF_JEQ_K, jt, jf, k } }

    /// Системні виклики, яким в ізольованій програмі робити нічого.
    fn denied_syscalls() -> Vec<u32> {
        #[allow(unused_mut)]
        let mut v: Vec<libc::c_long> = vec![
            libc::SYS_execve, libc::SYS_execveat, libc::SYS_ptrace,
            libc::SYS_process_vm_readv, libc::SYS_process_vm_writev,
            libc::SYS_mount, libc::SYS_umount2, libc::SYS_pivot_root, libc::SYS_chroot,
            libc::SYS_setns, libc::SYS_unshare,
            libc::SYS_kexec_load, libc::SYS_init_module, libc::SYS_finit_module, libc::SYS_delete_module,
            libc::SYS_bpf, libc::SYS_perf_event_open, libc::SYS_userfaultfd,
            libc::SYS_keyctl, libc::SYS_add_key, libc::SYS_request_key,
            libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register,
            libc::SYS_open_by_handle_at, libc::SYS_name_to_handle_at,
            libc::SYS_reboot, libc::SYS_swapon, libc::SYS_swapoff, libc::SYS_acct,
            libc::SYS_settimeofday, libc::SYS_clock_settime, libc::SYS_clock_adjtime, libc::SYS_adjtimex,
            libc::SYS_sethostname, libc::SYS_setdomainname, libc::SYS_quotactl, libc::SYS_fanotify_init,
        ];
        #[cfg(target_arch = "x86_64")]
        v.extend([libc::SYS_fork, libc::SYS_vfork, libc::SYS_iopl, libc::SYS_ioperm, libc::SYS_modify_ldt]);
        v.into_iter().map(|n| n as u32).collect()
    }

    fn build_filter(net: bool) -> Vec<libc::sock_filter> {
        let mut p: Vec<I> = Vec::new();
        p.push(ld(OFF_ARCH));
        p.push(jeq(AUDIT_ARCH, T::Skip(0), T::Deny));
        p.push(ld(OFF_NR));
        #[cfg(target_arch = "x86_64")]
        p.push(I { code: BPF_JGE_K, jt: T::Deny, jf: T::Skip(0), k: 0x4000_0000 }); // x32 ABI
        for nr in denied_syscalls() { p.push(jeq(nr, T::Deny, T::Skip(0))); }

        // clone з прапорцями нових просторів імен (CLONE_NEW*) — заборонено; потоки (без них) — можна.
        const NEW_NS: u32 = 0x0002_0000 | 0x0200_0000 | 0x0400_0000 | 0x0800_0000 | 0x1000_0000 | 0x2000_0000 | 0x4000_0000;
        p.push(jeq(libc::SYS_clone as u32, T::Skip(0), T::Skip(2)));
        p.push(ld(OFF_ARG0));
        p.push(I { code: BPF_JSET_K, jt: T::Deny, jf: T::Allow, k: NEW_NS });
        // Сокети: лише дозволені сімейства (без мережі — тільки AF_UNIX).
        let families: Vec<u32> = if net {
            vec![libc::AF_UNIX as u32, libc::AF_INET as u32, libc::AF_INET6 as u32, libc::AF_NETLINK as u32]
        } else { vec![libc::AF_UNIX as u32] };
        p.push(jeq(libc::SYS_socket as u32, T::Skip(0), T::Skip((families.len() + 2) as u8)));
        p.push(ld(OFF_ARG0));
        for f in &families { p.push(jeq(*f, T::Allow, T::Skip(0))); }
        p.push(jeq(0, T::Deny, T::Deny));
        p.push(I { code: BPF_RET_K, jt: T::Skip(0), jf: T::Skip(0), k: RET_ALLOW }); // решта — дозволено
        let allow_idx = p.len() - 1;
        p.push(I { code: BPF_RET_K, jt: T::Skip(0), jf: T::Skip(0), k: RET_EPERM });
        let deny_idx = p.len() - 1;

        p.iter().enumerate().map(|(i, ins)| {
            let rel = |t: T| -> u8 {
                match t {
                    T::Skip(n) => n,
                    T::Allow => (allow_idx - i - 1) as u8,
                    T::Deny => (deny_idx - i - 1) as u8,
                }
            };
            libc::sock_filter { code: ins.code, jt: rel(ins.jt), jf: rel(ins.jf), k: ins.k }
        }).collect()
    }

    fn apply_seccomp(p: &OsPolicy, rep: &mut Report) {
        let mut prog = build_filter(p.net);
        let fprog = libc::sock_fprog { len: prog.len() as u16, filter: prog.as_mut_ptr() };
        let r = unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &fprog as *const libc::sock_fprog) };
        if r != 0 { rep.missing.push(format!("seccomp: errno {}", errno())); return; }
        rep.applied.push("seccomp".to_string());
    }

    pub fn apply(p: &OsPolicy) -> Report {
        let mut rep = Report::default();
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                rep.missing.push(format!("no_new_privs: errno {}", errno()));
                return rep; // без нього ні seccomp, ні Landlock не застосувати
            }
            rep.applied.push("no_new_privs".to_string());
            libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
            let lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            libc::setrlimit(libc::RLIMIT_CORE, &lim);
        }
        apply_landlock(p, &mut rep);
        apply_seccomp(p, &mut rep);
        rep
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn filter_is_well_formed_and_jumps_stay_in_range() {
            for net in [false, true] {
                let f = build_filter(net);
                assert!(f.len() > 20 && f.len() < 250, "{}", f.len());
                // остання інструкція — відмова, передостання — дозвіл
                assert_eq!(f[f.len() - 1].k, RET_EPERM);
                assert_eq!(f[f.len() - 2].k, RET_ALLOW);
                for (i, ins) in f.iter().enumerate() {
                    if ins.code != BPF_LD_W_ABS && ins.code != BPF_RET_K {
                        assert!(i + 1 + (ins.jt as usize) < f.len() && i + 1 + (ins.jf as usize) < f.len(), "інструкція {i} стрибає за межі");
                    }
                }
            }
        }
    }
}

// ======================================================================== macOS (Seatbelt)

/// Профіль Seatbelt (SBPL) для політики. Окрема чиста функція без залежності від ОС — її тестує
/// кожна платформа. Принцип: `allow default`, далі заборони, далі точкові дозволи (виграє ПІЗНІШЕ правило).
/// Читання — «заборонено все, крім системних тек і дозволеного», тож домашня тека, зовнішні томи
/// й тимчасові теки закриті; метадані (stat) лишаються доступними, щоб шляхи резолвились.
pub fn seatbelt_profile(p: &OsPolicy) -> Result<String, String> {
    fn sub(path: &std::path::Path) -> Result<String, String> {
        let s = path.to_str().ok_or_else(|| format!("шлях {} не UTF-8", path.display()))?;
        if s.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
            return Err(format!("шлях {} містить символи, недопустимі в профілі Seatbelt", s));
        }
        Ok(format!("(subpath \"{}\")", s))
    }
    let mut out = String::from("(version 1)\n(allow default)\n");
    if !p.net { out.push_str("(deny network*)\n"); }
    out.push_str("(deny process-exec*)\n(deny process-fork)\n");
    if !p.read_all {
        out.push_str("(deny file-read-data (subpath \"/\"))\n(allow file-read-data");
        for sys in ["/usr", "/bin", "/sbin", "/System", "/Library", "/private/etc", "/dev", "/private/var/db/timezone"] {
            out.push_str(&format!(" (subpath \"{}\")", sys));
        }
        out.push_str(")\n");
        // системні теки лишаються читабельними; решта — лише дозволене (запис дозволяє й читання, як на Linux)
        let granted: Vec<&std::path::PathBuf> = p.read.iter().chain(p.write.iter()).collect();
        if !granted.is_empty() {
            out.push_str("(allow file-read-data");
            for d in granted { out.push(' '); out.push_str(&sub(d)?); }
            out.push_str(")\n");
        }
    }
    if !p.write_all {
        out.push_str("(deny file-write*)\n(allow file-write* (literal \"/dev/null\")");
        for d in &p.write { out.push(' '); out.push_str(&sub(d)?); }
        out.push_str(")\n");
    }
    Ok(out)
}

#[cfg(target_os = "macos")]
pub use macos::apply;

#[cfg(target_os = "macos")]
mod macos {
    use super::{seatbelt_profile, OsPolicy, Report};
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int};

    extern "C" {
        // libSystem; застарілий публічно, але стабільний (ним користуються Chromium, Firefox, bazel).
        fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
        fn sandbox_free_error(errorbuf: *mut c_char);
    }

    pub fn apply(p: &OsPolicy) -> Report {
        let mut rep = Report::default();
        let profile = match seatbelt_profile(p) { Ok(s) => s, Err(e) => { rep.missing.push(e); return rep; } };
        let c = match CString::new(profile) { Ok(c) => c, Err(_) => { rep.missing.push("профіль Seatbelt містить NUL".into()); return rep; } };
        let mut err: *mut c_char = std::ptr::null_mut();
        // flags = 0: `profile` — сирий текст SBPL, а не ім'я готового профілю
        let rc = unsafe { sandbox_init(c.as_ptr(), 0, &mut err) };
        if rc != 0 {
            let msg = if err.is_null() { format!("код {}", rc) } else {
                let m = unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned();
                unsafe { sandbox_free_error(err) };
                m
            };
            rep.missing.push(format!("sandbox_init: {}", msg));
        } else {
            rep.applied.push(format!("seatbelt(файли{}, процеси)", if p.net { "" } else { ", мережа" }));
        }
        rep
    }
}

// ======================================================================== Windows (Job Object)

#[cfg(target_os = "windows")]
pub use windows::apply;

#[cfg(target_os = "windows")]
mod windows {
    use super::{OsPolicy, Report};
    use std::ffi::c_void;

    type Handle = *mut c_void;

    #[repr(C)]
    struct JobBasicLimit {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct JobUiRestrictions { flags: u32 }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *mut c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn GetCurrentProcess() -> Handle;
        fn GetLastError() -> u32;
    }

    const JOB_BASIC_LIMIT_INFORMATION: i32 = 2;
    const JOB_BASIC_UI_RESTRICTIONS: i32 = 4;
    const LIMIT_ACTIVE_PROCESS: u32 = 0x0000_0008;
    // DIE_ON_UNHANDLED_EXCEPTION (0x400) тут НЕ можна: він належить лише до EXTENDED-інформації,
    // а з базовим класом SetInformationJobObject повертає помилку 87 (знайдено в CI на Windows).
    // DESKTOP | DISPLAYSETTINGS | EXITWINDOWS | GLOBALATOMS | HANDLES | READCLIPBOARD | SYSTEMPARAMETERS | WRITECLIPBOARD
    const UI_ALL: u32 = 0x40 | 0x10 | 0x80 | 0x20 | 0x01 | 0x02 | 0x08 | 0x04;

    pub fn apply(_p: &OsPolicy) -> Report {
        let mut rep = Report::default();
        // Ядро Windows не дає звичайному процесові відмовитись від доступу до файлів і мережі
        // (для цього потрібні AppContainer/обмежений токен при створенні процесу). Тож це «часткова»
        // ізоляція: `--os-sandbox=require` на Windows завершується помилкою.
        rep.partial.push("Windows: ядро не обмежує файли й мережу для цього процесу (діє лише мовна пісочниця); закрито лише запуск процесів і UI".to_string());
        unsafe {
            let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if job.is_null() { rep.missing.push(format!("CreateJobObjectW: помилка {}", GetLastError())); return rep; }
            let mut lim = JobBasicLimit {
                per_process_user_time_limit: 0, per_job_user_time_limit: 0,
                limit_flags: LIMIT_ACTIVE_PROCESS,
                minimum_working_set_size: 0, maximum_working_set_size: 0,
                active_process_limit: 1, affinity: 0, priority_class: 0, scheduling_class: 0,
            };
            if SetInformationJobObject(job, JOB_BASIC_LIMIT_INFORMATION, &mut lim as *mut _ as *mut c_void, std::mem::size_of::<JobBasicLimit>() as u32) == 0 {
                rep.missing.push(format!("SetInformationJobObject(ліміти): помилка {}", GetLastError())); return rep;
            }
            let mut ui = JobUiRestrictions { flags: UI_ALL };
            if SetInformationJobObject(job, JOB_BASIC_UI_RESTRICTIONS, &mut ui as *mut _ as *mut c_void, std::mem::size_of::<JobUiRestrictions>() as u32) == 0 {
                rep.missing.push(format!("SetInformationJobObject(UI): помилка {}", GetLastError()));
            }
            // Дескриптор job навмисно не закриваємо: він живе, поки живе процес.
            if AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
                rep.missing.push(format!("AssignProcessToJobObject: помилка {} (процес уже в job без дозволу вкладених?)", GetLastError()));
                return rep;
            }
        }
        rep.applied.push("job object (без дочірніх процесів, обмеження UI)".to_string());
        rep
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn win32_structs_have_the_documented_layout() {
            // розміри з Windows SDK: JOBOBJECT_BASIC_LIMIT_INFORMATION — 64 (x64) / 48 (x86)
            let expect = if cfg!(target_pointer_width = "64") { 64 } else { 48 };
            assert_eq!(std::mem::size_of::<super::JobBasicLimit>(), expect);
            assert_eq!(std::mem::size_of::<super::JobUiRestrictions>(), 4);
        }
    }
}

#[cfg(test)]
mod profile_tests {
    use super::*;
    use std::path::PathBuf;

    fn pol(read: &[&str], write: &[&str], net: bool) -> OsPolicy {
        OsPolicy { read_all: false, read: read.iter().map(PathBuf::from).collect(), write_all: false, write: write.iter().map(PathBuf::from).collect(), net }
    }

    #[test]
    fn seatbelt_profile_denies_by_default_and_orders_allows_after_denies() {
        let p = seatbelt_profile(&pol(&["/work/in"], &["/work/out"], false)).unwrap();
        assert!(p.starts_with("(version 1)\n(allow default)\n"), "{p}");
        for must in ["(deny network*)", "(deny process-exec*)", "(deny process-fork)", "(deny file-write*)"] { assert!(p.contains(must), "{must}\n{p}"); }
        // allow для дозволених шляхів ПІСЛЯ відповідного deny (виграє пізніше правило)
        let deny_r = p.find("(deny file-read-data (subpath \"/\"))").unwrap();
        let allow_r = p.rfind("(subpath \"/work/in\")").unwrap();
        assert!(allow_r > deny_r, "{p}");
        let deny_w = p.find("(deny file-write*)").unwrap();
        assert!(p.rfind("(subpath \"/work/out\")").unwrap() > deny_w, "{p}");
        // запис дозволяє й читання записаного
        assert!(p[allow_r.min(p.len())..].contains("/work/out") || p.matches("/work/out").count() >= 2, "{p}");
    }

    #[test]
    fn seatbelt_profile_respects_net_and_all_grants() {
        let mut o = pol(&[], &[], true);
        let p = seatbelt_profile(&o).unwrap();
        assert!(!p.contains("network"), "з --allow-net мережу не забороняємо: {p}");
        o.read_all = true; o.write_all = true;
        let p = seatbelt_profile(&o).unwrap();
        assert!(!p.contains("file-read-data") && !p.contains("file-write*"), "{p}");
        assert!(p.contains("(deny process-exec*)"), "процеси забороняємо завжди: {p}");
    }

    #[test]
    fn seatbelt_profile_refuses_paths_that_could_inject_rules() {
        assert!(seatbelt_profile(&pol(&["/a\") (allow default) (\""], &[], false)).is_err());
        assert!(seatbelt_profile(&pol(&[], &["/a\\b"], false)).is_err());
        assert!(seatbelt_profile(&pol(&["/a\nb"], &[], false)).is_err());
    }
}

/// Лапки/екранування одного аргументу за правилами `CommandLineToArgvW` (Windows-командний рядок).
pub fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.chars().any(|c| c == ' ' || c == '\t' || c == '"' || c == '\n') { return a.to_string(); }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for c in a.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => { out.push_str(&"\\".repeat(backslashes * 2 + 1)); out.push('"'); backslashes = 0; }
            _ => { out.push_str(&"\\".repeat(backslashes)); backslashes = 0; out.push(c); }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// Аргументи дитини в AppContainer: ті самі, але режим ОС-ізоляції — `auto` (контейнер уже є, додається Job Object).
pub fn child_args(args: &[String]) -> Vec<String> {
    args.iter().map(|a| if a == "--os-sandbox" || a.starts_with("--os-sandbox=") { "--os-sandbox=auto".to_string() } else { a.clone() }).collect()
}

#[cfg(test)]
mod appcontainer_helper_tests {
    use super::*;

    #[test]
    fn command_line_quoting_follows_the_windows_rules() {
        assert_eq!(quote_arg("simple"), "simple");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("a b"), "\"a b\"");
        assert_eq!(quote_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(quote_arg("C:\\dir with space\\"), "\"C:\\dir with space\\\\\"", "кінцеві зворотні скісні подвоюються перед закриваючою лапкою");
        assert_eq!(quote_arg("C:\\plain\\path"), "C:\\plain\\path");
    }

    #[test]
    fn child_gets_auto_instead_of_appcontainer_and_everything_else_untouched() {
        let a: Vec<String> = ["run", "x.obh", "--sandbox", "--os-sandbox=appcontainer", "--allow-read=d"].iter().map(|s| s.to_string()).collect();
        assert_eq!(child_args(&a), ["run", "x.obh", "--sandbox", "--os-sandbox=auto", "--allow-read=d"]);
        assert_eq!(OsMode::parse(Some("appcontainer")), Ok(OsMode::AppContainer));
    }
}
