//! The `VmProvider` and `GuestTransport` ports over several `TART_HOME`s: the current one and
//! those an edit of `tart_home` left VMs in (ADR 0095 decision 10, `formal/recovery.qnt`).
//!
//! A name is looked up in every home before an effect, and routed by what the effect does:
//!
//! - **On an existing VM** (`stop`, `delete`, the runner's status, diagnostics): the one home
//!   that shows the name, with the whole proof, also while another home is unread. Two homes
//!   showing it: refused. A stop or delete that no read home shows the name for, with a home
//!   unread, is not a refusal: nothing is known of it (`Unknown{listing_incomplete}`).
//! - **New work** (`clone_vm`, `start`, `verify`, `launch`): every home read. A clone goes to the
//!   current home, and only when no home shows the name.
//! - **Absence** (a name no home shows): every home read, in two passes, since the homes are
//!   listed one after another and a VM may be moved between two of the listings. So is the
//!   "no such VM" `tart` answers a delete with.
//! - **The look before a stop or delete** (`reobserve`): what the homes that can be read show
//!   of the target; that they show nothing of it follows the rule for absence.
//!
//! A home is unread when its id file is not the expected one (`tart` then never runs on it),
//! when its floor file cannot be raised to the session's floor, when `vms` does not read, when
//! `tart list` fails, or when it does not answer within a bound.
//! The homes are looked at side by side, and a home that ran into its bound is not waited for
//! again ([`OLDER_HOME_BOUND`]). That bound covers what a disk that hangs stalls: the file
//! checks and `tart list`. The `tart get` of each VM in an older home comes after it, under each
//! call's own deadline and a bound they share ([`Homes::described`]): running out of it makes
//! that listing incomplete and does not mark the home, so a look for a name goes on. With one
//! home every call goes straight to its provider, unchecked.
//!
//! A home **given up** ([`Homes::giving_up`]) gets no provider and no `tart` call: a listing
//! reads its `vms` to say which of the names given up with it are there ([`Homes::left`]). Used
//! again, as the current home and later as an older one, it is a home like any other, but its
//! listing leaves those names out and nothing acts on them there, or makes a VM with one.
//!
//! Pinned by `tests/tart/homes.rs`, and the provider and guest contracts run over two homes
//! there.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};

use mayfly_data::FloorStore as _;
use mayfly_data::LeftVm;
use mayfly_data::{
    Ambiguity, BaseName, Diagnostics, DiagnosticsLoss, GuestAnswer, GuestTransport, Inventory,
    InventoryGap, LaunchAnswer, LaunchSecrets, Nonce, OwnershipProof, Reobserved, RunOptions,
    RunnerStatus, SecretHandle, VmError, VmObservation, VmProvider, reobserve,
};
use mayfly_domain::{
    Epoch, Millis, OwnedVmName, ProviderInstanceId, VmNameClass, classify_vm_name,
};

use crate::config::TartConfig;
use crate::floor::FloorFile;
use crate::guest::TartGuestTransport;
use crate::process::blocking::blocking;
use crate::process::gate::{Gate, NoAnswer, side_by_side};
use crate::provider::{Listed, ProbeError, Removal, TartProvider};

/// The file in a `TART_HOME` that says which folder it is.
pub const HOME_ID_FILE: &str = "mayfly-home-id";

/// More than the 32 digits and a newline the id file holds.
const HOME_ID_LIMIT: u64 = 64;

/// What a whole look at an older home may take, its file checks and its listing: a third of
/// the 30 s that a runner status is given, so that a disk that hangs leaves the home that reads
/// the time to answer. The current home keeps the deadlines of its own calls.
pub const OLDER_HOME_BOUND: Duration = Duration::from_secs(10);

/// How many of an older home's VMs are described at once.
const DESCRIBED_AT_ONCE: usize = 4;

/// How long after a look at an older home ran into its bound it is looked at again, so that a
/// dead disk does not cost the bound at every look.
pub const HUNG_HOME_AGAIN: Duration = Duration::from_secs(60);

/// One `TART_HOME` and the provider over it.
#[derive(Debug)]
pub struct Home {
    /// The id its [`HOME_ID_FILE`] must hold. `None` is accepted for the current home only (a
    /// run that records no places): an older home without one is never read, so nothing is
    /// read as absent while it is listed.
    pub id: Option<String>,
    /// The provider whose `tart_home` it is; all share one shim directory.
    pub provider: TartProvider,
}

impl Home {
    fn path(&self) -> &Path {
        &self.provider.config().tart_home
    }
}

/// A folder the operator gave up (`install --replace --leave-vms`).
#[derive(Debug, Clone)]
pub struct GivenUpFolder {
    /// The id it held.
    pub id: String,
    /// Where it was last recorded.
    pub path: PathBuf,
    /// The names given up with it.
    pub names: BTreeSet<String>,
    /// When it was given up, Unix-epoch milliseconds; `None` when no place says.
    pub since_ms: Option<u64>,
}

/// A given-up folder that is no home of this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftAlone {
    /// The id it held.
    pub id: String,
    /// Where it was last recorded; empty when only a record of bases named it.
    pub path: PathBuf,
    /// The names given up with it.
    pub names: Vec<String>,
    /// When it was given up, Unix-epoch milliseconds.
    pub since_ms: Option<u64>,
    /// The last listing found the folder at that path, with its id: it could be used again.
    pub back: bool,
}

/// The homes, the current one first.
#[derive(Debug)]
pub struct Homes {
    list: Vec<Arc<Home>>,
    /// One per home, in the homes' order.
    gates: Vec<Gate>,
    /// An older home's bound, and how long after it ran into it the home is asked again.
    older: (Duration, Duration),
    /// The session's epoch floor, for the older homes' floor files; 0 before one is raised.
    floor: AtomicU64,
    /// What describing the VMs of the older homes may take in one listing or look.
    describe_bound: Duration,
    /// Each home's floor file, in the homes' order; the current home's is not used here.
    floors: Vec<Arc<OlderFloor>>,
    /// The highest floor found in an older home's file above the session's: 0 while none was.
    ahead: watch::Sender<u64>,
    /// What the last listing of every home found wrong.
    report: Mutex<HomesReport>,
    /// The home each `mf-*` VM was last listed in.
    seen: Mutex<BTreeMap<String, usize>>,
    /// The folders given up, each with a gate for its own disk.
    given_up: Vec<(GivenUpFolder, Gate)>,
    /// The names nothing acts on in each home, in the homes' order: those given up with its
    /// folder.
    masked: Vec<BTreeSet<String>>,
    /// What the last listing found of the names given up.
    left: Mutex<Vec<LeftVm>>,
    /// The ids of the given-up folders the last listing found where they were recorded.
    back: Mutex<BTreeSet<String>>,
}

/// An older home's floor file and the floor already raised into it, so that a session writes it
/// once.
#[derive(Debug)]
struct OlderFloor {
    file: FloorFile,
    raised: AtomicU64,
}

impl OlderFloor {
    /// The floor the file holds, when it is above `floor`: a later session acted in this home.
    async fn above(&self, floor: u64) -> Option<u64> {
        let there = self.file.check().await.ok().flatten()?.get();
        (there > floor).then_some(there)
    }

    /// Raises the file to `floor`; `false` when it cannot be, or holds a higher one (a later
    /// session ran there).
    async fn raise(&self, floor: u64) -> bool {
        if self.raised.load(Ordering::Acquire) >= floor {
            return true;
        }
        let raised = self.file.raise(Epoch::new(floor)).await.is_ok();
        if raised {
            self.raised.fetch_max(floor, Ordering::Release);
        }
        raised
    }
}

/// What the last listing of every home found wrong, for `status` and `doctor`. Empty with one
/// home, and before the first listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HomesReport {
    /// The homes not read, with why.
    pub unread: Vec<(PathBuf, Unread)>,
    /// The `mf-*` names two folders show, with the folders.
    pub doubled: Vec<(String, Vec<PathBuf>)>,
    /// The ids two folders have (one is a copy), with the folders.
    pub same_id: Vec<(String, Vec<PathBuf>)>,
}

/// Why a home was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    /// The folder is not there.
    Missing,
    /// The folder, or its id file, cannot be looked at.
    Unreadable,
    /// Its id file is missing or names another id.
    OtherId,
    /// No id was ever recorded for it, so no folder at its path can be told from it.
    Unrecorded,
    /// Its floor file cannot be raised to the session's floor, or holds a higher one.
    Floor,
    /// `tart` could not list it: its `vms` does not read, or `tart` failed.
    Listing,
    /// It did not answer within this long: a disk that hangs.
    NoAnswer(Duration),
    /// Its VMs were not all described within this long: many VMs, or a busy host.
    Slow(Duration),
    /// mayfly's turn to look at it did not come within this long.
    Busy(Duration),
}

impl Unread {
    const fn from_gate(why: NoAnswer, bound: Duration) -> Self {
        match why {
            NoAnswer::Home => Self::NoAnswer(bound),
            NoAnswer::Queue => Self::Busy(bound),
        }
    }
}

/// The names of the entries of `directory`; none when it does not read.
async fn names_in(directory: PathBuf) -> BTreeSet<String> {
    blocking(move || {
        std::fs::read_dir(directory).map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect::<BTreeSet<_>>()
        })
    })
    .await
    .unwrap_or_default()
}

/// Whether a VM of this name is one mayfly may have made.
fn ours(name: &str) -> bool {
    name.starts_with("mf-")
}

/// What one home gave for a listing: the current one describes its VMs itself.
enum Listing {
    Described(Inventory),
    Named(Option<Vec<String>>),
}

/// The homes that could be read, described.
#[derive(Debug, Default)]
struct Readable {
    vms: Vec<VmObservation>,
    /// The `mf-*` names with the home of each.
    ours: BTreeSet<(String, usize)>,
    /// Why the first home not read was not.
    unread: Option<InventoryGap>,
    /// Each home not read.
    skipped: Vec<(usize, Unread)>,
    /// The entries that are folders of their own and were asked.
    own: Vec<usize>,
}

impl Readable {
    fn take(&mut self, index: usize, mut vms: Vec<VmObservation>) {
        self.own.push(index);
        if index > 0 {
            vms.retain(|vm| ours(&vm.name));
        }
        self.ours.extend(
            vms.iter()
                .filter(|vm| ours(&vm.name))
                .map(|vm| (vm.name.clone(), index)),
        );
        self.vms.extend(vms);
    }

    fn skip(&mut self, index: usize, reason: InventoryGap, why: Unread) {
        self.unread.get_or_insert(reason);
        self.skipped.push((index, why));
    }
}

/// What one look for a name found.
#[derive(Debug, Default)]
struct Seen {
    /// The homes that show it, by index.
    holders: Vec<usize>,
    /// Some home was not read, or two passes disagreed.
    unread: bool,
}

impl Seen {
    /// The home an effect on the existing VM goes to: the only one that shows it, or the
    /// current one to answer for a VM that every home was read without. `None`: do nothing.
    fn existing(&self) -> Option<usize> {
        match self.holders[..] {
            [only] => Some(only),
            [] if !self.unread => Some(0),
            _ => None,
        }
    }

    /// [`Seen::existing`] for an effect that makes something, which needs every home read.
    fn new_work(&self) -> Option<usize> {
        self.existing().filter(|_| !self.unread)
    }

    /// Why the effect was refused, nothing done: a home was not seen, which a later try may see (CP-35),
    /// or more than one shows the VM. Pinned by
    /// `tests/tart/homes.rs::should_make_nothing_and_read_no_absence_when_a_home_is_unread` and
    /// `should_act_on_no_vm_and_report_incomplete_when_two_homes_show_its_name`.
    fn refused(&self) -> VmError {
        if self.unread {
            VmError::Unseen
        } else {
            VmError::Definite
        }
    }
}

/// Whether `home`'s id file holds `id`; an error when it cannot be told.
async fn holds_id(home: &Path, id: &str) -> Result<bool, Option<std::io::Error>> {
    let path = home.join(HOME_ID_FILE);
    let id = id.to_owned();
    blocking(move || {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
        let mut text = String::new();
        std::fs::File::open(&path)?
            .take(HOME_ID_LIMIT)
            .read_to_string(&mut text)?;
        Ok::<_, std::io::Error>(text.trim_end_matches('\n') == id)
    })
    .await
}

/// What one entry gave in a pass over the homes.
#[derive(Debug)]
enum Looked<T> {
    /// A folder no earlier entry is, and what was asked of it.
    Own(T),
    /// The folder an earlier entry is now, holding the id of both: listed through that one.
    Repeat,
    /// Its folder could not be read, is not the one it stands for, or did not answer.
    Unread(Unread),
}

/// Whether the folder at `tart_home` holds `id` in its [`HOME_ID_FILE`] now; an id file that
/// does not read counts as not.
pub async fn holds_home_id(tart_home: &std::path::Path, id: &str) -> bool {
    matches!(holds_id(tart_home, id).await, Ok(true))
}

/// Which folder `home` is now, by a live `stat` (device numbers are reused, so none is
/// remembered), when `tart` may run on it: it holds the id it stands for. Only the current home
/// may stand for none.
async fn identify(home: Arc<Home>, current: bool) -> Result<(u64, u64), Unread> {
    use std::os::unix::fs::MetadataExt;
    let path = home.path().to_path_buf();
    let folder = blocking(move || std::fs::metadata(path).map(|meta| (meta.dev(), meta.ino())))
        .await
        .map_err(|error| match error.map(|error| error.kind()) {
            Some(ErrorKind::NotFound) => Unread::Missing,
            _ => Unread::Unreadable,
        })?;
    match &home.id {
        Some(id) => match holds_id(home.path(), id).await {
            Ok(true) => Ok(folder),
            Ok(false) => Err(Unread::OtherId),
            Err(_) => Err(Unread::Unreadable),
        },
        // accepted for the current home only, which every run lists
        None if current => Ok(folder),
        None => Err(Unread::Unrecorded),
    }
}

impl Homes {
    /// The current home and the older ones; an older entry with the path and id of one already
    /// in the list is dropped. One path with another id is another folder, which is not there
    /// while this one is (`tests/tart/homes.rs::
    /// should_count_a_home_unread_when_another_folder_took_its_path`). Two paths that are one folder both stay, and each pass lists the folder
    /// once: a link may be retargeted, or a disk mounted over one of them, and they are two
    /// folders from then on. Pinned by
    /// `tests/tart/homes.rs::should_list_a_folder_once_when_it_is_given_twice` and
    /// `should_stop_counting_on_one_folder_when_a_link_is_retargeted`.
    ///
    /// Two entries with one id (a copied folder) share one record of bases, so neither's
    /// listing may forget what it holds of clones: it is kept (`tests/tart/images.rs::
    /// should_keep_a_gone_clones_disk_when_two_homes_have_one_id`).
    #[must_use]
    pub fn new(current: Home, older: Vec<Home>) -> Self {
        Self::bounded(current, older, OLDER_HOME_BOUND, HUNG_HOME_AGAIN)
    }

    /// [`Homes::new`] with the bound of an older home and the wait after it, for tests.
    #[must_use]
    pub fn bounded(current: Home, older: Vec<Home>, bound: Duration, again: Duration) -> Self {
        let mut list = vec![current];
        for home in older {
            if !list
                .iter()
                .any(|known| known.path() == home.path() && known.id == home.id)
            {
                list.push(home);
            }
        }
        for (index, home) in list.iter().enumerate() {
            let shared = home.id.is_some()
                && list
                    .iter()
                    .enumerate()
                    .any(|(other, known)| other != index && known.id == home.id);
            if shared {
                home.provider.bases().keep_clone_disks();
            }
        }
        let gates: Vec<Gate> = list.iter().map(|_| Gate::new()).collect();
        if list.len() > 1 {
            list[0].provider.reads().bound_by(gates[0].clone());
        }
        let floors = list
            .iter()
            .map(|home| {
                Arc::new(OlderFloor {
                    file: FloorFile::in_home(home.path()),
                    raised: AtomicU64::new(0),
                })
            })
            .collect();
        Self {
            floors,
            gates,
            list: list.into_iter().map(Arc::new).collect(),
            older: (bound, again),
            // half as long again as a look: with the two looks of a listing it stays about
            // within the 30 s a listing is given
            describe_bound: bound + bound / 2,
            floor: AtomicU64::new(0),
            ahead: watch::channel(0).0,
            report: Mutex::default(),
            seen: Mutex::default(),
            given_up: Vec::new(),
            masked: Vec::new(),
            left: Mutex::default(),
            back: Mutex::default(),
        }
    }

    /// The homes with the folders given up. A folder used again since may also be among the
    /// homes, current or older: it keeps its names. Pinned by
    /// `tests/tart/homes.rs::should_neither_list_nor_touch_a_given_up_vm_when_its_folder_is_set_back`,
    /// `should_neither_list_nor_touch_a_given_up_vm_when_its_folder_is_older_again`
    /// and `should_say_what_a_given_up_folder_holds_when_it_is_listed`.
    #[must_use]
    pub fn giving_up(mut self, folders: Vec<GivenUpFolder>) -> Self {
        self.masked = self
            .list
            .iter()
            .map(|home| {
                folders
                    .iter()
                    .filter(|folder| home.id.as_ref() == Some(&folder.id))
                    .flat_map(|folder| folder.names.iter().cloned())
                    .collect()
            })
            .collect();
        self.given_up = folders
            .into_iter()
            .map(|folder| (folder, Gate::new()))
            .collect();
        self
    }

    /// What the last listing found of the names given up, one entry per name and folder.
    #[must_use]
    pub fn left(&self) -> Vec<LeftVm> {
        self.left
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The given-up VMs the last listing saw, by folder: where each folder is now and the names.
    /// Pinned by
    /// `tests/tart/homes.rs::should_say_what_a_given_up_folder_holds_when_it_is_listed`.
    #[must_use]
    pub fn still_there(&self) -> Vec<(PathBuf, Vec<String>)> {
        let left = self.left();
        self.given_up
            .iter()
            .filter_map(|(folder, _)| {
                let names: Vec<String> = left
                    .iter()
                    .filter(|vm| vm.seen && vm.home == folder.id)
                    .map(|vm| vm.name.clone())
                    .collect();
                (!names.is_empty()).then(|| (self.where_is(folder).to_path_buf(), names))
            })
            .collect()
    }

    /// Where `folder` is now, when it is one of the homes; else where it was last recorded.
    fn where_is<'a>(&'a self, folder: &'a GivenUpFolder) -> &'a Path {
        self.list
            .iter()
            .find(|home| home.id.as_ref() == Some(&folder.id))
            .map_or(folder.path.as_path(), |home| home.path())
    }

    /// Whether nothing may be done to `name` in home `index`.
    fn gave_up(&self, index: usize, name: &str) -> bool {
        self.masked
            .get(index)
            .is_some_and(|names| names.contains(name))
    }

    /// Whether `name` is left alone in some home: nothing is read as absent or made under it.
    fn frozen(&self, name: &str) -> bool {
        // a given-up folder that is not listed counts too: its VM may run there unseen
        self.masked.iter().any(|names| names.contains(name))
            || self
                .given_up
                .iter()
                .any(|(folder, _)| folder.names.contains(name))
    }

    /// The folders given up that are no home of this run, each with the names given up with it.
    /// Pinned by
    /// `tests/tart/homes.rs::should_say_which_folders_are_left_alone_when_one_is_not_listed`.
    #[must_use]
    pub fn left_alone(&self) -> Vec<LeftAlone> {
        let back = self.back.lock().unwrap_or_else(PoisonError::into_inner);
        self.given_up
            .iter()
            .filter(|(folder, _)| {
                !self
                    .list
                    .iter()
                    .any(|home| home.id.as_ref() == Some(&folder.id))
            })
            .map(|(folder, _)| LeftAlone {
                id: folder.id.clone(),
                path: folder.path.clone(),
                names: folder.names.iter().cloned().collect(),
                since_ms: folder.since_ms,
                back: back.contains(&folder.id),
            })
            .collect()
    }

    /// Reads the `vms` and the id file of each folder given up, and nothing else of it. One that
    /// does not answer within an older home's bound shows nothing: its names are then not seen,
    /// and it is not told to be back.
    async fn look_left(&self) {
        let (bound, again) = self.older;
        // side by side: folders that hang must not use up a listing's time one after another
        let looks = self
            .given_up
            .iter()
            .map(|(folder, gate)| {
                let path = self.where_is(folder);
                // known by a record of bases alone: there is no path to look at
                let vms = (!path.as_os_str().is_empty()).then(|| path.join("vms"));
                let gate = gate.clone();
                let (path, id) = (path.to_path_buf(), folder.id.clone());
                async move {
                    match vms {
                        Some(vms) => gate
                            .ask(bound, again, async move {
                                (names_in(vms).await, holds_home_id(&path, &id).await)
                            })
                            .await
                            .ok(),
                        None => None,
                    }
                }
            })
            .collect();
        let held: Vec<_> = side_by_side(looks).await;
        let mut left = Vec::new();
        let mut back = BTreeSet::new();
        for ((folder, _), held) in self.given_up.iter().zip(held) {
            let (held, there) = held.flatten().unwrap_or_default();
            if there {
                back.insert(folder.id.clone());
            }
            left.extend(folder.names.iter().map(|name| LeftVm {
                name: name.clone(),
                home: folder.id.clone(),
                seen: held.contains(name),
            }));
        }
        *self.left.lock().unwrap_or_else(PoisonError::into_inner) = left;
        *self.back.lock().unwrap_or_else(PoisonError::into_inner) = back;
    }

    /// The session's floor is `epoch`: an older home gets it in its own floor file before
    /// anything is done there.
    pub fn floor_raised(&self, epoch: Epoch) {
        self.floor.fetch_max(epoch.get(), Ordering::Release);
    }

    /// The floors of the older homes that can be read, the highest; 0 when none holds one. A
    /// start takes it where it is above its own, so a journal behind a session that acted in
    /// an older home is safe mode. Each home is looked at as a listing does, so a disk that
    /// hangs holds it no longer than a listing. Pinned by
    /// `tests/tart/homes.rs::should_give_the_highest_floor_of_the_older_homes_when_they_read`.
    pub async fn older_floor(&self) -> Epoch {
        let looked = self
            .each(|home| async move {
                let file = FloorFile::in_home(home.path());
                blocking(move || Ok::<_, ()>(file.stored().ok().flatten()))
                    .await
                    .ok()
                    .flatten()
            })
            .await;
        let older = looked
            .into_iter()
            .skip(1)
            .filter_map(|looked| match looked {
                Looked::Own(floor) => floor,
                Looked::Repeat | Looked::Unread(_) => None,
            });
        older.max().unwrap_or(Epoch::new(0))
    }

    /// The highest floor a look has found in an older home's file above the session's, 0 while
    /// none was: a home that came back with a later session's floor ends the session
    /// (`formal/recovery.qnt`'s `homeAheadEndsSession`). Pinned by
    /// `tests/tart/homes.rs::should_report_the_floor_when_an_older_home_is_ahead_of_the_session`.
    #[must_use]
    pub fn ahead(&self) -> watch::Receiver<u64> {
        self.ahead.subscribe()
    }

    /// The folder each `mf-*` VM was last listed in, by name; empty with one home only. A VM
    /// of a home the last listing did not read keeps the folder it had. Pinned by
    /// `tests/tart/homes.rs::should_say_which_home_each_vm_is_in_when_one_is_later_unread`.
    #[must_use]
    pub fn folders(&self) -> BTreeMap<String, PathBuf> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(name, &index)| (name.clone(), self.list[index].path().to_path_buf()))
            .collect()
    }

    /// Notes where this listing saw each VM.
    fn note_seen(&self, readable: &Readable) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let unread: BTreeSet<usize> = readable.skipped.iter().map(|(index, _)| *index).collect();
        seen.retain(|_, index| unread.contains(index));
        // the current home's listing has its bases and foreign VMs too
        seen.extend(readable.ours.iter().filter(|(name, _)| ours(name)).cloned());
    }

    /// What the last listing found wrong.
    #[must_use]
    pub fn report(&self) -> HomesReport {
        self.report
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether something may be done in home `index`: its floor file holds the session's floor
    /// (ADR 0026: no effect in a home below its floor; `formal/recovery.qnt`'s
    /// `noEffectInAHomeBelowItsFloor`). The current home's is raised as the session is entered,
    /// an older one's by the look that finds the home ([`Homes::each`]), which counts it unread
    /// when that fails. Pinned by
    /// `tests/tart/homes.rs::should_raise_an_older_homes_floor_when_acting_there`.
    fn ready(&self, index: usize) -> bool {
        index == 0
            || self.floors[index].raised.load(Ordering::Acquire)
                >= self.floor.load(Ordering::Acquire)
    }

    /// Whether nothing may be done for `name` with home `index`: it is left alone there, or in
    /// another home while no home shows it, so that no call answers as if it had acted on it.
    /// Pinned by `tests/tart/homes.rs::
    /// should_neither_list_nor_touch_a_given_up_vm_when_its_folder_is_older_again` and
    /// `should_reach_no_guest_of_a_given_up_vm_when_its_folder_is_older_again`.
    fn refuses(&self, index: usize, name: &str, seen: Option<&Seen>) -> bool {
        self.gave_up(index, name)
            || seen.is_some_and(|seen| seen.holders.is_empty() && self.frozen(name))
    }

    /// The home a call for `name` goes to, `pick` choosing among what a look saw (`None`: one
    /// home only). A name left alone is [`VmError::Definite`] before an unread home is
    /// [`VmError::Unseen`]: waiting would not change the answer.
    fn route(
        &self,
        name: &str,
        seen: Option<&Seen>,
        pick: fn(&Seen) -> Option<usize>,
    ) -> Result<usize, VmError> {
        if seen.is_some_and(|seen| seen.holders.is_empty() && self.frozen(name)) {
            return Err(VmError::Definite);
        }
        let index = match seen {
            None => 0,
            Some(seen) => pick(seen).ok_or_else(|| seen.refused())?,
        };
        if self.gave_up(index, name) {
            return Err(VmError::Definite);
        }
        Ok(index)
    }

    /// How many homes there are.
    #[must_use]
    pub fn count(&self) -> usize {
        self.list.len()
    }

    /// The guest transport over the same homes, one made by `transport` for each home's
    /// configuration.
    pub fn guest<S: LaunchSecrets>(
        self: &Arc<Self>,
        transport: impl Fn(TartConfig) -> TartGuestTransport<S>,
    ) -> HomesGuest<S> {
        HomesGuest {
            homes: Arc::clone(self),
            guests: self
                .list
                .iter()
                .map(|home| {
                    transport(home.provider.config().clone())
                        .reading(Arc::clone(home.provider.reads()))
                })
                .collect(),
        }
    }

    fn current(&self) -> &Home {
        &self.list[0]
    }

    /// Looks at every home at once and asks `question` of each that `tart` may run on: the one
    /// helper of every pass, so that no pass reads a folder another would not. An entry whose
    /// folder an earlier one is counts as a repeat only when it holds its own id: a path that
    /// leads to another home now is unread, not skipped. Pinned by `tests/tart/homes.rs::
    /// should_count_a_home_unread_when_its_path_leads_to_another_home_now`.
    ///
    /// An older home gets the session's floor here, before anything it shows is used: one whose
    /// floor file cannot be raised is unread, so nothing there is refused and nothing is read as
    /// absent (`should_report_incomplete_when_an_older_homes_floor_cannot_be_raised`).
    async fn each<T, F>(&self, question: impl Fn(Arc<Home>) -> F) -> Vec<Looked<T>>
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let visits: Vec<_> = self
            .list
            .iter()
            .zip(&self.gates)
            .enumerate()
            .map(|(index, (home, gate))| {
                let (home, gate) = (Arc::clone(home), gate.clone());
                let asked = question(Arc::clone(&home));
                let (bound, again) = self.older;
                let older_floor = Arc::clone(&self.floors[index]);
                let floor = self.floor.load(Ordering::Acquire);
                let ahead = self.ahead.clone();
                // of the current home only the file checks are bounded here: its calls have
                // their deadlines
                let files = home.provider.config().deadlines.list;
                async move {
                    if index == 0 {
                        let folder = gate
                            .ask(files, Duration::ZERO, identify(home, true))
                            .await
                            .map_err(|why| Unread::from_gate(why, files))??;
                        Ok((folder, asked.await))
                    } else {
                        let look = async move {
                            let folder = identify(home, false).await?;
                            if floor > 0 {
                                if let Some(there) = older_floor.above(floor).await {
                                    ahead.send_if_modified(|seen| {
                                        let higher = there > *seen;
                                        *seen = there.max(*seen);
                                        higher
                                    });
                                    return Err(Unread::Floor);
                                }
                                if !older_floor.raise(floor).await {
                                    return Err(Unread::Floor);
                                }
                            }
                            Ok((folder, asked.await))
                        };
                        gate.ask(bound, again, look)
                            .await
                            .map_err(|why| Unread::from_gate(why, bound))?
                    }
                }
            })
            .collect();
        let mut seen = BTreeSet::new();
        let mut looked = Vec::with_capacity(visits.len());
        for visit in side_by_side(visits).await {
            looked.push(match visit.unwrap_or(Err(Unread::Unreadable)) {
                Ok((folder, answer)) if seen.insert(folder) => Looked::Own(answer),
                Ok(_) => Looked::Repeat,
                Err(why) => Looked::Unread(why),
            });
        }
        looked
    }

    /// The names each home shows.
    async fn all_names(&self) -> Vec<Looked<Option<Vec<String>>>> {
        let mut looked = self
            .each(|home| async move { home.provider.names().await })
            .await;
        for (index, looked) in looked.iter_mut().enumerate() {
            if let Looked::Own(Some(names)) = looked {
                names.retain(|name| !self.gave_up(index, name));
            }
        }
        looked
    }

    /// One pass over the homes for `name`.
    async fn pass(&self, name: &str) -> Seen {
        let mut seen = Seen::default();
        for (index, looked) in self.all_names().await.into_iter().enumerate() {
            match looked {
                Looked::Repeat => {}
                Looked::Own(Some(names)) => {
                    if names.iter().any(|n| n == name) {
                        seen.holders.push(index);
                    }
                }
                Looked::Own(None) | Looked::Unread(_) => seen.unread = true,
            }
        }
        seen
    }

    /// The look a call for `name` is routed by; none with one home, unless the name is left
    /// alone, when only the home showing it lets the call through. Pinned by `tests/tart/
    /// homes.rs::should_act_on_a_given_up_name_only_when_the_one_home_shows_it`.
    async fn seen_for(&self, name: &str) -> Option<Seen> {
        if self.count() == 1 && !self.frozen(name) {
            return None;
        }
        Some(self.look(name).await)
    }

    /// Who shows `name`. That nobody does is believed only from two passes.
    async fn look(&self, name: &str) -> Seen {
        let first = self.pass(name).await;
        if !first.holders.is_empty() {
            return first;
        }
        let second = self.pass(name).await;
        Seen {
            unread: first.unread || second.unread || !second.holders.is_empty(),
            holders: Vec::new(),
        }
    }

    /// The VMs `names` of older home `index`, described a few at a time, all by `until`.
    /// Outside the home's gate: a `get` that is slow says nothing of the disk.
    async fn described(
        home: Arc<Home>,
        gate: Gate,
        names: Vec<String>,
        until: Instant,
        (bound, again): (Duration, Duration),
    ) -> Result<Vec<VmObservation>, (InventoryGap, Unread)> {
        let total = until.saturating_duration_since(Instant::now());
        let calls = async {
            let mut vms = Vec::with_capacity(names.len());
            for few in names.chunks(DESCRIBED_AT_ONCE) {
                let gets = few
                    .iter()
                    .map(|name| {
                        let (home, name) = (Arc::clone(&home), name.clone());
                        async move { home.provider.describe(name).await }
                    })
                    .collect();
                for got in side_by_side(gets).await {
                    match got.unwrap_or(Err(InventoryGap::ListFailed)) {
                        Ok(vm) => vms.extend(vm),
                        Err(reason) => return Err((reason, Unread::Listing)),
                    }
                }
            }
            Ok(vms)
        };
        let vms = timeout_at(until, calls)
            .await
            .map_err(|_| (InventoryGap::Deadline, Unread::Slow(total)))??;
        // after the last `get`: one that found no VM left it out of the list
        let read = async move { home.provider.vms_read().await };
        match gate.ask(bound, again, read).await {
            Ok(true) => Ok(vms),
            Ok(false) => Err((InventoryGap::ListFailed, Unread::Listing)),
            Err(why) => Err((InventoryGap::ListFailed, Unread::from_gate(why, bound))),
        }
    }

    /// [`Homes::described`] of each older home in `wanted`, side by side.
    async fn describe_older(
        &self,
        wanted: Vec<(usize, Vec<String>)>,
    ) -> Vec<(usize, Result<Vec<VmObservation>, (InventoryGap, Unread)>)> {
        let until = Instant::now() + self.describe_bound;
        let homes: Vec<usize> = wanted.iter().map(|(index, _)| *index).collect();
        let calls = wanted
            .into_iter()
            .map(|(index, names)| {
                Self::described(
                    Arc::clone(&self.list[index]),
                    self.gates[index].clone(),
                    names,
                    until,
                    self.older,
                )
            })
            .collect();
        let failed = || Err((InventoryGap::ListFailed, Unread::Unreadable));
        homes
            .into_iter()
            .zip(side_by_side(calls).await)
            .map(|(index, described)| (index, described.unwrap_or_else(failed)))
            .collect()
    }

    /// Every home it can read, described.
    async fn readable(&self) -> Readable {
        let current = Arc::clone(&self.list[0]);
        let looked = self
            .each(move |home| {
                let is_current = Arc::ptr_eq(&home, &current);
                async move {
                    if is_current {
                        Listing::Described(home.provider.inventory().await)
                    } else {
                        Listing::Named(home.provider.names().await)
                    }
                }
            })
            .await;
        let mut readable = Readable::default();
        let mut older = Vec::new();
        for (index, looked) in looked.into_iter().enumerate() {
            match looked {
                Looked::Repeat => {}
                Looked::Own(Listing::Described(Inventory::Complete { mut vms })) => {
                    vms.retain(|vm| !self.gave_up(index, &vm.name));
                    readable.take(index, vms);
                }
                Looked::Own(Listing::Described(Inventory::Incomplete { reason })) => {
                    readable.own.push(index);
                    // the current home's `vms` checks are bounded inside its listing
                    let why = if self.gates[index].hangs() {
                        Unread::NoAnswer(self.list[index].provider.config().deadlines.list)
                    } else {
                        Unread::Listing
                    };
                    readable.skip(index, reason, why);
                }
                // of an older home only what mayfly may have made: its bases and other VMs
                // are not this deployment's any more, and a base listed there would read as
                // one the current home still has
                Looked::Own(Listing::Named(Some(names))) => {
                    let kept = |n: &String| ours(n) && !self.gave_up(index, n);
                    older.push((index, names.into_iter().filter(kept).collect()));
                }
                Looked::Own(Listing::Named(None)) => {
                    readable.own.push(index);
                    readable.skip(index, InventoryGap::ListFailed, Unread::Listing);
                }
                Looked::Unread(why) => readable.skip(index, InventoryGap::ListFailed, why),
            }
        }
        for (index, described) in self.describe_older(older).await {
            match described {
                Ok(vms) => readable.take(index, vms),
                Err((reason, why)) => {
                    readable.own.push(index);
                    readable.skip(index, reason, why);
                }
            }
        }
        readable
    }

    /// Whether a second listing of every home puts the `mf-*` names where `first` did: a VM
    /// moved, made or removed between the listings of two homes may be in neither.
    async fn stayed(&self, first: &BTreeSet<(String, usize)>) -> bool {
        let mut second = BTreeSet::new();
        for (index, looked) in self.all_names().await.into_iter().enumerate() {
            match looked {
                Looked::Repeat => {}
                Looked::Own(Some(names)) => second.extend(
                    names
                        .into_iter()
                        .filter(|name| ours(name))
                        .map(|name| (name, index)),
                ),
                Looked::Own(None) | Looked::Unread(_) => return false,
            }
        }
        *first == second
    }

    /// Every home described, then listed a second time: incomplete when a home is unread, an
    /// `mf-*` name is in two homes, or the second listing puts the `mf-*` names elsewhere.
    async fn inventory_of_all(&self) -> Inventory {
        let readable = self.readable().await;
        self.note_seen(&readable);
        let report = self.problems(&readable);
        *self.report.lock().unwrap_or_else(PoisonError::into_inner) = report;
        if let Some(reason) = readable.unread {
            return Inventory::Incomplete { reason };
        }
        let distinct: BTreeSet<&String> = readable.ours.iter().map(|(name, _)| name).collect();
        if distinct.len() != readable.ours.len() || !self.stayed(&readable.ours).await {
            return Inventory::Incomplete {
                reason: InventoryGap::ListFailed,
            };
        }
        if !self.note_names(&readable.vms) {
            return Inventory::Incomplete {
                reason: InventoryGap::ListFailed,
            };
        }
        Inventory::Complete { vms: readable.vms }
    }

    /// Notes each `mf-*` VM of a complete listing in the record of the home it was last seen in
    /// (`formal/recovery.qnt`'s `noted`): without it a VM moved there by hand is in no record of
    /// that folder, and reads as gone once the folder is given up. `false` when a record could
    /// not be written, which leaves the listing incomplete. Pinned by `tests/tart/homes.rs::
    /// should_note_the_names_in_that_homes_own_record_when_an_older_home_is_listed` and
    /// `should_call_the_listing_incomplete_when_a_name_cannot_be_noted`.
    fn note_names(&self, vms: &[VmObservation]) -> bool {
        let seen = self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut homes: BTreeMap<usize, Vec<(String, Option<String>)>> = BTreeMap::new();
        for vm in vms.iter().filter(|vm| ours(&vm.name)) {
            let index = seen.get(&vm.name).copied().unwrap_or(0);
            let instance = vm.instance_id.as_ref().map(ToString::to_string);
            homes
                .entry(index)
                .or_default()
                .push((vm.name.clone(), instance));
        }
        homes
            .iter()
            .all(|(&index, shown)| self.list[index].provider.bases().note(shown).is_ok())
    }

    /// What `readable` and the list say is wrong.
    fn problems(&self, readable: &Readable) -> HomesReport {
        let path = |index: usize| self.list[index].path().to_path_buf();
        let mut names: BTreeMap<&str, Vec<PathBuf>> = BTreeMap::new();
        for (name, index) in &readable.ours {
            names.entry(name).or_default().push(path(*index));
        }
        let mut ids: BTreeMap<&str, Vec<PathBuf>> = BTreeMap::new();
        for &index in &readable.own {
            if let Some(id) = &self.list[index].id {
                ids.entry(id).or_default().push(path(index));
            }
        }
        let doubled =
            |(key, paths): (&str, Vec<PathBuf>)| (paths.len() > 1).then(|| (key.to_owned(), paths));
        HomesReport {
            unread: readable
                .skipped
                .iter()
                .map(|(index, why)| (path(*index), *why))
                .collect(),
            doubled: names.into_iter().filter_map(doubled).collect(),
            same_id: ids.into_iter().filter_map(doubled).collect(),
        }
    }

    /// What the homes it can read show of `target`, by the rules of [`reobserve`]; that
    /// nothing does is believed only when every home was read, twice, the second time for the
    /// target's name alone (`formal/recovery.qnt`'s two passes are of one VM). Only the VMs
    /// that bear on the target are described: its name, the others of its slot and `mf-*`
    /// names that do not parse, so a large home costs a look nothing. With a home unread
    /// only the target's own name, shown and not provable, is `Unproven`: another VM in its
    /// slot, or a name that does not parse, may be the unread home's to explain, and a
    /// quarantine would outlast the disk's absence. Pinned by `tests/tart/homes.rs::
    /// should_answer_incomplete_when_another_vm_holds_the_slot_and_a_home_is_unread` and
    /// `should_answer_for_a_target_when_another_vm_of_a_home_cannot_be_described`.
    async fn reobserve(&self, target: &OwnedVmName) -> Reobserved {
        let text = target.to_string();
        let bears = |name: &str| match classify_vm_name(name) {
            VmNameClass::WellFormed(other) => {
                other.host() == target.host() && other.slot() == target.slot()
            }
            VmNameClass::MalformedManaged => true,
            VmNameClass::Foreign => false,
        };
        let mut unread = false;
        let mut wanted = Vec::new();
        for (index, looked) in self.all_names().await.into_iter().enumerate() {
            match looked {
                Looked::Repeat => {}
                Looked::Own(Some(names)) => wanted.push((
                    index,
                    names
                        .into_iter()
                        .filter(|name| *name == text || bears(name))
                        .collect::<Vec<_>>(),
                )),
                Looked::Own(None) | Looked::Unread(_) => unread = true,
            }
        }
        let mut vms = Vec::new();
        // the current home describes as it does alone: no bound of the older homes on it
        if let Some(at) = wanted.iter().position(|(index, _)| *index == 0) {
            for name in wanted.remove(at).1 {
                match self.current().provider.describe(name).await {
                    Ok(vm) => vms.extend(vm),
                    Err(_) => unread = true,
                }
            }
        }
        wanted.retain(|(_, names)| !names.is_empty());
        for (_, described) in self.describe_older(wanted).await {
            match described {
                Ok(found) => vms.extend(found),
                Err(_) => unread = true,
            }
        }
        // described, not only listed: a target whose `get` failed proves nothing of the others
        let shown = vms.iter().any(|vm| vm.name.as_str() == text);
        let found = reobserve(&Inventory::Complete { vms }, target);
        if unread && found == Reobserved::Unproven && !shown {
            return Reobserved::Incomplete;
        }
        if found != Reobserved::Absent {
            return found;
        }
        let again = self.pass(&text).await;
        if !unread && !again.unread && again.holders.is_empty() {
            Reobserved::Absent
        } else {
            Reobserved::Incomplete
        }
    }
}

/// The `VmProvider` over [`Homes`].
#[derive(Debug, Clone)]
pub struct HomesProvider {
    homes: Arc<Homes>,
}

impl HomesProvider {
    /// The provider over `homes`.
    #[must_use]
    pub const fn new(homes: Arc<Homes>) -> Self {
        Self { homes }
    }

    /// Probes Tart's version, as [`TartProvider::probe`] does in the current home.
    ///
    /// # Errors
    /// [`ProbeError`].
    pub async fn probe(&self) -> Result<String, ProbeError> {
        self.homes.current().provider.probe().await
    }

    /// The provider an effect on the existing VM `name` goes to.
    async fn existing(&self, name: &str) -> Result<&TartProvider, VmError> {
        let seen = self.homes.seen_for(name).await;
        let index = self.homes.route(name, seen.as_ref(), Seen::existing)?;
        // the floor rose since the look: nothing was done
        if !self.homes.ready(index) {
            return Err(VmError::Unseen);
        }
        Ok(&self.homes.list[index].provider)
    }
}

impl VmProvider for HomesProvider {
    async fn inventory(&self) -> Inventory {
        self.homes.look_left().await;
        if self.homes.count() > 1 {
            return self.homes.inventory_of_all().await;
        }
        let mut inventory = self.homes.current().provider.inventory().await;
        if let Inventory::Complete { vms } = &mut inventory {
            vms.retain(|vm| !self.homes.gave_up(0, &vm.name));
            if !self.homes.note_names(vms) {
                return Inventory::Incomplete {
                    reason: InventoryGap::ListFailed,
                };
            }
        }
        inventory
    }

    fn left_behind(&self) -> Vec<LeftVm> {
        self.homes.left()
    }

    async fn reobserve(&self, target: &OwnedVmName) -> Reobserved {
        // nothing is claimed of a name given up here: it is neither shown nor read as absent
        let given_up = self.homes.frozen(&target.to_string());
        if self.homes.count() == 1 {
            if self.homes.gave_up(0, &target.to_string()) {
                return Reobserved::Incomplete;
            }
            return match self.homes.current().provider.reobserve(target).await {
                Reobserved::Absent if given_up => Reobserved::Incomplete,
                found => found,
            };
        }
        match self.homes.reobserve(target).await {
            Reobserved::Absent if given_up => Reobserved::Incomplete,
            found => found,
        }
    }

    async fn clone_vm(
        &self,
        base: &BaseName,
        name: &OwnedVmName,
    ) -> Result<ProviderInstanceId, VmError> {
        let current = &self.homes.current().provider;
        if self.homes.frozen(&name.to_string()) {
            return Err(VmError::Definite);
        }
        if self.homes.count() > 1 {
            let seen = self.homes.look(&name.to_string()).await;
            // a name an older home shows exists, as one the current home shows does (VP-02)
            if seen.holders.iter().any(|&index| index != 0) {
                return Err(VmError::Ambiguous(Ambiguity::ProcessLost));
            }
            if seen.unread {
                return Err(seen.refused());
            }
        }
        current.clone_vm(base, name).await
    }

    async fn start(&self, name: &OwnedVmName, options: &RunOptions) -> Result<(), VmError> {
        let seen = self.homes.seen_for(&name.to_string()).await;
        let index = self
            .homes
            .route(&name.to_string(), seen.as_ref(), Seen::new_work)?;
        if !self.homes.ready(index) {
            return Err(VmError::Unseen);
        }
        self.homes.list[index].provider.start(name, options).await
    }

    async fn stop(&self, proof: &OwnershipProof, grace: Millis) -> Result<(), VmError> {
        let provider = self.existing(&proof.vm_name.to_string()).await?;
        provider.stop(proof, grace).await
    }

    async fn delete(&self, proof: &OwnershipProof) -> Result<(), VmError> {
        let name = proof.vm_name.to_string();
        let provider = self.existing(&name).await?;
        if self.homes.count() == 1 {
            return provider.delete(proof).await;
        }
        match provider.remove(proof).await? {
            Removal::Done => Ok(()),
            // one home saying "no such VM" says nothing of the others
            Removal::NotListed { tried } => {
                let seen = self.homes.look(&name).await;
                let listed = match (seen.unread, seen.holders.is_empty()) {
                    (true, _) => Listed::Unread,
                    (false, true) => Listed::Nowhere,
                    (false, false) => Listed::Somewhere,
                };
                provider.absent(&name, listed, tried)
            }
        }
    }
}

/// The `GuestTransport` over [`Homes`], made by [`Homes::guest`].
#[derive(Debug)]
pub struct HomesGuest<S> {
    homes: Arc<Homes>,
    /// One per home, in the homes' order.
    guests: Vec<TartGuestTransport<S>>,
}

impl<S: LaunchSecrets> HomesGuest<S> {
    /// Where the configs to deliver come from, as [`TartGuestTransport::secrets`]: one for every
    /// home.
    #[must_use]
    pub fn secrets(&self) -> &S {
        self.guests[0].secrets()
    }

    async fn seen(&self, vm: &OwnedVmName) -> Option<Seen> {
        self.homes.seen_for(&vm.to_string()).await
    }
}

impl<S: LaunchSecrets> GuestTransport for HomesGuest<S> {
    async fn verify(&self, vm: &OwnedVmName, nonce: Nonce) -> Result<GuestAnswer, VmError> {
        let seen = self.seen(vm).await;
        let index = self
            .homes
            .route(&vm.to_string(), seen.as_ref(), Seen::new_work)?;
        if !self.homes.ready(index) {
            return Err(VmError::Unseen);
        }
        self.guests[index].verify(vm, nonce).await
    }

    async fn launch(
        &self,
        vm: &OwnedVmName,
        instance_id: &ProviderInstanceId,
        launch: SecretHandle,
    ) -> Result<LaunchAnswer, VmError> {
        let seen = self.seen(vm).await;
        let mut index = seen.as_ref().map_or(Some(0), Seen::new_work);
        if let Some(found) = index
            && (!self.homes.ready(found)
                || self.homes.refuses(found, &vm.to_string(), seen.as_ref()))
        {
            index = None;
        }
        let Some(index) = index else {
            // the handle is discarded however a launch ends (ADR 0082)
            self.secrets().discard(launch);
            return Err(VmError::Definite);
        };
        self.guests[index].launch(vm, instance_id, launch).await
    }

    async fn runner_status(&self, vm: &OwnedVmName) -> Result<RunnerStatus, VmError> {
        let seen = self.seen(vm).await;
        let index = seen.as_ref().map_or(Some(0), Seen::existing);
        let index =
            index.filter(|&index| !self.homes.refuses(index, &vm.to_string(), seen.as_ref()));
        self.guests[index.ok_or(VmError::Definite)?]
            .runner_status(vm)
            .await
    }

    /// The look at the homes spends `within` too. Pinned by `tests/tart/homes.rs::
    /// should_answer_lost_diagnostics_in_time_when_a_home_hangs`.
    async fn export_diagnostics(
        &self,
        vm: &OwnedVmName,
        within: Duration,
    ) -> Result<Diagnostics, VmError> {
        let lost = Ok(Diagnostics::Lost(DiagnosticsLoss::GuestUnreachable));
        let began = tokio::time::Instant::now();
        let Ok(seen) = tokio::time::timeout(within, self.seen(vm)).await else {
            return lost;
        };
        let Ok(index) = self
            .homes
            .route(&vm.to_string(), seen.as_ref(), Seen::existing)
        else {
            return lost;
        };
        let left = within.saturating_sub(began.elapsed());
        self.guests[index].export_diagnostics(vm, left).await
    }
}
