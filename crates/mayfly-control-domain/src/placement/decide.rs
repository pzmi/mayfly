//! `decide` and `evolve` for the placement: every phase against every command, as explicit
//! match arms with no wildcard (`ARCH-exhaustive-transition`); the outcome of every pair is
//! pinned by `tests/placement/matrix.rs::should_define_every_pair_when_each_phase_meets_each_command`.

use mayfly_domain::{Deadline, DirectiveId, Epoch, HostId, ImageDigest, Millis};

use super::events::{
    BaseLost, BaseRefreshRequested, BaseRolledBack, EvictionRequested, ImageDriftDetected,
    ImageEvicted, ImageMaterialised, ImagePulled, PlacementDirectiveDeclined,
    PlacementDirectiveIssued, PlacementDirectiveNotApplied, PlacementDirectiveRefused,
    PlacementDirectiveSent, PlacementDirectiveWithdrawn, PlacementEpochAdvanced, PlacementEvent,
    PlacementFailed, PlacementLeftBehind, PlacementOutcomeUnknown, PlacementRequested,
};
use super::state::{
    EvictionScope, LossEvidence, Pending, PendingOutcome, PinMark, PlacementCommand,
    PlacementDirective, PlacementFailure, PlacementPhase, PlacementRejection, PlacementState,
    Stall, WaitReason, Waiting,
};
use crate::attempt::RefusalReason;
use crate::capacity::Dimension;
use crate::command::Command;
use crate::image::RunnerVersion;

/// What `decide` returns.
pub type Decision = Result<Vec<PlacementEvent>, PlacementRejection>;

/// Decides `command` against `state`. An older run epoch is refused (I18); an accepted command
/// under a newer one records `PlacementEpochAdvanced` ahead of its events.
///
/// # Errors
/// The [`PlacementRejection`] that names why the command is not allowed.
pub fn decide(state: &PlacementState, command: Command<PlacementCommand>) -> Decision {
    let Command {
        run_epoch,
        issued_at,
        body,
        ..
    } = command;
    if run_epoch < state.epoch {
        return Err(PlacementRejection::StaleRun);
    }
    let events = match body {
        PlacementCommand::RequestPlacement {
            host_id,
            digest,
            runner_version,
        } => decide_request(state, host_id, digest, runner_version)?,
        PlacementCommand::IssueDirective {
            directive_id,
            deadline,
            pins,
        } => decide_issue(state, directive_id, deadline, pins)?,
        PlacementCommand::RecordSent {
            directive_id,
            deadline,
        } => decide_sent(state, directive_id, deadline, run_epoch)?,
        PlacementCommand::RecordPulled { directive_id } => decide_pulled(state, directive_id)?,
        PlacementCommand::RecordDrift {
            directive_id,
            observed,
        } => decide_drift(state, directive_id, observed)?,
        PlacementCommand::RecordMaterialised {
            directive_id,
            disk_bytes,
        } => decide_materialised(state, directive_id, disk_bytes)?,
        PlacementCommand::RecordEvicted { directive_id } => decide_evicted(state, directive_id)?,
        PlacementCommand::RecordRefused {
            directive_id,
            reason,
        } => decide_refused(state, directive_id, reason, issued_at)?,
        PlacementCommand::RecordDeclined {
            directive_id,
            reason,
            dimension,
        } => decide_declined(state, directive_id, (reason, dimension), issued_at)?,
        PlacementCommand::Withdraw { directive_id } => decide_withdrawal(state, directive_id)?,
        PlacementCommand::RecordLeftBehind { directive_id } => {
            decide_left_behind(state, directive_id)?
        }
        PlacementCommand::RecordOutcomeUnknown { directive_id } => {
            decide_unknown(state, directive_id, issued_at, run_epoch)?
        }
        PlacementCommand::RecordNotApplied { directive_id } => {
            decide_not_applied(state, directive_id, issued_at)?
        }
        PlacementCommand::RequestRefresh { runner_version } => {
            decide_refresh(state, runner_version)?
        }
        PlacementCommand::RollBackBase => decide_rollback(state)?,
        PlacementCommand::RequestEviction { scope, references } => {
            decide_eviction(state, scope, references)?
        }
        PlacementCommand::RecordBaseLost { evidence } => {
            decide_base_lost(state, evidence, run_epoch)?
        }
    };
    Ok(with_epoch(state.epoch, run_epoch, events))
}

fn with_epoch(stored: Epoch, run_epoch: Epoch, events: Vec<PlacementEvent>) -> Vec<PlacementEvent> {
    if events.is_empty() || run_epoch <= stored {
        return events;
    }
    let mut all = Vec::with_capacity(events.len() + 1);
    all.push(PlacementEvent::PlacementEpochAdvanced(
        PlacementEpochAdvanced { epoch: run_epoch },
    ));
    all.extend(events);
    all
}

/// The stream is one host and one digest: a request for another is refused. A request while
/// the placement is under way records nothing, so a second pin of the digest never starts a
/// second pull; after an eviction or a failure it starts again.
fn decide_request(
    state: &PlacementState,
    host_id: HostId,
    digest: ImageDigest,
    runner_version: RunnerVersion,
) -> Decision {
    let other_host = state.host_id.as_ref().is_some_and(|h| *h != host_id);
    let other_digest = state.digest.as_ref().is_some_and(|d| *d != digest);
    if other_host || other_digest {
        return Err(PlacementRejection::PlacementDiffers);
    }
    match state.phase {
        PlacementPhase::Unrequested | PlacementPhase::Evicted | PlacementPhase::Failed => {
            Ok(vec![PlacementEvent::PlacementRequested(
                PlacementRequested {
                    host_id,
                    digest,
                    runner_version,
                },
            )])
        }
        PlacementPhase::Wanted
        | PlacementPhase::Pulling
        | PlacementPhase::Pulled
        | PlacementPhase::Materialised
        | PlacementPhase::Evicting => Ok(vec![]),
    }
}

/// The directive due in `state`, if any.
fn due(state: &PlacementState) -> Result<PlacementDirective, PlacementRejection> {
    match state.phase {
        PlacementPhase::Unrequested => Err(PlacementRejection::NotRequested),
        PlacementPhase::Wanted => Ok(PlacementDirective::PullImage),
        PlacementPhase::Pulled | PlacementPhase::Materialised => match state.wanted {
            Some(runner_version) if state.base != Some(runner_version) => {
                Ok(PlacementDirective::MaterialiseImage { runner_version })
            }
            Some(_) | None => Err(PlacementRejection::NothingToIssue),
        },
        PlacementPhase::Evicting => {
            let whole = state.eviction == Some(EvictionScope::Placement);
            let target = state.previous.or(if whole { state.base } else { None });
            target
                .map(|runner_version| PlacementDirective::EvictImage { runner_version })
                .ok_or(PlacementRejection::NothingToIssue)
        }
        PlacementPhase::Pulling | PlacementPhase::Evicted | PlacementPhase::Failed => {
            Err(PlacementRejection::NothingToIssue)
        }
    }
}

/// One directive at a time: while one is pending, in flight or unknown, nothing else is issued,
/// so a host pulls a digest at most once at a time. Pinned by
/// `tests/placement/rules.rs::should_pull_once_when_a_pull_is_pending_or_unknown`.
fn decide_issue(
    state: &PlacementState,
    directive_id: DirectiveId,
    deadline: Deadline,
    pins: Vec<PinMark>,
) -> Decision {
    if state.phase == PlacementPhase::Unrequested {
        return Err(PlacementRejection::NotRequested);
    }
    if state.pending.is_some() {
        return Err(PlacementRejection::DirectivePending);
    }
    let directive = due(state)?;
    Ok(vec![PlacementEvent::PlacementDirectiveIssued(
        PlacementDirectiveIssued {
            directive_id,
            directive,
            deadline,
            pins: Some(pins),
        },
    )])
}

/// The pending directive an answer names.
fn pending_for(
    state: &PlacementState,
    directive_id: DirectiveId,
) -> Result<Pending, PlacementRejection> {
    if state.phase == PlacementPhase::Unrequested {
        return Err(PlacementRejection::NotRequested);
    }
    state
        .pending
        .filter(|p| p.directive_id == directive_id)
        .ok_or(PlacementRejection::NotPending)
}

/// The relay sent the pending directive: recorded once, while its outcome is in flight, with
/// the run epoch of the session that carried it (the command's).
fn decide_sent(
    state: &PlacementState,
    directive_id: DirectiveId,
    deadline: Deadline,
    epoch: Epoch,
) -> Decision {
    let pending = pending_for(state, directive_id)?;
    match pending.outcome {
        PendingOutcome::InFlight if !pending.sent => {
            Ok(vec![PlacementEvent::PlacementDirectiveSent(
                PlacementDirectiveSent {
                    directive_id,
                    deadline,
                    epoch: Some(epoch),
                },
            )])
        }
        PendingOutcome::InFlight | PendingOutcome::Unknown { .. } => Ok(vec![]),
    }
}

fn pending_pull(
    state: &PlacementState,
    directive_id: DirectiveId,
) -> Result<(), PlacementRejection> {
    match pending_for(state, directive_id)?.directive {
        PlacementDirective::PullImage => Ok(()),
        PlacementDirective::MaterialiseImage { .. } | PlacementDirective::EvictImage { .. } => {
            Err(PlacementRejection::NotPending)
        }
    }
}

fn decide_pulled(state: &PlacementState, directive_id: DirectiveId) -> Decision {
    pending_pull(state, directive_id)?;
    Ok(vec![PlacementEvent::ImagePulled(ImagePulled {
        directive_id,
    })])
}

fn decide_drift(
    state: &PlacementState,
    directive_id: DirectiveId,
    observed: ImageDigest,
) -> Decision {
    pending_pull(state, directive_id)?;
    let Some(expected) = state.digest.clone() else {
        return Err(PlacementRejection::NotRequested);
    };
    if observed == expected {
        return Err(PlacementRejection::NoDrift);
    }
    Ok(vec![
        PlacementEvent::ImageDriftDetected(ImageDriftDetected {
            directive_id,
            expected,
            observed,
        }),
        PlacementEvent::PlacementFailed(PlacementFailed {}),
    ])
}

fn decide_materialised(
    state: &PlacementState,
    directive_id: DirectiveId,
    disk_bytes: Option<u64>,
) -> Decision {
    match pending_for(state, directive_id)?.directive {
        PlacementDirective::MaterialiseImage { runner_version } => {
            Ok(vec![PlacementEvent::ImageMaterialised(ImageMaterialised {
                directive_id,
                runner_version,
                disk_bytes,
            })])
        }
        PlacementDirective::PullImage | PlacementDirective::EvictImage { .. } => {
            Err(PlacementRejection::NotPending)
        }
    }
}

fn decide_evicted(state: &PlacementState, directive_id: DirectiveId) -> Decision {
    match pending_for(state, directive_id)?.directive {
        PlacementDirective::EvictImage { runner_version } => {
            Ok(vec![PlacementEvent::ImageEvicted(ImageEvicted {
                directive_id,
                runner_version,
            })])
        }
        PlacementDirective::PullImage | PlacementDirective::MaterialiseImage { .. } => {
            Err(PlacementRejection::NotPending)
        }
    }
}

/// A refused pull or first materialisation fails the placement; a refused refresh or eviction
/// leaves the materialised base as it was.
fn decide_refused(
    state: &PlacementState,
    directive_id: DirectiveId,
    reason: RefusalReason,
    now: Millis,
) -> Decision {
    let pending = pending_for(state, directive_id)?;
    let fails = match pending.directive {
        PlacementDirective::PullImage => true,
        PlacementDirective::MaterialiseImage { .. } => state.base.is_none(),
        PlacementDirective::EvictImage { .. } => false,
    };
    let mut events = vec![PlacementEvent::PlacementDirectiveRefused(
        PlacementDirectiveRefused {
            directive_id,
            reason,
            at: Some(now),
        },
    )];
    if fails {
        events.push(PlacementEvent::PlacementFailed(PlacementFailed {}));
    }
    Ok(events)
}

/// The host declined: what was due stays due and the placement waits. A decline that comes once the
/// outcome is unknown says that nothing was done, and is no decline: it would count a silence.
/// Pinned by `tests/placement/waits.rs::should_keep_what_was_due_when_the_host_declines` and
/// `should_read_a_late_decline_as_not_applied_when_the_outcome_is_unknown`.
fn decide_declined(
    state: &PlacementState,
    directive_id: DirectiveId,
    (reason, dimension): (WaitReason, Option<Dimension>),
    now: Millis,
) -> Decision {
    match pending_for(state, directive_id)?.outcome {
        PendingOutcome::Unknown { .. } => decide_not_applied(state, directive_id, now),
        PendingOutcome::InFlight => Ok(vec![PlacementEvent::PlacementDirectiveDeclined(
            PlacementDirectiveDeclined {
                directive_id,
                reason,
                dimension,
                at: now,
            },
        )]),
    }
}

/// Only what was never sent is taken back: it did nothing (ADR 0025). The relay records the sending
/// before it sends, so of the two the stream takes one. Pinned by
/// `tests/placement/waits.rs::should_take_back_only_what_was_not_sent_when_it_is_withdrawn`.
fn decide_withdrawal(state: &PlacementState, directive_id: Option<DirectiveId>) -> Decision {
    let held = match directive_id {
        Some(directive_id) => {
            let pending = pending_for(state, directive_id)?;
            if pending.sent || pending.outcome != PendingOutcome::InFlight {
                return Err(PlacementRejection::AlreadySent);
            }
            true
        }
        None => state.phase == PlacementPhase::Evicting && state.pending.is_none(),
    };
    if state.phase == PlacementPhase::Unrequested {
        return Err(PlacementRejection::NotRequested);
    }
    if !held {
        return Err(PlacementRejection::NothingToWithdraw);
    }
    Ok(vec![PlacementEvent::PlacementDirectiveWithdrawn(
        PlacementDirectiveWithdrawn { directive_id },
    )])
}

/// Of an unknown build or eviction, or of a base the host refused to evict. Pinned by
/// `tests/placement/waits.rs::should_fail_only_without_a_base_that_serves_when_something_is_left_behind`
/// and `should_give_up_the_base_when_its_refused_eviction_can_never_go`.
fn decide_left_behind(state: &PlacementState, directive_id: Option<DirectiveId>) -> Decision {
    let runner_version = if let Some(directive_id) = directive_id {
        let pending = pending_for(state, directive_id)?;
        let runner_version = match pending.directive {
            PlacementDirective::PullImage => return Err(PlacementRejection::NotPending),
            PlacementDirective::MaterialiseImage { runner_version }
            | PlacementDirective::EvictImage { runner_version } => runner_version,
        };
        if pending.outcome == PendingOutcome::InFlight {
            return Err(PlacementRejection::OutcomeNotUnknown);
        }
        runner_version
    } else {
        if state.phase == PlacementPhase::Unrequested {
            return Err(PlacementRejection::NotRequested);
        }
        state
            .eviction_refused
            .filter(|_| state.pending.is_none() && state.phase == PlacementPhase::Materialised)
            .ok_or(PlacementRejection::NothingLeftBehind)?
    };
    Ok(vec![PlacementEvent::PlacementLeftBehind(
        PlacementLeftBehind {
            directive_id,
            runner_version,
        },
    )])
}

/// I10: only a sent directive has an unknown outcome (one held unsent did nothing, ADR 0025),
/// once its deadline passed or, before it, under a later run epoch than the one it was sent in
/// (DP-08's decision B, owner 2026-12-21: the data plane answers only in the session it ran in,
/// and a sent directive is not sent again in a later run (recovery makes it `Unknown` before the
/// relay starts; within a run the relay re-sends on redelivery), so no answer can come). A send
/// that recorded no epoch (`PlacementDirectiveSent` v1) waits for its deadline. Only an
/// observation (an answer or a complete listing) makes the outcome known again. Pinned by
/// `tests/placement/rules.rs::should_make_a_sent_directive_unknown_when_a_later_run_records_it`,
/// `should_refuse_an_unknown_outcome_at_a_later_run_when_the_directive_was_held` and
/// `should_wait_for_the_deadline_at_a_later_run_when_the_send_recorded_no_epoch`.
///
/// A `tart` call that the ended run left at work is named as open in the new run's listing, which then
/// settles nothing of its image or base (CP-26, ADR 0087). One started by a version without that lock
/// is not seen: a listing can settle the directive as not applied beside it (`doc/tasks.md`, DP-08's
/// residual).
fn decide_unknown(
    state: &PlacementState,
    directive_id: DirectiveId,
    now: Millis,
    run_epoch: Epoch,
) -> Decision {
    let pending = pending_for(state, directive_id)?;
    let run_ended = pending.sent_epoch.is_some_and(|sent| sent < run_epoch);
    match pending.outcome {
        PendingOutcome::Unknown { .. } => Ok(vec![]),
        PendingOutcome::InFlight if !pending.sent => Err(PlacementRejection::NotSent),
        PendingOutcome::InFlight if !pending.deadline.is_expired(now) && !run_ended => {
            Err(PlacementRejection::DeadlineNotPassed)
        }
        PendingOutcome::InFlight => Ok(vec![PlacementEvent::PlacementOutcomeUnknown(
            PlacementOutcomeUnknown {
                directive_id,
                since: now,
            },
        )]),
    }
}

fn decide_not_applied(state: &PlacementState, directive_id: DirectiveId, now: Millis) -> Decision {
    match pending_for(state, directive_id)?.outcome {
        PendingOutcome::Unknown { .. } => Ok(vec![PlacementEvent::PlacementDirectiveNotApplied(
            PlacementDirectiveNotApplied {
                directive_id,
                at: Some(now),
            },
        )]),
        PendingOutcome::InFlight => Err(PlacementRejection::OutcomeNotUnknown),
    }
}

/// Refresh, rollback and eviction start only from a materialised base with nothing pending.
fn materialised_idle(state: &PlacementState) -> Result<(), PlacementRejection> {
    match state.phase {
        PlacementPhase::Unrequested => Err(PlacementRejection::NotRequested),
        PlacementPhase::Materialised if state.pending.is_some() => {
            Err(PlacementRejection::DirectivePending)
        }
        PlacementPhase::Materialised => Ok(()),
        PlacementPhase::Wanted
        | PlacementPhase::Pulling
        | PlacementPhase::Pulled
        | PlacementPhase::Evicting
        | PlacementPhase::Evicted
        | PlacementPhase::Failed => Err(PlacementRejection::NotMaterialised),
    }
}

/// A placement holds at most two bases, the pointed-at one and the previous one (ADR 0039: "one
/// base per pinned digest plus the previous one"): a refresh while the previous is kept is
/// refused until it is evicted.
fn decide_refresh(state: &PlacementState, runner_version: RunnerVersion) -> Decision {
    materialised_idle(state)?;
    if state.base == Some(runner_version) || state.wanted == Some(runner_version) {
        return Ok(vec![]);
    }
    if state.previous.is_some() {
        return Err(PlacementRejection::PreviousBaseHeld);
    }
    Ok(vec![PlacementEvent::BaseRefreshRequested(
        BaseRefreshRequested { runner_version },
    )])
}

/// The base pointer moves back to the previous base, and the base it leaves becomes the
/// previous one. Pinned by
/// `tests/placement/rules.rs::should_point_back_at_the_previous_base_when_rolled_back`.
fn decide_rollback(state: &PlacementState) -> Decision {
    materialised_idle(state)?;
    let (Some(to), Some(from)) = (state.previous, state.base) else {
        return Err(PlacementRejection::NoPreviousBase);
    };
    Ok(vec![PlacementEvent::BaseRolledBack(BaseRolledBack {
        to,
        from,
    })])
}

/// P17: eviction only from `Materialised`, with nothing pending and zero references (the count
/// is the policy's; the data plane re-checks it against its base set). Pinned by
/// `tests/placement/rules.rs::should_refuse_eviction_when_the_base_is_referenced`.
fn decide_eviction(state: &PlacementState, scope: EvictionScope, references: u32) -> Decision {
    if state.phase == PlacementPhase::Unrequested {
        return Err(PlacementRejection::NotRequested);
    }
    let evicting = state.phase == PlacementPhase::Evicting && state.eviction == Some(scope);
    if references > 0 && (evicting || state.phase == PlacementPhase::Materialised) {
        return Err(PlacementRejection::BaseReferenced);
    }
    if evicting {
        return Ok(vec![]);
    }
    materialised_idle(state)?;
    match scope {
        EvictionScope::Previous if state.previous.is_none() => {
            Err(PlacementRejection::NoPreviousBase)
        }
        EvictionScope::Previous | EvictionScope::Placement => {
            Ok(vec![PlacementEvent::EvictionRequested(EvictionRequested {
                scope,
            })])
        }
    }
}

/// What a placement stands on is gone, and it is to be pulled again: only from `Pulled` or
/// `Materialised`, and never over a directive recorded as sent, whose outcome is resolved first.
/// One held unsent did nothing (ADR 0025) and is dropped with what it needed. Pinned by
/// `tests/placement/rules.rs::should_pull_again_when_its_base_is_lost`,
/// `should_drop_a_held_directive_when_its_base_is_lost` and
/// `should_lose_nothing_when_the_listing_is_not_later_or_a_directive_was_sent`.
fn decide_base_lost(state: &PlacementState, evidence: LossEvidence, run_epoch: Epoch) -> Decision {
    match state.phase {
        PlacementPhase::Unrequested => return Err(PlacementRejection::NotRequested),
        PlacementPhase::Pulled | PlacementPhase::Materialised => {}
        PlacementPhase::Wanted
        | PlacementPhase::Pulling
        | PlacementPhase::Evicting
        | PlacementPhase::Evicted
        | PlacementPhase::Failed => return Err(PlacementRejection::NothingLost),
    }
    let sent = state
        .pending
        .is_some_and(|p| p.sent || p.outcome != PendingOutcome::InFlight);
    if sent {
        return Err(PlacementRejection::DirectivePending);
    }
    let not_later = state.made_epoch.is_some_and(|made| run_epoch <= made);
    // only a base can be confirmed within its run: the model has no such rule for an image
    let confirmed =
        evidence == LossEvidence::Confirmed && state.phase == PlacementPhase::Materialised;
    if !confirmed && not_later {
        return Err(PlacementRejection::ListingNotLater);
    }
    Ok(vec![PlacementEvent::BaseLost(BaseLost {})])
}

/// Applies one recorded event.
#[must_use]
pub fn evolve(mut state: PlacementState, event: &PlacementEvent) -> PlacementState {
    match event {
        PlacementEvent::PlacementEpochAdvanced(e) => state.epoch = e.epoch,
        PlacementEvent::PlacementRequested(e) => {
            state.phase = PlacementPhase::Wanted;
            state.host_id = Some(e.host_id.clone());
            state.digest = Some(e.digest.clone());
            state.wanted = Some(e.runner_version);
            state.failure = None;
            state.waiting = None;
        }
        PlacementEvent::PlacementDirectiveIssued(e) => {
            state.issued_for.clone_from(&e.pins);
            state.eviction_refused = None;
            state.stall = tried(state.stall);
            state.pending = Some(Pending {
                directive_id: e.directive_id,
                directive: e.directive,
                deadline: e.deadline,
                sent: false,
                sent_epoch: None,
                outcome: PendingOutcome::InFlight,
            });
            state.phase = evolve_issued_phase(state.phase, e.directive);
        }
        PlacementEvent::PlacementDirectiveSent(e) => {
            if let Some(pending) = state.pending.as_mut() {
                pending.sent = true;
                pending.deadline = e.deadline;
                pending.sent_epoch = e.epoch;
            }
        }
        PlacementEvent::PlacementOutcomeUnknown(e) => {
            if let Some(pending) = state.pending.as_mut() {
                pending.outcome = PendingOutcome::Unknown { since: e.since };
            }
        }
        PlacementEvent::PlacementDirectiveNotApplied(e) => {
            state.stall = Some(stalled(state.stall.as_ref(), e.at));
            state = evolve_undone(state);
        }
        PlacementEvent::PlacementDirectiveRefused(e) => state = evolve_refused(state, e),
        PlacementEvent::PlacementDirectiveDeclined(e) => {
            let before = state.waiting;
            state.pending = None;
            state.phase = evolve_undone_phase(state.phase);
            state.stall = None;
            state.waiting = Some(Waiting {
                reason: e.reason,
                dimension: e.dimension,
                since: before.map_or(e.at, |w| w.since),
                last: e.at,
                declines: before.map_or(0, |w| w.declines).saturating_add(1),
                epoch: state.epoch,
            });
        }
        PlacementEvent::PlacementDirectiveWithdrawn(_) => state = evolve_undone(state),
        PlacementEvent::PlacementLeftBehind(e) => state = evolve_left_behind(state, e),
        PlacementEvent::ImagePulled(_) => {
            state = answered(state);
            state.made_epoch = Some(made_epoch(&state));
            state.pending = None;
            state.phase = PlacementPhase::Pulled;
        }
        PlacementEvent::ImageDriftDetected(_) => {
            state = answered(state);
            state.pending = None;
            state.failure = Some(PlacementFailure::Drift);
        }
        PlacementEvent::PlacementFailed(_) => state.phase = PlacementPhase::Failed,
        PlacementEvent::ImageMaterialised(e) => {
            state = answered(state);
            state.left_behind.remove(&e.runner_version);
            state.made_epoch = Some(made_epoch(&state));
            state.pending = None;
            if state.base != Some(e.runner_version) {
                state.previous = state.base;
            }
            state.base = Some(e.runner_version);
            state.wanted = Some(e.runner_version);
            state.phase = PlacementPhase::Materialised;
            if e.disk_bytes.is_some() {
                state.disk_bytes = e.disk_bytes;
            }
        }
        PlacementEvent::BaseRefreshRequested(e) => state.wanted = Some(e.runner_version),
        PlacementEvent::BaseRolledBack(e) => {
            state.base = Some(e.to);
            state.previous = Some(e.from);
            state.wanted = Some(e.to);
            state.waiting = None;
            // it was of the base that serves now
            state.eviction_refused = None;
        }
        PlacementEvent::EvictionRequested(e) => {
            state.phase = PlacementPhase::Evicting;
            state.eviction = Some(e.scope);
            state.wanted = state.base;
            state.waiting = None;
            state.eviction_refused = None;
            state.stall = tried(state.stall);
        }
        PlacementEvent::ImageEvicted(e) => {
            state = answered(state);
            state.pending = None;
            state = evolve_evicted(state, e.runner_version);
        }
        PlacementEvent::BaseLost(_) => {
            state.phase = PlacementPhase::Wanted;
            state.base = None;
            state.previous = None;
            state.eviction = None;
            state.pending = None;
            state.made_epoch = None;
            state.waiting = None;
            state.eviction_refused = None;
        }
    }
    state
}

/// The epoch the pending directive was sent in; the placement's own when the send recorded
/// none.
fn made_epoch(state: &PlacementState) -> Epoch {
    state
        .pending
        .and_then(|p| p.sent_epoch)
        .unwrap_or(state.epoch)
}

const fn evolve_issued_phase(
    phase: PlacementPhase,
    directive: PlacementDirective,
) -> PlacementPhase {
    match directive {
        PlacementDirective::PullImage => PlacementPhase::Pulling,
        PlacementDirective::MaterialiseImage { .. } | PlacementDirective::EvictImage { .. } => {
            phase
        }
    }
}

/// The placement once the host said what became of its directive: nothing waits any more.
fn answered(mut state: PlacementState) -> PlacementState {
    state.waiting = None;
    state.stall = None;
    state.eviction_refused = None;
    state
}

/// The pace once its next try began: it rests no more, and what it counted stays.
fn tried(stall: Option<Stall>) -> Option<Stall> {
    stall.map(|stall| Stall {
        resting: false,
        ..stall
    })
}

/// The pace after one more try without anything done, which ended `at`; one before CP-26 has no
/// time, and waits for nothing.
fn stalled(before: Option<&Stall>, at: Option<Millis>) -> Stall {
    Stall {
        tries: before.map_or(0, |s| s.tries).saturating_add(1),
        at: at.unwrap_or(Millis::new(0)),
        resting: at.is_some(),
    }
}

/// The placement once its directive did nothing: a pull or a build is due again, waiting as before,
/// and an eviction is decided anew.
fn evolve_undone(mut state: PlacementState) -> PlacementState {
    state.pending = None;
    if state.phase == PlacementPhase::Evicting {
        state.phase = PlacementPhase::Materialised;
        state.eviction = None;
        state.waiting = None;
    }
    state.phase = evolve_undone_phase(state.phase);
    state
}

/// Something stands under the base's name. The previous base is counted no more; a refresh is
/// dropped; and without a base that serves the placement has failed.
fn evolve_left_behind(mut state: PlacementState, e: &PlacementLeftBehind) -> PlacementState {
    // giving up a refused base is no answer to a try, so the pace goes on
    let stall = state.stall.clone();
    state = answered(state);
    state.pending = None;
    state.eviction = None;
    state.left_behind.insert(e.runner_version);
    if state.previous == Some(e.runner_version) {
        state.previous = None;
        if e.directive_id.is_none() {
            state.stall = tried(stall);
        }
    } else if state.base == Some(e.runner_version) {
        state.base = None;
    }
    state.wanted = state.base.or(state.wanted);
    if state.base.is_some() {
        state.phase = PlacementPhase::Materialised;
    } else {
        state.phase = PlacementPhase::Failed;
        state.failure = Some(PlacementFailure::LeftBehind(e.runner_version));
    }
    state
}

const fn evolve_undone_phase(phase: PlacementPhase) -> PlacementPhase {
    match phase {
        PlacementPhase::Pulling => PlacementPhase::Wanted,
        PlacementPhase::Unrequested
        | PlacementPhase::Wanted
        | PlacementPhase::Pulled
        | PlacementPhase::Materialised
        | PlacementPhase::Evicting
        | PlacementPhase::Evicted
        | PlacementPhase::Failed => phase,
    }
}

/// A refused pull or first materialisation records its reason (`PlacementFailed` follows); a
/// refused refresh keeps the base pointer; a refused eviction returns to `Materialised`, and keeps
/// the pace of the tries, or the next pass would ask for it again at once.
fn evolve_refused(mut state: PlacementState, e: &PlacementDirectiveRefused) -> PlacementState {
    let reason = e.reason;
    let evicted = state.pending.and_then(|p| match p.directive {
        PlacementDirective::EvictImage { runner_version } => Some(runner_version),
        PlacementDirective::PullImage | PlacementDirective::MaterialiseImage { .. } => None,
    });
    let stall = stalled(state.stall.as_ref(), e.at);
    state = answered(state);
    state.pending = None;
    if evicted.is_some() {
        state.stall = Some(stall);
        state.eviction_refused = evicted;
    }
    match state.phase {
        PlacementPhase::Pulling | PlacementPhase::Pulled => {
            state.failure = Some(PlacementFailure::Refused(reason));
        }
        PlacementPhase::Materialised => state.wanted = state.base,
        PlacementPhase::Evicting => {
            state.phase = PlacementPhase::Materialised;
            state.eviction = None;
        }
        PlacementPhase::Unrequested
        | PlacementPhase::Wanted
        | PlacementPhase::Evicted
        | PlacementPhase::Failed => {}
    }
    state
}

/// Removes the evicted base; with none left the placement is `Evicted`, and an eviction of the
/// previous base alone returns to `Materialised`.
fn evolve_evicted(mut state: PlacementState, runner_version: RunnerVersion) -> PlacementState {
    if state.previous == Some(runner_version) {
        state.previous = None;
    } else if state.base == Some(runner_version) {
        state.base = None;
        state.wanted = None;
    }
    if state.base.is_none() && state.previous.is_none() {
        state.phase = PlacementPhase::Evicted;
        state.eviction = None;
    } else if state.eviction == Some(EvictionScope::Previous) {
        state.phase = PlacementPhase::Materialised;
        state.eviction = None;
    }
    state
}
