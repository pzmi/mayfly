//! The reconciler (policy P5, `doc/domain-model.md` §7; plan §9): a thin driver around the pure
//! [`plan_pass`]. A pass reads the read side ([`queries::fleet`]), maps it to the pass's inputs
//! ([`inputs_of`]), plans, and issues each planned command through [`AggregateStore`], where
//! the aggregate that owns it decides it again. It reads no aggregate state and no projection
//! inside a command; commands never read projections, and the query takes the read port only.
//!
//! **When.** At most once per [`ReconcilerConfig::interval`] (a minute) by the control plane's
//! clock, and at once when a host, pool, scale-set or placement stream moved ([`Reconciler::tick`]
//! reads the [`Kicks`] the store fills after each commit), or when an attempt became Prepared
//! ([`kick_prepared`], [`Reconciler::with_prepared`]: it may be granted now, CP-10) or was given
//! its job, or its runner exited (either way it serves no waiting job any more, CP-11), or had a
//! directive refused (its host may have to be held, CP-20), or when a registration consumed its
//! job (CP-12). Any other commit of an attempt or a registration stream starts no pass. A lost kick
//! costs at most the interval: the pass is level-triggered.
//!
//! **P2's driver (CP-10).** `PassCommand::Start` is decided by
//! [`start_attempt`](crate::start::start_attempt) itself, with its own reads of the host and
//! placement streams, its revision retry and its ids, so the pass adds no guard of its own and
//! takes none away: a start repeated over the same host revision is answered by its receipt
//! (pinned by `tests/store/reconciler.rs::should_start_once_when_a_stale_read_plans_the_start_again`),
//! a pin not materialised on the host starts nothing and leaves the lease held for the next pass
//! (`failed` with `not_placed`, never a release or a retry within the pass:
//! `should_start_a_lease_once_its_placement_materialises_when_its_pin_was_not_placed`), and a
//! lease that never starts is released after the start grace (`attempt_never_started`, below).
//! The attempt's stage retry budget is [`ReconcilerConfig::retry_budget`].
//!
//! **Idempotent.** Each command's id is derived from what it is about: a reservation from the
//! revisions the pass read and its ordinal (P5's `hash(input stream versions, ordinal)`) and its
//! intent (host, pool, terms revision), with the attempt id derived from it; a retirement from
//! the attempt, its revision and reason; a release from the attempt and its evidence; a capacity
//! input from its scale set, revision and values; a drain completion from its stream's revision.
//! The intent is part of each id, so a later pass that plans otherwise is never answered
//! `command_id_reused`. A pass repeated over the same revisions is answered by receipts and
//! reserves nothing twice (pinned by
//! `tests/store/reconciler.rs::should_reserve_nothing_twice_when_a_pass_is_repeated_over_the_same_revisions`).
//!
//! **A stopping run (RT-05a, RT-05b).** Terminal mode's graceful stop names this run's host with
//! [`Reconciler::set_stopping`]: every pass is then [`stopping_pass`], which plans that host as
//! draining (nothing reserved, started or granted there, its prepared, granted and listening
//! attempts retired `drain`, a listening one only once GitHub removed its runner (P11), its
//! unstarted reservations released). No drain is recorded on the host's stream, so nothing is left that the next
//! start must undo; the capacity inputs the passes record are re-planned by the next run's
//! passes. Pinned by
//! `tests/store/reconciler.rs::should_retire_and_admit_nothing_on_its_host_when_the_run_stops` and
//! `tests/store/activation/stop.rs`.
//!
//! **A busy answer (CP-12).** A listening runner is asked to retire at most once in
//! [`Settings::busy_retry`] (5 minutes): GitHub answers busy when it runs a job whose start is not
//! read yet, the retirement is withdrawn (I21), and that commit wakes the next pass at once while
//! the run stops. The wait is in the pass's memory; a restart loses it and asks once more. A
//! request the save did not decide, or the attempt refused, starts no wait. Pinned by
//! `tests/store/activation/busy.rs::should_ask_a_busy_runner_once_an_interval_when_the_run_stops_on_a_draining_host`,
//! `should_ask_a_busy_runner_once_an_interval_when_its_host_drains_for_an_hour` and
//! `should_ask_at_every_pass_when_the_attempt_refuses_the_retirement`.
//!
//! **Refusals.** An aggregate's refusal is the answer (P5: a `Host` refusal admits nothing, the
//! reason goes to the report); nothing is retried within a pass, the next pass reads again.
//!
//! **A never-started release is decided at the save, not on the read.** The pass reads the
//! attempts projection, which may be behind the journal or rebuilding, so a lease it sees
//! unstarted may have an `AttemptStarted` already. `ReleaseSlot{attempt_never_started}` is
//! therefore saved with a read of the attempt stream expecting no stream: the unit commits only
//! while the attempt has not started, and an attempt that started since leaves the lease held
//! (`failed` with `conflict`; the next pass reads again). P2's `StartAttempt` reads the host
//! stream the same way, so a release that commits first refuses the start (CP-03F;
//! `formal/scheduling.qnt`'s `staleUnstartedReadKeepsTheSlotTest`; pinned by
//! `tests/store/reconciler.rs::should_keep_the_slot_when_the_attempt_starts_between_the_read_and_the_release`).
//!
//! **A reservation is decided at the save too (CP-11).** A VM starts only for a job classified
//! trusted that no VM serves, so `ReserveSlot` is saved with the host stream expected at the
//! revision the pass read and reads of every other host stream, the pool's stream and its
//! scale-set stream at theirs: a job that left the scale set after the read (it started, or was
//! cancelled), or another reservation, refuses it (`failed` with `conflict`; the write that did
//! so kicks the next pass), so a job is not given two VMs over a stale read
//! (`formal/scheduling.qnt`'s `needsVm`, `reservationsWithinDemand`; pinned by
//! `tests/store/reconciler.rs::should_reserve_nothing_when_the_job_leaves_between_the_read_and_the_reservation`).
//! Another pass's reservation, on the same host or another one, and a change of the pool refuse it
//! the same way (`should_reserve_no_second_vm_when_a_racing_pass_reserved_on_the_same_host`,
//! `should_reserve_no_second_vm_when_a_racing_pass_reserved_on_another_host`,
//! `should_reserve_nothing_when_the_pool_changed_after_the_read`). So once a trip of the breaker
//! commits no reservation does (I27): a pass that read the pool before it is refused, and one that
//! read it after plans none, whatever terms the host still holds (CP-06d; pinned by
//! `should_reserve_nothing_when_the_breaker_tripped_before_the_terms_pass` and
//! `should_reserve_nothing_when_the_breaker_trips_between_the_read_and_the_reservation`).
//! A retirement withdrawn after the read (a busy answer) is not read: the pool may then hold one
//! VM too many, which the surplus rule retires.
//!
//! **So is a surplus retirement (CP-11).** `RequestRetirement{surplus}`, of a listening runner or
//! a prepared VM, is saved with a read of the pool's scale-set stream where the pass knows it: a
//! job classified trusted since refuses it (`failed` with `conflict`), so the runner is there for
//! the job. A conflict leaves the retirement to the next pass, which the write that caused it
//! kicks, and the runner's 5 minutes stay counted ([`not_asked`]). Pinned by
//! `tests/store/activation.rs::should_keep_the_surplus_runner_when_a_job_is_trusted_after_the_read`,
//! `should_retire_the_surplus_runner_at_the_next_pass_when_its_retirement_met_a_conflict` and
//! `tests/store/reconciler.rs::should_keep_a_prepared_vm_when_a_job_is_trusted_after_the_read`
//! (`formal/scheduling.qnt`'s `retireSurplus`, `surplusKeepsNeededRunners`). The pool's other idle
//! runners are not read: one that vanished since may have been the one the job counted on, and the
//! job then gets a new VM. A retirement for a drain or a replaced image depends on no job.
//!
//! **A grant is decided at the save too (P9, CP-09).** `PassCommand::Activate` saves
//! `GrantActivation` on the lease's host with the host stream expected at the revision the pass
//! read and reads of every other host stream, the attempt stream, the pool's stream and its
//! scale-set stream at theirs. The pass's own commits move those revisions forward when they
//! follow them directly; a unit of the pass that appended past a write it had not read leaves
//! that stream unknown, and a later grant conditioned on it is not decided ([`Heads`]). So a
//! pass whose read is older than another pass's grant, on the same host or another one, or
//! older than a job leaving the scale set, grants nothing (`failed` with `conflict`; the next
//! pass reads again): between passes of the reconciler, the number of granted runners and
//! the scale set's trusted jobs a grant was decided on are those at its commit
//! (`formal/scheduling.qnt`'s `canGrant`, `jobLeaves` and `grantsWithinDemand`; pinned by
//! `tests/store/activation.rs::should_grant_no_second_attempt_when_a_racing_pass_read_before_the_first_grant`,
//! `should_grant_no_second_attempt_when_a_racing_pass_on_another_host_read_before_the_first_grant`
//! and `should_grant_nothing_when_a_job_leaves_the_scale_set_before_the_pass_applies_its_capacity`).
//! The read of the pool's stream is what refuses a grant planned before the breaker tripped (I27;
//! pinned by
//! `tests/store/activation.rs::should_grant_nothing_when_the_breaker_trips_between_the_read_and_the_grant`).
//! The pool's granted runners the read showed retiring (not counted) are read too, so a job
//! bound to one since, withdrawing its retirement, refuses the grant (pinned by
//! `tests/store/activation.rs::should_grant_nothing_when_a_retiring_runner_binds_a_job_after_the_read`); any other change
//! of another attempt's stream only makes the read count more runners than there are, which
//! grants less, never more.
//! The grant's id is derived from the attempt alone, so a grant recorded before (a pass that
//! died, or whose `BeginActivation` conflicted) is answered by its receipt, which names its
//! `LeaseActivated` event; then `BeginActivation{grant_ref}` is saved with a read of the host
//! stream at a revision that shows the lease granted. A refused grant (the gate or the pool's
//! terms closed, the lease gone) leaves the attempt Prepared for the next pass. The reconciler
//! is the only grantor: a lease granted under any other id is answered `already_activated`,
//! and its attempt is not activated by the pass (a limitation, CP-09's note).

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use mayfly_control_domain::attempt::{Attempt, AttemptCommand, RetireReason};
use mayfly_control_domain::capacity::Footprint;
use mayfly_control_domain::host::{Host, HostCommand, ReleaseEvidence, ReserveSlot};
use mayfly_control_domain::pool::{Pool, PoolCommand, PoolMode};
use mayfly_control_domain::reconcile::{
    HostReport, HostTerms, HostView, LeaseView, Pass, PassCommand, PassInputs, PassMemory,
    PolicyOf, PoolView, RunnerStage, ScaleSetView, Settings, exact, not_asked, plan_pass,
    stopping_pass,
};
use mayfly_control_domain::scaleset::{ScaleSet, ScaleSetCommand};
use mayfly_control_domain::{Actor, Aggregate, Command, Rejection};
use mayfly_domain::{AttemptId, CommandId, Epoch, EventId, HostId, Millis, PoolName, Resources};
use sha2::{Digest, Sha256};

use crate::delivery::Kicks;
use crate::journal::{Appended, ExpectedRevision, Journal, StreamId, StreamRevision};
use crate::projection::ProjectionStore;
use crate::projection::views::{AttemptRow, SlotRow};
use crate::queries::{self, FleetView, QueryError};
use crate::start::{StartRequest, Started, start_attempt};
use crate::store::{
    AggregateStore, Clock, Committed, Outcome, Rng, SaveError, SaveRequest, StoreNotifier,
    stream_of,
};

/// The event type whose commit makes a pass due at once: an attempt that became Prepared may be
/// granted now (CP-10).
pub const PREPARED: &str = "attempt_prepared";

/// The other one: an attempt given its job. Until then the runner counts as idle though its job has
/// left the waiting ones, so a pass in between plans one VM too few for a job that still waits;
/// this wakes the pass that reads both (CP-11).
pub const JOB_BOUND: &str = "job_bound";

/// And an attempt whose runner exited: one that exited with no job bound was idle until then, and
/// the job it was started for may still wait, so its VM is reserved now, not at the next interval
/// (CP-11). An exit after a job wakes a pass that finds nothing new.
pub const RUNNER_EXITED: &str = "runner_exited";

/// And a registration that consumed its job: when a restart orphaned the attempt's JIT handle, no
/// `job_bound` follows, and this is the only word that the runner serves a waiting job no more
/// (CP-12).
pub const REGISTRATION_CONSUMED: &str = "registration_consumed";

/// And an attempt whose directive the data plane refused: a refusal for want of room holds the host
/// until a newer capacity report, and is read at once, not at the next interval (CP-20). Only a
/// refused clone is paced by that hold: it leaves the host as it was, so no report comes until one
/// is asked for (`crate::holds`). A refused start leaves a VM to delete, the ledger changes, and the
/// report that says so ends the hold; the pool's pace on the host then spaces the tries
/// (`mayfly_control_domain::pace`, CP-30).
pub const DIRECTIVE_REFUSED: &str = "directive_refused";

/// The default stage retry budget of the attempts the reconciler starts: `formal/lifecycle.qnt`'s
/// `BUDGET`, the depth its invariants are checked at.
pub const RETRY_BUDGET: u32 = 2;

/// Kicks `prepared` with every attempt stream `commit` appended an `attempt_prepared`, a
/// `job_bound`, a `runner_exited` or a `directive_refused` to, and every registration stream it
/// appended a `registration_consumed` to, and nothing for any other commit: the reconciler's own
/// wake for a VM that became Prepared, a runner that was given its job or exited, or a refusal
/// ([`Reconciler::with_prepared`]), which the stream kicks do not give, since a pass on every
/// attempt event would pass on every directive's reply. Pinned by
/// `tests/store/reconciler.rs::should_pass_at_once_when_an_attempt_becomes_prepared_and_not_on_its_other_events`,
/// `should_pass_at_once_when_a_runner_is_given_its_job_or_exits` and
/// `should_pass_at_once_when_a_directive_is_refused`.
pub fn kick_prepared(prepared: &Kicks, commit: &Committed) {
    let wakes = |kind: &str| {
        [
            PREPARED,
            JOB_BOUND,
            RUNNER_EXITED,
            DIRECTIVE_REFUSED,
            REGISTRATION_CONSUMED,
        ]
        .contains(&kind)
    };
    if !commit.kinds.iter().any(|k| wakes(&k.event_type)) {
        return;
    }
    for appended in &commit.appended.streams {
        let stream = appended.stream.as_str();
        if stream.starts_with("attempt-") || stream.starts_with("registration-") {
            prepared.kick(&appended.stream);
        }
    }
}

/// The `placements` phase code of a placement clones may be made from.
const MATERIALISED: &str = "materialised";

/// The reconciler's name: the actor of its commands.
pub const RECONCILER: &str = "reconciler";

const ID_DOMAIN: &[u8] = b"mayfly-reconciler-v1\n";

/// The reconciler's configuration.
#[derive(Debug, Clone)]
pub struct ReconcilerConfig {
    /// The pass's timing.
    pub settings: Settings,
    /// The most time between two passes without a kick (P5: at most once a minute).
    pub interval: Millis,
    /// The run epoch its commands are issued under.
    pub run_epoch: Epoch,
    /// The stage retry budget of every attempt it starts (P2): [`RETRY_BUDGET`]. Not per pool
    /// yet: a pool's configuration carries none (CP-10's note).
    pub retry_budget: u32,
    /// Each pool's capacity policy (the composition root maps `capacity_policy` through
    /// `mayfly_composition::config::plan_policy`); a pool not listed is `exact`.
    pub policies: BTreeMap<PoolName, PolicyOf>,
    /// The pure pass: [`plan_pass`]. A test substitutes a broken variant to prove that the
    /// simulation's checks catch it (`mayfly_testkit::fleet`'s negative control); nothing else
    /// sets it.
    pub plan: fn(&PassInputs) -> Pass,
}

impl ReconcilerConfig {
    /// The default timing and a one-minute interval under `run_epoch`, every pool `exact`.
    #[must_use]
    pub fn new(run_epoch: Epoch) -> Self {
        Self {
            settings: Settings::default(),
            interval: Millis::new(60_000),
            run_epoch,
            retry_budget: RETRY_BUDGET,
            policies: BTreeMap::new(),
            plan: plan_pass,
        }
    }
}

/// Why a pass did not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileError {
    /// The read side could not be read.
    Query(QueryError),
}

impl std::fmt::Display for ReconcileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Query(e) => write!(f, "reconciler pass not run: {e}"),
        }
    }
}

impl std::error::Error for ReconcileError {}

/// What one pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassReport {
    /// The plan.
    pub pass: Pass,
    /// Commands accepted (also from a receipt).
    pub accepted: Vec<PassCommand>,
    /// Commands refused, with the refusal's code.
    pub refused: Vec<(PassCommand, &'static str)>,
    /// Commands not decided now (a conflict, a store fault, a command id reused under another
    /// intent): the next pass plans again.
    pub failed: Vec<(PassCommand, &'static str)>,
}

#[derive(Debug, Default)]
struct Timing {
    last_pass: Option<Millis>,
    memory: PassMemory,
    safe_mode: bool,
    closed: bool,
    stopping: Option<HostId>,
}

/// The reconciler over an [`AggregateStore`] and the [`ProjectionStore`] it reads.
pub struct Reconciler<'s, J, C, R, N, P> {
    store: &'s AggregateStore<J, C, R, N>,
    projections: &'s P,
    config: ReconcilerConfig,
    kicks: Kicks,
    prepared: Option<Kicks>,
    timing: Mutex<Timing>,
}

impl<J, C, R, N, P> std::fmt::Debug for Reconciler<'_, J, C, R, N, P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reconciler")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl<'s, J: Journal, C: Clock, R: Rng, N: StoreNotifier, P: ProjectionStore>
    Reconciler<'s, J, C, R, N, P>
{
    /// A reconciler over `store`, reading `projections`, woken by `kicks` (the composition root
    /// makes them one of the store's notifiers).
    pub fn new(
        store: &'s AggregateStore<J, C, R, N>,
        projections: &'s P,
        config: ReconcilerConfig,
        kicks: Kicks,
    ) -> Self {
        Self {
            store,
            projections,
            config,
            kicks,
            prepared: None,
            timing: Mutex::new(Timing::default()),
        }
    }

    /// Also passes at once when `prepared` was kicked: the composition root feeds it with
    /// [`kick_prepared`] from the store's notifier, so a VM that became Prepared is granted, and a
    /// runner given its job or gone stops counting as idle, and a host that refused is held,
    /// without waiting for the interval (CP-10, CP-11, CP-20).
    #[must_use]
    pub fn with_prepared(mut self, prepared: Kicks) -> Self {
        self.prepared = Some(prepared);
        self
    }

    fn lock(&self) -> MutexGuard<'_, Timing> {
        self.timing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Enters or leaves safe mode: a pass then plans `ApplyCapacity{SafeMode}` only (I29).
    pub fn set_safe_mode(&self, safe_mode: bool) {
        self.lock().safe_mode = safe_mode;
    }

    /// Closes admission for a reason of this process's own, writing nothing
    /// ([`PassInputs::closed`]): a pass reserves, starts, grants and activates nothing, and every
    /// scale set is told 0 without a change of its mode. It lifts no other closing. Pinned by
    /// `tests/store/reconciler.rs::should_reserve_and_advertise_nothing_when_admission_is_held_closed`
    /// and `should_advertise_no_prepared_vm_when_the_closing_is_not_yet_lifted` beside it.
    pub fn set_closed(&self, closed: bool) {
        self.lock().closed = closed;
    }

    /// Whether the last pass held `host` after a refusal, until a newer capacity report (CP-03F).
    /// Pinned by
    /// `tests/store/reconciler.rs::should_say_a_host_is_held_until_a_newer_report_when_it_refused`.
    #[must_use]
    pub fn holds(&self, host: &HostId) -> bool {
        self.lock().memory.held.contains_key(host)
    }

    /// Plans `host` as draining from the next pass on, without a drain on its stream: terminal
    /// mode's graceful stop of this run (RT-05a); `None` plans every host as its stream says.
    pub fn set_stopping(&self, host: Option<HostId>) {
        self.lock().stopping = host;
    }

    /// When the timer next makes a pass due: at once before the first pass, else one interval
    /// after the last, or as soon as a pool held back on a host may be tried there again (CP-30).
    /// Pinned by
    /// `tests/store/reconciler.rs::should_try_a_pool_ever_less_often_when_its_host_refuses_every_try`.
    #[must_use]
    pub fn next_due(&self) -> Millis {
        let timing = self.lock();
        timing.last_pass.map_or(Millis::new(0), |last| {
            let interval = Millis::new(last.get().saturating_add(self.config.interval.get()));
            let paces = timing.memory.paces.values();
            let freed = paces.map(|p| p.until).filter(|until| *until > last).min();
            freed.map_or(interval, |freed| freed.min(interval))
        })
    }

    /// Runs a pass when one is due: a host, pool, scale-set or placement stream (a base
    /// materialised or evicted admits or closes a pool on its host, CP-07) was kicked since the last
    /// look, an attempt became Prepared ([`Reconciler::with_prepared`]), or the interval passed by
    /// the clock. `None` when nothing was due. Pinned by
    /// `tests/store/reconciler.rs::should_pass_at_most_once_an_interval_when_no_relevant_stream_is_kicked`
    /// and `should_pass_at_once_when_an_attempt_becomes_prepared_and_not_on_its_other_events`.
    ///
    /// # Errors
    /// [`ReconcileError`] when the read side cannot be read.
    pub async fn tick(&self) -> Result<Option<PassReport>, ReconcileError> {
        let kicked = self.kicks.take().iter().any(|stream| {
            let s = stream.as_str();
            s.starts_with("host-")
                || s.starts_with("pool-")
                || s.starts_with("scaleset-")
                || s.starts_with("placement-")
        });
        let prepared = self
            .prepared
            .as_ref()
            .is_some_and(|kicks| !kicks.take().is_empty());
        if !kicked && !prepared && self.store.clock().now() < self.next_due() {
            return Ok(None);
        }
        self.run_pass().await.map(Some)
    }

    /// Reads, plans and issues one pass now.
    ///
    /// # Errors
    /// [`ReconcileError`] when the read side cannot be read; nothing is issued then.
    pub async fn run_pass(&self) -> Result<PassReport, ReconcileError> {
        let now = self.store.clock().now();
        let view = queries::fleet(self.projections)
            .await
            .map_err(ReconcileError::Query)?;
        let (memory, safe_mode, closed, stopping) = {
            let timing = self.lock();
            (
                timing.memory.clone(),
                timing.safe_mode,
                timing.closed,
                timing.stopping.clone(),
            )
        };
        let mut inputs = inputs_of(
            &view,
            &self.config.policies,
            now,
            self.config.settings,
            safe_mode,
            memory,
        );
        inputs.closed = closed;
        let pass = match &stopping {
            Some(host) => stopping_pass(self.config.plan, &inputs, host),
            None => (self.config.plan)(&inputs),
        };
        let digest = versions_digest(&view);
        let mut report = PassReport {
            pass: pass.clone(),
            accepted: Vec::new(),
            refused: Vec::new(),
            failed: Vec::new(),
        };
        let mut ordinal: u32 = 0;
        let mut heads = Heads::of(&view);
        for command in &pass.commands {
            let answer = self
                .issue(command, &view, digest, &mut ordinal, &mut heads)
                .await;
            match answer {
                Answer::Accepted => report.accepted.push(command.clone()),
                Answer::Refused(code) => report.refused.push((command.clone(), code)),
                Answer::Failed(code) => report.failed.push((command.clone(), code)),
            }
        }
        let mut memory = pass.memory;
        for (command, _) in report.failed.iter().chain(&report.refused) {
            if let PassCommand::Retire { attempt_id, .. } = command {
                not_asked(&mut memory, &inputs.memory, *attempt_id);
            }
        }
        let mut timing = self.lock();
        timing.memory = memory;
        timing.last_pass = Some(now);
        Ok(report)
    }

    async fn issue(
        &self,
        command: &PassCommand,
        view: &FleetView,
        digest: [u8; 32],
        ordinal: &mut u32,
        heads: &mut Heads,
    ) -> Answer {
        let answer = self.decide(command, view, digest, ordinal, heads).await;
        if let Some(appended) = &answer.appended {
            heads.advance(appended);
        }
        answer.code
    }

    async fn decide(
        &self,
        command: &PassCommand,
        view: &FleetView,
        digest: [u8; 32],
        ordinal: &mut u32,
        heads: &Heads,
    ) -> Saved {
        match command {
            PassCommand::ApplyCapacity { pool, capacity } => {
                let mode = format!("{:?}", capacity.mode);
                let id = derive(
                    b"capacity\n",
                    &[
                        pool.as_str().as_bytes(),
                        &capacity.revision.to_be_bytes(),
                        &capacity.deliverable.to_be_bytes(),
                        &capacity.reported_max.to_be_bytes(),
                        mode.as_bytes(),
                    ],
                );
                self.save::<ScaleSet>(pool.as_str(), id, ScaleSetCommand::ApplyCapacity(*capacity))
                    .await
            }
            PassCommand::ReserveSlot {
                host_id,
                pool,
                os,
                resources,
                terms_revision,
            } => {
                let id = derive(
                    b"reserve\n",
                    &[
                        &digest,
                        &ordinal.to_be_bytes(),
                        host_id.as_str().as_bytes(),
                        pool.as_str().as_bytes(),
                        &terms_revision.to_be_bytes(),
                    ],
                );
                *ordinal = ordinal.saturating_add(1);
                let body = HostCommand::ReserveSlot(ReserveSlot {
                    attempt_id: attempt_of(id),
                    pool: pool.clone(),
                    os: *os,
                    resources: *resources,
                    terms_revision: *terms_revision,
                });
                self.reserve(host_id, pool, id, body, heads).await
            }
            PassCommand::Start {
                host_id,
                attempt_id,
            } => self.start(host_id, *attempt_id).await,
            PassCommand::Activate {
                host_id,
                attempt_id,
            } => self.activate(host_id, *attempt_id, view, heads).await,
            PassCommand::Retire { attempt_id, reason } => {
                let revision = view.attempts.get(attempt_id).map_or(0, |a| a.revision);
                let why = format!("{reason:?}");
                let id = derive(
                    b"retire\n",
                    &[
                        &attempt_id.as_u128().to_be_bytes(),
                        &revision.to_be_bytes(),
                        why.as_bytes(),
                    ],
                );
                let body = AttemptCommand::RequestRetirement { reason: *reason };
                if *reason == RetireReason::Surplus {
                    self.retire_surplus(*attempt_id, id, body, view, heads)
                        .await
                } else {
                    self.save::<Attempt>(&attempt_id.to_string(), id, body)
                        .await
                }
            }
            PassCommand::ReleaseSlot {
                host_id,
                attempt_id,
                evidence,
            } => {
                let why = format!("{evidence:?}");
                let id = derive(
                    b"release\n",
                    &[&attempt_id.as_u128().to_be_bytes(), why.as_bytes()],
                );
                let body = HostCommand::ReleaseSlot {
                    attempt_id: *attempt_id,
                    evidence: *evidence,
                };
                match evidence {
                    ReleaseEvidence::AttemptNeverStarted => {
                        self.release_unstarted(host_id.as_str(), id, *attempt_id, body)
                            .await
                    }
                    ReleaseEvidence::VmDeleted | ReleaseEvidence::AttemptLost => {
                        self.save::<Host>(host_id.as_str(), id, body).await
                    }
                }
            }
            PassCommand::CompleteHostDrain { host_id } => {
                let revision = view
                    .hosts
                    .get(&format!("host-{host_id}"))
                    .map_or(0, |h| h.revision);
                let id = derive(
                    b"host-drain\n",
                    &[host_id.as_str().as_bytes(), &revision.to_be_bytes()],
                );
                self.save::<Host>(host_id.as_str(), id, HostCommand::CompleteHostDrain)
                    .await
            }
            PassCommand::CompletePoolDrain { pool } => {
                let revision = view
                    .pools
                    .get(&format!("pool-{pool}"))
                    .map_or(0, |p| p.revision);
                let id = derive(
                    b"pool-drain\n",
                    &[pool.as_str().as_bytes(), &revision.to_be_bytes()],
                );
                self.save::<Pool>(pool.as_str(), id, PoolCommand::CompletePoolDrain)
                    .await
            }
        }
    }

    fn command<B>(&self, id: CommandId, body: B) -> Command<B> {
        Command::new(
            id,
            self.store.clock().now(),
            self.config.run_epoch,
            Actor::Automation { policy: RECONCILER },
            body,
        )
    }

    async fn save<A: Aggregate>(&self, instance: &str, id: CommandId, body: A::Body) -> Saved
    where
        A::Body: Clone,
    {
        let request = SaveRequest::new(instance, self.command(id, body));
        saved_of(self.store.execute::<A>(request).await)
    }

    /// P2 through [`start_attempt`], its guards, retry and ids unchanged (see the module docs).
    async fn start(&self, host_id: &HostId, attempt_id: AttemptId) -> Saved {
        let request = StartRequest {
            host: host_id.clone(),
            attempt: attempt_id,
            retry_budget: self.config.retry_budget,
            run_epoch: self.config.run_epoch,
        };
        match start_attempt(self.store, &request).await {
            Ok(Started::Started { appended, replayed }) => Saved {
                code: Answer::Accepted,
                appended: (!replayed).then_some(appended),
            },
            Ok(Started::Refused(rejection)) => Saved {
                code: Answer::Refused(rejection.code()),
                appended: None,
            },
            // the host holds no lease for it any more: a definite no
            Ok(Started::NoLease) => Saved {
                code: Answer::Refused("no_lease"),
                appended: None,
            },
            // nothing to start from yet: the lease waits for a pin or a placement kick
            Ok(Started::NoImage) => Saved::failed("no_image"),
            Ok(Started::NotPlaced) => Saved::failed("not_placed"),
            Err(error) => failed_of(&error),
        }
    }

    /// `ReserveSlot`, saved once with the host stream expected where the pass read it and reads of
    /// every other host stream, the pool's stream and its scale set's at theirs (see the module
    /// docs).
    async fn reserve(
        &self,
        host_id: &HostId,
        pool: &PoolName,
        id: CommandId,
        body: HostCommand,
        heads: &Heads,
    ) -> Saved {
        let (Ok(host_stream), Ok(scale_set_stream), Ok(pool_stream)) = (
            stream_of::<Host>(host_id.as_str()),
            stream_of::<ScaleSet>(pool.as_str()),
            stream_of::<Pool>(pool.as_str()),
        ) else {
            return Saved::failed("save_failed");
        };
        let reads = heads.reads(&host_stream, [&scale_set_stream, &pool_stream]);
        let (Some(own), Some(reads)) = (heads.expected(&host_stream), reads) else {
            return Saved::failed("conflict");
        };
        let mut request =
            SaveRequest::new(host_id.as_str(), self.command(id, body)).with_expected(own);
        for (stream, expected) in reads {
            request = request.with_read(stream, expected);
        }
        saved_of(self.store.save::<Host>(request).await)
    }

    /// `RequestRetirement{surplus}`, saved once with a read of the pool's scale-set stream where
    /// the pass knows it (see the module docs).
    async fn retire_surplus(
        &self,
        attempt_id: AttemptId,
        id: CommandId,
        body: AttemptCommand,
        view: &FleetView,
        heads: &Heads,
    ) -> Saved {
        let Some(row) = view.attempts.get(&attempt_id) else {
            return Saved::failed("save_failed");
        };
        let Ok(scale_set_stream) = stream_of::<ScaleSet>(row.pool.as_str()) else {
            return Saved::failed("save_failed");
        };
        let Some(expected) = heads.expected(&scale_set_stream) else {
            return Saved::failed("conflict");
        };
        let request = SaveRequest::new(attempt_id.to_string(), self.command(id, body))
            .with_read(scale_set_stream, expected);
        saved_of(self.store.save::<Attempt>(request).await)
    }

    /// P9: `GrantActivation` with the reads of what the pass read, then `BeginActivation` with
    /// the grant's event (see the module docs). Each half is saved once; a conflict leaves the
    /// rest to the next pass.
    async fn activate(
        &self,
        host_id: &HostId,
        attempt_id: AttemptId,
        view: &FleetView,
        heads: &Heads,
    ) -> Saved {
        let Some(row) = view.attempts.get(&attempt_id) else {
            return Saved::failed("save_failed");
        };
        let (Ok(host_stream), Ok(attempt_stream), Ok(scale_set_stream), Ok(pool_stream)) = (
            stream_of::<Host>(host_id.as_str()),
            stream_of::<Attempt>(&attempt_id.to_string()),
            stream_of::<ScaleSet>(row.pool.as_str()),
            stream_of::<Pool>(row.pool.as_str()),
        ) else {
            return Saved::failed("save_failed");
        };
        // a stream this pass appended to after a write it did not read is no longer known: the
        // grant is not decided now (the next pass reads again)
        // the pool's granted runners the read showed retiring are not counted; a job bound to
        // one since (its retirement withdrawn) makes it count again, so their streams are read
        // too (usually none)
        let retiring: Vec<StreamId> = view
            .leases
            .values()
            .flatten()
            .filter(|slot| slot.pool == row.pool && slot.phase == "activated")
            .filter(|slot| {
                slot.attempt_id != attempt_id
                    && view
                        .attempts
                        .get(&slot.attempt_id)
                        .is_some_and(|a| a.retirement_requested.is_some())
            })
            .filter_map(|slot| stream_of::<Attempt>(&slot.attempt_id.to_string()).ok())
            .collect();
        let reads = heads.reads(
            &host_stream,
            [&attempt_stream, &scale_set_stream, &pool_stream]
                .into_iter()
                .chain(&retiring),
        );
        let (Some(own), Some(reads)) = (heads.expected(&host_stream), reads) else {
            return Saved::failed("conflict");
        };
        let mut grant = SaveRequest::new(
            host_id.as_str(),
            self.command(
                grant_command_id(attempt_id),
                HostCommand::GrantActivation { attempt_id },
            ),
        )
        .with_expected(own);
        for (stream, expected) in reads {
            grant = grant.with_read(stream, expected);
        }
        let granted = self.store.save::<Host>(grant).await;
        let (grant_ref, at, mut appended) = match granted {
            Ok(Outcome::Accepted { appended, replayed }) => {
                let Some(event) = appended
                    .streams
                    .iter()
                    .find(|s| s.stream == host_stream)
                    .and_then(|s| s.event_ids.first().copied().zip(Some(s.last)))
                else {
                    return Saved::failed("save_failed");
                };
                // the begin reads the host stream where it shows the lease granted: this grant's
                // own revision when it committed now; when its receipt answered (a grant an
                // earlier pass recorded), the revision this pass knows the host stream at,
                // which already showed it (`RunnerStage::Granted`)
                let at = if replayed {
                    own
                } else {
                    ExpectedRevision::Exactly(event.1)
                };
                (event.0, at, (!replayed).then_some(appended))
            }
            other => return saved_of(other),
        };
        let begin = SaveRequest::new(
            attempt_id.to_string(),
            self.command(
                begin_command_id(attempt_id, grant_ref),
                AttemptCommand::BeginActivation { grant_ref },
            ),
        )
        .with_read(host_stream, at);
        let begun = saved_of(self.store.save::<Attempt>(begin).await);
        if let Some(more) = begun.appended {
            let streams = appended.get_or_insert_with(Appended::default);
            streams.streams.extend(more.streams);
        }
        Saved {
            code: begun.code,
            appended,
        }
    }

    /// `ReleaseSlot{attempt_never_started}` with a read of the attempt stream expecting no
    /// stream, saved once: a started attempt (or any write to the host stream in between) fails
    /// the unit, and the next pass reads again. Never retried here: a retry would re-check the
    /// same expectation (see the module docs).
    async fn release_unstarted(
        &self,
        host: &str,
        id: CommandId,
        attempt_id: AttemptId,
        body: HostCommand,
    ) -> Saved {
        let Ok(attempt_stream) = stream_of::<Attempt>(&attempt_id.to_string()) else {
            return Saved::failed("save_failed");
        };
        let request = SaveRequest::new(host, self.command(id, body))
            .with_read(attempt_stream, ExpectedRevision::NoStream);
        saved_of(self.store.save::<Host>(request).await)
    }
}

enum Answer {
    Accepted,
    Refused(&'static str),
    Failed(&'static str),
}

/// A command's answer and, when this call committed it, what it appended.
struct Saved {
    code: Answer,
    appended: Option<Appended>,
}

impl Saved {
    const fn failed(code: &'static str) -> Self {
        Self {
            code: Answer::Failed(code),
            appended: None,
        }
    }
}

fn saved_of<R: Rejection>(saved: Result<Outcome<R>, SaveError>) -> Saved {
    match saved {
        Ok(Outcome::Accepted { appended, replayed }) => Saved {
            code: Answer::Accepted,
            appended: (!replayed).then_some(appended),
        },
        Ok(Outcome::Refused { rejection, .. }) => Saved {
            code: Answer::Refused(rejection.code()),
            appended: None,
        },
        Err(error) => failed_of(&error),
    }
}

/// A save that did not decide: the next pass plans again.
fn failed_of(error: &SaveError) -> Saved {
    match error {
        SaveError::CommandIdReused { .. } => Saved::failed("command_id_reused"),
        e if e.is_retryable() => Saved::failed("conflict"),
        _ => Saved::failed("save_failed"),
    }
}

/// The revision of every stream a grant is conditioned on: the hosts, pools, attempts and
/// scale sets as the pass read them (`Some`), moved forward by each unit the pass itself
/// commits right after it, so a pass's own reservations and grants never refuse its later
/// grants while anything else's write does. A unit of the pass that appended after a write the
/// pass did not read (its commands are decided on the stream as it is, `execute` retrying a
/// conflict) leaves the stream unknown (`None`): a later grant conditioned on it is not
/// decided. Pinned by
/// `tests/store/activation.rs::should_grant_nothing_when_a_job_leaves_the_scale_set_before_the_pass_applies_its_capacity`.
#[derive(Debug)]
struct Heads(BTreeMap<StreamId, Option<u64>>);

impl Heads {
    fn of(view: &FleetView) -> Self {
        let mut heads = BTreeMap::new();
        let mut put = |stream: Result<StreamId, _>, revision: u64| {
            if let Ok(stream) = stream {
                heads.insert(stream, Some(revision));
            }
        };
        for (key, row) in &view.hosts {
            put(StreamId::new(key), row.revision);
        }
        for (key, row) in &view.pools {
            put(StreamId::new(key), row.revision);
        }
        for (key, row) in &view.scale_sets {
            put(StreamId::new(key), row.revision);
        }
        for (id, row) in &view.attempts {
            put(stream_of::<Attempt>(&id.to_string()), row.revision);
        }
        Self(heads)
    }

    /// The revision `stream` is known at (no stream when the pass saw none), or `None` once a
    /// unit of the pass appended to it past a write the pass did not read.
    fn expected(&self, stream: &StreamId) -> Option<ExpectedRevision> {
        match self.0.get(stream) {
            None => Some(ExpectedRevision::NoStream),
            Some(Some(r)) => Some(ExpectedRevision::Exactly(StreamRevision::new(*r))),
            Some(None) => None,
        }
    }

    /// The expected revision of each of `streams` and of every host stream but `own`, or `None`
    /// when one of them is not known any more.
    fn reads<'a>(
        &'a self,
        own: &StreamId,
        streams: impl IntoIterator<Item = &'a StreamId>,
    ) -> Option<Vec<(StreamId, ExpectedRevision)>> {
        let hosts = self
            .0
            .keys()
            .filter(|s| s.as_str().starts_with("host-") && *s != own);
        streams
            .into_iter()
            .chain(hosts)
            .map(|s| self.expected(s).map(|e| (s.clone(), e)))
            .collect()
    }

    /// Moves every stream a unit of this pass appended to its new head when the unit's first
    /// event follows the head it was known at; otherwise something else wrote in between, and
    /// the stream is unknown for the rest of the pass.
    fn advance(&mut self, appended: &Appended) {
        for stream in &appended.streams {
            let follows = match self.0.get(&stream.stream) {
                None => stream.first.get() == 0,
                Some(Some(head)) => stream.first.get() == head.saturating_add(1),
                Some(None) => false,
            };
            self.0
                .insert(stream.stream.clone(), follows.then(|| stream.last.get()));
        }
    }
}

/// The id of the reconciler's `GrantActivation` for `attempt`: one per attempt, since a lease
/// is granted once, so a grant repeated by a later pass is answered by its receipt, which names
/// the `LeaseActivated` its `BeginActivation` refers to. Pinned by
/// `tests/store/activation.rs::should_activate_a_granted_attempt_when_its_activation_was_lost`.
#[must_use]
pub fn grant_command_id(attempt: AttemptId) -> CommandId {
    derive(b"grant\n", &[&attempt.as_u128().to_be_bytes()])
}

/// The id of the reconciler's `BeginActivation` of `attempt` under the grant `grant_ref`.
#[must_use]
pub fn begin_command_id(attempt: AttemptId, grant_ref: EventId) -> CommandId {
    derive(
        b"begin\n",
        &[
            &attempt.as_u128().to_be_bytes(),
            &grant_ref.as_u128().to_be_bytes(),
        ],
    )
}

fn derive(tag: &[u8], parts: &[&[u8]]) -> CommandId {
    let mut hasher = Sha256::new();
    hasher.update(ID_DOMAIN);
    hasher.update(tag);
    for part in parts {
        hasher.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_be_bytes());
        hasher.update(part);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    let mut head = [0_u8; 16];
    head.copy_from_slice(&digest[..16]);
    CommandId::from_u128(u128::from_be_bytes(head))
}

/// The attempt a reservation's command mints: one per command id, so a repeated reservation
/// names the same attempt (P2 starts its stream with it).
#[must_use]
pub fn attempt_of(command_id: CommandId) -> AttemptId {
    let mut hasher = Sha256::new();
    hasher.update(ID_DOMAIN);
    hasher.update(b"attempt\n");
    hasher.update(command_id.as_u128().to_be_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    let mut head = [0_u8; 16];
    head.copy_from_slice(&digest[..16]);
    AttemptId::from_u128(u128::from_be_bytes(head))
}

/// A digest of every row revision the pass read: the "input stream versions" of P5's key.
fn versions_digest(view: &FleetView) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(ID_DOMAIN);
    hasher.update(b"versions\n");
    let mut put = |tag: &[u8], key: &str, revision: u64| {
        hasher.update(tag);
        hasher.update(u64::try_from(key.len()).unwrap_or(u64::MAX).to_be_bytes());
        hasher.update(key.as_bytes());
        hasher.update(revision.to_be_bytes());
    };
    for (key, row) in &view.hosts {
        put(b"h", key, row.revision);
    }
    for (key, row) in &view.pools {
        put(b"p", key, row.revision);
    }
    for (key, row) in &view.scale_sets {
        put(b"s", key, row.revision);
    }
    for (id, row) in &view.attempts {
        put(b"a", &id.to_string(), row.revision);
    }
    // a placement admits a pool on a host (CP-07): a pass it changed plans under new ids
    for (key, row) in &view.placements {
        put(b"m", key, row.revision);
    }
    hasher.finalize().into()
}

/// The pool mode a `pools` row's code names; an unknown code (a newer build's) admits nothing.
fn pool_mode(code: &str) -> PoolMode {
    match code {
        "active" => PoolMode::Active,
        "paused" => PoolMode::Paused,
        "draining" => PoolMode::Draining,
        "drained" => PoolMode::Drained,
        "decommissioned" => PoolMode::Decommissioned,
        _ => PoolMode::Unconfigured,
    }
}

/// The stage of a lease's attempt; an unknown phase code (a newer build's) is `Ending`: counted
/// as no runner, never retired, never released. A lease the host shows granted is a runner from
/// the grant on (CP-09): its prepared attempt is `Granted` (its `BeginActivation` not recorded
/// yet), and one backing off from its activation is `Activating`, never a VM on its way to
/// Prepared, so the pass grants no other attempt for the job it serves. A runner whose
/// registration consumed a job (`has_job`) is busy although its attempt has not bound it: the
/// launch is not journaled yet, or a restart orphaned the handle and the attempt never will
/// (CP-12). Pinned by
/// `tests/store/activation/busy.rs::should_start_a_runner_for_a_waiting_job_when_an_orphaned_runner_is_busy_with_another`
/// and, phase by phase, `tests::should_count_a_runner_as_busy_when_its_registration_shows_its_job`.
fn stage_of(attempt: Option<&AttemptRow>, slot: &SlotRow, has_job: bool) -> RunnerStage {
    let Some(row) = attempt else {
        return RunnerStage::NotStarted;
    };
    let granted = slot.phase == "activated";
    match row.phase.as_str() {
        "activating" | "listening" if has_job => RunnerStage::Busy,
        "backoff" if granted && has_job => RunnerStage::Busy,
        "reserved" | "cloning" | "booting" | "verifying" | "backoff" if granted => {
            RunnerStage::Activating
        }
        "reserved" | "cloning" | "booting" | "verifying" | "backoff" => RunnerStage::Preparing,
        "prepared" if granted => RunnerStage::Granted,
        "prepared" => RunnerStage::Prepared,
        "activating" => RunnerStage::Activating,
        "listening" => RunnerStage::Listening,
        "busy" => RunnerStage::Busy,
        "quarantined" => RunnerStage::Quarantined,
        "deleted" | "lost" | "closed" => row.vm_gone.map_or(RunnerStage::Ending, RunnerStage::Gone),
        _ => RunnerStage::Ending,
    }
}

/// Whether the attempt waits for the answer to a directive that no listing gives (CP-17): a
/// verification or a launch, its outcome unknown. That of a clone, a start, a stop or a delete the
/// next listing settles; an export of diagnostics comes after the runner. Pinned by
/// `tests::should_be_unanswered_only_when_no_listing_answers_the_unknown_directive`.
fn unanswered(row: &AttemptRow) -> bool {
    row.pending_unknown
        && matches!(
            row.pending.as_deref(),
            Some("verify_guest" | "launch_runner")
        )
}

/// Whether that directive is its launch: GitHub's answer to the removal of its runner then frees the
/// slot (CP-17), as nothing does for a verification yet. Pinned by
/// `tests::should_be_unanswered_only_when_no_listing_answers_the_unknown_directive`.
fn launch_unanswered(row: &AttemptRow) -> bool {
    row.pending_unknown && row.pending.as_deref() == Some("launch_runner")
}

/// What a lease counts against capacity, as `Host` counts it (`Lease::holds`): a VM's slot,
/// macOS-guest slot and resources, and only its disk once it is a stopped quarantined lease.
pub(crate) fn holds_of(slot: &SlotRow) -> Footprint {
    let vm = Footprint::vm(slot.os, slot.resources);
    if slot.phase == "quarantined" && slot.holds.as_deref() == Some("disk_and_slot") {
        Footprint {
            resources: Resources::new(0, slot.resources.disk_bytes),
            ..vm
        }
    } else {
        vm
    }
}

/// The pass's inputs from the read side: hosts with their leases joined to their attempts,
/// configured pools with their policy and scale set. Pure. Pinned by
/// `tests/store/reconciler.rs::should_reserve_for_trusted_jobs_when_a_pass_reads_the_fleet`.
#[must_use]
pub fn inputs_of(
    view: &FleetView,
    policies: &BTreeMap<PoolName, PolicyOf>,
    now: Millis,
    settings: Settings,
    safe_mode: bool,
    memory: PassMemory,
) -> PassInputs {
    let hosts = view
        .hosts
        .iter()
        .filter_map(|(key, row)| {
            let host_id: HostId = key.strip_prefix("host-")?.parse().ok()?;
            let leases = view
                .leases
                .get(key)
                .map(|slots| {
                    slots
                        .iter()
                        .map(|slot| {
                            let attempt = view.attempts.get(&slot.attempt_id);
                            LeaseView {
                                attempt_id: slot.attempt_id,
                                pool: slot.pool.clone(),
                                holds: holds_of(slot),
                                quarantined: slot.phase == "quarantined",
                                stage: stage_of(
                                    attempt,
                                    slot,
                                    view.given_a_job.contains(&slot.attempt_id),
                                ),
                                image: attempt.map(|a| a.image_digest.clone()),
                                refusal: attempt.and_then(|a| a.capacity_refused_at),
                                launch_refusal: attempt.and_then(|a| a.launch_refused_at),
                                unanswered: attempt.is_some_and(unanswered),
                                launch_unanswered: attempt.is_some_and(launch_unanswered),
                                waits_for_folder: attempt.is_some_and(|a| a.home_unseen.is_some()),
                                takes_retirement: attempt.is_some_and(|a| a.takes_retirement),
                                retiring: attempt.is_some_and(|a| a.retirement_requested.is_some()),
                                prepared_at: attempt.and_then(|a| a.prepared_at),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            let placed = view
                .placements
                .values()
                .filter(|p| p.host_id == host_id && p.phase == MATERIALISED)
                .map(|p| (p.digest.clone(), p.disk_bytes))
                .collect();
            Some(HostView {
                host_id,
                report: row
                    .report_id
                    .zip(row.report)
                    .map(|(report_id, capacity)| HostReport {
                        epoch: row.report_epoch.unwrap_or(Epoch::new(0)),
                        report_id,
                        capacity,
                    }),
                reserves: row.reserves,
                admission_open: row.admission_open,
                draining: row.drain == "draining",
                terms: row
                    .terms
                    .iter()
                    .map(|t| {
                        (
                            t.pool.clone(),
                            HostTerms {
                                revision: t.revision,
                                open: t.open,
                                max_running: t.max_running,
                            },
                        )
                    })
                    .collect(),
                placed,
                leases,
            })
        })
        .collect();
    let pools = view
        .pools
        .iter()
        .filter_map(|(key, row)| {
            let pool: PoolName = key.strip_prefix("pool-")?.parse().ok()?;
            let scale_set = view
                .scale_sets
                .get(&format!("scaleset-{pool}"))
                .filter(|s| s.pool.is_some())
                .map(|s| ScaleSetView {
                    assigned: s.assigned,
                    capacity: s.capacity,
                    waiting: s.waiting,
                    active: s.active,
                });
            Some(PoolView {
                os: row.os?,
                vm: row.vm_resources?,
                min_prepared: row.min_prepared?,
                mode: pool_mode(&row.mode),
                tripped: row
                    .image_pin
                    .as_ref()
                    .is_some_and(|pin| row.tripped.iter().any(|b| b.digest == *pin)),
                image_pin: row.image_pin.clone(),
                policy: policies.get(&pool).copied().unwrap_or(exact),
                scale_set,
                pool,
            })
        })
        .collect();
    PassInputs {
        now,
        settings,
        safe_mode,
        closed: false,
        hosts,
        pools,
        memory,
    }
}

#[cfg(test)]
mod tests {
    use mayfly_control_domain::attempt::GuestOs;
    use mayfly_domain::{Generation, HostId, ImageDigest, OwnedVmName, Sample as _, Slot};

    use super::*;

    fn attempt_in(phase: &str) -> AttemptRow {
        AttemptRow {
            attempt_id: AttemptId::sample(),
            pool: PoolName::sample(),
            host_id: HostId::sample(),
            slot: Slot::new(0),
            generation: Generation::FIRST,
            vm_name: OwnedVmName::sample(),
            image_digest: ImageDigest::sample(),
            phase: phase.to_owned(),
            backoff_stage: None,
            backoff: None,
            quarantine: None,
            pending: None,
            pending_unknown: false,
            job: None,
            retire_reason: None,
            desync: None,
            refused: None,
            vm_gone: None,
            capacity_refused_at: None,
            launch_refused_at: None,
            retirement_requested: None,
            unanswered: None,
            given_up: None,
            never_began: 0,
            home_unseen: None,
            takes_retirement: true,
            prepared_at: None,
            revision: 0,
            updated_at: Millis::new(0),
        }
    }

    fn slot_in(phase: &str) -> SlotRow {
        SlotRow {
            attempt_id: AttemptId::sample(),
            generation: Generation::FIRST,
            pool: PoolName::sample(),
            os: GuestOs::Linux,
            resources: Resources::new(1, 1),
            phase: phase.to_owned(),
            holds: None,
        }
    }

    #[test]
    fn should_be_unanswered_only_when_no_listing_answers_the_unknown_directive() {
        // given: each directive, and whether no listing answers it
        let table = [
            ("clone_vm", false),
            ("start_vm", false),
            ("verify_guest", true),
            ("launch_runner", true),
            ("export_diagnostics", false),
            ("stop_vm", false),
            ("delete_vm", false),
        ];
        let row = |tag: &str, pending_unknown| AttemptRow {
            pending: Some(tag.to_owned()),
            pending_unknown,
            ..attempt_in("activating")
        };

        // when: its outcome is unknown, or it is only sent
        let unknown = table.map(|(tag, _)| (tag, unanswered(&row(tag, true))));
        let sent = table.map(|(tag, _)| unanswered(&row(tag, false)));
        let launch = table.map(|(tag, _)| [true, false].map(|u| launch_unanswered(&row(tag, u))));

        // then
        assert_eq!((unknown, sent), (table, [false; 7]));
        assert_eq!(
            launch,
            table.map(|(tag, _)| [tag == "launch_runner", false])
        );
    }

    #[test]
    fn should_count_a_runner_as_busy_when_its_registration_shows_its_job() {
        // given: (attempt's phase, lease's phase) and its stage without and with a job consumed
        // by its registration
        use RunnerStage as S;
        let table = [
            ("activating", "activated", S::Activating, S::Busy),
            ("listening", "activated", S::Listening, S::Busy),
            ("backoff", "activated", S::Activating, S::Busy),
            ("backoff", "reserved", S::Preparing, S::Preparing),
            ("prepared", "activated", S::Granted, S::Granted),
            ("prepared", "reserved", S::Prepared, S::Prepared),
            ("busy", "activated", S::Busy, S::Busy),
            ("finished", "activated", S::Ending, S::Ending),
            ("retiring", "activated", S::Ending, S::Ending),
            ("quarantined", "quarantined", S::Quarantined, S::Quarantined),
        ];

        // when
        let stages = table.map(|(phase, lease, ..)| {
            let (row, slot) = (attempt_in(phase), slot_in(lease));
            let stage = |has_job| stage_of(Some(&row), &slot, has_job);
            (phase, lease, stage(false), stage(true))
        });

        // then
        assert_eq!(stages, table);
    }
}
