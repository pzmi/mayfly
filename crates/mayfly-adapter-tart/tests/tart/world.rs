//! The end of a contract's world on real Tart (`tests/real_tart_images.rs`), tested over the fake
//! (`images::witness`).

use std::path::Path;
use std::process::Output;

use serde_json::Value;

/// The local VMs that run, as Tart lists them.
fn running(tart: &impl Fn(&[&str]) -> Result<Output, String>) -> Result<Vec<String>, String> {
    let done = tart(&["list", "--format", "json", "--source", "local"])?;
    let listed: Option<Vec<Value>> = done
        .status
        .success()
        .then(|| serde_json::from_slice(&done.stdout).ok())
        .flatten();
    let vms = listed.ok_or_else(|| {
        let said = String::from_utf8_lossy(&done.stderr);
        format!(
            "its VMs could not be listed: {}: {}",
            done.status,
            said.trim()
        )
    })?;
    let named = |vm: &Value| {
        vm["Name"]
            .as_str()
            .unwrap_or("a VM without a name")
            .to_owned()
    };
    // only a plain `false` says that one does not run
    let runs = |vm: &&Value| vm["Running"] != Value::Bool(false);
    Ok(vms.iter().filter(runs).map(named).collect())
}

/// Stops what runs in the world of `dir`, whose home `tart` asks about, and removes `dir`: only when
/// Tart then says that nothing runs there. A VM whose home is gone runs on where nobody finds it.
/// Pinned by `images::witness::should_keep_a_worlds_folder_when_its_vms_cannot_be_listed` and
/// `images::witness::should_remove_a_worlds_folder_when_nothing_runs_there`.
///
/// # Errors
/// Why the folder stays.
pub fn remove(dir: &Path, tart: impl Fn(&[&str]) -> Result<Output, String>) -> Result<(), String> {
    for vm in running(&tart)? {
        let _seen_below = tart(&["stop", &vm, "--timeout", "30"]);
    }
    let left = running(&tart)?;
    if !left.is_empty() {
        return Err(format!("still running: {}", left.join(", ")));
    }
    std::fs::remove_dir_all(dir).map_err(|e| e.to_string())
}
