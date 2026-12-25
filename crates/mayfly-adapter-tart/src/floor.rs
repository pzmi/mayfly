//! The external epoch floor (ADR 0026, plan §3.1): the one durable fact the data plane writes
//! about sessions, kept in mayfly's own `TART_HOME` beside the VMs it fences, so a journal
//! restored from an older backup cannot mint an epoch a VM's last session already saw (I17).
//!
//! **Fail closed.** A floor file that exists but does not read is refused ([`FloorUnreadable`]):
//! a daemon that guessed 0 would accept a welcome below the epoch it last acted under. A missing
//! file is "no session yet" only on a host with nothing of mayfly's on it; [`FloorFile::stored`]
//! tells the two apart, and composition refuses to start on a missing floor beside mayfly's VMs
//! or bases (ADR 0026: a lost floor plus a restored journal is the case the floor exists for). The file is written whole (temporary file,
//! fsync, rename, directory fsync), so a reader sees the old floor or the new one, never a torn
//! one.
//!
//! **Never lowered.** [`FloorFile::raise`] to an epoch below the stored one is refused: the
//! session is not entered (the domain only raises to a welcome above the floor it read at start,
//! so this guards against a second writer, never a normal path). Pinned by
//! `tests::should_refuse_the_floor_when_its_file_is_corrupt` and
//! `tests::should_refuse_to_lower_the_floor_when_a_lower_epoch_is_raised`.
//!
//! **Never made twice.** A process that has read or written the file never creates it again: a
//! missing one is the sign of a `TART_HOME` that is no longer there, such as a disk unmounted
//! mid-run leaving an empty mount point, and a data plane in its own process enters a new session
//! each time the control plane comes back. [`FloorFile::raise`] then fails, so the session is not
//! entered, and succeeds again once the file reads. The epoch it saw stays the floor: a file that
//! returns with a lower one is raised above it or left alone. Across a restart, composition's
//! refusal to start without the file does the same. A data plane in its own process asks
//! [`FloorFile::check`] before it asks for a session, so none is minted while the file is away,
//! and takes a higher floor from a file that returns with one. The file is read and replaced through one
//! handle on the directory, so an unmount between the two cannot redirect the write to what lies
//! under the mount point: it fails, or lands on the disk the handle holds. Pinned by
//! `tests::should_not_make_the_floor_again_when_its_file_went_away` and
//! `tests::should_keep_the_seen_floor_when_the_file_returns_with_a_lower_one`.

use std::fs::File;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::sync::atomic::{AtomicBool, Ordering};

use mayfly_data::{FloorFailed, FloorStore};
use mayfly_domain::Epoch;
use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::process::blocking::blocking;

/// The file's name under `TART_HOME`.
pub const FLOOR_FILE_NAME: &str = "mayfly-epoch-floor.json";

/// The name of the mark under the state directory's `images/`: the same format as the home's.
const MARK_FILE_NAME: &str = "epoch-floor.json";

/// The file's format version.
const VERSION: u32 = 1;

/// The most bytes a floor file may have; more is unreadable.
const LIMIT: u64 = 4096;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    v: u32,
    epoch: u64,
}

/// The floor file exists but could not be read as one: the data plane must not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloorUnreadable {
    /// The file.
    pub path: PathBuf,
    /// Whether the system could not read it, which may pass, rather than its content being no
    /// floor.
    pub unread: bool,
}

impl std::fmt::Display for FloorUnreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the epoch floor {} exists but does not read as one; restore it or remove it only \
             after checking no VM of a later session exists",
            self.path.display()
        )
    }
}

impl std::error::Error for FloorUnreadable {}

/// The epoch floor kept at `<TART_HOME>/mayfly-epoch-floor.json`.
#[derive(Debug)]
pub struct FloorFile {
    path: PathBuf,
    write: Mutex<()>,
    /// The highest floor this process has read or written in the file.
    seen: std::sync::Mutex<Option<Epoch>>,
    /// Whether the last [`FloorFile::check`] failed, and whether the last raise did: each is
    /// warned of once, when it starts, not at every retry.
    unread: AtomicBool,
    unwritten: AtomicBool,
}

/// The floor in `file`; [`ErrorKind::InvalidData`] when it holds none.
fn parse(file: File) -> io::Result<Epoch> {
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes)?;
    let invalid = || io::Error::from(ErrorKind::InvalidData);
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > LIMIT {
        return Err(invalid());
    }
    match serde_json::from_slice::<Stored>(&bytes) {
        Ok(stored) if stored.v == VERSION => Ok(Epoch::new(stored.epoch)),
        Ok(_) | Err(_) => Err(invalid()),
    }
}

/// The floor in the file at `path`, following no link: what a raise would refuse to read is
/// not a floor to start from either. Pinned by
/// `tests::should_refuse_the_floor_when_its_file_is_a_link`.
fn stored_at(path: &Path) -> Result<Option<Epoch>, FloorUnreadable> {
    let refused = |unread| FloorUnreadable {
        path: path.to_path_buf(),
        unread,
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(refused(true)),
    };
    parse(file)
        .map(Some)
        .map_err(|err| refused(err.kind() != ErrorKind::InvalidData))
}

fn read_at(path: &Path) -> Result<Epoch, FloorUnreadable> {
    stored_at(path).map(|stored| stored.unwrap_or(Epoch::new(0)))
}

/// Makes `epoch` the floor in the file at `path`, of which this process has seen `seen`.
fn raise_at(path: &Path, epoch: Epoch, seen: Option<Epoch>) -> io::Result<()> {
    let unnamed = || io::Error::new(ErrorKind::InvalidInput, "not a file in a directory");
    let dir = path.parent().ok_or_else(unnamed)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(unnamed)?;
    // everything below goes through this handle: what it holds is what is read and written
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let home = File::from(rustix::fs::open(dir, flags, Mode::empty())?);
    let read = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let stored = match rustix::fs::openat(&home, name, read, Mode::empty()) {
        Ok(file) => Some(parse(File::from(file))?),
        Err(rustix::io::Errno::NOENT) if seen.is_none() => None,
        Err(err) => return Err(err.into()),
    };
    if stored.max(seen).is_some_and(|floor| floor > epoch) {
        return Err(io::Error::from(ErrorKind::InvalidInput));
    }
    if stored.unwrap_or(Epoch::new(0)) == epoch {
        return Ok(());
    }
    let text = serde_json::to_vec(&Stored {
        v: VERSION,
        epoch: epoch.get(),
    })?;
    let tmp = format!("{name}.tmp-{}", std::process::id());
    let write =
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mode = Mode::RUSR | Mode::WUSR;
    let written = (|| {
        let mut file = File::from(rustix::fs::openat(&home, &tmp, write, mode)?);
        file.write_all(&text)?;
        file.sync_all()?;
        rustix::fs::renameat(&home, &tmp, &home, name)?;
        // `sync_all`, never a plain fsync: on macOS only it reaches the platter (F_FULLFSYNC),
        // and a rename lost to a power cut would bring the old floor back after directives ran
        // at the new one. No Linux test can tell them apart; the workspace's clippy.toml
        // refuses the plain call.
        home.sync_all()
    })();
    if written.is_err() {
        let _gone = rustix::fs::unlinkat(&home, &tmp, rustix::fs::AtFlags::empty());
    }
    written
}

impl FloorFile {
    /// The floor of the Tart home `tart_home`.
    #[must_use]
    pub fn in_home(tart_home: &Path) -> Self {
        Self {
            path: tart_home.join(FLOOR_FILE_NAME),
            write: Mutex::new(()),
            seen: std::sync::Mutex::new(None),
            unread: AtomicBool::new(false),
            unwritten: AtomicBool::new(false),
        }
    }

    /// The mark of the journal in `state_dir`: the highest floor any of its runs has entered,
    /// whatever its Tart folder or kind, kept beside the base records. A start takes it where
    /// it is higher than the home's file, so a number is not minted again after the journal is
    /// restored and the folder left (ADR 0095's proposed amendment; `formal/recovery.qnt`'s
    /// `mark`).
    #[must_use]
    pub fn in_state(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("images").join(MARK_FILE_NAME),
            ..Self::in_home(state_dir)
        }
    }

    /// The file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored floor, `None` when the file is missing. Pinned by
    /// `tests::should_read_no_floor_when_the_file_is_missing`.
    ///
    /// # Errors
    /// [`FloorUnreadable`] when the file exists but is not a floor.
    pub fn stored(&self) -> Result<Option<Epoch>, FloorUnreadable> {
        let stored = stored_at(&self.path)?;
        if let Some(epoch) = stored {
            self.saw(epoch);
        }
        Ok(stored)
    }

    /// The floor as it reads now, asked before a session is, so that a data plane whose disk is
    /// away asks for none. Warns once when it starts to fail and says once when it reads again.
    /// Pinned by `tests::should_fail_the_check_when_the_file_it_saw_is_away`.
    ///
    /// # Errors
    /// [`FloorFailed`] when the file does not read, or is missing after this process saw it.
    pub async fn check(&self) -> Result<Option<Epoch>, FloorFailed> {
        let path = self.path.clone();
        let stored = match blocking(move || stored_at(&path)).await {
            Ok(Some(epoch)) => {
                self.saw(epoch);
                Ok(Some(epoch))
            }
            Ok(None) if self.seen().is_some() => Err("missing"),
            Ok(None) => Ok(None),
            Err(_) => Err("unreadable"),
        };
        match stored {
            Ok(stored) => {
                if self.unread.swap(false, Ordering::Relaxed) {
                    tracing::info!(path = %self.path.display(), "epoch_floor_read_again");
                }
                Ok(stored)
            }
            Err(reason) => {
                if !self.unread.swap(true, Ordering::Relaxed) {
                    tracing::warn!(path = %self.path.display(), reason, "epoch_floor_unusable");
                }
                Err(FloorFailed)
            }
        }
    }

    fn seen(&self) -> Option<Epoch> {
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn saw(&self, epoch: Epoch) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        *seen = (*seen).max(Some(epoch));
    }

    /// The stored floor; `Epoch(0)` when no session was ever entered here. Pinned by
    /// `tests::should_refuse_the_floor_when_its_file_is_corrupt`.
    ///
    /// # Errors
    /// [`FloorUnreadable`] when the file exists but is not a floor.
    pub fn read(&self) -> Result<Epoch, FloorUnreadable> {
        read_at(&self.path)
    }
}

impl FloorStore for FloorFile {
    async fn raise(&self, epoch: Epoch) -> Result<(), FloorFailed> {
        let path = self.path.clone();
        let _one_writer = self.write.lock().await;
        let seen = self.seen();
        match blocking(move || raise_at(&path, epoch, seen)).await {
            Ok(()) => {
                // epoch 0 writes no file, so none is seen
                if epoch > Epoch::new(0) {
                    self.saw(epoch);
                }
                if self.unwritten.swap(false, Ordering::Relaxed) {
                    tracing::info!(path = %self.path.display(), "epoch_floor_raised_again");
                }
                Ok(())
            }
            Err(err) => {
                if !self.unwritten.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        path = %self.path.display(),
                        error = ?err,
                        "epoch_floor_not_raised"
                    );
                }
                Err(FloorFailed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn should_read_no_floor_when_the_file_is_missing() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let floor = FloorFile::in_home(dir.path());

        // when
        let read = floor.read();

        // then
        assert_eq!(read, Ok(Epoch::new(0)));
        assert_eq!(floor.stored(), Ok(None));
    }

    #[test]
    fn should_keep_the_raised_floor_when_the_file_is_read_again() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let floor = FloorFile::in_home(dir.path());

        // when
        let raised = runtime().block_on(floor.raise(Epoch::new(7)));

        // then
        assert_eq!(raised, Ok(()));
        assert_eq!(FloorFile::in_home(dir.path()).read(), Ok(Epoch::new(7)));
    }

    #[test]
    fn should_refuse_to_lower_the_floor_when_a_lower_epoch_is_raised() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let floor = FloorFile::in_home(dir.path());
        let rt = runtime();
        assert_eq!(rt.block_on(floor.raise(Epoch::new(7))), Ok(()));

        // when
        let lowered = rt.block_on(floor.raise(Epoch::new(3)));
        let again = rt.block_on(floor.raise(Epoch::new(7)));

        // then
        assert_eq!(lowered, Err(FloorFailed));
        assert_eq!(again, Ok(()));
        assert_eq!(floor.read(), Ok(Epoch::new(7)));
    }

    #[test]
    fn should_refuse_the_floor_when_its_file_is_corrupt() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let floor = FloorFile::in_home(dir.path());
        std::fs::write(floor.path(), b"{\"v\":1,\"epo").unwrap_or_else(|e| panic!("{e}"));

        // when
        let read = floor.read();
        let raised = runtime().block_on(floor.raise(Epoch::new(2)));

        // then
        assert_eq!(
            read,
            Err(FloorUnreadable {
                path: floor.path().to_path_buf(),
                unread: false
            })
        );
        assert_eq!(raised, Err(FloorFailed));
    }

    #[test]
    fn should_fail_the_check_when_the_file_it_saw_is_away() {
        // given: a floor raised, then the file gone
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let floor = FloorFile::in_home(dir.path());
        let rt = runtime();
        let first = rt.block_on(floor.check());
        assert_eq!(rt.block_on(floor.raise(Epoch::new(7))), Ok(()));
        std::fs::remove_file(floor.path()).unwrap_or_else(|e| panic!("{e}"));

        // when: checked while it is away, then once a file with a higher floor is there
        let gone = rt.block_on(floor.check());
        std::fs::write(floor.path(), r#"{"v":1,"epoch":9}"#).unwrap_or_else(|e| panic!("{e}"));
        let back = rt.block_on(floor.check());

        // then: a host that never had one may ask; this one waits
        assert_eq!(first, Ok(None));
        assert_eq!(gone, Err(FloorFailed));
        assert_eq!(back, Ok(Some(Epoch::new(9))));
    }

    #[test]
    fn should_refuse_the_floor_when_its_file_is_a_link() {
        // given: a floor file that is a link to a good one
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let floor = FloorFile::in_home(dir.path());
        let elsewhere = dir.path().join("elsewhere");
        std::fs::write(&elsewhere, r#"{"v":1,"epoch":3}"#).unwrap_or_else(|e| panic!("{e}"));
        std::os::unix::fs::symlink(&elsewhere, floor.path()).unwrap_or_else(|e| panic!("{e}"));

        // when
        let stored = floor.stored();
        let raised = runtime().block_on(floor.raise(Epoch::new(4)));

        // then: neither follows it
        assert_eq!(stored.map_err(|e| e.unread), Err(true));
        assert_eq!(raised, Err(FloorFailed));
    }

    #[test]
    fn should_not_make_the_floor_again_when_its_file_went_away() {
        // given: a floor raised, then the file gone, as under an unmounted disk
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let floor = FloorFile::in_home(dir.path());
        let rt = runtime();
        assert_eq!(rt.block_on(floor.raise(Epoch::new(7))), Ok(()));
        let aside = dir.path().join("aside");
        std::fs::rename(floor.path(), &aside).unwrap_or_else(|e| panic!("{e}"));

        // when: a new session, then the file back and another
        let gone = rt.block_on(floor.raise(Epoch::new(8)));
        let made = floor.path().exists();
        std::fs::rename(&aside, floor.path()).unwrap_or_else(|e| panic!("{e}"));
        let back = rt.block_on(floor.raise(Epoch::new(9)));

        // then
        assert_eq!((gone, made), (Err(FloorFailed), false));
        assert_eq!(back, Ok(()));
        assert_eq!(floor.read(), Ok(Epoch::new(9)));
    }

    #[test]
    fn should_not_make_the_floor_again_when_the_file_it_read_at_start_went_away() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let rt = runtime();
        assert_eq!(
            rt.block_on(FloorFile::in_home(dir.path()).raise(Epoch::new(4))),
            Ok(())
        );
        let floor = FloorFile::in_home(dir.path());
        assert_eq!(floor.stored(), Ok(Some(Epoch::new(4))));
        std::fs::remove_file(floor.path()).unwrap_or_else(|e| panic!("{e}"));

        // when
        let raised = rt.block_on(floor.raise(Epoch::new(5)));

        // then
        assert_eq!(raised, Err(FloorFailed));
        assert_eq!(floor.stored(), Ok(None));
    }

    #[test]
    fn should_keep_the_seen_floor_when_the_file_returns_with_a_lower_one() {
        // given: a floor of 7 seen, the file then holding 3, as another disk's would
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let floor = FloorFile::in_home(dir.path());
        let rt = runtime();
        assert_eq!(rt.block_on(floor.raise(Epoch::new(7))), Ok(()));
        std::fs::write(floor.path(), b"{\"v\":1,\"epoch\":3}").unwrap_or_else(|e| panic!("{e}"));

        // when
        let between = rt.block_on(floor.raise(Epoch::new(5)));
        let kept = floor.read();
        let above = rt.block_on(floor.raise(Epoch::new(8)));

        // then
        assert_eq!((between, kept), (Err(FloorFailed), Ok(Epoch::new(3))));
        assert_eq!(above, Ok(()));
        assert_eq!(floor.read(), Ok(Epoch::new(8)));
    }
}
