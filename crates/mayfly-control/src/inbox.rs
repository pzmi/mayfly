//! The observation inbox (policy P8, plan §3.2, `doc/event-store.md` §3.3): every observation
//! of one data plane becomes the units of work it maps to, each consuming an
//! [`InboxKey`] `{dp-<host>, <epoch>/<observation id>}`. An observation counts as handled only once
//! [`Inbox::record`] returned `Ok`, never before its record commits (I12; pinned by
//! `tests/store/inbox.rs::should_ack_only_after_the_record_commits_when_the_store_fails`). The link
//! carries no ack and sends nothing twice, so whoever took the observation off it gives the same one
//! again until then (CP-20); below, "acked" means let go of, and a "redelivery" is that second try.
//!
//! - **Idempotent by inbox key**, `<epoch>/<observation id>`: a data plane restarted under a
//!   new epoch may reuse an id, which is a new observation (pinned by
//!   `should_record_the_fact_when_an_observation_id_recurs_under_a_new_epoch`). A unit's command
//!   id is derived from the host, the epoch, the observation and the target, so a redelivery is answered by the first delivery's receipt, and a unit
//!   that lost its reply settles as it did; a key consumed by another unit is
//!   [`SaveError::DuplicateMessage`], read as already recorded (pinned by
//!   `should_record_once_when_an_observation_is_delivered_twice`).
//! - **A refusal never consumes the key** (ADR 0041 rule 6, JC-34): the store writes a refusal
//!   receipt without the key, the inbox reads the refusal as handled (the frame is acked), and a
//!   redelivery after the attempt moved is decided afresh rather than dropped (pinned by
//!   `should_decide_a_redelivery_afresh_when_its_refusal_consumed_no_key`).
//! - **Stale observations are recorded as ignored by the attempt itself**
//!   (`StaleObservationIgnored`): an older generation or epoch, or an answer to a directive that
//!   is no longer pending (pinned by
//!   `should_record_a_stale_answer_as_ignored_when_its_epoch_is_older`).
//! - **Answers** with an attempt go to that attempt as a [`Fact`]; `RunnerExited` and
//!   `VmObservedStopped` name only the VM and are routed by its exact `OwnedVmName` among the
//!   host's attempts (a name no attempt records is not routed: recovery reports it).
//! - **A complete inventory** becomes, per attempt the host leases ([`host_attempts`]), the facts
//!   [`inventory_facts`] reads from it (`VmPresent`, then `VmObservedStopped` for a VM stopped
//!   not by us; or `VmAbsent`), each its own unit keyed `<observation id>/<attempt>/<n>`. An
//!   attempt or a placement this build cannot read or decide costs only itself: the others are
//!   recorded, and the first such error is returned at the end (pinned by
//!   `should_record_the_other_attempts_when_one_of_a_listing_cannot_be_read` and, for an exit,
//!   `should_route_an_exit_when_another_attempt_cannot_be_read`); an
//!   incomplete one records nothing and is never read as an absence (I25). A listed VM whose
//!   instance id could not be read says nothing about that attempt.
//! - **A capacity report** of a session other than this run's is acked and dropped: every session
//!   opens with its own report, and a data plane numbers them from 1 again (CP-19; pinned by
//!   `should_follow_the_open_sessions_reports_when_a_restarted_data_plane_counts_from_one_again`).
//!   One of this run's becomes the `Host`'s `RecordCapacityReport`, with every dimension the
//!   report lists as unknown delivering nothing (ADR 0052's correction, DEC-04F): the share of
//!   memory or disk, the VM slots or the macOS-guest slots is zero, because admission reads
//!   totals, foreign and base use, never `free` (pinned by
//!   `should_admit_nothing_in_a_dimension_when_the_report_lists_it_unknown`). A dimension whose
//!   reasons show pressure delivers nothing either (CP-16, [`pressed`]): the data plane refuses
//!   every VM that needs it, whatever is free, so a VM placed there would only be cloned, refused
//!   and deleted (pinned by
//!   `should_admit_nothing_until_a_report_without_pressure_when_the_host_is_under_it`).
//!
//! - **What a placement stands on can be gone** (`record_losses`): a complete listing with the
//!   image store's beside it that lacks a materialised base, or a pulled image, records
//!   `BaseLost`, from a later run than the one that made it, or once an asked listing confirms
//!   it, and only after a trusted recovery pass, never in safe mode.
//! - **Answers to placement directives** (CP-07) go to the placement stream: `ImagePulled` and
//!   `ImageMaterialised` by their host and digest, `ImageEvicted`, a refusal and an unknown
//!   outcome by the directive, found in the [`PlacementIndex`] the placement manager keeps; an
//!   answer whose placement is not known is not routed (`unknown_placement`), and the
//!   manager's timeout makes its outcome `Unknown`, never a success. A refusal is read by
//!   [`placement_refusal`]: one that says nothing began and nothing is wrong with the image is a
//!   decline, and the placement waits (CP-26). A complete inventory also
//!   resolves a placement directive of `Unknown` outcome, from what the data plane observed
//!   and never by a new directive (P7) or an asserted outcome (ADR 0025):
//!   - only a listing that was taken once the effect was over: one of a later run epoch than the
//!     session that sent the directive (`Pending::sent_epoch`), or the answer to an ask that already
//!     knew the outcome to be unknown ([`crate::inventories`], CP-26). Observations carry no order on the
//!     link (plan §3.2), and what a listing shows can be removed after it was taken, so any other may
//!     predate the effect, even show what an earlier directive made before it was removed;
//!   - only one with the image store's part (protocol 1.5) that does not name the image or the base as
//!     still open (protocol 1.9): a directive in the queue, or a process that outlived its run;
//!   - it is done (`RecordPulled`, `RecordMaterialised` with the base's measured disk, `RecordEvicted`)
//!     when the image is listed (pulled and verified against its digest), when the base is listed
//!     (`Ready` and passing the clone proof, ADR 0087, matched by name and image digest), or when no VM
//!     has the evicted base's name;
//!   - it did nothing (`RecordNotApplied`) when the image is not listed, when no VM has the name of the
//!     base to build, or when the evicted base is still `Ready`;
//!   - a VM under the base's name that is neither `Ready` nor open was left behind (`RecordLeftBehind`),
//!     also after an eviction the host refused. The host names a base it can still prove as open until it
//!     settled it, so what is left behind is quarantined.
//!
//!   Pinned by `tests/store/placement.rs::should_resolve_an_unknown_materialisation_only_when_its_base_is_absent`,
//!   `should_resolve_an_unknown_pull_from_the_listing_when_its_image_is_listed`,
//!   `should_resolve_an_unknown_pull_as_not_applied_when_a_listing_omits_its_image`,
//!   `should_resolve_an_unknown_materialisation_when_the_listing_shows_its_base_ready`,
//!   `should_fail_the_placement_when_the_listed_base_is_quarantined`,
//!   `should_resolve_nothing_when_the_listed_base_is_still_to_be_settled`,
//!   `should_resolve_nothing_when_the_listing_is_of_the_sends_own_epoch` and
//!   `should_resolve_nothing_from_a_listing_when_the_directive_is_in_flight`, and by
//!   `tests/store/placement/settled.rs`. A process that an earlier version started holds no lock and is
//!   named by no listing: "did nothing" can then be wrong, which costs one more directive.
//!
//! Host facts are not routed here (`Recorded::not_routed`): their aggregates' inboxes are later
//! tasks'. The report's own non-VM use (`ReportedCapacity::base`) is not separable from
//! the protocol's `used` and is recorded as zero: what does not fit is refused
//! `insufficient_resources` by the data plane's ledger (ADR 0024), which holds the host (CP-03);
//! CP-04B adds the field and a conservative interim.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use mayfly_control_domain::attempt::{
    Attempt, AttemptCommand, AttemptState, DiagnosticsLoss, Fact, GuestFacts, GuestOs,
    GuestRejection, Observation as AttemptObservation, Phase, RefusalReason,
    verification_unanswered,
};
use mayfly_control_domain::capacity::{Dimension, ReportedCapacity};
use mayfly_control_domain::host::{Host, HostCommand};
use mayfly_control_domain::image::{RunnerVersion, base_name};
use mayfly_control_domain::operations::hostrun::HostRun;
use mayfly_control_domain::placement::{
    ImagePlacement, LossEvidence, PendingOutcome, PlacementCommand, PlacementDirective,
    PlacementPhase, PlacementState, WaitReason, placement_instance,
};
use mayfly_control_domain::{Actor, Aggregate, Command};
use mayfly_domain::{
    AttemptId, CommandId, DirectiveId, Epoch, Generation, HostId, ImageDigest, ObservationId,
    OwnedVmName,
};
use mayfly_protocol::{
    BaseName, CapacityConstraint, CapacityReport, ImageStoreListing, Observation, ObservationKind,
    OpenEffect, OpenTarget, ResourceDimension, VmObservation,
};

use crate::ids::derive;
use crate::inventories::Inventories;
use crate::journal::{InboxKey, InboxSource, Journal, JournalValueError, MessageId, StreamId};
use crate::placement::PlacementIndex;
use crate::store::{
    AggregateStore, Clock, Outcome, Rng, SaveError, SaveRequest, StoreNotifier, stream_of,
};

/// The inbox's name: the actor of its commands.
pub const INBOX: &str = "observation_inbox";

const ID_DOMAIN: &[u8] = b"mayfly-observation-inbox-v1\n";

/// The inbox source of `host`'s data plane: `dp-` and 32 hex digits derived from the host id, a
/// valid source label whatever characters the host id holds.
///
/// # Errors
/// Never in practice: the label is always `[a-z0-9-]`.
pub fn inbox_source(host: &HostId) -> Result<InboxSource, JournalValueError> {
    let label = format!(
        "dp-{:032x}",
        derive(ID_DOMAIN, &[b"source", host.as_str().as_bytes()])
    );
    InboxSource::new(&label)
}

/// What one observation was recorded as. Every count is of units decided now or answered by a
/// receipt; the frame is acked whatever the counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Recorded {
    /// Units accepted (or answered by their acceptance's receipt).
    pub accepted: u32,
    /// Units refused by their aggregate (handled; the key stays unconsumed).
    pub refused: u32,
    /// Units whose key a committed unit had consumed already.
    pub duplicate: u32,
    /// The observation's kind is not routed here, by its `snake_case` name.
    pub not_routed: Option<&'static str>,
}

/// An observation, or a part of it, that is not recorded. Pinned by
/// `tests/store/inbox.rs::should_record_the_other_attempts_when_one_of_a_listing_cannot_be_read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotRecorded {
    /// Why; of a listing's parts, the first one's.
    pub error: SaveError,
    /// The streams it could not be recorded on, every one of a listing's: what an operator is to
    /// look at. Empty when the error is no stream's.
    pub streams: Vec<StreamId>,
}

impl NotRecorded {
    /// `error`, met on `instance`'s stream.
    fn on<A: Aggregate>(instance: &str, error: SaveError) -> Self {
        Self {
            error,
            streams: stream_of::<A>(instance).into_iter().collect(),
        }
    }
}

impl From<SaveError> for NotRecorded {
    fn from(error: SaveError) -> Self {
        Self {
            error,
            streams: Vec::new(),
        }
    }
}

impl std::fmt::Display for NotRecorded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for NotRecorded {}

impl Recorded {
    fn add<R>(&mut self, saved: Result<Outcome<R>, NotRecorded>) -> Result<(), NotRecorded> {
        match saved {
            Ok(Outcome::Accepted { .. }) => self.accepted += 1,
            Ok(Outcome::Refused { .. }) => self.refused += 1,
            Err(e) if matches!(e.error, SaveError::DuplicateMessage(_)) => self.duplicate += 1,
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

/// The inbox of one host's data plane, deciding under the run's epoch.
pub struct Inbox<'s, J, C, R, N> {
    store: &'s AggregateStore<J, C, R, N>,
    host: HostId,
    run_epoch: Epoch,
    names: Mutex<BTreeMap<OwnedVmName, AttemptId>>,
    placements: PlacementIndex,
    inventories: Option<&'s Inventories>,
}

impl<J, C, R, N> std::fmt::Debug for Inbox<'_, J, C, R, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inbox")
            .field("host", &self.host)
            .field("run_epoch", &self.run_epoch)
            .finish_non_exhaustive()
    }
}

impl<'s, J: Journal, C: Clock, R: Rng, N: StoreNotifier> Inbox<'s, J, C, R, N> {
    /// The inbox of `host`'s data plane over `store`, issuing under `run_epoch`.
    pub fn new(store: &'s AggregateStore<J, C, R, N>, host: HostId, run_epoch: Epoch) -> Self {
        Self {
            store,
            host,
            run_epoch,
            names: Mutex::new(BTreeMap::new()),
            placements: PlacementIndex::default(),
            inventories: None,
        }
    }

    /// Routes answers to placement directives through `index`, the placement manager's
    /// (CP-07); without it every such answer is not routed.
    #[must_use]
    pub fn with_placements(mut self, index: PlacementIndex) -> Self {
        self.placements = index;
        self
    }

    /// The asks a listing may answer: without them a loss is recorded only from a listing of a
    /// later run than the one that made what it lacks.
    #[must_use]
    pub const fn with_inventories(mut self, inventories: &'s Inventories) -> Self {
        self.inventories = Some(inventories);
        self
    }

    /// Records `observation` (see the module docs). `Ok` is the caller's licence to ack it.
    ///
    /// # Errors
    /// [`NotRecorded`], never for a duplicate. An error that may pass ([`SaveError::may_pass`]) ends
    /// the try at once, and what is not recorded yet is recorded when the same observation is given
    /// again; any other is returned once all the rest of a listing is recorded. Nothing on the link
    /// sends it again, so the caller must keep it and try again (`mayfly-composition`'s
    /// `observe::record`, CP-20).
    pub async fn record(&self, observation: &Observation) -> Result<Recorded, NotRecorded> {
        let mut recorded = Recorded::default();
        let id = observation.observation_id;
        let epoch = observation.epoch;
        match &observation.kind {
            ObservationKind::CapacityReported(_) if epoch != self.run_epoch => {
                recorded.not_routed = Some("capacity_report_of_another_session");
            }
            ObservationKind::CapacityReported(report) => {
                let body = HostCommand::RecordCapacityReport {
                    report_id: report.report_id,
                    capacity: reported_capacity(report),
                };
                let saved = self
                    .save::<Host>(self.host.as_str(), &[], epoch, id, None, body)
                    .await;
                recorded.add(saved)?;
            }
            ObservationKind::Inventory {
                vms,
                image_store,
                open,
                ..
            } => {
                let mut spoiled = Spoiled::default();
                let read = read_attempts(self.store, &self.host).await?;
                for (attempt, state) in read {
                    let state =
                        state.map_err(|e| NotRecorded::on::<Attempt>(&attempt.to_string(), e));
                    let Some(state) = spoiled.keep(state)? else {
                        continue;
                    };
                    let Some(generation) = state.identity.as_ref().map(|i| i.generation) else {
                        continue;
                    };
                    for (n, fact) in (0_u8..).zip(inventory_facts(&state, vms)) {
                        let target = [&attempt.as_u128().to_be_bytes()[..], &[n]].concat();
                        let message = format!("{attempt}/{n}");
                        let body = self.observed(id, observation.epoch, generation, fact);
                        let saved = self
                            .save::<Attempt>(
                                &attempt.to_string(),
                                &target,
                                epoch,
                                id,
                                Some(&message),
                                body,
                            )
                            .await;
                        if spoiled.keep(recorded.add(saved))?.is_none() {
                            break;
                        }
                    }
                }
                let resolved = self.resolve_placements(
                    observation,
                    vms,
                    image_store.as_ref(),
                    open,
                    &mut recorded,
                );
                spoiled.keep(resolved.await)?;
                let given_up =
                    self.give_up_bases(observation, vms, image_store.as_ref(), open, &mut recorded);
                spoiled.keep(given_up.await)?;
                // after what was recorded as sent is resolved: a loss is never recorded over it
                let lost =
                    self.record_losses(observation, vms, image_store.as_ref(), open, &mut recorded);
                spoiled.keep(lost.await)?;
                spoiled.answer()?;
            }
            ObservationKind::ImagePulled { digest }
            | ObservationKind::ImageMaterialised { digest, .. } => {
                let instance = placement_instance(&self.host, digest);
                self.placement_answer(observation, Some(instance), &mut recorded)
                    .await?;
            }
            ObservationKind::ImageEvicted { .. } => {
                self.placement_answer(observation, None, &mut recorded)
                    .await?;
            }
            ObservationKind::RunnerExited { vm_name, .. }
            | ObservationKind::VmObservedStopped { vm_name } => {
                let Some(fact) = fact_of(observation) else {
                    recorded.not_routed = Some("unmapped");
                    return Ok(recorded);
                };
                let Some(attempt) = self.attempt_named(vm_name).await? else {
                    recorded.not_routed = Some("unknown_vm");
                    return Ok(recorded);
                };
                let body = self.observed(id, observation.epoch, vm_name.generation(), fact);
                let saved = self
                    .save::<Attempt>(&attempt.to_string(), &[], epoch, id, None, body)
                    .await;
                recorded.add(saved)?;
            }
            _ => match (
                observation.answers.and_then(|a| a.attempt),
                fact_of(observation),
            ) {
                (Some(attempt), Some(fact)) => {
                    let body = self.observed(id, observation.epoch, attempt.generation, fact);
                    let saved = self
                        .save::<Attempt>(
                            &attempt.attempt_id.to_string(),
                            &[],
                            epoch,
                            id,
                            None,
                            body,
                        )
                        .await;
                    recorded.add(saved)?;
                }
                _ if observation.answers.is_some_and(|a| {
                    a.attempt.is_none() && self.placements.get(a.directive_id).is_some()
                }) =>
                {
                    self.placement_answer(observation, None, &mut recorded)
                        .await?;
                }
                _ => recorded.not_routed = Some(kind_name(&observation.kind)),
            },
        }
        Ok(recorded)
    }

    /// Records an answer to a placement directive on its placement stream: `instance` when the
    /// observation names its host and digest, else the one the index knows for the directive.
    async fn placement_answer(
        &self,
        observation: &Observation,
        instance: Option<String>,
        recorded: &mut Recorded,
    ) -> Result<(), NotRecorded> {
        let Some(directive_id) = observation.answers.map(|a| a.directive_id) else {
            recorded.not_routed = Some(kind_name(&observation.kind));
            return Ok(());
        };
        let Some(instance) =
            instance.or_else(|| self.placements.get(directive_id).map(|p| p.instance))
        else {
            recorded.not_routed = Some("unknown_placement");
            return Ok(());
        };
        let body = match &observation.kind {
            ObservationKind::ImagePulled { .. } => PlacementCommand::RecordPulled { directive_id },
            ObservationKind::ImageMaterialised { disk_bytes, .. } => {
                PlacementCommand::RecordMaterialised {
                    directive_id,
                    disk_bytes: *disk_bytes,
                }
            }
            ObservationKind::ImageEvicted { .. } => {
                PlacementCommand::RecordEvicted { directive_id }
            }
            ObservationKind::OutcomeUnknown { .. } => {
                PlacementCommand::RecordOutcomeUnknown { directive_id }
            }
            ObservationKind::DirectiveRefused { reason } => match placement_refusal(*reason) {
                PlacementRefusal::Declined(reason, dimension) => PlacementCommand::RecordDeclined {
                    directive_id,
                    reason,
                    dimension,
                },
                PlacementRefusal::Refused(reason) => PlacementCommand::RecordRefused {
                    directive_id,
                    reason,
                },
            },
            _ => {
                recorded.not_routed = Some(kind_name(&observation.kind));
                return Ok(());
            }
        };
        let saved = self
            .save::<ImagePlacement>(
                &instance,
                &directive_id.as_u128().to_be_bytes(),
                observation.epoch,
                observation.observation_id,
                None,
                body,
            )
            .await;
        if matches!(saved, Ok(Outcome::Accepted { .. })) {
            // one whose outcome is unknown stays pending: a listing settles it
            if !matches!(observation.kind, ObservationKind::OutcomeUnknown { .. }) {
                self.placements.remove(directive_id);
            }
            self.warn_when_a_wait_begins(&instance).await;
        }
        recorded.add(saved)
    }

    /// One WARNING when a placement begins to wait for its host, none for the declines after it.
    async fn warn_when_a_wait_begins(&self, instance: &str) {
        let state = self.store.load::<ImagePlacement>(instance).await;
        if let Some(waiting) = state
            .ok()
            .and_then(|s| s.waiting)
            .filter(|w| w.declines == 1)
        {
            tracing::warn!(
                placement = instance,
                reason = waiting.reason.code(),
                dimension = waiting.dimension.map(Dimension::code),
                "image_placement_waiting"
            );
        }
    }

    /// Records that a base whose eviction the host refused can never go: `image_store`, a complete
    /// listing, shows its VM and neither shows it `Ready` nor names it as open: it is quarantined. Nobody
    /// can prove a base again once it is so, and any listing says it; the placement counts it no more, or it would hold up the eviction of
    /// the other base and every refresh for ever. Nothing is deleted. Pinned by
    /// `tests/store/placement/settled.rs::should_give_up_a_previous_base_when_its_refused_eviction_can_never_go`
    /// and `should_keep_a_base_when_its_eviction_was_refused_for_another_reason`.
    async fn give_up_bases(
        &self,
        observation: &Observation,
        vms: &[VmObservation],
        image_store: Option<&ImageStoreListing>,
        still_open: &[OpenEffect],
        recorded: &mut Recorded,
    ) -> Result<(), NotRecorded> {
        let Some(listing) = image_store else {
            return Ok(());
        };
        let mut spoiled = Spoiled::default();
        for placement in self.placements.standing_on(&self.host) {
            let instance = placement.instance.as_str();
            let state = self.store.load::<ImagePlacement>(instance).await;
            let state = state.map_err(|e| NotRecorded::on::<ImagePlacement>(instance, e));
            let Some(state) = spoiled.keep(state)? else {
                continue;
            };
            let Some(version) = state.eviction_refused.filter(|_| state.pending.is_none()) else {
                continue;
            };
            let base = Named::of(&placement.digest, version, vms, listing);
            if base != Named::NotReady
                || is_open(base_target(&placement.digest, version).as_ref(), still_open)
            {
                continue;
            }
            let message = format!("placement-left/{instance}");
            let saved = self
                .save::<ImagePlacement>(
                    instance,
                    &[b"left/", instance.as_bytes()].concat(),
                    observation.epoch,
                    observation.observation_id,
                    Some(&message),
                    PlacementCommand::RecordLeftBehind { directive_id: None },
                )
                .await;
            if matches!(saved, Ok(Outcome::Accepted { .. })) {
                warn_left_behind(instance, &placement.digest, version);
            }
            spoiled.keep(recorded.add(saved))?;
        }
        spoiled.answer()
    }

    /// A complete inventory, with the image store's listing beside it when the session carries
    /// one, resolves this host's placement directives of `Unknown` outcome (see the module docs).
    async fn resolve_placements(
        &self,
        observation: &Observation,
        vms: &[VmObservation],
        image_store: Option<&ImageStoreListing>,
        still_open: &[OpenEffect],
        recorded: &mut Recorded,
    ) -> Result<(), NotRecorded> {
        let mut spoiled = Spoiled::default();
        for (directive_id, pending) in self.placements.on_host(&self.host) {
            let state = self.store.load::<ImagePlacement>(&pending.instance).await;
            let state = state.map_err(|e| NotRecorded::on::<ImagePlacement>(&pending.instance, e));
            let Some(state) = spoiled.keep(state)? else {
                continue;
            };
            let Some(open) = state
                .pending
                .filter(|p| p.directive_id == directive_id)
                .filter(|p| resolvable(p.outcome))
            else {
                continue;
            };
            let later_run = open.sent_epoch.is_some_and(|sent| observation.epoch > sent);
            let asked_since = self
                .inventories
                .is_some_and(|i| i.settles(observation, directive_id));
            if !later_run && !asked_since {
                continue;
            }
            let Some(listing) = image_store else {
                continue;
            };
            let Some(body) = resolution(
                directive_id,
                open.directive,
                &pending.digest,
                Listed {
                    vms,
                    image_store: listing,
                    open: still_open,
                },
            ) else {
                continue;
            };
            let left = match (&body, open.directive) {
                (
                    PlacementCommand::RecordLeftBehind { .. },
                    PlacementDirective::MaterialiseImage { runner_version }
                    | PlacementDirective::EvictImage { runner_version },
                ) => Some(runner_version),
                _ => None,
            };
            let message = format!("placement/{directive_id}");
            let saved = self
                .save::<ImagePlacement>(
                    &pending.instance,
                    &directive_id.as_u128().to_be_bytes(),
                    observation.epoch,
                    observation.observation_id,
                    Some(&message),
                    body,
                )
                .await;
            if matches!(saved, Ok(Outcome::Accepted { .. })) {
                self.placements.remove(directive_id);
                if let Some(version) = left {
                    warn_left_behind(&pending.instance, &pending.digest, version);
                }
            }
            spoiled.keep(recorded.add(saved))?;
        }
        spoiled.answer()
    }

    /// Records `BaseLost` for each placement of this host that `image_store`, a complete
    /// listing, shows standing on nothing (`formal/image_store.qnt`, `recordBaseLost`): from a
    /// listing of a later run than the one that made it, or, mid-run, from one asked for after
    /// it was first seen missing. Observations are unordered (plan §3.2), so the first such
    /// listing only asks. One that names what the placement stands on as still open says nothing of it:
    /// a later one does (`should_record_no_loss_when_the_listing_names_the_base_as_open`). Pinned by
    /// `tests/store/placement/restart/lost.rs::should_pull_again_when_a_later_runs_listing_lacks_the_base`
    /// and `should_record_a_base_lost_when_an_asked_listing_confirms_it`.
    async fn record_losses(
        &self,
        observation: &Observation,
        vms: &[VmObservation],
        image_store: Option<&ImageStoreListing>,
        still_open: &[OpenEffect],
        recorded: &mut Recorded,
    ) -> Result<(), NotRecorded> {
        let Some(listing) = image_store else {
            return Ok(());
        };
        if !self.placements.may_record_losses() {
            return Ok(());
        }
        let mut spoiled = Spoiled::default();
        for placement in self.placements.standing_on(&self.host) {
            let instance = placement.instance.as_str();
            let state = self.store.load::<ImagePlacement>(instance).await;
            let state = state.map_err(|e| NotRecorded::on::<ImagePlacement>(instance, e));
            let Some(state) = spoiled.keep(state)? else {
                continue;
            };
            if stands_on_open(&state, &placement.digest, still_open) {
                continue;
            }
            if !lacks(&state, &placement.digest, vms, listing) {
                self.placements.clear(instance);
                continue;
            }
            // safe mode entered since the recovery records no loss either
            let host = self.host.as_str();
            let run = self.store.load::<HostRun>(host).await;
            let run = run.map_err(|e| NotRecorded::on::<HostRun>(host, e));
            let Some(run) = spoiled.keep(run)? else {
                continue;
            };
            if run.safe_mode.is_some() {
                continue;
            }
            let later = state.made_epoch.is_none_or(|made| observation.epoch > made);
            let evidence = if later {
                LossEvidence::LaterRun
            } else if state.phase != PlacementPhase::Materialised {
                // an image is lost only to a later run's listing
                continue;
            } else {
                let now = self.store.clock().now();
                let made = self.inventories.map_or(0, Inventories::made);
                let noted = self.placements.suspect(instance, &state, now, made);
                match self.inventories.and_then(|i| i.answered(observation)) {
                    Some(asked) if asked > noted => LossEvidence::Confirmed,
                    Some(_) => {
                        self.placements.want_listing();
                        continue;
                    }
                    None => continue,
                }
            };
            let message = format!("placement-lost/{instance}");
            let saved = self
                .save::<ImagePlacement>(
                    instance,
                    instance.as_bytes(),
                    observation.epoch,
                    observation.observation_id,
                    Some(&message),
                    PlacementCommand::RecordBaseLost { evidence },
                )
                .await;
            if matches!(saved, Ok(Outcome::Accepted { .. })) {
                tracing::warn!(placement = instance, "image_base_lost");
                self.placements.lost(instance);
            }
            spoiled.keep(recorded.add(saved))?;
        }
        spoiled.answer()
    }

    fn observed(
        &self,
        observation_id: ObservationId,
        epoch: Epoch,
        generation: Generation,
        fact: Fact,
    ) -> AttemptCommand {
        AttemptCommand::RecordObservation(AttemptObservation {
            observation_id,
            epoch,
            generation,
            fact,
        })
    }

    /// Saves `body` on `instance`, keyed `<epoch>/<observation id>` (and `/<message>` within it),
    /// its command id derived from the host, the epoch, the observation and `target`: a data
    /// plane restarted under a new epoch may number its observations afresh, so an id is unique
    /// only within its epoch.
    async fn save<A: Aggregate>(
        &self,
        instance: &str,
        target: &[u8],
        epoch: Epoch,
        observation_id: ObservationId,
        message: Option<&str>,
        body: A::Body,
    ) -> Result<Outcome<A::Rejection>, NotRecorded>
    where
        A::Body: Clone,
    {
        let base = format!("{}/{observation_id}", epoch.get());
        let key_text = message.map_or(base.clone(), |m| format!("{base}/{m}"));
        let key = InboxKey {
            source: inbox_source(&self.host).map_err(SaveError::InvalidName)?,
            message_id: MessageId::new(&key_text).map_err(SaveError::InvalidName)?,
        };
        let command_id = CommandId::from_u128(derive(
            ID_DOMAIN,
            &[
                b"unit",
                self.host.as_str().as_bytes(),
                &epoch.get().to_be_bytes(),
                &observation_id.as_u128().to_be_bytes(),
                target,
            ],
        ));
        let command = Command::new(
            command_id,
            self.store.clock().now(),
            self.run_epoch,
            Actor::Automation { policy: INBOX },
            body,
        );
        self.store
            .execute::<A>(SaveRequest::new(instance, command).with_inbox(key))
            .await
            .map_err(|e| NotRecorded::on::<A>(instance, e))
    }

    /// The attempt of this host whose VM is exactly `name`, refreshing the index on a miss. An
    /// attempt that cannot be read is an error only when no other has the name.
    async fn attempt_named(&self, name: &OwnedVmName) -> Result<Option<AttemptId>, NotRecorded> {
        if let Some(found) = self.lock().get(name) {
            return Ok(Some(*found));
        }
        let mut spoiled = Spoiled::default();
        let mut fresh = BTreeMap::new();
        for (id, state) in read_attempts(self.store, &self.host).await? {
            let state = state.map_err(|e| NotRecorded::on::<Attempt>(&id.to_string(), e));
            if let Some(identity) = spoiled.keep(state)?.and_then(|state| state.identity) {
                fresh.insert(identity.vm_name, id);
            }
        }
        let found = fresh.get(name).copied();
        *self.lock() = fresh;
        if found.is_none() {
            spoiled.answer()?;
        }
        Ok(found)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<OwnedVmName, AttemptId>> {
        self.names.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The parts of a listing that no later try can record. The others go on without them.
#[derive(Debug, Default)]
struct Spoiled(Option<NotRecorded>);

impl Spoiled {
    /// `part`, or `None` when it is spoiled for good.
    ///
    /// # Errors
    /// An error that may pass: the whole observation is to be tried again.
    fn keep<T>(&mut self, part: Result<T, NotRecorded>) -> Result<Option<T>, NotRecorded> {
        match part {
            Ok(part) => Ok(Some(part)),
            Err(part) if part.error.may_pass() => Err(part),
            Err(part) => {
                match &mut self.0 {
                    Some(first) => first.streams.extend(part.streams),
                    none => *none = Some(part),
                }
                Ok(None)
            }
        }
    }

    /// The first error with the streams of them all, if any.
    fn answer(self) -> Result<(), NotRecorded> {
        self.0.map_or(Ok(()), Err)
    }
}

/// The attempts that may have a VM on `host`, with their states: the `Host`'s leases, one fold
/// of the host's stream and one of each leased attempt's, so the read is bounded by the host's
/// slots and never folds another host's or a released attempt's stream. A lease is released only
/// on the attempt's observed deletion or loss, or when nothing was ever started
/// (`ReleaseEvidence`); a quarantined lease is kept (I28). An attempt with no lease left has no VM
/// to read in a listing: a VM still listed under its name is an unrecorded `mf-*` name, reported
/// (I04).
///
/// # Errors
/// [`SaveError`] when a stream cannot be read or folded: a start-up must know them all.
pub async fn host_attempts<J: Journal, C: Clock, R: Rng, N: StoreNotifier>(
    store: &AggregateStore<J, C, R, N>,
    host: &HostId,
) -> Result<Vec<(AttemptId, AttemptState)>, SaveError> {
    let read = read_attempts(store, host).await?;
    read.into_iter()
        .map(|(attempt, state)| state.map(|state| (attempt, state)))
        .collect()
}

/// [`host_attempts`], each read by itself: one that cannot be read or folded is its own error.
///
/// # Errors
/// [`SaveError`] when the host's stream cannot be read or folded.
async fn read_attempts<J: Journal, C: Clock, R: Rng, N: StoreNotifier>(
    store: &AggregateStore<J, C, R, N>,
    host: &HostId,
) -> Result<Vec<(AttemptId, Result<AttemptState, SaveError>)>, SaveError> {
    let leased = store.load::<Host>(host.as_str()).await?.leases;
    let mut found = Vec::with_capacity(leased.len());
    for attempt in leased.keys() {
        let state = store.load::<Attempt>(&attempt.to_string()).await;
        let elsewhere = state
            .as_ref()
            .is_ok_and(|s| s.identity.as_ref().is_none_or(|i| i.host_id != *host));
        if !elsewhere {
            found.push((*attempt, state));
        }
    }
    Ok(found)
}

/// What a complete listing says of `state`'s VM, in order: `VmPresent` when it lists the exact
/// name with a readable instance id (resolving an `Unknown` effect, U1), then
/// `VmObservedStopped` when the listing shows stopped a VM the attempt records running with no
/// directive pending (stopped not by us: a serving attempt retires), or the VM of a verification
/// nobody answered, its stop recorded before or not (CP-17; the listing overlaps no start: the data
/// plane discards one that does); `VmAbsent` when it does
/// not list the name; nothing for an attempt with no VM name or a closed stream, or a listed VM
/// whose instance id is unread. Each fact is its own unit, keyed `<observation>/<attempt>/<n>`.
#[must_use]
pub fn inventory_facts(state: &AttemptState, vms: &[VmObservation]) -> Vec<Fact> {
    let Some(identity) = state.identity.as_ref() else {
        return Vec::new();
    };
    if matches!(state.phase, Phase::Closed | Phase::NotStarted) {
        return Vec::new();
    }
    let name = identity.vm_name.to_string();
    match vms.iter().find(|vm| vm.name == name) {
        Some(vm) => match &vm.instance_id {
            None => Vec::new(),
            Some(instance_id) => {
                let mut facts = vec![Fact::VmPresent {
                    instance_id: instance_id.clone(),
                    running: vm.running,
                }];
                if !vm.running
                    && ((state.vm_running && state.pending.is_none())
                        || verification_unanswered(state))
                    && state.instance_id.as_ref() == Some(instance_id)
                {
                    facts.push(Fact::VmObservedStopped);
                }
                facts
            }
        },
        None => vec![Fact::VmAbsent],
    }
}

/// The dimension in which `reason` is pressure in `report` (CP-16): one the data plane refuses
/// whatever its totals leave free. `None` for what admission counts already: foreign guests, the
/// operator's reserve, and the hypervisor's limit when the macOS guests in use reach the total,
/// which is the host being full (`Ledger::report` gives the same reason for both). Pinned by
/// `tests/store/inbox.rs::should_deliver_nothing_in_a_dimension_when_the_reasons_show_pressure_there`
/// and `should_keep_the_macos_slots_when_the_host_is_merely_full_of_macos_guests`.
const fn pressed(report: &CapacityReport, reason: CapacityConstraint) -> Option<ResourceDimension> {
    match reason {
        CapacityConstraint::MemoryPressure => Some(ResourceDimension::Memory),
        CapacityConstraint::DiskLowWater => Some(ResourceDimension::Disk),
        CapacityConstraint::HypervisorLimit
            if report.used.macos_guests < report.totals.macos_guests =>
        {
            Some(ResourceDimension::MacosGuests)
        }
        CapacityConstraint::HypervisorLimit
        | CapacityConstraint::ForeignGuests
        | CapacityConstraint::OperatorReserve => None,
    }
}

/// Whether `report` says that the hypervisor runs no other macOS guest although the totals leave
/// one: only a start it refused shows that (CP-18). The daemon logs a WARNING when it begins, since
/// nothing else says why macOS jobs wait. Pinned by
/// `tests/store/inbox.rs::should_tell_the_hypervisors_refusal_from_a_full_host_when_the_limit_is_reported`.
#[must_use]
pub fn hypervisor_refuses(report: &CapacityReport) -> bool {
    report
        .reasons
        .contains(&CapacityConstraint::HypervisorLimit)
        && pressed(report, CapacityConstraint::HypervisorLimit).is_some()
}

/// `report` as the `Host` records it: totals, foreign use, slots and macOS guests, with every
/// unknown dimension and every one under pressure delivering nothing (see the module docs).
#[must_use]
pub fn reported_capacity(report: &CapacityReport) -> ReportedCapacity {
    let mut capacity = ReportedCapacity {
        total: report.totals.resources,
        foreign: report.foreign.resources,
        base: mayfly_domain::Resources::new(0, 0),
        vm_slots: report.totals.vm_slots,
        foreign_vms: report.foreign.vm_slots,
        macos_guests: report.totals.macos_guests,
        foreign_macos_guests: report.foreign.macos_guests,
    };
    let unknown = report.unknown.iter().map(|u| u.dimension);
    let under_pressure = report.reasons.iter().filter_map(|r| pressed(report, *r));
    for dimension in unknown.chain(under_pressure) {
        match dimension {
            ResourceDimension::Memory => capacity.total.memory_bytes = 0,
            ResourceDimension::Disk => capacity.total.disk_bytes = 0,
            ResourceDimension::VmSlots => capacity.vm_slots = 0,
            ResourceDimension::MacosGuests => capacity.macos_guests = 0,
        }
    }
    capacity
}

/// The attempt's [`Fact`] for an answer or a VM fact; `None` for a kind that is not about one
/// attempt's VM, or an answer without its directive.
#[must_use]
pub fn fact_of(observation: &Observation) -> Option<Fact> {
    let directive = observation.answers.map(|a| a.directive_id);
    let answer = |make: fn(mayfly_domain::DirectiveId) -> Fact| directive.map(make);
    match &observation.kind {
        ObservationKind::VmCloned { instance_id } => directive.map(|directive_id| Fact::VmCloned {
            directive_id,
            instance_id: instance_id.clone(),
        }),
        ObservationKind::VmBooted => answer(|directive_id| Fact::VmBooted { directive_id }),
        ObservationKind::GuestVerified { facts } => {
            directive.map(|directive_id| Fact::GuestVerified {
                directive_id,
                facts: GuestFacts {
                    os: guest_os(facts.os),
                    uptime: facts.uptime,
                },
            })
        }
        ObservationKind::GuestRejected { reason } => {
            directive.map(|directive_id| Fact::GuestRejected {
                directive_id,
                reason: guest_rejection(*reason),
            })
        }
        ObservationKind::RunnerLaunched => {
            answer(|directive_id| Fact::RunnerLaunched { directive_id })
        }
        ObservationKind::RunnerLaunchUnknown => {
            answer(|directive_id| Fact::RunnerLaunchUnknown { directive_id })
        }
        ObservationKind::RunnerExited { code, .. } => Some(Fact::RunnerExited { code: *code }),
        ObservationKind::DiagnosticsExported { bytes, sha256 } => {
            directive.map(|directive_id| Fact::DiagnosticsExported {
                directive_id,
                bytes: *bytes,
                sha256: *sha256,
            })
        }
        ObservationKind::DiagnosticsLost { reason } => {
            directive.map(|directive_id| Fact::DiagnosticsLost {
                directive_id,
                reason: diagnostics_loss(*reason),
            })
        }
        ObservationKind::VmStopped => answer(|directive_id| Fact::VmStopped { directive_id }),
        ObservationKind::VmDeleted => answer(|directive_id| Fact::VmDeleted { directive_id }),
        ObservationKind::VmObservedStopped { .. } => Some(Fact::VmObservedStopped),
        ObservationKind::DirectiveRefused { reason } => {
            directive.map(|directive_id| Fact::DirectiveRefused {
                directive_id,
                reason: refusal(*reason),
            })
        }
        ObservationKind::OutcomeUnknown {
            not_begun: true, ..
        } => answer(|directive_id| Fact::NotBegun { directive_id }),
        ObservationKind::OutcomeUnknown {
            not_begun: false, ..
        } => answer(|directive_id| Fact::OutcomeUnknown { directive_id }),
        ObservationKind::Inventory { .. }
        | ObservationKind::InventoryIncomplete { .. }
        | ObservationKind::CapacityReported(..)
        | ObservationKind::HostFacts(..)
        | ObservationKind::HypervisorLimitHit
        | ObservationKind::ImagePulled { .. }
        | ObservationKind::ImageMaterialised { .. }
        | ObservationKind::ImageEvicted { .. } => None,
    }
}

const fn guest_os(os: mayfly_protocol::GuestOs) -> GuestOs {
    match os {
        mayfly_protocol::GuestOs::Macos => GuestOs::Macos,
        mayfly_protocol::GuestOs::Linux => GuestOs::Linux,
    }
}

const fn guest_rejection(reason: mayfly_protocol::GuestRejection) -> GuestRejection {
    match reason {
        mayfly_protocol::GuestRejection::ChallengeFailed => GuestRejection::ChallengeFailed,
        mayfly_protocol::GuestRejection::AgentMissing => GuestRejection::AgentMissing,
        mayfly_protocol::GuestRejection::FactsMismatch => GuestRejection::FactsMismatch,
    }
}

const fn diagnostics_loss(reason: mayfly_protocol::DiagnosticsLoss) -> DiagnosticsLoss {
    match reason {
        mayfly_protocol::DiagnosticsLoss::Refused => DiagnosticsLoss::Refused,
        mayfly_protocol::DiagnosticsLoss::GuestUnreachable => DiagnosticsLoss::GuestUnreachable,
        mayfly_protocol::DiagnosticsLoss::OverLimit => DiagnosticsLoss::OverLimit,
    }
}

/// The attempt's reading of a definite refusal. `capacity_unknown` is a definite no like
/// `insufficient_resources` (the reconciler holds the host until a newer report, CP-03);
/// and `protected_target` is a target that is not ours to touch, a proof mismatch. `target_absent`
/// (ADR 0066), `deadline_expired` (a stage that never started) and `launch_config_absent` (CP-23)
/// are the attempt's own reasons. `busy` answers an image's directive only. What follows from each reason
/// for an attempt is the table `tests/fixtures/refusals.txt` (CP-18); an image placement reads a
/// refusal by a rule of its own ([`placement_refusal`]), which has its column there. Pinned by
/// `tests/store/refusals.rs::should_do_what_the_table_says_when_each_reason_is_walked_through_the_code`.
#[must_use]
pub const fn refusal(reason: mayfly_protocol::RefusalReason) -> RefusalReason {
    match reason {
        mayfly_protocol::RefusalReason::InsufficientResources { .. }
        | mayfly_protocol::RefusalReason::CapacityUnknown { .. } => {
            RefusalReason::InsufficientResources
        }
        mayfly_protocol::RefusalReason::ProofMismatch
        | mayfly_protocol::RefusalReason::ProtectedTarget => RefusalReason::ProofMismatch,
        mayfly_protocol::RefusalReason::TargetAbsent => RefusalReason::TargetAbsent,
        mayfly_protocol::RefusalReason::SafeMode => RefusalReason::SafeMode,
        mayfly_protocol::RefusalReason::DeadlineExpired => RefusalReason::DeadlineExpired,
        mayfly_protocol::RefusalReason::LaunchConfigAbsent => RefusalReason::LaunchConfigAbsent,
        mayfly_protocol::RefusalReason::EffectFailed | mayfly_protocol::RefusalReason::Busy => {
            RefusalReason::EffectFailed
        }
    }
}

/// Whether `listing`, with the VMs beside it, lacks what the placement stands on: its base,
/// under whose name no VM is listed either, or, only pulled, its image. Never over a directive
/// recorded as sent.
fn lacks(
    state: &PlacementState,
    digest: &ImageDigest,
    vms: &[VmObservation],
    listing: &ImageStoreListing,
) -> bool {
    let sent = state
        .pending
        .is_some_and(|p| p.sent || p.outcome != PendingOutcome::InFlight);
    if sent {
        return false;
    }
    match state.phase {
        PlacementPhase::Pulled => !listing.images.contains(digest),
        PlacementPhase::Materialised => state.base.is_some_and(|version| {
            let name = base_name(digest, version);
            !vms.iter().any(|vm| vm.name == name)
                && !listing.bases.iter().any(|b| b.base_name.as_str() == name)
        }),
        PlacementPhase::Unrequested
        | PlacementPhase::Wanted
        | PlacementPhase::Pulling
        | PlacementPhase::Evicting
        | PlacementPhase::Evicted
        | PlacementPhase::Failed => false,
    }
}

/// Whether a pending placement directive's outcome may be resolved from a listing: only once it
/// is `Unknown` (I10, ADR 0025). An answer still in flight may yet come and is waited for
/// (`tests/store/placement.rs::should_resolve_nothing_from_a_listing_when_the_directive_is_in_flight`).
/// A directive an older run sent is made `Unknown` by the new run's recovery before its inventory
/// comes here (DP-08, the owner's decision B), so it is resolved from that run's first listing
/// (`tests/store/placement/restart.rs::should_resolve_a_pull_sent_before_the_restart_from_the_recovery_listing_when_its_image_is_listed`).
const fn resolvable(outcome: PendingOutcome) -> bool {
    matches!(outcome, PendingOutcome::Unknown { .. })
}

/// What one complete inventory shows: its VMs, the image store's listing beside it, and what was
/// still open when it began.
#[derive(Clone, Copy)]
struct Listed<'a> {
    vms: &'a [VmObservation],
    image_store: &'a ImageStoreListing,
    open: &'a [OpenEffect],
}

/// What a listing says of a base's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Named {
    /// A `Ready` base of this image, with its measured disk.
    Ready(Option<u64>),
    /// A VM that is no `Ready` base: quarantined, unless it is open.
    NotReady,
    Nothing,
}

impl Named {
    fn of(
        digest: &ImageDigest,
        version: RunnerVersion,
        vms: &[VmObservation],
        listing: &ImageStoreListing,
    ) -> Self {
        let name = base_name(digest, version);
        let mut bases = listing.bases.iter();
        match bases.find(|b| b.base_name.as_str() == name && b.digest == *digest) {
            Some(base) => Self::Ready(base.disk_bytes),
            None if vms.iter().any(|vm| vm.name == name) => Self::NotReady,
            None => Self::Nothing,
        }
    }
}

fn base_target(digest: &ImageDigest, version: RunnerVersion) -> Option<OpenTarget> {
    let name = BaseName::new(&base_name(digest, version)).ok()?;
    Some(OpenTarget::Base(name))
}

/// Whether something is still to be done to the image or the base the placement stands on.
fn stands_on_open(state: &PlacementState, digest: &ImageDigest, open: &[OpenEffect]) -> bool {
    let base = state.base.map(|version| base_target(digest, version));
    is_open(Some(&OpenTarget::Image(digest.clone())), open)
        || base.is_some_and(|base| is_open(base.as_ref(), open))
}

/// Whether something is still to be done to `target`, or it has no name to look for.
fn is_open(target: Option<&OpenTarget>, open: &[OpenEffect]) -> bool {
    target.is_none_or(|target| open.iter().any(|effect| effect.on == *target))
}

fn warn_left_behind(instance: &str, digest: &ImageDigest, version: RunnerVersion) {
    tracing::warn!(
        placement = instance,
        base = base_name(digest, version),
        "image_base_left_behind"
    );
}

/// What `listed` says became of `directive` of `digest`'s placement, as the command that records
/// it; `None` while it is still open. The caller gives it only a listing taken once the effect was
/// over or named in it as open: one of a later run, or the answer to an ask made since the outcome
/// became unknown. Then it says one of four things, whatever it shows, so that no placement stands still for
/// ever (`formal/placement.qnt`, `everyOutcomeIsAnswered`): done; not done; or, with a VM under the
/// base's name that is no `Ready` base, something left behind that mayfly cannot prove. Pinned by
/// `tests/store/placement.rs::should_resolve_an_unknown_pull_from_the_listing_when_its_image_is_listed`
/// and the table `tests/store/placement/settled.rs::should_settle_every_unknown_outcome_when_an_asked_listing_answers`.
fn resolution(
    directive_id: DirectiveId,
    directive: PlacementDirective,
    digest: &ImageDigest,
    listed: Listed<'_>,
) -> Option<PlacementCommand> {
    let Listed {
        vms,
        image_store,
        open,
    } = listed;
    let on = match directive {
        PlacementDirective::PullImage => Some(OpenTarget::Image(digest.clone())),
        PlacementDirective::MaterialiseImage { runner_version }
        | PlacementDirective::EvictImage { runner_version } => base_target(digest, runner_version),
    };
    // what is still under way shows as not done
    if is_open(on.as_ref(), open) {
        return None;
    }
    let named = |version| Named::of(digest, version, vms, image_store);
    let not_applied = PlacementCommand::RecordNotApplied { directive_id };
    let left = PlacementCommand::RecordLeftBehind {
        directive_id: Some(directive_id),
    };
    Some(match directive {
        PlacementDirective::PullImage if image_store.images.contains(digest) => {
            PlacementCommand::RecordPulled { directive_id }
        }
        PlacementDirective::PullImage => not_applied,
        PlacementDirective::MaterialiseImage { runner_version } => match named(runner_version) {
            Named::Ready(disk_bytes) => PlacementCommand::RecordMaterialised {
                directive_id,
                disk_bytes,
            },
            Named::NotReady => left,
            Named::Nothing => not_applied,
        },
        PlacementDirective::EvictImage { runner_version } => match named(runner_version) {
            Named::Ready(_) => not_applied,
            Named::NotReady => left,
            Named::Nothing => PlacementCommand::RecordEvicted { directive_id },
        },
    })
}

/// How a placement reads a refusal of its directive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementRefusal {
    /// Nothing began, and nothing is wrong with the image: the placement waits.
    Declined(WaitReason, Option<Dimension>),
    /// The image or the effect failed.
    Refused(RefusalReason),
}

/// The placement's reading of a definite refusal (CP-26): the last column of the first table of
/// `tests/fixtures/refusals.txt`. Pinned by
/// `tests/store/refusals.rs::should_do_what_the_table_says_when_each_reason_is_walked_through_the_code`.
#[must_use]
pub const fn placement_refusal(reason: mayfly_protocol::RefusalReason) -> PlacementRefusal {
    use mayfly_protocol::RefusalReason as Wire;
    match reason {
        Wire::InsufficientResources { dimension: d } => {
            PlacementRefusal::Declined(WaitReason::InsufficientResources, Some(dimension(d)))
        }
        Wire::CapacityUnknown { dimension: d } => {
            PlacementRefusal::Declined(WaitReason::CapacityUnknown, Some(dimension(d)))
        }
        Wire::SafeMode => PlacementRefusal::Declined(WaitReason::SafeMode, None),
        Wire::DeadlineExpired => PlacementRefusal::Declined(WaitReason::DeadlineExpired, None),
        Wire::Busy => PlacementRefusal::Declined(WaitReason::Busy, None),
        Wire::ProofMismatch
        | Wire::ProtectedTarget
        | Wire::TargetAbsent
        | Wire::LaunchConfigAbsent
        | Wire::EffectFailed => PlacementRefusal::Refused(refusal(reason)),
    }
}

const fn dimension(dimension: ResourceDimension) -> Dimension {
    match dimension {
        ResourceDimension::VmSlots => Dimension::VmSlots,
        ResourceDimension::MacosGuests => Dimension::MacosGuests,
        ResourceDimension::Memory => Dimension::Memory,
        ResourceDimension::Disk => Dimension::Disk,
    }
}

const fn kind_name(kind: &ObservationKind) -> &'static str {
    match kind {
        ObservationKind::InventoryIncomplete { .. } => "inventory_incomplete",
        ObservationKind::HostFacts(..) => "host_facts",
        ObservationKind::HypervisorLimitHit => "hypervisor_limit_hit",
        ObservationKind::ImagePulled { .. } => "image_pulled",
        ObservationKind::ImageMaterialised { .. } => "image_materialised",
        ObservationKind::ImageEvicted { .. } => "image_evicted",
        ObservationKind::CapacityReported(..) | ObservationKind::Inventory { .. } => "routed",
        ObservationKind::VmCloned { .. }
        | ObservationKind::VmBooted
        | ObservationKind::GuestVerified { .. }
        | ObservationKind::GuestRejected { .. }
        | ObservationKind::RunnerLaunched
        | ObservationKind::RunnerLaunchUnknown
        | ObservationKind::RunnerExited { .. }
        | ObservationKind::DiagnosticsExported { .. }
        | ObservationKind::DiagnosticsLost { .. }
        | ObservationKind::VmStopped
        | ObservationKind::VmDeleted
        | ObservationKind::VmObservedStopped { .. }
        | ObservationKind::DirectiveRefused { .. }
        | ObservationKind::OutcomeUnknown { .. } => "no_attempt",
    }
}
