//! The placement's folded state, the value types its events carry, its commands and its
//! refusals.

use std::collections::BTreeSet;

use mayfly_domain::{Deadline, DirectiveId, Epoch, HostId, ImageDigest, Millis, PoolName};
use serde::{Deserialize, Serialize};

use crate::aggregate::{CommandBody, Rejection};
use crate::attempt::RefusalReason;
use crate::capacity::Dimension;
use crate::image::{RunnerVersion, base_name, digest12};

/// The stream instance of the placement of `digest` on `host`: `<host_id>-<digest12>`, so the
/// stream is `placement-<host_id>-<digest12>` (`doc/domain-model.md` §6.7).
#[must_use]
pub fn placement_instance(host: &HostId, digest: &ImageDigest) -> String {
    format!("{host}-{}", digest12(digest))
}

/// What a placement directive asks the data plane to do; the digest is the stream's, and a base
/// is named by the digest and its runner version ([`base_name`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementDirective {
    /// Pull the image by digest, never by tag, and re-hash it (dm §9.3).
    PullImage,
    /// Materialise the base for this runner version from the pulled image (ADR 0039).
    MaterialiseImage {
        /// The runner installed into the base.
        runner_version: RunnerVersion,
    },
    /// Evict the base of this runner version (P17).
    EvictImage {
        /// The base's runner version.
        runner_version: RunnerVersion,
    },
}

impl PlacementDirective {
    /// The base this directive creates or removes, for `digest`; `None` for a pull.
    #[must_use]
    pub fn base_name(self, digest: &ImageDigest) -> Option<String> {
        match self {
            Self::PullImage => None,
            Self::MaterialiseImage { runner_version } | Self::EvictImage { runner_version } => {
                Some(base_name(digest, runner_version))
            }
        }
    }
}

/// Which bases an eviction removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvictionScope {
    /// Only the base kept for rollback.
    Previous,
    /// Every base of the placement: the previous one first, then the current one.
    Placement,
}

/// The placement's phase (`doc/domain-model.md` §6.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementPhase {
    /// No `PlacementRequested` yet.
    Unrequested,
    /// Requested: a pull is to be issued.
    Wanted,
    /// A pull is pending: the only one for this host and digest.
    Pulling,
    /// Pulled and re-hashed; the first base is to be materialised.
    Pulled,
    /// A base exists: clones may be made from [`PlacementState::base`].
    Materialised,
    /// An eviction is under way.
    Evicting,
    /// Every base is evicted; a new request starts again.
    Evicted,
    /// The pull or the first materialisation failed, or the image drifted.
    Failed,
}

/// Whether the pending directive's outcome is known to be still on its way, or unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOutcome {
    /// Issued; an answer may still come.
    InFlight,
    /// The deadline passed without an answer, or the run that sent it ended (DP-08's decision
    /// B): whether the effect happened is not known. Leaves only on an observation (I10, ADR
    /// 0025).
    Unknown {
        /// When the outcome became unknown.
        since: Millis,
    },
}

/// The `pending` overlay: at most one directive per placement, so at most one pull per host and
/// digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pending {
    /// The directive.
    pub directive_id: DirectiveId,
    /// What it asks.
    pub directive: PlacementDirective,
    /// Its deadline: the one it was issued with until it is sent, then the one its frame
    /// carried (`PlacementDirectiveSent`).
    pub deadline: Deadline,
    /// The relay put it on the link: only then can it time out (a directive held unsent, in safe
    /// mode or without a session, did nothing, ADR 0025).
    pub sent: bool,
    /// The run epoch of the session that carried it, once sent (`PlacementDirectiveSent` v2);
    /// `None` before, or when a version-1 event did not record it. A listing of a later epoch
    /// was taken after that session ended, so after every write the directive could have made to
    /// the image store's registry (a Tart process the killed run started may still be running, but
    /// cannot write the registry, and the listing names it as open, CP-26), and after any removal
    /// resolved before the directive was issued (DP-08).
    pub sent_epoch: Option<Epoch>,
    /// In flight or unknown.
    pub outcome: PendingOutcome,
}

/// Why the host declined a directive (CP-26): it began nothing, and nothing is wrong with the
/// image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    /// No room in a dimension.
    InsufficientResources,
    /// What is free in a dimension, or what the image needs, is not known.
    CapacityUnknown,
    /// The data plane is in safe mode.
    SafeMode,
    /// The deadline was over before it began.
    DeadlineExpired,
    /// Something else holds the image or the base's name.
    Busy,
}

impl WaitReason {
    /// Its `snake_case` code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::InsufficientResources => "insufficient_resources",
            Self::CapacityUnknown => "capacity_unknown",
            Self::SafeMode => "safe_mode",
            Self::DeadlineExpired => "deadline_expired",
            Self::Busy => "busy",
        }
    }

    /// Whether a report that shows room ends the wait too, not only its delay.
    #[must_use]
    pub const fn is_for_room(self) -> bool {
        match self {
            Self::InsufficientResources | Self::CapacityUnknown => true,
            Self::SafeMode | Self::DeadlineExpired | Self::Busy => false,
        }
    }
}

/// The wait of a placement whose latest answer is a decline. What was due stays due; when it is
/// issued again is the policy's (`placement::policy::may_try`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    /// Of the latest decline.
    pub reason: WaitReason,
    /// The dimension it was short of, for want of room.
    pub dimension: Option<Dimension>,
    /// The first decline in a row.
    pub since: Millis,
    /// The latest.
    pub last: Millis,
    /// How many in a row.
    pub declines: u32,
    /// The run epoch the latest was recorded under.
    pub epoch: Epoch,
}

/// A pool that pins the image, with the revision of its stream at which it did.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PinMark {
    /// The pool.
    pub pool: PoolName,
    /// The revision: a pin that goes and comes back has another.
    pub revision: u64,
}

/// The pace of the tries that ended with nothing done, and of refused evictions. Only an answer ends
/// it, so a daemon that dies in each build does not begin it again at every start. Pinned by
/// `tests/placement/waits.rs::should_count_the_fruitless_tries_when_no_answer_comes_between`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stall {
    /// How many since the latest answer.
    pub tries: u32,
    /// When the latest ended.
    pub at: Millis,
    /// The next one waits for its time: false once it was issued.
    pub resting: bool,
}

/// Why a placement failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementFailure {
    /// The data plane definitely did not apply the pull or the first materialisation.
    Refused(RefusalReason),
    /// The pulled content re-hashed to another digest.
    Drift,
    /// The build, or the eviction of the only base, left something under this base's name.
    LeftBehind(RunnerVersion),
}

/// The state of one placement stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementState {
    /// The phase.
    pub phase: PlacementPhase,
    /// The highest run epoch accepted (I18).
    pub epoch: Epoch,
    /// The host, fixed by the first request.
    pub host_id: Option<HostId>,
    /// The digest, fixed by the first request.
    pub digest: Option<ImageDigest>,
    /// The runner version the next materialisation installs.
    pub wanted: Option<RunnerVersion>,
    /// The base pointer: the runner version of the base clones are made from.
    pub base: Option<RunnerVersion>,
    /// The base the pointer moved from, kept for rollback (ADR 0039 decision 2) until it is
    /// evicted.
    pub previous: Option<RunnerVersion>,
    /// The eviction under way.
    pub eviction: Option<EvictionScope>,
    /// The pending directive.
    pub pending: Option<Pending>,
    /// Why it failed, in `Failed`.
    pub failure: Option<PlacementFailure>,
    /// The disk a base of this image reconstructs to, as the data plane last measured it (every
    /// base of one digest is its image's size); `None` until one is reported.
    pub disk_bytes: Option<u64>,
    /// The run epoch of the directive that pulled the image or made the latest base: a listing
    /// of a later epoch was taken after it (`BaseLost`).
    pub made_epoch: Option<Epoch>,
    /// The wait for the host, while the latest answer is a decline.
    pub waiting: Option<Waiting>,
    /// The pace of the tries without anything done.
    pub stall: Option<Stall>,
    /// The pins the latest directive was issued for; `None` when the issue did not record them.
    pub issued_for: Option<Vec<PinMark>>,
    /// The base of the latest directive, when that was an eviction the host refused.
    pub eviction_refused: Option<RunnerVersion>,
    /// The bases that were given up with something under their names, until one is built there.
    pub left_behind: BTreeSet<RunnerVersion>,
}

impl PlacementState {
    /// The state of a stream with no events.
    #[must_use]
    pub const fn initial() -> Self {
        Self {
            phase: PlacementPhase::Unrequested,
            epoch: Epoch::new(0),
            host_id: None,
            digest: None,
            wanted: None,
            base: None,
            previous: None,
            eviction: None,
            pending: None,
            failure: None,
            disk_bytes: None,
            made_epoch: None,
            waiting: None,
            stall: None,
            issued_for: None,
            eviction_refused: None,
            left_behind: BTreeSet::new(),
        }
    }

    /// The name of the base clones are made from, while one is materialised.
    #[must_use]
    pub fn base_name(&self) -> Option<String> {
        Some(base_name(self.digest.as_ref()?, self.base?))
    }
}

/// The commands of `doc/domain-model.md` §6.7, with the observations that answer its
/// directives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum PlacementCommand {
    /// P17: the image is wanted on the host, with this runner version.
    RequestPlacement {
        /// The host.
        host_id: HostId,
        /// The image.
        digest: ImageDigest,
        /// The runner version of the first base.
        runner_version: RunnerVersion,
    },
    /// The placement manager issues the next directive, if one is due.
    IssueDirective {
        /// The directive's id.
        directive_id: DirectiveId,
        /// Its deadline.
        deadline: Deadline,
        /// The pools that pin the image now; empty for an image no pool pins, and then left out of
        /// the intent, which digests as before CP-26.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        pins: Vec<PinMark>,
    },
    /// The directive relay put the pending directive on the link (CP-02).
    RecordSent {
        /// The directive.
        directive_id: DirectiveId,
        /// The deadline the frame carried.
        deadline: Deadline,
    },
    /// The pull completed and re-hashed to the digest.
    RecordPulled {
        /// The directive answered.
        directive_id: DirectiveId,
    },
    /// The pulled content re-hashed to another digest.
    RecordDrift {
        /// The directive answered.
        directive_id: DirectiveId,
        /// What it hashed to.
        observed: ImageDigest,
    },
    /// The base was materialised.
    RecordMaterialised {
        /// The directive answered.
        directive_id: DirectiveId,
        /// The base's disk as the data plane measured it, when it reported one (protocol 1.4);
        /// left out of the intent when absent, so an answer without it digests as before.
        #[serde(skip_serializing_if = "Option::is_none")]
        disk_bytes: Option<u64>,
    },
    /// The base was evicted.
    RecordEvicted {
        /// The directive answered.
        directive_id: DirectiveId,
    },
    /// The data plane definitely did not apply the directive.
    RecordRefused {
        /// The directive answered.
        directive_id: DirectiveId,
        /// Why.
        reason: RefusalReason,
    },
    /// The host declined: it began nothing, and nothing is wrong with the image. Of a directive
    /// whose outcome is unknown it says that nothing was done.
    RecordDeclined {
        /// The directive answered.
        directive_id: DirectiveId,
        /// Why.
        reason: WaitReason,
        /// The dimension it was short of.
        dimension: Option<Dimension>,
    },
    /// What was issued and not sent is not wanted any more. Without an id, an eviction whose
    /// directive was not issued yet.
    Withdraw {
        /// The directive held.
        directive_id: Option<DirectiveId>,
    },
    /// A listing showed that a build or an eviction whose outcome was unknown is over and left
    /// something under the base's name. Without an id, that the base whose eviction the host
    /// refused is there and not `Ready`, so it can never go.
    RecordLeftBehind {
        /// The directive.
        directive_id: Option<DirectiveId>,
    },
    /// The deadline passed without an answer, or (under a later run epoch than the send's) the
    /// run that sent it ended.
    RecordOutcomeUnknown {
        /// The directive.
        directive_id: DirectiveId,
    },
    /// A complete listing showed that the directive, whose outcome was unknown, did not apply.
    RecordNotApplied {
        /// The directive.
        directive_id: DirectiveId,
    },
    /// Materialise another base of the same digest (a runner-only refresh, ADR 0039 decision 4).
    RequestRefresh {
        /// The runner version of the new base.
        runner_version: RunnerVersion,
    },
    /// Move the base pointer back to the previous base.
    RollBackBase,
    /// Evict bases nothing references (P17).
    RequestEviction {
        /// Which bases.
        scope: EvictionScope,
        /// Pools and live clones referencing them, counted by the policy (the data plane
        /// re-checks against its base set).
        references: u32,
    },
    /// A complete listing shows neither the materialised base, nor a VM under its name; or, of
    /// a placement only pulled, not the image (`formal/image_store.qnt`, `recordBaseLost`).
    RecordBaseLost {
        /// What says the listing was taken after what it lacks was made.
        evidence: LossEvidence,
    },
}

/// Why a listing that lacks an image or a base says it is gone: observations are not ordered,
/// so one read now may have been taken before the pull or the build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LossEvidence {
    /// The listing is of a later run epoch than the directive that made it: refused
    /// (`listing_not_later`) when it is not.
    LaterRun,
    /// The listing answers an ask made after the same placement was seen to lack its base. Of
    /// a base only: an image is lost only to a later run.
    Confirmed,
}

impl CommandBody for PlacementCommand {
    const TYPES: &'static [&'static str] = &[
        "request_placement",
        "issue_directive",
        "record_sent",
        "record_pulled",
        "record_drift",
        "record_materialised",
        "record_evicted",
        "record_refused",
        "record_declined",
        "withdraw",
        "record_left_behind",
        "record_outcome_unknown",
        "record_not_applied",
        "request_refresh",
        "roll_back_base",
        "request_eviction",
        "record_base_lost",
    ];

    fn command_type(&self) -> &'static str {
        match self {
            Self::RequestPlacement { .. } => "request_placement",
            Self::IssueDirective { .. } => "issue_directive",
            Self::RecordSent { .. } => "record_sent",
            Self::RecordPulled { .. } => "record_pulled",
            Self::RecordDrift { .. } => "record_drift",
            Self::RecordMaterialised { .. } => "record_materialised",
            Self::RecordEvicted { .. } => "record_evicted",
            Self::RecordRefused { .. } => "record_refused",
            Self::RecordDeclined { .. } => "record_declined",
            Self::Withdraw { .. } => "withdraw",
            Self::RecordLeftBehind { .. } => "record_left_behind",
            Self::RecordOutcomeUnknown { .. } => "record_outcome_unknown",
            Self::RecordNotApplied { .. } => "record_not_applied",
            Self::RequestRefresh { .. } => "request_refresh",
            Self::RollBackBase => "roll_back_base",
            Self::RequestEviction { .. } => "request_eviction",
            Self::RecordBaseLost { .. } => "record_base_lost",
        }
    }
}

/// A refusal of the `ImagePlacement` aggregate. Its serde form is its code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlacementRejection {
    /// The stream has no `PlacementRequested`.
    NotRequested,
    /// The command's run epoch is older than the placement's (I18).
    StaleRun,
    /// A request for another host or digest than the stream's.
    PlacementDiffers,
    /// A directive is pending: one at a time, so one pull per host and digest.
    DirectivePending,
    /// No directive is due in this phase.
    NothingToIssue,
    /// The answer names no pending directive of its kind.
    NotPending,
    /// A drift report whose observed digest is the expected one.
    NoDrift,
    /// A timeout of a directive never sent: held unsent, nothing happened.
    NotSent,
    /// The pending directive's deadline has not passed, and it was sent in this run (or its send
    /// recorded no epoch).
    DeadlineNotPassed,
    /// "Not applied" of a directive whose outcome is not unknown.
    OutcomeNotUnknown,
    /// Refresh, rollback and eviction need a materialised base.
    NotMaterialised,
    /// An eviction while a pool or a live clone references the base.
    BaseReferenced,
    /// A rollback or an eviction of the previous base when none is kept.
    NoPreviousBase,
    /// A refresh while the previous base is still kept: evict it first (at most two bases).
    PreviousBaseHeld,
    /// A loss of a placement that stands on no image and no base.
    NothingLost,
    /// The listing is not of a later run than the one that made what it lacks.
    ListingNotLater,
    /// A withdrawal of a directive that was sent.
    AlreadySent,
    /// A withdrawal without an id while no eviction waits for its directive.
    NothingToWithdraw,
    /// A base that can never go, while no eviction of one was refused.
    NothingLeftBehind,
}

impl Rejection for PlacementRejection {
    const CODES: &'static [&'static str] = &[
        "not_requested",
        "stale_run",
        "placement_differs",
        "directive_pending",
        "nothing_to_issue",
        "not_pending",
        "no_drift",
        "not_sent",
        "deadline_not_passed",
        "outcome_not_unknown",
        "not_materialised",
        "base_referenced",
        "no_previous_base",
        "previous_base_held",
        "nothing_lost",
        "listing_not_later",
        "already_sent",
        "nothing_to_withdraw",
        "nothing_left_behind",
    ];

    fn code(&self) -> &'static str {
        match self {
            Self::NotRequested => "not_requested",
            Self::StaleRun => "stale_run",
            Self::PlacementDiffers => "placement_differs",
            Self::DirectivePending => "directive_pending",
            Self::NothingToIssue => "nothing_to_issue",
            Self::NotPending => "not_pending",
            Self::NoDrift => "no_drift",
            Self::NotSent => "not_sent",
            Self::DeadlineNotPassed => "deadline_not_passed",
            Self::OutcomeNotUnknown => "outcome_not_unknown",
            Self::NotMaterialised => "not_materialised",
            Self::BaseReferenced => "base_referenced",
            Self::NoPreviousBase => "no_previous_base",
            Self::PreviousBaseHeld => "previous_base_held",
            Self::NothingLost => "nothing_lost",
            Self::ListingNotLater => "listing_not_later",
            Self::AlreadySent => "already_sent",
            Self::NothingToWithdraw => "nothing_to_withdraw",
            Self::NothingLeftBehind => "nothing_left_behind",
        }
    }
}
