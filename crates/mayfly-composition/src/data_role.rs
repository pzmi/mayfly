//! `mayflyd --role data`: the data plane alone, joined to a `mayflyd --role control` of the same
//! host by the link socket (plan §3.3, LNK-01, ADR 0094).
//!
//! It reads the same configuration, takes the data-plane lock
//! ([`StateDirLock::acquire_data`]), and holds what the data plane holds under `--role all`: the
//! executor and its ledger, rebuilt from observation, the epoch floor in `TART_HOME`, the
//! registry of image bases, the shims. It opens no journal, reads no secret of the
//! configuration, serves no operator socket and generates no host id: it waits for the one the
//! control plane wrote.
//!
//! **Nothing in `TART_HOME` before a control plane answers.** Only then does it build the data
//! plane, whose start-up recovers the image bases and lists the provider, and only after that does
//! it say hello, so both are done before a directive can come. What answers on the socket is a
//! `--role control` holding `mayflyd.lock`, so no `--role all` runs beside it, not even one of an
//! older build, which knows nothing of the data-plane lock and may be customising a base this
//! recovery would retire. Pinned by
//! `tests/daemon.rs::roles::should_leave_tart_alone_until_a_control_plane_answers_when_the_data_plane_starts`.
//! A start-up longer than the control plane waits for a hello
//! ([`crate::link_socket::HELLO_DEADLINE`]) costs one more connection.
//!
//! **A floor with no successor ends it** at its start, as `--role all` ends (`epoch_exhausted`):
//! the file is this plane's, and a control plane only passes its hello over. Pinned by
//! `tests/daemon.rs::roles::should_end_the_data_plane_when_no_epoch_is_above_its_own_floor`.
//!
//! **It outlives its sessions.** It connects, says hello, enters the session (its floor raised
//! first) and serves it until the link ends; then it connects again, its ledger kept, with a
//! backoff ([`RECONNECT_FIRST`] doubling to [`RECONNECT_MAX`]) that starts afresh once a session
//! lasted. A control plane that is not there, or restarts, is only waited for. A refused
//! handshake, a floor that cannot be written or a lock held elsewhere ends it.
//!
//! **Before it connects again** it finishes the effects in flight, as the executor does whenever
//! a session ends: a control plane restarted during a long image pull waits for that pull.
//!
//! **Stop.** SIGTERM or the first Ctrl-C ends the session as a lost link does: effects in flight
//! finish and are reported, for at most [`SHUTDOWN_DEADLINE`]. VMs keep running under their shims
//! (ADR 0037), and nothing is retired: that is the control plane's to decide.

use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mayfly_adapter_link::DataPlaneLink;
use mayfly_adapter_link::uds::UdsWire;
use mayfly_control::recovery::StartupError;
use mayfly_control_domain::Rejection as _;
use mayfly_control_domain::operations::hostrun::HostRunRejection;
use mayfly_data::{
    EnterError, Executor, FloorStore, GuestTransport, HostProbe, ImageStore, ObservationIds,
    ProcessClock, SessionClock, SessionEnd, VmProvider,
};
use mayfly_domain::{Epoch, HostId, Millis};
use mayfly_protocol::{DirectiveSource, HandshakeInitiator, LinkError, ObservationSink, SUPPORTED};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::daemon::{
    DaemonError, DataPlaneParts, Exec, NotedFloor, Options, Records, SHUTDOWN_DEADLINE,
    SharedLaunches, data_plane, note_places, prepared, shipped_launchers,
};
use crate::identity::known_host_id;
use crate::operator::server::Operators;
use crate::state_dir::StateDirLock;
use crate::supervise::{Cuttable, SessionCut, ShutdownSignal, Stops};
use crate::{link_socket, paths};

/// The first wait before another try: for the host id, and for the control plane's socket.
pub const RECONNECT_FIRST: Duration = Duration::from_millis(100);

/// The longest wait between two tries, and how long a session must have lasted for the next wait
/// to be the first again.
pub const RECONNECT_MAX: Duration = Duration::from_secs(5);

/// How often the data plane's JIT store drops the configs whose launch's deadline passed.
const LAUNCH_EXPIRY_EVERY: Millis = Millis::new(30_000);

/// The ready report of a data plane: one per session it enters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataReady {
    /// The host.
    pub host: HostId,
    /// The session's epoch.
    pub epoch: Epoch,
}

impl std::fmt::Display for DataReady {
    /// The line `mayflyd data plane ready host=<id> epoch=<n>`. Its promise: this data plane
    /// entered the session of that epoch, its floor is on disk, and it serves the session's
    /// directives from now on. It says nothing of the control plane's recovery, whose own line
    /// does ([`crate::daemon::Ready`]). Pinned by
    /// `tests/daemon.rs::roles::should_run_the_control_plane_again_when_the_data_plane_alone_is_killed`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "mayflyd data plane ready host={} epoch={}",
            self.host,
            self.epoch.get()
        )
    }
}

/// A wait that doubles from [`RECONNECT_FIRST`] to [`RECONNECT_MAX`]: between two tries of the
/// data plane, and between two runs of a split control plane.
#[derive(Debug)]
pub(crate) struct Pace(Duration);

impl Pace {
    pub(crate) const fn new() -> Self {
        Self(RECONNECT_FIRST)
    }

    /// Waits; `false` when `stop` came first.
    pub(crate) async fn wait(&mut self, stop: impl Future<Output = ()>) -> bool {
        let wait = self.0;
        self.0 = (wait * 2).min(RECONNECT_MAX);
        tokio::select! {
            () = stop => false,
            () = tokio::time::sleep(wait) => true,
        }
    }

    /// The next wait is the first again when the session just ended had `lasted`.
    pub(crate) fn after(&mut self, lasted: Duration) {
        if lasted >= RECONNECT_MAX {
            *self = Self::new();
        }
    }
}

/// Runs the data plane until either of `stops`, reporting each session it enters to `ready`.
///
/// # Errors
/// [`DaemonError`]; a stop is `Ok`.
pub async fn run(
    options: Options,
    stops: Stops,
    ready: &(dyn Fn(&DataReady) + Sync),
) -> Result<(), DaemonError> {
    let stop = crate::supervise::Shutdown::new();
    let either = {
        let stop = stop.clone();
        async move {
            let (mut force, mut graceful) = (stops.force.signal(), stops.graceful.signal());
            tokio::select! {
                () = force.cancelled() => {}
                () = graceful.cancelled() => {}
            }
            stop.cancel();
            std::future::pending::<Infallible>().await
        }
    };
    tokio::select! {
        ended = sessions(options, stop.signal(), ready) => ended,
        never = either => match never {},
    }
}

async fn sessions(
    options: Options,
    mut stop: ShutdownSignal,
    ready: &(dyn Fn(&DataReady) + Sync),
) -> Result<(), DaemonError> {
    let loaded = prepared(&options)?;
    let launchers = shipped_launchers(&loaded, &options)?;
    let state_dir = &loaded.places.state_dir;
    let _owner = StateDirLock::acquire_data(state_dir).map_err(DaemonError::StateDir)?;
    let mut pace = Pace::new();
    let host = loop {
        if let Some(host) = known_host_id(state_dir).map_err(DaemonError::Identity)? {
            break host;
        }
        if !pace.wait(stop.cancelled()).await {
            return Ok(());
        }
    };
    let socket = paths::link_socket(&loaded.places);
    let mut pace = Pace::new();
    let Some(first) = connected(&socket, &mut pace, &mut stop).await else {
        return Ok(());
    };
    // before anything is made in the home, and before its id is read
    let records = Records::of(&options, &loaded, &host)?;
    note_places(&records).await?;
    let DataPlaneParts {
        mut exec,
        floor,
        settling: _settling,
        ..
    } = data_plane(&loaded, &options, launchers, &host).await?;
    let stored = floor.stored().map_err(DaemonError::Floor)?;
    if stored.is_some_and(|floor| floor.next().is_none()) {
        // no session can ever be entered: ended here, by the process whose file it is, with the
        // code `--role all`'s run refuses with, since the control plane only passes the hello over
        return Err(DaemonError::Startup(StartupError::Refused(
            HostRunRejection::EpochExhausted.code(),
        )));
    }
    let floor = NotedFloor::refusing(floor, records);
    let (clock, launches) = (exec.ports().clock, exec.ports().guest.secrets().clone());
    let (entered, at) = watch::channel(exec.session_clock());
    let mut wire = Some(first);
    let served = async {
        loop {
            // asked before the control plane is: a run is recorded and an epoch minted for every
            // hello, and a disk that is away would have both at every retry
            if floor.records().note().await.is_err() {
                wire = None;
                if !pace.wait(stop.cancelled()).await {
                    return Ok(());
                }
                continue;
            }
            match floor.file.check().await {
                // a file that returns with a higher floor is reported as it reads, or every
                // welcome below it would be refused until a restart
                Ok(stored) => stored.into_iter().for_each(|floor| exec.raise_floor(floor)),
                Err(_) => {
                    wire = None;
                    if !pace.wait(stop.cancelled()).await {
                        return Ok(());
                    }
                    continue;
                }
            }
            let next = match wire.take() {
                Some(wire) => Some(wire),
                None => connected(&socket, &mut pace, &mut stop).await,
            };
            let Some(wire) = next else {
                return Ok(());
            };
            let mut link = DataPlaneLink::new(wire, SUPPORTED.to_vec())
                .with_launch_configs(Arc::new(launches.clone()));
            let welcomed = tokio::select! {
                () = stop.cancelled() => return Ok(()),
                welcomed = enter(&mut exec, &mut link, &floor, &entered) => welcomed,
            };
            let started = Instant::now();
            match welcomed {
                Ok(epoch) => {
                    ready(&DataReady {
                        host: host.clone(),
                        epoch,
                    });
                    if !session(&mut exec, link, &mut stop, floor.file.ahead(), epoch).await? {
                        return Ok(());
                    }
                    tracing::warn!("control_plane_session_ended");
                }
                // the floor file could not be raised: it warned why, once, and the next session
                // is tried, so a disk that is back needs no restart
                Err(EnterError::Floor(_)) => {}
                Err(EnterError::Link(LinkError::Closed | LinkError::Transport(_))) => {
                    tracing::warn!("control_plane_did_not_welcome");
                }
                Err(error) => return Err(DaemonError::Session(format!("{error:?}"))),
            }
            pace.after(started.elapsed());
            if !pace.wait(stop.cancelled()).await {
                return Ok(());
            }
        }
    };
    with_expiry(clock, || *at.borrow(), &launches, served).await
}

/// Enters the session `link` opens and gives its clock to the expiry of the configs, which reads
/// `clock`. A session not entered leaves the clock as it was. Pinned by
/// `tests::should_give_the_expiry_the_sessions_clock_when_a_session_is_entered`.
async fn enter<V, I, G, H, C, D, L: HandshakeInitiator, F: FloorStore>(
    exec: &mut Executor<V, I, G, H, C, D>,
    link: &mut L,
    floor: &F,
    clock: &watch::Sender<SessionClock>,
) -> Result<Epoch, EnterError>
where
    V: VmProvider,
    I: ImageStore,
    G: GuestTransport,
    H: HostProbe,
    C: ProcessClock,
    D: ObservationIds,
{
    let epoch = exec.enter(link, floor).await?;
    clock.send_replace(exec.session_clock());
    Ok(epoch)
}

/// The next connection to a control plane, waited for with `pace`; `None` once `stop` came.
async fn connected(socket: &Path, pace: &mut Pace, stop: &mut ShutdownSignal) -> Option<UdsWire> {
    let mut absent = false;
    while !stop.is_cancelled() {
        match link_socket::connect(socket, Operators::this_user()).await {
            Ok(wire) => return Some(wire),
            Err(error) => {
                // once per absence: the control plane may be down for long
                if !std::mem::replace(&mut absent, true) {
                    tracing::warn!(kind = %error.kind(), "control_plane_not_connected");
                }
                if !pace.wait(stop.cancelled()).await {
                    return None;
                }
            }
        }
    }
    None
}

/// Runs `served` beside the expiry of the configs held, for as long as `served` runs: between two
/// sessions too, by the clock of the last one entered. Pinned by
/// `tests::should_drop_a_config_when_its_deadline_passes_after_its_session_ended`.
async fn with_expiry<C: ProcessClock, T>(
    clock: C,
    at: impl Fn() -> SessionClock,
    launches: &SharedLaunches,
    served: impl Future<Output = T>,
) -> T {
    tokio::select! {
        biased;
        ended = served => ended,
        never = expire_launches(clock, at, launches) => match never {},
    }
}

/// Serves the session of `epoch` over `directives` until the link ends, or until an older Tart
/// folder turns out to hold a higher floor (`ahead`, [`Homes::ahead`]): a later session acted
/// there, so the link is ended and the next session is entered above that floor, in which a
/// journal behind it is safe mode (`formal/recovery.qnt`'s `homeAheadEndsSession`). Both roles
/// with a data plane serve through here. Pinned by
/// `tests/daemon.rs::should_end_the_session_when_a_former_folder_comes_back_ahead_of_it`.
///
/// [`Homes::ahead`]: mayfly_adapter_tart::Homes::ahead
pub(crate) async fn serve_below<S: DirectiveSource, O: ObservationSink>(
    exec: &mut Exec,
    directives: S,
    observations: &O,
    mut ahead: watch::Receiver<u64>,
    epoch: Epoch,
) -> SessionEnd {
    let end = SessionCut::default();
    let mut source = Cuttable::new(directives, end.clone());
    let watching = async {
        if ahead.wait_for(|seen| *seen > epoch.get()).await.is_ok() {
            tracing::warn!("older_tart_folder_ahead");
            end.cut();
        }
        std::future::pending::<Infallible>().await
    };
    let served = tokio::select! {
        served = exec.serve(&mut source, observations) => served,
        never = watching => match never {},
    };
    let seen = *ahead.borrow();
    exec.raise_floor(Epoch::new(seen));
    served
}

/// Serves the session `link` opened until it ends (`true`) or the stop did (`false`).
async fn session(
    exec: &mut Exec,
    link: DataPlaneLink<UdsWire>,
    stop: &mut ShutdownSignal,
    ahead: watch::Receiver<u64>,
    epoch: Epoch,
) -> Result<bool, DaemonError> {
    let (directives, observations) = link
        .split()
        .map_err(|e| DaemonError::Session(e.to_string()))?;
    let cut = SessionCut::default();
    let source = Cuttable::new(directives, cut.clone());
    let stopping = async {
        stop.cancelled().await;
        cut.cut();
        tokio::time::sleep(SHUTDOWN_DEADLINE).await;
    };
    tokio::select! {
        _ = serve_below(exec, source, &observations, ahead, epoch) => {}
        () = stopping => tracing::error!("shutdown_deadline_passed"),
    }
    Ok(!stop.is_cancelled())
}

/// Drops the JIT configs no launch took once their directive's deadline passed (ADR 0082), every
/// [`LAUNCH_EXPIRY_EVERY`], in either role that has a data plane. The deadlines are the control
/// plane's, so they are read on its clock as the handshake of the session `at` names gave it,
/// which is how the executor reads them. Never returns: its caller drops it. Pinned by
/// `tests::should_drop_a_config_by_the_control_planes_clock_when_the_two_clocks_differ`.
pub(crate) async fn expire_launches<C: ProcessClock>(
    clock: C,
    at: impl Fn() -> SessionClock,
    launches: &SharedLaunches,
) -> Infallible {
    loop {
        let next = clock
            .monotonic()
            .get()
            .saturating_add(LAUNCH_EXPIRY_EVERY.get());
        clock.sleep_until(Millis::new(next)).await;
        launches.0.expire(at().now(&clock));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use mayfly_data::{
        Capacity, Config, Diagnostics, GuestAnswer, HostFacts, HostReading, ImageListing,
        LaunchAnswer, LaunchBinding, Ports, RunnerStatus,
    };
    use mayfly_data_domain::Sizing;
    use mayfly_domain::{
        AttemptId, Generation, OwnedVmName, PoolName, ProviderInstanceId, Sample as _, Secret,
        SecretHandleId, Slot,
    };
    use mayfly_protocol::{CURRENT, GuestFacts, GuestOs, Mode, SecretHandle, Welcome};
    use mayfly_testkit_data::{
        FakeClock, FakeGuest, FakeHostProbe, FakeImageStore, FakeVmProvider, GuestScript,
        MemoryFloor, SequentialIds, StaticWelcome,
    };

    use super::*;

    /// Puts a config in `launches` behind handle `n`, dropped at `deadline`.
    fn hold(launches: &SharedLaunches, n: u128, deadline: u64) {
        let binding = LaunchBinding {
            vm_name: OwnedVmName::new(
                PoolName::sample(),
                HostId::sample(),
                Slot::new(1),
                Generation::FIRST,
                AttemptId::sample(),
            ),
            instance_id: ProviderInstanceId::new("0a:00:00:00:00:01").expect("an instance id"),
            deadline: Millis::new(deadline),
        };
        let handle = SecretHandle {
            handle_id: SecretHandleId::from_u128(n),
        };
        launches
            .0
            .put(handle, binding, Secret::new("cfg".to_owned()))
            .expect("held");
    }

    #[test]
    fn should_drop_a_config_by_the_control_planes_clock_when_the_two_clocks_differ() {
        // given: this host's clocks at 1 s, the control plane's 100 s ahead, and two configs
        // whose deadlines this host's clocks do not reach by the first expiry
        let clock = FakeClock::new(Millis::new(1_000));
        let at = SessionClock::of(Some(Millis::new(101_000)), clock.monotonic());
        let launches = SharedLaunches::default();
        hold(&launches, 1, 120_000);
        hold(&launches, 2, 200_000);

        // when: one expiry period passes
        let period = async {
            clock.advance(LAUNCH_EXPIRY_EVERY);
            // the expiry is polled first each time round: once to wake and expire
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
        };
        mayfly_testkit::block_on(async {
            tokio::select! {
                biased;
                never = expire_launches(clock.clone(), || at, &launches) => match never {},
                () = period => {}
            }
        });

        // then
        assert_eq!(launches.0.len(), 1, "the one whose deadline passed is gone");
        launches.0.expire(Millis::new(199_999));
        assert_eq!(launches.0.len(), 1, "and the one held is the later one");
    }

    #[test]
    fn should_drop_a_config_when_its_deadline_passes_after_its_session_ended() {
        // given: a config held when its session ended, its deadline 10 s away
        let clock = FakeClock::new(Millis::new(1_000));
        let at = SessionClock::of(Some(Millis::new(101_000)), clock.monotonic());
        let launches = SharedLaunches::default();
        hold(&launches, 1, 111_000);

        // when: no session is served for one expiry period
        let between_sessions = async {
            tokio::task::yield_now().await;
            clock.advance(LAUNCH_EXPIRY_EVERY);
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
        };
        mayfly_testkit::block_on(with_expiry(
            clock.clone(),
            || at,
            &launches,
            between_sessions,
        ));

        // then
        assert!(launches.0.is_empty());
    }

    /// An executor over fakes and `clock`, not yet in a session.
    async fn executor(
        clock: &FakeClock,
    ) -> Executor<FakeVmProvider, FakeImageStore, FakeGuest, FakeHostProbe, FakeClock, SequentialIds>
    {
        let reading = HostReading {
            totals: Capacity::default(),
            reserve: Capacity::default(),
            foreign: Capacity::default(),
            foreign_unsized: BTreeSet::new(),
            disk_low_water: false,
            memory_pressure: false,
            hypervisor_limit: false,
        };
        let facts = HostFacts {
            disk_free_bytes: 0,
            disk_low_water: false,
            woke: false,
            tart_version: "2.0.0".to_owned(),
            external_guests: 0,
        };
        let guest = GuestScript {
            verify: Ok(GuestAnswer::Verified(GuestFacts {
                os: GuestOs::Linux,
                uptime: Millis::new(5),
            })),
            launch: Ok(LaunchAnswer::Delivered),
            status: Ok(RunnerStatus::NotLaunched),
            export: Ok(Diagnostics::Exported {
                bytes: 0,
                sha256: [0; 32],
            }),
        };
        let config = Config {
            host_id: HostId::sample(),
            sizing: Sizing {
                image_disk_bytes: Some(1),
                base_disk_bytes: Some(1),
                clone_disk_bytes: Some(1),
                vm_memory_bytes: 1,
            },
            concurrency: 1,
            observe_every: Millis::new(10_000),
            listing_timeout: Millis::new(5_000),
            status_every: Millis::new(3_000),
            boot_id: "boot".to_owned(),
            dp_version: "0.1.0".to_owned(),
        };
        let ports = Ports {
            provider: FakeVmProvider::new(Some(GuestOs::Linux), Some(1)),
            images: FakeImageStore::new(ImageListing::default()),
            guest: FakeGuest::new(guest),
            host: FakeHostProbe::new(reading, facts),
            clock: clock.clone(),
            ids: SequentialIds::default(),
        };
        Executor::start(config, ports, Epoch::new(0))
            .await
            .expect("started")
    }

    #[test]
    fn should_give_the_expiry_the_sessions_clock_when_a_session_is_entered() {
        // given: no session yet, and a control plane whose clock is 100 s ahead
        let clock = FakeClock::new(Millis::new(1_000));
        let ahead = Millis::new(101_000);
        let mut link = StaticWelcome::new(Ok(Welcome {
            epoch: Epoch::new(5),
            mode: Mode::Normal,
            accepted_version: CURRENT,
            cp_clock: Some(ahead),
        }));

        // when
        let (before, welcomed, after) = mayfly_testkit::block_on(async {
            let mut exec = executor(&clock).await;
            let (entered, at) = watch::channel(exec.session_clock());
            let before = at.borrow().now(&clock);
            let floor = MemoryFloor::new(Epoch::new(0));
            let welcomed = enter(&mut exec, &mut link, &floor, &entered).await;
            let after = at.borrow().now(&clock);
            (before, welcomed, after)
        });

        // then
        assert_eq!(before, Millis::new(1_000));
        assert_eq!(welcomed, Ok(Epoch::new(5)));
        assert_eq!(after, ahead);
    }

    #[test]
    fn should_double_the_wait_to_its_most_and_start_afresh_when_a_session_lasted() {
        // given
        let stop = crate::supervise::Shutdown::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .expect("a runtime");

        // when: eight waits, a short session, a wait, a session that lasted, a wait
        let waits = runtime.block_on(async {
            let mut signal = stop.signal();
            let mut pace = Pace::new();
            let mut waits = Vec::new();
            for n in 0..10 {
                match n {
                    8 => pace.after(Duration::from_secs(1)),
                    9 => pace.after(RECONNECT_MAX),
                    _ => {}
                }
                let began = Instant::now();
                assert!(pace.wait(signal.cancelled()).await);
                waits.push(began.elapsed().as_millis());
            }
            waits
        });

        // then
        assert_eq!(
            waits,
            [100, 200, 400, 800, 1_600, 3_200, 5_000, 5_000, 5_000, 100]
        );
    }
}
