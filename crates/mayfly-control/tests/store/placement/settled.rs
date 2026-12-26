//! How an outcome unknown within its own run is settled, by the answer to an ask made since (CP-26);
//! what is under a base's name that is no base; and the sending of a directive under the pins of now
//! (`formal/placement.qnt`).

use mayfly_control::inventories::Inventories;
use mayfly_control::store::Clock as _;
use mayfly_control_domain::image::base_name;
use mayfly_control_domain::placement::{EvictionScope, PlacementCommand, PlacementState};
use mayfly_protocol::{OpenBy, OpenEffect, OpenTarget};

use super::restart::lost::built;
use super::restart::{FirstRun, first_run_with, instance};
use super::*;

const NEXT: RunnerVersion = RunnerVersion::new(2, 331, 0);

fn placement(store: &FleetStore) -> PlacementState {
    block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"))
}

fn pinned_to(world: &mut World<'_>, digest: ImageDigest, verified: u128) {
    let _ = world.command::<Pool>(
        pool().as_str(),
        Actor::Operator { uid: 501 },
        PoolCommand::PinImage {
            digest,
            verified_ref: Some(EventId::from_u128(verified)),
        },
    );
}

fn base(name: &str) -> BaseName {
    BaseName::new(name).unwrap_or_else(|e| panic!("{e}"))
}

/// Which directive of the sample placement ends with an unknown outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    Pull,
    Build,
    Eviction,
}

/// Sends the directive `lost` and lets its deadline pass unanswered.
fn lose(lost: Lost, first: &FirstRun<'_>, world: &mut World<'_>, clock: &FakeClock) {
    match lost {
        Lost::Pull => first.pull(true),
        Lost::Build => {
            let _ = first.materialise();
        }
        Lost::Eviction => {
            built(first);
            pinned_to(world, other_image(), 8);
            first.pull(true);
        }
    }
    let config = PlacementConfig::new(EPOCH);
    let longest = config
        .timeouts
        .pull
        .max(config.timeouts.materialise)
        .max(config.timeouts.evict);
    clock.advance(Millis::new(longest.get() + config.reply_grace.get() + 1));
    let _ = block_on(first.manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn should_settle_every_unknown_outcome_when_an_asked_listing_answers() {
    // given: each directive, what the listing shows under its name, and what became of it
    // (whether the image is there, a VM under the base's name, and a `Ready` base)
    let table = [
        (Lost::Pull, [true, false, false], PlacementPhase::Pulled),
        (Lost::Pull, [false, false, false], PlacementPhase::Wanted),
        (
            Lost::Build,
            [true, true, true],
            PlacementPhase::Materialised,
        ),
        (Lost::Build, [true, true, false], PlacementPhase::Failed),
        (Lost::Build, [true, false, false], PlacementPhase::Pulled),
        (
            Lost::Eviction,
            [true, true, true],
            PlacementPhase::Materialised,
        ),
        (Lost::Eviction, [true, true, false], PlacementPhase::Failed),
        (
            Lost::Eviction,
            [true, false, false],
            PlacementPhase::Evicted,
        ),
    ];
    for (lost, [image, vm, ready], phase) in table {
        let images: Vec<_> = image.then(ImageDigest::sample).into_iter().collect();
        let vms: Vec<_> = vm.then_some(BASE).into_iter().collect();
        let bases: Vec<_> = ready.then_some((BASE, None)).into_iter().collect();
        let journal = MemoryJournal::new();
        let clock = FakeClock::at(T0);
        let store = store(&journal, &clock);
        let mut world = world(&store);
        let index = PlacementIndex::default();
        let first = first_run_with(&store, &journal, index.clone());
        let inventories = Inventories::new(HostId::sample());
        let inbox = Inbox::new(&store, HostId::sample(), EPOCH)
            .with_placements(index)
            .with_inventories(&inventories);
        let early = inventories.ask(clock.now(), EPOCH);
        lose(lost, &first, &mut world, &clock);
        let unknown = placement(&store);
        let id = unknown
            .pending
            .filter(|p| matches!(p.outcome, PendingOutcome::Unknown { .. }))
            .map(|p| p.directive_id)
            .unwrap_or_else(|| panic!("{lost:?}: {unknown:?}"));
        let ask = |since: bool| {
            let known = since.then_some(id).into_iter().collect();
            inventories.ask_for(clock.now(), EPOCH, known).directive_id
        };
        let list = |n, answers: Option<DirectiveId>, open: bool| {
            let mut listing = inventory(n, &vms, Some(store_listing(&images, &bases)));
            listing.answers = answers.map(|directive_id| DirectiveRef {
                directive_id,
                attempt: None,
            });
            if let ObservationKind::Inventory { open: named, .. } = &mut listing.kind
                && open
            {
                let on = match lost {
                    Lost::Pull => OpenTarget::Image(ImageDigest::sample()),
                    Lost::Build | Lost::Eviction => OpenTarget::Base(base(BASE)),
                };
                let by = OpenBy::Process { pid: Some(4242) };
                named.push(OpenEffect { on, by });
            }
            block_on(inbox.record(&listing)).unwrap_or_else(|e| panic!("{e}"));
            placement(&store)
        };

        // when: a listing nobody asked for, one asked for before the outcome was unknown, one
        // asked for by a run that did not know it, one that names the effect as open; then one more
        let before = [
            list(1, None, false),
            list(2, Some(early.directive_id), false),
            list(3, Some(ask(false)), false),
            list(4, Some(ask(true)), true),
        ];
        let settled = list(5, Some(ask(true)), false);

        // then
        for state in before {
            assert_eq!(state.pending, unknown.pending, "{lost:?} {vms:?}");
        }
        assert_eq!(settled.phase, phase, "{lost:?} {vms:?} {bases:?}");
        assert_eq!(settled.pending, None);
    }
}

/// A placement with a base of [`NEXT`] that serves and one of 2.330.0 behind it, whose eviction
/// the host refused.
fn with_a_refused_eviction(first: &FirstRun<'_>, world: &mut World<'_>) {
    let operator = Actor::Operator { uid: 501 };
    let next = |n, kind| {
        let _ = block_on(first.manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
        block_on(first.worker.catch_up(&first.relay)).unwrap_or_else(|e| panic!("{e:?}"));
        let sent = first.link.take();
        let [directive] = sent.as_slice() else {
            panic!("{sent:?}");
        };
        let answered = answer(n, directive.directive_id, kind);
        block_on(first.inbox.record(&answered)).unwrap_or_else(|e| panic!("{e}"));
    };
    built(first);
    let refresh = PlacementCommand::RequestRefresh {
        runner_version: NEXT,
    };
    assert_eq!(
        world.command::<ImagePlacement>(&instance(), operator, refresh),
        Ok(())
    );
    next(
        3,
        ObservationKind::ImageMaterialised {
            digest: ImageDigest::sample(),
            base_name: base(&base_name(&ImageDigest::sample(), NEXT)),
            disk_bytes: None,
        },
    );
    let eviction = PlacementCommand::RequestEviction {
        scope: EvictionScope::Previous,
        references: 0,
    };
    assert_eq!(
        world.command::<ImagePlacement>(&instance(), operator, eviction),
        Ok(())
    );
    next(
        4,
        ObservationKind::DirectiveRefused {
            reason: mayfly_protocol::RefusalReason::ProofMismatch,
        },
    );
}

/// What a listing with both VMs makes of a refused eviction, when the store says `Ready` of the
/// serving base and, if `both`, of the previous one.
fn listed_after_a_refused_eviction(both: bool) -> (PlacementState, PlacementState) {
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = world(&store);
    let first = first_run_with(&store, &journal, PlacementIndex::default());
    with_a_refused_eviction(&first, &mut world);
    let refused = placement(&store);
    let serving = base_name(&ImageDigest::sample(), NEXT);
    let mut ready = vec![(serving.as_str(), None)];
    if both {
        ready.push((BASE, None));
    }
    let listing = store_listing(&[ImageDigest::sample()], &ready);
    let listing = inventory(9, &[BASE, &serving], Some(listing));
    let _ = block_on(first.manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    block_on(first.inbox.record(&listing)).unwrap_or_else(|e| panic!("{e}"));
    (refused, placement(&store))
}

#[test]
fn should_give_up_a_previous_base_when_its_refused_eviction_can_never_go() {
    // given: the host quarantined the previous base, which the store then does not call `Ready`
    let previous_is_ready = false;

    // when
    let (refused, listed) = listed_after_a_refused_eviction(previous_is_ready);

    // then: it counts no more, and the other one serves on
    let previous = RunnerVersion::new(2, 330, 0);
    assert_eq!(refused.previous, Some(previous));
    assert_eq!((listed.base, listed.previous), (Some(NEXT), None));
    assert_eq!(listed.phase, PlacementPhase::Materialised);
    assert!(listed.left_behind.contains(&previous));
}

#[test]
fn should_keep_a_base_when_its_eviction_was_refused_for_another_reason() {
    // given
    let previous_is_ready = true;

    // when
    let (refused, listed) = listed_after_a_refused_eviction(previous_is_ready);

    // then
    assert_eq!(listed, refused);
}

#[test]
fn should_never_send_a_held_eviction_when_a_pool_pins_the_image_again() {
    // given: the eviction of the old base issued and not sent yet
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = world(&store);
    let first = first_run_with(&store, &journal, PlacementIndex::default());
    built(&first);
    pinned_to(&mut world, other_image(), 8);
    first.pull(false);
    let held = placement(&store);

    // when: the pool is back on the image before the relay's turn
    pinned_to(&mut world, ImageDigest::sample(), 7);
    block_on(first.worker.catch_up(&first.relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let unsent = placement(&store);
    let _ = block_on(first.manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let taken_back = placement(&store);

    // then: nothing went, neither the eviction nor the pull of the image nobody pins, and the
    // base serves
    assert!(held.pending.is_some(), "{held:?}");
    assert_eq!(unsent.pending, held.pending);
    assert_eq!(first.link.take(), Vec::new());
    assert_eq!(taken_back.pending, None);
    assert_eq!(taken_back.phase, PlacementPhase::Materialised);
}

#[test]
fn should_send_nothing_when_a_pin_commits_between_the_look_at_the_pins_and_the_sending() {
    // given: an eviction that is wanted when the relay looks, and a pool that pins the image again
    // right before the sending is recorded
    let kit = kit();
    let plain = store(&kit.memory, &FakeClock::at(T0));
    let mut world = world(&plain);
    let index = PlacementIndex::default();
    let first = first_run_with(&plain, &kit.memory, index.clone());
    built(&first);
    pinned_to(&mut world, other_image(), 8);
    first.pull(false);
    let held = placement(&plain);
    let memory = kit.memory.clone();
    kit.journal.before_next_append(BeforeAppend::appending(
        stream(&format!("placement-{}", instance())),
        move || {
            command_on::<Pool>(
                &memory,
                0xE53,
                pool().as_str(),
                Actor::Operator { uid: 501 },
                PoolCommand::PinImage {
                    digest: ImageDigest::sample(),
                    verified_ref: Some(EventId::from_u128(9)),
                },
            );
        },
    ));
    let link = Link::default();
    let relay = PlacementRelay::new(
        &kit.store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index,
    );

    // when
    block_on(worker(&kit.memory).catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));

    // then: the read of the pool refused the record of the sending, and without it nothing goes
    let evictions = link
        .take()
        .into_iter()
        .filter(|d| matches!(d.kind, DirectiveKind::EvictImage { .. }))
        .count();
    assert_eq!(evictions, 0);
    assert_eq!(placement(&plain).pending, held.pending);
}
