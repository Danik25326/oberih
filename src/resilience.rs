//! Рантайм-підтримка модифікаторів `cache`, `idempotent`, `durable`, `budget` (стан і кодеки).
//!
//! Усе, що зберігається між викликами, лежить у глибокій копії (`Transfer`), а не в живих
//! `Arc<Mutex>` значеннях мови: повернений зі сховища список чи struct — НОВИЙ об'єкт, тож зміна
//! його викликачем не псує збережене.
//!
//! Чесні межі:
//!  * `cache` і `idempotent` живуть у пам'яті ОДНОГО процесу (і одного VM: `parallelMap`-потоки
//!    мають власні); кількість записів обмежена, найстаріші витісняються.
//!  * `durable` пише на диск (`OBERIH_DURABLE_DIR`, за замовчуванням `.oberih/durable`); зберегти
//!    можна лише дані (числа, рядки, bool, nil, Ok/Err, списки, Map, struct, enum) — не функції.
//!  * ключем служить значення АРГУМЕНТІВ (чи вираз `idempotent(key: …)`); функція має бути
//!    детермінованою щодо цих аргументів, інакше кеш віддасть застарілий результат.

use crate::gc::MapKey;
use crate::parallel::{from_transfer, to_transfer, Transfer};
use crate::vm::Value;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub const MAX_MEMO_ENTRIES: usize = 10_000;

// ---------------------------------------------------------------- пам'ять (cache / idempotent)

#[derive(Default)]
pub struct Memo {
    map: HashMap<String, (Option<Instant>, Transfer)>,
    order: VecDeque<String>,
}

impl Memo {
    pub fn get(&mut self, key: &str) -> Option<Value> {
        let expired = match self.map.get(key) {
            Some((Some(exp), _)) => Instant::now() >= *exp,
            Some((None, _)) => false,
            None => return None,
        };
        if expired { self.map.remove(key); return None; }
        self.map.get(key).map(|(_, t)| from_transfer(t))
    }

    pub fn put(&mut self, key: String, ttl: Option<Duration>, v: &Value) -> bool {
        let Ok(t) = to_transfer(v) else { return false };
        if self.map.len() >= MAX_MEMO_ENTRIES && !self.map.contains_key(&key) {
            let now = Instant::now();
            self.map.retain(|_, (exp, _)| exp.map_or(true, |e| now < e));
            self.order.retain(|k| self.map.contains_key(k));
            while self.map.len() >= MAX_MEMO_ENTRIES {
                match self.order.pop_front() { Some(old) => { self.map.remove(&old); } None => break }
            }
        }
        if self.map.insert(key.clone(), (ttl.map(|d| Instant::now() + d), t)).is_none() {
            self.order.push_back(key);
        }
        true
    }

    #[cfg(test)]
    pub fn len(&self) -> usize { self.map.len() }
}

// ---------------------------------------------------------------- ключі

/// Канонічний ключ списку значень; `None`, якщо значення не можна дзеркально скопіювати.
pub fn key_of(vals: &[Value]) -> Option<String> {
    let mut out = String::new();
    for v in vals {
        let t = to_transfer(v).ok()?;
        write_key(&t, &mut out);
        out.push('\u{1f}');
    }
    Some(out)
}

fn write_key(t: &Transfer, out: &mut String) {
    use std::fmt::Write;
    match t {
        Transfer::Num(n)  => { let n = if *n == 0.0 { 0.0 } else { *n }; let _ = write!(out, "n{:x};", n.to_bits()); }
        Transfer::Str(s)  => { let _ = write!(out, "s{}:{}", s.len(), s); }
        Transfer::Bool(b) => out.push(if *b { 'T' } else { 'F' }),
        Transfer::Nil     => out.push('Z'),
        Transfer::Int(i)  => { let _ = write!(out, "i{};", i); }
        Transfer::Bytes(b) => { let _ = write!(out, "b{}:{}", b.len(), crate::stdlib_crypto::hex_encode(b)); }
        Transfer::Ok(x)   => { out.push('O'); write_key(x, out); }
        Transfer::Err(x)  => { out.push('E'); write_key(x, out); }
        Transfer::List(items) => { let _ = write!(out, "L{};", items.len()); for x in items { write_key(x, out); } }
        Transfer::Map(entries) => {
            let _ = write!(out, "M{};", entries.len());
            let mut es: Vec<(String, &Transfer)> = entries.iter().map(|(k, v)| { let mut s = String::new(); write_mapkey(k, &mut s); (s, v) }).collect();
            es.sort_by(|a, b| a.0.cmp(&b.0));
            for (k, v) in es { out.push_str(&k); write_key(v, out); }
        }
        Transfer::Struct(name, fields) => {
            let _ = write!(out, "R{}:{}{};", name.len(), name, fields.len());
            let mut fs: Vec<&(String, Transfer)> = fields.iter().collect();
            fs.sort_by(|a, b| a.0.cmp(&b.0));
            for (k, v) in fs { let _ = write!(out, "{}:{}", k.len(), k); write_key(v, out); }
        }
        Transfer::EnumVal(e, v) => { let _ = write!(out, "V{}:{}{}:{}", e.len(), e, v.len(), v); }
        Transfer::Fn(n) => { let _ = write!(out, "f{}:{}", n.len(), n); }
        Transfer::Closure(n, c) => { let _ = write!(out, "c{}:{}{};", n.len(), n, c.len()); for x in c { write_key(x, out); } }
        Transfer::Regex(_, src) => { let _ = write!(out, "x{}:{}", src.len(), src); }
    }
}

fn write_mapkey(k: &MapKey, out: &mut String) {
    use std::fmt::Write;
    match k {
        MapKey::Str(s)  => { let _ = write!(out, "s{}:{}", s.len(), s); }
        MapKey::Num(b)  => { let _ = write!(out, "n{:x};", b); }
        MapKey::Bool(b) => out.push(if *b { 'T' } else { 'F' }),
        MapKey::Int(i)  => { let _ = write!(out, "j{};", i); }
    }
}

// ---------------------------------------------------------------- кодек для durable

/// Кодує значення в текст; `None`, якщо там є функція/замикання/регекс (їх на диск не кладемо).
pub fn encode(t: &Transfer) -> Option<String> {
    let mut out = String::new();
    if enc(t, &mut out) { Some(out) } else { None }
}

fn enc(t: &Transfer, out: &mut String) -> bool {
    use std::fmt::Write;
    match t {
        Transfer::Num(n)  => { let _ = write!(out, "N{:x};", n.to_bits()); }
        Transfer::Str(s)  => { let _ = write!(out, "S{}:{}", s.len(), s); }
        Transfer::Bool(b) => out.push(if *b { 'T' } else { 'F' }),
        Transfer::Nil     => out.push('Z'),
        Transfer::Int(i)  => { let _ = write!(out, "I{};", i); }
        Transfer::Bytes(b) => { let _ = write!(out, "B{}:{}", b.len(), crate::stdlib_crypto::hex_encode(b)); }
        Transfer::Ok(x)   => { out.push('O'); if !enc(x, out) { return false; } }
        Transfer::Err(x)  => { out.push('E'); if !enc(x, out) { return false; } }
        Transfer::List(items) => { let _ = write!(out, "L{};", items.len()); for x in items { if !enc(x, out) { return false; } } }
        Transfer::Map(entries) => {
            let _ = write!(out, "M{};", entries.len());
            for (k, v) in entries {
                match k {
                    MapKey::Str(s)  => { let _ = write!(out, "S{}:{}", s.len(), s); }
                    MapKey::Num(b)  => { let _ = write!(out, "N{:x};", b); }
                    MapKey::Bool(b) => out.push(if *b { 'T' } else { 'F' }),
                    MapKey::Int(i)  => { let _ = write!(out, "J{};", i); }
                }
                if !enc(v, out) { return false; }
            }
        }
        Transfer::Struct(name, fields) => {
            let _ = write!(out, "R{}:{}{};", name.len(), name, fields.len());
            for (k, v) in fields { let _ = write!(out, "{}:{}", k.len(), k); if !enc(v, out) { return false; } }
        }
        Transfer::EnumVal(e, v) => { let _ = write!(out, "V{}:{}{}:{}", e.len(), e, v.len(), v); }
        Transfer::Fn(_) | Transfer::Closure(..) | Transfer::Regex(..) => return false,
    }
    true
}

struct Cur<'a> { s: &'a str, pos: usize }

impl<'a> Cur<'a> {
    fn peek(&self) -> Option<u8> { self.s.as_bytes().get(self.pos).copied() }
    fn byte(&mut self) -> Option<u8> { let b = self.peek()?; self.pos += 1; Some(b) }
    fn until(&mut self, stop: u8) -> Option<&'a str> {
        let rest = &self.s[self.pos..];
        let i = rest.as_bytes().iter().position(|&b| b == stop)?;
        self.pos += i + 1;
        Some(&rest[..i])
    }
    fn count(&mut self) -> Option<usize> { self.until(b';')?.parse().ok() }
    fn text(&mut self) -> Option<String> {
        let n: usize = self.until(b':')?.parse().ok()?;
        let end = self.pos.checked_add(n)?;
        let s = self.s.get(self.pos..end)?;
        self.pos = end;
        Some(s.to_string())
    }
}

pub fn decode(s: &str) -> Option<Transfer> {
    let mut c = Cur { s, pos: 0 };
    let t = dec(&mut c, 0)?;
    if c.pos == s.len() { Some(t) } else { None }
}

fn dec(c: &mut Cur, depth: usize) -> Option<Transfer> {
    if depth > 256 { return None; }
    Some(match c.byte()? {
        b'N' => Transfer::Num(f64::from_bits(u64::from_str_radix(c.until(b';')?, 16).ok()?)),
        b'S' => Transfer::Str(c.text()?),
        b'T' => Transfer::Bool(true),
        b'F' => Transfer::Bool(false),
        b'Z' => Transfer::Nil,
        b'I' => Transfer::Int(c.until(b';')?.parse().ok()?),
        b'B' => {
            let n: usize = c.until(b':')?.parse().ok()?;
            let end = c.pos.checked_add(n.checked_mul(2)?)?;
            let h = c.s.get(c.pos..end)?;
            c.pos = end;
            Transfer::Bytes(std::sync::Arc::new(crate::stdlib_crypto::hex_decode(h).ok()?))
        }
        b'O' => Transfer::Ok(Box::new(dec(c, depth + 1)?)),
        b'E' => Transfer::Err(Box::new(dec(c, depth + 1)?)),
        b'L' => {
            let n = c.count()?;
            let mut v = Vec::with_capacity(n.min(1024));
            for _ in 0..n { v.push(dec(c, depth + 1)?); }
            Transfer::List(v)
        }
        b'M' => {
            let n = c.count()?;
            let mut v = Vec::with_capacity(n.min(1024));
            for _ in 0..n {
                let k = match c.byte()? {
                    b'S' => MapKey::Str(c.text()?),
                    b'N' => MapKey::Num(u64::from_str_radix(c.until(b';')?, 16).ok()?),
                    b'J' => MapKey::Int(c.until(b';')?.parse().ok()?),
                    b'T' => MapKey::Bool(true),
                    b'F' => MapKey::Bool(false),
                    _ => return None,
                };
                v.push((k, dec(c, depth + 1)?));
            }
            Transfer::Map(v)
        }
        b'R' => {
            let name = c.text()?;
            let n = c.count()?;
            let mut v = Vec::with_capacity(n.min(1024));
            for _ in 0..n { let k = c.text()?; v.push((k, dec(c, depth + 1)?)); }
            Transfer::Struct(name, v)
        }
        b'V' => { let e = c.text()?; let v = c.text()?; Transfer::EnumVal(e, v) }
        _ => return None,
    })
}

// ---------------------------------------------------------------- журнал durable

const HEADER: &str = "oberih-durable v1";

pub fn durable_dir() -> PathBuf {
    match std::env::var("OBERIH_DURABLE_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => PathBuf::from(".oberih").join("durable"),
    }
}

fn durable_path(dir: &std::path::Path, fn_name: &str, key: &str) -> PathBuf {
    let mut data = fn_name.as_bytes().to_vec();
    data.push(0);
    data.extend_from_slice(key.as_bytes());
    let h = crate::stdlib_crypto::hex_encode(&crate::stdlib_crypto::sha256(&data));
    let safe: String = fn_name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' }).take(40).collect();
    dir.join(format!("{}-{}.rec", safe, &h[..32]))
}

/// `Ok(Some(значення))` — виклик уже виконано раніше; `Ok(None)` — запису немає.
pub fn durable_load(fn_name: &str, key: &str) -> Result<Option<Value>, String> {
    let dir = durable_dir();
    let path = durable_path(&dir, fn_name, key);
    crate::sandbox::check_builtin("readFile", &[Value::Str(path.display().to_string())])?;
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("durable: не вдалось прочитати {}: {}", path.display(), e)),
    };
    let mut parts = text.splitn(3, '\n');
    let corrupt = || format!("durable: запис {} пошкоджено — видаліть файл, щоб виконати виклик знову", path.display());
    if parts.next() != Some(HEADER) { return Err(corrupt()); }
    let stored_key = crate::stdlib_crypto::hex_decode(parts.next().ok_or_else(corrupt)?).map_err(|_| corrupt())?;
    let value_text = parts.next().ok_or_else(corrupt)?;
    if stored_key != key.as_bytes() { return Ok(None); } // колізія імені файлу: чужий запис не наш
    let t = decode(value_text).ok_or_else(corrupt)?;
    Ok(Some(from_transfer(&t)))
}

pub enum Stored { Yes, Unsupported }

pub fn durable_store(fn_name: &str, key: &str, v: &Value) -> Result<Stored, String> {
    let t = to_transfer(v).map_err(|e| format!("durable: результат не можна зберегти ({})", e))?;
    let Some(text) = encode(&t) else { return Ok(Stored::Unsupported) };
    let dir = durable_dir();
    let path = durable_path(&dir, fn_name, key);
    crate::sandbox::check_builtin("writeFile", &[Value::Str(path.display().to_string())])?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("durable: не вдалось створити {}: {}", dir.display(), e))?;
    let body = format!("{}\n{}\n{}", HEADER, crate::stdlib_crypto::hex_encode(key.as_bytes()), text);
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_extension(format!("tmp{}-{}", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    {
        use std::io::Write;
        let werr = |e: std::io::Error| format!("durable: не вдалось записати {}: {}", tmp.display(), e);
        let mut f = std::fs::File::create(&tmp).map_err(werr)?;
        f.write_all(body.as_bytes()).map_err(werr)?;
        f.sync_all().map_err(werr)?; // дані на диску до перейменування: збій живлення не лишить половину запису
    }
    std::fs::rename(&tmp, &path).map_err(|e| { let _ = std::fs::remove_file(&tmp); format!("durable: не вдалось зафіксувати {}: {}", path.display(), e) })?;
    Ok(Stored::Yes)
}

// ---------------------------------------------------------------- бюджет

#[derive(Debug, Clone)]
pub struct BudgetScope {
    pub tokens: Option<f64>,
    pub cost: Option<f64>,
}

/// Списує `tokens`/`cost` з УСІХ активних бюджетів (вкладені виклики витрачають і зовнішній
/// бюджет). Нічого не списується, якщо хоч один бюджет не вистачає. `Err(що вичерпано)`.
pub fn charge(scopes: &mut [BudgetScope], tokens: f64, cost: f64) -> Result<(), &'static str> {
    for s in scopes.iter() {
        if let Some(t) = s.tokens { if tokens > t + 1e-9 { return Err("tokens"); } }
        if let Some(c) = s.cost   { if cost   > c + 1e-9 { return Err("cost"); } }
    }
    for s in scopes.iter_mut() {
        if let Some(t) = s.tokens.as_mut() { *t = (*t - tokens).max(0.0); }
        if let Some(c) = s.cost.as_mut()   { *c = (*c - cost).max(0.0); }
    }
    Ok(())
}

/// Скільки лишилось: мінімум по всіх активних бюджетах.
pub fn left(scopes: &[BudgetScope]) -> (Option<f64>, Option<f64>) {
    let min = |a: Option<f64>, b: Option<f64>| match (a, b) { (Some(x), Some(y)) => Some(x.min(y)), (x, None) => x, (None, y) => y };
    scopes.iter().fold((None, None), |(t, c), s| (min(t, s.tokens), min(c, s.cost)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(t: Transfer) { let s = encode(&t).unwrap(); let back = decode(&s).unwrap(); assert_eq!(format!("{:?}", t), format!("{:?}", back)); }

    #[test]
    fn codec_round_trips_plain_data() {
        rt(Transfer::Num(-0.5));
        rt(Transfer::Num(f64::MAX));
        rt(Transfer::Str("привіт\nсвіте; : \"x\"".into()));
        rt(Transfer::List(vec![Transfer::Nil, Transfer::Bool(true), Transfer::Ok(Box::new(Transfer::Str("a".into())))]));
        rt(Transfer::Map(vec![(MapKey::Str("k".into()), Transfer::Num(1.0)), (MapKey::Num(2.0f64.to_bits()), Transfer::Nil)]));
        rt(Transfer::Struct("Order".into(), vec![("id".into(), Transfer::Num(7.0)), ("note".into(), Transfer::Err(Box::new(Transfer::Str("x".into()))))]));
        rt(Transfer::EnumVal("Color".into(), "Red".into()));
    }

    #[test]
    fn codec_rejects_functions_and_garbage() {
        assert!(encode(&Transfer::Fn("f".into())).is_none());
        assert!(encode(&Transfer::List(vec![Transfer::Closure("c".into(), vec![])])).is_none());
        for bad in ["", "Q", "S5:ab", "L2;Z", "N;", "Szz:", "S3:абв", "OO", "L99999999999999999999;"] {
            assert!(decode(bad).is_none(), "{bad:?}");
        }
        // приховане сміття після значення
        assert!(decode("ZZ").is_none());
    }

    #[test]
    fn keys_are_canonical_and_distinguish_types() {
        let a = key_of(&[Value::Num(1.0), Value::Str("1".into())]).unwrap();
        let b = key_of(&[Value::Str("1".into()), Value::Num(1.0)]).unwrap();
        assert_ne!(a, b);
        assert_ne!(key_of(&[Value::Str("ab".into()), Value::Str("c".into())]), key_of(&[Value::Str("a".into()), Value::Str("bc".into())]));
        assert_eq!(key_of(&[Value::Num(0.0)]), key_of(&[Value::Num(-0.0)]));
        assert_ne!(key_of(&[Value::Nil]), key_of(&[Value::Bool(false)]));
    }

    #[test]
    fn memo_expires_and_is_bounded() {
        let mut m = Memo::default();
        assert!(m.put("a".into(), Some(Duration::from_millis(0)), &Value::Num(1.0)));
        assert!(m.get("a").is_none(), "прострочений запис не віддається");
        assert!(m.put("b".into(), None, &Value::Num(2.0)));
        assert!(matches!(m.get("b"), Some(Value::Num(n)) if n == 2.0));
        for i in 0..(MAX_MEMO_ENTRIES + 50) { m.put(format!("k{i}"), None, &Value::Num(i as f64)); }
        assert!(m.len() <= MAX_MEMO_ENTRIES);
        assert!(m.get(&format!("k{}", MAX_MEMO_ENTRIES + 49)).is_some(), "свіжі записи лишаються");
        assert!(m.get("k0").is_none(), "найстаріші витіснено");
    }

    #[test]
    fn budget_charges_all_scopes_atomically() {
        let mut s = vec![BudgetScope { tokens: Some(100.0), cost: None }, BudgetScope { tokens: Some(30.0), cost: Some(1.0) }];
        assert!(charge(&mut s, 20.0, 0.25).is_ok());
        assert_eq!(left(&s), (Some(10.0), Some(0.75)));
        assert_eq!(charge(&mut s, 11.0, 0.0), Err("tokens"));
        assert_eq!(left(&s), (Some(10.0), Some(0.75)), "при відмові нічого не списується");
        assert_eq!(charge(&mut s, 1.0, 5.0), Err("cost"));
    }
}
