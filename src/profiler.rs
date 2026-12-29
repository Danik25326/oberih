//! Профайлер: `oberih profile файл.obh`.
//!
//! Семплінг: інтерпретатор при кожному вході в кадр записує індекс поточної функції в
//! `CURRENT` (одна relaxed-атомарна операція, лише коли профайлер увімкнено), а окремий потік
//! кожні ~200 мкс читає його й рахує «власний» час функцій (разом із вбудованими викликами,
//! які вона робить). Лічильник викликів збільшується при першому вході в кадр.
//! JIT на час профілювання вимикається (`OBERIH_NOJIT`), інакше нативний код не проходить
//! через цю точку. Для `spawnParallel` показники приблизні (змінна спільна для потоків).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

pub static ENABLED: AtomicBool = AtomicBool::new(false);
static CURRENT: AtomicUsize = AtomicUsize::new(usize::MAX);
static CALLS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static STOP: AtomicBool = AtomicBool::new(false);
static SAMPLES: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static TOTAL: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
pub fn enter(fn_index: usize, first_entry: bool) {
    if !ENABLED.load(Ordering::Relaxed) { return; }
    CURRENT.store(fn_index, Ordering::Relaxed);
    if first_entry {
        if let Ok(mut c) = CALLS.lock() {
            if c.len() <= fn_index { c.resize(fn_index + 1, 0); }
            c[fn_index] += 1;
        }
    }
}

pub fn start() -> std::thread::JoinHandle<()> {
    ENABLED.store(true, Ordering::Relaxed);
    STOP.store(false, Ordering::Relaxed);
    std::thread::spawn(|| {
        while !STOP.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_micros(200));
            let cur = CURRENT.load(Ordering::Relaxed);
            if cur == usize::MAX { continue; }
            if let Ok(mut s) = SAMPLES.lock() {
                if s.len() <= cur { s.resize(cur + 1, 0); }
                s[cur] += 1;
            }
            TOTAL.fetch_add(1, Ordering::Relaxed);
        }
    })
}

/// Зупиняє семплер і повертає звіт (таблицю).
pub fn report(handle: std::thread::JoinHandle<()>, names: &[String], wall: std::time::Duration) -> String {
    STOP.store(true, Ordering::Relaxed);
    let _ = handle.join();
    ENABLED.store(false, Ordering::Relaxed);
    let samples = SAMPLES.lock().map(|s| s.clone()).unwrap_or_default();
    let calls = CALLS.lock().map(|c| c.clone()).unwrap_or_default();
    let total = TOTAL.load(Ordering::Relaxed).max(1);
    let mut rows: Vec<(usize, u64, u64)> = (0..names.len())
        .map(|i| (i, samples.get(i).copied().unwrap_or(0), calls.get(i).copied().unwrap_or(0)))
        .filter(|(_, s, c)| *s > 0 || *c > 0)
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.cmp(&a.2)));
    let mut out = String::new();
    out.push_str(&format!("\nПрофіль (інтерпретатор, JIT вимкнено), загальний час {:.1} мс, семплів: {}\n", wall.as_secs_f64() * 1000.0, total));
    out.push_str(&format!("{:>7}  {:>9}  {:>10}  {}\n", "власний", "мс (≈)", "викликів", "функція"));
    for (i, s, c) in rows.iter().take(25) {
        let pct = *s as f64 * 100.0 / total as f64;
        let ms = *s as f64 / total as f64 * wall.as_secs_f64() * 1000.0;
        out.push_str(&format!("{:>6.1}%  {:>9.1}  {:>10}  {}\n", pct, ms, c, names[*i]));
    }
    out
}
