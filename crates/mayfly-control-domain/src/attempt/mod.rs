//! The `Attempt` aggregate (`doc/domain-model.md` §6.4, plan §6): one try to serve at most one
//! job on one VM, stream `attempt-<attempt_id>`.
//!
//! Plain data and two pure functions (ADR 0022): [`decide`] and [`evolve`] over
//! [`AttemptState`], every phase against every stimulus written out with no wildcard arm
//! (plan §6 rule 8). The model is `formal/lifecycle.qnt`; its invariants and the tests that pin
//! them here:
//!
//! - **I06, busyNeverWarm**: nothing leads from Listening, Busy or Finished back to Prepared,
//!   and a retired attempt never activates
//!   (`tests/attempt/lifecycle.rs::should_never_return_to_prepared_when_a_runner_has_served`).
//! - **I10**: an `Unknown` outcome leaves only on an observation; no command, timeout or
//!   assertion clears it, and a deadline (`RecordDirectiveTimeout`, the saga's timer) only
//!   enters it, never as a success
//!   (`tests/attempt/lifecycle.rs::should_leave_unknown_only_on_an_observation_when_every_command_is_tried`).
//! - **I13, retryKeepsNameAndGeneration**: one directive in flight per attempt, and a retry
//!   reuses the stream's VM name and generation
//!   (`tests/attempt/lifecycle.rs::should_keep_name_and_generation_when_a_stage_is_retried`).
//! - **I14**: one job binding and one image digest
//!   (`tests/attempt/lifecycle.rs::should_bind_one_job_when_a_second_is_offered`).
//! - **I22 (attempt half)**: a JIT handle only after the grant and a fresh verification in the
//!   current epoch, launched at most once, never after an unknown launch or an orphaned handle
//!   (`tests/attempt/lifecycle.rs::should_refuse_a_jit_handle_when_activation_lacks_a_grant_or_a_fresh_verification`,
//!   `tests/attempt/lifecycle.rs::should_never_launch_again_when_a_launch_outcome_is_unknown`).
//! - **I30**: ownership fields come from the reservation and the provider, never from the guest
//!   (`tests/attempt/lifecycle.rs::should_carry_the_recorded_instance_id_when_a_delete_is_issued`).
//! - **quarantineTerminal, quarantineNeverAutoDeleted (I28)**: only an operator takes an
//!   attempt out of quarantine; no automation issues its delete
//!   (`tests/attempt/lifecycle.rs::should_never_delete_when_quarantined_until_an_operator_resolves`).
//! - **I18**: an older run epoch is refused (`stale_run`); a newer one waits for `Adopt`.
//! - **Adoption with a launch in flight** orphans the handle; the late launch is recorded and
//!   that runner never gets a job
//!   (`tests/attempt/lifecycle.rs::should_record_a_late_launch_and_never_bind_a_job_when_a_restart_orphaned_its_handle`).
//! - **A vanished VM converges (DEC-07; the model's `vanishedClosedForGood`,
//!   `mismatchStaysQuarantined`, `noAbsenceFromIncomplete`)**: a VM the attempt recorded and
//!   did not delete, absent from a complete listing (a stop's or start's `target_absent`, or the
//!   inventory), records `VmVanished` and closes the attempt, quarantined or not; a present VM
//!   that does not match the record stays quarantined
//!   (`tests/attempt/lifecycle.rs::should_close_as_vanished_when_a_stop_or_start_finds_its_vm_absent`,
//!   `should_close_as_vanished_when_the_inventory_shows_a_recorded_vm_absent`,
//!   `should_keep_a_mismatched_vm_quarantined_when_it_is_listed_until_it_is_absent`).
//! - **A held cleanup issues and sends nothing (CP-04C; the model's
//!   `heldCleanupIssuesAndSendsNothing`)**: `HoldCleanup` holds a deleting attempt's cleanup,
//!   whatever is pending, and is accepted under a newer run epoch so start-up holds it before
//!   it adopts; while it holds, `IssueNext` is refused `cleanup_held` and the relay's sink sends
//!   nothing; only `ReleaseCleanup` ends it
//!   (`tests/attempt/lifecycle.rs::should_issue_no_delete_while_the_cleanup_is_held_when_an_adopted_delete_was_read_not_applied`,
//!   `should_hold_an_unsent_delete_across_the_adoption_when_the_cleanup_is_held_first`).
//! - **P12's grace (GH-12; the model's `busyRetiredOnlyOnceJobOver`,
//!   `jobNeverStoppedUnderItsRunner`, `exitWithoutJobDeregisteredFirst`)**: a busy attempt takes
//!   only a `job_done` retirement, and it, as one of a runner that exited without a completed
//!   job, waits for the deregistration
//!   (`tests/attempt/lifecycle.rs::should_wait_for_the_deregistration_when_a_busy_attempts_job_is_known_over`,
//!   `should_refuse_every_other_retirement_when_the_attempt_is_busy`,
//!   `should_wait_for_the_deregistration_when_the_runner_exited_without_a_completed_job`).
//! - **Bounded cleanup**: stops and deletes count against the retry budget; refused again and
//!   again, cleanup ends in quarantine
//!   (`tests/attempt/lifecycle.rs::should_quarantine_when_a_delete_is_refused_again_and_again`).
//!
//! The actor of each command is recorded in the event envelope; `ResolveQuarantine` accepts
//! only an operator. Every invariant above is also asserted on every accepted transition two
//! stimuli deep from every matrix state
//! (`tests/attempt/properties.rs::should_keep_the_lifecycle_invariants_when_any_two_stimuli_are_accepted`).

mod cases;
mod command;
mod decide;
mod events;
mod evolve;
mod rejection;
mod saga;
mod state;
mod unknown;

pub use command::{
    AttemptCommand, DiagnosticsLoss, Fact, GuestFacts, GuestOs, GuestRejection, Observation,
    RefusalReason, StartAttempt,
};
pub use decide::{
    Decision, decide, issuable, launch_unanswered, never_asked, read_of, takes_retirement,
    verification_unanswered,
};
pub use events::{
    ActivationStarted, AttemptAbandoned, AttemptAdopted, AttemptBackedOff, AttemptClosed,
    AttemptEvent, AttemptLost, AttemptPrepared, AttemptQuarantined, AttemptRetired, AttemptStarted,
    CleanupHeld, CleanupReleased, DiagnosticsExported, DiagnosticsLost, DirectiveIssued,
    DirectiveObservedNotApplied, DirectiveOutcomeUnknown, DirectiveRefused, DirectiveSent,
    GuestRejected, GuestVerified, JitHandleIssued, JitHandleOrphaned, JitHandleTaken, JobBound,
    LostEvidence, RetirementRequested, RetirementWithdrawn, RunnerExited, RunnerLaunchUnknown,
    RunnerLaunched, StaleObservationIgnored, Staleness, StopDeregistrationConfirmed,
    StopDeregistrationRefusedBusy, StopDeregistrationRequested, VerificationGivenUp, VmBooted,
    VmCloned, VmDeleted, VmObservedStopped, VmStopped, VmVanished,
};
pub use evolve::{evolve, says_stopped};
pub use rejection::AttemptRejection;
pub use saga::{SagaStep, held_until, next_step};
pub use state::{
    AttemptState, Diagnostics, DirectiveKind, DirectiveTag, Identity, Jit, Outcome, OwnershipProof,
    Pending, Phase, QuarantineReason, RetireReason, RunnerRequestId, Stage, Stalled,
    StopDeregistration, VanishDiscovery, VmCondition, never_began, questions,
};
pub use unknown::{Asks, QUESTIONS, Reobserve, asks_at, provider_limited};

use crate::aggregate::{Aggregate, DeterminismCase, DeterminismCases};
use crate::command::Command;

/// The `Attempt` aggregate: a marker grouping its data and functions (ADR 0022).
#[derive(Debug, Clone, Copy, Default)]
pub struct Attempt;

impl Aggregate for Attempt {
    const NAME: &'static str = "attempt";
    type State = AttemptState;
    type Body = AttemptCommand;
    type Event = AttemptEvent;
    type Rejection = AttemptRejection;

    fn initial() -> AttemptState {
        AttemptState::initial()
    }

    fn decide(state: &AttemptState, command: Command<AttemptCommand>) -> Decision {
        decide::decide(state, command)
    }

    fn evolve(state: AttemptState, event: &AttemptEvent) -> AttemptState {
        evolve::evolve(state, event)
    }
}

impl DeterminismCases for Attempt {
    fn determinism_cases() -> Vec<DeterminismCase<Self>> {
        cases::cases()
    }
}
