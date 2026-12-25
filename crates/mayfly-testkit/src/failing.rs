//! Attempts that fail, or end without failing, in a real store: the world of
//! `formal/breaker.qnt` for the breaker policy's component tests and its conformance driver
//! (P15, CP-06). Each step is the command the saga, the registration manager or the inbox saves
//! at that point; the policy itself is never played here.

use std::collections::BTreeMap;

use mayfly_control::delivery::{
    Consumer, ConsumerError, ConsumerName, Delivery, DeliveryKey, LeaseFence,
};
use mayfly_control::journal::{Journal as _, RecordedEvent, StreamId};
use mayfly_control::store::{Clock as _, Outcome, SaveRequest, decode_event, stream_of};
use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptState, Fact, GuestFacts, GuestOs, GuestRejection, Observation,
    QUESTIONS, QuarantineReason, RefusalReason, RetireReason, RunnerRequestId, StartAttempt,
    launch_unanswered, questions, verification_unanswered,
};
use mayfly_control_domain::pool::{
    Breaker, ConfigurePool, Pool, PoolCommand, PoolEvent, PoolState, TrustTier,
};
use mayfly_control_domain::registration::{
    DeregistrationAnswer, DeregistrationReason, LeakReason, RegistrationCommand,
    RegistrationRejection, RequestRegistration, RunnerId, RunnerRegistration, ScaleSetId,
    SessionHealth,
};
use mayfly_control_domain::{Actor, Aggregate, Command};
use mayfly_domain::{
    AttemptId, CommandId, Deadline, DirectiveId, Epoch, EventId, Generation, HostId, ImageDigest,
    Millis, ObservationId, PoolName, ProviderInstanceId, Resources, Sample, SecretHandleId, Slot,
};

use crate::attempts::instance;
use crate::block_on;
use crate::clock::FakeClock;
use crate::fleet::{EPOCH, FleetStore, GIB, T0, store};
use crate::journal::MemoryJournal;

/// The breaker's window here: the production default.
pub const WINDOW: Millis = Millis::new(30 * 60_000);

/// Attempts of one pool, and the pool.
#[derive(Debug)]
pub struct FailingAttempts {
    /// The journal.
    pub journal: MemoryJournal,
    /// The clock events are recorded at.
    pub clock: FakeClock,
    /// The store.
    pub store: FleetStore,
    minted: u128,
    /// The run epoch of each attempt a later run adopted; [`EPOCH`] for the others.
    epochs: BTreeMap<u128, Epoch>,
}

/// The digest of the pool's image `n`.
///
/// # Panics
/// Never: the digest is well formed.
#[must_use]
pub fn image(n: u8) -> ImageDigest {
    ImageDigest::new(&format!("sha256:{}", format!("{n:02x}").repeat(32)))
        .unwrap_or_else(|e| panic!("{e}"))
}

/// Attempt `n`'s stream.
///
/// # Panics
/// Never: the id is a valid instance.
#[must_use]
pub fn attempt_stream(n: u128) -> StreamId {
    stream_of::<Attempt>(&instance(n)).unwrap_or_else(|e| panic!("{e}"))
}

impl FailingAttempts {
    /// A pool pinned to [`image`] 1 whose breakers trip at `threshold` failures inside [`WINDOW`].
    #[must_use]
    pub fn new(threshold: u32) -> Self {
        let journal = MemoryJournal::new();
        let clock = FakeClock::at(T0);
        let mut world = Self {
            store: store(&journal, &clock),
            journal,
            clock,
            minted: 0,
            epochs: BTreeMap::new(),
        };
        world.save::<Pool>(
            PoolName::sample().as_str(),
            Actor::Operator { uid: 501 },
            PoolCommand::ConfigurePool(ConfigurePool {
                revision: 1,
                tier: TrustTier::Trusted,
                os: GuestOs::Macos,
                vm_resources: Resources::new(8 * GIB, 50 * GIB),
                max_running: 2,
                min_prepared: None,
                breaker_threshold: threshold,
                breaker_window: WINDOW,
            }),
        );
        world.save::<Pool>(
            PoolName::sample().as_str(),
            Actor::Automation { policy: "image" },
            PoolCommand::PinImage {
                digest: image(1),
                verified_ref: Some(EventId::from_u128(7)),
            },
        );
        world
    }

    fn mint(&mut self) -> u128 {
        self.minted += 1;
        0xFA11_0000_0000 + self.minted
    }

    /// Saves `body` as `actor`, which the aggregate must accept.
    ///
    /// # Panics
    /// When it is refused or the store fails: the path is wrong, not the policy.
    pub fn save<A: Aggregate>(&mut self, instance: &str, actor: Actor, body: A::Body) {
        self.save_in::<A>(EPOCH, instance, actor, body);
    }

    fn save_in<A: Aggregate>(&mut self, epoch: Epoch, instance: &str, actor: Actor, body: A::Body) {
        let id = CommandId::from_u128(self.mint());
        let command = Command::new(id, self.store.clock().now(), epoch, actor, body);
        let outcome = block_on(self.store.execute::<A>(SaveRequest::new(instance, command)))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(outcome, Outcome::Accepted { .. }), "{outcome:?}");
    }

    /// Saves `body` on attempt `n`.
    pub fn attempt(&mut self, n: u128, body: AttemptCommand) {
        let actor = Actor::Automation {
            policy: "attempt_saga",
        };
        self.save_in::<Attempt>(self.epoch(n), &instance(n), actor, body);
    }

    /// The run epoch attempt `n` is in.
    fn epoch(&self, n: u128) -> Epoch {
        self.epochs.get(&n).copied().unwrap_or(EPOCH)
    }

    fn registration(&mut self, n: u128, body: RegistrationCommand) {
        let actor = Actor::Automation {
            policy: "registration_manager",
        };
        self.save::<RunnerRegistration>(&instance(n), actor, body);
    }

    /// Attempt `n`'s next directive. A verification nobody answered so far is still that: what is
    /// observed of it is its late answer.
    fn issue(&mut self, n: u128) -> DirectiveId {
        if verification_unanswered(&self.state(n)) {
            return self.pending(n);
        }
        let directive_id = DirectiveId::from_u128(self.mint());
        let deadline = Deadline::after(self.store.clock().now(), Millis::new(600_000));
        self.attempt(
            n,
            AttemptCommand::IssueNext {
                directive_id,
                deadline,
            },
        );
        directive_id
    }

    /// Records `fact` of attempt `n`, observed in its run's epoch.
    pub fn observe(&mut self, n: u128, fact: Fact) {
        let observation_id = ObservationId::from_u128(self.mint());
        let epoch = self.epoch(n);
        self.attempt(
            n,
            AttemptCommand::RecordObservation(Observation {
                observation_id,
                epoch,
                generation: Generation::FIRST,
                fact,
            }),
        );
    }

    /// Attempt `n` started from `digest`, its VM cloned and booted.
    ///
    /// # Panics
    /// When `n` is no slot number.
    pub fn boot(&mut self, n: u128, digest: ImageDigest) {
        self.attempt(
            n,
            AttemptCommand::StartAttempt(StartAttempt {
                attempt_id: AttemptId::from_u128(n),
                host_id: HostId::sample(),
                slot: Slot::new(u32::try_from(n).unwrap_or_else(|e| panic!("{e}"))),
                generation: Generation::FIRST,
                pool: PoolName::sample(),
                image_digest: digest,
                retry_budget: 2,
            }),
        );
        let directive_id = self.issue(n);
        self.observe(
            n,
            Fact::VmCloned {
                directive_id,
                instance_id: ProviderInstanceId::sample(),
            },
        );
        let directive_id = self.issue(n);
        self.observe(n, Fact::VmBooted { directive_id });
    }

    fn verify(&mut self, n: u128) {
        let directive_id = self.issue(n);
        self.observe(
            n,
            Fact::GuestVerified {
                directive_id,
                facts: GuestFacts {
                    os: GuestOs::Macos,
                    uptime: Millis::new(30_000),
                },
            },
        );
    }

    /// A booted attempt `n` prepared, activated and listening, its registration connected.
    ///
    /// # Panics
    /// When the attempt was never started.
    pub fn serve(&mut self, n: u128) {
        let (directive_id, runner_id) = self.launch(n);
        self.observe(n, Fact::RunnerLaunched { directive_id });
        self.registration(n, RegistrationCommand::RecordDelivered);
        self.registration(n, RegistrationCommand::RecordConnected { runner_id });
    }

    /// A booted attempt `n` prepared and activated, and its runner's launch refused for `reason`.
    ///
    /// # Panics
    /// When the attempt was never started.
    pub fn refuse_launch(&mut self, n: u128, reason: RefusalReason) {
        let (directive_id, _) = self.launch(n);
        self.observe(
            n,
            Fact::DirectiveRefused {
                directive_id,
                reason,
            },
        );
    }

    /// A booted attempt `n` prepared and activated, its runner's launch issued and not sent when a
    /// restart orphans its config; the next run sends the launch without it, and the data plane
    /// refuses that.
    ///
    /// # Panics
    /// When the attempt was never started.
    pub fn orphan_launch(&mut self, n: u128) {
        let (directive_id, _) = self.launch(n);
        self.restart(n);
        self.observe(
            n,
            Fact::DirectiveRefused {
                directive_id,
                reason: RefusalReason::LaunchConfigAbsent,
            },
        );
    }

    /// A booted attempt `n` prepared and activated, its runner's launch of unknown outcome and its
    /// registration presumed leaked.
    ///
    /// # Panics
    /// When the attempt was never started.
    pub fn lose_launch(&mut self, n: u128) {
        let (directive_id, _) = self.launch(n);
        self.observe(n, Fact::RunnerLaunchUnknown { directive_id });
        self.leak(n, LeakReason::LaunchUnknown);
    }

    /// The same, its launch never answered: its deadline passed (CP-17).
    ///
    /// # Panics
    /// When the attempt was never started.
    pub fn leave_launch_unanswered(&mut self, n: u128) {
        let (directive_id, _) = self.launch(n);
        self.observe(n, Fact::OutcomeUnknown { directive_id });
        self.leak(n, LeakReason::LaunchUnknown);
    }

    /// The same, its launch sent and cut off by a restart before any answer (CP-17).
    ///
    /// # Panics
    /// When the attempt was never started.
    pub fn cut_launch_off(&mut self, n: u128) {
        let (directive_id, _) = self.launch(n);
        let deadline = Deadline::after(self.store.clock().now(), Millis::new(600_000));
        self.attempt(
            n,
            AttemptCommand::RecordDirectiveSent {
                directive_id,
                deadline,
            },
        );
        self.restart(n);
        self.leak(n, LeakReason::HandleOrphaned);
    }

    fn leak(&mut self, n: u128, reason: LeakReason) {
        self.registration(n, RegistrationCommand::PresumeLeaked { reason });
    }

    /// The next run adopts attempt `n`.
    fn restart(&mut self, n: u128) {
        let next = Epoch::new(self.epoch(n).get() + 1);
        self.epochs.insert(n, next);
        let inventory_ref = EventId::from_u128(self.mint());
        self.save_in::<Attempt>(
            next,
            &instance(n),
            Actor::Startup,
            AttemptCommand::Adopt { inventory_ref },
        );
    }

    fn unanswered(&self, n: u128) -> bool {
        launch_unanswered(&self.state(n)).is_some()
    }

    /// Attempt `n` as its stream has it.
    ///
    /// # Panics
    /// When it cannot be read.
    #[must_use]
    pub fn state(&self, n: u128) -> AttemptState {
        block_on(self.store.load::<Attempt>(&instance(n))).unwrap_or_else(|e| panic!("{e}"))
    }

    /// The first verification of a booted attempt `n` runs out of time in this session, as its stream
    /// proves it: by its timeout or, unknown already since a restart, by the question after it.
    pub fn leave_guest_unanswered(&mut self, n: u128) {
        let known = verification_unanswered(&self.state(n));
        let directive_id = self.question(n);
        if known {
            let _ = self.ask_again(n);
        } else {
            self.attempt(n, AttemptCommand::RecordDirectiveTimeout { directive_id });
        }
    }

    /// The next run adopts a booted attempt `n` whose first verification was sent and not answered.
    pub fn cut_verification_off(&mut self, n: u128) {
        if !verification_unanswered(&self.state(n)) {
            self.question(n);
        }
        self.restart(n);
    }

    /// Attempt `n`'s guest, which left a question unanswered, leaves the rest unanswered too, and is
    /// given up.
    pub fn give_guest_up(&mut self, n: u128) {
        while self.asked(n) < QUESTIONS {
            self.question(n);
        }
        let unanswered = self.pending(n);
        self.attempt(n, AttemptCommand::GiveUpVerification { unanswered });
    }

    fn asked(&self, n: u128) -> u32 {
        self.state(n).pending.as_ref().map_or(0, questions)
    }

    /// Asks attempt `n`'s guest once, sent with a deadline that is over at once.
    fn question(&mut self, n: u128) -> DirectiveId {
        self.ask_guest(n, Millis::new(0))
    }

    /// Asks attempt `n`'s guest once, with `time` to answer: a question issued and not sent yet is the
    /// one sent.
    pub fn ask_guest(&mut self, n: u128, time: Millis) -> DirectiveId {
        let directive_id = if self.state(n).pending.is_some_and(|p| p.sent) {
            self.ask_again(n)
        } else {
            self.issue(n)
        };
        let deadline = Deadline::after(self.store.clock().now(), time);
        self.attempt(
            n,
            AttemptCommand::RecordDirectiveSent {
                directive_id,
                deadline,
            },
        );
        directive_id
    }

    fn pending(&self, n: u128) -> DirectiveId {
        let pending = self.state(n).pending;
        pending.map_or_else(
            || panic!("attempt {n} waits for nothing"),
            |p| p.directive_id,
        )
    }

    fn ask_again(&mut self, n: u128) -> DirectiveId {
        let unanswered = self.pending(n);
        let directive_id = DirectiveId::from_u128(self.mint());
        let deadline = Deadline::at(self.store.clock().now());
        self.attempt(
            n,
            AttemptCommand::AskAgain {
                unanswered,
                directive_id,
                deadline,
            },
        );
        directive_id
    }

    /// GitHub removed attempt `n`'s runner, and its waiting retirement goes on: confirmed, or
    /// observed beside an unanswered launch.
    ///
    /// # Panics
    /// When no retirement waits.
    pub fn runner_removed(&mut self, n: u128) {
        if self.unanswered(n) {
            self.observe(n, Fact::RunnerRemoved);
        } else {
            self.attempt(n, AttemptCommand::ConfirmRetirement);
        }
    }

    /// Takes a booted attempt `n` to its launch, issued and not answered.
    fn launch(&mut self, n: u128) -> (DirectiveId, RunnerId) {
        self.verify(n);
        let grant_ref = EventId::from_u128(self.mint());
        self.attempt(n, AttemptCommand::BeginActivation { grant_ref });
        self.verify(n);
        let runner_name = block_on(self.store.load::<Attempt>(&instance(n)))
            .unwrap_or_else(|e| panic!("{e}"))
            .identity
            .unwrap_or_else(|| panic!("attempt {n} is not started"))
            .vm_name;
        let runner_id = RunnerId(u64::try_from(n).unwrap_or_else(|e| panic!("{e}")));
        self.registration(
            n,
            RegistrationCommand::RequestRegistration(RequestRegistration {
                attempt_id: AttemptId::from_u128(n),
                runner_name,
                scale_set: ScaleSetId(1),
                session: SessionHealth::Healthy,
            }),
        );
        self.registration(n, RegistrationCommand::RecordIssued { runner_id });
        let handle_id = SecretHandleId::from_u128(self.mint());
        let registration_ref = EventId::from_u128(self.mint());
        self.attempt(
            n,
            AttemptCommand::RecordJitHandle {
                handle_id,
                registration_ref,
            },
        );
        (self.issue(n), runner_id)
    }

    /// A booted attempt `n`'s verification fails until its budget is spent.
    pub fn fail_stage(&mut self, n: u128) {
        self.refuse_stage(n, [RefusalReason::EffectFailed; 2]);
    }

    /// A booted attempt `n`'s verification refused for `reasons`, its whole budget.
    ///
    /// One nobody answered so far is answered late by the first of them, as a try that failed: a
    /// refusal for want of time or room would settle nothing.
    pub fn refuse_stage(&mut self, n: u128, reasons: [RefusalReason; 2]) {
        for reason in reasons {
            let late = verification_unanswered(&self.state(n));
            let directive_id = self.issue(n);
            let reason = if late {
                RefusalReason::EffectFailed
            } else {
                reason
            };
            self.observe(
                n,
                Fact::DirectiveRefused {
                    directive_id,
                    reason,
                },
            );
        }
    }

    /// A booted attempt `n`'s guest fails its challenge.
    pub fn reject_guest(&mut self, n: u128) {
        let directive_id = self.issue(n);
        let reason = GuestRejection::ChallengeFailed;
        self.observe(
            n,
            Fact::GuestRejected {
                directive_id,
                reason,
            },
        );
    }

    /// Attempt `n` is quarantined for a doubt that is no failure of its image.
    ///
    /// # Panics
    /// When the attempt cannot be read.
    pub fn quarantine(&mut self, n: u128) {
        if self.unanswered(n) || verification_unanswered(&self.state(n)) {
            // only an observation is decided beside an unknown outcome: another VM has the name
            self.observe(
                n,
                Fact::VmPresent {
                    instance_id: ProviderInstanceId::new("0a:00:00:00:00:02")
                        .unwrap_or_else(|e| panic!("{e}")),
                    running: true,
                },
            );
            return;
        }
        let reason = QuarantineReason::ProviderIdentityMismatch;
        self.attempt(n, AttemptCommand::Quarantine { reason });
    }

    /// `JobStarted` for attempt `n`'s runner is read, by its registration only.
    pub fn read_job(&mut self, n: u128) {
        let request_id = RunnerRequestId(7);
        self.registration(n, RegistrationCommand::RecordConsumed { request_id });
    }

    /// The same, answered rather than required: the registration may be settled.
    ///
    /// # Panics
    /// When the store fails.
    pub fn offer_job(&mut self, n: u128) -> Outcome<RegistrationRejection> {
        let request_id = RunnerRequestId(7);
        let command = Command::new(
            CommandId::from_u128(self.mint()),
            self.store.clock().now(),
            EPOCH,
            Actor::Automation { policy: "facts" },
            RegistrationCommand::RecordConsumed { request_id },
        );
        block_on(
            self.store
                .execute::<RunnerRegistration>(SaveRequest::new(instance(n), command)),
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Attempt `n`'s runner removed by its id, for its presumed leak.
    pub fn deregister(&mut self, n: u128) {
        for body in [
            RegistrationCommand::RequestDeregistration {
                reason: DeregistrationReason::PresumedLeaked,
            },
            RegistrationCommand::RecordDeregistration {
                answer: DeregistrationAnswer::Removed,
            },
        ] {
            self.registration(n, body);
        }
    }

    /// Asks for attempt `n`'s retirement.
    pub fn ask(&mut self, n: u128, reason: RetireReason) {
        self.attempt(n, AttemptCommand::RequestRetirement { reason });
    }

    /// An unbound exit of a listening attempt `n`: exited, asked for after the grace, confirmed.
    pub fn exit_unbound(&mut self, n: u128) {
        self.observe(n, Fact::RunnerExited { code: 1 });
        self.ask(n, RetireReason::VmStopped);
        self.attempt(n, AttemptCommand::ConfirmRetirement);
    }

    /// The operator resets the breaker of `digest`.
    pub fn reset(&mut self, digest: ImageDigest) {
        self.save::<Pool>(
            PoolName::sample().as_str(),
            Actor::Operator { uid: 501 },
            PoolCommand::ResetBreaker { digest },
        );
    }

    /// The events of `stream`.
    ///
    /// # Panics
    /// When the journal cannot be read.
    #[must_use]
    pub fn stream(&self, stream: &StreamId) -> Vec<RecordedEvent> {
        block_on(self.journal.read_stream(stream, None, None)).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Hands `event` to `consumer` as a delivery worker would.
    ///
    /// # Errors
    /// What the consumer answers.
    ///
    /// # Panics
    /// When the consumer's name is not one.
    pub fn deliver<K: Consumer>(
        &self,
        consumer: &K,
        event: &RecordedEvent,
    ) -> Result<(), ConsumerError> {
        let key = DeliveryKey {
            consumer: ConsumerName::new(K::NAME).unwrap_or_else(|e| panic!("{e}")),
            event_id: event.event_id,
        };
        block_on(consumer.handle(Delivery {
            event,
            fence: LeaseFence::new(1),
            key: &key,
        }))
    }

    /// The pool.
    ///
    /// # Panics
    /// When it cannot be read.
    #[must_use]
    pub fn pool(&self) -> PoolState {
        block_on(self.store.load::<Pool>(PoolName::sample().as_str()))
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// The breaker of `digest`: closed and empty when nothing was counted.
    #[must_use]
    pub fn breaker(&self, digest: &ImageDigest) -> Breaker {
        self.pool()
            .breakers
            .get(digest)
            .cloned()
            .unwrap_or_default()
    }

    /// The pool's events.
    ///
    /// # Panics
    /// When they cannot be read.
    #[must_use]
    pub fn pool_events(&self) -> Vec<PoolEvent> {
        let stream =
            stream_of::<Pool>(PoolName::sample().as_str()).unwrap_or_else(|e| panic!("{e}"));
        block_on(self.journal.read_stream(&stream, None, None))
            .unwrap_or_else(|e| panic!("{e}"))
            .iter()
            .map(|e| decode_event::<PoolEvent>(e).unwrap_or_else(|e| panic!("{e:?}")))
            .collect()
    }
}
