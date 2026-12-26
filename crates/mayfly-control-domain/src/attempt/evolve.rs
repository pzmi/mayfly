//! `evolve` for the attempt: total, since a recorded event happened. Every match is explicit
//! (`ARCH-exhaustive-transition`).

use super::decide::read_of;
use super::events::{AttemptEvent, VmObservedStopped, VmStopped};
use super::state::{
    AttemptState, Diagnostics, DirectiveTag, Identity, Jit, Outcome, Pending, Phase,
    QuarantineReason, Stage, Stalled, StopDeregistration, VmCondition, never_began, questions,
    tries_after,
};
use crate::event::DomainEvent as _;

/// Applies one event to the state.
#[must_use]
pub fn evolve(state: AttemptState, event: &AttemptEvent) -> AttemptState {
    let mut s = state;
    let before = s.pending;
    match event {
        AttemptEvent::AttemptStarted(e) => {
            s.phase = Phase::Reserved;
            s.identity = Some(Identity {
                attempt_id: e.attempt_id,
                host_id: e.host_id.clone(),
                slot: e.slot,
                generation: e.generation,
                vm_name: e.vm_name.clone(),
                pool: e.pool.clone(),
                image_digest: e.image_digest.clone(),
                retry_budget: e.retry_budget,
            });
            s.epoch = e.epoch;
        }
        AttemptEvent::DirectiveIssued(e) => {
            let tag = e.kind.tag();
            // a read of unknown outcome asked again (CP-17): unknown since the same instant, and no
            // new try; no other directive is issued while one is pending
            let silent = s.pending.filter(|p| p.outcome != Outcome::InFlight);
            s.pending = Some(Pending {
                directive_id: e.directive_id,
                tag,
                outcome: silent.map_or(Outcome::InFlight, |p| p.outcome),
                deadline: e.deadline,
                sent: false,
                not_begun: false,
                older: false,
                earlier: silent.as_ref().map_or(0, questions),
                unbegun: silent.as_ref().map_or(0, never_began),
            });
            let counted = match tag {
                DirectiveTag::CloneVm
                | DirectiveTag::StartVm
                | DirectiveTag::VerifyGuest
                | DirectiveTag::StopVm
                | DirectiveTag::DeleteVm => true,
                DirectiveTag::LaunchRunner | DirectiveTag::ExportDiagnostics => false,
            };
            if counted && silent.is_none() {
                s.tries = s.tries.saturating_add(1);
            }
            s.phase = evolve_issued_phase(s.phase, tag);
        }
        AttemptEvent::DirectiveSent(e) => {
            s.pending = s.pending.map(|pending| {
                if pending.directive_id == e.directive_id {
                    Pending {
                        sent: true,
                        deadline: e.deadline,
                        ..pending
                    }
                } else {
                    pending
                }
            });
        }
        AttemptEvent::DirectiveRefused(..) => {
            s.pending = None;
        }
        AttemptEvent::DirectiveObservedNotApplied(..) => {
            if let Some(pending) = s.pending.take() {
                s.tries = tries_after(s.tries, &pending);
            }
        }
        AttemptEvent::DirectiveOutcomeUnknown(e) => {
            if !e.not_begun {
                s.stalled = None;
            } else if let Some(pending) = s.pending.filter(|_| e.folder_unseen) {
                let row = s.stalled.filter(|row| row.tag == pending.tag);
                s.stalled = Some(Stalled {
                    tag: pending.tag,
                    directive_id: e.directive_id,
                    since: row.map_or(e.since, |row| row.since),
                    last: row.map(|_| e.since),
                });
            }
            s.pending = s.pending.map(|pending| Pending {
                outcome: Outcome::Unknown { since: e.since },
                not_begun: e.not_begun,
                ..pending
            });
        }
        AttemptEvent::VmCloned(e) => {
            s.pending = None;
            s.instance_id = Some(e.instance_id.clone());
            s.phase = Phase::Booting;
            s.tries = 0;
        }
        AttemptEvent::VmBooted(..) => {
            s.pending = None;
            s.vm_running = true;
            s.phase = Phase::Verifying;
            s.tries = 0;
        }
        AttemptEvent::GuestVerified(..) => {
            s.pending = None;
            s.fresh_verification = s.phase == Phase::Activating;
            s.tries = 0;
        }
        AttemptEvent::GuestRejected(..) | AttemptEvent::VerificationGivenUp(..) => {
            s.pending = None;
        }
        AttemptEvent::RunnerLaunched(..) => {
            s.pending = None;
            s.phase = Phase::Listening;
        }
        AttemptEvent::StaleObservationIgnored(..) => {}
        AttemptEvent::AttemptPrepared(..) => {
            s.phase = Phase::Prepared;
            s.tries = 0;
        }
        AttemptEvent::ActivationStarted(e) => {
            s.phase = Phase::Activating;
            s.grant_ref = Some(e.grant_ref);
            s.fresh_verification = false;
            s.tries = 0;
        }
        AttemptEvent::JitHandleIssued(e) => s.jit = Jit::Issued(e.handle_id),
        AttemptEvent::JitHandleTaken(e) => s.jit = Jit::Taken(e.handle_id),
        AttemptEvent::JitHandleOrphaned(e) => s.jit = Jit::Orphaned(e.handle_id),
        AttemptEvent::RunnerLaunchUnknown(..) => {
            s.pending = None;
            s.jit = evolve_presumed_taken(s.jit);
        }
        AttemptEvent::JobBound(e) => {
            s.job_binding = Some(e.request_id);
            s.retirement_requested = None;
            s.phase = Phase::Busy;
        }
        AttemptEvent::RunnerExited(..) => {
            s.runner_exited = true;
            s.phase = evolve_exited_phase(s.phase);
        }
        AttemptEvent::VmObservedStopped(..) => {
            s.vm_running = false;
            s.phase = evolve_stopped_phase(s.phase);
        }
        AttemptEvent::AttemptBackedOff(e) => {
            s.pending = None;
            s.phase = Phase::Backoff {
                stage: e.stage,
                n: e.n,
            };
        }
        AttemptEvent::RetirementRequested(e) => s.retirement_requested = Some(e.reason),
        AttemptEvent::RetirementWithdrawn(..) => s.retirement_requested = None,
        AttemptEvent::AttemptRetired(e) => {
            s.retire_reason = Some(e.reason);
            s.retirement_requested = None;
            s.stop_deregistration = StopDeregistration::NotNeeded;
            s.pending = None;
            s.tries = 0;
            s.phase = match s.instance_id {
                Some(..) => Phase::Retiring,
                None => Phase::Deleted,
            };
        }
        AttemptEvent::DiagnosticsExported(..) => {
            s.pending = None;
            s.diagnostics = Diagnostics::Exported;
        }
        AttemptEvent::DiagnosticsLost(..) => {
            s.pending = None;
            s.diagnostics = Diagnostics::Lost;
        }
        AttemptEvent::VmStopped(..) => {
            s.pending = None;
            s.vm_running = false;
            s.tries = 0;
            s.phase = evolve_stopped_phase(s.phase);
        }
        AttemptEvent::VmDeleted(..) => {
            s.pending = None;
            s.vm_running = false;
            s.phase = Phase::Deleted;
        }
        AttemptEvent::AttemptLost(..) => {
            s.pending = None;
            s.vm_running = false;
            s.phase = Phase::Lost;
        }
        AttemptEvent::AttemptAbandoned(..) => {
            s.pending = None;
            s.vm_running = false;
            s.phase = Phase::Lost;
            s.cleanup_held = false;
            s.abandoned = true;
            s.stop_deregistration = StopDeregistration::NotNeeded;
        }
        AttemptEvent::VmVanished(e) => {
            s.pending = None;
            s.vm_running = false;
            s.phase = Phase::Lost;
            s.vanished = Some(e.discovered_by);
            // no VM is left to stop, so a quarantine stop's deregistration is moot (ADR 0076)
            s.stop_deregistration = StopDeregistration::NotNeeded;
        }
        AttemptEvent::AttemptQuarantined(e) => {
            // entering quarantine restarts the count of stops and has nothing to wait for
            // until its `StopDeregistrationRequested`; staying in it changes neither
            let entering = match s.phase {
                Phase::Quarantined { .. } => false,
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
                | Phase::Closed => true,
            };
            if entering {
                s.tries = 0;
                s.stop_deregistration = StopDeregistration::NotNeeded;
            }
            s.pending = None;
            s.retirement_requested = None;
            // a VM that vanished is not running: no stop is issued for it (ADR 0066)
            if e.reason == QuarantineReason::VmVanishedExternally {
                s.vm_running = false;
            }
            s.phase = Phase::Quarantined {
                reason: e.reason,
                vm: e.vm,
            };
        }
        AttemptEvent::AttemptAdopted(e) => {
            s.epoch = e.epoch;
            s.fresh_verification = false;
            // a read not recorded sent is sent again by this run, so what an answer said of it before the
            // restart no longer holds (CP-35)
            s.pending = s.pending.map(|pending| Pending {
                older: true,
                not_begun: pending.not_begun && (pending.sent || read_of(pending.tag).is_none()),
                ..pending
            });
        }
        AttemptEvent::StopDeregistrationRequested(..) => {
            s.stop_deregistration = StopDeregistration::Requested;
        }
        AttemptEvent::StopDeregistrationConfirmed(..) => {
            s.stop_deregistration = StopDeregistration::Confirmed;
        }
        AttemptEvent::StopDeregistrationRefusedBusy(..) => {
            s.stop_deregistration = StopDeregistration::RefusedBusy;
        }
        AttemptEvent::CleanupHeld(..) => s.cleanup_held = true,
        AttemptEvent::CleanupReleased(..) => s.cleanup_held = false,
        AttemptEvent::AttemptClosed(..) => s.phase = Phase::Closed,
    }
    // the row outlasts the listing that gives its try back, and a retirement that drops a question never
    // asked. It ends with a directive that began, one a listing shows done too, or with the attempt (CP-35)
    let over = match s.phase {
        Phase::Deleted | Phase::Lost | Phase::Closed => true,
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
        | Phase::Quarantined { .. } => false,
    };
    let ended = before.filter(|_| s.pending.is_none());
    let gives_back = matches!(
        event,
        AttemptEvent::DirectiveObservedNotApplied(..)
            | AttemptEvent::AttemptRetired(..)
            | AttemptEvent::AttemptBackedOff(..)
    );
    if over || ended.is_some_and(|pending| !(pending.not_begun && gives_back)) {
        s.stalled = None;
    }
    s
}

/// The phase a directive moves the attempt into: a clone leaves `Reserved`, a retry leaves
/// `Backoff` for its stage, a delete moves cleanup to `Deleting`.
const fn evolve_issued_phase(phase: Phase, tag: DirectiveTag) -> Phase {
    match phase {
        Phase::Reserved => Phase::Cloning,
        Phase::Backoff { stage, .. } => match stage {
            Stage::Clone => Phase::Cloning,
            Stage::Boot => Phase::Booting,
            Stage::Verify => Phase::Verifying,
            Stage::Activate => Phase::Activating,
        },
        Phase::Retiring => match tag {
            DirectiveTag::DeleteVm => Phase::Deleting,
            DirectiveTag::CloneVm
            | DirectiveTag::StartVm
            | DirectiveTag::VerifyGuest
            | DirectiveTag::LaunchRunner
            | DirectiveTag::ExportDiagnostics
            | DirectiveTag::StopVm => Phase::Retiring,
        },
        Phase::NotStarted
        | Phase::Cloning
        | Phase::Booting
        | Phase::Verifying
        | Phase::Prepared
        | Phase::Activating
        | Phase::Listening
        | Phase::Busy
        | Phase::Finished
        | Phase::Deleting
        | Phase::Deleted
        | Phase::Lost
        | Phase::Quarantined { .. }
        | Phase::Closed => phase,
    }
}

/// A runner that exits ends its service: Listening, Busy and a launch of unknown outcome are
/// `Finished`; elsewhere the exit is only recorded.
const fn evolve_exited_phase(phase: Phase) -> Phase {
    match phase {
        Phase::Listening | Phase::Busy | Phase::Activating => Phase::Finished,
        Phase::NotStarted
        | Phase::Reserved
        | Phase::Cloning
        | Phase::Booting
        | Phase::Verifying
        | Phase::Prepared
        | Phase::Finished
        | Phase::Retiring
        | Phase::Deleting
        | Phase::Deleted
        | Phase::Lost
        | Phase::Backoff { .. }
        | Phase::Quarantined { .. }
        | Phase::Closed => phase,
    }
}

/// Whether an event of type `event_type` says that a VM stopped, a quarantined one too, whose lease then
/// holds no memory (the quarantine policy reads only these beside the quarantine itself). It says what
/// [`evolve`] does with them: pinned by
/// `mayfly-control`'s `tests/store/quarantine.rs::should_name_the_events_that_stop_a_quarantined_vm_when_each_kind_is_folded`.
#[must_use]
pub fn says_stopped(event_type: &str) -> bool {
    [VmStopped::EVENT_TYPE, VmObservedStopped::EVENT_TYPE].contains(&event_type)
}

/// A quarantined VM that stops is recorded as stopped; no other phase changes on a stop.
const fn evolve_stopped_phase(phase: Phase) -> Phase {
    match phase {
        Phase::Quarantined { reason, .. } => Phase::Quarantined {
            reason,
            vm: VmCondition::Stopped,
        },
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
        | Phase::Closed => phase,
    }
}

/// A launch whose outcome is unknown counts as taken: the handle is never launched again
/// (I22).
const fn evolve_presumed_taken(jit: Jit) -> Jit {
    match jit {
        Jit::Issued(handle_id) => Jit::Taken(handle_id),
        Jit::None | Jit::Taken(..) | Jit::Orphaned(..) => jit,
    }
}
