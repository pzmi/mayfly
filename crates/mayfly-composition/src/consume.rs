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

use std::time::Duration;

use mayfly_control::delivery::{Consumer, DeliveryLedger, DeliveryTimer, DeliveryWorker, Kicks};
use mayfly_control::journal::Journal;
use mayfly_control::store::Rng;
use tokio::time::Instant;

use crate::daemon::{COARSE, TIMER_FLOOR};
use crate::supervise::ShutdownSignal;

/// The longest a cancelled [`Consuming::run`] waits for the event in hand: well inside
/// [`crate::daemon::SHUTDOWN_DEADLINE`], and far above what a consumer that only journals takes.
const STOP_WITHIN: Duration = Duration::from_secs(5);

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

    /// Catches up, then takes a turn at each wake until `cancel`. A turn under way then ends
    /// after the event in hand, however much is left to read, and its stream is released, so the
    /// next run takes it up at once and not when a lease ends 30 s later
    /// ([`DeliveryWorker::stop`]). An event still in hand after [`STOP_WITHIN`] is dropped, its
    /// stream left under its lease as after a kill. Pinned by
    /// `tests::should_leave_no_lease_when_cancelled_during_a_catch_up` and
    /// `tests::should_stop_within_its_bound_when_the_event_in_hand_never_ends`.
    pub async fn run(mut self, mut cancel: ShutdownSignal) {
        let worker = self.worker;
        let mut cancelled = cancel.clone();
        let cut = async {
            cancelled.cancelled().await;
            worker.stop();
            tokio::time::sleep(STOP_WITHIN).await;
        };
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
        tokio::select! {
            biased;
            () = cut => {}
            () = turns => {}
        }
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
        holder: Option<Claim>,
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
            self.inner.release(claim, retry_after).await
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
    fn should_stop_within_its_bound_when_the_event_in_hand_never_ends() {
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
