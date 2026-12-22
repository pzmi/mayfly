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
