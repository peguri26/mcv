use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::modsync::ModSync;
use crate::net::download::Downloader;

/// Remove mod: delete file + clean up orphaned dependencies + update lockfile + remove toml declaration
pub async fn run(target: &str) -> Result<()> {
    let dir = std::env::current_dir()?;
    let _guard = crate::server_pack::utils::OutputLock::acquire(&dir)?;
    let mut inst = Instance::load(&dir)?;
    let lock = Lock::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    let index = ModSync::removal_index(&lock, target)?;
    let removed = &lock.mods[index];
    let slug = removed.key();
    let name = &removed.name;

    let before = inst.dependencies.len();
    if !removed.project_id.is_empty() || removed.declared {
        let keys = removed.keys();
        inst.dependencies.retain(|name, _| {
            let key = crate::mc::source::canonical(name);
            !keys.contains(&key)
                || lock
                    .mods
                    .iter()
                    .enumerate()
                    .any(|(i, other)| i != index && other.declared && other.keys().contains(&key))
        });
    }
    let plan = ModSync::plan_remove(&dir, &inst, &lock, index)?;
    let declaration = (inst.dependencies.len() != before).then_some(&inst);
    ModSync::apply_changes(&dl, &dir, &plan, declaration, None).await?;

    if plan.pruned_orphans > 0 {
        crate::util::info(format!(
            "removed: {name} ({slug}) and pruned {} orphaned dependencies",
            plan.pruned_orphans
        ));
    } else {
        crate::util::info(format!("removed: {name} ({slug})"));
    }

    Ok(())
}
