//! The watch over effects of unknown outcome (P19, `doc/domain-model.md` §7; CP-06, ADR 0025):
//! it asks for a listing at `T_u1` and then at gaps that grow to a bound, for ever, and from
//! `T_u2` reports the effect as one the provider cannot answer.
//!
//! **It never resolves anything.** [`UnknownWatch::pass`] reads the `pending_effects` projection and
//! writes nothing: what answers an effect is an observation through the inbox (I10), and until then the
//! attempt keeps waiting and its lease keeps its slot (pinned by
//! `tests/store/unknown.rs::should_hold_the_slot_and_report_when_the_provider_cannot_answer`).
//!
//! **Bounded, and safe to lose.** The asks due are a function of the journaled instant the
//! outcome became unknown ([`asks_at`]); how many were made is memory, so a new run asks at most
//! once more than one that went on (pinned by
//! `tests/store/unknown.rs::should_ask_once_more_when_a_run_restarts`). One listing answers for
//! every effect, so a pass asks once however many are due.
//!
//! **A read is asked again itself** (CP-17). No listing says how a verification or an export of
//! diagnostics ended, and asking either twice does nothing twice. So at the same instants, once the
//! last question's deadline and the reply grace are over, a pass names it in [`Watched::again`] and
//! [`ask_again`] issues it as a new directive. That resolves nothing either: the outcome stays
//! unknown until the new one is answered, and there is no last time (pinned by
//! `tests/store/unknown.rs::should_ask_a_verification_again_for_ever_when_the_guest_never_answers`).
//!
//! It runs in safe mode too: a listing changes nothing. Unknown placements are P17's
//! (`crate::placement`), which reads the same listings.
//!
//! The model is `formal/quarantine.qnt` (`watches`).

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptRejection, DirectiveTag, Reobserve, asks_at, provider_limited,
};
use mayfly_control_domain::{Actor, Command};
use mayfly_domain::{AttemptId, Deadline, Epoch, Millis};

use crate::journal::Journal;
use crate::projection::ProjectionStore;
use crate::projection::views::{PendingEffectRow, tag_code};
use crate::queries::{self, QueryError};
use crate::saga::{SagaConfig, again_of, directive_of};
use crate::store::{AggregateStore, Clock, Outcome, Rng, SaveRequest, StoreNotifier};

/// What one pass found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Watched {
    /// Whether a listing is to be asked for now.
    pub ask: bool,
    /// The reads to ask again now, each with [`ask_again`]; named by every pass until
    /// [`UnknownWatch::asked_again`] says that it was.
    pub again: Vec<PendingEffectRow>,
    /// The effects that crossed `T_u2` since the pass before: to be raised once.
    pub newly_limited: Vec<PendingEffectRow>,
    /// When the next ask or report is due.
    pub next_due: Option<Millis>,
}

/// The effects of `rows` the provider has not answered for `T_u2`, as `now` has it.
#[must_use]
pub fn limited(rows: &[PendingEffectRow], pace: Reobserve, now: Millis) -> Vec<&PendingEffectRow> {
    rows.iter()
        .filter(|row| {
            row.unknown_since
                .is_some_and(|since| provider_limited(pace, age(since, now)))
        })
        .collect()
}

const fn age(since: Millis, now: Millis) -> Millis {
    Millis::new(now.get().saturating_sub(since.get()))
}

#[derive(Debug, Clone, Copy, Default)]
struct Seen {
    since: Millis,
    asks: u64,
    /// The asks answered by a new directive of the read.
    reads: u64,
    limited: bool,
}

/// The read a row waits on, if it is one.
fn read(row: &PendingEffectRow) -> Option<DirectiveTag> {
    [DirectiveTag::VerifyGuest, DirectiveTag::ExportDiagnostics]
        .into_iter()
        .find(|tag| tag_code(*tag) == row.directive)
}

/// The watch of one run.
#[derive(Debug)]
pub struct UnknownWatch {
    pace: Reobserve,
    /// By attempt, since one directive at most is pending on each, and a read asked again is a new
    /// one of the same silence.
    seen: Mutex<BTreeMap<AttemptId, Seen>>,
}

impl UnknownWatch {
    /// A watch at `pace` that has asked for nothing.
    #[must_use]
    pub const fn new(pace: Reobserve) -> Self {
        Self {
            pace,
            seen: Mutex::new(BTreeMap::new()),
        }
    }

    /// Looks at every effect of unknown outcome. The caller sends the ask; one that is lost is
    /// made up for by the next.
    ///
    /// # Errors
    /// [`QueryError`].
    pub async fn pass<P: ProjectionStore>(
        &self,
        reads: &P,
        now: Millis,
    ) -> Result<Watched, QueryError> {
        let (rows, _) = queries::pending_effects(reads).await?;
        let mut before = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let mut after = BTreeMap::new();
        let mut out = Watched::default();
        for row in rows {
            let Some(since) = row.unknown_since else {
                continue;
            };
            let age = age(since, now);
            let seen = before
                .get(&row.attempt_id)
                .copied()
                .filter(|seen| seen.since == since)
                .unwrap_or_default();
            let asks = asks_at(self.pace, age);
            let is_limited = provider_limited(self.pace, age);
            let next = if is_limited {
                asks.next
            } else {
                asks.next.min(self.pace.alert)
            };
            let next = Millis::new(since.get().saturating_add(next.get()));
            out.ask |= asks.due > seen.asks;
            out.next_due = Some(out.next_due.map_or(next, |due| due.min(next)));
            if read(&row).is_some() && row.sent && asks.due > seen.reads {
                let over =
                    Deadline::after(row.deadline.instant(), SagaConfig::default().reply_grace)
                        .instant();
                if over <= now {
                    out.again.push(row.clone());
                } else {
                    out.next_due = out.next_due.map(|due| due.min(over));
                }
            }
            after.insert(
                row.attempt_id,
                Seen {
                    since,
                    reads: seen.reads,
                    asks: asks.due.max(seen.asks),
                    limited: is_limited,
                },
            );
            if is_limited && !seen.limited {
                out.newly_limited.push(row);
            }
        }
        *before = after;
        Ok(out)
    }

    /// `row`, named in [`Watched::again`], was asked again: not before its next instant once more.
    pub fn asked_again(&self, row: &PendingEffectRow, now: Millis) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if let (Some(seen), Some(since)) = (seen.get_mut(&row.attempt_id), row.unknown_since) {
            seen.reads = asks_at(self.pace, age(since, now)).due;
        }
    }
}

/// The watch's name: the actor of its commands.
pub const UNKNOWN_WATCH: &str = "unknown_watch";

/// Issues `row`, a read nobody answered, as a new directive under run epoch `epoch`. `Ok` too when it
/// was answered or asked again in the meantime.
///
/// # Errors
/// Why it could not be decided now: the caller tries again later.
pub async fn ask_again<J: Journal, C: Clock, R: Rng, N: StoreNotifier>(
    store: &AggregateStore<J, C, R, N>,
    epoch: Epoch,
    row: &PendingEffectRow,
) -> Result<(), &'static str> {
    let tag = read(row).ok_or("no_read")?;
    let command_id = again_of(row.directive_id);
    // counted from the last deadline, so that a repeat is the same command; the relay gives the
    // directive its own when it sends it
    let timeout = SagaConfig::default().timeouts.timeout(tag);
    let body = AttemptCommand::AskAgain {
        unanswered: row.directive_id,
        directive_id: directive_of(command_id),
        deadline: Deadline::after(row.deadline.instant(), timeout),
    };
    let actor = Actor::Automation {
        policy: UNKNOWN_WATCH,
    };
    let command = Command::new(command_id, store.clock().now(), epoch, actor, body);
    let instance = row.attempt_id.to_string();
    match store
        .execute::<Attempt>(SaveRequest::new(&instance, command))
        .await
    {
        Ok(
            Outcome::Accepted { .. }
            | Outcome::Refused {
                rejection: AttemptRejection::DirectiveNotPending,
                ..
            },
        ) => Ok(()),
        Ok(Outcome::Refused { .. }) => Err("ask_again_refused"),
        Err(error) if error.is_retryable() => Err("conflict"),
        Err(_) => Err("save_failed"),
    }
}
