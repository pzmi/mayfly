# Runbook

What an operator does when mayfly refuses or reports something. OPS-04 writes the rest (see its
card); until then this file holds the entries of the tasks that needed one.

## Running `mayflyd`: in a terminal, or as a service

**In a terminal** (to try mayfly, or to debug): `mayflyd --config <config>`, with `tart` on `PATH`,
the `mayfly` binary beside `mayflyd` and the archive's `libexec` folder beside their `bin`. For one
built from source, `cargo xtask guest-launchers` makes that folder. The log is stderr. Ctrl-C stops gracefully: it waits
up to `[shutdown] busy_wait` for running jobs; a second Ctrl-C warns, a third stops at once. Closing the
terminal or logging out ends it.

**As a service** (macOS only; ADR 0031, ADR 0095): a LaunchAgent of one user, who must be logged
in at the screen (auto-login for an unattended host).

<!-- Pinned by crates/mayfly-composition/tests/service.rs (each claim about install and
     uninstall), crates/mayfly-cli/src/lib.rs
     tests::should_exit_0_under_launchd_when_a_restart_cannot_mend_the_refusal and the golden
     plist. What launchd itself does is not tested: there is no Mac in CI. -->

1. Use a `keychain:`, `file:` or `exec:` reference for the App key: the service has no `env:`.
2. As that user, not through `sudo`: `mayfly --config <config> service install`. It prints the
   state directory, by default the one a terminal run uses
   (`~/Library/Application Support/mayfly`), and whether a `mayflyd` was seen running. It refuses
   what it can tell `mayflyd` would refuse, and writes over nothing it did not write. Stop a
   `mayflyd` started by hand first. With a very long home directory the default operator socket
   moves below `TMPDIR`, which launchd need not share: install refuses that, and you name a
   short `state_dir`.
3. `mayfly --config <config> doctor`. Run over SSH it does not prove that the service's login
   session reaches the Keychain.

**Stop** with `launchctl bootout gui/$(id -u)/io.github.pzmi.mayfly` (until the next login), or
`launchctl kill SIGTERM` on the same target. launchd's stop never waits for a job: a running
job's VM keeps running, unmanaged, until `mayflyd` runs again, which adopts it. To let jobs
finish first, run `mayfly host drain` and wait for `mayfly vm list` to be empty (after an edit of
`state_dir`, add `--socket '<the old state_dir>/mayfly.sock'` to both; a quarantined VM stays
listed until `mayfly quarantine resolve <attempt> --delete|--release`, see `mayfly quarantine
list`; one resolved with `--keep` stays listed, and so can one that vanished); **afterwards run
`mayfly host resume`**, or the host takes no new job. Logging out or shutting the Mac down ends
the VMs with their jobs.

**Start again**, or apply a changed configuration: after a `bootout`, run `service install`
again. A job that is loaded and not running is started by
`launchctl kickstart gui/$(id -u)/io.github.pzmi.mayfly`.

**The service is installed and `mayflyd` is not running.** Nothing alerts you. `mayfly doctor`
names the log, `~/Library/Logs/mayfly/mayflyd.log`, and the command. A line
`mayflyd: a restart would not mend this` follows a proven refusal (bad content, a wrong owner or
permissions, another `mayflyd` running, data of a newer version): fix it and kickstart. Any
other end, such as a taken port, a disk not mounted or a file that may not be read (a macOS
privacy grant can heal that), is retried every 30 s. That is how this release reads ADR 0095.

**A `state_dir` on its own volume:** use a folder below the mount point. The mount point itself
can look like a root-owned folder until the volume is mounted, and that stays stopped.

**Another configuration or program** (after moving either): run
`mayfly --config <config> service install --replace`. The new `mayflyd` adopts the running VMs. A
changed `tart_home` needs no drain while the old folder is there (see "Moving the Tart folder").
If `state_dir` changes, also by an edit of the same file, the command is refused while the old
daemon has VMs, is building or deleting a base, or cannot be asked, or its record of bases does not
read: drain it first with the command the refusal prints,
`mayfly --socket '<its socket>' host drain`, or pass `--leave-vms`. After an install that was
cut short, two places are on record and, with no daemon answering in either, each refusal names
the other: `--leave-vms` ends that, and leaves whatever VMs run there unmanaged.

**After editing `tart_home`** `mayflyd` starts in the new folder and keeps managing what is left
in the old one: see "Moving the Tart folder" below. `service install --replace` refuses such an
edit when the old folder cannot be read, when another folder is at its path, or when a base was
left half built by a build that did not record its folder. For the last: put the old value back,
`launchctl kickstart -k gui/$(id -u)/io.github.pzmi.mayfly`, wait until `mayfly status` answers,
and edit again. A plain restart does not check for that record; only a host that ran an
unreleased build can have one.

**After editing `state_dir`** run that command before anything restarts
`mayflyd`. The plist names the places it was installed for, and a `mayflyd` started by the
service with another `state_dir` starts nothing and stays stopped (the log says
`the service was installed for state_dir ...`); `mayfly doctor` fails its service check while the
two differ. Its VMs are then unmanaged until you put the old
values back and `launchctl kickstart gui/$(id -u)/io.github.pzmi.mayfly`, or run install. To
move `state_dir` with a drain: old value back, kickstart, drain, edit again, and install with
`--replace`, then `mayfly host resume`. A link pointed elsewhere above either directory is not seen. A change of the operator socket
alone stops nothing: the daemon serves the configured one.

**A start refused for the history of places** (`places.json`, or `mayfly-home-id` in
`tart_home`): the log names the file and what ends it; then `launchctl kickstart`. For a wrong
owner or mode it prints the command; after a downgrade, run the newer mayfly again. No drain is
possible here: the daemon that refused is not running. For a `places.json` that does not read,
restore it from a backup; an older backup forgets the places used since it was made. With no
backup, move the file aside, do not delete it, look in it for each `tart_home`, and run
`TART_HOME='<folder>' tart list` for each: `mf-*` VMs in a folder no longer used are managed by
nothing. Then kickstart. A `mayfly-home-id` that does not read takes back the 32 hex digits of
the last entry for that folder in `places.json`.

**With Homebrew:** run `mayfly service uninstall` *before* `brew uninstall`, and
`launchctl kickstart -k gui/$(id -u)/io.github.pzmi.mayfly` after `brew upgrade`. A
`service install --replace` that changes neither `state_dir`, `tart_home` nor the socket, as one
after an upgrade does, goes through even while a former Tart folder is missing or only unmounted:
it warns, names the folder and the command that gives it up. An edit that changes one of them is
refused until that folder is back or given up. If `mayfly` is
already gone: `launchctl bootout gui/$(id -u)/io.github.pzmi.mayfly`, then remove
`~/Library/LaunchAgents/io.github.pzmi.mayfly.plist` and
`~/Library/Application Support/mayfly/service.json`. If the service does not start after an
upgrade, run `mayfly --config <config> service install --replace` (which path a Homebrew install records is not yet
seen on a Mac).

**The log** is not rotated. `: > ~/Library/Logs/mayfly/mayflyd.log` empties it; launchd appends
to the file (not verified on a Mac).

**Remove** with `mayfly service uninstall`: it unloads the service and removes the plist and the
install record it wrote. It keeps the configuration, state, logs, VMs and images, and
`places.json` beside the record, the daemon's history of the folders it used. A plist that
was edited is left where it is, and named. It refuses while `mayflyd` answers that VMs may run, or
cannot be asked: run the `mayfly --socket '<its socket>' host drain` the refusal prints, wait for
`vm list` there to be empty, try again. It asks also when the plist is already gone. A
quarantined VM stays listed until resolved: `mayfly quarantine list`, then `mayfly quarantine
resolve <attempt> --delete|--release`. One resolved with `--keep` stays listed, and so can one
that vanished; `--leave-vms` is then the way out. A later
reinstall starts drained until `mayfly host resume`. `--leave-vms` uninstalls anyway and leaves
behind whatever VMs run (and their runner registrations), which nothing manages until a
`mayflyd` runs again with the same state directory. Without a drain, a job may take a VM between
the check and the unload.

## Moving the Tart folder (`tart_home`)

Edit `tart_home` and start `mayflyd` again: a service with
`launchctl kickstart -k gui/$(id -u)/io.github.pzmi.mayfly`, which needs no drain. It starts in the
new folder, which needs no floor file, and pulls and builds the base there. **Keep the old folder and leave its disk connected.**
The service goes on looking in every folder it has used, finishes and deletes the VMs left there,
and a VM already prepared there may still take a job before it is deleted. A `mayflyd` run by
hand by the same user, with the same `state_dir`, looks in the same folders. While one cannot be
read it takes no new job; `mayfly status` and the `tart_folders` row of `mayfly doctor` name the
folder and what to do. A folder that is gone for good is given up with a command (below).

A base that was being built when the folder changed is deleted there: `mayflyd` stops its VM and
deletes it as it starts, and tries again every minute while the folder cannot be read. A finished
base is kept, for a move back. `mayfly status` and `mayfly vm list` say which folder each VM is in.

<!-- Pinned by crates/mayfly-composition/tests/daemon.rs
     should_delete_the_finished_vm_of_the_former_folder_when_the_tart_home_changed,
     should_say_the_former_folder_is_away_and_go_on_when_it_is_back,
     should_keep_the_former_folder_listed_when_mayflyd_is_run_from_a_terminal,
     should_keep_each_homes_bases_when_the_tart_home_is_changed_and_changed_back and
     should_settle_a_former_folders_base_when_the_tart_home_changed_while_it_was_retired;
     crates/mayfly-adapter-tart/tests/tart/images.rs
     should_delete_a_half_built_base_when_its_record_is_set_aside. No test runs a
     move under launchd, and no test clones from a base after a move back. -->

**`service install --replace` needs no drain either** when `tart_home` is all that moves: running
jobs go on, and the new `mayflyd` manages what is in the old folder, a base still being built
included. It refuses when the old folder is there and does not read, or another folder is at its
path: fix what it names, or put `tart_home` back.

<!-- Pinned by crates/mayfly-composition/tests/service.rs
     should_replace_without_a_drain_when_the_former_tart_folder_is_there,
     should_refuse_the_replacement_when_the_former_tart_folder_does_not_read and
     should_refuse_the_replacement_when_another_folder_took_the_former_ones_path. -->

**What is left in an old folder.** `mayfly status` names the VMs in each folder, and has a line of
its own while a base there is still being settled; `drained` speaks of VMs with jobs or prepared
ones only, never of bases. Keep the folder even when both are empty: only a folder that is gone
is given up.

A record of the bases is kept for each folder that a service has run in (the file `mayfly-home-id`
in it): the one in use in `<state_dir>/images/bases.json`, the others beside it in
`bases.<id>.json`. Do not remove those. If the list of folders is lost (`places.json`), a record of
a folder no longer listed, an empty one too, holds every new job until a start in that folder has
listed it again: put its path back in `tart_home`, start `mayflyd` once, and change it again.

**Every run of `mayflyd` notes the folder it uses**, a run from a terminal too, in
`~/Library/Application Support/mayfly/places.json` of the user who runs it. It refuses to start
when it cannot write there (a full disk, a mode): the message names the file. Nothing removes an
entry; a run with a throwaway `state_dir` leaves one too, of some hundred bytes. A host that only
an earlier version ran from a terminal has no list yet: a start on a new folder is refused with
`the epoch floor ... is missing`. Start once on the old folder, then edit `tart_home`.

<!-- Pinned by crates/mayfly-composition/tests/daemon.rs
     should_end_before_making_anything_when_a_terminal_run_cannot_note_its_home and
     should_keep_a_terminal_runs_folder_listed_when_the_service_goes_back_from_it. -->

**The same message** with no edit means the disk holding the folder is not mounted: mount it.
If the folder was wiped for good, name another, empty folder. Do not create the floor file by hand.

<!-- Pinned by crates/mayfly-composition/tests/daemon.rs
     should_start_no_job_when_a_record_is_of_a_folder_the_history_forgot,
     should_refuse_an_empty_folder_when_the_history_is_lost_and_another_folder_has_bases and
     should_refuse_a_folder_that_held_a_floor_when_it_is_empty_and_lost_its_floor. No test starts
     in the wiped folder's replacement under launchd. -->

**The same folder, renamed or moved on its volume** (the base is kept, nothing is pulled):

1. Drain and wait, as above.
2. Stop `mayflyd`: a service with `mayfly service uninstall`, which asks it for its VMs first.
3. `mv '<old>' '<new>'`.
4. Edit `tart_home` in the config.
5. Start it: from a terminal as before; as a service, `mayfly --config <config> service install`.
6. `mayfly host resume`.

If you renamed a service's folder and edited `tart_home` before stopping anything, `service
install --replace` accepts it although the stopped daemon cannot be asked: the folder has the id,
device and inode recorded for the old path, and nothing else is there. Do not rely on it for a
planned move: an external disk can come back with another device number. A `tart_home` that is
the root of a volume is never taken as renamed.

<!-- Pinned by crates/mayfly-composition/tests/service.rs
     should_replace_without_asking_when_the_tart_home_was_renamed,
     should_refuse_and_name_no_way_around_when_the_folder_is_not_the_same_one and
     should_say_which_folder_to_move_away_when_an_empty_one_took_the_old_name; the root of a
     volume by crates/mayfly-composition/src/service/places.rs
     should_call_a_folder_mounted_when_its_parent_is_on_another_device. -->

**Never copy the folder to another volume**: mayfly knows its base by the MAC and by the
directory's device and inode, so a copy is refused and quarantined
(`crates/mayfly-adapter-tart/tests/tart/images.rs`,
`should_refuse_a_look_alike_with_the_same_name_and_mac_when_cloning_or_evicting`).

**What stays in the old folder:** the pulled images, the image base (`mfb-*`), the floor file,
`mayfly-home-id`, and anything of yours. mayfly deletes no finished base and nothing of yours
there; `status` names a quarantined base it keeps (mayfly's own choice, not yet the owner's). **Never delete the old folder
itself, its `mayfly-home-id` or its floor file**: the history of places still lists it, and a
listed folder that cannot be read holds every new job until you give it up (below). Only its images and `mfb-*` VMs may go, with `TART_HOME='<old>' tart delete <name>`.

## A former Tart folder that is gone for good

First make sure it is gone and not only unmounted: nothing tells the two apart, and **giving a
folder up cannot be undone**. Then run `mayfly --config <config> service install --replace`. It
refuses, and names the folder, its id and the VMs on record there. Run it again with
`--leave-vms`; when more than one folder cannot be managed, name each:
`--leave-vms=<path or id>`. A folder that is there and does not read is not given up: fix it.
The command can be run again, after it succeeded or was cut short: a folder named that was given
up already counts as done. A folder that only a record of bases names, the list of places being
lost, is named by its id.

**A folder restored from a backup at another path** has the id of the lost one. Set `tart_home` to
it and give the old path up the same way: the VMs that the restored copy holds are not among the
names, and mayfly goes on managing them there. mayfly's base in the copy is refused like any copy
(below).

The command unloads the service, records the names, and loads it again. The next `mayflyd`
records each of those jobs as lost, never as deleted, and takes new jobs. It does nothing to a VM
with one of those names afterwards, and makes none with such a name. If the folder turns up after
all, its VMs may still be running and using memory: stop and delete them with
`TART_HOME='<folder>' tart stop <name>` and `tart delete <name>`; `mayfly status` and `doctor`
name those it can see. A quarantine case of such a job is closed as given up, and cannot be
resolved any other way. Set it back as `tart_home` and
it is used again, the named VMs still left alone; moved away from once more, it is an old folder
like any other. Until then `mayfly doctor` says when the folder was given up and how to use it
again. That line is `ok`, also when the folder is there again. It is a warning only while given-up
VMs are still seen in the folder.

The limits:

- The names come from mayfly's record of clones for that folder, which also takes every `mf-*`
  name a complete listing showed there. A VM you moved there by hand that no complete listing
  has shown since, or one whose record you deleted, is not among them.
- A VM whose `tart clone` was still running when mayfly was killed, and whose image base mayfly
  then evicted before a listing showed the VM, can be missing from the record until the next
  listing. A folder lost in between reads it as gone.
- A VM you copied by hand into a folder mayfly still uses is taken to be that folder's.
- A VM you moved by hand into a folder that mayfly then forgets (the list of places lost, and no
  record of bases naming the folder) is recorded as gone, and stays on disk. mayfly does not see
  it there and never deletes it: delete it with `TART_HOME='<folder>' tart delete <name>`.
- A job that had already ended when you ran the command is not marked as given up. If the list of
  places (`places.json`) is then lost and the folder set back, mayfly reports its VM and does not
  delete it.
- A list of places that names a given-up folder is refused by an earlier build of mayfly.

<!-- Pinned by crates/mayfly-composition/tests/service.rs
     should_name_the_vms_and_the_way_out_when_a_former_folder_is_gone,
     should_give_the_folder_up_with_its_names_when_told_to_leave_the_vms,
     should_ask_for_each_folder_by_name_when_two_are_gone,
     should_warn_and_go_through_when_an_upgrade_finds_a_former_folder_missing,
     should_give_nothing_new_up_when_the_command_is_repeated_after_a_cut_install,
     should_give_the_old_path_up_when_a_copy_holding_some_vms_is_configured,
     should_give_nothing_up_when_another_former_folder_has_the_lost_folders_id and
     should_leave_out_a_name_when_a_remaining_folder_holds_it_on_disk;
     crates/mayfly-composition/tests/daemon.rs
     should_record_the_job_lost_and_serve_on_when_its_folder_was_given_up;
     crates/mayfly-adapter-tart/tests/tart/homes.rs
     should_neither_list_nor_touch_a_given_up_vm_when_its_folder_is_older_again;
     crates/mayfly-composition/src/service/places.rs
     should_be_refused_by_the_first_format_when_a_home_was_given_up;
     crates/mayfly-composition/src/tart_folders.rs
     should_say_how_to_delete_them_when_given_up_vms_are_still_there,
     should_only_note_it_when_a_given_up_folder_is_away and
     should_only_note_it_when_a_given_up_folder_is_there_again;
     crates/mayfly-control/tests/store/quarantine.rs
     should_resolve_the_case_as_given_up_when_its_attempt_is_abandoned. No test runs it under
     launchd. -->

## `mayfly status` says the image listing keeps failing after `tart_home` changed

The record of the bases could not be moved: `<state_dir>/images` holds `bases.json`, the record of
the folder in use, and one `bases.<id>.json` for every other folder. `mayflyd` runs, lists no image
and writes over neither until it can move them; it tries again by itself. Nothing is lost.

1. Make sure the disk is not full and each file is `mayflyd`'s user's, mode `0600`.
2. If a file does not parse, keep a copy and restore it from a backup.
3. Only without one, move it aside. **This costs that folder's bases:** mayfly then knows nothing
   of them, so it neither uses them nor builds new ones under their names until you delete its
   `mfb-*` VMs with `TART_HOME='<that folder>' tart delete <name>`.

<!-- Pinned by crates/mayfly-composition/tests/daemon.rs
     should_hold_the_images_when_the_registry_cannot_be_switched. No test fills a disk. -->

## Releasing (the owner only)

`release.yml` builds a release from a tag `v<version>` (ADR 0096). What GitHub and Homebrew do
with it is checked only by a release itself: read the draft before publishing it.

<!-- Pinned by the tests of tools/xtask/src/release/ (release-verify's refusals, the blocker list,
     set-version, the archive, the checksums, the formula) and
     tools/xtask/src/release/workflow_tests.rs (triggers, permissions, what runs when). What GitHub
     and Homebrew do with them is not tested. -->

### Dry run

The workflow can be run by hand only once it is on `main`; the run then builds the branch you
pick.

1. Actions, Release, Run workflow: choose the branch, and tick `macos` to build and test on
   macOS too (one macOS runner job). Or `gh workflow run release.yml --ref <branch> -f
   macos=true`.
2. Download the `assets` artefact (`gh run download <run id> -n assets -D dry`) and check it:
   `cd dry && shasum -a 256 -c SHA256SUMS`. With `macos` it holds two archives, two SBOMs,
   `mayfly.rb` and `SHA256SUMS`; without, the Linux archive, its SBOM and `SHA256SUMS`.
3. On a Mac, extract the macOS archive and run `bin/mayfly --version` and `bin/mayflyd
   --version`. A file downloaded by a browser is quarantined, and macOS refuses it unsigned:
   `gh run download` does not set that mark (not verified).

A dry run attests nothing and creates no release.

### Before the first tag

- **`release-blockers.toml` is empty.** `release-verify` refuses a tag while it lists anything, or
  cannot be read; a dry run prints each entry as a warning, and `cargo xtask release-blockers`
  shows them. The card that closes a blocker removes its entry. Listed now:
  - IMG-01: the in-guest launcher ships and is tested behind the adapters over a fake Tart, but it
    has run no job in a real guest.
  - IMG-05: until it lands, a base keeps the launcher it was built with, so an upgrade would leave
    old launchers on every host.
  - IMG-07: until it lands, an image keeps its first runner version for good, and GitHub gives no jobs
    to a runner that is too old.
  - IMG-02: until it lands, a runner started for a trusted job can be handed a fork's job
    assigned beside it (`doc/security.md`).
- A dry run with `macos` ticked is green on the commit to tag: the release needs a macOS runner,
  and CI's own macOS job may be switched off (ADR 0003).
- Settings, Rules, Rulesets: a tag ruleset for `v*` that only you can create, update or delete.
- Settings, Environments, `release`: yourself as required reviewer, deployments limited to tags
  `v*`. Without it the environment is created at first use with no protection.
- To change the version, run `cargo xtask set-version <x.y.z>`: it writes the workspace version,
  the path dependencies' versions and `Cargo.lock`, or changes nothing, and prints what is left to
  do. `CHANGELOG.md` names the version. Killed while it renames, it leaves some manifests or
  `Cargo.lock` at the new version and the workspace at the old one, perhaps with `.tmp*` files
  beside them. `cargo` then cannot resolve the workspace, so `cargo xtask` does not start: run
  the binary it built, `target/debug/xtask set-version <x.y.z>`, which completes the change, and
  delete the `.tmp*` files.
- CI on `main` is green for the commit to tag.

### The first tag

1. `git fetch && git tag -a v0.1.0 <commit on main> && git push origin v0.1.0`.
2. Approve the `release` environment if you protected it (once for the attestation, once for the
   draft). The run refuses a tag that is not `v<workspace version>`, a tag someone else pushed, a
   version already published, a listed release blocker, a commit not on `main`, and a commit whose
   newest CI run on `main` did not succeed.
3. Publish only when the whole run is green: then read the draft release's files and publish it.
   A run that fails after creating the draft removes it; one that was killed may leave it, so never
   publish a draft of a run that is not green.
4. Check a download:
   `gh attestation verify <file> --repo pzmi/mayfly --signer-workflow
   pzmi/mayfly/.github/workflows/release.yml --source-ref refs/tags/v<version>`.
5. The tap: create the public repository `pzmi/homebrew-mayfly` once, copy the release's
   `mayfly.rb` to `Formula/mayfly.rb`, and push. Then `brew install pzmi/mayfly/mayfly`, `brew
   audit --strict pzmi/mayfly/mayfly` and `brew test pzmi/mayfly/mayfly`.

If a run fails after the tag, fix the cause and re-run its failed jobs: the publish job replaces
the draft this workflow left, and touches no other release. If the fix needs a new commit, delete
the draft, if any, and the tag, and tag the new commit: never move the tag of a published release.

The Linux archive is built on Ubuntu 24.04 and needs glibc 2.39 or newer.

### Signing and notarisation (follow-up)

The binaries carry no Developer ID signature and are not notarised. Homebrew's downloads are not
quarantined, so they should run; a browser download is refused by Gatekeeper until the user
clears it (neither is verified). To sign them: an Apple Developer Program membership (paid,
yearly), a "Developer ID Application" certificate and an App Store Connect API key as secrets of
the `release` environment, `codesign --options runtime --timestamp` on both binaries in the macOS
job before packaging, and `xcrun notarytool submit --wait` of a zip of them. A bare binary cannot
be stapled, so Gatekeeper fetches the ticket online.

## The journal's copy before an upgrade

<!-- Pinned by:
  the copy, its mode, what is set aside and too little space: the tests of
    crates/mayfly-adapter-sqlite/src/backup.rs, among them
    tests::should_make_a_new_copy_when_the_one_there_is_cut_short,
    tests::should_set_a_whole_copy_aside_when_the_store_has_moved_on,
    tests::should_set_a_copy_aside_when_another_program_has_had_it_open,
    tests::should_write_and_rename_nothing_when_there_is_too_little_space,
    tests::should_run_no_migration_when_a_whole_copy_leaves_too_little_space,
    tests::should_leave_the_copy_alone_when_the_store_does_not_read and
    tests::should_give_the_copy_to_its_owner_alone_when_the_store_is_wider
  the two refusals' lines:
    crates/mayfly-adapter-sqlite/src/journal.rs tests::should_say_what_failed_when_an_open_error_is_displayed
  one copy however many changes, and a copy put in the journal's place opens:
    crates/mayfly-adapter-sqlite/src/schema.rs tests::should_keep_one_whole_copy_when_several_migrations_follow_a_start_cut_short
    and tests::should_open_the_copy_as_the_journal_when_an_operator_puts_it_in_its_place
  safe mode after going back:
    crates/mayfly-control/tests/store/recovery.rs::should_admit_and_delete_nothing_when_the_journal_was_restored_from_an_older_backup
  that it cannot be undone follows from two others: a new run's epoch is above the floor, and the
  floor file is raised to it and never lowered:
    crates/mayfly-control/tests/store/recovery.rs::should_welcome_with_the_minted_epoch_and_the_clock_when_a_run_starts
    and crates/mayfly-adapter-tart/src/floor.rs tests::should_refuse_to_lower_the_floor_when_a_lower_epoch_is_raised
  The steps as a whole have no test. -->

**Where it is.** When a new version changes the journal's schema, `mayflyd` first copies
`journal.db`, in the state directory, to `journal.db.pre-NNNN` beside it: one copy for an upgrade,
`NNNN` being the number of its first change. It checks the copy before it changes anything. A
`.partial` file is a copy that was cut short; the next start that makes that copy removes it.

**`not enough disk space in <folder> for migration N of the journal`**: the journal was not changed
and no copy was written. Make the room the line names: old `journal.db.pre-NNNN.aside-N` files are the
first to delete. The service tries again by itself; in a terminal, start `mayflyd` again.

**`the journal could not be read before migration N`**: nothing was changed. The file is damaged, or
its disk does not read. Stop `mayflyd`, copy the state directory to another disk and check this one;
mayfly has no command that repairs a journal.

**A WARN `journal_copy_set_aside`**: a copy from an earlier start could not be used and was moved to
`journal.db.pre-NNNN.aside-1` (`-2`, ...), to make a new one in its place. `reason` says why:
`copy_out_of_date` (whole, but the journal had moved on), `copy_was_opened` (another program had it
open; look at a copy of the copy), `permission_denied` (another user's file), anything else: damaged,
or not a copy of this journal.

**When it can be deleted.** mayfly never deletes a copy. Delete `.pre-NNNN` and `.aside-N` files
once the new version has run your jobs. mayfly needs neither to run.

**Going back to it: do not, go forward to a fixed version.** Going back one release needs no copy:
install the older version and start it. When the older version refuses the journal (`the journal's
schema is version ...`), install a fixed newer one. Putting the copy back gives no working host:
what was journalled since is lost, and mayfly then starts no job and deletes no VM (safe mode,
`epoch_below_floor`), because it cannot prove what happened since. No command ends that yet (OPS-08).

What follows is for reading the old state with the old version, or for when a later version can end
that safe mode.

**Once the older version has started, there is no way back to a working host yet. Its start raises
the epoch floor in `TART_HOME`, so the newer journal, put back, starts in the same safe mode: the
files you move away in step 3 are only a record.**

1. Drain the host and wait until `mayfly vm list` is empty, if the new version still runs: VMs
   left behind are managed by nothing.
2. Stop `mayflyd` (see "Running `mayflyd`" above).
3. In the state directory, move `journal.db`, and `journal.db-wal` and `journal.db-shm` if they are
   there, to another folder. A `-wal` left behind would be read into the older journal.
4. `cp -p journal.db.pre-NNNN journal.db`. The copy of an upgrade has the date of its first start;
   if an upgrade failed midway and went on at a later start, there are two of that time: take the
   lower number, the journal as the older version left it.
5. Install the older version. In a terminal, start its `mayflyd`; for the service, run its
   `mayfly --config <config> service install --replace`. If it refuses the history of places, see "A
   start refused for the history of places" above: it says to run the newer mayfly again, and then
   this way is closed.

## `status` says no VM is made, or safe mode `epoch_below_floor`

<!-- Pinned by crates/mayfly-composition/tests/daemon.rs:
     should_make_no_vm_until_the_floor_is_noted_when_the_records_cannot_be_written,
     should_reserve_nothing_until_the_floor_is_noted_when_the_records_cannot_be_written,
     should_build_no_base_until_the_floor_is_noted_when_the_records_cannot_be_written and
     should_start_at_the_noted_floor_when_the_floor_file_is_behind_it. -->

**`the session's epoch floor is not in the service's records`** (`mayfly status`, and `doctor`'s
`floor_record`). The service could not write `~/Library/Application Support/mayfly/places.json`.
It runs, but reserves, makes and starts no VM and builds no image base (that boots one); images
are still pulled and evicted, and finished VMs are still deleted. The line names the
file and the cause: free disk space, or mend the file's or folder's owner and mode. `mayflyd`
tries again every few seconds and goes on by itself. A wrong owner or mode that is already there
when `mayflyd` starts can refuse the start instead: see **A start refused for the history of
places** above. When the disk itself is full, the epoch floor
in the Tart folder or the journal may not be writable either; then `mayflyd` enters no session and
deletes nothing until there is room.

**Safe mode `epoch_below_floor`.** The journal in the state directory is older than a session this
host has run with its Tart folder: an older copy of the state directory was probably put back.
Nothing is created or destroyed. **No command in this release ends it** (planned, OPS-08). Putting
the newer journal back does not end it either once a run in safe mode has raised the floor.

## `mayfly doctor`'s checks of the host

<!-- Pinned by crates/mayfly-composition/tests/host_checks.rs (each verdict) and
     crates/mayfly-cli/tests/operator.rs::should_fail_doctor_when_the_config_is_writable
     (nothing a refused configuration names is read). The `pmset` reading has only synthetic
     input. -->

Every answer is about the user `doctor` runs as: run it as `mayflyd`'s user. `not checked:`
means just that, and says why. The checks below use nothing from a configuration that does not
load or may not be trusted (`image_manifests` still opens the manifests it names, to judge them).

| Check | Fails when | What to do |
|:--|:--|:--|
| `service` | the plist names a program that is gone (a warning: not loaded, not as installed, or a log over 100 MiB) | the line says which |
| `guest_launchers` | the service is installed, and the `mayflyd` beside this `mayfly` has no whole launcher for a guest you pin a runner for: it would not start (a warning without the service, since `--guest-launchers` may name another folder). After an upgrade the old `mayflyd` runs on until it stops, and only this check says so | "`mayflyd` says it has no launcher for its guests" below |
| `tart_version` | the Tart release is not one mayfly reads (not run as root) | install a supported one |
| `tart_home` | not private to the user, a link, or its marker does not read | the line says which; for a link, set `tart_home` in the configuration to a real folder (on the other disk, if that is what the link was for): `mayflyd` follows no link at `tart_home`, `vms` or `cache`. A marker that is missing or cannot be written under a running `mayflyd` (an unmounted disk) stops it entering sessions (`epoch_floor_unusable` or `epoch_floor_not_raised`, with the path, once); it goes on by itself once the file reads and can be written again, except when the returned file holds a floor above the journal's epoch: then it is in safe mode, as after a restart |
| `disk` | less is free than `[host] reserve_disk_gib` | free space |
| `memory` | the reserve and the smallest pool's VM exceed the host | a smaller pool or reserve |
| `socket` | not a socket of mode 0600 in a private directory | restart `mayflyd` |
| `secrets` | the App key's reference does not resolve (`env:`: a warning) | fix the reference |
| `sleep` | the host sleeps when idle (macOS) | `sudo pmset -a sleep 0` |
| `clock` | ahead by more than 60 s or behind by more than 540 s | turn on time synchronisation |

`secrets` reads the reference as `mayflyd` would: an `exec:` command is run, and the macOS
Keychain may ask. It is not checked as root, and nor is `tart_version`. A drained host is a
warning (`drain`). `clock` sends one request without a credential to
the configured `api_url` and compares its `Date`. Not checked: Softnet.

A base that is gone, deleted by hand or left in another Tart folder, is pulled and built again
(`image_base_lost`). `recovery_waits_for_image_listing`, said again every five minutes, means no
listing of the image store has arrived while a base is placed: nothing is admitted and nothing is
created until one does: no VM is cloned or started and no runner launched. Finished VMs are still
deleted (`crates/mayfly-cli/tests/e2e_mayflyd/lost_base.rs`,
`should_delete_the_finished_vm_and_admit_nothing_when_the_images_cannot_be_listed`), and
`mayfly status` says `cleaning up` (`crates/mayfly-cli/src/operate_tests.rs`,
`should_say_it_is_cleaning_up_when_recovery_waits_for_the_images`). `mayfly status` and the `listing` row of `doctor` name the host and
since when. The causes: `tart list --source oci` failing for `mayflyd`'s user and `[provider]
tart_home` (an unmounted disk, permissions); a listing that
does not finish within 30 s. A base registry file (`<state_dir>/images/bases*.json`) that does not
read, or cannot be written when a listing shows a VM that is in no record (a full disk), holds back
the VM listing too, and then, after a restart, no finished VM is deleted either until it is mended
(`crates/mayfly-adapter-tart/tests/tart/homes.rs`,
`should_call_the_listing_incomplete_when_the_one_home_s_record_does_not_read`). A data plane of its own process older than protocol 1.5 sends no
listing at all: recovery does not wait for it, and it never records a base as lost, so upgrade it.
A control plane of its own process older than protocol 1.9 has no word for an image that is still being
pulled, built or evicted on a newer host. It is told of a VM listing that is incomplete, for a reason that is
not the true one (`crates/mayfly-protocol/src/observation.rs`,
`should_write_an_incomplete_inventory_when_the_session_cannot_be_told_of_open_effects`), so there a VM listing that keeps failing may
only mean that such work goes on: look at the host's own log, or upgrade the control plane.
A refresh's previous base,
kept beside a lost one, is forgotten with it. The VM listing fails the same way while `vms` in
`[provider] tart_home` is there and does not lead to a folder that reads, as a link to a disk that is
away or a file does not (`crates/mayfly-adapter-tart/tests/tart/calls.rs`,
`should_report_incomplete_when_vms_does_not_read`): connect the disk or remove what is in the way.
A link at `vms` is refused at the next start, and by `doctor`: set `tart_home` to a real folder on
that disk instead. A `vms` that is gone altogether, or an unmounted mount point left as an empty
folder, reads as no VM: every VM of it then counts as gone. If `tart list` still shows two `mfb-<digest>-r*` of
one digest, delete by hand the one that is not in use: the one mayfly has just built again is in
use; the other is the previous one (the older runner version, unless a rollback made the older
one current).

**A quarantined base** (`mayflyd` found it changed, or cannot prove what a crash left): nothing
is cloned from it or deletes it, and no command clears it. `mayfly status` names it once a build or an
eviction left it behind. One found later is only in `<state_dir>/images/bases.json`: `"state":
"quarantined"` under `bases`, and `quarantine` says why.
By hand:

<!-- Pinned by crates/mayfly-cli/tests/e2e_mayflyd/lost_base.rs
     should_build_the_base_again_when_a_quarantined_entry_and_its_vm_are_removed (the state is
     set by the test). -->

1. `mayfly host drain`, wait for `mayfly vm list` to be empty, stop `mayflyd`.
2. Once you know nothing of yours is in it: `TART_HOME='<tart_home>' tart stop <the entry's
   name, mfb-...>` if it runs, then `tart delete` the same way.
3. Keep a copy of `bases.json`, then remove that one entry from `bases`; the file stays valid
   JSON and mode `0600`.
4. Start `mayflyd`, `mayfly host resume`, and `mayfly pool reset-breaker <pool>` if `doctor` says
   one tripped. The base is recorded lost and built again.

If the image had already failed to be placed (a base quarantined while it was being built), mayfly asks for
it again only once it is pinned anew: see "An image's placement is `failed`" below.

**Pulled images are never deleted by mayfly** in this release, one per pinned digest and more
with every new pin. To remove one by hand, only when no pool uses its digest and nothing of yours
does: `TART_HOME='<tart_home>' tart list --source oci`, then
`TART_HOME='<tart_home>' tart delete '<repository>@sha256:<digest>'`, the exact reference.

## `status` says that an image waits

The host turned the pull, the build or the eviction down, and nothing is wrong with the image. mayfly tries
again by itself after 1, then 2, then every 5 minutes, and at once when the host reports more memory or at
least 1 GiB more disk. The log has `image_placement_waiting` once, when the wait begins.

<!-- Pinned by crates/mayfly-control/tests/store/placement/waits.rs
     should_build_after_the_delay_when_the_host_declined and
     should_build_at_once_when_a_newer_report_shows_room; the words by
     crates/mayfly-composition/src/operator/wire.rs should_say_what_an_image_waits_for_when_it_needs_a_look.
     The log line has no test. -->

- **Not enough disk or memory:** free some. Less than 1 GiB more disk ends no wait; the next try then comes
  after the delay.
- **The host does not know its free disk or memory:** Tart did not say, or, for a first pull, the registry
  did not give the image's size: it must be reachable from this Mac without a proxy.
- **Something else holds it**, with a process id: a `tart` that an earlier `mayflyd` started still works on
  it. Let it finish. One that never does is yours to stop, but the id was noted when it began and may be
  another program's by now: stop it only if `ps -p <id> -o command` shows a `tart pull`, `clone`, `set` or
  `delete`. mayfly goes on within some minutes, without a restart. Without an id, look for one with
  `ps -axo pid,command | grep '[t]art'`.

**The last step came to nothing**, some number of times in a row: `mayflyd` or the host was stopped in the
middle of it, or the host refused to evict a base. mayfly tries again at the same pace, also over restarts,
and `status` says when. If the number grows, the log of the host says why (`base_not_made`,
`image_not_pulled`, below).

**The host has yet to finish its work on a base, and goes on by itself:** a call to Tart failed while
mayfly removed that base. If a pool pins the image again before the base is gone, jobs may be started on it
and are refused, until a listing shows it gone and it is built again: `mayfly pool reset-breaker <pool>`
then, if `doctor` says one tripped (CP-31 is to end this). mayfly tries again after seconds, then less and
less often, at least every five minutes. If the line stays, run `TART_HOME='<tart_home>' tart list`
yourself and see whether Tart answers, and whether that VM runs.

## An image's placement is `failed`

<!-- A base left behind by a build:
  removed by a later look: crates/mayfly-adapter-tart/tests/tart/images/unsettled.rs::should_remove_a_failed_build_when_its_clean_up_failed_once
  asked for again: crates/mayfly-control-domain/tests/placement/waits.rs::should_ask_for_a_failed_image_once_more_when_it_is_pinned_anew
  the build failed by then: crates/mayfly-control/tests/store/placement.rs::should_fail_the_placement_when_the_listed_base_is_quarantined
  kept when it is not proven: crates/mayfly-adapter-tart/tests/tart/images.rs::should_preserve_and_quarantine_when_a_crash_left_a_clone_without_its_mac -->

`mayfly status` and `mayfly doctor` say so, and name the VM when the failed step left one behind: then
see "A quarantined base" above. For every other cause the log of the data plane says why, in one line for
each try (`crates/mayfly-adapter-tart/tests/tart/images/hangs.rs`). `timed_out=true` means a time limit ran
out in that step, `false` that it was refused.

mayfly does not try a failed image again by itself yet (CP-31), nor when what was left behind is gone. It
tries once more for each new pin. So put the cause right first, then pin another image, and then this one
again if you want it back: change `image_manifest`, or the manifest, and restart `mayflyd`, once for each.
An image that no pool uses any more is not shown as `failed`.

- **`image_not_pulled`**: `step` is `manifest` (the registry did not give the pinned manifest;
  mayfly uses no proxy, so it must be reachable without one),
  `layout` (not an image mayfly can check), `tart_pull`, `content` (what was pulled is not what the
  manifest names) or `record` (mayfly's own list could not be written). For `manifest` and `layout`,
  `mayfly image init` asks the registry the same and gives the reason in words: `--from
  <repository>@<digest>`, the runner as in the manifest, `--realm-host` for each of `[images]
  realm_hosts`, and a new file for `--out`, to delete afterwards if it was written. If it names an
  address from 198.18.0.0 to 198.19.255.255, the usual cause is a proxy or VPN tool on this Mac that
  answers names with made-up addresses: make an exception for the registry's hosts in that tool.
- **`base_not_made`**: `step` is `check` (refused before anything was made: a name, a pin or the pulled
  image does not fit), `look` (Tart did not answer), `clone`, `prove` (the clone's own MAC), `content`,
  `boot`, `launcher` (`base_launcher_refused`, right before it, says more), `install_runner`, `stop`,
  `record`, `look_again`, `fingerprint` or `shim_held` (a VM of the base's name still runs from a
  former Tart folder; mayfly makes the base once it has settled that one. A quarantined base it
  never stops, so the build waits: `mayfly status` names it, and you stop it by hand with
  `TART_HOME='<old>' tart stop <name>`). With `cleanup_step` the half-made
  base could not be shown to be gone either, so it may still be there (with `check`, one that an earlier
  try left), and mayfly
  keeps its record. The build then counts as unanswered. mayfly tries to remove the base again by itself, and
  builds a new one once it is gone. A base that it cannot prove to be its own it keeps, and the image is then
  `failed`: see the quarantined entries, above.
  `cleanup_step` is where that stopped: `list`, `get`, `stop`, `delete` or `list_again` (Tart failed;
  `cleanup_timed_out` says whether it ran out of time), `identity` (the VM is not the one that was
  made), `clones` (a VM made from it is still there), `folder` (Tart's folder, or mayfly's epoch floor
  file in it, does not read) or `record` (mayfly's own list could not be read or written).

## The log says `image_bases_stale`

<!-- Pinned by:
  the bases, named, by reason: no test (logs are not tested); what makes one stale and that none is
  removed: crates/mayfly-adapter-tart/tests/tart/images/inject.rs::should_say_why_a_base_is_stale_and_remove_none_when_the_daemon_starts
  an old recipe's base built anew once it is gone:
    crates/mayfly-adapter-tart/tests/tart/images/inject.rs::should_build_a_base_of_an_old_recipe_anew_when_it_is_gone
  a base deleted by hand, recorded lost under a running daemon and built again:
    crates/mayfly-cli/tests/e2e_mayflyd/lost_base.rs::should_pull_and_materialise_again_and_run_a_job_when_the_base_is_deleted_under_a_running_daemon
  the breaker: what counts, that a pin leaves it tripped, and the reset:
    crates/mayfly-control-domain/tests/attempt/failures.rs::should_count_a_stage_failure_only_when_its_budget_is_spent,
    crates/mayfly-control-domain/tests/pool/rules.rs::should_stay_closed_when_a_tripped_image_is_pinned_again
    and crates/mayfly-control/tests/store/operator.rs::should_reset_every_tripped_breaker_when_no_digest_is_named
  What is marked a limitation has no test.
-->

`mayflyd` prints it when it starts, with the names of the bases (`mfb-…`) by reason.

- **`launcher`**: the base holds another revision of mayfly's launcher than this version ships. It
  goes on serving. Nothing to do.
- **`recipe`**: an older mayfly built the base in another way. No VM is made from it, so its pools run
  no job on this host until it is built again. mayfly does not do that by itself yet (IMG-05).

To have a base of an old recipe built again, delete it, with mayfly's `TART_HOME`:

1. `TART_HOME='<tart_home>' tart delete <the name from the line, mfb-...>`. `mayflyd` records the
   base lost (`image_base_lost`) and builds it again, from a pull of the image if that is needed.
   No restart and no second image are needed.
2. Once the base is built again (`tart list` shows it), if `mayfly doctor` says that a pool's
   breaker is tripped, run `mayfly pool reset-breaker <pool>`:
   the clones refused before count as the image's failures, and building the base again does not
   clear them.

## `mayflyd` says it has no launcher for its guests

<!-- Pinned by:
  the refusal, exit 1, and that no journal was made:
    crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_when_a_pinned_guest_has_no_launcher
  a service that is not stopped for files without one:
    crates/mayfly-composition/tests/service.rs::should_keep_the_old_service_when_the_new_files_lack_a_launcher
  what the refusals say to do:
    crates/mayfly-composition/src/guest_launchers.rs tests::should_say_what_helps_when_the_archive_has_no_launcher_for_the_platform
    and should_refuse_a_file_when_others_may_write_it
  another launcher than a manifest pins: the same file's tests::should_refuse_when_a_manifest_pins_another_launcher
  each reason, with the platform and the file:
    crates/mayfly-composition/src/guest_launchers.rs tests::should_refuse_with_the_platform_and_the_file_when_a_pinned_launcher_is_not_whole
  where it looks: the same file's tests::should_find_the_folder_beside_the_real_program_when_it_is_linked
-->

**What you see.** `mayflyd`, with the role `all` or `data`, exits 1 and names a file under
`libexec/mayfly/guest`. `mayfly --config <config> service install` refuses with the same line and
leaves the service that runs as it is. For example:

```text
mayfly's launcher for its guests: the configuration pins a runner for osx-arm64, and /opt/mayfly/libexec/mayfly/guest/launchers.toml names no launcher for it (/opt/mayfly/libexec/mayfly/guest/osx-arm64/launcher is not shipped). Nothing was started. This archive has no launcher for osx-arm64 guests: …
```

**Why.** mayfly puts its own program into every base it builds, and the program starts the runner.
Without the file for a guest you pin a runner for, no job of that guest could run.

**What to do.**

- Install mayfly again. If you extract the archive yourself, keep its folders together: `mayflyd`
  looks for `../libexec/mayfly/guest` from the folder it is really in, or in the folder
  `--guest-launchers` names.
- *names no launcher for osx-arm64* on Linux: only the macOS archive has the launcher for macOS
  guests. Pin runners for Linux guests alone there (`[images.runners]` with a table for each
  version; a plain checksum pins both platforms).
- *writable by group or others*, or *owned by uid …*: the program would start every job, so find out
  who wrote it. If in doubt install mayfly again; else run the command the line names.
- As a service: launchd starts `mayflyd` again by itself only when a file could not be read. After a
  file that is not listed, is another than the list names, or that others may write, the service stays
  stopped. Once it is mended, run
  `launchctl kickstart gui/$(id -u)/io.github.pzmi.mayfly`.
- Built from source: run `cargo xtask guest-launchers`. On an Apple silicon Mac it builds both.

## The log says `directive_expired_before_its_start`

<!-- Pinned by:
  the fields: crates/mayfly-composition/src/observe.rs::should_name_the_directive_the_attempt_and_the_pool_when_a_directive_expired
  once until something is carried out:
    crates/mayfly-composition/src/observe.rs::should_say_it_once_until_an_attempts_directive_is_done_when_directives_expire
  no image is blamed:
    crates/mayfly-control-domain/tests/attempt/failures.rs::should_count_nothing_when_the_last_try_expired_before_it_started
  tried again, less often:
    crates/mayfly-control/tests/store/reconciler.rs::should_try_a_pool_ever_less_often_when_its_host_refuses_every_try
-->

The host did not get to a step of a VM in time: `directive` says which (`clone_vm`, `start_vm`, ...),
`attempt` and `pool` for whom. The Mac was asleep, overloaded or very slow. No image is blamed and
nothing was started, so nothing has to be cleared.

- **Once** may be a Mac that slept. Nothing to do; if it sleeps by itself, `mayfly doctor` says so.
- **mayfly keeps trying, less often** the longer the host goes on refusing. The line comes once in a
  session of the data plane, and again only after a VM's step was carried out, so its absence does not
  mean that it stopped. If jobs wait, look at the Mac's load and close what else runs on it, or lower
  `vm_slots`.

## A VM waits on `launch_runner (outcome unknown)`

<!-- Pinned by:
  what `mayfly vm list` and `mayfly status` say:
    crates/mayfly-composition/src/operator/status.rs::should_say_what_an_unanswered_launch_waits_for_when_its_removal_stands_anywhere
  the VM is left alone while GitHub says busy, and asked about again:
    crates/mayfly-composition/tests/daemon.rs::should_never_stop_the_vm_when_a_job_runs_on_a_launch_that_mayflyd_never_saw_answered
  the slot comes free, the job gets another VM, and one failure is counted:
    crates/mayfly-composition/tests/daemon.rs::should_give_the_waiting_job_another_vm_when_mayflyd_dies_during_the_launch_for_it
-->

mayfly started a runner and never learnt whether it came up: `mayflyd` or the Mac stopped at that moment,
or the guest did not answer in time. mayfly does not guess. It asks GitHub to remove the runner and keeps
the VM until GitHub answers.

**Do not remove the VM to get its slot back.** A job may be running in it whatever the list below says, and it
would be lost. mayfly removes the VM itself once GitHub has removed the runner.

`mayfly vm list` says how far that is:

- **about to ask GitHub**, or **no answer yet**: nothing to do. mayfly asks again by itself. If it stays
  so for long, check that this Mac reaches GitHub.
- **was busy with a job when GitHub last answered**: mayfly has asked again and waits for the answer. The
  same check, if it stays so for long.
- **busy with a job**: a job runs in that VM. mayfly asks again every 5 minutes and when the job ends.

Once GitHub has removed the runner, mayfly deletes the VM and frees its slot. If no job ran, that counts as
one failure of the image. If `mayfly doctor` then says that a pool's breaker is tripped and the cause was a
restart, not the image, run `mayfly pool reset-breaker <pool>`.

## `vm not read`: mayfly could not read a VM through Tart

<!-- Pinned by:
  what `mayfly vm list` and `mayfly status` say:
    crates/mayfly-composition/src/operator/status.rs::should_say_that_a_vm_waits_for_its_tart_folder_when_the_folder_cannot_be_read
  the daemon names the folder once a run, and nothing about the provider:
    crates/mayfly-composition/src/attention.rs::should_name_the_folder_once_a_run_when_a_vm_waits_for_it_for_hours
    crates/mayfly-composition/src/attention.rs::should_name_each_folder_once_when_a_second_one_goes_away
  which folder, when there are several:
    crates/mayfly-composition/src/tart_folders.rs::should_name_the_folder_that_does_not_read_when_a_vm_waits_for_one
  `doctor` names it:
    crates/mayfly-composition/src/operator/doctor.rs::should_name_the_folder_when_vms_wait_for_it
  why a read failed, in the log:
    crates/mayfly-adapter-tart/tests/tart/calls.rs::should_say_each_reason_once_when_reads_before_effects_fail
  it costs the VM nothing, however often:
    crates/mayfly-control-domain/tests/attempt/not_begun.rs::should_cost_a_cleanup_no_try_when_its_home_was_never_seen
  it is tried again by itself, ever less often:
    crates/mayfly-control-domain/tests/attempt/not_begun.rs::should_thin_out_the_retries_when_nothing_ever_begins
-->

mayfly wanted to clone, start, check, stop or delete this VM, and has not begun: it could not read it through Tart
first, or the base of a new VM is in use (below).
The disk hangs or is not mounted, mayflyd's user may not read the folder, or `tart` itself fails: the program is gone, a
new version answers in another shape, or some VM in the folder does not read, since a listing needs all of them. The VM
is not in quarantine and its image is not blamed. `mayfly status`,
`mayfly vm list` and `mayfly doctor` name the folder; the log has one `tart_folder_unread` warning for each folder and
run of the daemon. When mayfly has used several Tart folders, a new VM, a start and a check need every one of them
read, so a VM may wait for a folder that is not its own.

**Find out which.** Run `tart list`, then `tart get <vm>`, as mayflyd's user, with the folder as `TART_HOME`. When
they fail, their message says why; when they answer and the VM is missing, look at the disk. The daemon's log has a
`tart_read_failed` warning when a read just before an effect failed, with the folder and the reason, each reason once a
run.

**When Tart answers and a new VM still waits**, it waits for its base, not for the folder. Either a `tart`
that an earlier `mayflyd` started still works on the base: `mayfly status` then names it, with its process
id, at the image, and "Something else holds it" in "`status` says that an image waits" says what to do. Or
mayfly cannot use its lock file for the base: the log has `image_lock_unusable` with the file, in `locks`
beside the record of the bases; make it a plain file that mayflyd's user may write, or remove it while
`mayflyd` is stopped and no `tart` runs.

**Mend it.** mayfly tries again by itself: at once after the first time, then after 2, 4, 8 and 16 minutes, and
every 15 minutes from then on. Until Tart answers, the VM keeps its slot, however long that is.

**After a long outage** a VM that waits for its check may be reported at once as one the provider cannot answer
(`provider_cannot_answer`), dated from when the outage began, although only one check has reached it since. The
checks after a long wait come every 15 minutes, so giving such a VM up takes longer than the usual 10 minutes.

A VM that waits for its check (`verify_guest`) is not given up after about 10 minutes while the folder is away:
only checks that may have reached the VM count.

**During a drain**, a VM that waits for its check is retired at once, unless an earlier check may have reached it
and got no answer (it did, or a restart left that open): then it waits for the folder, and so does the drain. One
that waits to be cloned or started is retired once the folder can be read. The folder is also needed to delete
the VM.

## A VM waits on `verify_guest (outcome unknown)`

<!-- Pinned by:
  what `mayfly vm list` and `mayfly status` say:
    crates/mayfly-composition/src/operator/status.rs::should_say_what_becomes_of_a_vm_when_its_guest_does_not_answer
  asked three times, then given up and deleted:
    crates/mayfly-control/tests/store/unknown.rs::should_give_the_vm_up_after_the_third_question_when_the_guest_never_answers
  a VM stopped by hand gives its slot back:
    crates/mayfly-control/tests/store/unknown.rs::should_give_the_slot_back_when_the_stopped_vm_of_an_unanswered_verification_is_listed
  what the breaker counts:
    crates/mayfly-control-domain/tests/attempt/failures.rs::should_count_a_guest_given_up_once_when_its_attempt_retires,
    should_count_a_hung_guest_seen_stopped_when_its_time_ran_out_in_the_session,
    should_count_nothing_when_no_question_to_the_stopped_guest_began
    and should_count_nothing_when_a_restart_explains_the_silence_and_the_stop
  a check that never began does not count towards the giving up:
    crates/mayfly-control-domain/tests/attempt/giving_up.rs::should_count_only_the_questions_that_began_when_a_guest_never_answers
  three such VMs trip the breaker of a pool that runs one VM at a time:
    crates/mayfly-composition/src/attention.rs::should_trip_the_breaker_at_the_third_hung_guest_when_the_pool_runs_one_vm
  That a `tart stop` during a check ends in quarantine is read from the code; no test and no real Tart shows it yet.
-->

mayfly asked the VM whether it is ready and got no answer. No job runs in it yet. `mayfly vm list` says how
often mayfly has asked.

**Nothing to do.** mayfly gives the VM up and deletes it after three checks with no answer. That is usually about
6 minutes after the first one ran out. A waiting job gets another VM. `mayfly vm list` and `mayfly status` say so
until the VM is gone.

**It can take longer.** A check that never began does not count, for example because the Mac was too busy to start
it in time. mayfly then asks again, after up to 15 minutes, and there is no limit to that. `mayfly vm list` says how
many checks never began. If that number grows, the Mac is overloaded or mayfly is in safe mode: see
`mayfly doctor`. After 15 minutes without an answer, `mayfly status` lists the VM, and `mayfly doctor` counts it, among the
effects the provider cannot answer; it is still given up after three unanswered checks.

If you do not want to wait, stop the VM yourself, with mayfly's `TART_HOME`:
`TART_HOME='<tart_home>' tart stop <the VM's name>`. mayfly sees that within a minute and deletes it. If a check
was running in the VM at that moment, mayfly may quarantine the VM instead. Then decide the case with
`mayfly quarantine resolve <attempt> --delete`.

Each such VM counts as one failure of the image, whether mayfly gave it up or you stopped it. After three
within 30 minutes mayfly starts no more VMs of that image, and `mayfly doctor` says that the pool's breaker is
tripped. Then the image probably does not start properly: start a VM of it by hand and look. If the image is fine
and the Mac was only too busy, run `mayfly pool reset-breaker <pool>`. After a restart of mayfly or of the Mac, a
VM that is found stopped does not count, nor does one you stop when none of its checks began.

**The breaker may not trip** although every VM hangs, if the pool runs one VM at a time and each takes long: three
failures must fall within 30 minutes. That fails when deleting a VM and starting the next one takes more than about
4 minutes, or when a check never begins in every round. mayfly then goes on starting VMs one after the other. If
`mayfly vm list` keeps showing new VMs of a pool that do not answer, stop the pool with
`mayfly pool pause <pool>` and look at the image.

## `mayflyd` refuses its configuration or an image manifest

<!-- Pinned by:
  the refusal in each role, its line and exit 78:
    crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_when_the_config_is_writable_in_the_all_role
    and should_refuse_to_start_when_a_manifest_is_writable_in_the_all_role
    (each with `_control_role` and `_data_role`)
    crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_when_a_third_user_owns_the_config
    and should_refuse_to_start_when_a_third_user_owns_a_manifest
  every pool's problem, named by its pool:
    crates/mayfly-composition/tests/manifest.rs::should_name_each_mismatch_when_a_manifest_disagrees_with_the_deployment
    crates/mayfly-cli/tests/operator.rs::should_name_the_second_pool_when_only_its_manifest_is_writable
  doctor's lines and exit 1:
    crates/mayfly-cli/tests/operator.rs::should_fail_doctor_when_the_config_is_writable
    and should_fail_doctor_when_a_pool_manifest_is_writable
    crates/mayfly-composition/src/operator/doctor.rs tests::should_say_only_what_it_can_when_the_owner_is_another_user
  the folder warning:
    crates/mayfly-cli/tests/operator.rs::should_warn_in_doctor_when_others_can_write_a_folder_above
    and should_say_the_manifests_folders_were_not_checked_when_the_config_does_not_load
    crates/mayfly-composition/src/trusted_file.rs tests::should_tell_the_owner_from_the_mode_when_a_folder_is_unsafe
  what is not a regular file:
    crates/mayfly-composition/tests/config.rs::should_suggest_no_command_when_the_config_is_not_a_regular_file
  the symlink:
    crates/mayfly-composition/tests/manifest.rs::should_judge_the_target_when_the_manifest_is_a_symlink
  the path quoted in the command:
    crates/mayfly-composition/src/trusted_file.rs tests::should_give_the_quoted_command_when_a_file_is_at_fault
  What is marked a limitation has no test.
-->

**What you see.** `mayflyd`, in any role, exits 78 and prints a line like one of these:

```text
config: /etc/mayfly/config.toml is writable by group or others (mode 0664): whoever can write it chooses what mayfly runs (fix: chmod go-w '/etc/mayfly/config.toml')
pools[0].image_manifest: /etc/mayfly/images/mac.toml is owned by uid 502, neither root nor uid 501, the user mayfly runs as: its owner can change it, and whoever can write it chooses the runner (fix: sudo chown 501 '/etc/mayfly/images/mac.toml')
```

A path that is not a regular file (a directory, say) exits 78 too, with no command to run:

```text
cannot read configuration /tmp: not a regular file
```

`mayfly doctor --config <config>`, run as the user `mayflyd` runs as, shows the same line in its
`config` or `image_manifests` check and exits 1. Run as another user it says whom it judged for;
run as root it only warns about another user's file, with no command, and fails when the files
belong to two users besides root.

**Why.** The configuration says which manifests to use and can name a command to run for a
secret; a manifest carries the runner package's checksum. Whoever can write either chooses what
runs. A file created under umask `002` is `0664`; a file created from another account belongs to
that account.

**What to do.**

1. If anyone you do not trust could have written the file, compare its contents (in the
   configuration, above all the secret references and each pool's `image_manifest`; in a
   manifest, `source` and `[runner]`) with what you meant to write. `mayfly config validate
   <config>` and `mayfly image verify <manifest>` check that it is well formed, not that it is
   yours. Limitation: neither looks at the owner or the mode.
2. Run the command the line prints (`chmod go-w` takes write access from group and others and
   changes nothing else; `chown` gives the file to the user `mayflyd` runs as).
3. Start `mayflyd` again. A file with both faults is refused for its owner first.

**A `folders` warning** in `mayfly doctor` names a folder or link above the configuration or a
manifest through which another user could swap the file. `mayflyd` still starts. The line says
which of two things it found:

- *group or others can write to this folder*: take that access away (`chmod go-w <folder>`), or
  move the file to a folder only you can write.
- *belongs to uid N* (a folder or a symlink): `chmod go-w` does not fix this. It is judged for
  the user `doctor` runs as, so first run `doctor` as `mayflyd`'s user. If it still warns, move
  the file, or give the folder or link to that user or root (`sudo chown`, `-h` for a link).

A folder several programs share, such as a package manager's `etc`, may be writable by every
administrator or belong to one: move the file rather than change the folder.

A symlinked file is judged by the file it points to, which is also what the command changes.
Limitations: `mayflyd` looks only when it starts, so a change made while it runs is seen at the
next start (`mayfly doctor` looks each time it runs), and mayfly reads no ACL
(`doc/security.md`).
