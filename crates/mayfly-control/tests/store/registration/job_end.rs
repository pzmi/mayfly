//! P12's grace (GH-12): an attempt whose job half ended. A job over whose runner never reports
//! its exit, and an exit without a completed job, one with no job known included, are retired
//! through the runner's removal by its journaled id (P11), after the grace and a probe; a short
//! job whose start and end are read within the grace is done; a busy runner and a GitHub that
//! does not answer conclude nothing.

use std::sync::atomic::AtomicU32;

use mayfly_control::github::{Failure, RemovalOutcome, RunnerInfo, RunnerRegistry};
use mayfly_control::registration::DEFAULT_JOB_END_GRACE;
use mayfly_control_domain::attempt::{Attempt, SagaStep, launch_unanswered, next_step};
use mayfly_control_domain::registration::JobResult;

use super::*;

/// The in-memory runner endpoints, counting the reads by id, and failing or hiding what a test
/// asks for.
struct Watched {
    inner: FakeRunnerRegistry,
    probes: AtomicU32,
    /// `get_runner` does not answer.
    reads_fail: AtomicBool,
    /// `remove_runner` does not answer, before any effect.
    removals_fail: AtomicBool,
    /// `get_runner`'s answer carries no `busy` (its shape is client-assumed).
    busy_hidden: AtomicBool,
}

impl Watched {
    fn over(w: &Fixture) -> Self {
        Self {
            inner: w.registry.clone(),
            probes: AtomicU32::new(0),
            reads_fail: AtomicBool::new(false),
            removals_fail: AtomicBool::new(false),
            busy_hidden: AtomicBool::new(false),
        }
    }

    fn probes(&self) -> u32 {
        self.probes.load(Ordering::SeqCst)
    }
}

fn unanswered() -> GitHubCallError {
    GitHubCallError::new(Failure::Unavailable, "no answer")
}

impl RunnerRegistry for Watched {
    async fn get_runner(&self, id: RunnerId) -> Result<Option<RunnerInfo>, GitHubCallError> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        if self.reads_fail.load(Ordering::SeqCst) {
            return Err(unanswered());
        }
        let runner = self.inner.get_runner(id).await?;
        let hidden = self.busy_hidden.load(Ordering::SeqCst);
        Ok(runner.map(|r| RunnerInfo {
            busy: r.busy.filter(|_| !hidden),
            ..r
        }))
    }

    async fn find_runners(&self, name: &str) -> Result<Vec<RunnerInfo>, GitHubCallError> {
        self.inner.find_runners(name).await
    }

    async fn list_runners(&self) -> Result<Vec<RunnerInfo>, GitHubCallError> {
        self.inner.list_runners().await
    }

    async fn remove_runner(&self, id: RunnerId) -> Result<RemovalOutcome, GitHubCallError> {
        if self.removals_fail.load(Ordering::SeqCst) {
            return Err(unanswered());
        }
        self.inner.remove_runner(id).await
    }
}

type WatchedManager<'s> = RegistrationManager<
    's,
    MemoryJournal,
    FakeClock,
    SeededRng,
    mayfly_control::delivery::Kicks,
    FakeScaleSetApi,
    Watched,
    Directory,
>;

/// A manager as a daemon's run starts it: none of an earlier one's memory.
fn manager<'s>(w: &'s Fixture, registry: &'s Watched) -> WatchedManager<'s> {
    RegistrationManager::new(
        &w.h.store,
        w.h.sessions.clone(),
        &w.api,
        registry,
        &w.directory,
        &w.broker,
        RegistrationConfig::default(),
    )
}

/// Attempt 1 busy: its runner connected and took a job, both recorded.
fn busy_attempt(w: &Fixture) -> (RunnerId, PoolListener<'_>) {
    let runner = w.connected(&w.manager(), 1);
    let listener = pool_listener(w, 2);
    let job = w.api.queue_jobs(1, LABEL, 7).remove(0);
    poll_once(&listener);
    w.api
        .start_job(&job, runner)
        .unwrap_or_else(|e| panic!("{e}"));
    poll_once(&listener);
    assert!(apply_facts(w).iter().all(Result::is_ok));
    assert_eq!(w.attempt(1).phase, AttemptPhase::Busy);
    (runner, listener)
}

/// Attempt 1's job completed and recorded, its runner's exit never reported.
fn completed_attempt(w: &Fixture) -> (RunnerId, PoolListener<'_>) {
    let (runner, listener) = busy_attempt(w);
    w.api
        .complete_job(runner, JobResult::Succeeded)
        .unwrap_or_else(|e| panic!("{e}"));
    poll_once(&listener);
    assert!(apply_facts(w).iter().all(Result::is_ok));
    assert_eq!(
        (w.attempt(1).phase, w.registration(1).phase),
        (AttemptPhase::Busy, Phase::Completed)
    );
    (runner, listener)
}

fn runner_exits(w: &Fixture) {
    w.apply(
        1,
        (1 << 20) + 0x200,
        EPOCH,
        observe(ob(1, 9), EPOCH, Fact::RunnerExited { code: 0 }),
    );
    assert_eq!(w.attempt(1).phase, AttemptPhase::Finished);
}

/// Another job of the pool given to `runner`, which a JIT runner never takes: drift. Its facts
/// are not applied.
fn drift_to_another_job(w: &Fixture, listener: &PoolListener<'_>, runner: RunnerId) {
    let job = w.api.queue_jobs(1, LABEL, 8).remove(0);
    poll_once(listener);
    w.api
        .start_job(&job, runner)
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Attempt 1's runner took a job and exited, and nothing of the job was read yet: the attempt is
/// finished with no job bound.
fn exited_before_its_start_is_read(w: &Fixture) -> (RunnerId, PoolListener<'_>) {
    let runner = w.connected(&w.manager(), 1);
    let listener = pool_listener(w, 2);
    let job = w.api.queue_jobs(1, LABEL, 7).remove(0);
    poll_once(&listener);
    w.api
        .start_job(&job, runner)
        .unwrap_or_else(|e| panic!("{e}"));
    runner_exits(w);
    assert_eq!(
        (w.attempt(1).job_binding, w.registration(1).phase),
        (None, Phase::Connected)
    );
    (runner, listener)
}

/// Reads one held message and applies its job facts; the codes of the commands refused.
fn read_late(w: &Fixture, listener: &PoolListener<'_>) -> Vec<&'static str> {
    poll_once(listener);
    apply_facts(w)
        .into_iter()
        .flat_map(|r| r.unwrap_or_else(|e| panic!("{e}")).refused)
        .collect()
}

fn retirement_requests(w: &Fixture) -> usize {
    w.h.events(1)
        .iter()
        .filter(|e| matches!(e, AttemptEvent::RetirementRequested(..)))
        .count()
}

const WAITING: Result<Step, &str> = Ok(Step::Waiting("job_end_grace"));
const UNANSWERED: Result<Step, &str> = Ok(Step::Blocked("unavailable"));

#[test]
fn should_probe_and_retire_after_the_grace_when_a_completed_jobs_runner_never_exits() {
    // given
    let w = fixture();
    let (runner, _listener) = completed_attempt(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);

    // when: the completion is handled, the grace runs down to its last millisecond, then is over
    let first = block_on(m.step(attempt(1)));
    w.h.clock
        .advance(Millis::new(DEFAULT_JOB_END_GRACE.get() - 1));
    let last = block_on(m.pass());
    let waited = (registry.probes(), w.api.runner(runner).is_some());
    w.h.clock.advance(Millis::new(1));
    registry.removals_fail.store(true, Ordering::SeqCst);
    let unremoved = block_on(m.pass());
    let held = w.attempt(1);
    registry.removals_fail.store(false, Ordering::SeqCst);
    let after = block_on(m.pass());

    // then: nothing asked before the grace; one probe; no retirement, so no stop, until the
    // runner's removal by its id was answered (P11)
    assert_eq!(first, WAITING);
    assert_eq!(last.waiting, vec![(attempt(1), "job_end_grace")]);
    assert_eq!(waited, (0, true));
    assert_eq!(unremoved.waiting, vec![(attempt(1), "unavailable")]);
    assert_eq!(
        (held.phase, held.retirement_requested, issuable(&held)),
        (AttemptPhase::Busy, Some(RetireReason::JobDone), Ok(None))
    );
    assert_eq!(after.moved, vec![attempt(1)]);
    assert_eq!(registry.probes(), 1);
    assert!(w.api.runner(runner).is_none());
    assert_eq!(w.registration(1).phase, Phase::Deregistered);
    let a = w.attempt(1);
    assert_eq!(
        (a.phase, a.retire_reason),
        (AttemptPhase::Retiring, Some(RetireReason::JobDone))
    );
}

#[test]
fn should_retire_at_once_with_no_probe_when_a_completed_jobs_runner_exits() {
    // given: a grace already running when the exit is seen
    let w = fixture();
    let _busy = completed_attempt(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    let before = block_on(m.step(attempt(1)));

    // when
    runner_exits(&w);
    let after = block_on(m.step(attempt(1)));

    // then
    assert_eq!((before, after), (WAITING, Ok(Step::Moved)));
    assert_eq!(registry.probes(), 0);
    assert_eq!(w.attempt(1).retire_reason, Some(RetireReason::JobDone));
    assert_eq!(retirement_requests(&w), 0);
}

#[test]
fn should_probe_again_after_the_grace_when_the_runner_is_busy() {
    // given: the grace is over and GitHub shows the runner running another job (drift)
    let w = fixture();
    let (runner, listener) = completed_attempt(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    assert_eq!(block_on(m.step(attempt(1))), WAITING);
    drift_to_another_job(&w, &listener, runner);
    let removals = w.api.runner_removals();
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);

    // when
    let busy = block_on(m.step(attempt(1)));
    let again = block_on(m.step(attempt(1)));
    let while_busy = (
        registry.probes(),
        w.api.runner_removals(),
        w.attempt(1).phase,
        retirement_requests(&w),
    );
    w.api.finish_job(runner).unwrap_or_else(|e| panic!("{e}"));
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);
    let idle = block_on(m.step(attempt(1)));

    // then: nothing asked of the runner or recorded while it is busy; once idle, retired
    assert_eq!(busy, Ok(Step::Waiting("runner_busy")));
    assert_eq!(again, WAITING);
    assert_eq!(while_busy, (1, removals, AttemptPhase::Busy, 0));
    assert_eq!(idle, Ok(Step::Moved));
    assert_eq!(registry.probes(), 2);
    assert_eq!(w.attempt(1).retire_reason, Some(RetireReason::JobDone));
}

#[test]
fn should_withdraw_only_the_retirement_when_github_answers_busy_for_the_removal() {
    // given: I21, the probe's answer says nothing of the job the runner runs
    let w = fixture();
    let (runner, listener) = completed_attempt(&w);
    let registry = Watched::over(&w);
    registry.busy_hidden.store(true, Ordering::SeqCst);
    let m = manager(&w, &registry);
    assert_eq!(block_on(m.step(attempt(1))), WAITING);
    drift_to_another_job(&w, &listener, runner);
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);
    let before = w.attempt(1);
    let removals = w.api.runner_removals();

    // when
    let refused = block_on(m.step(attempt(1)));
    let withdrawn = block_on(m.step(attempt(1)));
    let repeats: Vec<_> = (0..5).map(|_| block_on(m.step(attempt(1)))).collect();
    let kept = w.attempt(1);
    let asked = w.api.runner_removals() - removals;
    w.api.finish_job(runner).unwrap_or_else(|e| panic!("{e}"));
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);
    let after = block_on(m.step(attempt(1)));

    // then: the attempt is as it was, asked once; the next grace asks anew and retires it
    assert_eq!(refused, Ok(Step::Waiting("runner_busy")));
    assert_eq!(withdrawn, WAITING);
    assert_eq!(repeats, vec![WAITING; 5]);
    assert_eq!(kept, before);
    assert_eq!(asked, 1);
    assert_eq!(after, Ok(Step::Moved));
    assert_eq!(retirement_requests(&w), 2);
    assert_eq!(w.attempt(1).phase, AttemptPhase::Retiring);
}

#[test]
fn should_conclude_nothing_when_github_cannot_answer_the_probe() {
    // given
    let w = fixture();
    let (runner, _listener) = completed_attempt(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    assert_eq!(block_on(m.step(attempt(1))), WAITING);
    let before = w.attempt(1);
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);
    registry.reads_fail.store(true, Ordering::SeqCst);

    // when
    let failed = [block_on(m.step(attempt(1))), block_on(m.step(attempt(1)))];
    let unchanged = w.attempt(1);
    let listed = w.api.runner(runner).is_some();
    registry.reads_fail.store(false, Ordering::SeqCst);
    let answered = block_on(m.step(attempt(1)));

    // then: the grace stays over, so the first answer decides
    assert_eq!(failed, [UNANSWERED; 2]);
    assert_eq!(unchanged, before);
    assert!(listed);
    assert_eq!(answered, Ok(Step::Moved));
    assert_eq!(w.attempt(1).phase, AttemptPhase::Retiring);
}

#[test]
fn should_begin_the_grace_again_when_the_daemon_restarts_while_it_runs() {
    // given: all but a millisecond of the grace passed under the run before
    let w = fixture();
    let _busy = completed_attempt(&w);
    let registry = Watched::over(&w);
    let almost = Millis::new(DEFAULT_JOB_END_GRACE.get() - 1);
    let before = manager(&w, &registry);
    assert_eq!(block_on(before.step(attempt(1))), WAITING);
    w.h.clock.advance(almost);
    drop(before);

    // when
    let restarted = manager(&w, &registry);
    let first = block_on(restarted.pass());
    w.h.clock.advance(almost);
    let last = block_on(restarted.pass());
    let probes = registry.probes();
    w.h.clock.advance(Millis::new(1));
    let over = block_on(restarted.pass());

    // then: a whole grace again, never a shorter one
    for waiting in [first, last] {
        assert_eq!(waiting.waiting, vec![(attempt(1), "job_end_grace")]);
    }
    assert_eq!(probes, 0);
    assert_eq!(over.moved, vec![attempt(1)]);
    assert_eq!(w.attempt(1).retire_reason, Some(RetireReason::JobDone));
}

#[test]
fn should_not_expire_the_grace_when_only_the_wall_clock_jumps() {
    // given: the grace timed on a clock that stands still while the host sleeps
    let w = fixture();
    let _busy = completed_attempt(&w);
    let registry = Watched::over(&w);
    let steady = FakeClock::at(NOW);
    let m = manager(&w, &registry).with_grace_clock(steady.clone());
    assert_eq!(block_on(m.step(attempt(1))), WAITING);

    // when: the wall clock wakes ten graces later, then the grace itself passes
    w.h.clock
        .advance(Millis::new(DEFAULT_JOB_END_GRACE.get() * 10));
    let woken = block_on(m.pass());
    let probes = registry.probes();
    steady.advance(DEFAULT_JOB_END_GRACE);
    let over = block_on(m.pass());

    // then
    assert_eq!(woken.waiting, vec![(attempt(1), "job_end_grace")]);
    assert_eq!(probes, 0);
    assert_eq!(over.moved, vec![attempt(1)]);
}

#[test]
fn should_retire_as_done_after_the_grace_when_a_busy_attempts_leaked_runner_was_removed() {
    // given: a runner presumed leaked under its job; GitHub answers busy until the job is over,
    // whose completion never comes, nor does the runner's exit
    let w = fixture();
    let (runner, _listener) = busy_attempt(&w);
    w.record(
        1,
        0x9600,
        RegistrationCommand::PresumeLeaked {
            reason: LeakReason::IdentityDoubt,
        },
    );
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    let running = block_on(m.step(attempt(1)));
    w.h.clock.advance(RegistrationConfig::default().busy_retry);
    let still_running = block_on(m.step(attempt(1)));
    let under_its_job = w.attempt(1);
    w.api.finish_job(runner).unwrap_or_else(|e| panic!("{e}"));

    // when: the removal is answered, then the grace passes
    w.h.clock.advance(RegistrationConfig::default().busy_retry);
    let removed = block_on(m.step(attempt(1)));
    let waiting = (w.registration(1).phase, w.registration(1).result);
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);
    let after = block_on(m.pass());

    // then: nothing under the job, however long; once GitHub holds no runner, a whole grace
    // for its exit, then retired with no completion recorded
    for busy in [running, still_running] {
        assert_eq!(busy, Ok(Step::Waiting("runner_busy")));
    }
    assert_eq!(
        (under_its_job.phase, under_its_job.retirement_requested),
        (AttemptPhase::Busy, None)
    );
    assert_eq!(removed, WAITING);
    assert_eq!(waiting, (Phase::Deregistered, None));
    assert_eq!(after.moved, vec![attempt(1)]);
    let a = w.attempt(1);
    assert_eq!(
        (a.phase, a.retire_reason),
        (AttemptPhase::Retiring, Some(RetireReason::JobDone))
    );
}

#[test]
fn should_finish_a_requested_retirement_without_another_grace_when_the_daemon_restarts() {
    // given: the grace expired and the retirement was journaled, its removal unanswered
    let w = fixture();
    let _busy = completed_attempt(&w);
    let registry = Watched::over(&w);
    let before = manager(&w, &registry);
    assert_eq!(block_on(before.step(attempt(1))), WAITING);
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);
    registry.removals_fail.store(true, Ordering::SeqCst);
    assert_eq!(block_on(before.step(attempt(1))), UNANSWERED);
    drop(before);
    registry.removals_fail.store(false, Ordering::SeqCst);

    // when
    let restarted = manager(&w, &registry);
    let report = block_on(restarted.pass());

    // then
    assert_eq!(report.moved, vec![attempt(1)]);
    assert_eq!(registry.probes(), 1);
    assert_eq!(w.attempt(1).phase, AttemptPhase::Retiring);
}

#[test]
fn should_probe_and_remove_by_id_after_the_grace_when_a_runner_crashes_before_any_job() {
    // given: GH-12's second part, a listening runner that crashed; GitHub lists it still
    let w = fixture();
    let runner = w.connected(&w.manager(), 1);
    runner_exits(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);

    // when: the grace runs down to its last millisecond, then is over; GitHub answers the probe
    // but not the removal, then both
    let first = block_on(m.step(attempt(1)));
    w.h.clock
        .advance(Millis::new(DEFAULT_JOB_END_GRACE.get() - 1));
    let last = block_on(m.step(attempt(1)));
    let waited = (registry.probes(), retirement_requests(&w));
    w.h.clock.advance(Millis::new(1));
    registry.removals_fail.store(true, Ordering::SeqCst);
    let unremoved = block_on(m.step(attempt(1)));
    let held = w.attempt(1);
    let listed = w.api.runner(runner).is_some();
    registry.removals_fail.store(false, Ordering::SeqCst);
    let removed = block_on(m.step(attempt(1)));

    // then: nothing asked within the grace; one probe; the VM is not stopped while GitHub may
    // list its runner
    assert_eq!((first, last, waited), (WAITING, WAITING, (0, 0)));
    assert_eq!(unremoved, UNANSWERED);
    assert!(listed);
    assert_eq!(
        (held.phase, held.retirement_requested, issuable(&held)),
        (
            AttemptPhase::Finished,
            Some(RetireReason::VmStopped),
            Ok(None)
        )
    );
    assert_eq!(removed, Ok(Step::Moved));
    assert_eq!(registry.probes(), 1);
    assert!(w.api.runner(runner).is_none());
    let r = w.registration(1);
    assert_eq!((r.phase, r.request_id), (Phase::Deregistered, None));
    let a = w.attempt(1);
    assert_eq!(
        (a.phase, a.retire_reason),
        (AttemptPhase::Retiring, Some(RetireReason::VmStopped))
    );
}

#[test]
fn should_finish_a_short_job_as_done_when_its_start_and_end_are_read_after_the_exit() {
    // given: the runner exited, its job's messages still at GitHub, and the grace runs
    let w = fixture();
    let (runner, listener) = exited_before_its_start_is_read(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    let waiting = block_on(m.step(attempt(1)));

    // when: the start is read, then the end, 48 s after the exit; GitHub removed the runner with
    // its job, but does not answer the removal at first
    let start_refused = read_late(&w, &listener);
    let started = block_on(m.step(attempt(1)));
    w.api
        .complete_job(runner, JobResult::Failed)
        .unwrap_or_else(|e| panic!("{e}"));
    block_on(w.registry.remove_runner(runner)).unwrap_or_else(|e| panic!("{e}"));
    w.h.clock.advance(Millis::new(48_000));
    read_late(&w, &listener);
    registry.removals_fail.store(true, Ordering::SeqCst);
    let unanswered = block_on(m.step(attempt(1)));
    let held = w.attempt(1);
    registry.removals_fail.store(false, Ordering::SeqCst);
    let done = block_on(m.step(attempt(1)));

    // then: the attempt refuses to bind the late job, the registration records it and its result;
    // no VM is stopped before the removal is answered, and "gone" retires at once, with no probe
    assert_eq!((waiting, started), (WAITING, WAITING));
    assert_eq!(start_refused, vec!["job_already_bound"]);
    assert_eq!(unanswered, UNANSWERED);
    assert_eq!(
        (held.phase, held.retirement_requested, issuable(&held)),
        (
            AttemptPhase::Finished,
            Some(RetireReason::JobDone),
            Ok(None)
        )
    );
    assert_eq!(done, Ok(Step::Moved));
    assert_eq!(registry.probes(), 0);
    let r = w.registration(1);
    assert_eq!(
        (r.phase, r.result),
        (Phase::Deregistered, Some(JobResult::Failed))
    );
    let a = w.attempt(1);
    assert_eq!(
        (a.phase, a.retire_reason, a.job_binding),
        (AttemptPhase::Retiring, Some(RetireReason::JobDone), None)
    );
}

#[test]
fn should_retire_as_a_dead_guest_after_the_probe_when_only_the_start_of_a_late_job_arrives() {
    // given: the runner exited under a job whose completion is lost; the grace runs from the exit
    let w = fixture();
    let (runner, listener) = exited_before_its_start_is_read(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    let first = block_on(m.step(attempt(1)));
    w.h.clock
        .advance(Millis::new(DEFAULT_JOB_END_GRACE.get() - 1));

    // when: the start is read in the grace's last millisecond, then the grace is over
    read_late(&w, &listener);
    w.api.finish_job(runner).unwrap_or_else(|e| panic!("{e}"));
    let last = block_on(m.step(attempt(1)));
    let waited = (registry.probes(), w.registration(1).phase);
    w.h.clock.advance(Millis::new(1));
    let over = block_on(m.step(attempt(1)));

    // then: one grace, not begun again by the start; probed, removed by id, retired
    assert_eq!((first, last), (WAITING, WAITING));
    assert_eq!(waited, (0, Phase::Consumed));
    assert_eq!(over, Ok(Step::Moved));
    assert_eq!(registry.probes(), 1);
    assert!(w.api.runner(runner).is_none());
    let a = w.attempt(1);
    assert_eq!(
        (a.phase, a.retire_reason),
        (AttemptPhase::Retiring, Some(RetireReason::GuestDied))
    );
}

#[test]
fn should_not_wait_out_the_grace_when_a_drain_or_an_operator_retires_an_exited_runner() {
    let policy = Actor::Automation {
        policy: "reconciler",
    };
    for (reason, actor) in [
        (RetireReason::Drain, policy),
        (RetireReason::Surplus, Actor::Operator { uid: 501 }),
    ] {
        // given: the grace runs for a runner that exited with no job known
        let w = fixture();
        let runner = w.connected(&w.manager(), 1);
        runner_exits(&w);
        let registry = Watched::over(&w);
        let m = manager(&w, &registry);
        assert_eq!(block_on(m.step(attempt(1))), WAITING);

        // when: its retirement is requested, no time passing
        let command = Command::new(
            CommandId::from_u128(0x9700),
            NOW,
            EPOCH,
            actor,
            AttemptCommand::RequestRetirement { reason },
        );
        let requested = block_on(
            w.h.store
                .execute::<Attempt>(SaveRequest::new(instance(1), command)),
        );
        assert!(
            matches!(requested, Ok(Outcome::Accepted { .. })),
            "{requested:?}"
        );
        let step = block_on(m.step(attempt(1)));

        // then: the runner removed by its id and the attempt retired, with no probe
        assert_eq!(step, Ok(Step::Moved));
        assert_eq!(registry.probes(), 0);
        assert!(w.api.runner(runner).is_none());
        let a = w.attempt(1);
        assert_eq!(
            (a.phase, a.retire_reason),
            (AttemptPhase::Retiring, Some(reason))
        );
    }
}

#[test]
fn should_probe_again_after_another_grace_when_a_runner_that_exited_unbound_is_busy() {
    // given: GitHub holds the exited runner busy (its job's end not known there yet)
    let w = fixture();
    let runner = w.connected(&w.manager(), 1);
    w.busy(runner);
    runner_exits(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    let removals = w.api.runner_removals();
    assert_eq!(block_on(m.step(attempt(1))), WAITING);
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);

    // when
    let busy = block_on(m.step(attempt(1)));
    let repeats: Vec<_> = (0..5).map(|_| block_on(m.step(attempt(1)))).collect();
    let while_busy = (
        registry.probes(),
        w.api.runner_removals() - removals,
        retirement_requests(&w),
    );
    w.api.finish_job(runner).unwrap_or_else(|e| panic!("{e}"));
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);
    let after = block_on(m.step(attempt(1)));

    // then: one probe a grace, and nothing concluded from busy
    assert_eq!(busy, Ok(Step::Waiting("runner_busy")));
    assert_eq!(repeats, vec![WAITING; 5]);
    assert_eq!(while_busy, (1, 0, 0));
    assert_eq!(after, Ok(Step::Moved));
    assert_eq!(registry.probes(), 2);
    assert_eq!(w.attempt(1).phase, AttemptPhase::Retiring);
}

#[test]
fn should_ask_once_a_backoff_when_github_answers_busy_for_a_late_jobs_runner() {
    // given: a late job's start and end recorded, while GitHub gives the runner another (drift)
    let w = fixture();
    let (runner, listener) = exited_before_its_start_is_read(&w);
    w.api
        .complete_job(runner, JobResult::Succeeded)
        .unwrap_or_else(|e| panic!("{e}"));
    read_late(&w, &listener);
    read_late(&w, &listener);
    assert_eq!(w.registration(1).phase, Phase::Completed);
    drift_to_another_job(&w, &listener, runner);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    let removals = w.api.runner_removals();

    // when
    let refused = block_on(m.step(attempt(1)));
    let repeats: Vec<_> = (0..5).map(|_| block_on(m.step(attempt(1)))).collect();
    let kept = (w.attempt(1).phase, w.attempt(1).retirement_requested);
    let asked = w.api.runner_removals() - removals;
    w.api.finish_job(runner).unwrap_or_else(|e| panic!("{e}"));
    w.h.clock.advance(RegistrationConfig::default().busy_retry);
    let after = block_on(m.step(attempt(1)));

    // then: the retirement alone is withdrawn (I21), and asked again only after the backoff
    assert_eq!(refused, Ok(Step::Waiting("runner_busy")));
    assert_eq!(repeats, vec![Ok(Step::Waiting("runner_busy")); 5]);
    assert_eq!(kept, (AttemptPhase::Finished, None));
    assert_eq!(asked, 1);
    assert_eq!(after, Ok(Step::Moved));
    assert_eq!(w.attempt(1).retire_reason, Some(RetireReason::JobDone));
}

#[test]
fn should_probe_and_retire_after_the_grace_when_the_completion_never_comes() {
    // given: the runner exited under its job, and its `JobCompleted` is lost
    let w = fixture();
    let (runner, _listener) = busy_attempt(&w);
    runner_exits(&w);
    w.api.finish_job(runner).unwrap_or_else(|e| panic!("{e}"));
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);

    // when
    let first = block_on(m.step(attempt(1)));
    let waited = registry.probes();
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);
    let after = block_on(m.pass());

    // then
    assert_eq!((first, waited), (WAITING, 0));
    assert_eq!(after.moved, vec![attempt(1)]);
    assert_eq!(registry.probes(), 1);
    assert!(w.api.runner(runner).is_none());
    let a = w.attempt(1);
    assert_eq!(
        (a.phase, a.retire_reason),
        (AttemptPhase::Retiring, Some(RetireReason::GuestDied))
    );
}

/// Attempt 1's launch took effect, a restart orphaned its handle, and the launch was answered
/// after it; the runner took a job, whose start is recorded. The attempt listens and binds none.
fn orphaned_runner_with_a_job(w: &Fixture) -> (RunnerId, PoolListener<'_>) {
    w.activating(1);
    assert_eq!(block_on(w.manager().step(attempt(1))), Ok(Step::Moved));
    w.apply(1, (1 << 20) + 0x100, EPOCH, issue(1, 5));
    w.h.sessions.open(
        HostId::sample(),
        HostSession {
            epoch: RESTARTED,
            mode: Mode::Normal,
        },
    );
    let adopt = AttemptCommand::Adopt {
        inventory_ref: EventId::from_u128(0x77),
    };
    w.apply(1, 0x9100, RESTARTED, adopt);
    let launched = Fact::RunnerLaunched {
        directive_id: directive(1, 5),
    };
    w.apply(1, 0x9101, RESTARTED, observe(ob(1, 5), RESTARTED, launched));
    let runner = w.runner_id(1);
    let listener = pool_listener(w, 2);
    let job = w.api.queue_jobs(1, LABEL, 7).remove(0);
    poll_once(&listener);
    w.api
        .start_job(&job, runner)
        .unwrap_or_else(|e| panic!("{e}"));
    read_as_restarted(w, &listener);
    let a = w.attempt(1);
    assert!(matches!(a.jit, Jit::Orphaned(..)), "{a:?}");
    assert_eq!(
        (a.phase, a.job_binding, w.registration(1).phase),
        (AttemptPhase::Listening, None, Phase::Consumed)
    );
    (runner, listener)
}

/// The run epoch after the restart of [`orphaned_runner_with_a_job`].
const RESTARTED: Epoch = Epoch::new(2);

/// Reads one held message and applies every job fact under the restarted run's epoch.
fn read_as_restarted(w: &Fixture, listener: &PoolListener<'_>) {
    poll_once(listener);
    let facts = mayfly_control::listener::JobFacts::new(&w.h.store, RESTARTED);
    let report = block_on(w.h.worker.catch_up(&facts)).unwrap_or_else(|e| panic!("{e}"));
    assert!(report.failed.is_empty(), "{report:?}");
}

/// Whether attempt 1's VM may still run its runner: nothing retired it and no stop is issuable.
fn left_running(w: &Fixture) -> bool {
    let a = w.attempt(1);
    a.phase == AttemptPhase::Listening && issuable(&a) == Ok(None)
}

#[test]
fn should_remove_and_retire_an_orphaned_handles_runner_when_its_job_completed_and_its_exit_is_lost()
{
    // given: GitHub answers busy for the runner while its job runs
    let w = fixture();
    let (runner, listener) = orphaned_runner_with_a_job(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    let removals = w.api.runner_removals();
    let running = block_on(m.step(attempt(1)));
    let repeats: Vec<_> = (0..5).map(|_| block_on(m.step(attempt(1)))).collect();
    let asked = w.api.runner_removals() - removals;
    w.h.clock.advance(RegistrationConfig::default().busy_retry);
    let later = block_on(m.pass());
    let under_its_job = left_running(&w);

    // when: the completion is recorded and the runner's exit never comes
    w.api
        .complete_job(runner, JobResult::Succeeded)
        .unwrap_or_else(|e| panic!("{e}"));
    read_as_restarted(&w, &listener);
    assert_eq!(w.registration(1).phase, Phase::Completed);
    let done = block_on(m.step(attempt(1)));

    // then: asked once a backoff and never stopped under the job; then removed by its id, with no
    // grace to wait for, and only then retired
    assert_eq!(running, Ok(Step::Waiting("runner_busy")));
    assert_eq!(repeats, vec![Ok(Step::Waiting("runner_busy")); 5]);
    assert_eq!(asked, 1);
    assert_eq!(later.waiting, vec![(attempt(1), "runner_busy")]);
    assert!(under_its_job);
    assert_eq!(done, Ok(Step::Moved));
    assert!(w.api.runner(runner).is_none());
    let r = w.registration(1);
    assert_eq!(
        (r.phase, r.leaked, r.result),
        (
            Phase::Deregistered,
            Some(LeakReason::HandleOrphaned),
            Some(JobResult::Succeeded)
        )
    );
    let a = w.attempt(1);
    assert_eq!(
        (a.phase, a.retire_reason),
        (
            AttemptPhase::Retiring,
            Some(RetireReason::JitPresumedLeaked)
        )
    );
}

#[test]
fn should_serve_a_drain_only_after_the_job_when_an_orphaned_handles_runner_runs_one() {
    // given
    let w = fixture();
    let (runner, listener) = orphaned_runner_with_a_job(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    let drain = |command_id| {
        let reason = RetireReason::Drain;
        w.apply(
            1,
            command_id,
            RESTARTED,
            AttemptCommand::RequestRetirement { reason },
        );
    };

    // when: a drain asks while the job runs, and again once it completed, the exit lost
    drain(0x9701);
    let refused = block_on(m.step(attempt(1)));
    let withdrawn = block_on(m.step(attempt(1)));
    let under_its_job = (left_running(&w), w.attempt(1).retirement_requested);
    w.api
        .complete_job(runner, JobResult::Succeeded)
        .unwrap_or_else(|e| panic!("{e}"));
    read_as_restarted(&w, &listener);
    drain(0x9702);
    registry.removals_fail.store(true, Ordering::SeqCst);
    let unanswered = block_on(m.step(attempt(1)));
    let held = left_running(&w);
    registry.removals_fail.store(false, Ordering::SeqCst);
    let served = block_on(m.step(attempt(1)));

    // then: busy withdraws the first (I21); the second waits for its removal's answer, then ends
    // the attempt
    assert_eq!(refused, Ok(Step::Waiting("runner_busy")));
    assert_eq!(withdrawn, Ok(Step::Waiting("runner_busy")));
    assert_eq!(under_its_job, (true, None));
    assert_eq!(unanswered, UNANSWERED);
    assert!(held);
    assert_eq!(served, Ok(Step::Moved));
    assert!(w.api.runner(runner).is_none());
    let a = w.attempt(1);
    assert_eq!(
        (a.phase, a.retire_reason),
        (AttemptPhase::Retiring, Some(RetireReason::Drain))
    );
}

/// The run `epoch` starts: its session opens and it adopts attempt 1.
fn adopted_by(w: &Fixture, command_id: u128, epoch: Epoch) {
    w.h.sessions.open(
        HostId::sample(),
        HostSession {
            epoch,
            mode: Mode::Normal,
        },
    );
    let adopt = AttemptCommand::Adopt {
        inventory_ref: EventId::from_u128(0x77),
    };
    w.apply(1, command_id, epoch, adopt);
}

#[test]
fn should_finish_the_retirement_in_the_next_runs_pass_when_the_run_died_before_withdrawing_it() {
    // given: a drain of an orphaned handle's runner, GitHub's answer that a job runs on it recorded,
    // and the run killed before it withdrew the retirement
    let w = fixture();
    let (runner, listener) = orphaned_runner_with_a_job(&w);
    let registry = Watched::over(&w);
    let reason = RetireReason::Drain;
    w.apply(
        1,
        0x9701,
        RESTARTED,
        AttemptCommand::RequestRetirement { reason },
    );
    let refused = block_on(manager(&w, &registry).step(attempt(1)));
    let left = (
        w.attempt(1).retirement_requested,
        w.registration(1).busy_refused.len(),
        w.registration(1).deregistration,
    );

    // when: the next run reads the job's end first, and its consumer is given nothing, since the dead
    // run still leases the streams
    adopted_by(&w, 0x9702, Epoch::new(3));
    w.api
        .complete_job(runner, JobResult::Succeeded)
        .unwrap_or_else(|e| panic!("{e}"));
    read_as_restarted(&w, &listener);
    let completed = w.registration(1).phase;
    let passed = block_on(manager(&w, &registry).pass());

    // then: withdrawn, the runner removed, and the attempt retired
    assert_eq!(refused, Ok(Step::Waiting("runner_busy")));
    assert_eq!(
        (left, completed),
        ((Some(reason), 1, None), Phase::Completed)
    );
    assert_eq!(passed.moved, vec![attempt(1)], "{passed:?}");
    assert!(w.api.runner(runner).is_none());
    assert_eq!(w.attempt(1).phase, AttemptPhase::Retiring);
}

#[test]
fn should_not_repeat_a_drains_busy_answer_when_the_runner_is_leaked() {
    // given: an orphaned runner under its job, which a drain asks to retire
    let w = fixture();
    let (_, _listener) = orphaned_runner_with_a_job(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    let reason = RetireReason::Drain;
    w.apply(
        1,
        0x9701,
        RESTARTED,
        AttemptCommand::RequestRetirement { reason },
    );
    let before = w.api.runner_removals();

    // when: GitHub answers busy and the retirement is withdrawn, then the manager is woken again
    // and again; then the backoff ends
    let answered = block_on(m.step(attempt(1)));
    let repeats: Vec<_> = (0..5).map(|_| block_on(m.step(attempt(1)))).collect();
    let asked = w.api.runner_removals() - before;
    w.h.clock.advance(RegistrationConfig::default().busy_retry);
    let later = block_on(m.step(attempt(1)));

    // then: the drain's answer holds for the leaked runner's own removal too
    assert_eq!(answered, Ok(Step::Waiting("runner_busy")));
    assert_eq!(repeats, vec![Ok(Step::Waiting("runner_busy")); 5]);
    assert_eq!(asked, 1);
    assert_eq!(w.attempt(1).retirement_requested, None);
    assert_eq!(later, Ok(Step::Waiting("runner_busy")));
    assert_eq!(w.api.runner_removals() - before, 2);
}

#[test]
fn should_retire_at_once_when_the_completion_follows_a_busy_answer_given_after_the_exit() {
    // given: a short job's runner exited before anything of the job was read, and a drain asked
    // for it while GitHub still called it busy
    let w = fixture();
    let (runner, listener) = exited_before_its_start_is_read(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    let reason = RetireReason::Drain;
    w.apply(
        1,
        0x9701,
        EPOCH,
        AttemptCommand::RequestRetirement { reason },
    );
    assert_eq!(
        block_on(m.step(attempt(1))),
        Ok(Step::Waiting("runner_busy"))
    );
    assert_eq!(block_on(m.step(attempt(1))), WAITING);
    assert_eq!(w.attempt(1).phase, AttemptPhase::Finished);

    // when: the job's start and completion are read, no time passing
    w.api
        .complete_job(runner, JobResult::Succeeded)
        .unwrap_or_else(|e| panic!("{e}"));
    let _refused = read_late(&w, &listener);
    let _refused = read_late(&w, &listener);
    let done = block_on(m.step(attempt(1)));

    // then: both ends known, the attempt is done, not held for the rest of the 5 minutes
    assert_eq!(done, Ok(Step::Moved));
    let a = w.attempt(1);
    assert_eq!(
        (a.phase, a.retire_reason),
        (AttemptPhase::Retiring, Some(RetireReason::JobDone))
    );
}

#[test]
fn should_leave_a_quarantined_attempt_alone_when_its_grace_expires() {
    // given
    let w = fixture();
    let (runner, _listener) = completed_attempt(&w);
    let registry = Watched::over(&w);
    let m = manager(&w, &registry);
    assert_eq!(block_on(m.step(attempt(1))), WAITING);
    w.apply(
        1,
        0x9300,
        EPOCH,
        AttemptCommand::Quarantine {
            reason: QuarantineReason::ForensicRetention,
        },
    );
    let before = w.attempt(1);
    w.h.clock.advance(DEFAULT_JOB_END_GRACE);

    // when
    let step = block_on(m.step(attempt(1)));

    // then
    assert_eq!(step, Ok(Step::Idle));
    assert_eq!(registry.probes(), 0);
    assert_eq!(w.attempt(1), before);
    assert!(w.api.runner(runner).is_some());
}

/// Attempt 1's launch sent and never answered: within its run (its deadline passed), or cut off by
/// a restart. Its runner took a job, whose start is recorded; the attempt can bind none (CP-17).
fn unanswered_launch_with_a_job(w: &Fixture, restarted: bool) -> (RunnerId, PoolListener<'_>) {
    w.activating(1);
    assert_eq!(block_on(w.manager().step(attempt(1))), Ok(Step::Moved));
    w.apply(1, 0x9200, EPOCH, issue(1, 5));
    if restarted {
        w.apply(
            1,
            0x9201,
            EPOCH,
            AttemptCommand::RecordDirectiveSent {
                directive_id: directive(1, 5),
                deadline: Deadline::at(Millis::new(u64::from(u32::MAX))),
            },
        );
        adopted_by(w, 0x9202, RESTARTED);
    } else {
        let unknown = Fact::OutcomeUnknown {
            directive_id: directive(1, 5),
        };
        w.apply(1, 0x9203, EPOCH, observe(ob(1, 5), EPOCH, unknown));
    }
    let runner = w.runner_id(1);
    let listener = pool_listener(w, 2);
    let job = w.api.queue_jobs(1, LABEL, 7).remove(0);
    poll_once(&listener);
    w.api
        .start_job(&job, runner)
        .unwrap_or_else(|e| panic!("{e}"));
    if restarted {
        read_as_restarted(w, &listener);
    } else {
        poll_once(&listener);
        assert!(apply_facts(w).iter().all(Result::is_ok));
    }
    assert_eq!(
        (w.attempt(1).job_binding, w.registration(1).phase),
        (None, Phase::Consumed)
    );
    assert!(launch_unanswered(&w.attempt(1)).is_some());
    (runner, listener)
}

/// Whether attempt 1's launch is still pending with nothing to issue: no stop, no other directive.
fn launch_still_unanswered(w: &Fixture) -> bool {
    let a = w.attempt(1);
    launch_unanswered(&a).is_some()
        && a.phase == AttemptPhase::Activating
        && !matches!(next_step(&a), SagaStep::Issue(..))
}

#[test]
fn should_never_stop_an_unanswered_launchs_runner_when_its_job_runs_and_github_keeps_answering_busy()
 {
    for restarted in [false, true] {
        // given
        let w = fixture();
        let (runner, listener) = unanswered_launch_with_a_job(&w, restarted);
        let registry = Watched::over(&w);
        let m = manager(&w, &registry);
        let removals = w.api.runner_removals();

        // when: GitHub is asked once a backoff, and answers busy each time; then the job is over
        let mut answers = Vec::new();
        let mut kept = Vec::new();
        for _ in 0..4 {
            answers.push(block_on(m.step(attempt(1))));
            kept.push(launch_still_unanswered(&w));
            w.h.clock.advance(RegistrationConfig::default().busy_retry);
        }
        let asked = w.api.runner_removals() - removals;
        w.api
            .complete_job(runner, JobResult::Succeeded)
            .unwrap_or_else(|e| panic!("{e}"));
        if restarted {
            read_as_restarted(&w, &listener);
        } else {
            poll_once(&listener);
            assert!(apply_facts(&w).iter().all(Result::is_ok));
        }
        let done = block_on(m.step(attempt(1)));

        // then: the VM is left alone under the job, and retired once GitHub removed the runner
        assert_eq!(answers, vec![Ok(Step::Waiting("runner_busy")); 4]);
        assert_eq!(kept, vec![true; 4]);
        assert_eq!(asked, 4);
        assert_eq!(done, Ok(Step::Moved));
        assert!(w.api.runner(runner).is_none());
        let a = w.attempt(1);
        assert_eq!(
            (a.phase, a.retire_reason, a.pending),
            (
                AttemptPhase::Retiring,
                Some(RetireReason::JitPresumedLeaked),
                None
            )
        );
    }
}

#[test]
fn should_retire_an_unanswered_launch_across_restarts_when_github_answers_only_in_the_last_run() {
    // given: a launch the first restart cut off, whose runner took no job; a drain asks for the
    // attempt, and GitHub does not answer the removal
    let w = fixture();
    w.activating(1);
    assert_eq!(block_on(w.manager().step(attempt(1))), Ok(Step::Moved));
    w.apply(1, 0x9200, EPOCH, issue(1, 5));
    w.apply(
        1,
        0x9201,
        EPOCH,
        AttemptCommand::RecordDirectiveSent {
            directive_id: directive(1, 5),
            deadline: Deadline::at(Millis::new(u64::from(u32::MAX))),
        },
    );
    adopted_by(&w, 0x9202, RESTARTED);
    let reason = RetireReason::Drain;
    w.apply(
        1,
        0x9203,
        RESTARTED,
        AttemptCommand::RequestRetirement { reason },
    );
    let registry = Watched::over(&w);
    registry.removals_fail.store(true, Ordering::SeqCst);
    let unanswered = block_on(manager(&w, &registry).step(attempt(1)));

    // when: the daemon restarts between the request and the answer, and again after it
    adopted_by(&w, 0x9204, Epoch::new(3));
    let held = launch_still_unanswered(&w);
    registry.removals_fail.store(false, Ordering::SeqCst);
    let removed = block_on(manager(&w, &registry).step(attempt(1)));
    adopted_by(&w, 0x9205, Epoch::new(4));
    let a = w.attempt(1);

    // then
    assert_eq!(unanswered, UNANSWERED);
    assert!(held);
    assert_eq!(removed, Ok(Step::Moved));
    assert_eq!(
        (a.phase, a.retire_reason),
        (AttemptPhase::Retiring, Some(reason))
    );
    assert!(matches!(issuable(&a), Ok(Some(_))));
}
