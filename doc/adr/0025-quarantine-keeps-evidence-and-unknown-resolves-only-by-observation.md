# 0025. Quarantine keeps evidence and Unknown resolves only by observation

Date: 2026-11-09

## Status

Accepted (owner, 2026-11-09). Amended by ADR 0076 (owner, 2026-11-10): the stop of decision 1
waits for the deregistration of a runner that may be registered in the VM. Amended
2026-12-21, recording the owner's decision of that day (DP-08, decision B): when an outcome
becomes `Unknown` for a placement directive sent in an earlier run (below). Amended 2026-12-25,
recording the owner's decision of that day (CP-17): a VM whose guest answers none of the checks
before a launch is given up and deleted with proof, an exception to decision 5 (below).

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
would end by itself. Until CP-31 lands it stands as written. CP-26 (2026-12-26) has the new pin: a `Failed`
placement is requested again once for each, also when a pin went and came back.

*Note 2026-12-25 (orchestrator, proposed, not accepted):* CP-26 builds the second follow-up, the lock on the
Tart child's stdin (ADR 0087): while such a process runs, the new run issues nothing beside it in that
Tart folder, and finishes afterwards what it left. The residual
stays for a process that a version without the lock left behind.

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
verification stays `Unknown` and its slot held, until its VM is given up (the amendment below, of the same day).
An export of diagnostics that nobody answers is asked
again until it is answered or lost.

*Note 2026-12-25 (orchestrator's reading, proposed, not accepted):* how decision 5 reads for a verification that
never began (CP-35, and CP-17 for the refusals). The data plane says of a question that it did nothing for one
of these reasons: it could not see the VM's folder; the question's deadline had passed before it began; it
carried the epoch of an earlier run (fenced); the host was in safe mode; or the host had no room. When that
holds for every question, nothing reached the guest. There is no outcome to wait for, so a retirement asked
for meanwhile is taken without one. Nothing is recorded about the guest. As soon as one question began and
stayed unanswered, or a restart left open whether it began, decision 5 and its amendment below hold.

## Amendment (2026-12-25, the owner's decision: a guest that never answers is given up)

**Decided by the owner, 2026-12-25:** a VM that does not answer mayfly's check before the launch, even
after repeated questions, is given up and deleted, with proof that it is mayfly's own. Decision 5 kept
the slot of an effect of unknown outcome held for as long as nobody could say how it ended; for this
one case it no longer does. Launches, stops, deletes and quarantined VMs keep their rules, and decision
5's other half holds here too: nothing asserts how the verification ended. Giving up is a decision about
the attempt, recorded as such (`VerificationGivenUp`), and a later answer is stale.

It is safe where the same for a launch would not be: before the launch no runner and no job was ever in
the VM, and none can come, since the attempt retires.

**The orchestrator's choices, not the owner's** (CP-17): given up after three questions that were carried
out, the first and two more at P19's pace, usually about 6 minutes after the first ran out; one refused
before it began does not count, and one a restart cut off counts if it was sent, both read from the
journal; the attempt retires as `stage_failed`, its VM is stopped and deleted with the full proof,
re-observed right before; if one of those goes unanswered, its own rules hold; the breaker counts it once.

Three and not four, so that the breaker stops an image whose guests all hang: a pool that runs one VM at a
time needs about 10 minutes for each, beside the delete, the clone and the boot, and three failures count
only within 30 minutes. With four it would take about 14.

What it costs: a guest that is only very slow, more than about 6 minutes, loses its VM, and its job starts
again in another. Questions that never begin put the giving up off without a limit, and so may keep the
breaker from tripping; `status` and `vm list` say how many there were. Pinned by `mayfly-control-domain`'s
`tests/attempt/giving_up.rs::should_retire_without_an_outcome_when_the_last_question_went_unanswered` and
`mayfly-control`'s
`tests/store/unknown.rs::should_give_the_vm_up_after_the_third_question_when_the_guest_never_answers`.

## Proposed amendment 2026-12-26 (the orchestrator's, OPS-01C), not accepted: an abandoned VM

The owner accepted on 2026-12-24 one small exception to "nobody declares an outcome" (ADR 0095
decision 10): an operator who gives a Tart folder up records its VMs as lost, never as deleted.
How it is carried out is the orchestrator's choice.

- **The attempt ends as given up** (`attempt_abandoned`), also with an outcome `Unknown`. It claims
  nothing about the VM or the effect, and frees the slot although the VM may still run. A later
  answer or listing changes nothing, and nothing is issued. Pinned by `mayfly-control-domain`'s
  `tests/attempt/lifecycle.rs::should_drop_an_unknown_outcome_and_issue_nothing_when_the_attempt_is_given_up`
  and `should_change_nothing_when_an_answer_or_a_listing_comes_late_for_a_given_up_attempt`; the
  breaker does not count it (`tests/attempt/failures.rs::should_count_nothing_when_the_attempt_was_given_up_with_its_folder`).
- **A quarantined attempt's case is closed as given up**, never as released or deleted. Pinned by
  `mayfly-control`'s
  `tests/store/quarantine.rs::should_resolve_the_case_as_given_up_when_its_attempt_is_abandoned` and
  `should_give_the_case_up_in_a_later_run_when_the_first_delivery_was_lost`.
- **An older build** over a journal with `attempt_abandoned` does not know the kind and is in safe
  mode for the whole host before it reads the case.

## Alternatives considered

- Auto-delete after a retention period: loses evidence exactly when the doubt was real.
- A quarantine cap that deletes or trips: hides the cause behind a number.
- Operator assertion of outcomes: a guess becomes a fact for automation; a wrong one deletes a
  VM that is in use or double-books a slot.
