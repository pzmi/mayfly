//! The resource ledger's rules: what an applied effect records, what an inventory rebuilds
//! (I25), what a capacity report says (ADR 0024), and what it does not know (ADR 0052).

use std::collections::{BTreeMap, BTreeSet};

use mayfly_data_domain::{
    BaseUse, ForeignUse, Inventory, Ledger, MeasuredDisks, Receipt, Settles, Stimulus, VmUse,
    foreign_use,
};
use mayfly_domain::{DirectiveId, Epoch, ImageDigest, Millis};
use mayfly_protocol::{
    CapacityConstraint, DirectiveKind, GuestOs, InventoryGap, Mode, ObservationKind, RefusalReason,
    ResourceDimension, UnknownCapacity, UnknownCause, UnknownReason, VmObservation,
};

use super::support::{
    EPOCH, GIB, NOW, V1_0, V1_1, base, capacity, digest, directive, ledger, open, open_at,
    open_with, proof, receive_through, roomy, run_options, unlisted, vm,
};

/// A listed VM the provider does not describe.
fn listed(name: String, running: bool) -> VmObservation {
    VmObservation {
        name,
        instance_id: None,
        running,
        guest: None,
        memory_bytes: None,
        disk_bytes: None,
    }
}

/// A listed VM the provider describes completely.
fn described(name: String, running: bool, guest: GuestOs, memory_gib: u64) -> VmObservation {
    VmObservation {
        guest: Some(guest),
        memory_bytes: Some(memory_gib * GIB),
        disk_bytes: Some(80 * GIB),
        ..listed(name, running)
    }
}

/// A stopped VM the ledger knows completely.
fn known(guest: GuestOs) -> VmUse {
    VmUse {
        guest: Some(guest),
        running: false,
        memory_bytes: None,
        disk_bytes: Some(80 * GIB),
    }
}

fn start(n: u128) -> DirectiveKind {
    DirectiveKind::StartVm {
        vm_name: vm(n),
        run_options: run_options(),
    }
}

fn refused(reason: RefusalReason) -> ObservationKind {
    ObservationKind::DirectiveRefused { reason }
}

fn reply_kind(receipt: &Receipt) -> ObservationKind {
    match receipt {
        Receipt::Reply(reply) => reply.kind.clone(),
        other => panic!("expected a reply, got {other:?}"),
    }
}

/// Clones attempt 1's VM and leaves its outcome `Unknown`: a held reservation of one slot.
fn with_unknown_clone() -> mayfly_data_domain::DataPlane {
    let mut dp = open();
    let d = directive(
        1,
        EPOCH,
        DirectiveKind::CloneVm {
            base_name: base(),
            vm_name: vm(1),
        },
    );
    receive_through(&mut dp, &d);
    dp.finish(
        EPOCH,
        d.directive_id,
        Stimulus::Ambiguous(UnknownReason::Deadline),
    );
    dp
}

#[test]
fn should_release_nothing_when_an_inventory_is_incomplete() {
    // given
    let mut dp = with_unknown_clone();
    dp.ledger.commit(
        (EPOCH, DirectiveId::from_u128(2)),
        &DirectiveKind::CloneVm {
            base_name: base(),
            vm_name: vm(2),
        },
    );
    let before = dp.ledger.clone();

    // when
    dp.ledger.apply_inventory(&Inventory::Incomplete {
        reason: InventoryGap::Unparseable,
    });

    // then
    assert_eq!(
        dp.ledger, before,
        "an incomplete inventory is never read as absence (I25)"
    );
    assert_eq!(dp.ledger.used().vm_slots, 2);
}

#[test]
fn should_settle_held_vm_reservations_and_rebuild_vms_when_an_inventory_is_complete() {
    // given
    let mut dp = with_unknown_clone();
    let held = dp.ledger.reservations.len();

    // when
    dp.ledger.apply_inventory(&Inventory::Complete {
        vms: vec![
            listed(vm(1).to_string(), true),
            listed("someone-elses-vm".to_owned(), true),
            listed("mf-not-ours".to_owned(), false),
        ],
    });

    // then
    assert_eq!((held, dp.ledger.reservations.len()), (1, 0));
    assert_eq!(dp.ledger.vms.keys().collect::<Vec<_>>(), [&vm(1)]);
    let adopted = dp.ledger.vms[&vm(1)];
    assert_eq!(
        adopted,
        VmUse {
            guest: None,
            running: true,
            memory_bytes: None,
            disk_bytes: None,
        },
        "what the listing does not say is not known, never assumed (ADR 0052)"
    );
    dp.ledger.apply_inventory(&Inventory::Complete {
        vms: vec![listed(vm(1).to_string(), false)],
    });
    assert!(!dp.ledger.vms[&vm(1)].running);
    assert_eq!(
        dp.ledger.unknown().keys().collect::<Vec<_>>(),
        [&ResourceDimension::Disk],
        "stopped, it takes no memory or guest slot; its disk is still not known"
    );
}

#[test]
fn should_record_what_each_effect_did_when_it_is_applied() {
    // given
    let mut ledger = ledger(roomy());
    ledger.bases.insert(
        base(),
        BaseUse {
            guest: Some(GuestOs::Linux),
            disk_bytes: Some(60 * GIB),
        },
    );
    let key = |n: u128| (EPOCH, DirectiveId::from_u128(n));
    let kinds = [
        DirectiveKind::PullImage { digest: digest() },
        DirectiveKind::CloneVm {
            base_name: base(),
            vm_name: vm(1),
        },
        DirectiveKind::StartVm {
            vm_name: vm(1),
            run_options: run_options(),
        },
    ];

    // when
    for (n, kind) in (1..).zip(&kinds) {
        ledger.commit(key(n), kind);
    }
    let started = ledger.vms[&vm(1)];
    ledger.commit(
        key(4),
        &DirectiveKind::StopVm {
            grace: Millis::new(1),
            proof: proof(1),
        },
    );
    let stopped = ledger.vms[&vm(1)];
    let stopped_use = ledger.used();
    ledger.commit(key(5), &DirectiveKind::EvictImage { base_name: base() });
    ledger.commit(key(6), &DirectiveKind::DeleteVm { proof: proof(1) });

    // then
    assert_eq!(ledger.images.get(&digest()), Some(&Some(50 * GIB)));
    assert!(started.running && started.guest == Some(GuestOs::Linux));
    assert_eq!(started.memory_bytes, Some(8 * GIB));
    assert!(!stopped.running);
    assert_eq!(
        stopped_use,
        capacity(1, 0, 0, 190),
        "a stopped VM keeps its slot and disk and frees its memory"
    );
    assert!(ledger.bases.is_empty() && ledger.vms.is_empty());
    assert_eq!(ledger.used(), capacity(0, 0, 0, 50));
}

#[test]
fn should_refuse_capacity_unknown_when_a_start_targets_a_vm_of_unknown_guest() {
    // given: vm(1) cloned from a base whose guest the image store has not named yet, vm(3) not
    // known to the ledger at all, vm(2) a known Linux clone
    let mut ledger = ledger(roomy());
    ledger.bases.insert(
        base(),
        BaseUse {
            guest: None,
            disk_bytes: Some(60 * GIB),
        },
    );
    ledger.commit(
        (EPOCH, DirectiveId::from_u128(1)),
        &DirectiveKind::CloneVm {
            base_name: base(),
            vm_name: vm(1),
        },
    );
    ledger.vms.insert(vm(2), known(GuestOs::Linux));
    let mut dp = open_at(V1_1, Mode::Normal, ledger);

    // when
    let demands = [1, 3, 2].map(|n| dp.ledger.demand(&start(n)));
    let of_unknown_guest = receive_through(&mut dp, &directive(1, EPOCH, start(1)));
    let of_unknown_vm = receive_through(&mut dp, &directive(3, EPOCH, start(3)));
    let of_linux = receive_through(&mut dp, &directive(2, EPOCH, start(2)));

    // then
    assert_eq!(dp.ledger.vms[&vm(1)].guest, None, "never assumed macOS");
    assert_eq!(
        demands,
        [
            Err(ResourceDimension::MacosGuests),
            Err(ResourceDimension::MacosGuests),
            Ok(capacity(0, 0, 8, 0)),
        ]
    );
    let unknown = refused(RefusalReason::CapacityUnknown {
        dimension: ResourceDimension::MacosGuests,
    });
    assert_eq!(reply_kind(&of_unknown_guest), unknown);
    assert_eq!(reply_kind(&of_unknown_vm), unknown);
    assert_eq!(of_linux, Receipt::Execute, "a known guest starts");
}

#[test]
fn should_refuse_capacity_unknown_and_never_undercount_when_a_running_vm_has_unknown_memory() {
    // given: room for one more 8 GiB VM by what is known; vm(9) runs, adopted, its memory not
    // described; vm(2) is a known stopped Linux clone
    let mut probe = roomy();
    probe.totals = capacity(4, 2, 12, 1000);
    let mut ledger = ledger(probe);
    ledger.vms.insert(vm(2), known(GuestOs::Linux));
    ledger.apply_inventory(&Inventory::Complete {
        vms: vec![
            VmObservation {
                memory_bytes: None,
                ..described(vm(9).to_string(), true, GuestOs::Linux, 0)
            },
            listed(vm(2).to_string(), false),
        ],
    });
    let mut dp = open_at(V1_1, Mode::Normal, ledger);
    let clone = DirectiveKind::CloneVm {
        base_name: base(),
        vm_name: vm(3),
    };

    // when
    let used = dp.ledger.used();
    let report = dp.ledger.report();
    let started = receive_through(&mut dp, &directive(1, EPOCH, start(2)));
    let cloned = receive_through(&mut dp, &directive(2, EPOCH, clone));

    // then
    assert_eq!(
        used.resources.memory_bytes, 0,
        "only what is known is summed: a lower bound"
    );
    assert_eq!(
        report.free.resources.memory_bytes, 0,
        "never reported free: the lower bound would undercount"
    );
    assert_eq!(
        reply_kind(&started),
        refused(RefusalReason::CapacityUnknown {
            dimension: ResourceDimension::Memory,
        })
    );
    assert_eq!(
        cloned,
        Receipt::Execute,
        "a clone needs no memory: it is not held back by it"
    );
}

#[test]
fn should_return_capacity_when_a_complete_listing_describes_every_vm() {
    // given: vm(9) runs, adopted after a restart, nothing described
    let mut ledger = ledger(roomy());
    ledger.apply_inventory(&Inventory::Complete {
        vms: vec![listed(vm(9).to_string(), true)],
    });
    let before = ledger.unknown();

    // when
    ledger.apply_inventory(&Inventory::Incomplete {
        reason: InventoryGap::Deadline,
    });
    let after_incomplete = ledger.unknown();
    ledger.apply_inventory(&Inventory::Complete {
        vms: vec![described(vm(9).to_string(), true, GuestOs::Macos, 16)],
    });

    // then
    let cause = UnknownCause::VmFactUnknown {
        vm_name: vm(9).to_string(),
    };
    assert_eq!(
        before,
        BTreeMap::from([
            (
                ResourceDimension::MacosGuests,
                BTreeSet::from([cause.clone()])
            ),
            (ResourceDimension::Memory, BTreeSet::from([cause.clone()])),
            (ResourceDimension::Disk, BTreeSet::from([cause])),
        ])
    );
    assert_eq!(
        after_incomplete, before,
        "an incomplete listing describes nothing"
    );
    assert!(ledger.unknown().is_empty());
    assert_eq!(ledger.used(), capacity(1, 1, 16, 80));
    assert_eq!(
        ledger.admits(&start(1)),
        Err(RefusalReason::CapacityUnknown {
            dimension: ResourceDimension::MacosGuests,
        }),
        "a VM the ledger does not know has no guest to count"
    );
    ledger.vms.insert(vm(1), known(GuestOs::Macos));
    assert_eq!(ledger.admits(&start(1)), Ok(capacity(0, 1, 8, 0)));
}

#[test]
fn should_refuse_capacity_unknown_for_every_fit_when_nothing_has_been_listed_since_the_start() {
    // given
    let mut ledger = unlisted(roomy());
    let kinds: Vec<DirectiveKind> = super::support::every_kind()
        .into_iter()
        .filter(DirectiveKind::needs_resource_fit)
        .collect();

    // when
    let before: Vec<_> = kinds.iter().map(|k| ledger.admits(k)).collect();
    ledger.apply_inventory(&Inventory::Complete { vms: Vec::new() });
    let without_images: Vec<_> = kinds.iter().map(|k| ledger.admits(k)).collect();
    ledger.apply_images(
        &BTreeSet::new(),
        &BTreeMap::new(),
        &MeasuredDisks::default(),
    );

    // then
    let unknown = |dimension| Err(RefusalReason::CapacityUnknown { dimension });
    assert_eq!(
        before,
        [
            unknown(ResourceDimension::Disk),
            unknown(ResourceDimension::Disk),
            unknown(ResourceDimension::VmSlots),
            unknown(ResourceDimension::MacosGuests),
        ],
        "our VMs are not known before the first complete inventory"
    );
    assert_eq!(
        without_images[..3],
        [
            unknown(ResourceDimension::Disk),
            unknown(ResourceDimension::Disk),
            unknown(ResourceDimension::Disk),
        ],
        "images and bases are not known before the first image listing"
    );
    assert!(ledger.unknown().is_empty());
}

#[test]
fn should_report_unknown_dimensions_with_free_zero_and_the_vms_to_describe_when_facts_are_missing()
{
    // given
    let mut probe = roomy();
    probe.foreign_unsized = BTreeSet::from([ResourceDimension::Memory]);
    let mut ledger = ledger(probe);
    ledger.apply_inventory(&Inventory::Complete {
        vms: vec![
            listed("mf-not-ours".to_owned(), false),
            described(vm(1).to_string(), true, GuestOs::Linux, 8),
        ],
    });

    // when
    let report = ledger.report();

    // then
    assert_eq!(
        report.unknown,
        vec![
            UnknownCapacity {
                dimension: ResourceDimension::Memory,
                causes: BTreeSet::from([UnknownCause::ForeignVmUnsized]),
            },
            UnknownCapacity {
                dimension: ResourceDimension::Disk,
                causes: BTreeSet::from([UnknownCause::VmFactUnknown {
                    vm_name: "mf-not-ours".to_owned(),
                }]),
            },
        ]
    );
    assert_eq!(
        report.free,
        capacity(2, 2, 0, 0),
        "nothing free where it is not known"
    );
    assert_eq!(report.used, capacity(2, 0, 8, 80), "the known part only");
}

#[test]
fn should_settle_held_image_reservations_when_the_image_store_is_listed() {
    // given
    let mut ledger = ledger(roomy());
    let key = (Epoch::new(5), DirectiveId::from_u128(1));
    ledger
        .reserve(key, &DirectiveKind::PullImage { digest: digest() })
        .expect("room for an image");
    ledger.hold_all();
    ledger.hold((EPOCH, DirectiveId::from_u128(99)));

    // when
    ledger.apply_images(
        &BTreeSet::from([digest()]),
        &BTreeMap::from([(base(), GuestOs::Linux)]),
        &MeasuredDisks::default(),
    );

    // then
    assert!(ledger.reservations.is_empty());
    assert_eq!(ledger.used(), capacity(0, 0, 0, 110));
    assert_eq!(ledger.bases[&base()].guest, Some(GuestOs::Linux));
    assert_eq!(
        ledger
            .reservations
            .values()
            .filter(|r| r.settles == Settles::Images)
            .count(),
        0
    );
}

#[test]
fn should_report_totals_used_free_and_foreign_when_capacity_is_reported() {
    // given
    let mut probe = roomy();
    probe.reserve = capacity(0, 0, 4, 0);
    probe.foreign = capacity(1, 1, 8, 100);
    probe.disk_low_water = true;
    let mut ledger: Ledger = ledger(probe);
    ledger.vms.insert(vm(1), known(GuestOs::Macos));
    ledger.commit(
        (EPOCH, DirectiveId::from_u128(1)),
        &DirectiveKind::StartVm {
            vm_name: vm(1),
            run_options: run_options(),
        },
    );

    // when
    let first = ledger.report();
    let second = ledger.report();

    // then
    assert_eq!((first.report_id, second.report_id), (1, 2));
    assert_eq!(first.totals, capacity(4, 2, 60, 1000));
    assert_eq!(first.used, capacity(2, 2, 16, 180));
    assert_eq!(first.free, capacity(2, 0, 44, 820));
    assert_eq!(first.foreign, capacity(1, 1, 8, 100));
    assert_eq!(
        first.reasons,
        BTreeSet::from([
            CapacityConstraint::DiskLowWater,
            CapacityConstraint::ForeignGuests,
            CapacityConstraint::OperatorReserve,
            CapacityConstraint::HypervisorLimit,
        ])
    );
    assert!(first.unknown.is_empty());
}

#[test]
fn should_count_a_start_at_the_configured_sizing_when_its_run_options_ask_for_less() {
    // given: room for exactly one VM at the configured 8 GiB, and a request for none
    let mut probe = roomy();
    probe.totals = capacity(4, 2, 12, 1000);
    let mut ledger = ledger(probe);
    ledger.vms.insert(vm(1), known(GuestOs::Macos));
    ledger.vms.insert(vm(2), known(GuestOs::Linux));
    let mut dp = super::support::open_with(mayfly_protocol::Mode::Normal, ledger);
    let start = |n: u128, id: u128| {
        directive(
            id,
            EPOCH,
            DirectiveKind::StartVm {
                vm_name: vm(n),
                run_options: mayfly_protocol::RunOptions {
                    resources: mayfly_domain::Resources::new(0, 1),
                },
            },
        )
    };
    let tiny = |n: u128, id: u128| {
        let mut d = start(n, id);
        if let DirectiveKind::StartVm { run_options, .. } = &mut d.kind {
            run_options.resources = mayfly_domain::Resources::new(1, 1);
        }
        d
    };
    let (first, second) = (start(1, 1), tiny(2, 2));

    // when
    let demand = dp.ledger.demand(&first.kind);
    let admitted = receive_through(&mut dp, &first);
    dp.finish(
        EPOCH,
        first.directive_id,
        Stimulus::Applied(mayfly_protocol::ObservationKind::VmBooted),
    );
    let recorded = dp.ledger.vms[&vm(1)];
    let over = receive_through(&mut dp, &second);

    // then
    assert_eq!(
        demand,
        Ok(capacity(0, 1, 8, 0)),
        "the data plane's own sizing"
    );
    assert_eq!(admitted, mayfly_data_domain::Receipt::Execute);
    assert_eq!(
        (recorded.memory_bytes, recorded.disk_bytes),
        (Some(8 * GIB), Some(80 * GIB)),
        "recorded at the sizing, never at what the control plane sent"
    );
    match over {
        mayfly_data_domain::Receipt::Reply(reply) => assert_eq!(
            reply.kind,
            mayfly_protocol::ObservationKind::DirectiveRefused {
                reason: mayfly_protocol::RefusalReason::InsufficientResources {
                    dimension: mayfly_protocol::ResourceDimension::Memory,
                },
            },
            "a one-byte request cannot over-commit memory"
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn should_count_a_start_at_its_run_options_when_they_ask_for_more_than_the_sizing() {
    // given
    let mut ledger = ledger(roomy());
    ledger.vms.insert(vm(1), known(GuestOs::Macos));
    let start = DirectiveKind::StartVm {
        vm_name: vm(1),
        run_options: mayfly_protocol::RunOptions {
            resources: mayfly_domain::Resources::new(16 * GIB, 120 * GIB),
        },
    };

    // when
    let demand = ledger.demand(&start);

    // then
    assert_eq!(
        demand,
        Ok(capacity(0, 1, 16, 40)),
        "the clone's 80 GiB grows to 120"
    );
}

#[test]
fn should_count_a_malformed_mf_vm_when_a_complete_inventory_lists_it() {
    // given
    let mut ledger = ledger(roomy());

    // when
    ledger.apply_inventory(&Inventory::Complete {
        vms: vec![
            described("mf-not-ours".to_owned(), true, GuestOs::Macos, 8),
            described("mf-also-not-ours".to_owned(), false, GuestOs::Linux, 8),
            listed("someone-elses-vm".to_owned(), true),
        ],
    });
    let used = ledger.used();
    let report = ledger.report();
    ledger.apply_inventory(&Inventory::Incomplete {
        reason: InventoryGap::Unparseable,
    });
    let kept = ledger.used();
    ledger.apply_inventory(&Inventory::Complete { vms: Vec::new() });

    // then
    assert!(ledger.vms.is_empty(), "never ours");
    assert_eq!(
        used,
        capacity(2, 1, 8, 160),
        "two slots, one running macOS guest at its listed memory, two clones' disk"
    );
    assert!(report.unknown.is_empty(), "the listing described both");
    assert_eq!(report.foreign, capacity(2, 1, 8, 160));
    assert!(report.reasons.contains(&CapacityConstraint::ForeignGuests));
    assert_eq!(kept, used, "an incomplete inventory releases nothing (I25)");
    assert_eq!(
        ledger.used(),
        capacity(0, 0, 0, 0),
        "gone once a complete listing omits them"
    );
}

#[test]
fn should_count_only_foreign_vms_and_name_the_unsized_dimensions_when_a_listing_mixes_them() {
    // given: one of ours, a malformed `mf-` VM, a base, a described running foreign macOS VM,
    // and a stopped foreign VM whose disk is not described
    let listing = vec![
        described(vm(1).to_string(), true, GuestOs::Macos, 8),
        described("mf-not-a-name".to_owned(), true, GuestOs::Macos, 8),
        described("mfb-macos-15".to_owned(), true, GuestOs::Macos, 8),
        described("ci-runner".to_owned(), true, GuestOs::Macos, 4),
        listed("old-linux".to_owned(), false),
    ];

    // when
    let foreign = foreign_use(&listing);

    // then: only the two foreign VMs are sized, the base and the `mf-` VMs never (no double
    // count); but every running VM not of our shape is a running guest to the hypervisor
    assert_eq!(
        foreign,
        ForeignUse {
            used: capacity(2, 1, 4, 80),
            unsized_in: BTreeSet::from([ResourceDimension::Disk]),
            running: 3,
        }
    );
}

#[test]
fn should_count_a_listed_base_vm_when_the_image_store_does_not_list_it() {
    // given: the image store lists no base, the inventory lists a described base VM and one
    // it does not describe
    let mut ledger = ledger(roomy());

    // when
    ledger.apply_inventory(&Inventory::Complete {
        vms: vec![
            described("mfb-stray".to_owned(), false, GuestOs::Macos, 8),
            listed("mfb-undescribed".to_owned(), false),
        ],
    });
    let used = ledger.used();
    let report = ledger.report();
    ledger.apply_images(
        &BTreeSet::new(),
        &BTreeMap::from([
            (base_named("mfb-stray"), GuestOs::Macos),
            (base_named("mfb-undescribed"), GuestOs::Macos),
        ]),
        &MeasuredDisks::default(),
    );
    let stored = ledger.used();
    let stored_unknown = ledger.unknown();

    // then: counted by the inventory in full until the image store lists them, never left
    // uncounted (ADR 0052)
    assert_eq!(
        used,
        capacity(2, 0, 0, 80),
        "two slots and the described disk"
    );
    assert_eq!(
        report.foreign,
        capacity(2, 0, 0, 80),
        "not ours to run a job in"
    );
    assert_eq!(
        report.unknown,
        vec![UnknownCapacity {
            dimension: ResourceDimension::Disk,
            causes: BTreeSet::from([UnknownCause::VmFactUnknown {
                vm_name: "mfb-undescribed".to_owned(),
            }]),
        }]
    );
    assert_eq!(
        stored,
        capacity(0, 0, 0, 120),
        "then each base's disk by the image store, once"
    );
    assert!(stored_unknown.is_empty(), "the image store sizes both");
}

#[test]
fn should_count_a_running_base_vm_s_memory_and_guest_when_the_image_store_lists_it() {
    // given: a base the image store lists, which the inventory shows running
    let mut ledger = ledger(roomy());
    ledger.apply_images(
        &BTreeSet::new(),
        &BTreeMap::from([(base(), GuestOs::Macos)]),
        &MeasuredDisks::default(),
    );

    // when
    ledger.apply_inventory(&Inventory::Complete {
        vms: vec![described(base().to_string(), true, GuestOs::Macos, 8)],
    });

    // then: its disk once (the image store's), and what it takes while it runs
    assert_eq!(ledger.used(), capacity(0, 1, 8, 60));
    assert!(ledger.unknown().is_empty());
}

fn base_named(name: &str) -> mayfly_protocol::BaseName {
    mayfly_protocol::BaseName::new(name).expect("a valid base name")
}

/// A ledger over a roomy host with no disk ceiling configured: every one is measured.
fn measured_ledger() -> Ledger {
    let mut ledger = ledger(roomy());
    ledger.sizing.image_disk_bytes = None;
    ledger.sizing.base_disk_bytes = None;
    ledger.sizing.clone_disk_bytes = None;
    ledger
}

#[test]
fn should_refuse_capacity_unknown_when_a_pull_needs_a_disk_not_measured_yet() {
    // given: no ceiling configured and the image's manifest not measured
    let ledger = measured_ledger();
    let pull = DirectiveKind::PullImage { digest: digest() };

    // when
    let admitted = ledger.admits(&pull);

    // then: unknown, never a guess (ADR 0052); the executor is told to measure it first
    assert_eq!(
        admitted,
        Err(RefusalReason::CapacityUnknown {
            dimension: ResourceDimension::Disk
        })
    );
    assert_eq!(ledger.unmeasured(&pull), Some(&digest()));
}

#[test]
fn should_size_each_creation_by_its_manifest_when_no_ceiling_is_configured() {
    // given: the image's manifest measured at 30 GiB before its pull
    let mut ledger = measured_ledger();
    let pull = DirectiveKind::PullImage { digest: digest() };
    ledger.learn_image(&digest(), 30 * GIB);
    let materialise = DirectiveKind::MaterialiseImage {
        digest: digest(),
        base_name: base(),
        runner_version: "2.330.0".to_owned(),
    };
    let clone = DirectiveKind::CloneVm {
        base_name: base(),
        vm_name: vm(1),
    };
    let key = |n: u128| (EPOCH, DirectiveId::from_u128(n));

    // when
    let pulled = ledger.admits(&pull);
    ledger.commit(key(1), &pull);
    let made = ledger.admits(&materialise);
    ledger.commit(key(2), &materialise);
    let cloned = ledger.admits(&clone);
    ledger.commit(key(3), &clone);

    // then: the image, its base and the clone each at the manifest's disk
    assert_eq!(ledger.unmeasured(&pull), None);
    assert_eq!(pulled, Ok(capacity(0, 0, 0, 30)));
    assert_eq!(made, Ok(capacity(0, 0, 0, 30)));
    assert_eq!(cloned, Ok(capacity(1, 0, 0, 30)));
    assert_eq!(ledger.used(), capacity(1, 0, 0, 90));
}

#[test]
fn should_size_by_the_configured_ceiling_when_one_is_configured() {
    // given: ceilings configured (50, 60, 80 GiB) and a manifest measured at 30 GiB
    let mut ledger = ledger(roomy());
    ledger.learn_image(&digest(), 30 * GIB);
    let pull = DirectiveKind::PullImage { digest: digest() };

    // when
    let pulled = ledger.admits(&pull);

    // then: the configured value overrides the measured one
    assert_eq!(pulled, Ok(capacity(0, 0, 0, 50)));
    assert_eq!(ledger.unmeasured(&pull), None);
}

#[test]
fn should_count_listed_images_and_bases_at_their_measured_disks_when_no_ceiling_is_configured() {
    // given: a restart: the store lists an image and a base with their manifests' disks, and
    // a second image it could not measure
    let mut ledger = measured_ledger();
    let other = ImageDigest::new(&format!("sha256:{}", "b".repeat(64))).expect("a digest");

    // when
    ledger.apply_images(
        &BTreeSet::from([digest()]),
        &BTreeMap::from([(base(), GuestOs::Linux)]),
        &MeasuredDisks {
            images: BTreeMap::from([(digest(), 30 * GIB)]),
            bases: BTreeMap::from([(base(), 30 * GIB)]),
            base_images: BTreeMap::from([(base(), digest())]),
        },
    );
    let measured_use = ledger.used();
    let clone = ledger.admits(&DirectiveKind::CloneVm {
        base_name: base(),
        vm_name: vm(1),
    });
    let known = ledger.unknown();
    ledger.apply_images(
        &BTreeSet::from([digest(), other]),
        &BTreeMap::from([(base(), GuestOs::Linux)]),
        &MeasuredDisks::default(),
    );

    // then: measured sizes are kept across listings; an unmeasured image makes disk unknown
    assert_eq!(measured_use, capacity(0, 0, 0, 60));
    assert_eq!(clone, Ok(capacity(1, 0, 0, 30)));
    assert!(known.is_empty(), "{known:?}");
    assert_eq!(
        ledger.unknown().get(&ResourceDimension::Disk),
        Some(&BTreeSet::from([UnknownCause::ImagesNotRead]))
    );
}

#[test]
fn should_size_a_base_by_its_image_when_its_own_size_did_not_read() {
    // given: the store lists the image and its base, neither with a size (the kept manifest
    // no longer reads), but names the base's image
    let mut ledger = measured_ledger();
    let listed = |disks: MeasuredDisks| (BTreeSet::from([digest()]), disks);
    let (images, unsized_disks) = listed(MeasuredDisks {
        base_images: BTreeMap::from([(base(), digest())]),
        ..MeasuredDisks::default()
    });
    let bases = BTreeMap::from([(base(), GuestOs::Linux)]);
    ledger.apply_images(&images, &bases, &unsized_disks);
    let unknown_before = ledger.unmeasured_listed();
    let clone = DirectiveKind::CloneVm {
        base_name: base(),
        vm_name: vm(1),
    };
    let refused = ledger.admits(&clone);

    // when: the next pass measured the image again
    ledger.apply_images(
        &images,
        &bases,
        &MeasuredDisks {
            images: BTreeMap::from([(digest(), 30 * GIB)]),
            base_images: BTreeMap::from([(base(), digest())]),
            ..MeasuredDisks::default()
        },
    );

    // then: unknown until then (never zero), then both sized by the image
    assert_eq!(unknown_before, BTreeSet::from([digest()]));
    assert_eq!(
        refused,
        Err(RefusalReason::CapacityUnknown {
            dimension: ResourceDimension::Disk
        })
    );
    assert!(ledger.unmeasured_listed().is_empty());
    assert_eq!(ledger.used(), capacity(0, 0, 0, 60));
    assert_eq!(ledger.admits(&clone), Ok(capacity(1, 0, 0, 30)));
}

#[test]
fn should_measure_only_a_fresh_admissible_pull_when_its_disk_is_unknown() {
    // given: no ceiling configured, a session open at EPOCH
    let pull = |id: u128| directive(id, EPOCH, DirectiveKind::PullImage { digest: digest() });
    let mut dp = open_with(Mode::Normal, measured_ledger());
    let stale = directive(
        2,
        Epoch::new(4),
        DirectiveKind::PullImage { digest: digest() },
    );
    let mut expired = pull(3);
    expired.deadline = mayfly_domain::Deadline::at(Millis::new(1));
    let safe = open_with(Mode::Safe, measured_ledger());
    let configured = open_with(Mode::Normal, ledger(roomy()));

    // when
    let fresh = dp.worth_measuring(V1_0, &pull(1), NOW);
    let old = dp.worth_measuring(V1_0, &stale, NOW);
    let late = dp.worth_measuring(V1_0, &expired, NOW);
    let held = safe.worth_measuring(V1_0, &pull(1), NOW);
    let sized = configured.worth_measuring(V1_0, &pull(1), NOW);
    let _ = dp.receive(V1_0, &pull(1), NOW);
    let repeat = dp.worth_measuring(V1_0, &pull(1), NOW);

    // then: only the fresh, admissible pull of an unmeasured image is worth a fetch
    assert!(fresh);
    assert!(!old, "a stale epoch");
    assert!(!late, "past its deadline");
    assert!(!held, "held in safe mode");
    assert!(!sized, "a configured ceiling");
    assert!(!repeat, "a duplicate already in the table");
}

#[test]
fn should_admit_the_start_of_a_clone_when_its_base_was_just_materialised() {
    // given: an image pulled and its base materialised; the image store's listing right after
    // names the base's guest (CP-10), in one ledger and not in the other (the behaviour before)
    let key = |n: u128| (EPOCH, DirectiveId::from_u128(n));
    let mut before = ledger(roomy());
    before.commit(key(1), &DirectiveKind::PullImage { digest: digest() });
    before.commit(
        key(2),
        &DirectiveKind::MaterialiseImage {
            digest: digest(),
            base_name: base(),
            runner_version: "2.330.0".to_owned(),
        },
    );
    let mut told = before.clone();
    told.learn_base_guest(&base(), GuestOs::Linux);
    let other = base_named("mfb-bbbbbbbbbbbb-r2-330-0");
    told.learn_base_guest(&other, GuestOs::Macos);
    told.learn_base_guest(&base(), GuestOs::Macos);
    let clone = DirectiveKind::CloneVm {
        base_name: base(),
        vm_name: vm(1),
    };

    // when: the clone is made at once, before any later listing, and then started
    before.commit(key(3), &clone);
    told.commit(key(3), &clone);
    let without = before.admits(&start(1));
    let with = told.admits(&start(1));

    // then: the clone inherits the guest and its start is admitted; without it the start is
    // refused capacity_unknown{macos_guests}; a base the ledger does not hold is not added, and
    // a guest already known is kept
    assert_eq!(told.vms[&vm(1)].guest, Some(GuestOs::Linux));
    assert!(with.is_ok(), "{with:?}");
    assert_eq!(
        without,
        Err(RefusalReason::CapacityUnknown {
            dimension: ResourceDimension::MacosGuests
        })
    );
    assert!(!told.bases.contains_key(&other));
    assert_eq!(told.bases[&base()].guest, Some(GuestOs::Linux));
}

#[test]
fn should_give_a_clone_its_bases_guest_when_the_base_is_known_from_the_image_listing_only() {
    // given: a restart: the base is known from the image store's listing alone, which names
    // its guest
    let mut ledger = ledger(roomy());
    ledger.apply_images(
        &BTreeSet::from([digest()]),
        &BTreeMap::from([(base(), GuestOs::Linux)]),
        &MeasuredDisks::default(),
    );

    // when
    ledger.commit(
        (EPOCH, DirectiveId::from_u128(3)),
        &DirectiveKind::CloneVm {
            base_name: base(),
            vm_name: vm(1),
        },
    );
    let started = ledger.admits(&start(1));

    // then
    assert_eq!(ledger.vms[&vm(1)].guest, Some(GuestOs::Linux));
    assert!(started.is_ok(), "{started:?}");
}

/// A host with a macOS VM running (attempt 1), one stopped (attempt 2) and a stopped Linux VM
/// (attempt 3), whose hypervisor refused a macOS guest although the totals leave one free.
fn refused_by_the_hypervisor(lapses: Millis) -> Ledger {
    let mut ledger = ledger(roomy());
    ledger.vms.insert(vm(1), known(GuestOs::Macos));
    ledger.vms.insert(vm(2), known(GuestOs::Macos));
    ledger.vms.insert(vm(3), known(GuestOs::Linux));
    ledger.commit((EPOCH, DirectiveId::from_u128(1)), &start(1));
    ledger.remember_hypervisor_refusal(lapses);
    ledger
}

const NO_MACOS_GUEST: RefusalReason = RefusalReason::InsufficientResources {
    dimension: ResourceDimension::MacosGuests,
};

#[test]
fn should_admit_no_macos_guest_until_one_ends_when_the_hypervisor_refused_one() {
    // given
    let mut ledger = refused_by_the_hypervisor(Millis::new(1_000));

    // when: time passes, then the running macOS guest is stopped
    ledger.recheck_hypervisor(Millis::new(999));
    let standing = (ledger.admits(&start(2)), ledger.admits(&start(3)).is_ok());
    let reported = ledger.report();
    ledger.commit(
        (EPOCH, DirectiveId::from_u128(2)),
        &DirectiveKind::StopVm {
            grace: Millis::new(1),
            proof: super::support::proof(1),
        },
    );
    ledger.recheck_hypervisor(Millis::new(999));

    // then: a Linux VM starts all along
    assert_eq!(standing, (Err(NO_MACOS_GUEST), true));
    assert!(reported.used.macos_guests < reported.totals.macos_guests);
    assert!(
        reported
            .reasons
            .contains(&CapacityConstraint::HypervisorLimit)
    );
    assert!(ledger.admits(&start(2)).is_ok());
    assert!(
        !ledger
            .report()
            .reasons
            .contains(&CapacityConstraint::HypervisorLimit)
    );
}

#[test]
fn should_admit_a_macos_guest_again_when_one_that_started_after_the_refusal_ends() {
    // given: a foreign macOS guest seen only after the refusal
    let mut ledger = refused_by_the_hypervisor(Millis::new(1_000));
    ledger.probe.foreign.macos_guests = 1;
    ledger.probe.totals.macos_guests = 4;
    ledger.recheck_hypervisor(Millis::new(1));
    let standing = ledger.admits(&start(2));

    // when
    ledger.probe.foreign.macos_guests = 0;
    ledger.recheck_hypervisor(Millis::new(2));

    // then
    assert_eq!(standing, Err(NO_MACOS_GUEST));
    assert!(ledger.admits(&start(2)).is_ok());
}

#[test]
fn should_keep_the_refusal_when_only_a_reservation_of_a_macos_guest_ends() {
    // given: another start set aside when the hypervisor refused
    let mut ledger = ledger(roomy());
    ledger.vms.insert(vm(1), known(GuestOs::Macos));
    ledger.vms.insert(vm(2), known(GuestOs::Macos));
    let key = (EPOCH, DirectiveId::from_u128(1));
    assert_eq!(ledger.reserve(key, &start(1)), Ok(()));
    ledger.remember_hypervisor_refusal(Millis::new(1_000));

    // when: that start fails too
    ledger.release(key);
    ledger.recheck_hypervisor(Millis::new(1));

    // then
    assert_eq!(ledger.admits(&start(2)), Err(NO_MACOS_GUEST));
}

#[test]
fn should_admit_a_macos_guest_again_when_the_hypervisors_refusal_lapsed() {
    // given
    let mut ledger = refused_by_the_hypervisor(Millis::new(1_000));

    // when
    ledger.recheck_hypervisor(Millis::new(1_000));

    // then
    assert!(ledger.admits(&start(2)).is_ok());
}
