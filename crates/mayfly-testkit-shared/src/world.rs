//! Where a test's world lives: a private temporary directory, and the leash on what runs there.

use std::fs::{File, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use tempfile::TempDir;

/// The leash's file in a `TART_HOME`, which `mayfly-fake-tart` looks for.
const LEASH: &str = "fake-tart.leash";

/// A temporary directory of mode `0700` whatever the umask, removed when dropped.
/// `tempfile::tempdir` leaves the mode to the umask: under umask 002 it makes `0775`, which
/// mayfly's own checks of the folders above its files rightly refuse. Pinned by
/// `tests::should_make_a_private_directory_when_asked`, and under another umask by the
/// `awkward-tests` stage.
///
/// # Errors
/// Any I/O error of making it.
pub fn private_tempdir() -> io::Result<TempDir> {
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    // the umask narrowed that mode too: set what was asked for
    std::fs::set_permissions(dir.path(), Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Puts the fake VMs of `tart_home` on a leash held by the returned file: every foreground
/// `tart run` of `mayfly-fake-tart` there ends once the file is closed. A VM runs under its shim
/// in a session of its own, so that it outlives `mayflyd`; a test that is killed runs no `Drop`,
/// and its fake VMs would run for ever. The kernel closes the file however the process ends.
/// Taken before anything runs in that home, and kept as long as the world. Pinned by
/// `crates/mayfly-adapter-tart/tests/tart/shim.rs::should_end_the_fake_vm_when_the_holder_of_its_leash_is_killed`.
///
/// # Errors
/// Any I/O error of making or locking the file.
pub fn leash(tart_home: &Path) -> io::Result<File> {
    let file = File::create(tart_home.join(LEASH))?;
    file.lock()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_make_a_private_directory_when_asked() {
        // given: whatever umask the test runs under

        // when
        let dir = private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let mode = std::fs::metadata(dir.path())
            .unwrap_or_else(|e| panic!("{e}"))
            .permissions()
            .mode();

        // then
        assert_eq!(mode & 0o7777, 0o700);
    }
}
