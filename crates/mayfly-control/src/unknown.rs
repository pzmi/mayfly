//! The watch over effects of unknown outcome (P19, `doc/domain-model.md` §7; CP-06, ADR 0025):
//! it asks for a listing at `T_u1` and then at gaps that grow to a bound, for ever, and from
//! `T_u2` reports the effect as one the provider cannot answer.
//!
//! **It never resolves anything.** It reads the `pending_effects` projection and writes nothing:
//! what answers an effect is an observation through the inbox (I10), and until then the
//! attempt keeps waiting and its lease keeps its slot (pinned by
//! `tests/store/unknown.rs::should_hold_the_slot_and_report_when_the_provider_cannot_answer`).
//!
//! **Bounded, and safe to lose.** The asks due are a function of the journaled instant the
//! outcome became unknown ([`asks_at`]); how many were made is memory, so a new run asks at most
//! once more than one that went on (pinned by
//! `tests/store/unknown.rs::should_ask_once_more_when_a_run_restarts`). One listing answers for
//! every effect, so a pass asks once however many are due.
//!
//! It runs in safe mode too: a listing changes nothing. Unknown placements are P17's
//! (`crate::placement`), which reads the same listings.
//!
//! The model is `formal/quarantine.qnt` (`watches`).

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use mayfly_control_domain::attempt::{Reobserve, asks_at, provider_limited};
use mayfly_domain::{DirectiveId, Millis};

use crate::projection::ProjectionStore;
use crate::projection::views::PendingEffectRow;
use crate::queries::{self, QueryError};

/// What one pass found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Watched {
    /// Whether a listing is to be asked for now.
    pub ask: bool,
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
    asks: u64,
    limited: bool,
}

/// The watch of one run.
#[derive(Debug)]
pub struct UnknownWatch {
    pace: Reobserve,
    seen: Mutex<BTreeMap<DirectiveId, Seen>>,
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
            let seen = before.get(&row.directive_id).copied().unwrap_or_default();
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
            after.insert(
                row.directive_id,
                Seen {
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
}
