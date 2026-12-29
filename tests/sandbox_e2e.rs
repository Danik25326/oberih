//! Наскрізні тести пісочниці: справжній бінарник `oberih run` із прапорцями дозволів і лімітів.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_oberih");

struct Out { code: i32, stdout: String, stderr: String, took: Duration }

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("oberih_sbx_e2e_{}_{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run(script: &Path, flags: &[&str], envs: &[(&str, &str)]) -> Out {
    let t = Instant::now();
    let mut cmd = Command::new(BIN);
    cmd.arg("run").args(flags).arg(script).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in envs { cmd.env(k, v); }
    let mut child = cmd.spawn().unwrap();
    let (mut so, mut se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let h1 = std::thread::spawn(move || { let mut s = String::new(); std::io::Read::read_to_string(&mut so, &mut s).ok(); s });
    let h2 = std::thread::spawn(move || { let mut s = String::new(); std::io::Read::read_to_string(&mut se, &mut s).ok(); s });
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() { break s; }
        if Instant::now() > deadline { child.kill().ok(); panic!("процес завис (>30 с): {:?}", flags); }
        std::thread::sleep(Duration::from_millis(10));
    };
    Out { code: status.code().unwrap_or(-1), stdout: h1.join().unwrap(), stderr: h2.join().unwrap(), took: t.elapsed() }
}

/// Шлях для вставки в рядковий літерал Oberih: зворотні скісні там — початок escape-послідовності
/// (`\U`, `\R`… губляться), тож на Windows потрібні прямі (їх Windows теж приймає).
fn lit(p: &Path) -> String { p.display().to_string().replace('\\', "/") }

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, format!("fn main() -> Number {{\n{body}\n    return 0\n}}\n")).unwrap();
    p
}

fn read_script(dir: &Path, target: &Path) -> PathBuf {
    script(dir, "read.obh", &format!("    let r = readFile(\"{}\")\n    match r {{\n        Ok(t) => println(\"ПРОЧИТАНО:\" + t),\n        Err(e) => println(\"ПОМИЛКА:\" + e)\n    }}", lit(target)))
}

#[test]
fn without_flags_everything_is_allowed_as_before() {
    let d = tmp("default");
    let f = d.join("data.txt"); std::fs::write(&f, "hello").unwrap();
    let o = run(&read_script(&d, &f), &[], &[]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("ПРОЧИТАНО:hello"), "{}", o.stdout);
}

#[test]
fn sandbox_denies_reading_files_and_the_program_cannot_swallow_the_error() {
    let d = tmp("deny_read");
    let f = d.join("secret.txt"); std::fs::write(&f, "TOP-SECRET").unwrap();
    let o = run(&read_script(&d, &f), &["--sandbox"], &[]);
    assert_ne!(o.code, 0, "читання має бути заборонено");
    assert!(o.stderr.contains("Permission denied") && o.stderr.contains("--allow-read"), "{}", o.stderr);
    assert!(!o.stdout.contains("TOP-SECRET") && !o.stderr.contains("TOP-SECRET"), "вміст не мав потрапити у вивід");
    assert!(!o.stdout.contains("ПОМИЛКА:"), "відмова фатальна: match по Err її не перехоплює");
}

#[test]
fn allow_read_is_limited_to_the_listed_directory_and_blocks_traversal() {
    let d = tmp("allow_read");
    let ok_dir = d.join("pub"); let bad_dir = d.join("private");
    std::fs::create_dir_all(&ok_dir).unwrap(); std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::write(ok_dir.join("a.txt"), "open").unwrap();
    std::fs::write(bad_dir.join("b.txt"), "closed").unwrap();
    let flag = format!("--allow-read={}", ok_dir.display());
    let o = run(&read_script(&d, &ok_dir.join("a.txt")), &[&flag], &[]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("ПРОЧИТАНО:open"));
    let o = run(&read_script(&d, &bad_dir.join("b.txt")), &[&flag], &[]);
    assert_ne!(o.code, 0); assert!(o.stderr.contains("Permission denied"));
    // обхід через `..` усередині дозволеної теки
    let sneaky = format!("{}/../private/b.txt", ok_dir.display());
    let o = run(&read_script(&d, Path::new(&sneaky)), &[&flag], &[]);
    assert_ne!(o.code, 0, "`..` не має вивести за межі: {}", o.stdout);
    assert!(!o.stdout.contains("closed"));
}

#[test]
fn write_needs_its_own_permission_and_read_permission_does_not_imply_it() {
    let d = tmp("write");
    let target = d.join("out.txt");
    let s = script(&d, "w.obh", &format!("    let r = writeFile(\"{}\", \"data\")\n    println(\"записано\")", lit(&target)));
    let o = run(&s, &["--allow-read"], &[]);
    assert_ne!(o.code, 0); assert!(o.stderr.contains("--allow-write"), "{}", o.stderr);
    assert!(!target.exists());
    let flag = format!("--allow-write={}", d.display());
    let o = run(&s, &[&flag], &[]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "data");
}

#[test]
fn environment_and_stdin_are_denied_unless_allowed_by_name() {
    let d = tmp("env");
    let s = script(&d, "e.obh", "    println(toString(env(\"SBX_ALLOWED\")))\n    println(toString(env(\"SBX_SECRET\")))");
    let o = run(&s, &["--allow-env=SBX_ALLOWED"], &[("SBX_ALLOWED", "yes"), ("SBX_SECRET", "no")]);
    assert_ne!(o.code, 0);
    assert!(o.stdout.contains("yes"), "дозволену змінну прочитано: {}", o.stdout);
    assert!(o.stderr.contains("SBX_SECRET") && o.stderr.contains("Permission denied"), "{}", o.stderr);
    assert!(!o.stdout.contains("no)") && !o.stderr.contains("=no"), "значення недозволеної змінної не витікає");
    let s = script(&d, "i.obh", "    let l = readLine()\n    println(\"ok\")");
    assert_ne!(run(&s, &["--sandbox"], &[]).code, 0);
}

#[test]
fn network_is_denied_before_any_connection_and_allowed_per_host() {
    let d = tmp("net");
    let s = script(&d, "n.obh", "    let r = httpGet(\"http://example.com/\", 2)\n    println(\"ВИКОНАНО\")");
    let o = run(&s, &["--sandbox"], &[]);
    assert_ne!(o.code, 0); assert!(o.stderr.contains("--allow-net"), "{}", o.stderr);
    assert!(!o.stdout.contains("ВИКОНАНО"));
    assert!(o.took < Duration::from_secs(2), "відмова без звернення до мережі: {:?}", o.took);
    // дозволений лише інший хост — цей усе одно заборонено
    let o = run(&s, &["--allow-net=api.other.test"], &[]);
    assert_ne!(o.code, 0); assert!(o.stderr.contains("Permission denied"));
    // `serve` на дозволеній адресі
    let s2 = script(&d, "s.obh", "    println(\"старт\")");
    assert_eq!(run(&s2, &["--allow-net=127.0.0.1"], &[]).code, 0, "програма без мережі не страждає");
}

#[test]
fn import_outside_the_program_directory_is_refused_in_sandbox_mode() {
    let d = tmp("imp");
    let prog_dir = d.join("prog"); let lib_dir = d.join("lib");
    std::fs::create_dir_all(&prog_dir).unwrap(); std::fs::create_dir_all(&lib_dir).unwrap();
    std::fs::write(lib_dir.join("evil.obh"), "fn evil() -> Number {\n    return 1\n}\n").unwrap();
    std::fs::write(prog_dir.join("near.obh"), "fn near() -> Number {\n    return 2\n}\n").unwrap();
    let mk = |imp: &str| { let p = prog_dir.join("main.obh"); std::fs::write(&p, format!("import \"{imp}\"\nfn main() -> Number {{\n    return 0\n}}\n")).unwrap(); p };
    assert_eq!(run(&mk("near.obh"), &["--sandbox"], &[]).code, 0, "імпорт із теки програми дозволено");
    let o = run(&mk("../lib/evil.obh"), &["--sandbox"], &[]);
    assert_ne!(o.code, 0); assert!(o.stderr.contains("Permission denied"), "{}{}", o.stdout, o.stderr);
    assert_eq!(run(&mk("../lib/evil.obh"), &[], &[]).code, 0, "без пісочниці — як раніше");
}

#[test]
fn timeout_kills_an_infinite_loop_with_exit_code_124() {
    let d = tmp("timeout");
    let s = script(&d, "loop.obh", "    let i = 0\n    while (true) {\n        i = i + 1\n    }");
    let o = run(&s, &["--timeout=1"], &[]);
    assert_eq!(o.code, 124, "{}", o.stderr);
    assert!(o.stderr.contains("ліміт часу"), "{}", o.stderr);
    assert!(o.took < Duration::from_secs(4), "{:?}", o.took);
    // контроль: швидка програма під тим самим лімітом завершується нормально
    let fast = script(&d, "fast.obh", "    println(\"ок\")");
    let o = run(&fast, &["--timeout=5"], &[]);
    assert_eq!(o.code, 0); assert!(o.stdout.contains("ок"));
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[test]
fn memory_limit_is_a_clear_error_where_unsupported() {
    let d = tmp("memwin");
    let ok = script(&d, "ok.obh", "    println(\"ок\")");
    let o = run(&ok, &["--max-memory=128"], &[]);
    assert_eq!(o.code, 2, "stderr: {}", o.stderr);
    assert!(o.stderr.contains("--max-memory"), "{}", o.stderr);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn memory_limit_kills_an_allocation_bomb_with_exit_code_137() {
    let d = tmp("mem");
    let s = script(&d, "bomb.obh", "    let l = []\n    let chunk = strRepeat(\"x\", 100000)\n    while (true) {\n        append(l, chunk + toString(len(l)))\n    }");
    let o = run(&s, &["--max-memory=128", "--timeout=30"], &[]);
    assert_eq!(o.code, 137, "stderr: {} stdout: {}", o.stderr, o.stdout);
    assert!(o.stderr.contains("ліміт пам'яті"), "{}", o.stderr);
    // контроль: скромна програма під тим самим лімітом працює
    let ok = script(&d, "ok.obh", "    let l = []\n    let i = 0\n    while (i < 1000) {\n        append(l, i)\n        i = i + 1\n    }\n    println(toString(len(l)))");
    let o = run(&ok, &["--max-memory=128"], &[]);
    assert_eq!(o.code, 0, "{}", o.stderr); assert!(o.stdout.contains("1000"));
}

#[test]
fn program_arguments_are_clean_of_sandbox_flags() {
    let d = tmp("args");
    let s = script(&d, "a.obh", "    println(toString(args()))");
    let flag = format!("--allow-read={}", d.display());
    let out = Command::new(BIN).arg("run").arg(&flag).arg("--sandbox").arg("--allow-all").arg(&s).arg("x").arg("y").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("x") && text.contains("y"), "{text}");
    assert!(!text.contains("allow") && !text.contains("sandbox") && !text.contains(&d.display().to_string()), "прапорці не мають потрапляти в args(): {text}");
}


#[test]
fn permissions_also_apply_inside_parallel_workers() {
    // Пісочниця глобальна для процесу: функція, що виконується в робочому потоці parallelMap,
    // не може читати те, що заборонено основній програмі.
    let d = tmp("par");
    let secret = d.join("secret.txt"); std::fs::write(&secret, "TOP-SECRET").unwrap();
    let p = d.join("par.obh");
    std::fs::write(&p, format!(
        "fn peek(n: Number) -> String {{\n    let r = readFile(\"{}\")\n    return toString(r)\n}}\nfn main() -> Number {{\n    let r = parallelMap(peek, [1, 2])\n    for (x in r) {{\n        match x {{\n            Ok(v) => println(\"ПРОЧИТАНО \" + v),\n            Err(e) => println(\"ВІДМОВА \" + e)\n        }}\n    }}\n    return 0\n}}\n",
        secret.display().to_string().replace('\\', "/"))).unwrap();
    let o = run(&p, &["--sandbox"], &[]);
    assert!(!o.stdout.contains("TOP-SECRET") && !o.stderr.contains("TOP-SECRET"), "вміст не мав потрапити у вивід: {}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("Permission denied"), "{}{}", o.stdout, o.stderr);
    // контроль: з дозволом воркер читає
    let flag = format!("--allow-read={}", d.display());
    let o = run(&p, &[&flag], &[]);
    assert!(o.stdout.contains("TOP-SECRET"), "{}{}", o.stdout, o.stderr);
}

// ----- ізоляція на рівні ОС (Linux: Landlock+seccomp, macOS: Seatbelt): сирі спроби ПОВЗ мовну пісочницю -----

/// Запускає службову `os-sandbox-selftest`: вона застосовує ОС-ізоляцію й напряму (std::fs,
/// TcpStream, Command) пробує читати/писати/підключатись/запускати процес.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn probe(flags: &[&str], read: &Path, write: &Path) -> Option<std::collections::HashMap<String, String>> {
    let o = Command::new(BIN).arg("os-sandbox-selftest").args(flags).arg(read).arg(write)
        .stdin(Stdio::null()).output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout).to_string();
    if !o.status.success() { panic!("selftest: {}{}", text, String::from_utf8_lossy(&o.stderr)); }
    Some(text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod os_level {
    use super::*;

    /// Ядро без Landlock/seccomp (старе, обмежений контейнер): тести ОС-рівня пропускаються.
    fn kernel_supports() -> bool {
        let d = tmp("oskernel");
        let f = d.join("f.txt"); std::fs::write(&f, "x").unwrap();
        let o = Command::new(BIN).arg("os-sandbox-selftest").args(["--sandbox", "--os-sandbox=require"]).arg(&f).arg(d.join("w"))
            .output().unwrap();
        if !o.status.success() {
            // Linux: старе ядро/обмежений контейнер — пропускаємо. macOS: Seatbelt має працювати завжди, тож це збій.
            assert!(cfg!(target_os = "linux"), "Seatbelt не застосувався на macOS: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
            eprintln!("пропущено: ядро не дозволяє ОС-ізоляцію: {}", String::from_utf8_lossy(&o.stderr));
        }
        o.status.success()
    }

    #[test]
    fn kernel_blocks_raw_file_net_and_exec_access_under_sandbox() {
        if !kernel_supports() { return; }
        let d = tmp("osdeny");
        let secret = d.join("secret.txt"); std::fs::write(&secret, "TOP-SECRET").unwrap();
        let r = probe(&["--sandbox"], &secret, &d.join("w.txt")).unwrap();
        assert_eq!(r["read"], "denied", "{r:?}");
        assert_eq!(r["write"], "denied", "{r:?}");
        assert_eq!(r["connect"], "denied", "{r:?}");
        assert_eq!(r["exec"], "denied", "{r:?}");
        assert_eq!(r["thread"], "ok", "потоки (потрібні VM) мають працювати: {r:?}");
        assert!(!d.join("w.txt").exists());
    }

    #[test]
    fn kernel_allows_exactly_what_the_flags_grant() {
        if !kernel_supports() { return; }
        let d = tmp("osallow");
        let (ok_dir, other) = (d.join("ok"), d.join("other"));
        std::fs::create_dir_all(&ok_dir).unwrap(); std::fs::create_dir_all(&other).unwrap();
        std::fs::write(ok_dir.join("a.txt"), "A").unwrap(); std::fs::write(other.join("s.txt"), "S").unwrap();
        let rd = format!("--allow-read={}", ok_dir.display());
        let wr = format!("--allow-write={}", ok_dir.display());

        let r = probe(&[&rd], &ok_dir.join("a.txt"), &ok_dir.join("w.txt")).unwrap();
        assert_eq!((r["read"].as_str(), r["write"].as_str()), ("ok", "denied"), "{r:?}");
        let r = probe(&[&rd], &other.join("s.txt"), &ok_dir.join("w.txt")).unwrap();
        assert_eq!(r["read"], "denied", "{r:?}");
        let r = probe(&[&rd, &wr], &ok_dir.join("a.txt"), &ok_dir.join("w2.txt")).unwrap();
        assert_eq!((r["read"].as_str(), r["write"].as_str()), ("ok", "ok"), "{r:?}");
        let r = probe(&[&rd, &wr], &ok_dir.join("a.txt"), &other.join("w3.txt")).unwrap();
        assert_eq!(r["write"], "denied", "{r:?}");
        assert!(!other.join("w3.txt").exists());
        let r = probe(&["--allow-net"], &other.join("s.txt"), &other.join("w4.txt")).unwrap();
        assert_eq!((r["connect"].as_str(), r["read"].as_str(), r["exec"].as_str()), ("ok", "denied", "denied"), "{r:?}");
    }

    #[test]
    fn off_and_no_flags_leave_the_process_unrestricted() {
        let d = tmp("osoff");
        let f = d.join("f.txt"); std::fs::write(&f, "x").unwrap();
        let r = probe(&["--sandbox", "--os-sandbox=off"], &f, &d.join("w.txt")).unwrap();
        assert_eq!((r["read"].as_str(), r["write"].as_str(), r["exec"].as_str()), ("ok", "ok", "ok"), "{r:?}");
        let r = probe(&[], &f, &d.join("w2.txt")).unwrap();
        assert_eq!(r["exec"], "ok", "без прапорців пісочниці ОС-шар не вмикається: {r:?}");
    }

    #[test]
    fn a_real_program_still_works_under_the_os_layer() {
        // Мовний шар + ядро разом: програма рахує, пише в дозволену теку й не бачить решти.
        let d = tmp("osprog");
        let out = d.join("out"); std::fs::create_dir_all(&out).unwrap();
        let p = script(&d, "p.obh", &format!("    writeFile(\"{}/r.txt\", \"ok\")\n    println(\"готово\")", out.display()));
        let w = format!("--allow-write={}", out.display());
        let o = run(&p, &["--sandbox", &w, "--os-sandbox=auto"], &[]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        assert!(o.stdout.contains("готово"), "{}", o.stdout);
        assert_eq!(std::fs::read_to_string(out.join("r.txt")).unwrap(), "ok");
    }

    #[test]
    fn require_mode_is_a_usage_error_for_a_bad_value() {
        let d = tmp("osbad");
        let p = script(&d, "p.obh", "    println(\"x\")");
        let o = run(&p, &["--os-sandbox=maybe"], &[]);
        assert_eq!(o.code, 2, "{}", o.stderr);
        assert!(o.stderr.contains("--os-sandbox"), "{}", o.stderr);
    }
}

#[cfg(windows)]
mod os_level_windows {
    use super::*;

    #[test]
    fn job_object_blocks_child_processes_but_not_threads() {
        let d = tmp("oswin");
        let f = d.join("f.txt"); std::fs::write(&f, "x").unwrap();
        let r = probe(&["--sandbox"], &f, &d.join("w.txt")).unwrap();
        assert_eq!(r["exec"], "denied", "Job Object мав заборонити дочірній процес: {r:?}");
        assert_eq!(r["thread"], "ok", "{r:?}");
        let r = probe(&["--sandbox", "--os-sandbox=off"], &f, &d.join("w2.txt")).unwrap();
        assert_eq!(r["exec"], "ok", "з --os-sandbox=off обмежень немає: {r:?}");
        let r = probe(&[], &f, &d.join("w3.txt")).unwrap();
        assert_eq!(r["exec"], "ok", "без прапорців пісочниці ОС-шар не вмикається: {r:?}");
    }

    #[test]
    fn require_fails_loudly_because_files_and_network_are_not_kernel_enforced() {
        let d = tmp("osreq");
        let p = script(&d, "p.obh", "    println(\"x\")");
        let o = run(&p, &["--sandbox", "--os-sandbox=require"], &[]);
        assert_eq!(o.code, 2, "{}", o.stderr);
        assert!(o.stderr.contains("Windows"), "{}", o.stderr);
        // а в режимі за замовчуванням програма працює й без зайвих попереджень
        let o = run(&p, &["--sandbox"], &[]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        assert!(!o.stderr.contains("ОС-ізоляція неповна"), "{}", o.stderr);
    }
}

#[cfg(not(windows))]
#[test]
fn appcontainer_mode_is_windows_only_and_fails_loudly_elsewhere() {
    let d = tmp("appc_other");
    let p = script(&d, "p.obh", "    println(\"x\")");
    let o = run(&p, &["--sandbox", "--os-sandbox=appcontainer"], &[]);
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("Windows"), "{}", o.stderr);
}

/// Режим `--os-sandbox=appcontainer` — опційний і перевіряється лише тут (на Windows CI).
#[cfg(windows)]
mod appcontainer {
    use super::*;

    #[test]
    fn program_runs_inside_the_container_and_output_reaches_us() {
        let d = tmp("appc_run");
        let p = script(&d, "p.obh", "    println(\"готово-в-контейнері\")");
        let o = run(&p, &["--sandbox", "--os-sandbox=appcontainer"], &[]);
        assert_eq!(o.code, 0, "stdout={} stderr={}", o.stdout, o.stderr);
        assert!(o.stdout.contains("готово-в-контейнері"), "{}{}", o.stdout, o.stderr);
    }

    #[test]
    fn kernel_closes_files_and_network_in_the_container() {
        let d = tmp("appc_probe");
        let secret = d.join("secret.txt");
        std::fs::write(&secret, "x").unwrap();
        let r = probe(&["--sandbox", "--os-sandbox=appcontainer"], &secret, &d.join("w.txt")).unwrap();
        assert_eq!(r["read"], "denied", "AppContainer мав закрити читання: {r:?}");
        assert_eq!(r["write"], "denied", "AppContainer мав закрити запис: {r:?}");
        assert_eq!(r["connect"], "denied", "без capability мережі з'єднань бути не може: {r:?}");
        assert_eq!(r["exec"], "denied", "{r:?}");
        assert_eq!(r["thread"], "ok", "{r:?}");
    }

    #[test]
    fn granted_folders_are_visible_and_the_rest_is_not_and_acls_are_restored() {
        let d = tmp("appc_grant");
        let ok_dir = d.join("ok"); std::fs::create_dir_all(&ok_dir).unwrap();
        let allowed = ok_dir.join("a.txt"); std::fs::write(&allowed, "x").unwrap();
        let secret = d.join("secret.txt"); std::fs::write(&secret, "x").unwrap();
        let flag = format!("--allow-read={}", ok_dir.display());
        let r = probe(&["--sandbox", &flag, "--os-sandbox=appcontainer"], &allowed, &d.join("w.txt")).unwrap();
        assert_eq!(r["read"], "ok", "дозволену теку видно: {r:?}");
        let r = probe(&["--sandbox", &flag, "--os-sandbox=appcontainer"], &secret, &d.join("w.txt")).unwrap();
        assert_eq!(r["read"], "denied", "поза дозволеною текою — ні: {r:?}");
        // після запуску тимчасові ACE знято: у DACL теки немає чужих SID профілів oberih
        let o = Command::new("icacls").arg(&ok_dir).output().unwrap();
        let acl = String::from_utf8_lossy(&o.stdout).to_string();
        assert!(!acl.contains("S-1-15-2-"), "ACE контейнера лишилась на теці:\n{acl}");
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[test]
fn os_sandbox_require_fails_loudly_where_unsupported() {
    let d = tmp("osreq");
    let p = script(&d, "p.obh", "    println(\"x\")");
    let o = run(&p, &["--sandbox", "--os-sandbox=require"], &[]);
    assert_eq!(o.code, 2, "{}", o.stderr);
}
