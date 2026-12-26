//! A host under pressure, over both planes (CP-16, CP-19): the reconciler, the saga, the relay and
//! the inbox on one store, the data plane's real ledger behind the link. What the ledger refuses,
//! the reconciler must not place again, until the host reports room, in the same session or in the
//! next one of a restarted data plane.

use mayfly_control::delivery::{
    DeliveryConfig, DeliveryWorker, DirectiveRelay, Kicks, LinkSink, SinkConfig,
};
use mayfly_control::holds::{self, HoldWatch};
use mayfly_control::inbox::Inbox;
use mayfly_control::journal::{Journal as _, StreamId};
use mayfly_control::reconciler::{Reconciler, ReconcilerConfig};
use mayfly_control::saga::{AttemptSaga, SagaConfig};
use mayfly_control::sessions::HostSessions;
use mayfly_control_domain::attempt::{GuestOs, Phase};
use mayfly_data_domain::HostProbe;
use mayfly_domain::{Deadline, DirectiveId, Epoch, HostId, Millis, PoolName, Sample};
use mayfly_protocol::{
    Directive, DirectiveKind, DirectiveSink as _, Mode, ObservationKind, ObservationSource as _,
};
use mayfly_testkit::attempts::FixedDetails;
use mayfly_testkit::clock::{FakeClock, SeededRng};
use mayfly_testkit::delivery::MemoryLedger;
use mayfly_testkit::fleet::{self, FleetStore, PoolSpec, T0, World};
use mayfly_testkit::journal::MemoryJournal;
use mayfly_testkit_data::{Fault, Op};

use crate::support::{Dp, EPOCH, NeverFires, Tapped, connect_at, probe, run};

/// More rounds than one attempt needs to be placed, refused, deleted and released, or to be placed
/// and prepared.
const ROUNDS: u128 = 12;

/// The inventory that ends a round.
fn inventory(epoch: Epoch, round: u128) -> Directive {
    Directive {
        directive_id: DirectiveId::from_u128(0x9000 + round),
        epoch,
        issued_in: None,
        attempt: None,
        deadline: Deadline::after(T0, Millis::new(60_000)),
        kind: DirectiveKind::ReportInventory,
    }
}

/// What had happened by the end of a phase of [`ROUNDS`] rounds, counted from the session's start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    clones: usize,
    starts: usize,
    vms_left: usize,
    refused: usize,
    /// `CapacityReportApplied` on the host in the second half of the phase.
    late_reports: usize,
}

/// One trusted job, on a host the control plane last heard of with room.
fn one_job(store: &FleetStore) -> World<'_> {
    let mut world = pool_keeping(store, GuestOs::Linux, 0);
    world.trusted_jobs(&PoolName::sample(), 1);
    world
}

/// A pool of `os` that keeps `min_prepared` VMs ahead of any job, on a host the control plane last heard
/// of with room.
fn pool_keeping(store: &FleetStore, os: GuestOs, min_prepared: u32) -> World<'_> {
    let mut world = World::new(store);
    world.register_host(HostId::sample().as_str(), fleet::report(64, 0, 4));
    world.configure_pool(PoolSpec {
        name: PoolName::sample(),
        os,
        memory_gib: 8,
        max_running: 4,
        min_prepared,
        breaker: 3,
    });
    world
}

async fn reports_applied(journal: &MemoryJournal) -> usize {
    let host =
        StreamId::new(&format!("host-{}", HostId::sample())).unwrap_or_else(|e| panic!("{e}"));
    journal
        .read_stream(&host, None, None)
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .iter()
        .filter(|e| e.kind.event_type.as_str() == "capacity_report_applied")
        .count()
}

/// How often one attempt's clone is tried on a host that refuses it.
const TRIES: usize = 2;

/// How a session departs from the usual one.
#[derive(Debug, Clone, Default)]
struct Script {
    /// What the host shows once it refused the attempt's last try ([`TRIES`]). The passes then run
    /// once a round only and leave out the round after that refusal, so one reads it together
    /// with the report that followed it.
    after_refusal: Option<HostProbe>,
    /// Whether a held host is asked for a report ([`HoldWatch`]), a round being 5 s.
    asks: bool,
    /// The host is short of memory from each clone to its VM's deletion, and shows room between: it
    /// refuses every start, and its next report admits one more. The control plane's clock goes on by
    /// a round's 5 s.
    flaps: bool,
}

/// One session of `epoch` between everything mayfly does for a host and `dp`: a phase of
/// [`ROUNDS`] rounds for each of `readings`, which the host shows from the phase's start.
async fn session(
    store: &FleetStore,
    journal: &MemoryJournal,
    epoch: Epoch,
    dp: &mut Dp,
    readings: &[HostProbe],
) -> Vec<Seen> {
    session_of(store, journal, epoch, dp, readings, &Script::default()).await
}

/// [`session`], as `how` says.
async fn session_of(
    store: &FleetStore,
    journal: &MemoryJournal,
    epoch: Epoch,
    dp: &mut Dp,
    readings: &[HostProbe],
    how: &Script,
) -> Vec<Seen> {
    let (provider, host_shows) = (dp.provider.clone(), dp.probe.clone());
    let sessions = HostSessions::new();
    let (mut cp_link, mut dp_link) = connect_at(epoch, &sessions, T0, dp, Mode::Normal).await;
    let config = DeliveryConfig::default();
    let worker = || {
        DeliveryWorker::new(
            journal.clone(),
            MemoryLedger::new(journal, FakeClock::at(Millis::new(5_000))),
            SeededRng::new(7),
            NeverFires,
            config,
        )
    };
    let saga = AttemptSaga::new(store, sessions.clone(), SagaConfig::default());
    let tap = Tapped::new(cp_link.directives.clone());
    let log = tap.log();
    let asks = tap.clone();
    let relay = DirectiveRelay::new(LinkSink::new(
        store,
        tap,
        NeverFires,
        FixedDetails::default(),
        sessions.clone(),
        SinkConfig::default(),
        &config,
    ));
    let (saga_worker, relay_worker) = (worker(), worker());
    let reconciler = Reconciler::new(store, journal, ReconcilerConfig::new(epoch), Kicks::new(8));

    let script = async {
        let inbox = Inbox::new(store, HostId::sample(), epoch);
        let (mut answered, mut refused, mut round) = (0, 0, 0);
        let watch = HoldWatch::default();
        let mut passed_late = false;
        let mut phases = Vec::new();
        for reading in readings {
            host_shows.set(reading.clone());
            let mut halfway = 0;
            for n in 0..ROUNDS {
                if n == ROUNDS / 2 {
                    halfway = reports_applied(journal).await;
                }
                round += 1;
                let late = how.after_refusal.is_some() && refused == TRIES && !passed_late;
                passed_late |= late;
                if !late {
                    reconciler
                        .run_pass()
                        .await
                        .unwrap_or_else(|e| panic!("{e}"));
                }
                let now = Millis::new(T0.get() + u64::try_from(round).unwrap_or(0) * 5_000);
                if how.flaps {
                    store.clock().advance(Millis::new(5_000));
                }
                if how.asks && watch.turn(reconciler.holds(&HostId::sample()), now).ask {
                    asks.send(holds::ask(&HostId::sample(), epoch, now))
                        .await
                        .unwrap_or_else(|e| panic!("{e}"));
                }
                // every directive this round sends is answered, then an inventory: the data plane
                // reports a change of its ledger before it answers the next directive, so
                // everything the round changed is recorded
                let mut inventory_asked = false;
                loop {
                    for drained in [
                        saga_worker.catch_up(&saga).await,
                        relay_worker.catch_up(&relay).await,
                    ] {
                        let drained = drained.unwrap_or_else(|e| panic!("{e}"));
                        assert!(drained.failed.is_empty(), "{drained:?}");
                    }
                    if answered == log.sent().len() {
                        if inventory_asked {
                            break;
                        }
                        inventory_asked = true;
                        asks.send(inventory(epoch, round))
                            .await
                            .unwrap_or_else(|e| panic!("{e}"));
                    }
                    while answered < log.sent().len() {
                        let observation = cp_link
                            .observations
                            .recv()
                            .await
                            .unwrap_or_else(|e| panic!("{e}"));
                        answered += usize::from(observation.answers.is_some());
                        refused += usize::from(matches!(
                            observation.kind,
                            ObservationKind::DirectiveRefused { .. }
                        ));
                        if how.flaps {
                            match observation.kind {
                                ObservationKind::VmCloned { .. } => {
                                    host_shows.set(short_of_memory());
                                    // the listing looks at the host too, ahead of the start
                                    asks.send(inventory(epoch, 1_000 + round))
                                        .await
                                        .unwrap_or_else(|e| panic!("{e}"));
                                }
                                ObservationKind::VmDeleted => host_shows.set(probe()),
                                _ => {}
                            }
                        }
                        if refused == TRIES
                            && let Some(reading) = &how.after_refusal
                        {
                            host_shows.set(reading.clone());
                        }
                        let _ = inbox
                            .record(&observation)
                            .await
                            .unwrap_or_else(|e| panic!("{e}"));
                        // each commit kicks a pass, so one reads a refusal before the report that
                        // ends its hold
                        if how.after_refusal.is_some() {
                            continue;
                        }
                        reconciler
                            .run_pass()
                            .await
                            .unwrap_or_else(|e| panic!("{e}"));
                    }
                }
            }
            phases.push(Seen {
                clones: provider.calls(Op::Clone),
                starts: provider.calls(Op::Start),
                vms_left: provider.vms().len(),
                refused,
                late_reports: reports_applied(journal).await - halfway,
            });
        }
        drop((relay, asks, cp_link));
        phases
    };
    let (_, phases) = tokio::join!(
        dp.exec
            .serve(&mut dp_link.directives, &dp_link.observations),
        script
    );
    phases
}

fn short_of_memory() -> HostProbe {
    HostProbe {
        memory_pressure: true,
        ..probe()
    }
}

/// The phases of the attempts that hold a slot. This loop has no GitHub, so an attempt that is
/// given the job stops at its activation.
fn phases_left(world: &World<'_>) -> Vec<Phase> {
    let leased = world.leased_attempts();
    leased
        .iter()
        .map(|(_, a)| world.attempt(*a).phase)
        .collect()
}

#[test]
fn should_place_one_vm_after_the_pressure_when_a_start_was_refused_under_it() {
    // given: a host short of memory, which the control plane does not know yet
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = fleet::store(&journal, &clock);
    let world = one_job(&store);

    // when: the pressure lasts a phase, then is gone
    let seen = run(async {
        let mut dp = Dp::start_on(short_of_memory()).await;
        session(
            &store,
            &journal,
            EPOCH,
            &mut dp,
            &[short_of_memory(), probe()],
        )
        .await
    });

    // then: under it one VM was cloned, refused its start and deleted, and nothing more was placed
    // or reported; after it one VM is cloned, started and prepared, and all is quiet again
    let [under, after] = seen[..] else {
        panic!("{seen:?}")
    };
    assert!(under.refused >= 1, "{seen:?}");
    assert_eq!(
        (under.clones, under.starts, under.vms_left),
        (1, 0, 0),
        "{seen:?}"
    );
    assert_eq!(
        (after.clones, after.starts, after.vms_left),
        (2, 1, 1),
        "{seen:?}"
    );
    assert_eq!(after.refused, under.refused, "{seen:?}");
    assert_eq!((under.late_reports, after.late_reports), (0, 0), "{seen:?}");
    assert_eq!(phases_left(&world), [Phase::Activating]);
}

#[test]
fn should_place_one_vm_after_the_disk_recovers_when_a_clone_was_refused_on_low_disk() {
    // given: a host low on disk, which the control plane does not know yet
    let low = HostProbe {
        disk_low_water: true,
        ..probe()
    };
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = fleet::store(&journal, &clock);
    let world = one_job(&store);

    // when
    let seen = run(async {
        let mut dp = Dp::start_on(low.clone()).await;
        session(&store, &journal, EPOCH, &mut dp, &[low, probe()]).await
    });

    // then: under it no clone reached the provider, and one attempt's tries were all that was
    // refused; after it one VM is made
    let [under, after] = seen[..] else {
        panic!("{seen:?}")
    };
    assert_eq!((under.clones, under.refused), (0, 2), "{seen:?}");
    assert_eq!(
        (after.clones, after.starts, after.vms_left),
        (1, 1, 1),
        "{seen:?}"
    );
    assert_eq!(after.refused, under.refused, "{seen:?}");
    assert_eq!((under.late_reports, after.late_reports), (0, 0), "{seen:?}");
    assert_eq!(phases_left(&world), [Phase::Activating]);
}

#[test]
fn should_place_a_vm_when_a_held_host_that_reports_nothing_more_is_asked() {
    // given: a host low on disk only until it refused an attempt, so that a pass reads the refusal
    // together with the last report the host sends by itself
    let phase = |asks| {
        let journal = MemoryJournal::new();
        let clock = FakeClock::at(T0);
        let store = fleet::store(&journal, &clock);
        let world = one_job(&store);
        let low = HostProbe {
            disk_low_water: true,
            ..probe()
        };
        let how = Script {
            after_refusal: Some(probe()),
            asks,
            ..Script::default()
        };
        let seen = run(async {
            let mut dp = Dp::start_on(low.clone()).await;
            session_of(&store, &journal, EPOCH, &mut dp, &[low], &how).await
        });
        (seen[0], phases_left(&world))
    };

    // when: nothing asks the host, and a held host is asked
    let (unasked, asked) = (phase(false), phase(true));

    // then: only the second host is used again
    assert_eq!((unasked.0.clones, unasked.0.late_reports), (0, 0));
    assert_eq!(unasked.1, [] as [Phase; 0]);
    assert_eq!(unasked.0.refused, TRIES, "{unasked:?}");
    assert_eq!((asked.0.clones, asked.0.vms_left), (1, 1), "{asked:?}");
    assert_eq!(asked.0.refused, TRIES, "{asked:?}");
    assert_eq!(asked.1, [Phase::Activating]);
}

#[test]
fn should_try_ever_less_often_when_a_host_shows_room_and_refuses_each_start() {
    // given: a host that shows room until it cloned a VM, and again once that is deleted
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = fleet::store(&journal, &clock);
    let _world = one_job(&store);
    let how = Script {
        flaps: true,
        ..Script::default()
    };

    // when: two minutes in rounds of 5 s
    let seen = run(async {
        let mut dp = Dp::start_on(probe()).await;
        let readings = [probe(), probe()];
        session_of(&store, &journal, EPOCH, &mut dp, &readings, &how).await
    });

    // then: a VM at once, one more, then one after 30 s and one after 1 min
    let clones: Vec<usize> = seen.iter().map(|s| s.clones).collect();
    assert_eq!(clones, [3, 4], "{seen:?}");
    assert!(seen.iter().all(|s| s.starts == 0), "{seen:?}");
}

#[test]
fn should_place_a_vm_when_a_restarted_data_plane_reports_the_pressure_gone() {
    // given: a session that ends while its host is short of memory. Its pressures changed again and
    // again, so the last report in the journal has a high number
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = fleet::store(&journal, &clock);
    let world = one_job(&store);
    let host = HostId::sample();
    let ended = run(async {
        let mut dp = Dp::start_on(short_of_memory()).await;
        let readings: Vec<HostProbe> = (0..9)
            .map(|n| HostProbe {
                disk_low_water: n % 2 == 1,
                ..short_of_memory()
            })
            .collect();
        session(&store, &journal, EPOCH, &mut dp, &readings).await
    });
    let last = world.host(&host).capacity.map(|c| c.order());

    // when: the data plane starts again on a host with room, its reports numbered from 1
    let next = Epoch::new(EPOCH.get() + 1);
    let seen = run(async {
        let mut dp = Dp::start_on(probe()).await;
        session(&store, &journal, next, &mut dp, &[probe()]).await
    });

    // then: its reports are followed, although their numbers are lower, and the job has its VM
    assert!(
        ended.iter().all(|s| (s.clones, s.vms_left) == (1, 0)),
        "{ended:?}"
    );
    let now = world.host(&host).capacity.map(|c| c.order());
    let (Some((_, high)), Some((epoch, low))) = (last, now) else {
        panic!("{last:?} {now:?}")
    };
    assert_eq!(epoch, next);
    assert!(low < high, "{last:?} {now:?}");
    assert_eq!(
        (seen[0].clones, seen[0].starts, seen[0].vms_left),
        (1, 1, 1),
        "{seen:?}"
    );
    assert_eq!(phases_left(&world), [Phase::Activating]);
}

#[test]
fn should_fill_a_warm_pool_once_after_the_pressure_when_no_job_waits() {
    // given: a pool that keeps one VM prepared, and a host short of memory
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = fleet::store(&journal, &clock);
    let world = pool_keeping(&store, GuestOs::Linux, 1);

    // when
    let seen = run(async {
        let mut dp = Dp::start_on(short_of_memory()).await;
        session(
            &store,
            &journal,
            EPOCH,
            &mut dp,
            &[short_of_memory(), probe()],
        )
        .await
    });

    // then
    let [under, after] = seen[..] else {
        panic!("{seen:?}")
    };
    assert_eq!(
        (under.clones, under.starts, under.vms_left),
        (1, 0, 0),
        "{seen:?}"
    );
    assert_eq!(
        (after.clones, after.starts, after.vms_left),
        (2, 1, 1),
        "{seen:?}"
    );
    assert_eq!(phases_left(&world), [Phase::Prepared]);
}

#[test]
fn should_place_no_other_macos_vm_until_a_guest_ends_when_the_hypervisor_refused_one() {
    // given: a job for a macOS VM, a foreign macOS guest, and a hypervisor that runs no second
    // one, although the host's totals say two
    let busy = {
        let mut reading = probe();
        reading.foreign.macos_guests = 1;
        reading
    };
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = fleet::store(&journal, &clock);
    let mut world = pool_keeping(&store, GuestOs::Macos, 0);
    world.trusted_jobs(&PoolName::sample(), 1);

    // when: the foreign guest runs for a phase, then ends
    let seen = run(async {
        let mut dp = Dp::start_for(mayfly_protocol::GuestOs::Macos, busy.clone()).await;
        dp.provider.fail_next(Op::Start, Fault::HypervisorLimit);
        session(&store, &journal, EPOCH, &mut dp, &[busy, probe()]).await
    });

    // then: one VM was cloned and refused its start; the next one is made after the guest ended
    let [under, after] = seen[..] else {
        panic!("{seen:?}")
    };
    assert_eq!(
        (under.clones, under.starts, under.vms_left),
        (1, 1, 0),
        "{seen:?}"
    );
    assert_eq!(
        (after.clones, after.starts, after.vms_left),
        (2, 2, 1),
        "{seen:?}"
    );
    assert_eq!(phases_left(&world), [Phase::Activating]);
}
