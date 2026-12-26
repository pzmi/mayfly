//! Observations: data plane → control plane (plan §3.2).
//!
//! Observations are facts, deduplicated by `observation_id` in the control plane's inbox. An
//! answer names the directive it answers; a definite refusal means nothing happened for that
//! directive in that epoch, and an ambiguous outcome is `OutcomeUnknown`, which the control
//! plane leaves only on a later observation (I10, ADR 0025; `formal/link.qnt`,
//! `refusedMeansNothingHappened`).

use std::collections::BTreeSet;

use mayfly_domain::{
    DirectiveId, Epoch, ImageDigest, Millis, ObservationId, OwnedVmName, ProviderInstanceId,
    Resources,
};
use serde::{Deserialize, Serialize};

use crate::directive::{AttemptRef, BaseName};
use crate::version::{
    IMAGE_LISTING, LAUNCH_CONFIG_ABSENT, ProtocolVersion, UNKNOWN_FACTS, VANISHED_TARGET,
};

/// One observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// The inbox key.
    pub observation_id: ObservationId,
    /// The session's run epoch when it was observed; the inbox ignores one older than the
    /// newest it applied for the same stream (I18).
    pub epoch: Epoch,
    /// The directive it answers; `None` for an unsolicited fact.
    pub answers: Option<DirectiveRef>,
    /// When it was observed, by the data plane's clock: for display only, never for order.
    pub observed_at_dp: Millis,
    /// What was observed.
    pub kind: ObservationKind,
}

/// The directive an observation answers, echoed from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DirectiveRef {
    /// The directive.
    pub directive_id: DirectiveId,
    /// The directive's attempt and generation, when it had one.
    pub attempt: Option<AttemptRef>,
}

/// What was observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationKind {
    /// The clone exists, with this provider instance id (ADR 0026).
    VmCloned {
        /// The random MAC read back after `tart set --random-mac`.
        instance_id: ProviderInstanceId,
    },
    /// The VM runs under its shim.
    VmBooted,
    /// The guest answered the challenge.
    GuestVerified {
        /// The guest's own typed claims; they never decide ownership (I30).
        facts: GuestFacts,
    },
    /// The guest failed the challenge.
    GuestRejected {
        /// Why.
        reason: GuestRejection,
    },
    /// The launcher took the JIT config and the runner started.
    RunnerLaunched,
    /// Whether the launcher took the JIT config is not known: presumed leaked (I22).
    RunnerLaunchUnknown,
    /// The runner process exited.
    RunnerExited {
        /// The VM.
        vm_name: OwnedVmName,
        /// Its exit code.
        code: i32,
    },
    /// Diagnostics were exported to a `0600` artefact; only its size and digest cross.
    DiagnosticsExported {
        /// Size in bytes.
        bytes: u64,
        /// SHA-256 of the artefact.
        sha256: [u8; 32],
    },
    /// Diagnostics could not be exported.
    DiagnosticsLost {
        /// Why.
        reason: DiagnosticsLoss,
    },
    /// The VM stopped on a `StopVm`.
    VmStopped,
    /// The VM is gone after a `DeleteVm`.
    VmDeleted,
    /// The provider reports the VM stopped, not by a directive.
    VmObservedStopped {
        /// The VM.
        vm_name: OwnedVmName,
    },
    /// A complete inventory: exactly what the provider lists. The control plane derives each
    /// attempt's `VmPresent`/`VmAbsent` from it.
    Inventory {
        /// Every VM listed, foreign ones included.
        vms: Vec<VmObservation>,
        /// The image store as the same observer pass listed it, when that listing was complete;
        /// `None` when it failed or the session is older than 1.5 ([`crate::IMAGE_LISTING`]),
        /// which the control plane reads as saying nothing about images or bases (DP-08).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_store: Option<ImageStoreListing>,
        /// The names given up with a `tart_home` folder, which `vms` leaves out: the control
        /// plane reads none of them as absent. From protocol 1.8 ([`crate::LEFT_BEHIND`]).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        left: Vec<LeftVm>,
        /// What was still to be done to images and bases: directives that had not begun when the
        /// listing was sent, and processes of an earlier run that still worked when it began.
        /// What it shows of those images and bases settles nothing. From protocol 1.9
        /// ([`crate::OPEN_EFFECTS`]).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        open: Vec<OpenEffect>,
    },
    /// The inventory could not be read completely; never read as the absence of a VM (I25).
    InventoryIncomplete {
        /// Why.
        reason: InventoryGap,
    },
    /// The data plane's resource ledger (ADR 0024).
    CapacityReported(CapacityReport),
    /// Facts about the host.
    HostFacts(HostFacts),
    /// The hypervisor refused another running macOS guest.
    HypervisorLimitHit,
    /// An image was pulled and re-hashed to its digest.
    ImagePulled {
        /// The digest.
        digest: ImageDigest,
    },
    /// An image base was materialised.
    ImageMaterialised {
        /// The image it came from.
        digest: ImageDigest,
        /// The base.
        base_name: BaseName,
        /// The disk the base reconstructs to, measured from its image's verified manifest;
        /// `None` when it did not measure (never a default, ADR 0052). From protocol 1.4
        /// ([`crate::MEASURED_BASE_DISK`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disk_bytes: Option<u64>,
    },
    /// An image base was evicted.
    ImageEvicted {
        /// The base.
        base_name: BaseName,
    },
    /// The directive was not executed in this epoch, and will not be: nothing happened.
    DirectiveRefused {
        /// Why.
        reason: RefusalReason,
    },
    /// Whether the directive took effect is not known.
    OutcomeUnknown {
        /// Why.
        reason: UnknownReason,
        /// The data plane proved that no delivery of the directive did anything (1.8, CP-35): it could
        /// not see the home of the target, and this was the first delivery it can have had. Absent when
        /// it is not proven.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        not_begun: bool,
    },
}

/// What a directive's answer says about its effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectiveOutcome {
    /// It was executed; the observation's kind says what was observed, success or a definite
    /// failure (a rejected guest, lost diagnostics).
    Applied,
    /// Definitely not executed in that epoch: nothing happened.
    Refused(RefusalReason),
    /// Whether it took effect is not known; resolved only by a later observation.
    Unknown,
}

impl ObservationKind {
    /// The kind's name on the wire, for a log. Pinned by
    /// `tests/golden.rs::should_name_each_observation_as_the_wire_does_when_it_is_logged`.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::VmCloned { .. } => "vm_cloned",
            Self::VmBooted => "vm_booted",
            Self::GuestVerified { .. } => "guest_verified",
            Self::GuestRejected { .. } => "guest_rejected",
            Self::RunnerLaunched => "runner_launched",
            Self::RunnerLaunchUnknown => "runner_launch_unknown",
            Self::RunnerExited { .. } => "runner_exited",
            Self::DiagnosticsExported { .. } => "diagnostics_exported",
            Self::DiagnosticsLost { .. } => "diagnostics_lost",
            Self::VmStopped => "vm_stopped",
            Self::VmDeleted => "vm_deleted",
            Self::VmObservedStopped { .. } => "vm_observed_stopped",
            Self::Inventory { .. } => "inventory",
            Self::InventoryIncomplete { .. } => "inventory_incomplete",
            Self::CapacityReported(..) => "capacity_reported",
            Self::HostFacts(..) => "host_facts",
            Self::HypervisorLimitHit => "hypervisor_limit_hit",
            Self::ImagePulled { .. } => "image_pulled",
            Self::ImageMaterialised { .. } => "image_materialised",
            Self::ImageEvicted { .. } => "image_evicted",
            Self::DirectiveRefused { .. } => "directive_refused",
            Self::OutcomeUnknown { .. } => "outcome_unknown",
        }
    }

    /// What the observation says about the directive it answers, or `None` for a fact that is
    /// never an answer. Pinned by `should_classify_every_answer_when_its_outcome_is_asked`.
    #[must_use]
    pub const fn outcome(&self) -> Option<DirectiveOutcome> {
        match self {
            Self::DirectiveRefused { reason } => Some(DirectiveOutcome::Refused(*reason)),
            Self::OutcomeUnknown { .. } | Self::RunnerLaunchUnknown => {
                Some(DirectiveOutcome::Unknown)
            }
            Self::VmCloned { .. }
            | Self::VmBooted
            | Self::GuestVerified { .. }
            | Self::GuestRejected { .. }
            | Self::RunnerLaunched
            | Self::DiagnosticsExported { .. }
            | Self::DiagnosticsLost { .. }
            | Self::VmStopped
            | Self::VmDeleted
            | Self::Inventory { .. }
            | Self::InventoryIncomplete { .. }
            | Self::CapacityReported(..)
            | Self::HostFacts(..)
            | Self::ImagePulled { .. }
            | Self::ImageMaterialised { .. }
            | Self::ImageEvicted { .. } => Some(DirectiveOutcome::Applied),
            Self::RunnerExited { .. }
            | Self::VmObservedStopped { .. }
            | Self::HypervisorLimitHit => None,
        }
    }

    /// The observation as a frame of a session at `version` may carry it: a frame never uses
    /// more than the minor the session accepted (plan §3.2). Below [`VANISHED_TARGET`] (1.2) a
    /// `target_absent` refusal is written `proof_mismatch` (a definite refusal either way, which
    /// a control plane of 1.1 or older quarantines for a stop; ADR 0066). Below
    /// [`UNKNOWN_FACTS`] (1.1) a
    /// `capacity_unknown` refusal is written `insufficient_resources` of the same dimension (a
    /// definite refusal either way), a `listing_incomplete` unknown reason `deadline` (an
    /// unknown outcome either way), and a report's `unknown` dimensions and a listed VM's facts
    /// are left out; a report's `free` is still zero in every unknown dimension, though a
    /// control plane that admits from totals rather than `free` may propose there, and the
    /// data plane refuses it either way (ADR 0052, correction of 2026-11-10). Pinned by
    /// `should_write_only_what_the_session_accepted_when_it_is_older_than_the_unknown_facts`
    /// and `should_write_proof_mismatch_when_the_session_is_older_than_the_vanished_target`.
    /// Below [`crate::MEASURED_BASE_DISK`] (1.4) an `ImageMaterialised` is written without its
    /// disk (pinned by `should_leave_the_base_disk_out_when_the_session_is_older_than_measured_disk`).
    /// Below [`IMAGE_LISTING`] (1.5) an `Inventory` is written without its image-store listing
    /// (pinned by `should_leave_the_image_listing_out_when_the_session_is_older_than_image_listing`).
    /// Below [`LAUNCH_CONFIG_ABSENT`] (1.7) a `launch_config_absent` refusal is written
    /// `effect_failed` (pinned by `should_write_effect_failed_when_the_session_is_below_1_7`).
    /// Below [`crate::NOT_BEGUN`] (1.8) an unknown outcome is written without its `not_begun`
    /// (pinned by `should_leave_not_begun_out_when_the_session_is_below_1_8`).
    /// Below [`crate::LEFT_BEHIND`] (1.8) an `Inventory` with VMs left behind is written
    /// incomplete (pinned by
    /// `should_write_an_incomplete_inventory_when_the_session_cannot_be_told_of_vms_left`).
    /// Below [`crate::OPEN_EFFECTS`] (1.9) a `busy` refusal is written as an unknown outcome,
    /// `process_lost`: a refusal of another reason would fail an image's placement for good. An
    /// `Inventory` with open effects is written incomplete (pinned by
    /// `should_write_an_unknown_outcome_when_the_session_does_not_know_busy` and
    /// `should_write_an_incomplete_inventory_when_the_session_cannot_be_told_of_open_effects`).
    #[must_use]
    pub fn written_in(self, version: ProtocolVersion) -> Self {
        let this = if version < crate::OPEN_EFFECTS {
            self.without_open()
        } else {
            self
        };
        let this = if version < crate::NOT_BEGUN {
            this.without_not_begun()
        } else {
            this
        };
        let this = if version < crate::LEFT_BEHIND {
            this.without_left()
        } else {
            this
        };
        let this = if version < LAUNCH_CONFIG_ABSENT {
            this.without_config_absent()
        } else {
            this
        };
        let this = if version < IMAGE_LISTING {
            this.without_image_listing()
        } else {
            this
        };
        let this = if version < crate::MEASURED_BASE_DISK {
            this.without_base_disk()
        } else {
            this
        };
        if version >= VANISHED_TARGET {
            return this;
        }
        let before_facts = version < UNKNOWN_FACTS;
        match this {
            Self::DirectiveRefused {
                reason: RefusalReason::TargetAbsent,
            } => Self::DirectiveRefused {
                reason: RefusalReason::ProofMismatch,
            },
            Self::DirectiveRefused {
                reason: RefusalReason::CapacityUnknown { dimension },
            } if before_facts => Self::DirectiveRefused {
                reason: RefusalReason::InsufficientResources { dimension },
            },
            Self::OutcomeUnknown {
                reason: UnknownReason::ListingIncomplete,
                not_begun,
            } if before_facts => Self::OutcomeUnknown {
                reason: UnknownReason::Deadline,
                not_begun,
            },
            Self::CapacityReported(report) if before_facts => {
                Self::CapacityReported(CapacityReport {
                    unknown: Vec::new(),
                    ..report
                })
            }
            Self::Inventory {
                vms,
                image_store,
                left,
                open,
            } if before_facts => Self::Inventory {
                image_store,
                left,
                open,
                vms: vms
                    .into_iter()
                    .map(|vm| VmObservation {
                        guest: None,
                        memory_bytes: None,
                        disk_bytes: None,
                        ..vm
                    })
                    .collect(),
            },
            other @ (Self::VmCloned { .. }
            | Self::VmBooted
            | Self::GuestVerified { .. }
            | Self::GuestRejected { .. }
            | Self::RunnerLaunched
            | Self::RunnerLaunchUnknown
            | Self::RunnerExited { .. }
            | Self::DiagnosticsExported { .. }
            | Self::DiagnosticsLost { .. }
            | Self::VmStopped
            | Self::VmDeleted
            | Self::VmObservedStopped { .. }
            | Self::InventoryIncomplete { .. }
            | Self::HostFacts(..)
            | Self::HypervisorLimitHit
            | Self::ImagePulled { .. }
            | Self::ImageMaterialised { .. }
            | Self::ImageEvicted { .. }
            | Self::DirectiveRefused { .. }
            | Self::OutcomeUnknown { .. }
            | Self::CapacityReported(..)
            | Self::Inventory { .. }) => other,
        }
    }
}

impl ObservationKind {
    /// The kind as protocol 1.7 carries it: an unknown outcome without its `not_begun`.
    fn without_not_begun(self) -> Self {
        match self {
            Self::OutcomeUnknown { reason, .. } => Self::OutcomeUnknown {
                reason,
                not_begun: false,
            },
            other @ (Self::VmCloned { .. }
            | Self::VmBooted
            | Self::GuestVerified { .. }
            | Self::GuestRejected { .. }
            | Self::RunnerLaunched
            | Self::RunnerLaunchUnknown
            | Self::RunnerExited { .. }
            | Self::DiagnosticsExported { .. }
            | Self::DiagnosticsLost { .. }
            | Self::VmStopped
            | Self::VmDeleted
            | Self::VmObservedStopped { .. }
            | Self::InventoryIncomplete { .. }
            | Self::HostFacts(..)
            | Self::HypervisorLimitHit
            | Self::ImagePulled { .. }
            | Self::ImageMaterialised { .. }
            | Self::ImageEvicted { .. }
            | Self::DirectiveRefused { .. }
            | Self::CapacityReported(..)
            | Self::Inventory { .. }) => other,
        }
    }

    /// The kind as protocol 1.6 carries it: a `launch_config_absent` refusal as `effect_failed`.
    fn without_config_absent(self) -> Self {
        match self {
            Self::DirectiveRefused {
                reason: RefusalReason::LaunchConfigAbsent,
            } => Self::DirectiveRefused {
                reason: RefusalReason::EffectFailed,
            },
            other @ (Self::VmCloned { .. }
            | Self::VmBooted
            | Self::GuestVerified { .. }
            | Self::GuestRejected { .. }
            | Self::RunnerLaunched
            | Self::RunnerLaunchUnknown
            | Self::RunnerExited { .. }
            | Self::DiagnosticsExported { .. }
            | Self::DiagnosticsLost { .. }
            | Self::VmStopped
            | Self::VmDeleted
            | Self::VmObservedStopped { .. }
            | Self::InventoryIncomplete { .. }
            | Self::HostFacts(..)
            | Self::HypervisorLimitHit
            | Self::ImagePulled { .. }
            | Self::ImageMaterialised { .. }
            | Self::ImageEvicted { .. }
            | Self::DirectiveRefused { .. }
            | Self::OutcomeUnknown { .. }
            | Self::CapacityReported(..)
            | Self::Inventory { .. }) => other,
        }
    }

    /// A `busy` refusal and an inventory with open effects, as a version that knows neither reads them.
    fn without_open(self) -> Self {
        match self {
            Self::Inventory { ref open, .. } if !open.is_empty() => Self::InventoryIncomplete {
                reason: InventoryGap::ListFailed,
            },
            Self::DirectiveRefused {
                reason: RefusalReason::Busy,
            } => Self::OutcomeUnknown {
                reason: UnknownReason::ProcessLost,
                // the process that holds it may be this directive's own, from an earlier run
                not_begun: false,
            },
            other @ (Self::VmCloned { .. }
            | Self::Inventory { .. }
            | Self::VmBooted
            | Self::GuestVerified { .. }
            | Self::GuestRejected { .. }
            | Self::RunnerLaunched
            | Self::RunnerLaunchUnknown
            | Self::RunnerExited { .. }
            | Self::DiagnosticsExported { .. }
            | Self::DiagnosticsLost { .. }
            | Self::VmStopped
            | Self::VmDeleted
            | Self::VmObservedStopped { .. }
            | Self::InventoryIncomplete { .. }
            | Self::HostFacts(..)
            | Self::HypervisorLimitHit
            | Self::ImagePulled { .. }
            | Self::ImageMaterialised { .. }
            | Self::ImageEvicted { .. }
            | Self::DirectiveRefused { .. }
            | Self::OutcomeUnknown { .. }
            | Self::CapacityReported(..)) => other,
        }
    }

    /// An inventory with VMs left behind, as a version that cannot be told of them reads it.
    fn without_left(self) -> Self {
        match self {
            Self::Inventory { ref left, .. } if !left.is_empty() => Self::InventoryIncomplete {
                reason: InventoryGap::ListFailed,
            },
            other @ (Self::VmCloned { .. }
            | Self::Inventory { .. }
            | Self::VmBooted
            | Self::GuestVerified { .. }
            | Self::GuestRejected { .. }
            | Self::RunnerLaunched
            | Self::RunnerLaunchUnknown
            | Self::RunnerExited { .. }
            | Self::DiagnosticsExported { .. }
            | Self::DiagnosticsLost { .. }
            | Self::VmStopped
            | Self::VmDeleted
            | Self::VmObservedStopped { .. }
            | Self::InventoryIncomplete { .. }
            | Self::HostFacts(..)
            | Self::HypervisorLimitHit
            | Self::ImagePulled { .. }
            | Self::ImageMaterialised { .. }
            | Self::ImageEvicted { .. }
            | Self::DirectiveRefused { .. }
            | Self::OutcomeUnknown { .. }
            | Self::CapacityReported(..)) => other,
        }
    }

    /// The kind as protocol 1.4 carries it: an `Inventory` without its image-store listing.
    fn without_image_listing(self) -> Self {
        match self {
            Self::Inventory {
                vms, left, open, ..
            } => Self::Inventory {
                vms,
                image_store: None,
                left,
                open,
            },
            other @ (Self::VmCloned { .. }
            | Self::VmBooted
            | Self::GuestVerified { .. }
            | Self::GuestRejected { .. }
            | Self::RunnerLaunched
            | Self::RunnerLaunchUnknown
            | Self::RunnerExited { .. }
            | Self::DiagnosticsExported { .. }
            | Self::DiagnosticsLost { .. }
            | Self::VmStopped
            | Self::VmDeleted
            | Self::VmObservedStopped { .. }
            | Self::InventoryIncomplete { .. }
            | Self::HostFacts(..)
            | Self::HypervisorLimitHit
            | Self::ImagePulled { .. }
            | Self::ImageMaterialised { .. }
            | Self::ImageEvicted { .. }
            | Self::DirectiveRefused { .. }
            | Self::OutcomeUnknown { .. }
            | Self::CapacityReported(..)) => other,
        }
    }

    /// The kind as protocol 1.3 carries it: an `ImageMaterialised` without its disk.
    fn without_base_disk(self) -> Self {
        match self {
            Self::ImageMaterialised {
                digest, base_name, ..
            } => Self::ImageMaterialised {
                digest,
                base_name,
                disk_bytes: None,
            },
            other @ (Self::VmCloned { .. }
            | Self::VmBooted
            | Self::GuestVerified { .. }
            | Self::GuestRejected { .. }
            | Self::RunnerLaunched
            | Self::RunnerLaunchUnknown
            | Self::RunnerExited { .. }
            | Self::DiagnosticsExported { .. }
            | Self::DiagnosticsLost { .. }
            | Self::VmStopped
            | Self::VmDeleted
            | Self::VmObservedStopped { .. }
            | Self::InventoryIncomplete { .. }
            | Self::HostFacts(..)
            | Self::HypervisorLimitHit
            | Self::ImagePulled { .. }
            | Self::ImageEvicted { .. }
            | Self::DirectiveRefused { .. }
            | Self::OutcomeUnknown { .. }
            | Self::CapacityReported(..)
            | Self::Inventory { .. }) => other,
        }
    }
}

/// The guest's claims after a successful challenge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestFacts {
    /// Its operating system.
    pub os: GuestOs,
    /// How long it has been up, by its own clock.
    pub uptime: Millis,
}

/// A guest operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestOs {
    /// macOS.
    Macos,
    /// Linux.
    Linux,
}

/// Why a guest was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestRejection {
    /// The answer to the challenge was wrong.
    ChallengeFailed,
    /// The image has no guest agent (ADR 0038).
    AgentMissing,
    /// The guest's facts contradict the image's manifest.
    FactsMismatch,
}

/// Why diagnostics were lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticsLoss {
    /// The data plane refused the export.
    Refused,
    /// The guest did not answer.
    GuestUnreachable,
    /// The output exceeded its bound.
    OverLimit,
}

/// Why a directive was refused. Every reason is definite: the effect did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// It does not fit the resource ledger (I33, ADR 0024).
    InsufficientResources {
        /// The first dimension that does not fit.
        dimension: ResourceDimension,
    },
    /// It needs a dimension whose free amount the data plane cannot determine: a VM's size or
    /// guest is not known, or no listing has been read since the start (ADR 0052). Nothing is
    /// assumed in its place; the dimension comes back when a listing describes it. Written
    /// from protocol 1.1 ([`crate::UNKNOWN_FACTS`]).
    CapacityUnknown {
        /// The first dimension that is not known.
        dimension: ResourceDimension,
    },
    /// The re-observed VM does not match the ownership proof (ADR 0026).
    ProofMismatch,
    /// The `StopVm` or `StartVm` target, a VM the control plane recorded cloning, is absent
    /// from a complete listing: the data plane did not remove it, so the journal and the
    /// provider have desynced, and the control plane quarantines the attempt for review
    /// (ADR 0066). Never touched; a `DeleteVm` of an absent target is done instead (ADR 0053).
    /// Written from protocol 1.2 ([`crate::VANISHED_TARGET`]), `proof_mismatch` before.
    TargetAbsent,
    /// The session is in safe mode and the kind is held (I29).
    SafeMode,
    /// A destructive directive names an image base or a VM the proof cannot cover (ADR 0026).
    ProtectedTarget,
    /// The deadline passed before the directive, or a stage of it, could start: nothing was done.
    DeadlineExpired,
    /// The data plane holds no JIT config for the `LaunchRunner`: none came with it, a new session
    /// emptied the store, or the one held is for another VM. Nothing was delivered. Written from
    /// protocol 1.7 ([`crate::LAUNCH_CONFIG_ABSENT`]), `effect_failed` before.
    LaunchConfigAbsent,
    /// Something that is not this directive holds the name or the image it is for: a process of an
    /// earlier run that still works on it, or a VM of a former Tart folder that holds the name's shim.
    /// Nothing was done. For an image or a base only. Written from protocol 1.9
    /// ([`crate::OPEN_EFFECTS`]), an unknown outcome before.
    Busy,
    /// The effect failed definitely (the provider refused the clone, the guest was not ready).
    EffectFailed,
}

/// A dimension of the resource ledger (ADR 0024).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceDimension {
    /// VM slots.
    VmSlots,
    /// Running macOS guests (two per host, foreign ones included).
    MacosGuests,
    /// Memory.
    Memory,
    /// Disk.
    Disk,
}

impl ResourceDimension {
    /// Every dimension, in the order the ledger checks them.
    pub const ALL: [Self; 4] = [Self::VmSlots, Self::MacosGuests, Self::Memory, Self::Disk];
}

/// Why an outcome is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownReason {
    /// The effect was still running at its deadline and was stopped there.
    Deadline,
    /// The process running the effect was lost (a data-plane restart).
    ProcessLost,
    /// The host slept while the effect ran.
    HostSlept,
    /// The frame was of an older session (I09): it was not executed now, and an earlier
    /// delivery of the same directive may have taken effect (ADR 0042).
    StaleEpoch,
    /// The target of a `StopVm` or `DeleteVm` could not be re-observed: the listing failed, did
    /// not parse or did not finish, so it says nothing about the target (I25), and an earlier
    /// delivery may have taken effect; never `Done` (ADR 0053). Written from protocol 1.1.
    ListingIncomplete,
}

/// A VM given up with the folder it was in (`install --replace --leave-vms`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftVm {
    /// Its name.
    pub name: String,
    /// The id of the folder it was given up with; never a path.
    pub home: String,
    /// Whether that folder showed it in this pass.
    pub seen: bool,
}

/// What is still to be done to an image or to a base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenEffect {
    /// What it is done to.
    pub on: OpenTarget,
    /// Who does it.
    pub by: OpenBy,
}

/// What an effect that is still open is done to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenTarget {
    /// The image that is pulled.
    Image(ImageDigest),
    /// The base that is made or evicted.
    Base(BaseName),
}

/// Who does what is still open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenBy {
    /// The data plane of this run, which has not begun it.
    Queue,
    /// A process that outlived the run which started it.
    Process {
        /// Its id, when the process wrote it down.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
    },
}

/// One VM the provider lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmObservation {
    /// Its name as listed: any text, foreign names included; the control plane classifies it
    /// by shape (`mayfly_domain::classify_vm_name`) and never trusts it further.
    pub name: String,
    /// Its provider instance id, when the provider reports one.
    pub instance_id: Option<ProviderInstanceId>,
    /// Whether it runs.
    pub running: bool,
    /// Its guest operating system, when the provider describes it; `None` is not known, never
    /// a default (ADR 0052). From protocol 1.1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest: Option<GuestOs>,
    /// The memory it runs with, when the provider describes it. From protocol 1.1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// Its disk ceiling, when the provider describes it. From protocol 1.1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
}

/// The data plane's image store as one clean observer pass listed it (protocol 1.5, DP-08):
/// taken while no effect that changes a listing ran (the executor's listing gate), and sent only
/// when the store's listing was complete. Every entry is a fact the store proved at the listing,
/// never an intent: an image only once its content was verified against its digest and while
/// its cache entry is unchanged since, a base only while it is `Ready` and passes the clone proof
/// (ADR 0087). A base being built, retiring, quarantined or tampered with is not listed here,
/// though its VM is in the inventory beside it; the control plane resolves nothing from such a
/// base (`formal/image_store.qnt`, `materialisedOnlyFromReady`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageStoreListing {
    /// The pulled images, in digest order.
    pub images: Vec<ImageDigest>,
    /// The `Ready` bases that pass the clone proof, in name order.
    pub bases: Vec<ListedBase>,
}

/// One `Ready` base of an [`ImageStoreListing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListedBase {
    /// The base.
    pub base_name: BaseName,
    /// The image it was materialised from, as the store recorded it (ADR 0087): the control
    /// plane matches it as well as the name, so a base is never read as another digest's.
    pub digest: ImageDigest,
    /// The disk it reconstructs to, measured from its image's verified manifest; `None` when it
    /// did not measure (never a default, ADR 0052).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
}

/// Why an inventory is incomplete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InventoryGap {
    /// The listing command failed.
    ListFailed,
    /// Its output did not parse.
    Unparseable,
    /// It did not finish by its deadline.
    Deadline,
}

/// The resource ledger at one moment (ADR 0024).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityReport {
    /// Orders reports within one epoch: a higher `(epoch, report_id)` wins.
    pub report_id: u64,
    /// What the host has for VMs, after operator reserves.
    pub totals: Capacity,
    /// What running and in-flight VMs use, ours and foreign.
    pub used: Capacity,
    /// What is free.
    pub free: Capacity,
    /// The part of `used` that foreign VMs take.
    pub foreign: Capacity,
    /// What currently constrains the host.
    pub reasons: BTreeSet<CapacityConstraint>,
    /// The dimensions whose free amount the data plane cannot determine, each with why (ADR
    /// 0052). In each, `used` counts only what is known and `free` is zero; the data plane
    /// refuses what needs the dimension (`capacity_unknown`) until a listing describes it, and
    /// the control plane reads this list to deliver nothing there (CP-04). Empty (and left out)
    /// when everything is known; from protocol 1.1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown: Vec<UnknownCapacity>,
}

/// One dimension the data plane cannot determine, and why (ADR 0052).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownCapacity {
    /// The dimension.
    pub dimension: ResourceDimension,
    /// Every cause, so `mayfly status` and `doctor` can name what to fix.
    pub causes: BTreeSet<UnknownCause>,
}

/// Why a dimension is not known (ADR 0052).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownCause {
    /// No complete inventory has been read since the data plane started: our VMs are not known.
    InventoryNotRead,
    /// No image-store listing has been read since the data plane started, or a listed image or
    /// base's disk has not been measured from its manifest (its kept manifest did not read and
    /// measuring it again failed; ADR 0052's amendment of 2026-11-12, which reuses this cause).
    ImagesNotRead,
    /// The host probe could not size a VM that is not ours.
    ForeignVmUnsized,
    /// A listed VM with the `mf-` prefix whose fact for this dimension is not known (its guest,
    /// its memory while it runs, or its disk).
    VmFactUnknown {
        /// The VM's name as listed.
        vm_name: String,
    },
}

/// One amount per ledger dimension.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    /// VM slots.
    pub vm_slots: u32,
    /// Running macOS guests.
    pub macos_guests: u32,
    /// Memory and disk.
    pub resources: Resources,
}

/// What constrains a host's capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityConstraint {
    /// Free disk is under the low-water mark.
    DiskLowWater,
    /// The host reports memory pressure.
    MemoryPressure,
    /// Foreign VMs take capacity.
    ForeignGuests,
    /// The operator reserved capacity.
    OperatorReserve,
    /// The hypervisor's guest limit is reached.
    HypervisorLimit,
}

/// Facts about the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFacts {
    /// Free disk on the volume of `TART_HOME`, in bytes.
    pub disk_free_bytes: u64,
    /// Whether free disk is under the low-water mark.
    pub disk_low_water: bool,
    /// Whether the host woke from sleep since the last report.
    pub woke: bool,
    /// The provider's version string.
    pub tart_version: String,
    /// Running guests mayfly does not own.
    pub external_guests: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_classify_every_answer_when_its_outcome_is_asked() {
        // given
        let kinds = [
            ObservationKind::DirectiveRefused {
                reason: RefusalReason::SafeMode,
            },
            ObservationKind::OutcomeUnknown {
                reason: UnknownReason::StaleEpoch,
                not_begun: false,
            },
            ObservationKind::RunnerLaunchUnknown,
            ObservationKind::VmBooted,
            ObservationKind::HypervisorLimitHit,
            ObservationKind::VmObservedStopped {
                vm_name: mayfly_domain::Sample::sample(),
            },
        ];

        // when
        let outcomes = kinds.map(|k| k.outcome());

        // then
        assert_eq!(
            outcomes,
            [
                Some(DirectiveOutcome::Refused(RefusalReason::SafeMode)),
                Some(DirectiveOutcome::Unknown),
                Some(DirectiveOutcome::Unknown),
                Some(DirectiveOutcome::Applied),
                None,
                None,
            ]
        );
    }

    #[test]
    fn should_write_proof_mismatch_when_the_session_is_older_than_the_vanished_target() {
        // given
        let absent = ObservationKind::DirectiveRefused {
            reason: RefusalReason::TargetAbsent,
        };
        let sessions = [
            ProtocolVersion::new(1, 0),
            UNKNOWN_FACTS,
            VANISHED_TARGET,
            ProtocolVersion::new(1, 3),
        ];

        // when
        let written = sessions.map(|v| absent.clone().written_in(v));

        // then
        let mismatch = ObservationKind::DirectiveRefused {
            reason: RefusalReason::ProofMismatch,
        };
        assert_eq!(
            written,
            [mismatch.clone(), mismatch, absent.clone(), absent.clone()]
        );
    }

    #[test]
    fn should_write_effect_failed_when_the_session_is_below_1_7() {
        // given
        let absent = ObservationKind::DirectiveRefused {
            reason: RefusalReason::LaunchConfigAbsent,
        };
        let sessions = [
            ProtocolVersion::new(1, 0),
            crate::LAUNCH_CONFIG,
            LAUNCH_CONFIG_ABSENT,
        ];

        // when
        let written = sessions.map(|v| absent.clone().written_in(v));

        // then
        let failed = ObservationKind::DirectiveRefused {
            reason: RefusalReason::EffectFailed,
        };
        assert_eq!(written, [failed.clone(), failed, absent]);
    }

    #[test]
    fn should_leave_not_begun_out_when_the_session_is_below_1_8() {
        // given
        let unseen = |not_begun| ObservationKind::OutcomeUnknown {
            reason: UnknownReason::ListingIncomplete,
            not_begun,
        };
        let sessions = [UNKNOWN_FACTS, LAUNCH_CONFIG_ABSENT, crate::NOT_BEGUN];

        // when
        let written = sessions.map(|v| unseen(true).written_in(v));
        let unproven = serde_json::to_string(&unseen(false)).expect("encodes");

        // then: nothing is proven in an older session, and what is not proven is not said
        assert_eq!(written, [unseen(false), unseen(false), unseen(true)]);
        assert!(!unproven.contains("not_begun"), "{unproven}");
    }

    #[test]
    fn should_leave_the_base_disk_out_when_the_session_is_older_than_measured_disk() {
        use mayfly_domain::Sample as _;

        // given
        let base =
            crate::BaseName::new("mfb-0123456789ab-r2-330-0").unwrap_or_else(|e| panic!("{e}"));
        let materialised = ObservationKind::ImageMaterialised {
            digest: ImageDigest::sample(),
            base_name: base.clone(),
            disk_bytes: Some(50 << 30),
        };

        // when
        let older = materialised.clone().written_in(crate::GUEST_IDENTITY);
        let current = materialised.clone().written_in(crate::MEASURED_BASE_DISK);

        // then: a 1.3 reader gets the 1.3 shape; the control plane reads it as unknown
        assert_eq!(
            older,
            ObservationKind::ImageMaterialised {
                digest: ImageDigest::sample(),
                base_name: base,
                disk_bytes: None,
            }
        );
        assert_eq!(current, materialised);
    }

    #[test]
    fn should_leave_the_image_listing_out_when_the_session_is_older_than_image_listing() {
        use mayfly_domain::Sample as _;

        // given
        let base =
            crate::BaseName::new("mfb-0123456789ab-r2-330-0").unwrap_or_else(|e| panic!("{e}"));
        let vm = VmObservation {
            name: base.as_str().to_owned(),
            instance_id: None,
            running: false,
            guest: Some(GuestOs::Linux),
            memory_bytes: None,
            disk_bytes: Some(50 << 30),
        };
        let listed = ObservationKind::Inventory {
            vms: vec![vm.clone()],
            image_store: Some(ImageStoreListing {
                images: vec![ImageDigest::sample()],
                bases: vec![ListedBase {
                    base_name: base,
                    digest: ImageDigest::sample(),
                    disk_bytes: Some(50 << 30),
                }],
            }),
            left: Vec::new(),
            open: Vec::new(),
        };

        // when
        let older = listed.clone().written_in(crate::MEASURED_BASE_DISK);
        let current = listed.clone().written_in(IMAGE_LISTING);

        // then: a 1.4 reader gets the inventory alone, which resolves nothing it did not before
        assert_eq!(
            older,
            ObservationKind::Inventory {
                vms: vec![vm],
                image_store: None,
                left: Vec::new(),
                open: Vec::new(),
            }
        );
        let text = serde_json::to_string(&older).expect("encodes");
        assert!(!text.contains("image_store"), "{text}");
        assert_eq!(current, listed);
    }

    #[test]
    fn should_write_an_incomplete_inventory_when_the_session_cannot_be_told_of_vms_left() {
        // given
        let left = LeftVm {
            name: "mf-pool-1".to_owned(),
            home: "0000000000000000000000000000000d".to_owned(),
            seen: false,
        };
        let listed = |left: Vec<LeftVm>| ObservationKind::Inventory {
            vms: Vec::new(),
            image_store: None,
            left,
            open: Vec::new(),
        };

        // when
        let older = listed(vec![left.clone()]).written_in(LAUNCH_CONFIG_ABSENT);
        let older_without = listed(Vec::new()).written_in(LAUNCH_CONFIG_ABSENT);
        let current = listed(vec![left.clone()]).written_in(crate::LEFT_BEHIND);

        // then: never a complete listing that lacks the name and does not say why
        assert_eq!(
            older,
            ObservationKind::InventoryIncomplete {
                reason: InventoryGap::ListFailed,
            }
        );
        assert_eq!(older_without, listed(Vec::new()));
        assert_eq!(current, listed(vec![left]));
    }

    #[test]
    fn should_write_an_unknown_outcome_when_the_session_does_not_know_busy() {
        // given
        let busy = ObservationKind::DirectiveRefused {
            reason: RefusalReason::Busy,
        };

        // when
        let older = busy.clone().written_in(crate::LEFT_BEHIND);
        let oldest = busy.clone().written_in(ProtocolVersion::new(1, 0));
        let current = busy.clone().written_in(crate::OPEN_EFFECTS);

        // then
        let unknown = ObservationKind::OutcomeUnknown {
            reason: UnknownReason::ProcessLost,
            not_begun: false,
        };
        assert_eq!((older, oldest), (unknown.clone(), unknown));
        assert_eq!(current, busy);
    }

    #[test]
    fn should_write_an_incomplete_inventory_when_the_session_cannot_be_told_of_open_effects() {
        use mayfly_domain::Sample as _;

        // given
        let listed = |open: Vec<OpenEffect>| ObservationKind::Inventory {
            vms: Vec::new(),
            image_store: None,
            left: Vec::new(),
            open,
        };
        let pull = OpenEffect {
            on: OpenTarget::Image(ImageDigest::sample()),
            by: OpenBy::Process { pid: Some(4242) },
        };

        // when
        let older = listed(vec![pull.clone()]).written_in(crate::LEFT_BEHIND);
        let older_without = listed(Vec::new()).written_in(crate::LEFT_BEHIND);
        let current = listed(vec![pull.clone()]).written_in(crate::OPEN_EFFECTS);

        // then: never a listing that shows as not done what is still under way
        assert_eq!(
            older,
            ObservationKind::InventoryIncomplete {
                reason: InventoryGap::ListFailed,
            }
        );
        assert_eq!(older_without, listed(Vec::new()));
        assert_eq!(current, listed(vec![pull]));
    }

    fn report_with_unknown_memory() -> CapacityReport {
        CapacityReport {
            report_id: 1,
            totals: Capacity::default(),
            used: Capacity::default(),
            free: Capacity::default(),
            foreign: Capacity::default(),
            reasons: BTreeSet::new(),
            unknown: vec![UnknownCapacity {
                dimension: ResourceDimension::Memory,
                causes: BTreeSet::from([UnknownCause::VmFactUnknown {
                    vm_name: "mf-x".to_owned(),
                }]),
            }],
        }
    }

    #[test]
    fn should_write_only_what_the_session_accepted_when_it_is_older_than_the_unknown_facts() {
        // given
        let v1_0 = ProtocolVersion::new(1, 0);
        let described = VmObservation {
            name: "mf-x".to_owned(),
            instance_id: None,
            running: true,
            guest: Some(GuestOs::Linux),
            memory_bytes: Some(1),
            disk_bytes: Some(2),
        };
        let kinds = [
            ObservationKind::DirectiveRefused {
                reason: RefusalReason::CapacityUnknown {
                    dimension: ResourceDimension::Disk,
                },
            },
            ObservationKind::OutcomeUnknown {
                reason: UnknownReason::ListingIncomplete,
                not_begun: false,
            },
            ObservationKind::CapacityReported(report_with_unknown_memory()),
            ObservationKind::Inventory {
                vms: vec![described.clone()],
                image_store: None,
                left: Vec::new(),
                open: Vec::new(),
            },
            ObservationKind::VmDeleted,
        ];

        // when
        let old = kinds.clone().map(|k| k.written_in(v1_0));
        let current = kinds.clone().map(|k| k.written_in(UNKNOWN_FACTS));

        // then
        assert_eq!(current, kinds, "a 1.1 session carries everything");
        assert_eq!(
            old,
            [
                ObservationKind::DirectiveRefused {
                    reason: RefusalReason::InsufficientResources {
                        dimension: ResourceDimension::Disk,
                    },
                },
                ObservationKind::OutcomeUnknown {
                    reason: UnknownReason::Deadline,
                    not_begun: false
                },
                ObservationKind::CapacityReported(CapacityReport {
                    unknown: Vec::new(),
                    ..report_with_unknown_memory()
                }),
                ObservationKind::Inventory {
                    vms: vec![VmObservation {
                        guest: None,
                        memory_bytes: None,
                        disk_bytes: None,
                        ..described
                    }],
                    image_store: None,
                    left: Vec::new(),
                    open: Vec::new(),
                },
                ObservationKind::VmDeleted,
            ]
        );
        for kind in &old {
            let text = serde_json::to_string(kind).expect("encodes");
            assert!(
                !text.contains("capacity_unknown")
                    && !text.contains("listing_incomplete")
                    && !text.contains("\"unknown\":")
                    && !text.contains("\"guest\":"),
                "{text}"
            );
        }
    }
}
