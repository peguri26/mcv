use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::mc::modpack::{Operation, commit_transaction};
use crate::mc::source::canonical;
use crate::server_pack::utils::{
    UPGRADE_TRANSACTION_PREFIX, checked_destination, checked_plan_path,
};
use anyhow::{Context, Result, bail};

use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod};
use crate::net::download::{Downloader, Job};
use crate::util;

/// Environment filter for mod synchronization
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideFilter {
    /// Allow all mods (client-only, both, server-only)
    All,
    /// Dedicated server: only "both" and "server" mods (clean up and skip "client" mods)
    ServerOnly,
}

/// Lock entries are file identities. Resolve the graph's source-qualified
/// names to indices without collapsing same-named files in different paths.
struct LockGraph<'a> {
    lock: &'a Lock,
    aliases: HashMap<String, Vec<usize>>,
}

impl<'a> LockGraph<'a> {
    fn new(lock: &'a Lock) -> Self {
        let mut aliases = HashMap::<String, Vec<usize>>::new();
        for (i, m) in lock.mods.iter().enumerate() {
            if m.project_id.is_empty() && !m.declared {
                continue;
            }
            for key in m.keys() {
                let matches = aliases.entry(key).or_default();
                if matches.last() != Some(&i) {
                    matches.push(i);
                }
            }
        }
        // A pack can include auxiliary files for a declared project. An
        // edge to that project requires its declared entry, not each file.
        for matches in aliases.values_mut() {
            if matches.iter().any(|&i| lock.mods[i].declared) {
                matches.retain(|&i| lock.mods[i].declared);
            }
        }
        Self { lock, aliases }
    }

    fn declared(&self, inst: &Instance) -> Vec<usize> {
        inst.dependencies
            .keys()
            .filter_map(|name| self.aliases.get(&canonical(name)))
            .flatten()
            .copied()
            .collect()
    }

    fn reachable(&self, mut queue: Vec<usize>) -> HashSet<usize> {
        let mut reached = HashSet::new();
        while let Some(i) = queue.pop() {
            if !reached.insert(i) {
                continue;
            }
            let m = &self.lock.mods[i];
            for dep in &m.dependencies {
                // Older locks used bare CurseForge slugs. Only fall back when
                // an exact key is absent and the parent came from CurseForge.
                let children = self.aliases.get(&canonical(dep)).or_else(|| {
                    if m.is_curseforge() && !dep.contains(':') {
                        self.aliases.get(&format!("cf:{dep}"))
                    } else {
                        None
                    }
                });
                if let Some(children) = children {
                    queue.extend(children);
                }
            }
        }
        reached
    }
}

/// Whether a lock entry's file is present and matches its recorded hash.
///
/// An entry without a hash (a local file, or a pack index that omitted `sha1`) can only be
/// checked for existence — passing `Some("")` to a downloader would make it permanently
/// "corrupt", and reporting it as verified would be a lie.
fn entry_file_ok(dest: &Path, m: &crate::core::lock::LockedMod) -> bool {
    if !dest.exists() {
        return false;
    }
    if m.sha1.trim().is_empty() {
        return true;
    }
    util::sha1_file(dest)
        .map(|s| s.eq_ignore_ascii_case(&m.sha1))
        .unwrap_or(false)
}

/// A download job for a lock entry, dropping an empty hash instead of demanding it.
fn entry_job(m: &crate::core::lock::LockedMod, dest: PathBuf) -> Job {
    Job {
        url: m.url.clone(),
        dest,
        sha1: if m.sha1.trim().is_empty() {
            None
        } else {
            Some(m.sha1.clone())
        },
    }
}

fn check_filtered_file(m: &LockedMod, path: &Path, actual: &str) -> Result<()> {
    if !m.server_unsupported() || !m.sha1.eq_ignore_ascii_case(actual) {
        bail!(
            "refusing to remove {}: client-only file does not match a verified lock checksum",
            path.display()
        );
    }
    Ok(())
}

/// A declarative, side-effect-free specification of changes required to synchronize an instance.
#[derive(Debug, Clone)]
pub struct SyncPlan {
    /// Artifacts that need to be downloaded
    pub to_download: Vec<Job>,
    /// Files that are missing or corrupt but have no download URL, so nothing can repair them
    pub unrepairable: Vec<String>,
    /// Obsolete / superseded / client-only files to delete from disk
    pub to_delete: Vec<PathBuf>,
    /// The resulting Lockfile that will be saved on apply
    pub target_lock: Lock,
    /// Number of client-only mods filtered out (on server)
    pub filtered_client_mods: usize,
    /// Number of orphaned transitive mods pruned
    pub pruned_orphans: usize,
    /// Number of superseded mod versions replaced
    #[allow(dead_code)]
    pub updated_mods: usize,
    /// Newly added mods
    #[allow(dead_code)]
    pub added_mods: usize,
}

impl SyncPlan {
    pub fn metadata_only(target_lock: Lock) -> Self {
        Self {
            target_lock,
            to_download: Vec::new(),
            unrepairable: Vec::new(),
            to_delete: Vec::new(),
            filtered_client_mods: 0,
            pruned_orphans: 0,
            updated_mods: 0,
            added_mods: 0,
        }
    }

    /// A selected locked file is an installation requirement, even if the source pack
    /// originally marked it optional. If it cannot be repaired, report the incomplete
    /// installation before any downloads, deletions or lock updates take place.
    pub fn ensure_repairable(&self) -> Result<()> {
        if !self.unrepairable.is_empty() {
            bail!(
                "selected locked files missing or corrupt and cannot be repaired: {}",
                self.unrepairable.join(", ")
            );
        }
        Ok(())
    }
}

/// Execution summary returned by ModSync::apply
#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    /// Files fetched over the network.
    pub downloaded: usize,
    /// Files copied out of the resolver's blob cache instead of being fetched.
    pub reused: usize,
    pub deleted: usize,
    pub target_mod_count: usize,
    pub filtered_client_mods: usize,
}

fn valid_sha1(hash: &str) -> bool {
    hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A plan is still speculative until its staged bytes and metadata can be
/// published together. Reuse the pack transaction, including its rollback.
fn planned_change(dir: &Path, path: &Path, metadata: bool) -> Result<Operation> {
    let relative = path.strip_prefix(dir)?.to_owned();
    checked_destination(dir, &relative)?;
    let expected = path
        .try_exists()?
        .then(|| util::sha1_file(path))
        .transpose()?;
    Ok(Operation {
        relative,
        expected,
        staged: None,
        metadata,
    })
}

fn staged_metadata(dir: &Path, path: PathBuf) -> Result<Operation> {
    let name = path.file_name().context("missing metadata filename")?;
    let mut op = planned_change(dir, &dir.join(name), true)?;
    let sha1 = util::sha1_file(&path)?;
    op.staged = Some((path, sha1));
    Ok(op)
}

pub struct ModSync;

impl ModSync {
    /// Copy jars the resolver already downloaded to read their metadata, instead of fetching them
    /// again. Returns how many were reused and the jobs that still need the network.
    ///
    /// Verify the actual blob and the staging copy before replacing a destination.
    fn reuse_cached_jars(blobs: &Path, jobs: &[Job]) -> (usize, Vec<Job>) {
        let mut reused = 0usize;
        let mut left = Vec::new();
        for job in jobs {
            let copied = (|| -> Result<bool> {
                let Some(sha1) = job.sha1.as_deref().filter(|hash| valid_sha1(hash)) else {
                    return Ok(false);
                };
                let blob = crate::core::paths::jar_blob_path(blobs, sha1);
                let Ok(meta) = std::fs::symlink_metadata(&blob) else {
                    return Ok(false);
                };
                if !meta.is_file()
                    || meta.file_type().is_symlink()
                    || !util::sha1_file(&blob)?.eq_ignore_ascii_case(sha1)
                {
                    return Ok(false);
                }
                let parent = job
                    .dest
                    .parent()
                    .context("cache destination has no parent")?;
                let staged = tempfile::NamedTempFile::new_in(parent)?;
                std::fs::copy(&blob, staged.path())?;
                if !util::sha1_file(staged.path())?.eq_ignore_ascii_case(sha1) {
                    return Ok(false);
                }
                staged.persist(&job.dest).map_err(|e| e.error)?;
                Ok(true)
            })()
            .unwrap_or(false);
            if copied {
                reused += 1;
            } else {
                left.push(job.clone());
            }
        }
        (reused, left)
    }

    /// Plan disk synchronization against an existing lockfile.
    ///
    /// Verifies existing files against their expected SHA-1 hashes, queues missing
    /// or corrupt files for download, and prunes client-only mods when targeting a server.
    pub fn plan_sync(dir: &Path, lock: &Lock, side_filter: SideFilter) -> Result<SyncPlan> {
        lock.validate(dir)?;
        let mut to_download = Vec::new();
        let mut unrepairable = Vec::new();
        let mut to_delete = Vec::new();
        let mut filtered_client_mods = 0usize;

        for m in &lock.mods {
            let dest = m.destination(dir)?;

            if side_filter == SideFilter::ServerOnly && m.server_unsupported() {
                filtered_client_mods += 1;
                if dest.try_exists()? {
                    check_filtered_file(m, &dest, &util::sha1_file(&dest)?)?;
                    to_delete.push(dest);
                }
                continue;
            }

            // For both or server mods: check existence and SHA-1
            if entry_file_ok(&dest, m) {
                continue;
            }
            if !m.can_download() {
                unrepairable.push(m.filename.clone());
            } else {
                to_download.push(entry_job(m, dest));
            }
        }

        // Files a previous resolution superseded: the lock kept the record, so sync removes them.
        for entry in &lock.superseded {
            let relative = crate::server_pack::utils::validate_relative_path(entry)?;
            let path = checked_destination(dir, &relative)?;
            if path.try_exists()? {
                to_delete.push(path);
            }
        }

        let mut target_lock = lock.clone();
        // Cleared here so a successful apply forgets them; a failed apply keeps the record and the
        // next sync retries.
        target_lock.superseded.clear();

        Ok(SyncPlan {
            to_download,
            unrepairable,
            to_delete,
            target_lock,
            filtered_client_mods,
            pruned_orphans: 0,
            updated_mods: 0,
            added_mods: 0,
        })
    }

    /// Resolve a command argument to one file before changing declarations.
    pub fn removal_index(lock: &Lock, target: &str) -> Result<usize> {
        let mut matches = Vec::new();
        let key = canonical(target);
        for (i, m) in lock.mods.iter().enumerate() {
            if m.filename == target
                || m.relative_path()? == Path::new(target)
                || m.keys().contains(&key)
            {
                matches.push(i);
            }
        }
        match matches.as_slice() {
            [i] => Ok(*i),
            [] => bail!("mod '{target}' not found in mcv.lock"),
            _ => bail!("ambiguous mod '{target}'; specify its full relative path or registry key"),
        }
    }

    /// Only dependencies reachable from the selected file can become orphans.
    /// If a retained root requires the selection, removing it would invalidate
    /// the lock, so reject the operation before changing any files or edges.
    pub fn plan_remove(
        dir: &Path,
        inst: &Instance,
        lock: &Lock,
        removed: usize,
    ) -> Result<SyncPlan> {
        lock.validate(dir)?;
        let selected = lock.mods.get(removed).context("invalid removal index")?;
        let graph = LockGraph::new(lock);
        let cone = graph.reachable(vec![removed]);
        let mut roots = graph.declared(inst);
        roots.retain(|i| *i != removed);
        roots.extend((0..lock.mods.len()).filter(|i| !cone.contains(i)));
        let keep = graph.reachable(roots);
        if keep.contains(&removed) {
            bail!(
                "cannot remove '{}': another installed mod requires it",
                selected.key()
            );
        }
        let mut target_lock = lock.clone();
        target_lock.mods.clear();
        let mut to_delete = Vec::new();
        for (i, m) in lock.mods.iter().enumerate() {
            if keep.contains(&i) {
                target_lock.mods.push(m.clone());
            } else {
                let f = m.destination(dir)?;
                if f.try_exists()? {
                    to_delete.push(f);
                }
            }
        }
        Ok(SyncPlan {
            to_delete,
            pruned_orphans: lock.mods.len() - keep.len() - 1,
            ..SyncPlan::metadata_only(target_lock)
        })
    }

    /// Carry lock-only mods and the dependencies they still need. A pack may
    /// have multiple files with the same name in different directories, so
    /// compare only registry identities, and only against the new resolution.
    pub fn merge_entries(
        inst: &Instance,
        lock: &Lock,
        resolved: &[LockedMod],
        with_dependencies: bool,
    ) -> Vec<LockedMod> {
        let graph = LockGraph::new(lock);
        // Editing mcv.toml can remove a root. Its previous closure still
        // belongs to the resolver and may now be obsolete.
        let mut declared = graph.declared(inst);
        declared.extend(
            lock.mods
                .iter()
                .enumerate()
                .filter_map(|(i, m)| m.declared.then_some(i)),
        );
        let managed = graph.reachable(declared);
        let mut roots: Vec<_> = (0..lock.mods.len())
            .filter(|i| !managed.contains(i))
            .collect();

        let mut mods = resolved.to_vec();
        let mut replaced = HashSet::new();
        for new in &mut mods {
            let previous = lock
                .mods
                .iter()
                .enumerate()
                .filter(|(_, old)| new.is_same_project(old))
                .max_by_key(|(_, old)| {
                    (
                        old.declared,
                        old.path == new.path,
                        old.filename == new.filename,
                    )
                });
            let Some((i, old)) = previous else { continue };
            replaced.insert(i);
            if !with_dependencies {
                // --no-deps skips discovery. It does not revoke ownership of
                // the installed dependencies of projects we still select.
                roots.push(i);
                if old.version_id == new.version_id && old.sha1.eq_ignore_ascii_case(&new.sha1) {
                    new.dependencies.clone_from(&old.dependencies);
                }
            }
        }
        let carried = graph.reachable(roots);
        for (i, m) in lock.mods.iter().enumerate() {
            if carried.contains(&i) && !replaced.contains(&i) {
                let mut retained = m.clone();
                // A former direct dependency may now only be needed by a
                // manual installation. It no longer owns a declaration.
                retained.declared = false;
                mods.push(retained);
            }
        }
        mods
    }

    /// Install only the local artifact. Adding a file with --no-fetch must
    /// never fetch unrelated missing mods or process pending deletions.
    pub async fn install_local(
        dl: &Downloader,
        dir: &Path,
        lock: Lock,
        index: usize,
        source: &Path,
    ) -> Result<()> {
        let entry = lock.mods.get(index).context("missing local lock entry")?;
        let sha1 = entry.sha1.clone();
        let dest = entry.destination(dir)?;
        let mut to_download = Vec::new();
        if !entry_file_ok(&dest, entry) {
            if dest.try_exists()? {
                bail!(
                    "refusing to overwrite an existing local file: {}",
                    dest.display()
                );
            }
            to_download.push(entry_job(entry, dest));
        }
        let plan = SyncPlan {
            to_download,
            added_mods: 1,
            ..SyncPlan::metadata_only(lock)
        };
        Self::apply_changes(dl, dir, &plan, None, Some((source, &sha1))).await?;
        Ok(())
    }

    pub async fn apply(dl: &Downloader, dir: &Path, plan: &SyncPlan) -> Result<SyncReport> {
        Self::apply_changes(dl, dir, plan, None, None).await
    }

    /// Stage downloads, local files, removals and metadata in one transaction.
    /// A failed removal must neither clear the retry list nor publish a new lock.
    pub async fn apply_changes(
        dl: &Downloader,
        dir: &Path,
        plan: &SyncPlan,
        declaration: Option<&Instance>,
        local: Option<(&Path, &str)>,
    ) -> Result<SyncReport> {
        plan.ensure_repairable()?;
        plan.target_lock.validate(dir)?;
        let mut destinations = HashMap::new();
        for m in &plan.target_lock.mods {
            destinations.insert(m.destination(dir)?, m);
        }
        let mut operations = Vec::new();
        let mut job_paths = HashSet::new();
        for job in &plan.to_download {
            checked_plan_path(dir, &job.dest)?;
            if !job_paths.insert(job.dest.clone()) {
                bail!("duplicate synchronization destination");
            }
            let m = destinations
                .get(&job.dest)
                .context("download is not a locked artifact")?;
            let expected_hash = if m.sha1.trim().is_empty() {
                None
            } else {
                Some(m.sha1.as_str())
            };
            if job.url != m.url || job.sha1.as_deref() != expected_hash {
                bail!("download job does not match the lock");
            }
            let op = planned_change(dir, &job.dest, false)?;
            if let Some((_, hash)) = local
                && m.sha1.eq_ignore_ascii_case(hash)
                && op.expected.is_some()
            {
                bail!(
                    "refusing to overwrite an existing local file: {}",
                    job.dest.display()
                );
            }
            operations.push(op);
        }
        let mut deleted = 0;
        for path in &plan.to_delete {
            checked_plan_path(dir, path)?;
            if !job_paths.insert(path.clone()) {
                bail!("duplicate synchronization destination");
            }
            let op = planned_change(dir, path, false)?;
            if let Some(hash) = &op.expected {
                // A side-filtered file remains in the universal lock. Check
                // its bytes again in case they changed after planning.
                if let Some(m) = destinations.get(path) {
                    check_filtered_file(m, path, hash)?;
                }
                deleted += 1;
                operations.push(op);
            }
        }
        let staging = tempfile::Builder::new()
            .prefix(UPGRADE_TRANSACTION_PREFIX)
            .tempdir_in(dir)?;
        if let Some(inst) = declaration {
            let staged = staging.path().join("mcv.toml");
            std::fs::write(&staged, toml::to_string_pretty(inst)?)?;
            operations.push(staged_metadata(dir, staged)?);
        }
        plan.target_lock.save(staging.path())?;
        operations.push(staged_metadata(dir, staging.path().join("mcv.lock"))?);

        let mut reused = 0usize;
        let mut downloaded = 0usize;
        if !plan.to_download.is_empty() {
            let mut staged_jobs = Vec::new();
            let mut original_by_stage = HashMap::new();
            for (i, job) in plan.to_download.iter().enumerate() {
                let staged_path = staging.path().join(format!("artifact-{i}"));
                original_by_stage.insert(staged_path.clone(), &job.dest);
                staged_jobs.push(Job {
                    url: job.url.clone(),
                    dest: staged_path,
                    sha1: job.sha1.clone(),
                });
            }
            let mut pending = Vec::new();
            for job in &staged_jobs {
                if let Some((source, hash)) = local
                    && job
                        .sha1
                        .as_deref()
                        .is_some_and(|sha1| sha1.eq_ignore_ascii_case(hash))
                {
                    std::fs::copy(source, &job.dest)?;
                } else {
                    pending.push(job.clone());
                }
            }
            let (copied, jobs) =
                Self::reuse_cached_jars(&crate::core::paths::jar_cache_dir(), &pending);
            reused = copied;
            if reused > 0 {
                util::info(format!(
                    "reused {reused} mod file(s) already downloaded while resolving"
                ));
            }
            if !jobs.is_empty() {
                util::info(format!(
                    "downloading {} missing or updated mod files...",
                    jobs.len()
                ));
            }
            let mut generic = Vec::new();
            for job in jobs {
                let original = original_by_stage
                    .get(&job.dest)
                    .context("missing original download destination")?;
                let m = destinations
                    .get(*original)
                    .context("missing locked download artifact")?;
                if crate::mc::source::parse_project(&m.project_id).0
                    == crate::mc::source::SourceId::CurseForge
                {
                    dl.download_curseforge_to(
                        &m.project_id,
                        &m.version_id,
                        &m.url,
                        &job.dest,
                        &m.sha1,
                    )
                    .await?;
                    downloaded += 1;
                    continue;
                }
                if !m.fallback_urls.is_empty() {
                    let sha1 = job
                        .sha1
                        .as_deref()
                        .filter(|hash| hash.eq_ignore_ascii_case(&m.sha1) && valid_sha1(hash))
                        .context("fallback repair requires the locked artifact SHA-1")?;
                    let mut last_error = None;
                    let mut success = false;
                    let mut seen = HashSet::new();
                    for url in std::iter::once(&job.url).chain(&m.fallback_urls) {
                        if url.is_empty() || !seen.insert(url) {
                            continue;
                        }
                        match dl.download_to(url, &job.dest, Some(sha1)).await {
                            Ok(_) => {
                                success = true;
                                break;
                            }
                            Err(error) => last_error = Some(error),
                        }
                    }
                    if !success {
                        return Err(last_error.unwrap_or_else(|| {
                            anyhow::anyhow!("no authorized fallback download URL")
                        }));
                    }
                    downloaded += 1;
                    continue;
                }
                generic.push(job);
            }
            downloaded += dl.download_many(generic).await?;

            // Download operations are first, in the original plan order.
            for (op, job) in operations.iter_mut().zip(staged_jobs) {
                let meta = std::fs::symlink_metadata(&job.dest)?;
                if !meta.is_file() || meta.file_type().is_symlink() {
                    bail!("staged artifact is not a regular file");
                }
                let hash = util::sha1_file(&job.dest)?;
                if job
                    .sha1
                    .is_some_and(|expected| !hash.eq_ignore_ascii_case(&expected))
                {
                    bail!("staged artifact SHA-1 mismatch");
                }
                op.staged = Some((job.dest, hash));
            }
        }
        plan.target_lock.validate(dir)?;
        commit_transaction(dir, staging, &operations)?;
        if declaration.is_some() {
            crate::core::registry::track_instance(dir);
        }

        if plan.filtered_client_mods > 0 {
            util::info(format!(
                "filtered out {} client-only mods for dedicated server",
                plan.filtered_client_mods
            ));
        }

        Ok(SyncReport {
            downloaded,
            reused,
            deleted,
            target_mod_count: plan.target_lock.mods.len(),
            filtered_client_mods: plan.filtered_client_mods,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::instance::InstanceSection;
    use std::collections::BTreeMap;

    fn test_mod(slug: &str, filename: &str, sha1: &str, deps: &[&str], side: &str) -> LockedMod {
        LockedMod {
            slug: slug.to_string(),
            project_id: format!("{slug}-id"),
            version_id: format!("{slug}-v1"),
            version_number: String::new(),
            name: slug.to_string(),
            filename: filename.to_string(),
            sha1: if sha1.is_empty() || valid_sha1(sha1) {
                sha1.to_owned()
            } else {
                util::sha1_hex(sha1.as_bytes())
            },
            url: format!("https://example.com/{filename}"),
            fallback_urls: Vec::new(),
            client_env: None,
            server_env: None,
            size: 1024,
            path: "mods".to_string(),
            declared: false,
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
            side: side.to_string(),
        }
    }

    fn test_instance(declared: &[(&str, &str)]) -> Instance {
        let mut deps = BTreeMap::new();
        for (k, v) in declared {
            deps.insert(k.to_string(), v.to_string());
        }
        Instance {
            instance: InstanceSection {
                name: "test-instance".to_string(),
                minecraft: "1.21.1".to_string(),
                loader: "fabric".to_string(),
                loader_version: None,
            },
            dependencies: deps,
            launch: Default::default(),
            modpack: None,
        }
    }

    #[test]
    fn plan_add_matches_a_pack_entry_by_project_id() {
        // Modpack-shaped entry: slug is the project id
        let mut pack_entry = test_mod("AANobbMI", "sodium-fabric-x.jar", "old", &[], "client");
        pack_entry.project_id = "AANobbMI".to_string();
        let mut canonical = test_mod("sodium", "sodium-fabric-x.jar", "new", &[], "client");
        canonical.project_id = "AANobbMI".to_string();

        assert!(
            pack_entry.is_same_project(&canonical),
            "same project id under different slugs must be recognised"
        );

        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(pack_entry);
        let merged = ModSync::merge_entries(&test_instance(&[]), &lock, &[canonical], true);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].sha1, util::sha1_hex(b"new"));
    }

    #[test]
    fn merge_preserves_local_paths_and_dependencies_of_lock_only_additions() {
        let mut lock = Lock::new("1.21.1", "");
        let mut root = test_mod("root", "same.jar", "old", &["shared"], "both");
        lock.mods.push(root.clone());
        lock.mods
            .push(test_mod("manual", "manual.jar", "m", &["shared"], "both"));
        lock.mods
            .push(test_mod("shared", "shared.jar", "s", &[], "both"));
        for path in ["a", "b"] {
            let mut local = test_mod("same.jar", "same.jar", path, &[], "both");
            local.project_id.clear();
            local.path = path.to_owned();
            lock.mods.push(local);
        }
        root.dependencies.clear();
        let merged = ModSync::merge_entries(&test_instance(&[("root", "*")]), &lock, &[root], true);
        assert_eq!(merged.len(), 5);
        assert!(merged[0].dependencies.is_empty());
        assert_eq!(merged[2].key(), "shared");
        assert_eq!(merged[3].path, "a");
        assert_eq!(merged[4].path, "b");
        assert!(crate::mc::plan::superseded_entries(&lock, &merged).is_empty());
    }

    #[test]
    fn no_deps_keeps_the_previous_closure_and_edges_of_an_existing_root() {
        let mut lock = Lock::new("1.21.1", "");
        let mut a = test_mod("a", "a.jar", "v1", &["lib"], "both");
        a.declared = true;
        lock.mods.push(a.clone());
        lock.mods
            .push(test_mod("lib", "lib.jar", "v1", &["child"], "both"));
        lock.mods
            .push(test_mod("child", "child.jar", "v1", &[], "both"));
        // A solve without dependency discovery need not rediscover a's edges.
        a.dependencies.clear();
        let mut b = test_mod("b", "b.jar", "v1", &[], "both");
        b.declared = true;
        let inst = test_instance(&[("a", "*"), ("b", "*")]);
        let merged = ModSync::merge_entries(&inst, &lock, &[a, b], false);
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[0].dependencies, ["lib"]);
        assert_eq!(merged[2].key(), "lib");
        assert_eq!(merged[2].dependencies, ["child"]);
        assert_eq!(merged[3].key(), "child");
        assert!(crate::mc::plan::superseded_entries(&lock, &merged).is_empty());
    }

    #[test]
    fn relock_after_removing_a_declaration_prunes_only_its_exclusive_closure() {
        let mut lock = Lock::new("1.21.1", "");
        let mut a = test_mod("a", "a.jar", "a", &["lib", "shared"], "both");
        a.declared = true;
        lock.mods.push(a);
        lock.mods
            .push(test_mod("lib", "lib.jar", "l", &["child"], "both"));
        lock.mods
            .push(test_mod("child", "child.jar", "c", &[], "both"));
        lock.mods
            .push(test_mod("shared", "shared.jar", "s", &[], "both"));
        lock.mods
            .push(test_mod("manual", "manual.jar", "m", &["shared"], "both"));
        let inst = test_instance(&[]);
        let merged = ModSync::merge_entries(&inst, &lock, &[], true);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].key(), "shared");
        assert_eq!(merged[1].key(), "manual");
        assert_eq!(
            crate::mc::plan::superseded_entries(&lock, &merged),
            ["mods/a.jar", "mods/lib.jar", "mods/child.jar"]
        );
        lock.mods = merged;
        assert_eq!(
            crate::mc::plan::lock_state(&inst, &lock, &Default::default()),
            crate::mc::plan::LockState::Current
        );
    }

    #[test]
    fn removal_distinguishes_sources_and_preserves_required_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut lock = Lock::new("1.21.1", "");
        let mut cf = test_mod("jei", "cf.jar", "cf", &[], "both");
        cf.project_id = "cf:238222".into();
        lock.mods.push(test_mod("jei", "mr.jar", "mr", &[], "both"));
        lock.mods.push(cf);
        lock.mods
            .push(test_mod("parent", "parent.jar", "p", &["cf:jei"], "both"));
        let inst = test_instance(&[("parent", "*")]);
        assert_eq!(ModSync::removal_index(&lock, "cf:238222").unwrap(), 1);
        assert_eq!(ModSync::removal_index(&lock, "cf:jei").unwrap(), 1);
        assert_eq!(ModSync::removal_index(&lock, "jei").unwrap(), 0);
        assert!(ModSync::plan_remove(dir.path(), &inst, &lock, 1).is_err());
        let plan = ModSync::plan_remove(dir.path(), &inst, &lock, 0).unwrap();
        assert_eq!(plan.target_lock.mods[0].key(), "cf:jei");
        assert_eq!(plan.target_lock.mods.len(), 2);
        let carried = ModSync::merge_entries(&inst, &lock, &[], true);
        assert_eq!(carried.len(), 1);
        assert_eq!(carried[0].key(), "jei");
    }

    #[test]
    fn a_curseforge_entry_syncs_with_the_same_contract_as_any_other() {
        // The sync side never learned about registries and should not: a lock entry is a file name,
        // a hash and a URL, and a CurseForge entry arrives at the CDN through exactly the same path.
        let tmp = std::env::temp_dir().join(format!("mcv-test-cf-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let mut cf = test_mod(
            "jei",
            "jei-1.21.1-fabric-19.51.0.418.jar",
            "cf-sha1",
            &[],
            "both",
        );
        cf.project_id = "cf:238222".to_string();
        cf.version_id = "8792636".to_string();
        cf.url = "https://edge.forgecdn.net/files/8792/636/jei.jar".to_string();
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(cf);

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::All).unwrap();
        assert_eq!(plan.to_download.len(), 1, "a missing file is a download");
        assert!(
            plan.to_download[0]
                .url
                .starts_with("https://edge.forgecdn.net/"),
            "the official CDN, not a mirror's bandwidth: {:?}",
            plan.to_download[0].url
        );

        // A file whose author disabled third-party distribution locks with no URL at all, and sync
        // must say it cannot repair that rather than pretending it can.
        let mut restricted = test_mod(
            "restricted",
            "restricted-1.0.jar",
            "restricted-sha1",
            &[],
            "both",
        );
        restricted.url = String::new();
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(restricted);

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::All).unwrap();
        assert!(plan.to_download.is_empty());
        assert_eq!(plan.unrepairable, vec!["restricted-1.0.jar".to_string()]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sync_reuses_a_jar_the_resolver_downloaded() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-blob-{}", util::uuid_v4()));
        let blobs = tmp.join("jars");
        let mods = tmp.join("mods");
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::create_dir_all(&mods).unwrap();

        let bytes = b"jar bytes".to_vec();
        let sha1 = util::sha1_hex(&bytes);
        let blob = blobs.join(format!("{sha1}.jar"));
        std::fs::write(&blob, &bytes).unwrap();
        let job = Job {
            url: "https://example.com/x.jar".to_string(),
            dest: mods.join("x.jar"),
            sha1: Some(sha1.clone()),
        };

        let (reused, left) = ModSync::reuse_cached_jars(&blobs, std::slice::from_ref(&job));
        assert_eq!((reused, left.len()), (1, 0), "the blob is the file");
        assert_eq!(std::fs::read(&job.dest).unwrap(), bytes);

        // A corrupted blob is not trusted: the job goes back to the network, and the bad copy
        // does not stay behind looking like a success.
        std::fs::write(&job.dest, b"previous damaged artifact").unwrap();
        std::fs::write(&blob, b"truncated").unwrap();
        let (reused, left) = ModSync::reuse_cached_jars(&blobs, std::slice::from_ref(&job));
        assert_eq!((reused, left.len()), (0, 1));
        assert_eq!(
            std::fs::read(&job.dest).unwrap(),
            b"previous damaged artifact",
            "a bad cache blob cannot overwrite or delete an existing destination"
        );

        // A file with no hash has no blob to reuse.
        let unhashed = Job {
            sha1: None,
            ..job.clone()
        };
        let (reused, left) = ModSync::reuse_cached_jars(&blobs, &[unhashed]);
        assert_eq!((reused, left.len()), (0, 1));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_rejects_symlink_introduced_after_plan_without_touching_external_bytes() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("mods")).unwrap();
        let victim = outside.path().join("bad.jar");
        std::fs::write(&victim, b"untouched").unwrap();
        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("bad", "bad.jar", "hash", &[], "both"));
        let plan = ModSync::plan_sync(root.path(), &lock, SideFilter::All).unwrap();
        std::fs::remove_dir(root.path().join("mods")).unwrap();
        symlink(outside.path(), root.path().join("mods")).unwrap();
        let dl = Downloader::new(&crate::core::config::Config::default());
        assert!(ModSync::apply(&dl, root.path(), &plan).await.is_err());
        assert_eq!(std::fs::read(victim).unwrap(), b"untouched");
        assert!(!root.path().join("mcv.lock").exists());
    }

    #[test]
    fn plan_rejects_parent_traversal_in_lock_and_superseded_files() {
        let root = tempfile::tempdir().unwrap();
        let mut lock = Lock::new("1.21.1", "");
        let mut m = test_mod("bad", "bad.jar", "hash", &[], "both");
        m.path = "../other".into();
        lock.mods.push(m);
        assert!(ModSync::plan_sync(root.path(), &lock, SideFilter::All).is_err());
        lock.mods.clear();
        lock.superseded.push("../victim".into());
        assert!(ModSync::plan_sync(root.path(), &lock, SideFilter::All).is_err());
    }

    #[test]
    fn test_plan_sync_clean_when_all_files_match() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let jar_path = mods_dir.join("test-mod.jar");
        std::fs::write(&jar_path, b"test content").unwrap();
        let sha1 = util::sha1_file(&jar_path).unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("test-mod", "test-mod.jar", &sha1, &[], "both"));

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::All).unwrap();
        assert!(
            plan.to_download.is_empty(),
            "expected zero downloads for clean sync"
        );
        assert!(
            plan.to_delete.is_empty(),
            "expected zero deletions for clean sync"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn plan_sync_deletes_files_a_previous_lock_superseded() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-superseded-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let jar = mods_dir.join("sodium-0.7.jar");
        std::fs::write(&jar, b"new").unwrap();
        let sha1 = util::sha1_file(&jar).unwrap();
        let stale = mods_dir.join("sodium-0.6.jar");
        std::fs::write(&stale, b"old").unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("sodium", "sodium-0.7.jar", &sha1, &[], "both"));
        lock.superseded = vec!["mods/sodium-0.6.jar".to_string()];

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::All).unwrap();

        assert!(plan.to_delete.contains(&stale), "{:?}", plan.to_delete);
        assert!(
            plan.target_lock.superseded.is_empty(),
            "a successful apply clears the record"
        );
        assert!(plan.to_download.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_sync_schedules_missing_and_corrupted_files() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // 1. Missing file
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(test_mod(
            "missing-mod",
            "missing-mod.jar",
            "expected-sha1",
            &[],
            "both",
        ));

        // 2. Corrupt file
        let corrupt_path = mods_dir.join("corrupt-mod.jar");
        std::fs::write(&corrupt_path, b"corrupted content").unwrap();
        lock.mods.push(test_mod(
            "corrupt-mod",
            "corrupt-mod.jar",
            "real-expected-sha1",
            &[],
            "both",
        ));

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::All).unwrap();
        assert_eq!(plan.to_download.len(), 2, "expected 2 download jobs");
        assert_eq!(plan.to_download[0].dest, mods_dir.join("missing-mod.jar"));
        assert_eq!(plan.to_download[1].dest, mods_dir.join("corrupt-mod.jar"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn changed_local_source_does_not_publish_any_staged_file_or_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let lock_path = dir.join("mcv.lock");
        let toml_path = dir.join("mcv.toml");
        let source = dir.join("incoming.jar");
        let old = dir.join("old.jar");
        std::fs::write(&source, b"changed after planning").unwrap();
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&toml_path, toml::to_string(&test_instance(&[])).unwrap()).unwrap();
        let mut lock = Lock::new("1.21.1", "");
        lock.superseded.push("old.jar".to_owned());
        lock.save(dir).unwrap();
        let before_lock = std::fs::read(&lock_path).unwrap();
        let before_toml = std::fs::read(&toml_path).unwrap();

        let m = test_mod("new", "new.jar", "planned", &[], "both");
        let expected = m.sha1.clone();
        lock.mods.push(m);
        let plan = ModSync::plan_sync(dir, &lock, SideFilter::All).unwrap();
        let inst = test_instance(&[("new", "*")]);
        let dl = Downloader::new(&crate::core::config::Config::default());
        let err = ModSync::apply_changes(&dl, dir, &plan, Some(&inst), Some((&source, &expected)))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("staged artifact SHA-1 mismatch"),
            "{err:#}"
        );
        assert_eq!(std::fs::read(&lock_path).unwrap(), before_lock);
        assert_eq!(std::fs::read(&toml_path).unwrap(), before_toml);
        assert_eq!(std::fs::read(&old).unwrap(), b"old");
        assert!(!dir.join("mods/new.jar").exists());
    }

    #[tokio::test]
    async fn unrepairable_selected_local_files_block_all_sync_mutations() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mods = root.join("mods");
        std::fs::create_dir(&mods).unwrap();
        let stale = mods.join("obsolete.jar");
        std::fs::write(&stale, b"old bytes").unwrap();
        let mut lock = Lock::new("1.21.1", "");
        let mut local = test_mod("local", "local.jar", "local-expected", &[], "both");
        local.url.clear();
        // Optional in a manifest does not mean optional in the selected installed lock.
        local.server_env = Some("optional".to_owned());
        lock.mods.push(local);
        lock.mods.push(test_mod(
            "remote",
            "remote.jar",
            "remote-expected",
            &[],
            "both",
        ));
        lock.superseded.push("mods/obsolete.jar".to_owned());
        lock.save(root).unwrap();
        let old_lock = std::fs::read(crate::core::lock::lock_file(root)).unwrap();
        let plan = ModSync::plan_sync(root, &lock, SideFilter::ServerOnly).unwrap();
        assert!(plan.ensure_repairable().is_err());
        assert_eq!(plan.to_download.len(), 1);
        assert_eq!(plan.to_delete, vec![stale.clone()]);
        let dl = Downloader::new(&crate::core::config::Config::default());
        assert!(ModSync::apply(&dl, root, &plan).await.is_err());
        assert_eq!(std::fs::read(stale).unwrap(), b"old bytes");
        assert!(!mods.join("remote.jar").exists());
        assert_eq!(
            std::fs::read(crate::core::lock::lock_file(root)).unwrap(),
            old_lock
        );
    }

    #[test]
    fn explicit_unsupported_server_side_is_not_a_missing_requirement() {
        let temp = tempfile::tempdir().unwrap();
        let mut lock = Lock::new("1.21.1", "");
        let mut local = test_mod("client", "client.jar", "expected", &[], "both");
        local.url.clear();
        local.server_env = Some("unsupported".to_owned());
        lock.mods.push(local);
        let server = ModSync::plan_sync(temp.path(), &lock, SideFilter::ServerOnly).unwrap();
        assert!(server.ensure_repairable().is_ok());
        assert_eq!(server.filtered_client_mods, 1);
        // All is used when the selected client-only file is intentionally retained.
        let all = ModSync::plan_sync(temp.path(), &lock, SideFilter::All).unwrap();
        assert!(all.ensure_repairable().is_err());
    }

    #[test]
    fn test_plan_sync_server_side_filtering() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // Plant client mod file on disk
        let client_jar = mods_dir.join("sodium.jar");
        std::fs::write(&client_jar, b"client mod content").unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(test_mod(
            "sodium",
            "sodium.jar",
            "client mod content",
            &[],
            "client",
        ));
        lock.mods.push(test_mod(
            "fabric-api",
            "fabric-api.jar",
            "sha1-fapi",
            &[],
            "both",
        ));

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::ServerOnly).unwrap();

        // Client mod must be scheduled for deletion
        assert_eq!(plan.to_delete, vec![client_jar]);
        assert_eq!(plan.filtered_client_mods, 1);
        // Only fabric-api should be queued for download
        assert_eq!(plan.to_download.len(), 1);
        assert_eq!(plan.to_download[0].dest, mods_dir.join("fabric-api.jar"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn server_filter_preserves_modified_or_unverified_client_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("mods")).unwrap();
        let client = root.join("mods/client.jar");
        std::fs::write(&client, b"original").unwrap();
        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("client", "client.jar", "original", &[], "client"));
        lock.save(root).unwrap();
        let original = std::fs::read(root.join("mcv.lock")).unwrap();
        let plan = ModSync::plan_sync(root, &lock, SideFilter::ServerOnly).unwrap();
        std::fs::write(&client, b"user changes").unwrap();
        let err = ModSync::plan_sync(root, &lock, SideFilter::ServerOnly).unwrap_err();
        assert!(err.to_string().contains("client.jar"));
        let dl = Downloader::new(&crate::core::config::Config::default());
        assert!(ModSync::apply(&dl, root, &plan).await.is_err());
        lock.mods[0].sha1.clear();
        assert!(ModSync::plan_sync(root, &lock, SideFilter::ServerOnly).is_err());
        assert_eq!(std::fs::read(&client).unwrap(), b"user changes");
        assert_eq!(std::fs::read(root.join("mcv.lock")).unwrap(), original);
    }

    #[test]
    fn test_plan_remove_prunes_orphaned_transitive_deps() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // Mod A depends on Mod B.
        // Mod C depends on Mod D.
        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("mod-a", "mod-a.jar", "sha-a", &["mod-b"], "both"));
        lock.mods
            .push(test_mod("mod-b", "mod-b.jar", "sha-b", &[], "both"));
        lock.mods
            .push(test_mod("mod-c", "mod-c.jar", "sha-c", &["mod-d"], "both"));
        lock.mods
            .push(test_mod("mod-d", "mod-d.jar", "sha-d", &[], "both"));

        // Plant files
        for name in &["mod-a.jar", "mod-b.jar", "mod-c.jar", "mod-d.jar"] {
            std::fs::write(mods_dir.join(name), b"jar data").unwrap();
        }

        // Only mod-c remains in declared dependencies (mod-a removed)
        let inst = test_instance(&[("mod-c", "*")]);

        let plan = ModSync::plan_remove(&tmp, &inst, &lock, 0).unwrap();

        // Both mod-a and orphaned mod-b must be scheduled for deletion
        assert_eq!(plan.to_delete.len(), 2);
        assert!(plan.to_delete.contains(&mods_dir.join("mod-a.jar")));
        assert!(plan.to_delete.contains(&mods_dir.join("mod-b.jar")));
        assert_eq!(plan.pruned_orphans, 1);

        // Lockfile should now only contain mod-c and mod-d
        let remaining_slugs: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining_slugs, vec!["mod-c", "mod-d"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_preserves_shared_transitive_deps() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // Both Mod A and Mod C depend on Mod Shared
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(test_mod(
            "mod-a",
            "mod-a.jar",
            "sha-a",
            &["mod-shared"],
            "both",
        ));
        lock.mods.push(test_mod(
            "mod-c",
            "mod-c.jar",
            "sha-c",
            &["mod-shared"],
            "both",
        ));
        lock.mods.push(test_mod(
            "mod-shared",
            "mod-shared.jar",
            "sha-s",
            &[],
            "both",
        ));

        for name in &["mod-a.jar", "mod-c.jar", "mod-shared.jar"] {
            std::fs::write(mods_dir.join(name), b"jar data").unwrap();
        }

        // Mod A removed, Mod C remains
        let inst = test_instance(&[("mod-c", "*")]);

        let plan = ModSync::plan_remove(&tmp, &inst, &lock, 0).unwrap();

        // Only mod-a should be deleted. mod-shared must be preserved because mod-c still needs it!
        assert_eq!(plan.to_delete, vec![mods_dir.join("mod-a.jar")]);
        assert_eq!(plan.pruned_orphans, 0);

        let remaining_slugs: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining_slugs, vec!["mod-c", "mod-shared"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_preserves_local_manual_mods() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("mod-a", "mod-a.jar", "sha-a", &[], "both"));

        // Local unmanaged mod: empty url
        let mut local_mod = test_mod("custom-mod", "custom.jar", "sha-custom", &[], "both");
        local_mod.url = String::new();
        lock.mods.push(local_mod);

        std::fs::write(mods_dir.join("mod-a.jar"), b"a").unwrap();
        std::fs::write(mods_dir.join("custom.jar"), b"custom").unwrap();

        let inst = test_instance(&[]);

        let plan = ModSync::plan_remove(&tmp, &inst, &lock, 0).unwrap();
        assert_eq!(plan.to_delete, vec![mods_dir.join("mod-a.jar")]);

        // custom.jar must be preserved in lock
        let remaining: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining, vec!["custom-mod"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_preserves_entries_outside_the_removed_cone() {
        // A modpack instance: nothing is declared in mcv.toml, every entry came from the pack
        // manifest. Removing one must not touch the others.
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let mut lock = Lock::new("1.21.1", "");
        for (slug, file) in [("AANobbMI", "alpha.jar"), ("P7dR8mSH", "beta.jar")] {
            let mut m = test_mod(slug, file, "sha", &[], "both");
            m.project_id = slug.to_string();
            lock.mods.push(m);
        }
        std::fs::write(mods_dir.join("alpha.jar"), b"a").unwrap();
        std::fs::write(mods_dir.join("beta.jar"), b"b").unwrap();

        let inst = test_instance(&[]);
        let plan = ModSync::plan_remove(&tmp, &inst, &lock, 1).unwrap();

        assert_eq!(plan.to_delete, vec![mods_dir.join("beta.jar")]);
        assert_eq!(plan.pruned_orphans, 0, "pack entries are not orphans");
        let remaining: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining, vec!["AANobbMI"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_preserves_lock_only_entries_without_edges() {
        // Locks written before dependency edges existed: `a` is declared, `lib` is not
        // referenced by anything. Removing `b` must not delete `lib`.
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(test_mod("a", "a.jar", "sa", &[], "both"));
        lock.mods
            .push(test_mod("lib", "lib.jar", "sl", &[], "both"));
        lock.mods.push(test_mod("b", "b.jar", "sb", &[], "both"));
        for f in ["a.jar", "lib.jar", "b.jar"] {
            std::fs::write(mods_dir.join(f), b"x").unwrap();
        }

        let inst = test_instance(&[("a", "*")]);
        let plan = ModSync::plan_remove(&tmp, &inst, &lock, 2).unwrap();

        assert_eq!(plan.to_delete, vec![mods_dir.join("b.jar")]);
        let remaining: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining, vec!["a", "lib"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_rejects_dangling_dependency_edges() {
        let tmp = tempfile::tempdir().unwrap();
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(test_mod("a", "a.jar", "sa", &["b"], "both"));
        lock.mods.push(test_mod("b", "b.jar", "sb", &[], "both"));
        let inst = test_instance(&[("a", "*")]);
        assert!(ModSync::plan_remove(tmp.path(), &inst, &lock, 1).is_err());
        assert_eq!(lock.mods[0].dependencies, ["b"]);
    }

    #[test]
    fn test_plan_remove_diamond_dependency_pruning() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // Mod A -> Mod B -> Mod Common
        // Mod C -> Mod Common
        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("mod-a", "mod-a.jar", "sha-a", &["mod-b"], "both"));
        lock.mods.push(test_mod(
            "mod-b",
            "mod-b.jar",
            "sha-b",
            &["mod-common"],
            "both",
        ));
        lock.mods.push(test_mod(
            "mod-c",
            "mod-c.jar",
            "sha-c",
            &["mod-common"],
            "both",
        ));
        lock.mods.push(test_mod(
            "mod-common",
            "mod-common.jar",
            "sha-cmn",
            &[],
            "both",
        ));

        for name in &["mod-a.jar", "mod-b.jar", "mod-c.jar", "mod-common.jar"] {
            std::fs::write(mods_dir.join(name), b"jar data").unwrap();
        }

        // Remove Mod A, Mod C remains declared
        let inst = test_instance(&[("mod-c", "*")]);
        let plan = ModSync::plan_remove(&tmp, &inst, &lock, 0).unwrap();

        // Mod A deleted, Mod B (only needed by A) pruned!
        // Mod Common must NOT be deleted because Mod C still reaches it!
        assert_eq!(plan.to_delete.len(), 2);
        assert!(plan.to_delete.contains(&mods_dir.join("mod-a.jar")));
        assert!(plan.to_delete.contains(&mods_dir.join("mod-b.jar")));
        assert!(!plan.to_delete.contains(&mods_dir.join("mod-common.jar")));

        let remaining: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining, vec!["mod-c", "mod-common"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
