# 0095. The launchd service: a LaunchAgent, exit 0 for what a restart cannot mend, a proven uninstall

Date: 2026-12-23

## Status

Accepted (owner, 2026-12-23): decisions 1 to 4. The owner was asked about the label, the state
directory, staying stopped after a proven refusal and uninstalling while jobs run. Decisions 5 to
9 are the implementation's and were not put to the owner.

Decision 10, answered by the owner on 2026-12-24: a restart after an edit of a place starts in the
new places; mayfly keeps managing the VMs in the old Tart folder; a folder gone for good is
released only by `mayfly service install --replace --leave-vms`, and its VMs are recorded as lost,
never deleted. The owner's general preference was robust and user-friendly over small. How this is
carried out is the choice of the orchestrator and its advisor, not put to the owner. **OPS-01C
builds it case by case: the refusal described under decision 10 stands for each case until the
commit that makes that case safe lands.** Built: an edit that changes only the operator socket.

Proposed amendment 2026-12-25 (the orchestrator's, OPS-01C), at the end: not accepted.

Amends ADR 0031 decision 1 ("No flag changes the daemon's semantics between the two"):
`--launchd` changes what one end of the process reports. Decision 10's `--installed-*`
arguments also change what the daemon does because of a flag (today, given them, it refuses a
configuration that resolves elsewhere; under the owner's answer they name the places the service
was installed with).
Amends ADR 0091 decision 5 (see its amendment of 2026-12-23).

## Context

ADR 0031 fixes a LaunchAgent in an auto-login session, installed by `mayfly service install`, with
`KeepAlive`, `ThrottleInterval` and `ExitTimeOut`, and asks that a refused second instance is not
restarted forever. It leaves open how. launchd's `KeepAlive` cannot select on an exit code:
`SuccessfulExit` only tells an exit with status 0 from any other end (`launchd.plist(5)`). The
daemon's codes (78, 69, 73) are a documented contract (ADR 0046) and stay. launchd sends `SIGTERM`,
waits `ExitTimeOut`, then sends `SIGKILL`; when a job ends it kills what is left of the job's
process group. A VM's `tart run` runs under its shim in the shim's own session (ADR 0037).

## Decision

1. **The label is `io.github.pzmi.mayfly`.**
2. **The service uses the per-user default state directory**, the one a run from a terminal uses
   (`~/Library/Application Support/mayfly`), so there is one state and one lock and no `sudo`.
   The configuration may name another. Install prints the one in use.
3. **Stay stopped only for a proven refusal.** The plist sets `KeepAlive` to
   `{SuccessfulExit: false}` and passes `mayflyd --launchd`. Under that flag, after logging the
   real error, `mayflyd` exits 0 for: bad content, a wrong owner or permissions, another
   `mayflyd` already running, and data from a newer version. Anything that may heal, such as a
   disk not mounted yet or a taken port, ends with its own code and is retried every 30 s.
   Nothing alerts the operator of a stopped service; `mayfly doctor` shows the log and the
   command that starts it again.

   The implementation's reading of the owner's list (`DaemonError::restart_can_mend`): a corrupt
   epoch floor and a socket path too long are bad content; a symlink, or a file of the wrong
   kind, where a private directory or a regular lock file must be counts with wrong owner or
   permissions; an input/output error, a missing file or directory and everything not listed
   here is retried. So a configuration or other file that cannot be read (permission denied) is
   retried, though an ownership or mode that was read and is wrong is not: a macOS privacy grant
   can heal it with no file changed. A `state_dir` that is itself a mount point can show, before
   the volume is mounted, as a root-owned folder, which counts as a wrong owner and stays
   stopped: use a folder below the mount point.
4. **Uninstall refuses while VMs may run.** `mayfly service uninstall` asks `mayflyd` for its
   VMs and, if it has any or cannot be asked, changes nothing, says so and names
   `mayfly host drain`. An answer of no VM counts only from a daemon whose `status` names the
   host id in the state directory. `--leave-vms` uninstalls anyway: the VMs that run are left, and nothing
   manages or removes them until a `mayflyd` runs again with that state directory. The answer is
   of the moment it was asked: a job may take a VM between it and the unload. A host whose drain
   has finished admits no new VM, so a drain first closes that window.
5. **`install --replace` (the implementation's choice).** A replacement restarts the daemon, and
   the next one adopts the VMs from the journal and `tart`, so it goes on while VMs run. A
   replacement that changes the state directory or `TART_HOME`, by another configuration or by
   an edit of the same one, is refused like an uninstall unless the daemon there answers that it
   has no VM, or `--leave-vms`. One that changes only the socket asks no daemon: the new one
   adopts its VMs. Until the new service is in place the
   record holds the old places and the new (the table at `service::install`). Uninstall asks
   every place on record, also when the plist is already gone.
6. **What the plist says.** `ProgramArguments` with absolute paths; `PATH` headed by `tart`'s
   directory and no other variable; stderr to `~/Library/Logs/mayfly/mayflyd.log`, `Umask`
   0o077; `LimitLoadToSessionType` `Aqua`; `ProcessType` `Interactive`; `ThrottleInterval` 30 s;
   `ExitTimeOut` 45 s, the stop's two bounds (25 s for the loops, 5 s for the runtime) and a
   margin. `SIGTERM` is P24 at once (ADR 0031): no job is waited for, and a running job's VM
   keeps running under its shim. A daemon that is still starting does not hear `SIGTERM`
   (ADR 0094) and may be killed at 45 s, which the next start recovers from as from a crash.
7. **Install refuses what it can tell the daemon would refuse** without starting it: the
   configuration as `mayflyd` loads it, the directories, a socket path too long, an `env:` App
   key reference (the job's environment holds no secret), the programs, a `mayflyd` already
   holding the state directory, and root. It never edits the configuration and never uses
   `sudo`. After loading the job it looks for the daemon for ten seconds and says whether one
   answered. The App key, GitHub, the journal and the metrics port are judged only by a start.
8. **Proof and programs.** Install records the label, the plist's path and SHA-256, and each
   state directory, `TART_HOME` and socket a daemon of the service may have VMs in, in `~/Library/Application Support/mayfly/service.json`
   before it writes the plist. A plist is replaced or removed only when its bytes match the
   record; directories are removed only when install made them and they are empty. A record
   naming another label or plist path than mayfly's own is refused and nothing is touched: a
   later rename brings its own migration. One `service` command runs at a time (a lock on the
   home directory), and the plist is read again just before it is replaced or removed. `launchctl`
   is run through the process runner of the Tart adapter from `mayfly-composition`: argv only, a
   cleared environment, its own process group, a deadline; only its exit status is read, and
   only the status for "no such service" means not loaded.
9. **`doctor` runs `pmset -g custom`** the same way on macOS, and `tart --version` (not as
   root); its clock check sends one unauthenticated request to the configured `api_url` and
   reads the `Date` header. **The log is not rotated**: a `newsyslog.d` entry needs root, and
   launchd opens `StandardErrorPath` when it starts the job. `doctor` warns when it is large.
10. **A restart after an edit starts in the new places (owner, 2026-12-24); the VMs in the old
    Tart folder stay managed, and a folder gone for good is released only by `install --replace
    --leave-vms`, its VMs recorded as lost, never deleted.** The orchestrator's and its advisor's
    choices, not the owner's: the daemon keeps a history of the places it has used; lists every
    old `TART_HOME` beside the new one until it holds no `mf-*` VM, and claims no absence while one
    cannot be read; acts on a VM only in the one home that lists its name; rebuilds image bases in
    the new home; adopts the journal and host id into a new, empty `state_dir`; and still refuses a
    `state_dir` that holds another host's journal. A VM already prepared in an old `TART_HOME` may
    still take a job there before it is deleted (OPS-01C, `doc/tasks.md`). Not built yet: the adoption
    into a new `state_dir`. A changed `state_dir` keeps its refusals until then.
    **The exception to "nobody declares an outcome" is the owner's (2026-12-24).** The option they
    chose, an explicit command, says that mayfly forgets the old folder and records its VMs as
    lost, never as deleted, that memory may be over-committed if any still run, and that this is a
    small exception to the rule that nobody, the operator included, declares an outcome. The
    orchestrator's choices: that it clears an `Unknown` outcome (I10), how it is recorded, and
    what a safe mode proposes afterwards. A VM given up is never deleted, also when its disk comes
    back or `tart_home` is set back: the data plane does not act on a VM in an abandoned home. A
    copy moved by hand into a listed home cannot be told from the VM mayfly manages under its
    name, and is spared only while it stays in the abandoned home.

    **Built (OPS-01C): an edit that changes only the operator socket starts.** The socket holds
    nothing: the daemon serves the configured one. `install --replace` asks no daemon whose state
    directory and `TART_HOME` it keeps, and `uninstall` asks on the recorded sockets and on the
    configured one. Of two sockets, what answers on one is not known to be this daemon: any VM it
    lists refuses, and an empty list counts only from the host of the state directory
    (decision 4; `service::nothing_left_behind`).

    **Built (OPS-01C): the history of places.** The service's daemon notes each state directory
    and `TART_HOME` it uses, after it holds the state directory's lock and before its data plane
    starts, in `places.json` beside the install record: one entry per host id and places, with
    the highest epoch floor seen in that home. Each `TART_HOME` gets a random id in
    `mayfly-home-id`, kept there with the folder's file identity (`service::places`). A host
    makes no id for a folder it recorded that lost its own; a host new to the places, as after
    the state directory was removed, does, and neither takes the other's entry or floor. `uninstall` leaves it. The floor noted there
    is also read and held to: see the proposed amendment of 2026-12-25 below. A history that
    cannot be read or written at the start is retried, except that a full disk is warned about
    and the start goes on; one of another owner, writable by others, unreadable as a history or of
    a newer format is a proven refusal that says what ends it. So the record of decision 8 is no
    longer the only file of the service there.

    **Until each other case lands, what OPS-01 built stands** (an edited `tart_home`: see the
    proposed amendment of 2026-12-25 below)**:** the plist names the places. Install writes
    the state directory, `TART_HOME` and operator socket it resolved into the job's arguments:
    `--installed-state-dir`, `--installed-tart-home`, `--installed-socket`. A `mayflyd` given
    them starts nothing and writes nothing when its configuration resolves to another state
    directory or `TART_HOME`, a
    proven refusal (exit 78, or 0 under `--launchd`) that names the commands to run. So a login,
    a crash or a `kickstart` after an edit cannot start the service's daemon in a state directory
    or `TART_HOME` the record does not hold, and a moved place changes the plist's bytes. Both sides read the
    places with one function (`paths::whereabouts`) and compare the paths as the configuration
    writes them (it refuses relative ones): nothing is looked up on disk, so a volume not
    mounted yet is not a mismatch and stays retried. **Not seen:** a link above the state
    directory or `TART_HOME` that is pointed elsewhere. **One case would depend on the
    environment, and install refuses it:** when no `state_dir` is named and the default socket
    path is too long (a long `HOME`), the default is below `TMPDIR`, which the installing shell
    and launchd's job need not share, so the daemon could refuse for ever. Install says to name
    a `state_dir`.

## Consequences

- **A moved place can be seen before the restart that stops the service.** `doctor`'s service
  check fails when the installed configuration no longer gives the places on record, and a
  `mayfly` command that gets no answer at the socket it worked out names the one on record.
  Nothing else warns: whoever runs neither learns of it from the stopped service. A link pointed
  elsewhere is not seen here either.

- **After an edit of a place and a restart, the service stays down and its VMs are unmanaged**
  (for `tart_home`, see the proposed amendment of 2026-12-25)
  until someone puts the old values back and starts it, or runs install. `install --replace`
  then cannot ask the old daemon, so it needs the old values back first, or `--leave-vms`.
  Nothing alerts anyone (decision 3).

- Under launchd the exit status no longer names the refusal; the log does. A refused service
  stays loaded and not running until someone kickstarts it or logs in again.
- A `SIGTERM` from anyone ends the service until the next login or a kickstart, since a clean stop
  is status 0.
- A `mayflyd` older than `--launchd` and the `--installed-*` arguments would exit 64 on the installed plist and be restarted every
  30 s: install the service again after a rollback. No release with a service has shipped.
- Implemented by OPS-01. Pinned by `crates/mayfly-composition/tests/service.rs`, the golden plist,
  `crates/mayfly-cli/tests/service.rs` and
  `daemon::tests::should_say_whether_a_restart_can_mend_each_error_when_asked`.
- What only a Mac can show (that launchd behaves as its manual pages say) is the owner's check.

## Alternatives considered

- `KeepAlive: true`: restarts a refused daemon every `ThrottleInterval` for ever.
- `KeepAlive: {Crashed: true}`: a session that ends with an error would not be restarted.
- A wrapper script that maps codes: a shell between launchd and the daemon, and the signal to
  forward.
- A marker file watched by `PathState`: `launchd.plist(5)` advises against it as race-prone.
- A state directory under `/Library` for the service: needs `sudo`, and a run from a terminal
  would have its own state and lock beside the service's on one Mac.

## Proposed amendment 2026-12-25 (the orchestrator's, OPS-01C), not accepted

It extends ADR 0026 decision 2, which keeps the external epoch floor in `TART_HOME` alone. A full
disk at the start still only warns, but no longer because nothing depends on the write. Built:

- **Two more sources of the floor.** The mark, `images/epoch-floor.json` in the state directory,
  is raised by every kind of run, a terminal run and `--role data` included: the file in
  `TART_HOME`, then the mark, then the history. A mark that cannot be written fails the raise and
  ends the run (`--role data` asks for no session while either file does not read), unlike the
  history's note. A data plane starts at
  the highest of the three, whichever home the history holds it for, and of the files of the
  former homes it can read; a journal behind that is safe mode (`epoch_below_floor`). Every run
  reads the history. A former home found ahead of the session while it runs ends the session, and
  the next is entered above it. Pinned by
  `crates/mayfly-composition/tests/daemon.rs::should_start_at_the_noted_floor_when_the_floor_file_is_behind_it`,
  `should_start_at_the_noted_floor_when_mayflyd_is_run_from_a_terminal`,
  `should_stay_in_safe_mode_when_the_journal_is_behind_the_mark`,
  `should_enter_no_session_when_the_mark_cannot_be_written`,
  `should_start_in_safe_mode_when_a_former_folder_is_ahead` and
  `should_end_the_session_when_a_former_folder_comes_back_ahead_of_it`.
- **A replacement that moves `TART_HOME` needs no drain.** It amends decision 5 for a change of
  `TART_HOME` alone: with VMs running there, or a daemon that cannot be asked, `install
  --replace` goes through when the former folder is there and reads, and the history of places
  lists it under the id it holds (the install notes it if no run did). Running jobs go on, and
  the new daemon manages what is in that folder, a half-built base included. It is refused when
  the folder does not read or another folder took its path. A folder that is gone keeps decision
  5's refusal. A change of the state directory is refused as before for VMs, and also while the
  daemon there is building a base, which only its own records name
  (`should_refuse_to_move_the_state_directory_when_a_base_is_being_built`); `--leave-vms` leaves
  both. Pinned by
  `tests/service.rs::should_replace_without_a_drain_when_the_former_tart_folder_is_there`,
  `should_list_the_former_folder_when_its_replacement_finds_it_unrecorded`,
  `should_refuse_the_replacement_when_the_former_tart_folder_does_not_read` and
  `should_refuse_the_replacement_when_another_folder_took_the_former_ones_path`.
- **An edited `tart_home` starts.** A home with no floor file is refused only when this host holds
  something of mayfly's in it: a record of bases that names it or no home, or the history's floor
  for that very path. With no floor in the history at all (a lost history, or a host that only an earlier
  version ran from a terminal),
  any recorded base refuses, another home's too. A service run with another `tart_home` than it
  was installed for starts; `--installed-state-dir` alone still refuses. A
  `service install --replace` that changes only `TART_HOME` needs no drain (next bullet). Pinned
  by
  `crates/mayfly-composition/tests/daemon.rs::should_start_in_an_empty_folder_when_another_folders_record_has_bases`,
  `should_refuse_a_former_folder_without_its_floor_when_its_own_record_has_bases`,
  `should_refuse_a_folder_that_held_a_floor_when_it_is_empty_and_lost_its_floor` and
  `should_refuse_an_empty_folder_when_the_history_is_lost_and_another_folder_has_bases`.
- **Every run notes its home before it makes anything there** (the orchestrator's choice): the
  service's, a terminal's and `--role data` alike, its path, its `mayfly-home-id` and its floor in
  `places.json`, under the user's `~/Library/Application Support/mayfly` (made by a terminal run
  too). A home that no run noted is forgotten at the next edit of `tart_home`, and its VMs are
  then read as gone (`formal/recovery.qnt`: `noVmInAForgottenHome`, and its control
  `runNotingNothingLosesItsHomeViolatesTest`). A terminal run or `--role data` that cannot write
  the note ends; the service goes on over a failure that may mend, and holds as below. Nothing is
  removed from the file: each state directory, host and home it has seen keeps an entry of some
  hundred bytes, throwaway ones too. It has no size limit. Pinned by
  `crates/mayfly-composition/tests/daemon.rs::should_list_every_folder_when_terminal_runs_used_three`,
  `should_keep_a_terminal_runs_folder_listed_when_the_service_goes_back_from_it` and
  `should_end_before_making_anything_when_a_terminal_run_cannot_note_its_home`. A run without
  `HOME` is refused, as it has nowhere to note to.
- **A former home's half-built bases are settled there.** At start, and every minute until it
  succeeds, each former home's set-aside record goes through the start-up recovery's table, by
  that home's listing, while the folder holds the id the record is named for: a base being made or
  retired is stopped, deleted and forgotten when its identity holds. A `Ready` base is kept for a
  move back, a quarantined one is left to the operator. The start waits at most 10 s for the first
  try. Modelled by `formal/image_homes.qnt`'s `settleAside`; pinned by
  `tests/tart/images.rs::should_delete_a_half_built_base_when_its_record_is_set_aside`.
- **`vm list` and `status` say which folder a VM is in**, when more than one is used: optional
  fields (`tart_folder`, `vm_folders`) that an older client ignores. Under `--role control` they
  are absent. Pinned by
  `tests/tart/homes.rs::should_say_which_home_each_vm_is_in_when_one_is_later_unread`.
- **A forgotten home is listed as unread.** A base record set aside for a home that is neither in
  use nor listed by the history (or the record in use, while it still names one), with a base in it or none, keeps the inventory incomplete and admission closed. Pinned by
  `crates/mayfly-composition/tests/daemon.rs::should_start_no_job_when_a_record_is_of_a_folder_the_history_forgot`.
- **A folder gone for good is given up by name** (decision 10's `--leave-vms`; the orchestrator's
  design with an advisor). The history's entry gets when, and the list of clone names the folder's
  record of bases held, less any a remaining folder holds on disk; no run adds to it. The command
  reads no journal and runs no `tart`, and writes nothing when the folder or its VMs may still be
  there, when what is lost cannot be told, or, without `--leave-vms=<path or id>`, when more than
  one folder is lost. The next recovery over a trusted, complete inventory records each live
  attempt on the list that no listed folder shows as given up (`attempt_abandoned`), before the
  inventory; a name shown all the same is quarantined, and a journal behind the history only
  proposes it. A given-up folder gets one listing of its `vms` and a read of its id file, and no
  `tart` call. Pinned by
  `tests/service.rs::should_give_the_folder_up_with_its_names_when_told_to_leave_the_vms`,
  `should_give_nothing_up_when_the_folder_reads`,
  `should_give_nothing_up_when_the_folder_at_the_path_holds_its_vms`,
  `should_give_nothing_up_when_what_is_lost_cannot_be_told`,
  `tests/daemon.rs::should_record_the_job_lost_and_serve_on_when_its_folder_was_given_up` and
  `mayfly-control`'s `tests/store/recovery.rs::should_abandon_once_and_assert_no_outcome_when_the_vm_was_left_behind`,
  `should_quarantine_and_never_abandon_when_a_left_name_is_shown` and
  `should_only_propose_the_abandonment_when_the_journal_is_untrusted`.
- **Limits.** A folder lost together with its record of bases and the history leaves no trace. A VM
  moved by hand into a folder mayfly never worked in is read as gone, as is one moved into a folder
  that is then forgotten or given up and that no listing showed. A copy of a managed VM cannot be
  told from it. A clone that was still running when mayflyd was killed, its base evicted before a
  listing showed the VM, loses its name from the record; the next listing notes it again, so only a
  folder lost in between reads it as gone (until CP-26 locks the base for that clone; a lock counts
  only for the folder in use). A build older than the mark does not raise it, so after a downgrade it can be
  behind. Going back to a folder that has lost its floor file is not modelled.
- **The note is tried before a session is entered.** In the service's run a note that fails does
  not stop it: the session is entered all the same, as the floor file in `TART_HOME` holds its epoch, and the note
  is retried.
- **A hold until the floor is noted.** No VM is reserved, cloned, started, granted or launched,
  every scale set is told 0 and no image base is built; pulls, evictions and deletes go on. Pinned
  by
  `crates/mayfly-composition/tests/daemon.rs::should_make_no_vm_until_the_floor_is_noted_when_the_records_cannot_be_written`,
  `crates/mayfly-composition/tests/daemon.rs::should_build_no_base_until_the_floor_is_noted_when_the_records_cannot_be_written`
  and, for what a scale set is told,
  `crates/mayfly-control/tests/store/reconciler.rs::should_advertise_no_prepared_vm_when_the_closing_is_not_yet_lifted`.
