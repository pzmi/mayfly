//! `mayflyd`'s GitHub side (RT-07; plan §7, dm P9–P14; ADRs 0029, 0033, 0040, 0045, 0091): the
//! one client, the scale-set directory the registration manager reads, and the reaper's desk
//! that `mayfly doctor` asks.
//!
//! - **One client** ([`client`]): the App's auth chain (the key asked of the daemon's
//!   `SecretProvider` on each refresh, by its reference only, ADR 0033) under one
//!   `ScaleSetClient`, which serves every pool's listener, the registration manager's mints
//!   and removals and the reaper's listing. Its bases are `[github] api_url` and `web_url`
//!   (github.com when absent, owner 2026-11-13): nothing is sent anywhere else (ADR 0036).
//! - **The scale-set spec** of a pool ([`spec_of`]): the scale set is named after the pool, in
//!   the runner group `Default`, with the pool's name as its one label (ADR 0040: the name is
//!   the label workflows use; owner 2026-11-13: no new pool keys).
//! - **The directory** ([`Directory`]): each pool's scale set and its session's health as the
//!   journal last showed them, refreshed by the pool's listener after every tick, so the
//!   manager's synchronous read never waits on the store.
//! - **The reaper's desk** ([`ReaperDesk`]): the last sweep's report, kept across runs, and the
//!   `doctor` request's way to ask the run for a sweep (P14's `doctor` trigger).
//!
//! # One run's GitHub loops ([`GithubRun`])
//!
//! Each starts once the run's recovery completed (or reported safe mode) and ends with the
//! run; none is part of the ready line's promise, so a GitHub that does not answer never holds
//! a run back (`crate::daemon::Ready`).
//!
//! - **One listener per pool** (GH-04's note): `Listener::tick` in a loop, sleeping only until
//!   a `Tick::Waiting` instant, under the pool's local lease ([`ListenerLeases`]), given the
//!   reconciler's kicks (an empty poll passes it); on the run's end it closes its session
//!   (`Listener::close`, bounded by [`LISTENER_CLOSE`]). A tick is cut by the run's end only at
//!   an await: each save is one atomic unit, and a recorded message not yet acked is delivered
//!   again and acked as the cursor's duplicate (I12), so nothing is half done. A fenced
//!   listener (a newer run owns the stream) stops.
//! - **The job facts** (P12) and **the registration manager** (P9–P13) as durable consumers,
//!   each on its own worker and kicks. The manager's worker gives each `handle`
//!   [`registration_delivery`]'s deadline, longer than a mint's whole call budget with its
//!   `Retry-After` waits ([`DEFAULT_CALL_POLICY`]), so a mint is never cut mid-call and
//!   recorded as an unknown issue for that alone (CP-05's note). A run that ends mid-`handle`
//!   gives it a few seconds, then cuts it, and releases its stream either way
//!   ([`crate::consume::until_stopped`]), so the next run takes the event up at once. Pinned by
//!   `tests/daemon.rs::placement::should_leave_no_lease_when_a_run_ends_while_github_is_slow`.
//! - **The pass** (`RegistrationManager::pass`) once the run recovered and then once a minute
//!   ([`at_once_and_every`]), and **the sweep** (P14): at run
//!   start once every pool's scale set is journaled, daily, when a session opens after an
//!   outage of [`LONG_OUTAGE`] or more, and when `doctor` asks; at most one listing an hour
//!   whatever asks, counted across the process's runs: each listing asked (answered or not) is
//!   kept on the [`ReaperDesk`] and seeds the next run's manager, so a flapping link never lists
//!   once per run. The consumer, the pass and the sweep share one manager per run (its step
//!   guard and busy backoffs, which a new run starts afresh: CP-05's note). A removal a sweep
//!   asks for, `doctor`'s included, is journaled under the automation actor
//!   `registration_manager`, never an operator's: `doctor` only asks for a listing.
//! - **Trust** (GH-08, `crate::trust`): each listener applies its pool's trust policy
//!   ([`PoolConfig::trust_policy`]) and looks up and cancels as `Listener` does; the run's
//!   start-up checks (the App's permissions; then the fork-PR setting, which holds every
//!   listener until it is read and starts none when fork workflows run) and, once a pool's
//!   scale set is ensured, its runner-group report (read beside the ticks, never delaying them)
//!   land on the [`TrustDesk`] `doctor` reads.
//!   Pinned by `tests/daemon.rs::github::should_refuse_every_pool_and_report_it_when_fork_workflows_run`,
//!   `github::should_serve_no_pool_and_fail_doctor_when_the_fork_setting_is_denied`,
//!   `github::should_serve_the_pool_and_report_its_runner_group_when_the_fork_setting_is_off`
//!   and `placement::should_mint_only_for_the_trusted_job_when_a_forks_run_is_assigned_beside_it`.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::time::Duration;

use crate::consume::Consuming;
pub use crate::trust::TrustDesk;
use crate::trust::{Gate, compare_permissions, fork_state, needed_permissions};
use mayfly_adapter_github::{
    ApiClient, AppAuth, AppConfig, DEFAULT_CALL_POLICY, ReqwestTransport, ScaleSetClient, Scope,
};
use mayfly_adapter_secrets::UriSecretProvider;
use mayfly_control::delivery::{DeliveryConfig, DeliveryWorker, Kicks};
use mayfly_control::github::{ScaleSetApi as _, ScaleSetSpec};
use mayfly_control::listener::{JobFacts, Listener, ListenerConfig, ListenerError, Recorded, Tick};
use mayfly_control::registration::{
    JitBroker, RegistrationConfig, RegistrationManager, ScaleSetDirectory, SweepError, SweepReport,
    SweepTrigger,
};
use mayfly_control::sessions::HostSessions;
use mayfly_control::store::{AggregateStore, Clock as _};
use mayfly_control_domain::pool::TrustTier;
use mayfly_control_domain::registration::{ScaleSetId, SessionHealth};
use mayfly_control_domain::scaleset::{Phase, ScaleSet, ScaleSetState};
use mayfly_domain::{Epoch, HostId, Millis, PoolName};
use mayfly_protocol::Mode;
use tokio::sync::{Notify, watch};

use crate::clocks::{AnchoredStoreClock, OsRng, SystemClock};
use crate::config::{GithubConfig, GithubScope, PoolConfig, Tier};
use crate::metrics::Polls;
use crate::operator::wire::{Reaper, Sweep, UnrecognisedRunner};
use crate::supervise::{Notifier, ShutdownSignal};

/// The client every GitHub call of the daemon goes through.
pub type Client = ScaleSetClient<ReqwestTransport, SystemClock, OsRng, UriSecretProvider>;

type Journal = mayfly_adapter_sqlite::SqliteJournal;
type Store = AggregateStore<Journal, SystemClock, OsRng, Notifier>;
type Ledger = mayfly_adapter_sqlite::SqliteLedger<AnchoredStoreClock>;
type Worker = DeliveryWorker<Journal, Ledger, OsRng, SystemClock>;
type Manager<'r> =
    RegistrationManager<'r, Journal, SystemClock, OsRng, Notifier, Client, Client, Directory>;
type PoolListener<'r> = Listener<'r, Journal, SystemClock, OsRng, Notifier, Client>;

/// The least time between two passes of the registration manager (CP-05: at most once a
/// minute, the one at a run's start aside).
pub const PASS_EVERY: Duration = Duration::from_secs(60);

/// How often the daily sweep comes.
pub const DAILY: Duration = Duration::from_secs(86_400);

/// An outage after which a session that opens again is followed by a sweep (P14: "after a long
/// outage"): the listing is limited to one an hour anyway.
pub const LONG_OUTAGE: Duration = Duration::from_secs(15 * 60);

/// How long a listener's orderly close (the session's delete) may take at the run's end.
pub const LISTENER_CLOSE: Duration = Duration::from_secs(10);

/// The first wait after a listener's tick failed on the store or a refusal (not GitHub: those
/// back off inside the listener), doubled per failure in a row up to five minutes, so a fault
/// that persists is retried and logged at a falling rate, never spun on.
const LISTENER_RETRY: Duration = Duration::from_secs(5);

/// The least and most a listener sleeps toward a `Tick::Waiting` instant.
const WAIT_FLOOR: Duration = Duration::from_millis(100);
const WAIT_CAP: Duration = Duration::from_secs(300);

/// How P12's grace runs in a daemon (GH-12): its length, and how often the registration
/// manager's pass comes, which is what sees it over. Production runs [`JobEndPace::configured`];
/// another pace comes only through a test's [`crate::supervise::Seams`], since the configuration
/// refuses a grace below [`crate::config::JOB_END_GRACE_FLOOR`], a bound on real GitHub's delays
/// and not on a fake's. The grace's length itself is pinned on a fake clock by
/// `mayfly-control`'s `tests/store/registration/job_end.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobEndPace {
    /// The grace.
    pub grace: Duration,
    /// The least time between two passes.
    pub pass_every: Duration,
}

impl JobEndPace {
    /// `[github] job_end_grace`, and a pass every [`PASS_EVERY`]. Pinned by
    /// `tests::should_take_the_configured_grace_when_the_managers_timing_is_built`.
    #[must_use]
    pub const fn configured(github: &GithubConfig) -> Self {
        Self {
            grace: github.job_end_grace,
            pass_every: PASS_EVERY,
        }
    }
}

/// The registration manager's timing: its defaults, with P12's grace at `pace`.
fn registration_config(pace: JobEndPace) -> RegistrationConfig {
    RegistrationConfig {
        job_end_grace: Millis::new(u64::try_from(pace.grace.as_millis()).unwrap_or(u64::MAX)),
        ..RegistrationConfig::default()
    }
}

/// The registration manager's delivery: each `handle` may take a mint's whole call budget, its
/// retries and `Retry-After` waits included ([`DEFAULT_CALL_POLICY`]'s deadline), and a minute
/// more, under a lease that outlives it (CP-05's note). Pinned by
/// `tests::should_give_a_handle_more_than_a_mints_call_budget_when_the_manager_is_delivered_to`.
#[must_use]
pub fn registration_delivery() -> DeliveryConfig {
    let handle = Millis::new(DEFAULT_CALL_POLICY.deadline.get().saturating_add(60_000));
    DeliveryConfig {
        handle_deadline: handle,
        lease_ttl: Millis::new(handle.get().saturating_mul(4) / 3 + 1_000),
        ..DeliveryConfig::default()
    }
}

/// What the daemon keeps of GitHub across its runs.
#[derive(Debug)]
pub struct GithubSide {
    /// The one client.
    pub client: Client,
    /// Each pool's scale set.
    pub directory: Directory,
    /// The reaper's last report and `doctor`'s asks.
    pub reaper: ReaperDesk,
    /// One listener per scale set.
    pub leases: ListenerLeases,
    /// What the trust checks found (GH-08).
    pub trust: TrustDesk,
    /// Each pool's last answered poll and its assigned-jobs gap, for the metrics endpoint
    /// (RT-04).
    pub polls: Polls,
}

impl GithubSide {
    /// The side over `client`, nothing known yet.
    #[must_use]
    pub fn new(client: Client) -> Self {
        Self {
            client,
            directory: Directory::default(),
            reaper: ReaperDesk::default(),
            leases: ListenerLeases::default(),
            trust: TrustDesk::default(),
            polls: Polls::default(),
        }
    }
}

/// The runner group every pool's scale set is looked up in (owner, 2026-11-13).
pub const RUNNER_GROUP: &str = "Default";

/// Why the client could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientError {
    /// The TLS stack could not be set up.
    Tls,
    /// The random generator could not be seeded.
    Random,
    /// The configuration was refused by the auth chain (a programming error: the reader checks
    /// the same rules).
    Config,
}

/// The App's configuration from `[github]`.
#[must_use]
pub fn app_config(github: &GithubConfig) -> AppConfig {
    AppConfig {
        api_base: github.api_url.clone(),
        web_base: github.web_url.clone(),
        client_id: github.app_client_id.clone(),
        installation_id: github.installation_id,
        scope: match &github.scope {
            GithubScope::Organisation { organisation } => Scope::Organization {
                org: organisation.clone(),
            },
            GithubScope::Repository {
                organisation,
                repository,
            } => Scope::Repository {
                owner: organisation.clone(),
                repo: repository.clone(),
            },
        },
        app_key: github.private_key.clone(),
    }
}

/// The client over `[github]`, the key asked of `secrets`.
///
/// # Errors
/// [`ClientError`].
pub fn client(github: &GithubConfig, secrets: UriSecretProvider) -> Result<Client, ClientError> {
    let transport = ReqwestTransport::new().map_err(|_| ClientError::Tls)?;
    let rng = OsRng::seeded().map_err(|_| ClientError::Random)?;
    let api = ApiClient::new(transport, SystemClock, rng, DEFAULT_CALL_POLICY);
    let auth = AppAuth::new(app_config(github), api, secrets).map_err(|_| ClientError::Config)?;
    Ok(ScaleSetClient::new(auth))
}

/// The scale set serving `pool`: named after it, in [`RUNNER_GROUP`], its name its one label.
/// Pinned by `tests::should_name_the_scale_set_after_the_pool_when_a_spec_is_made`.
#[must_use]
pub fn spec_of(pool: &PoolName) -> ScaleSetSpec {
    ScaleSetSpec {
        name: pool.as_str().to_owned(),
        runner_group: RUNNER_GROUP.to_owned(),
        labels: vec![pool.as_str().to_owned()],
    }
}

/// The session's health the registration manager reads (P21): minting is frozen only while
/// the session is degraded; any other phase lets the mint ask GitHub, whose answer decides.
#[must_use]
pub const fn health(phase: Phase) -> SessionHealth {
    match phase {
        Phase::Degraded(_) => SessionHealth::Degraded,
        Phase::Unconfigured
        | Phase::Ensured
        | Phase::Opening
        | Phase::Active
        | Phase::Backoff(_)
        | Phase::Closing
        | Phase::Closed => SessionHealth::Healthy,
    }
}

/// Each pool's scale set as its stream last showed it.
#[derive(Debug, Default)]
pub struct Directory {
    sets: Mutex<BTreeMap<PoolName, (ScaleSetId, SessionHealth)>>,
}

impl Directory {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<PoolName, (ScaleSetId, SessionHealth)>> {
        self.sets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records `pool`'s stream state: its scale set once journaled, none before.
    pub fn record(&self, pool: &PoolName, state: &ScaleSetState) {
        let mut sets = self.lock();
        match state.github_id {
            Some(id) => {
                sets.insert(pool.clone(), (id, health(state.phase)));
            }
            None => {
                sets.remove(pool);
            }
        }
    }

    /// Whether every one of `pools` has a scale set journaled.
    #[must_use]
    pub fn covers<'p>(&self, pools: impl IntoIterator<Item = &'p PoolName>) -> bool {
        let sets = self.lock();
        pools.into_iter().all(|pool| sets.contains_key(pool))
    }
}

impl ScaleSetDirectory for Directory {
    fn scale_set(&self, pool: &PoolName) -> Option<(ScaleSetId, SessionHealth)> {
        self.lock().get(pool).copied()
    }

    fn scale_sets(&self) -> BTreeSet<ScaleSetId> {
        self.lock().values().map(|(id, _)| *id).collect()
    }
}

/// How long `doctor`'s request waits for the run's sweep before it answers with what is known.
pub const DOCTOR_WAIT: Duration = Duration::from_secs(15);

/// The reaper's last report, for `mayfly doctor`, and `doctor`'s asks of the run's reaper.
#[derive(Debug)]
pub struct ReaperDesk {
    last: Mutex<Reaper>,
    /// When this process last asked GitHub for every runner (answered or not): P14's hourly
    /// budget, kept across runs so a new run (a flapping link) does not list again at once.
    listed_at: Mutex<Option<Millis>>,
    asked: Notify,
    answered: watch::Sender<u64>,
}

impl Default for ReaperDesk {
    fn default() -> Self {
        Self {
            last: Mutex::new(Reaper::default()),
            listed_at: Mutex::new(None),
            asked: Notify::new(),
            answered: watch::channel(0).0,
        }
    }
}

impl ReaperDesk {
    fn lock(&self) -> MutexGuard<'_, Reaper> {
        self.last.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the desk holds now.
    #[must_use]
    pub fn report(&self) -> Reaper {
        self.lock().clone()
    }

    /// When this process last asked GitHub for every runner, if it did.
    #[must_use]
    pub fn listed_at(&self) -> Option<Millis> {
        *self
            .listed_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Records the last listing a manager asked for (never moving it back).
    pub fn listed(&self, at: Option<Millis>) {
        let mut listed = self
            .listed_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *listed = (*listed).max(at);
    }

    /// Asks the run's reaper for a sweep (`doctor`; it lists only within P14's hourly budget)
    /// and waits for its answer, at most `within`, then answers what the desk holds. With no
    /// run to answer, the wait runs out and the last report is answered.
    pub async fn ask(&self, within: Duration) -> Reaper {
        let mut answered = self.answered.subscribe();
        let seen = *answered.borrow_and_update();
        self.asked.notify_one();
        let _ = tokio::time::timeout(within, answered.wait_for(|n| *n != seen)).await;
        self.report()
    }

    /// Completes once `doctor` asked (a permit is kept when nobody waits).
    pub async fn asked(&self) {
        self.asked.notified().await;
    }

    /// Tells the asker that its sweep was taken (or refused by the budget).
    pub fn answered(&self) {
        self.answered.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Records a sweep that listed.
    pub fn record(&self, report: &SweepReport) {
        let mut last = self.lock();
        last.last = Some(sweep_of(report));
        last.failure = None;
    }

    /// Records a sweep whose listing failed, by its fixed code; the last report is kept.
    pub fn failed(&self, code: &str) {
        self.lock().failure = Some(code.to_owned());
    }
}

fn trigger_code(trigger: SweepTrigger) -> &'static str {
    match trigger {
        SweepTrigger::RunStarted => "run_started",
        SweepTrigger::AfterOutage => "after_outage",
        SweepTrigger::Daily => "daily",
        SweepTrigger::Doctor => "doctor",
    }
}

fn count(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

fn sweep_of(report: &SweepReport) -> Sweep {
    Sweep {
        trigger: trigger_code(report.trigger).to_owned(),
        at_ms: report.at.get(),
        listed: count(report.listed),
        deregistered: count(report.deregistered.len()),
        pending: count(report.pending.len()),
        unrecognised: report
            .unrecognised
            .iter()
            .map(|runner| UnrecognisedRunner {
                id: runner.id.0,
                name: runner.name.clone(),
                scale_set: runner.scale_set.map(|s| s.0),
            })
            .collect(),
        foreign: count(report.foreign),
    }
}

/// One listener per scale set (plan §7.2): the pools whose listener runs in this process. A
/// run's listener holds its pool's lease for its whole life, so a listener left behind by an
/// earlier run of the same process can never poll beside the next one's.
#[derive(Debug, Default)]
pub struct ListenerLeases {
    held: Mutex<BTreeSet<PoolName>>,
}

/// A held lease, released when dropped.
#[derive(Debug)]
pub struct ListenerLease<'l> {
    leases: &'l ListenerLeases,
    pool: PoolName,
}

impl ListenerLeases {
    /// `pool`'s lease, unless a listener holds it. Pinned by
    /// `tests::should_refuse_a_second_lease_when_the_first_is_still_held`.
    #[must_use]
    pub fn acquire(&self, pool: &PoolName) -> Option<ListenerLease<'_>> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.insert(pool.clone()).then(|| ListenerLease {
            leases: self,
            pool: pool.clone(),
        })
    }
}

impl Drop for ListenerLease<'_> {
    fn drop(&mut self) {
        self.leases
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.pool);
    }
}

/// Hands the manager's last listing to the desk when dropped, so a sweep cancelled mid-listing
/// still spends P14's budget for the whole process (see `GithubRun::sweep`).
struct ListingCarry<'a, F: Fn() -> Option<Millis>> {
    desk: &'a ReaperDesk,
    listed: F,
}

impl<F: Fn() -> Option<Millis>> Drop for ListingCarry<'_, F> {
    fn drop(&mut self) {
        self.desk.listed((self.listed)());
    }
}

/// What one run's GitHub loops need from the daemon.
#[derive(Clone, Copy)]
pub struct RunInputs<'r> {
    /// The store.
    pub store: &'r Store,
    /// Its journal, which the consumers' ledger is over.
    pub journal: &'r Journal,
    /// The store clock the ledger reads; it times P12's grace too.
    pub store_clock: AnchoredStoreClock,
    /// The after-commit kicks.
    pub notifier: &'r Notifier,
    /// The client, directory, desk and leases.
    pub side: &'r GithubSide,
    /// The minted JIT configs, held for their launch (LNK-02 takes them).
    pub broker: &'r JitBroker,
    /// This host, which names each session's owner.
    pub host: &'r HostId,
    /// The configured pools: one listener each.
    pub pools: &'r [PoolConfig],
    /// `[github]`: its start-up checks' options.
    pub github: &'r GithubConfig,
    /// A test's pace of P12's grace and the manager's pass ([`crate::supervise::Seams`]);
    /// `None`, as in production, is [`JobEndPace::configured`] from `github`.
    pub job_end: Option<JobEndPace>,
    /// The run's host sessions, which the manager reads epochs from.
    pub sessions: &'r HostSessions,
    /// The run's epoch.
    pub epoch: Epoch,
}

impl std::fmt::Debug for RunInputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunInputs")
            .field("host", self.host)
            .field("pools", &self.pools.len())
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

/// One run's GitHub loops (module docs).
pub struct GithubRun<'r> {
    inputs: RunInputs<'r>,
    listeners: Vec<(PoolName, PoolListener<'r>)>,
    manager: Manager<'r>,
    pace: JobEndPace,
    facts: JobFacts<'r, Journal, SystemClock, OsRng, Notifier>,
    manager_worker: Worker,
    facts_worker: Worker,
    /// Bumped after every listener tick: the reaper's first sweep waits on the directory.
    ticked: watch::Sender<u64>,
    /// A session opened after a long outage.
    outage: Notify,
}

impl std::fmt::Debug for GithubRun<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubRun")
            .field("pools", &self.listeners.len())
            .finish_non_exhaustive()
    }
}

fn worker(inputs: &RunInputs<'_>, config: DeliveryConfig) -> Result<Worker, ClientError> {
    Ok(DeliveryWorker::new(
        inputs.journal.clone(),
        inputs.journal.ledger(inputs.store_clock),
        OsRng::seeded().map_err(|_| ClientError::Random)?,
        SystemClock,
        config,
    ))
}

/// Polls every future until all are done: a join of a set sized at run time, nothing spawned
/// (`crate::supervise`).
async fn join_all(mut futures: Vec<Pin<Box<dyn Future<Output = ()> + '_>>>) {
    std::future::poll_fn(|cx| {
        futures.retain_mut(|f| f.as_mut().poll(cx).is_pending());
        if futures.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// Sleeps `duration`, or less when `cancel` comes first; whether it was cancelled.
async fn sleep_or(cancel: &mut ShutdownSignal, duration: Duration) -> bool {
    tokio::select! {
        biased;
        () = cancel.cancelled() => true,
        () = tokio::time::sleep(duration) => false,
    }
}

/// `work`'s output, or `None` when `cancel` came first: the run's end does not wait for a GitHub
/// call (its deadline is up to two minutes), it drops it, and what it would have recorded is
/// left to the next run (an unanswered mint is an unknown issue, never minted again: I19).
async fn unless_cancelled<T>(
    cancel: &mut ShutdownSignal,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        out = work => Some(out),
    }
}

/// Runs `pass` at once, then again `every` after each one ended, until `cancel`, which drops a pass
/// under way ([`unless_cancelled`]). At once, because a killed run may still lease the streams it was
/// handling: the consumer is given nothing of them until the lease ends, up to four minutes for
/// [`registration_delivery`]'s, and a slot would wait for the first pass with them. Pinned by
/// `tests::should_pass_at_once_and_then_once_an_interval_when_a_run_recovered`.
async fn at_once_and_every<F: Future<Output = ()>>(
    every: Duration,
    mut cancel: ShutdownSignal,
    pass: impl Fn() -> F,
) {
    loop {
        if unless_cancelled(&mut cancel, pass()).await.is_none()
            || sleep_or(&mut cancel, every).await
        {
            return;
        }
    }
}

/// Waits until recovery reported a mode; `false` when the run ended first.
async fn recovered(
    recovered: &mut watch::Receiver<Option<Mode>>,
    cancel: &mut ShutdownSignal,
) -> bool {
    tokio::select! {
        () = cancel.cancelled() => false,
        // `Ok` only: a run whose recovery failed drops the sender
        Ok(_) = recovered.wait_for(Option::is_some) => true,
    }
}

impl<'r> GithubRun<'r> {
    /// The run's listeners, consumers and workers. The registration manager waits
    /// `[github] job_end_grace`, timed by the ledger's store clock (pinned by
    /// `tests::should_time_the_configured_grace_on_the_store_clock_when_a_run_is_built`).
    ///
    /// # Errors
    /// [`ClientError::Random`] when a worker's generator cannot be seeded.
    pub fn new(inputs: RunInputs<'r>) -> Result<Self, ClientError> {
        let listeners = inputs
            .pools
            .iter()
            .map(|pool| {
                let config = ListenerConfig::new(
                    pool.name.clone(),
                    spec_of(&pool.name),
                    match pool.tier {
                        Tier::Trusted => TrustTier::Trusted,
                    },
                    format!("{}-{}", inputs.host, pool.name.as_str()),
                    inputs.epoch,
                )
                .with_policy(pool.trust_policy());
                let listener = Listener::new(inputs.store, &inputs.side.client, config)
                    .with_kicks(inputs.notifier.reconciler.clone());
                (pool.name.clone(), listener)
            })
            .collect();
        let pace = inputs
            .job_end
            .unwrap_or_else(|| JobEndPace::configured(inputs.github));
        let manager = RegistrationManager::new(
            inputs.store,
            inputs.sessions.clone(),
            &inputs.side.client,
            &inputs.side.client,
            &inputs.side.directory,
            inputs.broker,
            registration_config(pace),
        )
        .with_grace_clock(inputs.store_clock);
        // P14's budget outlives the run (a flapping link lists at most once an hour); the busy
        // backoffs, the online deadlines and P12's graces do not, on purpose: a new run waits
        // anew (so runs that all end within the grace never retire by it), and a busy
        // leaked runner's removal may be asked once more at its first step
        manager.seed_listing(inputs.side.reaper.listed_at());
        Ok(Self {
            listeners,
            manager,
            pace,
            facts: JobFacts::new(inputs.store, inputs.epoch),
            manager_worker: worker(&inputs, registration_delivery())?,
            facts_worker: worker(&inputs, DeliveryConfig::default())?,
            ticked: watch::channel(0).0,
            outage: Notify::new(),
            inputs,
        })
    }

    /// Every loop of the run's GitHub side, until `cancel`; each waits for `recovery` first.
    pub async fn serve(&self, recovery: &watch::Receiver<Option<Mode>>, cancel: &ShutdownSignal) {
        let mut loops: Vec<Pin<Box<dyn Future<Output = ()> + '_>>> = Vec::new();
        self.inputs
            .side
            .trust
            .run_started(self.inputs.github.check_fork_pr_setting);
        loops.push(Box::pin(self.check_trust(recovery.clone(), cancel.clone())));
        for (pool, listener) in &self.listeners {
            loops.push(Box::pin(self.listen(
                pool,
                listener,
                recovery.clone(),
                cancel.clone(),
            )));
        }
        loops.push(Box::pin(
            self.consume_facts(recovery.clone(), cancel.clone()),
        ));
        loops.push(Box::pin(
            self.consume_registrations(recovery.clone(), cancel.clone()),
        ));
        loops.push(Box::pin(self.pass(recovery.clone(), cancel.clone())));
        loops.push(Box::pin(self.reap(recovery.clone(), cancel.clone())));
        join_all(loops).await;
    }

    /// Records `pool`'s stream state in the directory, then wakes the reaper's first wait.
    async fn refresh(&self, pool: &PoolName) {
        match self.inputs.store.load::<ScaleSet>(pool.as_str()).await {
            Ok(state) => self.inputs.side.directory.record(pool, &state),
            Err(_) => tracing::warn!(pool = pool.as_str(), "scale_set_unread"),
        }
        self.ticked.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// One pool's listener (module docs).
    async fn listen(
        &self,
        pool: &PoolName,
        listener: &PoolListener<'r>,
        mut recovery: watch::Receiver<Option<Mode>>,
        mut cancel: ShutdownSignal,
    ) {
        if !recovered(&mut recovery, &mut cancel).await {
            return;
        }
        let gate = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            gate = self.inputs.side.trust.decided() => gate,
        };
        if gate != Gate::Open {
            return;
        }
        let Some(_lease) = self.inputs.side.leases.acquire(pool) else {
            tracing::error!(pool = pool.as_str(), "listener_lease_held");
            return;
        };
        let (ensured, mut seen) = watch::channel(None::<ScaleSetId>);
        // the runner-group report runs beside the ticks, never in their way: a slow read delays
        // no session open and no poll, and a newer ensure replaces an older one
        let report = async {
            while seen.changed().await.is_ok() {
                let id = *seen.borrow_and_update();
                if let Some(id) = id {
                    self.report_group(pool, id).await;
                }
            }
            std::future::pending::<()>().await;
        };
        let close = tokio::select! {
            biased;
            close = self.drive(pool, listener, &mut cancel, &ensured) => close,
            () = report => false,
        };
        if !close {
            return;
        }
        match tokio::time::timeout(LISTENER_CLOSE, listener.close()).await {
            Ok(Ok(Tick::Closed)) => {}
            Ok(Ok(_) | Err(_)) | Err(_) => {
                tracing::warn!(pool = pool.as_str(), "listener_close_failed");
            }
        }
    }

    /// The ticks of `pool`'s listener until `cancel` (`true`: close the session) or a fence
    /// (`false`); each ensure is handed to the runner-group report through `ensured`.
    async fn drive(
        &self,
        pool: &PoolName,
        listener: &PoolListener<'r>,
        cancel: &mut ShutdownSignal,
        ensured: &watch::Sender<Option<ScaleSetId>>,
    ) -> bool {
        self.refresh(pool).await;
        let mut lost_since: Option<tokio::time::Instant> = None;
        let mut retry = LISTENER_RETRY;
        loop {
            let ticked = tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                ticked = listener.tick() => ticked,
            };
            match ticked {
                Ok(Tick::Waiting(until)) => {
                    let now = self.inputs.store.clock().now().get();
                    let wait = Duration::from_millis(until.get().saturating_sub(now))
                        .clamp(WAIT_FLOOR, WAIT_CAP);
                    if sleep_or(cancel, wait).await {
                        break;
                    }
                    continue;
                }
                Ok(Tick::Opened(_)) => {
                    if lost_since.is_some_and(|since| since.elapsed() >= LONG_OUTAGE) {
                        self.outage.notify_one();
                    }
                    lost_since = None;
                }
                Ok(Tick::SessionLost(_) | Tick::OpenFailed(_)) => {
                    lost_since.get_or_insert_with(tokio::time::Instant::now);
                }
                Ok(Tick::Ensured(id)) => {
                    ensured.send_replace(Some(id));
                }
                // a poll that answered: the session lives, whatever failed around it
                Ok(Tick::Polled(polled)) if polled.poll_failure.is_none() => {
                    lost_since = None;
                    let gap = (!matches!(polled.recorded, Some(Recorded::Refused(_))))
                        .then_some(polled.gap);
                    let now = self.inputs.store.clock().now();
                    self.inputs.side.polls.answered(pool, gap, now);
                }
                Ok(_) => {}
                Err(ListenerError::Fenced) => {
                    tracing::warn!(pool = pool.as_str(), "listener_fenced");
                    return false;
                }
                Err(error) => {
                    let code = match &error {
                        ListenerError::Store(_) => "store",
                        ListenerError::Refused(code) => *code,
                        ListenerError::Name(_) => "name",
                        ListenerError::Fenced => "fenced",
                    };
                    tracing::warn!(
                        pool = pool.as_str(),
                        code,
                        retry_s = retry.as_secs(),
                        "listener_tick_failed"
                    );
                    if sleep_or(cancel, retry).await {
                        break;
                    }
                    retry = retry.saturating_mul(2).min(WAIT_CAP);
                    self.refresh(pool).await;
                    continue;
                }
            }
            retry = LISTENER_RETRY;
            self.refresh(pool).await;
        }
        true
    }

    /// The run's start-up trust checks (`crate::trust`): the App's permissions first, then the
    /// fork-PR setting, which the listeners wait on.
    async fn check_trust(
        &self,
        mut recovery: watch::Receiver<Option<Mode>>,
        mut cancel: ShutdownSignal,
    ) {
        if !recovered(&mut recovery, &mut cancel).await {
            return;
        }
        let desk = &self.inputs.side.trust;
        let client = &self.inputs.side.client;
        match unless_cancelled(&mut cancel, client.granted_permissions()).await {
            None => return,
            Some(Ok(granted)) => {
                let needed = needed_permissions(self.inputs.github, self.inputs.pools);
                let gap = compare_permissions(&needed, &granted);
                for permission in &gap.missing {
                    tracing::warn!(permission = permission.as_str(), "app_permission_missing");
                }
                desk.permissions(&gap);
            }
            Some(Err(e)) => {
                tracing::warn!(failure = e.failure.as_str(), "app_permissions_unread");
            }
        }
        if !self.inputs.github.check_fork_pr_setting {
            return;
        }
        let mut wait = Duration::from_secs(30);
        loop {
            let Some(answer) = unless_cancelled(&mut cancel, client.fork_pr_workflows_run()).await
            else {
                return;
            };
            let state = fork_state(&answer);
            desk.fork_pr_setting(state);
            match (state, &answer) {
                ("passed", _) => return,
                ("refused", _) => {
                    tracing::error!(
                        pools = self.inputs.pools.len(),
                        "pools_refused_fork_pr_setting"
                    );
                    return;
                }
                (_, Err(e)) => {
                    tracing::warn!(
                        failure = e.failure.as_str(),
                        state,
                        "fork_pr_setting_unread"
                    );
                }
                (_, Ok(_)) => {}
            }
            if sleep_or(&mut cancel, wait).await {
                return;
            }
            wait = wait.saturating_mul(2).min(WAIT_CAP);
        }
    }

    /// The runner-group report of `pool`, whose scale set `id` was just ensured
    /// (`crate::trust`): only for a pool that lists allowed repositories.
    async fn report_group(&self, pool: &PoolName, id: ScaleSetId) {
        let desk = &self.inputs.side.trust;
        let Some(config) = self.inputs.pools.iter().find(|p| &p.name == pool) else {
            return;
        };
        if config.allowed_repositories.is_empty() {
            return;
        }
        let client = &self.inputs.side.client;
        let admits = async {
            let set = client.get_scale_set(id).await?;
            client.runner_group_admits_public(set.runner_group_id).await
        };
        match admits.await {
            Ok(admits) => {
                if !admits {
                    tracing::warn!(
                        pool = pool.as_str(),
                        "runner_group_admits_no_public_repository"
                    );
                }
                desk.group_admits_public(pool.as_str(), admits);
            }
            Err(e) => {
                let code = e.failure.as_str();
                tracing::warn!(pool = pool.as_str(), failure = code, "runner_group_unread");
                desk.unreported(pool.as_str(), code);
            }
        }
    }

    /// P12's consumer of recorded messages.
    async fn consume_facts(
        &self,
        mut recovery: watch::Receiver<Option<Mode>>,
        mut cancel: ShutdownSignal,
    ) {
        if !recovered(&mut recovery, &mut cancel).await {
            return;
        }
        let kicks: &Kicks = &self.inputs.notifier.job_facts;
        Consuming::new(&self.facts_worker, &self.facts, kicks)
            .await
            .run(cancel)
            .await;
    }

    /// The registration manager's consumer (P9, P11, P13).
    async fn consume_registrations(
        &self,
        mut recovery: watch::Receiver<Option<Mode>>,
        mut cancel: ShutdownSignal,
    ) {
        if !recovered(&mut recovery, &mut cancel).await {
            return;
        }
        let kicks: &Kicks = &self.inputs.notifier.registration;
        // a mint may wait minutes on GitHub: the run's end cuts it, its stream released
        Consuming::new(&self.manager_worker, &self.manager, kicks)
            .await
            .run(cancel)
            .await;
    }

    /// The manager's level-triggered pass ([`at_once_and_every`]).
    async fn pass(&self, mut recovery: watch::Receiver<Option<Mode>>, mut cancel: ShutdownSignal) {
        if !recovered(&mut recovery, &mut cancel).await {
            return;
        }
        at_once_and_every(self.pace.pass_every, cancel, || async {
            let report = self.manager.pass().await;
            if !report.failed.is_empty() {
                tracing::warn!(failed = report.failed.len(), "registration_pass_failed");
            }
        })
        .await;
    }

    /// P14's sweeps (module docs).
    async fn reap(&self, mut recovery: watch::Receiver<Option<Mode>>, mut cancel: ShutdownSignal) {
        let desk = &self.inputs.side.reaper;
        // until recovery reported, `doctor` gets the desk's report at once
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                Ok(_) = recovery.wait_for(Option::is_some) => break,
                () = desk.asked() => desk.answered(),
            }
        }
        let pools: Vec<&PoolName> = self.inputs.pools.iter().map(|p| &p.name).collect();
        // run start: once every pool's scale set is journaled (a sweep before that would read
        // our own scale sets' runners as foreign); `doctor` meanwhile gets the desk's report
        let mut ticked = self.ticked.subscribe();
        while !self.inputs.side.directory.covers(pools.iter().copied()) {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = desk.asked() => desk.answered(),
                changed = ticked.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
        if unless_cancelled(&mut cancel, self.sweep(SweepTrigger::RunStarted))
            .await
            .is_none()
        {
            return;
        }
        let mut daily = tokio::time::Instant::now() + DAILY;
        loop {
            let trigger = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                () = desk.asked() => SweepTrigger::Doctor,
                () = self.outage.notified() => SweepTrigger::AfterOutage,
                () = tokio::time::sleep_until(daily) => {
                    daily = tokio::time::Instant::now() + DAILY;
                    SweepTrigger::Daily
                }
            };
            if unless_cancelled(&mut cancel, self.sweep(trigger))
                .await
                .is_none()
            {
                return;
            }
            if trigger == SweepTrigger::Doctor {
                desk.answered();
            }
        }
    }

    /// One sweep, its listing handed to the desk however it ends: P14's budget is spent once
    /// GitHub is asked, answered or not, so a run cancelled while the listing is in flight still
    /// carries it to the next run. Pinned by
    /// `tests/daemon.rs::github::should_list_once_when_a_run_is_cut_while_its_listing_is_in_flight`.
    async fn sweep(&self, trigger: SweepTrigger) {
        let desk = &self.inputs.side.reaper;
        let carry = ListingCarry {
            desk,
            listed: || self.manager.last_listing(),
        };
        let swept = self.manager.sweep(trigger).await;
        drop(carry);
        match swept {
            Ok(report) => desk.record(&report),
            Err(SweepError::BudgetSpent { .. }) => {}
            Err(SweepError::GitHub(failure)) => {
                let code = failure.as_str();
                tracing::warn!(code, "reaper_listing_failed");
                desk.failed(code);
            }
            Err(SweepError::Journal(code)) => {
                tracing::warn!(code, "reaper_journal_unread");
                desk.failed(code);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mayfly_control_domain::scaleset::{DegradedCause, LossCause};

    use super::*;

    fn pool(name: &str) -> PoolName {
        PoolName::new(name).unwrap_or_else(|e| panic!("{e:?}"))
    }

    fn github() -> GithubConfig {
        GithubConfig {
            scope: GithubScope::Repository {
                organisation: "acme".to_owned(),
                repository: "widgets".to_owned(),
            },
            app_client_id: "Iv1.synthetic".to_owned(),
            installation_id: 7,
            private_key: mayfly_domain::SecretRef::File {
                path: std::path::PathBuf::from("/synthetic/key.pem"),
            },
            api_url: mayfly_adapter_github::parse_base("https://ghes.example/api/v3")
                .unwrap_or_else(|e| panic!("{e:?}")),
            web_url: mayfly_adapter_github::parse_base("https://ghes.example")
                .unwrap_or_else(|e| panic!("{e:?}")),
            check_fork_pr_setting: false,
            job_end_grace: Duration::from_secs(90),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn should_pass_at_once_and_then_once_an_interval_when_a_run_recovered() {
        // given
        let shutdown = crate::supervise::Shutdown::new();
        let started = tokio::time::Instant::now();
        let passes = Mutex::new(Vec::new());

        // when: three passes, the last of which ends the run
        at_once_and_every(PASS_EVERY, shutdown.signal(), || async {
            let mut passes = passes.lock().unwrap_or_else(PoisonError::into_inner);
            passes.push(started.elapsed());
            if passes.len() == 3 {
                shutdown.cancel();
            }
        })
        .await;

        // then: the first at once
        let passes = passes.into_inner().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(passes, [Duration::ZERO, PASS_EVERY, 2 * PASS_EVERY]);
    }

    #[test]
    fn should_take_the_configured_grace_when_the_managers_timing_is_built() {
        // given
        let github = github();

        // when
        let pace = JobEndPace::configured(&github);
        let config = registration_config(pace);

        // then: P12's grace alone differs from the defaults
        assert_eq!(pace.pass_every, PASS_EVERY);
        assert_eq!(config.job_end_grace, Millis::new(90_000));
        assert_eq!(
            RegistrationConfig {
                job_end_grace: RegistrationConfig::default().job_end_grace,
                ..config
            },
            RegistrationConfig::default()
        );
    }

    #[test]
    fn should_time_the_configured_grace_on_the_store_clock_when_a_run_is_built() {
        // given: what a daemon gives each run, its store clock anchored a second after 1970
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let journal = Journal::open(
            &dir.path().join("journal.sqlite3"),
            mayfly_adapter_sqlite::SqliteOptions::new(SystemClock.now()),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let notifier = Notifier::new();
        let rng = OsRng::seeded().unwrap_or_else(|e| panic!("{e}"));
        let store = AggregateStore::new::<mayfly_control_domain::ControlAggregates>(
            journal.clone(),
            SystemClock,
            rng,
            notifier.clone(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let github = github();
        let secrets = UriSecretProvider::from_process(&[], Duration::from_secs(1));
        let side = GithubSide::new(client(&github, secrets).unwrap_or_else(|e| panic!("{e:?}")));
        let (broker, sessions) = (JitBroker::new(), HostSessions::new());
        let host = HostId::new("host0").unwrap_or_else(|e| panic!("{e}"));
        let anchor = Millis::new(1_000);

        // when
        let run = GithubRun::new(RunInputs {
            store: &store,
            journal: &journal,
            store_clock: AnchoredStoreClock::anchored_at(anchor),
            notifier: &notifier,
            side: &side,
            broker: &broker,
            host: &host,
            pools: &[],
            github: &github,
            job_end: None,
            sessions: &sessions,
            epoch: Epoch::new(1),
        })
        .unwrap_or_else(|e| panic!("{e:?}"));

        // then: `[github] job_end_grace` and the minute's pass; the anchored clock, half a
        // century behind the wall clock, times the grace
        assert_eq!(run.pace, JobEndPace::configured(&github));
        assert_eq!(run.manager.config().job_end_grace, Millis::new(90_000));
        let (timed, wall) = (run.manager.grace_now(), SystemClock.now());
        assert!(timed >= anchor && timed.get() < wall.get() / 2, "{timed:?}");
    }

    #[test]
    fn should_scope_the_app_to_the_repository_when_the_config_names_one() {
        // given
        let github = github();

        // when
        let app = app_config(&github);

        // then
        assert_eq!(
            app.scope,
            Scope::Repository {
                owner: "acme".to_owned(),
                repo: "widgets".to_owned()
            }
        );
        assert_eq!(
            app.config_url().as_str(),
            "https://ghes.example/acme/widgets"
        );
        assert_eq!(
            app.registration_token_url().as_str(),
            "https://ghes.example/api/v3/repos/acme/widgets/actions/runners/registration-token"
        );
    }

    #[test]
    fn should_keep_each_sweep_and_the_latest_listing_when_the_desk_records_them() {
        // given
        use mayfly_control::registration::UnrecognisedRunner as Unrecognised;
        use mayfly_control_domain::registration::RunnerId;
        let desk = ReaperDesk::default();
        let report = |trigger| SweepReport {
            trigger,
            at: Millis::new(5),
            listed: 2,
            deregistered: vec![RunnerId(1)],
            pending: Vec::new(),
            unrecognised: vec![Unrecognised {
                id: RunnerId(9),
                name: "mf-stray".to_owned(),
                scale_set: Some(ScaleSetId(3)),
            }],
            awaiting_issue_unknown: 0,
            foreign: 1,
        };

        // when
        let mut triggers = Vec::new();
        for trigger in [
            SweepTrigger::RunStarted,
            SweepTrigger::AfterOutage,
            SweepTrigger::Daily,
            SweepTrigger::Doctor,
        ] {
            desk.record(&report(trigger));
            triggers.push(desk.report().last.map(|s| s.trigger));
        }
        desk.failed("unavailable");
        let failed = desk.report();
        desk.listed(Some(Millis::new(10)));
        desk.listed(Some(Millis::new(4)));
        desk.listed(None);

        // then
        assert_eq!(
            triggers,
            ["run_started", "after_outage", "daily", "doctor"].map(|t| Some(t.to_owned()))
        );
        let last = failed.last.unwrap_or_else(|| panic!("a sweep"));
        assert_eq!((last.listed, last.deregistered, last.foreign), (2, 1, 1));
        assert_eq!(last.unrecognised[0].scale_set, Some(3));
        assert_eq!(failed.failure.as_deref(), Some("unavailable"));
        assert_eq!(desk.listed_at(), Some(Millis::new(10)), "never moved back");
    }

    #[test]
    fn should_give_a_handle_more_than_a_mints_call_budget_when_the_manager_is_delivered_to() {
        // given
        let config = registration_delivery();

        // when
        let budget = config.handle_budget();

        // then: the whole call budget, `Retry-After` waits included, fits in one handle
        assert!(
            budget.get() > DEFAULT_CALL_POLICY.deadline.get(),
            "{config:?}"
        );
        assert_eq!(budget, config.handle_deadline, "not clamped by the lease");
    }

    #[test]
    fn should_name_the_scale_set_after_the_pool_when_a_spec_is_made() {
        // given
        let lin = pool("lin");

        // when
        let spec = spec_of(&lin);

        // then
        assert_eq!(spec.name, "lin");
        assert_eq!(spec.runner_group, "Default");
        assert_eq!(spec.labels, ["lin"]);
    }

    #[test]
    fn should_refuse_a_second_lease_when_the_first_is_still_held() {
        // given
        let leases = ListenerLeases::default();
        let lin = pool("lin");

        // when
        let first = leases.acquire(&lin);
        let second = leases.acquire(&lin);
        let other = leases.acquire(&pool("mac"));
        drop(first);
        let after = leases.acquire(&lin);

        // then
        assert!(second.is_none());
        assert!(other.is_some());
        assert!(after.is_some());
    }

    #[test]
    fn should_freeze_minting_only_when_the_session_is_degraded() {
        // given
        let phases = [
            Phase::Unconfigured,
            Phase::Ensured,
            Phase::Opening,
            Phase::Active,
            Phase::Backoff(LossCause::Failed),
            Phase::Closing,
            Phase::Closed,
        ];

        // when
        let healths: Vec<SessionHealth> = phases.into_iter().map(health).collect();
        let degraded = health(Phase::Degraded(DegradedCause::ProtocolDrift));

        // then
        assert!(healths.iter().all(|h| *h == SessionHealth::Healthy));
        assert_eq!(degraded, SessionHealth::Degraded);
    }
}
