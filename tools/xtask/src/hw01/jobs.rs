//! What a job's VM does on real Tart (IMG-01, E2E-02): a guest whose agent is not up yet, a program
//! it does not have, a launch of mayfly's launcher with a script as the runner, the end of that
//! runner, and what asking about it costs. GitHub is not asked for anything.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::child::{Call, Finished, last_lines};

use super::checks::{after, asked, check, nonce, text, unexpected};
use super::launcher::{self, LAUNCHER};
use super::registry::{self, Asked};
use super::report::CheckResult;
use super::session::{LOOPBACK, SHORT, Session};

/// Where the launcher starts the runner from (ADR 0097).
const RUNNER: &str = "/usr/local/var/mayfly/runner/run.sh";

/// The file that ends the script's job.
const GO: &str = "/usr/local/var/mayfly/runner/go";

/// The code the script ends with.
const CODE: i32 = 7;

/// The bytes of the config a launch hands over: as many as the launcher takes.
const CONFIG: usize = 64 * 1024;

/// How often two running jobs are asked about, and `None` for what the Mac does without that.
const PERIODS: [Option<u64>; 4] = [None, Some(5), Some(2), Some(1)];

/// The runner of these jobs: says what it was given, as a digest, and which descriptors it has open,
/// beside those of a program that has no more than the usual three; and waits for the file `go`.
/// Pinned by `tests::should_name_a_descriptor_when_the_script_was_given_one_more`.
fn script(go: &str) -> String {
    let usual: String = (3..10).map(|fd| format!(" {fd}>&-")).collect();
    format!(
        "#!/bin/sh\n\
         sum() {{ sha256sum 2>/dev/null || shasum -a 256; }}\n\
         set -- $(printf %s \"$ACTIONS_RUNNER_INPUT_JITCONFIG\" | sum)\n\
         echo \"hw01 config $1\"\n\
         echo {DESCRIPTORS} $(ls /dev/fd) / $(ls /dev/fd{usual})\n\
         n=0\n\
         while [ ! -e {go} ] && [ $n -lt 1800 ]; do n=$((n + 1)); sleep 1; done\n\
         exit {CODE}\n"
    )
}

/// What the script's line about its descriptors begins with.
const DESCRIPTORS: &str = "hw01 descriptors";

/// Whether the script had no descriptor but the usual three, from its line in `log`, and that line;
/// `None` without one. The shell cannot close one from 10 on, so such a one is in both lists.
fn descriptors(log: &str) -> Option<(bool, &str)> {
    let line = log
        .lines()
        .find_map(|line| line.strip_prefix(DESCRIPTORS))?;
    let read = |list: &str| -> Option<Vec<u32>> {
        list.split_whitespace().map(|fd| fd.parse().ok()).collect()
    };
    let lists = line
        .split_once('/')
        .map(|(one, two)| (read(one), read(two)));
    let clean = match lists {
        Some((Some(has), Some(usual))) => {
            has == usual && has.starts_with(&[0, 1, 2]) && has.iter().all(|fd| *fd < 10)
        }
        _ => false,
    };
    Some((clean, line.trim()))
}

/// The first two questions to a guest, in a VM booted for them: what `tart exec` answers while the
/// guest starts, and for a program it does not have, which mayfly must not take for each other.
/// The VM runs afterwards. With a `source` it is cloned first. A guest that answers at once shows
/// nothing of the first. Pinned by
/// `hw01::tests::should_report_tarts_own_words_when_the_guests_agent_is_not_up_yet`,
/// `hw01::tests::should_not_pass_when_the_guest_answered_at_the_first_try` and
/// `hw01::tests::should_fail_when_the_guest_is_gone_after_a_missing_program`.
pub fn first_answers(
    s: &mut Session<'_>,
    source: &Result<Option<String>, String>,
    vm: &str,
    [starting, missing]: [&str; 2],
) -> Result<(), String> {
    const TASK: &str = "IMG-01";
    let mut up = Err(format!("no guest answered: see `{starting}`"));
    after(s, source, starting, TASK, |s, source| {
        if let Some(source) = source
            && let Err(e) = s.clone_vm(source, vm, &[])
        {
            return CheckResult::fail(starting, TASK, vec![text(e)]);
        }
        let from = Instant::now();
        if let Err(e) = s.boot(vm) {
            return CheckResult::fail(starting, TASK, vec![text(e)]);
        }
        let booted = from.elapsed();
        let mut refusals = Vec::new();
        let answered = s.wait_guest_noting(vm, Duration::from_millis(200), &mut refusals);
        // as mayfly's adapter knows it: `mayfly-adapter-tart`'s `no_agent`
        let known = |done: &Finished| done.code == Some(1) && done.err().contains("Guest Agent");
        let held = answered.is_ok() && refusals.iter().all(known);
        let evidence = json!({
            "listed_running_after_ms": millis(booted),
            "answered_after_ms": millis(from.elapsed()),
            "refusals": refusals.iter().map(unexpected).collect::<Vec<_>>(),
            "never_answered": answered.as_ref().err(),
        });
        if answered.is_ok() {
            up = Ok(());
            if refusals.is_empty() {
                let why = "the guest answered at the first try";
                return CheckResult::not_run(starting, TASK, why).with(vec![evidence]);
            }
        }
        CheckResult::verdict(starting, TASK, held, vec![evidence])
    });
    after(s, &up, missing, TASK, |s, ()| {
        let done = s.tart(&["exec", vm, LAUNCHER, "version"], SHORT);
        // a guest that is gone refuses everything
        let there = s.tart(&["exec", vm, "true"], SHORT);
        match (done, there) {
            (Ok(done), Ok(there)) => {
                let refused =
                    !done.ok() && done.code.is_some() && !done.err().contains("Guest Agent");
                let mut evidence = vec![unexpected(&done)];
                if !there.ok() {
                    evidence.push(json!({"then_the_guest_said": unexpected(&there)}));
                }
                CheckResult::verdict(missing, TASK, refused && there.ok(), evidence)
            }
            (Err(e), _) | (_, Err(e)) => CheckResult::fail(missing, TASK, vec![text(e)]),
        }
    });
    up
}

fn millis(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

/// A guest whose runner was launched.
#[derive(Debug, Clone)]
pub struct Job {
    vm: String,
    nonce: String,
    mac: String,
    config: String,
}

impl Job {
    /// The launch's stdin.
    fn frame(&self) -> Vec<u8> {
        let (nonce, mac, config) = (&self.nonce, &self.mac, &self.config);
        format!("{nonce} {mac} {}\n{config}", config.len()).into_bytes()
    }
}

/// Runs the launcher with `verb`, or a launch of `job`.
fn ask(s: &Session<'_>, job: &Job, verb: Option<&str>) -> Result<Finished, String> {
    let mut args = vec!["exec"];
    args.extend(verb.is_none().then_some("-i"));
    args.extend([job.vm.as_str(), LAUNCHER]);
    args.extend(verb);
    let mut call = Call::new(&s.env.tart, &args, &s.tart_env(), SHORT);
    if verb.is_none() {
        call = call.input(&job.frame());
    }
    s.tart_call(call)
}

fn state(s: &Session<'_>, job: &Job) -> Result<Value, Value> {
    let done = ask(s, job, Some("status"))?;
    serde_json::from_str(&done.out())
        .ok()
        .filter(|_| done.ok())
        .ok_or_else(|| unexpected(&done))
}

/// Asks until `wanted` is the answer; the last one otherwise.
fn until<T>(
    s: &Session<'_>,
    mut asked: impl FnMut() -> Result<T, Value>,
    wanted: impl Fn(&T) -> bool,
) -> Result<T, Value> {
    let started = Instant::now();
    loop {
        let answer = asked()?;
        if wanted(&answer) || started.elapsed() > Duration::from_secs(60) || s.interrupted() {
            return Ok(answer);
        }
        s.wait(Duration::from_millis(500));
    }
}

/// A clone of `source`, which has the launcher, started, with the script for its runner.
fn prepared(s: &mut Session<'_>, source: &str, role: &str) -> Result<Job, Value> {
    let vm = s.vm(role);
    s.clone_vm(source, &vm, &[])?;
    let mac = s.random_mac(&vm)?;
    s.boot(&vm)?;
    s.wait_guest(&vm)?;
    let uid = launcher::exec(s, &vm, &["/usr/bin/id", "-u"], None)?;
    let to = format!("of={RUNNER}");
    let folder = RUNNER.trim_end_matches("/run.sh");
    launcher::as_root(s, &vm, &uid, &["/bin/mkdir", "-p", folder], None)?;
    launcher::as_root(s, &vm, &uid, &["/bin/dd", &to], Some(script(GO).as_bytes()))?;
    launcher::as_root(s, &vm, &uid, &["/bin/chmod", "0755", RUNNER], None)?;
    let nonce = nonce();
    let digests = (0..CONFIG / 64).map(|n| registry::digest(format!("{nonce}{n}").as_bytes()));
    let config = digests
        .map(|digest| digest.trim_start_matches("sha256:").to_owned())
        .collect();
    Ok(Job {
        vm,
        nonce,
        mac,
        config,
    })
}

/// Launches `job`: the `tart exec` has to end while the runner runs, which has to have been given
/// the config's bytes and no descriptor of the exec's.
fn launch(s: &Session<'_>, job: &Job) -> Result<(bool, Value), Value> {
    let from = Instant::now();
    let done = ask(s, job, None)?;
    let took = millis(from.elapsed());
    let answered = done.ok() && done.out() == format!("ok {} {}", job.nonce, job.mac);
    let running = state(s, job)?;
    let digest = registry::digest(job.config.as_bytes()).replacen("sha256:", "hw01 config ", 1);
    let log = until(
        s,
        || Ok(ask(s, job, Some("diagnostics"))?.out()),
        |log| log.contains(DESCRIPTORS),
    )?;
    let unchanged = log.lines().any(|line| line == digest);
    let leaked = log
        .lines()
        .find(|line| line.contains("inherited descriptors"));
    let own = descriptors(&log);
    let clean = leaked.is_none() && own.is_some_and(|(clean, _)| clean);
    let evidence = json!({
        "launch_took_ms": took,
        "launch_said": if answered { Value::Null } else { unexpected(&done) },
        "status_after_the_exec_ended": running,
        "config_bytes": job.config.len(),
        "config_unchanged": unchanged,
        "inherited_descriptors": leaked,
        "descriptors_of_the_script_and_of_a_clean_program": own.map(|(_, line)| line),
        "log": if unchanged && own.is_some() { Value::Null } else { json!(last_lines(&log, 5)) },
    });
    let held = answered && running["state"] == json!("running") && unchanged && clean;
    Ok((held, evidence))
}

/// Launches a job in a clone of `source`, under the check `id`; it runs afterwards. Pinned by
/// `hw01::tests::should_follow_a_job_to_its_exit_code_when_a_script_is_its_runner`.
pub fn launched(
    s: &mut Session<'_>,
    source: &Result<String, String>,
    role: &str,
    id: &str,
) -> Result<Job, String> {
    let mut runs = Err(format!("no job runs: see `{id}`"));
    after(s, source, id, "IMG-01", |s, source| {
        let result = prepared(s, source, role).and_then(|job| {
            let (held, evidence) = launch(s, &job)?;
            Ok((job, held, evidence))
        });
        match result {
            Ok((job, held, evidence)) => {
                if evidence["status_after_the_exec_ended"]["state"] == json!("running") {
                    runs = Ok(job);
                }
                CheckResult::verdict(id, "IMG-01", held, vec![evidence])
            }
            Err(e) => CheckResult::fail(id, "IMG-01", vec![e]),
        }
    });
    if runs.is_err() {
        stop(s, &s.vm(role));
    }
    runs
}

/// Stops `vm` if this run started it; interrupted, the cleanup does it with the rest.
fn stop(s: &mut Session<'_>, vm: &str) {
    if !s.interrupted() && s.run_pid(vm).is_some() {
        let _stopped = s.halt(vm);
    }
}

/// A second launch in the job's guest, refused; then the job's end, read from the launcher.
pub fn ended(s: &mut Session<'_>, job: &Result<Job, String>, id: &str) {
    after(s, job, id, "IMG-01", |s, job| {
        let result = (|| -> Result<(bool, Value), Value> {
            let again = ask(s, job, None)?;
            let refused = again.code == Some(3)
                && again.out() == format!("launched {} {}", job.nonce, job.mac);
            let uid = launcher::exec(s, &job.vm, &["/usr/bin/id", "-u"], None)?;
            launcher::as_root(s, &job.vm, &uid, &["/usr/bin/touch", GO], None)?;
            let last = until(
                s,
                || state(s, job),
                |state| state["state"] == json!("exited"),
            )?;
            let evidence = json!({
                "second_launch_refused": refused,
                "second_launch_said": if refused { Value::Null } else { unexpected(&again) },
                "status_at_the_end": last,
            });
            let held = refused && last["state"] == json!("exited") && last["code"] == json!(CODE);
            Ok((held, evidence))
        })();
        match result {
            Ok((held, evidence)) => CheckResult::verdict(id, "IMG-01", held, vec![evidence]),
            Err(e) => CheckResult::fail(id, "IMG-01", vec![e]),
        }
    });
    if let Ok(job) = job {
        stop(s, &job.vm);
    }
}

/// The guest's busy and whole time since its start, in ticks, from Linux's `/proc/stat`.
fn ticks(stat: &str) -> Option<(u64, u64)> {
    let mut words = stat.lines().next()?.split_whitespace();
    words.next().filter(|word| *word == "cpu")?;
    // guest time, the ninth and tenth, is in the first two already
    let all: Vec<u64> = words.take(8).map_while(|word| word.parse().ok()).collect();
    let idle = all.get(3)? + all.get(4)?;
    let whole: u64 = all.iter().sum();
    Some((whole - idle, whole))
}

/// What the line of `top` with the Mac's load begins with.
const CPU: &str = "CPU usage";

/// How busy the guest was between the two looks, in thousandths.
fn busy(before: Option<(u64, u64)>, after: Option<(u64, u64)>) -> Option<u64> {
    let ((busy0, all0), (busy1, all1)) = (before?, after?);
    (busy1.checked_sub(busy0)? * 1000).checked_div(all1.checked_sub(all0)?)
}

/// Asks both `jobs` for their state every `period` seconds for [`Env::window`](super::Env), beside
/// what `top` says of the Mac in that time. It holds with every number there. Pinned by
/// `hw01::tests::should_fail_the_measurement_when_a_number_is_missing`.
fn measured(s: &Session<'_>, jobs: [&Job; 2], period: Option<u64>) -> (bool, Value) {
    let look = |job: &Job| {
        let stat = s.tart(&["exec", &job.vm, "/bin/cat", "/proc/stat"], SHORT);
        stat.ok().and_then(|done| ticks(&done.out()))
    };
    let before = jobs.map(look);
    let asked = || {
        let (started, mut took, mut odd) = (Instant::now(), Vec::new(), Value::Null);
        loop {
            let round = Instant::now();
            if period.is_some() {
                for job in jobs {
                    let from = Instant::now();
                    match state(s, job) {
                        Ok(state) if state["state"] == json!("running") => {}
                        Ok(other) | Err(other) => odd = other,
                    }
                    took.push(millis(from.elapsed()));
                }
            }
            let next = Duration::from_secs(period.unwrap_or(1)).saturating_sub(round.elapsed());
            if s.interrupted() || started.elapsed() + next >= s.env.window {
                break;
            }
            s.wait(next);
        }
        (took, odd)
    };
    let (mac, (mut took, odd)) = match &s.env.top {
        Some(top) => {
            // the first sample is no measure: the second covers the seconds between them
            let seconds = s.env.window.as_secs().max(1).to_string();
            let args = ["-l", "2", "-n", "0", "-s", &seconds];
            let call = Call::new(top, &args, &[], s.env.window + SHORT);
            let ((top, _), asked) = s.beside(&call, asked);
            let line = |done: Finished| {
                let out = done.out();
                let last = out.lines().rfind(|line| line.starts_with(CPU));
                last.map_or_else(|| unexpected(&done), text)
            };
            (top.map_or_else(text, line), asked)
        }
        None => (Value::Null, asked()),
    };
    let after = jobs.map(look);
    let guests: Vec<Option<u64>> = before
        .into_iter()
        .zip(after)
        .map(|(before, after)| busy(before, after))
        .collect();
    took.sort_unstable();
    let whole = !s.interrupted()
        && period.is_some() != took.is_empty()
        && mac.as_str().is_some_and(|mac| mac.starts_with(CPU))
        && guests.iter().all(Option::is_some);
    let evidence = json!({
        "every_s": period,
        "asked": took.len(),
        "median_ms": took.get(took.len() / 2),
        "longest_ms": took.last(),
        "mac": mac,
        "guests_busy_per_mille": guests,
        "answered_otherwise": odd,
    });
    (whole && odd.is_null(), evidence)
}

/// What one `status` costs at several periods with two VMs that run a job each (E2E-02).
pub fn status_cost(s: &mut Session<'_>, first: &Result<Job, String>, source: &str) {
    const ID: &str = "status-cost";
    after(s, first, ID, "E2E-02", |s, first| {
        let second = match prepared(s, source, "job-2") {
            Ok(job) => job,
            Err(e) => return CheckResult::fail(ID, "E2E-02", vec![e]),
        };
        match ask(s, &second, None) {
            Ok(done) if done.ok() => {}
            Ok(done) => return CheckResult::fail(ID, "E2E-02", vec![unexpected(&done)]),
            Err(e) => return CheckResult::fail(ID, "E2E-02", vec![text(e)]),
        }
        let rows = PERIODS.map(|period| measured(s, [first, &second], period));
        let held = rows.iter().all(|(held, _)| *held);
        let evidence = rows.into_iter().map(|(_, row)| row).collect();
        CheckResult::verdict(ID, "E2E-02", held, evidence)
    });
    stop(s, &s.vm("job-2"));
}

/// Every check of a Linux job, in clones of the stopped VM `source`.
pub fn linux(s: &mut Session<'_>, source: &Result<String, String>) {
    let job = launched(s, source, "job-1", "launch-script-runner");
    status_cost(s, &job, source.as_deref().unwrap_or_default());
    ended(s, &job, "runner-end");
}

/// What the registry sent during two pulls of the image whose manifest is `manifest`, and whether it
/// sent anything: without that, both pulls ended well and nothing was downloaded. Pinned by
/// `tests::should_say_what_was_sent_twice_when_two_pulls_downloaded_an_image`.
fn sent(asked: Option<&Asked>, manifest: &[u8]) -> (bool, Value) {
    let Some(asked) = asked else {
        return (false, json!("the registry's log could not be read"));
    };
    let mut times: BTreeMap<&str, usize> = BTreeMap::new();
    for (digest, _) in &asked.blobs {
        *times.entry(digest.as_str()).or_default() += 1;
    }
    let manifest: Value = serde_json::from_slice(manifest).unwrap_or_default();
    let layers = manifest["layers"].as_array();
    let evidence = json!({
        "manifest_requests": asked.manifests.len(),
        "blob_requests": asked.blobs.len(),
        "different_blobs": times.len(),
        "blobs_asked_for_more_than_once": times.values().filter(|times| **times > 1).count(),
        "bytes_sent": asked.blobs.iter().map(|(_, bytes)| bytes).sum::<u64>(),
        // a pull leaves out the manifest's `config` blob
        "blobs_of_the_image": layers.map(Vec::len),
        "bytes_of_the_image": layers.map(|layers| {
            layers.iter().filter_map(|layer| layer["size"].as_u64()).sum::<u64>()
        }),
    });
    (!times.is_empty(), evidence)
}

/// Whether a pull said that it waits for another one, which Tart 2.41.1 prints on stdout. Pinned by
/// `tests::should_know_the_pull_that_waited_when_tart_said_so`.
fn waited(done: &Finished) -> bool {
    [done.out(), done.err()]
        .iter()
        .any(|said| said.contains("waiting for lock"))
}

/// Two `tart pull` of one image at the same moment, as a daemon that was restarted may start beside
/// the one its predecessor left (ADR 0025): how long each took and what the registry sent say
/// whether Tart downloaded twice or one waited for the other.
pub fn two_pulls(s: &mut Session<'_>, reference: &str, entry: &Path, manifest: &[u8]) {
    const ID: &str = "two-pulls-at-once";
    check(s, ID, "DP-08", |s| {
        if let Err(why) = s.room(s.pins.linux.size_bytes.saturating_mul(2)) {
            return CheckResult::fail(ID, "DP-08", vec![text(why)]);
        }
        let _absent_now = s.tart(&["delete", reference], SHORT);
        let gone = entry.symlink_metadata().is_err();
        let mut call = Call::new(
            &s.env.tart,
            &["pull", reference, "--insecure"],
            &s.tart_env(),
            LOOPBACK,
        );
        call.limit = 4 << 20;
        call.cwd = Some(s.run_dir.join("user"));
        let before = asked(s);
        let ((one, first), (two, second)) = s.beside(&call, || {
            let from = Instant::now();
            (s.tart_call(call.clone()), from.elapsed())
        });
        let during = asked(s).zip(before).map(|(now, before)| now.since(&before));
        let (downloaded, sent) = sent(during.as_ref(), manifest);
        let whole = s.clone_vm(reference, &s.vm("pulled-twice"), &[]);
        let both = [&one, &two].map(|done| done.as_ref().is_ok_and(Finished::ok));
        let said = [(one, first), (two, second)].map(|(done, took)| match done {
            Ok(done) => json!({
                "exit": done.code,
                "took_ms": millis(took),
                "said_it_waits_for_the_other": waited(&done),
                "err": last_lines(&done.err(), 5),
            }),
            Err(e) => text(e),
        });
        let held = gone && both == [true; 2] && whole.is_ok() && downloaded;
        let evidence = json!({
            "absent_before": gone,
            "pulls": said,
            "registry": sent,
            "clone_failed": whole.err(),
        });
        CheckResult::verdict(ID, "DP-08", held, vec![evidence])
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_name_a_descriptor_when_the_script_was_given_one_more() {
        // given: the script as a guest runs it, which may end at once
        let dir = tempfile::tempdir().expect("tempdir");
        let (run, go) = (dir.path().join("run.sh"), dir.path().join("go"));
        std::fs::write(&run, script(&go.display().to_string())).expect("a script");
        std::fs::write(&go, "").expect("the end");
        let ran = |given: &str| {
            // Whatever this test was given is closed first, from 10 on too, as the pipes are that the
            // stage `awkward-tests` leaves open: here one more is opened before.
            let close = "exec 142</dev/null; for at in /dev/fd/*; do fd=${at##*/}; \
                         [ $fd -le 2 ] || eval \"exec $fd>&-\"; done";
            let done = std::process::Command::new("/bin/bash")
                .args(["-c", &format!("{close}; exec {given}; exec /bin/sh \"$0\"")])
                .arg(&run)
                .env("ACTIONS_RUNNER_INPUT_JITCONFIG", "x")
                .stdin(std::process::Stdio::null())
                .output()
                .expect("a shell");
            assert_eq!(done.status.code(), Some(CODE), "{done:?}");
            String::from_utf8(done.stdout).expect("text")
        };

        // when
        let logs = ["2>&2", "3</dev/null", "12</dev/null"].map(ran);

        // then
        let clean = logs
            .each_ref()
            .map(|log| descriptors(log).map(|(clean, _)| clean));
        assert_eq!(clean, [Some(true), Some(false), Some(false)], "{logs:?}");
        assert_eq!(descriptors("hw01 config x"), None);
        assert_eq!(descriptors("hw01 descriptors /"), Some((false, "/")));
    }

    #[test]
    fn should_say_what_was_sent_twice_when_two_pulls_downloaded_an_image() {
        // given
        let manifest = br#"{"config": {}, "layers": [{"size": 10}, {"size": 20}]}"#;
        let blob = |digest: &str, bytes| (digest.to_owned(), bytes);
        let asked = Asked {
            manifests: vec!["GET r@a".to_owned(), "GET r@a".to_owned()],
            blobs: vec![blob("a", 10), blob("b", 20), blob("a", 10)],
        };

        // when
        let (downloaded, said) = sent(Some(&asked), manifest);
        let nothing = [None, Some(&Asked::default())].map(|asked| sent(asked, manifest).0);

        // then
        assert!(downloaded);
        assert_eq!(nothing, [false, false], "no download was seen");
        assert_eq!(
            said,
            json!({
                "manifest_requests": 2,
                "blob_requests": 3,
                "different_blobs": 2,
                "blobs_asked_for_more_than_once": 1,
                "bytes_sent": 40,
                "blobs_of_the_image": 2,
                "bytes_of_the_image": 30,
            })
        );
    }

    #[test]
    fn should_know_the_pull_that_waited_when_tart_said_so() {
        // given
        let pull = |out: &str| Finished {
            code: Some(0),
            stdout: out.as_bytes().to_vec(),
            stderr: b"progress".to_vec(),
            timed_out: false,
            interrupted: false,
            survivors: Vec::new(),
        };

        // when
        let answers = ["pulling manifest...\n", "waiting for lock...\npulling\n"]
            .map(|out| waited(&pull(out)));

        // then
        assert_eq!(answers, [false, true]);
    }

    #[test]
    fn should_say_how_busy_a_guest_was_when_it_is_looked_at_twice() {
        // given: user nice system idle iowait irq softirq steal guest guest_nice
        let first = ticks("cpu  100 0 100 700 100 0 0 0 50 0\ncpu0 1 2 3 4 5\n");
        let second = ticks("cpu  130 0 120 1600 150 0 0 0 60 0\n");

        // when
        let answers = [
            busy(first, second),
            busy(second, first),
            busy(first, first),
            busy(first, ticks("cpus 1 2 3 4 5")),
        ];

        // then
        assert_eq!(first, Some((200, 1000)));
        assert_eq!(answers, [Some(50), None, None, None]);
    }
}
