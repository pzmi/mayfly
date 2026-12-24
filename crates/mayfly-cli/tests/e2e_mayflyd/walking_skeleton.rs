//! The walking skeleton (E2E-01, plan §14 phase 3). Four runs:
//!
//! 1. a static demand of one prepared VM and one job: the job runs to its end, the VM is
//!    deleted and its slot released;
//! 2. a demand of three on two slots, three jobs run through it: never more than two VMs or
//!    leases at any point;
//! 3. `mayflyd` killed (SIGKILL) while a clone is in flight, then started again: the restart
//!    adopts the cloning attempt and resolves its clone by the recovery inventory, and the
//!    attempt reaches `prepared` with one lease, one VM and one clone, no name cloned twice;
//! 4. the two planes as two processes over the link socket (LNK-01): the data plane alone killed
//!    while a clone is in flight, then started again; the control plane, never restarted, adopts
//!    the attempt and one job runs to its end on its VM.
//!
//! The test hands a queued job to the runner registered for a VM once that VM's runner is
//! launched (`runner_launched`), and completes the job once mayfly recorded the runner's exit
//! (`runner_exited`). The fake guest runner runs its job for [`JOB_MS`] after its launch.

use std::collections::BTreeSet;

use mayfly_fake_github::Flow;
use mayfly_testkit_shared::poll;
use serde_json::Value;

use crate::harness::{Budget, Demand, Events, Reaped, Setup, World};

/// How long the fake guest runner runs its job after its launch, then exits 0: long enough for
/// the test to hand it the job before it ends, which a poll does within milliseconds of the
/// launch's record. A runner that ended first would only leave its job to the next runner: each
/// test waits for its jobs to finish, not for a number of runners.
const JOB_MS: u64 = 5_000;

/// Holds the attempt's clone once it has cloned (the base's clone of the pulled image is the
/// first clone and passes): the VM exists, the clone never answers.
const CLONE_HANGS: &str = "\n[[rule]]\nid = \"attempt-clone-hangs\"\ncommand = \"clone\"\nskip = 1\ntimes = 1\naction = \"hang_after_effect\"\n";

/// GHES's offer flow over `demand`, each runner running for [`JOB_MS`], with fake-tart's
/// `faults`.
fn setup(demand: Demand, faults: &'static str) -> Setup {
    Setup {
        demand,
        flow: Flow::Acquire,
        pool: "",
        job_ms: Some(JOB_MS),
        faults,
    }
}

/// The clone a killed `mayflyd` left behind, hung by fake-tart's `hang_after_effect` (which
/// never ends by itself): SIGKILLed by its pid, a process this test's daemon started, when
/// [`HungClone::end`] runs or the guard is dropped (a test that panicked first), then waited for
/// until it is gone or a zombie its new parent reaps, within the test's cleanup budget. Test
/// support that keeps a live child stops it.
pub(crate) struct HungClone(Option<rustix::process::Pid>, Budget);

impl HungClone {
    /// Waits for the `attempt-clone-hangs` fault to hold the attempt's clone; the clone and its
    /// argv.
    pub(crate) fn landed(world: &World) -> (Self, Vec<String>) {
        let mut held = None;
        poll::wait_until(
            world.budget.waits(),
            "the attempt's clone held, in fake-tart's invocation log",
            || {
                let log = world.invocations();
                held = log
                    .iter()
                    .find(|r| r["event"] == "fault" && r["rule"] == "attempt-clone-hangs")
                    .and_then(|fault| {
                        log.iter()
                            .find(|r| r["event"] == "invoke" && r["inv"] == fault["inv"])
                    })
                    .cloned();
                held.is_some()
            },
        );
        let held = held.expect("the held clone");
        let hung = Self(
            held["pid"]
                .as_u64()
                .and_then(|p| i32::try_from(p).ok())
                .and_then(rustix::process::Pid::from_raw),
            world.budget,
        );
        assert!(hung.0.is_some(), "the clone's pid: {held}");
        let argv = held["argv"]
            .as_array()
            .expect("argv")
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        (hung, argv)
    }

    pub(crate) fn end(&mut self) {
        let Some(pid) = self.0.take() else {
            return;
        };
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        let stat = format!("/proc/{}/stat", pid.as_raw_nonzero());
        let bound = self.1.cleanup();
        let _ = poll::try_wait_until(bound, "the hung clone to end after SIGKILL", || {
            std::fs::read_to_string(&stat).map_or(true, |s| {
                s.rsplit_once(')')
                    .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
            })
        });
    }
}

impl Drop for HungClone {
    fn drop(&mut self) {
        self.end();
    }
}

/// Plays GitHub's side for every launched runner, once per call: hands a waiting job to each
/// runner whose launch mayfly recorded and that holds none, and completes the job of each runner
/// whose exit mayfly recorded, once (`completed` holds the jobs completed so far).
fn play_github(world: &World, events: &Events, jobs: &[u64], completed: &mut BTreeSet<u64>) {
    let fake = &world.github.fake;
    for history in events.attempts().values() {
        let Some(vm) = history.vm.as_deref() else {
            continue;
        };
        let Some(runner) = world.github.runner_named(vm) else {
            continue;
        };
        let holding = fake.world().runners.get(&runner).and_then(|r| r.job);
        match holding {
            None if history.has("runner_launched") && !history.has("runner_exited") => {
                // the fake refuses a job not yet assigned to the scale set: the next call retries
                for job in jobs.iter().filter(|j| !completed.contains(j)) {
                    if fake.start_job(*job, runner).is_ok() {
                        break;
                    }
                }
            }
            Some(job) if history.has("runner_exited") && completed.insert(job) => {
                fake.complete_job(job, "succeeded")
                    .expect("the job completes");
            }
            _ => {}
        }
    }
}

#[test]
fn should_run_one_job_delete_its_vm_and_release_its_slot_when_the_static_demand_is_one() {
    // given: one VM prepared ahead of demand on a host of two slots; one job queued at GitHub
    // for the pool, which the listener acquires and the reconciler grants a VM for
    let world = World::new(&setup(
        Demand {
            vm_slots: 2,
            min_prepared: 1,
            max_running: 2,
        },
        "",
    ));
    let reaped = Reaped(&world);
    let job = world.github.queue_job(9);
    let daemon = world.start();

    // when: the runner is launched in its VM and takes the job, its job ends in the guest (the
    // exit recorded by the data plane's status read), and GitHub completes the job; then the
    // attempt's VM is deleted and its slot released
    let mut completed = BTreeSet::new();
    let events = world.await_events(
        world.budget.waits(),
        "the job's VM deleted and its slot released, in mayfly events",
        |events| {
            play_github(&world, events, &[job], &mut completed);
            completed.contains(&job)
                && events.attempts().iter().any(|(id, h)| {
                    h.has("runner_exited") && h.has("vm_deleted") && events.released(id)
                })
        },
    );
    let status = world.status();
    let vms = world.vms();
    let stopped = daemon.terminate();
    drop(reaped);

    // then: one job ran, on one runner minted once; its attempt went the whole way, retired
    // `job_done`; its VM deleted through Tart and gone; its slot released, which the pool
    // refilled within the two slots
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    assert!(world.github.finished(job, "succeeded"), "the job finished");
    assert_eq!(
        world.github.fake.counts().jit_configs,
        1,
        "minted once (I19)"
    );
    let attempts = events.attempts();
    let ran: Vec<_> = attempts
        .iter()
        .filter(|(_, h)| h.has("runner_launched"))
        .collect();
    assert_eq!(ran.len(), 1, "one runner launched: {attempts:?}");
    let (attempt, history) = ran[0];
    for kind in [
        "attempt_started",
        "attempt_prepared",
        "runner_launched",
        "runner_exited",
        "attempt_retired",
        "vm_deleted",
    ] {
        assert!(history.has(kind), "{kind}: {history:?}");
    }
    assert_eq!(history.retired.as_deref(), Some("job_done"), "{history:?}");
    let vm = history.vm.clone().expect("the attempt's VM");
    assert!(world.effects("vm_deleted").contains(&vm), "deleted by tart");
    assert!(!vms.contains(&vm), "{vm} still listed: {vms:?}");
    assert!(events.released(attempt), "the slot released");
    assert!(
        world.github.runner_named(&vm).is_none(),
        "GitHub removed the runner that ran the job"
    );
    assert!(events.peak_leases() <= 2 && world.peak_vms() <= 2);
    assert!(
        status["attempts"]["unknown_effects"] == 0,
        "no effect left unknown: {status}"
    );
    world
        .github
        .assert_absent_from(&world.daemon_output(), "mayflyd's stderr");
    world
        .github
        .assert_absent_from(&stopped.stdout, "mayflyd's stdout");
    let tart_log = std::fs::read_to_string(world.tart_home().join("invocations.jsonl"))
        .expect("the fake's log");
    world.github.assert_absent_from(&tart_log, "the tart log");
}

#[test]
fn should_never_hold_more_than_two_vms_when_three_are_wanted_on_two_slots() {
    // given: a pool that wants three VMs prepared (and may run three) on a host of two slots;
    // three jobs queued at GitHub for it
    let world = World::new(&setup(
        Demand {
            vm_slots: 2,
            min_prepared: 3,
            max_running: 3,
        },
        "",
    ));
    let reaped = Reaped(&world);
    let jobs: Vec<u64> = (21..=23).map(|run| world.github.queue_job(run)).collect();
    let daemon = world.start();

    // when: the three jobs run through the two slots, each on a VM that is deleted afterwards
    // and replaced
    let mut completed = BTreeSet::new();
    let events = world.await_events(
        world.budget.waits(),
        "the three jobs completed and their VMs deleted, in mayfly events",
        |events| {
            play_github(&world, events, &jobs, &mut completed);
            let attempts = events.attempts();
            let done = attempts
                .iter()
                .filter(|(id, h)| {
                    h.has("runner_exited") && h.has("vm_deleted") && events.released(id)
                })
                .count();
            completed.len() == jobs.len() && done >= jobs.len()
        },
    );
    let stopped = daemon.terminate();
    drop(reaped);

    // then: every job ran; more attempts started than there are slots, yet the host never held
    // more than two leases, and fake-tart never held more than two of the pool's VMs at once
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    for job in &jobs {
        assert!(world.github.finished(*job, "succeeded"), "job {job}");
    }
    let attempts = events.attempts();
    let started_vms: Vec<_> = attempts.values().filter_map(|h| h.vm.clone()).collect();
    assert!(
        started_vms.len() > 2,
        "a third VM started once a slot was released: {attempts:?}"
    );
    assert_eq!(
        events.peak_leases(),
        2,
        "the host held both slots, never more: {:?}",
        events.slots()
    );
    assert_eq!(
        world.peak_vms(),
        2,
        "fake-tart held two of the pool's VMs at most: {:?}",
        world.invocations()
    );
    let unique: BTreeSet<_> = started_vms.iter().collect();
    assert_eq!(unique.len(), started_vms.len(), "a VM name per attempt");
}

/// The crash of Accept 3: the killed run recorded unclean, recovery completed, the cloning
/// attempt adopted under the new run, its clone (sent and unanswered when the run died) made
/// `Unknown` by the adoption and resolved by the recovery inventory, which lists it, so the
/// attempt moves on at recovery instead of at the clone's ten-minute deadline
/// (`DirectiveTimeouts::clone`). The test waits, within its whole budget, for that attempt to be
/// `prepared`, then asserts the steady state: one attempt, one lease, one VM, its name cloned
/// once and never deleted, and no effect left unknown.
#[test]
fn should_adopt_the_clone_without_a_duplicate_when_mayflyd_is_killed_mid_clone_and_restarted() {
    // given: one VM prepared ahead of demand, and the first attempt's clone made to hang once
    // it has cloned (fake-tart's `hang_after_effect`; the base's clone of the pulled image is
    // the first clone and passes): the VM exists, the clone never answers
    let world = World::new(&setup(
        Demand {
            vm_slots: 2,
            min_prepared: 1,
            max_running: 2,
        },
        CLONE_HANGS,
    ));
    let reaped = Reaped(&world);
    let first = world.start();
    let (mut hung, argv) = HungClone::landed(&world);
    let hung_vm = argv.get(2).cloned().unwrap_or_default();
    // The relay hands a frame to the link before it records `DirectiveSent`, so the fault alone
    // does not say the send is on record. A kill between the two takes the held path (the clone
    // stays in flight and is sent again under the new epoch), which records no
    // `directive_outcome_unknown`; this test pins the path where the send was recorded.
    let _sent = world.await_events(
        world.budget.waits(),
        "the held clone's send recorded (`directive_sent`), in mayfly events",
        |events| {
            events
                .attempts()
                .values()
                .any(|h| h.vm.as_deref() == Some(hung_vm.as_str()) && h.has("directive_sent"))
        },
    );

    // when: mayflyd is killed with the clone in flight; the clone its run started then ends
    // without an answer, and mayflyd starts again, recovers, and carries the adopted attempt on
    first.kill();
    // The fault hangs forever, so the test ends the orphaned clone itself (a `tart clone` left
    // by a killed mayflyd keeps running in its own process group, and nothing reaps it).
    hung.end();
    let second = world.start();
    let events = world.await_events(
        world.budget.waits(),
        "the cloning attempt adopted by the second run and prepared, in mayfly events",
        |events| {
            events
                .host_run_kinds()
                .iter()
                .filter(|k| *k == "recovery_completed")
                .count()
                == 2
                && events.attempts().values().any(|h| {
                    h.vm.as_deref() == Some(hung_vm.as_str())
                        && h.has("attempt_adopted")
                        && h.has("attempt_prepared")
                })
        },
    );
    let status = world.status();
    let vms = world.vms();
    let stopped = second.terminate();
    drop(reaped);

    // then: the held clone was the attempt's, from the base; the killed run is recorded unclean
    // and the restart recovered; the attempt is adopted with its VM kept and prepared, with
    // nothing duplicated: one attempt, one lease, one VM, its name cloned once, never deleted
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    assert_eq!(argv.first().map(String::as_str), Some("clone"), "{argv:?}");
    assert!(
        argv.get(1).is_some_and(|base| base.starts_with("mfb-")),
        "{argv:?}"
    );
    assert!(hung_vm.starts_with("mf-"), "{argv:?}");
    let kinds = events.host_run_kinds();
    assert!(
        kinds.iter().any(|k| k == "previous_run_ended_unclean"),
        "{kinds:?}"
    );
    let attempts = events.attempts();
    let started_vms: Vec<_> = attempts.values().filter_map(|h| h.vm.clone()).collect();
    assert_eq!(started_vms, std::slice::from_ref(&hung_vm), "{attempts:?}");
    assert_eq!(world.effects("vm_cloned"), std::slice::from_ref(&hung_vm));
    assert!(world.effects("vm_deleted").is_empty());
    assert_eq!(vms, BTreeSet::from([hung_vm.clone()]));
    assert_eq!(status["hosts"][0]["leases"], 1, "{status}");
    assert_eq!(events.peak_leases(), 1, "{:?}", events.slots());
    assert!(
        status["attempts"]["unknown_effects"] == 0,
        "the clone's Unknown resolved by the inventory: {status}"
    );
    let adopted = attempts
        .values()
        .find(|h| h.vm.as_deref() == Some(hung_vm.as_str()))
        .expect("the adopted attempt");
    for kind in [
        "attempt_adopted",
        "directive_outcome_unknown",
        "vm_cloned",
        "attempt_prepared",
    ] {
        assert!(adopted.has(kind), "{kind}: {adopted:?}");
    }
}

/// LNK-01's Accept (F31): the data plane is a process of its own and is SIGKILLed with a clone in
/// flight. The control plane, the same process throughout, waits for the next data plane, mints a
/// newer epoch for it, makes the clone sent and unanswered `Unknown`, resolves it by that session's
/// inventory and carries the attempt on; a job then runs on its VM, its JIT config having crossed
/// the socket. Nothing is cloned twice, and no secret is in either process's output.
#[test]
fn should_carry_the_attempt_on_and_run_its_job_when_the_data_plane_alone_is_killed_mid_clone() {
    // given: two processes, one VM prepared ahead of demand, and the attempt's clone held once it
    // has cloned
    let world = World::new(&setup(
        Demand {
            vm_slots: 1,
            min_prepared: 1,
            max_running: 1,
        },
        CLONE_HANGS,
    ));
    let reaped = Reaped(&world);
    let mut control = world.start_control();
    let first = world.start_data();
    control.ready(world.budget.waits());
    let (mut hung, argv) = HungClone::landed(&world);
    let vm = argv.get(2).cloned().unwrap_or_default();
    // as in the third test: the path where the send is on record when the kill lands
    let _sent = world.await_events(
        world.budget.waits(),
        "the held clone's send recorded (`directive_sent`), in mayfly events",
        |events| {
            events
                .attempts()
                .values()
                .any(|h| h.vm.as_deref() == Some(vm.as_str()) && h.has("directive_sent"))
        },
    );

    // when: the data plane alone is killed and started again, and a job is queued for the pool
    first.kill();
    hung.end();
    let second = world.start_data();
    control.ready(world.budget.waits());
    let job = world.github.queue_job(9);
    let mut completed = BTreeSet::new();
    let events = world.await_events(
        world.budget.waits(),
        "the job run on the adopted attempt's VM and the VM deleted, in mayfly events",
        |events| {
            play_github(&world, events, &[job], &mut completed);
            completed.contains(&job)
                && events.attempts().iter().any(|(id, h)| {
                    h.vm.as_deref() == Some(vm.as_str())
                        && h.has("runner_exited")
                        && h.has("vm_deleted")
                        && events.released(id)
                })
        },
    );
    let control_stopped = control.terminate();
    let data_stopped = second.terminate();
    drop(reaped);

    // then: one control plane recovered twice, the second time from the killed session
    assert_eq!(
        (control_stopped.code, data_stopped.code),
        (Some(0), Some(0))
    );
    let kinds = events.host_run_kinds();
    let count = |kind: &str| kinds.iter().filter(|k| *k == kind).count();
    assert_eq!(count("run_started"), 2, "{kinds:?}");
    assert_eq!(count("previous_run_ended_unclean"), 1, "{kinds:?}");
    assert_eq!(count("recovery_completed"), 2, "{kinds:?}");
    assert!(world.github.finished(job, "succeeded"), "the job finished");
    assert_eq!(
        world.github.fake.counts().jit_configs,
        1,
        "minted once (I19)"
    );
    let attempts = events.attempts();
    let ran = attempts
        .values()
        .find(|h| h.vm.as_deref() == Some(vm.as_str()))
        .expect("the adopted attempt");
    for kind in [
        "attempt_adopted",
        "directive_outcome_unknown",
        "vm_cloned",
        "attempt_prepared",
        "runner_launched",
        "runner_exited",
    ] {
        assert!(ran.has(kind), "{kind}: {ran:?}");
    }
    assert_eq!(ran.retired.as_deref(), Some("job_done"), "{ran:?}");
    let clones = world.effects("vm_cloned");
    assert_eq!(clones.iter().filter(|c| **c == vm).count(), 1, "{clones:?}");
    assert!(events.peak_leases() <= 1 && world.peak_vms() <= 1);
    let data_log = std::fs::read_to_string(world.data_log()).expect("the data plane's stderr");
    for (output, of) in [
        (&world.daemon_output(), "the control plane's stderr"),
        (&control_stopped.stdout, "the control plane's stdout"),
        (&data_log, "the data plane's stderr"),
        (&data_stopped.stdout, "the data plane's stdout"),
    ] {
        world.github.assert_absent_from(output, of);
    }
}
