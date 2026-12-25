//! The data-plane executor over the Tart provider's two homes (ADR 0095 decision 10, ADR 0053's
//! amendment): a stop or delete is re-observed with a home unread, which the whole inventory
//! cannot answer. A composition test, because only the `both` crates name the adapter, the
//! executor and the protocol together.
//!
//! It needs the fake's `tart` next to this test executable's directory, where a workspace build
//! puts it (`cargo build -p mayfly-fake-tart` at least).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use mayfly_adapter_tart::{
    BaseRecords, Deadlines, HOME_ID_FILE, Home, Homes, HomesProvider, ShimProgram, TartConfig,
    TartProvider,
};
use mayfly_data::{Config, Executor, ImageListing, Ports, VmError, VmProvider};
use mayfly_data_domain::{HostProbe, Reobserved, Sizing};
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
        HomesProvider::new(Arc::new(Homes::new(entry(0, "c"), vec![entry(1, "d")])))
    }

    /// Makes the VM in home `index`, as `tart` alone would.
    fn create(&self, index: usize) {
        let made = Command::new(tart())
            .env_clear()
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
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
async fn executed(provider: HomesProvider, kinds: Vec<DirectiveKind>) -> Vec<ObservationKind> {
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

        // then: deleted where it is; once no home read shows it nothing is said of it
        assert_eq!(
            answers,
            [
                ObservationKind::VmDeleted,
                ObservationKind::OutcomeUnknown {
                    reason: UnknownReason::ListingIncomplete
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
                reason: UnknownReason::ListingIncomplete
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
