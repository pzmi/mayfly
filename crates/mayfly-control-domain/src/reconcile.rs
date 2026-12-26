//! The reconciler's pass (policy P5 of `doc/domain-model.md` §7, with P23's drain scope; plan
//! §9): one pure function, [`plan_pass`], from what the read side shows now to the commands
//! that move the fleet toward it. The driver (`mayfly_control::reconciler`) reads the
//! projections, calls it, and issues the commands through `AggregateStore`; it decides nothing.
//!
//! **Level-triggered.** A pass reads the whole state and plans from it alone, plus the small
//! [`PassMemory`] the previous pass handed on (when a surplus or an unstarted lease was first
//! seen, which refusals were already read). A pass that changes nothing plans nothing, so the
//! driver may run it on every kick and on its timer; a lost memory only delays a retirement or a
//! release, never causes one (pinned by
//! `tests/reconcile.rs::should_plan_nothing_more_when_a_pass_is_repeated_on_its_own_result`).
//!
//! What it reads, per pool and host:
//!
//! - **Capacity** from each host's latest *applied* report only (ADR 0024), through
//!   [`capacity::plan`]: never more than reported (I03), carve-outs that fit the host together
//!   (I24), nothing while the gate or the pool's terms are closed (I08, I26, I27). The host learns
//!   of a tripped breaker only with the next terms pass, up to its floor later, so the breaker is
//!   read from the pool itself ([`PoolView::tripped`]): a pass that reads the trip plans no
//!   reservation, start or grant for the pool, as for a paused one (CP-06d;
//!   `formal/scheduling.qnt`'s `tripStopsAdmissionBeforeTheTermsTest`; pinned by
//!   `tests/reconcile.rs::should_admit_nothing_when_the_breaker_tripped_and_the_hosts_terms_are_still_open`).
//!   A pass that read the pool just before it may still plan them. Its reservations and grants
//!   are refused at the save, which reads the pool's stream; its starts are not, since a start is
//!   not conditioned on that stream: an attempt reserved before the trip may start just after it.
//! - **Demand** from the pool's scale set: the jobs it classified trusted that wait for a runner
//!   ([`demand::jobs_waiting`], CP-11), the shortfall over its activating and listening runners
//!   ([`demand::shortfall`]), served first by prepared and preparing VMs, plus the `min_prepared`
//!   deficit: the pool's `waiting`. A refused job, or one whose run is not looked up yet, counts
//!   for nothing, whatever `totalAssignedJobs` says
//!   (`tests/reconcile.rs::should_reserve_nothing_when_the_assigned_jobs_are_refused_or_pending`);
//!   a busy runner's job has left the waiting ones, so it is not subtracted from them
//!   (`tests/reconcile.rs::should_reserve_for_each_trusted_job_when_other_runners_are_busy`).
//!   A runner is busy as soon as its registration consumed a job, bound by its attempt or not
//!   (the driver's `stage_of`): one whose JIT handle a restart orphaned never binds it, and
//!   counted idle it would hold back the VM of a job that waits beside it (CP-12).
//!   A runner that exited with no job bound serves none either: when GitHub's `JobStarted` for a
//!   short job is late, that job may be given a second VM, which then serves the next one or is
//!   retired as surplus; a job never waits on a runner that is gone.
//!   The need is never capped by a carve-out or the `maxCapacity` sent (DEC-06F, ADR 0069: a capped
//!   count feeds back, carved nothing, told nothing), and a [`CapacityPolicy::Demand`] pool is
//!   planned with it (`tests/reconcile.rs::should_derive_waiting_beyond_idle_runners_when_trusted_jobs_wait`).
//! - **Each pool's policy** through its [`PolicyOf`] (the composition root maps the operator's
//!   `capacity_policy` with `mayfly_composition::config::plan_policy`).
//! - **Placement** (P17, CP-07): a pool is admissible on a host only once its pinned image's
//!   base is materialised there ([`HostView::placed`]): before, the host carves it nothing,
//!   tells its scale set nothing beyond its live runners and reserves nothing for it, whatever
//!   its terms. The `Host` aggregate does not check placement; the data plane clones only from
//!   a base it holds (ADR 0039), the backstop (`formal/scheduling.qnt`'s `placedOn`,
//!   `leasesKeepTheirBase`; pinned by
//!   `tests/reconcile.rs::should_reserve_nothing_on_a_host_when_the_pin_is_not_placed_there`).
//!
//! What it plans:
//!
//! - `ApplyCapacity` per scale set whose deliverable, reported max or mode changed: the sums of
//!   the pool's lines over every host (I07, I24; [`WireMode`] from the pool's mode, `SafeMode`
//!   in safe mode).
//! - `ReserveSlot` for each new VM a host's plan admits, host by host in id order, each host
//!   seeing what the hosts before it took.
//! - `RequestRetirement`: prepared and listening attempts in a drained scope (`drain`), prepared
//!   ones of an image no longer pinned (`image_replaced`), and prepared ones beyond the shortfall
//!   and `min_prepared` once that surplus has lasted the **hysteresis** ([`Settings::hysteresis`],
//!   `tests/reconcile.rs::should_retire_a_surplus_only_after_the_hysteresis_when_prepared_vms_exceed_demand`).
//!   The surplus counts prepared VMs alone: a VM still preparing never makes a prepared one
//!   surplus, so a job that waits (its runner not granted yet) keeps the prepared VM that would
//!   serve it however many are on their way (CP-10,
//!   `tests/reconcile.rs::should_retire_no_prepared_vm_as_surplus_when_a_job_waits_and_others_are_preparing`). A
//!   reservation is never delayed: an idle VM costs capacity, a waiting job costs time. The
//!   hysteresis reads the surplus at each pass only: a surplus that dips and comes back between
//!   two passes is seen as lasting (memory holds when it was first seen, not every reading), so
//!   it times a surplus by the passes, never by the instants in between.
//!   A **listening runner** no trusted job waits for is retired `surplus` too (U6, CP-11), once it
//!   has been one for the same hysteresis: its job was cancelled before it started. Each runner
//!   is timed on its own ([`PassMemory::idle_since`]), so on a busy pool a runner whose job's
//!   start is just being read never inherits another's wait. The time starts again whenever the
//!   pool has no surplus runner, the scale set's session is not active (its jobs are not known
//!   then), the runner's scope drains, the pass is in safe mode or the retirement was requested;
//!   a retirement planned but not decided (a conflict) keeps it ([`not_asked`]).
//!   P11 then removes the runner from GitHub before its VM stops, and a busy answer withdraws the
//!   retirement (I21), after which the hysteresis runs again.
//!   A listening runner asked to retire that still listens with nothing pending was answered
//!   busy, and is not asked again within [`Settings::busy_retry`] of it, **whatever asks**: a
//!   drain waits it out here, a surplus runs its hysteresis again (CP-12; `formal/registration.qnt`'s
//!   `busyAskedOnceAWait`;
//!   `tests/reconcile.rs::should_ask_a_listening_runner_again_only_after_the_wait_when_its_retirement_was_withdrawn`).
//!   Its job's end needs no request of the pass, so it never waits for this one: the registration
//!   manager retires it. A paused pool's runners are retired
//!   as well; an activating one is not counted as serving the job a listening one may take
//!   (`tests/reconcile.rs::should_retire_a_listening_runner_only_after_the_hysteresis_when_no_trusted_job_waits`,
//!   `should_restart_a_runners_hysteresis_when_it_stops_being_surplus`,
//!   `should_time_each_runner_on_its_own_when_others_come_and_go`).
//!   An attempt whose retirement is already requested (`LeaseView::retiring`) is neither
//!   retired again nor counted as a runner or a prepared VM.
//! - `Start` (P2's driver, CP-10): every reservation with no `AttemptStarted` yet, on a host
//!   that would admit for its pool now (the gate open, no drain, the pool's terms open there, the
//!   pool active), not held by a data-plane refusal (below), whose report still admits a VM of
//!   that size ([`has_room_at_all`], CP-16), and whose pin's base is materialised there
//!   ([`HostView::placed`]).
//!   The driver calls `mayfly_control::start::start_attempt`, which decides again under its
//!   own reads of the host and placement streams. A lease whose pin is not placed is not
//!   started: the next pass after its placement moves (a placement kick) starts it, and the
//!   start grace releases one that never starts; nothing retries it in between. A lease the pass
//!   releases is not also started (pinned by
//!   `tests/reconcile.rs::should_start_a_reserved_lease_only_when_its_host_admits_and_its_pin_is_placed`).
//! - `Activate` (P9, CP-09): the pool's prepared attempts of its current pin, the oldest first,
//!   are granted (`Host`'s `GrantActivation`) and their activation begun (`Attempt`'s
//!   `BeginActivation`), as many as the fewest of: the shortfall (the trusted jobs waiting beyond
//!   the activating and listening runners), the prepared attempts, and the room
//!   [`demand::runner_may_start`] leaves (the pool open and its scale set's session active:
//!   ADR 0090). A pool with no
//!   scale set, or whose scale set knows of no such job, is granted nothing, and its attempts
//!   stay prepared (pinned by
//!   `tests/reconcile.rs::should_grant_within_the_shortfall_and_the_trusted_room_when_attempts_are_prepared`,
//!   `should_grant_nothing_when_no_runner_may_start`). A lease the host shows granted whose
//!   attempt is still Prepared ([`RunnerStage::Granted`]: the grant committed, its
//!   `BeginActivation` not) counts as an activating runner and is planned `Activate` again,
//!   needing no new demand; the driver finds the grant by its receipt. The driver saves each
//!   grant with reads of what the pass read (the host streams, the pool, the attempt, the scale
//!   set), so a pass whose read another pass's grant or a job leaving made stale grants nothing
//!   (`formal/scheduling.qnt`'s `canGrant`, `jobLeaves`, `grantsWithinDemand`; the driver's
//!   module docs name its tests and its limits).
//! - Cleanup: `ReleaseSlot` for a lease whose attempt's VM is gone (`vm_deleted`,
//!   `attempt_lost`) or that no `AttemptStarted` followed within [`Settings::start_grace`]
//!   (`attempt_never_started`, P2's failure path; at once on a draining host, which starts
//!   nothing: `tests/reconcile.rs::should_release_an_unstarted_lease_at_once_when_its_host_drains`),
//!   and `CompleteHostDrain` /
//!   `CompletePoolDrain` once no lease is left in a draining scope (P23). The pass may read a
//!   lease unstarted from a projection behind the journal (or rebuilding), so it only *plans*
//!   the never-started release: the driver saves it with a read of the attempt stream
//!   expecting no stream, and an attempt that started since refuses it at the save (CP-03F;
//!   `formal/scheduling.qnt`'s `releaseUnstarted`, `staleUnstartedReadKeepsTheSlotTest`).
//!
//! **A data-plane `insufficient_resources` refusal is a definite no** (ADR 0024: the data plane
//! accounts, its refusal wins): the host it came from admits nothing more until a report newer
//! (a strictly greater report id) than the one in force when the pass read the refusal is
//! applied; the next pass re-reads it
//! (`tests/reconcile.rs::should_hold_the_host_until_a_newer_report_when_the_data_plane_refuses_insufficient_resources`).
//! The refusal is read from where it stays (the attempts row keeps the revision of the latest
//! one), not from a flag the next directive clears, so a retry before the next pass does not
//! hide it (CP-03F). A lost [`PassMemory`] reads every kept refusal of a live lease as new and
//! holds its host until its next report: a delayed reservation, the safe direction.
//!
//! **A pool refused again and again is tried ever less often** (CP-30, [`crate::pace`]): where a
//! newer report has ended the hold, the pool that was refused is still not reserved for nor started
//! on that host until its pace lets it, and then with one VM until that is Prepared or, once a launch was
//! refused there, until its runner is launched (CP-23F). The pace adds at most 2 min after the refusal
//! and, for as long as it lasts, the wait for that VM; the hold for a report is separate. The host's
//! other pools go on, and so does this one elsewhere
//! (`tests/reconcile.rs::should_hold_back_only_the_refused_pool_when_it_is_refused_again_soon`,
//! `should_try_one_vm_at_a_time_when_a_pool_was_refused_again`,
//! `should_try_the_pool_again_at_once_when_a_vm_that_was_tried_became_prepared`).
//!
//! **Pressure on a host** (CP-16): a dimension its report shows under pressure delivers nothing
//! (`mayfly_control::inbox::reported_capacity`), so the pass reserves nothing there that needs it.
//! A reservation from before the pressure is not started ([`has_room_at_all`]); the start grace
//! releases it and its job may go to another host. An attempt already cloning runs on: its start
//! is refused, and it is retired and deleted once. A prepared VM still serves (a launch needs no
//! more resources), and nothing prepared or running is retired to relieve the host
//! (`tests/reconcile.rs::should_keep_and_grant_a_prepared_vm_when_its_host_comes_under_pressure`).
//!
//! **Drain scope.** A host's draining leases are retired or finish there; the pool's need does
//! not count them, so they are replaced elsewhere and never also retired as another host's
//! surplus (`tests/reconcile.rs::should_not_retire_below_min_prepared_when_a_draining_host_holds_prepared_vms`).
//!
//! **Safe mode** plans `ApplyCapacity{SafeMode}` only: no reservation, retirement or release
//! (I29).
//!
//! The pass composes actions `formal/scheduling.qnt` already models: a reservation within
//! `planOf`'s carve for a trusted job no VM serves (`reserve`, `needsVm`,
//! `reservationsWithinDemand`, `carveOutAdmissible`), the retirement of a surplus listening runner
//! (`retireSurplus`, `surplusKeepsNeededRunners`), a release on evidence (`release`),
//! `completeDrain`, a start once the pin is placed (`startAttempt`, CP-10: planned only where the
//! host would admit, stricter than its guard), a grant within the pool's jobs (`grant`,
//! `canGrant`, CP-09); its retirement
//! of a Prepared attempt is `formal/lifecycle.qnt`'s retirement, and its `BeginActivation` that
//! model's `beginActivation`.
//! The hysteresis and the start grace are timing choices: they delay, and never add, a command.

use std::collections::{BTreeMap, BTreeSet};

use mayfly_domain::{AttemptId, Epoch, HostId, ImageDigest, Millis, PoolName, Resources};

use crate::attempt::{GuestOs, RetireReason};
use crate::capacity::{
    self, CapacityPolicy, CapacityReport, Footprint, LeaseInput, PlanDecision, PlanInputs,
    PoolInput, ReportedCapacity,
};
use crate::demand::{self, Capacity, RunnerCounts, WireMode};
use crate::host::ReleaseEvidence;
use crate::pace::{self, Pace, Present, Refused};
use crate::pool::PoolMode;

/// How a pool's capacity policy follows the VMs it waits for: the composition root's mapping of
/// the operator's `capacity_policy` (`mayfly_composition::config::plan_policy`), a plain
/// function so the inputs stay data.
pub type PolicyOf = fn(u32) -> CapacityPolicy;

/// [`CapacityPolicy::Exact`] whatever waits: the default of a pool with no policy given.
#[must_use]
pub const fn exact(_waiting: u32) -> CapacityPolicy {
    CapacityPolicy::Exact
}

/// The pass's timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// How long a pool's surplus of prepared VMs, or one listening runner's having no job to wait
    /// for, must last before it is retired.
    pub hysteresis: Millis,
    /// How long a reservation may wait for its `AttemptStarted` (P2's T_start) before the slot
    /// is released `attempt_never_started`.
    pub start_grace: Millis,
    /// How long after a listening runner was asked to retire it may be asked again, its retirement
    /// having been withdrawn because GitHub called it busy (CP-12): as long as the registration
    /// manager waits after a busy answer (`RegistrationConfig::busy_retry`). Five minutes, a bound
    /// the owner confirmed (2026-12-22): only the owner changes it.
    pub busy_retry: Millis,
}

impl Default for Settings {
    /// Five minutes of hysteresis, two of start grace, five after a busy answer.
    fn default() -> Self {
        Self {
            hysteresis: Millis::new(300_000),
            start_grace: Millis::new(120_000),
            busy_retry: Millis::new(300_000),
        }
    }
}

/// Where a lease's attempt is, as the pass counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerStage {
    /// No `AttemptStarted` for the reservation yet.
    NotStarted,
    /// Reserved, cloning, booting, verifying or backing off: a VM on its way to Prepared.
    Preparing,
    /// Prepared: booted, verified, unregistered (ADR 0028).
    Prepared,
    /// Prepared, with its lease granted by the host (`LeaseActivated`) and no
    /// `ActivationStarted` yet (CP-09): counted as an activating runner, never retired as a
    /// prepared VM, and activated by the next pass.
    Granted,
    /// Activating.
    Activating,
    /// Listening.
    Listening,
    /// Busy: given a job, as its attempt or, when the attempt has not bound it, its registration
    /// says (CP-12).
    Busy,
    /// Finished, retiring or deleting: no runner any more, the VM not gone yet.
    Ending,
    /// The VM is gone, on this evidence: the lease waits for its release.
    Gone(ReleaseEvidence),
    /// Quarantined: held for an operator, never touched (I28).
    Quarantined,
}

/// One live lease of a host, joined with its attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseView {
    /// The attempt holding it.
    pub attempt_id: AttemptId,
    /// Its pool.
    pub pool: PoolName,
    /// What it counts against capacity.
    pub holds: Footprint,
    /// The host's lease is quarantined.
    pub quarantined: bool,
    /// Its attempt's stage.
    pub stage: RunnerStage,
    /// Its attempt's image, once started.
    pub image: Option<ImageDigest>,
    /// The attempt revision of its latest refusal that holds the host (`insufficient_resources`,
    /// or `deadline_expired`: CP-23), kept after the attempt retries (a new revision is a new
    /// refusal).
    pub refusal: Option<u64>,
    /// The attempt revision of its latest such refusal of a directive of its activation, the launch or
    /// the verification right before it (CP-23F).
    pub launch_refusal: Option<u64>,
    /// The outcome of its verification or its launch is recorded unknown: at the deadline, or before
    /// it when the call was lost or a restart cut it off. No listing answers those two, so it may stay
    /// so for good (CP-17): it is no try under way.
    pub unanswered: bool,
    /// That is so for its launch, not for a verification: its slot comes free once GitHub removed its
    /// runner (CP-17), while nothing ends a verification yet.
    pub launch_unanswered: bool,
    /// The data plane began none of its latest directives, as it could not see the VM's Tart folder, and
    /// none has begun since (CP-35). It goes on serving its job, but may wait for ever, so it can be
    /// asked to retire before it is Prepared.
    pub waits_for_folder: bool,
    /// Nothing pending refuses a request for its retirement.
    pub takes_retirement: bool,
    /// Its attempt's retirement is already requested: not retired again, not counted.
    pub retiring: bool,
    /// When its attempt became Prepared, while it is: the pass grants the oldest first (P9).
    pub prepared_at: Option<Millis>,
}

/// A pool's terms as applied on a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostTerms {
    /// The revision a reservation must carry.
    pub revision: u64,
    /// Open.
    pub open: bool,
    /// Its `max_running`.
    pub max_running: u32,
}

/// A host's latest applied capacity report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostReport {
    /// The run epoch it was applied under: it orders reports before the id does.
    pub epoch: Epoch,
    /// The data plane's report id.
    pub report_id: u64,
    /// Its content.
    pub capacity: ReportedCapacity,
}

/// One host as the pass reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostView {
    /// The host.
    pub host_id: HostId,
    /// Its latest applied report; none: nothing is allocated blind.
    pub report: Option<HostReport>,
    /// The operator's reserves.
    pub reserves: Resources,
    /// Its gate is open (no drain, no low disk, no closing cause).
    pub admission_open: bool,
    /// It is draining (not yet drained).
    pub draining: bool,
    /// Pool terms as applied here.
    pub terms: BTreeMap<PoolName, HostTerms>,
    /// The images whose base is materialised here (`ImagePlacement` in `Materialised`, P17),
    /// each with the disk its base reconstructs to when the data plane measured it: a pool is
    /// admissible on this host only once its pin is one of them (CP-07).
    pub placed: BTreeMap<ImageDigest, Option<u64>>,
    /// Its live leases.
    pub leases: Vec<LeaseView>,
}

/// A pool's scale set as the pass reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScaleSetView {
    /// `totalAssignedJobs` of its latest statistics; none before any.
    pub assigned: Option<u32>,
    /// The capacity input it holds.
    pub capacity: Capacity,
    /// Jobs it classified trusted that wait for a runner (`ScaleSetState::waiting`, ADR 0090).
    pub waiting: u32,
    /// Its session is active (`ScaleSetState::plans_offers`).
    pub active: bool,
}

/// One pool as the pass reads it (no `PartialEq`: a function pointer compares by address).
#[derive(Debug, Clone)]
pub struct PoolView {
    /// The pool.
    pub pool: PoolName,
    /// Its guest OS.
    pub os: GuestOs,
    /// What one VM needs.
    pub vm: Resources,
    /// Prepared VMs held ahead of demand.
    pub min_prepared: u32,
    /// Its mode.
    pub mode: PoolMode,
    /// Its pinned image.
    pub image_pin: Option<ImageDigest>,
    /// The breaker of its pinned image has tripped (I27).
    pub tripped: bool,
    /// Its capacity policy.
    pub policy: PolicyOf,
    /// Its scale set, once ensured.
    pub scale_set: Option<ScaleSetView>,
}

/// What one pass hands the next: when things were first seen. Memory only; lost, it delays.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PassMemory {
    /// When each pool's current surplus of prepared VMs was first seen.
    pub surplus_since: BTreeMap<PoolName, Millis>,
    /// When each listening runner of a pool with more of them than trusted jobs waiting was first
    /// seen so (CP-11).
    pub idle_since: BTreeMap<AttemptId, Millis>,
    /// When each attempt was last asked to retire, or last seen with its retirement pending. Read
    /// for listening ones: not asked again before [`Settings::busy_retry`] (CP-12).
    pub asked: BTreeMap<AttemptId, Millis>,
    /// When each lease with no `AttemptStarted` was first seen.
    pub unstarted_since: BTreeMap<AttemptId, Millis>,
    /// The refusals already read, by attempt: the revision of each.
    pub refusals: BTreeMap<AttemptId, u64>,
    /// Hosts held after a refusal, with the epoch and id of the report in force when it was read.
    pub held: BTreeMap<HostId, (Epoch, u64)>,
    /// How each pool refused on a host is held back there by time (CP-30).
    pub paces: BTreeMap<(HostId, PoolName), Pace>,
}

/// Everything [`plan_pass`] reads.
#[derive(Debug, Clone)]
pub struct PassInputs {
    /// The control plane's clock, read by the driver.
    pub now: Millis,
    /// The timing.
    pub settings: Settings,
    /// The control plane is in safe mode (I29).
    pub safe_mode: bool,
    /// The process has closed admission for a reason of its own, which no stream holds
    /// (OPS-01C: the floor is not in the service's records). Nothing is reserved, started, granted
    /// or activated, and every scale set is told 0, its wire mode left as it is: a VM already
    /// prepared cannot launch either, so a job sent for it would wait as long as the closing
    /// lasts. Pinned by
    /// `tests/reconcile.rs::should_offer_no_runner_and_activate_nothing_when_the_process_closed_admission`.
    pub closed: bool,
    /// The hosts.
    pub hosts: Vec<HostView>,
    /// The pools.
    pub pools: Vec<PoolView>,
    /// The previous pass's memory.
    pub memory: PassMemory,
}

/// A command the pass plans; the driver gives each its id and envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassCommand {
    /// `ApplyCapacity` on the pool's scale set.
    ApplyCapacity {
        /// The pool.
        pool: PoolName,
        /// The new input, at the next revision.
        capacity: Capacity,
    },
    /// `ReserveSlot` on the host for a new attempt of the pool.
    ReserveSlot {
        /// The host.
        host_id: HostId,
        /// The pool.
        pool: PoolName,
        /// Its guest OS.
        os: GuestOs,
        /// What the VM needs.
        resources: Resources,
        /// The terms revision the plan read.
        terms_revision: u64,
    },
    /// P2: `StartAttempt` for a reservation not started yet (CP-10); the driver decides it
    /// through `mayfly_control::start::start_attempt`.
    Start {
        /// The host holding the lease.
        host_id: HostId,
        /// The attempt the reservation minted.
        attempt_id: AttemptId,
    },
    /// P9: `GrantActivation` on the host for the lease of a prepared attempt, then
    /// `BeginActivation` on the attempt with the grant's event (CP-09).
    Activate {
        /// The host holding the lease.
        host_id: HostId,
        /// The attempt.
        attempt_id: AttemptId,
    },
    /// `RequestRetirement` on the attempt.
    Retire {
        /// The attempt.
        attempt_id: AttemptId,
        /// Why.
        reason: RetireReason,
    },
    /// `ReleaseSlot` on the host.
    ReleaseSlot {
        /// The host.
        host_id: HostId,
        /// The lease's attempt.
        attempt_id: AttemptId,
        /// The evidence.
        evidence: ReleaseEvidence,
    },
    /// `CompleteHostDrain`.
    CompleteHostDrain {
        /// The host.
        host_id: HostId,
    },
    /// `CompletePoolDrain`.
    CompletePoolDrain {
        /// The pool.
        pool: PoolName,
    },
}

/// What the pass derived for one pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PoolNeed {
    /// Its runners and prepared VMs of the pinned image, counted over every host.
    pub runners: RunnerCounts,
    /// VMs on their way to Prepared, reservations not started included.
    pub preparing: u32,
    /// `totalAssignedJobs`, 0 before any statistics: what GitHub says, never demand.
    pub assigned: u32,
    /// The trusted jobs that wait for a runner ([`demand::jobs_waiting`]).
    pub jobs: u32,
    /// [`demand::shortfall`] of `jobs`.
    pub shortfall: u32,
    /// The new VMs it waits for: the shortfall beyond prepared and preparing VMs, plus the
    /// `min_prepared` deficit; 0 while it may not admit.
    pub waiting: u32,
    /// Prepared VMs beyond the shortfall and `min_prepared`, preparing VMs not counted.
    pub surplus: u32,
    /// Attempts that wait for their Tart folder beyond what the pool needs (CP-35): retired before a
    /// prepared VM. Pinned by
    /// `tests/reconcile.rs::should_retire_the_one_that_waits_for_its_folder_when_a_ready_vm_is_beside_it`.
    pub surplus_waiting: u32,
    /// Listening runners beyond `jobs`, 0 while the pool drains or its session is not active.
    pub surplus_runners: u32,
}

/// One pass's plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pass {
    /// The commands, in the order to issue them.
    pub commands: Vec<PassCommand>,
    /// What the next pass reads.
    pub memory: PassMemory,
    /// Each host's capacity report, in host order (`AdmissionExplain`).
    pub reports: Vec<(HostId, CapacityReport)>,
    /// Each pool's need, in pool order.
    pub needs: BTreeMap<PoolName, PoolNeed>,
}

#[derive(Debug, Clone, Copy, Default)]
struct Tally {
    preparing: u32,
    prepared_current: u32,
    activating: u32,
    listening: u32,
    busy: u32,
    /// Of the current image, on a host that does not drain: those that wait for their folder.
    waiting: u32,
    /// Of those, or of another image, the activating ones.
    waiting_activating: u32,
}

/// Whether a pool admits new VMs in `mode`.
const fn admits(mode: PoolMode) -> bool {
    match mode {
        PoolMode::Active => true,
        PoolMode::Unconfigured
        | PoolMode::Paused
        | PoolMode::Draining
        | PoolMode::Drained
        | PoolMode::Decommissioned => false,
    }
}

/// Whether a pool's attempts are in a drained scope in `mode`.
const fn drains(mode: PoolMode) -> bool {
    match mode {
        PoolMode::Draining | PoolMode::Drained | PoolMode::Decommissioned => true,
        PoolMode::Unconfigured | PoolMode::Active | PoolMode::Paused => false,
    }
}

/// The wire mode of a pool in `mode` (ADR 0029).
const fn wire_mode(mode: PoolMode, safe_mode: bool) -> WireMode {
    if safe_mode {
        return WireMode::SafeMode;
    }
    match mode {
        PoolMode::Active => WireMode::Open,
        PoolMode::Paused => WireMode::Paused,
        PoolMode::Unconfigured
        | PoolMode::Draining
        | PoolMode::Drained
        | PoolMode::Decommissioned => WireMode::Draining,
    }
}

/// Which report of `host` is in force, in the order they are applied (CP-19).
fn report_order(host: &HostView) -> (Epoch, u64) {
    host.report
        .map_or((Epoch::new(0), 0), |r| (r.epoch, r.report_id))
}

/// Whether `pool`'s pinned image has its base materialised on `host` (P17): only then is the
/// pool admissible there. A pool with no pin is not (its terms are closed too).
fn placed_on(pool: &PoolView, host: &HostView) -> bool {
    pool.image_pin
        .as_ref()
        .is_some_and(|pin| host.placed.contains_key(pin))
}

/// What one VM of `pool` needs on `host`: the pool's configured shape, with its disk taken from
/// the pinned image's base on that host when the configuration names none (CP-07, ADR 0052's
/// amendment of 2026-11-12). A pool's disk of 0 is "not configured" (`clone_disk_gib` absent:
/// the composition root configures the pool with no disk); then a clone is planned at the disk
/// its base reconstructs to, as the data plane measured it from the image's manifest
/// (`ImageMaterialised::disk_bytes`, protocol 1.4). A base whose disk was not reported (an
/// older data plane, a manifest that did not measure) leaves it 0: unknown is never a default,
/// and the data plane's gate (I33) refuses what does not fit, as before. A configured disk
/// always wins. Pinned by
/// `tests/reconcile.rs::should_cap_reservations_by_the_hosts_disk_when_the_placed_base_is_measured`.
fn vm_on(pool: &PoolView, host: &HostView) -> Resources {
    if pool.vm.disk_bytes != 0 {
        return pool.vm;
    }
    let measured = pool
        .image_pin
        .as_ref()
        .and_then(|pin| host.placed.get(pin).copied().flatten());
    Resources::new(pool.vm.memory_bytes, measured.unwrap_or(0))
}

/// The image is the pool's pinned one (any image while none is pinned).
fn current_image(pool: &PoolView, image: Option<&ImageDigest>) -> bool {
    pool.image_pin
        .as_ref()
        .is_none_or(|pin| image.is_none_or(|i| i == pin))
}

/// The pool's need from its tally and scale set.
fn need_of(pool: &PoolView, tally: Tally, safe_mode: bool) -> PoolNeed {
    let runners = RunnerCounts {
        activating: tally.activating,
        listening: tally.listening,
        busy: tally.busy,
        prepared: tally.prepared_current,
    };
    let assigned = pool.scale_set.and_then(|s| s.assigned);
    let jobs = demand::jobs_waiting(pool.scale_set.map_or(0, |s| s.waiting), assigned);
    let shortfall = demand::shortfall(jobs, &runners);
    let in_flight = tally.preparing.saturating_add(tally.prepared_current);
    let for_jobs = shortfall.saturating_sub(in_flight);
    let spare = in_flight.saturating_sub(shortfall);
    let deficit = pool.min_prepared.saturating_sub(spare);
    // only prepared VMs are spare for a retirement: one still preparing may fail or take long,
    // and the job it was counted for would wait for it while a ready VM was retired (CP-10)
    let spare_prepared = tally.prepared_current.saturating_sub(shortfall);
    let open = admits(pool.mode) && !safe_mode;
    // those that wait for their folder go before a ready one (CP-35): what is spare counts them, beside
    // the jobs that no other runner covers
    let covered = RunnerCounts {
        activating: tally.activating.saturating_sub(tally.waiting_activating),
        ..runners
    };
    let needed = demand::shortfall(jobs, &covered).saturating_add(pool.min_prepared);
    let spare_in_all = tally
        .prepared_current
        .saturating_add(tally.waiting)
        .saturating_sub(needed);
    let surplus_waiting = if open {
        tally.waiting.min(spare_in_all)
    } else {
        0
    };
    // without an active session the jobs that wait are not known, so no runner is surplus
    let jobs_known = !safe_mode && pool.scale_set.is_some_and(|s| s.active);
    PoolNeed {
        runners,
        preparing: tally.preparing,
        assigned: assigned.unwrap_or(0),
        jobs,
        shortfall,
        waiting: if open {
            for_jobs.saturating_add(deficit)
        } else {
            0
        },
        surplus: if open {
            spare_prepared
                .saturating_sub(pool.min_prepared)
                .min(spare_in_all.saturating_sub(surplus_waiting))
        } else {
            0
        },
        surplus_waiting,
        surplus_runners: if jobs_known && !drains(pool.mode) {
            tally.listening.saturating_sub(jobs)
        } else {
            0
        },
    }
}

/// One reconciler pass: pure, total and deterministic (the order of the inputs' hosts, pools and
/// leases does not matter: `tests/reconcile.rs::should_plan_the_same_pass_when_inputs_are_permuted`).
#[must_use]
pub fn plan_pass(inputs: &PassInputs) -> Pass {
    let now = inputs.now;
    let safe = inputs.safe_mode;
    let mut hosts: Vec<HostView> = inputs.hosts.clone();
    hosts.sort_by(|a, b| a.host_id.cmp(&b.host_id));
    hosts.dedup_by(|a, b| a.host_id == b.host_id);
    for host in &mut hosts {
        host.leases.sort_by_key(|a| a.attempt_id);
        host.admission_open &= !inputs.closed;
    }
    let mut pools: Vec<&PoolView> = inputs.pools.iter().collect();
    pools.sort_by(|a, b| a.pool.cmp(&b.pool));
    pools.dedup_by(|a, b| a.pool == b.pool);
    let pool_of: BTreeMap<&PoolName, &PoolView> = pools.iter().map(|p| (&p.pool, *p)).collect();

    let mut memory = read_refusals(&hosts, &inputs.memory, now);
    let needs = needs_of(&hosts, &pools, safe);

    let mut commands = Vec::new();
    let mut reports = Vec::with_capacity(hosts.len());
    let mut remaining: BTreeMap<PoolName, u32> =
        needs.iter().map(|(p, n)| (p.clone(), n.waiting)).collect();
    let mut sums: BTreeMap<PoolName, (u32, u32)> = BTreeMap::new();
    for host in &hosts {
        let held = memory.held.contains_key(&host.host_id);
        let plan_inputs = PlanInputs {
            report: host.report.map(|r| r.capacity),
            reserves: host.reserves,
            admission_open: host.admission_open && !held && !safe,
            leases: host
                .leases
                .iter()
                .map(|l| LeaseInput {
                    pool: l.pool.clone(),
                    holds: l.holds,
                    quarantined: l.quarantined,
                })
                .collect(),
            pools: pools
                .iter()
                .map(|p| {
                    let terms = host.terms.get(&p.pool);
                    let wanted = remaining.get(&p.pool).copied().unwrap_or(0);
                    let max_running = terms.map_or(0, |t| t.max_running);
                    let paced = tries_left(&memory, host, p, now);
                    PoolInput {
                        pool: p.pool.clone(),
                        os: p.os,
                        vm: vm_on(p, host),
                        open: terms_open(host, p) && placed_on(p, host) && paced != Some(0),
                        max_running: paced.map_or(max_running, |left| {
                            max_running.min(places_taken(host, p, left))
                        }),
                        wanted,
                        policy: (p.policy)(wanted),
                    }
                })
                .collect(),
        };
        let (mut report, decisions) = capacity::plan(&plan_inputs);
        for decision in decisions {
            match decision {
                PlanDecision::Reserve {
                    pool,
                    os,
                    resources,
                } => {
                    let terms_revision = host.terms.get(&pool).map_or(0, |t| t.revision);
                    if let Some(left) = remaining.get_mut(&pool) {
                        *left = left.saturating_sub(1);
                    }
                    commands.push(PassCommand::ReserveSlot {
                        host_id: host.host_id.clone(),
                        pool,
                        os,
                        resources,
                        terms_revision,
                    });
                }
                PlanDecision::Hold { .. } => {}
            }
        }
        for line in &mut report.pools {
            if inputs.closed {
                line.deliverable = 0;
                line.reported_max = 0;
            }
            let sum = sums.entry(line.pool.clone()).or_default();
            sum.0 = sum.0.saturating_add(line.deliverable);
            sum.1 = sum.1.saturating_add(line.reported_max);
        }
        reports.push((host.host_id.clone(), report));
    }

    let mut capacity_commands = Vec::new();
    for pool in &pools {
        let Some(scale_set) = pool.scale_set else {
            continue;
        };
        let (deliverable, reported_max) = sums.get(&pool.pool).copied().unwrap_or((0, 0));
        let mode = wire_mode(pool.mode, safe);
        let current = scale_set.capacity;
        if (current.deliverable, current.reported_max, current.mode)
            != (deliverable, reported_max, mode)
        {
            capacity_commands.push(PassCommand::ApplyCapacity {
                pool: pool.pool.clone(),
                capacity: Capacity {
                    revision: current.revision.saturating_add(1),
                    deliverable,
                    reported_max,
                    mode,
                },
            });
        }
    }
    // the scale sets learn the new input before any reservation is made under it, and the
    // releases go before the reservations, so a slot is given back before one is asked for
    let reservations = commands;
    let mut commands = capacity_commands;
    if safe {
        memory.idle_since.clear();
        commands.extend(reservations);
    } else {
        let (releases, completions) = cleanup(&hosts, &pools, now, inputs.settings, &mut memory);
        let starts = starts(&hosts, &pool_of, &releases, &memory, now);
        // a lease already granted is not activated either: that would register a runner whose
        // launch is then held
        let activations = if inputs.closed {
            Vec::new()
        } else {
            activations(&hosts, &pool_of, &needs)
        };
        let granted: BTreeSet<AttemptId> = activations
            .iter()
            .filter_map(|c| match c {
                PassCommand::Activate { attempt_id, .. } => Some(*attempt_id),
                PassCommand::ApplyCapacity { .. }
                | PassCommand::ReserveSlot { .. }
                | PassCommand::Start { .. }
                | PassCommand::Retire { .. }
                | PassCommand::ReleaseSlot { .. }
                | PassCommand::CompleteHostDrain { .. }
                | PassCommand::CompletePoolDrain { .. } => None,
            })
            .collect();
        commands.extend(releases);
        commands.extend(reservations);
        commands.extend(starts);
        commands.extend(activations);
        commands.extend(retirements(
            &hosts,
            &pool_of,
            &needs,
            &granted,
            now,
            inputs.settings,
            &mut memory,
        ));
        commands.extend(completions);
    }
    Pass {
        commands,
        memory,
        reports,
        needs,
    }
}

/// Whether an attempt at `stage` has a VM that became Prepared.
const fn works(stage: RunnerStage) -> bool {
    match stage {
        RunnerStage::Prepared
        | RunnerStage::Granted
        | RunnerStage::Activating
        | RunnerStage::Listening
        | RunnerStage::Busy => true,
        RunnerStage::NotStarted
        | RunnerStage::Preparing
        | RunnerStage::Ending
        | RunnerStage::Gone(_)
        | RunnerStage::Quarantined => false,
    }
}

/// Whether an attempt at `stage` has a runner that was launched.
const fn launched(stage: RunnerStage) -> bool {
    match stage {
        RunnerStage::Listening | RunnerStage::Busy => true,
        RunnerStage::NotStarted
        | RunnerStage::Preparing
        | RunnerStage::Prepared
        | RunnerStage::Granted
        | RunnerStage::Activating
        | RunnerStage::Ending
        | RunnerStage::Gone(_)
        | RunnerStage::Quarantined => false,
    }
}

/// How many VMs of `pool` may be started on `host` now for its pace there (CP-30): none while it
/// waits or while the one started since its latest refusal is still to become Prepared, or, after a
/// refused launch, to have its runner launched (CP-23F); else one. An attempt of unknown outcome
/// ([`LeaseView::unanswered`]), unless it only waits for its folder as the next would (CP-35), or whose retirement was requested is not waited for: nothing bounds how long that lasts, and another
/// pool's refusals keep this pace from going quiet meanwhile. Each keeps its slot, so there are never
/// more of them than slots. Pinned by
/// `tests/reconcile.rs::should_try_the_next_vm_when_the_launch_of_the_last_is_unanswered`.
/// `None`: it has no pace, or that of a first refusal, and nothing limits it.
fn vms_to_try(memory: &PassMemory, host: &HostView, pool: &PoolView, now: Millis) -> Option<u32> {
    let pace = memory
        .paces
        .get(&(host.host_id.clone(), pool.pool.clone()))
        .filter(|p| pace::one_at_a_time(p))?;
    let under_way = host.leases.iter().any(|l| {
        l.pool == pool.pool
            && !l.quarantined
            && (!l.unanswered || l.waits_for_folder)
            && !l.retiring
            && (l.stage == RunnerStage::Preparing
                || (pace.launch.is_some() && works(l.stage) && !launched(l.stage)))
            && !pace.known.contains(&l.attempt_id)
    });
    Some(u32::from(!under_way && !pace::waits(pace, now)))
}

/// How many VMs of `pool` may be reserved on `host` now for its pace there: [`vms_to_try`], less
/// the reservations not started yet.
fn tries_left(memory: &PassMemory, host: &HostView, pool: &PoolView, now: Millis) -> Option<u32> {
    let reserved = host
        .leases
        .iter()
        .any(|l| l.pool == pool.pool && !l.quarantined && l.stage == RunnerStage::NotStarted);
    vms_to_try(memory, host, pool, now).map(|n| if reserved { 0 } else { n })
}

/// The pool's leases on the host, quarantined ones too, and `more`.
fn places_taken(host: &HostView, pool: &PoolView, more: u32) -> u32 {
    let leases = host.leases.iter().filter(|l| l.pool == pool.pool).count();
    u32::try_from(leases)
        .unwrap_or(u32::MAX)
        .saturating_add(more)
}

/// Ends the pace of every pool on `host` with a VM that became Prepared and proves the room there
/// ([`pace::proves_room`]), or with a runner that proves its launches ([`pace::launch_proves`]).
fn end_paces(host: &HostView, paces: &mut BTreeMap<(HostId, PoolName), Pace>) {
    for lease in host
        .leases
        .iter()
        .filter(|l| !l.quarantined && works(l.stage))
    {
        let key = (host.host_id.clone(), lease.pool.clone());
        if paces.get(&key).is_some_and(|p| {
            pace::proves_room(p, lease.attempt_id)
                || (launched(lease.stage) && pace::launch_proves(p, lease.attempt_id))
        }) {
            paces.remove(&key);
        }
    }
}

/// The memory after reading every refusal: a refusal not read before holds its host at the
/// report in force now, and moves the pace of its pool there; if its VM became Prepared since, it
/// ends that pace, unless a launch was refused: then only its runner's launch does. What one pass
/// reads has no order: such an end counts first, so another VM's refusal begins a new pace. A hold
/// ends once a newer report is applied.
///
/// A pace gone quiet is dropped before anything is read, or the next hold, for whichever pool, would
/// count for it again. Not where the hold of the last pass still lasts: there no pool was free of a hold
/// since, however long ago that pass was. Pinned by
/// `tests/reconcile.rs::should_count_a_first_refusal_when_another_pool_was_refused_after_a_quiet_time`,
/// `should_not_forget_the_pace_when_the_host_was_held_for_long` and
/// `should_read_the_same_when_refused_attempts_come_in_another_order`.
fn read_refusals(hosts: &[HostView], before: &PassMemory, now: Millis) -> PassMemory {
    let mut memory = before.clone();
    memory.held.retain(|host_id, at| {
        hosts
            .iter()
            .find(|h| &h.host_id == host_id)
            .is_some_and(|h| report_order(h) <= *at)
    });
    for ((host_id, _), pace) in &mut memory.paces {
        if memory.held.contains_key(host_id) {
            pace.held = now;
        }
    }
    memory.paces.retain(|(host_id, _), pace| {
        hosts.iter().any(|h| &h.host_id == host_id) && !pace::quiet(pace, now)
    });
    let mut live = BTreeSet::new();
    for host in hosts {
        end_paces(host, &mut memory.paces);
        let mut refused: BTreeMap<&PoolName, Refused> = BTreeMap::new();
        for lease in &host.leases {
            live.insert(lease.attempt_id);
            let read = memory.refusals.get(&lease.attempt_id).copied();
            if let Some(revision) = lease.refusal
                && read != Some(revision)
            {
                let launch = lease.launch_refusal.is_some_and(|at| Some(at) > read);
                memory.refusals.insert(lease.attempt_id, revision);
                memory.held.insert(host.host_id.clone(), report_order(host));
                let key = (host.host_id.clone(), lease.pool.clone());
                if launched(lease.stage) || (works(lease.stage) && !launch) {
                    // refused, tried again and carried out before this pass read any of it: a start
                    // says nothing of a launch refused before
                    let of_a_launch = memory.paces.get(&key).is_some_and(|p| p.launch.is_some());
                    if launched(lease.stage) || !of_a_launch {
                        memory.paces.remove(&key);
                    }
                } else {
                    let of_pool = refused.entry(&lease.pool).or_default();
                    of_pool.attempts.insert(lease.attempt_id);
                    of_pool.launch |= launch;
                }
            }
        }
        for (pool, what) in refused {
            let at = |stage: fn(RunnerStage) -> bool| {
                let leases = host.leases.iter();
                leases
                    .filter(|l| l.pool == *pool && stage(l.stage))
                    .map(|l| l.attempt_id)
                    .collect()
            };
            let present = Present {
                started: at(|stage| stage != RunnerStage::NotStarted),
                launched: at(launched),
            };
            let key = (host.host_id.clone(), pool.clone());
            let pace = pace::refused(memory.paces.get(&key), &what, &present, now);
            memory.paces.insert(key, pace);
        }
    }
    memory.refusals.retain(|attempt, _| live.contains(attempt));
    memory
}

/// The stage a lease counts as in its pool's need: a VM on its way to Prepared, a prepared VM
/// or a listening runner on a draining host is retired there (P23), and an attempt whose
/// retirement is requested is on its way out; neither serves the pool any more. Nor does one whose
/// launch is unanswered (CP-17): it is retired as soon as GitHub removed its runner, and a job that
/// this runner takes after all waits no longer. So the job it was to serve gets another VM. One whose
/// verification is unanswered still counts: nothing frees its slot, so a job whose verifications hang
/// would otherwise fill the pool with dead VMs. Pinned by
/// `tests/reconcile.rs::should_start_another_vm_when_the_launch_for_the_only_job_is_unanswered` and
/// `should_give_a_job_one_vm_when_every_verification_hangs`.
const fn counted_stage(host: &HostView, lease: &LeaseView) -> RunnerStage {
    match lease.stage {
        RunnerStage::NotStarted
        | RunnerStage::Preparing
        | RunnerStage::Prepared
        | RunnerStage::Granted
        | RunnerStage::Listening
            if host.draining =>
        {
            RunnerStage::Ending
        }
        RunnerStage::Prepared
        | RunnerStage::Granted
        | RunnerStage::Listening
        | RunnerStage::Activating
            if lease.retiring =>
        {
            RunnerStage::Ending
        }
        RunnerStage::Activating if lease.launch_unanswered => RunnerStage::Ending,
        RunnerStage::NotStarted => RunnerStage::NotStarted,
        RunnerStage::Preparing => RunnerStage::Preparing,
        RunnerStage::Prepared => RunnerStage::Prepared,
        RunnerStage::Activating | RunnerStage::Granted => RunnerStage::Activating,
        RunnerStage::Listening => RunnerStage::Listening,
        RunnerStage::Busy => RunnerStage::Busy,
        RunnerStage::Ending => RunnerStage::Ending,
        RunnerStage::Gone(evidence) => RunnerStage::Gone(evidence),
        RunnerStage::Quarantined => RunnerStage::Quarantined,
    }
}

/// Whether the lease's attempt waits for its Tart folder where no retirement is asked for otherwise: it is
/// being prepared or activated (CP-35).
fn waits(lease: &LeaseView) -> bool {
    let before_its_runner = match lease.stage {
        RunnerStage::Preparing | RunnerStage::Activating => true,
        RunnerStage::NotStarted
        | RunnerStage::Prepared
        | RunnerStage::Granted
        | RunnerStage::Listening
        | RunnerStage::Busy
        | RunnerStage::Ending
        | RunnerStage::Gone(..)
        | RunnerStage::Quarantined => false,
    };
    before_its_runner && lease.waits_for_folder && !lease.retiring
}

/// Each pool's need, counted over every host's unquarantined leases.
fn needs_of(hosts: &[HostView], pools: &[&PoolView], safe: bool) -> BTreeMap<PoolName, PoolNeed> {
    let mut tallies: BTreeMap<&PoolName, Tally> =
        pools.iter().map(|p| (&p.pool, Tally::default())).collect();
    for (host, lease) in hosts
        .iter()
        .flat_map(|h| h.leases.iter().map(move |l| (h, l)))
    {
        let Some(pool) = pools.iter().find(|p| p.pool == lease.pool) else {
            continue;
        };
        let Some(tally) = tallies.get_mut(&pool.pool) else {
            continue;
        };
        if lease.quarantined {
            continue;
        }
        if waits(lease) && !host.draining {
            let current = current_image(pool, lease.image.as_ref());
            tally.waiting = tally.waiting.saturating_add(u32::from(current));
            let activating = lease.stage == RunnerStage::Activating;
            tally.waiting_activating = tally
                .waiting_activating
                .saturating_add(u32::from(activating));
        }
        match counted_stage(host, lease) {
            RunnerStage::NotStarted | RunnerStage::Preparing => {
                tally.preparing = tally.preparing.saturating_add(1);
            }
            RunnerStage::Prepared => {
                if current_image(pool, lease.image.as_ref()) {
                    tally.prepared_current = tally.prepared_current.saturating_add(1);
                }
            }
            RunnerStage::Activating | RunnerStage::Granted => {
                tally.activating = tally.activating.saturating_add(1);
            }
            RunnerStage::Listening => tally.listening = tally.listening.saturating_add(1),
            RunnerStage::Busy => tally.busy = tally.busy.saturating_add(1),
            RunnerStage::Ending | RunnerStage::Gone(..) | RunnerStage::Quarantined => {}
        }
    }
    pools
        .iter()
        .map(|p| {
            let tally = tallies.get(&p.pool).copied().unwrap_or_default();
            (p.pool.clone(), need_of(p, tally, safe))
        })
        .collect()
}

/// Retirements: the drained scope (a granted attempt whose activation did not begin included,
/// CP-09), images no longer pinned, and the prepared VMs and listening runners whose surplus
/// lasted the hysteresis. Never a quarantined lease, never a busy runner.
fn retirements(
    hosts: &[HostView],
    pool_of: &BTreeMap<&PoolName, &PoolView>,
    needs: &BTreeMap<PoolName, PoolNeed>,
    granted: &BTreeSet<AttemptId>,
    now: Millis,
    settings: Settings,
    memory: &mut PassMemory,
) -> Vec<PassCommand> {
    let mut retired: BTreeMap<AttemptId, RetireReason> = BTreeMap::new();
    note_pending(hosts, now, memory);
    let mut surplus_candidates: BTreeMap<&PoolName, Vec<(&HostId, AttemptId)>> = BTreeMap::new();
    let mut waiting: BTreeMap<&PoolName, Vec<(&HostId, AttemptId)>> = BTreeMap::new();
    let mut idle: BTreeMap<&PoolName, Vec<AttemptId>> = BTreeMap::new();
    for host in hosts {
        for lease in &host.leases {
            let Some(pool) = pool_of.get(&lease.pool) else {
                continue;
            };
            if lease.quarantined || lease.retiring || granted.contains(&lease.attempt_id) {
                continue;
            }
            let in_drain = host.draining || drains(pool.mode);
            let rests = rests(memory, lease.attempt_id, now, settings);
            let current = current_image(pool, lease.image.as_ref());
            if waits(lease) {
                if !lease.takes_retirement {
                    continue;
                }
                if in_drain {
                    retired.insert(lease.attempt_id, RetireReason::Drain);
                } else if current {
                    waiting
                        .entry(&pool.pool)
                        .or_default()
                        .push((&host.host_id, lease.attempt_id));
                } else {
                    retired.insert(lease.attempt_id, RetireReason::ImageReplaced);
                }
                continue;
            }
            let reason = match lease.stage {
                RunnerStage::Prepared | RunnerStage::Granted if in_drain => {
                    Some(RetireReason::Drain)
                }
                RunnerStage::Prepared if !current => Some(RetireReason::ImageReplaced),
                RunnerStage::Listening if in_drain && rests => None,
                RunnerStage::Listening if in_drain => Some(RetireReason::Drain),
                RunnerStage::Prepared => {
                    surplus_candidates
                        .entry(&pool.pool)
                        .or_default()
                        .push((&host.host_id, lease.attempt_id));
                    None
                }
                RunnerStage::Listening => {
                    idle.entry(&pool.pool).or_default().push(lease.attempt_id);
                    None
                }
                RunnerStage::NotStarted
                | RunnerStage::Preparing
                | RunnerStage::Granted
                | RunnerStage::Activating
                | RunnerStage::Busy
                | RunnerStage::Ending
                | RunnerStage::Gone(..)
                | RunnerStage::Quarantined => None,
            };
            if let Some(reason) = reason {
                retired.insert(lease.attempt_id, reason);
            }
        }
    }
    memory
        .asked
        .extend(retired.keys().map(|attempt| (*attempt, now)));
    let mut out: Vec<PassCommand> = retired
        .into_iter()
        .map(|(attempt_id, reason)| PassCommand::Retire { attempt_id, reason })
        .collect();
    for (pool, need) in needs {
        if need.surplus == 0 && need.surplus_waiting == 0 {
            memory.surplus_since.remove(pool);
            continue;
        }
        let since = *memory.surplus_since.entry(pool.clone()).or_insert(now);
        if now.get().saturating_sub(since.get()) < settings.hysteresis.get() {
            continue;
        }
        for (candidates, surplus) in [
            (&mut waiting, need.surplus_waiting),
            (&mut surplus_candidates, need.surplus),
        ] {
            let mut candidates = candidates.remove(pool).unwrap_or_default();
            candidates.sort();
            let take = usize::try_from(surplus).unwrap_or(usize::MAX);
            for (_, attempt_id) in candidates.into_iter().rev().take(take) {
                out.push(PassCommand::Retire {
                    attempt_id,
                    reason: RetireReason::Surplus,
                });
            }
        }
    }
    for attempt_id in surplus_runners(&idle, needs, now, settings, memory) {
        memory.asked.insert(attempt_id, now);
        out.push(PassCommand::Retire {
            attempt_id,
            reason: RetireReason::Surplus,
        });
    }
    out
}

/// Notes every runner whose retirement is pending as asked now, so the wait runs from the last
/// pass that saw the request rather than from the one that made it, and forgets the attempts that
/// hold no lease any more.
fn note_pending(hosts: &[HostView], now: Millis, memory: &mut PassMemory) {
    let leases = || hosts.iter().flat_map(|h| &h.leases);
    let live: BTreeSet<AttemptId> = leases().map(|l| l.attempt_id).collect();
    memory.asked.retain(|attempt, _| live.contains(attempt));
    for lease in leases().filter(|l| l.retiring) {
        memory.asked.insert(lease.attempt_id, now);
    }
}

/// Whether the runner of `attempt_id` was asked to retire less than [`Settings::busy_retry`] ago.
/// One that still listens with nothing pending was answered busy (I21): asking it again before
/// its job may be over only repeats the answer, and while a run stops the commit of each answer
/// starts a pass, so the requests would follow each other in a loop (CP-12). Pinned by
/// `tests/reconcile.rs::should_ask_a_listening_runner_again_only_after_the_wait_when_its_retirement_was_withdrawn`.
/// The clock is the wall's: a time later than `now` says it was set back, and counts as over, so
/// the wait never lasts as long as the step (pinned by
/// `tests/reconcile.rs::should_ask_again_when_the_clock_was_set_back_during_the_wait`).
fn rests(memory: &PassMemory, attempt_id: AttemptId, now: Millis, settings: Settings) -> bool {
    memory
        .asked
        .get(&attempt_id)
        .and_then(|at| now.get().checked_sub(at.get()))
        .is_some_and(|waited| waited < settings.busy_retry.get())
}

/// Puts back into `memory`, a pass's, what the memory `before` it said of `attempt_id`: the pass
/// planned its retirement and the save did not decide it, or the attempt refused it, so nobody was
/// asked. A surplus runner has not begun to wait again (its time was dropped), and no wait after an answer began. Pinned
/// by `crates/mayfly-control/tests/store/activation.rs::should_retire_the_surplus_runner_at_the_next_pass_when_its_retirement_met_a_conflict`
/// and `tests/reconcile.rs::should_ask_again_at_once_when_the_retirement_was_not_decided`; a
/// refusal by `mayfly-control`'s
/// `tests/store/activation/busy.rs::should_ask_at_every_pass_when_the_attempt_refuses_the_retirement`.
pub fn not_asked(memory: &mut PassMemory, before: &PassMemory, attempt_id: AttemptId) {
    if let Some(first) = before.idle_since.get(&attempt_id) {
        memory.idle_since.insert(attempt_id, *first);
    }
    match before.asked.get(&attempt_id) {
        Some(at) => memory.asked.insert(attempt_id, *at),
        None => memory.asked.remove(&attempt_id),
    };
}

/// The listening runners (`idle`, per pool) whose surplus lasted the hysteresis, at most the
/// pool's `surplus_runners`, the longest first (CP-11, U6). Each is timed from the pass that first
/// saw it listening in a pool with a surplus; the time is dropped once either ends, and once its
/// retirement is planned, so a withdrawn one (a busy answer, I21) waits the hysteresis again; the
/// driver puts it back when the retirement was not decided ([`not_asked`]).
fn surplus_runners(
    idle: &BTreeMap<&PoolName, Vec<AttemptId>>,
    needs: &BTreeMap<PoolName, PoolNeed>,
    now: Millis,
    settings: Settings,
    memory: &mut PassMemory,
) -> Vec<AttemptId> {
    let mut since = BTreeMap::new();
    let mut out = Vec::new();
    for (pool, runners) in idle {
        let surplus = needs.get(*pool).map_or(0, |n| n.surplus_runners);
        if surplus == 0 {
            continue;
        }
        let mut lasted = Vec::new();
        for attempt_id in runners {
            let first = memory.idle_since.get(attempt_id).copied().unwrap_or(now);
            since.insert(*attempt_id, first);
            if now.get().saturating_sub(first.get()) >= settings.hysteresis.get() {
                lasted.push((first, *attempt_id));
            }
        }
        lasted.sort_unstable();
        let take = usize::try_from(surplus).unwrap_or(usize::MAX);
        for (_, attempt_id) in lasted.into_iter().take(take) {
            since.remove(&attempt_id);
            out.push(attempt_id);
        }
    }
    memory.idle_since = since;
    out
}

/// The pass of terminal mode's graceful stop (RT-05a, RT-05b, ADR 0031 amended): `plan` over
/// `inputs` with `host` planned as draining: its gate closed (nothing reserved, started or granted
/// there), its unstarted reservations released, its prepared, granted and listening attempts
/// retired `drain`. For a listening one that is a request: GitHub removes its runner before the VM
/// stops, or answers busy and both stay (P11, I21), asked again only after
/// [`Settings::busy_retry`]. An attempt still preparing or activating finishes that step first and
/// is retired by a later pass; a busy one is waited for. `CompleteHostDrain` is dropped, since the
/// host's own stream does not drain. A host whose stream drains already (an operator's `host
/// drain`) is planned as its stream says, P23 unchanged. `formal/recovery.qnt`'s `STOP_RETIRES`
/// and `stopDeregisterWith`. Pinned by
/// `tests/reconcile.rs::should_retire_every_attempt_without_a_job_when_the_run_stops`.
#[must_use]
pub fn stopping_pass(plan: fn(&PassInputs) -> Pass, inputs: &PassInputs, host: &HostId) -> Pass {
    let Some(view) = inputs.hosts.iter().find(|h| &h.host_id == host) else {
        return plan(inputs);
    };
    if view.draining {
        return plan(inputs);
    }
    let mut stopped = inputs.clone();
    for h in stopped.hosts.iter_mut().filter(|h| &h.host_id == host) {
        h.draining = true;
        h.admission_open = false;
    }
    let mut pass = plan(&stopped);
    pass.commands.retain(|c| match c {
        PassCommand::CompleteHostDrain { host_id } => host_id != host,
        PassCommand::ApplyCapacity { .. }
        | PassCommand::ReserveSlot { .. }
        | PassCommand::Start { .. }
        | PassCommand::Activate { .. }
        | PassCommand::Retire { .. }
        | PassCommand::ReleaseSlot { .. }
        | PassCommand::CompletePoolDrain { .. } => true,
    });
    pass
}

/// How many more runners [`demand::runner_may_start`] lets the pool start beside its `idle`
/// ones: none without a scale set (ADR 0090: a runner starts only for a job its scale set
/// classified trusted). The pool's own mode closes it as its wire mode would (a paused or
/// draining pool starts nothing even before its scale set holds the new input).
fn trusted_room(pool: &PoolView, need: &PoolNeed) -> u32 {
    let Some(scale_set) = pool.scale_set else {
        return 0;
    };
    let mode = match scale_set.capacity.mode {
        WireMode::Open => wire_mode(pool.mode, false),
        held @ (WireMode::Paused | WireMode::Draining | WireMode::SafeMode) => held,
    };
    let idle = need
        .runners
        .activating
        .saturating_add(need.runners.listening);
    let mut room: u32 = 0;
    while room < need.shortfall
        && demand::runner_may_start(&demand::RunnerGate {
            mode,
            active: scale_set.active,
            waiting: scale_set.waiting,
            idle: idle.saturating_add(room),
        })
    {
        room = room.saturating_add(1);
    }
    room
}

/// Whether `pool`'s terms are open on `host`: as the host applied them, and its breaker not
/// tripped since (CP-06d).
fn terms_open(host: &HostView, pool: &PoolView) -> bool {
    !pool.tripped && host.terms.get(&pool.pool).is_some_and(|t| t.open)
}

/// Whether `host` would grant a lease of `pool` now, as `Host` decides it (I08, I26): its gate
/// open (no drain, no closing cause) and the pool's terms open there ([`terms_open`]), and the
/// pool admitting.
/// The pass plans no grant the host would refuse; a grant the host refuses after all (its
/// read was behind) leaves the attempt Prepared for the next pass. A reservation is started
/// only where this holds too (CP-10): a VM is not cloned where nothing new would be admitted.
fn grantable(host: &HostView, pool: &PoolView) -> bool {
    !host.draining && host.admission_open && terms_open(host, pool) && admits(pool.mode)
}

/// Whether `host`'s report would admit a VM holding `holds` if no other lease were there
/// (CP-16). `false` when a dimension the VM needs delivers nothing (pressure, or an unknown one)
/// or less than the VM: a clone needs no memory, so the data plane would make it and then refuse
/// its start. The other leases are not counted: this one's room was given at its reservation.
/// Pinned by
/// `tests/reconcile.rs::should_start_no_reservation_when_the_hosts_report_admits_no_vm_of_its_size`.
fn has_room_at_all(host: &HostView, holds: Footprint) -> bool {
    host.report.is_some_and(|r| {
        let limit = capacity::admissible(&r.capacity, host.reserves);
        capacity::fit(limit, Footprint::ZERO, holds).is_ok()
    })
}

/// P2's driver (CP-10): every lease with no `AttemptStarted` yet whose host would admit for its
/// pool now ([`grantable`]), that no data-plane refusal holds (each start there would
/// spend its attempt's tries on the same refusal in milliseconds) nor holds back for this pool
/// ([`vms_to_try`]), whose report still admits a VM
/// of its size ([`has_room_at_all`]), and whose pin's base is materialised there
/// ([`placed_on`]), unless this pass releases it. Anything else waits: a
/// newer report or a placement that moves kicks the next pass, and the start grace releases a
/// lease that never starts. Pinned by
/// `tests/reconcile.rs::should_start_no_reservation_on_a_host_when_a_refusal_holds_it_until_a_newer_report`.
fn starts(
    hosts: &[HostView],
    pool_of: &BTreeMap<&PoolName, &PoolView>,
    releases: &[PassCommand],
    memory: &PassMemory,
    now: Millis,
) -> Vec<PassCommand> {
    let released: BTreeSet<AttemptId> = releases
        .iter()
        .filter_map(|c| match c {
            PassCommand::ReleaseSlot { attempt_id, .. } => Some(*attempt_id),
            PassCommand::ApplyCapacity { .. }
            | PassCommand::ReserveSlot { .. }
            | PassCommand::Start { .. }
            | PassCommand::Activate { .. }
            | PassCommand::Retire { .. }
            | PassCommand::CompleteHostDrain { .. }
            | PassCommand::CompletePoolDrain { .. } => None,
        })
        .collect();
    let mut out = Vec::new();
    for host in hosts
        .iter()
        .filter(|h| !memory.held.contains_key(&h.host_id))
    {
        let mut started: BTreeMap<&PoolName, u32> = BTreeMap::new();
        for lease in &host.leases {
            let Some(pool) = pool_of.get(&lease.pool) else {
                continue;
            };
            let started = started.entry(&lease.pool).or_default();
            if lease.stage == RunnerStage::NotStarted
                && !lease.quarantined
                && !released.contains(&lease.attempt_id)
                && grantable(host, pool)
                && vms_to_try(memory, host, pool, now).is_none_or(|n| *started < n)
                && has_room_at_all(host, lease.holds)
                && placed_on(pool, host)
            {
                *started += 1;
                out.push(PassCommand::Start {
                    host_id: host.host_id.clone(),
                    attempt_id: lease.attempt_id,
                });
            }
        }
    }
    out
}

/// A prepared attempt a pass may grant: when it became Prepared, the attempt, its host.
type Candidate<'h> = (Option<Millis>, AttemptId, &'h HostId);

/// P9 (CP-09): every granted lease whose attempt has not begun its activation, then per pool
/// the oldest prepared attempts of its current pin on a host that would grant them
/// ([`grantable`]), within the shortfall and the room [`trusted_room`] leaves. Never for a
/// retiring, quarantined or replaced-image attempt.
fn activations(
    hosts: &[HostView],
    pool_of: &BTreeMap<&PoolName, &PoolView>,
    needs: &BTreeMap<PoolName, PoolNeed>,
) -> Vec<PassCommand> {
    let mut resumed = Vec::new();
    let mut candidates: BTreeMap<&PoolName, Vec<Candidate<'_>>> = BTreeMap::new();
    for host in hosts {
        for lease in &host.leases {
            let Some(pool) = pool_of.get(&lease.pool) else {
                continue;
            };
            if lease.quarantined || lease.retiring {
                continue;
            }
            match lease.stage {
                // a granted attempt in a drained scope is retired instead (`retirements`)
                RunnerStage::Granted if host.draining || drains(pool.mode) => {}
                RunnerStage::Granted => resumed.push(PassCommand::Activate {
                    host_id: host.host_id.clone(),
                    attempt_id: lease.attempt_id,
                }),
                RunnerStage::Prepared
                    if grantable(host, pool) && current_image(pool, lease.image.as_ref()) =>
                {
                    candidates.entry(&pool.pool).or_default().push((
                        lease.prepared_at,
                        lease.attempt_id,
                        &host.host_id,
                    ));
                }
                RunnerStage::NotStarted
                | RunnerStage::Preparing
                | RunnerStage::Prepared
                | RunnerStage::Activating
                | RunnerStage::Listening
                | RunnerStage::Busy
                | RunnerStage::Ending
                | RunnerStage::Gone(..)
                | RunnerStage::Quarantined => {}
            }
        }
    }
    let mut out = resumed;
    for (pool, mut prepared) in candidates {
        let (Some(view), Some(need)) = (pool_of.get(pool), needs.get(pool)) else {
            continue;
        };
        // the oldest first; an instant not known sorts last, then by attempt id
        prepared.sort_by_key(|(at, attempt, _)| (at.is_none(), *at, *attempt));
        let take = usize::try_from(trusted_room(view, need)).unwrap_or(usize::MAX);
        for (_, attempt_id, host_id) in prepared.into_iter().take(take) {
            out.push(PassCommand::Activate {
                host_id: host_id.clone(),
                attempt_id,
            });
        }
    }
    out
}

/// Cleanup: releases on evidence and of reservations never started, then drain completions.
fn cleanup(
    hosts: &[HostView],
    pools: &[&PoolView],
    now: Millis,
    settings: Settings,
    memory: &mut PassMemory,
) -> (Vec<PassCommand>, Vec<PassCommand>) {
    let mut out = Vec::new();
    let mut completions = Vec::new();
    let mut unstarted = BTreeSet::new();
    for host in hosts {
        for lease in &host.leases {
            let evidence = match lease.stage {
                RunnerStage::Gone(evidence) => Some(evidence),
                RunnerStage::NotStarted => {
                    unstarted.insert(lease.attempt_id);
                    let since = *memory
                        .unstarted_since
                        .entry(lease.attempt_id)
                        .or_insert(now);
                    // a draining host starts nothing, so waiting out the grace only delays its
                    // drain (and terminal mode's stop, RT-05a)
                    let late = host.draining
                        || now.get().saturating_sub(since.get()) >= settings.start_grace.get();
                    (late && !lease.quarantined).then_some(ReleaseEvidence::AttemptNeverStarted)
                }
                RunnerStage::Preparing
                | RunnerStage::Prepared
                | RunnerStage::Granted
                | RunnerStage::Activating
                | RunnerStage::Listening
                | RunnerStage::Busy
                | RunnerStage::Ending
                | RunnerStage::Quarantined => None,
            };
            if let Some(evidence) = evidence {
                out.push(PassCommand::ReleaseSlot {
                    host_id: host.host_id.clone(),
                    attempt_id: lease.attempt_id,
                    evidence,
                });
            }
        }
        if host.draining && host.leases.is_empty() {
            completions.push(PassCommand::CompleteHostDrain {
                host_id: host.host_id.clone(),
            });
        }
    }
    memory
        .unstarted_since
        .retain(|attempt, _| unstarted.contains(attempt));
    for pool in pools {
        let draining = match pool.mode {
            PoolMode::Draining => true,
            PoolMode::Unconfigured
            | PoolMode::Active
            | PoolMode::Paused
            | PoolMode::Drained
            | PoolMode::Decommissioned => false,
        };
        let leased = hosts
            .iter()
            .flat_map(|h| &h.leases)
            .any(|l| l.pool == pool.pool);
        if draining && !leased {
            completions.push(PassCommand::CompletePoolDrain {
                pool: pool.pool.clone(),
            });
        }
    }
    (out, completions)
}
