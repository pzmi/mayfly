//! The lifecycle driver over the committed regression traces (conformance level, ver §2 and
//! §6.2): every trace replays against the real `Attempt`, the four divergences VER-01 found
//! and VER-01F resolved included, and CP-04C's held cleanups; each known divergence still
//! reproduces; a deliberately mutated transition is caught at the first divergent step, named
//! by step, action and field (ver §6.2 item 7); and every observed field is sensitive to the
//! model (item 8).

use std::path::PathBuf;

use mayfly_conformance::itf::{self, Trace, Value};
use mayfly_conformance::lifecycle::{
    self, AttemptLike, KNOWN_DIVERGENCES, KnownDivergence, canonical_action,
};
use mayfly_conformance::manifest::{self, Entry, Manifest};
use mayfly_conformance::replay::{Divergence, ReplayError};
use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptEvent, AttemptRejection, AttemptState, Jit, Pending, Phase,
    SagaStep, next_step,
};
use mayfly_control_domain::{Aggregate, Command};

fn regression() -> Manifest {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../formal/traces/regression/manifest.toml");
    manifest::load(&path).unwrap_or_else(|e| panic!("{e}"))
}

fn lifecycle_entries(manifest: &Manifest) -> Vec<Entry> {
    manifest
        .entries
        .iter()
        .filter(|e| e.model_name() == "lifecycle")
        .cloned()
        .collect()
}

fn load(manifest: &Manifest, step: &str) -> (Entry, Trace) {
    let entry = manifest
        .entries
        .iter()
        .find(|e| e.step == step)
        .unwrap_or_else(|| panic!("no regression trace {step}"))
        .clone();
    let text = std::fs::read_to_string(manifest.path_of(&entry)).unwrap_or_else(|e| panic!("{e}"));
    let trace = itf::parse(&text).unwrap_or_else(|e| panic!("{e}"));
    (entry, trace)
}

fn divergence(result: Result<impl std::fmt::Debug, ReplayError>) -> Divergence {
    match result {
        Err(ReplayError::Divergence(d)) => *d,
        other => panic!("expected a divergence, got {other:?}"),
    }
}

#[test]
fn should_replay_every_committed_lifecycle_trace_when_the_aggregate_conforms() {
    // given
    let manifest = regression();
    let entries = lifecycle_entries(&manifest);

    // when
    let failures: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            let (_, trace) = load(&manifest, &entry.step);
            lifecycle::replay::<Attempt>(entry, &trace)
                .err()
                .map(|e| e.to_string())
        })
        .collect();

    // then
    assert!(entries.len() >= 17, "{entries:?}");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn should_replay_each_resolved_divergence_when_its_regression_trace_is_replayed() {
    // given: the scripts of the divergences VER-01 found, resolved by VER-01F
    let manifest = regression();
    let resolved = [
        "unknownStopResolvedByListing",
        "confirmRetirementInBackoff",
        "confirmRetirementAfterExit",
        "cloneAnsweredAfterRemoval",
        "requarantineAfterResolution",
    ];

    for step in resolved {
        let (entry, trace) = load(&manifest, step);

        // when
        let replayed = lifecycle::replay::<Attempt>(&entry, &trace);

        // then
        assert!(replayed.is_ok(), "{step}: {replayed:?}");
    }
}

#[test]
fn should_reproduce_each_known_divergence_when_its_regression_trace_is_replayed() {
    // given
    let manifest = regression();

    for known in KNOWN_DIVERGENCES {
        let (entry, trace) = load(&manifest, known.regression);

        // when
        let found = divergence(lifecycle::replay::<Attempt>(&entry, &trace));

        // then: at the script's last step, and classified as exactly this entry
        assert_eq!(found.step, trace.states.len() - 1, "{found}");
        assert!(
            known.action == "*" || canonical_action(&found.action) == known.action,
            "{found}"
        );
        assert_eq!(
            lifecycle::known(&found).map(|k| k.id),
            Some(known.id),
            "{found}"
        );
    }
}

/// `Attempt` with one row answered differently: `RequestRetirement` of a runner that holds a
/// JIT handle retires at once instead of waiting for its deregistration (the I21 row).
#[derive(Debug, Clone, Copy, Default)]
struct RetiresAtOnce;

impl AttemptLike for RetiresAtOnce {}

impl Aggregate for RetiresAtOnce {
    const NAME: &'static str = Attempt::NAME;
    type State = AttemptState;
    type Body = AttemptCommand;
    type Event = AttemptEvent;
    type Rejection = AttemptRejection;

    fn initial() -> AttemptState {
        Attempt::initial()
    }

    fn decide(
        state: &AttemptState,
        command: Command<AttemptCommand>,
    ) -> Result<Vec<AttemptEvent>, AttemptRejection> {
        // decided as if no handle were held, so it retires at once
        match (&command.body, state.phase) {
            (AttemptCommand::RequestRetirement { .. }, Phase::Listening) => {
                let unregistered = AttemptState {
                    jit: Jit::None,
                    ..state.clone()
                };
                Attempt::decide(&unregistered, command)
            }
            _ => Attempt::decide(state, command),
        }
    }

    fn evolve(state: AttemptState, event: &AttemptEvent) -> AttemptState {
        Attempt::evolve(state, event)
    }
}

/// `Attempt` whose `evolve` forgets that a stop took effect: `VmStopped` leaves `vm_running`.
#[derive(Debug, Clone, Copy, Default)]
struct StopLeavesRunning;

impl AttemptLike for StopLeavesRunning {}

impl Aggregate for StopLeavesRunning {
    const NAME: &'static str = Attempt::NAME;
    type State = AttemptState;
    type Body = AttemptCommand;
    type Event = AttemptEvent;
    type Rejection = AttemptRejection;

    fn initial() -> AttemptState {
        Attempt::initial()
    }

    fn decide(
        state: &AttemptState,
        command: Command<AttemptCommand>,
    ) -> Result<Vec<AttemptEvent>, AttemptRejection> {
        Attempt::decide(state, command)
    }

    fn evolve(state: AttemptState, event: &AttemptEvent) -> AttemptState {
        let running = state.vm_running;
        let next = Attempt::evolve(state, event);
        match event {
            AttemptEvent::VmStopped(..) => AttemptState {
                vm_running: running,
                ..next
            },
            _ => next,
        }
    }
}

/// `Attempt` whose `evolve` loses the desync a vanished VM records: `VmVanished` is folded as a
/// silent loss, the behaviour before DEC-07.
#[derive(Debug, Clone, Copy, Default)]
struct VanishForgotten;

impl AttemptLike for VanishForgotten {}

impl Aggregate for VanishForgotten {
    const NAME: &'static str = Attempt::NAME;
    type State = AttemptState;
    type Body = AttemptCommand;
    type Event = AttemptEvent;
    type Rejection = AttemptRejection;

    fn initial() -> AttemptState {
        Attempt::initial()
    }

    fn decide(
        state: &AttemptState,
        command: Command<AttemptCommand>,
    ) -> Result<Vec<AttemptEvent>, AttemptRejection> {
        Attempt::decide(state, command)
    }

    fn evolve(state: AttemptState, event: &AttemptEvent) -> AttemptState {
        let next = Attempt::evolve(state, event);
        match event {
            AttemptEvent::VmVanished(..) => AttemptState {
                vanished: None,
                ..next
            },
            _ => next,
        }
    }
}

#[test]
fn should_catch_a_forgotten_desync_at_the_first_divergent_step_when_the_inventory_finds_a_vm_gone()
{
    // given: a listening attempt's VM removed behind its back; the inventory at step 14
    let manifest = regression();
    let (entry, trace) = load(&manifest, "inventoryFindsVanishedVm");

    // when
    let real = lifecycle::replay::<Attempt>(&entry, &trace);
    let mutant = divergence(lifecycle::replay::<VanishForgotten>(&entry, &trace));

    // then
    assert!(real.is_ok(), "{real:?}");
    assert_eq!(mutant.step, 14, "{mutant}");
    assert_eq!(mutant.action, "inventoryAbsent");
    assert_eq!(mutant.fields, ["vanished"], "{mutant}");
    assert_eq!(mutant.expected.0["vanished"], "true");
    assert_eq!(mutant.actual.0["vanished"], "false");
}

#[test]
fn should_catch_a_mutated_decision_at_the_first_divergent_step_when_one_row_answers_differently() {
    // given: the I21 scenario, Listening with a handle, then RequestRetirement at step 13
    let manifest = regression();
    let (entry, trace) = load(&manifest, "retirementWaitsForDeregistration");
    let first_retirement = trace
        .states
        .iter()
        .position(|s| s.action == "requestRetirement")
        .unwrap_or_else(|| panic!("no requestRetirement"));

    // when
    let real = lifecycle::replay::<Attempt>(&entry, &trace);
    let mutant = divergence(lifecycle::replay::<RetiresAtOnce>(&entry, &trace));

    // then
    assert!(real.is_ok(), "{real:?}");
    assert_eq!(first_retirement, 13);
    assert_eq!(mutant.step, 13, "{mutant}");
    assert_eq!(mutant.action, "requestRetirement");
    assert_eq!(mutant.fields, ["phase", "retire_requested"], "{mutant}");
    assert_eq!(mutant.expected.0["phase"], "Listening");
    assert_eq!(mutant.actual.0["phase"], "Retiring");
    assert_eq!(lifecycle::known(&mutant), None);
}

/// `Attempt` before GH-12: a busy attempt takes no retirement, and one whose runner exited is
/// retired at once, whatever job it bound, its registration never asked.
#[derive(Debug, Clone, Copy, Default)]
struct BeforeTheGrace;

impl AttemptLike for BeforeTheGrace {}

impl Aggregate for BeforeTheGrace {
    const NAME: &'static str = Attempt::NAME;
    type State = AttemptState;
    type Body = AttemptCommand;
    type Event = AttemptEvent;
    type Rejection = AttemptRejection;

    fn initial() -> AttemptState {
        Attempt::initial()
    }

    fn decide(
        state: &AttemptState,
        command: Command<AttemptCommand>,
    ) -> Result<Vec<AttemptEvent>, AttemptRejection> {
        match (&command.body, state.phase) {
            (AttemptCommand::RequestRetirement { .. }, Phase::Busy) => Err(AttemptRejection::Busy),
            (AttemptCommand::RequestRetirement { .. }, Phase::Finished) => {
                let unregistered = AttemptState {
                    jit: Jit::None,
                    ..state.clone()
                };
                Attempt::decide(&unregistered, command)
            }
            _ => Attempt::decide(state, command),
        }
    }

    fn evolve(state: AttemptState, event: &AttemptEvent) -> AttemptState {
        Attempt::evolve(state, event)
    }
}

#[test]
fn should_catch_the_rules_before_the_grace_when_a_job_half_ended() {
    // given: GH-12's scenarios, each with the step its retirement is asked at: a busy attempt's,
    // which the old rule refuses outright, and an exited runner's, which it grants at once,
    // skipping the deregistration
    let manifest = regression();
    let cases = [
        (
            "lingeringRunnerRetiredAfterItsJob",
            "retireJobDone",
            vec!["refused", "retire_requested"],
        ),
        (
            "removedRunnerRetiresABusyAttempt",
            "retireJobDone",
            vec!["refused", "retire_requested"],
        ),
        (
            "exitWithoutJobWaitsForDeregistration",
            "requestRetirement",
            vec!["phase", "retire_requested"],
        ),
        (
            "exitMidJobWaitsForDeregistration",
            "retireExitedMidJob",
            vec!["phase", "retire_requested"],
        ),
        (
            "lateJobRetiredDoneAfterDeregistration",
            "retireJobDone",
            vec!["phase", "retire_requested"],
        ),
    ];
    for (script, action, fields) in cases {
        let (entry, trace) = load(&manifest, script);

        // when
        let real = lifecycle::replay::<Attempt>(&entry, &trace);
        let mutant = divergence(lifecycle::replay::<BeforeTheGrace>(&entry, &trace));

        // then
        assert!(real.is_ok(), "{script}: {real:?}");
        assert_eq!(mutant.action, action, "{script}: {mutant}");
        assert_eq!(mutant.fields, fields, "{script}: {mutant}");
    }
}

#[test]
fn should_catch_a_mutated_evolve_at_the_first_divergent_step_when_a_stop_is_forgotten() {
    // given: the happy path, whose stop is answered at step 19
    let manifest = regression();
    let (entry, trace) = load(&manifest, "happyPath");

    // when
    let mutant = divergence(lifecycle::replay::<StopLeavesRunning>(&entry, &trace));

    // then
    assert_eq!(mutant.step, 19, "{mutant}");
    assert_eq!(canonical_action(&mutant.action), "replySucceeded");
    assert_eq!(mutant.fields, ["vm_running"], "{mutant}");
    assert_eq!(mutant.expected.0["vm_running"], "false");
    assert_eq!(mutant.actual.0["vm_running"], "true");
}

/// `Attempt` with KER-04F's quarantine stop: a `Quarantine` command is decided as if no runner
/// could be registered in the VM, so nothing waits for the deregistration (ADR 0076's row).
#[derive(Debug, Clone, Copy, Default)]
struct QuarantineStopsAtOnce;

impl AttemptLike for QuarantineStopsAtOnce {}

impl Aggregate for QuarantineStopsAtOnce {
    const NAME: &'static str = Attempt::NAME;
    type State = AttemptState;
    type Body = AttemptCommand;
    type Event = AttemptEvent;
    type Rejection = AttemptRejection;

    fn initial() -> AttemptState {
        Attempt::initial()
    }

    fn decide(
        state: &AttemptState,
        command: Command<AttemptCommand>,
    ) -> Result<Vec<AttemptEvent>, AttemptRejection> {
        match command.body {
            AttemptCommand::Quarantine { .. } => {
                let unregistered = AttemptState {
                    jit: Jit::None,
                    ..state.clone()
                };
                Attempt::decide(&unregistered, command)
            }
            _ => Attempt::decide(state, command),
        }
    }

    fn evolve(state: AttemptState, event: &AttemptEvent) -> AttemptState {
        Attempt::evolve(state, event)
    }
}

#[test]
fn should_catch_a_quarantine_stop_that_skips_the_deregistration_when_its_trace_is_replayed() {
    // given: a listening runner quarantined at step 13 (ADR 0076)
    let manifest = regression();
    let (entry, trace) = load(&manifest, "quarantineStopWaitsForDeregistration");

    // when
    let real = lifecycle::replay::<Attempt>(&entry, &trace);
    let mutant = divergence(lifecycle::replay::<QuarantineStopsAtOnce>(&entry, &trace));

    // then
    assert!(real.is_ok(), "{real:?}");
    assert_eq!(mutant.step, 13, "{mutant}");
    assert_eq!(mutant.action, "quarantineCommand");
    assert_eq!(mutant.fields, ["dereg"], "{mutant}");
    assert_eq!(mutant.expected.0["dereg"], "requested");
    assert_eq!(mutant.actual.0["dereg"], "none");
    assert_eq!(lifecycle::known(&mutant), None);
}

/// `Attempt` with the adoption before CP-04D: `Adopt` is decided as if the pending directive had
/// never been sent, so a directive the older run sent stays in flight.
#[derive(Debug, Clone, Copy, Default)]
struct AdoptKeepsInFlight;

impl AttemptLike for AdoptKeepsInFlight {}

impl Aggregate for AdoptKeepsInFlight {
    const NAME: &'static str = Attempt::NAME;
    type State = AttemptState;
    type Body = AttemptCommand;
    type Event = AttemptEvent;
    type Rejection = AttemptRejection;

    fn initial() -> AttemptState {
        Attempt::initial()
    }

    fn decide(
        state: &AttemptState,
        command: Command<AttemptCommand>,
    ) -> Result<Vec<AttemptEvent>, AttemptRejection> {
        match command.body {
            AttemptCommand::Adopt { .. } => {
                let unsent = AttemptState {
                    pending: state.pending.map(|p| Pending { sent: false, ..p }),
                    ..state.clone()
                };
                Attempt::decide(&unsent, command)
            }
            _ => Attempt::decide(state, command),
        }
    }

    fn evolve(state: AttemptState, event: &AttemptEvent) -> AttemptState {
        Attempt::evolve(state, event)
    }
}

#[test]
fn should_catch_an_adoption_that_keeps_a_sent_directive_in_flight_when_its_trace_is_replayed() {
    // given: a clone sent and cloned, unanswered when the run died; adopted at step 4
    let manifest = regression();
    let (entry, trace) = load(&manifest, "cloneInFlightAtCrashResolvedAtRecovery");

    // when
    let real = lifecycle::replay::<Attempt>(&entry, &trace);
    let mutant = divergence(lifecycle::replay::<AdoptKeepsInFlight>(&entry, &trace));

    // then
    assert!(real.is_ok(), "{real:?}");
    assert_eq!(mutant.step, 4, "{mutant}");
    assert_eq!(mutant.action, "adopt");
    assert_eq!(mutant.fields, ["unknown"], "{mutant}");
    assert_eq!(mutant.expected.0["unknown"], "true");
    assert_eq!(mutant.actual.0["unknown"], "false");
    assert_eq!(lifecycle::known(&mutant), None);
}

/// `Attempt` whose fold forgets a hold: `CleanupHeld` is recorded but changes nothing, so the
/// relay's sink and the saga would treat the adopted delete as free to go.
#[derive(Debug, Clone, Copy, Default)]
struct HoldForgotten;

impl AttemptLike for HoldForgotten {}

impl Aggregate for HoldForgotten {
    const NAME: &'static str = Attempt::NAME;
    type State = AttemptState;
    type Body = AttemptCommand;
    type Event = AttemptEvent;
    type Rejection = AttemptRejection;

    fn initial() -> AttemptState {
        Attempt::initial()
    }

    fn decide(
        state: &AttemptState,
        command: Command<AttemptCommand>,
    ) -> Result<Vec<AttemptEvent>, AttemptRejection> {
        Attempt::decide(state, command)
    }

    fn evolve(state: AttemptState, event: &AttemptEvent) -> AttemptState {
        match event {
            AttemptEvent::CleanupHeld(..) => state,
            _ => Attempt::evolve(state, event),
        }
    }
}

#[test]
fn should_catch_a_forgotten_hold_at_the_hold_when_a_held_cleanup_trace_is_replayed() {
    // given: a delete issued and never sent, its cleanup held at step 13 before the adoption
    let manifest = regression();
    let (entry, trace) = load(&manifest, "heldCleanupUnsentDeleteWaitsForRelease");

    // when
    let real = lifecycle::replay::<Attempt>(&entry, &trace);
    let mutant = divergence(lifecycle::replay::<HoldForgotten>(&entry, &trace));

    // then
    assert!(real.is_ok(), "{real:?}");
    assert_eq!(mutant.step, 13, "{mutant}");
    assert_eq!(mutant.action, "holdCleanup");
    assert_eq!(mutant.fields, ["hold"], "{mutant}");
    assert_eq!(mutant.expected.0["hold"], "true");
    assert_eq!(mutant.actual.0["hold"], "false");
    assert_eq!(lifecycle::known(&mutant), None);
}

/// `Attempt` with a saga that ignores the hold: its table answers as if no cleanup were held,
/// so a delete read not applied would be issued again while held. The aggregate is the real one.
#[derive(Debug, Clone, Copy, Default)]
struct SagaIgnoresHold;

impl AttemptLike for SagaIgnoresHold {
    fn saga_step(state: &AttemptState) -> SagaStep {
        next_step(&AttemptState {
            cleanup_held: false,
            ..state.clone()
        })
    }
}

impl Aggregate for SagaIgnoresHold {
    const NAME: &'static str = Attempt::NAME;
    type State = AttemptState;
    type Body = AttemptCommand;
    type Event = AttemptEvent;
    type Rejection = AttemptRejection;

    fn initial() -> AttemptState {
        Attempt::initial()
    }

    fn decide(
        state: &AttemptState,
        command: Command<AttemptCommand>,
    ) -> Result<Vec<AttemptEvent>, AttemptRejection> {
        Attempt::decide(state, command)
    }

    fn evolve(state: AttemptState, event: &AttemptEvent) -> AttemptState {
        Attempt::evolve(state, event)
    }
}

#[test]
fn should_catch_a_saga_that_ignores_the_hold_when_a_held_delete_is_read_not_applied() {
    // given: a sent delete held, adopted (Unknown) and read not applied at step 16
    let manifest = regression();
    let (entry, trace) = load(&manifest, "heldCleanupSentDeleteNotIssuedAgain");

    // when
    let real = lifecycle::replay::<Attempt>(&entry, &trace);
    let mutant = divergence(lifecycle::replay::<SagaIgnoresHold>(&entry, &trace));

    // then: the saga would issue the delete again while held
    assert!(real.is_ok(), "{real:?}");
    assert_eq!(mutant.step, 16, "{mutant}");
    assert_eq!(mutant.action, "inventoryPresent");
    assert_eq!(mutant.fields, ["issues_while_held"], "{mutant}");
    assert_eq!(mutant.expected.0["issues_while_held"], "false");
    assert_eq!(mutant.actual.0["issues_while_held"], "true");
    assert_eq!(lifecycle::known(&mutant), None);
}

/// Sets field `field` of the model's `a` at state `index`.
fn edit(trace: &mut Trace, index: usize, field: &str, value: Value) {
    let Some(Value::Record(a)) = trace.states[index].vars.get_mut("a") else {
        panic!("state {index} has no record a");
    };
    a.insert(field.to_owned(), value);
}

fn text(s: &str) -> Value {
    Value::Str(s.to_owned())
}

#[test]
fn should_diverge_exactly_there_when_one_model_variable_is_edited_for_each_observed_field() {
    // given: (trace, state, model field, new value, the observed field that must differ)
    let cases: Vec<(&str, usize, &str, Value, &str)> = vec![
        ("happyPath", 3, "phase", text("Verifying"), "phase"),
        ("happyPath", 3, "tries", Value::Int(2), "tries"),
        ("happyPath", 3, "pending", text("VerifyGuest"), "pending"),
        ("happyPath", 3, "unknown", Value::Bool(true), "unknown"),
        ("happyPath", 3, "name", Value::Int(2), "name"),
        ("happyPath", 3, "generation", Value::Int(2), "generation"),
        ("happyPath", 3, "instance", Value::Int(2), "instance"),
        ("happyPath", 3, "vmRunning", Value::Bool(true), "vm_running"),
        ("happyPath", 3, "epoch", Value::Int(2), "epoch"),
        ("happyPath", 3, "granted", Value::Bool(true), "granted"),
        (
            "happyPath",
            3,
            "freshEpoch",
            Value::Int(1),
            "fresh_verification",
        ),
        ("happyPath", 3, "jit", text("issued"), "jit"),
        ("happyPath", 13, "job", Value::Int(2), "job"),
        (
            "happyPath",
            3,
            "retireRequested",
            Value::Bool(true),
            "retire_requested",
        ),
        ("happyPath", 3, "diagnostics", text("lost"), "diagnostics"),
        (
            "happyPath",
            3,
            "runnerExited",
            Value::Bool(true),
            "runner_exited",
        ),
        (
            "stageFailureBacksOffThenRetires",
            2,
            "stage",
            text("boot"),
            "stage",
        ),
        (
            "stopOfVanishedVmIsClosedAsDesync",
            12,
            "vanished",
            Value::Bool(false),
            "vanished",
        ),
        (
            "quarantineStopWaitsForDeregistration",
            13,
            "dereg",
            text("none"),
            "dereg",
        ),
        (
            "heldCleanupSentDeleteNotIssuedAgain",
            14,
            "hold",
            Value::Bool(false),
            "hold",
        ),
    ];
    let manifest = regression();

    for (script, index, field, value, observed) in cases {
        let (entry, mut trace) = load(&manifest, script);
        edit(&mut trace, index, field, value);

        // when
        let found = divergence(lifecycle::replay::<Attempt>(&entry, &trace));

        // then
        assert_eq!(
            (found.step, found.fields.as_slice()),
            (index, [observed].as_slice()),
            "{script} a.{field}: {found}"
        );
    }
}

#[test]
fn should_fail_the_replay_when_a_trace_is_longer_than_its_manifest_allows() {
    // given
    let manifest = regression();
    let (mut entry, trace) = load(&manifest, "happyPath");
    entry.max_steps = trace.states.len() - 2;

    // when
    let result = lifecycle::replay::<Attempt>(&entry, &trace);

    // then
    assert!(
        matches!(
            result,
            Err(ReplayError::Trace {
                error: itf::TraceError::Length { .. },
                ..
            })
        ),
        "{result:?}"
    );
}

#[test]
fn should_fail_the_replay_when_the_model_takes_an_action_the_driver_does_not_map() {
    // given
    let manifest = regression();
    let (entry, mut trace) = load(&manifest, "happyPath");
    trace.states[1].action = "teleport".to_owned();

    // when
    let result = lifecycle::replay::<Attempt>(&entry, &trace);

    // then
    assert!(
        matches!(&result, Err(ReplayError::Driver { step: 1, .. })),
        "{result:?}"
    );
}

#[test]
fn should_compare_the_initial_state_when_the_model_starts_elsewhere() {
    // given
    let manifest = regression();
    let (entry, mut trace) = load(&manifest, "happyPath");
    edit(&mut trace, 0, "epoch", Value::Int(3));

    // when
    let found = divergence(lifecycle::replay::<Attempt>(&entry, &trace));

    // then
    assert_eq!(found.step, 0);
    assert_eq!(found.action, "tinit");
    assert_eq!(found.fields, ["epoch"]);
}

#[test]
fn should_classify_a_divergence_as_known_only_when_its_action_fields_and_values_match() {
    // given: the I21 mutant's divergence, and an entry that names it
    let manifest = regression();
    let (entry, trace) = load(&manifest, "retirementWaitsForDeregistration");
    let found = divergence(lifecycle::replay::<RetiresAtOnce>(&entry, &trace));
    let list = [KnownDivergence {
        id: "retires-at-once",
        action: "requestRetirement",
        fields: &["phase", "retire_requested"],
        pins: &[("phase", "Listening", "Retiring")],
        regression: "retirementWaitsForDeregistration",
        summary: "a test's own entry",
    }];
    let mut other_value = found.clone();
    other_value.actual.set("phase", "Deleted");
    let mut other_field = found.clone();
    other_field.fields.push("tries");
    let mut other_action = found.clone();
    other_action.action = "bindJob".to_owned();

    // when
    let classified = [&found, &other_value, &other_field, &other_action]
        .map(|d| lifecycle::known_in(&list, d).map(|k| k.id));

    // then
    assert_eq!(classified, [Some("retires-at-once"), None, None, None]);
    assert_eq!(lifecycle::known(&found), None);
}
