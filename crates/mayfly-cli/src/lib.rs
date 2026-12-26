//! `mayfly-cli` (shared plane): Binaries `mayflyd` (the daemon) and `mayfly` (the operator CLI).
//!
//! The binaries parse and delegate to composition; nothing here decides anything. `mayfly`'s
//! operator commands (RT-03) go to `mayflyd` over its socket (`mayfly_composition::operator`);
//! [`render`] prints their answers for a person.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

use mayfly_composition::daemon::{DaemonError, Options};
use mayfly_composition::image_init::Asked;
pub use mayfly_composition::image_init::TESTED_RUNNER;
use mayfly_composition::operator::doctor::{SocketFrom, Verdict};
use mayfly_composition::operator::host_checks::{Host, SystemHost};
use mayfly_composition::operator::wire::{Failure, QuarantineResolution, Request};
use mayfly_composition::operator::{self, client, client::ClientError};
use mayfly_composition::paths::PlatformEnv;
use mayfly_composition::service::installed_sockets;
use mayfly_composition::trusted_file;

pub mod render;
pub mod service;

#[cfg(test)]
mod operate_tests;

/// The exit code of a command line that does not parse (`EX_USAGE`).
pub const USAGE: u8 = 64;

pub use mayfly_composition::daemon::Role;
use mayfly_composition::guest_launchers;
use mayfly_composition::paths::Whereabouts;

/// What `mayflyd` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonArgs {
    /// `mayflyd --config <path> [--role all|control|data] [--launchd]
    /// [--guest-launchers <folder>]`.
    Run {
        /// The configuration file.
        config: PathBuf,
        /// The role.
        role: Role,
        /// `--launchd`: run by the installed service, whose exit status [`ended`] chooses.
        launchd: bool,
        /// `--installed-state-dir`, `--installed-tart-home` and `--installed-socket`: the
        /// places the plist says the service is installed for.
        installed: Option<Whereabouts>,
        /// `--guest-launchers`: where the launchers for the guests are, when they are not beside
        /// the program ([`guest_launchers::beside`]), as for one run from a build folder.
        guest_launchers: Option<PathBuf>,
    },
    /// `mayflyd --version`.
    Version,
}

impl DaemonArgs {
    /// Reads the arguments after the program name. `--config` is required: the service
    /// install (OPS-01) passes it, so no default path is guessed. Pinned by
    /// `tests::should_read_the_config_and_role_when_both_are_given`.
    ///
    /// # Errors
    /// What is wrong, for the usage message.
    pub fn parse(args: Vec<OsString>) -> Result<Self, String> {
        let mut config = None;
        let mut role = Role::All;
        let mut launchd = false;
        let mut guest_launchers = None;
        // state_dir, TART_HOME, socket: given together or not at all
        let mut installed: [Option<PathBuf>; 3] = [None, None, None];
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--version") => return Ok(Self::Version),
                Some("--launchd") => launchd = true,
                Some(
                    flag @ ("--installed-state-dir"
                    | "--installed-tart-home"
                    | "--installed-socket"),
                ) => {
                    let at = match flag {
                        "--installed-state-dir" => 0,
                        "--installed-tart-home" => 1,
                        _ => 2,
                    };
                    installed[at] = Some(PathBuf::from(
                        args.next().ok_or_else(|| format!("{flag} needs a path"))?,
                    ));
                }
                Some("--config") => {
                    config = Some(PathBuf::from(args.next().ok_or("--config needs a path")?));
                }
                Some("--guest-launchers") => {
                    let folder = args.next().ok_or("--guest-launchers needs a path")?;
                    guest_launchers = Some(PathBuf::from(folder));
                }
                Some("--role") => {
                    role = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
                        Some("all") => Role::All,
                        Some("control") => Role::Control,
                        Some("data") => Role::Data,
                        _ => return Err("--role takes all, control or data".to_owned()),
                    };
                }
                _ => {
                    return Err(format!(
                        "unexpected argument {:?}; usage: mayflyd --config <path> [--role all|control|data] [--guest-launchers <folder>] (control and data, one process per plane, are experimental)",
                        arg.to_string_lossy()
                    ));
                }
            }
        }
        let config = config.ok_or("--config <path> is required")?;
        let installed = match installed {
            [None, None, None] => None,
            [Some(state_dir), Some(tart_home), Some(socket)] => Some(Whereabouts {
                state_dir,
                tart_home,
                socket,
            }),
            _ => {
                return Err("--installed-state-dir, --installed-tart-home and --installed-socket go together".to_owned());
            }
        };
        Ok(Self::Run {
            config,
            role,
            launchd,
            installed,
            guest_launchers,
        })
    }
}

/// How `mayflyd` ends on `error`: its exit status, and under `--launchd` a second line for the
/// log. launchd's `KeepAlive` can tell only success from failure, so the service restarts on
/// failure and, under `--launchd`, a refusal no restart can mend exits 0 (ADR 0095). Without
/// the flag every code is the daemon's own (ADR 0046). Pinned by
/// `tests::should_exit_0_under_launchd_when_a_restart_cannot_mend_the_refusal` and
/// `crates/mayfly-cli/tests/service.rs::should_exit_0_under_launchd_when_the_configuration_is_refused`.
#[must_use]
pub fn ended(error: &DaemonError, launchd: bool, uid: u32) -> (u8, Option<String>) {
    if !launchd || error.restart_can_mend() {
        return (error.exit_code(), None);
    }
    let label = mayfly_composition::service::plist::LABEL;
    (
        0,
        Some(format!(
            "mayflyd: a restart would not mend this (exit {} without --launchd), so launchd will not start mayflyd again: fix it, then run `launchctl kickstart gui/{uid}/{label}`",
            error.exit_code()
        )),
    )
}

/// The first executable `name` in the absolute directories of `path` (a `PATH` value):
/// `doctor`'s own lookup, one rule for both binaries.
#[must_use]
pub fn find_on_path(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    operator::doctor::on_path(name, path)
}

/// The daemon's options from this process: `tart` from `PATH`, `mayfly` (for `mayfly
/// vm-shim`) beside this executable, the launchers for the guests in `guest_launchers`, else in the
/// folder that is installed with this executable, and only the allowlisted names of this process's
/// environment (ADR 0058), so no secret value is held in the options.
///
/// # Errors
/// What could not be found.
pub fn daemon_options(
    config: PathBuf,
    version: &str,
    env: mayfly_composition::paths::PlatformEnv,
    installed: Option<Whereabouts>,
    guest_launchers: Option<PathBuf>,
) -> Result<Options, String> {
    let tart = std::env::var_os("PATH")
        .and_then(|path| find_on_path("tart", &path))
        .ok_or("no executable `tart` on PATH")?;
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this executable: {e}"))?;
    let shim_program = exe
        .parent()
        .map(|dir| dir.join("mayfly"))
        .filter(|p| p.is_file())
        .ok_or("no `mayfly` executable beside mayflyd")?;
    let guest_launchers = guest_launchers::beside(&exe)
        .and_then(|beside| match guest_launchers {
            None => Ok(beside),
            Some(folder) => std::path::absolute(folder).map(|folder| guest_launchers::Place {
                folder,
                installer: beside.installer,
            }),
        })
        .map_err(|e| format!("cannot find the folder of the guests' launchers: {e}"))?;
    let config = if config.is_absolute() {
        config
    } else {
        std::env::current_dir()
            .map_err(|e| format!("cannot read the working directory: {e}"))?
            .join(config)
    };
    Ok(Options {
        config,
        tart,
        shim_program,
        guest_launchers,
        environment: mayfly_composition::daemon::child_environment(std::env::vars_os()),
        version: version.to_owned(),
        env,
        installed,
    })
}

/// The line a binary prints for `--version`-style output: `<name> <version>`.
pub fn version_line(name: &str, version: &str) -> String {
    format!("{name} {version}")
}

/// The exit code when the daemon refused a request, or `doctor` found a failure.
pub const REFUSED: u8 = 1;

/// The exit code when no daemon answers at the socket (`EX_UNAVAILABLE`).
pub const UNAVAILABLE: u8 = 69;

/// The exit code when the daemon answered `busy`: every connection slot was taken, try again
/// (`EX_TEMPFAIL`).
pub const BUSY: u8 = 75;

/// Where the CLI finds the daemon: `--socket <path>`, else the socket of `--config <path>`,
/// else the platform's default (`mayfly_composition::operator::socket_for`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Target {
    /// `--socket <path>`.
    pub socket: Option<PathBuf>,
    /// `--config <path>`.
    pub config: Option<PathBuf>,
}

/// What `mayfly` was asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MayflyCommand {
    /// `mayfly vm-shim <args>`: run as a VM's shim (ADR 0037), the arguments after `vm-shim`.
    VmShim(Vec<OsString>),
    /// `mayfly image verify <manifest>`: check an image manifest (plan §11, OPS-02).
    ImageVerify(PathBuf),
    /// `mayfly image init`: write the manifest of an image in a registry (IMG-01).
    ImageInit(Asked),
    /// `mayfly config validate <path>`: check a configuration offline (plan §11).
    ConfigValidate(PathBuf),
    /// A request to the daemon over its socket (RT-03): `status`, `pool ...`, `host ...`,
    /// `vm list`, `quarantine ...`, `events`.
    Operator {
        /// Where the daemon is.
        target: Target,
        /// The request.
        request: Request,
        /// `--json`: print the answer as JSON.
        json: bool,
    },
    /// `mayfly doctor [--json]`.
    Doctor {
        /// Where the daemon is.
        target: Target,
        /// `--json`.
        json: bool,
    },
    /// `mayfly service install --config <path> [--replace [--leave-vms]]` (ADR 0095).
    ServiceInstall {
        /// The configuration the service runs.
        config: PathBuf,
        /// `--replace`.
        replace: bool,
        /// `--leave-vms`.
        leave_vms: bool,
        /// The folders `--leave-vms=<path or id>` named.
        leave: Vec<String>,
    },
    /// `mayfly service uninstall [--leave-vms]`.
    ServiceUninstall {
        /// `--leave-vms`.
        leave_vms: bool,
    },
    /// A command line that does not parse: the usage message, for exit [`USAGE`].
    Usage(String),
    /// No command, `--version` or `version`: print the version.
    Version,
}

/// The usage of `mayfly image`.
const IMAGE_USAGE: &str = "usage: mayfly image verify <manifest>
       mayfly image init --from <image> --runner <version> --runner-sha256 <hex> --out <manifest>
                         [--replace] [--realm-host <host>]...
  --from           the image in its registry, host/path:tag or host/path@sha256:<digest>
  --runner         the version of GitHub's runner, from https://github.com/actions/runner/releases
  --runner-sha256  its package's SHA-256: among the checksums in that release's notes, the
                   line of actions-runner-osx-arm64-<version>.tar.gz for a macOS image and of
                   actions-runner-linux-arm64-<version>.tar.gz for a Linux image; or, of a package
                   you downloaded, what `shasum -a 256 <file>` prints
  --out            the file to write
  --replace        write it anew when it is there and says something else
  --realm-host     a host the registry may hand out its pull tokens at";

/// The options of `mayfly image init`; `None` for any other word, or one given twice. What is
/// missing is told by the command itself, option by option.
fn image_init_options(args: &[OsString]) -> Option<Asked> {
    let mut asked = Asked::default();
    let mut args = args.iter().map(|arg| arg.to_str());
    while let Some(option) = args.next() {
        let option = option?;
        if option == "--replace" {
            asked.replace = true;
            continue;
        }
        let value = args.next()??.to_owned();
        let before = match option {
            "--from" => asked.from.replace(value),
            "--runner" => asked.runner.replace(value),
            "--runner-sha256" => asked.runner_sha256.replace(value),
            "--out" => asked.out.replace(value.into()).map(|_| String::new()),
            "--realm-host" => {
                asked.realm_hosts.push(value);
                None
            }
            _ => return None,
        };
        if before.is_some() {
            return None;
        }
    }
    Some(asked)
}

/// The usage of `mayfly`.
pub const MAYFLY_USAGE: &str = "usage: mayfly [--socket <path>] [--config <path>] <command>
  status [--json]
  pool list [--json] | pool pause|resume|drain <pool> | pool reset-breaker <pool> [--digest <sha256:...>]
  host drain [--deadline <duration>] | host resume
  vm list [--json]
  quarantine list [--json] | quarantine inspect <attempt> [--json]
  quarantine resolve <attempt> --delete|--release|--keep
  events [--follow] [--since <duration>] [--json]
  doctor [--json]
  config validate <path>
  image verify <manifest>
  image init --from <image> --runner <version> --runner-sha256 <hex> --out <manifest> [--replace]
  --config <path> service install [--replace [--leave-vms[=<folder>]...]] | service uninstall [--leave-vms]   (macOS)
durations: a whole number and s, m, h or d (30m, 6h)";

/// The usage of `mayfly service`.
const SERVICE_USAGE: &str = "usage: mayfly --config <path> service install [--replace [--leave-vms[=<folder>]...]] | mayfly service uninstall [--leave-vms]";

/// The `service` command `words` name; it takes `--config` for `install` and no other option.
fn service_command(words: &[&str], target: Target, json: bool) -> MayflyCommand {
    // `--leave-vms=<folder>`, repeatable, says the flag and names what it is for
    let leave: Vec<String> = words
        .iter()
        .filter_map(|word| word.strip_prefix("--leave-vms="))
        .filter(|folder| !folder.is_empty())
        .map(str::to_owned)
        .collect();
    let mut plain: Vec<&str> = words
        .iter()
        .copied()
        .filter(|word| leave.is_empty() || !word.starts_with("--leave-vms"))
        .collect();
    if !leave.is_empty() && plain.first() == Some(&"install") {
        plain.push("--leave-vms");
    }
    let parsed = match (plain.as_slice(), target.config) {
        (["install"], Some(config)) => Some(MayflyCommand::ServiceInstall {
            config,
            replace: false,
            leave_vms: false,
            leave,
        }),
        (["install", "--replace"], Some(config)) => Some(MayflyCommand::ServiceInstall {
            config,
            replace: true,
            leave_vms: false,
            leave,
        }),
        (["install", "--replace", "--leave-vms"], Some(config)) => {
            Some(MayflyCommand::ServiceInstall {
                config,
                replace: true,
                leave_vms: true,
                leave,
            })
        }
        (["uninstall"], None) => Some(MayflyCommand::ServiceUninstall { leave_vms: false }),
        (["uninstall", "--leave-vms"], None) => {
            Some(MayflyCommand::ServiceUninstall { leave_vms: true })
        }
        _ => None,
    };
    parsed
        .filter(|_| !json && target.socket.is_none())
        .unwrap_or_else(|| MayflyCommand::Usage(SERVICE_USAGE.to_owned()))
}

/// The arguments after the command, with `--json` and the global options taken out.
struct Rest {
    words: Vec<String>,
    json: bool,
    target: Target,
}

fn rest(args: Vec<OsString>) -> Result<Rest, String> {
    let mut out = Rest {
        words: Vec::new(),
        json: false,
        target: Target::default(),
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let text = arg
            .to_str()
            .ok_or_else(|| "arguments must be UTF-8".to_owned())?
            .to_owned();
        match text.as_str() {
            "--json" => out.json = true,
            "--socket" => {
                out.target.socket =
                    Some(PathBuf::from(args.next().ok_or("--socket needs a path")?));
            }
            "--config" => {
                out.target.config =
                    Some(PathBuf::from(args.next().ok_or("--config needs a path")?));
            }
            _ => out.words.push(text),
        }
    }
    Ok(out)
}

fn seconds(text: &str) -> Result<u64, String> {
    mayfly_composition::config::parse_duration(text)
        .map(|d| d.as_secs())
        .ok_or_else(|| format!("{text:?} is not a duration (30m, 6h, 1d)"))
}

/// The request `words` name, with the flags they carry.
fn request(words: &[String]) -> Result<Request, String> {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let owned = |s: &str| s.to_owned();
    Ok(match words.as_slice() {
        ["status"] => Request::Status,
        ["pool", "list"] => Request::PoolList,
        ["pool", "pause", pool] => Request::PoolPause { pool: owned(pool) },
        ["pool", "resume", pool] => Request::PoolResume { pool: owned(pool) },
        ["pool", "drain", pool] => Request::PoolDrain { pool: owned(pool) },
        ["pool", "reset-breaker", pool] => Request::PoolResetBreaker {
            pool: owned(pool),
            digest: None,
        },
        ["pool", "reset-breaker", pool, "--digest", digest] => Request::PoolResetBreaker {
            pool: owned(pool),
            digest: Some(owned(digest)),
        },
        ["host", "drain"] => Request::HostDrain {
            deadline_secs: None,
        },
        ["host", "drain", "--deadline", deadline] => Request::HostDrain {
            deadline_secs: Some(seconds(deadline)?),
        },
        ["host", "resume"] => Request::HostResume,
        ["vm", "list"] => Request::VmList,
        ["quarantine", "list"] => Request::QuarantineList,
        ["quarantine", "inspect", attempt] => Request::QuarantineInspect {
            attempt: owned(attempt),
        },
        ["quarantine", "resolve", attempt, how] => Request::QuarantineResolve {
            attempt: owned(attempt),
            resolution: match *how {
                "--delete" => QuarantineResolution::Delete,
                "--release" => QuarantineResolution::Release,
                "--keep" => QuarantineResolution::Keep,
                _ => {
                    return Err("quarantine resolve takes --delete, --release or --keep".to_owned());
                }
            },
        },
        ["events", flags @ ..] => {
            let (mut follow, mut since_secs) = (false, None);
            let mut flags = flags.iter();
            while let Some(flag) = flags.next() {
                match *flag {
                    "--follow" => follow = true,
                    "--since" => {
                        since_secs =
                            Some(seconds(flags.next().ok_or("--since needs a duration")?)?);
                    }
                    other => return Err(format!("unexpected argument {other:?}")),
                }
            }
            if !follow && since_secs.is_none() {
                return Err("events needs --follow, --since <duration> or both".to_owned());
            }
            Request::Events { follow, since_secs }
        }
        _ => return Err(MAYFLY_USAGE.to_owned()),
    })
}

impl MayflyCommand {
    /// Reads the arguments after the program name. Pinned by
    /// `tests::should_read_the_manifest_path_when_the_command_is_image_verify` and
    /// `tests::should_read_each_operator_request_when_its_words_are_given`.
    #[must_use]
    pub fn parse(args: Vec<OsString>) -> Self {
        let first = args.first().and_then(|a| a.to_str()).map(str::to_owned);
        match first.as_deref() {
            None | Some("--version" | "version") => return Self::Version,
            Some("vm-shim") => return Self::VmShim(args.into_iter().skip(1).collect()),
            Some("image") => {
                return match args.get(1..) {
                    Some([verb, path]) if verb == "verify" => {
                        Self::ImageVerify(PathBuf::from(path))
                    }
                    Some([verb, options @ ..]) if verb == "init" => image_init_options(options)
                        .map_or_else(|| Self::Usage(IMAGE_USAGE.to_owned()), Self::ImageInit),
                    _ => Self::Usage(IMAGE_USAGE.to_owned()),
                };
            }
            Some(_) => {}
        }
        let Rest {
            words,
            json,
            target,
        } = match rest(args) {
            Ok(rest) => rest,
            Err(why) => return Self::Usage(why),
        };
        match words
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["service", rest @ ..] => return service_command(rest, target, json),
            ["config", "validate", path] => return Self::ConfigValidate(PathBuf::from(path)),
            ["doctor"] => return Self::Doctor { target, json },
            _ => {}
        }
        match request(&words) {
            Ok(request) => Self::Operator {
                target,
                request,
                json,
            },
            Err(why) => Self::Usage(why),
        }
    }
}

/// `mayfly config validate <path>`: the configuration read and checked offline, as `mayflyd`
/// reads it before its own requirements (`[images]`, the manifests): `Ok` with the line to
/// print, or the exit code (78) and the report.
///
/// # Errors
/// The exit code and the report, every problem named with its field and its fix.
pub fn config_validate(path: &std::path::Path) -> Result<String, (u8, String)> {
    mayfly_composition::config::Config::load(path)
        .map(|_| format!("configuration valid: {}", path.display()))
        .map_err(|error| (error.exit_code(), error.to_string()))
}

/// The socket `target` names, or the exit code and why not.
fn socket(target: &Target, env: &PlatformEnv) -> Result<PathBuf, (u8, String)> {
    if let Some(socket) = &target.socket {
        return Ok(socket.clone());
    }
    operator::socket_for(target.config.as_deref(), env).map_err(|e| match e {
        operator::LocateError::Config(error) => (error.exit_code(), error.to_string()),
        operator::LocateError::NoPlace => (USAGE, e.to_string()),
    })
}

/// Runs a request against the daemon, printing to `out` and `err`; returns the exit code: 0
/// served, [`REFUSED`] refused (the daemon's code and message on `err`, and with `--json` its
/// failure document on `out`), [`BUSY`] when the daemon had no free connection,
/// [`UNAVAILABLE`] when nothing answers, 78 when `--config` does not load. Pinned by
/// `tests/operator.rs`.
pub fn operate(
    target: &Target,
    request: &Request,
    json: bool,
    env: &PlatformEnv,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let socket = match socket(target, env) {
        Ok(socket) => socket,
        Err((code, why)) => {
            let _ = writeln!(err, "mayfly: {why}");
            return code;
        }
    };
    if let Request::Events { .. } = request {
        // the first line of a follow is protocol, not an event: render prints nothing for it
        let mut code = 0;
        let streamed = client::stream(&socket, request, |answer| {
            match (answer.ok, answer.result) {
                (true, Some(result)) => render::event(&result, json, out),
                (_, _) => {
                    code = refused(answer.error.as_ref(), json, out, err);
                    false
                }
            }
        });
        return match streamed {
            Ok(()) => code,
            Err(e) => unreachable_code(&e, target, env, err),
        };
    }
    match client::request(&socket, request) {
        Ok(answer) if answer.ok => {
            render::served(request, answer.result.as_ref(), json, out);
            0
        }
        Ok(answer) => refused(answer.error.as_ref(), json, out, err),
        Err(e) => unreachable_code(&e, target, env, err),
    }
}

fn refused(failure: Option<&Failure>, json: bool, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let Some(failure) = failure else {
        let _ = writeln!(err, "mayfly: refused");
        return REFUSED;
    };
    if json {
        let _ = writeln!(out, "{}", operator::wire::pretty(failure));
    }
    let _ = writeln!(err, "mayfly: {}: {}", failure.code, failure.message);
    if failure.code == "busy" {
        BUSY
    } else {
        REFUSED
    }
}

/// Prints why the daemon was not reached. When nothing answers at a socket the command
/// worked out itself, and the installed service is on record for another, that one is named
/// too: the configuration may have moved since. Pinned by
/// `tests/service.rs::should_name_the_installed_socket_when_the_configurations_does_not_answer`.
fn unreachable_code(
    error: &ClientError,
    target: &Target,
    env: &PlatformEnv,
    err: &mut dyn Write,
) -> u8 {
    let _ = writeln!(err, "mayfly: {error}");
    if let ClientError::Unreachable { path, .. } = error
        && target.socket.is_none()
        && let Some(home) = &env.home
    {
        let installed = installed_sockets(home, trusted_file::effective_uid());
        for socket in installed.iter().filter(|socket| *socket != path) {
            let _ = writeln!(
                err,
                "mayfly: if you meant the installed service, it is on record for another socket: --socket {}",
                trusted_file::shell_quoted(socket)
            );
        }
    }
    match error {
        ClientError::Unreachable { .. } => UNAVAILABLE,
        ClientError::Io(_) | ClientError::Protocol(_) | ClientError::NotDaemon { .. } => REFUSED,
    }
}

/// `mayfly doctor [--json]`: every check printed; exit [`REFUSED`] when one failed. An invalid
/// `--config` is reported as the `config` check's failure, and the daemon is then looked for
/// at the platform's default socket (or `--socket`), so every other check still runs.
pub fn doctor(
    target: &Target,
    json: bool,
    env: &PlatformEnv,
    path: Option<&std::ffi::OsStr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let tart = path.and_then(|p| find_on_path("tart", p));
    let mut host = SystemHost::from_process(tart, env, trusted_file::effective_uid());
    doctor_on(&mut host, target, json, env, path, out, err)
}

/// [`doctor`] asking `host` about the machine, so that a test runs no `launchctl` or `pmset`.
pub fn doctor_on(
    host: &mut dyn Host,
    target: &Target,
    json: bool,
    env: &PlatformEnv,
    path: Option<&std::ffi::OsStr>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let (socket, from) = match &target.socket {
        Some(socket) => (Ok(socket.clone()), SocketFrom::Named),
        None => (
            operator::socket_for(target.config.as_deref(), env)
                .or_else(|_| operator::socket_for(None, env)),
            SocketFrom::Derived,
        ),
    };
    let socket = match socket {
        Ok(socket) => socket,
        Err(why) => {
            let _ = writeln!(err, "mayfly: {why}");
            return USAGE;
        }
    };
    let report = operator::doctor::run(target.config.as_deref(), &socket, from, path, env, host);
    if json {
        let _ = writeln!(out, "{}", operator::wire::pretty(&report));
    } else {
        for check in &report.checks {
            let verdict = match check.verdict {
                Verdict::Ok => "ok  ",
                Verdict::Warn => "warn",
                Verdict::Fail => "FAIL",
            };
            let _ = writeln!(out, "{verdict} {}: {}", check.name, check.detail);
        }
    }
    if report.failed() { REFUSED } else { 0 }
}

/// `mayfly image verify <manifest>`: the manifest read and checked alone, offline (no registry,
/// no configuration): `Ok` with the line to print, or the exit code (78, an invalid
/// configuration's) and the report. Its checks against a deployment (the repository, the
/// pool's guest, the runner pins) are `mayflyd`'s at start (ADR 0091). Pinned by
/// `tests/image_verify.rs`.
///
/// # Errors
/// The exit code and the report, every problem named with its field and its fix.
pub fn image_verify(path: &std::path::Path) -> Result<String, (u8, String)> {
    mayfly_composition::manifest::Manifest::load(path)
        .map(|manifest| format!("image manifest valid: {}", manifest.summary()))
        .map_err(|error| (error.exit_code(), error.to_string()))
}

/// `mayfly image init` ([`mayfly_composition::image_init`]).
///
/// # Errors
/// The exit code and what to do.
pub fn image_init(asked: &Asked) -> Result<String, (u8, String)> {
    mayfly_composition::image_init::run(asked)
}

#[cfg(test)]
mod tests {
    use mayfly_composition::operator::wire::{QuarantineResolution, Request};

    use super::{
        DaemonArgs, IMAGE_USAGE, MAYFLY_USAGE, MayflyCommand, Role, Target, find_on_path,
        version_line,
    };

    #[test]
    fn should_read_the_options_when_the_command_is_image_init() {
        // given
        let parse = |line: &str| MayflyCommand::parse(words(line));
        let usage = MayflyCommand::Usage(IMAGE_USAGE.to_owned());

        // when
        let whole = parse(
            "image init --out m.toml --from g/a:x --realm-host a.b --runner 1.2.3 --replace \
             --runner-sha256 ab --realm-host c.d",
        );
        let bare = parse("image init");
        let wrong = [
            "image init m.toml",
            "image init --from",
            "image init --from a --from b",
            "image init --out a --out b",
            "image init --os macos",
        ];

        // then
        let asked = super::Asked {
            from: Some("g/a:x".to_owned()),
            runner: Some("1.2.3".to_owned()),
            runner_sha256: Some("ab".to_owned()),
            out: Some("m.toml".into()),
            replace: true,
            realm_hosts: vec!["a.b".to_owned(), "c.d".to_owned()],
        };
        assert_eq!(whole, MayflyCommand::ImageInit(asked));
        assert_eq!(bare, MayflyCommand::ImageInit(super::Asked::default()));
        for line in wrong {
            assert_eq!(parse(line), usage, "{line}");
        }
    }

    #[test]
    fn should_leave_vms_only_when_the_flag_names_it() {
        // given
        let parse = |line: &str| MayflyCommand::parse(words(line));

        // when
        let kept = parse("service uninstall");
        let left = parse("service uninstall --leave-vms");
        let replaced = parse("--config /c service install --replace --leave-vms");
        let installed = parse("--config /c service install --leave-vms");

        // then: leaving them is asked for, and only of a command that would
        assert_eq!(kept, MayflyCommand::ServiceUninstall { leave_vms: false });
        assert_eq!(left, MayflyCommand::ServiceUninstall { leave_vms: true });
        assert_eq!(
            replaced,
            MayflyCommand::ServiceInstall {
                config: "/c".into(),
                replace: true,
                leave_vms: true,
                leave: Vec::new(),
            }
        );
        assert!(
            matches!(installed, MayflyCommand::Usage(_)),
            "{installed:?}"
        );
    }

    #[test]
    fn should_name_each_folder_when_leave_vms_names_them() {
        // given
        let parse = |line: &str| MayflyCommand::parse(words(line));

        // when
        let named = parse("--config /c service install --replace --leave-vms=/a --leave-vms=b");
        let without_replace = parse("--config /c service install --leave-vms=/a");
        let empty = parse("--config /c service install --replace --leave-vms=");

        // then
        assert_eq!(
            named,
            MayflyCommand::ServiceInstall {
                config: "/c".into(),
                replace: true,
                leave_vms: true,
                leave: vec!["/a".to_owned(), "b".to_owned()],
            }
        );
        for refused in [without_replace, empty] {
            assert!(matches!(refused, MayflyCommand::Usage(_)), "{refused:?}");
        }
    }

    #[test]
    fn should_exit_0_under_launchd_when_a_restart_cannot_mend_the_refusal() {
        // given
        use mayfly_composition::daemon::DaemonError;
        use mayfly_composition::state_dir::StateDirError;
        let refusal = DaemonError::StateDir(StateDirError::NotADirectory { path: "/s".into() });
        let passing = DaemonError::Start("a probe of the host");

        // when
        let by_hand = super::ended(&refusal, false, 501);
        let (code, note) = super::ended(&refusal, true, 501);
        let retried = super::ended(&passing, true, 501);

        // then
        assert_eq!(by_hand, (73, None));
        assert_eq!(retried, (1, None));
        assert_eq!(code, 0);
        let note = note.unwrap_or_default();
        assert!(note.contains("exit 73"), "{note}");
        assert!(
            note.contains("launchctl kickstart gui/501/io.github.pzmi.mayfly"),
            "{note}"
        );
    }

    #[test]
    fn should_exit_75_and_print_the_failure_when_the_daemon_is_busy() {
        // given
        let busy = mayfly_composition::operator::wire::Failure {
            code: "busy".to_owned(),
            message: "try again".to_owned(),
        };
        let other = mayfly_composition::operator::wire::Failure {
            code: "already_paused".to_owned(),
            message: "refused".to_owned(),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());

        // when
        let codes = (
            super::refused(Some(&busy), true, &mut out, &mut err),
            super::refused(Some(&other), false, &mut Vec::new(), &mut Vec::new()),
        );

        // then
        assert_eq!(codes, (super::BUSY, super::REFUSED));
        assert!(String::from_utf8_lossy(&out).contains(r#""code": "busy""#));
        assert_eq!(String::from_utf8_lossy(&err), "mayfly: busy: try again\n");
    }

    fn words(text: &str) -> Vec<std::ffi::OsString> {
        text.split(' ').map(Into::into).collect()
    }

    fn operator(text: &str) -> Option<(Target, Request, bool)> {
        match MayflyCommand::parse(words(text)) {
            MayflyCommand::Operator {
                target,
                request,
                json,
            } => Some((target, request, json)),
            _ => None,
        }
    }

    #[test]
    fn should_read_each_operator_request_when_its_words_are_given() {
        // given
        let socket = Target {
            socket: Some("/run/m.sock".into()),
            config: None,
        };

        // when
        let parsed = [
            operator("status --json"),
            operator("--socket /run/m.sock pool pause mac"),
            operator("pool reset-breaker mac --digest sha256:ab --config /etc/m.toml"),
            operator("host drain --deadline 30m"),
            operator("events --since 1h --follow"),
            operator("quarantine list"),
            operator("quarantine inspect a1 --json"),
            operator("quarantine resolve a1 --release"),
            operator("quarantine resolve a1 --force"),
            operator("quarantine resolve a1"),
        ];

        // then
        assert_eq!(parsed[0], Some((Target::default(), Request::Status, true)));
        assert_eq!(
            parsed[1],
            Some((
                socket,
                Request::PoolPause {
                    pool: "mac".to_owned()
                },
                false
            ))
        );
        assert_eq!(
            parsed[2],
            Some((
                Target {
                    socket: None,
                    config: Some("/etc/m.toml".into())
                },
                Request::PoolResetBreaker {
                    pool: "mac".to_owned(),
                    digest: Some("sha256:ab".to_owned())
                },
                false
            ))
        );
        assert_eq!(
            parsed[3].as_ref().map(|p| &p.1),
            Some(&Request::HostDrain {
                deadline_secs: Some(1800)
            })
        );
        assert_eq!(
            parsed[4].as_ref().map(|p| &p.1),
            Some(&Request::Events {
                follow: true,
                since_secs: Some(3600)
            })
        );
        let quarantine: Vec<_> = parsed[5..]
            .iter()
            .map(|p| p.as_ref().map(|p| &p.1))
            .collect();
        assert_eq!(
            quarantine,
            [
                Some(&Request::QuarantineList),
                Some(&Request::QuarantineInspect {
                    attempt: "a1".to_owned()
                }),
                Some(&Request::QuarantineResolve {
                    attempt: "a1".to_owned(),
                    resolution: QuarantineResolution::Release
                }),
                None,
                None
            ]
        );
        assert_eq!(
            MayflyCommand::parse(words("config validate /etc/m.toml")),
            MayflyCommand::ConfigValidate("/etc/m.toml".into())
        );
        assert_eq!(
            MayflyCommand::parse(words("doctor --json")),
            MayflyCommand::Doctor {
                target: Target::default(),
                json: true
            }
        );
        assert_eq!(
            MayflyCommand::parse(words("pool frobnicate mac")),
            MayflyCommand::Usage(MAYFLY_USAGE.to_owned())
        );
        assert!(matches!(
            MayflyCommand::parse(words("events")),
            MayflyCommand::Usage(_)
        ));
        assert!(matches!(
            MayflyCommand::parse(words("host drain --deadline soon")),
            MayflyCommand::Usage(_)
        ));
    }

    #[test]
    fn should_join_name_and_version_when_formatting_the_version_line() {
        // given
        let (name, version) = ("mayfly", "1.2.3");

        // when
        let line = version_line(name, version);

        // then
        assert_eq!(line, "mayfly 1.2.3");
    }

    #[test]
    fn should_pass_the_rest_through_when_the_command_is_vm_shim() {
        // given
        let args = vec!["vm-shim".into(), "--vm".into(), "x".into()];

        // when
        let command = MayflyCommand::parse(args);

        // then
        assert_eq!(
            command,
            MayflyCommand::VmShim(vec!["--vm".into(), "x".into()])
        );
        assert_eq!(MayflyCommand::parse(Vec::new()), MayflyCommand::Version);
    }

    #[test]
    fn should_read_the_manifest_path_when_the_command_is_image_verify() {
        // given
        let verify = vec![
            "image".into(),
            "verify".into(),
            "/etc/mayfly/mac.toml".into(),
        ];

        // when
        let command = MayflyCommand::parse(verify);

        // then
        assert_eq!(
            command,
            MayflyCommand::ImageVerify("/etc/mayfly/mac.toml".into())
        );
        let usage = MayflyCommand::Usage(IMAGE_USAGE.to_owned());
        assert_eq!(MayflyCommand::parse(vec!["image".into()]), usage);
        assert_eq!(
            MayflyCommand::parse(vec!["image".into(), "pull".into(), "x".into()]),
            usage
        );
        assert_eq!(
            MayflyCommand::parse(vec![
                "image".into(),
                "verify".into(),
                "a".into(),
                "b".into()
            ]),
            usage
        );
    }

    #[test]
    fn should_read_the_installed_places_when_all_three_are_given() {
        // given
        let parse =
            |line: &str| DaemonArgs::parse(line.split(' ').map(std::ffi::OsString::from).collect());

        // when
        let all = parse(
            "--config /c --installed-state-dir /s --installed-tart-home /t --installed-socket /k",
        );
        let some = parse("--config /c --installed-state-dir /s");
        let empty = parse("--config /c --installed-socket");

        // then
        assert!(
            matches!(
                &all,
                Ok(DaemonArgs::Run { installed: Some(at), .. })
                    if at.state_dir == std::path::Path::new("/s")
                        && at.tart_home == std::path::Path::new("/t")
                        && at.socket == std::path::Path::new("/k")
            ),
            "{all:?}"
        );
        assert!(some.is_err_and(|why| why.contains("go together")));
        assert!(empty.is_err_and(|why| why.contains("needs a path")));
    }

    #[test]
    fn should_read_the_config_and_role_when_both_are_given() {
        // given
        let args = vec![
            "--role".into(),
            "all".into(),
            "--config".into(),
            "/etc/mayfly.toml".into(),
        ];
        let elsewhere =
            ["--config", "/c", "--guest-launchers", "/guests"].map(std::ffi::OsString::from);

        // when
        let parsed = DaemonArgs::parse(args);
        let with_a_folder = DaemonArgs::parse(elsewhere.to_vec());
        let with_none = DaemonArgs::parse(elsewhere[..3].to_vec());

        // then
        assert_eq!(
            parsed,
            Ok(DaemonArgs::Run {
                config: "/etc/mayfly.toml".into(),
                role: Role::All,
                launchd: false,
                installed: None,
                guest_launchers: None,
            })
        );
        assert!(matches!(
            with_a_folder,
            Ok(DaemonArgs::Run { guest_launchers: Some(at), .. }) if at == std::path::Path::new("/guests")
        ));
        assert!(with_none.is_err_and(|why| why.contains("needs a path")));
        assert!(DaemonArgs::parse(Vec::new()).is_err());
        assert!(DaemonArgs::parse(vec!["--role".into(), "both".into()]).is_err());
        assert_eq!(
            DaemonArgs::parse(vec!["--version".into()]),
            Ok(DaemonArgs::Version)
        );
    }

    #[test]
    fn should_find_the_first_executable_when_path_lists_several() {
        // given
        let path = std::env::join_paths(["bin", "/no-such-directory", "/bin"])
            .unwrap_or_else(|e| panic!("{e}"));

        // when
        let found = find_on_path("sh", &path);

        // then
        assert_eq!(found, Some("/bin/sh".into()));
        assert_eq!(find_on_path("no-such-program-anywhere", &path), None);
    }
}
