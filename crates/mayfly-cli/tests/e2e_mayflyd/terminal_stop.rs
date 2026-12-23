//! Terminal mode's graceful stop over real jobs (RT-05b; ADR 0031, amended; dm P11, P12): Ctrl-C
//! (a SIGINT to this test's own daemon) while the host holds an idle listening runner, a prepared
//! VM and a busy one.
//!
//! After the daemon exited nothing answers `mayfly events`, so what the stop left is read from
//! GitHub's own runner list and from fake-tart, and what it recorded from the next start.

use std::collections::BTreeSet;

use mayfly_fake_github::{Flow, Route};
use mayfly_testkit_shared::poll;

use crate::harness::{Daemon, Demand, Events, Reaped, Setup, World};

/// The second Ctrl-C's warning on stderr (ADR 0031): it names what the next press does.
const WARNING: &str = "press Ctrl-C again to stop now";

/// One attempt of the world: its id, its VM and, once launched, its runner's id at GitHub.
struct Held {
    attempt: String,
    vm: String,
}

/// The three attempts a stop meets.
struct Three {
    /// Its runner listens; its job was cancelled.
    idle: Held,
    /// Its VM is prepared, no runner in it.
    prepared: Held,
    /// Its runner runs `job`.
    busy: Held,
    job: u64,
}

/// A pool of three slots, one VM kept ahead of demand; a runner runs until the test ends it.
fn world() -> World {
    World::new(&Setup {
        demand: Demand {
            vm_slots: 3,
            min_prepared: 1,
            max_running: 3,
        },
        flow: Flow::Direct,
        pool: "allowed_repositories = [\"example-org/app\"]",
        job_ms: None,
        faults: "",
    })
}

/// The attempts whose stream holds every kind of `with` and none of `without`.
fn attempts(events: &Events, with: &[&str], without: &[&str]) -> Vec<Held> {
    events
        .attempts()
        .into_iter()
        .filter(|(_, h)| with.iter().all(|k| h.has(k)) && !without.iter().any(|k| h.has(k)))
        .filter_map(|(attempt, h)| Some(Held { attempt, vm: h.vm? }))
        .collect()
}

/// Starts the daemon and brings the host to one idle runner, one prepared VM and one busy runner.
fn three(world: &World) -> (Daemon, Three) {
    let daemon = world.start();
    let held = hold_three(world);
    (daemon, held)
}

/// The same host under the split roles (ADR 0094): the control plane, then the data plane.
fn three_split(world: &World) -> (Daemon, Daemon, Three) {
    let mut control = world.start_control();
    let data = world.start_data();
    control.ready(world.budget.waits());
    let held = hold_three(world);
    (control, data, held)
}

/// Brings a started host to one idle runner, one prepared VM and one busy runner.
fn hold_three(world: &World) -> Three {
    let (job, cancelled) = (world.github.queue_job(1), world.github.queue_job(2));
    let launched = world.await_events(
        world.budget.waits(),
        "two runners launched and one VM prepared beside them, in mayfly events",
        |events| {
            attempts(events, &["runner_launched"], &[]).len() == 2
                && attempts(events, &["attempt_prepared"], &["runner_launched"]).len() == 1
        },
    );
    let mut runners = attempts(&launched, &["runner_launched"], &[]);
    let (idle, busy) = (runners.remove(0), runners.remove(0));
    let prepared = attempts(&launched, &["attempt_prepared"], &["runner_launched"]).remove(0);
    let fake = &world.github.fake;
    for held in [&idle, &busy] {
        let runner = world.github.runner_named(&held.vm).expect("its runner");
        fake.set_runner_online(runner, true)
            .expect("the runner reports in");
    }
    let runner = world.github.runner_named(&busy.vm).expect("its runner");
    fake.start_job(job, runner)
        .expect("the runner takes the job");
    fake.cancel_job(cancelled).expect("the job is cancelled");
    let _bound = world.await_events(
        world.budget.waits(),
        "the job bound to its runner's attempt, in mayfly events",
        |events| events.has(&busy.attempt, "job_bound"),
    );
    Three {
        idle,
        prepared,
        busy,
        job,
    }
}

/// Waits until the stop deleted the idle runner's VM and the prepared one, the busy one standing.
fn await_only_the_busy_one(world: &World, held: &Three) -> Events {
    world.await_events(
        world.budget.waits(),
        "the idle and the prepared VM deleted and their slots released, in mayfly events",
        |events| {
            [&held.idle, &held.prepared]
                .iter()
                .all(|h| events.has(&h.attempt, "vm_deleted") && events.released(&h.attempt))
        },
    )
}

/// What of the world is no attempt's VM: the pulled image and the base made of it, which a stop never touches.
fn bases(world: &World) -> BTreeSet<String> {
    world
        .all_vms()
        .into_iter()
        .filter(|name| !name.starts_with("mf-"))
        .collect()
}

/// Ctrl-C again, and the warning it prints.
fn press_again(world: &World, daemon: &Daemon) {
    daemon.interrupt();
    poll::wait_until(
        world.budget.waits(),
        "the second Ctrl-C's warning on stderr",
        || world.daemon_output().contains(WARNING),
    );
}

#[test]
fn should_leave_no_runner_and_no_vm_when_ctrl_c_is_pressed_over_an_idle_a_prepared_and_a_busy_one()
{
    // given
    let world = world();
    let reaped = Reaped(&world);
    let (daemon, held) = three(&world);
    let before = bases(&world);

    // when: Ctrl-C; the idle and the prepared one go while the job runs; a second press only
    // warns; then the job ends
    daemon.interrupt();
    let waiting = await_only_the_busy_one(&world, &held);
    let during = world.vms();
    press_again(&world, &daemon);
    let warned = world.vms();
    let fake = &world.github.fake;
    fake.complete_job(held.job, "succeeded")
        .expect("the job completes");
    world.end_runner(&held.busy.vm);
    let stopped = daemon.exited(world.budget.waits(), "mayflyd to exit once the job ended");
    drop(reaped);

    // then: the idle runner was removed at GitHub before its attempt was retired; the busy one's VM
    // stood until its job succeeded; nothing is left but the image and its base
    let at = |stream: &str, kind: &str| {
        waiting
            .recorded_at(&format!("{stream}-{}", held.idle.attempt), kind)
            .unwrap_or_else(|| panic!("no {kind}: {:?}", waiting.attempts()))
    };
    assert!(at("registration", "registration_deregistered") <= at("attempt", "attempt_retired"));
    for idle in [&held.idle, &held.prepared] {
        let history = &waiting.attempts()[&idle.attempt];
        assert_eq!(history.retired.as_deref(), Some("drain"), "{history:?}");
    }
    let only_busy = BTreeSet::from([held.busy.vm.clone()]);
    assert_eq!((during, warned), (only_busy.clone(), only_busy));
    assert_eq!(stopped.code, Some(0));
    assert!(world.github.finished(held.job, "succeeded"));
    assert_eq!(world.github.fake.world().runners.len(), 0, "no runner left");
    assert_eq!(world.vms(), BTreeSet::new());
    assert_eq!(world.effects("vm_cloned").len(), 3, "nothing new started");
    assert!(before.iter().any(|b| b.starts_with("mfb-")), "{before:?}");
    assert_eq!(bases(&world), before);
    world
        .github
        .assert_absent_from(&world.daemon_output(), "mayflyd's stderr");
}

#[test]
fn should_leave_the_busy_vm_running_and_recorded_when_the_third_ctrl_c_forces_the_stop() {
    // given: the graceful stop waits for the job alone, and one more press warned
    let world = world();
    let reaped = Reaped(&world);
    let (daemon, held) = three(&world);
    daemon.interrupt();
    let _waiting = await_only_the_busy_one(&world, &held);
    press_again(&world, &daemon);

    // when: the third press; then the next start, and the job's end
    daemon.interrupt();
    let forced = daemon.exited(world.budget.waits(), "mayflyd to exit on the third Ctrl-C");
    let (left, ended) = (world.vms(), world.effects("vm_stopped"));
    let registered = world.github.runner_named(&held.busy.vm);
    let next = world.start();
    let adopted = world.events();
    let fake = &world.github.fake;
    fake.complete_job(held.job, "succeeded")
        .expect("the job completes");
    world.end_runner(&held.busy.vm);
    let events = world.await_events(
        world.budget.waits(),
        "the adopted attempt's VM deleted, in mayfly events",
        |events| events.has(&held.busy.attempt, "vm_deleted"),
    );
    let stopped = next.terminate();
    drop(reaped);

    // then: the busy VM ran on with its runner registered and nothing asked of it; the next start
    // took it over and finished its job
    assert_eq!((forced.code, stopped.code), (Some(0), Some(0)));
    assert_eq!(left, BTreeSet::from([held.busy.vm.clone()]));
    assert!(!ended.contains(&held.busy.vm), "{ended:?}");
    assert!(registered.is_some(), "its runner stays registered");
    let kept = &adopted.attempts()[&held.busy.attempt];
    assert!(!kept.has("retirement_requested"), "{kept:?}");
    assert!(!kept.has("attempt_retired"), "{kept:?}");
    let history = &events.attempts()[&held.busy.attempt];
    assert_eq!(history.retired.as_deref(), Some("job_done"), "{history:?}");
}

#[test]
fn should_follow_the_job_to_its_end_when_ctrl_c_reaches_the_control_plane_alone() {
    // given: the two planes as two processes, in terminals of their own
    let world = world();
    let reaped = Reaped(&world);
    let (control, data, held) = three_split(&world);

    // when: Ctrl-C in the control plane's terminal; then the job ends
    control.interrupt();
    let waiting = await_only_the_busy_one(&world, &held);
    let during = world.vms();
    let fake = &world.github.fake;
    fake.complete_job(held.job, "succeeded")
        .expect("the job completes");
    world.end_runner(&held.busy.vm);
    let stopped = control.exited(world.budget.waits(), "the control plane to exit");
    let left = world.vms();
    let data_stopped = data.terminate();
    drop(reaped);

    // then: as `--role all` stops; the data plane carried it out and was still there afterwards
    for idle in [&held.idle, &held.prepared] {
        let history = &waiting.attempts()[&idle.attempt];
        assert_eq!(history.retired.as_deref(), Some("drain"), "{history:?}");
    }
    assert_eq!(during, BTreeSet::from([held.busy.vm.clone()]));
    assert_eq!((stopped.code, data_stopped.code), (Some(0), Some(0)));
    assert!(world.github.finished(held.job, "succeeded"));
    assert_eq!(world.github.fake.world().runners.len(), 0, "no runner left");
    assert_eq!(left, BTreeSet::new());
}

#[test]
fn should_end_without_waiting_for_the_job_when_one_ctrl_c_reaches_both_planes() {
    // given: the two planes in one terminal
    let world = world();
    let reaped = Reaped(&world);
    let (control, data, held) = three_split(&world);

    // when: one Ctrl-C, which reaches both; the job is never ended
    data.interrupt();
    control.interrupt();
    let bound = world.budget.waits();
    let data_stopped = data.exited(bound, "the data plane to exit");
    let bound = world.budget.waits();
    let stopped = control.exited(bound, "the control plane to exit with the job running");
    let (left, ended) = (world.vms(), world.effects("vm_stopped"));
    let registered = world.github.runner_named(&held.busy.vm);
    drop(reaped);

    // then: the job's VM and its runner were left as they were
    assert_eq!((stopped.code, data_stopped.code), (Some(0), Some(0)));
    assert!(left.contains(&held.busy.vm), "{left:?}");
    assert!(!ended.contains(&held.busy.vm), "{ended:?}");
    assert!(registered.is_some(), "its runner stays registered");
}

#[test]
fn should_end_the_stop_when_the_data_plane_leaves_while_the_job_is_waited_for() {
    // given: a control plane whose graceful stop waits for the job alone
    let world = world();
    let reaped = Reaped(&world);
    let (control, data, held) = three_split(&world);
    control.interrupt();
    let _waiting = await_only_the_busy_one(&world, &held);

    // when: the data plane is stopped too, the job still running
    let data_stopped = data.terminate();
    let bound = world.budget.waits();
    let stopped = control.exited(bound, "the control plane to exit with the job running");
    let (left, ended) = (world.vms(), world.effects("vm_stopped"));
    drop(reaped);

    // then: the stop ended there, the job's VM running on
    assert_eq!((stopped.code, data_stopped.code), (Some(0), Some(0)));
    assert_eq!(left, BTreeSet::from([held.busy.vm.clone()]));
    assert!(!ended.contains(&held.busy.vm), "{ended:?}");
}

/// A pool of one slot and nothing kept ahead of demand, whose graceful stop waits ten seconds at
/// most.
fn impatient() -> World {
    World::new(&Setup {
        demand: Demand {
            vm_slots: 1,
            min_prepared: 0,
            max_running: 1,
        },
        flow: Flow::Direct,
        pool: "allowed_repositories = [\"example-org/app\"]\n\n[shutdown]\nbusy_wait = \"10s\"",
        job_ms: None,
        faults: "",
    })
}

/// Starts the daemon and brings its host to one listening runner whose job was cancelled.
fn idle(world: &World) -> (Daemon, Held) {
    let job = world.github.queue_job(1);
    let daemon = world.start();
    let launched = world.await_events(
        world.budget.waits(),
        "a runner launched, in mayfly events",
        |events| !attempts(events, &["runner_launched"], &[]).is_empty(),
    );
    let held = attempts(&launched, &["runner_launched"], &[]).remove(0);
    let fake = &world.github.fake;
    let runner = world.github.runner_named(&held.vm).expect("its runner");
    fake.set_runner_online(runner, true)
        .expect("the runner reports in");
    fake.cancel_job(job).expect("the job is cancelled");
    (daemon, held)
}

#[test]
fn should_leave_the_vm_for_the_next_start_when_github_never_answers_the_removal() {
    // given: an idle runner, and a GitHub that does not answer its removal
    let world = impatient();
    let reaped = Reaped(&world);
    let (daemon, held) = idle(&world);
    let removal = world.github.fake.hold(Route::RemoveRunner);

    // when: Ctrl-C once, until the wait runs out; then GitHub answers again and the daemon starts
    daemon.interrupt();
    let bound = world.budget.waits();
    let stopped = daemon.exited(bound, "mayflyd to exit once its busy wait ran out");
    let (asked, left) = (removal.arrivals(), world.vms());
    let touched = world.effects("vm_stopped");
    removal.release();
    let next = world.start();
    let events = world.await_events(
        world.budget.waits(),
        "the runner's attempt retired and its VM deleted, in mayfly events",
        |events| events.has(&held.attempt, "vm_deleted"),
    );
    let ended = next.terminate();
    drop(reaped);

    // then: unanswered, the VM was left running with its retirement requested; the next start
    // served that request
    assert_eq!((stopped.code, ended.code), (Some(0), Some(0)));
    assert!(asked > 0, "the removal reached GitHub");
    assert_eq!(left, BTreeSet::from([held.vm.clone()]));
    assert_eq!(touched, Vec::<String>::new());
    let history = &events.attempts()[&held.attempt];
    assert_eq!(history.retired.as_deref(), Some("drain"), "{history:?}");
    assert_eq!(world.github.runner_named(&held.vm), None);
}

#[test]
fn should_leave_the_exited_runners_vm_when_its_grace_outlasts_the_busy_wait() {
    // given: a runner that exited with no job known, which waits P12's five minutes for one
    let world = impatient();
    let reaped = Reaped(&world);
    let (daemon, held) = idle(&world);
    world.end_runner(&held.vm);
    let _exited = world.await_events(
        world.budget.waits(),
        "the runner's exit, in mayfly events",
        |events| events.has(&held.attempt, "runner_exited"),
    );

    // when: Ctrl-C once, until the wait runs out; then the next start
    daemon.interrupt();
    let bound = world.budget.waits();
    let stopped = daemon.exited(bound, "mayflyd to exit once its busy wait ran out");
    let left = world.vms();
    let next = world.start();
    let events = world.events();
    let ended = next.terminate();
    drop(reaped);

    // then: P24: the VM left, its attempt not retired and still the next start's
    assert_eq!((stopped.code, ended.code), (Some(0), Some(0)));
    assert_eq!(left, BTreeSet::from([held.vm.clone()]));
    let history = &events.attempts()[&held.attempt];
    assert!(!history.has("attempt_retired"), "{history:?}");
    assert!(!history.has("retirement_requested"), "{history:?}");
}
