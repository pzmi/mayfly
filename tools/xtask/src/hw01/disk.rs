//! How far the free space of the run's volume goes down, looked at once a second while a part
//! runs: a pull needs more than it leaves behind, so its end alone would not show it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::parts::gigabytes;

/// The bytes this user may still write on the volume of `path`; `None` when it cannot be asked.
pub fn free(path: &Path) -> Option<u64> {
    let volume = rustix::fs::statvfs(path).ok()?;
    Some(volume.f_bavail.saturating_mul(volume.f_frsize))
}

/// The disk blocks `folder` holds, each file once however many names it has.
pub fn held(folder: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    let mut seen = std::collections::BTreeSet::new();
    let mut open = vec![folder.to_path_buf()];
    let mut bytes = 0u64;
    while let Some(folder) = open.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let Ok(meta) = entry.path().symlink_metadata() else {
                continue;
            };
            if meta.is_dir() {
                open.push(entry.path());
            } else if seen.insert((meta.dev(), meta.ino())) {
                bytes = bytes.saturating_add(meta.blocks().saturating_mul(512));
            }
        }
    }
    bytes
}

/// What must stay free on the Mac's disk while a part runs: a full disk hits
/// every program, not only this one. [`Watch`] looks each second, and a large step looks first
/// (`Session::room`).
#[derive(Debug, Clone)]
pub struct Floor {
    /// The bytes that stay free.
    pub bytes: Arc<AtomicU64>,
    /// Why the run was ended, once it was.
    pub why: Arc<OnceLock<String>>,
    /// The run's interruption, which ends what runs and begins the cleanup.
    pub interrupt: Arc<AtomicBool>,
}

/// What stays free: 10 GB.
pub const RESERVE: u64 = 10_000_000_000;

impl Floor {
    /// Ends the run when `free` bytes are less than the floor and `needs`, or cannot be read; whether
    /// it does. Pinned by `tests::should_say_what_is_free_and_needed_when_the_run_is_ended`.
    pub fn stops_at(&self, free: Option<u64>, needs: u64) -> bool {
        let floor = self.bytes.load(Ordering::SeqCst);
        let why = match free {
            Some(free) if free >= floor.saturating_add(needs) => return false,
            Some(free) => {
                let [free, needs, floor] = [free, needs, floor].map(gigabytes);
                let step = format!("; this step needs at least {needs}");
                let step = if needs == gigabytes(0) { "" } else { &step };
                format!(
                    "{free} of disk are free{step}, and {floor} have to stay free. Make room, then \
                     start this part again"
                )
            }
            None => "the free disk space could not be read".to_owned(),
        };
        let _the_first_stays = self.why.set(why);
        self.interrupt.store(true, Ordering::SeqCst);
        true
    }
}

/// Watches a volume until dropped, which ends its thread.
#[derive(Debug)]
pub struct Watch {
    path: PathBuf,
    before: u64,
    lowest: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Watch {
    /// Starts to watch the volume of `path`, and ends the run at `floor` if one is given. Pinned by
    /// `tests::should_end_the_run_when_the_disk_gets_full`.
    pub fn start(path: &Path, floor: Option<Floor>) -> Self {
        let before = free(path);
        let look =
            move |free: Option<u64>| floor.as_ref().is_some_and(|floor| floor.stops_at(free, 0));
        look(before);
        let before = before.unwrap_or(0);
        let lowest = Arc::new(AtomicU64::new(before));
        let stop = Arc::new(AtomicBool::new(false));
        let (at, low, end) = (path.to_path_buf(), Arc::clone(&lowest), Arc::clone(&stop));
        let thread = thread::spawn(move || {
            while !end.load(Ordering::SeqCst) {
                let free = free(&at);
                low.fetch_min(free.unwrap_or(u64::MAX), Ordering::SeqCst);
                look(free);
                thread::park_timeout(Duration::from_secs(1));
            }
        });
        Self {
            path: path.to_path_buf(),
            before,
            lowest,
            stop,
            thread: Some(thread),
        }
    }

    /// The most the free space went down since the start.
    pub fn peak(&self) -> u64 {
        let now = free(&self.path).unwrap_or(u64::MAX);
        let lowest = self.lowest.fetch_min(now, Ordering::SeqCst).min(now);
        self.before.saturating_sub(lowest)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _joined = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_keep_the_lowest_free_space_when_it_was_given_back() {
        // given
        let folder = tempfile::tempdir().expect("tempdir");
        let watch = Watch::start(folder.path(), None);

        // when: far less was free for a moment
        watch.lowest.store(watch.before / 2, Ordering::SeqCst);

        // then
        assert!(watch.peak() >= watch.before / 2);
        assert!(watch.before > 0);
    }

    #[test]
    fn should_end_the_run_when_the_disk_gets_full() {
        // given
        let folder = tempfile::tempdir().expect("tempdir");
        let floor = |bytes| Floor {
            bytes: Arc::new(AtomicU64::new(bytes)),
            why: Arc::default(),
            interrupt: Arc::default(),
        };
        let (enough, full) = (floor(0), floor(u64::MAX));

        // when
        let watches = [&enough, &full].map(|f| Watch::start(folder.path(), Some(f.clone())));
        drop(watches);

        // then
        let said = |floor: &Floor| {
            [
                floor.why.get().is_some(),
                floor.interrupt.load(Ordering::SeqCst),
            ]
        };
        assert_eq!((said(&enough), said(&full)), ([false; 2], [true; 2]));
    }

    #[test]
    fn should_say_what_is_free_and_needed_when_the_run_is_ended() {
        // given
        let ended = |free, needs| {
            let floor = Floor {
                bytes: Arc::new(AtomicU64::new(RESERVE)),
                why: Arc::default(),
                interrupt: Arc::default(),
            };
            (floor.stops_at(free, needs), floor.why.get().cloned())
        };

        // when
        let enough = ended(Some(13_000_000_000), 3_000_000_000);
        let step = ended(Some(12_000_000_000), 3_000_000_000);
        let full = ended(Some(9_000_000_000), 0);
        let unread = ended(None, 0);

        // then
        assert_eq!(enough, (false, None));
        let begins = |(stopped, why): (bool, Option<String>), text: &str| {
            stopped && why.is_some_and(|why| why.starts_with(text))
        };
        let needs = "12.0 GB of disk are free; this step needs at least 3.0 GB, and 10.0 GB have to stay free.";
        assert!(begins(step, needs));
        assert!(begins(
            full,
            "9.0 GB of disk are free, and 10.0 GB have to stay free."
        ));
        assert!(begins(unread, "the free disk space could not be read"));
    }

    #[test]
    fn should_count_a_file_once_when_it_has_two_names() {
        // given
        let folder = tempfile::tempdir().expect("tempdir");
        let below = folder.path().join("below");
        std::fs::create_dir(&below).expect("a folder");
        std::fs::write(below.join("a"), vec![7u8; 100_000]).expect("a file");
        let once = held(folder.path());

        // when
        std::fs::hard_link(below.join("a"), folder.path().join("b")).expect("a link");

        // then
        assert!(once >= 100_000);
        assert_eq!(held(folder.path()), once);
    }
}
