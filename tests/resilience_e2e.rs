//! Наскрізні тести модифікаторів стійкості на справжньому бінарнику:
//! повтор для `return Err`, `cache`, `idempotent`, `hedging`, `budget`, `traced`, `durable`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_oberih");

struct Out { code: i32, stdout: String, stderr: String, took: Duration }

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("oberih_res_e2e_{}_{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn run_in(dir: &Path, src: &str, envs: &[(&str, &str)], flags: &[&str]) -> Out {
    let p = dir.join("prog.obh");
    std::fs::write(&p, src).unwrap();
    let t = Instant::now();
    let mut cmd = Command::new(BIN);
    cmd.arg("run").args(flags).arg(&p).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.env("OBERIH_LOG_FORMAT", "json");
    for (k, v) in envs { cmd.env(k, v); }
    let o = cmd.output().unwrap();
    Out { code: o.status.code().unwrap_or(-1), stdout: String::from_utf8_lossy(&o.stdout).into(), stderr: String::from_utf8_lossy(&o.stderr).into(), took: t.elapsed() }
}

fn run(name: &str, src: &str) -> Out { run_in(&tmp(name), src, &[], &[]) }

fn lines(o: &Out) -> Vec<&str> { o.stdout.lines().filter(|l| !l.starts_with("{\"ts\"")).collect() }

#[test]
fn a_returned_err_is_retried_like_a_propagated_one() {
    let o = run("retry_ret", r#"
resilient fn always_err(log: List<Number>) -> Result<Number, String>
    deadline(5s)
    retries(3)
{
    append(log, 1)
    return Err("нема")
}
resilient fn via_question(log: List<Number>) -> Result<Number, String>
    deadline(5s)
    retries(3)
{
    append(log, 1)
    let x = helper()?
    return Ok(x)
}
fn helper() -> Result<Number, String> { return Err("збій") }
fn main() -> Number {
    let a = []
    let b = []
    let r1 = always_err(a)
    let r2 = via_question(b)
    println("повернуте:", len(a), r1)
    println("через ?:", len(b), r2)
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let l = lines(&o);
    assert_eq!(l[0], "повернуте: 4 Err(\"нема\")", "{l:?}");
    assert_eq!(l[1], "через ?: 4 Err(\"збій\")", "{l:?}");
}

#[test]
fn a_returned_err_reaches_fallback_and_ok_is_not_retried() {
    let o = run("retry_fb", r#"
resilient fn lookup(log: List<Number>, ok: Bool) -> Result<Number, String>
    deadline(5s)
    retries(2)
    fallback(Ok(-1))
{
    append(log, 1)
    if (ok) { return Ok(7) }
    return Err("x")
}
fn main() -> Number {
    let a = []
    let b = []
    println(lookup(a, false), len(a))
    println(lookup(b, true), len(b))
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let l = lines(&o);
    assert_eq!(l[0], "Ok(-1) 3", "{l:?}");
    assert_eq!(l[1], "Ok(7) 1", "{l:?}");
}

#[test]
fn cache_runs_once_per_arguments_and_expires() {
    let o = run("cache", r#"
resilient fn square(n: Number) -> Number
    deadline(5s)
    cache(ttl: 150ms)
{
    println("обчислюю", n)
    return n * n
}
fn main() -> Number {
    println(square(3))
    println(square(3))
    println(square(4))
    sleep(300)
    println(square(3))
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["обчислюю 3", "9", "9", "обчислюю 4", "16", "обчислюю 3", "9"]);
}

#[test]
fn cache_does_not_store_errors_and_hands_out_independent_copies() {
    let o = run("cache_err", r#"
resilient fn fetch(log: List<Number>, id: Number) -> Result<List<Number>, String>
    deadline(5s)
    cache(ttl: 10s)
{
    append(log, id)
    if (len(log) < 3) { return Err("ще ні") }
    return Ok([1, 2, 3])
}
resilient fn items(tag: String) -> List<Number>
    deadline(5s)
    cache(ttl: 10s)
{
    println("будую", tag)
    return [1, 2, 3]
}
fn main() -> Number {
    let l = []
    let r = fetch(l, 1)
    println(len(l), r)
    let a = items("x")
    append(a, 99)
    let b = items("x")
    println(a, b)
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let l = lines(&o);
    assert_eq!(l[0], "1 Err(\"ще ні\")", "{l:?}");
    assert_eq!(l[1], "будую x", "{l:?}");
    assert_eq!(l[2], "[1, 2, 3, 99] [1, 2, 3]", "кешований список не має бачити змін викликача: {l:?}");
}

#[test]
fn idempotent_replays_by_key_and_exposes_the_key() {
    let o = run("idem", r#"
resilient fn charge(amount: Number, key: String) -> Result<String, String>
    deadline(5s)
    idempotent(key: key)
{
    println("списую", amount, currentIdempotencyKey())
    return Ok("квитанція-" + key)
}
fn main() -> Number {
    println(charge(10, "a"))
    println(charge(999, "a"))
    println(charge(5, "b"))
    println(currentIdempotencyKey())
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["списую 10 a", "Ok(\"квитанція-a\")", "Ok(\"квитанція-a\")", "списую 5 b", "Ok(\"квитанція-b\")", "nil"]);
}

#[test]
fn idempotent_failures_are_not_remembered() {
    let o = run("idem_fail", r#"
resilient fn pay(log: List<Number>, key: String) -> Result<Number, String>
    deadline(5s)
    idempotent(key: key)
{
    append(log, 1)
    if (len(log) == 1) { return Err("мережа") }
    return Ok(len(log))
}
fn main() -> Number {
    let l = []
    println(pay(l, "k"))
    println(pay(l, "k"))
    println(pay(l, "k"))
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["Err(\"мережа\")", "Ok(2)", "Ok(2)"]);
}

#[test]
fn hedging_requires_idempotent() {
    let o = run("hedge_noidem", r#"
resilient fn f() -> Number
    deadline(1s)
    hedging(after: 10ms)
{
    return 1
}
fn main() -> Number { return f() }
"#);
    assert_ne!(o.code, 0);
    let all = format!("{}{}", o.stdout, o.stderr);
    assert!(all.contains("idempotent"), "{all}");
}

const HEDGED: &str = r#"
resilient fn slow_then_fast(log: List<Number>, id: String) -> Result<Number, String>
    deadline(5s)
    idempotent(key: id)
    hedging(after: 80ms)
{
    append(log, 1)
    let n = len(log)
    if (n == 1) { sleep(3000) } else { sleep(10) }
    return Ok(n)
}
fn main() -> Number {
    let l = []
    let t = now()
    let r = slow_then_fast(l, "x")
    println(r, len(l))
    if (now() - t > 1500) { println("ПОВІЛЬНО") }
    return 0
}
"#;

#[test]
fn hedging_launches_a_second_attempt_and_takes_the_fast_one() {
    let o = run("hedge", HEDGED);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["Ok(2) 2"], "виграла друга (швидка) спроба: {}", o.stdout);
    assert!(o.took < Duration::from_millis(2500), "повільну першу спробу скасовано, процес не чекає її: {:?}", o.took);
}

#[test]
fn hedging_does_nothing_when_the_first_attempt_is_fast() {
    let src = HEDGED.replace("if (n == 1) { sleep(3000) } else { sleep(10) }", "sleep(5)");
    let o = run("hedge_fast", &src);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["Ok(1) 1"], "{}", o.stdout);
}

#[test]
fn hedging_waits_for_the_other_attempt_when_one_fails() {
    let o = run("hedge_fail", r#"
resilient fn f(log: List<Number>, id: String) -> Result<Number, String>
    deadline(5s)
    idempotent(key: id)
    hedging(after: 50ms)
{
    append(log, 1)
    let n = len(log)
    if (n == 1) { sleep(300)
        return Ok(1) }
    return Err("друга впала")
}
fn main() -> Number {
    let l = []
    println(f(l, "k"), len(l))
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["Ok(1) 2"], "невдача другої не скасовує успіх першої: {}", o.stdout);
}

#[test]
fn budget_is_shared_across_nested_calls_and_stops_retries() {
    let o = run("budget", r#"
resilient fn model_call(log: List<Number>) -> Result<String, String>
    deadline(5s)
    retries(5)
    fallback(Err("бюджет"))
    budget(tokens: 100, cost: 1)
{
    append(log, 1)
    chargeBudget(60, 0.25)
    return Ok("відповідь")
}
resilient fn outer(log: List<Number>) -> List<Result<String, String>>
    deadline(5s)
    budget(tokens: 150)
{
    let a = inner(log)
    let b = inner(log)
    let c = inner(log)
    return [a, b, c]
}
resilient fn inner(log: List<Number>) -> Result<String, String>
    deadline(5s)
    budget(tokens: 100)
    fallback(Err("мало"))
{
    append(log, 1)
    chargeBudget(60)
    return Ok("ok")
}
fn main() -> Number {
    println(budgetLeft())
    let l = []
    println(model_call(l), len(l))
    let m = []
    let r = model_call(m)
    println(r, len(m))
    let n = []
    println(outer(n), len(n))
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let l = lines(&o);
    assert_eq!(l[3], "[Ok(\"ok\"), Ok(\"ok\"), Err(\"мало\")] 3", "зовнішній бюджет 150 вичерпується на третьому виклику, хоч власний у кожного 100: {l:?}");
    assert_eq!(l[0], "nil", "поза бюджетом budgetLeft() = nil: {l:?}");
    assert_eq!(l[1], "Ok(\"відповідь\") 1", "{l:?}");
    assert_eq!(l[2], "Ok(\"відповідь\") 1", "бюджет не переходить між викликами: {l:?}");
}

#[test]
fn exhausted_budget_goes_to_fallback_without_retrying() {
    let o = run("budget_out", r#"
resilient fn agent(log: List<Number>) -> Result<String, String>
    deadline(5s)
    retries(5)
    fallback(Ok("запасна"))
    budget(tokens: 100)
{
    append(log, 1)
    chargeBudget(60)
    chargeBudget(60)
    return Ok("повна")
}
fn main() -> Number {
    let l = []
    println(agent(l), len(l))
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["Ok(\"запасна\") 1"], "вичерпаний бюджет повторами не лікується");
}

#[test]
fn budget_left_reports_the_tightest_scope_and_charge_rejects_bad_input() {
    let o = run("budget_left", r#"
resilient fn f() -> Number
    deadline(5s)
    budget(tokens: 100, cost: 2)
{
    chargeBudget(30, 0.5)
    println(budgetLeft())
    return 0
}
fn main() -> Number {
    f()
    chargeBudget(5)
    println("поза бюджетом нічого не списується")
    let r = chargeBudget(-1)
    return 0
}
"#);
    assert_ne!(o.code, 0, "від'ємна сума — помилка");
    let l = lines(&o);
    assert!(l[0].contains("\"tokens\": 70") && l[0].contains("\"cost\": 1.5"), "{l:?}");
    assert_eq!(l[1], "поза бюджетом нічого не списується");
    assert!(o.stderr.contains("невід'ємним"), "{}", o.stderr);
}

#[test]
fn traced_prints_start_retry_and_result_events() {
    let o = run("traced", r#"
resilient fn flaky(log: List<Number>) -> Result<Number, String>
    deadline(5s)
    retries(2)
    traced
{
    append(log, 1)
    if (len(log) < 2) { return Err("раз") }
    return Ok(len(log))
}
fn main() -> Number {
    let l = []
    println(flaky(l))
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let ev: Vec<&str> = o.stdout.lines().filter(|l| l.contains("\"msg\":\"trace\"")).collect();
    let kinds: Vec<String> = ev.iter().map(|l| l.split("\"event\":\"").nth(1).unwrap().split('"').next().unwrap().to_string()).collect();
    assert_eq!(kinds, ["start", "retry", "ok"], "{}", o.stdout);
    assert!(ev[0].contains("\"fn\":\"flaky\""), "{}", ev[0]);
    assert!(ev[2].contains("\"result\":\"Ok(2)\"") && ev[2].contains("\"ms\":"), "{}", ev[2]);
    assert!(lines(&o).contains(&"Ok(2)"));
}

const DURABLE_PROG: &str = r#"
resilient fn expensive(n: Number) -> Result<Map<String, Number>, String>
    deadline(5s)
    durable
{
    println("виконую", n)
    return Ok({"n": n, "sq": n * n})
}
fn main() -> Number {
    println(expensive(6))
    println(expensive(7))
    return 0
}
"#;

#[test]
fn durable_results_survive_a_restart() {
    let d = tmp("durable");
    let jr = d.join("journal");
    let env = [("OBERIH_DURABLE_DIR", jr.to_str().unwrap())];
    let first = run_in(&d, DURABLE_PROG, &env, &[]);
    assert_eq!(first.code, 0, "{}{}", first.stdout, first.stderr);
    assert_eq!(lines(&first), ["виконую 6", "Ok({\"n\": 6, \"sq\": 36})", "виконую 7", "Ok({\"n\": 7, \"sq\": 49})"], "{}", first.stdout);
    let second = run_in(&d, DURABLE_PROG, &env, &[]);
    assert_eq!(second.code, 0, "{}{}", second.stdout, second.stderr);
    assert_eq!(lines(&second), ["Ok({\"n\": 6, \"sq\": 36})", "Ok({\"n\": 7, \"sq\": 49})"], "після перезапуску виклики не виконуються знову: {}", second.stdout);
    // Видалили журнал — функція знову виконується.
    std::fs::remove_dir_all(&jr).unwrap();
    let third = run_in(&d, DURABLE_PROG, &env, &[]);
    assert_eq!(lines(&third)[0], "виконую 6", "{}", third.stdout);
}

#[test]
fn durable_does_not_record_failures_and_reports_corruption() {
    let d = tmp("durable_bad");
    let jr = d.join("journal");
    let env = [("OBERIH_DURABLE_DIR", jr.to_str().unwrap())];
    let o = run_in(&d, r#"
resilient fn f(x: Number) -> Result<Number, String>
    deadline(5s)
    durable
{
    println("виконую")
    return Err("ні")
}
fn main() -> Number {
    println(f(1))
    println(f(1))
    return 0
}
"#, &env, &[]);
    assert_eq!(lines(&o), ["виконую", "Err(\"ні\")", "виконую", "Err(\"ні\")"], "{}", o.stdout);
    // Пошкоджений запис — гучна помилка з підказкою, а не тихий пропуск.
    let o = run_in(&d, DURABLE_PROG, &env, &[]);
    assert_eq!(o.code, 0);
    let rec = std::fs::read_dir(&jr).unwrap().filter_map(|e| e.ok()).find(|e| e.file_name().to_string_lossy().starts_with("expensive")).unwrap().path();
    std::fs::write(&rec, "сміття").unwrap();
    let o = run_in(&d, DURABLE_PROG, &env, &[]);
    assert_ne!(o.code, 0);
    assert!(format!("{}{}", o.stdout, o.stderr).contains("пошкоджено"), "{}{}", o.stdout, o.stderr);
}

#[test]
fn durable_respects_the_sandbox_write_permission() {
    let d = tmp("durable_sbx");
    let jr = d.join("journal");
    let env = [("OBERIH_DURABLE_DIR", jr.to_str().unwrap())];
    let o = run_in(&d, DURABLE_PROG, &env, &["--sandbox", "--os-sandbox=off"]);
    assert_ne!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(format!("{}{}", o.stdout, o.stderr).contains("--allow-"), "{}{}", o.stdout, o.stderr);
    assert!(!jr.exists(), "пісочниця не дозволила створити журнал");
}

// ---------------------------------------------------------------- без рекурсії Rust

#[test]
fn deep_resilient_recursion_has_no_small_limit() {
    let o = run("deep_resil", r#"
resilient fn sum(n: Number) -> Number
    deadline(120s)
{
    if (n == 0) { return 0 }
    return n + sum(n - 1)
}
fn main() -> Number {
    println(sum(100000) == 5000050000)
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["true"], "{}", o.stdout);
}

#[test]
fn deadline_interrupts_a_sleeping_attempt_and_runs_fallback() {
    let t = std::time::Instant::now();
    let o = run("deadline_sleep", r#"
resilient fn slow() -> Result<Number, String>
    deadline(200ms)
    fallback(Ok(-1))
{
    sleep(5000)
    return Ok(1)
}
fn main() -> Number {
    println(slow())
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["Ok(-1)"], "{}", o.stdout);
    assert!(t.elapsed() < std::time::Duration::from_millis(3000), "сон не перервано: {:?}", t.elapsed());
}

#[test]
fn spawned_resilient_functions_run_concurrently() {
    let t = std::time::Instant::now();
    let o = run("spawn_resil", r#"
resilient fn w(x: Number) -> Number
    deadline(5s)
{
    sleep(1000)
    return x
}
fn main() -> Number {
    let a = spawn w(1)
    let b = spawn w(2)
    println(a.join() + b.join())
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["3"], "{}", o.stdout);
    assert!(t.elapsed() < std::time::Duration::from_millis(1900), "не паралельно: {:?}", t.elapsed());
}

#[test]
fn modifier_map_risks_total_deadline_retry_pool_and_fallback_never_cached() {
    let t0 = std::time::Instant::now();
    let o = run("risk_map", r#"resilient fn slowFail(log: List<Number>) -> Result<Number, String>
    deadline(350ms)
    retries(10)
    fallback(Err("fb"))
{
    append(log, 1)
    sleep(100)
    return Err("x")
}
resilient fn longSleep(n: Number) -> Number
    deadline(200ms)
    timeout(5s)
    fallback(-1)
{
    sleep(2000)
    return n
}
resilient fn budgeted(log: List<Number>) -> Result<Number, String>
    deadline(5s)
    retries(5)
    retryBudget(1)
    fallback(Err("fb"))
{
    append(log, 1)
    return Err("x")
}
resilient fn cached(log: List<Number>, k: Number) -> Result<Number, String>
    deadline(5s)
    cache(ttl: 5s)
    fallback(Ok(-1))
{
    append(log, 1)
    if (len(log) < 2) { return Err("boom") }
    return Ok(42)
}
resilient fn idem(log: List<Number>, k: Number) -> Result<Number, String>
    deadline(5s)
    idempotent(key: k)
    fallback(Ok(-1))
{
    append(log, 1)
    if (len(log) < 2) { return Err("boom") }
    return Ok(43)
}
fn main() -> Number {
    let l = []
    println(slowFail(l), len(l) <= 4)
    println(longSleep(1))
    let b = []
    println(budgeted(b), len(b))
    let c = []
    println(cached(c, 1), cached(c, 1), len(c))
    let d = []
    println(idem(d, 1), idem(d, 1), len(d))
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(t0.elapsed().as_secs() < 5, "дедлайн має бути загальним, а не на спробу");
    assert_eq!(lines(&o), [
        "Err(\"fb\") true",
        "-1",
        "Err(\"fb\") 2",
        "Ok(-1) Ok(42) 2",
        "Ok(-1) Ok(43) 2",
    ]);
}

#[test]
fn emergency_fallback_catches_a_crashed_fallback_and_hard_errors_are_not_masked() {
    let o = run("risk_emergency", r#"resilient fn emer(n: Number) -> Number
    deadline(5s)
    fallback(1 / 0)
    emergencyFallback(-9)
{
    return Err("x")?
}
resilient fn emer2(n: Number) -> Result<Number, String>
    deadline(5s)
    fallback(Err("fb"))
    emergencyFallback(Ok(-8))
{
    return Err("x")
}
fn main() -> Number {
    println(emer(1))
    println(emer2(1))
    return 0
}
"#);
    assert_eq!(lines(&o), ["-9", "Ok(-8)"], "{}{}", o.stdout, o.stderr);
    let o = run("risk_hard", r#"
resilient fn t(n: Number) -> Number
    deadline(5s)
    retries(2)
    fallback(-1)
{
    return 1 / 0
}
fn main() -> Number {
    println(t(1))
    return 0
}
"#);
    assert_ne!(o.code, 0, "помилка виконання (баг) не має маскуватись fallback-ом");
}
