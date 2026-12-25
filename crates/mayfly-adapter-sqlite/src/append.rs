//! One append, as one `BEGIN IMMEDIATE` transaction (`doc/event-store.md` §4.2).
//!
//! **Lock order, then reporting order.** The statements run in the lock order of ES-I16:
//! stream heads (appended and read streams, by `StreamId`), the receipt row, the inbox key, the
//! event identities (ascending id), then the writes in the same order and the journal,
//! manifest and projection rows, and last the dispatch marks of every registered consumer
//! (ES-05, ES-I1: in the unit's transaction, so no unit commits unmarked; contract case DC-03). SQLite's write lock is the whole file, taken by `BEGIN
//! IMMEDIATE`, so the order is trivially kept here; it is written down so the statement
//! sequence matches PostgreSQL's (ES-09), where it is what prevents a wait cycle. The reads
//! decide the refusal in the port's **reporting order** (receipt, inbox, event ids, expected
//! revisions, stream epochs), which is not the lock order: a duplicate id is reported ahead of
//! a stale revision even though the heads were read first (JC-09, JC-25). A receipt that would
//! answer is first checked against the epochs of the streams its answer is for, read in the
//! same transaction, so an older build is refused rather than answered from a newer build's
//! outcome (JC-33).
//!
//! **No correctness from the single writer** (§4.3 rule 2). Every refusal also stands in the
//! data: a head moves only by a compare-and-set on its revision and epoch (0 rows:
//! `WrongExpectedRevision`), a new head, a receipt, an inbox entry and an identity are inserted
//! under their primary keys (a violation, classified by the constraint the statement guards, is
//! the same refusal), and a stale refusal receipt is replaced only where the stored row is still
//! the one judged (JC-29b). So two writers on one file, two writer threads or two processes, are
//! refused by the store, not by a thread having seen both writes (the contract's two-connection
//! and two-handle modes). Pinned by `should_refuse_by_the_head_compare_and_set_when_the_reads_missed_a_writer`,
//! `should_refuse_by_the_identity_key_when_the_reads_missed_a_stored_id` and
//! `should_refuse_by_the_receipt_compare_and_set_when_the_stale_refusal_was_replaced`, which skip
//! the reads and leave the refusal to the data.
//!
//! **Outcomes (ES-I18).** Any failure before `COMMIT` rolls back and is definite. An error from
//! `COMMIT`, or anything a barrier does after it, is `OutcomeUnknown` (pinned by
//! `should_map_each_barrier_action_to_its_outcome_when_a_hook_strikes`).

use std::collections::{BTreeMap, BTreeSet};

use mayfly_control::journal::{
    AppendError, Appended, AppendedStream, CommandReceipt, Decision, ExpectedRevision,
    ReceiptOutcome, StorageError, StreamHead, StreamId, StreamRevision, UnitOfWork,
};
use mayfly_domain::EventId;
use rusqlite::{Connection, params};

use crate::classify::{Constraint, Failure, classify};
use crate::hooks::{HookAction, StoreHooks};
use crate::rows::{self, ACTIVE_GENERATION, StoredReceipt, sql_millis, sql_revision};

/// Why an append stopped before an ordinary commit.
#[derive(Debug)]
pub(crate) enum Stop {
    /// Refused or failed before the commit: roll back, report this (definite).
    Refused(AppendError),
    /// The outcome is unknown: report `OutcomeUnknown` with this code (an open transaction is
    /// rolled back first; a committed one has none left).
    Unknown(&'static str),
    /// A barrier crashed the process: drop the connection without another statement.
    Crash,
}

/// Commits `unit` on `conn`, consulting `hooks` at each barrier. On [`Stop::Crash`] the caller
/// drops the connection.
pub(crate) fn append<H: StoreHooks>(
    conn: &Connection,
    hooks: &H,
    unit: &UnitOfWork,
) -> Result<Appended, Stop> {
    if let Err(malformed) = unit.check_shape() {
        return Err(Stop::Refused(AppendError::Malformed(malformed)));
    }
    if let Some(stream) = unit.epoch_above_build() {
        return Err(Stop::Refused(AppendError::EpochAboveBuild {
            stream: stream.clone(),
        }));
    }
    let mut tx = Tx {
        conn,
        hooks,
        statements: 0,
    };
    // A barrier may stop the append right after `BEGIN`: that stop rolls back like any other.
    let outcome = tx
        .begin()
        .and_then(|()| tx.judge(unit))
        .and_then(|judged| tx.apply(unit, judged));
    match outcome {
        Ok(appended) => {
            tx.commit()?;
            Ok(appended)
        }
        Err(stop) => {
            if !matches!(stop, Stop::Crash) {
                tx.rollback();
            }
            Err(stop)
        }
    }
}

fn refused(failure: Failure) -> Stop {
    Stop::Refused(match failure {
        Failure::Busy => AppendError::Busy,
        Failure::Unique => AppendError::Storage(StorageError::new("constraint_failed")),
        Failure::Storage(e) => AppendError::Storage(e),
    })
}

/// What the reads found that the writes need.
struct Judged {
    heads: BTreeMap<StreamId, Option<StreamHead>>,
    /// The stored outcome text of a stale refusal receipt the unit replaces.
    stale_receipt: Option<String>,
}

struct Tx<'c, H> {
    conn: &'c Connection,
    hooks: &'c H,
    statements: u32,
}

impl<H: StoreHooks> Tx<'_, H> {
    fn barrier(action: HookAction, committed: bool) -> Result<(), Stop> {
        match (action, committed) {
            (HookAction::Proceed, _) => Ok(()),
            (HookAction::Crash, _) => Err(Stop::Crash),
            (_, true) => Err(Stop::Unknown("reply_lost")),
            (HookAction::Fail, false) => Err(Stop::Refused(AppendError::Storage(
                StorageError::new("injected_failure"),
            ))),
            (HookAction::Busy, false) => Err(Stop::Refused(AppendError::Busy)),
            (HookAction::LoseReply, false) => Err(Stop::Unknown("reply_lost")),
        }
    }

    /// Counts a statement that ran (whatever it returned) and passes its barrier.
    fn ran(&mut self, committed: bool) -> Result<(), Stop> {
        self.statements += 1;
        Self::barrier(self.hooks.after_statement(self.statements), committed)
    }

    fn begin(&mut self) -> Result<(), Stop> {
        self.conn
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| refused(classify(&e)))?;
        Self::barrier(self.hooks.after_statement(0), false)
    }

    fn rollback(&self) {
        if !self.conn.is_autocommit() {
            // A failed rollback leaves the transaction open; the next BEGIN then fails as
            // `engine_error` rather than writing inside it.
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }

    fn commit(&mut self) -> Result<(), Stop> {
        Self::barrier(self.hooks.before_commit(), false).inspect_err(|stop| {
            if !matches!(stop, Stop::Crash) {
                self.rollback();
            }
        })?;
        if self.conn.execute_batch("COMMIT").is_err() {
            self.rollback();
            return Err(Stop::Unknown("commit_failed"));
        }
        self.ran(true)?;
        Self::barrier(self.hooks.after_commit(), true)
    }

    /// Runs one read statement.
    fn read<T>(&mut self, f: impl FnOnce(&Connection) -> Result<T, Failure>) -> Result<T, Stop> {
        let result = f(self.conn);
        self.ran(false)?;
        result.map_err(refused)
    }

    /// Runs one write statement guarded by `guard`: `Ok(None)` when that constraint refused it.
    fn write_guarded(
        &mut self,
        guard: Constraint,
        sql: &str,
        values: impl rusqlite::Params,
    ) -> Result<Option<usize>, Stop> {
        let result = self
            .conn
            .prepare_cached(sql)
            .and_then(|mut s| s.execute(values));
        self.ran(false)?;
        match result {
            Ok(rows) => Ok(Some(rows)),
            Err(e) => match classify(&e) {
                Failure::Unique if guard != Constraint::JournalEvent => Ok(None),
                Failure::Unique => Err(Stop::Refused(AppendError::Storage(StorageError::new(
                    "revision_taken",
                )))),
                other => Err(refused(other)),
            },
        }
    }

    /// Runs one write statement no unique constraint can refuse.
    fn exec(&mut self, sql: &str, values: impl rusqlite::Params) -> Result<usize, Stop> {
        let result = self
            .conn
            .prepare_cached(sql)
            .and_then(|mut s| s.execute(values));
        self.ran(false)?;
        result.map_err(|e| refused(classify(&e)))
    }

    /// The reads, in lock order; the refusal, in reporting order.
    fn judge(&mut self, unit: &UnitOfWork) -> Result<Judged, Stop> {
        let mut named: Vec<&StreamId> = unit
            .appends
            .iter()
            .map(|a| &a.stream)
            .chain(unit.reads.iter().map(|r| &r.stream))
            .collect();
        named.sort();
        let mut heads = BTreeMap::new();
        for stream in named {
            let head = self.read(|c| rows::head(c, stream))?;
            heads.insert(stream.clone(), head);
        }
        let mut stale_receipt = None;
        if let Some(new) = &unit.receipt {
            let stored = self.read(|c| rows::receipt(c, new.command_id))?;
            if let Some(stored) = stored {
                stale_receipt = Some(self.judge_receipt(unit, stored, &heads)?);
            }
        }
        if let Some(key) = &unit.inbox
            && self.read(|c| rows::inbox_contains(c, key))?
        {
            return Err(Stop::Refused(AppendError::DuplicateMessage(key.clone())));
        }
        let ids: BTreeSet<EventId> = unit.event_ids().collect();
        for id in ids {
            if self.read(|c| rows::lookup_event(c, id))?.is_some() {
                return Err(Stop::Refused(AppendError::DuplicateEventId(id)));
            }
        }
        let mut conditions: Vec<(&StreamId, ExpectedRevision)> = unit
            .appends
            .iter()
            .map(|a| (&a.stream, a.expected))
            .chain(unit.reads.iter().map(|r| (&r.stream, r.expected)))
            .collect();
        conditions.sort_by_key(|(stream, _)| *stream);
        for (stream, expected) in conditions {
            let actual = heads.get(stream).cloned().flatten().map(|h| h.revision);
            if !expected.matches(actual) {
                return Err(Stop::Refused(AppendError::WrongExpectedRevision {
                    stream: stream.clone(),
                    expected,
                    actual,
                }));
            }
        }
        for (stream, head) in &heads {
            if let Some(head) = head
                && unit.appends.iter().any(|a| &a.stream == stream)
                && head.epoch > unit.supported_epochs.of(&head.aggregate)
            {
                return Err(Stop::Refused(AppendError::StreamEpochUnsupported {
                    stream: stream.clone(),
                    epoch: head.epoch,
                }));
            }
        }
        Ok(Judged {
            heads,
            stale_receipt,
        })
    }

    /// Judges a stored receipt for the unit's command: the refusal it answers with, or the
    /// stored text of a refusal receipt gone stale, which the unit may replace (E3).
    fn judge_receipt(
        &mut self,
        unit: &UnitOfWork,
        stored: StoredReceipt,
        heads: &BTreeMap<StreamId, Option<StreamHead>>,
    ) -> Result<String, Stop> {
        let answers = |receipt: CommandReceipt| {
            Stop::Refused(AppendError::CommandReplayed(Box::new(receipt)))
        };
        let new_intent = unit.receipt.as_ref().map(|r| r.intent);
        if Some(stored.receipt.intent) != new_intent {
            return Err(Stop::Refused(AppendError::CommandIdReused {
                command_id: stored.receipt.command_id,
            }));
        }
        if let ReceiptOutcome::Refused { bound, .. } = &stored.receipt.outcome {
            for read in bound {
                let at = self.head_of(&read.stream, heads)?.map(|h| h.revision);
                if !read.expected.matches(at) {
                    return Ok(stored.outcome_text);
                }
            }
        }
        // The receipt answers: only while every stream the answer is for is within this
        // build's epoch, read in this transaction (JC-33, `doc/event-store.md` §3.3).
        for stream in stored.receipt.replay_streams(unit.named_streams()) {
            if let Some(head) = self.head_of(&stream, heads)?
                && head.epoch > unit.supported_epochs.of(&head.aggregate)
            {
                return Err(Stop::Refused(AppendError::StreamEpochUnsupported {
                    stream,
                    epoch: head.epoch,
                }));
            }
        }
        Err(answers(stored.receipt))
    }

    /// The head of `stream`: the one already read for the unit, else read now.
    fn head_of(
        &mut self,
        stream: &StreamId,
        heads: &BTreeMap<StreamId, Option<StreamHead>>,
    ) -> Result<Option<StreamHead>, Stop> {
        match heads.get(stream) {
            Some(head) => Ok(head.clone()),
            None => self.read(|c| rows::head(c, stream)),
        }
    }

    /// The writes, in lock order.
    fn apply(&mut self, unit: &UnitOfWork, judged: Judged) -> Result<Appended, Stop> {
        let appended = planned(unit)?;
        let mut appends: Vec<_> = unit.appends.iter().zip(&appended.streams).collect();
        appends.sort_by(|(a, _), (b, _)| a.stream.cmp(&b.stream));
        for (append, placed) in &appends {
            let old = judged.heads.get(&append.stream).cloned().flatten();
            let epoch = append
                .events
                .iter()
                .map(|e| e.required_epoch)
                .fold(old.as_ref().map_or(0, |h| h.epoch), u32::max);
            let last = sql_revision(placed.last).map_err(refused)?;
            let moved = match (&old, append.expected) {
                (Some(old), ExpectedRevision::Exactly(expected)) => {
                    self.exec(
                        "UPDATE stream_head SET revision = ?2, required_epoch = ?3 \
                     WHERE stream_id = ?1 AND revision = ?4 AND required_epoch = ?5",
                        params![
                            append.stream.as_str(),
                            last,
                            i64::from(epoch),
                            sql_revision(expected).map_err(refused)?,
                            i64::from(old.epoch)
                        ],
                    )? == 1
                }
                _ => self
                    .write_guarded(
                        Constraint::StreamHead,
                        "INSERT INTO stream_head (stream_id, aggregate, revision, required_epoch) \
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            append.stream.as_str(),
                            append.aggregate.as_str(),
                            last,
                            i64::from(epoch)
                        ],
                    )?
                    .is_some(),
            };
            if !moved {
                let actual = self
                    .read(|c| rows::head(c, &append.stream))?
                    .map(|h| h.revision);
                return Err(Stop::Refused(AppendError::WrongExpectedRevision {
                    stream: append.stream.clone(),
                    expected: append.expected,
                    actual,
                }));
            }
        }
        if let Some(new) = &unit.receipt {
            let outcome = match &new.decision {
                Decision::Accepted => ReceiptOutcome::Accepted(appended.clone()),
                Decision::Refused { rejection } => {
                    let mut bound = unit.reads.clone();
                    bound.sort_by(|a, b| a.stream.cmp(&b.stream));
                    if bound.is_empty() {
                        return Err(Stop::Refused(AppendError::Storage(StorageError::new(
                            "refusal_unbound",
                        ))));
                    }
                    ReceiptOutcome::Refused {
                        bound,
                        rejection: rejection.clone(),
                    }
                }
            };
            let text = rows::encode_outcome(&outcome);
            let id = new.command_id.to_string();
            let intent = rows::intent_text(&new.intent);
            let stored = match &judged.stale_receipt {
                Some(stale) => {
                    self.exec(
                        "UPDATE command_receipt SET command_type = ?2, outcome = ?3 \
                         WHERE command_id = ?1 AND intent = ?4 AND outcome = ?5",
                        params![id, new.command_type.as_str(), text, intent, stale],
                    )? == 1
                }
                None => self
                    .write_guarded(
                        Constraint::CommandReceipt,
                        "INSERT INTO command_receipt (command_id, command_type, intent, outcome) \
                         VALUES (?1, ?2, ?3, ?4)",
                        params![id, new.command_type.as_str(), intent, text],
                    )?
                    .is_some(),
            };
            if !stored {
                return Err(self.receipt_moved(unit)?);
            }
        }
        if let Some(key) = &unit.inbox {
            let at = sql_millis(unit.recorded_at).map_err(refused)?;
            if self
                .write_guarded(
                    Constraint::Inbox,
                    "INSERT INTO inbox (source, message_id, recorded_at) VALUES (?1, ?2, ?3)",
                    params![key.source.as_str(), key.message_id.as_str(), at],
                )?
                .is_none()
            {
                return Err(Stop::Refused(AppendError::DuplicateMessage(key.clone())));
            }
        }
        let mut placed: Vec<(EventId, &StreamId, StreamRevision)> = appended
            .streams
            .iter()
            .flat_map(|s| {
                s.event_ids
                    .iter()
                    .zip(0..)
                    .map(move |(id, i)| (*id, &s.stream, StreamRevision::new(s.first.get() + i)))
            })
            .collect();
        placed.sort_by_key(|(id, _, _)| *id);
        for (id, stream, revision) in &placed {
            if self
                .write_guarded(
                    Constraint::JournalIdentity,
                    "INSERT INTO journal_identity (event_id, stream_id, revision) VALUES (?1, ?2, ?3)",
                    params![id.to_string(), stream.as_str(), sql_revision(*revision).map_err(refused)?],
                )?
                .is_none()
            {
                return Err(Stop::Refused(AppendError::DuplicateEventId(*id)));
            }
        }
        let at = sql_millis(unit.recorded_at).map_err(refused)?;
        for (append, placed) in &appends {
            for (event, i) in append.events.iter().zip(0..) {
                let revision =
                    sql_revision(StreamRevision::new(placed.first.get() + i)).map_err(refused)?;
                self.write_guarded(
                    Constraint::JournalEvent,
                    "INSERT INTO journal_event (stream_id, revision, event_id, event_type, \
                     schema_version, payload, recorded_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        append.stream.as_str(),
                        revision,
                        event.event_id.to_string(),
                        event.kind.event_type,
                        i64::from(event.kind.schema_version),
                        event.payload.as_str(),
                        at
                    ],
                )?;
            }
        }
        let kinds: BTreeSet<_> = unit
            .appends
            .iter()
            .flat_map(|a| a.events.iter().map(|e| &e.kind))
            .collect();
        for kind in kinds {
            self.exec(
                "INSERT INTO event_kind_manifest (event_type, schema_version, first_recorded_at) \
                 VALUES (?1, ?2, ?3) ON CONFLICT (event_type, schema_version) DO NOTHING",
                params![kind.event_type, i64::from(kind.schema_version), at],
            )?;
        }
        // Projection rows (stream-local, §4.2's eighth lock), in each spec's active generation
        // read in this transaction, with the stream's new head as the revision applied. A
        // unit's rows are the stream's whole set (ES-04F): the stream's stored rows go first,
        // so rows a missed write left behind are replaced, never patched.
        for write in &unit.projections {
            let Some((_, placed)) = appends.iter().find(|(a, _)| a.stream == write.stream) else {
                continue;
            };
            let applied = sql_revision(placed.last).map_err(refused)?;
            self.exec(
                &format!(
                    "DELETE FROM projection_row WHERE spec = ?1 \
                     AND generation = {ACTIVE_GENERATION} AND stream_id = ?2"
                ),
                params![write.projection.as_str(), write.stream.as_str()],
            )?;
            for row in &write.rows {
                self.exec(
                    &format!(
                        "INSERT INTO projection_row (spec, generation, key, stream_id, payload) \
                         VALUES (?1, {ACTIVE_GENERATION}, ?2, ?3, ?4)"
                    ),
                    params![
                        write.projection.as_str(),
                        row.key,
                        write.stream.as_str(),
                        row.row.as_str()
                    ],
                )?;
            }
            self.exec(
                &format!(
                    "INSERT INTO projection_stream (spec, generation, stream_id, applied) \
                     VALUES (?1, {ACTIVE_GENERATION}, ?2, ?3) \
                     ON CONFLICT (spec, generation, stream_id) DO UPDATE SET applied = excluded.applied"
                ),
                params![write.projection.as_str(), write.stream.as_str(), applied],
            )?;
        }
        // Dispatch marks, last in the lock order (§4.2): every consumer registered as this
        // transaction reads it is marked at each appended stream's new head; a mark only
        // rises. One statement per stream, and no row when nothing is registered (DC-01).
        for (append, placed) in &appends {
            self.exec(
                "INSERT INTO stream_dispatch (consumer, stream_id, marked, retry_at) \
                 SELECT consumer, ?1, ?2, NULL FROM delivery_consumer WHERE true \
                 ON CONFLICT (consumer, stream_id) DO UPDATE SET marked = excluded.marked \
                 WHERE excluded.marked > stream_dispatch.marked",
                params![
                    append.stream.as_str(),
                    sql_revision(placed.last).map_err(refused)?
                ],
            )?;
        }
        Ok(appended)
    }

    /// The receipt row changed between the read and the write (a racing writer of the same
    /// command on another engine): judged again, it answers as it now stands.
    fn receipt_moved(&mut self, unit: &UnitOfWork) -> Result<Stop, Stop> {
        let Some(new) = &unit.receipt else {
            return Ok(Stop::Refused(AppendError::Storage(StorageError::new(
                "receipt_conflict",
            ))));
        };
        let stored = self.read(|c| rows::receipt(c, new.command_id))?;
        Ok(match stored {
            Some(stored) => match self.judge_receipt(unit, stored, &BTreeMap::new()) {
                Err(stop) => stop,
                Ok(_) => Stop::Refused(AppendError::Storage(StorageError::new("receipt_conflict"))),
            },
            None => Stop::Refused(AppendError::Storage(StorageError::new("receipt_conflict"))),
        })
    }
}

/// Where each append's events go: from the revision after the expected one, consecutively.
fn planned(unit: &UnitOfWork) -> Result<Appended, Stop> {
    let exhausted = || {
        Stop::Refused(AppendError::Storage(StorageError::new(
            "revision_exhausted",
        )))
    };
    let mut appended = Appended::default();
    for append in &unit.appends {
        let first = append.expected.next_revision().ok_or_else(exhausted)?;
        let count = u64::try_from(append.events.len()).map_err(|_| exhausted())?;
        let last = first
            .get()
            .checked_add(count.saturating_sub(1))
            .map(StreamRevision::new)
            .filter(|r| r.is_storable())
            .ok_or_else(exhausted)?;
        appended.streams.push(AppendedStream {
            stream: append.stream.clone(),
            first,
            last,
            event_ids: append.events.iter().map(|e| e.event_id).collect(),
        });
    }
    Ok(appended)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use mayfly_control::journal::{
        AggregateName, CommandType, Decision, IntentDigest, NewEvent, NewReceipt, Payload,
        StoredKind, SupportedEpochs,
    };
    use mayfly_domain::{CommandId, Millis};

    use super::*;
    use crate::hooks::NoHooks;
    use crate::journal::{SqliteOptions, connect};
    use crate::schema::{MIGRATIONS, migrate};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Barrier {
        Statement(u32),
        BeforeCommit,
        AfterCommit,
    }

    /// Hooks that strike once, at one barrier.
    struct Strike {
        at: Barrier,
        action: HookAction,
        done: AtomicBool,
    }

    impl Strike {
        fn new(at: Barrier, action: HookAction) -> Self {
            Self {
                at,
                action,
                done: AtomicBool::new(false),
            }
        }

        fn fire(&self, here: Barrier) -> HookAction {
            if here == self.at && !self.done.swap(true, Ordering::SeqCst) {
                self.action
            } else {
                HookAction::Proceed
            }
        }
    }

    impl StoreHooks for Strike {
        fn after_statement(&self, statement: u32) -> HookAction {
            self.fire(Barrier::Statement(statement))
        }

        fn before_commit(&self) -> HookAction {
            self.fire(Barrier::BeforeCommit)
        }

        fn after_commit(&self) -> HookAction {
            self.fire(Barrier::AfterCommit)
        }
    }

    fn store() -> Connection {
        let conn = Connection::open_in_memory().unwrap_or_else(|e| panic!("{e}"));
        conn.execute_batch("PRAGMA foreign_keys = ON")
            .unwrap_or_else(|e| panic!("{e}"));
        migrate(&conn, MIGRATIONS, None, Millis::new(1)).unwrap_or_else(|e| panic!("{e}"));
        conn
    }

    fn stream(name: &str) -> StreamId {
        StreamId::new(name).unwrap_or_else(|e| panic!("{e}"))
    }

    fn attempt() -> AggregateName {
        AggregateName::new("attempt").unwrap_or_else(|e| panic!("{e}"))
    }

    fn unit() -> UnitOfWork {
        UnitOfWork::new(Millis::new(5), SupportedEpochs::new().with(attempt(), 1))
    }

    fn appending(s: &StreamId, expected: ExpectedRevision, id: u128) -> UnitOfWork {
        unit().with_append(
            s.clone(),
            attempt(),
            expected,
            vec![NewEvent {
                event_id: EventId::from_u128(id),
                kind: StoredKind {
                    event_type: "vm_cloned".to_owned(),
                    schema_version: 1,
                },
                required_epoch: 1,
                payload: Payload::new("{}"),
            }],
        )
    }

    fn receipt(decision: Decision) -> NewReceipt {
        NewReceipt {
            command_id: CommandId::from_u128(7),
            command_type: CommandType::new("start_attempt").unwrap_or_else(|e| panic!("{e}")),
            intent: IntentDigest::new([1; 32]),
            decision,
        }
    }

    fn outcome(result: Result<Appended, Stop>) -> String {
        match result {
            Ok(_) => "committed".to_owned(),
            Err(Stop::Refused(e)) => format!("refused {e:?}"),
            Err(Stop::Unknown(code)) => format!("unknown {code}"),
            Err(Stop::Crash) => "crash".to_owned(),
        }
    }

    #[test]
    fn should_map_each_barrier_action_to_its_outcome_when_a_hook_strikes() {
        // given
        let strikes = [
            (Barrier::Statement(0), HookAction::Fail),
            (Barrier::Statement(2), HookAction::Busy),
            (Barrier::Statement(3), HookAction::LoseReply),
            (Barrier::BeforeCommit, HookAction::Fail),
            (Barrier::BeforeCommit, HookAction::Busy),
            (Barrier::BeforeCommit, HookAction::LoseReply),
            (Barrier::AfterCommit, HookAction::Fail),
            (Barrier::AfterCommit, HookAction::Busy),
            (Barrier::AfterCommit, HookAction::LoseReply),
            (Barrier::AfterCommit, HookAction::Crash),
        ];

        // when
        let seen: Vec<(String, bool, bool)> = strikes
            .iter()
            .zip(1_u128..)
            .map(|((at, action), n)| {
                let conn = store();
                let s = stream("attempt-1");
                let got = outcome(append(
                    &conn,
                    &Strike::new(*at, *action),
                    &appending(&s, ExpectedRevision::NoStream, n),
                ));
                let present = rows::head(&conn, &s).ok().flatten().is_some();
                (got, present, conn.is_autocommit())
            })
            .collect();

        // then
        let injected = "refused Storage(StorageError { code: \"injected_failure\" })";
        assert_eq!(
            seen,
            [
                (injected.to_owned(), false, true),
                ("refused Busy".to_owned(), false, true),
                ("unknown reply_lost".to_owned(), false, true),
                (injected.to_owned(), false, true),
                ("refused Busy".to_owned(), false, true),
                ("unknown reply_lost".to_owned(), false, true),
                ("unknown reply_lost".to_owned(), true, true),
                ("unknown reply_lost".to_owned(), true, true),
                ("unknown reply_lost".to_owned(), true, true),
                ("crash".to_owned(), true, true),
            ]
        );
    }

    #[test]
    fn should_refuse_by_the_head_compare_and_set_when_the_reads_missed_a_writer() {
        // given
        let conn = store();
        let s = stream("attempt-1");
        append(
            &conn,
            &NoHooks,
            &appending(&s, ExpectedRevision::NoStream, 1),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let unit = appending(&s, ExpectedRevision::NoStream, 2);
        let blind = Judged {
            heads: BTreeMap::from([(s.clone(), None)]),
            stale_receipt: None,
        };
        let mut tx = Tx {
            conn: &conn,
            hooks: &NoHooks,
            statements: 0,
        };

        // when
        tx.begin().unwrap_or_else(|e| panic!("{e:?}"));
        let got = outcome(tx.apply(&unit, blind));
        tx.rollback();

        // then
        let want = AppendError::WrongExpectedRevision {
            stream: s,
            expected: ExpectedRevision::NoStream,
            actual: Some(StreamRevision::FIRST),
        };
        assert_eq!(got, format!("refused {want:?}"));
    }

    #[test]
    fn should_refuse_by_the_identity_key_when_the_reads_missed_a_stored_id() {
        // given
        let conn = store();
        let (s1, s2) = (stream("attempt-1"), stream("attempt-2"));
        append(
            &conn,
            &NoHooks,
            &appending(&s1, ExpectedRevision::NoStream, 1),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let unit = appending(&s2, ExpectedRevision::NoStream, 1);
        let blind = Judged {
            heads: BTreeMap::from([(s2.clone(), None)]),
            stale_receipt: None,
        };
        let mut tx = Tx {
            conn: &conn,
            hooks: &NoHooks,
            statements: 0,
        };

        // when
        tx.begin().unwrap_or_else(|e| panic!("{e:?}"));
        let got = outcome(tx.apply(&unit, blind));
        tx.rollback();

        // then
        assert_eq!(
            got,
            format!(
                "refused {:?}",
                AppendError::DuplicateEventId(EventId::from_u128(1))
            )
        );
        assert_eq!(rows::head(&conn, &s2), Ok(None));
    }

    #[test]
    fn should_refuse_by_the_receipt_compare_and_set_when_the_stale_refusal_was_replaced() {
        // given
        let conn = store();
        let (s1, s2) = (stream("attempt-1"), stream("attempt-2"));
        let refused = Decision::Refused {
            rejection: Payload::new("{\"code\":\"pool_draining\"}"),
        };
        append(
            &conn,
            &NoHooks,
            &unit()
                .with_read(s1.clone(), ExpectedRevision::NoStream)
                .with_receipt(receipt(refused)),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        append(
            &conn,
            &NoHooks,
            &appending(&s1, ExpectedRevision::NoStream, 1),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let stale = rows::receipt(&conn, CommandId::from_u128(7))
            .ok()
            .flatten()
            .map(|r| r.outcome_text);
        append(
            &conn,
            &NoHooks,
            &appending(&s2, ExpectedRevision::NoStream, 2)
                .with_receipt(receipt(Decision::Accepted)),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let s3 = stream("attempt-3");
        let late =
            appending(&s3, ExpectedRevision::NoStream, 3).with_receipt(receipt(Decision::Accepted));
        let blind = Judged {
            heads: BTreeMap::from([(s3.clone(), None)]),
            stale_receipt: stale,
        };
        let mut tx = Tx {
            conn: &conn,
            hooks: &NoHooks,
            statements: 0,
        };

        // when
        tx.begin().unwrap_or_else(|e| panic!("{e:?}"));
        let got = tx.apply(&late, blind);
        tx.rollback();

        // then
        assert!(
            matches!(&got, Err(Stop::Refused(AppendError::CommandReplayed(r)))
                if matches!(&r.outcome, ReceiptOutcome::Accepted(a) if a.streams[0].stream == s2)),
            "{got:?}"
        );
        assert_eq!(rows::head(&conn, &s3), Ok(None));
    }

    #[test]
    fn should_refuse_as_exhausted_when_a_stream_is_at_the_last_storable_revision() {
        // given
        let conn = store();
        conn.execute_batch(
            "INSERT INTO stream_head (stream_id, aggregate, revision, required_epoch) \
             VALUES ('attempt-1', 'attempt', 9223372036854775807, 1)",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let s = stream("attempt-1");

        // when
        let got = outcome(append(
            &conn,
            &NoHooks,
            &appending(&s, ExpectedRevision::Exactly(StreamRevision::MAX), 1),
        ));

        // then
        assert_eq!(
            got,
            "refused Storage(StorageError { code: \"revision_exhausted\" })"
        );
        assert!(conn.is_autocommit());
    }

    /// Asks for full flushes, or not, and gives what both settings then read as.
    fn full_flushes(conn: &Connection, wanted: bool) -> (bool, bool) {
        let to = i32::from(wanted);
        conn.execute_batch(&format!(
            "PRAGMA fullfsync = {to}; PRAGMA checkpoint_fullfsync = {to};"
        ))
        .unwrap_or_else(|e| panic!("{e}"));
        let read = |pragma: &str| {
            conn.query_row(pragma, [], |r| r.get(0))
                .unwrap_or_else(|e| panic!("{e}"))
        };
        (
            read("PRAGMA fullfsync"),
            read("PRAGMA checkpoint_fullfsync"),
        )
    }

    /// The median and the 99th percentile, in microseconds.
    fn cost(mut took: Vec<Duration>) -> serde_json::Value {
        took.sort_unstable();
        let at = |percent: usize| {
            let rank = (took.len() * percent).div_ceil(100).saturating_sub(1);
            took.get(rank).map(Duration::as_micros)
        };
        serde_json::json!({"median_us": at(50), "p99_us": at(99)})
    }

    #[test]
    fn should_give_the_middle_and_the_ninety_ninth_when_a_cost_is_summed_up() {
        // given
        let took = |count| (1..=count).rev().map(Duration::from_micros).collect();

        // when
        let costs = [200, 3, 1].map(|count| cost(took(count)));

        // then
        let expected = [(100, 198), (2, 3), (1, 1)]
            .map(|(median, p99)| serde_json::json!({"median_us": median, "p99_us": p99}));
        assert_eq!(costs, expected);
    }

    /// It asserts no time. With `MAYFLY_HW01_JOURNAL_DIR` set, as `cargo xtask hw01 host` sets it, it
    /// makes enough commits in that folder to say what one costs, and prints that.
    #[test]
    fn should_append_and_commit_when_full_flushes_are_on_and_off() {
        // given: the connection the daemon would have, on a file
        let asked = std::env::var_os("MAYFLY_HW01_JOURNAL_DIR").map(PathBuf::from);
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let folder = asked.as_deref().unwrap_or_else(|| dir.path());
        let conn = connect(
            &folder.join("journal.sqlite"),
            &SqliteOptions::new(Millis::new(1)),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        migrate(&conn, MIGRATIONS, None, Millis::new(1)).unwrap_or_else(|e| panic!("{e}"));
        let (rounds, commits) = if asked.is_some() { (5, 100) } else { (1, 2) };

        // when: by turns, so that a drive that slows down slows both
        let (mut on, mut off) = (Vec::new(), Vec::new());
        let mut id = 0;
        for _ in 0..rounds {
            for (wanted, took) in [(true, &mut on), (false, &mut off)] {
                assert_eq!(full_flushes(&conn, wanted), (wanted, wanted));
                for _ in 0..commits {
                    id += 1;
                    let s = stream(&format!("attempt-{id}"));
                    let unit = appending(&s, ExpectedRevision::NoStream, id);
                    let began = Instant::now();
                    let got = append(&conn, &NoHooks, &unit);
                    took.push(began.elapsed());
                    got.unwrap_or_else(|e| panic!("{e:?}"));
                }
            }
        }

        let counts = (on.len(), off.len());
        let measured = serde_json::json!({
            "build": if cfg!(debug_assertions) { "debug" } else { "release" },
            "commits_each": on.len(),
            "full_flushes_on": cost(on),
            "full_flushes_off": cost(off),
        });

        // then
        assert_eq!(counts, (rounds * commits, rounds * commits));
        for setting in ["full_flushes_on", "full_flushes_off"] {
            let [median, p99] = ["median_us", "p99_us"].map(|key| measured[setting][key].as_u64());
            assert!(median.is_some() && median <= p99, "{measured}");
        }
        if asked.is_some() {
            println!("hw01-case journal-commit-cost pass {measured}");
        }
    }
}
