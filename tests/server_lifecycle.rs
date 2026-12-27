#![cfg(unix)]

use sha1::{Digest, Sha1};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};

fn invoke(root: &Path, args: &[&str]) -> Output {
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    Command::new(env!("CARGO_BIN_EXE_mcvx"))
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", &home)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap()
}

fn fails(root: &Path, args: &[&str], message: &str) {
    let result = invoke(root, args);
    assert!(!result.status.success(), "{args:?}: {result:?}");
    assert!(
        String::from_utf8_lossy(&result.stderr).contains(message),
        "{args:?}: {result:?}"
    );
}

const LOCK: &str = "version=1\n[minecraft]\nid='1.21.1'\nsha1=''\n";
const INSTANCE: &str =
    "[instance]\nname='test'\nminecraft='1.21.1'\nloader='fabric'\nloader_version='0.16.9'\n";

#[test]
fn failed_install_does_not_publish_overrides_or_pack_eula() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut pack = zip::ZipWriter::new(fs::File::create(root.join("fixture.mrpack")).unwrap());
    // This fails loader validation locally after extraction, before a network request.
    for (name, content) in [
        (
            "modrinth.index.json",
            r#"{"dependencies":{"minecraft":"invalid version"},"files":[]}"#,
        ),
        ("overrides/config/a", "changed"),
        ("server-overrides/eula.txt", "eula=true"),
    ] {
        pack.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        pack.write_all(content.as_bytes()).unwrap();
    }
    pack.finish().unwrap();
    let existing = root.join("existing");
    fs::create_dir_all(existing.join("config")).unwrap();
    fs::write(existing.join("config/a"), "user").unwrap();
    fs::write(existing.join("eula.txt"), "eula=false").unwrap();
    fails(
        root,
        &["install", "fixture.mrpack", "-o", "existing"],
        "new or empty directory",
    );
    assert_eq!(
        fs::read_to_string(existing.join("config/a")).unwrap(),
        "user"
    );
    assert_eq!(
        fs::read_to_string(existing.join("eula.txt")).unwrap(),
        "eula=false"
    );

    fs::create_dir(root.join("empty")).unwrap();
    fails(
        root,
        &["install", "fixture.mrpack", "-o", "empty"],
        "Invalid Minecraft",
    );
    assert_eq!(fs::read_dir(root.join("empty")).unwrap().count(), 0);
    assert!(!root.join("home/.mcv/instances.toml").exists());
}

#[test]
fn init_rejects_missing_exact_build_before_fetching_metadata() {
    let temp = tempfile::tempdir().unwrap();
    for loader in ["forge", "quilt"] {
        fails(
            temp.path(),
            &["init", "--mc", "1.21.1", "--loader", loader],
            "--loader-version",
        );
        fails(
            temp.path(),
            &["init", "--loader", loader, "--loader-version", "latest"],
            "--loader-version",
        );
    }
}

#[test]
fn run_requires_matching_metadata_and_forwards_hyphenated_jvm_args() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    // Synthetic fixtures only. Echo stands in for the JVM.
    fs::write(root.join("eula.txt"), "eula=true\neula=false").unwrap();
    fails(root, &["run"], "must accept");
    fs::write(root.join("eula.txt"), "eula=true").unwrap();
    fs::write(root.join("server.jar"), "dummy").unwrap();
    let launch = root.join(".mcvx-launch.toml");
    fails(root, &["run"], "No managed server launch description");
    let valid = r#"
version = 1
minecraft = "1.21.1"
loader = "fabric"
loader_version = "0.16.9"
java = "/bin/echo"
memory = "4G"
[target]
kind = "jar"
path = "server.jar"
"#;
    fs::write(&launch, valid).unwrap();
    fails(root, &["run"], "mcv.toml");
    fs::write(root.join("mcv.toml"), INSTANCE).unwrap();
    fails(root, &["run"], "mcv.lock");
    fs::write(
        root.join("mcv.lock"),
        LOCK.replace("version=1", "version=2"),
    )
    .unwrap();
    fails(root, &["run"], "Unsupported mcv.lock");
    for bad in [
        LOCK.replace("1.21.1", "1.20.1"),
        LOCK.replace("1.21.1", ""),
        format!("{LOCK}[solve]\nloader='forge'\n"),
    ] {
        fs::write(root.join("mcv.lock"), &bad).unwrap();
        fails(root, &["run"], "does not match");
        assert_eq!(fs::read_to_string(root.join("mcv.lock")).unwrap(), bad);
    }
    fs::write(root.join("mcv.lock"), LOCK).unwrap();
    for bad in [
        INSTANCE.replace("1.21.1", "1.20.1"),
        INSTANCE.replace("1.21.1", ""),
        INSTANCE.replace("fabric", "quilt"),
        INSTANCE.replace("0.16.9", "0.16.10"),
        format!("{INSTANCE}[dependencies]\nmissing = '*'\n"),
    ] {
        fs::write(root.join("mcv.toml"), bad).unwrap();
        fails(root, &["run"], "does not match");
    }
    fs::write(root.join("mcv.toml"), INSTANCE).unwrap();
    fs::write(root.join("another.jar"), "unrelated").unwrap();
    for (bad, reason) in [
        (valid.replace("0.16.9", "0.16.10"), "does not match"),
        (valid.replace("0.16.9", ""), "Invalid Minecraft"),
        (valid.replace("1.21.1", ""), "Invalid Minecraft"),
        (valid.replace("server.jar", "another.jar"), "does not match"),
    ] {
        fs::write(&launch, bad).unwrap();
        fails(root, &["run"], reason);
        assert_eq!(fs::read_to_string(root.join("mcv.lock")).unwrap(), LOCK);
    }
    fs::write(&launch, valid).unwrap();
    fs::write(
        root.join("mcv.lock"),
        format!("superseded=['eula.txt']\n{LOCK}"),
    )
    .unwrap();
    fails(root, &["run"], "cannot manage eula.txt");
    assert_eq!(
        fs::read_to_string(root.join("eula.txt")).unwrap(),
        "eula=true"
    );
    fs::write(root.join("mcv.lock"), LOCK).unwrap();
    for (args, headless) in [
        (vec!["run"], true),
        (vec!["run", "--nogui"], true),
        (vec!["run", "--nogui", "true"], true),
        (
            vec![
                "run",
                "--nogui=false",
                "--jvm-args",
                "-Ddemo=1",
                "--jvm-args=-Dother=2",
            ],
            false,
        ),
    ] {
        let result = invoke(root, &args);
        assert!(result.status.success(), "{result:?}");
        let out = String::from_utf8(result.stdout).unwrap();
        assert_eq!(out.contains("server.jar nogui"), headless, "{out}");
        if !headless {
            assert!(out.contains("-Ddemo=1 -Dother=2 -jar server.jar"), "{out}");
        }
    }
}

#[test]
fn mod_sync_cannot_replace_or_remove_server_launch_artifacts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let unix = "libraries/net/minecraftforge/forge/1.21.1-52.0.0/unix_args.txt";
    let windows = "libraries/net/minecraftforge/forge/1.21.1-52.0.0/win_args.txt";
    let fixture = [
        (
            "fabric",
            "0.16.9",
            "kind='jar'\npath='server.jar'".to_owned(),
            vec!["server.jar", "start.sh", "start.bat"],
        ),
        (
            "forge",
            "52.0.0",
            format!("kind='args'\njvm='user_jvm_args.txt'\nunix='{unix}'\nwindows='{windows}'"),
            vec!["user_jvm_args.txt", unix, windows, "run.sh", "run.bat"],
        ),
    ];
    fs::write(root.join("eula.txt"), "eula=true").unwrap();
    for (loader, version, target, files) in fixture {
        let instance = INSTANCE
            .replace("fabric", loader)
            .replace("0.16.9", version);
        fs::write(root.join("mcv.toml"), &instance).unwrap();
        let record = format!(
            "version=1\nminecraft='1.21.1'\nloader='{loader}'\nloader_version='{version}'\njava='/bin/echo'\nmemory='4G'\n[target]\n{target}\n"
        );
        for name in &files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "keep").unwrap();
        }
        for name in files {
            let (parent, filename) = name.rsplit_once('/').unwrap_or(("", name));
            for lock in [
                format!("superseded=['{name}']\n{LOCK}"),
                format!(
                    "{LOCK}[[mods]]\nslug='bad'\nproject_id=''\nversion_id=''\nname='bad'\npath='{parent}'\nfilename='{filename}'\nsize=4\nsha1=''\nurl=''\nside='client'\n"
                ),
            ] {
                fs::write(root.join("mcv.lock"), &lock).unwrap();
                // A fresh init has no launch record to identify the server yet.
                let launch = root.join(".mcvx-launch.toml");
                if launch.exists() {
                    fs::remove_file(&launch).unwrap();
                }
                fails(root, &["init"], "cannot manage server startup files");
                fs::write(&launch, &record).unwrap();
                fails(root, &["run"], "cannot manage server startup files");
                assert_eq!(fs::read_to_string(root.join(name)).unwrap(), "keep");
                assert_eq!(fs::read_to_string(root.join("mcv.lock")).unwrap(), lock);
                assert_eq!(fs::read_to_string(root.join("mcv.toml")).unwrap(), instance);
                assert_eq!(fs::read_to_string(&launch).unwrap(), record);
            }
        }
    }
}

#[test]
fn export_protects_inputs_and_requires_matching_local_server_files() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let archive = root.join("example.tar.gz");
    fs::write(&archive, "previous").unwrap();
    fs::write(root.join("mcv.toml"), INSTANCE).unwrap();
    let hash = hex::encode(Sha1::digest(b"good"));
    let local = format!(
        r#"{LOCK}[[mods]]
slug = "local"
project_id = ""
version_id = ""
name = "local"
filename = "local.jar"
path = "mods"
size = 4
sha1 = "{hash}"
url = ""
"#
    );
    fs::write(root.join("mcv.lock"), &local).unwrap();
    let args = ["export", "-o", "example.tar.gz"];
    fails(root, &args, "Missing local server file");
    fs::create_dir(root.join("mods")).unwrap();
    fs::write(root.join("mods/local.jar"), "oops").unwrap();
    fails(root, &args, "SHA-1");
    assert_eq!(fs::read_to_string(&archive).unwrap(), "previous");
    fs::write(root.join("mods/local.jar"), "good").unwrap();
    fs::create_dir(root.join("survival")).unwrap();
    fs::write(root.join("survival/level.dat"), "user").unwrap();
    std::os::unix::fs::symlink(root.join("mods"), root.join("alias")).unwrap();
    for path in [
        "mcv.toml",
        "./mcv.lock",
        "nested/../mcv.lock",
        "mods/local.jar",
        "alias/local.jar",
        "config/sub/archive",
        "overrides/config/a",
        "saves/world/a",
        "world/level.dat",
        "survival/region/r.0.0.mca",
    ] {
        fails(root, &["export", "-o", path], "overlaps");
    }
    assert_eq!(fs::read_to_string(root.join("mcv.lock")).unwrap(), local);
    assert_eq!(
        fs::read_to_string(root.join("mods/local.jar")).unwrap(),
        "good"
    );
    assert!(!root.join("config").exists());

    fs::create_dir(root.join("config")).unwrap();
    fs::write(root.join("config/online.jar"), "registry artifact").unwrap();
    let remote = local
        .strip_prefix(LOCK)
        .unwrap()
        .replace("local.jar", "online.jar")
        .replace("\"mods\"", "\"config\"")
        .replace("url = \"\"", "url = \"https://example.invalid/online.jar\"");
    fs::write(root.join("mcv.lock"), format!("{local}{remote}")).unwrap();
    let result = invoke(root, &args);
    assert!(result.status.success(), "{result:?}");
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(
        fs::File::open(&archive).unwrap(),
    ));
    let names: Vec<_> = tar
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().into_owned())
        .collect();
    assert!(names.iter().any(|p| p == Path::new("mods/local.jar")));
    assert!(!names.iter().any(|p| p == Path::new("config/online.jar")));

    fs::remove_file(root.join("mods/local.jar")).unwrap();
    for filter in ["server_env = 'unsupported'", "side = 'client'"] {
        fs::write(root.join("mcv.lock"), format!("{local}{filter}\n")).unwrap();
        let result = invoke(root, &args);
        assert!(result.status.success(), "{result:?}");
    }
}
