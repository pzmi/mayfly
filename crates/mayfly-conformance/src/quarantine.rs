//! The quarantine driver (ver §6.2 item 3): `formal/quarantine.qnt` against the real quarantine
//! policy, its escalation, the watch over unknown effects, the run's listings, the inbox and the
//! operator's resolutions, over attempts and a host saved through the control plane's one write
//! path on the in-memory journal ([`mayfly_testkit::held::HeldAttempts`]).
//!
//! # What is compared
//!
//! Per attempt: its phase, since when its effect is of unknown outcome, its case (phase, opening
//! and level), how often the policy opened one, and whether the run's last listing proves its VM
//! absent. That a watch asks when the model's does is checked at its step.
//!
//! # What is abstracted
//!
//! - A tick is `T_u1`, two minutes; `T_q1` and `T_q2` are one and three ticks here. The real thresholds and
//!   pace are pinned by `mayfly-control-domain`'s `tests/quarantine/escalation.rs` and
//!   `tests/attempt/unknown.rs`.
//! - `appears` is the whole way to a running VM; the live effect is the guest's verification.
//! - A delivery hands the policy every event of the attempt from the first: a model delivery is
//!   of its quarantine, and the others must open nothing.
//! - `deletes` is the stop, when still due, and the delete, each answered.
//! - `releaseAsks` is the operator's refused release, then the ask the daemon makes for it.
//! - The model's memory of a run and its ghosts, but for `opens`, are not compared.

use mayfly_control::commands::CommandError;
use mayfly_control::delivery::ConsumerError;
use mayfly_control::quarantine::{Escalation, Resolution, resolve};
use mayfly_control::unknown::UnknownWatch;
use mayfly_control_domain::attempt::{Outcome, Phase, QuarantineReason, Reobserve};
use mayfly_control_domain::operations::quarantine::{
    CasePhase, Disposition, EscalateAfter, EscalationLevel, QuarantineCase, QuarantineCaseCommand,
    QuarantineCaseEvent,
};
use mayfly_domain::{AttemptId, Millis};
use mayfly_testkit::attempts::instance;
use mayfly_testkit::block_on;
use mayfly_testkit::fleet::{EPOCH, T0};
use mayfly_testkit::held::{HeldAttempts, OPERATOR};

use crate::itf::{State, Value};
use crate::replay::{Driver, DriverError, Observation, Step};

/// One tick of the model.
pub const TICK: Millis = Millis::new(120_000);
/// The model's `T_Q1` and `T_Q2`.
pub const AFTER: EscalateAfter = EscalateAfter {
    ticket: TICK,
    page: Millis::new(TICK.get() * 3),
};
const ATTEMPTS: [u8; 2] = [1, 2];
/// Names of the observed fields, by attempt.
const PHASE: [&str; 2] = ["phase_1", "phase_2"];
const UNKNOWN: [&str; 2] = ["unknown_since_1", "unknown_since_2"];
const CASE: [&str; 2] = ["case_1", "case_2"];
const OPENS: [&str; 2] = ["opens_1", "opens_2"];
const PROVEN: [&str; 2] = ["proven_1", "proven_2"];

/// The policies a driver runs: the real ones, but where a control changes one.
pub trait Rules {
    /// Delivers attempt `n`'s events to the quarantine policy.
    ///
    /// # Errors
    /// The policy's.
    fn deliver(kit: &mut HeldAttempts, n: u128) -> Result<(), ConsumerError> {
        kit.deliver(n)
    }

    /// One escalation pass.
    ///
    /// # Errors
    /// The pass's.
    fn escalate(kit: &mut HeldAttempts) -> Result<(), DriverError> {
        block_on(Escalation::new(kit.store(), EPOCH, AFTER).pass())
            .map(|_| ())
            .map_err(|e| DriverError::Harness(e.to_string()))
    }

    /// One pass of the watch: whether it asks for a listing.
    ///
    /// # Errors
    /// The pass's.
    fn watch(kit: &mut HeldAttempts, watch: &UnknownWatch) -> Result<bool, DriverError> {
        block_on(watch.pass(kit.store().journal(), kit.now()))
            .map(|watched| watched.ask)
            .map_err(|e| DriverError::Harness(e.to_string()))
    }
}

/// The real policies.
#[derive(Debug, Clone, Copy)]
pub struct Real;

impl Rules for Real {}

/// The driver.
#[derive(Debug)]
pub struct QuarantineDriver<P> {
    kit: HeldAttempts,
    watch: UnknownWatch,
    /// Cases an operator opened anew: not the policy's.
    reopened: [usize; 2],
    rules: std::marker::PhantomData<P>,
}

impl<P: Rules> Default for QuarantineDriver<P> {
    fn default() -> Self {
        Self {
            kit: HeldAttempts::new(),
            watch: UnknownWatch::new(Reobserve::default()),
            reopened: [0; 2],
            rules: std::marker::PhantomData,
        }
    }
}

fn bad(what: &str) -> DriverError {
    DriverError::BadRead(what.to_owned())
}

fn at(map: &Value, key: u8) -> Result<&Value, DriverError> {
    let Value::Map(pairs) = map else {
        return Err(bad("not a map"));
    };
    pairs
        .iter()
        .find(|(k, _)| k.as_int() == Some(i128::from(key)))
        .map(|(_, v)| v)
        .ok_or_else(|| DriverError::BadRead(format!("no key {key}")))
}

fn int(v: &Value, name: &str) -> Result<i128, DriverError> {
    v.field(name)
        .and_then(Value::as_int)
        .ok_or_else(|| DriverError::BadRead(format!("no integer {name}")))
}

fn text<'v>(v: &'v Value, name: &str) -> Result<&'v str, DriverError> {
    match v.field(name) {
        Some(Value::Str(text)) => Ok(text),
        _ => Err(DriverError::BadRead(format!("no string {name}"))),
    }
}

fn flag(v: &Value, name: &str) -> Result<bool, DriverError> {
    v.field(name)
        .and_then(Value::as_bool)
        .ok_or_else(|| DriverError::BadRead(format!("no boolean {name}")))
}

/// The tick of an instant of the kit, `-1` for none.
fn tick_of(at: Option<Millis>) -> i128 {
    at.map_or(-1, |at| {
        i128::from(at.get().saturating_sub(T0.get()) / TICK.get())
    })
}

impl<P: Rules> QuarantineDriver<P> {
    fn resolve(&self, n: u128, resolution: Resolution) -> Result<(), CommandError> {
        block_on(resolve(
            self.kit.store(),
            &self.kit.inventories,
            AttemptId::from_u128(n),
            resolution,
            OPERATOR,
            EPOCH,
        ))
    }

    fn resolved(&self, n: u128, resolution: Resolution) -> Result<(), DriverError> {
        self.resolve(n, resolution)
            .map_err(|e| DriverError::Harness(format!("{resolution:?} of {n}: {e:?}")))
    }

    /// The release of `n`, which must be refused.
    fn release_refused(&self, n: u128) -> Result<(), DriverError> {
        match self.resolve(n, Resolution::Release) {
            Err(CommandError::Refused(_)) => Ok(()),
            other => Err(DriverError::Harness(format!("release of {n}: {other:?}"))),
        }
    }
}

impl<P: Rules> Driver for QuarantineDriver<P> {
    const MODEL: &'static str = "quarantine";
    /// None: the picks say it all.
    const MODEL_READS: &'static [&'static str] = &[];

    fn expected(state: &State) -> Result<Observation, DriverError> {
        let var = |name: &str| {
            state
                .vars
                .get(name)
                .ok_or_else(|| DriverError::BadRead(format!("no variable {name}")))
        };
        let listing = var("listing")?;
        let Some(Value::Set(listed)) = listing.field("vms") else {
            return Err(bad("a listing has no vms"));
        };
        let opens = var("g")?.field("opens").ok_or_else(|| bad("no opens"))?;
        let mut o = Observation::default();
        for (i, n) in ATTEMPTS.into_iter().enumerate() {
            let attempt = at(var("attempts")?, n)?;
            let case = at(var("cases")?, n)?;
            o.set(PHASE[i], text(attempt, "phase")?);
            o.set(UNKNOWN[i], int(attempt, "unknownSince")?);
            let (phase, opened_at) = (text(case, "phase")?, int(case, "openedAt")?);
            o.set(
                CASE[i],
                format!("{phase}/{opened_at}/{}", int(case, "level")?),
            );
            let times = at(opens, n)?.as_int();
            o.set(OPENS[i], times.ok_or_else(|| bad("opens"))?);
            let proven = phase != "none"
                && flag(listing, "got")?
                && flag(listing, "complete")?
                && int(listing, "askedAt")? > opened_at
                && !listed.iter().any(|v| v.as_int() == Some(i128::from(n)));
            o.set(PROVEN[i], proven);
        }
        Ok(o)
    }

    fn apply(&mut self, step: &Step<'_>) -> Result<(), DriverError> {
        let action = step.action.rsplit("::").next().unwrap_or(step.action);
        match action {
            "init" | "tinit" => return Ok(()),
            "tick" => {
                self.kit.pass_time(TICK);
                return Ok(());
            }
            "lists" => {
                let complete = step.pick("complete")?.as_bool();
                let complete = complete.ok_or_else(|| bad("complete"))?;
                self.kit.answer_the_ask(complete);
                return Ok(());
            }
            "restarts" => {
                self.kit.restart();
                self.watch = UnknownWatch::new(Reobserve::default());
                return Ok(());
            }
            "escalates" => return P::escalate(&mut self.kit),
            "watches" => {
                if !P::watch(&mut self.kit, &self.watch)? {
                    return Err(DriverError::Harness("the watch did not ask".to_owned()));
                }
                self.kit.ask();
                return Ok(());
            }
            _ => {}
        }
        let a = step
            .pick("a")?
            .as_int()
            .and_then(|n| u8::try_from(n).ok())
            .ok_or_else(|| bad("a is not a small integer"))?;
        let n = u128::from(a);
        match action {
            "appears" => self.kit.appear(n),
            "effectUnknown" => {
                self.kit.lose_the_answer(n);
            }
            "answers" => self.kit.answer_late(n),
            "quarantined" => self.kit.quarantine(n, QuarantineReason::ForensicRetention),
            "vmVanishes" => self.kit.vanish(n),
            // no remaining home lists it: it leaves the listings, wherever its VM is
            "abandons" => {
                self.kit.abandon(n);
                self.kit.vanish(n);
            }
            "deletes" => {
                self.kit.work_off(n);
            }
            // the policy is delivered the abandonment
            "givesUp" => P::deliver(&mut self.kit, n)
                .map_err(|e| DriverError::Harness(e.code().to_owned()))?,
            "deliver" => P::deliver(&mut self.kit, n)
                .map_err(|e| DriverError::Harness(e.code().to_owned()))?,
            "releases" => self.resolved(n, Resolution::Release)?,
            "releaseAsks" => {
                self.release_refused(n)?;
                self.kit.ask();
            }
            "keeps" => self.resolved(n, Resolution::Keep)?,
            "deleteAsked" | "deleteFinished" => self.resolved(n, Resolution::Delete)?,
            "deleteCutOff" => self.kit.world.save::<QuarantineCase>(
                &instance(n),
                OPERATOR,
                QuarantineCaseCommand::ResolveCase {
                    disposition: Disposition::DeleteWithProof,
                    absence: None,
                },
            ),
            // a kept case opens anew for whatever is asked of it next: a release, refused
            "reopens" => {
                self.release_refused(n)?;
                self.reopened[usize::from(a) - 1] += 1;
            }
            other => return Err(DriverError::UnknownAction(other.to_owned())),
        }
        Ok(())
    }

    fn observe(&self) -> Result<Observation, DriverError> {
        let mut o = Observation::default();
        for (i, n) in ATTEMPTS.into_iter().map(u128::from).enumerate() {
            let attempt = self.kit.attempt(n);
            o.set(
                PHASE[i],
                match attempt.phase {
                    Phase::NotStarted | Phase::Reserved => "reserved",
                    Phase::Quarantined { .. } => "held",
                    Phase::Retiring | Phase::Deleting => "retiring",
                    Phase::Deleted | Phase::Lost | Phase::Closed => "gone",
                    Phase::Cloning
                    | Phase::Booting
                    | Phase::Verifying
                    | Phase::Prepared
                    | Phase::Activating
                    | Phase::Listening
                    | Phase::Busy
                    | Phase::Finished
                    | Phase::Backoff { .. } => "live",
                },
            );
            let since = attempt.pending.and_then(|p| match p.outcome {
                Outcome::Unknown { since } => Some(since),
                Outcome::InFlight => None,
            });
            o.set(UNKNOWN[i], tick_of(since));
            let case = self.kit.case(n);
            let phase = match case.phase {
                CasePhase::NotOpened => "none",
                CasePhase::Open | CasePhase::Inspected => "open",
                CasePhase::Resolved(Disposition::DeleteWithProof) => "delete",
                CasePhase::Resolved(Disposition::ReleasedObservedAbsent) => "released",
                CasePhase::Resolved(Disposition::Keep) => "keep",
                CasePhase::Resolved(Disposition::GivenUp) => "given_up",
            };
            let level = match case.escalation {
                None => 0,
                Some(EscalationLevel::Ticket) => 1,
                Some(EscalationLevel::Page) => 2,
            };
            let opened_at = case.case.as_ref().map(|c| c.opened_at);
            o.set(CASE[i], format!("{phase}/{}/{level}", tick_of(opened_at)));
            let opened = self
                .kit
                .case_events(n)
                .iter()
                .filter(|e| matches!(e, QuarantineCaseEvent::QuarantineCaseOpened(_)))
                .count();
            o.set(OPENS[i], opened - self.reopened[i]);
            let proven = match (opened_at, &attempt.identity) {
                (Some(opened_at), Some(identity)) => self
                    .kit
                    .inventories
                    .absent_since(&identity.vm_name.to_string(), opened_at)
                    .is_ok(),
                _ => false,
            };
            o.set(PROVEN[i], proven);
        }
        Ok(o)
    }
}

/// Replays `trace` with a fresh driver under rules `P`.
///
/// # Errors
/// See [`crate::replay::replay`].
pub fn replay<P: Rules>(
    entry: &crate::manifest::Entry,
    trace: &crate::itf::Trace,
) -> Result<crate::replay::Replayed, crate::replay::ReplayError> {
    crate::replay::replay(&mut QuarantineDriver::<P>::default(), entry, trace)
}
