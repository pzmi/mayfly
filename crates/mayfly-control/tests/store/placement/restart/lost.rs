//! A base a placement stands on that is gone (OPS-01C): `BaseLost` from a complete listing,
//! from a later run at once, within a run only once an asked listing confirms it
//! (`formal/image_store.qnt`'s `recordBaseLost`).

use mayfly_control::inventories::Inventories;
use mayfly_control::recovery::enter_safe_mode;
use mayfly_control_domain::operations::hostrun::SafeModeReason;
use mayfly_protocol::DirectiveRef;

use super::*;

/// The materialisation `directive` of `first`'s run answered, and the manager's pass that
/// reads the placement as standing on its base.
fn built(first: &FirstRun<'_>) {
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

    // when: a listing nobody asked for, the answer to an ask of that very instant, then the
    // answer to a later ask
    let unasked = listed(1, None);
    let asked_then = inventories.ask(T0, EPOCH);
    let too_early = listed(2, Some(asked_then.directive_id));
    let asked_later = inventories.ask(Millis::new(T0.get() + 1), EPOCH);
    let confirmed = listed(3, Some(asked_later.directive_id));

    // then: each of the first two only asks for another
    assert_eq!(unasked, (PlacementPhase::Materialised, true));
    assert_eq!(too_early, (PlacementPhase::Materialised, true));
    assert_eq!(confirmed, (PlacementPhase::Wanted, false));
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
    let first = first_run_with(&store, &journal, index);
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
    block_on(
        first
            .inbox
            .record(&later(inventory(1, &[], without_the_base()))),
    )
    .unwrap_or_else(|e| panic!("{e}"));

    // then
    assert_eq!(phase(&store), PlacementPhase::Materialised);
}
