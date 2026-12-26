//! The folded state of one attempt stream and the value types its events carry.

use mayfly_domain::{
    AttemptId, Deadline, DirectiveId, Epoch, EventId, Generation, HostId, ImageDigest, Millis,
    OwnedVmName, PoolName, ProviderInstanceId, SecretHandleId, Slot,
};
use serde::{Deserialize, Serialize};

/// A GitHub job's `runnerRequestId`: the job, for mayfly (`doc/domain-model.md` §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunnerRequestId(pub u64);

/// A stage of preparation or activation, the one a `Backoff` returns to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// `CloneVm` from the image base.
    Clone,
    /// `StartVm` under its shim.
    Boot,
    /// `VerifyGuest` before the attempt is prepared.
    Verify,
    /// The fresh `VerifyGuest` of activation.
    Activate,
}

/// Whether the VM was running when the attempt was quarantined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmCondition {
    /// The provider last reported it running (or it was never stopped by us).
    Running,
    /// Stopped, or never started.
    Stopped,
}

/// Why an attempt is quarantined: the closed set of `doc/domain-model.md` §6.10.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuarantineReason {
    /// Ownership of the VM cannot be proven (a VM of our exact name we never recorded cloning).
    OwnershipDoubt,
    /// The guest failed its identity challenge.
    GuestIdentityRefused,
    /// The JIT config may have reached something other than this guest.
    JitPresumedLeaked,
    /// The provider's instance id differs from the recorded one (ADR 0026).
    ProviderIdentityMismatch,
    /// The data plane refused the delete again and again.
    DeleteRefusedRepeatedly,
    /// A secret was found where it must never be.
    RedactionViolation,
    /// Kept for investigation.
    ForensicRetention,
    /// An outcome cannot be proven by any observation the provider can give.
    OutcomeUnprovable,
    /// A `StopVm` or `StartVm` found the VM this attempt recorded cloning absent from a complete
    /// listing: mayfly did not remove it, so the journal and the provider have desynced
    /// (ADR 0066). Written by no build since DEC-07, which records such a desync as
    /// [`VanishDiscovery`] in `VmVanished` and closes the attempt (ADR 0066 as amended
    /// 2026-11-11); kept so a journal that holds it still decodes, and an attempt quarantined so
    /// converges like any other when the inventory shows its VM absent.
    VmVanishedExternally,
}

/// How a VM the attempt recorded cloning, and mayfly did not delete, was found absent from a
/// complete listing (`VmVanished`, ADR 0066 as amended 2026-11-11). Whichever way, the desync is
/// the same and so is its handling: recorded, surfaced, the attempt closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VanishDiscovery {
    /// The inventory's complete listing did not list it.
    Inventory,
    /// The data plane refused the pending `StopVm` `target_absent`.
    StopVm,
    /// The data plane refused the pending `StartVm` `target_absent`.
    StartVm,
}

/// Why an attempt was retired (`AttemptRetired`, `RetirementRequested`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetireReason {
    /// Its job completed; or, for a busy attempt with no completion recorded, GitHub holds its
    /// runner no more, so no job runs there (GH-12).
    JobDone,
    /// The reconciler found more runners than demand.
    Surplus,
    /// A host or pool drain.
    Drain,
    /// The pool's image pin moved on.
    ImageReplaced,
    /// A stage failed with its retry budget spent.
    StageFailed,
    /// The VM stopped under a job, or its runner exited under one whose completion never came
    /// (GH-12).
    GuestDied,
    /// The VM stopped before it served a job, or its runner exited before one was bound (GH-12).
    VmStopped,
    /// The runner registration's JIT was lost before delivery (`RegistrationIssueUnknown`).
    JitLost,
    /// The JIT delivery outcome is unknown or the handle was orphaned.
    JitPresumedLeaked,
    /// The data plane refused to launch the runner.
    LaunchRefused,
    /// An operator resolved the quarantine case with a delete.
    QuarantineResolved,
}

/// The kind of directive pending on the attempt, without its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectiveTag {
    /// See [`DirectiveKind::CloneVm`].
    CloneVm,
    /// See [`DirectiveKind::StartVm`].
    StartVm,
    /// See [`DirectiveKind::VerifyGuest`].
    VerifyGuest,
    /// See [`DirectiveKind::LaunchRunner`].
    LaunchRunner,
    /// See [`DirectiveKind::ExportDiagnostics`].
    ExportDiagnostics,
    /// See [`DirectiveKind::StopVm`].
    StopVm,
    /// See [`DirectiveKind::DeleteVm`].
    DeleteVm,
}

/// The claim a destructive directive carries (`doc/domain-model.md` §5.3), built from this
/// stream's `AttemptStarted` and `VmCloned` only: the data plane re-observes the VM and refuses
/// on any mismatch (ADR 0026). The run epoch is stamped by the relay at send time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnershipProof {
    /// The attempt that cloned the VM.
    pub attempt_id: AttemptId,
    /// The host it runs on.
    pub host_id: HostId,
    /// The slot it holds.
    pub slot: Slot,
    /// The slot generation of its name.
    pub generation: Generation,
    /// The exact VM name.
    pub vm_name: OwnedVmName,
    /// The provider instance id recorded by `VmCloned`.
    pub instance_id: ProviderInstanceId,
}

/// What a directive asks the data plane to do. Its intent is persisted as `DirectiveIssued`
/// before it is sent (ADR 0034); the VM name, generation and image come from the stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectiveKind {
    /// Clone the attempt's VM from the image base, by its name.
    CloneVm,
    /// Start the VM under its shim (ADR 0037).
    StartVm,
    /// Challenge the guest; the directive id is the challenge's reference.
    VerifyGuest,
    /// Launch the runner with the JIT config behind `handle_id`, over stdin (ADR 0038).
    LaunchRunner {
        /// The secret handle, never the secret.
        handle_id: SecretHandleId,
    },
    /// Export bounded, redacted diagnostics before the VM is stopped.
    ExportDiagnostics,
    /// Stop the VM with `tart stop`, with proof.
    StopVm {
        /// The ownership proof.
        proof: OwnershipProof,
    },
    /// Delete the VM, with proof.
    DeleteVm {
        /// The ownership proof.
        proof: OwnershipProof,
    },
}

impl DirectiveKind {
    /// The kind without its payload.
    #[must_use]
    pub const fn tag(&self) -> DirectiveTag {
        match self {
            Self::CloneVm => DirectiveTag::CloneVm,
            Self::StartVm => DirectiveTag::StartVm,
            Self::VerifyGuest => DirectiveTag::VerifyGuest,
            Self::LaunchRunner { .. } => DirectiveTag::LaunchRunner,
            Self::ExportDiagnostics => DirectiveTag::ExportDiagnostics,
            Self::StopVm { .. } => DirectiveTag::StopVm,
            Self::DeleteVm { .. } => DirectiveTag::DeleteVm,
        }
    }
}

/// Whether the pending directive's outcome is known to be still on its way, or unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Sent (or about to be); a reply may still come.
    InFlight,
    /// The reply was lost or the deadline passed: whether the effect happened is not known.
    /// Leaves only on an observation (I10, ADR 0025).
    Unknown {
        /// When the outcome became unknown.
        since: Millis,
    },
}

/// The `pending` overlay of `doc/domain-model.md` §6.4: at most one directive per attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pending {
    /// The directive.
    pub directive_id: DirectiveId,
    /// Its kind.
    pub tag: DirectiveTag,
    /// In flight or unknown.
    pub outcome: Outcome,
    /// The deadline: the one it was issued with until it is sent, then the one its frame
    /// carried (`DirectiveSent`).
    pub deadline: Deadline,
    /// The relay put it on the link (`DirectiveSent`): only then can it time out.
    pub sent: bool,
    /// The data plane proved that it did not begin it: refused before it began, its outcome being unknown
    /// already (CP-17), or the home of its target unseen (CP-35).
    pub not_begun: bool,
    /// Issued before the attempt was last adopted, so an earlier session may have begun it: the relay then
    /// does not say where it was issued (CP-35).
    pub older: bool,
    /// The same read asked before it in this silence and carried out ([`questions`]).
    pub earlier: u32,
    /// The same read asked before it in this silence and refused before it began ([`never_began`]).
    pub unbegun: u32,
}

/// The tries that are left counted of `tries` once `pending` is known not to have taken effect: one less
/// when it never began (CP-35).
#[must_use]
pub(super) const fn tries_after(tries: u32, pending: &Pending) -> u32 {
    if pending.not_begun {
        tries.saturating_sub(1)
    } else {
        tries
    }
}

/// The directives of one kind in a row of which the data plane began none (CP-35), as their stream tells
/// it: what the pace of the next is read from ([`super::held_until`]), and what says that the attempt waits
/// for a folder. The listing that ends one keeps the row, a directive that began ends it. Pinned by
/// `tests/attempt/not_begun.rs::should_go_on_waiting_when_only_a_listing_came_between`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stalled {
    /// Their kind.
    pub tag: DirectiveTag,
    /// The last of them: the next one's command is derived from it.
    pub directive_id: DirectiveId,
    /// When the first one's outcome became unknown.
    pub since: Millis,
    /// When the last one's did; `None` while there is only the first.
    pub last: Option<Millis>,
}

/// How often the pending read was asked and carried out with no answer yet: one that was sent counts,
/// unless the data plane refused it before it began (CP-17). Read from the stream, so a restart neither
/// resets nor adds one. Pinned by
/// `tests/attempt/giving_up.rs::should_count_only_the_questions_that_began_when_a_guest_never_answers`.
#[must_use]
pub fn questions(pending: &Pending) -> u32 {
    pending
        .earlier
        .saturating_add(u32::from(pending.sent && !pending.not_begun))
}

/// How often the pending read was asked in this silence and refused before it began, which
/// [`questions`] leaves out: what puts the giving up off (CP-17). Pinned by
/// `tests/attempt/giving_up.rs::should_count_only_the_questions_that_began_when_a_guest_never_answers`.
#[must_use]
pub fn never_began(pending: &Pending) -> u32 {
    pending.unbegun.saturating_add(u32::from(pending.not_begun))
}

/// The JIT handle's phase on the attempt (`doc/domain-model.md` §6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Jit {
    /// No handle: nothing was minted for this attempt.
    None,
    /// A handle was recorded; the secret waits in the broker.
    Issued(SecretHandleId),
    /// The launcher took it, or may have (a launch whose outcome is unknown): never again.
    Taken(SecretHandleId),
    /// The broker lost it to a restart before it was taken: presumed leaked.
    Orphaned(SecretHandleId),
}

/// Where the automatic stop of a quarantined VM stands with the deregistration of the
/// attempt's runner (ADR 0076): a runner that may be registered and idle in the running VM is
/// deregistered by P11 before the stop, as a retirement's would be (I21). The model is
/// `formal/lifecycle.qnt`'s `dereg`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopDeregistration {
    /// Nothing to wait for: no runner could be registered in the VM, or the attempt is not
    /// quarantined.
    NotNeeded,
    /// `StopDeregistrationRequested`: the stop waits for P11's answer.
    Requested,
    /// `StopDeregistrationConfirmed`: the runner was removed or not found; the stop may go.
    Confirmed,
    /// `StopDeregistrationRefusedBusy`: a job runs on the runner; the VM is not stopped until
    /// the runner is seen exiting.
    RefusedBusy,
}

/// Whether diagnostics were exported before the stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Diagnostics {
    /// Not attempted yet.
    NotTaken,
    /// Exported.
    Exported,
    /// Attempted and lost.
    Lost,
}

/// Where the attempt is in its lifecycle: `vm_state` of `doc/domain-model.md` §6.4, plus the
/// stream's two ends (`NotStarted` before `AttemptStarted`, `Closed` after `AttemptClosed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// No `AttemptStarted` yet.
    NotStarted,
    /// Slot reserved, nothing issued.
    Reserved,
    /// `CloneVm` issued.
    Cloning,
    /// Cloned; `StartVm` next or in flight.
    Booting,
    /// Running; `VerifyGuest` next or in flight.
    Verifying,
    /// Booted, guest verified, unregistered, no secret, no workflow code ever ran.
    Prepared,
    /// Granted; fresh verification, JIT handle and launch.
    Activating,
    /// Runner launched with a registration, no job bound yet.
    Listening,
    /// A job is bound to the runner.
    Busy,
    /// The runner exited.
    Finished,
    /// Retired: diagnostics, stop and delete follow.
    Retiring,
    /// `DeleteVm` issued.
    Deleting,
    /// The VM's absence after our delete was observed.
    Deleted,
    /// The VM was observed absent without our delete: a recorded VM's absence is a desync
    /// (`vanished` is set, DEC-07), an unrecorded one's (a quarantined VM of our name) is not.
    Lost,
    /// A stage failed definitely; it is retried with the same name and generation.
    Backoff {
        /// The stage to retry.
        stage: Stage,
        /// Directives issued in that stage so far.
        n: u32,
    },
    /// Held for an operator; automation never deletes it (I28, ADR 0025).
    Quarantined {
        /// Why.
        reason: QuarantineReason,
        /// The VM's condition, kept current by observations.
        vm: VmCondition,
    },
    /// `AttemptClosed`: the stream takes nothing more.
    Closed,
}

/// The facts fixed at `AttemptStarted`, all control-plane generated values (I30).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The attempt.
    pub attempt_id: AttemptId,
    /// The host.
    pub host_id: HostId,
    /// The slot.
    pub slot: Slot,
    /// The slot generation.
    pub generation: Generation,
    /// The VM name, for good: retries reuse it (I13).
    pub vm_name: OwnedVmName,
    /// The pool.
    pub pool: PoolName,
    /// The image digest, for good (I14).
    pub image_digest: ImageDigest,
    /// Directives a stage may issue before a stage failure retires the attempt.
    pub retry_budget: u32,
}

/// The state of one attempt stream, folded from its events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptState {
    /// The lifecycle phase.
    pub phase: Phase,
    /// Set by `AttemptStarted`.
    pub identity: Option<Identity>,
    /// The highest run epoch accepted: set at start and raised only by `AttemptAdopted`.
    pub epoch: Epoch,
    /// The one pending directive, if any.
    pub pending: Option<Pending>,
    /// The directives of one kind in a row of which the data plane began none (CP-35).
    pub stalled: Option<Stalled>,
    /// Directives issued in the current stage.
    pub tries: u32,
    /// Recorded from `VmCloned`; the ownership proof's instance id.
    pub instance_id: Option<ProviderInstanceId>,
    /// Whether the VM was last seen running.
    pub vm_running: bool,
    /// The Host's activation grant (`LeaseActivated`), from `ActivationStarted`.
    pub grant_ref: Option<EventId>,
    /// A `GuestVerified` while activating, in the current epoch (cleared by adoption).
    pub fresh_verification: bool,
    /// The JIT handle.
    pub jit: Jit,
    /// The job bound to the runner (I14).
    pub job_binding: Option<RunnerRequestId>,
    /// `RunnerExited` was recorded.
    pub runner_exited: bool,
    /// A retirement waiting for the registration's deregistration (I21).
    pub retirement_requested: Option<RetireReason>,
    /// Why the attempt was retired.
    pub retire_reason: Option<RetireReason>,
    /// Diagnostics before the stop.
    pub diagnostics: Diagnostics,
    /// The quarantine stop's deregistration (ADR 0076).
    pub stop_deregistration: StopDeregistration,
    /// The VM this attempt recorded vanished (`VmVanished`): a desync, and how it was found.
    /// Set once, with the phase `Lost`; never cleared (the model's `vanishedClosedForGood`).
    pub vanished: Option<VanishDiscovery>,
    /// The cleanup is held for inspection (`CleanupHeld`, CP-04C): start-up read a pending
    /// delete of a VM whose runner GitHub shows active (plan §10, "Deleting | present |
    /// active"). While it holds, `IssueNext` issues nothing and the relay's sink sends nothing;
    /// `CleanupReleased` ends it. The model is `formal/lifecycle.qnt`'s `hold`.
    pub cleanup_held: bool,
    /// The attempt was given up with its folder (`attempt_abandoned`). The list of names given up
    /// is lost with the places history and the journal is not: its VM, seen again, is reported
    /// and never deleted as leaked.
    pub abandoned: bool,
}

impl AttemptState {
    /// The state of a stream with no events.
    #[must_use]
    pub const fn initial() -> Self {
        Self {
            phase: Phase::NotStarted,
            identity: None,
            epoch: Epoch::new(0),
            pending: None,
            stalled: None,
            tries: 0,
            instance_id: None,
            vm_running: false,
            grant_ref: None,
            fresh_verification: false,
            jit: Jit::None,
            job_binding: None,
            runner_exited: false,
            retirement_requested: None,
            retire_reason: None,
            diagnostics: Diagnostics::NotTaken,
            stop_deregistration: StopDeregistration::NotNeeded,
            vanished: None,
            cleanup_held: false,
            abandoned: false,
        }
    }
}
