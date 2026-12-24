//! The pace driver over the committed regression traces (conformance level, ver §2 and §6.2): each
//! replays against the real pass, and a pass with one rule changed is caught at the step, action and
//! field where it first differs (item 7).

use std::path::PathBuf;

use mayfly_conformance::itf;
use mayfly_conformance::manifest;
use mayfly_conformance::pace::{self, Real, Rules};
use mayfly_conformance::replay::{Divergence, ReplayError, Replayed};
use mayfly_control_domain::reconcile::{Pass, PassInputs, plan_pass};

fn replay<P: Rules>(step: &str) -> Result<Replayed, ReplayError> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../formal/traces/regression/manifest.toml");
    let manifest = manifest::load(&path).unwrap_or_else(|e| panic!("{e}"));
    let entry = manifest
        .entries
        .iter()
        .find(|e| e.model_name() == "pace" && e.step == step)
        .unwrap_or_else(|| panic!("no regression trace {step}"));
    let text = std::fs::read_to_string(manifest.path_of(entry)).unwrap_or_else(|e| panic!("{e}"));
    let trace = itf::parse(&text).unwrap_or_else(|e| panic!("{e}"));
    pace::replay::<P>(entry, &trace)
}

fn divergence(result: Result<Replayed, ReplayError>) -> Divergence {
    match result {
        Err(ReplayError::Divergence(d)) => *d,
        other => panic!("expected a divergence, got {other:?}"),
    }
}

/// A newer report ends every hold: the pass before CP-30.
struct ReportEndsAll;

impl Rules for ReportEndsAll {
    fn pass(inputs: &PassInputs) -> Pass {
        let mut pass = plan_pass(inputs);
        for pace in pass.memory.paces.values_mut() {
            pace.until = pace.until.min(inputs.now);
            pace.wait = mayfly_domain::Millis::new(0);
        }
        pass
    }
}

/// Every refusal lengthens the wait: no attempt is known from before.
struct EachRefusalCounts;

impl Rules for EachRefusalCounts {
    fn pass(inputs: &PassInputs) -> Pass {
        let mut inputs = inputs.clone();
        for pace in inputs.memory.paces.values_mut() {
            pace.known.clear();
        }
        plan_pass(&inputs)
    }
}

/// Nothing refused is remembered as tried again: a second try that works proves nothing.
struct SecondTryIgnored;

impl Rules for SecondTryIgnored {
    fn pass(inputs: &PassInputs) -> Pass {
        let mut inputs = inputs.clone();
        for pace in inputs.memory.paces.values_mut() {
            pace.refused.clear();
        }
        plan_pass(&inputs)
    }
}

/// A pace that went quiet is kept: the pass as CP-30 first had it.
struct QuietKept;

impl Rules for QuietKept {
    fn pass(inputs: &PassInputs) -> Pass {
        let mut pass = plan_pass(inputs);
        for (key, pace) in &inputs.memory.paces {
            pass.memory
                .paces
                .entry(key.clone())
                .or_insert_with(|| pace.clone());
        }
        pass
    }
}

/// A VM that became Prepared ends the pace after a refused launch too: the pass before CP-23F.
struct PreparedEndsAll;

impl Rules for PreparedEndsAll {
    fn pass(inputs: &PassInputs) -> Pass {
        let mut inputs = inputs.clone();
        for pace in inputs.memory.paces.values_mut() {
            pace.launch = None;
        }
        plan_pass(&inputs)
    }
}

#[test]
fn should_replay_every_committed_pace_trace_when_the_pass_conforms() {
    for step in [
        "refusedEveryTime",
        "oneTryOfTwoPools",
        "quietOrLongHeld",
        "oneVmAtATime",
        "heldForAnother",
        "launchesRefused",
        "launchesUnanswered",
    ] {
        // given: a committed script

        // when
        let replayed = replay::<Real>(step);

        // then
        assert!(replayed.is_ok(), "{step}: {replayed:?}");
    }
}

#[test]
fn should_replay_a_first_try_refused_at_once_when_its_vm_is_preparing_or_prepared() {
    for step in ["rowStep", "launchStep"] {
        // given: a seeded run of the relation, whose first step is that one

        // when
        let replayed = replay::<Real>(step).unwrap_or_else(|e| panic!("{step}: {e}"));

        // then
        assert_eq!(replayed.actions.get("firstTryRefused"), Some(&1), "{step}");
    }
}

#[test]
fn should_diverge_when_a_prepared_vm_ends_the_pace_of_a_launch_refused_at_once() {
    // given: a first VM Prepared and refused its launch in one step

    // when
    let found = divergence(replay::<PreparedEndsAll>("launchStep"));

    // then
    assert_eq!((found.step, found.action.as_str()), (1, "firstTryRefused"));
    assert!(found.fields.contains(&"until_a"), "{found}");
}

#[test]
fn should_diverge_at_the_second_refusal_when_a_report_ends_every_hold() {
    // given: a pool refused every time

    // when
    let found = divergence(replay::<ReportEndsAll>("refusedEveryTime"));

    // then
    assert_eq!((found.step, found.action.as_str()), (7, "refused"));
    assert!(found.fields.contains(&"wait_a"), "{found}");
}

#[test]
fn should_diverge_at_the_retry_when_each_refusal_counts() {
    // given: an attempt refused on both its tries

    // when
    let found = divergence(replay::<EachRefusalCounts>("refusedEveryTime"));

    // then
    assert_eq!((found.step, found.action.as_str()), (3, "refused"));
    assert!(found.fields.contains(&"wait_a"), "{found}");
}

#[test]
fn should_diverge_when_a_second_try_that_works_ends_nothing() {
    // given: a VM refused once and prepared on its second try

    // when
    let found = divergence(replay::<SecondTryIgnored>("oneVmAtATime"));

    // then
    assert_eq!((found.step, found.action.as_str()), (18, "works"));
    assert!(found.fields.contains(&"until_a"), "{found}");
}

#[test]
fn should_diverge_when_a_prepared_vm_ends_the_pace_of_a_refused_launch() {
    // given: a pool whose launch was refused, and its next VM Prepared

    // when
    let found = divergence(replay::<PreparedEndsAll>("launchesRefused"));

    // then
    assert_eq!((found.step, found.action.as_str()), (10, "works"));
    assert!(found.fields.contains(&"until_a"), "{found}");
}

#[test]
fn should_diverge_once_a_pool_was_quiet_when_its_pace_is_kept() {
    // given: a pool refused twice and then free of any hold for long

    // when
    let found = divergence(replay::<QuietKept>("heldForAnother"));

    // then
    assert_eq!((found.step, found.action.as_str()), (12, "passes"));
    assert!(found.fields.contains(&"wait_a"), "{found}");
}
