//! The image placement manager's pass (policies P17 and P18 of `doc/domain-model.md` §7): one
//! pure function, [`plan`], from what the read side shows of pins, images, placements and live
//! clones to the commands that move each host's image bases toward the pins. The driver
//! (`mayfly_control::placement`) reads the projections, calls it and issues each command through
//! `AggregateStore`, where the aggregate decides it again; it decides nothing itself.
//!
//! **Level-triggered**, like the reconciler's pass: a pass reads the whole state and plans from
//! it alone, and a pass over its own result plans nothing new (pinned by
//! `tests/placement/policy.rs::should_plan_nothing_new_when_a_pass_reads_its_own_result`).
//!
//! What it plans:
//!
//! - **`RequestPlacement`** of each pool's pin on every host (a host serves every pool), with
//!   the runner version of the pinned image's manifest, while the host has no placement of it or
//!   an evicted one. A failed placement is requested again once for each new pin of its image,
//!   which is new evidence (CP-26), never in a loop on a bad image: until then the pool stays not
//!   admissible on that host with the failure shown (P17's failure path).
//! - **`IssueDirective`** for each placement with a directive due and none pending: a pull, a
//!   materialisation (the first base, or a refresh's), an eviction. One at a time per placement,
//!   which the aggregate enforces (one pull per host and digest).
//!   A pull or a materialisation is issued only for a digest some pool pins, the eviction of the
//!   only base only for one that none pins, and that of a previous base for any.
//!   What the host declined, and what ended with nothing done, waits first ([`may_try`], CP-26).
//! - **`Withdraw`** of a directive held unsent, or of an eviction not issued yet, that the pins do not
//!   ask for any more.
//! - **`RecordOutcomeUnknown`** for a directive sent whose deadline, plus the reply grace, has
//!   passed with no answer (I10: never a success; it leaves `Unknown` only on an observation).
//! - **`RequestEviction`** of a materialised placement whose digest no pool pins and no live
//!   lease on that host references (P17: "old digest unreferenced → `EvictionRequested`"), its
//!   previous base first and on its own, so what that leaves behind fails no base that serves; the
//!   aggregate refuses a referenced one, and the data plane re-checks its dependents (ADR 0087).
//! - **`TripBreaker{runner_version}`** for a pool whose pinned image's runner version expired
//!   and whose breaker for it is closed (P18, ADR 0030 decision 2): admission stops with a named
//!   reason.
//!
//! What it does not plan: the retirement of prepared attempts on an old digest is the
//! reconciler's (`image_replaced`, CP-03); a pool's admissibility on a host follows from the
//! placements through the reconciler's `HostView::placed` (CP-07); a refresh, a rollback and
//! the eviction of a pinned image's previous base are the operator's (`mayfly image refresh`,
//! OPS-06).

use std::collections::{BTreeMap, BTreeSet};

use mayfly_domain::{DirectiveId, Epoch, HostId, ImageDigest, Millis, PoolName};

use super::state::{
    EvictionScope, Pending, PendingOutcome, PinMark, PlacementDirective, PlacementPhase, Stall,
    Waiting,
};
use crate::capacity::{Dimension, Footprint};
use crate::image::RunnerVersion;

/// One placement as the pass reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementView {
    /// The host.
    pub host_id: HostId,
    /// The image.
    pub digest: ImageDigest,
    /// Its phase.
    pub phase: PlacementPhase,
    /// The runner version the next materialisation installs.
    pub wanted: Option<RunnerVersion>,
    /// The runner version of the base clones are made from.
    pub base: Option<RunnerVersion>,
    /// The runner version of the base kept for rollback.
    pub previous: Option<RunnerVersion>,
    /// What the eviction under way is of.
    pub eviction: Option<EvictionScope>,
    /// The pending directive.
    pub pending: Option<Pending>,
    /// The wait for the host.
    pub waiting: Option<Waiting>,
    /// The pace of the tries without anything done.
    pub stall: Option<Stall>,
    /// The pins the latest directive was issued for.
    pub issued_for: Option<Vec<PinMark>>,
}

/// A capacity report's place among the reports of a host: the run epoch it was applied under, then
/// its id.
pub type ReportOrder = (Epoch, u64);

/// The room of one host in the report in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// The report.
    pub order: ReportOrder,
    /// What it admits and no lease holds; zero in a dimension not measured or under pressure.
    pub free: Footprint,
}

/// The room in force when a pass first read a decline: what a newer report is compared with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Anchor {
    /// The decline: how many in a row it made, and when.
    pub decline: (u32, Millis),
    /// The room then; `None` with no report in force.
    pub room: Option<Room>,
}

/// What the manager remembers between passes, and forgets in a restart: a decline of an earlier run
/// has no anchor, so the first report with room is good for one try.
pub type Anchors = BTreeMap<(HostId, ImageDigest), Anchor>;

/// One pool's pin as the pass reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinView {
    /// The pool.
    pub pool: PoolName,
    /// Its pinned image.
    pub digest: ImageDigest,
    /// The revision of the pool's stream at which it pinned it.
    pub revision: u64,
    /// Its breaker for that image is tripped.
    pub tripped: bool,
}

/// One image as the pass reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageView {
    /// The image.
    pub digest: ImageDigest,
    /// Its manifest's runner version, once registered.
    pub runner_version: Option<RunnerVersion>,
    /// When its runner version's expiry was recorded (P18).
    pub expired_at: Option<Millis>,
}

/// Everything [`plan`] reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyInputs {
    /// The control plane's clock, read by the driver.
    pub now: Millis,
    /// Past a deadline, the time an answer sent at the deadline may still take to arrive.
    pub reply_grace: Millis,
    /// The registered hosts: each serves every pool.
    pub hosts: Vec<HostId>,
    /// Each pinned pool's pin.
    pub pins: Vec<PinView>,
    /// The images, by digest.
    pub images: Vec<ImageView>,
    /// Every placement.
    pub placements: Vec<PlacementView>,
    /// Live leases (quarantined ones included) by host and the image their attempt runs: the
    /// clones that reference a base.
    pub references: BTreeMap<(HostId, ImageDigest), u32>,
    /// The run epoch of the manager.
    pub run_epoch: Epoch,
    /// The room of each host that reported.
    pub rooms: BTreeMap<HostId, Room>,
    /// The declines seen in this run ([`anchored`]).
    pub anchors: Anchors,
}

/// A command the pass plans; the driver gives each its id and envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacementAction {
    /// `RequestPlacement` on the placement of `digest` on `host_id`.
    Request {
        /// The host.
        host_id: HostId,
        /// The image.
        digest: ImageDigest,
        /// The runner version of its first base.
        runner_version: RunnerVersion,
    },
    /// `IssueDirective` on the placement.
    Issue {
        /// The host.
        host_id: HostId,
        /// The image.
        digest: ImageDigest,
        /// The directive that is due.
        kind: DueDirective,
        /// The pools that pin the image, recorded with the issue.
        pins: Vec<PinMark>,
    },
    /// `Withdraw` on the placement.
    Withdraw {
        /// The host.
        host_id: HostId,
        /// The image.
        digest: ImageDigest,
        /// The directive held; `None` for an eviction not issued yet.
        directive_id: Option<DirectiveId>,
    },
    /// `RecordOutcomeUnknown` on the placement.
    Timeout {
        /// The host.
        host_id: HostId,
        /// The image.
        digest: ImageDigest,
        /// The directive whose deadline passed.
        directive_id: DirectiveId,
    },
    /// `RequestEviction{references: 0}` on the placement.
    Evict {
        /// The host.
        host_id: HostId,
        /// The image.
        digest: ImageDigest,
        /// Which base goes.
        scope: EvictionScope,
    },
    /// `TripBreaker{reason: runner_version}` on the pool.
    Trip {
        /// The pool.
        pool: PoolName,
        /// Its pinned image.
        digest: ImageDigest,
        /// When the expiry was recorded.
        at: Millis,
    },
}

/// Which directive a placement is due, for its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueDirective {
    /// A pull.
    Pull,
    /// A materialisation.
    Materialise,
    /// An eviction.
    Evict,
}

/// The directive due on `placement`, if one is and none is pending: the aggregate's own rule
/// (`decide`'s `due`), read from the view.
#[must_use]
pub fn due(placement: &PlacementView) -> Option<DueDirective> {
    if placement.pending.is_some() {
        return None;
    }
    match placement.phase {
        PlacementPhase::Wanted => Some(DueDirective::Pull),
        PlacementPhase::Pulled | PlacementPhase::Materialised => placement
            .wanted
            .filter(|wanted| placement.base != Some(*wanted))
            .map(|_| DueDirective::Materialise),
        PlacementPhase::Evicting => Some(DueDirective::Evict),
        PlacementPhase::Unrequested
        | PlacementPhase::Pulling
        | PlacementPhase::Evicted
        | PlacementPhase::Failed => None,
    }
}

/// Whether `placement` is requested and not evicted: a new `RequestPlacement` is due only otherwise. A
/// failed one counts as requested until its image is pinned anew ([`has_new_pin`]). One whose latest
/// directive an older build issued does not say for which pins, so it stays as it is. Pinned by
/// `tests/placement/waits.rs::should_ask_for_a_failed_image_once_more_when_it_is_pinned_anew`.
fn requested(placement: &PlacementView, pins: &[PinView]) -> bool {
    match placement.phase {
        PlacementPhase::Unrequested | PlacementPhase::Evicted => false,
        PlacementPhase::Failed => !has_new_pin(placement, pins),
        PlacementPhase::Wanted
        | PlacementPhase::Pulling
        | PlacementPhase::Pulled
        | PlacementPhase::Materialised
        | PlacementPhase::Evicting => true,
    }
}

/// Whether `pending` was sent and its deadline plus `grace` has passed at `now` unanswered.
fn timed_out(pending: &Pending, now: Millis, grace: Millis) -> bool {
    pending.sent
        && pending.outcome == PendingOutcome::InFlight
        && pending.deadline.instant().get().saturating_add(grace.get()) <= now.get()
}

/// How long a placement waits after the host declined for the `declines`th time in a row, or after
/// as many tries ended with nothing done: 1, 2, then every 5 minutes. A declined try costs the host
/// one look at its ledger. Pinned by
/// `tests/placement/waits.rs::should_wait_one_two_then_five_minutes_when_a_try_comes_to_nothing`.
#[must_use]
pub const fn wait_delay(declines: u32) -> Millis {
    Millis::new(match declines {
        0 | 1 => 60_000,
        2 => 120_000,
        _ => 300_000,
    })
}

/// Whether the `delay` since `from` is over at `now`. A clock set back before `from` ends it: it
/// could otherwise last for as long as the clock went back.
fn is_over(from: Millis, delay: Millis, now: Millis) -> bool {
    now < from || from.get().saturating_add(delay.get()) <= now.get()
}

/// The marks of the pools that pin `digest`, in pool order.
#[must_use]
pub fn pin_marks(pins: &[PinView], digest: &ImageDigest) -> Vec<PinMark> {
    let marks: BTreeSet<PinMark> = pins
        .iter()
        .filter(|p| p.digest == *digest)
        .map(|p| PinMark {
            pool: p.pool.clone(),
            revision: p.revision,
        })
        .collect();
    marks.into_iter().collect()
}

/// Whether the pins of the image are not those that the latest directive was issued for, which is new
/// evidence even when a pin went and came back. The journal has no order across streams (ES-I17), so the
/// marks are compared and never positions.
fn is_repinned(placement: &PlacementView, pins: &[PinView]) -> bool {
    let issued_for = placement.issued_for.as_ref();
    issued_for.is_some_and(|marks| *marks != pin_marks(pins, &placement.digest))
}

/// Whether a pool pinned the image since the latest directive was issued. A pool that only left it says
/// nothing new of an image that failed for the others.
fn has_new_pin(placement: &PlacementView, pins: &[PinView]) -> bool {
    placement.issued_for.as_ref().is_some_and(|marks| {
        let now = pin_marks(pins, &placement.digest);
        now.iter().any(|mark| !marks.contains(mark))
    })
}

/// Whether the pace of the tries without anything done allows another: its time is over, or the image was
/// pinned anew since the latest one. Pinned by
/// `tests/placement/waits.rs::should_skip_the_pace_when_a_pin_went_and_came_back`.
fn is_rested(placement: &PlacementView, inputs: &PolicyInputs) -> bool {
    placement.stall.as_ref().is_none_or(|stall| {
        !stall.resting
            || is_over(stall.at, wait_delay(stall.tries), inputs.now)
            || is_repinned(placement, &inputs.pins)
    })
}

/// How much more disk a report shows before it ends a wait. What else is on the Mac moves the free disk all
/// the time, and each move is a report: without a step the delay would hold nothing back.
const DISK_STEP: u64 = 1 << 30;

/// Whether the report in force ends `waiting`: it is newer than the one at the decline, and shows more
/// free than that one did in the dimension that was short, for the disk by [`DISK_STEP`]. One try for each
/// report, since a decline under it is anchored to it. Pinned by
/// `tests/placement/waits.rs::should_wait_for_the_delay_when_the_free_disk_only_drifts`.
fn shows_room(placement: &PlacementView, waiting: &Waiting, inputs: &PolicyInputs) -> bool {
    let (true, Some(dimension)) = (waiting.reason.is_for_room(), waiting.dimension) else {
        return false;
    };
    let Some(room) = inputs.rooms.get(&placement.host_id) else {
        return false;
    };
    let free = room.free.of(dimension);
    let step = if dimension == Dimension::Disk {
        DISK_STEP
    } else {
        1
    };
    let key = (placement.host_id.clone(), placement.digest.clone());
    if waiting.epoch < inputs.run_epoch {
        // the report it was declined under went with its run
        return room.order.0 >= inputs.run_epoch && free > 0;
    }
    inputs.anchors.get(&key).is_some_and(|anchor| {
        anchor.room.map_or(free > 0, |then| {
            room.order > then.order && free >= then.free.of(dimension).saturating_add(step)
        })
    })
}

/// Whether what is due may be issued now: the pace of fruitless tries allows it, and nothing waits
/// for the host, or its delay is over, or a newer report shows room. Neither the report nor the delay
/// alone is enough: an idle host sends no newer report, and a delay alone would leave a host with
/// room again without its image for minutes (`formal/placement.qnt`, `mayTryBy`). Pinned by
/// `tests/placement/waits.rs`.
#[must_use]
pub fn may_try(placement: &PlacementView, inputs: &PolicyInputs) -> bool {
    is_rested(placement, inputs)
        && placement.waiting.as_ref().is_none_or(|waiting| {
            is_over(waiting.last, wait_delay(waiting.declines), inputs.now)
                || shows_room(placement, waiting, inputs)
        })
}

/// When time alone allows the next try of a placement with this wait and this pace; `None` when none waits
/// for time.
#[must_use]
pub fn next_try(waiting: Option<Waiting>, stall: Option<&Stall>) -> Option<Millis> {
    let after = |from: Millis, n| Millis::new(from.get().saturating_add(wait_delay(n).get()));
    let waiting = waiting.map(|w| after(w.last, w.declines));
    let stall = stall.filter(|s| s.resting);
    // both are to pass, so the later one counts
    waiting.max(stall.map(|s| after(s.at, s.tries)))
}

/// The anchors for the pass over `inputs`, from those of the pass before (`inputs.anchors`): a
/// decline of this run not seen before is anchored to the report in force now, and one that is over is
/// forgotten.
#[must_use]
pub fn anchored(inputs: &PolicyInputs) -> Anchors {
    inputs
        .placements
        .iter()
        .filter_map(|p| {
            let waiting = p.waiting.filter(|w| w.epoch >= inputs.run_epoch)?;
            let decline = (waiting.declines, waiting.last);
            let key = (p.host_id.clone(), p.digest.clone());
            let known = inputs.anchors.get(&key).filter(|a| a.decline == decline);
            let anchor = known.copied().unwrap_or_else(|| Anchor {
                decline,
                room: inputs.rooms.get(&p.host_id).copied(),
            });
            Some((key, anchor))
        })
        .collect()
}

/// Whether the pins ask for `kind`: a pull or a build while a pool pins the image, the eviction of its
/// only base while none does, and that of its previous base either way, since a refresh after the
/// last one needs it gone.
#[must_use]
pub const fn is_wanted(kind: DueDirective, eviction: Option<EvictionScope>, pinned: bool) -> bool {
    match kind {
        DueDirective::Pull | DueDirective::Materialise => pinned,
        DueDirective::Evict => match eviction {
            Some(EvictionScope::Previous) => true,
            Some(EvictionScope::Placement) | None => !pinned,
        },
    }
}

/// The kind of `directive`.
#[must_use]
pub const fn kind_of(directive: PlacementDirective) -> DueDirective {
    match directive {
        PlacementDirective::PullImage => DueDirective::Pull,
        PlacementDirective::MaterialiseImage { .. } => DueDirective::Materialise,
        PlacementDirective::EvictImage { .. } => DueDirective::Evict,
    }
}

/// What `placement` holds back although nobody asks for it any more: a directive issued and not
/// sent, or an eviction not issued yet.
fn withdrawal(placement: &PlacementView, pinned: bool) -> Option<Option<DirectiveId>> {
    let (kind, held) = match &placement.pending {
        Some(p) if !p.sent && p.outcome == PendingOutcome::InFlight => {
            (kind_of(p.directive), Some(p.directive_id))
        }
        None if placement.phase == PlacementPhase::Evicting => (DueDirective::Evict, None),
        Some(_) | None => return None,
    };
    (!is_wanted(kind, placement.eviction, pinned)).then_some(held)
}

/// One placement manager pass: pure, total and deterministic (the order of the inputs does not
/// matter; the commands come out ordered by host, then image, then pool). Pinned by
/// `tests/placement/policy.rs`.
#[must_use]
pub fn plan(inputs: &PolicyInputs) -> Vec<PlacementAction> {
    let hosts: BTreeSet<&HostId> = inputs.hosts.iter().collect();
    let pinned: BTreeSet<&ImageDigest> = inputs.pins.iter().map(|p| &p.digest).collect();
    let images: BTreeMap<&ImageDigest, &ImageView> =
        inputs.images.iter().map(|i| (&i.digest, i)).collect();
    let placements: BTreeMap<(&HostId, &ImageDigest), &PlacementView> = inputs
        .placements
        .iter()
        .map(|p| ((&p.host_id, &p.digest), p))
        .collect();
    let mut actions = Vec::new();
    for host in &hosts {
        for digest in &pinned {
            let Some(runner_version) = images.get(digest).and_then(|i| i.runner_version) else {
                continue;
            };
            let requested = placements
                .get(&(*host, *digest))
                .is_some_and(|p| requested(p, &inputs.pins));
            if !requested {
                actions.push(PlacementAction::Request {
                    host_id: (*host).clone(),
                    digest: (*digest).clone(),
                    runner_version,
                });
            }
        }
    }
    for ((host, digest), placement) in &placements {
        if !hosts.contains(host) {
            continue;
        }
        if let Some(pending) = &placement.pending
            && timed_out(pending, inputs.now, inputs.reply_grace)
        {
            actions.push(PlacementAction::Timeout {
                host_id: (*host).clone(),
                digest: (*digest).clone(),
                directive_id: pending.directive_id,
            });
            continue;
        }
        let pinned = pinned.contains(digest);
        if let Some(directive_id) = withdrawal(placement, pinned) {
            actions.push(PlacementAction::Withdraw {
                host_id: (*host).clone(),
                digest: (*digest).clone(),
                directive_id,
            });
            continue;
        }
        // a digest no pool pins is neither pulled nor built (a lost base of a re-pinned image
        // among them): its placement stands until a pool pins it again
        if let Some(kind) =
            due(placement).filter(|kind| is_wanted(*kind, placement.eviction, pinned))
        {
            if may_try(placement, inputs) {
                actions.push(PlacementAction::Issue {
                    host_id: (*host).clone(),
                    digest: (*digest).clone(),
                    kind,
                    pins: pin_marks(&inputs.pins, digest),
                });
            }
            continue;
        }
        let referenced = inputs
            .references
            .get(&((*host).clone(), (*digest).clone()))
            .copied()
            .unwrap_or(0);
        if placement.phase == PlacementPhase::Materialised
            && placement.pending.is_none()
            && !pinned
            && referenced == 0
            && is_rested(placement, inputs)
        {
            actions.push(PlacementAction::Evict {
                host_id: (*host).clone(),
                digest: (*digest).clone(),
                scope: match placement.previous {
                    Some(_) => EvictionScope::Previous,
                    None => EvictionScope::Placement,
                },
            });
        }
    }
    let mut pins: Vec<&PinView> = inputs.pins.iter().collect();
    pins.sort_by(|a, b| a.pool.cmp(&b.pool));
    for pin in pins {
        if pin.tripped {
            continue;
        }
        if let Some(at) = images.get(&pin.digest).and_then(|i| i.expired_at) {
            actions.push(PlacementAction::Trip {
                pool: pin.pool.clone(),
                digest: pin.digest.clone(),
                at,
            });
        }
    }
    actions
}

/// The pool that pins `digest`, if any: `WithdrawImage` is refused while one does (P17). The
/// driver saves the withdrawal with a read of every pool stream at the revision it read, so a
/// pin committed after this check refuses the withdrawal at the save.
#[must_use]
pub fn pinned_by<'p>(pins: &'p [PinView], digest: &ImageDigest) -> Option<&'p PoolName> {
    pins.iter().find(|p| p.digest == *digest).map(|p| &p.pool)
}
