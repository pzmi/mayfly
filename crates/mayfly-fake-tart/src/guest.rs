//! The emulated in-guest launcher: what `exec` of [`LAUNCHER`] does inside a fake guest.
//!
//! mayfly's images carry a launcher at a fixed path (ADR 0038, ADR 0082); the fake is the
//! oracle of its contract, as it is of Tart's:
//!
//! ```text
//! exec -i <vm> <launcher>              launch: a handshake, then the JIT config. stdin's first
//!                                      line is `<nonce> <expected mac> <length>`, the config's bytes,
//!                                      1 to 65536 (anything else exits 64 with no answer); the
//!                                      launcher answers one line `ok <nonce> <its mac>`, reads
//!                                      exactly `length` bytes, waits for no end of file and
//!                                      starts the runner (exit 0; fewer exit 4 and start nothing);
//!                                      a guest whose MAC is not the expected one answers
//!                                      `mismatch <nonce> <its mac>` and exits 5, one that already
//!                                      launched a runner `launched <nonce> <its mac>`, exit 3.
//!                                      In a guest that has files (`inside`) and no installed
//!                                      runner a launch exits 70, with no answer
//! exec -i <vm> <launcher> verify       stdin is the nonce (32 hex digits); stdout one JSON line
//!                                      {"v":1,"nonce":..,"os":"linux"|"macos","uptime_ms":..,"mac":..}
//! exec <vm> <launcher> status          stdout {"v":1,"state":"none"|"running"} or
//!                                      {"v":1,"state":"exited","code":N}: the launcher's status file
//! exec <vm> <launcher> diagnostics     stdout the runner's log (`$TART_HOME/guest-logs/<vm>.log`)
//! exec <vm> <launcher> setup <uid> <gid>, exec <vm> <launcher> version
//!                                      only where the launcher had to be put into the guest first
//!                                      (`inside`): stdout {"v":1,"launcher":..,"contract":1,
//!                                      "sha256":..}, the SHA-256 of its file. `setup` takes root,
//!                                      and until it ran a launch and an install exit 70; it exits 14
//!                                      in a guest whose runner was launched
//! exec <vm> <launcher> install-runner <version> <sha256>
//!                                      installs the runner `<version>` (`X.Y.Z`) whose package
//!                                      hashes to `<sha256>` (64 hex digits) into the image, once
//!                                      per boot of a base being materialised (ADR 0039, ADR 0087);
//!                                      stdout {"v":1,"runner_version":..}, the version the guest
//!                                      now reports; malformed arguments exit 64, a guest whose
//!                                      runner was launched exits 14
//! ```
//!
//! The answering guest is the VM's own, or the rule's `route_to` (a misrouted exec, F39): its
//! MAC, uptime, status and log are that VM's. A launch keeps only stdin's length and SHA-256
//! (the `stdin` log event and the VM's `guest_launches`), never the config. The runner's job
//! is the launch rule's `job_ms` and `job_exit_code`; with no rule it runs until the VM stops.
//! With `launch_exit_code` the launcher takes the config and exits with that code, no runner
//! started and none in its status: a broken launcher whose launch nobody can call failed.
//! With `launch_hangs` it starts the runner and never ends its own command: a launch that took effect
//! and is not answered; every other call of the launcher is as usual.
//! A rule's `echo_stdin` makes the launcher print the config it read on stderr (a failing
//! launcher that leaks what it was given, for the transport's redaction).
//! The status lives in the guest's record, so a restarted daemon reads it as it was. Pinned by
//! `tests/cli/guest.rs`. What the real launcher would refuse as malformed is refused here too, so a
//! test cannot pass on input that a guest would not take: pinned by
//! `tests/cli/guest.rs::should_refuse_a_malformed_first_line_when_verifying_or_launching`.

use std::fs;
use std::io::Read;
use std::path::Path;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::commands::{Ctx, Done, local_vm};
use crate::fail::Fail;
use crate::inside::Launcher;
use crate::log::{Event, Record};
use crate::timefmt::now_ms;
use crate::vm::{Launch, MAX_LAUNCHES, Runner, hex};

/// The launcher's fixed path in every mayfly image.
pub(crate) const LAUNCHER: &str = "/usr/local/libexec/mayfly/launcher";

/// The exit code of a launch that found a runner already launched.
pub(crate) const ALREADY_LAUNCHED: i32 = 3;

/// The most bytes of the first line on stdin.
const LINE_LIMIT: usize = 128;

/// The most characters of a launch's nonce.
const NONCE_LIMIT: usize = 64;

/// The exit code of a launch whose expected MAC is not this guest's.
pub(crate) const MISMATCH: i32 = 5;

/// The most bytes of a config.
const CONFIG_LIMIT: u64 = 64 * 1024;

/// The exit code of a launch whose stdin ended before the whole config.
pub(crate) const NO_CONFIG: i32 = 4;

/// The exit code of a launcher that failed; here, one that was not set up.
pub(crate) const NOT_SET_UP: i32 = 70;

/// The exit code of `setup` and `install-runner` in a guest whose runner was launched.
pub(crate) const USED: i32 = 14;

/// The launcher's state directory in a guest that has files.
const STATE: &str = "usr/local/var/mayfly/state";

#[derive(Serialize)]
struct Claims {
    v: u32,
    nonce: String,
    os: &'static str,
    uptime_ms: u64,
    mac: String,
}

#[derive(Serialize)]
struct Status {
    v: u32,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<i32>,
}

fn json<T: Serialize>(value: &T) -> Result<String, Fail> {
    serde_json::to_string(value)
        .map(|line| line + "\n")
        .map_err(|e| Fail::fake(&format!("cannot encode the launcher's answer: {e}")))
}

fn status(runner: Option<&Runner>, now: u64) -> Status {
    let (state, code) = match runner {
        None => ("none", None),
        Some(Runner {
            job: Some((ms, code)),
            started_at_ms,
        }) if now >= started_at_ms.saturating_add(*ms) => ("exited", Some(*code)),
        Some(_) => ("running", None),
    };
    Status { v: 1, state, code }
}

/// What a clone of a guest finds of the source's `runner`: that one was launched, and its exit if it
/// was recorded by now. A runner of the source's that still runs is no process of the clone's.
/// Pinned by `tests/cli/inside.rs::should_take_a_clone_for_used_when_its_source_ran_a_runner` and
/// `tests::should_never_see_the_end_of_a_runner_when_it_still_ran_at_the_clone`.
pub(crate) fn inherited(runner: Option<&Runner>) -> Option<Runner> {
    let ended = status(runner, now_ms()).code.is_some();
    runner.map(|runner| Runner {
        started_at_ms: runner.started_at_ms,
        job: runner.job.filter(|_| ended),
    })
}

/// Runs the launcher with `args` inside the guest of `guest`.
pub(crate) fn launcher(
    ctx: &mut Ctx<'_>,
    guest: &str,
    interactive: bool,
    args: &[String],
) -> Result<Done, Fail> {
    match args.first().map(String::as_str) {
        None if interactive => launch(ctx, guest),
        Some("verify") if interactive && args.len() == 1 => verify(ctx, guest),
        Some("status") if args.len() == 1 => {
            let vm = local_vm(ctx.home, guest)?;
            Ok(Done::out(json(&status(vm.runner.as_ref(), now_ms()))?))
        }
        Some("diagnostics") if args.len() == 1 => Ok(Done::out(ctx.home.guest_log(guest)?)),
        Some("install-runner") if args.len() == 3 && runner_args(&args[1], &args[2]) => {
            install(ctx, guest, &args[1])
        }
        _ => Ok(Done {
            code: 64,
            stdout: String::new(),
            stderr: "launcher: usage: launcher [verify|status|diagnostics|install-runner]\n"
                .to_owned(),
            wait: None,
        }),
    }
}

#[derive(Serialize)]
struct Version {
    v: u32,
    launcher: u32,
    contract: u32,
    sha256: String,
}

/// The launcher whose `file` was written into `guest`: [`launcher`], with what depends on that.
pub(crate) fn installed_launcher(
    ctx: &mut Ctx<'_>,
    guest: &str,
    interactive: bool,
    args: &[String],
    root: bool,
    file: &Path,
) -> Result<Done, Fail> {
    let state = crate::inside::unlinked(&ctx.home.guest_dir(guest), Path::new(STATE))?;
    let id = |text: &str| {
        let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        digits && text.parse::<u32>().is_ok_and(|id| id != u32::MAX)
    };
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["setup", uid, gid] if id(uid) && id(gid) => {
            if !root {
                return Ok(refused(NOT_SET_UP, "setup must run as root"));
            }
            if local_vm(ctx.home, guest)?.runner.is_some() {
                return Ok(refused(USED, "a runner was launched in this guest before"));
            }
            fs::create_dir_all(&state)
                .map_err(|e| Fail::fake(&format!("cannot create a guest's state: {e}")))?;
        }
        ["version"] => {}
        [] | ["install-runner", ..] if !state.is_dir() => {
            return Ok(refused(
                NOT_SET_UP,
                "no state directory; run `launcher setup`",
            ));
        }
        _ => return launcher(ctx, guest, interactive, args),
    }
    let bytes =
        fs::read(file).map_err(|e| Fail::fake(&format!("cannot read the launcher: {e}")))?;
    Ok(Done::out(json(&Version {
        v: 1,
        launcher: 1,
        contract: 1,
        sha256: hex(Sha256::digest(&bytes).as_ref()),
    })?))
}

/// Whether `version` is `X.Y.Z` and `sha256` 64 lowercase hex digits.
fn runner_args(version: &str, sha256: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| (1..=9).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
        && sha256.len() == 64
        && sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Serialize)]
struct Installed<'a> {
    v: u32,
    runner_version: &'a str,
}

/// Records `version` as the guest's runner and answers it.
fn install(ctx: &Ctx<'_>, guest: &str, version: &str) -> Result<Done, Fail> {
    let _lock = ctx.home.lock()?;
    let mut vm = local_vm(ctx.home, guest)?;
    if vm.runner.is_some() {
        return Ok(refused(USED, "a runner was launched in this guest"));
    }
    vm.installed_runner = Some(version.to_owned());
    ctx.home.write_vm(&vm)?;
    ctx.effect("runner_installed", guest)?;
    Ok(Done::out(json(&Installed {
        v: 1,
        runner_version: version,
    })?))
}

/// Reads one line of stdin, byte by byte so nothing after it is consumed; `None` for one that is too
/// long, no text or without its newline.
fn line(ctx: &mut Ctx<'_>) -> Result<Option<String>, Fail> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = ctx
            .stdin
            .read(&mut byte)
            .map_err(|e| Fail::fake(&format!("cannot read stdin: {e}")))?;
        if n == 1 && byte[0] == b'\n' {
            return Ok(String::from_utf8(bytes).ok());
        }
        if n == 0 || bytes.len() == LINE_LIMIT {
            return Ok(None);
        }
        bytes.push(byte[0]);
    }
}

/// The nonce, the expected MAC and the config's length of a launch's first line.
fn hello(line: &str) -> Option<(&str, &str, u64)> {
    let words: Vec<&str> = line.split(' ').collect();
    let [nonce, mac, length] = words.as_slice() else {
        return None;
    };
    let plain = length.bytes().all(|b| b.is_ascii_digit()) && !length.starts_with('0');
    let length = plain.then(|| length.parse().ok())??;
    let good = (1..=NONCE_LIMIT).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && !mac.is_empty()
        && mac.bytes().all(|b| b.is_ascii_graphic())
        && (1..=CONFIG_LIMIT).contains(&length);
    good.then_some((nonce, mac, length))
}

fn answer(ctx: &mut Ctx<'_>, text: &str) -> Result<(), Fail> {
    writeln!(ctx.stdout, "{text}")
        .and_then(|()| ctx.stdout.flush())
        .map_err(|e| Fail::fake(&format!("cannot write stdout: {e}")))
}

fn refused(code: i32, message: &str) -> Done {
    Done {
        code,
        stdout: String::new(),
        stderr: format!("launcher: {message}\n"),
        wait: None,
    }
}

fn launch(ctx: &mut Ctx<'_>, guest: &str) -> Result<Done, Fail> {
    let first = line(ctx)?;
    let Some((nonce, expected, length)) = first.as_deref().and_then(hello) else {
        return Ok(refused(
            64,
            "the first line must be `<nonce> <mac> <length>`",
        ));
    };
    let vm = local_vm(ctx.home, guest)?;
    if vm.runner.is_some() {
        answer(
            ctx,
            &format!("launched {nonce} {}", vm.mac.to_ascii_lowercase()),
        )?;
        return Ok(refused(ALREADY_LAUNCHED, "a runner was already launched"));
    }
    if !expected.eq_ignore_ascii_case(&vm.mac) {
        answer(
            ctx,
            &format!("mismatch {nonce} {}", vm.mac.to_ascii_lowercase()),
        )?;
        return Ok(refused(MISMATCH, "this guest is not the expected one"));
    }
    let has_files = ctx.home.read_inside()?.launcher != Launcher::Baked;
    if has_files && vm.installed_runner.is_none() {
        return Ok(refused(NOT_SET_UP, "no runner is installed here"));
    }
    answer(ctx, &format!("ok {nonce} {}", vm.mac.to_ascii_lowercase()))?;
    let mut config = Vec::new();
    (&mut ctx.stdin)
        .take(length)
        .read_to_end(&mut config)
        .map_err(|e| Fail::fake(&format!("cannot read stdin: {e}")))?;
    if ctx.rule.is_some_and(|r| r.echo_stdin) {
        drop(ctx.stderr.write_all(&config));
        drop(ctx.stderr.flush());
    }
    let (len, digest) = digest_bytes(ctx, &config)?;
    if len < length {
        return Ok(refused(NO_CONFIG, "stdin ended before the whole config"));
    }
    if config.contains(&0) {
        return Ok(refused(64, "the config holds a NUL byte"));
    }
    if let Some(code) = ctx.rule.and_then(|r| r.launch_exit_code) {
        return Ok(refused(code, "broken after the config"));
    }
    let _lock = ctx.home.lock()?;
    let mut vm = local_vm(ctx.home, guest)?;
    vm.guest_launches.push(Launch {
        at_ms: now_ms(),
        argv: vec![LAUNCHER.to_owned()],
        stdin_len: Some(len),
        stdin_sha256: Some(digest),
    });
    let excess = vm.guest_launches.len().saturating_sub(MAX_LAUNCHES);
    vm.guest_launches.drain(..excess);
    vm.runner = Some(Runner {
        started_at_ms: now_ms(),
        job: ctx.rule.map(|r| (r.job_ms, r.job_exit_code)),
    });
    ctx.home.write_vm(&vm)?;
    ctx.effect("runner_launched", guest)?;
    ctx.hangs = ctx.rule.is_some_and(|r| r.launch_hangs);
    Ok(Done::out(String::new()))
}

/// Logs `bytes`' length and digest, as `exec -i` of any other program does for a stream.
pub(crate) fn digest_bytes(ctx: &Ctx<'_>, bytes: &[u8]) -> Result<(u64, String), Fail> {
    let digest = hex(Sha256::digest(bytes).as_ref());
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let event = Event::Stdin {
        len,
        sha256: digest.clone(),
    };
    ctx.home
        .append_log(&Record::new(ctx.inv, now_ms(), event))?;
    Ok((len, digest))
}

fn verify(ctx: &mut Ctx<'_>, guest: &str) -> Result<Done, Fail> {
    let first = line(ctx)?;
    let hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    let Some(nonce) = first.filter(|nonce| nonce.len() == 32 && nonce.bytes().all(hex)) else {
        return Ok(refused(64, "the nonce must be 32 lowercase hex digits"));
    };
    let vm = local_vm(ctx.home, guest)?;
    let started = vm.run.as_ref().map_or(now_ms(), |run| run.started_at_ms);
    let claims = Claims {
        v: 1,
        nonce,
        os: if vm.os == "darwin" { "macos" } else { "linux" },
        uptime_ms: now_ms().saturating_sub(started),
        mac: vm.mac,
    };
    Ok(Done::out(json(&claims)?))
}

#[cfg(test)]
mod tests {
    use super::{inherited, now_ms};
    use crate::vm::Runner;

    #[test]
    fn should_never_see_the_end_of_a_runner_when_it_still_ran_at_the_clone() {
        // given: one that ended and one that has an hour to go
        let ran = |ms| Runner {
            started_at_ms: now_ms(),
            job: Some((ms, 5)),
        };

        // when
        let jobs = [0, 3_600_000].map(|ms| inherited(Some(&ran(ms))).map(|runner| runner.job));

        // then: the clone knows an exit code only from the first
        assert_eq!(jobs, [Some(Some((0, 5))), Some(None)]);
    }
}
