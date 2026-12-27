// Exercise the actual command parser, output streams and files in a private HOME.
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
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
fn combined_json_lists_every_registered_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for name in ["one", "two"] {
        let dir = root.join(name);
        fs::create_dir(&dir).unwrap();
        invoke(root, &dir, &["init", "--mc", "1.21.1"], true);
    }
    let all = query(root, &["list", "--json"]);
    let instances = query(root, &["list", "instances", "--json"]);
    assert_eq!(instances.as_array().unwrap().len(), 2);
    assert_eq!(all["instances"], instances);
}

#[test]
fn config_lists_active_options_without_proxy_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    invoke(root, root, &["config", "set", "log-level", "debug"], true);
    let output = invoke(
        root,
        root,
        &[
            "config",
            "set",
            "proxy-url",
            "http://user:test-password@example.invalid:8080",
        ],
        true,
    );
    assert!(!output.contains("test-password"));
    let cfg = query(root, &["config", "list", "--json"]);
    assert_eq!(cfg["log_level"], "debug");
    assert!(
        cfg["proxy_url"]
            .as_str()
            .unwrap()
            .contains("example.invalid")
    );
    assert!(!cfg.to_string().contains("test-password"));
    let text = invoke(root, root, &["config", "list"], true);
    assert!(text.contains("log-level = debug") && text.contains("proxy-url = http"));
    assert!(!text.contains("test-password"));
    assert_eq!(
        query(root, &["config", "get", "log-level", "--json"]),
        "debug"
    );
}

#[test]
fn doctor_distinguishes_broken_metadata_from_absent_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    invoke(root, root, &["init", "--mc", "1.21.1"], true);
    for file in ["mcv.lock", "mcv.toml"] {
        fs::write(root.join(file), "bad = [").unwrap();
        let report = query(root, &["doctor", "--json"]);
        assert_eq!(report["ok"], false);
        assert!(
            report["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i.as_str().unwrap().contains(file))
        );
        fs::remove_file(root.join(file)).unwrap();
    }
}

#[test]
fn cache_prune_keeps_pinned_loader_chain_and_dry_run_leaves_everything_alone() {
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
            "0.16.0",
        ],
        true,
    );
    let cache = root.join(".mcv/cache");
    let loader = "1.21.1-fabric-loader-0.16.0";
    let lib = "net/fabricmc/loader/0.16.0.jar";
    let profile = json!({"id":loader,"inheritsFrom":"1.21.1","libraries":[{"name":"net.fabricmc:loader:0.16.0","downloads":{"artifact":{"path":lib,"sha1":"","size":3,"url":"https://example.invalid/"}}}]});
    for id in ["1.21.1", loader, "unrelated"] {
        let path = cache.join("versions").join(id);
        fs::create_dir_all(&path).unwrap();
        let meta = if id == loader {
            profile.clone()
        } else {
            json!({"id":id})
        };
        fs::write(path.join(format!("{id}.json")), meta.to_string()).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
    }
    let jar = cache.join("libraries").join(lib);
    fs::create_dir_all(jar.parent().unwrap()).unwrap();
    fs::write(&jar, b"jar").unwrap();
    fs::File::open(&jar)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    let empty = cache.join("libraries/empty");
    fs::create_dir(&empty).unwrap();
    let registry = root.join(".mcv/instances.toml");
    let content = fs::read_to_string(&registry)
        .unwrap()
        .replace('[', "[\"/missing-instance-fixture\",");
    fs::write(&registry, &content).unwrap();
    invoke(root, root, &["cache", "prune", "--dry-run"], true);
    assert!(empty.is_dir() && cache.join("versions/unrelated").exists());
    assert_eq!(fs::read_to_string(&registry).unwrap(), content);
    invoke(root, root, &["cache", "prune"], true);
    assert!(!cache.join("versions/unrelated").exists());
    assert!(cache.join("versions/1.21.1").is_dir());
    assert!(cache.join("versions").join(loader).is_dir() && jar.is_file());
}

#[test]
fn import_export_preserves_client_overrides_and_protects_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut zip = zip::ZipWriter::new(fs::File::create(root.join("input.mrpack")).unwrap());
    let index=json!({"formatVersion":1,"game":"minecraft","versionId":"1","name":"local","dependencies":{"minecraft":"1.21.1"},"files":[]}).to_string();
    for (path, data) in [
        ("modrinth.index.json", index.as_str()),
        ("overrides/mods/common.jar", "both"),
        ("overrides/mods/a.jar", "shared"),
        ("client-overrides/mods/a.jar", "client"),
        ("client-overrides/mods/only.jar", "only"),
        ("overrides/config/shared.txt", "shared"),
        ("client-overrides/config/client.cfg", "client"),
        ("client-overrides/config/.user/settings.txt", "private"),
        ("client-overrides/config/a.bak", "backup"),
        ("overrides/user_jvm_args.txt", "client JVM options"),
        ("client-overrides/options.txt", "options"),
        ("overrides/extra/data.bin", "keep"),
    ] {
        zip.start_file(path, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(data.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
    invoke(root, root, &["install", "input.mrpack"], true);
    fs::write(root.join("config/client.cfg"), "edited").unwrap();
    invoke(root, root, &["export", "-o", "output.mrpack"], true);
    let zip = zip::ZipArchive::new(fs::File::open(root.join("output.mrpack")).unwrap()).unwrap();
    let names = zip.file_names().collect::<Vec<_>>();
    assert!(names.contains(&"overrides/mods/common.jar"));
    for path in ["config/client.cfg", "options.txt"] {
        assert!(
            names.contains(&format!("client-overrides/{path}").as_str()),
            "{names:?}"
        );
        assert!(!names.contains(&format!("overrides/{path}").as_str()));
    }
    assert!(names.contains(&"overrides/extra/data.bin"));
    let result = Command::new(env!("CARGO_BIN_EXE_mcvx"))
        .current_dir(root)
        .env("HOME", root)
        .env_remove("CURSEFORGE_API_KEY")
        .args(["export", "-o", "server.tar.gz"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
        fs::File::open(root.join("server.tar.gz")).unwrap(),
    ));
    let server_files = archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().into_owned())
        .collect::<Vec<_>>();
    assert!(server_files.contains(&"extra/data.bin".into()));
    assert!(server_files.contains(&"config/shared.txt".into()));
    assert!(!server_files.contains(&"config/client.cfg".into()));
    for excluded in [
        "config/.user/settings.txt",
        "config/a.bak",
        "user_jvm_args.txt",
    ] {
        assert!(!server_files.contains(&excluded.into()), "{server_files:?}");
    }
    for file in ["a.jar", "only.jar"] {
        assert!(
            names.contains(&format!("client-overrides/mods/{file}").as_str()),
            "{names:?}"
        );
        assert!(!names.contains(&format!("overrides/mods/{file}").as_str()));
    }
    for path in ["mcv.toml", "mcv.lock", "mods/common.jar", "extra/data.bin"] {
        let before = fs::read(root.join(path)).unwrap();
        invoke(root, root, &["export", "-o", path], false);
        assert_eq!(fs::read(root.join(path)).unwrap(), before);
    }
    let output = root.join("output.mrpack");
    let before = fs::read(&output).unwrap();
    fs::write(root.join("mods/only.jar"), b"changed").unwrap();
    invoke(root, root, &["export", "-o", "output.mrpack"], false);
    assert_eq!(fs::read(output).unwrap(), before);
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
#[cfg(unix)]
fn cache_prune_never_traverses_a_linked_root() {
    for dir in ["", "installers", "versions", "libraries"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let external = root.join("outside-cache");
        fs::create_dir_all(external.join("keep")).unwrap();
        fs::write(external.join("keep/file.tmp"), "untouched").unwrap();
        let mut link = root.join(".mcv/cache");
        if !dir.is_empty() {
            link.push(dir);
        }
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&external, &link).unwrap();
        invoke(root, root, &["cache", "prune", "--dry-run"], false);
        invoke(root, root, &["cache", "prune"], false);
        assert_eq!(
            fs::read_to_string(external.join("keep/file.tmp")).unwrap(),
            "untouched"
        );
    }
}

#[test]
fn unresolved_selector_does_not_prune_using_a_stale_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    invoke(
        root,
        root,
        &["init", "--mc", "1.20.x", "--loader", "fabric"],
        true,
    );
    fs::write(
        root.join("mcv.lock"),
        "version=1\n[minecraft]\nid='1.21.1'\nsha1=''\n[solve]\nminecraft_spec='latest-release'\n",
    )
    .unwrap();
    let cache = root.join(".mcv/cache/versions/1.20.6");
    fs::create_dir_all(&cache).unwrap();
    fs::File::open(&cache)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    invoke(root, root, &["cache", "prune"], true);
    assert!(cache.is_dir());
}

#[test]
fn unfinished_transaction_blocks_mutation_and_stale_targets_block_exports() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    invoke(root, root, &["init", "--mc", "1.21.1"], true);
    let lock = "superseded=['mods/old.jar']\nversion=1\n[minecraft]\nid='1.20.1'\nsha1=''\n";
    fs::write(root.join("mcv.lock"), lock).unwrap();
    for exe in [env!("CARGO_BIN_EXE_mcv"), env!("CARGO_BIN_EXE_mcvx")] {
        let result = Command::new(exe)
            .current_dir(root)
            .env("HOME", root)
            .env_remove("CURSEFORGE_API_KEY")
            .args(["export", "-o", "bundle"])
            .output()
            .unwrap();
        assert!(
            !result.status.success() && !root.join("bundle").exists(),
            "{result:?}"
        );
        assert!(String::from_utf8_lossy(&result.stderr).contains("1.20.1"));
    }
    fs::create_dir(root.join("mods")).unwrap();
    fs::write(root.join("mods/old.jar"), "old").unwrap();
    fs::create_dir(root.join(".mcv-upgrade-pending")).unwrap();
    invoke(root, root, &["sync"], false);
    assert_eq!(fs::read_to_string(root.join("mcv.lock")).unwrap(), lock);
    assert!(root.join("mods/old.jar").is_file());
    assert!(!root.join(".mcvx.lock").exists());
}

#[test]
fn failed_json_search_prints_no_progress_to_stdout() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    invoke(root, root, &["init", "--mc", "1.21.1"], true);
    // A local proxy rejects CONNECT, so the search cannot reach the registry.
    let proxy = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    invoke(root, root, &["config", "set", "proxy-url", &url], true);
    let (accepted, request) = std::sync::mpsc::channel();
    let responder = std::thread::spawn(move || {
        let (mut stream, _) = proxy.accept().unwrap();
        accepted.send(()).unwrap();
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
    });
    let stdout = invoke(root, root, &["search", "example", "--json"], false);
    request
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("the search should reach the loopback proxy");
    responder.join().unwrap();
    assert!(stdout.is_empty(), "{stdout:?}");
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
