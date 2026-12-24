//! Who could have written a file mayfly acts on (ADR 0091 decision 8): the configuration, the
//! image manifests and the launchers for the guests ([`judge_installed`]) are judged by one rule, on
//! the file that is then read.
//!
//! The rule: the file is owned by root or by the user mayfly runs as, and neither its group nor
//! others may write it. An owner can change a file whatever its mode says, so both are judged.
//! The folders above are not part of the rule: [`unsafe_folders`] names them for `mayfly doctor`,
//! which warns.
//!
//! Not judged, each a limitation in `doc/security.md`: an ACL or an extended attribute, and a
//! change after the file was read. What is not a regular file is refused ([`open`]); opening a
//! FIFO still waits for a writer, a limitation there too.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use mayfly_adapter_tart::verify::{UnsafeLayout, check_path};

const GROUP_OTHER_WRITE: u32 = 0o022;
const STICKY: u32 = 0o1000;

/// Why a file is not to be acted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// It belongs to neither root nor the user mayfly runs as.
    OwnedByOther {
        /// The opened file's owner.
        owner: u32,
        /// The user mayfly runs as.
        euid: u32,
    },
    /// Its group or others may write it.
    Writable {
        /// The opened file's permission bits.
        mode: u32,
        /// Whether the file is not the current user's, who then needs `sudo` to change it.
        sudo: bool,
    },
}

impl Fault {
    /// What is wrong with the file at `path`; `stake` is what a writer of it would choose.
    #[must_use]
    pub fn problem(&self, path: &Path, stake: &str) -> String {
        let path = path.display();
        match self {
            Self::OwnedByOther { owner, euid } => format!(
                "{path} is owned by uid {owner}, neither root nor uid {euid}, the user mayfly runs \
                 as: its owner can change it, and whoever can write it {stake}"
            ),
            Self::Writable { mode, .. } => format!(
                "{path} is writable by group or others (mode {mode:04o}): whoever can write it \
                 {stake}"
            ),
        }
    }

    /// The command that fixes this fault and nothing else, the path quoted for a shell and kept
    /// from reading as an option. Both `chown` and `chmod` follow a symlink, to the file that was
    /// judged. Pinned by `tests::should_give_the_quoted_command_when_a_file_is_at_fault`.
    #[must_use]
    pub fn fix(&self, path: &Path) -> String {
        let path = shell_quoted(path);
        match self {
            Self::OwnedByOther { euid, .. } => format!("sudo chown {euid} {path}"),
            Self::Writable { sudo: false, .. } => format!("chmod go-w {path}"),
            Self::Writable { sudo: true, .. } => format!("sudo chmod go-w {path}"),
        }
    }
}

/// `path` as one word of a POSIX shell, so that a command naming it can be pasted. Pinned by
/// `tests::should_give_the_quoted_command_when_a_file_is_at_fault`.
#[must_use]
pub fn shell_quoted(path: &Path) -> String {
    let mut path = path.display().to_string().replace('\'', r"'\''");
    if path.starts_with('-') {
        path.insert_str(0, "./");
    }
    format!("'{path}'")
}

/// The rule, on a file's owner and mode and the user mayfly runs as. The owner is judged first:
/// while someone else owns the file, its mode is theirs to change. Pinned by
/// `tests::should_judge_the_owner_and_the_mode_when_given_a_files_facts`.
#[must_use]
pub const fn judge(owner: u32, mode: u32, euid: u32) -> Option<Fault> {
    if owner != 0 && owner != euid {
        return Some(Fault::OwnedByOther { owner, euid });
    }
    if mode & GROUP_OTHER_WRITE != 0 {
        return Some(Fault::Writable {
            mode: mode & 0o7777,
            sudo: owner != euid,
        });
    }
    None
}

/// [`judge`] for a file of an installation, which may also belong to `installer`, the owner of the
/// installed program: the program may be another user's than the one it runs as, and that user can
/// replace it. Pinned by `tests::should_accept_the_installers_own_files_when_an_installation_is_judged`.
#[must_use]
pub const fn judge_installed(owner: u32, mode: u32, euid: u32, installer: u32) -> Option<Fault> {
    if owner != installer {
        return judge(owner, mode, euid);
    }
    if mode & GROUP_OTHER_WRITE == 0 {
        return None;
    }
    Some(Fault::Writable {
        mode: mode & 0o7777,
        sudo: owner != euid,
    })
}

/// The user this process runs as.
#[must_use]
pub fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Opens the file at `path`, following a symlink, and judges the opened file (`fstat`) for a
/// mayfly run as `euid`. The caller reads the returned handle, so what was judged is what is
/// parsed, whatever is at `path` by then. Pinned by
/// `tests::should_judge_the_open_file_when_another_has_taken_its_path`.
///
/// What is not a regular file is an error rather than a fault, so no command is suggested for
/// it (a directory such as `/tmp` is writable by others on purpose). The open itself still waits
/// on a FIFO. Pinned by
/// `tests/config.rs::should_suggest_no_command_when_the_config_is_not_a_regular_file`.
///
/// # Errors
/// The open or the `fstat` failing, or what was opened not being a regular file.
pub fn open(path: &Path, euid: u32) -> io::Result<(File, Option<Fault>)> {
    let file = File::open(path)?;
    let fault = judge_open(&file, |owner, mode| judge(owner, mode, euid))?;
    Ok((file, fault))
}

/// [`open`] for a file of an installation, by [`judge_installed`]'s rule.
///
/// # Errors
/// As [`open`].
pub fn open_installed(path: &Path, euid: u32, installer: u32) -> io::Result<(File, Option<Fault>)> {
    let file = File::open(path)?;
    let rule = |owner, mode| judge_installed(owner, mode, euid, installer);
    let fault = judge_open(&file, rule)?;
    Ok((file, fault))
}

fn judge_open(file: &File, rule: impl Fn(u32, u32) -> Option<Fault>) -> io::Result<Option<Fault>> {
    let facts = file.metadata()?;
    if !facts.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(rule(facts.uid(), facts.mode()))
}

/// What is wrong with the folders above the files at `paths`, for the user this process runs as,
/// one line per finding: [`check_path`]'s rule (ADR 0087: every folder is root's or this user's,
/// and not writable by group or others unless sticky) applied to each path as given and, when it
/// leads elsewhere, to the file it resolves to. A line says whether the folder is another user's
/// or writable by group or others, and a folder or link reached by two spellings is named once.
/// A link at a path must itself be root's or this user's, since its owner can repoint it even in
/// a sticky folder. Only the first unsafe folder of each of the two chains is named, and the
/// folders of a link between two other links are not looked at. A path with `..`, or through a
/// link [`check_path`] does not follow, is said not to be fully judged. A file that is missing
/// has nothing to say here. Pinned by
/// `tests::should_name_the_folder_when_others_can_write_above_the_file`,
/// `tests::should_name_the_folders_of_both_chains_when_the_file_is_a_symlink`,
/// `tests::should_name_a_folder_once_when_a_trusted_link_leads_to_it`,
/// `tests::should_name_the_owner_when_a_third_user_owns_a_link`,
/// `tests::should_say_it_could_not_judge_all_when_a_path_steps_back` and
/// `tests::should_name_nothing_when_the_folder_above_is_sticky_or_private`.
#[must_use]
pub fn unsafe_folders<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<String> {
    let euid = effective_uid();
    let mut found = Findings::default();
    for path in paths {
        judge_folders(path, euid, &mut found);
    }
    found.lines
}

/// The lines so far, and which files they are about, so that one is named once however it was
/// reached.
#[derive(Default)]
struct Findings {
    named: BTreeSet<(u64, u64)>,
    lines: Vec<String>,
}

impl Findings {
    fn add(&mut self, about: Option<fs::Metadata>, line: String) {
        if about.is_some_and(|m| !self.named.insert((m.dev(), m.ino()))) {
            return;
        }
        if !self.lines.contains(&line) {
            self.lines.push(line);
        }
    }
}

fn judge_folders(path: &Path, euid: u32, found: &mut Findings) {
    let Ok(given) = std::path::absolute(path) else {
        found.add(None, unjudged(path));
        return;
    };
    let link = fs::symlink_metadata(&given)
        .ok()
        .filter(|m| m.file_type().is_symlink());
    if let Some(line) = link_finding(&given, euid) {
        found.add(link.clone(), line);
    }
    let resolved = fs::canonicalize(&given).ok().filter(|r| *r != given);
    for chain in std::iter::once(&given).chain(resolved.as_ref()) {
        match check_path(chain) {
            Ok(()) => {}
            // the file's own link: judged above, and its target is the second chain
            Err(UnsafeLayout::Symlink(at)) if at == *chain && link.is_some() => {}
            Err(UnsafeLayout::UnsafeAncestor(folder)) => {
                let about = fs::metadata(&folder).ok();
                let line = about
                    .as_ref()
                    .and_then(|m| folder_finding(&folder, m.uid(), m.mode(), euid));
                found.add(about, line.unwrap_or_else(|| unjudged(chain)));
            }
            Err(UnsafeLayout::Symlink(at)) => match link_finding(&at, euid) {
                Some(line) => found.add(fs::symlink_metadata(&at).ok(), line),
                None => found.add(None, unjudged(chain)),
            },
            Err(_) => found.add(None, unjudged(chain)),
        }
    }
}

fn unjudged(path: &Path) -> String {
    format!(
        "{}: its folders could not all be judged (a `..`, or a link the check does not follow)",
        path.display()
    )
}

/// The line for a link at `at` that neither root nor `euid` owns.
fn link_finding(at: &Path, euid: u32) -> Option<String> {
    let link = fs::symlink_metadata(at).ok()?;
    let owner = link.uid();
    (link.file_type().is_symlink() && owner != 0 && owner != euid).then(|| {
        format!(
            "{}: a symlink owned by uid {owner}, neither root nor uid {euid}, who can point it \
             elsewhere (judged for uid {euid}, the user doctor runs as)",
            at.display()
        )
    })
}

/// The line for a folder of `owner` and `mode`: another user's, whose mode is then theirs to
/// change, or one group or others may write.
fn folder_finding(folder: &Path, owner: u32, mode: u32, euid: u32) -> Option<String> {
    let folder = folder.display();
    let writable = mode & GROUP_OTHER_WRITE != 0 && mode & STICKY == 0;
    let bits = mode & 0o7777;
    if owner != 0 && owner != euid {
        let too = if writable {
            format!("; group or others can write to this folder too (mode {bits:04o})")
        } else {
            String::new()
        };
        return Some(format!(
            "{folder}: this folder belongs to uid {owner}, neither root nor uid {euid}, so its \
             owner can swap what is under it{too} (judged for uid {euid}, the user doctor runs as)"
        ));
    }
    writable.then(|| {
        format!(
            "{folder}: group or others can write to this folder (mode {bits:04o}), so can swap \
             what is under it"
        )
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use std::path::PathBuf;

    use super::*;

    fn or_panic<T, E: std::fmt::Display>(result: Result<T, E>) -> T {
        result.unwrap_or_else(|e| panic!("{e}"))
    }

    fn set_mode(path: &Path, mode: u32) {
        or_panic(fs::set_permissions(path, fs::Permissions::from_mode(mode)));
    }

    /// A private directory by its resolved path, so that the machine's own links (macOS's
    /// `/tmp`) are not part of what a test sees.
    fn private_dir() -> (tempfile::TempDir, PathBuf) {
        let dir = or_panic(mayfly_testkit_shared::world::private_tempdir());
        set_mode(dir.path(), 0o700);
        let real = or_panic(fs::canonicalize(dir.path()));
        (dir, real)
    }

    /// `folder` of `mode` under `dir`, holding a file.
    fn file_in(dir: &Path, folder: &str, mode: u32) -> (PathBuf, PathBuf) {
        let folder = dir.join(folder);
        or_panic(fs::create_dir(&folder));
        let file = folder.join("config.toml");
        or_panic(fs::write(&file, ""));
        set_mode(&folder, mode);
        (folder, file)
    }

    #[test]
    fn should_judge_the_owner_and_the_mode_when_given_a_files_facts() {
        // given: a mayfly run as uid 501
        let mayfly = 501;

        // when
        let judged = |owner, mode| judge(owner, mode, mayfly);

        // then: root's and its own files are accepted unless group or others may write them
        for owner in [0, mayfly] {
            for mode in [0o100_644, 0o100_600, 0o100_400, 0o100_755] {
                assert_eq!(judged(owner, mode), None, "{owner} {mode:o}");
            }
            for (mode, bits) in [(0o100_664, 0o664), (0o100_646, 0o646), (0o102_620, 0o2620)] {
                assert_eq!(
                    judged(owner, mode),
                    Some(Fault::Writable {
                        mode: bits,
                        sudo: owner != mayfly,
                    })
                );
            }
        }
        // then: anyone else's is refused whatever its mode, the owner named first
        for mode in [0o100_600, 0o100_666] {
            let fault = Fault::OwnedByOther {
                owner: 502,
                euid: mayfly,
            };
            assert_eq!(judged(502, mode), Some(fault));
        }
        assert_eq!(
            judge(mayfly, 0o100_600, 0),
            Some(Fault::OwnedByOther {
                owner: mayfly,
                euid: 0
            })
        );
    }

    #[test]
    fn should_accept_the_installers_own_files_when_an_installation_is_judged() {
        // given: a mayfly run as uid 501, its program installed by uid 502
        let judged = |owner, mode| judge_installed(owner, mode, 501, 502);

        // when
        let accepted = [0, 501, 502].map(|owner| judged(owner, 0o100_644));
        let writable = judged(502, 0o100_664);
        let another = judged(503, 0o100_644);

        // then
        assert_eq!(accepted, [None; 3]);
        let mode = 0o664;
        assert_eq!(writable, Some(Fault::Writable { mode, sudo: true }));
        let (owner, euid) = (503, 501);
        assert_eq!(another, Some(Fault::OwnedByOther { owner, euid }));
    }

    #[test]
    fn should_give_the_quoted_command_when_a_file_is_at_fault() {
        // given: a path with a space and a quote
        let path = Path::new("/etc/may fly/o'hara.toml");

        // when
        let owned = Fault::OwnedByOther {
            owner: 502,
            euid: 501,
        }
        .fix(path);
        let [own, roots] =
            [false, true].map(|sudo| Fault::Writable { mode: 0o664, sudo }.fix(path));
        let dashed = Fault::Writable {
            mode: 0o664,
            sudo: false,
        }
        .fix(Path::new("-c.toml"));

        // then
        assert_eq!(owned, r"sudo chown 501 '/etc/may fly/o'\''hara.toml'");
        assert_eq!(own, r"chmod go-w '/etc/may fly/o'\''hara.toml'");
        assert_eq!(roots, r"sudo chmod go-w '/etc/may fly/o'\''hara.toml'");
        assert_eq!(dashed, "chmod go-w './-c.toml'");
    }

    #[test]
    fn should_judge_the_open_file_when_another_has_taken_its_path() {
        // given: a group-writable file, opened, then a private one renamed over its path
        let (_keep, dir) = private_dir();
        let [path, other] = ["mac.toml", "other.toml"].map(|name| dir.join(name));
        for (file, mode) in [(&path, 0o664), (&other, 0o600)] {
            or_panic(fs::write(file, ""));
            set_mode(file, mode);
        }
        let opened = or_panic(File::open(&path));
        or_panic(fs::rename(&other, &path));

        // when
        let judged = or_panic(judge_open(&opened, |owner, mode| {
            judge(owner, mode, effective_uid())
        }));

        // then
        assert_eq!(
            judged,
            Some(Fault::Writable {
                mode: 0o664,
                sudo: false
            })
        );
    }

    fn folders_of(path: &Path) -> Vec<String> {
        unsafe_folders([path])
    }

    fn writable_folder(folder: &Path, mode: u32) -> String {
        format!(
            "{}: group or others can write to this folder (mode {mode:04o}), so can swap what is \
             under it",
            folder.display()
        )
    }

    #[test]
    fn should_name_the_folder_when_others_can_write_above_the_file() {
        for mode in [0o770, 0o707] {
            // given
            let (_keep, dir) = private_dir();
            let (folder, file) = file_in(&dir, "shared", mode);

            // when
            let found = folders_of(&file);

            // then
            assert_eq!(found, vec![writable_folder(&folder, mode)]);
        }
    }

    #[test]
    fn should_name_nothing_when_the_folder_above_is_sticky_or_private() {
        for mode in [0o1777, 0o755, 0o700] {
            // given
            let (_keep, dir) = private_dir();
            let (_, file) = file_in(&dir, "folder", mode);

            // when
            let found = folders_of(&file);

            // then
            assert_eq!(found, Vec::<String>::new(), "{mode:o}");
        }
        // and a file that is missing has no folder to blame
        let (_keep, dir) = private_dir();
        assert_eq!(folders_of(&dir.join("absent")), Vec::<String>::new());
    }

    #[test]
    fn should_say_it_could_not_judge_all_when_a_path_steps_back() {
        // given: a link in a folder anyone may write, which `..` walks back out of
        let (_keep, dir) = private_dir();
        let _ = file_in(&dir, "private", 0o700);
        let shared = dir.join("shared");
        or_panic(fs::create_dir_all(dir.join("real/inner")));
        set_mode(&dir.join("real"), 0o755);
        or_panic(fs::write(dir.join("real/config.toml"), ""));
        or_panic(fs::create_dir(&shared));
        or_panic(symlink(dir.join("real/inner"), shared.join("l")));
        set_mode(&shared, 0o777);
        let path = shared.join("l/../config.toml");

        // when
        let found = folders_of(&path);

        // then
        assert_eq!(found, vec![unjudged(&path)]);
    }

    #[test]
    fn should_name_a_folder_once_when_a_trusted_link_leads_to_it() {
        // given: this user's own link above a folder the group may write
        let (_keep, dir) = private_dir();
        let real = dir.join("real");
        or_panic(fs::create_dir(&real));
        set_mode(&real, 0o755);
        let (_, file) = file_in(&real, "shared", 0o770);
        let alias = dir.join("alias");
        or_panic(symlink(&real, &alias));
        let through = alias.join("shared/config.toml");

        // when: by the link alone, then by the link and by the real path
        let one = folders_of(&through);
        let both = unsafe_folders([through.as_path(), file.as_path()]);

        // then
        let expected = vec![writable_folder(&alias.join("shared"), 0o770)];
        assert_eq!((one, both), (expected.clone(), expected));
    }

    #[test]
    fn should_tell_the_owner_from_the_mode_when_a_folder_is_unsafe() {
        // given: a mayfly run as uid 501
        let folder = Path::new("/f");

        // when
        let judged = |owner, mode| folder_finding(folder, owner, mode, 501);

        // then
        let owned = "/f: this folder belongs to uid 502, neither root nor uid 501, so its owner \
                     can swap what is under it";
        let by = " (judged for uid 501, the user doctor runs as)";
        assert_eq!(judged(502, 0o40_755), Some(format!("{owned}{by}")));
        assert_eq!(judged(502, 0o41_777), Some(format!("{owned}{by}")));
        assert_eq!(
            judged(502, 0o40_775),
            Some(format!(
                "{owned}; group or others can write to this folder too (mode 0775){by}"
            ))
        );
        for owner in [0, 501] {
            assert_eq!(
                judged(owner, 0o40_775),
                Some(writable_folder(folder, 0o775))
            );
            assert_eq!(judged(owner, 0o41_777), None);
            assert_eq!(judged(owner, 0o40_755), None);
        }
    }

    #[test]
    fn should_name_the_owner_when_a_third_user_owns_a_link() {
        // given: a link to a file and a link to a folder, both in a private folder; only root can
        // give a link away, anyone else asks as a user that does not own them
        let (_keep, dir) = private_dir();
        let (folder, file) = file_in(&dir, "private", 0o700);
        let [to_file, to_folder] = ["link.toml", "folder"].map(|name| dir.join(name));
        or_panic(symlink(&file, &to_file));
        or_panic(symlink(&folder, &to_folder));
        let me = effective_uid();
        let (owner, mayfly) = if me == 0 {
            for link in [&to_file, &to_folder] {
                or_panic(std::os::unix::fs::lchown(link, Some(65534), None));
            }
            (65534, 0)
        } else {
            (me, me + 1)
        };

        // when
        let lines = [&to_file, &to_folder].map(|link| link_finding(link, mayfly));

        // then
        let expected = [&to_file, &to_folder].map(|link| {
            Some(format!(
                "{}: a symlink owned by uid {owner}, neither root nor uid {mayfly}, who can point \
                 it elsewhere (judged for uid {mayfly}, the user doctor runs as)",
                link.display()
            ))
        });
        assert_eq!(lines, expected);
        // the walk itself asks the process's own user, so only root's run reaches these lines
        if me == 0 {
            let through = folders_of(&to_folder.join("config.toml"));
            assert_eq!(
                folders_of(&to_file),
                [expected[0].clone()].map(Option::unwrap_or_default)
            );
            assert_eq!(
                through,
                [expected[1].clone()].map(Option::unwrap_or_default)
            );
        }
    }

    #[test]
    fn should_name_the_folders_of_both_chains_when_the_file_is_a_symlink() {
        // given: a link in one shared folder to a file in another, and a link between private ones
        let (_keep, dir) = private_dir();
        let (target_folder, target) = file_in(&dir, "target", 0o770);
        let link_folder = dir.join("links");
        or_panic(fs::create_dir(&link_folder));
        let link = link_folder.join("config.toml");
        or_panic(symlink(&target, &link));
        set_mode(&link_folder, 0o770);
        let (_, private) = file_in(&dir, "private", 0o700);
        let private_link = dir.join("to-private.toml");
        or_panic(symlink(&private, &private_link));

        // when
        let found = folders_of(&link);

        // then
        let named: Vec<bool> = [&link_folder, &target_folder]
            .map(|folder| {
                let prefix = format!("{}: group or others can write", folder.display());
                found.iter().any(|line| line.starts_with(&prefix))
            })
            .to_vec();
        assert_eq!((found.len(), named), (2, vec![true, true]), "{found:?}");
        assert_eq!(folders_of(&private_link), Vec::<String>::new());
    }
}
