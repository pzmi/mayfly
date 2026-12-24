//! Every code a store failure carries, and whether the same request may be answered later
//! (`SaveError::may_pass`, CP-20). A code added to the adapter or to the control plane fails here
//! until it is decided: one wrongly said to pass holds up every observation behind it for good.

use std::collections::BTreeMap;
use std::path::Path;

use mayfly_control::journal::StorageError;
use mayfly_control::store::SaveError;

/// Each code and whether it may pass.
const CODES: [(&str, bool); 38] = [
    ("bound_stream_without_event", false),
    ("busy", true),
    ("cannot_open", true),
    ("commit_failed", false),
    ("connection_lost", true),
    ("constraint_failed", false),
    ("copy_not_a_file", false),
    ("copy_of_another_version", false),
    ("copy_out_of_date", false),
    ("copy_was_opened", false),
    ("disk_full", true),
    ("engine_error", false),
    ("fence_exhausted", false),
    ("generation_active", false),
    ("generation_exhausted", false),
    ("history_rewrite_refused", false),
    ("identity_mismatch", false),
    ("injected_failure", false),
    ("instant_out_of_range", false),
    ("io_error", true),
    ("not_a_database", false),
    ("out_of_memory", true),
    ("path_not_utf8", false),
    ("permission_denied", true),
    ("read_only", true),
    ("reader_gone", true),
    ("rebuild_superseded", false),
    ("receipt_conflict", false),
    ("refusal_unbound", false),
    ("reply_lost", false),
    ("revision_exhausted", false),
    ("revision_taken", false),
    ("row_outside_stream", false),
    ("row_rejected", false),
    ("row_unreadable", false),
    ("store_corrupt", false),
    ("unknown_consumer", false),
    ("writer_gone", true),
];

/// What makes a code from a literal, and the names it may be given instead of one: the bodies
/// that pass on a code made elsewhere.
const MAKERS: [&str; 3] = ["StorageError::new(", "storage(", "Stop::Unknown("];
const PASSED_ON: [&str; 2] = ["code)", "code: &'static str)"];

fn sources(dir: &Path, found: &mut Vec<String>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for entry in entries {
        let path = entry.unwrap_or_else(|e| panic!("{e}")).path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|e| e == "rs") {
            found.push(std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{e}")));
        }
    }
}

/// The codes `source` makes, and what it makes one from that is neither a literal nor passed on.
fn codes_of(source: &str) -> (Vec<String>, Vec<String>) {
    let (mut codes, mut unread) = (Vec::new(), Vec::new());
    for maker in MAKERS {
        for (at, _) in source.match_indices(maker) {
            let argument = source[at + maker.len()..].trim_start();
            if let Some(literal) = argument.strip_prefix('"') {
                codes.push(literal.split('"').next().unwrap_or_default().to_owned());
            } else if !PASSED_ON.iter().any(|name| argument.starts_with(name)) {
                unread.push(argument.chars().take(40).collect());
            }
        }
    }
    (codes, unread)
}

#[test]
fn should_say_which_codes_may_pass_when_every_code_is_listed() {
    // given: the sources of the adapter and of the control plane, where every code is made
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    sources(&here.join("src"), &mut files);
    sources(&here.join("../mayfly-control/src"), &mut files);

    // when
    let (mut made, mut unread) = (BTreeMap::new(), Vec::new());
    for (codes, others) in files.iter().map(|f| codes_of(f)) {
        for code in codes {
            let known = CODES.iter().find(|(known, _)| *known == code);
            let passes =
                known.map(|(known, _)| SaveError::Storage(StorageError::new(known)).may_pass());
            made.insert(code, passes);
        }
        unread.extend(others);
    }

    // then: exactly the table
    let table: BTreeMap<String, Option<bool>> = CODES
        .iter()
        .map(|(code, passes)| ((*code).to_owned(), Some(*passes)))
        .collect();
    assert_eq!(made, table);
    assert_eq!(unread, Vec::<String>::new());
}

#[test]
fn should_let_a_lost_reply_pass_when_the_code_is_any() {
    // given
    let codes = CODES.map(|(code, _)| StorageError::new(code));

    // when
    let passes = codes.map(|code| SaveError::OutcomeUnknown(code).may_pass());

    // then: the next try is answered by the receipt, or decided afresh
    assert_eq!(passes, [true; 38]);
}
