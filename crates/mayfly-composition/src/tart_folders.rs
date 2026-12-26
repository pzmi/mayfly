//! What `status` and `doctor` say of the Tart folders (OPS-01C): a service that has used more
//! than one keeps managing the VMs in each, and a folder that is away, or a VM name in two,
//! holds work back. Written for someone who does not know how mayfly keeps them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mayfly_adapter_tart::{HomesReport, LeftAlone, Unread};

use crate::daemon::TartFolders;
use crate::operator::wire::TartFolderProblem;

/// The Tart folders of a run as its last look found them: what a VM that waits for one waits for
/// (CP-35).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Folders {
    /// The configured one, where new VMs are made.
    pub current: PathBuf,
    /// Whether the run uses more than one. The fields below are filled only then.
    pub several: bool,
    /// The folder each VM was last seen in.
    pub of_vm: BTreeMap<String, PathBuf>,
    /// The folders the last look could not read.
    pub unread: Vec<PathBuf>,
}

/// The folders of a run whose configured one is `current`; `run` is `None` when the data plane is in
/// another process, which says nothing of its folders.
pub(crate) fn folders(current: &Path, run: Option<&TartFolders>) -> Folders {
    let current = current.to_path_buf();
    run.map_or_else(
        || Folders {
            current: current.clone(),
            ..Folders::default()
        },
        |run| Folders {
            current: current.clone(),
            several: run.several(),
            of_vm: run.vm_folders(),
            unread: run.unread(),
        },
    )
}

/// The folders `vm` waits for, given that it waits for one: its own, or, when that one is read, those
/// that are not, since a clone, a start and a check need every folder read. One that is back since is
/// still the VM's own, until mayfly has tried again. Pinned by
/// `tests::should_name_the_folder_that_does_not_read_when_a_vm_waits_for_one`.
pub(crate) fn waited_for<'f>(folders: &'f Folders, vm: &str) -> Vec<&'f Path> {
    let own = folders.of_vm.get(vm);
    match own {
        Some(own) if folders.unread.contains(own) || folders.unread.is_empty() => vec![own],
        None if folders.unread.is_empty() => vec![&folders.current],
        _ => folders.unread.iter().map(PathBuf::as_path).collect(),
    }
}

/// The folders to name while some VM waits for one: the only one, or those the last look could not read.
pub(crate) fn away(folders: &Folders) -> &[PathBuf] {
    if folders.several {
        &folders.unread
    } else {
        std::slice::from_ref(&folders.current)
    }
}

fn show(folders: &[PathBuf]) -> String {
    folders
        .iter()
        .map(|folder| folder.display().to_string())
        .collect::<Vec<_>>()
        .join(" and ")
}

fn problem(folders: &[PathBuf], blocks: bool, message: String) -> TartFolderProblem {
    TartFolderProblem {
        folders: folders
            .iter()
            .map(|folder| folder.display().to_string())
            .collect(),
        blocks,
        note: false,
        message,
    }
}

fn unread(folder: &Path, why: Unread, started: bool) -> TartFolderProblem {
    let at = folder.display();
    let hung;
    let (what, way_out) = match why {
        Unread::Missing => (
            "the folder is not there",
            "Put the folder back, or connect the disk it is on.",
        ),
        Unread::Unreadable => (
            "the folder, or its file mayfly-home-id, cannot be read",
            "Check its permissions and the disk it is on.",
        ),
        Unread::OtherId => (
            "it is not the folder mayfly used: its file mayfly-home-id is missing or names \
             another folder",
            "Connect the disk the folder is on, or put the folder mayfly used back.",
        ),
        Unread::Unrecorded => (
            "mayfly ran there but recorded no id for it, so it cannot tell whether the folder at \
             this path is the one it used",
            "See what is there with `TART_HOME=<folder> tart list`.",
        ),
        Unread::Floor => (
            "mayfly cannot write its file mayfly-epoch-floor.json there",
            "Check that the disk is not full or read-only and that no other mayfly uses the \
             folder.",
        ),
        Unread::NoAnswer(within) => (
            {
                hung = format!("the folder did not answer within {} s", within.as_secs());
                hung.as_str()
            },
            "Check the disk or network share it is on, and reconnect it.",
        ),
        Unread::Busy(within) => (
            {
                hung = format!("mayfly could not look at it within {} s", within.as_secs());
                hung.as_str()
            },
            "mayfly looks again by itself; if this stays, check the disk it is on.",
        ),
        Unread::Slow(within) => (
            {
                hung = format!(
                    "its VMs could not all be described within {} s",
                    within.as_secs()
                );
                hung.as_str()
            },
            "mayfly looks again by itself; if this stays, check what keeps this Mac or that disk \
             busy.",
        ),
        Unread::Listing => (
            "the folder cannot be read: its `vms` folder does not open, or `tart list` fails",
            "Check that the disk is connected and that `TART_HOME=<folder> tart list` works for \
             the user mayfly runs as.",
        ),
    };
    // a folder with no recorded id is never read, so nothing here may promise that it will be
    let unrecorded = matches!(why, Unread::Unrecorded);
    let blocked = if unrecorded {
        "While it is listed"
    } else {
        "Until it can be read"
    };
    let deleting = match (started, unrecorded) {
        (true, _) => "Finished VMs in the other folders are still deleted.",
        (false, false) => {
            "mayfly started while this was so, so it deletes no VM either until the folder can be \
             read."
        }
        (false, true) => "mayfly started while this was so, so it deletes no VM either.",
    };
    // a folder with no recorded id cannot be named to the command
    let gone = if unrecorded {
        ""
    } else {
        " If the folder is gone for good, `mayfly service install --replace --leave-vms` gives \
         it up: that cannot be undone."
    };
    problem(
        &[folder.to_path_buf()],
        true,
        format!(
            "mayfly cannot read the Tart folder {at}: {what}. It may hold VMs mayfly made. \
             {blocked} no new job starts. {deleting} {way_out}{gone}"
        ),
    )
}

/// A former folder the history forgot, told by the record of bases it left.
fn forgotten_folder(record: &Path, id: &str) -> TartFolderProblem {
    problem(
        &[record.to_path_buf()],
        true,
        format!(
            "{} is the record of a Tart folder that mayfly no longer knows where to find, the \
             one whose mayfly-home-id holds {id}: its records of the folders it used were lost \
             or removed. VMs mayfly made may still be \
             there, so no new job starts. Put that folder back in `[provider] tart_home`, start \
             mayfly once, then change it again. If the folder is gone for good, \
             `mayfly service install --replace --leave-vms` gives it up: that cannot be undone.",
            record.display()
        ),
    )
}

/// VMs given up with `folder` that are still in it: mayfly never acts on them, and they may run
/// and use memory. It holds no job back. Pinned by
/// `tests::should_say_how_to_delete_them_when_given_up_vms_are_still_there`.
pub(crate) fn left_there(folder: &Path, names: &[String]) -> TartFolderProblem {
    let at = folder.display();
    let quoted = crate::trusted_file::shell_quoted(folder);
    problem(
        &[folder.to_path_buf()],
        false,
        format!(
            "VMs given up with a Tart folder are still in {at}: {}. mayfly never acts on them, \
             and they may be running. Stop and delete each with `TART_HOME={quoted} tart stop <name>` \
             and `TART_HOME={quoted} tart delete <name>`.",
            names.join(", ")
        ),
    )
}

/// A folder given up that is no home of this run. It holds no job back and asks nothing of
/// anyone, there again or not (the disk may stay plugged in), so it is a note. Given-up VMs seen
/// in it are [`left_there`]'s, which warns. Pinned by
/// `tests::should_only_note_it_when_a_given_up_folder_is_away` and
/// `tests::should_only_note_it_when_a_given_up_folder_is_there_again`.
pub(crate) fn given_up(folder: &LeftAlone) -> TartFolderProblem {
    let nowhere = folder.path.as_os_str().is_empty();
    let at = folder.path.display();
    let quoted = crate::trusted_file::shell_quoted(&folder.path);
    let vms = match folder.names.join(", ") {
        none if none.is_empty() => "none".to_owned(),
        names => names,
    };
    let when = folder.since_ms.map_or_else(String::new, |ms| {
        format!(" on {}", crate::logging::timestamp(ms))
    });
    let way_back = if folder.back {
        "It is there again: set `tart_home` to it to use it again."
    } else {
        "To use it again, put it back there and set `tart_home` to it."
    };
    if nowhere {
        return TartFolderProblem {
            note: true,
            ..problem(
                &[],
                false,
                format!(
                    "A Tart folder that only its id {} names was given up with `--leave-vms`\
                     {when}. VMs given up with it: {vms}. Delete one that is left with \
                     `TART_HOME=<that folder> tart delete <name>`.",
                    folder.id
                ),
            )
        };
    }
    TartFolderProblem {
        note: true,
        ..problem(
            std::slice::from_ref(&folder.path),
            false,
            format!(
                "The Tart folder {at} was given up with `--leave-vms`{when}: mayfly does not \
                 look into it. {way_back} VMs given up with it: {vms}. Delete one that is left \
                 with `TART_HOME={quoted} tart delete <name>`."
            ),
        )
    }
}

/// The problems of `report`, and of the folders `unknown` that can be told nothing of.
/// `forgotten` are the base records listed in the report as folders that cannot be read.
/// `started` says that this run finished starting. Pinned by
/// `tests::should_tell_why_when_a_folder_hangs_is_not_there_or_cannot_be_read`,
/// `tests::should_say_what_goes_on_only_when_the_run_has_finished_starting` and
/// `tests::should_name_both_folders_and_the_copy_when_a_name_is_in_two_with_one_id`.
pub(crate) fn problems(
    report: &HomesReport,
    unknown: &[PathBuf],
    forgotten: &[(PathBuf, String)],
    started: bool,
) -> Vec<TartFolderProblem> {
    let mut found: Vec<TartFolderProblem> = report
        .unread
        .iter()
        .map(
            |(folder, why)| match forgotten.iter().find(|(record, _)| record == folder) {
                Some((_, id)) => forgotten_folder(folder, id),
                None => unread(folder, *why, started),
            },
        )
        .collect();
    let same = |folders: &[PathBuf]| report.same_id.iter().any(|(_, ids)| ids == folders);
    found.extend(report.doubled.iter().map(|(name, folders)| {
        let copied = if same(folders) {
            " The two folders also have the same mayfly-home-id, so one looks like a copy of the \
             other."
        } else {
            ""
        };
        problem(
            folders,
            true,
            format!(
                "the VM {name} is in two Tart folders: {}.{copied} mayfly cannot tell which is \
                 meant, so it touches neither and starts no new job. Delete the copy you do not \
                 need with `TART_HOME=<folder> tart delete {name}`; if one is running, keep that \
                 one.",
                show(folders)
            ),
        )
    }));
    found.extend(
        report
            .same_id
            .iter()
            .filter(|(_, folders)| !report.doubled.iter().any(|(_, twice)| twice == folders))
            .map(|(id, folders)| {
                problem(
                    folders,
                    false,
                    format!(
                        "the Tart folders {} have the same id {id} in mayfly-home-id, so one \
                         looks like a copy of the other. mayfly uses both. Do not delete either \
                         while mayfly still lists it, or it will count as a folder that is away.",
                        show(folders)
                    ),
                )
            }),
    );
    found.extend(unknown.iter().map(|folder| {
        problem(
            std::slice::from_ref(folder),
            false,
            format!(
                "mayfly used the Tart folder {0} before but recorded no id for it, so it does not \
                 manage VMs left there, and may record them as gone. See them with \
                 `TART_HOME={0} tart list`. If you renamed or removed that folder, this can be \
                 ignored: it holds no new job back.",
                folder.display()
            ),
        )
    }));
    found
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn should_name_the_folder_that_does_not_read_when_a_vm_waits_for_one() {
        // given: one VM seen in each of three folders
        let of_vm: BTreeMap<_, _> = [("mf-1", "/now"), ("mf-2", "/old"), ("mf-3", "/older")]
            .map(|(vm, folder)| (vm.to_owned(), PathBuf::from(folder)))
            .into();
        let of = |unread: &[&str]| Folders {
            current: "/now".into(),
            several: true,
            of_vm: of_vm.clone(),
            unread: unread.iter().map(PathBuf::from).collect(),
        };
        let alone = Folders {
            current: "/now".into(),
            ..Folders::default()
        };

        // when: the older two are away, then all are back; and a run with one folder
        let [away_now, back] = [of(&["/old", "/older"]), of(&[])];
        let named = |folders: &Folders| {
            ["mf-1", "mf-2", "mf-new"].map(|vm| {
                waited_for(folders, vm)
                    .iter()
                    .map(|folder| folder.display().to_string())
                    .collect::<Vec<_>>()
            })
        };

        // then
        assert_eq!(
            named(&away_now),
            [vec!["/old", "/older"], vec!["/old"], vec!["/old", "/older"]]
        );
        assert_eq!(named(&back), [vec!["/now"], vec!["/old"], vec!["/now"]]);
        assert_eq!(named(&alone), [vec!["/now"], vec!["/now"], vec!["/now"]]);
        assert_eq!(away(&away_now), ["/old", "/older"].map(PathBuf::from));
        assert!(away(&back).is_empty());
        assert_eq!(away(&alone), [PathBuf::from("/now")]);
    }

    #[test]
    fn should_say_what_goes_on_only_when_the_run_has_finished_starting() {
        // given
        let report = HomesReport {
            unread: vec![(PathBuf::from("/old"), Unread::Missing)],
            ..HomesReport::default()
        };

        // when
        let [running, starting] =
            [true, false].map(|started| problems(&report, &[], &[], started).remove(0));

        // then
        assert!(running.blocks && starting.blocks);
        assert!(running.message.contains("/old") && running.message.contains("still deleted"));
        assert!(starting.message.contains("deletes no VM"));
    }

    #[test]
    fn should_tell_why_when_a_folder_hangs_is_not_there_or_cannot_be_read() {
        // given
        let said = |why| {
            let report = HomesReport {
                unread: vec![(PathBuf::from("/old"), why)],
                ..HomesReport::default()
            };
            problems(&report, &[], &[], true).remove(0).message
        };

        // when
        let [hung, gone, unreadable] = [
            Unread::NoAnswer(Duration::from_secs(10)),
            Unread::Missing,
            Unread::Listing,
        ]
        .map(said);

        // then
        assert!(hung.contains("did not answer within 10 s"), "{hung}");
        assert!(gone.contains("is not there"), "{gone}");
        assert!(unreadable.contains("cannot be read"), "{unreadable}");
    }

    #[test]
    fn should_name_both_folders_and_the_copy_when_a_name_is_in_two_with_one_id() {
        // given
        let both = vec![PathBuf::from("/a"), PathBuf::from("/b")];
        let report = HomesReport {
            doubled: vec![("mf-x".to_owned(), both.clone())],
            same_id: vec![("abc".to_owned(), both)],
            ..HomesReport::default()
        };

        // when
        let found = problems(&report, &[], &[], true);

        // then: one problem, not one for the name and one for the id
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].folders, ["/a", "/b"]);
        assert!(found[0].message.contains("same mayfly-home-id"));
        assert!(found[0].message.contains("tart delete mf-x"));
    }

    #[test]
    fn should_say_how_to_delete_them_when_given_up_vms_are_still_there() {
        // given
        let names = ["mf-a".to_owned()];

        // when
        let found = left_there(Path::new("/old"), &names);

        // then
        assert!(!found.blocks);
        assert!(found.message.contains("mf-a"), "{}", found.message);
        assert!(
            found
                .message
                .contains("TART_HOME='/old' tart delete <name>"),
            "{}",
            found.message
        );
    }

    fn left(back: bool) -> LeftAlone {
        LeftAlone {
            id: "a".repeat(32),
            path: "/my disk/tart".into(),
            names: vec!["mf-a".to_owned()],
            since_ms: Some(86_400_000),
            back,
        }
    }

    #[test]
    fn should_only_note_it_when_a_given_up_folder_is_away() {
        // given
        let folder = left(false);

        // when
        let found = given_up(&folder);

        // then
        assert!(!found.blocks && found.note);
        for part in [
            "on 1970-01-02T00:00:00.000Z",
            "does not look into it",
            "mf-a",
            "TART_HOME='/my disk/tart' tart delete <name>",
            "set `tart_home` to it",
        ] {
            assert!(found.message.contains(part), "{part}: {}", found.message);
        }
    }

    #[test]
    fn should_note_it_by_its_id_when_a_given_up_folder_has_no_path() {
        // given
        let folder = LeftAlone {
            path: PathBuf::new(),
            ..left(false)
        };

        // when
        let found = given_up(&folder);

        // then
        assert!(found.note && found.folders.is_empty());
        for part in [&folder.id[..], "mf-a", "<that folder>"] {
            assert!(found.message.contains(part), "{part}: {}", found.message);
        }
    }

    #[test]
    fn should_only_note_it_when_a_given_up_folder_is_there_again() {
        // given
        let folder = left(true);

        // when
        let found = given_up(&folder);

        // then
        assert!(!found.blocks && found.note);
        assert!(
            found.message.contains("is there again"),
            "{}",
            found.message
        );
    }
}
