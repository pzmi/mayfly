//! `setup <uid> <gid>`: what mayfly runs once in a base, as root, after it wrote the launcher there
//! (ADR 0097). The launcher itself stays root's; the directories it works in become the user's the
//! guest agent runs commands as. That user can be root or become it (ADR 0097 decision 1), so a job
//! can still replace the launcher of its own VM, which is deleted after that job.

use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;

use rustix::fs::{AtFlags, Gid, Mode, OFlags, Uid, fchmod, fchown, mkdirat, openat, statat};
use rustix::io::Errno;

use crate::guest::{Guest, HOME, RUNNER, STATE};
use crate::state::{EXIT, LAUNCHED, LOG};
use crate::{Failure, exit};

/// A user or group id as `id -u` prints it. The highest value means "leave it as it is" to the
/// system, so it is none.
fn id(text: &str) -> Option<u32> {
    let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let id = digits.then(|| text.parse().ok())??;
    (id != u32::MAX).then_some(id)
}

/// The directories above [`HOME`], from the guest's root.
const ABOVE: [&str; 3] = ["usr", "local", "var"];

/// Makes the runner's and the state directory and gives them, and the directory they are in, to
/// `uid` and `gid`. It can be run again. Every directory below the root is opened inside the one
/// before it and never through a link, so a link left there by someone else is an error, not a file
/// of root's given away. One it has to make gets its mode whatever the umask; one above them that was
/// there is left as it is. Pinned by
/// `tests/contract/install.rs::should_give_the_directories_to_the_user_when_set_up`,
/// `should_refuse_a_link_when_setting_up` and `should_let_the_user_in_when_the_umask_is_strict`.
///
/// A guest in which a runner was launched is no base: a clone of it would take the old runner's end
/// for its own. Pinned by
/// `tests/contract/install.rs::should_refuse_a_used_guest_when_setting_up`.
///
/// # Errors
/// [`exit::USAGE`] for a malformed id, before anything is made; [`exit::USED`] for a guest that
/// holds a marker, an exit or a log, before anything is given; [`exit::INTERNAL`] when a
/// directory cannot be made or given, which takes root for another user than one's own.
pub fn setup(guest: &Guest, uid: &str, gid: &str) -> Result<(), Failure> {
    let (Some(uid), Some(gid)) = (id(uid), id(gid)) else {
        return Err(Failure::new(
            exit::USAGE,
            "setup takes a numeric user and group id",
        ));
    };
    let failed = |e: Errno| Failure::io("the launcher's directories", &io::Error::from(e));
    let mut above = File::open(guest.root())
        .map(OwnedFd::from)
        .map_err(|e| Failure::io("the guest's root", &e))?;
    for name in ABOVE {
        above = directory(&above, name, 0o755).map_err(failed)?;
    }
    let home = directory(&above, HOME, 0o755).map_err(failed)?;
    let state = directory(&home, STATE, 0o700).map_err(failed)?;
    if let Some(name) = left_by_a_runner(&state).map_err(failed)? {
        return Err(Failure::new(
            exit::USED,
            format!(
                "a runner was launched in this guest before (its state holds `{name}`), so it cannot be a base; use an image made from a guest that ran no job"
            ),
        ));
    }
    let runner = directory(&home, RUNNER, 0o755).map_err(failed)?;
    give(&runner, uid, gid, 0o755).map_err(failed)?;
    give(&state, uid, gid, 0o700).map_err(failed)?;
    // last: from here on the user could change what is in it
    give(&home, uid, gid, 0o755).map_err(failed)
}

/// What an earlier launch left in the state directory, if anything.
fn left_by_a_runner(state: &OwnedFd) -> Result<Option<&'static str>, Errno> {
    for name in [LAUNCHED, EXIT, LOG] {
        match statat(state, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => return Ok(Some(name)),
            Err(Errno::NOENT) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// Opens the directory `name` in `parent`, made with exactly `mode` when it is not there.
fn directory(parent: &OwnedFd, name: &str, mode: u32) -> Result<OwnedFd, Errno> {
    let mode = Mode::from_bits_truncate(mode as _);
    let made = match mkdirat(parent, name, mode) {
        Ok(()) => true,
        Err(Errno::EXIST) => false,
        Err(e) => return Err(e),
    };
    let directory = openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if made {
        // whatever the umask made of it
        fchmod(&directory, mode)?;
    }
    Ok(directory)
}

fn give(directory: &OwnedFd, uid: u32, gid: u32, mode: u32) -> Result<(), Errno> {
    fchown(
        directory,
        Some(Uid::from_raw(uid)),
        Some(Gid::from_raw(gid)),
    )?;
    // whatever the umask made of it
    fchmod(directory, Mode::from_bits_truncate(mode as _))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_take_only_plain_numbers_when_reading_an_id() {
        // given
        let texts = ["0", "501", "4294967295", "4294967296", "+1", "-1", " 1", ""];

        // when
        let ids = texts.map(id);

        // then
        assert_eq!(
            ids,
            [Some(0), Some(501), None, None, None, None, None, None]
        );
    }
}
