//! [`Launchd`]: what `mayfly service` asks of launchd, and [`Launchctl`], which asks it through
//! `launchctl` (ADR 0095). Argv only, never a shell, through the same process runner as every
//! other child (a cleared environment, its own process group, a deadline, bounded output).
//!
//! Only `launchctl`'s exit status is read: the output of `print` is not an interface (its
//! manual page). The status [`NOT_FOUND`] is what macOS is reported to answer `print` with for
//! a job it does not hold; no manual page lists it, so it is to be confirmed on a Mac. Every
//! other failure is an error, never "not loaded".

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mayfly_adapter_tart::process::runner::{self, Call, Ran, Stdin};

use super::plist::EXIT_TIMEOUT;

/// The system's `launchctl`.
pub const LAUNCHCTL: &str = "/bin/launchctl";

/// How long one `launchctl` call may take: longer than a job's `ExitTimeOut`, which a `bootout`
/// may wait for.
const DEADLINE: Duration = Duration::from_secs(EXIT_TIMEOUT.as_secs() + 30);

/// `launchctl print`'s status for a job launchd does not hold ("Could not find service").
pub const NOT_FOUND: i32 = 113;

/// How long [`Launchd::pause`] waits.
pub const PAUSE: Duration = Duration::from_millis(500);

/// A `launchctl` call that did not succeed: which, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchctlError {
    /// The subcommand.
    pub subcommand: &'static str,
    /// What happened.
    pub why: String,
}

impl std::fmt::Display for LaunchctlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`launchctl {}` {}", self.subcommand, self.why)
    }
}

/// The user's GUI domain, as `mayfly service` uses it.
pub trait Launchd {
    /// Whether the job `label` is loaded: `launchctl print` of it succeeds.
    ///
    /// # Errors
    /// [`LaunchctlError`] when the question was not answered.
    fn loaded(&mut self, label: &str) -> Result<bool, LaunchctlError>;

    /// Loads the job `plist` describes.
    ///
    /// # Errors
    /// [`LaunchctlError`].
    fn bootstrap(&mut self, plist: &Path) -> Result<(), LaunchctlError>;

    /// Unloads the job `plist` describes, which sends it `SIGTERM`.
    ///
    /// # Errors
    /// [`LaunchctlError`].
    fn bootout(&mut self, plist: &Path) -> Result<(), LaunchctlError>;

    /// Waits a moment before the job is looked at again.
    fn pause(&mut self);
}

/// [`Launchd`] through the `launchctl` program.
#[derive(Debug, Clone)]
pub struct Launchctl {
    program: PathBuf,
    uid: u32,
    deadline: Duration,
}

impl Launchctl {
    /// `program` for the GUI domain of `uid`. Production passes [`LAUNCHCTL`].
    #[must_use]
    pub fn new(program: PathBuf, uid: u32) -> Self {
        Self {
            program,
            uid,
            deadline: DEADLINE,
        }
    }

    /// Each call bounded by `deadline` instead.
    #[must_use]
    pub fn within(self, deadline: Duration) -> Self {
        Self { deadline, ..self }
    }

    /// The exit status of `launchctl <args>`, and its stderr.
    fn call(
        &self,
        subcommand: &'static str,
        args: Vec<OsString>,
    ) -> Result<(i32, String), LaunchctlError> {
        let failed = |why: &str| LaunchctlError {
            subcommand,
            why: why.to_owned(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| failed("could not be run: no runtime"))?;
        let all = std::iter::once(OsString::from(subcommand))
            .chain(args)
            .collect();
        let ran = runtime.block_on(runner::run(Call {
            program: &self.program,
            args: all,
            environment: &[],
            deadline: self.deadline,
            output_limit: 64 << 10,
            redact: &[],
            stdin: Stdin::Null,
        }));
        match ran {
            Ran::Exited(exited) => match exited.code {
                Some(code) => Ok((code, exited.stderr.trim().to_owned())),
                None => Err(failed("was killed by a signal")),
            },
            Ran::TimedOut => Err(failed("did not end in time")),
            Ran::SpawnFailed(_) => Err(failed("could not be started")),
            Ran::Lost(_) => Err(failed("could not be read")),
        }
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn change(&self, subcommand: &'static str, plist: &Path) -> Result<(), LaunchctlError> {
        let args = vec![self.domain().into(), plist.as_os_str().to_owned()];
        match self.call(subcommand, args)? {
            (0, _) => Ok(()),
            (code, stderr) => Err(LaunchctlError {
                subcommand,
                why: format!("exited {code}: {stderr}"),
            }),
        }
    }
}

impl Launchd for Launchctl {
    fn loaded(&mut self, label: &str) -> Result<bool, LaunchctlError> {
        let target = format!("{}/{label}", self.domain());
        match self.call("print", vec![target.into()])? {
            (0, _) => Ok(true),
            (NOT_FOUND, _) => Ok(false),
            (code, stderr) => Err(LaunchctlError {
                subcommand: "print",
                why: format!("exited {code}: {stderr}"),
            }),
        }
    }

    fn bootstrap(&mut self, plist: &Path) -> Result<(), LaunchctlError> {
        self.change("bootstrap", plist)
    }

    fn bootout(&mut self, plist: &Path) -> Result<(), LaunchctlError> {
        self.change("bootout", plist)
    }

    fn pause(&mut self) {
        std::thread::sleep(PAUSE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_outwait_the_stop_when_no_other_deadline_is_asked() {
        // given
        let program = PathBuf::from(LAUNCHCTL);

        // when
        let launchctl = Launchctl::new(program, 501);

        // then: `bootout` may wait out `ExitTimeOut` before it answers, and no call hangs
        assert_eq!(launchctl.deadline, EXIT_TIMEOUT + Duration::from_secs(30));
    }
}
