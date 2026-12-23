# 0031. Service modes and the internal watchdog

Date: 2026-11-09

## Status

Accepted (owner, 2026-11-09)
Amended 2026-11-12 (owner, RT-05): Ctrl-C in a terminal escalates, its first press a graceful
stop of the host's idle VMs (see the amendment below).
Amended 2026-12-22 (owner, ADR 0094) for the experimental split roles only: Ctrl-C in a terminal that
`--role control` and `--role data` share reaches both; the data plane stops at the first press, so the
graceful stop ends at once and idle VMs stay until the next start. `--role all` is unchanged.
Amended 2026-12-22 (owner, RT-05b): the graceful stop removes listening runners at GitHub and
follows real jobs to their end (see the last section).
Amended 2026-12-23 (owner, ADR 0095): decision 1's "no flag changes the daemon's semantics"
no longer holds for `--launchd`, which changes what one end of the process reports.

## Context

mayfly runs on a developer's Mac and on unattended servers. Tart and Virtualization.framework
need a user session, the Keychain is per user, and a wedged daemon that still holds its lock is
invisible to a service manager that only restarts exited processes (`doc/domain-model.md` OD16,
OD17).

## Decision

1. **Two ways to run, one binary and one config.** Locally, `mayflyd` runs in the foreground,
   started by hand (logs to stderr; Ctrl-C runs the shutdown policy P24). On a server, launchd
   starts it automatically: a LaunchAgent in an auto-login session for v0.x, with `KeepAlive`,
   `ThrottleInterval` and `ExitTimeOut`, installed by `mayfly service install`. No flag changes
   the daemon's semantics between the two.
2. **Internal watchdog plus `KeepAlive`.** Every supervised loop (listener, delivery workers,
   reconciler, store writer) heartbeats; a stall longer than T_wd exits with a distinct watchdog
   code and launchd restarts the daemon; a crash loop starts straight into safe mode. Exit codes
   distinguish lock refused, watchdog and invalid config, so a refused second instance is not
   restarted forever. `mayfly_heartbeat_timestamp_seconds` is served on the loopback metrics
   endpoint and the runbook documents an external dead-man alert.
3. `doctor` fails when the host may sleep; host wake is handled anyway (P22).

## Consequences

OPS-01 (plist, install, doctor), OPS-05 (watchdog, exit codes, heartbeat), RT-02 and RT-04
implement it; F40 pins it. A LaunchDaemon is a later ADR after a prototype.

## Alternatives considered

- `KeepAlive` only: misses hangs.
- A LaunchDaemon now: Keychain and GUI-session risks before a prototype.

## Amended 2026-11-12 (owner): terminal mode's escalating Ctrl-C (RT-05a)

Context: decision 1 made Ctrl-C run P24, which leaves every VM running under its shim for the
next start (ADR 0037): right for a service manager's restart, wrong for the owner's primary
deployment, `mayflyd` run by hand from a terminal and stopped with Ctrl-C, where "stop" means
"stop working here" and VMs left running hold the machine's memory until the next start. The
owner decided (2026-11-12) how Ctrl-C stops; the planner's choices below are marked.

1. **The first Ctrl-C (SIGINT) is a graceful stop.** Admission closes and nothing more is
   acquired; idle and Prepared attempts are retired and their VMs stopped and deleted with
   their full ownership proof (ADR 0026), never a base and never a foreign or unrecorded VM;
   Busy attempts are waited for up to `[shutdown] busy_wait`; durable writes finish, the run's
   end is recorded, the state-dir lock is released and the daemon exits 0.
2. **The second Ctrl-C prints a warning** on stderr that the next one forces the stop.
3. **The third Ctrl-C is exactly SIGTERM**: P24, VMs left under their shims, the unsettled
   state recorded for the next start, within the 25 s loop bound and 5 s of runtime shutdown.
4. **SIGTERM stays P24**, directly and unchanged: a service manager's stop never waits.
5. **`[shutdown] busy_wait`** (a duration, default 30 minutes) bounds the graceful stop from
   the first Ctrl-C; when it runs out, the stop takes P24's path as the third Ctrl-C does.
   The key is optional; an older build that does not know it refuses the file as it refuses
   any unknown key (ADR 0046), loudly, rather than stop otherwise than configured.

Decision 1's "no flag changes the daemon's semantics" stands: there is no mode flag; the
signal chooses. Planner's choices (RT-05a):

- **Admission closes in memory, for the stopping run only.** The reconciler plans the host as
  draining (nothing reserved, started or granted there; prepared attempts retired `drain`;
  unstarted reservations released at once) without a drain on the host's stream, so a forced
  stop or a crash leaves nothing the next start must undo (the capacity inputs the stopping
  passes record are re-planned by the next run's passes), and an operator's own `host drain`
  is never cancelled by a stop. No event, field or protocol message is added: an older build
  reading the journal is unaffected.
- *(Replaced by the amendment of 2026-12-22, RT-05b.)* **Granted and listening runners wait**, as a busy one does (bounded by `busy_wait`, then
  P24): their runner is deregistered before its VM stops (P11), which needs GitHub; RT-05b
  adds them to the stop's retirements with their deregistration.
- **The stop is settled** when no lease is left on the host but quarantined ones: a lease is
  released only once its VM's deletion or loss is observed, and a quarantined VM is an
  operator's case, never deleted automatically (ADR 0025), so the stop leaves it recorded.
- **Safe mode has no graceful stop**: no destructive effect may run there (I29), so the first
  Ctrl-C is P24 at once, as is a graceful stop that meets a stored kind this build cannot
  decode. Before recovery completes, the stop waits for it (bounded by `busy_wait`).
- **`busy_wait` bounds the whole stop**, idle deletions included: a delete whose outcome stays
  unknown cannot hold the terminal past it.
- Listening and granted runners' retirement with their deregistration (P11) and the Busy wait
  over real jobs are RT-05b's, with GitHub.

Consequences: `formal/recovery.qnt` models the graceful stop (`ctrlC`, `stopRetireWith`,
`gracefulExit`, the invariant `gracefulStopSettles`, two negative controls) and
`formal/lifecycle.qnt` names its retirement and its cut by P24 in two scenarios; pinned by
`crates/mayfly-composition/tests/daemon.rs` (`placement::should_delete_the_idle_vms_and_exit_when_ctrl_c_is_pressed_once`,
`should_force_p24_when_ctrl_c_is_pressed_a_third_time_during_the_wait`,
`should_take_p24_when_the_busy_wait_runs_out`), `supervise::tests::should_escalate_to_p24_when_ctrl_c_is_pressed_three_times`
and `mayfly-control`'s `tests/store/reconciler.rs::should_retire_and_admit_nothing_on_its_host_when_the_run_stops`.

## Amended 2026-12-22 (owner, RT-05b): runners and real jobs during the graceful stop

Status: **Accepted (owner, 2026-12-22)**, proposed by the implementer. It carries out what the
amendment of 2026-11-12 left to RT-05b and replaces one of its planner's choices: granted and
listening runners no longer wait for `busy_wait` to run out.

Context: until now the graceful stop retired prepared VMs only. A runner that listened for a job,
the usual state of an idle pool with demand just gone, held the stop for the whole of `busy_wait`,
and its VM was then left running.

Decision, as put to the owner and accepted:

1. **A listening runner is removed at GitHub first** (P11), and its VM is deleted only after the
   answer.
2. **A runner still starting up finishes starting, then is removed** as in 1.
3. **A job is followed to its end.** The listener and the job facts run until the stop ends.
4. **`busy_wait` still bounds everything.** When it runs out the stop is P24: VMs stay under their
   shims, and the next start goes on from what is recorded.
5. **The third Ctrl-C still forces the stop.**

And the wait of CP-12 (owner, the same day: "Keep 5 minutes", for stops and drains, no setting): a
runner GitHub calls busy keeps its VM, since the job may be one whose start mayfly has not read yet,
and is asked again only 5 minutes later, unless its job is seen to end.

The implementer's, within that:

- **A granted attempt is retired at once.** No runner is registered for it.
- **Why an activation is finished and not cut.** While its launch is in flight the attempt refuses a
  retirement, and once a config may be minted a runner may exist that only GitHub can remove. That
  is not so at every point: before its registration is requested nothing exists at GitHub and the
  attempt would accept the retirement. The stop finishes it all the same (a known limitation,
  below).
- **P12's grace runs inside the stop.** A runner that exited with no known job is waited for as in
  normal running, 5 minutes by default.

Costs to the operator:

- A listening or activating runner can still be given a job after the Ctrl-C. The stop then waits
  for that job, and past `busy_wait` its VM is left running.
- A wrong busy answer (a job just cancelled, for example) adds about 5 minutes.
- A GitHub that does not answer, or a degraded scale set, can use the whole of `busy_wait`.
- A runner that exited with no known job can hold the stop for its 5-minute grace.
- A trusted job whose VM the stop retired, or that GitHub assigned during the stop, waits for the
  next start. No test pins this.

Known limitations, each with its card:

- **An activation whose registration was never requested is not retired** (CP-14). While its scale
  set is degraded nothing is minted, so it stays `Activating` with no directive, no JIT config and
  no runner, and holds the stop until the scale set recovers or `busy_wait` runs out. An operator's
  host drain waits for it in the same way. Read in the code; no test.
- **The stop still advertises room** (CP-15). "Nothing more is acquired" in the amendment of
  2026-11-12 holds for VMs: none is reserved, started or granted. It does not hold at GitHub. The
  scale set stays open and its `maxCapacity` still counts every live lease, the ones being deleted
  included, so GitHub can assign jobs up to it while the stop runs. Where GitHub offers jobs instead
  (Enterprise Server, not planned: GH-15), mayfly can still acquire them.
- **`mayfly status` does not say that a run is stopping**, nor what it waits for (RT-10).

**Under the split roles** (ADR 0094 decision 6, the owner's; what follows is how RT-05b meets it, no
new decision). A Ctrl-C that reaches the control plane alone stops as `--role all` does. One that
reaches both planes ends the stop at once, as does a data plane that leaves later in the stop: no job
is waited for, and VMs stay until the next start. The control plane may by then have removed an idle
runner at GitHub or asked for a VM's deletion, so such a VM can stay without its runner; what was
recorded is the next start's to finish.

No event, configuration key or protocol message is added; an older build reads the journal as before.

Consequences: `formal/recovery.qnt` (`stopDeregisterWith`, `stopJobStartedWith`, `jobEndsWith`,
`stopJobOverWith`); pinned by `crates/mayfly-cli/tests/e2e_mayflyd/terminal_stop.rs`,
`crates/mayfly-control/tests/store/activation/stop.rs` and
`crates/mayfly-control-domain/tests/reconcile.rs::should_retire_every_attempt_without_a_job_when_the_run_stops`.
