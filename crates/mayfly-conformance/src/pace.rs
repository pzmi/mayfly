//! The pace driver (ver §6.2 item 3): `formal/pace.qnt` against the real pass
//! ([`plan_pass`]), run after every step on the memory of the one before, over one host with the
//! model's leases.
//!
//! # What is compared
//!
//! Per pool: how many VMs a pass reserves for it (two at most, since it has two jobs more than VMs), how long its wait is, and when that ends. Also whether
//! the host is held for a report.
//!
//! # What is abstracted
//!
//! - A tick is 30 s. The model's `FIRST`, `MAX` and `QUIET` are 1, 4 and 10 ticks:
//!   [`mayfly_control_domain::pace`]'s constants, whose own tests pin them.
//! - A started attempt is a preparing lease, one that worked a prepared one, one whose runner was
//!   launched a listening one; `boots` is a start and a VM Prepared before the next pass. `ends`
//!   releases the lease. A refusal is a new refusal revision on the lease, of its launch once it is
//!   prepared, and a report the next report id. `firstTryRefused` is those three stimuli of attempt 1
//!   of pool "a", whatever the picks, with a pass after each.
//! - Each pool has two jobs more than VMs, on a host with room for all: only the refusals keep a
//!   pass from reserving, and only the pace keeps it to one VM.
//! - `known`, the pace's `held` and the ghosts are not compared; what they decide is.

use std::collections::BTreeMap;

use mayfly_control_domain::attempt::GuestOs;
use mayfly_control_domain::capacity::{CapacityPolicy, Footprint, ReportedCapacity};
use mayfly_control_domain::demand::Capacity;
use mayfly_control_domain::pace::Pace;
use mayfly_control_domain::pool::PoolMode;
use mayfly_control_domain::reconcile::{
    HostReport, HostTerms, HostView, LeaseView, Pass, PassCommand, PassInputs, PassMemory,
    PoolView, RunnerStage, ScaleSetView, Settings, plan_pass,
};
use mayfly_domain::{AttemptId, Epoch, HostId, ImageDigest, Millis, PoolName, Resources, Sample};

use crate::itf::{State, Value};
use crate::replay::{Driver, DriverError, Observation, Step};

/// One tick of the model.
pub const TICK: Millis = Millis::new(30_000);
/// The model's `QUIET`, in ticks.
const QUIET: i128 = 10;
/// The jobs each pool has beyond its VMs: more than one, so that a limit of one shows.
const JOBS_MORE: u32 = 2;
const START: Millis = Millis::new(1_700_000_000_000);
const GIB: u64 = 1 << 30;
const POOLS: [&str; 2] = ["a", "b"];
const HELD: &str = "held";
/// Names of the observed fields, by pool.
const RESERVES: [&str; 2] = ["reserves_a", "reserves_b"];
const WAIT: [&str; 2] = ["wait_a", "wait_b"];
const UNTIL: [&str; 2] = ["until_a", "until_b"];

/// The pass a driver runs: the real one, but where a control changes it.
pub trait Rules {
    /// One pass.
    fn pass(inputs: &PassInputs) -> Pass {
        plan_pass(inputs)
    }
}

/// The real pass.
#[derive(Debug, Clone, Copy)]
pub struct Real;

impl Rules for Real {}

/// The driver.
#[derive(Debug)]
pub struct PaceDriver<P> {
    now: Millis,
    report: u64,
    revision: u64,
    leases: BTreeMap<u128, LeaseView>,
    memory: PassMemory,
    /// The pools the last pass reserved for.
    reserved: Vec<PoolName>,
    rules: std::marker::PhantomData<P>,
}

fn bad(what: &str) -> DriverError {
    DriverError::BadRead(what.to_owned())
}

fn pool(name: &str) -> Result<PoolName, DriverError> {
    PoolName::new(name).map_err(|e| DriverError::Harness(e.to_string()))
}

const fn demand(waiting: u32) -> CapacityPolicy {
    CapacityPolicy::Demand { waiting }
}

const VM: Resources = Resources::new(GIB, GIB);

impl<P: Rules> Default for PaceDriver<P> {
    fn default() -> Self {
        Self {
            now: START,
            report: 1,
            revision: 0,
            leases: BTreeMap::new(),
            memory: PassMemory::default(),
            reserved: Vec::new(),
            rules: std::marker::PhantomData,
        }
    }
}

impl<P: Rules> PaceDriver<P> {
    fn inputs(&self) -> Result<PassInputs, DriverError> {
        let names = [pool(POOLS[0])?, pool(POOLS[1])?];
        let terms = HostTerms {
            revision: 1,
            open: true,
            max_running: 100,
        };
        let many = Resources::new(1_000 * GIB, 1_000 * GIB);
        let host = HostView {
            host_id: HostId::sample(),
            report: Some(HostReport {
                epoch: Epoch::FIRST,
                report_id: self.report,
                capacity: ReportedCapacity {
                    total: many,
                    foreign: Resources::new(0, 0),
                    base: Resources::new(0, 0),
                    vm_slots: 100,
                    foreign_vms: 0,
                    macos_guests: 2,
                    foreign_macos_guests: 0,
                },
            }),
            reserves: Resources::new(0, 0),
            admission_open: true,
            draining: false,
            terms: names.iter().map(|p| (p.clone(), terms)).collect(),
            placed: [(ImageDigest::sample(), None)].into_iter().collect(),
            leases: self.leases.values().cloned().collect(),
        };
        let jobs_of = |pool: &PoolName| {
            let vms = self.leases.values().filter(|l| l.pool == *pool).count();
            u32::try_from(vms)
                .unwrap_or(u32::MAX)
                .saturating_add(JOBS_MORE)
        };
        let view = |pool: &PoolName| PoolView {
            pool: pool.clone(),
            os: GuestOs::Linux,
            vm: VM,
            min_prepared: 0,
            mode: PoolMode::Active,
            image_pin: Some(ImageDigest::sample()),
            tripped: false,
            policy: demand,
            scale_set: Some(ScaleSetView {
                assigned: Some(jobs_of(pool)),
                capacity: Capacity::NONE,
                waiting: jobs_of(pool),
                active: true,
            }),
        };
        Ok(PassInputs {
            now: self.now,
            settings: Settings::default(),
            safe_mode: false,
            closed: false,
            hosts: vec![host],
            pools: names.iter().map(view).collect(),
            memory: self.memory.clone(),
        })
    }

    fn pass(&mut self) -> Result<(), DriverError> {
        let pass = P::pass(&self.inputs()?);
        self.memory = pass.memory;
        self.reserved = pass
            .commands
            .into_iter()
            .filter_map(|c| match c {
                PassCommand::ReserveSlot { pool, .. } => Some(pool),
                _ => None,
            })
            .collect();
        Ok(())
    }

    /// A VM of `name` that a pass reserved, as attempt `n`.
    fn starts(&mut self, n: u128, name: PoolName, stage: RunnerStage) -> Result<(), DriverError> {
        if !self.reserved.contains(&name) {
            return Err(DriverError::Harness(format!("no VM planned for {name}")));
        }
        self.leases.insert(
            n,
            LeaseView {
                attempt_id: AttemptId::from_u128(n),
                pool: name,
                holds: Footprint::vm(GuestOs::Linux, VM),
                quarantined: false,
                stage,
                image: Some(ImageDigest::sample()),
                refusal: None,
                launch_refusal: None,
                unanswered: false,
                launch_unanswered: false,
                waits_for_folder: false,
                takes_retirement: true,
                retiring: false,
                prepared_at: None,
            },
        );
        Ok(())
    }

    fn refused(&mut self, n: u128) -> Result<(), DriverError> {
        self.revision += 1;
        let revision = self.revision;
        let lease = self.lease(n)?;
        lease.unanswered = false;
        lease.refusal = Some(revision);
        if lease.stage == RunnerStage::Prepared {
            lease.launch_refusal = Some(revision);
        }
        Ok(())
    }

    fn lease(&mut self, n: u128) -> Result<&mut LeaseView, DriverError> {
        self.leases
            .get_mut(&n)
            .ok_or_else(|| DriverError::Harness(format!("no lease of {n}")))
    }
}

fn int(v: Option<&Value>, name: &str) -> Result<i128, DriverError> {
    v.and_then(Value::as_int)
        .ok_or_else(|| DriverError::BadRead(format!("no integer {name}")))
}

/// The stage of attempt `n` in the model's `attempts`: a VM still to become Prepared, or one that is.
fn stage_of(attempts: &Value, n: i128) -> Result<RunnerStage, DriverError> {
    let Value::Map(attempts) = attempts else {
        return Err(bad("attempts is no map"));
    };
    let attempt = attempts.iter().find(|(id, _)| id.as_int() == Some(n));
    let phase = attempt.and_then(|(_, a)| a.field("phase").and_then(text));
    match phase {
        Some("started") => Ok(RunnerStage::Preparing),
        Some("worked") => Ok(RunnerStage::Prepared),
        other => Err(bad(&format!("attempt {n} starts in no phase: {other:?}"))),
    }
}

fn text(v: &Value) -> Option<&str> {
    match v {
        Value::Str(text) => Some(text),
        _ => None,
    }
}

impl<P: Rules> Driver for PaceDriver<P> {
    const MODEL: &'static str = "pace";
    /// Which kind of VM `firstTryRefused` starts, which is no pick: the environment's choice, like
    /// the refusal. The picks say all else.
    const MODEL_READS: &'static [&'static str] = &["attempts"];

    fn expected(state: &State) -> Result<Observation, DriverError> {
        let var = |name: &str| {
            let var = state.vars.get(name);
            var.ok_or_else(|| DriverError::BadRead(format!("no variable {name}")))
        };
        let held = var("held")?.as_bool().ok_or_else(|| bad("held"))?;
        let now = int(Some(var("now")?), "now")?;
        let (Value::Map(paces), Value::Map(attempts)) = (var("paces")?, var("attempts")?) else {
            return Err(bad("paces or attempts is no map"));
        };
        let mut o = Observation::default();
        o.set(HELD, held);
        for (i, name) in POOLS.into_iter().enumerate() {
            let pace = paces
                .iter()
                .find(|(k, _)| text(k) == Some(name))
                .map(|(_, v)| v)
                .ok_or_else(|| bad("no pace of a pool"))?;
            let paced = pace.field("paced").and_then(Value::as_bool);
            let paced = paced.ok_or_else(|| bad("paced"))?;
            let until = int(pace.field("until"), "until")?;
            let set = |name: &str| match pace.field(name) {
                Some(Value::Set(items)) => Ok(items),
                _ => Err(bad(name)),
            };
            let known = set("known")?;
            let launch = pace.field("launch").and_then(Value::as_bool);
            let launch = launch.ok_or_else(|| bad("launch"))?;
            let under_way = attempts.iter().any(|(id, a)| {
                let phase = a.field("phase").and_then(text);
                a.field("pool").and_then(text) == Some(POOLS[i])
                    && (phase == Some("started") || (launch && phase == Some("worked")))
                    && a.field("silent").and_then(Value::as_bool) == Some(false)
                    && !known.contains(id)
            });
            let seen_held = int(pace.field("held"), "held")?;
            let once = int(pace.field("wait"), "wait")? == 0;
            let over = !paced || once || now - until.max(seen_held) >= QUIET;
            let vms = match (held, over) {
                (true, _) => 0,
                (false, true) => i128::from(JOBS_MORE),
                (false, false) => i128::from(!under_way && now >= until),
            };
            o.set(RESERVES[i], vms);
            o.set(WAIT[i], int(pace.field("wait"), "wait")?);
            o.set(UNTIL[i], if paced { until } else { -1 });
        }
        Ok(o)
    }

    fn apply(&mut self, step: &Step<'_>) -> Result<(), DriverError> {
        let action = step.action.rsplit("::").next().unwrap_or(step.action);
        let attempt = || {
            step.pick("a")?
                .as_int()
                .and_then(|n| u128::try_from(n).ok())
                .ok_or_else(|| bad("a is no attempt"))
        };
        match action {
            "init" | "tinit" => {}
            "starts" | "boots" => {
                let n = attempt()?;
                let name = pool(text(step.pick("pool")?).ok_or_else(|| bad("pool"))?)?;
                let stage = if action == "boots" {
                    RunnerStage::Prepared
                } else {
                    RunnerStage::Preparing
                };
                self.starts(n, name, stage)?;
            }
            "firstTryRefused" => {
                let stage = stage_of(step.after.read("attempts")?, 1)?;
                self.starts(1, pool(POOLS[0])?, stage)?;
                self.pass()?;
                self.refused(1)?;
                self.pass()?;
                self.report += 1;
            }
            "refused" => self.refused(attempt()?)?,
            "works" | "runs" => {
                let lease = self.lease(attempt()?)?;
                lease.unanswered = false;
                lease.stage = if action == "works" {
                    RunnerStage::Prepared
                } else {
                    RunnerStage::Listening
                };
            }
            "unanswered" => self.lease(attempt()?)?.unanswered = true,
            "ends" => {
                let n = attempt()?;
                let _ = self.lease(n)?;
                self.leases.remove(&n);
            }
            "reports" => self.report += 1,
            "passes" => {
                let ticks = step.pick("d")?.as_int();
                let ticks = ticks.and_then(|d| u64::try_from(d).ok());
                let ticks = ticks.ok_or_else(|| bad("d is no time"))?;
                self.now = Millis::new(self.now.get() + ticks * TICK.get());
            }
            "restarts" => self.memory = PassMemory::default(),
            other => return Err(DriverError::UnknownAction(other.to_owned())),
        }
        self.pass()
    }

    fn observe(&self) -> Result<Observation, DriverError> {
        let ticks = |t: Millis| i128::from(t.get() / TICK.get());
        let mut o = Observation::default();
        o.set(HELD, self.memory.held.contains_key(&HostId::sample()));
        for (i, name) in POOLS.into_iter().enumerate() {
            let name = pool(name)?;
            let pace: Option<&Pace> = self.memory.paces.get(&(HostId::sample(), name.clone()));
            let reserved = self.reserved.iter().filter(|p| **p == name).count();
            o.set(RESERVES[i], i128::try_from(reserved).unwrap_or(i128::MAX));
            o.set(WAIT[i], pace.map_or(0, |p| ticks(p.wait)));
            o.set(UNTIL[i], pace.map_or(-1, |p| ticks(p.until) - ticks(START)));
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
    crate::replay::replay(&mut PaceDriver::<P>::default(), entry, trace)
}
