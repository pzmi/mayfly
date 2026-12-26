//! A fleet in a real `AggregateStore` over `MemoryJournal`, for the reconciler's component tests
//! and its seeded simulation (CP-03): hosts with capacity reports, pools with their scale sets
//! and terms, and a world that plays the other policies (P2, P4, P6, P15, P16), the data plane's
//! answers and GitHub's statistics, so a reconciler pass can be run against it step by step.
//!
//! [`simulate`] runs a seeded sequence of world steps and reconciler passes and checks, after
//! each step, the invariants the reconciler must keep (`doc/domain-model.md` §5.4): no slot
//! generation reused (I02), never allocated beyond the applied report (I03, computed here from
//! the raw report, the reserves and each lease's footprint, not through `HostState`'s own
//! arithmetic), the reconciler touches no VM and only attempts and leases the journal records
//! (I04), the reported max fits the deliverable and the carve-outs fit each host together (I07,
//! I24), nothing admitted on a draining host (I08), acquisition within the deliverable (I23),
//! nothing admitted while the gate or the pool's terms are closed (I26), nothing admitted for a
//! tripped breaker (I27), nothing reserved on a host held by a data-plane refusal until a newer
//! report, no VM without its lease (a slot released under a live VM: I33's precondition), no
//! reservation (P5, CP-11) beyond the pool's trusted waiting jobs and its `min_prepared`, no
//! grant (P9, CP-09) beyond a pool's shortfall or the room `demand::runner_may_start` leaves
//! beside its idle runners, and only of a Prepared attempt (racing passes and a lagging read
//! included: the grant's save reads what the pass read), and,
//! while the reconciler reads the journal's own rows, the `Host` never refuses a reservation
//! the pass planned for capacity: the plan and the report agree.
//!
//! The world plays what the reconciler does not control: the data plane's real capacity
//! ([`World::drift`], reported later or never), its `insufficient_resources` refusal of a clone
//! that does not fit that capacity, `target_absent` answers that record a vanished VM (ADR
//! 0066's replacement path), pool drains and resumes, image pin changes, host drains, the gate,
//! the breaker (whose trip the hosts learn only some steps later, [`World::tell_hosts`]) and
//! quarantines. Every run begins with the same scripted steps, whatever its seed: a breaker trips
//! while a trusted job waits, and a pass runs before the hosts are told ([`scripted_step`]).
//! It also plays P17's placement of each pin on every host
//! ([`World::place`]: the placement stream driven to `Materialised` as the placement manager and
//! the data plane's answers would), so the reconciler's placement check admits the pool (CP-07);
//! a pin change is placed at once. [`SimOptions::lag`] makes the reconciler read the projections
//! as they were some steps before (a read model behind the journal), and [`SimOptions::plan`]
//! swaps the pure pass for a variant: the negative control that proves the checks are not
//! vacuous (`tests/store/reconciler.rs::should_find_violations_when_a_plan_ignores_admission`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Mutex, PoisonError};

use mayfly_control::delivery::Kicks;
use mayfly_control::journal::{
    ExpectedRevision, Journal, Payload, ProjectionName, StorageError, StreamId,
};
use mayfly_control::projection::control;
use mayfly_control::projection::{
    ProjectionMeta, ProjectionSpec, ProjectionStore, StreamRows, views,
};
use mayfly_control::reconciler::{PassReport, Reconciler, ReconcilerConfig};
use mayfly_control::store::{
    AggregateStore, Clock, NoNotifier, Outcome, Rng, SaveError, SaveRequest, stream_of,
};
use mayfly_control_domain::attempt::RunnerRequestId;
use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptState, DirectiveTag, Fact, GuestFacts, GuestOs, Observation,
    Phase, QuarantineReason, RefusalReason, RetireReason, SagaStep, Stage, StartAttempt, next_step,
};
use mayfly_control_domain::capacity::{self, Footprint, ReportedCapacity};
use mayfly_control_domain::demand::{
    AssignedJob, EventName, JobKey, Offer, RepositoryName, RunFacts, RunLookup, Statistics,
    TrustPolicy, WorkflowJobId, WorkflowRunId,
};
use mayfly_control_domain::host::{
    AdmissionCause, ApplyPoolTerms, Drain, Holds, Host, HostCommand, HostState, LeasePhase,
    ReleaseEvidence,
};
use mayfly_control_domain::image::RunnerVersion;
use mayfly_control_domain::placement::{
    ImagePlacement, PlacementCommand, PlacementPhase, placement_instance,
};
use mayfly_control_domain::pool::{
    ConfigurePool, Pool, PoolCommand, PoolMode, PoolState, TrustTier, terms,
};
use mayfly_control_domain::reconcile::{Pass, PassCommand, PassInputs, PolicyOf, plan_pass};
use mayfly_control_domain::registration::{JobResult, ScaleSetId};
use mayfly_control_domain::scaleset::{
    EnsureScaleSet, JobFact, MessageId, MessageItem, RecordMessage, ScaleSet, ScaleSetCommand,
    ScaleSetState, SessionId,
};
use mayfly_control_domain::{Actor, Aggregate, Command, Rejection};
use mayfly_domain::{
    AttemptId, CommandId, Deadline, DirectiveId, Epoch, EventId, Generation, HostId, ImageDigest,
    Millis, ObservationId, OwnedVmName, PoolName, ProviderInstanceId, Resources, Sample, Slot,
};

use crate::block_on;
use crate::clock::{FakeClock, SeededRng};
use crate::journal::MemoryJournal;

/// The store a fleet lives in.
pub type FleetStore = AggregateStore<MemoryJournal, FakeClock, SeededRng, NoNotifier>;

/// A GiB.
pub const GIB: u64 = 1 << 30;

/// The fleet's run epoch.
pub const EPOCH: Epoch = Epoch::new(1);

/// The instant the fleet's clock starts at.
pub const T0: Millis = Millis::new(1_700_000_000_000);

/// A store over `journal` with the control projections, reading `clock`.
///
/// # Panics
/// When the store cannot be built: the kit is wrong.
#[must_use]
pub fn store(journal: &MemoryJournal, clock: &FakeClock) -> FleetStore {
    AggregateStore::new::<mayfly_control_domain::ControlAggregates>(
        journal.clone(),
        clock.clone(),
        SeededRng::new(11),
        NoNotifier,
    )
    .unwrap_or_else(|e| panic!("{e}"))
    .with_projections(control().unwrap_or_else(|e| panic!("{e}")))
}

/// A report of `memory_gib` memory, 1 TiB of disk, `slots` VM slots and two macOS guests, with
/// `foreign_gib` of foreign memory.
#[must_use]
pub const fn report(memory_gib: u64, foreign_gib: u64, slots: u32) -> ReportedCapacity {
    ReportedCapacity {
        total: Resources::new(memory_gib * GIB, 1024 * GIB),
        foreign: Resources::new(foreign_gib * GIB, 0),
        base: Resources::new(0, 0),
        vm_slots: slots,
        foreign_vms: 0,
        macos_guests: 2,
        foreign_macos_guests: 0,
    }
}

/// A pool's shape in the fleet.
#[derive(Debug, Clone)]
pub struct PoolSpec {
    /// The pool.
    pub name: PoolName,
    /// Its guest OS.
    pub os: GuestOs,
    /// Memory per VM, GiB.
    pub memory_gib: u64,
    /// Its `max_running`.
    pub max_running: u32,
    /// Its `min_prepared`.
    pub min_prepared: u32,
    /// Its breaker threshold.
    pub breaker: u32,
}

/// The fleet's world: every command a policy other than the reconciler, the data plane or
/// GitHub would cause, issued through the store.
#[derive(Debug)]
pub struct World<'s> {
    store: &'s FleetStore,
    next: u128,
    hosts: Vec<HostId>,
    pools: Vec<PoolSpec>,
    message: u64,
    request: u64,
    report_id: BTreeMap<HostId, u64>,
    /// What each host's data plane really has: reported only by [`World::report`] and
    /// [`World::report_truth`].
    truth: BTreeMap<HostId, ReportedCapacity>,
    /// Every attempt started, in start order.
    started: Vec<AttemptId>,
    /// The hosts whose data plane refused a clone `insufficient_resources`, since last taken.
    refused_on: Vec<HostId>,
    /// The pools whose breaker tripped and whose hosts still hold the terms from before: P4's
    /// pass comes after the trip, not with it ([`World::tell_hosts`]).
    untold: BTreeSet<PoolName>,
}

/// How many steps of the simulation pass between two rounds of P4 for tripped pools.
const TERMS_EVERY: usize = 25;

fn pool_name(name: &str) -> PoolName {
    PoolName::new(name).unwrap_or_else(|e| panic!("{e}"))
}

fn session() -> SessionId {
    SessionId { high: 1, low: 1 }
}

impl<'s> World<'s> {
    /// An empty world over `store`.
    #[must_use]
    pub const fn new(store: &'s FleetStore) -> Self {
        Self {
            store,
            next: 1,
            hosts: Vec::new(),
            pools: Vec::new(),
            message: 0,
            request: 0,
            report_id: BTreeMap::new(),
            truth: BTreeMap::new(),
            started: Vec::new(),
            refused_on: Vec::new(),
            untold: BTreeSet::new(),
        }
    }

    /// The hosts registered.
    #[must_use]
    pub fn hosts(&self) -> &[HostId] {
        &self.hosts
    }

    /// The pools configured.
    #[must_use]
    pub fn pools(&self) -> &[PoolSpec] {
        &self.pools
    }

    fn mint(&mut self) -> CommandId {
        self.next += 1;
        CommandId::from_u128(0x5157_0000_0000 + self.next)
    }

    /// Saves `body` on `instance` of `A` as `actor`.
    ///
    /// # Panics
    /// When the store fails: the kit is wrong.
    pub fn command<A: Aggregate>(
        &mut self,
        instance: &str,
        actor: Actor,
        body: A::Body,
    ) -> Result<(), &'static str>
    where
        A::Body: Clone,
    {
        let command = Command::new(self.mint(), self.store.clock().now(), EPOCH, actor, body);
        match block_on(self.store.execute::<A>(SaveRequest::new(instance, command)))
            .unwrap_or_else(|e| panic!("{e}"))
        {
            Outcome::Accepted { .. } => Ok(()),
            Outcome::Refused { rejection, .. } => Err(rejection.code()),
        }
    }

    /// Registers `host` and applies its first report.
    pub fn register_host(&mut self, host: &str, capacity: ReportedCapacity) {
        let id = HostId::new(host).unwrap_or_else(|e| panic!("{e}"));
        let _ = self.command::<Host>(
            host,
            Actor::Startup,
            HostCommand::RegisterHost {
                reserves: Resources::new(0, 0),
            },
        );
        self.hosts.push(id.clone());
        self.report(&id, capacity);
        for pool in self.pools.clone() {
            if let Some(pin) = self.pool(&pool.name).image_pin {
                self.place(&pin);
            }
            self.apply_terms(&pool.name);
        }
    }

    /// P17, played: the placement of `digest` on every host driven to `Materialised` (request,
    /// pull, materialisation, each directive sent and answered), as the placement manager, the
    /// relay and the data plane's answers would. A placement already materialised records
    /// nothing (each later step is refused by the aggregate, harmlessly).
    pub fn place(&mut self, digest: &ImageDigest) {
        let actor = Actor::Automation {
            policy: "placement_manager",
        };
        for host in self.hosts.clone() {
            let instance = placement_instance(&host, digest);
            let _ = self.command::<ImagePlacement>(
                &instance,
                actor,
                PlacementCommand::RequestPlacement {
                    host_id: host.clone(),
                    digest: digest.clone(),
                    runner_version: RunnerVersion::new(2, 330, 0),
                },
            );
            for answer in [PlacementAnswer::Pulled, PlacementAnswer::Materialised] {
                let directive_id = DirectiveId::from_u128(self.mint().as_u128());
                let deadline = Deadline::after(self.store.clock().now(), Millis::new(3_600_000));
                if self
                    .command::<ImagePlacement>(
                        &instance,
                        actor,
                        PlacementCommand::IssueDirective {
                            directive_id,
                            deadline,
                            pins: Vec::new(),
                        },
                    )
                    .is_err()
                {
                    break;
                }
                let _ = self.command::<ImagePlacement>(
                    &instance,
                    actor,
                    PlacementCommand::RecordSent {
                        directive_id,
                        deadline,
                    },
                );
                let body = match answer {
                    PlacementAnswer::Pulled => PlacementCommand::RecordPulled { directive_id },
                    PlacementAnswer::Materialised => PlacementCommand::RecordMaterialised {
                        directive_id,
                        disk_bytes: None,
                    },
                };
                let _ = self.command::<ImagePlacement>(&instance, actor, body);
            }
        }
    }

    /// The data plane's capacity on `host` becomes `capacity` (foreign use grew or shrank), not
    /// reported yet.
    pub fn drift(&mut self, host: &HostId, capacity: ReportedCapacity) {
        self.truth.insert(host.clone(), capacity);
    }

    /// Reports what `host`'s data plane really has (P22).
    pub fn report_truth(&mut self, host: &HostId) {
        if let Some(capacity) = self.truth.get(host).copied() {
            self.report(host, capacity);
        }
    }

    /// The hosts whose data plane refused a clone `insufficient_resources` since the last call.
    pub fn take_refusals(&mut self) -> Vec<HostId> {
        std::mem::take(&mut self.refused_on)
    }

    /// Applies a newer capacity report on `host` (P22): what its data plane now has.
    pub fn report(&mut self, host: &HostId, capacity: ReportedCapacity) {
        self.truth.insert(host.clone(), capacity);
        let id = self.report_id.entry(host.clone()).or_insert(0);
        *id += 1;
        let report_id = *id;
        let _ = self.command::<Host>(
            host.as_str(),
            Actor::Automation { policy: "inbox" },
            HostCommand::RecordCapacityReport {
                report_id,
                capacity,
            },
        );
    }

    /// Configures `spec`, pins the sample image and places it on every host (P17,
    /// [`World::place`]), ensures its scale set and opens a session with no job assigned, then
    /// applies its terms on every host (P4).
    pub fn configure_pool(&mut self, spec: PoolSpec) {
        self.configure_unplaced(spec);
        self.place(&ImageDigest::sample());
    }

    /// [`World::configure_pool`] without the placement: the pin's base is on no host, so the
    /// reconciler admits nothing for the pool until a placement of it is materialised (CP-07).
    pub fn configure_unplaced(&mut self, spec: PoolSpec) {
        let pool = spec.name.clone();
        let _ = self.command::<Pool>(
            pool.as_str(),
            Actor::Operator { uid: 501 },
            PoolCommand::ConfigurePool(ConfigurePool {
                revision: 1,
                tier: TrustTier::Trusted,
                os: spec.os,
                vm_resources: Resources::new(spec.memory_gib * GIB, 50 * GIB),
                max_running: spec.max_running,
                min_prepared: Some(spec.min_prepared),
                breaker_threshold: spec.breaker,
                breaker_window: Millis::new(30 * 60_000),
            }),
        );
        let _ = self.command::<Pool>(
            pool.as_str(),
            Actor::Automation { policy: "image" },
            PoolCommand::PinImage {
                digest: ImageDigest::sample(),
                verified_ref: Some(EventId::from_u128(7)),
            },
        );
        let _ = self.command::<ScaleSet>(
            pool.as_str(),
            Actor::Startup,
            ScaleSetCommand::EnsureScaleSet(EnsureScaleSet {
                pool: pool.clone(),
                github_id: ScaleSetId(u64::try_from(self.pools.len()).unwrap_or(0) + 1),
                tier: TrustTier::Trusted,
            }),
        );
        let actor = Actor::Automation { policy: "listener" };
        let _ = self.command::<ScaleSet>(pool.as_str(), actor, ScaleSetCommand::BeginOpen);
        let _ = self.command::<ScaleSet>(
            pool.as_str(),
            actor,
            ScaleSetCommand::RecordSessionOpened {
                session_id: session(),
                statistics: Statistics::default(),
            },
        );
        self.pools.push(spec);
        self.apply_terms(&pool);
    }

    /// P4 for every pool whose breaker tripped since the last call: until then its hosts hold
    /// open terms, and only the pass's own read of the breaker keeps I27 (CP-06d).
    pub fn tell_hosts(&mut self) {
        for pool in std::mem::take(&mut self.untold) {
            self.apply_terms(&pool);
        }
    }

    /// Trips the breaker of the pool's pin by counted failures, and tells no host
    /// ([`World::tell_hosts`]).
    ///
    /// # Panics
    /// When the pool has no pin, or the failures do not trip its breaker.
    pub fn trip_breaker(&mut self, pool: &PoolName) {
        let digest = self
            .pool(pool)
            .image_pin
            .unwrap_or_else(|| panic!("{pool} has no pinned image"));
        let mut n: u128 = 0;
        while !tripped(&self.pool(pool)) {
            n += 1;
            assert!(n <= 10, "the breaker of {pool} never tripped");
            let failure = PoolCommand::CountAttemptFailure {
                attempt_id: AttemptId::from_u128(0xF000 + n),
                digest: digest.clone(),
                stage: Stage::Clone,
                at: self.store.clock().now(),
            };
            self.command::<Pool>(
                pool.as_str(),
                Actor::Automation { policy: "breaker" },
                failure,
            )
            .unwrap_or_else(|e| panic!("{e}"));
        }
        self.untold.insert(pool.clone());
    }

    /// An operator's reset of the breaker of the pool's pin, and P4's pass after it.
    pub fn reset_breaker(&mut self, pool: &PoolName) {
        let digest = self
            .pool(pool)
            .image_pin
            .unwrap_or_else(ImageDigest::sample);
        let _ = self.command::<Pool>(
            pool.as_str(),
            Actor::Operator { uid: 501 },
            PoolCommand::ResetBreaker { digest },
        );
        self.apply_terms(pool);
    }

    /// P4: the pool's current terms on every host.
    pub fn apply_terms(&mut self, pool: &PoolName) {
        let state =
            block_on(self.store.load::<Pool>(pool.as_str())).unwrap_or_else(|e| panic!("{e}"));
        let Some(t) = terms(&state) else {
            return;
        };
        for host in self.hosts.clone() {
            let _ = self.command::<Host>(
                host.as_str(),
                Actor::Automation { policy: "terms" },
                HostCommand::ApplyPoolTerms(ApplyPoolTerms {
                    pool: pool.clone(),
                    revision: t.revision,
                    open: t.open,
                    max_running: t.max_running,
                    tier: t.tier,
                }),
            );
        }
    }

    /// GitHub's statistics for `pool`: `assigned` jobs, `offers` new offers, and every job
    /// acquired so far completed when `complete` is set; the acquire call then answers every
    /// planned offer acquired.
    pub fn statistics(&mut self, pool: &PoolName, assigned: u32, offers: u32, complete: bool) {
        let before = self.scale_set(pool);
        let mut items: Vec<MessageItem> = Vec::new();
        if complete {
            for request_id in &before.acquired {
                items.push(MessageItem::Fact(JobFact::Completed {
                    request_id: *request_id,
                    result: JobResult::Succeeded,
                    runner_id: None,
                    job: None,
                }));
            }
        }
        for _ in 0..offers {
            self.request += 1;
            items.push(MessageItem::Offer(Offer {
                request_id: RunnerRequestId(self.request),
                event_name: EventName::Push,
            }));
        }
        self.message(pool, assigned, items);
        let actor = Actor::Automation { policy: "listener" };
        let after = self.scale_set(pool);
        if !after.acquiring.is_empty() {
            let _ = self.command::<ScaleSet>(
                pool.as_str(),
                actor,
                ScaleSetCommand::RecordAcquireResult {
                    requested: after.acquiring.clone(),
                    acquired: after.acquiring,
                },
            );
        }
    }

    fn message(&mut self, pool: &PoolName, assigned: u32, items: Vec<MessageItem>) {
        self.message += 1;
        let _ = self.command::<ScaleSet>(
            pool.as_str(),
            Actor::Automation { policy: "listener" },
            ScaleSetCommand::RecordMessage(RecordMessage {
                session_id: session(),
                message_id: MessageId(self.message),
                statistics: Some(Statistics {
                    total_assigned_jobs: assigned,
                    ..Statistics::default()
                }),
                items,
            }),
        );
    }

    fn assigned(&self, pool: &PoolName) -> u32 {
        self.scale_set(pool)
            .statistics
            .map_or(0, |s| s.total_assigned_jobs)
    }

    /// GitHub assigns `jobs` more jobs to `pool`'s scale set directly (github.com's flow), its
    /// statistics counting them; none is looked up yet, so none is demand (CP-11).
    pub fn assign_jobs(&mut self, pool: &PoolName, jobs: u32) -> Vec<JobKey> {
        let keys: Vec<JobKey> = (0..jobs)
            .map(|_| {
                self.request += 1;
                JobKey {
                    job_id: WorkflowJobId(format!("job-{}", self.request)),
                    run_id: WorkflowRunId(self.request),
                }
            })
            .collect();
        let items = keys
            .iter()
            .map(|key| {
                MessageItem::Fact(JobFact::Assigned {
                    request_id: RunnerRequestId(0),
                    job: Some(AssignedJob {
                        key: key.clone(),
                        repository: Some(repository()),
                        event_name: EventName::Push,
                        labels: vec![pool.as_str().to_owned()],
                    }),
                })
            })
            .collect();
        let assigned = self.assigned(pool).saturating_add(jobs);
        self.message(pool, assigned, items);
        keys
    }

    /// The run lookup of `job` answers: a push to the pool's repository (`trusted`), or a run
    /// whose head is a fork's (refused). The pool's trust policy is applied first.
    pub fn look_up(&mut self, pool: &PoolName, job: &JobKey, trusted: bool) {
        let actor = Actor::Automation { policy: "listener" };
        let policy = TrustPolicy {
            scale_set_name: pool.as_str().to_owned(),
            allowed_repositories: [repository()].into_iter().collect(),
            allowed_events: TrustPolicy::default_events(),
            cancel_refused_runs: false,
        };
        let _ = self.command::<ScaleSet>(
            pool.as_str(),
            actor,
            ScaleSetCommand::ApplyTrustPolicy(policy),
        );
        let head = if trusted {
            repository()
        } else {
            RepositoryName("someone-else/fork".to_owned())
        };
        let _ = self.command::<ScaleSet>(
            pool.as_str(),
            actor,
            ScaleSetCommand::RecordRunLookup {
                job: job.clone(),
                lookup: RunLookup::Found(RunFacts {
                    repository: Some(repository()),
                    head_repository: Some(head),
                    event_name: EventName::Push,
                }),
            },
        );
    }

    /// [`World::assign_jobs`], each job then classified trusted by its lookup.
    pub fn trusted_jobs(&mut self, pool: &PoolName, jobs: u32) -> Vec<JobKey> {
        let keys = self.assign_jobs(pool, jobs);
        for key in &keys {
            self.look_up(pool, key, true);
        }
        keys
    }

    /// `jobs` are cancelled before they start: GitHub completes them and stops counting them.
    pub fn cancel_jobs(&mut self, pool: &PoolName, jobs: &[JobKey]) {
        let items = jobs
            .iter()
            .map(|key| {
                MessageItem::Fact(JobFact::Completed {
                    request_id: RunnerRequestId(0),
                    result: JobResult::Canceled,
                    runner_id: None,
                    job: Some(key.clone()),
                })
            })
            .collect();
        let gone = u32::try_from(jobs.len()).unwrap_or(u32::MAX);
        let assigned = self.assigned(pool).saturating_sub(gone);
        self.message(pool, assigned, items);
    }

    /// `job` starts on the runner `runner`: it stays assigned and waits no more.
    pub fn start_job(&mut self, pool: &PoolName, job: &JobKey, runner: Option<OwnedVmName>) {
        let assigned = self.assigned(pool);
        let started = MessageItem::Fact(JobFact::Started {
            request_id: RunnerRequestId(0),
            runner_id: None,
            runner_name: runner,
            job: Some(job.clone()),
        });
        self.message(pool, assigned, vec![started]);
    }

    /// The scale set of `pool`.
    #[must_use]
    pub fn scale_set(&self, pool: &PoolName) -> ScaleSetState {
        block_on(self.store.load::<ScaleSet>(pool.as_str())).unwrap_or_else(|e| panic!("{e}"))
    }

    /// The host `host`.
    #[must_use]
    pub fn host(&self, host: &HostId) -> HostState {
        block_on(self.store.load::<Host>(host.as_str())).unwrap_or_else(|e| panic!("{e}"))
    }

    /// The pool `pool`.
    #[must_use]
    pub fn pool(&self, pool: &PoolName) -> PoolState {
        block_on(self.store.load::<Pool>(pool.as_str())).unwrap_or_else(|e| panic!("{e}"))
    }

    /// The attempt `attempt`.
    #[must_use]
    pub fn attempt(&self, attempt: AttemptId) -> AttemptState {
        block_on(self.store.load::<Attempt>(&attempt.to_string())).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Every lease of every host whose attempt has not started, by host.
    #[must_use]
    pub fn unstarted(&self) -> Vec<(HostId, AttemptId)> {
        let mut out = Vec::new();
        for host in &self.hosts {
            for attempt in self.host(host).leases.keys() {
                if self.attempt(*attempt).identity.is_none() {
                    out.push((host.clone(), *attempt));
                }
            }
        }
        out
    }

    /// Every started attempt that holds a lease, with its host.
    #[must_use]
    pub fn leased_attempts(&self) -> Vec<(HostId, AttemptId)> {
        let mut out = Vec::new();
        for host in &self.hosts {
            for attempt in self.host(host).leases.keys() {
                if self.attempt(*attempt).identity.is_some() {
                    out.push((host.clone(), *attempt));
                }
            }
        }
        out
    }

    /// Counts `attempt` as started by someone else (the reconciler's pass, CP-10), so the
    /// world's data plane and checks see its VM; once. `true` when it was not counted yet.
    pub fn record_started(&mut self, attempt: AttemptId) -> bool {
        if self.started.contains(&attempt) {
            return false;
        }
        self.started.push(attempt);
        true
    }

    /// P2: `StartAttempt` for the lease of `attempt` on `host`, with the pool's pinned image,
    /// saved with a read of the host stream at the revision whose lease it starts from: a
    /// release that commits in between refuses the start (CP-03F), and an attempt is never
    /// started for a lease the host no longer holds. `false` when it did not start.
    ///
    /// # Panics
    /// When the store fails other than by a conflict: the kit is wrong.
    pub fn start(&mut self, host: &HostId, attempt: AttemptId) -> bool {
        let stream = stream_of::<Host>(host.as_str()).unwrap_or_else(|e| panic!("{e}"));
        let head = block_on(self.store.journal().head(&stream)).unwrap_or_else(|e| panic!("{e}"));
        let state = self.host(host);
        let Some(lease) = state.leases.get(&attempt) else {
            return false;
        };
        let image_digest = self
            .pool(&lease.pool)
            .image_pin
            .unwrap_or_else(ImageDigest::sample);
        // P2 starts only on a pin materialised on the host, under a read of its placement
        // (CP-07, `mayfly_control::start`)
        let placement = placement_instance(host, &image_digest);
        let placement_stream =
            stream_of::<ImagePlacement>(&placement).unwrap_or_else(|e| panic!("{e}"));
        let (placed, placed_head) =
            block_on(self.store.load_with_head::<ImagePlacement>(&placement))
                .unwrap_or_else(|e| panic!("{e}"));
        if placed.phase != PlacementPhase::Materialised {
            return false;
        }
        let body = AttemptCommand::StartAttempt(StartAttempt {
            attempt_id: attempt,
            host_id: host.clone(),
            slot: lease.slot,
            generation: lease.generation,
            pool: lease.pool.clone(),
            image_digest,
            retry_budget: 2,
        });
        let command = Command::new(
            self.mint(),
            self.store.clock().now(),
            EPOCH,
            Actor::Automation { policy: "start" },
            body,
        );
        let request = SaveRequest::new(attempt.to_string(), command)
            .with_read(stream, ExpectedRevision::of(head.map(|h| h.revision)))
            .with_read(placement_stream, ExpectedRevision::of(placed_head));
        match block_on(self.store.save::<Attempt>(request)) {
            Ok(Outcome::Accepted { .. }) => {
                let _ = self.record_started(attempt);
                true
            }
            Ok(Outcome::Refused { .. }) | Err(SaveError::Conflict { .. }) => false,
            Err(e) => panic!("{e}"),
        }
    }

    /// What one VM of `pool` needs, by the pool's spec.
    fn footprint_of(&self, pool: &PoolName) -> Footprint {
        self.pools
            .iter()
            .find(|p| &p.name == pool)
            .map_or(Footprint::ZERO, |p| {
                Footprint::vm(p.os, Resources::new(p.memory_gib * GIB, 50 * GIB))
            })
    }

    /// Whether the data plane's own ledger on the attempt's host fits one more VM of its pool:
    /// every VM of ours that exists there, against the host's real capacity (ADR 0024; the
    /// data plane counts no operator reserve: that is the control plane's).
    #[must_use]
    pub fn clone_fits(&self, attempt: AttemptId) -> bool {
        let Some(identity) = self.attempt(attempt).identity else {
            return true;
        };
        let Some(truth) = self.truth.get(&identity.host_id) else {
            return true;
        };
        let used = self
            .started
            .iter()
            .filter(|a| **a != attempt)
            .map(|a| self.attempt(*a))
            .filter(|s| {
                s.identity
                    .as_ref()
                    .is_some_and(|i| i.host_id == identity.host_id)
                    && vm_exists(s)
            })
            .filter_map(|s| s.identity.map(|i| self.footprint_of(&i.pool)))
            .fold(Footprint::ZERO, Footprint::saturating_add);
        used.saturating_add(self.footprint_of(&identity.pool))
            .fits_within(capacity::admissible(truth, Resources::new(0, 0)))
    }

    /// The data plane's answer to the attempt's pending directive, as the world decides it: a
    /// clone that does not fit the host's real capacity is refused `insufficient_resources`;
    /// otherwise `roll` (0..48) refuses `effect_failed` now and then, and answers a start or
    /// stop `target_absent` (the VM vanished, ADR 0066) now and then.
    #[must_use]
    pub fn answer(&self, attempt: AttemptId, roll: usize) -> Option<RefusalReason> {
        let tag = self.attempt(attempt).pending.map(|p| p.tag)?;
        match tag {
            DirectiveTag::CloneVm if !self.clone_fits(attempt) => {
                Some(RefusalReason::InsufficientResources)
            }
            DirectiveTag::StartVm | DirectiveTag::StopVm if roll == 0 => {
                Some(RefusalReason::TargetAbsent)
            }
            _ if roll == 1 => Some(RefusalReason::EffectFailed),
            _ => None,
        }
    }

    /// Every started attempt whose VM exists and whose host holds no lease for it: a slot
    /// released under a live VM.
    #[must_use]
    pub fn vms_without_lease(&self) -> Vec<AttemptId> {
        self.started
            .iter()
            .copied()
            .filter(|a| {
                let state = self.attempt(*a);
                vm_exists(&state)
                    && state
                        .identity
                        .is_some_and(|i| !self.host(&i.host_id).leases.contains_key(a))
            })
            .collect()
    }

    /// The attempt records `fact`, observed by the data plane.
    pub fn observe(&mut self, attempt: AttemptId, fact: Fact) {
        let Some(identity) = self.attempt(attempt).identity else {
            return;
        };
        let observation = self.mint();
        let _ = self.command::<Attempt>(
            &attempt.to_string(),
            Actor::Automation {
                policy: "attempt_saga",
            },
            AttemptCommand::RecordObservation(Observation {
                observation_id: ObservationId::from_u128(observation.as_u128()),
                epoch: EPOCH,
                generation: identity.generation,
                fact,
            }),
        );
    }

    /// The data plane answers the attempt's pending directive with `refusal`, or with success;
    /// with no directive pending, the saga issues the next one or closes the stream (P6). A stage
    /// failure that retires the attempt is counted on its pool (P15) and the terms re-applied.
    pub fn progress(&mut self, attempt: AttemptId, refusal: Option<RefusalReason>) {
        let state = self.attempt(attempt);
        let Some(identity) = state.identity.clone() else {
            return;
        };
        let instance = attempt.to_string();
        let saga = Actor::Automation {
            policy: "attempt_saga",
        };
        if let Some(pending) = state.pending {
            let directive_id = pending.directive_id;
            if matches!(
                refusal,
                Some(RefusalReason::InsufficientResources | RefusalReason::DeadlineExpired)
            ) {
                self.refused_on.push(identity.host_id.clone());
            }
            let fact = match refusal {
                Some(reason) => Fact::DirectiveRefused {
                    directive_id,
                    reason,
                },
                None => match pending.tag {
                    DirectiveTag::CloneVm => Fact::VmCloned {
                        directive_id,
                        instance_id: ProviderInstanceId::sample(),
                    },
                    DirectiveTag::StartVm => Fact::VmBooted { directive_id },
                    DirectiveTag::VerifyGuest => Fact::GuestVerified {
                        directive_id,
                        facts: GuestFacts {
                            os: GuestOs::Linux,
                            uptime: Millis::new(1_000),
                        },
                    },
                    DirectiveTag::LaunchRunner => Fact::RunnerLaunched { directive_id },
                    DirectiveTag::ExportDiagnostics => Fact::DiagnosticsExported {
                        directive_id,
                        bytes: 512,
                        sha256: [7; 32],
                    },
                    DirectiveTag::StopVm => Fact::VmStopped { directive_id },
                    DirectiveTag::DeleteVm => Fact::VmDeleted { directive_id },
                },
            };
            self.observe(attempt, fact);
        } else {
            match next_step(&state) {
                SagaStep::Issue(..) | SagaStep::IssueAt { .. } => {
                    let directive = self.mint();
                    let _ = self.command::<Attempt>(
                        &instance,
                        saga,
                        AttemptCommand::IssueNext {
                            directive_id: DirectiveId::from_u128(directive.as_u128()),
                            deadline: Deadline::after(
                                self.store.clock().now(),
                                Millis::new(600_000),
                            ),
                        },
                    );
                }
                SagaStep::Close => {
                    let _ = self.command::<Attempt>(&instance, saga, AttemptCommand::Close);
                }
                SagaStep::AwaitAnswer { .. } | SagaStep::Idle => {}
            }
        }
        let after = self.attempt(attempt);
        if after.retire_reason == Some(RetireReason::StageFailed)
            && state.retire_reason != Some(RetireReason::StageFailed)
        {
            let _ = self.command::<Pool>(
                identity.pool.as_str(),
                Actor::Automation { policy: "breaker" },
                PoolCommand::CountAttemptFailure {
                    attempt_id: attempt,
                    digest: identity.image_digest.clone(),
                    stage: Stage::Clone,
                    at: self.store.clock().now(),
                },
            );
            self.untold.insert(identity.pool);
        }
    }

    /// A job took the prepared or activating attempt and finished (the activation and job
    /// policies, folded into one retirement).
    pub fn consume(&mut self, attempt: AttemptId) {
        let _ = self.command::<Attempt>(
            &attempt.to_string(),
            Actor::Automation { policy: "job" },
            AttemptCommand::RequestRetirement {
                reason: RetireReason::JobDone,
            },
        );
    }

    /// Quarantines the attempt and its lease (P16).
    pub fn quarantine(&mut self, host: &HostId, attempt: AttemptId) {
        if self
            .command::<Attempt>(
                &attempt.to_string(),
                Actor::Automation {
                    policy: "quarantine",
                },
                AttemptCommand::Quarantine {
                    reason: QuarantineReason::ForensicRetention,
                },
            )
            .is_ok()
        {
            let _ = self.command::<Host>(
                host.as_str(),
                Actor::Automation {
                    policy: "quarantine",
                },
                HostCommand::QuarantineLease {
                    attempt_id: attempt,
                    vm_running: true,
                },
            );
        }
    }
}

/// Whether the attempt's VM exists as far as the attempt knows: it recorded one and has not
/// recorded it deleted or lost.
fn vm_exists(state: &AttemptState) -> bool {
    state.instance_id.is_some()
        && !matches!(state.phase, Phase::Deleted | Phase::Lost | Phase::Closed)
}

/// The projections as they were some steps ago: the reconciler's read model behind the journal
/// (or rebuilding). With no lag it reads the journal's own rows.
#[derive(Debug)]
pub struct LaggedReads {
    journal: MemoryJournal,
    lag: usize,
    frames: Mutex<VecDeque<BTreeMap<ProjectionName, BTreeMap<String, Payload>>>>,
}

impl LaggedReads {
    /// Reads of `journal`'s projections `lag` captures behind.
    #[must_use]
    pub fn new(journal: &MemoryJournal, lag: usize) -> Self {
        let reads = Self {
            journal: journal.clone(),
            lag,
            frames: Mutex::new(VecDeque::new()),
        };
        reads.capture();
        reads
    }

    /// Captures the journal's rows now; the reads serve the capture `lag` ago.
    ///
    /// # Panics
    /// When the journal fails: the kit is wrong.
    pub fn capture(&self) {
        if self.lag == 0 {
            return;
        }
        let mut frame = BTreeMap::new();
        // what the reconciler's query reads (`queries::fleet`)
        for name in [
            views::Hosts::NAME,
            views::Slots::NAME,
            views::Attempts::NAME,
            views::Pools::NAME,
            views::ScaleSets::NAME,
            views::Images::NAME,
            views::Placements::NAME,
        ] {
            let spec = ProjectionName::new(name).unwrap_or_else(|e| panic!("{e}"));
            let mut rows = BTreeMap::new();
            let mut after: Option<String> = None;
            loop {
                let page = block_on(ProjectionStore::rows(
                    &self.journal,
                    &spec,
                    after.as_deref(),
                    500,
                ))
                .unwrap_or_else(|e| panic!("{e}"));
                let Some((last, _)) = page.last() else {
                    break;
                };
                after = Some(last.clone());
                rows.extend(page);
            }
            frame.insert(spec, rows);
        }
        let mut frames = self.frames.lock().unwrap_or_else(PoisonError::into_inner);
        frames.push_back(frame);
        while frames.len() > self.lag {
            frames.pop_front();
        }
    }

    fn frame_rows(&self, spec: &ProjectionName) -> BTreeMap<String, Payload> {
        self.frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .front()
            .and_then(|f| f.get(spec).cloned())
            .unwrap_or_default()
    }
}

impl ProjectionStore for LaggedReads {
    async fn meta(&self) -> Result<Vec<ProjectionMeta>, StorageError> {
        ProjectionStore::meta(&self.journal).await
    }

    async fn stream_rows(
        &self,
        spec: &ProjectionName,
        stream: &StreamId,
    ) -> Result<StreamRows, StorageError> {
        ProjectionStore::stream_rows(&self.journal, spec, stream).await
    }

    async fn row(&self, spec: &ProjectionName, key: &str) -> Result<Option<Payload>, StorageError> {
        if self.lag == 0 {
            return ProjectionStore::row(&self.journal, spec, key).await;
        }
        Ok(self.frame_rows(spec).get(key).cloned())
    }

    async fn rows(
        &self,
        spec: &ProjectionName,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<(String, Payload)>, StorageError> {
        if self.lag == 0 {
            return ProjectionStore::rows(&self.journal, spec, after, limit).await;
        }
        let take = usize::try_from(limit).unwrap_or(usize::MAX);
        Ok(self
            .frame_rows(spec)
            .into_iter()
            .filter(|(key, _)| after.is_none_or(|a| key.as_str() > a))
            .take(take)
            .collect())
    }
}

/// What a simulation found.
#[derive(Debug, Clone, Default)]
pub struct Simulation {
    /// Every invariant violation, with the step it was found at.
    pub violations: Vec<String>,
    /// Reconciler passes run.
    pub passes: u32,
    /// Reservations the passes made.
    pub reserved: u32,
    /// Retirements the passes made.
    pub retired: u32,
    /// Releases the passes made.
    pub released: u32,
    /// Capacity inputs the passes applied.
    pub capacities: u32,
    /// Offers acquired by the scale sets.
    pub acquired: u32,
    /// Clones the data plane refused `insufficient_resources`.
    pub refusals: u32,
    /// Prepared attempts the passes granted and activated (P9).
    pub activated: u32,
    /// Reservations the passes started (P2, CP-10).
    pub started: u32,
    /// Passes whose read showed a tripped breaker, a trusted job of its pool waiting and a host
    /// with its gate and that pool's terms still open: where only the pass's own read of the
    /// breaker keeps I27. In the seeded steps another reason may forbid a reservation too (no
    /// room, a VM that serves the job); in the scripted ones nothing else does
    /// (`tests/store/reconciler.rs::should_find_a_reservation_for_a_tripped_breaker_when_a_plan_reads_the_hosts_terms_alone`).
    pub passes_before_terms: u32,
}

/// What the checker keeps between steps.
#[derive(Debug, Clone, Default)]
struct Snapshot {
    hosts: BTreeMap<HostId, HostState>,
    pools: BTreeMap<PoolName, PoolState>,
    scale_sets: BTreeMap<PoolName, ScaleSetState>,
    /// The phase of every leased attempt that started, and whether its retirement is requested.
    attempts: BTreeMap<AttemptId, (Phase, bool)>,
    /// The image each of them runs.
    images: BTreeMap<AttemptId, ImageDigest>,
}

fn snapshot(world: &World<'_>) -> Snapshot {
    Snapshot {
        hosts: world
            .hosts
            .iter()
            .map(|h| (h.clone(), world.host(h)))
            .collect(),
        pools: world
            .pools
            .iter()
            .map(|p| (p.name.clone(), world.pool(&p.name)))
            .collect(),
        scale_sets: world
            .pools
            .iter()
            .map(|p| (p.name.clone(), world.scale_set(&p.name)))
            .collect(),
        attempts: world
            .leased_attempts()
            .into_iter()
            .map(|(_, a)| {
                let state = world.attempt(a);
                (a, (state.phase, state.retirement_requested.is_some()))
            })
            .collect(),
        images: world
            .leased_attempts()
            .into_iter()
            .filter_map(|(_, a)| Some((a, world.attempt(a).identity?.image_digest)))
            .collect(),
    }
}

fn tripped(pool: &PoolState) -> bool {
    pool.image_pin.as_ref().is_some_and(|pin| {
        pool.breakers
            .get(pin)
            .is_some_and(|b| b.tripped_at.is_some())
    })
}

/// Whether a pool's breaker has tripped with a trusted job waiting while a host still admits it:
/// its gate open and the terms it holds from before the trip.
fn tripped_before_terms(now: &Snapshot) -> bool {
    now.pools.iter().any(|(name, pool)| {
        tripped(pool)
            && now.scale_sets.get(name).is_some_and(|s| s.waiting() > 0)
            && now
                .hosts
                .values()
                .any(|h| h.gate.is_open() && h.pool_terms.get(name).is_some_and(|t| t.open))
    })
}

/// What the checker carries between steps.
#[derive(Debug, Default)]
struct Checker {
    /// The last generation per slot, and its holder (I02).
    generations: BTreeMap<(HostId, Slot), (Generation, AttemptId)>,
    /// Hosts held by a data-plane refusal: the applied report when it was refused, and the
    /// step from which the reconciler can read it (the refusal's step plus the read lag).
    held: BTreeMap<HostId, ((Epoch, u64), usize)>,
}

fn report_of(host: &HostState) -> (Epoch, u64) {
    host.capacity.map_or((Epoch::new(0), 0), |r| r.order())
}

/// I03 from the raw report: the total less foreign use, our base use and the operator's
/// reserves on memory and disk, the VM slots less foreign VMs, at most two macOS guests less
/// foreign ones (G3); against every live lease's footprint, a stopped quarantined lease's
/// memory excluded. Computed here, not through `capacity::admissible` or
/// `HostState::allocated`, so a fault in either is caught. Checks the dimensions a VM of `os`
/// uses.
fn within_report(host: &HostState, os: GuestOs) -> bool {
    let Some(applied) = host.capacity else {
        return false;
    };
    let r = applied.capacity;
    let limit = |total: u64, foreign: u64, base: u64, reserve: u64| {
        total
            .saturating_sub(foreign)
            .saturating_sub(base)
            .saturating_sub(reserve)
    };
    let memory = limit(
        r.total.memory_bytes,
        r.foreign.memory_bytes,
        r.base.memory_bytes,
        host.reserves.memory_bytes,
    );
    let disk = limit(
        r.total.disk_bytes,
        r.foreign.disk_bytes,
        r.base.disk_bytes,
        host.reserves.disk_bytes,
    );
    let slots = u64::from(r.vm_slots.saturating_sub(r.foreign_vms));
    let macos = u64::from(r.macos_guests.min(2).saturating_sub(r.foreign_macos_guests));
    let (mut used_memory, mut used_disk, mut used_slots, mut used_macos) = (0_u64, 0_u64, 0, 0);
    for lease in host.leases.values() {
        let stopped = matches!(
            lease.phase,
            LeasePhase::Quarantined {
                holds: Holds::DiskAndSlot
            }
        );
        if !stopped {
            used_memory = used_memory.saturating_add(lease.resources.memory_bytes);
        }
        used_disk = used_disk.saturating_add(lease.resources.disk_bytes);
        used_slots += 1_u64;
        if lease.os == GuestOs::Macos {
            used_macos += 1_u64;
        }
    }
    used_memory <= memory
        && used_disk <= disk
        && used_slots <= slots
        && (os == GuestOs::Linux || used_macos <= macos)
}

/// The invariants over one step, from `before` to `after`.
fn check(
    step: usize,
    before: &Snapshot,
    after: &Snapshot,
    checker: &mut Checker,
    out: &mut Vec<String>,
) {
    for (host_id, host) in &after.hosts {
        if let Some((at, _)) = checker.held.get(host_id)
            && report_of(host) > *at
        {
            checker.held.remove(host_id);
        }
        let prior = before.hosts.get(host_id);
        for (attempt, lease) in &host.leases {
            let key = (host_id.clone(), lease.slot);
            match checker.generations.get(&key) {
                Some((generation, holder)) if holder == attempt => {
                    if *generation != lease.generation {
                        out.push(format!(
                            "step {step}: I02 lease {attempt} changed generation"
                        ));
                    }
                }
                Some((generation, _)) if *generation >= lease.generation => {
                    out.push(format!(
                        "step {step}: I02 slot {} of {host_id} reused generation {}",
                        lease.slot.get(),
                        lease.generation.get()
                    ));
                }
                Some(_) | None => {
                    checker
                        .generations
                        .insert(key, (lease.generation, *attempt));
                }
            }
            let new = prior.is_none_or(|p| !p.leases.contains_key(attempt));
            if !new {
                continue;
            }
            let Some(prior) = prior else {
                continue;
            };
            if prior.capacity.is_none() {
                out.push(format!(
                    "step {step}: I03 {attempt} reserved with no report"
                ));
            }
            let draining = match prior.gate.drain {
                Drain::Open => false,
                Drain::Draining { .. } | Drain::Drained => true,
            };
            if draining {
                out.push(format!(
                    "step {step}: I08 {attempt} reserved on draining {host_id}"
                ));
            }
            if !prior.gate.is_open() {
                out.push(format!(
                    "step {step}: I26 {attempt} reserved while {host_id} closed"
                ));
            }
            if !prior.pool_terms.get(&lease.pool).is_some_and(|t| t.open) {
                out.push(format!(
                    "step {step}: I26 {attempt} reserved under closed terms"
                ));
            }
            if before.pools.get(&lease.pool).is_some_and(tripped) {
                out.push(format!(
                    "step {step}: I27 {attempt} reserved for a tripped breaker"
                ));
            }
            if checker
                .held
                .get(host_id)
                .is_some_and(|(_, visible)| *visible <= step)
            {
                out.push(format!(
                    "step {step}: {attempt} reserved on {host_id}, held by a refusal"
                ));
            }
            if !within_report(host, lease.os) {
                out.push(format!(
                    "step {step}: I03 {host_id} allocated beyond its report"
                ));
            }
        }
    }
    check_reservations(step, before, after, out);
    check_grants(step, before, after, out);
    for (pool, scale_set) in &after.scale_sets {
        let capacity = scale_set.capacity;
        if capacity.reported_max > capacity.deliverable {
            out.push(format!(
                "step {step}: I07 {pool} reports more than it delivers"
            ));
        }
        let Some(prior) = before.scale_sets.get(pool) else {
            continue;
        };
        let reserved = |s: &ScaleSetState| -> BTreeSet<RunnerRequestId> {
            s.acquiring.union(&s.acquired).copied().collect()
        };
        let had = reserved(prior);
        let added: Vec<RunnerRequestId> = reserved(scale_set).difference(&had).copied().collect();
        if added.is_empty() {
            continue;
        }
        let assigned = scale_set.statistics.map_or(0, |s| s.total_assigned_jobs);
        // every acquisition needs assigned plus the reservations held then below deliverable,
        // so after the last one they reach it at most (releases in the same message included)
        let budget = u64::from(assigned) + reserved(scale_set).len() as u64;
        if budget > u64::from(prior.capacity.deliverable) {
            out.push(format!(
                "step {step}: I23 {pool} acquired {} beyond deliverable {}",
                added.len(),
                prior.capacity.deliverable
            ));
        }
    }
}

/// P5 (CP-11): the leases reserved in one step, per pool, are within the trusted jobs that waited
/// when it began and the pool's `min_prepared`, less the VMs that served them already: its idle
/// runners, its prepared VMs of the pinned image and those on their way. Counted from the
/// aggregates, not from the pass's own reading, so refused and pending jobs show as an excess.
fn check_reservations(step: usize, before: &Snapshot, after: &Snapshot, out: &mut Vec<String>) {
    let mut reserved: BTreeMap<&PoolName, u32> = BTreeMap::new();
    for (host_id, host) in &after.hosts {
        let prior = before.hosts.get(host_id);
        for (attempt, lease) in &host.leases {
            if prior.is_none_or(|p| !p.leases.contains_key(attempt)) {
                *reserved.entry(&lease.pool).or_default() += 1;
            }
        }
    }
    for (pool, n) in reserved {
        let (Some(scale_set), Some(state)) = (before.scale_sets.get(pool), before.pools.get(pool))
        else {
            continue;
        };
        let (mut idle, mut on_the_way) = (0_u32, 0_u32);
        for host in before.hosts.values() {
            if !matches!(host.gate.drain, Drain::Open) {
                continue;
            }
            for (attempt, lease) in &host.leases {
                if &lease.pool != pool || lease.is_quarantined() {
                    continue;
                }
                let granted = matches!(lease.phase, LeasePhase::Activated);
                match before.attempts.get(attempt) {
                    None => on_the_way += 1,
                    Some((_, true)) => {}
                    Some((phase, false)) => match phase {
                        Phase::Activating | Phase::Listening => idle += 1,
                        Phase::Reserved
                        | Phase::Cloning
                        | Phase::Booting
                        | Phase::Verifying
                        | Phase::Prepared
                        | Phase::Backoff { .. }
                            if granted =>
                        {
                            idle += 1;
                        }
                        Phase::Prepared => {
                            if before.images.get(attempt) == state.image_pin.as_ref() {
                                on_the_way += 1;
                            }
                        }
                        Phase::Reserved
                        | Phase::Cloning
                        | Phase::Booting
                        | Phase::Verifying
                        | Phase::Backoff { .. } => on_the_way += 1,
                        Phase::NotStarted
                        | Phase::Busy
                        | Phase::Finished
                        | Phase::Retiring
                        | Phase::Deleting
                        | Phase::Deleted
                        | Phase::Lost
                        | Phase::Quarantined { .. }
                        | Phase::Closed => {}
                    },
                }
            }
        }
        let assigned = scale_set.statistics.map_or(0, |s| s.total_assigned_jobs);
        let jobs = scale_set.waiting().min(assigned);
        let ahead = state.config.as_ref().map_or(0, |c| c.min_prepared);
        let wanted = (jobs.saturating_sub(idle) + ahead).saturating_sub(on_the_way);
        if n > wanted {
            out.push(format!(
                "step {step}: P5 reserved {n} for {pool}, {wanted} wanted by {jobs} trusted jobs"
            ));
        }
    }
}

/// P9 (CP-09): the leases granted in one step, per pool, are within the shortfall the step
/// started from (never more jobs than `totalAssignedJobs`, beyond the granted and listening
/// runners; a busy one's job waits no more, CP-11) and the
/// room `runner_may_start` left beside the idle ones (granted or listening), and each was the
/// lease of a Prepared attempt. Counted from the aggregates, not from the pass's own reading.
fn check_grants(step: usize, before: &Snapshot, after: &Snapshot, out: &mut Vec<String>) {
    let mut granted: BTreeMap<&PoolName, u32> = BTreeMap::new();
    let mut idle: BTreeMap<&PoolName, u32> = BTreeMap::new();
    for host in before.hosts.values() {
        let draining = !matches!(host.gate.drain, Drain::Open);
        for (attempt, lease) in &host.leases {
            if !matches!(lease.phase, LeasePhase::Activated) {
                continue;
            }
            let Some((phase, retiring)) = before.attempts.get(attempt) else {
                continue;
            };
            match phase {
                _ if *retiring => {}
                Phase::Listening if draining => {}
                Phase::Reserved
                | Phase::Cloning
                | Phase::Booting
                | Phase::Verifying
                | Phase::Prepared
                | Phase::Activating
                | Phase::Listening
                | Phase::Backoff { .. } => *idle.entry(&lease.pool).or_default() += 1,
                Phase::NotStarted
                | Phase::Busy
                | Phase::Finished
                | Phase::Retiring
                | Phase::Deleting
                | Phase::Deleted
                | Phase::Lost
                | Phase::Quarantined { .. }
                | Phase::Closed => {}
            }
        }
    }
    for (host_id, host) in &after.hosts {
        let prior = before.hosts.get(host_id);
        for (attempt, lease) in &host.leases {
            let was_reserved = prior
                .and_then(|p| p.leases.get(attempt))
                .is_some_and(|l| matches!(l.phase, LeasePhase::Reserved));
            if !(was_reserved && matches!(lease.phase, LeasePhase::Activated)) {
                continue;
            }
            *granted.entry(&lease.pool).or_default() += 1;
            if !matches!(before.attempts.get(attempt), Some((Phase::Prepared, false))) {
                out.push(format!(
                    "step {step}: P9 granted {attempt} that was not Prepared"
                ));
            }
        }
    }
    for (pool, n) in granted {
        let Some(scale_set) = before.scale_sets.get(pool) else {
            out.push(format!(
                "step {step}: P9 granted for {pool} with no scale set"
            ));
            continue;
        };
        let idle_now = idle.get(pool).copied().unwrap_or(0);
        let assigned = scale_set.statistics.map_or(0, |s| s.total_assigned_jobs);
        let shortfall = assigned.saturating_sub(idle_now);
        let room = scale_set.waiting().saturating_sub(idle_now);
        if n > shortfall || n > room {
            out.push(format!(
                "step {step}: P9 granted {n} for {pool} beyond shortfall {shortfall} or room {room}"
            ));
        }
    }
}

/// The pass's own checks: while it reads the journal's own rows, the `Host` agreed with every
/// reservation planned (the plan never allocates beyond the report it read) and each scale set
/// with its capacity input (behind the journal, a stale revision is refused, which is the
/// aggregates doing their work); the reconciler
/// only retired or released what the journal records; and each host's carve-outs fit its free
/// capacity together (I24).
fn check_pass(
    step: usize,
    world: &World<'_>,
    before: &Snapshot,
    report: &PassReport,
    fresh: bool,
    out: &mut Vec<String>,
) {
    for (command, code) in &report.refused {
        match command {
            PassCommand::ReserveSlot { host_id, .. } if fresh => {
                out.push(format!(
                    "step {step}: plan beyond report: {host_id} refused {code}"
                ));
            }
            PassCommand::ApplyCapacity { pool, .. } if fresh => {
                out.push(format!("step {step}: capacity of {pool} refused {code}"));
            }
            PassCommand::ReserveSlot { .. }
            | PassCommand::ApplyCapacity { .. }
            | PassCommand::Start { .. }
            | PassCommand::Activate { .. }
            | PassCommand::Retire { .. }
            | PassCommand::ReleaseSlot { .. }
            | PassCommand::CompleteHostDrain { .. }
            | PassCommand::CompletePoolDrain { .. } => {}
        }
    }
    for command in &report.accepted {
        match command {
            PassCommand::Retire { attempt_id, reason } => {
                let leased = before.hosts.values().any(|h| {
                    h.leases
                        .get(attempt_id)
                        .is_some_and(|l| !l.is_quarantined())
                });
                if !leased {
                    out.push(format!(
                        "step {step}: I04 retired {attempt_id} ({reason:?}) not leased"
                    ));
                }
            }
            PassCommand::ReleaseSlot {
                attempt_id,
                evidence,
                ..
            } => {
                let state = world.attempt(*attempt_id);
                let proven = match evidence {
                    ReleaseEvidence::AttemptNeverStarted => state.identity.is_none(),
                    ReleaseEvidence::VmDeleted | ReleaseEvidence::AttemptLost => {
                        matches!(state.phase, Phase::Deleted | Phase::Lost | Phase::Closed)
                    }
                };
                if !proven {
                    out.push(format!(
                        "step {step}: I04 released {attempt_id} without evidence"
                    ));
                }
            }
            // P2 (CP-10): a start only of a lease the host held, unquarantined; on a host whose
            // gate was open when the pass read the journal's own rows
            PassCommand::Start {
                host_id,
                attempt_id,
            } => {
                let host = before.hosts.get(host_id);
                let leased = host.is_some_and(|h| {
                    h.leases
                        .get(attempt_id)
                        .is_some_and(|l| !l.is_quarantined())
                });
                if !leased {
                    out.push(format!(
                        "step {step}: P2 started {attempt_id} with no lease on {host_id}"
                    ));
                }
                if fresh && !host.is_some_and(|h| h.gate.is_open()) {
                    out.push(format!(
                        "step {step}: P2 started {attempt_id} on {host_id}, not admitting"
                    ));
                }
            }
            PassCommand::ApplyCapacity { .. }
            | PassCommand::ReserveSlot { .. }
            | PassCommand::Activate { .. }
            | PassCommand::CompleteHostDrain { .. }
            | PassCommand::CompletePoolDrain { .. } => {}
        }
    }
    let shapes: BTreeMap<&PoolName, Footprint> = world
        .pools
        .iter()
        .map(|p| {
            (
                &p.name,
                Footprint::vm(p.os, Resources::new(p.memory_gib * GIB, 50 * GIB)),
            )
        })
        .collect();
    for (host_id, plan) in &report.pass.reports {
        let carved = plan.pools.iter().fold(Footprint::ZERO, |sum, line| {
            let vm = shapes.get(&line.pool).copied().unwrap_or(Footprint::ZERO);
            (0..line.carve_out).fold(sum, |s, _| s.saturating_add(vm))
        });
        if !carved.fits_within(plan.free) {
            out.push(format!(
                "step {step}: I24 carve-outs of {host_id} exceed its free capacity"
            ));
        }
    }
}

fn pools_for_simulation() -> Vec<PoolSpec> {
    vec![
        PoolSpec {
            name: pool_name("amac"),
            os: GuestOs::Macos,
            memory_gib: 8,
            max_running: 2,
            min_prepared: 0,
            breaker: 3,
        },
        PoolSpec {
            name: pool_name("blin"),
            os: GuestOs::Linux,
            memory_gib: 4,
            max_running: 6,
            min_prepared: 1,
            breaker: 3,
        },
        PoolSpec {
            name: pool_name("clin"),
            os: GuestOs::Linux,
            memory_gib: 2,
            max_running: 4,
            min_prepared: 0,
            breaker: 3,
        },
    ]
}

fn policies() -> BTreeMap<PoolName, PolicyOf> {
    let demand: PolicyOf =
        |waiting| mayfly_control_domain::capacity::CapacityPolicy::Demand { waiting };
    [(pool_name("amac"), demand), (pool_name("clin"), demand)]
        .into_iter()
        .collect()
}

/// The answers [`World::place`] plays, in order.
#[derive(Debug, Clone, Copy)]
enum PlacementAnswer {
    Pulled,
    Materialised,
}

/// The repository every trusted job of the fleet comes from.
fn repository() -> RepositoryName {
    RepositoryName("example-org/app".to_owned())
}

/// The image a pin change alternates with the sample one.
fn other_image() -> ImageDigest {
    ImageDigest::new(&format!("sha256:{}", "b".repeat(64))).unwrap_or_else(|e| panic!("{e}"))
}

/// How a simulation runs.
#[derive(Debug, Clone, Copy)]
pub struct SimOptions {
    /// How many steps behind the journal the reconciler reads the projections.
    pub lag: usize,
    /// The pure pass the reconciler runs: [`plan_pass`], or a variant to prove the checks.
    pub plan: fn(&PassInputs) -> Pass,
}

impl Default for SimOptions {
    fn default() -> Self {
        Self {
            lag: 0,
            plan: plan_pass,
        }
    }
}

/// The roll of a scripted step ([`scripted_step`]): past every seeded one.
const SCRIPTED: usize = 100;

/// How many scripted steps a simulation begins with when its reads are `lag` steps behind: the
/// job, the trip, the steps until a read shows it (the last one the pass), and the reset.
const fn scripted_steps(lag: usize) -> usize {
    3 + if lag == 0 { 1 } else { lag }
}

/// Step `step` of the script every simulation begins with, on the fleet still idle: a trusted
/// job of `blin` waits, the breaker of its image trips, one pass runs while both hosts hold the
/// open terms and have room, then the job is cancelled and an operator resets the breaker. The
/// pass waits until its read shows the trip, and nothing is written in between, so no conflict
/// hides what it plans. Returns whether the step is the pass.
fn scripted_step(world: &mut World<'_>, step: usize, lag: usize) -> bool {
    let pool = pool_name("blin");
    if step == 0 {
        let _ = world.trusted_jobs(&pool, 1);
    } else if step == 1 {
        world.trip_breaker(&pool);
    } else if step + 1 < scripted_steps(lag) {
        return step + 2 == scripted_steps(lag);
    } else {
        let waiting: Vec<JobKey> = world.scale_set(&pool).trusted.keys().cloned().collect();
        world.cancel_jobs(&pool, &waiting);
        world.reset_breaker(&pool);
    }
    false
}

/// Runs the scripted steps ([`scripted_step`]), then `steps` seeded world steps and reconciler
/// passes over two hosts and three pools (one macOS, two Linux; `exact` and `demand` mixed), and
/// checks the invariants after every step.
///
/// # Panics
/// When the store fails: the kit is wrong.
#[must_use]
pub fn simulate(seed: u64, steps: usize) -> Simulation {
    simulate_with(seed, steps, SimOptions::default())
}

/// [`simulate`] with `options`.
///
/// # Panics
/// When the store fails: the kit is wrong.
#[must_use]
pub fn simulate_with(seed: u64, steps: usize, options: SimOptions) -> Simulation {
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let rng = SeededRng::new(seed);
    let mut config = ReconcilerConfig::new(EPOCH);
    config.policies = policies();
    config.plan = options.plan;
    let reads = LaggedReads::new(&journal, options.lag);
    let reconciler = Reconciler::new(&store, &reads, config, Kicks::new(64));
    let mut world = World::new(&store);
    world.register_host("h1", report(32, 0, 6));
    world.register_host("h2", report(24, 2, 4));
    for pool in pools_for_simulation() {
        world.configure_pool(pool);
    }
    let mut sim = Simulation::default();
    let mut checker = Checker::default();
    let mut before = snapshot(&world);
    reads.capture();
    let pick = |n: usize| -> usize { usize::try_from(rng.below(n as u64)).unwrap_or(0) };
    let scripted = scripted_steps(options.lag);
    // how many steps in a row, up to now, a trip waited for its terms: a pass reads the fleet as
    // it was before the last `lag` of them
    let mut before_terms = 0;
    for step in 0..scripted + steps {
        let roll = if step < scripted { SCRIPTED } else { pick(100) };
        if step >= scripted && (step - scripted).is_multiple_of(TERMS_EVERY) {
            world.tell_hosts();
        }
        before_terms = if tripped_before_terms(&before) {
            before_terms + 1
        } else {
            0
        };
        let mut pass = None;
        match roll {
            SCRIPTED => {
                if scripted_step(&mut world, step, options.lag) {
                    pass = Some(block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}")));
                }
            }
            0..=19 => {
                let report = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
                pass = Some(report);
            }
            20..=22 => {
                // the data plane's real capacity moves; the control plane learns of it later
                let host = world.hosts[pick(world.hosts.len())].clone();
                let memory = [16, 24, 32, 40][pick(4)];
                let foreign = [0, 0, 2, 6, 12][pick(5)];
                let slots = [2, 4, 6][pick(3)];
                world.drift(
                    &host,
                    report(memory, foreign, u32::try_from(slots).unwrap_or(4)),
                );
            }
            23..=25 => {
                let host = world.hosts[pick(world.hosts.len())].clone();
                world.report_truth(&host);
            }
            26..=37 => {
                let pool = world.pools[pick(world.pools.len())].name.clone();
                match pick(4) {
                    // github.com's flow: jobs assigned directly, some looked up and trusted, some
                    // refused, some left pending
                    0 => {
                        let jobs = u32::try_from(pick(4)).unwrap_or(0);
                        for job in world.assign_jobs(&pool, jobs) {
                            match pick(3) {
                                0 => {}
                                roll => world.look_up(&pool, &job, roll == 1),
                            }
                        }
                    }
                    // some of the trusted jobs are cancelled, or start on some runner
                    1 => {
                        let waiting: Vec<JobKey> =
                            world.scale_set(&pool).trusted.keys().cloned().collect();
                        if !waiting.is_empty() {
                            let job = waiting[pick(waiting.len())].clone();
                            if pick(2) == 0 {
                                world.cancel_jobs(&pool, &[job]);
                            } else {
                                world.start_job(&pool, &job, None);
                            }
                        }
                    }
                    _ => {
                        let assigned = u32::try_from(pick(7)).unwrap_or(0);
                        let offers = u32::try_from(pick(4)).unwrap_or(0);
                        world.statistics(&pool, assigned, offers, pick(3) == 0);
                    }
                }
            }
            38..=49 => {
                let unstarted = world.unstarted();
                if !unstarted.is_empty() && pick(5) != 0 {
                    let (host, attempt) = unstarted[pick(unstarted.len())].clone();
                    world.start(&host, attempt);
                }
            }
            50..=84 => {
                // the data plane and the saga move every attempt one step, or half of them
                let everyone = pick(2) == 0;
                for (_, attempt) in world.leased_attempts() {
                    if !everyone && pick(2) == 0 {
                        continue;
                    }
                    let refusal = world.answer(attempt, pick(48));
                    world.progress(attempt, refusal);
                }
            }
            85..=89 => clock.advance(Millis::new(u64::try_from(pick(90_000)).unwrap_or(0))),
            90..=92 => {
                let leased = world.leased_attempts();
                let prepared: Vec<_> = leased
                    .into_iter()
                    .filter(|(_, a)| {
                        matches!(world.attempt(*a).phase, Phase::Prepared | Phase::Activating)
                    })
                    .collect();
                if !prepared.is_empty() {
                    let (_, attempt) = prepared[pick(prepared.len())];
                    world.consume(attempt);
                }
            }
            93 => {
                let host = world.hosts[pick(world.hosts.len())].clone();
                let state = world.host(&host);
                let body = match state.gate.drain {
                    Drain::Open => HostCommand::StartHostDrain {
                        deadline: Deadline::after(clock.now(), Millis::new(600_000)),
                    },
                    Drain::Draining { .. } | Drain::Drained => HostCommand::CancelHostDrain,
                };
                let _ = world.command::<Host>(host.as_str(), Actor::Operator { uid: 501 }, body);
            }
            94 => {
                let host = world.hosts[pick(world.hosts.len())].clone();
                let state = world.host(&host);
                let body = if state.gate.closed.contains(&AdmissionCause::Woke) {
                    HostCommand::OpenAdmission {
                        cause: AdmissionCause::Woke,
                    }
                } else {
                    HostCommand::CloseAdmission {
                        cause: AdmissionCause::Woke,
                    }
                };
                let _ = world.command::<Host>(
                    host.as_str(),
                    Actor::Automation { policy: "wake" },
                    body,
                );
            }
            95 => {
                let pool = world.pools[pick(world.pools.len())].name.clone();
                let body = match world.pool(&pool).mode {
                    PoolMode::Active => PoolCommand::PausePool,
                    _ => PoolCommand::ResumePool,
                };
                let _ = world.command::<Pool>(pool.as_str(), Actor::Operator { uid: 501 }, body);
                world.apply_terms(&pool);
            }
            96 => {
                let pool = world.pools[pick(world.pools.len())].name.clone();
                if tripped(&world.pool(&pool)) {
                    world.reset_breaker(&pool);
                }
            }
            97 => {
                // an operator drains a pool, or resumes a draining or drained one
                let pool = world.pools[pick(world.pools.len())].name.clone();
                let body = match world.pool(&pool).mode {
                    PoolMode::Draining | PoolMode::Drained => PoolCommand::ResumePool,
                    _ => PoolCommand::StartPoolDrain,
                };
                let _ = world.command::<Pool>(pool.as_str(), Actor::Operator { uid: 501 }, body);
                world.apply_terms(&pool);
            }
            98 => {
                // the image pin changes (P17): prepared VMs of the old image are retired
                let pool = world.pools[pick(world.pools.len())].name.clone();
                let digest = if world.pool(&pool).image_pin == Some(ImageDigest::sample()) {
                    other_image()
                } else {
                    ImageDigest::sample()
                };
                let _ = world.command::<Pool>(
                    pool.as_str(),
                    Actor::Automation { policy: "image" },
                    PoolCommand::PinImage {
                        digest: digest.clone(),
                        verified_ref: Some(EventId::from_u128(8)),
                    },
                );
                world.place(&digest);
                world.apply_terms(&pool);
            }
            _ => {
                let leased = world.leased_attempts();
                if !leased.is_empty() && pick(3) == 0 {
                    let (host, attempt) = leased[pick(leased.len())].clone();
                    world.quarantine(&host, attempt);
                }
            }
        }
        let after = snapshot(&world);
        check(step, &before, &after, &mut checker, &mut sim.violations);
        for host in world.take_refusals() {
            // the reconciler reads it once the projections it reads include this step
            let at = after.hosts.get(&host).map_or((Epoch::new(0), 0), report_of);
            checker.held.insert(host, (at, step + options.lag.max(1)));
            sim.refusals += 1;
        }
        for attempt in world.vms_without_lease() {
            sim.violations
                .push(format!("step {step}: the VM of {attempt} has no lease"));
        }
        if let Some(report) = pass {
            sim.passes += 1;
            if before_terms >= options.lag.max(1) {
                sim.passes_before_terms += 1;
            }
            check_pass(
                step,
                &world,
                &before,
                &report,
                options.lag == 0,
                &mut sim.violations,
            );
            for command in &report.accepted {
                match command {
                    PassCommand::ReserveSlot { .. } => sim.reserved += 1,
                    PassCommand::Retire { .. } => sim.retired += 1,
                    PassCommand::ReleaseSlot { .. } => sim.released += 1,
                    PassCommand::ApplyCapacity { .. } => sim.capacities += 1,
                    PassCommand::Activate { .. } => sim.activated += 1,
                    // only a start that appended (a receipt answers a repeat of one counted)
                    PassCommand::Start { attempt_id, .. } => {
                        if world.record_started(*attempt_id) {
                            sim.started += 1;
                        }
                    }
                    PassCommand::CompleteHostDrain { .. }
                    | PassCommand::CompletePoolDrain { .. } => {}
                }
            }
        }
        for (pool, scale_set) in &after.scale_sets {
            let had = before.scale_sets.get(pool).map_or(0, |s| s.acquired.len());
            sim.acquired +=
                u32::try_from(scale_set.acquired.len().saturating_sub(had)).unwrap_or(0);
        }
        before = after;
        reads.capture();
    }
    sim
}
