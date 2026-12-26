//! A base a placement stands on that is gone (OPS-01C): `BaseLost` from a complete listing,
//! from a later run at once, within a run only once an asked listing confirms it
//! (`formal/image_store.qnt`'s `recordBaseLost`).

use mayfly_control::inventories::Inventories;
use mayfly_control::recovery::enter_safe_mode;
use mayfly_control_domain::operations::hostrun::SafeModeReason;
use mayfly_protocol::{DirectiveRef, Hello, OpenBy, OpenEffect, OpenTarget, ProtocolVersion};

use super::*;
use crate::recovery_kit::{other_instance, path};
use mayfly_control_domain::attempt::Attempt;
use mayfly_domain::{AttemptId, ProviderInstanceId};

/// The materialisation `directive` of `first`'s run answered, and the manager's pass that
/// reads the placement as standing on its base.
pub(in crate::placement) fn built(first: &FirstRun<'_>) {
    let materialise = first.materialise();
    let answered = answer(
        2,
        materialise,
        ObservationKind::ImageMaterialised {
            digest: ImageDigest::sample(),
            base_name: BaseName::new(BASE).unwrap_or_else(|e| panic!("{e}")),
            disk_bytes: None,
        },
    );
    block_on(first.inbox.record(&answered)).unwrap_or_else(|e| panic!("{e}"));
    let _ = block_on(first.manager.run_pass());
}

/// A listing with the image pulled and verified and no base.
fn without_the_base() -> Option<ImageStoreListing> {
    Some(store_listing(&[ImageDigest::sample()], &[]))
}

fn phase(store: &FleetStore) -> PlacementPhase {
    block_on(store.load::<ImagePlacement>(&instance()))
        .unwrap_or_else(|e| panic!("{e}"))
        .phase
}

#[test]
fn should_pull_again_when_a_later_runs_listing_lacks_the_base() {
    // given: a base the first run built
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    built(&first_run(&store, &journal));
    assert_eq!(phase(&store), PlacementPhase::Materialised);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when: the restart's recovery listing has no such base, then the new run's manager passes
    let startup = restarted(&store, &journal, &index, &sessions);
    recover(&startup, &store, &sessions, &[], without_the_base());
    let lost = phase(&store);
    let (_, next) = new_run_pass(&store, &journal, &index, &sessions);

    // then
    assert_eq!(lost, PlacementPhase::Wanted);
    assert_eq!(
        issued(&journal).last(),
        Some(&PlacementDirective::PullImage)
    );
    assert_eq!(next.len(), 1, "{next:?}");
}

#[test]
fn should_wait_when_the_recovery_listing_carries_no_image_store() {
    // given: a base the first run built
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    built(&first_run(&store, &journal));
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when: the restart's inventory could not list the image store
    let startup = restarted(&store, &journal, &index, &sessions);
    let saga = AttemptSaga::new(&store, sessions.clone(), SagaConfig::default());
    let recovery =
        block_on(startup.recover(&later(inventory(0x51, &[], None)), &BTreeMap::new(), &saga))
            .unwrap_or_else(|e| panic!("{e}"));

    // then: nothing is opened on a base nobody has seen
    assert_eq!(
        recovery,
        Recovery::Waiting {
            waiting: Vec::new(),
            images: true
        }
    );
    assert_eq!(phase(&store), PlacementPhase::Materialised);
}

/// Attempt 1 on a lease of the sample host, its VM cloned: the first run's work in flight.
/// Returns its id and its VM's name.
fn cloned_attempt(store: &FleetStore, world: &mut World<'_>) -> (AttemptId, String) {
    let id = AttemptId::from_u128(1);
    world.apply_terms(&pool());
    let terms_revision = world
        .host(&HostId::sample())
        .pool_terms
        .get(&pool())
        .map_or(0, |t| t.revision);
    let saga = Actor::Automation {
        policy: "attempt_saga",
    };
    world
        .command::<Host>(
            HostId::sample().as_str(),
            Actor::Automation {
                policy: "reconciler",
            },
            HostCommand::ReserveSlot(ReserveSlot {
                attempt_id: id,
                pool: pool(),
                os: GuestOs::Linux,
                resources: Resources::new(4 << 30, 50 << 30),
                terms_revision,
            }),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(world.start(&HostId::sample(), id));
    for command in path::booting(1) {
        world
            .command::<Attempt>(&id.to_string(), saga, command)
            .unwrap_or_else(|e| panic!("{e}"));
    }
    let state = block_on(store.load::<Attempt>(&id.to_string())).unwrap_or_else(|e| panic!("{e}"));
    let name = state
        .identity
        .map(|identity| identity.vm_name.to_string())
        .unwrap_or_default();
    (id, name)
}

/// A complete inventory of the running VM `name`, without the image store.
fn listing_vm(n: u128, name: &str) -> Observation {
    let mut listing = later(inventory(n, &[name], None));
    if let ObservationKind::Inventory { vms, .. } = &mut listing.kind {
        for vm in vms {
            vm.instance_id = Some(ProviderInstanceId::sample());
            vm.running = true;
        }
    }
    listing
}

fn attempt_events(journal: &MemoryJournal, id: AttemptId) -> usize {
    block_on(journal.read_stream(&stream(&format!("attempt-{id}")), None, None))
        .unwrap_or_else(|e| panic!("{e}"))
        .len()
}

fn admits(store: &FleetStore) -> bool {
    block_on(store.load::<Host>(HostId::sample().as_str()))
        .unwrap_or_else(|e| panic!("{e}"))
        .gate
        .is_open()
}

#[test]
fn should_complete_without_a_second_classification_when_the_images_are_listed_later() {
    // given: a recovery that adopted an attempt and waits for the image listing alone
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let mut world = world(&store);
    built(&first_run(&store, &journal));
    let (id, vm) = cloned_attempt(&store, &mut world);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());
    let startup = restarted(&store, &journal, &index, &sessions);
    let saga = AttemptSaga::new(&store, sessions.clone(), SagaConfig::default());
    let waiting = block_on(startup.recover(&listing_vm(0x50, &vm), &BTreeMap::new(), &saga))
        .unwrap_or_else(|e| panic!("{e}"));
    let recorded = attempt_events(&journal, id);
    let closed = !admits(&store);

    // when: a listing without the image store, an incomplete one, then one with it that shows
    // another VM under the attempt's name, which a second classification would quarantine
    let unlisted = block_on(startup.complete_placements(&later(inventory(0x52, &[], None))));
    let incomplete = block_on(
        startup.complete_placements(&later(crate::recovery_kit::incomplete(0x53, NEW_RUN))),
    );
    let mut replaced = listing_vm(0x54, &vm);
    if let ObservationKind::Inventory {
        vms, image_store, ..
    } = &mut replaced.kind
    {
        for listed in vms {
            listed.instance_id = Some(other_instance());
        }
        *image_store = Some(store_listing(&[ImageDigest::sample()], &[(BASE, None)]));
    }
    let listed = block_on(startup.complete_placements(&replaced));
    // then: only the last completes it, with the first pass's counts and nothing written
    let still = Recovery::Waiting {
        waiting: Vec::new(),
        images: true,
    };
    assert_eq!(waiting, still);
    assert_eq!(unlisted.ok(), Some(still.clone()));
    assert_eq!(incomplete.ok(), Some(still));
    assert!(
        matches!(&listed, Ok(Recovery::Completed(r)) if r.counts.adopted == 1 && r.counts.quarantined == 0),
        "{listed:?}"
    );
    assert_eq!(attempt_events(&journal, id), recorded);
    assert!(closed && admits(&store));
}

#[test]
fn should_report_safe_mode_when_it_is_entered_while_the_images_are_unlisted() {
    // given: a recovery that waits for the image listing alone
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    built(&first_run(&store, &journal));
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());
    let startup = restarted(&store, &journal, &index, &sessions);
    let saga = AttemptSaga::new(&store, sessions.clone(), SagaConfig::default());
    let _waiting =
        block_on(startup.recover(&later(inventory(0x50, &[], None)), &BTreeMap::new(), &saga))
            .unwrap_or_else(|e| panic!("{e}"));

    // when: a kind this build cannot decode is met, and the images are still not listed
    let _ = block_on(enter_safe_mode(
        &store,
        &sessions,
        &HostId::sample(),
        NEW_RUN,
        SafeModeReason::UnknownEventKind,
    ))
    .unwrap_or_else(|e| panic!("{e}"));
    let next = block_on(startup.complete_placements(&later(inventory(0x51, &[], None))));

    // then: the wait ends, and nothing is admitted
    assert!(matches!(next, Ok(Recovery::SafeMode { .. })), "{next:?}");
    assert!(!admits(&store));
}

#[test]
fn should_not_wait_for_an_image_listing_when_the_session_is_older_than_it() {
    // given: a base the first run built, and a data plane of protocol 1.4, which lists no image
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    built(&first_run(&store, &journal));
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());
    let older = Hello {
        supported: vec![ProtocolVersion::new(1, 4)],
        ..hello(EPOCH.get())
    };

    // when: the restart's inventory carries no image store, as none of that session can
    let startup = opened_with(&store, &journal, &index, &sessions, older);
    recover(&startup.0, &store, &sessions, &[], None);

    // then: recovery completed, and nothing is said of the base
    assert_eq!(phase(&store), PlacementPhase::Materialised);
}

#[test]
fn should_record_a_base_lost_when_an_asked_listing_confirms_it() {
    // given: a run that recovered and then built the base
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());
    let (startup, _) = opened(&store, &journal, &index, &sessions, 0);
    let saga = AttemptSaga::new(&store, sessions.clone(), SagaConfig::default());
    let _ = block_on(startup.recover(&inventory(0x4f, &[], None), &BTreeMap::new(), &saga))
        .unwrap_or_else(|e| panic!("{e}"));
    let _world = world(&store);
    let first = first_run_with(&store, &journal, index.clone());
    built(&first);
    let inventories = Inventories::new(HostId::sample());
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH)
        .with_placements(index.clone())
        .with_inventories(&inventories);
    let listed = |n: u128, answers: Option<DirectiveId>| {
        let listing = Observation {
            answers: answers.map(|directive_id| DirectiveRef {
                directive_id,
                attempt: None,
            }),
            ..inventory(n, &[], without_the_base())
        };
        block_on(inbox.record(&listing)).unwrap_or_else(|e| panic!("{e}"));
        (phase(&store), index.take_wanted())
    };

    // when: a listing nobody asked for, the answer to an ask made before it, then the answer to
    // an ask made after it
    let asked_then = inventories.ask(T0, EPOCH);
    let unasked = listed(1, None);
    let too_early = listed(2, Some(asked_then.directive_id));
    let asked_later = inventories.ask(T0, EPOCH);
    let confirmed = listed(3, Some(asked_later.directive_id));

    // then: each of the first two only asks for another
    assert_eq!(unasked, (PlacementPhase::Materialised, true));
    assert_eq!(too_early, (PlacementPhase::Materialised, true));
    assert_eq!(confirmed, (PlacementPhase::Wanted, false));
}

#[test]
fn should_record_a_second_loss_when_the_base_built_again_goes_in_the_same_run() {
    // given: a run that recovered, built the base, lost it and recorded that
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());
    let (startup, _) = opened(&store, &journal, &index, &sessions, 0);
    let saga = AttemptSaga::new(&store, sessions.clone(), SagaConfig::default());
    let _ = block_on(startup.recover(&inventory(0x4f, &[], None), &BTreeMap::new(), &saga))
        .unwrap_or_else(|e| panic!("{e}"));
    let _world = world(&store);
    let first = first_run_with(&store, &journal, index.clone());
    built(&first);
    let inventories = Inventories::new(HostId::sample());
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH)
        .with_placements(index.clone())
        .with_inventories(&inventories);
    // one listing nobody asked for, then the answer to an ask made after it
    let lose = |n: u128| {
        let list = |seed, answers: Option<DirectiveId>| {
            let listing = Observation {
                answers: answers.map(|directive_id| DirectiveRef {
                    directive_id,
                    attempt: None,
                }),
                ..inventory(seed, &[], without_the_base())
            };
            block_on(inbox.record(&listing)).unwrap_or_else(|e| panic!("{e}"));
        };
        list(n, None);
        list(n + 1, Some(inventories.ask(T0, EPOCH).directive_id));
        phase(&store)
    };
    assert_eq!(lose(11), PlacementPhase::Wanted);

    // when: it is pulled and built again, and goes again
    let sent = |n: u128, kind: fn() -> ObservationKind| {
        let _ = block_on(first.manager.run_pass());
        block_on(first.worker.catch_up(&first.relay)).unwrap_or_else(|e| panic!("{e:?}"));
        let directive = first
            .link
            .take()
            .first()
            .map_or(DirectiveId::from_u128(0), |d| d.directive_id);
        block_on(first.inbox.record(&answer(n, directive, kind())))
            .unwrap_or_else(|e| panic!("{e}"));
    };
    sent(21, || ObservationKind::ImagePulled {
        digest: ImageDigest::sample(),
    });
    sent(22, || ObservationKind::ImageMaterialised {
        digest: ImageDigest::sample(),
        base_name: BaseName::new(BASE).unwrap_or_else(|e| panic!("{e}")),
        disk_bytes: None,
    });
    let _ = block_on(first.manager.run_pass());
    let rebuilt = phase(&store);
    let again = lose(31);

    // then
    assert_eq!(rebuilt, PlacementPhase::Materialised);
    assert_eq!(again, PlacementPhase::Wanted);
    let losses = events(&journal)
        .iter()
        .filter(|e| matches!(e, PlacementEvent::BaseLost(_)))
        .count();
    assert_eq!(losses, 2);
}

#[test]
fn should_record_no_loss_when_no_recovery_has_trusted_the_journal() {
    // given: a base built, and a run whose recovery never passed, as in safe mode
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let first = first_run_with(&store, &journal, index);
    built(&first);

    // when: a later run's listing lacks the base
    block_on(
        first
            .inbox
            .record(&later(inventory(1, &[], without_the_base()))),
    )
    .unwrap_or_else(|e| panic!("{e}"));

    // then
    assert_eq!(phase(&store), PlacementPhase::Materialised);
}

#[test]
fn should_record_no_loss_when_safe_mode_was_entered_since_the_recovery() {
    // given: a run that recovered and built the base, then an operator's safe mode
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());
    let (startup, _) = opened(&store, &journal, &index, &sessions, 0);
    let saga = AttemptSaga::new(&store, sessions.clone(), SagaConfig::default());
    let _ = block_on(startup.recover(&inventory(0x4f, &[], None), &BTreeMap::new(), &saga))
        .unwrap_or_else(|e| panic!("{e}"));
    let _world = world(&store);
    let first = first_run_with(&store, &journal, index.clone());
    built(&first);
    let _ = block_on(enter_safe_mode(
        &store,
        &sessions,
        &HostId::sample(),
        EPOCH,
        SafeModeReason::VerificationFailed,
    ))
    .unwrap_or_else(|e| panic!("{e}"));

    // when: a later run's listing lacks the base
    let inbox = Inbox::new(&store, HostId::sample(), NEW_RUN).with_placements(index);
    block_on(inbox.record(&later(inventory(1, &[], without_the_base()))))
        .unwrap_or_else(|e| panic!("{e}"));

    // then
    assert_eq!(phase(&store), PlacementPhase::Materialised);
}

#[test]
fn should_record_no_loss_when_the_listing_names_the_base_as_open() {
    // given: a run that recovered and built the base
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());
    let (startup, _) = opened(&store, &journal, &index, &sessions, 0);
    let saga = AttemptSaga::new(&store, sessions.clone(), SagaConfig::default());
    let _ = block_on(startup.recover(&inventory(0x4f, &[], None), &BTreeMap::new(), &saga))
        .unwrap_or_else(|e| panic!("{e}"));
    let _world = world(&store);
    let first = first_run_with(&store, &journal, index.clone());
    built(&first);
    let base = BaseName::new(BASE).unwrap_or_else(|e| panic!("{e}"));
    let inbox = Inbox::new(&store, HostId::sample(), NEW_RUN).with_placements(index);
    let list = |n, open: Vec<OpenEffect>| {
        let mut listing = later(inventory(n, &[], without_the_base()));
        if let ObservationKind::Inventory { open: named, .. } = &mut listing.kind {
            *named = open;
        }
        block_on(inbox.record(&listing)).unwrap_or_else(|e| panic!("{e}"));
        phase(&store)
    };

    // when: a listing lacks the base while a process of the run before is at it, then one after it
    let while_open = list(
        0x61,
        vec![OpenEffect {
            on: OpenTarget::Base(base),
            by: OpenBy::Process { pid: Some(4242) },
        }],
    );
    let after = list(0x62, Vec::new());

    // then
    assert_eq!(while_open, PlacementPhase::Materialised);
    assert_eq!(after, PlacementPhase::Wanted);
}
