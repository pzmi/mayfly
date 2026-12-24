//! The runner's log, for the host to redact and keep (ADR 0082).

use std::fs::File;
use std::io::{self, ErrorKind, Read as _, Seek as _, SeekFrom};

use crate::guest::Guest;
use crate::state::LOG;

/// The most bytes of the log that are exported. The host drops an export over its own limit
/// whole, which is higher, so size alone never loses the end of a log, where the failure is.
pub const LIMIT: u64 = 4 * 1024 * 1024;

/// The log's last [`LIMIT`] bytes: whole, or from the start of a line behind one that says it was
/// cut. Nothing when there is no log. Pinned by
/// `tests/contract/questions.rs::should_export_the_end_from_a_line_start_when_the_log_is_long`.
///
/// # Errors
/// Any I/O error but the log's absence.
pub fn export(guest: &Guest) -> io::Result<Vec<u8>> {
    let mut log = match File::open(guest.state().join(LOG)) {
        Ok(log) => log,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let length = log.metadata()?.len();
    let cut = length.saturating_sub(LIMIT);
    let mut end = Vec::new();
    if cut == 0 {
        log.take(LIMIT).read_to_end(&mut end)?;
        return Ok(end);
    }
    // from the byte before, so a cut right at a line's start keeps that line
    log.seek(SeekFrom::Start(cut - 1))?;
    log.take(LIMIT + 1).read_to_end(&mut end)?;
    let start = end.iter().position(|b| *b == b'\n').map_or(1, |n| n + 1);
    let mut out = format!(
        "launcher: the log is {length} bytes; this is its end, at most {LIMIT} bytes of it\n"
    )
    .into_bytes();
    out.extend_from_slice(&end[start..]);
    Ok(out)
}
