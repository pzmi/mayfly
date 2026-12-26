//! The reconciler's pass (P5, plan §9): `reconcile::plan_pass` over hand-built and generated
//! inputs: what it reserves, retires, releases and tells each scale set, its hysteresis, its
//! reading of a data-plane refusal, and its determinism.

use std::collections::BTreeMap;

use mayfly_control_domain::attempt::{GuestOs, RetireReason};
use mayfly_control_domain::capacity::{CapacityPolicy, Footprint, ReportedCapacity};
use mayfly_control_domain::demand::{Capacity, WireMode};
use mayfly_control_domain::host::ReleaseEvidence;
use mayfly_control_domain::pool::PoolMode;
use mayfly_control_domain::reconcile::{
    HostReport, HostTerms, HostView, LeaseView, Pass, PassCommand, PassInputs, PassMemory,
    PoolView, RunnerStage, ScaleSetView, Settings, exact, not_asked, plan_pass, stopping_pass,
};
use mayfly_domain::{AttemptId, Epoch, HostId, ImageDigest, Millis, PoolName, Resources, Sample};
use proptest::prelude::*;

const GIB: u64 = 1 << 30;
const MINUTE: u64 = 60_000;

fn pool(name: &str) -> PoolName {
    PoolName::new(name).unwrap_or_else(|e| panic!("{e}"))
}

fn host_id(name: &str) -> HostId {
    HostId::new(name).unwrap_or_else(|e| panic!("{e}"))
}

const fn demand(waiting: u32) -> CapacityPolicy {
    CapacityPolicy::Demand { waiting }
}

fn report(id: u64, memory_gib: u64, slots: u32) -> HostReport {
    HostReport {
        epoch: Epoch::FIRST,
        report_id: id,
        capacity: ReportedCapacity {
            total: Resources::new(memory_gib * GIB, 1000 * GIB),
            foreign: Resources::new(0, 0),
            base: Resources::new(0, 0),
            vm_slots: slots,
            foreign_vms: 0,
            macos_guests: 2,
            foreign_macos_guests: 0,
        },
    }
}

fn host(name: &str, pools: &[(&str, u32)]) -> HostView {
    HostView {
        host_id: host_id(name),
        report: Some(report(1, 64, 8)),
        reserves: Resources::new(0, 0),
        admission_open: true,
        draining: false,
        terms: pools
            .iter()
            .map(|(p, max)| {
                (
                    pool(p),
                    HostTerms {
                        revision: 1,
                        open: true,
                        max_running: *max,
                    },
                )
            })
            .collect(),
        placed: [(ImageDigest::sample(), None)].into_iter().collect(),
        leases: Vec::new(),
    }
}

/// A Linux pool whose scale set GitHub assigned `assigned` jobs, every one trusted and waiting.
fn linux(name: &str, assigned: Option<u32>) -> PoolView {
    PoolView {
        pool: pool(name),
        os: GuestOs::Linux,
        vm: Resources::new(4 * GIB, 50 * GIB),
        min_prepared: 0,
        mode: PoolMode::Active,
        image_pin: Some(ImageDigest::sample()),
        tripped: false,
        policy: exact,
        scale_set: Some(ScaleSetView {
            assigned,
            capacity: Capacity::NONE,
            waiting: assigned.unwrap_or(0),
            active: true,
        }),
    }
}

fn lease(n: u128, pool_name: &str, stage: RunnerStage) -> LeaseView {
    LeaseView {
        attempt_id: AttemptId::from_u128(n),
        pool: pool(pool_name),
        holds: Footprint::vm(GuestOs::Linux, Resources::new(4 * GIB, 50 * GIB)),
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
    }
}

fn inputs(hosts: Vec<HostView>, pools: Vec<PoolView>) -> PassInputs {
    PassInputs {
        now: Millis::new(1_700_000_000_000),
        settings: Settings {
            hysteresis: Millis::new(5 * MINUTE),
            start_grace: Millis::new(2 * MINUTE),
            busy_retry: Millis::new(5 * MINUTE),
        },
        safe_mode: false,
        closed: false,
        hosts,
        pools,
        memory: PassMemory::default(),
    }
}

fn reserves(commands: &[PassCommand]) -> Vec<(String, String)> {
    commands
        .iter()
        .filter_map(|c| match c {
            PassCommand::ReserveSlot { host_id, pool, .. } => {
                Some((host_id.to_string(), pool.to_string()))
            }
            _ => None,
        })
        .collect()
}

fn retired(commands: &[PassCommand]) -> Vec<(u128, RetireReason)> {
    commands
        .iter()
        .filter_map(|c| match c {
            PassCommand::Retire { attempt_id, reason } => Some((attempt_id.as_u128(), *reason)),
            _ => None,
        })
        .collect()
}

fn capacity_of(commands: &[PassCommand], name: &str) -> Option<Capacity> {
    commands.iter().find_map(|c| match c {
        PassCommand::ApplyCapacity { pool: p, capacity } if p.as_str() == name => Some(*capacity),
        _ => None,
    })
}

#[test]
fn should_derive_waiting_beyond_idle_runners_when_trusted_jobs_wait() {
    // given: 5 jobs assigned, 4 of them waiting and trusted, the fifth on the busy runner; 1
    // busy, 1 listening, 1 prepared, 1 preparing; min_prepared 1
    let mut lin = trusted(5, 4);
    lin.min_prepared = 1;
    let mut h = host("h1", &[("lin", 10)]);
    h.leases = vec![
        lease(1, "lin", RunnerStage::Busy),
        lease(2, "lin", RunnerStage::Listening),
        lease(3, "lin", RunnerStage::Prepared),
        lease(4, "lin", RunnerStage::Preparing),
    ];

    // when
    let pass = plan_pass(&inputs(vec![h], vec![lin]));

    // then: shortfall 3, served by 2 prepared/preparing, so 1 for jobs plus 1 for min_prepared
    let need = pass.needs.get(&pool("lin")).copied().unwrap_or_default();
    assert_eq!(need.shortfall, 3);
    assert_eq!(need.waiting, 2);
    assert_eq!(reserves(&pass.commands).len(), 2);
}

#[test]
fn should_carve_a_demand_pool_only_for_trusted_jobs_when_it_precedes_a_busy_pool() {
    // given: a 13 GiB host; "amac" (demand, 8 GiB macOS VMs) was assigned a job that is not
    // trusted, "blin" (4 GiB) has 3 jobs
    let mut mac = linux("amac", Some(1));
    mac.scale_set = mac.scale_set.map(|s| ScaleSetView { waiting: 0, ..s });
    mac.os = GuestOs::Macos;
    mac.vm = Resources::new(8 * GIB, 50 * GIB);
    mac.policy = demand;
    let lin = linux("blin", Some(3));
    let mut h = host("h1", &[("amac", 2), ("blin", 4)]);
    h.report = Some(report(1, 13, 8));

    // when
    let idle = plan_pass(&inputs(vec![h.clone()], vec![mac.clone(), lin.clone()]));
    mac.scale_set = Some(ScaleSetView {
        assigned: Some(1),
        capacity: Capacity::NONE,
        waiting: 1,
        active: true,
    });
    let busy = plan_pass(&inputs(vec![h], vec![mac, lin]));

    // then
    assert_eq!(
        reserves(&idle.commands),
        vec![("h1".to_owned(), "blin".to_owned()); 3]
    );
    assert_eq!(
        capacity_of(&idle.commands, "amac").map(|c| c.reported_max),
        None
    );
    assert_eq!(
        reserves(&busy.commands).first(),
        Some(&("h1".to_owned(), "amac".to_owned()))
    );
    assert_eq!(
        capacity_of(&busy.commands, "amac").map(|c| c.reported_max),
        Some(1)
    );
}

#[test]
fn should_retire_a_surplus_only_after_the_hysteresis_when_prepared_vms_exceed_demand() {
    // given: no job assigned and two prepared VMs, min_prepared 1: a surplus of one
    let mut lin = linux("lin", Some(0));
    lin.min_prepared = 1;
    let mut h = host("h1", &[("lin", 4)]);
    h.leases = vec![
        lease(1, "lin", RunnerStage::Prepared),
        lease(2, "lin", RunnerStage::Prepared),
    ];
    let first = inputs(vec![h], vec![lin]);

    // when: seen now, then 4 minutes later, then 5 minutes after first seen
    let seen = plan_pass(&first);
    let mut early = first.clone();
    early.now = Millis::new(first.now.get() + 4 * MINUTE);
    early.memory = seen.memory.clone();
    let early_pass = plan_pass(&early);
    let mut late = first.clone();
    late.now = Millis::new(first.now.get() + 5 * MINUTE);
    late.memory = early_pass.memory.clone();
    let late_pass = plan_pass(&late);

    // then
    assert!(retired(&seen.commands).is_empty());
    assert!(retired(&early_pass.commands).is_empty());
    assert_eq!(
        retired(&late_pass.commands),
        vec![(2, RetireReason::Surplus)]
    );
}

#[test]
fn should_restart_the_hysteresis_when_the_surplus_disappears_in_between() {
    // given: a surplus seen, then a job takes it, then the surplus is back
    let mut h = host("h1", &[("lin", 4)]);
    h.leases = vec![lease(1, "lin", RunnerStage::Prepared)];
    let first = inputs(vec![h], vec![linux("lin", Some(0))]);
    let seen = plan_pass(&first);
    let mut demanded = first.clone();
    demanded.pools = vec![linux("lin", Some(1))];
    demanded.now = Millis::new(first.now.get() + 3 * MINUTE);
    demanded.memory = seen.memory;
    let gone = plan_pass(&demanded);

    // when: the surplus is back 6 minutes after it was first seen
    let mut back = first.clone();
    back.now = Millis::new(first.now.get() + 6 * MINUTE);
    back.memory = gone.memory;
    let pass = plan_pass(&back);

    // then: its window starts again
    assert!(retired(&pass.commands).is_empty());
    assert_eq!(pass.memory.surplus_since.get(&pool("lin")), Some(&back.now));
}

#[test]
fn should_hold_the_host_until_a_newer_report_when_the_data_plane_refuses_insufficient_resources() {
    // given: two jobs; one attempt's clone was refused insufficient_resources on h1
    let mut h = host("h1", &[("lin", 8)]);
    let mut refused = lease(1, "lin", RunnerStage::Preparing);
    refused.refusal = Some(7);
    h.leases = vec![refused];
    let first = inputs(vec![h.clone()], vec![linux("lin", Some(3))]);

    // when: the refusal is read, a pass runs again on the same report, then on a newer one
    let held = plan_pass(&first);
    let mut again = first.clone();
    again.memory = held.memory.clone();
    let still = plan_pass(&again);
    let mut newer = again.clone();
    newer.hosts[0].report = Some(report(2, 64, 8));
    newer.memory = still.memory.clone();
    let reread = plan_pass(&newer);

    // then: nothing is reserved on the host, its scale set is told only its runners, until a
    // newer report is applied
    assert!(reserves(&held.commands).is_empty());
    assert_eq!(
        capacity_of(&held.commands, "lin").map(|c| c.reported_max),
        Some(1)
    );
    assert!(reserves(&still.commands).is_empty());
    assert_eq!(reserves(&reread.commands).len(), 2);
    assert!(reread.memory.held.is_empty());
}

/// A pool with a job, taking room for that only.
fn one_job(name: &str) -> PoolView {
    PoolView {
        policy: demand,
        ..linux(name, Some(1))
    }
}

/// The passes over one host, each on the memory of the one before.
struct Passes {
    inputs: PassInputs,
    reports: u64,
}

impl Passes {
    /// Two pools with a job each on an empty host.
    fn of_two_pools() -> Self {
        let h = host("h1", &[("big", 8), ("lin", 8)]);
        Self {
            inputs: inputs(vec![h], ["big", "lin"].map(one_job).to_vec()),
            reports: 1,
        }
    }

    fn pass(&mut self) -> Vec<PassCommand> {
        let pass = plan_pass(&self.inputs);
        self.inputs.memory = pass.memory;
        pass.commands
    }

    /// Attempt `n` of "big" starts and is refused, a pass reads it, and it is gone with a newer
    /// report.
    fn refuse(&mut self, n: u128) {
        let mut refused = lease(n, "big", RunnerStage::Preparing);
        refused.refusal = Some(7);
        self.inputs.hosts[0].leases = vec![refused];
        let _ = self.pass();
        self.inputs.hosts[0].leases.clear();
        self.reports += 1;
        self.inputs.hosts[0].report = Some(report(self.reports, 64, 8));
    }

    fn wait(&mut self, seconds: u64) {
        self.inputs.now = Millis::new(self.inputs.now.get() + seconds * 1_000);
    }

    /// The pools a pass reserves for now.
    fn reserved(&mut self) -> Vec<String> {
        let commands = self.pass();
        reserves(&commands).into_iter().map(|(_, p)| p).collect()
    }
}

#[test]
fn should_hold_back_only_the_refused_pool_when_it_is_refused_again_soon() {
    // given: "big" refused once, then again, each time with a newer report after it
    let mut passes = Passes::of_two_pools();
    passes.refuse(1);
    let after_one = passes.reserved();
    passes.refuse(2);

    // when: 0, 29 and 30 s after the second refusal, with a reservation of "big" waiting too
    let at_once = passes.reserved();
    passes.inputs.hosts[0].leases = vec![lease(3, "big", RunnerStage::NotStarted)];
    passes.wait(29);
    let started_early = started(&passes.pass());
    passes.wait(1);
    let started_then = started(&passes.pass());

    // then
    assert_eq!(after_one, ["big", "lin"]);
    assert_eq!(at_once, ["lin"]);
    assert_eq!((started_early, started_then), (vec![], vec![3]));
}

#[test]
fn should_reserve_elsewhere_when_a_pool_is_held_back_on_one_host() {
    // given
    let mut passes = Passes::of_two_pools();
    passes.refuse(1);
    passes.refuse(2);
    passes.inputs.hosts.push(host("h2", &[("big", 8)]));

    // when
    let commands = passes.pass();

    // then
    let big = ("h2".to_owned(), "big".to_owned());
    assert!(reserves(&commands).contains(&big), "{commands:?}");
}

#[test]
fn should_try_one_vm_at_a_time_when_a_pool_was_refused_again() {
    // given: three jobs of "big", whose VMs were refused twice, each time with a newer report that has
    // room for all, and the 30 s after that gone by
    let mut passes = Passes::of_two_pools();
    passes.inputs.pools = vec![PoolView {
        scale_set: linux("big", Some(3)).scale_set,
        ..one_job("big")
    }];
    passes.refuse(1);
    let after_one = passes.reserved().len();
    passes.refuse(2);
    passes.wait(30);
    let first = passes.reserved();

    // when: that one is reserved with another from before, then started, then Prepared, or 5 min go by
    let lease_at = |n, stage| lease(n, "big", stage);
    passes.inputs.hosts[0].leases = vec![
        lease_at(3, RunnerStage::NotStarted),
        lease_at(4, RunnerStage::NotStarted),
    ];
    let commands = passes.pass();
    let two_reserved = (reserves(&commands).len(), started(&commands));
    passes.inputs.hosts[0].leases = vec![
        lease_at(3, RunnerStage::Preparing),
        lease_at(4, RunnerStage::NotStarted),
    ];
    let commands = passes.pass();
    let one_started = (reserves(&commands).len(), started(&commands));
    passes.inputs.hosts[0].leases.pop();
    let under_way = passes.reserved().len();
    let mut slow = passes.inputs.clone();
    slow.now = Millis::new(slow.now.get() + 5 * MINUTE);
    let after_5_min = reserves(&plan_pass(&slow).commands).len();
    passes.inputs.hosts[0].leases[0].stage = RunnerStage::Prepared;
    let prepared = passes.reserved().len();

    // then
    assert_eq!((after_one, first), (3, vec!["big".to_owned()]));
    assert_eq!(two_reserved, (0, vec![3]));
    assert_eq!(one_started, (0, vec![]));
    assert_eq!((under_way, after_5_min, prepared), (0, 2, 2));
}

#[test]
fn should_try_the_pool_again_at_once_when_a_vm_that_was_tried_became_prepared() {
    // given: a pool refused twice, the second time with another VM of it at `stage` beside it; then
    // one of the two is seen Prepared
    let after = |other: RunnerStage, works: u128| {
        let mut passes = Passes::of_two_pools();
        passes.refuse(1);
        let mut refused = lease(2, "big", RunnerStage::Preparing);
        refused.refusal = Some(7);
        passes.inputs.hosts[0].leases = vec![refused, lease(3, "big", other)];
        let _ = passes.pass();
        for lease in &mut passes.inputs.hosts[0].leases {
            if lease.attempt_id == AttemptId::from_u128(works) {
                lease.stage = RunnerStage::Prepared;
            }
        }
        let _ = passes.pass();
        passes.inputs.memory.paces.len()
    };

    // when: the refused one, on its second try; one started before that refusal; one that ran a job
    // then and still does; one refused and Prepared between two passes; and one started since
    let refused = after(RunnerStage::Preparing, 2);
    let older = after(RunnerStage::Preparing, 3);
    let running = after(RunnerStage::Busy, 9);
    let at_once = {
        let mut passes = Passes::of_two_pools();
        passes.refuse(1);
        let mut both = lease(2, "big", RunnerStage::Prepared);
        both.refusal = Some(7);
        let pace = passes.inputs.memory.paces.values_mut().next();
        let pace = pace.unwrap_or_else(|| panic!("no pace"));
        pace.known.insert(AttemptId::from_u128(2));
        passes.inputs.hosts[0].leases = vec![both];
        let _ = passes.pass();
        passes.inputs.memory.paces.len()
    };
    let since = after(RunnerStage::NotStarted, 3);

    // then: what was tried ends the pace, what was there before does not
    assert_eq!([refused, older, running], [0, 1, 1]);
    assert_eq!([at_once, since], [0, 0]);
}

/// A pool with three jobs whose launches were refused twice, the second 30 s ago, a runner launched
/// before that beside them; and VM 4 of it at `stage`, started since.
fn after_refused_launches(stage: RunnerStage) -> Passes {
    let mut passes = Passes::of_two_pools();
    passes.inputs.pools = vec![PoolView {
        scale_set: linux("big", Some(4)).scale_set,
        ..one_job("big")
    }];
    let older = lease(1, "big", RunnerStage::Busy);
    for n in [2, 3] {
        // its launch is refused, and so is the first try to delete its VM, before any pass
        let mut refused = lease(n, "big", RunnerStage::Ending);
        (refused.launch_refusal, refused.refusal) = (Some(7), Some(9));
        passes.inputs.hosts[0].leases = vec![older.clone(), refused];
        let _ = passes.pass();
        passes.reports += 1;
        passes.inputs.hosts[0].report = Some(report(passes.reports, 64, 8));
    }
    passes.wait(30);
    passes.inputs.hosts[0].leases = vec![older, lease(4, "big", stage)];
    passes
}

#[test]
fn should_keep_the_pace_when_a_vm_became_prepared_after_a_refused_launch() {
    // given: a VM on its way, Prepared, granted, or about to be launched
    let stages = [
        RunnerStage::Preparing,
        RunnerStage::Prepared,
        RunnerStage::Granted,
        RunnerStage::Activating,
    ];

    // when
    let reserved = stages.map(|stage| after_refused_launches(stage).reserved().len());

    // then: it stays the one tried
    assert_eq!(reserved, [0; 4]);
}

#[test]
fn should_end_the_pace_of_a_refused_launch_when_a_runner_was_launched_since() {
    // given: a VM Prepared after two refused launches, without a job for 5 min or launched
    let mut quiet = after_refused_launches(RunnerStage::Prepared);
    quiet.wait(5 * 60 - 1);
    let _ = quiet.pass();
    let just_before = quiet.inputs.memory.paces.len();
    quiet.wait(1);

    // when
    let _ = quiet.pass();
    let after = [RunnerStage::Listening, RunnerStage::Busy].map(|stage| {
        let mut passes = after_refused_launches(stage);
        let reserved = passes.reserved().len();
        (passes.inputs.memory.paces.len(), reserved)
    });

    // then: at once, for every waiting job but the one a listening runner takes
    assert_eq!([just_before, quiet.inputs.memory.paces.len()], [1, 0]);
    assert_eq!(after, [(0, 3), (0, 4)]);
}

#[test]
fn should_start_another_vm_when_the_launch_for_the_only_job_is_unanswered() {
    // given: one job, and the VM started for it launching its runner
    let mut passes = Passes::of_two_pools();
    passes.inputs.pools.truncate(1);
    let mut first = lease(1, "big", RunnerStage::Activating);
    passes.inputs.hosts[0].leases = vec![first.clone()];
    let launching = passes.reserved();

    // when: nothing answers the launch
    first.unanswered = true;
    first.launch_unanswered = true;
    passes.inputs.hosts[0].leases = vec![first.clone()];
    let unanswered = passes.reserved();
    passes.inputs.hosts[0].leases = vec![first, lease(2, "big", RunnerStage::Prepared)];
    let served = passes.reserved();

    // then: the job gets one other VM
    assert_eq!(launching, Vec::<String>::new());
    assert_eq!(unanswered, ["big"]);
    assert_eq!(served, Vec::<String>::new());
}

#[test]
fn should_give_a_job_one_vm_when_every_verification_hangs() {
    // given: one job, room for more VMs, and every VM started for it stuck in the verification before
    // its launch, which nobody answers and nothing ends yet (CP-17's second half)
    let mut passes = Passes::of_two_pools();
    passes.inputs.pools.truncate(1);
    let room = passes.inputs.hosts[0].clone();

    // when: ten passes, each VM they ask for started and stuck at once
    for _ in 0..10 {
        for _ in passes.reserved() {
            let n = u128::try_from(passes.inputs.hosts[0].leases.len()).unwrap_or(0) + 1;
            let mut stuck = lease(n, "big", RunnerStage::Activating);
            stuck.unanswered = true;
            passes.inputs.hosts[0].leases.push(stuck);
        }
    }

    // then: one, not as many as the pool may hold
    assert!(room.leases.is_empty(), "{room:?}");
    assert_eq!(passes.inputs.hosts[0].leases.len(), 1);
}

#[test]
fn should_try_the_next_vm_when_the_launch_of_the_last_is_unanswered() {
    // given: two launches of "big" refused, a third VM activating, and "lin" refused over and over,
    // which keeps the pace of "big" from ever going quiet
    let mut passes = Passes::of_two_pools();
    for n in [1, 2] {
        let mut refused = lease(n, "big", RunnerStage::Ending);
        (refused.launch_refusal, refused.refusal) = (Some(7), Some(7));
        passes.inputs.hosts[0].leases = vec![refused];
        let _ = passes.pass();
        passes.reports += 1;
        passes.inputs.hosts[0].report = Some(report(passes.reports, 64, 8));
    }
    passes.wait(30);
    let mut third = lease(3, "big", RunnerStage::Activating);
    passes.inputs.pools[0] = linux("big", Some(3));
    let mut held_back = Vec::new();
    for n in 10..14 {
        let mut other = lease(n, "lin", RunnerStage::Ending);
        other.refusal = Some(7);
        passes.inputs.hosts[0].leases = vec![third.clone(), other];
        let _ = passes.pass();
        passes.wait(30);
        let _ = passes.pass();
        passes.reports += 1;
        passes.inputs.hosts[0].report = Some(report(passes.reports, 64, 8));
        passes.wait(150);
        passes.inputs.hosts[0].leases = vec![third.clone()];
        held_back.extend(passes.reserved().into_iter().filter(|p| p == "big"));
    }

    // when: the launch stays unanswered; the next VM is on its way; that one is retired
    third.unanswered = true;
    third.launch_unanswered = true;
    passes.inputs.hosts[0].leases = vec![third.clone()];
    let big = |passes: &mut Passes| {
        let reserved = passes.reserved();
        reserved.iter().filter(|p| *p == "big").count()
    };
    let unanswered = big(&mut passes);
    let mut next = lease(4, "big", RunnerStage::Prepared);
    passes.inputs.hosts[0].leases = vec![third.clone(), next.clone()];
    let beside_the_next = big(&mut passes);
    next.retiring = true;
    passes.inputs.hosts[0].leases = vec![third, next];
    let once_retired = big(&mut passes);

    // then: 12 min of none, then one VM after the other
    assert_eq!(held_back, Vec::<String>::new());
    assert_eq!((unanswered, beside_the_next, once_retired), (1, 0, 1));
}

#[test]
fn should_read_a_refused_launch_once_when_the_cleanup_of_its_vm_is_refused_later() {
    // given: a launch refused and read, and its pace ended by a runner launched since
    let mut passes = Passes::of_two_pools();
    let mut refused = lease(1, "big", RunnerStage::Ending);
    (refused.launch_refusal, refused.refusal) = (Some(7), Some(7));
    passes.inputs.hosts[0].leases = vec![refused.clone()];
    let _ = passes.pass();
    passes.inputs.hosts[0].leases = vec![refused.clone(), lease(2, "big", RunnerStage::Busy)];
    let _ = passes.pass();
    let ended = passes.inputs.memory.paces.len();

    // when: the delete of its VM is refused
    refused.refusal = Some(9);
    passes.inputs.hosts[0].leases[0] = refused;
    let _ = passes.pass();

    // then: that begins a pace, but not one of a launch
    let paces = passes.inputs.memory.paces.into_values();
    let of_a_launch: Vec<bool> = paces.map(|p| p.launch.is_some()).collect();
    assert_eq!((ended, of_a_launch), (0, vec![false]));
}

#[test]
fn should_grant_every_prepared_vm_when_a_launch_was_refused() {
    // given: a pool whose launches were refused twice, the second time just now, so that it waits and
    // the host is held, with two more of its VMs Prepared by then and jobs for both
    let mut passes = after_refused_launches(RunnerStage::NotStarted);
    let mut refused = lease(5, "big", RunnerStage::Ending);
    (refused.launch_refusal, refused.refusal) = (Some(7), Some(7));
    passes.inputs.hosts[0].leases = vec![
        refused,
        lease(6, "big", RunnerStage::Prepared),
        lease(7, "big", RunnerStage::Prepared),
    ];

    // when
    let commands = passes.pass();

    // then
    let granted: Vec<_> = commands
        .iter()
        .filter_map(|c| match c {
            PassCommand::Activate { attempt_id, .. } => Some(*attempt_id),
            _ => None,
        })
        .collect();
    assert_eq!(granted, [6, 7].map(AttemptId::from_u128));
    assert!(reserves(&commands).is_empty());
    assert_eq!(passes.inputs.memory.held.len(), 1);
}

#[test]
fn should_keep_the_pace_of_a_launch_when_a_refused_start_is_carried_out_after_all() {
    // given: a launch refused; then a VM whose start was refused, tried again and Prepared before
    // the next pass
    let mut passes = after_refused_launches(RunnerStage::NotStarted);
    let mut again = lease(4, "big", RunnerStage::Prepared);
    again.refusal = Some(5);
    passes.inputs.hosts[0].leases = vec![again.clone()];

    // when: a pass reads that; and one, once its launch was refused, tried again and got through
    let _ = passes.pass();
    let prepared = passes.inputs.memory.paces.len();
    again.stage = RunnerStage::Listening;
    (again.launch_refusal, again.refusal) = (Some(8), Some(8));
    passes.inputs.hosts[0].leases = vec![again];
    let _ = passes.pass();

    // then
    assert_eq!((prepared, passes.inputs.memory.paces.len()), (1, 0));
}

#[test]
fn should_count_a_first_refusal_when_another_pool_was_refused_after_a_quiet_time() {
    // given: eight jobs of "big", refused twice; an hour later "lin" is refused, and a pass sees the
    // host held for that a minute on
    let mut passes = Passes::of_two_pools();
    passes.inputs.pools = vec![
        PoolView {
            scale_set: linux("big", Some(8)).scale_set,
            ..one_job("big")
        },
        one_job("lin"),
    ];
    passes.refuse(1);
    passes.refuse(2);
    passes.wait(3_600);
    let mut refused = lease(3, "lin", RunnerStage::Preparing);
    refused.refusal = Some(7);
    passes.inputs.hosts[0].leases = vec![refused];
    let _ = passes.pass();
    passes.wait(60);
    let _ = passes.pass();
    let of_big = |passes: &Passes| {
        let mut paces = passes.inputs.memory.paces.iter();
        let found = paces.find(|((_, p), _)| p.as_str() == "big");
        found.map(|(_, pace)| pace.wait.get())
    };
    let forgotten = of_big(&passes);

    // when: the host reports, then refuses "big" once
    passes.inputs.hosts[0].leases.clear();
    passes.reports += 1;
    passes.inputs.hosts[0].report = Some(report(passes.reports, 64, 8));
    let reserved = passes.reserved();
    passes.refuse(4);

    // then
    assert_eq!(forgotten, None);
    assert_eq!(reserved.iter().filter(|p| *p == "big").count(), 8);
    assert_eq!(of_big(&passes), Some(0));
}

#[test]
fn should_read_the_same_when_refused_attempts_come_in_another_order() {
    // given: a pool refused twice, then two of its VMs, one Prepared on its second try, one not; or
    // one known from before and one new
    let paces = |known: &[u128], leases: Vec<LeaseView>| {
        let mut passes = Passes::of_two_pools();
        passes.refuse(1);
        passes.refuse(2);
        passes.wait(60);
        let pace = passes.inputs.memory.paces.values_mut().next();
        let pace = pace.unwrap_or_else(|| panic!("no pace"));
        pace.known = known.iter().map(|n| AttemptId::from_u128(*n)).collect();
        passes.inputs.hosts[0].leases = leases;
        let _ = passes.pass();
        let paces = passes.inputs.memory.paces.into_values();
        paces
            .map(|p| (p.wait.get(), p.refused.len()))
            .collect::<Vec<_>>()
    };
    let of = |n: u128, stage: RunnerStage| {
        let mut refused = lease(n, "big", stage);
        refused.refusal = Some(7);
        refused
    };
    let (waiting, works) = (RunnerStage::Preparing, RunnerStage::Prepared);

    // when: each pair with either one first
    let one_works = [
        paces(&[3, 4], vec![of(3, waiting), of(4, works)]),
        paces(&[3, 4], vec![of(3, works), of(4, waiting)]),
    ];
    let one_known = [
        paces(&[3], vec![of(3, waiting), of(4, waiting)]),
        paces(&[4], vec![of(3, waiting), of(4, waiting)]),
    ];

    // then: the one that works ends the pace and the other begins one; both are one refused try
    assert_eq!(one_works, [vec![(0, 1)], vec![(0, 1)]]);
    assert_eq!(one_known, [vec![(MINUTE, 2)], vec![(MINUTE, 2)]]);
}

#[test]
fn should_not_forget_the_pace_when_the_host_was_held_for_long() {
    // given: a pool refused twice, the second time with no report for 10 min
    let mut passes = Passes::of_two_pools();
    passes.refuse(1);
    let mut refused = lease(2, "big", RunnerStage::Preparing);
    refused.refusal = Some(7);
    passes.inputs.hosts[0].leases = vec![refused];
    for _ in 0..10 {
        let _ = passes.pass();
        passes.wait(60);
    }

    // when: the host reports at last, and refuses the pool again
    passes.refuse(3);

    // then: the third refusal in a row, not a first one
    let waits: Vec<u64> = passes
        .inputs
        .memory
        .paces
        .values()
        .map(|p| p.wait.get())
        .collect();
    assert_eq!(waits, [MINUTE]);
}

#[test]
fn should_end_the_hold_when_a_newer_epochs_report_has_a_lower_id() {
    // given: a refusal read while report 500 of epoch 1 was in force holds the host
    let mut h = host("h1", &[("lin", 8)]);
    let mut refused = lease(1, "lin", RunnerStage::Preparing);
    refused.refusal = Some(7);
    h.leases = vec![refused];
    h.report = Some(report(500, 64, 8));
    let first = inputs(vec![h], vec![linux("lin", Some(3))]);
    let held = plan_pass(&first);

    // when: the restarted data plane's first report, id 1, is in force
    let mut restarted = first.clone();
    restarted.hosts[0].report = Some(HostReport {
        epoch: Epoch::new(2),
        ..report(1, 64, 8)
    });
    restarted.memory = held.memory.clone();
    let reread = plan_pass(&restarted);

    // then
    assert!(reserves(&held.commands).is_empty());
    assert!(reread.memory.held.is_empty());
    assert_eq!(reserves(&reread.commands).len(), 2);
}

#[test]
fn should_reserve_on_another_host_when_one_host_is_held_by_a_refusal() {
    // given
    let mut h1 = host("h1", &[("lin", 8)]);
    let mut refused = lease(1, "lin", RunnerStage::Preparing);
    refused.refusal = Some(3);
    h1.leases = vec![refused];
    let h2 = host("h2", &[("lin", 8)]);

    // when
    let pass = plan_pass(&inputs(vec![h1, h2], vec![linux("lin", Some(2))]));

    // then
    assert_eq!(
        reserves(&pass.commands),
        vec![("h2".to_owned(), "lin".to_owned())]
    );
}

#[test]
fn should_plan_capacity_only_when_in_safe_mode() {
    // given
    let mut h = host("h1", &[("lin", 4)]);
    h.leases = vec![
        lease(1, "lin", RunnerStage::Gone(ReleaseEvidence::VmDeleted)),
        lease(2, "lin", RunnerStage::Prepared),
    ];
    h.draining = true;
    let mut safe = inputs(vec![h], vec![linux("lin", Some(4))]);
    safe.safe_mode = true;

    // when
    let pass = plan_pass(&safe);

    // then
    assert_eq!(pass.commands.len(), 1);
    assert_eq!(
        capacity_of(&pass.commands, "lin").map(|c| c.mode),
        Some(WireMode::SafeMode)
    );
}

#[test]
fn should_retire_prepared_and_listening_and_complete_the_drain_when_the_scope_is_empty() {
    // given
    let mut draining = host("h1", &[("lin", 4)]);
    draining.draining = true;
    draining.admission_open = false;
    draining.leases = vec![
        lease(1, "lin", RunnerStage::Prepared),
        lease(2, "lin", RunnerStage::Listening),
        lease(3, "lin", RunnerStage::Busy),
    ];
    let mut empty = host("h2", &[("lin", 4)]);
    empty.draining = true;
    empty.admission_open = false;

    // when
    let pass = plan_pass(&inputs(vec![draining, empty], vec![linux("lin", Some(9))]));

    // then
    assert_eq!(
        retired(&pass.commands),
        vec![(1, RetireReason::Drain), (2, RetireReason::Drain)]
    );
    assert!(pass.commands.contains(&PassCommand::CompleteHostDrain {
        host_id: host_id("h2")
    }));
    assert!(!pass.commands.contains(&PassCommand::CompleteHostDrain {
        host_id: host_id("h1")
    }));
}

#[test]
fn should_not_retire_below_min_prepared_when_a_draining_host_holds_prepared_vms() {
    // given: min_prepared 2, no job; two prepared VMs on a draining host and one elsewhere
    let mut lin = linux("lin", Some(0));
    lin.min_prepared = 2;
    let mut draining = host("h1", &[("lin", 4)]);
    draining.draining = true;
    draining.admission_open = false;
    draining.leases = vec![
        lease(1, "lin", RunnerStage::Prepared),
        lease(2, "lin", RunnerStage::Prepared),
    ];
    let mut other = host("h2", &[("lin", 4)]);
    other.leases = vec![lease(3, "lin", RunnerStage::Prepared)];
    let first = inputs(vec![draining, other], vec![lin]);

    // when: a pass, and another one past the hysteresis
    let pass = plan_pass(&first);
    let mut late = first.clone();
    late.now = Millis::new(first.now.get() + 6 * MINUTE);
    late.memory = pass.memory.clone();
    let late_pass = plan_pass(&late);

    // then: the draining host's two are retired `drain` and replaced; the third is kept (no
    // surplus), and one more is reserved for min_prepared on the other host
    let need = pass.needs.get(&pool("lin")).copied().unwrap_or_default();
    assert_eq!((need.surplus, need.waiting), (0, 1));
    assert_eq!(
        retired(&pass.commands),
        vec![(1, RetireReason::Drain), (2, RetireReason::Drain)]
    );
    assert_eq!(retired(&late_pass.commands), retired(&pass.commands));
    assert_eq!(
        reserves(&pass.commands),
        vec![("h2".to_owned(), "lin".to_owned())]
    );
}

#[test]
fn should_neither_retire_again_nor_count_an_attempt_when_its_retirement_is_requested() {
    // given: min_prepared 1, no job; two prepared VMs, one of them already retiring
    let mut lin = linux("lin", Some(0));
    lin.min_prepared = 1;
    let mut h = host("h1", &[("lin", 4)]);
    let mut retiring = lease(2, "lin", RunnerStage::Prepared);
    retiring.retiring = true;
    h.leases = vec![lease(1, "lin", RunnerStage::Prepared), retiring];
    let first = inputs(vec![h], vec![lin]);

    // when: past the hysteresis
    let seen = plan_pass(&first);
    let mut late = first.clone();
    late.now = Millis::new(first.now.get() + 6 * MINUTE);
    late.memory = seen.memory.clone();
    let pass = plan_pass(&late);

    // then: no surplus: the retiring one is on its way out and the other is min_prepared
    let need = pass.needs.get(&pool("lin")).copied().unwrap_or_default();
    assert_eq!(
        (need.runners.prepared, need.surplus, need.waiting),
        (1, 0, 0)
    );
    assert!(retired(&pass.commands).is_empty());
}

/// An attempt at `stage` that waits for its Tart folder (CP-35).
fn waiting(n: u128, stage: RunnerStage) -> LeaseView {
    LeaseView {
        waits_for_folder: true,
        ..lease(n, "lin", stage)
    }
}

/// What a first pass, and one past the hysteresis, retire of `leases` with `jobs` and `min_prepared`.
fn retired_of(
    leases: Vec<LeaseView>,
    jobs: u32,
    min_prepared: u32,
    draining: bool,
) -> [Vec<(u128, RetireReason)>; 2] {
    let mut lin = linux("lin", Some(jobs));
    lin.min_prepared = min_prepared;
    let mut h = host("h1", &[("lin", 4)]);
    h.draining = draining;
    h.leases = leases;
    let first = inputs(vec![h], vec![lin]);
    let pass = plan_pass(&first);
    let mut late = first;
    late.now = Millis::new(late.now.get() + 6 * MINUTE);
    late.memory = pass.memory.clone();
    [retired(&pass.commands), retired(&plan_pass(&late).commands)]
}

#[test]
fn should_retire_one_that_waits_for_its_folder_when_its_scope_drains() {
    // given: two that wait, preparing and activating; one that only takes long; one that was asked
    let mut asked = waiting(4, RunnerStage::Preparing);
    asked.takes_retirement = false;
    let leases = vec![
        waiting(1, RunnerStage::Preparing),
        waiting(2, RunnerStage::Activating),
        lease(3, "lin", RunnerStage::Preparing),
        asked,
    ];

    // when
    let [now, late] = retired_of(leases, 0, 0, true);

    // then: at once, and again as long as nothing took the request
    assert_eq!(now, [(1, RetireReason::Drain), (2, RetireReason::Drain)]);
    assert_eq!(late, now);
}

#[test]
fn should_retire_one_that_waits_for_its_folder_when_its_image_was_replaced() {
    // given
    let mut old = waiting(1, RunnerStage::Preparing);
    old.image = Some(
        format!("sha256:{}", "b".repeat(64))
            .parse()
            .expect("a digest"),
    );

    // when
    let [now, _] = retired_of(vec![old], 1, 0, false);

    // then
    assert_eq!(now, [(1, RetireReason::ImageReplaced)]);
}

#[test]
fn should_retire_one_that_waits_for_its_folder_only_after_the_hysteresis_when_nothing_needs_it() {
    // given
    let stuck = |stage| vec![waiting(1, stage)];

    // when: no job; a job for it, at either stage; the one of min_prepared; one that only takes long
    let spare = retired_of(stuck(RunnerStage::Preparing), 0, 0, false);
    let kept = [
        retired_of(stuck(RunnerStage::Preparing), 1, 0, false),
        retired_of(stuck(RunnerStage::Activating), 1, 0, false),
        retired_of(stuck(RunnerStage::Preparing), 0, 1, false),
        retired_of(vec![lease(1, "lin", RunnerStage::Preparing)], 0, 0, false),
    ];

    // then
    assert_eq!(spare, [vec![], vec![(1, RetireReason::Surplus)]]);
    assert_eq!(kept.concat().concat(), []);
}

#[test]
fn should_retire_the_one_that_waits_for_its_folder_when_a_ready_vm_is_beside_it() {
    // given: one VM ready, one stuck, and one of them is needed, by a job or by min_prepared
    let pairs = |stage| {
        [
            vec![waiting(1, stage), lease(2, "lin", RunnerStage::Prepared)],
            vec![lease(1, "lin", RunnerStage::Prepared), waiting(2, stage)],
        ]
    };

    // when
    let late = [RunnerStage::Preparing, RunnerStage::Activating].map(|stage| {
        [(1, 0), (0, 1)].map(|(jobs, min)| {
            pairs(stage).map(|leases| retired_of(leases, jobs, min, false)[1].clone())
        })
    });

    // then: whichever id is higher
    let stuck = [1, 2].map(|n| vec![(n, RetireReason::Surplus)]);
    for by_need in late {
        assert_eq!(by_need, [stuck.clone(), stuck.clone()]);
    }
}

#[test]
fn should_give_a_job_no_second_vm_when_its_attempt_waits_for_its_folder() {
    // given: one job, its attempt waiting before or after its grant, room for more
    let mut stuck = [RunnerStage::Preparing, RunnerStage::Activating].map(|s| waiting(1, s));
    for lease in &mut stuck {
        lease.unanswered = true;
    }

    // when
    let reserved = stuck.map(|lease| {
        let mut h = host("h1", &[("lin", 4)]);
        h.leases = vec![lease];
        reserves(&plan_pass(&inputs(vec![h], vec![linux("lin", Some(1))])).commands)
    });

    // then
    assert_eq!(reserved.concat(), []);
}

#[test]
fn should_plan_releases_before_reservations_when_a_pass_does_both() {
    // given: a gone VM's lease and two jobs
    let mut h = host("h1", &[("lin", 4)]);
    h.leases = vec![lease(
        1,
        "lin",
        RunnerStage::Gone(ReleaseEvidence::VmDeleted),
    )];

    // when
    let pass = plan_pass(&inputs(vec![h], vec![linux("lin", Some(2))]));

    // then
    let release = pass
        .commands
        .iter()
        .position(|c| matches!(c, PassCommand::ReleaseSlot { .. }));
    let reserve = pass
        .commands
        .iter()
        .position(|c| matches!(c, PassCommand::ReserveSlot { .. }));
    assert!(
        matches!((release, reserve), (Some(a), Some(b)) if a < b),
        "{:?}",
        pass.commands
    );
}

#[test]
fn should_reserve_nothing_on_a_host_when_the_pin_is_not_placed_there() {
    // given: two hosts with open terms; the pool's pin is materialised on h2 only
    let mut h1 = host("h1", &[("lin", 4)]);
    h1.placed.clear();
    let h2 = host("h2", &[("lin", 4)]);
    let unplaced = {
        let mut h = h2.clone();
        h.placed.clear();
        h
    };

    // when
    let pass = plan_pass(&inputs(vec![h1.clone(), h2], vec![linux("lin", Some(2))]));
    let nowhere = plan_pass(&inputs(vec![h1, unplaced], vec![linux("lin", Some(2))]));

    // then: P17, only where the base is; nothing anywhere before, and nothing advertised
    assert_eq!(
        reserves(&pass.commands),
        vec![
            ("h2".to_owned(), "lin".to_owned()),
            ("h2".to_owned(), "lin".to_owned())
        ]
    );
    assert!(reserves(&nowhere.commands).is_empty());
    assert_eq!(
        capacity_of(&nowhere.commands, "lin").map_or(0, |c| c.reported_max),
        0
    );
}

#[test]
fn should_cap_reservations_by_the_hosts_disk_when_the_placed_base_is_measured() {
    // given: 1000 GiB of disk; a pool with no configured disk (`clone_disk_gib` absent) and 4
    // jobs; its base measured at 400 GiB on h1, not measured on h2 (an older data plane)
    let mut lin = linux("lin", Some(4));
    lin.vm = Resources::new(4 * GIB, 0);
    let mut measured = host("h1", &[("lin", 4)]);
    measured
        .placed
        .insert(ImageDigest::sample(), Some(400 * GIB));
    let unmeasured = host("h2", &[("lin", 4)]);

    // when
    let capped = plan_pass(&inputs(vec![measured], vec![lin.clone()]));
    let unknown = plan_pass(&inputs(vec![unmeasured], vec![lin]));

    // then: two 400 GiB clones fit 1000 GiB; an unmeasured base plans none (0, the data plane's
    // gate refuses what does not fit, I33), never a default
    let disks = |pass: &mayfly_control_domain::reconcile::Pass| -> Vec<u64> {
        pass.commands
            .iter()
            .filter_map(|c| match c {
                PassCommand::ReserveSlot { resources, .. } => Some(resources.disk_bytes),
                _ => None,
            })
            .collect()
    };
    assert_eq!(disks(&capped), vec![400 * GIB, 400 * GIB]);
    assert_eq!(disks(&unknown), vec![0, 0, 0, 0]);
}

#[test]
fn should_retire_at_once_when_a_prepared_vm_runs_an_unpinned_image() {
    // given
    let mut h = host("h1", &[("lin", 4)]);
    let mut old = lease(1, "lin", RunnerStage::Prepared);
    old.image = Some(
        ImageDigest::new(&format!("sha256:{}", "b".repeat(64))).unwrap_or_else(|e| panic!("{e}")),
    );
    h.leases = vec![old];

    // when
    let pass = plan_pass(&inputs(vec![h], vec![linux("lin", Some(1))]));

    // then
    assert_eq!(
        retired(&pass.commands),
        vec![(1, RetireReason::ImageReplaced)]
    );
}

#[test]
fn should_release_a_gone_vm_at_once_and_an_unstarted_lease_after_the_grace_when_cleaning_up() {
    // given
    let mut h = host("h1", &[("lin", 4)]);
    let mut quarantined = lease(3, "lin", RunnerStage::Quarantined);
    quarantined.quarantined = true;
    h.leases = vec![
        lease(1, "lin", RunnerStage::Gone(ReleaseEvidence::AttemptLost)),
        lease(2, "lin", RunnerStage::NotStarted),
        quarantined,
    ];
    let first = inputs(vec![h], vec![linux("lin", Some(0))]);

    // when
    let now = plan_pass(&first);
    let mut later = first.clone();
    later.now = Millis::new(first.now.get() + 2 * MINUTE);
    later.memory = now.memory.clone();
    let after_grace = plan_pass(&later);

    // then
    let released = |commands: &[PassCommand]| -> Vec<(u128, ReleaseEvidence)> {
        commands
            .iter()
            .filter_map(|c| match c {
                PassCommand::ReleaseSlot {
                    attempt_id,
                    evidence,
                    ..
                } => Some((attempt_id.as_u128(), *evidence)),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        released(&now.commands),
        vec![(1, ReleaseEvidence::AttemptLost)]
    );
    assert_eq!(
        released(&after_grace.commands),
        vec![
            (1, ReleaseEvidence::AttemptLost),
            (2, ReleaseEvidence::AttemptNeverStarted)
        ]
    );
    assert!(retired(&after_grace.commands).is_empty());
}

#[test]
fn should_release_an_unstarted_lease_at_once_when_its_host_drains() {
    // given: a draining host (an operator's drain, or terminal mode's stopping run, RT-05a)
    // holding a reservation no `AttemptStarted` followed yet, and a quarantined one
    let mut h = host("h1", &[("lin", 4)]);
    h.draining = true;
    h.admission_open = false;
    let mut quarantined = lease(3, "lin", RunnerStage::NotStarted);
    quarantined.quarantined = true;
    h.leases = vec![lease(2, "lin", RunnerStage::NotStarted), quarantined];

    // when: the first pass that sees it, well within the start grace
    let pass = plan_pass(&inputs(vec![h], vec![linux("lin", Some(0))]));

    // then: released at once, never started, the quarantined lease kept, no drain completion
    // while a lease is left
    let released: Vec<(u128, ReleaseEvidence)> = pass
        .commands
        .iter()
        .filter_map(|c| match c {
            PassCommand::ReleaseSlot {
                attempt_id,
                evidence,
                ..
            } => Some((attempt_id.as_u128(), *evidence)),
            _ => None,
        })
        .collect();
    assert_eq!(released, vec![(2, ReleaseEvidence::AttemptNeverStarted)]);
    assert!(started(&pass.commands).is_empty(), "{:?}", pass.commands);
    assert!(
        !pass
            .commands
            .iter()
            .any(|c| matches!(c, PassCommand::CompleteHostDrain { .. })),
        "{:?}",
        pass.commands
    );
}

#[test]
fn should_retire_every_attempt_without_a_job_when_the_run_stops() {
    // given: a host whose stream does not drain, holding a prepared, a granted, a listening, a
    // busy, an unstarted, an activating and a finished lease, a pool that wants more; and the same host draining by an
    // operator's `host drain`
    let mut h = host("h1", &[("lin", 8)]);
    h.leases = vec![
        lease(1, "lin", RunnerStage::Prepared),
        lease(2, "lin", RunnerStage::Granted),
        lease(3, "lin", RunnerStage::Listening),
        lease(4, "lin", RunnerStage::Busy),
        lease(5, "lin", RunnerStage::NotStarted),
        lease(6, "lin", RunnerStage::Activating),
        lease(7, "lin", RunnerStage::Ending),
    ];
    let mut wanting = linux("lin", Some(6));
    wanting.min_prepared = 2;
    let stopping = inputs(vec![h.clone()], vec![wanting.clone()]);
    let mut operator = h;
    operator.draining = true;
    operator.admission_open = false;
    let drained = inputs(vec![operator], vec![wanting]);

    // when
    let pass = stopping_pass(plan_pass, &stopping, &host_id("h1"));
    let p23 = stopping_pass(plan_pass, &drained, &host_id("h1"));

    // then: the prepared, granted and listening attempts are retired (a listening one through
    // GitHub, P11); the busy one is waited for, as the activating and the finished ones are; the
    // unstarted lease is released; nothing is reserved, started or granted, and no drain
    // completion is planned. An operator's drain is P23 as before.
    let without_a_job = [1, 2, 3].map(|n| (n, RetireReason::Drain)).to_vec();
    assert_eq!(retired(&pass.commands), without_a_job);
    assert!(pass.commands.contains(&PassCommand::ReleaseSlot {
        host_id: host_id("h1"),
        attempt_id: AttemptId::from_u128(5),
        evidence: ReleaseEvidence::AttemptNeverStarted,
    }));
    assert!(reserves(&pass.commands).is_empty(), "{:?}", pass.commands);
    assert!(started(&pass.commands).is_empty(), "{:?}", pass.commands);
    assert!(
        !pass.commands.iter().any(|c| matches!(
            c,
            PassCommand::Activate { .. } | PassCommand::CompleteHostDrain { .. }
        )),
        "{:?}",
        pass.commands
    );
    assert_eq!(p23, plan_pass(&drained));
    assert_eq!(retired(&p23.commands), without_a_job);
}

/// A draining host with one listening runner, at `minutes` past the first pass, after `memory`.
fn draining_runner(minutes: u64, memory: PassMemory, retiring: bool) -> PassInputs {
    let mut h = host("h1", &[("lin", 4)]);
    h.draining = true;
    h.admission_open = false;
    h.leases = vec![LeaseView {
        retiring,
        ..lease(1, "lin", RunnerStage::Listening)
    }];
    let mut at = inputs(vec![h], vec![linux("lin", Some(0))]);
    at.now = Millis::new(at.now.get() + minutes * MINUTE);
    at.memory = memory;
    at
}

#[test]
fn should_ask_a_listening_runner_again_only_after_the_wait_when_its_retirement_was_withdrawn() {
    // given: a listening runner of a draining host, asked; its retirement is pending for a
    // minute, then withdrawn (GitHub answered busy)
    let asked = plan_pass(&draining_runner(0, PassMemory::default(), false));
    let pending = plan_pass(&draining_runner(1, asked.memory.clone(), true));

    // when: passes right after the withdrawal, just short of 5 minutes after the last pass that
    // saw the request, and then; one after a lost memory; and one once the lease is gone
    let at_once = plan_pass(&draining_runner(1, pending.memory.clone(), false));
    let early = plan_pass(&draining_runner(5, at_once.memory.clone(), false));
    let late = plan_pass(&draining_runner(6, early.memory.clone(), false));
    let restarted = plan_pass(&draining_runner(1, PassMemory::default(), false));
    let mut gone = draining_runner(2, at_once.memory.clone(), false);
    gone.hosts[0].leases.clear();
    let gone = plan_pass(&gone);

    // then
    let drain = vec![(1, RetireReason::Drain)];
    assert_eq!(retired(&asked.commands), drain);
    assert!(retired(&pending.commands).is_empty());
    assert!(retired(&at_once.commands).is_empty());
    assert!(retired(&early.commands).is_empty());
    assert_eq!(retired(&late.commands), drain);
    assert_eq!(retired(&restarted.commands), drain);
    assert!(gone.memory.asked.is_empty());
}

#[test]
fn should_ask_again_when_the_clock_was_set_back_during_the_wait() {
    // given: a runner asked and answered busy, then the wall clock set back by two hours
    let asked = plan_pass(&draining_runner(121, PassMemory::default(), false));

    // when: the next pass, one a minute later, and one five minutes later
    let next = plan_pass(&draining_runner(1, asked.memory.clone(), false));
    let within = plan_pass(&draining_runner(2, next.memory.clone(), false));
    let after = plan_pass(&draining_runner(6, within.memory.clone(), false));

    // then: asked at once, and once an interval again from there
    let drain = vec![(1, RetireReason::Drain)];
    assert_eq!(retired(&asked.commands), drain);
    assert_eq!(retired(&next.commands), drain);
    assert!(retired(&within.commands).is_empty());
    assert_eq!(retired(&after.commands), drain);
}

#[test]
fn should_wait_when_a_stop_or_drain_begins_after_a_surplus_request_was_answered_busy() {
    // given: a surplus runner asked, GitHub's busy answer withdrawn before any other pass, so no
    // pass saw the request pending
    let idle = runners(vec![lease(1, "lin", RunnerStage::Listening)], 0);
    let asked = at(&idle, 5, &plan_pass(&idle));
    let mut draining = idle.clone();
    draining.hosts[0].draining = true;
    draining.hosts[0].admission_open = false;

    // when: the run stops, or the host drains, a minute later and once the wait is over
    let stop = |minutes: u64| {
        let mut later = idle.clone();
        later.now = Millis::new(idle.now.get() + minutes * MINUTE);
        later.memory = asked.memory.clone();
        stopping_pass(plan_pass, &later, &host_id("h1"))
    };

    // then
    assert_eq!(retired(&asked.commands), vec![(1, RetireReason::Surplus)]);
    for early in [stop(6), at(&draining, 6, &asked)] {
        assert!(retired(&early.commands).is_empty(), "{:?}", early.commands);
    }
    for late in [stop(10), at(&draining, 10, &asked)] {
        assert_eq!(retired(&late.commands), vec![(1, RetireReason::Drain)]);
    }
}

#[test]
fn should_ask_again_at_once_when_the_retirement_was_not_decided() {
    // given: the drain's request was planned and its save failed
    let first = draining_runner(0, PassMemory::default(), false);
    let mut memory = plan_pass(&first).memory;
    not_asked(&mut memory, &first.memory, AttemptId::from_u128(1));

    // when
    let next = plan_pass(&draining_runner(0, memory, false));

    // then
    assert_eq!(retired(&next.commands), vec![(1, RetireReason::Drain)]);
}

#[test]
fn should_plan_nothing_more_when_a_pass_is_repeated_on_its_own_result() {
    // given: two hosts, two pools with jobs
    let hosts = vec![
        host("h1", &[("a", 3), ("b", 3)]),
        host("h2", &[("a", 3), ("b", 3)]),
    ];
    let pools = vec![linux("a", Some(4)), linux("b", Some(2))];
    let mut state = inputs(hosts, pools);

    // when: each pass's commands are applied as the aggregates would, then a pass again: the
    // reservations, then their starts (P2, CP-10), then nothing
    let first = plan_pass(&state);
    apply(&mut state, &first);
    let second = plan_pass(&state);
    apply(&mut state, &second);
    let third = plan_pass(&state);

    // then
    assert_eq!(reserves(&first.commands).len(), 6);
    assert!(started(&first.commands).is_empty());
    assert_eq!(started(&second.commands).len(), 6);
    assert_eq!(second.commands.len(), 6, "{:?}", second.commands);
    assert!(third.commands.is_empty(), "{:?}", third.commands);
}

/// Applies `pass` to `state` as the aggregates would: a reservation is a lease not started yet
/// (numbered from 101), a start makes it preparing, a capacity input is the scale set's.
fn apply(state: &mut PassInputs, pass: &Pass) {
    let leased = state.hosts.iter().map(|h| h.leases.len()).sum::<usize>();
    let mut n = 100 + u128::try_from(leased).unwrap_or(0);
    for command in &pass.commands {
        match command {
            PassCommand::ReserveSlot { host_id, pool, .. } => {
                n += 1;
                if let Some(h) = state.hosts.iter_mut().find(|h| &h.host_id == host_id) {
                    h.leases
                        .push(lease(n, pool.as_str(), RunnerStage::NotStarted));
                }
            }
            PassCommand::Start { attempt_id, .. } => {
                for l in state.hosts.iter_mut().flat_map(|h| h.leases.iter_mut()) {
                    if &l.attempt_id == attempt_id {
                        l.stage = RunnerStage::Preparing;
                    }
                }
            }
            PassCommand::ApplyCapacity { pool, capacity } => {
                if let Some(p) = state.pools.iter_mut().find(|p| &p.pool == pool) {
                    p.scale_set = p.scale_set.map(|s| ScaleSetView {
                        capacity: *capacity,
                        ..s
                    });
                }
            }
            _ => {}
        }
    }
    state.memory = pass.memory.clone();
}

fn started(commands: &[PassCommand]) -> Vec<u128> {
    commands
        .iter()
        .filter_map(|c| match c {
            PassCommand::Start { attempt_id, .. } => Some(attempt_id.as_u128()),
            _ => None,
        })
        .collect()
}

#[test]
fn should_start_a_reserved_lease_only_when_its_host_admits_and_its_pin_is_placed() {
    // given: a reservation not started yet on an open host whose pin is placed, and the same
    // reservation where the pin has no base, the pool is paused, its gate or the pool's terms
    // there are closed, in safe mode, and past the start grace (a draining host releases it at
    // once: `should_release_an_unstarted_lease_at_once_when_its_host_drains`)
    let mut open = host("h1", &[("lin", 4)]);
    open.leases = vec![lease(1, "lin", RunnerStage::NotStarted)];
    let mut unplaced = open.clone();
    unplaced.placed.clear();
    let mut closed = open.clone();
    closed.admission_open = false;
    let mut terms_closed = open.clone();
    if let Some(t) = terms_closed.terms.get_mut(&pool("lin")) {
        t.open = false;
    }
    let mut paused = linux("lin", Some(1));
    paused.mode = PoolMode::Paused;
    let mut safe = inputs(vec![open.clone()], vec![linux("lin", Some(1))]);
    safe.safe_mode = true;
    let mut late = inputs(vec![open.clone()], vec![linux("lin", Some(1))]);
    late.memory.unstarted_since.insert(
        AttemptId::from_u128(1),
        Millis::new(late.now.get() - 2 * MINUTE),
    );

    // when
    let pass = plan_pass(&inputs(vec![open.clone()], vec![linux("lin", Some(1))]));
    let waiting = [
        plan_pass(&inputs(vec![unplaced], vec![linux("lin", Some(1))])),
        plan_pass(&inputs(vec![open], vec![paused])),
        plan_pass(&inputs(vec![closed], vec![linux("lin", Some(1))])),
        plan_pass(&inputs(vec![terms_closed], vec![linux("lin", Some(1))])),
        plan_pass(&safe),
    ];
    let released = plan_pass(&late);

    // then: started where it would be admitted; elsewhere it waits, neither started nor
    // released before the grace; past the grace it is released, not started
    assert_eq!(started(&pass.commands), vec![1]);
    for other in &waiting {
        assert!(started(&other.commands).is_empty(), "{:?}", other.commands);
        assert!(
            !other
                .commands
                .iter()
                .any(|c| matches!(c, PassCommand::ReleaseSlot { .. })),
            "{:?}",
            other.commands
        );
    }
    assert!(started(&released.commands).is_empty());
    assert!(released.commands.contains(&PassCommand::ReleaseSlot {
        host_id: host_id("h1"),
        attempt_id: AttemptId::from_u128(1),
        evidence: ReleaseEvidence::AttemptNeverStarted,
    }));
}

#[test]
fn should_admit_nothing_when_the_breaker_tripped_and_the_hosts_terms_are_still_open() {
    // given: three trusted jobs, a prepared VM and a reservation not started, on a host whose
    // applied terms are open; the breaker then trips, the terms pass still to come
    let mut h = host("h1", &[("lin", 8)]);
    h.leases = vec![
        lease(1, "lin", RunnerStage::Prepared),
        lease(2, "lin", RunnerStage::NotStarted),
    ];
    let open = inputs(vec![h], vec![linux("lin", Some(3))]);
    let mut tripped = open.clone();
    tripped.pools[0].tripped = true;
    let mut applied = tripped.clone();
    for terms in applied.hosts[0].terms.values_mut() {
        terms.open = false;
    }

    // when
    let (before, after, later) = (plan_pass(&open), plan_pass(&tripped), plan_pass(&applied));

    // then: one reserved, one started and one granted before; none after, and the pass plans
    // what it does once the host has the closed terms
    let admits = |pass: &Pass| {
        pass.commands
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    PassCommand::ReserveSlot { .. }
                        | PassCommand::Start { .. }
                        | PassCommand::Activate { .. }
                )
            })
            .count()
    };
    assert_eq!(admits(&before), 3, "{:?}", before.commands);
    assert_eq!(admits(&after), 0, "{:?}", after.commands);
    assert_eq!(after.commands, later.commands);
}

#[test]
fn should_start_no_reservation_on_a_host_when_a_refusal_holds_it_until_a_newer_report() {
    // given: two jobs; one attempt's clone was refused insufficient_resources on h1, and a
    // second reservation there is not started yet
    let mut h = host("h1", &[("lin", 8)]);
    let mut refused = lease(1, "lin", RunnerStage::Preparing);
    refused.refusal = Some(7);
    h.leases = vec![refused, lease(2, "lin", RunnerStage::NotStarted)];
    let first = inputs(vec![h], vec![linux("lin", Some(2))]);

    // when: a pass reads the refusal, another runs on the same report, then on a newer one
    let held = plan_pass(&first);
    let mut again = first.clone();
    again.memory = held.memory.clone();
    let still = plan_pass(&again);
    let mut newer = again.clone();
    newer.hosts[0].report = Some(report(2, 64, 8));
    newer.memory = still.memory.clone();
    let reread = plan_pass(&newer);

    // then: the held host starts nothing (each start would spend its tries on the same
    // refusal); once a newer report is applied, the reservation is started
    assert!(started(&held.commands).is_empty(), "{:?}", held.commands);
    assert!(started(&still.commands).is_empty(), "{:?}", still.commands);
    assert_eq!(started(&reread.commands), vec![2]);
}

#[test]
fn should_start_no_reservation_when_the_hosts_report_admits_no_vm_of_its_size() {
    // given: a reservation not started, and reports that deliver nothing in a dimension it needs
    // (as the inbox records pressure there), or only in one it does not need
    let on = |change: fn(&mut ReportedCapacity)| {
        let mut h = host("h1", &[("lin", 4)]);
        h.leases = vec![lease(1, "lin", RunnerStage::NotStarted)];
        if let Some(r) = h.report.as_mut() {
            change(&mut r.capacity);
        }
        inputs(vec![h], vec![linux("lin", Some(1))])
    };
    let no_memory = on(|c| c.total.memory_bytes = 0);
    let no_disk = on(|c| c.total.disk_bytes = 0);
    let no_macos = on(|c| c.macos_guests = 0);
    let mut late = no_memory.clone();
    late.memory.unstarted_since.insert(
        AttemptId::from_u128(1),
        Millis::new(late.now.get() - 2 * MINUTE),
    );

    // when
    let waiting = [plan_pass(&no_memory), plan_pass(&no_disk)];
    let linux_only = plan_pass(&no_macos);
    let released = plan_pass(&late);

    // then: it waits without a start until the start grace releases it; a Linux VM needs no
    // macOS slot, so there it starts
    for pass in &waiting {
        assert!(started(&pass.commands).is_empty(), "{:?}", pass.commands);
    }
    assert_eq!(started(&linux_only.commands), vec![1]);
    assert!(released.commands.contains(&PassCommand::ReleaseSlot {
        host_id: host_id("h1"),
        attempt_id: AttemptId::from_u128(1),
        evidence: ReleaseEvidence::AttemptNeverStarted,
    }));
}

#[test]
fn should_keep_and_grant_a_prepared_vm_when_its_host_comes_under_pressure() {
    // given: a prepared VM and one trusted job, on a host whose memory delivers nothing any more
    let mut h = host("h1", &[("lin", 4)]);
    h.leases = vec![prepared(1, "lin", 1)];
    if let Some(r) = h.report.as_mut() {
        r.capacity.total.memory_bytes = 0;
    }

    // when
    let pass = plan_pass(&inputs(vec![h], vec![trusted(1, 1)]));

    // then: it is granted the job, and neither retired nor joined by another VM
    assert!(
        pass.commands.iter().any(|c| matches!(
            c,
            PassCommand::Activate { attempt_id, .. } if *attempt_id == AttemptId::from_u128(1)
        )),
        "{:?}",
        pass.commands
    );
    assert!(
        !pass.commands.iter().any(|c| matches!(
            c,
            PassCommand::Retire { .. } | PassCommand::ReserveSlot { .. }
        )),
        "{:?}",
        pass.commands
    );
}

#[test]
fn should_retire_no_prepared_vm_as_surplus_when_a_job_waits_and_others_are_preparing() {
    // given: one trusted job no runner may start for yet (the session is not active), its
    // prepared VM and two more preparing, the surplus by the old count seen long ago
    let mut waits = trusted(1, 1);
    waits.scale_set = waits.scale_set.map(|s| ScaleSetView { active: false, ..s });
    let mut h = host("h1", &[("lin", 4)]);
    h.leases = vec![
        prepared(1, "lin", 1),
        lease(2, "lin", RunnerStage::Preparing),
        lease(3, "lin", RunnerStage::Preparing),
    ];
    let mut state = inputs(vec![h.clone()], vec![waits.clone()]);
    state
        .memory
        .surplus_since
        .insert(pool("lin"), Millis::new(0));
    let mut ready = h;
    ready.leases = vec![
        prepared(1, "lin", 1),
        prepared(2, "lin", 2),
        prepared(3, "lin", 3),
    ];
    let mut later = inputs(vec![ready], vec![waits]);
    later
        .memory
        .surplus_since
        .insert(pool("lin"), Millis::new(0));

    // when
    let pass = plan_pass(&state);
    let once_prepared = plan_pass(&later);

    // then: the prepared VM the job waits for is kept; once the others are prepared too, the
    // two beyond the job are the surplus
    let need = pass.needs.get(&pool("lin")).copied().unwrap_or_default();
    assert_eq!((need.shortfall, need.surplus, need.waiting), (1, 0, 0));
    assert!(retired(&pass.commands).is_empty(), "{:?}", pass.commands);
    assert_eq!(
        retired(&once_prepared.commands),
        vec![(3, RetireReason::Surplus), (2, RetireReason::Surplus)]
    );
}

fn activated(commands: &[PassCommand]) -> Vec<u128> {
    commands
        .iter()
        .filter_map(|c| match c {
            PassCommand::Activate { attempt_id, .. } => Some(attempt_id.as_u128()),
            _ => None,
        })
        .collect()
}

/// A prepared lease of `pool_name` that became Prepared at `at` (minutes).
fn prepared(n: u128, pool_name: &str, at: u64) -> LeaseView {
    let mut l = lease(n, pool_name, RunnerStage::Prepared);
    l.prepared_at = Some(Millis::new(at * MINUTE));
    l
}

/// `linux("lin", assigned)` whose scale set knows `waiting` classified-trusted jobs.
fn trusted(assigned: u32, waiting: u32) -> PoolView {
    let mut p = linux("lin", Some(assigned));
    p.scale_set = p.scale_set.map(|s| ScaleSetView { waiting, ..s });
    p
}

#[test]
fn should_grant_within_the_shortfall_and_the_trusted_room_when_attempts_are_prepared() {
    // given: 3 jobs assigned, 1 listening runner (idle), 3 prepared VMs, the newest first
    let mut h = host("h1", &[("lin", 10)]);
    h.leases = vec![
        lease(1, "lin", RunnerStage::Listening),
        prepared(5, "lin", 3),
        prepared(4, "lin", 2),
        prepared(3, "lin", 1),
    ];

    // when: two trusted jobs wait (room for one beside the idle runner), then five
    let narrow = plan_pass(&inputs(vec![h.clone()], vec![trusted(3, 2)]));
    let wide = plan_pass(&inputs(vec![h], vec![trusted(3, 5)]));

    // then: the room bounds the first, the shortfall (3 - 1) the second; the oldest first
    assert_eq!(activated(&narrow.commands), vec![3]);
    assert_eq!(activated(&wide.commands), vec![3, 4]);
    assert!(retired(&wide.commands).is_empty());
}

#[test]
fn should_grant_nothing_when_no_runner_may_start() {
    // given: two jobs assigned and two prepared VMs
    let mut h = host("h1", &[("lin", 10)]);
    h.leases = vec![prepared(1, "lin", 1), prepared(2, "lin", 2)];
    let no_trusted = trusted(2, 0);
    let mut inactive = trusted(2, 2);
    inactive.scale_set = inactive
        .scale_set
        .map(|s| ScaleSetView { active: false, ..s });
    let mut held = trusted(2, 2);
    held.scale_set = held.scale_set.map(|s| ScaleSetView {
        capacity: Capacity {
            mode: WireMode::Paused,
            ..s.capacity
        },
        ..s
    });
    let mut paused = trusted(2, 2);
    paused.mode = PoolMode::Paused;
    let mut no_scale_set = trusted(2, 2);
    no_scale_set.scale_set = None;
    let mut safe = inputs(vec![h.clone()], vec![trusted(2, 2)]);
    safe.safe_mode = true;
    let mut draining = h.clone();
    draining.draining = true;
    let mut closed = h.clone();
    closed.admission_open = false;
    let mut terms_closed = h.clone();
    if let Some(t) = terms_closed.terms.get_mut(&pool("lin")) {
        t.open = false;
    }

    // when
    let passes = [
        plan_pass(&inputs(vec![h.clone()], vec![no_trusted])),
        plan_pass(&inputs(vec![h.clone()], vec![inactive])),
        plan_pass(&inputs(vec![h.clone()], vec![held])),
        plan_pass(&inputs(vec![h.clone()], vec![paused])),
        plan_pass(&inputs(vec![h], vec![no_scale_set])),
        plan_pass(&safe),
        plan_pass(&inputs(vec![draining], vec![trusted(2, 2)])),
        plan_pass(&inputs(vec![closed], vec![trusted(2, 2)])),
        plan_pass(&inputs(vec![terms_closed], vec![trusted(2, 2)])),
    ];

    // then: no trusted job, no active session, a held or paused pool, no scale set, safe mode,
    // a draining or closed host, the pool's terms closed there: nothing granted
    for pass in &passes {
        assert!(activated(&pass.commands).is_empty(), "{:?}", pass.commands);
    }
}

#[test]
fn should_activate_a_granted_lease_again_and_count_it_as_a_runner_when_its_activation_did_not_begin()
 {
    // given: one job, its lease granted but its attempt still Prepared, and a prepared VM
    let mut h = host("h1", &[("lin", 10)]);
    h.leases = vec![lease(1, "lin", RunnerStage::Granted), prepared(2, "lin", 1)];
    let mut state = inputs(vec![h], vec![trusted(1, 1)]);
    state
        .memory
        .surplus_since
        .insert(pool("lin"), Millis::new(0));

    // when
    let pass = plan_pass(&state);

    // then: the granted one is activated again; it serves the job, so nothing else is granted
    let need = pass.needs.get(&pool("lin")).copied().unwrap_or_default();
    assert_eq!(activated(&pass.commands), vec![1]);
    assert_eq!((need.runners.activating, need.shortfall), (1, 0));
    assert!(!retired(&pass.commands).iter().any(|(n, _)| *n == 1));
}

#[test]
fn should_retire_a_granted_attempt_rather_than_activate_it_when_its_scope_drains() {
    // given: a lease granted but not yet activated, on a draining host, and in a draining pool
    let mut draining = host("h1", &[("lin", 10)]);
    draining.draining = true;
    draining.leases = vec![lease(1, "lin", RunnerStage::Granted)];
    let mut open = host("h1", &[("lin", 10)]);
    open.leases = vec![lease(1, "lin", RunnerStage::Granted)];
    let mut pool_draining = trusted(1, 1);
    pool_draining.mode = PoolMode::Draining;

    // when
    let host_drain = plan_pass(&inputs(vec![draining], vec![trusted(1, 1)]));
    let pool_drain = plan_pass(&inputs(vec![open], vec![pool_draining]));

    // then
    for pass in [&host_drain, &pool_drain] {
        assert!(activated(&pass.commands).is_empty(), "{:?}", pass.commands);
        assert_eq!(retired(&pass.commands), vec![(1, RetireReason::Drain)]);
    }
}

#[test]
fn should_offer_no_runner_and_activate_nothing_when_the_process_closed_admission() {
    // given: a prepared VM, a lease granted but not yet activated, an unstarted reservation and
    // two trusted jobs, the scale set told of the runners there are
    let mut h = host("h1", &[("lin", 10)]);
    h.leases = vec![
        prepared(1, "lin", 1),
        lease(2, "lin", RunnerStage::Granted),
        lease(3, "lin", RunnerStage::NotStarted),
    ];
    let mut jobs = trusted(2, 2);
    jobs.min_prepared = 2;
    let told = |pool: &PoolView, capacity: Capacity| {
        let mut pool = pool.clone();
        pool.scale_set = pool.scale_set.map(|s| ScaleSetView { capacity, ..s });
        pool
    };
    let open = plan_pass(&inputs(vec![h.clone()], vec![jobs.clone()]));
    let before = capacity_of(&open.commands, "lin").unwrap_or(Capacity::NONE);

    // when: the same fleet under the closing, then once its input is applied
    let mut state = inputs(vec![h], vec![told(&jobs, before)]);
    state.closed = true;
    let closed = plan_pass(&state);
    let applied = capacity_of(&closed.commands, "lin").unwrap_or(before);
    state.pools = vec![told(&jobs, applied)];
    let again = plan_pass(&state);

    // then: open, both are activated; closed, the scale set is told 0 in its own mode, once,
    // and nothing is reserved, started, activated or retired
    assert_eq!(activated(&open.commands), vec![2, 1]);
    assert!(before.reported_max > 0, "{before:?}");
    assert_eq!(
        (applied.deliverable, applied.reported_max, applied.mode),
        (0, 0, WireMode::Open)
    );
    assert_eq!(closed.commands.len(), 1, "{:?}", closed.commands);
    assert!(again.commands.is_empty(), "{:?}", again.commands);
}

#[test]
fn should_retire_no_attempt_it_grants_when_a_surplus_has_lasted() {
    // given: one trusted job, two prepared VMs and three preparing (a surplus by the count),
    // the surplus seen long ago
    let mut h = host("h1", &[("lin", 10)]);
    h.leases = vec![
        prepared(1, "lin", 1),
        prepared(2, "lin", 2),
        lease(3, "lin", RunnerStage::Preparing),
        lease(4, "lin", RunnerStage::Preparing),
        lease(5, "lin", RunnerStage::Preparing),
    ];
    let mut state = inputs(vec![h], vec![trusted(1, 1)]);
    state
        .memory
        .surplus_since
        .insert(pool("lin"), Millis::new(0));

    // when
    let pass = plan_pass(&state);

    // then: the oldest is granted and never also retired
    assert_eq!(activated(&pass.commands), vec![1]);
    assert!(!retired(&pass.commands).iter().any(|(n, _)| *n == 1));
}

/// One host holding `leases` of `lin`, and the pool with `jobs` trusted jobs waiting.
fn runners(leases: Vec<LeaseView>, jobs: u32) -> PassInputs {
    let mut h = host("h1", &[("lin", 10)]);
    h.leases = leases;
    inputs(vec![h], vec![trusted(jobs, jobs)])
}

/// The pass over `state` `minutes` after `first`, with what the pass before it remembered.
fn at(state: &PassInputs, minutes: u64, before: &Pass) -> Pass {
    let mut later = state.clone();
    later.now = Millis::new(state.now.get() + minutes * MINUTE);
    later.memory = before.memory.clone();
    plan_pass(&later)
}

#[test]
fn should_reserve_nothing_when_the_assigned_jobs_are_refused_or_pending() {
    // given: three jobs assigned, none of them trusted; then one classified trusted
    let h = host("h1", &[("lin", 10)]);
    let mut ahead = trusted(3, 0);
    ahead.min_prepared = 1;

    // when
    let none = plan_pass(&inputs(vec![h.clone()], vec![trusted(3, 0)]));
    let one = plan_pass(&inputs(vec![h.clone()], vec![trusted(3, 1)]));
    let configured = plan_pass(&inputs(vec![h], vec![ahead]));

    // then: no VM for a refused or pending job, one for the trusted one, and the VMs the
    // operator keeps ahead of demand are no more than they configured
    assert!(reserves(&none.commands).is_empty(), "{:?}", none.commands);
    assert_eq!(reserves(&one.commands).len(), 1);
    assert_eq!(reserves(&configured.commands).len(), 1);
}

#[test]
fn should_reserve_for_each_trusted_job_when_other_runners_are_busy() {
    // given: four jobs assigned, two on busy runners and two waiting; then a VM on its way for
    // one of those, and a runner exited with no job beside it
    let mut h = host("h1", &[("lin", 10)]);
    h.leases = vec![
        lease(1, "lin", RunnerStage::Busy),
        lease(2, "lin", RunnerStage::Busy),
    ];
    let mut partly = h.clone();
    partly.leases.push(lease(3, "lin", RunnerStage::Preparing));
    partly.leases.push(lease(4, "lin", RunnerStage::Ending));

    // when
    let both = plan_pass(&inputs(vec![h], vec![trusted(4, 2)]));
    let other = plan_pass(&inputs(vec![partly], vec![trusted(4, 2)]));

    // then
    assert_eq!(reserves(&both.commands).len(), 2);
    assert_eq!(reserves(&other.commands).len(), 1);
}

#[test]
fn should_retire_a_listening_runner_only_after_the_hysteresis_when_no_trusted_job_waits() {
    // given: a listening runner whose job was cancelled, while GitHub counts a refused job
    let mut state = runners(vec![lease(1, "lin", RunnerStage::Listening)], 0);
    state.pools = vec![trusted(1, 0)];

    // when
    let seen = plan_pass(&state);
    let early = at(&state, 4, &seen);
    let late = at(&state, 5, &early);

    // then
    assert!(retired(&seen.commands).is_empty());
    assert!(retired(&early.commands).is_empty());
    assert_eq!(retired(&late.commands), vec![(1, RetireReason::Surplus)]);
}

#[test]
fn should_retire_a_paused_pools_listening_runner_when_its_surplus_lasted() {
    // given
    let mut state = runners(vec![lease(1, "lin", RunnerStage::Listening)], 0);
    state.pools[0].mode = PoolMode::Paused;

    // when
    let seen = plan_pass(&state);
    let late = at(&state, 5, &seen);

    // then: it holds its slot while paused as much as while open
    assert_eq!(retired(&late.commands), vec![(1, RetireReason::Surplus)]);
}

#[test]
fn should_retire_only_the_runners_beyond_the_waiting_jobs_when_a_surplus_lasted() {
    // given: three listening runners and one job that waits; and one runner for one job
    let three = runners(
        (1..=3)
            .map(|n| lease(n, "lin", RunnerStage::Listening))
            .collect(),
        1,
    );
    let needed = runners(vec![lease(1, "lin", RunnerStage::Listening)], 1);

    // when
    let late = at(&three, 5, &plan_pass(&three));
    let kept = at(&needed, 60, &plan_pass(&needed));

    // then
    assert_eq!(
        retired(&late.commands),
        vec![(1, RetireReason::Surplus), (2, RetireReason::Surplus)]
    );
    assert!(retired(&kept.commands).is_empty(), "{:?}", kept.commands);
    assert!(kept.memory.idle_since.is_empty());
}

#[test]
fn should_restart_a_runners_hysteresis_when_it_stops_being_surplus() {
    // given: a listening runner seen surplus; three minutes later one of: a trusted job waits,
    // the session is not active, the pass is in safe mode, its host drains, its lease is
    // quarantined, its retirement is requested
    let state = runners(vec![lease(1, "lin", RunnerStage::Listening)], 0);
    let seen = plan_pass(&state);
    let job = runners(vec![lease(1, "lin", RunnerStage::Listening)], 1);
    let mut inactive = state.clone();
    inactive.pools[0].scale_set = inactive.pools[0]
        .scale_set
        .map(|s| ScaleSetView { active: false, ..s });
    let mut safe = state.clone();
    safe.safe_mode = true;
    let mut draining = state.clone();
    draining.hosts[0].draining = true;
    let mut quarantined = state.clone();
    quarantined.hosts[0].leases[0].quarantined = true;
    let mut retiring = state.clone();
    retiring.hosts[0].leases[0].retiring = true;

    // when: the surplus is back six minutes after it was first seen, then for five more
    for between in [job, inactive, safe, draining, quarantined, retiring] {
        let gone = at(&between, 3, &seen);
        let back = at(&state, 6, &gone);
        let still = at(&state, 10, &back);
        let late = at(&state, 11, &still);

        // then: its time starts again
        assert!(retired(&back.commands).is_empty(), "{between:?}");
        assert!(retired(&still.commands).is_empty(), "{between:?}");
        assert_eq!(retired(&late.commands), vec![(1, RetireReason::Surplus)]);
    }
}

#[test]
fn should_wait_the_hysteresis_again_when_a_retirement_was_withdrawn() {
    // given: a surplus runner retired after the hysteresis; GitHub answered busy and the
    // retirement was withdrawn before the next pass, the job's start not read yet
    let state = runners(vec![lease(1, "lin", RunnerStage::Listening)], 0);
    let requested = at(&state, 5, &plan_pass(&state));

    // when
    let next = at(&state, 6, &requested);
    let late = at(&state, 11, &next);

    // then: it is not asked again at once
    assert_eq!(retired(&requested.commands).len(), 1);
    assert!(retired(&next.commands).is_empty(), "{:?}", next.commands);
    assert_eq!(retired(&late.commands).len(), 1);
}

#[test]
fn should_time_each_runner_on_its_own_when_others_come_and_go() {
    // given: a busy pool: at every pass, for longer than the hysteresis, another runner is still
    // read listening though its job has just left the waiting ones
    let with = |n: u128| runners(vec![lease(n, "lin", RunnerStage::Listening)], 0);
    let mut pass = plan_pass(&with(1));

    // when
    for minute in 1..=8 {
        pass = at(&with(u128::from(minute) + 1), minute, &pass);

        // then: each was seen for one pass only, so none is retired
        assert!(retired(&pass.commands).is_empty(), "{:?}", pass.commands);
    }
}

fn generated() -> impl Strategy<Value = (PassInputs, u64)> {
    let lease_strategy = (
        1_u128..40,
        prop_oneof![Just("a"), Just("b"), Just("c")],
        0_usize..8,
        any::<bool>(),
    );
    let host_strategy = (
        prop_oneof![Just("h1"), Just("h2"), Just("h3")],
        8_u64..64,
        1_u32..8,
        any::<bool>(),
        proptest::collection::vec(lease_strategy, 0..6),
    );
    (
        proptest::collection::vec(host_strategy, 1..4),
        proptest::collection::vec((0_u32..6, 0_u32..2, any::<bool>(), 0_u32..5), 3),
        any::<u64>(),
    )
        .prop_map(|(hosts, pools, seed)| {
            let stages = [
                RunnerStage::NotStarted,
                RunnerStage::Preparing,
                RunnerStage::Prepared,
                RunnerStage::Granted,
                RunnerStage::Activating,
                RunnerStage::Listening,
                RunnerStage::Busy,
                RunnerStage::Ending,
                RunnerStage::Gone(ReleaseEvidence::VmDeleted),
            ];
            let names = ["a", "b", "c"];
            let mut seen = std::collections::BTreeSet::new();
            let mut named = std::collections::BTreeSet::new();
            let hosts = hosts
                .into_iter()
                .filter(|(name, ..)| named.insert(*name))
                .map(|(name, memory, slots, open, leases)| {
                    let mut h = host(name, &[("a", 3), ("b", 2), ("c", 4)]);
                    h.report = Some(report(1, memory, slots));
                    h.admission_open = open;
                    h.leases = leases
                        .into_iter()
                        .filter(|(n, ..)| seen.insert(*n))
                        .map(|(n, p, stage, refused)| {
                            let mut l = lease(n, p, stages[stage % stages.len()]);
                            l.refusal = refused.then_some(1);
                            l
                        })
                        .collect();
                    h
                })
                .collect();
            let pools = pools
                .into_iter()
                .zip(names)
                .map(|((assigned, min_prepared, on_demand, waiting), name)| {
                    let mut p = linux(name, Some(assigned));
                    p.min_prepared = min_prepared;
                    p.scale_set = p.scale_set.map(|s| ScaleSetView { waiting, ..s });
                    if on_demand {
                        p.policy = demand;
                    }
                    p
                })
                .collect();
            (inputs(hosts, pools), seed)
        })
}

fn shuffled<T>(mut items: Vec<T>, seed: u64) -> Vec<T> {
    let mut state = seed | 1;
    for i in (1..items.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let j = usize::try_from(state % (i as u64 + 1)).unwrap_or(0);
        items.swap(i, j);
    }
    items
}

proptest! {
    #[test]
    fn should_plan_the_same_pass_when_inputs_are_permuted((inputs, seed) in generated()) {
        // given
        let mut permuted = inputs.clone();
        permuted.hosts = shuffled(permuted.hosts, seed)
            .into_iter()
            .map(|mut h| {
                h.leases = shuffled(h.leases, seed.rotate_left(7));
                h
            })
            .collect();
        permuted.pools = shuffled(permuted.pools, seed.rotate_left(3));

        // when
        let once = plan_pass(&inputs);
        let twice = plan_pass(&inputs);
        let other = plan_pass(&permuted);

        // then
        prop_assert_eq!(&once, &twice);
        prop_assert_eq!(&once, &other);
    }

    #[test]
    fn should_grant_within_the_shortfall_and_the_trusted_room_when_inputs_are_random((inputs, _seed) in generated()) {
        // given: random hosts, leases (granted ones included) and pools with trusted jobs

        // when
        let pass = plan_pass(&inputs);

        // then: per pool, the fresh grants (of Prepared leases) are within the shortfall and
        // the room beside the idle runners; a granted lease is activated again; nothing granted
        // is retired in the same pass
        let leases: BTreeMap<u128, (&str, RunnerStage, bool)> = inputs
            .hosts
            .iter()
            .flat_map(|h| h.leases.iter().map(move |l| (h, l)))
            .map(|(h, l)| (l.attempt_id.as_u128(), (l.pool.as_str(), l.stage, h.draining)))
            .collect();
        let granted = activated(&pass.commands);
        let retired_now: Vec<u128> = retired(&pass.commands).into_iter().map(|(n, _)| n).collect();
        for pool_view in &inputs.pools {
            let name = pool_view.pool.as_str();
            let need = pass.needs.get(&pool_view.pool).copied().unwrap_or_default();
            let fresh = granted
                .iter()
                .filter(|n| {
                    leases
                        .get(n)
                        .is_some_and(|(p, stage, _)| *p == name && *stage == RunnerStage::Prepared)
                })
                .count();
            let fresh = u32::try_from(fresh).unwrap_or(u32::MAX);
            let waiting = pool_view.scale_set.map_or(0, |s| s.waiting);
            let idle = need.runners.activating + need.runners.listening;
            let room = waiting.saturating_sub(idle).min(need.shortfall);
            prop_assert!(fresh <= room, "{name}: {fresh} > {room}");
        }
        for (n, (_, stage, _)) in &leases {
            if *stage == RunnerStage::Granted {
                prop_assert!(granted.contains(n), "granted {n} not activated");
            }
        }
        for n in &granted {
            prop_assert!(!retired_now.contains(n), "{n} granted and retired");
            let planned = leases.get(n).is_some_and(|(_, stage, draining)| {
                *stage == RunnerStage::Granted || (*stage == RunnerStage::Prepared && !draining)
            });
            prop_assert!(planned, "{n} activated from another stage");
        }
    }

    #[test]
    fn should_reserve_and_retire_within_the_trusted_jobs_when_inputs_are_random(
        (inputs, _seed) in generated(), paused in any::<bool>()
    ) {
        // given: random hosts, leases and pools, every surplus seen long ago
        let mut inputs = inputs;
        if paused {
            inputs.pools[0].mode = PoolMode::Paused;
        }
        for h in &inputs.hosts {
            for l in &h.leases {
                inputs.memory.idle_since.insert(l.attempt_id, Millis::new(0));
            }
        }

        // when
        let pass = plan_pass(&inputs);

        // then: per pool, counted from the leases: no more reservations than trusted jobs (and
        // `min_prepared`) that no idle runner or VM on its way serves, and listening runners
        // retired only beyond the jobs that wait, all of those that are
        let listening_retired: Vec<u128> = retired(&pass.commands)
            .into_iter()
            .filter(|(_, reason)| *reason == RetireReason::Surplus)
            .map(|(n, _)| n)
            .collect();
        for view in &inputs.pools {
            let count = |stages: &[RunnerStage]| {
                let n = inputs
                    .hosts
                    .iter()
                    .flat_map(|h| &h.leases)
                    .filter(|l| l.pool == view.pool && stages.contains(&l.stage))
                    .count();
                u32::try_from(n).unwrap_or(u32::MAX)
            };
            let jobs = view.scale_set.map_or(0, |s| s.waiting.min(s.assigned.unwrap_or(0)));
            let listening = count(&[RunnerStage::Listening]);
            let idle = listening + count(&[RunnerStage::Activating, RunnerStage::Granted]);
            let coming = count(&[
                RunnerStage::NotStarted,
                RunnerStage::Preparing,
                RunnerStage::Prepared,
            ]);
            let wanted = (jobs.saturating_sub(idle) + view.min_prepared).saturating_sub(coming);
            let name = view.pool.as_str();
            let reserved = reserves(&pass.commands).iter().filter(|(_, p)| p == name).count();
            prop_assert!(reserved as u64 <= u64::from(wanted), "{name}: {reserved} > {wanted}");
            let gone = inputs
                .hosts
                .iter()
                .flat_map(|h| &h.leases)
                .filter(|l| l.pool == view.pool && l.stage == RunnerStage::Listening)
                .filter(|l| listening_retired.contains(&l.attempt_id.as_u128()))
                .count();
            prop_assert_eq!(gone as u64, u64::from(listening.saturating_sub(jobs)), "{}", name);
        }
    }

    #[test]
    fn should_start_only_unstarted_leases_where_the_host_admits_when_inputs_are_random((inputs, _seed) in generated()) {
        // given: random hosts, leases (some not started) and pools

        // when
        let pass = plan_pass(&inputs);

        // then: a start is planned only for a lease not started yet, on a host that is open,
        // not draining and holds the pool's pin, and never for a lease the pass releases
        let released: Vec<AttemptId> = pass
            .commands
            .iter()
            .filter_map(|c| match c {
                PassCommand::ReleaseSlot { attempt_id, .. } => Some(*attempt_id),
                _ => None,
            })
            .collect();
        for command in &pass.commands {
            let PassCommand::Start { host_id, attempt_id } = command else {
                continue;
            };
            let host = inputs.hosts.iter().find(|h| &h.host_id == host_id);
            let lease = host.and_then(|h| h.leases.iter().find(|l| &l.attempt_id == attempt_id));
            prop_assert!(lease.is_some_and(|l| l.stage == RunnerStage::NotStarted), "{attempt_id}");
            prop_assert!(host.is_some_and(|h| h.admission_open && !h.draining), "{host_id}");
            prop_assert!(!released.contains(attempt_id), "{attempt_id} started and released");
            prop_assert!(!inputs.safe_mode);
        }
    }

    #[test]
    fn should_reserve_within_each_hosts_carve_outs_when_inputs_are_random((inputs, _seed) in generated()) {
        // given: random hosts, leases and pools, at least one host
        prop_assume!(!inputs.hosts.is_empty());

        // when
        let pass = plan_pass(&inputs);

        // then: per host and pool, reservations never exceed the carve-out (I24, I03), and a
        // closed or held host gets none (I26)
        let mut per: BTreeMap<(String, String), u32> = BTreeMap::new();
        for (host_id, pool_name) in reserves(&pass.commands) {
            *per.entry((host_id, pool_name)).or_default() += 1;
        }
        for ((host_id, pool_name), n) in per {
            let report = pass
                .reports
                .iter()
                .find(|(h, _)| h.as_str() == host_id)
                .map(|(_, r)| r.clone());
            let carve = report
                .and_then(|r| r.pools.into_iter().find(|l| l.pool.as_str() == pool_name))
                .map_or(0, |l| l.carve_out);
            prop_assert!(n <= carve, "{host_id} {pool_name}: {n} > {carve}");
            let open = inputs
                .hosts
                .iter()
                .find(|h| h.host_id.as_str() == host_id)
                .is_some_and(|h| h.admission_open && h.leases.iter().all(|l| l.refusal.is_none()));
            prop_assert!(open, "{host_id} closed or held");
        }
        for pool_name in pass.needs.keys() {
            if let Some(capacity) = capacity_of(&pass.commands, pool_name.as_str()) {
                prop_assert!(capacity.reported_max <= capacity.deliverable);
            }
        }
    }
}
