//! Інтерактивний дебагер: `oberih debug файл.obh`.
//!
//! Працює в інтерпретаторі (JIT і суперінструкції вимкнено): перед кожною інструкцією VM
//! викликає `on_instr`, який перевіряє, чи почався новий рядок, і за потреби зупиняється
//! та читає команди зі stdin. Команди:
//!   b N | break N    — точка зупинки на рядку N       d N | delete N — прибрати
//!   c  | continue    — виконувати до наступної точки   s  | step — крок з заходом у виклики
//!   n  | next        — крок через виклики              fin | finish — вийти з поточної функції
//!   p ім'я           — значення локальної змінної      locals — усі локальні змінні
//!   stack            — стек обчислень                  bt — стек викликів
//!   l | list         — вихідний код навколо рядка      bps — список точок зупинки
//!   q | quit         — завершити програму
//! Номери рядків і `list` стосуються файлу, що запущено (для імпортованих модулів
//! зупинка працює, але вихідний текст не показується).

use crate::compiler::bytecode::CompiledFn;
use crate::vm::Value;
use std::collections::BTreeSet;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub static ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, PartialEq)]
enum Mode { EnterMain, Run, Step, Next(usize), Finish(usize) }

struct State {
    mode:   Mode,
    bps:    BTreeSet<u32>,
    last:   (usize, String, u32), // (глибина, функція, рядок)
    last_ip: usize,
    source: Vec<String>,
    stdin_eof: bool,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

pub fn active() -> bool { ACTIVE.load(Ordering::Relaxed) }

pub fn enable(source: &str) {
    *STATE.lock().unwrap() = Some(State {
        mode: Mode::EnterMain,
        bps: BTreeSet::new(),
        last: (usize::MAX, String::new(), 0),
        last_ip: 0,
        source: source.lines().map(|s| s.to_string()).collect(),
        stdin_eof: false,
    });
    ACTIVE.store(true, Ordering::Relaxed);
}

pub fn on_instr(f: &CompiledFn, ip: usize, depth: usize, locals: &[Value], stack: &[Value], bt: &dyn Fn() -> Vec<String>) {
    let line = f.lines.get(ip).copied().unwrap_or(0);
    if line == 0 { return; }
    let mut guard = match STATE.lock() { Ok(g) => g, Err(_) => return };
    let Some(st) = guard.as_mut() else { return };
    if st.stdin_eof { return; }
    let key = (depth, f.name.clone(), line);
    let new_line = key != st.last || ip <= st.last_ip;
    st.last_ip = ip;
    if !new_line { return; }
    st.last = key;
    let hit_bp = st.bps.contains(&line);
    let stop = match st.mode {
        Mode::EnterMain => f.name == "main",
        Mode::Run => hit_bp,
        Mode::Step => true,
        Mode::Next(d) => hit_bp || depth <= d,
        Mode::Finish(d) => hit_bp || depth < d,
    };
    if !stop { return; }
    if hit_bp { eprintln!("— точка зупинки на рядку {}", line); }
    show_line(st, f, line);
    loop {
        eprint!("(obh-debug) ");
        let _ = std::io::stderr().flush();
        let mut buf = String::new();
        match std::io::stdin().lock().read_line(&mut buf) {
            Ok(0) | Err(_) => { eprintln!("\n[stdin закрито — продовжую без зупинок]"); st.stdin_eof = true; return; }
            Ok(_) => {}
        }
        let mut parts = buf.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let arg = parts.next();
        match cmd {
            "c" | "continue" => { st.mode = Mode::Run; return; }
            "s" | "step" | "" => { st.mode = Mode::Step; return; }
            "n" | "next" => { st.mode = Mode::Next(depth); return; }
            "fin" | "finish" => { st.mode = Mode::Finish(depth); return; }
            "q" | "quit" => { eprintln!("Вихід з дебагера."); std::process::exit(0); }
            "b" | "break" => match arg.and_then(|a| a.parse::<u32>().ok()) {
                Some(n) => { st.bps.insert(n); eprintln!("точка зупинки: рядок {}", n); }
                None => eprintln!("використання: b <рядок>"),
            },
            "d" | "delete" => match arg.and_then(|a| a.parse::<u32>().ok()) {
                Some(n) => { if st.bps.remove(&n) { eprintln!("прибрано: рядок {}", n); } else { eprintln!("там немає точки зупинки"); } }
                None => eprintln!("використання: d <рядок>"),
            },
            "bps" => eprintln!("точки зупинки: {:?}", st.bps),
            "p" | "print" => match arg {
                Some(name) => match f.local_names.iter().rposition(|n| n == name) {
                    Some(slot) if slot < locals.len() => eprintln!("{} = {}", name, locals[slot]),
                    _ => eprintln!("немає локальної змінної '{}'", name),
                },
                None => eprintln!("використання: p <ім'я>"),
            },
            "locals" => {
                for (i, v) in locals.iter().enumerate() {
                    let name = f.local_names.get(i).map(|s| s.as_str()).unwrap_or("?");
                    eprintln!("  {} = {}", name, v);
                }
            }
            "stack" => { for (i, v) in stack.iter().enumerate().rev() { eprintln!("  [{}] {}", i, v); } }
            "bt" | "backtrace" => { let mut all = vec![format!("{} (рядок {})", f.name, line)]; all.extend(bt()); for (i, l) in all.iter().enumerate() { eprintln!("  #{} {}", i, l); } }
            "l" | "list" => {
                let from = line.saturating_sub(5).max(1) as usize;
                for n in from..=(line as usize + 5).min(st.source.len()) {
                    eprintln!("{} {:>4} │ {}", if n as u32 == line { "→" } else { " " }, n, st.source[n - 1]);
                }
            }
            "h" | "help" | "?" => eprintln!("b N, d N, bps, c, s, n, fin, p ім'я, locals, stack, bt, l, q  (Enter = step)"),
            other => eprintln!("невідома команда '{}' (h — довідка)", other),
        }
    }
}

fn show_line(st: &State, f: &CompiledFn, line: u32) {
    let text = st.source.get(line as usize - 1).map(|s| s.trim_end()).unwrap_or("");
    eprintln!("{}:{}  {}", f.name, line, text);
}
