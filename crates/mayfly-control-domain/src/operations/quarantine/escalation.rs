//! P16's thresholds (CP-06): how long a case stays open before it is escalated. Escalation is
//! read from the case's journaled opening, so a restart neither restarts nor repeats it, and it
//! only makes the case louder: nothing here names a VM (ADR 0025, I28).

use mayfly_domain::Millis;

use super::state::{Case, EscalationLevel};

const HOUR: u64 = 3_600_000;

/// How long after its opening a case is escalated to each level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EscalateAfter {
    /// `T_q1`: to a ticket.
    pub ticket: Millis,
    /// `T_q2`: to a page.
    pub page: Millis,
}

impl Default for EscalateAfter {
    /// Four hours and a day: the recommendation of `doc/domain-model.md` §10 (OD9), which the
    /// owner's record (ADR 0025) names without a value.
    fn default() -> Self {
        Self {
            ticket: Millis::new(4 * HOUR),
            page: Millis::new(24 * HOUR),
        }
    }
}

/// The level `case` is due at `now`, if any. Pinned by
/// `tests/quarantine/escalation.rs::should_be_due_each_level_at_its_threshold_when_a_case_ages`.
#[must_use]
pub fn level_due(after: EscalateAfter, case: &Case, now: Millis) -> Option<EscalationLevel> {
    let age = now.get().saturating_sub(case.opened_at.get());
    if age >= after.page.get() {
        Some(EscalationLevel::Page)
    } else if age >= after.ticket.get() {
        Some(EscalationLevel::Ticket)
    } else {
        None
    }
}

/// When `case`, escalated to `level` so far, is due its next one; `None` at the last. Pinned by
/// `tests/quarantine/escalation.rs::should_be_due_each_level_at_its_threshold_when_a_case_ages`.
#[must_use]
pub fn next_escalation(
    after: EscalateAfter,
    case: &Case,
    level: Option<EscalationLevel>,
) -> Option<Millis> {
    let wait = match level {
        None => after.ticket,
        Some(EscalationLevel::Ticket) => after.page,
        Some(EscalationLevel::Page) => return None,
    };
    Some(Millis::new(case.opened_at.get().saturating_add(wait.get())))
}
