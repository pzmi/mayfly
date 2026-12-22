# 0093. A delivery worker wakes when a marked stream falls due

Date: 2026-12-22

## Status

Accepted (owner, 2026-12-22), with the retry load measured below and GH-14 as its follow-up.

## Context

A durable consumer (`doc/event-store.md` §5) is woken by a kick after a commit and by a coarse
catch-up every 60 s. Neither happens when a lease ends or a backoff passes. After a SIGKILL of a
`mayflyd` whose attempt saga held its 30 s lease on an attempt's stream, the next run's saga could
not claim the stream, its kick was used up, and the attempt waited for the coarse catch-up: about a
minute instead of the lease's rest (E2E-02's finding 5; reproduced and confirmed in LNK-01). A
failed `handle` waited the same way, whatever `retry_at` its backoff chose.

## Decision

- The `DeliveryLedger` port gains `due_in(consumer)`: by the store clock, how long until a stream
  marked past its checkpoint can be claimed (the later of its lease's end and its `retry_at`, the
  least over the streams), `None` when nothing is marked. It is a hint: it takes no lease and the
  claim judges again.
- The one loop of every durable consumer (`mayfly-composition::consume`) asks it after each turn
  and wakes at that instant, or at a kick, or at the coarse catch-up, whichever comes first. The
  wait is at least 100 ms and doubles, up to the coarse timer, while the store fails.
- A dead holder's lease is still waited for, never expired early.

## Consequences

- An attempt whose saga died holding its lease goes on when the lease ends: at most 30 s after the
  kill (about four minutes for the registration manager's stream, whose lease is longer).
- A consumer that fails is retried after its backoff (100 ms doubling to 60 s, with jitter), as the
  worker's configuration always said, not once a minute. Measured: a stream that keeps failing is
  handled about 10 times in its first minute and about 3 times a minute after that (it was once a
  minute). **The load is per failing stream**, not per outage: an outage that fails the streams of 20
  registrations costs about 200 handles in its first minute and about 60 a minute after, each with
  the GitHub calls it makes.
- A GitHub rate limit is retried like any other failure: its reset, or a `Retry-After` longer than
  the call budget, does not yet become the stream's `retry_at`, so a limited stream asks again before
  GitHub allows it (GH-14).
- One more read of the store after each turn. Every adapter implements `due_in` (DC-29; the
  `AlwaysDueLedger` control fails it); PostgreSQL's (ES-09) uses the same statement.
- Pinned by DC-29, `mayfly-composition`'s `consume` tests and
  `tests/daemon.rs::placement::should_carry_the_adopted_attempt_on_when_the_killed_runs_saga_lease_ends`.

## Alternatives considered

- Expire the dead run's leases at start, under the state-directory lock: faster by up to 30 s on
  SQLite, unsound on PostgreSQL, where that lock excludes no other holder.
- A shorter coarse timer: polls the store on the healthy path, and still waits half its period.
- A shorter lease: `handle` deadlines are cut from it, and the gap at its end would remain.
