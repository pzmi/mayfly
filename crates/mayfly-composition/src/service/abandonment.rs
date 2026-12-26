//! `service install --replace --leave-vms`: giving up a former `TART_HOME` that is gone for
//! good (ADR 0095, decision 10).
//!
//! **The evidence is a list of names** that this command freezes: every clone name in the base
//! record of the folder, less a name a remaining folder holds on disk. The data plane writes a
//! clone's name there before it clones, so no VM mayfly made in that folder is missing from it
//! (the limits, a VM moved or a record deleted by hand, are the runbook's). Nothing is read from
//! a journal and no `tart` runs: recovery records each listed VM's attempt as lost when it
//! starts.
//!
//! **Nobody can tell an unmounted volume from a folder gone for good.** That it is gone is the
//! operator's word, so a folder is given up only when named by this flag, and by name when more
//! than one cannot be managed.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use mayfly_adapter_tart::BaseRecords;
use mayfly_adapter_tart::bases::Record as BasesRecord;

use super::places::{self, GivenUp, History};
use crate::identity::known_host_id;
use crate::paths::Whereabouts;

/// Where a former folder is known to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// The path recorded for it.
    At(PathBuf),
    /// No path of it is on record: only this record of bases names it. The record is never read
    /// as a folder.
    RecordOnly(PathBuf),
}

/// A former `TART_HOME` mayfly cannot manage, and what giving it up would give up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LostFolder {
    /// Where it was last recorded.
    pub location: Location,
    /// Its id.
    pub id: String,
    /// What keeps it from being managed.
    pub why: String,
    /// The folder is there and does not read: it is to be fixed, and `--leave-vms` refuses it.
    pub unread: bool,
    /// The new `TART_HOME` has its id and holds every VM on record for it, as a copy does.
    pub held_by_new: bool,
    /// It was given up before and was named again: nothing changes.
    pub again: bool,
    /// The VMs that giving it up would record lost.
    pub vms: Vec<GivenUp>,
    /// The names given up with it before, which are left alone already.
    pub before: Vec<String>,
}

impl LostFolder {
    /// The names of its VMs.
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.vms.iter().map(|vm| vm.name.as_str()).collect()
    }

    /// Where it was recorded, when a path of it was.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match &self.location {
            Location::At(path) => Some(path),
            Location::RecordOnly(_) => None,
        }
    }

    /// How a message names it.
    #[must_use]
    pub fn shown(&self) -> String {
        match &self.location {
            Location::At(path) => path.display().to_string(),
            Location::RecordOnly(record) => {
                format!("a folder that only {} names", record.display())
            }
        }
    }

    /// Whether `named`, an argument of `--leave-vms=`, is this folder.
    fn is(&self, named: &str) -> bool {
        named == self.id || self.path() == Some(Path::new(named))
    }
}

/// Why nothing is given up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// A folder with the id reads.
    FolderStillThere {
        /// Where it reads.
        at: PathBuf,
    },
    /// The folder at the path is another by its id and holds VMs on record for the lost one.
    FolderHoldsItsVms {
        /// The path.
        at: PathBuf,
        /// The names.
        vms: Vec<String>,
    },
    /// The path or its `vms` is there and cannot be read.
    FolderUnread {
        /// The path.
        at: PathBuf,
        /// Why.
        why: String,
    },
    /// The folder's record of bases does not read, so its VMs cannot be named.
    BaseRecordUnread {
        /// The record.
        record: PathBuf,
    },
    /// Another former folder reads with the id of the one to give up.
    SameIdInAFormerFolder {
        /// That folder.
        other: PathBuf,
    },
    /// The record in use names no folder and holds clones: they may be any folder's.
    UnnamedRecord {
        /// The record.
        record: PathBuf,
    },
    /// More than one folder cannot be managed and `--leave-vms` named none.
    SeveralLost {
        /// Them.
        folders: Vec<LostFolder>,
    },
    /// Other folders cannot be managed than when the command looked, before it stopped the
    /// service.
    Changed,
    /// `--leave-vms=` named no folder that cannot be managed.
    NoSuchFolder {
        /// What was named.
        named: String,
    },
}

/// What the folder at `path` answers.
enum Reads {
    /// It and its `vms` read; its id when it has one.
    Folder(Option<String>),
    /// It is not there.
    Missing,
    /// It is there and does not read.
    Unread(String),
}

fn listed(dir: &Path) -> io::Result<Option<BTreeSet<String>>> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<_>>()
            .map(Some),
        // a link to a disk that is not mounted is not found, but it is there
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && matches!(fs::symlink_metadata(dir), Err(m) if m.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn reads(path: &Path, uid: u32) -> Reads {
    let unread = |at: &Path, e: io::Error| Reads::Unread(format!("{} ({e})", at.display()));
    match listed(path) {
        Ok(Some(_)) => {}
        Ok(None) => return Reads::Missing,
        Err(e) => return unread(path, e),
    }
    let vms = path.join("vms");
    match listed(&vms) {
        Ok(_) => Reads::Folder(places::home_id(path, uid)),
        Err(e) => unread(&vms, e),
    }
}

/// The names of the VMs `path` holds on disk; none when it has no `vms`.
///
/// # Errors
/// [`Refusal::FolderUnread`]: it is there and cannot be listed, so what it holds is not known.
fn on_disk(path: &Path) -> Result<BTreeSet<String>, Refusal> {
    let vms = path.join("vms");
    listed(&vms)
        .map(Option::unwrap_or_default)
        .map_err(|e| Refusal::FolderUnread {
            at: path.to_path_buf(),
            why: format!("{} ({e})", vms.display()),
        })
}

/// `/Volumes/<X>` of a path under it that is not there: a hint for a message, never a decision.
#[must_use]
pub fn unmounted_volume(path: &Path) -> Option<PathBuf> {
    let under = path.strip_prefix("/Volumes").ok()?;
    let volume = Path::new("/Volumes").join(under.components().next()?);
    (!volume.exists()).then_some(volume)
}

/// What is known of the former folders of one state directory.
struct Former {
    /// Each path recorded with an id, the latest first: a folder of its own each.
    folders: Vec<(String, Location)>,
    /// The former paths no id was recorded for.
    paths: Vec<PathBuf>,
}

/// The former folders: each path and id recorded, but those given up, the folder in use (the
/// new `TART_HOME` with its id, `new_id`, or one whose id does not read) and a folder renamed to
/// it, which the next daemon takes for the new one. A copy is not a rename: its original is a
/// former folder whatever the new one holds.
fn former(
    new: &Whereabouts,
    new_id: Option<&str>,
    installed: &[Whereabouts],
    history: &History,
    uid: u32,
    host: &str,
) -> Former {
    let ours = history.places.iter().rev().filter(|used| {
        used.state_dir == new.state_dir && used.host_id.as_deref().is_none_or(|own| own == host)
    });
    let given_up: BTreeSet<(&Path, &str)> = ours
        .clone()
        .filter(|used| used.abandoned.is_some())
        .filter_map(|used| Some((used.tart_home.as_path(), used.home.as_ref()?.id.as_str())))
        .collect();
    let mut folders: Vec<(String, Location)> = Vec::new();
    for used in ours.clone() {
        let Some(id) = used.home.as_ref().map(|home| &home.id) else {
            continue;
        };
        let path = &used.tart_home;
        let in_use = *path == new.tart_home && new_id.is_none_or(|new_id| new_id == id);
        let renamed = *path != new.tart_home
            && places::renamed(history, uid, &new.state_dir, path, &new.tart_home)
                == places::Renamed::Same;
        let folder = (id.clone(), Location::At(path.clone()));
        if in_use
            || renamed
            || given_up.contains(&(path.as_path(), id.as_str()))
            || folders.contains(&folder)
        {
            continue;
        }
        folders.push(folder);
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for daemon in installed {
        let path = &daemon.tart_home;
        if daemon.state_dir == new.state_dir
            && *path != new.tart_home
            && !paths.contains(path)
            && !ours
                .clone()
                .any(|used| used.tart_home == *path && used.home.is_some())
        {
            paths.push(path.clone());
        }
    }
    Former { folders, paths }
}

/// The record that speaks of the folder with `id`, its file, and the record in use.
fn record_of(state_dir: &Path, id: &str) -> Result<Option<BasesRecord>, Refusal> {
    let bases = BaseRecords::open(state_dir.join("images").join("bases.json"));
    let unread = |record: PathBuf| Refusal::BaseRecordUnread { record };
    let in_use = bases
        .read()
        .map_err(|_| unread(bases.path().to_path_buf()))?;
    if in_use.home.as_deref() == Some(id) {
        return Ok(Some(in_use));
    }
    if in_use.home.is_none()
        && (!in_use.former_clones.is_empty()
            || in_use.bases.values().any(|base| !base.clones.is_empty()))
    {
        return Err(Refusal::UnnamedRecord {
            record: bases.path().to_path_buf(),
        });
    }
    bases
        .set_aside(id)
        .map_err(|_| unread(bases.dir().join(format!("bases.{id}.json"))))
}

/// The clones `record` names, less those in `held`.
fn recorded(record: &BasesRecord, held: &BTreeSet<String>) -> Vec<GivenUp> {
    let mut names: std::collections::BTreeMap<&String, Option<&String>> = record
        .former_clone_disks
        .iter()
        .map(|(name, disk)| (name, Some(&disk.instance_id)))
        .collect();
    let kept = std::iter::once(&record.former_clones);
    for clones in kept.chain(record.bases.values().map(|base| &base.clones)) {
        for (name, instance) in clones {
            let slot = names.entry(name).or_default();
            if let Some(instance) = instance {
                *slot = Some(instance);
            }
        }
    }
    names
        .into_iter()
        .filter(|(name, _)| !held.contains(*name))
        .map(|(name, instance)| GivenUp {
            name: name.clone(),
            instance: instance.cloned(),
            more: serde_json::Map::new(),
        })
        .collect()
}

/// The former folders of `new`'s state directory that a daemon there could not manage: known by
/// the history of places, the install record or a base record set aside, and read at none of the
/// paths recorded for them. A renamed folder, one that reads as the new `TART_HOME` with every
/// VM on record for it, is not among them.
///
/// Nothing is written. A state directory no daemon ran in has none.
///
/// # Errors
/// [`Refusal::BaseRecordUnread`] and [`Refusal::UnnamedRecord`]: the VMs cannot be named.
pub fn lost(
    new: &Whereabouts,
    installed: &[Whereabouts],
    history: Option<&History>,
    uid: u32,
) -> Result<Vec<LostFolder>, Refusal> {
    let Ok(Some(host)) = known_host_id(&new.state_dir) else {
        return Ok(Vec::new());
    };
    let none = History::default();
    let history = history.unwrap_or(&none);
    let new_id = match reads(&new.tart_home, uid) {
        Reads::Folder(id) => id,
        Reads::Missing | Reads::Unread(_) => None,
    };
    let mut former = former(
        new,
        new_id.as_deref(),
        installed,
        history,
        uid,
        &host.to_string(),
    );
    // a record set aside under an id the history does not list: the folder is known by it alone
    let bases = BaseRecords::open(new.state_dir.join("images").join("bases.json"));
    let aside = bases
        .set_aside_ids()
        .map_err(|_| Refusal::BaseRecordUnread {
            record: bases.dir().to_path_buf(),
        })?;
    let unlisted: Vec<(String, PathBuf)> = aside
        .into_iter()
        .filter(|(id, _)| {
            new_id.as_ref() != Some(id)
                && !history
                    .places
                    .iter()
                    .any(|used| used.home.as_ref().is_some_and(|home| home.id == *id))
        })
        .collect();
    // one id-less path and one such record are taken for one folder; with more, which is which
    // is not known
    let only = unlisted.len() == 1;
    for (id, record) in unlisted {
        let location = match former.paths.as_slice() {
            [path] if only => Location::At(path.clone()),
            _ => Location::RecordOnly(record),
        };
        if let Location::At(path) = &location {
            former.paths.retain(|other| other != path);
        }
        former.folders.push((id, location));
    }
    // what the remaining folders hold on disk is theirs, not the lost one's
    let mut held = BTreeSet::new();
    let mut unlisted_vms = None;
    let mut hold = |path: &Path| match on_disk(path) {
        Ok(names) => held.extend(names),
        Err(why) => unlisted_vms = Some(why),
    };
    hold(&new.tart_home);
    for (id, location) in &former.folders {
        if let Location::At(path) = location
            && matches!(reads(path, uid), Reads::Folder(Some(found)) if found == *id)
        {
            hold(path);
        }
    }
    for path in &former.paths {
        hold(path);
    }
    let mut lost = Vec::new();
    for (id, location) in former.folders {
        let answer = match &location {
            Location::At(path) => Some(reads(path, uid)),
            Location::RecordOnly(_) => None,
        };
        if matches!(&answer, Some(Reads::Folder(Some(found))) if *found == id) {
            continue;
        }
        let unread = matches!(answer, Some(Reads::Unread(_)));
        let why = match answer {
            None => "no path of it is on record".to_owned(),
            Some(Reads::Missing) => "it is not there".to_owned(),
            Some(Reads::Unread(why)) => format!("it cannot be read: {why}"),
            Some(Reads::Folder(_)) => "another folder is at its path".to_owned(),
        };
        let record = record_of(&new.state_dir, &id)?;
        let on_record = record
            .as_ref()
            .map_or_else(Vec::new, |record| recorded(record, &BTreeSet::new()));
        let held_by_new = new_id.as_ref() == Some(&id) && {
            let there = on_disk(&new.tart_home)?;
            on_record.iter().all(|vm| there.contains(&vm.name))
        };
        let before: BTreeSet<&String> = history
            .places
            .iter()
            .filter(|used| used.home.as_ref().is_some_and(|home| home.id == id))
            .flat_map(|used| &used.given_up)
            .map(|vm| &vm.name)
            .collect();
        let vms = on_record
            .into_iter()
            .filter(|vm| !held.contains(&vm.name) && !before.contains(&vm.name))
            .collect();
        let before = before.into_iter().cloned().collect();
        lost.push(LostFolder {
            location,
            id,
            why,
            unread,
            held_by_new,
            again: false,
            vms,
            before,
        });
    }
    if !lost.is_empty()
        && let Some(why) = unlisted_vms
    {
        return Err(why);
    }
    Ok(lost)
}

/// The folder `named` that was given up before, as a `--leave-vms=` repeated names it.
fn given_up_before(
    new: &Whereabouts,
    history: &History,
    uid: u32,
    named: &str,
) -> Option<LostFolder> {
    // a path names the folder that is there now, when one reads
    let here = places::home_id(Path::new(named), uid);
    let used = history.places.iter().rev().find(|used| {
        used.state_dir == new.state_dir
            && used.abandoned.is_some()
            && used.home.as_ref().is_some_and(|home| {
                home.id == named
                    || (used.tart_home == Path::new(named)
                        && here.as_ref().is_none_or(|here| *here == home.id))
            })
    })?;
    let id = used.home.as_ref()?.id.clone();
    let location = if used.tart_home.as_os_str().is_empty() {
        Location::RecordOnly(
            new.state_dir
                .join("images")
                .join(format!("bases.{id}.json")),
        )
    } else {
        Location::At(used.tart_home.clone())
    };
    Some(LostFolder {
        location,
        id,
        why: "it was given up before".to_owned(),
        unread: false,
        held_by_new: false,
        again: true,
        vms: Vec::new(),
        before: used.given_up.iter().map(|vm| vm.name.clone()).collect(),
    })
}

/// The folders `--leave-vms` gives up: those `named`, or the only one. A named folder that was
/// given up before counts as done. Checked again after the old daemon is unloaded and the state
/// directory's locks are held, so that what is read here is what the mark is written from.
///
/// A flag with nothing to give up is refused while a former folder reads, unless something
/// else is in its way: another state directory's daemon or a recorded folder that is gone.
///
/// # Errors
/// [`Refusal`]; nothing is to be written then.
pub fn chosen(
    new: &Whereabouts,
    installed: &[Whereabouts],
    history: Option<&History>,
    uid: u32,
    named: &[String],
) -> Result<Vec<LostFolder>, Refusal> {
    let lost = lost(new, installed, history, uid)?;
    let none = History::default();
    let history = history.unwrap_or(&none);
    let mut again = Vec::new();
    let chosen = if named.is_empty() {
        if lost.len() > 1 {
            return Err(Refusal::SeveralLost { folders: lost });
        }
        lost
    } else {
        for name in named {
            if !lost.iter().any(|folder| folder.is(name)) {
                let before = given_up_before(new, history, uid, name).ok_or_else(|| {
                    Refusal::NoSuchFolder {
                        named: name.clone(),
                    }
                })?;
                again.push(before);
            }
        }
        lost.into_iter()
            .filter(|folder| named.iter().any(|name| folder.is(name)))
            .collect()
    };
    let Ok(Some(host)) = known_host_id(&new.state_dir) else {
        return Ok(chosen);
    };
    let new_id = match reads(&new.tart_home, uid) {
        Reads::Folder(id) => id,
        Reads::Missing | Reads::Unread(_) => None,
    };
    let former = former(
        new,
        new_id.as_deref(),
        installed,
        history,
        uid,
        &host.to_string(),
    );
    let former_paths = || {
        former
            .folders
            .iter()
            .filter_map(|(_, location)| match location {
                Location::At(path) => Some(path),
                Location::RecordOnly(_) => None,
            })
    };
    for folder in &chosen {
        if let Some(at) = folder.path() {
            match reads(at, uid) {
                Reads::Missing => {}
                Reads::Unread(why) => {
                    return Err(Refusal::FolderUnread {
                        at: at.to_path_buf(),
                        why,
                    });
                }
                Reads::Folder(_) => {
                    // every name on record, one a remaining folder holds too included
                    let record = record_of(&new.state_dir, &folder.id)?;
                    let there = on_disk(at)?;
                    let vms: Vec<String> = record
                        .as_ref()
                        .map_or_else(Vec::new, |record| recorded(record, &BTreeSet::new()))
                        .into_iter()
                        .map(|vm| vm.name)
                        .filter(|name| there.contains(name))
                        .collect();
                    if !vms.is_empty() {
                        return Err(Refusal::FolderHoldsItsVms {
                            at: at.to_path_buf(),
                            vms,
                        });
                    }
                }
            }
        }
        for other in former_paths().chain(&former.paths) {
            if *other != new.tart_home
                && Some(other.as_path()) != folder.path()
                && matches!(reads(other, uid), Reads::Folder(Some(id)) if id == folder.id)
            {
                return Err(Refusal::SameIdInAFormerFolder {
                    other: other.clone(),
                });
            }
        }
    }
    let nothing_else = installed
        .iter()
        .all(|daemon| daemon.state_dir == new.state_dir && super::is_there(&daemon.tart_home));
    if chosen.is_empty()
        && again.is_empty()
        && nothing_else
        && let Some(at) = former_paths().find(|path| matches!(reads(path, uid), Reads::Folder(_)))
    {
        return Err(Refusal::FolderStillThere { at: at.clone() });
    }
    Ok(chosen.into_iter().chain(again).collect())
}
