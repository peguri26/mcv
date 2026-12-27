// Exercise the actual command parser, output streams and files in a private HOME.
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;

fn invoke(root: &Path, dir: &Path, args: &[&str], success: bool) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_mcv"))
        .current_dir(dir)
        .env("HOME", root)
        .env_remove("CURSEFORGE_API_KEY")
        .env_remove("MCV_MICROSOFT_CLIENT_ID")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(result.status.success(), success, "{args:?}: {result:?}");
    String::from_utf8(result.stdout).unwrap()
}

fn query(root: &Path, args: &[&str]) -> Value {
    serde_json::from_str(&invoke(root, root, args, true)).unwrap()
}

#[test]
fn unknown_lock_schema_is_never_rewritten() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    invoke(root, root, &["init", "--mc", "1.21.1"], true);
    let lock = "version=2\nfuture=42\n[minecraft]\nid='1.21.1'\nsha1=''\n";
    fs::write(root.join("mcv.lock"), lock).unwrap();
    fs::write(root.join("one.jar"), b"test").unwrap();
    invoke(root, root, &["lock", "--check", "--json"], false);
    invoke(root, root, &["add", "one.jar", "--no-fetch"], false);
    assert_eq!(fs::read_to_string(root.join("mcv.lock")).unwrap(), lock);
    assert!(!root.join("mods/one.jar").exists());
}

#[test]
fn unchanged_pin_preserves_exact_loader_and_failed_relock_keeps_both_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    invoke(
        root,
        root,
        &[
            "init",
            "--mc",
            "1.21.1",
            "--loader",
            "fabric",
            "--loader-version",
            "0.16.9",
        ],
        true,
    );
    let declaration = root.join("mcv.toml");
    let original = fs::read_to_string(&declaration).unwrap();
    assert_eq!(query(root, &["pin", "1.21.1", "--json"])["changed"], false);
    assert_eq!(fs::read_to_string(&declaration).unwrap(), original);
    assert!(!root.join("mcv.toml.bak").exists());
    let modified = original.replace("[dependencies]", "[dependencies]\nexample = \"*\"");
    assert!(modified.contains("example"));
    fs::write(&declaration, &modified).unwrap();
    let lock = "version=1\n[minecraft]\nid='1.21.1'\nsha1=''\n";
    fs::write(root.join("mcv.lock"), lock).unwrap();
    invoke(
        root,
        root,
        &["pin", "1.21.1", "--loader", "none", "--lock"],
        false,
    );
    assert_eq!(fs::read_to_string(&declaration).unwrap(), modified);
    assert_eq!(fs::read_to_string(root.join("mcv.lock")).unwrap(), lock);
}

#[test]
fn selectors_reuse_only_the_matching_concrete_resolution() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    invoke(
        root,
        root,
        &["init", "--mc", "latest-release", "--loader", "fabric"],
        true,
    );
    let lock = "version=1\n[minecraft]\nid='1.21.1'\nsha1=''\n[solve]\nloader='fabric'\nminecraft_spec='latest-release'\n";
    fs::write(root.join("mcv.lock"), lock).unwrap();
    assert_eq!(
        query(root, &["lock", "--check", "--json"])["state"],
        "current"
    );
    assert_eq!(
        query(root, &["update", "--check", "--json"])["target"]["minecraft"],
        "1.21.1"
    );
    invoke(root, root, &["sync", "--locked", "--dry-run"], true);
    let declaration = root.join("mcv.toml");
    let original = fs::read_to_string(&declaration).unwrap();
    fs::write(&declaration, original.replace("latest-release", "1.20.x")).unwrap();
    for recorded in ["latest-release", "1.20.x"] {
        fs::write(
            root.join("mcv.lock"),
            lock.replace("latest-release", recorded),
        )
        .unwrap();
        let output = invoke(root, root, &["lock", "--check", "--json"], false);
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap()["state"],
            "stale"
        );
        invoke(root, root, &["sync", "--locked", "--dry-run"], false);
    }
}

#[test]
fn tree_keeps_equal_slugs_in_different_registries_separate() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    invoke(
        root,
        root,
        &["init", "--mc", "1.21.1", "--loader", "fabric"],
        true,
    );
    let mut lock = "version=1\n[minecraft]\nid='1.21.1'\nsha1=''\n".to_owned();
    for (pid, file) in [("alpha", "a.jar"), ("cf:123", "b.jar")] {
        lock.push_str(&format!("[[mods]]\nslug='same'\nproject_id='{pid}'\nversion_id=''\nfilename='{file}'\npath='mods'\nsha1=''\nurl=''\nname='demo'\nsize=1\ndeclared=true\n"));
    }
    fs::write(root.join("mcv.lock"), lock).unwrap();
    let tree = query(root, &["tree", "--json"]);
    let deps = tree["dependencies"].as_array().unwrap();
    assert_eq!(deps.len(), 2);
    assert!(
        deps.iter()
            .any(|item| item["slug"] == "cf:same" && item["filename"] == "b.jar")
    );
    assert!(
        deps.iter()
            .any(|item| item["slug"] == "same" && item["filename"] == "a.jar")
    );
}
