//! A placement whose directive the host declined waits, in the journal and over a restart, and is
//! tried again (CP-26, `formal/placement.qnt`).

use mayfly_control_domain::placement::{PlacementState, WaitReason};
use mayfly_domain::Epoch;
use mayfly_protocol::{RefusalReason, ResourceDimension};

use super::restart::{FirstRun, first_run_with, instance};
use super::*;

const NO_ROOM: RefusalReason = RefusalReason::InsufficientResources {
    dimension: ResourceDimension::Memory,
};

fn placement(store: &FleetStore) -> PlacementState {
    block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"))
}

/// Answers `directive` with a refusal for `reason`.
fn declines(first: &FirstRun<'_>, n: u128, directive: DirectiveId, reason: RefusalReason) {
    let refused = answer(n, directive, ObservationKind::DirectiveRefused { reason });
    block_on(first.inbox.record(&refused)).unwrap_or_else(|e| panic!("{e}"));
}

/// Whether a pass issues what is due.
fn issues(first: &FirstRun<'_>) -> bool {
    let report = block_on(first.manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let mut accepted = report.accepted.iter();
    accepted.any(|a| matches!(a, PlacementAction::Issue { .. }))
}

#[test]
fn should_build_after_the_delay_when_the_host_declined() {
    for (reason, waits_for) in [
        (NO_ROOM, WaitReason::InsufficientResources),
        (RefusalReason::Busy, WaitReason::Busy),
        (RefusalReason::SafeMode, WaitReason::SafeMode),
        (RefusalReason::DeadlineExpired, WaitReason::DeadlineExpired),
    ] {
        // given: a build sent
        let journal = MemoryJournal::new();
        let clock = FakeClock::at(T0);
        let store = store(&journal, &clock);
        let _world = world(&store);
        let first = first_run_with(&store, &journal, PlacementIndex::default());
        let build = first.materialise();

        // when
        declines(&first, 2, build, reason);
        let declined = placement(&store);
        let pass = block_on(first.manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
        clock.advance(wait_delay(1));
        let after_the_delay = issues(&first);

        // then: nothing failed, and the manager knows when to look again
        assert_eq!(declined.phase, PlacementPhase::Pulled);
        assert_eq!(declined.failure, None);
        assert_eq!(declined.waiting.map(|w| w.reason), Some(waits_for));
        assert_eq!(pass.accepted, Vec::new());
        assert_eq!(
            pass.next_due,
            Some(Millis::new(T0.get() + wait_delay(1).get()))
        );
        assert!(after_the_delay);
    }
}

#[test]
fn should_build_at_once_when_a_newer_report_shows_room() {
    // given: a build declined for want of memory on a host that reported 8 GiB
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = world(&store);
    world.report(&HostId::sample(), report(8, 0, 8));
    let first = first_run_with(&store, &journal, PlacementIndex::default());
    let build = first.materialise();
    declines(&first, 2, build, NO_ROOM);
    let under_the_same = issues(&first);

    // when: a report with as much, then one with more
    world.report(&HostId::sample(), report(8, 0, 8));
    let with_as_much = issues(&first);
    world.report(&HostId::sample(), report(16, 0, 8));
    let with_more = issues(&first);

    // then
    assert_eq!(
        [under_the_same, with_as_much, with_more],
        [false, false, true]
    );
}

#[test]
fn should_try_once_after_a_restart_when_the_report_shows_room() {
    // given: a build declined for want of memory in the first run
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let first = first_run_with(&store, &journal, PlacementIndex::default());
    let build = first.materialise();
    declines(&first, 2, build, NO_ROOM);
    let next_run = Epoch::new(EPOCH.get() + 1);
    let manager = PlacementManager::new(
        &store,
        &journal,
        PlacementConfig::new(next_run),
        mayfly_control::delivery::Kicks::new(8),
        PlacementIndex::default(),
    );
    let pass = || block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // when: a pass under the ended run's report, and one under the new run's first
    let before = pass().accepted;
    let command = mayfly_control_domain::Command::new(
        CommandId::from_u128(0xE54),
        T0,
        next_run,
        Actor::Automation { policy: "inbox" },
        HostCommand::RecordCapacityReport {
            report_id: 1,
            capacity: report(64, 0, 8),
        },
    );
    let request = mayfly_control::store::SaveRequest::new(HostId::sample().as_str(), command);
    let _ = block_on(store.execute::<Host>(request)).unwrap_or_else(|e| panic!("{e}"));
    let after = pass().accepted;

    // then
    assert_eq!(before, Vec::new());
    assert!(
        matches!(after.as_slice(), [PlacementAction::Issue { .. }]),
        "{after:?}"
    );
}
