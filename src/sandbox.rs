//! Пісочниця для недовіреного коду: ДОЗВОЛИ (як у Deno) і ЛІМІТИ РЕСУРСІВ.
//!
//! Чому це можливо саме тут: у мові немає FFI, `exec`, сирих сокетів чи `unsafe`; усе, що виходить
//! за межі процесу, проходить через вбудовані функції. Тож достатньо перевіряти їх в одній точці:
//!   * читання файлів (`readFile`, `readLines`, `listDir`), запис (`writeFile`, `appendFile`,
//!     `deleteFile`, `mkdir`), `readLine` (stdin), `env`;
//!   * мережа (`httpGet/Post/Put/Delete`, `httpRequest`, `serve`);
//!   * `import` (читання чужих файлів як коду).
//!
//! Режим вмикається прапорцями `oberih run`: `--sandbox` (усе заборонено) та `--allow-read[=шляхи]`,
//! `--allow-write[=шляхи]`, `--allow-net[=хости]`, `--allow-env[=імена]`, `--allow-stdin`,
//! `--allow-all`. Без жодного прапорця дозволено все (як і раніше). Порушення — фатальна помилка
//! виконання, яку програма НЕ може перехопити й проігнорувати.
//!
//! Ліміти: `--timeout=СЕК` і `--max-memory=МБ` стежить окремий потік-вартовий, який завершує процес
//! (код 124 — час, 137 — пам'ять); це працює й для нескінченного циклу, і для зависшого вводу-виводу.
//! Пам'ять — це РЕЗИДЕНТНА пам'ять усього процесу (Linux, macOS; на Windows прапорець не підтримується).
//!
//! ЧЕСНІ МЕЖІ. Це ізоляція на рівні МОВИ, а не посилений ОС-пісочник: мережеві дозволи звіряються
//! з ІМЕНЕМ хоста в URL (не з розв'язаною IP-адресою: можливий DNS rebinding); ліміт пам'яті —
//! загальний для процесу й перевіряється з кроком 10 мс; побічні канали (час виконання, Spectre)
//! не розглядаються. Для ворожого коду запускайте в контейнері/VM додатково.
#![allow(dead_code)] // таблиці класифікації використовуються перевірками й тестами

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::vm::Value;

// ------------------------------------------------------------------ дозволи
#[derive(Debug, Clone, PartialEq)]
pub enum Grant {
    None,
    All,
    /// Шляхи (для read/write), хости чи `host:port` (для net), імена змінних (для env).
    List(Vec<String>),
}

#[derive(Debug, Clone)]
pub struct Permissions {
    pub read:  Grant,
    pub write: Grant,
    pub net:   Grant,
    pub env:   Grant,
    pub stdin: bool,
    /// Корінь, у межах якого дозволено `import` (тека точки входу) — лише в режимі пісочниці.
    pub import_root: Option<PathBuf>,
    pub sandboxed: bool,
}

impl Permissions {
    pub fn allow_all() -> Self {
        Permissions { read: Grant::All, write: Grant::All, net: Grant::All, env: Grant::All, stdin: true, import_root: None, sandboxed: false }
    }
    pub fn deny_all() -> Self {
        Permissions { read: Grant::None, write: Grant::None, net: Grant::None, env: Grant::None, stdin: false, import_root: None, sandboxed: true }
    }
}

static PERMS: OnceLock<Permissions> = OnceLock::new();
static DEFAULT_ALL: OnceLock<Permissions> = OnceLock::new();

pub fn install(p: Permissions) { let _ = PERMS.set(p); }

/// Аргументи ПРОГРАМИ (після шляху до файлу), уже без прапорців пісочниці. `args()` бере їх
/// звідси: раніше `skip(3)` зсувався, коли прапорці стояли перед файлом, і програма бачила
/// прапорці запуску (зокрема дозволені теки).
static PROGRAM_ARGS: OnceLock<Vec<String>> = OnceLock::new();
pub fn set_program_args(a: Vec<String>) { let _ = PROGRAM_ARGS.set(a); }
pub fn program_args() -> Option<&'static Vec<String>> { PROGRAM_ARGS.get() }

/// Вбудовані функції, що читають ОС, але свідомо НЕ обмежуються: `args` віддає лише аргументи,
/// які хост сам передав програмі (без прапорців пісочниці), тобто її вхідні дані.
pub const OS_READING_BUT_ALLOWED: &[&str] = &["args"];

/// Політика для ядра, виведена з мовних дозволів; `None` — пісочницю не ввімкнено.
pub fn os_policy() -> Option<crate::os_sandbox::OsPolicy> {
    let p = perms();
    if !p.sandboxed { return None; }
    let paths = |g: &Grant| -> (bool, Vec<PathBuf>) {
        match g {
            Grant::All => (true, vec![]),
            Grant::None => (false, vec![]),
            Grant::List(v) => (false, v.iter().map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| PathBuf::from(s))).collect()),
        }
    };
    let (read_all, read) = paths(&p.read);
    let (write_all, write) = paths(&p.write);
    Some(crate::os_sandbox::OsPolicy { read_all, read, write_all, write, net: p.net != Grant::None })
}

fn perms() -> &'static Permissions {
    PERMS.get().unwrap_or_else(|| DEFAULT_ALL.get_or_init(Permissions::allow_all))
}

/// Усі вбудовані функції, що торкаються зовнішнього світу. Тест `every_os_touching_builtin_is_classified`
/// звіряє цей список з вихідним кодом stdlib, щоб нова файлова чи мережева функція не лишилась без перевірки.
pub const GUARDED: &[&str] = &[
    "readFile", "readLines", "listDir", "writeFile", "appendFile", "deleteFile", "mkdir",
    "readBytes", "writeBytes",
    "readLine", "env",
    "httpGet", "httpPost", "httpPut", "httpDelete", "httpRequest", "serve",
];

/// Перевірка виклику вбудованої функції. `Ok(())` — можна; `Err(текст)` — заборонено.
pub fn check_builtin(name: &str, args: &[Value]) -> Result<(), String> {
    let p = perms();
    if !p.sandboxed { return Ok(()); }
    let s = |i: usize| -> String { match args.get(i) { Some(Value::Str(x)) => x.clone(), Some(o) => o.to_string(), None => String::new() } };
    match name {
        "readFile" | "readLines" | "listDir" | "readBytes" => check_path(&p.read, &s(0), "читання", "--allow-read"),
        "writeFile" | "appendFile" | "deleteFile" | "mkdir" | "writeBytes" => check_path(&p.write, &s(0), "запису", "--allow-write"),
        "readLine" => if p.stdin { Ok(()) } else { Err(denied("читання stdin", "--allow-stdin")) },
        "env" => match &p.env {
            Grant::All => Ok(()),
            Grant::List(names) if names.iter().any(|n| n == &s(0)) => Ok(()),
            _ => Err(denied(&format!("доступ до змінної середовища '{}'", s(0)), "--allow-env")),
        },
        "httpGet" | "httpPost" | "httpPut" | "httpDelete" => check_net_url(&p.net, &s(0)),
        "httpRequest" => check_net_url(&p.net, &s(1)),
        "serve" => {
            let host = if args.len() > 2 { s(2) } else { "0.0.0.0".to_string() };
            let port = match args.first() { Some(Value::Num(n)) => *n as u64, _ => 0 };
            check_net_host(&p.net, &host, Some(port as u16))
        }
        _ => Ok(()),
    }
}

fn denied(what: &str, flag: &str) -> String {
    format!("Permission denied: {} заборонено пісочницею (дозвіл: {})", what, flag)
}

fn check_net_url(g: &Grant, url: &str) -> Result<(), String> {
    match g {
        Grant::All => Ok(()),
        Grant::None => Err(denied(&format!("мережевий доступ до '{}'", url), "--allow-net")),
        Grant::List(_) => match crate::http_client::parse_url(url) {
            Ok((_, host, port, _)) => check_net_host(g, &host, Some(port)),
            Err(_) => Err(denied(&format!("мережевий доступ до некоректного URL '{}'", url), "--allow-net")),
        },
    }
}

fn check_net_host(g: &Grant, host: &str, port: Option<u16>) -> Result<(), String> {
    match g {
        Grant::All => Ok(()),
        Grant::None => Err(denied(&format!("мережевий доступ до '{}'", host), "--allow-net")),
        Grant::List(list) => {
            let h = host.to_ascii_lowercase();
            let hp = port.map(|p| format!("{}:{}", h, p));
            if list.iter().any(|a| { let a = a.to_ascii_lowercase(); a == "*" || a == h || Some(&a) == hp.as_ref() }) { Ok(()) }
            else { Err(denied(&format!("мережевий доступ до '{}'", match port { Some(p) => format!("{}:{}", host, p), None => host.to_string() }), "--allow-net")) }
        }
    }
}

fn check_path(g: &Grant, path: &str, what: &str, flag: &str) -> Result<(), String> {
    match g {
        Grant::All => Ok(()),
        Grant::None => Err(denied(&format!("{} файлу '{}'", what, path), flag)),
        Grant::List(dirs) => {
            let Some(target) = canon_target(path) else { return Err(denied(&format!("{} файлу '{}' (шлях не вдалось безпечно розібрати)", what, path), flag)) };
            if dirs.iter().any(|d| target.starts_with(canon_dir(d))) { Ok(()) }
            else { Err(denied(&format!("{} файлу '{}' поза дозволеними теками", what, path), flag)) }
        }
    }
}

fn canon_dir(d: &str) -> PathBuf {
    let p = Path::new(d);
    p.canonicalize().unwrap_or_else(|_| if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) })
}

/// Канонічний шлях цілі: симлінки й `..` розкриваються; для ще неіснуючого шляху канонізується
/// найближчий ІСНУЮЧИЙ предок, а решта компонентів додається (без `..`).
pub fn canon_target(p: &str) -> Option<PathBuf> {
    let path = Path::new(p);
    if let Ok(c) = path.canonicalize() { return Some(c); }
    let abs = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().ok()?.join(path) };
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(c) = cur.canonicalize() {
            let mut out = c;
            for comp in missing.iter().rev() { out.push(comp); }
            return Some(out);
        }
        let name = cur.file_name()?;       // `..` або корінь без імені — відмова
        if name == ".." { return None; }
        missing.push(name.to_os_string());
        cur = cur.parent()?;
    }
}

/// `import`: у режимі пісочниці файл має лежати в теці точки входу або в дозволеній для читання теці.
/// Теки пакетів, оголошених в `oberih.toml` (path/git/реєстр). Їхній код імпортувати можна й у
/// пісочниці: пісочниця обмежує, що програма РОБИТЬ під час виконання (файли, мережа…), а не
/// те, звідки береться її код; склад залежностей вирішує маніфест (а для реєстру ще й lock із
/// контрольними сумами).
static PACKAGE_ROOTS: OnceLock<Vec<PathBuf>> = OnceLock::new();
pub fn trust_package_roots(roots: Vec<PathBuf>) { let _ = PACKAGE_ROOTS.set(roots); }
/// Теки пакетів маніфесту, яким довіряє імпорт (для ОС-шару: їх має бути видно програмі).
#[allow(dead_code)]
pub fn package_roots() -> Vec<PathBuf> { PACKAGE_ROOTS.get().cloned().unwrap_or_default() }

pub fn check_import(path: &Path) -> Result<(), String> {
    let p = perms();
    if !p.sandboxed { return Ok(()); }
    let Some(target) = canon_target(&path.to_string_lossy()) else { return Err(denied(&format!("імпорт '{}'", path.display()), "--allow-read")) };
    if let Some(root) = &p.import_root { if target.starts_with(canon_dir(&root.to_string_lossy())) { return Ok(()); } }
    if let Some(roots) = PACKAGE_ROOTS.get() {
        if roots.iter().any(|r| target.starts_with(canon_dir(&r.to_string_lossy()))) { return Ok(()); }
    }
    match &p.read {
        Grant::All => Ok(()),
        Grant::List(dirs) if dirs.iter().any(|d| target.starts_with(canon_dir(d))) => Ok(()),
        _ => Err(denied(&format!("імпорт '{}' поза текою програми", path.display()), "--allow-read")),
    }
}

// ------------------------------------------------------------------ прапорці командного рядка
#[derive(Debug, Clone, Default)]
pub struct Limits {
    pub timeout:    Option<Duration>,
    pub max_memory: Option<usize>, // байти
    /// `--os-sandbox=auto|require|off`: ізоляція ядром поверх мовної (див. `os_sandbox.rs`).
    pub os_mode:    crate::os_sandbox::OsMode,
}

impl Limits {
    /// Чи може ця ОС забезпечити запрошені ліміти (зараз: `--max-memory` — лише Linux і macOS).
    pub fn check_supported(&self) -> Result<(), String> {
        if self.max_memory.is_some() && !memory_limit_supported() {
            return Err("--max-memory поки підтримується лише на Linux і macOS".into());
        }
        Ok(())
    }
}

/// Вилучає прапорці пісочниці з аргументів. Повертає (решта аргументів, дозволи, ліміти).
/// Будь-який `--sandbox`/`--allow-*` вмикає режим «заборонено все, крім дозволеного»;
/// `--allow-all` явно лишає все дозволеним.
pub fn extract_flags(args: &[String]) -> Result<(Vec<String>, Permissions, Limits), String> {
    let mut rest = Vec::new();
    let mut perms = Permissions::allow_all();
    let mut limits = Limits::default();
    let mut sandbox = false;
    let mut all = false;
    let list = |v: Option<&str>| -> Grant {
        match v { None => Grant::All, Some(s) => Grant::List(s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()) }
    };
    let mut deny_base = Permissions::deny_all();
    for a in args {
        let (flag, val) = match a.split_once('=') { Some((f, v)) => (f, Some(v)), None => (a.as_str(), None) };
        match flag {
            "--sandbox"      => sandbox = true,
            "--allow-all"    => all = true,
            "--allow-read"   => { sandbox = true; deny_base.read  = list(val); }
            "--allow-write"  => { sandbox = true; deny_base.write = list(val); }
            "--allow-net"    => { sandbox = true; deny_base.net   = list(val); }
            "--allow-env"    => { sandbox = true; deny_base.env   = list(val); }
            "--allow-stdin"  => { sandbox = true; deny_base.stdin = true; }
            "--timeout" => {
                let secs: f64 = val.and_then(|v| v.parse().ok()).filter(|s: &f64| *s > 0.0 && s.is_finite())
                    .ok_or("--timeout=СЕКУНДИ: потрібне додатне число")?;
                limits.timeout = Some(Duration::from_secs_f64(secs));
            }
            "--os-sandbox" => { limits.os_mode = crate::os_sandbox::OsMode::parse(val)?; }
            "--max-memory" => {
                // Лише розбір: чи підтримує ОС ліміт — перевіряє `Limits::check_supported`
                // (інакше розбір прапорців, а з ним і тест, залежав би від ОС).
                let mb: usize = val.and_then(|v| v.parse().ok()).filter(|m: &usize| *m > 0)
                    .ok_or("--max-memory=МБ: потрібне додатне ціле число")?;
                limits.max_memory = Some(mb * 1024 * 1024);
            }
            _ => rest.push(a.clone()),
        }
    }
    if sandbox && !all { perms = deny_base; }
    Ok((rest, perms, limits))
}

// ------------------------------------------------------------------ ліміти: вартовий
/// Резидентна пам'ять процесу в байтах. Linux: `VmRSS` з `/proc/self/status`; macOS: `ps`.
/// (Раніше я рахував виділення власним глобальним алокатором, але той коштував ≈12 % швидкості
/// навіть із вимкненим лімітом і вносив `unsafe`; вимірювання RSS не чіпає гарячий шлях.)
pub fn current_rss_bytes() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let kb: usize = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?
            .split_whitespace().next()?.parse().ok()?;
        return Some(kb * 1024);
    }
    #[cfg(target_os = "macos")]
    {
        // Напряму з ядра (Mach), без запуску `ps`: після `sandbox_init` (ОС-ізоляція) процес не може
        // запускати інші процеси, а вартовий пам'яті живе в тому ж процесі.
        if let Some(b) = mach_resident_bytes() { return Some(b); }
        let out = std::process::Command::new("ps").args(["-o", "rss=", "-p", &std::process::id().to_string()]).output().ok()?;
        let kb: usize = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        return Some(kb * 1024);
    }
    #[allow(unreachable_code)]
    None
}

/// macOS: `resident_size` із `task_info(MACH_TASK_BASIC_INFO)` власного процесу.
#[cfg(target_os = "macos")]
fn mach_resident_bytes() -> Option<usize> {
    #[repr(C)]
    struct TimeValue { seconds: i32, microseconds: i32 }
    #[repr(C)]
    struct MachTaskBasicInfo {
        virtual_size: u64, resident_size: u64, resident_size_max: u64,
        user_time: TimeValue, system_time: TimeValue, policy: i32, suspend_count: i32,
    }
    extern "C" {
        static mach_task_self_: u32;
        fn task_info(task: u32, flavor: u32, info: *mut i32, count: *mut u32) -> i32;
    }
    const MACH_TASK_BASIC_INFO: u32 = 20;
    let mut info: MachTaskBasicInfo = unsafe { std::mem::zeroed() };
    let mut count = (std::mem::size_of::<MachTaskBasicInfo>() / 4) as u32; // 12
    let kr = unsafe { task_info(mach_task_self_, MACH_TASK_BASIC_INFO, &mut info as *mut MachTaskBasicInfo as *mut i32, &mut count) };
    if kr == 0 && info.resident_size > 0 { Some(info.resident_size as usize) } else { None }
}

/// Чи підтримується `--max-memory` на цій ОС.
pub fn memory_limit_supported() -> bool { cfg!(any(target_os = "linux", target_os = "macos")) }

/// Запускає вартового. Код виходу: 124 — вичерпано час, 137 — перевищено пам'ять.
pub fn start_watchdog(limits: Limits) {
    if limits.timeout.is_none() && limits.max_memory.is_none() { return; }
    let start = Instant::now();
    // на macOS кожне вимірювання — запуск `ps`, тож рідше
    let tick = if cfg!(target_os = "macos") { Duration::from_millis(100) } else { Duration::from_millis(10) };
    let _ = std::thread::Builder::new().name("oberih-watchdog".into()).spawn(move || loop {
        std::thread::sleep(tick);
        if let Some(t) = limits.timeout {
            if start.elapsed() >= t {
                eprintln!("[sandbox] ліміт часу вичерпано ({:.1} с): виконання перервано", t.as_secs_f64());
                std::process::exit(124);
            }
        }
        if let Some(m) = limits.max_memory {
            if let Some(used) = current_rss_bytes() {
                if used > m {
                    eprintln!("[sandbox] ліміт пам'яті перевищено ({} МБ > {} МБ): виконання перервано", used / (1024 * 1024), m / (1024 * 1024));
                    std::process::exit(137);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oberih_sbx_{}_{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn list(v: &[&str]) -> Grant { Grant::List(v.iter().map(|s| s.to_string()).collect()) }
    fn s(p: &Path) -> String { p.to_string_lossy().into_owned() }

    #[test]
    fn path_grants_allow_inside_and_deny_outside_including_traversal() {
        let allowed = tmp("a"); let other = tmp("b");
        std::fs::write(allowed.join("f.txt"), "x").unwrap();
        std::fs::write(other.join("secret.txt"), "s").unwrap();
        let g = list(&[&s(&allowed)]);
        assert!(check_path(&g, &s(&allowed.join("f.txt")), "читання", "--allow-read").is_ok());
        assert!(check_path(&g, &s(&allowed.join("новий.txt")), "запису", "--allow-write").is_ok(), "неіснуючий файл у дозволеній теці");
        assert!(check_path(&g, &s(&allowed.join("a/b/c.txt")), "запису", "--allow-write").is_ok(), "глибокий неіснуючий шлях у дозволеній теці");
        assert!(check_path(&g, &s(&other.join("secret.txt")), "читання", "--allow-read").is_err());
        // `..` не дозволяє вибратись із теки
        assert!(check_path(&g, &format!("{}/../{}/secret.txt", s(&allowed), other.file_name().unwrap().to_string_lossy()), "читання", "--allow-read").is_err());
        assert!(check_path(&g, &format!("{}/x/../../zzz", s(&allowed)), "запису", "--allow-write").is_err());
        // префікс імені не є вкладеністю: /tmp/a_evil не всередині /tmp/a
        let evil = PathBuf::from(format!("{}_evil", s(&allowed)));
        std::fs::create_dir_all(&evil).unwrap();
        assert!(check_path(&g, &s(&evil.join("f")), "запису", "--allow-write").is_err());
        assert!(check_path(&Grant::None, "x", "читання", "--allow-read").is_err());
        assert!(check_path(&Grant::All, "/etc/passwd", "читання", "--allow-read").is_ok());
        for d in [allowed, other, evil] { let _ = std::fs::remove_dir_all(d); }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_inside_the_allowed_dir_cannot_escape_it() {
        let allowed = tmp("s1"); let outside = tmp("s2");
        std::fs::write(outside.join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(&outside, allowed.join("link")).unwrap();
        let g = list(&[&s(&allowed)]);
        assert!(check_path(&g, &s(&allowed.join("link/secret")), "читання", "--allow-read").is_err(), "симлінк назовні має відхилятись");
        assert!(check_path(&g, &s(&allowed.join("link/new")), "запису", "--allow-write").is_err());
        for d in [allowed, outside] { let _ = std::fs::remove_dir_all(d); }
    }

    #[test]
    fn network_grants_match_host_or_host_port_case_insensitively() {
        let g = list(&["API.example.com", "127.0.0.1:8080"]);
        assert!(check_net_url(&g, "https://api.example.com/v1/x").is_ok());
        assert!(check_net_url(&g, "http://127.0.0.1:8080/").is_ok());
        assert!(check_net_url(&g, "http://127.0.0.1:9090/").is_err(), "інший порт");
        assert!(check_net_url(&g, "http://evil.com/").is_err());
        assert!(check_net_url(&g, "http://api.example.com.evil.com/").is_err(), "суфікс-підміна не проходить");
        assert!(check_net_url(&list(&["*"]), "http://anything/").is_ok());
        assert!(check_net_url(&Grant::None, "http://127.0.0.1/").is_err());
        assert!(check_net_url(&g, "not a url").is_err());
    }

    #[test]
    fn flags_are_stripped_and_switch_to_deny_by_default() {
        let a = |v: &[&str]| -> Vec<String> { v.iter().map(|x| x.to_string()).collect() };
        // без прапорців: усе дозволено, аргументи не змінюються
        let (rest, p, l) = extract_flags(&a(&["run", "f.obh", "arg"])).unwrap();
        assert_eq!(rest, a(&["run", "f.obh", "arg"]));
        assert!(!p.sandboxed && l.timeout.is_none() && l.max_memory.is_none());
        // --sandbox: усе заборонено
        let (rest, p, _) = extract_flags(&a(&["run", "--sandbox", "f.obh"])).unwrap();
        assert_eq!(rest, a(&["run", "f.obh"]));
        assert!(p.sandboxed && p.read == Grant::None && p.net == Grant::None && !p.stdin);
        // --allow-*: заборонено все, крім названого
        let (_, p, _) = extract_flags(&a(&["--allow-read=/a,/b", "--allow-net", "--allow-env=HOME"])).unwrap();
        assert!(p.sandboxed);
        assert_eq!(p.read, list(&["/a", "/b"]));
        assert_eq!(p.net, Grant::All);
        assert_eq!(p.env, list(&["HOME"]));
        assert_eq!(p.write, Grant::None);
        // --allow-all перебиває
        let (_, p, _) = extract_flags(&a(&["--sandbox", "--allow-all"])).unwrap();
        assert!(!p.sandboxed);
        // ліміти
        let (_, _, l) = extract_flags(&a(&["--timeout=2.5", "--max-memory=64"])).unwrap();
        assert_eq!(l.timeout, Some(Duration::from_millis(2500)));
        assert_eq!(l.max_memory, Some(64 * 1024 * 1024));
        for bad in ["--timeout=0", "--timeout=abc", "--timeout", "--max-memory=0", "--max-memory=x"] {
            assert!(extract_flags(&a(&[bad])).is_err(), "{bad}");
        }
    }

    #[test]
    fn imports_are_confined_to_the_program_directory_in_sandbox_mode() {
        // Перевірка логіки напряму (глобальні дозволи тут не чіпаємо).
        let root = tmp("imp"); let other = tmp("imp2");
        std::fs::write(root.join("m.obh"), "").unwrap(); std::fs::write(other.join("m.obh"), "").unwrap();
        let p = Permissions { import_root: Some(root.clone()), ..Permissions::deny_all() };
        let ok = |path: &Path| -> bool {
            let target = canon_target(&path.to_string_lossy()).unwrap();
            target.starts_with(canon_dir(&p.import_root.as_ref().unwrap().to_string_lossy()))
        };
        assert!(ok(&root.join("m.obh")));
        assert!(!ok(&other.join("m.obh")));
        assert!(!ok(&root.join("../").join(other.file_name().unwrap()).join("m.obh")));
        for d in [root, other] { let _ = std::fs::remove_dir_all(d); }
    }

    #[test]
    fn every_os_touching_builtin_is_classified() {
        // Нова файлова/мережева/системна вбудована функція без запису в GUARDED = дірка в пісочниці.
        let markers = ["std::fs::", "fs::read", "fs::write", "File::", "std::env::", "stdin()", "TcpStream", "TcpListener", "http_request", "http_server::", "Command::new"];
        let mut missing = Vec::new();
        for (file, src) in [("stdlib.rs", include_str!("stdlib.rs")), ("stdlib_ext.rs", include_str!("stdlib_ext.rs")), ("regex_ops.rs", include_str!("regex_ops.rs")), ("stdlib_crypto.rs", include_str!("stdlib_crypto.rs")), ("stdlib_bytes.rs", include_str!("stdlib_bytes.rs"))] {
            // розбиваємо на гілки match: рядок виду `        "name" => {` або `        "a" | "b" =>`
            let mut arms: Vec<(Vec<String>, String)> = Vec::new();
            for line in src.lines() {
                let t = line.trim_start();
                let indent = line.len() - t.len();
                if indent == 8 && t.starts_with('"') && t.contains("=>") {
                    let head = t.split("=>").next().unwrap();
                    let names: Vec<String> = head.split('|').map(|x| x.trim().trim_matches('"').to_string()).collect();
                    arms.push((names, String::new()));
                } else if let Some(last) = arms.last_mut() { last.1.push_str(line); last.1.push('\n'); }
            }
            for (names, body) in arms {
                if markers.iter().any(|m| body.contains(m)) {
                    for n in names {
                        if !n.is_empty() && n.chars().all(|c| c.is_alphanumeric() || c == '_') && !GUARDED.contains(&n.as_str()) && !OS_READING_BUT_ALLOWED.contains(&n.as_str()) {
                            missing.push(format!("{}::{}", file, n));
                        }
                    }
                }
            }
        }
        assert!(missing.is_empty(), "вбудовані функції торкаються ОС, але не входять до sandbox::GUARDED: {missing:?}");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn resident_memory_is_measurable_and_grows_with_allocation() {
        let first = current_rss_bytes().expect("RSS має вимірюватись на цій ОС");
        assert!(first > 1024 * 1024, "{first}");
        // macOS: на CI-раннері RSS (`ps`) не реагує на виділення навіть 64 МБ неповторюваних даних
        // (два прогони поспіль: «до» == «після» з точністю до сторінки; ядро стискає/витісняє
        // сторінки під тиском пам'яті). Тут перевіряємо лише, що значення вимірюється й правдоподібне;
        // чи спрацьовує `--max-memory` насправді, перевіряє e2e-тест із реальною «бомбою».
        // Linux: /proc дає точне значення, тож ріст вимагаємо строго.
        #[cfg(target_os = "linux")]
        {
            let before = current_rss_bytes().unwrap();
            let mut big = vec![0u8; 64 * 1024 * 1024];
            let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
            for chunk in big.chunks_mut(8) {
                x ^= x << 13; x ^= x >> 7; x ^= x << 17;
                let b = x.to_le_bytes();
                chunk.copy_from_slice(&b[..chunk.len()]);
            }
            std::hint::black_box(&big);
            let after = current_rss_bytes().unwrap();
            assert!(after >= before + 32 * 1024 * 1024, "RSS не зріс: {before} -> {after}");
        }
    }
}
