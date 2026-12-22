//! A listening runner GitHub calls busy (CP-12): how often its retirement is asked, while its host
//! drains and while the run stops, and what the job on it leaves the pool to do. A runner may be
//! busy with its attempt still listening for as long as a long poll takes (`JobStarted` not read
//! yet), or until its job ends (a restart orphaned its JIT handle: only its registration knows the
//! job).

use mayfly_control::delivery::{Consumer, DeliveryConfig, DeliveryWorker};
use mayfly_control::store::Clock as _;
use mayfly_control_domain::attempt::{Fact, Observation};
use mayfly_control_domain::reconcile::Settings;
use mayfly_control_domain::registration::{JobResult, RegistrationCommand};
use mayfly_domain::{CommandId, Deadline, ObservationId};
use mayfly_testkit::delivery::MemoryLedger;

use super::*;

/// The most passes a graceful stop is given at one instant: enough that a loop shows.
const PASSES: u32 = 200;

/// The one listening runner of the pool, on a host an operator drains.
struct Draining<'s> {
    world: World<'s>,
    attempt: AttemptId,
    runner: RunnerId,
}

type Passes<'s> = Reconciler<'s, MemoryJournal, FakeClock, SeededRng, NoNotifier, MemoryJournal>;

fn reconciler<'s>(store: &'s FleetStore, journal: &'s MemoryJournal) -> Passes<'s> {
    Reconciler::new(store, journal, ReconcilerConfig::new(EPOCH), Kicks::new(8))
}

fn run(reconciler: &Passes<'_>) -> PassReport {
    block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"))
}

/// The registration manager's consumer after a pass: woken by the request, then by its own record
/// of GitHub's answer, it takes the two steps of a busy answer (the removal, the withdrawal).
fn answer(manager: &Manager<'_>, attempt: AttemptId) {
    for _ in 0..2 {
        block_on(manager.step(attempt)).unwrap_or_else(|e| panic!("{e}"));
    }
}

/// When `worker` would come back by itself for a stream of `_consumer`'s.
fn due_in<C: Consumer>(
    worker: &DeliveryWorker<MemoryJournal, MemoryLedger<FakeClock>, SeededRng, FakeClock>,
    _consumer: &C,
) -> Option<Millis> {
    block_on(worker.due_in::<C>()).unwrap_or_else(|e| panic!("{e}"))
}

/// A listening runner that GitHub gave a job mayfly has not read, its host then drained.
fn busy_on_a_draining_host<'s>(
    store: &'s FleetStore,
    journal: &MemoryJournal,
    clock: &FakeClock,
    github: &GitHub,
    manager: &Manager<'_>,
    reconciler: &Passes<'_>,
) -> Draining<'s> {
    let (mut world, _) = prepared_fleet(store, journal, clock, 1);
    let (attempt, runner, _) =
        listening_for_a_job(store, &mut world, github, manager, || run(reconciler));
    github.busy(runner);
    world
        .command::<Host>(
            "h1",
            Actor::Operator { uid: 501 },
            HostCommand::StartHostDrain {
                deadline: Deadline::after(clock.now(), Millis::new(60 * 60 * SECOND)),
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
    Draining {
        world,
        attempt,
        runner,
    }
}

#[test]
fn should_ask_a_busy_runner_once_an_interval_when_the_run_stops_on_a_draining_host() {
    // given: a listening runner GitHub gave a job, its start not read; its host drains, and the
    // run stops, so every commit, the withdrawal after each busy answer included, starts a pass
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let github = GitHub::new();
    let manager = github.manager(&store);
    let reconciler = reconciler(&store, &journal);
    let at = busy_on_a_draining_host(&store, &journal, &clock, &github, &manager, &reconciler);
    reconciler.set_stopping(Some(h1()));
    let before = github.api.runner_removals();
    let rounds = |n: u32| {
        for _ in 0..n {
            let _pass = run(&reconciler);
            answer(&manager, at.attempt);
        }
        github.api.runner_removals() - before
    };

    // when: 200 passes at one instant, 200 more just before the interval is over, and 200 at it
    let at_once = rounds(PASSES);
    clock.advance(Millis::new(5 * 60 * SECOND - 1));
    let within = rounds(PASSES);
    clock.advance(Millis::new(1));
    let after = rounds(PASSES);

    // then: asked once an interval, and the runner kept under its job
    assert_eq!((at_once, within, after), (1, 1, 2));
    let kept = at.world.attempt(at.attempt);
    assert_eq!(kept.phase, Phase::Listening);
    assert_eq!(kept.retirement_requested, None);
    assert!(github.api.runner(at.runner).is_some());
}

#[test]
fn should_ask_a_busy_runner_once_an_interval_when_its_host_drains_for_an_hour() {
    // given: the same runner under a normal drain, a pass a minute
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let github = GitHub::new();
    let manager = github.manager(&store);
    let reconciler = reconciler(&store, &journal);
    let at = busy_on_a_draining_host(&store, &journal, &clock, &github, &manager, &reconciler);
    let before = github.api.runner_removals();

    // when
    for _ in 0..60 {
        let _pass = run(&reconciler);
        answer(&manager, at.attempt);
        clock.advance(Millis::new(60 * SECOND));
    }

    // then: 12 intervals of 5 minutes, 12 requests
    assert_eq!(github.api.runner_removals() - before, 12);
    assert_eq!(at.world.attempt(at.attempt).phase, Phase::Listening);
}

#[test]
fn should_ask_no_more_when_the_delivery_worker_carries_the_busy_answers() {
    // given: the same drain, the manager run by a delivery worker, which comes back by itself for a
    // stream whose `handle` failed (LNK-01a)
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let github = GitHub::new();
    let manager = github.manager(&store);
    let reconciler = reconciler(&store, &journal);
    let at = busy_on_a_draining_host(&store, &journal, &clock, &github, &manager, &reconciler);
    let before = github.api.runner_removals();
    let store_clock = FakeClock::at(Millis::new(5_000));
    let worker = DeliveryWorker::new(
        journal.clone(),
        MemoryLedger::new(&journal, store_clock.clone()),
        SeededRng::new(3),
        store_clock,
        DeliveryConfig::default(),
    );

    // when: an hour, a pass a minute, the worker drained after each until nothing is marked
    let mut left = Vec::new();
    for _ in 0..60 {
        let _pass = run(&reconciler);
        let _drained = block_on(worker.catch_up(&manager)).unwrap_or_else(|e| panic!("{e}"));
        left.extend(due_in(&worker, &manager));
        clock.advance(Millis::new(60 * SECOND));
    }

    // then: no stream was left to come back for, and the requests are still one an interval
    assert_eq!(left, Vec::<Millis>::new());
    assert_eq!(github.api.runner_removals() - before, 12);
    assert_eq!(at.world.attempt(at.attempt).phase, Phase::Listening);
}

#[test]
fn should_ask_at_every_pass_when_the_attempt_refuses_the_retirement() {
    // given: a listening runner whose attempt a newer run adopted, so it refuses this run's
    // commands, on a host the run stops
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let github = GitHub::new();
    let reconciler = reconciler(&store, &journal);
    let (mut world, _) = prepared_fleet(&store, &journal, &clock, 1);
    let (attempt, _, _) = orphaned_listening(&store, &mut world, &github, || run(&reconciler));
    world
        .command::<Host>(
            "h1",
            Actor::Operator { uid: 501 },
            HostCommand::StartHostDrain {
                deadline: Deadline::after(clock.now(), Millis::new(60 * 60 * SECOND)),
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));

    // when
    let passes = [run(&reconciler), run(&reconciler)];

    // then: GitHub was asked nothing, so no wait began
    let asked = PassCommand::Retire {
        attempt_id: attempt,
        reason: RetireReason::Drain,
    };
    for pass in &passes {
        assert!(pass.refused.iter().any(|(c, _)| *c == asked), "{pass:?}");
    }
    assert_eq!(github.api.runner_removals(), 0);
}

#[test]
fn should_wait_equally_long_after_a_busy_answer_when_the_reconciler_or_the_manager_asks() {
    // given
    let (pass, manager) = (Settings::default(), RegistrationConfig::default());

    // when
    let waits = (pass.busy_retry, manager.busy_retry);

    // then: one rule, 5 minutes, for whoever asks
    let five_minutes = Millis::new(5 * 60 * SECOND);
    assert_eq!(waits, (five_minutes, five_minutes));
}

/// The run after the restart that orphans a JIT handle.
const RESTARTED: Epoch = Epoch::new(2);

/// Saves `body` on `attempt`'s stream of `A` in the restarted run; the refusal's code if any.
fn restarted<A: mayfly_control_domain::Aggregate>(
    store: &FleetStore,
    attempt: AttemptId,
    id: u128,
    body: A::Body,
) -> Option<&'static str>
where
    A::Body: Clone,
{
    let actor = Actor::Automation { policy: "test" };
    let command = Command::new(CommandId::from_u128(id), T0, RESTARTED, actor, body);
    let request = SaveRequest::new(attempt.to_string(), command);
    match block_on(store.execute::<A>(request)).unwrap_or_else(|e| panic!("{e}")) {
        Outcome::Accepted { .. } => None,
        Outcome::Refused { rejection, .. } => {
            Some(mayfly_control_domain::Rejection::code(&rejection))
        }
    }
}

/// The pool's prepared VM, its runner launched for `job` when a restart orphaned its JIT handle:
/// the attempt listens and will bind no job.
fn orphaned_listening(
    store: &FleetStore,
    world: &mut World<'_>,
    github: &GitHub,
    pass: impl Fn() -> PassReport,
) -> (AttemptId, RunnerId, JobKey) {
    let job = world.trusted_jobs(&lin(), 1).remove(0);
    let attempt = activated(&pass().accepted)[0];
    world.progress(attempt, None);
    world.progress(attempt, None);
    let manager = github.manager(store);
    assert_eq!(block_on(manager.step(attempt)), Ok(Step::Moved));
    world.progress(attempt, None);
    let launching = world.attempt(attempt);
    let (Some(pending), Some(identity)) = (launching.pending, launching.identity) else {
        panic!("a launch in flight: {:?}", world.attempt(attempt));
    };
    let adopt = AttemptCommand::Adopt {
        inventory_ref: EventId::from_u128(0x77),
    };
    assert_eq!(restarted::<Attempt>(store, attempt, 0xA1, adopt), None);
    let launched = AttemptCommand::RecordObservation(Observation {
        observation_id: ObservationId::from_u128(0xA2),
        epoch: RESTARTED,
        generation: identity.generation,
        fact: Fact::RunnerLaunched {
            directive_id: pending.directive_id,
        },
    });
    assert_eq!(restarted::<Attempt>(store, attempt, 0xA2, launched), None);
    let after = world.attempt(attempt);
    assert_eq!(after.phase, Phase::Listening);
    assert!(matches!(after.jit, Jit::Orphaned(..)), "{after:?}");
    let runner = registration_of(store, attempt)
        .runner_id
        .unwrap_or_else(|| panic!("the runner's id is journaled"));
    (attempt, runner, job)
}

#[test]
fn should_start_a_runner_for_a_waiting_job_when_an_orphaned_runner_is_busy_with_another() {
    // given: a runner whose handle a restart orphaned took the job it was started for: its
    // registration consumed it, its attempt refuses to bind it and listens; a second trusted job
    // waits, on a host with room, and nothing is prepared ahead of it
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let github = GitHub::new();
    let reconciler = reconciler(&store, &journal);
    let mut world = World::new(&store);
    world.register_host("h1", report(32, 0, 4));
    world.configure_pool(PoolSpec {
        name: lin(),
        os: GuestOs::Linux,
        memory_gib: 4,
        max_running: 4,
        min_prepared: 0,
        breaker: 3,
    });
    let warmed = world.trusted_jobs(&lin(), 1);
    let _reserved = run(&reconciler);
    prepare_all(&mut world);
    world.cancel_jobs(&lin(), &warmed);
    let (orphan, runner, job) =
        orphaned_listening(&store, &mut world, &github, || run(&reconciler));
    github.busy(runner);
    world.start_job(&lin(), &job, None);
    let consumed = RegistrationCommand::RecordConsumed {
        request_id: RunnerRequestId(7),
    };
    let refused = AttemptCommand::BindJob {
        request_id: RunnerRequestId(7),
    };
    let unread = run(&reconciler);
    assert_eq!(
        restarted::<RunnerRegistration>(&store, orphan, 0xA3, consumed),
        None
    );
    assert_eq!(
        restarted::<Attempt>(&store, orphan, 0xA4, refused),
        Some("jit_presumed_leaked")
    );
    world.trusted_jobs(&lin(), 1);

    // when: the reconciler passes, the VM it reserves is prepared, and it passes again
    let reserved = run(&reconciler);
    prepare_all(&mut world);
    let granted = run(&reconciler);

    // then: the second job has a VM and then a runner of its own; the busy one is asked nothing,
    // and nothing more is started once the job is served
    assert_eq!(reservations(&unread.accepted), 0);
    assert_eq!(reservations(&reserved.accepted), 1, "{reserved:?}");
    let started = activated(&granted.accepted);
    assert_eq!(started.len(), 1, "{granted:?}");
    assert_ne!(started[0], orphan);
    let settled = run(&reconciler);
    assert_eq!(reservations(&settled.pass.commands), 0);
    assert!(activated(&settled.pass.commands).is_empty());
    assert!(
        [&reserved, &granted, &settled]
            .iter()
            .all(|r| retired(r).is_empty() && failed_retirements(r).is_empty())
    );
    assert_eq!(github.api.runner_removals(), 0);
}

/// Starts every reservation and drives each VM to Prepared (P2, P6, the data plane's answers).
fn prepare_all(world: &mut World<'_>) {
    for (host, attempt) in world.unstarted() {
        assert!(world.start(&host, attempt));
        for _ in 0..12 {
            if world.attempt(attempt).phase == Phase::Prepared {
                break;
            }
            world.progress(attempt, None);
        }
        assert_eq!(world.attempt(attempt).phase, Phase::Prepared);
    }
}

#[test]
fn should_ask_an_orphaned_runner_nothing_when_its_registration_shows_its_job() {
    // given: an orphaned runner busy with a job its registration consumed, its host draining and
    // the run stopping
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let github = GitHub::new();
    let reconciler = reconciler(&store, &journal);
    let (mut world, _) = prepared_fleet(&store, &journal, &clock, 1);
    let (orphan, runner, job) =
        orphaned_listening(&store, &mut world, &github, || run(&reconciler));
    github.busy(runner);
    world.start_job(&lin(), &job, None);
    let consumed = RegistrationCommand::RecordConsumed {
        request_id: RunnerRequestId(7),
    };
    assert_eq!(
        restarted::<RunnerRegistration>(&store, orphan, 0xA3, consumed),
        None
    );
    let manager = github.manager_of(&store, RESTARTED);
    reconciler.set_stopping(Some(h1()));

    // when: 200 passes and steps while the job runs, then its completion and one step
    for _ in 0..PASSES {
        let pass = run(&reconciler);
        let asks = |c: &&PassCommand| matches!(c, PassCommand::Retire { attempt_id, .. } if *attempt_id == orphan);
        assert!(!pass.pass.commands.iter().any(|c| asks(&c)), "{pass:?}");
        let _step = block_on(manager.step(orphan));
    }
    let during = github.api.runner_removals();
    let kept = world.attempt(orphan);
    github
        .api
        .complete_job(runner, JobResult::Succeeded)
        .unwrap_or_else(|e| panic!("{e}"));
    let completed = RegistrationCommand::RecordCompleted {
        result: JobResult::Succeeded,
    };
    assert_eq!(
        restarted::<RunnerRegistration>(&store, orphan, 0xA5, completed),
        None
    );
    let done = block_on(manager.step(orphan));

    // then: only the leaked runner's own removal was asked, once; the job over, the attempt is
    // retired at once, well within the interval
    assert_eq!(during, 1);
    assert_eq!(kept.phase, Phase::Listening);
    assert_eq!(done, Ok(Step::Moved));
    assert_eq!(world.attempt(orphan).phase, Phase::Retiring);
}
