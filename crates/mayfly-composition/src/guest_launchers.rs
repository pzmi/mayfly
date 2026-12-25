//! The launchers mayfly ships for its guests (ADR 0097 decision 8), read when `mayflyd` starts.
//!
//! They are in `libexec/mayfly/guest/` beside the `bin/` that `mayflyd` is in: one file per platform
//! a runner package is built for, `<platform>/launcher`, and [`LIST`], which names their revision and
//! the SHA-256 of each:
//!
//! ```toml
//! schema = 1
//! revision = 1
//!
//! [sha256]
//! linux-arm64 = "<64 hex digits>"
//! osx-arm64 = "<64 hex digits>"
//! ```
//!
//! `cargo xtask release-check` and `cargo xtask guest-launchers` write them
//! (`tools/xtask/src/guest_launcher.rs`).
//!
//! A platform the configuration pins a runner for must have its launcher, whole, or nothing starts: a
//! base would otherwise keep whatever its image has in that place, and no job of it might run.
//!
//! The list finds a damaged or half replaced installation. It lies beside the files it names, so it
//! proves nothing against a person who can write there: the list and each launcher are therefore judged
//! as opened ([`crate::trusted_file::open_installed`]). A file that group or others may write is
//! refused, and so is one of another owner than root, the user mayfly runs as, or the owner of the
//! installed `mayflyd`, since the program may be installed by another user than the one it runs as.
//! The folders above are not judged, a limitation in `doc/security.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use mayfly_adapter_tart::{GuestLauncher, RunnerPlatform};
use mayfly_domain::PoolName;
use serde::Deserialize;

use crate::config::about_the_file;
use crate::manifest::Manifest;
use crate::trusted_file::{self, Fault};

/// The folder below the one whose `bin/` holds the program; xtask's
/// `guest_launcher::tests::should_ship_the_launchers_where_mayflyd_looks_when_the_folder_is_named`
/// compares it with what a release holds.
pub const FOLDER: &str = "libexec/mayfly/guest";

/// The list's name in the folder.
pub const LIST: &str = "launchers.toml";

/// The list's form this build reads.
const SCHEMA: u32 = 1;

/// More than any launcher or list is: past it a file is not read into memory.
const MAX_BYTES: u64 = 64 << 20;

/// Where the launchers are, and who may own them besides root and the user mayfly runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The folder.
    pub folder: PathBuf,
    /// The owner of the installed `mayflyd`.
    pub installer: u32,
}

/// The place of the launchers for the program `mayflyd`: [`FOLDER`] beside the folder
/// the program really is in, links followed, since Homebrew links it from another one. Pinned by
/// `tests::should_find_the_folder_beside_the_real_program_when_it_is_linked`.
///
/// # Errors
/// The program's path does not resolve, or its owner cannot be read.
pub fn beside(mayflyd: &Path) -> io::Result<Place> {
    let program = mayflyd.canonicalize()?;
    let installer = program.metadata()?.uid();
    let prefix = program.parent().and_then(Path::parent);
    Ok(Place {
        folder: prefix.unwrap_or(Path::new("/")).join(FOLDER),
        installer,
    })
}

/// Why a launcher could not be had.
#[derive(Debug)]
pub enum LaunchersError {
    /// A file did not read.
    Io {
        /// The file.
        path: PathBuf,
        /// Why.
        source: io::Error,
    },
    /// Someone else may have written a file.
    Refused {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        fault: Fault,
    },
    /// The list was read and is not one.
    List {
        /// The list.
        path: PathBuf,
        /// What is wrong with it.
        problem: String,
    },
    /// The list has no launcher for a platform the configuration pins a runner for.
    Missing {
        /// The list.
        list: PathBuf,
        /// The platform.
        platform: RunnerPlatform,
        /// The file that would be it.
        file: PathBuf,
    },
    /// A file is not the one the list names.
    Changed {
        /// The platform.
        platform: RunnerPlatform,
        /// The file.
        file: PathBuf,
    },
    /// A pool's image manifest pins another launcher than mayfly ships.
    Pinned {
        /// The pool.
        pool: PoolName,
        /// Its guest's platform.
        guest: &'static str,
        /// The SHA-256 the manifest pins.
        pinned: String,
        /// The SHA-256 of the one mayfly ships.
        shipped: String,
    },
}

/// Refuses `launchers`, those [`read`] gave, when one of `manifests` pins another for its guest
/// (`[launcher] sha256`). Pinned by
/// `tests::should_refuse_when_a_manifest_pins_another_launcher`.
///
/// # Errors
/// [`LaunchersError::Pinned`], for the first such pool.
pub fn pinned(
    launchers: &BTreeMap<RunnerPlatform, GuestLauncher>,
    manifests: &BTreeMap<PoolName, Manifest>,
) -> Result<(), LaunchersError> {
    for (pool, manifest) in manifests {
        let Some(pinned) = &manifest.launcher_sha256 else {
            continue;
        };
        let guest = manifest.os.runner_platform();
        let shipped = launchers
            .iter()
            .find(|(platform, _)| platform.as_str() == guest)
            .map(|(_, launcher)| launcher.sha256());
        if shipped != Some(pinned.as_str()) {
            return Err(LaunchersError::Pinned {
                pool: pool.clone(),
                guest,
                pinned: pinned.clone(),
                shipped: shipped.unwrap_or("none").to_owned(),
            });
        }
    }
    Ok(())
}

impl LaunchersError {
    /// Whether another start may do better with nothing changed by anyone: only for a file that
    /// did not read, and is one.
    #[must_use]
    pub fn may_pass(&self) -> bool {
        matches!(self, Self::Io { source, .. } if !about_the_file(source))
    }

    /// What helps. Pinned by
    /// `tests::should_say_what_helps_when_the_archive_has_no_launcher_for_the_platform` and
    /// `tests::should_refuse_a_file_when_others_may_write_it`.
    #[must_use]
    pub fn remedy(&self) -> String {
        match self {
            Self::Missing { platform, .. } => format!(
                "This archive has no launcher for {platform} guests: if you run none, pin the \
                 runner in `[images.runners]` with a table that names only your platforms",
                platform = platform.as_str()
            ),
            Self::Refused { path, fault } => format!("Fix: {}", fault.fix(path)),
            Self::Pinned { .. } => "Remove `[launcher]` from the manifest to use the one mayfly \
                 ships, or install the version of mayfly that ships the pinned one"
                .to_owned(),
            Self::Io { .. } | Self::List { .. } | Self::Changed { .. } => {
                "Install mayfly again, with all files of its archive; for one built from source, run \
                 `cargo xtask guest-launchers`"
                    .to_owned()
            }
        }
    }

    /// What is wrong, without what follows from it.
    #[must_use]
    pub fn problem(&self) -> String {
        let said = match self {
            Self::Io { path, source } => format!("cannot read {}: {source}", path.display()),
            Self::Refused { path, fault } => {
                fault.problem(path, "chooses the program that starts every job")
            }
            Self::List { path, problem } => format!("{}: {problem}", path.display()),
            Self::Missing {
                list,
                platform,
                file,
            } => format!(
                "the configuration pins a runner for {platform}, and {} names no launcher for it \
                 ({} is not shipped)",
                list.display(),
                file.display(),
                platform = platform.as_str(),
            ),
            Self::Changed { platform, file } => format!(
                "{} is not the file mayfly shipped for {}: its SHA-256 is another",
                file.display(),
                platform.as_str(),
            ),
            Self::Pinned {
                pool,
                guest,
                pinned,
                shipped,
            } => format!(
                "the image manifest of pool {pool} pins `[launcher] sha256` {pinned}, and the one \
                 mayfly ships for {guest} is {shipped}"
            ),
        };
        format!("mayfly's launcher for its guests: {said}")
    }
}

impl fmt::Display for LaunchersError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}. Nothing was started. {}",
            self.problem(),
            self.remedy()
        )
    }
}

impl std::error::Error for LaunchersError {}

#[derive(Deserialize)]
struct Listed {
    schema: u32,
    revision: u32,
    sha256: BTreeMap<String, String>,
}

/// The launchers of `place`, for a mayfly run as `euid`: one for every platform `runners` pins a
/// package for (`[images.runners]`'s shape), each checked against the list. Pinned by
/// `tests::should_read_the_launcher_of_each_pinned_platform_when_the_list_names_it` and
/// `tests::should_refuse_with_the_platform_and_the_file_when_a_pinned_launcher_is_not_whole`; that
/// each is judged as opened, by `tests::should_refuse_a_file_when_others_may_write_it`.
///
/// # Errors
/// [`LaunchersError`], for the first platform without its launcher.
pub fn read(
    place: &Place,
    runners: &BTreeMap<String, BTreeMap<String, String>>,
    euid: u32,
) -> Result<BTreeMap<RunnerPlatform, GuestLauncher>, LaunchersError> {
    let pinned: BTreeSet<RunnerPlatform> = RunnerPlatform::pin_table(runners)
        .into_values()
        .flat_map(BTreeMap::into_keys)
        .collect();
    if pinned.is_empty() {
        return Ok(BTreeMap::new());
    }
    let folder = &place.folder;
    let list = folder.join(LIST);
    let judged = |path: &Path| bytes(path, euid, place.installer);
    let listed = listed(&list, judged(&list)?)?;
    pinned
        .into_iter()
        .map(|platform| {
            let file = folder.join(platform.as_str()).join("launcher");
            let Some(sha256) = listed.sha256.get(platform.as_str()) else {
                let list = list.clone();
                return Err(LaunchersError::Missing {
                    list,
                    platform,
                    file,
                });
            };
            let launcher = GuestLauncher::new(listed.revision, &judged(&file)?);
            if launcher.sha256() == sha256 {
                Ok((platform, launcher))
            } else {
                Err(LaunchersError::Changed { platform, file })
            }
        })
        .collect()
}

/// The file at `path`, judged as opened. What is no regular file is refused before it is opened, so
/// that a FIFO is not waited on, unless it is put there in between.
fn bytes(path: &Path, euid: u32, installer: u32) -> Result<Vec<u8>, LaunchersError> {
    let unread = |source| LaunchersError::Io {
        path: path.to_owned(),
        source,
    };
    let refused = |why: &str| unread(io::Error::new(io::ErrorKind::InvalidInput, why));
    if std::fs::metadata(path).is_ok_and(|m| !m.is_file()) {
        return Err(refused("not a regular file"));
    }
    let (file, fault) = trusted_file::open_installed(path, euid, installer).map_err(unread)?;
    if let Some(fault) = fault {
        return Err(LaunchersError::Refused {
            path: path.to_owned(),
            fault,
        });
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unread)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(refused("larger than any launcher"));
    }
    Ok(bytes)
}

fn listed(path: &Path, bytes: Vec<u8>) -> Result<Listed, LaunchersError> {
    let wrong = |problem: String| LaunchersError::List {
        path: path.to_owned(),
        problem,
    };
    let text = String::from_utf8(bytes).map_err(|_| wrong("not text".to_owned()))?;
    let listed: Listed =
        toml::from_str(&text).map_err(|e| wrong(format!("not a list: {}", e.message())))?;
    if listed.schema != SCHEMA {
        return Err(wrong(format!(
            "schema {} is not {SCHEMA}, the one this mayflyd reads",
            listed.schema
        )));
    }
    Ok(listed)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    /// What `cargo xtask guest-launchers` writes for the files `linux` and `mac`: xtask's
    /// `guest_launcher::tests::should_write_the_list_mayflyd_reads_when_the_launchers_are_put_down`
    /// compares it with this file.
    const WRITTEN: &str = include_str!("../tests/fixtures/guest/launchers.toml");

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        result.unwrap_or_else(|e| panic!("{e}"))
    }

    /// `text` in `path`, of `mode` whatever the umask.
    fn write(path: &Path, text: &str, mode: u32) {
        ok(std::fs::write(path, text));
        ok(std::fs::set_permissions(
            path,
            std::fs::Permissions::from_mode(mode),
        ));
    }

    fn shipped() -> tempfile::TempDir {
        let dir = ok(tempfile::tempdir());
        for (platform, bytes) in [("linux-arm64", "linux"), ("osx-arm64", "mac")] {
            let folder = dir.path().join(platform);
            ok(std::fs::create_dir(&folder));
            write(&folder.join("launcher"), bytes, 0o644);
        }
        write(&dir.path().join(LIST), WRITTEN, 0o644);
        dir
    }

    type Read = Result<BTreeMap<RunnerPlatform, GuestLauncher>, LaunchersError>;

    /// [`read`] of `folder` as this user, who installed it.
    fn read_as_own(folder: &Path, pins: &BTreeMap<String, BTreeMap<String, String>>) -> Read {
        let euid = trusted_file::effective_uid();
        let place = Place {
            folder: folder.to_owned(),
            installer: euid,
        };
        read(&place, pins, euid)
    }

    fn pins(platforms: &[&str]) -> BTreeMap<String, BTreeMap<String, String>> {
        let pins = platforms.iter().map(|p| ((*p).to_owned(), "c".repeat(64)));
        BTreeMap::from([("2.330.0".to_owned(), pins.collect())])
    }

    #[test]
    fn should_read_the_launcher_of_each_pinned_platform_when_the_list_names_it() {
        // given
        let dir = shipped();

        // when
        let both = ok(read_as_own(
            dir.path(),
            &pins(&["linux-arm64", "osx-arm64"]),
        ));
        let linux = ok(read_as_own(dir.path(), &pins(&["linux-arm64"])));
        let none = ok(read_as_own(Path::new("/nowhere"), &BTreeMap::new()));

        // then
        let expected = BTreeMap::from([
            (RunnerPlatform::LinuxArm64, GuestLauncher::new(7, b"linux")),
            (RunnerPlatform::OsxArm64, GuestLauncher::new(7, b"mac")),
        ]);
        assert_eq!(both, expected);
        assert_eq!(linux.len(), 1, "one that is not pinned is not read");
        assert!(none.is_empty());
    }

    #[test]
    fn should_refuse_with_the_platform_and_the_file_when_a_pinned_launcher_is_not_whole() {
        // given: each way an installation can lack the macOS guest's launcher
        type Break = fn(&Path);
        let cases: [(Break, &str, bool); 8] = [
            (
                |dir| {
                    let linux_only = WRITTEN.split("osx-arm64").next().unwrap_or_default();
                    ok(std::fs::write(dir.join(LIST), linux_only));
                },
                "osx-arm64/launcher is not shipped",
                false,
            ),
            (
                |dir| ok(std::fs::remove_file(dir.join("osx-arm64/launcher"))),
                "osx-arm64/launcher: No such file",
                true,
            ),
            (
                |dir| {
                    let file = dir.join("osx-arm64/launcher");
                    ok(std::fs::remove_file(&file));
                    ok(std::fs::create_dir(file));
                },
                "osx-arm64/launcher: not a regular file",
                false,
            ),
            (
                |dir| {
                    let file = ok(std::fs::File::create(dir.join("osx-arm64/launcher")));
                    ok(file.set_len(MAX_BYTES + 1));
                },
                "osx-arm64/launcher: larger than any launcher",
                false,
            ),
            (
                |dir| ok(std::fs::write(dir.join("osx-arm64/launcher"), "ma")),
                "osx-arm64/launcher is not the file mayfly shipped for osx-arm64",
                false,
            ),
            (
                |dir| ok(std::fs::remove_file(dir.join(LIST))),
                "launchers.toml: No such file",
                true,
            ),
            (
                |dir| ok(std::fs::write(dir.join(LIST), "schema = 1\n")),
                "launchers.toml: not a list",
                false,
            ),
            (
                |dir| {
                    let newer = WRITTEN.replace("schema = 1", "schema = 2");
                    ok(std::fs::write(dir.join(LIST), newer));
                },
                "launchers.toml: schema 2 is not 1",
                false,
            ),
        ];
        for (broken, said, may_pass) in cases {
            let dir = shipped();
            broken(dir.path());

            // when
            let refused = read_as_own(dir.path(), &pins(&["linux-arm64", "osx-arm64"]));

            // then
            let Err(error) = refused else {
                panic!("read although {said}");
            };
            let text = error.to_string();
            assert!(text.contains(said), "{text}");
            let again = !matches!(error, LaunchersError::Missing { .. });
            assert_eq!(text.contains("Install mayfly again"), again, "{text}");
            assert_eq!(error.may_pass(), may_pass, "{text}");
        }
    }

    #[test]
    fn should_say_what_helps_when_the_archive_has_no_launcher_for_the_platform() {
        // given: the Linux archive, and a checksum pinned for every platform
        let dir = shipped();
        let linux_only = WRITTEN.split("osx-arm64").next().unwrap_or_default();
        write(&dir.path().join(LIST), linux_only, 0o644);

        // when
        let refused = read_as_own(dir.path(), &pins(&["linux-arm64", "osx-arm64"]));

        // then
        let text = refused.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(
            text.ends_with(
                ". Nothing was started. This archive has no launcher for osx-arm64 guests: if you run \
                 none, pin the runner in `[images.runners]` with a table that names only your platforms"
            ),
            "{text}"
        );
    }

    #[test]
    fn should_refuse_a_file_when_others_may_write_it() {
        for (name, mode) in [(LIST, 0o664), ("linux-arm64/launcher", 0o646)] {
            // given: a file that is as shipped
            let dir = shipped();
            let file = dir.path().join(name);
            ok(std::fs::set_permissions(
                &file,
                std::fs::Permissions::from_mode(mode),
            ));

            // when
            let refused = read_as_own(dir.path(), &pins(&["linux-arm64"]));

            // then
            let Err(error) = refused else {
                panic!("read although others may write {name}");
            };
            let text = error.to_string();
            let said = format!(
                "{} is writable by group or others (mode 0{mode:o}): whoever can write it chooses the \
                 program that starts every job. Nothing was started. Fix: chmod go-w '{}'",
                file.display(),
                file.display()
            );
            assert!(text.ends_with(&said), "{text}");
            assert!(!error.may_pass(), "it waits for an operator");
        }
    }

    #[test]
    fn should_accept_the_owner_of_mayflyd_and_no_other_when_a_file_is_judged() {
        // given: files of this user (root's are accepted whoever asks), and a mayfly run as another
        let dir = shipped();
        let me = match trusted_file::effective_uid() {
            0 => {
                for name in [LIST, "linux-arm64/launcher"] {
                    ok(std::os::unix::fs::chown(
                        dir.path().join(name),
                        Some(65534),
                        None,
                    ));
                }
                65534
            }
            own => own,
        };
        let read_of = |installer| {
            let folder = dir.path().to_owned();
            read(
                &Place { folder, installer },
                &pins(&["linux-arm64"]),
                me + 1,
            )
        };

        // when
        let (own, others) = (read_of(me), read_of(me + 2));

        // then
        assert!(own.is_ok(), "{own:?}");
        let text = others.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(text.contains(&format!("is owned by uid {me}")), "{text}");
    }

    #[test]
    fn should_refuse_when_a_manifest_pins_another_launcher() {
        // given
        let dir = shipped();
        let launchers = ok(read_as_own(dir.path(), &pins(&["osx-arm64"])));
        let right = GuestLauncher::new(7, b"mac").sha256().to_owned();
        let text = include_str!("../tests/fixtures/manifest/valid/macos.toml");
        let manifest = ok(Manifest::parse(text));
        let with = |pin: Option<&str>| {
            let launcher_sha256 = pin.map(str::to_owned);
            let manifest = Manifest {
                launcher_sha256,
                ..manifest.clone()
            };
            let pool = PoolName::new("mac").unwrap_or_else(|e| panic!("{e}"));
            pinned(&launchers, &BTreeMap::from([(pool, manifest)]))
        };
        let other = "d".repeat(64);

        // when
        let (none, same, another) = (with(None), with(Some(&right)), with(Some(&other)));

        // then
        assert!(none.is_ok() && same.is_ok(), "{none:?} {same:?}");
        let Err(error) = another else {
            panic!("another launcher was taken");
        };
        let said = error.to_string();
        assert!(said.contains("pool mac"), "{said}");
        assert!(said.contains(&other) && said.contains(&right), "{said}");
        assert!(said.contains("Remove `[launcher]`"), "{said}");
        assert!(!error.may_pass());
    }

    #[test]
    fn should_find_the_folder_beside_the_real_program_when_it_is_linked() {
        // given: Homebrew's layout, the program linked from the folder on `PATH`
        let dir = ok(tempfile::tempdir());
        let root = ok(dir.path().canonicalize());
        let keg = root.join("Cellar/mayfly/1.0.0");
        ok(std::fs::create_dir_all(keg.join("bin")));
        ok(std::fs::create_dir(root.join("bin")));
        ok(std::fs::write(keg.join("bin/mayflyd"), ""));
        let linked = root.join("bin/mayflyd");
        ok(std::os::unix::fs::symlink(keg.join("bin/mayflyd"), &linked));

        // when
        let place = ok(beside(&linked));

        // then
        assert_eq!(place.folder, keg.join(FOLDER));
        assert_eq!(place.installer, trusted_file::effective_uid());
    }
}
