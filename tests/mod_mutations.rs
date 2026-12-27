#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output};

const LOCK: &str = "version=1\n[minecraft]\nid='1.21.1'\nsha1=''\n";

fn fixture(deps: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    for dir in ["home", "mods", "incoming"] {
        fs::create_dir(root.path().join(dir)).unwrap();
    }
    fs::write(
        root.path().join("mcv.toml"),
        format!(
            "[instance]\nname='test'\nminecraft='1.21.1'\nloader='fabric'\n[dependencies]\n{deps}"
        ),
    )
    .unwrap();
    root
}

fn invoke(root: &Path, args: &[&str], success: bool) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_mcv"))
        .current_dir(root)
        .env("HOME", root.join("home"))
        .env_remove("CURSEFORGE_API_KEY")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(output.status.success(), success, "{args:?}: {output:?}");
    output
}

fn read(root: &Path, file: &str) -> toml::Value {
    toml::from_str(&fs::read_to_string(root.join(file)).unwrap()).unwrap()
}

fn entry(slug: &str, project: &str, path: &str, name: &str) -> String {
    format!(
        "[[mods]]\nslug='{slug}'\nname='{slug}'\nproject_id='{project}'\nversion_id='1'\n\
        filename='{name}'\npath='{path}'\nsize=3\nsha1=''\nurl=''\ndeclared={}\n",
        !project.is_empty()
    )
}

#[test]
fn adding_a_jar_in_place_is_idempotent_and_a_matching_source_can_restore_it() {
    let temp = fixture("");
    let dir = temp.path();
    let installed = dir.join("mods/local.jar");
    let incoming = dir.join("incoming/local.jar");
    fs::write(&installed, b"abc").unwrap();
    let add = ["add", "mods/local.jar", "--no-fetch"];
    invoke(dir, &add, true);
    invoke(dir, &add, true);
    assert_eq!(fs::read(&installed).unwrap(), b"abc");
    let lock = read(dir, "mcv.lock");
    let mods = lock["mods"].as_array().unwrap();
    assert_eq!(mods.len(), 1);
    assert_eq!(mods[0]["size"].as_integer(), Some(3));
    assert_eq!(
        mods[0]["sha1"].as_str(),
        Some("a9993e364706816aba3e25717850c26c9cd0d89d")
    );

    let add = ["add", "incoming/local.jar", "--no-fetch"];
    fs::write(&incoming, b"different").unwrap();
    invoke(dir, &add, false);
    assert_eq!(fs::read(&installed).unwrap(), b"abc");
    assert_eq!(read(dir, "mcv.lock"), lock);
    fs::remove_file(&installed).unwrap();
    invoke(dir, &add, false);
    assert!(!installed.exists());
    fs::write(&incoming, b"abc").unwrap();
    invoke(dir, &add, true);
    assert_eq!(fs::read(&installed).unwrap(), b"abc");
    assert_eq!(read(dir, "mcv.lock"), lock);
    invoke(dir, &["verify"], true);
    invoke(dir, &["sync", "--locked"], true);
}

#[test]
fn adding_local_files_validates_the_entire_lock_and_destination_before_copying() {
    let temp = fixture("");
    let dir = temp.path();
    let incoming = dir.join("incoming/a.jar");
    let installed = dir.join("mods/a.jar");
    fs::write(&incoming, b"abc").unwrap();
    let add = ["add", "incoming/a.jar", "--no-fetch"];
    let lock = dir.join("mcv.lock");
    for invalid in [
        "malformed",
        &format!("{LOCK}{}", entry("", "", "mods", "A.jar")),
    ] {
        fs::write(&lock, invalid).unwrap();
        invoke(dir, &add, false);
        assert!(!installed.exists());
        assert_eq!(fs::read_to_string(&lock).unwrap(), invalid);
    }
    fs::write(&lock, LOCK).unwrap();
    let outside = dir.join("unrelated");
    fs::write(&outside, "original").unwrap();
    symlink(&outside, &installed).unwrap();
    invoke(dir, &add, false);
    assert_eq!(fs::read_to_string(&outside).unwrap(), "original");
    assert_eq!(fs::read_to_string(&lock).unwrap(), LOCK);
    fs::remove_file(&installed).unwrap();
    invoke(dir, &add, true);
    assert_eq!(fs::read(&installed).unwrap(), b"abc");
}

#[test]
fn offline_local_add_does_not_resolve_a_selector_or_process_unrelated_repairs() {
    let temp = fixture("");
    let dir = temp.path();
    fs::write(
        dir.join("mcv.toml"),
        "[instance]\nname='test'\nminecraft='latest-release'\nloader='fabric'\n",
    )
    .unwrap();
    let missing = entry("missing", "", "mods", "missing.jar");
    let lock = format!("superseded=['mods/old.jar']\n{LOCK}{missing}");
    fs::write(dir.join("mcv.lock"), lock).unwrap();
    fs::write(dir.join("mods/old.jar"), "old").unwrap();
    fs::write(dir.join("incoming/a.jar"), "abc").unwrap();
    invoke(dir, &["add", "incoming/a.jar", "--no-fetch"], true);
    let result = read(dir, "mcv.lock");
    assert_eq!(result["mods"].as_array().unwrap().len(), 2);
    assert_eq!(result["superseded"][0].as_str(), Some("mods/old.jar"));
    assert_eq!(fs::read(dir.join("mods/old.jar")).unwrap(), b"old");
    assert_eq!(fs::read(dir.join("mods/a.jar")).unwrap(), b"abc");
    assert!(!dir.join("mods/missing.jar").exists());
}

#[test]
fn removal_resolves_a_registry_or_a_unique_filename_and_keeps_the_other_source() {
    for target in ["cf:jei", "curseforge:123", "two.jar"] {
        let temp = fixture("jei='*'\n'cf:jei'='*'\n");
        let dir = temp.path();
        let mr = entry("jei", "mrjei", "mods", "one.jar");
        let cf = entry("jei", "cf:123", "mods", "two.jar");
        fs::write(dir.join("mcv.lock"), format!("{LOCK}{mr}{cf}")).unwrap();
        fs::write(dir.join("mods/one.jar"), "one").unwrap();
        fs::write(dir.join("mods/two.jar"), "two").unwrap();
        invoke(dir, &["remove", target], true);
        assert!(dir.join("mods/one.jar").exists());
        assert!(!dir.join("mods/two.jar").exists());
        let deps = read(dir, "mcv.toml");
        assert_eq!(deps["dependencies"].as_table().unwrap().len(), 1);
        assert_eq!(deps["dependencies"]["jei"].as_str(), Some("*"));
        let lock = read(dir, "mcv.lock");
        assert_eq!(lock["mods"].as_array().unwrap().len(), 1);
        assert_eq!(lock["mods"][0]["project_id"].as_str(), Some("mrjei"));
        let output = invoke(dir, &["lock", "--check", "--json"], true);
        let state: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(state["state"], "current");
    }
}

#[test]
fn removing_a_project_attachment_keeps_its_declared_artifact_and_edges() {
    let temp = fixture("root='*'\nlib='*'\n");
    let dir = temp.path();
    let root = entry("root", "mrroot", "mods", "root.jar");
    let main = entry("lib", "mrlib", "mods", "lib.jar");
    let extra =
        entry("lib", "mrlib", "extras", "lib.jar").replace("declared=true", "declared=false");
    let lock = format!("{LOCK}{root}dependencies=['lib']\n{main}{extra}");
    fs::write(dir.join("mcv.lock"), lock).unwrap();
    fs::create_dir(dir.join("extras")).unwrap();
    fs::write(dir.join("mods/root.jar"), "abc").unwrap();
    fs::write(dir.join("mods/lib.jar"), "lib").unwrap();
    fs::write(dir.join("extras/lib.jar"), "aux").unwrap();
    let original = fs::read(dir.join("mcv.toml")).unwrap();
    invoke(dir, &["remove", "extras/lib.jar"], true);
    assert_eq!(fs::read(dir.join("mcv.toml")).unwrap(), original);
    assert_eq!(fs::read(dir.join("mods/lib.jar")).unwrap(), b"lib");
    assert!(!dir.join("extras/lib.jar").exists());
    let result = read(dir, "mcv.lock");
    assert_eq!(result["mods"].as_array().unwrap().len(), 2);
    assert_eq!(result["mods"][0]["dependencies"][0].as_str(), Some("lib"));
    assert_eq!(result["mods"][1]["declared"].as_bool(), Some(true));
    let output = invoke(dir, &["lock", "--check", "--json"], true);
    let state: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(state["state"], "current");
}

#[test]
fn ambiguous_files_and_required_dependencies_cannot_be_removed() {
    let temp = fixture("root='*'\n'cf:dep'='*'\n");
    let dir = temp.path();
    let root = entry("root", "mrroot", "mods", "root.jar");
    let dep = entry("dep", "cf:456", "mods", "dep.jar");
    let first = entry("local", "", "a/config", "file.txt");
    let second = entry("local", "", "b/config", "file.txt");
    let lock = format!("{LOCK}{root}dependencies=['cf:dep']\n{dep}{first}{second}");
    let declaration = fs::read(dir.join("mcv.toml")).unwrap();
    fs::write(dir.join("mcv.lock"), &lock).unwrap();
    for path in ["mods/dep.jar", "a/config/file.txt", "b/config/file.txt"] {
        let file = dir.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "abc").unwrap();
    }
    for target in ["file.txt", "local", "cf:dep", "dep.jar"] {
        invoke(dir, &["remove", target], false);
        assert_eq!(fs::read_to_string(dir.join("mcv.lock")).unwrap(), lock);
        assert_eq!(fs::read(dir.join("mcv.toml")).unwrap(), declaration);
        assert!(dir.join("mods/dep.jar").exists());
        assert!(dir.join("a/config/file.txt").exists());
        assert!(dir.join("b/config/file.txt").exists());
    }
    invoke(dir, &["remove", "a/config/file.txt"], true);
    assert!(!dir.join("a/config/file.txt").exists());
    assert!(dir.join("b/config/file.txt").exists());
    assert_eq!(read(dir, "mcv.lock")["mods"].as_array().unwrap().len(), 3);
}

#[test]
fn failed_deletion_rolls_back_earlier_files_and_sync_retries() {
    let temp = fixture("");
    let dir = temp.path();
    let old = dir.join("mods/old.jar");
    let last = dir.join("incoming/last.jar");
    let lock = format!("superseded=['mods/old.jar','incoming/last.jar']\n{LOCK}");
    fs::write(dir.join("mcv.lock"), &lock).unwrap();
    fs::write(&old, "one").unwrap();
    fs::write(&last, "two").unwrap();
    let parent = last.parent().unwrap();
    fs::set_permissions(parent, fs::Permissions::from_mode(0o555)).unwrap();
    // Privileged runners can rename from read-only directories.
    if fs::File::create_new(parent.join("probe")).is_err() {
        invoke(dir, &["sync"], false);
        assert_eq!(fs::read_to_string(dir.join("mcv.lock")).unwrap(), lock);
        assert_eq!(fs::read_to_string(&old).unwrap(), "one");
        assert_eq!(fs::read_to_string(&last).unwrap(), "two");
    }
    fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
    invoke(dir, &["sync"], true);
    assert!(!old.exists() && !last.exists());
    assert!(read(dir, "mcv.lock").get("superseded").is_none());

    // Both files might already be gone after a manual cleanup.
    fs::write(dir.join("mcv.lock"), &lock).unwrap();
    invoke(dir, &["sync", "--dry-run"], true);
    assert_eq!(fs::read_to_string(dir.join("mcv.lock")).unwrap(), lock);
    invoke(dir, &["sync"], true);
    assert!(read(dir, "mcv.lock").get("superseded").is_none());
}
