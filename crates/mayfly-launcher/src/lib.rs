//! `mayfly-launcher` (guest plane): the program mayfly puts in every image base at
//! `/usr/local/libexec/mayfly/launcher` (ADR 0082 decision 4, ADR 0097). `tart exec` runs it; it
//! starts the job's runner once, detached from the exec that asked for it, and answers what
//! became of it. It shares no code with the host's crates: the contract is bytes and exit codes.
//!
//! | Verb | Input | Output | Exit |
//! |:--|:--|:--|:--|
//! | none | a line `<nonce> <mac> <length>`, then, after `ok`, the `length` bytes of the JIT config | one line: `ok`, `mismatch` or `launched`, then `<nonce> <own mac>` | 0 started, 3, 4, 5, 64, 70 |
//! | `verify` | a line: a nonce of 32 lowercase hex digits | `{"v":1,"nonce","os","uptime_ms","mac"}` | 0, 64, 70 |
//! | `status` | none | `{"v":1,"state":"none"}`, `"running"`, or `"exited"` with `code` | 0, 70 |
//! | `diagnostics` | none | the end of the runner's log | 0, 70 |
//! | `install-runner X.Y.Z <sha256>` | none | `{"v":1,"runner_version":"X.Y.Z"}` | 0, 10 to 14, 64, 70 |
//! | `setup <uid> <gid>`, as root | none | `{"v":1,"launcher","contract":1,"sha256"}` | 0, 14, 64, 70 |
//! | `version` | none | the same as `setup`'s | 0, 70 |
//! | `supervise` | internal: the framed config on a pipe | `started` | n/a |
//!
//! `v` stays 1: fields are only added, verbs are never renamed, and exit 64 also means "a verb
//! this launcher does not know". Pinned by
//! `tests/contract/questions.rs::should_exit_64_when_the_verb_or_its_arguments_are_unknown`.
//!
//! **Where the JIT config is.** It arrives on stdin and leaves in the environment of one process,
//! the runner's. In between it is in this process's memory and in a pipe to the supervisor; never
//! in an argument, a file, a log, an answer or the supervisor's environment (ADR 0014). Pinned by
//! `tests/contract/launch.rs::should_leave_the_config_only_in_the_runner_s_environment_when_a_runner_started`.
//!
//! **At most one runner.** A launch holds [`state::LAUNCH_LOCK`] from before its answer until the
//! supervisor has reported, and the supervisor starts a runner only after it created
//! [`state::LAUNCHED`] with `O_EXCL` and synced it. What a crash leaves behind is in
//! [`supervise`].

pub mod answer;
pub mod bounded;
pub mod child;
pub mod diagnostics;
pub mod digest;
pub mod guest;
pub mod install;
pub mod launch;
pub mod parse;
pub mod platform;
pub mod setup;
pub mod state;
pub mod supervise;

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use guest::Guest;

/// The launcher's exit codes, as the host reads them (ADR 0082).
pub mod exit {
    /// The verb did what it says; for a launch, the runner was started.
    pub const OK: u8 = 0;
    /// A runner was already launched in this guest; nothing was read or started.
    pub const LAUNCHED: u8 = 3;
    /// Stdin ended before the whole config; nothing was started, and the guest is as before.
    pub const NO_CONFIG: u8 = 4;
    /// This guest is not the expected one; nothing was read.
    pub const MISMATCH: u8 = 5;
    /// The runner's package could not be fetched.
    pub const FETCH: u8 = 10;
    /// The runner's package is not the pinned one.
    pub const CHECKSUM: u8 = 11;
    /// The runner's package could not be unpacked, or holds no runner.
    pub const UNPACK: u8 = 12;
    /// The unpacked runner does not run here, or is of another version.
    pub const VERSION: u8 = 13;
    /// A runner was launched in this guest, so none is installed and it is not set up as a base.
    pub const USED: u8 = 14;
    /// Malformed input, or a verb this launcher does not know.
    pub const USAGE: u8 = 64;
    /// Something the launcher needs failed; its stderr says what.
    pub const INTERNAL: u8 = 70;
    /// The launcher does not run from its fixed path.
    pub const MISPLACED: u8 = 78;
}

/// Why a verb failed: the exit code, and a message for stderr. A message never repeats input: the
/// launcher's stderr reaches the host's logs. Pinned by
/// `tests/contract/questions.rs::should_refuse_and_never_echo_when_the_nonce_or_hello_is_malformed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The exit code.
    pub code: u8,
    /// What failed, and where there is one, the fix.
    pub message: String,
}

impl Failure {
    /// A failure with `code`.
    #[must_use]
    pub fn new(code: u8, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// An [`exit::INTERNAL`] failure of `what`, for the reason `err` gives.
    #[must_use]
    pub fn io(what: &str, err: &io::Error) -> Self {
        Self::new(exit::INTERNAL, format!("{what}: {err}"))
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "launcher: {}", self.message)
    }
}

impl std::error::Error for Failure {}

/// How long the host may take to read the log.
const EXPORT_DEADLINE: Duration = Duration::from_secs(90);

const USAGE: &str = "usage: launcher [verify|status|diagnostics|version|install-runner <X.Y.Z> <sha256>|setup <uid> <gid>]";

/// Runs the launcher with this process's arguments and standard streams.
#[must_use]
pub fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let code = match run(&args) {
        Ok(code) => code,
        Err(failure) => {
            // nobody may be left to read it; the exit code still says it
            let _unread = writeln!(io::stderr(), "{failure}");
            failure.code
        }
    };
    ExitCode::from(code)
}

/// Runs the verb `args` name.
///
/// # Errors
/// The [`Failure`] whose code the process exits with.
pub fn run(args: &[OsString]) -> Result<u8, Failure> {
    let words: Vec<&str> = args
        .iter()
        .map(|arg| arg.to_str().unwrap_or_default())
        .collect();
    if words == ["version"] {
        return version();
    }
    let guest = Guest::of_this_process()?;
    match words.as_slice() {
        [] => launch::launch(&guest),
        ["verify"] => verify(&guest),
        ["status"] => {
            let status =
                state::status(&guest).map_err(|e| Failure::io("the runner's state", &e))?;
            say(&answer::status(status))
        }
        ["diagnostics"] => diagnostics::export(&guest)
            .and_then(|log| bounded::write(&io::stdout(), &log, Instant::now() + EXPORT_DEADLINE))
            .map(|()| exit::OK)
            .map_err(|e| Failure::io("the runner's log", &e)),
        ["install-runner", pin, sha256] => {
            install::install(&guest, pin, sha256)?;
            say(&answer::installed(pin))
        }
        ["setup", uid, gid] => {
            setup::setup(&guest, uid, gid)?;
            version()
        }
        ["supervise"] => supervise::supervise(&guest),
        _ => Err(Failure::new(exit::USAGE, USAGE)),
    }
}

/// Writes one answer to stdout and flushes it, so the host reads it whatever happens next.
///
/// # Errors
/// [`exit::INTERNAL`] when the host closed the stream.
pub fn say(text: &str) -> Result<u8, Failure> {
    let mut out = io::stdout().lock();
    out.write_all(text.as_bytes())
        .and_then(|()| out.flush())
        .map(|()| exit::OK)
        .map_err(|e| Failure::io("the answer", &e))
}

/// Answers the host's challenge: its nonce, and what this guest is (ADR 0082).
fn verify(guest: &Guest) -> Result<u8, Failure> {
    let line = bounded::line(&io::stdin(), launch::HELLO_LIMIT, launch::HELLO_DEADLINE)?;
    let nonce = parse::verify_nonce(&line)
        .ok_or_else(|| Failure::new(exit::USAGE, "the nonce must be 32 lowercase hex digits"))?;
    let mac = platform::mac(guest)?;
    let uptime = platform::uptime_ms(guest)?;
    say(&answer::claims(nonce, platform::OS, uptime, &mac))
}

/// Says which launcher this is: its version, the contract it speaks and its own file's SHA-256.
fn version() -> Result<u8, Failure> {
    let own = std::env::current_exe()
        .and_then(|path| digest::sha256_of(&path))
        .map_err(|e| Failure::io("the launcher's own file", &e))?;
    say(&answer::version(&own))
}
