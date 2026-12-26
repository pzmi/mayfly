//! The loop that keeps what needs a person in sight (CP-06): the escalation of quarantine cases
//! (P16) and the watch over effects of unknown outcome (P19), with the listings the watch and
//! the operator ask for; and the capacity report a host held after a refusal is asked for when none
//! comes by itself (CP-20, `mayfly_control::holds`).
//!
//! One loop, from recovery on and in safe mode too, since it touches no VM itself: each turn passes
//! them, asks for at most one listing, issues each read nobody answered as a new directive once it
//! is due (CP-17), gives up each VM whose guest answered none of its questions, and waits for what is
//! due next, at most [`crate::daemon::COARSE`]. Giving up only records that the attempt retires: the
//! saga, which runs once recovery is through, stops and deletes its VM. An attempt this run did not
//! adopt, as when recovery failed, refuses both; that is tried again and logged once ([`Refusals`]).
//! It reads projections, so it needs no kick: an escalation is hours away, and an unknown outcome
//! waits minutes for its first ask. Pinned by
//! `tests::should_ask_for_one_listing_and_wait_for_what_is_due_when_an_effect_is_unknown` and
//! `should_ask_when_the_operator_wants_a_listing`. A link that takes no ask holds a turn for the
//! deadline of any directive's send, and never the stop: pinned by
//! `tests::should_go_on_or_stop_when_the_link_takes_no_ask`. A held host is asked by
//! `tests::should_ask_a_held_host_for_its_capacity_when_no_newer_report_comes` and, since a hold
//! that begins wakes the loop, soon:
//! `tests::should_ask_ten_seconds_after_the_hold_began_when_the_loop_was_waiting`. The daemon's own
//! loops are driven by `tests/daemon.rs::should_ask_a_held_host_when_its_data_plane_reports_nothing_more`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use mayfly_control::delivery::SinkConfig;
use mayfly_control::holds::{self, HoldWatch};
use mayfly_control::inventories::Inventories;
use mayfly_control::journal::Journal;
use mayfly_control::projection::ProjectionStore;
use mayfly_control::projection::views::PendingEffectRow;
use mayfly_control::quarantine::Escalation;
use mayfly_control::reconciler::Reconciler;
use mayfly_control::store::{AggregateStore, Clock, Rng, StoreNotifier};
use mayfly_control::unknown::{UnknownWatch, ask_again, give_up};
use mayfly_control_domain::attempt::Reobserve;
use mayfly_control_domain::operations::quarantine::{EscalateAfter, EscalationLevel};
use mayfly_domain::{AttemptId, Epoch, HostId, Millis};
use mayfly_protocol::{Directive, DirectiveSink};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::daemon::COARSE;
use crate::supervise::ShutdownSignal;
use crate::tart_folders::{Folders, away};

/// How long after a read could not be asked again it is tried once more.
const ASK_AGAIN_RETRY: Millis = Millis::new(10_000);

/// Who holds hosts after a refusal: the run's [`Reconciler`], or a test's.
pub trait Holder {
    /// Whether it holds `host` now.
    fn holds(&self, host: &HostId) -> bool;
}

impl<J, C, R, N, P> Holder for Reconciler<'_, J, C, R, N, P>
where
    J: Journal,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
    P: ProjectionStore,
{
    fn holds(&self, host: &HostId) -> bool {
        Reconciler::holds(self, host)
    }
}

/// The hold on the host after a refusal, as the loop reads it.
#[derive(Clone, Copy)]
pub struct Hold<'r> {
    /// Who holds it.
    pub holder: &'r (dyn Holder + Sync),
    /// Notified when a hold begins, so that its wait is counted from then.
    pub began: &'r Notify,
}

/// The attempts whose read could not be asked again, or whose VM could not be given up, and why: each is
/// tried again every few seconds, and logged when it begins or its cause changes. Pinned by
/// `tests::should_name_a_refusal_once_when_it_is_met_at_every_turn`.
#[derive(Debug, Default)]
struct Refusals(Mutex<BTreeMap<AttemptId, &'static str>>);

impl Refusals {
    /// Notes that `attempt` was refused for `cause`; whether that is new.
    fn begins(&self, attempt: AttemptId, cause: &'static str) -> bool {
        let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        known.insert(attempt, cause) != Some(cause)
    }

    /// Forgets every attempt but `refused`, the ones this turn met.
    fn keep(&self, refused: &BTreeSet<AttemptId>) {
        let mut known = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        known.retain(|attempt, _| refused.contains(attempt));
    }
}

/// The loop's parts, for one run.
pub struct Attention<'r, J, C, R, N, D> {
    store: &'r AggregateStore<J, C, R, N>,
    epoch: Epoch,
    inventories: &'r Inventories,
    directives: D,
    unknown: UnknownWatch,
    refusals: Refusals,
    /// The Tart folders as the last look found them, and those this run said it could not read.
    folders: Option<&'r (dyn Fn() -> Folders + Sync)>,
    named: Mutex<BTreeSet<PathBuf>>,
    hold: Hold<'r>,
    holds: HoldWatch,
    /// What the watch's monotonic time is counted from.
    began: Instant,
}

impl<'r, J, C, R, N, D> Attention<'r, J, C, R, N, D>
where
    J: Journal + ProjectionStore,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
    D: DirectiveSink,
{
    /// The loop of the run of `epoch`, asking over `directives`, and watching `hold`.
    pub fn new(
        store: &'r AggregateStore<J, C, R, N>,
        epoch: Epoch,
        inventories: &'r Inventories,
        directives: D,
        hold: Hold<'r>,
    ) -> Self {
        Self {
            store,
            epoch,
            inventories,
            directives,
            unknown: UnknownWatch::new(Reobserve::default()),
            refusals: Refusals::default(),
            folders: None,
            named: Mutex::default(),
            hold,
            holds: HoldWatch::default(),
            began: Instant::now(),
        }
    }

    /// The same, naming the folders that `folders` shows while a VM waits for one.
    #[must_use]
    pub fn in_folders(mut self, folders: &'r (dyn Fn() -> Folders + Sync)) -> Self {
        self.folders = Some(folders);
        self
    }

    /// Says of each Tart folder, once a run, that VMs wait for it, if any of `waiting` does: `status`
    /// says which, and since when. Pinned by
    /// `tests::should_name_the_folder_once_a_run_when_a_vm_waits_for_it_for_hours` and
    /// `tests::should_name_each_folder_once_when_a_second_one_goes_away`.
    fn name_the_folders(&self, waiting: &[PendingEffectRow]) {
        let Some(folders) = self.folders.filter(|_| !waiting.is_empty()) else {
            return;
        };
        let folders = folders();
        let mut named = self.named.lock().unwrap_or_else(PoisonError::into_inner);
        for folder in away(&folders) {
            if named.insert(folder.clone()) {
                tracing::warn!(
                    folder = %folder.display(),
                    attempts = waiting.len(),
                    "tart_folder_unread"
                );
            }
        }
    }

    /// Turns until `cancel`; `wanted` is the operator's wish for a listing.
    pub async fn run(&self, wanted: &Notify, cancel: &mut ShutdownSignal) {
        let mut ask = false;
        loop {
            let wait = self.turn(ask, cancel).await;
            ask = tokio::select! {
                () = cancel.cancelled() => return,
                () = wanted.notified() => true,
                () = self.hold.began.notified() => false,
                () = tokio::time::sleep(wait) => false,
            };
        }
    }

    /// One turn, which asks for a listing when the watch or `wanted` does. Returns how long
    /// nothing is due. `cancel` ends only the wait for the link.
    async fn turn(&self, wanted: bool, cancel: &mut ShutdownSignal) -> Duration {
        let escalation = Escalation::new(self.store, self.epoch, EscalateAfter::default());
        let cases = escalation.pass().await.unwrap_or_else(|_| {
            tracing::warn!("quarantine_escalation_failed");
            mayfly_control::quarantine::Escalated::default()
        });
        for raised in &cases.raised {
            let level = match raised.level {
                EscalationLevel::Ticket => "ticket",
                EscalationLevel::Page => "page",
            };
            tracing::error!(
                attempt_id = %raised.attempt_id,
                reason = crate::operator::status::code(&raised.reason),
                level,
                "quarantine_case_escalated"
            );
        }
        let now = self.store.clock().now();
        let effects = self
            .unknown
            .pass(self.store.journal(), now)
            .await
            .unwrap_or_else(|_| {
                tracing::warn!("unknown_effects_unread");
                mayfly_control::unknown::Watched::default()
            });
        self.name_the_folders(&effects.folder_unseen);
        for effect in &effects.newly_limited {
            tracing::error!(
                attempt_id = %effect.attempt_id,
                directive = effect.directive,
                "provider_cannot_answer"
            );
        }
        if effects.ask || wanted {
            let unknown = effects.placements.clone();
            let ask = self.inventories.ask_for(now, self.epoch, unknown);
            if !self.sent(ask, cancel).await {
                tracing::warn!("inventory_request_not_sent");
            }
        }
        let mut retry = None;
        let mut refused = BTreeSet::new();
        for read in &effects.again {
            match ask_again(self.store, self.epoch, read).await {
                Ok(()) => {}
                Err(cause) => {
                    refused.insert(read.attempt_id);
                    if self.refusals.begins(read.attempt_id, cause) {
                        tracing::warn!(attempt_id = %read.attempt_id, cause, "read_not_asked_again");
                    }
                    retry = Some(ASK_AGAIN_RETRY.get());
                }
            }
        }
        for read in &effects.spent {
            match give_up(self.store, self.epoch, read).await {
                Ok(true) => tracing::warn!(
                    attempt_id = %read.attempt_id,
                    questions = read.questions,
                    "verification_given_up"
                ),
                Ok(false) => {}
                Err(cause) => {
                    refused.insert(read.attempt_id);
                    if self.refusals.begins(read.attempt_id, cause) {
                        tracing::warn!(attempt_id = %read.attempt_id, cause, "verification_not_given_up");
                    }
                    retry = Some(ASK_AGAIN_RETRY.get());
                }
            }
        }
        self.refusals.keep(&refused);
        let held = self.hold.holder.holds(self.inventories.host());
        let elapsed = u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX);
        let since_began = Millis::new(elapsed);
        let hold = self.holds.turn(held, since_began);
        if hold.ask {
            let ask = holds::ask(self.inventories.host(), self.epoch, now);
            if !self.sent(ask, cancel).await {
                tracing::warn!("capacity_request_not_sent");
            }
        }
        let left = |due: Option<Millis>, now: Millis| Some(due?.get().saturating_sub(now.get()));
        let due = [
            left(cases.next_due, now),
            left(effects.next_due, now),
            left(hold.next_due, since_began),
            retry,
        ];
        due.into_iter().flatten().min().map_or(COARSE, |left| {
            Duration::from_millis(left).clamp(Duration::from_secs(1), COARSE)
        })
    }

    /// Sends `ask` within the deadline of any directive's send; `false` when the link took it not.
    /// `cancel` ends the wait, which is no failure.
    async fn sent(&self, ask: Directive, cancel: &mut ShutdownSignal) -> bool {
        let deadline = Duration::from_millis(SinkConfig::default().send.get());
        tokio::select! {
            biased;
            () = cancel.cancelled() => true,
            sent = tokio::time::timeout(deadline, self.directives.send(ask)) => {
                matches!(sent, Ok(Ok(())))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Attention, COARSE, Hold, Holder, Refusals};
    use crate::daemon::GUEST_DEADLINES;
    use crate::details::STOP_GRACE;
    use crate::logging::capture::captured;
    use crate::supervise::Shutdown;
    use crate::tart_folders::Folders;
    use mayfly_control::breaker::BreakerPolicy;
    use mayfly_control::inventories::Inventories;
    use mayfly_control::saga::SagaConfig;
    use mayfly_control::store::{Outcome as Saved, SaveRequest};
    use mayfly_control_domain::attempt::{
        Attempt, AttemptCommand, Fact, Outcome, Phase, RetireReason,
    };
    use mayfly_control_domain::{Actor, Command};
    use mayfly_domain::{AttemptId, CommandId, Deadline, DirectiveId, HostId, Millis, Sample as _};
    use mayfly_protocol::{Directive, DirectiveKind, DirectiveSink, LinkError};
    use mayfly_testkit::attempts::instance;
    use mayfly_testkit::failing::{FailingAttempts, attempt_stream, image};
    use mayfly_testkit::fleet::EPOCH;
    use mayfly_testkit::held::HeldAttempts;
    use mayfly_testkit_shared::poll::within;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;
    use tokio::sync::Notify;
    use tracing::Level;

    /// A host the reconciler does not hold.
    fn free() -> Hold<'static> {
        static NEVER: Notify = Notify::const_new();
        static FREE: Held = Held(AtomicBool::new(false));
        Hold {
            holder: &FREE,
            began: &NEVER,
        }
    }

    /// A holder that holds every host, or none.
    struct Held(AtomicBool);

    impl Holder for Held {
        fn holds(&self, _: &HostId) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }

    /// The directives sent, and a signal at each.
    #[derive(Default)]
    struct Sent(Mutex<Vec<Directive>>, Notify);

    impl DirectiveSink for &Sent {
        async fn send(&self, directive: Directive) -> Result<(), LinkError> {
            self.0
                .lock()
                .unwrap_or_else(|e| panic!("{e}"))
                .push(directive);
            self.1.notify_one();
            Ok(())
        }
    }

    impl Sent {
        fn kinds(&self) -> Vec<DirectiveKind> {
            let sent = self.0.lock().unwrap_or_else(|e| panic!("{e}"));
            sent.iter().map(|d| d.kind.clone()).collect()
        }

        fn ids(&self) -> Vec<DirectiveId> {
            let sent = self.0.lock().unwrap_or_else(|e| panic!("{e}"));
            sent.iter().map(|d| d.directive_id).collect()
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap_or_else(|e| panic!("{e}"))
            .block_on(future)
    }

    #[test]
    fn should_ask_for_one_listing_and_wait_for_what_is_due_when_an_effect_is_unknown() {
        block_on(async {
            // given: two effects unknown for the time of the first ask
            let mut kit = HeldAttempts::new();
            for n in [1, 2] {
                kit.appear(n);
                kit.lose_the_answer(n);
            }
            let sent = Sent::default();
            let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &sent, free());
            let stop = Shutdown::new();
            let mut cancel = stop.signal();

            // when
            let before = attention.turn(false, &mut cancel).await;
            kit.pass_time(Millis::new(120_000));
            let asked = attention.turn(false, &mut cancel).await;
            kit.pass_time(Millis::new(119_000));
            let after = attention.turn(false, &mut cancel).await;

            // then: the wait is bounded by the coarse interval and reaches down to what is due
            assert_eq!(sent.kinds(), [DirectiveKind::ReportInventory]);
            assert_eq!([before, asked], [COARSE; 2]);
            assert_eq!(after, Duration::from_secs(1));
        });
    }

    #[test]
    fn should_issue_a_read_again_once_an_instant_when_it_is_due() {
        block_on(async {
            // given: a verification nobody answered, two minutes ago
            let mut kit = HeldAttempts::new();
            kit.appear(1);
            let unanswered = kit.lose_the_answer(1);
            let sent = Sent::default();
            let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &sent, free());
            let stop = Shutdown::new();
            let mut cancel = stop.signal();
            kit.pass_time(Millis::new(120_000));

            // when
            let _ = attention.turn(false, &mut cancel).await;
            let first = kit.attempt(1).pending;
            let _ = attention.turn(false, &mut cancel).await;
            let unsent = kit.attempt(1).pending;
            let asked = first.map(|p| p.directive_id).unwrap_or(unanswered);
            let deadline = Deadline::after(kit.now(), Millis::new(120_000));
            let actor = Actor::Automation { policy: "relay" };
            let body = AttemptCommand::RecordDirectiveSent {
                directive_id: asked,
                deadline,
            };
            let command = Command::new(CommandId::from_u128(0x5E27), kit.now(), EPOCH, actor, body);
            let attempt = instance(1);
            let recorded = kit
                .store()
                .execute::<Attempt>(SaveRequest::new(&attempt, command))
                .await;
            kit.pass_time(Millis::new(100_000));
            let _ = attention.turn(false, &mut cancel).await;
            let early = kit.attempt(1).pending.map(|p| p.directive_id);
            kit.pass_time(Millis::new(30_000));
            let _ = attention.turn(false, &mut cancel).await;
            let later = kit.attempt(1).pending.map(|p| p.directive_id);

            // then: a new directive, whose outcome is as unknown as the last one's
            assert!(first.is_some_and(|p| p.directive_id != unanswered
                && !p.sent
                && p.outcome != Outcome::InFlight));
            assert_eq!(unsent, first);
            assert!(matches!(recorded, Ok(Saved::Accepted { .. })));
            // unanswered again, it is asked after its own time is over, not before
            assert_eq!(early, Some(asked));
            assert!(later.is_some_and(|id| id != asked));
        });
    }

    #[test]
    fn should_give_a_silent_guest_up_when_its_last_question_ran_out() {
        block_on(async {
            // given: three questions of a verification, none answered, and the last one's time over
            let mut kit = HeldAttempts::new();
            kit.appear(1);
            kit.lose_the_answer(1);
            for _ in 0..2 {
                kit.ask_again_in_vain(1);
            }
            kit.pass_time(Millis::new(10_000));
            let sent = Sent::default();
            let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &sent, free());
            let stop = Shutdown::new();
            let mut cancel = stop.signal();

            // when
            let _ = attention.turn(false, &mut cancel).await;

            // then
            let after = kit.attempt(1);
            assert_eq!(
                (after.phase, after.retire_reason),
                (Phase::Retiring, Some(RetireReason::StageFailed))
            );
            assert_eq!(after.pending, None);
        });
    }

    /// Attempt 1 with a check that began nothing, since its VM's folder could not be read.
    fn waiting_for_its_folder() -> HeldAttempts {
        let mut kit = HeldAttempts::new();
        kit.appear(1);
        let directive_id = DirectiveId::from_u128(0xF01D);
        let deadline = Deadline::after(kit.now(), Millis::new(60_000));
        kit.world.attempt(
            1,
            AttemptCommand::IssueNext {
                directive_id,
                deadline,
            },
        );
        kit.world.observe(1, Fact::NotBegun { directive_id });
        kit
    }

    #[test]
    fn should_name_the_folder_once_a_run_when_a_vm_waits_for_it_for_hours() {
        // given
        let kit = waiting_for_its_folder();
        let sent = Sent::default();
        let stop = Shutdown::new();
        let only = || Folders {
            current: "/vms/tart".into(),
            ..Folders::default()
        };

        // when: two runs, each of three turns an hour apart
        let logged = captured(Level::WARN, || {
            for _ in 0..2 {
                let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &sent, free())
                    .in_folders(&only);
                for _ in 0..3 {
                    kit.pass_time(Millis::new(60 * 60_000));
                    let _ = block_on(attention.turn(false, &mut stop.signal()));
                }
            }
        });

        // then: said once a run, and nothing of the provider
        let said = |what: &str| logged.matches(what).count();
        assert_eq!(said("tart_folder_unread"), 2, "{logged}");
        assert_eq!(said("/vms/tart"), 2, "{logged}");
        assert_eq!(said("provider_cannot_answer"), 0, "{logged}");
    }

    #[test]
    fn should_name_each_folder_once_when_a_second_one_goes_away() {
        // given: a run over three folders, one of them away, then two, then one again
        let kit = waiting_for_its_folder();
        let sent = Sent::default();
        let stop = Shutdown::new();
        let looks = Mutex::new(vec![
            vec!["/old"],
            vec!["/old", "/older"],
            vec!["/old", "/older"],
            vec!["/old"],
        ]);
        let seen = || Folders {
            current: "/now".into(),
            several: true,
            unread: looks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop()
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            ..Folders::default()
        };
        let attention =
            Attention::new(kit.store(), EPOCH, &kit.inventories, &sent, free()).in_folders(&seen);

        // when: a turn for each look, and one after all are back
        let logged = captured(Level::WARN, || {
            for _ in 0..5 {
                kit.pass_time(Millis::new(60_000));
                let _ = block_on(attention.turn(false, &mut stop.signal()));
            }
        });

        // then: one warning for each, none for the folder that reads
        let said = |what: &str| logged.matches(what).count();
        assert_eq!(said("tart_folder_unread"), 2, "{logged}");
        assert_eq!(said("/older"), 1, "{logged}");
        assert_eq!(said("/now"), 0, "{logged}");
    }

    #[test]
    fn should_name_a_refusal_once_when_it_is_met_at_every_turn() {
        // given
        let refusals = Refusals::default();
        let [one, two] = [1, 2].map(AttemptId::from_u128);

        // when: met at two turns, for another cause at the third, not at the fourth, and once more
        let first = [refusals.begins(one, "a"), refusals.begins(two, "a")];
        refusals.keep(&[one, two].into());
        let second = [refusals.begins(one, "a"), refusals.begins(two, "b")];
        refusals.keep(&[two].into());
        let later = [refusals.begins(one, "a"), refusals.begins(two, "b")];

        // then
        assert_eq!(first, [true, true]);
        assert_eq!(second, [false, true]);
        assert_eq!(later, [true, false]);
    }

    #[test]
    fn should_trip_the_breaker_at_the_third_hung_guest_when_the_pool_runs_one_vm() {
        block_on(async {
            // given: the default breaker, and four minutes a round for the delete, the clone and the boot
            const REST: Millis = Millis::new(4 * 60_000);
            let mut w = FailingAttempts::new(3);
            let inventories = Inventories::new(HostId::sample());
            let sent = Sent::default();
            let stop = Shutdown::new();
            let mut cancel = stop.signal();
            let saga = SagaConfig::default();
            let verify = saga.timeouts.verify;
            let export = GUEST_DEADLINES.diagnostics.as_millis();
            let export = Millis::new(u64::try_from(export).unwrap_or(u64::MAX));

            // when: one VM after the other, each guest silent from its first question to its stop
            let mut tripped = Vec::new();
            for n in 1..=3 {
                w.boot(n, image(1));
                let directive_id = w.ask_guest(n, verify);
                w.clock.advance(verify);
                w.clock.advance(saga.reply_grace);
                w.attempt(n, AttemptCommand::RecordDirectiveTimeout { directive_id });
                loop {
                    let attention = Attention::new(&w.store, EPOCH, &inventories, &sent, free());
                    let wait = attention.turn(false, &mut cancel).await.as_millis();
                    let Some(pending) = w.state(n).pending else {
                        break;
                    };
                    if !pending.sent {
                        let _ = w.ask_guest(n, verify);
                    }
                    w.clock
                        .advance(Millis::new(u64::try_from(wait).unwrap_or(u64::MAX)));
                }
                for event in w.stream(&attempt_stream(n)) {
                    let policy = BreakerPolicy::new(&w.store, EPOCH);
                    assert_eq!(w.deliver(&policy, &event), Ok(()));
                }
                tripped.push(w.breaker(&image(1)).tripped_at.is_some());
                for past in [export, STOP_GRACE, REST] {
                    w.clock.advance(past);
                }
            }

            // then
            assert_eq!(tripped, [false, false, true]);
        });
    }

    #[test]
    fn should_ask_when_the_operator_wants_a_listing() {
        block_on(async {
            // given: nothing due
            let kit = HeldAttempts::new();
            let (sent, wanted, stop) = (Sent::default(), Notify::new(), Shutdown::new());
            let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &sent, free());
            let mut cancel = stop.signal();

            // when
            let operator = async {
                wanted.notify_one();
                let asked = within(COARSE * 2, "the ask", sent.1.notified()).await;
                stop.cancel();
                asked
            };
            let ((), asked) = tokio::join!(attention.run(&wanted, &mut cancel), operator);

            // then
            assert_eq!(asked, Ok(()));
            assert_eq!(sent.kinds(), [DirectiveKind::ReportInventory]);
        });
    }

    #[test]
    fn should_ask_a_held_host_for_its_capacity_when_no_newer_report_comes() {
        block_on(async {
            // given: the reconciler holds the host, and nothing else is due
            let kit = HeldAttempts::new();
            let (sent, held) = (Sent::default(), Held(AtomicBool::new(true)));
            let began = Notify::new();
            let hold = Hold {
                holder: &held,
                began: &began,
            };
            let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &sent, hold);
            let stop = Shutdown::new();
            let mut cancel = stop.signal();

            // when: the wait passes twice, the wall clock hardly moving, then the hold ends
            let first = attention.turn(false, &mut cancel).await;
            tokio::time::advance(Duration::from_secs(10)).await;
            let second = attention.turn(false, &mut cancel).await;
            kit.pass_time(Millis::new(1));
            tokio::time::advance(Duration::from_secs(20)).await;
            let _ = attention.turn(false, &mut cancel).await;
            held.0.store(false, Ordering::Relaxed);
            tokio::time::advance(COARSE).await;
            let free = attention.turn(false, &mut cancel).await;

            // then: two asks, each its own directive
            assert_eq!(
                sent.kinds(),
                [DirectiveKind::ReportCapacity, DirectiveKind::ReportCapacity]
            );
            let ids = sent.ids();
            assert_ne!(ids[0], ids[1]);
            assert_eq!(
                [first, second, free],
                [Duration::from_secs(10), Duration::from_secs(20), COARSE]
            );
        });
    }

    #[test]
    fn should_ask_ten_seconds_after_the_hold_began_when_the_loop_was_waiting() {
        block_on(async {
            // given: the loop waits, nothing due, and the host becomes held
            let kit = HeldAttempts::new();
            let (sent, held) = (Sent::default(), Held(AtomicBool::new(false)));
            let began = Notify::new();
            let hold = Hold {
                holder: &held,
                began: &began,
            };
            let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &sent, hold);
            let (wanted, stop) = (Notify::new(), Shutdown::new());
            let mut cancel = stop.signal();

            // when
            let script = async {
                tokio::task::yield_now().await;
                held.0.store(true, Ordering::Relaxed);
                began.notify_one();
                let asked = within(COARSE / 2, "the ask", sent.1.notified()).await;
                stop.cancel();
                asked
            };
            let ((), asked) = tokio::join!(attention.run(&wanted, &mut cancel), script);

            // then: long before the loop's own interval
            assert_eq!(asked, Ok(()));
            assert_eq!(sent.kinds(), [DirectiveKind::ReportCapacity]);
        });
    }

    /// A link whose data plane reads nothing: it takes no ask, and signals each one.
    #[derive(Default)]
    struct Full(Notify);

    impl DirectiveSink for &Full {
        async fn send(&self, _: Directive) -> Result<(), LinkError> {
            self.0.notify_one();
            std::future::pending().await
        }
    }

    #[test]
    fn should_go_on_or_stop_when_the_link_takes_no_ask() {
        block_on(async {
            // given
            let kit = HeldAttempts::new();
            let (full, wanted, stop) = (Full::default(), Notify::new(), Shutdown::new());
            let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &full, free());
            let mut cancel = stop.signal();

            // when: one ask waits out its deadline, and the stop comes while the next one waits
            let went_on = within(COARSE, "a turn", attention.turn(true, &mut cancel)).await;
            let first = within(COARSE, "the first ask", full.0.notified()).await;
            wanted.notify_one();
            let second = Duration::from_secs(1);
            let stopping = async {
                let asked = within(COARSE, "the ask", full.0.notified()).await;
                stop.cancel();
                asked
            };
            let run = within(second, "the stop", attention.run(&wanted, &mut cancel));
            let (ended, asked) = tokio::join!(run, stopping);

            // then: the stop did not wait for the send's deadline
            assert_eq!(went_on, Ok(COARSE));
            assert_eq!((first, asked), (Ok(()), Ok(())));
            assert_eq!(ended, Ok(()));
        });
    }
}
