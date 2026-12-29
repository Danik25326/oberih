//! Диференційний фазинг виконання: випадково згенеровані ВАЛІДНІ програми (числа, struct і методи,
//! цикли, списки, замикання, рядки) запускаються в чотирьох режимах і мають давати ту саму поведінку:
//!   еталон  — `OBERIH_NOJIT=1 OBERIH_NOINLINE=1` (чистий інтерпретатор);
//!   звичайний — JIT за замовчуванням (регіональний JIT гарячих циклів, лінивий JIT функцій);
//!   eager   — `OBERIH_JIT_EAGER=1` (усе компілюється одразу);
//!   no-inline — JIT без вбудовування малих методів.
//! Порівнюються stdout, stderr і код виходу. Розбіжність мінімізується (видаленням рядків) і друкується
//! разом із зерном. Керування: `OBERIH_DIFF_ITERS` (типово 40), `OBERIH_DIFF_SEED`.
//! Це не заміна coverage-guided фазингу, але ловить саме той клас помилок, який найпідступніший для
//! `unsafe`-коду JIT: тиху розбіжність результату.

use std::path::PathBuf;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_oberih");

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn below(&mut self, n: usize) -> usize { if n == 0 { 0 } else { (self.next() % n as u64) as usize } }
    fn chance(&mut self, pct: usize) -> bool { self.below(100) < pct }
    fn pick<'a>(&mut self, v: &'a [&'a str]) -> &'a str { v[self.below(v.len())] }
}

struct Gen<'a> {
    r: &'a mut Rng,
    /// кількість згенерованих вільних функцій (f0..fN-1; fK може викликати лише fJ, J<K)
    nfns: usize,
}

impl<'a> Gen<'a> {
    fn lit(&mut self) -> String {
        match self.r.below(6) {
            0 => format!("{}", self.r.below(10)),
            1 => format!("{}", self.r.below(1000)),
            2 => format!("{}.5", self.r.below(20)),
            3 => format!("{}.25", self.r.below(50)),
            4 => format!("{}", 1_000_000 + self.r.below(9_000_000)),
            _ => format!("{}", self.r.below(5) + 1),
        }
    }

    /// Числовий вираз. `vars` — доступні числові змінні; `callable` — скільки вільних функцій можна викликати.
    fn num(&mut self, depth: usize, vars: &[String], callable: usize, has_s: bool) -> String {
        if depth == 0 || self.r.chance(25) {
            return match self.r.below(if has_s { 5 } else { 3 }) {
                0 | 1 if !vars.is_empty() => vars[self.r.below(vars.len())].clone(),
                3 => "s.a".into(),
                4 => "s.b".into(),
                _ => self.lit(),
            };
        }
        let d = depth - 1;
        match self.r.below(14) {
            0 | 1 => format!("({} + {})", self.num(d, vars, callable, has_s), self.num(d, vars, callable, has_s)),
            2 => format!("({} - {})", self.num(d, vars, callable, has_s), self.num(d, vars, callable, has_s)),
            3 => format!("({} * {})", self.num(d, vars, callable, has_s), self.num(d, vars, callable, has_s)),
            4 => format!("({} / {})", self.num(d, vars, callable, has_s), self.r.pick(&["2", "4", "8", "3", "7", "0.5", "10"])),
            5 => format!("({} % {})", self.num(d, vars, callable, has_s), self.r.pick(&["2", "3", "7", "10", "16", "1000", "0.5", "2.5"])),
            6 => format!("abs({})", self.num(d, vars, callable, has_s)),
            7 => format!("floor({})", self.num(d, vars, callable, has_s)),
            8 => format!("min({}, {})", self.num(d, vars, callable, has_s), self.num(d, vars, callable, has_s)),
            9 => format!("max({}, {})", self.num(d, vars, callable, has_s), self.num(d, vars, callable, has_s)),
            10 => format!("sqrt(abs({}))", self.num(d, vars, callable, has_s)),
            11 if callable > 0 => format!("f{}({}, {})", self.r.below(callable), self.num(d, vars, callable, has_s), self.num(d, vars, callable, has_s)),
            12 if has_s => format!("s.{}({})", self.r.pick(&["inc", "mix", "get", "scaled"]), self.num(d, vars, callable, has_s)),
            13 => format!("-{}", self.num(d, vars, callable, has_s)),
            _ => format!("ceil({})", self.num(d, vars, callable, has_s)),
        }
    }

    fn cond(&mut self, vars: &[String], callable: usize, has_s: bool) -> String {
        let op = self.r.pick(&["<", ">", "<=", ">=", "==", "!="]);
        let c = format!("{} {} {}", self.num(2, vars, callable, has_s), op, self.num(2, vars, callable, has_s));
        match self.r.below(5) {
            0 => format!("{} && {} {} {}", c, self.num(1, vars, callable, has_s), self.r.pick(&["<", ">"]), self.num(1, vars, callable, has_s)),
            1 => format!("{} || {} {} {}", c, self.num(1, vars, callable, has_s), self.r.pick(&["<", ">"]), self.num(1, vars, callable, has_s)),
            _ => c,
        }
    }

    fn block(&mut self, out: &mut String, ind: usize, vars: &mut Vec<String>, callable: usize, has_s: bool, depth: usize, loops: bool) {
        let pad = " ".repeat(ind);
        let n = 1 + self.r.below(4);
        for _ in 0..n {
            match self.r.below(9) {
                0 | 1 => {
                    let name = format!("v{}", vars.len());
                    out.push_str(&format!("{}let {} = {}\n", pad, name, self.num(3, vars, callable, has_s)));
                    vars.push(name);
                }
                2 | 3 if !vars.is_empty() => {
                    let v = vars[self.r.below(vars.len())].clone();
                    if v.starts_with('p') || v == "i" { continue; }
                    out.push_str(&format!("{}{} = {}\n", pad, v, self.num(3, vars, callable, has_s)));
                }
                4 if depth > 0 => {
                    out.push_str(&format!("{}if ({}) {{\n", pad, self.cond(vars, callable, has_s)));
                    let mut inner = vars.clone();
                    self.block(out, ind + 4, &mut inner, callable, has_s, depth - 1, loops);
                    if self.r.chance(50) {
                        out.push_str(&format!("{}}} else {{\n", pad));
                        let mut inner = vars.clone();
                        self.block(out, ind + 4, &mut inner, callable, has_s, depth - 1, loops);
                    }
                    out.push_str(&format!("{}}}\n", pad));
                }
                5 if depth > 0 && loops => {
                    let k = format!("k{}", ind);
                    out.push_str(&format!("{}let {} = 0\n{}while ({} < {}) {{\n", pad, k, pad, k, 3 + self.r.below(60)));
                    let mut inner = vars.clone();
                    self.block(out, ind + 4, &mut inner, callable, has_s, depth - 1, false);
                    out.push_str(&format!("{}    {} = {} + 1\n{}}}\n", pad, k, k, pad));
                }
                6 if has_s => out.push_str(&format!("{}s.{} = {}\n", pad, self.r.pick(&["a", "b"]), self.num(3, vars, callable, has_s))),
                7 if has_s => out.push_str(&format!("{}s.{}({})\n", pad, self.r.pick(&["inc", "mix"]), self.num(2, vars, callable, has_s))),
                _ => {}
            }
        }
    }
}

fn gen_program(seed: u64) -> String {
    let mut rng = Rng(seed | 1);
    for _ in 0..4 { rng.next(); }
    let mut g = Gen { r: &mut rng, nfns: 0 };
    let mut src = String::new();
    src.push_str("struct S {\n    a: Number\n    b: Number\n}\n");
    // Методи: частина вбудовуваних (малих, прості тіла), частина — ні.
    src.push_str(&format!("fn S.get(self: S) -> Number {{\n    return {}\n}}\n", g.r.pick(&["self.a", "self.b", "self.a + self.b", "self.a - self.b"])));
    src.push_str(&format!("fn S.inc(self: S, d: Number) -> Number {{\n    self.a = self.a + {}\n    return self.a\n}}\n", g.r.pick(&["d", "1", "d * 2", "abs(d)"])));
    src.push_str(&format!("fn S.scaled(self: S, k: Number) -> Number {{\n    return {}\n}}\n", g.r.pick(&["self.a * k", "floor(self.b / 2) + k", "min(self.a, k)", "max(self.b, k) - self.a"])));
    // Невбудовуваний метод: цикл усередині.
    src.push_str("fn S.mix(self: S, d: Number) -> Number {\n    let t = 0\n    let j = 0\n    while (j < 3) {\n        t = t + self.a * 0.5 + d\n        j = j + 1\n    }\n    self.b = self.b + t % 97\n    return t\n}\n");
    // Вільні функції f0..fk.
    let nfns = 2 + g.r.below(3);
    for k in 0..nfns {
        g.nfns = k;
        let mut vars: Vec<String> = vec!["p0".into(), "p1".into()];
        let mut body = String::new();
        g.block(&mut body, 4, &mut vars, k, false, 2, k == 0);
        let ret = g.num(3, &vars, k, false);
        src.push_str(&format!("fn f{}(p0: Number, p1: Number) -> Number {{\n{}    return {}\n}}\n", k, body, ret));
    }
    // main: гарячий цикл (щоб спрацював регіональний JIT), накопичувач, список, замикання, рядки.
    let iters = 60 + g.r.below(140);
    src.push_str("fn main() -> Number {\n    let s = S(1, 2)\n    let acc = 0\n    let i = 0\n    let xs: List<Number> = []\n    let text = \"\"\n");
    src.push_str(&format!("    while (i < {}) {{\n", iters));
    let mut vars: Vec<String> = vec!["acc".into(), "i".into()];
    let mut body = String::new();
    g.block(&mut body, 8, &mut vars, nfns, true, 2, true);
    src.push_str(&body);
    let upd = g.num(3, &vars, nfns, true);
    src.push_str(&format!("        acc = (acc + {}) % 1000003\n", upd));
    if g.r.chance(60) { src.push_str("        append(xs, floor(acc) % 1000)\n"); }
    if g.r.chance(40) { src.push_str("        if (i % 50 == 0) {\n            text = text + \"x\"\n        }\n"); }
    src.push_str("        i = i + 1\n    }\n");
    src.push_str("    println(acc, s.a, s.b, len(xs), len(text))\n");
    src.push_str("    let k = 3\n    println(sum(map(xs, fn(v) => v * k + 1)), len(filter(xs, fn(v) => v % 2 == 0)))\n");
    src.push_str(&format!("    println(f{}(7, 3.5), s.get(), s.scaled(2))\n    return 0\n}}\n", nfns - 1));
    src
}

#[derive(PartialEq, Debug)]
struct Outcome { code: Option<i32>, out: String, err: String }

fn run_mode(path: &PathBuf, envs: &[(&str, &str)]) -> Outcome {
    use std::io::Read;
    use std::process::Stdio;
    let mut c = Command::new(BIN);
    c.arg("run").arg(path).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in envs { c.env(k, v); }
    let mut child = c.spawn().expect("запуск oberih");
    // Читаємо виводи в окремих потоках (щоб не заблокуватись на повному pipe), чекаємо з обмеженням часу.
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let t1 = std::thread::spawn(move || { let mut b = Vec::new(); let _ = so.read_to_end(&mut b); b });
    let t2 = std::thread::spawn(move || { let mut b = Vec::new(); let _ = se.read_to_end(&mut b); b });
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait().expect("try_wait") {
            Some(st) => break Some(st),
            None if start.elapsed() > std::time::Duration::from_secs(30) => { let _ = child.kill(); let _ = child.wait(); break None; }
            None => std::thread::sleep(std::time::Duration::from_millis(2)),
        }
    };
    let out = t1.join().unwrap();
    let err = t2.join().unwrap();
    Outcome {
        code: status.map(|s| s.code().unwrap_or(-1)).or(Some(-999)),
        out: String::from_utf8_lossy(&out).into_owned(),
        err: String::from_utf8_lossy(&err).into_owned(),
    }
}

const MODES: &[(&str, &[(&str, &str)])] = &[
    ("jit", &[]),
    ("eager", &[("OBERIH_JIT_EAGER", "1")]),
    ("no-inline", &[("OBERIH_NOINLINE", "1")]),
];

/// `None` — усі режими збіглися з еталоном; `Some(опис)` — розбіжність.
fn check(path: &PathBuf, src: &str) -> Option<String> {
    std::fs::write(path, src).unwrap();
    let reference = run_mode(path, &[("OBERIH_NOJIT", "1"), ("OBERIH_NOINLINE", "1")]);
    for (name, envs) in MODES {
        let got = run_mode(path, envs);
        if got != reference {
            return Some(format!("режим {}:\n  еталон: {:?}\n  отримано: {:?}", name, reference, got));
        }
    }
    None
}

/// Мінімізація видаленням рядків тіла (не чіпає каркас): лишає розбіжність, що відтворюється.
fn shrink(path: &PathBuf, src: &str) -> String {
    let mut lines: Vec<String> = src.lines().map(|s| s.to_string()).collect();
    let mut changed = true;
    while changed {
        changed = false;
        let mut i = 0;
        while i < lines.len() {
            let mut cand = lines.clone();
            cand.remove(i);
            let text = cand.join("\n") + "\n";
            std::fs::write(path, &text).unwrap();
            let r = run_mode(path, &[("OBERIH_NOJIT", "1"), ("OBERIH_NOINLINE", "1")]);
            // Кандидат має бути валідною програмою (еталон завершується нормально) і досі розходитись.
            if r.code == Some(0) && check(path, &text).is_some() {
                lines = cand;
                changed = true;
            } else {
                i += 1;
            }
        }
    }
    lines.join("\n") + "\n"
}

#[test]
fn random_programs_behave_identically_in_every_execution_mode() {
    let iters: usize = std::env::var("OBERIH_DIFF_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
    let seed0: u64 = std::env::var("OBERIH_DIFF_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(0xD1FF_F022);
    let dir = std::env::temp_dir().join(format!("oberih_diff_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("p.obh");
    let mut invalid = 0usize;
    for n in 0..iters {
        let seed = seed0.wrapping_add((n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let src = gen_program(seed);
        std::fs::write(&path, &src).unwrap();
        let reference = run_mode(&path, &[("OBERIH_NOJIT", "1"), ("OBERIH_NOINLINE", "1")]);
        if reference.code != Some(0) { invalid += 1; }
        if let Some(why) = check(&path, &src) {
            let small = shrink(&path, &src);
            let keep = std::env::var("OBERIH_DIFF_KEEP").ok();
            if let Some(k) = keep { let _ = std::fs::write(PathBuf::from(k).join(format!("diff_{}.obh", seed)), &small); }
            panic!("розбіжність (зерно {} / ітерація {}): {}\n--- мінімізована програма ---\n{}", seed, n, why, small);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    // Генератор має давати переважно валідні програми — інакше тест нічого не перевіряє.
    assert!(invalid * 4 <= iters, "забагато невалідних згенерованих програм: {} з {}", invalid, iters);
}

#[test]
#[ignore]
fn dump_generated_programs() {
    let dir = std::env::var("OBERIH_DIFF_DUMP").unwrap();
    for n in 0..6u64 {
        std::fs::write(format!("{}/g{}.obh", dir, n), gen_program(0xD1FF_F022u64.wrapping_add(n.wrapping_mul(0x9E37_79B9_7F4A_7C15)))).unwrap();
    }
}
