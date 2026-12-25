//! `doctor`'s checks of the host (OPS-01): the installed service, Tart's version, `TART_HOME`,
//! free disk, memory, the operator socket, the App key's reference, sleep settings and the
//! clock. Each says what it observed; one it cannot make is a `warn` that says why, never `ok`.
//!
//! The facts that are not files come through [`Host`], so each judgement is pinned with a fake
//! (`tests/host_checks.rs`). Every answer is about the user `doctor` runs as, which need not be
//! `mayflyd`'s.

use std::ffi::OsString;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mayfly_adapter_github::{
    HttpRequest, Method, ReqwestTransport, Transport as _, Url, parse_http_date,
};
use mayfly_adapter_host::{HostSource as _, Memory, Os, Volume};
use mayfly_adapter_secrets::UriSecretProvider;
use mayfly_adapter_tart::FloorFile;
use mayfly_adapter_tart::config::{NO_AUTO_PRUNE, TART_HOME};
use mayfly_adapter_tart::parse::{self, SUPPORTED_VERSIONS};
use mayfly_adapter_tart::process::runner::{self, Call, Ran, Stdin};
use mayfly_adapter_tart::verify::check_private;
use mayfly_control::secrets::SecretProvider;
use mayfly_domain::SecretRef;

use super::doctor::{Check, Verdict, check};
use crate::config::Config;
use crate::daemon::child_environment;
use crate::guest_launchers::{self, LaunchersError};
use crate::manifest::{self, Manifest};
use crate::paths::{self, PlatformEnv, Whereabouts};
use crate::service::launchctl::{LAUNCHCTL, Launchctl};
use crate::service::{self, NextStart, State, replace_command};
use crate::trusted_file::{self, Fault};

/// How long each program `doctor` runs, the secret and the request may take.
const DEADLINE: Duration = Duration::from_secs(10);

/// The largest clock difference that is nothing to mention: the `Date` header is in whole
/// seconds and the answer takes time.
const CLOCK_TOLERANCE_SECS: u64 = 30;

/// A clock ahead by more than this signs App tokens GitHub takes to be from the future: the
/// daemon dates them this far back.
const CLOCK_AHEAD_SECS: u64 = mayfly_adapter_github::JWT_BACKDATE_SECS;

/// A clock behind by more than this signs App tokens that are already expired.
const CLOCK_BEHIND_SECS: u64 =
    mayfly_adapter_github::JWT_LIFETIME_SECS - mayfly_adapter_github::JWT_BACKDATE_SECS;

/// The size past which the service's log, which nothing rotates, is worth a warning.
pub const LOG_WARNING_BYTES: u64 = 100 << 20;

/// What the host says that no file does.
pub trait Host {
    /// The installed service; `None` on a platform without launchd.
    fn service(&mut self) -> Option<Result<State, String>>;

    /// The service's log and its size in bytes, when there is one.
    fn log(&mut self) -> Option<(PathBuf, u64)>;

    /// The `mayflyd` installed with this `mayfly`, when there is one.
    fn mayflyd(&mut self) -> Option<PathBuf>;

    /// What `tart --version` prints, asked with `home`, mayfly's `TART_HOME`, when it is there.
    ///
    /// # Errors
    /// Why it could not be asked.
    fn tart_version(&mut self, home: Option<&Path>) -> Result<String, String>;

    /// The volume that holds `path`.
    ///
    /// # Errors
    /// Why it could not be read.
    fn volume(&mut self, path: &Path) -> Result<Volume, String>;

    /// The host's memory.
    ///
    /// # Errors
    /// Why it could not be read.
    fn memory(&mut self) -> Result<Memory, String>;

    /// Reads the secret `reference` names and drops it.
    ///
    /// # Errors
    /// The provider's refusal, which names no value.
    fn resolve(&mut self, reference: &SecretRef) -> Result<(), String>;

    /// What `pmset -g custom` prints; `None` on a platform `doctor` cannot read.
    fn sleep_settings(&mut self) -> Option<Result<String, String>>;

    /// The `Date` header `api_url` answers with and the time here when it did, both in
    /// seconds of the Unix epoch.
    ///
    /// # Errors
    /// Why there is no such pair.
    fn clock(&mut self, api_url: &Url) -> Result<(u64, u64), String>;
}

/// What the checks look at.
#[derive(Debug, Clone, Copy)]
pub struct Subject<'a> {
    /// The configuration, when it was given, loads and may be trusted: `doctor` runs nothing
    /// it names otherwise.
    pub config: Option<&'a Config>,
    /// The operator socket looked at.
    pub socket: &'a Path,
    /// The user `doctor` runs as.
    pub euid: u32,
    /// Where the platform's places are.
    pub env: &'a PlatformEnv,
}

/// The checks, in order: `service`, `guest_launchers`, `tart_version`, `tart_home`, `disk`,
/// `memory`, `socket`, `secrets`, `sleep`, `clock`.
pub fn checks(subject: Subject<'_>, host: &mut dyn Host) -> Vec<Check> {
    let config = subject.config;
    let places = config.and_then(|c| {
        paths::resolve(
            c.state_dir.as_deref(),
            c.provider.tart_home.as_deref(),
            paths::defaults(subject.env),
        )
    });
    let tart_home = places.map(|p| p.tart_home);
    let service = host.service();
    let installed = matches!(service, Some(Ok(State::Installed { .. })));
    vec![
        service_check(service, host.log()),
        launchers_check(config, host.mayflyd(), installed, subject.euid),
        // as root, whatever `tart` is first on PATH would run as root
        if subject.euid == 0 {
            unchecked(
                "tart_version",
                "run as root, which would run the `tart` on PATH as root: run doctor as mayflyd's user",
            )
        } else {
            version_check(host.tart_version(tart_home.as_deref()))
        },
        home_check(tart_home.as_deref(), subject.euid),
        disk_check(config, tart_home.as_deref(), host),
        memory_check(config, host),
        socket_check(subject.socket, subject.euid),
        secrets_check(config, subject.euid, host),
        sleep_check(host.sleep_settings()),
        clock_check(config, host),
    ]
}

/// A check that could not be made.
fn unchecked(name: &str, why: impl std::fmt::Display) -> Check {
    check(name, Verdict::Warn, format!("not checked: {why}"))
}

const NO_CONFIG: &str = "no usable --config";

/// The `guest_launchers` check: whether the `mayflyd` installed beside this `mayfly` has the
/// launcher of each guest the configuration and the manifests pin a runner for, judged as it judges
/// them at start. After an upgrade the old daemon runs on, so nothing else says that the new one will
/// not start. What is wrong is judged by [`launchers_finding`]. Pinned by
/// `tests/host_checks.rs::should_fail_when_the_installed_service_lacks_a_launcher`.
fn launchers_check(
    config: Option<&Config>,
    mayflyd: Option<PathBuf>,
    installed: bool,
    euid: u32,
) -> Check {
    let name = "guest_launchers";
    let Some(config) = config else {
        return unchecked(name, NO_CONFIG);
    };
    let Some(mayflyd) = mayflyd else {
        return unchecked(name, "no `mayflyd` beside this `mayfly`");
    };
    let place = match guest_launchers::beside(&mayflyd) {
        Ok(place) => place,
        Err(e) => return unchecked(name, format!("{}: {e}", mayflyd.display())),
    };
    // a manifest that is no regular file is not opened: a FIFO would hold doctor
    let irregular = |path: &Path| std::fs::metadata(path).is_ok_and(|m| !m.is_file());
    let resolved = config
        .images
        .as_ref()
        .filter(|_| !config.pools.iter().any(|p| irregular(&p.image_manifest)))
        .and_then(|images| {
            let read = |path: &Path| Manifest::load_trusted(path, euid);
            manifest::resolve(&config.pools, images, read).ok()
        });
    let Some(resolved) = resolved else {
        return unchecked(name, "the image manifests did not load");
    };
    let launchers = guest_launchers::read(&place, &resolved.runners, euid)
        .and_then(|launchers| guest_launchers::pinned(&launchers, &resolved.manifests));
    match launchers {
        Ok(()) => check(
            name,
            Verdict::Ok,
            format!(
                "{} holds the launcher of each guest a runner is pinned for",
                place.folder.display()
            ),
        ),
        Err(error) => launchers_finding(&error, &mayflyd, installed, euid),
    }
}

/// `error` as the `guest_launchers` check. It is a `fail` only for an installed service, whose plist
/// names no other folder: any other `mayflyd` may be run with `--guest-launchers`. Pinned by
/// `tests::should_only_warn_when_the_launchers_owner_may_be_mayflyds_user`.
fn launchers_finding(error: &LaunchersError, mayflyd: &Path, installed: bool, euid: u32) -> Check {
    let name = "guest_launchers";
    let owner = matches!(
        error,
        LaunchersError::Refused {
            fault: Fault::OwnedByOther { .. },
            ..
        }
    );
    if euid == 0 && owner {
        return check(
            name,
            Verdict::Warn,
            format!(
                "{}, judged for root: run doctor as mayflyd's user",
                error.problem()
            ),
        );
    }
    let verdict = if installed {
        Verdict::Fail
    } else {
        Verdict::Warn
    };
    check(
        name,
        verdict,
        format!(
            "{} would not start unless it is given another folder with --guest-launchers: {}. {}",
            mayflyd.display(),
            error.problem(),
            error.remedy()
        ),
    )
}

fn service_check(state: Option<Result<State, String>>, log: Option<(PathBuf, u64)>) -> Check {
    let name = "service";
    let state = match state {
        None => return unchecked(name, "launchd is macOS only"),
        Some(Err(why)) => return unchecked(name, why),
        Some(Ok(state)) => state,
    };
    let (mut verdict, mut detail) = match state {
        State::NotInstalled => (
            Verdict::Ok,
            "not installed for this user: mayflyd runs only as you start it".to_owned(),
        ),
        State::NotOurs(path) => (
            Verdict::Warn,
            format!(
                "{}: not as `mayfly service install` wrote it",
                path.display()
            ),
        ),
        State::PlistGone { plist, config } => (
            Verdict::Warn,
            format!(
                "installed, but {} is gone: {}",
                plist.display(),
                replace_command(&config)
            ),
        ),
        State::ProgramGone { program, config } => (
            Verdict::Fail,
            format!(
                "the service runs {}, which is not there: {}",
                program.display(),
                replace_command(&config)
            ),
        ),
        State::Installed { loaded, next } => {
            let (verdict, detail) = if loaded {
                (
                    Verdict::Ok,
                    "installed and loaded (whether mayflyd runs is the daemon check)",
                )
            } else {
                (
                    Verdict::Warn,
                    "installed, not loaded: launchd will not start it before the next login",
                )
            };
            match next {
                NextStart::AsInstalled => (verdict, detail.to_owned()),
                NextStart::Untold { config, why } => (
                    Verdict::Warn,
                    format!(
                        "{detail}; {} does not load, so where a restart would run it cannot be told, and it may not start: {why}",
                        config.display()
                    ),
                ),
                NextStart::Moved {
                    config,
                    recorded,
                    configured,
                } => (Verdict::Fail, moved(&config, &recorded, &configured)),
            }
        }
    };
    if let Some((path, bytes)) = log
        && bytes > LOG_WARNING_BYTES
    {
        if verdict == Verdict::Ok {
            verdict = Verdict::Warn;
        }
        detail = format!(
            "{detail}; its log {} is {} MiB and nothing rotates it",
            path.display(),
            bytes >> 20
        );
    }
    check(name, verdict, detail)
}

/// What the next restart does when the configuration has left the installed places, and the
/// ways out.
fn moved(config: &Path, recorded: &[Whereabouts], configured: &Whereabouts) -> String {
    let places = |at: &Whereabouts| {
        format!(
            "state_dir {}, tart_home {}, socket {}",
            at.state_dir.display(),
            at.tart_home.display(),
            at.socket.display()
        )
    };
    let (now, file, replace) = (
        places(configured),
        config.display(),
        replace_command(config),
    );
    match recorded {
        [old] => format!(
            "installed for {}, but {file} now gives {now}: the next restart of the service (a login, a crash, a `kickstart`) starts nothing and it stays stopped. Put the old values back in {file}, or, while the old mayflyd still answers, run `mayfly --socket {} host drain`, wait for `vm list` there to be empty, then `{replace}`",
            places(old),
            trusted_file::shell_quoted(&old.socket),
        ),
        _ => format!(
            "an install was cut short, so more than one place is on record ({}), and {file} gives {now}: a restart may start nothing. Run `{replace}`",
            recorded.iter().map(places).collect::<Vec<_>>().join("; ")
        ),
    }
}

fn version_check(version: Result<String, String>) -> Check {
    let name = "tart_version";
    match version {
        Err(why) => unchecked(name, why),
        Ok(v) if SUPPORTED_VERSIONS.contains(&v.as_str()) => {
            check(name, Verdict::Ok, format!("{v}, a supported version"))
        }
        Ok(v) => check(
            name,
            Verdict::Fail,
            format!(
                "{v} is not supported (this mayfly reads {}): mayflyd creates no VM with it",
                SUPPORTED_VERSIONS.join(", ")
            ),
        ),
    }
}

fn home_check(home: Option<&Path>, euid: u32) -> Check {
    let name = "tart_home";
    let Some(home) = home else {
        return unchecked(name, NO_CONFIG);
    };
    let shown = home.display();
    if let Err(e) = std::fs::symlink_metadata(home) {
        return if e.kind() == std::io::ErrorKind::NotFound {
            check(
                name,
                Verdict::Warn,
                format!("{shown}: not there yet: mayflyd makes it when it starts"),
            )
        } else {
            unchecked(name, format_args!("{shown}: {}", e.kind()))
        };
    }
    // as root, another user's home is as likely the daemon's: see `doctor`'s **Whose user**
    if let Ok(meta) = std::fs::metadata(home)
        && euid == 0
        && meta.uid() != 0
    {
        return unchecked(
            name,
            format_args!(
                "{shown} belongs to uid {}: run doctor as mayflyd's user",
                meta.uid()
            ),
        );
    }
    if let Err(layout) = check_private(home) {
        return check(
            name,
            Verdict::Fail,
            format!(
                "{shown}: not private to uid {euid}, the user doctor runs as: {}",
                crate::paths::layout_advice(&layout)
            ),
        );
    }
    match FloorFile::in_home(home).stored() {
        Ok(Some(_)) => check(
            name,
            Verdict::Ok,
            format!("{shown}: private, with its deployment marker"),
        ),
        Ok(None) => check(
            name,
            Verdict::Warn,
            format!(
                "{shown}: private, without the deployment marker mayflyd writes at its first \
                 session: a mayflyd that has a journal refuses to start so, one that had the \
                 marker enters no session until it reads again (is the disk mounted?), and the \
                 records of bases that are not listed are kept until there is one"
            ),
        ),
        Err(e) => check(name, Verdict::Fail, format!("{shown}: {e}")),
    }
}

const GIB: u64 = 1 << 30;

fn disk_check(config: Option<&Config>, home: Option<&Path>, host: &mut dyn Host) -> Check {
    let name = "disk";
    let (Some(config), Some(home)) = (config, home) else {
        return unchecked(name, NO_CONFIG);
    };
    // the volume TART_HOME is, or will be, on
    let at = home.ancestors().find(|a| a.exists()).unwrap_or(home);
    match host.volume(at) {
        Err(why) => unchecked(name, why),
        Ok(volume) => {
            let reserve = config.host.reserve_disk_bytes();
            let (verdict, note) = if volume.free_bytes < reserve {
                (Verdict::Fail, ": no VM fits")
            } else {
                (Verdict::Ok, "")
            };
            check(
                name,
                verdict,
                format!(
                    "{} GiB free at {}, {} GiB reserved{note}",
                    volume.free_bytes / GIB,
                    at.display(),
                    reserve / GIB
                ),
            )
        }
    }
}

fn memory_check(config: Option<&Config>, host: &mut dyn Host) -> Check {
    let name = "memory";
    let Some(config) = config else {
        return unchecked(name, NO_CONFIG);
    };
    match host.memory() {
        Err(why) => unchecked(name, why),
        Ok(memory) => {
            let reserve = config.host.reserve_memory_bytes().unwrap_or_else(|| {
                (memory.total_bytes / 4).max(mayfly_adapter_host::RESERVE_MEMORY_FLOOR)
            });
            let smallest = config
                .pools
                .iter()
                .map(|p| p.memory_mib << 20)
                .min()
                .unwrap_or(0);
            let (verdict, note) = if reserve.saturating_add(smallest) > memory.total_bytes {
                (Verdict::Fail, ": no pool's VM fits this host")
            } else if memory.available_bytes < reserve {
                (
                    Verdict::Warn,
                    ": less is available now than the reserve (running VMs use memory too)",
                )
            } else {
                (Verdict::Ok, "")
            };
            check(
                name,
                verdict,
                format!(
                    "{} MiB, {} MiB available, {} MiB reserved{note}",
                    memory.total_bytes >> 20,
                    memory.available_bytes >> 20,
                    reserve >> 20
                ),
            )
        }
    }
}

fn socket_check(socket: &Path, euid: u32) -> Check {
    let name = "socket";
    let shown = socket.display();
    let meta = match std::fs::symlink_metadata(socket) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return unchecked(name, format_args!("no socket at {shown}"));
        }
        Err(e) => return unchecked(name, format_args!("{shown}: {}", e.kind())),
    };
    let mode = meta.mode() & 0o7777;
    if !meta.file_type().is_socket() {
        return check(name, Verdict::Fail, format!("{shown}: not a socket"));
    }
    if mode != 0o600 {
        return check(
            name,
            Verdict::Fail,
            format!("{shown}: mode {mode:04o}, not the 0600 mayflyd sets"),
        );
    }
    let directory = socket.parent().unwrap_or(socket);
    let open = std::fs::metadata(directory).map_or(true, |d| d.mode() & 0o077 != 0);
    if open {
        return check(
            name,
            Verdict::Fail,
            format!(
                "{}: the socket's directory is open to others",
                directory.display()
            ),
        );
    }
    check(
        name,
        Verdict::Ok,
        format!(
            "{shown}: 0600 in a private directory, uid {}{}",
            meta.uid(),
            if meta.uid() == euid {
                ""
            } else {
                ", not the user doctor runs as"
            }
        ),
    )
}

fn secrets_check(config: Option<&Config>, euid: u32, host: &mut dyn Host) -> Check {
    let name = "secrets";
    let Some(config) = config else {
        return unchecked(name, NO_CONFIG);
    };
    if euid == 0 {
        return unchecked(
            name,
            "run as root, which reads files mayflyd may not and would run `exec:` commands: run \
             doctor as mayflyd's user",
        );
    }
    let reference = &config.github.private_key;
    match host.resolve(reference) {
        Ok(()) => {
            let ran = if matches!(reference, SecretRef::Exec { .. }) {
                " (doctor ran the command)"
            } else {
                ""
            };
            check(
                name,
                Verdict::Ok,
                format!("github.private_key ({reference}) resolves for uid {euid}{ran}"),
            )
        }
        Err(why) => {
            // doctor's environment is not the daemon's
            let verdict = if matches!(reference, SecretRef::Env { .. }) {
                Verdict::Warn
            } else {
                Verdict::Fail
            };
            check(
                name,
                verdict,
                format!("github.private_key ({reference}) for uid {euid}: {why}"),
            )
        }
    }
}

/// The power sources of `pmset -g custom` under which the host sleeps after some minutes, and
/// whether any `sleep` line was read at all. A line that begins a section ends in `:`.
fn sleeping(text: &str) -> (Vec<String>, bool) {
    let mut section = "this host".to_owned();
    let mut asleep = Vec::new();
    let mut read = false;
    for line in text.lines() {
        let mut words = line.split_whitespace();
        if let Some(name) = line.trim().strip_suffix(':') {
            name.clone_into(&mut section);
        } else if words.next() == Some("sleep")
            && let Some(Ok(minutes)) = words.next().map(str::parse::<u64>)
        {
            read = true;
            if minutes > 0 {
                asleep.push(format!("{section} after {minutes} min"));
            }
        }
    }
    (asleep, read)
}

fn sleep_check(settings: Option<Result<String, String>>) -> Check {
    let name = "sleep";
    match settings {
        None => unchecked(name, "doctor reads sleep settings on macOS only"),
        Some(Err(why)) => unchecked(name, why),
        Some(Ok(text)) => match sleeping(&text) {
            (_, false) => unchecked(name, "no `sleep` setting in what `pmset -g custom` printed"),
            (asleep, true) if asleep.is_empty() => check(
                name,
                Verdict::Ok,
                "the host does not sleep when idle (`pmset`: sleep 0)",
            ),
            (asleep, true) => check(
                name,
                Verdict::Fail,
                format!(
                    "the host sleeps ({}), and no job runs while it does: `sudo pmset -a sleep 0`",
                    asleep.join(", ")
                ),
            ),
        },
    }
}

fn clock_check(config: Option<&Config>, host: &mut dyn Host) -> Check {
    let name = "clock";
    let Some(config) = config else {
        return unchecked(name, NO_CONFIG);
    };
    let (server, here) = match host.clock(&config.github.api_url) {
        Ok(pair) => pair,
        Err(why) => return unchecked(name, why),
    };
    let (by, way, limit) = if here >= server {
        (here - server, "ahead of", CLOCK_AHEAD_SECS)
    } else {
        (server - here, "behind", CLOCK_BEHIND_SECS)
    };
    let verdict = if by <= CLOCK_TOLERANCE_SECS {
        Verdict::Ok
    } else if by <= limit {
        Verdict::Warn
    } else {
        Verdict::Fail
    };
    check(
        name,
        verdict,
        format!(
            "{by}s {way} the `Date` of {}",
            config.github.api_url.host_str().unwrap_or("api_url")
        ),
    )
}

/// [`Host`] as the system answers it.
#[derive(Debug, Clone)]
pub struct SystemHost {
    /// The `tart` found on `PATH`.
    pub tart: Option<PathBuf>,
    /// The environment its child gets, filtered as the daemon filters it.
    pub environment: Vec<(OsString, OsString)>,
    /// The user's home.
    pub home: Option<PathBuf>,
    /// What the default places are read from.
    pub env: PlatformEnv,
    /// The user `doctor` runs as.
    pub euid: u32,
    /// How long each program, the secret and the request may take.
    pub deadline: Duration,
    /// Whether `launchctl` and `pmset` are asked, on macOS. A test says no: it runs neither.
    pub mac_tools: bool,
}

impl SystemHost {
    /// The host for this process's environment.
    #[must_use]
    pub fn from_process(tart: Option<PathBuf>, env: &PlatformEnv, euid: u32) -> Self {
        Self {
            tart,
            environment: child_environment(std::env::vars_os()),
            home: env.home.clone().filter(|h| h.is_absolute()),
            env: env.clone(),
            euid,
            deadline: DEADLINE,
            mac_tools: true,
        }
    }
}

/// Whether `reference` resolves through the provider `provide` makes, which bounds its own
/// command by `deadline`. A file on a mount that hangs is bounded here, a second later. The
/// value is dropped at once. Pinned by
/// `tests::should_give_up_on_a_secret_when_its_provider_never_answers`.
fn resolve_within<P: SecretProvider>(
    provide: impl FnOnce(Duration) -> P,
    reference: &SecretRef,
    deadline: Duration,
) -> Result<(), String> {
    let provider = provide(deadline);
    let bound = deadline + Duration::from_secs(1);
    block(async { tokio::time::timeout(bound, provider.resolve(reference)).await })?
        .map_err(|_| "it did not resolve in time".to_owned())?
        .map(drop)
        .map_err(|e| e.to_string())
}

/// `future` run to its end on a runtime of its own, which is then left without waiting: a name
/// lookup or a file read still under way would hold the runtime's drop past the deadline.
fn block<T>(future: impl Future<Output = T>) -> Result<T, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "no runtime".to_owned())?;
    let out = runtime.block_on(future);
    runtime.shutdown_background();
    Ok(out)
}

/// The stdout of `program args`, when it exits 0.
fn output(
    program: &Path,
    args: &[&str],
    environment: &[(OsString, OsString)],
    deadline: Duration,
) -> Result<Vec<u8>, String> {
    let shown = program.display();
    let ran = block(runner::run(Call {
        program,
        args: args.iter().map(OsString::from).collect(),
        environment,
        deadline,
        output_limit: 64 << 10,
        redact: &[],
        stdin: Stdin::Null,
    }))?;
    match ran {
        Ran::Exited(exited) if exited.code == Some(0) => Ok(exited.stdout),
        Ran::Exited(exited) => Err(format!("`{shown}` failed (exit {:?})", exited.code)),
        Ran::TimedOut => Err(format!("`{shown}` did not end in time")),
        Ran::SpawnFailed(_) => Err(format!("`{shown}` could not be started")),
        Ran::Lost(_) => Err(format!("`{shown}` could not be read")),
    }
}

impl Host for SystemHost {
    fn service(&mut self) -> Option<Result<State, String>> {
        if !self.mac_tools {
            return None;
        }
        if !service::supported() {
            return None;
        }
        Some(match &self.home {
            None => Err("HOME is not set to an absolute path".to_owned()),
            Some(home) => service::inspect(
                home,
                self.euid,
                &self.env,
                &mut Launchctl::new(LAUNCHCTL.into(), self.euid),
            )
            .map_err(|e| e.to_string()),
        })
    }

    fn mayflyd(&mut self) -> Option<PathBuf> {
        let beside = std::env::current_exe().ok()?.with_file_name("mayflyd");
        beside.is_file().then_some(beside)
    }

    fn log(&mut self) -> Option<(PathBuf, u64)> {
        let path = service::log_path(self.home.as_deref()?);
        let bytes = std::fs::metadata(&path).ok()?.len();
        Some((path, bytes))
    }

    fn tart_version(&mut self, home: Option<&Path>) -> Result<String, String> {
        let tart = self.tart.as_deref().ok_or("no `tart` on PATH")?;
        let mut environment = self.environment.clone();
        environment.push((NO_AUTO_PRUNE.into(), "1".into()));
        // never a home Tart would have to make
        if let Some(home) = home.filter(|h| h.is_dir()) {
            environment.push((TART_HOME.into(), home.as_os_str().to_owned()));
        }
        let stdout = output(tart, &["--version"], &environment, self.deadline)?;
        parse::version(&stdout).map_err(|_| "`tart --version` printed no version".to_owned())
    }

    fn volume(&mut self, path: &Path) -> Result<Volume, String> {
        Os::new()
            .volume(path)
            .map_err(|e| format!("the volume could not be read: {e:?}"))
    }

    fn memory(&mut self) -> Result<Memory, String> {
        Os::new()
            .memory()
            .map_err(|e| format!("the memory could not be read: {e:?}"))
    }

    fn resolve(&mut self, reference: &SecretRef) -> Result<(), String> {
        let provide =
            |deadline| UriSecretProvider::from_process(std::slice::from_ref(reference), deadline);
        resolve_within(provide, reference, self.deadline)
    }

    #[cfg(target_os = "macos")]
    fn sleep_settings(&mut self) -> Option<Result<String, String>> {
        if !self.mac_tools {
            return None;
        }
        Some(
            output(
                Path::new("/usr/bin/pmset"),
                &["-g", "custom"],
                &[],
                self.deadline,
            )
            .map(|out| String::from_utf8_lossy(&out).into_owned()),
        )
    }

    #[cfg(not(target_os = "macos"))]
    fn sleep_settings(&mut self) -> Option<Result<String, String>> {
        None
    }

    fn clock(&mut self, api_url: &Url) -> Result<(u64, u64), String> {
        let transport = ReqwestTransport::new().map_err(|_| "no TLS client".to_owned())?;
        let request = HttpRequest {
            method: Method::Get,
            url: api_url.clone(),
            authorization: None,
            headers: Vec::new(),
            body: None,
        };
        let answer =
            block(async { tokio::time::timeout(self.deadline, transport.send(request)).await })?;
        let here = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "the clock is before 1970".to_owned())?
            .as_secs();
        let response = answer
            .map_err(|_| "api_url did not answer in time".to_owned())?
            .map_err(|_| "api_url did not answer".to_owned())?;
        let server = response
            .headers
            .iter()
            .find(|(name, _)| name == "date")
            .and_then(|(_, value)| parse_http_date(value))
            .ok_or("api_url answered without a `Date`")?;
        Ok((server.get() / 1000, here))
    }
}

#[cfg(test)]
mod tests {
    use mayfly_control::secrets::SecretError;
    use mayfly_domain::Secret;

    use super::*;

    /// A provider whose source never answers.
    struct Hung;

    impl SecretProvider for Hung {
        fn resolve(
            &self,
            _reference: &SecretRef,
        ) -> impl Future<Output = Result<Secret<String>, SecretError>> + Send {
            std::future::pending()
        }
    }

    #[test]
    fn should_only_warn_when_the_launchers_owner_may_be_mayflyds_user() {
        // given: a launcher of uid 502, and one its group may write, in an installed service
        let refused = |fault| LaunchersError::Refused {
            path: "/guest/launcher".into(),
            fault,
        };
        let of = |euid| refused(Fault::OwnedByOther { owner: 502, euid });
        let writable = refused(Fault::Writable {
            mode: 0o664,
            sudo: true,
        });
        let found = |error: LaunchersError, euid| {
            launchers_finding(&error, Path::new("/mayflyd"), true, euid)
        };

        // when
        let (root, user) = (found(of(0), 0), found(of(501), 501));
        let writable = found(writable, 0);

        // then: root cannot tell whose user that is, so it names no `chown`
        assert_eq!(root.verdict, Verdict::Warn);
        assert!(
            root.detail
                .ends_with("judged for root: run doctor as mayflyd's user"),
            "{}",
            root.detail
        );
        assert_eq!(user.verdict, Verdict::Fail);
        assert!(user.detail.contains("sudo chown 501"), "{}", user.detail);
        assert_eq!(writable.verdict, Verdict::Fail, "whoever mayflyd's user is");
    }

    #[test]
    fn should_give_up_on_a_secret_when_its_provider_never_answers() {
        // given
        let reference = SecretRef::File {
            path: PathBuf::from("/nowhere"),
        };
        let (done, returned) = std::sync::mpsc::channel();

        // when
        std::thread::spawn(move || {
            let mut given = None;
            let answer = resolve_within(
                |deadline| {
                    given = Some(deadline);
                    Hung
                },
                &reference,
                Duration::from_millis(10),
            );
            done.send((given, answer))
        });
        // a real wait: the thread under test is not on a clock a test can drive
        let answered = returned.recv_timeout(Duration::from_secs(20));

        // then: the provider got the deadline itself, and the whole read a second more
        assert_eq!(
            answered,
            Ok((
                Some(Duration::from_millis(10)),
                Err("it did not resolve in time".to_owned())
            ))
        );
    }

    #[test]
    fn should_wait_ten_seconds_when_the_process_names_no_other_deadline() {
        // given
        let env = PlatformEnv {
            home: Some("/h".into()),
            tmpdir: Some("/t".into()),
            ..PlatformEnv::default()
        };

        // when
        let host = SystemHost::from_process(None, &env, 501);

        // then: the service's places are read from the environment the process was given
        assert_eq!(host.deadline, Duration::from_secs(10));
        assert_eq!(host.env, env);
    }

    #[test]
    fn should_return_at_the_deadline_when_a_blocking_read_is_still_under_way() {
        // given: a blocking task that ends only when this test lets it, as a lookup or a read
        // on a hung mount would
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (done, returned) = std::sync::mpsc::channel();

        // when
        let asking = std::thread::spawn(move || {
            let out = block(async {
                let (started, running) = tokio::sync::oneshot::channel();
                drop(tokio::task::spawn_blocking(move || {
                    let _ = started.send(());
                    held.recv()
                }));
                running.await.is_ok()
            });
            done.send(out)
        });
        // a real wait: the thread under test is not on a clock a test can drive
        let answered = returned.recv_timeout(Duration::from_secs(20));
        drop(release);
        let joined = asking.join();

        // then
        assert_eq!(answered, Ok(Ok(true)));
        assert!(joined.is_ok());
    }
}
