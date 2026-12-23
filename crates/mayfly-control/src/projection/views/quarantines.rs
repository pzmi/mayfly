//! `quarantine_cases` (`doc/domain-model.md` §8; CP-06): each quarantined attempt's case as its
//! stream has it, kept inline: what `mayfly quarantine list`, the status, the metrics and the
//! escalation pass read.

use mayfly_control_domain::attempt::QuarantineReason;
use mayfly_control_domain::operations::quarantine::{
    CasePhase, Disposition, EscalationLevel, Holds, QuarantineCase, QuarantineCaseEvent,
    QuarantineCaseState,
};
use mayfly_control_domain::{EventKind, EventSet};
use mayfly_domain::{AttemptId, EventId, Millis, ProviderInstanceId};
use serde::{Deserialize, Serialize};

use crate::projection::spec::{EventMeta, ProjectionSpec, RowChange, Rows, sync_rows};

/// The latest case of one attempt. Key: the case's stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantineCaseRow {
    /// The attempt.
    pub attempt_id: AttemptId,
    /// Whether it waits for an operator: opened and not resolved.
    pub open: bool,
    /// Whether an operator inspected it since it opened.
    pub inspected: bool,
    /// Why the attempt was quarantined.
    pub reason: QuarantineReason,
    /// The VM's recorded instance id, the proof a delete needs.
    pub instance_id: Option<ProviderInstanceId>,
    /// What it held when the case opened.
    pub holds: Holds,
    /// The events that are its evidence.
    pub evidence: Vec<EventId>,
    /// When it opened.
    pub opened_at: Millis,
    /// The highest escalation so far.
    pub escalation: Option<EscalationLevel>,
    /// How an operator resolved it.
    pub resolution: Option<Disposition>,
    /// The stream revision this row is the fold of.
    pub revision: u64,
}

/// The `quarantine_cases` projection: one row per case stream.
#[derive(Debug, Clone, Copy, Default)]
pub struct QuarantineCases;

impl ProjectionSpec for QuarantineCases {
    const NAME: &'static str = "quarantine_cases";
    const VERSION: u32 = 1;
    const SUBSCRIBES: &'static [EventKind] = <QuarantineCaseEvent as EventSet>::KINDS;
    type Source = QuarantineCase;
    type Row = QuarantineCaseRow;

    fn apply(
        rows: &Rows<QuarantineCaseRow>,
        event: &QuarantineCaseEvent,
        after: &QuarantineCaseState,
        at: EventMeta,
    ) -> Vec<RowChange<QuarantineCaseRow>> {
        let inspected_before = rows.values().any(|row| row.inspected);
        let desired = after.case.as_ref().map(|case| {
            let (open, resolution) = match after.phase {
                CasePhase::NotOpened => (false, None),
                CasePhase::Open | CasePhase::Inspected => (true, None),
                CasePhase::Resolved(disposition) => (false, Some(disposition)),
            };
            let inspected = match event {
                QuarantineCaseEvent::QuarantineCaseOpened(_) => false,
                QuarantineCaseEvent::QuarantineCaseInspected(_) => true,
                QuarantineCaseEvent::QuarantineEpochAdvanced(_)
                | QuarantineCaseEvent::QuarantineCaseEscalated(_)
                | QuarantineCaseEvent::QuarantineCaseResolved(_) => inspected_before,
            };
            let row = QuarantineCaseRow {
                attempt_id: case.attempt_id,
                open,
                inspected,
                reason: case.reason,
                instance_id: case.instance_id.clone(),
                holds: case.holds,
                evidence: case.evidence.clone(),
                opened_at: case.opened_at,
                escalation: after.escalation,
                resolution,
                revision: at.revision.get(),
            };
            (String::new(), row)
        });
        sync_rows(rows, desired.into_iter().collect())
    }
}
