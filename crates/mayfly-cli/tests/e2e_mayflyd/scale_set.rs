//! The scale set end to end (E2E-02; plan §7.2, §9; ADRs 0024, 0028, 0090): no VM is prepared
//! ahead of demand, so every VM here exists because the pool was assigned a job mayfly trusts.
//!
//! A runner runs in its guest until the test ends it ([`World::end_runner`]), except in the
//! backlog, whose runners end at once: a scripted test never races its own steps against a job's
//! length.
//!
//! Three limits of what is shown here:
//!
//! - fake-github knows no repository visibility, so no test here is about a public repository:
//!   the nearest is an allowed one behind a runner group that admits public ones, which is all
//!   mayfly itself sees (ADR 0045).
//! - No refusal sink exists yet (IMG-03), so a refused job that is not cancelled is failed by
//!   GitHub's own third release, the fallback of ADR 0090 (GH-00S, decision 5).
//! - A runner whose job was cancelled is retired as surplus only after five minutes (CP-11), more
//!   than a test here may wait, so the two deregistration tests show an operator's drain. The
//!   surplus path, removal before the stop and busy answer included, is shown at the component
//!   level (`crates/mayfly-control/tests/store/activation.rs::should_deregister_a_surplus_listening_runner_before_its_vm_stops_when_its_job_was_cancelled`,
//!   `should_keep_the_surplus_runner_when_github_answers_busy_for_its_removal`).

use std::collections::{BTreeMap, BTreeSet};

use mayfly_fake_github::{Flow, JobState, Route};
use mayfly_testkit_shared::poll;
use serde_json::Value;

use crate::harness::{Demand, Events, POOL, REPOSITORY, Reaped, Setup, World};

/// The jobs queued at once for the two slots.
const BACKLOG: usize = 100;

/// How many of [`BACKLOG`] the test runs to their end, not all of them: `mayflyd` reads a runner's
/// exit every ten seconds (`RUNNER_STATUS_EVERY`), so two slots end at most two jobs in ten
/// seconds, and the whole backlog took 635 s by hand, against the two minutes a test may take
/// (nextest's `ci` profile) and the five of the level (ver §2). Even at a period of one second it
/// took 110 s, more than [`World::budget`] leaves for a test's waits: all of it runs in a stage of
/// its own, weekly (E2E-03).
const RUN: usize = 4;

/// The pool's trust settings on github.com: two repositories of the organisation allowed.
pub(crate) const ALLOWED: &str =
    "allowed_repositories = [\"example-org/app\", \"example-org/site\"]";

/// One repository allowed, and each refused job's run cancelled.
const ALLOWED_CANCELLING: &str =
    "allowed_repositories = [\"example-org/app\"]\ncancel_refused_runs = true";

/// A pool of `slots` VMs at most and none ahead of demand, its runners ended by the test.
pub(crate) fn setup(flow: Flow, slots: u32, pool: &'static str) -> Setup {
    Setup {
        demand: Demand {
            vm_slots: slots,
            min_prepared: 0,
            max_running: slots,
        },
        flow,
        pool,
        job_ms: None,
        faults: "",
    }
}

/// A launched runner waiting for a job: its attempt, its VM and its id at GitHub.
pub(crate) struct Waiting {
    pub(crate) attempt: String,
    pub(crate) vm: String,
    pub(crate) runner: u64,
}

/// Waits until a runner's launch is recorded, and marks it online at GitHub, as a real one
/// reports in once it started.
pub(crate) fn await_runner(world: &World) -> Waiting {
    let events = world.await_events(
        world.budget.waits(),
        "a runner launched, in mayfly events",
        |events| events.attempts().values().any(|h| h.has("runner_launched")),
    );
    let (attempt, vm) = events
        .attempts()
        .into_iter()
        .find(|(_, h)| h.has("runner_launched"))
        .and_then(|(id, h)| Some((id, h.vm?)))
        .expect("the launched attempt and its VM");
    let runner = world.github.runner_named(&vm).expect("its runner");
    world
        .github
        .fake
        .set_runner_online(runner, true)
        .expect("the runner reports in");
    Waiting {
        attempt,
        vm,
        runner,
    }
}

/// Runs `job`, already taken by `waiting`'s runner, to its end: bound to the attempt, completed
/// at GitHub, the runner exited; then waits for the VM's deletion and the slot's release.
pub(crate) fn finish(world: &World, waiting: &Waiting, job: u64) -> Events {
    let _bound = world.await_events(
        world.budget.waits(),
        "the job bound to its runner's attempt, in mayfly events",
        |events| events.has(&waiting.attempt, "job_bound"),
    );
    world
        .github
        .fake
        .complete_job(job, "succeeded")
        .expect("the job completes");
    world.end_runner(&waiting.vm);
    await_gone(world, waiting)
}

/// Waits until the attempt's VM is deleted and its slot released.
fn await_gone(world: &World, waiting: &Waiting) -> Events {
    world.await_events(
        world.budget.waits(),
        "the attempt's VM deleted and its slot released, in mayfly events",
        |events| events.has(&waiting.attempt, "vm_deleted") && events.released(&waiting.attempt),
    )
}

/// Asserts that `events` and fake-tart hold one attempt and one VM, `waiting`'s, cloned once,
/// deleted once and gone, and that GitHub minted one runner.
fn assert_only_vm(world: &World, events: &Events, waiting: &Waiting) {
    let attempts = events.attempts();
    assert_eq!(
        attempts.keys().collect::<Vec<_>>(),
        [&waiting.attempt],
        "{attempts:?}"
    );
    let vm = std::slice::from_ref(&waiting.vm);
    assert_eq!(world.effects("vm_cloned"), vm);
    assert_eq!(world.effects("runner_launched"), vm);
    assert_eq!(world.effects("vm_deleted"), vm);
    assert_eq!(world.vms(), BTreeSet::new());
    assert_eq!(world.github.fake.counts().jit_configs, 1, "minted once");
}

/// Asserts [`assert_only_vm`], so no VM for a refused job (CP-11), and that `waiting`'s runner ran
/// one job to its end.
fn assert_only_vm_ran_one_job(world: &World, events: &Events, waiting: &Waiting) {
    assert_only_vm(world, events, waiting);
    assert_eq!(events.payloads("job_bound").count(), 1);
    assert_eq!(
        events.attempts()[&waiting.attempt].retired.as_deref(),
        Some("job_done")
    );
}

/// Where `kind` first stands in the attempt's stream.
fn position(events: &Events, waiting: &Waiting, kind: &str) -> usize {
    let attempts = events.attempts();
    let kinds = &attempts[&waiting.attempt].kinds;
    kinds
        .iter()
        .position(|k| k == kind)
        .unwrap_or_else(|| panic!("no {kind}: {kinds:?}"))
}

/// The scale set's refusals, `(run id, reason)`, in stream order.
fn refusals(events: &Events) -> Vec<(u64, String)> {
    events
        .payloads("assigned_job_refused")
        .map(|p| {
            (
                p["job"]["run_id"].as_u64().expect("a run id"),
                p["reason"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// How often run `run` was refused.
fn refused(events: &Events, run: u64) -> usize {
    refusals(events).iter().filter(|(r, _)| *r == run).count()
}

/// The runs classified trusted, in stream order.
fn trusted(events: &Events) -> Vec<u64> {
    events
        .payloads("assigned_job_trusted")
        .filter_map(|p| p["job"]["run_id"].as_u64())
        .collect()
}

/// `mayfly pool drain`, accepted.
fn drain_pool(world: &World) {
    let drained = world.mayfly(&["pool", "drain", POOL]);
    assert_eq!(drained.status.code(), Some(0), "{drained:?}");
}

#[test]
fn should_run_the_only_queued_job_on_one_vm_when_its_repository_is_allowed() {
    // given: github.com's direct flow, no VM ahead of demand, and one push to the allowed
    // repository `site`, behind a runner group that admits public repositories
    let world = World::new(&setup(Flow::Direct, 2, ALLOWED));
    let reaped = Reaped(&world);
    let job = world.github.queue(1, "site", "push", "");
    let daemon = world.start();

    // when: its runner is launched, takes it and runs it to its end
    let waiting = await_runner(&world);
    world
        .github
        .fake
        .start_job(job, waiting.runner)
        .expect("the runner takes the job");
    let events = finish(&world, &waiting, job);
    let status = world.status();

    // then: one VM for the one job, prepared for it alone, deleted `job_done`, its slot free and
    // nothing in its place
    assert_only_vm(&world, &events, &waiting);
    assert!(world.github.finished(job, "succeeded"));
    assert_eq!(trusted(&events), [1]);
    assert_eq!(refusals(&events), []);
    let attempts = events.attempts();
    assert_eq!(
        attempts[&waiting.attempt].retired.as_deref(),
        Some("job_done")
    );
    assert_eq!(status["hosts"][0]["leases"], 0, "{status}");
    assert_eq!(status["attempts"]["unknown_effects"], 0, "{status}");
    let stopped = daemon.terminate();
    drop(reaped);
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    world
        .github
        .assert_absent_from(&world.daemon_output(), "mayflyd's stderr");
    world
        .github
        .assert_absent_from(&stopped.stdout, "mayflyd's stdout");
}

/// GitHub's broker over the backlog: hands the oldest assigned job to each runner fake-tart
/// launched, once, and completes it at once, before the runner's exit is seen, so GitHub assigns
/// the next job while the finished one's VM still stands. Holds each VM's job.
#[derive(Default)]
struct Broker(BTreeMap<String, u64>);

impl Broker {
    fn step(&mut self, world: &World) {
        let fake = &world.github.fake;
        for vm in world.effects("runner_launched") {
            if self.0.contains_key(&vm) {
                continue;
            }
            let oldest = fake
                .world()
                .jobs
                .values()
                .find(|j| matches!(j.state, JobState::Assigned { .. }))
                .map(|j| j.id);
            let (Some(runner), Some(job)) = (world.github.runner_named(&vm), oldest) else {
                continue;
            };
            fake.start_job(job, runner)
                .expect("an idle runner takes an assigned job");
            fake.complete_job(job, "succeeded")
                .expect("the job completes");
            self.0.insert(vm, job);
        }
    }
}

/// The maximum is read from two complete records, never sampled: fake-tart's append-only log
/// (every clone and deletion) and the host's stream in the journal (every reservation and
/// release), whose revisions are checked to have no gap.
#[test]
fn should_never_hold_more_than_two_vms_when_a_backlog_of_a_hundred_jobs_waits_for_two_slots() {
    // given: a hundred pushes queued at once for a pool of two slots, each runner's job over as
    // soon as it starts
    let world = World::new(&Setup {
        job_ms: Some(0),
        ..setup(Flow::Direct, 2, ALLOWED)
    });
    let reaped = Reaped(&world);
    let jobs: Vec<u64> = (1..=BACKLOG)
        .map(|run| {
            world
                .github
                .queue_job(u64::try_from(run).expect("a run id"))
        })
        .collect();
    let daemon = world.start();

    // when: they run through the two slots until RUN of their VMs are deleted
    let mut broker = Broker::default();
    let waited = poll::try_wait_until(
        world.budget.waits(),
        "the jobs run and their VMs deleted, in fake-tart's log",
        || {
            broker.step(&world);
            world.effects("vm_deleted").len() >= RUN
        },
    );
    if let Err(timed_out) = waited {
        panic!("{timed_out}; attempts: {:?}", world.events().attempts());
    }
    let mut launched = Vec::new();
    let events = world.await_events(
        world.budget.waits(),
        "every runner GitHub minted issued in the journal, in mayfly events",
        |events| {
            launched = world.effects("runner_launched");
            let issued = events.payloads("registration_issued").count();
            u64::try_from(issued).ok() == Some(world.github.fake.counts().jit_configs)
        },
    );
    let stopped = daemon.terminate();
    drop(reaped);

    // then: never more than two VMs in fake-tart nor two leases in the journal
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    assert_eq!(events.gaps(), Vec::<String>::new(), "a complete record");
    assert_eq!(world.peak_vms(), 2, "{:?}", world.effects("vm_cloned"));
    assert_eq!(events.peak_leases(), 2, "{:?}", events.slots());

    // and: none provisioned twice: each VM cloned once and launched in once, each runner name
    // minted once at GitHub (which minted no runner the journal does not know), and each runner
    // ran another job, in queue order
    let cloned = world.effects("vm_cloned");
    let unique: BTreeSet<&String> = cloned.iter().collect();
    assert_eq!(unique.len(), cloned.len(), "a VM name cloned once");
    let once: BTreeSet<&String> = launched.iter().collect();
    assert_eq!(once.len(), launched.len(), "launched once: {launched:?}");
    let issues = events.issues_by_name();
    assert_eq!(
        issues.values().sum::<usize>(),
        events.payloads("registration_issued").count(),
        "every issue has its name"
    );
    for vm in &launched {
        assert_eq!(issues.get(vm), Some(&1), "{vm} minted once: {issues:?}");
    }
    assert!(issues.values().all(|n| *n <= 1), "{issues:?}");
    let ran: BTreeSet<u64> = broker.0.values().copied().collect();
    assert_eq!(ran.len(), broker.0.len(), "a job ran once: {:?}", broker.0);
    assert_eq!(ran, jobs.iter().copied().take(ran.len()).collect());
    assert!(ran.len() >= RUN);
    assert!(
        ran.iter()
            .all(|job| world.github.finished(*job, "succeeded"))
    );

    // and: no VM beyond the jobs GitHub assigned, which are the ones that ran and at most the two
    // the advertised capacity admits; the rest still wait at GitHub
    let queued = jobs
        .iter()
        .filter(|job| matches!(world.github.job(**job), JobState::Queued))
        .count();
    let assigned = BACKLOG - queued;
    assert!(assigned <= (ran.len() + 2).min(BACKLOG), "{assigned}");
    assert!(cloned.len() <= assigned, "{} cloned", cloned.len());
}

#[test]
fn should_serve_the_next_job_on_the_waiting_runner_when_its_own_is_reassigned_then_cancelled() {
    // given: a runner launched for job 1, which no runner took yet
    let world = World::new(&setup(Flow::Direct, 2, ALLOWED));
    let reaped = Reaped(&world);
    let first = world.github.queue_job(1);
    let daemon = world.start();
    let waiting = await_runner(&world);

    // when: GitHub releases the job and assigns it again, and mayfly classifies it afresh; then
    // it is cancelled and another job is assigned, which the waiting runner takes
    world
        .github
        .fake
        .release_job(first)
        .expect("GitHub releases the job");
    let _reassigned = world.await_events(
        world.budget.waits(),
        "job 1 classified again, in mayfly events",
        |events| trusted(events) == [1, 1],
    );
    world
        .github
        .fake
        .cancel_job(first)
        .expect("the job is cancelled");
    let second = world.github.queue_job(2);
    let _next = world.await_events(
        world.budget.waits(),
        "job 2 classified trusted, in mayfly events",
        |events| trusted(events) == [1, 1, 2],
    );
    world
        .github
        .fake
        .start_job(second, waiting.runner)
        .expect("the waiting runner takes the next job");
    let events = finish(&world, &waiting, second);
    let stopped = daemon.terminate();
    drop(reaped);

    // then: one VM and one runner served all three assignments, and ran one job
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    assert_only_vm(&world, &events, &waiting);
    assert!(world.github.finished(first, "canceled"));
    assert!(world.github.finished(second, "succeeded"));
    let bound = events
        .attempts()
        .remove(&waiting.attempt)
        .expect("the attempt")
        .kinds
        .into_iter()
        .filter(|k| k == "job_bound")
        .count();
    assert_eq!(bound, 1, "one job per VM");
}

#[test]
fn should_deregister_the_waiting_runner_before_its_vm_stops_when_its_job_is_cancelled_and_the_pool_drains()
 {
    // given: a runner whose job was cancelled before it started, and GitHub's answer to its
    // removal held back
    let world = World::new(&setup(Flow::Direct, 2, ALLOWED));
    let reaped = Reaped(&world);
    let job = world.github.queue_job(1);
    let daemon = world.start();
    let waiting = await_runner(&world);
    world
        .github
        .fake
        .cancel_job(job)
        .expect("the job is cancelled");
    let removal = world.github.fake.hold(Route::RemoveRunner);

    // when: the pool drains and the removal reaches GitHub, which answers it only after the data
    // plane read the runner's status twice more: a whole period of its own, ten seconds, in which
    // a VM stopped without the answer would show (and end the wait)
    drain_pool(&world);
    poll::wait_until(
        world.budget.waits(),
        "the runner's removal asked of GitHub",
        || removal.arrivals() > 0,
    );
    let reads = world.status_reads(&waiting.vm);
    poll::wait_until(
        world.budget.waits(),
        "the held runner's status read twice more, or its VM stopped, in fake-tart's log",
        || world.status_reads(&waiting.vm) >= reads + 2 || !world.effects("vm_stopped").is_empty(),
    );
    let stopped_early = world.effects("vm_stopped");
    let unanswered = world.await_events(
        world.budget.waits(),
        "the retirement requested, in mayfly events",
        |events| events.has(&waiting.attempt, "retirement_requested"),
    );
    removal.release();
    let events = await_gone(&world, &waiting);
    let stopped = daemon.terminate();
    drop(reaped);

    // then: nothing touched the VM before the answer; after it the runner is gone from GitHub and
    // the VM stopped and deleted, no job run
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    let before = unanswered
        .attempts()
        .remove(&waiting.attempt)
        .expect("the attempt");
    assert_eq!(stopped_early, Vec::<String>::new(), "stopped unanswered");
    assert!(!before.has("attempt_retired"), "{before:?}");
    assert_eq!(unanswered.payloads("registration_deregistered").count(), 0);
    let at = |stream: &str, kind: &str| {
        events
            .recorded_at(&format!("{stream}-{}", waiting.attempt), kind)
            .unwrap_or_else(|| panic!("no {kind}: {:?}", events.attempts()))
    };
    assert!(
        at("registration", "registration_deregistered") <= at("attempt", "attempt_retired"),
        "deregistered before the attempt retired"
    );
    assert!(
        position(&events, &waiting, "attempt_retired") < position(&events, &waiting, "vm_stopped")
    );
    assert_only_vm(&world, &events, &waiting);
    assert_eq!(world.github.fake.counts().runners_removed, 1);
    assert_eq!(world.github.runner_named(&waiting.vm), None);
    assert!(!events.attempts()[&waiting.attempt].has("job_bound"));
}

/// F33 (ver §8.4): the runner's own job was cancelled, and another lands on it while GitHub is
/// asked to remove it.
#[test]
fn should_keep_the_runner_and_serve_the_job_when_one_lands_during_its_deregistration() {
    // given: a runner whose job was cancelled before it started, another job assigned that no
    // runner took yet, and the runner's removal held at GitHub
    let world = World::new(&setup(Flow::Direct, 2, ALLOWED));
    let reaped = Reaped(&world);
    let first = world.github.queue_job(1);
    let daemon = world.start();
    let waiting = await_runner(&world);
    world
        .github
        .fake
        .cancel_job(first)
        .expect("the job is cancelled");
    let second = world.github.queue_job(2);
    let _assigned = world.await_events(
        world.budget.waits(),
        "job 2 classified trusted, in mayfly events",
        |events| trusted(events) == [1, 2],
    );
    let removal = world.github.fake.hold(Route::RemoveRunner);
    drain_pool(&world);
    poll::wait_until(
        world.budget.waits(),
        "the runner's removal asked of GitHub",
        || removal.arrivals() > 0,
    );

    // when: the runner takes the job before GitHub answers, so the answer is that it is busy
    world
        .github
        .fake
        .start_job(second, waiting.runner)
        .expect("the runner takes the job");
    removal.release();
    let events = finish(&world, &waiting, second);
    let stopped = daemon.terminate();
    drop(reaped);

    // then: the retirement is withdrawn and the job served; the VM is stopped only once the
    // runner exited, and GitHub never removed the runner on request
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    assert!(world.github.finished(second, "succeeded"));
    assert_eq!(world.github.fake.counts().runners_removed, 0);
    assert_eq!(events.payloads("deregistration_refused_busy").count(), 1);
    let order = [
        "retirement_requested",
        "retirement_withdrawn",
        "runner_exited",
        "attempt_retired",
        "vm_stopped",
        "vm_deleted",
    ]
    .map(|kind| position(&events, &waiting, kind));
    assert!(order.is_sorted(), "{:?}", events.attempts());
    assert_eq!(
        events.attempts()[&waiting.attempt].retired.as_deref(),
        Some("job_done")
    );
    assert_only_vm(&world, &events, &waiting);
}

#[test]
fn should_decline_the_untrusted_offer_and_run_the_trusted_job_when_both_are_offered() {
    // given: GHES's offer flow, a `pull_request_target` job offered beside a push's
    let world = World::new(&setup(Flow::Acquire, 2, ""));
    let reaped = Reaped(&world);
    let untrusted = world.github.queue(1, REPOSITORY, "pull_request_target", "");
    let job = world.github.queue_job(2);
    let daemon = world.start();

    // when: the push's job is acquired, and its runner takes it and runs it to its end
    let waiting = await_runner(&world);
    world
        .github
        .fake
        .start_job(job, waiting.runner)
        .expect("the runner takes the job");
    let events = finish(&world, &waiting, job);
    let stopped = daemon.terminate();
    drop(reaped);

    // then: the untrusted offer was declined for its trigger and never acquired: GitHub still
    // offers it, and no VM was made for it
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    assert!(world.github.finished(job, "succeeded"));
    let JobState::Offered { request, .. } = world.github.job(untrusted) else {
        panic!("{:?}", world.github.job(untrusted));
    };
    let declined: Vec<&Value> = events
        .payloads("message_recorded")
        .filter_map(|p| p["declined"].as_array())
        .flatten()
        .collect();
    assert_eq!(
        declined,
        [&serde_json::json!({"request_id": request, "reason": "tier"})]
    );
    let acquired: usize = events
        .payloads("acquire_observed")
        .filter_map(|p| p["acquired"].as_array().map(Vec::len))
        .sum();
    assert_eq!(acquired, 1, "the push's offer alone");
    assert_only_vm(&world, &events, &waiting);
}

/// The sink of ADR 0090 is IMG-03's; without one GitHub's release fails the refused jobs, and
/// each time GitHub assigns one again mayfly refuses it again.
#[test]
fn should_start_no_vm_for_the_refused_jobs_and_run_the_trusted_one_beside_them_when_all_are_assigned()
 {
    // given: a fork's pull request, an unlisted repository's push and an allowed push, all three
    // assigned together
    let world = World::new(&setup(Flow::Direct, 3, ALLOWED));
    let reaped = Reaped(&world);
    let fork = world
        .github
        .queue(1, REPOSITORY, "pull_request", "contributor/app");
    let unlisted = world.github.queue(2, "other", "push", "");
    let job = world.github.queue_job(3);
    let daemon = world.start();

    // when: the trusted job's runner starts while both refused jobs stay assigned, and runs its
    // job; then GitHub releases each refused job, and assigns it again, until it fails it
    let waiting = await_runner(&world);
    let beside = [fork, unlisted].map(|j| world.github.waiting(j));
    world
        .github
        .fake
        .start_job(job, waiting.runner)
        .expect("the runner takes the job");
    let _ran = finish(&world, &waiting, job);
    let releases = usize::try_from(world.github.fake.knobs().max_releases).expect("a count");
    for release in 1..=releases {
        for (refused_job, run) in [(fork, 1), (unlisted, 2)] {
            let _refused = world.await_events(
                world.budget.waits(),
                "the assigned job refused, in mayfly events",
                |events| refused(events, run) == release,
            );
            world
                .github
                .fake
                .release_job(refused_job)
                .expect("GitHub releases the job");
        }
    }
    let events = world.await_events(
        world.budget.waits(),
        "the whole history, in mayfly events",
        |events| events.released(&waiting.attempt),
    );
    let stopped = daemon.terminate();
    drop(reaped);

    // then: each refused for its own reason at every assignment and failed by GitHub, with
    // nothing cancelled; the only VM ever made is the trusted job's
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    assert_eq!(
        beside,
        [true, true],
        "both still assigned beside the runner"
    );
    let reasons: BTreeSet<(u64, String)> = refusals(&events).into_iter().collect();
    assert_eq!(
        reasons,
        BTreeSet::from([
            (1, "fork".to_owned()),
            (2, "repository_not_allowed".to_owned())
        ])
    );
    assert_eq!(trusted(&events), [3]);
    assert!(world.github.finished(job, "succeeded"));
    assert!(world.github.finished(fork, "failed"));
    assert!(world.github.finished(unlisted, "failed"));
    assert_eq!(world.github.fake.counts().run_cancels, 0);
    assert_only_vm_ran_one_job(&world, &events, &waiting);
}

#[test]
fn should_cancel_the_refused_runs_and_run_the_trusted_job_when_cancel_refused_runs_is_on() {
    // given: `cancel_refused_runs`; a fork's pull request, an unlisted repository's push and an
    // allowed push, all three assigned together
    let world = World::new(&setup(Flow::Direct, 3, ALLOWED_CANCELLING));
    let reaped = Reaped(&world);
    let fork = world
        .github
        .queue(1, REPOSITORY, "pull_request", "contributor/app");
    let unlisted = world.github.queue(2, "other", "push", "");
    let job = world.github.queue_job(3);
    let daemon = world.start();

    // when: the trusted job's runner takes it and runs it to its end, and both cancels are
    // answered
    let waiting = await_runner(&world);
    world
        .github
        .fake
        .start_job(job, waiting.runner)
        .expect("the runner takes the job");
    let _ran = finish(&world, &waiting, job);
    let events = world.await_events(
        world.budget.waits(),
        "both cancels answered, in mayfly events",
        |events| events.payloads("cancel_answered").count() == 2,
    );
    let stopped = daemon.terminate();
    drop(reaped);

    // then: each refused once and its run cancelled at GitHub once; the only VM ever made is the
    // trusted job's
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    let reasons: BTreeSet<(u64, String)> = refusals(&events).into_iter().collect();
    assert_eq!(
        reasons,
        BTreeSet::from([
            (1, "fork".to_owned()),
            (2, "repository_not_allowed".to_owned())
        ])
    );
    assert_eq!(refusals(&events).len(), 2, "refused once each");
    assert!(world.github.finished(fork, "canceled"));
    assert!(world.github.finished(unlisted, "canceled"));
    assert!(world.github.finished(job, "succeeded"));
    assert_eq!(world.github.fake.counts().run_cancels, 2);
    assert_only_vm_ran_one_job(&world, &events, &waiting);
}
