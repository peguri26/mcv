pub mod add;
pub mod lock;
pub mod pin;
pub mod remove;
pub mod search;
pub mod sync;
pub mod tree;
pub mod update;
pub mod verify;

/// Persist backups by replacement, without following an existing link or truncating the source.
fn backup_metadata(dir: &std::path::Path, name: &str) -> anyhow::Result<()> {
    use crate::server_pack::utils::checked_destination;
    use std::path::Path;
    let original = checked_destination(dir, Path::new(name))?;
    let backup = checked_destination(dir, Path::new(&format!("{name}.bak")))?;
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    std::io::copy(&mut std::fs::File::open(original)?, staged.as_file_mut())?;
    staged.as_file().sync_all()?;
    staged.persist(backup)?;
    Ok(())
}
