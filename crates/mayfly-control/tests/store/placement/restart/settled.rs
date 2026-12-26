//! An outcome an older run left unknown is settled by the new run's first listing, whatever that
//! shows (CP-26): something left under the base's name, and an eviction that did nothing
//! (`formal/placement.qnt`'s `everyOutcomeIsAnswered`).

use mayfly_control_domain::placement::PlacementState;

use super::lost::built;
use super::*;

fn placement(store: &FleetStore) -> PlacementState {
    block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"))
}

/// The world's pool pinned to `digest`, whose verification was `verified`.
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

/// The base is there and `Ready`, its image pulled.
fn with_the_base() -> Option<ImageStoreListing> {
    Some(store_listing(&[ImageDigest::sample()], &[(BASE, None)]))
}

#[test]
fn should_fail_the_placement_when_a_build_of_an_older_run_left_a_base_that_is_not_ready() {
    // given: the first run sent the base's materialisation and died while Tart cloned
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    first_run(&store, &journal).materialise();
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when: the recovery inventory has a VM under the base's name, and the store's listing no
    // `Ready` base (the data plane quarantined what it could not prove)
    let startup = restarted(&store, &journal, &index, &sessions);
    recover(
        &startup,
        &store,
        &sessions,
        &[BASE],
        Some(store_listing(&[ImageDigest::sample()], &[])),
    );
    let settled = placement(&store);
    let (_, next) = new_run_pass(&store, &journal, &index, &sessions);

    // then: the build is over and failed for all to see, and nothing is built over the leftover
    assert_eq!(settled.pending, None);
    assert_eq!(settled.phase, PlacementPhase::Failed);
    assert!(next.is_empty(), "{next:?}");
}

#[test]
fn should_keep_the_base_when_an_eviction_of_an_older_run_did_nothing_and_the_image_is_pinned_again()
{
    // given: the pool moved to another image, and the first run died right after it sent the
    // eviction of the old base
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let mut world = world(&store);
    let first = first_run(&store, &journal);
    built(&first);
    pinned_to(&mut world, other_image(), 8);
    first.pull(true);
    let evicting = placement(&store);
    pinned_to(&mut world, ImageDigest::sample(), 7);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when: the pool is back on the image, and the recovery listing still shows its base
    let startup = restarted(&store, &journal, &index, &sessions);
    recover(&startup, &store, &sessions, &[BASE], with_the_base());
    let settled = placement(&store);
    let (report, _) = new_run_pass(&store, &journal, &index, &sessions);

    // then: the eviction was sent and did nothing, so the base serves again and is not evicted
    assert_eq!(evicting.phase, PlacementPhase::Evicting);
    assert!(evicting.pending.is_some(), "{evicting:?}");
    assert_eq!(settled.pending, None);
    assert_eq!(settled.phase, PlacementPhase::Materialised);
    assert_eq!(
        report.bases.get(&(HostId::sample(), ImageDigest::sample())),
        Some(&BASE.to_owned())
    );
    assert_eq!(
        issued(&journal)
            .iter()
            .filter(|d| matches!(d, PlacementDirective::EvictImage { .. }))
            .count(),
        1
    );
}

#[test]
fn should_take_back_a_held_eviction_when_the_daemon_starts_anew() {
    // given: the pool moved to another image, and the first run died before it sent the eviction
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let mut world = world(&store);
    let first = first_run(&store, &journal);
    built(&first);
    pinned_to(&mut world, other_image(), 8);
    first.pull(false);
    let held = placement(&store);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when
    let startup = restarted(&store, &journal, &index, &sessions);
    recover(&startup, &store, &sessions, &[BASE], with_the_base());
    let recovered = placement(&store);

    // then: it did nothing, and the manager decides it anew from the pins of now
    assert!(held.pending.is_some_and(|p| !p.sent), "{held:?}");
    assert_eq!(held.phase, PlacementPhase::Evicting);
    assert_eq!(recovered.pending, None);
    assert_eq!(recovered.phase, PlacementPhase::Materialised);
    assert!(matches!(
        events(&journal).last(),
        Some(PlacementEvent::PlacementDirectiveWithdrawn(_))
    ));
}
