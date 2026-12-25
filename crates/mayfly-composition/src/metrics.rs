//! The metrics endpoint (plan §12, dm §8, fnd §5.4, RT-04, ADR 0092): Prometheus' text format
//! over plain HTTP on a loopback address the operator configures (`[metrics] listen`), pulled
//! by the operator's own scraper. Nothing is sent anywhere (ADR 0036).
//!
//! **What it shows.** Every family of [`FAMILIES`], in that order, each with its `# HELP` and
//! `# TYPE` lines. The values are read at scrape time from what the daemon already holds: five
//! of the control plane's projections ([`read_fleet`]: attempts, hosts, pools, scale sets and
//! quarantine cases,
//! each row decoded into only the fields a family reads), the pending effects, the host run,
//! the GitHub client's request counters and the listeners' last polls ([`Polls`]). Counters
//! that derive from a projection (`mayfly_vms_vanished_total`) count rows the journal holds,
//! so a replay or a projection rebuild never counts twice (fnd §5.5 as amended 2026-12-21), and
//! a restart keeps the count; the attempts view never prunes a closed row, which this relies on
//! (`mayfly_control::projection::views::Attempts`).
//!
//! **What a scrape costs.** The attempts view keeps a row for every attempt ever started, so
//! [`read_fleet`] walks every page of it, decoding four fields of each row; no port filters
//! closed attempts today. [`Cached`] bounds that walk to one per [`FRESH_FOR`] however many
//! clients ask: scrapes are single-flight, and an answer younger than that is served again. A
//! scrape that has not finished within [`SCRAPE_DEADLINE`] answers 503 and is dropped. Pinned
//! by `tests::should_serve_one_scrape_to_every_client_when_they_ask_while_it_is_fresh` and
//! `tests::should_answer_503_when_the_scrape_outlives_its_deadline`.
//!
//! **Bounded labels (fnd §5.4).** A label value comes only from a closed set in code (a phase,
//! a reason, a mode, an operation, a status class, an age bucket) or names a pool; never an
//! id, a host, a VM name, an error text or upstream data. A family counted from attempt rows
//! (`mayfly_attempt_state`, `mayfly_quarantined`, `mayfly_vms_vanished_total`) labels the
//! row's own pool, which may no longer be configured; it is still bounded, a pool some
//! configuration named (ADR 0092 decision 6).
//! Pinned by `tests/metrics.rs::should_match_the_golden_catalogue_when_the_families_are_listed`,
//! `should_render_the_golden_exposition_when_every_family_has_a_sample` and
//! `should_show_no_id_when_the_fleet_holds_attempts_hosts_and_jobs`.
//!
//! **The server.** HTTP/1.x, one request per connection, the answer closed after it is
//! written. `Host` must name loopback (`localhost`, `127.0.0.0/8` or `[::1]`, any port), which
//! a page loaded from a rebinding name cannot send: another is 421, a missing or repeated one
//! 400. Then `GET /metrics` only: another path is 404, another method 405, a malformed request
//! 400, a head over [`MAX_REQUEST_HEAD`] bytes 431. At most [`MAX_CONNECTIONS`] are served at
//! once; one more is closed unanswered, and the refusals are logged at most once per
//! [`REFUSAL_LOG_EVERY`], with their count. The whole exchange is bounded: the head within
//! [`REQUEST_DEADLINE`] (else 400), the scrape within [`SCRAPE_DEADLINE`] (else 503), the
//! answer within [`WRITE_DEADLINE`]. It is one of the daemon's supervised futures, polled by
//! its own task, never spawned, and returns on its stop with connections still open. Pinned by
//! `tests::should_answer_400_and_free_the_slot_when_a_client_stays_silent_past_the_deadline`,
//! `tests::should_answer_431_when_the_head_outgrows_its_bound`,
//! `tests::should_free_the_slot_at_the_write_deadline_when_a_client_never_reads`,
//! `tests::should_close_a_connection_unanswered_when_every_slot_is_held`,
//! `tests::should_return_when_stopped_with_connections_open`,
//! `tests::should_classify_each_request_line_when_parsed`,
//! `tests/metrics.rs::should_answer_each_request_when_the_endpoint_serves` and
//! `tests/daemon.rs::should_serve_metrics_on_loopback_and_show_them_in_status_when_configured`.
//!
//! Rejected alternatives: an HTTP server crate (`axum`, `hyper`) for one fixed route, which
//! would be the production binary's largest dependency for a dozen lines of parsing; a metrics
//! crate with a global registry, which holds mutable global state and counts what the journal
//! already records; the operator socket, which a scraper cannot reach (ADR 0092).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use mayfly_adapter_github::RequestCount;
use mayfly_control::journal::{MAX_PAGE, ProjectionName};
use mayfly_control::projection::views::{self, PendingEffectRow};
use mayfly_control::projection::{ProjectionSpec, ProjectionStore};
use mayfly_control::unknown::limited;
use mayfly_control_domain::attempt::{QuarantineReason, Reobserve, VanishDiscovery};
use mayfly_control_domain::operations::hostrun::{HostRunState, RunPhase};
use mayfly_control_domain::operations::mode::{EffectiveMode, ModeFlags, mode};
use mayfly_control_domain::operations::quarantine::EscalationLevel;
use mayfly_domain::{Millis, PoolName};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Deserializer};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Instant;

use crate::supervise::ShutdownSignal;

/// Connections served at once.
pub const MAX_CONNECTIONS: usize = 4;

/// The longest request head (request line and headers), in bytes.
pub const MAX_REQUEST_HEAD: usize = 8 * 1024;

/// How long a connection may take to send its request head.
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

/// How long the answer may take to be written.
pub const WRITE_DEADLINE: Duration = Duration::from_secs(10);

/// How long a scrape may take before the request is answered 503.
pub const SCRAPE_DEADLINE: Duration = Duration::from_secs(5);

/// How long a rendered exposition is served again before the next request scrapes anew.
pub const FRESH_FOR: Duration = Duration::from_secs(5);

/// The longest silence between two WARNs about refused connections.
pub const REFUSAL_LOG_EVERY: Duration = Duration::from_secs(60);

/// How long the server waits after an `accept` error before accepting again.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// The exposition format's content type.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// A metric family's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A value that goes up and down.
    Gauge,
    /// A value that only goes up (reset by nothing but a fresh journal).
    Counter,
}

impl Kind {
    /// The `# TYPE` word.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gauge => "gauge",
            Self::Counter => "counter",
        }
    }
}

/// One metric family: its name, type, help and label names. Each label's value set is stated
/// in its help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Family {
    /// The name, `mayfly_…`.
    pub name: &'static str,
    /// Its type.
    pub kind: Kind,
    /// The `# HELP` text, naming each label's value set.
    pub help: &'static str,
    /// The label names, in the order samples carry them.
    pub labels: &'static [&'static str],
}

/// The `mayfly_mode{mode}` values: dm §5.3's effective modes, in precedence order.
pub const MODES: &[EffectiveMode] = &[
    EffectiveMode::SafeMode,
    EffectiveMode::Recovering,
    EffectiveMode::Draining,
    EffectiveMode::Paused,
    EffectiveMode::Tripped,
    EffectiveMode::AdmissionClosed,
    EffectiveMode::Degraded,
    EffectiveMode::Operating,
];

/// The `age_bucket` values of `mayfly_unknown_effects`, with each bucket's upper bound in
/// seconds (the last has none).
pub const AGE_BUCKETS: &[(&str, Option<u64>)] = &[
    ("under_1m", Some(60)),
    ("under_10m", Some(600)),
    ("under_1h", Some(3600)),
    ("over_1h", None),
];

/// Every family the endpoint serves, in the order it serves them (plan §12, dm §8). The
/// families plan §12 names that have no producer yet are listed there with the task that adds
/// them; a new one is added here with its golden line (`tests/fixtures/metrics/`).
pub const FAMILIES: &[Family] = &[
    Family {
        name: "mayfly_attempt_state",
        kind: Kind::Gauge,
        help: "Attempts not closed, by pool (the attempt's, configured when it started) and state (the attempts view's phase).",
        labels: &["pool", "state"],
    },
    Family {
        name: "mayfly_github_requests_total",
        kind: Kind::Counter,
        help: "GitHub request attempts since start, by op (the client's operations) and status_class (2xx, 4xx, 5xx, rate_limited, other, transport, timeout).",
        labels: &["op", "status_class"],
    },
    Family {
        name: "mayfly_github_assigned_jobs",
        kind: Kind::Gauge,
        help: "Jobs GitHub's last statistics show assigned to the pool's scale set, by pool (configured).",
        labels: &["pool"],
    },
    Family {
        name: "mayfly_github_assigned_jobs_gap",
        kind: Kind::Gauge,
        help: "Assigned minus running jobs beyond those the pool's stream knows of, at the pool's last poll, by pool (configured).",
        labels: &["pool"],
    },
    Family {
        name: "mayfly_last_poll_age_seconds",
        kind: Kind::Gauge,
        help: "Seconds since the pool's listener last had a poll answered, by pool (configured); absent before the first.",
        labels: &["pool"],
    },
    Family {
        name: "mayfly_mode",
        kind: Kind::Gauge,
        help: "1 for the host's effective mode, 0 for the others (safe_mode, recovering, draining, paused, tripped, admission_closed, degraded, operating).",
        labels: &["mode"],
    },
    Family {
        name: "mayfly_epoch",
        kind: Kind::Gauge,
        help: "The current run's epoch.",
        labels: &[],
    },
    Family {
        name: "mayfly_unknown_effects",
        kind: Kind::Gauge,
        help: "Directives of unknown outcome, by how long unknown (under_1m, under_10m, under_1h, over_1h).",
        labels: &["age_bucket"],
    },
    Family {
        name: "mayfly_quarantined",
        kind: Kind::Gauge,
        help: "Quarantined attempts, by pool (the attempt's, configured when it started) and reason (the closed set of quarantine reasons).",
        labels: &["pool", "reason"],
    },
    Family {
        name: "mayfly_breaker_open",
        kind: Kind::Gauge,
        help: "1 when a breaker of the pool is tripped, else 0, by pool (configured).",
        labels: &["pool"],
    },
    Family {
        name: "mayfly_vms_vanished_total",
        kind: Kind::Counter,
        help: "VMs that vanished outside mayfly, by pool (the attempt's, configured when it started) and discovered_by (inventory, stop_vm, start_vm).",
        labels: &["pool", "discovered_by"],
    },
    Family {
        name: "mayfly_quarantine_cases",
        kind: Kind::Gauge,
        help: "Quarantine cases waiting for an operator, by the level their age reached (opened, ticket, page).",
        labels: &["level"],
    },
    Family {
        name: "mayfly_provider_limited_effects",
        kind: Kind::Gauge,
        help: "Directives of unknown outcome that no listing has answered for 15 minutes: the provider cannot say, and the slot stays held; for a guest that answers no check, until its VM is given up.",
        labels: &[],
    },
];

/// What one pool's listener last saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PoolPoll {
    /// The assigned-jobs gap of its last poll (`Polled::gap`).
    pub gap: u32,
    /// When a poll was last answered (the control plane's clock), if ever.
    pub answered_at: Option<Millis>,
}

/// The listeners' last answered polls, per pool, kept across runs: written by each pool's
/// listener loop after every answered poll (`crate::github`), read by the scrape.
#[derive(Debug, Default)]
pub struct Polls(Mutex<BTreeMap<PoolName, PoolPoll>>);

impl Polls {
    /// Records an answered poll of `pool` at `at`, with its gap when the poll computed one (a
    /// message the stream refused to record ends the tick before it does).
    pub fn answered(&self, pool: &PoolName, gap: Option<u32>, at: Millis) {
        let mut polls = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = polls.entry(pool.clone()).or_default();
        entry.answered_at = Some(at);
        if let Some(gap) = gap {
            entry.gap = gap;
        }
    }

    /// Every pool's last poll.
    #[must_use]
    pub fn snapshot(&self) -> BTreeMap<PoolName, PoolPoll> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The fields of an attempts-view row (`views::AttemptRow`) the metrics read; the rest of the
/// row is never decoded.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AttemptFacts {
    /// Its pool.
    pub pool: PoolName,
    /// Its phase, `snake_case`.
    pub phase: String,
    /// Why it is quarantined, when it is.
    #[serde(default)]
    pub quarantine: Option<QuarantineReason>,
    /// How its VM's vanishing was found, when it vanished.
    #[serde(default)]
    pub desync: Option<VanishDiscovery>,
}

/// The fields of a hosts-view row (`views::HostRow`) the metrics read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct HostFacts {
    /// Whether its admission gate is open.
    pub admission_open: bool,
    /// Its drain: `open`, `draining` or `drained`.
    pub drain: String,
}

/// The fields of a pools-view row (`views::PoolRow`) the metrics read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PoolFacts {
    /// Whether a breaker of the pool is tripped: the row's `tripped` list is not empty.
    #[serde(deserialize_with = "not_empty")]
    pub tripped: bool,
}

/// The fields of a scale-sets-view row (`views::ScaleSetRow`) the metrics read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ScaleSetFacts {
    /// The pool it serves, once ensured.
    pub pool: Option<PoolName>,
    /// `totalAssignedJobs` of its latest statistics.
    pub assigned: Option<u32>,
    /// Whether its session is active.
    #[serde(default)]
    pub active: bool,
}

/// The fields of a quarantine-cases-view row (`views::QuarantineCaseRow`) the metrics read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CaseFacts {
    /// Whether it waits for an operator.
    pub open: bool,
    /// The level it reached.
    pub escalation: Option<EscalationLevel>,
}

fn not_empty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Vec::<IgnoredAny>::deserialize(deserializer).map(|items| !items.is_empty())
}

/// What the metrics read of the projections.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fleet {
    /// Every attempt ever started.
    pub attempts: Vec<AttemptFacts>,
    /// Every registered host.
    pub hosts: Vec<HostFacts>,
    /// Every pool, by its stream (`pool-<name>`).
    pub pools: BTreeMap<String, PoolFacts>,
    /// Every scale set, in key order.
    pub scale_sets: Vec<ScaleSetFacts>,
    /// Every attempt's latest quarantine case.
    pub cases: Vec<CaseFacts>,
}

/// Reads the five views the metrics use, page by page as `mayfly_control::queries::all_rows`
/// does, each row decoded into only the fields a family reads. Pinned, against rows of the
/// views' own types, by `tests/metrics.rs::should_render_the_golden_exposition_when_every_family_has_a_sample`.
///
/// # Errors
/// A short reason when a page does not read or a row does not decode.
pub async fn read_fleet<P: ProjectionStore>(store: &P) -> Result<Fleet, String> {
    Ok(Fleet {
        attempts: rows_of::<views::Attempts, AttemptFacts, P>(store)
            .await?
            .into_iter()
            .map(|(_, row)| row)
            .collect(),
        hosts: rows_of::<views::Hosts, HostFacts, P>(store)
            .await?
            .into_iter()
            .map(|(_, row)| row)
            .collect(),
        pools: rows_of::<views::Pools, PoolFacts, P>(store)
            .await?
            .into_iter()
            .collect(),
        scale_sets: rows_of::<views::ScaleSets, ScaleSetFacts, P>(store)
            .await?
            .into_iter()
            .map(|(_, row)| row)
            .collect(),
        cases: rows_of::<views::QuarantineCases, CaseFacts, P>(store)
            .await?
            .into_iter()
            .map(|(_, row)| row)
            .collect(),
    })
}

async fn rows_of<S: ProjectionSpec, R: DeserializeOwned, P: ProjectionStore>(
    store: &P,
) -> Result<Vec<(String, R)>, String> {
    let spec =
        ProjectionName::new(S::NAME).map_err(|_| format!("{} is not a projection", S::NAME))?;
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = store
            .rows(&spec, after.as_deref(), MAX_PAGE)
            .await
            .map_err(|_| format!("the {} rows do not read", S::NAME))?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = Some(last.clone());
        for (key, payload) in page {
            let row = serde_json::from_str(payload.as_str())
                .map_err(|_| format!("a {} row does not decode", S::NAME))?;
            out.push((key, row));
        }
    }
    Ok(out)
}

/// What one scrape reads.
#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    /// The host run's state.
    pub run: &'a HostRunState,
    /// What the projections hold ([`read_fleet`]).
    pub view: &'a Fleet,
    /// The pending effects.
    pub effects: &'a [PendingEffectRow],
    /// The GitHub client's counters.
    pub requests: &'a [RequestCount],
    /// The listeners' last polls.
    pub polls: &'a BTreeMap<PoolName, PoolPoll>,
    /// Now, on the control plane's clock.
    pub now: Millis,
}

/// One sample: its label values (in its family's label order) and value.
type Samples = Vec<(Vec<String>, String)>;

/// The exposition of `inputs`: every family of [`FAMILIES`], in order. Pure.
#[must_use]
pub fn render(inputs: &Inputs<'_>) -> String {
    let mut out = String::new();
    for family in FAMILIES {
        let _ = writeln!(out, "# HELP {} {}", family.name, family.help);
        let _ = writeln!(out, "# TYPE {} {}", family.name, family.kind.as_str());
        for (labels, value) in samples(family.name, inputs) {
            out.push_str(family.name);
            if !labels.is_empty() {
                out.push('{');
                for (i, (name, value)) in family.labels.iter().zip(&labels).enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let _ = write!(out, "{name}=\"{}\"", escape(value));
                }
                out.push('}');
            }
            let _ = writeln!(out, " {value}");
        }
    }
    out
}

/// A label value escaped for the text format.
fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// A `snake_case` serde form, without its quotes.
fn code<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => text,
        _ => String::from("unknown"),
    }
}

/// The pool of a `pools` projection key (`pool-<name>`).
fn pool_of_key(key: &str) -> Option<&str> {
    key.strip_prefix("pool-")
}

fn counted<K: Ord>(keys: impl Iterator<Item = K>) -> BTreeMap<K, u64> {
    let mut counts = BTreeMap::new();
    for key in keys {
        *counts.entry(key).or_insert(0) += 1;
    }
    counts
}

fn samples(name: &str, inputs: &Inputs<'_>) -> Samples {
    let view = inputs.view;
    match name {
        "mayfly_attempt_state" => counted(
            view.attempts
                .iter()
                .filter(|row| row.phase != "closed")
                .map(|row| (row.pool.as_str().to_owned(), row.phase.clone())),
        )
        .into_iter()
        .map(|((pool, state), n)| (vec![pool, state], n.to_string()))
        .collect(),
        "mayfly_github_requests_total" => inputs
            .requests
            .iter()
            .map(|c| {
                (
                    vec![c.op.as_str().to_owned(), c.status_class.as_str().to_owned()],
                    c.count.to_string(),
                )
            })
            .collect(),
        "mayfly_github_assigned_jobs" => {
            // a pool's active scale set wins over a row an earlier one left
            let mut by_pool: BTreeMap<String, (bool, u32)> = BTreeMap::new();
            for row in &view.scale_sets {
                let (Some(pool), Some(assigned)) = (&row.pool, row.assigned) else {
                    continue;
                };
                let entry = by_pool
                    .entry(pool.as_str().to_owned())
                    .or_insert((row.active, assigned));
                if row.active && !entry.0 {
                    *entry = (true, assigned);
                }
            }
            by_pool
                .into_iter()
                .map(|(pool, (_, n))| (vec![pool], n.to_string()))
                .collect()
        }
        "mayfly_github_assigned_jobs_gap" => inputs
            .polls
            .iter()
            .map(|(pool, poll)| (vec![pool.as_str().to_owned()], poll.gap.to_string()))
            .collect(),
        "mayfly_last_poll_age_seconds" => inputs
            .polls
            .iter()
            .filter_map(|(pool, poll)| {
                let age = inputs.now.get().saturating_sub(poll.answered_at?.get());
                Some((
                    vec![pool.as_str().to_owned()],
                    format!("{}.{:03}", age / 1000, age % 1000),
                ))
            })
            .collect(),
        "mayfly_mode" => {
            let current = host_mode(inputs);
            MODES
                .iter()
                .map(|m| {
                    (
                        vec![mode_name(*m).to_owned()],
                        u8::from(*m == current).to_string(),
                    )
                })
                .collect()
        }
        "mayfly_epoch" => vec![(Vec::new(), inputs.run.epoch.get().to_string())],
        "mayfly_unknown_effects" => {
            let mut counts = vec![0_u64; AGE_BUCKETS.len()];
            for since in inputs.effects.iter().filter_map(|row| row.unknown_since) {
                let age = inputs.now.get().saturating_sub(since.get()) / 1000;
                let bucket = AGE_BUCKETS
                    .iter()
                    .position(|(_, bound)| bound.is_none_or(|b| age < b))
                    .unwrap_or(AGE_BUCKETS.len() - 1);
                counts[bucket] += 1;
            }
            AGE_BUCKETS
                .iter()
                .zip(counts)
                .map(|((bucket, _), n)| (vec![(*bucket).to_owned()], n.to_string()))
                .collect()
        }
        "mayfly_quarantined" => counted(
            view.attempts
                .iter()
                .filter(|row| row.phase == "quarantined")
                .map(|row| {
                    (
                        row.pool.as_str().to_owned(),
                        row.quarantine.map(|r| code(&r)),
                    )
                }),
        )
        .into_iter()
        .map(|((pool, reason), n)| {
            (
                vec![pool, reason.unwrap_or_else(|| "unknown".to_owned())],
                n.to_string(),
            )
        })
        .collect(),
        "mayfly_breaker_open" => view
            .pools
            .iter()
            .filter_map(|(key, row)| {
                Some((
                    vec![pool_of_key(key)?.to_owned()],
                    u8::from(row.tripped).to_string(),
                ))
            })
            .collect(),
        "mayfly_vms_vanished_total" => counted(
            view.attempts
                .iter()
                .filter_map(|row| Some((row.pool.as_str().to_owned(), code(&row.desync?)))),
        )
        .into_iter()
        .map(|((pool, found), n)| (vec![pool, found], n.to_string()))
        .collect(),
        "mayfly_quarantine_cases" => {
            let open = |level| {
                let cases = view.cases.iter();
                cases.filter(|c| c.open && c.escalation == level).count()
            };
            [
                ("opened", None),
                ("ticket", Some(EscalationLevel::Ticket)),
                ("page", Some(EscalationLevel::Page)),
            ]
            .into_iter()
            .map(|(name, level)| (vec![name.to_owned()], open(level).to_string()))
            .collect()
        }
        "mayfly_provider_limited_effects" => {
            let limited = limited(inputs.effects, Reobserve::default(), inputs.now);
            vec![(Vec::new(), limited.len().to_string())]
        }
        _ => Vec::new(),
    }
}

/// The `mode` label of an effective mode.
#[must_use]
pub const fn mode_name(mode: EffectiveMode) -> &'static str {
    match mode {
        EffectiveMode::SafeMode => "safe_mode",
        EffectiveMode::Recovering => "recovering",
        EffectiveMode::Draining => "draining",
        EffectiveMode::Paused => "paused",
        EffectiveMode::Tripped => "tripped",
        EffectiveMode::AdmissionClosed => "admission_closed",
        EffectiveMode::Degraded => "degraded",
        EffectiveMode::Operating => "operating",
    }
}

/// The host's effective mode (dm §5.3) from the flags the host holds: safe mode, a run not yet
/// recovered, a drain, admission closed. Pausing and tripping are a pool's, shown per pool
/// (`mayfly_breaker_open`), and never win at the host's level here.
fn host_mode(inputs: &Inputs<'_>) -> EffectiveMode {
    let hosts = inputs.view.hosts.iter();
    let flags = ModeFlags {
        safe_mode: inputs.run.safe_mode.is_some(),
        recovering: matches!(
            inputs.run.phase,
            RunPhase::NotStarted | RunPhase::Starting | RunPhase::Recovering
        ),
        draining: hosts.clone().any(|h| h.drain != "open"),
        admission_closed: hosts.clone().any(|h| !h.admission_open),
        ..ModeFlags::default()
    };
    mode(&flags)
}

/// What the endpoint serves from: one scrape's exposition, or why there is none.
pub trait Scrape {
    /// The exposition now; `Err` with a short reason when the store does not read.
    fn scrape(&self) -> impl Future<Output = Result<String, String>>;
}

/// A [`Scrape`] served single-flight and again while it is fresh: a request that finds an
/// exposition younger than its freshness takes it; otherwise it waits for the scrape in flight
/// (its own, if none is) and takes that. A failed scrape is not kept. Pinned by
/// `tests::should_serve_one_scrape_to_every_client_when_they_ask_while_it_is_fresh`.
#[derive(Debug)]
pub struct Cached<S> {
    source: S,
    fresh_for: Duration,
    last: tokio::sync::Mutex<Option<(Instant, String)>>,
}

impl<S> Cached<S> {
    /// `source`, each exposition served again for `fresh_for` ([`FRESH_FOR`] in the daemon).
    pub fn new(source: S, fresh_for: Duration) -> Self {
        Self {
            source,
            fresh_for,
            last: tokio::sync::Mutex::new(None),
        }
    }
}

impl<S: Scrape> Scrape for Cached<S> {
    async fn scrape(&self) -> Result<String, String> {
        // held across the scrape: the single flight. A request dropped at its deadline drops
        // the scrape with it and frees the lock.
        let mut last = self.last.lock().await;
        if let Some((at, text)) = last.as_ref()
            && at.elapsed() < self.fresh_for
        {
            return Ok(text.clone());
        }
        let text = self.source.scrape().await?;
        *last = Some((Instant::now(), text.clone()));
        Ok(text)
    }
}

/// The bound endpoint.
#[derive(Debug)]
pub struct Endpoint {
    inner: TcpListener,
    address: SocketAddr,
}

impl Endpoint {
    /// Binds `address` (a loopback address, which the configuration checked). Must run inside
    /// the Tokio runtime.
    ///
    /// # Errors
    /// The operating system's refusal (the port in use, no permission).
    pub async fn bind(address: SocketAddr) -> std::io::Result<Self> {
        let inner = TcpListener::bind(address).await?;
        let address = inner.local_addr()?;
        Ok(Self { inner, address })
    }

    /// The address it listens on (the port chosen when the configuration asked for 0).
    #[must_use]
    pub const fn address(&self) -> SocketAddr {
        self.address
    }
}

/// Where connections come from: the endpoint's listener, or a test's in-memory streams.
trait Incoming {
    type Io: AsyncRead + AsyncWrite + Unpin;

    fn next(&self) -> impl Future<Output = std::io::Result<Self::Io>>;
}

impl Incoming for TcpListener {
    type Io = TcpStream;

    async fn next(&self) -> std::io::Result<TcpStream> {
        self.accept().await.map(|(stream, _)| stream)
    }
}

type Connection<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;

/// Polls every connection once; ready when none is left.
async fn drive(connections: &mut Vec<Connection<'_>>) {
    std::future::poll_fn(|cx| {
        connections.retain_mut(|connection| connection.as_mut().poll(cx).is_pending());
        if connections.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
}

/// The refused connections since the last WARN about them.
#[derive(Debug, Default)]
struct Refusals {
    since_logged: u64,
    logged_at: Option<Instant>,
}

impl Refusals {
    /// Counts one refusal; logs when none was logged within [`REFUSAL_LOG_EVERY`], with the
    /// count since the last, so a flood of connections is one line a minute.
    fn refused(&mut self) {
        self.since_logged += 1;
        let now = Instant::now();
        if self
            .logged_at
            .is_none_or(|at| now.duration_since(at) >= REFUSAL_LOG_EVERY)
        {
            tracing::warn!(
                limit = MAX_CONNECTIONS,
                refused = self.since_logged,
                "metrics_connection_refused"
            );
            self.since_logged = 0;
            self.logged_at = Some(now);
        }
    }
}

/// Serves `endpoint` from `source` until `stop`; connections still open then are dropped (a
/// scrape holds nothing that needs finishing).
pub async fn serve<S: Scrape>(endpoint: &Endpoint, source: &S, stop: ShutdownSignal) {
    serve_from(&endpoint.inner, source, stop).await;
}

async fn serve_from<I: Incoming, S: Scrape>(incoming: &I, source: &S, mut stop: ShutdownSignal) {
    let mut connections: Vec<Connection<'_>> = Vec::new();
    let mut backoff: Option<Instant> = None;
    let mut refusals = Refusals::default();
    loop {
        let accepted = tokio::select! {
            () = stop.cancelled() => break,
            accepted = incoming.next(), if backoff.is_none() => Some(accepted),
            () = tokio::time::sleep_until(backoff.unwrap_or_else(Instant::now)),
                if backoff.is_some() => {
                backoff = None;
                None
            }
            () = drive(&mut connections), if !connections.is_empty() => None,
        };
        match accepted {
            Some(Ok(stream)) if connections.len() < MAX_CONNECTIONS => {
                connections.push(Box::pin(connection(stream, source)));
            }
            Some(Ok(stream)) => {
                refusals.refused();
                drop(stream);
            }
            Some(Err(e)) => {
                tracing::warn!(error_kind = %e.kind(), "metrics_accept_failed");
                backoff = Some(Instant::now() + ACCEPT_BACKOFF);
            }
            None => {}
        }
    }
}

/// What a request asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// `GET /metrics`.
    Metrics,
    /// Another path.
    NotFound,
    /// Another method.
    MethodNotAllowed,
    /// Not an HTTP/1.x request line, no `Host` or two, or no head within the deadline.
    BadRequest,
    /// A `Host` that is not loopback (a rebinding name).
    Misdirected,
    /// A head over [`MAX_REQUEST_HEAD`] bytes.
    TooLarge,
}

/// What a request head asks for. Pinned by `tests::should_classify_each_request_line_when_parsed`.
#[must_use]
pub fn classify(head: &str) -> Asked {
    let mut lines = head.lines();
    let line = lines.next().unwrap_or_default();
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Asked::BadRequest;
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Asked::BadRequest;
    }
    let hosts: Vec<&str> = lines
        .take_while(|l| !l.trim_end_matches('\r').is_empty())
        .filter_map(|l| l.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("host"))
        .map(|(_, value)| value.trim())
        .collect();
    let [host] = hosts.as_slice() else {
        return Asked::BadRequest;
    };
    if !loopback_host(host) {
        return Asked::Misdirected;
    }
    if method != "GET" {
        return Asked::MethodNotAllowed;
    }
    let path = target.split('?').next().unwrap_or_default();
    if path == "/metrics" {
        Asked::Metrics
    } else {
        Asked::NotFound
    }
}

/// `localhost`, an address of `127.0.0.0/8` or `[::1]`, each with an optional port.
fn loopback_host(host: &str) -> bool {
    let port_ok = |port: Option<&str>| port.is_none_or(|p| p.parse::<u16>().is_ok());
    if let Some(rest) = host.strip_prefix('[') {
        let Some((address, after)) = rest.split_once(']') else {
            return false;
        };
        let port = match after {
            "" => None,
            _ => match after.strip_prefix(':') {
                Some(port) => Some(port),
                None => return false,
            },
        };
        return port_ok(port) && address.parse::<Ipv6Addr>().is_ok_and(|a| a.is_loopback());
    }
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    port_ok(port)
        && (name.eq_ignore_ascii_case("localhost")
            || name.parse::<Ipv4Addr>().is_ok_and(|a| a.is_loopback()))
}

/// A request head as read.
enum Head {
    /// Up to its blank line, within the bound.
    Read(String),
    /// Over [`MAX_REQUEST_HEAD`] bytes before its blank line.
    TooLarge,
    /// Closed, not text, or not complete within [`REQUEST_DEADLINE`].
    Unreadable,
}

/// Reads the request head (up to the blank line) within the deadline and the size bound.
async fn read_head<IO: AsyncRead + Unpin>(stream: &mut IO) -> Head {
    let mut head = Vec::with_capacity(512);
    let mut chunk = [0_u8; 1024];
    let read = tokio::time::timeout(REQUEST_DEADLINE, async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            head.extend_from_slice(&chunk[..n]);
            let end = head
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|at| at + 4)
                .or_else(|| head.windows(2).position(|w| w == b"\n\n").map(|at| at + 2));
            match end {
                Some(end) if end <= MAX_REQUEST_HEAD => return Some(true),
                Some(_) => return Some(false),
                None if head.len() > MAX_REQUEST_HEAD => return Some(false),
                None => {}
            }
        }
    })
    .await;
    match read {
        Ok(Some(true)) => String::from_utf8(head).map_or(Head::Unreadable, Head::Read),
        Ok(Some(false)) => Head::TooLarge,
        Ok(None) | Err(_) => Head::Unreadable,
    }
}

async fn connection<S: Scrape, IO: AsyncRead + AsyncWrite + Unpin>(mut stream: IO, source: &S) {
    let asked = match read_head(&mut stream).await {
        Head::Read(head) => classify(&head),
        Head::TooLarge => Asked::TooLarge,
        Head::Unreadable => Asked::BadRequest,
    };
    let (status, body) = match asked {
        Asked::Metrics => match tokio::time::timeout(SCRAPE_DEADLINE, source.scrape()).await {
            Ok(Ok(body)) => ("200 OK", body),
            Ok(Err(reason)) => {
                tracing::warn!(reason = reason.as_str(), "metrics_scrape_failed");
                (
                    "503 Service Unavailable",
                    "the store does not read\n".to_owned(),
                )
            }
            Err(_) => {
                tracing::warn!(
                    deadline_s = SCRAPE_DEADLINE.as_secs(),
                    "metrics_scrape_timed_out"
                );
                (
                    "503 Service Unavailable",
                    "the scrape did not finish in time\n".to_owned(),
                )
            }
        },
        Asked::NotFound => ("404 Not Found", "only /metrics is served\n".to_owned()),
        Asked::MethodNotAllowed => ("405 Method Not Allowed", "only GET is served\n".to_owned()),
        Asked::BadRequest => ("400 Bad Request", "not an HTTP/1 request\n".to_owned()),
        Asked::Misdirected => (
            "421 Misdirected Request",
            "only a loopback Host is served\n".to_owned(),
        ),
        Asked::TooLarge => (
            "431 Request Header Fields Too Large",
            "the request head is too large\n".to_owned(),
        ),
    };
    let content_type = if asked == Asked::Metrics && status.starts_with("200") {
        CONTENT_TYPE
    } else {
        "text/plain; charset=utf-8"
    };
    let mut answer = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if asked == Asked::MethodNotAllowed {
        answer.push_str("Allow: GET\r\n");
    }
    answer.push_str("\r\n");
    answer.push_str(&body);
    let _ = tokio::time::timeout(WRITE_DEADLINE, async {
        stream.write_all(answer.as_bytes()).await?;
        stream.shutdown().await
    })
    .await;
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use tokio::io::DuplexStream;
    use tokio::sync::mpsc;

    use super::*;
    use crate::supervise::Shutdown;

    const GET: &[u8] = b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n";

    /// In-memory connections, handed to the server in the order they are made. Readiness
    /// passes by wakers alone, so a test under paused time advances the clock only when every
    /// side waits on a timer.
    struct Streams(tokio::sync::Mutex<mpsc::UnboundedReceiver<DuplexStream>>);

    impl Incoming for Streams {
        type Io = DuplexStream;

        async fn next(&self) -> std::io::Result<DuplexStream> {
            match self.0.lock().await.recv().await {
                Some(stream) => Ok(stream),
                None => std::future::pending().await,
            }
        }
    }

    fn streams() -> (mpsc::UnboundedSender<DuplexStream>, Streams) {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, Streams(tokio::sync::Mutex::new(rx)))
    }

    /// A client's end of a new connection.
    fn connect(tx: &mpsc::UnboundedSender<DuplexStream>) -> DuplexStream {
        let (client, server) = tokio::io::duplex(64 * 1024);
        tx.send(server)
            .unwrap_or_else(|_| panic!("the server is gone"));
        client
    }

    /// Everything the server writes before it closes.
    async fn read_answer(client: &mut DuplexStream) -> String {
        let mut answer = String::new();
        let _ = client.read_to_string(&mut answer).await;
        answer
    }

    async fn ask(tx: &mpsc::UnboundedSender<DuplexStream>, request: &[u8]) -> String {
        let mut client = connect(tx);
        client
            .write_all(request)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        read_answer(&mut client).await
    }

    /// How long a [`Slow`] scrape takes.
    #[derive(Clone, Copy)]
    enum Takes {
        /// It yields once to the runtime first, so a caller beside it runs while it is in flight.
        OneYield,
        /// It never finishes.
        Forever,
    }

    /// A source that answers `text` once it has taken its time, counting its scrapes.
    struct Slow {
        text: &'static str,
        takes: Takes,
        scrapes: Cell<u32>,
    }

    impl Slow {
        fn new(text: &'static str, takes: Takes) -> Self {
            Self {
                text,
                takes,
                scrapes: Cell::new(0),
            }
        }
    }

    impl Scrape for Slow {
        async fn scrape(&self) -> Result<String, String> {
            self.scrapes.set(self.scrapes.get() + 1);
            match self.takes {
                Takes::OneYield => tokio::task::yield_now().await,
                Takes::Forever => std::future::pending::<()>().await,
            }
            Ok(self.text.to_owned())
        }
    }

    #[test]
    fn should_classify_each_request_line_when_parsed() {
        // given
        let cases = [
            (
                "GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n",
                Asked::Misdirected,
            ),
            (
                "GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
                Asked::Metrics,
            ),
            (
                "GET /metrics?x=1 HTTP/1.0\r\nhost: 127.0.0.1:9464\r\n\r\n",
                Asked::Metrics,
            ),
            (
                "GET /metrics HTTP/1.1\r\nHOST: [::1]:9464\r\n\r\n",
                Asked::Metrics,
            ),
            (
                "GET /metrics HTTP/1.1\r\nHost: 127.1.2.3\r\n\r\n",
                Asked::Metrics,
            ),
            (
                "GET /metrics HTTP/1.1\r\nHost: LocalHost:80\r\n\r\n",
                Asked::Metrics,
            ),
            (
                "GET /metrics HTTP/1.1\r\nHost: rebind.example:9464\r\n\r\n",
                Asked::Misdirected,
            ),
            (
                "GET /metrics HTTP/1.1\r\nHost: 10.0.0.1\r\n\r\n",
                Asked::Misdirected,
            ),
            (
                "GET /metrics HTTP/1.1\r\nHost: [::ffff:127.0.0.1]\r\n\r\n",
                Asked::Misdirected,
            ),
            (
                "GET /metrics HTTP/1.1\r\nHost: localhost:x\r\n\r\n",
                Asked::Misdirected,
            ),
            (
                "GET /metrics HTTP/1.1\r\nHost: [::1]x\r\n\r\n",
                Asked::Misdirected,
            ),
            ("GET /metrics HTTP/1.1\r\n\r\n", Asked::BadRequest),
            (
                "GET /metrics HTTP/1.1\r\nHost: localhost\r\nHost: evil\r\n\r\n",
                Asked::BadRequest,
            ),
            ("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n", Asked::NotFound),
            (
                "GET /metrics/ HTTP/1.1\r\nHost: localhost\r\n\r\n",
                Asked::NotFound,
            ),
            (
                "POST /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
                Asked::MethodNotAllowed,
            ),
            (
                "POST /metrics HTTP/1.1\r\nHost: evil\r\n\r\n",
                Asked::Misdirected,
            ),
            ("GET /metrics\r\n\r\n", Asked::BadRequest),
            ("GET metrics HTTP/1.1\r\n\r\n", Asked::BadRequest),
            ("GET /metrics HTTP/2\r\n\r\n", Asked::BadRequest),
            ("", Asked::BadRequest),
        ];
        for (head, expected) in cases {
            // when
            let asked = classify(head);

            // then
            assert_eq!(asked, expected, "{head:?}");
        }
    }

    #[test]
    fn should_keep_the_last_gap_when_an_answered_poll_computed_none() {
        // given
        let polls = Polls::default();
        let pool = PoolName::new("lin").expect("a pool name");
        polls.answered(&pool, Some(2), Millis::new(1_000));

        // when
        polls.answered(&pool, None, Millis::new(2_000));

        // then
        assert_eq!(
            polls.snapshot().get(&pool),
            Some(&PoolPoll {
                gap: 2,
                answered_at: Some(Millis::new(2_000))
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn should_answer_400_and_free_the_slot_when_a_client_stays_silent_past_the_deadline() {
        // given: every slot held by a client that sends nothing
        let (tx, incoming) = streams();
        let source = Slow::new("mayfly_epoch 1\n", Takes::OneYield);
        let stop = Shutdown::new();
        let silent: Vec<DuplexStream> = (0..MAX_CONNECTIONS).map(|_| connect(&tx)).collect();
        let started = Instant::now();

        // when
        let script = async {
            let mut answers = Vec::new();
            for mut client in silent {
                let answer = read_answer(&mut client).await;
                answers.push((answer, started.elapsed()));
            }
            let after = ask(&tx, GET).await;
            stop.cancel();
            (answers, after)
        };
        let ((), (answers, after)) =
            tokio::join!(serve_from(&incoming, &source, stop.signal()), script);

        // then: each answered 400 at the deadline, and a new client is served in a freed slot
        for (answer, waited) in answers {
            assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
            assert!(
                waited >= REQUEST_DEADLINE && waited < REQUEST_DEADLINE + Duration::from_secs(1),
                "{waited:?}"
            );
        }
        assert!(after.starts_with("HTTP/1.1 200 OK\r\n"), "{after}");
    }

    #[tokio::test(start_paused = true)]
    async fn should_free_the_slot_at_the_write_deadline_when_a_client_never_reads() {
        // given: every slot held by a client that asks, then never reads its answer, over a
        // 16-byte pipe the answer outgrows
        let (tx, incoming) = streams();
        let source = Slow::new("mayfly_epoch 1\n", Takes::OneYield);
        let stop = Shutdown::new();
        let stuck: Vec<DuplexStream> = (0..MAX_CONNECTIONS)
            .map(|_| {
                let (client, server) = tokio::io::duplex(16);
                tx.send(server)
                    .unwrap_or_else(|_| panic!("the server is gone"));
                client
            })
            .collect();
        let started = Instant::now();

        // when: each client sends its request, then writes on without reading, which blocks
        // until the server drops its end; then a new client asks
        let script = async {
            let mut freed = Vec::new();
            let mut held = Vec::new();
            for mut client in stuck {
                client
                    .write_all(GET)
                    .await
                    .unwrap_or_else(|e| panic!("{e}"));
                held.push(client);
            }
            for client in &mut held {
                let closed = client.write_all(&[b'x'; 64]).await;
                freed.push((closed.is_err(), started.elapsed()));
            }
            let after = ask(&tx, GET).await;
            stop.cancel();
            (freed, after, held)
        };
        let ((), (freed, after, _held)) =
            tokio::join!(serve_from(&incoming, &source, stop.signal()), script);

        // then: each slot is released at the write deadline, and a new client is served
        assert_eq!(freed.len(), MAX_CONNECTIONS);
        for (closed, waited) in freed {
            assert!(closed, "the server kept the connection");
            assert!(
                waited >= WRITE_DEADLINE && waited < WRITE_DEADLINE + Duration::from_secs(1),
                "{waited:?}"
            );
        }
        assert!(after.starts_with("HTTP/1.1 200 OK\r\n"), "{after}");
    }

    #[tokio::test(start_paused = true)]
    async fn should_answer_431_when_the_head_outgrows_its_bound() {
        // given: a head that never ends, longer than the bound
        let (tx, incoming) = streams();
        let source = Slow::new("mayfly_epoch 1\n", Takes::OneYield);
        let stop = Shutdown::new();
        let mut request = b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nX-Long: ".to_vec();
        request.extend(std::iter::repeat_n(b'a', MAX_REQUEST_HEAD));
        let started = Instant::now();

        // when
        let script = async {
            let answer = ask(&tx, &request).await;
            stop.cancel();
            (answer, started.elapsed())
        };
        let ((), (answer, waited)) =
            tokio::join!(serve_from(&incoming, &source, stop.signal()), script);

        // then: refused at once, never scraped
        assert!(answer.starts_with("HTTP/1.1 431 "), "{answer}");
        assert!(waited < REQUEST_DEADLINE, "{waited:?}");
        assert_eq!(source.scrapes.get(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn should_close_a_connection_unanswered_when_every_slot_is_held() {
        // given: every slot held, then one more
        let (tx, incoming) = streams();
        let source = Slow::new("mayfly_epoch 1\n", Takes::OneYield);
        let stop = Shutdown::new();
        let _held: Vec<DuplexStream> = (0..MAX_CONNECTIONS).map(|_| connect(&tx)).collect();
        let mut extra = connect(&tx);
        let started = Instant::now();

        // when
        let script = async {
            let answer = read_answer(&mut extra).await;
            stop.cancel();
            (answer, started.elapsed())
        };
        let ((), (answer, waited)) =
            tokio::join!(serve_from(&incoming, &source, stop.signal()), script);

        // then: closed with nothing written, before any deadline
        assert_eq!(answer, "");
        assert!(waited < REQUEST_DEADLINE, "{waited:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn should_return_when_stopped_with_connections_open() {
        // given: two connections waiting on their heads
        let (tx, incoming) = streams();
        let source = Slow::new("mayfly_epoch 1\n", Takes::OneYield);
        let stop = Shutdown::new();
        let mut open: Vec<DuplexStream> = (0..2).map(|_| connect(&tx)).collect();
        let started = Instant::now();

        // when: stopped a second in, the server having taken both
        let script = async {
            tokio::time::advance(Duration::from_secs(1)).await;
            stop.cancel();
        };
        let ((), ()) = tokio::join!(serve_from(&incoming, &source, stop.signal()), script);
        let stopped = started.elapsed();
        drop(incoming);

        // then: returned at once; the connections were dropped unanswered
        assert!(stopped < REQUEST_DEADLINE, "{stopped:?}");
        for client in &mut open {
            assert_eq!(read_answer(client).await, "");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn should_answer_503_when_the_scrape_outlives_its_deadline() {
        // given: a source that never finishes
        let (tx, incoming) = streams();
        let source = Slow::new("mayfly_epoch 1\n", Takes::Forever);
        let stop = Shutdown::new();
        let started = Instant::now();

        // when
        let script = async {
            let answer = ask(&tx, GET).await;
            stop.cancel();
            (answer, started.elapsed())
        };
        let ((), (answer, waited)) =
            tokio::join!(serve_from(&incoming, &source, stop.signal()), script);

        // then: 503 at the deadline
        assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
        assert!(
            answer.ends_with("the scrape did not finish in time\n"),
            "{answer}"
        );
        assert!(
            waited >= SCRAPE_DEADLINE && waited < SCRAPE_DEADLINE + Duration::from_secs(1),
            "{waited:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn should_serve_one_scrape_to_every_client_when_they_ask_while_it_is_fresh() {
        // given: a scrape still in flight when the next caller asks, served cached
        let cached = Cached::new(Slow::new("mayfly_epoch 1\n", Takes::OneYield), FRESH_FOR);

        // when: three ask at once, one more while it is fresh, one once it is stale
        let (a, b, c) = tokio::join!(cached.scrape(), cached.scrape(), cached.scrape());
        let during = cached.source.scrapes.get();
        let fresh = cached.scrape().await;
        let while_fresh = cached.source.scrapes.get();
        tokio::time::advance(FRESH_FOR).await;
        let stale = cached.scrape().await;

        // then: one scrape for the four, a second once stale
        for answer in [a, b, c, fresh, stale] {
            assert_eq!(answer.as_deref(), Ok("mayfly_epoch 1\n"));
        }
        assert_eq!((during, while_fresh), (1, 1));
        assert_eq!(cached.source.scrapes.get(), 2);
    }
}
