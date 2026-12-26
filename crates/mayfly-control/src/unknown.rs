//! The watch over effects of unknown outcome (P19, `doc/domain-model.md` §7; CP-06, ADR 0025):
//! it asks for a listing at `T_u1` and then at gaps that grow to a bound, for ever, and from
//! `T_u2` reports the effect as one the provider cannot answer.
//!
//! **It never says how an effect ended.** [`UnknownWatch::pass`] reads the `pending_effects` projection and
//! writes nothing: what answers an effect is an observation through the inbox (I10), and until then the
//! attempt keeps waiting and its lease keeps its slot (pinned by
//! `tests/store/unknown.rs::should_hold_the_slot_and_report_when_the_provider_cannot_answer`).
//!
//! **Bounded, and safe to lose.** The asks due are a function of the journaled instant the
//! outcome became unknown ([`asks_at`]); how many listings were asked for is memory, so a new run asks
//! for at most one more than one that went on (pinned by
//! `tests/store/unknown.rs::should_ask_once_more_when_a_run_restarts`). One listing answers for
//! every effect, so a pass asks once however many are due.
//!
//! **A read is asked again itself** (CP-17). No listing says how a verification or an export of
//! diagnostics ended, and asking either twice does nothing twice. So at the same instants, once the
//! last question's deadline and the reply grace are over, a pass names it in [`Watched::again`] and
//! [`ask_again`] issues it as a new directive. That resolves nothing either: the outcome stays
//! unknown until the new one is answered. When the last one was asked is read from its deadline, so a
//! restart neither hastens the next nor delays it (pinned by
//! `tests/store/unknown.rs::should_give_a_vm_up_at_the_same_pace_when_mayfly_restarts_in_between`).
//!
//! **A verification is given up** (CP-17; owner, 2026-12-25) once [`QUESTIONS`] of them were carried out
//! and stayed unanswered: a pass names it in [`Watched::spent`], and [`give_up`] retires the attempt, whose
//! VM is stopped and deleted with proof. That the guest cannot be reached stays all that is known: no
//! outcome is recorded. An export has no such end: its data plane answers "lost" by itself (pinned by
//! `tests/store/unknown.rs::should_give_the_vm_up_after_the_third_question_when_the_guest_never_answers`
//! and `should_ask_an_export_again_for_ever_when_nobody_answers`).
//!
//! **An image directive of unknown outcome is asked for at the same pace** (CP-26): it is settled by
//! the answer to an ask made after it became unknown, so without one nothing would settle it within
//! its run. A listing that settled nothing is followed by the next ask. It is reported by the
//! placement's own status, never as an effect the provider cannot answer. Pinned by
//! `tests/store/unknown.rs::should_ask_for_a_placement_when_its_outcome_is_unknown`.
//!
//! It runs in safe mode too: a listing changes nothing, and asking or giving up is only recorded (an
//! attempt this run did not adopt yet refuses both). Unknown placements are settled
//! by P17 (`crate::placement`), which reads the same listings.
//!
//! The model is `formal/quarantine.qnt` (`watches`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptRejection, DirectiveTag, QUESTIONS, Reobserve, asks_at,
    provider_limited,
};
use mayfly_control_domain::{Actor, Command};
use mayfly_domain::{AttemptId, CommandId, Deadline, DirectiveId, Epoch, Millis};

use crate::journal::Journal;
use crate::projection::ProjectionStore;
use crate::projection::views::{PendingEffectRow, Placements, tag_code};
use crate::queries::{self, QueryError};
use crate::saga::{SagaConfig, again_of, directive_of, given_up_of};
use crate::store::{AggregateStore, Clock, Outcome, Rng, SaveRequest, StoreNotifier};

/// What one pass found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Watched {
    /// Whether a listing is to be asked for now.
    pub ask: bool,
    /// The reads to ask again now, each with [`ask_again`]; named by every pass until it was.
    pub again: Vec<PendingEffectRow>,
    /// The verifications whose last question went unanswered, each to be given up now with
    /// [`give_up`]; named by every pass until it was.
    pub spent: Vec<PendingEffectRow>,
    /// The image directives of unknown outcome: what a listing asked for now settles
    /// (`crate::inventories::Inventories::ask_for`).
    pub placements: BTreeSet<DirectiveId>,
    /// The effects that crossed `T_u2` since the pass before: to be raised once.
    pub newly_limited: Vec<PendingEffectRow>,
    /// The effects whose attempt waits for its Tart folder (CP-35), in every pass.
    pub folder_unseen: Vec<PendingEffectRow>,
    /// When the next ask or report is due.
    pub next_due: Option<Millis>,
}

/// The effects of `rows` the provider has not answered for `T_u2`, as `now` has it. One whose attempt waits
/// for its Tart folder is not among them: the provider was asked nothing, and `status` names the folder
/// instead (CP-35). Pinned by
/// `tests/store/unknown.rs::should_report_the_folder_and_no_silent_provider_when_a_folder_stays_away`.
#[must_use]
pub fn limited(rows: &[PendingEffectRow], pace: Reobserve, now: Millis) -> Vec<&PendingEffectRow> {
    rows.iter()
        .filter(|row| !row.folder_unseen)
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
    asked: Asked,
    limited: bool,
}

/// What this run asked for one effect: how many listings, and when the latest.
#[derive(Debug, Clone, Copy, Default)]
struct Asked {
    asks: u64,
    last: Option<Millis>,
}

impl Asked {
    /// Whether an effect unknown since `since` is due an ask at `now`, when it is next, and what was asked
    /// once this one is made. The pace counts from `since`, and a clock that was set back would stop it for as
    /// long as it went back: then the time since the latest ask counts, by this clock. Pinned by
    /// `tests/store/unknown.rs::should_ask_on_when_the_clock_was_set_back`.
    fn at(self, pace: Reobserve, since: Millis, now: Millis) -> (bool, Millis, Self) {
        let asks = asks_at(pace, age(since, now));
        let longest = pace.longest_gap.get();
        let is_late = self.last.map_or(now < since, |last| {
            now < last || last.get().saturating_add(longest) <= now.get()
        });
        let ask = asks.due > self.asks || is_late;
        let made = Self {
            asks: asks.due.max(self.asks),
            last: if ask { Some(now) } else { self.last },
        };
        let by_pace = since.get().saturating_add(asks.next.get());
        let next = made.last.map_or(by_pace, |last| {
            by_pace.min(last.get().saturating_add(longest))
        });
        (ask, Millis::new(next), made)
    }
}

/// The read a row waits on, if it is one.
fn read(row: &PendingEffectRow) -> Option<DirectiveTag> {
    [DirectiveTag::VerifyGuest, DirectiveTag::ExportDiagnostics]
        .into_iter()
        .find(|tag| tag_code(*tag) == row.directive)
}

/// What is to be done about a read nobody answered.
enum Read {
    /// Nothing before this instant.
    Wait(Millis),
    /// Asked again.
    Again,
    /// Given up.
    Spent,
}

/// What `row`'s read `tag`, unknown since `since`, needs at `now`; `None` while the last question was
/// not sent. The relay gives a question its time when it sends it, so its deadline says when it was
/// asked. A question waits for the later of its pace and the last answer's grace, so that no pass is woken
/// for nothing. Pinned by
/// `tests/store/unknown.rs::should_wait_for_the_later_of_pace_and_deadline_when_a_read_went_unanswered`.
fn next_of(
    pace: Reobserve,
    row: &PendingEffectRow,
    tag: DirectiveTag,
    since: Millis,
    now: Millis,
) -> Option<Read> {
    if !row.sent {
        return None;
    }
    let config = SagaConfig::default();
    let over = Deadline::after(row.deadline.instant(), config.reply_grace).instant();
    let (until, then) = if tag == DirectiveTag::VerifyGuest && row.questions >= QUESTIONS {
        (over, Read::Spent)
    } else {
        let asked = age(config.timeouts.timeout(tag), row.deadline.instant());
        let due = asks_at(pace, age(since, asked)).next;
        let due = Millis::new(since.get().saturating_add(due.get()));
        (over.max(due), Read::Again)
    };
    Some(if until > now { Read::Wait(until) } else { then })
}

/// The watch of one run.
#[derive(Debug)]
pub struct UnknownWatch {
    pace: Reobserve,
    /// By attempt, since one directive at most is pending on each, and a read asked again is a new
    /// one of the same silence.
    seen: Mutex<BTreeMap<AttemptId, Seen>>,
    /// The asks made for each image directive.
    asked: Mutex<BTreeMap<DirectiveId, Asked>>,
}

impl UnknownWatch {
    /// A watch at `pace` that has asked for nothing.
    #[must_use]
    pub const fn new(pace: Reobserve) -> Self {
        Self {
            pace,
            seen: Mutex::new(BTreeMap::new()),
            asked: Mutex::new(BTreeMap::new()),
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
        let placements = queries::all_rows::<Placements, P>(reads).await?;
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
            let (ask, next, asked) = seen.asked.at(self.pace, since, now);
            let alerts = provider_limited(self.pace, age);
            let is_limited = alerts && !row.folder_unseen;
            let alert = Millis::new(since.get().saturating_add(self.pace.alert.get()));
            let next = if alerts { next } else { next.min(alert) };
            out.ask |= ask;
            out.next_due = Some(out.next_due.map_or(next, |due| due.min(next)));
            match read(&row).and_then(|tag| next_of(self.pace, &row, tag, since, now)) {
                Some(Read::Wait(until)) => {
                    out.next_due = out.next_due.map(|due| due.min(until));
                }
                Some(Read::Again) => out.again.push(row.clone()),
                Some(Read::Spent) => out.spent.push(row.clone()),
                None => {}
            }
            after.insert(
                row.attempt_id,
                Seen {
                    since,
                    asked,
                    limited: is_limited,
                },
            );
            if row.folder_unseen {
                out.folder_unseen.push(row);
            } else if is_limited && !seen.limited {
                out.newly_limited.push(row);
            }
        }
        let mut asked = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        let mut asks_made = BTreeMap::new();
        for (directive_id, since) in placements.into_iter().filter_map(|(_, row)| {
            let pending = row.pending?;
            Some((pending.directive_id, pending.unknown_since?))
        }) {
            let made = asked.get(&directive_id).copied().unwrap_or_default();
            let (ask, next, made) = made.at(self.pace, since, now);
            out.ask |= ask;
            out.next_due = Some(out.next_due.map_or(next, |due| due.min(next)));
            out.placements.insert(directive_id);
            asks_made.insert(directive_id, made);
        }
        *asked = asks_made;
        *before = after;
        Ok(out)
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
    save(store, epoch, row, command_id, body)
        .await
        .map(|_| ())
        .map_err(|cause| cause.unwrap_or("ask_again_refused"))
}

/// Gives `row` up, a verification whose last question nobody answered, under run epoch `epoch`: its
/// attempt retires, and its VM goes the way of any retired one. `false` when the guest answered in the
/// meantime, or it was given up already.
///
/// # Errors
/// Why it could not be decided now: the caller tries again later.
pub async fn give_up<J: Journal, C: Clock, R: Rng, N: StoreNotifier>(
    store: &AggregateStore<J, C, R, N>,
    epoch: Epoch,
    row: &PendingEffectRow,
) -> Result<bool, &'static str> {
    let command_id = given_up_of(row.directive_id);
    let body = AttemptCommand::GiveUpVerification {
        unanswered: row.directive_id,
    };
    save(store, epoch, row, command_id, body)
        .await
        .map_err(|cause| cause.unwrap_or("give_up_refused"))
}

/// Whether the watch's command about `row` was accepted; `false` when its question is pending no more.
/// `Err(None)` is any other refusal.
async fn save<J: Journal, C: Clock, R: Rng, N: StoreNotifier>(
    store: &AggregateStore<J, C, R, N>,
    epoch: Epoch,
    row: &PendingEffectRow,
    command_id: CommandId,
    body: AttemptCommand,
) -> Result<bool, Option<&'static str>> {
    let actor = Actor::Automation {
        policy: UNKNOWN_WATCH,
    };
    let command = Command::new(command_id, store.clock().now(), epoch, actor, body);
    let instance = row.attempt_id.to_string();
    match store
        .execute::<Attempt>(SaveRequest::new(&instance, command))
        .await
    {
        Ok(Outcome::Accepted { .. }) => Ok(true),
        Ok(Outcome::Refused {
            rejection: AttemptRejection::DirectiveNotPending,
            ..
        }) => Ok(false),
        Ok(Outcome::Refused { .. }) => Err(None),
        Err(error) if error.is_retryable() => Err(Some("conflict")),
        Err(_) => Err(Some("save_failed")),
    }
}
