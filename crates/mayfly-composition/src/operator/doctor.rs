//! `mayfly doctor [--json]` (RT-03): what an operator checks first, from the CLI's side.
//! OPS-01 added the checks of the host ([`super::host_checks`]); RT-07 added the
//! reaper's last report (`reaper`: a sweep asked of the run, within P14's hourly budget, then
//! its runners of mayfly's name shape that no registration recorded, which mayfly never
//! removes). GH-08 added `github_trust` (the daemon's start-up trust checks: the fork-PR
//! setting, each pool's public repositories its runner group does not admit, and the App's
//! permissions against what the options need, ADR 0045). RT-04 added `metrics`: the endpoint's
//! address from `status`, or "metrics off" when `[metrics] listen` is not set (ADR 0092, owner,
//! 2026-12-21); off is the default, so it is `ok`, a note rather than a warning. OPS-10 added
//! `image_manifests`: each pool's manifest, judged as `mayflyd` judges it at start. OPS-12 judges
//! the configuration the same way (in `config`) and added `folders`: a warning for a folder above
//! either that another user can write to.
//!
//! **Whose user.** A file's owner is accepted when it is root or the user mayfly runs as
//! ([`crate::trusted_file`]), and `doctor` knows only its own user, which need not be
//! `mayflyd`'s. So it judges for its own user and says so beside a refusal; run as root, where
//! a file of another user's may be exactly the daemon's, it warns instead of failing and
//! suggests no `chown`, unless the files belong to two such users. An `ok`
//! means root or `doctor`'s own user owns the file: run it as `mayflyd`'s user for an answer
//! about the daemon. Pinned by `tests::should_say_only_what_it_can_when_the_owner_is_another_user`.
//!
//! Each check is `ok`, `warn` or `fail`; any `fail` makes `mayfly doctor` exit 1. Pinned by
//! `crates/mayfly-cli/tests/operator.rs::should_report_every_check_when_doctor_runs_against_a_ready_daemon`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::client;
use super::host_checks::{self, Host, Subject};
use super::status::BASE_IN_USE;
use super::wire::{
    HostStatus, Reaper, Request, Status, TartFolderProblem, Trust, UnreadFolder, image_notes,
};
use crate::config::{Config, LoadError};
use crate::manifest::{self, ManifestLoadError};
use crate::paths::PlatformEnv;
use crate::service::plist::LABEL;
use crate::service::{NextStart, State};
use crate::trusted_file::{self, Fault};

/// One check's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Nothing to do.
    Ok,
    /// Worth a look; nothing is broken.
    Warn,
    /// Broken.
    Fail,
}

/// One check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    /// What was checked, `snake_case`.
    pub name: String,
    /// Its verdict.
    pub verdict: Verdict,
    /// What was found, for a person.
    pub detail: String,
}

/// Every check, in a fixed order: `config`, `image_manifests`, `folders`, `tart`, the host's
/// ([`host_checks::checks`]), then `daemon`, `ready`, `safe_mode`, `breakers`, `desync`,
/// `metrics`, `reaper`, `github_trust`; `floor_record` follows `safe_mode` while the floor is
/// not noted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The checks.
    pub checks: Vec<Check>,
}

impl Report {
    /// Whether a check failed.
    #[must_use]
    pub fn failed(&self) -> bool {
        self.checks.iter().any(|c| c.verdict == Verdict::Fail)
    }
}

pub(super) fn check(name: &str, verdict: Verdict, detail: impl Into<String>) -> Check {
    Check {
        name: name.to_owned(),
        verdict,
        detail: detail.into(),
    }
}

/// The first executable `name` in the absolute directories of `path` (a `PATH` value).
#[must_use]
pub fn on_path(name: &str, path: &OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Where the socket checked came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketFrom {
    /// `--socket <path>`.
    Named,
    /// The configuration's `state_dir`, or the platform's default places.
    Derived,
}

/// Runs every check: the configuration at `config` (when given; an invalid one is a `fail`,
/// and the other checks still run), `tart` on `path` (the `PATH` value), the host as `host` and
/// `env` tell it, and the daemon at `socket` through `status`.
///
/// # Panics
/// When called from inside a Tokio runtime, as [`client::request`].
#[must_use]
pub fn run(
    config: Option<&Path>,
    socket: &Path,
    from: SocketFrom,
    path: Option<&OsStr>,
    env: &PlatformEnv,
    host: &mut dyn Host,
) -> Report {
    let mut checks = Vec::new();
    let euid = trusted_file::effective_uid();
    let inspected = config.map(|path| (path, Config::inspect(path, euid)));
    let loaded = inspected.as_ref().map(|(_, (loaded, _))| loaded);
    checks.push(match &inspected {
        None if from == SocketFrom::Named => check(
            "config",
            Verdict::Warn,
            "no --config given: not checked; the socket is the one --socket names",
        ),
        None => check(
            "config",
            Verdict::Warn,
            "no --config given: not checked; the socket is looked for in the default places",
        ),
        Some((path, (loaded, fault))) => config_check(path, loaded, *fault, euid),
    });
    let config_owner = other_owner(inspected.as_ref().and_then(|(_, (_, fault))| *fault));
    checks.push(manifests_check(loaded, euid, config_owner));
    checks.push(folders_check(config, loaded));
    checks.push(match path.and_then(|p| on_path("tart", p)) {
        Some(_) => check("tart", Verdict::Ok, "found on PATH"),
        None => check("tart", Verdict::Fail, "no executable `tart` on PATH"),
    });
    // the host's checks run and read nothing a configuration that may not be trusted names
    let trusted = match &inspected {
        Some((_, (Ok(config), None))) => Some(config),
        _ => None,
    };
    let subject = Subject {
        config: trusted,
        socket,
        euid,
        env,
    };
    checks.extend(host_checks::checks(subject, host));
    let status = match client::request(socket, &Request::Status) {
        Ok(answer) if answer.ok => answer
            .result
            .and_then(|v| serde_json::from_value::<Status>(v).ok())
            .ok_or_else(|| "mayflyd answered a status this mayfly cannot read".to_owned()),
        Ok(answer) => Err(answer
            .error
            .map_or_else(|| "refused".to_owned(), |e| e.message)),
        Err(e) => Err(e.to_string()),
    };
    let status = match status {
        Ok(status) => status,
        Err(why) => {
            checks.push(check(
                "daemon",
                Verdict::Fail,
                with_service_hint(why, host, euid),
            ));
            return Report { checks };
        }
    };
    checks.push(check(
        "daemon",
        Verdict::Ok,
        format!(
            "mayflyd {} answers: run {}, epoch {}, {}",
            status.version, status.run.number, status.run.epoch, status.run.phase
        ),
    ));
    checks.push(if status.run.ready {
        check("ready", Verdict::Ok, "the run reported ready")
    } else {
        check("ready", Verdict::Warn, "the run has not reported ready yet")
    });
    checks.push(match &status.run.safe_mode {
        None => check("safe_mode", Verdict::Ok, "not in safe mode"),
        Some(reason) => {
            let more = status
                .run
                .safe_mode_detail
                .as_ref()
                .map_or_else(String::new, |detail| format!("; {detail}"));
            check(
                "safe_mode",
                Verdict::Fail,
                format!("in safe mode ({reason}): nothing is created or destroyed{more}"),
            )
        }
    });
    if let Some(why) = &status.run.unnoted {
        checks.push(check("floor_record", Verdict::Fail, why.clone()));
    }
    checks.push(listing_check(&status.hosts));
    checks.push(images_check(&status.hosts));
    checks.extend(tart_folders_check(&status.tart_folders));
    checks.extend(drain_check(&status.hosts));
    let tripped: Vec<&str> = status
        .pools
        .iter()
        .filter(|p| !p.tripped.is_empty())
        .map(|p| p.name.as_str())
        .collect();
    checks.push(if tripped.is_empty() {
        check("breakers", Verdict::Ok, "no breaker tripped")
    } else {
        check(
            "breakers",
            Verdict::Warn,
            format!(
                "tripped in {}: `mayfly pool reset-breaker <pool>` once fixed",
                tripped.join(", ")
            ),
        )
    });
    checks.push(if status.attempts.desync.is_empty() {
        check("desync", Verdict::Ok, "no VM vanished outside mayfly")
    } else {
        check(
            "desync",
            Verdict::Warn,
            format!(
                "{} VM(s) vanished outside mayfly: a desync; send the diagnostics bundle",
                status.attempts.desync.len()
            ),
        )
    });
    checks.push(match status.attempts.quarantine_cases.len() {
        0 => check("quarantine", Verdict::Ok, "no quarantined VM waits for you"),
        n => {
            let cut_off = status
                .attempts
                .quarantine_cases
                .iter()
                .filter(|case| case.resolution.is_some())
                .count();
            let again = if cut_off == 0 {
                String::new()
            } else {
                format!("; {cut_off} with a delete that was cut off: ask for it again")
            };
            check(
                "quarantine",
                Verdict::Warn,
                format!(
                    "{n} quarantined VM(s) kept until you resolve them: \
                     `mayfly quarantine list`{again}"
                ),
            )
        }
    });
    checks.push(match status.attempts.provider_limited.len() {
        0 => check(
            "provider",
            Verdict::Ok,
            "no effect the provider cannot answer",
        ),
        n => check(
            "provider",
            Verdict::Warn,
            format!(
                "{n} effect(s) whose outcome the provider cannot tell: each keeps its slot, \
                 but a VM whose guest does not answer is given up in the end; see `mayfly status`"
            ),
        ),
    });
    checks.extend(unread_folder_check(&status.attempts.unread_folders));
    checks.push(metrics_check(status.metrics.as_deref()));
    checks.push(reaper_check(socket));
    checks.push(trust_check(socket));
    Report { checks }
}

/// The VMs mayfly could not read through Tart, with their folders, and what the operator can do; nothing
/// when there is none (CP-35).
/// Pinned by `tests::should_name_the_folder_when_vms_wait_for_it`.
fn unread_folder_check(waiting: &[UnreadFolder]) -> Option<Check> {
    let folders: BTreeSet<&str> = waiting
        .iter()
        .flat_map(|vm| vm.folders.iter().map(String::as_str))
        .collect();
    (!waiting.is_empty()).then(|| {
        check(
            "waiting_vms",
            Verdict::Warn,
            format!(
                "mayfly has not begun the next step for {} VM(s). Either it cannot read them through Tart in \
                 {}: the disk may not be mounted, mayflyd's user may not read it, or `tart` itself fails; \
                 try `tart list`. {BASE_IN_USE} Each keeps its slot until then; mayfly goes on by itself",
                waiting.len(),
                folders.into_iter().collect::<Vec<_>>().join(", ")
            ),
        )
    })
}

/// `why` the daemon does not answer, with the log and the command that starts the installed
/// service again: nothing else tells the operator of a service that stayed stopped (ADR 0095).
/// Pinned by `tests/host_checks.rs::should_name_the_log_and_the_restart_when_an_installed_service_does_not_answer`.
fn with_service_hint(why: String, host: &mut dyn Host, euid: u32) -> String {
    let service = host.service();
    let log = host.log().map(|(path, _)| path);
    service_hint(why, service, log, euid)
}

/// [`with_service_hint`] on what the host answered. Under `sudo` a command would name root's
/// session, and a service that could not be asked about is not claimed to be installed. Pinned
/// by `tests::should_print_no_command_when_it_would_be_a_guess_or_roots`.
fn service_hint(
    why: String,
    service: Option<Result<State, String>>,
    log: Option<PathBuf>,
    euid: u32,
) -> String {
    let loaded = match service {
        // a restart would start nothing, which the service check says: name no command
        Some(Ok(State::Installed {
            next: NextStart::Moved { .. },
            ..
        })) => return why,
        Some(Ok(State::Installed { loaded, .. })) => Some(loaded),
        // whether there is a service is not known, so none is claimed
        Some(Err(_)) => None,
        _ => return why,
    };
    let Some(loaded) = loaded.filter(|_| euid != 0) else {
        return format!(
            "{why}; the installed service could not be asked about: run doctor as mayflyd's user, without sudo"
        );
    };
    let command = if loaded {
        format!("launchctl kickstart gui/{euid}/{LABEL}")
    } else {
        format!("launchctl bootstrap gui/{euid} ~/Library/LaunchAgents/{LABEL}.plist")
    };
    let log = log.map_or_else(|| "its log".to_owned(), |path| path.display().to_string());
    format!("{why}; the service is installed: read {log}, then `{command}`")
}

/// `tart_folders`: what is wrong with the Tart folders, a `fail` when it keeps jobs from
/// starting, `ok` when all that is said is a note; no row when there is nothing to say. Pinned by
/// `tests::should_fail_the_folder_check_only_when_a_problem_keeps_jobs_from_starting`.
fn tart_folders_check(problems: &[TartFolderProblem]) -> Option<Check> {
    if problems.is_empty() {
        return None;
    }
    let verdict = if problems.iter().any(|problem| problem.blocks) {
        Verdict::Fail
    } else if problems.iter().all(|problem| problem.note) {
        Verdict::Ok
    } else {
        Verdict::Warn
    };
    let found: Vec<&str> = problems
        .iter()
        .map(|problem| problem.message.as_str())
        .collect();
    Some(check("tart_folders", verdict, found.join(" ")))
}

/// `listing`: which host's listing keeps failing, since when, and what to look at. A failure
/// recovery waits for is a `fail`: nothing is admitted until it ends. Pinned by
/// `tests::should_name_the_host_the_time_and_what_to_check_when_a_listing_keeps_failing`.
fn listing_check(hosts: &[HostStatus]) -> Check {
    let mut verdict = Verdict::Ok;
    let mut found = Vec::new();
    for host in hosts {
        let Some(failing) = &host.failing_listing else {
            continue;
        };
        let (what, look) = if failing.listing == "vms" {
            (
                "VM",
                "that `tart list` answers for mayflyd's user with [provider] tart_home as TART_HOME, \
                 that `vms` in that folder, if there, is a folder that reads, that \
                 <state_dir>/images/bases*.json read and can be written (the disk is not full)",
            )
        } else {
            (
                "image",
                "that `tart list --source oci` and `tart get <base>` answer for mayflyd's user with \
                 [provider] tart_home as TART_HOME, within 30 s, that \
                 <state_dir>/images/bases.json reads",
            )
        };
        let (waits, severity) = if failing.recovery_waits {
            ("; recovery waits for it, so no job starts", Verdict::Fail)
        } else {
            (
                "; a lost base is not noticed until it answers",
                Verdict::Warn,
            )
        };
        if verdict != Verdict::Fail {
            verdict = severity;
        }
        found.push(format!(
            "the {what} listing of host {} has failed for {} s (since {} ms Unix time){waits}: \
             check {look}, and that its disk is mounted",
            host.host, failing.failing_for_secs, failing.since
        ));
    }
    if found.is_empty() {
        check("listing", verdict, "no listing keeps failing")
    } else {
        check("listing", verdict, found.join("; "))
    }
}

/// `images`: each image that waits, whose outcome is unknown, that failed or left something behind, or
/// that a process still holds, with what it is about. Pinned by
/// `tests::should_name_the_image_and_the_reason_when_one_needs_a_look`.
fn images_check(hosts: &[HostStatus]) -> Check {
    let images = hosts.iter().flat_map(|host| {
        host.images.iter().map(|image| {
            format!(
                "{} on host {}: {}",
                image.image,
                host.host,
                image_notes(image).join("; ")
            )
        })
    });
    let found: Vec<String> = images.collect();
    if found.is_empty() {
        check("images", Verdict::Ok, "no image waits or failed")
    } else {
        check("images", Verdict::Warn, found.join("; "))
    }
}

/// A warning for a host that takes no new job, only when there is one.
fn drain_check(hosts: &[HostStatus]) -> Option<Check> {
    let drained: Vec<String> = hosts
        .iter()
        .filter(|h| h.drain != "open")
        .map(|h| format!("{} is {}", h.host, h.drain))
        .collect();
    (!drained.is_empty()).then(|| {
        check(
            "drain",
            Verdict::Warn,
            format!(
                "{}: no new job runs until `mayfly host resume`",
                drained.join(", ")
            ),
        )
    })
}

/// What `doctor` says of `line`, the daemon's refusal of `subject` (the field and the path) for
/// a user `euid` that is `doctor`'s own (see the module's **Whose user**). `writable` judges the
/// file again for its owner, so that a root `doctor` still fails a file no user's `mayflyd` would
/// take. A root `doctor`'s warning gives no `chown`: giving a daemon user's private file to root
/// would stop that daemon reading it.
fn judged(
    subject: &str,
    fault: Fault,
    euid: u32,
    line: String,
    writable: impl FnOnce(u32) -> Option<String>,
) -> (Verdict, String) {
    let Fault::OwnedByOther { owner, .. } = fault else {
        return (Verdict::Fail, line);
    };
    if euid != 0 {
        return (
            Verdict::Fail,
            format!(
                "{line} (judged for uid {euid}, the user doctor runs as: run doctor as mayflyd's \
                 user before changing the owner)"
            ),
        );
    }
    if let Some(line) = writable(owner) {
        return (Verdict::Fail, line);
    }
    (
        Verdict::Warn,
        format!(
            "{subject} is owned by uid {owner}: doctor runs as root and cannot tell which user \
             mayflyd runs as; only a mayflyd run as uid {owner} accepts that owner, so run doctor \
             as mayflyd's user"
        ),
    )
}

/// The `config` check: the file read and judged once ([`Config::inspect`]), a refusal in the
/// daemon's own line, its parse problems beside it. Pinned by
/// `crates/mayfly-cli/tests/operator.rs::should_fail_doctor_when_the_config_is_writable`.
fn config_check(
    path: &Path,
    loaded: &Result<Config, LoadError>,
    fault: Option<Fault>,
    euid: u32,
) -> Check {
    let refusal = |fault| LoadError::Refused {
        path: path.to_path_buf(),
        fault,
    };
    let Some(fault) = fault else {
        return match loaded {
            Ok(_) => check("config", Verdict::Ok, "valid"),
            Err(e) => check("config", Verdict::Fail, e.to_string()),
        };
    };
    let subject = format!("config: {}", path.display());
    let line = refusal(fault).to_string();
    let (mut verdict, mut detail) = judged(&subject, fault, euid, line, |owner| {
        let (_, again) = Config::inspect(path, owner);
        again.map(|fault| refusal(fault).to_string())
    });
    if let Err(e) = loaded {
        verdict = Verdict::Fail;
        detail = format!("{detail}; {e}");
    }
    check("config", verdict, detail)
}

/// The user a refusal of `fault` is about, when it is about the owner.
fn other_owner(fault: Option<Fault>) -> Option<u32> {
    match fault {
        Some(Fault::OwnedByOther { owner, .. }) => Some(owner),
        _ => None,
    }
}

/// One pool's manifest as `doctor` sees it, or nothing to say, and its owner when that is why it
/// is refused.
fn manifest_finding(
    index: usize,
    path: &Path,
    euid: u32,
) -> Option<(Verdict, String, Option<u32>)> {
    // a missing one is left to the open, which says why
    if std::fs::metadata(path).is_ok_and(|m| !m.is_file()) {
        return Some((
            Verdict::Warn,
            format!(
                "pools[{index}].image_manifest: {}: not a regular file: not checked",
                path.display()
            ),
            None,
        ));
    }
    let lines = |error| {
        manifest::load_problems(index, error)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    };
    let error = manifest::open_trusted(path, euid).err()?;
    let ManifestLoadError::Refused { fault, .. } = &error else {
        return Some((Verdict::Fail, lines(error), None));
    };
    let (fault, subject) = (
        *fault,
        format!("pools[{index}].image_manifest: {}", path.display()),
    );
    let (verdict, line) = judged(&subject, fault, euid, lines(error), |owner| {
        manifest::open_trusted(path, owner).err().map(lines)
    });
    Some((verdict, line, other_owner(Some(fault))))
}

/// The `image_manifests` check: each pool's manifest opened as `mayflyd` opens it
/// ([`manifest::open_trusted`]), `fail` with the daemon's own line when it is refused or cannot
/// be opened. Its content is not judged here (`mayfly image verify`, and `mayflyd` at start).
/// What is not a regular file (a FIFO, a directory) is a `warn` and is not opened, so `doctor`
/// never waits on a FIFO. Without a configuration that loads there is no manifest to look at: a
/// `warn` that says so, as the `config` check does. A root `doctor` fails when `config_owner` and
/// the manifests' owners are two users besides root, since no `mayflyd` accepts both. Pinned by
/// `doctor::tests::should_fail_as_root_when_the_files_belong_to_two_users`,
/// `crates/mayfly-cli/tests/operator.rs::should_fail_doctor_when_a_pool_manifest_is_writable`,
/// `should_name_the_second_pool_when_only_its_manifest_is_writable`,
/// `should_warn_without_opening_it_when_a_manifest_is_not_a_regular_file` and
/// `should_say_there_was_nothing_to_check_when_doctor_has_no_config`.
fn manifests_check(
    loaded: Option<&Result<Config, LoadError>>,
    euid: u32,
    config_owner: Option<u32>,
) -> Check {
    let name = "image_manifests";
    let config = match loaded {
        None => {
            return check(
                name,
                Verdict::Warn,
                "no --config given: there was no image manifest to check",
            );
        }
        Some(Err(_)) => {
            return check(
                name,
                Verdict::Warn,
                "the configuration did not load: there was no image manifest to check",
            );
        }
        Some(Ok(config)) => config,
    };
    let mut owners: BTreeSet<u32> = config_owner.into_iter().collect();
    let mut findings: Vec<(Verdict, String)> = config
        .pools
        .iter()
        .enumerate()
        .filter_map(|(index, pool)| manifest_finding(index, &pool.image_manifest, euid))
        .map(|(verdict, line, owner)| {
            owners.extend(owner);
            (verdict, line)
        })
        .collect();
    if euid == 0 && owners.len() > 1 {
        let owners: Vec<String> = owners.iter().map(ToString::to_string).collect();
        findings.push((
            Verdict::Fail,
            format!(
                "the configuration and the manifests belong to more than one user besides root \
                 (uids {}), so no mayflyd accepts them all",
                owners.join(", ")
            ),
        ));
    }
    let verdict = if findings.iter().any(|(v, _)| *v == Verdict::Fail) {
        Verdict::Fail
    } else if findings.is_empty() {
        return check(
            name,
            Verdict::Ok,
            "every pool's manifest is owned by root or the user doctor runs as, and is not \
             writable by group or others",
        );
    } else {
        Verdict::Warn
    };
    // the failures first
    findings.sort_by_key(|(v, _)| *v != Verdict::Fail);
    let lines: Vec<String> = findings.into_iter().map(|(_, line)| line).collect();
    check(name, verdict, lines.join("; "))
}

/// The `folders` check: `warn` naming each folder above the configuration or a pool's manifest
/// that another user can write to ([`trusted_file::unsafe_folders`]); `mayflyd` starts all the
/// same. Without a configuration that loads the manifests are not known, which it says, as a
/// `warn`. Pinned by
/// `crates/mayfly-cli/tests/operator.rs::should_warn_in_doctor_when_others_can_write_a_folder_above`
/// and `should_say_the_manifests_folders_were_not_checked_when_the_config_does_not_load`.
fn folders_check(config: Option<&Path>, loaded: Option<&Result<Config, LoadError>>) -> Check {
    let name = "folders";
    let Some(path) = config else {
        return check(
            name,
            Verdict::Warn,
            "no --config given: there were no folders to check",
        );
    };
    let loaded = loaded.and_then(|loaded| loaded.as_ref().ok());
    let pools = loaded.map_or(&[][..], |config| &config.pools);
    let mut found = trusted_file::unsafe_folders(
        std::iter::once(path).chain(pools.iter().map(|pool| pool.image_manifest.as_path())),
    );
    if loaded.is_none() {
        found.push(
            "the configuration did not load: the manifests' folders were not checked".to_owned(),
        );
    }
    if found.is_empty() {
        return check(
            name,
            Verdict::Ok,
            "no folder above the configuration or a manifest lets another user swap it",
        );
    }
    check(name, Verdict::Warn, found.join("; "))
}

/// The `metrics` check: `status`'s metrics address (RT-04, ADR 0092). Always `ok`: the endpoint
/// is opt-in, so "metrics off" is a note, not a warning; an older daemon that reports no address
/// serves none either. Pinned by
/// `doctor::tests::should_note_metrics_off_when_no_endpoint_is_served`,
/// `crates/mayfly-cli/src/operate_tests.rs::should_report_each_check_when_doctor_meets_a_daemon_in_trouble`
/// and `crates/mayfly-cli/tests/operator.rs::should_report_every_check_when_doctor_runs_against_a_ready_daemon`.
#[must_use]
pub fn metrics_check(address: Option<&str>) -> Check {
    match address {
        Some(address) => check(
            "metrics",
            Verdict::Ok,
            format!("served at http://{address}/metrics (loopback only)"),
        ),
        None => check(
            "metrics",
            Verdict::Ok,
            "metrics off: `[metrics] listen` is not set, so nothing listens",
        ),
    }
}

/// The `github_trust` check: the daemon's answer to `trust` (GH-08). `fail` when the listeners
/// are stopped or held by the fork-PR setting (it is on, or GitHub denies its read) or the App
/// lacks a permission the options need; `warn` when a check is not done yet or could not be
/// made, a pool's runner group admits no public repository, or the App holds more than the
/// options need. Pinned by
/// `crates/mayfly-composition/tests/daemon.rs::github::should_refuse_every_pool_and_report_it_when_fork_workflows_run`,
/// `github::should_serve_no_pool_and_fail_doctor_when_the_fork_setting_is_denied`
/// and `doctor::tests::should_judge_each_trust_report_when_doctor_reads_it`.
fn trust_check(socket: &Path) -> Check {
    let answer = match client::request(socket, &Request::Trust) {
        Ok(answer) => answer,
        Err(e) => return check("github_trust", Verdict::Warn, e.to_string()),
    };
    if !answer.ok {
        return match answer.error {
            Some(e) if e.code == "unknown_command" => check(
                "github_trust",
                Verdict::Warn,
                "this mayflyd does not report its trust checks (it is older than this mayfly)",
            ),
            Some(e) => check("github_trust", Verdict::Warn, e.message),
            None => check("github_trust", Verdict::Warn, "refused"),
        };
    }
    match answer
        .result
        .and_then(|v| serde_json::from_value::<Trust>(v).ok())
    {
        Some(trust) => judge_trust(&trust),
        None => check(
            "github_trust",
            Verdict::Warn,
            "mayflyd answered a trust report this mayfly cannot read",
        ),
    }
}

/// The verdict on a [`Trust`] report (see [`trust_check`]).
#[must_use]
pub fn judge_trust(trust: &Trust) -> Check {
    let mut fails = Vec::new();
    let mut warns = Vec::new();
    match trust.fork_pr_setting.as_str() {
        "off" | "passed" => {}
        "refused" => fails.push(
            "the organisation runs workflows from fork pull requests in private repositories, so `check_fork_pr_setting` started no listener this run: no pool is served; turn that setting off, then restart mayflyd"
                .to_owned(),
        ),
        "denied" => fails.push(
            "GitHub refuses the fork-PR setting's read (403 or 404), so no listener starts while `check_fork_pr_setting` is on: grant the App \"Administration: Read\" in the organisation; it is read again"
                .to_owned(),
        ),
        "unread" => warns.push(
            "the fork-PR setting could not be read yet (no answer from GitHub); no listener starts until it is"
                .to_owned(),
        ),
        other => warns.push(format!("the fork-PR setting check is {other}")),
    }
    if !trust.missing_permissions.is_empty() {
        fails.push(format!(
            "the App lacks what the options need: {}",
            trust.missing_permissions.join(", ")
        ));
    }
    for pool in &trust.public_not_admitted {
        warns.push(format!(
            "pool {pool} has allowed repositories but its runner group admits no public repository: if one of them is public, GitHub routes its jobs nothing; allow public repositories in the group"
        ));
    }
    for (pool, code) in &trust.unreported {
        warns.push(format!(
            "pool {pool}: its runner group could not be read ({code})"
        ));
    }
    if !trust.excess_permissions.is_empty() {
        warns.push(format!(
            "the App holds more than the options need: {} (ADR 0045)",
            trust.excess_permissions.join(", ")
        ));
    }
    if !trust.permissions_read {
        warns.push("the App's permissions have not been read yet".to_owned());
    }
    let verdict = if !fails.is_empty() {
        Verdict::Fail
    } else if !warns.is_empty() {
        Verdict::Warn
    } else {
        Verdict::Ok
    };
    let detail = if fails.is_empty() && warns.is_empty() {
        "the start-up trust checks passed".to_owned()
    } else {
        fails
            .into_iter()
            .chain(warns)
            .collect::<Vec<_>>()
            .join("; ")
    };
    check("github_trust", verdict, detail)
}

/// The `reaper` check: the daemon's answer to `reaper` (RT-07). Pinned by
/// `crates/mayfly-cli/src/operate_tests.rs::should_report_each_check_when_doctor_meets_a_daemon_in_trouble`.
fn reaper_check(socket: &Path) -> Check {
    let answer = match client::request(socket, &Request::Reaper) {
        Ok(answer) => answer,
        Err(e) => return check("reaper", Verdict::Warn, e.to_string()),
    };
    if !answer.ok {
        return match answer.error {
            Some(e) if e.code == "unknown_command" => check(
                "reaper",
                Verdict::Warn,
                "this mayflyd does not report the reaper (it is older than this mayfly)",
            ),
            Some(e) => check("reaper", Verdict::Warn, e.message),
            None => check("reaper", Verdict::Warn, "refused"),
        };
    }
    let Some(reaper) = answer
        .result
        .and_then(|v| serde_json::from_value::<Reaper>(v).ok())
    else {
        return check(
            "reaper",
            Verdict::Warn,
            "mayflyd answered a reaper report this mayfly cannot read",
        );
    };
    let failed = reaper
        .failure
        .as_deref()
        .map(|code| format!("; its last listing failed ({code})"))
        .unwrap_or_default();
    match reaper.last {
        None => check(
            "reaper",
            Verdict::Warn,
            format!("GitHub's runners have not been listed yet{failed}"),
        ),
        Some(sweep) if sweep.unrecognised.is_empty() => check(
            "reaper",
            if failed.is_empty() {
                Verdict::Ok
            } else {
                Verdict::Warn
            },
            format!(
                "the last sweep listed {} runner(s), none unrecognised{failed}",
                sweep.listed
            ),
        ),
        Some(sweep) => {
            let named: Vec<String> = sweep
                .unrecognised
                .iter()
                .map(|r| format!("{} (id {})", r.name, r.id))
                .collect();
            check(
                "reaper",
                Verdict::Warn,
                format!(
                    "{} runner(s) of mayfly's name shape that no registration recorded: {}; mayfly never removes them: check each and remove it by hand{failed}",
                    named.len(),
                    named.join(", ")
                ),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::operator::wire::{FailingListing, ImageOnHost};

    #[test]
    fn should_name_the_image_and_the_reason_when_one_needs_a_look() {
        // given
        let host = |images| HostStatus {
            host: "mac-1".to_owned(),
            admission_open: true,
            drain: "open".to_owned(),
            leases: 0,
            unknown_placements: 0,
            failing_listing: None,
            images,
        };
        let left = ImageOnHost {
            image: "sha256:ab".to_owned(),
            phase: "failed".to_owned(),
            pinned: true,
            waiting_for_host: None,
            unknown_since: None,
            fruitless_tries: None,
            next_try_in_secs: None,
            left_behind: vec!["mfb-1".to_owned()],
            held_by: Vec::new(),
        };

        // when
        let none = images_check(&[host(Vec::new())]);
        let found = images_check(&[host(Vec::new()), host(vec![left])]);

        // then
        assert_eq!(none.verdict, Verdict::Ok);
        assert_eq!(found.verdict, Verdict::Warn);
        for part in ["mac-1", "sha256:ab", "mfb-1", "runbook"] {
            assert!(found.detail.contains(part), "{part}: {}", found.detail);
        }
    }

    #[test]
    fn should_name_the_folder_when_vms_wait_for_it() {
        // given
        let waiting = |vm: &str| UnreadFolder {
            attempt: "a1".to_owned(),
            pool: "mac".to_owned(),
            vm: vm.to_owned(),
            folders: vec!["/vms/tart".to_owned()],
            since: 7,
            note: "waits".to_owned(),
        };

        // when
        let found = unread_folder_check(&[waiting("mf-1"), waiting("mf-2")]);

        // then
        assert_eq!(unread_folder_check(&[]), None);
        assert!(found.is_some_and(|c| {
            c.verdict == Verdict::Warn
                && c.detail.contains("the next step for 2 VM(s).")
                && c.detail.contains("through Tart in /vms/tart:")
                && c.detail.contains("still works on it")
                && c.detail.contains("try `tart list`")
        }));
    }

    #[test]
    fn should_warn_of_a_drain_only_when_a_host_takes_no_new_job() {
        // given
        let host = |drain: &str| HostStatus {
            host: "mac-1".to_owned(),
            admission_open: drain == "open",
            drain: drain.to_owned(),
            leases: 0,
            unknown_placements: 0,
            failing_listing: None,
            images: Vec::new(),
        };

        // when
        let open = drain_check(&[host("open")]);
        let drained = drain_check(&[host("open"), host("drained")]);

        // then
        assert_eq!(open, None);
        assert!(drained.is_some_and(|c| {
            c.verdict == Verdict::Warn && c.detail.contains("mayfly host resume")
        }));
    }

    #[test]
    fn should_name_the_host_the_time_and_what_to_check_when_a_listing_keeps_failing() {
        // given: a host whose VM listing fails after recovery, and one with no failure
        let host = |failing_listing| HostStatus {
            host: "mac-1".to_owned(),
            admission_open: true,
            drain: "open".to_owned(),
            leases: 0,
            unknown_placements: 0,
            failing_listing,
            images: Vec::new(),
        };
        let failing = |recovery_waits| {
            Some(FailingListing {
                listing: "vms".to_owned(),
                since: 5_000,
                failing_for_secs: 90,
                recovery_waits,
            })
        };

        // when
        let none = listing_check(&[host(None)]);
        let after = listing_check(&[host(failing(false))]);
        let held = listing_check(&[host(failing(true))]);

        // then: ok, a warning, and a failure while recovery waits
        assert_eq!(none.verdict, Verdict::Ok);
        assert_eq!(after.verdict, Verdict::Warn);
        assert_eq!(held.verdict, Verdict::Fail);
        for part in [
            "mac-1",
            "90 s",
            "since 5000 ms",
            "tart list",
            "recovery waits",
        ] {
            assert!(held.detail.contains(part), "{part}: {}", held.detail);
        }
    }

    #[test]
    fn should_say_only_what_it_can_when_the_owner_is_another_user() {
        // given: the daemon's line, for a file of uid 502
        let other = |euid| Fault::OwnedByOther { owner: 502, euid };
        let line = || "the daemon's line".to_owned();
        let not_writable = |owner| {
            assert_eq!(owner, 502);
            None
        };

        // when
        let ask = |fault, euid, writable: Option<String>| {
            judged("config: /c", fault, euid, line(), |_| writable)
        };
        let as_a_user = ask(other(501), 501, None);
        let as_root = judged("config: /c", other(0), 0, line(), not_writable);
        let as_root_over_a_writable = ask(other(0), 0, Some("chmod".to_owned()));
        let mode = Fault::Writable {
            mode: 0o664,
            sudo: false,
        };
        let writable = ask(mode, 0, None);

        // then: a user's doctor fails and names whom it judged for; root's cannot tell and gives
        // no `chown`, unless no user's mayflyd would take the file; the mode does not depend on
        // who asks
        assert_eq!(
            as_a_user,
            (
                Verdict::Fail,
                "the daemon's line (judged for uid 501, the user doctor runs as: run doctor as \
                 mayflyd's user before changing the owner)"
                    .to_owned()
            )
        );
        assert_eq!(
            as_root,
            (
                Verdict::Warn,
                "config: /c is owned by uid 502: doctor runs as root and cannot tell which user \
                 mayflyd runs as; only a mayflyd run as uid 502 accepts that owner, so run doctor \
                 as mayflyd's user"
                    .to_owned()
            )
        );
        assert_eq!(as_root_over_a_writable, (Verdict::Fail, "chmod".to_owned()));
        assert_eq!(writable, (Verdict::Fail, line()));
    }

    #[test]
    fn should_fail_as_root_when_the_files_belong_to_two_users() {
        // given: a manifest of one user and a configuration of another; only root can give a file
        // away, anyone else asks as root over its own
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let manifest = dir.path().join("lin.toml");
        std::fs::write(&manifest, "").unwrap_or_else(|e| panic!("{e}"));
        // whatever the umask: a file others may write is refused before its owner is judged
        std::fs::set_permissions(
            &manifest,
            std::os::unix::fs::PermissionsExt::from_mode(0o644),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let me = trusted_file::effective_uid();
        let owner = if me == 0 {
            std::os::unix::fs::chown(&manifest, Some(65534), None)
                .unwrap_or_else(|e| panic!("{e}"));
            65534
        } else {
            me
        };
        let minimal = include_str!("../../tests/fixtures/config/valid/minimal.toml").replace(
            "/etc/mayfly/images/mac.toml",
            &manifest.display().to_string(),
        );
        let loaded = Ok(Config::parse(&minimal).unwrap_or_else(|e| panic!("{e}")));

        // when
        let [same, two] = [owner, owner - 1]
            .map(|config_owner| manifests_check(Some(&loaded), 0, Some(config_owner)));

        // then
        let expected = format!(
            "more than one user besides root (uids {}, {owner}), so no mayflyd accepts them all",
            owner - 1
        );
        assert_eq!(
            (same.verdict, two.verdict),
            (Verdict::Warn, Verdict::Fail),
            "{}",
            same.detail
        );
        assert!(two.detail.contains(&expected), "{}", two.detail);
        assert!(!two.detail.contains("chown"), "{}", two.detail);
    }

    #[test]
    fn should_judge_each_trust_report_when_doctor_reads_it() {
        // given
        let passed = Trust {
            fork_pr_setting: "off".to_owned(),
            permissions_read: true,
            ..Trust::default()
        };
        let refused = Trust {
            fork_pr_setting: "refused".to_owned(),
            ..passed.clone()
        };
        let missing = Trust {
            missing_permissions: vec!["actions: write".to_owned()],
            ..passed.clone()
        };
        let denied = Trust {
            fork_pr_setting: "denied".to_owned(),
            ..passed.clone()
        };
        let unrouted = Trust {
            public_not_admitted: BTreeSet::from(["mac".to_owned()]),
            ..passed.clone()
        };
        let excess = Trust {
            excess_permissions: vec!["contents: read".to_owned()],
            ..passed.clone()
        };

        // when
        let verdicts: Vec<Verdict> = [&passed, &refused, &denied, &missing, &unrouted, &excess]
            .into_iter()
            .map(|t| judge_trust(t).verdict)
            .collect();

        // then
        assert_eq!(
            verdicts,
            [
                Verdict::Ok,
                Verdict::Fail,
                Verdict::Fail,
                Verdict::Fail,
                Verdict::Warn,
                Verdict::Warn
            ]
        );
        let unrouted = judge_trust(&unrouted).detail;
        assert!(
            unrouted.contains(
                "pool mac has allowed repositories but its runner group admits no public repository"
            ),
            "{unrouted}"
        );
        assert!(
            judge_trust(&denied).detail.contains("Administration: Read"),
            "{}",
            judge_trust(&denied).detail
        );
    }

    #[test]
    fn should_note_metrics_off_when_no_endpoint_is_served() {
        // given
        let (off, on) = (None, Some("127.0.0.1:9464"));

        // when
        let (off, on) = (metrics_check(off), metrics_check(on));

        // then
        assert_eq!((off.verdict, on.verdict), (Verdict::Ok, Verdict::Ok));
        assert!(off.detail.starts_with("metrics off"), "{}", off.detail);
        assert_eq!(
            on.detail,
            "served at http://127.0.0.1:9464/metrics (loopback only)"
        );
    }

    #[test]
    fn should_warn_when_a_trust_check_is_not_done_or_could_not_be_made() {
        // given: the fork setting unread, then pending; a pool's report failed; permissions not
        // read
        let unread = Trust {
            fork_pr_setting: "unread".to_owned(),
            permissions_read: true,
            ..Trust::default()
        };
        let pending = Trust {
            fork_pr_setting: "pending".to_owned(),
            unreported: BTreeMap::from([("mac".to_owned(), "unavailable".to_owned())]),
            ..Trust::default()
        };

        // when
        let (unread, pending) = (judge_trust(&unread), judge_trust(&pending));

        // then
        assert_eq!(
            (unread.verdict, pending.verdict),
            (Verdict::Warn, Verdict::Warn)
        );
        assert!(
            unread.detail.contains("no listener starts"),
            "{}",
            unread.detail
        );
        for part in ["pending", "pool mac", "unavailable", "not been read"] {
            assert!(pending.detail.contains(part), "{}", pending.detail);
        }
    }

    fn hint(service: Result<State, String>, euid: u32) -> String {
        let log = Some(PathBuf::from("/logs/mayflyd.log"));
        service_hint("down".to_owned(), Some(service), log, euid)
    }

    #[test]
    fn should_print_no_command_when_it_would_be_a_guess_or_roots() {
        // given
        let installed = |loaded| {
            Ok(State::Installed {
                loaded,
                next: NextStart::AsInstalled,
            })
        };

        // when
        let loaded = hint(installed(true), 501);
        let unloaded = hint(installed(false), 501);
        let root = hint(installed(true), 0);
        let unknown = hint(Err("print failed".to_owned()), 501);
        let absent = hint(Ok(State::NotInstalled), 501);
        // a restart would start nothing, so none is advised
        let moved = hint(
            Ok(State::Installed {
                loaded: true,
                next: NextStart::Moved {
                    config: "/c".into(),
                    recorded: Vec::new(),
                    configured: Box::default(),
                },
            }),
            501,
        );

        // then
        assert!(
            loaded.contains("read /logs/mayflyd.log, then `launchctl kickstart gui/501/"),
            "{loaded}"
        );
        assert!(
            unloaded.contains("launchctl bootstrap gui/501 "),
            "{unloaded}"
        );
        for line in [&root, &unknown] {
            assert!(!line.contains("launchctl"), "{line}");
            assert!(!line.contains("is installed:"), "{line}");
            assert!(line.contains("run doctor as mayflyd's user"), "{line}");
        }
        assert_eq!((absent.as_str(), moved.as_str()), ("down", "down"));
    }

    #[test]
    fn should_fail_the_folder_check_only_when_a_problem_keeps_jobs_from_starting() {
        // given
        let problem = |blocks| TartFolderProblem {
            folders: vec!["/a".to_owned()],
            blocks,
            note: false,
            message: "about /a".to_owned(),
        };
        let note = TartFolderProblem {
            note: true,
            ..problem(false)
        };

        // when
        let found = [
            vec![],
            vec![problem(false)],
            vec![problem(false), problem(true)],
            vec![note.clone()],
            vec![note, problem(false)],
        ]
        .map(|problems| tart_folders_check(&problems).map(|found| found.verdict));

        // then
        let said = [Verdict::Warn, Verdict::Fail, Verdict::Ok, Verdict::Warn].map(Some);
        assert_eq!(found[0], None);
        assert_eq!(found[1..], said);
    }
}
