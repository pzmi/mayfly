//! `open_registrations`: the runner registrations not settled yet, kept inline from each
//! registration stream (RT-07, CP-05's note). The registration manager's pass reads these
//! rows instead of folding every registration stream ever written once a minute: a settled
//! registration (`Deregistered`, `Absent`) has no row.

use mayfly_control_domain::registration::{
    Phase, RegistrationEvent, RegistrationState, RunnerRegistration,
};
use mayfly_control_domain::{EventKind, EventSet};
use mayfly_domain::AttemptId;
use serde::{Deserialize, Serialize};

use crate::projection::spec::{EventMeta, ProjectionSpec, RowChange, Rows, sync_rows};

/// One registration not settled. Key: the registration's stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRegistrationRow {
    /// The attempt it registers a runner for.
    pub attempt_id: AttemptId,
    /// Its phase, `snake_case`.
    pub phase: String,
    /// The stream revision this row is the fold of.
    pub revision: u64,
    /// How the removal of its runner stands at GitHub; `None`: not asked for yet. Absent from rows
    /// written by version 1, read as not asked.
    #[serde(default)]
    pub removal: Option<Removal>,
}

/// How the removal of a runner stands at GitHub, while it is not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Removal {
    /// Asked for, and GitHub never answered: it is asked again until it does.
    Asked,
    /// Asked for again and not answered yet; GitHub's answer before was that the runner is busy.
    AskedAfterBusy,
    /// GitHub's latest answer: the runner is busy with a job.
    Busy,
}

impl OpenRegistrationRow {
    /// The registration consumed its one job, completed or not. Pinned by
    /// `tests::should_say_a_runner_was_given_a_job_when_its_registration_consumed_or_completed_one`.
    #[must_use]
    pub fn given_a_job(&self) -> bool {
        [phase_code(Phase::Consumed), phase_code(Phase::Completed)].contains(&self.phase.as_str())
    }
}

/// The `open_registrations` projection: a row per registration stream until it settles.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenRegistrations;

impl ProjectionSpec for OpenRegistrations {
    const NAME: &'static str = "open_registrations";
    const VERSION: u32 = 2;
    const SUBSCRIBES: &'static [EventKind] = <RegistrationEvent as EventSet>::KINDS;
    type Source = RunnerRegistration;
    type Row = OpenRegistrationRow;

    /// Pinned by `tests/store/projections.rs::should_keep_a_registration_row_only_when_it_is_not_settled`
    /// and `should_say_how_a_removal_stands_when_github_was_asked_and_answered_busy`.
    fn apply(
        rows: &Rows<OpenRegistrationRow>,
        event: &RegistrationEvent,
        after: &RegistrationState,
        at: EventMeta,
    ) -> Vec<RowChange<OpenRegistrationRow>> {
        let before = rows.values().next().and_then(|row| row.removal);
        let removal = match event {
            RegistrationEvent::DeregistrationRequested(_) => Some(match before {
                None | Some(Removal::Asked) => Removal::Asked,
                Some(Removal::Busy | Removal::AskedAfterBusy) => Removal::AskedAfterBusy,
            }),
            RegistrationEvent::DeregistrationRefusedBusy(_) => Some(Removal::Busy),
            _ => before,
        };
        let desired = match (after.attempt_id, settled(after.phase)) {
            (Some(attempt_id), false) => [(
                String::new(),
                OpenRegistrationRow {
                    attempt_id,
                    phase: phase_code(after.phase).to_owned(),
                    revision: at.revision.get(),
                    removal,
                },
            )]
            .into_iter()
            .collect(),
            _ => Rows::new(),
        };
        sync_rows(rows, desired)
    }
}

/// Whether a registration is settled: GitHub holds no runner for it any more, or never did.
#[must_use]
pub const fn settled(phase: Phase) -> bool {
    matches!(phase, Phase::Deregistered | Phase::Absent)
}

const fn phase_code(phase: Phase) -> &'static str {
    match phase {
        Phase::Unrequested => "unrequested",
        Phase::Requested => "requested",
        Phase::IssueUnknown => "issue_unknown",
        Phase::Issued => "issued",
        Phase::Delivered => "delivered",
        Phase::Connected => "connected",
        Phase::Consumed => "consumed",
        Phase::Completed => "completed",
        Phase::Deregistered => "deregistered",
        Phase::Absent => "absent",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_say_a_runner_was_given_a_job_when_its_registration_consumed_or_completed_one() {
        // given: a row in every phase
        let phases = [
            (Phase::Unrequested, false),
            (Phase::Requested, false),
            (Phase::IssueUnknown, false),
            (Phase::Issued, false),
            (Phase::Delivered, false),
            (Phase::Connected, false),
            (Phase::Consumed, true),
            (Phase::Completed, true),
            (Phase::Deregistered, false),
            (Phase::Absent, false),
        ];

        // when
        let given = phases.map(|(phase, _)| {
            let row = OpenRegistrationRow {
                attempt_id: AttemptId::from_u128(1),
                phase: phase_code(phase).to_owned(),
                revision: 0,
                removal: None,
            };
            (phase, row.given_a_job())
        });

        // then
        assert_eq!(given, phases);
    }
}
