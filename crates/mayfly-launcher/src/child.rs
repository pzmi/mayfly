//! The launcher's children: the only place it builds one. Every child starts from an empty
//! environment (ADR 0058) and gets the few variables a login would have.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::bounded;
use crate::guest::Guest;
use crate::platform;

/// How long a program that answers a question about the guest may take.
pub const HELPER_DEADLINE: Duration = Duration::from_secs(5);

/// The most bytes such an answer may have.
const ANSWER_LIMIT: usize = 64 * 1024;

/// The variables taken over from the exec's environment when it has them. Everything else in it
/// stays behind.
const PASSED_ON: &[&str] = &["PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "TMPDIR"];

/// Where a coverage build's children write their profiles; no other build passes it on.
#[cfg(coverage)]
const INSTRUMENTATION: &[&str] = &["LLVM_PROFILE_FILE"];
/// Where a coverage build's children write their profiles; no other build passes it on.
#[cfg(not(coverage))]
const INSTRUMENTATION: &[&str] = &[];

/// A child running `program` with an empty environment and all three streams on `/dev/null`: a
/// caller opens what it needs, so nothing the launcher holds reaches a child by omission.
#[must_use]
pub fn command(program: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// The environment of a login in this guest: [`PASSED_ON`] where the exec has them, else what the
/// account and the platform say. An agent started by the system, not by a login, has no `HOME`,
/// and most build tools fail without one. Pinned by
/// `tests/contract/launch.rs::should_give_the_runner_a_login_s_environment_when_the_exec_has_none`.
#[must_use]
pub fn login(guest: &Guest) -> Vec<(OsString, OsString)> {
    let mut found: Vec<(OsString, OsString)> = PASSED_ON
        .iter()
        .chain(INSTRUMENTATION)
        .filter_map(|name| Some((OsString::from(name), std::env::var_os(name)?)))
        .collect();
    let mut default = |name: &str, value: &str| {
        if !value.is_empty() && !found.iter().any(|(known, _)| known == name) {
            found.push((name.into(), value.into()));
        }
    };
    default("PATH", platform::PATH);
    default("LANG", platform::LANG);
    let missing = ["HOME", "USER", "LOGNAME", "SHELL"]
        .iter()
        .any(|name| std::env::var_os(name).is_none());
    let uid = rustix::process::geteuid().as_raw();
    if missing && let Some(account) = platform::account(guest, uid) {
        default("HOME", &account.home);
        default("USER", &account.name);
        default("LOGNAME", &account.name);
        default("SHELL", &account.shell);
    }
    found
}

/// [`login`] less what only the launcher's own processes get, plus what the runner's scripts need
/// to run as root, which some images' guest agents do.
#[must_use]
pub fn runner_login(guest: &Guest) -> Vec<(OsString, OsString)> {
    let mut login = login(guest);
    login.retain(|(name, _)| !INSTRUMENTATION.iter().any(|i| name == OsStr::new(i)));
    if rustix::process::geteuid().is_root() {
        login.push(("RUNNER_ALLOW_RUNASROOT".into(), "1".into()));
    }
    login
}

/// What `program` prints on stdout, when it exits 0 within [`HELPER_DEADLINE`].
///
/// # Errors
/// Any error of running it, a failure of its own, and an answer that is late or too long.
pub fn output(program: &Path, args: &[&str]) -> io::Result<String> {
    output_within(program, args, HELPER_DEADLINE)
}

/// [`output`] with a deadline. A program that misses it is killed. Pinned by
/// `tests::should_kill_a_helper_when_it_does_not_answer_in_time`.
fn output_within(program: &Path, args: &[&str], deadline: Duration) -> io::Result<String> {
    let until = Instant::now() + deadline;
    let mut child = command(program).args(args).stdout(Stdio::piped()).spawn()?;
    let answer = answer(&mut child, until);
    if answer.is_err() {
        // it may have ended by itself
        let _gone = child.kill();
        child.wait()?;
    }
    answer
}

fn answer(child: &mut Child, until: Instant) -> io::Result<String> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("it has no stdout"))?;
    let mut answer = Vec::new();
    let mut part = [0_u8; 4096];
    loop {
        let count = bounded::read(&stdout, &mut part, until)
            .map_err(|failure| io::Error::other(failure.message))?;
        if count == 0 {
            break;
        }
        answer.extend_from_slice(&part[..count]);
        if answer.len() > ANSWER_LIMIT {
            return Err(io::Error::other("its answer is too long"));
        }
    }
    loop {
        match child.try_wait()? {
            Some(status) if status.success() => {
                return Ok(String::from_utf8_lossy(&answer).into_owned());
            }
            Some(status) => return Err(io::Error::other(format!("it ended with {status}"))),
            None if Instant::now() >= until => return Err(io::ErrorKind::TimedOut.into()),
            None => thread::sleep(Duration::from_millis(5)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SH: &str = "/bin/sh";

    #[test]
    fn should_kill_a_helper_when_it_does_not_answer_in_time() {
        // given: one that never answers, and one that closes its stdout and stays
        let silent = ["-c", "exec tail -f /dev/null"];
        let closed = ["-c", "exec tail -f /dev/null >&-"];

        // when
        let late = [silent, closed]
            .map(|args| output_within(Path::new(SH), &args, Duration::from_millis(50)).is_err());

        // then: it returned, which takes the end of the child it waits for
        assert_eq!(late, [true, true]);
    }

    #[test]
    fn should_give_the_answer_only_when_the_helper_succeeds() {
        // given
        let long = Duration::from_secs(60);
        let sh = |script| output_within(Path::new(SH), &["-c", script], long).ok();

        // when
        let answers = [sh("echo yes"), sh("echo no; exit 1")];

        // then
        assert_eq!(answers, [Some("yes\n".to_owned()), None]);
    }
}
