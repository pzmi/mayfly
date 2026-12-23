//! The loop that keeps what needs a person in sight (CP-06): the escalation of quarantine cases
//! (P16) and the watch over effects of unknown outcome (P19), with the listings the watch and
//! the operator ask for.
//!
//! One loop, from recovery on and in safe mode too, since it acts on no VM: each turn passes
//! both, asks for at most one listing, and waits for what is due next, at most
//! [`crate::daemon::COARSE`]. It reads projections, so it needs no kick: an escalation is hours
//! away, and an unknown outcome waits minutes for its first ask. Pinned by
//! `tests::should_ask_for_one_listing_and_wait_for_what_is_due_when_an_effect_is_unknown` and
//! `should_ask_when_the_operator_wants_a_listing`. A link that takes no ask holds a turn for the
//! deadline of any directive's send, and never the stop: pinned by
//! `tests::should_go_on_or_stop_when_the_link_takes_no_ask`.

use std::time::Duration;

use mayfly_control::delivery::SinkConfig;
use mayfly_control::inventories::Inventories;
use mayfly_control::journal::Journal;
use mayfly_control::projection::ProjectionStore;
use mayfly_control::quarantine::Escalation;
use mayfly_control::store::{AggregateStore, Clock, Rng, StoreNotifier};
use mayfly_control::unknown::UnknownWatch;
use mayfly_control_domain::attempt::Reobserve;
use mayfly_control_domain::operations::quarantine::{EscalateAfter, EscalationLevel};
use mayfly_domain::Epoch;
use mayfly_protocol::DirectiveSink;
use tokio::sync::Notify;

use crate::daemon::COARSE;
use crate::supervise::ShutdownSignal;

/// The loop's parts, for one run.
pub struct Attention<'r, J, C, R, N, D> {
    store: &'r AggregateStore<J, C, R, N>,
    epoch: Epoch,
    inventories: &'r Inventories,
    directives: D,
    unknown: UnknownWatch,
}

impl<'r, J, C, R, N, D> Attention<'r, J, C, R, N, D>
where
    J: Journal + ProjectionStore,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
    D: DirectiveSink,
{
    /// The loop of the run of `epoch`, asking over `directives`.
    pub fn new(
        store: &'r AggregateStore<J, C, R, N>,
        epoch: Epoch,
        inventories: &'r Inventories,
        directives: D,
    ) -> Self {
        Self {
            store,
            epoch,
            inventories,
            directives,
            unknown: UnknownWatch::new(Reobserve::default()),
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
        for effect in &effects.newly_limited {
            tracing::error!(
                attempt_id = %effect.attempt_id,
                directive = effect.directive,
                "provider_cannot_answer"
            );
        }
        if effects.ask || wanted {
            let ask = self.inventories.ask(now, self.epoch);
            let deadline = Duration::from_millis(SinkConfig::default().send.get());
            tokio::select! {
                biased;
                () = cancel.cancelled() => {}
                sent = tokio::time::timeout(deadline, self.directives.send(ask)) => {
                    if !matches!(sent, Ok(Ok(()))) {
                        tracing::warn!("inventory_request_not_sent");
                    }
                }
            }
        }
        let due = [cases.next_due, effects.next_due]
            .into_iter()
            .flatten()
            .min();
        due.map_or(COARSE, |due| {
            Duration::from_millis(due.get().saturating_sub(now.get()))
                .clamp(Duration::from_secs(1), COARSE)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Attention, COARSE};
    use crate::supervise::Shutdown;
    use mayfly_domain::Millis;
    use mayfly_protocol::{Directive, DirectiveKind, DirectiveSink, LinkError};
    use mayfly_testkit::fleet::EPOCH;
    use mayfly_testkit::held::HeldAttempts;
    use mayfly_testkit_shared::poll::within;
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::Notify;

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
            let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &sent);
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
    fn should_ask_when_the_operator_wants_a_listing() {
        block_on(async {
            // given: nothing due
            let kit = HeldAttempts::new();
            let (sent, wanted, stop) = (Sent::default(), Notify::new(), Shutdown::new());
            let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &sent);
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
            let attention = Attention::new(kit.store(), EPOCH, &kit.inventories, &full);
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
