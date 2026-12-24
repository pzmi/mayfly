//! The copy of the store taken before a migration (`doc/event-store.md` §6.1a, ADR 0043): what an
//! operator goes back to, so a file under its name is always a whole one.
//!
//! The copy is written under a name of its own (`<store>.pre-<version>.partial`, `0600`), synced,
//! checked ([`check`]) and only then renamed to `<store>.pre-<version>`, and the directory is
//! synced before the migration runs. A crash or a full disk at any point leaves a `.partial`,
//! removed by this start or the next, and never something that passes for a copy.
//!
//! A `<store>.pre-<version>` that is already there (an earlier start copied, and its migration
//! did not commit) is used again only if it passes the same check **now**. One that does not is
//! moved to a free name (`.aside-1`, `.aside-2`, ...) with a WARN, and a new copy is made. That
//! holds for a damaged file and also for a whole one of an earlier time, left by an upgrade that
//! was undone: going back to it would lose what was journalled since. Nothing but a `.partial` is
//! ever deleted or written over: it might be the only good copy.
//!
//! Rejected: trusting any file under the name, which let the second start after a full disk
//! migrate with an empty file for a copy.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, Permissions};
use std::io::ErrorKind;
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

/// How the store is written to an empty file.
type Write = fn(&Connection, &str) -> rusqlite::Result<()>;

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
/// `backup::tests::should_keep_the_copy_when_it_still_matches_the_store` and
/// `backup::tests::should_leave_nothing_behind_when_the_disk_is_full`.
pub(crate) fn before(
    conn: &Connection,
    store: &Path,
    held: u32,
    version: u32,
) -> Result<(), OpenError> {
    before_with(conn, store, held, version, |conn, to| {
        conn.execute("VACUUM INTO ?1", params![to]).map(|_| ())
    })
}

fn before_with(
    conn: &Connection,
    store: &Path,
    held: u32,
    version: u32,
    write: Write,
) -> Result<(), OpenError> {
    let copy = backup_path(store, version);
    let partial = named(&copy, ".partial");
    let failed = |fault| match fault {
        Fault::NoSpace => OpenError::BackupNoSpace {
            version,
            folder: folder(store).to_owned(),
            bytes: size(conn),
        },
        Fault::Storage(error) => OpenError::Backup { version, error },
    };
    remove(&partial).map_err(failed)?;
    if family(&copy).iter().any(|path| is_there(path)) {
        match check(conn, &copy, held) {
            Ok(()) => return settle(&copy).map_err(failed),
            Err(reason) => set_aside(&copy, reason).map_err(failed)?,
        }
    }
    let made = make(conn, &partial, held, write).and_then(|()| {
        std::fs::rename(&partial, &copy).map_err(Fault::from)?;
        settle(&copy)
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
    NoSpace,
    Storage(StorageError),
}

impl From<std::io::Error> for Fault {
    fn from(error: std::io::Error) -> Self {
        match error.kind() {
            ErrorKind::StorageFull | ErrorKind::QuotaExceeded => Self::NoSpace,
            ErrorKind::PermissionDenied => Self::Storage(StorageError::new("permission_denied")),
            _ => Self::Storage(StorageError::new("io_error")),
        }
    }
}

impl From<rusqlite::Error> for Fault {
    fn from(error: rusqlite::Error) -> Self {
        if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
            Self::NoSpace
        } else {
            Self::Storage(read_error(&error))
        }
    }
}

fn make(conn: &Connection, partial: &Path, held: u32, write: Write) -> Result<(), Fault> {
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
    write(conn, to)?;
    file.sync_all()?;
    check(conn, partial, held).map_err(Fault::Storage)
}

/// Gives the copy its mode and syncs its directory, so its name is on disk before a migration.
fn settle(copy: &Path) -> Result<(), Fault> {
    std::fs::set_permissions(copy, Permissions::from_mode(MODE))?;
    Ok(File::open(folder(copy))?.sync_all()?)
}

/// Whether `copy` is a whole copy of the store on `conn` as it is now: a regular file that opens,
/// passes `quick_check`, is at schema version `held` and has as many rows in every table as the
/// store. The journal's events are only ever added to, so a copy of an earlier time has fewer.
/// Rows changed in place (a lease, a checkpoint) are not compared: a copy older only in those
/// loses no event, and what they track is delivered again. The file is only read.
fn check(conn: &Connection, copy: &Path, held: u32) -> Result<(), StorageError> {
    if !std::fs::symlink_metadata(copy).is_ok_and(|m| m.is_file()) {
        return Err(StorageError::new("copy_not_a_file"));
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
    if rows(&read).map_err(engine)? != rows(conn).map_err(engine)? {
        return Err(StorageError::new("copy_out_of_date"));
    }
    Ok(())
}

/// Every table and how many rows it has.
fn rows(conn: &Connection) -> rusqlite::Result<Vec<(String, i64)>> {
    let tables: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite~_%' \
             ESCAPE '~' ORDER BY name",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    tables
        .into_iter()
        .map(|table| {
            let quoted = table.replace('"', "\"\"");
            let count = conn.query_row(&format!("SELECT count(*) FROM \"{quoted}\""), [], |r| {
                r.get(0)
            })?;
            Ok((table, count))
        })
        .collect()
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

/// The store's size, about what a copy takes. 0 when it does not read.
fn size(conn: &Connection) -> u64 {
    let read = |pragma: &str| conn.query_row(pragma, [], |r| r.get::<_, i64>(0)).ok();
    read("PRAGMA page_count")
        .zip(read("PRAGMA page_size"))
        .and_then(|(pages, bytes)| u64::try_from(pages.checked_mul(bytes)?).ok())
        .unwrap_or(0)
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
             INSERT INTO schema_meta VALUES (5, 2); CREATE TABLE fact (body BLOB);",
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
        let whole = ok(std::fs::read(&path));
        for (n, length) in [(1, whole.len() / 2), (2, 0)] {
            ok(std::fs::write(&copy, &whole[..length]));
            ok(std::fs::write(named(&copy, "-journal"), b"left over"));

            // when
            let made = before(&conn, &path, HELD, 6);

            // then: a whole copy, and the old file and its journal kept together
            assert_eq!(made, Ok(()));
            assert_eq!(check(&conn, &copy, HELD), Ok(()));
            let aside = named(&copy, &format!(".aside-{n}"));
            assert_eq!(ok(std::fs::read(&aside)), &whole[..length]);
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
        let other = check(&conn, &copy, HELD);

        // when
        let first = before(&conn, &path, HELD, 6);
        ok(std::fs::remove_file(&copy));
        ok(std::os::unix::fs::symlink("nowhere", &copy));
        let second = before(&conn, &path, HELD, 6);

        // then
        assert_eq!(other, Err(StorageError::new("copy_of_another_version")));
        assert_eq!((first, second), (Ok(()), Ok(())));
        assert_eq!(check(&conn, &copy, HELD), Ok(()));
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
        let again = before_with(&conn, &path, HELD, 6, |_, _| panic!("copied again"));

        // then
        assert_eq!(again, Ok(()));
        assert_eq!(beside(&path), [".pre-0006"]);
    }

    #[test]
    fn should_leave_nothing_behind_when_the_disk_is_full() {
        // given: a write that fills the disk midway
        let (_dir, path, conn) = store(300);
        let full: Write = |_, to| {
            ok(std::fs::write(to, b"SQLite format 3"));
            Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
                None,
            ))
        };

        // when
        let refused = before_with(&conn, &path, HELD, 6, full);

        // then: refused with the place and the size, at this start and at the next
        let Err(OpenError::BackupNoSpace {
            version,
            folder,
            bytes,
        }) = &refused
        else {
            panic!("{refused:?}");
        };
        assert_eq!((*version, Some(folder.as_path())), (6, path.parent()));
        assert!(*bytes >= 1_500_000, "{bytes}");
        assert_eq!(beside(&path), Vec::<String>::new());
        assert_eq!(before_with(&conn, &path, HELD, 6, full), refused);
    }

    #[test]
    fn should_refuse_the_copy_when_what_was_written_is_not_whole() {
        // given: a write that says it succeeded
        let (_dir, path, conn) = store(1);

        // when
        let refused = before_with(&conn, &path, HELD, 6, |_, to| {
            ok(std::fs::write(to, vec![b'x'; 8192]));
            Ok(())
        });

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
