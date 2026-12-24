# Runbook

What an operator does when mayfly refuses or reports something. OPS-04 writes the rest (see its
card); until then this file holds the entries of the tasks that needed one.

## Running `mayflyd`: in a terminal, or as a service

**In a terminal** (to try mayfly, or to debug): `mayflyd --config <config>`, with `tart` on `PATH`
and the `mayfly` binary beside `mayflyd`. The log is stderr. Ctrl-C stops gracefully: it waits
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

**`mayflyd` started by hand** can be refused the state directory's lock if `service install`
looks at it in the same instant: start it again.

**Another configuration or program** (after moving either): `service install --replace`. The
new `mayflyd` adopts the running VMs. If `state_dir`, `tart_home` or the socket change, also by
an edit of the same file, it could not, so the command is refused while the old daemon has VMs
or cannot be asked: drain it first with the command the refusal prints,
`mayfly --socket '<its socket>' host drain`, or pass `--leave-vms`. After an install that was
cut short, two places are on record and, with no daemon answering in either, each refusal names
the other: `--leave-vms` ends that, and leaves whatever VMs run there unmanaged.

**After editing `state_dir` or `tart_home`** run that command before anything restarts
`mayflyd`; `mayfly doctor` fails its service check while the two differ, and names the old and
new values. The plist names the places it was installed for, and a `mayflyd` started by the
service with others starts nothing and stays stopped (the log says
`the service was installed for state_dir ...`). Its VMs are then unmanaged until you put the old
values back and `launchctl kickstart gui/$(id -u)/io.github.pzmi.mayfly`, or run install. To
move with a drain: old values back, kickstart, drain, edit again, `service install --replace`.
A link pointed elsewhere above either directory is not seen.

**With Homebrew** (from OPS-03): run `mayfly service uninstall` *before* `brew uninstall`, and
`launchctl kickstart -k gui/$(id -u)/io.github.pzmi.mayfly` after `brew upgrade`. If `mayfly` is
already gone: `launchctl bootout gui/$(id -u)/io.github.pzmi.mayfly`, then remove
`~/Library/LaunchAgents/io.github.pzmi.mayfly.plist` and
`~/Library/Application Support/mayfly/service.json`.

**The log** is not rotated. `: > ~/Library/Logs/mayfly/mayflyd.log` empties it; launchd appends
to the file (not verified on a Mac).

**Remove** with `mayfly service uninstall`: it unloads the service and removes the plist and the
install record it wrote. It keeps the configuration, state, logs, VMs and images. A plist that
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
| `tart_version` | the Tart release is not one mayfly reads (not run as root) | install a supported one |
| `tart_home` | not private to the user, or its marker does not read | the line says which |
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
