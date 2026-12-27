use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod};
use crate::mc::index::{self, Budget, MetadataCache};
use crate::mc::modrinth;
use crate::mc::modsync::{ModSync, SideFilter};
use crate::mc::resolve::{Declared, Prerelease, Target, Upgrade};
use crate::net::download::Downloader;
use crate::util;

/// A jar handed over directly, and what a registry says about its bytes.
struct LocalJar {
    /// The original source. Never copy into the instance before validating the plan.
    path: PathBuf,
    /// The name it keeps inside the instance. The bytes are already here, so renaming them to the
    /// registry's convention would only force a pointless re-download.
    filename: String,
    subdir: String,
    sha1: String,
}

/// How a registry answered a question about these bytes.
///
/// Three values, not two: a lookup that *failed* is not the same as a registry saying it has never
/// seen the file, and the summary the user reads must not turn the first into the second.
enum Identified {
    /// A registry claims these bytes, and this is the version they are.
    Claimed(Box<(index::CachedProject, modrinth::Version)>),
    /// Every registry that could answer was asked, and none of them knows the file.
    Unclaimed,
    /// At least one lookup failed, so nobody has established that the file is unknown.
    Unknown,
}

pub async fn run(
    target: String,
    r#type: Option<&str>,
    no_deps: bool,
    no_save: bool,
    no_fetch: bool,
) -> Result<()> {
    let dir = std::env::current_dir()?;
    let _guard = crate::server_pack::utils::OutputLock::acquire(&dir)?;
    let inst = Instance::load(&dir)?;
    let mut lock = Lock::load_or_new(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);
    let cache = MetadataCache::new();
    let local = read_local(&dir, &target, r#type)?;
    if let Some(jar) = &local {
        if lock.minecraft.id.is_empty()
            && !crate::mc::version::is_selector(&inst.instance.minecraft)
        {
            lock.minecraft.id.clone_from(&inst.instance.minecraft);
        }
        if let Some(index) = lock
            .mods
            .iter()
            .position(|m| m.path == jar.subdir && m.sha1.eq_ignore_ascii_case(&jar.sha1))
        {
            let existing = &lock.mods[index];
            let dest = existing.destination(&dir)?;
            if !dest.try_exists()? {
                ModSync::install_local(&dl, &dir, lock, index, &jar.path).await?;
                util::info(format!("restored {}", dest.display()));
            } else if util::sha1_file(&dest)?.eq_ignore_ascii_case(&jar.sha1) {
                util::info(format!(
                    "{} is already installed as {}",
                    jar.filename, existing.filename
                ));
            } else {
                bail!(
                    "existing file {} differs from the lock; check it before adding",
                    dest.display()
                );
            }
            return Ok(());
        }
        if lock
            .mods
            .iter()
            .any(|m| m.path == jar.subdir && m.filename == jar.filename)
        {
            bail!("{} is already managed with different content", jar.filename);
        }
        if no_fetch {
            record_local(&dl, &dir, lock, jar).await?;
            util::info(format!("added local file: {} (--no-fetch)", jar.filename));
            return Ok(());
        }
    }

    let target_spec = Target {
        minecraft: crate::mc::version::solve_minecraft(&dl, &inst.instance.minecraft, &lock)
            .await?,
        loader: inst.instance.loader.clone(),
        prerelease: Prerelease::IfNecessary,
        exclude_newer: None,
        upgrade: Upgrade::None,
        with_dependencies: !no_deps,
    };

    // A local file only participates in resolution when its bytes were identified.
    let (project, identified) = match local.as_ref() {
        Some(jar) => match identify(&dl, &cache, jar, Some(&target_spec)).await {
            Identified::Claimed(pair) => {
                let (project, version) = *pair;
                (project, Some((jar, version)))
            }
            outcome => {
                record_local(&dl, &dir, lock, jar).await?;
                if matches!(outcome, Identified::Unclaimed) {
                    util::info(format!(
                        "added local file: {} (no registry claims these bytes)",
                        jar.filename
                    ));
                } else {
                    util::warn(format!(
                        "added local file: {} (could not be identified: a lookup failed)",
                        jar.filename
                    ));
                }
                return Ok(());
            }
        },
        None => {
            let (source, key) = crate::mc::source::parse_project(&target);
            let entry = match index::project_meta(&dl, &cache, &key, Some(&target_spec)).await {
                Ok(entry) => entry,
                Err(e) => bail!("'{target}' is not in the index ({}): {e}", source.as_str()),
            };
            if entry.slug != key {
                util::info(format!("resolved '{target}' to '{}'", entry.slug));
            }
            (entry, None)
        }
    };
    // What this project answers to in a declaration, which for a non-default registry is the
    // qualified key: `jei` alone means Modrinth, and this project may not be that.
    let declared_key = crate::mc::source::qualify(
        crate::mc::source::parse_project(&project.project_id).0,
        &project.slug,
    );

    let already_declared = inst.dependencies.keys().any(|key| {
        let key = crate::mc::source::canonical(key);
        key == declared_key || key == project.project_id
    });
    let mut declared_inst = inst.clone();
    if !already_declared {
        declared_inst
            .dependencies
            .insert(declared_key.clone(), "*".to_string());
    }

    // The version the user handed over is the version to keep: showing it to the resolver as the
    // current lock is what stops the minimum-change rule from moving the project to whatever is
    // newest and leaving the file they chose as a superseded one.
    let mut solve_lock = lock.clone();
    if let Some((jar, version)) = &identified {
        if !fits_target(version, &target_spec) {
            util::warn(format!(
                "{} is {} for {} / {}, which this instance ({} / {}) does not run; the resolution will pick another version",
                jar.filename,
                version.version_number,
                version.game_versions.join(" "),
                version.loaders.join(" "),
                target_spec.minecraft,
                target_spec.loader,
            ));
        }
        // The bytes the user handed over are the version to keep, so an entry the lock already had
        // for this project is replaced rather than joined: alongside it, the resolver would find
        // the older one first and the file they chose would stay unowned.
        solve_lock
            .mods
            .retain(|m| !m.keys().contains(&declared_key));
        solve_lock
            .mods
            .push(locked_from_version(&project, version, jar));
    }

    let declared: Vec<Declared> = declared_inst
        .dependencies
        .iter()
        .map(|(slug, range)| Declared {
            project: slug.clone(),
            requirement: super::lock::parse_requirement(range),
        })
        .collect();

    let mut installed = index::installed_facts(&dir, &lock);
    if let Some((jar, _)) = &identified
        && let Ok(facts) = crate::mc::jarfacts::read_cached(&jar.sha1, &jar.path)
    {
        installed.push(index::InstalledArtifact {
            sha1: jar.sha1.clone(),
            project: project.project_id.clone(),
            slug: project.slug.clone(),
            facts,
        });
    }
    let budget = match no_fetch {
        true => Budget::cached_only(),
        false => Budget::default(),
    };
    let resolution = index::solve(
        &dl,
        &cache,
        &target_spec,
        &declared,
        &solve_lock,
        installed,
        budget,
    )
    .await?;
    let mut plan = crate::mc::plan::TargetPlan::new(
        &lock,
        resolution,
        &target_spec,
        super::lock::instance_side(&dir),
    );
    super::lock::report(&plan, &target_spec, false);
    if !plan.complete {
        bail!("'{declared_key}' was not added");
    }

    let install_only = no_save || identified.is_some();
    let selected = plan
        .mods
        .iter_mut()
        .find(|m| m.project_id == project.project_id)
        .with_context(|| format!("'{declared_key}' missing from the resolution"))?;
    selected.declared = already_declared || !install_only;
    let what = match &identified {
        Some((jar, _)) if selected.sha1.eq_ignore_ascii_case(&jar.sha1) => {
            selected.filename = jar.filename.clone();
            selected.path = jar.subdir.clone();
            format!(
                "{} as '{declared_key}' {}",
                jar.filename, selected.version_number
            )
        }
        Some(_) => format!(
            "mod '{declared_key}' {} ({})",
            selected.version_number, selected.filename
        ),
        None => format!("mod '{declared_key}'"),
    };

    let prepared =
        super::lock::prepare_lock(&dir, &declared_inst, lock.clone(), &plan, &target_spec).await?;
    let sync_plan = ModSync::plan_sync(&dir, &prepared, SideFilter::All)?;
    for job in &sync_plan.to_download {
        if job.dest.try_exists()?
            && !lock
                .mods
                .iter()
                .any(|m| m.destination(&dir).is_ok_and(|path| path == job.dest))
        {
            bail!(
                "refusing to overwrite an unmanaged file: {}",
                job.dest.display()
            );
        }
    }
    let declaration = (!install_only && !already_declared).then_some(&declared_inst);
    let source = local
        .as_ref()
        .map(|jar| (jar.path.as_path(), jar.sha1.as_str()));
    let report = ModSync::apply_changes(&dl, &dir, &sync_plan, declaration, source).await?;

    let del_note = if report.deleted > 0 {
        format!(" ({} obsolete files removed)", report.deleted)
    } else {
        String::new()
    };
    let reused_note = match report.reused {
        0 => String::new(),
        n => format!(", {n} reused from the resolver cache"),
    };
    crate::util::info(format!(
        "added {what} ({} files downloaded{reused_note}, {} total active mods){del_note}",
        report.downloaded, report.target_mod_count
    ));
    Ok(())
}

/// Inspect the source and destination without changing either one.
fn read_local(dir: &Path, target: &str, r#type: Option<&str>) -> Result<Option<LocalJar>> {
    let p = PathBuf::from(target);
    if !p.try_exists()? {
        if p.is_absolute() || p.components().count() > 1 {
            bail!("local file not found: {}", p.display());
        }
        return Ok(None);
    }
    if !p.is_file() {
        bail!("expected a regular local file: {}", p.display());
    }
    // The type names are singular on the CLI; Minecraft's directories are plural
    let subdir = match r#type {
        Some("resourcepack") | Some("resourcepacks") => "resourcepacks",
        Some("shader") | Some("shaderpack") | Some("shaderpacks") => "shaderpacks",
        _ => "mods",
    };
    let filename = p
        .file_name()
        .and_then(|name| name.to_str())
        .context("invalid file name")?
        .to_owned();
    let relative =
        crate::server_pack::utils::validate_relative_path(&format!("{subdir}/{filename}"))?;
    let dest = crate::server_pack::utils::checked_destination(dir, &relative)?;
    let sha1 = util::sha1_file(&p)?;
    if dest.try_exists()? && util::sha1_file(&dest)? != sha1 {
        bail!("refusing to overwrite a different file: {}", dest.display());
    }
    Ok(Some(LocalJar {
        path: p,
        filename,
        subdir: subdir.to_string(),
        sha1,
    }))
}

/// Ask the registries what these bytes are.
///
async fn identify(
    dl: &Downloader,
    cache: &MetadataCache,
    jar: &LocalJar,
    target: Option<&Target>,
) -> Identified {
    let mut failed = false;
    match modrinth::version_by_hash(dl, &jar.sha1).await {
        // The lookup is *by* this hash, and the answer is checked against it anyway: a registry, or
        // whatever sits in front of one, must not be able to name these bytes as some other file.
        Ok(Some(version)) if version_carries(&version, &jar.sha1) => {
            return claim(dl, cache, jar, version, target).await;
        }
        Ok(Some(version)) => {
            util::warn(format!(
                "Modrinth answered with version {}, whose files do not include {}; ignoring it",
                version.id, jar.sha1
            ));
            failed = true;
        }
        Ok(None) => {}
        Err(e) => {
            util::warn(format!(
                "could not identify {} on Modrinth: {e:#}",
                jar.filename
            ));
            failed = true;
        }
    }

    // Modrinth does not know these bytes. CurseForge might — and both of its routes answer a
    // fingerprint lookup now, so having a key is not what decides whether asking is possible.
    if dl.curseforge.capabilities().hash_lookup {
        match std::fs::read(&jar.path) {
            Ok(bytes) => {
                match crate::mc::curseforge::identify_by_bytes(dl, &bytes, &jar.sha1).await {
                    Ok(Some(version)) => return claim(dl, cache, jar, version, target).await,
                    Ok(None) => {}
                    Err(e) => {
                        util::warn(format!(
                            "could not identify {} on CurseForge: {e:#}",
                            jar.filename
                        ));
                        failed = true;
                    }
                }
            }
            Err(e) => {
                util::warn(format!("could not read {}: {e:#}", jar.path.display()));
                failed = true;
            }
        }
    }

    match failed {
        true => Identified::Unknown,
        false => Identified::Unclaimed,
    }
}

/// Whether a version's own files include the hash these bytes have.
fn version_carries(version: &modrinth::Version, sha1: &str) -> bool {
    version.files.iter().any(|f| {
        f.hashes
            .get("sha1")
            .is_some_and(|h| h.eq_ignore_ascii_case(sha1))
    })
}

/// Name the project whose metadata the version belongs to.
async fn claim(
    dl: &Downloader,
    cache: &MetadataCache,
    jar: &LocalJar,
    version: modrinth::Version,
    target: Option<&Target>,
) -> Identified {
    let source = crate::mc::source::parse_project(&version.project_id).0;
    match index::project_meta(dl, cache, &version.project_id, target).await {
        Ok(project) => {
            util::info(format!(
                "{} is {} {} ({})",
                jar.filename,
                project.slug,
                version.version_number,
                source.as_str(),
            ));
            Identified::Claimed(Box::new((project, version)))
        }
        // The bytes are known but the project cannot be read: a failed read, not a negative answer,
        // so the entry stays local rather than half-identified.
        Err(e) => {
            util::warn(format!(
                "could not read the project behind {}: {e:#} (kept as a local file)",
                jar.filename
            ));
            Identified::Unknown
        }
    }
}

/// Whether the version the user handed over can run on this instance at all.
///
/// Worth saying out loud, because the alternative is a resolution that quietly picks another
/// version and leaves the file they chose behind as a superseded one.
fn fits_target(version: &modrinth::Version, target: &Target) -> bool {
    let mc_ok = version.game_versions.iter().any(|g| g == &target.minecraft);
    let loader_ok = target.loader == "none"
        || target.loader.is_empty()
        || version.loaders.iter().any(|l| l == &target.loader);
    mc_ok && loader_ok
}

/// The lock entry that says "this exact version is already here", for the resolver's current lock.
fn locked_from_version(
    project: &index::CachedProject,
    version: &modrinth::Version,
    jar: &LocalJar,
) -> LockedMod {
    let file = version
        .files
        .iter()
        .find(|f| f.primary)
        .or_else(|| version.files.first());
    LockedMod {
        slug: project.slug.clone(),
        project_id: project.project_id.clone(),
        version_id: version.id.clone(),
        version_number: version.version_number.clone(),
        name: version.name.clone(),
        filename: jar.filename.clone(),
        sha1: jar.sha1.clone(),
        url: file.map(|f| f.url.clone()).unwrap_or_default(),
        fallback_urls: Vec::new(),
        size: file.map(|f| f.size).unwrap_or(0),
        path: jar.subdir.clone(),
        declared: false,
        dependencies: Vec::new(),
        side: "both".to_string(),
        client_env: None,
        server_env: None,
    }
}

/// A local file has no registry metadata. Its only record is the lock.
async fn record_local(dl: &Downloader, dir: &Path, mut lock: Lock, jar: &LocalJar) -> Result<()> {
    let entry = LockedMod {
        slug: jar.filename.clone(),
        project_id: String::new(),
        version_id: String::new(),
        version_number: String::new(),
        name: jar.filename.clone(),
        filename: jar.filename.clone(),
        sha1: jar.sha1.clone(),
        url: String::new(),
        fallback_urls: Vec::new(),
        size: std::fs::metadata(&jar.path)?.len().try_into()?,
        path: jar.subdir.clone(),
        declared: false,
        dependencies: Vec::new(),
        side: "both".to_string(),
        client_env: None,
        server_env: None,
    };
    let index = lock.mods.len();
    lock.mods.push(entry);
    ModSync::install_local(dl, dir, lock, index, &jar.path).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn file(sha1: Option<&str>) -> modrinth::VersionFile {
        let mut hashes = BTreeMap::new();
        if let Some(sha1) = sha1 {
            hashes.insert("sha1".to_string(), sha1.to_string());
        }
        modrinth::VersionFile {
            url: "https://cdn.example/x.jar".to_string(),
            filename: "x.jar".to_string(),
            size: 1,
            primary: true,
            hashes,
        }
    }

    fn version(files: Vec<modrinth::VersionFile>) -> modrinth::Version {
        modrinth::Version {
            id: "v1".to_string(),
            project_id: "AANobbMI".to_string(),
            name: "x".to_string(),
            version_number: "1.0".to_string(),
            version_type: "release".to_string(),
            game_versions: vec!["1.21.1".to_string()],
            loaders: vec!["fabric".to_string()],
            environment: String::new(),
            files,
            dependencies: Vec::new(),
            date_published: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn a_hash_lookup_answer_is_checked_against_the_hash_we_asked_about() {
        // The lookup is *by* this hash, and the answer is still not taken on faith: whatever
        // answered must not be able to name these bytes as some other file.
        assert!(version_carries(
            &version(vec![file(Some("ABC123"))]),
            "abc123"
        ));
        assert!(!version_carries(
            &version(vec![file(Some("something-else"))]),
            "abc123"
        ));
        assert!(!version_carries(&version(vec![file(None)]), "abc123"));
        assert!(!version_carries(&version(Vec::new()), "abc123"));
    }
}
