//! `oberih build` — один самодостатній виконуваний файл.
//!
//! Файл = копія самого `oberih` + «вантаж» у кінці: вихідні тексти програми й усіх її імпортів
//! (разом із файлами залежностей), розв'язані шляхи пакетів і прапорці пісочниці, «запечені» при збірці.
//! Формат хвоста: `[вантаж][u64 LE довжина вантажу][8 байт магії]`. При старті `oberih` дивиться
//! у власний хвіст: є магія — запускає вбудовану програму, інакше працює як звичайний CLI.
//! Читання вихідників іде через цей модуль (`read_source`), тож у режимі збірки імпорти беруться
//! з вантажу, а не з диска. Інтерпретатор і JIT — ті самі, що в `oberih run`.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAGIC: &[u8; 8] = b"OBERIHB1";

pub struct Bundle {
    /// Шлях точки входу (нормалізований, як ключ у `files`).
    pub entry: String,
    /// Прапорці пісочниці, запечені при збірці (`--sandbox`, `--allow-net=…`, …).
    pub flags: Vec<String>,
    /// Ім'я залежності → корінь пакета (для `import "пакет/файл.obh"`).
    pub packages: HashMap<String, PathBuf>,
    /// Нормалізований шлях → текст.
    pub files: HashMap<String, String>,
}

static BUNDLE: OnceLock<Bundle> = OnceLock::new();
static RECORD: Mutex<Option<Vec<(String, String)>>> = Mutex::new(None);

/// Лексична нормалізація (`a/./b/../c` → `a/c`) — однакова при збірці й виконанні, не залежить від диска.
pub fn norm(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() { out.push(".."); }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn key(p: &Path) -> String { norm(p).to_string_lossy().replace('\\', "/") }

pub fn active() -> bool { BUNDLE.get().is_some() }
pub fn get() -> Option<&'static Bundle> { BUNDLE.get() }
pub fn install(b: Bundle) { let _ = BUNDLE.set(b); }

/// Читає вихідний файл: з вантажу (режим збірки) або з диска; при записі збірки запам'ятовує прочитане.
pub fn read_source(path: &Path) -> std::io::Result<String> {
    if let Some(b) = BUNDLE.get() {
        return b.files.get(&key(path)).cloned().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "файла немає у складі виконуваного файлу")
        });
    }
    let s = std::fs::read_to_string(path)?;
    if let Ok(mut g) = RECORD.lock() {
        if let Some(v) = g.as_mut() { v.push((key(path), s.clone())); }
    }
    Ok(s)
}

pub fn exists(path: &Path) -> bool {
    match BUNDLE.get() { Some(b) => b.files.contains_key(&key(path)), None => path.exists() }
}

/// Канонічний шлях для виявлення циклічних імпортів.
pub fn canonical(path: &Path) -> PathBuf {
    if active() { norm(path) } else { path.canonicalize().unwrap_or_else(|_| path.to_path_buf()) }
}

pub fn start_recording() { if let Ok(mut g) = RECORD.lock() { *g = Some(Vec::new()); } }
pub fn take_recording() -> Vec<(String, String)> {
    RECORD.lock().ok().and_then(|mut g| g.take()).unwrap_or_default()
}

// ── серіалізація ─────────────────────────────────────────────────────────────

fn put(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

pub fn encode(b: &Bundle) -> Vec<u8> {
    let mut o = Vec::new();
    put(&mut o, &b.entry);
    o.extend_from_slice(&(b.flags.len() as u32).to_le_bytes());
    for f in &b.flags { put(&mut o, f); }
    let mut pk: Vec<_> = b.packages.iter().collect();
    pk.sort();
    o.extend_from_slice(&(pk.len() as u32).to_le_bytes());
    for (n, p) in pk { put(&mut o, n); put(&mut o, &p.to_string_lossy()); }
    let mut fs: Vec<_> = b.files.iter().collect();
    fs.sort();
    o.extend_from_slice(&(fs.len() as u32).to_le_bytes());
    for (n, t) in fs { put(&mut o, n); put(&mut o, t); }
    o
}

struct Rd<'a> { d: &'a [u8], i: usize }
impl<'a> Rd<'a> {
    fn u32(&mut self) -> Option<usize> {
        let s = self.d.get(self.i..self.i + 4)?;
        self.i += 4;
        Some(u32::from_le_bytes(s.try_into().ok()?) as usize)
    }
    fn s(&mut self) -> Option<String> {
        let n = self.u32()?;
        let s = self.d.get(self.i..self.i.checked_add(n)?)?;
        self.i += n;
        String::from_utf8(s.to_vec()).ok()
    }
}

pub fn decode(d: &[u8]) -> Option<Bundle> {
    let mut r = Rd { d, i: 0 };
    let entry = r.s()?;
    let n = r.u32()?;
    let mut flags = Vec::new();
    for _ in 0..n { flags.push(r.s()?); }
    let n = r.u32()?;
    let mut packages = HashMap::new();
    for _ in 0..n { let k = r.s()?; let v = r.s()?; packages.insert(k, PathBuf::from(v)); }
    let n = r.u32()?;
    let mut files = HashMap::new();
    for _ in 0..n { let k = r.s()?; let v = r.s()?; files.insert(k, v); }
    Some(Bundle { entry, flags, packages, files })
}

/// Вантаж, дописаний у кінець власного виконуваного файлу (якщо є).
pub fn embedded() -> Option<Bundle> {
    let exe = std::env::current_exe().ok()?;
    let mut f = std::fs::File::open(exe).ok()?;
    let len = f.metadata().ok()?.len();
    if len < 16 { return None; }
    f.seek(SeekFrom::Start(len - 16)).ok()?;
    let mut tail = [0u8; 16];
    f.read_exact(&mut tail).ok()?;
    if &tail[8..] != MAGIC { return None; }
    let n = u64::from_le_bytes(tail[..8].try_into().ok()?);
    if n == 0 || n > len - 16 { return None; }
    f.seek(SeekFrom::Start(len - 16 - n)).ok()?;
    let mut buf = vec![0u8; n as usize];
    f.read_exact(&mut buf).ok()?;
    decode(&buf)
}

/// Записує `out` = копія поточного `oberih` + вантаж.
pub fn write_exe(out: &Path, b: &Bundle) -> Result<u64, String> {
    let me = std::env::current_exe().map_err(|e| format!("не знайдено власний файл: {}", e))?;
    let mut bytes = std::fs::read(&me).map_err(|e| format!("не вдалось прочитати {}: {}", me.display(), e))?;
    let payload = encode(b);
    bytes.extend_from_slice(&payload);
    bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    bytes.extend_from_slice(MAGIC);
    let tmp = out.with_extension("oberih-build.tmp");
    std::fs::write(&tmp, &bytes).map_err(|e| format!("не вдалось записати {}: {}", tmp.display(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::rename(&tmp, out).map_err(|e| { let _ = std::fs::remove_file(&tmp); format!("не вдалось записати {}: {}", out.display(), e) })?;
    Ok(bytes.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip() {
        let mut files = HashMap::new();
        files.insert("a/b.obh".to_string(), "fn main() { println(\"привіт\") }".to_string());
        let mut packages = HashMap::new();
        packages.insert("p".to_string(), PathBuf::from("/x/p"));
        let b = Bundle { entry: "a/b.obh".into(), flags: vec!["--sandbox".into()], packages, files };
        let d = decode(&encode(&b)).unwrap();
        assert_eq!(d.entry, "a/b.obh");
        assert_eq!(d.flags, vec!["--sandbox"]);
        assert_eq!(d.packages["p"], PathBuf::from("/x/p"));
        assert!(d.files["a/b.obh"].contains("привіт"));
        assert!(decode(&encode(&b)[..10]).is_none());
    }

    #[test]
    fn lexical_normalization() {
        assert_eq!(norm(Path::new("a/./b/../c.obh")), PathBuf::from("a/c.obh"));
        assert_eq!(norm(Path::new("../x.obh")), PathBuf::from("../x.obh"));
    }
}
