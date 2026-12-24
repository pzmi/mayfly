//! `SqliteJournal`: the `Journal` port over one SQLite file (`doc/event-store.md` §4).

use std::fmt;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use mayfly_control::journal::{
    AppendError, Appended, CommandReceipt, EventLocation, InboxKey, Journal, MAX_PAGE, Payload,
    ProjectionName, RecordedEvent, StorageError, StoredKind, StreamHead, StreamId, StreamRevision,
    UnitOfWork,
};
use mayfly_domain::{CommandId, EventId, Millis};
use rusqlite::Connection;
use rusqlite::config::DbConfig;

use crate::append::{self, Stop};
use crate::classify::{Failure, read_error};
use crate::hooks::{NoHooks, StoreHooks};
use crate::rows;
use crate::schema::{self, MIGRATIONS};
use crate::writer::{NotQueued, Worker};

/// What the adapter requires of the engine's durability settings at open (ES-I19, JC-26).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Durability {
    /// Production: `journal_mode` reads back `wal`, `synchronous` reads back `2` (`FULL`), and
    /// `fullfsync` and `checkpoint_fullfsync` read back `1` on every connection, or the store
    /// refuses to open.
    #[default]
    Full,
    /// The test profile: the same settings are asked for, and a store where they did not take
    /// (an in-memory store, a file system without shared memory) still opens. Never used by
    /// the daemon.
    Relaxed,
}

/// How a journal is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SqliteOptions {
    /// What is required of the durability settings.
    pub durability: Durability,
    /// Writer connections, each on its own thread. One in production; the contract's
    /// two-connection mode opens two, which proves no refusal depends on there being one
    /// (`doc/event-store.md` §4.3 rule 2).
    pub writers: NonZeroUsize,
    /// How long a writer waits for the file's write lock before the append is `Busy`.
    pub busy_timeout: Duration,
    /// When the store is opened, from the control plane's `Clock` (ADR 0020): what a
    /// migration records as `applied_at`. The journal reads no clock.
    pub opened_at: Millis,
}

impl SqliteOptions {
    /// Production options: full durability, one writer, a 5 s lock wait.
    #[must_use]
    pub const fn new(opened_at: Millis) -> Self {
        Self {
            durability: Durability::Full,
            writers: NonZeroUsize::MIN,
            busy_timeout: Duration::from_secs(5),
            opened_at,
        }
    }
}

/// Why a journal did not open.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpenError {
    /// The engine failed to open or configure the file.
    Engine(StorageError),
    /// A durability setting did not read back as required (ES-I19): the store would not survive
    /// a crash as the port promises.
    Durability {
        /// The setting.
        setting: &'static str,
        /// What it read back as.
        found: String,
    },
    /// The store was migrated by a newer build whose schema this build cannot run against
    /// (`doc/event-store.md` §6.3 rule 3).
    SchemaAboveBuild {
        /// The store's schema version.
        store: u32,
        /// The lowest version a build must know to run against it.
        compat_floor: u32,
        /// The newest version this build knows.
        build: u32,
    },
    /// A migration failed and was rolled back.
    Migration {
        /// The migration.
        version: u32,
        /// Why.
        error: StorageError,
    },
    /// The copy taken before a migration failed; the migration did not run.
    Backup {
        /// The migration it was for.
        version: u32,
        /// Why.
        error: StorageError,
    },
    /// The journal could not be read before its first pending migration; nothing was changed.
    BackupUnread {
        /// The migration.
        version: u32,
        /// Why.
        error: StorageError,
    },
    /// There is no room for the first pending migration, or for the copy taken before it; none ran,
    /// and the journal is as it was.
    BackupNoSpace {
        /// The migration it was for.
        version: u32,
        /// Where the copy goes: the journal's folder.
        folder: PathBuf,
        /// The free bytes asked for: a margin, and the journal's size when it is still to be copied.
        needed: u64,
        /// The bytes that were free.
        free: u64,
    },
    /// A connection thread could not be started.
    Thread,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(e) => write!(f, "cannot open the journal: {e}"),
            Self::Durability { setting, found } => write!(
                f,
                "the journal's {setting} is {found}, not what crash durability requires"
            ),
            Self::SchemaAboveBuild {
                store,
                compat_floor,
                build,
            } => write!(
                f,
                "the journal's schema is version {store} and needs a build that knows version \
                 {compat_floor}; this build knows up to {build}"
            ),
            Self::Migration { version, error } => {
                write!(f, "migration {version} failed and was rolled back: {error}")
            }
            Self::Backup { version, error } => write!(
                f,
                "the copy before migration {version} failed, so it did not run: {error}"
            ),
            Self::BackupUnread { version, error } => write!(
                f,
                "the journal could not be read before migration {version}, so nothing was changed: \
                 {error}"
            ),
            Self::BackupNoSpace {
                version,
                folder,
                needed,
                free,
            } => write!(
                f,
                "not enough disk space in {} for migration {version} of the journal and the copy \
                 taken before it, so it did not run and the journal is as it was: {} MiB must be \
                 free there and {} MiB are; make room and start again",
                folder.display(),
                needed.div_ceil(1024 * 1024),
                free / (1024 * 1024)
            ),
            Self::Thread => f.write_str("cannot start a journal connection thread"),
        }
    }
}

impl std::error::Error for OpenError {}

fn open_error(error: &rusqlite::Error) -> OpenError {
    OpenError::Engine(read_error(error))
}

/// What a connection's durability settings read back as.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Settings {
    journal_mode: String,
    synchronous: i64,
    fullfsync: i64,
    checkpoint_fullfsync: i64,
}

/// The durability problem with what a connection read back, if any (pinned by
/// `should_name_the_setting_when_durability_does_not_read_back`).
fn durability_problem(found: &Settings) -> Option<(&'static str, String)> {
    if !found.journal_mode.eq_ignore_ascii_case("wal") {
        return Some(("journal_mode", found.journal_mode.clone()));
    }
    [
        ("synchronous", found.synchronous, 2),
        ("fullfsync", found.fullfsync, 1),
        ("checkpoint_fullfsync", found.checkpoint_fullfsync, 1),
    ]
    .into_iter()
    .find(|(_, value, required)| value != required)
    .map(|(setting, value, _)| (setting, value.to_string()))
}

fn setting(conn: &Connection, pragma: &str) -> Result<i64, OpenError> {
    conn.query_row(pragma, [], |r| r.get(0))
        .map_err(|e| open_error(&e))
}

/// Opens and configures one connection: lock wait, full flushes, WAL, `synchronous = FULL` and
/// foreign keys, each setting read back. The crate's production code opens connections nowhere
/// else, so the writers, the reader, the migrations and the copy taken before one all have them.
///
/// `synchronous = FULL` alone makes SQLite call plain `fsync` on Apple systems, which hands the
/// bytes to the drive but does not make it write its cache out: a power cut or a kernel panic
/// could take the last commits. `fullfsync` makes every sync a `fcntl(F_FULLFSYNC)`;
/// `checkpoint_fullfsync` asks the same of checkpoints on its own, so they stay full if the first
/// is ever given up for speed. They are asked for before WAL, so that the switch to it is synced
/// the same way, and of the reader too: the last connection to close runs the checkpoint, and that
/// may be the reader.
///
/// Elsewhere the bundled SQLite stores and reads back both flags and syncs as before, so they
/// need no `#[cfg]`. A read-back shows what was asked, not what the drive did: on a file system
/// without `F_FULLFSYNC`, SQLite falls back to `fsync` and says nothing. Only a Mac can show
/// the real effect (`doc/hw01.md`).
///
/// Pinned by: `journal::tests::should_ask_for_full_flushes_when_any_connection_is_opened`.
pub(crate) fn connect(path: &Path, options: &SqliteOptions) -> Result<Connection, OpenError> {
    let conn = Connection::open(path).map_err(|e| open_error(&e))?;
    conn.busy_timeout(options.busy_timeout)
        .map_err(|e| open_error(&e))?;
    conn.execute_batch("PRAGMA fullfsync = ON; PRAGMA checkpoint_fullfsync = ON;")
        .map_err(|e| open_error(&e))?;
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
        .map_err(|e| open_error(&e))?;
    conn.execute_batch("PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;")
        .map_err(|e| open_error(&e))?;
    let found = Settings {
        journal_mode,
        synchronous: setting(&conn, "PRAGMA synchronous")?,
        fullfsync: setting(&conn, "PRAGMA fullfsync")?,
        checkpoint_fullfsync: setting(&conn, "PRAGMA checkpoint_fullfsync")?,
    };
    let foreign_keys = setting(&conn, "PRAGMA foreign_keys")?;
    if foreign_keys != 1 {
        return Err(OpenError::Durability {
            setting: "foreign_keys",
            found: foreign_keys.to_string(),
        });
    }
    if let Some((setting, found)) = durability_problem(&found)
        && options.durability == Durability::Full
    {
        return Err(OpenError::Durability { setting, found });
    }
    Ok(conn)
}

/// Closes `conn` cleanly, or (when `hooks` say a crash is being played) leaving the WAL for the
/// next open to recover.
fn close<H: StoreHooks>(hooks: &H, conn: Connection) {
    if !hooks.checkpoint_on_close() {
        // Best effort: an engine that refuses the option checkpoints, which a reopen reads
        // the same.
        let _ = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true);
    }
    drop(conn);
}

struct Inner<H> {
    writers: Vec<Worker>,
    reader: Worker,
    next: AtomicUsize,
    hooks: Arc<H>,
    path: PathBuf,
}

/// The SQLite journal: one file, one or more writer connections, one reader connection, each on
/// its own thread (ADR 0008, amended by ADR 0021). Clones share the connections; a second
/// [`SqliteJournal::open`] of the same file is a second handle, as another process would hold.
///
/// It passes the journal contract in five modes, fresh, reopened, two-connection, two-handle and
/// crash-injected, plus the engine cases JC-26 and JC-27 (`tests/journal_contract.rs`:
/// `should_pass_journal_contract_when_*`). It caches nothing across transactions: no head,
/// receipt or epoch is remembered between calls (`doc/event-store.md` §4.3 rule 3).
pub struct SqliteJournal<H: StoreHooks = NoHooks> {
    inner: Arc<Inner<H>>,
}

impl<H: StoreHooks> Clone for SqliteJournal<H> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<H: StoreHooks> fmt::Debug for SqliteJournal<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteJournal")
            .field("writers", &self.inner.writers.len())
            .finish_non_exhaustive()
    }
}

impl SqliteJournal<NoHooks> {
    /// Opens (creating and migrating if needed) the journal at `path` with production hooks.
    ///
    /// # Errors
    /// [`OpenError`] when the file cannot be opened, its durability settings do not read back
    /// as `options` require, its schema is above this build, or a migration or the copy taken
    /// before one fails.
    pub fn open(path: &Path, options: SqliteOptions) -> Result<Self, OpenError> {
        Self::open_with_hooks(path, options, NoHooks)
    }
}

impl<H: StoreHooks> SqliteJournal<H> {
    /// Opens the journal at `path` with `hooks` at its commit barriers (adapter tests and the
    /// store lab only, `ARCH-store-hooks`).
    ///
    /// # Errors
    /// As [`SqliteJournal::open`].
    pub fn open_with_hooks(
        path: &Path,
        options: SqliteOptions,
        hooks: H,
    ) -> Result<Self, OpenError> {
        let hooks = Arc::new(hooks);
        let first = connect(path, &options)?;
        let backup = Some(path).filter(|p| !p.to_string_lossy().starts_with("file:"));
        schema::migrate(&first, MIGRATIONS, backup, options.opened_at)?;
        let mut writers = Vec::with_capacity(options.writers.get());
        let mut first = Some(first);
        for n in 0..options.writers.get() {
            let conn = match first.take() {
                Some(conn) => conn,
                None => connect(path, &options)?,
            };
            let closing = Arc::clone(&hooks);
            writers.push(
                Worker::spawn(conn, &format!("mayfly-sqlite-writer-{n}"), move |c| {
                    close(closing.as_ref(), c);
                })
                .map_err(|_| OpenError::Thread)?,
            );
        }
        let reader = connect(path, &options)?;
        reader
            .execute_batch("PRAGMA query_only = ON")
            .map_err(|e| open_error(&e))?;
        let closing = Arc::clone(&hooks);
        let reader = Worker::spawn(reader, "mayfly-sqlite-reader", move |c| {
            close(closing.as_ref(), c);
        })
        .map_err(|_| OpenError::Thread)?;
        Ok(Self {
            inner: Arc::new(Inner {
                writers,
                reader,
                next: AtomicUsize::new(0),
                hooks,
                path: path.to_owned(),
            }),
        })
    }

    /// The file this journal stores into.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Runs `f` on a writer connection, the next in turn: how the delivery ledger runs its
    /// transactions on the journal's writers (`crate::ledger`).
    pub(crate) async fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, StorageError> {
        let n = self.inner.next.fetch_add(1, Ordering::Relaxed) % self.inner.writers.len();
        let worker = self
            .inner
            .writers
            .get(n)
            .ok_or(StorageError::new("writer_gone"))?;
        let pending = worker
            .run(move |slot| match slot.conn.as_ref() {
                Some(conn) => f(conn).map_err(Failure::storage_error),
                None => Err(StorageError::new("connection_lost")),
            })
            .map_err(|refused| match refused {
                NotQueued::Full => StorageError::new("busy"),
                NotQueued::Gone => StorageError::new("writer_gone"),
            })?;
        pending
            .await
            .unwrap_or(Err(StorageError::new("writer_gone")))
    }

    pub(crate) async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, StorageError> {
        let pending = self
            .inner
            .reader
            .run(move |slot| match slot.conn.as_ref() {
                Some(conn) => f(conn).map_err(Failure::storage_error),
                None => Err(StorageError::new("connection_lost")),
            })
            .map_err(|refused| match refused {
                NotQueued::Full => StorageError::new("busy"),
                NotQueued::Gone => StorageError::new("reader_gone"),
            })?;
        pending
            .await
            .unwrap_or(Err(StorageError::new("reader_gone")))
    }
}

impl<H: StoreHooks> Journal for SqliteJournal<H> {
    async fn append(&self, unit: UnitOfWork) -> Result<Appended, AppendError> {
        let n = self.inner.next.fetch_add(1, Ordering::Relaxed) % self.inner.writers.len();
        let hooks = Arc::clone(&self.inner.hooks);
        let worker = self
            .inner
            .writers
            .get(n)
            .ok_or(AppendError::Storage(StorageError::new("writer_gone")))?;
        let pending = worker
            .run(move |slot| {
                let Some(conn) = slot.conn.as_ref() else {
                    return Err(AppendError::Storage(StorageError::new("connection_lost")));
                };
                match append::append(conn, hooks.as_ref(), &unit) {
                    Ok(appended) => Ok(appended),
                    Err(Stop::Refused(error)) => Err(error),
                    Err(Stop::Unknown(code)) => {
                        Err(AppendError::OutcomeUnknown(StorageError::new(code)))
                    }
                    Err(Stop::Crash) => {
                        if let Some(conn) = slot.conn.take() {
                            close(hooks.as_ref(), conn);
                        }
                        Err(AppendError::OutcomeUnknown(StorageError::new(
                            "connection_lost",
                        )))
                    }
                }
            })
            .map_err(|refused| match refused {
                NotQueued::Full => AppendError::Busy,
                NotQueued::Gone => AppendError::Storage(StorageError::new("writer_gone")),
            })?;
        pending
            .await
            .unwrap_or(Err(AppendError::OutcomeUnknown(StorageError::new(
                "writer_gone",
            ))))
    }

    async fn head(&self, stream: &StreamId) -> Result<Option<StreamHead>, StorageError> {
        let stream = stream.clone();
        self.read(move |c| rows::head(c, &stream)).await
    }

    async fn read_stream(
        &self,
        stream: &StreamId,
        after: Option<StreamRevision>,
        through: Option<StreamRevision>,
    ) -> Result<Vec<RecordedEvent>, StorageError> {
        let stream = stream.clone();
        self.read(move |c| rows::read_stream(c, &stream, after, through))
            .await
    }

    async fn lookup_event(&self, event_id: EventId) -> Result<Option<EventLocation>, StorageError> {
        self.read(move |c| rows::lookup_event(c, event_id)).await
    }

    async fn receipt(&self, command_id: CommandId) -> Result<Option<CommandReceipt>, StorageError> {
        self.read(move |c| Ok(rows::receipt(c, command_id)?.map(|stored| stored.receipt)))
            .await
    }

    async fn inbox_contains(&self, key: &InboxKey) -> Result<bool, StorageError> {
        let key = key.clone();
        self.read(move |c| rows::inbox_contains(c, &key)).await
    }

    async fn streams(
        &self,
        after: Option<&StreamId>,
        limit: u32,
    ) -> Result<Vec<StreamHead>, StorageError> {
        let after = after.cloned();
        let limit = limit.min(MAX_PAGE);
        self.read(move |c| rows::streams(c, after.as_ref(), limit))
            .await
    }

    async fn stored_kinds(&self) -> Result<Vec<StoredKind>, StorageError> {
        self.read(rows::stored_kinds).await
    }

    async fn projection(
        &self,
        projection: &ProjectionName,
        key: &str,
    ) -> Result<Option<Payload>, StorageError> {
        let (projection, key) = (projection.clone(), key.to_owned());
        self.read(move |c| rows::projection(c, &projection, &key))
            .await
    }
}

/// Start-up's structural verification (plan §10, P1): SQLite's own `quick_check` of every page,
/// index and constraint the file holds, on the read connection. Anything but `ok` is a store
/// that does not verify: the run enters safe mode (`mayfly_control::recovery::verify`). Rejected
/// alternative: the full `integrity_check`, which also cross-checks every index entry and is
/// linear in the store's size beyond what start-up can afford on a large journal; `quick_check`
/// finds the corruption a crash or a disk fault leaves. Pinned by
/// `tests/structure.rs::should_verify_the_structure_when_the_journal_is_sound`.
impl<H: StoreHooks> mayfly_control::recovery::StructureCheck for SqliteJournal<H> {
    async fn verify(&self) -> Result<bool, StorageError> {
        self.read(|c| {
            let mut statement = c
                .prepare("PRAGMA quick_check")
                .map_err(|e| crate::classify::classify(&e))?;
            let mut rows = statement
                .query([])
                .map_err(|e| crate::classify::classify(&e))?;
            let mut sound = true;
            while let Some(row) = rows.next().map_err(|e| crate::classify::classify(&e))? {
                let line: String = row.get(0).map_err(|e| crate::classify::classify(&e))?;
                sound &= line == "ok";
            }
            Ok(sound)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use mayfly_testkit::block_on;

    use super::*;

    #[test]
    fn should_name_the_setting_when_durability_does_not_read_back() {
        // given
        let readings = [
            ("wal", 2, 1, 1),
            ("WAL", 2, 1, 1),
            ("memory", 2, 1, 1),
            ("delete", 2, 1, 1),
            ("wal", 1, 1, 1),
            ("wal", 0, 1, 1),
            ("wal", 2, 0, 1),
            ("wal", 2, 1, 0),
        ];

        // when
        let problems: Vec<_> = readings
            .into_iter()
            .map(|(mode, synchronous, fullfsync, checkpoint_fullfsync)| {
                durability_problem(&Settings {
                    journal_mode: mode.to_owned(),
                    synchronous,
                    fullfsync,
                    checkpoint_fullfsync,
                })
            })
            .collect();

        // then
        assert_eq!(
            problems,
            [
                None,
                None,
                Some(("journal_mode", "memory".to_owned())),
                Some(("journal_mode", "delete".to_owned())),
                Some(("synchronous", "1".to_owned())),
                Some(("synchronous", "0".to_owned())),
                Some(("fullfsync", "0".to_owned())),
                Some(("checkpoint_fullfsync", "0".to_owned())),
            ]
        );
    }

    fn full_flushes(conn: &Connection) -> Result<(i64, i64), Failure> {
        let read = |pragma| {
            conn.query_row(pragma, [], |r| r.get(0))
                .map_err(|e| crate::classify::classify(&e))
        };
        Ok((
            read("PRAGMA fullfsync")?,
            read("PRAGMA checkpoint_fullfsync")?,
        ))
    }

    #[test]
    fn should_ask_for_full_flushes_when_any_connection_is_opened() {
        // given
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("journal.sqlite");
        let options = SqliteOptions {
            writers: NonZeroUsize::new(2).unwrap_or(NonZeroUsize::MIN),
            ..SqliteOptions::new(Millis::new(1))
        };
        let journal = SqliteJournal::open(&path, options).unwrap_or_else(|e| panic!("{e}"));

        // when
        let writers = [
            block_on(journal.write(full_flushes)),
            block_on(journal.write(full_flushes)),
        ];
        let reader = block_on(journal.read(full_flushes));
        let unasked = Connection::open(&path).unwrap_or_else(|e| panic!("{e}"));

        // then: the engine's own default is off, so the ones above were asked for
        assert_eq!(writers, [Ok((1, 1)), Ok((1, 1))]);
        assert_eq!(reader, Ok((1, 1)));
        assert!(matches!(full_flushes(&unasked), Ok((0, 0))));
    }

    #[test]
    fn should_say_what_failed_when_an_open_error_is_displayed() {
        // given
        let errors = [
            OpenError::Engine(StorageError::new("cannot_open")),
            OpenError::Durability {
                setting: "journal_mode",
                found: "memory".to_owned(),
            },
            OpenError::SchemaAboveBuild {
                store: 3,
                compat_floor: 2,
                build: 1,
            },
            OpenError::Migration {
                version: 1,
                error: StorageError::new("disk_full"),
            },
            OpenError::Backup {
                version: 2,
                error: StorageError::new("io_error"),
            },
            OpenError::BackupUnread {
                version: 2,
                error: StorageError::new("store_corrupt"),
            },
            OpenError::BackupNoSpace {
                version: 2,
                folder: PathBuf::from("/state"),
                needed: 3 * 1024 * 1024 + 1,
                free: 3 * 1024 * 1024,
            },
            OpenError::Thread,
        ];

        // when
        let texts: Vec<String> = errors.iter().map(ToString::to_string).collect();

        // then
        assert_eq!(
            texts,
            [
                "cannot open the journal: journal storage failed: cannot_open",
                "the journal's journal_mode is memory, not what crash durability requires",
                "the journal's schema is version 3 and needs a build that knows version 2; this build knows up to 1",
                "migration 1 failed and was rolled back: journal storage failed: disk_full",
                "the copy before migration 2 failed, so it did not run: journal storage failed: io_error",
                "the journal could not be read before migration 2, so nothing was changed: journal storage failed: store_corrupt",
                "not enough disk space in /state for migration 2 of the journal and the copy taken before it, so it did not run and the journal is as it was: 4 MiB must be free there and 3 MiB are; make room and start again",
                "cannot start a journal connection thread",
            ]
        );
    }
}
