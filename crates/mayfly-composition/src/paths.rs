//! Where `mayflyd` keeps its state when the configuration names no place (ADR 0091 decision 5,
//! the owner's "reasonable defaults out of the box", 2026-11-12). The configuration's
//! `state_dir` and `[provider] tart_home` always win.
//!
//! | | macOS (terminal mode) | Linux (terminal mode) |
//! |:--|:--|:--|
//! | state: journal, host id, base registry, shims | `~/Library/Application Support/mayfly` | `$XDG_STATE_HOME/mayfly` (`~/.local/state/mayfly`) |
//! | mayfly's own `TART_HOME`, the epoch floor in it | `<state>/tart` | `$XDG_DATA_HOME/mayfly/tart` (`~/.local/share/mayfly/tart`) |
//!
//! On Linux the VM disks and image bases go to the data directory, as XDG asks of large,
//! user-owned files, and the bookkeeping to the state directory. The epoch floor stays in
//! `TART_HOME` (ADR 0026: beside the VMs it fences, so it travels with them), which the split
//! does not complicate: it reads one file in whichever `TART_HOME` is in use. Nothing goes in
//! a cache directory, which the system may purge. Logs are RT-04's. The operator socket
//! ([`socket`], RT-03) is `<state_dir>/mayfly.sock` when the configuration names `state_dir`;
//! otherwise `$XDG_RUNTIME_DIR/mayfly.sock` on Linux when that variable is absolute (the
//! per-user runtime directory XDG provides for sockets), else `<state>/mayfly.sock`, and
//! `<state>/mayfly.sock` on macOS (ADR 0091 decision 5). A default place whose path would
//! not fit a socket address ([`SOCKET_PATH_MAX`]; a long `HOME` puts the macOS one past it)
//! falls back on macOS to `$TMPDIR/mayfly-<uid>.sock`, the per-user private temporary directory
//! (RT-03F). The macOS service uses these places as a terminal run does (ADR 0095); a Linux
//! service configures `/var/lib/mayfly` explicitly.
//!
//! An XDG variable is used only when absolute (the XDG specification: a relative one is
//! invalid and ignored); `HOME` likewise. With no usable `HOME` there is no default and the
//! daemon asks for `state_dir` in the configuration.
//!
//! The rules are pure functions of a [`PlatformEnv`] read once from the process
//! ([`PlatformEnv::from_process`]), so tests inject the environment instead of mutating the
//! process's. Rejected alternative: the `directories` crate's `ProjectDirs`, which reads the
//! process environment itself (a test could only set it, process-wide) and would be a
//! dependency for the dozen lines below.

use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use mayfly_adapter_tart::verify::{UnsafeLayout, check_path, check_private};

use crate::trusted_file;

/// The application's directory name.
const APP: &str = "mayfly";

/// The variables the defaults read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlatformEnv {
    /// `HOME`.
    pub home: Option<PathBuf>,
    /// `XDG_STATE_HOME`.
    pub xdg_state_home: Option<PathBuf>,
    /// `XDG_DATA_HOME`.
    pub xdg_data_home: Option<PathBuf>,
    /// `XDG_RUNTIME_DIR`: where the operator socket goes on Linux when the configuration names
    /// no state directory ([`socket`]).
    pub xdg_runtime_dir: Option<PathBuf>,
    /// `TMPDIR`: on macOS, the per-user private temporary directory the operator socket falls
    /// back to when its default place is too long for a socket address ([`socket`]).
    pub tmpdir: Option<PathBuf>,
}

impl PlatformEnv {
    /// Read from this process's environment: called once, by the `mayflyd` and `mayfly`
    /// binaries at their entry points (`mayfly-cli`'s `bin/`); everything below takes the value
    /// it read, so the library never reads the process environment for its places.
    #[must_use]
    pub fn from_process() -> Self {
        let var = |name| std::env::var_os(name).map(PathBuf::from);
        Self {
            home: var("HOME"),
            xdg_state_home: var("XDG_STATE_HOME"),
            xdg_data_home: var("XDG_DATA_HOME"),
            xdg_runtime_dir: var("XDG_RUNTIME_DIR"),
            tmpdir: var("TMPDIR"),
        }
    }
}

/// Where the daemon keeps its state and mayfly's own `TART_HOME`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Places {
    /// The state directory.
    pub state_dir: PathBuf,
    /// mayfly's `TART_HOME`.
    pub tart_home: PathBuf,
}

fn absolute(path: Option<&PathBuf>) -> Option<&Path> {
    path.map(PathBuf::as_path)
        .filter(|p| p.is_absolute() && !p.as_os_str().is_empty())
}

/// macOS's standard places: Application Support, `TART_HOME` inside it. Pinned by
/// `tests::should_use_application_support_when_on_macos`.
#[must_use]
pub fn macos_defaults(env: &PlatformEnv) -> Option<Places> {
    let state_dir = absolute(env.home.as_ref())?
        .join("Library")
        .join("Application Support")
        .join(APP);
    Some(Places {
        tart_home: state_dir.join("tart"),
        state_dir,
    })
}

/// XDG's standard places: state in `$XDG_STATE_HOME`, `TART_HOME` in `$XDG_DATA_HOME`, each
/// falling back to its `~/.local` default. Pinned by
/// `tests::should_follow_xdg_when_its_variables_are_set_or_unset`.
#[must_use]
pub fn xdg_defaults(env: &PlatformEnv) -> Option<Places> {
    let home = absolute(env.home.as_ref());
    let state = absolute(env.xdg_state_home.as_ref())
        .map(Path::to_path_buf)
        .or_else(|| home.map(|h| h.join(".local").join("state")))?;
    let data = absolute(env.xdg_data_home.as_ref())
        .map(Path::to_path_buf)
        .or_else(|| home.map(|h| h.join(".local").join("share")))?;
    Some(Places {
        state_dir: state.join(APP),
        tart_home: data.join(APP).join("tart"),
    })
}

/// This platform's standard places.
#[cfg(target_os = "macos")]
#[must_use]
pub fn defaults(env: &PlatformEnv) -> Option<Places> {
    macos_defaults(env)
}

/// This platform's standard places.
#[cfg(not(target_os = "macos"))]
#[must_use]
pub fn defaults(env: &PlatformEnv) -> Option<Places> {
    xdg_defaults(env)
}

/// The places to use: the configuration's where it names one, else the platform's. A
/// configured `state_dir` without a configured `tart_home` keeps `TART_HOME` at
/// `<state_dir>/tart` (service mode's `/var/lib/mayfly/tart`), so one setting moves everything.
/// `None` when the configuration leaves the state out and the platform has no default (no usable
/// `HOME`). Pinned by `tests::should_prefer_the_configuration_when_it_names_a_place`.
#[must_use]
pub fn resolve(
    state_dir: Option<&Path>,
    tart_home: Option<&Path>,
    platform: Option<Places>,
) -> Option<Places> {
    let chosen = match state_dir {
        Some(state_dir) => Places {
            state_dir: state_dir.to_path_buf(),
            tart_home: state_dir.join("tart"),
        },
        None => platform?,
    };
    Some(Places {
        tart_home: tart_home.map_or(chosen.tart_home, Path::to_path_buf),
        state_dir: chosen.state_dir,
    })
}

/// Where a `mayflyd` keeps what it holds, and where it answers: what `service install` writes
/// into the plist, what `mayflyd` compares its configuration with, and what the install record
/// keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Whereabouts {
    /// Its state directory, as the configuration resolved it.
    pub state_dir: PathBuf,
    /// Its `TART_HOME`.
    pub tart_home: PathBuf,
    /// Its operator socket.
    pub socket: PathBuf,
}

/// Whether the daemons of two places hold the same things: the state directory and
/// `TART_HOME`. The socket only says where one answers. Pinned by
/// `tests/service.rs::should_ask_no_daemon_when_the_replacement_changes_only_the_socket`.
#[must_use]
pub fn same_places(one: &Whereabouts, other: &Whereabouts) -> bool {
    one.state_dir == other.state_dir && one.tart_home == other.tart_home
}

/// The places and the operator socket ([`socket`]) of a configuration: the one reading install
/// and `mayflyd` share, so the two compare alike. The paths are the configuration's as written
/// (absolute, or it is refused): nothing is looked up on disk, so a volume not mounted yet gives
/// the same answer as a mounted one, and a link that is pointed elsewhere is not seen. Pinned by
/// `crates/mayfly-cli/tests/service.rs::should_start_nothing_when_the_configuration_has_left_the_installed_places`.
#[must_use]
pub fn whereabouts(configured: Option<&Path>, places: &Places, env: &PlatformEnv) -> Whereabouts {
    Whereabouts {
        state_dir: places.state_dir.clone(),
        tart_home: places.tart_home.clone(),
        socket: socket(configured, places, env),
    }
}

/// The operator socket's file name.
pub const SOCKET: &str = "mayfly.sock";

/// The longest socket path, in bytes: `sun_path` holds 104 bytes on macOS (108 on Linux), the
/// terminating NUL included, so a longer path would be cut or refused by `bind`.
pub const SOCKET_PATH_MAX: usize = 103;

/// The operator socket's place (RT-03, ADR 0091 decision 5): `<state_dir>/mayfly.sock` when the
/// configuration names `state_dir` (`configured`), so one setting moves everything and two
/// daemons of one user with their own state directories never share a socket; otherwise, on
/// Linux, `$XDG_RUNTIME_DIR/mayfly.sock` when that variable is absolute, else
/// `<state>/mayfly.sock` in the places in use (`places`); on macOS always
/// `<state>/mayfly.sock`. A default place longer than [`SOCKET_PATH_MAX`] (a long `HOME`:
/// `~/Library/Application Support/mayfly/mayfly.sock` adds 48 bytes to it) falls back on macOS
/// to `$TMPDIR/mayfly-<uid>.sock`, when `TMPDIR` is absolute and that fits: macOS gives each
/// user a private temporary directory there (`/var/folders/…/T`), which the bind's
/// private-directory check still verifies, so the default stays usable out of the box. A
/// configured `state_dir` is never moved: a path too long is refused at the bind with the fix.
/// `mayflyd` and `mayfly` both use this rule, the CLI with the configuration it is given or
/// none: the fallback reads `TMPDIR`, so a CLI run without it (or with another) finds the
/// daemon only through `--socket`. macOS may purge files in `/var/folders/…/T` after days
/// without access; the daemon keeps its socket open, and a purged one is re-created at its next
/// start (a limitation of the rare long-`HOME` case). Pinned by
/// `tests::should_put_the_socket_in_the_configured_state_dir_when_one_is_named`,
/// `tests::should_put_the_socket_in_the_runtime_dir_when_linux_names_one` and
/// `tests::should_fall_back_to_the_temporary_dir_when_the_default_is_too_long`.
#[must_use]
pub fn socket(configured: Option<&Path>, places: &Places, env: &PlatformEnv) -> PathBuf {
    if let Some(state_dir) = configured {
        return state_dir.join(SOCKET);
    }
    let chosen = runtime_socket(env).unwrap_or_else(|| places.state_dir.join(SOCKET));
    if fits(&chosen) {
        return chosen;
    }
    short_socket(env)
        .filter(|short| fits(short))
        .unwrap_or(chosen)
}

/// The link socket's file name (LNK-01).
pub const LINK_SOCKET: &str = "link.sock";

/// Where the roles of a split `mayflyd` meet (LNK-01, ADR 0094): always `<state_dir>/link.sock`,
/// from the configuration both read. Unlike the operator socket's, the place never depends on the
/// environment, which two services need not share; one too long for a socket address
/// ([`SOCKET_PATH_MAX`]) is refused with the fix. Pinned by
/// `tests::should_put_the_link_socket_in_the_state_dir_when_the_environment_names_a_runtime_dir`.
#[must_use]
pub fn link_socket(places: &Places) -> PathBuf {
    places.state_dir.join(LINK_SOCKET)
}

/// Whether `path` is the macOS fallback place, `<TMPDIR>/mayfly-<uid>.sock`, by its name.
#[must_use]
pub fn is_fallback(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("mayfly-"))
        .and_then(|rest| rest.strip_suffix(".sock"))
        .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `path` fits a socket address.
#[must_use]
pub fn fits(path: &Path) -> bool {
    path.as_os_str().len() <= SOCKET_PATH_MAX
}

/// The short fallback for a default socket too long to bind, where the platform has one.
#[cfg(target_os = "macos")]
fn short_socket(env: &PlatformEnv) -> Option<PathBuf> {
    let uid = rustix::process::geteuid().as_raw();
    absolute(env.tmpdir.as_ref()).map(|dir| dir.join(format!("mayfly-{uid}.sock")))
}

/// The short fallback for a default socket too long to bind, where the platform has one: none
/// on Linux, whose `TMPDIR` is usually the shared `/tmp` (`XDG_RUNTIME_DIR` is its short place).
#[cfg(not(target_os = "macos"))]
const fn short_socket(_env: &PlatformEnv) -> Option<PathBuf> {
    None
}

/// The socket in the runtime directory, where the platform has one for it.
#[cfg(target_os = "macos")]
const fn runtime_socket(_env: &PlatformEnv) -> Option<PathBuf> {
    None
}

/// The socket in the runtime directory, where the platform has one for it.
#[cfg(not(target_os = "macos"))]
fn runtime_socket(env: &PlatformEnv) -> Option<PathBuf> {
    absolute(env.xdg_runtime_dir.as_ref()).map(|dir| dir.join(SOCKET))
}

/// What an unsafe layout means and what to do, for the daemon's refusal, `doctor` and
/// `service install`. Pinned by `tests::should_say_what_to_do_when_a_folder_is_a_link` and
/// `should_name_the_command_that_mends_a_folder_when_its_mode_or_owner_is_refused`.
#[must_use]
pub fn layout_advice(layout: &UnsafeLayout) -> String {
    let quoted = |path: &Path| trusted_file::shell_quoted(path);
    match layout {
        UnsafeLayout::Symlink(path) => format!(
            "{} is a link that mayfly does not follow: the state directory, `tart_home` and its \
             `vms` and `cache` must be real folders (to keep VMs on another disk, set \
             `tart_home` to a folder on that disk), and a link above them must be root's or this \
             user's",
            path.display()
        ),
        UnsafeLayout::NotADirectory(path) => format!(
            "{} is not a folder: mayfly needs a real folder there, at an absolute path without \
             `.` or `..`",
            path.display()
        ),
        UnsafeLayout::Unreadable(path) => format!(
            "{} could not be read or made: a disk that is not mounted, a permission or an I/O \
             error",
            path.display()
        ),
        UnsafeLayout::OwnedByOther(path) => format!(
            "{} belongs to another user: if nobody else uses it, `sudo chown \"$USER\" {}` mends \
             it; otherwise choose another folder",
            path.display(),
            quoted(path)
        ),
        UnsafeLayout::OpenToOthers(path) => format!(
            "{} is open to its group or others, and mayfly uses no folder they can get into (nor \
             a `vms` or `cache` they can write in): `chmod go-rwx {}` mends it",
            path.display(),
            quoted(path)
        ),
        UnsafeLayout::UnsafeAncestor(path) => format!(
            "{}, above a folder mayfly uses, lets someone else replace what is in it: every \
             folder above must be root's or this user's, and not writable by its group or others \
             unless sticky. `chmod go-w {}` mends the mode; if another user owns it, choose \
             another folder",
            path.display(),
            quoted(path)
        ),
    }
}

/// Makes `dir` a private directory of the daemon's user, safely (ADR 0087's layout rule, the
/// one `TART_HOME` is held to, applied to every directory the daemon writes in):
///
/// 1. the path is checked before anything is created ([`check_path`]: every ancestor owned by
///    root or the daemon's user and not writable by others unless sticky, a symlink on the way
///    followed only when root or the daemon's user owns it, `dir` itself never one);
/// 2. each missing component is created alone, `0700`, by `mkdir`, which never follows a
///    symlink in the final component (an existing one makes it fail), and checked private right
///    after ([`check_private`]);
/// 3. `dir` is checked private, whether it was created or already there.
///
/// Rejected alternative: `DirBuilder::recursive`, which follows whatever it meets and checks
/// nothing. Pinned by `tests::should_create_each_missing_level_private_when_preparing_a_place`
/// and `tests/daemon.rs::should_refuse_before_writing_when_an_ancestor_is_open_to_others`.
///
/// # Errors
/// [`UnsafeLayout`], naming the path refused; nothing below it was created.
pub fn prepare_private(dir: &Path) -> Result<(), UnsafeLayout> {
    check_path(dir)?;
    let mut path = PathBuf::from("/");
    for component in dir.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        path.push(name);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .map_err(|_| UnsafeLayout::Unreadable(path.clone()))?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                    .map_err(|_| UnsafeLayout::Unreadable(path.clone()))?;
                check_private(&path)?;
            }
            Err(_) => return Err(UnsafeLayout::Unreadable(path)),
        }
    }
    check_private(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(home: Option<&str>, state: Option<&str>, data: Option<&str>) -> PlatformEnv {
        PlatformEnv {
            home: home.map(PathBuf::from),
            xdg_state_home: state.map(PathBuf::from),
            xdg_data_home: data.map(PathBuf::from),
            xdg_runtime_dir: None,
            tmpdir: None,
        }
    }

    #[test]
    fn should_put_the_link_socket_in_the_state_dir_when_the_environment_names_a_runtime_dir() {
        // given
        let env = PlatformEnv {
            xdg_runtime_dir: Some("/run/user/1000".into()),
            ..env(Some("/home/u"), None, None)
        };
        let places = xdg_defaults(&env).unwrap_or_else(|| panic!("places"));

        // when
        let (link, operator) = (link_socket(&places), socket(None, &places, &env));

        // then: no variable moves it, and it is never the operator's
        assert_eq!(link, PathBuf::from("/home/u/.local/state/mayfly/link.sock"));
        assert_ne!(link, operator);
        assert_ne!(link, socket(Some(&places.state_dir), &places, &env));
    }

    #[test]
    fn should_follow_xdg_when_its_variables_are_set_or_unset() {
        // given
        let unset = env(Some("/home/u"), None, None);
        let set = env(Some("/home/u"), Some("/s"), Some("/d"));
        let relative = env(Some("/home/u"), Some("state"), Some("data"));

        // when
        let (unset, set, relative) = (
            xdg_defaults(&unset),
            xdg_defaults(&set),
            xdg_defaults(&relative),
        );

        // then
        let expected = Places {
            state_dir: "/home/u/.local/state/mayfly".into(),
            tart_home: "/home/u/.local/share/mayfly/tart".into(),
        };
        assert_eq!(unset.as_ref(), Some(&expected));
        assert_eq!(
            set,
            Some(Places {
                state_dir: "/s/mayfly".into(),
                tart_home: "/d/mayfly/tart".into(),
            })
        );
        assert_eq!(relative, Some(expected));
        assert_eq!(xdg_defaults(&env(None, None, None)), None);
        assert_eq!(xdg_defaults(&env(Some("home"), None, None)), None);
        assert!(xdg_defaults(&env(None, Some("/s"), Some("/d"))).is_some());
    }

    #[test]
    fn should_use_application_support_when_on_macos() {
        // given
        let env = env(Some("/Users/u"), Some("/s"), Some("/d"));

        // when
        let places = macos_defaults(&env);

        // then
        assert_eq!(
            places,
            Some(Places {
                state_dir: "/Users/u/Library/Application Support/mayfly".into(),
                tart_home: "/Users/u/Library/Application Support/mayfly/tart".into(),
            })
        );
        assert_eq!(macos_defaults(&PlatformEnv::default()), None);
    }

    #[test]
    fn should_prefer_the_configuration_when_it_names_a_place() {
        // given
        let platform = xdg_defaults(&env(Some("/home/u"), None, None));

        // when
        let both = resolve(
            Some(Path::new("/var/lib/mayfly")),
            Some(Path::new("/srv/tart")),
            platform.clone(),
        );
        let state_only = resolve(Some(Path::new("/var/lib/mayfly")), None, platform.clone());
        let home_only = resolve(None, Some(Path::new("/srv/tart")), platform);
        let nothing = resolve(None, None, None);

        // then
        assert_eq!(
            both,
            Some(Places {
                state_dir: "/var/lib/mayfly".into(),
                tart_home: "/srv/tart".into(),
            })
        );
        assert_eq!(
            state_only,
            Some(Places {
                state_dir: "/var/lib/mayfly".into(),
                tart_home: "/var/lib/mayfly/tart".into(),
            })
        );
        assert_eq!(
            home_only,
            Some(Places {
                state_dir: "/home/u/.local/state/mayfly".into(),
                tart_home: "/srv/tart".into(),
            })
        );
        assert_eq!(nothing, None);
    }

    #[test]
    fn should_create_each_missing_level_private_when_preparing_a_place() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let place = dir.path().join("a").join("b").join("mayfly");

        // when
        let prepared = prepare_private(&place);
        let again = prepare_private(&place);

        // then
        assert_eq!(prepared, Ok(()));
        assert_eq!(again, Ok(()));
        for level in [dir.path().join("a"), dir.path().join("a/b"), place] {
            let mode = std::fs::metadata(&level)
                .unwrap_or_else(|e| panic!("{e}"))
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{}", level.display());
        }
    }

    #[test]
    fn should_refuse_and_create_nothing_when_an_ancestor_is_open_to_others() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let open = dir.path().join("open");
        std::fs::create_dir(&open).unwrap_or_else(|e| panic!("{e}"));
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777))
            .unwrap_or_else(|e| panic!("{e}"));

        // when
        let prepared = prepare_private(&open.join("state"));

        // then
        assert_eq!(prepared, Err(UnsafeLayout::UnsafeAncestor(open.clone())));
        assert!(!open.join("state").exists());
    }

    #[test]
    fn should_refuse_when_the_place_is_a_symlink() {
        // given
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap_or_else(|e| panic!("{e}"));
        let link = dir.path().join("state");
        std::os::unix::fs::symlink(&target, &link).unwrap_or_else(|e| panic!("{e}"));

        // when
        let prepared = prepare_private(&link);

        // then
        assert_eq!(prepared, Err(UnsafeLayout::Symlink(link)));
    }

    #[test]
    fn should_put_the_socket_in_the_configured_state_dir_when_one_is_named() {
        // given: a runtime directory, and a configuration that names the state directory
        let env = PlatformEnv {
            xdg_runtime_dir: Some("/run/user/501".into()),
            ..env(Some("/home/u"), None, None)
        };
        let places = Places {
            state_dir: "/var/lib/mayfly".into(),
            tart_home: "/var/lib/mayfly/tart".into(),
        };

        // when
        let configured = socket(Some(Path::new("/var/lib/mayfly")), &places, &env);

        // then
        assert_eq!(configured, PathBuf::from("/var/lib/mayfly/mayfly.sock"));
    }

    #[test]
    fn should_put_the_socket_in_the_runtime_dir_when_linux_names_one() {
        // given
        let places = Places {
            state_dir: "/home/u/.local/state/mayfly".into(),
            tart_home: "/home/u/.local/share/mayfly/tart".into(),
        };
        let with = PlatformEnv {
            xdg_runtime_dir: Some("/run/user/501".into()),
            ..env(Some("/home/u"), None, None)
        };
        let relative = PlatformEnv {
            xdg_runtime_dir: Some("run".into()),
            ..env(Some("/home/u"), None, None)
        };

        // when
        let (with, relative) = (
            socket(None, &places, &with),
            socket(None, &places, &relative),
        );

        // then: Linux uses an absolute runtime directory; macOS keeps it in the state directory
        let in_state = PathBuf::from("/home/u/.local/state/mayfly/mayfly.sock");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(with, PathBuf::from("/run/user/501/mayfly.sock"));
        #[cfg(target_os = "macos")]
        assert_eq!(with, in_state);
        assert_eq!(relative, in_state);
    }

    #[test]
    fn should_fall_back_to_the_temporary_dir_when_the_default_is_too_long() {
        // given: a HOME long enough to push the default socket past the limit, and a TMPDIR
        let long = format!("/Users/{}", "u".repeat(70));
        let places =
            macos_defaults(&env(Some(&long), None, None)).unwrap_or_else(|| panic!("places"));
        let with_tmp = PlatformEnv {
            tmpdir: Some("/var/folders/xy/abc/T".into()),
            ..env(Some(&long), None, None)
        };
        let configured = PathBuf::from(format!("{long}/state"));
        let long_tmp = PlatformEnv {
            tmpdir: Some(format!("/var/folders/{}/T", "t".repeat(100)).into()),
            ..env(Some(&long), None, None)
        };
        let relative_tmp = PlatformEnv {
            tmpdir: Some("T".into()),
            ..env(Some(&long), None, None)
        };

        // when
        let (fallback, without_tmp, kept) = (
            socket(None, &places, &with_tmp),
            socket(None, &places, &env(Some(&long), None, None)),
            socket(Some(&configured), &places, &with_tmp),
        );
        let (too_long, relative) = (
            socket(None, &places, &long_tmp),
            socket(None, &places, &relative_tmp),
        );

        // then: macOS falls back to its per-user temporary directory; without one, or for a
        // configured state_dir, the long path stays and the bind refuses it with the fix
        let default = places.state_dir.join(SOCKET);
        assert!(!fits(&default));
        #[cfg(target_os = "macos")]
        assert_eq!(
            fallback,
            PathBuf::from(format!(
                "/var/folders/xy/abc/T/mayfly-{}.sock",
                rustix::process::geteuid().as_raw()
            ))
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(fallback, default);
        assert_eq!(without_tmp, default);
        assert_eq!(kept, configured.join(SOCKET));
        // a fallback that would not fit either, or a relative TMPDIR, is not used
        assert_eq!(too_long, default);
        assert_eq!(relative, default);
        assert!(is_fallback(Path::new(
            "/var/folders/xy/abc/T/mayfly-501.sock"
        )));
        assert!(!is_fallback(Path::new("/var/lib/mayfly/mayfly.sock")));
        assert!(!is_fallback(Path::new("/tmp/mayfly-.sock")));
    }

    #[test]
    fn should_say_what_to_do_when_a_folder_is_a_link() {
        // given
        let link = UnsafeLayout::Symlink(PathBuf::from("/t/vms"));
        let open = UnsafeLayout::OpenToOthers(PathBuf::from("/t"));

        // when
        let (of_link, of_open) = (layout_advice(&link), layout_advice(&open));

        // then
        assert!(of_link.starts_with("/t/vms is a link"), "{of_link}");
        assert!(of_link.contains("set `tart_home` to a folder"), "{of_link}");
        assert!(of_open.contains("`chmod go-rwx '/t'`"), "{of_open}");
    }

    #[test]
    fn should_name_the_command_that_mends_a_folder_when_its_mode_or_owner_is_refused() {
        // given
        let at = || PathBuf::from("/a b");

        // when
        let advice = [
            UnsafeLayout::OpenToOthers(at()),
            UnsafeLayout::OwnedByOther(at()),
            UnsafeLayout::UnsafeAncestor(at()),
        ]
        .map(|layout| layout_advice(&layout));

        // then
        let commands = [
            "`chmod go-rwx '/a b'`",
            "`sudo chown \"$USER\" '/a b'`",
            "`chmod go-w '/a b'`",
        ];
        for (advice, command) in advice.iter().zip(commands) {
            assert!(advice.contains(command), "{advice}");
        }
        // another user's folder may be in use: it is taken over only if it is not
        assert!(
            advice[1].contains("if nobody else uses it, `sudo chown"),
            "{advice:?}"
        );
    }
}
