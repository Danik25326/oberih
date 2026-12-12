//! Підписи пакетів реєстру (Ed25519, крейт `ring` — уже в дереві залежностей через rustls).
//!
//! Навіщо, якщо є sha256 і HTTPS: хеш у `oberih.lock` захищає від підміни ПІСЛЯ першого
//! встановлення, а HTTPS — від підслуховування дорогою, але обидва довіряють самому сервері/репозиторію
//! реєстру. Підпис прив'язує архів до ключа ВИДАВЦЯ: той, хто зламав хостинг реєстру (або дзеркало),
//! але не має ключа, не може випустити пакет, який споживач із `trusted-keys` прийме.
//!
//! Що підписується: `oberih-pkg-v1\n<ім'я>\n<версія>\n<sha256 архіву>\n` — тобто ім'я, версія й
//! вміст разом (архів не можна видати за іншу версію чи інший пакет).
//! Файл підпису `<архів>.sig`: рядки `ed25519 <публічний ключ hex> <підпис hex>` (кілька підписантів —
//! кілька рядків). Споживач приймає пакет, якщо хоч один рядок має ключ зі `trusted-keys` і
//! дійсний підпис.

use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};

use crate::stdlib_crypto::{hex_decode, hex_encode};

pub const KEY_PREFIX: &str = "ed25519:";
const SECRET_HEADER: &str = "oberih-secret-key v1";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PublicKey(pub [u8; 32]);

impl PublicKey {
    /// `ed25519:<64 hex>`
    pub fn parse(s: &str) -> Result<PublicKey, String> {
        let h = s.trim().strip_prefix(KEY_PREFIX).ok_or_else(|| format!("публічний ключ `{}` має починатися з `{}`", s.trim(), KEY_PREFIX))?;
        Self::from_hex(h)
    }
    fn from_hex(h: &str) -> Result<PublicKey, String> {
        let b = hex_decode(h).map_err(|_| format!("ключ `{}`: очікується hex", h))?;
        let arr: [u8; 32] = b.try_into().map_err(|_| "публічний ключ Ed25519 має 32 байти (64 hex-символи)".to_string())?;
        Ok(PublicKey(arr))
    }
    pub fn hex(&self) -> String { hex_encode(&self.0) }
}

impl std::fmt::Display for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{}{}", KEY_PREFIX, self.hex()) }
}

/// Список ключів через кому/пробіли/крапку з комою (значення `trusted-keys` і OBERIH_TRUSTED_KEYS).
pub fn parse_key_list(s: &str) -> Result<Vec<PublicKey>, String> {
    let mut out = Vec::new();
    for part in s.split(|c: char| c == ',' || c == ';' || c.is_whitespace()).filter(|p| !p.is_empty()) {
        let k = PublicKey::parse(part)?;
        if !out.contains(&k) { out.push(k); }
    }
    Ok(out)
}

/// Байти, що підписуються.
pub fn message(name: &str, vers: &str, cksum: &str) -> Vec<u8> {
    format!("oberih-pkg-v1\n{}\n{}\n{}\n", name, vers, cksum).into_bytes()
}

pub struct Signer { pair: Ed25519KeyPair }

impl Signer {
    pub fn public(&self) -> PublicKey {
        let mut a = [0u8; 32];
        a.copy_from_slice(self.pair.public_key().as_ref());
        PublicKey(a)
    }
    /// Рядок для `.sig`.
    pub fn sign_line(&self, msg: &[u8]) -> String {
        format!("ed25519 {} {}", self.public().hex(), hex_encode(self.pair.sign(msg).as_ref()))
    }
}

/// Генерує нову пару; повертає текст секретного файлу й публічний ключ.
pub fn generate() -> Result<(String, PublicKey), String> {
    let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|_| "ОС не дала випадкових байтів".to_string())?;
    let signer = Signer { pair: Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|e| format!("{e}"))? };
    Ok((format!("{}\n{}\n", SECRET_HEADER, hex_encode(doc.as_ref())), signer.public()))
}

pub fn parse_secret(text: &str) -> Result<Signer, String> {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next() != Some(SECRET_HEADER) { return Err("це не секретний ключ oberih (очікується заголовок `oberih-secret-key v1`)".to_string()); }
    let h = lines.next().ok_or("у файлі ключа немає даних")?;
    let der = hex_decode(h).map_err(|_| "пошкоджений файл ключа")?;
    Ed25519KeyPair::from_pkcs8(&der).map(|pair| Signer { pair }).map_err(|_| "пошкоджений файл ключа (не PKCS#8 Ed25519)".to_string())
}

pub fn load_secret(path: &std::path::Path) -> Result<Signer, String> {
    let t = std::fs::read_to_string(path).map_err(|e| format!("секретний ключ {}: {}", path.display(), e))?;
    parse_secret(&t)
}

/// Записує секретний ключ; існуючий файл НЕ перезаписується; на Unix права 0600.
pub fn write_secret(path: &std::path::Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = path.parent() { if !parent.as_os_str().is_empty() { std::fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?; } }
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; o.mode(0o600); }
    let mut f = o.open(path).map_err(|e| format!("{}: {} (наявний ключ не перезаписується)", path.display(), e))?;
    f.write_all(text.as_bytes()).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SigLine { pub key: PublicKey, pub sig: Vec<u8> }

pub fn parse_sig_file(text: &str) -> Result<Vec<SigLine>, String> {
    let mut out = Vec::new();
    for (i, l) in text.lines().enumerate() {
        let l = l.trim();
        if l.is_empty() || l.starts_with('#') { continue; }
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() != 3 || f[0] != "ed25519" { return Err(format!("рядок {} файлу підпису: очікується `ed25519 <ключ> <підпис>`", i + 1)); }
        let key = PublicKey::from_hex(f[1])?;
        let sig = hex_decode(f[2]).map_err(|_| format!("рядок {}: підпис не hex", i + 1))?;
        if sig.len() != 64 { return Err(format!("рядок {}: підпис Ed25519 має 64 байти", i + 1)); }
        out.push(SigLine { key, sig });
    }
    Ok(out)
}

pub fn verify(key: &PublicKey, msg: &[u8], sig: &[u8]) -> bool {
    UnparsedPublicKey::new(&ED25519, &key.0).verify(msg, sig).is_ok()
}

/// Ключ зі списку довірених, чий підпис над `msg` дійсний (None — жоден).
pub fn trusted_signer<'a>(lines: &[SigLine], trusted: &'a [PublicKey], msg: &[u8]) -> Option<&'a PublicKey> {
    trusted.iter().find(|t| lines.iter().any(|l| &l.key == *t && verify(&l.key, msg, &l.sig)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc8032_test_vector_1_verifies() {
        // RFC 8032 §7.1, TEST 1 (порожнє повідомлення): незалежна перевірка, що перевірка підписів справжня.
        let pk = PublicKey::from_hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a").unwrap();
        let sig = hex_decode("e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b").unwrap();
        assert!(verify(&pk, b"", &sig));
        assert!(!verify(&pk, b"x", &sig));
    }

    #[test]
    fn sign_and_verify_roundtrip_through_key_file() {
        let (text, public) = generate().unwrap();
        let s = parse_secret(&text).unwrap();
        assert_eq!(s.public(), public);
        let msg = message("util", "1.0.0", &"ab".repeat(32));
        let line = s.sign_line(&msg);
        let lines = parse_sig_file(&format!("# коментар\n{}\n", line)).unwrap();
        assert_eq!(trusted_signer(&lines, &[public.clone()], &msg), Some(&public));
        // інше повідомлення (версія/ім'я/хеш) — підпис недійсний
        assert!(trusted_signer(&lines, &[public.clone()], &message("util", "1.0.1", &"ab".repeat(32))).is_none());
        assert!(trusted_signer(&lines, &[public.clone()], &message("util2", "1.0.0", &"ab".repeat(32))).is_none());
        assert!(trusted_signer(&lines, &[public.clone()], &message("util", "1.0.0", &"cd".repeat(32))).is_none());
        // чужий ключ не довірений, навіть із дійсним підписом
        let (_, other) = generate().unwrap();
        assert!(trusted_signer(&lines, &[other], &msg).is_none());
    }

    #[test]
    fn key_lists_and_files_reject_garbage() {
        let (_, k) = generate().unwrap();
        assert_eq!(parse_key_list(&format!("{k}, {k}  {k}")).unwrap(), vec![k.clone()]);
        assert!(parse_key_list("ed25519:zz").is_err());
        assert!(parse_key_list("rsa:abcd").is_err());
        assert!(parse_key_list("ed25519:abcd").is_err(), "довжина");
        assert!(parse_sig_file("ed25519 abcd").is_err());
        assert!(parse_secret("hello").is_err());
        assert!(parse_secret("oberih-secret-key v1\n00ff\n").is_err());
    }

    #[test]
    fn secret_file_is_not_overwritten_and_is_private() {
        let d = std::env::temp_dir().join(format!("oberih_sign_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = d.join("k").join("a.key");
        let (t, _) = generate().unwrap();
        write_secret(&p, &t).unwrap();
        assert!(write_secret(&p, &t).is_err());
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600); }
        assert!(load_secret(&p).is_ok());
    }
}
