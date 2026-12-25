//! Running one child within bounds, for `hw01` (`tart`, `security`, `cargo` and the others) and
//! `release-check` (the `mayflyd` it packed): argv only (never a shell), an explicit environment
//! (the caller's is cleared), each child in its own process group so Ctrl-C reaches this program
//! and not the child, a deadline after which the whole group is killed, and output kept to a bound
//! while the rest is drained and dropped. The gate's stages, which print as they go and have no
//! deadline, run through `process`.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process, kill_process_group, test_kill_process_group};
use serde::{Deserialize, Serialize};

/// How long the output of a child that was killed is waited for: whoever holds its other end may
/// live on.
const PIPE: Duration = Duration::from_secs(5);

/// How long a process that outlived its suite has to end after each of its two signals.
pub const END: Duration = Duration::from_secs(5);

/// How often a running child is looked at.
const TICK: Duration = Duration::from_millis(20);

/// One child to run to completion.
#[derive(Debug, Clone)]
pub struct Call {
    /// The program.
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<OsString>,
    /// Its whole environment.
    pub env: Vec<(OsString, OsString)>,
    /// Bytes written to its stdin, then closed; `None` gives it no stdin.
    pub stdin: Option<Vec<u8>>,
    /// When it is killed.
    pub deadline: Duration,
    /// How long the group has to end by itself after a SIGTERM before it is killed; zero kills it at
    /// once. `cargo nextest` needs it: each of its tests leads a group of its own, which only
    /// nextest can end.
    pub grace: Duration,
    /// The `ps` that says what runs below it, once it has a [`Self::grace`].
    pub ps: PathBuf,
    /// How many bytes of stdout and of stderr are kept.
    pub limit: usize,
    /// Run in the terminal's process group with the terminal's stdin (`sudo -v` asks there).
    pub foreground: bool,
    /// Send stdout and stderr to these files instead of pipes (read back up to `limit`).
    pub to_files: Option<(PathBuf, PathBuf)>,
    /// The working directory (`cargo` runs in the checkout).
    pub cwd: Option<PathBuf>,
}

impl Call {
    /// `program args…` with `env`, no stdin, a 64 KiB bound.
    pub fn new(
        program: &Path,
        args: &[&str],
        env: &[(OsString, OsString)],
        deadline: Duration,
    ) -> Self {
        Self {
            program: program.to_path_buf(),
            args: args.iter().map(OsString::from).collect(),
            env: env.to_vec(),
            stdin: None,
            deadline,
            grace: Duration::ZERO,
            ps: PathBuf::from(PS),
            limit: 64 << 10,
            foreground: false,
            to_files: None,
            cwd: None,
        }
    }

    /// The same call with `stdin` written to the child.
    #[must_use]
    pub fn input(mut self, stdin: &[u8]) -> Self {
        self.stdin = Some(stdin.to_vec());
        self
    }
}

/// How a call ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Finished {
    /// The exit code; `None` when a signal ended it.
    pub code: Option<i32>,
    /// The first `limit` bytes of stdout.
    pub stdout: Vec<u8>,
    /// The first `limit` bytes of stderr.
    pub stderr: Vec<u8>,
    /// Killed at its deadline.
    pub timed_out: bool,
    /// Killed because the run was interrupted.
    pub interrupted: bool,
    /// The processes below it that still lived after it was killed and they were ended.
    pub survivors: Vec<Process>,
}

impl Finished {
    /// Exit 0, neither killed nor interrupted.
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// stdout as text, trimmed.
    pub fn out(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_owned()
    }

    /// stderr as text, trimmed.
    pub fn err(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_owned()
    }

    /// The exit code, or how it ended.
    pub fn how(&self) -> String {
        match (self.code, self.timed_out, self.interrupted) {
            (_, true, _) => "killed at its deadline".to_owned(),
            (_, _, true) => "killed: interrupted".to_owned(),
            (Some(code), _, _) => format!("exit {code}"),
            (None, _, _) => "ended by a signal".to_owned(),
        }
    }

    /// How it ended and all of its stderr. It is not shortened here: a name cut in two is not found
    /// by the redaction any more, so the report shortens what was redacted.
    pub fn summary(&self) -> String {
        let (how, err) = (self.how(), self.err());
        if err.is_empty() {
            how
        } else {
            format!("{how}: {err}")
        }
    }
}

/// The last `most` lines of `text` that say something.
pub fn last_lines(text: &str, most: usize) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(most)..].to_vec()
}

/// Where Linux and macOS have it.
pub const PS: &str = "/bin/ps";

/// A process, as `ps` shows it. Its number may be given to another once it has ended, so it is known
/// by its start and its command too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Process {
    /// Its number.
    pub pid: i32,
    #[serde(skip)]
    parent: i32,
    /// Its process group; an earlier record has none.
    #[serde(default)]
    pub group: Option<i32>,
    /// When it began, in UTC.
    pub started: String,
    /// Its command line.
    pub command: String,
}

/// How long `ps` may take to answer.
const PS_ANSWERS: Duration = Duration::from_secs(10);

/// How much `ps` may print: far more than a busy Mac's few hundred kilobytes.
const PS_PRINTS: usize = 16 << 20;

/// Every process that runs, as `ps` lists them, one that has only not been reaped left out; `None`
/// when it does not answer in [`PS_ANSWERS`], or prints [`PS_PRINTS`] and more: a process that was cut
/// off would count as ended. Pinned by
/// `tests::should_not_say_that_nothing_runs_when_ps_does_not_answer` and
/// `hw01::tests::should_keep_the_folder_when_ps_never_ends`.
fn processes(ps: &Path) -> Option<Vec<Process>> {
    let mut call = Call::new(
        ps,
        &["-A", "-ww", "-o", "pid=,ppid=,pgid=,stat=,lstart=,command="],
        &[("LC_ALL".into(), "C".into()), ("TZ".into(), "UTC0".into())],
        PS_ANSWERS,
    );
    call.limit = PS_PRINTS;
    // also while the run is interrupted: that is when it is asked
    let done = run(&call, &AtomicBool::new(false)).ok()?;
    if !done.ok() || done.stdout.is_empty() || done.stdout.len() >= PS_PRINTS {
        return None;
    }
    let listed = String::from_utf8_lossy(&done.stdout)
        .lines()
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let ended = words.get(3)?.starts_with('Z');
            // the start is five words, `Thu Dec 25 10:00:00 2026`
            (!ended).then_some(Process {
                pid: words.first()?.parse().ok()?,
                parent: words.get(1)?.parse().ok()?,
                group: Some(words.get(2)?.parse().ok()?),
                started: words.get(4..9)?.join(" "),
                command: words.get(9..)?.join(" "),
            })
        })
        .collect();
    Some(listed)
}

/// The process with the number `pid`, if it runs and `ps` answers.
pub fn seen(ps: &Path, pid: u32) -> Option<Process> {
    let pid = i32::try_from(pid).ok()?;
    processes(ps)?
        .into_iter()
        .find(|process| process.pid == pid)
}

/// Those that run in the process group that `pid` leads, itself included; `None` when `ps` does not
/// answer or show it, when it leads no group, when its command line is none of `commands`, or when the
/// group is this process's own: then nothing says that the group is what somebody took it for.
/// Pinned by `hw01::tests::service::should_not_know_a_jobs_processes_when_the_group_may_be_anothers`.
pub fn led_by(ps: &Path, pid: i32, commands: &[String]) -> Option<Vec<Process>> {
    let mut now = processes(ps)?;
    let leader = now.iter().find(|process| process.pid == pid)?;
    let proven = pid > 1
        && leader.group == Some(pid)
        && !with_this_run(leader)
        && commands.contains(&leader.command);
    now.retain(|process| process.group == Some(pid));
    proven.then_some(now)
}

/// Whether `process` is in the process group of this process, as cargo and the owner's `make` or
/// script may be. What a run starts to end it later has a group of its own.
fn with_this_run(process: &Process) -> bool {
    process.group == Some(rustix::process::getpgrp().as_raw_nonzero().get())
}

/// `pid`, what it started and what that started, of `all`.
fn below(all: &[Process], pid: u32) -> Vec<Process> {
    let itself = all.iter().find(|p| u32::try_from(p.pid) == Ok(pid));
    let mut found: Vec<Process> = itself.cloned().into_iter().collect();
    let mut looked = 0;
    while let Some(parent) = found.get(looked).map(|process| process.pid) {
        looked += 1;
        for child in all.iter().filter(|process| process.parent == parent) {
            if !found.contains(child) {
                found.push(child.clone());
            }
        }
    }
    found
}

/// The processes whose command line `ours` takes; `None` when `ps` does not answer.
pub fn that(ps: &Path, ours: impl Fn(&str) -> bool) -> Option<Vec<Process>> {
    let mut now = processes(ps)?;
    now.retain(|process| ours(&process.command));
    Some(now)
}

/// Those of `before` that still run, by number and start, as they are now: one with another command
/// than before may have become another program. `None` when `ps` does not answer.
pub fn alive(ps: &Path, before: &[Process]) -> Option<Vec<Process>> {
    if before.is_empty() {
        return Some(Vec::new());
    }
    let mut now = processes(ps)?;
    now.retain(|now| {
        let same = |then: &Process| (then.pid, &then.started) == (now.pid, &now.started);
        before.iter().any(same)
    });
    Some(now)
}

/// Whether both are one process: number, start and command are the same, and the group where both name
/// theirs.
pub fn same(a: &Process, b: &Process) -> bool {
    (a.pid, &a.started, &a.command) == (b.pid, &b.started, &b.command)
        && (a.group.is_none() || b.group.is_none() || a.group == b.group)
}

/// Whether `process` holds a VM: a `tart run`, or the shim above it. A signal would cut the VM's
/// power; `tart stop` ends all three.
pub fn holds_a_vm(process: &Process) -> bool {
    let words: Vec<&str> = process.command.split(' ').collect();
    let tart = |word: &str| {
        Path::new(word)
            .file_name()
            .is_some_and(|name| name == "tart")
    };
    words.contains(&"vm-shim") || words.windows(2).any(|two| tart(two[0]) && two[1] == "run")
}

/// Ends those of `ours` that still run and hold no VM: SIGTERM, and SIGKILL after `wait`. Each is
/// looked for again right before its signal, and gets none when its number, start or command is
/// another: only a process this run started is ever sent one. None goes to a process in this
/// process's own group either. A number that is no process of a run, as a damaged record may hold, is
/// left out first. Pinned by
/// `tests::should_send_no_signal_when_a_process_is_in_the_runs_own_group`,
/// `tests::should_send_no_signal_when_the_start_or_the_command_is_another`,
/// `tests::should_kill_a_process_when_it_ignores_the_first_signal` and
/// `hw01::tests::should_clean_up_to_the_end_when_the_record_holds_impossible_numbers`.
pub fn end(ps: &Path, ours: &[Process], wait: Duration) {
    let runs = |process: &Process| {
        alive(ps, std::slice::from_ref(process)).is_some_and(|now| {
            now.iter()
                .any(|now| same(now, process) && !with_this_run(now))
        })
    };
    let mut left: Vec<&Process> = ours
        .iter()
        // zero and below name groups to `kill`, and one is the system's first
        .filter(|process| process.pid > 1 && !holds_a_vm(process))
        .collect();
    for signal in [Signal::TERM, Signal::KILL] {
        left.retain(|process| {
            let pid = Pid::from_raw(process.pid).filter(|_| runs(process));
            pid.is_some_and(|pid| kill_process(pid, signal).is_ok())
        });
        let asked = Instant::now();
        while !left.is_empty() && asked.elapsed() < wait {
            thread::sleep(TICK);
            left.retain(|process| runs(process));
        }
    }
}

/// What one of a child's outputs said so far.
struct Drain {
    kept: Arc<Mutex<Vec<u8>>>,
    thread: thread::JoinHandle<()>,
}

impl Drain {
    fn start(mut from: impl Read + Send + 'static, limit: usize) -> Self {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&kept);
        let thread = thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                let mut kept = into.lock().unwrap_or_else(PoisonError::into_inner);
                let room = limit.saturating_sub(kept.len());
                kept.extend_from_slice(&buf[..n.min(room)]);
            }
        });
        Self { kept, thread }
    }

    /// What it said; the thread ends with whoever still holds the other end.
    fn take(self) -> Vec<u8> {
        std::mem::take(&mut *self.kept.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Asks `child`'s process group to end, and waits until it has, at most `grace`; whether it is gone,
/// and the child reaped. Its number may be another's from then on.
fn end_group(child: &mut Child, grace: Duration) -> bool {
    let group = Pid::from_child(child);
    let _gone = kill_process_group(group, Signal::TERM);
    let asked = Instant::now();
    while asked.elapsed() < grace {
        let reaped = child.try_wait().is_ok_and(|status| status.is_some());
        if reaped && test_kill_process_group(group).is_err() {
            return true;
        }
        thread::sleep(TICK);
    }
    false
}

/// Kills `child`'s whole process group (it leads one) and reaps it.
pub fn kill_group(child: &mut Child) {
    let _gone = kill_process_group(Pid::from_child(child), Signal::KILL);
    let _killed = child.kill();
    let _reaped = child.wait();
}

/// Runs `call` to its end, its deadline or the run's interruption, whichever comes first. It never
/// waits for longer than its grace and some seconds after that, whatever lives on below it. Pinned by
/// `tests::should_end_a_test_in_its_own_group_when_the_run_is_interrupted`.
///
/// # Errors
/// The program could not be started.
pub fn run(call: &Call, interrupt: &AtomicBool) -> std::io::Result<Finished> {
    run_noting(call, interrupt, &mut |_| {})
}

/// As [`run`]; a call with a [`Call::grace`] gives `note` itself and every process below it before
/// the first of them is asked to end, or `None` when `ps` does not list them. What outlives the grace
/// is then [ended](end), and what still runs after that is in [`Finished::survivors`]. Pinned by
/// `tests::should_end_what_outlives_the_grace_when_it_holds_no_vm`.
///
/// # Errors
/// The program could not be started.
pub fn run_noting(
    call: &Call,
    interrupt: &AtomicBool,
    note: &mut dyn FnMut(Option<&[Process]>),
) -> std::io::Result<Finished> {
    let mut command = Command::new(&call.program);
    command
        .args(&call.args)
        .env_clear()
        .envs(call.env.iter().map(|(k, v)| (k, v)));
    if let Some(cwd) = &call.cwd {
        command.current_dir(cwd);
    }
    if let Some((out, err)) = &call.to_files {
        command
            .stdout(std::fs::File::create(out)?)
            .stderr(std::fs::File::create(err)?);
    } else {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    if call.foreground {
        command.stdin(Stdio::inherit());
    } else {
        command
            .stdin(if call.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .process_group(0);
    }
    let mut child = command.spawn()?;
    let writer = match (child.stdin.take(), call.stdin.clone()) {
        (Some(mut pipe), Some(bytes)) => Some(thread::spawn(move || {
            let _written = pipe.write_all(&bytes);
        })),
        _ => None,
    };
    let stdout = child.stdout.take().map(|s| Drain::start(s, call.limit));
    let stderr = child.stderr.take().map(|s| Drain::start(s, call.limit));
    let started = Instant::now();
    let mut finished = Finished::default();
    let mut below_it = Vec::new();
    loop {
        if let Some(status) = child.try_wait()? {
            finished.code = status.code();
            break;
        }
        if interrupt.load(Ordering::SeqCst) && !call.foreground {
            finished.interrupted = true;
        } else if started.elapsed() >= call.deadline {
            finished.timed_out = true;
        }
        if finished.interrupted || finished.timed_out {
            let mut gone = false;
            if !call.grace.is_zero() {
                let listed = processes(&call.ps).map(|all| below(&all, child.id()));
                note(listed.as_deref());
                below_it = listed.unwrap_or_default();
                gone = end_group(&mut child, call.grace);
            }
            if !gone {
                kill_group(&mut child);
            }
            end(&call.ps, &below_it, END);
            break;
        }
        thread::sleep(TICK);
    }
    // somebody else may hold the pipes: they are waited for like the child itself, and after a kill
    // for a moment only
    let ended = Instant::now();
    let open = |drain: &Option<Drain>| drain.as_ref().is_some_and(|d| !d.thread.is_finished());
    while open(&stdout) || open(&stderr) {
        let killed = finished.interrupted || finished.timed_out;
        let stop = interrupt.load(Ordering::SeqCst) || started.elapsed() >= call.deadline;
        if (killed || stop) && ended.elapsed() >= PIPE {
            break;
        }
        thread::sleep(TICK);
    }
    // it ends once its pipe has no reader any more
    drop(writer);
    finished.stdout = stdout.map(Drain::take).unwrap_or_default();
    finished.stderr = stderr.map(Drain::take).unwrap_or_default();
    finished.survivors = alive(&call.ps, &below_it).unwrap_or_default();
    if let Some((out, err)) = &call.to_files {
        let read = |path: &Path| {
            let mut kept = std::fs::read(path).unwrap_or_default();
            kept.truncate(call.limit);
            kept
        };
        finished.stdout = read(out);
        finished.stderr = read(err);
    }
    Ok(finished)
}

/// Starts `program args…` in the background in its own process group, with no stdin and its
/// output appended to `log`.
///
/// # Errors
/// The log could not be opened or the program could not be started.
pub fn spawn(
    program: &Path,
    args: &[&str],
    env: &[(OsString, OsString)],
    log: &Path,
    cwd: &Path,
) -> std::io::Result<Child> {
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;
    let err = out.try_clone()?;
    Command::new(program)
        .args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .current_dir(cwd)
        .process_group(0)
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_kill_the_group_when_a_child_passes_its_deadline() {
        // given
        let call =
            Call::new(Path::new("/bin/cat"), &[], &[], Duration::from_millis(200)).input(b"");
        let mut hung = call.clone();
        hung.stdin = None;
        hung.program = PathBuf::from("/bin/sleep");
        hung.args = vec!["30".into()];
        let quiet = AtomicBool::new(false);

        // when
        let done = run(&hung, &quiet).expect("started");
        let echoed = run(&call.input(b"abc"), &quiet).expect("started");

        // then
        assert!(done.timed_out && !done.ok(), "{done:?}");
        assert_eq!(
            (echoed.code, echoed.stdout.as_slice()),
            (Some(0), &b"abc"[..])
        );
    }

    #[test]
    fn should_keep_only_the_bound_when_a_child_prints_more() {
        // given
        let mut call = Call::new(Path::new("/bin/cat"), &[], &[], Duration::from_secs(10))
            .input(&vec![b'x'; 100_000]);
        call.limit = 10;

        // when
        let done = run(&call, &AtomicBool::new(false)).expect("started");

        // then
        assert_eq!(done.stdout.len(), 10);
        assert!(done.ok());
    }

    #[test]
    fn should_keep_every_word_when_a_failure_is_summed_up() {
        // given: more than a report keeps, which shortens only what was redacted
        let said = "x".repeat(5000) + " the end";
        let failed = Finished {
            code: Some(1),
            stderr: format!("{said}\n").into_bytes(),
            ..Finished::default()
        };

        // when
        let summary = failed.summary();

        // then
        assert_eq!(summary, format!("exit 1: {said}"));
        assert_eq!(last_lines("a\n\nb\nc\n", 2), ["b", "c"]);
    }

    #[test]
    fn should_stop_a_child_when_the_run_is_interrupted() {
        // given
        let call = Call::new(
            Path::new("/bin/sleep"),
            &["30"],
            &[],
            Duration::from_secs(60),
        );
        let interrupted = AtomicBool::new(true);

        // when
        let done = run(&call, &interrupted).expect("started");

        // then
        assert!(done.interrupted && !done.ok(), "{done:?}");
    }

    /// `cargo`, as it runs `cargo nextest`: `body` with a test in a group of its own, which holds
    /// the output. It is interrupted once `body` wrote the test's number into `$READY`; how it ended
    /// and that number.
    fn interrupted(body: &str, grace: Duration) -> (Finished, i32) {
        let dir = tempfile::tempdir().expect("tempdir");
        let ready = dir.path().join("ready");
        let made = Command::new("mkfifo").arg(&ready).status().expect("mkfifo");
        assert!(made.success());
        let program = dir.path().join("cargo");
        let text = format!("export READY='{}'\necho begun\n{body}\n", ready.display());
        std::fs::write(&program, text).expect("a script");
        let mut call = Call::new(
            Path::new("/bin/sh"),
            &[&program.display().to_string()],
            &[],
            Duration::from_secs(60),
        );
        call.grace = grace;
        let interrupt = AtomicBool::new(false);
        thread::scope(|scope| {
            let ran = scope.spawn(|| run(&call, &interrupt).expect("started"));
            let test = std::fs::read_to_string(&ready).expect("the test's number");
            interrupt.store(true, Ordering::SeqCst);
            let done = ran.join().expect("it returns");
            (done, test.trim().parse().expect("a number"))
        })
    }

    fn lives(pid: i32) -> bool {
        let all = processes(Path::new(PS)).expect("ps");
        all.iter().any(|process| process.pid == pid)
    }

    #[test]
    fn should_end_a_test_in_its_own_group_when_the_run_is_interrupted() {
        // given: it passes a SIGTERM on, as nextest does
        let body = "setsid /bin/sleep 300 &\ntest=$!\n\
                    trap 'kill -TERM $test; wait $test; exit 1' TERM\necho $test > \"$READY\"\n\
                    wait $test";

        // when
        let (done, test) = interrupted(body, Duration::from_secs(30));

        // then
        assert!(done.interrupted, "{done:?}");
        assert_eq!(
            (done.out().as_str(), &done.survivors),
            ("begun", &Vec::new())
        );
        assert!(!lives(test));
    }

    /// A suite that does not end at a SIGTERM, with `call` in a group of its own.
    fn deaf(call: &str) -> String {
        format!("trap : TERM\nsetsid {call} &\nwhile :; do wait; done")
    }

    #[test]
    fn should_end_what_outlives_the_grace_when_it_holds_no_vm() {
        // given
        let body = "mkfifo \"$READY.never\"\n".to_owned()
            + &deaf("/bin/sh -c 'echo $$ > \"$READY\"; read x < \"$READY.never\"'");

        // when
        let (done, call) = interrupted(&body, Duration::from_millis(100));

        // then: it returned, with what was said
        assert_eq!(
            (done.out().as_str(), &done.survivors),
            ("begun", &Vec::new())
        );
        assert!(!lives(call));
    }

    #[test]
    fn should_leave_and_name_a_process_when_it_holds_a_vm() {
        // given
        let dir = tempfile::tempdir().expect("tempdir");
        let tart = dir.path().join("tart");
        let script = "mkfifo \"$0.never\"\necho $$ > \"$READY\"\nread x < \"$0.never\"\n";
        std::fs::write(&tart, script).expect("a script");
        let run = format!("/bin/sh {} run vm", tart.display());

        // when
        let (done, vm) = interrupted(&deaf(&run), Duration::from_millis(100));
        let lived = lives(vm);
        let pid = Pid::from_raw(vm).expect("a number");
        kill_process(pid, Signal::KILL).expect("it is ended");

        // then
        assert!(lived);
        let named = done.survivors.iter().map(|p| (p.pid, p.command.clone()));
        assert_eq!(named.collect::<Vec<_>>(), [(vm, run)]);
        let shim = Process {
            command: "/x/mayfly vm-shim --tart /x/tart --vm vm".to_owned(),
            ..done.survivors[0].clone()
        };
        assert!(holds_a_vm(&shim));
    }

    /// A child of this test in a group of its own, running `script`, and what `ps` shows of it once it
    /// has said a line.
    fn speaking(script: &str) -> (Child, Process) {
        speaking_in(0, script)
    }

    /// As [`speaking`], in the process group `group`.
    fn speaking_in(group: i32, script: &str) -> (Child, Process) {
        let mut child = Command::new("/bin/sh")
            .process_group(group)
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("it starts");
        let mut said = [0u8; 1];
        let out = child.stdout.as_mut().expect("its stdout");
        out.read_exact(&mut said).expect("it speaks");
        let shown = seen(Path::new(PS), child.id()).expect("it runs");
        (child, shown)
    }

    #[test]
    fn should_send_no_signal_when_the_start_or_the_command_is_another() {
        // given: a process, and records of the same number from another one
        let (mut child, shown) = speaking("echo; read x");
        let earlier = Process {
            started: "Thu Dec 25 10:00:00 2025".to_owned(),
            ..shown.clone()
        };
        let other = Process {
            command: "/bin/sleep 300".to_owned(),
            ..shown.clone()
        };
        let ps = Path::new(PS);

        // when
        end(
            ps,
            &[earlier.clone(), other.clone()],
            Duration::from_millis(100),
        );
        let spared = child.try_wait().expect("asked").is_none();
        let found = [&earlier, &other].map(|p| alive(ps, std::slice::from_ref(p)));
        end(ps, std::slice::from_ref(&shown), Duration::from_secs(30));
        let ended = child.wait().expect("it ended");

        // then: the one of the same start is still named, as what it is now
        assert!(spared);
        assert_eq!(found, [Some(Vec::new()), Some(vec![shown])]);
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&ended),
            Some(15)
        );
    }

    #[test]
    fn should_send_no_signal_when_a_process_is_in_the_runs_own_group() {
        // given
        let own = rustix::process::getpgrp().as_raw_nonzero().get();
        let (mut child, shown) = speaking_in(own, "echo; read x");

        // when
        end(
            Path::new(PS),
            std::slice::from_ref(&shown),
            Duration::from_millis(100),
        );
        let spared = child.try_wait().expect("asked").is_none();

        // then
        child.kill().expect("it is ended");
        child.wait().expect("it ended");
        assert!(spared);
        assert_eq!(shown.group, Some(own));
    }

    #[test]
    fn should_kill_a_process_when_it_ignores_the_first_signal() {
        // given
        let (mut child, shown) = speaking("trap '' TERM; echo; read x");

        // when
        end(Path::new(PS), &[shown], Duration::from_millis(100));

        // then
        let ended = child.wait().expect("it ended");
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&ended),
            Some(9)
        );
    }

    #[test]
    fn should_not_say_that_nothing_runs_when_ps_does_not_answer() {
        // given
        let (mut child, shown) = speaking("echo; read x");

        // when
        let dir = tempfile::tempdir().expect("tempdir");
        let much = dir.path().join("ps");
        let line = "7 1 7 S Thu Dec 25 10:00:00 2025 x";
        let script = format!("#!/bin/sh\nyes '{line}' | head -c {}\n", PS_PRINTS + 1);
        let made = Command::new("/bin/sh")
            .args(["-c", "printf %s \"$1\" > \"$0\" && chmod 755 \"$0\""])
            .args([much.as_os_str(), script.as_ref()])
            .status();
        assert!(made.expect("sh").success());
        let answers = [
            "/bin/false",
            "/bin/true",
            "/nowhere/ps",
            &much.display().to_string(),
        ]
        .map(|ps| alive(Path::new(ps), std::slice::from_ref(&shown)));
        child.kill().expect("it is ended");
        let _reaped = child.wait();

        // then
        assert_eq!(answers, [None, None, None, None]);
    }
}
