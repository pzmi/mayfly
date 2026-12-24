//! The supervisor: `launcher supervise`, a child of the launch in a session of its own, which
//! starts the runner, waits for it and records how it ended. It holds none of the exec's streams,
//! so the exec ends while the runner runs (pinned by
//! `tests/contract/launch.rs::should_end_the_exec_while_the_runner_runs_when_it_was_started`).
//!
//! Descriptors above 2 that the guest agent leaked into the exec would reach the runner too and
//! could keep the exec open. They cannot be closed without `unsafe`, so the log names them. Pinned by
//! `tests/contract/launch.rs::should_name_a_leaked_descriptor_in_the_log_when_the_exec_was_given_one`.
//!
//! What a crash leaves behind, step by step; no row starts a second runner:
//!
//! | The process dies | Left behind | `status` | The next launch |
//! |:--|:--|:--|:--|
//! | launcher, before the config is whole | nothing; a supervisor given less than it was told exits | `none` | may start one |
//! | launcher, after the hand-over | the supervisor goes on | `running` | `launched` |
//! | supervisor, before the marker | at most the room for an exit code | `none` | may start one |
//! | supervisor, between the marker and the runner | a marker, no runner | `running`, supervisor `gone` | `launched` |
//! | supervisor, while the runner runs | the runner, its exit code lost | `running`, supervisor `gone` | `launched` |
//! | the guest, after the marker | the marker, synced before the runner started | `running`, supervisor `gone` | `launched` |
//!
//! Pinned, row by row, by the tests in `tests/contract/launch.rs`:
//! `should_let_the_next_launch_start_when_a_launcher_died_before_the_config`,
//! `should_start_nothing_when_the_config_was_cut_short_on_its_way`,
//! `should_see_the_runner_to_its_end_when_the_launcher_died_after_the_hand_over`,
//! `should_never_start_a_runner_when_only_the_marker_is_there` (the fourth and the last row, staged
//! by writing the marker) and `should_say_the_supervisor_is_gone_when_it_was_killed`.
//!
//! The kernel frees the locks of a process that dies. A launcher that read the config and then died,
//! or whose supervisor died before it reported, does not exit 0, so the host calls that launch
//! unknown and never failed (ADR 0082).

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Child, ExitStatus};
use std::thread;
use std::time::Duration;

use crate::bounded::{self, Config};
use crate::guest::Guest;
use crate::launch::CONFIG_LIMIT;
use crate::state::{SUPERVISOR_LOCK, State};
use crate::{Failure, child, exit, platform, say};

/// The supervisor's report: the marker is written and the runner started, or its failure to start
/// recorded as an exit.
pub const STARTED: &str = "started";

/// The most bytes of the report: [`STARTED`], or why no runner was started.
pub const REPORT_LIMIT: usize = 1024;

/// How often recording the exit code is tried again.
const RECORD_RETRY: Duration = Duration::from_secs(1);

/// The environment variable that carries the config into the runner (ADR 0082).
pub const CONFIG_VARIABLE: &str = "ACTIONS_RUNNER_INPUT_JITCONFIG";

/// The exit code recorded for a runner that could not be started, as a shell reports it.
pub const NOT_STARTED: i32 = 127;

/// How long the launcher may take to hand over a config it already holds.
const HAND_OVER_DEADLINE: Duration = Duration::from_secs(10);

/// The most digits of the config's length.
const LENGTH_LIMIT: usize = 6;

/// Runs the supervisor to the runner's end. Why it started none goes to the launcher in place of the
/// report, since its own stderr is nobody's. Pinned by
/// `tests/contract/launch.rs::should_start_nothing_and_say_why_when_the_exit_has_no_room`.
///
/// # Errors
/// Any failure before the runner was started; none of them leaves a runner behind.
pub fn supervise(guest: &Guest) -> Result<u8, Failure> {
    // before this process opens a file of its own
    let leaked = leaked();
    let (state, _alive, log, config) = prepare(guest).inspect_err(|failure| {
        let _unread = say(&format!("{}\n", failure.message));
    })?;
    if !leaked.is_empty() {
        let _logged = writeln!(&log, "launcher: inherited descriptors: {leaked:?}");
    }
    let started = start(guest, &config, &log);
    drop(config);
    // the launcher may be gone: the runner runs all the same
    let _reported = report();
    let code = match started {
        Ok(mut runner) => {
            let ended = runner
                .wait()
                .map_err(|e| Failure::io("waiting for the runner", &e))?;
            code_of(ended)
        }
        Err(e) => {
            let _logged = writeln!(&log, "launcher: run.sh could not be started: {e}");
            NOT_STARTED
        }
    };
    record(&state, &log, code);
    Ok(exit::OK)
}

/// Everything before the runner's start, the marker last: the state, the lock that says this
/// supervisor lives, the runner's log and the config.
fn prepare(guest: &Guest) -> Result<(State, File, File, Config), Failure> {
    let config = receive()?;
    // fails for a process-group leader, which a child of the launch never is
    rustix::process::setsid().map_err(|e| Failure::io("a session of its own", &e.into()))?;
    let state = State::open(guest)?;
    let used = || Failure::new(exit::LAUNCHED, "a runner was launched here");
    let alive = state
        .lock(SUPERVISOR_LOCK, Duration::ZERO)
        .map_err(|e| Failure::io("the supervisor lock", &e))?
        .ok_or_else(|| Failure::new(exit::LAUNCHED, "another supervisor lives"))?;
    if state
        .launched()
        .map_err(|e| Failure::io("the launch marker", &e))?
    {
        return Err(used());
    }
    let log = state
        .log()
        .map_err(|e| Failure::io("the runner's log", &e))?;
    state
        .reserve_exit()
        .map_err(|e| Failure::io("room for the runner's exit code", &e))?;
    if state
        .claim()
        .map_err(|e| Failure::io("the launch marker", &e))?
    {
        Ok((state, alive, log, config))
    } else {
        Err(used())
    }
}

/// Records the exit code, however long that takes: without it the host never learns that the
/// runner ended. Meanwhile `status` does not say `exited`, and the log says why. Pinned by
/// `tests/contract/launch.rs::should_record_the_exit_once_it_can_when_the_first_try_failed`. It ends
/// without a record only when the state directory is gone or no directory any more, since nothing
/// could read the code there. Pinned by
/// `tests/contract/launch.rs::should_end_the_supervisor_when_the_state_directory_is_gone`. A disk
/// that the job left read-only keeps it trying, once a second, until the VM ends.
fn record(state: &State, log: &File, code: i32) {
    let mut told = false;
    while let Err(e) = state.record_exit(code) {
        if state.gone() {
            return;
        }
        if !told {
            let mut log = log;
            let _logged = writeln!(log, "launcher: the exit code is not recorded yet: {e}");
            told = true;
        }
        if no_room(e.kind()) {
            let _shortened = state.shorten_log();
        }
        thread::sleep(RECORD_RETRY);
    }
}

/// Whether the disk, or this user's share of it, is full. Pinned by
/// `tests::should_see_a_full_disk_when_it_is_only_the_user_s_share`.
fn no_room(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// The open descriptors above 2. The listing's own is closed again when each is looked at. None
/// where the kernel gives no list.
fn leaked() -> Vec<u32> {
    let listed: Vec<u32> = fs::read_dir(platform::DESCRIPTORS)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect();
    let mut open: Vec<u32> = listed
        .into_iter()
        .filter(|fd| *fd > 2 && fs::metadata(format!("{}/{fd}", platform::DESCRIPTORS)).is_ok())
        .collect();
    open.sort_unstable();
    open
}

fn report() -> Result<u8, Failure> {
    say(&format!("{STARTED}\n"))
}

/// Reads the config the launcher sent and checks that it is whole. Pinned by
/// `tests/contract/launch.rs::should_start_nothing_when_the_config_was_cut_short_on_its_way`.
fn receive() -> Result<Config, Failure> {
    let stdin = io::stdin();
    let length = bounded::line(&stdin, LENGTH_LIMIT, HAND_OVER_DEADLINE)?;
    let length = length
        .parse()
        .ok()
        .filter(|length| (1..=CONFIG_LIMIT).contains(length))
        .ok_or_else(|| Failure::new(exit::USAGE, "the config's length"))?;
    bounded::config(&stdin, length, HAND_OVER_DEADLINE)
}

/// Starts `run.sh` in the runner's directory, its output in `log`, in a process group of its own: a
/// job that signals its group, as `trap 'kill 0' EXIT` does, must not reach this process. Pinned by
/// `tests/contract/launch.rs::should_record_the_signal_when_the_runner_signals_its_own_group`.
fn start(guest: &Guest, config: &Config, log: &std::fs::File) -> io::Result<Child> {
    let dir = guest.runner();
    child::command(&dir.join("run.sh"))
        .current_dir(&dir)
        .envs(child::runner_login(guest))
        .env(CONFIG_VARIABLE, OsStr::from_bytes(config.bytes()))
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .process_group(0)
        .spawn()
}

/// The exit code a shell would report: 128 plus the signal for a runner a signal ended. Pinned by
/// `tests::should_add_128_to_the_signal_when_a_signal_ended_the_runner`.
fn code_of(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_see_a_full_disk_when_it_is_only_the_user_s_share() {
        // given: ENOSPC, EDQUOT, EROFS
        let errors = [
            rustix::io::Errno::NOSPC,
            rustix::io::Errno::DQUOT,
            rustix::io::Errno::ROFS,
        ];

        // when
        let full = errors.map(|errno| no_room(io::Error::from(errno).kind()));

        // then
        assert_eq!(full, [true, true, false]);
    }

    #[test]
    fn should_add_128_to_the_signal_when_a_signal_ended_the_runner() {
        // given: raw wait statuses, an exit with 7 and an end by SIGTERM
        let statuses = [7 << 8, 15].map(ExitStatus::from_raw);

        // when
        let codes = statuses.map(code_of);

        // then
        assert_eq!(codes, [7, 143]);
    }
}
