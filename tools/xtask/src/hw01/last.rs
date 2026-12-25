//! Where the last run's folder is, for as long as it is there: a run that did not clean up, or one
//! whose images were kept. `hw01 --cleanup` finds it here, so nobody has to remember a path.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The last run's folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Last {
    /// The run's folder.
    pub run_dir: PathBuf,
    /// It ended, cleaned up and kept its images on purpose; `false` from its start until then.
    pub kept: bool,
}

/// Replaces `path` whole or not at all, for this user alone.
///
/// # Errors
/// It could not be written.
pub fn replace(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    let folder = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(folder).map_err(failed)?;
    // `tempfile` makes it for this user alone
    let mut next = tempfile::NamedTempFile::new_in(folder).map_err(failed)?;
    next.write_all(bytes).map_err(failed)?;
    next.as_file().sync_all().map_err(failed)?;
    next.persist(path).map_err(|e| failed(e.error))?;
    Ok(())
}

/// What `path` says, `None` when there is no such file or the folder it names is gone.
///
/// # Errors
/// It is there and cannot be read.
pub fn load(path: &Path) -> Result<Option<Last>, String> {
    Ok(noted(path)?.filter(|last| last.run_dir.exists()))
}

/// What `path` says, also when the folder it names is gone; `None` when there is no such file.
///
/// # Errors
/// As [`load`].
pub fn noted(path: &Path) -> Result<Option<Last>, String> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    serde_json::from_slice(&text).map(Some).map_err(|e| {
        format!(
            "{} does not name a run's folder ({e}): clean up with `cargo xtask hw01 --cleanup \
             <the run's folder>`, then delete that file",
            path.display()
        )
    })
}

/// Notes `last` at `path`.
///
/// # Errors
/// It could not be written.
pub fn save(path: &Path, last: &Last) -> Result<(), String> {
    let text = serde_json::to_vec(last).map_err(|e| e.to_string())?;
    replace(path, &text)
}

/// Forgets the run in `run_dir`, once that folder is gone.
pub fn forget(path: &Path, run_dir: &Path) {
    let names_it = std::fs::read(path)
        .ok()
        .and_then(|text| serde_json::from_slice::<Last>(&text).ok())
        .is_some_and(|last| last.run_dir == run_dir);
    if names_it && !run_dir.exists() {
        let _gone = std::fs::remove_file(path);
    }
}
