//! `mayflyd --role all`: both planes of one host in one process, joined by the in-process link
//! (plan §3, §10; ADR 0091).
//!
//! # Start-up (plan §10, P1)
//!
//! 0. The places: the configuration's `state_dir` and `tart_home`, else the platform's
//!    ([`crate::paths`], ADR 0091 decision 5); each is created `0700` when missing.
//! 1. **The owner lease**: the state-dir lock ([`StateDirLock`]), which on SQLite is the one
//!    control plane per store of `doc/event-store.md` §4.5; a second daemon exits 69.
//! 2. The host's identity ([`crate::identity`]; never generated beside an existing journal),
//!    then the journal opened and migrated (the adapter takes its backup before a migration).
//! 3. The data plane from observation only: the epoch floor read from `TART_HOME`
//!    ([`FloorFile`], fail closed: unreadable, or missing while the host holds mayfly's VMs or
//!    bases, refuses the start, ADR 0026), the image registry's bases recovered
//!    (`TartImageStore::recover`, ADR 0087), and the executor's ledger rebuilt from the
//!    provider, the image store and the host probe ([`Executor::start`]). The service's run starts
//!    no lower than the highest floor its records hold for this journal and host, in any
//!    `TART_HOME`. A session whose floor it cannot note there is entered, but makes and starts
//!    no VM and offers no runner until the note succeeds.
//! 4. **A run** ([`Startup::open`]): stored kinds and structure verified (§6.3), projections
//!    prepared, `StartRun`, the data plane's hello, `MintEpoch` above the journal and the floor,
//!    admission closed, the welcome; the data plane raises its floor (fsync) and enters.
//! 5. The pools of the configuration are applied (`ConfigurePool` when one changed): the
//!    static demand (`min_prepared`, `max_running`) the reconciler reads. Then each pool's
//!    image, from its manifest ([`crate::manifest`], read and checked against the deployment
//!    at [`load`]), is registered, its verification recorded and the pool pinned to it
//!    (`mayfly_control::images`, OPS-02, ADR 0091), which the placement manager then places.
//! 6. An inventory is asked for at once (`ReportInventory`, sent on the link outside the
//!    journal: a read with no effect, ADR 0091 decision 4), and every inventory goes to
//!    [`Startup::recover`] (the same `Startup` for every pass of the run, CP-04) until it
//!    completes, which opens admission, or reports safe mode. **While only the image listing
//!    is missing** (OPS-01C: every attempt classified, a base placed), the saga's deadline
//!    timer, the attempt saga and the directive relay already run, so finished VMs are
//!    deleted; the link sink holds `CloneVm`, `StartVm`, `VerifyGuest` and `LaunchRunner`;
//!    held cleanups are reconsidered; and each later inventory is recorded and passed to
//!    [`Startup::complete_placements`] instead, which completes recovery once the images are
//!    listed, or reports safe mode. `status` says `run.cleanup` meanwhile. Pinned by
//!    `crates/mayfly-cli/tests/e2e_mayflyd/lost_base.rs::should_delete_the_finished_vm_and_admit_nothing_when_the_images_cannot_be_listed`
//!    and `should_hold_the_next_start_when_the_images_cannot_be_listed` beside it.
//! 7. Once recovery completes, the saga's deadline timer, the reconciler and the image
//!    placement manager start. After the placement manager's first pass, failed or not, which
//!    tells the daemon the base names a clone is composed with, the directive relay's backoffs
//!    are ended (a held directive goes out at once) and the durable consumers catch up, each
//!    with its own worker (`catch_up` per consumer, ES-05): the attempt saga, the directive
//!    relay and the placement relay; then one complete pass of the terms policy (P4, CP-08) applies each pool's terms
//!    to this host; once all of that succeeded, one ready line is reported ([`Ready`]), and the
//!    terms policy's own loop starts. The breaker and quarantine policies (P15, P16, CP-06)
//!    consume in a loop of their own from recovery on, in safe mode too: they only journal, and
//!    the ready line does not wait for them. So does the loop that escalates quarantine cases
//!    and asks for listings while an effect is of unknown outcome (P16, P19,
//!    `crate::attention`).
//!
//! # The operator socket (RT-03)
//!
//! Right after the state-dir lock, the socket is opened at [`paths::socket`] (`0600`, in a
//! directory private to the daemon's user: [`Listener`]), and it is served for the daemon's
//! whole life, across runs, beside them ([`crate::operator::server`]); it stops accepting when
//! the root is cancelled (or the last run ended), lets commands in flight finish for at most
//! [`SHUTDOWN_DEADLINE`], in parallel with the runs' own stop, and removes its file. `mayfly status` reads the run from the `HostRun`
//! stream, its `ready` field from this daemon's ready signal (set just before each ready line,
//! cleared when a run starts) and the sizing measured at start-up, which `mayflyd` wrote to
//! stderr before RT-03 (RT-06's note).
//!
//! While the run lasts: every observation goes through the inbox (P8); every later inventory
//! also goes to [`Startup::resume_held`] while an attempt's cleanup is held (CP-04); each
//! consumer drains its kicks, looks again when a stream a dead worker leases (or one backed off)
//! can be claimed, and catches up on a coarse timer ([`COARSE`]; `crate::consume`); a stored kind
//! this build cannot decode, met by a save, enters safe mode (§6.3 rule 4).
//!
//! # A session that ends is a run that ends
//!
//! The control plane mints a new epoch for every data-plane session (plan §3.2), and `HostRun`
//! mints once per run, so a link that ends (the data plane's serve returned) ends the run: the
//! next run's `StartRun` records the previous one unclean and mints above it, and the data
//! plane enters the new session with its ledger kept. `formal/link.qnt`'s reconnect and
//! `formal/recovery.qnt`'s restart already model exactly this, so no model changes. A run that
//! ends before its recovery completed stops the daemon (exit 1) rather than loop.
//! [`SessionCut`] ends a session on request: the seam a test loses the link through (production
//! never cuts). It is one of the run's test [`Seams`]; the others give P12's grace a pace a test
//! can wait for, and fail the first saves of observations.
//!
//! # Shutdown (P24)
//!
//! SIGTERM, or terminal mode's third Ctrl-C, cancels the root ([`Stops::force`]). Each
//! supervised loop ends between two units of work, so no save is cut; nothing more is admitted
//! or acquired (the reconciler has stopped); `BeginShutdown` and `EndRun` record a clean end;
//! the control plane's link halves are dropped, and the data plane's serve returns once every
//! effect in flight finished. VMs are left running under their shims (ADR 0037) for the next
//! start to adopt. The loops are bounded by [`SHUTDOWN_DEADLINE`] and the runtime by
//! [`RUNTIME_SHUTDOWN`], under a service manager's own.
//!
//! # Terminal mode's graceful stop (RT-05a, RT-05b, ADR 0031's amendments)
//!
//! The first Ctrl-C ([`Stops::graceful`]) stops working here. Once the run's recovery
//! completed in normal mode, the reconciler plans this host as draining for the rest of the run
//! ([`Reconciler::set_stopping`]: nothing reserved, started or granted; prepared, granted and
//! listening attempts retired `drain`; unstarted reservations released), the registration
//! manager removes a listening runner at GitHub before its VM may stop (P11; a busy answer keeps
//! both), and the attempt saga
//! stops and deletes each retired VM with its ownership proof (ADR 0026) as after any
//! retirement: never a base, a foreign VM or an unrecorded one. The stop reads the host's
//! leases after every commit; once every lease left is quarantined (an operator's case, never
//! deleted automatically, ADR 0025), or none is left, the run ends as P24 records it and the
//! daemon exits 0, releasing the state-dir lock. A busy job keeps its lease, so the stop waits
//! for it; the listener and the job facts run until the run ends, so its end is read and its
//! attempt retired as at any other time. No drain is recorded on the host's stream, so a forced stop or a crash leaves
//! nothing the next start must undo; the capacity inputs the stopping passes record are
//! re-planned by the next run's passes.
//!
//! The wait is bounded by `[shutdown] busy_wait` (default 30 minutes) from the first Ctrl-C;
//! when it runs out, or on the third Ctrl-C or SIGTERM, the stop is P24 above: what is not done
//! stays recorded (retirements, pending deletes) and the next start's recovery continues it
//! (`formal/recovery.qnt`'s `forcedStopMidDeleteIsFinishedByTheNextStartTest`). In safe mode,
//! or once a stored kind this build cannot decode was met, nothing destructive may run (I29),
//! so the first Ctrl-C is P24 at once. Pinned by
//! `tests/daemon.rs::placement::should_delete_the_idle_vms_and_exit_when_ctrl_c_is_pressed_once`,
//! `should_force_p24_when_ctrl_c_is_pressed_a_third_time_during_the_wait` and
//! `should_take_p24_when_the_busy_wait_runs_out`; over runners and a real job by `mayfly-cli`'s
//! `tests/e2e_mayflyd/terminal_stop.rs`.
//!
//! Under `--role control` it is the same stop for as long as the data plane stays. Once that one
//! leaves (a Ctrl-C in a terminal both share reaches it too) nothing can stop a VM, so the stop
//! ends at once, a running job not waited for. Pinned by `terminal_stop.rs`'s
//! `should_follow_the_job_to_its_end_when_ctrl_c_reaches_the_control_plane_alone`,
//! `should_end_without_waiting_for_the_job_when_one_ctrl_c_reaches_both_planes` and
//! `should_end_the_stop_when_the_data_plane_leaves_while_the_job_is_waited_for`.
//!
//! # Seams left for later tasks
//!
//! GitHub (RT-07, `crate::github`): one client over `[github]`, its App key asked of a provider
//! built here ([`UriSecretProvider::from_process`], which withholds every `env:` name from
//! children); each run drives one listener per pool, the job facts and the registration manager
//! as durable consumers, the manager's pass at its start and once a minute, and the reaper's sweeps (at run start
//! once the scale sets are journaled, daily, after a long outage, on `doctor`). Recovery is
//! still handed no GitHub view, so every runner reads `unreachable` (never `absent`) and a held
//! cleanup stays held (CP-04H; RT-08 draws it from the registrations and a listing); the data
//! plane's [`LaunchStore`] is shared with the guest transport and filled by the link's
//! data-plane end from the daemon's one [`JitBroker`] (LNK-02), which the registration manager
//! mints into. Image placement (CP-07): the
//! placement manager places every pool's pin (step 5) on this host and [`Placements`] follows
//! its passes; the terms policy (P4, CP-08) applies each pool's terms to this host, open once
//! the pool is active, pinned and its pin's breaker not tripped. The reconciler's pass is P2's
//! driver (CP-10): it starts each reservation once its pin is materialised on this host, and
//! the attempt saga then prepares its VM over the provider; a VM that becomes Prepared kicks a
//! pass at once (`Notifier::prepared`), so a grant does not wait for the interval (nothing
//! grants under `mayflyd` until a trusted job is recorded: on github.com's direct flow only
//! once GH-08 and GH-10 classify assignments; an acquired GHES offer is one). Logging (RT-04) and
//! the watchdog's `crash_loop` (OPS-05) are separate tasks.
//!
//! # The control plane alone (`--role control`, LNK-01, ADR 0094)
//!
//! [`run_control`] is the same start-up and the same runs, with three differences. It builds no
//! data plane: it reads its host's facts itself (`host_facts`, never `tart`) and binds the link
//! socket ([`crate::link_socket`]). Each run begins when a data plane it can serve said hello, so
//! nothing is journaled while none is there. And a link that ends, before recovery completed
//! included, is followed by the wait for the next data plane instead of an exit, the runs spaced
//! while sessions stay short (`run_joined`). It answers its operator throughout, `run.ready` false
//! between runs. Pinned by `tests/daemon.rs::roles`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mayfly_adapter_host::{HostConfig as ProbeConfig, OsProbe, ProviderView, ReadFailed, VmShape};
use mayfly_adapter_link::inproc;
use mayfly_adapter_secrets::UriSecretProvider;
use mayfly_adapter_sqlite::{OpenError, SqliteJournal, SqliteLedger, SqliteOptions};
use mayfly_adapter_tart::bases::SignaturePolicy;
use mayfly_adapter_tart::{
    BaseRecords, Deadlines, FloorFile, FloorUnreadable, GivenUpFolder, GuestConfig, GuestDeadlines,
    GuestLauncher, Home, Homes, HomesGuest, HomesProvider, ImageConfig, ImageDeadlines,
    RegistryManifests, RunnerPlatform, ShimProgram, TartConfig, TartGuestTransport, TartImageStore,
    TartProvider,
};
use mayfly_control::breaker::BreakerPolicy;
use mayfly_control::delivery::{
    DeliveryConfig, DeliveryWorker, DirectiveRelay, Kicks, LinkSink, PlacementRelay,
    PlacementRelayConfig, SinkConfig,
};
use mayfly_control::images::{self, CatalogError, PinError};
use mayfly_control::inbox::Inbox;
use mayfly_control::inventories::{INVENTORY_DEADLINE, Inventories};
use mayfly_control::placement::{PlacementConfig, PlacementIndex, PlacementManager};
use mayfly_control::projection::{self, BuildId};
use mayfly_control::quarantine::QuarantinePolicy;
use mayfly_control::reconciler::{Reconciler, ReconcilerConfig};
use mayfly_control::recovery::{
    Recovery, Startup, StartupConfig, StartupError, enter_safe_mode, session_ended,
};
use mayfly_control::registration::JitBroker;
use mayfly_control::saga::{AttemptSaga, SagaConfig};
use mayfly_control::sessions::HostSessions;
use mayfly_control::store::{
    AggregateStore, Clock as _, Outcome, SaveError, SaveRequest, stream_of,
};
use mayfly_control::terms::{TermsConfig, TermsPolicy};
use mayfly_control_domain::attempt::GuestOs as DomainOs;
use mayfly_control_domain::host::{Host, LeasePhase};
use mayfly_control_domain::image::Verification;
use mayfly_control_domain::operations::hostrun::{HostRun, HostRunCommand, SafeModeReason};
use mayfly_control_domain::pool::{ConfigurePool, Pool, PoolCommand, PoolConfig, TrustTier};
use mayfly_control_domain::{Actor, Command, ControlAggregates};
use mayfly_data::{
    Config as DataConfig, Executor, FloorFailed, FloorStore, HostReading, Inventory, LaunchSecrets,
    LaunchStore, Ports,
};
use mayfly_data_domain::Sizing;
use mayfly_domain::{
    CommandId, Deadline, DirectiveId, Epoch, HostId, ImageDigest, Millis, OwnedVmName, PoolName,
    ProviderInstanceId, Resources, Secret,
};
use mayfly_protocol::{
    Directive, DirectiveKind, LaunchConfigSink, LaunchTarget, Mode, ObservationKind,
    ProtocolVersion, PutRefused, SUPPORTED, SecretHandle,
};
use sha2::{Digest as _, Sha256};
use tokio::sync::watch;

use crate::attention::{Attention, Hold};
use crate::clocks::{AnchoredStoreClock, DataClock, OsRng, RandomObservationIds, SystemClock};
use crate::config::{Config, ConfigError, ConfigErrorKind, ConfigErrors, GuestOs, LoadError, Tier};
use crate::consume::{Consuming, Durable, Gates, HostSide, host_side};
use crate::data_role::Pace;
use crate::details::{ConfigDetails, Placements};
use crate::exit_code;
use crate::former_bases::{self, FormerBases};
use crate::github::{GithubRun, GithubSide, JobEndPace, RunInputs};
use crate::guest_launchers::{self, LaunchersError};
use crate::identity::{IdentityError, host_id, random_bytes};
use crate::link_socket::{Greeted, LinkListener};
use crate::listings::Listings;
use crate::manifest::{self, Manifest};
use crate::observe::Kept;
use crate::operator;
use crate::operator::server::{BindError, Listener, Operators, Service};
use crate::paths::{self, Places, PlatformEnv, Whereabouts};
use crate::service::places::{self, HistoryError};
use crate::service::plist::LABEL;
use crate::state_dir::{StateDirError, StateDirLock};
use crate::supervise::{
    Cuttable, Notifier, RelayBackoff, Seams, SessionCut, Shutdown, ShutdownSignal, Stops,
    UnsavedObservations,
};
use crate::trusted_file;
use tokio::task::JoinSet;

/// How often every consumer catches up and the reconciler passes without a kick: the
/// level-triggered floor under the kicks (a lost kick costs at most this).
pub const COARSE: Duration = Duration::from_secs(60);

/// The longest a P24 stop takes before the daemon stops waiting for its loops; the runtime is
/// then given [`RUNTIME_SHUTDOWN`] more, so the process exits within 30 s. The service's
/// `ExitTimeOut` is computed from both (`service::plist::EXIT_TIMEOUT`).
pub const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(25);

/// How long the runtime's remaining tasks (blocking file work) get once the daemon stopped.
pub const RUNTIME_SHUTDOWN: Duration = Duration::from_secs(5);

/// The least a timer loop waits between two turns, so a deadline already past is acted on
/// once a turn, never in a busy loop.
pub(crate) const TIMER_FLOOR: Duration = Duration::from_millis(100);

/// The least time between two passes of the terms policy (P4): a kick on a busy host stream
/// waits this long rather than start a pass per commit.
const TERMS_FLOOR: Duration = Duration::from_secs(1);

/// The turns a late first placement pass lets go by (`Seams::late_first_pass`).
const LATE_TURNS: u32 = 10_000;

/// How long the data plane waits between two inventories while nothing asks.
const OBSERVE_EVERY: Millis = Millis::new(30_000);

/// How often the data plane reads the launcher's status in each VM it watches a runner in
/// (DP-09): the longest a runner's exit waits before it is seen, so the most a finished job's
/// VM and slot are held for it. One `tart exec` per watched VM each time; the guests answer from
/// a file.
pub(crate) const RUNNER_STATUS_EVERY: Millis = Millis::new(10_000);

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// The run's actor for the commands of a clean stop.
const SHUTDOWN: &str = "shutdown";

const ID_DOMAIN: &[u8] = b"mayfly-daemon-v1\n";

/// Which planes a `mayflyd` runs (`--role`; LNK-01, ADR 0094). `Control` and `Data` are
/// experimental.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Both planes, joined by the in-process link: the default.
    All,
    /// The control plane alone, which a data plane of the same host joins over the link socket.
    Control,
    /// The data plane alone ([`crate::data_role`]).
    Data,
}

/// What `mayflyd` is started with besides its configuration.
#[derive(Debug, Clone)]
pub struct Options {
    /// The configuration file.
    pub config: PathBuf,
    /// The `tart` executable, absolute (the binary resolves it from `PATH`).
    pub tart: PathBuf,
    /// The `mayfly` executable that runs `mayfly vm-shim` (ADR 0037), absolute.
    pub shim_program: PathBuf,
    /// Where the launchers mayfly ships for its guests are ([`crate::guest_launchers`]).
    pub guest_launchers: guest_launchers::Place,
    /// The environment children may get: [`child_environment`] of the daemon's.
    pub environment: Vec<(OsString, OsString)>,
    /// This build's version.
    pub version: String,
    /// The variables the default places are read from ([`PlatformEnv::from_process`] in the
    /// binary; a test passes its own).
    pub env: PlatformEnv,
    /// The places `service install` wrote into the plist, when this run is the service's: a
    /// configuration that resolves to another state directory starts nothing
    /// ([`DaemonError::Moved`]); another socket or `TART_HOME` is served. Pinned by
    /// `tests/daemon.rs::should_serve_the_configured_socket_when_only_the_socket_differs_from_the_installed_one`
    /// and `should_delete_the_finished_vm_of_the_former_folder_when_the_tart_home_changed`.
    pub installed: Option<Whereabouts>,
}

/// The ready report of a run: recovery completed (or safe mode reported), the host side's
/// consumers (the attempt saga, the directive relay and the placement relay) caught up once,
/// and the terms policy (P4) passed once; the GitHub side's consumers are not waited for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    /// The host.
    pub host: HostId,
    /// The run's epoch.
    pub epoch: Epoch,
    /// The session's mode: `safe` when the journal is not trusted.
    pub mode: Mode,
}

impl std::fmt::Display for Ready {
    /// The ready line: `mayflyd ready host=<id> epoch=<n> mode=<normal|safe>`. Its promise:
    /// start-up recovery of this run has finished (admission opened, or safe mode reported) and
    /// every durable consumer of the host's side (the attempt saga, the directive relay and the
    /// placement relay) has caught up once (its first `catch_up` returned; the GitHub side's
    /// consumers, RT-07, are not waited for: GitHub never holds a run back), and then one
    /// pass of the terms policy completed (CP-08, `TermsReport::complete`): every pool was read
    /// and every pool's terms due on this host were applied at the pool's revision as that pass
    /// last read it, or refused by `Host` (an older revision than it holds, for one); in safe
    /// mode that pass applies nothing and is complete whatever it could not read. A store fault
    /// that persists keeps the line back, as it does a consumer's first catch-up.
    /// Pinned by
    /// `tests/daemon.rs::should_converge_on_the_same_inventory_when_the_daemon_is_killed_and_restarted`
    /// and `tests/daemon.rs::should_apply_the_pools_terms_to_its_host_when_the_pool_is_pinned`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mode = match self.mode {
            Mode::Normal => "normal",
            Mode::Safe => "safe",
        };
        write!(
            f,
            "mayflyd ready host={} epoch={} mode={mode}",
            self.host,
            self.epoch.get()
        )
    }
}

/// Why the daemon stopped other than by a signal.
#[derive(Debug)]
pub enum DaemonError {
    /// The configuration did not load or lacks what the daemon needs.
    Config(LoadError),
    /// The configuration no longer gives the state directory and `TART_HOME` the service was
    /// installed for.
    Moved {
        /// The configuration.
        config: PathBuf,
        /// What the plist says.
        installed: Box<Whereabouts>,
        /// What the configuration gives now.
        configured: Box<Whereabouts>,
    },
    /// The state directory could not be locked or used.
    StateDir(StateDirError),
    /// The state directory or `TART_HOME`, or an ancestor of either, lets someone else swap it
    /// (ADR 0087's layout rule); nothing was written.
    Places(mayfly_adapter_tart::verify::UnsafeLayout),
    /// The host's identity could not be had.
    Identity(IdentityError),
    /// The service's history of the places it used could not be had.
    History(HistoryError),
    /// The journal did not open.
    Journal(OpenError),
    /// The epoch floor exists and does not read.
    Floor(FloorUnreadable),
    /// The epoch floor is missing beside mayfly's own VMs or bases.
    FloorMissing {
        /// The floor file.
        path: PathBuf,
        /// What of mayfly's the host holds.
        evidence: String,
        /// The service's history has seen a floor in this very folder.
        held: bool,
        /// Another `tart_home` the service's daemon used with this state directory, when its
        /// history names one and has seen no floor in this folder.
        before: Option<PathBuf>,
    },
    /// A launcher for a guest the configuration pins a runner for is missing or not whole; nothing
    /// was opened.
    Launchers(LaunchersError),
    /// The image store refused its configuration or its directories.
    Images(mayfly_adapter_tart::ConfigError),
    /// Something the daemon needs at start could not be had, by name.
    Start(&'static str),
    /// A run's start-up failed.
    Startup(StartupError),
    /// The data plane did not enter the session the control plane opened.
    Session(String),
    /// The operator socket could not be opened.
    Socket(BindError),
    /// The link socket of `--role control` could not be opened (LNK-01).
    LinkSocket(BindError),
    /// The link ended before the run's recovery completed.
    SessionLost,
    /// The metrics endpoint `[metrics] listen` names could not be bound (RT-04).
    Metrics(std::io::Error),
}

/// What to do about a missing floor. No message names a command this build does not have.
fn floor_advice(held: bool, before: Option<&Path>) -> String {
    const MOVING: &str = "see \"Moving the Tart folder\" in \
        https://github.com/pzmi/mayfly/blob/main/doc/runbook.md";
    if held {
        "This folder held a floor: mount its disk, or restore the file from a backup. If it was \
         wiped for good, name another, empty folder in `[provider] tart_home`: mayfly starts \
         there, but starts no new job while the wiped one is listed. `mayfly service install \
         --replace --leave-vms` then gives it up, for good."
            .to_owned()
    } else if let Some(before) = before {
        format!(
            "`[provider] tart_home` was {}: put it back, start mayfly once, then name an \
             empty folder ({MOVING}).",
            before.display()
        )
    } else {
        format!(
            "If this folder has been used before, mount its disk or restore the file from a \
             backup. If you have just edited `[provider] tart_home`: put the old value back, \
             start mayfly once, then edit it again ({MOVING})."
        )
    }
}

impl DaemonError {
    /// The exit code (ADR 0031, ADR 0046): the configuration 78, the lock 69, the state
    /// directory, `TART_HOME`, the operator or link socket or the metrics endpoint unusable 73,
    /// anything else [`exit_code::FAILED`].
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Config(e) => e.exit_code(),
            Self::Moved { .. } => exit_code::CONFIG_INVALID,
            Self::StateDir(e) => e.exit_code(),
            Self::Places(_) | Self::Socket(_) | Self::LinkSocket(_) | Self::Metrics(_) => {
                exit_code::STATE_DIR_UNUSABLE
            }
            Self::Identity(_)
            | Self::History(_)
            | Self::Journal(_)
            | Self::Floor(_)
            | Self::FloorMissing { .. }
            | Self::Launchers(_)
            | Self::Images(_)
            | Self::Start(_)
            | Self::Startup(_)
            | Self::Session(_)
            | Self::SessionLost => exit_code::FAILED,
        }
    }

    /// Whether starting again, with nothing changed by anyone, may succeed: what a service
    /// manager that restarts on failure needs to know (`mayflyd --launchd`, ADR 0095). `false`
    /// only for a proven refusal: content that was read and is invalid, a wrong owner, mode or
    /// kind of file, a lock another `mayflyd` holds, a journal of a newer build, a corrupt
    /// floor. Everything that could not be had (an I/O error, a file or volume not there, a
    /// port in use) is `true`, as is a failed probe or session. Pinned by
    /// `tests::should_say_whether_a_restart_can_mend_each_error_when_asked`.
    #[must_use]
    pub fn restart_can_mend(&self) -> bool {
        use mayfly_adapter_tart::ConfigError as Images;
        use mayfly_adapter_tart::verify::UnsafeLayout;
        let layout = |e: &UnsafeLayout| matches!(e, UnsafeLayout::Unreadable(_));
        match self {
            Self::Config(e) => e.may_pass(),
            // the plist and the file were both read: only someone's change ends the difference
            Self::Moved { .. } => false,
            Self::StateDir(e) => matches!(e, StateDirError::Io { .. }),
            Self::Places(e) => layout(e),
            Self::Identity(e) => !matches!(e, IdentityError::Invalid(_)),
            Self::History(e) => matches!(e, HistoryError::Io(..)),
            Self::Journal(e) => !matches!(e, OpenError::SchemaAboveBuild { .. }),
            Self::Floor(e) => e.unread,
            Self::Launchers(e) => e.may_pass(),
            Self::Images(e) => matches!(e, Images::UnsafeLayout(l) if layout(l)),
            Self::Socket(e) | Self::LinkSocket(e) => match e {
                BindError::Directory(l) | BindError::FallbackDirectory(l) => layout(l),
                BindError::Io(_) => true,
                BindError::Occupied(_) | BindError::TooLong(_) => false,
            },
            Self::FloorMissing { .. }
            | Self::Start(_)
            | Self::Startup(_)
            | Self::Session(_)
            | Self::SessionLost
            | Self::Metrics(_) => true,
        }
    }
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(e) => e.fmt(f),
            Self::Moved {
                config,
                installed,
                configured,
            } => write!(
                f,
                "the service was installed for state_dir {}, TART_HOME {} and socket {}, and {} now gives state_dir {}, TART_HOME {} and socket {}: nothing was started. Either put the installed values back, then `launchctl kickstart gui/$(id -u)/{LABEL}`; or install the service for the new ones: `{}`, which first asks a mayflyd at the installed socket for its VMs (to drain them, start it with the installed values)",
                installed.state_dir.display(),
                installed.tart_home.display(),
                installed.socket.display(),
                config.display(),
                configured.state_dir.display(),
                configured.tart_home.display(),
                configured.socket.display(),
                crate::service::replace_command(config),
            ),
            Self::StateDir(e) => e.fmt(f),
            Self::Places(e) => write!(
                f,
                "refusing an unsafe directory layout: {}",
                paths::layout_advice(e)
            ),
            Self::Identity(e) => e.fmt(f),
            Self::History(e) => e.fmt(f),
            Self::Journal(e) => e.fmt(f),
            Self::Floor(e) => e.fmt(f),
            Self::FloorMissing {
                path,
                evidence,
                held,
                before,
            } => write!(
                f,
                "the epoch floor {} is missing, though this host shows mayfly's earlier work ({evidence}). {} A floor that \
                 is lost must be restored from a backup: beside a journal restored from one, a \
                 lower epoch could be minted that a VM already saw (ADR 0026)",
                path.display(),
                floor_advice(*held, before.as_deref())
            ),
            Self::Launchers(e) => e.fmt(f),
            Self::Images(mayfly_adapter_tart::images::ConfigError::UnsafeLayout(e)) => write!(
                f,
                "the image store refused to start: {}",
                paths::layout_advice(e)
            ),
            Self::Images(e) => write!(f, "the image store refused to start: {e:?}"),
            Self::Start(what) => write!(f, "cannot start: {what}"),
            Self::Startup(e) => write!(f, "start-up failed: {e}"),
            Self::Session(why) => write!(f, "the data plane did not enter the session: {why}"),
            Self::Socket(e) => e.fmt(f),
            Self::LinkSocket(e) => f.write_str(&e.of_the_link()),
            Self::SessionLost => f.write_str("the link ended before recovery completed"),
            Self::Metrics(e) => write!(
                f,
                "cannot serve metrics on the `[metrics] listen` address: {e}; free the port or \
                 name another"
            ),
        }
    }
}

impl std::error::Error for DaemonError {}

/// The daemon's configuration as `mayflyd` needs it.
#[derive(Debug, Clone)]
pub struct Loaded {
    /// The whole file.
    pub config: Config,
    /// `[images]`, its runner pins joined by every pool manifest's ([`manifest::resolve`]).
    pub images: crate::config::ImagesConfig,
    /// Each pool's image manifest, checked against the deployment.
    pub manifests: BTreeMap<PoolName, Manifest>,
    /// The state directory and `TART_HOME`: the configuration's, else the platform's standard
    /// places (ADR 0091 decision 5, [`crate::paths`]).
    pub places: Places,
}

fn missing(field: &str, problem: &str, fix: &str) -> ConfigError {
    ConfigError {
        field: field.to_owned(),
        kind: ConfigErrorKind::Missing,
        problem: problem.to_owned(),
        fix: fix.to_owned(),
    }
}

/// The daemon's configuration: the file valid, `[images]` present and every pool's image
/// manifest valid and consistent with the deployment ([`manifest::resolve`], ADR 0091), each
/// problem named (exit 78). Without `[images]` the manifests are not read, so that one problem
/// is reported alone: their checks need the repository it names. The configuration and every
/// manifest must be root's or this user's and not writable by group or others
/// ([`crate::trusted_file`]); a refused configuration is not read at all. Every role loads
/// through here, so it holds in `--role all`, `control` and `data`, and it is judged at the
/// process's start only. Pinned by
/// `tests/daemon.rs::should_refuse_to_start_when_a_manifest_is_writable_in_the_all_role` and
/// `should_refuse_to_start_when_the_config_is_writable_in_the_all_role`, each with its
/// `_control_role` and `_data_role` twins, and
/// `should_refuse_to_start_when_a_third_user_owns_the_config` and
/// `should_refuse_to_start_when_a_third_user_owns_a_manifest`.
///
/// `[host]`'s sizing keys are optional: absent, each is measured, read
/// from the image's OCI manifest or Apple's limit ([`crate::sizing`], ADR 0052's amendment of
/// 2026-11-12). Pinned by
/// `tests/daemon.rs::should_refuse_to_start_when_the_role_or_the_images_are_missing` and
/// `should_refuse_to_start_when_a_pool_manifest_names_a_tag`.
///
/// # Errors
/// [`LoadError`] when the file does not load or lacks what the daemon needs.
pub fn load(path: &Path, env: &PlatformEnv) -> Result<Loaded, LoadError> {
    load_as(path, env, trusted_file::effective_uid())
}

/// [`load`] for a `mayflyd` run as `euid`, the user the files' owner is compared with. [`load`]
/// passes the process's own; a test passes another, since only root can give a file away.
///
/// # Errors
/// As [`load`].
pub fn load_as(path: &Path, env: &PlatformEnv, euid: u32) -> Result<Loaded, LoadError> {
    let config = Config::load_trusted(path, euid)?;
    let mut errors = Vec::new();
    let places = paths::resolve(
        config.state_dir.as_deref(),
        config.provider.tart_home.as_deref(),
        paths::defaults(env),
    );
    if places.is_none() {
        errors.push(missing(
            "state_dir",
            "no default place: HOME is not set to an absolute path",
            "add `state_dir = \"/var/lib/mayfly\"`, or run mayflyd with HOME set",
        ));
    }
    if config.images.is_none() {
        errors.push(missing(
            "images",
            "required to run mayflyd: the data plane pulls images from it",
            "add `[images]` with `repository = \"ghcr.io/acme/runner-macos\"`",
        ));
    }
    let resolved = config.images.as_ref().and_then(|images| {
        manifest::resolve(&config.pools, images, |manifest| {
            Manifest::load_trusted(manifest, euid)
        })
        .map_err(|found| errors.extend(found))
        .ok()
    });
    match (places, config.images.clone(), resolved) {
        (Some(places), Some(images), Some(resolved)) if errors.is_empty() => Ok(Loaded {
            config,
            places,
            images: crate::config::ImagesConfig {
                runners: resolved.runners,
                ..images
            },
            manifests: resolved.manifests,
        }),
        _ => Err(LoadError::Invalid(ConfigErrors(errors))),
    }
}

/// The daemon's environment as children may receive it: only the allowlisted names
/// (`mayfly_adapter_tart::config::ALLOWED_VARIABLES`, ADR 0058), so no secret value of the
/// daemon's environment is held in [`Options`].
#[must_use]
pub fn child_environment(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    vars.into_iter()
        .filter(|(name, _)| mayfly_adapter_tart::config::allowed(name))
        .collect()
}

type Journal = SqliteJournal;
type Store = AggregateStore<Journal, SystemClock, OsRng, Notifier>;
type Ledger = SqliteLedger<AnchoredStoreClock>;
type Worker = DeliveryWorker<Journal, Ledger, OsRng, SystemClock>;
pub(crate) type Exec = Executor<
    HomesProvider,
    TartImageStore<RegistryManifests>,
    HomesGuest<SharedLaunches>,
    OsProbe<ProviderOf>,
    DataClock,
    RandomObservationIds,
>;

/// The data plane's JIT store, shared between the guest transport and the link's data-plane
/// end (ADR 0082, LNK-02), which fills it with the configs the control plane's broker hands the
/// link (CP-05).
#[derive(Debug, Clone, Default)]
pub struct SharedLaunches(pub(crate) Arc<LaunchStore>);

impl LaunchConfigSink for SharedLaunches {
    fn put(
        &self,
        handle: SecretHandle,
        target: LaunchTarget,
        config: Secret<String>,
    ) -> Result<(), PutRefused> {
        LaunchConfigSink::put(&*self.0, handle, target, config)
    }

    fn discard_held(&self) {
        self.0.discard_held();
    }
}

impl LaunchSecrets for SharedLaunches {
    fn take(
        &self,
        handle: SecretHandle,
        vm: &OwnedVmName,
        instance_id: &ProviderInstanceId,
    ) -> Option<Secret<String>> {
        self.0.take(handle, vm, instance_id)
    }

    fn discard(&self, handle: SecretHandle) {
        self.0.discard(handle);
    }
}

/// What the host probe asks the provider (DP-06's `ProviderView`), over a Tart adapter of its
/// own.
#[derive(Debug)]
pub struct ProviderOf(TartProvider);

impl ProviderView for ProviderOf {
    async fn inventory(&self) -> Inventory {
        mayfly_data::VmProvider::inventory(&self.0).await
    }

    async fn version(&self) -> Result<String, ReadFailed> {
        self.0.probe().await.map_err(|_| ReadFailed)
    }
}

fn private_dir(path: &Path) -> Result<(), DaemonError> {
    paths::prepare_private(path).map_err(DaemonError::Places)
}

fn derive(parts: &[&[u8]]) -> u128 {
    let mut hasher = Sha256::new();
    hasher.update(ID_DOMAIN);
    for part in parts {
        hasher.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_be_bytes());
        hasher.update(part);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    let mut head = [0_u8; 16];
    head.copy_from_slice(&digest[..16]);
    u128::from_be_bytes(head)
}

/// The data plane's sizing: disks from `[host]` when configured, else measured per image from
/// its manifest (`None`, ADR 0052's amendment), a base sized as its image, a VM's memory floor
/// the smallest pool's.
fn sizing(config: &Config) -> Sizing {
    let image = config
        .host
        .image_disk_gib
        .map(|gib| gib.saturating_mul(GIB));
    Sizing {
        image_disk_bytes: image,
        base_disk_bytes: image,
        clone_disk_bytes: config
            .host
            .clone_disk_gib
            .map(|gib| gib.saturating_mul(GIB)),
        vm_memory_bytes: config
            .pools
            .iter()
            .map(|p| p.memory_mib)
            .min()
            .unwrap_or(0)
            .saturating_mul(MIB),
    }
}

/// What one measured slot must hold: the largest memory and the most CPUs of any pool, so a
/// measured count never offers a slot the largest VM does not fit.
fn vm_shape(config: &Config) -> VmShape {
    VmShape {
        memory_bytes: config
            .pools
            .iter()
            .map(|p| p.memory_mib)
            .max()
            .unwrap_or(0)
            .saturating_mul(MIB),
        cpus: config.pools.iter().map(|p| p.cpu).max().unwrap_or(0),
    }
}

/// What says that the `TART_HOME` at `tart_home` may not be used without its floor file, if
/// anything does: what `ours_without_floor` and `service install` both refuse on (ADR 0026, ADR
/// 0087; `formal/recovery.qnt`'s `mayStartWithoutItsFloor`, the VM listing apart).
///
/// - The history has seen a floor in this very folder: an unmounted disk leaves an empty folder
///   at its path.
/// - This folder has a record of bases of its own (the one in use when it names this folder or
///   none, and the one set aside for it).
/// - No floor in the history stands in, and the registry records another folder's bases: that
///   folder is forgotten, and its VMs would be recorded as gone.
///
/// Pinned by
/// `tests/daemon.rs::should_refuse_a_former_folder_without_its_floor_when_its_own_record_has_bases`,
/// `should_start_in_an_empty_folder_when_another_folders_record_has_bases`,
/// `should_refuse_a_folder_that_held_a_floor_when_it_is_empty_and_lost_its_floor` and
/// `should_refuse_an_empty_folder_when_the_history_is_lost_and_another_folder_has_bases`.
pub(crate) fn recorded_bases(
    bases: &BaseRecords,
    tart_home: &Path,
    history: Option<&places::History>,
    state_dir: &Path,
    host: Option<&str>,
) -> Option<String> {
    let id = places::home_id(tart_home, crate::trusted_file::effective_uid());
    let own = id.as_deref().map_or(Ok(None), |id| bases.set_aside(id));
    let (Ok(used), Ok(own), Ok(mut others)) = (bases.read(), own, bases.others()) else {
        return Some("the base registry does not read".to_owned());
    };
    others.retain(|(other, _)| Some(other) != id.as_ref());
    let here = used.home.is_none() || used.home == id;
    let noted = history
        .zip(host)
        .and_then(|(history, host)| places::highest_floor(history, state_dir, host));
    let mut recorded = own.map_or(0, |record| record.bases.len());
    if here || noted.is_none() {
        recorded += used.bases.len();
    }
    if recorded > 0 {
        Some(format!("{recorded} recorded base(s)"))
    } else if history.is_some_and(|history| places::held(history, state_dir, tart_home, host)) {
        Some("record of an earlier floor in this folder".to_owned())
    } else if noted.is_none() && !others.is_empty() {
        Some("record of another Tart folder's bases".to_owned())
    } else {
        None
    }
}

/// Makes the base registry that of the `TART_HOME` in use, before anything reads it. When it
/// cannot be switched now it is held as one that does not read ([`BaseRecords::switch_to`]): the
/// image listing fails and recovery waits, finished VMs are still deleted, `doctor` names it
/// and the switch is tried again. Pinned by
/// `tests/daemon.rs::should_keep_each_homes_bases_when_the_tart_home_is_changed_and_changed_back`
/// and `should_hold_the_images_when_the_registry_cannot_be_switched`.
fn use_bases_of(bases: &BaseRecords, tart_home: &Path) {
    let id = places::home_id(tart_home, crate::trusted_file::effective_uid());
    if bases.switch_to(id.as_deref(), tart_home).is_err() {
        tracing::warn!(registry = %bases.dir().display(), "base_registry_not_switched");
    }
}

/// The service's history of places; none when there is none or it does not read. A terminal run
/// and `--role data` read it as the service does.
fn service_history(options: &Options) -> Option<places::History> {
    options.env.home.as_deref().and_then(|user| {
        places::read(user, crate::trusted_file::effective_uid())
            .ok()
            .flatten()
    })
}

/// What the service's history says of a missing floor: whether it has seen one in `home`, and
/// if not, the last other `TART_HOME` it has for `state_dir`. One that does not read says
/// nothing. For a message only. Pinned by
/// `tests/daemon.rs::should_not_name_an_older_folder_when_this_one_held_a_floor` and
/// `should_name_the_folder_before_when_no_session_ran_in_this_one`.
fn floor_history(options: &Options, state_dir: &Path, home: &Path) -> (bool, Option<PathBuf>) {
    let Some(history) = service_history(options) else {
        return (false, None);
    };
    let ours = || {
        history
            .places
            .iter()
            .rev()
            .filter(|used| used.state_dir == state_dir)
    };
    let held = ours().any(|used| used.tart_home == home && used.floor.is_some());
    let before = ours()
        .find(|used| used.tart_home != home)
        .filter(|_| !held)
        .map(|used| used.tart_home.clone());
    (held, before)
}

/// The highest floor the service's history has seen for this journal and host, in any home; zero
/// with no history. Every kind of run reads it. The data plane starts no lower, so a `TART_HOME` whose floor file is older
/// than the last session, or absent, does not let an earlier session's frames run again (I17).
/// Pinned by `tests/daemon.rs::should_start_at_the_noted_floor_when_the_floor_file_is_behind_it`.
fn noted_floor(options: &Options, state_dir: &Path, host: &HostId) -> Result<Epoch, DaemonError> {
    let Some(user) = options.env.home.as_deref() else {
        return Ok(Epoch::new(0));
    };
    let history =
        places::read(user, crate::trusted_file::effective_uid()).map_err(DaemonError::History)?;
    Ok(history
        .and_then(|history| places::highest_floor(&history, state_dir, &host.to_string()))
        .unwrap_or(Epoch::new(0)))
}

/// What a journal below the floor means and what there is to do, for `status` and `doctor`.
/// Pinned by
/// `tests/daemon.rs::should_start_at_the_noted_floor_when_the_floor_file_is_behind_it`.
fn below_floor(state_dir: &Path, tart_home: &Path) -> String {
    format!(
        "the journal in {state} is older than a session this host has entered: the floor noted for {home}, for a former Tart folder or in {state}/images/epoch-floor.json is higher. An older copy of the state directory was probably put back. This release has no command that ends it (OPS-08)",
        state = state_dir.display(),
        home = tart_home.display()
    )
}

/// The records of the places used, and what this run writes in them. Every kind of run writes
/// them, the service's, a terminal's and `--role data` alike: a home a run does not note is
/// forgotten once `tart_home` changes again, and the VMs left there are read as gone
/// (`formal/recovery.qnt`'s `noVmInAForgottenHome`).
pub(crate) struct Records {
    home: PathBuf,
    /// The places the service was installed for; `current` in a run that is not the service's.
    installed: Whereabouts,
    current: Whereabouts,
    service: bool,
    host: HostId,
}

impl Records {
    pub(crate) fn of(
        options: &Options,
        loaded: &Loaded,
        host: &HostId,
    ) -> Result<Self, DaemonError> {
        let home = options.env.home.clone().ok_or(DaemonError::Start(
            "HOME is not set, and a run notes the folders it uses under it: set HOME to the \
             user's home directory and start again",
        ))?;
        let current = paths::whereabouts(
            loaded.config.state_dir.as_deref(),
            &loaded.places,
            &options.env,
        );
        Ok(Self {
            home,
            installed: options.installed.clone().unwrap_or_else(|| current.clone()),
            current,
            service: options.installed.is_some(),
            host: host.clone(),
        })
    }

    /// Notes where this run is, and the floor it finds there.
    pub(crate) async fn note(&self) -> Result<(), HistoryError> {
        let writing = places::lock(&self.home).await?;
        places::record(
            &writing,
            &self.home,
            crate::trusted_file::effective_uid(),
            &self.installed,
            &self.current,
            &self.host,
        )
    }
}

/// A run notes where it is before its data plane makes anything there, and ends if it cannot.
/// The service's run goes on over a failure that may end by itself, as launchd would leave it
/// stopped, and makes no VM until the note succeeds ([`Unnoted`]). Pinned by
/// `tests/daemon.rs::should_end_before_making_anything_when_a_terminal_run_cannot_note_its_home`.
pub(crate) async fn note_places(records: &Records) -> Result<(), DaemonError> {
    // in a folder the install does not name, the history is what keeps the named one listed
    let moved = records.current.tart_home != records.installed.tart_home;
    match records.note().await {
        Err(error) if records.service && error.may_go_on() && !moved => {
            tracing::warn!(error = %error, "places_not_recorded");
            Ok(())
        }
        noted => noted.map_err(DaemonError::History),
    }
}

/// Between two tries to note a floor the records did not take.
const NOTE_EVERY: Duration = Duration::from_secs(5);

/// Whether this session's floor is missing from the service's records, and why. While it is, no
/// VM is made or started: the records are what tells the floor of a home once its file is gone or
/// the home is another. Deletes go on, as the floor file in `TART_HOME` holds the epoch.
#[derive(Debug, Clone)]
struct Unnoted {
    /// What the sink reads.
    held: Arc<AtomicBool>,
    /// What `status` says.
    why: watch::Sender<Option<String>>,
}

impl Unnoted {
    fn new() -> Self {
        Self {
            held: Arc::default(),
            why: watch::channel(None).0,
        }
    }

    fn held(&self) -> bool {
        self.held.load(Ordering::Acquire)
    }

    fn hold(&self, error: &HistoryError) {
        self.held.store(true, Ordering::Release);
        // a refusal names its own way out, less the restart a refused start asks for
        let way_out = match error {
            HistoryError::Io(..) => format!("{error}. Free disk space, or mend what it names"),
            HistoryError::Refused { why, way_out } => format!("{why}. {way_out}"),
        };
        self.why.send_replace(Some(format!(
            "the session's epoch floor is not in the service's records, so no VM is made or started and no image base is built; finished VMs are still deleted: {way_out}. mayflyd tries again by itself"
        )));
    }

    fn lift(&self) {
        self.held.store(false, Ordering::Release);
        self.why.send_replace(None);
    }
}

/// The epoch floor of this process's data plane: the file in `TART_HOME`, the mark, and then
/// the records of places. A floor the records do not take is held over ([`Unnoted`]) and
/// noted again until they do. Pinned by
/// `tests/daemon.rs::should_make_no_vm_until_the_floor_is_noted_when_the_records_cannot_be_written`.
pub(crate) struct NotedFloor {
    pub(crate) file: HomesFloor,
    records: Records,
    unnoted: Unnoted,
    /// `--role data`, whose sink holds nothing: a floor the records do not take enters no
    /// session.
    refuses: bool,
}

impl NotedFloor {
    /// The floor of `--role data`.
    pub(crate) fn refusing(file: HomesFloor, records: Records) -> Self {
        Self {
            file,
            records,
            unnoted: Unnoted::new(),
            refuses: true,
        }
    }

    /// The records, to be noted before a session is asked for.
    pub(crate) fn records(&self) -> &Records {
        &self.records
    }
}

impl FloorStore for NotedFloor {
    async fn raise(&self, epoch: Epoch) -> Result<(), FloorFailed> {
        self.file.raise(epoch).await?;
        match self.records.note().await {
            Ok(()) => self.unnoted.lift(),
            Err(error) => {
                tracing::warn!(error = %error, "floor_not_noted");
                if self.refuses {
                    return Err(FloorFailed);
                }
                self.unnoted.hold(&error);
            }
        }
        Ok(())
    }
}

/// What of mayfly's this host holds while its epoch floor is missing, if anything: a recorded
/// base, an `mf-*` or `mfb-*` VM, or a registry or listing that cannot be read (which cannot
/// prove there is none). A missing floor is "no session yet" only on a host with none of it
/// (ADR 0026). A VM that vanishes between `tart list` and its `tart get` is not one (DP-10).
/// Pinned by
/// `tests/daemon.rs::should_refuse_to_start_when_the_floor_is_missing_beside_our_vms` and
/// `tests/daemon.rs::should_start_and_report_nothing_when_a_leftover_vm_vanishes_between_list_and_get`.
async fn ours_without_floor(provider: &TartProvider, recorded: Option<String>) -> Option<String> {
    if recorded.is_some() {
        return recorded;
    }
    match mayfly_data::VmProvider::inventory(provider).await {
        Inventory::Incomplete { .. } => Some("the VM listing is incomplete".to_owned()),
        Inventory::Complete { vms } => {
            let ours: Vec<&str> = vms
                .iter()
                .map(|vm| vm.name.as_str())
                .filter(|name| name.starts_with("mf-") || name.starts_with("mfb-"))
                .collect();
            (!ours.is_empty()).then(|| format!("VM(s) {}", ours.join(", ")))
        }
    }
}

fn tart_config(places: &Places, options: &Options) -> TartConfig {
    TartConfig {
        tart: options.tart.clone(),
        tart_home: places.tart_home.clone(),
        shims: places.state_dir.join("shims"),
        shim: ShimProgram {
            program: options.shim_program.clone(),
            args: vec!["vm-shim".into()],
        },
        environment: options.environment.clone(),
        deadlines: Deadlines::host(),
        output_limit: 1 << 20,
        run_log_limit: 16 << 20,
        poll: Duration::from_millis(200),
        redact: Vec::new(),
    }
}

/// The host probe's configuration.
fn probe_config(config: &Config, tart_home: &Path) -> ProbeConfig {
    ProbeConfig {
        provider_home: tart_home.to_path_buf(),
        vm_slots: config.host.vm_slots,
        vm_shape: vm_shape(config),
        macos_guests: config.host.macos_guests(),
        reserve_memory_bytes: config.host.reserve_memory_bytes(),
        reserve_disk_bytes: config.host.reserve_disk_bytes(),
        reserve_cpus: config.host.reserve_cpus(),
        disk_low_water_bytes: config.host.reserve_disk_bytes(),
        memory_low_water_bytes: None,
        wake_gap: Duration::from_secs(60),
    }
}

/// The provider as `--role control` sees it: not at all. Its probe reads the host (its boot id,
/// memory, disk and CPUs), never `tart`; which VMs exist is the data plane's to report.
#[derive(Debug)]
struct NoProvider;

impl ProviderView for NoProvider {
    async fn inventory(&self) -> Inventory {
        Inventory::Complete { vms: Vec::new() }
    }

    async fn version(&self) -> Result<String, ReadFailed> {
        Err(ReadFailed)
    }
}

/// What a control plane needs to know of its host before a data plane is there: the reserves a
/// host is registered with, the start-up sizing and the boot id. Under `--role control` both
/// processes are on one host, so it reads them itself; none of them depends on a VM.
struct StartFacts {
    reading: HostReading,
    /// The listed images whose disk did not measure: only a data plane knows them.
    unmeasured: BTreeSet<ImageDigest>,
    boot_id: String,
}

async fn host_facts(loaded: &Loaded) -> Result<StartFacts, DaemonError> {
    let probe = OsProbe::new(
        probe_config(&loaded.config, &loaded.places.tart_home),
        NoProvider,
    );
    Ok(StartFacts {
        reading: mayfly_data::HostProbe::resources(&probe)
            .await
            .map_err(|_| DaemonError::Start("a probe of the host"))?,
        unmeasured: BTreeSet::new(),
        boot_id: probe
            .boot_id()
            .map_err(|_| DaemonError::Start("the host's boot id"))?,
    })
}

/// The launchers of the guests the configuration pins a runner for, which every role with a data
/// plane reads before it opens or waits for anything. Pinned by
/// `tests/daemon.rs::should_refuse_to_start_when_a_pinned_guest_has_no_launcher`.
pub(crate) fn shipped_launchers(
    loaded: &Loaded,
    options: &Options,
) -> Result<Shipped, DaemonError> {
    guest_launchers::read(
        &options.guest_launchers,
        &loaded.images.runners,
        trusted_file::effective_uid(),
    )
    .and_then(|launchers| {
        guest_launchers::pinned(&launchers, &loaded.manifests)?;
        Ok(launchers)
    })
    .map_err(DaemonError::Launchers)
}

/// The launcher of each platform.
pub(crate) type Shipped = BTreeMap<RunnerPlatform, GuestLauncher>;

/// The data plane, built from observation only.
pub(crate) async fn data_plane(
    loaded: &Loaded,
    options: &Options,
    launchers: Shipped,
    host: &HostId,
) -> Result<DataPlaneParts, DaemonError> {
    let (config, images) = (&loaded.config, &loaded.images);
    let state_dir = &loaded.places.state_dir;
    let tart = tart_config(&loaded.places, options);
    private_dir(&tart.tart_home)?;
    private_dir(&tart.shims)?;
    private_dir(&state_dir.join("diagnostics"))?;
    private_dir(&state_dir.join("images"))?;
    let floor = FloorFile::in_home(&tart.tart_home);
    let mark = FloorFile::in_state(state_dir);
    let marked = mark.stored().map_err(DaemonError::Floor)?;
    let bases = Arc::new(BaseRecords::open(
        state_dir.join("images").join("bases.json"),
    ));
    let view = ProviderOf(TartProvider::new(tart.clone(), Arc::clone(&bases)));
    let floor_epoch = match floor.stored().map_err(DaemonError::Floor)? {
        Some(epoch) => epoch,
        None => {
            let recorded = recorded_bases(
                &bases,
                &tart.tart_home,
                service_history(options).as_ref(),
                state_dir,
                Some(&host.to_string()),
            );
            if let Some(evidence) = ours_without_floor(&view.0, recorded).await {
                let (held, before) = floor_history(options, state_dir, &tart.tart_home);
                return Err(DaemonError::FloorMissing {
                    path: floor.path().to_path_buf(),
                    evidence,
                    held,
                    before,
                });
            }
            Epoch::new(0)
        }
    };
    let floor_epoch = floor_epoch
        .max(noted_floor(options, state_dir, host)?)
        .max(marked.unwrap_or(Epoch::new(0)));
    use_bases_of(&bases, &tart.tart_home);
    let manifests = RegistryManifests::with_realm_hosts(images.realm_hosts.clone())
        .map_err(|_| DaemonError::Start("the registry client's TLS setup"))?;
    // the homes first: a home whose id two folders share may not forget a clone's disk
    let (homes, unknown, forgotten, former) = tart_homes(options, state_dir, &tart, &bases, host)?;
    let floor_epoch = floor_epoch.max(homes.older_floor().await);
    let image_config = ImageConfig {
        repository: images.repository.clone(),
        runners: RunnerPlatform::pin_table(&images.runners),
        launchers,
        agent_poll: Duration::from_secs(1),
        deployment_id: host.to_string(),
        signature: SignaturePolicy::DigestOnly,
        deadlines: ImageDeadlines {
            pull: Duration::from_secs(3600),
            launcher: Duration::from_secs(600),
            install: Duration::from_secs(900),
            halt: Duration::from_secs(120),
        },
    };
    let store = TartImageStore::new(
        tart.clone(),
        image_config.clone(),
        Arc::clone(&bases),
        manifests,
    )
    .map_err(DaemonError::Images)?;
    if store.recover().await.is_err() {
        tracing::warn!("image_bases_not_recovered");
    }
    let mut former_stores = Vec::new();
    for (config, id, records) in former {
        let folder = config.tart_home.clone();
        let (image_config, hosts) = (image_config.clone(), images.realm_hosts.clone());
        let held = Arc::clone(&records);
        let open: former_bases::OpenStore = Box::new(move || {
            let manifests = RegistryManifests::with_realm_hosts(hosts.clone()).ok()?;
            let held = Arc::clone(&held);
            TartImageStore::new(config.clone(), image_config.clone(), held, manifests).ok()
        });
        former_stores.push(FormerBases {
            folder,
            id,
            records,
            open,
        });
    }
    let (mut settling, former_found) = former_bases::settle(former_stores).await;
    if store.has_waiting() {
        let hosts = images.realm_hosts.clone();
        let manifests = RegistryManifests::with_realm_hosts(hosts)
            .map_err(|_| DaemonError::Start("the registry client's TLS setup"))?;
        let bases = Arc::clone(&bases);
        let again = TartImageStore::new(tart.clone(), image_config.clone(), bases, manifests);
        former_bases::settle_left(&mut settling, again.map_err(DaemonError::Images)?);
    }
    let probe = OsProbe::new(probe_config(config, &tart.tart_home), view);
    let boot_id = probe
        .boot_id()
        .map_err(|_| DaemonError::Start("the host's boot id"))?;
    let launches = SharedLaunches::default();
    let guest = homes.guest(|tart| {
        TartGuestTransport::new(
            tart,
            GuestConfig {
                deadlines: GUEST_DEADLINES,
                claims_limit: 64 << 10,
                diagnostics_limit: 8 << 20,
                diagnostics_dir: state_dir.join("diagnostics"),
            },
            launches.clone(),
        )
    });
    let ids = RandomObservationIds::seeded()
        .map_err(|_| DaemonError::Start("the operating system's random generator"))?;
    let exec = Executor::start(
        DataConfig {
            host_id: host.clone(),
            sizing: sizing(config),
            concurrency: 4,
            observe_every: OBSERVE_EVERY,
            listing_timeout: Millis::new(30_000),
            status_every: RUNNER_STATUS_EVERY,
            boot_id: boot_id.clone(),
            dp_version: options.version.clone(),
        },
        Ports {
            provider: HomesProvider::new(Arc::clone(&homes)),
            images: store,
            guest,
            host: probe,
            clock: DataClock::started(),
            ids,
        },
        floor_epoch,
    )
    .await
    .map_err(|_| DaemonError::Start("a probe of the host"))?;
    let floor = HomesFloor {
        file: floor,
        mark,
        homes: Arc::clone(&homes),
    };
    Ok(DataPlaneParts {
        exec,
        floor,
        boot_id,
        settling,
        folders: TartFolders {
            homes,
            unknown,
            forgotten,
            former_found,
        },
    })
}

/// What [`data_plane`] builds.
pub(crate) struct DataPlaneParts {
    pub(crate) exec: Exec,
    pub(crate) floor: HomesFloor,
    pub(crate) boot_id: String,
    pub(crate) folders: TartFolders,
    /// The tasks settling former folders' bases, and those left at work in this one; dropping it ends them.
    pub(crate) settling: JoinSet<()>,
}

/// The Tart folders of this run, for `status`.
pub struct TartFolders {
    homes: Arc<Homes>,
    /// Folders used before that recorded no id, so nothing is done with them.
    unknown: Vec<PathBuf>,
    /// The base records of folders the history no longer lists, each listed as an unread home.
    forgotten: Vec<(PathBuf, String)>,
    former_found: former_bases::Former,
}

impl TartFolders {
    /// The former folders with a base still to settle.
    pub(crate) fn unsettled(&self) -> Vec<PathBuf> {
        self.former_found.unsettled()
    }

    /// The quarantined bases of former folders, each with its folder.
    pub(crate) fn quarantined_former_bases(&self) -> Vec<(PathBuf, String)> {
        self.former_found.quarantined()
    }

    /// The folder each VM was last seen in; empty when this run uses one folder only.
    pub(crate) fn vm_folders(&self) -> BTreeMap<String, PathBuf> {
        self.homes.folders()
    }

    /// Whether this run uses more than one.
    pub(crate) fn several(&self) -> bool {
        self.homes.count() > 1
    }

    /// Those the last look could not read; empty when this run uses one folder only.
    pub(crate) fn unread(&self) -> Vec<PathBuf> {
        let unread = self.homes.report().unread;
        unread.into_iter().map(|(folder, _)| folder).collect()
    }

    /// What is wrong with them; `started` says that the run finished starting.
    pub(crate) fn problems(&self, started: bool) -> Vec<crate::operator::wire::TartFolderProblem> {
        let mut found = crate::tart_folders::problems(
            &self.homes.report(),
            &self.unknown,
            &self.forgotten,
            started,
        );
        found.extend(
            self.homes
                .still_there()
                .iter()
                .map(|(folder, names)| crate::tart_folders::left_there(folder, names)),
        );
        found.extend(
            self.homes
                .left_alone()
                .iter()
                .map(crate::tart_folders::given_up),
        );
        found
    }
}

/// The floor file of the `TART_HOME` in use and then the mark in the state directory, so that a
/// session is entered only above both, and word of each floor to the other homes, which get it
/// in their own files before anything is done there. Pinned by
/// `tests/daemon.rs::should_enter_no_session_when_the_mark_cannot_be_written` and
/// `should_stay_in_safe_mode_when_the_journal_is_behind_the_mark`.
pub(crate) struct HomesFloor {
    file: FloorFile,
    mark: FloorFile,
    homes: Arc<Homes>,
}

impl std::ops::Deref for HomesFloor {
    type Target = FloorFile;

    fn deref(&self) -> &FloorFile {
        &self.file
    }
}

impl HomesFloor {
    /// [`FloorFile::check`] of the home's file and of the mark, both asked before a session is:
    /// one that cannot be raised would have a run recorded and an epoch minted at every retry.
    /// The floor is the home's. Pinned by
    /// `daemon::tests::should_ask_for_no_session_when_the_mark_is_away`.
    pub(crate) async fn check(&self) -> Result<Option<Epoch>, FloorFailed> {
        check_both(&self.file, &self.mark).await
    }

    /// [`Homes::ahead`] of this process's homes.
    pub(crate) fn ahead(&self) -> watch::Receiver<u64> {
        self.homes.ahead()
    }
}

/// The floor of `file`, once `mark` reads too.
async fn check_both(file: &FloorFile, mark: &FloorFile) -> Result<Option<Epoch>, FloorFailed> {
    let stored = file.check().await?;
    mark.check().await?;
    Ok(stored)
}

impl FloorStore for HomesFloor {
    async fn raise(&self, epoch: Epoch) -> Result<(), FloorFailed> {
        self.file.raise(epoch).await?;
        self.mark.raise(epoch).await?;
        self.homes.floor_raised(epoch);
        Ok(())
    }
}

/// [`Homes`], the folders known by name alone, and the forgotten records with their home ids.
type KnownHomes = (
    Arc<Homes>,
    Vec<PathBuf>,
    Vec<(PathBuf, String)>,
    Vec<FormerHome>,
);

/// A former folder with a record of its own set aside: its configuration, id and record.
type FormerHome = (TartConfig, String, Arc<BaseRecords>);

/// The `TART_HOME` in use and the others the service's records have for this journal and host,
/// where VMs mayfly made may still be (ADR 0095 decision 10). All share the shim directory. A run
/// from a terminal reads the same records, and notes itself in them: with one home only it would read a VM
/// in another as absent. Pinned by
/// `tests/daemon.rs::should_keep_the_former_folder_listed_when_mayflyd_is_run_from_a_terminal` and
/// `tests/daemon.rs::should_delete_the_finished_vm_of_the_former_folder_when_the_tart_home_changed`.
///
/// A base record set aside for a folder that is neither the one in use nor listed here, or the
/// record in use while it still names such a folder (it could not be switched), is of a
/// former folder the history forgot, with a base in it or none: the id alone says that a run
/// used it, and the VMs of a base since removed may be there (it was lost): it is listed as a folder that cannot be read,
/// so nothing is read as absent and no job starts. Pinned by
/// `tests/daemon.rs::should_start_no_job_when_a_record_is_of_a_folder_the_history_forgot`.
fn tart_homes(
    options: &Options,
    state_dir: &Path,
    tart: &TartConfig,
    bases: &Arc<BaseRecords>,
    host: &HostId,
) -> Result<KnownHomes, DaemonError> {
    let history = match options.env.home.as_deref() {
        Some(user) => places::read(user, crate::trusted_file::effective_uid())
            .map_err(DaemonError::History)?,
        None => None,
    };
    let used = history
        .map(|history| places::homes(&history, state_dir, &tart.tart_home, &host.to_string()))
        .unwrap_or_default();
    let current = Home {
        id: used.current.clone(),
        provider: TartProvider::new(tart.clone(), Arc::clone(bases)),
    };
    let in_use = places::home_id(&tart.tart_home, crate::trusted_file::effective_uid());
    let listed = |id: &String| {
        Some(id) == in_use.as_ref()
            || Some(id) == used.current.as_ref()
            || used.older.iter().any(|(_, older)| older == id)
            || used.abandoned.iter().any(|given_up| given_up.id == *id)
    };
    // a directory that cannot be listed holds the images back already, as a registry that does
    // not read
    let unswitched = bases
        .read()
        .ok()
        .and_then(|record| record.home)
        .map(|id| (id, state_dir.join("images").join("bases.json")));
    let forgotten: Vec<(PathBuf, String)> = bases
        .set_aside_ids()
        .unwrap_or_default()
        .into_iter()
        .chain(unswitched)
        .filter(|(id, _)| !listed(id))
        .map(|(id, record)| (record, id))
        .collect();
    // a folder whose id another entry has is a copy: whose base would be deleted is not known
    let ids: Vec<&String> = used.older.iter().map(|(_, id)| id).collect();
    // one record per id, whoever reads it: two would each write under its own lock
    let asides: BTreeMap<&String, Arc<BaseRecords>> = used
        .older
        .iter()
        .filter(|(_, id)| used.current.as_ref() != Some(id))
        .filter_map(|(_, id)| Some((id, Arc::new(bases.of_home(id)?))))
        .collect();
    let former: Vec<FormerHome> = used
        .older
        .iter()
        .filter(|(_, id)| {
            used.current.as_ref() != Some(id)
                && ids.iter().filter(|other| **other == id).count() == 1
        })
        .filter_map(|(tart_home, id)| {
            let config = TartConfig {
                tart_home: tart_home.clone(),
                ..tart.clone()
            };
            Some((config, id.clone(), Arc::clone(asides.get(id)?)))
        })
        .collect();
    let older_records: Vec<Arc<BaseRecords>> = used
        .older
        .iter()
        .map(|(_, id)| {
            // a copy of the folder in use shares its record
            if used.current.as_ref() == Some(id) {
                return Arc::clone(bases);
            }
            asides.get(id).map_or_else(
                // an id no file is named for has no record set aside
                || {
                    Arc::new(BaseRecords::open(
                        state_dir.join("images").join("bases.none.json"),
                    ))
                },
                Arc::clone,
            )
        })
        .collect();
    drop(asides);
    let older = used
        .older
        .into_iter()
        .zip(older_records)
        .map(|((tart_home, id), records)| {
            let config = TartConfig {
                tart_home,
                ..tart.clone()
            };
            Home {
                id: Some(id),
                provider: TartProvider::new(config, records),
            }
        })
        .chain(
            used.unrecorded
                .into_iter()
                .chain(forgotten.iter().map(|(record, _)| record.clone()))
                .map(|tart_home| {
                    // listed so that nothing is read as absent; never read, its id being unknown
                    let config = TartConfig {
                        tart_home,
                        ..tart.clone()
                    };
                    Home {
                        id: None,
                        provider: TartProvider::new(config, Arc::clone(bases)),
                    }
                }),
        )
        .collect();
    let given_up = used
        .abandoned
        .into_iter()
        .map(|folder| GivenUpFolder {
            id: folder.id,
            path: folder.tart_home,
            names: folder.vms.into_iter().map(|vm| vm.name).collect(),
            since_ms: folder.given_up_at.map(|at| at.get()),
        })
        .collect();
    Ok((
        Arc::new(Homes::new(current, older).giving_up(given_up)),
        used.unknown,
        forgotten,
        former,
    ))
}

/// How long each call into a guest may take, at most. A read's ends `mayfly_data::ANSWER_MARGIN` before
/// its directive's deadline does (`DirectiveTimeouts`), so that the data plane says what became of it:
/// an export from a guest that hangs is `lost`, and its VM is stopped. Were the directive's deadline
/// first, the outcome would be unknown, the late "lost" dropped, and the finished VM would keep its
/// slot. Pinned by `tests::should_end_each_read_of_a_guest_before_its_directive_when_the_guest_hangs`.
/// An export that waited for a place gets less: the executor gives it only what is left before that
/// margin.
pub const GUEST_DEADLINES: GuestDeadlines = GuestDeadlines {
    verify: Duration::from_secs(60),
    launch: Duration::from_secs(120),
    status: Duration::from_secs(30),
    diagnostics: Duration::from_secs(90),
};

/// The first wait after a failed start-up `catch_up`; it doubles up to [`CATCH_UP_BACKOFF_MAX`].
const CATCH_UP_BACKOFF_FIRST: Duration = Duration::from_millis(500);

/// The longest wait between two start-up `catch_up` attempts.
const CATCH_UP_BACKOFF_MAX: Duration = Duration::from_secs(30);

/// Runs `catch_up` (every consumer's, `true` when all returned `Ok`) until it succeeds, waiting
/// through `sleep` with a doubling backoff from [`CATCH_UP_BACKOFF_FIRST`] to
/// [`CATCH_UP_BACKOFF_MAX`] between attempts; `false` when `cancel` ends it first. The ready line
/// follows only a `true`, so it never claims consumers that have not caught up. Pinned by
/// `tests::should_report_caught_up_only_after_a_failed_catch_up_succeeds_when_retried`.
pub(crate) async fn until_caught_up<C, CF, S, SF>(
    mut catch_up: C,
    mut sleep: S,
    cancel: &mut ShutdownSignal,
) -> bool
where
    C: FnMut() -> CF,
    CF: Future<Output = bool>,
    S: FnMut(Duration) -> SF,
    SF: Future<Output = ()>,
{
    let mut wait = CATCH_UP_BACKOFF_FIRST;
    loop {
        if cancel.is_cancelled() {
            return false;
        }
        if catch_up().await {
            return true;
        }
        tokio::select! {
            () = cancel.cancelled() => return false,
            () = sleep(wait) => {}
        }
        wait = (wait * 2).min(CATCH_UP_BACKOFF_MAX);
    }
}

/// One pass of the terms policy's loop (P4, CP-08) when one is due, then how long the loop may
/// wait for a kick before the next falls due: between a second and [`COARSE`]. An incomplete or
/// failed pass is reported; the next pass reads again. Pinned by
/// `tests::should_pass_and_wait_until_due_when_the_terms_loop_runs` and
/// `tests::should_wait_for_the_next_pass_when_a_terms_pass_is_incomplete`.
async fn terms_pass<J, C, R, N, P>(terms: &TermsPolicy<'_, J, C, R, N, P>) -> Duration
where
    J: mayfly_control::journal::Journal,
    C: mayfly_control::store::Clock,
    R: mayfly_control::store::Rng,
    N: mayfly_control::store::StoreNotifier,
    P: mayfly_control::projection::ProjectionStore,
{
    match terms.tick().await {
        Ok(Some(report)) if !report.complete() => {
            tracing::warn!(
                failed = report.failed.len(),
                unread = report.unread.len(),
                "terms_pass_incomplete"
            );
        }
        Ok(_) => {}
        Err(_) => tracing::warn!("terms_pass_failed"),
    }
    Duration::from_millis(terms.until_due().get()).clamp(Duration::from_secs(1), COARSE)
}

/// What the reconciler's loop drives: the [`Reconciler`] ([`RunPasses`]), or a test's
/// counter.
trait Passes {
    /// A pass when one is due (kicks or the interval); `false` when it could not run.
    async fn tick(&self) -> bool;
    /// A pass now; `false` when it could not run.
    async fn pass(&self) -> bool;
    /// Plans `host` as draining from now on (terminal mode's graceful stop, RT-05a).
    fn stop_on(&self, host: &HostId);
    /// How long the loop may wait for a kick before the next pass falls due.
    fn until_due(&self) -> Duration;
}

/// The run's reconciler and the clock its interval is read by.
struct RunPasses<'r, 's, C> {
    reconciler: &'r Reconciler<'s, Journal, SystemClock, OsRng, Notifier, Journal>,
    clock: &'r C,
    host: &'r HostId,
    /// Notified when a pass begins to hold `host` (CP-20).
    hold_began: &'r tokio::sync::Notify,
}

impl<C> RunPasses<'_, '_, C> {
    /// `pass`, and the word that it began to hold the host.
    async fn watched<T, E>(&self, pass: impl Future<Output = Result<T, E>>) -> bool {
        let before = self.reconciler.holds(self.host);
        let ran = pass.await.is_ok();
        if !before && self.reconciler.holds(self.host) {
            self.hold_began.notify_one();
        }
        ran
    }
}

impl<C: mayfly_control::store::Clock> Passes for RunPasses<'_, '_, C> {
    async fn tick(&self) -> bool {
        self.watched(self.reconciler.tick()).await
    }

    async fn pass(&self) -> bool {
        self.watched(self.reconciler.run_pass()).await
    }

    fn stop_on(&self, host: &HostId) {
        self.reconciler.set_stopping(Some(host.clone()));
    }

    fn until_due(&self) -> Duration {
        Duration::from_millis(
            self.reconciler
                .next_due()
                .get()
                .saturating_sub(self.clock.now().get()),
        )
    }
}

/// The kicks that wake the reconciler's loop.
struct ReconcileWakes<'k> {
    /// A host, pool, scale-set or placement stream moved (taken by the reconciler's `tick`).
    kicked: &'k Kicks,
    /// An attempt became Prepared (taken by `tick` too).
    prepared: &'k Kicks,
    /// Any commit: the only wake while the run stops, taken here.
    stopping: &'k Kicks,
}

/// The loop's run: its host, its mode, terminal mode's stop and the run's cancel, and where it
/// says its first stopping pass ran.
struct LoopControl<'c> {
    host: &'c HostId,
    normal: bool,
    stop: ShutdownSignal,
    cancel: ShutdownSignal,
    planned: &'c watch::Sender<bool>,
}

/// The reconciler's loop (P5): a pass when one is due, on its kicks and its interval. Once
/// terminal mode's graceful stop is asked in normal mode, the host is planned as draining and a
/// pass runs at once, then one on every commit (a deleted VM's lease is released at once; a pass
/// that changes nothing commits nothing) and on the interval. While stopping, `tick` no longer
/// runs, so the kick sets only it takes (`kicked`, `prepared`) wake nothing: waiting on them
/// would find them ready forever and pass back to back. Pinned by
/// `tests::should_pass_a_bounded_number_of_times_when_the_run_stops_with_kicks_pending`.
async fn reconcile_loop<P: Passes>(
    passes: &P,
    wakes: ReconcileWakes<'_>,
    mut run: LoopControl<'_>,
) {
    let mut stopping = false;
    loop {
        if run.normal && !stopping && run.stop.is_cancelled() {
            stopping = true;
            passes.stop_on(run.host);
            let _ = wakes.stopping.take();
            if !passes.pass().await {
                tracing::warn!("reconciler_pass_failed");
            }
            run.planned.send_replace(true);
        } else if stopping {
            let _ = wakes.stopping.take();
            if !passes.pass().await {
                tracing::warn!("reconciler_pass_failed");
            }
        } else if !passes.tick().await {
            tracing::warn!("reconciler_pass_failed");
        }
        let wait = passes.until_due().clamp(Duration::from_secs(1), COARSE);
        tokio::select! {
            () = run.cancel.cancelled() => return,
            () = run.stop.cancelled(), if run.normal && !stopping => {}
            () = wakes.stopping.wait(), if stopping => {}
            () = wakes.kicked.wait(), if !stopping => {}
            () = wakes.prepared.wait(), if !stopping => {}
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// Everything a run borrows.
struct Daemon<'a> {
    config: &'a Config,
    /// Each pool's image manifest, checked at [`load`].
    manifests: &'a BTreeMap<PoolName, Manifest>,
    /// The operator reserve in effect at start: configured, or measured by the probe.
    reserves: Resources,
    host: HostId,
    boot_id: String,
    version: String,
    journal: Journal,
    store: Store,
    notifier: Notifier,
    details: ConfigDetails,
    /// The bases clones are made from, shared with `details`, replaced after every placement
    /// pass (CP-07).
    placements: Placements,
    build: BuildId,
    delivery: DeliveryConfig,
    store_clock: AnchoredStoreClock,
    /// The sizing in effect at start-up, which `mayfly status` returns (RT-06, RT-03).
    sizing: crate::sizing::SizingReport,
    /// `true` from just before a run's ready line until the next run starts: `status`'s
    /// `run.ready`.
    readied: watch::Sender<bool>,
    /// `true` while the run only cleans up: `status`'s `run.cleanup`.
    cleanup: watch::Sender<bool>,
    /// This session's floor, when the service's records do not hold it yet.
    unnoted: Unnoted,
    /// What `status` says of a journal below the floor, naming this host's folders.
    below_floor: String,
    /// The configured Tart folder, where new VMs are made.
    tart_home: PathBuf,
    /// The Tart folders of the data plane in this process; `None` under `--role control`.
    folders: Option<&'a TartFolders>,
    /// The GitHub client, the scale-set directory, the reaper's desk and the listeners' leases,
    /// kept across runs (RT-07).
    github: GithubSide,
    /// A test's pace of P12's grace; `None` runs the configured one.
    job_end: Option<JobEndPace>,
    /// A test's failed saves of observations; none otherwise.
    unsaved: UnsavedObservations,
    /// A test's backoff for the directive relay.
    relay_backoff: RelayBackoff,
    /// A test's backoff for the placement relay.
    placement_backoff: RelayBackoff,
    /// A test's slow first placement pass.
    late_first_pass: bool,
    /// The minted JIT configs held for their launch, which each run's control-plane link end
    /// takes from (LNK-02) and the registration manager mints into (RT-07).
    broker: Arc<JitBroker>,
    /// The listings the current run asked for (CP-06).
    inventories: Inventories,
    /// The operator's wish for a listing, which [`Attention`] asks for (CP-06).
    listing_wanted: tokio::sync::Notify,
    /// Which of the data plane's listings keeps failing, for `status` (OPS-01C).
    listings: Listings,
}

/// The opened session one run's control plane serves.
struct Session<'r, 's, D, O> {
    startup: &'r Startup<'s, Journal, SystemClock, OsRng, Notifier>,
    sessions: &'r HostSessions,
    /// The placement directives pending, filled by recovery (the `startup`'s index).
    placements: PlacementIndex,
    epoch: Epoch,
    mode: Mode,
    /// The version the session was welcomed with.
    version: ProtocolVersion,
    directives: D,
    observations: O,
    /// The service's records, when this process's data plane notes its floor in them.
    records: Option<&'r Records>,
}

/// How a run ended.
enum RunEnd {
    /// The root was cancelled: the daemon stops.
    Shutdown,
    /// The link ended, after recovery completed unless the data plane is a process of its own: a
    /// new run follows.
    SessionEnded,
}

/// The data plane the runs are joined to.
enum DataSide<'e> {
    /// This process's own, over the in-process link.
    Here {
        exec: Box<Exec>,
        floor: Box<NotedFloor>,
        cut: &'e SessionCut,
    },
    /// A process of its own, which connects to the link socket, and the wait between two runs.
    Joining(LinkListener, Pace),
}

/// The run's own state over the daemon's: the hosts' open sessions and the placement directives
/// pending. One index of those for the run: recovery fills it and settles the directives an older
/// run sent (DP-08), the manager, relay and inbox share it.
#[derive(Default)]
struct RunState {
    sessions: HostSessions,
    placements: PlacementIndex,
}

/// Runs the daemon until `stops.force` is cancelled, or `stops.graceful` ended the run clean
/// (both by [`crate::supervise::on_signals`] in the binary), reporting each run's [`Ready`] to
/// `ready`.
///
/// # Errors
/// [`DaemonError`]; a stopped run is `Ok`.
pub async fn run(
    options: Options,
    stops: Stops,
    ready: &(dyn Fn(&Ready) + Sync),
) -> Result<(), DaemonError> {
    run_with(options, stops, ready, &Seams::default()).await
}

/// [`run`] with a test's [`Seams`]: each data-plane session ended early when its `cut` asks,
/// P12's grace at its pace, and its `unsaved` observations (production changes none).
///
/// # Errors
/// As [`run`].
pub async fn run_with(
    options: Options,
    stops: Stops,
    ready: &(dyn Fn(&Ready) + Sync),
    seams: &Seams,
) -> Result<(), DaemonError> {
    run_control_plane(options, stops, ready, seams, false).await
}

/// Runs `--role control` as [`run`] runs both planes: each run waits for a data plane to connect
/// to the link socket, and a session that ends, at any point, is followed by the wait for the
/// next (ADR 0094): a data plane that dies never stops it.
///
/// # Errors
/// As [`run`].
pub async fn run_control(
    options: Options,
    stops: Stops,
    ready: &(dyn Fn(&Ready) + Sync),
) -> Result<(), DaemonError> {
    run_control_plane(options, stops, ready, &Seams::default(), true).await
}

/// The configuration loaded and its two places made: what every role does first. Both places are
/// checked, ancestors included, before anything is written in either.
pub(crate) fn prepared(options: &Options) -> Result<Loaded, DaemonError> {
    let loaded = load(&options.config, &options.env).map_err(DaemonError::Config)?;
    // before anything is written, in the new places above all (ADR 0095)
    if let Some(installed) = &options.installed {
        let configured = paths::whereabouts(
            loaded.config.state_dir.as_deref(),
            &loaded.places,
            &options.env,
        );
        // another `tart_home` starts: the folders on record are listed beside it
        if configured.state_dir != installed.state_dir {
            return Err(DaemonError::Moved {
                config: options.config.clone(),
                installed: Box::new(installed.clone()),
                configured: Box::new(configured),
            });
        }
    }
    let Places {
        state_dir,
        tart_home,
    } = &loaded.places;
    mayfly_adapter_tart::verify::check_path(state_dir).map_err(DaemonError::Places)?;
    mayfly_adapter_tart::verify::check_path(tart_home).map_err(DaemonError::Places)?;
    private_dir(state_dir)?;
    private_dir(tart_home)?;
    Ok(loaded)
}

/// The control plane, with its data plane in this process unless `split`.
async fn run_control_plane(
    options: Options,
    stops: Stops,
    ready: &(dyn Fn(&Ready) + Sync),
    seams: &Seams,
    split: bool,
) -> Result<(), DaemonError> {
    let shutdown = &stops.force;
    let loaded = prepared(&options)?;
    let launchers = if split {
        Shipped::new()
    } else {
        shipped_launchers(&loaded, &options)?
    };
    let config = &loaded.config;
    let state_dir = &loaded.places.state_dir;
    let _owner = StateDirLock::acquire(state_dir).map_err(DaemonError::StateDir)?;
    let _data_owner = if split {
        None
    } else {
        Some(StateDirLock::acquire_data(state_dir).map_err(DaemonError::StateDir)?)
    };
    // opt-in and loopback only (ADR 0092, checked by the configuration): bound under the lock
    // and before the socket, the identity or the journal, so a taken port refuses the start
    // (73) with nothing of the run written. Pinned by
    // `tests/daemon.rs::should_refuse_to_start_and_write_nothing_when_the_metrics_port_is_taken`.
    let endpoint = match config.metrics.listen {
        Some(address) => Some(
            crate::metrics::Endpoint::bind(address)
                .await
                .map_err(DaemonError::Metrics)?,
        ),
        None => None,
    };
    let listener = Listener::bind(&paths::socket(
        config.state_dir.as_deref(),
        &loaded.places,
        &options.env,
    ))
    .map_err(DaemonError::Socket)?;
    let link_listener = if split {
        Some(
            LinkListener::bind(&paths::link_socket(&loaded.places))
                .map_err(DaemonError::LinkSocket)?,
        )
    } else {
        None
    };
    let journal_path = state_dir.join("journal.db");
    let host = host_id(state_dir, &journal_path).map_err(DaemonError::Identity)?;
    // the service's run notes where it is before its data plane makes anything there
    note_places(&Records::of(&options, &loaded, &host)?).await?;
    let secrets = UriSecretProvider::from_process(
        std::slice::from_ref(&config.github.private_key),
        mayfly_adapter_secrets::DEFAULT_DEADLINE,
    );
    let github = crate::github::client(&config.github, secrets)
        .map_err(|_| DaemonError::Start("the GitHub client"))?;
    let journal = SqliteJournal::open(&journal_path, SqliteOptions::new(SystemClock.now()))
        .map_err(DaemonError::Journal)?;
    let unnoted = Unnoted::new();
    let mut folders = None;
    let mut _settling = None;
    let (mut data, facts) = match link_listener {
        Some(listener) => (
            DataSide::Joining(listener, Pace::new()),
            host_facts(&loaded).await?,
        ),
        None => {
            let DataPlaneParts {
                exec,
                floor,
                boot_id,
                folders: of_run,
                settling: tasks,
            } = data_plane(&loaded, &options, launchers, &host).await?;
            folders = Some(of_run);
            _settling = Some(tasks);
            let facts = StartFacts {
                reading: exec.ledger().probe.clone(),
                unmeasured: exec.ledger().unmeasured_listed(),
                boot_id,
            };
            let here = DataSide::Here {
                exec: Box::new(exec),
                floor: Box::new(NotedFloor {
                    file: floor,
                    records: Records::of(&options, &loaded, &host)?,
                    unnoted: unnoted.clone(),
                    refuses: false,
                }),
                cut: &seams.cut,
            };
            (here, facts)
        }
    };
    let sizing = crate::sizing::report(&config.host, Some(&facts.reading), &facts.unmeasured);
    let notifier = Notifier::new();
    let rng = OsRng::seeded().map_err(|_| DaemonError::Start("the random generator"))?;
    let projections =
        projection::control().map_err(|_| DaemonError::Start("the projection specs"))?;
    let store = AggregateStore::new::<ControlAggregates>(
        journal.clone(),
        SystemClock,
        rng,
        notifier.clone(),
    )
    .map_err(|_| DaemonError::Start("the aggregate store"))?
    .with_projections(projections);
    let key: [u8; 32] = random_bytes().map_err(|_| DaemonError::Start("the random generator"))?;
    let placements = Placements::default();
    let inventories = Inventories::new(host.clone());
    let daemon = Daemon {
        config,
        manifests: &loaded.manifests,
        reserves: facts.reading.reserve.resources,
        boot_id: facts.boot_id,
        host,
        version: options.version.clone(),
        journal,
        store,
        notifier,
        details: ConfigDetails::new(config, config.host.clone_disk_gib, key, placements.clone()),
        placements,
        build: BuildId::new(&options.version).map_err(|_| DaemonError::Start("the build id"))?,
        delivery: DeliveryConfig::default(),
        store_clock: AnchoredStoreClock::now_anchored(),
        sizing,
        readied: watch::channel(false).0,
        cleanup: watch::channel(false).0,
        unnoted,
        below_floor: below_floor(state_dir, &loaded.places.tart_home),
        tart_home: loaded.places.tart_home.clone(),
        folders: folders.as_ref(),
        github: GithubSide::new(github),
        job_end: seams.job_end,
        unsaved: seams.unsaved.clone(),
        relay_backoff: seams.relay_backoff.clone(),
        placement_backoff: seams.placement_backoff.clone(),
        late_first_pass: seams.late_first_pass,
        broker: Arc::new(JitBroker::new()),
        inventories,
        listing_wanted: tokio::sync::Notify::new(),
        listings: Listings::default(),
    };
    let service = Service {
        store: &daemon.store,
        host: &daemon.host,
        version: &daemon.version,
        sizing: &daemon.sizing,
        ready: &daemon.readied,
        cleanup: &daemon.cleanup,
        unnoted: &daemon.unnoted.why,
        below_floor: &daemon.below_floor,
        tart_home: &daemon.tart_home,
        follow: &daemon.notifier.follow,
        operators: Operators::this_user(),
        reaper: &daemon.github.reaper,
        trust: &daemon.github.trust,
        inventories: &daemon.inventories,
        listing_wanted: &daemon.listing_wanted,
        listings: &daemon.listings,
        folders: folders.as_ref(),
        metrics: endpoint.as_ref().map(crate::metrics::Endpoint::address),
    };
    // the socket stops with the root (its post-stop wait is bounded like the runs', in
    // parallel with them) or once the runs ended for another reason
    let stop_serving = Shutdown::new();
    let serving = operator::server::serve(&listener, &service, stop_serving.signal());
    let scraper =
        crate::metrics::Cached::new(Scraper { daemon: &daemon }, crate::metrics::FRESH_FOR);
    let metrics = async {
        if let Some(endpoint) = &endpoint {
            crate::metrics::serve(endpoint, &scraper, stop_serving.signal()).await;
        }
    };
    let forward = async {
        let (mut root, mut done) = (shutdown.signal(), stop_serving.signal());
        tokio::select! {
            () = root.cancelled() => stop_serving.cancel(),
            () = done.cancelled() => {}
        }
    };
    // terminal mode's wait, from the first Ctrl-C: once it runs out, the stop is P24
    let busy_wait = config.shutdown.busy_wait;
    let expire = async {
        let (mut graceful, mut done) = (stops.graceful.signal(), stop_serving.signal());
        tokio::select! {
            () = graceful.cancelled() => {}
            () = done.cancelled() => return,
        }
        tokio::select! {
            () = tokio::time::sleep(busy_wait) => {
                tracing::warn!(busy_wait_s = busy_wait.as_secs(), "terminal_stop_wait_expired");
                shutdown.cancel();
            }
            () = done.cancelled() => {}
        }
    };
    let runs = async {
        let ended = daemon
            .runs(&mut data, shutdown, &stops.graceful, ready)
            .await;
        stop_serving.cancel();
        ended
    };
    let ((), (), (), (), ended) = tokio::join!(serving, metrics, forward, expire, runs);
    ended
}

/// The metrics endpoint's source (RT-04), served through [`crate::metrics::Cached`]: a scrape
/// reads the host run, the five views the families use (narrowly, [`crate::metrics::read_fleet`]),
/// the pending effects and the GitHub side's counters as they are then, so nothing is counted
/// twice (a gauge from the projections, not a running tally).
struct Scraper<'a, 'd> {
    daemon: &'a Daemon<'d>,
}

impl crate::metrics::Scrape for Scraper<'_, '_> {
    async fn scrape(&self) -> Result<String, String> {
        let daemon = self.daemon;
        let run = daemon
            .store
            .load::<HostRun>(daemon.host.as_str())
            .await
            .map_err(|_| "the host run does not read".to_owned())?;
        let journal = daemon.store.journal();
        let view = crate::metrics::read_fleet(journal).await?;
        let (effects, _) = mayfly_control::queries::pending_effects(journal)
            .await
            .map_err(|e| e.to_string())?;
        let requests = daemon.github.client.auth().metrics().snapshot();
        let polls = daemon.github.polls.snapshot();
        Ok(crate::metrics::render(&crate::metrics::Inputs {
            run: &run,
            view: &view,
            effects: &effects,
            requests: &requests,
            polls: &polls,
            now: SystemClock.now(),
        }))
    }
}

impl Daemon<'_> {
    /// Runs until `shutdown` is cancelled or a run fails: one run per data-plane session.
    async fn runs(
        &self,
        data: &mut DataSide<'_>,
        shutdown: &Shutdown,
        graceful: &Shutdown,
        ready: &(dyn Fn(&Ready) + Sync),
    ) -> Result<(), DaemonError> {
        let readied = &self.readied;
        // the flag is set before the line is out, so a reader of the line sees it set
        let report = |line: &Ready| {
            readied.send_replace(true);
            ready(line);
        };
        loop {
            if shutdown.is_cancelled() {
                return Ok(());
            }
            self.readied.send_replace(false);
            self.cleanup.send_replace(false);
            let mut root = shutdown.signal();
            let bounded = async {
                root.cancelled().await;
                tokio::time::sleep(SHUTDOWN_DEADLINE).await;
            };
            let run = async {
                match data {
                    DataSide::Here { exec, floor, cut } => {
                        self.run_here(exec, floor, shutdown, graceful, &report, cut)
                            .await
                    }
                    DataSide::Joining(listener, pace) => {
                        self.run_joined(listener, pace, shutdown, graceful, &report)
                            .await
                    }
                }
            };
            let ended = tokio::select! {
                ended = run => ended?,
                () = bounded => {
                    tracing::error!("shutdown_deadline_passed");
                    RunEnd::Shutdown
                }
            };
            match ended {
                RunEnd::Shutdown => return Ok(()),
                RunEnd::SessionEnded => {
                    tracing::warn!("data_plane_session_ended");
                }
            }
        }
    }

    /// Start-up of one run.
    fn startup(&self, state: &RunState) -> Startup<'_, Journal, SystemClock, OsRng, Notifier> {
        Startup::new(
            &self.store,
            state.sessions.clone(),
            StartupConfig {
                host: self.host.clone(),
                boot_id: self.boot_id.clone(),
                version: self.version.clone(),
                reserves: self.reserves,
                crash_loop: false,
            },
        )
        .with_placements(state.placements.clone())
    }

    /// Steps 5 and 6 of start-up, once the session is open: the pools and their images, then the
    /// inventory recovery waits for.
    async fn begin(&self, epoch: Epoch, directives: &impl mayfly_protocol::DirectiveSink) {
        self.configure_pools(epoch).await;
        self.pin_images(epoch).await;
        self.inventories.restart();
        let inventory = Directive {
            directive_id: DirectiveId::from_u128(derive(&[
                b"report_inventory",
                self.host.as_str().as_bytes(),
                &epoch.get().to_be_bytes(),
            ])),
            epoch,
            issued_in: None,
            attempt: None,
            deadline: Deadline::after(self.store.clock().now(), INVENTORY_DEADLINE),
            kind: DirectiveKind::ReportInventory,
        };
        if directives.send(inventory).await.is_err() {
            tracing::warn!("inventory_request_not_sent");
        }
    }

    /// One run with a data plane of its own process, from its connection to the end of its
    /// session. Nothing is journaled while none is connected. A link that ends, before the
    /// welcome or before recovery completed included, is a data plane that died: the run is over
    /// and the next waits for another ([`RunEnd::SessionEnded`]). A graceful stop with none
    /// connected has nothing it could delete, so it is P24 at once. Pinned by
    /// `tests/daemon.rs::roles`.
    ///
    /// **Runs are spaced.** A data plane that dies right after its hello has begun a run: that it
    /// was there a moment before proves nothing, so the hello cannot be checked away. The next
    /// data plane is greeted only after `pace`'s wait, which doubles while sessions stay short, so
    /// a peer that flaps costs the journal a run every few seconds at most. Pinned by
    /// `tests/daemon.rs::roles::should_space_the_runs_and_take_the_next_data_plane_when_peers_die_before_their_welcome`.
    async fn run_joined(
        &self,
        listener: &LinkListener,
        pace: &mut Pace,
        shutdown: &Shutdown,
        graceful: &Shutdown,
        ready: &(dyn Fn(&Ready) + Sync),
    ) -> Result<RunEnd, DaemonError> {
        let (mut root, mut stop) = (shutdown.signal(), graceful.signal());
        let greeted = tokio::select! {
            biased;
            () = root.cancelled() => return Ok(RunEnd::Shutdown),
            () = stop.cancelled() => {
                tracing::warn!("terminal_stop_without_data_plane");
                return Ok(RunEnd::Shutdown);
            }
            greeted = listener.greet(&self.host, self.broker.clone()) => greeted,
        };
        let began = tokio::time::Instant::now();
        let ended = self
            .run_with_joined(greeted, shutdown, graceful, ready)
            .await?;
        if matches!(ended, RunEnd::SessionEnded) {
            pace.after(began.elapsed());
            pace.wait(async {
                tokio::select! {
                    () = root.cancelled() => {}
                    () = stop.cancelled() => {}
                }
            })
            .await;
        }
        Ok(ended)
    }

    /// The run of a data plane that said hello.
    async fn run_with_joined(
        &self,
        mut greeted: Greeted,
        shutdown: &Shutdown,
        graceful: &Shutdown,
        ready: &(dyn Fn(&Ready) + Sync),
    ) -> Result<RunEnd, DaemonError> {
        let state = RunState::default();
        let startup = self.startup(&state);
        let opened = startup
            .open(
                &mut greeted,
                &self.journal,
                (&self.journal, self.store.projections(), &self.build),
            )
            .await;
        let opened = match opened {
            Ok(opened) => opened,
            Err(StartupError::Link(_)) => return Ok(RunEnd::SessionEnded),
            Err(error) => return Err(DaemonError::Startup(error)),
        };
        let (directives, observations) = greeted
            .link
            .split()
            .map_err(|e| DaemonError::Session(e.to_string()))?;
        self.begin(opened.epoch, &directives).await;
        let ended = Box::pin(self.control_plane(
            Session {
                startup: &startup,
                sessions: &state.sessions,
                placements: state.placements.clone(),
                epoch: opened.epoch,
                mode: opened.mode,
                version: opened.accepted_version,
                directives,
                observations,
                records: None,
            },
            shutdown,
            graceful,
            ready,
        ))
        .await;
        session_ended(&state.sessions, &self.host);
        match ended {
            Err(DaemonError::SessionLost) => Ok(RunEnd::SessionEnded),
            ended => ended,
        }
    }

    /// One run with this process's data plane, over an in-process link of its own.
    async fn run_here(
        &self,
        exec: &mut Exec,
        floor: &NotedFloor,
        shutdown: &Shutdown,
        graceful: &Shutdown,
        ready: &(dyn Fn(&Ready) + Sync),
        cut: &SessionCut,
    ) -> Result<RunEnd, DaemonError> {
        let state = RunState::default();
        let startup = self.startup(&state);
        let (dp_link, cp_link) = inproc::link(
            inproc::DEFAULT_CAPACITY,
            SUPPORTED.to_vec(),
            SUPPORTED.to_vec(),
        );
        let launches = exec.ports().guest.secrets().clone();
        let mut dp_link = dp_link.with_launch_configs(Arc::new(launches.clone()));
        let cp_link = cp_link.with_launch_configs(self.broker.clone());
        let opening = async {
            let mut cp_link = cp_link;
            let opened = startup
                .open(
                    &mut cp_link,
                    &self.journal,
                    (&self.journal, self.store.projections(), &self.build),
                )
                .await;
            opened.map(|opened| (opened, cp_link))
        };
        let (entered, opened) = tokio::join!(exec.enter(&mut dp_link, floor), opening);
        let (opened, cp_link) = opened.map_err(DaemonError::Startup)?;
        entered.map_err(|e| DaemonError::Session(format!("{e:?}")))?;
        let (cp_directives, cp_observations) = cp_link
            .split()
            .map_err(|e| DaemonError::Session(e.to_string()))?;
        let (dp_directives, dp_observations) = dp_link
            .split()
            .map_err(|e| DaemonError::Session(e.to_string()))?;
        let (clock, at) = (exec.ports().clock, exec.session_clock());
        self.begin(opened.epoch, &cp_directives).await;
        let (ahead, epoch) = (floor.file.ahead(), opened.epoch);
        let data = async move {
            let (source, sink) = (Cuttable::new(dp_directives, cut.clone()), dp_observations);
            crate::data_role::serve_below(exec, source, &sink, ahead, epoch).await
        };
        let control = self.control_plane(
            Session {
                startup: &startup,
                sessions: &state.sessions,
                placements: state.placements.clone(),
                epoch: opened.epoch,
                mode: opened.mode,
                version: opened.accepted_version,
                directives: cp_directives,
                observations: cp_observations,
                records: Some(floor.records()),
            },
            shutdown,
            graceful,
            ready,
        );
        // boxed: the run's two planes are a large future, and polling it beside the expiry
        // inline overflows a debug build's 2 MiB test-thread stack
        let planes = Box::pin(async { tokio::join!(data, control) });
        let (served, ended) = tokio::select! {
            both = planes => both,
            never = crate::data_role::expire_launches(clock, || at, &launches) => match never {},
        };
        session_ended(&state.sessions, &self.host);
        if !matches!(ended, Ok(RunEnd::Shutdown)) {
            tracing::warn!(end = ?served, "data_plane_serve_ended");
        }
        ended
    }

    /// Applies each configured pool to its `Pool` stream when it changed (`ConfigurePool` at
    /// the next revision): the static demand the reconciler plans from. A pool the file no
    /// longer names is left as it is (decommissioning is the operator's).
    async fn configure_pools(&self, epoch: Epoch) {
        for pool in &self.config.pools {
            let Ok(state) = self.store.load::<Pool>(pool.name.as_str()).await else {
                tracing::warn!(pool = pool.name.as_str(), "pool_not_configured");
                continue;
            };
            let wanted = PoolConfig {
                revision: state.config.map_or(1, |c| c.revision.saturating_add(1)),
                tier: match pool.tier {
                    Tier::Trusted => TrustTier::Trusted,
                },
                os: match pool.guest_os {
                    GuestOs::Macos => DomainOs::Macos,
                    GuestOs::Linux => DomainOs::Linux,
                },
                vm_resources: Resources::new(
                    pool.memory_mib.saturating_mul(MIB),
                    self.config
                        .host
                        .clone_disk_gib
                        .map_or(0, |gib| gib.saturating_mul(GIB)),
                ),
                max_running: pool.max_running,
                min_prepared: pool.min_prepared,
                breaker_threshold: pool.breaker.failures,
                breaker_window: Millis::new(
                    u64::try_from(pool.breaker.window.as_millis()).unwrap_or(u64::MAX),
                ),
            };
            if state.config.is_some_and(|c| {
                PoolConfig {
                    revision: wanted.revision,
                    ..c
                } == wanted
            }) {
                continue;
            }
            let id = CommandId::from_u128(derive(&[
                b"configure_pool",
                pool.name.as_str().as_bytes(),
                format!("{wanted:?}").as_bytes(),
            ]));
            let command = Command::new(
                id,
                self.store.clock().now(),
                epoch,
                Actor::Startup,
                PoolCommand::ConfigurePool(ConfigurePool {
                    revision: wanted.revision,
                    tier: wanted.tier,
                    os: wanted.os,
                    vm_resources: wanted.vm_resources,
                    max_running: wanted.max_running,
                    min_prepared: Some(wanted.min_prepared),
                    breaker_threshold: wanted.breaker_threshold,
                    breaker_window: wanted.breaker_window,
                }),
            );
            match self
                .store
                .execute::<Pool>(SaveRequest::new(pool.name.as_str(), command))
                .await
            {
                Ok(Outcome::Accepted { .. }) => {}
                Ok(Outcome::Refused { rejection, .. }) => {
                    tracing::warn!(
                        pool = pool.name.as_str(),
                        code = mayfly_control_domain::Rejection::code(&rejection),
                        "pool_configuration_refused"
                    );
                }
                Err(_) => {
                    tracing::warn!(pool = pool.name.as_str(), "pool_not_configured");
                }
            }
        }
    }

    /// Registers each pool's image from its manifest, records its verification and pins the pool
    /// to it (OPS-02, ADR 0091): the manifest passed [`load`]'s checks against this deployment,
    /// which is what `Verified` means here; the content is verified by the data plane at its
    /// pull (ADR 0087 decision 7). Each step is idempotent, so every run repeats them, and a
    /// manifest whose digest changed moves the pin (`ImagePinned{previous}`). A refusal (the
    /// digest registered with another manifest, a rejected or withdrawn image) leaves the pool's
    /// pin as it was and is logged for the operator; the run goes on. Pinned by
    /// `tests/daemon.rs::should_pin_each_pool_to_its_manifest_image_when_the_daemon_starts`.
    async fn pin_images(&self, epoch: Epoch) {
        for (pool, manifest) in self.manifests {
            let digest = &manifest.source.digest;
            let registered = images::register_image(
                &self.store,
                digest,
                manifest.recorded(),
                Actor::Startup,
                epoch,
            )
            .await;
            match &registered {
                Ok(()) => {}
                Err(error @ CatalogError::Save(_)) => tracing::warn!(
                    pool = pool.as_str(),
                    digest = digest.as_str(),
                    code = error.code(),
                    "image_registration_failed"
                ),
                Err(error @ CatalogError::Refused(_)) => {
                    // to have it taken, these go into the manifest, with that runner's own SHA-256
                    let held = images::registered_as(&self.store, digest).await;
                    let held = held.ok().flatten();
                    let runner = held
                        .map(|m| m.runner_version)
                        .map(|v| format!("{}.{}.{}", v.major, v.minor, v.patch));
                    tracing::error!(
                        pool = pool.as_str(),
                        digest = digest.as_str(),
                        code = error.code(),
                        registered_runner = runner,
                        registered_revision = held.map(|m| m.revision),
                        "image_registration_refused"
                    );
                }
            }
            if registered.is_err() {
                continue;
            }
            let verified = images::record_verification(
                &self.store,
                digest,
                Verification::Passed,
                Actor::Startup,
                epoch,
            )
            .await;
            match &verified {
                Ok(()) => {}
                Err(error @ CatalogError::Save(_)) => tracing::warn!(
                    pool = pool.as_str(),
                    digest = digest.as_str(),
                    code = error.code(),
                    "image_verification_failed"
                ),
                Err(error @ CatalogError::Refused(_)) => tracing::error!(
                    pool = pool.as_str(),
                    digest = digest.as_str(),
                    code = error.code(),
                    "image_verification_refused"
                ),
            }
            if verified.is_err() {
                continue;
            }
            match images::pin_image(&self.store, pool, digest, Actor::Startup, epoch).await {
                Ok(_) => {}
                Err(error @ PinError::Save(_)) => tracing::warn!(
                    pool = pool.as_str(),
                    digest = digest.as_str(),
                    code = error.code(),
                    "image_pin_failed"
                ),
                Err(error) => tracing::error!(
                    pool = pool.as_str(),
                    digest = digest.as_str(),
                    code = error.code(),
                    "image_pin_refused"
                ),
            }
        }
    }

    /// The control plane's side of one run: the supervised loops, then the clean end when the
    /// root was cancelled or terminal mode's graceful stop settled. Owns the link's
    /// control-plane halves, so the data plane's serve ends once this returns.
    async fn control_plane<D, O>(
        &self,
        session: Session<'_, '_, D, O>,
        shutdown: &Shutdown,
        graceful: &Shutdown,
        ready: &(dyn Fn(&Ready) + Sync),
    ) -> Result<RunEnd, DaemonError>
    where
        D: mayfly_protocol::DirectiveSink + Clone + 'static,
        O: mayfly_protocol::ObservationSource,
    {
        let Session {
            startup,
            sessions,
            placements: index,
            epoch,
            mode,
            version,
            directives,
            mut observations,
            records,
        } = session;
        let workers_with = |delivery: DeliveryConfig| -> Result<Worker, DaemonError> {
            Ok(DeliveryWorker::new(
                self.journal.clone(),
                self.journal.ledger(self.store_clock),
                OsRng::seeded().map_err(|_| DaemonError::Start("the random generator"))?,
                SystemClock,
                delivery,
            ))
        };
        let workers = || workers_with(self.delivery);
        let backed_off = |backoff: &RelayBackoff| {
            backoff.get().map_or(self.delivery, |after| DeliveryConfig {
                backoff_base: after,
                backoff_cap: after,
                ..self.delivery
            })
        };
        let relaying = backed_off(&self.relay_backoff);
        let placing = backed_off(&self.placement_backoff);
        let (saga_worker, relay_worker, placement_worker) =
            (workers()?, workers_with(relaying)?, workers_with(placing)?);
        let (breaker_worker, quarantine_worker) = (workers()?, workers()?);
        let breaker = BreakerPolicy::new(&self.store, epoch);
        let quarantine = QuarantinePolicy::new(&self.store, epoch);
        let saga = AttemptSaga::new(&self.store, sessions.clone(), SagaConfig::default());
        let placement_relay = PlacementRelay::new(
            &self.store,
            directives.clone(),
            SystemClock,
            sessions.clone(),
            PlacementRelayConfig::default(),
            &self.delivery,
            index.clone(),
        )
        .holding_unnoted(Arc::clone(&self.unnoted.held));
        let manager = PlacementManager::new(
            &self.store,
            &self.journal,
            PlacementConfig::new(epoch),
            self.notifier.placement.clone(),
            index.clone(),
        );
        let asks = directives.clone();
        // set while the run only cleans up: nothing that makes or starts a VM goes out. Clones
        // too: the base names a clone is composed with are the daemon's, not the run's, so
        // after a lost session a reserved or retried one is sendable. Pinned by
        // `tests/daemon.rs::should_hold_a_retried_clone_when_a_later_run_only_cleans_up`.
        let starts_held = Arc::new(AtomicBool::new(false));
        let relay = DirectiveRelay::new(
            LinkSink::new(
                &self.store,
                directives,
                SystemClock,
                self.details.clone(),
                sessions.clone(),
                SinkConfig::default(),
                &self.delivery,
            )
            .holding_starts(Arc::clone(&starts_held))
            .holding_unnoted(Arc::clone(&self.unnoted.held)),
        );
        let reconciler = Reconciler::new(
            &self.store,
            &self.journal,
            ReconcilerConfig {
                policies: crate::config::reconciler_policies(self.config),
                ..ReconcilerConfig::new(epoch)
            },
            self.notifier.reconciler.clone(),
        )
        .with_prepared(self.notifier.prepared.clone());
        let terms = TermsPolicy::new(
            &self.store,
            &self.journal,
            TermsConfig::new(epoch),
            self.notifier.terms.clone(),
        );
        let hold_began = tokio::sync::Notify::new();
        let hold = Hold {
            holder: &reconciler,
            began: &hold_began,
        };
        let seen = || crate::tart_folders::folders(&self.tart_home, self.folders);
        let attention =
            Attention::new(&self.store, epoch, &self.inventories, asks, hold).in_folders(&seen);
        reconciler.set_safe_mode(mode == Mode::Safe);
        reconciler.set_closed(self.unnoted.held());
        manager.set_safe_mode(mode == Mode::Safe);
        terms.set_safe_mode(mode == Mode::Safe);
        let run = Shutdown::new();
        let (recovered_tx, recovered) = watch::channel(None::<Mode>);
        // set when recovery waits for the image listing alone: the saga and the directive relay
        // then run, to clean up what is finished
        let (cleaning_tx, cleaning) = watch::channel(false);
        // set once the ready line is out: the terms policy's loop starts only then, so its
        // passes never race the ready line's own pass on the host stream
        let (readied_tx, readied) = watch::channel(false);
        // set after the first placement pass, which tells the relay the base names a clone is
        // composed with; a pass that failed sets it too, so it holds up no ready line
        let (placed_tx, placed) = watch::channel(false);
        // set once the reconciler passed with this host stopping: the graceful stop reads the
        // leases only then, so a pass that read the fleet before the stop cannot reserve after
        // the stop found the host empty
        let (planned_tx, planned) = watch::channel(false);
        let losses = index.clone();
        self.listings.new_run(version);
        let inbox = Inbox::new(&self.store, self.host.clone(), epoch)
            .with_placements(index)
            .with_inventories(&self.inventories);
        let empty = BTreeMap::new();
        // RT-07: the listeners, the job facts, the registration manager and the reaper
        let github = GithubRun::new(RunInputs {
            store: &self.store,
            journal: &self.journal,
            store_clock: self.store_clock,
            notifier: &self.notifier,
            side: &self.github,
            broker: &self.broker,
            host: &self.host,
            pools: &self.config.pools,
            github: &self.config.github,
            job_end: self.job_end,
            sessions,
            epoch,
        })
        .map_err(|_| DaemonError::Start("the random generator"))?;
        let serve_github = {
            let (recovered, cancel) = (recovered.clone(), run.signal());
            let github = &github;
            async move { github.serve(&recovered, &cancel).await }
        };

        let forward = {
            let mut root = shutdown.signal();
            let mut ours = run.signal();
            let run = run.clone();
            async move {
                tokio::select! {
                    () = root.cancelled() => run.cancel(),
                    () = ours.cancelled() => {}
                }
            }
        };

        let observe = {
            let mut cancel = run.signal();
            let run = run.clone();
            let saga = &saga;
            let inbox = &inbox;
            let empty = &empty;
            let reconciler = &reconciler;
            let manager = &manager;
            let terms = &terms;
            async move {
                let mut done = false;
                // every attempt is classified, and only the image listing is missing
                let mut cleaning = false;
                let mut held = false;
                let mut hypervisor_refuses = false;
                let mut expiries = crate::observe::Expiries::default();
                loop {
                    let observation = tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Ok(RunEnd::Shutdown),
                        received = observations.recv() => received,
                    };
                    let Ok(observation) = observation else {
                        run.cancel();
                        return if done {
                            Ok(RunEnd::SessionEnded)
                        } else {
                            Err(DaemonError::SessionLost)
                        };
                    };
                    let is_inventory = matches!(
                        observation.kind,
                        ObservationKind::Inventory { .. }
                            | ObservationKind::InventoryIncomplete { .. }
                    );
                    if is_inventory && !done && !cleaning {
                        let mut waits = None;
                        match startup.recover(&observation, empty, saga).await {
                            Ok(Recovery::Waiting { images, waiting }) => {
                                waits = Some(images);
                                if images && waiting.is_empty() {
                                    cleaning = true;
                                    // cleanups it holds are reconsidered by the listings to come
                                    held = true;
                                    starts_held.store(true, Ordering::Release);
                                    cleaning_tx.send_replace(true);
                                }
                                // every inventory asks again
                                if images && self.listings.say_waiting(self.store.clock().now()) {
                                    tracing::warn!("recovery_waits_for_image_listing");
                                }
                            }
                            Ok(Recovery::Completed(recovered)) => {
                                done = true;
                                held = !recovered.held.is_empty();
                                for name in &recovered.reported {
                                    tracing::warn!(vm = name.as_str(), "unrecorded_vm_reported");
                                }
                                let _ = recovered_tx.send(Some(Mode::Normal));
                            }
                            Ok(Recovery::SafeMode { .. }) => {
                                done = true;
                                reconciler.set_safe_mode(true);
                                manager.set_safe_mode(true);
                                terms.set_safe_mode(true);
                                let _ = recovered_tx.send(Some(Mode::Safe));
                            }
                            Err(error) => {
                                run.cancel();
                                return Err(DaemonError::Startup(error));
                            }
                        }
                        let now = self.store.clock().now();
                        self.listings.observed(&observation.kind, now, waits);
                        continue;
                    }
                    if is_inventory && !cleaning {
                        let now = self.store.clock().now();
                        self.listings.observed(&observation.kind, now, None);
                    }
                    if let ObservationKind::CapacityReported(report) = &observation.kind {
                        let refuses = mayfly_control::inbox::hypervisor_refuses(report);
                        if refuses && !hypervisor_refuses {
                            tracing::warn!(
                                macos_guests = report.used.macos_guests,
                                configured = report.totals.macos_guests,
                                "hypervisor_refused_macos_guest"
                            );
                        }
                        hypervisor_refuses = refuses;
                    }
                    if expiries.first(&observation) {
                        let expired =
                            crate::observe::expired(self.store.journal(), &observation).await;
                        tracing::warn!(
                            directive = expired.directive,
                            attempt = expired.attempt,
                            pool = expired.pool,
                            "directive_expired_before_its_start"
                        );
                    }
                    // only what the inbox recorded may prove a VM absent (CP-06) or release a
                    // cleanup held for it
                    match crate::observe::record(inbox, &observation, &self.unsaved, &mut cancel)
                        .await
                    {
                        Kept::Recorded => self.inventories.observed(&observation),
                        Kept::Dropped => continue,
                        Kept::Ended => return Ok(RunEnd::Shutdown),
                    }
                    // a base seen missing mid-run is recorded lost only once a later ask says so
                    if losses.take_wanted() {
                        self.listing_wanted.notify_one();
                    }
                    if is_inventory && held {
                        match startup.resume_held(&observation, empty, saga).await {
                            Ok(still) => held = !still.is_empty(),
                            Err(_) => tracing::warn!("held_cleanup_not_reconsidered"),
                        }
                    }
                    // the listing that brings the images completes the recovery, its losses
                    // recorded first
                    if is_inventory && cleaning {
                        let mode = match startup.complete_placements(&observation).await {
                            Ok(Recovery::Completed(recovered)) => {
                                for name in &recovered.reported {
                                    tracing::warn!(vm = name.as_str(), "unrecorded_vm_reported");
                                }
                                Some(Mode::Normal)
                            }
                            Ok(Recovery::SafeMode { .. }) => {
                                reconciler.set_safe_mode(true);
                                manager.set_safe_mode(true);
                                terms.set_safe_mode(true);
                                Some(Mode::Safe)
                            }
                            Ok(Recovery::Waiting { .. }) => None,
                            Err(error) => {
                                run.cancel();
                                return Err(DaemonError::Startup(error));
                            }
                        };
                        let now = self.store.clock().now();
                        let waits = Some(mode.is_none());
                        self.listings.observed(&observation.kind, now, waits);
                        if let Some(mode) = mode {
                            done = true;
                            cleaning = false;
                            starts_held.store(false, Ordering::Release);
                            self.cleanup.send_replace(false);
                            let _ = recovered_tx.send(Some(mode));
                        } else if self.listings.say_waiting(now) {
                            tracing::warn!("recovery_waits_for_image_listing");
                        }
                    }
                }
            }
        };

        let consume = {
            let (cancel, notifier, terms) = (run.signal(), &self.notifier, &terms);
            let gates = Gates {
                recovered: recovered.clone(),
                cleaning: cleaning.clone(),
                placed: placed.clone(),
                unnoted: self.unnoted.why.subscribe(),
            };
            host_side(
                cancel,
                HostSide {
                    saga: Durable {
                        worker: &saga_worker,
                        consumer: &saga,
                        kicks: &notifier.saga,
                    },
                    relay: Durable {
                        worker: &relay_worker,
                        consumer: &relay,
                        kicks: &notifier.relay,
                    },
                    placement: Durable {
                        worker: &placement_worker,
                        consumer: &placement_relay,
                        kicks: &notifier.placement_relay,
                    },
                },
                gates,
                || {
                    self.cleanup.send_replace(true);
                },
                move || async move {
                    let applied = terms.run_pass().await.is_ok_and(|r| r.complete());
                    if !applied {
                        tracing::warn!("terms_pass_failed");
                    }
                    applied
                },
                |mode| {
                    ready(&Ready {
                        host: self.host.clone(),
                        epoch,
                        mode,
                    });
                    let _ = readied_tx.send(true);
                },
            )
        };

        // CP-06: the consumers that only journal (P15, P16), in a loop of their own from recovery on:
        // the ready line does not wait for them, nor does the saga. They run in safe mode too.
        // Each has its own turns, so a quarantined VM's slot is held and its case opened without
        // waiting for the breaker's first catch-up, which reads the whole journal.
        let journaling = {
            let mut cancel = run.signal();
            let mut recovered = recovered.clone();
            let (breaker, breaker_worker) = (&breaker, &breaker_worker);
            let (quarantine, quarantine_worker) = (&quarantine, &quarantine_worker);
            async move {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    Ok(_) = recovered.wait_for(Option::is_some) => {}
                }
                let quarantines =
                    Consuming::new(quarantine_worker, quarantine, &self.notifier.quarantine).await;
                let breakers =
                    Consuming::new(breaker_worker, breaker, &self.notifier.breaker).await;
                tokio::join!(quarantines.run(cancel.clone()), breakers.run(cancel));
            }
        };

        // CP-06: cases escalated (P16) and unknown effects asked about (P19), in safe mode too
        let attend = {
            let mut cancel = run.signal();
            let mut recovered = recovered.clone();
            let attention = &attention;
            async move {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    Ok(_) = recovered.wait_for(Option::is_some) => {}
                }
                attention.run(&self.listing_wanted, &mut cancel).await;
            }
        };

        let timeouts = {
            let mut cancel = run.signal();
            let mut recovered = recovered.clone();
            let mut cleaning = cleaning.clone();
            let saga = &saga;
            async move {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    Ok(_) = recovered.wait_for(Option::is_some) => {}
                    Ok(_) = cleaning.wait_for(|c| *c) => {}
                }
                loop {
                    let wait = saga.next_due().map_or(COARSE, |due| {
                        Duration::from_millis(
                            due.get().saturating_sub(self.store.clock().now().get()),
                        )
                        .clamp(TIMER_FLOOR, COARSE)
                    });
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(wait) => {}
                    }
                    let _report = saga.expire_due().await;
                }
            }
        };

        let reconcile = {
            let mut cancel = run.signal();
            let mut recovered = recovered.clone();
            let reconciler = &reconciler;
            let planned_tx = &planned_tx;
            let hold_began = &hold_began;
            let stop = graceful.signal();
            async move {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    Ok(_) = recovered.wait_for(Option::is_some) => {}
                }
                let normal = *recovered.borrow() == Some(Mode::Normal);
                reconcile_loop(
                    &RunPasses {
                        reconciler,
                        clock: self.store.clock(),
                        host: &self.host,
                        hold_began,
                    },
                    ReconcileWakes {
                        kicked: &self.notifier.reconciler,
                        prepared: &self.notifier.prepared,
                        stopping: &self.notifier.stopping,
                    },
                    LoopControl {
                        host: &self.host,
                        normal,
                        stop,
                        cancel,
                        planned: planned_tx,
                    },
                )
                .await;
            }
        };

        // a floor the records did not take is noted again until they do; then the closing and the
        // sink's hold are lifted, and the consume loop below sends what was held
        let renote = {
            let mut cancel = run.signal();
            let reconciler = &reconciler;
            let host = &self.host;
            async move {
                let Some(records) = records else { return };
                while self.unnoted.held() {
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(NOTE_EVERY) => {}
                    }
                    // the lock may be another's for some seconds: a run that ends does not wait
                    let noted = tokio::select! {
                        () = cancel.cancelled() => return,
                        noted = records.note() => noted,
                    };
                    match noted {
                        Ok(()) => {
                            reconciler.set_closed(false);
                            self.unnoted.lift();
                            if let Ok(stream) = stream_of::<Host>(&host.to_string()) {
                                self.notifier.reconciler.kick(&stream);
                            }
                        }
                        Err(error) => self.unnoted.hold(&error),
                    }
                }
            }
        };

        // P17 (CP-07): the placement manager's passes, on its kicks, its interval and the next
        // directive deadline; after each, the clone details' bases follow this host's
        // materialised placements
        let place = {
            let mut cancel = run.signal();
            let mut recovered = recovered.clone();
            let manager = &manager;
            async move {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    Ok(_) = recovered.wait_for(Option::is_some) => {}
                }
                if self.late_first_pass {
                    for _ in 0..LATE_TURNS {
                        tokio::task::yield_now().await;
                    }
                }
                loop {
                    match manager.tick().await {
                        Ok(Some(report)) => {
                            self.placements.replace(
                                report
                                    .bases
                                    .iter()
                                    .filter(|((host, _), _)| *host == self.host)
                                    .map(|((_, digest), name)| (digest.clone(), name.as_str())),
                            );
                        }
                        Ok(None) => {}
                        Err(_) => tracing::warn!("placement_pass_failed"),
                    }
                    placed_tx.send_replace(true);
                    let wait = Duration::from_millis(
                        manager
                            .next_due()
                            .get()
                            .saturating_sub(self.store.clock().now().get()),
                    )
                    .clamp(Duration::from_secs(1), COARSE);
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = self.notifier.placement.wait() => {}
                        () = tokio::time::sleep(wait) => {}
                    }
                }
            }
        };

        // P4 (CP-08): the terms policy's passes, on its kicks and its interval, from the ready
        // line on (the ready line's own pass is the first): each pool's terms applied on this
        // host at the pool's terms revision, so the reconciler can reserve. The host stream moves
        // with every reservation and report, so a pass waits at least `TERMS_FLOOR` after the
        // last before a kick starts another.
        let apply_terms = {
            let mut cancel = run.signal();
            let mut readied = readied;
            let terms = &terms;
            async move {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    Ok(_) = readied.wait_for(|r| *r) => {}
                }
                loop {
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(TERMS_FLOOR) => {}
                    }
                    let wait = terms_pass(terms).await;
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = self.notifier.terms.wait() => {}
                        () = tokio::time::sleep(wait) => {}
                    }
                }
            }
        };

        // RT-05a: terminal mode's graceful stop of this run, once recovery completed: the run
        // ends clean once no lease but a quarantined one is left on the host; in safe mode (or
        // once an unknown kind was met) nothing destructive may run, so the stop is P24 at once
        let terminal = {
            let mut cancel = run.signal();
            let mut stop = graceful.signal();
            let mut recovered = recovered.clone();
            let mut planned = planned;
            let run = run.clone();
            async move {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = stop.cancelled() => {}
                }
                tokio::select! {
                    () = cancel.cancelled() => return,
                    Ok(_) = recovered.wait_for(Option::is_some) => {}
                }
                if *recovered.borrow() != Some(Mode::Normal) || self.notifier.unknown_kind_seen() {
                    tracing::warn!("terminal_stop_in_safe_mode");
                    shutdown.cancel();
                    return;
                }
                tokio::select! {
                    () = cancel.cancelled() => return,
                    Ok(_) = planned.wait_for(|p| *p) => {}
                }
                loop {
                    // taken before the read, so a commit after it wakes the next turn
                    let _ = self.notifier.stop.take();
                    if self.stop_settled().await {
                        run.cancel();
                        return;
                    }
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = self.notifier.unknown_kind() => {
                            tracing::warn!("terminal_stop_in_safe_mode");
                            shutdown.cancel();
                            return;
                        }
                        () = self.notifier.stop.wait() => {}
                        () = tokio::time::sleep(COARSE) => {}
                    }
                }
            }
        };

        let unknown = {
            let mut cancel = run.signal();
            let reconciler = &reconciler;
            let manager = &manager;
            let terms = &terms;
            async move {
                tokio::select! {
                    () = cancel.cancelled() => {}
                    () = self.notifier.unknown_kind() => {
                        reconciler.set_safe_mode(true);
                        manager.set_safe_mode(true);
                        terms.set_safe_mode(true);
                        if enter_safe_mode(
                            &self.store,
                            sessions,
                            &self.host,
                            epoch,
                            SafeModeReason::UnknownEventKind,
                        )
                        .await
                        .is_err()
                        {
                            tracing::error!("safe_mode_not_recorded");
                        }
                    }
                }
            }
        };

        let ((), ended, (), (), (), (), (), (), (), (), (), (), ()) = tokio::join!(
            forward,
            observe,
            consume,
            journaling,
            attend,
            timeouts,
            reconcile,
            place,
            renote,
            apply_terms,
            terminal,
            unknown,
            serve_github
        );
        // a run that ended while it cleaned up cleans up nothing any more
        self.cleanup.send_replace(false);
        if matches!(ended, Ok(RunEnd::Shutdown)) {
            self.end_run(epoch).await;
        }
        ended
    }

    /// Whether terminal mode's graceful stop has nothing left to wait for on this host: every
    /// lease left is quarantined, or none is. A lease is released only on its VM's deletion or
    /// loss being observed (`vm_deleted`, `attempt_lost`) or for a reservation never started, and
    /// a quarantined one is an operator's case (ADR 0025), so this is
    /// `formal/recovery.qnt`'s `settled` for every record. A host stream that cannot be read
    /// is not settled.
    async fn stop_settled(&self) -> bool {
        match self.store.load::<Host>(self.host.as_str()).await {
            Ok(host) => host
                .leases
                .values()
                .all(|lease| matches!(lease.phase, LeasePhase::Quarantined { .. })),
            Err(_) => {
                tracing::warn!("terminal_stop_host_unread");
                false
            }
        }
    }

    /// P24's record: `BeginShutdown` then `EndRun`, under the run's epoch.
    async fn end_run(&self, epoch: Epoch) {
        let Ok(state) = self.store.load::<HostRun>(self.host.as_str()).await else {
            tracing::error!("run_end_not_recorded");
            return;
        };
        for (step, body) in [
            (&b"begin_shutdown"[..], HostRunCommand::BeginShutdown),
            (&b"end_run"[..], HostRunCommand::EndRun),
        ] {
            let id = CommandId::from_u128(derive(&[
                step,
                self.host.as_str().as_bytes(),
                &state.run_no.to_be_bytes(),
            ]));
            let command = Command::new(
                id,
                self.store.clock().now(),
                epoch,
                Actor::Automation { policy: SHUTDOWN },
                body,
            );
            let saved: Result<Outcome<_>, SaveError> = self
                .store
                .execute::<HostRun>(SaveRequest::new(self.host.as_str(), command))
                .await;
            if !matches!(saved, Ok(Outcome::Accepted { .. })) {
                tracing::error!("run_end_not_recorded");
                return;
            }
        }
    }
}

/// The `[log] level` `mayflyd` run as `euid` logs at: the default for a file it does not act on.
/// Pinned by `tests::should_log_at_the_default_when_the_config_is_refused`.
fn log_level(path: &Path, euid: u32) -> tracing::Level {
    Config::load_trusted(path, euid)
        .map_or(crate::logging::DEFAULT_LEVEL, |config| config.log.level)
}

/// Runs `mayflyd` in `role` on its own runtime until SIGTERM, or Ctrl-C's escalation ends it
/// ([`crate::supervise::on_signals`]: the graceful stop, a warning on stderr, then P24): the
/// binary's whole body, under umask `077`. Each run's ready line goes to stdout ([`Ready`]'s
/// `Display`, or [`crate::data_role::DataReady`]'s), flushed.
///
/// # Errors
/// [`DaemonError`]; its [`DaemonError::exit_code`] is the process's.
pub fn serve(options: Options, role: Role) -> Result<(), DaemonError> {
    // Everything the daemon creates (journal, floor, records, logs) is its user's alone (plan
    // §13), whatever umask it was started with; children inherit it.
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    // the process's one subscriber (GH-08, RT-04), before anything can log: JSON lines on
    // stderr at `[log] level`; a file that does not load logs at the default, and the run then
    // refuses it with the configuration's own report
    crate::logging::install(log_level(&options.config, trusted_file::effective_uid()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| DaemonError::Start("the async runtime"))?;
    let ended = runtime.block_on(async {
        let stops = Stops::default();
        let print = |ready: &dyn std::fmt::Display| {
            use std::io::Write as _;
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{ready}");
            let _ = out.flush();
        };
        let warn = |line: &str| {
            use std::io::Write as _;
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "{line}");
            let _ = err.flush();
        };
        let daemon = async {
            let ready = |line: &Ready| print(line);
            match role {
                Role::All => run(options, stops.clone(), &ready).await,
                Role::Control => run_control(options, stops.clone(), &ready).await,
                Role::Data => {
                    crate::data_role::run(options, stops.clone(), &|line| print(line)).await
                }
            }
        };
        tokio::pin!(daemon);
        tokio::select! {
            ended = &mut daemon => ended,
            installed = crate::supervise::on_signals(stops.clone(), warn) => {
                if installed.is_err() {
                    return Err(DaemonError::Start("the signal handlers"));
                }
                daemon.await
            }
        }
    });
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN);
    ended
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::os::unix::fs::PermissionsExt as _;

    use mayfly_control_domain::host::Host;
    use mayfly_domain::PoolName;
    use mayfly_testkit::contracts::journal::InjectedFault;
    use mayfly_testkit::fleet::{EPOCH, PoolSpec, T0, World, report, store};
    use mayfly_testkit::journal::MemoryJournal;

    use super::*;

    #[test]
    fn should_end_each_read_of_a_guest_before_its_directive_when_the_guest_hangs() {
        // given: a verification asks Tart for the VM first; an export only reads the guest
        let calls = [
            Deadlines::host().get + GUEST_DEADLINES.verify,
            GUEST_DEADLINES.diagnostics,
        ];

        // when
        let timeouts = mayfly_control::saga::DirectiveTimeouts::default();
        let directives =
            [timeouts.verify, timeouts.diagnostics].map(|t| Duration::from_millis(t.get()));

        // then
        let margin = Duration::from_millis(mayfly_data::ANSWER_MARGIN.get());
        for (call, directive) in calls.into_iter().zip(directives) {
            assert!(call + margin <= directive, "{call:?} of {directive:?}");
        }
    }

    /// A fleet with one host and one pool, both terms already applied by the kit, then the
    /// pool paused without them: terms due on the host.
    fn paused(journal: &MemoryJournal) -> mayfly_testkit::fleet::FleetStore {
        let fleet = store(journal, &mayfly_testkit::clock::FakeClock::at(T0));
        {
            let mut world = World::new(&fleet);
            world.register_host("h1", report(64, 0, 8));
            world.configure_pool(PoolSpec {
                name: PoolName::new("lin").unwrap_or_else(|e| panic!("{e}")),
                os: DomainOs::Linux,
                memory_gib: 4,
                max_running: 2,
                min_prepared: 0,
                breaker: 3,
            });
            let paused = world.command::<Pool>("lin", Actor::Startup, PoolCommand::PausePool);
            assert_eq!(paused, Ok(()));
        }
        fleet
    }

    fn open_on(fleet: &mayfly_testkit::fleet::FleetStore) -> Option<bool> {
        let lin = PoolName::new("lin").unwrap_or_else(|e| panic!("{e}"));
        mayfly_testkit::block_on(fleet.load::<Host>("h1"))
            .unwrap_or_else(|e| panic!("{e}"))
            .pool_terms
            .get(&lin)
            .map(|t| t.open)
    }

    #[tokio::test]
    async fn should_ask_for_no_session_when_the_mark_is_away() {
        // given: a home's floor and a mark, both raised by this process
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("images")).expect("the images folder");
        let file = FloorFile::in_home(dir.path());
        let mark = FloorFile::in_state(dir.path());
        file.raise(Epoch::new(3)).await.expect("the home's floor");
        mark.raise(Epoch::new(3)).await.expect("the mark");
        let both = check_both(&file, &mark).await.expect("both read");

        // when
        std::fs::remove_file(mark.path()).expect("the mark goes away");
        let without = check_both(&file, &mark).await;

        // then: the check that comes before a session is asked for fails
        assert_eq!(both, Some(Epoch::new(3)));
        assert!(without.is_err());
    }

    #[test]
    fn should_log_at_the_default_when_the_config_is_refused() {
        // given: a configuration that asks for debug, private, then writable by its group
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("config.toml");
        let minimal =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config/valid/minimal.toml");
        let text = std::fs::read_to_string(minimal).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(&path, format!("{text}\n[log]\nlevel = \"debug\"\n"))
            .unwrap_or_else(|e| panic!("{e}"));

        // when
        let [private, shared] = [0o600, 0o664].map(|mode| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .unwrap_or_else(|e| panic!("{e}"));
            log_level(&path, trusted_file::effective_uid())
        });

        // then
        assert_eq!(
            (private, shared),
            (tracing::Level::DEBUG, crate::logging::DEFAULT_LEVEL)
        );
    }

    #[test]
    fn should_pass_and_wait_until_due_when_the_terms_loop_runs() {
        // given: the pause's terms due on the host
        let journal = MemoryJournal::new();
        let fleet = paused(&journal);
        let terms = TermsPolicy::new(&fleet, &journal, TermsConfig::new(EPOCH), Kicks::new(8));
        let before = open_on(&fleet);

        // when
        let wait = runtime().block_on(terms_pass(&terms));

        // then: applied, and the next pass is an interval away
        assert_eq!(before, Some(true));
        assert_eq!(open_on(&fleet), Some(false));
        assert_eq!(wait, COARSE);
    }

    #[test]
    fn should_wait_for_the_next_pass_when_a_terms_pass_is_incomplete() {
        // given: the store fails the terms' save
        let journal = MemoryJournal::new();
        let fleet = paused(&journal);
        let terms = TermsPolicy::new(&fleet, &journal, TermsConfig::new(EPOCH), Kicks::new(8));
        assert!(journal.inject(InjectedFault::StorageBeforeCommit));

        // when
        let wait = runtime().block_on(terms_pass(&terms));

        // then: nothing applied; the loop waits for a kick or the interval
        assert_eq!(open_on(&fleet), Some(true));
        assert_eq!(wait, COARSE);
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// A [`Passes`] that records when each pass ran on the paused clock, and cancels the loop
    /// once it was asked how long to wait twice.
    struct Counted {
        ticks: Cell<u32>,
        passes: RefCell<Vec<tokio::time::Instant>>,
        stopped: RefCell<Option<HostId>>,
        asked: Cell<u32>,
        cancel: Shutdown,
    }

    impl Passes for Counted {
        async fn tick(&self) -> bool {
            self.ticks.set(self.ticks.get() + 1);
            true
        }

        async fn pass(&self) -> bool {
            self.passes.borrow_mut().push(tokio::time::Instant::now());
            true
        }

        fn stop_on(&self, host: &HostId) {
            *self.stopped.borrow_mut() = Some(host.clone());
        }

        fn until_due(&self) -> Duration {
            self.asked.set(self.asked.get() + 1);
            if self.asked.get() >= 2 {
                self.cancel.cancel();
            }
            COARSE
        }
    }

    #[test]
    fn should_pass_a_bounded_number_of_times_when_the_run_stops_with_kicks_pending() {
        // given: the reconciler's own kicks pending (a host stream and a Prepared attempt
        // moved), which only `tick` takes, and the graceful stop asked
        let stream =
            mayfly_control::journal::StreamId::new("host-h1").unwrap_or_else(|e| panic!("{e}"));
        let (kicked, prepared, stopping) = (Kicks::new(8), Kicks::new(8), Kicks::new(8));
        kicked.kick(&stream);
        prepared.kick(&stream);
        stopping.kick(&stream);
        let (graceful, run) = (Shutdown::new(), Shutdown::new());
        graceful.cancel();
        let counted = Counted {
            ticks: Cell::new(0),
            passes: RefCell::new(Vec::new()),
            stopped: RefCell::new(None),
            asked: Cell::new(0),
            cancel: run.clone(),
        };
        let host = HostId::new("h1").unwrap_or_else(|e| panic!("{e}"));
        let planned = watch::channel(false).0;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap_or_else(|e| panic!("{e}"));

        // when: the loop runs until its second pass (the paused clock jumps to each timer)
        runtime.block_on(reconcile_loop(
            &counted,
            ReconcileWakes {
                kicked: &kicked,
                prepared: &prepared,
                stopping: &stopping,
            },
            LoopControl {
                host: &host,
                normal: true,
                stop: graceful.signal(),
                cancel: run.signal(),
                planned: &planned,
            },
        ));

        // then: no tick, the host planned as stopping and the first pass reported; the second
        // pass waited for the interval, not back to back on kicks only `tick` takes
        let passes = counted.passes.borrow();
        assert_eq!(counted.ticks.get(), 0);
        assert_eq!(passes.len(), 2);
        assert!(passes[1] - passes[0] >= COARSE, "{passes:?}");
        assert_eq!(counted.stopped.borrow().as_ref(), Some(&host));
        assert!(*planned.borrow());
    }

    #[test]
    fn should_report_caught_up_only_after_a_failed_catch_up_succeeds_when_retried() {
        // given
        let attempts = Cell::new(0);
        let waits = RefCell::new(Vec::new());
        let shutdown = Shutdown::new();
        let mut cancel = shutdown.signal();

        // when
        let caught_up = runtime().block_on(until_caught_up(
            || {
                attempts.set(attempts.get() + 1);
                let ok = attempts.get() > 2;
                async move { ok }
            },
            |wait| {
                waits.borrow_mut().push(wait);
                async {}
            },
            &mut cancel,
        ));

        // then
        assert!(caught_up);
        assert_eq!(attempts.get(), 3);
        assert_eq!(
            waits.into_inner(),
            [CATCH_UP_BACKOFF_FIRST, CATCH_UP_BACKOFF_FIRST * 2]
        );
    }

    #[test]
    fn should_not_report_caught_up_when_cancelled_while_catch_up_fails() {
        // given
        let shutdown = Shutdown::new();
        let mut cancel = shutdown.signal();
        let attempts = Cell::new(0);

        // when
        let caught_up = runtime().block_on(until_caught_up(
            || {
                attempts.set(attempts.get() + 1);
                shutdown.cancel();
                async { false }
            },
            |_| std::future::pending::<()>(),
            &mut cancel,
        ));

        // then
        assert!(!caught_up);
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn should_say_whether_a_restart_can_mend_each_error_when_asked() {
        // given: every variant, and every inner case that is judged differently
        use crate::config::{ConfigError, ConfigErrorKind, ConfigErrors};
        use crate::operator::server::BindError;
        use mayfly_adapter_tart::ConfigError as Images;
        use mayfly_adapter_tart::verify::UnsafeLayout;
        use std::io::{Error, ErrorKind};
        let at = || std::path::PathBuf::from("/p");
        let io = |kind| Error::new(kind, "x");
        let read = |kind| {
            DaemonError::Config(LoadError::Read {
                path: at(),
                source: io(kind),
            })
        };
        let problem = |kind| ConfigError {
            field: "f".to_owned(),
            kind,
            problem: "p".to_owned(),
            fix: "f".to_owned(),
        };
        let invalid = |kinds: &[ConfigErrorKind]| {
            DaemonError::Config(LoadError::Invalid(ConfigErrors(
                kinds.iter().map(|k| problem(*k)).collect(),
            )))
        };
        let floor = |unread| DaemonError::Floor(FloorUnreadable { path: at(), unread });
        let cases = [
            (
                DaemonError::Moved {
                    config: at(),
                    installed: Box::default(),
                    configured: Box::default(),
                },
                false,
            ),
            (read(ErrorKind::NotFound), true),
            (read(ErrorKind::PermissionDenied), true),
            (read(ErrorKind::InvalidData), false),
            (read(ErrorKind::InvalidInput), false),
            (invalid(&[ConfigErrorKind::Unreadable]), true),
            (invalid(&[ConfigErrorKind::Invalid]), false),
            (
                invalid(&[ConfigErrorKind::Unreadable, ConfigErrorKind::Missing]),
                false,
            ),
            (
                DaemonError::Config(LoadError::Refused {
                    path: at(),
                    fault: crate::trusted_file::Fault::Writable {
                        mode: 0o666,
                        sudo: false,
                    },
                }),
                false,
            ),
            (
                DaemonError::StateDir(StateDirError::Io {
                    action: "open",
                    path: at(),
                    source: io(ErrorKind::Other),
                }),
                true,
            ),
            (
                DaemonError::StateDir(StateDirError::Locked {
                    lock_file: at(),
                    holder: None,
                }),
                false,
            ),
            (
                DaemonError::StateDir(StateDirError::NotADirectory { path: at() }),
                false,
            ),
            (
                DaemonError::StateDir(StateDirError::NotOwned {
                    path: at(),
                    owner: 1,
                    daemon: 2,
                }),
                false,
            ),
            (
                DaemonError::StateDir(StateDirError::BadMode {
                    path: at(),
                    mode: 0o777,
                    required: 0o700,
                }),
                false,
            ),
            (
                DaemonError::StateDir(StateDirError::LockFileNotRegular { path: at() }),
                false,
            ),
            (DaemonError::Places(UnsafeLayout::Unreadable(at())), true),
            (
                DaemonError::Places(UnsafeLayout::NotADirectory(at())),
                false,
            ),
            (DaemonError::Places(UnsafeLayout::Symlink(at())), false),
            (DaemonError::Places(UnsafeLayout::OwnedByOther(at())), false),
            (DaemonError::Places(UnsafeLayout::OpenToOthers(at())), false),
            (
                DaemonError::Places(UnsafeLayout::UnsafeAncestor(at())),
                false,
            ),
            (DaemonError::Identity(IdentityError::Invalid(at())), false),
            (
                DaemonError::Identity(IdentityError::MissingWithJournal(at())),
                true,
            ),
            (
                DaemonError::Identity(IdentityError::Io(at(), io(ErrorKind::Other))),
                true,
            ),
            (
                DaemonError::History(HistoryError::Io(at(), io(ErrorKind::Other))),
                true,
            ),
            (
                DaemonError::History(HistoryError::Refused {
                    why: "w".to_owned(),
                    way_out: "w".to_owned(),
                }),
                false,
            ),
            (
                DaemonError::Journal(OpenError::SchemaAboveBuild {
                    store: 9,
                    compat_floor: 9,
                    build: 1,
                }),
                false,
            ),
            (
                DaemonError::Journal(OpenError::Durability {
                    setting: "s",
                    found: "f".to_owned(),
                }),
                true,
            ),
            (
                DaemonError::Journal(OpenError::BackupUnread {
                    version: 6,
                    error: mayfly_control::journal::StorageError::new("io_error"),
                }),
                true,
            ),
            (
                DaemonError::Journal(OpenError::BackupNoSpace {
                    version: 6,
                    folder: at(),
                    needed: 2,
                    free: 1,
                }),
                true,
            ),
            (floor(true), true),
            (floor(false), false),
            (
                DaemonError::FloorMissing {
                    path: at(),
                    evidence: "VMs".to_owned(),
                    held: false,
                    before: None,
                },
                true,
            ),
            (
                DaemonError::Launchers(LaunchersError::Io {
                    path: at(),
                    source: io(ErrorKind::NotFound),
                }),
                true,
            ),
            (
                DaemonError::Launchers(LaunchersError::Changed {
                    platform: RunnerPlatform::LinuxArm64,
                    file: at(),
                }),
                false,
            ),
            (DaemonError::Images(Images::Repository), false),
            (DaemonError::Images(Images::Runner("x".to_owned())), false),
            (DaemonError::Images(Images::Deployment), false),
            (DaemonError::Images(Images::SignaturesUnsupported), false),
            (
                DaemonError::Images(Images::UnsafeLayout(UnsafeLayout::Unreadable(at()))),
                true,
            ),
            (
                DaemonError::Images(Images::UnsafeLayout(UnsafeLayout::OpenToOthers(at()))),
                false,
            ),
            (DaemonError::Start("x"), true),
            (DaemonError::Session("x".to_owned()), true),
            (DaemonError::SessionLost, true),
            (DaemonError::Metrics(io(ErrorKind::AddrInUse)), true),
            (
                DaemonError::Socket(BindError::Directory(UnsafeLayout::Unreadable(at()))),
                true,
            ),
            (
                DaemonError::Socket(BindError::FallbackDirectory(UnsafeLayout::Symlink(at()))),
                false,
            ),
            (DaemonError::Socket(BindError::Occupied(at())), false),
            (DaemonError::Socket(BindError::TooLong(at())), false),
            (
                DaemonError::LinkSocket(BindError::Io(io(ErrorKind::AddrInUse))),
                true,
            ),
            (DaemonError::LinkSocket(BindError::TooLong(at())), false),
        ];

        for (error, mends) in cases {
            // when
            let found = error.restart_can_mend();

            // then
            assert_eq!(found, mends, "{error:?}");
        }
    }
}
