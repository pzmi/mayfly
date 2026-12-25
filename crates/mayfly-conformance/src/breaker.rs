//! The breaker driver (ver §6.2 item 3): `formal/breaker.qnt` against the real breaker policy
//! (`mayfly_control::breaker`), over attempts, registrations and a pool saved through the
//! control plane's one write path on the in-memory journal
//! ([`mayfly_testkit::failing::{FailingAttempts, attempt_stream}`]).
//!
//! # What is compared
//!
//! Per digest, `failures` (the attempts kept, with the tick each failed at) and `tripped`; per
//! attempt, `counted`: how many `AttemptFailureCounted` the pool ever recorded for it, against
//! the model's `g.counted`. Both are read from the pool's stream.
//!
//! # What is abstracted
//!
//! - A tick is half the window, as the model's `WINDOW = 2` has it.
//! - The model writes only the events P15 reads; the real streams hold every other one too. A
//!   model delivery hands the policy every event after the last it handled through the one the
//!   model names, so the events the model leaves out are delivered, and must count nothing.
//! - `receipts` is the store's, not compared: a redelivery that counted again shows in
//!   `counted`.
//! - `serves` is the whole way from a booted VM to a connected runner; `jobRead` reaches the
//!   registration only (the attempt's `JobBound` is not modelled: P15 does not read it).
//! - `hostDeclines` refuses a stage's two tries: `declined` for no room, then safe mode;
//!   `mixed` for a failed effect, then no room; `expired` for a failed effect, then a deadline
//!   passed before the start. `launchFails` answers `effect_failed`, `launchDeclined` safe mode
//!   and `launchUnheld` `launch_config_absent`; `launchOrphaned` answers the last in the epoch of
//!   a run that adopted the attempt since its config was issued. A stale epoch is not replayed: `tests/attempt/failures.rs` in
//!   `mayfly-control-domain` pins every reason.
//! - `verifyTimesOut` is the timeout of the first verification or, when a restart made that unknown
//!   already, another question that runs out: the event is then the question asked after it, which
//!   says so. `verifyCutOff`'s event is the adoption. `givesUp` leaves the last of the questions
//!   unanswered and gives the guest up; the retirement that follows stands for its one event. An
//!   attempt that goes on from there got the late answer first.
//! - `launchUnknown` answers `RunnerLaunchUnknown` and presumes the registration leaked.
//! - `quarantines` writes nothing in the model's log; the next delivery hands its events over.
//! - `graceOver`'s other reason is `guest_died`, `drainAsks`' is `drain`. The grace and the
//!   probe are the registration manager's (`mayfly-control`'s
//!   `tests/store/registration/job_end.rs` pins them).
//! - The ghost `g` but for `counted`, and the invariants, are Quint's.

use std::collections::BTreeSet;

use mayfly_control::breaker::BreakerPolicy;
use mayfly_control::delivery::Consumer;
use mayfly_control::store::NoNotifier;
use mayfly_control_domain::attempt::{
    AttemptCommand, AttemptEvent, DirectiveKind, Fact, RefusalReason, RetireReason,
};
use mayfly_control_domain::pool::PoolEvent;
use mayfly_domain::Millis;
use mayfly_testkit::clock::{FakeClock, SeededRng};
use mayfly_testkit::failing::{FailingAttempts, WINDOW, attempt_stream, image};
use mayfly_testkit::fleet::{EPOCH, FleetStore, T0};
use mayfly_testkit::journal::MemoryJournal;

use crate::itf::{State, Value};
use crate::replay::{Driver, DriverError, Observation, Step};

/// The model's threshold (`N`).
const THRESHOLD: u32 = 2;
/// The model's window, in ticks (`WINDOW`).
const WINDOW_TICKS: u64 = 2;
const ATTEMPTS: [u8; 3] = [1, 2, 3];
const DIGESTS: [u8; 2] = [1, 2];
/// Names of the observed fields, by digest and by attempt.
const FAILURES: [&str; 2] = ["failures_1", "failures_2"];
const TRIPPED: [&str; 2] = ["tripped_1", "tripped_2"];
const COUNTED: [&str; 3] = ["counted_1", "counted_2", "counted_3"];

/// The policy a driver runs: the real one, or a control's variant.
pub trait PolicyLike {
    /// The consumer over `store`.
    fn over(store: &FleetStore) -> impl Consumer;
}

/// The real [`BreakerPolicy`].
#[derive(Debug, Clone, Copy)]
pub struct Real;

impl PolicyLike for Real {
    fn over(store: &FleetStore) -> impl Consumer {
        BreakerPolicy::<MemoryJournal, FakeClock, SeededRng, NoNotifier>::new(store, EPOCH)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Progress {
    /// Events handled and acked.
    acked: usize,
    /// The model's `done`: how many of the events it writes were handled.
    done: usize,
}

/// The driver.
#[derive(Debug)]
pub struct BreakerDriver<P> {
    world: FailingAttempts,
    progress: [Progress; 3],
    /// Where in each stream a verification ran out, or a restart cut it off: the positions of the
    /// events that stand for `verifyTimesOut` and `verifyCutOff`.
    silences: [BTreeSet<usize>; 3],
    /// Attempts a job was read for: what the grace's reason depends on.
    jobs: BTreeSet<u8>,
    policy: std::marker::PhantomData<P>,
}

impl<P: PolicyLike> Default for BreakerDriver<P> {
    fn default() -> Self {
        Self {
            world: FailingAttempts::new(THRESHOLD),
            progress: [Progress::default(); 3],
            silences: std::array::from_fn(|_| BTreeSet::new()),
            jobs: BTreeSet::new(),
            policy: std::marker::PhantomData,
        }
    }
}

/// Whether the model writes this event: those whose order P15 reads, one per model step. A silent
/// guest's are known by their place instead (`silences`).
fn modelled(event: &AttemptEvent) -> bool {
    matches!(
        event,
        AttemptEvent::RunnerExited(_)
            | AttemptEvent::RunnerLaunchUnknown(_)
            // a launch's; a verification's is at a place of `silences`
            | AttemptEvent::DirectiveOutcomeUnknown(_)
            | AttemptEvent::RetirementRequested(_)
            | AttemptEvent::AttemptRetired(_)
            | AttemptEvent::GuestRejected(_)
            | AttemptEvent::VmVanished(_)
    )
}

fn bad(what: &str) -> DriverError {
    DriverError::BadRead(what.to_owned())
}

/// The value of `map` at integer `key`.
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

fn pick(step: &Step<'_>, name: &str) -> Result<u8, DriverError> {
    step.pick(name)?
        .as_int()
        .and_then(|n| u8::try_from(n).ok())
        .ok_or_else(|| DriverError::BadRead(format!("{name} is not a small integer")))
}

fn set_failures(o: &mut Observation, field: &'static str, mut failures: Vec<(i128, i128)>) {
    failures.sort_unstable();
    o.set(field, format!("{failures:?}"));
}

impl<P: PolicyLike> BreakerDriver<P> {
    fn deliver(&mut self, n: u8, acked: bool) -> Result<(), DriverError> {
        let index = usize::from(n) - 1;
        let progress = self.progress[index];
        let events = self.world.stream(&attempt_stream(u128::from(n)));
        let mut left = progress.done + 1;
        let mut through = None;
        let mut launching = false;
        for (position, event) in events.iter().enumerate() {
            let decoded = mayfly_control::store::decode_event::<AttemptEvent>(event)
                .map_err(|e| DriverError::Harness(format!("{e:?}")))?;
            if let AttemptEvent::DirectiveIssued(issued) = &decoded {
                launching = matches!(issued.kind, DirectiveKind::LaunchRunner { .. });
            }
            let stands = match &decoded {
                AttemptEvent::DirectiveOutcomeUnknown(_) if !launching => false,
                other => modelled(other),
            };
            let silence = self.silences[index].contains(&position);
            left -= usize::from(stands || silence);
            if left == 0 {
                through = Some(position);
                break;
            }
        }
        let through = through
            .ok_or_else(|| DriverError::Harness(format!("attempt {n} has no event left")))?;
        for event in &events[progress.acked..=through] {
            self.world
                .deliver(&P::over(&self.world.store), event)
                .map_err(|e| DriverError::Harness(e.code().to_owned()))?;
        }
        if acked {
            self.progress[index] = Progress {
                acked: through + 1,
                done: progress.done + 1,
            };
        }
        Ok(())
    }
}

impl<P: PolicyLike> Driver for BreakerDriver<P> {
    const MODEL: &'static str = "breaker";
    /// None: the picks say it all.
    const MODEL_READS: &'static [&'static str] = &[];

    fn expected(state: &State) -> Result<Observation, DriverError> {
        let var = |name: &str| {
            state
                .vars
                .get(name)
                .ok_or_else(|| DriverError::BadRead(format!("no variable {name}")))
        };
        let mut o = Observation::default();
        for (i, digest) in DIGESTS.into_iter().enumerate() {
            let breaker = at(var("breakers")?, digest)?;
            let Some(Value::Set(failures)) = breaker.field("failures") else {
                return Err(bad("a breaker has no failures"));
            };
            let int = |v: &Value, name: &str| {
                v.field(name)
                    .and_then(Value::as_int)
                    .ok_or_else(|| DriverError::BadRead(format!("a failure has no {name}")))
            };
            let failures = failures
                .iter()
                .map(|f| Ok((int(f, "attempt")?, int(f, "at")?)))
                .collect::<Result<Vec<_>, DriverError>>()?;
            set_failures(&mut o, FAILURES[i], failures);
            let tripped = breaker.field("tripped").and_then(Value::as_bool);
            o.set(TRIPPED[i], tripped.ok_or_else(|| bad("no tripped"))?);
        }
        let counted = var("g")?
            .field("counted")
            .ok_or_else(|| bad("no counted"))?;
        for (i, n) in ATTEMPTS.into_iter().enumerate() {
            let times = at(counted, n)?.as_int();
            o.set(COUNTED[i], times.ok_or_else(|| bad("counted"))?);
        }
        Ok(o)
    }

    fn apply(&mut self, step: &Step<'_>) -> Result<(), DriverError> {
        let action = step.action.rsplit("::").next().unwrap_or(step.action);
        if action == "init" || action == "tinit" {
            // every attempt runs image 1 but the third, whose image `init` picks
            let other = if action == "init" {
                pick(step, "other")?
            } else {
                1
            };
            for n in ATTEMPTS {
                self.world
                    .boot(u128::from(n), image(if n == 3 { other } else { 1 }));
            }
            return Ok(());
        }
        match action {
            "tick" => {
                self.world
                    .clock
                    .advance(Millis::new(WINDOW.get() / WINDOW_TICKS));
                return Ok(());
            }
            "operatorResets" => {
                self.world.reset(image(pick(step, "d")?));
                return Ok(());
            }
            _ => {}
        }
        let a = pick(step, "a")?;
        let n = u128::from(a);
        let refusals = match action {
            "hostDeclines" => match step.pick("by")?.as_str() {
                Some("declined") => [
                    RefusalReason::InsufficientResources,
                    RefusalReason::SafeMode,
                ],
                Some("mixed") => [
                    RefusalReason::EffectFailed,
                    RefusalReason::InsufficientResources,
                ],
                Some("expired") => [RefusalReason::EffectFailed, RefusalReason::DeadlineExpired],
                _ => return Err(bad("by is no answer of the host")),
            },
            _ => [RefusalReason::EffectFailed; 2],
        };
        let w = &mut self.world;
        match action {
            "serves" => w.serve(n),
            "stageFails" | "hostDeclines" => w.refuse_stage(n, refusals),
            "launchFails" => w.refuse_launch(n, RefusalReason::EffectFailed),
            "launchDeclined" => w.refuse_launch(n, RefusalReason::SafeMode),
            "launchUnheld" => w.refuse_launch(n, RefusalReason::LaunchConfigAbsent),
            "launchOrphaned" => w.orphan_launch(n),
            "launchUnknown" => w.lose_launch(n),
            "launchUnanswered" => w.leave_launch_unanswered(n),
            "launchCutOff" => w.cut_launch_off(n),
            "leakAsks" => w.ask(n, RetireReason::JitPresumedLeaked),
            "quarantines" => w.quarantine(n),
            "verifyTimesOut" | "verifyCutOff" => {
                if action == "verifyTimesOut" {
                    w.leave_guest_unanswered(n);
                } else {
                    w.cut_verification_off(n);
                }
                let last = w.stream(&attempt_stream(n)).len() - 1;
                self.silences[usize::from(a) - 1].insert(last);
            }
            "givesUp" => w.give_guest_up(n),
            "guestRejected" => w.reject_guest(n),
            "vmVanishes" => w.observe(n, Fact::VmAbsent),
            "runnerExits" => w.observe(n, Fact::RunnerExited { code: 1 }),
            "jobRead" => {
                w.read_job(n);
                self.jobs.insert(a);
            }
            "graceOver" => {
                let known = self.jobs.contains(&a);
                w.ask(
                    n,
                    if known {
                        RetireReason::GuestDied
                    } else {
                        RetireReason::VmStopped
                    },
                );
            }
            "drainAsks" => w.ask(n, RetireReason::Drain),
            "recoveryAsks" => w.ask(n, RetireReason::VmStopped),
            "withdraws" => w.attempt(n, AttemptCommand::WithdrawRetirement),
            "retires" => w.runner_removed(n),
            "vmSeenStopped" => w.observe(n, Fact::VmObservedStopped),
            "deliver" => self.deliver(a, true)?,
            "deliverUnacked" => self.deliver(a, false)?,
            other => return Err(DriverError::UnknownAction(other.to_owned())),
        }
        Ok(())
    }

    fn observe(&self) -> Result<Observation, DriverError> {
        let mut o = Observation::default();
        let tick = WINDOW.get() / WINDOW_TICKS;
        for (i, digest) in DIGESTS.into_iter().enumerate() {
            let breaker = self.world.breaker(&image(digest));
            let failures = breaker
                .failures
                .iter()
                .map(|f| {
                    let at = f.at.get().saturating_sub(T0.get()) / tick;
                    let attempt = i128::try_from(f.attempt_id.as_u128()).unwrap_or(-1);
                    (attempt, i128::from(at))
                })
                .collect();
            set_failures(&mut o, FAILURES[i], failures);
            o.set(TRIPPED[i], breaker.tripped_at.is_some());
        }
        let events = self.world.pool_events();
        for (i, n) in ATTEMPTS.into_iter().enumerate() {
            let times = events
                .iter()
                .filter(|e| {
                    matches!(e, PoolEvent::AttemptFailureCounted(f)
                        if f.attempt_id.as_u128() == u128::from(n))
                })
                .count();
            o.set(COUNTED[i], times);
        }
        Ok(o)
    }
}

/// Replays `trace` with a fresh driver of policy `P`.
///
/// # Errors
/// See [`crate::replay::replay`].
pub fn replay<P: PolicyLike>(
    entry: &crate::manifest::Entry,
    trace: &crate::itf::Trace,
) -> Result<crate::replay::Replayed, crate::replay::ReplayError> {
    crate::replay::replay(&mut BreakerDriver::<P>::default(), entry, trace)
}
