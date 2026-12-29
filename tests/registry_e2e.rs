//! Наскрізний тест реєстру на справжньому бінарнику: publish -> add -> run -> lock -> yank -> update.

use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_oberih");

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("oberih_reg_e2e_{}_{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn obh(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let o = Command::new(BIN).current_dir(cwd).args(args).env_remove("OBERIH_REGISTRY").env_remove("OBERIH_LOCKED").output().unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

fn make_lib(root: &Path, version: &str, extra_fn: &str) -> PathBuf {
    let d = root.join("mathx");
    let _ = std::fs::remove_dir_all(&d);
    assert_eq!(obh(root, &["init", "mathx"]).0, 0);
    std::fs::write(d.join("oberih.toml"), format!("[package]\nname = \"mathx\"\nversion = \"{version}\"\ndescription = \"квадрати\"\nentry = \"src/main.obh\"\n")).unwrap();
    std::fs::write(d.join("lib.obh"), format!("fn square(n: Number) -> Number {{\n    return n * n\n}}\n{extra_fn}")).unwrap();
    d
}

#[test]
fn full_registry_workflow_with_the_real_binary() {
    let root = tmp("flow");
    let reg = root.join("registry");
    std::fs::create_dir_all(&reg).unwrap();

    // 1. публікуємо дві версії бібліотеки
    let lib = make_lib(&root, "1.0.0", "");
    let (c, out, err) = obh(&lib, &["publish", "--registry", reg.to_str().unwrap()]);
    assert_eq!(c, 0, "{out}{err}");
    let lib = make_lib(&root, "1.1.0", "fn cube(n: Number) -> Number {\n    return n * n * n\n}\n");
    assert_eq!(obh(&lib, &["publish", "--registry", reg.to_str().unwrap()]).0, 0);
    // повторна публікація тієї ж версії — відмова, архів не змінюється
    let (c, _, err) = obh(&lib, &["publish", "--registry", reg.to_str().unwrap()]);
    assert_eq!(c, 1);
    assert!(err.contains("незмінні"), "{err}");

    // 2. проєкт-споживач
    assert_eq!(obh(&root, &["init", "app"]).0, 0);
    let app = root.join("app");
    std::fs::write(app.join("src/main.obh"), "import \"mathx/lib.obh\"\n\nfn main() -> Number {\n    println(\"квадрат: \" + toString(square(7)) + \", куб: \" + toString(cube(3)))\n    return 0\n}\n").unwrap();
    let (c, out, _) = obh(&app, &["search", "--registry", reg.to_str().unwrap(), "math"]);
    assert_eq!(c, 0);
    assert!(out.contains("mathx = \"1.1.0\""), "{out}");
    let (c, _, err) = obh(&app, &["add", "mathx", "--registry", reg.to_str().unwrap()]);
    assert_eq!(c, 0, "{err}");
    let manifest = std::fs::read_to_string(app.join("oberih.toml")).unwrap();
    assert!(manifest.contains("mathx = \"^1.1.0\""), "{manifest}");

    // 3. запуск (також у пісочниці) і lock
    for flags in [&[][..], &["--sandbox"][..]] {
        let mut args = vec!["run"]; args.extend_from_slice(flags);
        let (c, out, err) = obh(&app, &args);
        assert_eq!(c, 0, "{flags:?}: {out}{err}");
        assert!(out.contains("квадрат: 49, куб: 27"), "{out}");
    }
    let lock = std::fs::read_to_string(app.join("oberih.lock")).unwrap();
    assert!(lock.contains("package mathx 1.1.0 "), "{lock}");

    // 4. після yank нова версія не береться, але закріплена у lock працює
    let (c, _, err) = obh(&lib, &["yank", "mathx", "1.1.0", "--registry", reg.to_str().unwrap()]);
    assert_eq!(c, 0, "{err}");
    assert_eq!(obh(&app, &["run"]).0, 0, "lock тримає 1.1.0");
    // вимога ^1.1.0 більше нічим не задовольняється — зрозуміла помилка, а не мовчазний відкат
    let (c, _, err) = obh(&app, &["update"]);
    assert_eq!(c, 1);
    assert!(err.contains("^1.1.0") && err.contains("yanked"), "{err}");
    std::fs::write(app.join("oberih.toml"), std::fs::read_to_string(app.join("oberih.toml")).unwrap().replace("^1.1.0", "^1")).unwrap();
    let (c, out, err) = obh(&app, &["update"]);
    assert_eq!(c, 0, "{err}");
    assert!(out.contains("mathx 1.0.0"), "update після yank обирає 1.0.0: {out}");
    let (c, _, err) = obh(&app, &["run"]);
    assert_ne!(c, 0, "cube() відсутній у 1.0.0");
    assert!(!err.is_empty());

    // 5. підміна архіву в реєстрі — відмова (ключ до цілісності)
    let _ = std::fs::remove_dir_all(app.join(".oberih"));
    let arch = reg.join("packages/mathx/mathx-1.0.0.obhpkg");
    let text = std::fs::read_to_string(&arch).unwrap();
    std::fs::write(&arch, text.replace("n * n", "n + n")).unwrap();
    let (c, _, err) = obh(&app, &["run"]);
    assert_ne!(c, 0);
    assert!(err.contains("ЦІЛІСНІСТЬ"), "{err}");
}

#[test]
fn registry_dependency_without_configured_registry_explains_what_to_do() {
    let root = tmp("noreg");
    assert_eq!(obh(&root, &["init", "app"]).0, 0);
    let app = root.join("app");
    std::fs::write(app.join("oberih.toml"), "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nmathx = \"^1\"\n").unwrap();
    let (c, _, err) = obh(&app, &["run"]);
    assert_eq!(c, 1);
    assert!(err.contains("[registry]") && err.contains("OBERIH_REGISTRY"), "{err}");
}

#[test]
fn signed_publishing_and_trusted_keys_with_the_real_binary() {
    let root = tmp("signed");
    let reg = root.join("registry");
    std::fs::create_dir_all(&reg).unwrap();
    let reg_s = reg.to_str().unwrap();

    // ключі: keygen друкує публічний ключ і не перезаписує файл
    let key = root.join("alice.key");
    let (c, out, err) = obh(&root, &["keygen", key.to_str().unwrap()]);
    assert_eq!(c, 0, "{out}{err}");
    let public = out.lines().find(|l| l.starts_with("ed25519:")).expect(&out).trim().to_string();
    assert_ne!(obh(&root, &["keygen", key.to_str().unwrap()]).0, 0, "наявний ключ не перезаписується");
    let (c, out, _) = obh(&root, &["pubkey", key.to_str().unwrap()]);
    assert_eq!(c, 0);
    assert_eq!(out.trim(), public);

    // підписана публікація
    let lib = make_lib(&root, "1.0.0", "");
    let (c, out, err) = obh(&lib, &["publish", "--registry", reg_s, "--key", key.to_str().unwrap()]);
    assert_eq!(c, 0, "{out}{err}");
    assert!(out.contains(&public), "{out}");
    assert_eq!(obh(&root, &["verify-registry", reg_s]).0, 0);

    // новий випуск без підпису тепер відхиляється (у пакета є власник)
    let lib = make_lib(&root, "1.1.0", "");
    let (c, _, err) = obh(&lib, &["publish", "--registry", reg_s]);
    assert_eq!(c, 1);
    assert!(err.contains("має власників"), "{err}");

    // споживач із trusted-keys
    assert_eq!(obh(&root, &["init", "app"]).0, 0);
    let app = root.join("app");
    std::fs::write(app.join("src/main.obh"), "import \"mathx/lib.obh\"\n\nfn main() -> Number {\n    println(toString(square(6)))\n    return 0\n}\n").unwrap();
    assert_eq!(obh(&app, &["add", "mathx", "--registry", reg_s]).0, 0);
    let manifest = std::fs::read_to_string(app.join("oberih.toml")).unwrap();
    let with_keys = manifest.replace("[registry]\n", &format!("[registry]\ntrusted-keys = \"{public}\"\n"));
    assert_ne!(with_keys, manifest);
    std::fs::write(app.join("oberih.toml"), &with_keys).unwrap();
    let (c, out, err) = obh(&app, &["run"]);
    assert_eq!(c, 0, "{out}{err}");
    assert!(out.contains("36"), "{out}");

    // чужий ключ у trusted-keys — відмова з поясненням
    let other = root.join("other.key");
    let (_, o2, _) = obh(&root, &["keygen", other.to_str().unwrap()]);
    let other_pub = o2.lines().find(|l| l.starts_with("ed25519:")).unwrap().trim().to_string();
    let _ = std::fs::remove_dir_all(app.join(".oberih"));
    let _ = std::fs::remove_file(app.join("oberih.lock"));
    std::fs::write(app.join("oberih.toml"), manifest.replace("[registry]\n", &format!("[registry]\ntrusted-keys = \"{other_pub}\"\n"))).unwrap();
    let (c, _, err) = obh(&app, &["run"]);
    assert_ne!(c, 0);
    assert!(err.contains("ПІДПИС"), "{err}");

    // підміна вмісту архіву ловиться verify-registry
    let arch = reg.join("packages/mathx/mathx-1.0.0.obhpkg");
    let t = std::fs::read_to_string(&arch).unwrap();
    std::fs::write(&arch, t.replace("n * n", "n * n + 1")).unwrap();
    let (c, _, err) = obh(&root, &["verify-registry", reg_s]);
    assert_ne!(c, 0);
    assert!(err.contains("sha256"), "{err}");
}

#[test]
fn key_revocation_and_rotation_with_the_real_binary() {
    let root = tmp("revoke");
    let reg = root.join("registry");
    std::fs::create_dir_all(&reg).unwrap();
    let reg_s = reg.to_str().unwrap();
    let mut keys = Vec::new();
    for n in ["alice", "bob"] {
        let k = root.join(format!("{n}.key"));
        let (c, out, err) = obh(&root, &["keygen", k.to_str().unwrap()]);
        assert_eq!(c, 0, "{out}{err}");
        let public = out.lines().find(|l| l.starts_with("ed25519:")).unwrap().trim().to_string();
        keys.push((k, public));
    }
    let (alice, alice_pub) = (&keys[0].0, &keys[0].1);
    let (bob, bob_pub) = (&keys[1].0, &keys[1].1);

    let lib = make_lib(&root, "1.0.0", "");
    assert_eq!(obh(&lib, &["publish", "--registry", reg_s, "--key", alice.to_str().unwrap()]).0, 0);
    assert_eq!(obh(&root, &["verify-registry", reg_s]).0, 0);

    // відкликання: verify-registry тепер вимагає ротації
    let (c, out, err) = obh(&root, &["revoke", alice_pub, "--registry", reg_s, "--reason", "тест"]);
    assert_eq!(c, 0, "{out}{err}");
    assert!(std::fs::read_to_string(reg.join("revoked-keys.txt")).unwrap().contains("# тест"));
    let (c, _, err) = obh(&root, &["verify-registry", reg_s]);
    assert_ne!(c, 0);
    assert!(err.contains("власників") || err.contains("відкликаним"), "{err}");

    // ротація: owner-add + resign; відкликаний ключ нічого більше не може
    assert_eq!(obh(&root, &["owner-add", "mathx", bob_pub, "--registry", reg_s]).0, 0);
    let (c, out, err) = obh(&root, &["resign", "mathx", "--key", bob.to_str().unwrap(), "--registry", reg_s]);
    assert_eq!(c, 0, "{out}{err}");
    assert!(out.contains("Додано підписів: 1"), "{out}");
    assert_eq!(obh(&root, &["verify-registry", reg_s]).0, 0);
    let lib = make_lib(&root, "1.1.0", "");
    let (c, _, err) = obh(&lib, &["publish", "--registry", reg_s, "--key", alice.to_str().unwrap()]);
    assert_ne!(c, 0);
    assert!(err.contains("відкликано"), "{err}");
    assert_eq!(obh(&lib, &["publish", "--registry", reg_s, "--key", bob.to_str().unwrap()]).0, 0);

    // споживач із trusted-keys = alice падає, з bob — працює
    assert_eq!(obh(&root, &["init", "app"]).0, 0);
    let app = root.join("app");
    std::fs::write(app.join("src/main.obh"), "import \"mathx/lib.obh\"\n\nfn main() -> Number {\n    println(toString(square(5)))\n    return 0\n}\n").unwrap();
    assert_eq!(obh(&app, &["add", "mathx", "--registry", reg_s]).0, 0);
    let base = std::fs::read_to_string(app.join("oberih.toml")).unwrap();
    std::fs::write(app.join("oberih.toml"), base.replace("[registry]\n", &format!("[registry]\ntrusted-keys = \"{alice_pub}\"\n"))).unwrap();
    let (c, _, err) = obh(&app, &["run"]);
    assert_ne!(c, 0);
    assert!(err.contains("відкликано") || err.contains("ПІДПИС"), "{err}");
    std::fs::write(app.join("oberih.toml"), base.replace("[registry]\n", &format!("[registry]\ntrusted-keys = \"{alice_pub}, {bob_pub}\"\n"))).unwrap();
    let (c, out, err) = obh(&app, &["run"]);
    assert_eq!(c, 0, "{out}{err}");
    assert!(out.contains("25"), "{out}");
}
