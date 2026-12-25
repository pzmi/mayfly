//! What a contract on real Tart keeps to say why a case failed: the owner runs it once, by hand,
//! and sends one report, so a case names its cause at the first try.
//!
//! [`tart`] is a wrapper around Tart that logs each call; [`case`] runs one case, collects what the
//! adapter warned of, and turns a failure, a panic of the world included, into lines that hold the
//! check that failed, those warnings and the last calls with Tart's own words; [`verdict`] prints
//! them for `cargo xtask hw01`; [`output`] asks Tart something with a deadline.
//!
//! The real-Tart suites take this file by `#[path]`, since they run on a Mac only; it is tested here
//! over the fake.

use std::fmt::Write as _;
use std::io::{Read as _, Seek as _};
use std::os::unix::fs::PermissionsExt as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mayfly_testkit_shared::poll::try_wait_until;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

/// How many of the last calls a failed case shows.
const CALLS: usize = 8;

/// How many bytes of a call's words are too many for a report's line.
const MUCH: usize = 32 << 10;

/// Where [`tart`] logs how the calls in `log` ended.
fn answers(log: &Path) -> PathBuf {
    log.with_extension("answers")
}

/// Writes a `tart` to `at` that runs `real` and logs each call's arguments to `log`, one line each,
/// before it runs; beside it, the exit code of each call but a `run`, and all of its stderr, never
/// its stdin. A `run` becomes Tart itself, as its shim expects. A `pull` gets
/// `--insecure`, since the run's own registry speaks plain HTTP.
pub fn tart(at: &Path, real: &Path, log: &Path) {
    let (real, log, answers) = (real.display(), log.display(), answers(log));
    let answers = answers.display();
    let script = format!(
        "#!/bin/sh\n\
         printf '%s\\n' \"$*\" >> '{log}'\n\
         if [ \"$1\" = run ]; then exec '{real}' \"$@\"; fi\n\
         printf '%s ? %s\\n' $$ \"$*\" >> '{answers}'\n\
         if [ \"$1\" = pull ]; then set -- \"$@\" --insecure; fi\n\
         '{real}' \"$@\" 2> '{log}'.$$\n\
         code=$?\n\
         /bin/cat '{log}'.$$ >&2\n\
         printf '%s %s\\n' $$ $code >> '{answers}'\n\
         exit $code\n"
    );
    std::fs::write(at, script).expect("write the tart wrapper");
    std::fs::set_permissions(at, std::fs::Permissions::from_mode(0o700)).expect("chmod");
}

/// All that a call said, unless it is very much: then its first lines, each whole. Nothing is cut
/// within a line, since the report finds a name it has to hide only when it is whole; it shortens
/// the text itself, afterwards. Pinned by
/// `images::witness::should_keep_a_name_whole_when_tart_says_much`.
fn words(said: &[u8]) -> String {
    let mut words = String::new();
    for line in String::from_utf8_lossy(said).lines() {
        if words.len() + line.len() > MUCH {
            words.push_str(" (and more)");
            break;
        }
        words.push_str(line.trim());
        words.push('\n');
    }
    words.trim().to_owned()
}

/// How `done` ended and what it said, as text: a name begins where it does in what was printed.
pub fn told(done: &Output) -> String {
    let (out, err) = (words(&done.stdout), words(&done.stderr));
    format!("{}: {out}\n{err}", done.status)
}

/// The last calls logged beside `log`, each with how it ended.
fn last_calls(log: &Path) -> Vec<String> {
    let text = std::fs::read(answers(log)).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let mut calls: Vec<(&str, &str, String)> = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(3, ' ');
        let (Some(pid), Some(code), said) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let said = said.unwrap_or_default();
        if code == "?" {
            calls.push((pid, said, "no answer, it was ended while it ran".to_owned()));
        } else if let Some(call) = calls.iter_mut().rfind(|(of, ..)| *of == pid) {
            call.2 = format!("exit {code}");
        }
    }
    calls
        .iter()
        .skip(calls.len().saturating_sub(CALLS))
        .map(|(pid, args, ended)| {
            let mut said = log.as_os_str().to_owned();
            said.push(format!(".{pid}"));
            let said = std::fs::read(said).unwrap_or_default();
            format!("tart {args}: {ended}: {}", words(&said))
        })
        .collect()
}

/// Collects warnings and errors as text, `<event> <field>=<value> …`.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

/// One event as text.
#[derive(Default)]
struct Line {
    event: String,
    fields: String,
}

impl Visit for Line {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_debug(field, &format_args!("{value}"));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let _infallible = if field.name() == "message" {
            write!(self.event, "{value:?}")
        } else {
            write!(self.fields, " {}={value:?}", field.name())
        };
    }
}

impl Subscriber for Warnings {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= Level::WARN
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut line = Line::default();
        event.record(&mut line);
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines.push(line.event + &line.fields);
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

/// Runs one case, whose world runs the wrapper that logs to `log`. Pinned by
/// `images::witness::should_name_the_cause_when_a_case_fails`,
/// `images::witness::should_say_what_a_call_had_said_when_it_was_ended` and
/// `images::witness::should_go_on_when_a_world_panics`.
///
/// # Errors
/// Why it failed: the check, what the adapter warned of, and the last calls with Tart's words.
pub fn case(log: &Path, run: impl FnOnce() -> Result<(), String>) -> Result<(), Vec<String>> {
    let warnings = Warnings::default();
    let ran =
        tracing::subscriber::with_default(warnings.clone(), || catch_unwind(AssertUnwindSafe(run)));
    let why = match ran {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(why)) => why,
        Err(panic) => panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|&s| s.to_owned()))
            .unwrap_or_else(|| "it panicked".to_owned()),
    };
    let mut said = vec![why];
    said.append(&mut warnings.0.lock().unwrap_or_else(PoisonError::into_inner));
    said.extend(last_calls(log));
    Err(said)
}

/// Prints the line `hw01-case <id> <status> <JSON array>` that `cargo xtask hw01` reads.
pub fn verdict(id: &str, status: &str, said: &[String]) {
    let said = serde_json::to_string(said).expect("strings are JSON");
    println!("hw01-case {id} {status} {said}");
}

/// Runs `command` without input and kills it when it has not ended `within` that time: a call of
/// Tart can hang while its guest boots, and nothing else would end it. Pinned by
/// `images::witness::should_give_up_a_call_when_it_does_not_end`.
///
/// # Errors
/// It did not start, or it was killed.
pub fn output(command: &mut Command, within: Duration) -> Result<Output, String> {
    let failed = |e: std::io::Error| format!("a call of tart: {e}");
    // files, not pipes: nobody has to read them while it runs
    let (mut out, mut err) = (
        tempfile::tempfile().map_err(failed)?,
        tempfile::tempfile().map_err(failed)?,
    );
    let mut child = command
        .stdin(Stdio::null())
        .stdout(out.try_clone().map_err(failed)?)
        .stderr(err.try_clone().map_err(failed)?)
        .spawn()
        .map_err(failed)?;
    let mut ended = None;
    let waited = try_wait_until(within, "a call of tart ends", || {
        ended = child.try_wait().ok().flatten();
        ended.is_some()
    });
    if ended.is_none() {
        let _ended = child.kill();
        let _reaped = child.wait();
    }
    let read = |file: &mut std::fs::File| {
        let mut bytes = Vec::new();
        file.rewind()?;
        file.read_to_end(&mut bytes).map(|_| bytes)
    };
    let (stdout, stderr) = (
        read(&mut out).map_err(failed)?,
        read(&mut err).map_err(failed)?,
    );
    match ended {
        Some(status) => Ok(Output {
            status,
            stdout,
            stderr,
        }),
        None => Err(format!(
            "{}; it had said: {}",
            waited.map_or_else(|e| e.to_string(), |()| "it did not end".to_owned()),
            words(&stderr)
        )),
    }
}
