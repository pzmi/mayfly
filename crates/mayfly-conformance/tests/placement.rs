//! The placement driver over the committed regression traces (conformance level, ver §2 and §6.2): each
//! replays against the real aggregate and pass, and a rule that is changed is caught where the trace first
//! shows it (item 7).

use std::path::PathBuf;

use mayfly_conformance::itf;
use mayfly_conformance::manifest;
use mayfly_conformance::placement::{self, Real, Rules};
use mayfly_conformance::replay::{Divergence, ReplayError, Replayed};
use mayfly_control_domain::attempt::RefusalReason;
use mayfly_control_domain::placement::policy::{PlacementAction, PolicyInputs, plan};
use mayfly_control_domain::placement::{PlacementCommand, PlacementPhase};

fn replay<R: Rules>(step: &str) -> Result<Replayed, ReplayError> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../formal/traces/regression/manifest.toml");
    let manifest = manifest::load(&path).unwrap_or_else(|e| panic!("{e}"));
    let entry = manifest
        .entries
        .iter()
        .find(|e| e.model_name() == "placement" && e.step == step)
        .unwrap_or_else(|| panic!("no regression trace {step}"));
    let text = std::fs::read_to_string(manifest.path_of(entry)).unwrap_or_else(|e| panic!("{e}"));
    let trace = itf::parse(&text).unwrap_or_else(|e| panic!("{e}"));
    placement::replay::<R>(entry, &trace)
}

fn divergence(result: Result<Replayed, ReplayError>) -> Divergence {
    match result {
        Err(ReplayError::Divergence(d)) => *d,
        other => panic!("expected a divergence, got {other:?}"),
    }
}

/// A decline is a refusal: the code before CP-26.
struct DeclineRefuses;

impl Rules for DeclineRefuses {
    fn command(command: PlacementCommand) -> PlacementCommand {
        match command {
            PlacementCommand::RecordDeclined { directive_id, .. } => {
                PlacementCommand::RecordRefused {
                    directive_id,
                    reason: RefusalReason::InsufficientResources,
                }
            }
            other => other,
        }
    }
}

/// Only the delay ends a wait.
struct ReportIgnored;

impl Rules for ReportIgnored {
    fn plan(inputs: &PolicyInputs) -> Vec<PlacementAction> {
        let mut inputs = inputs.clone();
        inputs.rooms.clear();
        plan(&inputs)
    }
}

/// A try that ended with nothing done is made again at once: the code before CP-26.
struct StallIgnored;

impl Rules for StallIgnored {
    fn plan(inputs: &PolicyInputs) -> Vec<PlacementAction> {
        let mut inputs = inputs.clone();
        for view in &mut inputs.placements {
            view.stall = None;
        }
        plan(&inputs)
    }
}

/// What was held is sent although no pin asks for it any more: the code before CP-26.
struct HeldIsKept;

impl Rules for HeldIsKept {
    fn plan(inputs: &PolicyInputs) -> Vec<PlacementAction> {
        let mut planned = plan(inputs);
        planned.retain(|action| !matches!(action, PlacementAction::Withdraw { .. }));
        planned
    }
}

/// One eviction takes both bases: the code before CP-26.
struct BothBasesAtOnce;

impl Rules for BothBasesAtOnce {
    fn plan(inputs: &PolicyInputs) -> Vec<PlacementAction> {
        let mut inputs = inputs.clone();
        for view in &mut inputs.placements {
            view.previous = None;
        }
        plan(&inputs)
    }
}

const SCRIPTS: [&str; 8] = [
    "waitsForRoom",
    "waitsByTime",
    "evictionAfterARefresh",
    "unknownOutcomes",
    "orphans",
    "heldAndPaced",
    "twoBases",
    "failedAndPinned",
];

/// A failed placement is never requested again: the code before CP-26.
struct FailedForEver;

impl Rules for FailedForEver {
    fn plan(inputs: &PolicyInputs) -> Vec<PlacementAction> {
        let mut inputs = inputs.clone();
        for view in &mut inputs.placements {
            if view.phase == PlacementPhase::Failed {
                view.issued_for = None;
            }
        }
        plan(&inputs)
    }
}

#[test]
fn should_replay_every_committed_placement_trace_when_the_code_conforms() {
    for step in SCRIPTS {
        // given: a committed script

        // when
        let replayed = replay::<Real>(step);

        // then
        assert!(replayed.is_ok(), "{step}: {replayed:?}");
    }
}

#[test]
fn should_diverge_at_the_decline_when_it_fails_the_placement() {
    // given: a host without room

    // when
    let found = divergence(replay::<DeclineRefuses>("waitsForRoom"));

    // then
    assert_eq!((found.step, found.action.as_str()), (5, "declines"));
    assert!(found.fields.contains(&"phase"), "{found}");
}

#[test]
fn should_diverge_at_the_report_with_room_when_only_the_delay_ends_a_wait() {
    // given: a host that reports room after a decline

    // when
    let found = divergence(replay::<ReportIgnored>("waitsForRoom"));

    // then
    assert_eq!((found.step, found.action.as_str()), (8, "reports"));
    assert_eq!(found.fields, ["plan"], "{found}");
}

#[test]
fn should_diverge_at_the_listing_when_a_fruitless_try_is_made_again_at_once() {
    // given: a pull whose answer was lost and of which the listing shows nothing

    // when
    let found = divergence(replay::<StallIgnored>("waitsByTime"));

    // then
    assert_eq!((found.step, found.action.as_str()), (12, "reads"));
    assert_eq!(found.fields, ["plan"], "{found}");
}

#[test]
fn should_diverge_at_the_pin_when_a_held_eviction_is_kept() {
    // given: an eviction held while a pool pins the image again

    // when
    let found = divergence(replay::<HeldIsKept>("heldAndPaced"));

    // then
    assert_eq!((found.step, found.action.as_str()), (17, "pinChanges"));
    assert_eq!(found.fields, ["plan"], "{found}");
}

#[test]
fn should_diverge_when_an_eviction_is_of_both_bases() {
    // given: two bases of an image that is pinned no more

    // when
    let found = divergence(replay::<BothBasesAtOnce>("twoBases"));

    // then
    assert_eq!((found.step, found.action.as_str()), (9, "pinChanges"));
    assert_eq!(found.fields, ["plan"], "{found}");
}

#[test]
fn should_diverge_at_the_pin_when_a_failed_image_is_never_asked_for_again() {
    // given: an image that failed with its only base, and a pool that pins it anew

    // when
    let found = divergence(replay::<FailedForEver>("failedAndPinned"));

    // then
    assert_eq!((found.step, found.action.as_str()), (12, "pinChanges"));
    assert_eq!(found.fields, ["plan"], "{found}");
}
