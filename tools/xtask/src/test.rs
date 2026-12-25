//! `cargo xtask test`: the ordinary test levels of the workspace.
//!
//! The runner is `cargo nextest` under the `ci` profile of `.config/nextest.toml` (no retries,
//! every test run, a bound on each): `unit-tests` runs every test compiled into a library or
//! binary (`not kind(test)`), `integration-tests` every `tests/*.rs` binary but the end-to-end
//! ones, and `e2e-tests` those: the `tests/e2e_*` binaries (verification.md section 2, the
//! e2e level; E2E-01). Together they are the whole workspace run, and `coverage` measures that
//! whole run in one pass: it runs the e2e binaries too, under instrumentation (the binaries
//! they start write their profiles through `LLVM_PROFILE_FILE`), within the same `ci` profile's
//! bound of four 30 s periods per test. The documentation examples stay on `cargo test --doc`,
//! which nextest does not run. `awkward-tests` then repeats the tests that touch the operating
//! system as another user, under another umask, behind a linked `TMPDIR` and with two pipes leaked
//! in (see `awkward`).

use crate::process::{Stage, finish, run_report};
use crate::{awkward, tools};

/// Generated cases per property in the gate (foundation.md section 5): the floor.
const PROPTEST_CASES_GATE: u32 = 1024;

/// The case count the test stages pass on: the developer's `PROPTEST_CASES` when it raises the
/// floor, otherwise the floor. A lower or unparsable value never weakens the gate. Pinned by
/// `should_keep_developer_proptest_cases_when_set_at_or_above_the_floor`.
pub(crate) fn proptest_cases(developer: Option<&str>) -> String {
    developer
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|cases| *cases >= PROPTEST_CASES_GATE)
        .unwrap_or(PROPTEST_CASES_GATE)
        .to_string()
}

/// The stages `test` runs, in order. Their names are catalog ids.
pub fn stages() -> Vec<Stage> {
    stages_with(std::env::var("PROPTEST_CASES").ok().as_deref())
}

/// The `-E` filter of `unit-tests`: tests compiled into a library or binary.
const UNIT_FILTER: &str = "not kind(test)";

/// The `-E` filter of `integration-tests`: every `tests/*.rs` binary but the end-to-end ones.
const INTEGRATION_FILTER: &str = "kind(test) and not binary(/^e2e_/)";

/// The `-E` filter of `e2e-tests`: the `tests/e2e_*` binaries (verification.md section 2:
/// the built `mayflyd` and `mayfly` against the fakes, black-box). Exactly the binaries
/// [`INTEGRATION_FILTER`] leaves out, so each test runs in one stage. Pinned by
/// `should_split_the_workspace_run_by_test_kind_when_test_is_built`.
const E2E_FILTER: &str = "kind(test) and binary(/^e2e_/)";

/// A nextest stage over the workspace under the `ci` profile, narrowed by `filter`, with the
/// proptest floor and the unknown-key guard. Pinned by
/// `should_split_the_workspace_run_by_test_kind_when_test_is_built`.
fn nextest_stage(
    name: &'static str,
    filter: Option<&str>,
    developer_cases: Option<&str>,
    exclude: &[&str],
) -> Stage {
    let mut args = vec![
        "nextest",
        "run",
        "--workspace",
        "--locked",
        "--profile",
        "ci",
    ];
    for package in exclude {
        args.extend(["--exclude", package]);
    }
    if let Some(filter) = filter {
        args.extend(["-E", filter]);
    }
    Stage::new(name, "cargo", &args)
        .needs("cargo-nextest")
        // nextest has no profile-level environment table, so the case count is set here.
        .env("PROPTEST_CASES", &proptest_cases(developer_cases))
        // A configuration key nextest does not know is only a warning from it, and a silent
        // no-op for the rule it was meant to set (retries, a timeout): fail closed on it.
        .deny_stderr("ignoring unknown configuration key")
}

/// [`stages`] with the developer's `PROPTEST_CASES`, if any, given. Pinned by
/// `should_split_the_workspace_run_by_test_kind_when_test_is_built`.
fn stages_with(developer_cases: Option<&str>) -> Vec<Stage> {
    vec![
        nextest_stage("unit-tests", Some(UNIT_FILTER), developer_cases, &[]),
        nextest_stage(
            "integration-tests",
            Some(INTEGRATION_FILTER),
            developer_cases,
            &[],
        ),
        Stage::new(
            "doctests",
            "cargo",
            &["test", "--workspace", "--locked", "--doc"],
        ),
        nextest_stage("e2e-tests", Some(E2E_FILTER), developer_cases, &[]),
        awkward::stage(),
    ]
}

/// The `platform-tests` stage (FND-04): the product crates' unit and integration tests, run
/// natively on macOS arm64 by the `macos` CI job, because the code under test is the operating
/// system's (processes, sockets, signals).
///
/// It is `unit-tests`, `integration-tests` and `e2e-tests` (no filter; the e2e binary compiles
/// empty on macOS, its tests being Linux only) minus what is not OS behaviour: `xtask`, whose
/// security fixtures need cargo-deny, Gitleaks and actionlint (only the Linux jobs install them)
/// and whose repository-policy tests read the Linux CI definition. It is not part of [`stages`]
/// or of `check`: on Linux the stages it repeats already run, so a local `check` would run
/// everything twice. Reached only as `cargo xtask test --only platform-tests`. Pinned by
/// `should_run_the_product_crates_natively_when_platform_stage_is_built`.
fn platform_stage(developer_cases: Option<&str>) -> Stage {
    nextest_stage("platform-tests", None, developer_cases, &["xtask"])
}

/// The nextest profile of what runs on real Tart or a real Mac's Keychain: one test at a time, since
/// real VMs share the host, and none of the 120 s that bound a test over a fake. Pinned by
/// `should_end_a_hardware_suite_before_its_caller_gives_up_when_nextest_config_is_read`.
pub const HARDWARE: &str = "hardware";

/// The variable the `real-tart` stage hands the hardware test its `TART_HOME` through; set only
/// here, never typed as a command prefix.
pub const REAL_TART_HOME: &str = "MAYFLY_REAL_TART_HOME";

/// The `real-tart` stage (DP-04, HW-01): the `VmProvider` contract against real Tart, in the
/// dedicated `home`, through the `real-tart` feature of `mayfly-adapter-tart` (whose test target
/// exists only on macOS with the feature on), under the profile [`HARDWARE`]. Not part of
/// [`stages`] or `check`; reached only as `cargo xtask test --only real-tart --real-tart-home
/// <DIR>` by the hardware workflow. Pinned by
/// `should_hand_the_home_to_the_real_tart_stage_when_given`.
fn real_tart_stage(home: &std::path::Path) -> Stage {
    Stage::new(
        "real-tart",
        "cargo",
        &[
            "nextest",
            "run",
            "--workspace",
            "--locked",
            "--profile",
            HARDWARE,
            "--features",
            "mayfly-adapter-tart/real-tart",
            "-E",
            "binary(real_tart)",
        ],
    )
    .needs("cargo-nextest")
    .env(REAL_TART_HOME, &home.to_string_lossy())
    .deny_stderr("ignoring unknown configuration key")
}

/// The stages to run: all, or only the one named by `--only`. An unknown name is an error
/// that lists the valid ones, never an empty green run.
fn select(all: Vec<Stage>, only: Option<&str>) -> Result<Vec<Stage>, String> {
    let Some(name) = only else { return Ok(all) };
    if !all.iter().any(|s| s.name == name) {
        let names: Vec<_> = all.iter().map(|s| s.name).collect();
        return Err(format!(
            "no test stage named {name}; choose one of {}",
            names.join(", ")
        ));
    }
    Ok(all.into_iter().filter(|s| s.name == name).collect())
}

/// Runs `test` (or one of its stages) and returns the exit code.
pub fn run(only: Option<&str>, real_tart_home: Option<&std::path::Path>) -> i32 {
    let all = if only == Some("real-tart") {
        let Some(home) = real_tart_home.filter(|home| home.is_absolute()) else {
            eprintln!("xtask: --only real-tart needs --real-tart-home <absolute DIR>");
            return 2;
        };
        vec![real_tart_stage(home)]
    } else if real_tart_home.is_some() {
        eprintln!("xtask: --real-tart-home is only for --only real-tart");
        return 2;
    } else if only == Some("platform-tests") {
        vec![platform_stage(
            std::env::var("PROPTEST_CASES").ok().as_deref(),
        )]
    } else {
        stages()
    };
    match select(all, only) {
        Ok(stages) => finish(&run_report(&stages, &tools::require)),
        Err(err) => {
            eprintln!("xtask: {err}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog;

    #[test]
    fn should_hand_the_home_to_the_real_tart_stage_when_given() {
        // given
        let home = std::path::Path::new("/Users/runner/tart-home");

        // when
        let stage = real_tart_stage(home);

        // then
        assert_eq!(stage.name, "real-tart");
        let crate::process::Action::Command { args, env, .. } = &stage.action else {
            panic!("a command stage");
        };
        assert!(
            env.iter()
                .any(|(name, value)| name == REAL_TART_HOME && value == "/Users/runner/tart-home")
        );
        assert!(args.iter().any(|a| a == "mayfly-adapter-tart/real-tart"));
        assert!(args.windows(2).any(|a| a == ["--profile", HARDWARE]));
        assert!(catalog::all_rows().iter().any(|row| row.id == "real-tart"));
    }

    #[test]
    fn should_refuse_when_real_tart_has_no_home_or_the_home_is_given_alone() {
        // given
        let home = std::path::Path::new("/tmp/home");

        // when
        let without_home = run(Some("real-tart"), None);
        let relative = run(Some("real-tart"), Some(std::path::Path::new("home")));
        let alone = run(None, Some(home));

        // then
        assert_eq!((without_home, relative, alone), (2, 2, 2));
    }

    #[test]
    fn should_run_every_level_once_and_the_awkward_run_when_test_is_built() {
        // given
        let stages = stages();

        // when
        let names: Vec<_> = stages.iter().map(|s| s.name).collect();

        // then
        assert_eq!(
            names,
            [
                "unit-tests",
                "integration-tests",
                "doctests",
                "e2e-tests",
                "awkward-tests"
            ]
        );
        assert!(format!("{:?}", stages[0].action).contains("\"--locked\""));
        assert_eq!(stages[0].tool, Some("cargo-nextest"));
        assert_eq!(stages[2].tool, None, "doctests stay on cargo test");
    }

    #[test]
    fn should_keep_developer_proptest_cases_when_set_at_or_above_the_floor() {
        // given
        let values = [None, Some("1024"), Some("4096"), Some("16"), Some("many")];

        // when
        let cases = values.map(proptest_cases);
        let stage = format!("{:?}", stages_with(Some("4096"))[0].action);

        // then
        assert_eq!(cases, ["1024", "1024", "4096", "1024", "1024"]);
        assert!(stage.contains("(\"PROPTEST_CASES\", \"4096\")"), "{stage}");
    }

    #[test]
    fn should_split_the_workspace_run_by_test_kind_when_test_is_built() {
        // given
        let stages = stages_with(None);

        // when
        let unit = format!("{:?}", stages[0].action);
        let integration = format!("{:?}", stages[1].action);
        let e2e = format!("{:?}", stages[3].action);

        // then: the e2e binaries run in their own stage only
        assert!(unit.contains("\"-E\", \"not kind(test)\""), "{unit}");
        assert!(
            integration.contains("\"-E\", \"kind(test) and not binary(/^e2e_/)\""),
            "{integration}"
        );
        assert_eq!(stages[3].name, "e2e-tests");
        assert!(
            e2e.contains("\"-E\", \"kind(test) and binary(/^e2e_/)\""),
            "{e2e}"
        );
        for debug in [&unit, &integration, &e2e] {
            assert!(debug.contains("\"nextest\", \"run\""), "{debug}");
            assert!(debug.contains("\"--workspace\""), "{debug}");
            assert!(debug.contains("\"--profile\", \"ci\""), "{debug}");
            assert!(debug.contains("(\"PROPTEST_CASES\", \"1024\")"), "{debug}");
            assert!(
                debug.contains("ignoring unknown configuration key"),
                "an unknown nextest key must fail the stage: {debug}"
            );
        }
    }

    #[test]
    fn should_pin_zero_retries_and_the_profiles_when_nextest_config_is_read() {
        // given
        let text = std::fs::read_to_string(crate::repo::root().join(".config/nextest.toml"))
            .expect("the nextest configuration");
        let config: toml::Table = text.parse().expect("parse nextest.toml");

        // when
        let profiles = config["profile"].as_table().expect("profiles");

        // then
        let mut names: Vec<_> = profiles.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["ci", "default", "hardware", "serial"]);
        for (name, profile) in profiles {
            assert_eq!(
                profile["retries"].as_integer(),
                Some(0),
                "profile {name}: a failure that passes on a rerun is a race to find"
            );
            assert!(profile.get("slow-timeout").is_some(), "profile {name}");
        }
        assert_eq!(profiles["ci"]["fail-fast"].as_bool(), Some(false));
        assert!(profiles["ci"].get("junit").is_some());
        assert_eq!(profiles["serial"]["test-threads"].as_integer(), Some(1));
        assert_eq!(profiles["hardware"]["test-threads"].as_integer(), Some(1));
    }

    #[test]
    fn should_end_a_hardware_suite_before_its_caller_gives_up_when_nextest_config_is_read() {
        // given
        let text = std::fs::read_to_string(crate::repo::root().join(".config/nextest.toml"))
            .expect("the nextest configuration");
        let config: toml::Table = text.parse().expect("parse nextest.toml");

        // when: the time after which nextest ends a test
        let limit = |profile: &str| {
            let slow = &config["profile"][profile]["slow-timeout"];
            let period = slow["period"].as_str().and_then(|p| p.strip_suffix('s'));
            let period: i64 = period.expect("seconds").parse().expect("a number");
            period * slow["terminate-after"].as_integer().expect("a count")
        };

        // then: an hour is left for the build; only the hardware's differs from the fakes'
        let suite = i64::try_from(crate::hw01::checks::SUITE.as_secs()).expect("small");
        assert_eq!((limit(HARDWARE), suite), (7 * 3600, 8 * 3600));
        assert_eq!(["default", "ci", "serial"].map(limit), [120; 3]);
    }

    #[test]
    fn should_bound_the_tests_that_start_processes_when_nextest_config_is_read() {
        // given
        let text = std::fs::read_to_string(crate::repo::root().join(".config/nextest.toml"))
            .expect("the nextest configuration");
        let config: toml::Table = text.parse().expect("parse nextest.toml");

        // when
        let overrides = config["profile"]["default"]["overrides"]
            .as_array()
            .expect("the default profile's overrides");
        let grouped = overrides
            .iter()
            .find(|o| o.get("test-group").and_then(toml::Value::as_str) == Some("processes"))
            .expect("the group's override");

        // then: exactly these tests, each starting processes, run at most two at a time
        assert_eq!(
            config["test-groups"]["processes"]["max-threads"].as_integer(),
            Some(2)
        );
        let filter = grouped["filter"].as_str().expect("a filter");
        let clauses: Vec<_> = filter.trim().lines().collect();
        assert_eq!(
            clauses,
            [
                "binary(/^e2e_/)",
                "or (package(mayfly-cli) and binary(operator))",
                "or (package(mayfly-composition) and (binary(daemon) or binary(launch_link)))",
                "or (package(mayfly-adapter-tart) and binary(tart))",
                "or (package(mayfly-fake-tart) and binary(cli))",
                "or (package(mayfly-launcher) and binary(contract))",
                "or (package(mayfly-fake-github) and test(/^process::/))",
                "or (package(xtask) and test(/^hw01::tests::/))",
            ]
        );
    }

    #[test]
    fn should_run_the_product_crates_natively_when_platform_stage_is_built() {
        // given
        let stage = platform_stage(None);

        // when
        let rendered = format!("{:?}", stage.action);

        // then
        assert_eq!(stage.name, "platform-tests");
        for want in [
            "\"nextest\", \"run\"",
            "\"--workspace\"",
            "\"--exclude\", \"xtask\"",
            "\"--locked\"",
            "\"--profile\", \"ci\"",
        ] {
            assert!(rendered.contains(want), "{want} missing from {rendered}");
        }
        assert!(
            rendered.contains("(\"PROPTEST_CASES\", \"1024\")"),
            "{rendered}"
        );
        assert!(
            stages().iter().all(|s| s.name != "platform-tests"),
            "check must not run it a second time"
        );
        assert!(catalog::find("platform-tests").is_some_and(|c| !c.in_check));
    }

    #[test]
    fn should_keep_only_the_named_stage_when_only_is_given() {
        // given
        let all = stages();

        // when
        let picked = select(all, Some("doctests")).unwrap();

        // then
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].name, "doctests");
    }

    #[test]
    fn should_list_valid_stages_when_only_names_an_unknown_one() {
        // given
        let all = stages();

        // when
        let err = select(all, Some("nope")).unwrap_err();

        // then
        assert!(
            err.contains("unit-tests") && err.contains("doctests"),
            "{err}"
        );
    }

    #[test]
    fn should_run_only_cataloged_stages_when_test_is_built() {
        // given
        let stages = stages();

        // when
        let uncataloged: Vec<_> = stages
            .iter()
            .filter(|s| catalog::find(s.name).is_none())
            .map(|s| s.name)
            .collect();

        // then
        assert!(uncataloged.is_empty(), "{uncataloged:?}");
    }
}
