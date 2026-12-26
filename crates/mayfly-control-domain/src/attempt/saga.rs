//! The attempt saga's decision (policy P6 with P7's deadline, `doc/domain-model.md` §7): what
//! the saga does next for one attempt, read from the attempt's folded state alone. A pure
//! table; the durable consumer that runs it (`mayfly_control::saga`) only loads the state,
//! mints the command's id and deadline, and saves.
//!
//! Reading the state, not the event that woke the saga, is what makes a redelivered or late
//! event harmless: it is judged against where the attempt is now, so it never issues a
//! directive the aggregate would refuse, and never a second one while one is pending (I13).

use mayfly_domain::{Deadline, DirectiveId, Millis};

use super::decide::issuable;
use super::state::{AttemptState, DirectiveKind, DirectiveTag, Outcome, Pending, Phase};
use super::unknown::{Reobserve, asks_at};

/// What the saga does for an attempt in a given state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SagaStep {
    /// `IssueNext`: the aggregate would issue this directive now.
    Issue(DirectiveKind),
    /// The same, not before `until`: the data plane began none of those before it (CP-35,
    /// [`held_until`]).
    IssueAt {
        /// The directive.
        kind: DirectiveKind,
        /// The last one that never began.
        after: DirectiveId,
        /// The instant.
        until: Millis,
    },
    /// A directive was sent: wait for its answer until `deadline`, then
    /// `RecordDirectiveTimeout` (its outcome becomes `Unknown`, never a success).
    AwaitAnswer {
        /// The pending directive.
        directive_id: DirectiveId,
        /// Its deadline.
        deadline: Deadline,
    },
    /// The VM is deleted or lost: `Close` the stream.
    Close,
    /// Nothing for the saga: the attempt waits on an observation (an `Unknown` outcome leaves
    /// only on one, I10, re-observed by P19), on another policy (activation, a job,
    /// retirement), or is closed.
    Idle,
}

/// The saga's decision table (`doc/domain-model.md` §7, P6 and P7):
///
/// | state | step |
/// |:--|:--|
/// | not started, closed | `Idle` |
/// | a directive issued, not sent yet (held by the relay) | `Idle` (no deadline runs) |
/// | a directive sent, no answer yet | `AwaitAnswer` until its deadline |
/// | a directive whose outcome is `Unknown` | `Idle` (only an observation moves it, I10) |
/// | the same, sent again by an attempt that waits for its folder, no answer yet (CP-35) | `AwaitAnswer`: without one it waits for the folder no longer, still `Unknown` |
/// | `Deleted`, `Lost` | `Close` |
/// | nothing pending, and `IssueNext` would issue a directive ([`issuable`]) | `Issue` |
/// | the same, and the data plane began none of at least two before it of its kind (CP-35) | `IssueAt` |
/// | anything else (`Prepared`, `Listening`, `Busy`, `Finished`, spent budgets, a `Backoff` whose retirement waits for its deregistration (KER-04G), a quarantined VM with nothing to stop or whose stop waits for its deregistration (ADR 0076), a held cleanup (CP-04C: [`issuable`] refuses `cleanup_held`)) | `Idle` |
///
/// Pinned by `tests/attempt/saga.rs::should_issue_exactly_when_issue_next_would_be_accepted`
/// and `should_follow_the_decision_table_when_each_matrix_state_is_read`.
#[must_use]
pub fn next_step(state: &AttemptState) -> SagaStep {
    match state.phase {
        Phase::NotStarted | Phase::Closed => return SagaStep::Idle,
        Phase::Reserved
        | Phase::Cloning
        | Phase::Booting
        | Phase::Verifying
        | Phase::Prepared
        | Phase::Activating
        | Phase::Listening
        | Phase::Busy
        | Phase::Finished
        | Phase::Retiring
        | Phase::Deleting
        | Phase::Deleted
        | Phase::Lost
        | Phase::Backoff { .. }
        | Phase::Quarantined { .. } => {}
    }
    match state.pending {
        Some(Pending {
            directive_id,
            outcome: Outcome::InFlight,
            deadline,
            sent: true,
            ..
        }) => {
            return SagaStep::AwaitAnswer {
                directive_id,
                deadline,
            };
        }
        // issued, not sent yet (the relay holds it in safe mode, without a session, until the
        // attempt is adopted): its outcome is known, nothing happened, and no deadline runs
        Some(Pending {
            outcome: Outcome::InFlight,
            sent: false,
            ..
        }) => return SagaStep::Idle,
        // asked again after its folder was away: silence past its deadline says that it began, which
        // ends the wait for the folder and nothing else (CP-35)
        Some(Pending {
            directive_id,
            outcome: Outcome::Unknown { .. },
            deadline,
            sent: true,
            not_begun: false,
            ..
        }) if state.stalled.is_some() => {
            return SagaStep::AwaitAnswer {
                directive_id,
                deadline,
            };
        }
        Some(Pending {
            outcome: Outcome::Unknown { .. },
            ..
        }) => return SagaStep::Idle,
        None => {}
    }
    match state.phase {
        Phase::Deleted | Phase::Lost => SagaStep::Close,
        Phase::NotStarted
        | Phase::Closed
        | Phase::Reserved
        | Phase::Cloning
        | Phase::Booting
        | Phase::Verifying
        | Phase::Prepared
        | Phase::Activating
        | Phase::Listening
        | Phase::Busy
        | Phase::Finished
        | Phase::Retiring
        | Phase::Deleting
        | Phase::Backoff { .. }
        | Phase::Quarantined { .. } => match issuable(state) {
            Ok(Some(kind)) => match held_until(state, kind.tag()) {
                Some((after, until)) => SagaStep::IssueAt { kind, after, until },
                None => SagaStep::Issue(kind),
            },
            Ok(None) | Err(..) => SagaStep::Idle,
        },
    }
}

/// When the next directive of kind `tag` may be issued, and after which: the first retry of one the data
/// plane could not begin comes at once, with the listing that ended it, and the later ones at P19's pace,
/// counted from the first answer in the row that began nothing (CP-35). A disk that hangs at every look so
/// makes no directive with every listing. Read from the stream, so a restart does not start it again.
/// Another kind is not held: a cleanup, once the attempt is retired. Nor is a verification, which is asked
/// again at that pace whatever became of it (CP-17). Pinned by
/// `tests/attempt/not_begun.rs::should_thin_out_the_retries_when_nothing_ever_begins`.
#[must_use]
pub fn held_until(state: &AttemptState, tag: DirectiveTag) -> Option<(DirectiveId, Millis)> {
    let row = state
        .stalled
        .filter(|row| row.tag == tag && tag != DirectiveTag::VerifyGuest)?;
    let age = Millis::new(row.last?.get().saturating_sub(row.since.get()));
    let next = asks_at(Reobserve::default(), age).next;
    let until = Millis::new(row.since.get().saturating_add(next.get()));
    Some((row.directive_id, until))
}
