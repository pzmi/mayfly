//! The report `hw01` writes: versioned JSON, one section per part. A section holds one entry per
//! check (`pass`, `fail` with bounded evidence, or `not_run` with its reason and what was seen all
//! the same), the commit it ran
//! at, the host's macOS, Tart and toolchain versions, the time and disk it took, and what cleanup
//! could not delete. Everything passes [`Redactor::value`] before it is written; evidence that
//! fails it fails its check and is dropped. [`validate`] is the schema, checked on every report
//! before it is written and by `should_match_the_schema_when_a_section_holds_every_status`.
//!
//! **One file for every run** ([`Book`]): it is replaced whole after each check, so a crash loses at
//! most the check that was running, and a part replaces its own section only. Pinned by
//! `should_keep_the_other_parts_when_one_part_is_written_again`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{Value, json};

use super::last;
use super::parts::{ALL, Part};
use super::redact::Redactor;

/// The report's `schema` value.
pub const SCHEMA: &str = "mayfly-hw01-report";

/// The report's `version`.
pub const VERSION: u64 = 2;

/// The most evidence items one check keeps.
const MAX_EVIDENCE: usize = 40;

/// The most characters one evidence string keeps.
const MAX_TEXT: usize = 1000;

/// A check's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// It held.
    Pass,
    /// It did not; the evidence says how.
    Fail,
    /// It could not run; the reason says why.
    NotRun(String),
}

/// One check's entry.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckResult {
    /// Stable id (`tart-version`, `IC-01`, …).
    pub id: String,
    /// The task whose assumption it confirms (`TART-01`, `DP-07`, …).
    pub task: &'static str,
    /// The verdict.
    pub status: Status,
    /// Bounded evidence: exit codes, JSON shapes, the wording that matters.
    pub evidence: Vec<Value>,
}

impl CheckResult {
    /// A passing check.
    pub fn pass(id: &str, task: &'static str, evidence: Vec<Value>) -> Self {
        Self {
            id: id.to_owned(),
            task,
            status: Status::Pass,
            evidence,
        }
    }

    /// A failed check.
    pub fn fail(id: &str, task: &'static str, evidence: Vec<Value>) -> Self {
        Self {
            id: id.to_owned(),
            task,
            status: Status::Fail,
            evidence,
        }
    }

    /// A check that could not run, or did not see what it is there to see.
    pub fn not_run(id: &str, task: &'static str, reason: &str) -> Self {
        Self {
            id: id.to_owned(),
            task,
            status: Status::NotRun(reason.to_owned()),
            evidence: Vec::new(),
        }
    }

    /// The same with what was seen.
    pub fn with(mut self, evidence: Vec<Value>) -> Self {
        self.evidence = evidence;
        self
    }

    /// Pass when `held`, fail otherwise, with `evidence` either way.
    pub fn verdict(id: &str, task: &'static str, held: bool, evidence: Vec<Value>) -> Self {
        if held {
            Self::pass(id, task, evidence)
        } else {
            Self::fail(id, task, evidence)
        }
    }
}

/// How far a part got.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum State {
    /// It began, and no end was written: it still runs, or it was cut off.
    #[default]
    Unfinished,
    /// Every check was reached.
    Finished,
    /// Ctrl-C or a termination signal ended it early.
    Interrupted,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Unfinished => "unfinished",
            Self::Finished => "finished",
            Self::Interrupted => "interrupted",
        }
    }
}

/// What one part reports.
#[derive(Debug, Clone, Default)]
pub struct Section {
    /// The checkout's commit, with `+changes` when it had any.
    pub commit: String,
    /// `macos`, `tart`, `rustc`, `cargo`.
    pub versions: BTreeMap<String, String>,
    /// How far it got.
    pub state: State,
    /// Whether an earlier run's images were there, so that its time holds no download of them.
    pub images_were_kept: bool,
    /// How long its checks took so far, cleanup not included.
    pub seconds: u64,
    /// The most free space went down while it ran, whoever used it.
    pub disk_used_peak_bytes: u64,
    /// Each check, in run order.
    pub checks: Vec<CheckResult>,
    /// What the run's cleanup could not delete.
    pub leftovers: Vec<String>,
}

fn bounded(value: &Value) -> Value {
    match value {
        Value::String(s) if s.chars().count() > MAX_TEXT => {
            Value::String(s.chars().take(MAX_TEXT).chain("…".chars()).collect())
        }
        Value::Array(items) => Value::Array(items.iter().take(MAX_EVIDENCE).map(bounded).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .take(MAX_EVIDENCE)
                .map(|(k, v)| (k.clone(), bounded(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `value` with each scalar replaced by its type's name: the shape of a JSON answer, never its
/// values.
pub fn shape(value: &Value) -> Value {
    match value {
        Value::Null => json!("null"),
        Value::Bool(_) => json!("bool"),
        Value::Number(n) if n.is_i64() || n.is_u64() => json!("integer"),
        Value::Number(_) => json!("number"),
        Value::String(_) => json!("string"),
        Value::Array(items) => Value::Array(items.iter().take(2).map(shape).collect()),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), shape(v))).collect())
        }
    }
}

impl Section {
    /// The section as JSON, every string redacted and then shortened; a check whose evidence leaks
    /// fails with its evidence dropped. Pinned by
    /// `tests::should_leave_no_half_of_a_name_when_evidence_is_shortened`.
    pub fn to_json(&self, redactor: &Redactor) -> Value {
        let checks: Vec<Value> = self
            .checks
            .iter()
            .map(|check| {
                let id = redactor.text(&check.id);
                // redacted whole, then shortened: half a name would not be found
                let evidence = check.evidence.iter().take(MAX_EVIDENCE).cloned().collect();
                let redacted = redactor
                    .value(&Value::Array(evidence))
                    .map(|evidence| bounded(&evidence));
                let (status, evidence, reason) = match (&check.status, redacted) {
                    (_, Err(leak)) => (
                        "fail",
                        Vec::new(),
                        Some(format!("evidence dropped: it failed redaction ({leak})")),
                    ),
                    (Status::Pass, Ok(Value::Array(e))) => ("pass", e, None),
                    (Status::Fail, Ok(Value::Array(e))) => ("fail", e, None),
                    (Status::NotRun(why), Ok(Value::Array(e))) => ("not_run", e, Some(why.clone())),
                    (_, Ok(_)) => (
                        "fail",
                        Vec::new(),
                        Some("evidence was not a list".to_owned()),
                    ),
                };
                let reason = reason.map(|r| {
                    let text = redactor.text(&r);
                    if redactor.leak(&text).is_some() {
                        "the reason failed redaction".to_owned()
                    } else {
                        text
                    }
                });
                let mut entry = json!({
                    "id": id,
                    "task": check.task,
                    "status": status,
                    "evidence": evidence,
                });
                if let Some(reason) = reason {
                    entry["reason"] = json!(reason);
                }
                entry
            })
            .collect();
        let scrub = |text: &str| {
            let text = redactor.text(text);
            if redactor.leak(&text).is_some() {
                "<redacted>".to_owned()
            } else {
                text
            }
        };
        json!({
            "commit": scrub(&self.commit),
            "other_commit": false,
            "versions": self.versions.iter().map(|(k, v)| (k.clone(), json!(scrub(v)))).collect::<serde_json::Map<_, _>>(),
            "state": self.state.name(),
            "images_were_kept": self.images_were_kept,
            "seconds": self.seconds,
            "disk_used_peak_bytes": self.disk_used_peak_bytes,
            "checks": checks,
            "leftovers": self.leftovers.iter().map(|l| scrub(l)).collect::<Vec<_>>(),
        })
    }
}

/// The report file and what it holds.
#[derive(Debug, Clone)]
pub struct Book {
    /// Where it is.
    pub path: PathBuf,
    report: Value,
}

impl Book {
    /// The report at `path` with its earlier parts, or a new one when there is none; `images` are the
    /// pinned ones, as (name, repository, digest).
    ///
    /// # Errors
    /// There is a file that is no report of this version: it is left alone.
    pub fn open(path: PathBuf, images: &[(&str, &str, &str)]) -> Result<Self, String> {
        let parts = match std::fs::read(&path) {
            Ok(text) => {
                let report = serde_json::from_slice::<Value>(&text)
                    .map_err(|e| e.to_string())
                    .and_then(|report| validate(&report).map(|()| report));
                let report = report.map_err(|e| {
                    format!(
                        "{} is not a report this hw01 can add to ({e}): move it away, or name \
                         another file with `--report`",
                        path.display()
                    )
                })?;
                report["parts"].clone()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        let report = json!({
            "schema": SCHEMA,
            "version": VERSION,
            "images": images.iter().map(|(name, repository, digest)| json!({
                "name": name, "repository": repository, "digest": digest,
            })).collect::<Vec<_>>(),
            "parts": parts,
        });
        Ok(Self { path, report })
    }

    /// The report as it is.
    pub fn report(&self) -> &Value {
        &self.report
    }

    /// Puts `section` in the place of `part`'s, marks the others that ran at another commit, and
    /// replaces the file.
    ///
    /// # Errors
    /// The report would not match its schema, or could not be written.
    pub fn put(&mut self, part: Part, section: Value) -> Result<(), String> {
        let commit = section["commit"].clone();
        let parts = &mut self.report["parts"];
        parts[part.name()] = section;
        for (_, other) in parts.as_object_mut().into_iter().flatten() {
            other["other_commit"] = json!(other["commit"] != commit);
        }
        validate(&self.report).map_err(|e| format!("the report does not match its schema: {e}"))?;
        let text = serde_json::to_string_pretty(&self.report).map_err(|e| e.to_string())?;
        last::replace(&self.path, format!("{text}\n").as_bytes())
    }
}

fn require<'a>(object: &'a Value, key: &str, kind: &str) -> Result<&'a Value, String> {
    let value = object.get(key).ok_or_else(|| format!("missing `{key}`"))?;
    let ok = match kind {
        "string" => value.is_string(),
        "integer" => value.is_u64(),
        "bool" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    };
    if ok {
        Ok(value)
    } else {
        Err(format!("`{key}` is not {kind}"))
    }
}

fn only(object: &Value, keys: &[&str], what: &str) -> Result<(), String> {
    let object = object
        .as_object()
        .ok_or_else(|| format!("{what} is not an object"))?;
    match object.keys().find(|k| !keys.contains(&k.as_str())) {
        Some(extra) => Err(format!("unknown key `{extra}`")),
        None => Ok(()),
    }
}

/// The report schema, version 2.
///
/// # Errors
/// The first field that does not match.
pub fn validate(report: &Value) -> Result<(), String> {
    only(
        report,
        &["schema", "version", "images", "parts"],
        "the report",
    )?;
    if require(report, "schema", "string")? != SCHEMA {
        return Err("wrong schema".to_owned());
    }
    if require(report, "version", "integer")? != VERSION {
        return Err("wrong version".to_owned());
    }
    for image in require(report, "images", "array")?
        .as_array()
        .into_iter()
        .flatten()
    {
        for key in ["name", "repository", "digest"] {
            require(image, key, "string")?;
        }
        let digest = image["digest"].as_str().unwrap_or_default();
        if !digest.starts_with("sha256:") || digest.len() != 71 {
            return Err(format!("an image digest is not sha256: {digest}"));
        }
    }
    for (name, section) in require(report, "parts", "object")?
        .as_object()
        .into_iter()
        .flatten()
    {
        if !ALL.iter().any(|part| part.name() == name) {
            return Err(format!("unknown part `{name}`"));
        }
        validate_section(section).map_err(|e| format!("part {name}: {e}"))?;
    }
    Ok(())
}

fn validate_section(report: &Value) -> Result<(), String> {
    let keys = [
        ("commit", "string"),
        ("other_commit", "bool"),
        ("versions", "object"),
        ("state", "string"),
        ("images_were_kept", "bool"),
        ("seconds", "integer"),
        ("disk_used_peak_bytes", "integer"),
        ("checks", "array"),
        ("leftovers", "array"),
    ];
    only(report, &keys.map(|(key, _)| key), "the section")?;
    for (key, kind) in keys {
        require(report, key, kind)?;
    }
    let states = [State::Unfinished, State::Finished, State::Interrupted];
    if !states.iter().any(|state| report["state"] == state.name()) {
        return Err(format!("unknown state {}", report["state"]));
    }
    for (_, v) in report["versions"].as_object().into_iter().flatten() {
        v.as_str().ok_or("a version is not a string")?;
    }
    for check in require(report, "checks", "array")?
        .as_array()
        .into_iter()
        .flatten()
    {
        let id = require(check, "id", "string")?;
        require(check, "task", "string")?;
        require(check, "evidence", "array")?;
        let status = require(check, "status", "string")?
            .as_str()
            .unwrap_or_default();
        match status {
            "pass" | "fail" => {}
            "not_run" => {
                require(check, "reason", "string")
                    .map_err(|e| format!("check {id}: not_run needs a reason ({e})"))?;
            }
            other => return Err(format!("check {id}: unknown status {other}")),
        }
    }
    for leftover in require(report, "leftovers", "array")?
        .as_array()
        .into_iter()
        .flatten()
    {
        leftover.as_str().ok_or("a leftover is not a string")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hw01::redact::Identity;
    use std::path::Path;

    fn section() -> Section {
        Section {
            commit: "c1".to_owned(),
            versions: BTreeMap::from([("tart".to_owned(), "2.41.1".to_owned())]),
            checks: vec![
                CheckResult::pass("tart-version", "TART-01", vec![json!("2.41.1")]),
                CheckResult::fail(
                    "get-json",
                    "TART-01",
                    vec![shape(&json!({"Memory": 4096, "Disk": null}))],
                ),
                CheckResult::not_run("IC-01", "DP-07", "the contract image was not built: push")
                    .with(vec![json!({"answered_after_ms": 5})]),
            ],
            leftovers: vec!["vm hw01-x-linux".to_owned()],
            ..Section::default()
        }
    }

    fn redactor() -> Redactor {
        Redactor::new(&Identity::default(), Path::new("/tmp/run"), &[], &[])
    }

    fn book(folder: &Path) -> Book {
        let digest = format!("sha256:{}", "a".repeat(64));
        let images = [("linux", "ghcr.io/example/linux", digest.as_str())];
        Book::open(folder.join("report.json"), &images).expect("a report")
    }

    #[test]
    fn should_match_the_schema_when_a_section_holds_every_status() {
        // given
        let folder = tempfile::tempdir().expect("tempdir");
        let mut book = book(folder.path());

        // when
        book.put(Part::Linux, section().to_json(&redactor()))
            .expect("written");

        // then
        let json = &book.report()["parts"]["linux"];
        let statuses: Vec<_> = json["checks"]
            .as_array()
            .expect("checks")
            .iter()
            .map(|c| c["status"].as_str().expect("status").to_owned())
            .collect();
        assert_eq!(statuses, ["pass", "fail", "not_run"]);
        assert_eq!(json["checks"][1]["evidence"][0]["Memory"], "integer");
        assert_eq!(json["checks"][1]["evidence"][0]["Disk"], "null");
        assert_eq!(json["checks"][2]["evidence"][0]["answered_after_ms"], 5);
        assert_eq!(json["state"], "unfinished");
    }

    #[test]
    fn should_keep_the_other_parts_when_one_part_is_written_again() {
        // given: two parts at one commit
        let folder = tempfile::tempdir().expect("tempdir");
        let mut first = book(folder.path());
        for part in [Part::Host, Part::Homes] {
            first
                .put(part, section().to_json(&redactor()))
                .expect("written");
        }

        // when: another run writes one of them at another commit
        let mut second = book(folder.path());
        let newer = Section {
            commit: "c2".to_owned(),
            checks: Vec::new(),
            ..section()
        };
        second
            .put(Part::Homes, newer.to_json(&redactor()))
            .expect("written");

        // then
        let text = std::fs::read(folder.path().join("report.json")).expect("the file");
        let written: Value = serde_json::from_slice(&text).expect("json");
        assert_eq!(&written, second.report());
        let part = |name: &str| written["parts"][name].clone();
        assert_eq!(part("host")["checks"].as_array().map(Vec::len), Some(3));
        assert_eq!(part("host")["other_commit"], true);
        assert_eq!(part("homes")["checks"], json!([]));
        assert_eq!(part("homes")["other_commit"], false);
        let mode = std::fs::metadata(folder.path().join("report.json")).expect("the file");
        let mode = std::os::unix::fs::PermissionsExt::mode(&mode.permissions());
        assert_eq!(mode & 0o777, 0o600);
        let files = std::fs::read_dir(folder.path()).expect("the folder");
        assert_eq!(files.count(), 1, "nothing else is left beside it");
    }

    #[test]
    fn should_leave_a_file_alone_when_it_is_no_report_of_this_version() {
        // given
        let folder = tempfile::tempdir().expect("tempdir");
        let path = folder.path().join("report.json");
        let older = "{\"schema\": \"mayfly-hw01-report\", \"version\": 1}";
        std::fs::write(&path, older).expect("a file");

        // when
        let opened = Book::open(path.clone(), &[]);

        // then
        assert!(opened.is_err_and(|e| e.contains("--report")));
        assert_eq!(std::fs::read_to_string(path).expect("the file"), older);
    }

    #[test]
    fn should_refuse_a_report_when_a_field_is_wrong_or_unknown() {
        // given
        let folder = tempfile::tempdir().expect("tempdir");
        let mut book = book(folder.path());
        book.put(Part::Linux, section().to_json(&redactor()))
            .expect("written");
        let changed = |change: fn(&mut Value)| {
            let mut report = book.report().clone();
            change(&mut report);
            report
        };
        let unknown = changed(|r| r["hostname"] = json!("x"));
        let part = changed(|r| r["parts"]["other"] = r["parts"]["linux"].clone());
        let state = changed(|r| r["parts"]["linux"]["state"] = json!("done"));
        let status = changed(|r| r["parts"]["linux"]["checks"][0]["status"] = json!("skipped"));
        let reasonless = changed(|r| {
            let check = r["parts"]["linux"]["checks"][2].as_object_mut();
            check.expect("object").remove("reason");
        });

        // when
        let verdicts = [unknown, part, state, status, reasonless].map(|r| validate(&r));

        // then
        for verdict in verdicts {
            assert!(verdict.is_err(), "{verdict:?}");
        }
    }

    #[test]
    fn should_leave_no_half_of_a_name_when_evidence_is_shortened() {
        // given: what the owner has, lying across the cut at every place it could
        let identity = Identity {
            username: Some("pat".to_owned()),
            home: Some("/Users/pat".to_owned()),
            hostnames: vec!["owners-mac.local".to_owned()],
            ..Identity::default()
        };
        let named = "/Users/pat/x 8e:22:11:00:aa:01 owners-mac.local ";
        let evidence = (0..named.len()).map(|n| {
            let before = "z".repeat(MAX_TEXT - 1 - n);
            json!(format!("{before} {named}{named}"))
        });
        let checks = evidence.map(|e| CheckResult::pass("x", "TART-01", vec![e]));
        let section = Section {
            checks: checks.collect(),
            ..section()
        };

        // when
        let json = section.to_json(&Redactor::new(&identity, Path::new("/tmp/run"), &[], &[]));

        // then
        for check in json["checks"].as_array().expect("checks") {
            assert_eq!(check["status"], "pass");
            let text = check["evidence"][0].as_str().expect("text");
            assert_eq!(text.chars().count(), MAX_TEXT + 1);
            for half in ["/U", "8e:", "ow"] {
                assert!(!text.contains(half), "{half} in {text}");
            }
        }
    }

    #[test]
    fn should_fail_a_check_and_drop_its_evidence_when_it_leaks_after_redaction() {
        // given: a name the redactor replaces keeps the check; a token in a key does not
        let mut leaky = section();
        // A JWT-shaped key, built at run time (no scanner-shaped literal in the repository).
        let jwt = format!(
            "{}{}.{}{}.sig",
            "ey", "JhbGciOiJIUzI1NiJ9", "ey", "JzdWIiOiIxIn0"
        );
        let mut key = serde_json::Map::new();
        key.insert(jwt, json!(1));
        leaky.checks[0].evidence = vec![Value::Object(key)];

        // when
        let json = leaky.to_json(&redactor());

        // then
        let check = &json["checks"][0];
        assert_eq!(check["status"], "fail");
        assert_eq!(check["evidence"], json!([]));
        assert!(
            check["reason"]
                .as_str()
                .expect("reason")
                .contains("redaction")
        );
    }
}
