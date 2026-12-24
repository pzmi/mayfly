//! The launcher's state: files in one private directory on the guest's disk, so they outlive the
//! exec, the daemon and a restart of the guest, and end with the clone. A fresh clone of a base
//! holds none of them.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::guest::Guest;
use crate::{Failure, exit};

/// Exists once a runner may have been started, for ever: the at-most-once guard.
pub const LAUNCHED: &str = "launched";

/// The runner's exit code, once it ended. Its presence alone also means that a runner was started.
pub const EXIT: &str = "exit";

/// Where the exit code is written before it becomes [`EXIT`]; reserved before the runner starts.
pub const RESERVED: &str = "exit.part";

/// The log is cut to its last [`LOG_KEPT`] bytes when it is over this and the exit code found no
/// room.
const LOG_CUT_OVER: u64 = 1024 * 1024;

/// What [`State::shorten_log`] leaves of the log.
const LOG_KEPT: i64 = 64 * 1024;

/// What the runner wrote to its stdout and stderr.
pub const LOG: &str = "runner.log";

/// Held by a launch from before its answer until the supervisor reported.
pub const LAUNCH_LOCK: &str = "launch.lock";

/// Held by the supervisor as long as it lives.
pub const SUPERVISOR_LOCK: &str = "supervisor.lock";

/// How often a held lock is tried again.
const RETRY: Duration = Duration::from_millis(20);

/// What became of the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// None was launched in this guest.
    None,
    /// One was launched and nobody saw it end.
    Running {
        /// Whether its supervisor lives; without it no exit code will be recorded.
        supervised: bool,
    },
    /// It ended.
    Exited {
        /// Its exit code; 128 plus the signal for one a signal ended, 127 for one that could not
        /// be started.
        code: i32,
    },
}

/// The state directory, checked.
#[derive(Debug)]
pub struct State {
    dir: PathBuf,
}

impl State {
    /// Opens the guest's state directory, which `setup` made. Pinned by
    /// `tests/contract/launch.rs::should_start_nothing_when_the_state_directory_is_not_private`.
    ///
    /// # Errors
    /// [`exit::INTERNAL`] when it is missing, is no directory, or another user owns it or may
    /// enter it: its files decide whether a runner may start.
    pub fn open(guest: &Guest) -> Result<Self, Failure> {
        let dir = guest.state();
        let meta = fs::symlink_metadata(&dir)
            .map_err(|e| Failure::io("the state directory (made by `launcher setup`)", &e))?;
        let ours = meta.uid() == rustix::process::geteuid().as_raw();
        if !meta.is_dir() || !ours || meta.mode() & 0o077 != 0 {
            return Err(Failure::new(
                exit::INTERNAL,
                format!(
                    "{} must be a directory of this user's with mode 0700",
                    dir.display()
                ),
            ));
        }
        Ok(Self { dir })
    }

    /// The path of the state file `name`.
    #[must_use]
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Whether a runner may have been started here: [`LAUNCHED`] says so, and so does an [`EXIT`]
    /// whose marker someone removed. Pinned by
    /// `tests/contract/launch.rs::should_count_a_guest_as_used_when_only_an_exit_is_left`.
    ///
    /// # Errors
    /// Any error but the file's absence: not knowing is never taken for "no".
    pub fn launched(&self) -> io::Result<bool> {
        used(&self.dir)
    }

    /// Creates [`LAUNCHED`], and returns only once it is on the disk; `false` when it was there. Of
    /// any number of callers at most one gets `true`, pinned by
    /// `tests/contract/launch.rs::should_start_one_runner_when_many_supervisors_race`. That it is on
    /// the disk by then no test can see: that takes a guest that loses its power.
    ///
    /// # Errors
    /// Any I/O error.
    pub fn claim(&self) -> io::Result<bool> {
        match private().create_new(true).open(self.path(LAUNCHED)) {
            Ok(file) => {
                file.sync_all()?;
                self.sync()?;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Takes the room the exit code needs, so a runner that fills the disk does not lose it.
    ///
    /// # Errors
    /// Any I/O error: a guest without that room starts no runner.
    pub fn reserve_exit(&self) -> io::Result<()> {
        self.write_reserved(i32::MIN)?;
        self.sync()
    }

    /// Records the runner's exit code, whole or not at all, in the room [`State::reserve_exit`] took.
    /// Pinned by `tests::should_record_in_the_reserved_file_when_the_runner_ended`. A directory in the
    /// place of either file, which only the job can have made, is removed first. Pinned by
    /// `tests/contract/launch.rs::should_record_the_exit_when_the_job_left_directories_in_its_place`.
    ///
    /// # Errors
    /// Any I/O error. It can be called again.
    pub fn record_exit(&self, code: i32) -> io::Result<()> {
        for name in [RESERVED, EXIT] {
            if fs::symlink_metadata(self.path(name)).is_ok_and(|meta| meta.is_dir()) {
                fs::remove_dir_all(self.path(name))?;
            }
        }
        self.write_reserved(code)?;
        fs::rename(self.path(RESERVED), self.path(EXIT))?;
        self.sync()
    }

    /// Writes `code` over what [`RESERVED`] holds: always the same number of bytes.
    fn write_reserved(&self, code: i32) -> io::Result<()> {
        let mut file = private()
            .create(true)
            .truncate(false)
            .open(self.path(RESERVED))?;
        writeln!(file, "{code:<11}")?;
        file.sync_all()
    }

    /// Whether the directory itself is no longer there, or something else is in its place or in that
    /// of a directory above it.
    #[must_use]
    pub fn gone(&self) -> bool {
        fs::symlink_metadata(&self.dir).map_or_else(
            |e| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
            |meta| !meta.is_dir(),
        )
    }

    /// Gives up all but the end of a long log, for the room. Pinned by
    /// `tests::should_keep_the_end_of_a_long_log_when_it_is_shortened`.
    ///
    /// # Errors
    /// Any I/O error.
    pub fn shorten_log(&self) -> io::Result<()> {
        let mut log = OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.path(LOG))?;
        if log.metadata()?.len() <= LOG_CUT_OVER {
            return Ok(());
        }
        let mut end = Vec::new();
        log.seek(SeekFrom::End(-LOG_KEPT))?;
        log.read_to_end(&mut end)?;
        log.set_len(0)?;
        log.write_all(b"launcher: the log was cut here, its disk was full\n")?;
        log.write_all(&end)
    }

    fn sync(&self) -> io::Result<()> {
        File::open(&self.dir)?.sync_all()
    }

    /// Opens the runner's log for appending.
    ///
    /// # Errors
    /// Any I/O error.
    pub fn log(&self) -> io::Result<File> {
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(self.path(LOG))
    }

    /// Takes the lock `name`, waiting for at most `wait`; `None` when another process still holds
    /// it. The kernel gives it back when the returned file is closed, however the holder ends, and
    /// no child inherits it. Pinned by
    /// `tests/contract/launch.rs::should_say_the_supervisor_is_gone_when_it_was_killed`.
    ///
    /// # Errors
    /// Any I/O error.
    pub fn lock(&self, name: &str, wait: Duration) -> io::Result<Option<File>> {
        let file = private()
            .create(true)
            .truncate(false)
            .open(self.path(name))?;
        let until = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(TryLockError::Error(e)) => return Err(e),
                Err(TryLockError::WouldBlock) if Instant::now() >= until => return Ok(None),
                Err(TryLockError::WouldBlock) => thread::sleep(RETRY),
            }
        }
    }
}

/// Whether the state directory `dir` is that of a guest whose runner was launched.
fn used(dir: &Path) -> io::Result<bool> {
    Ok(exists(&dir.join(LAUNCHED))? || exists(&dir.join(EXIT))?)
}

fn private() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).mode(0o600);
    options
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The recorded exit code. A directory in its place records none.
fn exit_code(dir: &Path) -> io::Result<Option<i32>> {
    match fs::read_to_string(dir.join(EXIT)) {
        Ok(text) => text
            .trim()
            .parse()
            .map(Some)
            .map_err(|_| io::Error::other("the recorded exit code is no number")),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::IsADirectory) => Ok(None),
        Err(e) => Err(e),
    }
}

/// What became of the guest's runner, read from its files alone; it changes nothing. Pinned by
/// `tests/contract/questions.rs::should_answer_each_status_when_a_runner_starts_and_ends`.
///
/// # Errors
/// Any I/O error but the files' absence.
pub fn status(guest: &Guest) -> io::Result<Status> {
    let dir = guest.state();
    if !used(&dir)? {
        return Ok(Status::None);
    }
    if let Some(code) = exit_code(&dir)? {
        return Ok(Status::Exited { code });
    }
    // the supervisor took its lock before it wrote the marker, so a free lock means it ended
    if !free(&dir.join(SUPERVISOR_LOCK))? {
        return Ok(Status::Running { supervised: true });
    }
    // it may have recorded the exit since we looked
    Ok(
        exit_code(&dir)?.map_or(Status::Running { supervised: false }, |code| {
            Status::Exited { code }
        }),
    )
}

/// Whether nobody holds the lock at `path`.
fn free(path: &Path) -> io::Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(dir: &tempfile::TempDir) -> State {
        State {
            dir: dir.path().to_owned(),
        }
    }

    #[test]
    fn should_record_in_the_reserved_file_when_the_runner_ended() {
        // given
        let dir = tempfile::tempdir().expect("a directory");
        let state = state(&dir);
        state.reserve_exit().expect("reserved");
        let room = fs::metadata(state.path(RESERVED)).expect("the reserved file");

        // when
        state.record_exit(-3).expect("recorded");

        // then: the same file, not one byte longer or shorter
        let exit = fs::metadata(state.path(EXIT)).expect("the exit");
        assert_eq!((exit.ino(), exit.len()), (room.ino(), room.len()));
        assert_eq!(exit_code(&state.dir).ok(), Some(Some(-3)));
        assert!(!state.path(RESERVED).exists());
    }

    #[test]
    fn should_know_no_exit_when_a_directory_is_in_its_place() {
        // given
        let dir = tempfile::tempdir().expect("a directory");
        fs::create_dir(dir.path().join(EXIT)).expect("made");

        // when
        let code = exit_code(dir.path()).ok();

        // then
        assert_eq!(code, Some(None));
    }

    #[test]
    fn should_keep_the_end_of_a_long_log_when_it_is_shortened() {
        // given: a long log and a short one
        let dirs = [(); 2].map(|()| tempfile::tempdir().expect("a directory"));
        let states = dirs.each_ref().map(state);
        let texts = [
            "0123456789abcde\n".repeat(1 << 17) + "the end\n",
            "short\n".to_owned(),
        ];
        for (state, text) in states.iter().zip(&texts) {
            fs::write(state.path(LOG), text).expect("a log");
        }

        // when
        for state in &states {
            state.shorten_log().expect("shortened");
        }

        // then
        let [long, short] =
            states.map(|state| fs::read_to_string(state.path(LOG)).expect("the log"));
        assert!(long.starts_with("launcher: the log was cut here"));
        assert!(
            long.ends_with("the end\n") && long.len() < 70_000,
            "{}",
            long.len()
        );
        assert_eq!(short, texts[1]);
    }
}
