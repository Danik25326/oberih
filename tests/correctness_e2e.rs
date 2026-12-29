//! Регресії коректності: кожна програма має дати очікуваний результат або діагностику.

use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_oberih");

fn run(cmd: &str, name: &str, src: &str, eager: bool) -> (i32, String) {
    let d = std::env::temp_dir().join(format!("oberih_corr_{}_{}_{}", std::process::id(), name, eager));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join("prog.obh");
    std::fs::write(&p, src).unwrap();
    let mut c = Command::new(BIN);
    c.arg(cmd).arg(&p).current_dir(&d).stdin(Stdio::null());
    if eager { c.env("OBERIH_JIT_EAGER", "1"); } else { c.env_remove("OBERIH_JIT_EAGER"); }
    let o = c.output().unwrap();
    (o.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

fn out(name: &str, src: &str) -> String {
    let (_, a) = run("run", name, src, false);
    let (_, b) = run("run", name, src, true);
    assert_eq!(a, b, "JIT і інтерпретатор розійшлися: {}", name);
    a
}

fn rejected(name: &str, src: &str, needle: &str) {
    let (code, text) = run("run", name, src, false);
    assert_ne!(code, 0, "{}: програма мала бути відхилена\n{}", name, text);
    assert!(text.contains(needle), "{}: очікували «{}», отримали:\n{}", name, needle, text);
}

#[test]
fn subtraction_without_spaces_is_subtraction() {
    let o = out("minus", r#"
fn f(n: Number) -> Number {
    return n-1
}
fn fib(n: Number) -> Number {
    if (n < 2) { return n }
    return fib(n-1) + fib(n-2)
}
fn main() -> Number {
    let a = 5
    println(10-3, f(5), fib(10), a -1, a - 1, a-1, -2, 3 * -2, [1, -2])
    return 0
}
"#);
    assert_eq!(o.trim(), "7 4 55 4 4 4 -2 -6 [1, -2]");
}

#[test]
fn fmt_keeps_subtraction_intact() {
    let d = std::env::temp_dir().join(format!("oberih_corr_fmt_{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join("x.obh");
    std::fs::write(&p, "fn f(n: Number) -> Number {\n    return n-1\n}\n").unwrap();
    Command::new(BIN).arg("fmt").arg(&p).output().unwrap();
    let t = std::fs::read_to_string(&p).unwrap();
    assert!(t.contains("n - 1") || t.contains("n-1"), "{}", t);
    assert!(!t.contains("\n    -1"), "{}", t);
}

#[test]
fn enum_values_pass_through_functions() {
    let o = out("enumfn", r#"
enum C { Red, Green }
fn pick(c: C) -> C {
    return c
}
fn main() -> Number {
    println(pick(C.Green))
    return 0
}
"#);
    assert_eq!(o.trim(), "C.Green");
}

#[test]
fn mixed_list_literal_is_a_type_error() {
    rejected("mixlist", "fn main() -> Number {\n    let xs: List<Number> = [1, \"two\"]\n    return 0\n}\n", "різні типи");
}

#[test]
fn missing_return_on_some_path_is_rejected() {
    rejected("noret", "fn f(n: Number) -> Number {\n    if (n > 0) { return 1 }\n}\nfn main() -> Number {\n    println(f(0))\n    return 0\n}\n", "не всі шляхи");
}

#[test]
fn unknown_method_is_rejected_before_running() {
    rejected("nomethod", "struct P {\n    x: Number\n}\nfn main() -> Number {\n    let p = P(1)\n    println(p.nothing())\n    return 0\n}\n", "не має методу");
}

#[test]
fn non_exhaustive_enum_match_is_rejected() {
    rejected("matchmiss", "enum C { Red, Green, Blue }\nfn n(c: C) -> String {\n    return match c {\n        Red => \"r\",\n        Green => \"g\"\n    }\n}\nfn main() -> Number {\n    println(n(C.Blue))\n    return 0\n}\n", "не покриває");
}

#[test]
fn match_with_no_matching_arm_fails_loudly() {
    rejected("matchnone", "fn main() -> Number {\n    let k = 7\n    let r = match k {\n        1 => \"a\",\n        2 => \"b\"\n    }\n    println(r)\n    return 0\n}\n", "жодна гілка");
}

#[test]
fn list_read_out_of_range_is_an_error_with_line_and_stack() {
    let (code, t) = run("run", "oob", "fn get(l: List<Number>) -> Number {\n    return l[5]\n}\nfn main() -> Number {\n    println(get([1]))\n    return 0\n}\n", false);
    assert_ne!(code, 0);
    assert!(t.contains("поза межами"), "{}", t);
    assert!(t.contains("на рядку 2"), "{}", t);
    assert!(t.contains("fn get (рядок 2)") && t.contains("fn main (рядок 5)"), "{}", t);
    let (_, t2) = run("run", "oob", "fn get(l: List<Number>) -> Number {\n    return l[5]\n}\nfn main() -> Number {\n    println(get([1]))\n    return 0\n}\n", true);
    assert!(t2.contains("fn get (рядок 2)"), "{}", t2);
}

#[test]
fn duplicate_function_is_rejected() {
    rejected("dup", "fn f() -> Number { return 1 }\nfn f() -> Number { return 2 }\nfn main() -> Number {\n    println(f())\n    return 0\n}\n", "кілька разів");
}

#[test]
fn ignored_result_is_rejected() {
    rejected("ignerr", "fn save() -> Result<Number, String> { return Err(\"x\") }\nfn main() -> Number {\n    save()\n    println(\"saved ok\")\n    return 0\n}\n", "проігноровано");
}

#[test]
fn else_if_break_continue_compound_assign_modulo_nil_and_bare_return() {
    let o = out("lang35", r#"
struct Box {
    n: Number
}
fn classify(a: Number) -> String {
    if (a < 3) {
        return "small"
    } else if (a < 10) {
        return "mid"
    } else {
        return "big"
    }
}
fn nothing(x: Number) {
    if (x > 0) {
        return
    }
    println("neg")
}
fn main() -> Number {
    println(classify(1), classify(7), classify(70))
    println(7 % 3, -7 % 3, 7.5 % 2, 6 % 3)
    let s = 0
    let i = 0
    while (i < 100) {
        i += 1
        if (i % 2 == 0) { continue }
        if (i > 9) { break }
        s += i
    }
    println(s, i)
    let t = 0
    for (x in [1, 2, 3, 4, 5, 6]) {
        if (x == 2) { continue }
        if (x == 5) { break }
        t += x * 10
    }
    println(t)
    let b = Box(5)
    b.n *= 3
    b.n -= 1
    b.n /= 2
    b.n %= 5
    println(b.n)
    let l = [1, 2, 3]
    l[1] += 40
    println(l)
    nothing(1)
    nothing(-1)
    let z = nil
    println(z)
    return 0
}
"#);
    assert_eq!(o.trim(), "small mid big\n1 -1 1.5 0\n25 11\n80\n2\n[1, 42, 3]\nneg\nnil");
}

#[test]
fn break_outside_loop_and_inside_match_are_rejected() {
    rejected("brk1", "fn main() -> Number {\n    break\n    return 0\n}\n", "поза циклом");
    rejected("brk2", "fn main() -> Number {\n    let i = 0\n    while (i < 3) {\n        i += 1\n        let r = match i {\n            1 => { break },\n            _ => 2\n        }\n    }\n    return 0\n}\n", "всередині гілки match");
}

#[test]
fn modulo_by_zero_is_an_error_in_every_tier() {
    for eager in [false, true] {
        let (code, t) = run("run", "mod0", "fn m(a: Number, b: Number) -> Number {\n    return a % b\n}\nfn main() -> Number {\n    println(m(5, 0))\n    return 0\n}\n", eager);
        assert_ne!(code, 0, "{}", t);
        assert!(t.contains("Ділення на нуль"), "{}", t);
    }
}

#[test]
fn fmt_keeps_else_if_and_compound_assignment() {
    let d = std::env::temp_dir().join(format!("oberih_corr_fmt2_{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join("x.obh");
    std::fs::write(&p, "fn f(a: Number) -> Number {\n    let r = 0\n    if (a < 1) {\n        r += 1\n    } else if (a < 2) {\n        r -= 1\n    } else {\n        r *= 2\n    }\n    return r\n}\n").unwrap();
    Command::new(BIN).arg("fmt").arg(&p).output().unwrap();
    let t = std::fs::read_to_string(&p).unwrap();
    assert!(t.contains("} else if (a < 2) {") && t.contains("r += 1") && t.contains("r *= 2"), "{}", t);
}

#[test]
fn modifier_expressions_are_checked() {
    rejected("fbname", "resilient fn f(n: Number) -> Number\n    deadline(1s)\n    fallback(nope(n))\n{\n    return n\n}\nfn main() -> Number {\n    println(f(1))\n    return 0\n}\n", "nope");
    rejected("fbtype", "resilient fn f(n: Number) -> Number\n    deadline(1s)\n    fallback(\"text\")\n{\n    return n\n}\nfn main() -> Number {\n    println(f(1))\n    return 0\n}\n", "fallback має тип");
}

#[test]
fn string_index_interpolation_unicode_escape() {
    let o = out("strings", r#"
struct P {
    x: Number
    y: Number
}
fn main() -> Number {
    let s = "héllo"
    println(s[1])
    let p = P(1, 2)
    let n = "світ"
    println("привіт, ${n}! ${1 + 2}${p.x} \${x} ${"in" + "ner"} \u{41}")
    println("${len(s)}-${len(s)}")
    return 0
}
"#);
    assert!(o.contains("é\n"), "{}", o);
    assert!(o.contains("привіт, світ! 31 ${x} inner A"), "{}", o);
    assert!(o.contains("5-5"), "{}", o);
}

#[test]
fn string_index_out_of_range_is_error() {
    let (code, t) = run("run", "sidx", "fn main() -> Number {\n let s = \"ab\"\n println(s[5])\n return 0\n}\n", false);
    assert_ne!(code, 0);
    assert!(t.contains("поза межами рядка"), "{}", t);
}

#[test]
fn const_cannot_be_reassigned() {
    rejected("const", "fn main() -> Number {\n const a = 5\n a = 6\n return 0\n}\n", "const");
    let o = out("const_ok", "fn main() -> Number {\n const a = 5\n let b = a * 2\n println(b)\n return 0\n}\n");
    assert!(o.contains("10"), "{}", o);
}

const SHAPES: &str = r#"
enum Shape {
    Circle(Number),
    Rect(Number, Number),
    Named(String),
    Empty
}

fn area(s: Shape) -> Number {
    return match s {
        Circle(r) => 3 * r * r,
        Rect(w, h) => w * h,
        Named(n) => len(n),
        Empty => 0
    }
}

fn main() -> Number {
    let shapes = [Shape.Circle(2), Shape.Rect(3, 4), Shape.Named("abc"), Shape.Empty]
    let total = 0
    for (s in shapes) {
        total += area(s)
    }
    println(total)
    println(Shape.Rect(1, 2))
    let i = 0
    let acc = 0
    while (i < 3000) {
        acc += area(Shape.Rect(i, 2))
        i += 1
    }
    println(acc)
    return 0
}
"#;

#[test]
fn enum_with_data_works_in_every_tier() {
    let o = out("enum_data", SHAPES);
    assert!(o.contains("27\n"), "{}", o);
    assert!(o.contains("Rect(1, 2)"), "{}", o);
    assert!(o.contains("8997000"), "{}", o);
}

#[test]
fn enum_with_data_is_type_checked() {
    rejected("enum_arity", &SHAPES.replace("Shape.Rect(3, 4)", "Shape.Rect(3)"), "очікує 2 значень");
    rejected("enum_type", &SHAPES.replace("Shape.Circle(2)", "Shape.Circle(\"x\")"), "очікується Number");
    rejected("enum_bare", &SHAPES.replace("Shape.Circle(2)", "Shape.Circle"), "містить дані");
    rejected("enum_exh", &SHAPES.replace("        Empty => 0\n", ""), "match не покриває");
    rejected("enum_pat", &SHAPES.replace("Rect(w, h) => w * h", "Rect(w) => w"), "має 2 значень");
}

#[test]
fn module_level_const() {
    let o = out("topconst", r#"
const LIMIT: Number = 10
const GREETING: String = "hi ${LIMIT}"
const DOUBLE: Number = LIMIT * 2

fn main() -> Number {
    let t = 0
    for (i in range(0, LIMIT)) { t += i }
    println("${GREETING} ${t} ${DOUBLE}")
    return 0
}
"#);
    assert!(o.contains("hi 10 45 20"), "{}", o);
    rejected("topconst_type", "const A: String = 5\nfn main() -> Number {\n return 0\n}\n", "String");
    rejected("topconst_notype", "const A = 5\nfn main() -> Number {\n return 0\n}\n", "потребує тип");
}

const NESTED: &str = r#"
enum Shape {
    Circle(Number),
    Rect(Number, Number),
    Empty
}
enum Wrap {
    One(Shape),
    Pair(Shape, Shape),
    Nothing
}

fn describe(w: Wrap) -> String {
    return match w {
        One(Circle(r)) => "circle ${r}",
        One(Rect(a, 0)) => "flat ${a}",
        One(Rect(a, b)) => "rect ${a}x${b}",
        One(Empty) => "empty",
        Pair(Circle(a), Circle(b)) => "two circles ${a + b}",
        Pair(x, Empty) => "pair with empty",
        Pair(_, _) => "other pair",
        Nothing => "nothing"
    }
}

fn first(r: Result<Shape, String>) -> String {
    return match r {
        Ok(Circle(x)) => "ok circle ${x}",
        Ok(Rect(w, h)) => "ok rect ${w * h}",
        Ok(_) => "ok other",
        Err("boom") => "boom!",
        Err(e) => "err ${e}"
    }
}

fn main() -> Number {
    println(describe(Wrap.One(Shape.Circle(2))))
    println(describe(Wrap.One(Shape.Rect(5, 0))))
    println(describe(Wrap.One(Shape.Rect(5, 6))))
    println(describe(Wrap.One(Shape.Empty)))
    println(describe(Wrap.Pair(Shape.Circle(1), Shape.Circle(2))))
    println(describe(Wrap.Pair(Shape.Rect(1, 1), Shape.Empty)))
    println(describe(Wrap.Pair(Shape.Empty, Shape.Circle(1))))
    println(describe(Wrap.Nothing))
    println(first(Ok(Shape.Circle(3))))
    println(first(Ok(Shape.Rect(2, 3))))
    println(first(Ok(Shape.Empty)))
    println(first(Err("boom")))
    println(first(Err("x")))
    let i = 0
    let n = 0
    while (i < 200000) {
        let w = Wrap.Pair(Shape.Circle(i), Shape.Circle(1))
        match w {
            Pair(Circle(a), Circle(b)) => { n += 1 },
            _ => { n += 100 }
        }
        i += 1
    }
    println(n)
    return 0
}
"#;

#[test]
fn nested_patterns_work_in_every_tier() {
    let o = out("nested", NESTED);
    for want in ["circle 2\n", "flat 5\n", "rect 5x6\n", "empty\n", "two circles 3\n", "pair with empty\n",
                 "other pair\n", "nothing\n", "ok circle 3\n", "ok rect 6\n", "ok other\n", "boom!\n", "err x\n", "200000\n"] {
        assert!(o.contains(want), "немає {:?} у виводі:\n{}", want, o);
    }
}

#[test]
fn nested_match_exhaustiveness_is_real() {
    rejected("nested_missing", &NESTED.replace("        One(Empty) => \"empty\",\n", ""), "match не покриває: One");
}

#[test]
fn match_inside_a_loop_does_not_leak_stack() {
    // раніше кожна ітерація лишала значення на стеку (3 млн ітерацій ≈ 700 МБ)
    let o = out("matchleak", r#"
fn main() -> Number {
    let i = 0
    let t = 0
    while (i < 2000000) {
        let r = match i % 3 {
            0 => 1,
            1 => 2,
            _ => 3
        }
        t += r
        i += 1
    }
    println(t)
    return 0
}
"#);
    assert!(o.contains("3999999"), "{}", o);
}

const INTS: &str = r#"
fn fact(n: Int) -> Int {
    if (n <= 1i) { return 1i }
    return n * fact(n - 1i)
}

fn main() -> Number {
    println(fact(20i))
    let big = 9223372036854775807i
    println(big)
    println(big - 1i)
    println(7i / 2i)
    println(-7i % 3i)
    println(1i << 40i)
    println(toInt(41.0) + 1i)
    println(toNumber(5i) + 0.5)
    println(typeOf(5i))
    println("n=${5i}" + toString(3i))
    println(5i == 5i)
    println(5i < 6i)
    let b = bytes("héllo")
    println(len(b))
    println(b[1])
    println(bytesToHex(b))
    println(bytesToString(bytesSlice(b, 0, 3)))
    println(bytesFromHex("00ff10"))
    let c = b + bytes("!")
    println(len(c))
    println(bytesToList(bytesSlice(c, 0, 2)))
    println(big + 1i)
    return 0
}
"#;

#[test]
fn int_and_bytes_work_in_every_tier() {
    let (code, o) = run("run", "ints", INTS, false);
    let (_, e) = run("run", "ints", INTS, true);
    assert_eq!(o, e, "JIT і інтерпретатор розійшлися");
    assert_ne!(code, 0, "останній рядок мав дати переповнення");
    for want in ["2432902008176640000\n", "9223372036854775807\n", "9223372036854775806\n", "\n3\n", "\n-1\n", "1099511627776\n",
                 "\n42\n", "5.5\n", "\nInt\n", "n=53\n", "68c3a96c6c6f\n", "Ok(\"hé\")", "[104, 195]\n", "Переповнення Int"] {
        assert!(o.contains(want), "немає {:?} у виводі:\n{}", want, o);
    }
}

#[test]
fn int_and_number_do_not_mix() {
    rejected("int_mix", "fn main() -> Number {\n let a = 1i + 2.5\n return 0\n}\n", "Int і Number");
    rejected("int_mix2", "fn main() -> Number {\n let a: Number = 5i\n return 0\n}\n", "Int");
    rejected("int_cmp", "fn main() -> Number {\n let a = 1i < 2\n return 0\n}\n", "порівняння");
}

#[test]
fn int_division_and_conversion_errors() {
    let (c, t) = run("run", "idiv0", "fn main() -> Number {\n let z = 0i\n println(1i / z)\n return 0\n}\n", false);
    assert_ne!(c, 0); assert!(t.contains("Ділення на нуль"), "{}", t);
    let (c, t) = run("run", "toint", "fn main() -> Number {\n println(toInt(2.5))\n return 0\n}\n", false);
    assert_ne!(c, 0); assert!(t.contains("не ціле"), "{}", t);
    let (c, t) = run("run", "lit", "fn main() -> Number {\n println(99999999999999999999i)\n return 0\n}\n", false);
    assert_ne!(c, 0); assert!(t.contains("64 біти"), "{}", t);
}

#[test]
fn bytes_roundtrip_and_errors() {
    let o = out("bytesrt", r#"
fn main() -> Number {
    let b = bytesFromHex("00ff10")?
    println(bytesToHex(b + bytes("A")))
    println(match bytesFromHex("zz") { Ok(_) => "ok", Err(e) => "bad hex" })
    println(match bytesToString(bytesFromHex("ff")?) { Ok(_) => "utf8", Err(e) => "not utf8" })
    println(jsonStringify([1i, 2i]))
    println(sort([3i, 1i, 2i]))
    return 0
}
"#);
    assert!(o.contains("00ff1041"), "{}", o);
    assert!(o.contains("bad hex") && o.contains("not utf8"), "{}", o);
    assert!(o.contains("[1,2]") && o.contains("[1, 2, 3]"), "{}", o);
    let (c, t) = run("run", "boob", "fn main() -> Number {\n let b = bytes(\"ab\")\n println(b[2])\n return 0\n}\n", false);
    assert_ne!(c, 0); assert!(t.contains("поза межами Bytes"), "{}", t);
}

#[test]
fn native_int_overflow_and_edge_cases_match_the_interpreter() {
    let cases = [
        ("mul", "let x = 4611686018427387904i\n println(x * 2i)", "Переповнення Int"),
        ("add", "let x = 9223372036854775807i\n println(x + 1i)", "Переповнення Int"),
        ("sub", "let x = -9223372036854775807i\n println(x - 2i)", "Переповнення Int"),
        ("divmin", "let x = -9223372036854775807i - 1i\n println(x / -1i)", "Переповнення Int"),
        ("div0", "let x = 5i\n println(x / (x - 5i))", "Ділення на нуль"),
        ("mod0", "let x = 5i\n println(x % (x - 5i))", "Ділення на нуль"),
    ];
    for (name, body, want) in cases {
        let prog = format!("fn main() -> Number {{\n {}\n return 0\n}}\n", body);
        for eager in [false, true] {
            let (code, t) = run("run", name, &prog, eager);
            assert_ne!(code, 0, "{} (eager={}): мала бути помилка", name, eager);
            assert!(t.contains(want), "{} (eager={}): {}", name, eager, t);
        }
    }
    let ok = "fn main() -> Number {\n let a = -9223372036854775807i - 1i\n println(a)\n println(3037000499i * 3037000499i)\n println(-7i / 2i)\n println(-7i % 2i)\n println(5i >= 5i)\n println(5i != 6i)\n return 0\n}\n";
    let (_, n) = run("run", "intok", ok, false);
    let (_, e) = run("run", "intok", ok, true);
    assert_eq!(n, e);
    assert!(n.contains("-9223372036854775808") && n.contains("9223372030926249001") && n.contains("-3\n-1\ntrue\ntrue"), "{}", n);
}

#[test]
fn interfaces_structural_dispatch_and_errors() {
    let ok = r#"
interface Shape {
    fn area(self) -> Number
}
struct Rect { w: Number, h: Number }
struct Circle { r: Number }
fn Rect.area(self: Rect) -> Number { return self.w * self.h }
fn Circle.area(self: Circle) -> Number { return 3 * self.r * self.r }
fn total(xs: List<Shape>) -> Number {
    let t = 0
    for (s in xs) { t = t + s.area() }
    return t
}
fn main() { println(total([Rect(2, 3), Circle(1)])) }
"#;
    assert_eq!(out("iface", ok).trim(), "9");
    let bad = ok.replace("[Rect(2, 3), Circle(1)]", "[Rect(2, 3), Bad(1)]")
        .replace("fn main()", "struct Bad { x: Number }\nfn main()");
    rejected("iface_bad", &bad, "різні типи");
    let bad2 = ok.replace("[Rect(2, 3), Circle(1)]", "Bad(1)").replace("fn total(xs: List<Shape>)", "fn total(xs: Shape)").replace("fn main()", "struct Bad { x: Number }\nfn main()");
    let _ = bad2;
}

#[test]
fn int_as_map_key() {
    let src = r#"
fn main() {
    let m = {}
    m[5i] = "five"
    m[7i] = "seven"
    println(m[5i])
    println(len(m))
    println(jsonStringify(m))
}
"#;
    let o = out("intkey", src);
    assert!(o.contains("five") && o.contains("\"5\""), "{}", o);
}

#[test]
fn interface_missing_method_is_reported() {
    let src = r#"
interface Shape { fn area(self) -> Number }
struct Bad { x: Number }
fn one(s: Shape) -> Number { return s.area() }
fn main() { println(one(Bad(1))) }
"#;
    rejected("iface_missing", src, "не реалізує");
}

fn run_dir(files: &[(&str, &str)], main: &str) -> (i32, String) {
    let d = std::env::temp_dir().join(format!("oberih_ns_{}_{}", std::process::id(), main.len()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("lib")).unwrap();
    for (n, c) in files { std::fs::write(d.join(n), c).unwrap(); }
    let o = Command::new(BIN).arg("run").arg(d.join("main.obh")).current_dir(&d).stdin(Stdio::null()).output().unwrap();
    (o.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

#[test]
fn module_namespaces() {
    let geo = "struct P { x: Number }\nfn P.get(self: P) -> Number { return self.x }\nfn helper(n: Number) -> Number { return n * 2 }\nfn mk(a: Number) -> P { return P(helper(a)) }\nprivate fn secret() -> Number { return 1 }\n";
    let other = "fn helper(n: Number) -> Number { return n + 100 }\n";
    let main = "import \"lib/geo.obh\" as g\nimport \"lib/o.obh\" as o\nfn helper(n: Number) -> Number { return n }\nfn f(p: g.P) -> Number { return p.get() }\nfn main() { println(f(g.mk(4)), g.helper(1), o.helper(1), helper(1)) }\n";
    let (c, t) = run_dir(&[("lib/geo.obh", geo), ("lib/o.obh", other), ("main.obh", main)], main);
    assert_eq!(c, 0, "{}", t);
    assert_eq!(t.trim(), "8 2 101 1");
    let bad = "import \"lib/geo.obh\" as g\nfn main() { println(g.secret()) }\n";
    let (c, t) = run_dir(&[("lib/geo.obh", geo), ("main.obh", bad)], bad);
    assert_ne!(c, 0);
    assert!(t.contains("private"), "{}", t);
}

#[test]
fn profiler_reports_functions_and_call_counts() {
    let src = "fn leaf(n: Number) -> Number { return n + 1 }\nfn main() {\n    let i = 0\n    while (i < 20000) { i = leaf(i) }\n    println(i)\n}\n";
    let (code, text) = run("profile", "prof", src, false);
    assert_eq!(code, 0, "{}", text);
    assert!(text.contains("20000"), "{}", text);
    assert!(text.contains("Профіль") && text.contains("leaf"), "{}", text);
}

#[test]
fn debugger_breakpoints_stepping_and_locals() {
    use std::io::Write;
    let d = std::env::temp_dir().join(format!("oberih_dbg_{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join("d.obh");
    std::fs::write(&p, "fn sq(x: Number) -> Number {\n    let r = x * x\n    return r\n}\nfn main() {\n    let a = 3\n    let b = sq(a)\n    println(b)\n}\n").unwrap();
    let mut c = Command::new(BIN).arg("debug").arg(&p).current_dir(&d)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    c.stdin.take().unwrap().write_all(b"b 3\nc\np x\nbt\nc\n").unwrap();
    let o = c.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("точка зупинки на рядку 3"), "{}", err);
    assert!(err.contains("x = 3"), "{}", err);
    assert!(err.contains("#1 main"), "{}", err);
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "9");
}

#[test]
fn string_append_in_place_semantics() {
    let src = "fn build(n: Number) -> String {\n    let s = \"\"\n    let i = 0\n    while (i < n) {\n        s = s + \"a\" + \"b\"\n        i = i + 1\n    }\n    return s\n}\nfn main() {\n    let r = build(5)\n    println(r)\n    let t = \"x\"\n    t = t + \"y\"\n    let u = t\n    t = t + \"z\"\n    println(u)\n    println(t)\n}\n";
    let o = out("append", src);
    assert!(o.contains("ababababab"), "{}", o);
    assert!(o.contains("xy\n") && o.contains("xyz"), "{}", o);
}

#[test]
fn struct_field_inline_paths_match_interpreter() {
    let src = r####"struct Acc {
    a: Number,
    b: Number,
    label: String,
    ok: Bool,
    xs: List<Number>
}
fn Acc.step(self: Acc, k: Number) -> Number {
    self.a = self.a + k
    self.label = self.label + "x"
    self.ok = !self.ok
    append(self.xs, self.a)
    return self.a
}
fn Acc.get(self: Acc) -> Number {
    return self.b
}
struct P { x: Number, y: Number }
fn main() -> Number {
    let c = Acc(0, 5, "s", true, [])
    let i = 0
    let t = 0
    while (i < 300) {
        t = t + c.step(i)
        i = i + 1
    }
    println(t, c.a, c.b, c.label.len(), c.ok, c.xs.len(), c.get())
    let p = P(1, 2)
    let m = {"n": 1}
    i = 0
    while (i < 100) {
        p.x = p.x + p.y
        p.y = p.x - p.y
        m.n = m.n + 1
        i = i + 1
    }
    println(p.x, p.y, m.n)
    return 0
}
"####;
    let o = out("fieldpaths", src);
    assert!(o.contains("4499950 44850 5 301 true 300 5"), "{}", o);
    assert!(o.contains("1281597540372341600000 792070839848372700000 101"), "{}", o);
}

#[test]
fn inlined_small_methods_match_every_mode() {
    let src = r####"struct V {
    x: Number,
    y: Number,
    name: String,
    on: Bool
}
interface HasX {
    fn getx(self) -> Number
}
fn V.getx(self: V) -> Number {
    return self.x
}
fn V.gety(self: V) -> Number {
    return self.y
}
fn V.setx(self: V, k: Number) -> Number {
    self.x = k
    return self.x
}
fn V.add(self: V, dx: Number, dy: Number) -> Number {
    self.x = self.x + dx
    self.y = self.y + dy
    return self.x + self.y
}
fn V.sign(self: V) -> Number {
    if (self.x < 0) {
        return 0 - 1
    }
    return 1
}
fn V.tag(self: V, s: String) -> String {
    let t = self.name + s
    self.name = t
    return t
}
fn V.flip(self: V) -> Bool {
    self.on = !self.on
    return self.on
}
fn V.dot(self: V, o: V) -> Number {
    return self.x * o.x + self.y * o.y
}
fn V.safe(self: V) -> Number {
    return self.x / self.y
}
struct W {
    x: Number
}
fn W.getx(self: W) -> Number {
    return self.x * 100
}
fn make(a: Number) -> V {
    return V(a, a * 2, "m", false)
}
fn useHas(h: HasX) -> Number {
    return h.getx()
}
fn risky(v: V) -> Number {
    return v.add(1, 1)
}
fn main() -> Number {
    let a = V(1, 2, "a", false)
    let b = V(10, 20, "b", true)
    let w = W(3)
    let i = 0
    let acc = 0
    while (i < 200) {
        acc = acc + a.getx() + b.gety()
        a.setx(i)
        acc = acc + a.add(b.getx(), 2) + a.sign()
        b.flip()
        if (b.on) { acc = acc + 1 }
        acc = acc + make(i).getx() + a.dot(b)
        acc = acc + w.getx()
        i = i + 1
    }
    println(acc, a.x, a.y, b.on, a.tag("!"), a.tag("?"))
    println(useHas(a), useHas(w))
    let xs = map([a, b], fn(v) => v.getx())
    println(xs)
    println(risky(a), a.sign(), b.safe())
    while (a.getx() > 190) { a.setx(a.getx() - 1) }
    println(a.getx(), a.getx() + a.gety())
    return 0
}
"####;
    let o = out("inlining", src);
    assert!(o.contains("1199392 209 402 true a! a!?"), "{}", o);
    assert!(o.contains("209 300"), "{}", o);
    assert!(o.contains("[209, 10]"), "{}", o);
    assert!(o.contains("613 1 0.5"), "{}", o);
    assert!(o.contains("190 593"), "{}", o);
}

#[test]
fn inlined_math_methods_match_every_mode() {
    let src = r####"struct P {
    x: Number,
    y: Number
}
fn P.len(self: P) -> Number {
    return sqrt(self.x * self.x + self.y * self.y)
}
fn P.half(self: P) -> Number {
    return self.x / 2 + self.y % 3
}
fn P.clampx(self: P, lo: Number, hi: Number) -> Number {
    self.x = max(lo, min(hi, self.x))
    return abs(self.x)
}
fn P.scale(self: P, k: Number) -> Number {
    self.x = self.x * k
    self.y = self.y * k
    return floor(self.x + self.y)
}
fn main() -> Number {
    let p = P(3, 4)
    let q = P(0 - 7, 1)
    let i = 0
    let acc = 0
    while (i < 2000) {
        acc = acc + p.len() + p.half() + q.clampx(0 - 5, 5)
        i = i + 1
    }
    p.scale(2)
    println(acc, p.x, p.y, q.x, p.len())
    return 0
}
"####;
    let o = out("inlinemath", src);
    assert!(o.contains("25000 6 8 -5 10"), "{}", o);
}

#[test]
fn cached_builtin_dispatch_matches_every_mode() {
    let src = r####"fn mk(n: Number) -> List<Number> {
    let r: List<Number> = []
    let i = 0
    while (i < n) {
        append(r, i * i)
        i = i + 1
    }
    return r
}
fn tryApp(x: List<Number>) -> Number {
    let r = append(x, 1)
    return len(r)
}
fn main() -> Number {
    let a = mk(50)
    let b = a
    append(b, 7)
    println(len(a), a[49], a[50])
    let k = 10
    let ys = map(a, fn(v) => v + k)
    let zs = filter(ys, fn(v) => v % 2 == 0)
    println(len(ys), len(zs), reduce(zs, fn(s, v) => s + 1, 0))
    println(slice(a, 3, 6), indexOf(a, 16), strRepeat("ab", 3), sum([1, 2, 3]))
    let t = 0
    let i = 0
    while (i < 100) {
        t = t + tryApp([i])
        i = i + 1
    }
    println(t)
    return 0
}"####;
    let o = out("builtin_dispatch", src);
    assert!(o.contains("51 2401 7"), "{}", o);
    assert!(o.contains("51 25 25"), "{}", o);
    assert!(o.contains("[9, 16, 25] 4 ababab 6"), "{}", o);
    assert!(o.contains("\n200\n"), "{}", o);
}

#[test]
fn builtin_error_message_is_stable_after_caching() {
    let src = r####"fn main() -> Number {
    let i = 0
    while (i < 100) { i = i + 1 }
    let r = append(5, 1)
    return 0
}"####;
    let (code, text) = run("run", "builtin_err", src, false);
    assert_ne!(code, 0);
    assert!(text.contains("append: аргумент 0 має бути List, отримано 5"), "{}", text);
    let (_, text2) = run("run", "builtin_err", src, true);
    assert!(text2.contains("append: аргумент 0 має бути List, отримано 5"), "{}", text2);
}

/// Страж від катастрофічних регресій продуктивності (не мікро-вимірювання): межі з багатократним запасом
/// відносно виміряного (≈25/170 мс), тож шумний CI не ламає тест, а квадратична поведінка — ламає.
#[test]
fn collection_workloads_stay_in_a_sane_time_budget() {
    let src = r####"fn main() -> Number {
    let xs: List<Number> = []
    let i = 0
    while (i < 300000) {
        append(xs, i * 2)
        i = i + 1
    }
    let ys = map(xs, fn(v) => v + 1)
    let zs = filter(ys, fn(v) => v % 3 == 0)
    println(len(xs), len(zs))
    return 0
}
"####;
    let t = std::time::Instant::now();
    let o = out("perf_guard", src);
    let ms = t.elapsed().as_millis();
    assert!(o.contains("300000 100000"), "{}", o);
    // два прогони (звичайний + eager) — тому межа щедра
    assert!(ms < 8000, "колекційний сценарій занадто повільний: {} мс", ms);
}

#[test]
fn callbacks_run_natively_without_changing_results() {
    let src = r####"struct P {
    x: Number
}
fn P.dbl(self: P) -> Number {
    return self.x * 2
}
fn fact(n: Number) -> Number {
    if (n <= 1) { return 1 }
    return n * fact(n - 1)
}
fn half(x: Number) -> Result<Number, String> {
    if (x % 2 != 0) { return Err("odd ${x}") }
    return Ok(x / 2)
}
fn quarter(x: Number) -> Result<Number, String> {
    let h = half(x)?
    let q = half(h)?
    return Ok(q)
}
fn main() -> Number {
    let base = 5
    let xs = [1, 2, 3, 4, 5, 6, 7, 8]
    println(map(xs, fn(v) => v * base))
    println(map(xs, fn(v) => fact(v)))
    println(map(xs, fn(v) => map([v, v + 1], fn(w) => w * w)))
    println(map(map(xs, fn(v) => P(v)), fn(p) => p.dbl()))
    println(filter(xs, fn(v) => v % 2 == 0))
    println(reduce(xs, fn(a, v) => a + v, 0))
    println(map(xs, fn(v) => quarter(v * 2)))
    println(map(xs, fn(v) => "s${v}"))
    println(any(xs, fn(v) => v > 7), all(xs, fn(v) => v > 0), find(xs, fn(v) => v > 3))
    println(sortBy(xs, fn(v) => 0 - v))
    let big = map(range(0, 20), fn(v) => fact(v % 10))
    println(len(big), big[19])
    return 0
}"####;
    let o = out("callbacks_native", src);
    assert!(o.contains("[1, 2, 6, 24, 120, 720, 5040, 40320]"), "{}", o);
    assert!(o.contains("[Err(\"odd 1\"), Ok(1), Err(\"odd 3\"), Ok(2)"), "{}", o);
    assert!(o.contains("20 362880"), "{}", o);
    let (_, nojit) = { let mut c = std::process::Command::new(BIN); let d = std::env::temp_dir().join(format!("oberih_cbn_{}", std::process::id())); std::fs::create_dir_all(&d).unwrap(); let p = d.join("p.obh"); std::fs::write(&p, src).unwrap(); c.arg("run").arg(&p).env("OBERIH_NOJIT", "1").current_dir(&d); let r = c.output().unwrap(); (0, format!("{}{}", String::from_utf8_lossy(&r.stdout), String::from_utf8_lossy(&r.stderr))) };
    assert_eq!(o, nojit, "колбеки: JIT і інтерпретатор розійшлися");
}

#[test]
fn callbacks_that_suspend_or_recurse_still_work() {
    let src = r####"fn work(n: Number) -> Number {
    sleep(1)
    return n * 3
}
fn sumTo(n: Number) -> Number {
    if (n == 0) { return 0 }
    return n + sumTo(n - 1)
}
fn main() -> Number {
    let xs = [1, 2, 3]
    println(map(xs, fn(v) => work(v)))
    println(map([10, 100, 1000], fn(v) => sumTo(v)))
    let h = spawn work(7)
    let hv = h.join()
    println(map(xs, fn(v) => v + 1), hv)
    return 0
}"####;
    let o = out("callbacks_suspend", src);
    assert!(o.contains("[3, 6, 9]"), "{}", o);
    assert!(o.contains("[55, 5050, 500500]"), "{}", o);
    assert!(o.contains("[2, 3, 4] 21"), "{}", o);
}

#[test]
fn callback_error_keeps_message_and_stack() {
    let src = "fn main() -> Number {\n    let r = map([1, 0], fn(v) => 10 / v)\n    return 0\n}\n";
    let (code, text) = run("run", "cb_err", src, false);
    assert_ne!(code, 0);
    assert!(text.contains("Ділення на нуль") && text.contains("Стек викликів"), "{}", text);
}

#[test]
fn resilience_metrics_are_exported_automatically() {
    let src = r####"fn backup(x: Number) -> Result<Number, String> {
    return Ok(-1)
}

resilient fn flaky(x: Number) -> Result<Number, String>
    deadline(2s)
    retries(2)
    fallback(backup(x))
{
    if (x > 5) { return Err("boom") }
    return Ok(x * 2)
}

resilient fn slow(x: Number) -> Result<Number, String>
    deadline(30ms)
{
    sleep(200)
    return Ok(x)
}

fn main() -> Number {
    println(flaky(1))
    println(flaky(2))
    println(flaky(9))
    println(slow(1))
    let ls = filter(strSplit(metrics(), "\n"), fn(l) => strStartsWith(l, "oberih_fn_") && !strContains(l, "_sum") && !strContains(l, "_bucket"))
    println(strJoin(ls, "\n"))
    return 0
}"####;
    let o = out("resil_metrics", src);
    for want in [
        "oberih_fn_calls_total{fn=\"flaky\",outcome=\"ok\"} 3",
        "oberih_fn_calls_total{fn=\"slow\",outcome=\"error\"} 1",
        "oberih_fn_retries_total{fn=\"flaky\"} 2",
        "oberih_fn_fallbacks_total{fn=\"flaky\"} 1",
        "oberih_fn_timeouts_total{fn=\"slow\"} 1",
        "oberih_fn_duration_seconds_count{fn=\"flaky\"} 3",
    ] {
        assert!(o.contains(want), "немає рядка {:?} у:\n{}", want, o);
    }
}
