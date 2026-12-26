//! The capacity policy (plan §9, ADR 0024): pure arithmetic over the data plane's last
//! capacity report and the `Host`'s leases. The data plane accounts for and enforces the host's
//! resources; this module only decides what the control plane **allocates** within what was
//! reported, and what each pool's scale set is told it may run.
//!
//! - [`admissible`]: what a report admits before any lease: its totals minus foreign
//!   consumption, our own non-VM use (image bases) and the operator's reserves, the VM slots
//!   foreign VMs leave, and G3's two macOS guests minus the foreign ones.
//! - [`fit`]: whether a demand fits that limit on top of what the leases already hold. `Host`
//!   decides `ReserveSlot` with it, and [`plan`] carves with it, so the two never disagree.
//! - [`plan`]: the per-host [`CapacityReport`] (admissible, allocated, quarantined holds, free,
//!   and per pool the live runners, carve-out, deliverable and `reported_max`) and the
//!   reservations the reconciler may ask the `Host` for.
//!
//! The model is `formal/scheduling.qnt` (`planOf`, `fitsReport`); its invariants and the tests
//! that pin them here: admitted within every reported limit (I03,
//! `tests/capacity.rs::should_admit_within_every_reported_limit_when_inputs_are_random`), at most
//! two macOS guests (`should_never_admit_a_third_macos_guest_when_inputs_are_random`), nothing
//! while admission is closed (I08, I26,
//! `should_admit_nothing_and_report_live_runners_when_admission_is_closed`), quarantined leases
//! held (I28, `should_hold_quarantined_capacity_when_inputs_are_random`), the carve-outs fit the
//! host together (I07, I24, `should_fit_every_carve_out_together_when_inputs_are_random`) and
//! more foreign consumption never admits more, in total or to any pool
//! (`should_never_admit_more_when_foreign_consumption_grows`,
//! `should_carve_no_pool_more_when_foreign_consumption_grows_and_inputs_are_random`).

use mayfly_domain::{PoolName, Resources};
use serde::{Deserialize, Serialize};

use crate::attempt::GuestOs;

/// G3: at most two running macOS guests per host, foreign ones included, whatever a report
/// says.
pub const MACOS_GUESTS_MAX: u32 = 2;

/// The content of the data plane's `CapacityReported` (ADR 0024), as `Host` applies it: the
/// ledger's totals and the consumption that is not one of our leases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReportedCapacity {
    /// What the ledger may give VMs on this host (after its own headroom).
    pub total: Resources,
    /// External consumption: what foreign VMs and processes use.
    pub foreign: Resources,
    /// Our own use outside any VM: image bases and pulls in flight.
    pub base: Resources,
    /// The host's VM slots.
    pub vm_slots: u32,
    /// Slots held by foreign VMs.
    pub foreign_vms: u32,
    /// The macOS-guest slots the host offers (at most [`MACOS_GUESTS_MAX`] count).
    pub macos_guests: u32,
    /// Running foreign macOS guests.
    pub foreign_macos_guests: u32,
}

/// A point in the four dimensions admission counts: memory and disk, VM slots and macOS-guest
/// slots. Used for limits, allocations and demands alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Footprint {
    /// Memory and disk.
    pub resources: Resources,
    /// VM slots.
    pub vms: u32,
    /// macOS-guest slots.
    pub macos_guests: u32,
}

impl Footprint {
    /// Nothing.
    pub const ZERO: Self = Self {
        resources: Resources::new(0, 0),
        vms: 0,
        macos_guests: 0,
    };

    /// One VM of `os` with `resources`: a slot, and a macOS-guest slot for macOS.
    #[must_use]
    pub const fn vm(os: GuestOs, resources: Resources) -> Self {
        Self {
            resources,
            vms: 1,
            macos_guests: match os {
                GuestOs::Macos => 1,
                GuestOs::Linux => 0,
            },
        }
    }

    /// The sum, saturating on every dimension (capacity arithmetic never wraps).
    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            resources: Resources::new(
                self.resources
                    .memory_bytes
                    .saturating_add(other.resources.memory_bytes),
                self.resources
                    .disk_bytes
                    .saturating_add(other.resources.disk_bytes),
            ),
            vms: self.vms.saturating_add(other.vms),
            macos_guests: self.macos_guests.saturating_add(other.macos_guests),
        }
    }

    /// The difference, floored at zero on every dimension.
    #[must_use]
    pub const fn saturating_sub(self, other: Self) -> Self {
        Self {
            resources: Resources::new(
                self.resources
                    .memory_bytes
                    .saturating_sub(other.resources.memory_bytes),
                self.resources
                    .disk_bytes
                    .saturating_sub(other.resources.disk_bytes),
            ),
            vms: self.vms.saturating_sub(other.vms),
            macos_guests: self.macos_guests.saturating_sub(other.macos_guests),
        }
    }

    /// Whether every dimension is within `limit`.
    #[must_use]
    pub const fn fits_within(self, limit: Self) -> bool {
        first_exceeded(self, limit).is_none()
    }
}

/// A dimension of admission, named in a refusal and an explanation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dimension {
    /// VM slots.
    VmSlots,
    /// macOS-guest slots (G3).
    MacosGuests,
    /// Memory.
    Memory,
    /// Disk.
    Disk,
}

impl Dimension {
    /// Its `snake_case` code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::VmSlots => "vm_slots",
            Self::MacosGuests => "macos_guests",
            Self::Memory => "memory",
            Self::Disk => "disk",
        }
    }
}

impl Footprint {
    /// Its amount in `dimension`.
    #[must_use]
    pub const fn of(self, dimension: Dimension) -> u64 {
        match dimension {
            Dimension::VmSlots => self.vms as u64,
            Dimension::MacosGuests => self.macos_guests as u64,
            Dimension::Memory => self.resources.memory_bytes,
            Dimension::Disk => self.resources.disk_bytes,
        }
    }
}

/// The first dimension (in [`Dimension`] order) on which `amount` exceeds `limit`.
const fn first_exceeded(amount: Footprint, limit: Footprint) -> Option<Dimension> {
    if amount.vms > limit.vms {
        Some(Dimension::VmSlots)
    } else if amount.macos_guests > limit.macos_guests {
        Some(Dimension::MacosGuests)
    } else if amount.resources.memory_bytes > limit.resources.memory_bytes {
        Some(Dimension::Memory)
    } else if amount.resources.disk_bytes > limit.resources.disk_bytes {
        Some(Dimension::Disk)
    } else {
        None
    }
}

/// What `report` admits before any lease: totals minus foreign consumption, our non-VM use and
/// the operator's `reserves`; slots minus foreign VMs; G3's macOS guests (never more than
/// [`MACOS_GUESTS_MAX`], whatever the report says) minus foreign guests. Every subtraction floors
/// at zero, so more external consumption never admits more (`formal/scheduling.qnt`'s
/// `externalConsumptionShrinksAdmissible`).
#[must_use]
pub const fn admissible(report: &ReportedCapacity, reserves: Resources) -> Footprint {
    let consumed = Footprint {
        resources: Resources::new(
            report
                .foreign
                .memory_bytes
                .saturating_add(report.base.memory_bytes)
                .saturating_add(reserves.memory_bytes),
            report
                .foreign
                .disk_bytes
                .saturating_add(report.base.disk_bytes)
                .saturating_add(reserves.disk_bytes),
        ),
        vms: report.foreign_vms,
        macos_guests: report.foreign_macos_guests,
    };
    let macos = if report.macos_guests < MACOS_GUESTS_MAX {
        report.macos_guests
    } else {
        MACOS_GUESTS_MAX
    };
    Footprint {
        resources: report.total,
        vms: report.vm_slots,
        macos_guests: macos,
    }
    .saturating_sub(consumed)
}

/// Whether `demand` fits `limit` on top of `allocated`, on every dimension the demand uses; the
/// first dimension that does not, otherwise.
///
/// A dimension the demand does not use is not checked: a Linux VM is admitted while the
/// macOS-guest slots are over-allocated because a newer report shrank them, since it takes
/// none of them. A dimension it uses must hold `allocated + demand` within the limit, so an
/// over-allocated dimension admits nothing more of it (pinned by
/// `tests/host/rules.rs::should_admit_a_linux_vm_when_a_newer_report_shrank_the_macos_slots`).
///
/// # Errors
/// The first [`Dimension`] (in its order) on which the demand does not fit.
pub const fn fit(
    limit: Footprint,
    allocated: Footprint,
    demand: Footprint,
) -> Result<(), Dimension> {
    const fn exceeds(allocated: u64, demand: u64, limit: u64) -> bool {
        demand > 0 && allocated.saturating_add(demand) > limit
    }
    if exceeds(allocated.vms as u64, demand.vms as u64, limit.vms as u64) {
        Err(Dimension::VmSlots)
    } else if exceeds(
        allocated.macos_guests as u64,
        demand.macos_guests as u64,
        limit.macos_guests as u64,
    ) {
        Err(Dimension::MacosGuests)
    } else if exceeds(
        allocated.resources.memory_bytes,
        demand.resources.memory_bytes,
        limit.resources.memory_bytes,
    ) {
        Err(Dimension::Memory)
    } else if exceeds(
        allocated.resources.disk_bytes,
        demand.resources.disk_bytes,
        limit.resources.disk_bytes,
    ) {
        Err(Dimension::Disk)
    } else {
        Ok(())
    }
}

/// One lease as the policy sees it: its pool, what it holds, and whether it is quarantined
/// (held, never a runner).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseInput {
    /// The pool it was reserved for.
    pub pool: PoolName,
    /// What it holds now (a stopped quarantined lease holds disk and slots only).
    pub holds: Footprint,
    /// Quarantined: it counts against capacity and its pool's `max_running`, and is no runner.
    pub quarantined: bool,
}

/// What a pool keeps ahead of the pools after it, and how far it is carved: the operator's
/// `capacity_policy` of the pool (ADR 0069, DEC-06). The model is `formal/scheduling.qnt`'s
/// `countsOf` (a pool's `cap`) with `carveCounts`, and `demandShape` (`EXACT`, `DEMAND`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CapacityPolicy {
    /// Keep the pool's whole `max_running` headroom of its VMs (KER-05D), and carve it up to that
    /// headroom. Safe whatever GitHub does with `maxCapacity`; the default.
    #[default]
    Exact,
    /// Keep, and carve, only for the VMs the pool waits for, at most its headroom: a later pool
    /// may run beside an idle one (the 13 GiB case). Correct only if a pool carved nothing still
    /// learns of its jobs, and public evidence says it does not: GitHub assigns nothing to a
    /// scale set advertising `maxCapacity` 0, so `totalAssignedJobs` stays 0
    /// (`doc/github-scaleset.md` §5, maintainer-stated and server-observed). A pool carved
    /// nothing never sees its job and starves (`formal/scheduling.qnt`'s
    /// `demandStarvesWhenDemandIsInvisibleTest`); experimental, opt-in only (ADR 0069, amended
    /// 2026-11-11).
    Demand {
        /// The new VMs the pool waits for, not capped by its carve-out (a capped count would
        /// feed back: carved nothing, told nothing): its trusted jobs that wait
        /// beyond its idle runners (CP-11), plus its `min_prepared` deficit.
        waiting: u32,
    },
}

/// One pool's admission inputs: its applied terms on the host, its VM shape, its capacity
/// policy, and how many new attempts the reconciler wants for it (demand plus the
/// `min_prepared` deficit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolInput {
    /// The pool.
    pub pool: PoolName,
    /// Its guest OS.
    pub os: GuestOs,
    /// What one of its VMs needs.
    pub vm: Resources,
    /// Whether its terms on this host are open.
    pub open: bool,
    /// Its `max_running` on this host.
    pub max_running: u32,
    /// New attempts wanted now.
    pub wanted: u32,
    /// What it keeps ahead of later pools, and how far it is carved.
    pub policy: CapacityPolicy,
}

/// Everything [`plan`] reads: plain data, so the policy is a pure function of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanInputs {
    /// The last capacity report the host applied, if any.
    pub report: Option<ReportedCapacity>,
    /// The operator's reserves.
    pub reserves: Resources,
    /// Whether the host's gate is open: no drain, no closed cause.
    pub admission_open: bool,
    /// Every live lease (reserved, activated, quarantined).
    pub leases: Vec<LeaseInput>,
    /// The pools served.
    pub pools: Vec<PoolInput>,
}

/// Why a pool is given no new reservation (`AdmissionExplain`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldReason {
    /// No capacity report has been applied: nothing is allocated blind.
    NoReport,
    /// The host's gate is closed (drain, low disk, recovery, ...).
    AdmissionClosed,
    /// The pool's terms are closed (paused, draining, breaker tripped, no pin).
    TermsClosed,
    /// The pool runs `max_running` attempts.
    PoolFull,
    /// The pool's policy is [`CapacityPolicy::Demand`] and it waits for nothing more.
    NoDemand,
    /// Quarantined leases consume what the pool would need (I28, ADR 0025).
    QuarantineHeld,
    /// The host's free capacity does not fit one more VM of the pool.
    NoCapacity(Dimension),
}

/// What the policy says to do for a pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanDecision {
    /// Ask the `Host` for one `ReserveSlot` of this shape.
    Reserve {
        /// The pool.
        pool: PoolName,
        /// Its guest OS.
        os: GuestOs,
        /// What the VM needs.
        resources: Resources,
    },
    /// The pool wanted more and gets nothing now.
    Hold {
        /// The pool.
        pool: PoolName,
        /// Why.
        reason: HoldReason,
    },
}

/// One pool's line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolCapacity {
    /// The pool.
    pub pool: PoolName,
    /// Its live, unquarantined leases: runners it has or is preparing.
    pub runners: u32,
    /// Its quarantined leases.
    pub quarantined: u32,
    /// New VMs of the pool the free capacity can hold, after the pools before it.
    pub carve_out: u32,
    /// Runners it can deliver: `runners + carve_out`.
    pub deliverable: u32,
    /// The `maxCapacity` for its scale set: its deliverable while admission is open, only its
    /// runners while it is closed (OD15).
    pub reported_max: u32,
    /// Why the carve-out is zero, when it is.
    pub hold: Option<HoldReason>,
}

/// The policy's view of one host (plan §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapacityReport {
    /// What the last report admits before any lease ([`admissible`]); zero without a report.
    pub admissible: Footprint,
    /// What every live lease holds, quarantined ones included.
    pub allocated: Footprint,
    /// What quarantined leases hold (part of `allocated`).
    pub quarantined: Footprint,
    /// `admissible − allocated`, floored at zero.
    pub free: Footprint,
    /// One line per pool, in name order.
    pub pools: Vec<PoolCapacity>,
}

/// How many VMs of `vm` fit `free`, at most `cap`.
fn fit_count(free: Footprint, vm: Footprint, cap: u32) -> u32 {
    let mut n = cap.min(free.vms);
    if vm.macos_guests > 0 {
        n = n.min(free.macos_guests);
    }
    if let Some(by_memory) = free
        .resources
        .memory_bytes
        .checked_div(vm.resources.memory_bytes)
    {
        n = n.min(u32::try_from(by_memory).unwrap_or(u32::MAX));
    }
    if let Some(by_disk) = free
        .resources
        .disk_bytes
        .checked_div(vm.resources.disk_bytes)
    {
        n = n.min(u32::try_from(by_disk).unwrap_or(u32::MAX));
    }
    n
}

/// `vm` times `n`, saturating.
fn times(vm: Footprint, n: u32) -> Footprint {
    Footprint {
        resources: Resources::new(
            vm.resources.memory_bytes.saturating_mul(u64::from(n)),
            vm.resources.disk_bytes.saturating_mul(u64::from(n)),
        ),
        vms: vm.vms.saturating_mul(n),
        macos_guests: vm.macos_guests.saturating_mul(n),
    }
}

/// The capacity policy of one host: what is admissible, allocated and free, each pool's
/// carve-out, deliverable and `reported_max`, and the reservations to ask for.
///
/// Pools are served in name order (duplicates after the first are ignored): each is carved as
/// many VMs as fit the free capacity less what the open pools before it keep, up to its
/// `max_running` headroom, where live and quarantined leases both count. Admission order is a
/// deliberate v0.x simplicity (the same order as `formal/scheduling.qnt`'s `planOf`); an
/// operator balances pools with `max_running`.
///
/// An open pool keeps ahead of the pools after it room for its headroom of its VMs, whatever it
/// was carved, and for each of its quarantined places only what its quarantined leases do not
/// already hold ([`kept_ahead_of`], KER-05D, ADR 0069). The keep never depends on the free
/// capacity: handing a later pool what an earlier one could not use made the carve
/// non-monotone (KER-05H): a smaller free capacity that no longer fit one large VM of the first
/// pool let a later pool of small VMs take several, so more foreign consumption carved more
/// (pinned by `tests/capacity.rs::should_carve_no_more_when_foreign_use_leaves_a_large_vm_unfit`
/// and, pool by pool,
/// `should_carve_no_pool_more_when_foreign_consumption_grows_and_inputs_are_random`). Its price
/// is that a later pool may stay empty beside room the earlier pool cannot use; no policy that
/// carves the earlier pool first, fits the carve-outs together and never carves a pool more
/// for less free capacity can carve the later pool more (doc/domain-model.md §6.3.1, checked by
/// `formal/scheduling.qnt`'s `carvePoliciesTest`). Releasing a quarantined lease frees what it
/// holds and grows its pool's keep by at most that, so it never carves any pool less (pinned by
/// `should_carve_no_less_when_a_quarantine_of_an_earlier_pool_is_released` and
/// `should_carve_no_pool_less_when_a_quarantined_lease_is_released_and_inputs_are_random`).
/// KER-05H kept a whole VM per quarantined place, the quarantined lease's own holds a second
/// time; every pool is carved at least what that keep carved (pinned by
/// `should_carve_every_pool_at_least_the_whole_place_keep_when_inputs_are_random`). The model
/// checks the carve over both orders of a larger and a smaller VM (`formal/scheduling.qnt`'s
/// `carveMonotone`).
///
/// A pool whose terms or host gate are closed is carved nothing, keeps nothing and reports only
/// its runners. A reservation decision is never more than the carve-out, so the `Host` admits
/// every one of them (`formal/scheduling.qnt`'s `carveOutAdmissible`).
///
/// A pool whose policy is [`CapacityPolicy::Demand`] has its headroom cut to the VMs it waits
/// for: it is carved, and keeps ahead of later pools, only for them, and what it keeps for its
/// quarantined places is unchanged (DEC-06, ADR 0069). For a fixed `waiting` this is the keep
/// above over a smaller headroom, so every property above holds pool by pool (pinned by
/// `tests/capacity.rs::should_fit_and_stay_monotone_when_pools_mix_policies_and_inputs_are_random`
/// and `should_carve_no_pool_less_when_a_quarantine_is_released_and_pools_mix_policies`), and a
/// later pool is never carved less than under [`CapacityPolicy::Exact`]
/// (`should_carve_later_pools_at_least_exact_when_earlier_pools_keep_only_for_demand`).
#[must_use]
pub fn plan(inputs: &PlanInputs) -> (CapacityReport, Vec<PlanDecision>) {
    let admissible_now = inputs
        .report
        .as_ref()
        .map_or(Footprint::ZERO, |r| admissible(r, inputs.reserves));
    let allocated = inputs
        .leases
        .iter()
        .fold(Footprint::ZERO, |sum, l| sum.saturating_add(l.holds));
    let quarantined = inputs
        .leases
        .iter()
        .filter(|l| l.quarantined)
        .fold(Footprint::ZERO, |sum, l| sum.saturating_add(l.holds));
    let free = admissible_now.saturating_sub(allocated);

    let mut pools: Vec<&PoolInput> = inputs.pools.iter().collect();
    pools.sort_by(|a, b| a.pool.cmp(&b.pool));
    pools.dedup_by(|a, b| a.pool == b.pool);

    let mut kept_ahead = Footprint::ZERO;
    let mut lines = Vec::with_capacity(pools.len());
    let mut decisions = Vec::new();
    for pool in pools {
        let runners = count(&inputs.leases, &pool.pool, false);
        let held = count(&inputs.leases, &pool.pool, true);
        let exact_headroom = pool
            .max_running
            .saturating_sub(runners.saturating_add(held));
        let headroom = match pool.policy {
            CapacityPolicy::Exact => exact_headroom,
            CapacityPolicy::Demand { waiting } => exact_headroom.min(waiting),
        };
        let uncalled = exact_headroom.saturating_sub(headroom);
        let vm = Footprint::vm(pool.os, pool.vm);
        let open = inputs.report.is_some() && inputs.admission_open && pool.open;
        let available = free.saturating_sub(kept_ahead);
        let carve_out = if open {
            fit_count(available, vm, headroom)
        } else {
            0
        };
        if open {
            let room = pool
                .max_running
                .saturating_sub(runners)
                .saturating_sub(uncalled);
            let owed = owed_by_quarantine(&inputs.leases, &pool.pool, vm);
            kept_ahead = kept_ahead.saturating_add(kept_ahead_of(vm, headroom, room, owed));
        }
        let remaining = available.saturating_sub(times(vm, carve_out));
        let reason = hold_reason(
            inputs,
            pool,
            held,
            headroom.saturating_sub(carve_out),
            remaining,
            quarantined,
            vm,
        );
        // a full pool under DEMAND is one that waits for nothing more
        let next = match reason {
            HoldReason::PoolFull | HoldReason::QuarantineHeld if headroom == 0 && uncalled > 0 => {
                HoldReason::NoDemand
            }
            HoldReason::NoReport
            | HoldReason::AdmissionClosed
            | HoldReason::TermsClosed
            | HoldReason::PoolFull
            | HoldReason::NoDemand
            | HoldReason::QuarantineHeld
            | HoldReason::NoCapacity(..) => reason,
        };
        let hold = if carve_out > 0 { None } else { Some(next) };
        let deliverable = runners.saturating_add(carve_out);
        lines.push(PoolCapacity {
            pool: pool.pool.clone(),
            runners,
            quarantined: held,
            carve_out,
            deliverable,
            reported_max: if open { deliverable } else { runners },
            hold,
        });
        let reserve = pool.wanted.min(carve_out);
        for _ in 0..reserve {
            decisions.push(PlanDecision::Reserve {
                pool: pool.pool.clone(),
                os: pool.os,
                resources: pool.vm,
            });
        }
        if pool.wanted > reserve {
            decisions.push(PlanDecision::Hold {
                pool: pool.pool.clone(),
                reason: next,
            });
        }
    }
    (
        CapacityReport {
            admissible: admissible_now,
            allocated,
            quarantined,
            free,
            pools: lines,
        },
        decisions,
    )
}

/// What an open pool keeps ahead of the pools after it (KER-05D, ADR 0069): `headroom` of its
/// VMs, and for its `room − headroom` quarantined places at most what its quarantined leases
/// `owe` (one VM less what each holds: a stopped one owes its memory, a running one nothing).
///
/// Releasing a quarantined lease frees its holds and grows this by `vm − owed` of it, at most
/// those holds, so no later pool loses; a whole VM per place (KER-05H) kept the holds twice.
/// The model is `formal/scheduling.qnt`'s `keeps`; pinned by
/// `tests/capacity.rs::should_keep_only_what_a_quarantined_lease_does_not_hold_when_an_earlier_pool_has_one`.
fn kept_ahead_of(vm: Footprint, headroom: u32, room: u32, owed: Footprint) -> Footprint {
    let places = times(vm, room.saturating_sub(headroom));
    times(vm, headroom).saturating_add(Footprint {
        resources: Resources::new(
            places
                .resources
                .memory_bytes
                .min(owed.resources.memory_bytes),
            places.resources.disk_bytes.min(owed.resources.disk_bytes),
        ),
        vms: places.vms.min(owed.vms),
        macos_guests: places.macos_guests.min(owed.macos_guests),
    })
}

/// What `pool`'s quarantined leases fall short of one `vm` each, summed.
fn owed_by_quarantine(leases: &[LeaseInput], pool: &PoolName, vm: Footprint) -> Footprint {
    leases
        .iter()
        .filter(|l| &l.pool == pool && l.quarantined)
        .fold(Footprint::ZERO, |sum, l| {
            sum.saturating_add(vm.saturating_sub(l.holds))
        })
}

/// Live leases of `pool` that are (or are not) quarantined.
fn count(leases: &[LeaseInput], pool: &PoolName, quarantined: bool) -> u32 {
    let n = leases
        .iter()
        .filter(|l| &l.pool == pool && l.quarantined == quarantined)
        .count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// Why `pool` is carved nothing: the first closed condition, else the full pool or the first
/// dimension that does not fit; either is put down to quarantine when the quarantined leases
/// alone make the difference.
fn hold_reason(
    inputs: &PlanInputs,
    pool: &PoolInput,
    held: u32,
    headroom: u32,
    remaining: Footprint,
    quarantined: Footprint,
    vm: Footprint,
) -> HoldReason {
    if inputs.report.is_none() {
        return HoldReason::NoReport;
    }
    if !inputs.admission_open {
        return HoldReason::AdmissionClosed;
    }
    if !pool.open {
        return HoldReason::TermsClosed;
    }
    if headroom == 0 {
        return if held > 0 && pool.max_running > 0 {
            HoldReason::QuarantineHeld
        } else {
            HoldReason::PoolFull
        };
    }
    match fit(remaining, Footprint::ZERO, vm) {
        Ok(()) => HoldReason::PoolFull,
        Err(dimension) => {
            if fit(remaining.saturating_add(quarantined), Footprint::ZERO, vm).is_ok() {
                HoldReason::QuarantineHeld
            } else {
                HoldReason::NoCapacity(dimension)
            }
        }
    }
}
