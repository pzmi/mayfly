//! `install-runner <X.Y.Z> <sha256>`: fetches GitHub's runner of one version, checks it against the
//! checksum the host pins, and puts it where a launch starts it (ADR 0087 decision 10). mayfly runs
//! it in a base while that is materialised, never in a job's VM.

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::guest::Guest;
use crate::state::{LAUNCH_LOCK, State};
use crate::{Failure, child, digest, exit, parse, platform};

/// How long the programs of one install may take together. The host gives an install 900 s, and one
/// that hangs must not keep the launch lock after that. Pinned by
/// `tests::should_end_before_the_host_gives_up_when_a_step_hangs`.
const INSTALL_DEADLINE: Duration = Duration::from_secs(870);

/// What the fetch is held to: HTTPS only, redirects included; no configuration file of the user's;
/// an error status fails; and one transfer leaves the other steps some
/// of [`INSTALL_DEADLINE`].
/// `-q` counts only as the first argument.
const CURL: &[&str] = &[
    "-q",
    "--fail",
    "--silent",
    "--show-error",
    "--location",
    "--proto",
    "=https",
    "--proto-redir",
    "=https",
    "--tlsv1.2",
    "--connect-timeout",
    "30",
    "--retry",
    "3",
    "--retry-max-time",
    "60",
    "--max-time",
    "720",
    "--max-filesize",
    "1073741824",
];

/// The name of an install's working directory, beside the runner's, goes on with its process id: a
/// `curl` that outlived an install which was killed writes to no path of a later one. Pinned by
/// `tests/contract/install.rs::should_replace_the_old_runner_when_installing_again`.
const STAGING: &str = "install.tmp.";

/// Where GitHub publishes the runner of `version` for a guest like this one.
fn url(version: &str) -> String {
    format!(
        "https://github.com/actions/runner/releases/download/v{version}/actions-runner-{}-{}-{version}.tar.gz",
        platform::RUNNER_OS,
        architecture()
    )
}

/// The runner packages' name of this processor. Guests are arm64; the other is for this crate's
/// own tests on a development machine.
fn architecture() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "x64",
    }
}

/// Installs the runner. Its tree is built beside its place and moved there only when everything
/// about it was checked, so a failed install leaves none that a launch could start; the package's
/// checksum comes before anything in it is unpacked or run. Pinned by
/// `tests/contract/install.rs::should_leave_the_old_runner_when_an_install_fails`.
///
/// # Errors
/// [`exit::USAGE`], [`exit::USED`], [`exit::FETCH`], [`exit::CHECKSUM`], [`exit::UNPACK`],
/// [`exit::VERSION`] as they say; [`exit::INTERNAL`] otherwise.
pub fn install(guest: &Guest, version: &str, sha256: &str) -> Result<(), Failure> {
    if !parse::is_version(version) || !parse::is_sha256(sha256) {
        return Err(Failure::new(
            exit::USAGE,
            "install-runner takes a version X.Y.Z and a SHA-256 of 64 lowercase hex digits",
        ));
    }
    let until = Instant::now() + INSTALL_DEADLINE;
    let state = State::open(guest)?;
    // so no launch starts a tree that is being replaced, and no other install works beside this one
    let _lock = state
        .lock(LAUNCH_LOCK, Duration::ZERO)
        .map_err(|e| Failure::io("the launch lock", &e))?
        .ok_or_else(|| Failure::new(exit::INTERNAL, "a launch or an install is under way"))?;
    if state
        .launched()
        .map_err(|e| Failure::io("the launch marker", &e))?
    {
        return Err(Failure::new(
            exit::USED,
            "a runner was launched in this guest; install only into a base",
        ));
    }
    let work = guest
        .home()
        .join(format!("{STAGING}{}", std::process::id()));
    let installed = clear_staging(guest)
        .map_err(|e| Failure::io("the staging directory", &e))
        .and_then(|()| install_through(guest, &work, (version, sha256), until));
    let cleared = clear_staging(guest).map_err(|e| Failure::io("the staging directory", &e));
    installed.and(cleared)?;
    // the base is stopped next: everything has to be on its disk by then
    ran(
        &mut child::command(&guest.at("bin/sync")),
        until,
        exit::INTERNAL,
        "sync",
    )
}

/// Removes what this install and any that was cut off left.
fn clear_staging(guest: &Guest) -> io::Result<()> {
    for entry in fs::read_dir(guest.home())? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(STAGING) {
            clear(&entry.path())?;
        }
    }
    Ok(())
}

/// Removes the directory `path` and what is in it, if it is there.
fn clear(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Fetches, checks, unpacks, asks and moves, with everything in the directory `work` until then.
fn install_through(
    guest: &Guest,
    work: &Path,
    (version, sha256): (&str, &str),
    until: Instant,
) -> Result<(), Failure> {
    let (package, tree) = (work.join("package.tar.gz"), work.join("runner"));
    // private, so what was checked is what is unpacked
    fs::DirBuilder::new()
        .mode(0o700)
        .create(work)
        .and_then(|()| fs::DirBuilder::new().mode(0o755).create(&tree))
        .map_err(|e| Failure::io("the staging directory", &e))?;
    ran(
        child::command(&guest.at("usr/bin/curl"))
            .args(CURL)
            .arg("--output")
            .arg(&package)
            .arg(url(version)),
        until,
        exit::FETCH,
        "fetching the runner: curl",
    )?;
    let got = digest::sha256_of(&package).map_err(|e| Failure::io("the runner's package", &e))?;
    if got != sha256 {
        return Err(Failure::new(
            exit::CHECKSUM,
            format!("the runner's package has SHA-256 {got}, not the pinned one"),
        ));
    }
    ran(
        child::command(&guest.at("usr/bin/tar"))
            .arg("-xzf")
            .arg(&package)
            .arg("-C")
            .arg(&tree)
            .arg("--no-same-owner"),
        until,
        exit::UNPACK,
        "unpacking the runner: tar",
    )?;
    if !tree.join("run.sh").is_file() {
        return Err(Failure::new(exit::UNPACK, "the package holds no run.sh"));
    }
    check_version(guest, &tree, version, until)?;
    let place = guest.runner();
    clear(&place)
        .and_then(|()| fs::rename(&tree, &place))
        .map_err(|e| Failure::io("the runner's directory", &e))
}

/// Asks the unpacked runner which version it is, which also shows that it runs in this guest.
fn check_version(guest: &Guest, tree: &Path, version: &str, until: Instant) -> Result<(), Failure> {
    let mut listener = child::command(&tree.join("bin/Runner.Listener"));
    listener
        .arg("--version")
        .current_dir(tree)
        .envs(child::runner_login(guest))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let (status, answer) = child::run(&mut listener, until).map_err(|e| {
        Failure::new(
            exit::VERSION,
            format!("the runner does not say its version here: {e}"),
        )
    })?;
    if !status.success() {
        return Err(Failure::new(
            exit::VERSION,
            format!(
                "the runner does not run here ({status}); does the image lack a library it needs?"
            ),
        ));
    }
    if answer.trim() == version {
        Ok(())
    } else {
        Err(Failure::new(
            exit::VERSION,
            format!("the package holds another runner than {version}"),
        ))
    }
}

/// Runs `command` to its end, which has to come by `until`, its own complaints on this process's
/// stderr. Pinned by `tests::should_fail_the_step_when_its_program_hangs`.
fn ran(command: &mut Command, until: Instant, code: u8, what: &str) -> Result<(), Failure> {
    let (status, _) = child::run(command.stderr(Stdio::inherit()), until)
        .map_err(|e| Failure::new(code, format!("{what} did not run to its end: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(Failure::new(code, format!("{what} ended with {status}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The deadline `mayfly-composition` gives an install, kept equal to the one in its `daemon.rs` by
    /// `tools/xtask/tests/repository_policy.rs::should_agree_on_the_deadlines_when_host_and_guest_state_them`.
    const HOST: Duration = Duration::from_secs(900);

    #[test]
    fn should_end_before_the_host_gives_up_when_a_step_hangs() {
        // given: some seconds for what is no program: the checksum, the moves, the answer
        let rest = Duration::from_secs(20);

        // when
        let longest = INSTALL_DEADLINE + child::END_DEADLINE + rest;

        // then
        assert!(longest < HOST, "{longest:?}");
    }

    #[test]
    fn should_fail_the_step_when_its_program_hangs() {
        // given
        let mut hangs = child::command(Path::new("/bin/sh"));
        hangs.args(["-c", "exec tail -f /dev/null"]);

        // when
        let until = Instant::now() + Duration::from_millis(50);
        let failed = ran(&mut hangs, until, exit::UNPACK, "tar").expect_err("late");

        // then
        assert_eq!(failed.code, exit::UNPACK);
        assert!(failed.message.starts_with("tar did not run to its end"));
    }
}
