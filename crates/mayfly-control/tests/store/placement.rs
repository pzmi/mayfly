//! The image placement manager (P17, P18; CP-07) at component level, over the fleet kit's real
//! `AggregateStore` and projections on `MemoryJournal`: a pin placed through the placement relay
//! and the inbox until the reconciler admits the pool on the host, the clone's base read from
//! the materialised placement, withdrawal refused while pinned, an unknown materialisation
//! resolved only by its base's absence, an unknown pull or materialisation resolved from the
//! data plane's image listing (protocol 1.5, DP-08) and never by a new directive meanwhile, and
//! the runner version's expiry tripping the breaker.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use mayfly_control::delivery::{
    Consumer, ConsumerError, ConsumerName, Delivery, DeliveryConfig, DeliveryKey, DeliveryWorker,
    LeaseFence, PlacementRelay, PlacementRelayConfig, compose_placement,
};
use mayfly_control::inbox::Inbox;
use mayfly_control::journal::Journal;
use mayfly_control::placement::{
    PlacementConfig, PlacementIndex, PlacementManager, WithdrawError, image_instance,
    withdraw_image,
};
use mayfly_control::reconciler::{Reconciler, ReconcilerConfig};
use mayfly_control::sessions::{HostSession, HostSessions};
use mayfly_control_domain::Actor;
use mayfly_control_domain::attempt::GuestOs;
use mayfly_control_domain::host::{Host, HostCommand, ReserveSlot};
use mayfly_control_domain::image::{
    Image, ImageCommand, ImageManifest, RunnerVersion, Verification,
};
use mayfly_control_domain::placement::policy::PlacementAction;
use mayfly_control_domain::placement::{
    ImagePlacement, PendingOutcome, PlacementDirective, PlacementPhase, placement_instance,
};
use mayfly_control_domain::pool::{ConfigurePool, Pool, PoolCommand, TrustTier, terms};
use mayfly_control_domain::reconcile::PassCommand;
use mayfly_domain::{
    CommandId, DirectiveId, EventId, HostId, ImageDigest, Millis, ObservationId, PoolName,
    Resources, Sample,
};
use mayfly_protocol::{
    BaseName, Directive, DirectiveKind, DirectiveRef, ImageStoreListing, LinkError, ListedBase,
    Mode, Observation, ObservationKind, OpenBy, OpenEffect, OpenTarget, VmObservation,
};
use mayfly_testkit::block_on;
use mayfly_testkit::clock::{FakeClock, SeededRng};
use mayfly_testkit::delivery::MemoryLedger;
use mayfly_testkit::fleet::{EPOCH, FleetStore, PoolSpec, T0, World, report, store};
use mayfly_testkit::journal::MemoryJournal;

use crate::recovery_kit::{kit, stream};
use crate::scripted::BeforeAppend;

mod restart;

const BASE: &str = "mfb-000000000000-r2-330-0";

/// The link's sending half: records each frame.
#[derive(Debug, Clone, Default)]
struct Link {
    sent: Arc<Mutex<Vec<Directive>>>,
}

impl Link {
    fn take(&self) -> Vec<Directive> {
        std::mem::take(&mut *self.sent.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl mayfly_protocol::DirectiveSink for Link {
    fn send(&self, directive: Directive) -> impl Future<Output = Result<(), LinkError>> + Send {
        let sent = Arc::clone(&self.sent);
        async move {
            sent.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(directive);
            Ok(())
        }
    }
}

type Relay<'s> = PlacementRelay<
    's,
    MemoryJournal,
    FakeClock,
    SeededRng,
    mayfly_control::store::NoNotifier,
    Link,
    FakeClock,
>;
type Worker = DeliveryWorker<MemoryJournal, MemoryLedger<FakeClock>, SeededRng, FakeClock>;

fn pool() -> PoolName {
    PoolName::new("lin").unwrap_or_else(|e| panic!("{e}"))
}

fn other_image() -> ImageDigest {
    ImageDigest::new(&format!("sha256:{}", "b".repeat(64))).unwrap_or_else(|e| panic!("{e}"))
}

/// A world with the sample host and a Linux pool pinned to the sample image, registered and
/// verified with runner 2.330.0, placed on no host yet; two jobs are assigned.
fn world(store: &FleetStore) -> World<'_> {
    let mut world = World::new(store);
    world.register_host(HostId::sample().as_str(), report(64, 0, 8));
    for digest in [ImageDigest::sample(), other_image()] {
        let _ = world.command::<Image>(
            image_instance(&digest),
            Actor::Startup,
            ImageCommand::RegisterImage {
                digest: digest.clone(),
                manifest: ImageManifest {
                    os: GuestOs::Linux,
                    runner_version: RunnerVersion::new(2, 330, 0),
                    revision: 1,
                },
            },
        );
        let _ = world.command::<Image>(
            image_instance(&digest),
            Actor::Startup,
            ImageCommand::RecordVerification {
                outcome: Verification::Passed,
            },
        );
    }
    world.configure_unplaced(PoolSpec {
        name: pool(),
        os: GuestOs::Linux,
        memory_gib: 4,
        max_running: 2,
        min_prepared: 0,
        breaker: 3,
    });
    world.trusted_jobs(&pool(), 2);
    world
}

fn sessions() -> HostSessions {
    let sessions = HostSessions::new();
    sessions.open(
        HostId::sample(),
        HostSession {
            epoch: EPOCH,
            mode: Mode::Normal,
        },
    );
    sessions
}

fn worker(journal: &MemoryJournal) -> Worker {
    let store_clock = FakeClock::at(Millis::new(5_000));
    DeliveryWorker::new(
        journal.clone(),
        MemoryLedger::new(journal, store_clock.clone()),
        SeededRng::new(3),
        store_clock,
        DeliveryConfig::default(),
    )
}

fn answer(n: u128, directive_id: DirectiveId, kind: ObservationKind) -> Observation {
    Observation {
        observation_id: ObservationId::from_u128(0x0b00 + n),
        epoch: EPOCH,
        answers: Some(DirectiveRef {
            directive_id,
            attempt: None,
        }),
        observed_at_dp: Millis::new(0),
        kind,
    }
}

fn reservations(store: &FleetStore, journal: &MemoryJournal) -> usize {
    let reconciler = Reconciler::new(
        store,
        journal,
        ReconcilerConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
    );
    let report = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    report
        .accepted
        .iter()
        .filter(|c| matches!(c, PassCommand::ReserveSlot { .. }))
        .count()
}

#[test]
fn should_place_the_pin_and_admit_the_pool_when_the_base_is_materialised() {
    // given: a pinned pool with open terms, its image on no host
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let manager = PlacementManager::new(
        &store,
        &journal,
        PlacementConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        &store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let worker = worker(&journal);
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH).with_placements(index);
    let before = reservations(&store, &journal);

    // when: the manager requests and pulls; the relay sends; the data plane answers
    let requested = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let issued = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let pull = link.take();
    let pull_id = pull.first().map(|d| d.directive_id);
    let pulled = answer(
        1,
        pull_id.unwrap_or(DirectiveId::from_u128(0)),
        ObservationKind::ImagePulled {
            digest: ImageDigest::sample(),
        },
    );
    block_on(inbox.record(&pulled)).unwrap_or_else(|e| panic!("{e}"));
    let _ = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let materialise = link.take();
    let materialised = answer(
        2,
        materialise
            .first()
            .map_or(DirectiveId::from_u128(0), |d| d.directive_id),
        ObservationKind::ImageMaterialised {
            digest: ImageDigest::sample(),
            base_name: BaseName::new(BASE).unwrap_or_else(|e| panic!("{e}")),
            disk_bytes: None,
        },
    );
    block_on(inbox.record(&materialised)).unwrap_or_else(|e| panic!("{e}"));
    let placed = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let after = reservations(&store, &journal);

    // then: nothing admitted before the base, one placement per host, a pull by digest and a
    // materialisation to a named local base, never an OCI reference (ADR 0039)
    assert_eq!(before, 0, "no reservation before the base is materialised");
    assert!(matches!(
        requested.accepted.as_slice(),
        [PlacementAction::Request { .. }]
    ));
    assert!(matches!(
        issued.accepted.as_slice(),
        [PlacementAction::Issue { .. }]
    ));
    assert_eq!(
        pull.iter()
            .map(|d| (&d.kind, d.epoch, d.attempt))
            .collect::<Vec<_>>(),
        vec![(
            &DirectiveKind::PullImage {
                digest: ImageDigest::sample()
            },
            EPOCH,
            None
        )]
    );
    assert_eq!(
        materialise.iter().map(|d| &d.kind).collect::<Vec<_>>(),
        vec![&DirectiveKind::MaterialiseImage {
            digest: ImageDigest::sample(),
            base_name: BaseName::new(BASE).unwrap_or_else(|e| panic!("{e}")),
            runner_version: "2.330.0".to_owned(),
        }]
    );
    assert_eq!(
        placed.bases.get(&(HostId::sample(), ImageDigest::sample())),
        Some(&BASE.to_owned())
    );
    assert!(placed.actions.is_empty(), "{:?}", placed.actions);
    assert_eq!(
        after, 2,
        "the pool is admitted once its base is materialised"
    );
}

#[test]
fn should_send_only_named_local_bases_when_placement_directives_are_relayed() {
    // given
    let digest = ImageDigest::sample();
    let runner = RunnerVersion::new(2, 330, 0);

    // when
    let kinds: Vec<DirectiveKind> = [
        PlacementDirective::PullImage,
        PlacementDirective::MaterialiseImage {
            runner_version: runner,
        },
        PlacementDirective::EvictImage {
            runner_version: runner,
        },
    ]
    .into_iter()
    .map(|d| compose_placement(&digest, d).unwrap_or_else(|e| panic!("{e}")))
    .collect();

    // then: a pull names the digest only; a base is an `mfb-*` name built from the digest and
    // the runner version, which no OCI reference can be (ADR 0039)
    let base = BaseName::new(BASE).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        kinds,
        vec![
            DirectiveKind::PullImage {
                digest: digest.clone()
            },
            DirectiveKind::MaterialiseImage {
                digest,
                base_name: base.clone(),
                runner_version: "2.330.0".to_owned(),
            },
            DirectiveKind::EvictImage { base_name: base },
        ]
    );
    assert!(BaseName::new("ghcr.io/example/image@sha256:00").is_err());
}

#[test]
fn should_refuse_a_withdrawal_when_a_pool_pins_the_image() {
    // given
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = world(&store);

    // when: withdrawn while pinned, then once the pool pins another image
    let pinned = block_on(withdraw_image(
        &store,
        &journal,
        &ImageDigest::sample(),
        Actor::Operator { uid: 501 },
        CommandId::from_u128(0x3d01),
        EPOCH,
    ));
    let _ = world.command::<Pool>(
        pool().as_str(),
        Actor::Operator { uid: 501 },
        PoolCommand::PinImage {
            digest: other_image(),
            verified_ref: Some(EventId::from_u128(8)),
        },
    );
    let unpinned = block_on(withdraw_image(
        &store,
        &journal,
        &ImageDigest::sample(),
        Actor::Operator { uid: 501 },
        CommandId::from_u128(0x3d02),
        EPOCH,
    ));

    // then: P17
    assert_eq!(pinned, Err(WithdrawError::Pinned(pool())));
    assert_eq!(unpinned, Ok(()));
}

#[test]
fn should_resolve_an_unknown_materialisation_only_when_its_base_is_absent() {
    // given: a pull answered, a materialisation sent and past its deadline unanswered
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let config = PlacementConfig::new(EPOCH);
    let manager = PlacementManager::new(
        &store,
        &journal,
        config,
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        &store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let worker = worker(&journal);
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH).with_placements(index);
    let _ = block_on(manager.run_pass());
    let _ = block_on(manager.run_pass());
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let pull = link
        .take()
        .first()
        .map_or(DirectiveId::from_u128(0), |d| d.directive_id);
    let pulled = answer(
        1,
        pull,
        ObservationKind::ImagePulled {
            digest: ImageDigest::sample(),
        },
    );
    block_on(inbox.record(&pulled)).unwrap_or_else(|e| panic!("{e}"));
    let _ = block_on(manager.run_pass());
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    clock.advance(Millis::new(
        config.timeouts.materialise.get() + config.reply_grace.get() + 1,
    ));
    let _ = block_on(manager.run_pass());
    let instance = placement_instance(&HostId::sample(), &ImageDigest::sample());
    let unknown =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    let listing = |n: u128, names: &[&str]| Observation {
        observation_id: ObservationId::from_u128(0x0c00 + n),
        epoch: EPOCH,
        answers: None,
        observed_at_dp: Millis::new(0),
        kind: ObservationKind::Inventory {
            vms: names
                .iter()
                .map(|name| VmObservation {
                    name: (*name).to_owned(),
                    instance_id: None,
                    running: false,
                    guest: None,
                    memory_bytes: None,
                    disk_bytes: None,
                })
                .collect(),
            image_store: None,
            left: Vec::new(),
            open: Vec::new(),
        },
    };

    // when: a listing shows the base (half made, perhaps), then one does not
    block_on(inbox.record(&listing(1, &[BASE]))).unwrap_or_else(|e| panic!("{e}"));
    let still = block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    block_on(inbox.record(&listing(2, &[]))).unwrap_or_else(|e| panic!("{e}"));
    let resolved =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));

    // then: unknown until an observation; a listed base proves nothing (ADR 0025), an absent one
    // shows the materialisation did not apply, and it is issued again
    assert!(matches!(
        unknown.pending.map(|p| p.outcome),
        Some(PendingOutcome::Unknown { .. })
    ));
    assert_eq!(still.pending, unknown.pending);
    assert_eq!(resolved.pending, None);
    assert_eq!(resolved.phase, PlacementPhase::Pulled);
    let again = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    assert!(matches!(
        again.accepted.as_slice(),
        [PlacementAction::Issue { .. }]
    ));
}

/// The image store's listing of `images` and the `Ready` `bases` with their disks.
fn store_listing(images: &[ImageDigest], bases: &[(&str, Option<u64>)]) -> ImageStoreListing {
    ImageStoreListing {
        images: images.to_vec(),
        bases: bases
            .iter()
            .map(|(name, disk_bytes)| ListedBase {
                base_name: BaseName::new(name).unwrap_or_else(|e| panic!("{e}")),
                digest: ImageDigest::sample(),
                disk_bytes: *disk_bytes,
            })
            .collect(),
    }
}

/// `observation` as a data plane of a later session than [`EPOCH`]'s sends it: its run epoch
/// is newer than the one any directive of these tests was sent under.
fn later(observation: Observation) -> Observation {
    Observation {
        epoch: mayfly_domain::Epoch::new(EPOCH.get() + 1),
        ..observation
    }
}

/// A complete inventory of the stopped VMs `names`, with `image_store` beside it (`None`: a 1.4
/// session, or a store that could not be listed), in the session of [`EPOCH`].
fn inventory(n: u128, names: &[&str], image_store: Option<ImageStoreListing>) -> Observation {
    Observation {
        observation_id: ObservationId::from_u128(0x0d00 + n),
        epoch: EPOCH,
        answers: None,
        observed_at_dp: Millis::new(0),
        kind: ObservationKind::Inventory {
            vms: names
                .iter()
                .map(|name| VmObservation {
                    name: (*name).to_owned(),
                    instance_id: None,
                    running: false,
                    guest: Some(mayfly_protocol::GuestOs::Linux),
                    memory_bytes: None,
                    disk_bytes: None,
                })
                .collect(),
            image_store,
            left: Vec::new(),
            open: Vec::new(),
        },
    }
}

#[test]
fn should_resolve_an_unknown_pull_from_the_listing_when_its_image_is_listed() {
    // given: a pull sent and past its deadline unanswered (its answer lost, as over a restart)
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let config = PlacementConfig::new(EPOCH);
    let manager = PlacementManager::new(
        &store,
        &journal,
        config,
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        &store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let worker = worker(&journal);
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH).with_placements(index);
    let _ = block_on(manager.run_pass());
    let _ = block_on(manager.run_pass());
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let sent = link.take();
    clock.advance(Millis::new(
        config.timeouts.pull.get() + config.reply_grace.get() + 1,
    ));
    let _ = block_on(manager.run_pass());
    let instance = placement_instance(&HostId::sample(), &ImageDigest::sample());
    let unknown =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));

    // when: a pass while it is unknown, an inventory without the listing (a 1.4 session), one
    // of the send's own session whose listing shows the image (it may predate the pull, or show
    // an entry removed since), then one of a later session that shows it pulled and verified
    let held = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let while_unknown = link.take();
    block_on(inbox.record(&inventory(1, &[], None))).unwrap_or_else(|e| panic!("{e}"));
    let still = block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    let listed = || Some(store_listing(&[ImageDigest::sample()], &[]));
    block_on(inbox.record(&inventory(2, &[], listed()))).unwrap_or_else(|e| panic!("{e}"));
    let same_session =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    block_on(inbox.record(&later(inventory(3, &[], listed())))).unwrap_or_else(|e| panic!("{e}"));
    let resolved =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    let _ = block_on(manager.run_pass());
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let next = link.take();

    // then: unknown leaves only on the listing (ADR 0025), nothing is issued meanwhile (P7), and
    // the pull is recorded completed without a second `PullImage`; the next step is the base
    assert!(matches!(
        unknown.pending.map(|p| p.outcome),
        Some(PendingOutcome::Unknown { .. })
    ));
    assert!(
        !held
            .accepted
            .iter()
            .any(|a| matches!(a, PlacementAction::Issue { .. })),
        "{:?}",
        held.accepted
    );
    assert!(while_unknown.is_empty(), "{while_unknown:?}");
    assert_eq!(still.pending, unknown.pending, "no listing, no resolution");
    assert_eq!(
        same_session.pending, unknown.pending,
        "a listing of the send's own session shows no pull completed"
    );
    assert_eq!(resolved.pending, None);
    assert_eq!(resolved.phase, PlacementPhase::Pulled);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        next.iter().map(|d| &d.kind).collect::<Vec<_>>(),
        vec![&DirectiveKind::MaterialiseImage {
            digest: ImageDigest::sample(),
            base_name: BaseName::new(BASE).unwrap_or_else(|e| panic!("{e}")),
            runner_version: "2.330.0".to_owned(),
        }]
    );
}

#[test]
fn should_resolve_an_unknown_pull_as_not_applied_when_a_listing_omits_its_image() {
    // given: a pull past its deadline unanswered
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let config = PlacementConfig::new(EPOCH);
    let manager = PlacementManager::new(
        &store,
        &journal,
        config,
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        &store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let worker = worker(&journal);
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH).with_placements(index);
    let _ = block_on(manager.run_pass());
    let _ = block_on(manager.run_pass());
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let first = link.take();
    clock.advance(Millis::new(
        config.timeouts.pull.get() + config.reply_grace.get() + 1,
    ));
    let _ = block_on(manager.run_pass());
    let instance = placement_instance(&HostId::sample(), &ImageDigest::sample());

    // when: a complete listing holds another image only (the pull was cut before its check)
    let listed = Some(store_listing(&[other_image()], &[]));
    block_on(inbox.record(&inventory(1, &[], listed))).unwrap_or_else(|e| panic!("{e}"));
    let resolved =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    let again = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let second = link.take();

    // then: it did not apply, and only now, with the outcome known, is the image pulled again
    // under a new directive
    assert_eq!(resolved.pending, None);
    assert_eq!(resolved.phase, PlacementPhase::Wanted);
    assert!(matches!(
        again.accepted.as_slice(),
        [PlacementAction::Issue { .. }]
    ));
    let pull = DirectiveKind::PullImage {
        digest: ImageDigest::sample(),
    };
    assert_eq!(
        first.iter().map(|d| &d.kind).collect::<Vec<_>>(),
        vec![&pull]
    );
    assert_eq!(
        second.iter().map(|d| &d.kind).collect::<Vec<_>>(),
        vec![&pull]
    );
    assert_ne!(
        first.first().map(|d| d.directive_id),
        second.first().map(|d| d.directive_id)
    );
}

/// Drives the sample placement to a materialisation sent and past its deadline unanswered,
/// returning the placement's stream instance.
fn unknown_materialisation(
    manager: &PlacementManager<
        '_,
        MemoryJournal,
        FakeClock,
        SeededRng,
        mayfly_control::store::NoNotifier,
        MemoryJournal,
    >,
    relay: &Relay<'_>,
    worker: &Worker,
    link: &Link,
    inbox: &Inbox<'_, MemoryJournal, FakeClock, SeededRng, mayfly_control::store::NoNotifier>,
    clock: &FakeClock,
    config: PlacementConfig,
) -> String {
    let _ = block_on(manager.run_pass());
    let _ = block_on(manager.run_pass());
    block_on(worker.catch_up(relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let pull = link
        .take()
        .first()
        .map_or(DirectiveId::from_u128(0), |d| d.directive_id);
    let pulled = answer(
        1,
        pull,
        ObservationKind::ImagePulled {
            digest: ImageDigest::sample(),
        },
    );
    block_on(inbox.record(&pulled)).unwrap_or_else(|e| panic!("{e}"));
    let _ = block_on(manager.run_pass());
    block_on(worker.catch_up(relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let _ = link.take();
    clock.advance(Millis::new(
        config.timeouts.materialise.get() + config.reply_grace.get() + 1,
    ));
    let _ = block_on(manager.run_pass());
    placement_instance(&HostId::sample(), &ImageDigest::sample())
}

#[test]
fn should_hold_the_materialisation_and_send_the_pull_when_the_floor_is_not_noted() {
    // given: a session whose floor is not noted, a pinned pool's image on no host
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let manager = PlacementManager::new(
        &store,
        &journal,
        PlacementConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let unnoted = Arc::new(AtomicBool::new(true));
    let relay: Relay<'_> = PlacementRelay::new(
        &store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    )
    .holding_unnoted(Arc::clone(&unnoted));
    let worker = worker(&journal);
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH).with_placements(index);

    // when: the pull is answered, the base is asked for, and then the floor is noted
    let _ = block_on(manager.run_pass());
    let _ = block_on(manager.run_pass());
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let pulls = link.take();
    let pull = pulls
        .first()
        .map_or(DirectiveId::from_u128(0), |d| d.directive_id);
    let pulled = answer(
        1,
        pull,
        ObservationKind::ImagePulled {
            digest: ImageDigest::sample(),
        },
    );
    block_on(inbox.record(&pulled)).unwrap_or_else(|e| panic!("{e}"));
    let _ = block_on(manager.run_pass());
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let while_held = link.take();
    let instance = placement_instance(&HostId::sample(), &ImageDigest::sample());
    let held = block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    unnoted.store(false, Ordering::Release);
    block_on(worker.expedite(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let lifted = link.take();
    // the same directive delivered again, as after a lost record of its send, held once more
    let stream = mayfly_control::store::stream_of::<ImagePlacement>(&instance)
        .unwrap_or_else(|e| panic!("{e}"));
    let issued = block_on(journal.read_stream(&stream, None, None))
        .unwrap_or_else(|e| panic!("{e}"))
        .into_iter()
        .rfind(|e| e.kind.event_type == "placement_directive_issued")
        .unwrap_or_else(|| panic!("the materialisation issued"));
    let key = DeliveryKey {
        consumer: ConsumerName::new(Relay::NAME).unwrap_or_else(|e| panic!("{e}")),
        event_id: issued.event_id,
    };
    let again = || {
        block_on(relay.handle(Delivery {
            event: &issued,
            fence: LeaseFence::new(7),
            key: &key,
        }))
    };
    unnoted.store(true, Ordering::Release);
    let resend_held = (again(), link.take());
    unnoted.store(false, Ordering::Release);
    let resend = (again(), link.take().len());

    // then: the pull went out; the base waited unsent, with no deadline running, and then went
    assert!(matches!(
        pulls.as_slice(),
        [Directive {
            kind: DirectiveKind::PullImage { .. },
            ..
        }]
    ));
    assert_eq!(while_held, Vec::new());
    assert_eq!(held.pending.map(|p| p.sent), Some(false));
    assert!(matches!(
        lifted.as_slice(),
        [Directive {
            kind: DirectiveKind::MaterialiseImage { .. },
            ..
        }]
    ));
    assert_eq!(
        resend_held,
        (Err(ConsumerError::new("floor_unnoted")), Vec::new())
    );
    assert_eq!(resend, (Ok(()), 1));
}

#[test]
fn should_resolve_an_unknown_materialisation_when_the_listing_shows_its_base_ready() {
    // given: a materialisation past its deadline unanswered; nothing admitted for the pool
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let config = PlacementConfig::new(EPOCH);
    let manager = PlacementManager::new(
        &store,
        &journal,
        config,
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        &store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let worker = worker(&journal);
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH).with_placements(index);
    let instance =
        unknown_materialisation(&manager, &relay, &worker, &link, &inbox, &clock, config);
    let before = reservations(&store, &journal);

    // when: a listing of a later session (a restart's) shows the base Ready, measured at 50 GiB
    let disk = 50 << 30;
    let listed = Some(store_listing(
        &[ImageDigest::sample()],
        &[(BASE, Some(disk))],
    ));
    block_on(inbox.record(&later(inventory(1, &[BASE], listed)))).unwrap_or_else(|e| panic!("{e}"));
    let resolved =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    let placed = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let after = reservations(&store, &journal);

    // then: materialised from the observation, with its disk, with no new directive, and the
    // pool is admitted on the host
    assert_eq!(before, 0);
    assert_eq!(resolved.pending, None);
    assert_eq!(resolved.phase, PlacementPhase::Materialised);
    assert_eq!(resolved.base, Some(RunnerVersion::new(2, 330, 0)));
    assert_eq!(resolved.disk_bytes, Some(disk));
    assert!(link.take().is_empty());
    assert_eq!(
        placed.bases.get(&(HostId::sample(), ImageDigest::sample())),
        Some(&BASE.to_owned())
    );
    assert_eq!(after, 2, "the pool is admitted once its base is Ready");
}

#[test]
fn should_resolve_nothing_when_the_listed_base_is_not_ready() {
    // given: a materialisation past its deadline unanswered
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let config = PlacementConfig::new(EPOCH);
    let manager = PlacementManager::new(
        &store,
        &journal,
        config,
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        &store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let worker = worker(&journal);
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH).with_placements(index);
    let instance =
        unknown_materialisation(&manager, &relay, &worker, &link, &inbox, &clock, config);
    let unknown =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));

    // when: the inventory lists a VM under the base's name that the store's listing does not
    // show Ready (half made, quarantined or retiring), the image itself listed
    let listed = Some(store_listing(&[ImageDigest::sample()], &[]));
    block_on(inbox.record(&later(inventory(1, &[BASE], listed)))).unwrap_or_else(|e| panic!("{e}"));
    let after = block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    let pass = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));

    // then: the outcome stays unknown (`materialisedOnlyFromReady`), no directive is issued
    // (P7) and the pool is not admitted
    assert!(matches!(
        unknown.pending.map(|p| p.outcome),
        Some(PendingOutcome::Unknown { .. })
    ));
    assert_eq!(after.pending, unknown.pending);
    assert_eq!(after.phase, PlacementPhase::Pulled);
    assert!(
        !pass
            .accepted
            .iter()
            .any(|a| matches!(a, PlacementAction::Issue { .. })),
        "{:?}",
        pass.accepted
    );
    assert!(link.take().is_empty());
    assert_eq!(reservations(&store, &journal), 0);
}

#[test]
fn should_leave_the_outcome_unknown_when_the_host_answers_busy() {
    // given: a base's materialisation, sent
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let config = PlacementConfig::new(EPOCH);
    let manager = PlacementManager::new(
        &store,
        &journal,
        config,
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        &store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let worker = worker(&journal);
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH).with_placements(index);
    let sent = || {
        let _ = block_on(manager.run_pass());
        block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
        link.take()
            .first()
            .map_or(DirectiveId::from_u128(0), |d| d.directive_id)
    };
    let _ = block_on(manager.run_pass());
    let pulled = answer(
        1,
        sent(),
        ObservationKind::ImagePulled {
            digest: ImageDigest::sample(),
        },
    );
    block_on(inbox.record(&pulled)).unwrap_or_else(|e| panic!("{e}"));
    let materialise = sent();
    let state = || {
        block_on(store.load::<ImagePlacement>(&placement_instance(
            &HostId::sample(),
            &ImageDigest::sample(),
        )))
        .unwrap_or_else(|e| panic!("{e}"))
    };

    // when: an earlier run's clone still has the name, and the deadline passes; a listing says so,
    // and the next one shows it over with nothing made
    let busy = answer(
        2,
        materialise,
        ObservationKind::DirectiveRefused {
            reason: mayfly_protocol::RefusalReason::Busy,
        },
    );
    block_on(inbox.record(&busy)).unwrap_or_else(|e| panic!("{e}"));
    let refused = state();
    clock.advance(Millis::new(
        config.timeouts.materialise.get() + config.reply_grace.get() + 1,
    ));
    let _ = block_on(manager.run_pass());
    let unknown = state();
    let mut listed = inventory(3, &[], Some(store_listing(&[ImageDigest::sample()], &[])));
    if let ObservationKind::Inventory { open, .. } = &mut listed.kind {
        open.push(OpenEffect {
            on: OpenTarget::Base(BaseName::new(BASE).unwrap_or_else(|e| panic!("{e}"))),
            by: OpenBy::Process { pid: Some(4242) },
        });
    }
    block_on(inbox.record(&listed)).unwrap_or_else(|e| panic!("{e}"));
    let open = state();
    let over = inventory(4, &[], Some(store_listing(&[ImageDigest::sample()], &[])));
    block_on(inbox.record(&over)).unwrap_or_else(|e| panic!("{e}"));

    // then: it has not failed, and only the listing without it settles it
    assert_eq!(
        refused.pending.map(|p| p.outcome),
        Some(PendingOutcome::InFlight)
    );
    assert!(matches!(
        unknown.pending.map(|p| p.outcome),
        Some(PendingOutcome::Unknown { .. })
    ));
    assert_eq!(refused.phase, PlacementPhase::Pulled);
    assert_eq!(open.pending, unknown.pending);
    assert_eq!(state().pending, None);
    assert_eq!(state().phase, PlacementPhase::Pulled);
}

#[test]
fn should_resolve_nothing_when_the_listing_is_of_the_sends_own_epoch() {
    // given: a materialisation sent under EPOCH and past its deadline unanswered
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let config = PlacementConfig::new(EPOCH);
    let manager = PlacementManager::new(
        &store,
        &journal,
        config,
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        &store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let worker = worker(&journal);
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH).with_placements(index);
    let instance =
        unknown_materialisation(&manager, &relay, &worker, &link, &inbox, &clock, config);
    let unknown =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    let ready = || Some(store_listing(&[ImageDigest::sample()], &[(BASE, None)]));

    // when: a listing of the send's own session shows the base Ready (it may predate the
    // effect: a base of that name made earlier and since evicted), then one of a later session
    block_on(inbox.record(&inventory(1, &[BASE], ready()))).unwrap_or_else(|e| panic!("{e}"));
    let same = block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));
    block_on(inbox.record(&later(inventory(2, &[BASE], ready()))))
        .unwrap_or_else(|e| panic!("{e}"));
    let resolved =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));

    // then: only the later session's listing shows the directive completed
    assert_eq!(unknown.pending.and_then(|p| p.sent_epoch), Some(EPOCH));
    assert_eq!(same.pending, unknown.pending);
    assert_eq!(resolved.pending, None);
    assert_eq!(resolved.phase, PlacementPhase::Materialised);
}

#[test]
fn should_resolve_nothing_from_a_listing_when_the_directive_is_in_flight() {
    // given: a pull sent, its deadline not passed
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let index = PlacementIndex::default();
    let manager = PlacementManager::new(
        &store,
        &journal,
        PlacementConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        &store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let worker = worker(&journal);
    let inbox = Inbox::new(&store, HostId::sample(), EPOCH).with_placements(index);
    let _ = block_on(manager.run_pass());
    let _ = block_on(manager.run_pass());
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let instance = placement_instance(&HostId::sample(), &ImageDigest::sample());
    let in_flight =
        block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));

    // when: listings of a later session that show the image pulled and that omit it
    let listed = Some(store_listing(&[ImageDigest::sample()], &[]));
    block_on(inbox.record(&later(inventory(1, &[], listed)))).unwrap_or_else(|e| panic!("{e}"));
    let omitted = Some(store_listing(&[], &[]));
    block_on(inbox.record(&later(inventory(2, &[], omitted)))).unwrap_or_else(|e| panic!("{e}"));
    let after = block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));

    // then: an answer may still come, so nothing is read from a listing (`inbox::resolvable`)
    assert!(matches!(
        in_flight.pending.map(|p| p.outcome),
        Some(PendingOutcome::InFlight)
    ));
    assert_eq!(after.pending, in_flight.pending);
    assert_eq!(after.phase, PlacementPhase::Pulling);
}

#[test]
fn should_trip_the_breaker_when_the_pinned_runner_version_expires() {
    // given
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = world(&store);
    let manager = PlacementManager::new(
        &store,
        &journal,
        PlacementConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
        PlacementIndex::default(),
    );
    let open = terms(&world.pool(&pool())).is_some_and(|t| t.open);

    // when: GitHub no longer accepts runner 2.330.0
    let _ = world.command::<Image>(
        image_instance(&ImageDigest::sample()),
        Actor::Startup,
        ImageCommand::RecordRunnerVersionExpired {
            minimum: RunnerVersion::new(2, 331, 0),
        },
    );
    let first = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let second = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: P18, the pin's breaker trips once with a named reason, closing the pool's terms
    let state = world.pool(&pool());
    assert!(open);
    assert!(
        first
            .accepted
            .iter()
            .any(|a| matches!(a, PlacementAction::Trip { .. }))
    );
    assert!(
        !second
            .actions
            .iter()
            .any(|a| matches!(a, PlacementAction::Trip { .. }))
    );
    assert!(
        state
            .breakers
            .get(&ImageDigest::sample())
            .is_some_and(|b| b.tripped_at.is_some())
    );
    assert!(terms(&state).is_some_and(|t| !t.open));
}

/// Places the sample image on the sample host through the manager, the relay and the inbox,
/// the data plane answering the materialisation with `disk_bytes`.
fn place_through_the_link(store: &FleetStore, journal: &MemoryJournal, disk_bytes: Option<u64>) {
    let index = PlacementIndex::default();
    let manager = PlacementManager::new(
        store,
        journal,
        PlacementConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let worker = worker(journal);
    let inbox = Inbox::new(store, HostId::sample(), EPOCH).with_placements(index);
    let _ = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let _ = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let pull = link
        .take()
        .first()
        .map_or(DirectiveId::from_u128(0), |d| d.directive_id);
    let pulled = answer(
        11,
        pull,
        ObservationKind::ImagePulled {
            digest: ImageDigest::sample(),
        },
    );
    block_on(inbox.record(&pulled)).unwrap_or_else(|e| panic!("{e}"));
    let _ = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    block_on(worker.catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    let made = link
        .take()
        .first()
        .map_or(DirectiveId::from_u128(0), |d| d.directive_id);
    let materialised = answer(
        12,
        made,
        ObservationKind::ImageMaterialised {
            digest: ImageDigest::sample(),
            base_name: BaseName::new(BASE).unwrap_or_else(|e| panic!("{e}")),
            disk_bytes,
        },
    );
    block_on(inbox.record(&materialised)).unwrap_or_else(|e| panic!("{e}"));
}

/// Reconfigures the pool with no disk (`clone_disk_gib` absent) and four VMs, and assigns four
/// jobs.
fn unsized_pool(world: &mut World<'_>) {
    let _ = world.command::<Pool>(
        pool().as_str(),
        Actor::Operator { uid: 501 },
        PoolCommand::ConfigurePool(ConfigurePool {
            revision: 2,
            tier: TrustTier::Trusted,
            os: GuestOs::Linux,
            vm_resources: Resources::new(4 << 30, 0),
            max_running: 4,
            min_prepared: Some(0),
            breaker_threshold: 3,
            breaker_window: Millis::new(30 * 60_000),
        }),
    );
    world.apply_terms(&pool());
    world.trusted_jobs(&pool(), 4);
}

fn reserved_disks(store: &FleetStore, journal: &MemoryJournal) -> Vec<u64> {
    let reconciler = Reconciler::new(
        store,
        journal,
        ReconcilerConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
    );
    let report = block_on(reconciler.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    report
        .accepted
        .iter()
        .filter_map(|c| match c {
            PassCommand::ReserveSlot { resources, .. } => Some(resources.disk_bytes),
            _ => None,
        })
        .collect()
}

#[test]
fn should_cap_reservations_by_the_hosts_disk_when_the_placed_base_reports_its_disk() {
    // given: 1 TiB of disk on the host; a pool with no configured disk wanting four VMs
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = world(&store);
    unsized_pool(&mut world);

    // when: the data plane reports the base at 400 GiB (protocol 1.4)
    place_through_the_link(&store, &journal, Some(400 << 30));
    let disks = reserved_disks(&store, &journal);

    // then: each clone is planned at its base's disk, so two fit, not four (CP-07, F3)
    assert_eq!(disks, vec![400 << 30, 400 << 30]);
}

#[test]
fn should_plan_no_disk_when_the_materialised_answer_carries_none() {
    // given: the same pool, its base materialised by a data plane of protocol 1.3 or older
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = world(&store);
    unsized_pool(&mut world);
    let older = ObservationKind::ImageMaterialised {
        digest: ImageDigest::sample(),
        base_name: BaseName::new(BASE).unwrap_or_else(|e| panic!("{e}")),
        disk_bytes: Some(400 << 30),
    }
    .written_in(mayfly_protocol::GUEST_IDENTITY);
    let ObservationKind::ImageMaterialised { disk_bytes, .. } = older else {
        panic!("{older:?}");
    };

    // when
    place_through_the_link(&store, &journal, disk_bytes);
    let disks = reserved_disks(&store, &journal);
    let instance = placement_instance(&HostId::sample(), &ImageDigest::sample());
    let state = block_on(store.load::<ImagePlacement>(&instance)).unwrap_or_else(|e| panic!("{e}"));

    // then: unknown, never a default; every clone planned with no disk, the data plane's gate
    // (I33) refusing what does not fit, as before CP-07
    assert_eq!(state.disk_bytes, None);
    assert_eq!(state.phase, PlacementPhase::Materialised);
    assert_eq!(disks, vec![0, 0, 0, 0]);
}

/// The pool moved off the sample image to `other_image()`, both placed on the sample host:
/// the sample image's base is materialised, unpinned and, with no lease, unreferenced.
fn repinned(world: &mut World<'_>) {
    world.place(&ImageDigest::sample());
    let _ = world.command::<Pool>(
        pool().as_str(),
        Actor::Operator { uid: 501 },
        PoolCommand::PinImage {
            digest: other_image(),
            verified_ref: Some(EventId::from_u128(8)),
        },
    );
    world.place(&other_image());
    world.apply_terms(&pool());
}

/// A second writer on `memory` saving `body` on `A`'s `instance`.
fn command_on<A: mayfly_control_domain::Aggregate>(
    memory: &MemoryJournal,
    id: u128,
    instance: &str,
    actor: Actor,
    body: A::Body,
) where
    A::Body: Clone,
{
    let store = store(memory, &FakeClock::at(T0));
    let command =
        mayfly_control_domain::Command::new(CommandId::from_u128(id), T0, EPOCH, actor, body);
    match block_on(store.execute::<A>(mayfly_control::store::SaveRequest::new(instance, command)))
        .unwrap_or_else(|e| panic!("{e}"))
    {
        mayfly_control::store::Outcome::Accepted { .. } => {}
        mayfly_control::store::Outcome::Refused { rejection, .. } => {
            panic!(
                "refused: {}",
                mayfly_control_domain::Rejection::code(&rejection)
            )
        }
    }
}

fn evictions(report: &mayfly_control::placement::PlacementReport) -> usize {
    report
        .actions
        .iter()
        .filter(|a| matches!(a, PlacementAction::Evict { .. }))
        .count()
}

#[test]
fn should_refuse_the_eviction_when_a_lease_is_reserved_between_the_read_and_the_save() {
    // given: the old base is evictable when the manager reads, and a lease is reserved on its
    // host right before the eviction commits
    let kit = kit();
    let fleet_store = store(&kit.memory, &FakeClock::at(T0));
    let mut world = world(&fleet_store);
    repinned(&mut world);
    let terms_revision = world
        .host(&HostId::sample())
        .pool_terms
        .get(&pool())
        .map_or(0, |t| t.revision);
    let memory = kit.memory.clone();
    let old = placement_instance(&HostId::sample(), &ImageDigest::sample());
    kit.journal.before_next_append(BeforeAppend::new(
        stream(&format!("placement-{old}")),
        move || {
            command_on::<Host>(
                &memory,
                0xE51,
                HostId::sample().as_str(),
                Actor::Automation {
                    policy: "reconciler",
                },
                HostCommand::ReserveSlot(ReserveSlot {
                    attempt_id: mayfly_domain::AttemptId::from_u128(0xA1),
                    pool: pool(),
                    os: GuestOs::Linux,
                    resources: Resources::new(4 << 30, 50 << 30),
                    terms_revision,
                }),
            );
        },
    ));
    let manager = PlacementManager::new(
        &kit.store,
        &kit.memory,
        PlacementConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
        PlacementIndex::default(),
    );

    // when
    let raced = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    let next = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: the unit read the moved host stream and was refused; the next pass counts the new,
    // unstarted lease as referencing every base on the host and plans no eviction
    let state = block_on(kit.store.load::<ImagePlacement>(&old)).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        raced
            .failed
            .iter()
            .any(|(a, code)| matches!(a, PlacementAction::Evict { .. }) && *code == "conflict"),
        "{:?}",
        raced.failed
    );
    assert_eq!(state.phase, PlacementPhase::Materialised);
    assert_eq!(evictions(&next), 0);
}

#[test]
fn should_evict_the_unpinned_base_when_nothing_references_it() {
    // given
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = world(&store);
    repinned(&mut world);
    let manager = PlacementManager::new(
        &store,
        &journal,
        PlacementConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
        PlacementIndex::default(),
    );

    // when
    let report = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: P17, the old image's base only
    assert!(matches!(
        report.accepted.as_slice(),
        [PlacementAction::Evict { digest, .. }] if *digest == ImageDigest::sample()
    ));
}

#[test]
fn should_keep_every_base_on_a_host_when_a_lease_there_has_no_attempt_yet() {
    // given: the old base is unpinned and no attempt runs it, but a lease on its host is not
    // started (its attempt row does not exist)
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = world(&store);
    repinned(&mut world);
    let terms_revision = world
        .host(&HostId::sample())
        .pool_terms
        .get(&pool())
        .map_or(0, |t| t.revision);
    world
        .command::<Host>(
            HostId::sample().as_str(),
            Actor::Automation {
                policy: "reconciler",
            },
            HostCommand::ReserveSlot(ReserveSlot {
                attempt_id: mayfly_domain::AttemptId::from_u128(0xA2),
                pool: pool(),
                os: GuestOs::Linux,
                resources: Resources::new(4 << 30, 50 << 30),
                terms_revision,
            }),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    let manager = PlacementManager::new(
        &store,
        &journal,
        PlacementConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
        PlacementIndex::default(),
    );

    // when
    let report = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: fail closed, nothing evicted under a lease whose image is not known yet
    assert_eq!(evictions(&report), 0);
}

#[test]
fn should_refuse_a_withdrawal_when_a_pin_commits_between_the_check_and_the_save() {
    // given: the pool pins another image when the withdrawal checks, and pins this one again
    // right before the withdrawal commits
    let kit = kit();
    let fleet_store = store(&kit.memory, &FakeClock::at(T0));
    let mut world = world(&fleet_store);
    repinned(&mut world);
    let memory = kit.memory.clone();
    kit.journal.before_next_append(BeforeAppend::new(
        stream(&format!("image-{}", image_instance(&ImageDigest::sample()))),
        move || {
            command_on::<Pool>(
                &memory,
                0xE52,
                pool().as_str(),
                Actor::Operator { uid: 501 },
                PoolCommand::PinImage {
                    digest: ImageDigest::sample(),
                    verified_ref: Some(EventId::from_u128(9)),
                },
            );
        },
    ));

    // when
    let withdrawn = block_on(withdraw_image(
        &kit.store,
        &kit.memory,
        &ImageDigest::sample(),
        Actor::Operator { uid: 501 },
        CommandId::from_u128(0x3d03),
        EPOCH,
    ));

    // then: the unit read the moved pool stream and was refused; the retry found the pin
    let image = block_on(
        kit.store
            .load::<Image>(image_instance(&ImageDigest::sample())),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(withdrawn, Err(WithdrawError::Pinned(pool())));
    assert_ne!(
        image.status,
        mayfly_control_domain::image::ImageStatus::Withdrawn
    );
}

#[test]
fn should_record_only_timeouts_when_the_manager_is_in_safe_mode() {
    // given: a pinned image on no host yet
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let _world = world(&store);
    let manager = PlacementManager::new(
        &store,
        &journal,
        PlacementConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
        PlacementIndex::default(),
    );

    // when: a pass in safe mode, then one after it
    manager.set_safe_mode(true);
    let safe = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    manager.set_safe_mode(false);
    let normal = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: I29, nothing decided while safe; the request once normal
    assert!(safe.actions.is_empty(), "{:?}", safe.actions);
    assert!(matches!(
        normal.accepted.as_slice(),
        [PlacementAction::Request { .. }]
    ));
}

#[test]
fn should_leave_the_breaker_reset_when_an_operator_resets_it_after_the_expiry() {
    // given: the pin's runner version expired and the manager tripped the breaker
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = store(&journal, &clock);
    let mut world = world(&store);
    let manager = PlacementManager::new(
        &store,
        &journal,
        PlacementConfig::new(EPOCH),
        mayfly_control::delivery::Kicks::new(8),
        PlacementIndex::default(),
    );
    let _ = world.command::<Image>(
        image_instance(&ImageDigest::sample()),
        Actor::Startup,
        ImageCommand::RecordRunnerVersionExpired {
            minimum: RunnerVersion::new(2, 331, 0),
        },
    );
    let _ = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // when: an operator resets it, and the manager passes again over the same expiry
    world
        .command::<Pool>(
            pool().as_str(),
            Actor::Operator { uid: 501 },
            PoolCommand::ResetBreaker {
                digest: ImageDigest::sample(),
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
    let _ = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));

    // then: the trip is answered by its receipt; the operator's reset stands
    let state = world.pool(&pool());
    assert!(
        state
            .breakers
            .get(&ImageDigest::sample())
            .is_none_or(|b| b.tripped_at.is_none())
    );
}
