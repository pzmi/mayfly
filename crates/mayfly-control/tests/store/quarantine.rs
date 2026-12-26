//! Quarantine over a real store (P16, CP-06; component level): the case and the lease of a
//! quarantined attempt, its escalation, and an operator's resolution. F46 is here; the
//! aggregate's own rules are `mayfly-control-domain`'s `tests/quarantine`.

use std::path::Path;

use mayfly_control::commands::CommandError;
use mayfly_control::delivery::ConsumerError;
use mayfly_control::inventories::Inventories;
use mayfly_control::quarantine::{
    Escalated, Escalation, QuarantinePolicy, Raised, Resolution, inspect, resolve,
};
use mayfly_control::queries;
use mayfly_control::store::{Outcome, SaveRequest};
use mayfly_control_domain::attempt::{
    AttemptEvent, AttemptQuarantined, AttemptState, DirectiveKind, GuestOs, Phase,
    QuarantineReason, RetireReason, VmCondition, evolve, says_stopped,
};
use mayfly_control_domain::host::{
    ApplyPoolTerms, Holds as LeaseHolds, Host, HostCommand, LeasePhase, ReserveSlot,
};
use mayfly_control_domain::operations::quarantine::{
    CasePhase, Disposition, EscalateAfter, EscalationLevel, Holds, QuarantineCase,
    QuarantineCaseCommand, QuarantineCaseEvent,
};
use mayfly_control_domain::pool::TrustTier;
use mayfly_control_domain::{
    Actor, Aggregate, Command, DomainEvent as _, EventKind, EventSet as _,
};
use mayfly_domain::{
    AttemptId, CommandId, Epoch, HostId, Millis, PoolName, ProviderInstanceId, Resources, Sample,
};
use mayfly_testkit::attempts::instance;
use mayfly_testkit::block_on;
use mayfly_testkit::failing::attempt_stream;
use mayfly_testkit::fleet::{EPOCH, GIB};
use mayfly_testkit::golden;
use mayfly_testkit::held::{HeldAttempts, OPERATOR, Policy, VM};

const HOUR: Millis = Millis::new(3_600_000);
const POLICY: Actor = Actor::Automation {
    policy: "quarantine_policy",
};

fn id(n: u128) -> AttemptId {
    AttemptId::from_u128(n)
}

/// Attempt 1 quarantined, its case opened.
fn held() -> HeldAttempts {
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.quarantine(1, QuarantineReason::ForensicRetention);
    assert_eq!(kit.deliver(1), Ok(()));
    kit
}

fn escalate(kit: &HeldAttempts, run_epoch: Epoch) -> Escalated {
    let escalation = Escalation::new(kit.store(), run_epoch, EscalateAfter::default());
    block_on(escalation.pass()).unwrap_or_else(|e| panic!("{e}"))
}

fn ask(kit: &HeldAttempts, n: u128, resolution: Resolution) -> Result<(), CommandError> {
    ask_as(kit, n, resolution, OPERATOR)
}

fn ask_as(
    kit: &HeldAttempts,
    n: u128,
    resolution: Resolution,
    actor: Actor,
) -> Result<(), CommandError> {
    block_on(resolve(
        kit.store(),
        &kit.inventories,
        id(n),
        resolution,
        actor,
        EPOCH,
    ))
}

const fn refused(code: &'static str) -> Result<(), CommandError> {
    Err(CommandError::Refused(code))
}

fn opened(kit: &HeldAttempts, n: u128) -> usize {
    kit.case_events(n)
        .iter()
        .filter(|e| matches!(e, QuarantineCaseEvent::QuarantineCaseOpened(_)))
        .count()
}

fn lease(kit: &HeldAttempts, n: u128) -> Option<LeasePhase> {
    kit.host().leases.get(&id(n)).map(|lease| lease.phase)
}

/// The opening of attempt `n`'s case with no instance id recorded.
fn without_proof(n: u128) -> QuarantineCaseCommand {
    QuarantineCaseCommand::OpenCase {
        attempt_id: id(n),
        reason: QuarantineReason::OwnershipDoubt,
        instance_id: None,
        holds: Holds {
            disk_bytes: 0,
            memory_bytes: None,
            macos_guest: false,
        },
        evidence: Vec::new(),
    }
}

/// Saves `body` under the epoch after [`EPOCH`] and says whether it was accepted.
fn by_the_next_run<A: Aggregate>(kit: &HeldAttempts, instance: &str, body: A::Body) -> bool {
    let command = Command::new(
        CommandId::from_u128(0xE2),
        kit.now(),
        Epoch::new(2),
        POLICY,
        body,
    );
    let saved = block_on(
        kit.store()
            .execute::<A>(SaveRequest::new(instance, command)),
    );
    matches!(saved, Ok(Outcome::Accepted { .. }))
}

/// Saves `body` on the host and says whether it was accepted.
fn on_host(kit: &HeldAttempts, command: u128, body: HostCommand) -> bool {
    let command = Command::new(
        CommandId::from_u128(command),
        kit.now(),
        EPOCH,
        Actor::Automation {
            policy: "reconciler",
        },
        body,
    );
    let request = SaveRequest::new(HostId::sample(), command);
    let outcome = block_on(kit.store().execute::<Host>(request)).unwrap_or_else(|e| panic!("{e}"));
    matches!(outcome, Outcome::Accepted { .. })
}

#[test]
fn should_open_one_case_and_hold_the_slot_when_an_attempt_is_quarantined() {
    // given
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.quarantine(1, QuarantineReason::GuestIdentityRefused);
    let at = kit.now();

    // when: delivered twice, then again once its VM was stopped
    assert_eq!((kit.deliver(1), kit.deliver(1)), (Ok(()), Ok(())));
    let running = lease(&kit, 1);
    let stops = kit.work_off(1);
    assert_eq!(kit.deliver(1), Ok(()));

    // then
    assert!(matches!(stops.as_slice(), [DirectiveKind::StopVm { .. }]));
    let quarantined = |holds| Some(LeasePhase::Quarantined { holds });
    assert_eq!(running, quarantined(LeaseHolds::Full));
    assert_eq!(lease(&kit, 1), quarantined(LeaseHolds::DiskAndSlot));
    assert_eq!(opened(&kit, 1), 1);
    let rows = block_on(queries::quarantine_cases(kit.store().journal()))
        .unwrap_or_else(|e| panic!("{e}"));
    let row = rows.get(&id(1)).unwrap_or_else(|| panic!("no row"));
    assert!(row.open && !row.inspected);
    assert_eq!(row.reason, QuarantineReason::GuestIdentityRefused);
    assert_eq!(row.instance_id, Some(ProviderInstanceId::sample()));
    assert_eq!((row.opened_at, row.evidence.len()), (at, 1));
    assert_eq!(
        row.holds,
        Holds {
            disk_bytes: VM.disk_bytes,
            memory_bytes: Some(VM.memory_bytes),
            macos_guest: true,
        }
    );
}

#[test]
fn should_hold_no_memory_in_the_case_when_its_vm_stopped_before_it_opened() {
    // given: the stop observed before the quarantine is delivered
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.quarantine(1, QuarantineReason::GuestIdentityRefused);
    assert_eq!(kit.work_off(1).len(), 1);

    // when
    assert_eq!(kit.deliver(1), Ok(()));

    // then: the case says what is held now
    let holds = kit.case(1).case.map(|case| case.holds);
    assert_eq!(
        holds,
        Some(Holds {
            disk_bytes: VM.disk_bytes,
            memory_bytes: None,
            macos_guest: true,
        })
    );
}

/// F46: the VMs that hold a pool's whole capacity are quarantined.
#[test]
fn should_keep_the_vm_when_time_and_escalations_pass() {
    // given: both macOS guests of the host quarantined
    let mut kit = HeldAttempts::new();
    for n in [1, 2] {
        kit.appear(n);
        kit.quarantine(n, QuarantineReason::DeleteRefusedRepeatedly);
        assert_eq!(kit.deliver(n), Ok(()));
    }
    let mut worked = Vec::new();

    // when: ninety days of passes, listings, redeliveries and what the saga issues
    for _ in 0..90 {
        kit.pass_time(Millis::new(24 * HOUR.get()));
        let _ = escalate(&kit, EPOCH);
        kit.ask_and_list(true);
        for n in [1, 2] {
            assert_eq!(kit.deliver(n), Ok(()));
            worked.extend(kit.work_off(n));
        }
    }

    // then: each VM was stopped once, exists, and holds its slot; the cases reached the page
    assert_eq!(worked.len(), 2, "{worked:?}");
    assert!(
        worked
            .iter()
            .all(|kind| matches!(kind, DirectiveKind::StopVm { .. }))
    );
    for n in [1, 2] {
        assert!(kit.has_vm(n) && kit.is_held(n));
        let holds = LeaseHolds::DiskAndSlot;
        assert_eq!(lease(&kit, n), Some(LeasePhase::Quarantined { holds }));
        assert_eq!(kit.case(n).phase, CasePhase::Open);
        assert_eq!(kit.case(n).escalation, Some(EscalationLevel::Page));
    }
    // the pool admits nothing, and another pool on the host still does
    assert!(!on_host(&kit, 1, HeldAttempts::reservation(3)));
    let other = PoolName::new("lin").unwrap_or_else(|e| panic!("{e}"));
    assert!(on_host(
        &kit,
        2,
        HostCommand::ApplyPoolTerms(ApplyPoolTerms {
            pool: other.clone(),
            revision: 1,
            open: true,
            max_running: 1,
            tier: TrustTier::Trusted,
        })
    ));
    let theirs = HostCommand::ReserveSlot(ReserveSlot {
        attempt_id: id(4),
        pool: other,
        os: GuestOs::Linux,
        resources: Resources::new(GIB, GIB),
        terms_revision: 1,
    });
    assert!(on_host(&kit, 3, theirs));
}

#[test]
fn should_escalate_once_per_level_when_a_case_ages() {
    // given
    let kit = held();
    let since = kit.now().get();
    let due = |hours: u64| Some(Millis::new(since + hours * HOUR.get()));
    let raised = |level| {
        vec![Raised {
            attempt_id: id(1),
            reason: QuarantineReason::ForensicRetention,
            level,
        }]
    };

    // when: passes at 0, 4 and 4 hours, then two by a newer run at 24, and at 25
    let mut passes = vec![escalate(&kit, EPOCH)];
    kit.pass_time(Millis::new(4 * HOUR.get()));
    passes.extend([escalate(&kit, EPOCH), escalate(&kit, EPOCH)]);
    kit.pass_time(Millis::new(20 * HOUR.get()));
    passes.push(escalate(&kit, Epoch::new(2)));
    kit.pass_time(HOUR);
    passes.push(escalate(&kit, Epoch::new(2)));

    // then
    let pass = |raised, next_due| Escalated { raised, next_due };
    assert_eq!(
        passes,
        [
            pass(vec![], due(4)),
            pass(raised(EscalationLevel::Ticket), due(24)),
            pass(vec![], due(24)),
            pass(raised(EscalationLevel::Page), None),
            pass(vec![], None),
        ]
    );
    let events = kit.case_events(1);
    let levels = events
        .iter()
        .filter(|e| matches!(e, QuarantineCaseEvent::QuarantineCaseEscalated(_)))
        .count();
    assert_eq!(levels, 2);
}

#[test]
fn should_name_no_next_instant_when_a_level_could_not_be_raised() {
    // given: a case due its first level
    let kit = held();
    kit.pass_time(Millis::new(4 * HOUR.get()));

    // when: a run its stream moved past, then the current one
    let refused = escalate(&kit, Epoch::new(0));
    let raised = escalate(&kit, EPOCH);

    // then: nothing in the past to wake for, and nothing lost
    assert_eq!(refused, Escalated::default());
    assert_eq!(raised.raised.len(), 1);
}

#[test]
fn should_escalate_no_further_when_the_vm_was_seen_gone() {
    // given: a case whose VM a listing shows absent, and one an operator chose to keep
    let mut kit = held();
    kit.appear(2);
    kit.quarantine(2, QuarantineReason::ForensicRetention);
    assert_eq!(kit.deliver(2), Ok(()));
    kit.vanish(1);
    kit.list(None, true);
    assert_eq!(ask(&kit, 2, Resolution::Keep), Ok(()));

    // when
    kit.pass_time(Millis::new(48 * HOUR.get()));
    let pass = escalate(&kit, EPOCH);

    // then: the first waits for its operator without a sound
    assert_eq!(pass, Escalated::default());
    assert_eq!(kit.case(1).phase, CasePhase::Open);
}

#[test]
fn should_open_nothing_again_when_the_quarantine_is_redelivered_after_a_resolution() {
    // given
    let kit = held();
    assert_eq!(ask(&kit, 1, Resolution::Keep), Ok(()));

    // when: the event is delivered again, by a later run too
    let again = kit.deliver(1);
    let policy: Policy<'_> = QuarantinePolicy::new(kit.store(), Epoch::new(2));
    let later: Vec<_> = kit
        .world
        .stream(&attempt_stream(1))
        .iter()
        .map(|event| kit.world.deliver(&policy, event))
        .collect();

    // then
    assert_eq!(again, Ok(()));
    assert!(later.iter().all(Result::is_ok), "{later:?}");
    assert_eq!(opened(&kit, 1), 1);
    assert_eq!(kit.case(1).phase, CasePhase::Resolved(Disposition::Keep));
}

#[test]
fn should_resolve_the_case_as_given_up_when_its_attempt_is_abandoned() {
    // given: an open case whose attempt was given up with its folder
    let mut kit = held();
    kit.abandon(1);

    // when: the operator asks before the policy has seen it, then the policy does, twice
    let asked = ask(&kit, 1, Resolution::Release);
    let delivered = [kit.deliver(1), kit.deliver(1)];
    let again = ask(&kit, 1, Resolution::Keep);

    // then: given up once, never released as observed absent
    assert_eq!(asked, Err(CommandError::Refused("given_up_with_folder")));
    assert!(delivered.iter().all(Result::is_ok), "{delivered:?}");
    assert_eq!(kit.case(1).phase, CasePhase::Resolved(Disposition::GivenUp));
    assert_eq!(again, Err(CommandError::Refused("given_up_with_folder")));
}

#[test]
fn should_give_the_case_up_in_a_later_run_when_the_first_delivery_was_lost() {
    // given: the run that abandoned the attempt ended before its policy delivered that
    let mut kit = held();
    kit.abandon(1);

    // when: the next run delivers the stream
    let policy: Policy<'_> = QuarantinePolicy::new(kit.store(), Epoch::new(2));
    let delivered: Vec<_> = kit
        .world
        .stream(&attempt_stream(1))
        .iter()
        .map(|event| kit.world.deliver(&policy, event))
        .collect();

    // then: nothing is left waiting for an operator
    assert!(delivered.iter().all(Result::is_ok), "{delivered:?}");
    assert_eq!(kit.case(1).phase, CasePhase::Resolved(Disposition::GivenUp));
}

#[test]
fn should_open_no_case_when_an_observation_ended_the_quarantine_first() {
    // given
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.quarantine(1, QuarantineReason::ForensicRetention);
    kit.vanish(1);
    kit.list(None, true);

    // when
    let delivered = kit.deliver(1);

    // then
    assert_eq!(delivered, Ok(()));
    assert_eq!(kit.attempt(1).phase, Phase::Lost);
    assert_eq!(kit.case(1).phase, CasePhase::NotOpened);
}

#[test]
fn should_leave_the_case_to_the_newer_run_when_its_stream_moved_past_this_one() {
    // given: a newer run opened the case of an attempt quarantined twice
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.quarantine(1, QuarantineReason::ForensicRetention);
    let newer: Policy<'_> = QuarantinePolicy::new(kit.store(), Epoch::new(2));
    let events = kit.world.stream(&attempt_stream(1));
    let event = events.last().unwrap_or_else(|| panic!("no event"));
    assert_eq!(kit.world.deliver(&newer, event), Ok(()));

    // when
    let older = kit.deliver(1);

    // then
    assert_eq!(older, Err(ConsumerError::new("stale_run")));
    assert_eq!(opened(&kit, 1), 1);
}

#[test]
fn should_record_no_refusal_when_a_newer_run_moved_only_one_of_the_two_streams() {
    // given: a newer run commanded the host in one kit, the case in the other
    let quarantined = || {
        let mut kit = HeldAttempts::new();
        kit.appear(1);
        kit.quarantine(1, QuarantineReason::ForensicRetention);
        kit
    };
    let (host_moved, case_moved) = (quarantined(), quarantined());
    let lease = HostCommand::QuarantineLease {
        attempt_id: id(1),
        vm_running: true,
    };
    let host = HostId::sample();
    assert!(by_the_next_run::<Host>(&host_moved, host.as_str(), lease));
    let case = without_proof(1);
    assert!(by_the_next_run::<QuarantineCase>(
        &case_moved,
        &instance(1),
        case
    ));

    // when
    let answers = [host_moved.deliver(1), case_moved.deliver(1)];

    // then: left to the newer run, whose own delivery finishes it
    assert_eq!(
        answers,
        [
            Err(ConsumerError::new("stale_run")),
            Err(ConsumerError::new("stale_run"))
        ]
    );
    assert_eq!(opened(&host_moved, 1), 0);
    let newer: Policy<'_> = QuarantinePolicy::new(host_moved.store(), Epoch::new(2));
    for event in host_moved.world.stream(&attempt_stream(1)) {
        assert_eq!(host_moved.world.deliver(&newer, &event), Ok(()));
    }
    assert_eq!(opened(&host_moved, 1), 1);
}

#[test]
fn should_record_the_operator_when_a_case_is_inspected() {
    // given
    let (kit, other) = (held(), held());

    // when
    let by_policy = block_on(inspect(other.store(), id(1), POLICY, EPOCH));
    let by_operator = block_on(inspect(kit.store(), id(1), OPERATOR, EPOCH));
    let no_case = block_on(inspect(kit.store(), id(9), OPERATOR, EPOCH));

    // then
    assert_eq!(by_policy, refused("operator_only"));
    assert_eq!(by_operator, Ok(()));
    assert_eq!(no_case, refused("not_open"));
    let rows = block_on(queries::quarantine_cases(kit.store().journal()))
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(
        rows.get(&id(1))
            .is_some_and(|row| row.open && row.inspected)
    );
    assert!(kit.case_events(1).iter().any(
        |e| matches!(e, QuarantineCaseEvent::QuarantineCaseInspected(i) if i.operator_uid == 501)
    ));
}

#[test]
fn should_resolve_nothing_when_no_operator_asks() {
    // given: a VM a listing proves gone, and one quarantined
    let mut kit = held();
    kit.appear(2);
    kit.quarantine(2, QuarantineReason::ForensicRetention);
    assert_eq!(kit.deliver(2), Ok(()));
    kit.vanish(1);
    kit.pass_time(HOUR);
    kit.ask_and_list(true);

    // when
    let answers: Vec<_> = [POLICY, Actor::Startup]
        .into_iter()
        .flat_map(|actor| {
            [
                ask_as(&kit, 1, Resolution::Release, actor),
                ask_as(&kit, 2, Resolution::Delete, actor),
                ask_as(&kit, 2, Resolution::Keep, actor),
            ]
        })
        .collect();

    // then
    assert!(
        answers.iter().all(|a| *a == refused("operator_only")),
        "{answers:?}"
    );
    assert!([1, 2].map(|n| kit.case(n).phase) == [CasePhase::Open; 2]);
    assert!(kit.is_held(2) && kit.has_vm(2));
}

#[test]
fn should_refuse_the_release_when_the_listing_does_not_prove_the_absence() {
    // given: a listing asked for before the VM existed, and then its quarantine
    let mut kit = HeldAttempts::new();
    let too_early = kit.inventories.ask(kit.now(), EPOCH);
    kit.list(Some(&too_early), true);
    kit.appear(1);
    kit.quarantine(1, QuarantineReason::ForensicRetention);
    assert_eq!(kit.deliver(1), Ok(()));
    let release = |kit: &HeldAttempts| ask(kit, 1, Resolution::Release);

    // when: that one; one asked for at the opening's very instant; an incomplete one; one
    // nobody asked for; one that lists the VM; and none, in a new run
    let older = release(&kit);
    kit.ask_and_list(true);
    let same_instant = release(&kit);
    kit.pass_time(Millis::new(1));
    kit.ask_and_list(false);
    let incomplete = release(&kit);
    kit.ask_and_list(true);
    let listed = release(&kit);
    kit.inventories.restart();
    kit.list(None, true);
    let nobodys = release(&kit);

    // then: each is refused by its reason, and nothing changed
    assert_eq!(older, refused("listing_older_than_case"));
    assert_eq!(same_instant, refused("listing_older_than_case"));
    assert_eq!(incomplete, refused("listing_incomplete"));
    assert_eq!(listed, refused("vm_listed"));
    assert_eq!(nobodys, refused("no_listing"));
    assert_eq!(kit.case(1).phase, CasePhase::Open);
    assert!(kit.is_held(1));
}

#[test]
fn should_count_a_later_sighting_against_the_absence_when_nobody_asked_for_it() {
    // given: a listing that did not name the VM, though the provider has it
    let kit = held();
    kit.pass_time(HOUR);
    let mut without = HeldAttempts::new();
    let ask = kit.inventories.ask(kit.now(), EPOCH);
    kit.inventories.observed(&without.listing(Some(&ask), true));
    let name = kit.attempt(1).identity.map(|i| i.vm_name.to_string());
    let name = name.unwrap_or_else(|| panic!("not started"));
    let absent = |kit: &HeldAttempts| kit.inventories.absent_since(&name, Millis::new(0)).is_ok();
    assert!(absent(&kit));

    // when: the periodic listing names it
    let mut kit = kit;
    let periodic = kit.listing(None, true);
    kit.inventories.observed(&periodic);

    // then
    assert!(!absent(&kit));
}

#[test]
fn should_release_on_the_listing_when_it_proves_the_absence() {
    // given
    let mut kit = held();
    kit.vanish(1);
    kit.pass_time(Millis::new(1));
    let listing = kit.ask_and_list(true);

    // when
    let released = ask(&kit, 1, Resolution::Release);
    let again = ask(&kit, 1, Resolution::Release);

    // then: the resolution names the listing
    assert_eq!((released, again), (Ok(()), refused("resolved")));
    assert!(kit.case_events(1).iter().any(|e| matches!(
        e,
        QuarantineCaseEvent::QuarantineCaseResolved(r)
            if r.disposition == Disposition::ReleasedObservedAbsent && r.absence == Some(listing)
    )));
    assert_eq!(kit.attempt(1).phase, Phase::Lost);
}

#[test]
fn should_refuse_the_release_when_the_listings_are_another_hosts() {
    // given
    let mut kit = held();
    kit.vanish(1);
    let elsewhere = HostId::new("elsewhere").unwrap_or_else(|e| panic!("{e}"));
    kit.inventories = Inventories::new(elsewhere);
    kit.pass_time(HOUR);
    kit.ask_and_list(true);

    // when
    let released = ask(&kit, 1, Resolution::Release);

    // then
    assert_eq!(released, refused("not_this_host"));
}

#[test]
fn should_delete_with_the_resolved_instance_id_when_an_operator_resolves() {
    // given
    let mut kit = held();

    // when
    let resolved = ask(&kit, 1, Resolution::Delete);
    let directives = kit.work_off(1);

    // then: the delete carries exactly the id the resolution recorded
    assert_eq!(resolved, Ok(()));
    let recorded = kit.case_events(1).into_iter().find_map(|e| match e {
        QuarantineCaseEvent::QuarantineCaseResolved(r) => r.instance_id,
        _ => None,
    });
    let proof = directives.into_iter().find_map(|kind| match kind {
        DirectiveKind::DeleteVm { proof } => Some(proof.instance_id),
        _ => None,
    });
    assert_eq!(recorded, Some(ProviderInstanceId::sample()));
    assert_eq!(proof, recorded);
    assert!(!kit.has_vm(1));
    let reason = kit.attempt(1).retire_reason;
    assert_eq!(reason, Some(RetireReason::QuarantineResolved));
}

#[test]
fn should_refuse_the_delete_when_the_case_names_another_instance() {
    // given: a case opened with an id the attempt did not record
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.quarantine(1, QuarantineReason::ProviderIdentityMismatch);
    let other = ProviderInstanceId::new("02:00:00:00:00:99").unwrap_or_else(|e| panic!("{e}"));
    kit.world.save::<QuarantineCase>(
        &instance(1),
        POLICY,
        QuarantineCaseCommand::OpenCase {
            attempt_id: id(1),
            reason: QuarantineReason::ProviderIdentityMismatch,
            instance_id: Some(other),
            holds: Holds {
                disk_bytes: 1,
                memory_bytes: None,
                macos_guest: true,
            },
            evidence: Vec::new(),
        },
    );

    // when
    let resolved = ask(&kit, 1, Resolution::Delete);

    // then
    assert_eq!(resolved, refused("instance_mismatch"));
    assert_eq!(kit.case(1).phase, CasePhase::Open);
    assert!(kit.is_held(1));
}

#[test]
fn should_record_nothing_when_the_attempt_would_refuse_the_delete() {
    // given: the quarantine's stop has an unknown outcome, and another VM is already gone
    let mut kit = held();
    kit.lose_the_answer(1);
    kit.appear(2);
    kit.quarantine(2, QuarantineReason::ForensicRetention);
    assert_eq!(kit.deliver(2), Ok(()));
    kit.vanish(2);
    kit.world
        .observe(2, mayfly_control_domain::attempt::Fact::VmAbsent);

    // when
    let answers = [1, 2].map(|n| ask(&kit, n, Resolution::Delete));

    // then
    assert!(answers[0].is_err(), "{answers:?}");
    assert_ne!(answers[0], refused("not_quarantined"));
    assert!(answers[1].is_err(), "{answers:?}");
    assert_eq!([1, 2].map(|n| kit.case(n).phase), [CasePhase::Open; 2]);
    assert!(kit.is_held(1));
}

#[test]
fn should_finish_the_delete_when_a_crash_cut_it_off() {
    // given: the case is resolved, and the attempt never heard of it
    let mut kit = held();
    kit.world.save::<QuarantineCase>(
        &instance(1),
        OPERATOR,
        QuarantineCaseCommand::ResolveCase {
            disposition: Disposition::DeleteWithProof,
            absence: None,
        },
    );
    assert!(
        kit.work_off(1)
            .iter()
            .all(|k| matches!(k, DirectiveKind::StopVm { .. }))
    );
    assert!(kit.is_held(1) && kit.has_vm(1));

    // when
    let finished = ask(&kit, 1, Resolution::Delete);
    kit.work_off(1);

    // then
    assert_eq!(finished, Ok(()));
    assert!(!kit.has_vm(1));
}

#[test]
fn should_reopen_the_case_when_a_kept_vm_is_resolved_again() {
    // given: two kept VMs, one of them gone since, unseen
    let mut kit = held();
    kit.appear(2);
    kit.quarantine(2, QuarantineReason::ForensicRetention);
    assert_eq!(kit.deliver(2), Ok(()));
    for n in [1, 2] {
        assert_eq!(ask(&kit, n, Resolution::Keep), Ok(()));
    }
    kit.pass_time(HOUR);

    // when
    let deleted = ask(&kit, 1, Resolution::Delete);
    let kept_again = ask(&kit, 2, Resolution::Keep);
    kit.ask_and_list(true);
    let release = ask(&kit, 2, Resolution::Release);

    // then: the release needs a listing asked for after the case opened anew
    assert_eq!((deleted, opened(&kit, 1)), (Ok(()), 2));
    assert_eq!(kept_again, refused("resolved"));
    assert_eq!(release, refused("listing_older_than_case"));
    assert_eq!((kit.case(2).phase, opened(&kit, 2)), (CasePhase::Open, 2));
}

#[test]
fn should_hold_an_attempt_that_was_never_cloned_when_its_ownership_is_in_doubt() {
    // given: a VM of our name that the attempt never recorded cloning
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.quarantine(1, QuarantineReason::OwnershipDoubt);
    kit.world
        .save::<QuarantineCase>(&instance(1), POLICY, without_proof(1));

    // when
    let resolved = ask(&kit, 1, Resolution::Delete);

    // then: no proof, no delete; another resolution is another command, not answered by that
    assert_eq!(resolved, refused("no_proof"));
    assert_eq!(ask(&kit, 1, Resolution::Keep), Ok(()));
    assert!(kit.is_held(1));
}

#[test]
fn should_name_the_events_that_stop_a_quarantined_vm_when_each_kind_is_folded() {
    // given: a sample of each kind but the quarantine itself, and a quarantined VM that runs
    let samples = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../mayfly-control-domain/tests/fixtures/events");
    let kinds = || {
        let kinds = AttemptEvent::KINDS.iter();
        kinds.filter(|kind| kind.event_type != AttemptQuarantined::EVENT_TYPE)
    };
    let sample = |kind: &EventKind| {
        let version = format!("v{}.", kind.schema_version);
        let path = std::fs::read_dir(samples.join(kind.event_type))
            .expect("the kind's samples")
            .map(|entry| entry.expect("a sample").path())
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(&version))
            })
            .expect("a sample of the version");
        let text = std::fs::read_to_string(path).expect("the sample");
        golden::decode::<AttemptEvent>(kind.event_type, kind.schema_version, &text)
            .expect("the event")
    };
    let held = |vm| AttemptState {
        phase: Phase::Quarantined {
            reason: QuarantineReason::GuestIdentityRefused,
            vm,
        },
        ..AttemptState::initial()
    };

    // when
    let folded: Vec<_> = kinds()
        .filter(|kind| {
            let after = evolve(held(VmCondition::Running), &sample(kind));
            after.phase == held(VmCondition::Stopped).phase
        })
        .map(|kind| kind.event_type)
        .collect();

    // then: the ones the quarantine policy reads
    let named: Vec<_> = kinds()
        .map(|kind| kind.event_type)
        .filter(|kind| says_stopped(kind))
        .collect();
    assert_eq!(folded, named);
    assert!(!named.is_empty());
}
