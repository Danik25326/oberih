//! `oberih build` / `fmt` / `test`: наскрізні перевірки інструментів розробника.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_oberih");

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("oberih_tool_{}_{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn oberih(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN).args(args).current_dir(dir).output().unwrap()
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn build_makes_a_standalone_executable_with_imports_and_args() {
    let d = tmpdir("build");
    std::fs::create_dir_all(d.join("proj/lib")).unwrap();
    std::fs::create_dir_all(d.join("out")).unwrap();
    std::fs::write(d.join("proj/lib/util.obh"), "fn greet(name: String) -> String {\n    return \"Привіт, ${name}!\"\n}\n").unwrap();
    std::fs::write(d.join("proj/main.obh"),
        "import \"lib/util.obh\"\nfn main() -> Number {\n    println(greet(\"світе\"))\n    println(args())\n    return 0\n}\n").unwrap();
    let exe = d.join("out").join(if cfg!(windows) { "app.exe" } else { "app" });
    let o = oberih(&d.join("proj"), &["build", "main.obh", "-o", exe.to_str().unwrap()]);
    assert!(o.status.success(), "{}", text(&o));
    // Джерела більше не потрібні: програма повністю у файлі.
    std::fs::remove_dir_all(d.join("proj")).unwrap();
    let r = Command::new(&exe).args(["a", "b"]).current_dir(d.join("out")).output().unwrap();
    let t = text(&r);
    assert!(r.status.success(), "{}", t);
    assert!(t.contains("Привіт, світе!"), "{}", t);
    assert!(t.contains("[\"a\", \"b\"]"), "{}", t);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn build_bakes_sandbox_flags_and_keeps_exit_code() {
    let d = tmpdir("build_sb");
    std::fs::write(d.join("main.obh"),
        "fn main() -> Number {\n    let t = readFile(\"/etc/hostname\")\n    println(t)\n    return 0\n}\n").unwrap();
    let exe = d.join(if cfg!(windows) { "sb.exe" } else { "sb" });
    let o = oberih(&d, &["build", "main.obh", "-o", exe.to_str().unwrap(), "--sandbox"]);
    assert!(o.status.success(), "{}", text(&o));
    let r = Command::new(&exe).current_dir(&d).output().unwrap();
    assert!(!r.status.success(), "пісочниця мала заборонити читання: {}", text(&r));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn build_rejects_broken_programs_and_unknown_flags() {
    let d = tmpdir("build_bad");
    std::fs::write(d.join("bad.obh"), "fn main( {").unwrap();
    let o = oberih(&d, &["build", "bad.obh", "-o", "x"]);
    assert!(!o.status.success());
    assert!(!d.join("x").exists(), "зламана програма не повинна давати файл");
    std::fs::write(d.join("ok.obh"), "fn main() -> Number {\n    return 0\n}\n").unwrap();
    let o = oberih(&d, &["build", "ok.obh", "-o", "x", "--allow-bogus"]);
    assert!(!o.status.success(), "{}", text(&o));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn fmt_check_reports_and_fixes_and_is_idempotent() {
    let d = tmpdir("fmt");
    std::fs::write(d.join("a.obh"), "fn main()->Number{\nlet x=1+2\nprintln(x)\nreturn 0}\n").unwrap();
    let o = oberih(&d, &["fmt", "--check", "a.obh"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    let o = oberih(&d, &["fmt", "a.obh"]);
    assert!(o.status.success(), "{}", text(&o));
    let once = std::fs::read_to_string(d.join("a.obh")).unwrap();
    assert!(once.contains("let x = 1 + 2"), "{}", once);
    let o = oberih(&d, &["fmt", "--check", "."]);
    assert!(o.status.success(), "{}", text(&o));
    let o = oberih(&d, &["fmt", "a.obh"]);
    assert!(o.status.success());
    assert_eq!(once, std::fs::read_to_string(d.join("a.obh")).unwrap(), "fmt має бути ідемпотентним");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn fmt_stdin_and_broken_file_untouched() {
    let d = tmpdir("fmt2");
    use std::io::Write;
    let mut c = Command::new(BIN).args(["fmt", "-"]).current_dir(&d)
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    c.stdin.take().unwrap().write_all(b"fn main()->Number{\nreturn 0}\n").unwrap();
    let out = c.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("fn main() -> Number {"));
    std::fs::write(d.join("bad.obh"), "fn main( {").unwrap();
    let o = oberih(&d, &["fmt", "bad.obh"]);
    assert!(!o.status.success());
    assert_eq!(std::fs::read_to_string(d.join("bad.obh")).unwrap(), "fn main( {");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn test_runner_filter_dirs_and_assert_messages() {
    let d = tmpdir("tests");
    std::fs::create_dir_all(d.join("tests")).unwrap();
    std::fs::write(d.join("tests/a_test.obh"),
        "fn add(a: Number, b: Number) -> Number {\n    return a + b\n}\nfn testAdd() {\n    assertEq(add(1, 2), 3)\n}\nfn testBad() {\n    assertEq(add(1, 1), 3, \"сума\")\n}\nfn testNe() {\n    assertNe(1, 2)\n}\n").unwrap();
    let o = oberih(&d, &["test", "tests"]);
    let t = text(&o);
    assert_eq!(o.status.code(), Some(1), "{}", t);
    assert!(t.contains("assertEq: очікувалось 3, отримано 2 — сума"), "{}", t);
    assert!(t.contains("2 пройшли") && t.contains("1 провалились"), "{}", t);
    let o = oberih(&d, &["test", "--filter", "Add", "tests/a_test.obh"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("1/1"), "{}", text(&o));
    let _ = std::fs::remove_dir_all(&d);
}

// ── OpenTelemetry ────────────────────────────────────────────────────────────

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// Мінімальний OTLP-колектор: приймає POST, віддає 200, складає тіла.
fn fake_collector() -> (u16, Arc<Mutex<Vec<String>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let got = Arc::new(Mutex::new(Vec::new()));
    let g2 = Arc::clone(&got);
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { continue };
            let g3 = Arc::clone(&g2);
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = match s.read(&mut chunk) { Ok(0) | Err(_) => return, Ok(n) => n };
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    if let Some(i) = text.find("\r\n\r\n") {
                        let head = &text[..i];
                        let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                        if buf.len() >= i + 4 + len {
                            g3.lock().unwrap().push(String::from_utf8_lossy(&buf[i + 4..i + 4 + len]).into_owned());
                            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
                            return;
                        }
                    }
                }
            });
        }
    });
    (port, got)
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn http_get(port: u16, path: &str, extra: &str) -> String {
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else { return String::new() };
    s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    s.write_all(format!("GET {} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{}\r\n", path, extra).as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

#[test]
fn otel_exports_server_and_resilient_spans_and_continues_incoming_trace() {
    let (cport, got) = fake_collector();
    let d = tmpdir("otel");
    let port = free_port();
    let src = format!(r#"struct Request {{
    method:  String,
    path:    String,
    query:   Map<String, String>,
    headers: Map<String, String>,
    body:    String,
    remote:  String
}}

resilient fn work(x: Number) -> Result<Number, String>
    deadline(2s)
    retries(1)
{{
    if (x > 0) {{ return Err("bad") }}
    return Ok(1)
}}

fn handle(req: Request) -> String {{
    if (req.path == "/stop") {{
        stopServer()
        return "bye"
    }}
    let r = work(1)
    return "ok"
}}

fn main() -> Number {{
    let r = serve({port}, handle, "127.0.0.1", {{"health": true, "metrics": true}})
    return 0
}}
"#);
    std::fs::write(d.join("svc.obh"), src).unwrap();
    let mut child = Command::new(BIN).arg("run").arg("svc.obh").current_dir(&d)
        .env("OBERIH_OTLP_ENDPOINT", format!("http://127.0.0.1:{}", cport))
        .env("OTEL_SERVICE_NAME", "svc-test")
        .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
    // чекаємо готовність через вбудований /healthz
    let mut ready = false;
    for _ in 0..100 {
        if http_get(port, "/healthz", "").contains("200 OK") { ready = true; break; }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(ready, "сервер не піднявся");
    let tp = "traceparent: 00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01\r\n";
    assert!(http_get(port, "/work", tp).contains("200 OK"));
    let m = http_get(port, "/metrics", "");
    assert!(m.contains("oberih_otel_spans_exported_total"), "{}", m);
    let _ = http_get(port, "/stop", "");
    let _ = child.wait();
    let bodies = got.lock().unwrap().join("\n");
    assert!(bodies.contains("\"service.name\"") && bodies.contains("svc-test"), "{}", bodies);
    assert!(bodies.contains("0af7651916cd43dd8448eb211c80319c"), "трасу не продовжено: {}", bodies);
    assert!(bodies.contains("\"parentSpanId\":\"b7ad6b7169203331\""), "{}", bodies);
    assert!(bodies.contains("\"name\":\"work\""), "немає спана resilient-функції: {}", bodies);
    assert!(bodies.contains("\"name\":\"GET /work\""), "немає серверного спана: {}", bodies);
    assert!(bodies.contains("oberih.attempts") && bodies.contains("\"code\":2"), "{}", bodies);
    let _ = std::fs::remove_dir_all(&d);
}


#[test]
fn test_blocks_run_filter_and_report_names() {
    let d = tmpdir("testblocks");
    std::fs::write(d.join("m.obh"), "fn add(a: Number, b: Number) -> Number {\n    return a + b\n}\n\n\
test \"додавання працює\" {\n    assertEq(add(1, 2), 3)\n}\n\n\
test \"падає навмисно\" {\n    assertEq(add(1, 2), 4)\n}\n\n\
fn testOld() -> Bool {\n    return true\n}\n\nfn main() -> Number {\n    println(add(1, 1))\n    return 0\n}\n").unwrap();
    let o = oberih(&d, &["test", "m.obh"]);
    let t = text(&o);
    assert!(!o.status.success(), "{}", t);
    assert!(t.contains("додавання працює") && t.contains("падає навмисно") && t.contains("testOld"), "{}", t);
    assert!(t.contains("очікувалось 4, отримано 3"), "{}", t);
    assert!(t.contains("2 пройшли") && t.contains("1 провалились"), "{}", t);
    let o = oberih(&d, &["test", "--filter", "додавання", "m.obh"]);
    assert!(o.status.success(), "{}", text(&o));
    // test-блоки не заважають звичайному запуску
    let o = oberih(&d, &["run", "m.obh"]);
    assert!(text(&o).trim().ends_with('2'), "{}", text(&o));
    // дубль назви — помилка, а не мовчазне перекриття
    std::fs::write(d.join("dup.obh"), "test \"a\" {\n}\ntest \"a\" {\n}\n").unwrap();
    let o = oberih(&d, &["test", "dup.obh"]);
    assert!(!o.status.success() && text(&o).contains("двічі"), "{}", text(&o));
    // формат: ідемпотентний і зберігає блок
    let o = oberih(&d, &["fmt", "m.obh"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = oberih(&d, &["fmt", "--check", "m.obh"]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(std::fs::read_to_string(d.join("m.obh")).unwrap().contains("test \"додавання працює\" {"));
}

#[test]
fn doc_generates_markdown_html_and_checks_coverage() {
    let d = tmpdir("doc");
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::write(d.join("src/geo.obh"),
        "//! Геометрія.\n\n/// Точка.\nstruct Point {\n    x: Number\n}\n\n/// Подвоює.\n///\n/// ```obh\n/// double(2)\n/// ```\nfn double(n: Number) -> Number {\n    return n * 2\n}\n\n\
fn bare() -> Nil {\n}\n").unwrap();
    let o = oberih(&d, &["doc", "src"]);
    let t = text(&o);
    assert!(o.status.success(), "{}", t);
    assert!(t.contains("# geo.obh") && t.contains("Геометрія.") && t.contains("fn double(n: Number) -> Number") && t.contains("Подвоює."), "{}", t);
    let o = oberih(&d, &["doc", "--check", "src"]);
    assert!(!o.status.success() && text(&o).contains("немає опису для `bare`"), "{}", text(&o));
    let o = oberih(&d, &["doc", "--html", "-o", "out", "src"]);
    assert!(o.status.success(), "{}", text(&o));
    let h = std::fs::read_to_string(d.join("out/geo.obh.html")).unwrap();
    assert!(h.contains("<h1>geo.obh</h1>") && h.contains("<pre><code>"), "{}", h);
    assert!(std::fs::read_to_string(d.join("out/index.html")).unwrap().contains("geo.obh.html"));
    // з усіма описами --check проходить
    std::fs::write(d.join("src/geo.obh"), "/// Єдина.\nfn only() -> Nil {\n}\n").unwrap();
    let o = oberih(&d, &["doc", "--check", "src"]);
    assert!(o.status.success(), "{}", text(&o));
    // синтаксична помилка → код 1
    std::fs::write(d.join("src/bad.obh"), "fn (\n").unwrap();
    assert!(!oberih(&d, &["doc", "src"]).status.success());
}
