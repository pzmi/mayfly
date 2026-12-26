//! The reconciler over the in-memory store (component level, CP-03): a pass reads the fleet
//! through the projections and issues its commands through `AggregateStore`; its timer and
//! kicks, its idempotent ids, its hysteresis, its reading of a data-plane refusal, P2's starts
//! (CP-10), and the seeded simulation that checks the invariants it must keep.

use mayfly_control::delivery::Kicks;
use mayfly_control::journal::{
    Appended, AppendedStream, Journal as _, StoredKind, StreamId, StreamRevision,
};
use mayfly_control::projection::views::Attempts;
use mayfly_control::queries;
use mayfly_control::reconciler::{PassReport, Reconciler, ReconcilerConfig, kick_prepared};
use mayfly_control::store::{Clock, Committed, SaveRequest, stream_of};
use mayfly_control_domain::attempt::{Attempt, Fact, GuestOs, Phase, RefusalReason, RetireReason};
use mayfly_control_domain::demand::WireMode;
use mayfly_control_domain::host::{Host, HostCommand, ReleaseEvidence};
use mayfly_control_domain::pool::{Pool, PoolCommand};
use mayfly_control_domain::reconcile::{Pass, PassCommand, PassInputs, plan_pass};
use mayfly_control_domain::registration::RunnerRegistration;
use mayfly_control_domain::{Actor, Command};
use mayfly_domain::{
    AttemptId, CommandId, Epoch, EventId, HostId, ImageDigest, Millis, PoolName, Sample,
};
use mayfly_testkit::block_on;
use mayfly_testkit::clock::FakeClock;
use mayfly_testkit::fleet::{
    EPOCH, FleetStore, LaggedReads, PoolSpec, SimOptions, T0, World, report, simulate,
    simulate_with, store,
};
use mayfly_testkit::journal::MemoryJournal;

const MINUTE: u64 = 60_000;

fn lin() -> PoolName {
    PoolName::new("lin").unwrap_or_else(|e| panic!("{e}"))
}

fn h1() -> HostId {
    HostId::new("h1").unwrap_or_else(|e| panic!("{e}"))
}

fn spec(min_prepared: u32) -> PoolSpec {
    PoolSpec {
        name: lin(),
        os: GuestOs::Linux,
        memory_gib: 4,
        max_running: 4,
        min_prepared,
        breaker: 3,
    }
}

/// A fleet of one 32 GiB host and the `lin` pool.
fn fleet(store: &FleetStore, min_prepared: u32) -> World<'_> {
    let mut world = World::new(store);
    world.register_host("h1", report(32, 0, 8));
    world.configure_pool(spec(min_prepared));
    world
}

fn reserved(commands: &[PassCommand]) -> Vec<String> {
    commands
        .iter()
        .filter_map(|c| match c {
            PassCommand::ReserveSlot { host_id, pool, .. } => Some(format!("{host_id}/{pool}")),
            _ => None,
        })
        .collect()
}

fn retired(commands: &[PassCommand]) -> Vec<RetireReason> {
    commands
        .iter()
        .filter_map(|c| match c {
            PassCommand::Retire { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect()
}

/// The image the pool is repinned to, materialised on no host until placed.
fn other_image() -> ImageDigest {
    ImageDigest::new(&format!("sha256:{}", "b".repeat(64))).unwrap_or_else(|e| panic!("{e}"))
}

/// Pins the pool to [`other_image`] (its base on no host) and applies its terms.
fn repin_unplaced(world: &mut World<'_>) {
    let _ = world.command::<Pool>(
        lin().as_str(),
        Actor::Automation { policy: "image" },
        PoolCommand::PinImage {
            digest: other_image(),
            verified_ref: Some(EventId::from_u128(8)),
        },
    );
    world.apply_terms(&lin());
}

/// Pauses the pool, so a pass starts none of its reservations (CP-10), and applies its terms.
fn pause(world: &mut World<'_>) {
    let _ = world.command::<Pool>(
        lin().as_str(),
        Actor::Operator { uid: 501 },
        PoolCommand::PausePool,
    );
    world.apply_terms(&lin());
}

fn started(commands: &[PassCommand]) -> Vec<AttemptId> {
    commands
        .iter()
        .filter_map(|c| match c {
            PassCommand::Start { attempt_id, .. } => Some(*attempt_id),
            _ => None,
        })
        .collect()
}

fn released(commands: &[PassCommand]) -> Vec<AttemptId> {
    commands
        .iter()
        .filter_map(|c| match c {
            PassCommand::ReleaseSlot { attempt_id, .. } => Some(*attempt_id),
            _ => None,
        })
        .collect()
}

/// How many `AttemptStarted` the attempt's stream holds.
fn starts_recorded(journal: &MemoryJournal, attempt: AttemptId) -> usize {
    let stream = stream_of::<Attempt>(&attempt.to_string()).unwrap_or_else(|e| panic!("{e}"));
    block_on(journal.read_stream(&stream, None, None))
        .unwrap_or_default()
        .iter()
        .filter(|e| e.kind.event_type == "attempt_started")
        .count()
}

/// Starts every reservation and drives each attempt to `Prepared` (P2, P6 and the data
/// plane's answers).
fn prepare_all(world: &mut World<'_>) {
    for (host, attempt) in world.unstarted() {
        world.start(&host, attempt);
    }
    for (_, attempt) in world.leased_attempts() {
        for _ in 0..12 {
            if world.attempt(attempt).phase == Phase::Prepared {
                break;
            }
            world.progress(attempt, None);
        }
    }
}

#[test]
fn should_reserve_for_trusted_jobs_when_a_pass_reads_the_fleet() {
    // given
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 3);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );

    // when
    let report = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: three reservations, and the scale set told the pool's carve-out
    assert_eq!(reserved(&report.accepted), vec!["h1/lin"; 3]);
    assert!(report.refused.is_empty(), "{:?}", report.refused);
    assert_eq!(world.host(&h1()).leases.len(), 3);
    let capacity = world.scale_set(&lin()).capacity;
    assert_eq!((capacity.deliverable, capacity.reported_max), (4, 4));
    assert_eq!(capacity.mode, WireMode::Open);
}

#[test]
fn should_reserve_nothing_twice_when_a_pass_is_repeated_over_the_same_revisions() {
    // given: two stores with the same history
    let reserve_once = || {
        let journal = MemoryJournal::new();
        let clock = FakeClock::at(T0);
        let store = store(&journal, &clock);
        let mut world = fleet(&store, 0);
        world.trusted_jobs(&lin(), 2);
        let reconciler = Reconciler::new(
            &store,
            &journal,
            ReconcilerConfig::new(EPOCH),
            Kicks::new(8),
        );
        let first = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
        let again = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
        let leases: Vec<AttemptId> = world.host(&h1()).leases.keys().copied().collect();
        (first, again, leases)
    };

    // when
    let (first, again, leases) = reserve_once();
    let (_, _, other) = reserve_once();

    // then: the second pass reserves nothing more, and the same revisions name the same
    // attempts (P5's key: a racing pass is answered by the receipts)
    assert_eq!(reserved(&first.accepted).len(), 2);
    assert!(reserved(&again.pass.commands).is_empty());
    assert_eq!(leases.len(), 2);
    assert_eq!(leases, other);
}

#[test]
fn should_reserve_only_for_the_job_its_lookup_trusts_when_three_are_assigned() {
    // given: three jobs assigned, none looked up yet
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    let jobs = world.assign_jobs(&lin(), 3);
    // a reconciler per pass: a restart between any two of them changes nothing
    let pass = || {
        let config = ReconcilerConfig::new(EPOCH);
        let reconciler = Reconciler::new(&store, &journal, config, Kicks::new(8));
        block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"))
    };

    // when: a pass; one job is a fork's, then a pass; one is trusted, then two passes
    let pending = pass();
    world.look_up(&lin(), &jobs[0], false);
    let refused = pass();
    world.look_up(&lin(), &jobs[1], true);
    let trusted = pass();
    let again = pass();

    // then: one VM, for the trusted job, though GitHub counts three
    assert_eq!(
        world
            .scale_set(&lin())
            .statistics
            .map(|s| s.total_assigned_jobs),
        Some(3)
    );
    assert!(reserved(&pending.pass.commands).is_empty(), "{pending:?}");
    assert!(reserved(&refused.pass.commands).is_empty(), "{refused:?}");
    assert_eq!(reserved(&trusted.accepted), vec!["h1/lin"]);
    assert!(reserved(&again.pass.commands).is_empty(), "{again:?}");
}

#[test]
fn should_reserve_nothing_when_the_job_leaves_between_the_read_and_the_reservation() {
    // given: a trusted job; a pass reads the fleet (the capture `LaggedReads::new` takes), then
    // the job is cancelled, its capacity input settled before
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    let settle = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    block_on(settle.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let jobs = world.trusted_jobs(&lin(), 1);
    let behind = LaggedReads::new(&journal, 1);
    let stale = Reconciler::new(&store, &behind, ReconcilerConfig::new(EPOCH), Kicks::new(8));
    world.cancel_jobs(&lin(), &jobs);

    // when
    let report = block_on(stale.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: planned from the stale read, not decided: no VM for a job that is gone
    assert_eq!(reserved(&report.pass.commands), vec!["h1/lin"]);
    assert!(reserved(&report.accepted).is_empty());
    assert!(
        report
            .failed
            .iter()
            .any(|(c, code)| matches!(c, PassCommand::ReserveSlot { .. }) && *code == "conflict"),
        "{report:?}"
    );
    assert!(world.host(&h1()).leases.is_empty());
}

/// [`plan_pass`] with no room on h1: what a pass that takes h2 first plans.
fn without_h1(inputs: &PassInputs) -> Pass {
    let mut inputs = inputs.clone();
    inputs.hosts.retain(|h| h.host_id != h1());
    plan_pass(&inputs)
}

/// The reservations a pass planned that conflicted.
fn conflicts(report: &PassReport) -> usize {
    report
        .failed
        .iter()
        .filter(|(c, code)| matches!(c, PassCommand::ReserveSlot { .. }) && *code == "conflict")
        .count()
}

/// The `lin` pool with one trusted job over `hosts`, beside a pool nothing asks for, every
/// capacity input settled before the job came.
fn one_job<'s>(store: &'s FleetStore, journal: &MemoryJournal, hosts: &[&str]) -> World<'s> {
    let mut world = World::new(store);
    for host in hosts {
        world.register_host(host, report(32, 0, 8));
    }
    world.configure_pool(spec(0));
    world.configure_pool(PoolSpec {
        name: other(),
        ..spec(0)
    });
    pass(store, journal);
    world.trusted_jobs(&lin(), 1);
    world
}

fn other() -> PoolName {
    PoolName::new("other").unwrap_or_else(|e| panic!("{e}"))
}

fn pass(store: &FleetStore, journal: &MemoryJournal) -> PassReport {
    let reconciler = Reconciler::new(store, journal, ReconcilerConfig::new(EPOCH), Kicks::new(8));
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"))
}

/// Pauses `pool` and applies its terms on no host: only its own stream moves.
fn pause_unapplied(world: &mut World<'_>, pool: &PoolName) {
    world
        .command::<Pool>(
            pool.as_str(),
            Actor::Operator { uid: 501 },
            PoolCommand::PausePool,
        )
        .unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn should_reserve_and_advertise_nothing_when_admission_is_held_closed() {
    // given: a trusted job and a host with room, admission held closed by this process
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    let pass = || block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let advertised = |commands: &[PassCommand]| {
        commands.iter().find_map(|c| match c {
            PassCommand::ApplyCapacity { pool, capacity } if *pool == lin() => {
                Some(capacity.reported_max)
            }
            _ => None,
        })
    };
    reconciler.set_closed(true);

    // when: a pass while held, and one once lifted
    let held = pass().accepted;
    reconciler.set_closed(false);
    let lifted = pass().accepted;

    // then: the scale set's input says nothing more than it did, nothing
    assert_eq!(reserved(&held), Vec::<String>::new(), "{held:?}");
    assert_eq!(advertised(&held).unwrap_or(0), 0, "{held:?}");
    assert_eq!(reserved(&lifted), vec!["h1/lin"]);
    assert!(advertised(&lifted).is_some_and(|max| max > 0), "{lifted:?}");
}

#[test]
fn should_advertise_no_prepared_vm_when_the_closing_is_not_yet_lifted() {
    // given: one trusted job and its VM prepared, the scale set already told of it
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    let pass = || block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    pass();
    prepare_all(&mut world);
    let told = |world: &World<'_>| {
        let capacity = world.scale_set(&lin()).capacity;
        (capacity.deliverable, capacity.reported_max, capacity.mode)
    };
    let before = told(&world);
    let applies = |report: &PassReport| {
        report
            .accepted
            .iter()
            .any(|c| matches!(c, PassCommand::ApplyCapacity { .. }))
    };
    let activates = |report: &PassReport| {
        report
            .accepted
            .iter()
            .any(|c| matches!(c, PassCommand::Activate { .. }))
    };
    reconciler.set_closed(true);

    // when: two passes while held, and one once lifted
    let held = pass();
    let zero = told(&world);
    let again = pass();
    reconciler.set_closed(false);
    let lifted = pass();

    // then
    assert!(before.1 > 0, "{before:?}");
    assert_eq!(zero, (0, 0, WireMode::Open), "{held:?}");
    assert!(
        !activates(&held) && !activates(&again),
        "{held:?} {again:?}"
    );
    assert!(!applies(&again), "{again:?}");
    assert_eq!(told(&world), before);
    assert!(activates(&lifted), "{lifted:?}");
}

#[test]
fn should_reserve_no_second_vm_when_a_racing_pass_reserved_on_the_same_host() {
    // given: one trusted job; a pass reads the fleet, then the other pool moves, so another pass
    // plans the same reservation under another id (the same revisions would be answered by its
    // receipt)
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = one_job(&store, &journal, &["h1"]);
    let behind = LaggedReads::new(&journal, 1);
    let racing = Reconciler::new(&store, &behind, ReconcilerConfig::new(EPOCH), Kicks::new(8));
    pause_unapplied(&mut world, &other());

    // when
    let first = pass(&store, &journal);
    let raced = block_on(racing.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: one VM; the first pass touched no stream the racing one reads but the host's (its
    // other command is the paused pool's capacity input)
    assert!(
        !first
            .accepted
            .iter()
            .any(|c| matches!(c, PassCommand::ApplyCapacity { pool, .. } if *pool == lin())),
        "{:?}",
        first.accepted
    );
    assert_eq!(reserved(&first.accepted), vec!["h1/lin"]);
    assert_eq!(reserved(&raced.pass.commands), vec!["h1/lin"]);
    assert_eq!(conflicts(&raced), 1, "{raced:?}");
    assert_eq!(world.host(&h1()).leases.len(), 1);
}

#[test]
fn should_reserve_no_second_vm_when_a_racing_pass_reserved_on_another_host() {
    // given: one trusted job, two hosts with room; a pass that takes h2 reads the fleet
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let world = one_job(&store, &journal, &["h1", "h2"]);
    let behind = LaggedReads::new(&journal, 1);
    let racing = Reconciler::new(
        &store,
        &behind,
        ReconcilerConfig {
            plan: |inputs| {
                let mut pass = without_h1(inputs);
                // its capacity input would count h2 alone and move the scale set first
                pass.commands
                    .retain(|c| matches!(c, PassCommand::ReserveSlot { .. }));
                pass
            },
            ..ReconcilerConfig::new(EPOCH)
        },
        Kicks::new(8),
    );

    // when: another pass reserves on h1 first
    let first = pass(&store, &journal);
    let raced = block_on(racing.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: one VM on the whole fleet
    let h2 = HostId::new("h2").unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(first.accepted.len(), 1, "{:?}", first.accepted);
    assert_eq!(reserved(&first.accepted), vec!["h1/lin"]);
    assert_eq!(reserved(&raced.pass.commands), vec!["h2/lin"]);
    assert_eq!(conflicts(&raced), 1, "{raced:?}");
    assert!(world.host(&h2).leases.is_empty());
}

#[test]
fn should_reserve_nothing_when_the_pool_changed_after_the_read() {
    // given: one trusted job; a pass reads the fleet, then the operator pauses the pool, its
    // terms on the host not applied yet
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = one_job(&store, &journal, &["h1"]);
    let behind = LaggedReads::new(&journal, 1);
    let stale = Reconciler::new(&store, &behind, ReconcilerConfig::new(EPOCH), Kicks::new(8));
    pause_unapplied(&mut world, &lin());

    // when
    let report = block_on(stale.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then
    assert_eq!(reserved(&report.pass.commands), vec!["h1/lin"]);
    assert_eq!(conflicts(&report), 1, "{report:?}");
    assert!(world.host(&h1()).leases.is_empty());
}

#[test]
fn should_reserve_nothing_when_the_breaker_tripped_before_the_terms_pass() {
    // given: one trusted job no VM serves, and a trip the host has not been told of: its terms
    // are still open, so it would take a reservation
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = one_job(&store, &journal, &["h1"]);
    world.trip_breaker(&lin());
    assert!(world.host(&h1()).pool_terms[&lin()].open);

    // when
    let report = pass(&store, &journal);

    // then
    assert!(reserved(&report.pass.commands).is_empty(), "{report:?}");
    assert!(world.host(&h1()).leases.is_empty());
}

#[test]
fn should_reserve_when_the_breaker_that_tripped_is_of_another_image_than_the_pin() {
    // given: a tripped image, and the pool since pinned to another one, placed on the host
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = one_job(&store, &journal, &["h1"]);
    world.trip_breaker(&lin());
    repin_unplaced(&mut world);
    world.place(&other_image());

    // when
    let report = pass(&store, &journal);

    // then
    assert_eq!(reserved(&report.pass.commands), vec!["h1/lin"]);
    assert_eq!(world.host(&h1()).leases.len(), 1);
}

#[test]
fn should_reserve_nothing_when_the_breaker_trips_between_the_read_and_the_reservation() {
    // given: a pass that read the fleet just before the trip
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = one_job(&store, &journal, &["h1"]);
    let behind = LaggedReads::new(&journal, 1);
    let stale = Reconciler::new(&store, &behind, ReconcilerConfig::new(EPOCH), Kicks::new(8));
    world.trip_breaker(&lin());

    // when
    let report = block_on(stale.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: planned from the stale read, refused at the save
    assert_eq!(reserved(&report.pass.commands), vec!["h1/lin"]);
    assert_eq!(conflicts(&report), 1, "{report:?}");
    assert!(world.host(&h1()).leases.is_empty());
}

#[test]
fn should_keep_a_prepared_vm_when_a_job_is_trusted_after_the_read() {
    // given: a prepared VM whose job was cancelled, surplus for the hysteresis; a pass reads the
    // fleet, then a new job is classified trusted
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    let jobs = world.trusted_jobs(&lin(), 1);
    pass(&store, &journal);
    prepare_all(&mut world);
    world.cancel_jobs(&lin(), &jobs);
    let behind = LaggedReads::new(&journal, 1);
    let reconciler = Reconciler::new(&store, &behind, ReconcilerConfig::new(EPOCH), Kicks::new(8));
    let run = || block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let seen = run();
    clock.advance(Millis::new(5 * MINUTE));
    world.trusted_jobs(&lin(), 1);

    // when: the pass runs on its earlier read, then one on the fleet as it is
    let raced = run();
    behind.capture();
    let next = run();

    // then: planned from the stale read, not decided; the VM serves the job
    assert!(retired(&seen.pass.commands).is_empty());
    assert_eq!(retired(&raced.pass.commands), vec![RetireReason::Surplus]);
    assert!(retired(&raced.accepted).is_empty(), "{raced:?}");
    assert!(retired(&next.pass.commands).is_empty());
    assert!(reserved(&next.pass.commands).is_empty());
    assert!(
        next.accepted
            .iter()
            .any(|c| matches!(c, PassCommand::Activate { .. })),
        "{next:?}"
    );
}

#[test]
fn should_pass_at_most_once_an_interval_when_no_relevant_stream_is_kicked() {
    // given
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = fleet(&store, 0);
    let kicks = Kicks::new(8);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        kicks.clone(),
    );
    let host = stream_of::<Host>("h1").unwrap_or_else(|e| panic!("{e}"));
    let attempt =
        stream_of::<mayfly_control_domain::attempt::Attempt>(&AttemptId::from_u128(10).to_string())
            .unwrap_or_else(|e| panic!("{e}"));

    // when
    let first = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    let idle = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    kicks.kick(&attempt);
    let not_relevant = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    kicks.kick(&host);
    let kicked = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    clock.advance(Millis::new(MINUTE - 1));
    let early = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    clock.advance(Millis::new(1));
    let due = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));

    // then
    assert!(first.is_some());
    assert!(idle.is_none());
    assert!(not_relevant.is_none());
    assert!(kicked.is_some());
    assert!(early.is_none());
    assert!(due.is_some());
    assert_eq!(
        reconciler.next_due(),
        Millis::new(store.clock().now().get() + MINUTE)
    );
}

#[test]
fn should_pass_at_once_when_an_attempt_becomes_prepared_and_not_on_its_other_events() {
    // given: a reconciler woken by its prepared kicks, fed as the composition root feeds them
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = fleet(&store, 0);
    let kicks = Kicks::new(8);
    let prepared = Kicks::new(8);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        kicks.clone(),
    )
    .with_prepared(prepared.clone());
    let attempt = stream_of::<Attempt>(&AttemptId::from_u128(10).to_string())
        .unwrap_or_else(|e| panic!("{e}"));
    let commit = |kind: &str| Committed {
        command_id: CommandId::from_u128(1),
        appended: Appended {
            streams: vec![AppendedStream {
                stream: attempt.clone(),
                first: StreamRevision::FIRST,
                last: StreamRevision::FIRST,
                event_ids: vec![EventId::from_u128(1)],
            }],
        },
        kinds: vec![StoredKind {
            event_type: kind.to_owned(),
            schema_version: 1,
        }],
    };
    let first = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));

    // when: an attempt records a directive, then becomes Prepared
    let issued = commit("directive_issued");
    kicks.kick(&attempt);
    kick_prepared(&prepared, &issued);
    let on_directive = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    let became_prepared = commit("attempt_prepared");
    kicks.kick(&attempt);
    kick_prepared(&prepared, &became_prepared);
    let on_prepared = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    let after = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));

    // then: only the Prepared event makes a pass due before the interval, once
    assert!(first.is_some());
    assert!(on_directive.is_none());
    assert!(on_prepared.is_some());
    assert!(after.is_none());
}

#[test]
fn should_pass_at_once_when_a_directive_is_refused() {
    // given: a clone issued, and a reconciler that has just passed, fed as the composition root
    // feeds it
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let prepared = Kicks::new(8);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    )
    .with_prepared(prepared.clone());
    let tick = || block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    let _ = tick();
    for (host, attempt) in world.unstarted() {
        world.start(&host, attempt);
    }
    let (_, attempt) = world.leased_attempts()[0].clone();
    world.progress(attempt, None);
    let before = tick();

    // when: the refusal is committed, and its event wakes the reconciler
    world.progress(attempt, Some(RefusalReason::InsufficientResources));
    let stream = stream_of::<Attempt>(&attempt.to_string()).unwrap_or_else(|e| panic!("{e}"));
    let refused = block_on(journal.read_stream(&stream, None, None))
        .unwrap_or_else(|e| panic!("{e}"))
        .into_iter()
        .find(|e| e.kind.event_type == "directive_refused")
        .unwrap_or_else(|| panic!("no refusal recorded"));
    let commit = Committed {
        command_id: CommandId::from_u128(1),
        appended: Appended {
            streams: vec![AppendedStream {
                stream,
                first: refused.revision,
                last: refused.revision,
                event_ids: vec![refused.event_id],
            }],
        },
        kinds: vec![refused.kind],
    };
    kick_prepared(&prepared, &commit);
    let woken = tick();

    // then: the interval has not passed, and the host is held
    assert!(before.is_none());
    assert!(woken.is_some());
    assert!(reconciler.holds(&h1()));
}

#[test]
fn should_pass_at_once_when_a_runner_is_given_its_job_or_exits() {
    // given: a reconciler woken by its prepared kicks, fed as the composition root feeds them
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = fleet(&store, 0);
    let kicks = Kicks::new(8);
    let prepared = Kicks::new(8);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        kicks.clone(),
    )
    .with_prepared(prepared.clone());
    let attempt = stream_of::<Attempt>(&AttemptId::from_u128(10).to_string())
        .unwrap_or_else(|e| panic!("{e}"));
    let registration = stream_of::<RunnerRegistration>(&AttemptId::from_u128(10).to_string())
        .unwrap_or_else(|e| panic!("{e}"));
    let commit_to = |stream: &StreamId, kind: &str| Committed {
        command_id: CommandId::from_u128(1),
        appended: Appended {
            streams: vec![AppendedStream {
                stream: stream.clone(),
                first: StreamRevision::FIRST,
                last: StreamRevision::FIRST,
                event_ids: vec![EventId::from_u128(1)],
            }],
        },
        kinds: vec![StoredKind {
            event_type: kind.to_owned(),
            schema_version: 1,
        }],
    };
    let commit = |kind: &str| commit_to(&attempt, kind);
    let first = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));

    // when: an attempt records a directive, then is given its job, then its runner exits
    let issued = commit("directive_issued");
    kicks.kick(&attempt);
    kick_prepared(&prepared, &issued);
    let on_directive = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    let job_bound = commit("job_bound");
    kicks.kick(&attempt);
    kick_prepared(&prepared, &job_bound);
    let on_job = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    let after = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    kick_prepared(&prepared, &commit("runner_exited"));
    let on_exit = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    kick_prepared(
        &prepared,
        &commit_to(&registration, "deregistration_refused_busy"),
    );
    let on_answer = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));
    kick_prepared(
        &prepared,
        &commit_to(&registration, "registration_consumed"),
    );
    let on_consumed = block_on(reconciler.tick()).unwrap_or_else(|e| panic!("{e}"));

    // then: the binding makes a pass due before the interval, once, and so do an exit and a job
    // its registration consumed, bound or not (CP-12): the runner serves no waiting job any more;
    // a registration's other events do not
    assert!(first.is_some());
    assert!(on_directive.is_none());
    assert!(on_job.is_some());
    assert!(after.is_none());
    assert!(on_exit.is_some());
    assert!(on_answer.is_none());
    assert!(on_consumed.is_some());
}

#[test]
fn should_start_a_reserved_lease_when_the_next_pass_runs() {
    // given: one job, reserved by a pass
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    let reserving = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let (_, attempt) = world.unstarted()[0].clone();

    // when
    let next = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let again = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: started from the host's lease on the pool's pin with the configured retry budget,
    // once; the pass that reserved it did not start it (it read no lease), the one after it
    // plans nothing more
    assert!(started(&reserving.pass.commands).is_empty());
    assert_eq!(started(&next.accepted), vec![attempt]);
    assert!(
        next.refused.is_empty() && next.failed.is_empty(),
        "{next:?}"
    );
    let identity = world
        .attempt(attempt)
        .identity
        .unwrap_or_else(|| panic!("not started"));
    assert_eq!(
        (
            identity.host_id,
            identity.image_digest,
            identity.retry_budget
        ),
        (h1(), ImageDigest::sample(), 2)
    );
    assert!(started(&again.pass.commands).is_empty());
    assert!(world.unstarted().is_empty());
    assert_eq!(starts_recorded(&journal, attempt), 1);
}

#[test]
fn should_start_once_when_a_stale_read_plans_the_start_again() {
    // given: a reservation the reconciler reads unstarted through projections it refreshes only
    // when told, started by a pass
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reads = LaggedReads::new(&journal, 1);
    let reconciler = Reconciler::new(&store, &reads, ReconcilerConfig::new(EPOCH), Kicks::new(8));
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    reads.capture();
    let (_, attempt) = world.unstarted()[0].clone();
    let first = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // when: a pass over the same stale read plans the start again
    let again = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: the receipt answers it; the attempt started once
    assert_eq!(started(&first.accepted), vec![attempt]);
    assert_eq!(started(&again.pass.commands), vec![attempt]);
    assert_eq!(started(&again.accepted), vec![attempt]);
    assert_eq!(starts_recorded(&journal, attempt), 1);
}

#[test]
fn should_start_a_lease_once_its_placement_materialises_when_its_pin_was_not_placed() {
    // given: a reservation read unstarted on the pin then placed, and the pool repinned to an
    // image whose base is on no host before the pass that would start it
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reads = LaggedReads::new(&journal, 1);
    let reconciler = Reconciler::new(&store, &reads, ReconcilerConfig::new(EPOCH), Kicks::new(8));
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    reads.capture();
    let (_, attempt) = world.unstarted()[0].clone();
    repin_unplaced(&mut world);

    // when: a pass plans the start from the stale read, a pass reads the new pin unplaced, and
    // a pass runs after the new pin's base is materialised
    let stale = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    reads.capture();
    let unplaced = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    world.place(&other_image());
    reads.capture();
    let placed = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: P2 started nothing on the unplaced pin and the lease was neither released nor
    // retried; the pass after the placement started it on the new pin
    let start = PassCommand::Start {
        host_id: h1(),
        attempt_id: attempt,
    };
    assert!(
        stale.failed.contains(&(start.clone(), "not_placed")),
        "{stale:?}"
    );
    assert!(started(&unplaced.pass.commands).is_empty());
    for pass in [&stale, &unplaced] {
        assert!(released(&pass.pass.commands).is_empty(), "{pass:?}");
    }
    assert!(placed.accepted.contains(&start), "{placed:?}");
    assert_eq!(
        world.attempt(attempt).identity.map(|i| i.image_digest),
        Some(other_image())
    );
    assert!(world.host(&h1()).leases.contains_key(&attempt));
}

#[test]
fn should_release_a_lease_after_the_start_grace_when_its_pin_is_never_placed() {
    // given: a reservation, then the pool repinned to an image whose base is on no host
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let (_, attempt) = world.unstarted()[0].clone();
    repin_unplaced(&mut world);

    // when: a pass within the start grace, and one past it
    let within = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    clock.advance(Millis::new(3 * MINUTE));
    let past = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: never started; held within the grace, released `attempt_never_started` after it
    assert!(started(&within.pass.commands).is_empty());
    assert!(released(&within.pass.commands).is_empty());
    assert!(past.accepted.contains(&PassCommand::ReleaseSlot {
        host_id: h1(),
        attempt_id: attempt,
        evidence: ReleaseEvidence::AttemptNeverStarted,
    }));
    assert!(started(&past.pass.commands).is_empty());
    assert!(!world.host(&h1()).leases.contains_key(&attempt));
    assert_eq!(starts_recorded(&journal, attempt), 0);
}

#[test]
fn should_retire_a_prepared_surplus_only_after_the_hysteresis_when_demand_drops() {
    // given: one trusted job, its VM prepared, then the job is cancelled
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    let jobs = world.trusted_jobs(&lin(), 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    prepare_all(&mut world);
    world.cancel_jobs(&lin(), &jobs);

    // when: passes when the surplus is seen, 4 minutes later and 5 minutes later
    let seen = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    clock.advance(Millis::new(4 * MINUTE));
    let early = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    clock.advance(Millis::new(MINUTE));
    let late = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then
    assert!(retired(&seen.accepted).is_empty());
    assert!(retired(&early.accepted).is_empty());
    assert_eq!(retired(&late.accepted), vec![RetireReason::Surplus]);
    let (_, attempt) = world.leased_attempts()[0].clone();
    assert_eq!(
        world.attempt(attempt).retire_reason,
        Some(RetireReason::Surplus)
    );
}

#[test]
fn should_ask_for_the_retirement_again_when_the_folder_was_away_and_the_run_restarted() {
    for cloned in [false, true] {
        // given: a VM for one job, whose Tart folder is away at its clone, or at its verification
        let journal = MemoryJournal::new();
        let clock = FakeClock::at(T0);
        let store = store(&journal, &clock);
        let mut world = fleet(&store, 0);
        let _ = world.trusted_jobs(&lin(), 1);
        let run = || {
            Reconciler::new(
                &store,
                &journal,
                ReconcilerConfig::new(EPOCH),
                Kicks::new(8),
            )
        };
        let first = run();
        block_on(first.run_pass()).unwrap_or_else(|e| panic!("{e}"));
        let (_, attempt) = world.unstarted()[0].clone();
        world.start(&h1(), attempt);
        world.progress(attempt, None);
        while cloned && world.attempt(attempt).phase != Phase::Verifying {
            world.progress(attempt, None);
        }
        if world.attempt(attempt).pending.is_none() {
            world.progress(attempt, None);
        }
        let pending = world.attempt(attempt).pending.map(|p| p.directive_id);
        let directive_id = pending.unwrap_or_else(|| panic!("nothing issued"));

        // when: its host drains while the question is still open; then the answer that nothing began, and,
        // for the clone, a listing; and a new run, which remembers nothing
        first.set_stopping(Some(h1()));
        let open = block_on(first.run_pass()).unwrap_or_else(|e| panic!("{e}"));
        world.observe(attempt, Fact::NotBegun { directive_id });
        if !cloned {
            world.observe(attempt, Fact::VmAbsent);
        }
        let second = run();
        second.set_stopping(Some(h1()));
        let asked = block_on(second.run_pass()).unwrap_or_else(|e| panic!("{e}"));

        // then
        assert_eq!(retired(&open.pass.commands), []);
        assert_eq!(retired(&asked.accepted), [RetireReason::Drain], "{asked:?}");
        assert_eq!(
            world.attempt(attempt).retire_reason,
            Some(RetireReason::Drain)
        );
    }
}

#[test]
fn should_retire_and_admit_nothing_on_its_host_when_the_run_stops() {
    // given: three reservations ahead of demand, two of them prepared and one not started
    // yet, and the host's own stream open (no drain recorded)
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 3);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    let grow = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let mut unstarted = world.unstarted();
    let waiting = unstarted.split_off(2);
    for (host, attempt) in unstarted {
        world.start(&host, attempt);
        for _ in 0..12 {
            if world.attempt(attempt).phase == Phase::Prepared {
                break;
            }
            world.progress(attempt, None);
        }
    }

    // when: terminal mode's graceful stop names the host (RT-05a)
    reconciler.set_stopping(Some(h1()));
    let stop = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    for (_, attempt) in world.leased_attempts() {
        for _ in 0..12 {
            if world.attempt(attempt).phase == Phase::Deleted {
                break;
            }
            world.progress(attempt, None);
        }
    }
    let cleanup = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let last = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: at the stop both prepared VMs are retired `drain`, the unstarted reservation is
    // released at once (well within the start grace), nothing is reserved, started or granted;
    // once the VMs are deleted their leases are released, and no drain completion is issued on
    // a host whose stream never drained
    assert_eq!(reserved(&grow.accepted).len(), 3);
    assert_eq!(waiting.len(), 1);
    assert_eq!(
        retired(&stop.accepted),
        vec![RetireReason::Drain, RetireReason::Drain]
    );
    assert_eq!(released(&stop.accepted), vec![waiting[0].1]);
    assert!(reserved(&stop.pass.commands).is_empty(), "{:?}", stop.pass);
    assert!(started(&stop.pass.commands).is_empty(), "{:?}", stop.pass);
    assert!(
        !stop
            .pass
            .commands
            .iter()
            .any(|c| matches!(c, PassCommand::Activate { .. })),
        "{:?}",
        stop.pass
    );
    assert_eq!(released(&cleanup.accepted).len(), 2, "{cleanup:?}");
    assert!(world.host(&h1()).leases.is_empty());
    assert!(last.refused.is_empty(), "{last:?}");
    assert!(
        !last
            .pass
            .commands
            .iter()
            .any(|c| matches!(c, PassCommand::CompleteHostDrain { .. })),
        "{last:?}"
    );
}

#[test]
fn should_admit_nothing_on_the_host_until_it_reports_again_when_the_data_plane_refuses_a_clone() {
    // given: one job reserved; the data plane refuses its clone insufficient_resources (the
    // attempt backs off) while two more jobs arrive
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    for (host, attempt) in world.unstarted() {
        world.start(&host, attempt);
    }
    let (_, attempt) = world.leased_attempts()[0].clone();
    world.progress(attempt, None);
    world.progress(attempt, Some(RefusalReason::InsufficientResources));
    world.trusted_jobs(&lin(), 2);

    // when: a pass reads the refusal, another runs on the same report, then the host reports
    let held = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let still = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let told = world.scale_set(&lin()).capacity;
    world.report(&h1(), report(32, 0, 8));
    let reread = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: a definite no: nothing reserved and only the live runner told, until a newer
    // report is read
    assert!(matches!(
        world.attempt(attempt).phase,
        Phase::Backoff { .. }
    ));
    assert!(reserved(&held.pass.commands).is_empty());
    assert!(reserved(&still.pass.commands).is_empty());
    assert_eq!((told.deliverable, told.reported_max), (1, 1));
    assert_eq!(reserved(&reread.accepted).len(), 2);
}

#[test]
fn should_end_the_hold_when_the_next_runs_first_report_has_a_lower_id() {
    // given: a clone refused while the host's third report was in force, and a new run, whose
    // first pass reads the refusal before its data plane reported
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.report(&h1(), report(32, 0, 8));
    world.report(&h1(), report(32, 0, 8));
    world.trusted_jobs(&lin(), 1);
    pass(&store, &journal);
    for (host, attempt) in world.unstarted() {
        world.start(&host, attempt);
    }
    let (_, attempt) = world.leased_attempts()[0].clone();
    world.progress(attempt, None);
    world.progress(attempt, Some(RefusalReason::InsufficientResources));
    world.trusted_jobs(&lin(), 2);
    let next_run = Epoch::new(EPOCH.get() + 1);
    let config = ReconcilerConfig::new(next_run);
    let reconciler = Reconciler::new(&store, &journal, config, Kicks::new(8));
    let held = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // when: the restarted data plane's first report is applied
    let first = Command::new(
        CommandId::from_u128(0x2E57),
        T0,
        next_run,
        Actor::Automation { policy: "inbox" },
        HostCommand::RecordCapacityReport {
            report_id: 1,
            capacity: report(32, 0, 8),
        },
    );
    let _ = block_on(store.execute::<Host>(SaveRequest::new("h1", first)))
        .unwrap_or_else(|e| panic!("{e}"));
    let reread = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then
    assert!(reserved(&held.pass.commands).is_empty());
    assert_eq!(reserved(&reread.accepted).len(), 2, "{reread:?}");
}

#[test]
fn should_keep_the_slot_when_the_attempt_starts_between_the_read_and_the_release() {
    // given: a reservation the reconciler reads unstarted, through projections it refreshes
    // only when told (a read model behind the journal)
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reads = LaggedReads::new(&journal, 1);
    let reconciler = Reconciler::new(&store, &reads, ReconcilerConfig::new(EPOCH), Kicks::new(8));
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    // the pool paused, so the passes do not start the reservation themselves (CP-10)
    pause(&mut world);
    reads.capture();
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    clock.advance(Millis::new(3 * MINUTE));

    // when: the attempt starts after that read, and a pass past the start grace plans its
    // release from the stale read
    let (host, attempt) = world.unstarted()[0].clone();
    assert!(world.start(&host, attempt));
    let pass = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: the release was planned, refused at the save, and the lease is still held
    let release = PassCommand::ReleaseSlot {
        host_id: h1(),
        attempt_id: attempt,
        evidence: ReleaseEvidence::AttemptNeverStarted,
    };
    assert!(pass.pass.commands.contains(&release), "{:?}", pass.pass);
    assert!(
        pass.failed.contains(&(release.clone(), "conflict")),
        "{pass:?}"
    );
    assert!(!pass.accepted.contains(&release));
    assert!(world.host(&h1()).leases.contains_key(&attempt));
}

#[test]
fn should_release_an_unstarted_lease_and_refuse_its_late_start_when_the_release_commits_first() {
    // given: a reservation never started past the start grace
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    let jobs = world.trusted_jobs(&lin(), 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let (host, attempt) = world.unstarted()[0].clone();
    world.cancel_jobs(&lin(), &jobs);
    // the pool paused, so the passes do not start the reservation themselves (CP-10)
    pause(&mut world);
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    clock.advance(Millis::new(3 * MINUTE));

    // when: the release commits, then P2's start (which read the host stream before it)
    let pass = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let started = world.start(&host, attempt);

    // then
    assert!(pass.accepted.contains(&PassCommand::ReleaseSlot {
        host_id: h1(),
        attempt_id: attempt,
        evidence: ReleaseEvidence::AttemptNeverStarted,
    }));
    assert!(!started);
    assert!(world.attempt(attempt).identity.is_none());
}

/// The tries, each the second it began and its VMs, within 15 min for eight jobs on a host that shows
/// room for all and refuses each directive of a VM `at` a phase with `reason`.
fn tries_on_a_host_that_refuses(at: Phase, reason: RefusalReason) -> Vec<(u64, usize)> {
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = World::new(&store);
    world.register_host("h1", report(32, 0, 8));
    // the kit's breaker counts every refusal, as the real one does not
    world.configure_pool(PoolSpec {
        breaker: 100,
        max_running: 8,
        ..spec(0)
    });
    world.trusted_jobs(&lin(), 8);
    let config = ReconcilerConfig::new(EPOCH);
    let reconciler = Reconciler::new(&store, &journal, config, Kicks::new(8));
    let pass = || block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // a pass runs whenever one is due; the VMs are deleted, and the host reports
    let mut tries = Vec::new();
    // the bound on the tries ends a run whose clock never moves
    while clock.now().get() < T0.get() + 15 * MINUTE && tries.len() < 20 {
        let (_, _) = (pass(), pass());
        let vms: Vec<AttemptId> = world.leased_attempts().iter().map(|(_, a)| *a).collect();
        if vms.is_empty() {
            clock.advance(Millis::new(reconciler.next_due().get() - clock.now().get()));
            continue;
        }
        tries.push(((clock.now().get() - T0.get()) / 1_000, vms.len()));
        for attempt in vms {
            while world.attempt(attempt).phase != Phase::Closed {
                let refusal = (world.attempt(attempt).phase == at).then_some(reason);
                world.progress(attempt, refusal);
                let _ = pass();
            }
        }
        world.report(&h1(), report(32, 0, 8));
    }
    tries
}

#[test]
fn should_try_a_pool_ever_less_often_when_its_host_refuses_every_try() {
    // given: a host short of room, one where every start expires before it began (CP-23), and one
    // that boots each VM and then lets every step of its activation expire (CP-23F)
    let hosts = [
        (Phase::Booting, RefusalReason::InsufficientResources),
        (Phase::Booting, RefusalReason::DeadlineExpired),
        (Phase::Activating, RefusalReason::DeadlineExpired),
    ];

    for (at, reason) in hosts {
        // when
        let tries = tries_on_a_host_that_refuses(at, reason);

        // then: twice all eight VMs, then one at a time
        let paced = [30, 90, 210, 330, 450, 570, 690, 810].map(|second| (second, 1));
        assert_eq!(tries[..2], [(0, 8), (0, 8)], "{at:?} {reason:?}");
        assert_eq!(tries[2..], paced, "{at:?} {reason:?}");
    }
}

#[test]
fn should_say_a_host_is_held_until_a_newer_report_when_it_refused() {
    // given: a started attempt whose clone the host refused
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    let pass = || block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let _ = pass();
    for (host, attempt) in world.unstarted() {
        world.start(&host, attempt);
    }
    let (_, attempt) = world.leased_attempts()[0].clone();
    world.progress(attempt, None);
    let before = reconciler.holds(&h1());
    world.progress(attempt, Some(RefusalReason::InsufficientResources));

    // when: a pass reads the refusal, and one a newer report that says the same
    let _ = pass();
    let refused = reconciler.holds(&h1());
    world.report(&h1(), report(32, 0, 8));
    let _ = pass();

    // then
    assert_eq!(
        [before, refused, reconciler.holds(&h1())],
        [false, true, false]
    );
}

#[test]
fn should_hold_the_host_until_a_newer_report_when_the_attempt_retries_before_the_pass() {
    // given: one job reserved and started; its clone is refused insufficient_resources and the
    // saga retries before any pass runs, while two more jobs arrive
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    for (host, attempt) in world.unstarted() {
        world.start(&host, attempt);
    }
    let (_, attempt) = world.leased_attempts()[0].clone();
    world.progress(attempt, None);
    world.progress(attempt, Some(RefusalReason::InsufficientResources));
    world.progress(attempt, None);
    world.trusted_jobs(&lin(), 2);
    let row = block_on(queries::all_rows::<Attempts, _>(&journal))
        .unwrap_or_else(|e| panic!("{e}"))
        .into_iter()
        .map(|(_, row)| row)
        .find(|row| row.attempt_id == attempt)
        .unwrap_or_else(|| panic!("no attempts row"));

    // when: a pass, another on the same report, then one after a newer report
    let held = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let still = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    world.report(&h1(), report(32, 0, 8));
    let reread = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: the retry cleared `refused`, yet the host is held until the newer report
    assert_eq!(row.refused, None);
    assert_eq!(row.phase, "cloning");
    assert!(reserved(&held.pass.commands).is_empty());
    assert!(reserved(&still.pass.commands).is_empty());
    assert_eq!(reserved(&reread.accepted).len(), 2);
}

#[test]
fn should_hold_the_host_until_a_newer_report_when_a_directive_expired() {
    // given: a clone whose deadline passed before it started, and two more jobs waiting
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = fleet(&store, 0);
    world.trusted_jobs(&lin(), 1);
    let reconciler = Reconciler::new(
        &store,
        &journal,
        ReconcilerConfig::new(EPOCH),
        Kicks::new(8),
    );
    let pass = || block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let _ = pass();
    for (host, attempt) in world.unstarted() {
        world.start(&host, attempt);
    }
    let (_, attempt) = world.leased_attempts()[0].clone();
    world.progress(attempt, None);
    world.progress(attempt, Some(RefusalReason::DeadlineExpired));
    world.trusted_jobs(&lin(), 2);

    // when: two passes on the same report, then one after a newer report
    let held = [pass(), pass()];
    world.report(&h1(), report(32, 0, 8));
    let reread = pass();

    // then
    assert!(held.iter().all(|p| reserved(&p.pass.commands).is_empty()));
    assert_eq!(reserved(&reread.accepted).len(), 2);
}

/// A pass that ignores admission: every host open, no hold, no refusal read.
fn ignoring_admission(inputs: &PassInputs) -> Pass {
    let mut open = inputs.clone();
    for host in &mut open.hosts {
        host.admission_open = true;
        for lease in &mut host.leases {
            lease.refusal = None;
        }
    }
    open.memory.held.clear();
    plan_pass(&open)
}

#[test]
fn should_find_violations_when_a_plan_ignores_admission() {
    // given: the negative control: the simulation's checks against a broken pass
    let options = SimOptions {
        plan: ignoring_admission,
        ..SimOptions::default()
    };

    // when
    let sim = simulate_with(1, 1000, options);

    // then: the checks are not vacuous
    assert!(!sim.violations.is_empty(), "{sim:?}");
}

/// A pass that knows of a trip only once the host has its terms, as it was before CP-06d.
fn ignoring_the_breaker(inputs: &PassInputs) -> Pass {
    let mut all = inputs.clone();
    for pool in &mut all.pools {
        pool.tripped = false;
    }
    plan_pass(&all)
}

#[test]
fn should_find_a_reservation_for_a_tripped_breaker_when_a_plan_reads_the_hosts_terms_alone() {
    // given: the negative control of the simulation's I27 check, reading the journal's own rows
    // and rows behind it
    let options = |lag| SimOptions {
        lag,
        plan: ignoring_the_breaker,
    };

    // when: the scripted trip alone, then with a few of the seeded steps after it
    let runs: Vec<_> = [(1, 0, 0), (1, 0, 3), (2, 20, 0), (3, 20, 3)]
        .into_iter()
        .map(|(seed, steps, lag)| (seed, lag, simulate_with(seed, steps, options(lag))))
        .collect();

    // then: found by every seed
    for (seed, lag, sim) in runs {
        assert!(
            sim.violations.iter().any(|v| v.contains(": I27 ")),
            "seed {seed}, lag {lag}: {sim:?}"
        );
    }
}

/// A pass that takes every job GitHub assigned for a trusted one that waits: `totalAssignedJobs`
/// as demand, as it was before CP-11.
fn counting_assigned(inputs: &PassInputs) -> Pass {
    let mut all = inputs.clone();
    for scale_set in all.pools.iter_mut().filter_map(|p| p.scale_set.as_mut()) {
        scale_set.waiting = scale_set.assigned.unwrap_or(0);
    }
    plan_pass(&all)
}

#[test]
fn should_find_violations_when_a_plan_reserves_for_every_assigned_job() {
    // given: the negative control of the simulation's P5 check
    let options = SimOptions {
        plan: counting_assigned,
        ..SimOptions::default()
    };

    // when
    let sim = simulate_with(1, 1000, options);

    // then
    assert!(
        sim.violations.iter().any(|v| v.contains("P5 reserved")),
        "{sim:?}"
    );
}

#[test]
fn should_never_violate_the_invariants_when_the_reconciler_reads_projections_behind_the_journal() {
    // given: projections read 3 steps behind the journal
    let options = SimOptions {
        lag: 3,
        ..SimOptions::default()
    };

    // when
    let runs: Vec<_> = [4_u64, 5]
        .iter()
        .map(|seed| (*seed, simulate_with(*seed, 1000, options)))
        .collect();

    // then
    for (seed, sim) in runs {
        assert!(
            sim.violations.is_empty(),
            "seed {seed}: {:#?} {sim:?}",
            sim.violations.iter().take(5).collect::<Vec<_>>()
        );
        assert!(sim.reserved > 0 && sim.released > 0, "seed {seed}: {sim:?}");
        assert!(sim.passes_before_terms > 0, "seed {seed}: {sim:?}");
    }
}

#[test]
fn should_never_violate_the_invariants_when_a_seeded_simulation_runs_1000_steps() {
    // given
    let seeds = [1_u64, 2, 3];

    // when
    let runs: Vec<_> = seeds
        .iter()
        .map(|seed| (*seed, simulate(*seed, 1000)))
        .collect();

    // then
    // nothing violated, and every run exercised every kind of command
    for (seed, sim) in runs {
        assert!(
            sim.violations.is_empty(),
            "seed {seed}: {:#?} {sim:?}",
            sim.violations.iter().take(5).collect::<Vec<_>>()
        );
        assert!(sim.passes > 100, "seed {seed}: {sim:?}");
        assert!(sim.reserved > 0, "seed {seed}: {sim:?}");
        assert!(sim.retired > 0, "seed {seed}: {sim:?}");
        assert!(sim.released > 0, "seed {seed}: {sim:?}");
        assert!(sim.capacities > 0, "seed {seed}: {sim:?}");
        assert!(sim.acquired > 0, "seed {seed}: {sim:?}");
        assert!(sim.refusals > 0, "seed {seed}: {sim:?}");
        assert!(sim.passes_before_terms > 0, "seed {seed}: {sim:?}");
    }
}
