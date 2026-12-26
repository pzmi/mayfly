//! The registry of the image bases this deployment made: what makes a base "service-owned"
//! (ADR 0039 decision 1, ADR 0087).
//!
//! One JSON file in a private directory of the daemon's state (`0700`, checked at start-up by
//! [`crate::verify::check_private`]), written `0600` and durably: a temporary file, `fsync`,
//! `rename`, then the directory's `fsync`, so a reader sees the old record or the new one. The raw
//! manifest of each verified image is kept beside it (`manifests/`), checked against its digest
//! whenever it is read.
//!
//! **Fails closed.** A record that does not parse, is too large or of another version is
//! [`Unreadable`]: every clone, materialisation, eviction and listing is refused. A missing record
//! is an empty one: nothing is owned, so nothing is cloned from or deleted, and a base on disk is
//! never rediscovered by its name.
//!
//! **One home at a time** (OPS-01C). The working file speaks of one `TART_HOME`, named in `home`
//! by that folder's id; the record of every other home waits beside it in `bases.<id>.json`, so a
//! move forgets nothing and a move back restores it ([`BaseRecords::use_home`], modelled in
//! `formal/image_homes.qnt`). An older build ignores `home` and the files beside, and drops the
//! field on its next write: it reads and writes the working file as it did.
//!
//! **Write-ahead.** A base's entry moves through [`BaseState`], each state written before the
//! step it permits; a job clone's name is written as an unresolved intent before `tart clone`.
//! A crash leaves the record naming more than exists, never less, and recovery reads what exists
//! (`images::TartImageStore::recover`).
//!
//! **One writer.** [`BaseRecords::update`] serialises writes; [`BaseRecords::admit`] serialises
//! clone admission against eviction, so an eviction never reads the references while a clone is
//! being added; [`BaseRecords::hold`] keeps one materialisation per base. Lock order: hold, then
//! admit; the lock that outlives this process ([`crate::locks`]) is taken after hold, a base's before
//! its image's. Pinned by `tests::should_read_back_the_record_when_it_was_written`,
//! `tests::should_refuse_a_record_when_it_does_not_parse_or_has_another_version` and the fault
//! cases of `tests/tart/images.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mayfly_data::{BaseName, OpenBy, OpenEffect, OpenTarget};
use mayfly_domain::ImageDigest;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::locks::{Held, Locks, NotTaken};
use crate::oci::matches;
use crate::proof::vm_dir;
use crate::verify::{FileStamp, Fingerprint, Identity, MANIFEST_LIMIT, identity};

/// The record's schema version.
pub const VERSION: u32 = 1;

/// The version of the build recipe (clone, own MAC, verify, boot once, the launcher, the runner,
/// stop, fingerprint) a base was made by; a base of another recipe is never cloned from.
pub const RECIPE_VERSION: u32 = 2;

/// The most bytes the record may have; more is [`Unreadable`].
const LIMIT: u64 = 4 << 20;

/// Where a base is (ADR 0087's state machine).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseState {
    /// The name is reserved; Tart does not list it (checked on a complete listing).
    Reserved,
    /// `tart clone` may have run; nothing proves what is there.
    Cloning,
    /// Cloned, its own MAC and file identity recorded, its content verified or being verified,
    /// booted for the runner install.
    Customizing,
    /// Stopped after the install; the runner check and the fingerprint follow.
    Verifying,
    /// Stopped, its runner checked, its final fingerprint recorded: the only state clones are
    /// made from, after revalidation.
    Ready,
    /// Its deletion was decided; an observed complete absence settles it.
    Retiring,
    /// Unproven or changed: never cloned from and never deleted by mayfly, whatever its
    /// identity (pinned by
    /// `tests/tart/images.rs::should_never_evict_a_quarantined_base_when_its_identity_still_holds`);
    /// only an operator resolves it.
    Quarantined,
}

/// The signature policy of a source (ADR 0087): the digest is always required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignaturePolicy {
    /// The pinned digest and full content verification only (the default).
    DigestOnly,
    /// A signature is checked when there is one; a source without one is accepted.
    Optional,
    /// A valid signature from the configured trust anchor is required.
    Required,
}

/// What the signature check found, recorded next to the source digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignatureResult {
    /// Not checked: the policy is digest-only, or no verifier is built yet (SIG-01).
    NotChecked,
}

/// A source's signature policy and its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    /// The policy in force when it was pulled.
    pub policy: SignaturePolicy,
    /// What the check found.
    pub result: SignatureResult,
}

/// One base this deployment made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseEntry {
    /// A random id, distinct from the name and the MAC: a base rebuilt under the same name is
    /// another base.
    pub base_id: String,
    /// The deployment that made it.
    pub deployment_id: String,
    /// `<repository>@<digest>`.
    pub source_ref: String,
    /// The full digest; the twelve digits in the name are only a name, and another digest with
    /// the same prefix is refused.
    pub source_digest: ImageDigest,
    /// `tart --version` when it was built.
    pub tart_version: String,
    /// The runner version installed.
    pub runner_version: String,
    /// The pinned SHA-256 of that runner's package.
    pub runner_sha256: String,
    /// The revision of mayfly's launcher in it, recorded once the runner that launcher installed
    /// was there; `None` for a base that holds the image's own, one still being built, and one an
    /// older mayfly recorded (ADR 0097). It says whether the base is stale; the SHA-256 beside it
    /// cannot, since a rebuild of the same launcher may differ.
    #[serde(default)]
    pub launcher_revision: Option<u32>,
    /// The SHA-256 of that launcher's file, as sent and as the guest answered.
    #[serde(default)]
    pub launcher_sha256: Option<String>,
    /// [`RECIPE_VERSION`] when it was built.
    pub build_recipe_version: u32,
    /// Where it is.
    pub state: BaseState,
    /// Why it is quarantined, when it is.
    #[serde(default)]
    pub quarantine: Option<String>,
    /// Its own MAC, a secondary check (a MAC can be copied or set).
    #[serde(default)]
    pub vm_mac: Option<String>,
    /// Its directory's and disk's identity, recorded right after its MAC.
    #[serde(default)]
    pub vm_file_identity: Option<Identity>,
    /// Its files' stamps once `Ready`.
    #[serde(default)]
    pub final_fingerprint: Option<Fingerprint>,
    /// The source's signature policy and result.
    pub signature: Signature,
    /// Job clones made from it, by name: their instance id once known, `None` while the clone
    /// is an unresolved intent. Each blocks eviction until Tart no longer lists it.
    #[serde(default)]
    pub clones: BTreeMap<String, Option<String>>,
    /// The disk ceiling Tart printed for each job clone right after it was made, while it was
    /// stopped, by name and with the instance id it was read for (TART-01): the inventory's
    /// value when a later `tart get` cannot read the disk (`Disk` null) for that same
    /// incarnation.
    #[serde(default)]
    pub clone_disks: BTreeMap<String, CloneDisk>,
}

/// A job clone's disk ceiling as read when it was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloneDisk {
    /// The instance id (MAC) of the incarnation it was read for.
    pub instance_id: String,
    /// The ceiling, in bytes.
    pub disk_bytes: u64,
}

impl Record {
    /// Removes the entry of the base `name`. The names and disks recorded for its clones stay
    /// on record, whatever becomes of the base: a running clone's disk may not be readable
    /// (TART-01), and a name dropped would read as gone once its folder is given up.
    pub fn forget_base(&mut self, name: &str) {
        if let Some(entry) = self.bases.remove(name) {
            self.former_clone_disks.extend(entry.clone_disks);
            self.keep_names(entry.clones);
        }
    }

    /// Adds `names` to [`Record::former_clones`]; an instance id known is not lost to one that
    /// is not.
    pub fn keep_names(&mut self, names: impl IntoIterator<Item = (String, Option<String>)>) {
        for (name, instance) in names {
            let slot = self.former_clones.entry(name).or_default();
            if instance.is_some() {
                *slot = instance;
            }
        }
    }

    /// Those of `shown`, names a listing showed with their instance ids, that the record does
    /// not hold as shown.
    fn unnoted(&self, shown: &[(String, Option<String>)]) -> Vec<(String, Option<String>)> {
        shown
            .iter()
            .filter(|(name, instance)| {
                !self
                    .bases
                    .values()
                    .any(|base| base.clones.contains_key(name))
                    && self
                        .former_clones
                        .get(name)
                        .is_none_or(|kept| instance.is_some() && kept != instance)
            })
            .cloned()
            .collect()
    }

    /// Records `entry` as the base `name`, over the one there, whose clones' disks stay.
    pub fn put_base(&mut self, name: &str, entry: BaseEntry) {
        self.forget_base(name);
        self.bases.insert(name.to_owned(), entry);
    }

    /// Drops the disks, and the names kept, of the clones `listed`, a complete listing of the
    /// record's folder, no longer names.
    pub fn prune_clone_disks(&mut self, listed: &BTreeSet<String>) {
        self.former_clones.retain(|clone, _| listed.contains(clone));
        self.former_clone_disks
            .retain(|clone, _| listed.contains(clone));
    }

    /// The disk ceiling recorded for the clone `name` when it was made, if `instance_id` is
    /// still the incarnation it was read for. Pinned by
    /// `tests/tart/calls.rs::should_count_the_disk_recorded_at_clone_time_when_tart_prints_none`.
    #[must_use]
    pub fn clone_disk(&self, name: &str, instance_id: &str) -> Option<u64> {
        self.bases
            .values()
            .filter_map(|entry| entry.clone_disks.get(name))
            .chain(self.former_clone_disks.get(name))
            .find(|disk| disk.instance_id == instance_id)
            .map(|disk| disk.disk_bytes)
    }
}

/// One verified image in Tart's OCI cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageEntry {
    /// `<repository>@<digest>`.
    pub source_ref: String,
    /// The cache entry's files as verified: a change makes it unverified again.
    pub files: [FileStamp; 3],
    /// The signature policy and result.
    pub signature: Signature,
}

impl ImageEntry {
    /// Whether `home`'s cache entry for `digest` still has the stamps verified.
    fn verifies(&self, home: &Path, digest: &ImageDigest) -> bool {
        self.source_ref
            .strip_suffix(&format!("@{digest}"))
            .and_then(|repository| crate::verify::cache_stamps(home, repository, digest))
            .is_some_and(|stamps| stamps == self.files)
    }
}

/// The whole record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Schema version, [`VERSION`].
    pub v: u32,
    /// The id of the `TART_HOME` this record speaks of; `None` when no run knew it: a record of
    /// an older build, or of a home with no id file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    /// The bases, by name.
    pub bases: BTreeMap<String, BaseEntry>,
    /// The verified images, by digest.
    #[serde(default)]
    pub images: BTreeMap<ImageDigest, ImageEntry>,
    /// The disks of clones whose base's entry was removed or built again, kept while Tart may
    /// list them. An older build drops them, and counts such a clone's disk as unknown.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub former_clone_disks: BTreeMap<String, CloneDisk>,
    /// Every other name of a clone this folder may hold, with its instance id where known:
    /// those of a base's entry that was removed or built again, and those a listing showed
    /// that no entry names (a VM moved here by hand). With [`BaseEntry::clones`] it is what
    /// giving the folder up gives up (`formal/recovery.qnt`'s `noted`), so a name leaves only
    /// when a complete listing lacks it. An older build drops them, and it gives nothing up.
    /// Pinned by `tests::should_keep_the_name_of_a_clone_when_its_base_is_forgotten`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub former_clones: BTreeMap<String, Option<String>>,
}

impl Default for Record {
    fn default() -> Self {
        Self {
            v: VERSION,
            home: None,
            bases: BTreeMap::new(),
            images: BTreeMap::new(),
            former_clone_disks: BTreeMap::new(),
            former_clones: BTreeMap::new(),
        }
    }
}

impl Record {
    /// Adds what was set aside for this home to a record that names no home, which a run without
    /// an id or of an older build has gone on writing since. Base names are the same in every
    /// home, so an entry is told apart by its `base_id`:
    ///
    /// - the same base: this record's entry, which is the newer, with the clones the set-aside one
    ///   names too, and quarantined if either is;
    /// - another base: the one whose recorded files are what `home` holds under the name; the
    ///   set-aside one when that tells neither from the other, as the proof before a clone or a
    ///   delete then quarantines a wrong guess.
    ///
    /// Of two entries for one image digest, this record's is kept unless only the set-aside
    /// one's stamps are those of `home`'s cache entry: keeping a stale one would pull the image
    /// again. Pinned by `tests::should_keep_the_image_entry_the_cache_matches_when_both_name_it`.
    ///
    /// Pinned by `tests::should_keep_the_newer_entry_and_every_clone_when_the_base_is_the_same`,
    /// `should_keep_the_base_the_home_holds_when_two_bases_share_a_name` and
    /// `should_keep_the_set_aside_base_when_the_home_holds_neither`.
    fn restore(&mut self, aside: Record, home: &Path) {
        let holds = |name: &str, entry: &BaseEntry| {
            entry.vm_file_identity.is_some()
                && identity(&vm_dir(home, name)) == entry.vm_file_identity
        };
        for (name, mut kept) in aside.bases {
            let Some(entry) = self.bases.get_mut(&name) else {
                self.bases.insert(name, kept);
                continue;
            };
            if entry.base_id == kept.base_id {
                for (clone, instance) in kept.clones {
                    let slot = entry.clones.entry(clone).or_default();
                    if slot.is_none() {
                        *slot = instance;
                    }
                }
                for (clone, disk) in kept.clone_disks {
                    entry.clone_disks.entry(clone).or_insert(disk);
                }
                if kept.state == BaseState::Quarantined {
                    entry.state = BaseState::Quarantined;
                    entry.quarantine = kept.quarantine;
                }
            } else if holds(&name, entry) && !holds(&name, &kept) {
                self.former_clone_disks.append(&mut kept.clone_disks);
                self.keep_names(kept.clones);
            } else {
                self.former_clone_disks.append(&mut entry.clone_disks);
                let dropped = std::mem::replace(entry, kept);
                self.keep_names(dropped.clones);
            }
        }
        for (digest, entry) in aside.images {
            let preferred = self
                .images
                .get(&digest)
                .is_none_or(|kept| !kept.verifies(home, &digest) && entry.verifies(home, &digest));
            if preferred {
                self.images.insert(digest, entry);
            }
        }
        self.former_clone_disks.extend(aside.former_clone_disks);
        self.keep_names(aside.former_clones);
    }
}

/// Whether `id` is a home id: 32 hex digits, and so safe in a file name.
pub(crate) fn home_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The record could not be read or written: callers refuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreadable;

/// The record at `path`; `None` when there is none.
fn read_at(path: &Path) -> Result<Option<Record>, Unreadable> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Unreadable),
    };
    let mut bytes = Vec::new();
    file.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Unreadable)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > LIMIT {
        return Err(Unreadable);
    }
    let record: Record = serde_json::from_slice(&bytes).map_err(|_| Unreadable)?;
    if record.v == VERSION {
        Ok(Some(record))
    } else {
        Err(Unreadable)
    }
}

/// Writes `record` to `path` durably.
fn write_record(path: &Path, record: &Record) -> Result<(), Unreadable> {
    let bytes = serde_json::to_vec_pretty(record).map_err(|_| Unreadable)?;
    write_durably(path, &bytes).map_err(|_| Unreadable)
}

/// The record file and the locks around it, shared by the provider and the image store.
#[derive(Debug)]
pub struct BaseRecords {
    path: PathBuf,
    write: Mutex<()>,
    /// The switch still to be made ([`BaseRecords::switch_to`]).
    switch: Mutex<Option<(Option<String>, PathBuf)>>,
    admission: Arc<AsyncMutex<()>>,
    held: Mutex<BTreeMap<String, Arc<AsyncMutex<()>>>>,
    locks: Arc<Locks>,
    /// The home this record was set aside for; `None` for the working record, which names its own.
    of_home: Option<String>,
    /// The bases that could not be settled yet: their lock was not free, or a call to Tart failed.
    waiting: Mutex<BTreeMap<String, Again>>,
    /// Set once another folder has this record's home id (`Homes::new`).
    keep_clone_disks: AtomicBool,
}

/// The most looks from one failed try to settle a base to the next: five minutes of the looks that
/// composition takes.
const LONGEST_PAUSE: u32 = 60;

/// When a waiting base is tried again, in looks: the pause after its latest failure, and what is left of it.
#[derive(Debug, Clone, Copy, Default)]
struct Again {
    pause: u32,
    left: u32,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A fresh random id (128 bits from the operating system's generator, lowercase hex).
///
/// # Errors
/// The generator could not be read.
pub fn random_id() -> std::io::Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

impl BaseRecords {
    /// The record kept at `path` (absolute, in a private directory).
    #[must_use]
    pub fn open(path: PathBuf) -> Self {
        Self {
            write: Mutex::new(()),
            switch: Mutex::new(None),
            admission: Arc::default(),
            held: Mutex::new(BTreeMap::new()),
            locks: Arc::new(Locks::in_dir(path.with_file_name("locks"))),
            of_home: None,
            waiting: Mutex::default(),
            path,
            keep_clone_disks: AtomicBool::new(false),
        }
    }

    /// From now on no listing may forget a clone's disk: another folder shares the record, and
    /// one folder's listing says nothing of the other's clones.
    pub fn keep_clone_disks(&self) {
        self.keep_clone_disks.store(true, Ordering::Relaxed);
    }

    /// Whether [`BaseRecords::keep_clone_disks`] was called.
    #[must_use]
    pub fn keeps_clone_disks(&self) -> bool {
        self.keep_clone_disks.load(Ordering::Relaxed)
    }

    /// Where it is kept.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Its directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        self.path.parent().unwrap_or_else(|| Path::new("/"))
    }

    /// The home this record is of; `None` when that is not known.
    fn home(&self) -> Option<String> {
        let named = || self.read().ok().and_then(|record| record.home);
        self.of_home.clone().or_else(named)
    }

    /// Takes the lock of `on` in this record's home ([`Locks::take`]).
    ///
    /// # Errors
    /// [`NotTaken`]: nothing may be done to `on`.
    pub async fn lock(&self, on: &OpenTarget) -> Result<Held, NotTaken> {
        self.locks.take(self.home().as_deref(), on).await
    }

    /// Takes the lock of `on` when it is free now ([`Locks::try_take`]).
    ///
    /// # Errors
    /// [`NotTaken`]: nothing may be done to `on`.
    pub fn try_lock(&self, on: &OpenTarget) -> Result<Held, NotTaken> {
        self.locks.try_take(self.home().as_deref(), on)
    }

    /// What is still to be done to the images and bases of this home: what processes of an earlier
    /// run work on, and the bases that wait to be settled after one. Pinned by
    /// `tests/tart/images/leftover.rs::should_name_a_base_until_it_was_settled_when_its_process_has_ended`.
    ///
    /// # Errors
    /// The locks do not read.
    pub fn left_open(&self) -> std::io::Result<Vec<OpenEffect>> {
        // first the bases that wait: one that is settled in between then shows as it is
        let waiting = self.waiting();
        let mut left = self.locks.left(self.home().as_deref())?;
        for name in waiting {
            let on = BaseName::new(&name).map(OpenTarget::Base);
            let Ok(on) = on.map_err(drop) else { continue };
            if left.iter().all(|effect| effect.on != on) {
                let by = OpenBy::Queue;
                left.push(OpenEffect { on, by });
            }
        }
        Ok(left)
    }

    /// The bases that wait to be settled.
    #[must_use]
    pub fn waiting(&self) -> BTreeSet<String> {
        lock(&self.waiting).keys().cloned().collect()
    }

    /// `base` waits to be settled, from the next look on.
    pub(crate) fn waits(&self, base: &str) {
        lock(&self.waiting).entry(base.to_owned()).or_default();
    }

    /// `base` could not be settled: it waits, and each time in a row for twice as many looks as before.
    pub(crate) fn failed(&self, base: &str) {
        let mut waiting = lock(&self.waiting);
        let again = waiting.entry(base.to_owned()).or_default();
        again.pause = (again.pause * 2).clamp(1, LONGEST_PAUSE);
        again.left = again.pause;
    }

    /// `base` waits no more.
    pub(crate) fn settled(&self, base: &str) {
        lock(&self.waiting).remove(base);
    }

    /// The waiting bases that this look is to try. Counted in looks, so that no clock is needed. Pinned by
    /// `tests::should_look_less_often_when_a_base_cannot_be_settled`.
    pub(crate) fn due(&self) -> Vec<String> {
        let mut due = Vec::new();
        for (base, again) in lock(&self.waiting).iter_mut() {
            again.left = again.left.saturating_sub(1);
            if again.left == 0 {
                due.push(base.clone());
            }
        }
        due
    }

    /// Waits until no other effect holds `base`, then holds it until the guard drops.
    pub async fn hold(&self, base: &str) -> OwnedMutexGuard<()> {
        let mutex = Arc::clone(lock(&self.held).entry(base.to_owned()).or_default());
        mutex.lock_owned().await
    }

    /// The single admission lock: clone admission and eviction never run at once.
    pub async fn admit(&self) -> OwnedMutexGuard<()> {
        Arc::clone(&self.admission).lock_owned().await
    }

    /// The record as it is on disk; empty when there is none.
    ///
    /// # Errors
    /// [`Unreadable`]: it cannot be read, is too large, does not parse or is of another version,
    /// or a switch asked for ([`BaseRecords::switch_to`]) still cannot be made.
    pub fn read(&self) -> Result<Record, Unreadable> {
        self.settle()?;
        self.load()
    }

    /// Makes the working record that of the `TART_HOME` at `tart_home` ([`BaseRecords::use_home`]),
    /// and holds the record until that is done: while it cannot be, every read and update is
    /// [`Unreadable`], as for a record that does not read, and each tries again. So no listing
    /// of this folder can forget the bases of another. Pinned by
    /// `tests::should_hold_the_record_when_the_switch_cannot_be_made`.
    ///
    /// # Errors
    /// [`Unreadable`]: it could not be made now.
    pub fn switch_to(&self, home: Option<&str>, tart_home: &Path) -> Result<(), Unreadable> {
        *lock(&self.switch) = Some((home.map(str::to_owned), tart_home.to_path_buf()));
        self.settle()
    }

    fn settle(&self) -> Result<(), Unreadable> {
        let mut switch = lock(&self.switch);
        if let Some((home, tart_home)) = switch.as_ref() {
            self.use_home(home.as_deref(), tart_home)?;
            *switch = None;
        }
        Ok(())
    }

    fn load(&self) -> Result<Record, Unreadable> {
        Ok(read_at(&self.path)?.unwrap_or_default())
    }

    /// Notes the clones' names a listing of the record's folder showed, each with its instance
    /// id. Pinned by `tests/tart/homes.rs::
    /// should_note_the_names_in_that_homes_own_record_when_an_older_home_is_listed`.
    ///
    /// # Errors
    /// [`Unreadable`]: the record could not be read or written.
    pub fn note(&self, shown: &[(String, Option<String>)]) -> Result<(), Unreadable> {
        let new = self.read()?.unnoted(shown);
        if new.is_empty() {
            return Ok(());
        }
        self.update(|record| record.keep_names(new))
    }

    /// Whether a base of the record is half made or half deleted. A record that does not read
    /// counts as one.
    #[must_use]
    pub fn has_unsettled(&self) -> bool {
        self.read().map_or(true, |record| {
            record
                .bases
                .values()
                .any(|entry| !matches!(entry.state, BaseState::Ready | BaseState::Quarantined))
        })
    }

    /// The records set aside for other homes that hold a base, each with its home id and file,
    /// in the order of the ids; one that does not read counts as holding one. Pinned by
    /// `tests::should_list_the_records_set_aside_when_they_hold_bases`.
    ///
    /// # Errors
    /// [`Unreadable`]: their directory cannot be listed.
    pub fn others(&self) -> Result<Vec<(String, PathBuf)>, Unreadable> {
        let mut others = self.set_aside_ids()?;
        others.retain(|(_, path)| {
            read_at(path).map_or(true, |record| record.is_some_and(|r| !r.bases.is_empty()))
        });
        Ok(others)
    }

    /// Every record set aside, with or without a base, each with its home id and file, in the
    /// order of the ids: a folder a run used is known by its id even when its record is empty.
    /// Pinned by `tests::should_list_the_records_set_aside_when_they_hold_bases`.
    ///
    /// # Errors
    /// [`Unreadable`]: their directory cannot be listed.
    pub fn set_aside_ids(&self) -> Result<Vec<(String, PathBuf)>, Unreadable> {
        let Some(stem) = self.path.file_stem().and_then(|s| s.to_str()) else {
            return Err(Unreadable);
        };
        let entries = match fs::read_dir(self.dir()) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(Unreadable),
        };
        let mut others = Vec::new();
        for entry in entries {
            let path = entry.map_err(|_| Unreadable)?.path();
            let id = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix(stem)?.strip_prefix('.'))
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| home_id(id))
                .map(str::to_owned);
            if let Some(id) = id {
                others.push((id, path));
            }
        }
        others.sort();
        Ok(others)
    }

    /// The records of the home `id` set aside, as a registry of their own: what a provider
    /// over that home reads its clones' disks from. `None` for an id no file can be named for.
    #[must_use]
    pub fn of_home(&self, id: &str) -> Option<Self> {
        let path = self.aside(id).ok()?;
        Some(Self {
            locks: Arc::clone(&self.locks),
            of_home: Some(id.to_owned()),
            ..Self::open(path)
        })
    }

    /// The record set aside for the home `id`.
    fn aside(&self, id: &str) -> Result<PathBuf, Unreadable> {
        let stem = self.path.file_stem().and_then(|s| s.to_str());
        match stem {
            Some(stem) if home_id(id) => Ok(self.dir().join(format!("{stem}.{id}.json"))),
            _ => Err(Unreadable),
        }
    }

    /// Makes the working record that of the `TART_HOME` at `tart_home`, whose id is `home`,
    /// `None` when the folder has no id. Run at every start, before anything reads the record. In three durable
    /// steps, after any of which a crash loses nothing: the record at hand is set aside for its
    /// own home, the working file is written with this home's, and this home's file aside is
    /// removed. The `home` field alone says whose the working file is.
    ///
    /// A record naming no home is this home's, with what was set aside for it
    /// (`Record::restore`). Without an id, a
    /// record that names a home is set aside and then goes on unnamed, as before this field: what
    /// the folder does not list is forgotten from the working file, and the file aside restores
    /// it. Pinned by `tests::should_restore_a_homes_record_when_the_home_is_configured_again`,
    /// `should_lose_nothing_when_a_start_on_another_home_is_cut_at_any_step` and
    /// `should_keep_a_named_homes_record_when_a_run_cannot_tell_its_home`.
    ///
    /// # Errors
    /// [`Unreadable`]: a record could not be read or written, or names a home by something that
    /// is no id.
    pub fn use_home(&self, home: Option<&str>, tart_home: &Path) -> Result<(), Unreadable> {
        let _writer = lock(&self.write);
        let mut record = self.load()?;
        let other = record
            .home
            .clone()
            .filter(|named| Some(named.as_str()) != home);
        if let Some(other) = &other {
            write_record(&self.aside(other)?, &record)?;
        }
        let Some(home) = home else {
            if record.home.take().is_some() {
                write_record(&self.path, &record)?;
            }
            return Ok(());
        };
        let aside = self.aside(home)?;
        if record.home.as_deref() != Some(home) {
            let kept = read_at(&aside)?;
            if other.is_some() {
                record = kept.unwrap_or_default();
            } else if let Some(kept) = kept {
                record.restore(kept, tart_home);
            }
            record.home = Some(home.to_owned());
            write_record(&self.path, &record)?;
        }
        match fs::remove_file(&aside) {
            Ok(()) => File::open(self.dir())
                .and_then(|dir| dir.sync_all())
                .map_err(|_| Unreadable),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err(Unreadable),
        }
    }

    /// The record set aside for the home whose id is `home`; `None` when there is none.
    ///
    /// # Errors
    /// [`Unreadable`]: it cannot be read, or `home` is no id.
    pub fn set_aside(&self, home: &str) -> Result<Option<Record>, Unreadable> {
        read_at(&self.aside(home)?)
    }

    /// Reads the record, applies `change` and writes it back durably, one writer at a time.
    ///
    /// # Errors
    /// [`Unreadable`]: it could not be read or written; nothing was changed on disk.
    pub fn update<T>(&self, change: impl FnOnce(&mut Record) -> T) -> Result<T, Unreadable> {
        self.settle()?;
        let _writer = lock(&self.write);
        let mut record = self.load()?;
        let out = change(&mut record);
        write_record(&self.path, &record)?;
        Ok(out)
    }

    fn manifest_path(&self, digest: &ImageDigest) -> PathBuf {
        let name = digest.as_str().replace(':', "-");
        self.dir().join("manifests").join(format!("{name}.json"))
    }

    /// Keeps `raw`, the verified manifest of `digest`.
    ///
    /// # Errors
    /// [`Unreadable`]: it does not match the digest, or could not be written.
    pub fn keep_manifest(&self, digest: &ImageDigest, raw: &[u8]) -> Result<(), Unreadable> {
        if !matches(raw, digest) {
            return Err(Unreadable);
        }
        write_durably(&self.manifest_path(digest), raw).map_err(|_| Unreadable)
    }

    /// The kept manifest of `digest`, only when its bytes still hash to it.
    #[must_use]
    pub fn manifest(&self, digest: &ImageDigest) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        File::open(self.manifest_path(digest))
            .ok()?
            .take(u64::try_from(MANIFEST_LIMIT).unwrap_or(u64::MAX) + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        matches(&bytes, digest).then_some(bytes)
    }
}

/// Writes `bytes` to a temporary `0600` file beside `path`, syncs it, renames it over `path`
/// and syncs the directory (created `0700` when missing).
fn write_durably(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::from(ErrorKind::InvalidInput))?;
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| std::io::Error::from(ErrorKind::InvalidInput))?;
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let written = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .and_then(|()| fs::rename(&tmp, path))
        .and_then(|()| File::open(dir)?.sync_all());
    if written.is_err() {
        let _removed = fs::remove_file(&tmp);
    }
    written
}

#[cfg(test)]
mod tests {
    use mayfly_domain::Sample;

    use super::*;

    #[test]
    fn should_look_less_often_when_a_base_cannot_be_settled() {
        // given: a base that waits for its lock, and one whose settling fails each time
        let records = BaseRecords::open(PathBuf::from("bases.json"));
        records.waits("held");
        records.failed("fails");

        // when: composition looks 200 times
        let mut looks = BTreeMap::from([("held", Vec::new()), ("fails", Vec::new())]);
        for look in 1..=200 {
            for base in records.due() {
                if base == "fails" {
                    records.failed(&base);
                }
                looks
                    .entry(if base == "held" { "held" } else { "fails" })
                    .or_default()
                    .push(look);
            }
        }
        records.settled("fails");

        // then: twice as long each time, up to 60 looks; and a look at a lock costs nothing
        assert_eq!(looks["fails"], [1, 3, 7, 15, 31, 63, 123, 183]);
        assert_eq!(looks["held"].len(), 200);
        assert_eq!(records.waiting(), BTreeSet::from(["held".to_owned()]));
    }

    fn entry() -> BaseEntry {
        BaseEntry {
            base_id: "00".repeat(16),
            deployment_id: "deployment".to_owned(),
            source_ref: format!("registry.example/a@{}", ImageDigest::sample()),
            source_digest: ImageDigest::sample(),
            tart_version: "2.41.1".to_owned(),
            runner_version: "2.330.0".to_owned(),
            runner_sha256: "5a".repeat(32),
            launcher_revision: None,
            launcher_sha256: None,
            build_recipe_version: RECIPE_VERSION,
            state: BaseState::Ready,
            quarantine: None,
            vm_mac: Some("0a:00:00:00:00:01".to_owned()),
            vm_file_identity: None,
            final_fingerprint: None,
            signature: Signature {
                policy: SignaturePolicy::DigestOnly,
                result: SignatureResult::NotChecked,
            },
            clones: BTreeMap::from([("mf-a".to_owned(), None)]),
            clone_disks: BTreeMap::new(),
        }
    }

    #[test]
    fn should_read_back_the_record_when_it_was_written() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let records = BaseRecords::open(dir.path().join("state/bases.json"));
        let empty = records.read();

        // when
        let written = records.update(|r| r.bases.insert("mfb-a".to_owned(), entry()));
        let reopened = BaseRecords::open(records.path().to_path_buf()).read();

        // then
        assert_eq!(empty, Ok(Record::default()));
        assert_eq!(written, Ok(None));
        let expected = Record {
            v: VERSION,
            home: None,
            bases: BTreeMap::from([("mfb-a".to_owned(), entry())]),
            images: BTreeMap::new(),
            former_clone_disks: BTreeMap::new(),
            former_clones: BTreeMap::new(),
        };
        assert_eq!(reopened, Ok(expected));
    }

    #[test]
    fn should_refuse_a_record_when_it_does_not_parse_or_has_another_version() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let path = dir.path().join("bases.json");
        let records = BaseRecords::open(path.clone());
        let bodies: [&[u8]; 3] = [b"{not json", br#"{"v":2,"bases":{}}"#, b""];

        for body in bodies {
            fs::write(&path, body).expect("write");

            // when
            let read = records.read();
            let updated = records.update(|r| r.bases.clear());

            // then
            assert_eq!(read, Err(Unreadable));
            assert_eq!(updated, Err(Unreadable));
            assert_eq!(fs::read(&path).expect("unchanged"), body);
        }
    }

    const A: &str = "0000000000000000000000000000000a";
    const B: &str = "0000000000000000000000000000000b";
    /// A Tart folder that holds no VM.
    fn nowhere() -> &'static Path {
        Path::new("/nowhere")
    }

    fn names(records: &BaseRecords) -> Vec<String> {
        records.read().expect("read").bases.into_keys().collect()
    }

    fn add(records: &BaseRecords, name: &str) {
        records
            .update(|r| r.put_base(name, entry()))
            .expect("write");
    }

    #[test]
    fn should_list_the_records_set_aside_when_they_hold_bases() {
        // given: home A's record aside with a base, B's in use, one aside without a base
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let records = BaseRecords::open(dir.path().join("bases.json"));
        records.use_home(Some(A), nowhere()).expect("A");
        add(&records, "mfb-a");
        records.use_home(Some(B), nowhere()).expect("B");
        add(&records, "mfb-b");
        let empty = "0000000000000000000000000000000e";
        let aside = records.aside(empty).expect("a path");
        write_record(&aside, &Record::default()).expect("no base");

        // when
        let others = records.others().expect("listed");
        let ids = records.set_aside_ids().expect("listed");

        // then: both with a base and without are known by id, one holds evidence
        let a = records.aside(A).expect("a path");
        assert_eq!(others, [(A.to_owned(), a.clone())]);
        assert_eq!(ids, [(A.to_owned(), a), (empty.to_owned(), aside)]);
    }

    #[test]
    fn should_keep_the_name_of_a_clone_when_its_base_is_forgotten() {
        // given: a base with one clone whose instance is not known
        let mut record = Record::default();
        record.bases.insert("mfb-a".to_owned(), entry());

        // when
        record.forget_base("mfb-a");

        // then: kept until a complete listing lacks it
        assert_eq!(record.former_clones.keys().collect::<Vec<_>>(), ["mf-a"]);
        record.prune_clone_disks(&BTreeSet::new());
        assert!(record.former_clones.is_empty());
    }

    #[test]
    fn should_hold_the_record_when_the_switch_cannot_be_made() {
        // given: home A's record in use, and home B's aside damaged
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let records = BaseRecords::open(dir.path().join("bases.json"));
        records.use_home(Some(A), nowhere()).expect("A");
        add(&records, "mfb-a");
        let aside = records.aside(B).expect("a path");
        std::fs::write(&aside, "no registry").expect("damaged");

        // when
        let switched = records.switch_to(Some(B), nowhere());
        let read = records.read().map(|_| ());
        let updated = records.update(|_| ());
        std::fs::remove_file(&aside).expect("mended");
        let mended = names(&records);

        // then: nothing was read or written as B's until it could be
        assert_eq!(switched, Err(Unreadable));
        assert_eq!(read, Err(Unreadable));
        assert_eq!(updated, Err(Unreadable));
        assert!(mended.is_empty(), "{mended:?}");
        assert!(records.aside(A).expect("a path").exists());
    }

    #[test]
    fn should_restore_a_homes_record_when_the_home_is_configured_again() {
        // given: a record of an earlier build, then used in home A
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let records = BaseRecords::open(dir.path().join("bases.json"));
        add(&records, "mfb-a");
        records.use_home(Some(A), nowhere()).expect("A");

        // when
        records.use_home(Some(B), nowhere()).expect("B");
        let in_b = names(&records);
        add(&records, "mfb-b");
        records.use_home(Some(A), nowhere()).expect("A again");

        // then
        assert!(in_b.is_empty(), "{in_b:?}");
        assert_eq!(names(&records), ["mfb-a"]);
        assert!(!records.aside(A).expect("a path").exists());
        assert!(records.aside(B).expect("a path").exists());
    }

    #[test]
    fn should_lose_nothing_when_a_start_on_another_home_is_cut_at_any_step() {
        // given: home B's record aside, the working file home A's
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let records = BaseRecords::open(dir.path().join("bases.json"));
        records.use_home(Some(B), nowhere()).expect("B");
        add(&records, "mfb-b");
        records.use_home(Some(A), nowhere()).expect("A");
        add(&records, "mfb-a");
        let of_a = records.read().expect("A's");
        let of_b = read_at(&records.aside(B).expect("a path"))
            .expect("read")
            .expect("B's");
        // what a start on B leaves when it ends after its first and after its second write
        let cut = |working: &Record| {
            write_record(records.path(), working).expect("working");
            write_record(&records.aside(A).expect("a path"), &of_a).expect("A aside");
            write_record(&records.aside(B).expect("a path"), &of_b).expect("B aside");
        };

        for working in [&of_a, &of_b] {
            // when: the next start is on either home
            cut(working);
            records.use_home(Some(B), nowhere()).expect("B");
            let on_b = names(&records);
            records.use_home(Some(A), nowhere()).expect("A");
            let back_on_a = names(&records);

            // then
            assert_eq!(
                (on_b, back_on_a),
                (vec!["mfb-b".to_owned()], vec!["mfb-a".to_owned()])
            );
        }
    }

    #[test]
    fn should_keep_a_named_homes_record_when_a_run_cannot_tell_its_home() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let records = BaseRecords::open(dir.path().join("bases.json"));
        records.use_home(Some(A), nowhere()).expect("A");
        add(&records, "mfb-a");

        // when: a run in a folder with no id forgets what it does not list, then A again
        records.use_home(None, nowhere()).expect("no id");
        let unnamed = records.read().expect("read");
        records.update(|r| r.forget_base("mfb-a")).expect("write");
        records.use_home(Some(A), nowhere()).expect("A again");

        // then: the working file went on as it was, unnamed; A's record came back
        assert_eq!(unnamed.home, None);
        assert_eq!(unnamed.bases.len(), 1);
        assert_eq!(names(&records), ["mfb-a"]);
    }

    /// A record of home A set aside holding `aside`, and a working file naming no home that
    /// holds `working`, then home A again with the Tart folder `home`.
    fn restored(
        records: &BaseRecords,
        aside: BaseEntry,
        working: BaseEntry,
        home: &Path,
    ) -> Record {
        records.use_home(Some(A), home).expect("A");
        records
            .update(|r| r.put_base("mfb-a", aside))
            .expect("write");
        records.use_home(None, home).expect("no id");
        records
            .update(|r| r.bases.insert("mfb-a".to_owned(), working))
            .expect("write");
        records.use_home(Some(A), home).expect("A again");
        records.read().expect("read")
    }

    /// A VM directory `mfb-a` in `home`, and the entry that records it.
    fn base_in(home: &Path, base_id: &str) -> BaseEntry {
        let vm = vm_dir(home, "mfb-a");
        fs::create_dir_all(&vm).expect("the VM");
        fs::write(vm.join(crate::verify::DISK_FILE), "disk").expect("the disk");
        BaseEntry {
            base_id: base_id.to_owned(),
            vm_file_identity: identity(&vm),
            ..entry()
        }
    }

    #[test]
    fn should_keep_the_newer_entry_and_every_clone_when_the_base_is_the_same() {
        // given: set aside while being built with one clone, then finished, given another clone
        // and quarantined by a run that could not tell the home
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let records = BaseRecords::open(dir.path().join("bases.json"));
        let clones = |name: &str| BTreeMap::from([(name.to_owned(), None)]);
        let aside = BaseEntry {
            state: BaseState::Customizing,
            clones: clones("mf-a"),
            ..entry()
        };
        let working = BaseEntry {
            state: BaseState::Quarantined,
            clones: clones("mf-b"),
            ..entry()
        };

        // when
        let record = restored(&records, aside, working, nowhere());

        // then
        let base = &record.bases["mfb-a"];
        assert_eq!(base.state, BaseState::Quarantined);
        assert_eq!(base.clones.keys().collect::<Vec<_>>(), ["mf-a", "mf-b"]);
    }

    #[test]
    fn should_keep_the_base_the_home_holds_when_two_bases_share_a_name() {
        // given: the home holds the base the working file records, then the one set aside
        for held_is_working in [true, false] {
            let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
            let records = BaseRecords::open(dir.path().join("bases.json"));
            let held = base_in(dir.path(), "held");
            let gone = BaseEntry {
                base_id: "gone".to_owned(),
                state: BaseState::Quarantined,
                ..entry()
            };
            let (aside, working) = if held_is_working {
                (gone, held)
            } else {
                (held, gone)
            };

            // when
            let record = restored(&records, aside, working, dir.path());

            // then
            let base = &record.bases["mfb-a"];
            assert_eq!(
                (base.base_id.as_str(), base.state),
                ("held", BaseState::Ready),
                "held is working: {held_is_working}"
            );
        }
    }

    #[test]
    fn should_keep_the_image_entry_the_cache_matches_when_both_name_it() {
        // given: a cache entry, the stamps that are its own and two that are not
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let home = dir.path().join("tart");
        let digest = ImageDigest::sample();
        let cache = crate::verify::cache_dir(&home, "registry.example/a", &digest);
        fs::create_dir_all(&cache).expect("the cache entry");
        for file in ["config.json", "nvram.bin", crate::verify::DISK_FILE] {
            fs::write(cache.join(file), file).expect("a cache file");
        }
        let current =
            crate::verify::cache_stamps(&home, "registry.example/a", &digest).expect("the stamps");
        let stale = |size: u64| {
            let mut files = current;
            files[0].size = size;
            files
        };
        let image = |files| ImageEntry {
            source_ref: format!("registry.example/a@{digest}"),
            files,
            signature: Signature {
                policy: SignaturePolicy::DigestOnly,
                result: SignatureResult::NotChecked,
            },
        };

        for (aside, working, expected) in [
            (current, stale(1), current),
            (stale(1), current, current),
            (stale(1), stale(2), stale(2)),
        ] {
            let mut record = Record::default();
            record.images.insert(digest.clone(), image(working));
            let mut set_aside = Record::default();
            set_aside.images.insert(digest.clone(), image(aside));

            // when
            record.restore(set_aside, &home);

            // then
            assert_eq!(record.images[&digest].files, expected);
        }
    }

    #[test]
    fn should_keep_the_set_aside_base_when_the_home_holds_neither() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let records = BaseRecords::open(dir.path().join("bases.json"));
        let named = |base_id: &str| BaseEntry {
            base_id: base_id.to_owned(),
            ..entry()
        };

        // when
        let record = restored(&records, named("aside"), named("working"), nowhere());

        // then
        assert_eq!(record.bases["mfb-a"].base_id, "aside");
    }

    #[test]
    fn should_take_an_earlier_builds_record_as_this_homes_when_it_names_no_home() {
        // given: the file as a build before the field left it
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let path = dir.path().join("bases.json");
        let body = format!(
            r#"{{"v":1,"bases":{{"mfb-a":{{"base_id":"00","deployment_id":"d",
            "source_ref":"registry.example/a","source_digest":"{}","tart_version":"2.41.1",
            "runner_version":"2.330.0","runner_sha256":"5a","build_recipe_version":2,
            "state":"ready","signature":{{"policy":"digest_only","result":"not_checked"}}}}}}}}"#,
            ImageDigest::sample()
        );
        fs::write(&path, body).expect("write");
        let records = BaseRecords::open(path);

        // when
        records.use_home(Some(A), nowhere()).expect("A");

        // then
        assert_eq!(records.read().expect("read").home.as_deref(), Some(A));
        assert_eq!(names(&records), ["mfb-a"]);
    }

    #[test]
    fn should_refuse_a_record_when_its_home_is_no_id() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let path = dir.path().join("bases.json");
        let body: &[u8] = br#"{"v":1,"home":"../elsewhere","bases":{}}"#;
        fs::write(&path, body).expect("write");
        let records = BaseRecords::open(path.clone());

        // when
        let used = records.use_home(Some(A), nowhere());

        // then
        assert_eq!(used, Err(Unreadable));
        assert_eq!(fs::read(&path).expect("unchanged"), body);
    }

    #[test]
    fn should_keep_a_manifest_only_when_it_matches_its_digest_when_kept_and_read() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let records = BaseRecords::open(dir.path().join("bases.json"));
        let raw = b"{}";
        let digest =
            ImageDigest::new(&format!("sha256:{}", crate::verify::sha256_hex(raw))).expect("d");

        // when
        let other = records.keep_manifest(&ImageDigest::sample(), raw);
        let kept = records.keep_manifest(&digest, raw);
        fs::write(records.manifest_path(&digest), b"{ }").expect("tamper");
        let tampered = records.manifest(&digest);

        // then
        assert_eq!(other, Err(Unreadable));
        assert_eq!(kept, Ok(()));
        assert_eq!(tampered, None);
    }

    #[test]
    fn should_draw_distinct_ids_when_asked_twice() {
        // given
        let first = random_id().expect("an id");

        // when
        let second = random_id().expect("an id");

        // then
        assert_eq!(first.len(), 32);
        assert_ne!(first, second);
    }
}
