//! The lock of an image or a base that a `tart` process holds as long as it lives (CP-26).
//!
//! A killed `mayflyd` leaves the `tart pull`, `tart clone`, `tart set` or `tart delete` it had
//! started running: each is the leader of a process group of its own, and nobody is left to end it.
//! What the next run lists then says nothing of how that call ends, and what it does under the same
//! name is done beside it: a late `tart delete` takes a base that was built again.
//!
//! So each of those calls the image store makes gets, as its stdin, an open file with an exclusive
//! lock (`flock`) of the image or base it works on. The lock belongs to the open file, not to a
//! process: it lasts until this run lets go of it ([`Held`]) and until the last process that has the
//! file has ended. A killed run lets go by dying, its child does not. The next run finds the lock
//! taken: it does nothing to the image or the base ([`NotTaken::Busy`], answered `VmError::Busy`) and
//! names it as open ([`Locks::left`]), so what is listed of it settles nothing
//! (`formal/image_store.qnt`, `noReadyBaseIsDeleted` and `notAppliedOnlyWhenOver`).
//!
//! **A job's clone** has the lock of the base it is made from. One left running is not in Tart's list
//! until it is done: without the lock an eviction would find no clone of the base, delete it and forget
//! the clone's name. Pinned by
//! `tests/tart/images/leftover.rs::should_keep_a_base_when_a_jobs_clone_of_it_outlived_its_run`.
//!
//! **What has no lock.** The `set` and delete of a job's VM: "nothing is open" says nothing of
//! those, which the VM's own proof settles. A guest's `exec`, whose stdin Tart reads. And
//! `tart run`, which lives as long as its VM, under a shim with a directory of its own
//! ([`crate::shim`]). Pinned by
//! `tests/tart/images/leftover.rs::should_hold_the_lock_when_a_call_that_changes_something_runs`.
//!
//! **A lock is of one Tart folder.** A base has the same name in each, and a process works in the
//! folder it was started for, so the folder's id is in the file's name and only the locks of the folder
//! in use are asked: a process that is stuck in one that was moved from, or given up, holds up nothing in
//! the new one (pinned by `tests::should_leave_a_lock_behind_when_the_folder_is_another`). A run that
//! cannot tell its folder's id takes every lock for its own folder's, and every run does so with a lock
//! that names no folder: what is not known is not free.
//!
//! The files are in mayfly's own folder beside the record of the bases, not in `TART_HOME`. One
//! stays for each image and base there ever was, a few bytes long: a lock file that is removed while
//! somebody opens it is a lock two can hold.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, FileExt};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mayfly_data::{BaseName, OpenBy, OpenEffect, OpenTarget};
use mayfly_domain::ImageDigest;
use rustix::fs::{Mode, OFlags};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::bases::home_id;

/// The most bytes of a lock file read: a process id.
const LIMIT: u64 = 16;

/// The lock files of one deployment.
#[derive(Debug)]
pub struct Locks {
    dir: PathBuf,
    /// This run's turns, by file name: its effects on one image or base wait for each other here.
    turns: Mutex<BTreeMap<String, Arc<AsyncMutex<()>>>>,
    /// Guards every try of a lock, so that this run never takes a try of its own for a process.
    state: Arc<Mutex<State>>,
}

#[derive(Debug, Default)]
struct State {
    /// The files whose lock this run holds.
    mine: BTreeSet<String>,
    /// The files it was said of that they are taken or cannot be used: once, until they are free.
    said: BTreeSet<String>,
}

fn guard(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why a lock was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotTaken {
    /// A process that this run does not wait for has it.
    Busy,
    /// The file could not be made, opened or locked.
    Unusable,
}

/// A lock this run holds, let go of when it is dropped.
#[derive(Debug)]
pub struct Held {
    file: File,
    name: String,
    state: Arc<Mutex<State>>,
    /// A call has the file, and it was not seen to end.
    at_work: AtomicBool,
    _turn: OwnedMutexGuard<()>,
}

impl Held {
    /// The stdin of a call that works under this lock, which [`Held::ended`] is to be told of. What an
    /// earlier call wrote is cleared first, so a process id in the file is never another call's.
    pub(crate) fn stdin(&self) -> io::Result<Stdio> {
        self.file.set_len(0)?;
        let file = self.file.try_clone()?;
        self.at_work.store(true, Ordering::Relaxed);
        Ok(file.into())
    }

    /// Notes the process that has the file now, for the run that may find it later. One that is not
    /// noted holds the lock all the same.
    pub(crate) fn note(&self, pid: Option<u32>) {
        if let Some(pid) = pid {
            let _noted = self.file.write_all_at(pid.to_string().as_bytes(), 0);
        }
    }

    /// The call was reaped, or never began.
    pub(crate) fn ended(&self) {
        self.at_work.store(false, Ordering::Relaxed);
    }
}

impl Drop for Held {
    /// Unlocks once the call has ended, rather than only closing: a child of another call, between its
    /// fork and its exec, has a copy of every open file for a moment, and the next one to take the lock
    /// would find it busy. While the call may still work the file is only closed, and the lock stays with
    /// whoever has it. Pinned by
    /// `tests/tart/images/leftover.rs::should_keep_the_lock_when_a_call_is_dropped_and_something_of_it_goes_on`.
    fn drop(&mut self) {
        let mut state = guard(&self.state);
        state.mine.remove(&self.name);
        if !self.at_work.load(Ordering::Relaxed) {
            let _unlocked = self.file.unlock();
        }
    }
}

/// `[<home>.]image-<hex>.lock` or `[<home>.]base-<name>.lock`.
fn file_name(home: Option<&str>, target: &OpenTarget) -> String {
    let of_home = home.map(|id| format!("{id}.")).unwrap_or_default();
    match target {
        OpenTarget::Image(digest) => {
            let digest = digest.as_str();
            let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
            format!("{of_home}image-{hex}.lock")
        }
        OpenTarget::Base(name) => format!("{of_home}base-{name}.lock"),
    }
}

/// The home and the target [`file_name`] names `name` for.
fn read_name(name: &str) -> Option<(Option<&str>, OpenTarget)> {
    let stem = name.strip_suffix(".lock")?;
    let (home, stem) = match stem.split_once('.') {
        Some((home, stem)) if home_id(home) => (Some(home), stem),
        Some(_) => return None,
        None => (None, stem),
    };
    let target = match stem.strip_prefix("image-") {
        Some(hex) => OpenTarget::Image(ImageDigest::new(&format!("sha256:{hex}")).ok()?),
        None => OpenTarget::Base(BaseName::new(stem.strip_prefix("base-")?).ok()?),
    };
    Some((home, target))
}

/// Whether a lock of `one` may be of the folder `other`: it is, or one of the two is not known.
fn may_be_of(one: Option<&str>, other: Option<&str>) -> bool {
    one.is_none() || other.is_none() || one == other
}

/// The process id in `file`, if it is one.
fn noted(file: &File) -> Option<u32> {
    let mut text = String::new();
    file.take(LIMIT).read_to_string(&mut text).ok()?;
    text.parse().ok()
}

impl Locks {
    /// The locks kept in `dir`, which is made when the first is taken.
    #[must_use]
    pub fn in_dir(dir: PathBuf) -> Self {
        Self {
            dir,
            turns: Mutex::default(),
            state: Arc::default(),
        }
    }

    fn turn(&self, file: &str) -> Arc<AsyncMutex<()>> {
        let mut turns = self.turns.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(turns.entry(file.to_owned()).or_default())
    }

    fn open(&self, file: &str, flags: OFlags) -> io::Result<File> {
        let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let mode = Mode::RUSR | Mode::WUSR;
        let file = File::from(rustix::fs::open(self.dir.join(file), flags, mode)?);
        if file.metadata()?.is_file() {
            Ok(file)
        } else {
            Err(ErrorKind::InvalidInput.into())
        }
    }

    /// The names of the lock files there are; none before the first was taken.
    fn files(&self) -> io::Result<Vec<String>> {
        let entries = match fs::read_dir(&self.dir) {
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let names = entries.map(|entry| entry.map(|entry| entry.file_name().into_string().ok()));
        Ok(names
            .collect::<io::Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect())
    }

    /// Who has the lock of `file`, a file of another run or of nobody. The caller has the guard.
    fn try_file(&self, state: &mut State, file: &str) -> Result<(), OpenBy> {
        let tried = self
            .open(file, OFlags::RDONLY)
            .and_then(|opened| match opened.try_lock() {
                Ok(()) => opened.unlock().map(|()| None),
                Err(fs::TryLockError::WouldBlock) => Ok(Some(noted(&opened))),
                Err(fs::TryLockError::Error(err)) => Err(err),
            });
        match tried {
            Ok(None) => {
                state.said.remove(file);
                Ok(())
            }
            Ok(Some(pid)) => {
                say_taken(state, file, pid);
                Err(OpenBy::Process { pid })
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => {
                say_unusable(state, file, &err);
                Err(OpenBy::Process { pid: None })
            }
        }
    }

    /// Takes the lock of `target` in the folder `home`, waiting for the other effects of this run and
    /// for nobody else. `None` when the folder's id is not known.
    ///
    /// # Errors
    /// [`NotTaken`]: nothing may be done to `target`.
    pub async fn take(&self, home: Option<&str>, target: &OpenTarget) -> Result<Held, NotTaken> {
        let name = file_name(home, target);
        let turn = self.turn(&name).lock_owned().await;
        self.grab(turn, name, home, target)
    }

    /// [`Locks::take`] without waiting for this run's other effects either.
    ///
    /// # Errors
    /// [`NotTaken`]: nothing may be done to `target`.
    pub fn try_take(&self, home: Option<&str>, target: &OpenTarget) -> Result<Held, NotTaken> {
        let name = file_name(home, target);
        let turn = self.turn(&name).try_lock_owned();
        self.grab(turn.map_err(|_| NotTaken::Busy)?, name, home, target)
    }

    fn grab(
        &self,
        turn: OwnedMutexGuard<()>,
        name: String,
        home: Option<&str>,
        target: &OpenTarget,
    ) -> Result<Held, NotTaken> {
        let mut state = guard(&self.state);
        let unusable = |state: &mut State, err: &io::Error| {
            say_unusable(state, &name, err);
            NotTaken::Unusable
        };
        let made = DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir);
        made.map_err(|err| unusable(&mut state, &err))?;
        for file in self.files().map_err(|err| unusable(&mut state, &err))? {
            let same = file != name
                && !state.mine.contains(&file)
                && read_name(&file).is_some_and(|(of, on)| on == *target && may_be_of(of, home));
            if same && self.try_file(&mut state, &file).is_err() {
                return Err(NotTaken::Busy);
            }
        }
        let file = self
            .open(&name, OFlags::RDWR | OFlags::CREATE)
            .map_err(|err| unusable(&mut state, &err))?;
        match file.try_lock() {
            Ok(()) => {
                state.said.remove(&name);
                state.mine.insert(name.clone());
                Ok(Held {
                    file,
                    name,
                    state: Arc::clone(&self.state),
                    at_work: AtomicBool::new(false),
                    _turn: turn,
                })
            }
            Err(fs::TryLockError::WouldBlock) => {
                say_taken(&mut state, &name, noted(&file));
                Err(NotTaken::Busy)
            }
            Err(fs::TryLockError::Error(err)) => Err(unusable(&mut state, &err)),
        }
    }

    /// What processes this run does not wait for still work on in the folder `home`. A lock this run
    /// holds is left out: nothing is listed while one of its effects runs (`mayfly_data`'s `gate`). One
    /// that cannot be tried is named without a process: it may be taken (pinned by
    /// `tests::should_name_what_a_lock_is_of_when_it_cannot_be_tried`).
    ///
    /// # Errors
    /// The folder does not read, so nobody knows what is worked on.
    pub fn left(&self, home: Option<&str>) -> io::Result<Vec<OpenEffect>> {
        let mut files = self.files().inspect_err(|err| {
            say_unusable(&mut guard(&self.state), "", err);
        })?;
        files.sort();
        let mut left: Vec<OpenEffect> = Vec::new();
        for file in files {
            let named = read_name(&file).filter(|(of, _)| may_be_of(*of, home));
            let Some((_, on)) = named else {
                continue;
            };
            let mut state = guard(&self.state);
            if state.mine.contains(&file) || left.iter().any(|effect| effect.on == on) {
                continue;
            }
            if let Err(by) = self.try_file(&mut state, &file) {
                left.push(OpenEffect { on, by });
            }
        }
        Ok(left)
    }
}

/// Said once until the lock is free again, though it is tried at each listing.
fn say_taken(state: &mut State, file: &str, pid: Option<u32>) {
    if state.said.insert(file.to_owned()) {
        tracing::warn!(file, pid, "tart_process_left");
    }
}

fn say_unusable(state: &mut State, file: &str, err: &io::Error) {
    if state.said.insert(file.to_owned()) {
        tracing::warn!(file, error = ?err.kind(), "image_lock_unusable");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: Option<&str> = Some("0123456789abcdef0123456789abcdef");
    const OTHER: Option<&str> = Some("fedcba9876543210fedcba9876543210");

    fn base() -> OpenTarget {
        OpenTarget::Base(BaseName::new("mfb-0123456789ab-r2-330-0").expect("a name"))
    }

    fn image() -> OpenTarget {
        OpenTarget::Image(
            ImageDigest::new(&format!("sha256:{}", "a".repeat(64))).expect("a digest"),
        )
    }

    /// Two runs, so two sets of locks over one folder.
    fn runs(dir: &tempfile::TempDir) -> [Locks; 2] {
        [(); 2].map(|()| Locks::in_dir(dir.path().join("locks")))
    }

    #[test]
    fn should_read_a_lock_files_name_back_when_it_names_an_image_or_a_base() {
        // given
        let named = [HOME, None].map(|home| [base(), image()].map(|on| (home, on)));

        // when: each is made and read back
        // then: it is the same, and no other file's name reads as one
        for (home, on) in named.into_iter().flatten() {
            assert_eq!(read_name(&file_name(home, &on)), Some((home, on)));
        }
        for other in ["bases.json", "base-.lock", "x.base-mfb-a.lock"] {
            assert_eq!(read_name(other), None, "{other}");
        }
    }

    #[tokio::test]
    async fn should_find_a_lock_taken_when_another_run_has_it() {
        // given
        let dir = tempfile::tempdir().expect("a folder");
        let [earlier, later] = runs(&dir);
        assert_eq!(later.left(HOME).expect("read"), []);
        let held = earlier.take(HOME, &base()).await.expect("taken");
        held.note(Some(4242));

        // when
        let taken = later.take(HOME, &base()).await;
        let tried = later.try_take(HOME, &base());
        let other = later.take(HOME, &image()).await;

        // then
        assert_eq!(taken.err(), Some(NotTaken::Busy));
        assert_eq!(tried.err(), Some(NotTaken::Busy));
        assert!(other.is_ok(), "{other:?}");
        let by = OpenBy::Process { pid: Some(4242) };
        assert_eq!(
            later.left(HOME).expect("read"),
            [OpenEffect { on: base(), by }]
        );
        drop(other);
        assert_eq!(earlier.left(HOME).expect("read"), [], "its own");
        drop(held);
        assert_eq!(later.left(HOME).expect("read"), []);
        assert!(later.take(HOME, &base()).await.is_ok());
    }

    #[tokio::test]
    async fn should_leave_a_lock_behind_when_the_folder_is_another() {
        // given: a process of an earlier run in one folder
        let dir = tempfile::tempdir().expect("a folder");
        let [earlier, later] = runs(&dir);
        let _held = earlier.take(HOME, &base()).await.expect("taken");

        // when
        let there = later.left(HOME).expect("read").len();
        let elsewhere = later.left(OTHER).expect("read").len();
        let unknown = later.left(None).expect("read").len();
        let taken = later.take(OTHER, &base()).await;

        // then: one that cannot tell its folder takes it for its own
        assert_eq!((there, elsewhere, unknown), (1, 0, 1));
        assert!(taken.is_ok(), "{taken:?}");
        drop(taken);
        let blind = later.take(None, &base()).await;
        assert_eq!(blind.err(), Some(NotTaken::Busy));
    }

    #[tokio::test]
    async fn should_find_a_lock_taken_when_it_names_no_folder() {
        // given: a run that could not tell its folder left a process
        let dir = tempfile::tempdir().expect("a folder");
        let [earlier, later] = runs(&dir);
        let held = earlier.take(None, &base()).await.expect("taken");

        // when
        let taken = later.take(HOME, &base()).await;
        let left = later.left(HOME).expect("read").len();

        // then
        assert_eq!(taken.err(), Some(NotTaken::Busy));
        assert_eq!(left, 1);
        drop(held);
        assert!(later.take(HOME, &base()).await.is_ok());
    }

    #[tokio::test]
    async fn should_name_what_a_lock_is_of_when_it_cannot_be_tried() {
        // given: a link where a lock file should be
        let dir = tempfile::tempdir().expect("a folder");
        let locks = Locks::in_dir(dir.path().to_path_buf());
        let file = dir.path().join(file_name(HOME, &base()));
        std::os::unix::fs::symlink("/dev/null", file).expect("link");

        // when
        let taken = locks.take(HOME, &base()).await;
        let other = locks.take(HOME, &image()).await;

        // then: that base may be worked on, and nothing else is held up
        assert_eq!(taken.err(), Some(NotTaken::Unusable));
        assert!(other.is_ok(), "{other:?}");
        let by = OpenBy::Process { pid: None };
        assert_eq!(
            locks.left(HOME).expect("read"),
            [OpenEffect { on: base(), by }]
        );
    }

    #[test]
    fn should_not_say_that_nothing_is_open_when_the_folder_does_not_read() {
        // given
        let dir = tempfile::tempdir().expect("a folder");
        let file = dir.path().join("locks");
        std::fs::write(&file, "no folder").expect("write");

        // when
        let left = Locks::in_dir(file).left(HOME);

        // then
        assert!(left.is_err(), "{left:?}");
    }
}
