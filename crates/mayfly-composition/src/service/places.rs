//! The history of the places the service's daemon has used (ADR 0095 decision 10, OPS-01C):
//! `places.json`, beside the install record, and a random id in each `TART_HOME`.
//!
//! The record of an install holds where the service was installed; this holds where its daemon
//! has been. The daemon reads the epoch floors from it ([`highest_floor`]) and the former and
//! given-up folders of its journal ([`homes`]).
//! `service uninstall` leaves it, as it leaves the state it speaks of.
//!
//! **One entry** is what one host did in one state directory and `TART_HOME`. Another host id at
//! the same places (the state directory removed and installed again) is a new entry, and the old
//! one stays: its folder and its floor are not the new host's.
//!
//! **Home identity.** The file [`HOME_ID_FILE`] in a `TART_HOME`, with the folder's file
//! identity (device and inode), both written here before the home is first used. A host makes an
//! id for a folder that has none only when it records no home at that path itself: a folder it
//! recorded that has lost its id is not the one recorded, and stays without. A host new to the
//! path does: it has recorded no home at this path, so there is none here to mistake. The same id and file identity at another path is
//! the same folder, renamed or reached by another name, and its entries follow; the same id in
//! another file is a copy, and both stay recorded. A device number alone that changed, at the
//! same path, is taken over: it is assigned at mount.
//!
//! **Epoch floor.** Each entry keeps the highest floor it has seen in its home, so that a home
//! which is not there cannot lower it. It is read when the places are recorded, and the daemon
//! records them again once a session raised its floor; it starts no lower than the highest one
//! for its journal and host ([`highest_floor`]).
//!
//! **Format.** A history that names a VM given up is written as version 2, which a build without
//! the abandonment refuses: it would take the folder for one to look into again and act on the
//! names left alone.
//!
//! **Writers** take the lock `places.lock` beside the file, never the `service` commands' own,
//! and replace the file whole. Fields a newer build added to the history, an entry or a home's
//! identity are kept.

use std::collections::BTreeSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use mayfly_adapter_tart::FloorFile;
use mayfly_domain::{Epoch, HostId, Millis};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::identity::random_bytes;
use crate::paths::{Whereabouts, same_places};
use crate::service::plist::LABEL;
use crate::trusted_file;

pub use mayfly_adapter_tart::HOME_ID_FILE;

/// The history's format while no home was given up. A higher one than [`GIVEN_UP`] is a newer
/// build's and is refused.
const VERSION: u32 = 1;
/// The format of a history with a home given up.
const GIVEN_UP: u32 = 2;

/// How many times, [`LOCK_PAUSE`] apart, a held lock is looked at before giving up.
const LOCK_LOOKS: u32 = 50;
const LOCK_PAUSE: Duration = Duration::from_millis(100);

/// The history under `home`.
#[must_use]
pub fn history_path(home: &Path) -> PathBuf {
    super::record_path(home).with_file_name("places.json")
}

/// Which folder a `TART_HOME` is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeId {
    /// What [`HOME_ID_FILE`] holds.
    pub id: String,
    /// The folder's device.
    pub dev: u64,
    /// The folder's inode.
    pub ino: u64,
    /// What a newer build added.
    #[serde(flatten)]
    pub more: Map<String, Value>,
}

impl HomeId {
    /// Whether both name one folder: its id and its file.
    fn is(&self, other: &Self) -> bool {
        self.id == other.id && self.dev == other.dev && self.ino == other.ino
    }
}

/// A VM given up with its folder: its name, and its instance id where the folder's base record
/// held one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GivenUp {
    /// The VM's name.
    pub name: String,
    /// The instance id of its clone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// What a newer build added.
    #[serde(flatten)]
    pub more: Map<String, Value>,
}

/// Adds the VMs of `more` to `into`, each name once, an instance id once known staying.
fn unite(into: &mut Vec<GivenUp>, more: &[GivenUp]) {
    for vm in more {
        match into.iter_mut().find(|known| known.name == vm.name) {
            Some(known) => known.instance = known.instance.take().or_else(|| vm.instance.clone()),
            None => into.push(vm.clone()),
        }
    }
}

/// One state directory and `TART_HOME` the daemon has used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Used {
    /// The state directory.
    pub state_dir: PathBuf,
    /// The `TART_HOME`.
    pub tart_home: PathBuf,
    /// The operator socket it last had there.
    pub socket: PathBuf,
    /// The host id of the state directory, once a daemon has run there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    /// The home's identity; `None` when it could not be told, never for one a daemon used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<HomeId>,
    /// The highest epoch floor seen in this home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floor: Option<Epoch>,
    /// When the operator gave this home up for good ([`abandon`]); cleared when a run uses the
    /// folder again ([`record`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandoned: Option<Millis>,
    /// The VMs given up with it, frozen by the command that did ([`abandon`]): no later run adds
    /// one, so a clone made after it is never among them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub given_up: Vec<GivenUp>,
    /// What a newer build added.
    #[serde(flatten)]
    pub more: Map<String, Value>,
}

/// The places used, the current one last.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    /// The format's version.
    pub v: u32,
    /// The places.
    pub places: Vec<Used>,
    /// What a newer build added.
    #[serde(flatten)]
    pub more: Map<String, Value>,
}

/// Why the history could not be had.
#[derive(Debug)]
pub enum HistoryError {
    /// A file could not be read or written: it may pass.
    Io(PathBuf, io::Error),
    /// A file was read, or looked at, and is refused: only someone's change ends it.
    Refused {
        /// What is wrong, naming the file.
        why: String,
        /// What ends it.
        way_out: String,
    },
}

impl HistoryError {
    /// Whether a start may go on although the history was not written: the disk is full, which
    /// someone has to see to while the daemon runs; a session whose floor the history then does
    /// not take makes no VM. Pinned by `tests::should_let_a_start_go_on_when_only_the_disk_is_full`.
    #[must_use]
    pub fn may_go_on(&self) -> bool {
        matches!(self, Self::Io(_, error) if matches!(
            error.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        ))
    }
}

impl std::fmt::Display for HistoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(path, error) => write!(f, "cannot use {}: {error}", path.display()),
            Self::Refused { why, way_out } => write!(
                f,
                "{why}. {way_out}, then `launchctl kickstart gui/$(id -u)/{LABEL}`"
            ),
        }
    }
}

impl std::error::Error for HistoryError {}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> HistoryError + '_ {
    |error| HistoryError::Io(path.to_path_buf(), error)
}

fn refused(path: &Path, what: &str, way_out: String) -> HistoryError {
    HistoryError::Refused {
        why: format!("{}: {what}", path.display()),
        way_out,
    }
}

/// The way out of a history that does not read. No drain can be asked for: the daemon that
/// refuses the start is not running.
const RESTORE: &str = "Restore it from a backup, which forgets the places used since it was made. \
    With none, move it aside, do not delete it, and run `TART_HOME='<folder>' tart list` for \
    each tart_home it names: `mf-*` VMs in a folder no longer used are managed by nothing";

/// The text of a file only `uid` or root could have written; `None` when it is not there. The
/// owner and mode are judged before the file is opened, so that another user's file, which may
/// not be opened at all, is refused and not retried. Pinned by
/// `tests::should_name_the_way_out_when_a_file_cannot_be_trusted`.
fn trusted_text(path: &Path, uid: u32) -> Result<Option<String>, HistoryError> {
    let faulty = |fault: trusted_file::Fault| HistoryError::Refused {
        why: fault.problem(path, "chooses where mayflyd looks for its VMs"),
        way_out: format!("Run `{}`", fault.fix(path)),
    };
    let irregular = || {
        refused(
            path,
            "not a regular file",
            "Move it aside and restore the file from a backup".to_owned(),
        )
    };
    // a link to nothing is something: taken for no file, it would be written over
    match fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_at(path)(e)),
    }
    let facts = match fs::metadata(path) {
        Ok(facts) => facts,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(refused(
                path,
                "a link that leads to nothing",
                "Restore what it leads to, or move the link aside".to_owned(),
            ));
        }
        Err(e) => return Err(io_at(path)(e)),
    };
    if !facts.is_file() {
        return Err(irregular());
    }
    if let Some(fault) = trusted_file::judge(facts.uid(), facts.mode(), uid) {
        return Err(faulty(fault));
    }
    let (mut file, fault) = match trusted_file::open(path, uid) {
        Ok(opened) => opened,
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => return Err(irregular()),
        Err(e) => return Err(io_at(path)(e)),
    };
    // judged again on the file that is read
    if let Some(fault) = fault {
        return Err(faulty(fault));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(io_at(path))?;
    // what is not text reads as corrupt where it is parsed
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// The history under `home`; `None` when there is none. Pinned by
/// `tests::should_name_the_way_out_when_the_history_does_not_read`.
///
/// # Errors
/// [`HistoryError`].
pub fn read(home: &Path, uid: u32) -> Result<Option<History>, HistoryError> {
    let path = history_path(home);
    let Some(text) = trusted_text(&path, uid)? else {
        return Ok(None);
    };
    let corrupt = || refused(&path, "does not read as a history", RESTORE.to_owned());
    let value: Value = serde_json::from_str(&text).map_err(|_| corrupt())?;
    if value
        .get("v")
        .and_then(Value::as_u64)
        .is_some_and(|v| v > u64::from(GIVEN_UP))
    {
        return Err(refused(
            &path,
            "a newer mayfly wrote it",
            "Run that newer mayfly again".to_owned(),
        ));
    }
    serde_json::from_value::<History>(value)
        .ok()
        .filter(|history| (VERSION..=GIVEN_UP).contains(&history.v))
        .map(Some)
        .ok_or_else(corrupt)
}

/// Writes `bytes` whole at `path`, mode `0600`: staged beside it, synced, then renamed.
fn replace(path: &Path, bytes: &[u8]) -> Result<(), HistoryError> {
    let staged = path.with_extension("mayfly-new");
    match fs::remove_file(&staged) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io_at(&staged)(e)),
        _ => {}
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)
        .map_err(io_at(&staged))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(io_at(&staged))?;
    fs::rename(&staged, path).map_err(io_at(path))?;
    // the name is on disk before anything that relies on it is written
    if let Some(dir) = path.parent() {
        File::open(dir)
            .and_then(|dir| dir.sync_all())
            .map_err(io_at(dir))?;
    }
    Ok(())
}

/// Holds off every other writer of the history until it is dropped.
#[derive(Debug)]
pub struct Writing(File);

impl Writing {
    /// The lock of the history under `home`; `None` while another holds it.
    fn take(home: &Path) -> Result<Option<Self>, HistoryError> {
        let history = history_path(home);
        if let Some(dir) = history.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(io_at(dir))?;
        }
        let path = history.with_extension("lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(io_at(&path))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self(file))),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(io_at(&path)(e)),
        }
    }
}

impl Drop for Writing {
    /// By name, as a child being started holds the file open until its `exec`.
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Waits for the lock of the history under `home`: five seconds, without blocking the runtime.
/// Pinned by `tests::should_wait_no_longer_when_the_lock_stays_held`.
///
/// # Errors
/// [`HistoryError::Io`] when it stays held or cannot be had.
pub async fn lock(home: &Path) -> Result<Writing, HistoryError> {
    lock_within(home, LOCK_LOOKS).await
}

async fn lock_within(home: &Path, looks: u32) -> Result<Writing, HistoryError> {
    for look in 0..looks {
        if look > 0 {
            tokio::time::sleep(LOCK_PAUSE).await;
        }
        if let Some(writing) = Writing::take(home)? {
            return Ok(writing);
        }
    }
    let path = history_path(home).with_extension("lock");
    Err(io_at(&path)(io::Error::new(
        io::ErrorKind::WouldBlock,
        "another process holds this lock",
    )))
}

/// The id in the `TART_HOME` at `tart_home`, with the folder's file identity; `None` when the
/// folder or its id is not there.
fn found(tart_home: &Path, uid: u32) -> Result<Option<HomeId>, HistoryError> {
    let path = tart_home.join(HOME_ID_FILE);
    let Some(text) = trusted_text(&path, uid)? else {
        return Ok(None);
    };
    let id = text.trim_end_matches('\n');
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(refused(
            &path,
            "does not hold a home id",
            "Write into it the 32 hex digits of the last entry for this folder in places.json, \
             beside the install record; delete it if no entry names the folder"
                .to_owned(),
        ));
    }
    let folder = fs::metadata(tart_home).map_err(io_at(tart_home))?;
    Ok(Some(HomeId {
        id: id.to_owned(),
        dev: folder.dev(),
        ino: folder.ino(),
        more: Map::new(),
    }))
}

/// The history's lock for a writer outside a run, waited for.
fn writing(home: &Path) -> Result<Writing, HistoryError> {
    let mut looks = 0;
    loop {
        if let Some(writing) = Writing::take(home)? {
            return Ok(writing);
        }
        looks += 1;
        if looks >= LOCK_LOOKS {
            return Err(io_at(&history_path(home))(io::Error::new(
                io::ErrorKind::WouldBlock,
                "another run holds the history of places",
            )));
        }
        std::thread::sleep(LOCK_PAUSE);
    }
}

/// Gives up the home with `id` that was at `at`, and the VMs `vms`, as of `now`: every entry of
/// its journal and host with that id is marked, and one is made when the history has none, the id
/// then being known from the registry of bases. A home given up again takes the later time and
/// the union of the VMs. The time and the names are one replacement of the history. Nothing is
/// read from the folder, which is gone. Pinned by
/// `tests::should_keep_every_vm_once_when_a_home_is_given_up_again`,
/// `tests::should_look_into_a_home_no_more_when_it_was_given_up`.
///
/// # Errors
/// [`HistoryError`].
pub(crate) fn abandon(
    home: &Path,
    uid: u32,
    new: &Whereabouts,
    host: &str,
    folders: &[Abandoned<'_>],
    now: Millis,
) -> Result<(), HistoryError> {
    let path = history_path(home);
    let _writing = writing(home)?;
    let mut history = read(home, uid)?.unwrap_or_else(|| History {
        v: VERSION,
        ..History::default()
    });
    for folder in folders {
        let at = folder.tart_home.unwrap_or(Path::new(""));
        let mut known = false;
        for used in &mut history.places {
            let same = used.state_dir == new.state_dir
                && used.tart_home == at
                && of_host(used, host)
                && used.home.as_ref().is_some_and(|home| home.id == folder.id);
            if same {
                used.abandoned = used.abandoned.max(Some(now));
                unite(&mut used.given_up, folder.vms);
                known = true;
            }
        }
        if !known {
            // the latest used stays last
            history.places.insert(
                0,
                Used {
                    state_dir: new.state_dir.clone(),
                    tart_home: at.to_path_buf(),
                    socket: new.socket.clone(),
                    host_id: Some(host.to_owned()),
                    home: Some(HomeId {
                        id: folder.id.to_owned(),
                        dev: 0,
                        ino: 0,
                        more: Map::new(),
                    }),
                    floor: None,
                    abandoned: Some(now),
                    given_up: folder.vms.to_vec(),
                    more: Map::new(),
                },
            );
        }
    }
    save(&path, history)
}

/// A folder [`abandon`] gives up.
pub(crate) struct Abandoned<'a> {
    /// Its id.
    pub id: &'a str,
    /// The path recorded for it, when one was.
    pub tart_home: Option<&'a Path>,
    /// The VMs given up with it.
    pub vms: &'a [GivenUp],
}

/// Whether the folder at `tart_home` was given up for the journal in `state_dir` and not used
/// since: the one there, by its id, when it reads, else the one the history last had there.
/// Pinned by `tests::should_not_call_a_path_given_up_when_another_folder_is_there`.
#[must_use]
pub fn given_up_at(history: &History, state_dir: &Path, tart_home: &Path, uid: u32) -> bool {
    let mut there = history
        .places
        .iter()
        .rev()
        .filter(|used| used.state_dir == state_dir && used.tart_home == tart_home);
    match found(tart_home, uid).ok().flatten() {
        Some(here) => there.any(|used| {
            used.abandoned.is_some() && used.home.as_ref().is_some_and(|home| home.id == here.id)
        }),
        None => there.next().is_some_and(|used| used.abandoned.is_some()),
    }
}

/// Writes `history` at `path`, in the format its entries need. Pinned by
/// `tests::should_be_refused_by_the_first_format_when_a_home_was_given_up`.
fn save(path: &Path, mut history: History) -> Result<(), HistoryError> {
    let left_alone = history
        .places
        .iter()
        .any(|used| used.abandoned.is_some() || !used.given_up.is_empty());
    history.v = if left_alone { GIVEN_UP } else { VERSION };
    let bytes =
        serde_json::to_vec_pretty(&history).map_err(|e| io_at(path)(io::Error::other(e)))?;
    replace(path, &bytes)
}

/// Whether `history` lists the folder now at the `TART_HOME` of `at` under its id; refuses when
/// it lists the path under another.
fn listed(history: &History, uid: u32, at: &Whereabouts, host: &str) -> Result<bool, HistoryError> {
    let here = found(&at.tart_home, uid)?;
    let listed: Vec<&HomeId> = history
        .places
        .iter()
        .filter(|used| {
            used.state_dir == at.state_dir && used.tart_home == at.tart_home && of_host(used, host)
        })
        .filter_map(|used| used.home.as_ref())
        .collect();
    if let Some(here) = &here
        && listed.iter().any(|home| home.id == here.id)
    {
        return Ok(true);
    }
    if !listed.is_empty() {
        return Err(refused(
            &at.tart_home.join(HOME_ID_FILE),
            "is not the id mayflyd recorded for this folder, so another folder is there",
            "Put the folder mayflyd used back at this path".to_owned(),
        ));
    }
    Ok(false)
}

/// The part of [`note_former`] that refuses without writing anything.
///
/// # Errors
/// Why the folder could not be listed.
pub(crate) fn check_former(
    home: &Path,
    uid: u32,
    at: &Whereabouts,
    host: &str,
) -> Result<(), HistoryError> {
    let history = read(home, uid)?.unwrap_or_default();
    listed(&history, uid, at, host).map(drop)
}

/// Makes sure the history under `home` lists the `TART_HOME` of `at` with the id it holds, so
/// that a `mayflyd` started elsewhere goes on looking there; an id is made for a folder that
/// has none. Called for the folder a replacement leaves. Pinned by
/// `tests/service.rs::should_list_the_former_folder_when_its_replacement_finds_it_unrecorded`
/// and `should_refuse_the_replacement_when_another_folder_took_the_former_ones_path`.
///
/// # Errors
/// Why it cannot be listed.
pub(crate) fn note_former(
    home: &Path,
    uid: u32,
    at: &Whereabouts,
    host: &str,
) -> Result<(), HistoryError> {
    let path = history_path(home);
    let _writing = writing(home)?;
    let mut history = read(home, uid)?.unwrap_or_else(|| History {
        v: VERSION,
        ..History::default()
    });
    if listed(&history, uid, at, host)? {
        return Ok(());
    }
    if found(&at.tart_home, uid)?.is_none() {
        mint(&at.tart_home)?;
    }
    let here = found(&at.tart_home, uid)?;
    let mut used = enter(&mut history, at, here, host);
    see_floor(&mut used);
    // the latest used stays last
    history.places.insert(0, used);
    save(&path, history)
}

/// The id of the `TART_HOME` at `tart_home`, `None` when the folder has none that reads.
pub(crate) fn home_id(tart_home: &Path, uid: u32) -> Option<String> {
    found(tart_home, uid).ok().flatten().map(|home| home.id)
}

/// Gives the `TART_HOME` at `tart_home` a new id.
fn mint(tart_home: &Path) -> Result<(), HistoryError> {
    use std::fmt::Write as _;
    let path = tart_home.join(HOME_ID_FILE);
    let bytes: [u8; 16] = random_bytes().map_err(io_at(&path))?;
    let id = bytes.iter().fold(String::new(), |mut id, byte| {
        let _ = write!(id, "{byte:02x}");
        id
    });
    replace(&path, format!("{id}\n").as_bytes())
}

/// What the folder at another `tart_home` is to the one the history has at `old`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renamed {
    /// That folder itself, under another name: its id, device and inode, and `old` is gone or
    /// leads to it.
    Same,
    /// That folder itself under another name, and another folder is at `old`.
    Moved,
    /// A copy of it, and the folder used is still at `old`.
    CopyBeside,
    /// Its id, another folder is at `old`, and neither is the folder on record.
    BothUnknown,
    /// Its id in another file, with nothing at `old`: a copy of it.
    Copy,
    /// Its id and inode on another device number, which is given at mount.
    OtherDevice,
    /// Nothing says the two are one: no identity on record for `old`, or another id.
    Unrelated,
}

/// How the folder at `new` stands to the home the daemon of `state_dir` used at `old`, by
/// `history`. Only [`Renamed::Same`] says nothing is left behind at `old`, and the root of a
/// volume is never it. Pinned by
/// `tests/service.rs::should_replace_without_asking_when_the_tart_home_was_renamed` and
/// `should_refuse_and_name_no_way_around_when_the_folder_is_not_the_same_one`.
#[must_use]
pub fn renamed(history: &History, uid: u32, state_dir: &Path, old: &Path, new: &Path) -> Renamed {
    let recorded = history
        .places
        .iter()
        .rev()
        .filter(|used| used.state_dir == state_dir && used.tart_home == old)
        .find_map(|used| used.home.as_ref());
    let (Some(recorded), Ok(Some(here))) = (recorded, found(new, uid)) else {
        return Renamed::Unrelated;
    };
    if here.id != recorded.id {
        return Renamed::Unrelated;
    }
    // the root of a volume has a fixed inode, and its device number is given again: a copy on
    // another disk there would pass for the folder
    let parent = new.parent().and_then(|parent| fs::metadata(parent).ok());
    if parent.is_none_or(|parent| mounted(here.dev, parent.dev())) {
        return Renamed::Unrelated;
    }
    let is_recorded = |dev: u64, ino: u64| (dev, ino) == (recorded.dev, recorded.ino);
    match fs::metadata(old) {
        Ok(there) if (there.dev(), there.ino()) != (here.dev, here.ino) => {
            let stayed = is_recorded(there.dev(), there.ino())
                && matches!(found(old, uid), Ok(Some(there)) if there.id == recorded.id);
            if is_recorded(here.dev, here.ino) {
                Renamed::Moved
            } else if stayed {
                Renamed::CopyBeside
            } else {
                Renamed::BothUnknown
            }
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => Renamed::Unrelated,
        _ if here.ino != recorded.ino => Renamed::Copy,
        _ if here.dev != recorded.dev => Renamed::OtherDevice,
        _ => Renamed::Same,
    }
}

/// Whether a folder on the device `dev`, in one on `parent`, is where a volume is mounted.
/// Pinned by `tests::should_call_a_folder_mounted_when_its_parent_is_on_another_device`.
fn mounted(dev: u64, parent: u64) -> bool {
    dev != parent
}

/// Raises `used`'s floor to the one its home holds. A floor that does not read is left to the
/// daemon, which fails closed on it. Pinned by
/// `tests::should_keep_the_highest_floor_of_each_host_when_places_are_used`.
fn see_floor(used: &mut Used) {
    let seen = FloorFile::in_home(&used.tart_home).stored().ok().flatten();
    used.floor = used.floor.max(seen);
}

/// The highest floor `history` has seen for the journal in `state_dir` on `host`, in any home.
/// Pinned by `tests::should_give_the_highest_floor_of_the_journal_and_host_when_several_homes_hold_one`.
#[must_use]
pub fn highest_floor(history: &History, state_dir: &Path, host: &str) -> Option<Epoch> {
    history
        .places
        .iter()
        .filter(|used| used.state_dir == state_dir && of_host(used, host))
        .filter_map(|used| used.floor)
        .max()
}

/// Whether `history` has seen a floor in the folder at `tart_home` for the journal in
/// `state_dir`: on `host`, or with no host known on any. Pinned by
/// `tests::should_say_a_folder_held_a_floor_when_it_is_of_its_journal_and_host`.
#[must_use]
pub fn held(history: &History, state_dir: &Path, tart_home: &Path, host: Option<&str>) -> bool {
    history.places.iter().any(|used| {
        used.state_dir == state_dir
            && used.tart_home == tart_home
            && used.floor.is_some()
            && host.is_none_or(|host| of_host(used, host))
    })
}

/// The `TART_HOME`s a journal and host have used, as they bear on the one in use now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Homes {
    /// The id recorded for the one in use.
    pub current: Option<String>,
    /// The others a run can manage: each path with the id recorded for it.
    pub older: Vec<(PathBuf, String)>,
    /// The others no id was ever recorded for, which no run can tell from an empty folder, but
    /// where a session ran, so VMs may be there: nothing is read as absent while one is listed.
    pub unrecorded: Vec<PathBuf>,
    /// The same, where no session ran.
    pub unknown: Vec<PathBuf>,
    /// The homes given up, the one in use too when it was given up and is configured again.
    /// None of them is among the homes above.
    pub abandoned: Vec<GivenUpHome>,
}

/// A home given up, as a run reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GivenUpHome {
    /// Where it was last recorded.
    pub tart_home: PathBuf,
    /// Its id.
    pub id: String,
    /// The VMs given up with it.
    pub vms: Vec<GivenUp>,
    /// Whether the folder is looked into no more; `false` once a run used it again.
    pub left_alone: bool,
    /// When it was last given up; `None` once a run used it again.
    pub given_up_at: Option<Millis>,
}

/// The homes `history` has for the journal in `state_dir` on `host`, the one in use being at
/// `tart_home`. Of one path recorded several times with one id the last entry speaks; another
/// id at a path is another folder, which may have moved away. An entry without an id at the
/// path in use is the folder in use. A home given up is looked into no more, until a run uses it
/// again; its names are given in [`Homes::abandoned`] for good. Pinned by
/// `tests::should_give_the_other_homes_of_the_journal_and_host_when_several_are_recorded`,
/// `should_look_into_a_home_no_more_when_it_was_given_up`
/// and `should_keep_the_names_when_a_given_up_home_is_used_and_left`.
#[must_use]
pub fn homes(history: &History, state_dir: &Path, tart_home: &Path, host: &str) -> Homes {
    let mut found = Homes::default();
    let mut seen: Vec<(&Path, Option<&str>)> = Vec::new();
    let ours = |used: &&Used| used.state_dir == state_dir && of_host(used, host);
    found.current = history
        .places
        .iter()
        .rev()
        .filter(ours)
        .find(|used| used.tart_home == tart_home)
        .and_then(|used| used.home.as_ref())
        .map(|home| home.id.clone());
    let ids_where = |test: fn(&Used) -> bool| -> Vec<&str> {
        history
            .places
            .iter()
            .filter(ours)
            .filter(|used| test(used))
            .filter_map(|used| used.home.as_ref())
            .map(|home| home.id.as_str())
            .collect()
    };
    let left_alone = ids_where(|used| used.abandoned.is_some());
    let left: BTreeSet<(&Path, &str)> = history
        .places
        .iter()
        .filter(ours)
        .filter(|used| used.abandoned.is_some())
        .filter_map(|used| Some((used.tart_home.as_path(), used.home.as_ref()?.id.as_str())))
        .collect();
    let named = ids_where(|used| used.abandoned.is_some() || !used.given_up.is_empty());
    for used in history.places.iter().rev().filter(ours) {
        let id = used.home.as_ref().map(|home| home.id.as_str());
        if let Some(id) = id.filter(|id| named.contains(id)) {
            // every entry of the id speaks for its VMs, the latest for its path
            match found.abandoned.iter_mut().find(|home| home.id == id) {
                Some(home) => {
                    // an entry made from a record alone has no path
                    if home.tart_home.as_os_str().is_empty() {
                        home.tart_home.clone_from(&used.tart_home);
                    }
                    unite(&mut home.vms, &used.given_up);
                    home.given_up_at = home.given_up_at.max(used.abandoned);
                }
                None => found.abandoned.push(GivenUpHome {
                    tart_home: used.tart_home.clone(),
                    id: id.to_owned(),
                    vms: used.given_up.clone(),
                    left_alone: left_alone.contains(&id),
                    given_up_at: used.abandoned,
                }),
            }
            if left.contains(&(used.tart_home.as_path(), id)) {
                continue;
            }
        }
        let in_use =
            used.tart_home == tart_home && (id.is_none() || id == found.current.as_deref());
        if in_use || seen.contains(&(used.tart_home.as_path(), id)) {
            continue;
        }
        seen.push((&used.tart_home, id));
        match id {
            Some(id) => found.older.push((used.tart_home.clone(), id.to_owned())),
            None => {
                let at_path = || {
                    history
                        .places
                        .iter()
                        .filter(ours)
                        .filter(|entry| entry.tart_home == used.tart_home)
                };
                // an entry with an id at the path speaks for it
                if at_path().any(|entry| entry.home.is_some()) {
                    continue;
                }
                // an earlier entry of the same path may hold the floor
                if at_path().any(|entry| entry.floor.is_some()) {
                    found.unrecorded.push(used.tart_home.clone());
                } else {
                    found.unknown.push(used.tart_home.clone());
                }
            }
        }
    }
    found
}

/// Whether `used` is `host`'s: its own, or one seeded before any daemon ran there.
fn of_host(used: &Used, host: &str) -> bool {
    used.host_id.as_deref().is_none_or(|own| own == host)
}

/// Takes what is found at `tart_home` into the entries that know the folder: a device number
/// that changed at this path, and this path for a folder recorded at another.
fn follow(history: &mut History, tart_home: &Path, here: &HomeId) {
    for used in &mut history.places {
        if used.tart_home == tart_home
            && let Some(home) = &mut used.home
            && home.id == here.id
            && home.ino == here.ino
        {
            home.dev = here.dev;
        }
        if used.home.as_ref().is_some_and(|home| home.is(here)) {
            used.tart_home = tart_home.to_path_buf();
        }
    }
}

/// Puts the entry of `host` at `at` last in `history`, made if there is none. Of several, the one
/// that recorded `home` is taken. A folder given up speaks for no other: another folder at its
/// path gets an entry of its own, and the given-up one keeps its names.
fn enter(history: &mut History, at: &Whereabouts, home: Option<HomeId>, host: &str) -> Used {
    let there = |used: &Used| {
        used.state_dir == at.state_dir && used.tart_home == at.tart_home && of_host(used, host)
    };
    let same =
        |used: &Used| matches!((&used.home, &home), (Some(one), Some(other)) if one.is(other));
    let known = history
        .places
        .iter()
        .rposition(|used| there(used) && same(used))
        .or_else(|| {
            history
                .places
                .iter()
                .rposition(|used| there(used) && used.abandoned.is_none())
        })
        .map(|known| history.places.remove(known));
    let mut used = known.unwrap_or_else(|| Used {
        state_dir: at.state_dir.clone(),
        tart_home: at.tart_home.clone(),
        socket: at.socket.clone(),
        host_id: None,
        home: None,
        floor: None,
        abandoned: None,
        given_up: Vec::new(),
        more: Map::new(),
    });
    // one folder once recorded under two names is one entry from here on
    history.places.retain(|other| {
        let doubled = there(other)
            && matches!((&other.home, &used.home), (Some(one), Some(two)) if one.is(two));
        if doubled {
            used.floor = used.floor.max(other.floor);
            used.abandoned = used.abandoned.max(other.abandoned);
            unite(&mut used.given_up, &other.given_up);
            for (key, value) in &other.more {
                used.more
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
        }
        !doubled
    });
    used.socket.clone_from(&at.socket);
    // the identity first recorded stands: a folder that differs is for the reader to judge
    used.home = used.home.take().or(home);
    used
}

/// Records that the daemon of the service is about to use `current`, on host `host`, takes the
/// given-up mark off a folder there that carries the id given up, and gives
/// its `TART_HOME` an id if this host records none for that path. The `installed` places are
/// recorded first when no entry names them
/// (`tests::should_record_the_installed_folder_when_another_run_made_the_history_first`). The caller holds the state directory's lock and the
/// history's ([`lock`]), and has made both folders. Pinned by the tests of this module and
/// `tests/daemon.rs::should_serve_the_configured_socket_when_only_the_socket_differs_from_the_installed_one`.
///
/// # Errors
/// [`HistoryError`].
pub fn record(
    _writing: &Writing,
    home: &Path,
    uid: u32,
    installed: &Whereabouts,
    current: &Whereabouts,
    host: &HostId,
) -> Result<(), HistoryError> {
    let path = history_path(home);
    let known = read(home, uid)?;
    let first = known.is_none();
    let mut history = known.unwrap_or_else(|| History {
        v: VERSION,
        ..History::default()
    });
    let unchanged = history.clone();
    let host = host.to_string();
    // the installed places are recorded too, whenever no entry names them: a run from a
    // terminal may have made the history before the service first ran
    let named = history.places.iter().any(|used| {
        used.state_dir == installed.state_dir
            && used.tart_home == installed.tart_home
            && of_host(used, &host)
    });
    if !same_places(installed, current) && !named {
        // not used by this run: its home is read, never written
        let seen = found(&installed.tart_home, uid)?;
        let mut used = enter(&mut history, installed, seen, &host);
        see_floor(&mut used);
        history.places.push(used);
    }
    // a folder given up is not the one at its path now unless it reads as that one
    let recorded = history.places.iter().any(|used| {
        used.tart_home == current.tart_home
            && of_host(used, &host)
            && used.home.is_some()
            && used.abandoned.is_none()
    });
    if !recorded && found(&current.tart_home, uid)?.is_none() {
        mint(&current.tart_home)?;
    }
    let here = found(&current.tart_home, uid)?;
    if let Some(here) = &here {
        follow(&mut history, &current.tart_home, here);
    }
    // a folder given up and used again is one to look into again, from before anything is made
    // there; the names given up with it stay
    if let Some(here) = &here {
        for used in &mut history.places {
            if used.state_dir == current.state_dir
                && of_host(used, &host)
                && used.tart_home == current.tart_home
                && used.home.as_ref().is_some_and(|home| home.id == here.id)
            {
                used.abandoned = None;
            }
        }
    }
    let mut used = enter(&mut history, current, here, &host);
    used.host_id = Some(host);
    see_floor(&mut used);
    history.places.push(used);
    if !first && history == unchanged {
        return Ok(());
    }
    save(&path, history)
}

#[cfg(test)]
mod tests {
    /// [`super::abandon`] of one folder.
    fn abandon(
        home: &Path,
        uid: u32,
        at: &Whereabouts,
        id: &str,
        host: &str,
        vms: &[GivenUp],
        now: Millis,
    ) -> Result<(), HistoryError> {
        let folder = Abandoned {
            id,
            tart_home: Some(&at.tart_home),
            vms,
        };
        super::abandon(home, uid, at, host, &[folder], now)
    }

    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
        result.unwrap_or_else(|e| panic!("{e:?}"))
    }

    fn uid() -> u32 {
        trusted_file::effective_uid()
    }

    #[test]
    fn should_record_the_installed_folder_when_another_run_made_the_history_first() {
        // given: a run from a terminal made the history; the installed folder holds a floor of
        // a session it does not name
        let dir = ok(mayfly_testkit_shared::world::private_tempdir());
        let places_of = |tart_home: &str| Whereabouts {
            state_dir: dir.path().join("state"),
            tart_home: dir.path().join(tart_home),
            socket: dir.path().join("socket"),
        };
        for folder in ["user", "terminal", "installed", "edited"] {
            ok(std::fs::create_dir(dir.path().join(folder)));
        }
        let user = dir.path().join("user");
        let host = ok(HostId::new("h1"));
        let terminal = places_of("terminal");
        let (installed, edited) = (places_of("installed"), places_of("edited"));
        let writing = ok(runtime().block_on(lock(&user)));
        ok(record(&writing, &user, uid(), &terminal, &terminal, &host));
        ok(std::fs::write(
            installed.tart_home.join("mayfly-epoch-floor.json"),
            r#"{"v":1,"epoch":4}"#,
        ));

        // when: the service's first run, with `tart_home` edited since the install
        ok(record(&writing, &user, uid(), &installed, &edited, &host));

        // then
        let history = ok(read(&user, uid())).unwrap_or_default();
        let named: Vec<_> = history.places.iter().map(|used| &used.tart_home).collect();
        assert!(named.contains(&&installed.tart_home), "{named:?}");
    }

    fn runtime() -> tokio::runtime::Runtime {
        ok(tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build())
    }

    #[test]
    fn should_call_a_folder_mounted_when_its_parent_is_on_another_device() {
        // given
        let (volume, root) = (7, 1);

        // when
        let judged = [mounted(volume, root), mounted(root, root)];

        // then
        assert_eq!(judged, [true, false]);
    }

    #[test]
    fn should_give_the_highest_floor_of_the_journal_and_host_when_several_homes_hold_one() {
        // given: floors of this journal in two homes, and of another journal and another host
        let used = |state: &str, host: Option<&str>, floor: u64| Used {
            state_dir: PathBuf::from(state),
            tart_home: PathBuf::from("/t"),
            socket: PathBuf::from("/s"),
            host_id: host.map(str::to_owned),
            home: None,
            floor: Some(Epoch::new(floor)),
            abandoned: None,
            given_up: Vec::new(),
            more: Map::new(),
        };
        let history = History {
            v: VERSION,
            places: vec![
                used("/a", Some("h"), 3),
                used("/a", None, 5),
                used("/a", Some("other"), 9),
                used("/b", Some("h"), 8),
            ],
            ..History::default()
        };

        // when
        let floors = ["/a", "/c"].map(|state| highest_floor(&history, Path::new(state), "h"));

        // then
        assert_eq!(floors, [Some(Epoch::new(5)), None]);
    }

    #[test]
    fn should_say_a_folder_held_a_floor_when_it_is_of_its_journal_and_host() {
        // given: one entry with a floor, of the journal in /a on host h
        let used = Used {
            state_dir: PathBuf::from("/a"),
            tart_home: PathBuf::from("/t"),
            socket: PathBuf::from("/s"),
            host_id: Some("h".to_owned()),
            home: None,
            floor: Some(Epoch::new(3)),
            abandoned: None,
            given_up: Vec::new(),
            more: Map::new(),
        };
        let history = History {
            v: VERSION,
            places: vec![used],
            ..History::default()
        };

        // when
        let asked = [
            ("/a", "/t", Some("h")),
            ("/a", "/t", None),
            ("/a", "/t", Some("other")),
            ("/b", "/t", Some("h")),
            ("/a", "/u", Some("h")),
        ]
        .map(|(state, home, host)| held(&history, Path::new(state), Path::new(home), host));

        // then
        assert_eq!(asked, [true, true, false, false, false]);
    }

    #[test]
    fn should_give_the_other_homes_of_the_journal_and_host_when_several_are_recorded() {
        // given
        let used = |state: &str, home: &str, host: &str, id: Option<&str>| Used {
            state_dir: PathBuf::from(state),
            tart_home: PathBuf::from(home),
            socket: PathBuf::from("/s"),
            host_id: Some(host.to_owned()),
            home: id.map(|id| HomeId {
                id: id.to_owned(),
                dev: 1,
                ino: 1,
                more: Map::new(),
            }),
            floor: None,
            abandoned: None,
            given_up: Vec::new(),
            more: Map::new(),
        };
        let ran = |mut used: Used| {
            used.floor = Some(mayfly_domain::Epoch::new(3));
            used
        };
        let history = History {
            v: VERSION,
            places: vec![
                // moved away since, and another folder took its path
                used("/a", "/now", "h", Some("9")),
                used("/a", "/first", "h", Some("1")),
                used("/a", "/never", "h", None),
                ran(used("/a", "/ran", "h", None)),
                used("/a", "/theirs", "other", Some("2")),
                used("/b", "/elsewhere", "h", Some("3")),
                used("/a", "/now", "h", Some("4")),
            ],
            ..History::default()
        };

        // when
        let found = homes(&history, Path::new("/a"), Path::new("/now"), "h");

        // then
        assert_eq!(
            found,
            Homes {
                current: Some("4".to_owned()),
                older: vec![
                    (PathBuf::from("/first"), "1".to_owned()),
                    (PathBuf::from("/now"), "9".to_owned()),
                ],
                unrecorded: vec![PathBuf::from("/ran")],
                unknown: vec![PathBuf::from("/never")],
                abandoned: Vec::new(),
            }
        );
    }

    fn given_up(name: &str, instance: Option<&str>) -> GivenUp {
        GivenUp {
            name: name.to_owned(),
            instance: instance.map(str::to_owned),
            more: Map::new(),
        }
    }

    #[test]
    fn should_keep_the_floor_of_a_home_when_it_is_given_up() {
        // given: a history whose only home holds a floor
        let user = ok(mayfly_testkit_shared::world::private_tempdir());
        let at = Whereabouts {
            state_dir: PathBuf::from("/a"),
            tart_home: PathBuf::from("/gone"),
            socket: PathBuf::from("/s"),
        };
        let give_up = || {
            ok(abandon(
                user.path(),
                uid(),
                &at,
                "1",
                "h",
                &[],
                Millis::new(1),
            ));
        };
        give_up();
        let mut history = ok(read(user.path(), uid())).unwrap_or_default();
        for used in &mut history.places {
            used.abandoned = None;
            used.floor = Some(Epoch::new(7));
        }
        ok(replace(
            &history_path(user.path()),
            &ok(serde_json::to_vec(&history)),
        ));

        // when
        give_up();
        let history = ok(read(user.path(), uid())).unwrap_or_default();

        // then
        assert_eq!(
            highest_floor(&history, Path::new("/a"), "h"),
            Some(Epoch::new(7))
        );
    }

    #[test]
    fn should_look_into_a_home_no_more_when_it_was_given_up() {
        // given: a history that lists two former homes and the one in use
        let user = ok(mayfly_testkit_shared::world::private_tempdir());
        let at = |tart_home: &str| Whereabouts {
            state_dir: PathBuf::from("/a"),
            tart_home: PathBuf::from(tart_home),
            socket: PathBuf::from("/s"),
        };
        for (home, id) in [("/gone", "1"), ("/kept", "2"), ("/now", "3")] {
            ok(abandon(
                user.path(),
                uid(),
                &at(home),
                id,
                "h",
                &[],
                Millis::new(1),
            ));
        }
        let mut history = ok(read(user.path(), uid())).unwrap_or_default();
        for used in &mut history.places {
            used.abandoned = None;
        }
        ok(replace(
            &history_path(user.path()),
            &ok(serde_json::to_vec(&history)),
        ));

        // when
        ok(abandon(
            user.path(),
            uid(),
            &at("/gone"),
            "1",
            "h",
            &[given_up("mf-a", None)],
            Millis::new(7),
        ));
        let history = ok(read(user.path(), uid())).unwrap_or_default();
        let found = homes(&history, Path::new("/a"), Path::new("/now"), "h");
        let set_back = homes(&history, Path::new("/a"), Path::new("/gone"), "h");

        // then: given up wherever it is configured, the others as before
        assert_eq!(found.older, [(PathBuf::from("/kept"), "2".to_owned())]);
        assert_eq!(
            found.abandoned,
            [GivenUpHome {
                tart_home: PathBuf::from("/gone"),
                id: "1".to_owned(),
                vms: vec![given_up("mf-a", None)],
                left_alone: true,
                given_up_at: Some(Millis::new(7)),
            }]
        );
        assert_eq!(set_back.current.as_deref(), Some("1"));
        assert_eq!(set_back.abandoned, found.abandoned);
    }

    #[test]
    fn should_not_call_a_path_given_up_when_another_folder_is_there() {
        // given: the folder at a path given up
        let world = World::new();
        let at = world.at("used");
        let history = world.used(&at);
        let id = history.places[0]
            .home
            .clone()
            .unwrap_or_else(|| panic!("no id"))
            .id;
        ok(abandon(
            world.0.path(),
            uid(),
            &at,
            &id,
            "h1",
            &[],
            Millis::new(7),
        ));
        let history = ok(read(world.0.path(), uid())).unwrap_or_default();
        let given_up = || given_up_at(&history, &at.state_dir, &at.tart_home, uid());
        let same = given_up();

        // when: another folder takes the path
        let other = format!("{}\n", "e".repeat(32));
        ok(fs::write(at.tart_home.join(HOME_ID_FILE), other));

        // then
        assert_eq!((same, given_up()), (true, false));
    }

    #[test]
    fn should_keep_the_names_when_a_given_up_home_is_used_and_left() {
        // given: a home given up
        let world = World::new();
        let used_at = world.at("used");
        let other = world.at("other");
        world.used(&used_at);
        let id = id_of(&used_at).unwrap_or_default().trim_end().to_owned();
        ok(abandon(
            world.0.path(),
            uid(),
            &used_at,
            &id,
            "h1",
            &[given_up("mf-a", None)],
            Millis::new(7),
        ));

        // when: a run uses it again, and a later one another folder
        let again = world.used(&used_at);
        let left = world.used(&other);

        // then: looked into again from the first run on, the name left alone in both
        for (history, at) in [(&again, &used_at), (&left, &other)] {
            let found = homes(history, &at.state_dir, &at.tart_home, "h1");
            assert_eq!(found.abandoned.len(), 1);
            assert!(!found.abandoned[0].left_alone);
            assert_eq!(found.abandoned[0].vms, [given_up("mf-a", None)]);
        }
        let found = homes(&left, &other.state_dir, &other.tart_home, "h1");
        assert_eq!(found.older, [(used_at.tart_home.clone(), id)]);
    }

    #[test]
    fn should_be_refused_by_the_first_format_when_a_home_was_given_up() {
        // given
        let world = World::new();
        let at = world.at("used");
        world.used(&at);
        let format = || {
            let text = ok(std::fs::read_to_string(history_path(world.0.path())));
            ok(serde_json::from_str::<Value>(&text))["v"].as_u64()
        };
        let before = format();

        // when: given up, then used again, which takes the mark off and keeps the names
        let id = id_of(&at).unwrap_or_default().trim_end().to_owned();
        let names = [given_up("mf-a", None)];
        ok(abandon(
            world.0.path(),
            uid(),
            &at,
            &id,
            "h1",
            &names,
            Millis::new(7),
        ));
        let given = format();
        world.used(&at);

        // then: a build that knows version 1 alone refuses both
        assert_eq!((before, given, format()), (Some(1), Some(2), Some(2)));
    }

    #[test]
    fn should_keep_every_vm_once_when_a_home_is_given_up_again() {
        // given
        let user = ok(mayfly_testkit_shared::world::private_tempdir());
        let at = Whereabouts {
            state_dir: PathBuf::from("/a"),
            tart_home: PathBuf::from("/gone"),
            socket: PathBuf::from("/s"),
        };

        // when
        let first = [given_up("mf-a", None), given_up("mf-b", Some("2"))];
        let second = [given_up("mf-a", Some("1")), given_up("mf-c", None)];
        ok(abandon(
            user.path(),
            uid(),
            &at,
            "1",
            "h",
            &first,
            Millis::new(7),
        ));
        ok(abandon(
            user.path(),
            uid(),
            &at,
            "1",
            "h",
            &second,
            Millis::new(5),
        ));
        let history = ok(read(user.path(), uid())).unwrap_or_default();

        // then: one entry, with the later time, and every VM once
        let marks: Vec<_> = history
            .places
            .iter()
            .map(|used| (used.abandoned, used.given_up.clone()))
            .collect();
        assert_eq!(
            marks,
            [(
                Some(Millis::new(7)),
                vec![
                    given_up("mf-a", Some("1")),
                    given_up("mf-b", Some("2")),
                    given_up("mf-c", None),
                ]
            )]
        );
    }

    /// The keys an older build reads. A new one is read by it as `more` and dropped by none,
    /// but a changed meaning would be: this is the reminder to ask.
    #[test]
    fn should_write_only_the_keys_of_the_first_format_when_a_floor_is_noted() {
        // given
        let world = World::new();
        let at = world.at("tart");
        std::fs::write(
            at.tart_home.join("mayfly-epoch-floor.json"),
            r#"{"v":1,"epoch":4}"#,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let writing = ok(Writing::take(world.0.path())).unwrap_or_else(|| panic!("the lock"));

        // when
        ok(record(
            &writing,
            world.0.path(),
            uid(),
            &at,
            &at,
            &HostId::new("h1").unwrap_or_else(|e| panic!("{e}")),
        ));

        // then
        let text = ok(std::fs::read_to_string(history_path(world.0.path())));
        let written: Value = ok(serde_json::from_str(&text));
        let keys = |value: &Value| {
            value
                .as_object()
                .map(|map| map.keys().cloned().collect::<Vec<_>>())
        };
        assert_eq!(
            keys(&written),
            Some(vec!["places".to_owned(), "v".to_owned()])
        );
        assert_eq!(
            keys(&written["places"][0]),
            Some(
                [
                    "floor",
                    "home",
                    "host_id",
                    "socket",
                    "state_dir",
                    "tart_home"
                ]
                .map(str::to_owned)
                .to_vec()
            )
        );
    }

    struct World(tempfile::TempDir);

    impl World {
        fn new() -> Self {
            Self(ok(tempfile::tempdir()))
        }

        /// The places with the `TART_HOME` named `tart_home`, which is made.
        fn at(&self, tart_home: &str) -> Whereabouts {
            let at = self.named(tart_home);
            ok(fs::create_dir_all(&at.tart_home));
            at
        }

        fn named(&self, tart_home: &str) -> Whereabouts {
            let state_dir = self.0.path().join("state");
            Whereabouts {
                socket: state_dir.join("mayfly.sock"),
                tart_home: self.0.path().join(tart_home),
                state_dir,
            }
        }

        fn writing(&self) -> Writing {
            ok(Writing::take(self.0.path())).unwrap_or_else(|| panic!("the lock is held"))
        }

        fn record(&self, installed: &Whereabouts, current: &Whereabouts) -> History {
            self.record_as("h1", installed, current)
        }

        fn record_as(&self, host: &str, installed: &Whereabouts, current: &Whereabouts) -> History {
            let host = ok(HostId::new(host));
            ok(record(
                &self.writing(),
                self.0.path(),
                uid(),
                installed,
                current,
                &host,
            ));
            ok(read(self.0.path(), uid())).unwrap_or_else(|| panic!("no history"))
        }

        fn used(&self, at: &Whereabouts) -> History {
            self.record(at, at)
        }
    }

    fn id_of(at: &Whereabouts) -> Option<String> {
        fs::read_to_string(at.tart_home.join(HOME_ID_FILE)).ok()
    }

    #[test]
    fn should_record_the_places_and_an_id_for_the_home_when_they_are_first_used() {
        // given
        let world = World::new();
        let at = world.at("tart");

        // when
        let history = world.used(&at);

        // then
        let home = history.places[0].home.clone().map(|home| home.id);
        assert_eq!(history.places.len(), 1);
        assert_eq!(history.places[0].host_id.as_deref(), Some("h1"));
        assert_eq!(home.map(|id| format!("{id}\n")), id_of(&at));
    }

    #[test]
    fn should_change_nothing_when_the_same_places_are_used_again() {
        // given
        let world = World::new();
        let at = world.at("tart");
        let first = world.used(&at);

        // when
        let second = world.used(&at);

        // then
        assert_eq!(second, first);
    }

    #[test]
    fn should_put_the_current_places_last_when_they_were_used_before() {
        // given
        let world = World::new();
        let (one, two) = (world.at("tart"), world.at("tart2"));
        world.used(&one);
        world.used(&two);

        // when
        let history = world.used(&one);

        // then
        let homes: Vec<_> = history.places.iter().map(|used| &used.tart_home).collect();
        assert_eq!(homes, [&two.tart_home, &one.tart_home]);
    }

    #[test]
    fn should_give_no_new_id_when_a_recorded_home_has_lost_its_own() {
        // given: the folder removed and made again, as a disk not mounted leaves it
        let world = World::new();
        let at = world.at("tart");
        let first = world.used(&at);
        ok(fs::remove_dir_all(&at.tart_home));
        ok(fs::create_dir(&at.tart_home));

        // when
        let second = world.used(&at);

        // then: the evidence stays
        assert_eq!(id_of(&at), None);
        assert_eq!(second, first);
    }

    #[test]
    fn should_follow_a_home_when_it_was_renamed() {
        // given
        let world = World::new();
        let old = world.at("tart");
        let first = world.used(&old);
        let new = world.named("renamed");
        ok(fs::rename(&old.tart_home, &new.tart_home));

        // when
        let history = world.used(&new);

        // then
        assert_eq!(history.places.len(), 1);
        assert_eq!(history.places[0].tart_home, new.tart_home);
        assert_eq!(history.places[0].home, first.places[0].home);
    }

    #[test]
    fn should_keep_both_when_a_home_was_copied() {
        // given
        let world = World::new();
        let one = world.at("tart");
        world.used(&one);
        let copy = world.at("copy");
        ok(fs::copy(
            one.tart_home.join(HOME_ID_FILE),
            copy.tart_home.join(HOME_ID_FILE),
        ));

        // when
        let history = world.used(&copy);

        // then
        let ids: Vec<_> = history
            .places
            .iter()
            .filter_map(|used| used.home.as_ref().map(|home| &home.id))
            .collect();
        assert_eq!(history.places.len(), 2);
        assert_eq!(ids[0], ids[1]);
    }

    #[test]
    fn should_record_the_installed_places_first_when_there_is_no_history() {
        // given: installed for one home, about to use another
        let world = World::new();
        let (installed, current) = (world.at("tart"), world.at("tart2"));

        // when
        let history = world.record(&installed, &current);

        // then: the home not used is recorded and not written to
        let homes: Vec<_> = history.places.iter().map(|used| &used.tart_home).collect();
        assert_eq!(homes, [&installed.tart_home, &current.tart_home]);
        assert_eq!(history.places[0].home, None);
        assert_eq!(id_of(&installed), None);
    }

    #[test]
    fn should_keep_what_a_newer_build_added_when_the_history_is_rewritten() {
        // given
        let world = World::new();
        let (one, two) = (world.at("tart"), world.at("tart2"));
        let mut history = world.used(&one);
        history.more.insert("later".to_owned(), Value::Bool(true));
        history.places[0]
            .more
            .insert("drained".to_owned(), Value::Bool(true));
        let path = history_path(world.0.path());
        ok(replace(&path, &ok(serde_json::to_vec(&history))));

        // when
        let rewritten = world.used(&two);

        // then
        assert_eq!(rewritten.more.get("later"), Some(&Value::Bool(true)));
        assert_eq!(
            rewritten.places[0].more.get("drained"),
            Some(&Value::Bool(true))
        );
    }

    fn floor(at: &Whereabouts, epoch: u64) {
        let path = FloorFile::in_home(&at.tart_home).path().to_path_buf();
        ok(fs::write(path, format!(r#"{{"v":1,"epoch":{epoch}}}"#)));
    }

    fn floors(history: &History) -> Vec<Option<u64>> {
        history
            .places
            .iter()
            .map(|used| used.floor.map(Epoch::get))
            .collect()
    }

    #[test]
    fn should_keep_the_highest_floor_of_each_host_when_places_are_used() {
        // given: the installed home holds a floor, and the run is in another
        let world = World::new();
        let (installed, current) = (world.at("tart"), world.at("tart2"));
        floor(&installed, 5);
        floor(&current, 2);
        let first = world.record(&installed, &current);
        floor(&current, 1);

        // when
        let again = world.used(&current);

        // then: the seeded home's floor is kept, and a lowered one is not taken
        assert_eq!(floors(&first), [Some(5), Some(2)]);
        assert_eq!(floors(&again), [Some(5), Some(2)]);
    }

    #[test]
    fn should_start_a_new_entry_when_another_host_uses_the_same_places() {
        // given: the state directory and the home removed, and installed again
        let world = World::new();
        let at = world.at("tart");
        floor(&at, 9);
        let first = world.used(&at);
        ok(fs::remove_dir_all(&at.tart_home));
        ok(fs::create_dir(&at.tart_home));

        // when
        let history = world.record_as("h2", &at, &at);

        // then: the new host has an id in the folder and no floor of the old one
        assert_eq!(history.places[0], first.places[0]);
        assert_eq!(history.places.len(), 2);
        assert_eq!(history.places[1].host_id.as_deref(), Some("h2"));
        assert_eq!(floors(&history), [Some(9), None]);
        let id = history.places[1].home.clone().map(|home| home.id);
        assert_eq!(id.map(|id| format!("{id}\n")), id_of(&at));
    }

    #[test]
    fn should_keep_the_first_identity_when_the_folder_at_the_path_holds_another_id() {
        // given
        let world = World::new();
        let at = world.at("tart");
        let first = world.used(&at);
        ok(fs::write(
            at.tart_home.join(HOME_ID_FILE),
            "0".repeat(32) + "\n",
        ));

        // when
        let second = world.used(&at);

        // then
        assert_eq!(second, first);
    }

    #[test]
    fn should_take_the_new_device_number_when_only_it_changed() {
        // given: as a volume mounted again gives it
        let world = World::new();
        let at = world.at("tart");
        let first = world.used(&at);
        let mut mounted = first.clone();
        if let Some(home) = &mut mounted.places[0].home {
            home.dev = home.dev.wrapping_add(1);
        }
        let path = history_path(world.0.path());
        ok(replace(&path, &ok(serde_json::to_vec(&mounted))));

        // when
        let history = world.used(&at);

        // then
        assert_eq!(history, first);
    }

    #[test]
    fn should_record_one_folder_once_when_it_is_reached_by_another_name() {
        // given: renamed, with a link left where it was
        let world = World::new();
        let old = world.at("tart");
        world.used(&old);
        let new = world.named("renamed");
        ok(fs::rename(&old.tart_home, &new.tart_home));
        ok(std::os::unix::fs::symlink(&new.tart_home, &old.tart_home));

        // when
        let history = world.used(&new);

        // then
        let homes: Vec<_> = history.places.iter().map(|used| &used.tart_home).collect();
        assert_eq!(homes, [&new.tart_home]);
    }

    #[test]
    fn should_take_the_entry_of_the_folder_when_it_moved_onto_a_used_path() {
        // given: two homes used, the second removed and the first renamed to its path
        let world = World::new();
        let (one, two) = (world.at("tart"), world.at("tart2"));
        let first = world.used(&one);
        world.used(&two);
        ok(fs::remove_dir_all(&two.tart_home));
        ok(fs::rename(&one.tart_home, &two.tart_home));

        // when
        let history = world.used(&two);

        // then: the current entry has the folder's id, and the other folder stays on record
        assert_eq!(history.places.len(), 2);
        assert_eq!(history.places[1].home, first.places[0].home);
        assert_eq!(history.places[1].tart_home, two.tart_home);
        assert_ne!(history.places[0].home, history.places[1].home);
    }

    #[test]
    fn should_wait_no_longer_when_the_lock_stays_held() {
        // given
        let world = World::new();
        let held = world.writing();
        let runtime = ok(tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build());

        // when
        let second = runtime.block_on(lock_within(world.0.path(), 2));

        // then
        assert!(matches!(second, Err(HistoryError::Io(..))), "{second:?}");
        drop(held);
        assert!(runtime.block_on(lock_within(world.0.path(), 1)).is_ok());
    }

    #[test]
    fn should_let_a_start_go_on_when_only_the_disk_is_full() {
        // given
        let at = || PathBuf::from("/p");
        let failed = |kind| HistoryError::Io(at(), io::Error::from(kind));

        // when
        let went_on = [
            failed(io::ErrorKind::StorageFull),
            failed(io::ErrorKind::QuotaExceeded),
            failed(io::ErrorKind::PermissionDenied),
            refused(&at(), "does not read", RESTORE.to_owned()),
        ]
        .map(|error| error.may_go_on());

        // then
        assert_eq!(went_on, [true, true, false, false]);
    }

    /// The refusal `record` gives for what is at `places`, which is left as it was.
    fn refusal(world: &World, at: &Whereabouts, file: &Path) -> String {
        let before = fs::read(file).ok();
        let host = ok(HostId::new("h1"));
        match record(&world.writing(), world.0.path(), uid(), at, at, &host) {
            Err(refused @ HistoryError::Refused { .. }) => {
                assert_eq!(fs::read(file).ok(), before);
                refused.to_string()
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn should_name_the_way_out_when_the_history_does_not_read() {
        // given
        let world = World::new();
        let at = world.at("tart");
        world.used(&at);
        let path = history_path(world.0.path());
        let cases: [(&[u8], &str); 4] = [
            (
                b"{",
                "Restore it from a backup, which forgets the places used since it was made. With none",
            ),
            (b"\xff\xfe", "Restore it from a backup"),
            (br#"{"v":1,"places":7}"#, "Restore it from a backup"),
            (br#"{"v":3,"places":7}"#, "Run that newer mayfly again"),
        ];
        for (bytes, way_out) in cases {
            ok(fs::write(&path, bytes));

            // when
            let said = refusal(&world, &at, &path);

            // then
            assert!(said.contains(way_out), "{said}");
            assert!(said.contains("launchctl kickstart"), "{said}");
        }
    }

    #[test]
    fn should_name_the_way_out_when_a_file_cannot_be_trusted() {
        // given: write bits for others and, for anyone but root, no leave to read
        let world = World::new();
        let at = world.at("tart");
        world.used(&at);
        let path = history_path(world.0.path());
        ok(fs::set_permissions(
            &path,
            fs::Permissions::from_mode(0o222),
        ));

        // when
        let host = ok(HostId::new("h1"));
        let tried = record(&world.writing(), world.0.path(), uid(), &at, &at, &host);
        let writable = match tried {
            Err(refused @ HistoryError::Refused { .. }) => refused.to_string(),
            other => panic!("{other:?}"),
        };
        ok(fs::remove_file(&path));
        ok(fs::create_dir(&path));
        let folder = refusal(&world, &at, &path);
        ok(fs::remove_dir(&path));
        let id = at.tart_home.join(HOME_ID_FILE);
        ok(fs::write(&id, "not an id\n"));
        let no_id = refusal(&world, &at, &id);

        // then
        let fix = format!("Run `chmod go-w {}`", trusted_file::shell_quoted(&path));
        assert!(writable.contains(&fix), "{writable}");
        assert!(folder.contains("not a regular file"), "{folder}");
        assert!(
            no_id.contains("does not hold a home id. Write into it"),
            "{no_id}"
        );
    }

    #[test]
    fn should_refuse_a_link_that_leads_to_nothing_when_a_file_is_one() {
        // given
        let world = World::new();
        let at = world.at("tart");
        world.used(&at);
        let history = history_path(world.0.path());
        let id = at.tart_home.join(HOME_ID_FILE);
        for path in [history, id] {
            let kept = ok(fs::read(&path));
            ok(fs::remove_file(&path));
            ok(std::os::unix::fs::symlink(
                world.0.path().join("gone"),
                &path,
            ));
            let host = ok(HostId::new("h1"));

            // when
            let recorded = record(&world.writing(), world.0.path(), uid(), &at, &at, &host);

            // then: refused, and the link left
            let said = recorded.map_err(|e| e.to_string());
            assert!(
                matches!(&said, Err(said) if said.contains("leads to nothing")),
                "{said:?}"
            );
            assert!(ok(fs::symlink_metadata(&path)).file_type().is_symlink());
            ok(fs::remove_file(&path));
            ok(fs::write(&path, kept));
            ok(fs::set_permissions(
                &path,
                fs::Permissions::from_mode(0o600),
            ));
        }
    }
}
