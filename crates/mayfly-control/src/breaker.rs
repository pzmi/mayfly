//! The breaker policy (P15, `doc/domain-model.md` §7; CP-06): each attempt that failed is
//! counted once on its pool, under its image digest, as `CountAttemptFailure`; the pool trips
//! the digest's breaker at its threshold inside its window (I27), which closes its terms (P4).
//! Only an operator closes a tripped breaker (`mayfly pool reset-breaker`).
//!
//! **What counts** is read from the attempt's own stream, up to the event delivered, by the pure
//! [`mayfly_control_domain::pool::first_failure`]: the attempt's first pool failure and nothing
//! after it. An unbound exit, and a launch whose outcome stayed unknown, count only when the
//! attempt's registration knows no job. That is read once `AttemptRetired` is delivered, which
//! follows the deregistration, so the registration is settled and a redelivery reads the same
//! answer; a job read later is refused `terminal` (pinned by
//! `tests/store/breaker.rs::should_refuse_a_late_job_when_the_unknown_launch_was_counted`). A job whose start **and**
//! completion were both lost is therefore counted: nothing in the journal tells it apart.
//!
//! **A durable consumer** of attempt streams ([`Consumer`]): a crash between the count and the
//! checkpoint delivers the event again, and the command's id, derived from the event's, is
//! answered by its receipt, after an operator's reset too (pinned by
//! `tests/store/breaker.rs::should_count_once_when_a_failure_is_delivered_again_after_a_reset`).
//! The failure's instant is the event's `recorded_at`, never the delivery's, so a restart that
//! catches up counts failures where they happened (pinned by
//! `should_count_by_the_time_of_the_failure_when_the_delivery_comes_late`). One already more
//! than the pool's window old when it is read does not count (owner, 2026-12-23), so the first
//! start over an old journal trips nothing (pinned by
//! `should_not_trip_when_the_failures_are_read_long_after_they_happened`). The first answer is
//! final: its receipt answers every redelivery, however old the failure is by then or wherever
//! the clock went (pinned by `should_keep_the_first_answer_when_the_clock_moves_before_a_redelivery`).
//! Streams come in no
//! order of time; the pool measures its window from the newest failure it knows.
//!
//! **It touches no VM** and runs in safe mode too: it writes one event on the pool, which can
//! only close admission.
//!
//! The model is `formal/breaker.qnt`; `mayfly-conformance`'s `breaker` driver runs this consumer.

use mayfly_control_domain::attempt::{Attempt, AttemptEvent};
use mayfly_control_domain::pool::{FailureCause, Pool, PoolCommand, PoolRejection, first_failure};
use mayfly_control_domain::registration::RunnerRegistration;
use mayfly_control_domain::{Actor, Aggregate, Command, DomainEvent as _};
use mayfly_domain::{CommandId, Epoch, EventId};

use crate::delivery::{Consumer, ConsumerError, Delivery};
use crate::ids::derive;
use crate::journal::{Journal, RecordedEvent};
use crate::store::{
    AggregateStore, Clock, Outcome, Rng, SaveError, SaveRequest, StoreNotifier, decode_event,
};

/// The policy's name: the delivery ledger's consumer and the actor of its commands.
pub const BREAKER_POLICY: &str = "breaker_policy";

const ID_DOMAIN: &[u8] = b"mayfly-breaker-policy-v1\n";

/// The id of the `CountAttemptFailure` for the failure recorded as `event_id`: one per failure.
#[must_use]
pub fn count_of(event_id: EventId) -> CommandId {
    CommandId::from_u128(derive(ID_DOMAIN, &[&event_id.as_u128().to_be_bytes()]))
}

/// The breaker policy over an [`AggregateStore`], issuing under one run's epoch.
pub struct BreakerPolicy<'s, J, C, R, N> {
    store: &'s AggregateStore<J, C, R, N>,
    run_epoch: Epoch,
}

impl<J, C, R, N> std::fmt::Debug for BreakerPolicy<'_, J, C, R, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BreakerPolicy")
            .field("run_epoch", &self.run_epoch)
            .finish_non_exhaustive()
    }
}

/// Whether an event of this type can be a pool failure: the rest pass without a read.
fn may_fail(event: &RecordedEvent) -> bool {
    use mayfly_control_domain::attempt::{
        AttemptBackedOff, AttemptRetired, GuestRejected, VmVanished,
    };
    [
        AttemptBackedOff::EVENT_TYPE,
        AttemptRetired::EVENT_TYPE,
        GuestRejected::EVENT_TYPE,
        VmVanished::EVENT_TYPE,
    ]
    .contains(&event.kind.event_type.as_str())
}

/// Whether a failure of this cause is one only while no job of the runner is known.
const fn needs_no_job(cause: FailureCause) -> bool {
    match cause {
        FailureCause::UnboundExit | FailureCause::LaunchUnknown => true,
        FailureCause::StageFailed
        | FailureCause::LaunchFailed
        | FailureCause::GuestRejected
        | FailureCause::VmVanished => false,
    }
}

impl<'s, J: Journal, C: Clock, R: Rng, N: StoreNotifier> BreakerPolicy<'s, J, C, R, N> {
    /// A policy over `store`, issuing under `run_epoch`.
    pub const fn new(store: &'s AggregateStore<J, C, R, N>, run_epoch: Epoch) -> Self {
        Self { store, run_epoch }
    }

    /// The attempt's events from its first through `event`.
    async fn history(&self, event: &RecordedEvent) -> Result<Vec<AttemptEvent>, ConsumerError> {
        self.store
            .journal()
            .read_stream(&event.stream, None, Some(event.revision))
            .await
            .map_err(|_| ConsumerError::new("attempt_unreadable"))?
            .iter()
            .map(decode_event::<AttemptEvent>)
            .collect::<Result<_, _>>()
            .map_err(|_| ConsumerError::new("attempt_unreadable"))
    }

    /// Whether the registration of attempt `instance` knows a job of its runner.
    async fn job_known(&self, instance: &str) -> Result<bool, ConsumerError> {
        self.store
            .load::<RunnerRegistration>(instance)
            .await
            .map(|registration| registration.request_id.is_some() || registration.result.is_some())
            .map_err(|_| ConsumerError::new("registration_unreadable"))
    }
}

impl<J: Journal, C: Clock, R: Rng, N: StoreNotifier> Consumer for BreakerPolicy<'_, J, C, R, N> {
    const NAME: &'static str = BREAKER_POLICY;

    /// Counts the event when it is its attempt's first pool failure. A pool that is not
    /// configured or is decommissioned refuses the count, which is then handled; a run epoch the
    /// pool has moved past leaves it to the newer run, with nothing recorded. Pinned by
    /// `tests/store/breaker.rs::should_trip_the_breaker_when_two_vms_vanish_inside_the_window`,
    /// `should_handle_the_failure_when_the_pool_is_decommissioned` and
    /// `should_leave_the_failure_to_the_newer_run_when_the_pool_moved_past_this_one`.
    async fn handle(&self, delivery: Delivery<'_>) -> Result<(), ConsumerError> {
        let event = delivery.event;
        let Some(instance) = event.stream.as_str().strip_prefix("attempt-") else {
            return Ok(());
        };
        if !may_fail(event) {
            return Ok(());
        }
        let history = self.history(event).await?;
        let mut failure = first_failure(&history, false);
        if failure.is_some_and(|f| needs_no_job(f.cause)) && self.job_known(instance).await? {
            failure = first_failure(&history, true);
        }
        let Some(failure) = failure.filter(|f| f.at + 1 == history.len()) else {
            return Ok(());
        };
        let state = history.iter().fold(Attempt::initial(), Attempt::evolve);
        let Some(identity) = state.identity else {
            return Ok(());
        };
        // read first: a refusal's receipt answers the same command id while the pool's stream
        // stands still, so a stale refusal saved here would answer the newer run too
        let pool = self
            .store
            .load::<Pool>(identity.pool.as_str())
            .await
            .map_err(|_| ConsumerError::new("pool_unreadable"))?;
        if pool.epoch > self.run_epoch {
            return Err(ConsumerError::new("stale_run"));
        }
        let command = Command::new(
            count_of(event.event_id),
            self.store.clock().now(),
            self.run_epoch,
            Actor::Automation {
                policy: BREAKER_POLICY,
            },
            PoolCommand::CountAttemptFailure {
                attempt_id: identity.attempt_id,
                digest: identity.image_digest,
                stage: failure.stage,
                at: event.recorded_at,
            },
        );
        match self
            .store
            .execute::<Pool>(SaveRequest::new(&identity.pool, command))
            .await
        {
            Ok(Outcome::Refused {
                rejection: PoolRejection::StaleRun,
                ..
            }) => Err(ConsumerError::new("stale_run")),
            Ok(Outcome::Accepted { .. } | Outcome::Refused { .. })
            | Err(SaveError::CommandIdReused { .. }) => Ok(()),
            Err(error) if error.is_retryable() => Err(ConsumerError::new("conflict")),
            Err(_) => Err(ConsumerError::new("save_failed")),
        }
    }
}
