//! The placement's events (`doc/domain-model.md` §6.7), with golden samples under
//! `tests/fixtures/events/<type>/`. Event types are unique across the registry, so the
//! directive bookkeeping that the attempt also has is named `placement_*` here.

use mayfly_domain::{Deadline, DirectiveId, Epoch, HostId, ImageDigest, Millis};
use serde::{Deserialize, Serialize};

use super::state::{EvictionScope, PinMark, PlacementDirective, WaitReason};
use crate::attempt::RefusalReason;
use crate::capacity::Dimension;
use crate::event::DomainEvent;
use crate::event_set;
use crate::image::RunnerVersion;

/// The placement accepted a command under a newer run epoch than any before (I18); recorded
/// ahead of that command's events so `evolve` knows the epoch to fence with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementEpochAdvanced {
    /// The new highest run epoch.
    pub epoch: Epoch,
}

impl DomainEvent for PlacementEpochAdvanced {
    const EVENT_TYPE: &'static str = "placement_epoch_advanced";
    const SCHEMA_VERSION: u32 = 1;
}

/// The image is wanted on the host (P17).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementRequested {
    /// The host.
    pub host_id: HostId,
    /// The image.
    pub digest: ImageDigest,
    /// The runner version of the first base.
    pub runner_version: RunnerVersion,
}

impl DomainEvent for PlacementRequested {
    const EVENT_TYPE: &'static str = "placement_requested";
    const SCHEMA_VERSION: u32 = 1;
}

/// A directive's intent, persisted before it is sent (ADR 0034).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementDirectiveIssued {
    /// The directive.
    pub directive_id: DirectiveId,
    /// What it asks.
    pub directive: PlacementDirective,
    /// By when.
    pub deadline: Deadline,
    /// The pools that pinned the image then; absent from an issue before CP-26.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pins: Option<Vec<PinMark>>,
}

impl DomainEvent for PlacementDirectiveIssued {
    const EVENT_TYPE: &'static str = "placement_directive_issued";
    const SCHEMA_VERSION: u32 = 1;
}

/// The directive relay put the pending directive on the link (CP-02): from now on its deadline
/// runs. A directive held unsent never times out (ADR 0025). Version 2 records the run epoch of
/// the session whose frame carried it (DP-08). Only a listing of a later session may show the
/// directive completed: that session ended, and so did every registry write it could make (a
/// child that survives a killed data plane, which may still be running as a Tart process, cannot
/// write the registry's Ready or a verified image, and the listing names it as open, CP-26), and an
/// eviction that removed an earlier base was resolved before this directive was issued, so such a
/// listing comes after both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementDirectiveSent {
    /// The directive.
    pub directive_id: DirectiveId,
    /// The deadline the frame carried.
    pub deadline: Deadline,
    /// The run epoch the frame was stamped with; `None` when version 1 did not record it.
    pub epoch: Option<Epoch>,
}

impl DomainEvent for PlacementDirectiveSent {
    const EVENT_TYPE: &'static str = "placement_directive_sent";
    const SCHEMA_VERSION: u32 = 2;
}

/// Version 1 of [`PlacementDirectiveSent`] (CP-07), without the epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementDirectiveSentV1 {
    /// The directive.
    pub directive_id: DirectiveId,
    /// The deadline the frame carried.
    pub deadline: Deadline,
}

impl DomainEvent for PlacementDirectiveSentV1 {
    const EVENT_TYPE: &'static str = "placement_directive_sent";
    const SCHEMA_VERSION: u32 = 1;
}

/// Version 1 recorded no epoch: it reads as unknown, so no listing shows that directive
/// completed and only its late answer or its base's absence resolves it, as before DP-08.
fn upcast_sent_v1(old: PlacementDirectiveSentV1) -> PlacementEvent {
    PlacementEvent::PlacementDirectiveSent(PlacementDirectiveSent {
        directive_id: old.directive_id,
        deadline: old.deadline,
        epoch: None,
    })
}

/// Whether the pending directive took effect is not known; only an observation resolves it
/// (I10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementOutcomeUnknown {
    /// The directive.
    pub directive_id: DirectiveId,
    /// When it became unknown.
    pub since: Millis,
}

impl DomainEvent for PlacementOutcomeUnknown {
    const EVENT_TYPE: &'static str = "placement_outcome_unknown";
    const SCHEMA_VERSION: u32 = 1;
}

/// A complete listing showed that the pending directive, whose outcome was unknown, did not
/// apply, or the host said so late: a pull or a build is due again once its pace allows it, and an
/// eviction is decided anew, the base serving on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementDirectiveNotApplied {
    /// The directive.
    pub directive_id: DirectiveId,
    /// When that was recorded: the pace counts from it. Absent from one before CP-26.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<Millis>,
}

impl DomainEvent for PlacementDirectiveNotApplied {
    const EVENT_TYPE: &'static str = "placement_directive_not_applied";
    const SCHEMA_VERSION: u32 = 1;
}

/// The data plane definitely did not apply the pending directive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementDirectiveRefused {
    /// The directive.
    pub directive_id: DirectiveId,
    /// Why.
    pub reason: RefusalReason,
    /// When that was recorded: the pace of a refused eviction counts from it. Absent from one
    /// before CP-26.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<Millis>,
}

impl DomainEvent for PlacementDirectiveRefused {
    const EVENT_TYPE: &'static str = "placement_directive_refused";
    const SCHEMA_VERSION: u32 = 1;
}

/// The host declined the pending directive: it began nothing, and nothing is wrong with the
/// image. What was due stays due, and waits for the host (CP-26).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementDirectiveDeclined {
    /// The directive.
    pub directive_id: DirectiveId,
    /// Why.
    pub reason: WaitReason,
    /// The dimension it was short of, for want of room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimension: Option<Dimension>,
    /// When that was recorded: the delay counts from it.
    pub at: Millis,
}

impl DomainEvent for PlacementDirectiveDeclined {
    const EVENT_TYPE: &'static str = "placement_directive_declined";
    const SCHEMA_VERSION: u32 = 1;
}

/// A directive that was issued and never sent was taken back: the pins do not ask for it any more,
/// or the daemon started anew over an eviction. It did nothing (ADR 0025). Without an id, an
/// eviction whose directive was not issued yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementDirectiveWithdrawn {
    /// The directive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_id: Option<DirectiveId>,
}

impl DomainEvent for PlacementDirectiveWithdrawn {
    const EVENT_TYPE: &'static str = "placement_directive_withdrawn";
    const SCHEMA_VERSION: u32 = 1;
}

/// Something stands under a base's name that is not a base mayfly can use, and the placement
/// counts it no more: a build or an eviction that is over left it, or, without an id, the host
/// refuses for good to evict it. Nothing is deleted. The placement goes on with the base that serves,
/// and has failed without one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementLeftBehind {
    /// The directive that left it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive_id: Option<DirectiveId>,
    /// The base's runner version, which with the digest is its name.
    pub runner_version: RunnerVersion,
}

impl DomainEvent for PlacementLeftBehind {
    const EVENT_TYPE: &'static str = "placement_left_behind";
    const SCHEMA_VERSION: u32 = 1;
}

/// The image was pulled by digest and re-hashed to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ImagePulled {
    /// The directive answered.
    pub directive_id: DirectiveId,
}

impl DomainEvent for ImagePulled {
    const EVENT_TYPE: &'static str = "image_pulled";
    const SCHEMA_VERSION: u32 = 1;
}

/// The pulled content re-hashed to another digest (dm §9.3); P17 rejects the image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ImageDriftDetected {
    /// The directive answered.
    pub directive_id: DirectiveId,
    /// The digest pulled.
    pub expected: ImageDigest,
    /// What it hashed to.
    pub observed: ImageDigest,
}

impl DomainEvent for ImageDriftDetected {
    const EVENT_TYPE: &'static str = "image_drift_detected";
    const SCHEMA_VERSION: u32 = 1;
}

/// The placement failed: its pull or its first materialisation was refused, or it drifted. A
/// new request starts again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlacementFailed {}

impl DomainEvent for PlacementFailed {
    const EVENT_TYPE: &'static str = "placement_failed";
    const SCHEMA_VERSION: u32 = 1;
}

/// The image or the base the placement stood on is gone, as a listing made after it showed: the
/// home holding them moved, or they were deleted by hand. The image is wanted again, both base
/// pointers are dropped, and so is a directive held unsent. A previous base still there stays on
/// disk, on no pointer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BaseLost {}

impl DomainEvent for BaseLost {
    const EVENT_TYPE: &'static str = "base_lost";
    const SCHEMA_VERSION: u32 = 1;
}

/// A base named by the digest and this runner version exists; the base pointer moves to it and
/// the base it moved from is kept for rollback. Version 2 records the disk the base
/// reconstructs to, as the data plane measured it from the image's manifest (CP-07, protocol
/// 1.4): what the control plane plans a clone at when `clone_disk_gib` is not configured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ImageMaterialised {
    /// The directive answered.
    pub directive_id: DirectiveId,
    /// The runner installed: with the digest, the base's name.
    pub runner_version: RunnerVersion,
    /// The base's measured disk; `None` when the data plane did not report it (an older data
    /// plane, or a manifest that did not measure): unknown, never a default (ADR 0052).
    pub disk_bytes: Option<u64>,
}

impl DomainEvent for ImageMaterialised {
    const EVENT_TYPE: &'static str = "image_materialised";
    const SCHEMA_VERSION: u32 = 2;
}

/// Version 1 of [`ImageMaterialised`] (KER-11), without the disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ImageMaterialisedV1 {
    /// The directive answered.
    pub directive_id: DirectiveId,
    /// The runner installed: with the digest, the base's name.
    pub runner_version: RunnerVersion,
}

impl DomainEvent for ImageMaterialisedV1 {
    const EVENT_TYPE: &'static str = "image_materialised";
    const SCHEMA_VERSION: u32 = 1;
}

/// Version 1 recorded no disk: it reads as unknown, so a clone of that base is planned with no
/// disk and the data plane's gate (I33) refuses what does not fit, as before CP-07.
fn upcast_materialised_v1(old: ImageMaterialisedV1) -> PlacementEvent {
    PlacementEvent::ImageMaterialised(ImageMaterialised {
        directive_id: old.directive_id,
        runner_version: old.runner_version,
        disk_bytes: None,
    })
}

/// Another base of the same digest is wanted (a runner-only refresh).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BaseRefreshRequested {
    /// The runner version of the new base.
    pub runner_version: RunnerVersion,
}

impl DomainEvent for BaseRefreshRequested {
    const EVENT_TYPE: &'static str = "base_refresh_requested";
    const SCHEMA_VERSION: u32 = 1;
}

/// The base pointer moved back to the previous base; the base it left is kept as the previous.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BaseRolledBack {
    /// The runner version of the base now pointed at.
    pub to: RunnerVersion,
    /// The runner version of the base it left.
    pub from: RunnerVersion,
}

impl DomainEvent for BaseRolledBack {
    const EVENT_TYPE: &'static str = "base_rolled_back";
    const SCHEMA_VERSION: u32 = 1;
}

/// An eviction of bases nothing references started (P17).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EvictionRequested {
    /// Which bases.
    pub scope: EvictionScope,
}

impl DomainEvent for EvictionRequested {
    const EVENT_TYPE: &'static str = "eviction_requested";
    const SCHEMA_VERSION: u32 = 1;
}

/// A base was evicted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ImageEvicted {
    /// The directive answered.
    pub directive_id: DirectiveId,
    /// The evicted base's runner version.
    pub runner_version: RunnerVersion,
}

impl DomainEvent for ImageEvicted {
    const EVENT_TYPE: &'static str = "image_evicted";
    const SCHEMA_VERSION: u32 = 1;
}

event_set! {
    /// Everything that happens to a placement.
    pub enum PlacementEvent {
        /// See [`PlacementEpochAdvanced`].
        PlacementEpochAdvanced(PlacementEpochAdvanced),
        /// See [`PlacementRequested`].
        PlacementRequested(PlacementRequested),
        /// See [`PlacementDirectiveIssued`].
        PlacementDirectiveIssued(PlacementDirectiveIssued),
        /// See [`PlacementDirectiveSent`].
        PlacementDirectiveSent(PlacementDirectiveSent),
        /// See [`PlacementOutcomeUnknown`].
        PlacementOutcomeUnknown(PlacementOutcomeUnknown),
        /// See [`PlacementDirectiveNotApplied`].
        PlacementDirectiveNotApplied(PlacementDirectiveNotApplied),
        /// See [`PlacementDirectiveRefused`].
        PlacementDirectiveRefused(PlacementDirectiveRefused),
        /// See [`PlacementDirectiveDeclined`].
        PlacementDirectiveDeclined(PlacementDirectiveDeclined),
        /// See [`PlacementDirectiveWithdrawn`].
        PlacementDirectiveWithdrawn(PlacementDirectiveWithdrawn),
        /// See [`PlacementLeftBehind`].
        PlacementLeftBehind(PlacementLeftBehind),
        /// See [`ImagePulled`].
        ImagePulled(ImagePulled),
        /// See [`ImageDriftDetected`].
        ImageDriftDetected(ImageDriftDetected),
        /// See [`PlacementFailed`].
        PlacementFailed(PlacementFailed),
        /// See [`ImageMaterialised`].
        ImageMaterialised(ImageMaterialised),
        /// See [`BaseRefreshRequested`].
        BaseRefreshRequested(BaseRefreshRequested),
        /// See [`BaseRolledBack`].
        BaseRolledBack(BaseRolledBack),
        /// See [`EvictionRequested`].
        EvictionRequested(EvictionRequested),
        /// See [`ImageEvicted`].
        ImageEvicted(ImageEvicted),
        /// See [`BaseLost`].
        BaseLost(BaseLost),
    }
    legacy {
        ImageMaterialisedV1 => upcast_materialised_v1,
        PlacementDirectiveSentV1 => upcast_sent_v1,
    }
}
