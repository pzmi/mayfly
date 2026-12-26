//! The quarantine driver over the committed regression traces (conformance level, ver §2 and
//! §6.2): each replays against the real policies, and a policy with one rule changed is caught
//! at the step, action and field where it first differs (item 7). The first two are the
//! mutants 26 and 27 of ver §9.

use std::path::PathBuf;

use mayfly_conformance::itf;
use mayfly_conformance::manifest;
use mayfly_conformance::quarantine::{self, AFTER, Real, Rules};
use mayfly_conformance::replay::{Divergence, DriverError, ReplayError, Replayed};
use mayfly_control::delivery::ConsumerError;
use mayfly_control::quarantine::Escalation;
use mayfly_control::unknown::UnknownWatch;
use mayfly_control_domain::Actor;
use mayfly_control_domain::attempt::{Attempt, AttemptCommand, QuarantineReason};
use mayfly_control_domain::operations::quarantine::{
    CasePhase, EscalationLevel, Holds, QuarantineCase, QuarantineCaseCommand,
};
use mayfly_domain::AttemptId;
use mayfly_testkit::attempts::instance;
use mayfly_testkit::block_on;
use mayfly_testkit::fleet::EPOCH;
use mayfly_testkit::held::{HeldAttempts, OPERATOR};

const POLICY: Actor = Actor::Automation {
    policy: "quarantine_policy",
};

fn replay<P: Rules>(step: &str) -> Result<Replayed, ReplayError> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../formal/traces/regression/manifest.toml");
    let manifest = manifest::load(&path).unwrap_or_else(|e| panic!("{e}"));
    let entry = manifest
        .entries
        .iter()
        .find(|e| e.model_name() == "quarantine" && e.step == step)
        .unwrap_or_else(|| panic!("no regression trace {step}"));
    let text = std::fs::read_to_string(manifest.path_of(entry)).unwrap_or_else(|e| panic!("{e}"));
    let trace = itf::parse(&text).unwrap_or_else(|e| panic!("{e}"));
    quarantine::replay::<P>(entry, &trace)
}

fn divergence(result: Result<Replayed, ReplayError>) -> Divergence {
    match result {
        Err(ReplayError::Divergence(d)) => *d,
        other => panic!("expected a divergence, got {other:?}"),
    }
}

/// Retires the attempt of a case that reached the page, in the operator's name: under its own the
/// aggregate refuses it.
struct RetiresAtTheCap;

impl Rules for RetiresAtTheCap {
    fn escalate(kit: &mut HeldAttempts) -> Result<(), DriverError> {
        Real::escalate(kit)?;
        for n in [1, 2] {
            if kit.case(n).escalation == Some(EscalationLevel::Page) {
                kit.world.save::<Attempt>(
                    &instance(n),
                    OPERATOR,
                    AttemptCommand::ResolveQuarantine,
                );
            }
        }
        Ok(())
    }
}

/// Calls an unknown effect answered when it asks for the second time.
struct AssertsAnOutcome;

impl Rules for AssertsAnOutcome {
    fn watch(kit: &mut HeldAttempts, watch: &UnknownWatch) -> Result<bool, DriverError> {
        let ask = Real::watch(kit, watch)?;
        if kit.now().get() >= mayfly_testkit::fleet::T0.get() + 2 * quarantine::TICK.get() {
            kit.answer_late(1);
        }
        Ok(ask)
    }
}

/// Opens a case whenever a held attempt has no open one.
struct OpensWithoutAReceipt;

impl Rules for OpensWithoutAReceipt {
    fn deliver(kit: &mut HeldAttempts, n: u128) -> Result<(), ConsumerError> {
        if kit.is_held(n) && !matches!(kit.case(n).phase, CasePhase::Open | CasePhase::Inspected) {
            kit.world.save::<QuarantineCase>(
                &instance(n),
                POLICY,
                QuarantineCaseCommand::OpenCase {
                    attempt_id: AttemptId::from_u128(n),
                    reason: QuarantineReason::ForensicRetention,
                    instance_id: kit.attempt(n).instance_id,
                    holds: Holds {
                        disk_bytes: 1,
                        memory_bytes: None,
                        macos_guest: true,
                    },
                    evidence: Vec::new(),
                },
            );
        }
        Ok(())
    }
}

/// Never raises a case past the ticket.
struct StopsAtTheTicket;

impl Rules for StopsAtTheTicket {
    fn escalate(kit: &mut HeldAttempts) -> Result<(), DriverError> {
        let after = mayfly_control_domain::operations::quarantine::EscalateAfter {
            page: mayfly_domain::Millis::new(u64::MAX),
            ..AFTER
        };
        block_on(Escalation::new(kit.store(), EPOCH, after).pass())
            .map(|_| ())
            .map_err(|e| DriverError::Harness(e.to_string()))
    }
}

#[test]
fn should_replay_every_committed_quarantine_trace_when_the_policies_conform() {
    for step in [
        "keptWhateverTheTime",
        "unknownUntilObserved",
        "releasedOnProof",
        "deletedByTheOperator",
        "givenUp",
    ] {
        // given: a committed script

        // when
        let replayed = replay::<Real>(step);

        // then
        assert!(replayed.is_ok(), "{step}: {replayed:?}");
    }
}

/// Mutant 26 (ver §9).
#[test]
fn should_diverge_at_the_page_when_a_cap_retires_a_quarantined_vm() {
    // given: a VM quarantined past the last level

    // when
    let found = divergence(replay::<RetiresAtTheCap>("keptWhateverTheTime"));

    // then
    assert_eq!((found.step, found.action.as_str()), (13, "escalates"));
    assert_eq!(found.fields, ["phase_1"], "{found}");
}

/// Mutant 27 (ver §9).
#[test]
fn should_diverge_at_the_ask_when_a_watch_asserts_an_outcome() {
    // given: an effect no listing answers

    // when
    let found = divergence(replay::<AssertsAnOutcome>("unknownUntilObserved"));

    // then
    assert_eq!((found.step, found.action.as_str()), (7, "watches"));
    assert!(found.fields.contains(&"unknown_since_1"), "{found}");
}

#[test]
fn should_diverge_after_the_keep_when_a_redelivery_has_no_receipt() {
    // given: a kept VM whose quarantine is delivered again

    // when
    let found = divergence(replay::<OpensWithoutAReceipt>("deletedByTheOperator"));

    // then
    assert_eq!((found.step, found.action.as_str()), (8, "deliver"));
    assert!(found.fields.contains(&"case_2"), "{found}");
}

#[test]
fn should_diverge_at_the_page_when_a_case_stops_at_the_ticket() {
    // given: a VM quarantined past the last level

    // when
    let found = divergence(replay::<StopsAtTheTicket>("keptWhateverTheTime"));

    // then
    assert_eq!((found.step, found.action.as_str()), (13, "escalates"));
    assert_eq!(found.fields, ["case_1"], "{found}");
}
