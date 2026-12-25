//! When a durable consumer's loop looks at its marked streams (`doc/event-store.md` §5.1): the
//! one waking rule of every consumer of the daemon.
//!
//! A consumer is woken by a kick (a commit moved a stream) or because it is **due**: the
//! earliest instant at which a stream already marked can be claimed, which the ledger tells from
//! the leases and the backoffs it holds (`DeliveryWorker::due_in`), at most [`COARSE`] after the
//! last catch-up. Without the due wake a stream that a killed worker still leases waited for the
//! coarse catch-up: the kick that came while the lease lived found nothing to claim and was used
//! up, and no kick says that a lease ended (E2E-02's finding 5: recovery stalled about a minute
//! after a SIGKILL). The due instant is read from the store, never from who died, so it is as
//! sound with several holders as with one, and the claim still decides.
//!
//! **No poll and no spin.** Nothing is read while nothing is due: the ledger is asked once after
//! each turn and the loop sleeps until the answer. A due instant already past waits
//! [`TIMER_FLOOR`], and a turn or a question the store failed doubles that wait, up to
//! [`COARSE`]. Pinned by `tests::should_ask_the_store_a_bounded_number_of_times_when_another_holder_keeps_its_lease`
//! and `tests::should_back_off_to_the_coarse_timer_when_the_store_keeps_failing`.

use std::pin::pin;
use std::time::Duration;

use mayfly_control::delivery::{Consumer, DeliveryLedger, DeliveryTimer, DeliveryWorker, Kicks};
use mayfly_control::journal::Journal;
use mayfly_control::store::Rng;
use mayfly_protocol::Mode;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::daemon::{COARSE, TIMER_FLOOR, until_caught_up};
use crate::supervise::ShutdownSignal;

/// The longest a cancelled [`Consuming::run`] waits for the event in hand: well inside
/// [`crate::daemon::SHUTDOWN_DEADLINE`], and far above what a consumer that only journals takes.
const STOP_WITHIN: Duration = Duration::from_secs(5);

/// Runs `turns`, a loop over one or more workers that returns by itself between two turns once
/// `cancel` fires. Then `stop` ([`DeliveryWorker::stop`] on each): a turn under way ends after
/// the event in hand, however much is left to read. An event still in hand after
/// [`STOP_WITHIN`] is ended by `cut` ([`DeliveryWorker::cut`] on each). Either way its stream is
/// released. A store that does not take the release is waited for [`STOP_WITHIN`] more and no
/// longer: that stream's lease then runs out, as after a kill. Pinned by
/// `tests::should_release_every_workers_stream_when_one_of_their_events_never_ends` and
/// `tests::should_end_in_bounded_time_when_the_release_after_a_cut_hangs`.
///
/// Every loop that delivers ends through this: [`Consuming::run`] and [`host_side`], which are
/// the only drivers of a [`DeliveryWorker`] in this crate. Nothing checks that mechanically.
pub async fn until_stopped(
    mut cancel: ShutdownSignal,
    stop: impl FnOnce(),
    cut: impl FnOnce(),
    turns: impl Future<Output = ()>,
) {
    let mut turns = pin!(turns);
    tokio::select! {
        biased;
        () = cancel.cancelled() => {}
        () = &mut turns => return,
    }
    stop();
    if tokio::time::timeout(STOP_WITHIN, &mut turns).await.is_err() {
        cut();
        if tokio::time::timeout(STOP_WITHIN, &mut turns).await.is_err() {
            tracing::warn!("consumer_release_timed_out");
        }
    }
}

/// One durable consumer with the worker that delivers to it and its kicks.
pub struct Durable<'a, J, L, R, T, C> {
    pub worker: &'a DeliveryWorker<J, L, R, T>,
    pub consumer: &'a C,
    pub kicks: &'a Kicks,
}

impl<J, L, R, T, C> Clone for Durable<'_, J, L, R, T, C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<J, L, R, T, C> Copy for Durable<'_, J, L, R, T, C> {}

impl<J, L, R, T, C> std::fmt::Debug for Durable<'_, J, L, R, T, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Durable").finish_non_exhaustive()
    }
}

/// The consumers [`host_side`] runs, in the order it gives them their turns.
#[derive(Debug)]
pub struct HostSide<'a, J, L, R, T, S, D, P> {
    pub saga: Durable<'a, J, L, R, T, S>,
    pub relay: Durable<'a, J, L, R, T, D>,
    pub placement: Durable<'a, J, L, R, T, P>,
}

/// What the host side's consumers wait for.
#[derive(Debug)]
pub struct Gates {
    /// The mode recovery completed in, once it has.
    pub recovered: watch::Receiver<Option<Mode>>,
    /// Recovery waits for the image listing, and the saga and the directive relay clean up.
    pub cleaning: watch::Receiver<bool>,
    /// The base names a held clone needs are known.
    pub placed: watch::Receiver<bool>,
    /// Why the session's floor is not noted, while it is not: the relays refuse what makes or
    /// runs a VM until it is.
    pub unnoted: watch::Receiver<Option<String>>,
}

/// The saga, the directive relay and the placement relay, one consumer at a time, until
/// `cancel`; no stream of theirs stays leased, a turn under way or not ([`until_stopped`]).
///
/// While recovery waits for the image listing only the saga and the directive relay run
/// (`cleaned_up` once they have caught up). After recovery all three catch up, then
/// `terms_applied` passes, then `ready` is called; neither is called for a catch-up that a stop
/// ended. Pinned by `tests::should_not_say_ready_when_the_first_catch_up_was_stopped` and
/// `tests::should_not_say_cleaned_up_when_the_cleanup_catch_up_was_stopped`.
pub async fn host_side<J, L, R, T, S, D, P, F>(
    mut cancel: ShutdownSignal,
    consumers: HostSide<'_, J, L, R, T, S, D, P>,
    gates: Gates,
    cleaned_up: impl FnOnce(),
    terms_applied: impl Fn() -> F,
    ready: impl FnOnce(Mode),
) where
    J: Journal,
    L: DeliveryLedger,
    R: Rng,
    T: DeliveryTimer,
    S: Consumer,
    D: Consumer,
    P: Consumer,
    F: Future<Output = bool>,
{
    let HostSide {
        saga,
        relay,
        placement,
    } = consumers;
    let stopped = cancel.clone();
    let Gates {
        mut recovered,
        mut cleaning,
        mut placed,
        unnoted: mut noted,
    } = gates;
    let turns = async move {
        let cleans = tokio::select! {
            () = cancel.cancelled() => return,
            // `Ok` only: a run whose recovery failed drops the sender, and an `Err` here must
            // not read as recovered (no ready, no consumer); the run's cancel ends this loop.
            Ok(_) = recovered.wait_for(Option::is_some) => false,
            Ok(_) = cleaning.wait_for(|c| *c) => true,
        };
        // recovery waits for the image listing alone: the saga and the directive relay
        // clean up until it completes. Nothing else is consumed, and the sink holds what starts a VM
        if cleans {
            let cleanup = || async {
                let saga_ok = saga.worker.catch_up(saga.consumer).await.is_ok();
                let relay_ok = relay.worker.catch_up(relay.consumer).await.is_ok();
                saga_ok && relay_ok
            };
            if !until_caught_up(cleanup, tokio::time::sleep, &mut cancel).await
                // a stopped worker's catch-up ends early and caught up nothing
                || cancel.is_cancelled()
            {
                return;
            }
            // one task with the loop that completes recovery, so this cannot set it late
            if recovered.borrow().is_none() {
                cleaned_up();
            }
            let mut sagas = Consuming::new(saga.worker, saga.consumer, saga.kicks).await;
            let mut relays = Consuming::new(relay.worker, relay.consumer, relay.kicks).await;
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    Ok(_) = recovered.wait_for(Option::is_some) => break,
                    wake = sagas.woken() => sagas.turn(wake).await,
                    wake = relays.woken() => relays.turn(wake).await,
                }
            }
        }
        // before the relay's first turn after recovery: without the base names a held
        // clone would be refused and back off again
        tokio::select! {
            () = cancel.cancelled() => return,
            Ok(_) = placed.wait_for(|placed| *placed) => {}
        }
        // a directive held while recovery was incomplete, by this process or the one
        // before, was released with a backoff of up to a minute. Pinned by
        // `tests/daemon.rs::should_hold_a_retried_clone_when_a_later_run_only_cleans_up`,
        // `should_send_a_held_clone_at_once_when_mayflyd_restarted_before_the_images_were_listed`
        // and `should_send_a_held_clone_at_once_when_the_process_that_held_it_is_gone`.
        // A materialisation held for an unnoted floor is backed off the same way.
        //
        // read before the turns below: a floor noted after it still wakes the loop, which
        // sends what those turns were refused
        let mut unnoted = noted.borrow().is_some();
        if relay.worker.expedite(relay.consumer).await.is_err() {
            tracing::warn!(consumer = D::NAME, "consumer_backoff_kept");
        }
        if placement.worker.expedite(placement.consumer).await.is_err() {
            tracing::warn!(consumer = P::NAME, "consumer_backoff_kept");
        }
        let catch_up = || async {
            let saga_ok = saga.worker.catch_up(saga.consumer).await.is_ok();
            if !saga_ok {
                tracing::warn!(consumer = S::NAME, "consumer_catch_up_failed");
            }
            let relay_ok = relay.worker.catch_up(relay.consumer).await.is_ok();
            if !relay_ok {
                tracing::warn!(consumer = D::NAME, "consumer_catch_up_failed");
            }
            let placement_ok = placement.worker.catch_up(placement.consumer).await.is_ok();
            if !placement_ok {
                tracing::warn!(consumer = P::NAME, "consumer_catch_up_failed");
            }
            saga_ok && relay_ok && placement_ok
        };
        // the ready line's promise: the host side's consumers caught up once and, after
        // them, one terms pass (P4) over the recovered journal (the GitHub side's
        // consumers are not waited for)
        let first = {
            let (catch_up, terms_applied) = (&catch_up, &terms_applied);
            move || async move {
                let caught_up = catch_up().await;
                let applied = terms_applied().await;
                caught_up && applied
            }
        };
        if !until_caught_up(first, tokio::time::sleep, &mut cancel).await || cancel.is_cancelled() {
            return;
        }
        let mode = (*recovered.borrow()).unwrap_or(Mode::Safe);
        ready(mode);
        let mut sagas = Consuming::new(saga.worker, saga.consumer, saga.kicks).await;
        let mut relays = Consuming::new(relay.worker, relay.consumer, relay.kicks).await;
        let mut placements =
            Consuming::new(placement.worker, placement.consumer, placement.kicks).await;
        loop {
            // one consumer at a time, the saga first
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                wake = sagas.woken() => sagas.turn(wake).await,
                wake = relays.woken() => relays.turn(wake).await,
                wake = placements.woken() => placements.turn(wake).await,
                Ok(_) = noted.wait_for(Option::is_none), if unnoted => {
                    unnoted = false;
                    // as after recovery: what was held is not left to its backoff
                    if relay.worker.expedite(relay.consumer).await.is_err() {
                        tracing::warn!(consumer = D::NAME, "consumer_backoff_kept");
                    }
                    if placement.worker.expedite(placement.consumer).await.is_err() {
                        tracing::warn!(consumer = P::NAME, "consumer_backoff_kept");
                    }
                    relays.turn(Wake::Due).await;
                    placements.turn(Wake::Due).await;
                }
            }
        }
    };
    let workers = (saga.worker, relay.worker, placement.worker);
    until_stopped(
        stopped,
        move || {
            workers.0.stop();
            workers.1.stop();
            workers.2.stop();
        },
        move || {
            workers.0.cut();
            workers.1.cut();
            workers.2.cut();
        },
        turns,
    )
    .await;
}

/// Why a consumer's loop woke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// A commit kicked one of its streams.
    Kicked,
    /// A marked stream can be claimed, or the coarse catch-up is due.
    Due,
}

/// A consumer, its worker and its kicks, with when to look next without a kick.
pub struct Consuming<'a, J, L, R, T, C> {
    worker: &'a DeliveryWorker<J, L, R, T>,
    consumer: &'a C,
    kicks: &'a Kicks,
    /// The coarse catch-up: [`COARSE`] after the last due turn.
    coarse: Instant,
    /// When to look without a kick, never after `coarse`.
    look: Instant,
    /// Turns in a row the store failed (the turn or the question after it).
    failed: u32,
}

impl<J, L, R, T, C> std::fmt::Debug for Consuming<'_, J, L, R, T, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Consuming")
            .field("look", &self.look)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl<'a, J, L, R, T, C> Consuming<'a, J, L, R, T, C>
where
    J: Journal,
    L: DeliveryLedger,
    R: Rng,
    T: DeliveryTimer,
    C: Consumer,
{
    /// `consumer`, just caught up (or about to be, by a first [`Wake::Due`] turn).
    pub async fn new(
        worker: &'a DeliveryWorker<J, L, R, T>,
        consumer: &'a C,
        kicks: &'a Kicks,
    ) -> Self {
        let coarse = Instant::now() + COARSE;
        let mut consuming = Self {
            worker,
            consumer,
            kicks,
            coarse,
            look: coarse,
            failed: 0,
        };
        consuming.look_next(true).await;
        consuming
    }

    /// Waits until there is a reason to take a [`Consuming::turn`]. Cancel safe.
    pub async fn woken(&self) -> Wake {
        tokio::select! {
            biased;
            () = self.kicks.wait() => Wake::Kicked,
            () = tokio::time::sleep_until(self.look) => Wake::Due,
        }
    }

    /// Catches up, then takes a turn at each wake until `cancel`, ending as [`until_stopped`]
    /// ends its turns: no stream is left leased, so the next run takes each up at once and not
    /// when its lease ends. Pinned by
    /// `tests::should_leave_no_lease_when_cancelled_during_a_catch_up` and
    /// `tests::should_leave_no_lease_when_the_event_in_hand_never_ends`.
    pub async fn run(mut self, mut cancel: ShutdownSignal) {
        let worker = self.worker;
        let stopped = cancel.clone();
        let turns = async {
            let mut wake = Wake::Due;
            loop {
                self.turn(wake).await;
                wake = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    wake = self.woken() => wake,
                };
            }
        };
        until_stopped(stopped, || worker.stop(), || worker.cut(), turns).await;
    }

    /// Drains the kicked streams, or catches every marked stream up, then settles when to look
    /// next. A failure is reported and retried.
    pub async fn turn(&mut self, wake: Wake) {
        let ok = match wake {
            Wake::Kicked => {
                let drained = self.worker.drain_kicked(self.consumer, self.kicks).await;
                if drained.is_err() {
                    tracing::warn!(consumer = C::NAME, "consumer_drain_failed");
                }
                drained.is_ok()
            }
            Wake::Due => {
                let caught_up = self.worker.catch_up(self.consumer).await;
                if caught_up.is_err() {
                    tracing::warn!(consumer = C::NAME, "consumer_catch_up_failed");
                }
                self.coarse = Instant::now() + COARSE;
                caught_up.is_ok()
            }
        };
        self.look_next(ok).await;
    }

    async fn look_next(&mut self, ok: bool) {
        let due = self.worker.due_in::<C>().await;
        self.failed = if ok && due.is_ok() {
            0
        } else {
            self.failed.saturating_add(1)
        };
        let least = TIMER_FLOOR.saturating_mul(2_u32.saturating_pow(self.failed));
        let wait = match due {
            Ok(None) => COARSE,
            Ok(Some(due)) => Duration::from_millis(due.get()).max(least),
            Err(_) => least,
        };
        self.look = self.coarse.min(Instant::now() + wait.min(COARSE));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use tokio::sync::Notify;

    use mayfly_control::delivery::{
        Claim, ConsumerError, ConsumerName, ConsumerState, Delivery, DeliveryConfig, LeaseError,
        StoreClock,
    };
    use mayfly_control::journal::{StorageError, StreamId, StreamRevision};
    use mayfly_control::store::SaveRequest;
    use mayfly_control_domain::operations::hostrun::{HostRun, HostRunCommand};
    use mayfly_control_domain::{Actor, Command};
    use mayfly_domain::{CommandId, Epoch, Millis};
    use mayfly_testkit::clock::{FakeClock, SeededRng};
    use mayfly_testkit::delivery::MemoryLedger;
    use mayfly_testkit::fleet::{T0, store};
    use mayfly_testkit::journal::MemoryJournal;
    use mayfly_testkit_shared::poll::within;

    use super::*;
    use crate::supervise::Shutdown;

    /// The store clock on Tokio's paused time, so leases, backoffs and the loop's sleeps move
    /// together.
    #[derive(Debug, Clone, Copy)]
    struct PausedClock(Instant);

    impl StoreClock for PausedClock {
        fn now(&self) -> Millis {
            Millis::new(1_000_000 + u64::try_from(self.0.elapsed().as_millis()).unwrap_or(0))
        }
    }

    struct NoDeadline;

    impl DeliveryTimer for NoDeadline {
        async fn sleep(&self, _: Millis) {
            std::future::pending::<()>().await;
        }
    }

    /// The memory ledger, counting the claims asked of it, failing them on request, and with a
    /// live holder of another process that extends its lease by [`RENEWED`] right after each
    /// answer of `due_in`, so the answer is always too early.
    #[derive(Clone)]
    struct Counting {
        inner: MemoryLedger<PausedClock>,
        claims: Arc<AtomicU32>,
        failing: bool,
        release: Releasing,
        holder: Option<Claim>,
    }

    /// What [`Counting`] does with a release.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Releasing {
        Works,
        Fails,
        Hangs,
    }

    const RENEWED: Millis = Millis::new(40_000);

    impl DeliveryLedger for Counting {
        async fn registered(&self) -> Result<Vec<ConsumerState>, StorageError> {
            self.inner.registered().await
        }
        async fn register(&self, consumer: &ConsumerName) -> Result<(), StorageError> {
            self.inner.register(consumer).await
        }
        async fn bootstrap(
            &self,
            consumer: &ConsumerName,
            after: Option<&StreamId>,
            limit: u32,
        ) -> Result<Option<StreamId>, StorageError> {
            self.inner.bootstrap(consumer, after, limit).await
        }
        async fn claim(
            &self,
            consumer: &ConsumerName,
            ttl: Millis,
            limit: u32,
            only: Option<&StreamId>,
        ) -> Result<Vec<Claim>, StorageError> {
            self.claims.fetch_add(1, Ordering::SeqCst);
            if self.failing {
                return Err(StorageError::new("busy"));
            }
            self.inner.claim(consumer, ttl, limit, only).await
        }
        async fn renew(&self, claim: &Claim, ttl: Millis) -> Result<(), LeaseError> {
            self.inner.renew(claim, ttl).await
        }
        async fn advance(
            &self,
            claim: &Claim,
            to: StreamRevision,
            ttl: Millis,
        ) -> Result<(), LeaseError> {
            self.inner.advance(claim, to, ttl).await
        }
        async fn release(
            &self,
            claim: &Claim,
            retry_after: Option<Millis>,
        ) -> Result<(), LeaseError> {
            match self.release {
                Releasing::Works => self.inner.release(claim, retry_after).await,
                Releasing::Fails => Err(LeaseError::Storage(StorageError::new("busy"))),
                Releasing::Hangs => std::future::pending().await,
            }
        }
        async fn due_in(&self, consumer: &ConsumerName) -> Result<Option<Millis>, StorageError> {
            let due = self.inner.due_in(consumer).await;
            if let Some(held) = &self.holder {
                self.inner
                    .renew(held, RENEWED)
                    .await
                    .unwrap_or_else(|e| panic!("{e:?}"));
            }
            due
        }
        async fn expedite(&self, consumer: &ConsumerName) -> Result<(), StorageError> {
            self.inner.expedite(consumer).await
        }
        async fn retire(&self, consumer: &ConsumerName) -> Result<(), StorageError> {
            self.inner.retire(consumer).await
        }
    }

    /// What a [`Probe`] does with a delivery.
    #[derive(Debug, Clone, Copy)]
    enum Does {
        Records,
        /// Never returns: its worker is dropped while it holds the lease, as by a kill.
        Hangs,
        FailsFirst(u32),
        /// Says it has the delivery ([`Probe::begun`]) and records once told to
        /// ([`Probe::finish`]), one delivery each.
        WaitsToFinish,
    }

    struct Probe {
        does: Does,
        calls: AtomicU32,
        started: Instant,
        begun: Notify,
        finish: Notify,
        /// When each delivery was handled, since `started`.
        handled: Mutex<Vec<Duration>>,
    }

    impl Probe {
        fn new(does: Does, started: Instant) -> Self {
            Self {
                does,
                calls: AtomicU32::new(0),
                started,
                begun: Notify::new(),
                finish: Notify::new(),
                handled: Mutex::default(),
            }
        }
        fn handled(&self) -> Vec<Duration> {
            self.handled
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    impl Consumer for Probe {
        const NAME: &'static str = "probe";

        async fn handle(&self, _: Delivery<'_>) -> Result<(), ConsumerError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            match self.does {
                Does::Hangs => std::future::pending().await,
                Does::FailsFirst(n) if call < n => return Err(ConsumerError::new("not_yet")),
                Does::WaitsToFinish => {
                    self.begun.notify_one();
                    self.finish.notified().await;
                }
                Does::FailsFirst(_) | Does::Records => {}
            }
            self.handled
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(self.started.elapsed());
            Ok(())
        }
    }

    struct Store {
        journal: MemoryJournal,
        ledger: Counting,
        started: Instant,
        kicks: Kicks,
        stream: StreamId,
    }

    type TestWorker = DeliveryWorker<MemoryJournal, Counting, SeededRng, NoDeadline>;

    impl Store {
        fn new() -> Self {
            let started = Instant::now();
            let journal = MemoryJournal::new();
            Self {
                ledger: Counting {
                    inner: MemoryLedger::new(&journal, PausedClock(started)),
                    claims: Arc::default(),
                    failing: false,
                    release: Releasing::Works,
                    holder: None,
                },
                journal,
                started,
                kicks: Kicks::new(8),
                stream: StreamId::new("hostrun-h1").unwrap_or_else(|e| panic!("{e}")),
            }
        }

        fn worker(&self, config: DeliveryConfig) -> TestWorker {
            DeliveryWorker::new(
                self.journal.clone(),
                self.ledger.clone(),
                SeededRng::new(5),
                NoDeadline,
                config,
            )
        }

        /// A stream with one event: a run started.
        async fn record(&self) {
            self.record_on(1, "h1").await;
        }

        async fn record_on(&self, id: u128, host: &str) {
            let fleet = store(&self.journal, &FakeClock::at(T0));
            let start = Command::new(
                CommandId::from_u128(id),
                T0,
                Epoch::new(0),
                Actor::Startup,
                HostRunCommand::StartRun {
                    boot_id: "boot".to_owned(),
                    version: "0.1.0".to_owned(),
                },
            );
            fleet
                .execute::<HostRun>(SaveRequest::new(host.to_owned(), start))
                .await
                .unwrap_or_else(|e| panic!("{e}"));
        }

        fn claims(&self) -> u32 {
            self.ledger.claims.load(Ordering::SeqCst)
        }

        /// One delivery begun and dropped with its lease live, at `started`: what a SIGKILL of
        /// the holder leaves.
        async fn killed_mid_handle(&self, config: DeliveryConfig) {
            let (dead, hung) = (self.worker(config), Probe::new(Does::Hangs, self.started));
            tokio::select! {
                biased;
                _ = dead.catch_up(&hung) => panic!("the hung handle returned"),
                () = std::future::ready(()) => {}
            }
            assert_eq!(hung.calls.load(Ordering::SeqCst), 1);
        }
    }

    fn paused(test: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap_or_else(|e| panic!("{e}"))
            .block_on(test);
    }

    /// Turns `consuming` for `lasting`, as the daemon's loops do; the paused clock jumps to each
    /// instant it waits for.
    async fn turn_for<L: DeliveryLedger>(
        consuming: &mut Consuming<'_, MemoryJournal, L, SeededRng, NoDeadline, Probe>,
        lasting: Duration,
    ) {
        let end = Instant::now() + lasting;
        while Instant::now() < end {
            let wake = consuming.woken().await;
            consuming.turn(wake).await;
        }
    }

    const LEASE: Duration = Duration::from_secs(30);

    #[test]
    fn should_leave_no_lease_when_cancelled_during_a_catch_up() {
        paused(async {
            // given: two streams to catch up
            let world = Store::new();
            world.record_on(1, "h1").await;
            world.record_on(2, "h2").await;
            let second = Duration::from_secs(1);
            let (worker, slow) = (
                world.worker(DeliveryConfig::default()),
                Probe::new(Does::WaitsToFinish, world.started),
            );
            let (stop, consuming) = (
                Shutdown::new(),
                Consuming::new(&worker, &slow, &world.kicks).await,
            );

            // when: cancelled during the first, which ends a second later, and the next run
            // catches up at once
            let (ended, ()) = tokio::join!(
                within(COARSE, "the stop", consuming.run(stop.signal())),
                async {
                    slow.begun.notified().await;
                    stop.cancel();
                    tokio::time::advance(second).await;
                    slow.finish.notify_one();
                }
            );
            let (stopped, claims) = (world.started.elapsed(), world.claims());
            let next = Probe::new(Does::Records, world.started);
            let report = world
                .worker(DeliveryConfig::default())
                .catch_up(&next)
                .await;

            // then: the one in hand finished, no other begun, and no lease to wait for
            assert_eq!(ended, Ok(()));
            assert_eq!((slow.handled(), stopped), (vec![second], second));
            assert_eq!(claims, 1);
            assert_eq!(report.map(|r| r.delivered), Ok(1));
            assert_eq!(next.handled(), [second]);
        });
    }

    #[test]
    fn should_leave_no_lease_when_the_event_in_hand_never_ends() {
        paused(async {
            // given
            let world = Store::new();
            world.record().await;
            let (worker, hung) = (
                world.worker(DeliveryConfig::default()),
                Probe::new(Does::Hangs, world.started),
            );
            let (stop, consuming) = (
                Shutdown::new(),
                Consuming::new(&worker, &hung, &world.kicks).await,
            );

            // when
            let run = within(COARSE, "the stop", consuming.run(stop.signal()));
            let (ended, ()) = tokio::join!(biased; run, async { stop.cancel() });

            // then
            assert_eq!((ended, hung.calls.load(Ordering::SeqCst)), (Ok(()), 1));
            assert_eq!(world.started.elapsed(), STOP_WITHIN);
            assert!(STOP_WITHIN * 2 < crate::daemon::SHUTDOWN_DEADLINE);
            let next = Probe::new(Does::Records, world.started);
            let report = world
                .worker(DeliveryConfig::default())
                .catch_up(&next)
                .await;
            assert_eq!(report.map(|r| r.delivered), Ok(1));
        });
    }

    #[test]
    fn should_release_every_workers_stream_when_one_of_their_events_never_ends() {
        paused(async {
            // given: two workers, each with a stream in hand that one of them will finish
            let world = Store::new();
            world.record_on(1, "h1").await;
            world.record_on(2, "h2").await;
            let config = DeliveryConfig {
                claim_limit: 1,
                ..DeliveryConfig::default()
            };
            let workers = [world.worker(config), world.worker(config)];
            let (hung, slow) = (
                Probe::new(Does::Hangs, world.started),
                Probe::new(Does::WaitsToFinish, world.started),
            );
            let stop = Shutdown::new();
            let turns = async {
                let (first, second) =
                    tokio::join!(workers[0].catch_up(&hung), workers[1].catch_up(&slow));
                assert!(first.is_ok() && second.is_ok(), "{first:?} {second:?}");
            };

            // when
            let ended = within(
                COARSE,
                "the stop",
                until_stopped(
                    stop.signal(),
                    || workers.iter().for_each(DeliveryWorker::stop),
                    || workers.iter().for_each(DeliveryWorker::cut),
                    turns,
                ),
            );
            let (ended, ()) = tokio::join!(ended, async {
                slow.begun.notified().await;
                stop.cancel();
                slow.finish.notify_one();
            });

            // then: the next run is given the hung one, and only it
            assert_eq!(ended, Ok(()));
            assert_eq!(world.started.elapsed(), STOP_WITHIN);
            let next = Probe::new(Does::Records, world.started);
            let report = world.worker(config).catch_up(&next).await;
            assert_eq!(report.map(|r| r.delivered), Ok(1));
        });
    }

    /// A stop of one hung event whose release the store then does not take as `release` says:
    /// how long the stop took, and what the next run delivers at once and once the lease ended.
    async fn cut_with(release: Releasing) -> (Duration, u64, u64) {
        let mut world = Store::new();
        world.record().await;
        world.ledger.release = release;
        let (worker, hung) = (
            world.worker(DeliveryConfig::default()),
            Probe::new(Does::Hangs, world.started),
        );
        let stop = Shutdown::new();
        let consuming = Consuming::new(&worker, &hung, &world.kicks).await;
        let run = within(COARSE, "the stop", consuming.run(stop.signal()));
        let (ended, ()) = tokio::join!(biased; run, async { stop.cancel() });
        assert_eq!(ended, Ok(()));
        let stopped = world.started.elapsed();
        world.ledger.release = Releasing::Works;
        let next = Probe::new(Does::Records, world.started);
        let delivered = async || {
            let report = world
                .worker(DeliveryConfig::default())
                .catch_up(&next)
                .await;
            report
                .map(|r| r.delivered)
                .unwrap_or_else(|e| panic!("{e}"))
        };
        let at_once = delivered().await;
        tokio::time::advance(LEASE).await;
        (stopped, at_once, delivered().await)
    }

    #[test]
    fn should_leave_the_stream_to_its_lease_when_the_release_after_a_cut_fails() {
        paused(async {
            // given: a store that refuses the release
            // when
            let after = cut_with(Releasing::Fails).await;

            // then
            assert_eq!(after, (STOP_WITHIN, 0, 1));
        });
    }

    #[test]
    fn should_end_in_bounded_time_when_the_release_after_a_cut_hangs() {
        paused(async {
            // given: a store that never answers the release
            // when
            let after = cut_with(Releasing::Hangs).await;

            // then
            assert_eq!(after, (STOP_WITHIN * 2, 0, 1));
        });
    }

    /// [`host_side`] stopped while its saga still handles an event: with recovery waiting for
    /// the image listing (`cleaning`) or complete. Whether it said cleaned up, whether it said
    /// ready, and how many events the next run is given at once.
    async fn host_side_stopped(cleaning: bool) -> (bool, bool, u64) {
        let world = Store::new();
        world.record().await;
        let worker = [
            world.worker(DeliveryConfig::default()),
            world.worker(DeliveryConfig::default()),
            world.worker(DeliveryConfig::default()),
        ];
        let saga = Probe::new(Does::Hangs, world.started);
        let others = Probe::new(Does::Records, world.started);
        let durable = |n: usize, consumer| Durable {
            worker: &worker[n],
            consumer,
            kicks: &world.kicks,
        };
        let (_recovered, recovered) = watch::channel((!cleaning).then_some(Mode::Normal));
        let (_cleaning, cleaning) = watch::channel(cleaning);
        let (_placed, placed) = watch::channel(true);
        let (cleaned_up, ready) = (AtomicU32::new(0), AtomicU32::new(0));
        let stop = Shutdown::new();
        let run = within(
            COARSE,
            "the stop",
            host_side(
                stop.signal(),
                HostSide {
                    saga: durable(0, &saga),
                    relay: durable(1, &others),
                    placement: durable(2, &others),
                },
                Gates {
                    recovered,
                    cleaning,
                    placed,
                    unnoted: watch::channel(None).1,
                },
                || {
                    cleaned_up.fetch_add(1, Ordering::SeqCst);
                },
                || async { true },
                |_| {
                    ready.fetch_add(1, Ordering::SeqCst);
                },
            ),
        );
        let (ended, ()) = tokio::join!(biased; run, async { stop.cancel() });
        assert_eq!(ended, Ok(()));
        assert_eq!(saga.calls.load(Ordering::SeqCst), 1);
        let next = Probe::new(Does::Records, world.started);
        let report = world
            .worker(DeliveryConfig::default())
            .catch_up(&next)
            .await;
        (
            cleaned_up.load(Ordering::SeqCst) > 0,
            ready.load(Ordering::SeqCst) > 0,
            report
                .map(|r| r.delivered)
                .unwrap_or_else(|e| panic!("{e}")),
        )
    }

    #[test]
    fn should_not_say_ready_when_the_first_catch_up_was_stopped() {
        paused(async {
            // given: recovery complete
            // when
            let after = host_side_stopped(false).await;

            // then: and its stream is released
            assert_eq!(after, (false, false, 1));
        });
    }

    #[test]
    fn should_not_say_cleaned_up_when_the_cleanup_catch_up_was_stopped() {
        paused(async {
            // given: recovery waiting for the image listing
            // when
            let after = host_side_stopped(true).await;

            // then
            assert_eq!(after, (false, false, 1));
        });
    }

    #[test]
    fn should_deliver_when_the_dead_workers_lease_ends_when_its_kick_was_used_up() {
        paused(async {
            // given: a worker killed while it handled the stream, its 30 s lease live; the next
            // run catches up, and the kick it gets for the stream finds nothing to claim
            let world = Store::new();
            world.record().await;
            world.killed_mid_handle(DeliveryConfig::default()).await;
            let (worker, probe) = (
                world.worker(DeliveryConfig::default()),
                Probe::new(Does::Records, world.started),
            );
            worker
                .catch_up(&probe)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            let mut consuming = Consuming::new(&worker, &probe, &world.kicks).await;
            world.kicks.kick(&world.stream);

            // when
            turn_for(&mut consuming, COARSE * 2).await;

            // then: delivered once, when the lease ended and not before (never two holders)
            assert_eq!(probe.handled(), [LEASE]);
        });
    }

    #[test]
    fn should_deliver_again_after_each_backoff_when_the_consumer_failed() {
        paused(async {
            // given: a consumer that fails three times, backed off from 100 ms
            let world = Store::new();
            world.record().await;
            let (worker, probe) = (
                world.worker(DeliveryConfig::default()),
                Probe::new(Does::FailsFirst(3), world.started),
            );
            let mut consuming = Consuming::new(&worker, &probe, &world.kicks).await;

            // when
            consuming.turn(Wake::Due).await;
            turn_for(&mut consuming, COARSE * 2).await;

            // then: well before the coarse catch-up
            let handled = probe.handled();
            assert_eq!(handled.len(), 1, "{handled:?}");
            assert!(handled[0] < Duration::from_secs(5), "{handled:?}");
        });
    }

    #[test]
    fn should_ask_the_store_a_bounded_number_of_times_when_another_holder_keeps_its_lease() {
        paused(async {
            // given: a live holder of another process, which keeps its lease (RENEWED)
            let mut world = Store::new();
            world.record().await;
            let name = world
                .worker(DeliveryConfig::default())
                .register::<Probe>()
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            let held = world
                .ledger
                .claim(&name, Millis::new(30_000), 1, None)
                .await;
            world.ledger.holder = held.unwrap_or_else(|e| panic!("{e}")).pop();
            assert!(world.ledger.holder.is_some());
            let (worker, probe) = (
                world.worker(DeliveryConfig::default()),
                Probe::new(Does::Records, world.started),
            );
            let mut consuming = Consuming::new(&worker, &probe, &world.kicks).await;
            let before = world.claims();

            // when: ten minutes
            turn_for(&mut consuming, Duration::from_secs(600)).await;

            // then: it never took the stream, and asked once per answer (30 s, then 10 s each)
            assert_eq!(probe.handled(), Vec::<Duration>::new());
            let asked = world.claims() - before;
            assert!((10..=60).contains(&asked), "{asked}");
        });
    }

    #[test]
    fn should_back_off_to_the_coarse_timer_when_the_store_keeps_failing() {
        paused(async {
            // given: a marked stream and a store whose claims fail
            let mut world = Store::new();
            world.ledger.failing = true;
            world.record().await;
            let (worker, probe) = (
                world.worker(DeliveryConfig::default()),
                Probe::new(Does::Records, world.started),
            );
            worker
                .register::<Probe>()
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            let mut consuming = Consuming::new(&worker, &probe, &world.kicks).await;

            // when: an hour
            turn_for(&mut consuming, Duration::from_secs(3_600)).await;

            // then: about ten quick tries, then one a minute
            let asked = world.claims();
            assert!((60..=75).contains(&asked), "{asked}");
        });
    }

    #[test]
    fn should_only_catch_up_once_a_minute_when_nothing_is_marked() {
        paused(async {
            // given
            let world = Store::new();
            let (worker, probe) = (
                world.worker(DeliveryConfig::default()),
                Probe::new(Does::Records, world.started),
            );
            let mut consuming = Consuming::new(&worker, &probe, &world.kicks).await;

            // when
            turn_for(&mut consuming, Duration::from_secs(600)).await;

            // then
            assert!((9..=10).contains(&world.claims()), "{}", world.claims());
        });
    }
}
