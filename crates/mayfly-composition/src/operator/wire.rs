//! The operator socket's wire format, API 1 (plan §11, RT-03): one JSON document per line
//! (NDJSON) each way over the `0600` Unix socket.
//!
//! A request is one line, `{"api":1,"command":"<command>", ...}` ([`Request`]); the daemon
//! answers with one line ([`Answer`]), or for `events` with one line per event until either side
//! closes. An answer is `{"api":1,"ok":true,"result":{...}}` or
//! `{"api":1,"ok":false,"error":{"code":"<snake_case>","message":"..."}}`.
//!
//! **A compatibility surface** (`doc/event-store.md` §6, "is an older build that ignores this
//! still correct?"). Fields are only ever added, optional on the side that reads them, and
//! never renamed: both ends ignore fields they do not know (no `deny_unknown_fields`), so an
//! older CLI reads a newer daemon's status and an older daemon serves a newer CLI's request.
//! A command an older daemon does not know is answered `unknown_command`, never guessed at; a
//! request of a higher `api` than the daemon serves is answered `unsupported_api`. Nothing a
//! client sends names an actor: the daemon decides every mutating command under the peer's uid
//! read from the connection (KER-10F). Pinned by
//! `tests/operator.rs::should_ignore_an_unknown_field_when_a_newer_client_sends_one` and
//! `should_answer_unknown_command_when_the_daemon_does_not_know_it`.

use std::collections::{BTreeMap, BTreeSet};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
pub use serde_json::Value;

/// The API version this build speaks.
pub const API: u32 = 1;

/// A request, tagged by `command`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Request {
    /// `mayfly status`: [`Status`].
    Status,
    /// `mayfly vm list`: [`VmList`].
    VmList,
    /// `mayfly pool list`: [`PoolList`].
    PoolList,
    /// `mayfly pool pause <pool>`.
    PoolPause {
        /// The pool.
        pool: String,
    },
    /// `mayfly pool resume <pool>`.
    PoolResume {
        /// The pool.
        pool: String,
    },
    /// `mayfly pool drain <pool>`.
    PoolDrain {
        /// The pool.
        pool: String,
    },
    /// `mayfly pool reset-breaker <pool> [--digest <digest>]`: [`Reset`].
    PoolResetBreaker {
        /// The pool.
        pool: String,
        /// The digest whose breaker to reset; absent, every tripped one.
        #[serde(default)]
        digest: Option<String>,
    },
    /// `mayfly host drain [--deadline <duration>]`: this daemon's host.
    HostDrain {
        /// Seconds busy attempts are given; absent, [`DEFAULT_DRAIN_SECS`].
        #[serde(default)]
        deadline_secs: Option<u64>,
    },
    /// `mayfly host resume`: this daemon's host.
    HostResume,
    /// `mayfly events [--follow] [--since <duration>]`: [`EventLine`]s, history first; with
    /// `follow`, a [`Following`] line comes first.
    Events {
        /// Keep the connection open and send each newly committed event.
        #[serde(default)]
        follow: bool,
        /// History: the events recorded in the last this many seconds (at most
        /// [`MAX_SINCE_SECS`]), first.
        #[serde(default)]
        since_secs: Option<u64>,
    },
    /// `mayfly doctor`'s ask of the reaper (RT-07): a sweep within P14's hourly budget, then
    /// [`Reaper`]. An older daemon answers `unknown_command`.
    Reaper,
    /// `mayfly doctor`'s ask of the trust checks (GH-08): [`Trust`]. An older daemon answers
    /// `unknown_command`.
    Trust,
    /// `mayfly quarantine list` (CP-06): [`QuarantineList`]. An older daemon answers this and
    /// the two below `unknown_command`.
    QuarantineList,
    /// `mayfly quarantine inspect <attempt>`: [`QuarantinedVm`]. An open case records who
    /// looked.
    QuarantineInspect {
        /// The attempt, which names its case.
        attempt: String,
    },
    /// `mayfly quarantine resolve <attempt> --delete|--release|--keep`.
    QuarantineResolve {
        /// The attempt, which names its case.
        attempt: String,
        /// What becomes of the VM.
        resolution: QuarantineResolution,
    },
}

/// How an operator resolves a quarantine case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuarantineResolution {
    /// Stop and delete the VM, with its ownership proof.
    Delete,
    /// Close the case of a VM that is gone: refused until a listing taken since shows it absent.
    Release,
    /// Close the case and keep the VM, its disk and its slot as they are.
    Keep,
}

/// The longest history `events --since` reads: seven days. Reading history enumerates every
/// stream (there is no journal query by time yet, RT-09), so the window is bounded.
pub const MAX_SINCE_SECS: u64 = 7 * 86_400;

/// The drain deadline when the operator names none: six hours, GitHub-hosted runners' own job
/// limit, so a typical job finishes; past it the drain alerts and never forces (P23).
pub const DEFAULT_DRAIN_SECS: u64 = 6 * 3600;

impl Request {
    /// The request as its line's document: the command's fields and `"api"`.
    #[must_use]
    pub fn to_document(&self) -> Value {
        let mut document = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Value::Object(map) = &mut document {
            map.insert("api".to_owned(), Value::from(API));
        }
        document
    }
}

/// Every command this build serves, as `command` names it.
pub const COMMANDS: &[&str] = &[
    "status",
    "vm_list",
    "pool_list",
    "pool_pause",
    "pool_resume",
    "pool_drain",
    "pool_reset_breaker",
    "host_drain",
    "host_resume",
    "events",
    "reaper",
    "trust",
    "quarantine_list",
    "quarantine_inspect",
    "quarantine_resolve",
];

/// Why a request was not served.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    /// A fixed `snake_case` code: `unauthorised`, `busy` (every connection slot is taken: try
    /// again; the CLI exits 75), `bad_request`, `unknown_command`, `unsupported_api`,
    /// `not_running`, `query_failed`, `save_failed`, or an aggregate's refusal code
    /// (`already_paused`, `not_tripped`, `operator_only`, ...).
    pub code: String,
    /// What to do about it, for a person.
    pub message: String,
}

/// One answer line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    /// The API version of the daemon that answered.
    pub api: u32,
    /// Whether the request was served.
    pub ok: bool,
    /// What it returned, when served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Why not, when not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
}

impl Answer {
    /// A served request's answer.
    #[must_use]
    pub fn served<T: Serialize>(result: &T) -> Self {
        Self {
            api: API,
            ok: true,
            result: Some(serde_json::to_value(result).unwrap_or(Value::Null)),
            error: None,
        }
    }

    /// A refused request's answer.
    #[must_use]
    pub fn failed(code: &str, message: impl Into<String>) -> Self {
        Self {
            api: API,
            ok: false,
            result: None,
            error: Some(Failure {
                code: code.to_owned(),
                message: message.into(),
            }),
        }
    }
}

/// `status`. The fleet's fields are read from the journal's committed projection rows when the
/// request is served (each projection page by page, not one snapshot: `mayfly_control::queries`),
/// the run from the `HostRun` stream; the sizing and the metrics address come from the daemon's
/// start-up (its host reading and its bound listener), not from the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// This daemon's host id.
    pub host: String,
    /// This daemon's build version.
    pub version: String,
    /// The current run.
    pub run: RunStatus,
    /// The host's sizing in effect at start-up, each value with its source (RT-06): what
    /// `mayflyd` wrote to stderr until RT-03.
    pub sizing: Vec<SizingValue>,
    /// Listed images whose disk did not measure at start-up (their disk is unknown).
    pub unmeasured_images: Vec<String>,
    /// Every configured pool, by name.
    pub pools: Vec<PoolStatus>,
    /// Every registered host, by id.
    pub hosts: Vec<HostStatus>,
    /// The attempts.
    pub attempts: AttemptStatus,
    /// The metrics endpoint's address when `[metrics] listen` serves one (RT-04, ADR 0092):
    /// loopback only, shown so a widened listener is never invisible (philosophy §8). Absent
    /// when none is served; an older client ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<String>,
    /// What is wrong with the Tart folders, when the service uses more than one or used one it
    /// cannot manage. Absent when nothing is, and from a daemon older than this field; an older
    /// client ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tart_folders: Vec<TartFolderProblem>,
    /// The VMs in each Tart folder, when the service uses more than one. Absent otherwise, and
    /// from a daemon older than this field; an older client ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vm_folders: Vec<FolderVms>,
    /// The former Tart folders in which a base is still being settled: it was being built or
    /// deleted when `tart_home` changed. `drained` says nothing of bases. Absent when none is,
    /// and from a daemon older than this field; an older client ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settling_bases: Vec<String>,
    /// The quarantined bases in former Tart folders: mayfly never deletes them, and no other
    /// view names them. Absent when there is none, and from a daemon older than this field; an
    /// older client ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quarantined_former_bases: Vec<FormerBase>,
}

/// A base in a former Tart folder, in [`Status::quarantined_former_bases`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormerBase {
    /// The folder.
    pub folder: String,
    /// The base's name (`mfb-…`).
    pub base: String,
}

/// The VMs one Tart folder held at the last listing, in [`Status::vm_folders`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderVms {
    /// The folder.
    pub folder: String,
    /// The VMs' names, in order.
    pub vms: Vec<String>,
}

/// The run of a [`Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStatus {
    /// The run's number, from 1.
    pub number: u64,
    /// The run's epoch (0 before it is minted).
    pub epoch: u64,
    /// `starting`, `recovering`, `operating`, `shutting_down` or `ended` (the `HostRun`
    /// aggregate's phase).
    pub phase: String,
    /// **The run's ready signal**: `true` once this run reported its ready line, with exactly
    /// the ready line's promise (`mayfly_composition::daemon::Ready`: recovery finished, the
    /// host side's consumers caught up once (the attempt saga, the directive relay and the
    /// placement relay; not the GitHub side's), one terms pass completed); `false` before it and
    /// from the start of every later run until that run's line. It is not derived from `phase`:
    /// `phase` reads `operating` as soon as recovery completed, before the consumers and the
    /// terms pass that `ready` also waits for, so wait on `ready`, never on `phase`.
    pub ready: bool,
    /// `true` while recovery waits for the image listing alone: **finished VMs are being cleaned
    /// up; nothing is admitted**. Set once the attempt saga and the directive relay first caught
    /// up, and `false` once recovery completed. Left out of the answer while `false`, so an
    /// absent field means: not in that state, or an older `mayflyd`.
    /// Pinned by `crates/mayfly-cli/tests/e2e_mayflyd/lost_base.rs::should_delete_the_finished_vm_and_admit_nothing_when_the_images_cannot_be_listed`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cleanup: bool,
    /// Why the host is in safe mode (`epoch_below_floor`, `unknown_event_kind`,
    /// `verification_failed`, `crash_loop`), or `null` when it is not.
    pub safe_mode: Option<String>,
    /// What a safe mode means and what there is to do, where `mayflyd` can say more than the
    /// name: today only for `epoch_below_floor`. Also absent from an older `mayflyd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safe_mode_detail: Option<String>,
    /// Why no VM is made or started and no image base is built for want of a record: the
    /// session's epoch floor is not in the service's records, naming the file and what to do.
    /// Finished VMs are still deleted, and something else may hold as well. Absent while the
    /// floor is noted, where the data plane runs in another process (`--role control`) and from
    /// an older `mayflyd`.
    /// Pinned by
    /// `tests/daemon.rs::should_make_no_vm_until_the_floor_is_noted_when_the_records_cannot_be_written`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unnoted: Option<String>,
}

/// One sizing value of a [`Status`], exactly as the start-up report had it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizingValue {
    /// The `[host]` key.
    pub key: String,
    /// The value in the key's unit, `per_image`, or `unknown`.
    pub value: String,
    /// `configured`, `configured_capped_at_apple_limit`, `measured`, `manifest`,
    /// `apple_limit` or `default`.
    pub source: String,
    /// Why it is unknown (`cpus_unreadable`, `probe_unreadable`), when it is.
    pub reason: Option<String>,
}

/// One pool of a [`Status`] or [`PoolList`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolStatus {
    /// The pool.
    pub name: String,
    /// `active`, `paused`, `draining`, `drained`, `decommissioned` or `unconfigured`.
    pub mode: String,
    /// The digest the pool is pinned to.
    pub image: Option<String>,
    /// Its `max_running`.
    pub max_running: Option<u32>,
    /// Its `min_prepared`.
    pub min_prepared: Option<u32>,
    /// Its tripped breakers.
    pub tripped: Vec<Tripped>,
    /// **Where the pool can run** (VER-09's signal): one entry per registered host. The
    /// pool is admitted on a host once `terms_open` is `true` and `placement` is
    /// `materialised`; `leases` counts the slots the host has reserved for it.
    pub hosts: Vec<PoolOnHost>,
}

/// A tripped breaker of a [`PoolStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tripped {
    /// The image.
    pub digest: String,
    /// When it tripped, Unix-epoch milliseconds.
    pub at: u64,
}

/// A pool on a host, in [`PoolStatus::hosts`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolOnHost {
    /// The host.
    pub host: String,
    /// Whether the host holds the pool's terms open (P4, CP-08): the `Host` stream's committed
    /// terms for the pool as its projection row reads now.
    pub terms_open: bool,
    /// The phase of the placement of the pool's pinned image on the host, from its committed
    /// projection row (`wanted`, `pulling`, `pulled`, `materialised`, `evicting`, `evicted`,
    /// `failed`), or `null` when the pool pins nothing or nothing was requested there.
    /// `failed` is final for that pin on that host (a refused pull or first materialisation).
    pub placement: Option<String>,
    /// The live leases the host holds for the pool (reserved, activated or quarantined), from
    /// the committed `slots` rows: at least 1 once the reconciler reserved for the pool there.
    pub leases: u32,
}

/// One host of a [`Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostStatus {
    /// The host.
    pub host: String,
    /// Whether its admission gate is open.
    pub admission_open: bool,
    /// `open`, `draining` or `drained`.
    pub drain: String,
    /// Its live leases.
    pub leases: u32,
    /// Its image placements whose pending pull, materialisation or eviction has an unknown
    /// outcome (I10): its deadline passed unanswered, or the run that sent it ended (DP-08), until
    /// an observation resolves it. A pool is admissible on a host only once its pin's base is
    /// materialised there, so an unknown pull or first materialisation keeps it out
    /// (`mayfly-control-domain`'s
    /// `tests/reconcile.rs::should_start_a_reserved_lease_only_when_its_host_admits_and_its_pin_is_placed`).
    /// `0` from a daemon older than this field
    /// (`tests::should_read_no_unknown_placements_when_an_older_daemon_omits_the_field`).
    #[serde(default)]
    pub unknown_placements: u32,
    /// The listing of this host's data plane that failed on its last pass, when one did: what
    /// recovery, and recording a base as lost, wait for. Absent when none fails, and from a
    /// daemon older than this field; an older client ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failing_listing: Option<FailingListing>,
    /// Its images that wait, whose outcome is unknown, that failed or left something behind, or
    /// that something still works on. An image no pool pins is among them only for what mayfly still does
    /// about it or left on the disk. Absent when there is none, and from a daemon older than this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageOnHost>,
}

/// An image on a host that needs a look, in [`HostStatus::images`]. [`image_notes`] says it in words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageOnHost {
    /// The image's digest.
    pub image: String,
    /// The placement's phase, as in [`PoolOnHost::placement`].
    pub phase: String,
    /// Whether a pool pins it: without, it is neither pulled nor built.
    pub pinned: bool,
    /// Its wait for the host, which declined the last try: `waiting_for_host`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for_host: Option<HostWait>,
    /// Since when the outcome of its latest directive is unknown, Unix-epoch milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_since: Option<u64>,
    /// How many tries in a row came to nothing: mayfly was stopped in the middle of one, or the eviction was
    /// refused. Absent from the answer after one that ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fruitless_tries: Option<u32>,
    /// When it is tried again at the latest: a report that shows room, or another pin, comes first. Absent
    /// while a try is due or under way, and when none is to come.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_try_in_secs: Option<u64>,
    /// The VMs that stand under a base's name and are no base mayfly can use, as far as the host's last
    /// listing has them. It deletes none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_behind: Vec<String>,
    /// What the host's last listing named as still at work on it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_by: Vec<HeldBy>,
}

/// Why and until when an image waits, in [`ImageOnHost`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostWait {
    /// `insufficient_resources`, `capacity_unknown`, `safe_mode`, `deadline_expired` or `busy`.
    pub reason: String,
    /// `vm_slots`, `macos_guests`, `memory` or `disk`, for the first two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimension: Option<String>,
    /// The first decline in a row, Unix-epoch milliseconds.
    pub since: u64,
    /// How many in a row.
    pub declines: u32,
}

/// What is still at work on an image or a base, in [`ImageOnHost`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldBy {
    /// The base's name; absent for the image itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// `queue` (a directive of this run) or `process` (one that outlived the run it was started in).
    pub by: String,
    /// The process, when it wrote its id down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

/// What `image` waits for or left behind, a sentence for each. Pinned by
/// `tests::should_say_what_an_image_waits_for_when_it_needs_a_look`.
#[must_use]
pub fn image_notes(image: &ImageOnHost) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(wait) = &image.waiting_for_host {
        let short = wait.dimension.as_deref().unwrap_or("room");
        let why = match wait.reason.as_str() {
            "insufficient_resources" => format!("there is not enough {short}"),
            "capacity_unknown" => format!("the host does not know its free {short}"),
            "safe_mode" => "the host is in safe mode".to_owned(),
            "deadline_expired" => "the host did not get to it in time".to_owned(),
            "busy" => "something else holds it".to_owned(),
            other => other.to_owned(),
        };
        notes.push(format!("waits: {why} (declined {} time(s))", wait.declines));
    }
    if let Some(tries) = image.fruitless_tries {
        notes.push(format!(
            "the last step came to nothing {tries} time(s) in a row: it was cut off, or the host refused to \
             evict the base; the host's log says more"
        ));
    }
    if let Some(secs) = image.next_try_in_secs {
        notes.push(format!("tried again in {secs} s at the latest"));
    }
    if image.unknown_since.is_some() {
        notes.push("it is not known yet what became of the last step".to_owned());
    }
    for held in &image.held_by {
        let what = held.base.as_deref().unwrap_or("the image");
        notes.push(match (held.by.as_str(), held.pid) {
            ("process", Some(pid)) => {
                format!("process {pid}, which an earlier mayflyd started, still works on {what}")
            }
            ("process", None) => format!(
                "a process that an earlier mayflyd started still works on {what}; its id is not known"
            ),
            _ => format!("the host has yet to finish its work on {what}, and goes on by itself"),
        });
    }
    for base in &image.left_behind {
        notes.push(format!(
            "the VM {base} is there and is no base mayfly can use; mayfly keeps it: see `A \
             quarantined base` in doc/runbook.md"
        ));
    }
    if image.pinned && image.phase == "failed" {
        notes.push(
            "failed, and tried again once it is pinned anew: see `An image's placement is failed` in \
             doc/runbook.md"
                .to_owned(),
        );
    }
    notes
}

/// Something wrong with a `TART_HOME` the service uses, in [`Status::tart_folders`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TartFolderProblem {
    /// The folders it is about.
    pub folders: Vec<String>,
    /// No new job starts while it lasts.
    pub blocks: bool,
    /// Nothing is to do about it: it is only said.
    #[serde(default)]
    pub note: bool,
    /// What is wrong, what it holds back and what ends it, for an operator.
    pub message: String,
}

/// A listing that keeps failing, in [`HostStatus::failing_listing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailingListing {
    /// `vms` (`tart list` of the VMs) or `images` (the image store: pulled images and bases).
    pub listing: String,
    /// When the first pass that failed in a row ran, Unix-epoch milliseconds.
    pub since: u64,
    /// How long ago that was when `status` was answered, in seconds.
    pub failing_for_secs: u64,
    /// The run's recovery has not completed and waits for this listing.
    pub recovery_waits: bool,
}

/// The attempts of a [`Status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptStatus {
    /// How many attempts are in each phase.
    pub by_phase: BTreeMap<String, u32>,
    /// Directives in flight whose outcome is unknown (I10).
    pub unknown_effects: u32,
    /// Attempts whose VM vanished outside mayfly (DEC-07, ADR 0066 amended).
    pub desync: Vec<Desync>,
    /// The quarantine cases that wait for an operator (CP-06). Absent when there is none; an
    /// older client ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quarantine_cases: Vec<OpenCase>,
    /// The unknown effects the provider has not answered for a quarter of an hour (P19, ADR
    /// 0025). Absent when there is none; an older client ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_limited: Vec<ProviderLimited>,
    /// The VMs whose guest has not answered mayfly's check, or that were given up for it and are not
    /// gone yet (CP-17). Absent when there is none; an older client ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub silent_guests: Vec<SilentGuest>,
    /// The VMs mayfly did nothing to because it could not read them through Tart: the folder's disk is
    /// away, or `tart` fails (CP-35). Left out when there is none; an older client ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread_folders: Vec<UnreadFolder>,
}

/// A VM whose next step mayfly has not begun: it could not read it through Tart, or its base is in use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadFolder {
    /// The attempt.
    pub attempt: String,
    /// Its pool.
    pub pool: String,
    /// Its VM.
    pub vm: String,
    /// The folders it waits for: its own, or, when that one is read, those that are not.
    #[serde(default)]
    pub folders: Vec<String>,
    /// When mayfly first could not read the VM, Unix-epoch milliseconds.
    pub since: u64,
    /// The same in plain words.
    pub note: String,
}

/// A VM whose guest does not answer mayfly's check before a launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SilentGuest {
    /// The attempt.
    pub attempt: String,
    /// Its pool.
    pub pool: String,
    /// Its VM.
    pub vm: String,
    /// How often mayfly asked with no answer.
    pub asked: u32,
    /// How many more questions never began: the data plane refused them, and they do not count.
    #[serde(default)]
    pub never_began: u32,
    /// After how many unanswered questions the VM is given up.
    pub gives_up_after: u32,
    /// Whether it was given up.
    pub given_up: bool,
    /// The same in plain words.
    pub note: String,
}

/// A quarantine case that waits for an operator: its VM is kept until one resolves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenCase {
    /// The attempt, which names the case.
    pub attempt: String,
    /// Why it was quarantined.
    pub reason: String,
    /// When the case opened, Unix-epoch milliseconds.
    pub opened_at: u64,
    /// The level its age reached (`ticket`, `page`), or `null` before the first.
    pub level: Option<String>,
    /// `delete_with_proof` for a case resolved so whose VM is still held, because the delete was
    /// cut off before the VM left quarantine: the operator asks for it again. Absent for an open
    /// case; an older client ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
}

/// An effect whose outcome the provider cannot tell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderLimited {
    /// The attempt.
    pub attempt: String,
    /// Its pool.
    pub pool: String,
    /// What the unanswered directive asked.
    pub directive: String,
    /// Since when its outcome is unknown, Unix-epoch milliseconds.
    pub since: u64,
    /// The same in plain words.
    pub note: String,
}

/// A desync: an attempt whose VM vanished outside mayfly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Desync {
    /// The attempt.
    pub attempt: String,
    /// Its pool.
    pub pool: String,
    /// Its VM.
    pub vm: String,
    /// How it was found: `inventory`, `stop_vm` or `start_vm`.
    pub discovered_by: String,
    /// The same in plain words.
    pub note: String,
}

/// `pool list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolList {
    /// Every configured pool, by name.
    pub pools: Vec<PoolStatus>,
}

/// `vm list`: every attempt whose VM may exist or vanished (all but `not_started`, `deleted`
/// and `closed`), by attempt id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmList {
    /// The VMs.
    pub vms: Vec<Vm>,
}

/// One VM of a [`VmList`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vm {
    /// The attempt.
    pub attempt: String,
    /// Its pool.
    pub pool: String,
    /// Its host.
    pub host: String,
    /// Its VM's name.
    pub vm: String,
    /// The attempt's phase.
    pub phase: String,
    /// The directive it waits on.
    pub pending: Option<String>,
    /// Whether that directive's outcome is unknown.
    pub pending_unknown: bool,
    /// The job (`runnerRequestId`) bound to it.
    pub job: Option<u64>,
    /// The desync, when its VM vanished outside mayfly (`inventory`, `stop_vm`, `start_vm`).
    pub desync: Option<String>,
    /// The desync in plain words, what a launch of unknown outcome waits for, or how often the guest
    /// left mayfly's check unanswered and that its VM was given up for it (CP-17).
    pub note: Option<String>,
    /// The Tart folder the VM was last seen in, when the service uses more than one. Absent
    /// otherwise, under `--role control`, and from a daemon older than this field; an older
    /// client ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tart_folder: Option<String>,
}

/// `quarantine list`: every case that waits for an operator, and every kept VM still in
/// quarantine, by attempt id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantineList {
    /// The cases.
    pub cases: Vec<QuarantinedVm>,
}

/// One quarantine case and the VM it is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantinedVm {
    /// The attempt, which names the case.
    pub attempt: String,
    /// Its pool.
    pub pool: String,
    /// Its host.
    pub host: String,
    /// Its VM's name.
    pub vm: String,
    /// Why it was quarantined when the case opened.
    pub reason: String,
    /// Why it is quarantined now, which may have changed since; `null` once it left quarantine.
    pub current_reason: Option<String>,
    /// Whether the case waits for an operator.
    pub open: bool,
    /// Whether an operator inspected it since it opened.
    pub inspected: bool,
    /// When it opened, Unix-epoch milliseconds.
    pub opened_at: u64,
    /// The level its age reached (`ticket`, `page`), or `null` before the first.
    pub level: Option<String>,
    /// How it was resolved (`delete_with_proof`, `released_observed_absent`, `keep`), or
    /// `null` while it is open.
    pub resolution: Option<String>,
    /// The attempt's phase: `quarantined` while the VM is kept; another once it was seen gone
    /// or an operator had it deleted.
    pub phase: String,
    /// The directive the attempt waits on.
    pub pending: Option<String>,
    /// Whether that directive's outcome is unknown.
    pub pending_unknown: bool,
    /// The disk it held when the case opened.
    pub disk_bytes: u64,
    /// The memory it held then, while its VM ran.
    pub memory_bytes: Option<u64>,
    /// Whether it holds one of the host's macOS guest slots.
    pub macos_guest: bool,
    /// The VM's recorded instance id, the proof a delete needs; `null` when none was.
    pub instance_id: Option<String>,
    /// The journaled events the case rests on.
    pub evidence: Vec<String>,
    /// What to know before resolving it, in plain words.
    pub note: Option<String>,
}

/// `pool reset-breaker`'s result: the digests reset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reset {
    /// The digests whose breaker was reset.
    pub reset: Vec<String>,
}

/// One event of `events`, labelled with its stream and ordered for display by `recorded_at`
/// (`doc/event-store.md` §5.6: there is no global order; nothing decides from this).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventLine {
    /// When the journal recorded it, Unix-epoch milliseconds.
    pub recorded_at: u64,
    /// Its stream.
    pub stream: String,
    /// Its revision in the stream.
    pub revision: u64,
    /// Its kind.
    pub kind: String,
    /// Its schema version.
    pub schema_version: u32,
    /// Its payload, as stored.
    pub payload: Value,
}

/// **The follow started**: the first line of `events --follow`, sent once the daemon subscribed
/// to the store's after-commit notifications. Every unit committed after the client read it
/// is sent (while the follower keeps up, else a [`Lagged`] line). The history of `--since`, if
/// asked for, comes after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Following {
    /// Always `true`.
    pub following: bool,
}

/// A follower fell behind: this many committed units were not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lagged {
    /// The units lost.
    pub lagged: u64,
}

/// The plain words for a desync found by `discovered_by` (DEC-05, DEC-07).
#[must_use]
pub fn desync_note(discovered_by: &str) -> String {
    format!(
        "the VM vanished outside mayfly (found by {discovered_by}): a desync, not a failure of the job; send the diagnostics bundle"
    )
}

/// `value` read as `T`, or `None` when it is not one (an answer of a much newer daemon).
#[must_use]
pub fn read<T: DeserializeOwned>(value: &Value) -> Option<T> {
    serde_json::from_value(value.clone()).ok()
}

/// `value` as pretty-printed JSON, how `--json` prints an answer.
#[must_use]
pub fn pretty<T: Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// `value` as one line of compact JSON, how a document goes on the wire.
#[must_use]
pub fn compact<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// `trust`: what the daemon's start-up trust checks found (GH-08, ADR 0090, ADR 0045), as of
/// this run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trust {
    /// `check_fork_pr_setting`: `off` (not configured), `pending` (not read yet), `passed`
    /// (workflows from fork pull requests do not run in private repositories), `refused` (they
    /// do: no listener starts this run), `unread` (the read answered nothing definite; the
    /// pools wait and it is read again) or `denied` (GitHub answered 403 or 404; the pools wait
    /// and it is read again).
    pub fork_pr_setting: String,
    /// The pools that list allowed repositories while their scale set's runner group admits no
    /// public repository: a public one among them would be routed nothing. A possible problem
    /// (mayfly does not read a repository's visibility), reported, never refused.
    #[serde(default)]
    pub public_not_admitted: BTreeSet<String>,
    /// Pools whose runner group could not be read this run, with the failure's code.
    #[serde(default)]
    pub unreported: BTreeMap<String, String>,
    /// The App's permissions the pools' options need and the installation lacks
    /// (`name: level`), when they were read.
    #[serde(default)]
    pub missing_permissions: Vec<String>,
    /// The permissions granted beyond what the options need (ADR 0045: `doctor` warns).
    #[serde(default)]
    pub excess_permissions: Vec<String>,
    /// Whether the installation's permissions were read this run.
    #[serde(default)]
    pub permissions_read: bool,
}

/// `reaper`: the reaper's last sweep of GitHub's runners (P14, RT-07), kept across runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaper {
    /// The last sweep that listed, if one did since the daemon started.
    #[serde(default)]
    pub last: Option<Sweep>,
    /// The fixed code of the last listing that failed after it (`unavailable`, `credentials`,
    /// ...): cleared by the next one that lists.
    #[serde(default)]
    pub failure: Option<String>,
}

/// One sweep's report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sweep {
    /// What started it: `run_started`, `after_outage`, `daily` or `doctor`.
    pub trigger: String,
    /// When its listing was taken, Unix milliseconds.
    pub at_ms: u64,
    /// The runners listed.
    pub listed: u64,
    /// Recorded runners whose VM is gone, removed by their ids.
    pub deregistered: u64,
    /// Recorded runners whose VM is gone, whose removal GitHub has not settled yet.
    pub pending: u64,
    /// Runners of mayfly's name shape that no registration recorded: reported, never removed
    /// (ADR 0029).
    pub unrecognised: Vec<UnrecognisedRunner>,
    /// Runners of another name shape or another scale set, left alone.
    pub foreign: u64,
}

/// A runner of mayfly's name shape that no registration recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnrecognisedRunner {
    /// GitHub's runner id.
    pub id: u64,
    /// Its name, as GitHub listed it.
    pub name: String,
    /// Its scale set's id, when the listing said.
    #[serde(default)]
    pub scale_set: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_read_no_unknown_placements_when_an_older_daemon_omits_the_field() {
        // given: a host as a daemon older than DP-08's restart wrote it
        let older = r#"{"host":"h1","admission_open":true,"drain":"open","leases":1}"#;

        // when
        let host: HostStatus = serde_json::from_str(older).unwrap_or_else(|e| panic!("{e}"));

        // then
        assert_eq!(host.unknown_placements, 0);
        assert_eq!(host.failing_listing, None);
        assert_eq!(host.images, []);
        assert_eq!(host.leases, 1);
    }

    #[test]
    fn should_say_what_an_image_waits_for_when_it_needs_a_look() {
        // given
        let image = ImageOnHost {
            image: "sha256:ab".to_owned(),
            phase: "pulled".to_owned(),
            pinned: true,
            waiting_for_host: Some(HostWait {
                reason: "insufficient_resources".to_owned(),
                dimension: Some("disk".to_owned()),
                since: 5,
                declines: 2,
            }),
            unknown_since: None,
            fruitless_tries: Some(3),
            next_try_in_secs: Some(90),
            left_behind: vec!["mfb-1".to_owned()],
            held_by: vec![HeldBy {
                base: Some("mfb-2".to_owned()),
                by: "process".to_owned(),
                pid: Some(4242),
            }],
        };
        let failed = ImageOnHost {
            phase: "failed".to_owned(),
            waiting_for_host: None,
            fruitless_tries: None,
            next_try_in_secs: None,
            left_behind: Vec::new(),
            held_by: Vec::new(),
            ..image.clone()
        };

        // when
        let (notes, failed) = (image_notes(&image).join("\n"), image_notes(&failed));

        // then
        for part in [
            "not enough disk",
            "2 time(s)",
            "3 time(s) in a row",
            "in 90 s",
            "process 4242",
            "mfb-2",
            "mfb-1",
        ] {
            assert!(notes.contains(part), "{part} in {notes}");
        }
        assert_eq!(failed.len(), 1);
        assert!(failed[0].contains("pinned anew"), "{failed:?}");
    }
}
