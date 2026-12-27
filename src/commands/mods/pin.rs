//! `mcv pin` — declare which Minecraft version and loader this instance runs, like
//! `uv python pin`. It only edits `mcv.toml`; `--lock` additionally resolves, and `--dry-run`
//! reports what a target change would cost without writing anything.

use anyhow::{Context, Result};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::manifest::{VersionManifest, resolve_version};
use crate::mc::modsync::{ModSync, SyncPlan};
use crate::mc::plan::declaration_delta;
use crate::mc::resolve::{Target, Upgrade};
use crate::net::download::Downloader;

pub struct Options<'a> {
    pub mc: &'a str,
    pub loader: Option<&'a str>,
    pub lock: bool,
    pub dry_run: bool,
    pub prerelease: &'a str,
    pub exclude_newer: Option<&'a str>,
    pub json: bool,
}

pub async fn run(opts: &Options<'_>) -> Result<()> {
    let dir = std::env::current_dir()?;
    let _guard = (!opts.dry_run)
        .then(|| crate::server_pack::utils::OutputLock::acquire(&dir))
        .transpose()?;
    let inst = Instance::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);
    let prerelease = super::lock::parse_prerelease(opts.prerelease)?;

    let target = Target {
        minecraft: if opts.mc == inst.instance.minecraft
            && !crate::mc::version::is_selector(opts.mc)
        {
            crate::mc::version::validate_version_id(opts.mc)?;
            opts.mc.to_owned()
        } else {
            canonical_mc(&dl, opts.mc).await?
        },
        loader: opts
            .loader
            .map(str::to_string)
            .unwrap_or_else(|| inst.instance.loader.clone()),
        prerelease,
        exclude_newer: opts.exclude_newer.map(str::to_string),
        upgrade: Upgrade::None,
        with_dependencies: true,
    };

    let updated = declaration_delta(&inst, &target);
    let next = updated.as_ref().unwrap_or(&inst);
    if (opts.dry_run || opts.lock) && target.loader == "none" && !next.dependencies.is_empty() {
        anyhow::bail!("instance has no mod loader configured, no mods to lock");
    }
    // Resolve first. A rejected pin must not publish a new declaration with the old lock.
    let prepared = if opts.dry_run || opts.lock {
        let lock = Lock::load_or_new(&dir)?;
        let plan = super::lock::plan_for(
            &dir,
            next,
            &lock,
            &target,
            crate::mc::index::Budget::default(),
        )
        .await?;
        super::lock::report(&plan, &target, opts.json);
        if !plan.complete {
            anyhow::bail!("nothing was written");
        }
        if opts.dry_run {
            return Ok(());
        }
        Some(super::lock::prepare_lock(&dir, next, lock, &plan, &target).await?)
    } else {
        None
    };

    if updated.is_some() {
        super::backup_metadata(&dir, "mcv.toml")?;
        if dir.join("mcv.lock").try_exists()? {
            super::backup_metadata(&dir, "mcv.lock")?;
        }
    }
    if let Some(lock) = prepared {
        ModSync::apply_changes(
            &dl,
            &dir,
            &SyncPlan::metadata_only(lock),
            updated.as_ref(),
            None,
        )
        .await?;
    } else if let Some(updated) = &updated {
        updated.save(&dir)?;
    }

    if opts.json {
        if !opts.lock {
            println!(
                "{}",
                serde_json::json!({"changed":updated.is_some(),"minecraft":target.minecraft,"loader":target.loader})
            );
        }
    } else {
        let action = if updated.is_some() {
            "pinned"
        } else {
            "already pinned to"
        };
        crate::util::info(format!(
            "{action} minecraft {} ({})",
            target.minecraft, target.loader
        ));
        if updated.is_some() && !opts.lock {
            crate::util::info("mcv.lock is now out of date (run 'mcv lock')");
        }
    }
    Ok(())
}

/// Turn `latest-release`, a range like `26.x`, or a version id into a concrete version id.
///
/// Only the version manifest is fetched — no client jar, no libraries — so pinning stays cheap.
async fn canonical_mc(dl: &Downloader, spec: &str) -> Result<String> {
    let text = dl
        .get_text(crate::mc::version::MANIFEST_URL)
        .await
        .context("failed to fetch the Minecraft version manifest")?;
    let manifest: VersionManifest =
        serde_json::from_str(&text).context("failed to parse version manifest")?;
    let version = resolve_version(&manifest, spec, None)
        .with_context(|| format!("unknown Minecraft version: {spec}"))?;
    Ok(version.id.clone())
}
