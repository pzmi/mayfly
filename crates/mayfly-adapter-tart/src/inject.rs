//! mayfly's own launcher, put into a booted base (ADR 0097 decision 1), before the runner is
//! installed and never into a job's VM.
//!
//! Each step is one `tart exec` of a program every guest has, by its full path:
//!
//! ```text
//! /usr/bin/id -u                       every second until it is answered
//! /usr/bin/id -g
//! /usr/bin/sudo -n /usr/bin/id -u      only for a user that is not root: 0, or no base
//! /bin/mkdir -p <the launcher's directory>
//! /bin/test ! -d <launcher>            `mv` would put the file into it
//! /bin/rm -f <launcher>.new            `dd` would write through a link, or into a file others hold
//! exec -i: /bin/dd of=<launcher>.new   the file on stdin
//! /usr/sbin/chown 0:0 <the directory> <launcher>.new
//! /bin/chmod 0755 <the directory> <launcher>.new
//! /bin/mv -f <launcher>.new <launcher>
//! <launcher> setup <uid> <gid>         answers with the SHA-256 of its own file
//! ```
//!
//! That is macOS; on Linux `chown` is `/bin/chown` and `test` is `/usr/bin/test`, which is in `/bin`
//! only where the two are one directory. What changes the guest runs under
//! `/usr/bin/sudo -n` for a user that is not root. The file is
//! written beside its place and renamed: macOS kills a program whose signed file changed under it.
//! Pinned by
//! `tests/tart/images/inject.rs::should_run_exactly_these_commands_when_the_agent_runs_as_root_or_not`.
//!
//! The digest `setup` answers with must be the one of the bytes that were sent, and its revision the
//! one the host has for it, or every such base would be recorded as another launcher than it holds.
//! Pinned by
//! `tests/tart/images/inject.rs::should_make_no_base_when_the_launcher_answers_another_digest`.
//! It detects a broken copy, not a hostile image: what answers runs inside the guest, and a hostile
//! one answers whatever is asked for. An image is trusted by the operator's digest pin.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use mayfly_data::VmError;
use serde::Deserialize;
use tokio::time::Instant;

use crate::guest::{LAUNCHER, agent_unreachable};
use crate::images::RunnerPlatform;
use crate::process::runner::Stdin;
use crate::provider::effect_failed;
use crate::tart::{CallError, TartCli};
use crate::verify::sha256_hex;

/// The directory [`LAUNCHER`] is in.
const DIRECTORY: &str = "/usr/local/libexec/mayfly";
/// Where the file is written before it is renamed to [`LAUNCHER`].
const BESIDE: &str = "/usr/local/libexec/mayfly/launcher.new";
/// [`BESIDE`] as `dd` takes it.
const DD_TARGET: &str = "of=/usr/local/libexec/mayfly/launcher.new";

/// How a user that is not root runs a program as root without being asked for a password.
const SUDO: [&str; 2] = ["/usr/bin/sudo", "-n"];

/// The most bytes of an answer kept.
const ANSWER_LIMIT: usize = 4096;

/// The most time one try to reach the guest's agent takes: a try that hangs while the guest boots
/// must not use up the whole wait.
const TRY: Duration = Duration::from_secs(10);

/// How `test` says no.
const NO: i32 = 1;

/// The launcher's exit code for a guest that a runner was launched in.
const USED: i32 = 14;

/// The launcher mayfly ships for one guest OS: its bytes and their digest, in memory, so that
/// replacing the file under a running daemon changes nothing.
#[derive(Clone, PartialEq, Eq)]
pub struct GuestLauncher {
    revision: u32,
    bytes: Arc<[u8]>,
    sha256: String,
}

impl GuestLauncher {
    /// The launcher of `revision` whose file is `bytes`.
    #[must_use]
    pub fn new(revision: u32, bytes: &[u8]) -> Self {
        Self {
            revision,
            sha256: sha256_hex(bytes),
            bytes: bytes.into(),
        }
    }

    /// Which launcher it is: what decides whether a base is stale.
    #[must_use]
    pub const fn revision(&self) -> u32 {
        self.revision
    }

    /// The SHA-256 of the file, 64 lowercase hex digits.
    #[must_use]
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

impl fmt::Debug for GuestLauncher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuestLauncher")
            .field("revision", &self.revision)
            .field("bytes", &self.bytes.len())
            .field("sha256", &self.sha256)
            .finish()
    }
}

/// Why a base did not get the launcher, for the operator: each asks for something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    /// The guest's agent never answered: the image has none, or the guest did not boot in time.
    AgentUnreachable,
    /// The guest did not say as whom the agent runs.
    UserUnknown,
    /// The agent's user is not root and `sudo` wants a password or is missing.
    NoRoot,
    /// The image has a directory in the launcher's place.
    PlaceIsADirectory,
    /// The file could not be written.
    CopyFailed,
    /// The launcher did not run, or could not make its directories.
    SetupFailed,
    /// A runner was launched in the guest the image was made from.
    ImageRanARunner,
    /// What answered is not the file that was sent.
    AnotherLauncher,
}

impl Reason {
    const fn as_str(self) -> &'static str {
        match self {
            Self::AgentUnreachable => "agent_unreachable",
            Self::UserUnknown => "user_unknown",
            Self::NoRoot => "no_root_or_passwordless_sudo",
            Self::PlaceIsADirectory => "place_is_a_directory",
            Self::CopyFailed => "copy_failed",
            Self::SetupFailed => "setup_failed",
            Self::ImageRanARunner => "image_ran_a_runner",
            Self::AnotherLauncher => "another_launcher",
        }
    }
}

/// A step that failed: why, what that means for the base, and what the call said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refused {
    reason: Reason,
    err: VmError,
    /// The exit code, when the call ended with one.
    code: Option<i32>,
    timed_out: bool,
}

impl Refused {
    /// The call itself failed.
    fn by(reason: Reason, call: &CallError) -> Self {
        Self {
            reason,
            err: effect_failed(call),
            code: match call {
                CallError::Refused { code, .. } => Some(*code),
                _ => None,
            },
            timed_out: matches!(call, CallError::TimedOut),
        }
    }

    /// The call succeeded with an answer that will not do.
    const fn answer(reason: Reason) -> Self {
        Self {
            reason,
            err: VmError::Definite,
            code: None,
            timed_out: false,
        }
    }
}

type Step<T> = Result<T, Refused>;

#[derive(Deserialize)]
struct SetUp {
    v: u32,
    launcher: u32,
    contract: u32,
    sha256: String,
}

/// One base being given its launcher.
struct Guest<'a> {
    tart: &'a TartCli,
    base: &'a str,
    until: Instant,
    /// The time between two tries to reach the guest's agent.
    poll: Duration,
    /// Where this guest has `chown` and `test`.
    chown: &'static str,
    test: &'static str,
}

/// Puts `launcher` into the booted `base`, a guest of `platform`, and lets it make its directories,
/// all `within` that time, the wait for the guest's agent included, which is asked every `poll`.
///
/// # Errors
/// What the failed step means for the base (`effect_failed`), and whether time ran out; the reason is logged as
/// `base_launcher_refused`, with the exit code and whether time ran out. The caller retires the base
/// either way.
pub(crate) async fn install_launcher(
    tart: &TartCli,
    base: &str,
    platform: RunnerPlatform,
    launcher: &GuestLauncher,
    within: Duration,
    poll: Duration,
) -> Result<(), (VmError, bool)> {
    let (chown, test) = match platform {
        RunnerPlatform::OsxArm64 => ("/usr/sbin/chown", "/bin/test"),
        RunnerPlatform::LinuxArm64 => ("/bin/chown", "/usr/bin/test"),
    };
    let guest = Guest {
        tart,
        base,
        until: Instant::now() + within,
        poll,
        chown,
        test,
    };
    guest.install(launcher).await.map_err(|refused| {
        tracing::warn!(
            base,
            reason = refused.reason.as_str(),
            code = refused.code,
            timed_out = refused.timed_out,
            "base_launcher_refused"
        );
        (refused.err, refused.timed_out)
    })
}

impl Guest<'_> {
    async fn exec(&self, argv: &[&str], stdin: Stdin<'_>) -> Result<Vec<u8>, CallError> {
        let left = self.until.saturating_duration_since(Instant::now());
        self.tart
            .exec(self.base, argv, stdin, left, ANSWER_LIMIT)
            .await
    }

    /// The user the agent runs as, once it answers. Tart refuses an `exec` before the agent is up,
    /// in words no real Tart has shown us yet (HW-01), so every refusal is asked again until the
    /// time is up, a try that ran out of its own time too: asking who one is changes nothing. What
    /// the last try said is what is reported. Pinned by
    /// `tests/tart/images/inject.rs::should_wait_for_the_guests_agent_when_it_is_not_up_yet`.
    async fn user(&self) -> Step<String> {
        let mut last = unanswered(&CallError::TimedOut);
        loop {
            let left = self.until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(last);
            }
            let asked = self.tart.exec(
                self.base,
                &["/usr/bin/id", "-u"],
                Stdin::Null,
                left.min(TRY),
                ANSWER_LIMIT,
            );
            match asked.await {
                Ok(answer) => return id(&answer),
                // the wait ended during this try, which so says nothing
                Err(CallError::TimedOut) if left < TRY => {}
                Err(err) => {
                    let retried = matches!(err, CallError::Refused { .. } | CallError::TimedOut);
                    last = unanswered(&err);
                    if !retried {
                        return Err(last);
                    }
                }
            }
            tokio::time::sleep(self.poll).await;
        }
    }

    async fn install(&self, launcher: &GuestLauncher) -> Step<()> {
        let uid = self.user().await?;
        let group = self.exec(&["/usr/bin/id", "-g"], Stdin::Null).await;
        let gid = id(&group.map_err(|e| Refused::by(Reason::UserUnknown, &e))?)?;
        let sudo: &[&str] = if uid == "0" { &[] } else { &SUDO };
        if !sudo.is_empty() {
            let asked = [sudo, &["/usr/bin/id", "-u"]].concat();
            let answer = self
                .exec(&asked, Stdin::Null)
                .await
                .map_err(|e| Refused::by(Reason::NoRoot, &e))?;
            if id(&answer)? != "0" {
                return Err(Refused::answer(Reason::NoRoot));
            }
        }
        // succeeds unless the launcher's place is a directory, or a link to one
        let no_directory = [self.test, "!", "-d", LAUNCHER];
        let steps: [(&[&str], Stdin<'_>); 7] = [
            (&["/bin/mkdir", "-p", DIRECTORY], Stdin::Null),
            (&no_directory, Stdin::Null),
            (&["/bin/rm", "-f", BESIDE], Stdin::Null),
            (&["/bin/dd", DD_TARGET], Stdin::Bytes(&launcher.bytes)),
            (&[self.chown, "0:0", DIRECTORY, BESIDE], Stdin::Null),
            (&["/bin/chmod", "0755", DIRECTORY, BESIDE], Stdin::Null),
            (&["/bin/mv", "-f", BESIDE, LAUNCHER], Stdin::Null),
        ];
        for (argv, stdin) in steps {
            self.exec(&[sudo, argv].concat(), stdin)
                .await
                .map_err(|e| {
                    let reason = if argv == no_directory && said_no(&e) {
                        Reason::PlaceIsADirectory
                    } else {
                        Reason::CopyFailed
                    };
                    Refused::by(reason, &e)
                })?;
        }
        let setup = [sudo, &[LAUNCHER, "setup", &uid, &gid]].concat();
        let answer = self.exec(&setup, Stdin::Null).await.map_err(|e| {
            let reason = match e {
                CallError::Refused { code: USED, .. } => Reason::ImageRanARunner,
                _ => Reason::SetupFailed,
            };
            Refused::by(reason, &e)
        })?;
        match serde_json::from_slice::<SetUp>(&answer) {
            Ok(up)
                if (up.v, up.contract, up.launcher) == (1, 1, launcher.revision)
                    && up.sha256 == launcher.sha256 =>
            {
                Ok(())
            }
            _ => Err(Refused::answer(Reason::AnotherLauncher)),
        }
    }
}

/// Whether `test` itself said no: Tart ends with the same code when the guest's agent is gone.
fn said_no(err: &CallError) -> bool {
    matches!(err, CallError::Refused { code: NO, .. }) && !agent_unreachable(err)
}

/// The numeric id `id` printed.
fn id(answer: &[u8]) -> Step<String> {
    std::str::from_utf8(answer)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .map(|id| id.to_string())
        .ok_or(Refused::answer(Reason::UserUnknown))
}

/// What a try to ask the guest who the agent runs as means when it is the last one.
fn unanswered(err: &CallError) -> Refused {
    let reason = match err {
        CallError::TimedOut => Reason::AgentUnreachable,
        err if agent_unreachable(err) => Reason::AgentUnreachable,
        _ => Reason::UserUnknown,
    };
    Refused {
        // asking changed nothing, so nothing is ambiguous
        err: VmError::Definite,
        ..Refused::by(reason, err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_print_the_size_and_digest_only_when_a_launcher_is_debugged() {
        // given
        let launcher = GuestLauncher::new(7, b"abc");

        // when
        let printed = format!("{launcher:?}");

        // then
        assert_eq!(
            printed,
            "GuestLauncher { revision: 7, bytes: 3, sha256: \
             \"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\" }"
        );
    }

    #[test]
    fn should_report_the_kind_of_the_last_try_when_the_user_stays_unknown() {
        // given
        let refused = |code, stderr: &str| CallError::Refused {
            code,
            stderr: stderr.to_owned(),
        };
        let tries = [
            refused(1, "is the Tart Guest Agent running?"),
            CallError::TimedOut,
            refused(1, "another text"),
            refused(127, "no such file"),
        ];

        // when
        let said = tries.map(|err| {
            let last = unanswered(&err);
            (last.reason.as_str(), last.code, last.timed_out, last.err)
        });

        // then
        let definite = VmError::Definite;
        assert_eq!(
            said,
            [
                ("agent_unreachable", Some(1), false, definite),
                ("agent_unreachable", None, true, definite),
                ("user_unknown", Some(1), false, definite),
                ("user_unknown", Some(127), false, definite),
            ]
        );
    }

    #[test]
    fn should_take_an_exit_for_a_no_only_when_the_agent_was_there() {
        // given
        let exits = [
            (1, ""),
            (1, "is the Tart Guest Agent running?"),
            (127, "no such file"),
        ];

        // when
        let no = exits.map(|(code, stderr)| {
            let stderr = stderr.to_owned();
            said_no(&CallError::Refused { code, stderr })
        });

        // then
        assert_eq!(no, [true, false, false]);
        assert!(!said_no(&CallError::TimedOut));
    }

    #[test]
    fn should_take_only_a_number_when_reading_an_id() {
        // given
        let answers: [&[u8]; 5] = [b"501\n", b"0\n", b"", b"admin\n", b"-1\n"];

        // when
        let read = answers.map(|answer| id(answer).ok());

        // then
        assert_eq!(
            read,
            [
                Some("501".to_owned()),
                Some("0".to_owned()),
                None,
                None,
                None
            ]
        );
    }
}
