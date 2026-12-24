//! Where things are in the guest. Every path is joined under the root the launcher derives from
//! its own location, so a test runs the real binary in a temporary tree with no flag, no
//! environment variable and no second code path; in a real guest the root is `/`.

use std::path::{Path, PathBuf};

use crate::{Failure, exit};

/// The launcher's place under the guest's root (ADR 0082).
pub const LAUNCHER: &str = "usr/local/libexec/mayfly/launcher";

/// The directory in `usr/local/var` that holds everything the launcher and the runner write.
pub const HOME: &str = "mayfly";

/// The runner's directory in [`HOME`].
pub const RUNNER: &str = "runner";

/// The state directory in [`HOME`].
pub const STATE: &str = "state";

/// How many components [`LAUNCHER`] has.
const DEPTH: usize = 5;

/// The guest's file tree, as far as the launcher knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guest {
    root: PathBuf,
}

impl Guest {
    /// The guest whose launcher is at `launcher`; `None` when that is no launcher's place. Pinned
    /// by `tests::should_find_the_root_only_when_the_launcher_is_in_its_place`.
    #[must_use]
    pub fn of(launcher: &Path) -> Option<Self> {
        if !launcher.is_absolute() || !launcher.ends_with(LAUNCHER) {
            return None;
        }
        launcher.ancestors().nth(DEPTH).map(|root| Self {
            root: root.to_owned(),
        })
    }

    /// The guest this process runs in.
    ///
    /// # Errors
    /// [`exit::MISPLACED`] when the launcher does not run from its fixed path.
    pub fn of_this_process() -> Result<Self, Failure> {
        let own = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(|e| Failure::io("the launcher's own path", &e))?;
        Self::of(&own).ok_or_else(|| {
            Failure::new(
                exit::MISPLACED,
                format!("the launcher runs only as /{LAUNCHER}"),
            )
        })
    }

    /// The guest's root: `/`, or a test's tree.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `path`, given without its leading `/`, in this guest.
    #[must_use]
    pub fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    /// The launcher itself.
    #[must_use]
    pub fn launcher(&self) -> PathBuf {
        self.at(LAUNCHER)
    }

    /// The directory that holds the runner, the state and an install's work.
    #[must_use]
    pub fn home(&self) -> PathBuf {
        self.at("usr/local/var").join(HOME)
    }

    /// The runner's tree, holding `run.sh`.
    #[must_use]
    pub fn runner(&self) -> PathBuf {
        self.home().join(RUNNER)
    }

    /// The directory of the launcher's own state, private to the user it runs as.
    #[must_use]
    pub fn state(&self) -> PathBuf {
        self.home().join(STATE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_find_the_root_only_when_the_launcher_is_in_its_place() {
        // given
        let paths = [
            "/usr/local/libexec/mayfly/launcher",
            "/tmp/g/usr/local/libexec/mayfly/launcher",
            "/usr/local/libexec/mayfly/launcher.new",
            "/usr/bin/launcher",
            "usr/local/libexec/mayfly/launcher",
        ];

        // when
        let roots = paths.map(|p| Guest::of(Path::new(p)).map(|g| g.root().to_owned()));

        // then
        assert_eq!(
            roots,
            [
                Some(PathBuf::from("/")),
                Some(PathBuf::from("/tmp/g")),
                None,
                None,
                None
            ]
        );
    }
}
