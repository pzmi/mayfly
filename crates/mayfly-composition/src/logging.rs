//! `mayflyd`'s log output (plan §12, fnd §5, RT-04): one JSON object per line on stderr.
//!
//! **Shape.** Each `tracing` event becomes one line, written with a single `write_all` under a
//! lock so lines from different threads never interleave:
//! `{"attempt_id":"a1","event":"job_refused","level":"WARN","target":"mayfly_control::listener","ts":"2026-12-21T10:00:00.000Z"}`,
//! every key, the line's own and the event's fields alike, in one alphabetical order. `event` is the event's fixed `snake_case` name (its message, `ARCH-log-event-name`); every
//! field keeps its name; the fields of the spans the event is inside are under `span`, the
//! innermost winning on a name both carry. Numbers and booleans stay JSON numbers and booleans;
//! everything else is its `Display` or `Debug` text.
//!
//! **Where.** Standard error, in terminal mode and under a service manager alike: launchd and
//! systemd keep a service's standard error themselves (OPS-01 points them at ADR 0091
//! decision 5's log places, `~/Library/Logs/mayfly` and `$XDG_STATE_HOME/mayfly/logs`), so the
//! daemon opens no log file of its own and never rotates one. Standard output stays the ready
//! line's alone.
//!
//! **Levels.** mayfly's own targets (`mayfly*`) log at the configured `[log] level`
//! ([`DEFAULT_LEVEL`], INFO, when absent: start, stop and the other important changes of fnd
//! §5.2, so a healthy daemon is (almost) silent); every other target (reqwest, hyper, rustls,
//! the runtime) at WARN, or at the configured level when that is stricter.
//!
//! **Redaction, the second line (fnd §5.3).** Secrets are `Secret<T>`, which prints
//! `<redacted>`, and never reach a field as text. As a second line every string a line carries
//! (a field, a span field, an error's text, a `Debug` rendering) goes through [`scrub`], which
//! replaces the shapes a secret takes: a PEM block, a GitHub token (`ghs_…`, `github_pat_…`),
//! a JWT, a long base64 run (a JIT config), a runner registration token. Pinned by
//! `tests::should_not_write_a_secret_when_one_reaches_any_log_path` and
//! `tests::should_redact_each_secret_shape_when_a_string_carries_one`.
//!
//! Rejected alternatives: `tracing-subscriber`'s `fmt` and `json` features, which pull an
//! ANSI and a serde-bridge stack and write a field's text without a hook to scrub it; a hand-made
//! `Subscriber`, which would re-implement the span registry this layer stands on.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::sync::{Mutex, PoisonError};

use mayfly_control::store::Clock as _;
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;

use crate::clocks::SystemClock;

/// The level of mayfly's own targets when `[log] level` is absent.
pub const DEFAULT_LEVEL: Level = Level::INFO;

/// The prefix of every target mayfly's own crates log under.
const OWN_TARGETS: &str = "mayfly";

/// What replaces a secret-shaped run of text.
pub const REDACTED: &str = "<redacted>";

/// The filter: mayfly's targets at `level`, every other target at WARN or the stricter
/// `level`.
fn targets(level: Level) -> Targets {
    let own = LevelFilter::from_level(level);
    let others = own.min(LevelFilter::WARN);
    Targets::new()
        .with_target(OWN_TARGETS, own)
        .with_default(others)
}

/// The daemon's subscriber, writing each line to `out`.
pub fn subscriber<W>(level: Level, out: W) -> impl Subscriber + Send + Sync
where
    W: Write + Send + 'static,
{
    tracing_subscriber::registry()
        .with(targets(level))
        .with(JsonLines {
            out: Mutex::new(out),
        })
}

/// Installs [`subscriber`] over standard error as the process's default; `false` when one was
/// installed already (a second call changes nothing). On success it also installs a panic hook
/// that writes the panic as one ERROR line, `daemon_panicked`, through the same layer (so the
/// message and location are scrubbed and stay one JSON line), instead of the default hook's
/// free text on standard error. The hook is instrumentation and carries no test (fnd §5.6).
pub fn install(level: Level) -> bool {
    let installed =
        tracing::subscriber::set_global_default(subscriber(level, std::io::stderr())).is_ok();
    if installed {
        std::panic::set_hook(Box::new(|info| {
            tracing::error!(panic = %info, "daemon_panicked");
        }));
    }
    installed
}

/// The layer that writes JSON lines.
struct JsonLines<W> {
    out: Mutex<W>,
}

/// The fields of a span, kept in its extensions.
#[derive(Default)]
struct Fields(BTreeMap<String, Value>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let text = format!("{value:?}");
        self.0.insert(
            field.name().to_owned(),
            Value::String(scrub(&text).into_owned()),
        );
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(
            field.name().to_owned(),
            Value::String(scrub(value).into_owned()),
        );
    }

    /// The error's text and its whole source chain, `outer: inner: root`, so the cause a
    /// wrapper hides still reaches the line, scrubbed like any other string.
    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        let mut text = value.to_string();
        let mut source = value.source();
        while let Some(cause) = source {
            text.push_str(": ");
            text.push_str(&cause.to_string());
            source = cause.source();
        }
        self.0.insert(
            field.name().to_owned(),
            Value::String(scrub(&text).into_owned()),
        );
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().to_owned(), Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_owned(), Value::from(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_owned(), Value::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.insert(field.name().to_owned(), Value::from(value));
    }
}

impl<S, W> Layer<S> for JsonLines<W>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: Write + Send + 'static,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(fields);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && let Some(fields) = span.extensions_mut().get_mut::<Fields>()
        {
            values.record(fields);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut spans = Map::new();
        if let Some(scope) = ctx.event_scope(event) {
            for span in scope.from_root() {
                if let Some(own) = span.extensions().get::<Fields>() {
                    spans.extend(own.0.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
            }
        }
        let meta = event.metadata();
        let line = line(
            &timestamp(SystemClock.now().get()),
            *meta.level(),
            meta.target(),
            fields.0,
            spans,
        );
        let mut out = self.out.lock().unwrap_or_else(PoisonError::into_inner);
        // a log line that cannot be written is dropped: logging never fails the daemon
        let _ = out.write_all(line.as_bytes());
        let _ = out.flush();
    }
}

/// One line, newline-terminated. A field named like one of the line's own keys is written as
/// `field.<name>` so it never hides them.
fn line(
    ts: &str,
    level: Level,
    target: &str,
    mut fields: BTreeMap<String, Value>,
    spans: Map<String, Value>,
) -> String {
    let mut object = Map::new();
    object.insert("ts".to_owned(), Value::from(ts));
    object.insert("level".to_owned(), Value::from(level.as_str()));
    object.insert("target".to_owned(), Value::from(target));
    let event = fields.remove("message").unwrap_or(Value::Null);
    object.insert("event".to_owned(), event);
    if !spans.is_empty() {
        object.insert("span".to_owned(), Value::Object(spans));
    }
    for (name, value) in fields {
        let key = if object.contains_key(&name) {
            format!("field.{name}")
        } else {
            name
        };
        object.insert(key, value);
    }
    let mut text = Value::Object(object).to_string();
    text.push('\n');
    text
}

/// `ms` since the Unix epoch as RFC 3339 in UTC with milliseconds. Pinned by
/// `tests::should_format_the_instant_in_utc_when_a_timestamp_is_written`.
#[must_use]
pub fn timestamp(ms: u64) -> String {
    let secs = ms / 1000;
    let days = i64::try_from(secs / 86_400).unwrap_or(i64::MAX);
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms % 1000
    )
}

/// The proleptic Gregorian date of `days` since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// The prefixes of GitHub's token formats (installation, personal, OAuth, user-to-server,
/// refresh, fine-grained personal).
const TOKEN_PREFIXES: &[&str] = &["ghs_", "ghp_", "gho_", "ghu_", "ghr_", "github_pat_"];

/// The shortest base64 run read as a secret (a JIT config is far longer; a SHA-256 in hex is
/// 64 lowercase characters, never redacted, having no capital).
const BASE64_RUN: usize = 40;

/// The shortest upper-case alphanumeric run read as a runner registration token (29
/// characters; a ULID is 26).
const REGISTRATION_RUN: usize = 29;

/// `text` with every secret-shaped part replaced by [`REDACTED`]: a PEM block, a GitHub token,
/// a JWT, a base64 run of at least [`BASE64_RUN`] characters mixing capitals, small letters and
/// digits, an alphanumeric capitals-and-digits run of at least [`REGISTRATION_RUN`]. Borrowed
/// when nothing matched. Over-redaction (a long mixed-case path segment) is accepted; a
/// secret shape left alone is not. Pinned by
/// `tests::should_redact_each_secret_shape_when_a_string_carries_one` and
/// `tests::should_keep_ids_digests_and_names_when_a_string_carries_them`.
#[must_use]
pub fn scrub(text: &str) -> Cow<'_, str> {
    let without_pem = scrub_pem(text);
    let mut out = String::with_capacity(without_pem.len());
    let mut changed = matches!(without_pem, Cow::Owned(_));
    let mut rest: &str = &without_pem;
    while !rest.is_empty() {
        let start = rest.find(is_token_char).unwrap_or(rest.len());
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let end = rest.find(|c| !is_token_char(c)).unwrap_or(rest.len());
        let run = &rest[..end];
        if is_secret_run(run) {
            out.push_str(REDACTED);
            changed = true;
        } else {
            out.push_str(run);
        }
        rest = &rest[end..];
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '=' | '.')
}

fn is_base64_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '=')
}

fn is_secret_run(run: &str) -> bool {
    let token = TOKEN_PREFIXES.iter().any(|prefix| {
        run.match_indices(prefix).any(|(at, _)| {
            run[at + prefix.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .count()
                >= 16
        })
    });
    let jwt = run.contains("eyJ") && run.matches('.').count() >= 2 && run.len() >= 32;
    token
        || jwt
        || run
            .split(|c| !is_base64_char(c))
            .any(|part| is_base64_secret(part) || is_registration_token(part))
}

fn is_base64_secret(part: &str) -> bool {
    part.len() >= BASE64_RUN
        && part.chars().any(|c| c.is_ascii_uppercase())
        && part.chars().any(|c| c.is_ascii_lowercase())
        && part.chars().any(|c| c.is_ascii_digit())
}

fn is_registration_token(part: &str) -> bool {
    part.len() >= REGISTRATION_RUN
        && part
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && part.chars().any(|c| c.is_ascii_uppercase())
        && part.chars().any(|c| c.is_ascii_digit())
}

/// `text` with each PEM block (`-----BEGIN …-----` to its `-----END …-----`, or to the end
/// when it has none) replaced.
fn scrub_pem(text: &str) -> Cow<'_, str> {
    const BEGIN: &str = "-----BEGIN";
    const END: &str = "-----END";
    if !text.contains(BEGIN) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(BEGIN) {
        out.push_str(&rest[..at]);
        out.push_str(REDACTED);
        let block = &rest[at..];
        rest = block.find(END).map_or("", |end| {
            let tail = &block[end + END.len()..];
            tail.find("-----").map_or("", |close| &tail[close + 5..])
        });
    }
    out.push_str(rest);
    Cow::Owned(out)
}

#[cfg(test)]
pub(crate) mod capture {
    //! A subscriber whose lines a unit test reads back.

    use std::io::Write;
    use std::sync::{Arc, Mutex, PoisonError};

    use tracing::Level;

    use super::subscriber;

    /// A writer the test reads back.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
                .into_owned()
        }
    }

    /// What `emit` logs through [`subscriber`] at `level`, as text.
    pub(crate) fn captured(level: Level, emit: impl FnOnce()) -> String {
        let out = Captured::default();
        tracing::subscriber::with_default(subscriber(level, out.clone()), emit);
        out.text()
    }
}

#[cfg(test)]
mod tests {

    use mayfly_domain::Secret;

    use super::capture::captured;
    use super::*;

    /// Canary secrets of every shape mayfly handles (synthetic). Every one is assembled at run
    /// time, so no secret-shaped text is committed (`.gitleaks.toml`).
    fn pem() -> String {
        let armour = |edge: &str| format!("-----{edge} RSA {} KEY-----", "PRIVATE");
        format!(
            "{}\nMIIEowIBAAKCAQEAcanaryKeyBodyLine1\nZm9vYmFyY2FuYXJ5S2V5Qm9keUxpbmUy\n{}",
            armour("BEGIN"),
            armour("END")
        )
    }

    fn jwt() -> String {
        [
            "eyJhbGciOiJSUzI1NiJ9",
            "eyJpc3MiOiJjYW5hcnkifQ",
            "Q2FuYXJ5U2lnbmF0dXJlMDEyMzQ1Njc4OQ",
        ]
        .join(".")
    }

    /// A GitHub App installation token's shape.
    fn installation_token() -> String {
        format!("{}_CanaryInstallationToken0123456789ab", "ghs")
    }

    /// A fine-grained personal access token's shape.
    fn personal_token() -> String {
        format!("{}_pat_11CANARY0_Canary0123456789abcdefghij", "github")
    }

    /// A JIT config's shape: one long base64 run.
    fn jit_config() -> String {
        [
            "eyIucnVubmVyIjoiZXdvZ0lDSkJaMlZ1ZEVsa0lqb2dNVEFzQ2lBZ0lr",
            "Rm5aVzUwVG1GdFpTSTZJQ0pqWVc1aGNua2lDbjA9In0=",
        ]
        .concat()
    }

    /// A runner registration token's shape.
    fn registration_token() -> String {
        ["AABCANARY", "0123456789REGTOKEN42"].concat()
    }

    fn canaries() -> Vec<String> {
        vec![
            pem(),
            installation_token(),
            personal_token(),
            jwt(),
            jit_config(),
            registration_token(),
        ]
    }

    /// The parts of each canary that must not appear (a PEM's body lines, the others whole).
    fn telltales() -> Vec<String> {
        let mut out: Vec<String> = [
            "canaryKeyBodyLine1",
            "Zm9vYmFyY2FuYXJ5S2V5Qm9keUxpbmUy",
            "PRIVATE KEY",
        ]
        .map(str::to_owned)
        .to_vec();
        out.extend([
            installation_token(),
            personal_token(),
            jit_config(),
            registration_token(),
            jwt(),
        ]);
        out
    }

    #[derive(Debug)]
    struct Failure(String);

    impl fmt::Display for Failure {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "request failed: {}", self.0)
        }
    }

    impl std::error::Error for Failure {}

    #[test]
    fn should_not_write_a_secret_when_one_reaches_any_log_path() {
        // given: every canary, wrapped in `Secret` and as plain text, through each way a value
        // reaches a line: a string field, `Display` (`%`), `Debug` (`?`), an error, a type
        // holding a secret, a span field recorded at creation and later, and at every level
        let out = captured(Level::TRACE, || {
            for canary in canaries() {
                let secret = Secret::new(canary.to_owned());
                let holder = ("app", Secret::new(canary.to_owned()));
                let failure = Failure(canary.to_owned());
                let span = tracing::warn_span!(
                    "unit",
                    token = canary.as_str(),
                    late = tracing::field::Empty
                );
                let _entered = span.enter();
                span.record("late", canary.as_str());

                // when
                tracing::error!(secret = %secret, debug = ?secret, "secret_field");
                tracing::warn!(text = canary.as_str(), "plain_field");
                tracing::info!(shown = %canary, "display_field");
                tracing::debug!(debugged = ?canary, "debug_field");
                tracing::trace!(holder = ?holder, "holder_field");
                tracing::warn!(error = &failure as &dyn std::error::Error, "error_field");
            }
        });

        // then: six events per canary written, none carrying a secret
        assert_eq!(out.lines().count(), 6 * canaries().len(), "{out}");
        for telltale in telltales() {
            assert!(!out.contains(telltale.as_str()), "{telltale} in {out}");
        }
        assert!(out.contains("<redacted>"), "{out}");
        for line in out.lines() {
            let parsed: Value = serde_json::from_str(line).expect("each line is JSON");
            assert!(parsed["event"].is_string(), "{line}");
            assert_eq!(parsed["span"]["token"], REDACTED, "{line}");
            assert_eq!(parsed["span"]["late"], REDACTED, "{line}");
        }
    }

    #[test]
    fn should_redact_each_secret_shape_when_a_string_carries_one() {
        // given
        for canary in canaries() {
            let text = format!("calling with {canary} now");

            // when
            let scrubbed = scrub(&text);

            // then
            assert!(
                scrubbed.starts_with("calling with <redacted>"),
                "{scrubbed}"
            );
            assert!(scrubbed.ends_with(" now"), "{scrubbed}");
            for telltale in telltales() {
                assert!(
                    !scrubbed.contains(telltale.as_str()),
                    "{telltale} in {scrubbed}"
                );
            }
        }
    }

    #[test]
    fn should_keep_ids_digests_and_names_when_a_string_carries_them() {
        // given: an attempt id, an image digest, a VM name, a pool, a repository, a path and a
        // version: none is a secret
        let text = "attempt 0000000000000000000000000000002a sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa mf-lin-0001-g3 pool=lin example-org/app /var/lib/mayfly/journal.db 2.330.0 https://api.github.com/orgs/example-org";

        // when
        let scrubbed = scrub(text);

        // then
        assert_eq!(scrubbed, text);
        assert!(matches!(scrubbed, Cow::Borrowed(_)));
    }

    #[test]
    fn should_write_one_json_line_with_its_name_and_fields_when_an_event_is_logged() {
        // given
        let out = captured(Level::INFO, || {
            // when
            tracing::warn!(
                pool = "lin",
                retry_s = 30_u64,
                done = false,
                "listener_tick_failed"
            );
        });

        // then
        let line: Value = serde_json::from_str(out.trim_end()).expect("one JSON line");
        assert_eq!(line["level"], "WARN");
        assert_eq!(line["event"], "listener_tick_failed");
        assert_eq!(line["pool"], "lin");
        assert_eq!(line["retry_s"], 30);
        assert_eq!(line["done"], false);
        assert!(
            line["target"]
                .as_str()
                .is_some_and(|t| t.starts_with("mayfly_composition")),
            "{line}"
        );
        assert!(
            line["ts"].as_str().is_some_and(|t| t.ends_with('Z')),
            "{line}"
        );
    }

    #[test]
    fn should_hold_other_targets_to_warn_when_mayfly_logs_at_debug() {
        // given
        let out = captured(Level::DEBUG, || {
            // when
            tracing::info!(target: "hyper::proto", "connection_opened");
            tracing::warn!(target: "hyper::proto", "connection_reset");
            tracing::debug!("own_detail");
            tracing::trace!("own_trace");
        });

        // then
        let events: Vec<String> = out
            .lines()
            .map(|l| {
                serde_json::from_str::<Value>(l).expect("JSON")["event"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        assert_eq!(events, ["connection_reset", "own_detail"]);
    }

    #[test]
    fn should_hold_every_target_to_error_when_the_level_is_error() {
        // given
        let out = captured(Level::ERROR, || {
            // when
            tracing::warn!(target: "hyper::proto", "connection_reset");
            tracing::warn!("own_warning");
            tracing::error!("own_error");
        });

        // then
        assert_eq!(out.lines().count(), 1, "{out}");
        assert!(out.contains("own_error"), "{out}");
    }

    #[test]
    fn should_format_the_instant_in_utc_when_a_timestamp_is_written() {
        // given
        let cases = [
            (0, "1970-01-01T00:00:00.000Z"),
            (951_782_400_123, "2000-02-29T00:00:00.123Z"),
            (1_798_761_599_999, "2026-12-31T23:59:59.999Z"),
        ];
        for (ms, expected) in cases {
            // when
            let text = timestamp(ms);

            // then
            assert_eq!(text, expected);
        }
    }
}
