//! The breaker driver over the committed regression traces (conformance level, ver §2 and
//! §6.2): each replays against the real breaker policy, and a policy with one rule changed is
//! caught at the step, action and field where it first differs (item 7).

use std::path::PathBuf;

use mayfly_conformance::breaker::{self, PolicyLike, Real};
use mayfly_conformance::itf;
use mayfly_conformance::manifest;
use mayfly_conformance::replay::{Divergence, ReplayError, Replayed};
use mayfly_control::delivery::{Consumer, ConsumerError, Delivery};
use mayfly_control::journal::Journal as _;
use mayfly_control::store::{SaveRequest, decode_event};
use mayfly_control_domain::attempt::{Attempt, AttemptEvent, RetireReason, Stage};
use mayfly_control_domain::pool::{Pool, PoolCommand};
use mayfly_control_domain::{Actor, Aggregate as _, Command};
use mayfly_domain::CommandId;
use mayfly_testkit::fleet::{EPOCH, FleetStore};

fn replay<P: PolicyLike>(step: &str) -> Result<Replayed, ReplayError> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../formal/traces/regression/manifest.toml");
    let manifest = manifest::load(&path).unwrap_or_else(|e| panic!("{e}"));
    let entry = manifest
        .entries
        .iter()
        .find(|e| e.model_name() == "breaker" && e.step == step)
        .unwrap_or_else(|| panic!("no regression trace {step}"));
    let text = std::fs::read_to_string(manifest.path_of(entry)).unwrap_or_else(|e| panic!("{e}"));
    let trace = itf::parse(&text).unwrap_or_else(|e| panic!("{e}"));
    breaker::replay::<P>(entry, &trace)
}

fn divergence(result: Result<Replayed, ReplayError>) -> Divergence {
    match result {
        Err(ReplayError::Divergence(d)) => *d,
        other => panic!("expected a divergence, got {other:?}"),
    }
}

/// A policy that counts every `vm_stopped` end of an attempt whose folded state shows an exit,
/// and never asks the registration for a job. It counts what the host declined and a
/// quarantined VM's vanish, never a launch, and a failure however old; `BY_EVENT` derives its command's id from the
/// event, as the real one does, or else mints one per delivery.
struct Naive<'s, const BY_EVENT: bool>(&'s FleetStore);

struct FoldedExit;
struct NoReceipt;

impl PolicyLike for FoldedExit {
    fn over(store: &FleetStore) -> impl Consumer {
        Naive::<true>(store)
    }
}

impl PolicyLike for NoReceipt {
    fn over(store: &FleetStore) -> impl Consumer {
        Naive::<false>(store)
    }
}

impl<const BY_EVENT: bool> Consumer for Naive<'_, BY_EVENT> {
    const NAME: &'static str = "breaker_policy";

    async fn handle(&self, delivery: Delivery<'_>) -> Result<(), ConsumerError> {
        let event = delivery.event;
        let unreadable = |_| ConsumerError::new("attempt_unreadable");
        let history: Vec<AttemptEvent> = self
            .0
            .journal()
            .read_stream(&event.stream, None, Some(event.revision))
            .await
            .map_err(unreadable)?
            .iter()
            .filter_map(|e| decode_event(e).ok())
            .collect();
        let state = history.iter().fold(Attempt::initial(), Attempt::evolve);
        let fails = match history.last() {
            Some(AttemptEvent::AttemptRetired(e)) => {
                e.reason == RetireReason::StageFailed
                    || (e.reason == RetireReason::VmStopped && state.runner_exited)
            }
            Some(AttemptEvent::GuestRejected(_) | AttemptEvent::VmVanished(_)) => true,
            _ => false,
        };
        let Some(identity) = state.identity.filter(|_| fails) else {
            return Ok(());
        };
        let pool = self
            .0
            .load_with_head::<Pool>(identity.pool.as_str())
            .await
            .map_err(|_| ConsumerError::new("pool_unreadable"))?;
        let salt = if BY_EVENT {
            0
        } else {
            u128::from(pool.1.map_or(0, |head| head.get())) + 1
        };
        let command = Command::new(
            CommandId::from_u128(event.event_id.as_u128() ^ salt),
            event.recorded_at,
            EPOCH,
            Actor::Automation { policy: "naive" },
            PoolCommand::CountAttemptFailure {
                attempt_id: identity.attempt_id,
                digest: identity.image_digest,
                stage: Stage::Verify,
                at: event.recorded_at,
            },
        );
        self.0
            .execute::<Pool>(SaveRequest::new(&identity.pool, command))
            .await
            .map(|_| ())
            .map_err(|_| ConsumerError::new("save_failed"))
    }
}

#[test]
fn should_replay_every_committed_breaker_trace_when_the_policy_conforms() {
    for step in [
        "unboundExitsTrip",
        "vanishesTripOnce",
        "otherEndsDoNotCount",
        "outOfOrderDoesNotTrip",
        "onlyWhatFailedCounts",
        "onlyATriedLaunchCounts",
        "anExpiredTryDoesNotCount",
        "configsLostInTheirSessionTrip",
        "unknownLaunchesTrip",
        "unansweredLaunchesTrip",
        "cutOffLaunchesTrip",
        "anAnsweredLeakDoesNotCount",
        "aCountStandsWhenReadLate",
        "oldOnesDoNotTrip",
        "hungGuestsTrip",
    ] {
        // given: a committed script

        // when
        let replayed = replay::<Real>(step);

        // then
        assert!(replayed.is_ok(), "{step}: {replayed:?}");
    }
}

#[test]
fn should_diverge_at_the_first_wrong_count_when_the_policy_reads_the_folded_exit() {
    // given: a job read late, a drain and recovery's request, each with an exit in the state

    // when
    let found = divergence(replay::<FoldedExit>("otherEndsDoNotCount"));

    // then: the delivery of the first attempt's retirement
    assert_eq!((found.step, found.action.as_str()), (16, "deliver"));
    assert!(found.fields.contains(&"counted_1"), "{found}");
}

#[test]
fn should_diverge_after_the_reset_when_a_redelivery_has_no_receipt() {
    // given: a breaker tripped, an operator's reset, and the event that tripped it again

    // when
    let found = divergence(replay::<NoReceipt>("vanishesTripOnce"));

    // then
    assert_eq!((found.step, found.action.as_str()), (9, "deliver"));
    assert!(found.fields.contains(&"counted_2"), "{found}");
}

#[test]
fn should_diverge_at_the_changed_rule_when_the_policy_ignores_what_the_stream_says() {
    // given: a stage the host declined, a launch that failed, one of unknown outcome, failures read
    // too late, a try that expired before it started, and configs lost in their own session
    let cases = [
        ("onlyWhatFailedCounts", 5, "counted_1"),
        ("onlyATriedLaunchCounts", 5, "counted_2"),
        ("unknownLaunchesTrip", 17, "counted_1"),
        ("oldOnesDoNotTrip", 7, "counted_2"),
        ("anExpiredTryDoesNotCount", 4, "counted_1"),
        ("configsLostInTheirSessionTrip", 5, "counted_2"),
    ];

    for (script, step, field) in cases {
        // when
        let found = divergence(replay::<FoldedExit>(script));

        // then
        assert_eq!((found.step, found.action.as_str()), (step, "deliver"));
        assert!(found.fields.contains(&field), "{script}: {found}");
    }
}
