//! The copy of the store taken before its first pending migration (`doc/event-store.md` §6.1a,
//! ADR 0043): what an operator goes back to, so a file under its name is always a whole one.
//!
//! The copy is written under a name of its own (`<store>.pre-<version>.partial`, `0600`), synced,
//! checked ([`check`]) and only then renamed to `<store>.pre-<version>`, and the directory is
//! synced before the migration runs. A crash or a full disk at any point leaves a `.partial`,
//! removed by this start or the next, and never something that passes for a copy.
//!
//! A `<store>.pre-<version>` that is already there (an earlier start copied, and its migration
//! did not commit) is used again only if it passes the same check **now** and can be made its
//! owner's alone. One that does not is moved to a free name (`.aside-1`, `.aside-2`, ...) with a
//! WARN, and a new copy is made. That holds for a damaged file and also for a whole one of an
//! earlier time, left by an upgrade that was undone: going back to it would lose what was
//! journalled since. Nothing but a `.partial` is ever deleted or written over: it might be the only
//! good copy. When the store itself cannot be read to compare, nothing is judged and nothing moved.
//!
//! The free space is read before anything is written, since VMs may run on the same volume and a
//! service manager starts the daemon again and again: a copy that is tried until the disk is full
//! would take their space each time. The adapter asks the system itself (rustix's `statvfs`): the
//! answer is wanted for this folder, at this moment, and only when a migration is pending, which
//! nobody outside the adapter knows.
//!
//! Rejected: trusting any file under the name, which let the second start after a full disk
//! migrate with an empty file for a copy; and a copy before each pending migration, which took the
//! space several times and could refuse the second when the first was already applied.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{ErrorKind, Read as _};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use mayfly_control::journal::StorageError;
use rusqlite::{Connection, OpenFlags, params};

use crate::OpenError;
use crate::classify::read_error;
use crate::schema::stored_version;

/// The mode of a copy: its owner's alone, like the journal's directory.
const MODE: u32 = 0o600;

/// What SQLite keeps beside a database under its name: they go where it goes, since a journal
/// left beside another file of that name would be played into it.
const BESIDE: [&str; 3] = ["-journal", "-wal", "-shm"];

/// Free space asked for beyond the store's size: room for the migration's own writes and for what
/// else runs on the volume.
const MARGIN: u64 = 256 << 20;

/// The effects a test puts others in the place of.
#[derive(Clone, Copy)]
struct Effects {
    /// Writes the store to an empty file.
    write: fn(&Connection, &str) -> rusqlite::Result<()>,
    /// The bytes free on the folder's volume, for this user.
    free: fn(&Path) -> std::io::Result<u64>,
    /// Gives a file [`MODE`].
    narrow: fn(&Path) -> std::io::Result<()>,
}

const REAL: Effects = Effects {
    write: |conn, to| conn.execute("VACUUM INTO ?1", params![to]).map(|_| ()),
    free: |folder| {
        let volume = rustix::fs::statvfs(folder)?;
        Ok(volume.f_bavail.saturating_mul(volume.f_frsize))
    },
    narrow: |copy| std::fs::set_permissions(copy, Permissions::from_mode(MODE)),
};

fn named(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    PathBuf::from(name)
}

/// Where the copy taken before `version` is applied goes.
pub(crate) fn backup_path(store: &Path, version: u32) -> PathBuf {
    named(store, &format!(".pre-{version:04}"))
}

/// Makes sure that `<store>.pre-<version>` is a whole copy of the store on `conn`, which is at
/// schema version `held`, before `version` is applied. Its caller is the store's only user (the
/// state directory's lock).
///
/// Pinned by: `backup::tests::should_make_a_new_copy_when_the_one_there_is_cut_short`,
/// `backup::tests::should_set_a_whole_copy_aside_when_the_store_has_moved_on`,
/// `backup::tests::should_keep_the_copy_when_it_still_matches_the_store`,
/// `backup::tests::should_write_and_rename_nothing_when_there_is_too_little_space`,
/// `backup::tests::should_run_no_migration_when_a_whole_copy_leaves_too_little_space` and
/// `backup::tests::should_leave_nothing_behind_when_the_disk_is_full`.
pub(crate) fn before(
    conn: &Connection,
    store: &Path,
    held: u32,
    version: u32,
) -> Result<(), OpenError> {
    before_with(conn, store, held, version, REAL)
}

fn before_with(
    conn: &Connection,
    store: &Path,
    held: u32,
    version: u32,
    effects: Effects,
) -> Result<(), OpenError> {
    let copy = backup_path(store, version);
    let partial = named(&copy, ".partial");
    let unread = |e: rusqlite::Error| OpenError::BackupUnread {
        version,
        error: read_error(&e),
    };
    let failed = |fault| match fault {
        Fault::NoSpace { needed, free } => OpenError::BackupNoSpace {
            version,
            folder: folder(store).to_owned(),
            needed,
            free,
        },
        Fault::Storage(error) => OpenError::Backup { version, error },
    };
    // first of all: a store that does not read must not cost a copy its name
    let own = contents(conn).map_err(unread)?;
    remove(&partial).map_err(failed)?;
    let there = family(&copy).iter().any(|path| is_there(path));
    let usable =
        there.then(|| check(&copy, held, &own).and_then(|()| keep_private(&copy, effects)));
    let size = size(conn).map_err(unread)?;
    // the migration writes too: with a whole copy there it still needs its room, or a start that
    // ran out of it would do so again at every restart
    let needed = match usable {
        Some(Ok(())) => MARGIN,
        _ => size.saturating_add(MARGIN),
    };
    let free = || (effects.free)(folder(store));
    let before = free().map_err(|e| failed(e.into()))?;
    if before < needed {
        return Err(failed(Fault::NoSpace {
            needed,
            free: before,
        }));
    }
    match usable {
        Some(Ok(())) => return sync_folder(&copy).map_err(|e| failed(e.into())),
        Some(Err(reason)) => set_aside(&copy, reason).map_err(failed)?,
        None => {}
    }
    tracing::info!(copy = %copy.display(), bytes = size, "journal_copy_started");
    let made = make(conn, &partial, held, &own, effects)
        .and_then(|()| {
            std::fs::rename(&partial, &copy)?;
            Ok(sync_folder(&copy)?)
        })
        .map_err(|fault| match fault {
            // something else took the space meanwhile
            Fault::NoSpace { .. } => Fault::NoSpace {
                needed,
                free: free().unwrap_or(0),
            },
            other => other,
        });
    made.map_err(|fault| {
        // best effort: the next start removes it too
        let _ = remove(&partial);
        failed(fault)
    })
}

/// Why a copy was not made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    NoSpace { needed: u64, free: u64 },
    Storage(StorageError),
}

/// A disk found full while writing; the caller knows the numbers.
const FULL: Fault = Fault::NoSpace { needed: 0, free: 0 };

impl From<std::io::Error> for Fault {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            ErrorKind::StorageFull | ErrorKind::QuotaExceeded => FULL,
            ErrorKind::PermissionDenied => Self::Storage(StorageError::new("permission_denied")),
            _ => Self::Storage(StorageError::new("io_error")),
        }
    }
}

impl From<rusqlite::Error> for Fault {
    fn from(error: rusqlite::Error) -> Self {
        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
            FULL
        } else {
            Self::Storage(read_error(&error))
        }
    }
}

fn make(
    conn: &Connection,
    partial: &Path,
    held: u32,
    own: &Contents,
    effects: Effects,
) -> Result<(), Fault> {
    // `VACUUM INTO` takes its target as text only, and fills a file that is empty, so the mode is
    // right before the first byte
    let to = partial
        .to_str()
        .ok_or(Fault::Storage(StorageError::new("path_not_utf8")))?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(MODE)
        .open(partial)?;
    (effects.write)(conn, to)?;
    file.sync_all()?;
    check(partial, held, own).map_err(Fault::Storage)
}

/// Gives `copy` [`MODE`] unless it has it: a file system that refuses the change must not cost a good
/// copy its name at every start. Pinned by
/// `tests::should_keep_a_private_copy_when_its_mode_cannot_be_changed`.
fn keep_private(copy: &Path, effects: Effects) -> Result<(), StorageError> {
    let private = std::fs::metadata(copy).is_ok_and(|m| m.permissions().mode() & 0o7777 == MODE);
    if private {
        return Ok(());
    }
    (effects.narrow)(copy).map_err(|_| StorageError::new("permission_denied"))
}

/// Syncs the copy's directory, so its name is on disk before a migration.
fn sync_folder(copy: &Path) -> std::io::Result<()> {
    File::open(folder(copy))?.sync_all()
}

/// Whether `copy` is a whole copy of a store holding `own`: a regular file that opens, passes
/// `quick_check`, is at schema version `held` and holds the same ([`contents`]).
///
/// One in WAL mode, or with something in a `-wal` or `-journal` beside it, is refused before it is
/// opened: a copy is made without either, so another program has had it open since, and SQLite
/// would read, or have to write, more than the file. So the check changes nothing on disk. Pinned
/// by `tests::should_set_a_copy_aside_when_another_program_has_had_it_open`.
fn check(copy: &Path, held: u32, own: &Contents) -> Result<(), StorageError> {
    if !std::fs::symlink_metadata(copy).is_ok_and(|m| m.is_file()) {
        return Err(StorageError::new("copy_not_a_file"));
    }
    if has_a_log(copy).map_err(|_| StorageError::new("io_error"))? {
        return Err(StorageError::new("copy_was_opened"));
    }
    let engine = |e: rusqlite::Error| read_error(&e);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let read = Connection::open_with_flags(copy, flags).map_err(engine)?;
    let found: String = read
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .map_err(engine)?;
    if found != "ok" {
        return Err(StorageError::new("store_corrupt"));
    }
    if !stored_version(&read).is_ok_and(|(version, _)| version == held) {
        return Err(StorageError::new("copy_of_another_version"));
    }
    if contents(&read).map_err(engine)? != *own {
        return Err(StorageError::new("copy_out_of_date"));
    }
    Ok(())
}

/// Whether `copy` is in WAL mode, as the two version bytes of a database's header say, or has a
/// log of either kind beside it that is not empty.
fn has_a_log(copy: &Path) -> std::io::Result<bool> {
    let mut header = Vec::new();
    File::open(copy)?.take(20).read_to_end(&mut header)?;
    let wal = header.get(18..20).is_some_and(|v| v.contains(&2));
    let beside = ["-wal", "-journal"].map(|suffix| std::fs::metadata(named(copy, suffix)));
    Ok(wal || beside.into_iter().flatten().any(|m| m.len() > 0))
}

/// What two stores are compared by: how many rows each table has, and each stream's head revision.
/// A journal's events are only ever added to, so a copy of an earlier time has fewer, and one of
/// another history has other heads. Rows changed in place (a lease, a checkpoint) are not compared:
/// a copy older only in those loses no event, and what they track is delivered again.
#[derive(Debug, PartialEq, Eq)]
struct Contents {
    rows: Vec<(String, i64)>,
    heads: Vec<(String, i64)>,
}

fn contents(conn: &Connection) -> rusqlite::Result<Contents> {
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite~_%' \
             ESCAPE '~' ORDER BY name",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let rows = tables
        .into_iter()
        .map(|table| {
            let quoted = table.replace('"', "\"\"");
            let count = conn.query_row(&format!("SELECT count(*) FROM \"{quoted}\""), [], |r| {
                r.get(0)
            })?;
            Ok((table, count))
        })
        .collect::<rusqlite::Result<_>>()?;
    let heads = conn
        .prepare("SELECT stream_id, revision FROM stream_head ORDER BY stream_id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Contents { rows, heads })
}

/// Moves `copy`, and what SQLite kept beside it, to the first free `.aside-<n>`.
fn set_aside(copy: &Path, reason: StorageError) -> Result<(), Fault> {
    let aside = (1_u32..)
        .map(|n| named(copy, &format!(".aside-{n}")))
        .find(|path| !family(path).iter().any(|p| is_there(p)))
        .ok_or(Fault::Storage(StorageError::new("io_error")))?;
    for (from, to) in family(copy).iter().zip(family(&aside)) {
        if is_there(from) {
            std::fs::rename(from, to)?;
        }
    }
    tracing::warn!(
        copy = %copy.display(),
        aside = %aside.display(),
        reason = reason.code(),
        "journal_copy_set_aside"
    );
    Ok(())
}

/// A database's file and those SQLite keeps beside it.
fn family(path: &Path) -> Vec<PathBuf> {
    std::iter::once(path.to_owned())
        .chain(BESIDE.iter().map(|suffix| named(path, suffix)))
        .collect()
}

/// Whether anything has this name, a dangling link too; what cannot be looked at counts as there.
fn is_there(path: &Path) -> bool {
    !std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

fn remove(partial: &Path) -> Result<(), Fault> {
    for path in family(partial) {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}

fn folder(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// The store's size, about what a copy takes.
fn size(conn: &Connection) -> rusqlite::Result<u64> {
    let read = |pragma: &str| conn.query_row(pragma, [], |r| r.get::<_, i64>(0));
    let (pages, bytes) = (read("PRAGMA page_count")?, read("PRAGMA page_size")?);
    Ok(pages.unsigned_abs().saturating_mul(bytes.unsigned_abs()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELD: u32 = 5;

    fn ok<T, E: std::fmt::Display>(result: Result<T, E>) -> T {
        result.unwrap_or_else(|e| panic!("{e}"))
    }

    /// A store at schema version [`HELD`] with `rows` facts, each a page or more.
    fn store(rows: u32) -> (tempfile::TempDir, PathBuf, Connection) {
        let dir = ok(tempfile::tempdir());
        let path = dir.path().join("journal.db");
        let conn = ok(Connection::open(&path));
        ok(conn.execute_batch(
            "CREATE TABLE schema_meta (version INTEGER, compat_floor INTEGER); \
             INSERT INTO schema_meta VALUES (5, 2); CREATE TABLE fact (body BLOB); \
             CREATE TABLE stream_head (stream_id TEXT, revision INTEGER); \
             INSERT INTO stream_head VALUES ('a', 1), ('b', 1);",
        ));
        add(&conn, rows);
        (dir, path, conn)
    }

    fn add(conn: &Connection, rows: u32) {
        for _ in 0..rows {
            ok(conn.execute("INSERT INTO fact VALUES (randomblob(5000))", []));
        }
    }

    fn facts(path: &Path) -> i64 {
        let conn = ok(Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        ));
        ok(conn.query_row("SELECT count(*) FROM fact", [], |r| r.get(0)))
    }

    fn whole(conn: &Connection, copy: &Path) -> Result<(), StorageError> {
        check(copy, HELD, &ok(contents(conn)))
    }

    /// The directory's file names after the store's, sorted.
    fn beside(store: &Path) -> Vec<String> {
        let mut names: Vec<String> = ok(std::fs::read_dir(folder(store)))
            .map(|entry| ok(entry).file_name().to_string_lossy().into_owned())
            .filter_map(|name| name.strip_prefix("journal.db").map(ToOwned::to_owned))
            .filter(|name| !name.is_empty())
            .collect();
        names.sort();
        names
    }

    fn mode(path: &Path) -> u32 {
        ok(std::fs::metadata(path)).permissions().mode() & 0o777
    }

    #[test]
    fn should_make_a_new_copy_when_the_one_there_is_cut_short() {
        // given: what a crash midway left under the copy's name, whole pages of it and nothing
        let (_dir, path, conn) = store(4);
        let copy = backup_path(&path, 6);
        let bytes = ok(std::fs::read(&path));
        for (n, length) in [(1, bytes.len() / 2), (2, 0)] {
            ok(std::fs::write(&copy, &bytes[..length]));
            ok(std::fs::write(named(&copy, "-journal"), b"left over"));

            // when
            let made = before(&conn, &path, HELD, 6);

            // then: a whole copy, and the old file and its journal kept together
            assert_eq!(made, Ok(()));
            assert_eq!(whole(&conn, &copy), Ok(()));
            let aside = named(&copy, &format!(".aside-{n}"));
            assert_eq!(ok(std::fs::read(&aside)), &bytes[..length]);
            assert_eq!(ok(std::fs::read(named(&aside, "-journal"))), b"left over");
            assert!(!is_there(&named(&copy, "-journal")));
        }
    }

    #[test]
    fn should_set_a_whole_copy_aside_when_the_store_has_moved_on() {
        // given: an upgrade undone, and events journalled since
        let (_dir, path, conn) = store(1);
        ok(before(&conn, &path, HELD, 6));
        add(&conn, 2);

        // when
        let made = before(&conn, &path, HELD, 6);

        // then
        assert_eq!(made, Ok(()));
        assert_eq!(facts(&backup_path(&path, 6)), 3);
        assert_eq!(beside(&path), [".pre-0006", ".pre-0006.aside-1"]);
        assert_eq!(facts(&named(&path, ".pre-0006.aside-1")), 1);
    }

    #[test]
    fn should_set_a_copy_aside_when_it_is_of_another_version_or_no_file() {
        // given
        let (_dir, path, conn) = store(1);
        let copy = backup_path(&path, 6);
        ok(before(&conn, &path, HELD, 6));
        ok(ok(Connection::open(&copy)).execute("UPDATE schema_meta SET version = 4", []));
        let other = whole(&conn, &copy);

        // when
        let first = before(&conn, &path, HELD, 6);
        ok(std::fs::remove_file(&copy));
        ok(std::os::unix::fs::symlink("nowhere", &copy));
        let second = before(&conn, &path, HELD, 6);

        // then
        assert_eq!(other, Err(StorageError::new("copy_of_another_version")));
        assert_eq!((first, second), (Ok(()), Ok(())));
        assert_eq!(whole(&conn, &copy), Ok(()));
        assert_eq!(
            beside(&path),
            [".pre-0006", ".pre-0006.aside-1", ".pre-0006.aside-2"]
        );
    }

    #[test]
    fn should_keep_the_copy_when_it_still_matches_the_store() {
        // given: a copy whose migration did not commit, and the partial of a start cut short
        let (_dir, path, conn) = store(2);
        ok(before(&conn, &path, HELD, 6));
        let copy = backup_path(&path, 6);
        ok(std::fs::write(named(&copy, ".partial"), b"half"));
        ok(std::fs::write(named(&copy, ".partial-journal"), b"half"));

        // when
        let unasked = Effects {
            write: |_, _| panic!("copied again"),
            ..REAL
        };
        let again = before_with(&conn, &path, HELD, 6, unasked);

        // then
        assert_eq!(again, Ok(()));
        assert_eq!(beside(&path), [".pre-0006"]);
    }

    #[test]
    fn should_set_a_copy_aside_when_its_journal_has_another_history() {
        // given: as many events, in other streams
        let (_dir, path, conn) = store(1);
        ok(before(&conn, &path, HELD, 6));
        ok(conn.execute_batch(
            "UPDATE stream_head SET revision = 2 WHERE stream_id = 'a'; \
             UPDATE stream_head SET revision = 0 WHERE stream_id = 'b';",
        ));

        // when
        let judged = whole(&conn, &backup_path(&path, 6));
        let made = before(&conn, &path, HELD, 6);

        // then
        assert_eq!(judged, Err(StorageError::new("copy_out_of_date")));
        assert_eq!(made, Ok(()));
        assert_eq!(beside(&path), [".pre-0006", ".pre-0006.aside-1"]);
    }

    #[test]
    fn should_set_a_copy_aside_when_another_program_has_had_it_open() {
        // given: a copy switched to WAL mode and closed, and one with a log beside it
        let (_dir, path, conn) = store(1);
        let copy = backup_path(&path, 6);
        ok(before(&conn, &path, HELD, 6));
        let opened = ok(Connection::open(&copy));
        ok(opened.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(())));
        drop(opened);

        // when
        let in_wal_mode = whole(&conn, &copy);
        let untouched = beside(&path);
        let first = before(&conn, &path, HELD, 6);
        ok(std::fs::write(named(&copy, "-wal"), b"a log"));
        let with_a_log = whole(&conn, &copy);
        let second = before(&conn, &path, HELD, 6);

        // then: judged without a file made beside it, and moved with its log
        let opened = Err(StorageError::new("copy_was_opened"));
        assert_eq!((&in_wal_mode, &with_a_log), (&opened, &opened));
        assert_eq!(untouched, [".pre-0006"]);
        assert_eq!((first, second), (Ok(()), Ok(())));
        assert_eq!(
            beside(&path),
            [
                ".pre-0006",
                ".pre-0006.aside-1",
                ".pre-0006.aside-2",
                ".pre-0006.aside-2-wal"
            ]
        );
    }

    #[test]
    fn should_keep_a_private_copy_when_its_mode_cannot_be_changed() {
        // given
        let (_dir, path, conn) = store(1);
        ok(before(&conn, &path, HELD, 6));
        let refusing = Effects {
            write: |_, _| panic!("copied again"),
            narrow: |_| Err(ErrorKind::PermissionDenied.into()),
            ..REAL
        };

        // when
        let kept = before_with(&conn, &path, HELD, 6, refusing);

        // then
        assert_eq!(kept, Ok(()));
        assert_eq!(beside(&path), [".pre-0006"]);
    }

    #[test]
    fn should_set_a_copy_aside_when_others_may_read_it_and_its_mode_cannot_be_changed() {
        // given: another user's copy, readable
        let (_dir, path, conn) = store(1);
        ok(before(&conn, &path, HELD, 6));
        let wide = Permissions::from_mode(0o644);
        ok(std::fs::set_permissions(backup_path(&path, 6), wide));
        let anothers = Effects {
            narrow: |_| Err(ErrorKind::PermissionDenied.into()),
            ..REAL
        };

        // when
        let made = before_with(&conn, &path, HELD, 6, anothers);

        // then
        assert_eq!(made, Ok(()));
        assert_eq!(beside(&path), [".pre-0006", ".pre-0006.aside-1"]);
        assert_eq!(mode(&backup_path(&path, 6)), MODE);
    }

    #[test]
    fn should_leave_the_copy_alone_when_the_store_does_not_read() {
        // given: a copy, and a store one of whose tables was overwritten since
        let (_dir, path, conn) = store(1);
        ok(before(&conn, &path, HELD, 6));
        let copied = ok(std::fs::read(backup_path(&path, 6)));
        let (page, bytes): (u32, u32) = ok(conn.query_row(
            "SELECT rootpage, (SELECT page_size FROM pragma_page_size) FROM sqlite_schema \
             WHERE name = 'fact'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ));
        let (page, bytes) = (page as usize, bytes as usize);
        drop(conn);
        let mut store = ok(std::fs::read(&path));
        store[(page - 1) * bytes..page * bytes].fill(0xff);
        ok(std::fs::write(&path, store));
        let conn = ok(Connection::open(&path));

        // when
        let refused = before(&conn, &path, HELD, 6);

        // then
        let error = StorageError::new("store_corrupt");
        assert_eq!(refused, Err(OpenError::BackupUnread { version: 6, error }));
        assert_eq!(beside(&path), [".pre-0006"]);
        assert_eq!(ok(std::fs::read(backup_path(&path, 6))), copied);
    }

    #[test]
    fn should_write_and_rename_nothing_when_there_is_too_little_space() {
        // given: room for the journal and not for the margin, and a copy that is of no use
        let (_dir, path, conn) = store(4);
        ok(std::fs::write(backup_path(&path, 6), b"half"));
        let tight = Effects {
            write: |_, _| panic!("written"),
            free: |_| Ok(MARGIN),
            ..REAL
        };

        // when
        let refused = before_with(&conn, &path, HELD, 6, tight);

        // then
        let folder = folder(&path).to_owned();
        let needed = MARGIN + ok(size(&conn));
        assert_eq!(
            refused,
            Err(OpenError::BackupNoSpace {
                version: 6,
                folder,
                needed,
                free: MARGIN
            })
        );
        assert_eq!(beside(&path), [".pre-0006"]);
        assert_eq!(ok(std::fs::read(backup_path(&path, 6))), b"half");
    }

    #[test]
    fn should_run_no_migration_when_a_whole_copy_leaves_too_little_space() {
        // given: a copy whose migration ran out of space
        let (_dir, path, conn) = store(1);
        ok(before(&conn, &path, HELD, 6));
        let with = |free| Effects {
            write: |_, _| panic!("copied again"),
            free,
            ..REAL
        };

        // when
        let refused = before_with(&conn, &path, HELD, 6, with(|_| Ok(MARGIN - 1)));
        let enough = before_with(&conn, &path, HELD, 6, with(|_| Ok(MARGIN)));

        // then
        let folder = folder(&path).to_owned();
        assert_eq!(
            refused,
            Err(OpenError::BackupNoSpace {
                version: 6,
                folder,
                needed: MARGIN,
                free: MARGIN - 1
            })
        );
        assert_eq!(enough, Ok(()));
        assert_eq!(beside(&path), [".pre-0006"]);
    }

    #[test]
    fn should_leave_nothing_behind_when_the_disk_is_full() {
        // given: a write that fills the disk midway
        let (_dir, path, conn) = store(300);
        let full = Effects {
            write: |_, to| {
                ok(std::fs::write(to, b"SQLite format 3"));
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                    None,
                ))
            },
            free: |_| Ok(1 << 40),
            ..REAL
        };

        // when
        let refused = before_with(&conn, &path, HELD, 6, full);

        // then: refused with the place and the size, at this start and at the next
        let Err(OpenError::BackupNoSpace {
            version,
            folder,
            needed,
            free,
        }) = &refused
        else {
            panic!("{refused:?}");
        };
        assert_eq!((*version, Some(folder.as_path())), (6, path.parent()));
        assert!(*needed >= 1_500_000 + MARGIN, "{needed}");
        assert_eq!(*free, 1 << 40);
        assert_eq!(beside(&path), Vec::<String>::new());
        assert_eq!(before_with(&conn, &path, HELD, 6, full), refused);
    }

    #[test]
    fn should_refuse_the_copy_when_what_was_written_is_not_whole() {
        // given: a write that says it succeeded
        let (_dir, path, conn) = store(1);

        // when
        let broken = Effects {
            write: |_, to| {
                ok(std::fs::write(to, vec![b'x'; 8192]));
                Ok(())
            },
            ..REAL
        };
        let refused = before_with(&conn, &path, HELD, 6, broken);

        // then
        assert_eq!(
            refused,
            Err(OpenError::Backup {
                version: 6,
                error: StorageError::new("not_a_database")
            })
        );
        assert_eq!(beside(&path), Vec::<String>::new());
    }

    #[test]
    fn should_give_the_copy_to_its_owner_alone_when_the_store_is_wider() {
        // given
        let (_dir, path, conn) = store(1);
        ok(std::fs::set_permissions(
            &path,
            Permissions::from_mode(0o644),
        ));
        let copy = backup_path(&path, 6);

        // when: made new, and one of an earlier start used again
        let made = before(&conn, &path, HELD, 6);
        let new = mode(&copy);
        ok(std::fs::set_permissions(
            &copy,
            Permissions::from_mode(0o644),
        ));
        let again = before(&conn, &path, HELD, 6);

        // then
        assert_eq!((made, again), (Ok(()), Ok(())));
        assert_eq!((new, mode(&copy)), (MODE, MODE));
    }
}
