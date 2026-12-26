//! DP-08's decision B (owner, 2026-12-21) at component level: a placement directive an older run
//! sent and left in flight is recorded `Unknown` by the new run's recovery, before its deadline,
//! and the image listing beside the recovery inventory, of the new run's epoch, resolves it by
//! observation, with no new directive while it is unknown; a pull or a build issued and never sent
//! stays in flight and the relay sends it under the new epoch (`formal/image_store.qnt`'s
//! `newRun`, `sentAtRestartListedResolvesTest`, `sentAtRestartAbsentNotAppliedTest`,
//! `heldAtRestartSentUnderNewRunTest`).

use std::collections::BTreeMap;

use mayfly_control::journal::Journal as _;
use mayfly_control::queries;
use mayfly_control::recovery::{Recovery, Startup, StartupConfig};
use mayfly_control::saga::{AttemptSaga, SagaConfig};
use mayfly_control::store::{NoNotifier, decode_event};
use mayfly_control_domain::placement::{PlacementDirective, PlacementEvent};
use mayfly_domain::Epoch;
use mayfly_protocol::Hello;

use super::*;
use crate::recovery_kit::{Responder, Structure, build, hello, projections};

/// The new run's epoch: the restart mints one above the first run's [`EPOCH`].
const NEW_RUN: Epoch = Epoch::new(2);

type FleetStartup<'s> = Startup<'s, MemoryJournal, FakeClock, SeededRng, NoNotifier>;

pub(super) mod lost;
mod settled;

/// The first run (epoch [`EPOCH`]) and what its placement manager, relay and inbox share.
pub(super) struct FirstRun<'s> {
    pub(super) manager:
        PlacementManager<'s, MemoryJournal, FakeClock, SeededRng, NoNotifier, MemoryJournal>,
    pub(super) relay: Relay<'s>,
    pub(super) worker: Worker,
    pub(super) link: Link,
    pub(super) inbox: Inbox<'s, MemoryJournal, FakeClock, SeededRng, NoNotifier>,
}

fn first_run<'s>(store: &'s FleetStore, journal: &'s MemoryJournal) -> FirstRun<'s> {
    first_run_with(store, journal, PlacementIndex::default())
}

/// [`first_run`] sharing `index` with the start-up that recovered.
pub(super) fn first_run_with<'s>(
    store: &'s FleetStore,
    journal: &'s MemoryJournal,
    index: PlacementIndex,
) -> FirstRun<'s> {
    let link = Link::default();
    FirstRun {
        manager: PlacementManager::new(
            store,
            journal,
            PlacementConfig::new(EPOCH),
            mayfly_control::delivery::Kicks::new(8),
            index.clone(),
        ),
        relay: PlacementRelay::new(
            store,
            link.clone(),
            FakeClock::at(Millis::new(0)),
            sessions(),
            PlacementRelayConfig::default(),
            &DeliveryConfig::default(),
            index.clone(),
        ),
        worker: worker(journal),
        link,
        inbox: Inbox::new(store, HostId::sample(), EPOCH).with_placements(index),
    }
}

impl FirstRun<'_> {
    /// The first run requests the pin's placement and issues its pull; `send` lets the relay
    /// put it on the link (`RecordSent`), or leaves it held unsent.
    pub(super) fn pull(&self, send: bool) {
        let _ = block_on(self.manager.run_pass());
        let _ = block_on(self.manager.run_pass());
        if send {
            block_on(self.worker.catch_up(&self.relay)).unwrap_or_else(|e| panic!("{e:?}"));
        }
    }

    /// The first run's pull is answered and its materialisation issued and sent; returns the
    /// materialisation's id.
    pub(super) fn materialise(&self) -> DirectiveId {
        self.pull(true);
        let pull = self
            .link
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
        block_on(self.inbox.record(&pulled)).unwrap_or_else(|e| panic!("{e}"));
        let _ = block_on(self.manager.run_pass());
        block_on(self.worker.catch_up(&self.relay)).unwrap_or_else(|e| panic!("{e:?}"));
        self.link
            .take()
            .first()
            .map_or(DirectiveId::from_u128(0), |d| d.directive_id)
    }
}

/// A start-up of the sample host over `store`, opened with a data plane at `floor`.
fn opened<'s>(
    store: &'s FleetStore,
    journal: &MemoryJournal,
    index: &PlacementIndex,
    sessions: &HostSessions,
    floor: u64,
) -> (FleetStartup<'s>, Epoch) {
    opened_with(store, journal, index, sessions, hello(floor))
}

/// [`opened`] for a data plane saying `hello`.
fn opened_with<'s>(
    store: &'s FleetStore,
    journal: &MemoryJournal,
    index: &PlacementIndex,
    sessions: &HostSessions,
    hello: Hello,
) -> (FleetStartup<'s>, Epoch) {
    let floor = hello.epoch_floor.get();
    let startup = Startup::new(
        store,
        sessions.clone(),
        StartupConfig {
            host: HostId::sample(),
            boot_id: format!("boot-{floor}"),
            version: "0.1.0".to_owned(),
            reserves: Resources::new(0, 0),
            crash_loop: false,
        },
    )
    .with_placements(index.clone());
    let mut link = Responder::new(hello);
    let opened = block_on(startup.open(
        &mut link,
        &Structure(true),
        (journal, &projections(), &build()),
    ))
    .unwrap_or_else(|e| panic!("{e}"));
    (startup, opened.epoch)
}

/// The store of a host whose first run (epoch [`EPOCH`]) started and recovered an empty host,
/// with the world of `placement.rs` (the pool pinned to the sample image) built in it.
fn first_run_store(journal: &MemoryJournal, clock: &FakeClock) -> FleetStore {
    let store = store(journal, clock);
    let sessions = HostSessions::new();
    let (startup, epoch) = opened(&store, journal, &PlacementIndex::default(), &sessions, 0);
    assert_eq!(epoch, EPOCH);
    let saga = AttemptSaga::new(&store, sessions, SagaConfig::default());
    let recovery = block_on(startup.recover(&inventory(0x4f, &[], None), &BTreeMap::new(), &saga))
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(matches!(recovery, Recovery::Completed(_)), "{recovery:?}");
    drop(startup);
    store
}

/// The restart: a new process's start-up over the same journal, with a fresh placement index,
/// opened above the first run's epoch.
fn restarted<'s>(
    store: &'s FleetStore,
    journal: &MemoryJournal,
    index: &PlacementIndex,
    sessions: &HostSessions,
) -> FleetStartup<'s> {
    let (startup, epoch) = opened(store, journal, index, sessions, EPOCH.get());
    assert_eq!(epoch, NEW_RUN);
    startup
}

/// Recovery from the new run's first inventory of the stopped VMs `names`, with `listing`
/// beside it.
fn recover(
    startup: &FleetStartup<'_>,
    store: &FleetStore,
    sessions: &HostSessions,
    names: &[&str],
    listing: Option<ImageStoreListing>,
) {
    recover_from(startup, store, sessions, 0x50, names, listing);
}

/// Recovery from the inventory `seed` names (its observation), as [`recover`].
fn recover_from(
    startup: &FleetStartup<'_>,
    store: &FleetStore,
    sessions: &HostSessions,
    seed: u128,
    names: &[&str],
    listing: Option<ImageStoreListing>,
) {
    let saga = AttemptSaga::new(store, sessions.clone(), SagaConfig::default());
    let recovery = block_on(startup.recover(
        &later(inventory(seed, names, listing)),
        &BTreeMap::new(),
        &saga,
    ))
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(matches!(recovery, Recovery::Completed(_)), "{recovery:?}");
}

pub(super) fn instance() -> String {
    placement_instance(&HostId::sample(), &ImageDigest::sample())
}

fn events(journal: &MemoryJournal) -> Vec<PlacementEvent> {
    block_on(journal.read_stream(&stream(&format!("placement-{}", instance())), None, None))
        .unwrap_or_else(|e| panic!("{e}"))
        .iter()
        .map(|e| decode_event::<PlacementEvent>(e).unwrap_or_else(|e| panic!("{e:?}")))
        .collect()
}

/// The directives issued on the placement, in order.
fn issued(journal: &MemoryJournal) -> Vec<PlacementDirective> {
    events(journal)
        .iter()
        .filter_map(|e| match e {
            PlacementEvent::PlacementDirectiveIssued(i) => Some(i.directive),
            _ => None,
        })
        .collect()
}

/// Whether the placement's outcome was recorded unknown before the deadline (the clock never
/// moved), under the new run's epoch.
fn unknown_at_the_new_run(journal: &MemoryJournal) -> bool {
    let events = events(journal);
    let advanced = events
        .iter()
        .position(|e| matches!(e, PlacementEvent::PlacementEpochAdvanced(a) if a.epoch == NEW_RUN));
    let unknown = events
        .iter()
        .position(|e| matches!(e, PlacementEvent::PlacementOutcomeUnknown(u) if u.since == T0));
    advanced.is_some() && advanced < unknown
}

/// The new run's placement manager, relay and a worker, sharing `index`.
fn new_run_pass(
    store: &FleetStore,
    journal: &MemoryJournal,
    index: &PlacementIndex,
    sessions: &HostSessions,
) -> (mayfly_control::placement::PlacementReport, Vec<Directive>) {
    let manager = PlacementManager::new(
        store,
        journal,
        PlacementConfig::new(NEW_RUN),
        mayfly_control::delivery::Kicks::new(8),
        index.clone(),
    );
    let link = Link::default();
    let relay: Relay<'_> = PlacementRelay::new(
        store,
        link.clone(),
        FakeClock::at(Millis::new(0)),
        sessions.clone(),
        PlacementRelayConfig::default(),
        &DeliveryConfig::default(),
        index.clone(),
    );
    let report = block_on(manager.run_pass()).unwrap_or_else(|e| panic!("{e}"));
    block_on(worker(journal).catch_up(&relay)).unwrap_or_else(|e| panic!("{e:?}"));
    (report, link.take())
}

#[test]
fn should_resolve_a_pull_sent_before_the_restart_from_the_recovery_listing_when_its_image_is_listed()
 {
    // given: the first run sent the pull (deadline two hours away) and died before its answer
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    first_run(&store, &journal).pull(true);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when: the restart recovers from an inventory whose listing shows the image pulled and
    // verified, then the new run's manager passes
    let startup = restarted(&store, &journal, &index, &sessions);
    recover(
        &startup,
        &store,
        &sessions,
        &[],
        Some(store_listing(&[ImageDigest::sample()], &[])),
    );
    let resolved =
        block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"));
    let (_, next) = new_run_pass(&store, &journal, &index, &sessions);

    // then: Unknown at the new run, before the deadline, resolved pulled by the listing, never
    // pulled again: the next directive is the base's materialisation, under the new epoch
    assert!(unknown_at_the_new_run(&journal), "{:?}", events(&journal));
    assert_eq!(resolved.pending, None);
    assert_eq!(resolved.phase, PlacementPhase::Pulled);
    assert_eq!(
        issued(&journal),
        vec![
            PlacementDirective::PullImage,
            PlacementDirective::MaterialiseImage {
                runner_version: RunnerVersion::new(2, 330, 0)
            },
        ]
    );
    assert_eq!(next.len(), 1, "{next:?}");
    assert_eq!(next[0].epoch, NEW_RUN);
}

#[test]
fn should_resolve_a_pull_sent_before_the_restart_as_not_applied_when_the_recovery_listing_omits_it()
{
    // given: the first run sent the pull and died before it ran
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    first_run(&store, &journal).pull(true);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when: the recovery inventory's listing holds another image only
    let startup = restarted(&store, &journal, &index, &sessions);
    recover(
        &startup,
        &store,
        &sessions,
        &[],
        Some(store_listing(&[other_image()], &[])),
    );
    let resolved =
        block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"));
    clock.advance(wait_delay(1));
    let (_, next) = new_run_pass(&store, &journal, &index, &sessions);

    // then: Unknown at the new run, then not applied by observation; only then is the image
    // pulled again, under a new directive and the new epoch
    assert!(unknown_at_the_new_run(&journal), "{:?}", events(&journal));
    assert!(
        events(&journal)
            .iter()
            .any(|e| matches!(e, PlacementEvent::PlacementDirectiveNotApplied(_)))
    );
    assert_eq!(resolved.pending, None);
    assert_eq!(resolved.phase, PlacementPhase::Wanted);
    assert_eq!(
        issued(&journal),
        vec![PlacementDirective::PullImage, PlacementDirective::PullImage]
    );
    assert_eq!(next.len(), 1, "{next:?}");
    assert_eq!(next[0].epoch, NEW_RUN);
}

#[test]
fn should_resolve_a_materialisation_sent_before_the_restart_when_the_recovery_listing_shows_its_base_ready()
 {
    // given: the first run sent the base's materialisation (deadline an hour away) and died
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    first_run(&store, &journal).materialise();
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when: the recovery listing shows the base Ready, measured at 50 GiB
    let disk = 50 << 30;
    let startup = restarted(&store, &journal, &index, &sessions);
    recover(
        &startup,
        &store,
        &sessions,
        &[BASE],
        Some(store_listing(
            &[ImageDigest::sample()],
            &[(BASE, Some(disk))],
        )),
    );
    let resolved =
        block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"));
    let (report, next) = new_run_pass(&store, &journal, &index, &sessions);

    // then: materialised from the listing at recovery, with its disk and no new directive; the
    // base is what clones of the pool are made from on the host
    assert!(unknown_at_the_new_run(&journal), "{:?}", events(&journal));
    assert_eq!(resolved.pending, None);
    assert_eq!(resolved.phase, PlacementPhase::Materialised);
    assert_eq!(resolved.disk_bytes, Some(disk));
    assert_eq!(issued(&journal).len(), 2, "one pull, one materialisation");
    assert!(next.is_empty(), "{next:?}");
    assert_eq!(
        report.bases.get(&(HostId::sample(), ImageDigest::sample())),
        Some(&BASE.to_owned())
    );
}

#[test]
fn should_resolve_a_materialisation_sent_before_the_restart_as_not_applied_when_its_base_is_absent()
{
    // given: the first run sent the base's materialisation and died before it began
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    first_run(&store, &journal).materialise();
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when: the recovery inventory shows neither the base nor a VM under its name
    let startup = restarted(&store, &journal, &index, &sessions);
    recover(
        &startup,
        &store,
        &sessions,
        &[],
        Some(store_listing(&[ImageDigest::sample()], &[])),
    );
    let resolved =
        block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"));
    clock.advance(wait_delay(1));
    let (_, next) = new_run_pass(&store, &journal, &index, &sessions);

    // then: not applied by observation, and only then materialised again under the new epoch
    assert!(unknown_at_the_new_run(&journal), "{:?}", events(&journal));
    assert_eq!(resolved.pending, None);
    assert_eq!(resolved.phase, PlacementPhase::Pulled);
    assert_eq!(
        issued(&journal).len(),
        3,
        "the materialisation issued again"
    );
    assert_eq!(next.len(), 1, "{next:?}");
    assert_eq!(next[0].epoch, NEW_RUN);
}

#[test]
fn should_keep_a_pull_sent_before_the_restart_unknown_and_counted_when_the_recovery_inventory_has_no_listing()
 {
    // given: the first run sent the pull and died; the new run's data plane speaks 1.4
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    first_run(&store, &journal).pull(true);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when: the recovery inventory carries no image listing
    let startup = restarted(&store, &journal, &index, &sessions);
    recover(&startup, &store, &sessions, &[], None);
    let view = block_on(queries::fleet(&journal)).unwrap_or_else(|e| panic!("{e}"));
    let (report, next) = new_run_pass(&store, &journal, &index, &sessions);

    // then: Unknown, shown as such on the placement's row (what `mayfly status` counts), and
    // nothing issued while it is (P7); a later run's listing resolves it
    // (`should_record_the_unknown_once_and_resolve_it_at_a_later_restart_when_the_first_restart_had_no_listing`)
    assert!(unknown_at_the_new_run(&journal), "{:?}", events(&journal));
    let row = view
        .placements
        .values()
        .next()
        .unwrap_or_else(|| panic!("no placement row"));
    assert!(row.pending.is_some_and(|p| p.unknown_since == Some(T0)));
    assert!(
        !report
            .accepted
            .iter()
            .any(|a| matches!(a, PlacementAction::Issue { .. })),
        "{:?}",
        report.accepted
    );
    assert!(next.is_empty(), "{next:?}");
}

#[test]
fn should_send_a_held_pull_under_the_new_epoch_when_the_first_run_never_sent_it() {
    // given: the first run issued the pull and held it unsent when it died
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    first_run(&store, &journal).pull(false);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());

    // when: the restart recovers (its listing does not show the image), then the new run's
    // relay catches up
    let startup = restarted(&store, &journal, &index, &sessions);
    recover(
        &startup,
        &store,
        &sessions,
        &[],
        Some(store_listing(&[], &[])),
    );
    let recovered =
        block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"));
    let (_, next) = new_run_pass(&store, &journal, &index, &sessions);
    let sent =
        block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"));

    // then: it did nothing, so it stays in flight (never Unknown, never not applied) and is the
    // one pull sent, under the new epoch, whose send records that epoch
    let pending = recovered
        .pending
        .unwrap_or_else(|| panic!("no pending pull"));
    assert_eq!(pending.outcome, PendingOutcome::InFlight);
    assert!(!pending.sent);
    assert_eq!(issued(&journal), vec![PlacementDirective::PullImage]);
    assert_eq!(next.len(), 1, "{next:?}");
    assert_eq!(next[0].directive_id, pending.directive_id);
    assert_eq!(next[0].epoch, NEW_RUN);
    assert_eq!(sent.pending.and_then(|p| p.sent_epoch), Some(NEW_RUN));
}

#[test]
fn should_record_the_unknown_once_and_resolve_it_at_a_later_restart_when_the_first_restart_had_no_listing()
 {
    // given: the first run sent the pull and died; the second run (epoch 2) recovered twice from
    // inventories without a listing (a 1.4 data plane), then died too
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = first_run_store(&journal, &clock);
    let _world = world(&store);
    first_run(&store, &journal).pull(true);
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());
    let second = restarted(&store, &journal, &index, &sessions);
    recover_from(&second, &store, &sessions, 0x50, &[], None);
    recover_from(&second, &store, &sessions, 0x51, &[], None);
    let after_second =
        block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"));
    drop(second);

    // when: a third run (epoch 3) recovers from an inventory whose listing shows the image
    let (index, sessions) = (PlacementIndex::default(), HostSessions::new());
    let (third, epoch) = opened(&store, &journal, &index, &sessions, NEW_RUN.get());
    recover_from(
        &third,
        &store,
        &sessions,
        0x52,
        &[],
        Some(store_listing(&[ImageDigest::sample()], &[])),
    );
    let resolved =
        block_on(store.load::<ImagePlacement>(&instance())).unwrap_or_else(|e| panic!("{e}"));

    // then: the outcome was recorded unknown once, at the second run, kept through its second
    // pass and the third run's start (already unknown: nothing to record), and resolved pulled
    // by the third run's listing, with no pull issued again
    assert_eq!(epoch, Epoch::new(3));
    assert!(unknown_at_the_new_run(&journal), "{:?}", events(&journal));
    let unknowns = events(&journal)
        .iter()
        .filter(|e| matches!(e, PlacementEvent::PlacementOutcomeUnknown(_)))
        .count();
    assert_eq!(unknowns, 1, "{:?}", events(&journal));
    assert!(
        after_second
            .pending
            .is_some_and(|p| matches!(p.outcome, PendingOutcome::Unknown { .. }))
    );
    assert_eq!(resolved.pending, None);
    assert_eq!(resolved.phase, PlacementPhase::Pulled);
    assert_eq!(issued(&journal), vec![PlacementDirective::PullImage]);
    assert!(
        !events(&journal)
            .iter()
            .any(|e| matches!(e, PlacementEvent::PlacementDirectiveNotApplied(_)))
    );
}
