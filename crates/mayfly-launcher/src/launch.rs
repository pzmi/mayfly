//! The launch: the handshake on the exec's own streams, then the hand-over to the supervisor
//! (ADR 0082 decision 4).

use std::io;
use std::process::{ChildStdin, Stdio};
use std::time::{Duration, Instant};

use crate::answer::{self, Reply};
use crate::bounded::{self, Config};
use crate::guest::Guest;
use crate::state::{LAUNCH_LOCK, State};
use crate::{Failure, child, exit, parse, platform, say, supervise};

/// The most bytes of the first line on stdin.
pub const HELLO_LIMIT: usize = 128;

/// How long the host may take to send the first line.
pub const HELLO_DEADLINE: Duration = Duration::from_secs(10);

/// The most bytes of a JIT config. It becomes one environment variable, and Linux takes at most
/// 128 KiB for one.
pub const CONFIG_LIMIT: usize = 64 * 1024;

/// How long the host may take to send the config after it was answered `ok`.
const CONFIG_DEADLINE: Duration = Duration::from_secs(30);

/// How long a launch waits for another one in the same guest: longer than one can hold the lock,
/// so the answer is always what became of it, never "busy". All the waits together stay under the
/// 120 s the host gives a launch, pinned by
/// `tests::should_end_before_the_host_gives_up_when_another_launch_is_waited_out`. A guest that is
/// itself stopped for a while can still start its runner later: the host calls such a launch
/// unknown, never failed.
const LOCK_DEADLINE: Duration = Duration::from_secs(50);

/// How long the supervisor may take from its start to its report, the config sent within it.
const REPORT_DEADLINE: Duration = Duration::from_secs(10);

/// Answers a launch and, when the answer is `ok`, starts the runner with the config that follows.
/// The answer is written and flushed before the config is read: the host sends it only then. It
/// returns [`exit::OK`] only after the supervisor reported. Pinned by
/// `tests/contract/launch.rs::should_answer_before_the_config_is_sent_when_the_guest_is_the_expected_one`.
///
/// # Errors
/// [`exit::USAGE`] for a malformed hello, before any answer, or a config with a NUL;
/// [`exit::NO_CONFIG`] when stdin ended before the whole config; [`exit::INTERNAL`] otherwise, before
/// the answer when no runner is installed. None of them started a runner, but for a supervisor that
/// did not report.
pub fn launch(guest: &Guest) -> Result<u8, Failure> {
    let stdin = io::stdin();
    let line = bounded::line(&stdin, HELLO_LIMIT, HELLO_DEADLINE)?;
    let hello = parse::hello(&line).ok_or_else(|| {
        Failure::new(
            exit::USAGE,
            "the first line must be `<nonce> <mac> <length>`",
        )
    })?;
    let mac = platform::mac(guest)?;
    let state = State::open(guest)?;
    let _lock = state
        .lock(LAUNCH_LOCK, LOCK_DEADLINE)
        .map_err(|e| Failure::io("the launch lock", &e))?
        .ok_or_else(|| Failure::new(exit::INTERNAL, "another launch is still under way"))?;
    let launched = state
        .launched()
        .map_err(|e| Failure::io("the launch marker", &e))?;
    if launched {
        say(&answer::reply(Reply::Launched, hello.nonce, &mac))?;
        return Ok(exit::LAUNCHED);
    }
    if !hello.mac.eq_ignore_ascii_case(&mac) {
        say(&answer::reply(Reply::Mismatch, hello.nonce, &mac))?;
        return Ok(exit::MISMATCH);
    }
    // before the answer, so the host keeps its config and the guest its one launch
    if !guest.runner().join("run.sh").is_file() {
        return Err(Failure::new(
            exit::INTERNAL,
            "no runner is installed here (`launcher install-runner`)",
        ));
    }
    say(&answer::reply(Reply::Ok, hello.nonce, &mac))?;
    let config = bounded::config(&stdin, hello.length, CONFIG_DEADLINE)?;
    if config.bytes().contains(&0) {
        return Err(Failure::new(exit::USAGE, "the config holds a NUL byte"));
    }
    hand_over(guest, &config)
}

/// Starts the supervisor, gives it the config and waits for its report.
fn hand_over(guest: &Guest, config: &Config) -> Result<u8, Failure> {
    let login = child::login(guest);
    let until = Instant::now() + REPORT_DEADLINE;
    let mut supervisor = child::command(&guest.launcher())
        .arg("supervise")
        .current_dir(guest.root())
        .envs(login)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| Failure::io("starting the supervisor", &e))?;
    let sent = supervisor
        .stdin
        .take()
        .map(|pipe| send(&pipe, config, until));
    let report = supervisor
        .stdout
        .take()
        .ok_or_else(|| Failure::new(exit::INTERNAL, "the supervisor has no stdout"))?;
    let left = until.saturating_duration_since(Instant::now());
    let line = bounded::line(&report, supervise::REPORT_LIMIT, left)
        .map_err(|_| Failure::new(exit::INTERNAL, "the supervisor did not report a start"))?;
    if let Some(Err(e)) = sent {
        return Err(Failure::io("handing over the config", &e));
    }
    if line == supervise::STARTED {
        Ok(exit::OK)
    } else {
        Err(Failure::new(
            exit::INTERNAL,
            format!("the supervisor: {line}"),
        ))
    }
}

/// Writes the config behind its length, so a supervisor whose launcher died half-way sees that it
/// is short.
fn send(pipe: &ChildStdin, config: &Config, until: Instant) -> io::Result<()> {
    let length = format!("{}\n", config.bytes().len());
    bounded::write(pipe, length.as_bytes(), until)?;
    bounded::write(pipe, config.bytes(), until)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The deadline `mayfly-composition` gives a launch, kept equal to the one in its `daemon.rs` by
    /// `tools/xtask/tests/repository_policy.rs::should_agree_on_the_deadlines_when_host_and_guest_state_them`.
    const HOST: Duration = Duration::from_secs(120);

    #[test]
    fn should_end_before_the_host_gives_up_when_another_launch_is_waited_out() {
        // given
        let helper = child::HELPER_DEADLINE + child::END_DEADLINE;
        let held = CONFIG_DEADLINE + helper + REPORT_DEADLINE;

        // when
        let longest = HELLO_DEADLINE + helper + LOCK_DEADLINE + held;

        // then
        assert!(held < LOCK_DEADLINE, "{held:?}");
        assert!(longest < HOST, "{longest:?}");
    }
}
