//! Типи `Int` (точне 64-бітне ціле) і `Bytes` (незмінний масив байтів): вбудовані функції.

use std::sync::Arc;

use crate::stdlib_crypto::{hex_decode, hex_encode};
use crate::vm::{RuntimeError, Value};

type VR<T> = Result<T, RuntimeError>;

fn rt_err(msg: impl Into<String>) -> RuntimeError { RuntimeError::General(msg.into()) }
fn ok(v: Value) -> Value { Value::Ok(Box::new(v)) }
fn err(msg: impl Into<String>) -> Value { Value::Err(Box::new(Value::Str(msg.into()))) }
fn bytes(v: Vec<u8>) -> Value { Value::Bytes(Arc::new(v)) }

pub fn is_ext(name: &str) -> bool {
    matches!(name,
        "toInt" | "bytes" | "bytesFromHex" | "bytesToHex" | "bytesToString" | "bytesSlice" |
        "bytesToList" | "bytesFromList" | "readBytes" | "writeBytes"
    )
}

fn need_bytes(args: &[Value], i: usize, f: &str) -> VR<Arc<Vec<u8>>> {
    match args.get(i) {
        Some(Value::Bytes(b)) => Ok(b.clone()),
        Some(o) => Err(rt_err(format!("{}: аргумент {} має бути Bytes, отримано {}", f, i + 1, crate::stdlib::type_of(o)))),
        None => Err(rt_err(format!("{}: потрібен аргумент {}", f, i + 1))),
    }
}

fn need_str(args: &[Value], i: usize, f: &str) -> VR<String> {
    match args.get(i) {
        Some(Value::Str(s)) => Ok(s.clone()),
        Some(o) => Err(rt_err(format!("{}: аргумент {} має бути String, отримано {}", f, i + 1, crate::stdlib::type_of(o)))),
        None => Err(rt_err(format!("{}: потрібен аргумент {}", f, i + 1))),
    }
}

fn need_index(args: &[Value], i: usize, f: &str) -> VR<usize> {
    match args.get(i) {
        Some(Value::Num(n)) if n.fract() == 0.0 && *n >= 0.0 && *n < 1e15 => Ok(*n as usize),
        Some(Value::Int(n)) if *n >= 0 => Ok(*n as usize),
        _ => Err(rt_err(format!("{}: аргумент {} має бути невід'ємним цілим", f, i + 1))),
    }
}

pub fn call_ext(name: &str, args: Vec<Value>) -> VR<Value> {
    match name {
        "toInt" => match args.into_iter().next() {
            Some(Value::Int(i)) => Ok(Value::Int(i)),
            Some(Value::Num(n)) => {
                if n.fract() != 0.0 || !n.is_finite() {
                    return Err(rt_err(format!("toInt: {} — не ціле число", n)));
                }
                // 2^63 як f64 точне; усе, що ≥ 2^63 або < -2^63, не вміщається
                if n >= 9223372036854775808.0 || n < -9223372036854775808.0 {
                    return Err(rt_err(format!("toInt: {} не вміщається в Int", n)));
                }
                Ok(Value::Int(n as i64))
            }
            Some(Value::Str(s)) => s.trim().parse::<i64>().map(Value::Int)
                .map_err(|_| rt_err(format!("toInt: '{}' — не ціле число в межах Int", s))),
            Some(Value::Bool(b)) => Ok(Value::Int(b as i64)),
            _ => Err(rt_err("toInt: потрібен Number, String, Bool або Int")),
        },
        "bytes" => match args.into_iter().next() {
            Some(Value::Str(s)) => Ok(bytes(s.into_bytes())),
            Some(Value::Bytes(b)) => Ok(Value::Bytes(b)),
            Some(other) => Err(rt_err(format!("bytes: потрібен String, отримано {} (для списку чисел — bytesFromList)", crate::stdlib::type_of(&other)))),
            None => Err(rt_err("bytes: потрібен аргумент")),
        },
        "bytesFromHex" => Ok(match hex_decode(&need_str(&args, 0, name)?) {
            Ok(b) => ok(bytes(b)),
            Err(e) => err(e),
        }),
        "bytesToHex" => Ok(Value::Str(hex_encode(&need_bytes(&args, 0, name)?))),
        "bytesToString" => Ok(match String::from_utf8(need_bytes(&args, 0, name)?.to_vec()) {
            Ok(s) => ok(Value::Str(s)),
            Err(_) => err("bytesToString: байти не є коректним UTF-8"),
        }),
        "bytesSlice" => {
            let b = need_bytes(&args, 0, name)?;
            let from = need_index(&args, 1, name)?;
            let to = if args.len() > 2 { need_index(&args, 2, name)? } else { b.len() };
            if from > to || to > b.len() {
                return Err(rt_err(format!("bytesSlice: діапазон {}..{} поза межами (довжина {})", from, to, b.len())));
            }
            Ok(bytes(b[from..to].to_vec()))
        }
        "bytesToList" => {
            let b = need_bytes(&args, 0, name)?;
            Ok(Value::List(crate::gc::GcList::new(b.iter().map(|x| Value::Num(*x as f64)).collect())))
        }
        "bytesFromList" => match args.first() {
            Some(Value::List(l)) => {
                let mut out = Vec::with_capacity(l.len());
                for v in l.0.lock().unwrap().iter() {
                    match v {
                        Value::Num(n) if n.fract() == 0.0 && *n >= 0.0 && *n <= 255.0 => out.push(*n as u8),
                        Value::Int(n) if (0..=255).contains(n) => out.push(*n as u8),
                        other => return Ok(err(format!("bytesFromList: {} не є байтом (0..255)", other))),
                    }
                }
                Ok(ok(bytes(out)))
            }
            _ => Err(rt_err("bytesFromList: потрібен List")),
        },
        "readBytes" => {
            let path = need_str(&args, 0, name)?;
            match std::fs::read(&path) {
                Ok(b) => Ok(ok(bytes(b))),
                Err(e) => Ok(err(format!("readBytes '{}': {}", path, e))),
            }
        }
        "writeBytes" => {
            let path = need_str(&args, 0, name)?;
            let b = need_bytes(&args, 1, name)?;
            match std::fs::write(&path, b.as_slice()) {
                Ok(_) => Ok(ok(Value::Nil)),
                Err(e) => Ok(err(format!("writeBytes '{}': {}", path, e))),
            }
        }
        _ => Err(rt_err(format!("невідома вбудована функція '{}'", name))),
    }
}
