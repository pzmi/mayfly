//! The `ImageStore` contract (`mayfly_testkit_data::image_contract`) run against
//! `TartImageStore` over the fake `tart` binary, one test per case, and the fault cases of ADR
//! 0087: wrong manifests, a cached manifest never read, corrupt layers and chunks, unsupported layouts,
//! foreign and look-alike VMs, a crash at each build state, a base modified after it was
//! verified, concurrent clone and evict, incomplete listings, unrecorded clone lineage, an
//! unsafe directory layout and a lost or corrupt registry.
//!
//! The world publishes synthetic Tart images to the fake's registry (`TART_HOME/registry/`:
//! manifests and blobs) and reads raw manifests from it as the store's `ManifestSource`; it
//! reads what was fetched, installed and booted from the fake's invocation log.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mayfly_adapter_tart::bases::{BaseEntry, BaseState, RECIPE_VERSION};
use mayfly_adapter_tart::floor::FLOOR_FILE_NAME;
use mayfly_adapter_tart::guest::LAUNCHER;
use mayfly_adapter_tart::images::base_name;
use mayfly_adapter_tart::verify::{
    self, CONFIG_LAYER, DISK_V2_LAYER, MANIFEST_V1, NVRAM_LAYER, UNCOMPRESSED_DIGEST,
    UNCOMPRESSED_SIZE, UnsafeLayout, sha256_hex,
};
use mayfly_adapter_tart::{
    BaseRecords, ConfigError, FetchError, GuestLauncher, Home, Homes, ImageConfig, ImageDeadlines,
    ManifestSource, RunnerPlatform, TartConfig, TartImageStore, TartProvider,
};
use mayfly_data::{BaseName, GuestOs, ImageStore, VmError, VmProvider};
use mayfly_domain::{ImageDigest, OwnedVmName};
use mayfly_testkit_data::image_contract::{ImageCase, ImageWorld, check_case};
use mayfly_testkit_data::images::{REPOSITORY, RUNNER, RUNNER_SHA256};
use mayfly_testkit_data::provider_contract::vm;
use mayfly_testkit_shared::child_env::cleared;
use serde_json::{Value, json};

use crate::support::{Fake, LinkedDir, PATIENT, config};

mod hangs;
mod inject;
mod leftover;
#[cfg(target_os = "linux")]
pub mod real;
mod unsettled;
mod witness;

/// The pinned checksum of [`RUNNER`]'s linux-arm64 package (synthetic); [`RUNNER_SHA256`] is
/// its osx-arm64 one.
const LINUX_RUNNER_SHA256: &str =
    "6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b";

/// [`RUNNER`] pinned for both platforms.
fn both_platforms() -> BTreeMap<RunnerPlatform, String> {
    BTreeMap::from([
        (RunnerPlatform::OsxArm64, RUNNER_SHA256.to_owned()),
        (RunnerPlatform::LinuxArm64, LINUX_RUNNER_SHA256.to_owned()),
    ])
}

fn image_config() -> ImageConfig {
    image_config_with(both_platforms())
}

/// The launchers of `revision`, one per platform.
fn launchers(revision: u32) -> BTreeMap<RunnerPlatform, GuestLauncher> {
    [RunnerPlatform::OsxArm64, RunnerPlatform::LinuxArm64]
        .map(|platform| {
            let file = format!("launcher {revision} for {}", platform.as_str());
            (platform, GuestLauncher::new(revision, file.as_bytes()))
        })
        .into()
}

fn image_config_with(pins: BTreeMap<RunnerPlatform, String>) -> ImageConfig {
    ImageConfig {
        repository: REPOSITORY.to_owned(),
        runners: BTreeMap::from([(RUNNER.to_owned(), pins)]),
        launchers: launchers(1),
        agent_poll: Duration::from_millis(20),
        deployment_id: "deployment-under-test".to_owned(),
        signature: mayfly_adapter_tart::bases::SignaturePolicy::DigestOnly,
        deadlines: ImageDeadlines {
            pull: PATIENT,
            launcher: PATIENT,
            install: PATIENT,
            halt: Duration::from_secs(2),
        },
    }
}

/// The name the fake keeps a registry entry or blob under (its `home::encode_name`).
fn encoded(reference: &str) -> String {
    reference
        .bytes()
        .enumerate()
        .map(|(i, b)| {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || (b == b'.' && i > 0) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn argv(record: &Value) -> Vec<String> {
    record["argv"]
        .as_array()
        .map(|args| {
            args.iter()
                .filter_map(|a| a.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn digest_of(bytes: &[u8]) -> ImageDigest {
    ImageDigest::new(&format!("sha256:{}", sha256_hex(bytes))).expect("a digest")
}

/// The raw manifests of the fake's registry, as the registry serves them.
pub struct RegistryDir {
    home: PathBuf,
}

impl ManifestSource for RegistryDir {
    async fn fetch(&self, repository: &str, digest: &ImageDigest) -> Result<Vec<u8>, FetchError> {
        // `honest/` holds what the registry served the store when Tart is later served another.
        let name = encoded(&format!("{repository}@{digest}"));
        std::fs::read(self.home.join("honest").join(&name))
            .or_else(|_| std::fs::read(self.home.join("registry").join(&name)))
            .map_err(|_| FetchError::NotFound)
    }
}

/// Which part of a published image the registry serves damaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Damage {
    None,
    Config,
    Nvram,
    Chunk,
    DiskV1,
}

type Store = TartImageStore<RegistryDir>;

/// The contract's world over the fake binary: a store and a provider sharing one registry.
pub struct ImageTartWorld {
    fake: Fake,
    images: ImageConfig,
    store: Store,
    provider: TartProvider,
}

impl ImageTartWorld {
    pub fn new() -> Self {
        Self::pinned(both_platforms())
    }

    /// Two images: the store is served A's manifest for A's digest, Tart is then served B's; Tart names
    /// its entry by B's hash and links A's digest to it (`VMStorageOCI.pull`).
    fn swapped_images(&self) -> (ImageDigest, ImageDigest) {
        let a = self.publish_image(b"honest", GuestOs::Macos, Damage::None, None);
        let b = self.publish_image(b"swapped", GuestOs::Macos, Damage::None, None);
        let at_a = encoded(&format!("{REPOSITORY}@{a}"));
        let honest = self.fake.home().join("honest");
        std::fs::create_dir_all(&honest).expect("honest");
        std::fs::copy(self.registry().join(&at_a), honest.join(&at_a)).expect("keep A");
        std::fs::copy(
            self.registry().join(encoded(&format!("{REPOSITORY}@{b}"))),
            self.registry().join(&at_a),
        )
        .expect("serve B at A");
        (a, b)
    }

    /// A world whose store pins [`RUNNER`] for `pins` only.
    fn pinned(pins: BTreeMap<RunnerPlatform, String>) -> Self {
        Self::configured(image_config_with(pins), "launcher = \"absent\"\n")
    }

    /// A world over `images`, its guests as `guests` (`guest.toml`) says.
    fn configured(images: ImageConfig, guests: &str) -> Self {
        Self::over(Fake::new(), images, guests)
    }

    /// [`Self::configured`] over `fake`.
    fn over(fake: Fake, images: ImageConfig, guests: &str) -> Self {
        std::fs::write(fake.home().join("guest.toml"), guests).expect("guest.toml");
        let (store, provider) = Self::build_with(&fake, images.clone());
        Self {
            fake,
            images,
            store,
            provider,
        }
    }

    fn build_with(fake: &Fake, images: ImageConfig) -> (Store, TartProvider) {
        let records = fake.records();
        Self::build_over(&fake.config(), records, fake, images)
    }

    fn build_over(
        config: &TartConfig,
        records: Arc<BaseRecords>,
        fake: &Fake,
        images: ImageConfig,
    ) -> (Store, TartProvider) {
        let source = RegistryDir { home: fake.home() };
        let store = TartImageStore::new(config.clone(), images, records.clone(), source)
            .expect("a valid image configuration");
        let provider = TartProvider::new(config.clone(), records);
        (store, provider)
    }

    /// The fake, whose bases stay.
    #[cfg(target_os = "linux")]
    pub fn into_fake(self) -> Fake {
        self.fake
    }

    fn registry(&self) -> PathBuf {
        self.fake.home().join("registry")
    }

    /// Publishes a synthetic Tart image of `guest` derived from `content`: a config, an NVRAM
    /// and two disk chunks, the registry serving the part `damage` names altered. Returns the
    /// manifest's digest; the manifest is served at it and at `:latest`, or at `serve_at`.
    fn publish_image(
        &self,
        content: &[u8],
        guest: GuestOs,
        damage: Damage,
        serve_at: Option<&ImageDigest>,
    ) -> ImageDigest {
        let os = match guest {
            GuestOs::Macos => "darwin",
            GuestOs::Linux => "linux",
        };
        let config = serde_json::to_vec(&json!({
            "version": 1, "os": os, "arch": "arm64",
            "macAddress": "0e:aa:00:00:00:01", "image": sha256_hex(content),
        }))
        .expect("config");
        let nvram = [b"nvram:".as_slice(), content].concat();
        let chunks = [
            [b"chunk-1:".as_slice(), content].concat(),
            [b"chunk-2:".as_slice(), content].concat(),
        ];
        std::fs::create_dir_all(self.registry().join("blobs")).expect("registry");
        let blob = |digest: &str, bytes: &[u8]| {
            std::fs::write(self.registry().join("blobs").join(encoded(digest)), bytes)
                .expect("blob");
        };
        let served = |part: Damage, bytes: &[u8]| {
            if damage == part {
                [bytes, b"!"].concat()
            } else {
                bytes.to_vec()
            }
        };
        // Tart's order: the config, the disk chunks, the NVRAM last.
        let mut layers = Vec::new();
        let whole = |media: &str, bytes: &[u8], part: Damage| {
            let digest = format!("sha256:{}", sha256_hex(bytes));
            blob(&digest, &served(part, bytes));
            json!({"mediaType": media, "digest": digest, "size": bytes.len()})
        };
        layers.push(whole(CONFIG_LAYER, &config, Damage::Config));
        let nvram_layer = whole(NVRAM_LAYER, &nvram, Damage::Nvram);
        let disk_media = if damage == Damage::DiskV1 {
            "application/vnd.cirruslabs.tart.disk.v1"
        } else {
            DISK_V2_LAYER
        };
        for chunk in &chunks {
            // The layer digest stands for the compressed blob; the fake stores chunks
            // uncompressed, so only the uncompressed digest can match what it serves.
            let compressed = format!(
                "sha256:{}",
                sha256_hex(&[b"lz4:", chunk.as_slice()].concat())
            );
            blob(&compressed, &served(Damage::Chunk, chunk));
            layers.push(json!({
                "mediaType": disk_media, "digest": compressed, "size": chunk.len() + 4,
                "annotations": {
                    UNCOMPRESSED_SIZE: chunk.len().to_string(),
                    UNCOMPRESSED_DIGEST: format!("sha256:{}", sha256_hex(chunk)),
                },
            }));
        }
        layers.push(nvram_layer);
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": MANIFEST_V1,
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                       "digest": format!("sha256:{}", "0".repeat(64)), "size": 0},
            "layers": layers,
        }))
        .expect("manifest");
        let digest = serve_at.cloned().unwrap_or_else(|| digest_of(&manifest));
        for reference in [
            format!("{REPOSITORY}@{digest}"),
            format!("{REPOSITORY}:latest"),
        ] {
            std::fs::write(self.registry().join(encoded(&reference)), &manifest).expect("serve");
        }
        digest
    }

    fn invocations(&self) -> Vec<Vec<String>> {
        self.fake.events("invoke").iter().map(argv).collect()
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
    }

    /// Publishes, pulls and materialises an image; its base.
    fn ready_base(&self, runtime: &tokio::runtime::Runtime, content: &[u8]) -> BaseName {
        let digest = self.publish_image(content, GuestOs::Macos, Damage::None, None);
        let base = base_name(&digest, RUNNER).expect("a base name");
        runtime.block_on(async {
            self.store.pull(&digest).await.expect("pull");
            self.store
                .materialise(&digest, &base, RUNNER)
                .await
                .expect("materialise");
        });
        base
    }

    fn entry(&self, name: &str) -> Option<BaseEntry> {
        self.fake
            .records()
            .read()
            .expect("a readable registry")
            .bases
            .get(name)
            .cloned()
    }

    /// Rewrites the registry entry of `name`, as a crash at another state would have left it.
    fn crashed_at(&self, name: &str, change: impl FnOnce(&mut BaseEntry)) {
        self.fake
            .records()
            .update(|record| record.bases.get_mut(name).map(change))
            .expect("a writable registry")
            .expect("an entry");
    }

    /// The disk the registry holds for the clone `vm`, for whichever incarnation it was read.
    fn disk_recorded(&self, vm: &OwnedVmName) -> Option<u64> {
        let record = self.fake.records().read().expect("a readable registry");
        let name = vm.to_string();
        record
            .bases
            .values()
            .find_map(|entry| entry.clone_disks.get(&name))
            .or_else(|| record.former_clone_disks.get(&name))
            .map(|disk| disk.disk_bytes)
    }

    fn pulls(&self) -> usize {
        self.fetched().len()
    }

    fn fail_listings(&self) {
        self.fake.faults(
            "[[rule]]\nid = \"no-list\"\ncommand = \"list\"\naction = \"fail_before_effect\"\n",
        );
    }
}

impl ImageWorld for ImageTartWorld {
    type Store = Store;

    fn store(&self) -> &Store {
        &self.store
    }

    fn restart(&mut self) {
        (self.store, self.provider) = Self::build_with(&self.fake, self.images.clone());
    }

    fn repository(&self) -> String {
        REPOSITORY.to_owned()
    }

    fn runner(&self) -> String {
        RUNNER.to_owned()
    }

    fn publish(&self, content: &[u8], guest: GuestOs) -> ImageDigest {
        self.publish_image(content, guest, Damage::None, None)
    }

    fn disk_bytes(&self, content: &[u8]) -> u64 {
        // Two disk chunks, `chunk-1:` and `chunk-2:` each before the content.
        u64::try_from(2 * (content.len() + 8)).expect("a small image")
    }

    fn publish_drifted(&self, content: &[u8], claimed: &[u8]) -> ImageDigest {
        // The registry serves `content`'s manifest at the digest of `claimed`'s.
        let claimed_digest = self.publish_image(claimed, GuestOs::Macos, Damage::None, None);
        self.publish_image(content, GuestOs::Macos, Damage::None, Some(&claimed_digest))
    }

    fn fetched(&self) -> Vec<String> {
        self.invocations()
            .into_iter()
            .filter(|args| args.first().map(String::as_str) == Some("pull"))
            .filter_map(|args| args.get(1).cloned())
            .collect()
    }

    fn slow_next_fetch(&self) {
        self.fake.faults(
            "[[rule]]\nid = \"slow-pull\"\ncommand = \"pull\"\ntimes = 1\ndelay_ms = 500\n",
        );
    }

    fn installs(&self, base: &BaseName) -> Vec<String> {
        self.invocations()
            .into_iter()
            .filter(|args| {
                args.len() == 6 && args[..4] == ["exec", base.as_str(), LAUNCHER, "install-runner"]
            })
            .map(|args| args[4].clone())
            .collect()
    }

    fn shipped_launcher(&self) -> String {
        self.images.launchers[&RunnerPlatform::OsxArm64]
            .sha256()
            .to_owned()
    }

    fn launcher_in(&self, base: &BaseName) -> Option<String> {
        let guest = self.fake.home().join("guests").join(base.as_str());
        let file = std::fs::read(guest.join(&LAUNCHER[1..])).ok()?;
        Some(sha256_hex(&file))
    }

    fn ship_another_launcher(&mut self) {
        self.images.launchers = launchers(2);
        self.restart();
    }

    fn exists(&self, name: &str) -> Option<bool> {
        self.fake.exists(name)
    }

    fn seed_foreign(&self, name: &str) {
        assert!(self.fake.tart(&["create", name]).status.success());
    }

    async fn clone_from(&self, base: &BaseName, vm: &OwnedVmName) -> Result<(), VmError> {
        self.provider.clone_vm(base, vm).await.map(drop)
    }

    fn remove(&self, name: &str) {
        if self.fake.exists(name) == Some(true) {
            let _stopped = self.fake.tart(&["stop", name, "--timeout", "1"]);
        }
        assert!(self.fake.tart(&["delete", name]).status.success());
    }

    fn change_identity(&self, name: &str) {
        assert!(
            self.fake
                .tart(&["set", name, "--random-mac"])
                .status
                .success()
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The contract, one test per case

#[test]
fn should_fetch_only_the_digest_reference_when_pulling() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::PullByDigest);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_refuse_definite_when_the_registry_serves_another_manifest() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::PullRefusesDrift);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_refuse_definite_when_the_registry_does_not_hold_the_digest() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::PullUnknownRefused);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_pull_once_when_two_pulls_of_one_digest_overlap() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::PullSingleFlight);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_materialise_the_base_once_with_its_runner_when_the_image_is_pulled() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::MaterialiseBase);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_refuse_definite_when_the_base_is_misnamed_or_the_runner_unpinned() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::MaterialiseRefusesMisnamed);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_refuse_definite_when_the_image_is_not_pulled() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::MaterialiseNeedsPulledImage);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_leave_a_foreign_vm_when_it_already_has_the_base_name() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::MaterialiseRefusesForeignName);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_evict_an_unreferenced_base_and_answer_done_when_it_is_gone() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::EvictUnreferenced);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_refuse_to_evict_a_base_when_a_live_clone_references_it() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::EvictRefusesReferenced);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_refuse_to_evict_a_base_when_this_deployment_did_not_make_it() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::EvictRefusesForeign);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_refuse_to_evict_a_base_when_its_instance_id_differs_from_the_record() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::EvictRefusesIdentityMismatch);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_keep_ownership_of_its_bases_when_the_daemon_restarts() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::RestartKeepsOwnership);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_list_a_linux_base_as_linux_when_its_image_is_linux() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::LinuxBaseListedAsLinux);

    // then
    assert_eq!(outcome, Ok(()));
}

// ---------------------------------------------------------------------------------------------
// Pull verification

#[test]
fn should_refuse_without_running_tart_when_the_registry_serves_another_manifest() {
    // given
    let world = ImageTartWorld::new();
    let digest = world.publish_drifted(b"served", b"claimed");

    // when
    let pulled = ImageTartWorld::runtime().block_on(world.store.pull(&digest));

    // then
    assert_eq!(pulled, Err(VmError::Definite));
    assert_eq!(
        world.pulls(),
        0,
        "no tart pull for a manifest that is not the digest's"
    );
}

#[test]
fn should_fetch_nothing_when_the_image_is_already_pulled_and_unchanged() {
    // given: an image pulled and verified, then a registry that no longer answers
    let world = ImageTartWorld::new();
    let digest = world.publish(b"kept", GuestOs::Macos);
    let rt = ImageTartWorld::runtime();
    let first = rt.block_on(world.store.pull(&digest));
    std::fs::rename(world.registry(), world.fake.home().join("registry-gone"))
        .expect("the registry moved away");

    // when: the same pull again (a directive issued again after its outcome was not applied)
    let again = rt.block_on(world.store.pull(&digest));

    // then: done without a manifest fetch or a second `tart pull`
    assert_eq!(first, Ok(()));
    assert_eq!(again, Ok(()));
    assert_eq!(world.pulls(), 1);
}

#[test]
fn should_never_read_the_cached_manifest_when_verifying_an_image() {
    // given: Tart 2.41.1 caches the manifest as served (2.28.0 re-serialized it); neither copy
    // is checked against the digest, so the store must not depend on it
    let world = ImageTartWorld::new();
    let digest = world.publish_image(b"cached", GuestOs::Macos, Damage::None, None);
    let raw = std::fs::read(
        world
            .registry()
            .join(encoded(&format!("{REPOSITORY}@{digest}"))),
    )
    .expect("raw");
    let runtime = ImageTartWorld::runtime();
    let cached = world
        .fake
        .home()
        .join("cache/OCIs")
        .join(REPOSITORY)
        .join(digest.as_str())
        .join("manifest.json");

    // when
    let pulled = runtime.block_on(world.store.pull(&digest));
    let as_served = std::fs::read(&cached).expect("cached");
    std::fs::write(&cached, b"{\"schemaVersion\": 2, \"layers\": []}").expect("rewrite");
    let listing = runtime.block_on(world.store.list()).expect("a listing");

    // then
    assert_eq!(pulled, Ok(()));
    assert_eq!(as_served, raw, "2.41.1 caches the bytes it was served");
    assert!(
        listing.images.contains(&digest),
        "the cached copy is not read"
    );
}

#[test]
fn should_delete_pull_once_more_then_refuse_when_a_file_does_not_match_its_descriptor() {
    for damage in [Damage::Config, Damage::Nvram, Damage::Chunk] {
        // given
        let world = ImageTartWorld::new();
        let digest = world.publish_image(b"damaged", GuestOs::Macos, damage, None);
        let runtime = ImageTartWorld::runtime();

        // when
        let pulled = runtime.block_on(world.store.pull(&digest));

        // then
        assert_eq!(pulled, Err(VmError::Definite), "{damage:?}");
        assert_eq!(world.pulls(), 2, "{damage:?}: one pull and one retry");
        let listing = runtime.block_on(world.store.list()).expect("a listing");
        assert!(!listing.images.contains(&digest), "{damage:?}");
        let deletes = world
            .invocations()
            .into_iter()
            .filter(|args| args[0] == "delete")
            .count();
        assert_eq!(deletes, 2, "{damage:?}: each failed entry deleted");
    }
}

#[test]
fn should_accept_the_content_when_only_the_compressed_layer_digest_is_not_checked() {
    // given: every chunk the fake serves differs from its (stand-in) compressed digest, and
    // matches its uncompressed digest; re-checking compressed blobs is a stated follow-up.
    let world = ImageTartWorld::new();
    let digest = world.publish_image(b"compressed", GuestOs::Macos, Damage::None, None);

    // when
    let pulled = ImageTartWorld::runtime().block_on(world.store.pull(&digest));

    // then
    assert_eq!(pulled, Ok(()));
}

#[test]
fn should_refuse_before_pulling_when_the_image_has_a_disk_v1_layer() {
    // given
    let world = ImageTartWorld::new();
    let digest = world.publish_image(b"v1", GuestOs::Macos, Damage::DiskV1, None);

    // when
    let pulled = ImageTartWorld::runtime().block_on(world.store.pull(&digest));

    // then
    assert_eq!(pulled, Err(VmError::Definite));
    assert_eq!(world.pulls(), 0);
}

// ---------------------------------------------------------------------------------------------
// The build and its crash points

#[test]
fn should_clone_set_its_mac_boot_once_install_and_stop_when_materialising() {
    // given
    let world = ImageTartWorld::new();
    let digest = world.publish(b"{\"image\":\"argv\"}", GuestOs::Macos);
    let base = base_name(&digest, RUNNER).expect("a base name");
    let runtime = ImageTartWorld::runtime();
    runtime.block_on(world.store.pull(&digest)).expect("pull");
    let before = world.invocations().len();

    // when
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

    // then
    assert_eq!(made, Ok(()));
    let name = base.as_str();
    let reference = format!("{REPOSITORY}@{digest}");
    let effects: Vec<Vec<String>> = world
        .invocations()
        .into_iter()
        .skip(before)
        .filter(|args| !matches!(args[0].as_str(), "get" | "list" | "--version"))
        // the launcher's own commands are `inject`'s
        .filter(|args| args[0] != "exec" || args.contains(&"install-runner".to_owned()))
        .collect();
    let expected: Vec<Vec<String>> = [
        vec!["clone", reference.as_str(), name],
        vec!["set", name, "--random-mac"],
        vec!["run", name, "--no-graphics"],
        vec![
            "exec",
            name,
            LAUNCHER,
            "install-runner",
            RUNNER,
            RUNNER_SHA256,
        ],
        vec!["stop", name, "--timeout", "2"],
    ]
    .into_iter()
    .map(|args| args.into_iter().map(str::to_owned).collect())
    .collect();
    assert_eq!(effects, expected);
    assert!(
        world.fake.events("signal").is_empty(),
        "no signal to tart run"
    );
    let entry = world.entry(name).expect("an entry");
    assert_eq!(entry.state, BaseState::Ready);
    assert_eq!(entry.source_digest, digest);
    assert_eq!(entry.runner_sha256, RUNNER_SHA256);
    assert_eq!(entry.tart_version, "2.41.1");
    assert_eq!(entry.deployment_id, "deployment-under-test");
    assert_eq!(entry.base_id.len(), 32);
    assert_ne!(Some(entry.base_id.clone()), entry.vm_mac);
    assert!(entry.final_fingerprint.is_some() && entry.vm_file_identity.is_some());
    assert!(
        !world.fake.shims().join(name).exists(),
        "the base's shim directory is removed"
    );
}

#[test]
fn should_pick_the_pin_of_the_image_guest_when_a_version_has_one_per_platform() {
    // given: a Linux image, a store pinning both packages, and one pinning only osx-arm64
    let world = ImageTartWorld::new();
    let digest = world.publish(b"{\"image\":\"linux pin\"}", GuestOs::Linux);
    let base = base_name(&digest, RUNNER).expect("a base name");
    let runtime = ImageTartWorld::runtime();
    runtime.block_on(world.store.pull(&digest)).expect("pull");
    let mac_only = ImageTartWorld::pinned(BTreeMap::from([(
        RunnerPlatform::OsxArm64,
        RUNNER_SHA256.to_owned(),
    )]));
    let other = mac_only.publish(b"{\"image\":\"linux pin\"}", GuestOs::Linux);
    runtime.block_on(mac_only.store.pull(&other)).expect("pull");

    // when
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));
    let refused = runtime.block_on(mac_only.store.materialise(&other, &base, RUNNER));

    // then
    assert_eq!(made, Ok(()));
    let installs: Vec<Vec<String>> = world
        .invocations()
        .into_iter()
        .filter(|args| args.get(3).map(String::as_str) == Some("install-runner"))
        .collect();
    assert_eq!(installs.len(), 1);
    assert_eq!(installs[0][5], LINUX_RUNNER_SHA256);
    let entry = world.entry(base.as_str()).expect("an entry");
    assert_eq!(entry.runner_sha256, LINUX_RUNNER_SHA256);
    assert_eq!(refused, Err(VmError::Definite));
    assert_eq!(mac_only.exists(base.as_str()), None, "nothing created");
    assert!(mac_only.entry(base.as_str()).is_none());
    assert!(mac_only.installs(&base).is_empty());
}

#[test]
fn should_rebuild_when_a_crash_left_the_base_reserved_and_absent() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let digest = world.publish(b"reserved", GuestOs::Macos);
    let base = base_name(&digest, RUNNER).expect("a base name");
    runtime.block_on(world.store.pull(&digest)).expect("pull");
    let mut entry = crate::support::ready_entry(&world.fake.home(), base.as_str(), "");
    (entry.state, entry.source_digest, entry.vm_mac) = (BaseState::Reserved, digest.clone(), None);
    world
        .fake
        .records()
        .update(|record| record.bases.insert(base.to_string(), entry))
        .expect("a writable registry");

    // when
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

    // then
    assert_eq!(made, Ok(()));
    assert_eq!(
        world.entry(base.as_str()).map(|e| e.state),
        Some(BaseState::Ready)
    );
}

#[test]
fn should_preserve_and_quarantine_when_a_crash_left_a_clone_without_its_mac() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"cloning");
    world.crashed_at(base.as_str(), |entry| {
        entry.state = BaseState::Cloning;
        entry.vm_mac = None;
        entry.vm_file_identity = None;
        entry.final_fingerprint = None;
    });
    let digest = world.entry(base.as_str()).expect("an entry").source_digest;

    // when
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));
    let evicted = runtime.block_on(world.store.evict(&base));
    let cloned = runtime.block_on(world.provider.clone_vm(&base, &vm(1)));

    // then
    assert_eq!(
        (made, evicted),
        (Err(VmError::Definite), Err(VmError::Definite))
    );
    assert_eq!(cloned, Err(VmError::Definite));
    let entry = world.entry(base.as_str()).expect("an entry");
    assert_eq!(
        (entry.state, entry.quarantine.as_deref()),
        (BaseState::Quarantined, Some("clone_unproven"))
    );
    assert_eq!(world.exists(base.as_str()), Some(false), "preserved");
}

#[test]
fn should_retry_when_a_crash_left_the_base_cloning_and_absent() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"cloning-absent");
    let digest = world.entry(base.as_str()).expect("an entry").source_digest;
    world.remove(base.as_str());
    world.crashed_at(base.as_str(), |entry| entry.state = BaseState::Cloning);

    // when
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

    // then
    assert_eq!(made, Ok(()));
    assert_eq!(world.installs(&base).len(), 2);
}

#[test]
fn should_delete_and_rebuild_when_a_crash_left_a_proven_base_customizing_or_verifying() {
    for state in [BaseState::Customizing, BaseState::Verifying] {
        // given
        let world = ImageTartWorld::new();
        let runtime = ImageTartWorld::runtime();
        let base = world.ready_base(&runtime, b"customizing");
        let first = world.entry(base.as_str()).expect("an entry");
        world.crashed_at(base.as_str(), |entry| entry.state = state);
        let listing = runtime.block_on(world.store.list()).expect("a listing");

        // when
        let made = runtime.block_on(world.store.materialise(&first.source_digest, &base, RUNNER));

        // then
        assert!(
            !listing.bases.contains_key(&base),
            "{state:?} is never listed"
        );
        assert_eq!(made, Ok(()), "{state:?}");
        let rebuilt = world.entry(base.as_str()).expect("an entry");
        assert_eq!(rebuilt.state, BaseState::Ready);
        assert_ne!(rebuilt.base_id, first.base_id, "{state:?}: another base");
        assert_eq!(world.installs(&base).len(), 2);
    }
}

#[test]
fn should_delete_a_half_built_base_when_its_record_is_set_aside() {
    // given: a base left half built in a folder that is not the one in use any more
    let world = ImageTartWorld::new();
    enter_a_session(&world.fake.home());
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"former-half-built");
    let ready = world.ready_base(&runtime, b"former-ready");
    world.crashed_at(base.as_str(), |entry| entry.state = BaseState::Customizing);
    let records = world.fake.records();
    let (former, now) = ("a".repeat(32), "b".repeat(32));
    for id in [&former, &now] {
        records
            .use_home(Some(id), &world.fake.home())
            .expect("switched");
    }
    let aside = Arc::new(records.of_home(&former).expect("its record"));
    let (store, _provider) = ImageTartWorld::build_over(
        &world.fake.config(),
        Arc::clone(&aside),
        &world.fake,
        world.images.clone(),
    );
    let unsettled = store.has_unsettled();

    // when
    let settled = runtime.block_on(store.settle_bases());

    // then: the half-built one is gone, the Ready one kept
    assert_eq!((unsettled, settled), (true, Ok(())));
    let kept = aside.read().expect("a readable record").bases;
    assert_eq!(kept.keys().collect::<Vec<_>>(), [ready.as_str()]);
    assert_eq!(
        (
            world.exists(base.as_str()),
            world.exists(ready.as_str()).is_some()
        ),
        (None, true)
    );
    assert!(!store.has_unsettled());
}

#[test]
fn should_leave_a_base_alone_when_another_state_folder_made_the_one_of_that_name() {
    // given: a half-built base of a folder left behind, deleted by hand there, and one of the
    // same name since built in that folder by a mayfly with another state folder
    let world = ImageTartWorld::new();
    enter_a_session(&world.fake.home());
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"two-mayflys");
    let digest = world.entry(base.as_str()).expect("an entry").source_digest;
    world.crashed_at(base.as_str(), |entry| entry.state = BaseState::Customizing);
    let records = world.fake.records();
    let (former, now) = ("a".repeat(32), "b".repeat(32));
    for id in [&former, &now] {
        records
            .use_home(Some(id), &world.fake.home())
            .expect("switched");
    }
    world.remove(base.as_str());
    let other_state = tempfile::tempdir().expect("another state folder");
    let theirs = Arc::new(BaseRecords::open(other_state.path().join("bases.json")));
    let (other, _provider) = ImageTartWorld::build_over(
        &world.fake.config(),
        Arc::clone(&theirs),
        &world.fake,
        world.images.clone(),
    );
    runtime.block_on(async {
        other.pull(&digest).await.expect("their pull");
        other
            .materialise(&digest, &base, RUNNER)
            .await
            .expect("their base");
    });
    let their_entry = theirs.read().expect("their record").bases;
    let aside = Arc::new(records.of_home(&former).expect("its record"));
    let (store, _provider) = ImageTartWorld::build_over(
        &world.fake.config(),
        Arc::clone(&aside),
        &world.fake,
        world.images.clone(),
    );

    // when
    let settled = runtime.block_on(store.settle_bases());

    // then: theirs is there and recorded as it was; the stale record is left to the operator
    assert_eq!(settled, Ok(()));
    assert!(world.exists(base.as_str()).is_some(), "their base");
    assert_eq!(theirs.read().expect("their record").bases, their_entry);
    let stale = aside.read().expect("the record").bases;
    assert_eq!(stale[base.as_str()].state, BaseState::Quarantined);
}

#[test]
fn should_settle_a_retiring_base_when_it_is_observed_gone_or_still_proven() {
    // given
    let world = ImageTartWorld::new();
    enter_a_session(&world.fake.home());
    let runtime = ImageTartWorld::runtime();
    let gone = world.ready_base(&runtime, b"retiring-gone");
    let kept = world.ready_base(&runtime, b"retiring-kept");
    world.remove(gone.as_str());
    for base in [&gone, &kept] {
        world.crashed_at(base.as_str(), |entry| entry.state = BaseState::Retiring);
    }

    // when
    let recovered = runtime.block_on(world.store.recover());

    // then
    assert_eq!(recovered, Ok(()));
    assert_eq!(
        (world.entry(gone.as_str()), world.entry(kept.as_str())),
        (None, None)
    );
    assert_eq!(
        world.exists(kept.as_str()),
        None,
        "a proven retiring base is deleted"
    );
}

#[test]
fn should_make_nothing_yet_when_another_folders_vm_holds_the_bases_shim() {
    // given: a pulled image, and the shim directory of its base's name locked, as while a VM of
    // that name runs from another `TART_HOME`
    let world = ImageTartWorld::new();
    let digest = world.publish(b"held", GuestOs::Macos);
    let base = base_name(&digest, RUNNER).expect("a base name");
    let runtime = ImageTartWorld::runtime();
    runtime
        .block_on(world.store.pull(&digest))
        .expect("the pull");
    let dir = world.fake.shims().join(base.as_str());
    std::fs::create_dir_all(&dir).expect("the shim directory");
    let lock = std::fs::File::create(dir.join("shim.lock")).expect("the lock file");
    lock.try_lock().expect("locked");
    let make = || runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

    // when
    let held = make();
    let left = (world.exists(base.as_str()), world.entry(base.as_str()));
    drop(lock);
    let made = make();

    // then
    assert_eq!(held, Err(VmError::Busy));
    assert_eq!(left, (None, None), "nothing was made");
    assert_eq!(made, Ok(()));
}

#[test]
fn should_refuse_a_base_when_another_digest_already_holds_its_twelve_digit_name() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"collision");
    let other = world.publish(b"another", GuestOs::Macos);
    runtime.block_on(world.store.pull(&other)).expect("pull");
    world.crashed_at(base.as_str(), |entry| entry.source_digest = other.clone());
    let digest = world.publish(b"collision", GuestOs::Macos);

    // when
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

    // then
    assert_eq!(made, Err(VmError::Definite));
}

// ---------------------------------------------------------------------------------------------
// Clone and evict proofs

#[test]
fn should_quarantine_and_refuse_a_clone_when_the_base_disk_changed_after_it_was_verified() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"tampered");
    let disk = world
        .fake
        .home()
        .join("vms")
        .join(base.as_str())
        .join("disk.img");
    let mut bytes = std::fs::read(&disk).expect("disk");
    bytes.push(0);
    std::fs::write(&disk, bytes).expect("modify the disk in place");

    // when
    let listing = runtime.block_on(world.store.list()).expect("a listing");
    let cloned = runtime.block_on(world.provider.clone_vm(&base, &vm(1)));

    // then
    assert!(!listing.bases.contains_key(&base));
    assert_eq!(cloned, Err(VmError::Definite));
    assert_eq!(world.exists(&vm(1).to_string()), None);
    let entry = world.entry(base.as_str()).expect("an entry");
    assert_eq!(
        (entry.state, entry.quarantine.as_deref()),
        (BaseState::Quarantined, Some("integrity_changed"))
    );
}

#[test]
fn should_refuse_a_look_alike_with_the_same_name_and_mac_when_cloning_or_evicting() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"look-alike");
    let mac = world.fake.mac(base.as_str());
    world.remove(base.as_str());
    world.seed_foreign(base.as_str());
    let record = world
        .fake
        .home()
        .join("vms")
        .join(format!("{}.json", base.as_str()));
    let mut forged: Value =
        serde_json::from_slice(&std::fs::read(&record).expect("vm")).expect("json");
    forged["mac"] = Value::from(mac.clone());
    std::fs::write(&record, serde_json::to_vec(&forged).expect("json")).expect("forge the MAC");
    assert_eq!(world.fake.mac(base.as_str()), mac);

    // when
    let listing = runtime.block_on(world.store.list()).expect("a listing");
    let cloned = runtime.block_on(world.provider.clone_vm(&base, &vm(1)));
    let evicted = runtime.block_on(world.store.evict(&base));

    // then
    assert!(!listing.bases.contains_key(&base));
    assert_eq!(
        (cloned, evicted),
        (Err(VmError::Definite), Err(VmError::Definite))
    );
    assert_eq!(
        world.exists(base.as_str()),
        Some(false),
        "the look-alike is left"
    );
}

#[test]
fn should_let_exactly_one_win_when_a_clone_and_an_eviction_of_one_base_race() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"race");

    // when
    let clone = vm(1);
    let (cloned, evicted) = runtime.block_on(async {
        tokio::join!(
            world.provider.clone_vm(&base, &clone),
            world.store.evict(&base)
        )
    });

    // then
    match (cloned, evicted) {
        (Ok(_), Err(VmError::Definite)) => {
            assert_eq!(
                world.exists(base.as_str()),
                Some(false),
                "the referenced base stays"
            );
        }
        (Err(VmError::Definite), Ok(())) => {
            assert_eq!(
                world.exists(&vm(1).to_string()),
                None,
                "no clone of an evicted base"
            );
        }
        other => panic!("both or neither won: {other:?}"),
    }
}

#[test]
fn should_block_eviction_when_a_clone_intent_is_unresolved_and_its_vm_exists() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"intent");
    let clone = vm(1).to_string();
    assert!(
        world
            .fake
            .tart(&["clone", base.as_str(), &clone])
            .status
            .success()
    );
    world.crashed_at(base.as_str(), |entry| {
        entry.clones.insert(clone.clone(), None);
    });

    // when
    let evicted = runtime.block_on(world.store.evict(&base));

    // then
    assert_eq!(evicted, Err(VmError::Definite));
    assert_eq!(world.exists(base.as_str()), Some(false));
}

#[test]
fn should_refuse_eviction_and_reservation_when_the_listing_is_incomplete() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"incomplete");
    let digest = world.publish(b"incomplete-2", GuestOs::Macos);
    let other = base_name(&digest, RUNNER).expect("a base name");
    runtime.block_on(world.store.pull(&digest)).expect("pull");
    world.fail_listings();

    // when
    let evicted = runtime.block_on(world.store.evict(&base));
    let made = runtime.block_on(world.store.materialise(&digest, &other, RUNNER));

    // then
    assert_eq!(
        (evicted, made),
        (Err(VmError::Definite), Err(VmError::Definite))
    );
    assert_eq!(world.exists(base.as_str()), Some(false));
    assert_eq!(world.exists(other.as_str()), None);
}

#[test]
fn should_evict_a_base_whose_only_clone_was_made_outside_mayfly_when_lineage_is_unknown() {
    // given: the limit ADR 0087 states: Tart keeps no clone lineage, so a clone nobody
    // recorded is invisible to eviction (and keeps its own copy-on-write data).
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"lineage");
    assert!(
        world
            .fake
            .tart(&["clone", base.as_str(), "outside-clone"])
            .status
            .success()
    );

    // when
    let evicted = runtime.block_on(world.store.evict(&base));

    // then
    assert_eq!(evicted, Ok(()));
    assert_eq!(
        world.exists("outside-clone"),
        Some(false),
        "the outside clone is untouched"
    );
}

// ---------------------------------------------------------------------------------------------
// The registry and the trust boundary

#[test]
fn should_own_nothing_and_rediscover_nothing_when_the_registry_is_lost() {
    // given
    let mut world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"lost");
    let digest = world.entry(base.as_str()).expect("an entry").source_digest;
    std::fs::remove_file(world.fake.records().path()).expect("lose the registry");
    world.restart();

    // when
    let listing = runtime.block_on(world.store.list()).expect("a listing");
    let cloned = runtime.block_on(world.provider.clone_vm(&base, &vm(1)));
    let evicted = runtime.block_on(world.store.evict(&base));
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

    // then
    assert!(listing.bases.is_empty());
    assert_eq!(
        (cloned, evicted, made),
        (
            Err(VmError::Definite),
            Err(VmError::Definite),
            Err(VmError::Definite)
        )
    );
    assert_eq!(
        world.exists(base.as_str()),
        Some(false),
        "never deleted by name"
    );
}

#[test]
fn should_refuse_everything_when_the_registry_is_corrupt() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"corrupt");
    std::fs::write(world.fake.records().path(), b"{\"v\":1,").expect("corrupt the registry");

    // when
    let listed = runtime.block_on(world.store.list());
    let cloned = runtime.block_on(world.provider.clone_vm(&base, &vm(1)));
    let evicted = runtime.block_on(world.store.evict(&base));

    // then
    assert_eq!(listed, Err(VmError::Definite));
    assert_eq!(
        (cloned, evicted),
        (Err(VmError::Definite), Err(VmError::Definite))
    );
    assert_eq!(world.exists(base.as_str()), Some(false));
}

fn store_over(home: &Path, state: &Path) -> Result<Store, ConfigError> {
    let config = crate::support::config(home, &state.join("shims"));
    let records = std::sync::Arc::new(mayfly_adapter_tart::BaseRecords::open(
        state.join("bases.json"),
    ));
    TartImageStore::new(
        config,
        image_config(),
        records,
        RegistryDir {
            home: home.to_path_buf(),
        },
    )
}

fn private_dir(path: &Path, mode: u32) {
    std::fs::create_dir_all(path).expect("dir");
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))
        .expect("mode");
}

#[test]
fn should_refuse_to_start_when_tart_home_or_an_ancestor_lets_others_swap_it() {
    // given: the boundary of ADR 0087. Tart names VMs, so a writer to TART_HOME could swap a
    // directory between a check and the effect; the start-up check refuses any layout where
    // anyone but root and the daemon's user could. A link the daemon's user owns in its own
    // directory is followed (only they could change it); TART_HOME itself is never a link.
    let root = LinkedDir::new();
    let state = root.path().join("state");
    private_dir(&state, 0o700);
    let open_home = root.path().join("open-home");
    private_dir(&open_home, 0o755);
    let shared = root.path().join("shared");
    private_dir(&shared, 0o777);
    let under_shared = shared.join("home");
    private_dir(&under_shared, 0o700);
    let sticky = root.path().join("sticky");
    private_dir(&sticky, 0o1777);
    let under_sticky = sticky.join("home");
    private_dir(&under_sticky, 0o700);
    let target = root.path().join("target");
    private_dir(&target, 0o700);
    let linked = root.path().join("linked");
    std::os::unix::fs::symlink(&target, &linked).expect("symlink");
    let real_parent = root.path().join("real-parent");
    private_dir(&real_parent.join("home"), 0o700);
    let linked_parent = root.path().join("linked-parent");
    std::os::unix::fs::symlink(&real_parent, &linked_parent).expect("symlink");

    // when
    let judged = [
        store_over(&open_home, &state).err(),
        store_over(&under_shared, &state).err(),
        store_over(&under_sticky, &state).err(),
        store_over(&linked, &state).err(),
        store_over(&linked_parent.join("home"), &state).err(),
        store_over(&root.path().join("target/../target"), &state).err(),
        store_over(&target, &state).err(),
    ];

    // then
    assert_eq!(
        judged,
        [
            Some(ConfigError::UnsafeLayout(UnsafeLayout::OpenToOthers(
                open_home
            ))),
            Some(ConfigError::UnsafeLayout(UnsafeLayout::UnsafeAncestor(
                shared
            ))),
            None,
            Some(ConfigError::UnsafeLayout(UnsafeLayout::Symlink(linked))),
            None,
            Some(ConfigError::UnsafeLayout(UnsafeLayout::NotADirectory(
                root.path().join("target/../target")
            ))),
            None,
        ]
    );
    assert!(verify::check_private(&state).is_ok());
}

#[test]
fn should_follow_only_trusted_links_when_checking_a_private_directory() {
    // given: links on the way to TART_HOME as macOS has them (root's `/var -> private/var` in
    // root's `0755` `/`) and as someone else could plant them
    let root = LinkedDir::new();
    let base = root.path();
    let link = |target: &Path, at: &Path| std::os::unix::fs::symlink(target, at).expect("link");
    let system = base.join("system");
    private_dir(&system, 0o755);
    private_dir(&base.join("private"), 0o755);
    private_dir(&base.join("private/var"), 0o755);
    private_dir(&base.join("private/var/home"), 0o700);
    let private_var = base.join("private/var");
    link(&private_var, &system.join("var"));
    link(Path::new("../private/var"), &system.join("var-up"));
    let shared = base.join("shared");
    private_dir(&shared, 0o777);
    link(&private_var, &shared.join("var"));
    let sticky = base.join("sticky");
    private_dir(&sticky, 0o1777);
    link(&private_var, &sticky.join("var"));
    let open = base.join("open");
    private_dir(&open, 0o777);
    private_dir(&open.join("deep"), 0o755);
    private_dir(&open.join("deep/home"), 0o700);
    link(&open.join("deep"), &system.join("through-open"));
    link(Path::new("loop-b"), &system.join("loop-a"));
    link(Path::new("loop-a"), &system.join("loop-b"));
    link(&private_var.join("home"), &system.join("home-link"));
    // as root, a link handed to another user; nobody else can give a link away, so as any other
    // user the link stays the daemon's own and is followed
    let foreign = system.join("foreign");
    link(&private_var, &foreign);
    let as_root = rustix::process::geteuid().is_root();
    if as_root {
        std::os::unix::fs::lchown(&foreign, Some(65534), Some(65534)).expect("lchown");
    }

    // when
    let judged = [
        verify::check_private(&system.join("var/home")),
        verify::check_private(&system.join("var-up/home")),
        verify::check_private(&shared.join("var/home")),
        verify::check_private(&sticky.join("var/home")),
        verify::check_private(&system.join("through-open/home")),
        verify::check_private(&system.join("home-link")),
        verify::check_private(&foreign.join("home")),
    ];
    let looped = verify::check_private(&system.join("loop-a/home"));
    let registry = verify::check_path(&system.join("var/home/state"));

    // then
    let open_resolved = std::fs::canonicalize(&open).expect("canonical");
    assert_eq!(
        judged,
        [
            Ok(()),
            Err(UnsafeLayout::Symlink(system.join("var-up"))),
            Err(UnsafeLayout::UnsafeAncestor(shared)),
            Ok(()),
            Err(UnsafeLayout::UnsafeAncestor(open_resolved)),
            Err(UnsafeLayout::Symlink(system.join("home-link"))),
            if as_root {
                Err(UnsafeLayout::Symlink(foreign))
            } else {
                Ok(())
            },
        ]
    );
    assert!(
        matches!(looped, Err(UnsafeLayout::Symlink(_))),
        "{looped:?}"
    );
    assert_eq!(registry, Ok(()));
}

#[test]
fn should_refuse_a_tart_home_owned_by_another_user_when_starting() {
    // given: as root, a private directory handed to another user; as any other user, the root
    // directory, which root owns
    let root = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
    let foreign = root.path().join("foreign-home");
    private_dir(&foreign, 0o700);
    let owned_by_other = if rustix::process::geteuid().is_root() {
        std::os::unix::fs::chown(&foreign, Some(65534), Some(65534)).expect("chown");
        foreign
    } else {
        PathBuf::from("/")
    };

    // when
    let judged = verify::check_private(&owned_by_other);

    // then
    assert_eq!(judged, Err(UnsafeLayout::OwnedByOther(owned_by_other)));
}

#[test]
fn should_never_evict_a_quarantined_base_when_its_identity_still_holds() {
    // given: a disk modified in place keeps the base's file identity; the clone that finds it
    // changed quarantines it
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"quarantined");
    let disk = world
        .fake
        .home()
        .join("vms")
        .join(base.as_str())
        .join("disk.img");
    let mut bytes = std::fs::read(&disk).expect("disk");
    bytes[0] ^= 1;
    std::fs::write(&disk, bytes).expect("modify the disk in place");
    let cloned = runtime.block_on(world.provider.clone_vm(&base, &vm(1)));
    let entry = world.entry(base.as_str()).expect("an entry");
    assert_eq!(
        (cloned, entry.state),
        (Err(VmError::Definite), BaseState::Quarantined)
    );

    // when
    let evicted = runtime.block_on(world.store.evict(&base));
    let recovered = runtime.block_on(world.store.recover());

    // then
    assert_eq!((evicted, recovered), (Err(VmError::Definite), Ok(())));
    assert_eq!(
        world.exists(base.as_str()),
        Some(false),
        "never deleted automatically"
    );
    assert_eq!(
        world.entry(base.as_str()).map(|e| e.state),
        Some(BaseState::Quarantined)
    );
}

#[test]
fn should_stop_delete_and_rebuild_when_a_crash_left_the_base_booted() {
    // given: the daemon died while the base ran for its install; its `tart run` still runs
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"booted");
    let first = world.entry(base.as_str()).expect("an entry");
    let mut run = cleared(crate::support::sibling("tart"))
        .env("TART_HOME", world.fake.home())
        .args(["run", base.as_str(), "--no-graphics"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("tart run");
    let up = world.fake.tart(&["ip", base.as_str(), "--wait", "30"]);
    assert!(up.status.success(), "the base runs");
    world.crashed_at(base.as_str(), |entry| entry.state = BaseState::Customizing);

    // when
    let made = runtime.block_on(world.store.materialise(&first.source_digest, &base, RUNNER));
    let ended = run.wait().expect("the run ends");

    // then
    assert_eq!(made, Ok(()));
    assert!(
        ended.code().is_some(),
        "ended by tart stop, not by a signal"
    );
    assert!(
        world.fake.events("signal").is_empty(),
        "no signal to tart run"
    );
    let rebuilt = world.entry(base.as_str()).expect("an entry");
    assert_eq!(rebuilt.state, BaseState::Ready);
    assert_ne!(rebuilt.base_id, first.base_id);
    let stops = world
        .invocations()
        .into_iter()
        .filter(|args| args[0] == "stop" && args[1] == base.as_str())
        .count();
    assert_eq!(
        stops, 3,
        "the first build's stop, the crashed run's by tart stop, the rebuild's"
    );
}

#[test]
fn should_delete_both_entries_when_tart_links_the_digest_to_another_manifest() {
    // given
    let world = ImageTartWorld::new();
    let (a, b) = world.swapped_images();
    let runtime = ImageTartWorld::runtime();

    // when
    let pulled = runtime.block_on(world.store.pull(&a));

    // then
    assert_eq!(pulled, Err(VmError::Definite));
    assert_eq!(world.pulls(), 2);
    let cache = world.fake.home().join("cache/OCIs").join(REPOSITORY);
    for digest in [&a, &b] {
        let entry = cache.join(digest.as_str());
        assert!(
            !entry.exists() && !entry.is_symlink(),
            "{digest} left in the cache"
        );
    }
    let listed = world.fake.tart(&["list", "--source", "oci", "-q"]);
    assert!(
        listed.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&listed.stdout)
    );
}

#[test]
fn should_keep_a_quarantined_entry_when_its_vm_is_gone_and_eviction_is_asked() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"quarantined-gone");
    world.crashed_at(base.as_str(), |entry| {
        entry.state = BaseState::Quarantined;
        entry.quarantine = Some("integrity_changed".to_owned());
    });
    world.remove(base.as_str());

    // when
    let evicted = runtime.block_on(world.store.evict(&base));

    // then
    assert_eq!(evicted, Err(VmError::Definite));
    assert_eq!(
        world.entry(base.as_str()).map(|e| e.state),
        Some(BaseState::Quarantined),
        "only an operator resolves a quarantine"
    );
}

#[test]
fn should_not_retire_a_base_when_a_recorded_clone_of_it_is_still_listed() {
    // given: a crash left a base that has a live recorded clone in a build state
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"dependent");
    let digest = world.entry(base.as_str()).expect("an entry").source_digest;
    runtime
        .block_on(world.provider.clone_vm(&base, &vm(1)))
        .expect("clone");
    world.crashed_at(base.as_str(), |entry| entry.state = BaseState::Verifying);

    // when
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

    // then
    assert!(made.is_err(), "{made:?}");
    assert_eq!(world.exists(base.as_str()), Some(false), "the base stays");
    assert_eq!(
        world.exists(&vm(1).to_string()),
        Some(false),
        "its clone stays"
    );
}

#[test]
fn should_build_the_base_again_when_its_vm_is_gone() {
    // given: a host that has entered a session, as one that builds bases has
    let world = || {
        let world = ImageTartWorld::new();
        enter_a_session(&world.fake.home());
        world
    };

    // when
    let outcome = check_case(&world, ImageCase::RebuildsGoneBase);

    // then
    assert_eq!(outcome, Ok(()));
}

/// A base with one running clone, its VM then removed: the world, the runtime, the digest, the
/// base and the clone's recorded disk.
fn base_gone_under_a_clone() -> (
    ImageTartWorld,
    tokio::runtime::Runtime,
    ImageDigest,
    BaseName,
) {
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    // a host that builds bases has entered a session
    enter_a_session(&world.fake.home());
    let digest = world.publish(b"{\"image\":1}", GuestOs::Macos);
    let base = base_name(&digest, RUNNER).expect("a base name");
    runtime.block_on(async {
        world.store.pull(&digest).await.expect("pull");
        world
            .store
            .materialise(&digest, &base, RUNNER)
            .await
            .expect("materialise");
        world.clone_from(&base, &vm(1)).await.expect("clone");
    });
    assert!(world.disk_recorded(&vm(1)).is_some());
    world.remove(base.as_str());
    (world, runtime, digest, base)
}

#[test]
fn should_keep_a_clones_disk_when_its_base_is_built_again_and_evicted() {
    // given
    let (world, runtime, digest, base) = base_gone_under_a_clone();
    let disk = world.disk_recorded(&vm(1));

    // when: built again, an eviction refused for a new clone, then one that succeeds
    let rebuilt = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));
    let after_rebuild = world.disk_recorded(&vm(1));
    let refused = runtime.block_on(async {
        world.clone_from(&base, &vm(2)).await.expect("clone");
        world.store.evict(&base).await
    });
    let after_refusal = world.disk_recorded(&vm(1));
    world.remove(&vm(2).to_string());
    let evicted = runtime.block_on(world.store.evict(&base));

    // then: kept while Tart lists the clone, dropped for the one that is gone
    assert_eq!(rebuilt, Ok(()));
    assert_eq!(refused, Err(VmError::Definite));
    assert_eq!(evicted, Ok(()));
    assert_eq!((after_rebuild, after_refusal), (disk, disk));
    assert_eq!(world.disk_recorded(&vm(1)), disk);
    assert_eq!(world.disk_recorded(&vm(2)), None);
    // and once the old clone is gone too, the next eviction drops its disk
    world.remove(&vm(1).to_string());
    let again = runtime.block_on(async {
        world.store.materialise(&digest, &base, RUNNER).await?;
        world.store.evict(&base).await
    });
    assert_eq!(again, Ok(()));
    assert_eq!(world.disk_recorded(&vm(1)), None);
}

#[test]
fn should_keep_a_clones_disk_when_building_its_base_again_fails() {
    // given
    let (world, runtime, digest, base) = base_gone_under_a_clone();
    let disk = world.disk_recorded(&vm(1));
    world.fake.faults(
        "[[rule]]\nid = \"no-clone\"\ncommand = \"clone\"\naction = \"fail_before_effect\"\n",
    );

    // when
    let rebuilt = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

    // then
    assert!(rebuilt.is_err(), "{rebuilt:?}");
    assert_eq!(world.disk_recorded(&vm(1)), disk);
}

#[test]
fn should_keep_the_record_of_a_gone_base_when_the_vms_folder_is_a_link() {
    // given: what a link to a disk that is not mounted looks like to a listing
    let (world, runtime, digest, base) = base_gone_under_a_clone();
    let vms = world.fake.home().join("vms");
    let moved = world.fake.home().join("vms-elsewhere");
    std::fs::rename(&vms, &moved).expect("move");
    std::os::unix::fs::symlink(&moved, &vms).expect("link");
    let entry = world.entry(base.as_str());

    // when
    let rebuilt = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

    // then
    assert_eq!(rebuilt, Err(VmError::Definite));
    assert_eq!(world.entry(base.as_str()), entry);
}

#[test]
fn should_keep_the_record_of_a_gone_base_when_it_is_evicted_or_recovered_behind_a_link() {
    // given: a base that is gone as far as a listing tells, `vms` being a link
    let (world, runtime, digest, base) = base_gone_under_a_clone();
    let vms = world.fake.home().join("vms");
    let moved = world.fake.home().join("vms-elsewhere");
    std::fs::rename(&vms, &moved).expect("move");
    std::os::unix::fs::symlink(&moved, &vms).expect("link");

    // when
    let evicted = runtime.block_on(world.store.evict(&base));
    let kept = world.entry(base.as_str());
    world.crashed_at(base.as_str(), |entry| entry.state = BaseState::Verifying);
    let recovered = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

    // then
    assert_eq!(evicted, Err(VmError::Definite));
    assert!(kept.is_some());
    assert_eq!(recovered, Err(VmError::Definite));
    let state = world.entry(base.as_str()).map(|e| e.state);
    assert_eq!(state, Some(BaseState::Verifying));
}

#[test]
fn should_drop_the_disks_of_gone_clones_when_a_gone_base_is_evicted_or_built_again() {
    for rebuild in [false, true] {
        // given: the base and its clone both gone
        let (world, runtime, digest, base) = base_gone_under_a_clone();
        world.remove(&vm(1).to_string());

        // when
        let done = runtime.block_on(async {
            if rebuild {
                world.store.materialise(&digest, &base, RUNNER).await
            } else {
                world.store.evict(&base).await
            }
        });

        // then
        assert_eq!(done, Ok(()), "rebuild {rebuild}");
        assert_eq!(world.disk_recorded(&vm(1)), None, "rebuild {rebuild}");
    }
}

#[test]
fn should_name_the_link_when_vms_or_cache_is_one() {
    for sub in ["vms", "cache"] {
        // given: a private home whose subfolder is a link to another folder
        let root = LinkedDir::new();
        let home = root.path().join("home");
        private_dir(&home, 0o700);
        let elsewhere = root.path().join("elsewhere");
        private_dir(&elsewhere, 0o700);
        std::os::unix::fs::symlink(&elsewhere, home.join(sub)).expect("link");

        // when
        let checked = verify::check_private(&home);

        // then
        assert_eq!(checked, Err(UnsafeLayout::Symlink(home.join(sub))));
    }
}

/// The epoch floor file the daemon writes in `home` at its first session.
fn enter_a_session(home: &Path) {
    std::fs::write(home.join(FLOOR_FILE_NAME), r#"{"v":1,"epoch":1}"#).expect("the floor");
}

#[test]
fn should_build_the_base_again_when_the_home_moved_to_an_empty_folder() {
    // given: a base in the old home, and a new, empty one with the same registry
    let (world, runtime, digest, base) = base_gone_under_a_clone();
    let disk = world.disk_recorded(&vm(1));
    let dir = world.fake.dir.path();
    let new_home = dir.join("new-home");
    private_dir(&new_home, 0o700);
    let _leash = mayfly_testkit_shared::world::leash(&new_home).expect("the leash");
    copy_tree(&world.registry(), &new_home.join("registry"));
    // the fake's guests there are what they were in the old home: they have no launcher yet
    let guests = "guest.toml";
    std::fs::copy(world.fake.home().join(guests), new_home.join(guests)).expect(guests);
    let store = store_over(&new_home, &dir.join("state")).expect("a store");

    // when: the image is pulled, which makes no `vms`, and the base is materialised
    runtime.block_on(store.pull(&digest)).expect("pull");
    enter_a_session(&new_home);
    let made_vms = new_home.join("vms").exists();
    let built = runtime.block_on(store.materialise(&digest, &base, RUNNER));

    // then: the old home's clone keeps its recorded disk
    assert!(!made_vms);
    assert_eq!(built, Ok(()));
    assert_eq!(world.disk_recorded(&vm(1)), disk);
}

#[test]
fn should_build_the_base_again_when_vms_is_missing_beside_the_floor_file() {
    for rebuild in [false, true] {
        // given: `vms` removed by hand in the home that held the base
        let (world, runtime, digest, base) = base_gone_under_a_clone();
        let disk = world.disk_recorded(&vm(1));
        std::fs::remove_dir_all(world.fake.home().join("vms")).expect("vms");
        enter_a_session(&world.fake.home());

        // when
        let done = runtime.block_on(async {
            if rebuild {
                world.store.materialise(&digest, &base, RUNNER).await
            } else {
                world.store.evict(&base).await
            }
        });

        // then: nothing says which clones are gone, so their disks stay recorded
        assert_eq!(done, Ok(()), "rebuild {rebuild}");
        assert_eq!(world.disk_recorded(&vm(1)), disk, "rebuild {rebuild}");
    }
}

#[test]
fn should_keep_the_record_when_there_is_no_readable_floor_file() {
    for (floor, vms) in [
        (None, false),
        (Some("not a floor"), false),
        (None, true),
        (Some("not a floor"), true),
    ] {
        // given: as an unmounted disk, with or without a `vms` made in the bare folder, or a
        // damaged home would leave it
        let (world, runtime, digest, base) = base_gone_under_a_clone();
        let file = world.fake.home().join(FLOOR_FILE_NAME);
        std::fs::remove_file(&file).expect("the floor");
        if let Some(text) = floor {
            std::fs::write(&file, text).expect("the floor");
        }
        if !vms {
            std::fs::remove_dir_all(world.fake.home().join("vms")).expect("vms");
        }

        // when
        let evicted = runtime.block_on(world.store.evict(&base));
        let built = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

        // then
        assert_eq!(
            (evicted, built),
            (Err(VmError::Definite), Err(VmError::Definite)),
            "{floor:?}, vms {vms}"
        );
        assert!(world.entry(base.as_str()).is_some(), "{floor:?}, vms {vms}");
    }
}

#[test]
fn should_keep_a_half_built_bases_record_when_it_vanishes_without_a_floor_file() {
    for marked in [false, true] {
        // given: the base's VM goes while it is built, as with a disk lost mid-build: at the
        // second command in the guest, as the first is asked again until its time is up
        let world = ImageTartWorld::new();
        let runtime = ImageTartWorld::runtime();
        if marked {
            enter_a_session(&world.fake.home());
        }
        let digest = world.publish(b"{\"image\":1}", GuestOs::Macos);
        let base = base_name(&digest, RUNNER).expect("a base name");
        runtime.block_on(world.store.pull(&digest)).expect("pull");
        world.fake.faults(&format!(
            "[[rule]]\nid = \"lost\"\ncommand = \"exec\"\nvm = \"{base}\"\n\
             action = \"vanish_before_effect\"\nskip = 1\ntimes = 1\n",
            base = base.as_str()
        ));

        // when
        let built = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));

        // then
        assert!(built.is_err(), "{built:?}");
        assert_eq!(world.entry(base.as_str()).is_none(), marked, "{marked}");
    }
}

#[test]
fn should_keep_a_gone_clones_disk_when_two_homes_have_one_id() {
    // given: a base whose clone is no longer listed here, and a copy of the home listed too
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    enter_a_session(&world.fake.home());
    let digest = world.publish(b"{\"image\":1}", GuestOs::Macos);
    let base = base_name(&digest, RUNNER).expect("a base name");
    runtime.block_on(async {
        world.store.pull(&digest).await.expect("pull");
        world
            .store
            .materialise(&digest, &base, RUNNER)
            .await
            .expect("materialise");
        world.clone_from(&base, &vm(1)).await.expect("clone");
    });
    world.remove(&vm(1).to_string());
    let records = world.fake.records();
    let store = TartImageStore::new(
        world.fake.config(),
        world.images.clone(),
        records.clone(),
        RegistryDir {
            home: world.fake.home(),
        },
    )
    .expect("a valid image configuration");
    let one_id = |path: PathBuf| Home {
        id: Some("0000000000000000000000000000000c".to_owned()),
        provider: TartProvider::new(config(&path, &world.fake.shims()), records.clone()),
    };
    let _homes = Homes::new(
        one_id(world.fake.home()),
        vec![one_id(world.fake.dir.path().join("copy"))],
    );

    // when
    let evicted = runtime.block_on(store.evict(&base));

    // then
    assert_eq!(evicted, Ok(()));
    assert!(world.disk_recorded(&vm(1)).is_some());
}

#[test]
fn should_forget_a_gone_clones_disk_only_when_the_floor_file_reads() {
    for marked in [false, true] {
        // given: a base whose clone is no longer listed
        let world = ImageTartWorld::new();
        let runtime = ImageTartWorld::runtime();
        if marked {
            enter_a_session(&world.fake.home());
        }
        let digest = world.publish(b"{\"image\":1}", GuestOs::Macos);
        let base = base_name(&digest, RUNNER).expect("a base name");
        runtime.block_on(async {
            world.store.pull(&digest).await.expect("pull");
            world
                .store
                .materialise(&digest, &base, RUNNER)
                .await
                .expect("materialise");
            world.clone_from(&base, &vm(1)).await.expect("clone");
        });
        world.remove(&vm(1).to_string());

        // when
        let evicted = runtime.block_on(world.store.evict(&base));

        // then
        assert_eq!(evicted, Ok(()), "{marked}");
        assert_eq!(world.disk_recorded(&vm(1)).is_none(), marked, "{marked}");
    }
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("dir");
    for entry in std::fs::read_dir(from).expect("a folder") {
        let entry = entry.expect("an entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("its type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy");
        }
    }
}

#[test]
fn should_create_nothing_when_the_registry_directory_would_sit_under_an_unsafe_ancestor() {
    // given
    let root = LinkedDir::new();
    let home = root.path().join("home");
    private_dir(&home, 0o700);
    let shared = root.path().join("shared");
    private_dir(&shared, 0o777);
    let state = shared.join("state");

    // when
    let built = store_over(&home, &state).err();

    // then
    assert_eq!(
        built,
        Some(ConfigError::UnsafeLayout(UnsafeLayout::UnsafeAncestor(
            shared
        )))
    );
    assert!(!state.exists(), "checked before it was created");
}
