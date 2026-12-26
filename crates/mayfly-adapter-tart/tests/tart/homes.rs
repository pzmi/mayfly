//! The composite over two homes (`mayfly_adapter_tart::homes`): the current one and one an edit
//! of `tart_home` left behind, each a `TART_HOME` of its own `mayfly-fake-tart`, under one shim
//! directory.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use mayfly_adapter_tart::{
    FloorFile, GivenUpFolder, GuestConfig, HOME_ID_FILE, Home, Homes, HomesGuest, HomesProvider,
    HomesReport, LeftAlone, TartGuestTransport, TartProvider, Unread,
};
use mayfly_data::LeftVm;
use mayfly_data::{
    Ambiguity, BaseName, Diagnostics, DiagnosticsLoss, FloorStore as _, GuestTransport, Inventory,
    InventoryGap, LaunchSecrets, Nonce, Reobserved, RunOptions, SecretHandle, VmError, VmProvider,
};
use mayfly_domain::{Epoch, Millis, OwnedVmName, ProviderInstanceId, Resources, Sample as _};
use mayfly_testkit_data::guest_contract::check_guest_transport_contract;
use mayfly_testkit_data::provider_contract::{
    ListingFault, Lost, ProviderWorld, START_MEMORY, base, check_vm_provider_contract, proof, vm,
};
use mayfly_testkit_data::{MemorySecrets, Op};

use crate::guest::guests_in_an_older_home;
use crate::support::{Fake, FakeTartWorld, config, hurried};

const CURRENT: &str = "0000000000000000000000000000000c";
const OLDER: &str = "0000000000000000000000000000000d";

/// `fake`'s home with the shims in `shims`, its id file holding `id`.
fn home(fake: &Fake, shims: &Fake, id: &str) -> Home {
    std::fs::write(fake.home().join(HOME_ID_FILE), format!("{id}\n")).expect("the id file");
    Home {
        id: Some(id.to_owned()),
        provider: TartProvider::new(config(&fake.home(), &shims.shims()), fake.records()),
    }
}

/// [`home`] of `fake`'s own shims, for a test that makes one of its calls hang.
fn hurried_home(fake: &Fake, id: &str) -> Home {
    Home {
        provider: TartProvider::new(hurried(fake.config()), fake.records()),
        ..home(fake, fake, id)
    }
}

/// Two homes, each with the base.
struct Two {
    current: Fake,
    older: Fake,
}

impl Two {
    fn new() -> Self {
        let two = Self {
            current: Fake::new(),
            older: Fake::new(),
        };
        two.current.seed_base(base().as_str());
        two.older.seed_base(base().as_str());
        two
    }

    fn homes(&self) -> Arc<Homes> {
        let current = home(&self.current, &self.current, CURRENT);
        let older = home(&self.older, &self.current, OLDER);
        Arc::new(Homes::new(current, vec![older]))
    }

    fn provider(&self) -> HomesProvider {
        HomesProvider::new(self.homes())
    }

    fn guest(&self, secrets: &MemorySecrets) -> HomesGuest<MemorySecrets> {
        self.guest_over(&self.homes(), secrets)
    }

    fn guest_over(&self, homes: &Arc<Homes>, secrets: &MemorySecrets) -> HomesGuest<MemorySecrets> {
        let diagnostics = self.current.dir.path().join("diagnostics");
        homes.guest(|tart| {
            TartGuestTransport::new(
                tart,
                GuestConfig {
                    deadlines: crate::guest::guest_deadlines(),
                    claims_limit: 4096,
                    diagnostics_limit: 4096,
                    diagnostics_dir: diagnostics.clone(),
                },
                secrets.clone(),
            )
        })
    }
}

/// `two`'s older folder given up with VM `n`: the homes over the current one alone.
fn older_given_up(two: &Two, n: u32) -> Arc<Homes> {
    let current = home(&two.current, &two.current, CURRENT);
    home(&two.older, &two.current, OLDER);
    Arc::new(Homes::new(current, Vec::new()).giving_up(vec![given_up(&two.older, n)]))
}

fn given_up(fake: &Fake, n: u32) -> GivenUpFolder {
    GivenUpFolder {
        id: OLDER.to_owned(),
        path: fake.home(),
        names: BTreeSet::from([name(n)]),
        since_ms: Some(7),
    }
}

/// The given-up folder set back as the current home.
fn set_back(two: &Two, n: u32) -> Arc<Homes> {
    let older = home(&two.older, &two.older, OLDER);
    Arc::new(Homes::new(older, Vec::new()).giving_up(vec![given_up(&two.older, n)]))
}

/// VM `n` in `fake`'s home, stopped, as its own provider clones it; its instance id.
fn cloned_in(fake: &Fake, n: u32) -> ProviderInstanceId {
    runtime()
        .block_on(fake.provider().clone_vm(&base(), &vm(n)))
        .expect("clone")
}

fn name(n: u32) -> String {
    vm(n).to_string()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

/// `vms` of `fake`'s home a link to a disk that is away.
fn disk_away(fake: &Fake) {
    let vms = fake.home().join("vms");
    std::fs::rename(&vms, fake.home().join("disk")).expect("the disk away");
    std::os::unix::fs::symlink(fake.home().join("nowhere"), &vms).expect("a dangling link");
}

fn listed_names(inventory: Inventory) -> Vec<String> {
    let Inventory::Complete { vms } = inventory else {
        panic!("incomplete: {inventory:?}");
    };
    let mut names: Vec<String> = vms.into_iter().map(|vm| vm.name).collect();
    names.sort();
    names
}

/// Time enough for an export.
const WITHIN: Duration = Duration::from_secs(60);

const UNLISTED: Inventory = Inventory::Incomplete {
    reason: InventoryGap::ListFailed,
};

fn options() -> RunOptions {
    RunOptions {
        resources: Resources::new(2 * 1024 * 1024 * 1024, 0),
    }
}

#[test]
fn should_list_the_vms_of_both_homes_when_every_home_reads() {
    // given: a VM in each home, and the base of the same name in both
    let two = Two::new();
    cloned_in(&two.current, 1);
    cloned_in(&two.older, 2);

    // when
    let inventory = runtime().block_on(two.provider().inventory());

    // then: of the older home only what mayfly may have made
    let mut expected = vec![base().as_str().to_owned()];
    expected.extend([name(1), name(2)]);
    expected.sort();
    assert_eq!(listed_names(inventory), expected);
}

#[test]
fn should_clone_into_the_current_home_when_no_home_shows_the_name() {
    // given
    let two = Two::new();

    // when
    let cloned = runtime().block_on(two.provider().clone_vm(&base(), &vm(1)));

    // then
    assert!(cloned.is_ok(), "{cloned:?}");
    assert!(two.current.exists(&name(1)).is_some());
    assert!(two.older.exists(&name(1)).is_none());
}

#[test]
fn should_answer_unknown_and_clone_nothing_when_an_older_home_shows_the_name() {
    // given
    let two = Two::new();
    cloned_in(&two.older, 1);

    // when
    let cloned = runtime().block_on(two.provider().clone_vm(&base(), &vm(1)));

    // then
    assert_eq!(cloned, Err(VmError::Ambiguous(Ambiguity::ProcessLost)));
    assert!(two.current.exists(&name(1)).is_none());
}

#[test]
fn should_act_on_no_vm_and_report_incomplete_when_two_homes_show_its_name() {
    // given: the same name in both homes
    let two = Two::new();
    let id = cloned_in(&two.current, 1);
    cloned_in(&two.older, 1);
    let provider = two.provider();
    let runtime = runtime();

    // when
    let inventory = runtime.block_on(provider.inventory());
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));
    let started = runtime.block_on(provider.start(&vm(1), &options()));

    // then
    assert_eq!(inventory, UNLISTED);
    assert_eq!(
        (deleted, started),
        (Err(VmError::Definite), Err(VmError::Definite))
    );
    assert!(two.current.exists(&name(1)).is_some() && two.older.exists(&name(1)).is_some());
}

#[test]
fn should_delete_in_the_older_home_when_only_it_shows_the_vm() {
    // given
    let two = Two::new();
    let id = cloned_in(&two.older, 1);

    // when
    let deleted = runtime().block_on(two.provider().delete(&proof(1, &id)));

    // then
    assert_eq!(deleted, Ok(()));
    assert!(two.older.exists(&name(1)).is_none());
}

#[test]
fn should_stop_and_delete_the_vm_a_read_home_shows_when_the_other_is_unread() {
    // given: a running VM in the current home, the older disk away
    let two = Two::new();
    let id = cloned_in(&two.current, 1);
    let provider = two.provider();
    let runtime = runtime();
    runtime
        .block_on(provider.start(&vm(1), &options()))
        .expect("start");
    disk_away(&two.older);

    // when
    let stopped = runtime.block_on(provider.stop(&proof(1, &id), mayfly_domain::Millis::new(0)));
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then
    assert_eq!((stopped, deleted), (Ok(()), Ok(())));
    assert!(two.current.exists(&name(1)).is_none());
}

#[test]
fn should_make_nothing_and_read_no_absence_when_a_home_is_unread() {
    // given: a stopped VM in the current home, the older disk away
    let two = Two::new();
    let id = cloned_in(&two.current, 1);
    disk_away(&two.older);
    let provider = two.provider();
    let runtime = runtime();

    // when
    let inventory = runtime.block_on(provider.inventory());
    let cloned = runtime.block_on(provider.clone_vm(&base(), &vm(2)));
    let started = runtime.block_on(provider.start(&vm(1), &options()));
    let gone = runtime.block_on(provider.delete(&proof(3, &id)));

    // then
    assert_eq!(inventory, UNLISTED);
    assert_eq!(cloned, Err(VmError::Unseen));
    assert_eq!(started, Err(VmError::Unseen));
    assert_eq!(gone, Err(VmError::Unseen), "no home shows it: not done");
    assert!(two.current.exists(&name(2)).is_none());
}

#[test]
fn should_run_no_tart_on_an_older_home_when_its_id_file_is_missing_or_another() {
    for id in [None, Some(CURRENT)] {
        // given
        let two = Two::new();
        let vm_id = cloned_in(&two.older, 1);
        let provider = two.provider();
        let file = two.older.home().join(HOME_ID_FILE);
        match id {
            Some(other) => std::fs::write(&file, other).expect("another id"),
            None => std::fs::remove_file(&file).expect("no id"),
        }
        let before = two.older.events("invoke").len();
        let runtime = runtime();

        // when
        let inventory = runtime.block_on(provider.inventory());
        let deleted = runtime.block_on(provider.delete(&proof(1, &vm_id)));

        // then
        assert_eq!(inventory, UNLISTED);
        assert_eq!(deleted, Err(VmError::Unseen));
        assert_eq!(two.older.events("invoke").len(), before);
    }
}

/// The current home's next `list` shows nothing, as when a VM is moved into it just after.
const MOVED_IN: &str =
    "[[rule]]\ncommand = \"list\"\ntimes = 1\naction = \"corrupt_output\"\ncorrupt = \"no_vms\"\n";

#[test]
fn should_report_incomplete_when_the_second_listing_shows_a_vm_the_first_did_not() {
    // given
    let two = Two::new();
    cloned_in(&two.current, 1);
    two.current.faults(MOVED_IN);

    // when
    let provider = two.provider();
    let runtime = runtime();
    let inventory = runtime.block_on(provider.inventory());

    // then: and the listing after it is whole, so it was the one corrupted answer that told
    assert_eq!(inventory, UNLISTED);
    let mut expected = vec![base().as_str().to_owned()];
    expected.push(name(1));
    expected.sort();
    assert_eq!(
        listed_names(runtime.block_on(provider.inventory())),
        expected
    );
}

#[test]
fn should_not_report_a_vm_deleted_when_only_the_second_look_finds_it() {
    // given
    let two = Two::new();
    let id = cloned_in(&two.current, 1);
    two.current.faults(MOVED_IN);

    // when
    let deleted = runtime().block_on(two.provider().delete(&proof(1, &id)));

    // then
    assert_eq!(deleted, Err(VmError::Unseen), "nothing was tried");
    assert!(two.current.exists(&name(1)).is_some());
}

#[test]
fn should_say_unseen_when_the_home_goes_between_the_look_and_the_delete() {
    // given: the current home's disk leaves as the delete reads its target, after the look found it
    let two = Two::new();
    let id = cloned_in(&two.current, 1);
    two.current.faults(&format!(
        "[[rule]]\ncommand = \"get\"\nvm = \"{}\"\ntimes = 1\naction = \"unmount_before_effect\"\n",
        name(1)
    ));

    // when
    let deleted = runtime().block_on(two.provider().delete(&proof(1, &id)));

    // then: no `tart delete` ran, so it cost no try
    let ran = |log: &Fake| {
        log.events("invoke")
            .iter()
            .any(|r| r["argv"][0] == "delete")
    };
    assert_eq!(deleted, Err(VmError::Unseen));
    assert!(!ran(&two.current) && !ran(&two.older));
}

#[test]
fn should_not_report_a_vm_deleted_when_one_of_two_homes_denies_a_vm_it_lists() {
    // given
    let two = Two::new();
    let id = cloned_in(&two.older, 1);
    two.older.faults(&format!(
        "[[rule]]\ncommand = \"get\"\nvm = \"{0}\"\ntimes = 1\naction = \"fail_before_effect\"\nexit_code = 2\nstderr = \"the specified VM \\\"{0}\\\" does not exist\"\n",
        name(1)
    ));

    // when
    let deleted = runtime().block_on(two.provider().delete(&proof(1, &id)));

    // then
    assert_eq!(deleted, Err(VmError::Definite));
    assert!(two.older.exists(&name(1)).is_some());
}

/// The current home given again, through `link` to `to`.
fn again(two: &Two, link: &std::path::Path, to: &std::path::Path) -> Home {
    std::os::unix::fs::symlink(to, link).expect("a link");
    Home {
        id: Some(CURRENT.to_owned()),
        provider: TartProvider::new(config(link, &two.current.shims()), two.current.records()),
    }
}

#[test]
fn should_list_a_folder_once_when_it_is_given_twice() {
    // given: the current home again, by its own path and through a link
    let two = Two::new();
    cloned_in(&two.current, 1);
    let link = two.current.dir.path().join("again");
    let through_link = again(&two, &link, &two.current.home());

    // when
    let provider = HomesProvider::new(Arc::new(Homes::new(
        home(&two.current, &two.current, CURRENT),
        vec![home(&two.current, &two.current, CURRENT), through_link],
    )));
    let inventory = runtime().block_on(provider.inventory());

    // then
    let mut expected = vec![base().as_str().to_owned(), name(1)];
    expected.sort();
    assert_eq!(listed_names(inventory), expected);
}

#[test]
fn should_stop_counting_on_one_folder_when_a_link_is_retargeted() {
    // given: a second path to the current home, listed with it
    let two = Two::new();
    cloned_in(&two.older, 2);
    let link = two.current.dir.path().join("again");
    let through_link = again(&two, &link, &two.current.home());
    let provider = HomesProvider::new(Arc::new(Homes::new(
        home(&two.current, &two.current, CURRENT),
        vec![through_link],
    )));
    let runtime = runtime();
    assert_eq!(
        listed_names(runtime.block_on(provider.inventory())),
        [base().as_str().to_owned()]
    );
    assert_eq!(
        runtime.block_on(provider.reobserve(&vm(2))),
        Reobserved::Absent
    );

    // when: the path leads to another folder, which has a VM
    std::fs::remove_file(&link).expect("the link gone");
    std::os::unix::fs::symlink(two.older.home(), &link).expect("a link");

    // then
    assert_eq!(runtime.block_on(provider.inventory()), UNLISTED);
    assert_eq!(
        runtime.block_on(provider.reobserve(&vm(2))),
        Reobserved::Incomplete
    );

    // when: the path leads nowhere
    std::fs::remove_file(&link).expect("the link gone");

    // then
    assert_eq!(runtime.block_on(provider.inventory()), UNLISTED);
}

#[test]
fn should_discard_the_config_and_deliver_nothing_when_a_launch_cannot_be_routed() {
    // given: a config held for a VM, the older disk away
    let two = Two::new();
    let id = cloned_in(&two.current, 1);
    disk_away(&two.older);
    let secrets = MemorySecrets::default();
    let guest = two.guest(&secrets);
    let handle = SecretHandle {
        handle_id: mayfly_domain::SecretHandleId::from_u128(7),
    };
    let _held = secrets.put(handle, &vm(1), &id, "a config");
    let runtime = runtime();

    // when
    let launched = runtime.block_on(guest.launch(&vm(1), &id, handle));
    let verified = runtime.block_on(guest.verify(&vm(1), Nonce::from_u128(1)));

    // then
    assert_eq!(launched, Err(VmError::Definite));
    assert_eq!(verified, Err(VmError::Unseen));
    assert!(secrets.take(handle, &vm(1), &id).is_none());
}

#[test]
fn should_answer_lost_diagnostics_when_two_homes_show_the_vm() {
    // given
    let two = Two::new();
    cloned_in(&two.current, 1);
    cloned_in(&two.older, 1);
    let guest = two.guest(&MemorySecrets::default());
    let runtime = runtime();

    // when
    let exported = runtime.block_on(guest.export_diagnostics(&vm(1), WITHIN));
    let status = runtime.block_on(guest.runner_status(&vm(1)));

    // then
    assert_eq!(
        exported,
        Ok(Diagnostics::Lost(DiagnosticsLoss::GuestUnreachable))
    );
    assert_eq!(status, Err(VmError::Definite));
}

#[test]
fn should_answer_lost_diagnostics_in_time_when_a_home_hangs() {
    // given: a listing of the older home that hangs for far longer than the export may take
    let hangs = Duration::from_secs(5);
    let two = Two::new();
    cloned_in(&two.current, 1);
    two.older
        .faults("[[rule]]\ncommand = \"list\"\naction = \"hang\"\n");
    let mut older = home(&two.older, &two.current, OLDER);
    let mut slow = config(&two.older.home(), &two.current.shims());
    slow.deadlines.list = hangs;
    older.provider = TartProvider::new(slow, two.older.records());
    let current = home(&two.current, &two.current, CURRENT);
    let homes = Arc::new(Homes::bounded(current, vec![older], hangs, Duration::ZERO));
    let guest = two.guest_over(&homes, &MemorySecrets::default());

    // when
    let within = Duration::from_millis(200);
    let runtime = runtime();
    let exported = std::thread::scope(|scope| {
        let export = scope.spawn(|| runtime.block_on(guest.export_diagnostics(&vm(1), within)));
        mayfly_testkit_shared::poll::wait_until(hangs / 2, "the export's answer", || {
            export.is_finished()
        });
        export.join().expect("the export")
    });

    // then: its time ran out over the listings, so it did not wait for them to end, and the
    // guest, which the current home alone shows, was never asked
    let lost = Diagnostics::Lost(DiagnosticsLoss::GuestUnreachable);
    assert_eq!(exported, Ok(lost));
    let log = two.current.log();
    assert!(log.iter().all(|r| r["argv"][0] != "exec"), "{log:?}");
}

/// The provider contract's world over the composite: the fake world's home as the current one,
/// alone or with an older one beside it.
struct CompositeWorld {
    world: FakeTartWorld,
    older: Option<Fake>,
    provider: HomesProvider,
    /// The provider the call after [`ProviderWorld::hang_next`] goes to: it alone gives up soon.
    hurried: HomesProvider,
    /// Whether the next call is one that hangs.
    hangs: Cell<bool>,
}

fn composite(current: &Fake, older: Option<&Fake>) -> HomesProvider {
    composite_over(home(current, current, CURRENT), current, older)
}

/// [`composite`], whose current home gives up a call soon.
fn hurried_composite(current: &Fake, older: Option<&Fake>) -> HomesProvider {
    composite_over(hurried_home(current, CURRENT), current, older)
}

fn composite_over(first: Home, current: &Fake, older: Option<&Fake>) -> HomesProvider {
    let older = older.map(|older| home(older, current, OLDER));
    let homes = Homes::new(first, older.into_iter().collect());
    HomesProvider::new(Arc::new(homes))
}

impl CompositeWorld {
    fn new(older: Option<Fake>) -> Self {
        let world = FakeTartWorld::new();
        let provider = composite(world.fake(), older.as_ref());
        let hurried = hurried_composite(world.fake(), older.as_ref());
        Self {
            world,
            older,
            provider,
            hurried,
            hangs: Cell::new(false),
        }
    }
}

impl ProviderWorld for CompositeWorld {
    type Provider = HomesProvider;

    fn provider(&self) -> &HomesProvider {
        if self.hangs.take() {
            &self.hurried
        } else {
            &self.provider
        }
    }

    fn restart(&mut self) {
        self.provider = composite(self.world.fake(), self.older.as_ref());
    }

    fn seed_base(&self, base: &BaseName) {
        self.world.seed_base(base);
    }

    fn seed_foreign(&self, name: &str) {
        self.world.seed_foreign(name);
    }

    fn exists(&self, name: &str) -> Option<bool> {
        self.world
            .exists(name)
            .or_else(|| self.older.as_ref().and_then(|older| older.exists(name)))
    }

    fn hang_next(&self, op: Op) {
        self.world.hang_next(op);
        self.hangs.set(true);
    }

    fn fail_next_listing(&self, fault: ListingFault) {
        self.world.fail_next_listing(fault);
    }

    fn lose_sight(&self, when: Lost) {
        self.world.lose_sight(when);
    }

    fn signals_to_runs(&self) -> Vec<String> {
        self.world.signals_to_runs()
    }

    fn child_environments(&self) -> Vec<BTreeSet<String>> {
        self.world.child_environments()
    }
}

#[test]
fn should_pass_the_provider_contract_when_the_composite_has_one_home() {
    // given
    let make = || CompositeWorld::new(None);

    // when
    let report = check_vm_provider_contract(&make);

    // then
    assert!(report.is_green(), "{report}");
}

#[test]
fn should_pass_the_provider_contract_when_the_composite_has_two_homes() {
    // given
    let make = || CompositeWorld::new(Some(Fake::new()));

    // when
    let report = check_vm_provider_contract(&make);

    // then
    assert!(report.is_green(), "{report}");
}

#[test]
fn should_pass_the_guest_transport_contract_when_the_vms_are_in_an_older_home() {
    // given
    let make = guests_in_an_older_home;

    // when
    let report = check_guest_transport_contract(&make);

    // then
    assert!(report.is_green(), "{report}");
}

#[test]
fn should_answer_as_one_home_does_when_it_has_only_one() {
    // given
    let two = Two::new();
    let one = Homes::new(home(&two.current, &two.current, CURRENT), Vec::new());
    assert_eq!(one.count(), 1);
    let id = cloned_in(&two.current, 1);
    let provider = HomesProvider::new(Arc::new(one));
    let runtime = runtime();

    // when
    let listed = runtime.block_on(provider.reobserve(&vm(1)));
    let other = runtime.block_on(provider.reobserve(&vm(2)));
    disk_away(&two.current);
    let unread = runtime.block_on(provider.reobserve(&vm(1)));

    // then
    assert_eq!(
        (listed, other, unread),
        (
            Reobserved::Listed {
                instance_id: id,
                running: false
            },
            Reobserved::Absent,
            Reobserved::Incomplete
        )
    );
}

#[test]
fn should_count_a_home_unread_when_its_path_leads_to_another_home_now() {
    // given: a VM in the older home, that folder moved aside and its path a link to the
    // current one
    let two = Two::new();
    let id = cloned_in(&two.older, 1);
    let homes = two.homes();
    let provider = HomesProvider::new(Arc::clone(&homes));
    let aside = two.older.home().with_extension("aside");
    std::fs::rename(two.older.home(), &aside).expect("moved aside");
    std::os::unix::fs::symlink(two.current.home(), two.older.home()).expect("a link");
    let runtime = runtime();

    // when
    let inventory = runtime.block_on(provider.inventory());
    let found = runtime.block_on(provider.reobserve(&vm(1)));
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then: nothing says the VM is gone, and it is there
    assert_eq!(inventory, UNLISTED);
    assert_eq!(found, Reobserved::Incomplete);
    assert_eq!(deleted, Err(VmError::Unseen));
    assert!(aside.join("vms").join(name(1)).exists());
}

/// VM `n` of another attempt in the slot of VM `1`.
fn slot_of_the_first() -> OwnedVmName {
    let first = name(1);
    let (slot, _short) = first.rsplit_once('-').expect("a name with its attempt");
    OwnedVmName::parse(&format!("{slot}-ffffffff")).expect("a name")
}

#[test]
fn should_answer_incomplete_when_another_vm_holds_the_slot_and_a_home_is_unread() {
    // given: another VM in the target's slot, in the current home, and the older one away
    let two = Two::new();
    let provider = two.provider();
    let runtime = runtime();
    runtime
        .block_on(provider.clone_vm(&base(), &slot_of_the_first()))
        .expect("clone");

    // when: every home reads, then the older one does not
    let all_read = runtime.block_on(provider.reobserve(&vm(1)));
    disk_away(&two.older);
    let one_away = runtime.block_on(provider.reobserve(&vm(1)));

    // then: a quarantine only with the whole picture
    assert_eq!(all_read, Reobserved::Unproven);
    assert_eq!(one_away, Reobserved::Incomplete);
}

#[test]
fn should_answer_incomplete_when_the_targets_get_fails_beside_another_vm_of_its_slot() {
    // given: the target in the current home, its `get` failing, beside another VM of its slot there
    let two = Two::new();
    cloned_in(&two.current, 1);
    runtime()
        .block_on(
            two.current
                .provider()
                .clone_vm(&base(), &slot_of_the_first()),
        )
        .expect("clone");
    two.current.faults(&format!(
        "[[rule]]\ncommand = \"get\"\nvm = \"{}\"\naction = \"fail_before_effect\"\n",
        name(1)
    ));

    // when
    let found = runtime().block_on(two.provider().reobserve(&vm(1)));

    // then: not unproven, which would quarantine
    assert_eq!(found, Reobserved::Incomplete);
}

#[test]
fn should_answer_incomplete_when_a_former_homes_get_fails_beside_the_current_homes_vm_of_its_slot()
{
    // given: the target in the older home, its `get` failing, and another VM of its slot in the
    // current one
    let two = Two::new();
    cloned_in(&two.older, 1);
    runtime()
        .block_on(
            two.current
                .provider()
                .clone_vm(&base(), &slot_of_the_first()),
        )
        .expect("clone");
    two.older.faults(&format!(
        "[[rule]]\ncommand = \"get\"\nvm = \"{}\"\naction = \"fail_before_effect\"\n",
        name(1)
    ));

    // when
    let found = runtime().block_on(two.provider().reobserve(&vm(1)));

    // then: not unproven, which would quarantine
    assert_eq!(found, Reobserved::Incomplete);
}

#[test]
fn should_answer_for_the_current_home_and_read_the_older_one_again_when_it_hangs_for_a_while() {
    // given: the older home's listing hangs; its own deadline is far beyond the bound of an
    // older home, which is short here
    let two = Two::new();
    cloned_in(&two.current, 1);
    two.older
        .faults("[[rule]]\ncommand = \"list\"\naction = \"hang\"\n");
    let mut older = home(&two.older, &two.current, OLDER);
    let mut slow = config(&two.older.home(), &two.current.shims());
    slow.deadlines.list = Duration::from_secs(20);
    older.provider = TartProvider::new(slow, two.older.records());
    let homes = Arc::new(Homes::bounded(
        home(&two.current, &two.current, CURRENT),
        vec![older],
        Duration::from_secs(5),
        Duration::ZERO,
    ));
    let provider = HomesProvider::new(Arc::clone(&homes));
    let guest = homes.guest(|tart| {
        TartGuestTransport::new(
            tart,
            GuestConfig {
                deadlines: crate::guest::guest_deadlines(),
                claims_limit: 4096,
                diagnostics_limit: 4096,
                diagnostics_dir: two.current.dir.path().join("diagnostics"),
            },
            MemorySecrets::default(),
        )
    });
    let runtime = runtime();

    // when: the status of a VM in the current home is asked, with less time than the hung
    // listing takes to end
    std::thread::scope(|scope| {
        let status = scope.spawn(|| {
            let _not_running = runtime.block_on(guest.runner_status(&vm(1)));
        });
        mayfly_testkit_shared::poll::wait_until(Duration::from_secs(15), "the status", || {
            status.is_finished()
        });
    });
    let asked = two
        .current
        .log()
        .iter()
        .any(|record| record["argv"][0] == "exec");
    let while_hung = runtime.block_on(provider.inventory());

    // then: it reached the guest, and the hung home is unread
    assert!(asked, "{:?}", two.current.log());
    assert_eq!(while_hung, UNLISTED);

    // when: the older home answers again
    two.older.faults("");
    mayfly_testkit_shared::poll::wait_until(Duration::from_secs(60), "the home read", || {
        runtime.block_on(provider.inventory()) != UNLISTED
    });

    // then
    let read = listed_names(runtime.block_on(provider.inventory()));
    assert!(read.contains(&name(1)), "{read:?}");
}

#[test]
fn should_delete_in_the_older_home_when_the_current_homes_vms_hang() {
    // given: a VM in the older home, and a check of the current home's `vms` that never
    // returns
    let two = Two::new();
    let id = cloned_in(&two.older, 1);
    let mut current = hurried_home(&two.current, CURRENT);
    current.provider = current
        .provider
        .with_vms_check(|_| Box::pin(std::future::pending()));
    let older = home(&two.older, &two.current, OLDER);
    let provider = HomesProvider::new(Arc::new(Homes::new(current, vec![older])));
    let runtime = runtime();

    // when: each call ends within the current home's deadline
    let inventory = runtime.block_on(provider.inventory());
    let absent = runtime.block_on(provider.reobserve(&vm(2)));
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then: the older home's VM is deleted, and nothing reads as absent
    assert_eq!(inventory, UNLISTED);
    assert_eq!(absent, Reobserved::Incomplete);
    assert_eq!(deleted, Ok(()));
    assert!(two.older.exists(&name(1)).is_none());
}

#[test]
fn should_say_that_nothing_was_seen_when_the_disk_hangs_before_an_effect() {
    // given: one home, whose `vms` never answers, and a VM that `tart` says is not there
    let two = Two::new();
    let mut current = home(&two.current, &two.current, CURRENT);
    current.provider = current
        .provider
        .with_vms_check(|_| Box::pin(std::future::pending()));
    let homes = Arc::new(Homes::new(current, Vec::new()));
    let guest = two.guest_over(&homes, &MemorySecrets::default());
    let provider = HomesProvider::new(homes);
    let options = RunOptions {
        resources: Resources::new(START_MEMORY, 0),
    };
    let gone = proof(2, &ProviderInstanceId::sample());
    let runtime = runtime();

    // when: each call ends, though the read of `vms` does not
    let started = runtime.block_on(provider.start(&vm(2), &options));
    let stopped = runtime.block_on(provider.stop(&gone, Millis::new(1_000)));
    let verified = runtime.block_on(guest.verify(&vm(2), Nonce::from_u128(1)));

    // then
    assert_eq!([started, stopped], [Err(VmError::Unseen); 2]);
    assert_eq!(verified, Err(VmError::Unseen));
}

#[test]
fn should_raise_an_older_homes_floor_when_acting_there() {
    // given: a session at epoch 7, a VM in the older home, and that home's floor at 3
    let two = Two::new();
    let id = cloned_in(&two.older, 1);
    let floor = FloorFile::in_home(&two.older.home());
    let runtime = runtime();
    runtime
        .block_on(floor.raise(Epoch::new(3)))
        .expect("a floor");
    let homes = two.homes();
    homes.floor_raised(Epoch::new(7));

    // when
    let deleted = runtime.block_on(HomesProvider::new(homes).delete(&proof(1, &id)));

    // then
    assert_eq!(deleted, Ok(()));
    assert_eq!(floor.stored().expect("reads"), Some(Epoch::new(7)));
}

#[test]
fn should_give_the_highest_floor_of_the_older_homes_when_they_read() {
    // given: the older home at 9, the current one higher
    let two = Two::new();
    let runtime = runtime();
    for (fake, epoch) in [(&two.older, 9), (&two.current, 12)] {
        let floor = FloorFile::in_home(&fake.home());
        runtime
            .block_on(floor.raise(Epoch::new(epoch)))
            .expect("a floor");
    }

    // when
    let older = runtime.block_on(two.homes().older_floor());

    // then
    assert_eq!(older, Epoch::new(9));
}

#[test]
fn should_report_the_floor_when_an_older_home_is_ahead_of_the_session() {
    // given: a session at epoch 7 and the older home at 9
    let two = Two::new();
    let runtime = runtime();
    let floor = FloorFile::in_home(&two.older.home());
    runtime
        .block_on(floor.raise(Epoch::new(9)))
        .expect("a floor");
    let homes = two.homes();
    homes.floor_raised(Epoch::new(7));
    let ahead = homes.ahead();
    let before = *ahead.borrow();

    // when
    let inventory = runtime.block_on(HomesProvider::new(homes).inventory());

    // then
    assert_eq!(inventory, UNLISTED);
    assert_eq!((before, *ahead.borrow()), (0, 9));
}

#[test]
fn should_say_which_home_each_vm_is_in_when_one_is_later_unread() {
    // given: a VM in each home, listed
    let two = Two::new();
    cloned_in(&two.current, 1);
    cloned_in(&two.older, 2);
    let homes = two.homes();
    let provider = HomesProvider::new(Arc::clone(&homes));
    let runtime = runtime();
    let mut listed = listed_names(runtime.block_on(provider.inventory()));
    listed.retain(|name| name.starts_with("mf-"));
    let before = homes.folders();

    // when: the older home's disk is away
    disk_away(&two.older);
    let after_away = runtime.block_on(provider.inventory());

    // then: the VM there is still said to be there
    assert_eq!(listed, [name(1), name(2)]);
    assert_eq!(after_away, UNLISTED);
    let expected = [(name(1), two.current.home()), (name(2), two.older.home())];
    assert_eq!(before, expected.clone().into());
    assert_eq!(homes.folders(), expected.into());
}

#[test]
fn should_report_incomplete_when_an_older_homes_floor_cannot_be_raised() {
    // given: the older home holds a floor above this session's, as after a later session
    let two = Two::new();
    let id = cloned_in(&two.older, 1);
    let runtime = runtime();
    let floor = FloorFile::in_home(&two.older.home());
    runtime
        .block_on(floor.raise(Epoch::new(9)))
        .expect("a floor");
    let homes = two.homes();
    homes.floor_raised(Epoch::new(7));
    let provider = HomesProvider::new(Arc::clone(&homes));

    // when
    let inventory = runtime.block_on(provider.inventory());
    let target = runtime.block_on(provider.reobserve(&vm(1)));
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then: nothing is read as absent, nothing is done there, and the folder is named
    assert_eq!(inventory, UNLISTED);
    assert_eq!(target, Reobserved::Incomplete);
    assert_eq!(deleted, Err(VmError::Unseen));
    assert!(two.older.exists(&name(1)).is_some());
    assert_eq!(homes.report().unread, [(two.older.home(), Unread::Floor)]);
}

#[test]
fn should_count_a_home_unread_when_another_folder_took_its_path() {
    // given: two entries for one path, the folder there being the second's
    let two = Two::new();
    cloned_in(&two.older, 1);
    let taken = home(&two.older, &two.current, OLDER);
    let gone = Home {
        id: Some("0000000000000000000000000000000e".to_owned()),
        provider: TartProvider::new(
            config(&two.older.home(), &two.current.shims()),
            two.older.records(),
        ),
    };
    let homes = Arc::new(Homes::new(
        home(&two.current, &two.current, CURRENT),
        vec![taken, gone],
    ));

    // when
    let inventory = runtime().block_on(HomesProvider::new(Arc::clone(&homes)).inventory());

    // then
    assert_eq!(inventory, UNLISTED);
    assert_eq!(homes.report().unread, [(two.older.home(), Unread::OtherId)]);
}

#[test]
fn should_report_each_folder_that_is_wrong_when_the_homes_are_listed() {
    // given: a name in two homes, one of which is a copy by its id
    let two = Two::new();
    cloned_in(&two.current, 1);
    cloned_in(&two.older, 1);
    let homes = Arc::new(Homes::new(
        home(&two.current, &two.current, CURRENT),
        vec![home(&two.older, &two.current, CURRENT)],
    ));
    let provider = HomesProvider::new(Arc::clone(&homes));
    let runtime = runtime();
    let both = vec![two.current.home(), two.older.home()];

    // when
    let _ = runtime.block_on(provider.inventory());
    let doubled = homes.report();
    disk_away(&two.older);
    let _ = runtime.block_on(provider.inventory());
    let away = homes.report();

    // then
    assert_eq!(
        doubled,
        HomesReport {
            unread: Vec::new(),
            doubled: vec![(name(1), both.clone())],
            same_id: vec![(CURRENT.to_owned(), both.clone())],
        }
    );
    assert_eq!(away.unread, [(two.older.home(), Unread::Listing)]);
}

#[test]
fn should_answer_for_a_target_when_another_vm_of_a_home_cannot_be_described() {
    // given: two VMs in the older home, one of another slot whose `get` never ends, its own
    // deadline far beyond the bound the older homes' descriptions share
    let two = Two::new();
    let id = cloned_in(&two.older, 1);
    cloned_in(&two.older, 2);
    two.older.faults(&format!(
        "[[rule]]\ncommand = \"get\"\nvm = \"{}\"\naction = \"hang\"\n",
        name(2)
    ));
    let mut older = home(&two.older, &two.current, OLDER);
    let mut slow = config(&two.older.home(), &two.current.shims());
    slow.deadlines.get = Duration::from_secs(30);
    older.provider = TartProvider::new(slow, two.older.records());
    let homes = Arc::new(Homes::bounded(
        home(&two.current, &two.current, CURRENT),
        vec![older],
        Duration::from_secs(5),
        Duration::from_secs(60),
    ));
    let provider = HomesProvider::new(Arc::clone(&homes));
    let runtime = runtime();

    // when
    let inventory = runtime.block_on(provider.inventory());
    let report = homes.report();
    let target = runtime.block_on(provider.reobserve(&vm(1)));
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then: the listing is incomplete and says why, the home is not taken for hung, and the
    // other VM is deleted
    assert_eq!(inventory, UNLISTED_LATE);
    assert!(
        matches!(report.unread[..], [(ref home, Unread::Slow(_))] if *home == two.older.home()),
        "{report:?}"
    );
    assert!(matches!(target, Reobserved::Listed { .. }), "{target:?}");
    assert_eq!(deleted, Ok(()));
}

/// What a listing is when the VMs of a home were not all described in time.
const UNLISTED_LATE: Inventory = Inventory::Incomplete {
    reason: InventoryGap::Deadline,
};

#[test]
fn should_say_what_a_given_up_folder_holds_when_it_is_listed() {
    // given: a VM in the folder given up with it, and nothing of it among the homes
    let two = Two::new();
    cloned_in(&two.older, 2);
    let homes = older_given_up(&two, 2);
    let provider = HomesProvider::new(Arc::clone(&homes));

    // when
    let inventory = runtime().block_on(provider.inventory());

    // then: not among the VMs, and said to be there
    assert_eq!(listed_names(inventory), [base().as_str().to_owned()]);
    assert_eq!(
        homes.left(),
        [LeftVm {
            name: name(2),
            home: OLDER.to_owned(),
            seen: true,
        }]
    );
    assert_eq!(homes.still_there(), [(two.older.home(), vec![name(2)])]);
}

#[test]
fn should_neither_list_nor_touch_a_given_up_vm_when_its_folder_is_set_back() {
    // given: the folder is the current home again, its given-up VM in it, and another VM
    let two = Two::new();
    let id = cloned_in(&two.older, 2);
    cloned_in(&two.older, 3);
    let homes = set_back(&two, 2);
    let provider = HomesProvider::new(Arc::clone(&homes));
    let runtime = runtime();

    // when: what a duplicate frame or a delete issued anew would ask
    let inventory = runtime.block_on(provider.inventory());
    let looked = runtime.block_on(provider.reobserve(&vm(2)));
    let deleted = runtime.block_on(provider.delete(&proof(2, &id)));
    let stopped = runtime.block_on(provider.stop(&proof(2, &id), Millis::new(1000)));
    let started = runtime.block_on(provider.start(&vm(2), &options()));
    let cloned = runtime.block_on(provider.clone_vm(&base(), &vm(2)));

    // then
    let mut expected = vec![base().as_str().to_owned(), name(3)];
    expected.sort();
    assert_eq!(listed_names(inventory), expected);
    assert_eq!(looked, Reobserved::Incomplete);
    assert_eq!(
        (deleted, stopped, started, cloned.map(drop)),
        (
            Err(VmError::Definite),
            Err(VmError::Definite),
            Err(VmError::Definite),
            Err(VmError::Definite)
        )
    );
    assert!(two.older.exists(&name(2)).is_some());
    assert!(homes.left().iter().all(|left| left.seen));
}

#[test]
fn should_neither_list_nor_touch_a_given_up_vm_when_its_folder_is_older_again() {
    // given: the folder was used again and left, its given-up VM and another in it
    let two = Two::new();
    let id = cloned_in(&two.older, 2);
    cloned_in(&two.older, 3);
    let current = home(&two.current, &two.current, CURRENT);
    let older = home(&two.older, &two.current, OLDER);
    let homes = Arc::new(Homes::new(current, vec![older]).giving_up(vec![given_up(&two.older, 2)]));
    let provider = HomesProvider::new(Arc::clone(&homes));
    let runtime = runtime();

    // when
    let inventory = runtime.block_on(provider.inventory());
    let looked = runtime.block_on(provider.reobserve(&vm(2)));
    let deleted = runtime.block_on(provider.delete(&proof(2, &id)));
    let stopped = runtime.block_on(provider.stop(&proof(2, &id), Millis::new(1000)));
    let started = runtime.block_on(provider.start(&vm(2), &options()));
    let cloned = runtime.block_on(provider.clone_vm(&base(), &vm(2)));

    // then
    let listed = listed_names(inventory);
    assert!(listed.contains(&name(3)) && !listed.contains(&name(2)));
    assert_eq!(looked, Reobserved::Incomplete);
    assert_eq!(
        (deleted, stopped, started, cloned.map(drop)),
        (
            Err(VmError::Definite),
            Err(VmError::Definite),
            Err(VmError::Definite),
            Err(VmError::Definite)
        )
    );
    assert!(two.older.exists(&name(2)).is_some());
    assert!(homes.left().iter().all(|left| left.seen));
}

#[test]
fn should_reach_no_guest_of_a_given_up_vm_when_its_folder_is_older_again() {
    // given: as above, its VM running
    let two = Two::new();
    let id = cloned_in(&two.older, 2);
    let current = home(&two.current, &two.current, CURRENT);
    let older = home(&two.older, &two.current, OLDER);
    let homes = Arc::new(Homes::new(current, vec![older]).giving_up(vec![given_up(&two.older, 2)]));
    let secrets = MemorySecrets::default();
    let handle = SecretHandle {
        handle_id: mayfly_domain::SecretHandleId::from_u128(7),
    };
    let _held = secrets.put(handle, &vm(2), &id, "a config");
    let diagnostics = two.current.dir.path().join("diagnostics");
    let guest = homes.guest(|tart| {
        TartGuestTransport::new(
            tart,
            GuestConfig {
                deadlines: crate::guest::guest_deadlines(),
                claims_limit: 4096,
                diagnostics_limit: 4096,
                diagnostics_dir: diagnostics.clone(),
            },
            secrets.clone(),
        )
    });
    let runtime = runtime();

    // when
    let verified = runtime.block_on(guest.verify(&vm(2), Nonce::from_u128(1)));
    let launched = runtime.block_on(guest.launch(&vm(2), &id, handle));
    let asked = runtime.block_on(guest.runner_status(&vm(2)));
    let exported = runtime.block_on(guest.export_diagnostics(&vm(2), Duration::from_secs(120)));

    // then: nothing answers as if it had been reached
    assert_eq!(verified.map(drop), Err(VmError::Definite));
    assert_eq!(launched.map(drop), Err(VmError::Definite));
    assert_eq!(asked.map(drop), Err(VmError::Definite));
    assert_eq!(
        exported,
        Ok(Diagnostics::Lost(DiagnosticsLoss::GuestUnreachable))
    );
    // and the handle is discarded, as however a launch ends
    assert!(secrets.take(handle, &vm(2), &id).is_none());
}

#[test]
fn should_act_on_the_vm_a_listed_home_holds_when_its_name_was_given_up_elsewhere() {
    // given: a copy of the given-up VM in the current home
    let two = Two::new();
    let id = cloned_in(&two.current, 2);
    cloned_in(&two.older, 2);
    let provider = HomesProvider::new(older_given_up(&two, 2));
    let runtime = runtime();

    // when
    let inventory = runtime.block_on(provider.inventory());
    let deleted = runtime.block_on(provider.delete(&proof(2, &id)));

    // then: the listed one is deleted, the one left is not
    assert!(listed_names(inventory).contains(&name(2)));
    assert_eq!(deleted, Ok(()));
    assert!(two.current.exists(&name(2)).is_none());
    assert!(two.older.exists(&name(2)).is_some());
}

#[test]
fn should_note_the_names_in_that_homes_own_record_when_an_older_home_is_listed() {
    // given: a VM in the older home that no record names, as one moved there by hand
    let two = Two::new();
    assert!(two.older.tart(&["create", &name(3)]).status.success());

    // when
    let inventory = runtime().block_on(two.provider().inventory());

    // then
    assert!(listed_names(inventory).contains(&name(3)));
    let noted = two
        .older
        .records()
        .read()
        .expect("the record")
        .former_clones;
    assert_eq!(
        noted.into_iter().collect::<Vec<_>>(),
        [(name(3), Some(two.older.mac(&name(3))))]
    );
    let current = two.current.records().read().expect("the record");
    assert!(current.former_clones.is_empty(), "{current:?}");
}

#[test]
fn should_call_the_listing_incomplete_when_a_name_cannot_be_noted() {
    // given: the older home's record a directory, which nothing can be written over
    let two = Two::new();
    assert!(two.older.tart(&["create", &name(3)]).status.success());
    let provider = two.provider();
    let record = two.older.records().path().to_path_buf();
    std::fs::remove_file(&record).expect("the record away");
    std::fs::create_dir(&record).expect("a directory in its place");

    // when
    let inventory = runtime().block_on(provider.inventory());

    // then
    assert_eq!(inventory, UNLISTED);
}

#[test]
fn should_call_the_listing_incomplete_when_the_one_home_s_record_does_not_read() {
    // given: one home with a VM of ours, its record of bases damaged
    let two = Two::new();
    assert!(two.current.tart(&["create", &name(3)]).status.success());
    let only = home(&two.current, &two.current, CURRENT);
    let provider = HomesProvider::new(Arc::new(Homes::new(only, Vec::new())));
    let record = two.current.records().path().to_path_buf();
    std::fs::create_dir_all(record.parent().expect("a directory")).expect("made");
    std::fs::write(&record, "damaged").expect("written");

    // when
    let inventory = runtime().block_on(provider.inventory());

    // then
    assert_eq!(inventory, UNLISTED);
}

#[test]
fn should_act_on_a_given_up_name_only_when_the_one_home_shows_it() {
    // given: one home; VM 2 was given up with a folder that is not listed
    let two = Two::new();
    let provider = HomesProvider::new(older_given_up(&two, 2));
    let runtime = runtime();
    let options = options();

    // when: started while nothing shows it, then once a copy is in the home in use
    let unseen = runtime.block_on(provider.start(&vm(2), &options));
    assert!(two.current.tart(&["create", &name(2)]).status.success());
    let shown = runtime.block_on(provider.start(&vm(2), &options));

    // then
    assert_eq!(unseen, Err(VmError::Definite));
    assert_eq!(shown, Ok(()));
}

#[test]
fn should_clone_nothing_and_read_nothing_absent_when_the_given_up_folder_is_not_listed() {
    // given: the folder given up with VM 2 is no home of this run
    let two = Two::new();
    let provider = HomesProvider::new(older_given_up(&two, 2));
    let runtime = runtime();

    // when
    let cloned = runtime.block_on(provider.clone_vm(&base(), &vm(2)));
    let seen = runtime.block_on(provider.reobserve(&vm(2)));

    // then: its VM may run there
    assert_eq!(cloned, Err(VmError::Definite));
    assert_eq!(seen, Reobserved::Incomplete);
    assert!(two.current.exists(&name(2)).is_none());
}

#[test]
fn should_say_which_folders_are_left_alone_when_one_is_not_listed() {
    // given: the folder given up, away, and the same folder set back
    let two = Two::new();
    let left = older_given_up(&two, 2);
    let back = set_back(&two, 2);

    // when
    let (left, back) = (left.left_alone(), back.left_alone());

    // then
    let expected = LeftAlone {
        id: OLDER.to_owned(),
        path: two.older.home(),
        names: vec![name(2)],
        since_ms: Some(7),
        back: false,
    };
    assert_eq!(left, [expected]);
    assert_eq!(back, []);
}

#[test]
fn should_say_a_given_up_folder_is_back_when_a_listing_finds_it_with_its_id() {
    // given: the folder given up, not among the homes, and there
    let two = Two::new();
    let homes = older_given_up(&two, 2);
    let provider = HomesProvider::new(homes.clone());
    let runtime = runtime();
    let back = || {
        homes
            .left_alone()
            .iter()
            .map(|left| left.back)
            .collect::<Vec<_>>()
    };

    // when
    let _ = runtime.block_on(provider.inventory());
    let there = back();
    std::fs::rename(two.older.home(), two.older.home().with_extension("away")).expect("moved");
    let _ = runtime.block_on(provider.inventory());

    // then
    assert_eq!((there, back()), (vec![true], vec![false]));
}
