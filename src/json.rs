/// Oberih JSON — власний парсер і серіалізатор.
/// Нуль залежностей, повна підтримка JSON spec.
///
/// Функції:
///   jsonParse(str)       -> Ok(Value) | Err(String)
///   jsonStringify(value) -> String

use crate::vm::Value;
use crate::gc::{GcList, GcMap, MapKey, OMap};

// ---------------------------------------------------------------------------
// Публічний API
// ---------------------------------------------------------------------------

pub fn json_parse(input: &str) -> Result<Value, String> {
    let input = input.trim();
    let mut parser = JsonParser::new(input);
    let val = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos < parser.chars.len() {
        return Err(format!("Зайвий текст після JSON на позиції {}", parser.pos));
    }
    Ok(val)
}

pub fn json_stringify(value: &Value) -> String {
    stringify_value(value, 0, false)
}

pub fn json_stringify_pretty(value: &Value) -> String {
    stringify_value(value, 0, true)
}

// ---------------------------------------------------------------------------
// Парсер
// ---------------------------------------------------------------------------

/// Максимальна глибина вкладення JSON. Без ліміту `[[[[…` на кілька мільйонів рівнів (а відповідь
/// віддаленого сервера може бути до 16 МіБ) переповнює стек і аварійно завершує процес.
/// 512 рівнів — із запасом понад будь-які реальні дані.
pub const MAX_JSON_DEPTH: usize = 512;

struct JsonParser {
    chars: Vec<char>,
    pos:   usize,
    depth: usize,
}

impl JsonParser {
    fn new(s: &str) -> Self {
        JsonParser { chars: s.chars().collect(), pos: 0, depth: 0 }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let c = self.chars.get(self.pos).copied();
        if c.is_some() { self.pos += 1; }
        c
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.advance();
        }
    }

    fn expect(&mut self, c: char) -> Result<(), String> {
        self.skip_ws();
        match self.advance() {
            Some(got) if got == c => Ok(()),
            Some(got) => Err(format!("Очікувався '{}', отримано '{}' на позиції {}", c, got, self.pos)),
            None => Err(format!("Очікувався '{}', але рядок закінчився", c)),
        }
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(format!("Надто глибоке вкладення JSON (понад {} рівнів)", MAX_JSON_DEPTH));
        }
        self.depth += 1;
        let r = self.parse_value_inner();
        self.depth -= 1;
        r
    }

    fn parse_value_inner(&mut self) -> Result<Value, String> {
        self.skip_ws();
        match self.peek() {
            Some('"')  => self.parse_string().map(Value::Str),
            Some('{')  => self.parse_object(),
            Some('[')  => self.parse_array(),
            Some('t')  => self.parse_literal("true",  Value::Bool(true)),
            Some('f')  => self.parse_literal("false", Value::Bool(false)),
            Some('n')  => self.parse_literal("null",  Value::Nil),
            Some(c) if c == '-' || c.is_ascii_digit() => self.parse_number(),
            Some(c) => Err(format!("Неочікуваний символ '{}' на позиції {}", c, self.pos)),
            None    => Err("Несподіваний кінець JSON".into()),
        }
    }

    fn parse_literal(&mut self, expected: &str, val: Value) -> Result<Value, String> {
        for c in expected.chars() {
            match self.advance() {
                Some(got) if got == c => {}
                Some(got) => return Err(format!(
                    "Очікувався символ '{}' з '{}', отримано '{}'", c, expected, got
                )),
                None => return Err(format!("Несподіваний кінець при читанні '{}'", expected)),
            }
        }
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        if self.peek() == Some('-') { self.advance(); }
        while self.peek().map(|c| c.is_ascii_digit()).unwrap_or(false) {
            self.advance();
        }
        if self.peek() == Some('.') {
            self.advance();
            while self.peek().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                self.advance();
            }
        }
        if matches!(self.peek(), Some('e') | Some('E')) {
            self.advance();
            if matches!(self.peek(), Some('+') | Some('-')) { self.advance(); }
            while self.peek().map(|c| c.is_ascii_digit()).unwrap_or(false) {
                self.advance();
            }
        }
        let s: String = self.chars[start..self.pos].iter().collect();
        match s.parse::<f64>() {
            // `1e404` розбирається як inf — це не число JSON і не має виходити з парсера.
            Ok(n) if n.is_finite() => Ok(Value::Num(n)),
            Ok(_)  => Err(format!("Число поза діапазоном: {}", s)),
            Err(_) => Err(format!("Невірне число: {}", s)),
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect('"')?;
        let mut s = String::new();
        loop {
            match self.advance() {
                None      => return Err("Незакритий рядок".into()),
                Some('"') => break,
                Some('\\') => {
                    match self.advance() {
                        Some('"')  => s.push('"'),
                        Some('\\') => s.push('\\'),
                        Some('/')  => s.push('/'),
                        Some('b')  => s.push('\x08'),
                        Some('f')  => s.push('\x0C'),
                        Some('n')  => s.push('\n'),
                        Some('r')  => s.push('\r'),
                        Some('t')  => s.push('\t'),
                        Some('u')  => {
                            // \uXXXX
                            let mut hex = String::new();
                            for _ in 0..4 {
                                match self.advance() {
                                    Some(c) => hex.push(c),
                                    None    => return Err("Незавершений \\uXXXX".into()),
                                }
                            }
                            let code = u32::from_str_radix(&hex, 16)
                                .map_err(|_| format!("Невірний \\u{}", hex))?;
                            let c = char::from_u32(code)
                                .ok_or_else(|| format!("Невірний Unicode: {}", code))?;
                            s.push(c);
                        }
                        Some(c) => return Err(format!("Невірна escape послідовність: \\{}", c)),
                        None    => return Err("Незакритий escape".into()),
                    }
                }
                Some(c) => s.push(c),
            }
        }
        Ok(s)
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.expect('[')?;
        self.skip_ws();
        let mut elems = Vec::new();
        if self.peek() == Some(']') {
            self.advance();
            return Ok(Value::List(GcList::new(elems)));
        }
        loop {
            elems.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(',') => { self.advance(); }
                Some(']') => { self.advance(); break; }
                Some(c)   => return Err(format!("Очікувалась ',' або ']', отримано '{}'", c)),
                None      => return Err("Незакритий масив".into()),
            }
        }
        Ok(Value::List(GcList::new(elems)))
    }

    /// JSON-об'єкт -> Map (порядок ключів як у документі; дублікат ключа — виграє останній).
    fn parse_object(&mut self) -> Result<Value, String> {
        self.expect('{')?;
        self.skip_ws();
        let mut map = OMap::new();
        if self.peek() == Some('}') {
            self.advance();
            return Ok(Value::Map(GcMap::new(map)));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect(':')?;
            let val = self.parse_value()?;
            map.insert(MapKey::Str(key), val);
            self.skip_ws();
            match self.peek() {
                Some(',') => { self.advance(); }
                Some('}') => { self.advance(); break; }
                Some(c)   => return Err(format!("Очікувалась ',' або '}}', отримано '{}'", c)),
                None      => return Err("Незакритий об'єкт".into()),
            }
        }
        Ok(Value::Map(GcMap::new(map)))
    }
}

// ---------------------------------------------------------------------------
// Серіалізатор
// ---------------------------------------------------------------------------

fn stringify_value(val: &Value, indent: usize, pretty: bool) -> String {
    match val {
        Value::Nil        => "null".into(),
        Value::Bool(b)    => b.to_string(),
        Value::Num(n)     => {
            // NaN/inf (наприклад, результат 1e308 * 10) не мають представлення в JSON:
            // як і JSON.stringify у JavaScript, віддаємо null, а не невалідне «inf».
            if !n.is_finite() {
                "null".into()
            } else if n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{}", *n as i64)
            } else {
                format!("{}", n)
            }
        }
        Value::Str(s)     => stringify_string(s),
        Value::Int(i)     => i.to_string(),
        Value::Bytes(b)   => stringify_string(&crate::stdlib_crypto::hex_encode(b)), // Bytes -> hex-рядок
        Value::List(l)    => {
            // Цикл у даних → "null", а не нескінченна рекурсія й крах процесу.
            let _path = match crate::gc::enter_path(l.ptr_id()) { Some(g) => g, None => return "null".into() };
            let items = l.to_vec();
            if items.is_empty() { return "[]".into(); }
            if pretty {
                let inner_indent = indent + 2;
                let pad     = " ".repeat(inner_indent);
                let end_pad = " ".repeat(indent);
                let parts: Vec<String> = items.iter()
                    .map(|v| format!("{}{}", pad, stringify_value(v, inner_indent, pretty)))
                    .collect();
                format!("[\n{}\n{}]", parts.join(",\n"), end_pad)
            } else {
                let parts: Vec<String> = items.iter()
                    .map(|v| stringify_value(v, indent, pretty))
                    .collect();
                format!("[{}]", parts.join(","))
            }
        }
        Value::Map(m)     => {
            let _path = match crate::gc::enter_path(m.ptr_id()) { Some(g) => g, None => return "null".into() };
            let entries = m.snapshot();
            if entries.is_empty() { return "{}".into(); }
            // Ключ JSON завжди рядок: Number/Bool ключі перетворюються в текст.
            let key_text = |k: &MapKey| match k {
                MapKey::Str(s) => s.clone(),
                other          => other.to_value().to_string(),
            };
            if pretty {
                let inner_indent = indent + 2;
                let pad     = " ".repeat(inner_indent);
                let end_pad = " ".repeat(indent);
                let parts: Vec<String> = entries.iter()
                    .map(|(k, v)| format!("{}{}: {}", pad,
                        stringify_string(&key_text(k)),
                        stringify_value(v, inner_indent, pretty)))
                    .collect();
                format!("{{\n{}\n{}}}", parts.join(",\n"), end_pad)
            } else {
                let parts: Vec<String> = entries.iter()
                    .map(|(k, v)| format!("{}:{}", stringify_string(&key_text(k)), stringify_value(v, indent, pretty)))
                    .collect();
                format!("{{{}}}", parts.join(","))
            }
        }
        Value::Struct(s)  => {
            let _path = match crate::gc::enter_path(s.ptr_id()) { Some(g) => g, None => return "null".into() };
            let fields = s.fields.lock().unwrap();
            if fields.is_empty() { return "{}".into(); }
            if pretty {
                let inner_indent = indent + 2;
                let pad     = " ".repeat(inner_indent);
                let end_pad = " ".repeat(indent);
                let mut parts: Vec<String> = fields.iter()
                    .map(|(k, v)| format!("{}{}: {}", pad,
                        stringify_string(k),
                        stringify_value(v, inner_indent, pretty)))
                    .collect();
                parts.sort(); // детермінований вивід
                format!("{{\n{}\n{}}}", parts.join(",\n"), end_pad)
            } else {
                let mut parts: Vec<String> = fields.iter()
                    .map(|(k, v)| format!("{}:{}", stringify_string(k), stringify_value(v, indent, pretty)))
                    .collect();
                parts.sort();
                format!("{{{}}}", parts.join(","))
            }
        }
        Value::Ok(v)      => format!("{{\"ok\":{}}}", stringify_value(v, indent, pretty)),
        Value::Err(v)     => format!("{{\"err\":{}}}", stringify_value(v, indent, pretty)),
        Value::Fn(n)      => format!("\"<fn {}>\"", n),
        Value::EnumVal(_, v) => stringify_string(v),
        _                 => "null".into(),
    }
}

fn stringify_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"'  => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// ---------------------------------------------------------------------------
// Тести
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_primitives() {
        assert!(matches!(json_parse("null"), Ok(Value::Nil)));
        assert!(matches!(json_parse("true"), Ok(Value::Bool(true))));
        assert!(matches!(json_parse("false"), Ok(Value::Bool(false))));
        assert!(matches!(json_parse("42"), Ok(Value::Num(n)) if n == 42.0));
        assert!(matches!(json_parse("3.14"), Ok(Value::Num(n)) if (n - 3.14).abs() < 1e-10));
        assert!(matches!(json_parse("\"hello\""), Ok(Value::Str(s)) if s == "hello"));
    }

    #[test]
    fn test_parse_array() {
        let v = json_parse("[1, 2, 3]").unwrap();
        if let Value::List(l) = v {
            assert_eq!(l.len(), 3);
        } else { panic!("Очікувався List"); }
    }

    #[test]
    fn test_parse_object() {
        let v = json_parse(r#"{"name": "Oberih", "version": 1}"#).unwrap();
        if let Value::Map(m) = v {
            assert!(m.get(&MapKey::Str("name".into())).is_some());
            assert!(m.get(&MapKey::Str("version".into())).is_some());
        } else { panic!("Очікувався Map"); }
    }

    #[test]
    fn test_parse_nested() {
        let v = json_parse(r#"{"user": {"id": 1, "tags": ["a", "b"]}}"#).unwrap();
        assert!(matches!(v, Value::Map(_)));
    }

    #[test]
    fn test_stringify_roundtrip() {
        let original = r#"{"completed":false,"id":1,"title":"test","userId":1}"#;
        let v = json_parse(original).unwrap();
        let s = json_stringify(&v);
        assert_eq!(s, original);
    }

    #[test]
    fn test_unicode_escape() {
        let v = json_parse(r#""\u041F\u0440\u0438\u0432\u0456\u0442""#).unwrap();
        assert!(matches!(v, Value::Str(s) if s == "Привіт"));
    }

    #[test]
    fn test_empty_collections() {
        assert!(matches!(json_parse("[]"),  Ok(Value::List(_))));
        assert!(matches!(json_parse("{}"),  Ok(Value::Map(_))));
    }

    #[test]
    fn test_object_key_order_preserved() {
        // Порядок ключів документа зберігається (не сортується), тож round-trip точний.
        let original = r#"{"z":1,"a":{"y":true,"b":null},"m":[1,2]}"#;
        assert_eq!(json_stringify(&json_parse(original).unwrap()), original);
    }

    #[test]
    fn test_duplicate_key_last_wins() {
        let v = json_parse(r#"{"a":1,"a":2}"#).unwrap();
        assert_eq!(json_stringify(&v), r#"{"a":2}"#);
    }

    // ----- Регресії, знайдені фазером -----

    #[test]
    fn number_out_of_range_is_rejected_not_inf() {
        // Раніше `1e404` давало inf, а jsonStringify друкував невалідне `inf`.
        assert!(json_parse("1e404").is_err());
        assert!(json_parse("-1e404").is_err());
        assert!(json_parse("[1, 1e999]").is_err());
        // Контроль: найбільші припустимі числа проходять.
        assert!(matches!(json_parse("1e308"), Ok(Value::Num(n)) if n.is_finite()));
        assert!(matches!(json_parse("-1.7976931348623157e308"), Ok(Value::Num(_))));
    }

    #[test]
    fn stringify_never_emits_invalid_json_numbers() {
        assert_eq!(json_stringify(&Value::Num(f64::INFINITY)), "null");
        assert_eq!(json_stringify(&Value::Num(f64::NEG_INFINITY)), "null");
        assert_eq!(json_stringify(&Value::Num(f64::NAN)), "null");
        assert_eq!(json_stringify(&Value::Num(1.5)), "1.5");
    }

    #[test]
    fn deep_nesting_is_rejected_instead_of_overflowing_the_stack() {
        let n = MAX_JSON_DEPTH + 1;
        let arr = format!("{}{}", "[".repeat(n), "]".repeat(n));
        let err = json_parse(&arr).expect_err("глибше за ліміт мусить відхилятись");
        assert!(err.contains("Надто глибоке вкладення"), "помилка: {err}");
        let obj = format!("{}1{}", "{\"a\":".repeat(n), "}".repeat(n));
        assert!(json_parse(&obj).is_err());
        // Мільйон рівнів (раніше — аварійне завершення процесу) теж лише повертає Err.
        let huge = format!("{}{}", "[".repeat(1_000_000), "]".repeat(1_000_000));
        assert!(json_parse(&huge).is_err());
        // Контроль: рівно на межі — ще приймається.
        let ok = format!("{}{}", "[".repeat(MAX_JSON_DEPTH), "]".repeat(MAX_JSON_DEPTH));
        assert!(json_parse(&ok).is_ok());
    }
}
