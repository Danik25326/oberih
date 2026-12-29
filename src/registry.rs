//! Реєстр пакетів: статичний індекс + архіви, без серверного коду.
//!
//! Реєстр — це ДЕРЕВО ФАЙЛІВ. Його можна тримати в git-репозиторії й віддавати як статику
//! (GitHub Pages/raw, будь-який HTTPS-хостинг чи просто тека на диску):
//!
//! ```text
//! <корінь>/index/<ab>/<ім'я>.txt              рядок на версію: `версія sha256 ok|yanked [dep@вимога;...]`
//! <корінь>/packages/<ім'я>/<ім'я>-<версія>.obhpkg   текстовий архів пакета
//! <корінь>/packages.txt                       каталог для `search`: `ім'я<TAB>остання<TAB>опис`
//! ```
//!
//! Чому так: нічого не треба хостити й доглядати (немає сервісу, облікових записів, токенів);
//! історія й автори публікацій — це історія git; публікація — звичайний pull request.
//!
//! Безпека (чесно про межі):
//!   * **цілісність**: sha256 архіву з індексу перевіряється при кожному завантаженні й
//!     записується в `oberih.lock`; архів з іншим вмістом — помилка, навіть якщо URL той самий;
//!     версії незмінні (повторна публікація тієї ж версії відхиляється);
//!   * **автентичність** дає лише канал: для віддаленого реєстру обов'язковий HTTPS (http — тільки
//!     localhost), а довіра до індексу = довіра до репозиторію, що його віддає. Підписів пакетів
//!     немає: ключі й їх розповсюдження — окрема проблема;
//!   * **розпакування**: шляхи в архіві перевіряються (без `..`, абсолютних, дублікатів), файли
//!     створюються лише через `create_new`, ліміти розміру/кількості; пакет — лише текст UTF-8;
//!   * пакет НЕ запускається під час встановлення (немає install-скриптів). Код пакета виконується
//!     тільки коли ваша програма його імпортує — запускайте недовірене під `--sandbox`.
#![allow(dead_code)] // клієнтські операції реєстру

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::manifest::{DepSource, Manifest};
use crate::semver::{Req, Version};
use crate::signing::{self, PublicKey, Signer};
use crate::stdlib_crypto::{hex_encode, sha256};

const ARCHIVE_MAGIC: &str = "OBHPKG 1";
const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILES: usize = 2000;
const MAX_REMOTE_BYTES: usize = 16 * 1024 * 1024;

pub type RResult<T> = Result<T, String>;

// ------------------------------------------------------------------------- імена

/// Ім'я пакета в реєстрі: нижній регістр, цифри, `_` і `-`; починається з літери; до 64 символів.
/// Суворіше, ніж для `path`/`git`-залежностей: ім'я стає компонентом шляху на ВСІХ ОС, а регістр
/// не розрізняється на Windows/macOS (`Util` і `util` були б одним каталогом).
pub fn valid_package_name(n: &str) -> bool {
    let mut cs = n.chars();
    matches!(cs.next(), Some(c) if c.is_ascii_lowercase())
        && n.len() <= 64
        && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
        && !n.ends_with('-') && !n.ends_with('_')
}

/// Компонент шляху всередині пакета.
fn valid_path_component(c: &str) -> bool {
    // Без крапки на початку: архів не може створити `.git`, `.oberih`, `.cksum` тощо.
    !c.is_empty() && !c.starts_with('.') && c.len() <= 128
        && c.chars().all(|ch| ch.is_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        && !c.ends_with('.') // Windows мовчки відкидає кінцеві крапки
}

fn valid_rel_path(p: &str) -> bool {
    !p.is_empty() && p.len() <= 512 && p.split('/').all(valid_path_component)
}

// ------------------------------------------------------------------------- розташування

pub fn index_path(name: &str) -> String {
    let shard: String = name.chars().take(2).collect();
    format!("index/{}/{}.txt", shard, name)
}

pub fn archive_path(name: &str, v: &Version) -> String {
    format!("packages/{}/{}-{}.obhpkg", name, name, v)
}

/// Підпис(и) видавця поруч з архівом.
pub fn sig_path(name: &str, v: &Version) -> String { format!("{}.sig", archive_path(name, v)) }

/// Файл відкликаних ключів у корені реєстру: рядки `ed25519:… [# причина]`.
pub const REVOKED_FILE: &str = "revoked-keys.txt";

/// Скільки жити кешу списку відкликаних ключів у проєкті, перш ніж спробувати оновити.
const REVOKED_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Власники пакета (ключі, яким дозволено публікувати нові версії).
pub fn owners_path(name: &str) -> String { format!("owners/{}.txt", name) }

pub const CATALOG: &str = "packages.txt";

// ------------------------------------------------------------------------- доступ до реєстру

#[derive(Debug, Clone, PartialEq)]
pub enum Registry {
    Dir(PathBuf),
    Http(String),
}

impl Registry {
    /// `https://хост/шлях`, `http://localhost:порт`, `file:///шлях` або просто шлях до теки.
    /// Відносні шляхи рахуються від `base` (тека `oberih.toml`).
    pub fn parse(spec: &str, base: &Path) -> RResult<Registry> {
        let spec = spec.trim();
        if spec.is_empty() { return Err("порожня адреса реєстру".to_string()); }
        if spec.chars().any(|c| c.is_control()) { return Err("адреса реєстру містить керувальні символи".to_string()); }
        if let Some(rest) = spec.strip_prefix("file://") {
            return Ok(Registry::Dir(PathBuf::from(rest)));
        }
        if spec.starts_with("https://") { return Ok(Registry::Http(spec.trim_end_matches('/').to_string())); }
        if let Some(rest) = spec.strip_prefix("http://") {
            let host = rest.split(['/', ':']).next().unwrap_or("");
            if matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
                return Ok(Registry::Http(spec.trim_end_matches('/').to_string()));
            }
            return Err(format!("реєстр `{}`: незашифрований http дозволено лише для localhost — використайте https", spec));
        }
        let p = PathBuf::from(spec);
        Ok(Registry::Dir(if p.is_absolute() { p } else { base.join(p) }))
    }

    /// Читає файл реєстру. `Ok(None)` — файлу немає (404 / NotFound).
    fn read(&self, rel: &str) -> RResult<Option<String>> {
        debug_assert!(rel.split('/').all(|c| c != ".."));
        match self {
            Registry::Dir(root) => match std::fs::read(root.join(rel)) {
                Ok(b) => {
                    if b.len() > MAX_REMOTE_BYTES { return Err(format!("{}: файл завеликий", rel)); }
                    String::from_utf8(b).map(Some).map_err(|_| format!("{}: не UTF-8", rel))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(format!("{}: {}", root.join(rel).display(), e)),
            },
            Registry::Http(base) => {
                let url = format!("{}/{}", base, rel);
                let resp = crate::http_client::http_request("GET", &url, None, 30)
                    .map_err(|e| format!("реєстр: {} — {}", url, e))?;
                match resp.status {
                    200 => {
                        if resp.body.len() > MAX_REMOTE_BYTES { return Err(format!("{}: відповідь завелика", url)); }
                        Ok(Some(resp.body))
                    }
                    404 => Ok(None),
                    s => Err(format!("реєстр: {} відповів {}", url, s)),
                }
            }
        }
    }

    pub fn describe(&self) -> String {
        match self { Registry::Dir(p) => p.display().to_string(), Registry::Http(u) => u.clone() }
    }
}

/// Який реєстр використовувати: прапорець > `OBERIH_REGISTRY` > `[registry] url` маніфесту.
pub fn registry_spec(manifest: Option<&Manifest>, flag: Option<&str>) -> Option<String> {
    if let Some(f) = flag { return Some(f.to_string()); }
    if let Ok(e) = std::env::var("OBERIH_REGISTRY") { if !e.trim().is_empty() { return Some(e); } }
    manifest.and_then(|m| m.registry.clone())
}

// ------------------------------------------------------------------------- індекс

#[derive(Debug, Clone, PartialEq)]
pub struct IndexEntry {
    pub vers:   Version,
    pub cksum:  String,
    pub yanked: bool,
    /// (ім'я, вимога до версії)
    pub deps:   Vec<(String, String)>,
}

fn valid_cksum(s: &str) -> bool { s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) }

pub fn format_deps(deps: &[(String, String)]) -> String {
    deps.iter().map(|(n, r)| format!("{}@{}", n, r)).collect::<Vec<_>>().join(";")
}

pub fn parse_deps(s: &str) -> RResult<Vec<(String, String)>> {
    let mut out = Vec::new();
    for item in s.split(';').filter(|x| !x.is_empty()) {
        let (n, r) = item.split_once('@').ok_or_else(|| format!("залежність `{}`: очікується ім'я@вимога", item))?;
        if !valid_package_name(n) { return Err(format!("залежність `{}`: недопустиме ім'я", n)); }
        Req::parse(r)?;
        out.push((n.to_string(), r.to_string()));
    }
    Ok(out)
}

pub fn parse_index(text: &str) -> RResult<Vec<IndexEntry>> {
    let mut out: Vec<IndexEntry> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let f: Vec<&str> = line.split_whitespace().collect();
        let ctx = |m: String| format!("індекс, рядок {}: {}", i + 1, m);
        if f.len() < 3 || f.len() > 4 { return Err(ctx("очікується `версія sha256 ok|yanked [залежності]`".into())); }
        let vers = Version::parse(f[0]).map_err(&ctx)?;
        if !valid_cksum(f[1]) { return Err(ctx("sha256 має бути 64 малими hex-символами".into())); }
        let yanked = match f[2] { "ok" => false, "yanked" => true, o => return Err(ctx(format!("статус `{}`: очікується ok або yanked", o))) };
        let deps = match f.get(3) { Some(d) => parse_deps(d).map_err(&ctx)?, None => vec![] };
        if out.iter().any(|e| e.vers == vers) { return Err(ctx(format!("версія {} повторюється", vers))); }
        out.push(IndexEntry { vers, cksum: f[1].to_string(), yanked, deps });
    }
    Ok(out)
}

pub fn format_index_line(e: &IndexEntry) -> String {
    let mut s = format!("{} {} {}", e.vers, e.cksum, if e.yanked { "yanked" } else { "ok" });
    if !e.deps.is_empty() { s.push(' '); s.push_str(&format_deps(&e.deps)); }
    s
}

fn fetch_index(reg: &Registry, name: &str) -> RResult<Vec<IndexEntry>> {
    match reg.read(&index_path(name))? {
        Some(t) => parse_index(&t).map_err(|e| format!("пакет '{}': {}", name, e)),
        None => Err(format!("пакет '{}' не знайдено в реєстрі {}", name, reg.describe())),
    }
}

// ------------------------------------------------------------------------- архів

#[derive(Debug)]
pub struct Packed {
    pub text:  String,
    pub files: Vec<(String, usize)>,
}

fn collect_files(dir: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) -> RResult<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir).map_err(|e| format!("{}: {}", dir.display(), e))?
        .filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        // Службове не пакуємо: .git, .oberih (кеш залежностей), артефакти збірки, lock проєкту.
        if name.starts_with('.') || name == "target" || name == "node_modules" || name == "oberih.lock" { continue; }
        let ft = e.file_type().map_err(|e2| format!("{}: {}", name, e2))?;
        let r = if rel.is_empty() { name.clone() } else { format!("{}/{}", rel, name) };
        if ft.is_symlink() { return Err(format!("символічне посилання `{}` не можна пакувати (приберіть його)", r)); }
        if ft.is_dir() { collect_files(&e.path(), &r, out)?; }
        else if ft.is_file() { out.push((r, e.path())); }
    }
    Ok(())
}

/// Пакує проєкт у детермінований текстовий архів: ті самі файли дають ту саму sha256.
pub fn pack(root: &Path) -> RResult<Packed> {
    let mut found = Vec::new();
    collect_files(root, "", &mut found)?;
    found.sort_by(|a, b| a.0.cmp(&b.0));
    if found.len() > MAX_FILES { return Err(format!("забагато файлів ({} > {})", found.len(), MAX_FILES)); }
    if !found.iter().any(|(r, _)| r == crate::manifest::MANIFEST_FILE) {
        return Err(format!("у корені немає {}", crate::manifest::MANIFEST_FILE));
    }
    let mut text = String::from(ARCHIVE_MAGIC);
    text.push('\n');
    let mut files = Vec::new();
    for (rel, path) in found {
        if !valid_rel_path(&rel) {
            return Err(format!("шлях `{}` не підходить для пакета (дозволено літери, цифри, `.`, `_`, `-`)", rel));
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {}", rel, e))?;
        if bytes.len() > MAX_FILE_BYTES { return Err(format!("файл `{}` завеликий ({} Б > {} Б)", rel, bytes.len(), MAX_FILE_BYTES)); }
        let content = String::from_utf8(bytes).map_err(|_| format!("файл `{}` не є текстом UTF-8: пакети містять лише текст", rel))?;
        text.push_str(&format!("FILE {} {}\n", content.len(), rel));
        text.push_str(&content);
        text.push('\n');
        files.push((rel, content.len()));
        if text.len() > MAX_ARCHIVE_BYTES { return Err(format!("архів перевищує {} МБ", MAX_ARCHIVE_BYTES / 1024 / 1024)); }
    }
    Ok(Packed { text, files })
}

/// Розбирає архів у (шлях, вміст), перевіряючи кожен шлях і ліміти. Нічого не пише на диск.
pub fn parse_archive(text: &str) -> RResult<Vec<(String, String)>> {
    if text.len() > MAX_ARCHIVE_BYTES { return Err("архів завеликий".to_string()); }
    let mut rest = text.strip_prefix(ARCHIVE_MAGIC).and_then(|r| r.strip_prefix('\n'))
        .ok_or_else(|| "це не архів Oberih (немає заголовка OBHPKG 1)".to_string())?;
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen = BTreeSet::new();
    while !rest.is_empty() {
        let nl = rest.find('\n').ok_or("архів обірвано в заголовку файлу")?;
        let header = &rest[..nl];
        let mut parts = header.splitn(3, ' ');
        let (tag, len, path) = (parts.next(), parts.next(), parts.next());
        let (Some("FILE"), Some(len), Some(path)) = (tag, len, path) else { return Err(format!("пошкоджений заголовок `{}`", header.chars().take(60).collect::<String>())); };
        let len: usize = len.parse().map_err(|_| format!("`{}`: некоректна довжина", path))?;
        if len > MAX_FILE_BYTES { return Err(format!("`{}`: завеликий файл", path)); }
        if !valid_rel_path(path) { return Err(format!("небезпечний або некоректний шлях в архіві: `{}`", path.escape_debug())); }
        // Регістронезалежна унікальність: на Windows/macOS `A.obh` і `a.obh` — один файл.
        if !seen.insert(path.to_lowercase()) { return Err(format!("дублікат шляху в архіві: `{}`", path)); }
        let body_start = nl + 1;
        let body_end = body_start.checked_add(len).ok_or("переповнення довжини")?;
        if body_end >= rest.len() || !rest.is_char_boundary(body_end) || rest.as_bytes()[body_end] != b'\n' {
            return Err(format!("`{}`: вміст не збігається з оголошеною довжиною", path));
        }
        out.push((path.to_string(), rest[body_start..body_end].to_string()));
        if out.len() > MAX_FILES { return Err("забагато файлів в архіві".to_string()); }
        rest = &rest[body_end + 1..];
    }
    if !out.iter().any(|(p, _)| p == crate::manifest::MANIFEST_FILE) { return Err("в архіві немає oberih.toml".to_string()); }
    Ok(out)
}

/// Розпаковує архів у НОВУ теку `dest` (вона не повинна існувати) і звіряє oberih.toml з
/// очікуваними іменем та версією: індекс не може «видати» один пакет за інший.
pub fn unpack_verified(archive: &str, name: &str, vers: &Version, dest: &Path) -> RResult<()> {
    let files = parse_archive(archive)?;
    let man_text = &files.iter().find(|(p, _)| p == crate::manifest::MANIFEST_FILE).unwrap().1;
    let man = crate::manifest::parse_str(man_text, PathBuf::from(".")).map_err(|e| e.to_string())?;
    if man.name != name || man.version != vers.to_string() {
        return Err(format!("вміст архіву ({} {}) не збігається з індексом ({} {})", man.name, man.version, name, vers));
    }
    if dest.exists() { return Err(format!("{} уже існує", dest.display())); }
    // Не `with_extension`: для `util-1.0.0` воно б замінило ".0" і різні версії ділили б одну тимчасову теку.
    let tmp = dest.with_file_name(format!("{}.partial{}", dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let result = (|| -> RResult<()> {
        std::fs::create_dir_all(&tmp).map_err(|e| format!("{}: {}", tmp.display(), e))?;
        for (rel, content) in &files {
            let target = tmp.join(rel);
            if let Some(parent) = target.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&target)
                .map_err(|e| format!("{}: {}", rel, e))?;
            f.write_all(content.as_bytes()).map_err(|e| format!("{}: {}", rel, e))?;
        }
        std::fs::rename(&tmp, dest).map_err(|e| format!("{}: {}", dest.display(), e))
    })();
    if result.is_err() { let _ = std::fs::remove_dir_all(&tmp); }
    result
}

pub fn archive_checksum(text: &str) -> String { hex_encode(&sha256(text.as_bytes())) }

// ------------------------------------------------------------------------- публікація (локальний реєстр)

#[derive(Debug)]
pub struct Published {
    pub name:   String,
    pub vers:   Version,
    pub cksum:  String,
    pub files:  Vec<(String, usize)>,
    pub bytes:  usize,
    /// Публічний ключ, яким підписано (якщо підписано).
    pub signed_by: Option<String>,
}

fn catalog_line(name: &str, entries: &[IndexEntry], desc: &str) -> Option<String> {
    let latest = entries.iter().filter(|e| !e.yanked && e.vers.pre.is_none()).map(|e| &e.vers).max()
        .or_else(|| entries.iter().filter(|e| !e.yanked).map(|e| &e.vers).max())?;
    let desc: String = desc.chars().filter(|c| !c.is_control()).take(200).collect();
    Some(format!("{}\t{}\t{}", name, latest, desc))
}

fn update_catalog(root: &Path, name: &str, line: Option<String>) -> RResult<()> {
    let path = root.join(CATALOG);
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: BTreeMap<String, String> = old.lines().filter(|l| !l.trim().is_empty())
        .filter_map(|l| l.split('\t').next().map(|n| (n.to_string(), l.to_string()))).collect();
    match line { Some(l) => { lines.insert(name.to_string(), l); } None => { lines.remove(name); } }
    let out: String = lines.values().map(|l| format!("{}\n", l)).collect();
    std::fs::write(&path, out).map_err(|e| format!("{}: {}", path.display(), e))
}

/// Публікує проєкт у ЛОКАЛЬНУ теку реєстру (клон git-репозиторію): пише архів, додає рядок
/// в індекс і оновлює каталог. Далі користувач комітить і пушить — так і виглядає «публікація».
pub fn publish(reg_root: &Path, project: &Path, dry_run: bool) -> RResult<Published> {
    publish_signed(reg_root, project, dry_run, None)
}

fn parse_revoked(text: &str) -> RResult<Vec<PublicKey>> {
    let mut out = Vec::new();
    for l in text.lines() {
        let l = l.split('#').next().unwrap_or("").trim();
        if l.is_empty() { continue; }
        let k = PublicKey::parse(l.split_whitespace().next().unwrap_or(""))?;
        if !out.contains(&k) { out.push(k); }
    }
    Ok(out)
}

fn read_revoked_dir(reg_root: &Path) -> RResult<Vec<PublicKey>> {
    match std::fs::read_to_string(reg_root.join(REVOKED_FILE)) {
        Ok(t) => parse_revoked(&t).map_err(|e| format!("{}: {}", REVOKED_FILE, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(format!("{}: {}", REVOKED_FILE, e)),
    }
}

/// Відкликані ключі: маніфест + OBERIH_REVOKED_KEYS + список реєстру (кешується в проєкті;
/// оновлюється, якщо `refresh`, кеш старший за добу чи його немає). Реєстр опитуємо, лише коли
/// задано `trusted-keys` (інакше підписи не перевіряються й відкликання нічого не змінює).
fn revoked_keys(manifest: &Manifest, reg: &Registry, refresh: bool) -> RResult<Vec<PublicKey>> {
    let mut all = Vec::new();
    for k in &manifest.revoked_keys { all.push(PublicKey::parse(k)?); }
    if let Ok(env) = std::env::var("OBERIH_REVOKED_KEYS") {
        for k in signing::parse_key_list(&env).map_err(|e| format!("OBERIH_REVOKED_KEYS: {}", e))? { if !all.contains(&k) { all.push(k); } }
    }
    let cache = manifest.root.join(".oberih").join("registry").join(REVOKED_FILE);
    let fresh = std::fs::metadata(&cache).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map_or(false, |e| e < REVOKED_TTL);
    let text = if fresh && !refresh {
        std::fs::read_to_string(&cache).unwrap_or_default()
    } else {
        match reg.read(REVOKED_FILE) {
            Ok(t) => {
                let t = t.unwrap_or_default();
                parse_revoked(&t).map_err(|e| format!("{} реєстру {}: {}", REVOKED_FILE, reg.describe(), e))?; // перевірка до кешування
                if let Some(d) = cache.parent() { let _ = std::fs::create_dir_all(d); }
                let _ = std::fs::write(&cache, &t);
                t
            }
            Err(e) => match std::fs::read_to_string(&cache) {
                Ok(old) => { eprintln!("увага: не вдалось оновити список відкликаних ключів ({}); використано збережений", e); old }
                Err(_) => return Err(format!("не вдалось отримати список відкликаних ключів реєстру ({}); без нього перевірка підписів небезпечна", e)),
            },
        }
    };
    for k in parse_revoked(&text).map_err(|e| format!("{}: {}", REVOKED_FILE, e))? { if !all.contains(&k) { all.push(k); } }
    Ok(all)
}

fn read_owners(reg_root: &Path, name: &str) -> RResult<Vec<PublicKey>> {
    let f = reg_root.join(owners_path(name));
    match std::fs::read_to_string(&f) {
        Ok(t) => signing::parse_key_list(&t.lines().filter(|l| !l.trim_start().starts_with('#')).collect::<Vec<_>>().join(" "))
            .map_err(|e| format!("{}: {}", f.display(), e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(format!("{}: {}", f.display(), e)),
    }
}

/// Публікація з необов'язковим підписом. Власність: перша підписана публікація пакета записує свій
/// ключ у `owners/<ім'я>.txt`; далі нові версії приймаються лише від власників і ЛИШЕ підписані.
/// (Файл власників лежить у git реєстру, тож зміна власника — це рев'ю pull request.)
pub fn publish_signed(reg_root: &Path, project: &Path, dry_run: bool, signer: Option<&Signer>) -> RResult<Published> {
    let man = crate::manifest::load(&project.join(crate::manifest::MANIFEST_FILE)).map_err(|e| e.to_string())?;
    if !valid_package_name(&man.name) {
        return Err(format!("ім'я пакета `{}` не підходить для реєстру: малі літери, цифри, `_`, `-`, починається з літери, до 64 символів", man.name));
    }
    let vers = Version::parse(&man.version)?;
    let mut deps = Vec::new();
    for d in &man.dependencies {
        match &d.source {
            DepSource::Registry { req } => {
                if !valid_package_name(&d.name) { return Err(format!("залежність `{}`: недопустиме ім'я для реєстру", d.name)); }
                let r = Req::parse(req).map_err(|e| format!("залежність `{}`: {}", d.name, e))?;
                deps.push((d.name.clone(), r.to_string()));
            }
            _ => return Err(format!("залежність `{}`: опубліковані пакети можуть залежати лише від пакетів реєстру (path/git не відтворюються в інших)", d.name)),
        }
    }
    if !project.join(&man.entry).is_file() && !man.entry.is_empty() {
        // бібліотеки можуть не мати main, але вказаний entry має існувати
        return Err(format!("файл entry `{}` не знайдено", man.entry));
    }
    let packed = pack(project)?;
    let cksum = archive_checksum(&packed.text);

    let idx_file = reg_root.join(index_path(&man.name));
    let existing = match std::fs::read_to_string(&idx_file) {
        Ok(t) => parse_index(&t)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => return Err(format!("{}: {}", idx_file.display(), e)),
    };
    if existing.iter().any(|e| e.vers == vers) {
        return Err(format!("{} {} уже опубліковано: версії незмінні — підніміть версію в oberih.toml", man.name, vers));
    }
    let result = Published { name: man.name.clone(), vers: vers.clone(), cksum: cksum.clone(), files: packed.files.clone(), bytes: packed.text.len(),
        signed_by: signer.map(|s| s.public().to_string()) };
    let owners = read_owners(reg_root, &man.name)?;
    if let Some(s) = signer {
        if read_revoked_dir(reg_root)?.contains(&s.public()) {
            return Err(format!("ключ {} відкликано в цьому реєстрі ({}) — публікувати ним не можна", s.public(), REVOKED_FILE));
        }
    }
    match signer {
        Some(s) if !owners.is_empty() && !owners.contains(&s.public()) => return Err(format!(
            "ключ {} не є власником пакета `{}` (власники: {}); нову версію може випустити лише власник, а додати власника — pull request до {}",
            s.public(), man.name, owners.iter().map(|k| k.to_string()).collect::<Vec<_>>().join(", "), owners_path(&man.name))),
        None if !owners.is_empty() => return Err(format!(
            "пакет `{}` має власників — публікація мусить бути підписана: `oberih publish --key <файл ключа>` (або OBERIH_SIGNING_KEY)", man.name)),
        _ => {}
    }
    if dry_run { return Ok(result); }

    let arch = reg_root.join(archive_path(&man.name, &vers));
    std::fs::create_dir_all(arch.parent().unwrap()).map_err(|e| e.to_string())?;
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&arch)
            .map_err(|e| format!("{}: {} (архів не перезаписується)", arch.display(), e))?;
        f.write_all(packed.text.as_bytes()).map_err(|e| e.to_string())?;
    }
    if let Some(s) = signer {
        let sig = reg_root.join(sig_path(&man.name, &vers));
        std::fs::write(&sig, format!("{}\n", s.sign_line(&signing::message(&man.name, &vers.to_string(), &cksum)))).map_err(|e| format!("{}: {}", sig.display(), e))?;
        if owners.is_empty() {
            let of = reg_root.join(owners_path(&man.name));
            std::fs::create_dir_all(of.parent().unwrap()).map_err(|e| e.to_string())?;
            std::fs::write(&of, format!("# власники пакета {}: ключі, що можуть публікувати нові версії\n{}\n", man.name, s.public())).map_err(|e| format!("{}: {}", of.display(), e))?;
        }
    }
    let entry = IndexEntry { vers, cksum, yanked: false, deps };
    std::fs::create_dir_all(idx_file.parent().unwrap()).map_err(|e| e.to_string())?;
    let mut all = existing;
    all.push(entry.clone());
    let mut text = String::from("# oberih registry index: версія sha256 ok|yanked [залежності]\n");
    for e in &all { text.push_str(&format_index_line(e)); text.push('\n'); }
    std::fs::write(&idx_file, text).map_err(|e| format!("{}: {}", idx_file.display(), e))?;
    update_catalog(reg_root, &man.name, catalog_line(&man.name, &all, man.description.as_deref().unwrap_or("")))?;
    Ok(result)
}

/// Позначає версію відкликаною (yanked): нові розв'язання її не обирають, але вже закріплені
/// в `oberih.lock` проєкти продовжують працювати. `undo` повертає її назад.
pub fn yank(reg_root: &Path, name: &str, vers: &Version, undo: bool) -> RResult<()> {
    let idx_file = reg_root.join(index_path(name));
    let text = std::fs::read_to_string(&idx_file).map_err(|_| format!("пакет '{}' не знайдено в {}", name, reg_root.display()))?;
    let mut entries = parse_index(&text)?;
    let e = entries.iter_mut().find(|e| &e.vers == vers).ok_or_else(|| format!("версії {} {} немає в реєстрі", name, vers))?;
    e.yanked = !undo;
    let mut out = String::from("# oberih registry index: версія sha256 ok|yanked [залежності]\n");
    for e in &entries { out.push_str(&format_index_line(e)); out.push('\n'); }
    std::fs::write(&idx_file, out).map_err(|e| e.to_string())?;
    // опис беремо з наявного каталогу
    let desc = std::fs::read_to_string(reg_root.join(CATALOG)).unwrap_or_default().lines()
        .find(|l| l.split('\t').next() == Some(name)).and_then(|l| l.splitn(3, '\t').nth(2)).unwrap_or("").to_string();
    update_catalog(reg_root, name, catalog_line(name, &entries, &desc))
}

pub fn search(reg: &Registry, query: &str) -> RResult<Vec<(String, String, String)>> {
    let text = reg.read(CATALOG)?.ok_or_else(|| format!("у реєстрі {} немає {}", reg.describe(), CATALOG))?;
    let q = query.to_lowercase();
    Ok(text.lines().filter_map(|l| {
        let mut p = l.splitn(3, '\t');
        let (n, v, d) = (p.next()?, p.next()?, p.next().unwrap_or(""));
        (q.is_empty() || n.to_lowercase().contains(&q) || d.to_lowercase().contains(&q)).then(|| (n.to_string(), v.to_string(), d.to_string()))
    }).collect())
}

/// Остання не відкликана стабільна версія пакета (для `oberih add <ім'я>` без версії).
pub fn latest_version(reg: &Registry, name: &str) -> RResult<Version> {
    let idx = fetch_index(reg, name)?;
    idx.iter().filter(|e| !e.yanked && e.vers.pre.is_none()).map(|e| e.vers.clone()).max()
        .ok_or_else(|| format!("у пакета '{}' немає доступних стабільних версій", name))
}

// ------------------------------------------------------------------------- lock-файл

pub const LOCK_FILE: &str = "oberih.lock";

#[derive(Debug, Clone, PartialEq)]
pub struct LockPkg {
    pub name:  String,
    pub vers:  Version,
    pub cksum: String,
    pub deps:  Vec<(String, String)>,
}

pub fn format_lock(pkgs: &[LockPkg]) -> String {
    let mut sorted: Vec<&LockPkg> = pkgs.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut s = String::from("# oberih.lock — створено автоматично; не редагуйте вручну і комітьте разом з oberih.toml.\n# package <ім'я> <версія> <sha256> [залежності]\n");
    for p in sorted {
        s.push_str(&format!("package {} {} {}", p.name, p.vers, p.cksum));
        if !p.deps.is_empty() { s.push(' '); s.push_str(&format_deps(&p.deps)); }
        s.push('\n');
    }
    s
}

pub fn parse_lock(text: &str) -> RResult<Vec<LockPkg>> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        let f: Vec<&str> = line.split_whitespace().collect();
        let ctx = |m: String| format!("{}, рядок {}: {}", LOCK_FILE, i + 1, m);
        if f.len() < 4 || f.len() > 5 || f[0] != "package" { return Err(ctx("очікується `package ім'я версія sha256 [залежності]`".into())); }
        if !valid_package_name(f[1]) { return Err(ctx(format!("недопустиме ім'я `{}`", f[1]))); }
        if !valid_cksum(f[3]) { return Err(ctx("некоректна sha256".into())); }
        out.push(LockPkg {
            name: f[1].to_string(), vers: Version::parse(f[2]).map_err(&ctx)?, cksum: f[3].to_string(),
            deps: match f.get(4) { Some(d) => parse_deps(d).map_err(&ctx)?, None => vec![] },
        });
    }
    Ok(out)
}

// ------------------------------------------------------------------------- розв'язання

#[derive(Debug, Clone, Copy, Default)]
pub struct ResolveOpts {
    /// Ігнорувати lock і вибрати найновіші версії (`oberih update`).
    pub update: bool,
    /// Не змінювати lock: якщо він застарів — помилка (для CI; `OBERIH_LOCKED=1`).
    pub locked: bool,
}

impl ResolveOpts {
    pub fn from_env() -> Self {
        ResolveOpts { update: false, locked: std::env::var("OBERIH_LOCKED").map_or(false, |v| !v.is_empty() && v != "0") }
    }
}

type Constraints = BTreeMap<String, BTreeMap<String, Req>>;

fn add_constraints(cs: &mut Constraints, requirer: &str, deps: &[(String, String)]) -> RResult<()> {
    for (n, r) in deps {
        cs.entry(n.clone()).or_default().insert(requirer.to_string(), Req::parse(r)?);
    }
    Ok(())
}

fn requirer_id(name: &str, v: &Version) -> String { format!("{}@{}", name, v) }

/// Верхня межа кроків пошуку: захищає від експоненційного вибуху на патологічних графах.
const MAX_SOLVER_STEPS: usize = 200_000;

/// Вибір версій: повний пошук із поверненням (backtracking, DFS).
/// Беремо першу ще не вибрану залежність (за ім'ям — порядок детермінований) і пробуємо кандидатів:
/// спершу версію з lock (навіть відкликану), далі від найновішої до найстарішої. Якщо вибір призводить
/// до глухого кута (жодна версія не задовольняє зібрані вимоги), повертаємось і пробуємо
/// наступного кандидата для попереднього пакета. Тож рішення знаходиться, коли воно існує
/// (у межах MAX_SOLVER_STEPS); інакше — помилка з найглибшим конфліктом і переліком, хто чого вимагає.
fn select_versions(
    reg: &Registry,
    roots: &[(String, Req)],
    locked: &HashMap<String, Version>,
    index: HashMap<String, Vec<IndexEntry>>,
) -> RResult<(BTreeMap<String, IndexEntry>, HashMap<String, Vec<IndexEntry>>)> {
    let mut cs: Constraints = BTreeMap::new();
    for (n, r) in roots { cs.entry(n.clone()).or_default().insert("<проєкт>".to_string(), r.clone()); }
    let mut solver = Solver { reg, locked, index, steps: 0, fail: None };
    match solver.dfs(BTreeMap::new(), cs, 0)? {
        Some(chosen) => Ok((chosen, solver.index)),
        None => Err(solver.fail.map(|(_, m)| m).unwrap_or_else(|| "не вдалось розв'язати залежності".to_string())),
    }
}

struct Solver<'a> {
    reg: &'a Registry,
    locked: &'a HashMap<String, Version>,
    index: HashMap<String, Vec<IndexEntry>>,
    steps: usize,
    /// Найглибший конфлікт (глибина, текст): найінформативніший для користувача.
    fail: Option<(usize, String)>,
}

impl Solver<'_> {
    fn note(&mut self, depth: usize, msg: String) {
        if self.fail.as_ref().map_or(true, |(d, _)| depth > *d) { self.fail = Some((depth, msg)); }
    }

    fn describe(name: &str, reqs: &BTreeMap<String, Req>, entries: &[IndexEntry], extra: &str) -> String {
        let who = reqs.iter().map(|(by, r)| format!("  {} вимагає {}", by, r)).collect::<Vec<_>>().join("\n");
        let have = entries.iter().map(|e| format!("{}{}", e.vers, if e.yanked { " (yanked)" } else { "" })).collect::<Vec<_>>().join(", ");
        format!("не вдалось підібрати версію пакета '{}':\n{}\n{}доступні версії: {}", name, who, extra, have)
    }

    fn dfs(&mut self, chosen: BTreeMap<String, IndexEntry>, cs: Constraints, depth: usize) -> RResult<Option<BTreeMap<String, IndexEntry>>> {
        self.steps += 1;
        if self.steps > MAX_SOLVER_STEPS {
            return Err(format!("розв'язання залежностей перевищило ліміт у {} кроків — граф вимог надто заплутаний; послабте вимоги до версій", MAX_SOLVER_STEPS));
        }
        let Some(name) = cs.keys().find(|n| !chosen.contains_key(*n)).cloned() else { return Ok(Some(chosen)) };
        if !self.index.contains_key(&name) { let e = fetch_index(self.reg, &name)?; self.index.insert(name.clone(), e); }
        let reqs = cs[&name].clone();
        let locked_v = self.locked.get(&name).cloned();
        let mut cands: Vec<IndexEntry> = self.index[&name].iter()
            .filter(|e| reqs.values().all(|r| r.matches(&e.vers)))
            .filter(|e| !e.yanked || locked_v.as_ref() == Some(&e.vers))
            .cloned().collect();
        if cands.is_empty() {
            let m = Self::describe(&name, &reqs, &self.index[&name], "");
            self.note(depth, m);
            return Ok(None);
        }
        // закріплена версія першою, далі найновіші
        cands.sort_by(|a, b| {
            let la = locked_v.as_ref() == Some(&a.vers); let lb = locked_v.as_ref() == Some(&b.vers);
            lb.cmp(&la).then_with(|| b.vers.cmp(&a.vers))
        });
        for cand in cands {
            let mut cs2 = cs.clone();
            add_constraints(&mut cs2, &requirer_id(&name, &cand.vers), &cand.deps)?;
            // Нові вимоги не мають ламати вже вибрані пакети — інакше цей кандидат відпадає.
            let broken = cand.deps.iter().map(|(d, _)| d).find(|d| chosen.get(*d).map_or(false, |c| !cs2[*d].values().all(|r| r.matches(&c.vers))));
            if let Some(dn) = broken {
                let cur = chosen[dn].vers.clone();
                if !self.index.contains_key(dn.as_str()) { let e = fetch_index(self.reg, dn)?; self.index.insert(dn.clone(), e); }
                let m = Self::describe(dn, &cs2[dn], &self.index[dn], &format!("  (вже вибрано {}; {} {} потребує іншої)\n", cur, name, cand.vers));
                self.note(depth, m);
                continue;
            }
            let mut chosen2 = chosen.clone();
            chosen2.insert(name.clone(), cand);
            if let Some(sol) = self.dfs(chosen2, cs2, depth + 1)? { return Ok(Some(sol)); }
        }
        Ok(None)
    }
}

/// Чи узгоджений lock сам із собою й з вимогами проєкту — тоді мережа не потрібна.
fn lock_is_consistent(lock: &[LockPkg], roots: &[(String, Req)]) -> bool {
    let by: HashMap<&str, &LockPkg> = lock.iter().map(|p| (p.name.as_str(), p)).collect();
    let mut reach: BTreeSet<&str> = BTreeSet::new();
    let mut stack: Vec<(&str, Req)> = roots.iter().map(|(n, r)| (n.as_str(), r.clone())).collect();
    while let Some((n, r)) = stack.pop() {
        let Some(p) = by.get(n) else { return false };
        if !r.matches(&p.vers) { return false; }
        if reach.insert(n) {
            for (d, dr) in &p.deps {
                let Ok(req) = Req::parse(dr) else { return false };
                stack.push((d.as_str(), req));
            }
        }
        // повторний візит теж перевіряє вимогу вище (r.matches) — потрібні ВСІ вимоги
    }
    reach.len() == lock.len()
}

/// Завантажує (або бере з кешу) пакет і повертає його теку. Перевіряє sha256.
fn ensure_package(reg: &Registry, project: &Path, name: &str, vers: &Version, cksum: &str, trusted: &[PublicKey]) -> RResult<PathBuf> {
    let dir = project.join(".oberih").join("registry").join(format!("{}-{}", name, vers));
    let marker = dir.join(".cksum");
    let sigfile = dir.join(".sig");
    let msg = signing::message(name, &vers.to_string(), cksum);
    if dir.is_dir() && std::fs::read_to_string(&marker).map(|m| m.trim() == cksum).unwrap_or(false) {
        // Кеш чинний; якщо потрібні підписи — підпис має лежати поруч і бути дійсним (інакше качаємо наново).
        let sig_ok = trusted.is_empty() || std::fs::read_to_string(&sigfile).ok()
            .and_then(|t| signing::parse_sig_file(&t).ok()).map_or(false, |l| signing::trusted_signer(&l, trusted, &msg).is_some());
        if sig_ok { return Ok(dir.canonicalize().unwrap_or(dir)); }
    }
    let text = reg.read(&archive_path(name, vers))?
        .ok_or_else(|| format!("архів {} {} відсутній у реєстрі {}", name, vers, reg.describe()))?;
    let got = archive_checksum(&text);
    if got != cksum {
        return Err(format!(
            "ЦІЛІСНІСТЬ: {} {} має sha256 {}, а очікується {} — архів змінено або підмінено; встановлення скасовано",
            name, vers, got, cksum));
    }
    let mut sig_text = None;
    if !trusted.is_empty() {
        let t = reg.read(&sig_path(name, vers))?.ok_or_else(|| format!(
            "ПІДПИС: {} {} не має підпису, а у [registry] trusted-keys задано довірені ключі ({}) — пакет не встановлено",
            name, vers, trusted.iter().map(|k| k.to_string()).collect::<Vec<_>>().join(", ")))?;
        let lines = signing::parse_sig_file(&t).map_err(|e| format!("ПІДПИС: {} {}: {}", name, vers, e))?;
        if signing::trusted_signer(&lines, trusted, &msg).is_none() {
            return Err(format!(
                "ПІДПИС: {} {} підписано не довіреним ключем або підпис недійсний (підписанти: {}) — пакет не встановлено. \
                 Якщо ключ видавця відкликано, випуск має бути перепідписаний (`oberih resign`) чинним власником",
                name, vers, lines.iter().map(|l| l.key.to_string()).collect::<Vec<_>>().join(", ")));
        }
        sig_text = Some(t);
    }
    if dir.exists() { std::fs::remove_dir_all(&dir).map_err(|e| format!("{}: {}", dir.display(), e))?; }
    std::fs::create_dir_all(dir.parent().unwrap()).map_err(|e| e.to_string())?;
    unpack_verified(&text, name, vers, &dir)?;
    if let Some(t) = sig_text { std::fs::write(&sigfile, t).map_err(|e| e.to_string())?; }
    std::fs::write(&marker, format!("{}\n", cksum)).map_err(|e| e.to_string())?;
    Ok(dir.canonicalize().unwrap_or(dir))
}

/// Довірені ключі: `[registry] trusted-keys` маніфесту плюс OBERIH_TRUSTED_KEYS.
fn trusted_keys(manifest: &Manifest) -> RResult<Vec<PublicKey>> {
    let mut all = Vec::new();
    for k in &manifest.trusted_keys { all.push(PublicKey::parse(k)?); }
    if let Ok(env) = std::env::var("OBERIH_TRUSTED_KEYS") {
        for k in signing::parse_key_list(&env).map_err(|e| format!("OBERIH_TRUSTED_KEYS: {}", e))? { if !all.contains(&k) { all.push(k); } }
    }
    Ok(all)
}

/// Розв'язує всі залежності-з-реєстру маніфесту (разом із транзитивними). Повертає
/// ім'я → тека пакета. Пише/перевіряє `oberih.lock`.
pub fn resolve(manifest: &Manifest, opts: ResolveOpts) -> RResult<BTreeMap<String, PathBuf>> {
    let mut roots: Vec<(String, Req)> = Vec::new();
    for d in &manifest.dependencies {
        if let DepSource::Registry { req } = &d.source {
            if !valid_package_name(&d.name) { return Err(format!("залежність `{}`: недопустиме ім'я пакета реєстру", d.name)); }
            roots.push((d.name.clone(), Req::parse(req).map_err(|e| format!("залежність '{}': {}", d.name, e))?));
        }
    }
    if roots.is_empty() { return Ok(BTreeMap::new()); }

    let spec = registry_spec(Some(manifest), None).ok_or_else(|| format!(
        "є залежності з реєстру ({}), але реєстр не налаштовано: додайте у {} секцію `[registry]` з `url = \"...\"` або задайте OBERIH_REGISTRY",
        roots.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "), crate::manifest::MANIFEST_FILE))?;
    let reg = Registry::parse(&spec, &manifest.root)?;

    let lock_path = manifest.root.join(LOCK_FILE);
    let old_text = std::fs::read_to_string(&lock_path).ok();
    let old_lock = match &old_text { Some(t) if !opts.update => parse_lock(t)?, _ => vec![] };

    // 1) lock узгоджений — жодних запитів до індексу, лише (за потреби) завантаження архівів.
    let new_lock: Vec<LockPkg> = if !old_lock.is_empty() && lock_is_consistent(&old_lock, &roots) {
        old_lock.clone()
    } else {
        if opts.locked {
            return Err(format!("{} відсутній або не відповідає {}, а задано OBERIH_LOCKED — запустіть `oberih update` і закомітьте lock", LOCK_FILE, crate::manifest::MANIFEST_FILE));
        }
        let locked: HashMap<String, Version> = old_lock.iter().map(|p| (p.name.clone(), p.vers.clone())).collect();
        let (chosen, _) = select_versions(&reg, &roots, &locked, HashMap::new())?;
        chosen.into_iter().map(|(name, e)| LockPkg { name, vers: e.vers, cksum: e.cksum, deps: e.deps }).collect()
    };

    let all_trusted = trusted_keys(manifest)?;
    let trusted: Vec<PublicKey> = if all_trusted.is_empty() { vec![] } else {
        let rebuilt = old_lock.is_empty() || !lock_is_consistent(&old_lock, &roots);
        let revoked = revoked_keys(manifest, &reg, opts.update || rebuilt)?;
        let t: Vec<PublicKey> = all_trusted.iter().filter(|k| !revoked.contains(k)).cloned().collect();
        if t.is_empty() { return Err(format!("усі ключі з trusted-keys відкликано ({}) — додайте чинний ключ видавця", all_trusted.iter().map(|k| k.to_string()).collect::<Vec<_>>().join(", "))); }
        t
    };
    let mut dirs = BTreeMap::new();
    for p in &new_lock {
        dirs.insert(p.name.clone(), ensure_package(&reg, &manifest.root, &p.name, &p.vers, &p.cksum, &trusted)?);
    }

    let new_text = format_lock(&new_lock);
    if old_text.as_deref() != Some(new_text.as_str()) {
        if opts.locked { return Err(format!("{} потребує оновлення (OBERIH_LOCKED)", LOCK_FILE)); }
        std::fs::write(&lock_path, &new_text).map_err(|e| format!("{}: {}", lock_path.display(), e))?;
    }
    Ok(dirs)
}

// ------------------------------------------------------------------------- CLI

fn flag_value(args: &[String], name: &str) -> Option<String> {
    let eq = format!("{}=", name);
    let mut i = 0;
    while i < args.len() {
        if args[i] == name { return args.get(i + 1).cloned(); }
        if let Some(v) = args[i].strip_prefix(&eq) { return Some(v.to_string()); }
        i += 1;
    }
    None
}

fn positional(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if matches!(a.as_str(), "--registry" | "--key" | "--reason" | "--version") { i += 2; continue; }
        if a.starts_with("--") { i += 1; continue; }
        out.push(a.clone());
        i += 1;
    }
    out
}

fn local_registry(args: &[String], man: Option<&Manifest>, what: &str) -> RResult<PathBuf> {
    let spec = registry_spec(man, flag_value(args, "--registry").as_deref())
        .ok_or_else(|| format!("{}: вкажіть реєстр прапорцем --registry <тека> (локальна копія репозиторію реєстру)", what))?;
    let base = man.map(|m| m.root.clone()).unwrap_or_else(|| PathBuf::from("."));
    match Registry::parse(&spec, &base)? {
        Registry::Dir(p) => Ok(p),
        Registry::Http(u) => Err(format!("{} працює з ЛОКАЛЬНОЮ текою реєстру (клон git-репозиторію), а не з {} — склонуйте його, виконайте команду, закомітьте й запуште", what, u)),
    }
}

fn project_manifest() -> RResult<Manifest> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let p = crate::manifest::find_manifest(&cwd).ok_or_else(|| "не знайдено oberih.toml (див. `oberih init`)".to_string())?;
    crate::manifest::load(&p).map_err(|e| e.to_string())
}

/// `oberih publish [--registry <тека>] [--key <файл ключа>] [--dry-run]`
pub fn cli_publish(args: &[String]) -> RResult<()> {
    let man = project_manifest()?;
    let reg = local_registry(args, Some(&man), "publish")?;
    let dry = args.iter().any(|a| a == "--dry-run");
    let key_path = flag_value(args, "--key").or_else(|| std::env::var("OBERIH_SIGNING_KEY").ok().filter(|v| !v.is_empty()));
    let signer = key_path.map(|p| signing::load_secret(Path::new(&p))).transpose()?;
    let r = publish_signed(&reg, &man.root, dry, signer.as_ref())?;
    println!("{} {} — {} файлів, {} Б, sha256 {}", r.name, r.vers, r.files.len(), r.bytes, r.cksum);
    match &r.signed_by { Some(k) => println!("підписано ключем {}", k), None => println!("без підпису (щоб підписати: --key <файл>, див. `oberih keygen`)") }
    for (f, n) in &r.files { println!("  {} ({} Б)", f, n); }
    if dry { println!("(пробний запуск: нічого не записано)"); }
    else { println!("Опубліковано в {}. Закомітьте й запуште зміни реєстру, щоб інші їх побачили.", reg.display()); }
    Ok(())
}

/// `oberih keygen <файл>` — нова пара ключів Ed25519: секрет у файл (0600), публічний ключ у stdout.
pub fn cli_keygen(args: &[String]) -> RResult<()> {
    let pos = positional(&args[2.min(args.len())..]);
    if pos.len() != 1 { return Err("використання: oberih keygen <файл для секретного ключа>".to_string()); }
    let (text, public) = signing::generate()?;
    signing::write_secret(Path::new(&pos[0]), &text)?;
    println!("Секретний ключ записано в {} — НЕ комітьте його й не передавайте нікому.", pos[0]);
    println!("Публічний ключ (для `trusted-keys` споживачів і owners реєстру):\n{}", public);
    Ok(())
}

/// `oberih pubkey <файл>` — публічний ключ за секретним файлом.
pub fn cli_pubkey(args: &[String]) -> RResult<()> {
    let pos = positional(&args[2.min(args.len())..]);
    if pos.len() != 1 { return Err("використання: oberih pubkey <файл секретного ключа>".to_string()); }
    println!("{}", signing::load_secret(Path::new(&pos[0]))?.public());
    Ok(())
}

/// Перевіряє цілісний стан реєстру (для CI репозиторію реєстру): кожна версія з індексу має архів із
/// тією самою sha256; якщо у пакета є власники — підпис дійсний і зроблений власником. Повертає проблеми.
pub fn check_registry(reg_root: &Path) -> RResult<Vec<String>> {
    let mut problems = Vec::new();
    let revoked = read_revoked_dir(reg_root)?;
    let idx_root = reg_root.join("index");
    let shards = std::fs::read_dir(&idx_root).map_err(|e| format!("{}: {}", idx_root.display(), e))?;
    let mut files: Vec<PathBuf> = Vec::new();
    for sh in shards.flatten() {
        if let Ok(rd) = std::fs::read_dir(sh.path()) { for f in rd.flatten() { files.push(f.path()); } }
    }
    files.sort();
    for f in files {
        let Some(name) = f.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        if !valid_package_name(&name) { problems.push(format!("{}: недопустиме ім'я пакета", f.display())); continue; }
        let entries = match std::fs::read_to_string(&f).map_err(|e| e.to_string()).and_then(|t| parse_index(&t)) {
            Ok(e) => e, Err(e) => { problems.push(format!("{}: {}", f.display(), e)); continue; }
        };
        let all_owners = match read_owners(reg_root, &name) { Ok(o) => o, Err(e) => { problems.push(e); continue; } };
        let owners: Vec<PublicKey> = all_owners.iter().filter(|k| !revoked.contains(k)).cloned().collect();
        if !all_owners.is_empty() && owners.is_empty() {
            problems.push(format!("{}: усіх власників відкликано — додайте чинного власника (`oberih owner-add`) і перепідпишіть (`oberih resign`)", name));
            continue;
        }
        for e in entries {
            let tag = format!("{} {}", name, e.vers);
            let arch = reg_root.join(archive_path(&name, &e.vers));
            match std::fs::read_to_string(&arch) {
                Err(err) => { problems.push(format!("{}: архів {}: {}", tag, arch.display(), err)); continue; }
                Ok(t) => { let got = archive_checksum(&t); if got != e.cksum { problems.push(format!("{}: sha256 архіву {} не збігається з індексом {}", tag, got, e.cksum)); continue; } }
            }
            if owners.is_empty() { continue; }
            let sig = std::fs::read_to_string(reg_root.join(sig_path(&name, &e.vers)));
            match sig {
                Err(_) => problems.push(format!("{}: пакет має власників, але підпису немає", tag)),
                Ok(t) => match signing::parse_sig_file(&t) {
                    Err(err) => problems.push(format!("{}: {}", tag, err)),
                    Ok(lines) => {
                        let msg = signing::message(&name, &e.vers.to_string(), &e.cksum);
                        if signing::trusted_signer(&lines, &owners, &msg).is_none() {
                            if signing::trusted_signer(&lines, &revoked, &msg).is_some() {
                                problems.push(format!("{}: підписано лише відкликаним ключем — потрібен `oberih resign`", tag));
                            } else {
                                problems.push(format!("{}: немає дійсного підпису жодного з власників", tag));
                            }
                        }
                    }
                },
            }
        }
    }
    Ok(problems)
}

/// `oberih revoke <ключ> [--registry <тека>] [--reason <текст>]` — дописує ключ у `revoked-keys.txt`.
pub fn cli_revoke(args: &[String]) -> RResult<()> {
    let pos = positional(&args[2.min(args.len())..]);
    if pos.len() != 1 { return Err("використання: oberih revoke <ed25519:ключ> [--registry <тека>] [--reason <текст>]".to_string()); }
    let key = PublicKey::parse(&pos[0])?;
    let man = project_manifest().ok();
    let reg = local_registry(args, man.as_ref(), "revoke")?;
    let f = reg.join(REVOKED_FILE);
    let mut cur = std::fs::read_to_string(&f).unwrap_or_default();
    if read_revoked_dir(&reg)?.contains(&key) { println!("Ключ {} уже відкликано.", key); return Ok(()); }
    if !cur.is_empty() && !cur.ends_with('\n') { cur.push('\n'); }
    let reason = flag_value(args, "--reason").map(|r| r.replace(['\n', '\r'], " ")).filter(|r| !r.trim().is_empty());
    cur.push_str(&format!("{}{}\n", key, reason.map(|r| format!("  # {}", r)).unwrap_or_default()));
    std::fs::write(&f, cur).map_err(|e| format!("{}: {}", f.display(), e))?;
    println!("Ключ {} відкликано в {}.", key, f.display());
    println!("Далі: додайте чинного власника (`oberih owner-add <пакет> <ключ>`), перепідпишіть випуски (`oberih resign <пакет> --key <файл>`), закомітьте зміни реєстру.");
    println!("Споживачі підхоплять відкликання при `oberih update` або за добу; негайно — `revoked-keys` у їхньому oberih.toml.");
    Ok(())
}

/// `oberih owner-add <пакет> <ключ> [--registry <тека>]`
pub fn cli_owner_add(args: &[String]) -> RResult<()> {
    let pos = positional(&args[2.min(args.len())..]);
    if pos.len() != 2 { return Err("використання: oberih owner-add <пакет> <ed25519:ключ> [--registry <тека>]".to_string()); }
    let (name, key) = (pos[0].clone(), PublicKey::parse(&pos[1])?);
    if !valid_package_name(&name) { return Err(format!("недопустиме ім'я пакета `{}`", name)); }
    let man = project_manifest().ok();
    let reg = local_registry(args, man.as_ref(), "owner-add")?;
    if read_revoked_dir(&reg)?.contains(&key) { return Err(format!("ключ {} відкликано — власником його не зробити", key)); }
    let owners = read_owners(&reg, &name)?;
    if owners.contains(&key) { println!("{} уже власник `{}`.", key, name); return Ok(()); }
    let f = reg.join(owners_path(&name));
    std::fs::create_dir_all(f.parent().unwrap()).map_err(|e| e.to_string())?;
    let mut cur = std::fs::read_to_string(&f).unwrap_or_else(|_| format!("# власники пакета {}\n", name));
    if !cur.ends_with('\n') { cur.push('\n'); }
    cur.push_str(&format!("{}\n", key));
    std::fs::write(&f, cur).map_err(|e| format!("{}: {}", f.display(), e))?;
    println!("{} тепер власник `{}`. Це зміна власності: має пройти рев'ю.", key, name);
    Ok(())
}

/// Дописує підпис `signer` до кожної версії пакета, де його ще немає. Повертає кількість нових підписів.
/// Підписувати можна лише чинному (не відкликаному) власникові; підпис означає, що він переглянув код.
pub fn resign(reg_root: &Path, name: &str, signer: &Signer) -> RResult<usize> {
    let revoked = read_revoked_dir(reg_root)?;
    let me = signer.public();
    if revoked.contains(&me) { return Err(format!("ключ {} відкликано", me)); }
    if !read_owners(reg_root, name)?.contains(&me) {
        return Err(format!("ключ {} не є власником `{}` — спершу `oberih owner-add {} {}` (і рев'ю)", me, name, name, me));
    }
    let idx = fetch_index(&Registry::Dir(reg_root.to_path_buf()), name)?;
    let mut added = 0;
    for e in idx {
        let arch = reg_root.join(archive_path(name, &e.vers));
        let text = std::fs::read_to_string(&arch).map_err(|er| format!("{}: {}", arch.display(), er))?;
        let got = archive_checksum(&text);
        if got != e.cksum { return Err(format!("{} {}: sha256 архіву не збігається з індексом — перепідписувати нічого", name, e.vers)); }
        let sf = reg_root.join(sig_path(name, &e.vers));
        let cur = std::fs::read_to_string(&sf).unwrap_or_default();
        if signing::parse_sig_file(&cur)?.iter().any(|l| l.key == me) { continue; }
        let mut out = cur;
        if !out.is_empty() && !out.ends_with('\n') { out.push('\n'); }
        out.push_str(&signer.sign_line(&signing::message(name, &e.vers.to_string(), &e.cksum)));
        out.push('\n');
        std::fs::write(&sf, out).map_err(|er| format!("{}: {}", sf.display(), er))?;
        added += 1;
    }
    Ok(added)
}

/// `oberih resign <пакет> --key <файл> [--registry <тека>]`
pub fn cli_resign(args: &[String]) -> RResult<()> {
    let pos = positional(&args[2.min(args.len())..]);
    if pos.len() != 1 { return Err("використання: oberih resign <пакет> --key <файл ключа> [--registry <тека>]".to_string()); }
    let key_path = flag_value(args, "--key").or_else(|| std::env::var("OBERIH_SIGNING_KEY").ok().filter(|v| !v.is_empty()))
        .ok_or("потрібен --key <файл ключа> (або OBERIH_SIGNING_KEY)")?;
    let signer = signing::load_secret(Path::new(&key_path))?;
    let man = project_manifest().ok();
    let reg = local_registry(args, man.as_ref(), "resign")?;
    let n = resign(&reg, &pos[0], &signer)?;
    println!("Додано підписів: {} (пакет `{}`, ключ {}). Закомітьте зміни реєстру.", n, pos[0], signer.public());
    Ok(())
}

/// `oberih verify-registry <тека>`
pub fn cli_verify_registry(args: &[String]) -> RResult<()> {
    let pos = positional(&args[2.min(args.len())..]);
    let dir = pos.first().cloned().unwrap_or_else(|| ".".to_string());
    let problems = check_registry(Path::new(&dir))?;
    if problems.is_empty() { println!("Реєстр {} цілісний.", dir); return Ok(()); }
    for p in &problems { eprintln!("  ✗ {}", p); }
    Err(format!("знайдено проблем: {}", problems.len()))
}

/// `oberih yank <ім'я> <версія> [--undo] [--registry <тека>]`
pub fn cli_yank(args: &[String]) -> RResult<()> {
    let pos = positional(&args[2.min(args.len())..]);
    if pos.len() != 2 { return Err("використання: oberih yank <ім'я> <версія> [--undo] [--registry <тека>]".to_string()); }
    let man = project_manifest().ok();
    let reg = local_registry(args, man.as_ref(), "yank")?;
    let undo = args.iter().any(|a| a == "--undo");
    yank(&reg, &pos[0], &Version::parse(&pos[1])?, undo)?;
    println!("{} {}: {}", pos[0], pos[1], if undo { "відкликання скасовано" } else { "відкликано (yanked)" });
    Ok(())
}

/// `oberih search [запит] [--registry <адреса>]`
pub fn cli_search(args: &[String]) -> RResult<()> {
    let pos = positional(&args[2.min(args.len())..]);
    let man = project_manifest().ok();
    let spec = registry_spec(man.as_ref(), flag_value(args, "--registry").as_deref())
        .ok_or("вкажіть реєстр: --registry <адреса> або OBERIH_REGISTRY")?;
    let reg = Registry::parse(&spec, &man.as_ref().map(|m| m.root.clone()).unwrap_or_else(|| PathBuf::from(".")))?;
    let found = search(&reg, pos.first().map(|s| s.as_str()).unwrap_or(""))?;
    if found.is_empty() { println!("Нічого не знайдено."); }
    for (n, v, d) in found { println!("{} = \"{}\"{}", n, v, if d.is_empty() { String::new() } else { format!("    # {}", d) }); }
    Ok(())
}

/// `oberih update` — переобрати найновіші версії й переписати lock.
pub fn cli_update() -> RResult<()> {
    let man = project_manifest()?;
    let dirs = resolve(&man, ResolveOpts { update: true, locked: false })?;
    if dirs.is_empty() { println!("У {} немає залежностей з реєстру.", crate::manifest::MANIFEST_FILE); return Ok(()); }
    let lock = std::fs::read_to_string(man.root.join(LOCK_FILE)).ok().map(|t| parse_lock(&t)).transpose()?.unwrap_or_default();
    for p in lock { println!("{} {}", p.name, p.vers); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);
    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("oberih_reg_{}_{}_{}", std::process::id(), tag, N.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Створює проєкт-пакет у `root/<name>` і повертає його теку.
    fn project(root: &Path, name: &str, version: &str, deps: &[(&str, &str)], body: &str) -> PathBuf {
        let d = root.join(format!("{}-src-{}", name, version));
        std::fs::create_dir_all(d.join("src")).unwrap();
        let mut t = format!("[package]\nname = \"{}\"\nversion = \"{}\"\ndescription = \"пакет {}\"\nentry = \"src/main.obh\"\n\n[dependencies]\n", name, version, name);
        for (n, r) in deps { t.push_str(&format!("{} = \"{}\"\n", n, r)); }
        std::fs::write(d.join("oberih.toml"), t).unwrap();
        std::fs::write(d.join("src/main.obh"), format!("fn {}_version() -> String {{\n    return \"{}\"\n}}\n{}", name.replace('-', "_"), version, body)).unwrap();
        d
    }

    fn app(root: &Path, reg: &Path, deps: &[(&str, &str)]) -> Manifest {
        let d = root.join("app");
        std::fs::create_dir_all(&d).unwrap();
        // прямі слеші: зворотні в рядку маніфесту були б escape-послідовностями (Windows)
        let mut t = format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[registry]\nurl = \"{}\"\n\n[dependencies]\n", reg.display().to_string().replace('\\', "/"));
        for (n, r) in deps { t.push_str(&format!("{} = \"{}\"\n", n, r)); }
        std::fs::write(d.join("oberih.toml"), t).unwrap();
        crate::manifest::load(&d.join("oberih.toml")).unwrap()
    }

    fn publish_ok(reg: &Path, root: &Path, name: &str, v: &str, deps: &[(&str, &str)]) {
        let p = project(root, name, v, deps, "");
        publish(reg, &p, false).unwrap_or_else(|e| panic!("publish {name} {v}: {e}"));
    }

    #[test]
    fn package_names_are_strict() {
        for ok in ["util", "a", "http-helpers", "m2_x"] { assert!(valid_package_name(ok), "{ok}"); }
        for bad in ["", "Util", "1abc", "-a", "a-", "a b", "a/b", "..", "a.b", &"x".repeat(65)] { assert!(!valid_package_name(bad), "{bad}"); }
    }

    #[test]
    fn publish_then_resolve_picks_the_newest_compatible_version() {
        let root = tmp("basic"); let reg = root.join("registry");
        publish_ok(&reg, &root, "util", "1.0.0", &[]);
        publish_ok(&reg, &root, "util", "1.4.2", &[]);
        publish_ok(&reg, &root, "util", "2.0.0", &[]);
        let m = app(&root, &reg, &[("util", "^1.0")]);
        let dirs = resolve(&m, ResolveOpts::default()).unwrap();
        assert!(dirs["util"].ends_with("util-1.4.2"), "{:?}", dirs);
        assert!(dirs["util"].join("src/main.obh").is_file());
        let lock = parse_lock(&std::fs::read_to_string(m.root.join(LOCK_FILE)).unwrap()).unwrap();
        assert_eq!(lock.len(), 1);
        assert_eq!(lock[0].vers.to_string(), "1.4.2");
        // каталог для search
        let found = search(&Registry::Dir(reg.clone()), "uti").unwrap();
        assert_eq!(found, vec![("util".to_string(), "2.0.0".to_string(), "пакет util".to_string())]);
    }

    #[test]
    fn lock_pins_versions_until_update() {
        let root = tmp("lock"); let reg = root.join("registry");
        publish_ok(&reg, &root, "util", "1.0.0", &[]);
        let m = app(&root, &reg, &[("util", "^1.0")]);
        resolve(&m, ResolveOpts::default()).unwrap();
        publish_ok(&reg, &root, "util", "1.1.0", &[]);
        let d = resolve(&m, ResolveOpts::default()).unwrap();
        assert!(d["util"].ends_with("util-1.0.0"), "lock тримає стару версію: {:?}", d);
        let d = resolve(&m, ResolveOpts { update: true, locked: false }).unwrap();
        assert!(d["util"].ends_with("util-1.1.0"), "update бере нову: {:?}", d);
    }

    #[test]
    fn locked_resolution_needs_no_registry_access() {
        let root = tmp("offline"); let reg = root.join("registry");
        publish_ok(&reg, &root, "util", "1.0.0", &[]);
        let m = app(&root, &reg, &[("util", "^1.0")]);
        resolve(&m, ResolveOpts::default()).unwrap();
        std::fs::remove_dir_all(&reg).unwrap(); // реєстр зник
        let d = resolve(&m, ResolveOpts::default()).expect("lock + кеш достатні");
        assert!(d["util"].ends_with("util-1.0.0"));
    }

    #[test]
    fn locked_mode_refuses_to_change_the_lock() {
        let root = tmp("lockedmode"); let reg = root.join("registry");
        publish_ok(&reg, &root, "util", "1.0.0", &[]);
        let m = app(&root, &reg, &[("util", "^1.0")]);
        let e = resolve(&m, ResolveOpts { update: false, locked: true }).unwrap_err();
        assert!(e.contains("OBERIH_LOCKED"), "{e}");
        resolve(&m, ResolveOpts::default()).unwrap();
        resolve(&m, ResolveOpts { update: false, locked: true }).expect("lock актуальний");
    }

    #[test]
    fn transitive_dependencies_are_resolved_and_shared() {
        let root = tmp("trans"); let reg = root.join("registry");
        publish_ok(&reg, &root, "base", "1.0.0", &[]);
        publish_ok(&reg, &root, "base", "1.2.0", &[]);
        publish_ok(&reg, &root, "mid", "1.0.0", &[("base", "^1.0")]);
        publish_ok(&reg, &root, "top", "1.0.0", &[("mid", "^1.0"), ("base", ">=1.1")]);
        let m = app(&root, &reg, &[("top", "1")]);
        let d = resolve(&m, ResolveOpts::default()).unwrap();
        assert_eq!(d.keys().cloned().collect::<Vec<_>>(), vec!["base", "mid", "top"]);
        assert!(d["base"].ends_with("base-1.2.0"), "{:?}", d);
    }

    #[test]
    fn conflicting_requirements_give_a_readable_error() {
        let root = tmp("conflict"); let reg = root.join("registry");
        publish_ok(&reg, &root, "base", "1.0.0", &[]);
        publish_ok(&reg, &root, "base", "2.0.0", &[]);
        publish_ok(&reg, &root, "left", "1.0.0", &[("base", "^1.0")]);
        publish_ok(&reg, &root, "right", "1.0.0", &[("base", "^2.0")]);
        let m = app(&root, &reg, &[("left", "1"), ("right", "1")]);
        let e = resolve(&m, ResolveOpts::default()).unwrap_err();
        assert!(e.contains("base") && e.contains("left@1.0.0") && e.contains("right@1.0.0") && e.contains("1.0.0, 2.0.0"), "{e}");
    }

    #[test]
    fn backtracking_finds_a_solution_the_greedy_picker_missed() {
        // top потребує app-lib ^1 і base <2. Найновіший app-lib 1.2.0 вимагає base ^2 — глухий кут;
        // жадібний вибір падав, пошук із поверненням бере app-lib 1.1.0 (base ^1).
        let root = tmp("bt"); let reg = root.join("registry");
        publish_ok(&reg, &root, "base", "1.0.0", &[]);
        publish_ok(&reg, &root, "base", "2.0.0", &[]);
        publish_ok(&reg, &root, "app-lib", "1.1.0", &[("base", "^1.0")]);
        publish_ok(&reg, &root, "app-lib", "1.2.0", &[("base", "^2.0")]);
        publish_ok(&reg, &root, "top", "1.0.0", &[("app-lib", "^1.0"), ("base", "<2.0.0")]);
        let m = app(&root, &reg, &[("top", "1")]);
        let d = resolve(&m, ResolveOpts::default()).unwrap();
        assert!(d["app-lib"].ends_with("app-lib-1.1.0"), "{:?}", d);
        assert!(d["base"].ends_with("base-1.0.0"), "{:?}", d);
    }

    #[test]
    fn backtracking_steps_back_through_several_levels() {
        // Вибір m 2.0.0 (найновіший) відкладає конфлікт на два рівні глибше: перебір має відкотити m.
        let root = tmp("bt2"); let reg = root.join("registry");
        publish_ok(&reg, &root, "leaf", "1.0.0", &[]);
        publish_ok(&reg, &root, "leaf", "2.0.0", &[]);
        publish_ok(&reg, &root, "mid", "1.0.0", &[("leaf", "^1.0")]);
        publish_ok(&reg, &root, "mid", "2.0.0", &[("leaf", "^2.0")]);
        publish_ok(&reg, &root, "other", "1.0.0", &[("leaf", "^1.0")]);
        let m = app(&root, &reg, &[("mid", ">=1.0.0"), ("other", "1")]);
        let d = resolve(&m, ResolveOpts::default()).unwrap();
        assert!(d["mid"].ends_with("mid-1.0.0") && d["leaf"].ends_with("leaf-1.0.0"), "{:?}", d);
    }

    #[test]
    fn solver_reports_the_deepest_conflict_when_nothing_fits() {
        let root = tmp("bt3"); let reg = root.join("registry");
        publish_ok(&reg, &root, "base", "1.0.0", &[]);
        publish_ok(&reg, &root, "lib", "1.0.0", &[("base", "^2.0")]);
        let m = app(&root, &reg, &[("lib", "1"), ("base", "^1.0")]);
        let e = resolve(&m, ResolveOpts::default()).unwrap_err();
        assert!(e.contains("base") && e.contains("lib@1.0.0") && e.contains("<проєкт>"), "{e}");
    }

    #[test]
    fn cyclic_package_dependencies_do_not_hang() {
        let root = tmp("bt4"); let reg = root.join("registry");
        publish_ok(&reg, &root, "aa", "1.0.0", &[("bb", "^1.0")]);
        publish_ok(&reg, &root, "bb", "1.0.0", &[("aa", "^1.0")]);
        let m = app(&root, &reg, &[("aa", "1")]);
        let d = resolve(&m, ResolveOpts::default()).unwrap();
        assert_eq!(d.len(), 2);
    }

    fn keypair(root: &Path, name: &str) -> (Signer, PublicKey) {
        let (text, public) = signing::generate().unwrap();
        let p = root.join(name);
        std::fs::write(&p, text).unwrap();
        (signing::load_secret(&p).unwrap(), public)
    }

    fn publish_by(reg: &Path, root: &Path, name: &str, v: &str, s: Option<&Signer>) -> RResult<Published> {
        let p = project(root, name, v, &[], "");
        publish_signed(reg, &p, false, s)
    }

    #[test]
    fn signed_packages_install_only_with_a_trusted_key() {
        let root = tmp("sig1"); let reg = root.join("registry");
        let (alice, alice_pub) = keypair(&root, "alice.key");
        let (_mallory, mallory_pub) = keypair(&root, "mallory.key");
        publish_by(&reg, &root, "util", "1.0.0", Some(&alice)).unwrap();
        assert!(reg.join(sig_path("util", &Version::parse("1.0.0").unwrap())).is_file());
        // без trusted-keys поведінка як раніше
        let m = app(&root, &reg, &[("util", "^1.0")]);
        resolve(&m, ResolveOpts::default()).unwrap();
        // довірений ключ — ок
        let root2 = tmp("sig1b");
        let mut m = app(&root2, &reg, &[("util", "^1.0")]);
        m.trusted_keys = vec![alice_pub.to_string()];
        resolve(&m, ResolveOpts::default()).unwrap();
        // чужий довірений ключ — відмова
        let root3 = tmp("sig1c");
        let mut m = app(&root3, &reg, &[("util", "^1.0")]);
        m.trusted_keys = vec![mallory_pub.to_string()];
        let e = resolve(&m, ResolveOpts::default()).unwrap_err();
        assert!(e.contains("ПІДПИС") && e.contains("не довіреним"), "{e}");
        assert!(!root3.join(".oberih/registry/util-1.0.0").exists(), "нічого не розпаковано до перевірки підпису");
    }

    #[test]
    fn missing_or_forged_signature_is_refused_when_keys_are_trusted() {
        let root = tmp("sig2"); let reg = root.join("registry");
        let (alice, alice_pub) = keypair(&root, "alice.key");
        let (mallory, _) = keypair(&root, "mallory.key");
        publish_by(&reg, &root, "plain", "1.0.0", None).unwrap();
        publish_by(&reg, &root, "forged", "1.0.0", Some(&alice)).unwrap();
        let trust = |r: &Path, dep: &str| { let mut m = app(r, &reg, &[(dep, "1")]); m.trusted_keys = vec![alice_pub.to_string()]; m };
        // 1) без підпису
        let e = resolve(&trust(&tmp("sig2a"), "plain"), ResolveOpts::default()).unwrap_err();
        assert!(e.contains("ПІДПИС") && e.contains("не має підпису"), "{e}");
        // 2) атакуючий підмінив архів і підписав своїм ключем, виставивши в .sig ключ Аліси
        let v = Version::parse("1.0.0").unwrap();
        let sigf = reg.join(sig_path("forged", &v));
        let good = std::fs::read_to_string(&sigf).unwrap();
        let bad_sig = mallory.sign_line(&signing::message("forged", "1.0.0", "00".repeat(32).as_str()));
        let bad_sig_hex = bad_sig.rsplit(' ').next().unwrap().to_string();
        let forged_line = format!("ed25519 {} {}\n", alice_pub.hex(), bad_sig_hex);
        std::fs::write(&sigf, forged_line).unwrap();
        let e = resolve(&trust(&tmp("sig2b"), "forged"), ResolveOpts::default()).unwrap_err();
        assert!(e.contains("ПІДПИС"), "{e}");
        // 3) підпис від правильного ключа, але для іншої версії/хешу, не проходить
        std::fs::write(&sigf, good.replace(&good.rsplit(' ').next().unwrap().trim().to_string(), &bad_sig_hex)).unwrap();
        assert!(resolve(&trust(&tmp("sig2c"), "forged"), ResolveOpts::default()).is_err());
        // відновили справжній підпис — працює
        std::fs::write(&sigf, good).unwrap();
        resolve(&trust(&tmp("sig2d"), "forged"), ResolveOpts::default()).unwrap();
    }

    #[test]
    fn trusting_keys_after_an_unsigned_install_forces_a_signature_check() {
        // Пакет уже в кеші проєкту (встановлено без trusted-keys); після додавання ключа кеш не
        // має оминати перевірку: підпис або підтягується, або встановлення відхиляється.
        let root = tmp("sig3"); let reg = root.join("registry");
        let (alice, alice_pub) = keypair(&root, "alice.key");
        let (_, other_pub) = keypair(&root, "other.key");
        publish_by(&reg, &root, "util", "1.0.0", Some(&alice)).unwrap();
        let mut m = app(&root, &reg, &[("util", "1")]);
        resolve(&m, ResolveOpts::default()).unwrap();
        m.trusted_keys = vec![other_pub.to_string()];
        assert!(resolve(&m, ResolveOpts::default()).is_err(), "кеш не оминає перевірку підпису");
        m.trusted_keys = vec![alice_pub.to_string()];
        resolve(&m, ResolveOpts::default()).unwrap();
        // і тепер працює з кешу без доступу до реєстру
        std::fs::remove_dir_all(&reg).unwrap();
        resolve(&m, ResolveOpts::default()).unwrap();
    }

    #[test]
    fn package_ownership_is_enforced_at_publish() {
        let root = tmp("own"); let reg = root.join("registry");
        let (alice, alice_pub) = keypair(&root, "alice.key");
        let (bob, _) = keypair(&root, "bob.key");
        publish_by(&reg, &root, "util", "1.0.0", Some(&alice)).unwrap();
        assert!(std::fs::read_to_string(reg.join(owners_path("util"))).unwrap().contains(&alice_pub.to_string()));
        let e = publish_by(&reg, &root, "util", "1.1.0", Some(&bob)).unwrap_err();
        assert!(e.contains("не є власником"), "{e}");
        let e = publish_by(&reg, &root, "util", "1.1.0", None).unwrap_err();
        assert!(e.contains("має власників") && e.contains("підписана"), "{e}");
        publish_by(&reg, &root, "util", "1.1.0", Some(&alice)).unwrap();
        // пакет без власників (опублікований без підпису) лишається відкритим, як і було
        publish_by(&reg, &root, "open", "1.0.0", None).unwrap();
        publish_by(&reg, &root, "open", "1.0.1", None).unwrap();
    }

    #[test]
    fn verify_registry_finds_tampering_and_unsigned_versions() {
        let root = tmp("vr"); let reg = root.join("registry");
        let (alice, _) = keypair(&root, "alice.key");
        publish_by(&reg, &root, "util", "1.0.0", Some(&alice)).unwrap();
        publish_by(&reg, &root, "util", "1.1.0", Some(&alice)).unwrap();
        publish_by(&reg, &root, "open", "1.0.0", None).unwrap();
        assert_eq!(check_registry(&reg).unwrap(), Vec::<String>::new());
        // підміна архіву
        let a = reg.join(archive_path("util", &Version::parse("1.0.0").unwrap()));
        let t = std::fs::read_to_string(&a).unwrap();
        std::fs::write(&a, t.replace("fn ", "fn  ")).unwrap();
        // видалений підпис
        std::fs::remove_file(reg.join(sig_path("util", &Version::parse("1.1.0").unwrap()))).unwrap();
        let p = check_registry(&reg).unwrap();
        assert!(p.iter().any(|x| x.contains("util 1.0.0") && x.contains("sha256")), "{p:?}");
        assert!(p.iter().any(|x| x.contains("util 1.1.0") && x.contains("підпису немає")), "{p:?}");
        assert_eq!(p.len(), 2, "{p:?}");
    }

    #[test]
    fn manifest_revoked_keys_override_trusted_keys() {
        let root = tmp("rev1"); let reg = root.join("registry");
        let (alice, alice_pub) = keypair(&root, "alice.key");
        publish_by(&reg, &root, "util", "1.0.0", Some(&alice)).unwrap();
        let mut m = app(&root, &reg, &[("util", "1")]);
        m.trusted_keys = vec![alice_pub.to_string()];
        m.revoked_keys = vec![alice_pub.to_string()];
        let e = resolve(&m, ResolveOpts::default()).unwrap_err();
        assert!(e.contains("відкликано"), "{e}");
    }

    #[test]
    fn registry_revocation_blocks_old_signatures_until_resigned_by_a_current_owner() {
        let root = tmp("rev2"); let reg = root.join("registry");
        let (alice, alice_pub) = keypair(&root, "alice.key");
        let (bob, bob_pub) = keypair(&root, "bob.key");
        publish_by(&reg, &root, "util", "1.0.0", Some(&alice)).unwrap();
        publish_by(&reg, &root, "util", "1.1.0", Some(&alice)).unwrap();
        let consumer = |r: &Path| { let mut m = app(r, &reg, &[("util", "1")]); m.trusted_keys = vec![alice_pub.to_string(), bob_pub.to_string()]; m };

        let croot = tmp("rev2c");
        resolve(&consumer(&croot), ResolveOpts::default()).unwrap(); // до відкликання все чинне
        // alice скомпрометована: відкликаємо (як це робить `oberih revoke`)
        std::fs::write(reg.join(REVOKED_FILE), format!("{}  # витік\n", alice_pub)).unwrap();
        // 1) Кеш списку ще свіжий, тож без `update` відкликання не видно — задокументована затримка до доби...
        resolve(&consumer(&croot), ResolveOpts::default()).unwrap();
        // 2) ...але `update` (і будь-яка нова установка) його підхоплює, а кеш пакета підпис не рятує
        let e = resolve(&consumer(&croot), ResolveOpts { update: true, locked: false }).unwrap_err();
        assert!(e.contains("ПІДПИС") && e.contains("resign"), "{e}");
        let e = resolve(&consumer(&tmp("rev2d")), ResolveOpts::default()).unwrap_err();
        assert!(e.contains("ПІДПИС"), "свіжа установка одразу бачить відкликання: {e}");

        // verify-registry вимагає перепідпису
        let p = check_registry(&reg).unwrap();
        assert!(p.iter().any(|x| x.contains("відкликаних") || x.contains("усіх власників")), "{p:?}");

        // ротація: bob — новий власник, перепідписує обидві версії
        assert!(resign(&reg, "util", &bob).unwrap_err().contains("не є власником"));
        let a = args_of(&["owner-add", "util", &bob_pub.to_string(), "--registry", reg.to_str().unwrap()]);
        cli_owner_add(&a).unwrap();
        assert_eq!(resign(&reg, "util", &bob).unwrap(), 2);
        assert_eq!(resign(&reg, "util", &bob).unwrap(), 0, "повторно нічого не додає");
        assert_eq!(check_registry(&reg).unwrap(), Vec::<String>::new());
        resolve(&consumer(&tmp("rev2e")), ResolveOpts::default()).unwrap();

        // відкликаний ключ більше не може ні публікувати, ні перепідписувати, ні ставати власником
        assert!(publish_by(&reg, &root, "util", "1.2.0", Some(&alice)).unwrap_err().contains("відкликано"));
        assert!(resign(&reg, "util", &alice).unwrap_err().contains("відкликано"));
        let a = args_of(&["owner-add", "util", &alice_pub.to_string(), "--registry", reg.to_str().unwrap()]);
        assert!(cli_owner_add(&a).is_err());
        // а bob публікує нове
        publish_by(&reg, &root, "util", "1.2.0", Some(&bob)).unwrap();
        assert_eq!(check_registry(&reg).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn stale_revocation_list_is_used_when_the_registry_is_unreachable() {
        let root = tmp("rev3"); let reg = root.join("registry");
        let (alice, alice_pub) = keypair(&root, "alice.key");
        publish_by(&reg, &root, "util", "1.0.0", Some(&alice)).unwrap();
        std::fs::write(reg.join(REVOKED_FILE), "").unwrap();
        let croot = tmp("rev3c");
        let mut m = app(&croot, &reg, &[("util", "1")]);
        m.trusted_keys = vec![alice_pub.to_string()];
        resolve(&m, ResolveOpts::default()).unwrap();
        std::fs::remove_dir_all(&reg).unwrap();
        // реєстру немає, але кеш є: update не падає на відкликаних, а далі впирається в сам реєстр
        let e = resolve(&m, ResolveOpts { update: true, locked: false }).unwrap_err();
        assert!(!e.contains("відкликаних ключів реєстру"), "використано збережений список: {e}");
        // без жодного кешу та реєстру — відмова (небезпечно перевіряти підписи наосліп)
        let mut m2 = app(&tmp("rev3n"), &reg, &[("util", "1")]);
        m2.trusted_keys = vec![alice_pub.to_string()];
        let e = resolve(&m2, ResolveOpts::default());
        assert!(e.is_err());
    }

    fn args_of(v: &[&str]) -> Vec<String> {
        let mut a = vec!["oberih".to_string()];
        a.extend(v.iter().map(|s| s.to_string()));
        a
    }

    #[test]
    fn yanked_versions_are_skipped_but_stay_for_existing_locks() {
        let root = tmp("yank"); let reg = root.join("registry");
        publish_ok(&reg, &root, "util", "1.0.0", &[]);
        publish_ok(&reg, &root, "util", "1.1.0", &[]);
        let m = app(&root, &reg, &[("util", "^1.0")]);
        resolve(&m, ResolveOpts::default()).unwrap(); // lock → 1.1.0
        yank(&reg, "util", &Version::parse("1.1.0").unwrap(), false).unwrap();
        let d = resolve(&m, ResolveOpts::default()).unwrap();
        assert!(d["util"].ends_with("util-1.1.0"), "закріплена версія працює й після yank");
        let m2 = app(&root.join("other"), &reg, &[("util", "^1.0")]);
        std::fs::create_dir_all(&m2.root).ok();
        let d2 = resolve(&m2, ResolveOpts::default()).unwrap();
        assert!(d2["util"].ends_with("util-1.0.0"), "новий проєкт yanked не бере: {:?}", d2);
        yank(&reg, "util", &Version::parse("1.1.0").unwrap(), true).unwrap();
        let cat = search(&Registry::Dir(reg.clone()), "util").unwrap();
        assert_eq!(cat[0].1, "1.1.0");
    }

    #[test]
    fn republishing_a_version_and_bad_manifests_are_rejected() {
        let root = tmp("immut"); let reg = root.join("registry");
        let p = project(&root, "util", "1.0.0", &[], "");
        publish(&reg, &p, false).unwrap();
        let e = publish(&reg, &p, false).err().unwrap();
        assert!(e.contains("незмінні"), "{e}");
        let bad = project(&root, "Bad_Name", "1.0.0", &[], "");
        assert!(publish(&reg, &bad, false).err().unwrap().contains("ім'я"), "верхній регістр");
        // path-залежність у публікованому пакеті заборонена
        let d = root.join("pathy"); std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(d.join("oberih.toml"), "[package]\nname = \"pathy\"\nversion = \"1.0.0\"\n\n[dependencies]\nx = { path = \"../x\" }\n").unwrap();
        std::fs::write(d.join("src/main.obh"), "fn f() -> Number { return 1 }\n").unwrap();
        assert!(publish(&reg, &d, false).err().unwrap().contains("path/git"));
        // dry-run нічого не пише
        let q = project(&root, "dry", "1.0.0", &[], "");
        publish(&reg, &q, true).unwrap();
        assert!(!reg.join(index_path("dry")).exists());
    }

    #[test]
    fn tampered_archive_is_rejected_by_checksum() {
        let root = tmp("tamper"); let reg = root.join("registry");
        publish_ok(&reg, &root, "util", "1.0.0", &[]);
        let arch = reg.join(archive_path("util", &Version::parse("1.0.0").unwrap()));
        let text = std::fs::read_to_string(&arch).unwrap();
        std::fs::write(&arch, text.replace("return \"1.0.0\"", "return \"EVIL!\"")).unwrap();
        let m = app(&root, &reg, &[("util", "^1.0")]);
        let e = resolve(&m, ResolveOpts::default()).unwrap_err();
        assert!(e.contains("ЦІЛІСНІСТЬ"), "{e}");
        assert!(!m.root.join(".oberih/registry/util-1.0.0").exists(), "підмінений архів не розпаковується");
    }

    #[test]
    fn changed_index_checksum_vs_lock_is_detected() {
        let root = tmp("lockhash"); let reg = root.join("registry");
        publish_ok(&reg, &root, "util", "1.0.0", &[]);
        let m = app(&root, &reg, &[("util", "^1.0")]);
        resolve(&m, ResolveOpts::default()).unwrap();
        // зловмисник підміняє архів І індекс, але lock проєкту пам'ятає справжню суму
        std::fs::remove_dir_all(m.root.join(".oberih")).unwrap();
        let arch = reg.join(archive_path("util", &Version::parse("1.0.0").unwrap()));
        let text = std::fs::read_to_string(&arch).unwrap();
        let forged = text.replace("return \"1.0.0\"", "return \"EVIL!\"").replace("FILE 36 ", "FILE 36 ");
        std::fs::write(&arch, &forged).unwrap();
        let idx = reg.join(index_path("util"));
        let old = std::fs::read_to_string(&idx).unwrap();
        let real = old.lines().find(|l| l.starts_with("1.0.0")).unwrap().split(' ').nth(1).unwrap().to_string();
        std::fs::write(&idx, old.replace(&real, &archive_checksum(&forged))).unwrap();
        let e = resolve(&m, ResolveOpts::default()).unwrap_err();
        assert!(e.contains("ЦІЛІСНІСТЬ"), "lock має зловити підміну навіть узгодженого індексу: {e}");
    }

    #[test]
    fn archive_parser_rejects_path_tricks_and_corruption() {
        let manifest = "[package]\nname = \"x\"\nversion = \"1.0.0\"\n";
        let mk = |files: &[(&str, &str)]| {
            let mut s = format!("{}\nFILE {} oberih.toml\n{}\n", ARCHIVE_MAGIC, manifest.len(), manifest);
            for (p, c) in files { s.push_str(&format!("FILE {} {}\n{}\n", c.len(), p, c)); }
            s
        };
        assert!(parse_archive(&mk(&[("src/a.obh", "ok")])).is_ok());
        for bad in ["../evil", "/etc/passwd", "a/../../b", "a//b", ".hidden", "a\\b", "C:/x", "con.", "a b", ""] {
            let e = parse_archive(&mk(&[(bad, "x")]));
            assert!(e.is_err(), "`{bad}` мав бути відхилений");
        }
        assert!(parse_archive(&mk(&[("a.obh", "1"), ("A.obh", "2")])).unwrap_err().contains("дублікат"), "регістронезалежні дублі");
        assert!(parse_archive(&mk(&[("a.obh", "1"), ("a.obh", "2")])).unwrap_err().contains("дублікат"));
        assert!(parse_archive("щось інше").is_err());
        let liar = format!("{}\nFILE 999 oberih.toml\nshort\n", ARCHIVE_MAGIC);
        assert!(parse_archive(&liar).unwrap_err().contains("довжин"));
        let no_manifest = format!("{}\nFILE 1 a.obh\nx\n", ARCHIVE_MAGIC);
        assert!(parse_archive(&no_manifest).unwrap_err().contains("oberih.toml"));
    }

    #[test]
    fn unpack_refuses_content_that_does_not_match_the_index() {
        let root = tmp("mismatch"); let reg = root.join("registry");
        let p = project(&root, "util", "1.0.0", &[], "");
        let packed = pack(&p).unwrap();
        let e = unpack_verified(&packed.text, "other", &Version::parse("1.0.0").unwrap(), &root.join("out1")).unwrap_err();
        assert!(e.contains("не збігається"), "{e}");
        let e = unpack_verified(&packed.text, "util", &Version::parse("9.9.9").unwrap(), &root.join("out2")).unwrap_err();
        assert!(e.contains("не збігається"), "{e}");
        unpack_verified(&packed.text, "util", &Version::parse("1.0.0").unwrap(), &root.join("out3")).unwrap();
        assert!(root.join("out3/src/main.obh").is_file());
        let _ = reg;
    }

    #[test]
    fn pack_is_deterministic_and_skips_service_files() {
        let root = tmp("pack");
        let p = project(&root, "util", "1.0.0", &[], "");
        std::fs::create_dir_all(p.join(".git")).unwrap(); std::fs::write(p.join(".git/x"), "g").unwrap();
        std::fs::create_dir_all(p.join(".oberih/deps")).unwrap(); std::fs::write(p.join(".oberih/deps/y"), "d").unwrap();
        std::fs::write(p.join("oberih.lock"), "# lock").unwrap();
        let a = pack(&p).unwrap(); let b = pack(&p).unwrap();
        assert_eq!(archive_checksum(&a.text), archive_checksum(&b.text));
        let names: Vec<&str> = a.files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["oberih.toml", "src/main.obh"], "{names:?}");
        std::fs::write(p.join("img.bin"), [0xff, 0xfe, 0x00]).unwrap();
        assert!(pack(&p).unwrap_err().contains("UTF-8"));
    }

    #[test]
    fn missing_registry_and_unknown_package_are_clear_errors() {
        let root = tmp("errs"); let reg = root.join("registry");
        std::fs::create_dir_all(&reg).unwrap();
        let mut m = app(&root, &reg, &[("ghost", "1")]);
        let e = resolve(&m, ResolveOpts::default()).unwrap_err();
        assert!(e.contains("ghost") && e.contains("не знайдено"), "{e}");
        m.registry = None;
        std::env::remove_var("OBERIH_REGISTRY");
        let e = resolve(&m, ResolveOpts::default()).unwrap_err();
        assert!(e.contains("[registry]"), "{e}");
    }

    #[test]
    fn registry_addresses_are_validated() {
        let base = Path::new("/base");
        assert_eq!(Registry::parse("https://example.org/reg/", base).unwrap(), Registry::Http("https://example.org/reg".into()));
        assert!(Registry::parse("http://example.org/reg", base).unwrap_err().contains("https"));
        assert!(Registry::parse("http://localhost:8080/r", base).is_ok());
        assert_eq!(Registry::parse("rel/dir", base).unwrap(), Registry::Dir(base.join("rel/dir")));
        assert_eq!(Registry::parse("file:///srv/reg", base).unwrap(), Registry::Dir(PathBuf::from("/srv/reg")));
        assert!(Registry::parse("", base).is_err());
    }

    #[test]
    fn index_and_lock_formats_roundtrip_and_reject_garbage() {
        let line = format!("1.2.3 {} ok base@^1.0;x@>=1,<2", "a".repeat(64));
        let idx = parse_index(&line).unwrap();
        assert_eq!(idx[0].deps, vec![("base".into(), "^1.0".into()), ("x".into(), ">=1,<2".into())]);
        assert_eq!(format_index_line(&idx[0]), line);
        for bad in ["1.2 aaaa ok", "1.2.3 xyz ok", &format!("1.2.3 {} maybe", "a".repeat(64)), &format!("1.2.3 {} ok Bad@1", "a".repeat(64)), &format!("1.2.3 {} ok a@\u{2764}", "a".repeat(64))] {
            assert!(parse_index(bad).is_err(), "{bad}");
        }
        let dup = format!("{l}\n{l}", l = format!("1.0.0 {} ok", "b".repeat(64)));
        assert!(parse_index(&dup).unwrap_err().contains("повторюється"));
        let lock = vec![LockPkg { name: "a".into(), vers: Version::parse("1.0.0").unwrap(), cksum: "c".repeat(64), deps: vec![("b".into(), "^1".into())] }];
        assert_eq!(parse_lock(&format_lock(&lock)).unwrap(), lock);
    }

    /// Мінімальний HTTP-сервер на std: віддає файли з теки (як GitHub Pages) — перевіряє http-шлях.
    fn serve_dir(root: PathBuf) -> (String, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s2 = stop.clone();
        l.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            while !s2.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((mut c, _)) => {
                        c.set_nonblocking(false).ok();
                        let mut buf = [0u8; 4096];
                        let n = c.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        let path = req.split_whitespace().nth(1).unwrap_or("/").trim_start_matches('/').to_string();
                        let resp = match std::fs::read(root.join(&path)) {
                            Ok(b) => format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", b.len(), String::from_utf8_lossy(&b)),
                            Err(_) => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        };
                        let _ = c.write_all(resp.as_bytes());
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        });
        (format!("http://127.0.0.1:{}", port), stop)
    }

    #[test]
    fn registry_can_be_served_over_http() {
        let root = tmp("http"); let reg = root.join("registry");
        publish_ok(&reg, &root, "util", "1.0.0", &[]);
        publish_ok(&reg, &root, "util", "1.3.0", &[]);
        let (url, stop) = serve_dir(reg.clone());
        let d = root.join("app"); std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("oberih.toml"), format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[registry]\nurl = \"{}\"\n\n[dependencies]\nutil = \"^1\"\n", url)).unwrap();
        let m = crate::manifest::load(&d.join("oberih.toml")).unwrap();
        let dirs = resolve(&m, ResolveOpts::default());
        let found = search(&Registry::Http(url.clone()), "util");
        stop.store(true, Ordering::SeqCst);
        let dirs = dirs.unwrap();
        assert!(dirs["util"].ends_with("util-1.3.0"), "{:?}", dirs);
        assert_eq!(found.unwrap()[0].0, "util");
    }
}
