/// Розв'язання залежностей з `oberih.toml` у локальні директорії:
/// `path`-залежність — вже локальна, лише перевіряємо, що існує;
/// `git`-залежність — клонується (або оновлюється, якщо вже клонована) у
/// кеш `<корінь_проєкту>/.oberih/deps/<ім'я>` через системну команду `git`.
///
/// Немає власного git-клієнта: git — складний бінарний протокол, обгортати
/// системний `git` набагато надійніше, ніж переписувати його самотужки.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::manifest::{DepSource, Manifest};

#[derive(Debug)]
pub struct DepsError(pub String);

impl std::fmt::Display for DepsError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

fn derr(msg: impl Into<String>) -> DepsError { DepsError(msg.into()) }

fn cache_dir(project_root: &Path) -> PathBuf {
    project_root.join(".oberih").join("deps")
}

fn git_stdout(args: &[&str], cwd: &Path, ctx: &str) -> Result<String, DepsError> {
    let out = Command::new("git").args(args).current_dir(cwd).output()
        .map_err(|e| derr(format!(
            "{}: не вдалось запустити `git` ({}) — перевірте, що git встановлений і є в PATH", ctx, e
        )))?;
    if !out.status.success() {
        return Err(derr(format!(
            "{}: git завершився з помилкою:\n{}", ctx, String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run_git(args: &[&str], cwd: &Path, ctx: &str) -> Result<(), DepsError> {
    git_stdout(args, cwd, ctx).map(|_| ())
}

/// Гарантує, що робоча копія стоїть РІВНО на зафіксованому `tag` (пріоритетно) або `rev`.
/// Раніше: після клонування перемикались лише на `rev`, а `tag` ігнорувався (залежність лишалась
/// на HEAD гілки за замовчуванням), і кеш із зафіксованою версією більше НІКОЛИ не перевірявся:
/// зміна тегу в oberih.toml (v1 -> v2) чи клон від попередньої версії лишали хибну версію мовчки.
/// Тепер поточний коміт щоразу звіряється з очікуваним; тег/ревізія, яких немає локально,
/// дотягуються; відсутній тег — явна помилка, а не мовчазний HEAD.
fn ensure_pinned(name: &str, dest: &Path, tag: Option<&str>, rev: Option<&str>) -> Result<(), DepsError> {
    let (what, spec) = match (tag, rev) {
        (Some(t), _)    => (format!("тег '{}'", t), format!("refs/tags/{}^{{commit}}", t)),
        (None, Some(r)) => (format!("ревізію '{}'", r), format!("{}^{{commit}}", r)),
        _ => return Ok(()),
    };
    let ctx = format!("залежність '{}'", name);
    let resolve = || git_stdout(&["rev-parse", "--verify", "--quiet", &spec], dest, &ctx);
    let want = match resolve() {
        Ok(w) if !w.is_empty() => w,
        _ => {
            // Немає локально — дотягуємо (для локальних/віддалених репозиторіїв однаково).
            let _ = match (tag, rev) {
                (Some(t), _) => run_git(&["fetch", "--quiet", "origin", "--", &format!("+refs/tags/{t}:refs/tags/{t}")], dest, &ctx),
                (None, Some(r)) => run_git(&["fetch", "--quiet", "origin", "--", r], dest, &ctx),
                _ => Ok(()),
            };
            match resolve() {
                Ok(w) if !w.is_empty() => w,
                _ => return Err(derr(format!("{}: {} не знайдено в репозиторії", ctx, what))),
            }
        }
    };
    let head = git_stdout(&["rev-parse", "HEAD"], dest, &ctx)?;
    if head != want {
        run_git(&["checkout", "--quiet", "--detach", &want, "--"], dest, &format!("{}: перемикання на {}", ctx, what))?;
    }
    Ok(())
}

/// Клонує (якщо кешу ще немає) або оновлює git-залежність. `tag`/`rev` фіксують точний стан:
/// мережа не потрібна, якщо кеш уже на потрібному коміті (як lock-файл), але стан ПЕРЕВІРЯЄТЬСЯ
/// щоразу (див. `ensure_pinned`). Без `tag`/`rev` кеш оновлюється (`git fetch` + `reset --hard`).
fn fetch_git(name: &str, url: &str, branch: Option<&str>, tag: Option<&str>, rev: Option<&str>,
             dest: &Path) -> Result<(), DepsError> {
    let pin = tag.or(rev);
    if dest.is_dir() {
        if pin.is_some() {
            return ensure_pinned(name, dest, tag, rev);
        }
        let branch_ref = branch.unwrap_or("HEAD");
        run_git(&["fetch", "--depth", "1", "origin", "--", branch_ref], dest,
            &format!("залежність '{}': оновлення", name))?;
        run_git(&["reset", "--hard", "FETCH_HEAD"], dest,
            &format!("залежність '{}': оновлення", name))?;
        return Ok(());
    }

    std::fs::create_dir_all(dest.parent().unwrap_or(Path::new(".")))
        .map_err(|e| derr(format!("залежність '{}': не вдалось створити кеш: {}", name, e)))?;

    let mut args: Vec<&str> = vec!["clone", "--quiet"];
    if let Some(b) = branch { args.extend(["--branch", b]); }
    if pin.is_none() { args.extend(["--depth", "1"]); } // без фіксованої ревізії — мілке клонування
    let dest_str = dest.to_string_lossy().into_owned();
    args.push("--"); // далі — лише позиційні аргументи: URL не може бути сприйнятий як опція git
    args.push(url);
    args.push(&dest_str);
    run_git(&args, Path::new("."), &format!("залежність '{}': клонування", name))?;

    ensure_pinned(name, dest, tag, rev)
}

/// Розв'язує всі залежності маніфесту. Повертає карту ім'я → корінь пакета
/// (директорія, у якій шукати файли цієї залежності).
pub fn resolve_all(manifest: &Manifest) -> Result<HashMap<String, PathBuf>, DepsError> {
    let mut out = HashMap::new();
    // Залежності з реєстру (разом із транзитивними) розв'язуються разом і пишуть oberih.lock.
    for (name, dir) in crate::registry::resolve(manifest, crate::registry::ResolveOpts::from_env()).map_err(derr)? {
        out.insert(name, dir);
    }
    for dep in &manifest.dependencies {
        let root = match &dep.source {
            DepSource::Registry { .. } => continue, // уже розв'язано вище

            DepSource::Path(p) => {
                let joined = manifest.root.join(p);
                if !joined.is_dir() {
                    return Err(derr(format!(
                        "залежність '{}': шлях '{}' не існує або не є директорією",
                        dep.name, joined.display()
                    )));
                }
                joined.canonicalize().unwrap_or(joined)
            }
            DepSource::Git { url, branch, tag, rev } => {
                // Друга лінія захисту поверх перевірки імені в manifest.rs.
                let cache = cache_dir(&manifest.root);
                let dest = cache.join(&dep.name);
                if !crate::manifest::valid_dep_name(&dep.name) || !dest.starts_with(&cache) {
                    return Err(derr(format!("залежність '{}': недопустиме ім'я", dep.name.escape_debug())));
                }
                fetch_git(&dep.name, url, branch.as_deref(), tag.as_deref(), rev.as_deref(), &dest)?;
                dest
            }
        };
        if out.contains_key(&dep.name) {
            return Err(derr(format!("залежність '{}': таке ім'я вже зайняте пакетом із реєстру (прямим чи транзитивним)", dep.name)));
        }
        out.insert(dep.name.clone(), root);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Dependency;

    fn has_git() -> bool {
        Command::new("git").arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
    }

    #[test]
    fn path_dependency_resolves_to_canonical_dir() {
        let tmp = std::env::temp_dir().join(format!("oberih_deps_path_{}", std::process::id()));
        let lib = tmp.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        let manifest = Manifest { registry: None, trusted_keys: Vec::new(), revoked_keys: Vec::new(), description: None, edition: None,
            name: "app".into(), version: "0.1.0".into(), entry: "src/main.obh".into(),
            root: tmp.clone(),
            dependencies: vec![Dependency { name: "lib".into(), source: DepSource::Path("lib".into()) }],
        };
        let resolved = resolve_all(&manifest).unwrap();
        assert_eq!(resolved["lib"], lib.canonicalize().unwrap());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn missing_path_dependency_is_a_clear_error() {
        let manifest = Manifest { registry: None, trusted_keys: Vec::new(), revoked_keys: Vec::new(), description: None, edition: None,
            name: "app".into(), version: "0.1.0".into(), entry: "src/main.obh".into(),
            root: std::env::temp_dir(),
            dependencies: vec![Dependency { name: "ghost".into(), source: DepSource::Path("does-not-exist".into()) }],
        };
        let e = resolve_all(&manifest).unwrap_err();
        assert!(e.0.contains("ghost"), "{}", e.0);
    }

    #[test]
    fn git_dependency_clones_into_cache_and_is_reused() {
        if !has_git() { eprintln!("git не встановлено в цьому середовищі — пропускаю тест"); return; }
        // Локальний git-репозиторій замість мережі — тест детермінований і офлайн.
        let origin = std::env::temp_dir().join(format!("oberih_deps_origin_{}", std::process::id()));
        std::fs::create_dir_all(&origin).unwrap();
        let run = |args: &[&str], cwd: &Path| {
            assert!(Command::new("git").args(args).current_dir(cwd).output().unwrap().status.success(), "{:?}", args);
        };
        run(&["init", "--quiet", "-b", "main"], &origin);
        run(&["config", "user.email", "t@example.com"], &origin);
        run(&["config", "user.name", "t"], &origin);
        std::fs::write(origin.join("lib.obh"), "fn hi() -> Number { return 1 }\n").unwrap();
        run(&["add", "."], &origin);
        run(&["commit", "--quiet", "-m", "init"], &origin);

        let project = std::env::temp_dir().join(format!("oberih_deps_project_{}", std::process::id()));
        std::fs::create_dir_all(&project).unwrap();
        let manifest = Manifest { registry: None, trusted_keys: Vec::new(), revoked_keys: Vec::new(), description: None, edition: None,
            name: "app".into(), version: "0.1.0".into(), entry: "src/main.obh".into(),
            root: project.clone(),
            dependencies: vec![Dependency {
                name: "lib".into(),
                source: DepSource::Git {
                    url: origin.to_string_lossy().into_owned(), branch: Some("main".into()), tag: None, rev: None,
                },
            }],
        };
        let resolved = resolve_all(&manifest).unwrap();
        assert!(resolved["lib"].join("lib.obh").is_file());
        // Повторний виклик (оновлення вже клонованого кешу) не падає.
        assert!(resolve_all(&manifest).is_ok());

        std::fs::remove_dir_all(&origin).ok();
        std::fs::remove_dir_all(&project).ok();
    }

    #[test]
    fn traversal_name_never_reaches_git() {
        // Навіть якщо Manifest зібрано в коді повз parse_str, resolve не клонує за межі кешу.
        let root = std::env::temp_dir().join(format!("oberih_trav_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let m = Manifest { registry: None, trusted_keys: Vec::new(), revoked_keys: Vec::new(), description: None, edition: None,
            name: "app".into(), version: "0.1.0".into(), entry: "src/main.obh".into(), root: root.clone(),
            dependencies: vec![crate::manifest::Dependency {
                name: "../../escape".into(),
                source: DepSource::Git { url: "/nonexistent".into(), branch: None, tag: None, rev: None },
            }],
        };
        let err = resolve_all(&m).expect_err("шлях за межі кешу має відхилятись");
        assert!(err.0.contains("недопустиме ім'я"), "{}", err.0);
        assert!(!root.join("..").join("..").join("escape").exists());
        std::fs::remove_dir_all(&root).ok();
    }

    // ----- Фіксація версії: tag і rev -----

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git").args(["-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args).current_dir(dir).output().expect("git має бути встановлений");
        assert!(o.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// Репозиторій із двома комітами: v.txt = "one" (тег v1) і v.txt = "two" (тег v2, HEAD).
    fn origin(tag: &str) -> (PathBuf, String, String) {
        let dir = std::env::temp_dir().join(format!("oberih_pin_{}_{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        sh(&dir, &["init", "--quiet"]);
        std::fs::write(dir.join("v.txt"), "one").unwrap();
        sh(&dir, &["add", "."]); sh(&dir, &["commit", "--quiet", "-m", "one"]);
        sh(&dir, &["tag", "v1"]);
        let c1 = sh(&dir, &["rev-parse", "HEAD"]);
        std::fs::write(dir.join("v.txt"), "two").unwrap();
        sh(&dir, &["add", "."]); sh(&dir, &["commit", "--quiet", "-m", "two"]);
        sh(&dir, &["tag", "v2"]);
        let c2 = sh(&dir, &["rev-parse", "HEAD"]);
        (dir, c1, c2)
    }

    fn project(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("oberih_proj_{}_{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn resolve_git(root: &Path, url: &Path, tag: Option<&str>, rev: Option<&str>) -> Result<String, DepsError> {
        let m = Manifest { registry: None, trusted_keys: Vec::new(), revoked_keys: Vec::new(), description: None, edition: None,
            name: "app".into(), version: "0.1.0".into(), entry: "src/main.obh".into(), root: root.to_path_buf(),
            dependencies: vec![crate::manifest::Dependency {
                name: "lib".into(),
                source: DepSource::Git { url: url.to_string_lossy().into_owned(), branch: None, tag: tag.map(String::from), rev: rev.map(String::from) },
            }],
        };
        let r = resolve_all(&m)?;
        Ok(std::fs::read_to_string(r["lib"].join("v.txt")).unwrap())
    }

    #[test]
    fn tag_dependency_is_checked_out_at_the_tag_not_at_head() {
        let (o, c1, _) = origin("t1");
        let root = project("t1");
        assert_eq!(resolve_git(&root, &o, Some("v1"), None).unwrap(), "one");
        assert_eq!(sh(&root.join(".oberih/deps/lib"), &["rev-parse", "HEAD"]), c1);
        let _ = std::fs::remove_dir_all(&o); let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn changing_the_pin_in_the_manifest_updates_the_cached_checkout() {
        let (o, _, _) = origin("t2");
        let root = project("t2");
        assert_eq!(resolve_git(&root, &o, Some("v1"), None).unwrap(), "one");
        assert_eq!(resolve_git(&root, &o, Some("v2"), None).unwrap(), "two");
        assert_eq!(resolve_git(&root, &o, Some("v1"), None).unwrap(), "one");
        let _ = std::fs::remove_dir_all(&o); let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_wrong_checkout_left_by_the_old_buggy_version_is_repaired() {
        let (o, _, _) = origin("t3");
        let root = project("t3");
        let dest = root.join(".oberih/deps/lib");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        sh(&root, &["clone", "--quiet", "--", &o.to_string_lossy(), &dest.to_string_lossy()]);
        assert_eq!(std::fs::read_to_string(dest.join("v.txt")).unwrap(), "two");
        assert_eq!(resolve_git(&root, &o, Some("v1"), None).unwrap(), "one");
        let _ = std::fs::remove_dir_all(&o); let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_tag_or_rev_is_an_error_never_a_silent_head() {
        let (o, _, _) = origin("t4");
        let root = project("t4");
        let e = resolve_git(&root, &o, Some("nope"), None).unwrap_err().0;
        assert!(e.contains("тег 'nope'") && e.contains("не знайдено"), "{e}");
        let root2 = project("t4b");
        let e = resolve_git(&root2, &o, None, Some("0123456789abcdef0123456789abcdef01234567")).unwrap_err().0;
        assert!(e.contains("ревізію") && e.contains("не знайдено"), "{e}");
        let _ = std::fs::remove_dir_all(&o); let _ = std::fs::remove_dir_all(&root); let _ = std::fs::remove_dir_all(&root2);
    }

    #[test]
    fn rev_pin_works_with_full_and_abbreviated_hashes() {
        let (o, c1, _) = origin("t5");
        let root = project("t5");
        assert_eq!(resolve_git(&root, &o, None, Some(&c1)).unwrap(), "one");
        let root2 = project("t5b");
        assert_eq!(resolve_git(&root2, &o, None, Some(&c1[..8])).unwrap(), "one");
        let _ = std::fs::remove_dir_all(&o); let _ = std::fs::remove_dir_all(&root); let _ = std::fs::remove_dir_all(&root2);
    }
}
