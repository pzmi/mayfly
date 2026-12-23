# Security

SEC-01 writes mayfly's threat model here (plan §13: assets, actors, boundaries, mitigations
with their tests, residual risks). Until it lands, this file records the limitations decided
so far, each with the decision behind it and the test that pins the behaviour.

## Limitations

### A squatter on the metrics port (RT-04, ADR 0092; owner, 2026-12-21)

The metrics endpoint is opt-in (`[metrics] listen`) and binds a loopback address only. Every
local user can bind a loopback port, so:

- **Any local user can hold the port first**, by accident or on purpose. `mayflyd` then refuses
  to start (exit 73), naming the setting, before the journal, the host id or the epoch floor
  exist. Pinned by
  `crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_and_write_nothing_when_the_metrics_port_is_taken`.
- **Under launchd `KeepAlive` that is a crash loop**, and ADR 0031's crash-loop detection
  (OPS-05, planned) can then start the host in safe mode: an unprivileged local user can stop
  the runner service on a host with metrics configured.
- **The operator recovers by freeing the port or changing `[metrics] listen`** (another port, or
  removing the key, which turns the endpoint off).
- **Considered and rejected:** starting without metrics, raising an ERROR and showing the
  endpoint as configured but unbound in `status`. The owner kept the refusal, because a
  configured endpoint that is silently absent hides the daemon from an external dead-man alert
  on its metrics.
- **A squatter can serve spoofed metrics.** The endpoint is not authenticated in either
  direction: mayfly does not authenticate the scraper, and the scraper cannot tell mayfly's
  answer from another process's on the same port. A metric is a signal to look, never proof:
  `mayfly status` over the `0600` operator socket (its peers limited to the daemon's uid,
  pinned by
  `crates/mayfly-composition/tests/operator.rs::should_refuse_every_request_when_the_peer_is_not_an_operator`)
  is the authority on what the daemon holds.

### Refused jobs of a public repository fill the pool's count at GitHub (CP-11, ADR 0090; owner, 2026-12-22)

**Before a pool's `allowed_repositories` names a public repository, set `cancel_refused_runs = true`
on that pool.** The rule holds until IMG-03 (the refusal sink) lands. mayfly does not enforce it or
warn about it: it does not read a repository's visibility.

- **Why.** A pull request from a fork is refused: it starts no VM and gets no runner of its own
  (pinned by
  `crates/mayfly-control-domain/tests/reconcile.rs::should_reserve_nothing_when_the_assigned_jobs_are_refused_or_pending`).
  But GitHub counts it against the pool's `maxCapacity` until it is gone, by default when GitHub
  gives up on it at its third release. So anyone who can open pull requests can keep the pool's
  trusted jobs from being assigned. A private repository without outside contributors is not
  exposed.
- **What the setting does.** mayfly asks GitHub to cancel the run of each refused job. A cancel is
  one answered request for each refused job: whatever GitHub answers, it is not asked again, and a
  lost answer is. (Pinned by
  `crates/mayfly-control/tests/store/listener.rs::should_cancel_each_refused_run_once_when_the_option_is_on`
  and `should_hold_cancels_and_ask_again_when_a_cancel_answer_is_lost`.)
- **What it costs.** The GitHub App needs "Actions: Write" on the pool's repositories instead of
  "Actions: Read". The whole workflow run is cancelled, so its jobs on other runners, GitHub-hosted
  ones included, stop too. It applies to every refusal, not only a fork's: also a run whose event or
  repository is not allowed, one that cannot be classified, and one whose lookup failed, which may
  be a trusted job's: at once on a definite answer such as 404, after three tries in a row without
  an answer. (Pinned there by `should_refuse_a_job_at_once_when_its_run_is_not_found` and
  `should_refuse_a_job_when_its_lookups_stay_unavailable`.)
- **What is left.** A refused job still holds its place until its run is looked up and the cancel
  takes effect, and a cancel GitHub refuses is not asked again. An assignment that names no repository
  gets no cancel request: it is recorded refused, and holds its place until GitHub's release.
  (Pinned there by `should_record_refused_without_a_call_when_a_cancel_can_never_be_sent`.)
- **What it is not.** A trust boundary: GitHub may still hand a runner started for a trusted job a
  fork's job assigned beside it. The in-guest hook that fails such a job before any step is IMG-02's,
  not built yet.

### What the image manifest check does not cover (OPS-10; the rule is ADR 0091 decision 8, owner, 2026-12-21)

A pool's image manifest carries the runner's checksum, so whoever can write it chooses the runner.
`mayflyd` refuses to start (exit 78), in every role, when a manifest is writable by group or
others, and `mayfly doctor` reports the same, judged on the opened file that is then read. Pinned
by `crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_when_a_manifest_is_writable_in_the_all_role`
(and `_control_role`, `_data_role`), `tests/manifest.rs::should_refuse_the_manifest_when_group_or_others_can_write_it`
and `crates/mayfly-cli/tests/operator.rs::should_fail_doctor_when_a_pool_manifest_is_writable`.

It judges the file's own permission bits and nothing else. **None of the following is refused:**

- **A directory above the manifest that others may write.** Whoever can write it can put another
  file, with any mode they like, in the manifest's place (in a sticky directory, only the file's
  owner, the directory's or root can).
- **A file owned by another user.** An owner who is neither root nor the service user can write
  the manifest, or give themselves write access, whatever its mode says now.
- **A symlinked manifest.** The link is followed and its target judged (pinned by
  `tests/manifest.rs::should_judge_the_target_when_the_manifest_is_a_symlink`). Whoever can
  replace the link, or a directory on either path, chooses the target.
- **A FIFO at a manifest's path.** `mayflyd` opens it and waits at start for something to write
  to it: no refusal and no ready line. `mayfly doctor` does not open what is not a regular file
  and warns instead (pinned by
  `crates/mayfly-cli/tests/operator.rs::should_warn_without_opening_it_when_a_manifest_is_not_a_regular_file`).
- **Access the mode bits do not show**, such as a macOS ACL: mayfly reads no ACL.
- **A change after the start.** The manifests are read once, when the process starts, and that
  reading is used until it stops.
- **The configuration file.** It names each manifest and may pin runner checksums
  (`[images.runners]`), and it is read whatever its mode.

Keep the configuration, the manifests and the directories above them writable only by root or the
service user.

### The link between split roles trusts the daemon's user (LNK-01, ADR 0094; experimental)

`mayflyd --role control` and `--role data` meet on `<state_dir>/link.sock`, which carries JIT
configs one way and directives that delete VMs the other. The socket is `0600` in a private
directory and each end admits only a peer of its own effective uid, pinned by
`crates/mayfly-composition/tests/link_socket.rs`. Nothing else authenticates a peer: **a process
that already runs as the daemon's user can pose as either plane**. Such a process can read the
state directory and whatever App key source that user can read, so the socket adds no new holder of
power; `--role all`, the default, opens no such socket. Both planes must run as the same user: **the
split is no privilege separation**, and a compromised data plane is a compromised daemon. A peer of
that user can also hold the real data plane back, 10 s for each connection it opens and leaves silent.
The split roles are experimental (ADR 0094 lists what is missing).
