//! How far the free space of the run's volume goes down, looked at once a second while a part
//! runs: a pull needs more than it leaves behind, so its end alone would not show it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// The bytes this user may still write on the volume of `path`; 0 when it cannot be asked.
pub fn free(path: &Path) -> u64 {
    rustix::fs::statvfs(path).map_or(0, |v| v.f_bavail.saturating_mul(v.f_frsize))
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
    /// Starts to watch the volume of `path`.
    pub fn start(path: &Path) -> Self {
        let before = free(path);
        let lowest = Arc::new(AtomicU64::new(before));
        let stop = Arc::new(AtomicBool::new(false));
        let (at, low, end) = (path.to_path_buf(), Arc::clone(&lowest), Arc::clone(&stop));
        let thread = thread::spawn(move || {
            while !end.load(Ordering::SeqCst) {
                low.fetch_min(free(&at), Ordering::SeqCst);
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
        let now = free(&self.path);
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
        let watch = Watch::start(folder.path());

        // when: far less was free for a moment
        watch.lowest.store(watch.before / 2, Ordering::SeqCst);

        // then
        assert!(watch.peak() >= watch.before / 2);
        assert!(watch.before > 0);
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
