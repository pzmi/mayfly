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
//! - A started attempt is a preparing lease, one that worked a prepared one; `ends` releases the
//!   lease. A refusal is a new refusal revision on the lease, and a report the next report id.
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

fn text(v: &Value) -> Option<&str> {
    match v {
        Value::Str(text) => Some(text),
        _ => None,
    }
}

impl<P: Rules> Driver for PaceDriver<P> {
    const MODEL: &'static str = "pace";
    /// None: the picks say it all.
    const MODEL_READS: &'static [&'static str] = &[];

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
            let under_way = attempts.iter().any(|(id, a)| {
                a.field("pool").and_then(text) == Some(POOLS[i])
                    && a.field("phase").and_then(text) == Some("started")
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
            "starts" => {
                let n = attempt()?;
                let name = pool(text(step.pick("pool")?).ok_or_else(|| bad("pool"))?)?;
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
                        stage: RunnerStage::Preparing,
                        image: Some(ImageDigest::sample()),
                        refusal: None,
                        retiring: false,
                        prepared_at: None,
                    },
                );
            }
            "refused" => {
                self.revision += 1;
                let revision = self.revision;
                self.lease(attempt()?)?.refusal = Some(revision);
            }
            "works" => self.lease(attempt()?)?.stage = RunnerStage::Prepared,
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
