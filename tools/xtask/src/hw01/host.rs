//! The part `host`: what mayfly reads of the Mac itself, and what a commit of its journal costs
//! on this drive. No VM is made and nothing is downloaded but crates.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::child::{Call, Finished, last_lines};

use super::checks::{TART_VERSION, check, text, unexpected};
use super::report::CheckResult;
use super::session::{SHORT, Session, json as parsed};

/// The test of `mayfly-adapter-sqlite` that times commits, run here in the run's folder.
const COMMIT_COST: &str =
    "append::tests::should_append_and_commit_when_full_flushes_are_on_and_off";

/// Where that test makes its journal; without it, it makes few commits and prints nothing.
const COMMIT_COST_DIR: &str = "MAYFLY_HW01_JOURNAL_DIR";

/// How long cargo may take, a first build included.
const BUILD: Duration = Duration::from_secs(3600);

/// How much of what cargo prints is kept: an error comes after a line for every crate.
const CARGO_OUTPUT: usize = 4 << 20;

/// `launchctl print`'s status for a job launchd does not hold, as `mayfly service` takes it.
pub(super) const NO_SUCH_JOB: i32 = 113;

/// Runs every check of the part.
pub fn checks(s: &mut Session<'_>) {
    tart_version(s);
    sleep_settings(s);
    unknown_job(s);
    commit_cost(s);
}

fn tart_version(s: &mut Session<'_>) {
    check(s, "tart-version", "TART-01", |s| {
        match s.tart(&["--version"], SHORT) {
            Ok(done) => CheckResult::verdict(
                "tart-version",
                "TART-01",
                done.ok() && done.out() == TART_VERSION,
                vec![
                    text(done.summary()),
                    json!({"printed": done.out(), "expected": TART_VERSION}),
                ],
            ),
            Err(e) => CheckResult::fail("tart-version", "TART-01", vec![text(e)]),
        }
    });
}

/// Runs `cargo args…`; when it fails, what it said last. Pinned by
/// `hw01::tests::should_report_the_error_when_cargo_fails_after_many_lines`.
pub(super) fn cargo(
    s: &Session<'_>,
    args: &[&str],
    env: Option<(&str, &Path)>,
) -> Result<Finished, Vec<Value>> {
    let mut call = s.user_call(&s.env.cargo, args, BUILD);
    call.limit = CARGO_OUTPUT;
    call.env
        .extend(env.map(|(name, path)| (name.into(), path.as_os_str().to_owned())));
    let done = s.run(&call).map_err(|e| vec![text(e)])?;
    if done.ok() {
        return Ok(done);
    }
    let mut said = vec![text(format!("cargo {}: {}", args[0], done.how()))];
    for output in [done.out(), done.err()] {
        said.extend(last_lines(&output, 15).into_iter().map(text));
    }
    Err(said)
}

/// `mayfly doctor`, built from this checkout, without a configuration and without `tart` on its
/// path; its `sleep` check.
fn doctor_on_sleep(s: &Session<'_>) -> Result<Value, Vec<Value>> {
    let build = ["build", "--locked", "-p", "mayfly-cli", "--bin", "mayfly"];
    cargo(s, &build, None)?;
    let env = [
        ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ("HOME".into(), s.run_dir.join("user").into_os_string()),
    ];
    let mut call = Call::new(&s.env.mayfly, &["doctor", "--json"], &env, SHORT);
    call.cwd = Some(s.run_dir.join("user"));
    // it exits 1 when any of its checks fails, and without a configuration some do
    let done = s.run(&call).map_err(|e| vec![text(e)])?;
    parsed(&done)
        .and_then(|answer| named(&answer, "sleep").cloned())
        .ok_or_else(|| vec![text("doctor printed no `sleep` check"), unexpected(&done)])
}

/// The first object in `value`, at any depth, whose `name` is `name`.
fn named<'v>(value: &'v Value, name: &str) -> Option<&'v Value> {
    match value {
        Value::Array(items) => items.iter().find_map(|v| named(v, name)),
        Value::Object(_) if value["name"] == name => Some(value),
        Value::Object(fields) => fields.values().find_map(|v| named(v, name)),
        _ => None,
    }
}

/// It passes when `doctor` could read the settings, whatever it thinks of them.
fn sleep_settings(s: &mut Session<'_>) {
    let (id, task) = ("sleep-settings", "OPS-01");
    check(s, id, task, |s| {
        let Some(pmset) = s.env.pmset.clone() else {
            return CheckResult::not_run(id, task, "no pmset: not macOS");
        };
        let printed = match s.run(&s.user_call(&pmset, &["-g", "custom"], SHORT)) {
            Ok(done) => done,
            Err(e) => return CheckResult::fail(id, task, vec![text(e)]),
        };
        let raw = json!({"exit": printed.summary(), "pmset_g_custom": printed.out()});
        match doctor_on_sleep(s) {
            Ok(sleep) => {
                let read = !sleep["detail"]
                    .as_str()
                    .is_none_or(|detail| detail.starts_with("not checked"));
                CheckResult::verdict(id, task, printed.ok() && read, vec![raw, sleep])
            }
            Err(said) => CheckResult::fail(id, task, [vec![raw], said].concat()),
        }
    });
}

fn unknown_job(s: &mut Session<'_>) {
    let (id, task) = ("launchctl-unknown-job", "OPS-01");
    check(s, id, task, |s| {
        let Some(launchctl) = s.env.launchctl.clone() else {
            return CheckResult::not_run(id, task, "no launchctl: not macOS");
        };
        let uid = rustix::process::getuid().as_raw();
        let job = format!("gui/{uid}/dev.mayfly.hw01.{}.absent", s.env.run_id);
        match s.run(&s.user_call(&launchctl, &["print", &job], SHORT)) {
            Ok(done) => CheckResult::verdict(
                id,
                task,
                done.code == Some(NO_SUCH_JOB),
                vec![json!({
                    "exit": done.code,
                    "expected": NO_SUCH_JOB,
                    "said": done.err(),
                    "printed": done.out(),
                })],
            ),
            Err(e) => CheckResult::fail(id, task, vec![text(e)]),
        }
    });
}

/// The JSON of the line `hw01-case <id> pass <json>` a test printed. libtest may have begun the
/// line with the test's name.
fn case(done: &Finished, id: &str) -> Option<Value> {
    let start = format!("hw01-case {id} pass ");
    done.out()
        .lines()
        .find_map(|line| Some(line.split_once(&start)?.1.to_owned()))
        .and_then(|detail| serde_json::from_str(&detail).ok())
}

/// It passes when both were measured: what they cost is for the reader to judge.
fn commit_cost(s: &mut Session<'_>) {
    let (id, task) = ("journal-commit-cost", "ES-14");
    check(s, id, task, |s| {
        let folder = s.run_dir.join("journal");
        if let Err(e) = std::fs::create_dir(&folder) {
            return CheckResult::fail(id, task, vec![text(format!("a folder: {e}"))]);
        }
        let measured = measure_commits(s, &folder);
        match measured {
            Ok(cost) => CheckResult::pass(id, task, vec![cost]),
            Err(said) => CheckResult::fail(id, task, said),
        }
    });
}

/// Built as a release is: SQLite's own work in a commit would weigh more otherwise.
fn measure_commits(s: &Session<'_>, folder: &Path) -> Result<Value, Vec<Value>> {
    let args = [
        "test",
        "--release",
        "--locked",
        "-p",
        "mayfly-adapter-sqlite",
        "--lib",
        "--",
        "--exact",
        COMMIT_COST,
        "--nocapture",
    ];
    let done = cargo(s, &args, Some((COMMIT_COST_DIR, folder)))?;
    case(&done, "journal-commit-cost").ok_or_else(|| {
        let why = text("the test passed and printed no measurement");
        vec![why, unexpected(&done)]
    })
}

#[cfg(test)]
mod tests {
    use super::{COMMIT_COST, COMMIT_COST_DIR};

    /// A test that is not found would run nothing and pass: then the Mac's report has no
    /// measurement.
    #[test]
    fn should_name_a_test_that_is_there_when_commits_are_timed() {
        // given
        let (module, name) = COMMIT_COST.split_once("::tests::").expect("a unit test");
        let path = format!("crates/mayfly-adapter-sqlite/src/{module}.rs");

        // when
        let source = std::fs::read_to_string(crate::repo::root().join(path)).expect("the module");

        // then
        assert!(source.contains(&format!("fn {name}()")));
        assert!(source.contains(&format!("var_os(\"{COMMIT_COST_DIR}\")")));
        assert!(source.contains("hw01-case journal-commit-cost pass "));
    }
}
