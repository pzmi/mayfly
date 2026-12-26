//! What P15's breaker counts, read from one attempt's stream (`doc/domain-model.md` §7, the
//! CP-06 card): the attempt's **first** pool failure, if it had one, and the stage it is counted
//! under. Pure; the policy that issues `CountAttemptFailure` is
//! `mayfly_control::breaker`, and the model is `formal/breaker.qnt` (`failureAt`).
//!
//! A pool failure is one of:
//!
//! - a stage that failed for good: `AttemptBackedOff` with the retry budget spent, or
//!   `AttemptRetired{stage_failed}` when the attempt retired at once. When the host declined the
//!   last try (no room, safe mode, a stale epoch) nothing was tried and it is no failure (owner,
//!   2026-12-23; the stale epoch is the implementer's reading). Only that last answer decides,
//!   whatever the budget's earlier tries met. The hypervisor's refusal of a macOS guest is the
//!   host's too: the data plane answers it `insufficient_resources` (CP-18). So is
//!   `deadline_expired`: the time ran out before anything started (CP-23, the orchestrator's
//!   reading of the owner's rule);
//! - `AttemptRetired{launch_refused}`: the runner's launch was tried and failed (owner,
//!   2026-12-23), unless the host declined to try it, as above. A launch whose one-time config
//!   the data plane no longer held was not tried either (`launch_config_absent`, CP-23, the
//!   orchestrator's reading): it does not count when a restart had orphaned the config, which
//!   emptied the data plane's store with the session. Issued and lost in one session, only a
//!   fault of mayfly explains it, so it counts, and the breaker ends the loop;
//! - `AttemptRetired{jit_presumed_leaked}` of an attempt whose launch's outcome stayed unknown and
//!   whose registration knows no job (owner, 2026-12-23): treated like the unbound exit below.
//!   The launch stays recorded as unknown; what counts is that the attempt served no job. One
//!   that was answered, its handle orphaned by a restart, does not count;
//! - `VerificationGivenUp`: the guest answered none of the questions mayfly asked it, and was given up
//!   (owner, 2026-12-25). It counts whatever an earlier refusal said, and the retirement that follows
//!   is the same failure;
//! - `AttemptRetired{vm_stopped}` of an attempt whose verification nobody answered, once a question ran
//!   out of time in the session the stop was seen in (CP-17, the orchestrator's choice): a guest that
//!   hangs and shuts itself down at each boot. An operator's `tart stop` on such a VM looks the same,
//!   so it is one failure too. A restart, of mayfly or of the Mac, explains both the silence and the
//!   stop, so what ran out before it does not count; asked again afterwards, it does once that question
//!   is known to have run out ([`Silence`]);
//! - `GuestRejected`: the guest failed its identity challenge;
//! - `VmVanished`: a VM mayfly did not delete is gone (DEC-07), unless the attempt was
//!   quarantined: someone may have removed it by hand (owner, 2026-12-23);
//! - a runner that exited with no job of it known, once P12's grace was over (owner,
//!   2026-12-22): `AttemptRetired{vm_stopped}` whose last `RetirementRequested` comes after a
//!   `RunnerExited`, while the registration knows no job. A VM seen stopped retires with no
//!   exit recorded before it, recovery asks before any exit, and a drain gives another reason.
//!   That the order says so is pinned by
//!   `tests/attempt/lifecycle.rs::should_record_the_exit_before_the_retirement_only_when_an_unbound_exit_retires_as_vm_stopped`.
//!
//! **Only the first counts.** One attempt is one failure, whatever becomes of its VM later (a
//! rejected guest is quarantined, and its VM may vanish days after). The pool's own check, once
//! per attempt, covers only the failures it still keeps: not one outside the window, nor any
//! after an operator's reset, which a later event of the same attempt must not undo. Pinned by
//! `tests/attempt/failures.rs::should_name_only_the_first_failure_when_an_attempt_fails_twice`.

use mayfly_domain::DirectiveId;

use crate::attempt::{
    AttemptBackedOff, AttemptEvent, AttemptRetired, AttemptState, DirectiveTag, GuestRejected,
    Phase, RefusalReason, RetireReason, Stage, VerificationGivenUp, VmVanished, evolve,
    verification_unanswered,
};
use crate::event::{DomainEvent as _, EventSet as _};

/// Why an attempt counts as a failure of its pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCause {
    /// A stage failed with its retry budget spent, or its guest answered no verification.
    StageFailed,
    /// The runner's launch failed.
    LaunchFailed,
    /// The launch's outcome stayed unknown, and no job of the runner is known.
    LaunchUnknown,
    /// The guest failed its identity challenge.
    GuestRejected,
    /// The VM vanished outside mayfly.
    VmVanished,
    /// The runner exited, and no job of it is known.
    UnboundExit,
}

/// One attempt's failure, as the breaker counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolFailure {
    /// The index in the history of the event that is the failure.
    pub at: usize,
    /// Why.
    pub cause: FailureCause,
    /// The stage it is counted under: the one that failed, or the last one the attempt entered
    /// before it failed otherwise. A runner's exit is `activate`'s, whose directive launched it.
    pub stage: Stage,
}

/// Whether an event of type `event_type` can be a pool failure: the breaker policy passes the others
/// without a read. [`first_failure`] asks this too, so one missing here counts nowhere, not only in the
/// policy (pinned by `tests/attempt/failures.rs`, one test per cause).
#[must_use]
pub fn may_fail(event_type: &str) -> bool {
    [
        AttemptBackedOff::EVENT_TYPE,
        AttemptRetired::EVENT_TYPE,
        GuestRejected::EVENT_TYPE,
        VerificationGivenUp::EVENT_TYPE,
        VmVanished::EVENT_TYPE,
    ]
    .contains(&event_type)
}

/// The first pool failure in `history`, an attempt's stream from its first event, or `None`.
/// `job_known` says whether the attempt's registration recorded a job (`RegistrationConsumed`):
/// at a `vm_stopped` or `jit_presumed_leaked` retirement the registration is settled, so no later
/// fact changes it.
///
/// Pinned by `tests/attempt/failures.rs`, one test per cause and per end that must not count.
#[must_use]
pub fn first_failure(history: &[AttemptEvent], job_known: bool) -> Option<PoolFailure> {
    let mut state = AttemptState::initial();
    let mut stage = Stage::Clone;
    let mut silence = Silence::default();
    for (at, event) in history.iter().enumerate() {
        stage = entered(state.phase, stage);
        let hung = silence.ran_out() && verification_unanswered(&state);
        if may_fail(event.kind().event_type)
            && let Some(cause) = cause(&state, &history[..at], event, job_known, hung)
        {
            return Some(PoolFailure { at, cause, stage });
        }
        silence = silence.after(&state, event);
        state = evolve(state, event);
    }
    None
}

/// What the stream says of the verification nobody answered yet.
#[derive(Debug, Clone, Copy, Default)]
struct Silence {
    /// A question before the pending one was carried out and ran out of time in the current session.
    earlier: bool,
    /// The pending one did: its timeout was recorded. Taken back when the data plane says later that it
    /// never began. One asked while the outcome was unknown already, by a restart or since the one before
    /// it never began, is not known to have run out until another is asked after it, which is never done
    /// before its deadline, or until its own end is recorded, as it is after one whose folder was not
    /// read (CP-35).
    last: bool,
    /// A restart came since the last question was sent.
    cut_off: bool,
}

impl Silence {
    /// Whether a question that began ran out in the current session.
    const fn ran_out(self) -> bool {
        self.earlier || self.last
    }

    /// After `event`, which happened to an attempt in `state`. Pinned by
    /// `tests/attempt/failures.rs::should_count_a_hung_guest_seen_stopped_when_its_time_ran_out_in_the_session`,
    /// `should_count_nothing_when_no_question_to_the_stopped_guest_began` and
    /// `should_count_nothing_when_a_restart_explains_the_silence_and_the_stop`.
    fn after(self, state: &AttemptState, event: &AttemptEvent) -> Self {
        let asked = state
            .pending
            .is_some_and(|p| p.tag == DirectiveTag::VerifyGuest && p.sent && !p.not_begun);
        match event {
            AttemptEvent::AttemptAdopted(_) => Self {
                earlier: false,
                last: false,
                cut_off: true,
            },
            AttemptEvent::DirectiveSent(_) => Self {
                cut_off: false,
                ..self
            },
            AttemptEvent::DirectiveOutcomeUnknown(e) => Self {
                last: !e.not_begun && (self.last || (asked && !self.cut_off)),
                ..self
            },
            AttemptEvent::DirectiveIssued(_) => Self {
                earlier: verification_unanswered(state)
                    && (self.ran_out() || (asked && !self.cut_off)),
                last: false,
                ..self
            },
            _ => self,
        }
    }
}

fn cause(
    state: &AttemptState,
    before: &[AttemptEvent],
    event: &AttemptEvent,
    job_known: bool,
    hung: bool,
) -> Option<FailureCause> {
    match event {
        AttemptEvent::AttemptBackedOff(e) => state
            .identity
            .as_ref()
            .is_some_and(|identity| e.n >= identity.retry_budget && !host_declined(before))
            .then_some(FailureCause::StageFailed),
        AttemptEvent::AttemptRetired(e) => match e.reason {
            RetireReason::StageFailed => {
                (!host_declined(before)).then_some(FailureCause::StageFailed)
            }
            RetireReason::LaunchRefused => {
                (!host_declined(before)).then_some(FailureCause::LaunchFailed)
            }
            RetireReason::VmStopped if hung => Some(FailureCause::StageFailed),
            RetireReason::VmStopped => {
                (!job_known && exit_asked(before)).then_some(FailureCause::UnboundExit)
            }
            RetireReason::JitPresumedLeaked => {
                (!job_known && launch_unknown(before)).then_some(FailureCause::LaunchUnknown)
            }
            RetireReason::JobDone
            | RetireReason::Surplus
            | RetireReason::Drain
            | RetireReason::ImageReplaced
            | RetireReason::GuestDied
            | RetireReason::JitLost
            | RetireReason::QuarantineResolved => None,
        },
        AttemptEvent::VerificationGivenUp(_) => Some(FailureCause::StageFailed),
        AttemptEvent::GuestRejected(_) => Some(FailureCause::GuestRejected),
        AttemptEvent::VmVanished(_) => {
            (!quarantined(state.phase)).then_some(FailureCause::VmVanished)
        }
        AttemptEvent::AttemptStarted(_)
        | AttemptEvent::DirectiveIssued(_)
        | AttemptEvent::DirectiveSent(_)
        | AttemptEvent::DirectiveRefused(_)
        | AttemptEvent::DirectiveOutcomeUnknown(_)
        | AttemptEvent::DirectiveObservedNotApplied(_)
        | AttemptEvent::StaleObservationIgnored(_)
        | AttemptEvent::VmCloned(_)
        | AttemptEvent::VmBooted(_)
        | AttemptEvent::GuestVerified(_)
        | AttemptEvent::AttemptPrepared(_)
        | AttemptEvent::ActivationStarted(_)
        | AttemptEvent::JitHandleIssued(_)
        | AttemptEvent::JitHandleTaken(_)
        | AttemptEvent::JitHandleOrphaned(_)
        | AttemptEvent::RunnerLaunched(_)
        | AttemptEvent::RunnerLaunchUnknown(_)
        | AttemptEvent::JobBound(_)
        | AttemptEvent::RunnerExited(_)
        | AttemptEvent::VmObservedStopped(_)
        | AttemptEvent::RetirementRequested(_)
        | AttemptEvent::RetirementWithdrawn(_)
        | AttemptEvent::StopDeregistrationRequested(_)
        | AttemptEvent::StopDeregistrationConfirmed(_)
        | AttemptEvent::StopDeregistrationRefusedBusy(_)
        | AttemptEvent::DiagnosticsExported(_)
        | AttemptEvent::DiagnosticsLost(_)
        | AttemptEvent::VmStopped(_)
        | AttemptEvent::VmDeleted(_)
        | AttemptEvent::AttemptLost(_)
        | AttemptEvent::AttemptAbandoned(_)
        | AttemptEvent::AttemptQuarantined(_)
        | AttemptEvent::AttemptAdopted(_)
        | AttemptEvent::CleanupHeld(_)
        | AttemptEvent::CleanupReleased(_)
        | AttemptEvent::AttemptClosed(_) => None,
    }
}

/// Whether the last directive of `before` that did not happen was declined by the host, which
/// tried nothing. One a listing showed not applied was sent, and no one declined it.
fn host_declined(before: &[AttemptEvent]) -> bool {
    let last = before.iter().rev().find_map(|event| {
        if let AttemptEvent::DirectiveRefused(e) = event {
            Some(Some(e.reason))
        } else if matches!(event, AttemptEvent::DirectiveObservedNotApplied(_)) {
            Some(None)
        } else {
            None
        }
    });
    match last.flatten() {
        Some(
            RefusalReason::InsufficientResources
            | RefusalReason::SafeMode
            | RefusalReason::StaleEpoch
            | RefusalReason::DeadlineExpired,
        ) => true,
        Some(RefusalReason::LaunchConfigAbsent) => config_orphaned(before),
        Some(
            RefusalReason::ProofMismatch
            | RefusalReason::TargetAbsent
            | RefusalReason::EffectFailed,
        )
        | None => false,
    }
}

/// Whether the attempt's last JIT config was issued in an earlier session than the one `before`
/// ends in. The broker binds a config to the epoch it was minted in, and every new epoch adopts
/// the attempt, which records the orphan while no runner took the handle; so a launch refused with
/// no orphan before it had its config issued in its own session. Pinned by
/// `tests/attempt/failures.rs::should_count_nothing_when_the_config_was_taken_in_an_earlier_session`.
fn config_orphaned(before: &[AttemptEvent]) -> bool {
    before
        .iter()
        .rev()
        .find_map(|event| match event {
            AttemptEvent::JitHandleOrphaned(_) => Some(true),
            AttemptEvent::JitHandleIssued(_) => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

/// Whether the launch's outcome stayed unknown: the data plane answered so, or nothing did, by its
/// deadline or before a restart cut it off (CP-17; the owner's rule 5 of CP-06). Not one answered
/// after all, unless its runner's exit is the very next event: an exit settles an unanswered launch
/// so, and a late answer with an exit right behind it looks the same and counts too, since no job ran
/// either way.
/// Pinned by
/// `tests/attempt/failures.rs::should_count_a_launch_a_restart_cut_off_when_nothing_answered_it`
/// and `should_count_an_unanswered_launch_once_retired_when_no_job_is_known`.
fn launch_unknown(before: &[AttemptEvent]) -> bool {
    let answered = before.iter().enumerate().any(|(at, event)| {
        matches!(event, AttemptEvent::RunnerLaunched(_))
            && !matches!(before.get(at + 1), Some(AttemptEvent::RunnerExited(_)))
    });
    !answered
        && before.iter().any(|event| match event {
            AttemptEvent::RunnerLaunchUnknown(_) => true,
            AttemptEvent::DirectiveOutcomeUnknown(e) => is_launch(before, e.directive_id),
            _ => false,
        })
}

fn is_launch(before: &[AttemptEvent], directive: DirectiveId) -> bool {
    before.iter().any(|event| match event {
        AttemptEvent::DirectiveIssued(e) => {
            e.directive_id == directive && e.kind.tag() == DirectiveTag::LaunchRunner
        }
        _ => false,
    })
}

/// Whether a `RunnerExited` comes before the last `RetirementRequested` of `before`.
fn exit_asked(before: &[AttemptEvent]) -> bool {
    before
        .iter()
        .rposition(|e| matches!(e, AttemptEvent::RetirementRequested(_)))
        .is_some_and(|asked| {
            before[..asked]
                .iter()
                .any(|e| matches!(e, AttemptEvent::RunnerExited(_)))
        })
}

/// Whether `phase` is quarantine.
const fn quarantined(phase: Phase) -> bool {
    match phase {
        Phase::Quarantined { .. } => true,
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
        | Phase::Closed => false,
    }
}

/// The stage `phase` belongs to, or `last` for a phase that is none's (retired, quarantined).
const fn entered(phase: Phase, last: Stage) -> Stage {
    match phase {
        Phase::Reserved | Phase::Cloning => Stage::Clone,
        Phase::Booting => Stage::Boot,
        Phase::Verifying | Phase::Prepared => Stage::Verify,
        Phase::Activating | Phase::Listening | Phase::Busy | Phase::Finished => Stage::Activate,
        Phase::Backoff { stage, .. } => stage,
        Phase::NotStarted
        | Phase::Retiring
        | Phase::Deleting
        | Phase::Deleted
        | Phase::Lost
        | Phase::Quarantined { .. }
        | Phase::Closed => last,
    }
}
