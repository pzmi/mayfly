//! The release steps of `release.yml` (OPS-03, foundation.md section 7.4): the workflow only
//! calls these, so what a release holds and what refuses it run and are tested on any Linux.
//!
//! `release-verify` decides whether a tag may be released (`release-blockers` shows what blocks
//! every one), `set-version` changes the version, `release-check` builds, packages and
//! smoke-tests the archive of the host's own target, `sbom` writes the CycloneDX document alone,
//! and `release-assemble` checks the set of files a release publishes and writes `SHA256SUMS`
//! and the Homebrew formula.

mod blockers;
mod brew;
mod inventory;
mod package;
mod set_version;
mod verify;

#[cfg(test)]
mod workflow_tests;

use std::path::Path;

use crate::repo;

pub use blockers::show as show_blockers;
pub use inventory::sbom;
pub use package::{assemble, check};
pub use set_version::set_version;
pub use verify::{Request as VerifyRequest, verify};

/// The targets a release ships (D2, ADR 0003): the product, and the Linux build the tests use.
pub const TARGETS: &[&str] = &[MACOS, LINUX];
/// The product's target.
pub const MACOS: &str = "aarch64-apple-darwin";
/// The Linux target.
pub const LINUX: &str = "x86_64-unknown-linux-gnu";

/// Where the release is downloaded from, as the formula names it.
const REPOSITORY_URL: &str = "https://github.com/pzmi/mayfly";

/// The `[workspace.package] version` of the manifest at `root`.
fn workspace_version(root: &Path) -> Result<String, String> {
    let path = root.join("Cargo.toml");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let manifest: toml::Table =
        toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    manifest
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("version"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{}: no [workspace.package] version", path.display()))
}

/// The name of one target's archive, without its extension: also the directory inside it.
fn archive_name(version: &str, target: &str) -> String {
    format!("mayfly-{version}-{target}")
}

/// Runs a release step over the repository and turns its error into an exit code.
pub fn report(step: &str, outcome: Result<(), String>) -> i32 {
    match outcome {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("xtask: {step}: {err}");
            1
        }
    }
}

/// The version every step releases.
fn version() -> Result<String, String> {
    workspace_version(&repo::root())
}
