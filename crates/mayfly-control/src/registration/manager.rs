//! [`RegistrationManager`]: policies P9 (the mint), P10 (an unknown issue), P11 (deregister
//! before stop) and P13 (presumed leaked) over one attempt's two streams, as a durable consumer
//! and a level-triggered pass (module docs of [`crate::registration`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptEvent, AttemptState, Fact, Jit, Observation, RunnerRequestId,
    launch_unanswered,
};
use mayfly_control_domain::attempt::{Phase as AttemptPhase, RetireReason, StopDeregistration};
use mayfly_control_domain::registration::{
    DeregistrationAnswer, DeregistrationReason, LeakReason, Phase, RegistrationCommand,
    RegistrationEvent, RegistrationState, RequestRegistration, RetirementStep, RunnerId,
    RunnerRegistration, SessionHealth, retirement_step,
};
use mayfly_control_domain::{Actor, Aggregate, Command, Rejection};
use mayfly_domain::{AttemptId, Deadline, Epoch, EventId, Millis, ObservationId};
use mayfly_protocol::Mode;

use super::broker::{JitBroker, JitScope};
use super::reaper::SweepReport;
use super::{
    MIN_LISTING_GRACE, REGISTRATION_MANAGER, RegistrationConfig, ScaleSetDirectory, command_of,
    handle_of,
};
use crate::delivery::{Consumer, ConsumerError, Delivery, StoreClock};
use crate::github::{Failure, RemovalOutcome, RunnerRegistry, ScaleSetApi};
use crate::journal::{Journal, MAX_PAGE, StreamId, StreamRevision};
use crate::projection::ProjectionStore;
use crate::projection::views::{Attempts, OpenRegistrations, settled};
use crate::queries::all_rows;
use crate::sessions::HostSessions;
use crate::store::{
    AggregateStore, Clock, Outcome, Rng, SaveError, SaveRequest, StoreNotifier, decode_event,
    stream_of,
};

/// How many steps one call takes at most before it returns: each step records one command or
/// makes one call, so a delivery drives an attempt as far as it can go now (a removal, then the
/// confirmation) without ever spinning.
const MAX_ROUNDS: usize = 8;

/// What a call to [`RegistrationManager::step`] ended on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do for the attempt now, and nothing done.
    Idle,
    /// It recorded commands or made calls, and has nothing more to do now (or took its eight
    /// rounds).
    Moved,
    /// It waits for time to pass or for another call in flight (the online deadline, the
    /// listing grace, P12's grace, a mint another delivery is making, a busy runner): the pass
    /// comes back.
    Waiting(&'static str),
    /// It cannot go on now for a fault (GitHub unreachable, no data-plane session, safe mode):
    /// the consumer answers an error, so the event is delivered again after a backoff.
    Blocked(&'static str),
}

/// What one [`RegistrationManager::pass`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassReport {
    /// The registrations visited.
    pub visited: usize,
    /// Those that moved.
    pub moved: Vec<AttemptId>,
    /// Those waiting or blocked, and why.
    pub waiting: Vec<(AttemptId, &'static str)>,
    /// Those that could not be read or written.
    pub failed: Vec<(AttemptId, &'static str)>,
}

/// Memory that does not survive a restart, on purpose: a restart only waits longer (a new
/// online deadline, a new first listing, a new grace) or presumes a minted config leaked, never
/// the reverse.
#[derive(Debug, Default)]
pub(super) struct Local {
    /// Attempts a step is being taken for: steps of one attempt never overlap, so no step
    /// decides on a state another step is changing (a stale `Requested` would otherwise drop a
    /// freshly minted config).
    stepping: BTreeSet<AttemptId>,
    /// After GitHub answered busy to a runner's removal: the manager asks for none of its own (a
    /// leaked runner's, or that of one whose job completed and which exited) for a while, unless an end of the job shows up in the journal meanwhile. The reconciler waits as long before
    /// it asks for another retirement (CP-12, `reconcile::Settings::busy_retry`).
    busy: BTreeMap<AttemptId, BusyBackoff>,
    /// When the manager first saw each registration delivered (the online deadline runs from
    /// there).
    delivered_seen: BTreeMap<AttemptId, Millis>,
    /// When the reaper's first empty listing by name of each unknown issue was taken.
    empty_listing: BTreeMap<AttemptId, Millis>,
    /// P12's grace (GH-12): since when each attempt has had one end of its job missing (or no
    /// job known at all, its runner having exited), or since
    /// GitHub last answered busy for a runner whose job is over, on the grace's clock
    /// ([`RegistrationManager::with_grace_clock`]). Kept in memory on purpose: every new manager,
    /// after a restart and in each new run of one process alike, begins the grace again, so the
    /// exits and completions of the outage have a whole grace to arrive. A retirement already
    /// requested is journaled and goes on. **Limitation:** nothing else bounds the wait (an
    /// attempt has no deadline of its own), so a daemon whose runs all end sooner than the grace
    /// never retires the attempt.
    job_end: BTreeMap<AttemptId, Millis>,
    /// When the last listing of every runner was taken (P14's budget).
    pub(super) last_listing: Option<Millis>,
    /// The last sweep's report, for `doctor` and status.
    pub(super) last_sweep: Option<SweepReport>,
}

/// A busy answer's backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BusyBackoff {
    /// When GitHub answered: not asked again within [`RegistrationConfig::busy_retry`] of it.
    since: Millis,
    /// The ends of the job already in the journal when GitHub answered busy ([`job_ends`]).
    ends: u8,
}

impl BusyBackoff {
    /// Whether the manager still waits at `now`, the journal showing `ends` ends of the job. The
    /// clock is the wall's: an answer later than `now` says it was set back, and holds nothing, so
    /// the wait never lasts as long as the step (pinned by
    /// `tests/store/registration.rs::should_ask_again_when_the_clock_was_set_back_after_a_busy_answer`).
    const fn holds(self, now: Millis, busy_retry: Millis, ends: u8) -> bool {
        ends <= self.ends
            && now.get() >= self.since.get()
            && !Deadline::after(self.since, busy_retry).is_expired(now)
    }
}

/// How many of the two ends of the runner's job the journal shows: the runner's exit and the
/// job's completion. A new one since a busy answer says the job is over, and lifts the backoff.
const fn job_ends(a: &AttemptState, r: &RegistrationState) -> u8 {
    a.runner_exited as u8 + matches!(r.phase, Phase::Completed) as u8
}

/// Both of them.
const BOTH_ENDS: u8 = 2;

/// Which end of the attempt's one job is missing (P12, GH-12): the runner's exit and the job's
/// completion are two observations, and either may never come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HalfEnded {
    /// The runner exited and no job of it is known. It may have crashed, or run a job so short
    /// that its `JobStarted`, up to a long poll late (spec §4.1), is not read yet: the same grace
    /// waits for the late facts (owner, 2026-12-22).
    Unbound,
    /// The runner exited under its job, and the job's completion is not recorded.
    CompletionMissing,
    /// The job is over and the runner's exit was not seen: a lost observation, or a runner that
    /// lingers (spec §6.3). Over by its recorded completion, or, with none recorded, because
    /// the registration is deregistered: a leaked runner is removed only once GitHub shows no
    /// job on it (`formal/registration.qnt`'s `deregisteredRunsNoJob`), and the settled
    /// registration then refuses the completion.
    ExitMissing,
}

impl HalfEnded {
    const fn missing(self) -> &'static str {
        match self {
            Self::Unbound => "job",
            Self::CompletionMissing => "completion",
            Self::ExitMissing => "exit",
        }
    }
}

/// Whether, and how, the attempt's job half ended, with nothing asked yet. Only a busy or a
/// finished attempt: one quarantined, or already retiring (its cleanup held or not), is never
/// touched by the grace.
fn half_ended(a: &AttemptState, r: &RegistrationState) -> Option<HalfEnded> {
    if a.retirement_requested.is_some() {
        return None;
    }
    match a.phase {
        AttemptPhase::Busy if r.phase == Phase::Completed || r.phase == Phase::Deregistered => {
            Some(HalfEnded::ExitMissing)
        }
        AttemptPhase::Finished if r.phase == Phase::Completed => None,
        AttemptPhase::Finished if a.job_binding.is_some() || r.request_id.is_some() => {
            Some(HalfEnded::CompletionMissing)
        }
        AttemptPhase::Finished => Some(HalfEnded::Unbound),
        AttemptPhase::Busy
        | AttemptPhase::NotStarted
        | AttemptPhase::Reserved
        | AttemptPhase::Cloning
        | AttemptPhase::Booting
        | AttemptPhase::Verifying
        | AttemptPhase::Prepared
        | AttemptPhase::Activating
        | AttemptPhase::Listening
        | AttemptPhase::Backoff { .. }
        | AttemptPhase::Quarantined { .. }
        | AttemptPhase::Retiring
        | AttemptPhase::Deleting
        | AttemptPhase::Deleted
        | AttemptPhase::Lost
        | AttemptPhase::Closed => None,
    }
}

/// Why an attempt whose job half ended is retired. The existing reasons keep the meaning the
/// attempt gives them when its VM stops: `guest_died` under a job, `vm_stopped` before one. A
/// missing exit is `job_done` with or without a recorded completion: the job is over either way
/// ([`HalfEnded::ExitMissing`]), and it is the one reason a busy attempt takes.
fn end_reason(half: HalfEnded, r: &RegistrationState) -> RetireReason {
    match half {
        HalfEnded::ExitMissing => RetireReason::JobDone,
        HalfEnded::CompletionMissing | HalfEnded::Unbound if r.result.is_some() => {
            RetireReason::JobDone
        }
        HalfEnded::CompletionMissing | HalfEnded::Unbound if r.leaked.is_some() => {
            RetireReason::JitPresumedLeaked
        }
        HalfEnded::CompletionMissing => RetireReason::GuestDied,
        HalfEnded::Unbound => RetireReason::VmStopped,
    }
}

/// Where P12's grace stands for the attempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Grace {
    /// Not running: nothing is missing, or nothing waits.
    #[default]
    Off,
    /// Running.
    Running,
    /// Expired: the runner is probed.
    Over,
}

/// The attempt's history the decision needs beyond its folded state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct History {
    /// The latest `RetirementRequested` or `StopDeregistrationRequested`: P11's key.
    key: Option<EventId>,
    /// A `RunnerLaunched` was recorded.
    launched: bool,
    /// A `RunnerLaunchUnknown` was recorded.
    launch_unknown: bool,
}

/// The next thing to do for one attempt (the decision table of [`next`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Next {
    Idle,
    RecordIssueUnknown,
    Remove(RunnerId),
    PresumeLeaked(LeakReason),
    RequestDeregistration(DeregistrationReason),
    Confirm,
    /// GitHub removed the runner of a launch nobody answered: the attempt records that observation,
    /// which its waiting retirement goes on from (CP-17).
    RunnerRemoved,
    Withdraw,
    Retire(RetireReason),
    /// P12: the registration consumed a job the listening attempt has not bound yet.
    Bind(RunnerRequestId),
    RecordHandle,
    RecordDelivered,
    ConfirmOnline(RunnerId),
    Mint,
    /// A leaked runner, or one whose job is over, that GitHub answered busy for waits out its
    /// backoff.
    WaitBusy,
    /// P12's grace runs.
    WaitGrace,
    /// P12's grace is over: ask GitHub for the runner, and retire for this reason unless it is
    /// busy.
    Probe(RunnerId, HalfEnded, RetireReason),
}

/// Whether the registration holds a runner id GitHub may still list.
pub(super) const fn holds_runner(r: &RegistrationState) -> bool {
    r.runner_id.is_some()
        && matches!(
            r.phase,
            Phase::Issued
                | Phase::Delivered
                | Phase::Connected
                | Phase::Consumed
                | Phase::Completed
        )
}

/// Whether a retirement or a quarantine stop waits for P11's answer.
fn retirement_pending(a: &AttemptState) -> bool {
    match a.phase {
        AttemptPhase::Activating
        | AttemptPhase::Listening
        | AttemptPhase::Busy
        | AttemptPhase::Backoff { .. }
        | AttemptPhase::Finished => a.retirement_requested.is_some(),
        AttemptPhase::Quarantined { .. } => a.stop_deregistration == StopDeregistration::Requested,
        AttemptPhase::NotStarted
        | AttemptPhase::Reserved
        | AttemptPhase::Cloning
        | AttemptPhase::Booting
        | AttemptPhase::Verifying
        | AttemptPhase::Prepared
        | AttemptPhase::Retiring
        | AttemptPhase::Deleting
        | AttemptPhase::Deleted
        | AttemptPhase::Lost
        | AttemptPhase::Closed => false,
    }
}

/// Whether the attempt can be asked to retire for its registration's sake.
const fn retirable(a: &AttemptState) -> bool {
    a.retirement_requested.is_none()
        && matches!(
            a.phase,
            AttemptPhase::Activating | AttemptPhase::Listening | AttemptPhase::Backoff { .. }
        )
}

/// The decision, pure: what the attempt `a` and its registration `r` need next, given the
/// attempt's history, whether the broker holds its config, whether a busy answer's backoff
/// holds back the removal of its leaked runner, and where P12's grace stands. Steps of one
/// attempt never overlap, so a registration a step finds `Requested` has no mint in flight. In
/// order:
///
/// 1. a `Requested` is an unknown issue (a crash or a dropped call between the request and the
///    record): never minted again (I19);
/// 2. a pending removal is made, by the journaled id;
/// 3. P12 (GH-04): a registration that consumed a job its attempt has not bound (the runner took
///    it before the launch was journaled) binds it once the attempt listens (pinned by
///    `should_bind_only_a_consumed_job_when_its_attempt_listens_unbound` and
///    `tests/store/registration.rs::should_apply_a_second_runners_fact_and_bind_the_first_once_it_listens_when_its_launch_lags`).
///    Never one whose handle a restart orphaned: it refuses every job for good, and asking on
///    each step would keep it from the rules below, a drain's retirement included (pinned by
///    `tests/store/registration/job_end.rs::should_remove_and_retire_an_orphaned_handles_runner_when_its_job_completed_and_its_exit_is_lost`,
///    `should_serve_a_drain_only_after_the_job_when_an_orphaned_handles_runner_runs_one` and, for
///    every command a step may choose,
///    `tests::should_choose_no_command_its_stream_refuses_for_good_when_every_state_is_tried`;
///    one refused while a directive is in flight, or before adoption, is only waiting);
/// 4. P13: an orphaned handle, a launch of unknown outcome (answered so, or never answered: CP-17), or
///    an issued config that reached no
///    handle and is held nowhere is presumed leaked;
/// 5. P11: a pending retirement or quarantine stop follows `retirement_step` (I21); beside an
///    unanswered launch the removal's answer is recorded as an observation, not as a confirmation
///    (pinned by
///    `should_record_the_removal_as_an_observation_when_the_launch_is_unanswered`);
/// 6. a leaked runner is removed by its id, unless GitHub answered busy for it and the backoff
///    holds (a busy runner is never asked again on every event: its job may last hours);
/// 7. the attempt of a deregistered leaked, a lost or an absent registration is retired, never
///    launched again; and a finished attempt (its runner exited) whose registration completed
///    its job is retired `job_done` (P12's second half, GH-04; pinned by
///    `should_retire_a_finished_attempt_at_once_only_when_its_job_completed`), unless GitHub
///    answered busy for that very removal and the backoff holds (only an attempt that bound no
///    job asks for one; pinned by
///    `tests/store/registration/job_end.rs::should_ask_once_a_backoff_when_github_answers_busy_for_a_late_jobs_runner`);
/// 8. P12's grace (GH-12): a job of which one end is missing, or a runner that exited with no
///    job known ([`HalfEnded`]), waits out the grace and is then probed. An exited runner whose
///    registration is settled is retired at once: the registration refuses any late fact, so
///    there is nothing to wait for (pinned by
///    `should_wait_out_the_grace_and_probe_when_one_end_of_a_job_is_missing` and
///    `should_leave_the_attempt_alone_when_it_is_quarantined_or_already_retiring`);
/// 9. a config issued and held but whose handle is not recorded yet gets it recorded;
/// 10. a launched runner is recorded delivered, then confirmed online (ADR 0038);
/// 11. an activating attempt with its grant and a fresh verification is minted for, once.
fn next(
    a: &AttemptState,
    r: &RegistrationState,
    h: History,
    held: bool,
    backed_off: bool,
    grace: Grace,
) -> Next {
    if r.phase == Phase::Requested {
        return Next::RecordIssueUnknown;
    }
    if let (Some(_), Some(id)) = (r.deregistration, r.runner_id) {
        return Next::Remove(id);
    }
    if let Some(request_id) = r.request_id
        && matches!(r.phase, Phase::Consumed | Phase::Completed)
        && a.phase == AttemptPhase::Listening
        && a.job_binding.is_none()
        && !matches!(a.jit, Jit::Orphaned(..))
    {
        return Next::Bind(request_id);
    }
    let holds = holds_runner(r);
    if holds && r.leaked.is_none() {
        if matches!(a.jit, Jit::Orphaned(..)) {
            return Next::PresumeLeaked(LeakReason::HandleOrphaned);
        }
        if h.launch_unknown || launch_unanswered(a).is_some() {
            return Next::PresumeLeaked(LeakReason::LaunchUnknown);
        }
        if r.phase == Phase::Issued && a.jit == Jit::None && !held {
            return Next::PresumeLeaked(LeakReason::HandleOrphaned);
        }
    }
    if let Some(key) = h.key.filter(|_| retirement_pending(a)) {
        return match retirement_step(r, key) {
            RetirementStep::Deregister => {
                Next::RequestDeregistration(DeregistrationReason::Retirement { retirement: key })
            }
            RetirementStep::Confirm if launch_unanswered(a).is_none() => Next::Confirm,
            // a launched attempt's registration was issued: only the removal's answer settles it
            RetirementStep::Confirm if r.phase == Phase::Deregistered => Next::RunnerRemoved,
            RetirementStep::Confirm => Next::Idle,
            RetirementStep::Withdraw => Next::Withdraw,
            RetirementStep::Wait => Next::Idle,
        };
    }
    if holds && r.leaked.is_some() {
        if backed_off {
            return Next::WaitBusy;
        }
        return Next::RequestDeregistration(DeregistrationReason::PresumedLeaked);
    }
    if retirable(a) {
        if r.leaked.is_some() {
            return Next::Retire(RetireReason::JitPresumedLeaked);
        }
        let lost = matches!(r.phase, Phase::IssueUnknown | Phase::Absent);
        if lost && a.phase == AttemptPhase::Activating && a.jit == Jit::None {
            return Next::Retire(RetireReason::JitLost);
        }
    }
    if a.phase == AttemptPhase::Finished
        && a.retirement_requested.is_none()
        && r.phase == Phase::Completed
    {
        if backed_off {
            return Next::WaitBusy;
        }
        return Next::Retire(RetireReason::JobDone);
    }
    if let Some(half) = half_ended(a, r) {
        let reason = end_reason(half, r);
        let at_once = match half {
            HalfEnded::Unbound | HalfEnded::CompletionMissing => settled(r.phase),
            HalfEnded::ExitMissing => false,
        };
        return match (at_once, grace, r.runner_id) {
            (true, _, _) | (false, Grace::Over, None) => Next::Retire(reason),
            (false, Grace::Over, Some(id)) => Next::Probe(id, half, reason),
            (false, Grace::Off | Grace::Running, _) => Next::WaitGrace,
        };
    }
    if r.phase == Phase::Issued && r.leaked.is_none() && a.jit == Jit::None && held {
        return Next::RecordHandle;
    }
    if h.launched && matches!(a.jit, Jit::Taken(..)) && r.phase == Phase::Issued {
        return Next::RecordDelivered;
    }
    if r.phase == Phase::Delivered
        && r.leaked.is_none()
        && let Some(id) = r.runner_id
    {
        return Next::ConfirmOnline(id);
    }
    let activating = a.phase == AttemptPhase::Activating
        && a.grant_ref.is_some()
        && a.fresh_verification
        && a.jit == Jit::None
        && a.retirement_requested.is_none();
    if activating && r.phase == Phase::Unrequested {
        return Next::Mint;
    }
    Next::Idle
}

/// Whether a failed mint certainly created no runner: a definite refusal (I19 holds either way;
/// this only decides between `RecordAbsent` and `RecordIssueUnknown`).
const fn definite(failure: Failure) -> bool {
    matches!(
        failure,
        Failure::Throttled | Failure::Refused { .. } | Failure::Credentials | Failure::ScaleSetGone
    )
}

/// How a save ended, for the manager: `Ok(true)` when it appended (the state moved),
/// `Ok(false)` when it was decided without a change (a refusal, an acceptance with no event, a
/// decision recorded before under another intent), an error code when nothing was decided.
fn progress<R>(saved: Result<Outcome<R>, SaveError>) -> Result<bool, &'static str> {
    match saved {
        Ok(Outcome::Accepted { appended, .. }) => Ok(!appended.streams.is_empty()),
        Ok(Outcome::Refused { .. }) | Err(SaveError::CommandIdReused { .. }) => Ok(false),
        Err(error) if error.is_retryable() => Err("conflict"),
        Err(_) => Err("save_failed"),
    }
}

const fn moved(appended: bool) -> Step {
    if appended { Step::Moved } else { Step::Idle }
}

/// Holds an attempt in [`Local::stepping`] while a step is taken for it, and lets go however the
/// call ends: dropped mid-way (the delivery worker's handle deadline, or its cut when a run
/// stops) during a mint, the registration stays `Requested`, which the next step records as an
/// unknown issue.
struct Stepping<'l> {
    local: &'l Mutex<Local>,
    attempt: AttemptId,
}

impl<'l> Stepping<'l> {
    fn enter(local: &'l Mutex<Local>, attempt: AttemptId) -> Option<Self> {
        let entered = local
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stepping
            .insert(attempt);
        // `then`, not `then_some`: a guard built for a refused entry would drop and release
        // the holder's entry
        entered.then(|| Self { local, attempt })
    }
}

impl Drop for Stepping<'_> {
    fn drop(&mut self) {
        self.local
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stepping
            .remove(&self.attempt);
    }
}

/// The registration manager over an [`AggregateStore`] and the GitHub ports, issuing commands
/// under the run epoch of each attempt's host session (I18).
pub struct RegistrationManager<'s, J, C, R, N, A, G, D> {
    pub(super) store: &'s AggregateStore<J, C, R, N>,
    sessions: HostSessions,
    api: &'s A,
    pub(super) registry: &'s G,
    pub(super) directory: &'s D,
    broker: &'s JitBroker,
    pub(super) config: RegistrationConfig,
    grace_clock: Option<Box<dyn StoreClock>>,
    local: Mutex<Local>,
}

impl<J, C, R, N, A, G, D> std::fmt::Debug for RegistrationManager<'_, J, C, R, N, A, G, D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistrationManager")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl<'s, J, C, R, N, A, G, D> RegistrationManager<'s, J, C, R, N, A, G, D>
where
    J: Journal,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
    A: ScaleSetApi,
    G: RunnerRegistry,
    D: ScaleSetDirectory,
{
    /// A manager over `store`, reading run epochs from `sessions`, minting through `api`,
    /// reading and removing runners through `registry`, finding each pool's scale set in
    /// `directory`, and holding minted configs in `broker`.
    pub fn new(
        store: &'s AggregateStore<J, C, R, N>,
        sessions: HostSessions,
        api: &'s A,
        registry: &'s G,
        directory: &'s D,
        broker: &'s JitBroker,
        config: RegistrationConfig,
    ) -> Self {
        Self {
            store,
            sessions,
            api,
            registry,
            directory,
            broker,
            config,
            grace_clock: None,
            local: Mutex::new(Local::default()),
        }
    }

    /// Times P12's grace on `clock` instead of the store's wall clock: one that never steps and,
    /// in production, stands still while the host sleeps (the delivery ledger's, anchored to the
    /// monotonic clock), so neither a clock step nor a sleep longer than the grace expires it.
    /// Only a sleep's length is left out: what was left of the grace runs on after the wake.
    /// Pinned by
    /// `tests/store/registration/job_end.rs::should_not_expire_the_grace_when_only_the_wall_clock_jumps`.
    #[must_use]
    pub fn with_grace_clock(mut self, clock: impl StoreClock + 'static) -> Self {
        self.grace_clock = Some(Box::new(clock));
        self
    }

    /// The manager's timing.
    #[must_use]
    pub const fn config(&self) -> &RegistrationConfig {
        &self.config
    }

    /// The instant P12's grace is timed by: [`Self::with_grace_clock`]'s, else the store's.
    #[must_use]
    pub fn grace_now(&self) -> Millis {
        self.grace_clock
            .as_ref()
            .map_or_else(|| self.store.clock().now(), |clock| clock.now())
    }

    pub(super) fn local(&self) -> MutexGuard<'_, Local> {
        self.local.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The run epoch commands for attempt `a` are issued under: its host's session (I18). An
    /// attempt with no session, or naming no host, waits for one.
    pub(super) fn epoch(&self, a: &AttemptState) -> Option<Epoch> {
        let identity = a.identity.as_ref()?;
        self.sessions.get(&identity.host_id).map(|s| s.epoch)
    }

    /// Takes `attempt`'s next steps until none is left now (at most eight rounds). A step
    /// already being taken for the attempt answers [`Step::Blocked`] `stepping` at once, so
    /// two steps never decide on one state (pinned by
    /// `tests/store/registration.rs::should_block_a_second_step_when_a_mint_is_in_flight_for_the_attempt`).
    ///
    /// # Errors
    /// A fixed code when a stream cannot be read or a command not saved.
    pub async fn step(&self, attempt: AttemptId) -> Result<Step, &'static str> {
        let Some(_stepping) = Stepping::enter(&self.local, attempt) else {
            return Ok(Step::Blocked("stepping"));
        };
        self.steps(attempt).await
    }

    async fn steps(&self, attempt: AttemptId) -> Result<Step, &'static str> {
        let mut moved_any = false;
        for _ in 0..MAX_ROUNDS {
            match self.once(attempt).await? {
                Step::Moved => moved_any = true,
                Step::Idle if moved_any => return Ok(Step::Moved),
                ended => return Ok(ended),
            }
        }
        Ok(Step::Moved)
    }

    /// Visits every registration that is not settled, or whose attempt still waits on it (a
    /// deregistered or absent registration is skipped only when its attempt has no retirement
    /// to confirm, nothing to retire and no end of its job missing, so the pass stays the safety
    /// net of a consumer that failed): P10's listing by name for an unknown issue, then its
    /// steps (a removal GitHub did not answer, a busy runner's backoff, the online deadline, a
    /// pending retirement, P12's grace). The supervision tree runs it when a run recovered, then
    /// once a minute (RT-07).
    ///
    /// It reads only the registrations not settled (the `open_registrations` projection) and
    /// the attempts in a phase whose retirement may still wait on a settled registration
    /// (`attempts` rows activating, listening, busy, backing off, finished or quarantined), never
    /// every registration stream ever written (RT-07, CP-05's note). An activating attempt with no
    /// registration stream is asked for here too, since a killed run may still lease its stream
    /// from the consumer. The store must keep the control projections
    /// (`crate::projection::control`). Pinned by
    /// `tests/store/registration.rs::should_skip_a_settled_registration_when_its_attempt_needs_nothing`
    /// and `::should_mint_once_in_the_pass_when_no_registration_was_asked_for_before_the_run_died`.
    pub async fn pass(&self) -> PassReport
    where
        J: ProjectionStore,
    {
        let mut report = PassReport::default();
        let attempts = match self.pass_candidates().await {
            Ok(attempts) => attempts,
            Err(code) => {
                report.failed.push((AttemptId::from_u128(0), code));
                return report;
            }
        };
        for attempt in attempts {
            match self
                .store
                .load_with_head::<RunnerRegistration>(&attempt.to_string())
                .await
            {
                // not asked for yet: only an attempt that waits for its registration is the pass's
                Ok((_, None)) => match self.store.load::<Attempt>(&attempt.to_string()).await {
                    Ok(a) if a.phase == AttemptPhase::Activating => {}
                    Ok(_) => continue,
                    Err(_) => {
                        report.failed.push((attempt, "attempt_unreadable"));
                        continue;
                    }
                },
                Ok((r, _)) if settled(r.phase) => {
                    match self.store.load::<Attempt>(&attempt.to_string()).await {
                        Ok(a)
                            if !retirement_pending(&a)
                                && !retirable(&a)
                                && half_ended(&a, &r).is_none() =>
                        {
                            continue;
                        }
                        Ok(_) => {}
                        Err(_) => {
                            report.failed.push((attempt, "attempt_unreadable"));
                            continue;
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    report.failed.push((attempt, "registration_unreadable"));
                    continue;
                }
            }
            report.visited += 1;
            let Some(_stepping) = Stepping::enter(&self.local, attempt) else {
                report.waiting.push((attempt, "stepping"));
                continue;
            };
            let step = match self.reap_by_name(attempt).await {
                Ok(Step::Moved) => self.steps(attempt).await.map(|s| match s {
                    Step::Idle => Step::Moved,
                    other => other,
                }),
                Ok(Step::Idle) => self.steps(attempt).await,
                other => other,
            };
            match step {
                Ok(Step::Moved) => report.moved.push(attempt),
                Ok(Step::Idle) => {}
                Ok(Step::Waiting(why) | Step::Blocked(why)) => report.waiting.push((attempt, why)),
                Err(code) => report.failed.push((attempt, code)),
            }
        }
        report
    }

    /// The pass's candidates: every registration not settled, and every attempt whose
    /// retirement may still wait on its registration, in id order without repeats.
    async fn pass_candidates(&self) -> Result<Vec<AttemptId>, &'static str>
    where
        J: ProjectionStore,
    {
        let journal = self.store.journal();
        let open = all_rows::<OpenRegistrations, J>(journal)
            .await
            .map_err(|_| "projection_unreadable")?;
        let live = all_rows::<Attempts, J>(journal)
            .await
            .map_err(|_| "projection_unreadable")?;
        let mut candidates: BTreeSet<AttemptId> =
            open.into_iter().map(|(_, row)| row.attempt_id).collect();
        candidates.extend(
            live.into_iter()
                .filter(|(_, row)| {
                    matches!(
                        row.phase.as_str(),
                        "activating"
                            | "listening"
                            | "busy"
                            | "backoff"
                            | "finished"
                            | "quarantined"
                    )
                })
                .map(|(_, row)| row.attempt_id),
        );
        Ok(candidates.into_iter().collect())
    }

    /// Every attempt with a registration stream, in the journal's key order.
    pub(super) async fn registration_attempts(&self) -> Result<Vec<AttemptId>, &'static str> {
        const PREFIX: &str = "registration-";
        let mut after = StreamId::new("registration").map_err(|_| "invalid_stream")?;
        let mut attempts = Vec::new();
        loop {
            let page = self
                .store
                .journal()
                .streams(Some(&after), MAX_PAGE)
                .await
                .map_err(|_| "journal_unreadable")?;
            let Some(last) = page.last() else {
                return Ok(attempts);
            };
            for head in &page {
                match head.stream.as_str().strip_prefix(PREFIX) {
                    Some(id) => attempts.extend(id.parse::<AttemptId>().ok()),
                    None if head.stream.as_str() > PREFIX => return Ok(attempts),
                    None => {}
                }
            }
            after = last.stream.clone();
        }
    }

    async fn once(&self, attempt: AttemptId) -> Result<Step, &'static str> {
        let instance = attempt.to_string();
        let (a, a_head) = self
            .store
            .load_with_head::<Attempt>(&instance)
            .await
            .map_err(|_| "attempt_unreadable")?;
        let (r, r_head) = self
            .store
            .load_with_head::<RunnerRegistration>(&instance)
            .await
            .map_err(|_| "registration_unreadable")?;
        let history = self.history(&instance).await?;
        self.tidy(attempt, &a, &r);
        let held = self.broker.holds(handle_of(attempt));
        let now = self.store.clock().now();
        let ends = job_ends(&a, &r);
        let backed_off = self
            .local()
            .busy
            .get(&attempt)
            .is_some_and(|b| b.holds(now, self.config.busy_retry, ends));
        let grace = self.grace(attempt, half_ended(&a, &r));
        let decided = next(&a, &r, history, held, backed_off, grace);
        match decided {
            Next::Idle => return Ok(Step::Idle),
            Next::WaitGrace => return Ok(Step::Waiting("job_end_grace")),
            _ => {}
        }
        let Some(epoch) = self.epoch(&a) else {
            return Ok(Step::Blocked("no_session"));
        };
        let a_rev = a_head.map(StreamRevision::get);
        let r_rev = r_head.map(StreamRevision::get);
        let (tag, body) = match decided {
            Next::Idle | Next::WaitGrace => return Ok(Step::Idle),
            Next::WaitBusy => return Ok(Step::Waiting("runner_busy")),
            Next::Remove(id) => {
                return self.remove(attempt, epoch, r_rev, id, ends).await;
            }
            Next::RecordHandle => return self.record_handle(attempt, epoch).await,
            Next::ConfirmOnline(id) => {
                return self.confirm_online(attempt, epoch, r_rev, id).await;
            }
            Next::Probe(id, half, reason) => {
                return self.probe(attempt, epoch, a_rev, id, half, reason).await;
            }
            Next::Mint => return self.mint(attempt, &a, epoch).await,
            Next::Confirm => {
                let saved = self
                    .attempt(
                        attempt,
                        epoch,
                        "confirm",
                        a_rev,
                        AttemptCommand::ConfirmRetirement,
                    )
                    .await;
                return progress(saved).map(moved);
            }
            Next::RunnerRemoved => {
                let Some(identity) = a.identity.as_ref() else {
                    return Ok(Step::Idle);
                };
                let body = AttemptCommand::RecordObservation(Observation {
                    observation_id: ObservationId::from_u128(
                        command_of("removed", attempt, a_rev).as_u128(),
                    ),
                    epoch,
                    generation: identity.generation,
                    fact: Fact::RunnerRemoved,
                });
                let saved = self.attempt(attempt, epoch, "removed", a_rev, body).await;
                return progress(saved).map(moved);
            }
            Next::Withdraw => {
                let saved = self
                    .attempt(
                        attempt,
                        epoch,
                        "withdraw",
                        a_rev,
                        AttemptCommand::WithdrawRetirement,
                    )
                    .await;
                if matches!(a.phase, AttemptPhase::Busy | AttemptPhase::Finished) {
                    let complete = a.phase == AttemptPhase::Finished && r.phase == Phase::Completed;
                    self.busy_after_the_end(attempt, complete);
                }
                return progress(saved).map(moved);
            }
            Next::Bind(request_id) => {
                let body = AttemptCommand::BindJob { request_id };
                let saved = self.attempt(attempt, epoch, "bind", a_rev, body).await;
                return progress(saved).map(moved);
            }
            Next::Retire(reason) => {
                let body = AttemptCommand::RequestRetirement { reason };
                let saved = self.attempt(attempt, epoch, "retire", a_rev, body).await;
                return progress(saved).map(moved);
            }
            // the same id as the mint's own record: a record whose commit was in doubt is
            // answered by its receipt, never recorded twice
            Next::RecordIssueUnknown => {
                tracing::warn!(attempt = %attempt, "registration_issue_unknown");
                let body = RegistrationCommand::RecordIssueUnknown;
                let saved = self
                    .registration(attempt, epoch, "outcome", None, body)
                    .await;
                return progress(saved).map(moved);
            }
            Next::PresumeLeaked(reason) => {
                tracing::warn!(
                    attempt = %attempt,
                    reason = leak_name(reason),
                    "registration_presumed_leaked"
                );
                ("leak", RegistrationCommand::PresumeLeaked { reason })
            }
            Next::RequestDeregistration(reason) => (
                "deregister",
                RegistrationCommand::RequestDeregistration { reason },
            ),
            Next::RecordDelivered => ("delivered", RegistrationCommand::RecordDelivered),
        };
        let saved = self.registration(attempt, epoch, tag, r_rev, body).await;
        progress(saved).map(moved)
    }

    /// Lets go of what the attempt no longer needs: a config whose launch will never come (the
    /// registration is not issued, is leaked, or its handle was taken or orphaned), the broker's
    /// memory of a settled registration's handle, and the deadlines of phases it left.
    fn tidy(&self, attempt: AttemptId, a: &AttemptState, r: &RegistrationState) {
        let handle = handle_of(attempt);
        let launchable = r.phase == Phase::Issued
            && r.leaked.is_none()
            && matches!(a.jit, Jit::None | Jit::Issued(..));
        if matches!(r.phase, Phase::Deregistered | Phase::Absent) {
            // never minted again (I19): the handle can be forgotten
            self.broker.forget(handle);
        } else if !launchable {
            self.broker.discard(handle);
        }
        let mut local = self.local();
        if !holds_runner(r) {
            local.busy.remove(&attempt);
        }
        if r.phase != Phase::Delivered {
            local.delivered_seen.remove(&attempt);
        }
        if r.phase != Phase::IssueUnknown {
            local.empty_listing.remove(&attempt);
        }
        if !matches!(a.phase, AttemptPhase::Busy | AttemptPhase::Finished) {
            local.job_end.remove(&attempt);
        }
    }

    /// Where P12's grace stands now. It starts when the manager first sees one end of a job
    /// without the other, or a runner's exit with no job known; a `JobStarted` read meanwhile
    /// does not begin it again (pinned by
    /// `tests/store/registration/job_end.rs::should_retire_as_a_dead_guest_after_the_probe_when_only_the_start_of_a_late_job_arrives`).
    fn grace(&self, attempt: AttemptId, half: Option<HalfEnded>) -> Grace {
        let now = self.grace_now();
        let mut local = self.local();
        let since = half.map(|_| *local.job_end.entry(attempt).or_insert(now));
        match since {
            None => Grace::Off,
            Some(since) if Deadline::after(since, self.config.job_end_grace).is_expired(now) => {
                Grace::Over
            }
            Some(_) => Grace::Running,
        }
    }

    /// GitHub shows, or answered, busy for a runner that exited or whose job is over: drift (a
    /// JIT runner takes one job), reported, and nothing is concluded; the grace begins again. With
    /// both ends known (`complete`) no grace runs, so the next request waits out
    /// [`RegistrationConfig::busy_retry`] as a leaked runner's does.
    fn busy_after_the_end(&self, attempt: AttemptId, complete: bool) {
        tracing::warn!(attempt = %attempt, "runner_busy_after_its_end");
        let since = self.grace_now();
        let answered = self.store.clock().now();
        let mut local = self.local();
        local.job_end.insert(attempt, since);
        if complete {
            let backoff = BusyBackoff {
                since: answered,
                ends: BOTH_ENDS,
            };
            local.busy.insert(attempt, backoff);
        }
    }

    /// P12's probe (GH-12), once the grace is over: the runner read by its journaled id. Gone,
    /// offline or idle, no job runs on it, and the attempt's retirement is requested; P11 then
    /// removes the runner by its id before the VM stops, and GitHub still refuses that removal
    /// should a job run after all (I21), as when its answer carries no `busy`. Busy concludes
    /// nothing, and the grace begins again. An error concludes nothing either: the grace stays
    /// over and the next step asks again. Pinned by
    /// `tests/store/registration/job_end.rs::should_probe_and_retire_after_the_grace_when_a_completed_jobs_runner_never_exits`,
    /// `should_probe_again_after_the_grace_when_the_runner_is_busy` and
    /// `should_conclude_nothing_when_github_cannot_answer_the_probe`.
    async fn probe(
        &self,
        attempt: AttemptId,
        epoch: Epoch,
        revision: Option<u64>,
        id: RunnerId,
        half: HalfEnded,
        reason: RetireReason,
    ) -> Result<Step, &'static str> {
        let busy = match self.registry.get_runner(id).await {
            Ok(runner) => runner.is_some_and(|r| r.id == id && r.busy == Some(true)),
            Err(error) => return Ok(Step::Blocked(error.failure.as_str())),
        };
        if busy {
            self.busy_after_the_end(attempt, false);
            return Ok(Step::Waiting("runner_busy"));
        }
        tracing::warn!(attempt = %attempt, missing = half.missing(), "job_end_grace_expired");
        let body = AttemptCommand::RequestRetirement { reason };
        let saved = self.attempt(attempt, epoch, "retire", revision, body).await;
        progress(saved).map(moved)
    }

    /// The attempt's history: P11's key and the launch's outcome.
    async fn history(&self, instance: &str) -> Result<History, &'static str> {
        let stream = stream_of::<Attempt>(instance).map_err(|_| "invalid_stream")?;
        let events = self
            .store
            .journal()
            .read_stream(&stream, None, None)
            .await
            .map_err(|_| "attempt_unreadable")?;
        let mut history = History::default();
        for recorded in &events {
            match decode_event::<AttemptEvent>(recorded).map_err(|_| "attempt_undecodable")? {
                AttemptEvent::RetirementRequested(..)
                | AttemptEvent::StopDeregistrationRequested(..) => {
                    history.key = Some(recorded.event_id);
                }
                AttemptEvent::RunnerLaunched(..) => history.launched = true,
                AttemptEvent::RunnerLaunchUnknown(..) => history.launch_unknown = true,
                _ => {}
            }
        }
        Ok(history)
    }

    /// The registration's `RegistrationIssued` event: the attempt's `registration_ref`.
    async fn issued_event(&self, instance: &str) -> Result<Option<EventId>, &'static str> {
        let stream = stream_of::<RunnerRegistration>(instance).map_err(|_| "invalid_stream")?;
        let events = self
            .store
            .journal()
            .read_stream(&stream, None, None)
            .await
            .map_err(|_| "registration_unreadable")?;
        for recorded in &events {
            if let RegistrationEvent::RegistrationIssued(..) =
                decode_event::<RegistrationEvent>(recorded)
                    .map_err(|_| "registration_undecodable")?
            {
                return Ok(Some(recorded.event_id));
            }
        }
        Ok(None)
    }

    /// Saves `body` on `attempt`'s registration under a command id derived from `tag` and the
    /// revision the decision read.
    pub(super) async fn registration(
        &self,
        attempt: AttemptId,
        epoch: Epoch,
        tag: &str,
        revision: Option<u64>,
        body: RegistrationCommand,
    ) -> Result<Outcome<<RunnerRegistration as Aggregate>::Rejection>, SaveError> {
        let command = Command::new(
            command_of(tag, attempt, revision),
            self.store.clock().now(),
            epoch,
            Actor::Automation {
                policy: REGISTRATION_MANAGER,
            },
            body,
        );
        self.store
            .execute::<RunnerRegistration>(SaveRequest::new(attempt, command))
            .await
    }

    /// Saves `body` on the attempt under a command id derived from `tag` and the revision the
    /// decision read.
    async fn attempt(
        &self,
        attempt: AttemptId,
        epoch: Epoch,
        tag: &str,
        revision: Option<u64>,
        body: AttemptCommand,
    ) -> Result<Outcome<<Attempt as Aggregate>::Rejection>, SaveError> {
        let command = Command::new(
            command_of(tag, attempt, revision),
            self.store.clock().now(),
            epoch,
            Actor::Automation {
                policy: REGISTRATION_MANAGER,
            },
            body,
        );
        self.store
            .execute::<Attempt>(SaveRequest::new(attempt, command))
            .await
    }

    /// P9: asks for the registration once, mints the JIT config once, holds it in the broker
    /// and records the answer. The config never reaches the journal, a log or an error.
    /// Pinned by `tests/store/registration.rs::should_mint_once_and_record_only_the_handle_when_an_attempt_is_activating`
    /// and `should_retire_the_attempt_and_never_mint_again_when_the_jit_answer_is_lost`.
    async fn mint(
        &self,
        attempt: AttemptId,
        a: &AttemptState,
        epoch: Epoch,
    ) -> Result<Step, &'static str> {
        let Some(identity) = &a.identity else {
            return Ok(Step::Idle);
        };
        if self
            .sessions
            .get(&identity.host_id)
            .is_some_and(|s| s.mode == Mode::Safe)
        {
            return Ok(Step::Blocked("safe_mode"));
        }
        let Some((scale_set, health)) = self.directory.scale_set(&identity.pool) else {
            return Ok(Step::Blocked("no_scale_set"));
        };
        if health == SessionHealth::Degraded {
            // P21: minting is frozen; the aggregate would refuse it too
            return Ok(Step::Blocked("scale_set_degraded"));
        }
        let request = RegistrationCommand::RequestRegistration(RequestRegistration {
            attempt_id: attempt,
            runner_name: identity.vm_name.clone(),
            scale_set,
            session: SessionHealth::Healthy,
        });
        match self
            .registration(attempt, epoch, "request", None, request)
            .await
        {
            Ok(Outcome::Accepted {
                appended,
                replayed: false,
            }) if !appended.streams.is_empty() => {}
            // asked before, by another run: its outcome is not this call's
            Ok(Outcome::Accepted { .. }) => return Ok(Step::Moved),
            Ok(Outcome::Refused { rejection, .. }) => return Ok(Step::Waiting(rejection.code())),
            Err(error) if error.is_retryable() => return Err("conflict"),
            Err(_) => return Err("save_failed"),
        }
        let name = identity.vm_name.to_string();
        let minted = self
            .api
            .generate_jit_config(scale_set, &name, &self.config.work_folder)
            .await;
        match minted {
            Ok(jit) => {
                let handle = handle_of(attempt);
                // a handle already used means this attempt minted before: the config is not
                // held, and the next step presumes it leaked
                let _ = self
                    .broker
                    .put(handle, JitScope { attempt, epoch }, jit.encoded);
                let saved = self
                    .registration(
                        attempt,
                        epoch,
                        "outcome",
                        None,
                        RegistrationCommand::RecordIssued {
                            runner_id: jit.runner.id,
                        },
                    )
                    .await;
                match progress(saved) {
                    Ok(appended) => Ok(moved(appended)),
                    Err(code) => {
                        self.broker.discard(handle);
                        Err(code)
                    }
                }
            }
            Err(error) => {
                tracing::warn!(
                    attempt = %attempt,
                    failure = error.failure.as_str(),
                    "registration_mint_failed"
                );
                let body = if definite(error.failure) {
                    RegistrationCommand::RecordAbsent
                } else {
                    RegistrationCommand::RecordIssueUnknown
                };
                let saved = self
                    .registration(attempt, epoch, "outcome", None, body)
                    .await;
                progress(saved).map(moved)
            }
        }
    }

    /// Records the held config's handle on the attempt (`RecordJitHandle`, once per attempt). A
    /// refusal (the attempt left activation meanwhile) drops the config: the next step presumes
    /// the registration leaked and removes its runner.
    async fn record_handle(&self, attempt: AttemptId, epoch: Epoch) -> Result<Step, &'static str> {
        let handle = handle_of(attempt);
        let Some(registration_ref) = self.issued_event(&attempt.to_string()).await? else {
            return Ok(Step::Idle);
        };
        let saved = self
            .attempt(
                attempt,
                epoch,
                "handle",
                None,
                AttemptCommand::RecordJitHandle {
                    handle_id: handle,
                    registration_ref,
                },
            )
            .await;
        match saved {
            Ok(Outcome::Accepted { .. }) => Ok(Step::Moved),
            Ok(Outcome::Refused { .. }) | Err(SaveError::CommandIdReused { .. }) => {
                self.broker.discard(handle);
                Ok(Step::Moved)
            }
            Err(error) if error.is_retryable() => Err("conflict"),
            Err(_) => Err("save_failed"),
        }
    }

    /// Removes the runner by its journaled id and records GitHub's answer; an unanswered call
    /// leaves the request pending (asked again by id, which is idempotent). A busy answer is final
    /// for the retirement that asked (I21), and holds the manager's own next request back for
    /// [`RegistrationConfig::busy_retry`] whoever asked, until the journal shows more of
    /// the job's `ends` than now (pinned by
    /// `tests/store/registration.rs::should_bound_the_removals_when_a_leaked_runner_stays_busy` and
    /// `tests/store/registration/job_end.rs::should_not_repeat_a_drains_busy_answer_when_the_runner_is_leaked`).
    async fn remove(
        &self,
        attempt: AttemptId,
        epoch: Epoch,
        revision: Option<u64>,
        id: RunnerId,
        ends: u8,
    ) -> Result<Step, &'static str> {
        let answer = match self.registry.remove_runner(id).await {
            // 204 or not found: gone, which is not proof that mayfly removed it (spec §7); the
            // port does not tell them apart, and either deregisters
            Ok(RemovalOutcome::Gone) => DeregistrationAnswer::Removed,
            Ok(RemovalOutcome::Busy) => DeregistrationAnswer::Busy,
            Err(error) => return Ok(Step::Blocked(error.failure.as_str())),
        };
        let saved = self
            .registration(
                attempt,
                epoch,
                "answer",
                revision,
                RegistrationCommand::RecordDeregistration { answer },
            )
            .await;
        let appended = progress(saved)?;
        if answer == DeregistrationAnswer::Busy {
            let since = self.store.clock().now();
            self.local()
                .busy
                .insert(attempt, BusyBackoff { since, ends });
            return Ok(Step::Waiting("runner_busy"));
        }
        Ok(moved(appended))
    }

    /// The online confirmation (ADR 0038): the issued id online (or already busy) is
    /// `RecordConnected`; not seen by the deadline, the registration is presumed leaked.
    async fn confirm_online(
        &self,
        attempt: AttemptId,
        epoch: Epoch,
        revision: Option<u64>,
        id: RunnerId,
    ) -> Result<Step, &'static str> {
        let now = self.store.clock().now();
        let since = *self.local().delivered_seen.entry(attempt).or_insert(now);
        let seen = match self.registry.get_runner(id).await {
            Ok(Some(runner)) => {
                runner.id == id && (runner.online == Some(true) || runner.busy == Some(true))
            }
            Ok(None) => false,
            Err(error) => return Ok(Step::Blocked(error.failure.as_str())),
        };
        if seen {
            let saved = self
                .registration(
                    attempt,
                    epoch,
                    "connected",
                    revision,
                    RegistrationCommand::RecordConnected { runner_id: id },
                )
                .await;
            return progress(saved).map(moved);
        }
        if !Deadline::after(since, self.config.online_deadline).is_expired(now) {
            return Ok(Step::Waiting("not_online_yet"));
        }
        tracing::warn!(attempt = %attempt, "registration_not_seen_online");
        let saved = self
            .registration(
                attempt,
                epoch,
                "leak",
                revision,
                RegistrationCommand::PresumeLeaked {
                    reason: LeakReason::NotSeenOnline,
                },
            )
            .await;
        progress(saved).map(moved)
    }

    /// P10: lists runners by an unknown issue's exact name. One listed is journaled
    /// (`RecordFoundByName`, presumed leaked; the steps remove it by that id); none is recorded
    /// absent only on a second empty listing at least the listing grace after the first, since
    /// GitHub's listing may lag behind a lost mint (`formal/registration.qnt`,
    /// `absentOnlyWhenNoRunner`). Pinned by
    /// `tests/store/registration.rs::should_find_the_runner_by_name_on_the_second_listing_when_the_first_lagged`
    /// and `should_record_absent_only_after_a_second_empty_listing_when_the_grace_passed`.
    pub(super) async fn reap_by_name(&self, attempt: AttemptId) -> Result<Step, &'static str> {
        let instance = attempt.to_string();
        let (r, r_head) = self
            .store
            .load_with_head::<RunnerRegistration>(&instance)
            .await
            .map_err(|_| "registration_unreadable")?;
        let Some(name) = r
            .runner_name
            .as_ref()
            .filter(|_| r.phase == Phase::IssueUnknown)
        else {
            return Ok(Step::Idle);
        };
        let a = self
            .store
            .load::<Attempt>(&instance)
            .await
            .map_err(|_| "attempt_unreadable")?;
        let Some(epoch) = self.epoch(&a) else {
            return Ok(Step::Blocked("no_session"));
        };
        let name = name.to_string();
        let listed = match self.registry.find_runners(&name).await {
            Ok(listed) => listed,
            Err(error) => return Ok(Step::Blocked(error.failure.as_str())),
        };
        let found = listed.iter().find(|runner| {
            runner.name == name && runner.scale_set.is_none_or(|s| Some(s) == r.scale_set)
        });
        let revision = r_head.map(StreamRevision::get);
        if let Some(runner) = found {
            let saved = self
                .registration(
                    attempt,
                    epoch,
                    "found",
                    revision,
                    RegistrationCommand::RecordFoundByName {
                        runner_id: runner.id,
                    },
                )
                .await;
            return progress(saved).map(moved);
        }
        let now = self.store.clock().now();
        let first = *self.local().empty_listing.entry(attempt).or_insert(now);
        let grace = self.config.listing_grace.max(MIN_LISTING_GRACE);
        if first == now || !Deadline::after(first, grace).is_expired(now) {
            return Ok(Step::Waiting("listing_grace"));
        }
        let saved = self
            .registration(
                attempt,
                epoch,
                "absent",
                revision,
                RegistrationCommand::RecordAbsent,
            )
            .await;
        progress(saved).map(moved)
    }
}

const fn leak_name(reason: LeakReason) -> &'static str {
    match reason {
        LeakReason::LaunchUnknown => "launch_unknown",
        LeakReason::HandleOrphaned => "handle_orphaned",
        LeakReason::NotSeenOnline => "not_seen_online",
        LeakReason::IdentityDoubt => "identity_doubt",
        LeakReason::RedactionViolation => "redaction_violation",
        LeakReason::IssueUnknown => "issue_unknown",
    }
}

impl<J, C, R, N, A, G, D> Consumer for RegistrationManager<'_, J, C, R, N, A, G, D>
where
    J: Journal,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
    A: ScaleSetApi,
    G: RunnerRegistry,
    D: ScaleSetDirectory,
{
    const NAME: &'static str = REGISTRATION_MANAGER;

    /// Takes the next steps of the attempt an `attempt-*` or `registration-*` event belongs to;
    /// events of other streams pass. A step blocked by a fault answers an error, so the event
    /// comes again after a backoff; a wait for time is the pass's.
    async fn handle(&self, delivery: Delivery<'_>) -> Result<(), ConsumerError> {
        let stream = delivery.event.stream.as_str();
        let Some(id) = stream
            .strip_prefix("attempt-")
            .or_else(|| stream.strip_prefix("registration-"))
        else {
            return Ok(());
        };
        let Ok(attempt) = id.parse::<AttemptId>() else {
            return Ok(());
        };
        match self.step(attempt).await.map_err(ConsumerError::new)? {
            Step::Blocked(code) => Err(ConsumerError::new(code)),
            Step::Idle | Step::Moved | Step::Waiting(..) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use mayfly_control_domain::attempt::{
        DirectiveTag, Identity, Outcome, Pending, Phase as P, QuarantineReason, VmCondition,
    };
    use mayfly_domain::{
        CommandId, DirectiveId, Generation, HostId, ImageDigest, OwnedVmName, PoolName,
        Sample as _, SecretHandleId, Slot,
    };

    use super::*;

    fn activating() -> AttemptState {
        let mut a = AttemptState::initial();
        a.phase = P::Activating;
        a.grant_ref = Some(EventId::from_u128(1));
        a.fresh_verification = true;
        a
    }

    fn registration(phase: Phase, runner: Option<u64>) -> RegistrationState {
        let mut r = RegistrationState::initial();
        r.phase = phase;
        r.runner_id = runner.map(RunnerId);
        r
    }

    /// [`next`] with no grace running.
    fn decide(
        a: &AttemptState,
        r: &RegistrationState,
        h: History,
        held: bool,
        backed_off: bool,
    ) -> Next {
        next(a, r, h, held, backed_off, Grace::Off)
    }

    fn in_phase(phase: P, exited: bool) -> AttemptState {
        let mut a = AttemptState::initial();
        a.phase = phase;
        a.jit = Jit::Taken(SecretHandleId::from_u128(1));
        a.runner_exited = exited;
        a
    }

    #[test]
    fn should_wait_out_the_grace_and_probe_when_one_end_of_a_job_is_missing() {
        // given: a job over with no exit seen, an exit with no completion, an exit with no job,
        // and each once GitHub holds no runner any more
        let id = RunnerId(7);
        let busy = in_phase(P::Busy, false);
        let unbound = in_phase(P::Finished, true);
        let mut bound = unbound.clone();
        bound.job_binding = Some(RunnerRequestId(0));
        let completed = registration(Phase::Completed, Some(7));
        let consumed = registration(Phase::Consumed, Some(7));
        let connected = registration(Phase::Connected, Some(7));
        let gone = registration(Phase::Deregistered, Some(7));
        let decided = |a: &AttemptState, r: &RegistrationState| {
            [Grace::Off, Grace::Running, Grace::Over]
                .map(|grace| next(a, r, History::default(), false, false, grace))
        };

        // when
        let no_exit = [decided(&busy, &completed), decided(&busy, &gone)];
        let no_completion = decided(&bound, &consumed);
        let no_job = decided(&unbound, &connected);
        let settled = [decided(&bound, &gone), decided(&unbound, &gone)];

        // then
        let probed = |half, reason| {
            [
                Next::WaitGrace,
                Next::WaitGrace,
                Next::Probe(id, half, reason),
            ]
        };
        assert_eq!(
            no_exit,
            [probed(HalfEnded::ExitMissing, RetireReason::JobDone); 2]
        );
        assert_eq!(
            no_completion,
            probed(HalfEnded::CompletionMissing, RetireReason::GuestDied)
        );
        assert_eq!(no_job, probed(HalfEnded::Unbound, RetireReason::VmStopped));
        assert_eq!(
            settled,
            [
                [Next::Retire(RetireReason::GuestDied); 3],
                [Next::Retire(RetireReason::VmStopped); 3]
            ]
        );
    }

    #[test]
    fn should_leave_the_attempt_alone_when_it_is_quarantined_or_already_retiring() {
        // given: the grace over, the job half ended, and an attempt P12 has no say over
        let mut held = in_phase(P::Deleting, false);
        held.cleanup_held = true;
        let attempts = [
            in_phase(
                P::Quarantined {
                    reason: QuarantineReason::ForensicRetention,
                    vm: VmCondition::Running,
                },
                false,
            ),
            in_phase(P::Retiring, false),
            in_phase(P::Deleting, true),
            held,
            in_phase(P::Lost, false),
            in_phase(P::Closed, true),
        ];
        let registrations = [
            registration(Phase::Completed, Some(7)),
            registration(Phase::Consumed, Some(7)),
            registration(Phase::Connected, Some(7)),
            registration(Phase::Deregistered, Some(7)),
        ];

        // when
        let decided: Vec<Next> = attempts
            .iter()
            .flat_map(|a| {
                registrations
                    .iter()
                    .map(|r| next(a, r, History::default(), false, false, Grace::Over))
            })
            .collect();

        // then
        assert_eq!(decided, vec![Next::Idle; 24]);
    }

    #[test]
    fn should_mint_only_when_activating_with_a_grant_and_a_fresh_verification() {
        // given
        let ready = activating();
        let mut stale = activating();
        stale.fresh_verification = false;
        let mut ungranted = activating();
        ungranted.grant_ref = None;
        let none = registration(Phase::Unrequested, None);

        // when
        let decided = [&ready, &stale, &ungranted]
            .map(|a| decide(a, &none, History::default(), false, false));

        // then
        assert_eq!(decided, [Next::Mint, Next::Idle, Next::Idle]);
    }

    #[test]
    fn should_bind_only_a_consumed_job_when_its_attempt_listens_unbound() {
        // given
        let mut listening = AttemptState::initial();
        listening.phase = P::Listening;
        let mut bound = listening.clone();
        bound.job_binding = Some(RunnerRequestId(0));
        let mut activating = listening.clone();
        activating.phase = P::Activating;
        let mut finished = listening.clone();
        finished.phase = P::Finished;
        let consumed = |phase| {
            let mut r = registration(phase, Some(7));
            r.request_id = Some(RunnerRequestId(0));
            r
        };
        let connected = registration(Phase::Connected, Some(7));
        let cases = [
            (&listening, consumed(Phase::Consumed)),
            (&listening, consumed(Phase::Completed)),
            (&bound, consumed(Phase::Consumed)),
            (&activating, consumed(Phase::Consumed)),
            (&finished, consumed(Phase::Consumed)),
            (&listening, connected),
        ];

        // when
        let binds: Vec<bool> = cases
            .iter()
            .map(|(a, r)| {
                decide(a, r, History::default(), false, false) == Next::Bind(RunnerRequestId(0))
            })
            .collect();

        // then: only a listening, unbound attempt whose registration consumed the job
        assert_eq!(binds, [true, true, false, false, false, false]);
    }

    /// Every attempt a step may meet: each phase the manager acts in, with each handle, a job
    /// bound where one can be, the exit where it was seen, a retirement waiting or not.
    fn attempts() -> Vec<AttemptState> {
        let handle = SecretHandleId::from_u128(1);
        let quarantined = P::Quarantined {
            reason: QuarantineReason::ForensicRetention,
            vm: VmCondition::Running,
        };
        let phases = [
            P::Activating,
            P::Listening,
            P::Busy,
            P::Finished,
            quarantined,
            P::Retiring,
            P::Deleting,
            P::Lost,
            P::Closed,
        ];
        let handles = [
            Jit::None,
            Jit::Issued(handle),
            Jit::Taken(handle),
            Jit::Orphaned(handle),
        ];
        let mut all = Vec::new();
        for (phase, jit) in phases
            .iter()
            .flat_map(|p| handles.iter().map(move |j| (*p, *j)))
        {
            for retirement in [None, Some(RetireReason::JobDone)] {
                for bound in [false, true] {
                    // a job is bound exactly while busy; a finished attempt may have had one
                    if (phase == P::Busy && !bound)
                        || (bound && !matches!(phase, P::Busy | P::Finished))
                    {
                        continue;
                    }
                    let mut a = activating();
                    a.phase = phase;
                    a.jit = jit;
                    a.runner_exited = phase == P::Finished;
                    a.job_binding = bound.then_some(RunnerRequestId(0));
                    a.retirement_requested = retirement;
                    if phase == quarantined && retirement.is_some() {
                        a.stop_deregistration = StopDeregistration::Requested;
                    }
                    if phase == P::Activating && !matches!(jit, Jit::None) {
                        all.push(launch_unanswered_of(&a));
                    }
                    all.push(a);
                }
            }
        }
        all
    }

    /// Every registration a step may meet, for [`attempts`].
    fn registrations(key: EventId) -> Vec<RegistrationState> {
        let mut all = Vec::new();
        for phase in [
            Phase::Unrequested,
            Phase::Requested,
            Phase::IssueUnknown,
            Phase::Issued,
            Phase::Delivered,
            Phase::Connected,
            Phase::Consumed,
            Phase::Completed,
            Phase::Deregistered,
            Phase::Absent,
        ] {
            let runner = !matches!(
                phase,
                Phase::Unrequested | Phase::Requested | Phase::IssueUnknown | Phase::Absent
            );
            for leaked in [None, Some(LeakReason::HandleOrphaned)] {
                for refused in [false, true] {
                    let mut r = registration(phase, runner.then_some(7));
                    r.leaked = leaked.filter(|_| runner);
                    if matches!(phase, Phase::Consumed | Phase::Completed) {
                        r.request_id = Some(RunnerRequestId(0));
                    }
                    if refused {
                        r.busy_refused.insert(key);
                    }
                    all.push(r);
                }
            }
        }
        all
    }

    /// `a` with its launch sent and never answered (CP-17).
    fn launch_unanswered_of(a: &AttemptState) -> AttemptState {
        let mut a = a.clone();
        a.identity = Some(Identity {
            attempt_id: AttemptId::sample(),
            host_id: HostId::sample(),
            slot: Slot::new(0),
            generation: Generation::FIRST,
            vm_name: OwnedVmName::sample(),
            pool: PoolName::sample(),
            image_digest: ImageDigest::sample(),
            retry_budget: 1,
        });
        a.pending = Some(Pending {
            directive_id: DirectiveId::from_u128(5),
            tag: DirectiveTag::LaunchRunner,
            outcome: Outcome::Unknown {
                since: Millis::new(0),
            },
            deadline: Deadline::at(Millis::new(0)),
            sent: true,
            not_begun: false,
            earlier: 0,
            older: false,
            unbegun: 0,
        });
        a
    }

    #[test]
    fn should_record_the_removal_as_an_observation_when_the_launch_is_unanswered() {
        // given: a launch nobody answered, its registration not presumed leaked yet, then leaked
        let mut a = activating();
        a.jit = Jit::Issued(SecretHandleId::from_u128(1));
        let a = launch_unanswered_of(&a);
        let mut retiring = a.clone();
        retiring.retirement_requested = Some(RetireReason::JitPresumedLeaked);
        let issued = registration(Phase::Issued, Some(7));
        let with_leak = |phase| {
            let mut r = registration(phase, Some(7));
            r.leaked = Some(LeakReason::LaunchUnknown);
            r
        };
        let key = EventId::from_u128(9);
        let asked = History {
            key: Some(key),
            ..History::default()
        };

        // when
        let steps = [
            decide(&a, &issued, History::default(), false, false),
            decide(&a, &with_leak(Phase::Issued), asked, false, false),
            decide(&a, &with_leak(Phase::Deregistered), asked, false, false),
            decide(&retiring, &with_leak(Phase::Issued), asked, false, false),
            decide(
                &retiring,
                &with_leak(Phase::Deregistered),
                asked,
                false,
                false,
            ),
        ];

        // then: asked of GitHub before anything is retired, and never confirmed by a command
        assert_eq!(
            steps,
            [
                Next::PresumeLeaked(LeakReason::LaunchUnknown),
                Next::RequestDeregistration(DeregistrationReason::PresumedLeaked),
                Next::Retire(RetireReason::JitPresumedLeaked),
                Next::RequestDeregistration(DeregistrationReason::Retirement { retirement: key }),
                Next::RunnerRemoved,
            ]
        );
    }

    /// Over attempts with no directive in flight, and adopted: a command refused because of
    /// either is only waiting, and is chosen again once that is over.
    #[test]
    fn should_choose_no_command_its_stream_refuses_for_good_when_every_state_is_tried() {
        // given: a command refused for good changes nothing, so the step would choose it again for
        // ever and never reach the rules after it
        let key = EventId::from_u128(9);
        let mut chosen = 0;
        let mut refused = Vec::new();

        // when
        for a in &attempts() {
            for r in &registrations(key) {
                for (launched, launch_unknown, held, backed_off, over) in
                    (0..32_u8).map(|n| (n & 1 > 0, n & 2 > 0, n & 4 > 0, n & 8 > 0, n & 16 > 0))
                {
                    let history = History {
                        key: Some(key),
                        launched,
                        launch_unknown,
                    };
                    let grace = if over { Grace::Over } else { Grace::Running };
                    let step = next(a, r, history, held, backed_off, grace);
                    let for_attempt = match step {
                        Next::Bind(request_id) => Some(AttemptCommand::BindJob { request_id }),
                        Next::Retire(reason) | Next::Probe(_, _, reason) => {
                            Some(AttemptCommand::RequestRetirement { reason })
                        }
                        Next::Confirm => Some(AttemptCommand::ConfirmRetirement),
                        Next::RunnerRemoved => {
                            Some(AttemptCommand::RecordObservation(Observation {
                                observation_id: ObservationId::from_u128(1),
                                epoch: a.epoch,
                                generation: Generation::FIRST,
                                fact: Fact::RunnerRemoved,
                            }))
                        }
                        Next::Withdraw => Some(AttemptCommand::WithdrawRetirement),
                        _ => None,
                    };
                    let for_registration = match step {
                        Next::RecordIssueUnknown => Some(RegistrationCommand::RecordIssueUnknown),
                        Next::PresumeLeaked(reason) => {
                            Some(RegistrationCommand::PresumeLeaked { reason })
                        }
                        Next::RequestDeregistration(reason) => {
                            Some(RegistrationCommand::RequestDeregistration { reason })
                        }
                        Next::RecordDelivered => Some(RegistrationCommand::RecordDelivered),
                        Next::ConfirmOnline(runner_id) => {
                            Some(RegistrationCommand::RecordConnected { runner_id })
                        }
                        _ => None,
                    };
                    let actor = Actor::Automation {
                        policy: REGISTRATION_MANAGER,
                    };
                    let now = Millis::new(0);
                    let changed = if let Some(body) = for_attempt {
                        let (id, epoch) = (CommandId::from_u128(1), a.epoch);
                        let c = Command::new(id, now, epoch, actor, body);
                        Attempt::decide(a, c).is_ok_and(|events| !events.is_empty())
                    } else if let Some(body) = for_registration {
                        let (id, epoch) = (CommandId::from_u128(2), r.epoch);
                        let c = Command::new(id, now, epoch, actor, body);
                        RunnerRegistration::decide(r, c).is_ok_and(|events| !events.is_empty())
                    } else {
                        continue;
                    };
                    chosen += 1;
                    if !changed {
                        refused.push((a.phase, a.jit, r.phase, step));
                    }
                }
            }
        }

        // then
        assert!(chosen > 1_000, "{chosen}");
        assert_eq!(refused, Vec::new());
    }

    #[test]
    fn should_retire_a_finished_attempt_at_once_only_when_its_job_completed() {
        // given
        let mut finished = AttemptState::initial();
        finished.phase = P::Finished;
        finished.runner_exited = true;
        let mut retiring = finished.clone();
        retiring.retirement_requested = Some(RetireReason::JobDone);
        let mut busy = finished.clone();
        busy.phase = P::Busy;
        let completed = registration(Phase::Completed, Some(7));
        let mut consumed = registration(Phase::Consumed, Some(7));
        consumed.request_id = Some(RunnerRequestId(0));

        // when
        let decided = [
            decide(&finished, &completed, History::default(), false, false),
            decide(&finished, &consumed, History::default(), false, false),
            decide(&busy, &completed, History::default(), false, false),
            decide(&retiring, &completed, History::default(), false, false),
        ];

        // then
        assert_eq!(decided[0], Next::Retire(RetireReason::JobDone));
        assert_eq!(decided[1], Next::WaitGrace);
        assert_eq!(decided[2], Next::WaitGrace);
        assert_ne!(decided[3], Next::Retire(RetireReason::JobDone));
    }

    #[test]
    fn should_record_an_unknown_issue_when_a_step_finds_a_request_unanswered() {
        // given: steps never overlap, so no mint answers a request a step finds
        let a = activating();
        let requested = registration(Phase::Requested, None);

        // when
        let decided = decide(&a, &requested, History::default(), false, false);

        // then
        assert_eq!(decided, Next::RecordIssueUnknown);
    }

    #[test]
    fn should_wait_out_the_backoff_when_github_answered_busy_for_a_leaked_runner() {
        // given
        let a = activating();
        let mut leaked = registration(Phase::Connected, Some(7));
        leaked.leaked = Some(LeakReason::NotSeenOnline);

        // when
        let backed_off = decide(&a, &leaked, History::default(), false, true);
        let after = decide(&a, &leaked, History::default(), false, false);

        // then
        assert_eq!(backed_off, Next::WaitBusy);
        assert_eq!(
            after,
            Next::RequestDeregistration(DeregistrationReason::PresumedLeaked)
        );
    }

    #[test]
    fn should_presume_leaked_when_an_issued_config_is_held_nowhere_and_has_no_handle() {
        // given
        let a = activating();
        let issued = registration(Phase::Issued, Some(7));

        // when
        let held = decide(&a, &issued, History::default(), true, false);
        let lost = decide(&a, &issued, History::default(), false, false);

        // then
        assert_eq!(held, Next::RecordHandle);
        assert_eq!(lost, Next::PresumeLeaked(LeakReason::HandleOrphaned));
    }

    #[test]
    fn should_never_mint_again_when_the_issue_was_unknown_or_absent() {
        // given
        let a = activating();

        // when
        let decided = [Phase::IssueUnknown, Phase::Absent].map(|phase| {
            decide(
                &a,
                &registration(phase, None),
                History::default(),
                false,
                false,
            )
        });

        // then: the attempt is retired, never minted for again (I19)
        assert_eq!(decided, [Next::Retire(RetireReason::JitLost); 2]);
    }

    #[test]
    fn should_deregister_before_confirming_when_a_retirement_waits_on_a_registered_runner() {
        // given
        let mut a = activating();
        a.jit = Jit::Issued(SecretHandleId::from_u128(1));
        a.retirement_requested = Some(RetireReason::Surplus);
        let key = EventId::from_u128(9);
        let history = History {
            key: Some(key),
            ..History::default()
        };
        let issued = registration(Phase::Issued, Some(7));
        let gone = registration(Phase::Deregistered, Some(7));

        // when
        let first = decide(&a, &issued, history, true, false);
        let after = decide(&a, &gone, history, false, false);

        // then
        assert_eq!(
            first,
            Next::RequestDeregistration(DeregistrationReason::Retirement { retirement: key })
        );
        assert_eq!(after, Next::Confirm);
    }
}
