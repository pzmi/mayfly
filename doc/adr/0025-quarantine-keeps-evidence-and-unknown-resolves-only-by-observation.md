# 0025. Quarantine keeps evidence and Unknown resolves only by observation

Date: 2026-11-09

## Status

Accepted (owner, 2026-11-09). Amended by ADR 0076 (owner, 2026-11-10): the stop of decision 1
waits for the deregistration of a runner that may be registered in the VM. Amended
2026-12-21, recording the owner's decision of that day (DP-08, decision B): when an outcome
becomes `Unknown` for a placement directive sent in an earlier run (below).

## Context

DDD-01 (hot spots OD9, OD10) recommended a per-pool quarantine cap that trips the pool, automatic
deletion of `forensic_retention` cases after seven days, and an operator command that asserts an
effect's outcome (`OutcomeAsserted`) so that a slot held by an `Unknown` effect can be freed.
Each trades evidence or certainty for capacity. The owner's rule is "never assume".

**Why outcomes become `Unknown`.** A directive was sent and its effect may or may not have
happened: the daemon was killed mid-call (SIGKILL, crash, power loss, upgrade), a hung provider
command was killed at its deadline after it may have acted, a reply was lost on the CP↔DP link,
the host slept across a deadline, or the data plane restarted mid-directive. Provider queries
(`tart list`, `tart get`, the guest launcher's status) are idempotent reads, so asking again is
always safe; only the answer can be missing.

## Decision

1. **Quarantine whenever ownership or an outcome cannot be proven** (closed reason set,
   `doc/domain-model.md` §6.10). The VM is kept (stopped unless a job is live; since ADR 0076,
   only after its runner's deregistration when one may be registered in it), its lease keeps
   its resources and it is never reused. After GitHub answers busy for that deregistration,
   only a `RunnerExited` lets the stop go (ADR 0076): an exit nobody observes keeps the VM
   running until an operator resolves the case, a capacity loss decision 3 accepts.
2. **A quarantined VM is never deleted automatically**: no retention timer, no cap-driven
   deletion, no deletion to make room. It is deleted only by an operator's resolution, with
   ownership proof re-checked by the data plane, or released when a complete inventory observes
   it absent. Evidence is preserved.
3. **Capacity loss is accepted.** Quarantined leases count against capacity; a pool whose
   capacity is consumed admits nothing and `AdmissionExplain` names quarantine as the cause.
4. **Escalation is loud**: an ERROR event at opening, `mayfly_quarantined{pool,reason}`,
   `status`, and escalation levels at T_q1 and T_q2. Escalation never acts on the VM.
5. **`Unknown` leaves only on an observation** (inventory, launcher status, GitHub runner state).
   There is no operator assertion of an outcome; I10 stays strict. Automation re-observes at
   T_u1 and T_u2; when the provider cannot answer, the effect stays `Unknown` and is reported as
   a **provider limitation** (command, last error, age), and its slot stays held.

## Consequences

- Removed from the domain model and plan: `AssertOutcome`, `OutcomeAsserted`, `mayfly attempt
  assert`, the recovery-plan action `assert_outcome`, automatic `forensic_retention` deletion,
  the quarantine cap as a deletion trigger. I28 is rewritten; P16 and P19 change; CP-06
  implements the policies; F46 and mutants 26, 27 (ver §9) pin them.
- A host with a misbehaving provider can lose capacity until the operator repairs the provider
  or resolves cases; the operator sees exactly why.

## Amendment (2026-12-21, the owner's decision B on DP-08)

This records the owner's decision of 2026-12-21. A placement directive (a pull, a
materialisation, an eviction) that an earlier run sent and that is still in flight becomes
`Unknown` when a new run's trusted recovery starts, before its deadline: the data plane answers
only in the session it ran in, and a sent directive is not sent again in a later run (recovery
makes it `Unknown` before the relay starts), so no answer to it can come. Decision 5 is
unchanged: the `Unknown` leaves only on an observation, the new run's image listing of a later
epoch than the send. One issued and never sent stays in flight and is sent under the new run's
epoch. Two exceptions keep the deadline rule: a run in safe mode records nothing, and a send
recorded without its epoch (`PlacementDirectiveSent` v1) cannot be told to be older. This mirrors
CP-04D's adoption, which makes an attempt's in-flight action `Unknown` at the new run.
**Residual:** a `tart pull` or `tart clone` started by a killed `mayflyd` keeps running (SIGKILL
does not reach its children, which run in process groups of their own, and nothing reaps them).
A half-done pull is not listed, so the new run records it not applied, and a second directive can
overlap the orphaned process; before this amendment that window opened only at the deadline. Worst
case: if Tart does not serialise two pulls of one reference, both verifications of the new pull
fail, it answers definitely, and the placement is `Failed`, which is not requested again until a
new pin or an operator's `mayfly image refresh`: an availability risk, not a safety one (nothing
unverified is listed; ownership is untouched). A materialisation is mostly unchanged: an orphaned
clone is quarantined as `clone_unproven`, as before. The owner chose on 2026-12-21 to accept it as
documented, with two follow-ups proposed: an HW-01 observation of two concurrent pulls on real
Tart, and a cross-run single flight per digest and per base in the Tart adapter, through a lock
handed to the Tart child as its stdin (adapter only, no reaping of orphaned processes). Pinned by `mayfly-control`'s `tests/store/placement/restart.rs` and
`mayfly-control-domain`'s `tests/placement/rules.rs` (`doc/tasks.md`, DP-08).

*Note 2026-12-24 (orchestrator, proposed, not accepted):* CP-31 plans to request a failed placement
again, so the residual above, a `Failed` placement left until a new pin or an operator's command,
would end by itself. Until CP-31 lands it stands as written.

*Note 2026-12-25 (orchestrator, proposed, not accepted):* how decision 5 reads for a launch (CP-17).
No inventory shows whether a launch that nobody answered started a runner. Of the observations
decision 5 names, GitHub's runner state is the one that settles what matters: once GitHub answers
that it holds the runner no more, that answer, recorded as an observation, lets the attempt retire.
It does not say how the launch ended, and nothing records it as failed or done. While GitHub answers
busy, or does not answer, the launch stays `Unknown` and its slot held. The answer is trusted to
mean that the removed runner's config starts no runner later, which HW-02 has yet to check. For a
verification that nobody answers, the inventory is that observation when it shows the VM stopped: a
complete listing that does retires the attempt, since the guest of a stopped VM never answers. It
makes the question pointless and does not say how the verification ended. While the VM runs, the
verification stays `Unknown` and its slot held. An export of diagnostics that nobody answers is asked
again until it is answered or lost.

## Alternatives considered

- Auto-delete after a retention period: loses evidence exactly when the doubt was real.
- A quarantine cap that deletes or trips: hides the cause behind a number.
- Operator assertion of outcomes: a guess becomes a fact for automation; a wrong one deletes a
  VM that is in use or double-books a slot.
