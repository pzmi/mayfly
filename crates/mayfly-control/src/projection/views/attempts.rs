//! `attempts` and `pending_effects`: the `Attempts` and `PendingEffects` read models of
//! `doc/domain-model.md` §8, kept inline from each attempt stream.

use mayfly_control_domain::EventKind;
use mayfly_control_domain::EventSet;
use mayfly_control_domain::attempt::{
    Attempt, AttemptAbandoned, AttemptBackedOff, AttemptEvent, AttemptLost, AttemptQuarantined,
    AttemptRetired, AttemptState, DiagnosticsExported, DiagnosticsLost, DirectiveIssued,
    DirectiveObservedNotApplied, DirectiveOutcomeUnknown, DirectiveRefused, DirectiveSent,
    DirectiveTag, GuestRejected, GuestVerified, Outcome, Phase, QuarantineReason, RefusalReason,
    RetireReason, RunnerLaunchUnknown, RunnerLaunched, RunnerRequestId, Stage, VanishDiscovery,
    VerificationGivenUp, VmBooted, VmCloned, VmDeleted, VmStopped, VmVanished, never_began,
    questions, takes_retirement, verification_unanswered,
};
use mayfly_control_domain::host::ReleaseEvidence;
use mayfly_domain::{
    AttemptId, Deadline, DirectiveId, Generation, HostId, ImageDigest, Millis, OwnedVmName,
    PoolName, Slot,
};
use serde::{Deserialize, Serialize};

use crate::projection::spec::{EventMeta, ProjectionSpec, RowChange, Rows, sync_rows};

/// One attempt as an operator sees it (`mayfly vm inspect`): where it runs, its phase, the
/// directive it waits on and why it ended. Key: the attempt's stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRow {
    /// The attempt.
    pub attempt_id: AttemptId,
    /// Its pool.
    pub pool: PoolName,
    /// Its host.
    pub host_id: HostId,
    /// Its slot on the host.
    pub slot: Slot,
    /// The slot's generation it holds.
    pub generation: Generation,
    /// Its VM's name.
    pub vm_name: OwnedVmName,
    /// The image it runs.
    pub image_digest: ImageDigest,
    /// The phase, `snake_case` (`cloning`, `backoff`, `quarantined`, …).
    pub phase: String,
    /// The stage a backoff retries.
    pub backoff_stage: Option<Stage>,
    /// The backoff's count.
    pub backoff: Option<u32>,
    /// Why it is quarantined.
    pub quarantine: Option<QuarantineReason>,
    /// The directive it waits on, `snake_case`.
    pub pending: Option<String>,
    /// Whether that directive's outcome is unknown (I10).
    pub pending_unknown: bool,
    /// The job bound to it.
    pub job: Option<RunnerRequestId>,
    /// Why it retired.
    pub retire_reason: Option<RetireReason>,
    /// The desync it recorded: its VM vanished outside mayfly, and how that was found
    /// (`VmVanished`, DEC-07); the phase is then `lost`. What `mayfly status` and the
    /// diagnostics bundle surface. Absent from rows written by version 1, read as none.
    #[serde(default)]
    pub desync: Option<VanishDiscovery>,
    /// Why the latest directive was refused, while no newer one was issued: the reconciler
    /// reads `insufficient_resources` as the data plane's definite no (ADR 0024, CP-03).
    /// Absent from rows written before version 3, read as none.
    #[serde(default)]
    pub refused: Option<RefusalReason>,
    /// How the VM went: `vm_deleted` once the attempt observed its delete, `attempt_lost` once
    /// it was found lost; kept after the stream closes, so the reconciler releases the lease on
    /// that evidence (CP-03). Absent from rows written before version 3, read as none.
    #[serde(default)]
    pub vm_gone: Option<ReleaseEvidence>,
    /// The stream revision of the latest refusal that holds the host (`insufficient_resources`, or
    /// `deadline_expired` from version 6: CP-23), kept after the next
    /// directive (unlike `refused`): the reconciler reads a new revision as a new definite no,
    /// even when the attempt retried before the pass ran (CP-03F). Absent from rows written
    /// before version 4, read as none.
    #[serde(default)]
    pub capacity_refused_at: Option<u64>,
    /// The same of its activation alone: the revision of the latest such refusal of a launch, or of
    /// the verification right before it, which a refused cleanup of the VM does not cover (CP-23F).
    /// Absent from rows written before version 7, read as none.
    #[serde(default)]
    pub launch_refused_at: Option<u64>,
    /// The retirement requested and not yet confirmed or withdrawn (the attempt's
    /// `retirement_requested`): the reconciler neither asks again nor counts the attempt
    /// (CP-03F). Absent from rows written before version 4, read as none.
    #[serde(default)]
    pub retirement_requested: Option<RetireReason>,
    /// How often its verification was asked, while nobody has answered it (CP-17). Absent from rows
    /// written before version 8, read as none.
    #[serde(default)]
    pub unanswered: Option<u32>,
    /// After how many unanswered verifications mayfly gave its VM up, kept from then on (CP-17).
    /// Absent from rows written before version 8, read as none.
    #[serde(default)]
    pub given_up: Option<u32>,
    /// How often the pending read was refused before it began, in the same silence: those do not count
    /// towards the giving up. Absent from rows written before version 8, read as none.
    #[serde(default)]
    pub never_began: u32,
    /// When the data plane first could not see the VM's Tart home, and so did nothing, while it has begun
    /// nothing since (CP-35): a listing does not end it, a directive that begins does. Absent from rows
    /// written before version 9, read as none. Pinned by
    /// `tests/store/unknown.rs::should_report_the_folder_and_no_silent_provider_when_a_folder_stays_away`.
    #[serde(default)]
    pub home_unseen: Option<Millis>,
    /// Whether nothing pending refuses a request for its retirement
    /// ([`mayfly_control_domain::attempt::takes_retirement`], CP-35).
    #[serde(default)]
    pub takes_retirement: bool,
    /// When the attempt became Prepared (its `AttemptPrepared`'s `recorded_at`), while it is:
    /// the reconciler grants the oldest prepared attempt first (P9, CP-09). A preference, not an
    /// order the journal relies on (ADR 0020). Absent from rows written before version 5, read
    /// as none.
    #[serde(default)]
    pub prepared_at: Option<Millis>,
    /// The stream revision this row is the fold of.
    pub revision: u64,
    /// When that event was recorded (display only).
    pub updated_at: Millis,
}

/// The `attempts` projection: one row per started attempt.
///
/// **A closed attempt's row is never pruned.** Once an attempt has an identity its row stays,
/// through `closed`, for as long as the journal holds the stream: the row is the fold of the
/// stream, never deleted by a later event. `mayfly_vms_vanished_total` counts these rows'
/// `desync` (fnd §5.5, amended 2026-12-21, owner; ADR 0092), so pruning closed rows would make
/// that counter go down; a view that prunes is a new spec, and the counter moves first. The
/// cost is that a scrape walks the whole attempt history (follow-up: a count row, or a query
/// over open attempts plus a tally; `doc/tasks.md`, RT-04's note). Pinned by
/// `tests/store/projections.rs::should_keep_a_closed_attempt_row_and_its_desync_when_the_stream_closes`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Attempts;

impl ProjectionSpec for Attempts {
    const NAME: &'static str = "attempts";
    /// 2: the row's `desync` (DEC-07); 3: `refused` and `vm_gone` (CP-03); 4:
    /// `capacity_refused_at` and `retirement_requested` (CP-03F); 5: `prepared_at` (CP-09);
    /// compatible additions; 6: `capacity_refused_at` is also set by a `deadline_expired`
    /// refusal (CP-23), a change of meaning; 7: `launch_refused_at` (CP-23F), 8: `unanswered`,
    /// `given_up` and `never_began` (CP-17), 9: `home_unseen` and `takes_retirement` (CP-35), compatible
    /// additions, but the number of questions of a read that a restart sent again (CP-35), which older rows
    /// have one less of.
    const VERSION: u32 = 9;
    const SUBSCRIBES: &'static [EventKind] = <AttemptEvent as EventSet>::KINDS;
    type Source = Attempt;
    type Row = AttemptRow;

    fn apply(
        rows: &Rows<AttemptRow>,
        event: &AttemptEvent,
        after: &AttemptState,
        at: EventMeta,
    ) -> Vec<RowChange<AttemptRow>> {
        let before = rows.get("");
        let desired = attempt_row(after, at)
            .map(|mut row| {
                row.refused = refused(before, event);
                row.vm_gone = vm_gone(before, after.phase);
                row.capacity_refused_at = capacity_refused_at(before, event, at);
                row.launch_refused_at = launch_refused_at(before, &row);
                row.prepared_at = prepared_at(before, event, after.phase, at);
                row.given_up = given_up(before, event);
                row.home_unseen = row
                    .home_unseen
                    .map(|now| before.and_then(|b| b.home_unseen).unwrap_or(now));
                row
            })
            .map(|row| (String::new(), row))
            .into_iter()
            .collect();
        sync_rows(rows, desired)
    }
}

/// The refusal the row shows after `event`: set by a refusal, cleared by the next directive,
/// carried otherwise. Pinned by
/// `tests/store/projections.rs::should_show_the_refusal_until_the_next_directive_when_a_clone_is_refused`.
fn refused(before: Option<&AttemptRow>, event: &AttemptEvent) -> Option<RefusalReason> {
    match event {
        AttemptEvent::DirectiveRefused(DirectiveRefused { reason, .. }) => Some(*reason),
        AttemptEvent::DirectiveIssued(..) => None,
        _ => before.and_then(|row| row.refused),
    }
}

/// The revision of the latest refusal that holds the host until a newer capacity report: set by an
/// `insufficient_resources` or a `deadline_expired` (CP-23), carried otherwise. Pinned by
/// `tests/store/projections.rs::should_keep_the_capacity_refusal_when_the_attempt_retries`.
fn capacity_refused_at(
    before: Option<&AttemptRow>,
    event: &AttemptEvent,
    at: EventMeta,
) -> Option<u64> {
    match event {
        AttemptEvent::DirectiveRefused(DirectiveRefused {
            reason: RefusalReason::InsufficientResources | RefusalReason::DeadlineExpired,
            ..
        }) => Some(at.revision.get()),
        _ => before.and_then(|row| row.capacity_refused_at),
    }
}

/// The revision of the latest refusal of `row`'s activation among those that hold the host: what
/// [`capacity_refused_at`] made of an event that found the attempt activating, carried otherwise.
/// Pinned by
/// `tests/store/projections.rs::should_tell_a_launch_from_a_start_or_cleanup_when_each_is_refused`.
fn launch_refused_at(before: Option<&AttemptRow>, row: &AttemptRow) -> Option<u64> {
    let before = before?;
    if before.phase == phase_code(Phase::Activating)
        && row.capacity_refused_at != before.capacity_refused_at
    {
        row.capacity_refused_at
    } else {
        before.launch_refused_at
    }
}

/// After how many questions the VM was given up, carried from then on. Pinned by
/// `tests/store/projections.rs::should_show_the_questions_and_the_giving_up_when_a_guest_never_answers`.
fn given_up(before: Option<&AttemptRow>, event: &AttemptEvent) -> Option<u32> {
    match event {
        AttemptEvent::VerificationGivenUp(e) => Some(e.questions),
        _ => before.and_then(|row| row.given_up),
    }
}

/// When the attempt became Prepared: set by `AttemptPrepared`, carried while it stays Prepared,
/// cleared once it leaves. Pinned by
/// `tests/store/activation.rs::should_show_when_the_attempt_became_prepared_while_it_is`.
fn prepared_at(
    before: Option<&AttemptRow>,
    event: &AttemptEvent,
    phase: Phase,
    at: EventMeta,
) -> Option<Millis> {
    match (phase, event) {
        (Phase::Prepared, AttemptEvent::AttemptPrepared(..)) => Some(at.recorded_at),
        (Phase::Prepared, _) => before.and_then(|row| row.prepared_at),
        (
            Phase::NotStarted
            | Phase::Reserved
            | Phase::Cloning
            | Phase::Booting
            | Phase::Verifying
            | Phase::Activating
            | Phase::Listening
            | Phase::Busy
            | Phase::Finished
            | Phase::Retiring
            | Phase::Deleting
            | Phase::Deleted
            | Phase::Lost
            | Phase::Backoff { .. }
            | Phase::Quarantined { .. }
            | Phase::Closed,
            _,
        ) => None,
    }
}

/// The evidence that the VM is gone: from the phase that observed it, then carried. Pinned by
/// `tests/store/projections.rs::should_keep_the_evidence_on_the_row_when_a_lost_attempt_closes`.
fn vm_gone(before: Option<&AttemptRow>, phase: Phase) -> Option<ReleaseEvidence> {
    match phase {
        Phase::Deleted => Some(ReleaseEvidence::VmDeleted),
        Phase::Lost => Some(ReleaseEvidence::AttemptLost),
        Phase::NotStarted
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
        | Phase::Quarantined { .. }
        | Phase::Closed => before.and_then(|row| row.vm_gone),
    }
}

fn attempt_row(state: &AttemptState, at: EventMeta) -> Option<AttemptRow> {
    let identity = state.identity.as_ref()?;
    let (backoff_stage, backoff) = match state.phase {
        Phase::Backoff { stage, n } => (Some(stage), Some(n)),
        Phase::NotStarted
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
        | Phase::Deleted
        | Phase::Lost
        | Phase::Quarantined { .. }
        | Phase::Closed => (None, None),
    };
    let quarantine = match state.phase {
        Phase::Quarantined { reason, .. } => Some(reason),
        Phase::NotStarted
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
        | Phase::Deleted
        | Phase::Lost
        | Phase::Backoff { .. }
        | Phase::Closed => None,
    };
    Some(AttemptRow {
        attempt_id: identity.attempt_id,
        pool: identity.pool.clone(),
        host_id: identity.host_id.clone(),
        slot: identity.slot,
        generation: identity.generation,
        vm_name: identity.vm_name.clone(),
        image_digest: identity.image_digest.clone(),
        phase: phase_code(state.phase).to_owned(),
        backoff_stage,
        backoff,
        quarantine,
        pending: state.pending.map(|p| tag_code(p.tag).to_owned()),
        pending_unknown: state
            .pending
            .is_some_and(|p| matches!(p.outcome, Outcome::Unknown { .. })),
        job: state.job_binding,
        retire_reason: state.retire_reason,
        desync: state.vanished,
        refused: None,
        vm_gone: None,
        capacity_refused_at: None,
        launch_refused_at: None,
        retirement_requested: state.retirement_requested,
        unanswered: state
            .pending
            .as_ref()
            .filter(|_| verification_unanswered(state))
            .map(questions),
        given_up: None,
        never_began: state.pending.as_ref().map_or(0, never_began),
        // the caller carries the instant of the first
        home_unseen: state.stalled.map(|_| at.recorded_at),
        takes_retirement: takes_retirement(state),
        prepared_at: None,
        revision: at.revision.get(),
        updated_at: at.recorded_at,
    })
}

/// The phase's `snake_case` code: what the row stores, so the state's Rust shape can change
/// without changing the row.
const fn phase_code(phase: Phase) -> &'static str {
    match phase {
        Phase::NotStarted => "not_started",
        Phase::Reserved => "reserved",
        Phase::Cloning => "cloning",
        Phase::Booting => "booting",
        Phase::Verifying => "verifying",
        Phase::Prepared => "prepared",
        Phase::Activating => "activating",
        Phase::Listening => "listening",
        Phase::Busy => "busy",
        Phase::Finished => "finished",
        Phase::Retiring => "retiring",
        Phase::Deleting => "deleting",
        Phase::Deleted => "deleted",
        Phase::Lost => "lost",
        Phase::Backoff { .. } => "backoff",
        Phase::Quarantined { .. } => "quarantined",
        Phase::Closed => "closed",
    }
}

/// The directive's `snake_case` code.
pub(crate) const fn tag_code(tag: DirectiveTag) -> &'static str {
    match tag {
        DirectiveTag::CloneVm => "clone_vm",
        DirectiveTag::StartVm => "start_vm",
        DirectiveTag::VerifyGuest => "verify_guest",
        DirectiveTag::LaunchRunner => "launch_runner",
        DirectiveTag::ExportDiagnostics => "export_diagnostics",
        DirectiveTag::StopVm => "stop_vm",
        DirectiveTag::DeleteVm => "delete_vm",
    }
}

/// One directive in flight or of unknown outcome (`PendingEffects`, the P19 alert source).
/// Key: `<attempt stream>/<directive id>`; deleted when the directive resolves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingEffectRow {
    /// The attempt.
    pub attempt_id: AttemptId,
    /// Its pool.
    pub pool: PoolName,
    /// Its host.
    pub host_id: HostId,
    /// The directive.
    pub directive_id: DirectiveId,
    /// What it asks, `snake_case`.
    pub directive: String,
    /// Whether the relay sent it.
    pub sent: bool,
    /// Since when its outcome is unknown, if it is (I10).
    pub unknown_since: Option<Millis>,
    /// Its deadline.
    pub deadline: Deadline,
    /// How often this read was asked and carried out with no answer yet (CP-17). Absent from rows
    /// written before version 3, read as none.
    #[serde(default)]
    pub questions: u32,
    /// Whether the attempt waits for its Tart folder, which could not be read, so that the directive began
    /// nothing or follows one that did not ([`AttemptRow::home_unseen`], CP-35): the provider is
    /// not what has no answer. Absent from rows written before version 4, read as no.
    #[serde(default)]
    pub folder_unseen: bool,
}

/// The `pending_effects` projection: at most one row per attempt, the directive it waits on.
#[derive(Debug, Clone, Copy, Default)]
pub struct PendingEffects;

impl ProjectionSpec for PendingEffects {
    const NAME: &'static str = "pending_effects";
    /// 2: `VmVanished` clears the pending directive (DEC-07); 3: `questions`, and
    /// `VerificationGivenUp` clears it (CP-17), compatible additions; 4: `folder_unseen`, and a question a
    /// restart sent again counts (CP-35), which older rows have one less of. The watch asks by that number,
    /// so an old row would have it ask once too often and be refused, for ever.
    const VERSION: u32 = 4;
    /// Every kind that sets, changes or clears the pending directive (`evolve`).
    const SUBSCRIBES: &'static [EventKind] = &[
        EventKind::of::<DirectiveIssued>(),
        EventKind::of::<DirectiveSent>(),
        EventKind::of::<DirectiveRefused>(),
        EventKind::of::<DirectiveOutcomeUnknown>(),
        EventKind::of::<DirectiveObservedNotApplied>(),
        EventKind::of::<VmCloned>(),
        EventKind::of::<VmBooted>(),
        EventKind::of::<GuestVerified>(),
        EventKind::of::<GuestRejected>(),
        EventKind::of::<VerificationGivenUp>(),
        EventKind::of::<RunnerLaunched>(),
        EventKind::of::<RunnerLaunchUnknown>(),
        EventKind::of::<AttemptBackedOff>(),
        EventKind::of::<AttemptRetired>(),
        EventKind::of::<DiagnosticsExported>(),
        EventKind::of::<DiagnosticsLost>(),
        EventKind::of::<VmStopped>(),
        EventKind::of::<VmDeleted>(),
        EventKind::of::<AttemptLost>(),
        EventKind::of::<AttemptAbandoned>(),
        EventKind::of::<VmVanished>(),
        EventKind::of::<AttemptQuarantined>(),
    ];
    type Source = Attempt;
    type Row = PendingEffectRow;

    fn apply(
        rows: &Rows<PendingEffectRow>,
        _event: &AttemptEvent,
        after: &AttemptState,
        _at: EventMeta,
    ) -> Vec<RowChange<PendingEffectRow>> {
        let desired = match (&after.identity, after.pending) {
            (Some(identity), Some(pending)) => {
                let row = PendingEffectRow {
                    attempt_id: identity.attempt_id,
                    pool: identity.pool.clone(),
                    host_id: identity.host_id.clone(),
                    directive_id: pending.directive_id,
                    directive: tag_code(pending.tag).to_owned(),
                    sent: pending.sent,
                    unknown_since: match pending.outcome {
                        Outcome::Unknown { since } => Some(since),
                        Outcome::InFlight => None,
                    },
                    deadline: pending.deadline,
                    questions: questions(&pending),
                    folder_unseen: after.stalled.is_some(),
                };
                [(pending.directive_id.to_string(), row)]
                    .into_iter()
                    .collect()
            }
            _ => Rows::new(),
        };
        sync_rows(rows, desired)
    }
}
