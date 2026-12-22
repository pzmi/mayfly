//! Demand (plan §7.2, `doc/domain-model.md` §6.1): pure functions over a scale set's latest
//! statistics, its capacity input and its offers. The `ScaleSet` aggregate ([`crate::scaleset`])
//! calls them inside `decide`; the listener (GH-04) and the reconciler (CP-03) call them too, so
//! the rules have one implementation.
//!
//! - [`desired`]: `min(deliverable, totalAssignedJobs)`. There is no registered standby (ADR
//!   0028); job messages are never counted (a batch holds at most 50, so a backlog is truncated:
//!   mutant 5) and `totalRunningJobs` is never added (it is part of `totalAssignedJobs` already:
//!   mutant 6). Pinned by
//!   `tests/demand.rs::should_take_demand_from_statistics_when_a_batch_shows_fewer_jobs_than_assigned`
//!   and `tests/demand.rs::should_not_add_running_jobs_when_desired_is_computed`. It is what the
//!   scale set's events journal; it starts no VM (CP-11), since it counts refused jobs and jobs
//!   not classified yet.
//! - [`jobs_waiting`]: what the reconciler starts VMs and runners for (CP-11, ADR 0090): the jobs
//!   classified trusted that wait for a runner, never more than `totalAssignedJobs`.
//! - [`shortfall`]: the VMs the reconciler still has to start for them; a Prepared VM serves it
//!   first and is not counted as a runner (mutant 11, `tests/demand.rs::should_not_count_prepared_vms_when_the_shortfall_is_computed`),
//!   and a busy runner serves none of them.
//! - [`wire_max`]: the `maxCapacity` header of every poll (ADR 0029): the capacity policy's
//!   reported max while open or paused (paused, it reports only live runners), 0 while draining or
//!   in safe mode (`tests/demand.rs::should_send_zero_when_draining_or_in_safe_mode`); while a
//!   refusal sink is up, pinned at the assigned count (ADR 0090).
//! - [`classify_assigned`] and [`runner_may_start`] (github.com, ADR 0090 with its 2026-11-12
//!   amendment): a `JobAssigned` is classified from its workflow run's lookup against the pool's
//!   [`TrustPolicy`], and a runner starts only for a job classified trusted that waits for one.
//! - [`trust`] and [`admits`]: the offer's trust class (ADR 0027) and whether the pool's tier
//!   takes it (I32).
//! - [`decide_offer`] and [`plan_acquire`]: `PlanAcquire`. In order: an offer the pool's tier does
//!   not admit is declined (I32: `tier` for an untrusted trigger, `unclassifiable` for one the
//!   classifier cannot tell, A5); a request id already reserved is never reserved again; nothing
//!   is acquired while paused, draining or in safe mode (ADR 0029), nor while the session is
//!   degraded or closing ([`Budget::frozen`], P21); otherwise it is acquired only
//!   while the assigned jobs plus every open reservation stay below deliverable (I23, mutant 19:
//!   `tests/demand.rs::should_acquire_only_while_assigned_is_below_deliverable_when_offers_exceed_it`).
//!
//! The model is `formal/scaleset.qnt` (`desiredOf`, `wireMax`, `offerStep`, `lookupRun`,
//! `vmMayStart`).
//!
//! **Assumptions** where `doc/github-scaleset.md` marks a fact client-assumed or [open: HW-02]
//! (§12), each on the safe side and named in the model:
//!
//! - **A2** (§12 items 2 and 3): whether a message's `totalAssignedJobs` already counts the jobs
//!   mayfly acquired since is not known. The budget therefore counts every open reservation on
//!   top of it ([`Budget::reserved`]): a job may be counted twice (mayfly acquires less until its
//!   `JobStarted` releases the reservation), never once too few (mayfly never holds a job it
//!   cannot serve, I23). When the capture shows that a message's statistics count the jobs its
//!   `JobAssigned` items name, a reservation can be released on `JobAssigned` instead.
//! - **A5** (§12 items 1 and 8): which `eventName` values offers carry, and whether they carry
//!   one at all, comes from real payloads only. An offer whose event name is missing or not in
//!   [`EventName`] is unclassifiable and declined (ADR 0027): until the capture lists the values,
//!   mayfly fails closed and acquires nothing it cannot classify.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::attempt::RunnerRequestId;
use crate::pool::TrustTier;

/// A scale set's statistics as GitHub reports them with a session and with every message
/// (`doc/github-scaleset.md` §2, §5). Every field is kept so the journal shows what GitHub said;
/// only `total_assigned_jobs` is read, by [`desired`] and as the ceiling of [`jobs_waiting`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Statistics {
    /// `totalAvailableJobs`.
    pub total_available_jobs: u32,
    /// `totalAcquiredJobs`.
    pub total_acquired_jobs: u32,
    /// `totalAssignedJobs`: jobs waiting for a runner and jobs running, refused ones
    /// included: what GitHub asks for, not what VMs are started for ([`jobs_waiting`]).
    pub total_assigned_jobs: u32,
    /// `totalRunningJobs`: part of `total_assigned_jobs`, never added to it.
    pub total_running_jobs: u32,
    /// `totalRegisteredRunners`.
    pub total_registered_runners: u32,
    /// `totalBusyRunners`.
    pub total_busy_runners: u32,
    /// `totalIdleRunners`.
    pub total_idle_runners: u32,
}

/// The pool's mode as the capacity input carries it: what the scale set tells GitHub and whether
/// it acquires (ADR 0029). No mode closes the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireMode {
    /// Admitting: send the reported max, acquire within the budget.
    Open,
    /// Paused: send the live runners (the capacity policy's reported max), acquire nothing.
    Paused,
    /// Draining: send 0, acquire nothing.
    Draining,
    /// Safe mode with a writable journal: send 0, acquire nothing, ack only recorded messages.
    /// (With an unwritable journal nothing is recorded and the listener stops polling.)
    SafeMode,
}

/// The per-scale-set capacity input of the capacity policy (`capacity::plan`, I24): the pool's
/// deliverable carve-out and reported max, with the revision that orders inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    /// Increases with every input; an older one is refused.
    pub revision: u64,
    /// Runners the pool can deliver ([`crate::capacity::PoolCapacity::deliverable`]).
    pub deliverable: u32,
    /// The capacity policy's `reported_max` (≤ deliverable).
    pub reported_max: u32,
    /// The pool's mode.
    pub mode: WireMode,
}

impl Capacity {
    /// The input before any: nothing deliverable, nothing reported, so nothing is acquired.
    pub const NONE: Self = Self {
        revision: 0,
        deliverable: 0,
        reported_max: 0,
        mode: WireMode::Open,
    };
}

/// `desired = min(deliverable, totalAssignedJobs)` (plan §7.2, ADR 0028): the count every
/// `MessageRecorded`, `SessionOpened` and `CapacityApplied` journals. What GitHub says it assigned,
/// refused jobs included, so no VM is started from it: that is [`jobs_waiting`] (CP-11).
#[must_use]
pub const fn desired(statistics: &Statistics, deliverable: u32) -> u32 {
    if statistics.total_assigned_jobs < deliverable {
        statistics.total_assigned_jobs
    } else {
        deliverable
    }
}

/// The pool's runners as the reconciler counts them for [`shortfall`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunnerCounts {
    /// Attempts activating (granted, minting or delivering a JIT config).
    pub activating: u32,
    /// Runners online and idle.
    pub listening: u32,
    /// Runners running a job.
    pub busy: u32,
    /// Prepared VMs: booted, unregistered, holding no secret (ADR 0028). They serve a shortfall
    /// first and are not runners.
    pub prepared: u32,
}

/// The jobs the reconciler starts VMs and runners for (plan §7.2, CP-11): `trusted`, those
/// classified trusted that wait for a runner (`ScaleSetState::waiting`: on GHES the acquired
/// offers), so a refused job or one not classified yet starts nothing.
///
/// `assigned`, the latest `totalAssignedJobs`, is a ceiling and never a source: a job whose
/// `JobCompleted` GitHub never delivered (its message expired while the daemon was down), or
/// delivered without a job key, stays `trusted` on the stream, and without the ceiling would hold
/// a VM for ever. The ceiling is a bound, not a repair: such a job still counts while GitHub
/// counts any other job, so a pool that is never quiet can keep one listening runner too many for
/// each of them (`doc/tasks.md`, CP-13). Pinned by
/// `tests/demand.rs::should_count_only_trusted_jobs_within_the_assigned_count_when_demand_is_computed`.
#[must_use]
pub const fn jobs_waiting(trusted: u32, assigned: Option<u32>) -> u32 {
    match assigned {
        Some(assigned) if trusted < assigned => trusted,
        Some(assigned) => assigned,
        None => 0,
    }
}

/// `shortfall = max(0, jobs − (Activating + Listening))` (plan §7.2), over [`jobs_waiting`]: each
/// idle runner serves one of them. A busy runner serves none, since its job left them when it
/// started. Pinned by
/// `tests/demand.rs::should_not_subtract_busy_runners_when_the_shortfall_is_computed`.
#[must_use]
pub const fn shortfall(jobs: u32, runners: &RunnerCounts) -> u32 {
    jobs.saturating_sub(runners.activating.saturating_add(runners.listening))
}

/// The `maxCapacity` sent on every poll (ADR 0029, I07, I24). `sink_pin` is the assigned count
/// of the latest statistics while a refusal sink is up (ADR 0090, amended 2026-11-12): the wire
/// max is pinned at it, never above the reported max, so GitHub assigns nothing new the sink could
/// take (`formal/scaleset.qnt`'s `wireMax`; pinned by
/// `tests/demand.rs::should_pin_the_wire_max_at_the_assigned_count_when_a_sink_is_up`).
#[must_use]
pub const fn wire_max(capacity: &Capacity, sink_pin: Option<u32>) -> u32 {
    match capacity.mode {
        WireMode::Open | WireMode::Paused => match sink_pin {
            Some(assigned) if assigned < capacity.reported_max => assigned,
            Some(_) | None => capacity.reported_max,
        },
        WireMode::Draining | WireMode::SafeMode => 0,
    }
}

/// An offer's or a workflow run's `eventName`, as the GitHub ACL maps it (A5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventName {
    /// `push`.
    Push,
    /// `pull_request`: trusted only under GitHub's fork-approval settings, which the
    /// documentation requires (ADR 0027).
    PullRequest,
    /// `pull_request_target`: runs with the base repository's secrets on a fork's request.
    PullRequestTarget,
    /// `workflow_dispatch`.
    WorkflowDispatch,
    /// `schedule`.
    Schedule,
    /// `merge_group`.
    MergeGroup,
    /// `release`.
    Release,
    /// `workflow_run`: triggered by another workflow, possibly a fork's.
    WorkflowRun,
    /// `issue_comment`: triggered by anyone who can comment.
    IssueComment,
    /// Missing, or a value not listed here.
    Unknown,
}

impl EventName {
    /// GitHub's name of the event (`pull_request`), `unknown` for [`EventName::Unknown`]: the
    /// `event` field of the `job_refused` log and the configuration's `allowed_events` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::PullRequest => "pull_request",
            Self::PullRequestTarget => "pull_request_target",
            Self::WorkflowDispatch => "workflow_dispatch",
            Self::Schedule => "schedule",
            Self::MergeGroup => "merge_group",
            Self::Release => "release",
            Self::WorkflowRun => "workflow_run",
            Self::IssueComment => "issue_comment",
            Self::Unknown => "unknown",
        }
    }
}

/// A `JobAvailable` offer, as the ACL hands it to the domain: the request id and what trust
/// classification reads. Its strings never reach the domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    /// The job's `runnerRequestId`.
    pub request_id: RunnerRequestId,
    /// What triggered the workflow.
    pub event_name: EventName,
}

/// An offer's trust class (ADR 0027).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustClass {
    /// A trusted trigger.
    Trusted,
    /// `pull_request_target`, `workflow_run` or `issue_comment`.
    Untrusted,
    /// The classifier cannot tell (A5).
    Unclassifiable,
}

/// Classifies an offer (pinned by
/// `tests/demand.rs::should_decline_untrusted_and_unclassifiable_offers_when_the_pool_is_trusted`).
#[must_use]
pub const fn trust(offer: &Offer) -> TrustClass {
    match offer.event_name {
        EventName::Push
        | EventName::PullRequest
        | EventName::WorkflowDispatch
        | EventName::Schedule
        | EventName::MergeGroup
        | EventName::Release => TrustClass::Trusted,
        EventName::PullRequestTarget | EventName::WorkflowRun | EventName::IssueComment => {
            TrustClass::Untrusted
        }
        EventName::Unknown => TrustClass::Unclassifiable,
    }
}

/// Whether a pool of `tier` takes an offer of `class` (I32).
#[must_use]
pub const fn admits(tier: TrustTier, class: TrustClass) -> bool {
    match (tier, class) {
        (TrustTier::Trusted, TrustClass::Trusted) => true,
        (TrustTier::Trusted, TrustClass::Untrusted | TrustClass::Unclassifiable) => false,
    }
}

/// Why an offer was not acquired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeclineReason {
    /// Assigned plus open reservations reached deliverable (I23).
    NoCapacity,
    /// The pool's tier does not admit its trigger (I32).
    Tier,
    /// Its trigger is missing or unknown, so it cannot be classified (A5, ADR 0027); declined
    /// apart from `Tier` so the operator can tell a payload not yet server-observed from an
    /// untrusted trigger. Pinned by
    /// `tests/demand.rs::should_decline_untrusted_and_unclassifiable_offers_when_the_pool_is_trusted`.
    Unclassifiable,
    /// The pool is paused, draining or in safe mode (ADR 0029), or the session is degraded or
    /// closing ([`Budget::frozen`]).
    Held,
    /// Its request id is reserved already: a redelivery, a second session's copy or a repeat
    /// offer is never reserved twice.
    AlreadyReserved,
}

/// One declined offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Declined {
    /// The job.
    pub request_id: RunnerRequestId,
    /// Why.
    pub reason: DeclineReason,
}

/// What `PlanAcquire` reads besides the offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Budget {
    /// The pool's tier.
    pub tier: TrustTier,
    /// The capacity input's mode and deliverable.
    pub capacity: Capacity,
    /// The session plans nothing: it is degraded (minting frozen, P21) or closing.
    pub frozen: bool,
    /// The latest statistics' `totalAssignedJobs`; `None` before any statistics: nothing is
    /// acquired blind.
    pub assigned: Option<u32>,
    /// Every open reservation: planned and pending (`acquiring`) or acquired and unbound
    /// (`acquired`), counted on top of `assigned` (A2).
    pub reserved: BTreeSet<RunnerRequestId>,
}

/// What `PlanAcquire` does with one offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferDecision {
    /// Reserve it and acquire it.
    Acquire,
    /// Leave it.
    Decline(DeclineReason),
}

/// `PlanAcquire` for one offer against `budget` (I32, then no double reservation, then the
/// mode and the session, then I23). Pure; [`plan_acquire`] folds it over a batch.
#[must_use]
pub fn decide_offer(budget: &Budget, offer: &Offer) -> OfferDecision {
    let class = trust(offer);
    if !admits(budget.tier, class) {
        return OfferDecision::Decline(match class {
            TrustClass::Unclassifiable => DeclineReason::Unclassifiable,
            TrustClass::Trusted | TrustClass::Untrusted => DeclineReason::Tier,
        });
    }
    if budget.reserved.contains(&offer.request_id) {
        return OfferDecision::Decline(DeclineReason::AlreadyReserved);
    }
    if budget.frozen {
        return OfferDecision::Decline(DeclineReason::Held);
    }
    match budget.capacity.mode {
        WireMode::Open => {}
        WireMode::Paused | WireMode::Draining | WireMode::SafeMode => {
            return OfferDecision::Decline(DeclineReason::Held);
        }
    }
    let Some(assigned) = budget.assigned else {
        return OfferDecision::Decline(DeclineReason::NoCapacity);
    };
    let reserved = u32::try_from(budget.reserved.len()).unwrap_or(u32::MAX);
    if assigned.saturating_add(reserved) < budget.capacity.deliverable {
        OfferDecision::Acquire
    } else {
        OfferDecision::Decline(DeclineReason::NoCapacity)
    }
}

/// The plan of one batch of offers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AcquirePlan {
    /// The request ids to acquire, in offer order.
    pub acquire: Vec<RunnerRequestId>,
    /// The offers left, in offer order.
    pub declined: Vec<Declined>,
}

/// `PlanAcquire` (plan §7.2 step 2): every offer of a batch, in order, each acquired one counted
/// in the budget of the next.
#[must_use]
pub fn plan_acquire(budget: &Budget, offers: &[Offer]) -> AcquirePlan {
    let mut budget = budget.clone();
    let mut plan = AcquirePlan::default();
    for offer in offers {
        match decide_offer(&budget, offer) {
            OfferDecision::Acquire => {
                budget.reserved.insert(offer.request_id);
                plan.acquire.push(offer.request_id);
            }
            OfferDecision::Decline(reason) => plan.declined.push(Declined {
                request_id: offer.request_id,
                reason,
            }),
        }
    }
    plan
}

// ---- assigned jobs (github.com, ADR 0090) --------------------------------------------------

/// A workflow job's `jobId` as a `JobAssigned`, `JobStarted` or `JobCompleted` carries it: a
/// string at GitHub, length-bounded by the ACL and never interpolated (`doc/github-scaleset.md`
/// §4.3).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkflowJobId(pub String);

/// A workflow run's `workflowRunId`: the run the REST lookup reads (ADR 0090; that it is the
/// REST API's run is [open: HW-02, item 8]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkflowRunId(pub u64);

/// What identifies a job GitHub assigned to the scale set directly: `(jobId, workflowRunId)`,
/// never `runnerRequestId`, which is 0 on github.com (`doc/github-scaleset.md` §4.3).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct JobKey {
    /// `jobId`.
    pub job_id: WorkflowJobId,
    /// `workflowRunId`.
    pub run_id: WorkflowRunId,
}

/// A repository's full name, `owner/name`, as the ACL bounded it (for a `JobAssigned`,
/// `ownerName/repositoryName`). Never interpolated. The classification compares two names as
/// GitHub does, ignoring ASCII case ([`RepositoryName::same`]); `==` stays exact, for the
/// journal's own bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RepositoryName(pub String);

impl RepositoryName {
    /// Whether `other` names the same repository: GitHub's owner and repository names are
    /// case-insensitive (`Example-Org/App` is `example-org/app`), and both are ASCII. Pinned by
    /// `tests/demand.rs::should_compare_repositories_ignoring_case_when_an_assignment_is_classified`.
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(&other.0)
    }
}

/// A `JobAssigned` with what the classification reads from the message itself. A field the
/// message lacked is `None`, `Unknown` or empty, and the job is then unclassifiable (A5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssignedJob {
    /// The job.
    pub key: JobKey,
    /// `ownerName/repositoryName`.
    pub repository: Option<RepositoryName>,
    /// `eventName`.
    pub event_name: EventName,
    /// `requestLabels`.
    pub labels: Vec<String>,
}

/// What the workflow-run lookup (`GET /repos/{owner}/{repo}/actions/runs/{run_id}`, GH-10)
/// answered for a pending assignment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum RunLookup {
    /// The run's facts.
    Found(RunFacts),
    /// An error, a timeout, an absent run or a missing field: the job is refused (ADR 0090).
    Failed,
}

/// A workflow run's facts as the lookup decoded them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunFacts {
    /// `repository.full_name`: the base repository.
    pub repository: Option<RepositoryName>,
    /// `head_repository.full_name`: a fork's when it is not the base.
    pub head_repository: Option<RepositoryName>,
    /// `event`.
    pub event_name: EventName,
}

/// The pool's trust settings (GH-08's configuration, ADR 0090): what a looked-up assignment must
/// match to be trusted, and what happens to a refused one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustPolicy {
    /// The scale set's name: an assignment routed to it names it among its labels.
    pub scale_set_name: String,
    /// `allowed_repositories`: full names.
    pub allowed_repositories: BTreeSet<RepositoryName>,
    /// `allowed_events` (default [`TrustPolicy::default_events`]). `Unknown` is never trusted,
    /// listed or not: an event the ACL could not name is unclassifiable first.
    pub allowed_events: BTreeSet<EventName>,
    /// `cancel_refused_runs` (default false): a refused run is cancelled instead of sunk.
    pub cancel_refused_runs: bool,
}

impl TrustPolicy {
    /// The default `allowed_events` (owner, 2026-11-12, ADR 0090): `push`, `pull_request` from
    /// the base repository, `workflow_dispatch`, `schedule`, `merge_group`, `release`.
    #[must_use]
    pub fn default_events() -> BTreeSet<EventName> {
        [
            EventName::Push,
            EventName::PullRequest,
            EventName::WorkflowDispatch,
            EventName::Schedule,
            EventName::MergeGroup,
            EventName::Release,
        ]
        .into_iter()
        .collect()
    }
}

/// Why an assigned job was refused (`AssignedJobRefused{reason}`, ADR 0090).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// Its repository is not one of the pool's `allowed_repositories` (or no policy applies).
    RepositoryNotAllowed,
    /// Its event is not one of the pool's `allowed_events`.
    EventNotAllowed,
    /// Its run's head repository is not the base: a fork's.
    Fork,
    /// A field the classification needs is missing, unknown or contradicts the other source (A5).
    Unclassifiable,
    /// Its run could not be looked up.
    LookupFailed,
}

impl RefusalReason {
    /// Its journaled code (the serde form): the `reason` field of the `job_refused` log.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RepositoryNotAllowed => "repository_not_allowed",
            Self::EventNotAllowed => "event_not_allowed",
            Self::Fork => "fork",
            Self::Unclassifiable => "unclassifiable",
            Self::LookupFailed => "lookup_failed",
        }
    }
}

/// An assigned job's class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Classification {
    /// A runner may start for it.
    Trusted,
    /// No runner starts for it; it goes to a sink or is cancelled.
    Refused(RefusalReason),
}

/// Classifies an assignment from its message and its run's lookup (ADR 0090, owner 2026-11-11
/// and 2026-11-12; `formal/scaleset.qnt`'s `lookupRun` with `TRUST`). In order: a failed lookup
/// refuses; the repository must be known, agree between the message and the run, and be allowed;
/// names compare ignoring case, as GitHub's do; the labels must name the scale set; the message's and the run's event must both be known,
/// agree, and be allowed (a `JobAssigned` without an event name is unclassifiable, A5); the head repository must be known and be the
/// base. With no policy applied every job is refused (fail closed). Pinned by
/// `tests/demand.rs::should_trust_only_an_allowed_event_of_an_allowed_repository_when_an_assignment_is_classified`.
#[must_use]
pub fn classify_assigned(
    policy: Option<&TrustPolicy>,
    job: &AssignedJob,
    lookup: &RunLookup,
) -> Classification {
    let refuse = Classification::Refused;
    let run = match lookup {
        RunLookup::Found(run) => run,
        RunLookup::Failed => return refuse(RefusalReason::LookupFailed),
    };
    let (Some(repository), Some(base)) = (&job.repository, &run.repository) else {
        return refuse(RefusalReason::Unclassifiable);
    };
    if !repository.same(base) {
        return refuse(RefusalReason::Unclassifiable);
    }
    let Some(policy) = policy else {
        return refuse(RefusalReason::RepositoryNotAllowed);
    };
    if !policy.allowed_repositories.iter().any(|a| a.same(base)) {
        return refuse(RefusalReason::RepositoryNotAllowed);
    }
    if !job.labels.contains(&policy.scale_set_name) {
        return refuse(RefusalReason::Unclassifiable);
    }
    let unknown = job.event_name == EventName::Unknown || run.event_name == EventName::Unknown;
    if unknown || job.event_name != run.event_name {
        return refuse(RefusalReason::Unclassifiable);
    }
    if !policy.allowed_events.contains(&run.event_name) {
        return refuse(RefusalReason::EventNotAllowed);
    }
    match &run.head_repository {
        None => refuse(RefusalReason::Unclassifiable),
        Some(head) if !head.same(base) => refuse(RefusalReason::Fork),
        Some(_) => Classification::Trusted,
    }
}

/// What [`runner_may_start`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunnerGate {
    /// The pool's wire mode.
    pub mode: WireMode,
    /// The scale set's session is active (not degraded, closing or absent).
    pub active: bool,
    /// Jobs waiting for a runner that mayfly classified trusted: acquired offers (GHES) and
    /// assignments whose lookup classified them trusted (github.com).
    pub waiting: u32,
    /// Runners mayfly started that have no job yet.
    pub idle: u32,
}

/// Whether the reconciler may start (and mint) one more runner for the scale set (ADR 0090; the
/// model's `vmMayStart`): only for a classified-trusted job that waits for one, more such jobs
/// than idle runners, while open and active. A refused or pending job holds nothing and backs
/// nothing (GH-00S). Pinned by
/// `tests/demand.rs::should_start_a_runner_only_for_a_trusted_job_when_one_waits`.
#[must_use]
pub const fn runner_may_start(gate: &RunnerGate) -> bool {
    let open = match gate.mode {
        WireMode::Open => true,
        WireMode::Paused | WireMode::Draining | WireMode::SafeMode => false,
    };
    open && gate.active && gate.idle < gate.waiting
}
