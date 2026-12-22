# 0028. Scale sets only with prepared unregistered VMs

Date: 2026-11-09

## Status

Accepted (owner, 2026-11-09); amended by 0048 (the registration token as an auth-chain step
only; accepted by the owner, 2026-11-10: "Ok"); amended 2026-12-22 (CP-11: demand counts
trusted jobs that wait; accepted by the owner that day).

## Context

Plan §7.3 kept a classic mode (`config.sh --ephemeral` with a registration token) as a smoke
test and fallback, and plan §7.2 counted registered-idle runners (`warm_registered`) in demand.
Classic mode is a second registration path, a second token kind and a demand signal that is not
GitHub's. Registered-idle standby runners hold a live credential ahead of demand and can be
given a job that was then cancelled ("poisoned idle"); one prepared macOS VM halves a host
(`doc/domain-model.md` OD8, OD18).

## Decision

1. **Scale sets only.** Demand comes only from GitHub Runner Scale Sets with JIT runners. There
   is no classic or `--ephemeral` registration mode in any form, not even as a smoke test: no
   `[github] mode` key, no registration-token client *(amended by ADR 0048: the token is still
   requested, only as the input of the Actions-service admin exchange, never to register a
   runner)*. The `RunnerRegistry` port keeps only what
   the reaper needs (list, get and delete a runner by recorded id).
2. **Only Prepared VMs ahead of demand.** A Prepared VM is booted, verified, unregistered, holds
   no secret and never ran workflow code. Pools set `min_prepared` (default 0; macOS pools
   default 0 and need an explicit per-pool override for more). There is no registered standby:
   `desired = min(deliverable, assigned)` *(amended 2026-12-22: no VM is started from it; see the
   amendment below)*. Prepared VMs expire after `max_prepared_age` and on
   host wake.

## Consequences

- GH-05 is removed; plan §7.3 is gone; F07 is redefined for JIT registrations; the
  `RunnerRegistry` contract row loses its classic adapter; fake-github drops the
  registration-token endpoint *(amended by ADR 0048: it keeps it as an auth-chain step)*. KER-06 and CP-03 implement the demand formula.
- Latency for the first job on a cold pool is a clone and boot; operators who want less set
  `min_prepared`.

## Alternatives considered

- Classic mode as smoke test only (DDD-01 recommendation) or fully supported.
- Registered standby (`min_standby`): lower latency for more exposure and GitHub budget.

## Amended 2026-12-22 (owner, CP-11): demand counts trusted jobs that wait

Status: **Accepted (owner, 2026-12-22).** The rule is the owner's ("Only trusted jobs count"); the
implementer proposed the wording and points 2 and 3, and the owner accepted them.

**Context.** Decision 2's formula counts every job GitHub assigned, refused ones included, so
an outsider's fork pull requests made a pool clone VMs up to its limit, against ADR 0090's "a
refused job holds nothing" (found by E2E-02).

**Decision**, in place of `desired = min(deliverable, assigned)` in decision 2:

1. The demand of a pool is the jobs classified trusted that wait for a runner (on GHES the acquired
   offers). A refused job, or one not classified yet, starts no VM. There is still no registered
   standby, and `min_prepared` VMs are still held ahead of demand.
2. `totalAssignedJobs` is the ceiling of that count, never a source. It is a bound, not a repair: a
   trusted job whose completion never came, or came without a job key, stops asking for a VM once
   GitHub counts nothing, but still counts while GitHub counts any other job. A pool that is never
   quiet can therefore keep one listening runner too many for each such job.
3. A busy runner is not subtracted: its job left the waiting ones when its `JobStarted` or
   `JobCompleted` was recorded.

The journaled `desired` keeps its meaning, `min(deliverable, totalAssignedJobs)`, and starts
nothing.

**Consequences.** A trusted job waits for one run lookup before its VM is cloned. Lookups are
capped at four per listener tick, and a tick can include a poll of about 50 s, so a burst's last VMs
come later: of the jobs one message assigns, eight are looked up before the next poll and each four
more may wait for another (the last of 12 for one, the last of 50, a message's most, for 11 or about
9 minutes; GitHub assigns no more than the pool advertises). A refused job still counts against `maxCapacity` at GitHub until it is sunk, cancelled or
released, so an outsider's fork pull requests can keep trusted jobs from being assigned (what a
public repository needs until IMG-03: ADR 0090, amended 2026-12-22). ADR 0069's
`waiting` of a `demand` pool follows the same count. Pinned by
`crates/mayfly-control-domain/tests/reconcile.rs::should_reserve_nothing_when_the_assigned_jobs_are_refused_or_pending`
and the end-to-end refusal tests of E2E-02; modelled by `reservationsWithinDemand`
(`formal/scheduling.qnt`).
