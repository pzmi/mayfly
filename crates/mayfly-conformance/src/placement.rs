//! The placement driver (ver §6.2 item 3): `formal/placement.qnt` against the real aggregate
//! ([`ImagePlacement`]) and the real pass ([`plan`]), over one host, one image and one pool.
//!
//! # What is compared
//!
//! The phase, the bases, what is pending and how far it got, the wait and the pace with their counts, and
//! **what the next pass does**: the command it plans for the placement, or none. That last one holds the rules
//! about pins, delays, reports and refused evictions.
//!
//! # What is abstracted
//!
//! - The model has a flag for each delay, so `now` never decides one. What the pass reads is aged instead: a
//!   wait or a pace is one millisecond short of its [`wait_delay`], or exactly over. How long a delay is, is
//!   pinned by `tests/placement/waits.rs` of the control domain. `operatorRetries` ends the pace like time
//!   does: its command comes with CP-31.
//! - A report with room shows more free than any before it, one without shows none.
//! - The counts are compared up to the model's `MAX_DECLINES`.
//! - A decline for room is `insufficient_resources`, one of the moment is `busy`.
//! - The asks and the listings are `mayfly_control`'s (`inventories`, `inbox`), with their own tests. The
//!   driver stands in for them: it settles the unknown outcome from the model's listing (`look`) when that
//!   answers an ask made after it became unknown, and names nothing as open.
//! - An image that was only pulled is lost to a listing of a later run, so the driver raises the epoch for it.
//! - `fate`, `late`, `taken`, `broken` and the ghosts are the host's truth or the model's own: not compared.

use std::collections::BTreeMap;
use std::marker::PhantomData;

use mayfly_control_domain::attempt::RefusalReason;
use mayfly_control_domain::capacity::{Dimension, Footprint};
use mayfly_control_domain::image::RunnerVersion;
use mayfly_control_domain::placement::policy::{
    Anchors, DueDirective, ImageView, PinView, PlacementAction, PlacementView, PolicyInputs, Room,
    anchored, is_wanted, kind_of, pin_marks, plan, wait_delay,
};
use mayfly_control_domain::placement::{
    EvictionScope, ImagePlacement, LossEvidence, PendingOutcome, PlacementCommand,
    PlacementDirective, PlacementPhase, PlacementRejection, PlacementState, Stall, WaitReason,
    Waiting,
};
use mayfly_control_domain::{Actor, Aggregate, Command};
use mayfly_domain::{
    CommandId, Deadline, DirectiveId, Epoch, HostId, ImageDigest, Millis, PoolName, Resources,
    Sample as _,
};

use crate::itf::{State, Value};
use crate::replay::{Driver, DriverError, ModelView, Observation, Step};

/// The model's `MAX_DECLINES`.
const MAX_DECLINES: u32 = 3;
const START: Millis = Millis::new(1_700_000_000_000);
/// Longer than any trace: only `losesTheAnswer` lets a deadline pass.
const DEADLINE: u64 = 3_600_000;
const GIB: u64 = 1 << 30;
const NONE: &str = "none";

/// The aggregate and the pass a driver runs: the real ones, but where a control changes them.
pub trait Rules {
    /// One pass.
    fn plan(inputs: &PolicyInputs) -> Vec<PlacementAction> {
        plan(inputs)
    }

    /// The command as the aggregate gets it.
    fn command(command: PlacementCommand) -> PlacementCommand {
        command
    }
}

/// The real rules.
#[derive(Debug, Clone, Copy)]
pub struct Real;

impl Rules for Real {}

/// The driver.
#[derive(Debug)]
pub struct PlacementDriver<R> {
    state: PlacementState,
    now: Millis,
    epoch: Epoch,
    /// Whether the pool pins the image, and the revision of its latest pin.
    pinned: bool,
    pin_revision: u64,
    report: u64,
    room: bool,
    anchors: Anchors,
    /// The decline whose delay is over, and the fruitless try whose pace is, by their times.
    delayed: Option<Millis>,
    rested: Option<Millis>,
    directives: u128,
    runners: u32,
    rules: PhantomData<R>,
}

impl<R: Rules> Default for PlacementDriver<R> {
    fn default() -> Self {
        Self {
            state: PlacementState::initial(),
            now: START,
            epoch: Epoch::FIRST,
            pinned: true,
            pin_revision: 1,
            report: 1,
            room: true,
            anchors: Anchors::new(),
            delayed: None,
            rested: None,
            directives: 0,
            runners: 0,
            rules: PhantomData,
        }
    }
}

fn bad(what: &str) -> DriverError {
    DriverError::BadRead(what.to_owned())
}

/// When what began at `from` is to have begun for a pass at `now` to find its delay over, or a
/// millisecond short of it.
fn aged(now: Millis, delay: Millis, over: bool) -> Millis {
    Millis::new(now.get() - delay.get() + u64::from(!over))
}

impl<R: Rules> PlacementDriver<R> {
    fn pins(&self) -> Vec<PinView> {
        let pin = PinView {
            pool: PoolName::sample(),
            digest: ImageDigest::sample(),
            revision: self.pin_revision,
            tripped: false,
        };
        if self.pinned { vec![pin] } else { Vec::new() }
    }

    fn view(&self) -> PlacementView {
        PlacementView {
            host_id: HostId::sample(),
            digest: ImageDigest::sample(),
            phase: self.state.phase,
            wanted: self.state.wanted,
            base: self.state.base,
            previous: self.state.previous,
            eviction: self.state.eviction,
            pending: self.state.pending,
            waiting: self.state.waiting,
            stall: self.state.stall.clone(),
            issued_for: self.state.issued_for.clone(),
        }
    }

    /// What a pass reads now, the times as they are.
    fn inputs(&self) -> PolicyInputs {
        let free = if self.room { self.report * GIB } else { 0 };
        let room = Room {
            order: (self.epoch, self.report),
            free: Footprint {
                resources: Resources::new(0, free),
                ..Footprint::default()
            },
        };
        let requested = self.state.phase != PlacementPhase::Unrequested;
        PolicyInputs {
            now: self.now,
            reply_grace: Millis::new(0),
            hosts: vec![HostId::sample()],
            pins: self.pins(),
            images: vec![ImageView {
                digest: ImageDigest::sample(),
                runner_version: Some(RunnerVersion::new(2, 0, 0)),
                expired_at: None,
            }],
            placements: requested.then(|| self.view()).into_iter().collect(),
            references: BTreeMap::new(),
            run_epoch: self.epoch,
            rooms: [(HostId::sample(), room)].into_iter().collect(),
            anchors: self.anchors.clone(),
        }
    }

    /// The command the next pass plans for the placement.
    fn planned(&self) -> Option<PlacementAction> {
        let mut inputs = self.inputs();
        for view in &mut inputs.placements {
            view.waiting = view.waiting.map(|w| Waiting {
                last: aged(
                    self.now,
                    wait_delay(w.declines),
                    self.delayed == Some(w.last),
                ),
                ..w
            });
            view.stall = view.stall.take().map(|s| Stall {
                at: aged(self.now, wait_delay(s.tries), self.rested == Some(s.at)),
                ..s
            });
        }
        R::plan(&inputs).into_iter().next()
    }

    fn decided(&mut self, body: PlacementCommand) -> Result<(), PlacementRejection> {
        let command = Command::new(
            CommandId::from_u128(u128::from(self.now.get())),
            self.now,
            self.epoch,
            Actor::Automation {
                policy: "placement",
            },
            R::command(body),
        );
        for event in ImagePlacement::decide(&self.state, command)? {
            self.state = ImagePlacement::evolve(self.state.clone(), &event);
        }
        Ok(())
    }

    fn accepted(&mut self, body: PlacementCommand) -> Result<(), DriverError> {
        let what = format!("{body:?}");
        self.decided(body)
            .map_err(|e| DriverError::Harness(format!("{what} was refused: {e:?}")))
    }

    fn pending(&self) -> Result<(DirectiveId, PlacementDirective), DriverError> {
        self.state
            .pending
            .map(|p| (p.directive_id, p.directive))
            .ok_or_else(|| DriverError::Harness("nothing is pending".to_owned()))
    }

    fn requests(&mut self) -> Result<(), DriverError> {
        self.accepted(PlacementCommand::RequestPlacement {
            host_id: HostId::sample(),
            digest: ImageDigest::sample(),
            runner_version: RunnerVersion::new(2, 0, 0),
        })
    }

    fn issues(&mut self, sent: bool) -> Result<(), DriverError> {
        self.directives += 1;
        self.accepted(PlacementCommand::IssueDirective {
            directive_id: DirectiveId::from_u128(self.directives),
            deadline: self.deadline(),
            pins: pin_marks(&self.pins(), &ImageDigest::sample()),
        })?;
        if sent { self.sends() } else { Ok(()) }
    }

    const fn deadline(&self) -> Deadline {
        Deadline::at(Millis::new(self.now.get() + DEADLINE))
    }

    fn sends(&mut self) -> Result<(), DriverError> {
        let (directive_id, _) = self.pending()?;
        self.accepted(PlacementCommand::RecordSent {
            directive_id,
            deadline: self.deadline(),
        })
    }

    /// The host says that the directive is done.
    fn completes(&mut self) -> Result<(), DriverError> {
        let (directive_id, directive) = self.pending()?;
        self.accepted(match directive {
            PlacementDirective::PullImage => PlacementCommand::RecordPulled { directive_id },
            PlacementDirective::MaterialiseImage { .. } => PlacementCommand::RecordMaterialised {
                directive_id,
                disk_bytes: None,
            },
            PlacementDirective::EvictImage { .. } => {
                PlacementCommand::RecordEvicted { directive_id }
            }
        })
    }

    fn refuses(&mut self) -> Result<(), DriverError> {
        let (directive_id, _) = self.pending()?;
        self.accepted(PlacementCommand::RecordRefused {
            directive_id,
            reason: RefusalReason::EffectFailed,
        })
    }

    fn declines(&mut self, for_room: bool) -> Result<(), DriverError> {
        let (directive_id, _) = self.pending()?;
        let (reason, dimension) = if for_room {
            (WaitReason::InsufficientResources, Some(Dimension::Disk))
        } else {
            (WaitReason::Busy, None)
        };
        self.accepted(PlacementCommand::RecordDeclined {
            directive_id,
            reason,
            dimension,
        })
    }

    /// The unknown outcome is known: it ended as `end`.
    fn ended(&mut self, end: &str) -> Result<(), DriverError> {
        let (directive_id, _) = self.pending()?;
        match end {
            "applied" => self.completes(),
            "nothingDone" => self.accepted(PlacementCommand::RecordNotApplied { directive_id }),
            "left" | "quarantined" => self.accepted(PlacementCommand::RecordLeftBehind {
                directive_id: Some(directive_id),
            }),
            other => Err(bad(&format!("nothing ends as {other}"))),
        }
    }

    /// The listing `look` arrives.
    fn reads(&mut self, look: &Value) -> Result<(), DriverError> {
        let unknown = self
            .state
            .pending
            .is_some_and(|p| matches!(p.outcome, PendingOutcome::Unknown { .. }));
        let shown = word(look, "shown")?;
        if unknown && flag(look, "after")? && shown != "running" {
            return self.ended(shown);
        }
        if flag(look, "broken")? {
            let given_up = PlacementCommand::RecordLeftBehind { directive_id: None };
            return match self.decided(given_up) {
                // none was refused, or another directive is pending
                Ok(()) | Err(PlacementRejection::NothingLeftBehind) => Ok(()),
                Err(e) => Err(DriverError::Harness(format!("a broken base: {e:?}"))),
            };
        }
        Ok(())
    }

    fn restarts(&mut self) -> Result<(), DriverError> {
        self.epoch = Epoch::new(self.epoch.get() + 1);
        self.anchors.clear();
        self.report += 1;
        let Some(pending) = self.state.pending else {
            return Ok(());
        };
        let directive_id = pending.directive_id;
        let evicts = matches!(pending.directive, PlacementDirective::EvictImage { .. });
        if pending.sent {
            self.accepted(PlacementCommand::RecordOutcomeUnknown { directive_id })
        } else if evicts {
            self.accepted(PlacementCommand::Withdraw {
                directive_id: Some(directive_id),
            })
        } else {
            Ok(())
        }
    }

    fn loses_the_base(&mut self) -> Result<(), DriverError> {
        let evidence = if self.state.phase == PlacementPhase::Materialised {
            LossEvidence::Confirmed
        } else {
            self.epoch = Epoch::new(self.epoch.get() + 1);
            LossEvidence::LaterRun
        };
        self.accepted(PlacementCommand::RecordBaseLost { evidence })
    }
}

fn flag(of: &Value, name: &str) -> Result<bool, DriverError> {
    let found = of.field(name).and_then(Value::as_bool);
    found.ok_or_else(|| bad(&format!("no boolean {name}")))
}

fn word<'v>(of: &'v Value, name: &str) -> Result<&'v str, DriverError> {
    let found = of.field(name).and_then(Value::as_str);
    found.ok_or_else(|| bad(&format!("no text {name}")))
}

fn count(of: &Value, name: &str) -> Result<i128, DriverError> {
    let found = of.field(name).and_then(Value::as_int);
    found.ok_or_else(|| bad(&format!("no integer {name}")))
}

/// The first of `names` that was picked: the relations and the scripts name some picks differently.
fn picked<'s>(step: &'s Step<'_>, names: &[&str]) -> Option<&'s Value> {
    names.iter().find_map(|name| step.pick(name).ok())
}

/// What the model's next pass does, from its own rules over `var`.
fn expected_plan<'s>(
    p: &Value,
    var: &impl Fn(&str) -> Result<&'s Value, DriverError>,
) -> Result<String, DriverError> {
    let truth = |name: &str| var(name)?.as_bool().ok_or_else(|| bad(name));
    let (phase, scope, pending) = (word(p, "phase")?, word(p, "scope")?, word(p, "pending")?);
    let (wait, stall) = (
        p.field("wait").ok_or_else(|| bad("wait"))?,
        p.field("stall").ok_or_else(|| bad("stall"))?,
    );
    let (pinned, refresh) = (truth("pinned")?, flag(p, "refresh")?);
    let wanted = |kind: &str| kind_wanted(kind, scope, pinned);
    if pending == "held" {
        let kept = wanted(word(p, "asked")?);
        return Ok(if kept { NONE } else { "withdraw what is held" }.to_owned());
    }
    if pending != NONE {
        return Ok(NONE.to_owned());
    }
    let due = match phase {
        "wanted" => "pull",
        "pulled" => "build",
        "ready" if refresh => "build",
        "evicting" => "evict",
        _ => NONE,
    };
    let moved = flag(p, "moved")?;
    let rested = !flag(stall, "on")? || moved || truth("rested")?;
    if phase == "nothing" || (phase == "failed" && moved) {
        return Ok(if pinned { "request" } else { NONE }.to_owned());
    }
    if due == "evict" && !wanted(due) {
        return Ok("withdraw the eviction".to_owned());
    }
    if due != NONE && wanted(due) {
        let report = var("report")?;
        let anchor = var("anchor")?.as_int().ok_or_else(|| bad("anchor"))?;
        let newer = flag(report, "room")? && count(report, "id")? > anchor;
        let over = !flag(wait, "on")? || truth("delayed")? || (flag(wait, "byRoom")? && newer);
        let now = rested && over;
        return Ok(if now {
            format!("issue {due}")
        } else {
            NONE.to_owned()
        });
    }
    if phase == "ready" && !pinned && rested {
        let scope = if flag(p, "previous")? {
            "previous"
        } else {
            "whole"
        };
        return Ok(format!("evict {scope}"));
    }
    Ok(NONE.to_owned())
}

fn kind_wanted(kind: &str, scope: &str, pinned: bool) -> bool {
    if kind == "evict" {
        !pinned || scope == "previous"
    } else {
        pinned
    }
}

fn planned_text(action: Option<&PlacementAction>) -> String {
    match action {
        None => NONE.to_owned(),
        Some(PlacementAction::Request { .. }) => "request".to_owned(),
        Some(PlacementAction::Issue { kind, .. }) => format!("issue {}", kind_text(*kind)),
        Some(PlacementAction::Withdraw { directive_id, .. }) => match directive_id {
            Some(_) => "withdraw what is held".to_owned(),
            None => "withdraw the eviction".to_owned(),
        },
        Some(PlacementAction::Evict { scope, .. }) => format!("evict {}", scope_text(*scope)),
        Some(PlacementAction::Timeout { .. }) => "time out".to_owned(),
        Some(PlacementAction::Trip { .. }) => "trip".to_owned(),
    }
}

const fn kind_text(kind: DueDirective) -> &'static str {
    match kind {
        DueDirective::Pull => "pull",
        DueDirective::Materialise => "build",
        DueDirective::Evict => "evict",
    }
}

const fn scope_text(scope: EvictionScope) -> &'static str {
    match scope {
        EvictionScope::Previous => "previous",
        EvictionScope::Placement => "whole",
    }
}

const fn phase_text(phase: PlacementPhase) -> &'static str {
    match phase {
        PlacementPhase::Unrequested | PlacementPhase::Evicted => "nothing",
        PlacementPhase::Wanted => "wanted",
        PlacementPhase::Pulling => "pulling",
        PlacementPhase::Pulled => "pulled",
        PlacementPhase::Materialised => "ready",
        PlacementPhase::Evicting => "evicting",
        PlacementPhase::Failed => "failed",
    }
}

impl<R: Rules> Driver for PlacementDriver<R> {
    const MODEL: &'static str = "placement";
    /// The host's room, how the effect ended and what its listing says: the environment's choices.
    const MODEL_READS: &'static [&'static str] = &["room", "fate", "look"];

    fn expected(state: &State) -> Result<Observation, DriverError> {
        let var = |name: &str| {
            let var = state.vars.get(name);
            var.ok_or_else(|| DriverError::BadRead(format!("no variable {name}")))
        };
        let p = var("p")?;
        let (wait, stall) = (
            p.field("wait").ok_or_else(|| bad("wait"))?,
            p.field("stall").ok_or_else(|| bad("stall"))?,
        );
        let mut o = Observation::default();
        o.set("phase", word(p, "phase")?);
        o.set("refresh", flag(p, "refresh")?);
        o.set("previous", flag(p, "previous")?);
        o.set("scope", word(p, "scope")?);
        o.set("asked", word(p, "asked")?);
        o.set("pending", word(p, "pending")?);
        o.set("waits", flag(wait, "on")?);
        o.set("waits_for_room", flag(wait, "byRoom")?);
        o.set("declines", count(wait, "declines")?);
        o.set("fruitless", count(stall, "tries")?);
        o.set("eviction_refused", flag(p, "evictionRefused")?);
        o.set("plan", expected_plan(p, &var)?);
        Ok(o)
    }

    fn apply(&mut self, step: &Step<'_>) -> Result<(), DriverError> {
        let action = step.action.rsplit("::").next().unwrap_or(step.action);
        self.now = Millis::new(self.now.get() + 1);
        let said = |names: &[&str]| picked(step, names).and_then(Value::as_bool);
        let fate = |view: ModelView<'_>| {
            let fate = view.read("fate")?.as_str().ok_or_else(|| bad("fate"))?;
            Ok::<_, DriverError>(fate.to_owned())
        };
        match action {
            // nothing yet, or the host's own, or the asks', which this driver stands in for
            "init" | "tinit" | "roomChanges" | "effectEnds" | "asks" | "looks"
            | "listingIsLost" | "askIsDue" | "surfaces" | "operatorRemovesIt" => {}
            "requests" => self.requests()?,
            "isPulled" => {
                self.requests()?;
                self.issues(true)?;
                self.completes()?;
            }
            "isServed" => {
                self.requests()?;
                for _ in 0..2 {
                    self.issues(true)?;
                    self.completes()?;
                }
            }
            "issues" => self.issues(true)?,
            "holds" => self.issues(false)?,
            "sends" => {
                let (_, directive) = self.pending()?;
                if is_wanted(kind_of(directive), self.state.eviction, self.pinned) {
                    self.sends()?;
                }
            }
            "withdrawsHeld" | "withdrawsEviction" => {
                let directive_id = self.state.pending.map(|p| p.directive_id);
                self.accepted(PlacementCommand::Withdraw { directive_id })?;
            }
            "ordersRefresh" => {
                self.runners += 1;
                self.accepted(PlacementCommand::RequestRefresh {
                    runner_version: RunnerVersion::new(2, self.runners, 0),
                })?;
            }
            "requestsEviction" => {
                let scope = picked(step, &["scope", "end"]).and_then(Value::as_str);
                let scope = match scope.ok_or_else(|| bad("an eviction of nothing"))? {
                    "previous" => EvictionScope::Previous,
                    "whole" => EvictionScope::Placement,
                    other => return Err(bad(&format!("an eviction of {other}"))),
                };
                self.accepted(PlacementCommand::RequestEviction {
                    scope,
                    references: 0,
                })?;
            }
            "operatorRetries" | "restPasses" => {
                self.rested = self.state.stall.as_ref().map(|s| s.at);
            }
            "delayPasses" => self.delayed = self.state.waiting.map(|w| w.last),
            "declines" => {
                let for_room = said(&["byRoom", "flag"]);
                self.declines(for_room.ok_or_else(|| bad("a decline for nothing"))?)?;
            }
            "refuses" | "refusesForGood" => self.refuses()?,
            "completes" => self.completes()?,
            "losesTheAnswer" => {
                let (directive_id, _) = self.pending()?;
                self.now = Millis::new(self.now.get() + DEADLINE);
                self.accepted(PlacementCommand::RecordOutcomeUnknown { directive_id })?;
            }
            "answersLate" | "answersLateWith" => {
                let fate = fate(step.before()?)?;
                match (fate.as_str(), said(&["flag"]).unwrap_or(false)) {
                    ("nothingDone", true) => self.refuses()?,
                    ("nothingDone", false) => self.declines(false)?,
                    (end, _) => self.ended(end)?,
                }
            }
            "reads" => {
                let before = step.before()?;
                self.reads(before.read("look")?)?;
            }
            "losesTheBase" => self.loses_the_base()?,
            "reports" => {
                self.report += 1;
                self.room = step.after.bool("room")?;
            }
            "pinChanges" => {
                self.pinned = !self.pinned;
                self.pin_revision += u64::from(self.pinned);
            }
            "restarts" => {
                self.room = step.after.bool("room")?;
                self.restarts()?;
            }
            other => return Err(DriverError::UnknownAction(other.to_owned())),
        }
        // the pass that each of these kicks
        self.anchors = anchored(&self.inputs());
        Ok(())
    }

    fn observe(&self) -> Result<Observation, DriverError> {
        let s = &self.state;
        let capped = |n: u32| n.min(MAX_DECLINES);
        let mut o = Observation::default();
        o.set("phase", phase_text(s.phase));
        o.set("refresh", s.base.is_some() && s.wanted != s.base);
        o.set("previous", s.previous.is_some());
        o.set("scope", s.eviction.map_or(NONE, scope_text));
        let asked = s.pending.map(|p| kind_text(kind_of(p.directive)));
        o.set("asked", asked.unwrap_or(NONE));
        let pending = s.pending.map_or(NONE, |p| match p.outcome {
            PendingOutcome::Unknown { .. } => "unknown",
            PendingOutcome::InFlight if p.sent => "inFlight",
            PendingOutcome::InFlight => "held",
        });
        o.set("pending", pending);
        o.set("waits", s.waiting.is_some());
        let for_room = s.waiting.is_some_and(|w| w.reason.is_for_room());
        o.set("waits_for_room", for_room);
        o.set("declines", capped(s.waiting.map_or(0, |w| w.declines)));
        o.set("fruitless", capped(s.stall.as_ref().map_or(0, |s| s.tries)));
        o.set("eviction_refused", s.eviction_refused.is_some());
        o.set("plan", planned_text(self.planned().as_ref()));
        Ok(o)
    }
}

/// Replays `trace` with a fresh driver under rules `R`.
///
/// # Errors
/// See [`crate::replay::replay`].
pub fn replay<R: Rules>(
    entry: &crate::manifest::Entry,
    trace: &crate::itf::Trace,
) -> Result<crate::replay::Replayed, crate::replay::ReplayError> {
    crate::replay::replay(&mut PlacementDriver::<R>::default(), entry, trace)
}
