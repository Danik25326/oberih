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
