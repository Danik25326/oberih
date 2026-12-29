//! JIT числових функцій: результат (і помилки) мають збігатися з інтерпретатором.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_oberih");

struct Out { code: i32, text: String, took: Duration }

fn run(name: &str, src: &str, nojit: bool) -> Out {
    let d: PathBuf = std::env::temp_dir().join(format!("oberih_jit_e2e_{}_{}_{}", std::process::id(), name, nojit));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join("prog.obh");
    std::fs::write(&p, src).unwrap();
    let mut c = Command::new(BIN);
    c.arg("run").arg(&p).current_dir(&d).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if nojit { c.env("OBERIH_NOJIT", "1"); } else { c.env_remove("OBERIH_NOJIT"); }
    if name.starts_with("eager") { c.env("OBERIH_JIT_EAGER", "1"); } else { c.env_remove("OBERIH_JIT_EAGER"); }
    let t = Instant::now();
    let o = c.output().unwrap();
    Out { code: o.status.code().unwrap_or(-1), text: format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)), took: t.elapsed() }
}

/// Запускає програму з JIT і без; вивід має збігатися. Повертає вивід із JIT.
fn same(name: &str, src: &str) -> Out {
    let a = run(name, src, true);
    let b = run(name, src, false);
    assert_eq!(a.text, b.text, "JIT і інтерпретатор розійшлися у `{}`", name);
    assert_eq!(a.code, b.code);
    b
}

const LIB: &str = r#"
fn divz(a: Number, b: Number) -> Number {
    let i = 0
    while (i < 30) { i = i + 1 }
    return a / b
}
fn bits(a: Number, b: Number) -> Number {
    let i = 0
    let s = 0
    while (i < 30) {
        s = s + ((a & b) | (a ^ 5)) + (a << 2) + (b >> 1) + (~a)
        i = i + 1
    }
    return s
}
fn deep(n: Number) -> Number {
    if (n == 0) { return 0 }
    return 1 + deep(n - 1)
}
fn flag(n: Number) -> Bool {
    let i = 0
    while (i < 25) { i = i + 1 }
    return n > 3 && !(n == 7)
}
fn fib(n: Number) -> Number {
    if (n < 2) { return n }
    return fib(n - 1) + fib(n - 2)
}
fn helper(x: Number) -> Number { return x * 2 + 1 }
fn usesHelper(n: Number) -> Number {
    let s = 0
    let i = 0
    while (i < n) { s = s + helper(i)
        i = i + 1 }
    return s
}
fn mixed(x: Number) -> Number {
    let s = "a"
    let i = 0
    while (i < 3) { i = i + 1 }
    return x + i
}
"#;

fn prog(body: &str) -> String { format!("{}\nfn main() -> Number {{\n{}\n    return 0\n}}\n", LIB, body) }

#[test]
fn arithmetic_bool_and_recursion_match() {
    let o = same("ok", &prog("println(bits(12, 10))\nprintln(flag(5), flag(7), flag(2))\nprintln(fib(25))\nprintln(usesHelper(1000))\nprintln(deep(5000))\nprintln(mixed(4))"));
    assert!(o.text.contains("75025"), "{}", o.text);
}

#[test]
fn errors_are_reported_identically_after_bail() {
    let o = same("div", &prog("println(divz(6, 3))\nprintln(divz(6, 0))"));
    assert!(o.text.contains("Ділення на нуль"), "{}", o.text);
    let o = same("bit", &prog("println(bits(1.5, 2))"));
    assert!(o.text.contains("цілого числа"), "{}", o.text);
}

#[test]
fn very_deep_recursion_falls_back_to_the_interpreter() {
    let o = same("deep", &prog("println(deep(100000))"));
    assert!(o.text.contains("100000"), "{}", o.text);
}

#[test]
fn hot_numeric_loop_is_much_faster_with_jit() {
    let src = r#"
fn work(n: Number) -> Number {
    let s = 0
    let i = 0
    while (i < n) {
        s = s + i * 2 - floor(i / 3)
        i = i + 1
    }
    return s
}
fn main() -> Number {
    println(work(20000000))
    return 0
}
"#;
    let slow = run("perf", src, true);
    let fast = run("perf", src, false);
    assert_eq!(slow.text, fast.text);
    assert!(fast.text.contains("333333323333333"));
    assert!(fast.took * 4 < slow.took, "JIT {:?} vs інтерпретатор {:?}", fast.took, slow.took);
}

#[test]
fn deadline_interrupts_native_loop() {
    let src = r#"
fn spin(n: Number) -> Number {
    let i = 0
    while (i < n) { i = i + 1 }
    return i
}
resilient fn guarded(n: Number) -> Number deadline(300ms) fallback(-1) {
    return spin(n)
}
fn main() -> Number {
    println(guarded(100000000000))
    return 0
}
"#;
    let o = run("deadline", src, false);
    assert!(o.took < Duration::from_secs(5), "не перервано: {:?}\n{}", o.took, o.text);
    assert!(o.text.contains("-1"), "{}", o.text);
}

/// Рівень 1: змішаний код (списки, Map, struct, рядки, `?`, Result, замикання) у «жадібному»
/// режимі (кожна функція компілюється з першого входу) має давати той самий вивід.
#[test]
fn eager_mixed_language_code_matches_interpreter() {
    let src = r#"
struct Counter {
    n: Number
    name: String
}
fn Counter.inc(self: Counter, by: Number) -> Number {
    self.n = self.n + by
    return self.n
}
fn describe(x: Number) -> String {
    if (x < 0) { return "мінус" }
    if (x == 0) { return "нуль" }
    return "плюс " + x
}
fn sumList(xs: List<Number>) -> Number {
    let s = 0
    let i = 0
    while (i < len(xs)) {
        s = s + xs[i]
        xs[i] = xs[i] * 2
        i = i + 1
    }
    return s
}
fn safeDiv(a: Number, b: Number) -> Result<Number, String> {
    if (b == 0) { return Err("ділення") }
    return Ok(a / b)
}
fn chain(a: Number, b: Number) -> Result<Number, String> {
    let q = safeDiv(a, b)?
    return Ok(q + 1)
}
fn pick(m: Map<String, Number>, k: String) -> Number {
    return m[k]
}
fn main() -> Number {
    let c = Counter(0, "c")
    let i = 0
    while (i < 5) {
        println(c.inc(i), c.n, c.name)
        i = i + 1
    }
    println(describe(-1), describe(0), describe(7))
    let xs = [1, 2, 3, 4]
    println(sumList(xs), xs, sumList(xs))
    println(chain(10, 2), chain(1, 0))
    let m = {"a": 1, "b": 2}
    m["c"] = 3
    println(pick(m, "b"), pick(m, "c"), pick(m, "zzz"))
    let f = fn(x) => x * 3
    println(f(4), "a" + "b", 1 == 1, "x" == "x", true && false, !true)
    println(xs[10])
    return 0
}
"#;
    let o = same("eager_mixed", src);
    assert!(o.text.contains("плюс 7"), "{}", o.text);
}

#[test]
fn eager_errors_inside_native_code_match() {
    for (name, body) in [
        ("eager_idx", "let xs = [1]\n    println(xs[-1])"),
        ("eager_add", "println(1 + true)"),
        ("eager_field", "let m = 5\n    println(m.x)"),
        ("eager_set", "let xs = [1]\n    xs[5] = 2"),
        ("eager_div", "let z = 0\n    println(1 / z)"),
    ] {
        let src = format!("fn main() -> Number {{\n    {}\n    return 0\n}}\n", body);
        let o = same(name, &src);
        assert!(o.text.contains("Помилка"), "{}: {}", name, o.text);
    }
}

/// Нативні виклики між функціями (рівень 1): вкладені виклики, вихід посеред виклику
/// в інтерпретатор (рядки, `?`, помилки), глибока рекурсія понад ліміт нативної вкладеності.
#[test]
fn eager_native_calls_match_interpreter() {
    let src = r#"
struct Acc {
    total: Number
    log: String
}
fn Acc.add(self: Acc, x: Number) -> Number {
    self.total = self.total + x
    return self.total
}
fn Acc.note(self: Acc, s: String) -> Number {
    self.log = self.log + s
    return len(self.log)
}
fn leaf(x: Number) -> Number { return x + 1 }
fn mid(x: Number) -> Number { return leaf(x) * 2 }
fn top(x: Number) -> Number { return mid(x) + mid(x + 1) }
fn withText(x: Number) -> String {
    let s = "v" + x
    return s + "!"
}
fn callsText(x: Number) -> Number {
    let t = withText(x)
    return len(t)
}
fn depth(n: Number, acc: List<Number>) -> Number {
    if (n == 0) { return len(acc) }
    acc[0] = acc[0] + 1
    return depth(n - 1, acc) + 0
}
fn evenOdd(n: Number, tag: String) -> String {
    if (n == 0) { return tag }
    return oddEven(n - 1, tag + "e")
}
fn oddEven(n: Number, tag: String) -> String {
    if (n == 0) { return tag }
    return evenOdd(n - 1, tag)
}
fn bad(x: Number) -> Number {
    let xs = [1, 2]
    return xs[x] + 1
}
fn viaBad(x: Number) -> Number { return bad(x) * 2 }
fn tryChain(x: Number) -> Result<Number, String> {
    if (x > 2) { return Err("велике " + x) }
    return Ok(x)
}
fn useTry(x: Number) -> Result<Number, String> {
    let v = tryChain(x)?
    return Ok(v + 10)
}
fn main() -> Number {
    let a = Acc(0, "")
    let i = 0
    while (i < 50) {
        a.add(i)
        a.note("x")
        i = i + 1
    }
    println(a.total, a.log)
    println(top(3), top(10))
    println(callsText(5), callsText(12345))
    let acc = [0]
    println(depth(300, acc), acc)
    println(depth(5000, acc), acc)
    println(evenOdd(700, ""))
    println(viaBad(1), viaBad(0))
    println(useTry(1), useTry(5))
    println(viaBad(9))
    return 0
}
"#;
    let o = same("eager_calls", src);
    assert!(o.text.contains("1225"), "{}", o.text);
}

#[test]
fn eager_deep_nonnumeric_recursion_and_limit_errors_match() {
    let src = r#"
fn grow(n: Number, xs: List<Number>) -> Number {
    if (n == 0) { return len(xs) }
    xs[0] = xs[0] + 1
    return grow(n - 1, xs)
}
fn main() -> Number {
    let xs = [0]
    println(grow(100000, xs), xs)
    return 0
}
"#;
    let o = same("eager_deep", src);
    assert!(o.text.contains("100000"), "{}", o.text);
    let inf = r#"
fn forever(n: Number, xs: List<Number>) -> Number {
    xs[0] = n
    return forever(n + 1, xs) + 1
}
fn main() -> Number {
    println(forever(0, [0]))
    return 0
}
"#;
    let o = same("eager_inf", inf);
    assert!(o.text.contains("глибину рекурсії"), "{}", o.text);
}

#[test]
fn deadline_interrupts_loop_of_native_calls() {
    let src = r#"
fn step(xs: List<Number>) -> Number {
    xs[0] = xs[0] + 1
    return xs[0]
}
fn spin(xs: List<Number>) -> Number {
    let i = 0
    while (i < 1000000000) {
        step(xs)
        i = i + 1
    }
    return i
}
resilient fn guarded(xs: List<Number>) -> Number deadline(300ms) fallback(-1) {
    return spin(xs)
}
fn main() -> Number {
    println(guarded([0]))
    return 0
}
"#;
    let o = run("eager_deadline_calls", src, false);
    assert!(o.took < Duration::from_secs(8), "не перервано: {:?}\n{}", o.took, o.text);
    assert!(o.text.contains("-1"), "{}", o.text);
}

/// Нативні створення значень, `match`, `?`, рядки й вбудовані функції — той самий вивід,
/// включно з помилками (їх видає інтерпретатор після відмови нативного коду).
#[test]
fn eager_values_match_try_builtins_match_interpreter() {
    let src = r#"
enum Shape { Circle, Square }
fn kind(n: Number) -> String {
    match n {
        0 => { return "zero" }
        1 => { return "one" }
        _ => { return "many" }
    }
}
fn res(n: Number) -> String {
    let r = half(n)
    match r {
        Ok(v) => { return "ok " + v }
        Err(e) => { return "err " + e }
    }
}
fn half(n: Number) -> Result<Number, String> {
    if (n > 5) { return Err("big") }
    return Ok(n / 2)
}
fn chain(n: Number) -> Result<Number, String> {
    let a = half(n)?
    let b = half(a + 4)?
    return Ok(a + b)
}
fn build(n: Number) -> Number {
    let xs = [n, n + 1, 3, 4]
    let m = {"a": n, "b": [1, 2]}
    let t = [xs, xs]
    push(xs, 9)
    return len(xs) + len(keys(m)) + len(t)
}
fn strs(n: Number) -> String {
    let s = "a" + n + "b" + (n + 1)
    return strUpper(s) + strSlice(s, 0, 2)
}
fn main() -> Number {
    println(kind(0), kind(1), kind(7))
    println(res(2), res(9))
    println(chain(2), chain(9), chain(4))
    println(build(1), build(5))
    println(strs(3), strs(12))
    println(toString(12), toNumber("42"), abs(-3), max(2, 9), typeOf([1]), len("héllo"))
    println(Shape.Circle == Shape.Circle)
    return 0
}
"#;
    let o = same("eager_values", src);
    assert!(o.text.contains("err big"), "{}", o.text);
}

#[test]
fn eager_try_propagation_and_builtin_errors_match() {
    for (name, body) in [
        ("eager_try", "println(boom(3))"),
        ("eager_bi1", "println(len(5))"),
        ("eager_bi2", "println(strSlice(\"abc\", 5, 9))"),
        ("eager_bi3", "println(abs(\"x\"))"),
    ] {
        let src = format!("fn half(n: Number) -> Result<Number, String> {{\n    if (n > 2) {{ return Err(\"велике\") }}\n    return Ok(n)\n}}\nfn boom(n: Number) -> Result<Number, String> {{\n    let v = half(n)?\n    return Ok(v)\n}}\nfn main() -> Number {{\n    {}\n    return 0\n}}\n", body);
        same(name, &src);
    }
}

#[test]
fn eager_closures_and_higher_order_match() {
    let src = r#"fn apply(f: Fn(Number) -> Number, x: Number) -> Number {
    return f(x)
}
fn make(k: Number) -> Fn {
    return fn(x) => x + k
}
fn twice(f: Fn(Number) -> Number, x: Number) -> Number {
    return f(f(x))
}
fn sq(x: Number) -> Number {
    return x * x
}
fn main() -> Number {
    let add = make(7)
    let t = 0
    let i = 0
    while (i < 50) {
        t = t + apply(add, i) + twice(sq, 2) + apply(sq, i)
        i = i + 1
    }
    println(t)
    let xs = range(0, 30)
    println(reduce(filter(map(xs, fn(x) => x * 3), fn(x) => x > 20), fn(a, b) => a + b, 0))
    println(any(xs, fn(x) => x > 28))
    println(all(xs, fn(x) => x < 28))
    let f = sq
    println(f(9))
    let g = abs
    println(g(-4))
    return 0
}
"#;
    same("eager_closures", src);
}

#[test]
fn eager_errors_inside_callbacks_match() {
    for (name, body) in [
        ("eager_cb_err1", "println(map(range(0, 5), fn(x) => 10 / (x - 3)))"),
        ("eager_cb_err2", "println(map(range(0, 5), fn(x) => abs(\"s\")))"),
        ("eager_cb_err3", "let f = fn(x) => len(x)\n    println(f(5))"),
        ("eager_cb_err4", "println(reduce(range(0, 5), fn(a, b) => a + b, \"s\"))"),
    ] {
        let src = format!("fn main() -> Number {{\n    {}\n    return 0\n}}\n", body);
        same(name, &src);
    }
}

#[test]
fn eager_deadline_in_callback_loop() {
    let src = r#"fn apply(f: Fn(Number) -> Number, x: Number) -> Number {
    return f(x)
}
fn spin(n: Number) -> Number {
    let i = 0
    let t = 0
    let k = fn(x) => x + 1
    while (true) {
        t = apply(k, t)
        i = i + 1
    }
    return t
}
resilient fn run(n: Number) -> Number deadline(300ms) fallback(-1) {
    return spin(n)
}
fn main() -> Number {
    println(run(1))
    return 0
}
"#;
    let o = same("eager_cb_deadline", src);
    assert!(o.text.contains("-1"), "{}", o.text);
}

/// Нескінченна числова рекурсія раніше ганяла нативний код на кожному рівні інтерпретатора
/// (квадратична робота, ≈17 с до ліміту глибини). Тепер після відмови діє «охолодження».
#[test]
fn runaway_numeric_recursion_hits_the_limit_quickly() {
    let dir = std::env::temp_dir().join(format!("oberih_rec_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("rec.obh");
    std::fs::write(&f, "fn f(n: Number) -> Number { return f(n) }\nfn main() -> Number { return f(1) }\n").unwrap();
    let t = std::time::Instant::now();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_oberih")).arg("run").arg(&f).output().unwrap();
    let took = t.elapsed();
    let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(text.contains("глибину рекурсії"), "{}", text);
    assert!(took.as_secs_f64() < 5.0, "занадто повільно: {:?}", took);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------------
// Регіональний JIT (гарячі числові цикли в регістрах) та інтринсики вбудованих функцій.
// ---------------------------------------------------------------------------------------------

#[test]
fn region_loops_match_interpreter() {
    let src = r#"fn sq(x: Number) -> Number { return x * x }
fn main() {
    // 1. break / continue / вкладені цикли / bool-локальна
    let total = 0
    let i = 0
    let seen = false
    while (i < 3000) {
        let j = 0
        while (j < 7) {
            j = j + 1
            if (j == 3) { continue }
            if (i == 2500 && j == 5) { seen = true }
            total = total + j * i % 11
        }
        if (i == 2900) { break }
        i = i + 1
    }
    println(total, i, seen)
    // 3. виклики числової функції й вбудованих
    let acc = 0
    let m = 0
    while (m < 5000) {
        acc = acc + sq(m % 13) + abs(floor(m / 3)) + sqrt(m) + min(m, 100) + max(m, 4900)
        m = m + 1
    }
    println(acc)
    // 4. рядок і список поза регіоном
    let s = "ok"
    let xs = [1, 2, 3]
    let n = 0
    while (n < 2000) { n = n + 1 }
    println(s, xs, n)
    // 5. змінна оголошена в циклі й не видима після
    let z = 0
    let q = 0
    while (q < 1000) {
        let t = q * 2
        z = z + t
        q = q + 1
    }
    println(z)
    // 6. бітові
    let b = 0
    let c = 0
    while (c < 4000) { b = b ^ (c << 2) | (c & 7)
        c = c + 1 }
    println(b)
}
"#;
    let a = same("region_mix", src);
    let b = same("eager_region_mix", src);
    assert_eq!(a.text, b.text);
    assert!(a.text.contains("87006 2900 true"), "{}", a.text);
}

#[test]
fn region_error_in_loop_is_identical() {
    let src = r#"fn main() {
    let i = 0
    let acc = 100
    while (i < 100000) {
        acc = acc - 1
        if (i == 70000) { acc = acc / (i - 70000) }
        i = i + 1
    }
    println(acc)
}
"#;
    let a = same("region_divzero", src);
    assert_ne!(a.code, 0);
    assert!(a.text.contains("Ділення на нуль"), "{}", a.text);
    same("eager_region_divzero", src);
}

#[test]
fn region_loop_respects_deadline() {
    let src = r#"fn spin() -> Number {
    let i = 0
    while (true) { i = i + 1 }
    return i
}
resilient fn guarded() -> Number
    deadline(1s)
{
    return spin()
}
fn main() {
    let r = guarded()
    println(r)
}
"#;
    let a = run("region_deadline", src, false);
    assert!(a.text.contains("timeout"), "{}", a.text);
    assert!(a.took < Duration::from_secs(10), "{:?}", a.took);
}

#[test]
fn math_intrinsics_match_stdlib() {
    let src = r#"fn main() {
    let xs = [-2.5, 2.5, 0.0, -0.0, 100000000000.5, 7.0]
    let i = 0
    let acc = 0
    while (i < 3000) {
        for (x in xs) {
            acc = acc + abs(x) + floor(x) + ceil(x) + sqrt(abs(x)) + min(x, 1) + max(x, -1) + min(1, x) + max(-1, x)
        }
        i = i + 1
    }
    println(acc)
    let nan = sqrt(-1)
    println(min(nan, 1), max(1, nan), min(1, nan), max(nan, 1), floor(-0.5), ceil(-0.5), sqrt(-1))
    println(abs(-3i))
}
"#;
    let a = run("intr", src, true);
    let b = run("intr", src, false);
    let c = run("eager_intr", src, false);
    assert_eq!(a.text, b.text);
    assert_eq!(a.text, c.text);
}
