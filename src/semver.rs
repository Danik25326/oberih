//! Семантичні версії й вимоги до них для реєстру пакетів (підмножина semver 2.0 у стилі Cargo).
//!
//! Версія: `МАЖОР.МІНОР.ПАТЧ` або з пре-релізом `1.2.3-beta.1` (метадані збірки `+...` не
//! підтримуються — вони не впливають на порядок і лише плутають кеш).
//!
//! Вимога: коми-розділений список порівнянь, усі мають виконуватись:
//!   `1.2.3` або `^1.2.3` — сумісні (`>=1.2.3, <2.0.0`; для `0.x` вужче, як у Cargo);
//!   `~1.2.3` — лише патчі (`>=1.2.3, <1.3.0`);
//!   `=1.2.3` — точна;  `>=`, `>`, `<=`, `<` — межі;  `*` — будь-яка стабільна.
//! Пре-релізи підходять лише тоді, коли вимога явно згадує пре-реліз тієї ж версії `x.y.z`.

use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre:   Option<String>,
}

fn valid_pre(p: &str) -> bool {
    !p.is_empty() && p.split('.').all(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
}

fn parse_num(s: &str, what: &str, whole: &str) -> Result<u64, String> {
    if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("версія `{}`: {} має бути числом", whole, what));
    }
    if s.len() > 1 && s.starts_with('0') {
        return Err(format!("версія `{}`: {} не може починатись з нуля", whole, what));
    }
    s.parse::<u64>().map_err(|_| format!("версія `{}`: {} надто велике", whole, what))
}

impl Version {
    pub fn parse(s: &str) -> Result<Version, String> {
        let s = s.trim();
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => {
                if !valid_pre(p) { return Err(format!("версія `{}`: некоректний пре-реліз `{}`", s, p)); }
                (c, Some(p.to_string()))
            }
            None => (s, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3 { return Err(format!("версія `{}`: очікується МАЖОР.МІНОР.ПАТЧ", s)); }
        Ok(Version {
            major: parse_num(parts[0], "мажор", s)?,
            minor: parse_num(parts[1], "мінор", s)?,
            patch: parse_num(parts[2], "патч", s)?,
            pre,
        })
    }

    fn triple(&self) -> (u64, u64, u64) { (self.major, self.minor, self.patch) }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(p) = &self.pre { write!(f, "-{}", p)?; }
        Ok(())
    }
}

impl PartialOrd for Version { fn partial_cmp(&self, o: &Self) -> Option<Ordering> { Some(self.cmp(o)) } }

impl Ord for Version {
    fn cmp(&self, o: &Self) -> Ordering {
        match self.triple().cmp(&o.triple()) {
            Ordering::Equal => {}
            other => return other,
        }
        match (&self.pre, &o.pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater, // 1.0.0 > 1.0.0-rc
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => cmp_pre(a, b),
        }
    }
}

/// Порядок пре-релізів за semver: числові ідентифікатори — за значенням і молодші за
/// буквено-цифрові; довший набір більший за свій префікс.
fn cmp_pre(a: &str, b: &str) -> Ordering {
    let (mut ia, mut ib) = (a.split('.'), b.split('.'));
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let (nx, ny) = (x.parse::<u64>().ok(), y.parse::<u64>().ok());
                let c = match (nx, ny) {
                    (Some(p), Some(q)) => p.cmp(&q),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => x.cmp(y),
                };
                if c != Ordering::Equal { return c; }
            }
        }
    }
}

// ----------------------------------------------------------------------------- вимоги

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op { Exact, Greater, GreaterEq, Less, LessEq, Tilde, Caret }

#[derive(Debug, Clone)]
struct Comparator {
    op:    Op,
    major: u64,
    minor: Option<u64>,
    patch: Option<u64>,
    pre:   Option<String>,
}

#[derive(Debug, Clone)]
pub struct Req {
    comps: Vec<Comparator>,
    text:  String,
}

fn ver(major: u64, minor: u64, patch: u64) -> Version { Version { major, minor, patch, pre: None } }

impl Comparator {
    fn parse(raw: &str, whole: &str) -> Result<Comparator, String> {
        let raw = raw.trim();
        let (op, rest) = if let Some(r) = raw.strip_prefix(">=") { (Op::GreaterEq, r) }
            else if let Some(r) = raw.strip_prefix("<=") { (Op::LessEq, r) }
            else if let Some(r) = raw.strip_prefix('>') { (Op::Greater, r) }
            else if let Some(r) = raw.strip_prefix('<') { (Op::Less, r) }
            else if let Some(r) = raw.strip_prefix('=') { (Op::Exact, r) }
            else if let Some(r) = raw.strip_prefix('~') { (Op::Tilde, r) }
            else if let Some(r) = raw.strip_prefix('^') { (Op::Caret, r) }
            else { (Op::Caret, raw) };
        let rest = rest.trim();
        if rest.is_empty() { return Err(format!("вимога `{}`: порожнє порівняння", whole)); }
        let (core, pre) = match rest.split_once('-') {
            Some((c, p)) => {
                if !valid_pre(p) { return Err(format!("вимога `{}`: некоректний пре-реліз `{}`", whole, p)); }
                (c, Some(p.to_string()))
            }
            None => (rest, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() > 3 { return Err(format!("вимога `{}`: забагато компонентів у `{}`", whole, rest)); }
        let wild = |s: &str| s == "*" || s == "x" || s == "X";
        let num = |s: &str, what: &str| parse_num(s, what, whole);
        let major = num(parts[0], "мажор")?;
        let mut minor = None; let mut patch = None;
        if let Some(p) = parts.get(1) { if !wild(p) { minor = Some(num(p, "мінор")?); } }
        if let Some(p) = parts.get(2) {
            if !wild(p) {
                if minor.is_none() { return Err(format!("вимога `{}`: патч без мінору", whole)); }
                patch = Some(num(p, "патч")?);
            }
        }
        if pre.is_some() && patch.is_none() { return Err(format!("вимога `{}`: пре-реліз потребує повної версії", whole)); }
        Ok(Comparator { op, major, minor, patch, pre })
    }

    fn lower(&self) -> Version {
        Version { major: self.major, minor: self.minor.unwrap_or(0), patch: self.patch.unwrap_or(0), pre: self.pre.clone() }
    }

    fn matches(&self, v: &Version) -> bool {
        let lo = self.lower();
        match self.op {
            Op::Exact => {
                if v.major != self.major { return false; }
                if let Some(m) = self.minor { if v.minor != m { return false; } } else { return true; }
                if let Some(p) = self.patch { if v.patch != p { return false; } } else { return true; }
                v.pre == self.pre
            }
            Op::Greater => match (self.minor, self.patch) {
                (_, Some(_)) => *v > lo,
                (Some(m), None) => *v >= ver(self.major, m + 1, 0),
                (None, None) => *v >= ver(self.major + 1, 0, 0),
            },
            Op::GreaterEq => *v >= lo,
            Op::Less => *v < lo,
            Op::LessEq => match (self.minor, self.patch) {
                (_, Some(_)) => *v <= lo,
                (Some(m), None) => *v < ver(self.major, m + 1, 0),
                (None, None) => *v < ver(self.major + 1, 0, 0),
            },
            Op::Tilde => {
                let hi = match self.minor { Some(m) => ver(self.major, m + 1, 0), None => ver(self.major + 1, 0, 0) };
                *v >= lo && *v < hi
            }
            Op::Caret => {
                let hi = if self.major > 0 { ver(self.major + 1, 0, 0) }
                    else {
                        match (self.minor, self.patch) {
                            (None, _) => ver(1, 0, 0),
                            (Some(m), None) => ver(0, m + 1, 0),
                            (Some(m), Some(p)) => if m > 0 { ver(0, m + 1, 0) } else { ver(0, 0, p + 1) },
                        }
                    };
                *v >= lo && *v < hi
            }
        }
    }
}

impl Req {
    pub fn parse(s: &str) -> Result<Req, String> {
        let t = s.trim();
        if t.is_empty() { return Err("порожня вимога до версії".to_string()); }
        if t == "*" { return Ok(Req { comps: vec![], text: "*".to_string() }); }
        let mut comps = Vec::new();
        for part in t.split(',') { comps.push(Comparator::parse(part, t)?); }
        // Нормалізований запис без пробілів: так вимога безпечно живе в індексі й lock-файлі.
        let text = t.split(',').map(|p| p.split_whitespace().collect::<String>()).collect::<Vec<_>>().join(",");
        Ok(Req { comps, text })
    }

    pub fn matches(&self, v: &Version) -> bool {
        if !self.comps.iter().all(|c| c.matches(v)) { return false; }
        if v.pre.is_some() {
            // Пре-реліз підходить, лише якщо вимога сама згадує пре-реліз тієї ж x.y.z.
            return self.comps.iter().any(|c| c.pre.is_some() && c.major == v.major
                && c.minor == Some(v.minor) && c.patch == Some(v.patch));
        }
        true
    }
}

impl std::fmt::Display for Req {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, "{}", self.text) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version { Version::parse(s).unwrap() }
    fn ok(req: &str, ver: &str) -> bool { Req::parse(req).unwrap().matches(&v(ver)) }

    #[test]
    fn versions_parse_print_and_reject_garbage() {
        assert_eq!(v("1.2.3").to_string(), "1.2.3");
        assert_eq!(v("1.0.0-rc.1").to_string(), "1.0.0-rc.1");
        for bad in ["1.2", "1.2.3.4", "a.b.c", "01.2.3", "1.2.3+build", "1.2.3-", "1.2.-1", "", "1..3"] {
            assert!(Version::parse(bad).is_err(), "{bad} має бути відхилено");
        }
    }

    #[test]
    fn ordering_follows_semver_including_prereleases() {
        let order = ["0.9.9", "1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.beta", "1.0.0-beta", "1.0.0-beta.2", "1.0.0-beta.11", "1.0.0-rc.1", "1.0.0", "1.0.1", "1.1.0", "2.0.0"];
        for w in order.windows(2) { assert!(v(w[0]) < v(w[1]), "{} < {}", w[0], w[1]); }
        assert!(v("1.10.0") > v("1.9.0"), "порівняння числове, не лексикографічне");
    }

    #[test]
    fn caret_follows_cargo_rules() {
        assert!(ok("^1.2.3", "1.2.3") && ok("^1.2.3", "1.9.0") && !ok("^1.2.3", "2.0.0") && !ok("^1.2.3", "1.2.2"));
        assert!(ok("1.2", "1.9.9") && !ok("1.2", "2.0.0"), "голе число = caret");
        assert!(ok("^0.2.3", "0.2.9") && !ok("^0.2.3", "0.3.0"));
        assert!(ok("^0.0.3", "0.0.3") && !ok("^0.0.3", "0.0.4"));
        assert!(ok("^0", "0.9.9") && !ok("^0", "1.0.0"));
        assert!(ok("^0.0", "0.0.9") && !ok("^0.0", "0.1.0"));
    }

    #[test]
    fn tilde_exact_and_comparison_operators() {
        assert!(ok("~1.2.3", "1.2.9") && !ok("~1.2.3", "1.3.0"));
        assert!(ok("~1", "1.9.0") && !ok("~1", "2.0.0"));
        assert!(ok("=1.2.3", "1.2.3") && !ok("=1.2.3", "1.2.4"));
        assert!(ok("=1.2", "1.2.7") && !ok("=1.2", "1.3.0"));
        assert!(ok(">=1.0.0", "3.0.0") && !ok(">=1.0.0", "0.9.0"));
        assert!(ok(">1.2.3", "1.2.4") && !ok(">1.2.3", "1.2.3"));
        assert!(ok(">1", "2.0.0") && !ok(">1", "1.9.0"));
        assert!(ok("<2.0.0", "1.9.9") && !ok("<2.0.0", "2.0.0"));
        assert!(ok("<=1.2", "1.2.9") && !ok("<=1.2", "1.3.0"));
        assert!(ok("*", "5.4.3") && ok("1.*", "1.7.0") && !ok("1.*", "2.0.0"));
    }

    #[test]
    fn comma_lists_require_every_comparator() {
        assert!(ok(">=1.2, <1.5", "1.4.0") && !ok(">=1.2, <1.5", "1.5.0") && !ok(">=1.2, <1.5", "1.1.0"));
        assert_eq!(Req::parse(">=1.2,  <1.5").unwrap().to_string(), ">=1.2,<1.5", "нормалізація без пробілів");
    }

    #[test]
    fn prereleases_only_match_when_explicitly_asked_for() {
        assert!(!ok("^1.0.0", "1.1.0-beta"), "пре-реліз не підтягується звичайною вимогою");
        assert!(!ok("*", "1.0.0-beta"));
        assert!(ok("^1.0.0-beta", "1.0.0-beta.2") || ok("^1.0.0-beta", "1.0.0-beta"));
        assert!(ok("^1.0.0-beta", "1.0.0"), "стабільний теж підходить");
        assert!(!ok("^1.0.0-beta", "1.1.0-alpha"), "інший x.y.z — не підходить");
    }

    #[test]
    fn bad_requirements_are_errors() {
        for bad in ["", ">=", "1.2.3.4", "^a", "1.x.3", "1.2.3-", "~", ">=1,,2"] {
            assert!(Req::parse(bad).is_err(), "`{bad}` має бути відхилено");
        }
    }
}
