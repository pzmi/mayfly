# 0094. Split roles: the two planes as two processes over a Unix socket

Date: 2026-12-22

## Status

Accepted (owner, 2026-12-22). It amends decision 3 of ADR 0091 and, by decision 6, ADR 0031, for the
split roles only.

**The split roles are EXPERIMENTAL** (owner, 2026-12-22): `--role all` is the supported way to run
mayfly, and the README does not name the others. They are promoted once a macOS hardware check has
passed, a service install exists for two processes (OPS-09), a session can be served during a long
effect (LNK-04), OPS-05 covers a data plane that flaps, and a hung peer is noticed (LNK-03).

What the owner was shown and accepted: a lost data plane is waited for, never a reason to exit; both
planes run as one user, so the split adds no security barrier; Ctrl-C in a shared terminal stops the
data plane at once and idle VMs stay; the bounds of decision 9; the names of decision 10. The rest is
the implementer's, noted by the orchestrator and not put to the owner before this record: that the
control role probes its host (decision 3), the dependency allowlist (decision 8), the order and
the spacing added in review (decisions 5 and 11), and passing over a hello whose epoch floor has no
successor (decision 5).

Told to the owner on 2026-12-22, after the acceptance: an image download can block new work for up to
two hours, not the one hour named when they accepted (Consequences). They have not objected so far.

## Context

Plan §3.3 gives the link a second transport, a Unix socket, so that `mayflyd --role control` and
`mayflyd --role data` run as two processes of one host and one can die without the other. The
frames, the endpoints and the fencing exist (ADRs 0010, 0014, 0042). Left open: who holds which of
the host's locks and files, who may use a socket that carries JIT configs one way and delete
directives the other, and what each process does when the other goes away. ADR 0091 lets the
all-in-one daemon exit when a link ends before recovery completed, which would let a dying data
plane take the control plane with it.

## Decision

1. **`--role all` stays the default and does not change**, apart from one more lock file
   (decision 3). Both processes of a split read the same configuration file.
2. **The control plane is the server.** It binds `<state_dir>/link.sock`, always there: no
   environment variable moves it, so two processes started differently still meet. It is opened as
   the operator socket is: `0600`, in a directory private to the daemon's user, only a stale socket
   of that user replaced. **Each end admits only a peer of its own effective uid**, read from the
   connection: the control plane because it hands out JIT configs, the data plane because it obeys
   deletes. There is no other authentication; root and the daemon's own user are trusted, as they
   are with the journal and the App key. So **both planes must run as the same user, and the split is
   no privilege separation**: it isolates faults, not trust.
3. **Who holds what.**

   | | `control` | `data` | `all` |
   |:--|:--|:--|:--|
   | `mayflyd.lock` | yes | | yes |
   | `mayflyd-data.lock` | | yes | yes |
   | journal, operator socket, metrics, GitHub and its key | yes | | yes |
   | `host-id` | writes it | reads it, waits for it | writes it |
   | epoch floor, base registry, shims, `TART_HOME`, every `tart` call | | yes | yes |

   So no two control planes and no two data planes share a state directory, in any mix of roles.
   The data plane still stores nothing durable but its floor and its registry (ADR 0087); its lock
   file holds a pid. The control role reads its host's memory, disk, CPUs, boot id and `tart_home`
   itself, as they are one host's, and never runs `tart`. **That is an exception to plan §3.1**,
   where the host is the data plane's to observe; it ends when the data plane reports these facts
   before a run is sized, which a control plane of many hosts needs anyway.
4. **Framing.** A four-byte big-endian length, then the encoded frame. A length over 4 MiB closes
   the connection, as nothing after it can be framed; a frame cut short by the peer's death is
   dropped; bytes that are not a frame are discarded and counted, as on every transport. **This is a
   wire surface**: the framing is frozen, and the limit is never lowered; it is raised in the
   receiver one release before any sender uses it.
5. **A lost peer is waited for.** The control plane begins a run when a data plane it can serve has
   said hello, judged before anything is journaled; when that link ends, at any point, the run is
   over and the next begins with the next data plane: a newer epoch, a full recovery. It never
   exits because of a data plane. A hello whose epoch floor has no successor is passed over, like one
   of another host. The data plane keeps its ledger and connects again, waiting as decision 9 says. A
   refused handshake, a floor that cannot be written or, at its start, its own floor with no successor
   ends it. A data plane that dies right after
   its hello has begun a run, and no check before the journal could rule that out, so the control
   plane spaces its runs by the same waits while sessions stay short.
6. **Stops.** SIGTERM ends either alone; VMs keep running (ADR 0037). Ctrl-C's graceful stop
   (ADR 0031) is the control plane's, and is immediate when no data plane is connected, since it
   can delete nothing. A data plane stops at the first Ctrl-C. **In a shared terminal one Ctrl-C
   reaches both** (this amends ADR 0031 for the split roles): the data plane stops at once, so the
   control plane's graceful stop has nobody to stop a VM and ends at once, and idle VMs stay until
   the next start. (Note, 2026-12-23, RT-05b: the stop now also removes idle runners at GitHub and
   follows jobs; ADR 0031's last section says what that means here.)
7. **Deadlines outside the executor** read the control plane's clock through the session's
   handshake, as the executor does: the expiry of JIT configs too, in both roles that have a data
   plane.
8. `architecture.toml` allows `mayfly-adapter-link` Tokio's `net` and `io-util`, for the socket, and
   `macros` and `rt` in its tests.
9. **Bounds.** A frame holds at most 4 MiB. A connection has 10 s to say hello. A reconnect waits
   100 ms, doubling to 5 s, and 100 ms again after a session that lasted 5 s or more; so does the
   control plane before its next run.
10. **Names that are permanent**, as a flag or a config key is: `link.sock`, `mayflyd-data.lock`, and
    the data role's ready line on stdout, `mayflyd data plane ready host=<id> epoch=<n>`.
11. **The data role touches nothing in `TART_HOME` but the directory itself before a control plane
    answers.** An older `mayflyd` does not take `mayflyd-data.lock`, so that lock cannot keep a new
    data role from retiring a base the older daemon is making. What answers on `link.sock` is a
    `--role control`, which holds `mayflyd.lock`, so no all-in-one daemon of any version runs beside
    it. Only then does the data role recover its bases and take its first inventory, and only after
    both does it say hello. What this does not cover: a control plane that is stopped after its answer
    and before that recovery has finished, with an older all-in-one daemon started in its place.

## Consequences

- Killing the data plane alone is recovered by the control plane that stayed up: in-flight
  directives become `Unknown`, the next session's inventory settles them (F31). Pinned by
  `mayfly-cli`'s `tests/e2e_mayflyd/walking_skeleton.rs::should_carry_the_attempt_on_and_run_its_job_when_the_data_plane_alone_is_killed_mid_clone`
  and `mayfly-composition`'s `tests/daemon.rs::roles`; the peers by `tests/link_socket.rs`; the
  framing and the link contract by `mayfly-adapter-link`'s `tests/uds.rs`.
- While no data plane is connected the control plane serves its operator (`run.ready` false) and
  takes no job.
- **A data plane that hangs is not noticed.** A stopped or wedged process keeps its connection, so
  the run stays `ready` and its directives only time out, with no limit in time. LNK-03 adds a
  liveness check, model first.
- The executor finishes its effects in flight before it says hello again, so a control plane
  restarted during a long image pull takes no job until that pull ends: up to an hour for one
  download, and a second hour when the first fails its check and is fetched again (LNK-04).
- A data plane that keeps dying after its hello still costs the journal a run each time: with the
  waits, at most one every 5 s once they have grown. OPS-05's crash-loop count sees process starts,
  not runs, and will not see it (noted there).
- Connections are greeted one at a time, so a process of the daemon's own user that connects and says
  nothing delays the real data plane by up to 10 s for each connection. Accepted: such a process can
  already stop the daemon.
- A floor with no successor is an error of the data plane, whose file it is: it exits 1 at its start
  with `epoch_exhausted`, as `--role all` does, and nothing repairs the file by itself. The control
  plane logs `data_plane_epoch_floor_exhausted` for a peer that says such a hello anyway, and stays.
- SIGTERM and Ctrl-C are not heard while the data plane starts: in `--role data` and `--role all`
  alike, a slow start-up (its base recovery and first listing) finishes before the stop is seen.
- A data role whose start-up recovery takes longer than 10 s misses its first hello and connects once
  more.
- **Rolling back or changing roles: stop the data role first.** An older build knows neither the
  second lock nor the socket, and would run its own data plane beside a live one.
- The control plane alone cannot name a listed image whose disk did not measure in its start-up
  sizing report.
- A socket path longer than the system's limit (103 bytes on macOS) is refused with exit 73; a
  shorter `state_dir` or `--role all` avoids it.
- `formal/link.qnt` had a data plane that restarts alone; it gains the control plane that does
  (`cpRestart`): session and JIT broker lost, the data plane alive in its older epoch. The other
  models do not change.

## Alternatives considered

- The data plane as the server: the side that restarts with the VMs' lifetime would own the
  address, and the control plane, which mints the epoch, would have to poll for it.
- A configuration key for the socket's place: one more thing to agree between two processes, for a
  need nobody has; it can be added later.
- One lock for both roles: two data planes would both answer the same directives.
- A token on the socket besides the uid: whoever runs as that uid already reads the App key's
  source and the journal.
- Keeping one run across data planes: `HostRun` would mint twice in a run, a model change that buys
  nothing a new run does not give.
