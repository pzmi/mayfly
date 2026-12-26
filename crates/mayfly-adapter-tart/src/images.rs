//! `TartImageStore`: the `ImageStore` port over the `tart` CLI (plan §8.1, domain-model §9.3,
//! ADR 0039, ADR 0087).
//!
//! - **pull**: by digest only (`<repository>@<digest>`, built from an [`ImageDigest`], which no
//!   tag parses as). One pull per digest at a time (single flight). Before Tart runs, the raw
//!   manifest is fetched independently ([`ManifestSource`]) and its exact bytes are checked
//!   against the digest; its layout must be Tart's disk v2 in Tart's order (disk v1, ASIF and
//!   unknown layers are refused, [`verify::layout`]). After `tart pull`, the cache entry (a
//!   directory, never a symlink: Tart links a requested digest to the entry of whatever manifest
//!   it was served, with an absolute link) must hold `config.json` and `nvram.bin` matching their
//!   descriptors and a `disk.img` whose every chunk hashes to its uncompressed digest. The cached
//!   `manifest.json` is never read: it is whatever Tart was served (pinned by
//!   `tests/tart/images.rs::should_never_read_the_cached_manifest_when_verifying_an_image`). A
//!   failed check deletes the entry and pulls once more, then refuses `Definite`.
//!   Compressed blobs are not re-checked (their content is, through the uncompressed digests).
//!   A digest already verified, whose cache entry is unchanged and whose kept manifest still
//!   hashes to it, is done before anything is fetched, so a pull issued again after an unknown
//!   outcome costs no registry request (DP-08;
//!   `tests/tart/images.rs::should_fetch_nothing_when_the_image_is_already_pulled_and_unchanged`).
//! - **materialise**: the base's name must be the one the digest and runner version give, the
//!   runner must have a pinned checksum, the image must be verified and unchanged, and Tart must
//!   not list the name (a complete listing). Then the registry ([`crate::bases`]) takes each
//!   state before its step: `Reserved`, `Cloning` (`tart clone <reference> <base>`), `Customizing`
//!   (its own MAC by `tart set --random-mac` and its file identity; the fresh clone's files
//!   verified again before the first boot; one boot under the shim, ADR 0037; mayfly's
//!   launcher put in, [`crate::inject`]; the runner
//!   installed and checked through `tart exec <base> <launcher> install-runner <version>
//!   <sha256>`, ADR 0038, ADR 0082; `tart stop`), `Verifying` (stopped), `Ready` (with its final
//!   fingerprint). A failure with the identity proven retires and deletes the base and answers
//!   `Definite`; a clone that cannot be proven is quarantined, never deleted. The one VM name a
//!   `Ready` record may be built over is one a complete listing no longer shows, with
//!   `TART_HOME/vms` a directory of its own that reads: the VM was deleted, or left in another
//!   home. The new entry replaces the old base's proof, so the old base, were it found again, is
//!   quarantined rather than used. The disks of its clones stay on record (ADR 0087's amendment).
//! - **evict**: a `Ready` base whose recorded identity (file identity and MAC) holds, that is
//!   stopped and that no recorded clone or unresolved clone intent Tart still lists depends on,
//!   under the admission lock: `Retiring`, then `tart delete <base>`. A quarantined base is never
//!   deleted, whatever its identity; a name the registry does not hold is never deleted; a
//!   recorded base a complete listing no longer shows is done. Absence is always read from a
//!   complete `tart list`, never a per-name `tart get`.
//! - **measure**: the raw manifest fetched by digest ([`ManifestSource`]), checked against the
//!   digest and read as Tart's disk v2 layout, gives the disk the image reconstructs to (the
//!   chunks' uncompressed sizes, [`Layout::disk_bytes`]); nothing is pulled or kept.
//! - **list**: the verified, unchanged images, and only the `Ready` bases that pass the clone
//!   proof ([`crate::proof::ready_for_clone`]), with their guest; each with its disk, read from
//!   the manifest kept at its pull (a manifest that no longer reads leaves its size unknown). Any other `mfb-*` VM is counted
//!   by the ledger from the inventory, in full (DP-06F), so every base is counted once.
//! - **recover**: crash recovery by observation, per base, from what a crash at each state
//!   leaves (ADR 0087's crash table; a base left booted is stopped with `tart stop` before it is
//!   retired); run before each materialisation and eviction of a base, and by composition at
//!   start-up for all of them. Hashing runs on Tokio's blocking pool.
//!
//! - **a process of an earlier run**: a killed `mayflyd` leaves its `tart` calls running. Each that
//!   changes an image or a base holds a lock of it as long as it lives ([`crate::locks`]); until
//!   it ends, whatever is asked of that image or base is answered `Busy`, recovery included, with
//!   nothing done, and [`ImageStore::left_open`] names it (CP-26; pinned by
//!   `tests/tart/images/leftover.rs::should_do_nothing_to_a_base_when_a_process_of_an_earlier_run_works_on_it`).
//!
//! Every `tart` child is the runner's (argv only, cleared environment plus the allowlist, own
//! process group, deadline, bounded output). Pinned by the `ImageStore` contract and the fault
//! cases over `mayfly-fake-tart` (`tests/tart/images.rs`); real Tart's pull by digest, cache
//! layout, `tart exec` in a booted base and the launcher's `install-runner` are confirmed in the
//! hardware lane (HW-01).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mayfly_data::{
    Ambiguity, BaseName, GuestOs, ImageListing, ImageStore, MeasuredDisks, OpenEffect, OpenTarget,
    Shim, StaleReason, VmError,
};
use mayfly_domain::ImageDigest;
use serde::Deserialize;
use tokio::sync::Mutex as AsyncMutex;

use crate::bases::{
    BaseEntry, BaseRecords, BaseState, ImageEntry, RECIPE_VERSION, Record, Signature,
    SignaturePolicy, SignatureResult, random_id,
};
use crate::config::TartConfig;
use crate::floor::FloorFile;
use crate::guest::LAUNCHER;
use crate::inject::{GuestLauncher, install_launcher};
use crate::locks::{Held, NotTaken};
use crate::oci::{ManifestSource, RegistryManifests, matches};
use crate::process::blocking::blocking;
use crate::process::runner::Stdin;
use crate::process::vm_shim::ShimTarget;
use crate::proof::{self, NotCloneable, identity_holds, ready_for_clone, vm_dir};
use crate::provider::{TartProvider, after_effect, effect_failed};
use crate::tart::{CallError, TartCli};
use crate::verify::{self, FileStamp, Layout, UnsafeLayout};

/// The most bytes of the launcher's `install-runner` answer kept.
const ANSWER_LIMIT: usize = 4096;

/// How many times a pull is tried before it is refused: once, and once more after the entry
/// that failed its check is deleted.
const PULL_TRIES: usize = 2;

/// Each image call's own deadline beyond the Tart adapter's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDeadlines {
    /// One `tart pull`.
    pub pull: Duration,
    /// mayfly's launcher put into a booted base: from the boot until it answers, the wait for the
    /// guest's agent included.
    pub launcher: Duration,
    /// The launcher's `install-runner` in a booted base.
    pub install: Duration,
    /// The grace a booted base's guest gets from `tart stop`.
    pub halt: Duration,
}

/// A pull or a materialisation that failed: at which step, what that means, and whether a limit ran
/// out there. What it means can be `Definite` all the same: a base is known not to be there once a
/// complete listing no longer names it, whatever ended its making. So the log says both, in
/// `image_not_pulled` and `base_not_made`. Pinned by
/// `tests/tart/images/hangs.rs::should_say_that_no_base_is_there_only_when_that_was_seen` and
/// `tests/tart/images/hangs.rs::should_say_that_the_pull_ran_out_of_time_when_it_hangs`.
struct Failed {
    step: &'static str,
    err: VmError,
    timed_out: bool,
    /// Why what was made could not be shown to be gone, when that failed too.
    clean_up: Option<NotGone>,
}

/// The step at which a base's removal stopped, and whether a limit ran out there. The base may
/// still be there, and its record is kept.
#[derive(Clone, Copy)]
struct NotGone {
    step: &'static str,
    timed_out: bool,
}

impl NotGone {
    /// The removal stopped at `step`, and no limit ran out.
    const fn at(step: &'static str) -> Self {
        Self {
            step,
            timed_out: false,
        }
    }

    /// Tart's call at `step` failed.
    fn call(step: &'static str, err: &CallError) -> Self {
        Self {
            step,
            timed_out: matches!(err, CallError::TimedOut),
        }
    }
}

impl Failed {
    /// An effect of `step` failed.
    fn at(step: &'static str) -> impl Fn(VmError) -> Self {
        move |err| Self {
            step,
            err,
            timed_out: err == VmError::Ambiguous(Ambiguity::Deadline),
            clean_up: None,
        }
    }

    /// Tart did not answer a question before anything was made.
    fn read(err: &CallError) -> Self {
        Self {
            step: "look",
            err: VmError::Definite,
            timed_out: matches!(err, CallError::TimedOut),
            clean_up: None,
        }
    }

    /// What was made may still be there: the answer is ambiguous, however definite the failure of
    /// the step was.
    fn left(self, clean_up: NotGone) -> Self {
        let err = match self.err {
            VmError::Ambiguous(_) => self.err,
            _ => VmError::Ambiguous(Ambiguity::ProcessLost),
        };
        Self {
            err,
            clean_up: Some(clean_up),
            ..self
        }
    }
}

impl From<VmError> for Failed {
    /// Refused before anything was made.
    fn from(err: VmError) -> Self {
        Self::at("check")(err)
    }
}

/// The image store's configuration beside the Tart adapter's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageConfig {
    /// The OCI repository images are pulled from by digest (`ghcr.io/acme/runner-macos`):
    /// no tag, no digest, no scheme.
    pub repository: String,
    /// The pinned runner packages: version (`X.Y.Z`), then the platform each package is built
    /// for, to that package's SHA-256 (64 lowercase hex digits), which the launcher checks before
    /// it installs. The runner ships one package per platform, so a version is pinned per
    /// platform; the base's guest OS (from the image's `config.json`) selects the pin. A version,
    /// or a platform of it, not here is never installed (HW-01X). Pinned by
    /// `tests/tart/images.rs::should_pick_the_pin_of_the_image_guest_when_a_version_has_one_per_platform`.
    pub runners: BTreeMap<String, BTreeMap<RunnerPlatform, String>>,
    /// The launcher mayfly ships for each guest OS, put into every base of that guest (ADR 0097).
    /// `mayflyd` refuses to start without one for a platform it pins a runner for, so only a test
    /// has a guest without an entry: that guest keeps the launcher its image brought, and its base
    /// records none.
    /// Pinned by
    /// `tests/tart/images/inject.rs::should_keep_the_images_own_launcher_when_none_is_shipped_for_its_guest`.
    pub launchers: BTreeMap<RunnerPlatform, GuestLauncher>,
    /// The time between two tries to reach the guest's agent of a base that boots.
    pub agent_poll: Duration,
    /// This deployment's id, recorded on every base it makes.
    pub deployment_id: String,
    /// The repository's signature policy (the pools' strictest, composed by RT-02).
    pub signature: SignaturePolicy,
    /// Each call's deadline.
    pub deadlines: ImageDeadlines,
}

/// The platform a runner package is built for: the runner's own release names
/// (`actions-runner-<platform>-<version>.tar.gz`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RunnerPlatform {
    /// `linux-arm64`: a Linux guest on Apple silicon.
    LinuxArm64,
    /// `osx-arm64`: a macOS guest on Apple silicon.
    OsxArm64,
}

impl RunnerPlatform {
    /// The release's spelling (`linux-arm64`, `osx-arm64`), the config's key.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxArm64 => "linux-arm64",
            Self::OsxArm64 => "osx-arm64",
        }
    }

    /// The platform spelled `text`, if it is one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [Self::LinuxArm64, Self::OsxArm64]
            .into_iter()
            .find(|p| p.as_str() == text)
    }

    /// `version → platform name → checksum` (the configuration's spelling) as the store's
    /// pins; a name that is not a platform is dropped (the configuration refused it already).
    /// Pinned by `tests::should_round_trip_each_platform_when_it_is_spelled_as_the_release_does`.
    #[must_use]
    pub fn pin_table(
        named: &BTreeMap<String, BTreeMap<String, String>>,
    ) -> BTreeMap<String, BTreeMap<Self, String>> {
        named
            .iter()
            .map(|(version, pins)| {
                let pins = pins
                    .iter()
                    .filter_map(|(name, sha)| Self::parse(name).map(|p| (p, sha.clone())))
                    .collect();
                (version.clone(), pins)
            })
            .collect()
    }

    /// The package a guest of `guest` runs (mayfly hosts are Apple silicon).
    #[must_use]
    pub const fn for_guest(guest: GuestOs) -> Self {
        match guest {
            GuestOs::Linux => Self::LinuxArm64,
            GuestOs::Macos => Self::OsxArm64,
        }
    }
}

/// The architecture Tart's `config.json` names, when it names one: Tart reads none as `arm64`.
#[must_use]
pub fn config_arch(raw: &[u8]) -> Option<String> {
    let config: serde_json::Value = serde_json::from_slice(raw).ok()?;
    config.get("arch")?.as_str().map(str::to_owned)
}

/// The guest OS Tart's `config.json` names (`"os": "darwin"` or `"linux"`).
#[must_use]
pub fn config_guest(raw: &[u8]) -> Option<GuestOs> {
    let config: serde_json::Value = serde_json::from_slice(raw).ok()?;
    match config.get("os")?.as_str()? {
        "darwin" => Some(GuestOs::Macos),
        "linux" => Some(GuestOs::Linux),
        _ => None,
    }
}

/// A configuration the store refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// The repository is not a bare `host/path` (a tag, a digest, a scheme, an empty or dot
    /// component, or a character outside `[a-z0-9._-]` and the host's port).
    Repository,
    /// A runner version is not `X.Y.Z`, pins no platform, or a checksum is not 64 lowercase hex
    /// digits.
    Runner(String),
    /// The deployment id is empty.
    Deployment,
    /// `required` signatures: no verifier is built yet (SIG-01), so nothing could pass.
    SignaturesUnsupported,
    /// `TART_HOME` or the registry's directory is not private to the daemon's user.
    UnsafeLayout(UnsafeLayout),
}

fn version_numbers(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.');
    let mut out = [0; 3];
    for slot in &mut out {
        let part = parts.next()?;
        let canonical = !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'));
        if !canonical {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl ImageConfig {
    /// Checks the repository, the pinned runners, the deployment id and the signature policy.
    /// Pinned by
    /// `tests::should_refuse_a_repository_when_it_carries_a_tag_digest_or_scheme`.
    ///
    /// # Errors
    /// [`ConfigError`].
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut parts = self.repository.split('/');
        let host = parts.next().unwrap_or("");
        let host_ok = !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-:".contains(&b));
        let path: Vec<&str> = parts.collect();
        let path_ok = !path.is_empty()
            && path.iter().all(|p| {
                !p.is_empty()
                    && *p != "."
                    && *p != ".."
                    && p.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b)
                    })
            });
        if !(host_ok && path_ok) || host.starts_with(['.', ':']) || host.contains("..") {
            return Err(ConfigError::Repository);
        }
        for (version, pins) in &self.runners {
            if version_numbers(version).is_none()
                || pins.is_empty()
                || !pins.values().all(|sha| is_sha256(sha))
            {
                return Err(ConfigError::Runner(version.clone()));
            }
        }
        if self.deployment_id.is_empty() {
            return Err(ConfigError::Deployment);
        }
        if self.signature == SignaturePolicy::Required {
            return Err(ConfigError::SignaturesUnsupported);
        }
        Ok(())
    }
}

/// The base `digest` with runner `version` materialises to:
/// `mfb-<digest12>-r<major>-<minor>-<patch>` (domain-model §6.7, the control plane's
/// `image::base_name`). `None` when the version is not canonical `X.Y.Z`. Pinned by
/// `tests::should_name_the_base_by_digest_and_runner_version_when_the_version_is_canonical`.
#[must_use]
pub fn base_name(digest: &ImageDigest, version: &str) -> Option<BaseName> {
    let [major, minor, patch] = version_numbers(version)?;
    let hex = digest.as_str().strip_prefix("sha256:")?;
    BaseName::new(&format!("mfb-{}-r{major}-{minor}-{patch}", hex.get(..12)?)).ok()
}

#[derive(Deserialize)]
struct Installed {
    v: u32,
    runner_version: String,
}

/// The Tart `ImageStore`, reading raw manifests from `M`.
#[derive(Debug)]
pub struct TartImageStore<M = RegistryManifests> {
    tart: TartCli,
    booter: TartProvider,
    images: ImageConfig,
    bases: Arc<BaseRecords>,
    manifests: M,
    flights: Mutex<BTreeMap<ImageDigest, Arc<AsyncMutex<()>>>>,
}

/// The digest of the entry a cache link points to, read from the target's last component,
/// absolute or relative; `None` when the target leaves the link's own directory (the repository's
/// directory in Tart's OCI cache) or names no digest. Pinned by
/// `tests::should_read_the_linked_digest_when_the_link_stays_in_the_cache`.
fn linked_digest(link: &std::path::Path, target: &std::path::Path) -> Option<ImageDigest> {
    let dir = link.parent()?;
    let resolved = if target.is_absolute() {
        target.to_path_buf()
    } else {
        dir.join(target)
    };
    if resolved.parent() != Some(dir) {
        return None;
    }
    ImageDigest::new(resolved.file_name()?.to_str()?).ok()
}

/// Creates the registry's directory `0700` when missing, then checks it and `TART_HOME` are
/// private to the daemon's user (ADR 0087's start-up check).
fn check_layout(tart: &TartConfig, bases: &BaseRecords) -> Result<(), ConfigError> {
    verify::check_path(bases.dir()).map_err(ConfigError::UnsafeLayout)?;
    let created = DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(bases.dir());
    if created.is_err() {
        return Err(ConfigError::UnsafeLayout(UnsafeLayout::Unreadable(
            bases.dir().to_path_buf(),
        )));
    }
    verify::check_private(&tart.tart_home).map_err(ConfigError::UnsafeLayout)?;
    verify::check_private(bases.dir()).map_err(ConfigError::UnsafeLayout)
}

impl<M: ManifestSource> TartImageStore<M> {
    /// A store over `tart`'s configuration and `images`', recording what it makes in `bases`
    /// (the registry the provider clones from) and reading raw manifests from `manifests`.
    ///
    /// # Errors
    /// [`ConfigError`]: `images` does not validate, or the directories are not private.
    pub fn new(
        tart: TartConfig,
        images: ImageConfig,
        bases: Arc<BaseRecords>,
        manifests: M,
    ) -> Result<Self, ConfigError> {
        images.validate()?;
        check_layout(&tart, &bases)?;
        Ok(Self {
            tart: TartCli::new(tart.clone()),
            booter: TartProvider::new(tart, Arc::clone(&bases)),
            images,
            bases,
            manifests,
            flights: Mutex::new(BTreeMap::new()),
        })
    }

    fn reference(&self, digest: &ImageDigest) -> String {
        format!("{}@{digest}", self.images.repository)
    }

    fn home(&self) -> &std::path::Path {
        &self.tart.config().tart_home
    }

    /// Takes the lock of `on` for this run's calls, or says why nothing may be done to it now. A lock
    /// that cannot be used says nothing of the image, so the effect did not begin and is no refusal.
    async fn take(&self, on: OpenTarget) -> Result<Held, VmError> {
        self.bases.lock(&on).await.map_err(|why| match why {
            NotTaken::Busy => VmError::Busy,
            NotTaken::Unusable => VmError::Unseen,
        })
    }

    /// The one lock pulls of `digest` take, so only one runs at a time.
    fn flight(&self, digest: &ImageDigest) -> Arc<AsyncMutex<()>> {
        let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(flights.entry(digest.clone()).or_default())
    }

    /// Tart's OCI cache entry for `digest`.
    fn cache_dir(&self, digest: &ImageDigest) -> PathBuf {
        verify::cache_dir(self.home(), &self.images.repository, digest)
    }

    /// The stamps of a cache entry's files.
    fn cache_files(&self, digest: &ImageDigest) -> Option<[FileStamp; 3]> {
        verify::cache_stamps(self.home(), &self.images.repository, digest)
    }

    /// The disk of `digest` by the manifest kept at its pull, when it still hashes to the digest
    /// and reads.
    fn kept_disk(&self, digest: &ImageDigest) -> Option<u64> {
        let raw = self.bases.manifest(digest)?;
        verify::layout(&raw).ok().map(|layout| layout.disk_bytes())
    }

    /// Whether `digest` was verified and its cache entry is unchanged since.
    fn image_current(&self, record: &Record, digest: &ImageDigest) -> bool {
        record
            .images
            .get(digest)
            .is_some_and(|entry| self.cache_files(digest).as_ref() == Some(&entry.files))
    }

    /// The names Tart lists locally, or `Definite` when the listing is not complete.
    async fn local_names(&self) -> Result<BTreeSet<String>, VmError> {
        self.names().await.map_err(|_| VmError::Definite)
    }

    /// The names Tart lists locally.
    async fn names(&self) -> Result<BTreeSet<String>, CallError> {
        let listed = self.tart.list().await?;
        Ok(listed.into_iter().map(|entry| entry.name).collect())
    }

    /// [`Self::local_names`], and whether the listing ran out of time.
    async fn names_read(&self) -> Result<BTreeSet<String>, Failed> {
        self.names().await.map_err(|err| Failed::read(&err))
    }

    /// Whether the record of a base whose VM is not listed may be dropped: the home's epoch
    /// floor file reads, and `vms` reads or is missing. The file proves the disk is there: an
    /// unmounted one leaves a bare folder, where a `vms` may have been made, and [`FloorFile`]
    /// never makes the file again. A missing `vms` is then one not made yet (`tart pull` makes
    /// none) or removed. A new home has the file from its first session on. Says so when the
    /// record is kept. Pinned by
    /// `tests/tart/images.rs::should_build_the_base_again_when_the_home_moved_to_an_empty_folder`,
    /// `should_build_the_base_again_when_vms_is_missing_beside_the_floor_file` and
    /// `should_keep_the_record_when_there_is_no_readable_floor_file`.
    async fn may_forget(&self) -> bool {
        let reads = self.holds_vms().await;
        let marked = self.marked().await;
        let vms = self.home().join("vms");
        let looked = vms.clone();
        let missing = blocking(move || std::fs::symlink_metadata(looked).map(drop))
            .await
            .is_err_and(|e| e.is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound));
        let may = marked && (reads || missing);
        if !may {
            tracing::warn!(path = %vms.display(), floor_file = marked, "vms_folder_unusable");
        }
        may
    }

    /// Whether the home's epoch floor file reads.
    async fn marked(&self) -> bool {
        let home = self.home().to_path_buf();
        blocking(move || match FloorFile::in_home(&home).stored() {
            Ok(Some(_)) => Ok(()),
            Ok(None) | Err(_) => Err(()),
        })
        .await
        .is_ok()
    }

    /// Whether the clones a listing does not name are known to be gone, so their disks may be
    /// forgotten: `vms` reads and so does the floor file, the same proof a base's record needs.
    /// Pinned by
    /// `tests/tart/images.rs::should_forget_a_gone_clones_disk_only_when_the_floor_file_reads`.
    async fn may_prune(&self) -> bool {
        !self.bases.keeps_clone_disks() && self.holds_vms().await && self.marked().await
    }

    /// Whether `TART_HOME/vms` is a directory of its own that reads. A link to a disk that is
    /// not mounted makes Tart list nothing, which says nothing of a base behind it.
    async fn holds_vms(&self) -> bool {
        let vms = self.home().join("vms");
        blocking(move || {
            let own = std::fs::symlink_metadata(&vms).map_err(drop)?.is_dir();
            std::fs::read_dir(&vms).map_err(drop)?;
            own.then_some(()).ok_or(())
        })
        .await
        .is_ok()
    }

    /// Checks a freshly pulled cache entry against `layout`; its file stamps when it holds.
    async fn verify_cache(&self, digest: &ImageDigest, layout: &Layout) -> Option<[FileStamp; 3]> {
        let reference = self.reference(digest);
        let listed = self.tart.list_oci().await.ok()?;
        if listed.iter().all(|e| e.name != reference) {
            return None;
        }
        let dir = self.cache_dir(digest);
        let layout = layout.clone();
        blocking(move || verify::check_image(&dir, &layout, None))
            .await
            .ok()?;
        self.cache_files(digest)
    }

    /// Deletes the cache entry of `digest` that failed its check, and, when Tart linked it to
    /// the entry of another manifest (Tart's `VMStorageOCI.link` after a registry served another
    /// one),
    /// that entry too, by its own reference: nothing unverified stays in the cache. That one only
    /// when its lock is free now: otherwise it is another call's, and to wait for it here could be two
    /// pulls waiting for each other. An entry left so is listed only if its own pull was verified.
    /// Pinned by
    /// `tests/tart/images/leftover.rs::should_leave_the_linked_entry_when_a_process_works_on_it`.
    async fn discard_entry(&self, digest: &ImageDigest, lock: &Held) {
        let entry = self.cache_dir(digest);
        let linked = std::fs::read_link(&entry)
            .ok()
            .and_then(|target| linked_digest(&entry, &target))
            .filter(|other| other != digest);
        let tart = self.tart.under(lock);
        let _deleted = tart.delete(&self.reference(digest)).await;
        if let Some(other) = linked
            && let Ok(lock) = self.bases.try_lock(&OpenTarget::Image(other.clone()))
        {
            let tart = self.tart.under(&lock);
            let _deleted = tart.delete(&self.reference(&other)).await;
        }
    }

    /// Installs the runner into the booted `base` and checks the version it reports.
    async fn install(&self, base: &str, version: &str, sha256: &str) -> Result<(), VmError> {
        let answer = self
            .tart
            .exec(
                base,
                &[LAUNCHER, "install-runner", version, sha256],
                Stdin::Null,
                self.images.deadlines.install,
                ANSWER_LIMIT,
            )
            .await
            .map_err(|err| effect_failed(&err))?;
        match serde_json::from_slice::<Installed>(&answer) {
            Ok(installed) if installed.v == 1 && installed.runner_version == version => Ok(()),
            _ => Err(VmError::Definite),
        }
    }

    /// Why the Ready base `entry` is not what this mayfly would build now, if it is not. A guest
    /// mayfly ships no launcher for cannot be stale by one: there is nothing to replace it with.
    fn stale(&self, name: &str, entry: &BaseEntry) -> Option<StaleReason> {
        if entry.build_recipe_version != RECIPE_VERSION {
            return Some(StaleReason::Recipe);
        }
        let config = vm_dir(self.home(), name).join(verify::CONFIG_FILE);
        let guest = config_guest(&std::fs::read(config).ok()?)?;
        let shipped = self
            .images
            .launchers
            .get(&RunnerPlatform::for_guest(guest))?;
        (entry.launcher_revision != Some(shipped.revision())).then_some(StaleReason::Launcher)
    }

    /// Says once, at start-up, which Ready bases are stale, by reason.
    fn warn_of_stale_bases(&self) {
        let Ok(record) = self.bases.read() else {
            return;
        };
        let stale: Vec<(&str, StaleReason)> = record
            .bases
            .iter()
            .filter(|(_, entry)| entry.state == BaseState::Ready)
            .filter_map(|(name, entry)| Some((name.as_str(), self.stale(name, entry)?)))
            .collect();
        let named = |reason| -> String {
            let of = stale.iter().filter(|(_, r)| *r == reason);
            of.map(|(name, _)| *name).collect::<Vec<_>>().join(" ")
        };
        if !stale.is_empty() {
            tracing::warn!(
                launcher = named(StaleReason::Launcher),
                recipe = named(StaleReason::Recipe),
                "image_bases_stale"
            );
        }
    }

    fn set_state(&self, name: &str, change: impl FnOnce(&mut BaseEntry)) -> Result<(), VmError> {
        self.bases
            .update(|record| record.bases.get_mut(name).map(change))
            .ok()
            .flatten()
            .ok_or(VmError::Ambiguous(Ambiguity::ProcessLost))
    }

    /// After `tart clone`: the base's own MAC and file identity, recorded as `Customizing`. Never
    /// `--random-serial`: the clone's config must stay the image's in every field but the MAC
    /// ([`verify::check_image`]); the job clones get their own serial
    /// (`tart set --random-serial`, arm64 builds only; `provider`).
    async fn prove(&self, name: &str, lock: &Held) -> Result<(), VmError> {
        self.tart
            .under(lock)
            .set_random_mac(name)
            .await
            .map_err(|err| after_effect(&err))?;
        let mac = match self.tart.get(name).await {
            Ok(Some(info)) => info.instance_text(),
            Ok(None) => return Err(VmError::Ambiguous(Ambiguity::ProcessLost)),
            Err(err) => return Err(after_effect(&err)),
        };
        let identity = verify::identity(&vm_dir(self.home(), name))
            .ok_or(VmError::Ambiguous(Ambiguity::ProcessLost))?;
        self.set_state(name, |entry| {
            entry.state = BaseState::Customizing;
            entry.vm_mac = Some(mac);
            entry.vm_file_identity = Some(identity);
        })
    }

    /// From a proven clone to `Ready`: its content verified before the first boot, one boot, the
    /// launcher, the runner, the stop, `Verifying`, the final fingerprint, `Ready`.
    async fn build(
        &self,
        base: &BaseName,
        layout: &Layout,
        digest: &ImageDigest,
        version: &str,
        sha256: &str,
        launcher: Option<(RunnerPlatform, &GuestLauncher)>,
    ) -> Result<(), Failed> {
        let name = base.as_str();
        let dir = vm_dir(self.home(), name);
        let (clone_dir, cache, layout) = (dir.clone(), self.cache_dir(digest), layout.clone());
        blocking(move || verify::check_image(&clone_dir, &layout, Some(&cache)))
            .await
            .map_err(|_| Failed::at("content")(VmError::Definite))?;
        let booted = self.booter.boot(ShimTarget::Base(base.clone())).await;
        let run_id = booted.map_err(Failed::at("boot"))?;
        let within = self.images.deadlines.launcher;
        let poll = self.images.agent_poll;
        let launchable = match launcher {
            Some((platform, launcher)) => {
                install_launcher(&self.tart, name, platform, launcher, within, poll)
                    .await
                    .map_err(|(err, timed_out)| Failed {
                        step: "launcher",
                        err,
                        timed_out,
                        clean_up: None,
                    })
            }
            None => Ok(()),
        };
        let launcher = launcher.map(|(_, launcher)| launcher);
        let installed = match launchable {
            Ok(()) => self
                .install(name, version, sha256)
                .await
                .map_err(Failed::at("install_runner")),
            Err(err) => Err(err),
        };
        let halted = self
            .booter
            .halt(name, &run_id, self.images.deadlines.halt)
            .await;
        installed?;
        halted.map_err(Failed::at("stop"))?;
        self.booter.forget_shim(name);
        self.set_state(name, |entry| {
            entry.state = BaseState::Verifying;
            entry.launcher_revision = launcher.map(GuestLauncher::revision);
            entry.launcher_sha256 = launcher.map(|l| l.sha256().to_owned());
        })
        .map_err(Failed::at("record"))?;
        let record = self.bases.read().map_err(|_| VmError::Definite)?;
        let entry = record.bases.get(name).ok_or(VmError::Definite)?;
        match self.tart.get(name).await {
            Ok(Some(info)) if !info.running && identity_holds(entry, &info, self.home(), name) => {}
            Ok(_) => {
                return Err(Failed::at("look_again")(VmError::Ambiguous(
                    Ambiguity::ProcessLost,
                )));
            }
            Err(err) => return Err(Failed::at("look_again")(after_effect(&err))),
        }
        let print = blocking(move || verify::fingerprint(&dir).ok_or(()))
            .await
            .map_err(|_| Failed::at("fingerprint")(VmError::Ambiguous(Ambiguity::ProcessLost)))?;
        self.set_state(name, |entry| {
            entry.state = BaseState::Ready;
            entry.final_fingerprint = Some(print);
        })
        .map_err(Failed::at("record"))
    }

    /// [`ImageStore::pull`], and the step it failed at.
    async fn fetch(&self, digest: &ImageDigest) -> Result<(), Failed> {
        let flight = self.flight(digest);
        let _flight = flight.lock().await;
        let record = self.bases.read().map_err(|_| VmError::Definite)?;
        let kept = self
            .bases
            .manifest(digest)
            .is_some_and(|raw| matches(&raw, digest));
        if kept && self.image_current(&record, digest) {
            return Ok(());
        }
        let raw = self
            .manifests
            .fetch(&self.images.repository, digest)
            .await
            .map_err(|_| Failed::at("manifest")(VmError::Definite))?;
        if !matches(&raw, digest) {
            return Err(Failed::at("manifest")(VmError::Definite));
        }
        let layout = verify::layout(&raw).map_err(|_| Failed::at("layout")(VmError::Definite))?;
        let reference = self.reference(digest);
        let lock = self.take(OpenTarget::Image(digest.clone())).await;
        let lock = lock.map_err(Failed::at("lock"))?;
        for _ in 0..PULL_TRIES {
            self.tart
                .under(&lock)
                .pull(&reference, self.images.deadlines.pull)
                .await
                .map_err(|err| Failed::at("tart_pull")(effect_failed(&err)))?;
            if let Some(files) = self.verify_cache(digest, &layout).await {
                let signature = Signature {
                    policy: self.images.signature,
                    result: SignatureResult::NotChecked,
                };
                let entry = ImageEntry {
                    source_ref: reference.clone(),
                    files,
                    signature,
                };
                return self
                    .bases
                    .keep_manifest(digest, &raw)
                    .and_then(|()| {
                        self.bases
                            .update(|record| record.images.insert(digest.clone(), entry))
                    })
                    .map(drop)
                    .map_err(|_| Failed::at("record")(VmError::Ambiguous(Ambiguity::ProcessLost)));
            }
            self.discard_entry(digest, &lock).await;
        }
        Err(Failed::at("content")(VmError::Definite))
    }

    /// [`ImageStore::materialise`], and the step it failed at.
    async fn make(
        &self,
        digest: &ImageDigest,
        base: &BaseName,
        runner_version: &str,
    ) -> Result<(), Failed> {
        if base_name(digest, runner_version).as_ref() != Some(base) {
            return Err(VmError::Definite.into());
        }
        let pins = self
            .images
            .runners
            .get(runner_version)
            .ok_or(VmError::Definite)?
            .clone();
        let _held = self.bases.hold(base.as_str()).await;
        let lock = self.take(OpenTarget::Base(base.clone())).await;
        let lock = lock.map_err(Failed::at("lock"))?;
        let made = self
            .make_under(digest, base, runner_version, pins, &lock)
            .await;
        self.waits_if_half(base.as_str());
        made
    }

    /// [`TartImageStore::make`] with the base held.
    async fn make_under(
        &self,
        digest: &ImageDigest,
        base: &BaseName,
        runner_version: &str,
        pins: BTreeMap<RunnerPlatform, String>,
        lock: &Held,
    ) -> Result<(), Failed> {
        let name = base.as_str();
        self.settle(name, lock).await?;
        let record = self.bases.read().map_err(|_| VmError::Definite)?;
        if let Some(entry) = record.bases.get(name) {
            // The twelve digits in the name are only a name: another digest is a collision.
            if entry.source_digest != *digest {
                return Err(VmError::Definite.into());
            }
            match entry.state {
                BaseState::Ready if entry.runner_version == runner_version => {
                    match self.tart.get(name).await {
                        Ok(Some(info)) => {
                            return match ready_for_clone(entry, &info, self.home(), name) {
                                Ok(()) => Ok(()),
                                Err(NotCloneable::NotReady) => Err(VmError::Definite.into()),
                                Err(NotCloneable::Changed(reason)) => {
                                    proof::quarantine(&self.bases, name, reason);
                                    Err(VmError::Definite.into())
                                }
                            };
                        }
                        // Gone, as a complete listing says: deleted by hand, or left in another
                        // `TART_HOME`. Built anew below, over this entry (IC-16).
                        Ok(None)
                            if !self.names_read().await?.contains(name)
                                && self.may_forget().await =>
                        {
                            self.booter.forget_shim(name);
                        }
                        Ok(None) => return Err(VmError::Definite.into()),
                        Err(err) => return Err(Failed::read(&err)),
                    }
                }
                BaseState::Reserved => {}
                _ => return Err(VmError::Definite.into()),
            }
        }
        let raw = self.bases.manifest(digest).ok_or(VmError::Definite)?;
        let layout = verify::layout(&raw).map_err(|_| VmError::Definite)?;
        let flight = self.flight(digest);
        let pulled = flight.lock().await;
        let image = self.take(OpenTarget::Image(digest.clone())).await;
        let image = image.map_err(Failed::at("lock"))?;
        if !self.image_current(&record, digest) {
            return Err(VmError::Definite.into());
        }
        let names = self.names_read().await?;
        if names.contains(name) {
            return Err(VmError::Definite.into());
        }
        // A VM of this name run from a former Tart folder holds the one shim directory the name
        // has: nothing could be booted under it, and nothing has begun.
        // Pinned by `tests/tart/images.rs::should_make_nothing_yet_when_another_folders_vm_holds_the_bases_shim`.
        if self.booter.shim(name).shim == Shim::Alive {
            return Err(Failed::at("shim_held")(VmError::Busy));
        }
        let listed = self.may_prune().await.then_some(names);
        // The image's guest selects the runner package: nothing is created without its pin.
        let config = self.cache_dir(digest).join(verify::CONFIG_FILE);
        let guest = blocking(move || std::fs::read(config).map_err(drop))
            .await
            .ok()
            .and_then(|raw| config_guest(&raw))
            .ok_or(VmError::Definite)?;
        let sha256 = pins
            .get(&RunnerPlatform::for_guest(guest))
            .ok_or(VmError::Definite)?
            .clone();
        let platform = RunnerPlatform::for_guest(guest);
        let launcher = self.images.launchers.get(&platform);
        let launcher = launcher.map(|launcher| (platform, launcher));
        let tart_version = self.tart.version().await.map_err(|e| Failed::read(&e))?;
        let base_id = random_id().map_err(|_| VmError::Definite)?;
        let signature = record
            .images
            .get(digest)
            .map(|image| image.signature)
            .ok_or(VmError::Definite)?;
        let entry = BaseEntry {
            base_id,
            deployment_id: self.images.deployment_id.clone(),
            source_ref: self.reference(digest),
            source_digest: digest.clone(),
            tart_version,
            runner_version: runner_version.to_owned(),
            runner_sha256: sha256.clone(),
            launcher_revision: None,
            launcher_sha256: None,
            build_recipe_version: RECIPE_VERSION,
            state: BaseState::Reserved,
            quarantine: None,
            vm_mac: None,
            vm_file_identity: None,
            final_fingerprint: None,
            signature,
            clones: BTreeMap::new(),
            clone_disks: BTreeMap::new(),
        };
        self.bases
            .update(|record| {
                record.put_base(name, entry);
                if let Some(listed) = &listed {
                    record.prune_clone_disks(listed);
                }
            })
            .map_err(|_| VmError::Definite)?;
        self.set_state(name, |entry| entry.state = BaseState::Cloning)
            .map_err(|_| VmError::Definite)?;
        let reference = self.reference(digest);
        if let Err(err) = self.tart.under(lock).clone(&reference, name).await {
            let failed = effect_failed(&err);
            let absent = matches!(self.local_names().await, Ok(names) if !names.contains(name));
            if failed == VmError::Definite && absent {
                let _forgotten = self.bases.update(|record| record.forget_base(name));
            }
            return Err(Failed::at("clone")(failed));
        }
        drop((image, pulled));
        if let Err(err) = self.prove(name, lock).await {
            // Cloned, but not proven ours: preserved and quarantined, never deleted.
            proof::quarantine(&self.bases, name, "clone_unproven");
            return Err(Failed::at("prove")(err));
        }
        match self
            .build(base, &layout, digest, runner_version, &sha256, launcher)
            .await
        {
            Ok(()) => Ok(()),
            // a complete listing no longer names it: that it is gone was seen
            Err(failed) => Err(match self.retire(name, lock).await {
                Ok(()) => Failed {
                    err: VmError::Definite,
                    ..failed
                },
                Err(not_gone) => failed.left(not_gone),
            }),
        }
    }

    /// Deletes `name` when its recorded identity holds (stopping it first) and drops its entry,
    /// or only the entry when Tart no longer lists it.
    ///
    /// # Errors
    /// Where it stopped: nothing showed that the base is gone.
    async fn retire(&self, name: &str, lock: &Held) -> Result<(), NotGone> {
        let record = self.bases.read().map_err(|_| NotGone::at("record"))?;
        let entry = record.bases.get(name).ok_or(NotGone::at("record"))?;
        let names = self.names().await.map_err(|e| NotGone::call("list", &e))?;
        if names.contains(name) {
            // DeleteAllowed needs no dependents: a recorded clone or unresolved intent Tart still
            // lists keeps the base. Only a Ready base can be cloned from, so a base retired
            // during recovery has none by construction; the check holds the rule here too.
            if entry.clones.keys().any(|clone| names.contains(clone)) {
                return Err(NotGone::at("clones"));
            }
            let info = match self.tart.get(name).await {
                Ok(Some(info)) if identity_holds(entry, &info, self.home(), name) => info,
                Ok(_) => return Err(NotGone::at("identity")),
                Err(err) => return Err(NotGone::call("get", &err)),
            };
            self.set_state(name, |entry| entry.state = BaseState::Retiring)
                .map_err(|_| NotGone::at("record"))?;
            let stopped = if info.running {
                self.tart.stop(name, self.images.deadlines.halt).await
            } else {
                Ok(())
            };
            let deleted = self.tart.under(lock).delete(name).await;
            // whatever those two answered, the listing says whether it is gone
            let names = self
                .names()
                .await
                .map_err(|e| NotGone::call("list_again", &e))?;
            if names.contains(name) {
                return Err(match (&stopped, &deleted) {
                    // Tart then refuses to delete a VM that still runs
                    (Err(err @ CallError::TimedOut), _) => NotGone::call("stop", err),
                    (_, Err(err)) => NotGone::call("delete", err),
                    (_, Ok(())) => NotGone::at("delete"),
                });
            }
        } else if !self.may_forget().await {
            // nothing was deleted here: a disk lost mid-build lists nothing either, and the
            // half-built VM it holds must keep its record. Pinned by
            // `tests/tart/images.rs::should_keep_a_half_built_bases_record_when_it_vanishes_without_a_floor_file`.
            return Err(NotGone::at("folder"));
        }
        self.booter.forget_shim(name);
        self.bases
            .update(|record| record.forget_base(name))
            .map(drop)
            .map_err(|_| NotGone::at("record"))
    }

    /// Recovery by observation of the base `name` from whatever state a crash left it in (ADR
    /// 0087's crash table); the caller holds the base. One that could not be settled waits to be tried
    /// again and is listed as open until then: mayfly can still prove it, so it is not left behind.
    /// Pinned by `tests/tart/images/unsettled.rs::should_keep_a_base_open_when_a_look_at_it_fails_at_the_start`.
    async fn settle(&self, name: &str, lock: &Held) -> Result<(), Failed> {
        let settled = self.settle_under(name, lock).await;
        if settled.is_ok() {
            self.bases.settled(name);
        } else {
            self.bases.failed(name);
        }
        settled
    }

    /// After a build or an eviction: a base left half made or half removed waits to be settled. The
    /// next look at it proves and removes it, or quarantines it. Pinned by
    /// `tests/tart/images/unsettled.rs::should_finish_an_eviction_when_tart_refused_its_delete_once`
    /// and `should_remove_a_failed_build_when_its_clean_up_failed_once`.
    fn waits_if_half(&self, name: &str) {
        let half = self.bases.read().map_or(true, |record| {
            record
                .bases
                .get(name)
                .is_some_and(|entry| match entry.state {
                    BaseState::Cloning
                    | BaseState::Customizing
                    | BaseState::Verifying
                    | BaseState::Retiring => true,
                    // nothing was made yet
                    BaseState::Reserved | BaseState::Ready | BaseState::Quarantined => false,
                })
        });
        if half {
            self.bases.waits(name);
        }
    }

    async fn settle_under(&self, name: &str, lock: &Held) -> Result<(), Failed> {
        let record = self.bases.read().map_err(|_| VmError::Definite)?;
        let Some(entry) = record.bases.get(name) else {
            return Ok(());
        };
        match entry.state {
            BaseState::Ready | BaseState::Quarantined => Ok(()),
            BaseState::Reserved | BaseState::Cloning => {
                let present = self.local_names().await?.contains(name);
                if present {
                    let reason = if entry.state == BaseState::Reserved {
                        "present_while_reserved"
                    } else {
                        "clone_unproven"
                    };
                    proof::quarantine(&self.bases, name, reason);
                } else if entry.state == BaseState::Cloning {
                    self.set_state(name, |entry| entry.state = BaseState::Reserved)?;
                }
                Ok(())
            }
            BaseState::Customizing | BaseState::Verifying | BaseState::Retiring => {
                if !self.local_names().await?.contains(name) {
                    if !self.may_forget().await {
                        return Err(VmError::Definite.into());
                    }
                    let _forgotten = self.bases.update(|record| record.forget_base(name));
                    return Ok(());
                }
                let info = match self.tart.get(name).await {
                    Ok(Some(info)) => info,
                    Ok(None) => return Err(VmError::Definite.into()),
                    Err(_) => return Err(VmError::Definite.into()),
                };
                if !identity_holds(entry, &info, self.home(), name) {
                    proof::quarantine(&self.bases, name, "identity_changed");
                    return Ok(());
                }
                // A crash while it was booted leaves it running: `retire` stops it with
                // `tart stop` (ADR 0037) before it deletes it.
                let retired = self.retire(name, lock).await;
                retired.map_err(|not_gone| Failed::from(VmError::Definite).left(not_gone))
            }
        }
    }

    /// Recovers every base the registry names (composition runs it at start-up, before the
    /// first directive), and names the stale ones in `image_bases_stale`. It removes none of
    /// those: they serve until the control plane replaces them (ADR 0097 decision 9).
    ///
    /// # Errors
    /// [`VmError`]: the first base that could not be settled; the others are still tried.
    pub async fn recover(&self) -> Result<(), VmError> {
        let settled = self.settle_bases().await;
        self.warn_of_stale_bases();
        settled
    }

    /// Whether a base of the registry is half made or half deleted. A registry that does not
    /// read counts as one.
    #[must_use]
    pub fn has_unsettled(&self) -> bool {
        self.bases.has_unsettled()
    }

    /// [`TartImageStore::recover`] without its look for stale bases, which says nothing of the
    /// bases of a former Tart folder: those are not cloned from. Pinned by
    /// `tests/tart/images.rs::should_delete_a_half_built_base_when_its_record_is_set_aside`.
    ///
    /// # Errors
    /// [`VmError`]: the first base that could not be settled; the others are still tried.
    pub async fn settle_bases(&self) -> Result<(), VmError> {
        let names: Vec<String> = self
            .bases
            .read()
            .map_err(|_| VmError::Definite)?
            .bases
            .into_keys()
            .collect();
        self.settle_each(names).await
    }

    /// Settles the bases that wait for it: their lock was taken, or a call to Tart failed. Composition
    /// runs it every few seconds, as the process that has the lock may end without its effect. With the lock
    /// taken it starts nothing; a base that failed is passed over in more and more of these looks
    /// ([`BaseRecords::due`]). Pinned by
    /// `mayfly-composition`'s
    /// `tests/daemon.rs::should_finish_an_eviction_without_a_restart_when_its_late_delete_was_killed`.
    pub async fn settle_waiting(&self) {
        let names = self.bases.due();
        let _those_not_settled_are_named = self.settle_each(names).await;
    }

    /// Whether [`TartImageStore::settle_waiting`] has something to do.
    #[must_use]
    pub fn has_waiting(&self) -> bool {
        !self.bases.waiting().is_empty()
    }

    async fn settle_each(&self, names: Vec<String>) -> Result<(), VmError> {
        let mut first = Ok(());
        for name in names {
            let _held = self.bases.hold(&name).await;
            let settled = match BaseName::new(&name) {
                Ok(base) => match self.take(OpenTarget::Base(base)).await {
                    Ok(lock) => self.settle(&name, &lock).await.map_err(|failed| failed.err),
                    Err(err) => {
                        self.bases.waits(&name);
                        Err(err)
                    }
                },
                Err(_) => Err(VmError::Definite),
            };
            if first.is_ok() {
                first = settled;
            }
        }
        first
    }

    /// [`ImageStore::evict`] with the base held and no clone admitted meanwhile.
    async fn evict_under(&self, base: &BaseName, lock: &Held) -> Result<(), VmError> {
        let name = base.as_str();
        self.settle(name, lock).await.map_err(|failed| failed.err)?;
        let record = self.bases.read().map_err(|_| VmError::Definite)?;
        let names = self.local_names().await?;
        let Some(entry) = record.bases.get(name) else {
            // Never ours to delete; absent, it is done.
            return if names.contains(name) {
                Err(VmError::Definite)
            } else {
                Ok(())
            };
        };
        // A quarantined base is never deleted, nor its entry dropped, automatically, whatever
        // its identity or presence: only an operator resolves it (CLAUDE.md, ADR 0087
        // decision 6). Recovery has already settled every other state but Ready.
        if entry.state != BaseState::Ready {
            return Err(VmError::Definite);
        }
        if !names.contains(name) {
            if !self.may_forget().await {
                return Err(VmError::Definite);
            }
            self.booter.forget_shim(name);
            let prune = self.may_prune().await;
            return self
                .bases
                .update(|record| {
                    record.forget_base(name);
                    if prune {
                        record.prune_clone_disks(&names);
                    }
                })
                .map(drop)
                .map_err(|_| VmError::Definite);
        }
        let info = match self.tart.get(name).await {
            Ok(Some(info)) => info,
            Ok(None) => return Err(VmError::Definite),
            Err(_) => return Err(VmError::Definite),
        };
        if !identity_holds(entry, &info, self.home(), name) {
            proof::quarantine(&self.bases, name, "identity_changed");
            return Err(VmError::Definite);
        }
        if info.running {
            return Err(VmError::Definite);
        }
        let live: BTreeSet<String> = entry
            .clones
            .keys()
            .filter(|clone| names.contains(*clone))
            .cloned()
            .collect();
        let prune = self.may_prune().await;
        let pruned = self.bases.update(|record| {
            if prune {
                record.prune_clone_disks(&names);
            }
            if let Some(entry) = record.bases.get_mut(name) {
                let (kept, dropped): (BTreeMap<_, _>, BTreeMap<_, _>) =
                    std::mem::take(&mut entry.clones)
                        .into_iter()
                        .partition(|(clone, _)| live.contains(clone));
                entry.clones = kept;
                if prune {
                    entry.clone_disks.retain(|clone, _| names.contains(clone));
                } else {
                    // another folder shares the record: its listing says nothing of them
                    record.keep_names(dropped);
                }
            }
            if live.is_empty()
                && let Some(entry) = record.bases.get_mut(name)
            {
                entry.state = BaseState::Retiring;
            }
        });
        if !live.is_empty() || pruned.is_err() {
            return Err(VmError::Definite);
        }
        if let Err(err) = self.tart.under(lock).delete(name).await {
            if !matches!(err, CallError::Refused { .. }) {
                return Err(effect_failed(&err));
            }
            if self.local_names().await?.contains(name) {
                return Err(VmError::Definite);
            }
        }
        self.booter.forget_shim(name);
        // The base is gone; an entry left behind is settled by the next observation.
        let _forgotten = self.bases.update(|record| record.forget_base(name));
        Ok(())
    }
}

impl<M: ManifestSource> ImageStore for TartImageStore<M> {
    fn left_open(&self) -> Result<Vec<OpenEffect>, VmError> {
        self.bases.left_open().map_err(|_| VmError::Definite)
    }

    async fn list(&self) -> Result<ImageListing, VmError> {
        let record = self.bases.read().map_err(|_| VmError::Definite)?;
        let listed: BTreeSet<String> = self
            .tart
            .list_oci()
            .await
            .map_err(|err| effect_failed(&err))?
            .into_iter()
            .map(|e| e.name)
            .collect();
        let images: BTreeSet<ImageDigest> = record
            .images
            .iter()
            .filter(|(digest, entry)| {
                listed.contains(&entry.source_ref) && self.image_current(&record, digest)
            })
            .map(|(digest, _)| digest.clone())
            .collect();
        let mut disks = MeasuredDisks::default();
        for digest in &images {
            if let Some(bytes) = self.kept_disk(digest) {
                disks.images.insert(digest.clone(), bytes);
            }
        }
        let mut bases = BTreeMap::new();
        let mut stale = BTreeMap::new();
        for (name, entry) in &record.bases {
            let Ok(base) = BaseName::new(name) else {
                continue;
            };
            if entry.state != BaseState::Ready {
                continue;
            }
            let info = self
                .tart
                .get(name)
                .await
                .map_err(|err| effect_failed(&err))?;
            let present = info.is_some();
            let guest: Option<GuestOs> = info
                .filter(|info| ready_for_clone(entry, info, self.home(), name).is_ok())
                .and_then(|info| info.guest());
            let reason = self.stale(name, entry);
            if let Some(reason) = reason
                && (guest.is_some() || (present && reason == StaleReason::Recipe))
            {
                stale.insert(base.clone(), reason);
            }
            if let Some(guest) = guest {
                bases.insert(base.clone(), guest);
                disks
                    .base_images
                    .insert(base.clone(), entry.source_digest.clone());
                if let Some(bytes) = self.kept_disk(&entry.source_digest) {
                    disks.bases.insert(base, bytes);
                }
            }
        }
        Ok(ImageListing {
            images,
            bases,
            disks,
            stale,
        })
    }

    async fn measure(&self, digest: &ImageDigest) -> Result<u64, VmError> {
        let raw = self
            .manifests
            .fetch(&self.images.repository, digest)
            .await
            .map_err(|_| VmError::Definite)?;
        if !matches(&raw, digest) {
            return Err(VmError::Definite);
        }
        verify::layout(&raw)
            .map(|layout| layout.disk_bytes())
            .map_err(|_| VmError::Definite)
    }

    async fn pull(&self, digest: &ImageDigest) -> Result<(), VmError> {
        self.fetch(digest).await.map_err(|failed| {
            tracing::warn!(
                %digest,
                step = failed.step,
                timed_out = failed.timed_out,
                "image_not_pulled"
            );
            failed.err
        })
    }

    async fn materialise(
        &self,
        digest: &ImageDigest,
        base: &BaseName,
        runner_version: &str,
    ) -> Result<(), VmError> {
        let made = self.make(digest, base, runner_version).await;
        made.map_err(|failed| {
            tracing::warn!(
                base = base.as_str(),
                step = failed.step,
                timed_out = failed.timed_out,
                cleanup_step = failed.clean_up.map(|not_gone| not_gone.step),
                cleanup_timed_out = failed.clean_up.map(|not_gone| not_gone.timed_out),
                "base_not_made"
            );
            failed.err
        })
    }

    async fn evict(&self, base: &BaseName) -> Result<(), VmError> {
        let name = base.as_str();
        let _held = self.bases.hold(name).await;
        let lock = self.take(OpenTarget::Base(base.clone())).await?;
        let _admitted = self.bases.admit().await;
        let evicted = self.evict_under(base, &lock).await;
        self.waits_if_half(name);
        evicted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(repository: &str, runners: &[(&str, &str)]) -> ImageConfig {
        ImageConfig {
            repository: repository.to_owned(),
            runners: runners
                .iter()
                .map(|(v, s)| {
                    (
                        (*v).to_owned(),
                        BTreeMap::from([(RunnerPlatform::LinuxArm64, (*s).to_owned())]),
                    )
                })
                .collect(),
            launchers: BTreeMap::new(),
            agent_poll: Duration::from_millis(10),
            deployment_id: "deployment".to_owned(),
            signature: SignaturePolicy::DigestOnly,
            deadlines: ImageDeadlines {
                pull: Duration::from_secs(1),
                launcher: Duration::from_secs(1),
                install: Duration::from_secs(1),
                halt: Duration::from_secs(1),
            },
        }
    }

    #[test]
    fn should_round_trip_each_platform_when_it_is_spelled_as_the_release_does() {
        // given
        let named = BTreeMap::from([(
            "2.330.0".to_owned(),
            BTreeMap::from([
                ("linux-arm64".to_owned(), "a".repeat(64)),
                ("osx-arm64".to_owned(), "b".repeat(64)),
                ("windows-x64".to_owned(), "c".repeat(64)),
            ]),
        )]);

        // when
        let pins = RunnerPlatform::pin_table(&named);

        // then
        for platform in [RunnerPlatform::LinuxArm64, RunnerPlatform::OsxArm64] {
            assert_eq!(RunnerPlatform::parse(platform.as_str()), Some(platform));
        }
        assert_eq!(RunnerPlatform::parse("windows-x64"), None);
        assert_eq!(
            [GuestOs::Linux, GuestOs::Macos].map(RunnerPlatform::for_guest),
            [RunnerPlatform::LinuxArm64, RunnerPlatform::OsxArm64]
        );
        assert_eq!(
            pins["2.330.0"].keys().copied().collect::<Vec<_>>(),
            [RunnerPlatform::LinuxArm64, RunnerPlatform::OsxArm64]
        );
    }

    #[test]
    fn should_name_the_guest_only_when_the_config_names_a_known_os() {
        // given
        let configs: [&[u8]; 4] = [
            br#"{"os":"darwin"}"#,
            br#"{"os":"linux"}"#,
            br#"{"os":"plan9"}"#,
            b"not json",
        ];

        // when
        let guests = configs.map(config_guest);

        // then
        assert_eq!(
            guests,
            [Some(GuestOs::Macos), Some(GuestOs::Linux), None, None]
        );
    }

    #[test]
    fn should_refuse_a_repository_when_it_carries_a_tag_digest_or_scheme() {
        // given
        let sha = "ab".repeat(32);
        let good = ["ghcr.io/acme/runner", "localhost:5000/a/b-c.d_e"];
        let bad = [
            "ghcr.io/acme/runner:latest",
            "ghcr.io/acme/runner@sha256:00",
            "https://ghcr.io/acme/runner",
            "ghcr.io",
            "ghcr.io//runner",
            "ghcr.io/../runner",
            "GHCR.io/acme/runner",
            "",
        ];

        // when
        let accepted: Vec<bool> = good
            .iter()
            .chain(&bad)
            .map(|r| config(r, &[("2.330.0", &sha)]).validate().is_ok())
            .collect();
        let bad_runner = config(good[0], &[("2.330", &sha)]).validate();
        let bad_sha = config(good[0], &[("2.330.0", "ab")]).validate();

        // then
        assert_eq!(
            accepted,
            [
                true, true, false, false, false, false, false, false, false, false
            ]
        );
        assert_eq!(bad_runner, Err(ConfigError::Runner("2.330".to_owned())));
        assert_eq!(bad_sha, Err(ConfigError::Runner("2.330.0".to_owned())));
    }

    #[test]
    fn should_refuse_required_signatures_and_an_empty_deployment_when_validating() {
        // given
        let mut required = config("ghcr.io/acme/runner", &[]);
        required.signature = SignaturePolicy::Required;
        let mut optional = config("ghcr.io/acme/runner", &[]);
        optional.signature = SignaturePolicy::Optional;
        let mut anonymous = config("ghcr.io/acme/runner", &[]);
        anonymous.deployment_id = String::new();

        // when
        let judged = [
            required.validate(),
            optional.validate(),
            anonymous.validate(),
        ];

        // then
        assert_eq!(
            judged,
            [
                Err(ConfigError::SignaturesUnsupported),
                Ok(()),
                Err(ConfigError::Deployment)
            ]
        );
    }

    #[test]
    fn should_read_the_linked_digest_when_the_link_stays_in_the_cache() {
        // given
        let dir = std::path::Path::new("/home/t/cache/OCIs/ghcr.io/acme/img");
        let link = dir.join(format!("sha256:{}", "a".repeat(64)));
        let other = format!("sha256:{}", "b".repeat(64));

        // when
        let judged = [
            linked_digest(&link, &dir.join(&other)),
            linked_digest(&link, std::path::Path::new(&other)),
            linked_digest(&link, std::path::Path::new(&format!("../img/{other}"))),
            linked_digest(&link, &std::path::Path::new("/elsewhere").join(&other)),
            linked_digest(&link, std::path::Path::new(&format!("../other/{other}"))),
            linked_digest(&link, &dir.join("not-a-digest")),
        ]
        .map(|d| d.map(|d| d.to_string()));

        // then
        assert_eq!(
            judged,
            [
                Some(other.clone()),
                Some(other.clone()),
                None,
                None,
                None,
                None
            ]
        );
    }

    #[test]
    fn should_name_the_base_by_digest_and_runner_version_when_the_version_is_canonical() {
        // given
        let digest =
            ImageDigest::new(&format!("sha256:0123456789ab{}", "f".repeat(52))).expect("a digest");

        // when
        let names = [
            "2.330.0",
            "10.0.12",
            "2.330",
            "2.330.0.1",
            "02.330.0",
            "x.1.2",
        ]
        .map(|v| base_name(&digest, v).map(|b| b.to_string()));

        // then
        assert_eq!(
            names,
            [
                Some("mfb-0123456789ab-r2-330-0".to_owned()),
                Some("mfb-0123456789ab-r10-0-12".to_owned()),
                None,
                None,
                None,
                None
            ]
        );
    }
}
