//! `mayfly service install|uninstall` (plan §11, ADR 0031, ADR 0095): the `LaunchAgent` of
//! `--role all` in the user's auto-login session, and its removal.
//!
//! **What install makes**: the plist in `~/Library/LaunchAgents`, its record
//! ([`record_path`]), and the directories of the plist, the record and the log when they were
//! missing. An install cut short between making a directory and writing the record leaves that
//! directory, empty, for no uninstall to claim (the record lives in one of them). It
//! writes no configuration, no state and nothing outside the user's home, and no log rotation
//! rule (ADR 0095: a limitation).
//!
//! **Where the service's daemon can run**: only in the state directory the plist names, which
//! is on record; `mayflyd` refuses a configuration that gives another (ADR 0095 decision 10).
//! An edited `tart_home` starts, and the history of places keeps the former folder listed. The
//! socket may differ: it says only where the daemon answers.
//!
//! **What uninstall removes**: only what the record proves. The plist is removed when its bytes
//! hash to what the record holds, never for its name; a modified or foreign plist is left and
//! said so. The record also names the label and the plist, and is followed only when both are
//! mayfly's own: a renamed label or path brings its own migration. A directory is removed only when the record says install made it and it is empty.
//! State, VMs, images and logs are never touched (the purge is OPS-08's), nor is the daemon's
//! history of the places it used ([`places`]). Pinned by
//! `tests/service.rs`.

pub mod abandonment;
pub mod launchctl;
pub mod places;
pub mod plist;

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use mayfly_adapter_tart::bases::{BaseState, Record as BasesRecord};
use mayfly_adapter_tart::verify::{check_path, check_private};
use mayfly_adapter_tart::{BaseRecords, FloorFile, FloorUnreadable};
use mayfly_domain::{Millis, SecretRef};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::config::LoadError;
use crate::daemon;
use crate::guest_launchers::{self, LaunchersError};
use crate::identity::{HOST_ID_FILE, known_host_id};
use crate::operator::{client, wire};
pub use crate::paths::Whereabouts;
use crate::paths::{self, PlatformEnv, same_places};
use crate::state_dir::{StateDirError, StateDirLock};
use crate::trusted_file;
use abandonment::{LostFolder, Refusal};
use launchctl::{LaunchctlError, Launchd, PAUSE};
use plist::{EXIT_TIMEOUT, LABEL, Plist, Unwritable};

/// The record's version.
const RECORD_VERSION: u32 = 1;

/// How many times a booted-out job is looked at before it is taken to be stuck: past its
/// `ExitTimeOut` and as long again.
const UNLOAD_LOOKS: u128 = 2 * EXIT_TIMEOUT.as_millis() / PAUSE.as_millis();

/// Whether this platform has launchd.
#[cfg(target_os = "macos")]
#[must_use]
pub const fn supported() -> bool {
    true
}

/// Whether this platform has launchd.
#[cfg(not(target_os = "macos"))]
#[must_use]
pub const fn supported() -> bool {
    false
}

fn agents_dir(home: &Path) -> PathBuf {
    home.join("Library").join("LaunchAgents")
}

/// The `LaunchAgent`'s plist under `home`.
#[must_use]
pub fn plist_path(home: &Path) -> PathBuf {
    agents_dir(home).join(format!("{LABEL}.plist"))
}

/// The install record under `home`.
#[must_use]
pub fn record_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("Application Support")
        .join("mayfly")
        .join("service.json")
}

/// The service's log under `home` (ADR 0091 decision 5's place).
#[must_use]
pub fn log_path(home: &Path) -> PathBuf {
    home.join("Library")
        .join("Logs")
        .join("mayfly")
        .join("mayflyd.log")
}

/// What install wrote, kept so uninstall can prove it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The format's version.
    pub v: u32,
    /// The job's label: always [`LABEL`], else the record is refused.
    pub label: String,
    /// The plist: always [`plist_path`], else the record is refused.
    pub plist: PathBuf,
    /// The configuration the job is given.
    pub config: PathBuf,
    /// Every place where a daemon of this service may still have VMs: one, but for while a
    /// replacement is under way or after one was cut short (the table at [`install`]).
    pub daemons: Vec<Whereabouts>,
    /// The SHA-256 (hex) of every plist content install may have left: one, or two while a
    /// replacement is under way.
    pub plist_sha256: Vec<String>,
    /// The programs the plist names.
    pub programs: Vec<PathBuf>,
    /// Whether install made the log's directory.
    pub made_log_dir: bool,
    /// Whether install made the record's directory.
    pub made_record_dir: bool,
    /// Whether install made `LaunchAgents`.
    pub made_agents_dir: bool,
}

/// Who installs, and where.
#[derive(Debug, Clone)]
pub struct Request {
    /// The user's home.
    pub home: PathBuf,
    /// The user's id.
    pub uid: u32,
    /// The configuration, absolute.
    pub config: PathBuf,
    /// The `mayflyd` executable; `mayfly`, the VM shim, must be beside it.
    pub mayflyd: PathBuf,
    /// The `tart` executable.
    pub tart: PathBuf,
    /// Replace an installed, unmodified service that says something else.
    pub replace: bool,
    /// How many times, [`PAUSE`] apart, to look for the daemon after the job is loaded.
    pub start_looks: u32,
    /// Replace although the new daemon would not take over the old one's VMs. A former
    /// `TART_HOME` of the kept state directory that cannot be managed is given up
    /// ([`abandonment`]).
    pub leave_vms: bool,
    /// The folders `--leave-vms=<path or id>` named; none when the flag stood alone.
    pub leave: Vec<String>,
}

/// What a daemon told of itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    /// How many of its attempts have a VM that may exist.
    pub vms: usize,
    /// The host id its `status` names.
    pub host: String,
}

/// Asks the `mayflyd` at a socket what it has ([`ask_vms`]), or says why it cannot be asked.
pub type Vms<'a> = &'a dyn Fn(&Path) -> Result<Told, String>;

/// The host id of the daemon at `socket`, from its `status`, and how many of its attempts have
/// a VM that may exist: `vm list`, without those whose VM vanished. Pinned by
/// `tests/service.rs::should_count_the_vms_that_may_exist_when_the_daemon_lists_them`.
///
/// # Errors
/// Why the daemon could not be asked.
pub fn ask_vms(socket: &Path) -> Result<Told, String> {
    /// The one field of a `status` read here, so that a daemon of another build is understood.
    #[derive(Deserialize)]
    struct Host {
        host: String,
    }
    let Host { host } = asked(socket, &wire::Request::Status, "status")?;
    let list: wire::VmList = asked(socket, &wire::Request::VmList, "list")?;
    Ok(Told {
        vms: list.vms.iter().filter(|vm| vm.desync.is_none()).count(),
        host,
    })
}

/// The answer of the daemon at `socket` to `request`, read as `T`.
fn asked<T: serde::de::DeserializeOwned>(
    socket: &Path,
    request: &wire::Request,
    what: &str,
) -> Result<T, String> {
    let answer = client::request(socket, request).map_err(|e| e.to_string())?;
    if !answer.ok {
        return Err(answer
            .error
            .map_or_else(|| "mayflyd refused".to_owned(), |e| e.message));
    }
    answer
        .result
        .and_then(|v| serde_json::from_value::<T>(v).ok())
        .ok_or_else(|| format!("mayflyd answered a {what} this mayfly cannot read"))
}

/// Refuses to leave VMs that no `mayflyd` would take over. What is guaranteed is only what the
/// daemon answered: a job may take a VM between the answer and the unload, unless the host was
/// drained first.
///
/// `sockets` are where the daemon of one state directory and `TART_HOME`, `daemon`'s, may
/// answer; `daemon`'s socket is the one the refusal names when nothing told. Any of them that
/// lists VMs refuses. An empty list counts only from a daemon that names the host id in the
/// state directory: with more than one socket, what answers need not be that daemon. Pinned by
/// `tests/service.rs::should_believe_an_empty_list_only_when_it_is_from_the_host_of_the_state_directory`.
fn nothing_left_behind(
    daemon: &Whereabouts,
    sockets: &[&Whereabouts],
    config: &Path,
    vms: Vms,
) -> Result<(), ServiceError> {
    let answers: Vec<_> = sockets.iter().map(|at| (*at, vms(&at.socket))).collect();
    let most = answers
        .iter()
        .filter_map(|(at, told)| told.as_ref().ok().map(|told| (told.vms, *at)))
        .max_by_key(|(count, _)| *count);
    if let Some((count, at)) = most.filter(|(count, _)| *count > 0) {
        return Err(ServiceError::VmsRunning {
            count,
            at: Box::new(at.clone()),
        });
    }
    let host = known_host_id(&daemon.state_dir)
        .ok()
        .flatten()
        .map(|host| host.to_string());
    if answers
        .iter()
        .any(|(_, told)| matches!(told, Ok(told) if Some(&told.host) == host.as_ref()))
    {
        return Ok(());
    }
    let answered = answers.iter().any(|(_, told)| told.is_ok());
    let why = match (host, answered) {
        (None, true) => Some(format!(
            "{} is missing or does not read, so what answered cannot be told to be this daemon",
            daemon.state_dir.join(HOST_ID_FILE).display()
        )),
        _ => answers.into_iter().find_map(|(_, told)| told.err()),
    };
    Err(ServiceError::VmsUnknown {
        why: why.unwrap_or_else(|| {
            "what answered is not the host of the state directory, by its host-id".to_owned()
        }),
        at: Box::new(daemon.clone()),
        config: config.to_path_buf(),
    })
}

/// What install did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installed {
    /// Written and loaded.
    New,
    /// Replaced and loaded again.
    Replaced,
    /// The same service was installed: nothing written, loaded if it was not.
    Unchanged,
}

/// What install did, and what it saw afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    /// What was written.
    pub installed: Installed,
    /// Whether a `mayflyd` answered on the socket before the looks ran out.
    pub answered: bool,
    /// The state directory the service uses.
    pub state_dir: PathBuf,
    /// The operator socket looked at.
    pub socket: PathBuf,
    /// The folders this command gave up.
    pub given_up: Vec<LostFolder>,
    /// The former folders a replacement that changed no place found it cannot manage: said,
    /// not refused.
    pub unmanaged: Vec<LostFolder>,
}

/// What uninstall did. `left` is a half-written plist of an install that was cut short, which
/// cannot be proven to be mayfly's and so stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Uninstalled {
    /// No record and no plist: nothing to remove.
    Nothing,
    /// The service was unloaded and its files removed.
    Removed {
        /// The file left, if any.
        left: Option<PathBuf>,
    },
    /// The plist was already gone; the record was removed. `loaded` says whether a job of the
    /// label is still loaded, which mayfly leaves: it cannot prove the job is its own.
    RecordOnly {
        /// Whether launchd still holds a job of the label.
        loaded: bool,
        /// The label.
        label: String,
        /// The file left, if any.
        left: Option<PathBuf>,
    },
}

/// Why `service` refused or failed.
#[derive(Debug)]
pub enum ServiceError {
    /// Run as root: the service is one user's agent, and mayflyd runs as no root (plan §13).
    Root,
    /// The configuration is one `mayflyd` would refuse.
    Config(LoadError),
    /// A daemon has VMs, which would be left with nothing managing them.
    VmsRunning {
        /// How many.
        count: usize,
        /// The daemon's places.
        at: Box<Whereabouts>,
    },
    /// The configured `tart_home` has no epoch floor beside recorded bases: `mayflyd` would
    /// refuse to start there.
    NoFloor {
        /// The floor file that is missing.
        floor: PathBuf,
        /// What of mayfly's the base registry holds.
        evidence: String,
        /// The `tart_home` installed now, when it is another.
        before: Option<PathBuf>,
    },
    /// The floor at the configured `tart_home` does not read: `mayflyd` would not start.
    FloorUnreadable(FloorUnreadable),
    /// A replacement moves `state_dir` while a base is being built or deleted by the daemon
    /// there: the next one has no record of it, and would leave its VM running.
    BaseBeingBuilt {
        /// The base.
        name: String,
        /// The places of the daemon that builds it.
        at: Box<Whereabouts>,
    },
    /// A replacement moves `state_dir`, and the record of bases of the daemon there does not
    /// read, so it cannot be said that none is being built or deleted.
    BaseRecordUnread {
        /// The record, or the directory that does not list.
        record: PathBuf,
        /// The places of the daemon whose record it is.
        at: Box<Whereabouts>,
    },
    /// A replacement moves `tart_home` while a base is unfinished in a record that does not say
    /// which folder it is in: a daemon on the new folder would look for it there and forget it.
    UnnamedBaseUnfinished {
        /// The base.
        name: String,
        /// The `tart_home` installed.
        old: PathBuf,
    },
    /// The history of places could not be written for the former folder, after every check had
    /// passed; the running service is as it was.
    FormerFolderNotListed {
        /// The `tart_home` installed.
        old: PathBuf,
        /// Why.
        why: String,
    },
    /// `tart_home` names a folder with the id of the one in use that is not it, or cannot be
    /// told to be it.
    NotRenamed {
        /// The `tart_home` installed.
        old: PathBuf,
        /// The one configured.
        new: PathBuf,
        /// Which of the cases.
        how: places::Renamed,
    },
    /// A daemon could not be asked about its VMs.
    VmsUnknown {
        /// Why.
        why: String,
        /// The daemon's places.
        at: Box<Whereabouts>,
        /// The configuration it was installed with.
        config: PathBuf,
    },
    /// A replacement that moves `tart_home` while the former folder is there, and `mayflyd`
    /// could not go on managing what is in it: it does not read, or the history of places lists
    /// another folder at its path. Pinned by
    /// `tests/service.rs::should_refuse_the_replacement_when_the_former_tart_folder_does_not_read`
    /// and `should_refuse_the_replacement_when_another_folder_took_the_former_ones_path`.
    FormerFolderLost {
        /// The `tart_home` installed.
        old: PathBuf,
        /// What keeps it from being managed.
        why: String,
    },
    /// Former folders cannot be managed, and nothing was said about giving them up.
    FoldersLost {
        /// Them.
        folders: Vec<LostFolder>,
        /// The configuration asked for.
        config: PathBuf,
    },
    /// The history of places does not read, so what the command would leave is not known.
    HistoryUnread {
        /// Why.
        why: String,
    },
    /// Nothing is given up.
    NotGivenUp {
        /// Why.
        why: Box<Refusal>,
        /// The configuration asked for.
        config: PathBuf,
    },
    /// A process holds the state directory, so nothing about its folders can be settled.
    StateHeld(StateDirError),
    /// The history of places could not be written.
    MarkNotWritten {
        /// Why.
        why: String,
    },
    /// Another `service` command is at work for this user.
    Busy,
    /// An `env:` secret reference: the service's environment holds no secret.
    EnvironmentSecret,
    /// The operator socket would be where this shell's environment says, not under the state
    /// directory.
    SocketFromEnvironment {
        /// The socket the environment gives.
        socket: PathBuf,
        /// The configuration that names no `state_dir`.
        config: PathBuf,
    },
    /// A directory the daemon could not use.
    Directory {
        /// The directory.
        path: PathBuf,
        /// What is wrong.
        why: String,
    },
    /// A program the plist would name is not an executable file.
    NotAProgram(PathBuf),
    /// `mayflyd` would refuse to start: it has no launcher for a guest it is to run.
    Launchers(LaunchersError),
    /// A path the plist cannot carry.
    Unwritable(Unwritable),
    /// A plist mayfly did not write is in the way.
    Foreign(PathBuf),
    /// The plist is not as install wrote it.
    Modified(PathBuf),
    /// The installed service says something else; `--replace` writes over it.
    Differs {
        /// The plist.
        plist: PathBuf,
        /// The configuration asked for.
        config: PathBuf,
    },
    /// A `mayflyd` that is not this service holds the state directory.
    AlreadyRuns(PathBuf),
    /// The operator socket's path does not fit a socket address.
    SocketTooLong(PathBuf),
    /// The record names a label or a plist that is not this mayfly's.
    OtherRecord(PathBuf),
    /// The new service is in place, but its record still names the old places too.
    RecordNotSettled {
        /// What failed.
        error: Box<ServiceError>,
        /// Whether launchd loaded the new plist.
        loaded: bool,
    },
    /// The record belongs to another user.
    RecordOwner {
        /// The record.
        path: PathBuf,
        /// Its owner.
        owner: u32,
    },
    /// A replacement failed after the old service was unloaded.
    Unloaded {
        /// What failed.
        error: Box<ServiceError>,
        /// Whether launchd loaded the plist again.
        restored: bool,
    },
    /// A job of the label is loaded and its plist is not there.
    LoadedElsewhere(u32),
    /// The record does not read, or is from a newer build.
    BadRecord(PathBuf),
    /// `bootout` was asked and the job was not seen gone; nothing was removed.
    StillLoaded {
        /// Why.
        why: String,
        /// The plist.
        plist: PathBuf,
    },
    /// Written, but launchd did not load it.
    NotStarted(LaunchctlError),
    /// launchd could not be asked.
    Launchctl(LaunchctlError),
    /// A file operation failed.
    Io {
        /// The path.
        path: PathBuf,
        /// Why.
        error: io::Error,
    },
}

/// Where the refusals send their reader.
const RUNBOOK: &str = "https://github.com/pzmi/mayfly/blob/main/doc/runbook.md";

impl ServiceError {
    /// The exit code: the configuration's for a configuration refusal, else 1.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        match self {
            Self::Config(e) => e.exit_code(),
            Self::EnvironmentSecret
            | Self::SocketTooLong(_)
            | Self::SocketFromEnvironment { .. } => crate::exit_code::CONFIG_INVALID,
            Self::StateHeld(e) => e.exit_code(),
            _ => crate::exit_code::FAILED,
        }
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Root => f.write_str(
                "run as the user mayflyd runs as, not as root or through sudo: the service is that user's LaunchAgent",
            ),
            Self::Config(e) => e.fmt(f),
            Self::VmsRunning { count, at } => {
                let socket = trusted_file::shell_quoted(&at.socket);
                write!(
                    f,
                    "{count} VM(s) may be running under the mayflyd of state_dir {}, and nothing would manage or remove them: run `mayfly --socket {socket} host drain`, wait until `mayfly --socket {socket} vm list` is empty, then try again. A quarantined VM stays listed until you resolve it: `mayfly --socket {socket} quarantine list`, then `mayfly --socket {socket} quarantine resolve <attempt> --delete|--release`; one resolved with --keep stays listed, and so can one that vanished. For what stays listed, pass --leave-vms to go on and leave it",
                    at.state_dir.display()
                )
            }
            Self::VmsUnknown { why, at, config } => write!(
                f,
                "the mayflyd of state_dir {state} could not be asked about its VMs ({why}), so some may be running. If it is not running: put state_dir {state} and tart_home {} back in {}, run `{}`, then `launchctl kickstart gui/$(id -u)/{LABEL}`, then `mayfly --socket {} host drain`. If that install is refused like this too, naming another state_dir, neither daemon answers and putting values back will not end it: run it with --leave-vms. --leave-vms goes on without asking: whatever VMs run under a mayflyd that does not answer are left running, and nothing manages or removes them",
                at.tart_home.display(),
                config.display(),
                replace_command(config),
                trusted_file::shell_quoted(&at.socket),
                state = at.state_dir.display(),
            ),
            Self::FormerFolderLost { old, why } => write!(
                f,
                "`tart_home` changes from {}, and mayfly could not go on managing what is in that folder: {why}. Fix that, then install again, or put `tart_home` back. Nothing was changed",
                old.display()
            ),
            Self::FoldersLost { folders, config } => {
                f.write_str("mayfly cannot manage every former Tart folder.")?;
                folders.iter().try_for_each(|folder| {
                    describe(f, folder)?;
                    if folder.unread {
                        return f.write_str(" Fix that, then install again.");
                    }
                    if let Some(at) = folder.path() {
                        write!(
                            f,
                            " If the folder still exists somewhere: mount its volume or move it back to {}, then install again.",
                            at.display()
                        )?;
                        if let Some(volume) = abandonment::unmounted_volume(at) {
                            write!(f, " The volume {} is not mounted.", volume.display())?;
                        }
                    }
                    let flag = if folders.len() > 1 {
                        format!("--leave-vms={}", folder.id)
                    } else {
                        "--leave-vms".to_owned()
                    };
                    write!(
                        f,
                        " If it is gone for good: `mayfly --config {} service install --replace {flag}`. mayfly will never look into that folder again. {} Each is recorded as lost, never as deleted. One that still runs keeps running, uses memory mayfly no longer counts, and is yours to delete with `tart`. This cannot be undone.",
                        trusted_file::shell_quoted(config),
                        on_record(folder),
                    )
                })?;
                f.write_str(" Nothing was changed")
            }
            Self::NotGivenUp { why, config } => not_given_up(f, why, config),
            Self::HistoryUnread { why } => write!(
                f,
                "nothing was changed: the history of places does not read: {why}. Fix that, then run the command again"
            ),
            Self::StateHeld(error) => write!(
                f,
                "nothing was given up: {error}. Stop that process, then run the command again. Nothing was changed"
            ),
            Self::MarkNotWritten { why } => {
                write!(f, "nothing was given up: the history of places was not written: {why}")
            }
            Self::Busy => f.write_str(
                "another `mayfly service` command is at work for this user: wait for it to end",
            ),
            Self::EnvironmentSecret => f.write_str(
                "github.private_key: an `env:` reference cannot be used by the service, whose environment holds no secret: use `keychain:`, `file:` or `exec:`",
            ),
            Self::SocketFromEnvironment { socket, config } => write!(
                f,
                "the operator socket would be {}, a place taken from this shell's environment (TMPDIR, when the path under the state directory is too long), which launchd need not give the service: name a `state_dir` in {} whose path is short enough for its mayfly.sock, then install",
                socket.display(),
                config.display()
            ),
            Self::Directory { path, why } => {
                write!(f, "{}: mayflyd could not use this directory: {why}", path.display())
            }
            Self::NotAProgram(path) => {
                write!(f, "{}: not an executable file", path.display())
            }
            Self::Launchers(e) => e.fmt(f),
            Self::Unwritable(Unwritable(path)) => write!(
                f,
                "{path:?}: a launchd property list, or its PATH, cannot carry this path"
            ),
            Self::Foreign(path) => write!(
                f,
                "{}: there is a file here that `mayfly service install` did not write; it is left as it is: move it away yourself",
                path.display()
            ),
            Self::Modified(path) => write!(
                f,
                "{}: not as `mayfly service install` wrote it; it is left as it is: move it away yourself",
                path.display()
            ),
            Self::Differs { plist, config } => write!(
                f,
                "{}: another service is installed (another configuration, program, state directory, TART_HOME or socket): to write over it, which restarts mayflyd: {}",
                plist.display(),
                replace_command(config)
            ),
            Self::NoFloor {
                floor,
                evidence,
                before,
            } => write!(
                f,
                "{} is not there, though this host shows mayfly's earlier work ({evidence}), so mayflyd would refuse to start: did `[provider] tart_home` change{}, or is its disk not mounted? To move the folder, follow \"Moving the Tart folder\" in https://github.com/pzmi/mayfly/blob/main/doc/runbook.md. Nothing was changed",
                floor.display(),
                before.as_ref().map_or_else(String::new, |before| format!(
                    " from {}",
                    before.display()
                ))
            ),
            Self::FloorUnreadable(e) => write!(f, "{e}. Nothing was changed"),
            Self::BaseBeingBuilt { name, at } => write!(
                f,
                "the base {name} is being built or deleted by the mayflyd of state_dir {}, and its VM may run; a mayflyd with another state_dir has no record of it and would leave it. Wait until `TART_HOME={} tart list` shows nothing running and the base is finished, then install. If mayflyd is not running, put state_dir back and start it: it settles the base. --leave-vms goes on and leaves it. Nothing was changed",
                at.state_dir.display(),
                trusted_file::shell_quoted(&at.tart_home),
            ),
            Self::BaseRecordUnread { record, at } => write!(
                f,
                "{} does not read, so it cannot be said that the mayflyd of state_dir {} has no base being built or deleted, and a mayflyd with another state_dir would leave one. Make it readable (\"the image listing keeps failing\" in the runbook), or put state_dir back. --leave-vms goes on and leaves what is there. Nothing was changed",
                record.display(),
                at.state_dir.display(),
            ),
            Self::UnnamedBaseUnfinished { name, old } => write!(
                f,
                "the base {name} is unfinished, in a record that does not say which Tart folder it is in, so a mayflyd on another tart_home would forget it and leave its VM. Start the service once on the old folder first: put `tart_home` back to {}, run `launchctl kickstart -k gui/$(id -u)/{LABEL}`, wait until `mayfly status` answers, then edit `tart_home` again. Nothing was changed",
                old.display()
            ),
            Self::FormerFolderNotListed { old, why } => write!(
                f,
                "the former `tart_home` {} could not be listed in the history of places: {why}. Fix that, then install again. The running service was not touched",
                old.display()
            ),
            Self::NotRenamed { old, new, how } => {
                let (old, new) = (old.display(), new.display());
                match how {
                    places::Renamed::Moved => write!(
                        f,
                        "{new} is the folder mayflyd used; another folder is at {old}: move that one away"
                    )?,
                    places::Renamed::CopyBeside => write!(
                        f,
                        "{new} is a copy; the folder mayflyd used is still at {old}"
                    )?,
                    places::Renamed::BothUnknown => f.write_str(
                        "the configured `tart_home` and the one installed hold one home id, and it cannot be told which folder mayflyd used",
                    )?,
                    places::Renamed::OtherDevice => write!(
                        f,
                        "{new} has the id and inode of the folder used at {old} on another device number, as a disk may after a restart or a new mount: move it back to {old}, put `tart_home` back, run `service install` (mayflyd starts there and records the number), then follow \"Moving the Tart folder\" in {RUNBOOK}"
                    )?,
                    _ => write!(
                        f,
                        "{new} is a copy of the folder mayflyd used at {old}, not that folder renamed: move the folder itself, or if it is deleted for good see \"Moving the Tart folder\" in {RUNBOOK}"
                    )?,
                }
                f.write_str(". Nothing was changed")
            }
            Self::AlreadyRuns(state) => write!(
                f,
                "{}: a mayflyd already runs on this state directory and is not this service: stop it, then install",
                state.display()
            ),
            Self::SocketTooLong(path) => write!(
                f,
                "state_dir: the operator socket {} is longer than {} bytes, the most a socket address holds: name a shorter state_dir",
                path.display(),
                paths::SOCKET_PATH_MAX
            ),
            Self::OtherRecord(path) => write!(
                f,
                "{}: the install record names another label or plist than this mayfly's ({LABEL}): nothing was changed; unload and remove that service yourself, then this record",
                path.display()
            ),
            Self::RecordNotSettled { error, loaded } => write!(
                f,
                "the new service is in place and {}, but its record could not be settled and still names the old state directory too, so a later command may ask for --leave-vms: {error}",
                if *loaded { "loaded" } else { "NOT loaded" }
            ),
            Self::RecordOwner { path, owner } => write!(
                f,
                "{}: the install record belongs to uid {owner}: run this as that user, without sudo",
                path.display()
            ),
            Self::Unloaded { error, restored: true } => write!(
                f,
                "{error}; the service had been unloaded and launchd has loaded it again (it starts only if its configuration still gives the places it was installed for)"
            ),
            Self::Unloaded { error, restored: false } => write!(
                f,
                "{error}; the service had been unloaded and is NOT loaded now: run the command again"
            ),
            Self::LoadedElsewhere(uid) => write!(
                f,
                "launchd already holds a job named {LABEL} whose plist is not in place: unload it with `launchctl bootout gui/{uid}/{LABEL}`"
            ),
            Self::BadRecord(path) => write!(
                f,
                "{}: the install record does not read (or a newer mayfly wrote it): nothing was changed",
                path.display()
            ),
            Self::StillLoaded { why, plist } => write!(
                f,
                "launchd was asked to unload the service and it was not seen gone, so it may be stopped, or still stopping: {why}. Nothing was removed. `launchctl print gui/$(id -u)/{LABEL}` says whether launchd still holds it: if it does, `launchctl kickstart gui/$(id -u)/{LABEL}` starts it; if not, `launchctl bootstrap gui/$(id -u) {}` does. Or run this command again",
                trusted_file::shell_quoted(plist)
            ),
            Self::NotStarted(e) => write!(
                f,
                "the service is written but launchd did not load it, so it is not running: {e}; it needs this user logged in at the screen, and not disabled (`launchctl enable`); run install again, or uninstall"
            ),
            Self::Launchctl(e) => e.fmt(f),
            Self::Io { path, error } => write!(f, "{}: {error}", path.display()),
        }
    }
}

impl std::error::Error for ServiceError {}

/// The command that writes the service anew for `config`, ready to paste.
#[must_use]
pub fn replace_command(config: &Path) -> String {
    format!(
        "mayfly --config {} service install --replace",
        trusted_file::shell_quoted(config)
    )
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> ServiceError + '_ {
    |error| ServiceError::Io {
        path: path.to_path_buf(),
        error,
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// What is at the plist's path.
enum Found {
    Nothing,
    /// A regular file, by its hash.
    File(String),
    Other,
}

fn found(path: &Path) -> Result<Found, ServiceError> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Found::Nothing),
        Err(e) => Err(io_error(path)(e)),
        Ok(meta) if !meta.is_file() => Ok(Found::Other),
        Ok(_) => fs::read(path)
            .map(|bytes| Found::File(hex_sha256(&bytes)))
            .map_err(io_error(path)),
    }
}

/// The record under `home`; `None` when there is none. A record someone else may have written
/// proves nothing and is refused.
fn read_record(home: &Path, uid: u32) -> Result<Option<Record>, ServiceError> {
    let path = record_path(home);
    let bad = || ServiceError::BadRecord(path.clone());
    let (mut file, fault) = match trusted_file::open(&path, uid) {
        Ok(opened) => opened,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(&path)(e)),
    };
    match fault {
        Some(trusted_file::Fault::OwnedByOther { owner, .. }) => {
            return Err(ServiceError::RecordOwner { path, owner });
        }
        Some(_) => return Err(bad()),
        None => {}
    }
    let mut text = String::new();
    io::Read::read_to_string(&mut file, &mut text).map_err(io_error(&path))?;
    let record = serde_json::from_str::<Record>(&text)
        .ok()
        .filter(|r| r.v == RECORD_VERSION)
        .ok_or_else(bad)?;
    // a record is never followed to another job or file than mayfly's own; a later rename of
    // either brings its own migration
    if record.label != LABEL || record.plist != plist_path(home) {
        return Err(ServiceError::OtherRecord(path));
    }
    Ok(Some(record))
}

/// Where a file is staged before it takes `path`: never a name launchd would load.
fn staging(path: &Path) -> PathBuf {
    path.with_extension("mayfly-new")
}

/// Writes `bytes` to a new file at `path`'s staging place and returns it. It writes over
/// nothing.
fn staged(path: &Path, bytes: &[u8], mode: u32) -> Result<PathBuf, ServiceError> {
    let temp = staging(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&temp)
        .map_err(io_error(&temp))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(io_error(&temp))?;
    Ok(temp)
}

fn remove_if_there(path: &Path) -> Result<(), ServiceError> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(io_error(path)(e)),
        _ => Ok(()),
    }
}

/// Removes a plist left staged by an install cut short, when the record proves its content;
/// returns it when it is there and unproven. Pinned by
/// `tests/service.rs::should_remove_a_staged_plist_only_when_the_record_proves_it`.
fn clear_staged(plist: &Path, record: Option<&Record>) -> Result<Option<PathBuf>, ServiceError> {
    let temp = staging(plist);
    Ok(match found(&temp)? {
        Found::Nothing => None,
        Found::File(hash) if record.is_some_and(|r| r.plist_sha256.contains(&hash)) => {
            remove_if_there(&temp)?;
            None
        }
        Found::File(_) | Found::Other => Some(temp),
    })
}

fn write_record(home: &Path, record: &Record) -> Result<(), ServiceError> {
    let path = record_path(home);
    let bytes =
        serde_json::to_vec_pretty(record).map_err(|e| io_error(&path)(io::Error::other(e)))?;
    // in mayfly's own directory, under mayfly's own name
    remove_if_there(&staging(&path))?;
    let temp = staged(&path, &bytes, 0o600)?;
    fs::rename(&temp, &path).map_err(io_error(&path))
}

/// Makes `dir` and its missing parents, `dir` with `mode`; `true` when `dir` was missing.
fn make_dir(dir: &Path, mode: u32) -> Result<bool, ServiceError> {
    if fs::symlink_metadata(dir).is_ok() {
        return Ok(false);
    }
    DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(dir)
        .map_err(io_error(dir))?;
    Ok(true)
}

/// Whether `mayflyd`, run by this user, could use `dir` as one of its private directories: it
/// is private already, or missing and below a directory this user may write. Nothing is made.
fn usable(dir: &Path) -> Result<(), ServiceError> {
    let refused = |why: String| ServiceError::Directory {
        path: dir.to_path_buf(),
        why,
    };
    if fs::symlink_metadata(dir).is_ok() {
        return check_private(dir).map_err(|e| refused(paths::layout_advice(&e)));
    }
    check_path(dir).map_err(|e| refused(paths::layout_advice(&e)))?;
    let above = dir
        .ancestors()
        .find(|a| a.exists())
        .unwrap_or_else(|| Path::new("/"));
    rustix::fs::access(above, rustix::fs::Access::WRITE_OK).map_err(|_| {
        refused(format!(
            "it is missing and this user cannot create it: `sudo install -d -m 0700 -o \"$USER\" {}`",
            trusted_file::shell_quoted(dir)
        ))
    })
}

fn program(path: &Path) -> Result<(), ServiceError> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path)
        .ok()
        .filter(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .map(drop)
        .ok_or_else(|| ServiceError::NotAProgram(path.to_path_buf()))
}

/// What `request` would install, and where its daemon would be.
struct Plan {
    text: String,
    programs: Vec<PathBuf>,
    places: Whereabouts,
}

/// What `request` would install, once what can be told without starting the daemon is in
/// order: the configuration as `mayflyd` loads it for this user, a `state_dir` and
/// `TART_HOME` it can use, a socket path that fits and does not come from the environment, no
/// `env:` secret, the programs there, and the launchers for the guests where the service will look:
/// its plist names no other folder, so one given to `mayflyd --guest-launchers` in a terminal does not
/// count. Pinned by `tests/service.rs::should_keep_the_old_service_when_the_new_files_lack_a_launcher`.
/// The App key, GitHub, the journal and the metrics port are only a start's to judge.
fn preflight(request: &Request, env: &PlatformEnv) -> Result<Plan, ServiceError> {
    if request.uid == 0 {
        return Err(ServiceError::Root);
    }
    let loaded =
        daemon::load_as(&request.config, env, request.uid).map_err(ServiceError::Config)?;
    if matches!(loaded.config.github.private_key, SecretRef::Env { .. }) {
        return Err(ServiceError::EnvironmentSecret);
    }
    usable(&loaded.places.state_dir)?;
    let places = paths::whereabouts(loaded.config.state_dir.as_deref(), &loaded.places, env);
    if !paths::fits(&places.socket) {
        return Err(ServiceError::SocketTooLong(places.socket));
    }
    // no `state_dir` named and the default too long, or in a runtime directory: the job's
    // environment need not give the same place, and `mayflyd` would refuse it for ever
    if places.socket != places.state_dir.join(paths::SOCKET) {
        return Err(ServiceError::SocketFromEnvironment {
            socket: places.socket,
            config: request.config.clone(),
        });
    }
    // a missing TART_HOME below a usable state directory is mayflyd's to make
    let home = &loaded.places.tart_home;
    if fs::symlink_metadata(home).is_ok() || !home.starts_with(&loaded.places.state_dir) {
        usable(home)?;
    }
    let shim = request.mayflyd.with_file_name("mayfly");
    let programs = vec![request.mayflyd.clone(), shim, request.tart.clone()];
    programs.iter().try_for_each(|p| program(p))?;
    guest_launchers::beside(&request.mayflyd)
        .map_err(|source| LaunchersError::Io {
            path: request.mayflyd.clone(),
            source,
        })
        .and_then(|place| guest_launchers::read(&place, &loaded.images.runners, request.uid))
        .and_then(|launchers| guest_launchers::pinned(&launchers, &loaded.manifests))
        .map_err(ServiceError::Launchers)?;
    let text = Plist {
        mayflyd: request.mayflyd.clone(),
        config: request.config.clone(),
        tart: request.tart.clone(),
        log: log_path(&request.home),
        installed: places.clone(),
    }
    .render()
    .map_err(ServiceError::Unwritable)?;
    Ok(Plan {
        text,
        programs,
        places,
    })
}

/// Unloads the job of the proven `plist` and waits until launchd no longer holds it, looking
/// for the whole bound whatever `bootout` answered: a job that is still going may make it fail
/// with "Operation now in progress". Its error is reported only if the job stays.
fn unload(launchd: &mut dyn Launchd, plist: &Path) -> Result<(), ServiceError> {
    // a job that was not loaded fails here, which the first look settles
    let asked = launchd.bootout(plist);
    let unsure = |why: String| ServiceError::StillLoaded {
        why,
        plist: plist.to_path_buf(),
    };
    for _ in 0..UNLOAD_LOOKS {
        match launchd.loaded(LABEL) {
            Ok(false) => return Ok(()),
            Ok(true) => launchd.pause(),
            Err(e) => return Err(unsure(e.to_string())),
        }
    }
    Err(unsure(asked.err().map_or_else(
        || {
            format!(
                "it was still loaded {}s after `bootout`",
                2 * EXIT_TIMEOUT.as_secs()
            )
        },
        |e| e.to_string(),
    )))
}

/// Loads the job and looks for a daemon answering on the plan's socket.
fn start(
    launchd: &mut dyn Launchd,
    plist: &Path,
    socket: &Path,
    looks: u32,
) -> Result<bool, ServiceError> {
    launchd.bootstrap(plist).map_err(ServiceError::NotStarted)?;
    Ok(answers(launchd, socket, looks))
}

fn answers(launchd: &mut dyn Launchd, socket: &Path, looks: u32) -> bool {
    (0..looks).any(|look| {
        if look > 0 {
            launchd.pause();
        }
        UnixStream::connect(socket).is_ok()
    })
}

fn describe(f: &mut std::fmt::Formatter<'_>, folder: &LostFolder) -> std::fmt::Result {
    write!(
        f,
        "\n{} (id {}): {}.",
        folder.shown(),
        folder.id,
        folder.why
    )?;
    if folder.before.is_empty() {
        return Ok(());
    }
    write!(
        f,
        " Given up with it before, and left alone already: {}.",
        folder.before.join(", ")
    )
}

fn on_record(folder: &LostFolder) -> String {
    let names = folder.names();
    if names.is_empty() {
        "No VM is on record there.".to_owned()
    } else {
        format!(
            "{}: {}.",
            match names.len() {
                1 => "This VM is on record there".to_owned(),
                many => format!("These {many} VMs are on record there"),
            },
            names.join(", ")
        )
    }
}

fn not_given_up(f: &mut std::fmt::Formatter<'_>, why: &Refusal, config: &Path) -> std::fmt::Result {
    let command = format!(
        "mayfly --config {} service install --replace",
        trusted_file::shell_quoted(config)
    );
    match why {
        Refusal::FolderStillThere { at } => write!(
            f,
            "nothing was given up: {} reads, so what is in it can be managed: run `{command}`",
            at.display()
        ),
        Refusal::FolderHoldsItsVms { at, vms } => write!(
            f,
            "nothing was given up: {} is not the folder on record and holds VMs on record for it: {}. Delete them with `tart` and run again, or restore its `mayfly-home-id` from a backup",
            at.display(),
            vms.join(", ")
        ),
        Refusal::FolderUnread { at, why } => write!(
            f,
            "nothing was given up: {} is there and cannot be read: {why}. Fix that, then run again",
            at.display()
        ),
        Refusal::BaseRecordUnread { record } => write!(
            f,
            "nothing was given up: {} does not read, so the VMs cannot be named. Fix its mode or owner, or restore it, then run again",
            record.display()
        ),
        Refusal::SameIdInAFormerFolder { other } => write!(
            f,
            "nothing was given up: {} carries the id of that folder. Set `tart_home` to it and run `{command}`",
            other.display()
        ),
        Refusal::UnnamedRecord { record } => write!(
            f,
            "nothing was given up: {} names no folder and holds VMs, which may be in any of them. Start the service once on the folder they are in",
            record.display()
        ),
        Refusal::SeveralLost { folders } => {
            f.write_str("nothing was given up: more than one folder cannot be managed, and one of them may only be unmounted. Name each to give up:")?;
            folders.iter().try_for_each(|folder| {
                describe(f, folder)?;
                write!(
                    f,
                    " {} `{command} --leave-vms={}`",
                    on_record(folder),
                    folder.id
                )
            })
        }
        Refusal::Changed => f.write_str(
            "nothing was given up: the folders that cannot be managed changed while the service was stopped. Run the command again",
        ),
        Refusal::NoSuchFolder { named } => write!(
            f,
            "nothing was given up: {named} is no folder that cannot be managed. `{command}` names those"
        ),
    }
}

/// Gives up the folders asked for, with the old job unloaded: both of the state directory's
/// locks are held from the last checks and the reading of the disk until the history is
/// replaced and durable, so no daemon clones or records in between, and are released before the
/// service is loaded again. Pinned by
/// `tests/service.rs::should_give_nothing_up_when_a_daemon_started_between_the_unload_and_the_mark`.
fn mark(
    request: &Request,
    new: &Whereabouts,
    installed: &[Whereabouts],
    giving: &[LostFolder],
) -> Result<Vec<LostFolder>, ServiceError> {
    let _control = StateDirLock::acquire(&new.state_dir).map_err(ServiceError::StateHeld)?;
    let _data = StateDirLock::acquire_data(&new.state_dir).map_err(ServiceError::StateHeld)?;
    let not_written = |why: String| ServiceError::MarkNotWritten { why };
    let history =
        places::read(&request.home, request.uid).map_err(|e| not_written(e.to_string()))?;
    let folders = abandonment::chosen(
        new,
        installed,
        history.as_ref(),
        request.uid,
        &request.leave,
    )
    .map_err(|why| ServiceError::NotGivenUp {
        why: Box::new(why),
        config: request.config.clone(),
    })?;
    // only what the command looked at before it stopped the service is given up
    let looked_at = |folder: &LostFolder| {
        giving
            .iter()
            .any(|seen| seen.id == folder.id && seen.location == folder.location)
    };
    if !folders.iter().all(looked_at) {
        return Err(ServiceError::NotGivenUp {
            why: Box::new(Refusal::Changed),
            config: request.config.clone(),
        });
    }
    let Some(host) = known_host_id(&new.state_dir).map_err(|e| not_written(e.to_string()))? else {
        return Ok(Vec::new());
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
    let abandoned: Vec<places::Abandoned<'_>> = folders
        .iter()
        .filter(|folder| !folder.again)
        .map(|folder| places::Abandoned {
            id: &folder.id,
            tart_home: folder.path(),
            vms: &folder.vms,
        })
        .collect();
    if !abandoned.is_empty() {
        places::abandon(
            &request.home,
            request.uid,
            new,
            &host.to_string(),
            &abandoned,
            Millis::new(now),
        )
        .map_err(|e| not_written(e.to_string()))?;
    }
    Ok(folders)
}

/// Refuses when the daemon of any recorded state directory and `TART_HOME`, other than
/// `kept`'s, has VMs or cannot be asked. It is asked on every socket on record for the two and
/// on `configured`'s, when the configuration still gives them and another socket: a daemon
/// restarted after such an edit answers there. Pinned by
/// `tests/service.rs::should_ask_the_configured_socket_when_only_the_socket_moved`.
fn none_abandoned(
    daemons: &[Whereabouts],
    kept: Option<&Whereabouts>,
    configured: Option<&Whereabouts>,
    config: &Path,
    vms: Vms,
    excuse: &dyn Fn(&Whereabouts, ServiceError) -> Result<(), ServiceError>,
) -> Result<(), ServiceError> {
    daemons
        .iter()
        .enumerate()
        .filter(|(at, daemon)| {
            !kept.is_some_and(|kept| same_places(kept, daemon))
                && !daemons[..*at].iter().any(|seen| same_places(seen, daemon))
        })
        .try_for_each(|(_, daemon)| {
            let mut sockets: Vec<&Whereabouts> = Vec::new();
            for at in daemons.iter().chain(configured) {
                if same_places(at, daemon) && sockets.iter().all(|seen| seen.socket != at.socket) {
                    sockets.push(at);
                }
            }
            // the daemon an install would start again serves the configured socket
            let named = configured
                .filter(|at| same_places(at, daemon))
                .unwrap_or(daemon);
            nothing_left_behind(named, &sockets, config, vms).or_else(|error| excuse(daemon, error))
        })
}

/// Holds off every other `service` command of this user until it is dropped, so that two at
/// once cannot take each other's staged files or records. The lock is on the home directory
/// itself: it is there before anything else is, and nothing is left behind. Pinned by
/// `tests/service.rs::should_refuse_both_commands_when_another_is_at_work`.
struct Alone(fs::File);

impl Alone {
    fn lock(home: &Path) -> Result<Self, ServiceError> {
        let dir = fs::File::open(home).map_err(io_error(home))?;
        match dir.try_lock() {
            Ok(()) => Ok(Self(dir)),
            Err(fs::TryLockError::WouldBlock) => Err(ServiceError::Busy),
            Err(fs::TryLockError::Error(e)) => Err(io_error(home)(e)),
        }
    }
}

impl Drop for Alone {
    /// Unlocked by name: a child being started at this moment holds the file open until its
    /// `exec`, which closing alone would leave locked.
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Refuses a plist whose bytes are no longer `expected`: it was looked at before the unload,
/// which can take long.
fn still(plist: &Path, expected: &str) -> Result<(), ServiceError> {
    match found(plist)? {
        Found::File(hash) if hash == expected => Ok(()),
        _ => Err(ServiceError::Modified(plist.to_path_buf())),
    }
}

/// Links `temp` to `plist` and drops the staged name. The plist is placed once the link is
/// made: a staged name that stays is no failure, which would take away the record of a plist
/// that launchd will load; a later command removes it, the record proving it. Pinned by
/// `tests::should_count_the_plist_as_placed_when_the_staged_name_cannot_be_removed`.
fn link(
    temp: &Path,
    plist: &Path,
    unstage: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    fs::hard_link(temp, plist).map(|()| drop(unstage(temp)))
}

/// Puts the new plist at `plist`. A replacement renames over the old one; a first install links,
/// which unlike a rename never writes over a file that appeared meanwhile.
fn place(temp: &Path, plist: &Path, replacing: bool) -> Result<(), ServiceError> {
    let placed = if replacing {
        fs::rename(temp, plist)
    } else {
        link(temp, plist, |staged| fs::remove_file(staged))
    };
    placed.map_err(io_error(plist))
}

/// Steps 3 and 4 of [`install`]: the old job unloaded and `temp` put at `plist`, whose bytes
/// hashed to `existing`; `None` for a first install.
fn swap(
    temp: &Path,
    plist: &Path,
    existing: Option<&str>,
    loaded: bool,
    launchd: &mut dyn Launchd,
    unloaded: &mut dyn FnMut() -> Result<(), ServiceError>,
) -> Result<(), ServiceError> {
    if loaded {
        unload(launchd, plist)?;
    }
    unloaded()
        .and_then(|()| existing.map_or(Ok(()), |hash| still(plist, hash)))
        .and_then(|()| place(temp, plist, existing.is_some()))
        .map_err(|error| {
            if !loaded {
                return error;
            }
            // a plist someone changed is not loaded again: it is no longer ours
            let ours = !matches!(error, ServiceError::Modified(_));
            ServiceError::Unloaded {
                restored: ours && launchd.bootstrap(plist).is_ok(),
                error: Box::new(error),
            }
        })
}

/// Whether something is at `tart_home`, readable or not: a link counts, whatever it leads to.
fn is_there(tart_home: &Path) -> bool {
    !matches!(
        fs::symlink_metadata(tart_home),
        Err(e) if e.kind() == io::ErrorKind::NotFound
    )
}

/// The recorded places whose `tart_home` alone differs from `new`'s and is still there: their
/// daemon's VMs and bases are the next one's to manage.
fn former_folders<'a>(new: &Whereabouts, old: Option<&'a Record>) -> Vec<&'a Whereabouts> {
    old.into_iter()
        .flat_map(|record| &record.daemons)
        .filter(|daemon| {
            daemon.state_dir == new.state_dir
                && daemon.tart_home != new.tart_home
                && is_there(&daemon.tart_home)
        })
        .collect()
}

/// Whether a `mayflyd` started elsewhere would go on managing what is in the folder of
/// `former`: it reads, and the history of places lists it or can. A state directory with no
/// host id has run no daemon, so nothing there is mayfly's. Nothing is written; the host to
/// list the folder for is returned. Pinned by
/// `tests/service.rs::should_refuse_the_replacement_when_the_former_tart_folder_does_not_read`.
fn manageable(home: &Path, uid: u32, former: &Whereabouts) -> Result<Option<String>, String> {
    let folder = &former.tart_home;
    let unreadable = |at: &Path, e: io::Error| format!("{} cannot be read ({e})", at.display());
    fs::read_dir(folder).map_err(|e| unreadable(folder, e))?;
    let vms = folder.join("vms");
    if let Err(e) = fs::read_dir(&vms) {
        // a link to a disk that is not mounted is not found, but it is there
        let none = matches!(
            fs::symlink_metadata(&vms),
            Err(m) if m.kind() == io::ErrorKind::NotFound
        );
        if !none {
            return Err(unreadable(&vms, e));
        }
    }
    let Some(host) = known_host_id(&former.state_dir).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let host = host.to_string();
    places::check_former(home, uid, former, &host).map_err(|e| e.to_string())?;
    Ok(Some(host))
}

/// The name of a base `record` has half made or half deleted, whose VM may run.
fn unfinished(record: BasesRecord) -> Option<String> {
    record.bases.into_iter().find_map(|(name, entry)| {
        matches!(
            entry.state,
            BaseState::Cloning
                | BaseState::Customizing
                | BaseState::Verifying
                | BaseState::Retiring
        )
        .then_some(name)
    })
}

/// Refuses to leave a base being built or deleted by the daemon of a state directory that the
/// new one does not take over: its VM is in no attempt, so no answer about VMs counts it, and
/// only that directory's records name it. A record that does not read may hold one. A daemon
/// whose folder is gone takes its build with it. Pinned by
/// `tests/service.rs::should_refuse_to_move_the_state_directory_when_a_base_is_being_built` and
/// `should_refuse_to_move_the_state_directory_when_a_base_record_does_not_read`.
fn none_being_built(new: &Whereabouts, old: Option<&Record>) -> Result<(), ServiceError> {
    let left = old
        .into_iter()
        .flat_map(|record| &record.daemons)
        .filter(|daemon| daemon.state_dir != new.state_dir && is_there(&daemon.tart_home));
    for daemon in left {
        let images = daemon.state_dir.join("images");
        let unread = |record: &Path| ServiceError::BaseRecordUnread {
            record: record.to_path_buf(),
            at: Box::new(daemon.clone()),
        };
        let in_use = images.join("bases.json");
        let aside = BaseRecords::open(in_use.clone())
            .others()
            .map_err(|_| unread(&images))?;
        for path in std::iter::once(in_use).chain(aside.into_iter().map(|(_, path)| path)) {
            let record = BaseRecords::open(path.clone())
                .read()
                .map_err(|_| unread(&path))?;
            if let Some(name) = unfinished(record) {
                return Err(ServiceError::BaseBeingBuilt {
                    name,
                    at: Box::new(daemon.clone()),
                });
            }
        }
    }
    Ok(())
}

/// Refuses to move `tart_home` while a base is unfinished in a record that does not name its
/// folder, as one written by a build that kept no history: the next daemon takes such a record
/// for the new folder's. Pinned by
/// `tests/service.rs::should_refuse_the_replacement_when_an_unfinished_base_names_no_folder`.
fn none_unnamed(former: &Whereabouts) -> Result<(), ServiceError> {
    let in_use = former.state_dir.join("images").join("bases.json");
    let Ok(record) = BaseRecords::open(in_use).read() else {
        return Ok(());
    };
    if record.home.is_none()
        && let Some(name) = unfinished(record)
    {
        return Err(ServiceError::UnnamedBaseUnfinished {
            name,
            old: former.tart_home.clone(),
        });
    }
    Ok(())
}

/// Refuses, before the running daemon is touched, places where the new one would refuse to start
/// for want of its epoch floor (ADR 0026), as after an edit of `tart_home`: missing beside
/// recorded bases, or one that does not read. Pinned by
/// `tests/service.rs::should_leave_the_daemon_running_when_the_new_tart_home_has_no_floor` and
/// `should_leave_the_daemon_running_when_the_floor_does_not_read`.
fn has_floor(
    new: &Whereabouts,
    old: Option<&Record>,
    history: Option<&places::History>,
) -> Result<(), ServiceError> {
    let floor = FloorFile::in_home(&new.tart_home);
    match floor.stored() {
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {}
        Err(error) => return Err(ServiceError::FloorUnreadable(error)),
    }
    let bases = BaseRecords::open(new.state_dir.join("images").join("bases.json"));
    let host = known_host_id(&new.state_dir)
        .ok()
        .flatten()
        .map(|host| host.to_string());
    let Some(evidence) = daemon::recorded_bases(
        &bases,
        &new.tart_home,
        history,
        &new.state_dir,
        host.as_deref(),
    ) else {
        return Ok(());
    };
    Err(ServiceError::NoFloor {
        floor: floor.path().to_path_buf(),
        evidence,
        before: old
            .and_then(|record| record.daemons.last())
            .map(|daemon| daemon.tart_home.clone())
            .filter(|before| *before != new.tart_home),
    })
}

/// `mayfly service install`. Nothing is written when the configuration, a program, a
/// directory or the socket path is one `mayflyd` would refuse, or a `mayflyd` that is not this
/// service holds the state directory; and nothing that is there is written over unless it is
/// this command's own, unmodified, and `replace` was asked.
///
/// It is a replacement when the plist would change, or when the state directory, `TART_HOME`
/// or socket are not the ones the record holds, which an edit of the configuration alone
/// does. A replacement restarts the daemon. The next one adopts the VMs of the state directory
/// and `TART_HOME` it keeps, whatever its socket; a daemon of any other recorded ones is asked
/// first, and its VMs or its silence refuse the command, unless `leave_vms`. One whose
/// `TART_HOME` alone changes refuses nothing while the former folder is there, reads and can be
/// listed, unless a base in it is unfinished in a record that does not name its folder: the
/// next daemon goes on managing what is in it, running jobs included
/// (`tests/service.rs::should_replace_without_a_drain_when_the_former_tart_folder_is_there`).
///
/// The plist gives `mayflyd` the places it was installed for, and `mayflyd` starts nothing when
/// its configuration gives another state directory (`daemon::DaemonError::Moved`). So a daemon
/// of this service runs only in a state directory the record holds. One started with another
/// `TART_HOME` notes it in the history of places ([`places`]) and keeps the former one listed.
///
/// The order, what a restart of the job would do, and what the record holds, so that a failure
/// or a crash after any step leaves every place that may have VMs on record:
///
/// | step | plist on disk: where its daemon can run | record's places | if it fails |
/// |:--|:--|:--|:--|
/// | 1 write the record | old: old places or nowhere | old and new | nothing changed |
/// | 2 stage the new plist | old | old and new | old record written back |
/// | 3 unload the old job | old | old and new | old record written back; says the job may be stopped |
/// | 4 put the new plist in place | old | old and new | old job loaded, old record written back |
/// | 5 settle the record | new: new places or nowhere | new | goes on to 6, then says so |
/// | 6 load the new job | new | new | says it is not loaded |
///
/// A first install has no old plist or record: a failure at 1, 2 or 4 leaves nothing behind.
/// Pinned by `tests/service.rs`, a test for each row and crash point, but for row 2's own
/// failure, which nothing can force for root and which takes rows 3 and 4's way out.
///
/// # Errors
/// [`ServiceError`].
pub fn install(
    request: &Request,
    env: &PlatformEnv,
    launchd: &mut dyn Launchd,
    vms: Vms,
) -> Result<Done, ServiceError> {
    let plan = preflight(request, env)?;
    let home = &request.home;
    let _alone = Alone::lock(home)?;
    let plist = plist_path(home);
    let wanted = hex_sha256(plan.text.as_bytes());
    let new = plan.places.clone();
    let old = read_record(home, request.uid)?;
    let existing = match found(&plist)? {
        Found::Nothing => None,
        Found::Other => return Err(ServiceError::Foreign(plist)),
        Found::File(hash) => match &old {
            None => return Err(ServiceError::Foreign(plist)),
            Some(record) if !record.plist_sha256.contains(&hash) => {
                return Err(ServiceError::Modified(plist));
            }
            Some(_) => Some(hash),
        },
    };
    let loaded = launchd.loaded(LABEL).map_err(ServiceError::Launchctl)?;
    if existing.is_none() && loaded {
        return Err(ServiceError::LoadedElsewhere(request.uid));
    }
    let done = |installed, answered, given_up, unmanaged| Done {
        unmanaged,
        installed,
        answered,
        state_dir: new.state_dir.clone(),
        socket: new.socket.clone(),
        given_up,
    };
    let moved = old
        .as_ref()
        .is_some_and(|record| record.daemons.iter().any(|daemon| *daemon != new));
    let installed_places = old
        .as_ref()
        .map_or(&[][..], |record| record.daemons.as_slice());
    // read once, and before anything is touched
    let history = places::read(home, request.uid)
        .map_err(|e| ServiceError::HistoryUnread { why: e.to_string() })?;
    let mut unmanaged = Vec::new();
    let refused = |why| ServiceError::NotGivenUp {
        why: Box::new(why),
        config: request.config.clone(),
    };
    // what is asked to be given up, or what would have to be: before anything is touched
    let giving = if request.replace {
        let history = history.as_ref();
        if request.leave_vms {
            abandonment::chosen(&new, installed_places, history, request.uid, &request.leave)
                .map_err(refused)?
        } else {
            let folders =
                abandonment::lost(&new, installed_places, history, request.uid).map_err(refused)?;
            // the places stay: an upgrade goes through, and says what is missing
            if !moved {
                unmanaged = folders;
            } else if folders
                .iter()
                // one that is there and does not read is refused below, with what to fix;
                // one the new folder holds every VM of is for the checks below too
                .any(|folder| !folder.unread && !folder.held_by_new)
            {
                return Err(ServiceError::FoldersLost {
                    folders,
                    config: request.config.clone(),
                });
            }
            Vec::new()
        }
    } else {
        Vec::new()
    };
    if existing.as_ref() == Some(&wanted) && !moved && giving.is_empty() {
        let answered = if loaded {
            answers(launchd, &new.socket, request.start_looks)
        } else {
            if StateDirLock::held(&new.state_dir) {
                return Err(ServiceError::AlreadyRuns(new.state_dir));
            }
            start(launchd, &plist, &new.socket, request.start_looks)?
        };
        return Ok(done(Installed::Unchanged, answered, Vec::new(), unmanaged));
    }
    if (existing.is_some() || moved) && !request.replace {
        return Err(ServiceError::Differs {
            plist,
            config: request.config.clone(),
        });
    }
    if !loaded && StateDirLock::held(&new.state_dir) {
        return Err(ServiceError::AlreadyRuns(new.state_dir));
    }
    if let Some(record) = &old
        && !request.leave_vms
    {
        // a daemon that cannot be asked leaves nothing behind when its `TART_HOME` is the new
        // one, renamed
        let excuse = |old: &Whereabouts, error: ServiceError| {
            let moved = old.state_dir == new.state_dir && old.tart_home != new.tart_home;
            // a folder given up leaves nothing to ask about
            if matches!(error, ServiceError::VmsUnknown { .. })
                && history.as_ref().is_some_and(|history| {
                    places::given_up_at(history, &old.state_dir, &old.tart_home, request.uid)
                })
            {
                return Ok(());
            }
            let how = match (&error, &history) {
                (ServiceError::VmsUnknown { .. }, Some(history)) if moved => places::renamed(
                    history,
                    request.uid,
                    &old.state_dir,
                    &old.tart_home,
                    &new.tart_home,
                ),
                _ => places::Renamed::Unrelated,
            };
            match how {
                places::Renamed::Same => Ok(()),
                // the folder it had is there: the new daemon goes on managing what is in it,
                // if the checks below let it
                places::Renamed::Unrelated if moved && is_there(&old.tart_home) => Ok(()),
                places::Renamed::Unrelated => Err(error),
                how => Err(ServiceError::NotRenamed {
                    old: old.tart_home.clone(),
                    new: new.tart_home.clone(),
                    how,
                }),
            }
        };
        none_abandoned(
            &record.daemons,
            Some(&new),
            None,
            &record.config,
            vms,
            &excuse,
        )?;
    }
    has_floor(&new, old.as_ref(), history.as_ref())?;
    // every check that can refuse comes before anything is written
    let mut former = Vec::new();
    if !request.leave_vms {
        none_being_built(&new, old.as_ref())?;
    }
    // a folder that is kept is listed, whatever else is given up
    if !request.leave_vms || !giving.is_empty() {
        let folders = former_folders(&new, old.as_ref());
        for folder in &folders {
            let left = giving
                .iter()
                .any(|lost| lost.path() == Some(&folder.tart_home))
                || history.as_ref().is_some_and(|history| {
                    places::given_up_at(history, &folder.state_dir, &folder.tart_home, request.uid)
                });
            if left {
                continue;
            }
            match manageable(home, request.uid, folder) {
                Ok(host) => former.extend(host.map(|host| (*folder, host))),
                // left as the operator asked
                Err(_) if request.leave_vms => {}
                Err(why) => {
                    return Err(ServiceError::FormerFolderLost {
                        old: folder.tart_home.clone(),
                        why,
                    });
                }
            }
        }
        if !request.leave_vms
            && let Some(last) = folders.last()
        {
            none_unnamed(last)?;
        }
    }
    if let Some(temp) = clear_staged(&plist, old.as_ref())? {
        return Err(ServiceError::Foreign(temp));
    }
    let record_file = record_path(home);
    let record_dir = record_file.parent().unwrap_or(home);
    let log = log_path(home);
    let made_record_dir = make_dir(record_dir, 0o700)?;
    let made_log_dir = make_dir(log.parent().unwrap_or(home), 0o700)?;
    let made_agents_dir = make_dir(&agents_dir(home), 0o755)?;
    for (folder, host) in former {
        places::note_former(home, request.uid, folder, &host).map_err(|e| {
            ServiceError::FormerFolderNotListed {
                old: folder.tart_home.clone(),
                why: e.to_string(),
            }
        })?;
    }
    let before = |made: fn(&Record) -> bool| old.as_ref().is_some_and(made);
    let mut daemons = old
        .as_ref()
        .map_or_else(Vec::new, |record| record.daemons.clone());
    if !daemons.contains(&new) {
        daemons.push(new.clone());
    }
    let mut record = Record {
        v: RECORD_VERSION,
        label: LABEL.to_owned(),
        plist: plist.clone(),
        config: request.config.clone(),
        daemons,
        plist_sha256: existing.iter().cloned().chain([wanted.clone()]).collect(),
        programs: plan.programs.clone(),
        made_log_dir: made_log_dir || before(|r| r.made_log_dir),
        made_record_dir: made_record_dir || before(|r| r.made_record_dir),
        made_agents_dir: made_agents_dir || before(|r| r.made_agents_dir),
    };
    // a failure before the new plist is in place: say what was true before. Either write
    // failing leaves more on record than there is, which only refuses more
    let undo = |record: &Record| match &old {
        Some(old) => drop(write_record(home, old)),
        None => drop(forget(home, record)),
    };
    // 1: the record first: whatever is left of an interrupted install is provably ours
    if let Err(error) = write_record(home, &record) {
        undo(&record);
        return Err(error);
    }
    // 2 to 4
    let mut given_up = Vec::new();
    let mut give_up = || {
        if giving.is_empty() {
            return Ok(());
        }
        given_up = mark(request, &new, installed_places, &giving)?;
        Ok(())
    };
    let swapped = staged(&plist, plan.text.as_bytes(), 0o644).and_then(|temp| {
        let placed = swap(
            &temp,
            &plist,
            existing.as_deref(),
            loaded,
            launchd,
            &mut give_up,
        );
        if placed.is_err() {
            // ours, as this call made it
            let _ = fs::remove_file(&temp);
        }
        placed
    });
    if let Err(error) = swapped {
        undo(&record);
        return Err(error);
    }
    // 5: the places left behind were asked, or given up, before the unload
    record.daemons = vec![new.clone()];
    record.plist_sha256 = vec![wanted];
    let settled = write_record(home, &record);
    // 6
    let started = start(launchd, &plist, &new.socket, request.start_looks);
    if let Err(error) = settled {
        return Err(ServiceError::RecordNotSettled {
            error: Box::new(error),
            loaded: started.is_ok(),
        });
    }
    let installed = if existing.is_some() {
        Installed::Replaced
    } else {
        Installed::New
    };
    Ok(done(installed, started?, given_up, unmanaged))
}

fn remove_if_empty(dir: &Path) -> Result<(), ServiceError> {
    match fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(io_error(dir)(e)),
    }
}

fn forget(home: &Path, record: &Record) -> Result<(), ServiceError> {
    let path = record_path(home);
    remove_if_there(&staging(&path))?;
    remove_if_there(&path)?;
    let log = log_path(home);
    for (made, dir) in [
        (record.made_agents_dir, record.plist.parent()),
        (record.made_log_dir, log.parent()),
        (record.made_record_dir, path.parent()),
    ] {
        if made && let Some(dir) = dir {
            remove_if_empty(dir)?;
        }
    }
    Ok(())
}

/// `mayfly service uninstall`: unloads and removes what [`install`] made and nothing else (see
/// the module's doc). The daemon gets launchd's `SIGTERM`, which leaves its VMs running and
/// nothing to manage them, so before it unloads, it refuses when the daemon answers that it has
/// VMs, or cannot be asked, unless `leave_vms`. A job may take a VM between that answer and the
/// unload, unless the host was drained first. Pinned by `tests/service.rs`.
///
/// # Errors
/// [`ServiceError`].
pub fn uninstall(
    home: &Path,
    uid: u32,
    env: &PlatformEnv,
    leave_vms: bool,
    launchd: &mut dyn Launchd,
    vms: Vms,
) -> Result<Uninstalled, ServiceError> {
    if uid == 0 {
        return Err(ServiceError::Root);
    }
    let _alone = Alone::lock(home)?;
    let Some(record) = read_record(home, uid)? else {
        let plist = plist_path(home);
        return match found(&plist)? {
            Found::Nothing => Ok(Uninstalled::Nothing),
            Found::File(_) | Found::Other => Err(ServiceError::Foreign(plist)),
        };
    };
    let plist = &record.plist;
    let none_left = || {
        let configured = configured(&record, uid, env).ok();
        none_abandoned(
            &record.daemons,
            None,
            configured.as_ref(),
            &record.config,
            vms,
            &|_, error| Err(error),
        )
    };
    match found(plist)? {
        Found::Nothing => {
            if !leave_vms {
                none_left()?;
            }
            let loaded = launchd.loaded(LABEL).map_err(ServiceError::Launchctl)?;
            let left = clear_staged(plist, Some(&record))?;
            forget(home, &record)?;
            Ok(Uninstalled::RecordOnly {
                loaded,
                label: record.label,
                left,
            })
        }
        Found::File(hash) if record.plist_sha256.contains(&hash) => {
            if !leave_vms {
                none_left()?;
            }
            unload(launchd, plist)?;
            match found(plist)? {
                Found::Nothing => {}
                Found::File(hash) if record.plist_sha256.contains(&hash) => {
                    remove_if_there(plist)?;
                }
                Found::File(_) | Found::Other => {
                    return Err(ServiceError::Unloaded {
                        error: Box::new(ServiceError::Modified(plist.clone())),
                        restored: false,
                    });
                }
            }
            let left = clear_staged(plist, Some(&record))?;
            forget(home, &record)?;
            Ok(Uninstalled::Removed { left })
        }
        Found::File(_) | Found::Other => Err(ServiceError::Modified(plist.clone())),
    }
}

/// What `doctor` can say of the installed service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Neither a record nor a plist.
    NotInstalled,
    /// A plist there that install did not write, or changed since.
    NotOurs(PathBuf),
    /// A record without its plist.
    PlistGone {
        /// Where it was.
        plist: PathBuf,
        /// The configuration it named.
        config: PathBuf,
    },
    /// The plist is as written and names a program that is not there.
    ProgramGone {
        /// The program.
        program: PathBuf,
        /// The configuration it is given.
        config: PathBuf,
    },
    /// As written; `loaded` is `launchctl print`'s answer.
    Installed {
        /// Whether launchd holds the job.
        loaded: bool,
        /// Where a restart of the job would run its daemon.
        next: NextStart,
    },
}

/// The places on record against the ones the installed configuration gives now, which is what
/// `mayflyd` compares when the job starts again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextStart {
    /// The configuration gives the state directory on record; `mayflyd` starts in another
    /// `TART_HOME` too.
    AsInstalled,
    /// It gives others.
    Moved {
        /// The configuration the job is given.
        config: PathBuf,
        /// The places on record: more than one after an install cut short.
        recorded: Vec<Whereabouts>,
        /// What the configuration gives.
        configured: Box<Whereabouts>,
    },
    /// The configuration does not load (refused, missing or unreadable), so the places cannot
    /// be told.
    Untold {
        /// The configuration.
        config: PathBuf,
        /// Why.
        why: String,
    },
}

/// The places the installed configuration gives now.
fn configured(record: &Record, uid: u32, env: &PlatformEnv) -> Result<Whereabouts, LoadError> {
    daemon::load_as(&record.config, env, uid)
        .map(|loaded| paths::whereabouts(loaded.config.state_dir.as_deref(), &loaded.places, env))
}

fn next_start(record: &Record, uid: u32, env: &PlatformEnv) -> NextStart {
    let config = record.config.clone();
    match configured(record, uid, env) {
        Err(e) => NextStart::Untold {
            config,
            why: e.to_string(),
        },
        Ok(configured) => {
            if record
                .daemons
                .iter()
                .all(|daemon| daemon.state_dir == configured.state_dir)
            {
                NextStart::AsInstalled
            } else {
                NextStart::Moved {
                    config,
                    recorded: record.daemons.clone(),
                    configured: Box::new(configured),
                }
            }
        }
    }
}

/// The operator sockets the installed service under `home` is on record for; none when there
/// is no record that can be trusted.
#[must_use]
pub fn installed_sockets(home: &Path, uid: u32) -> Vec<PathBuf> {
    read_record(home, uid)
        .ok()
        .flatten()
        .map_or_else(Vec::new, |record| {
            record.daemons.into_iter().map(|d| d.socket).collect()
        })
}

/// The installed service under `home`, read only; it asks no daemon.
///
/// # Errors
/// [`ServiceError`] when it cannot be told.
pub fn inspect(
    home: &Path,
    uid: u32,
    env: &PlatformEnv,
    launchd: &mut dyn Launchd,
) -> Result<State, ServiceError> {
    let Some(record) = read_record(home, uid)? else {
        let plist = plist_path(home);
        return Ok(match found(&plist)? {
            Found::Nothing => State::NotInstalled,
            Found::File(_) | Found::Other => State::NotOurs(plist),
        });
    };
    Ok(match found(&record.plist)? {
        Found::Nothing => State::PlistGone {
            plist: record.plist,
            config: record.config,
        },
        Found::File(hash) if record.plist_sha256.contains(&hash) => {
            match record.programs.iter().find(|p| program(p).is_err()) {
                Some(gone) => State::ProgramGone {
                    program: gone.clone(),
                    config: record.config.clone(),
                },
                None => State::Installed {
                    loaded: launchd.loaded(LABEL).map_err(ServiceError::Launchctl)?,
                    next: next_start(&record, uid, env),
                },
            }
        }
        Found::File(_) | Found::Other => State::NotOurs(record.plist),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_count_the_plist_as_placed_when_the_staged_name_cannot_be_removed() {
        // given
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let (temp, plist) = (dir.path().join("staged"), dir.path().join("plist"));
        fs::write(&temp, "the plist").unwrap_or_else(|e| panic!("{e}"));

        // when
        let placed = link(&temp, &plist, |_| {
            Err(io::ErrorKind::PermissionDenied.into())
        });

        // then
        assert!(placed.is_ok(), "{placed:?}");
        assert_eq!(
            fs::read_to_string(&plist).ok().as_deref(),
            Some("the plist")
        );
    }
}
