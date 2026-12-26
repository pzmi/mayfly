//! The data-plane executor over the Tart provider's two homes (ADR 0095 decision 10, ADR 0053's
//! amendment): a stop or delete is re-observed with a home unread, which the whole inventory
//! cannot answer. A composition test, because only the `both` crates name the adapter, the
//! executor and the protocol together.
//!
//! It needs the fake's `tart` next to this test executable's directory, where a workspace build
//! puts it (`cargo build -p mayfly-fake-tart` at least).

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mayfly_adapter_tart::{
    BaseRecords, Deadlines, HOME_ID_FILE, Home, Homes, HomesProvider, ShimProgram, TartConfig,
    TartProvider, VmsCheck,
};
use mayfly_data::{
    BaseName, Config, Executor, ImageListing, Ports, RunOptions, VmError, VmProvider,
};
use mayfly_data_domain::{HostProbe, Inventory, Reobserved, Sizing};
use mayfly_domain::{
    AttemptId, Deadline, DirectiveId, Epoch, Generation, HostId, Millis, OwnedVmName, PoolName,
    ProviderInstanceId, Resources, Sample, Slot,
};
use mayfly_protocol::{
    CURRENT, Capacity, Directive, DirectiveKind, HostFacts, Mode, Observation, ObservationKind,
    OwnershipProof, RefusalReason, UnknownReason, Welcome,
};
use mayfly_testkit_data::{
    FakeClock, FakeGuest, FakeHostProbe, FakeImageStore, GuestScript, MemoryFloor, SequentialIds,
    StaticWelcome, directives, observations,
};
use mayfly_testkit_shared::child_env::cleared;
use tempfile::TempDir;

const EPOCH: Epoch = Epoch::new(5);

/// The `tart` of the fake, built next to this test executable's directory.
fn tart() -> PathBuf {
    let exe = std::env::current_exe().expect("the test executable");
    let path = exe
        .parent()
        .and_then(Path::parent)
        .expect("target/<profile>/deps/<test>")
        .join("tart");
    assert!(
        path.is_file(),
        "{} is not built: `cargo build -p mayfly-fake-tart`",
        path.display()
    );
    path
}

fn vm() -> OwnedVmName {
    OwnedVmName::new(
        PoolName::sample(),
        HostId::sample(),
        Slot::new(1),
        Generation::FIRST,
        AttemptId::from_u128(1),
    )
}

/// Two `TART_HOME`s under one shim directory, the current one first.
struct TwoHomes {
    dir: TempDir,
}

impl TwoHomes {
    const NAMES: [&'static str; 2] = ["current", "older"];

    fn new() -> Self {
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        for (name, id) in Self::NAMES.into_iter().zip(["c", "d"]) {
            let home = dir.path().join(name);
            std::fs::create_dir(&home).expect("a home");
            std::fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .expect("a private home");
            std::fs::write(home.join(HOME_ID_FILE), format!("{}\n", id.repeat(32)))
                .expect("the id file");
        }
        Self { dir }
    }

    fn home(&self, index: usize) -> PathBuf {
        self.dir.path().join(Self::NAMES[index])
    }

    fn provider(&self) -> HomesProvider {
        self.provider_with(None, Duration::from_secs(10))
    }

    /// The composite with `check` in place of the older home's `vms` check, and `bound` for a
    /// look at it, asked again at once after it ran into it.
    fn provider_with(&self, check: Option<VmsCheck>, bound: Duration) -> HomesProvider {
        let call = Duration::from_secs(5);
        let entry = |index: usize, id: &str| Home {
            id: Some(id.repeat(32)),
            provider: TartProvider::new(
                TartConfig {
                    tart: tart(),
                    tart_home: self.home(index),
                    shims: self.dir.path().join("shims"),
                    // no VM is started
                    shim: ShimProgram {
                        program: tart(),
                        args: Vec::new(),
                    },
                    environment: std::env::vars_os().collect(),
                    deadlines: Deadlines {
                        probe: call,
                        list: call,
                        get: call,
                        clone: call,
                        set: call,
                        start: call,
                        stop: call,
                        delete: call,
                        settle: call,
                    },
                    output_limit: 1 << 20,
                    run_log_limit: 1 << 16,
                    poll: Duration::from_millis(20),
                    redact: Vec::new(),
                },
                Arc::new(BaseRecords::open(
                    self.dir.path().join(format!("bases-{index}.json")),
                )),
            ),
        };
        let mut older = entry(1, "d");
        if let Some(check) = check {
            older.provider = older.provider.with_vms_check(check);
        }
        HomesProvider::new(Arc::new(Homes::bounded(
            entry(0, "c"),
            vec![older],
            bound,
            Duration::ZERO,
        )))
    }

    /// Makes the VM in home `index`, as `tart` alone would.
    fn create(&self, index: usize) {
        let made = cleared(tart())
            .env("TART_HOME", self.home(index))
            .args(["create", &vm().to_string()])
            .stdin(Stdio::null())
            .status()
            .expect("run the fake tart");
        assert!(made.success(), "create");
    }

    /// Home `index`'s `vms` a link to a disk that is away.
    fn disk_away(&self, index: usize) {
        let vms = self.home(index).join("vms");
        if vms.exists() {
            std::fs::rename(&vms, self.home(index).join("disk")).expect("the disk away");
        }
        std::os::unix::fs::symlink(self.home(index).join("nowhere"), &vms)
            .expect("a dangling link");
    }
}

fn executor_config() -> Config {
    Config {
        host_id: HostId::sample(),
        sizing: Sizing {
            image_disk_bytes: Some(50 << 30),
            base_disk_bytes: Some(60 << 30),
            clone_disk_bytes: Some(80 << 30),
            vm_memory_bytes: 8 << 30,
        },
        concurrency: 2,
        observe_every: Millis::new(10_000),
        listing_timeout: Millis::new(5_000),
        status_every: Millis::new(3_000),
        boot_id: "boot-1".to_owned(),
        dp_version: "0.1.0".to_owned(),
    }
}

/// An executor over `provider`, entered into a session and fed `kinds` one at a time: what each
/// was answered.
async fn executed<P: VmProvider + 'static>(
    provider: P,
    kinds: Vec<DirectiveKind>,
) -> Vec<ObservationKind> {
    let floor = MemoryFloor::new(Epoch::new(0));
    let ports = Ports {
        provider,
        images: FakeImageStore::new(ImageListing::default()),
        guest: FakeGuest::new(GuestScript {
            verify: Err(VmError::Definite),
            launch: Err(VmError::Definite),
            status: Err(VmError::Definite),
            export: Err(VmError::Definite),
        }),
        host: FakeHostProbe::new(
            HostProbe {
                totals: Capacity {
                    vm_slots: 4,
                    macos_guests: 2,
                    resources: Resources::new(64 << 30, 1000 << 30),
                },
                reserve: Capacity::default(),
                foreign: Capacity::default(),
                foreign_unsized: BTreeSet::new(),
                disk_low_water: false,
                memory_pressure: false,
                hypervisor_limit: false,
            },
            HostFacts {
                disk_free_bytes: 500 << 30,
                disk_low_water: false,
                woke: false,
                tart_version: "2.41.1".to_owned(),
                external_guests: 0,
            },
        ),
        clock: FakeClock::new(Millis::new(1_000)),
        ids: SequentialIds::default(),
    };
    let mut executor = Executor::start(executor_config(), ports, floor.floor())
        .await
        .expect("the host can be probed");
    let welcome = Welcome {
        epoch: EPOCH,
        mode: Mode::Normal,
        accepted_version: CURRENT,
        cp_clock: None,
    };
    let entered = executor
        .enter(&mut StaticWelcome::new(Ok(welcome)), &floor)
        .await;
    assert_eq!(entered, Ok(EPOCH));
    let (feed, mut source) = directives(16);
    let (sink, mut tap) = observations(1024);
    let script = async move {
        let mut answers = Vec::new();
        for (n, kind) in (1..).zip(kinds) {
            let id = DirectiveId::from_u128(n);
            feed.send(Directive {
                directive_id: id,
                epoch: EPOCH,
                issued_in: Some(EPOCH),
                attempt: None,
                deadline: Deadline::at(Millis::new(60_000)),
                kind,
            })
            .await;
            let answers_it = move |o: &Observation| o.answers.is_some_and(|a| a.directive_id == id);
            tap.wait_for(answers_it).await;
            answers.extend(tap.drain().into_iter().filter(answers_it).map(|o| o.kind));
        }
        answers
    };
    tokio::join!(executor.serve(&mut source, &sink), script).1
}

fn delete(instance_id: &ProviderInstanceId) -> DirectiveKind {
    DirectiveKind::DeleteVm {
        proof: OwnershipProof {
            attempt_id: AttemptId::from_u128(1),
            host_id: HostId::sample(),
            slot: vm().slot(),
            generation: Generation::FIRST,
            vm_name: vm(),
            instance_id: instance_id.clone(),
        },
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

#[test]
fn should_delete_the_vm_a_read_home_shows_when_the_other_home_is_unread() {
    // the current home unread and the VM in the older one, and the reverse
    for (holder, away) in [(0, 1), (1, 0)] {
        // given
        let homes = TwoHomes::new();
        homes.create(holder);
        homes.disk_away(away);
        let runtime = runtime();
        let Reobserved::Listed { instance_id, .. } =
            runtime.block_on(homes.provider().reobserve(&vm()))
        else {
            panic!("the VM in home {holder} is listed");
        };

        // when
        let answers = runtime.block_on(executed(
            homes.provider(),
            vec![delete(&instance_id), delete(&instance_id)],
        ));

        // then: deleted where it is; once no home read shows it, only that the second delete did nothing
        assert_eq!(
            answers,
            [
                ObservationKind::VmDeleted,
                ObservationKind::OutcomeUnknown {
                    reason: UnknownReason::ListingIncomplete,
                    not_begun: true
                }
            ],
            "holder {holder}"
        );
        assert!(
            !homes
                .home(holder)
                .join("vms")
                .join(vm().to_string())
                .exists()
        );
    }
}

fn stop(instance_id: &ProviderInstanceId) -> DirectiveKind {
    let DirectiveKind::DeleteVm { proof } = delete(instance_id) else {
        unreachable!("a delete");
    };
    DirectiveKind::StopVm {
        grace: Millis::new(100),
        proof,
    }
}

#[test]
fn should_read_a_stops_target_gone_only_when_every_home_reads() {
    // given: a VM no home shows
    let homes = TwoHomes::new();
    let instance_id = ProviderInstanceId::new("0a:00:00:00:00:01").expect("an id");
    let runtime = runtime();
    let every_home = runtime.block_on(executed(homes.provider(), vec![stop(&instance_id)]));
    homes.disk_away(1);

    // when
    let one_unread = runtime.block_on(executed(homes.provider(), vec![stop(&instance_id)]));

    // then
    assert_eq!(
        (every_home, one_unread),
        (
            vec![ObservationKind::DirectiveRefused {
                reason: RefusalReason::TargetAbsent
            }],
            vec![ObservationKind::OutcomeUnknown {
                reason: UnknownReason::ListingIncomplete,
                not_begun: true
            }]
        )
    );
}

#[test]
fn should_answer_deleted_for_a_vm_no_home_shows_when_every_home_reads() {
    // given
    let homes = TwoHomes::new();
    let instance_id = ProviderInstanceId::new("0a:00:00:00:00:01").expect("an id");

    // when
    let answers = runtime().block_on(executed(homes.provider(), vec![delete(&instance_id)]));

    // then
    assert_eq!(answers, [ObservationKind::VmDeleted]);
}

/// Lets the hung check of [`hung_vms`] end.
static ANSWERS_AGAIN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);

/// A `vms` check of a disk that hangs until [`ANSWERS_AGAIN`] has permits.
fn hung_vms(_: PathBuf) -> Pin<Box<dyn Future<Output = bool> + Send>> {
    Box::pin(async {
        let _answered = ANSWERS_AGAIN.acquire().await;
        true
    })
}

#[test]
fn should_answer_unknown_and_delete_later_when_a_former_home_hangs_during_cleanup() {
    // given: a VM in the older home, listed, and then a check of that home that does not answer
    let homes = TwoHomes::new();
    homes.create(1);
    let runtime = runtime();
    let Reobserved::Listed { instance_id, .. } =
        runtime.block_on(homes.provider().reobserve(&vm()))
    else {
        panic!("the VM in the older home is listed");
    };
    let hung = homes.provider_with(Some(hung_vms), Duration::from_secs(5));

    // when: the delete comes while the home does not answer, and again once it does
    let while_hung = runtime.block_on(executed(hung.clone(), vec![delete(&instance_id)]));
    let left = homes.home(1).join("vms").join(vm().to_string()).exists();
    ANSWERS_AGAIN.add_permits(tokio::sync::Semaphore::MAX_PERMITS);
    // the check that hung still has its listing to make: until it has ended the home is not
    // looked at again
    let mut once_back = Vec::new();
    mayfly_testkit_shared::poll::wait_until(
        Duration::from_secs(30),
        "the hung check's end",
        || {
            once_back = runtime.block_on(executed(hung.clone(), vec![delete(&instance_id)]));
            once_back == [ObservationKind::VmDeleted]
        },
    );

    // then: nothing is refused, so no retry is spent on it at once, and it is deleted
    assert_eq!(
        while_hung,
        [ObservationKind::OutcomeUnknown {
            reason: UnknownReason::ListingIncomplete,
            not_begun: true
        }]
    );
    assert!(left);
    assert!(!homes.home(1).join("vms").join(vm().to_string()).exists());
}

/// The composite, whose older home loses its id file right after the next look before an effect.
struct LostAfterTheLook {
    inner: HomesProvider,
    id_file: PathBuf,
    aside: PathBuf,
    armed: AtomicBool,
}

impl VmProvider for LostAfterTheLook {
    async fn inventory(&self) -> Inventory {
        self.inner.inventory().await
    }

    async fn reobserve(&self, target: &OwnedVmName) -> Reobserved {
        let found = self.inner.reobserve(target).await;
        if self.armed.swap(false, Ordering::SeqCst) {
            // or the delete would answer unknown from the look, and never reach its effect
            assert!(matches!(found, Reobserved::Listed { .. }), "{found:?}");
            std::fs::rename(&self.id_file, &self.aside).expect("the id file goes away");
        }
        found
    }

    async fn clone_vm(
        &self,
        base: &BaseName,
        name: &OwnedVmName,
    ) -> Result<ProviderInstanceId, VmError> {
        self.inner.clone_vm(base, name).await
    }

    async fn start(&self, name: &OwnedVmName, options: &RunOptions) -> Result<(), VmError> {
        self.inner.start(name, options).await
    }

    async fn stop(&self, proof: &OwnershipProof, grace: Millis) -> Result<(), VmError> {
        self.inner.stop(proof, grace).await
    }

    async fn delete(&self, proof: &OwnershipProof) -> Result<(), VmError> {
        self.inner.delete(proof).await
    }
}

#[test]
fn should_answer_unknown_and_delete_later_when_a_former_home_is_lost_after_the_look() {
    // given: a VM in the older home, whose id file goes away between the executor's look before
    // the delete and the delete itself
    let homes = TwoHomes::new();
    homes.create(1);
    let runtime = runtime();
    let Reobserved::Listed { instance_id, .. } =
        runtime.block_on(homes.provider().reobserve(&vm()))
    else {
        panic!("the VM in the older home is listed");
    };
    let id_file = homes.home(1).join(HOME_ID_FILE);
    let aside = homes.home(1).join("aside");
    let losing = LostAfterTheLook {
        inner: homes.provider(),
        id_file: id_file.clone(),
        aside: aside.clone(),
        armed: AtomicBool::new(true),
    };

    // when: the delete, and again once the file is back
    let lost = runtime.block_on(executed(losing, vec![delete(&instance_id)]));
    let left = homes.home(1).join("vms").join(vm().to_string()).exists();
    std::fs::rename(&aside, &id_file).expect("the id file is back");
    let once_back = runtime.block_on(executed(homes.provider(), vec![delete(&instance_id)]));

    // then: the effect answered unknown, not a refusal, and the VM is deleted once it can be
    assert_eq!(
        lost,
        [ObservationKind::OutcomeUnknown {
            reason: UnknownReason::ListingIncomplete,
            not_begun: true
        }]
    );
    assert!(left);
    assert_eq!(once_back, [ObservationKind::VmDeleted]);
}
