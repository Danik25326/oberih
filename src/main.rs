#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod bundle;
mod doc;
mod otel;
mod lexer;
mod parser;
mod compiler;
mod vm;
mod gc;
mod json;
mod http_client;
mod http_server;
mod logging;
mod metrics;
mod module_loader;
mod repl;
mod lsp;
#[cfg(test)]
mod fuzz_tests;
mod typechecker;
mod explain;
mod stdlib;
mod stdlib_ext;
mod regex;
mod regex_ops;
mod parallel;
mod resilience;
mod runtime;
mod jit;
mod jit1;
mod os_sandbox;
#[cfg(windows)]
mod appcontainer;
mod semver;
mod signing;
mod registry;
mod sandbox;
mod stdlib_crypto;
mod stdlib_bytes;
mod namespaces;
mod profiler;
mod debugger;
mod diagnostics;
mod formatter;
mod test_runner;
mod manifest;
mod deps;
mod docs_data;

use std::fs;
use std::path::Path;
use rustls;

fn enable_ansi_on_windows() {
    #[cfg(windows)]
    {
        // SetConsoleMode через std::process — без unsafe
        let _ = std::process::Command::new("cmd")
            .args(["/C", ""])
            .status();
        // Альтернативно — просто встановлюємо змінну середовища
        std::env::set_var("TERM", "xterm-256color");
    }
}

/// Стек потоку, у якому працює весь фронтенд (лексер, парсер, typechecker, компілятор,
/// форматер). Головний потік має лише 8 МіБ (Linux/macOS) чи 1 МіБ (Windows); разом з
/// `parser::MAX_AST_DEPTH` великий стек гарантує, що навіть гранично глибокий код не
/// переповнює стек. Стек резервується віртуально й фізично не займається, поки не потрібен.
pub const FRONTEND_STACK_SIZE: usize = 64 * 1024 * 1024;

fn main() {
    let worker = std::thread::Builder::new()
        .name("oberih-main".into())
        .stack_size(FRONTEND_STACK_SIZE)
        .spawn(real_main)
        .expect("не вдалось створити головний потік");
    if let Err(panic) = worker.join() {
        std::panic::resume_unwind(panic);
    }
}

fn real_main() {
    // Ініціалізуємо rustls crypto provider (ring) для HTTPS
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok(); // ok() — ігноруємо якщо вже встановлено

    enable_ansi_on_windows();
    let args: Vec<String> = std::env::args().collect();

    // Самодостатній виконуваний файл (`oberih build`): у власному хвості є вантаж — запускаємо його.
    if let Some(b) = bundle::embedded() {
        run_embedded(b, &args);
        return;
    }

    if args.len() < 2 {
        print_help();
        std::process::exit(1);
    }

    match args[1].as_str() {
        "run"      => {
            // Прапорці пісочниці (`--sandbox`, `--allow-*`, `--timeout`, `--max-memory`) вилучаються
            // з аргументів до того, як програма почне виконуватись.
            let (rest, mut perms, limits) = sandbox::extract_flags(&args).unwrap_or_else(|e| {
                eprintln!("{}", e);
                std::process::exit(2);
            });
            if let Err(e) = limits.check_supported() {
                eprintln!("{}", e);
                std::process::exit(2);
            }
            if perms.sandboxed {
                // `import` дозволено лише в межах теки точки входу.
                let entry = resolve_target_path(rest.get(2));
                perms.import_root = std::path::Path::new(&entry).parent()
                    .map(|p| if p.as_os_str().is_empty() { std::path::PathBuf::from(".") } else { p.to_path_buf() });
            }
            os_sandbox::set_mode(limits.os_mode);
            sandbox::set_program_args(rest.iter().skip(3).cloned().collect());
            sandbox::install(perms);
            sandbox::start_watchdog(limits);
            cmd_run(&rest)
        }
        // Службова: застосувати ОС-ізоляцію й СИРО (повз мовну пісочницю) спробувати прочитати,
        // записати, підключитись і запустити процес. Використовують e2e-тести.
        "os-sandbox-selftest" => cmd_os_selftest(&args),
        "build"    => cmd_build(&args),
        "check"    => cmd_check(&args),
        "debug"    => {
            if args.len() < 3 { eprintln!("Потрібен файл: oberih debug <файл.obh>"); std::process::exit(1); }
            std::env::set_var("OBERIH_NOJIT", "1");
            let path = resolve_target_path(args.get(2));
            debugger::enable(&std::fs::read_to_string(&path).unwrap_or_default());
            eprintln!("Дебагер Oberih (h — довідка). Зупинка на початку main.");
            let mut a = args.clone();
            a[1] = "run".to_string();
            cmd_run(&a)
        }
        "profile"  => {
            // Без JIT: нативний код не проходить через точку семплінгу.
            std::env::set_var("OBERIH_NOJIT", "1");
            let mut a = args.clone();
            a[1] = "run".to_string();
            PROFILE.store(true, std::sync::atomic::Ordering::Relaxed);
            cmd_run(&a)
        }
        "repl"     => repl::run_repl(),
        "lsp"      => std::process::exit(lsp::run()),
        "fmt"      => cmd_fmt(&args),
        "test"     => cmd_test(&args),
        "doc"      => cmd_doc(&args),
        "explain"  => cmd_explain(&args),
        "init"     => cmd_init(&args),
        "add"      => cmd_add(&args),
        "publish"  => exit_on(registry::cli_publish(&args)),
        "yank"     => exit_on(registry::cli_yank(&args)),
        "keygen"   => exit_on(registry::cli_keygen(&args)),
        "pubkey"   => exit_on(registry::cli_pubkey(&args)),
        "verify-registry" => exit_on(registry::cli_verify_registry(&args)),
        "revoke"   => exit_on(registry::cli_revoke(&args)),
        "owner-add" => exit_on(registry::cli_owner_add(&args)),
        "resign"   => exit_on(registry::cli_resign(&args)),
        "search"   => exit_on(registry::cli_search(&args)),
        "update"   => exit_on(registry::cli_update()),
        "docs"     => cmd_docs(&args),
        "tokens"   => cmd_tokens(&args),
        "ast"      => cmd_ast(&args),
        "bytecode" => cmd_bytecode(&args),
        "version" | "--version" | "-V" => {
            println!("Oberih {} (редакція мови {}) — власний рантайм, reference counting GC", env!("CARGO_PKG_VERSION"), manifest::EDITION)
        }
        "gc-stats" => {
            let stats = gc::gc_stats();
            println!("GC Statistics:");
            println!("  Всього алокацій:  {}", stats.total_allocs);
            println!("  Звільнено:        {}", stats.total_drops);
            println!("  Живих об'єктів:   {}", stats.live_objects);
        }
        "help" | "--help" | "-h" => print_help(),
        cmd => {
            eprintln!("Невідома команда: '{}'\n", cmd);
            print_help();
            std::process::exit(1);
        }
    }
}

fn print_help() {
    println!("Oberih — мова програмування з вбудованою стійкістю до збоїв");
    println!();
    println!("ВИКОРИСТАННЯ:");
    println!("  oberih <команда> <файл.obh> [аргументи]");
    println!("  oberih <команда>                  — у директорії з oberih.toml файл не потрібен");
    println!();
    println!("КОМАНДИ:");
    println!("  run      [файл]          Виконати програму");
    println!("           пісочниця: --sandbox | --allow-read[=теки] --allow-write[=теки] --allow-net[=хости]");
    println!("                      --allow-env[=імена] --allow-stdin; ліміти: --timeout=СЕК --max-memory=МБ");
    println!("                      --os-sandbox=auto|require|off  (ізоляція ядром Linux поверх мовної; типово auto)");
    println!("  profile  [файл]          Виконати з профайлером (власний час і кількість викликів функцій)");
    println!("  debug    [файл]          Інтерактивний дебагер (b/c/s/n/fin/p/locals/bt/l)");
    println!("  repl                     Інтерактивний режим");
    println!("  lsp                      Language Server (LSP) через stdin/stdout для редакторів");
    println!("  check    [файл]          Перевірити синтаксис і типи");
    println!("  build    [файл] [-o вихід] [прапорці пісочниці]   Зібрати один самодостатній виконуваний файл");
    println!("  fmt      <файл>          Форматувати код");
    println!("  doc      [--html] [--check] [-o тека] [файл|тека…]   Документація з /// і //! коментарів");
    println!("  test     [--filter текст] [файл|тека…]   Запустити тести (test \"назва\" {{ }} або fn test*; assertEq/assertNe/assert)");
    println!("  explain  [файл] [fn]     Показати дерево Shared Budget");
    println!("  tokens   <файл>          Показати токени");
    println!("  ast      <файл>          Показати AST");
    println!("  bytecode <файл>          Показати bytecode");
    println!("  init     [ім'я]          Створити новий проєкт (oberih.toml + src/main.obh)");
    println!("  add      <ім'я> ...      Додати залежність до oberih.toml (path, git або пакет з реєстру)");
    println!("  publish  [--registry <тека>] Опублікувати пакет у локальну копію реєстру (--dry-run — пробний)");
    println!("  yank     <ім'я> <версія>   Відкликати версію (--undo — повернути)");
    println!("  keygen   <файл>            Нова пара ключів Ed25519 для підпису пакетів");
    println!("  pubkey   <файл>            Публічний ключ за секретним файлом");
    println!("  verify-registry [тека]     Перевірити цілісність і підписи теки реєстру (для CI реєстру)");
    println!("  revoke   <ключ>            Відкликати ключ видавця в реєстрі (--registry, --reason)");
    println!("  owner-add <пакет> <ключ>   Додати власника пакета в реєстрі");
    println!("  resign   <пакет> --key ф   Перепідписати всі версії пакета чинним власником");
    println!("  search   [запит]           Пошук пакетів у реєстрі");
    println!("  update                     Переобрати найновіші версії залежностей і оновити oberih.lock");
    println!("  docs     [файл.md]       Згенерувати довідку по stdlib (stdout або файл)");
    println!("  version                  Версія");
    println!("  gc-stats                 Статистика garbage collector");
    println!();
    println!("ПАКЕТИ (oberih.toml):");
    println!("  oberih init my-app                          Новий проєкт у ./my-app");
    println!("  oberih add mathutils --path ../mathutils    Залежність за локальним шляхом");
    println!("  oberih add web --git <url> --branch main    Залежність з git-репозиторію");
    println!("  import \"mathutils/utils.obh\"                Імпорт з залежності за її ім'ям");
    println!();
    println!("ПРИКЛАДИ:");
    println!("  oberih run examples/cli_tool.obh");
    println!("  oberih test examples/cli_tool.obh");
    println!("  oberih explain examples/cli_tool.obh fetchHealth");
    println!("  oberih fmt examples/cli_tool.obh");
    println!("  oberih doc --html -o docs-out src/    Документація з /// коментарів");
}

// ---------------------------------------------------------------------------
// Команди
// ---------------------------------------------------------------------------

static PROFILE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn cmd_run(args: &[String]) {
    let path = resolve_target_path(args.get(2));
    let (src, program) = load_and_parse(&path);

    // Typechecker — попередження при run, помилки тільки при check
    if let Err(errs) = typechecker::Typechecker::new().check(&program) {
        // Фільтруємо — зупиняємо тільки на критичних помилках
        // Помилки поля на Unknown типі — це обмеження typechecker, не реальна помилка
        let critical: Vec<_> = errs.iter()
            .filter(|e| !e.message.contains("не-struct") || !e.message.contains("Number"))
            .collect();
        if !critical.is_empty() {
            let diags: Vec<diagnostics::Diagnostic> = critical.iter()
                .map(|e| diagnostics::Diagnostic::error(&e.message, e.line, e.col).with_source(&src))
                .collect();
            diagnostics::print_diagnostics(&diags);
            std::process::exit(1);
        }
    }

    // Compile
    let module = match compiler::Compiler::new().compile_program(&program) {
        Ok(m)  => m,
        Err(e) => {
            eprintln!("{}", diagnostics::explain_runtime_error(&e.to_string(), 0, 0));
            std::process::exit(1);
        }
    };

    // Другий шар ізоляції: замикаємо процес засобами ядра ПЕРЕД виконанням програми
    // (потік виконання, створений нижче, успадкує обмеження).
    os_sandbox::enforce();

    // Run. На окремому потоці з великим стеком — див. коментар при
    // vm::run_with_big_stack: типового стека головного потоку вистачає лише
    // на ~2500 рівнів рекурсії Oberih-функцій, що зависоко для практики.
    let profiling = PROFILE.load(std::sync::atomic::Ordering::Relaxed);
    let fn_names: Vec<String> = if profiling { module.functions.iter().map(|f| f.name.clone()).collect() } else { Vec::new() };
    let prof_handle = if profiling { Some(profiler::start()) } else { None };
    otel::init();
    let started = std::time::Instant::now();
    let (result, call_stack_str, err_line) = vm::run_with_big_stack(move || {
        let mut vm = vm::VM::new(module);
        let result = vm.run();
        let stack = vm.format_call_stack();
        (result, stack, vm.error_line())
    });
    otel::flush();
    if let Some(h) = prof_handle {
        eprint!("{}", profiler::report(h, &fn_names, started.elapsed()));
    }
    match result {
        Ok(vm::Value::Nil) | Ok(vm::Value::Num(_)) => {}
        Ok(v) => println!("{}", v),
        Err(vm::RuntimeError::General(msg)) => {
            let d = diagnostics::explain_runtime_error(&msg, err_line, 0);
            eprintln!("{}", d);
            if !call_stack_str.is_empty() {
                eprintln!("{}", call_stack_str);
            }
            std::process::exit(1);
        }
        Err(vm::RuntimeError::PropagateErr(v)) => {
            let d = diagnostics::explain_runtime_error(
                &format!("незахоплена помилка: Err({})", v), err_line, 0
            );
            eprintln!("{}", d);
            if !call_stack_str.is_empty() {
                eprintln!("{}", call_stack_str);
            }
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Помилка: {}", e);
            std::process::exit(1);
        }
    }
}

fn exit_on(r: Result<(), String>) {
    if let Err(e) = r { eprintln!("Помилка: {}", e); std::process::exit(1); }
}

fn cmd_os_selftest(args: &[String]) {
    let (rest, perms, limits) = sandbox::extract_flags(args).unwrap_or_else(|e| { eprintln!("{}", e); std::process::exit(2); });
    sandbox::install(perms);
    os_sandbox::set_mode(limits.os_mode);
    os_sandbox::enforce();
    let (read_p, write_p) = (rest.get(2).cloned().unwrap_or_default(), rest.get(3).cloned().unwrap_or_default());
    let verdict = |ok: bool| if ok { "ok" } else { "denied" };
    println!("read={}", verdict(std::fs::read(&read_p).is_ok()));
    println!("write={}", verdict(std::fs::write(&write_p, b"x").is_ok()));
    // Сокет «дійшов до стека» лише якщо з'єднання вдалося або його відхилено (ConnectionRefused).
    // Усе інше — відмова ядра (EPERM/EACCES) або мовчазний відкид (AppContainer на Windows
    // відкидає loopback без відповіді → таймаут) — вважаємо «denied».
    let c = std::net::TcpStream::connect_timeout(&"127.0.0.1:9".parse().unwrap(), std::time::Duration::from_millis(300));
    println!("connect={}", verdict(match &c { Ok(_) => true, Err(e) => e.kind() == std::io::ErrorKind::ConnectionRefused }));
    #[cfg(target_os = "linux")]
    let exec_ok = std::process::Command::new("/bin/true").status().is_ok();
    #[cfg(target_os = "macos")]
    let exec_ok = std::process::Command::new("/usr/bin/true").status().is_ok();
    #[cfg(windows)]
    let exec_ok = std::process::Command::new("cmd.exe").args(["/C", "exit 0"]).status().is_ok();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let exec_ok = std::process::Command::new("true").status().is_ok();
    println!("exec={}", verdict(exec_ok));
    let t = std::thread::spawn(|| 7).join().unwrap_or(0);
    println!("thread={}", verdict(t == 7));
}

fn cmd_check(args: &[String]) {
    let path = resolve_target_path(args.get(2));
    let (src, program) = load_and_parse(&path);

    match typechecker::Typechecker::new().check(&program) {
        Ok(_) => println!("\x1b[32m✓\x1b[0m {} — синтаксис і типи коректні", path),
        Err(errs) => {
            let diags: Vec<diagnostics::Diagnostic> = errs.iter()
                .map(|e| diagnostics::Diagnostic::error(&e.message, e.line, e.col).with_source(&src))
                .collect();
            diagnostics::print_diagnostics(&diags);
            std::process::exit(1);
        }
    }
}

/// Запуск програми, вбудованої у виконуваний файл: усі аргументи командного рядка йдуть програмі,
/// а прапорці пісочниці беруться з тих, що запечені при `oberih build`.
fn run_embedded(b: bundle::Bundle, args: &[String]) {
    let mut baked: Vec<String> = vec!["oberih".into(), "run".into(), b.entry.clone()];
    baked.extend(b.flags.iter().cloned());
    let (_, mut perms, limits) = sandbox::extract_flags(&baked).unwrap_or_else(|e| {
        eprintln!("{}", e);
        std::process::exit(2);
    });
    if let Err(e) = limits.check_supported() {
        eprintln!("{}", e);
        std::process::exit(2);
    }
    let entry = b.entry.clone();
    if perms.sandboxed {
        perms.import_root = Path::new(&entry).parent()
            .map(|p| if p.as_os_str().is_empty() { std::path::PathBuf::from(".") } else { p.to_path_buf() });
    }
    bundle::install(b);
    os_sandbox::set_mode(limits.os_mode);
    sandbox::set_program_args(args.iter().skip(1).cloned().collect());
    sandbox::install(perms);
    sandbox::start_watchdog(limits);
    cmd_run(&["oberih".to_string(), "run".to_string(), entry]);
}

/// `oberih build [файл] [-o вихід] [--sandbox|--allow-*|--timeout=|--max-memory=…]`
fn cmd_build(args: &[String]) {
    let mut file: Option<String> = None;
    let mut out: Option<String> = None;
    let mut flags: Vec<String> = Vec::new();
    let mut it = args.iter().skip(2);
    while let Some(a) = it.next() {
        if a == "-o" || a == "--out" {
            out = Some(it.next().cloned().unwrap_or_else(|| { eprintln!("після {} потрібне ім'я файлу", a); std::process::exit(1); }));
        } else if a.starts_with("--") {
            flags.push(a.clone());
        } else if file.is_none() {
            file = Some(a.clone());
        } else {
            eprintln!("Зайвий аргумент: {}", a);
            std::process::exit(1);
        }
    }
    // Прапорці пісочниці перевіряємо одразу, щоб помилка вилізла при збірці, а не при запуску.
    let mut probe = vec!["oberih".to_string(), "run".to_string(), "x".to_string()];
    probe.extend(flags.iter().cloned());
    match sandbox::extract_flags(&probe) {
        Ok((rest, _, limits)) => {
            if rest.len() != 3 { eprintln!("Невідомий прапорець збірки: {:?}", &rest[3..]); std::process::exit(1); }
            if let Err(e) = limits.check_supported() { eprintln!("{}", e); std::process::exit(2); }
        }
        Err(e) => { eprintln!("{}", e); std::process::exit(2); }
    }

    let path = resolve_target_path(file.as_ref());
    bundle::start_recording();
    let (src, program) = load_and_parse(&path);
    if let Err(errs) = typechecker::Typechecker::new().check(&program) {
        let critical: Vec<_> = errs.iter()
            .filter(|e| !e.message.contains("не-struct") || !e.message.contains("Number"))
            .collect();
        if !critical.is_empty() {
            let diags: Vec<diagnostics::Diagnostic> = critical.iter()
                .map(|e| diagnostics::Diagnostic::error(&e.message, e.line, e.col).with_source(&src))
                .collect();
            diagnostics::print_diagnostics(&diags);
            std::process::exit(1);
        }
    }
    if let Err(e) = compiler::Compiler::new().compile_program(&program) {
        eprintln!("{}", diagnostics::explain_runtime_error(&e.to_string(), 0, 0));
        std::process::exit(1);
    }
    let recorded = bundle::take_recording();
    let packages = resolve_packages_for(&path);
    let mut files = std::collections::HashMap::new();
    for (k, v) in recorded { files.insert(k, v); }
    let n_files = files.len();
    let entry = bundle::norm(Path::new(&path)).to_string_lossy().replace('\\', "/");
    if !files.contains_key(&entry) {
        eprintln!("внутрішня помилка збірки: точка входу не потрапила у вантаж");
        std::process::exit(1);
    }
    let out_path = out.unwrap_or_else(|| {
        let stem = Path::new(&path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "app".into());
        if cfg!(windows) { format!("{}.exe", stem) } else { stem }
    });
    let b = bundle::Bundle { entry, flags, packages, files };
    match bundle::write_exe(Path::new(&out_path), &b) {
        Ok(size) => println!("\x1b[32m✓\x1b[0m зібрано {} ({} файл(ів) програми, {:.1} МіБ)", out_path, n_files, size as f64 / 1048576.0),
        Err(e) => { eprintln!("{}", e); std::process::exit(1); }
    }
}

/// Форматує текст програми; `Err` — повідомлення (синтаксична помилка або збій самого форматера).
fn format_source(src: &str, label: &str) -> Result<String, String> {
    let (tokens, comments) = lexer::Lexer::new(src).tokenize_with_comments()
        .map_err(|e| format!("{}", diagnostics::Diagnostic::error(&e.message, e.line, e.col).with_source(src)))?;
    let program = parser::Parser::new(tokens).parse_program()
        .map_err(|e| format!("{}", diagnostics::Diagnostic::error(&e.message, e.line, e.col).with_source(src)))?;
    let formatted = formatter::Formatter::new().format_program_with_comments(&program, comments);
    // Страховка: форматер ніколи не має ламати код. Якщо результат не парситься (це помилка
    // самого oberih), файл НЕ чіпаємо.
    if !formatter::parses(&formatted) {
        return Err(format!("Помилка oberih: форматер видав код, що не розбирається. Файл {} не змінено. \
                   Будь ласка, повідомте про це разом із цим файлом.", label));
    }
    Ok(formatted)
}

/// Збирає `.obh` у теці (рекурсивно), пропускаючи службові теки.
fn collect_obh(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if p.is_dir() {
            if matches!(name.as_str(), "target" | ".oberih" | ".git" | "node_modules") { continue; }
            collect_obh(&p, out);
        } else if p.extension().map_or(false, |e| e == "obh") {
            out.push(p);
        }
    }
}

/// `oberih fmt [--check] [файл|тека …]`, `oberih fmt -` (stdin → stdout). Без аргументів — уся тека проєкту.
fn cmd_fmt(args: &[String]) {
    let mut check = false;
    let mut targets: Vec<String> = Vec::new();
    for a in args.iter().skip(2) {
        match a.as_str() {
            "--check" => check = true,
            _ => targets.push(a.clone()),
        }
    }
    if targets.len() == 1 && targets[0] == "-" {
        use std::io::Read;
        let mut src = String::new();
        std::io::stdin().read_to_string(&mut src).unwrap_or_else(|e| { eprintln!("stdin: {}", e); std::process::exit(1); });
        match format_source(&src, "<stdin>") {
            Ok(f) => {
                if check { if f != src { eprintln!("stdin: потребує форматування"); std::process::exit(1); } }
                else { print!("{}", f); }
            }
            Err(e) => { eprintln!("{}", e); std::process::exit(1); }
        }
        return;
    }
    if targets.is_empty() {
        let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
        match manifest::find_manifest(&cwd).and_then(|m| manifest::load(&m).ok()) {
            Some(man) => targets.push(man.root.to_string_lossy().into_owned()),
            None => { eprintln!("Потрібен файл чи тека: oberih fmt [--check] <файл.obh|тека>…"); std::process::exit(1); }
        }
    }
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    for t in &targets {
        let p = Path::new(t);
        if p.is_dir() { collect_obh(p, &mut files); }
        else if bundle::exists(p) { files.push(p.to_path_buf()); }
        else { eprintln!("\x1b[31mПомилка:\x1b[0m Файл не знайдено: {}", t); std::process::exit(1); }
    }
    if files.is_empty() { println!("Файлів .obh не знайдено."); return; }

    let (mut changed, mut failed, mut unchanged) = (0usize, 0usize, 0usize);
    for f in &files {
        let label = f.to_string_lossy().into_owned();
        let src = match fs::read_to_string(f) {
            Ok(s) => s,
            Err(e) => { eprintln!("Не вдалось прочитати {}: {}", label, e); failed += 1; continue; }
        };
        let formatted = match format_source(&src, &label) {
            Ok(x) => x,
            Err(e) => { eprintln!("{}: {}", label, e); failed += 1; continue; }
        };
        if formatted == src { unchanged += 1; continue; }
        changed += 1;
        if check {
            println!("потребує форматування: {}", label);
            continue;
        }
        // Атомарний запис: спершу тимчасовий файл поруч, потім rename (обрив посеред запису не
        // лишає напівзаписаного файлу).
        let tmp = format!("{}.oberih-fmt.tmp", label);
        fs::write(&tmp, &formatted)
            .and_then(|_| fs::rename(&tmp, f))
            .unwrap_or_else(|e| { let _ = fs::remove_file(&tmp); eprintln!("Не вдалось записати {}: {}", label, e); std::process::exit(1); });
        println!("\x1b[32m✓\x1b[0m {} відформатовано", label);
    }
    if check {
        if changed > 0 || failed > 0 {
            eprintln!("{} файл(ів) потребують форматування, {} з помилками (перевірено {})", changed, failed, files.len());
            std::process::exit(1);
        }
        println!("\x1b[32m✓\x1b[0m усе відформатовано ({} файл(ів))", files.len());
    } else {
        if files.len() > 1 { println!("{} змінено, {} без змін, {} з помилками", changed, unchanged, failed); }
        else if changed == 0 && failed == 0 { println!("\x1b[32m✓\x1b[0m {} уже відформатовано", files[0].display()); }
        if failed > 0 { std::process::exit(1); }
    }
}

/// `oberih doc [--html] [--private] [--check] [-o ТЕКА] [файл|тека …]`
/// Документація з `///` (елементи) і `//!` (модуль). Без `-o` друкує Markdown у stdout.
/// `--check` нічого не генерує: код виходу 1, якщо є публічні елементи без опису.
fn cmd_doc(args: &[String]) {
    let (mut html, mut private, mut check) = (false, false, false);
    let mut out_dir: Option<String> = None;
    let mut targets: Vec<String> = Vec::new();
    let mut it = args.iter().skip(2);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--html" => html = true,
            "--private" => private = true,
            "--check" => check = true,
            "-o" | "--out" => match it.next() {
                Some(d) => out_dir = Some(d.clone()),
                None => { eprintln!("{} потребує теку", a); std::process::exit(1); }
            },
            _ => targets.push(a.clone()),
        }
    }
    let mut root: Option<std::path::PathBuf> = None;
    if targets.is_empty() {
        let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
        match manifest::find_manifest(&cwd).and_then(|m| manifest::load(&m).ok()) {
            Some(man) => { root = Some(man.root.clone()); targets.push(man.root.to_string_lossy().into_owned()) }
            None => { eprintln!("Потрібен файл чи тека: oberih doc [--html] [--check] [-o ТЕКА] <файл.obh|тека>…"); std::process::exit(1); }
        }
    }
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    for t in &targets {
        let p = Path::new(t);
        if p.is_dir() {
            if root.is_none() { root = Some(p.to_path_buf()); }
            collect_obh(p, &mut files);
        } else if p.exists() { files.push(p.to_path_buf()); }
        else { eprintln!("\x1b[31mПомилка:\x1b[0m Файл не знайдено: {}", t); std::process::exit(1); }
    }
    // Тести (`tests/`) і приклади не є API: у теках пропускаємо `tests`.
    files.retain(|f| !f.components().any(|c| c.as_os_str() == "tests") || !targets.iter().any(|t| Path::new(t).is_dir()));
    if files.is_empty() { println!("Файлів .obh не знайдено."); return; }

    let (mut failed, mut missing_total) = (0usize, 0usize);
    let mut pages: Vec<(String, String, String)> = Vec::new(); // (заголовок, текст, короткий опис)
    for f in &files {
        let label = match &root { Some(r) => f.strip_prefix(r).unwrap_or(f).to_string_lossy().replace('\\', "/"), None => f.to_string_lossy().into_owned() };
        let src = match fs::read_to_string(f) {
            Ok(s) => s,
            Err(e) => { eprintln!("Не вдалось прочитати {}: {}", label, e); failed += 1; continue; }
        };
        let m = match doc::extract(&src, private) {
            Ok(m) => m,
            Err(e) => { eprintln!("{}: {}", label, e); failed += 1; continue; }
        };
        if check {
            for (line, name) in doc::undocumented(&m) {
                println!("{}:{}: немає опису для `{}`", label, line, name);
                missing_total += 1;
            }
            continue;
        }
        let text = if html { doc::render_html(&label, &m) } else { doc::render_markdown(&label, &m) };
        pages.push((label, text, doc::summary(&m)));
    }
    if check {
        if failed > 0 { std::process::exit(1); }
        if missing_total > 0 { eprintln!("Без опису: {} (додайте коментарі `///` над оголошенням)", missing_total); std::process::exit(1); }
        println!("\x1b[32m✓\x1b[0m усі публічні елементи задокументовано ({} файл(ів))", files.len());
        return;
    }
    match out_dir {
        None => {
            for (i, (_, text, _)) in pages.iter().enumerate() {
                if i > 0 { println!("\n---\n"); }
                print!("{}", text);
            }
        }
        Some(dir) => {
            let ext = if html { "html" } else { "md" };
            fs::create_dir_all(&dir).unwrap_or_else(|e| { eprintln!("{}: {}", dir, e); std::process::exit(1); });
            let mut index = String::new();
            for (label, text, summ) in &pages {
                let file = format!("{}.{}", label.replace('/', "."), ext);
                fs::write(Path::new(&dir).join(&file), text)
                    .unwrap_or_else(|e| { eprintln!("{}: {}", file, e); std::process::exit(1); });
                let d = if summ.is_empty() { String::new() } else { format!(" — {}", summ) };
                if html { index.push_str(&format!("<li><a href=\"{}\">{}</a>{}</li>\n", file, label, d.replace('&', "&amp;").replace('<', "&lt;"))); }
                else { index.push_str(&format!("- [{}]({}){}\n", label, file, d)); }
            }
            let index_text = if html { doc::html_page("Документація", &format!("<h1>Документація</h1>\n<ul>\n{}</ul>\n", index)) }
                             else { format!("# Документація\n\n{}", index) };
            fs::write(Path::new(&dir).join(format!("index.{}", ext)), index_text).ok();
            println!("Документацію записано в {} ({} файл(ів))", dir, pages.len());
        }
    }
    if failed > 0 { std::process::exit(1); }
}

/// `oberih test [--filter підрядок] [файл|тека …]`. Без аргументів у проєкті: файли з `tests/`
/// (якщо така тека є), інакше точка входу. Код виходу 1, якщо хоч один тест провалився.
fn cmd_test(args: &[String]) {
    let mut filter: Option<String> = None;
    let mut targets: Vec<String> = Vec::new();
    let mut it = args.iter().skip(2);
    while let Some(a) = it.next() {
        if a == "--filter" || a == "-f" {
            filter = Some(it.next().cloned().unwrap_or_else(|| { eprintln!("після {} потрібен підрядок", a); std::process::exit(1); }));
        } else if let Some(v) = a.strip_prefix("--filter=") {
            filter = Some(v.to_string());
        } else {
            targets.push(a.clone());
        }
    }
    let mut files: Vec<String> = Vec::new();
    if targets.is_empty() {
        let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
        let tests_dir = manifest::find_manifest(&cwd).and_then(|m| manifest::load(&m).ok())
            .map(|man| man.root.join("tests")).filter(|d| d.is_dir());
        match tests_dir {
            Some(d) => { let mut v = Vec::new(); collect_obh(&d, &mut v); files.extend(v.into_iter().map(|p| p.to_string_lossy().into_owned())); }
            None => files.push(resolve_target_path(None)),
        }
    }
    for t in &targets {
        let p = Path::new(t);
        if p.is_dir() { let mut v = Vec::new(); collect_obh(p, &mut v); files.extend(v.into_iter().map(|p| p.to_string_lossy().into_owned())); }
        else { files.push(t.clone()); }
    }
    println!("\nOberih Test Runner");
    println!("{}", "─".repeat(40));
    let multi = files.len() > 1;
    let (mut passed, mut failed, mut files_with_tests) = (0usize, 0usize, 0usize);
    let started = std::time::Instant::now();
    for f in &files {
        let (_, program) = load_and_parse(f);
        let results = test_runner::run_tests(&program, filter.as_deref());
        if !results.is_empty() { files_with_tests += 1; }
        let (p, fl) = test_runner::print_test_results(&results, if multi { Some(f.as_str()) } else { None });
        passed += p; failed += fl;
    }
    println!("{}", "─".repeat(40));
    if passed + failed == 0 {
        println!("Тестів не знайдено. Функції тестів мають починатись з 'test' і не мати параметрів.");
        println!("Приклад: fn testAdd() -> Bool {{ return add(1, 2) == 3 }}  (або assertEq(add(1, 2), 3))");
        if filter.is_some() { println!("Фільтр: {:?}", filter.unwrap()); }
        return;
    }
    let secs = started.elapsed().as_secs_f64();
    if failed == 0 {
        println!("\x1b[32m{}/{} тестів пройшли\x1b[0m у {} файл(ах), {:.2} с", passed, passed, files_with_tests, secs);
    } else {
        println!("\x1b[32m{} пройшли\x1b[0m, \x1b[31m{} провалились\x1b[0m (всього {}), {:.2} с", passed, failed, passed + failed, secs);
        std::process::exit(1);
    }
}

fn cmd_docs(args: &[String]) {
    // `oberih docs` -> друкує в stdout; `oberih docs файл.md` -> записує у файл.
    let mut out = String::new();
    out.push_str("# Довідка по стандартній бібліотеці Oberih\n\n");
    out.push_str(&format!("Згенеровано: `oberih docs` (версія {}).\n\n", env!("CARGO_PKG_VERSION")));
    out.push_str("## Зміст\n\n");
    for section in docs_data::SECTIONS {
        out.push_str(&format!("- [{}](#{})\n", section.title, slugify(section.title)));
    }
    out.push('\n');
    for section in docs_data::SECTIONS {
        out.push_str(&format!("## {}\n\n", section.title));
        for entry in section.entries {
            out.push_str(&format!("### `{}`\n\n", entry.sig));
            out.push_str(&format!("{}\n\n", entry.doc));
            out.push_str(&format!("```\n{}\n```\n\n", entry.example));
        }
    }

    match args.get(2) {
        Some(path) => {
            fs::write(path, &out).unwrap_or_else(|e| { eprintln!("Не вдалось записати {}: {}", path, e); std::process::exit(1); });
            println!("Записано: {}", path);
        }
        None => print!("{}", out),
    }
}

/// Заголовок секції -> якір markdown-посилання (як це роблять GitHub/більшість рендерерів).
fn slugify(title: &str) -> String {
    title.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

fn cmd_init(args: &[String]) {
    // `oberih init` — у поточній директорії; `oberih init <ім'я>` — створює нову.
    let (dir, name) = match args.get(2) {
        Some(n) => (Path::new(n).to_path_buf(), n.clone()),
        None => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
            let name = cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "app".to_string());
            (cwd, name)
        }
    };

    if dir.join(manifest::MANIFEST_FILE).exists() {
        eprintln!("{} вже існує в {}", manifest::MANIFEST_FILE, dir.display());
        std::process::exit(1);
    }
    fs::create_dir_all(dir.join("src")).unwrap_or_else(|e| {
        eprintln!("Не вдалось створити {}: {}", dir.join("src").display(), e);
        std::process::exit(1);
    });

    let man = manifest::Manifest {
        name: name.clone(), version: "0.1.0".to_string(), entry: "src/main.obh".to_string(),
        registry: None, trusted_keys: Vec::new(), revoked_keys: Vec::new(), description: None, edition: Some(manifest::EDITION), dependencies: Vec::new(), root: dir.clone(),
    };
    man.save(&dir.join(manifest::MANIFEST_FILE)).unwrap_or_else(|e| {
        eprintln!("Не вдалось записати {}: {}", manifest::MANIFEST_FILE, e);
        std::process::exit(1);
    });

    let main_obh = dir.join("src/main.obh");
    if !main_obh.exists() {
        fs::write(&main_obh, format!(
            "// {}: точка входу проєкту.\n\nfn main() -> Number {{\n    println(\"Привіт від {}!\")\n    return 0\n}}\n",
            name, name
        )).unwrap_or_else(|e| { eprintln!("Не вдалось записати {}: {}", main_obh.display(), e); std::process::exit(1); });
    }

    println!("Створено проєкт '{}' у {}", name, dir.display());
    println!("  {}", manifest::MANIFEST_FILE);
    println!("  src/main.obh");
    println!("\nЗапуск: cd {} && oberih run", dir.display());
}

fn cmd_add(args: &[String]) {
    if args.len() < 3 {
        eprintln!("Використання:");
        eprintln!("  oberih add <ім'я> --path <шлях>");
        eprintln!("  oberih add <ім'я> --git <url> [--branch <гілка> | --tag <тег> | --rev <ревізія>]");
        eprintln!("  oberih add <ім'я>[@<вимога>] [--version <вимога>] [--registry <адреса>]   пакет із реєстру");
        std::process::exit(1);
    }
    let (dep_name, inline_req) = match args[2].split_once('@') {
        Some((n, r)) => (n.to_string(), Some(r.to_string())),
        None => (args[2].clone(), None),
    };
    let mut version_val: Option<String> = inline_req;
    let mut registry_val: Option<String> = None;

    let mut path_val: Option<String> = None;
    let mut git_val:  Option<String> = None;
    let mut branch: Option<String> = None;
    let mut tag:    Option<String> = None;
    let mut rev:    Option<String> = None;
    let mut i = 3;
    while i < args.len() {
        let val = |i: usize| -> String {
            args.get(i).cloned().unwrap_or_else(|| {
                eprintln!("{}: бракує значення", args[i - 1]);
                std::process::exit(1);
            })
        };
        match args[i].as_str() {
            "--path"   => { path_val = Some(val(i + 1)); i += 2; }
            "--git"    => { git_val  = Some(val(i + 1)); i += 2; }
            "--branch" => { branch   = Some(val(i + 1)); i += 2; }
            "--tag"    => { tag      = Some(val(i + 1)); i += 2; }
            "--rev"    => { rev      = Some(val(i + 1)); i += 2; }
            "--version"  => { version_val  = Some(val(i + 1)); i += 2; }
            "--registry" => { registry_val = Some(val(i + 1)); i += 2; }
            other => { eprintln!("Невідомий прапорець: {}", other); std::process::exit(1); }
        }
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    let manifest_path = manifest::find_manifest(&cwd).unwrap_or_else(|| {
        eprintln!("{} не знайдено (спочатку `oberih init`)", manifest::MANIFEST_FILE);
        std::process::exit(1);
    });
    let mut man = manifest::load(&manifest_path).unwrap_or_else(|e| { eprintln!("{}", e); std::process::exit(1); });

    let source = match (path_val, git_val) {
        (Some(p), None) => manifest::DepSource::Path(p),
        (None, Some(url)) => manifest::DepSource::Git { url, branch, tag, rev },
        (Some(_), Some(_)) => { eprintln!("Вкажіть або --path, або --git, не обидва"); std::process::exit(1); }
        (None, None) => {
            // Пакет із реєстру. `--registry` запам'ятовується в маніфесті, щоб далі працювати без нього.
            if let Some(r) = &registry_val { man.registry = Some(r.clone()); }
            let req = match version_val {
                Some(r) => r,
                None => {
                    // Без версії — беремо останню стабільну й закріплюємо сумісною вимогою (^).
                    let spec = registry::registry_spec(Some(&man), None).unwrap_or_else(|| {
                        eprintln!("Потрібен реєстр: `--registry <адреса>`, OBERIH_REGISTRY або [registry] у {}", manifest::MANIFEST_FILE);
                        std::process::exit(1);
                    });
                    let found = registry::Registry::parse(&spec, &man.root)
                        .and_then(|reg| registry::latest_version(&reg, &dep_name));
                    match found {
                        Ok(v) => format!("^{}", v),
                        Err(e) => { eprintln!("Не вдалось додати '{}': {}", dep_name, e); std::process::exit(1); }
                    }
                }
            };
            manifest::DepSource::Registry { req }
        }
    };

    if let Err(e) = manifest::validate_dependency(&manifest::Dependency { name: dep_name.clone(), source: source.clone() }) {
        eprintln!("{}", e);
        std::process::exit(1);
    }
    let man = man.with_dependency(manifest::Dependency { name: dep_name.clone(), source });

    // Перевіряємо одразу (path — існування; git — реальне клонування), щоб не
    // записувати в маніфест залежність, яку неможливо розв'язати.
    if let Err(e) = deps::resolve_all(&man) {
        eprintln!("Не вдалось додати '{}': {}", dep_name, e);
        std::process::exit(1);
    }
    man.save(&manifest_path).unwrap_or_else(|e| { eprintln!("Не вдалось записати {}: {}", manifest_path.display(), e); std::process::exit(1); });
    println!("Додано залежність '{}' до {}", dep_name, manifest_path.display());
}

fn cmd_explain(args: &[String]) {
    // Без аргументів узагалі — використовуємо точку входу з oberih.toml, корінь "main".
    // З аргументом файлу — як і раніше: `oberih explain <файл.obh> [fn]`.
    let path = resolve_target_path(args.get(2));
    let (_, program) = load_and_parse(&path);
    let nodes = explain::Explainer::new().build(&program);

    let root = args.get(3).cloned().unwrap_or_else(|| "main".to_string());

    println!("\nShared Budget Tree: {}", root);
    println!("{}", "─".repeat(40));
    explain::print_budget_tree(&nodes, &root, 0, &mut Vec::new());
    explain::print_forecast(&nodes, &root);
    println!();
}

fn cmd_tokens(args: &[String]) {
    if args.len() < 3 { eprintln!("Потрібен файл"); std::process::exit(1); }
    let src = read_source(&args[2]);
    match lexer::Lexer::new(&src).tokenize() {
        Ok(toks) => {
            for t in &toks {
                println!("{:>4}:{:<3} {:?}", t.span.line, t.span.col, t.kind);
            }
        }
        Err(e) => { eprintln!("{}", e); std::process::exit(1); }
    }
}

fn cmd_ast(args: &[String]) {
    if args.len() < 3 { eprintln!("Потрібен файл"); std::process::exit(1); }
    let (_, program) = load_and_parse(&args[2]);
    println!("{:#?}", program);
}

fn cmd_bytecode(args: &[String]) {
    if args.len() < 3 { eprintln!("Потрібен файл"); std::process::exit(1); }
    let (_, program) = load_and_parse(&args[2]);
    match compiler::Compiler::new().compile_program(&program) {
        Ok(module) => {
            for func in &module.functions {
                println!("=== fn {} ({} локальних) ===", func.name, func.local_count);
                if func.resilience.deadline_secs.is_some() {
                    println!("  resilience: deadline={:?}s retry={:?}",
                        func.resilience.deadline_secs,
                        func.resilience.retry_budget);
                }
                for (i, instr) in func.code.iter().enumerate() {
                    println!("  {:04}  {:?}", i, instr);
                }
                println!();
            }
        }
        Err(e) => { eprintln!("{}", e); std::process::exit(1); }
    }
}

// ---------------------------------------------------------------------------
// Хелпери
// ---------------------------------------------------------------------------

fn read_source(path: &str) -> String {
    if !bundle::exists(Path::new(path)) {
        eprintln!("\x1b[31mПомилка:\x1b[0m Файл не знайдено: {}", path);
        std::process::exit(1);
    }
    bundle::read_source(Path::new(path)).unwrap_or_else(|e| {
        eprintln!("Не вдалось прочитати {}: {}", path, e);
        std::process::exit(1);
    })
}

/// Визначає, який файл запускати: явно вказаний аргументом, або — якщо
/// аргумента немає — точку входу з `oberih.toml` (шукається вгору від
/// поточної директорії, як `Cargo.toml`). Без жодного з двох — помилка з
/// підказкою.
fn resolve_target_path(explicit: Option<&String>) -> String {
    if let Some(p) = explicit { return p.clone(); }
    let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    match manifest::find_manifest(&cwd) {
        Some(manifest_path) => match manifest::load(&manifest_path) {
            Ok(man) => man.root.join(&man.entry).to_string_lossy().into_owned(),
            Err(e) => { eprintln!("{}", e); std::process::exit(1); }
        },
        None => {
            eprintln!("Потрібен файл: вкажіть <файл.obh> або запустіть у директорії з oberih.toml (див. `oberih init`)");
            std::process::exit(1);
        }
    }
}

/// Якщо для `path` знайдено `oberih.toml` (у його директорії чи вище),
/// розв'язує всі залежності маніфесту в локальні директорії. Немає
/// маніфесту — порожня карта, і поведінка ідентична попереднім версіям
/// (окремий файл без проєкту).
fn resolve_packages_for(path: &str) -> std::collections::HashMap<String, std::path::PathBuf> {
    if let Some(b) = bundle::get() { return b.packages.clone(); }
    let start = Path::new(path).parent().unwrap_or_else(|| Path::new("."));
    match manifest::find_manifest(start) {
        None => std::collections::HashMap::new(),
        Some(manifest_path) => match manifest::load(&manifest_path) {
            Ok(man) => match deps::resolve_all(&man) {
                Ok(pkgs) => pkgs,
                Err(e) => { eprintln!("Помилка залежностей: {}", e); std::process::exit(1); }
            },
            Err(e) => { eprintln!("{}", e); std::process::exit(1); }
        }
    }
}

fn load_and_parse(path: &str) -> (String, parser::ast::Program) {
    let src = read_source(path);

    let tokens = match lexer::Lexer::new(&src).tokenize() {
        Ok(t)  => t,
        Err(e) => {
            eprintln!("{}", diagnostics::Diagnostic::error(
                &e.message, e.line, e.col
            ).with_source(&src));
            std::process::exit(1);
        }
    };

    let tokens = namespaces::rewrite_uses(tokens);
    let program = match parser::Parser::new(tokens).parse_program() {
        Ok(p)  => p,
        Err(e) => {
            eprintln!("{}", diagnostics::Diagnostic::error(
                &e.message, e.line, e.col
            ).with_source(&src));
            std::process::exit(1);
        }
    };

    // Розгортаємо import декларації (з урахуванням залежностей з oberih.toml, якщо є)
    let packages = resolve_packages_for(path);
    sandbox::trust_package_roots(packages.values().cloned().collect());
    let base_path = std::path::Path::new(path);
    let program = match module_loader::resolve_imports_with_packages(program, base_path, &packages) {
        Ok(p)  => p,
        Err(e) => {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    };

    (src, program)
}
#[allow(dead_code)]
fn _assert_value_send_sync() { fn a<T: Send + Sync>() {} a::<vm::Value>(); }
