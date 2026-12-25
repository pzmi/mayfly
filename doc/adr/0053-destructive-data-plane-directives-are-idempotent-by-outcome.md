# 0053. Destructive data-plane directives are idempotent by outcome

Date: 2026-11-10

## Status

Accepted (owner, 2026-11-10). Amends ADR 0026 (an absent delete target), marked there; amended
by 0066 (a stop of an absent target). Noted 2026-12-21 with the owner's decision 1a (DP-10): a VM
that `tart list` showed and `tart get` finds missing is observed absent, and the listing stays
complete. Amendment proposed 2026-12-25 (the orchestrator's, OPS-01C): a stop and a delete are
re-observed for their target, over every Tart folder the service keeps; see the amendment below.

## Context

A `DeleteVm` or `StopVm` is executed at most once per `(epoch, directive_id)` and a repeat in
the session answers the recorded outcome (`formal/link.qnt`). The relay re-sends a directive
whose answer was lost under the next session, where it executes again: KER-08 re-observed the
target, found it absent because the first delivery had deleted it, and refused
`proof_mismatch`, which the control plane reads as an ownership doubt and quarantines on. A
stop of a VM already stopped ran `tart stop` again. The KER-08 checkpoint put this to the
owner, who answered (2026-11-10): "How about idempotent api? Can we make it idempotent? We
should opt in for idempotent and safe apis. If someone requests the same thing - delete the
same vm, we should say it's done, shouldn't we?"

## Decision

1. **`DeleteVm` means "ensure absent".** When the re-observation right before the effect is a
   **complete** listing that does not list the target, the directive is `Done` with
   `VmDeleted`, without an effect, whether this directive, an earlier delivery or someone else
   removed it.
2. **`StopVm` on a stopped VM is done.** When the re-observation proves the target (exact name,
   generation and instance id, ADR 0026) and shows it stopped, the directive is `Done` with
   `VmStopped`, without `tart stop`.
3. **Safety is unchanged.** A present target that differs in name, generation or instance id
   is refused `proof_mismatch` and never touched; a `StopVm` whose target is absent is still
   `proof_mismatch` (an absent VM is not a stopped one; the inventory reports the absence).
   *(Amended 2026-11-10 by ADR 0066: it is refused `target_absent`, and the control plane
   quarantines the attempt as a desync, `vm_vanished_externally`.)* The
   proof's own consistency, `protected_target`, safe mode and the deadline are checked first,
   as before.
4. **An incomplete listing is never `Done` (I25).** A re-observation that fails, does not parse
   or does not finish answers `OutcomeUnknown{listing_incomplete}` (new unknown reason, protocol
   1.1; `deadline` in a 1.0 session, ADR 0052): nothing was done now, and what an earlier
   delivery did is not known. It replaces the earlier `effect_failed` refusal, which claimed
   more than the data plane knew.
5. The same directive id keeps answering its first outcome within the session (the table).

## Consequences

- Control plane: a `DeleteVm` whose earlier answer was lost is `Unknown`; the `VmDeleted`
  answer to its re-delivery is an observation of absence on a complete listing, so the
  `Unknown → Deleted` transition is by observation (I10, ADR 0025); nobody asserts an outcome.
  A provider that cannot list completely leaves it `Unknown`, reported as a provider
  limitation.
- `mayfly-data-domain`: `Reobservation` carries `running`; `Stimulus::Satisfied` takes
  `Executing(ReObserve)` to `Done`; `ReObserveFailed` goes to `Unknown{listing_incomplete}`
  (`matrix/directive.txt`). DP-01 passes `None` to `DataPlane::reobserved` only for a complete
  listing and calls `reobserve_failed` otherwise. *(Changed 2026-11-10: `reobserved` takes the
  inventory itself; see the notes below.)*
- `formal/lifecycle.qnt`: a delete's success reply is enabled when the world holds no VM
  (`replySucceededWith`); scenarios `deleteOfAbsentVmIsDoneTest` and
  `deleteLostThenAnsweredDeletedTest`. Its inventory already read absence on a complete listing
  as `Deleted` for a pending delete (`inventoryAbsent`); a stop of a stopped VM was already a
  success. `formal/link.qnt` is unchanged: it models fencing and the table, not the effect.
- Pinned by `tests/data_plane/executor.rs`:
  `should_answer_done_when_a_delete_is_resent_and_a_complete_listing_shows_the_target_absent`,
  `should_answer_unknown_never_done_when_a_delete_reobservation_listing_is_incomplete`,
  `should_refuse_proof_mismatch_when_the_reobserved_name_generation_or_instance_id_differs`,
  `should_answer_done_when_a_stop_finds_its_proven_target_stopped`,
  `should_refuse_proof_mismatch_when_a_stop_finds_its_target_gone` (renamed
  `should_refuse_target_absent_when_a_stop_finds_its_target_gone` by ADR 0066).

## Alternatives considered

- Keep `proof_mismatch` for an absent target: a retried delete quarantines a VM that is gone.
- Answer `Done` on any absence, an incomplete listing included: reads absence from a listing
  that says nothing (I25).
- Treat a stop of an absent VM as done: reports a VM stopped that is not there.

## Notes 2026-11-10 (planner, DEC-04F): who reads absence, and an Unknown sticks to its id

The decision stands; these record how it is carried and one consequence it left implicit.

- **The data plane reads absence, not its caller.** `DataPlane::reobserved` takes the
  provider's `Inventory` and reads it itself (`executor::reobserve`), instead of an
  `Option<&Reobservation>` whose `None` meant "absent from a complete listing" with nothing in
  the type to say the listing was complete. Only a complete listing with nothing that may be
  the target is absence: a VM in the target's slot (host and slot, any pool, generation or
  attempt), the exact name without an instance id or listed twice, or an `mf-` name that does
  not parse is present but unproven, refused `proof_mismatch` and never touched; an incomplete
  listing is `Unknown{listing_incomplete}`. `reobserve_failed` is gone: an incomplete
  inventory says it. Pinned by `tests/data_plane/executor.rs`:
  `should_refuse_proof_mismatch_when_a_listed_target_has_no_instance_id`,
  `should_refuse_proof_mismatch_when_an_unparseable_mf_name_is_listed`,
  `should_refuse_proof_mismatch_when_the_target_name_is_listed_twice`,
  `should_refuse_proof_mismatch_when_the_reobserved_name_generation_or_instance_id_differs`,
  `should_answer_done_when_a_delete_is_resent_and_a_complete_listing_shows_the_target_absent`
  (other VMs listed) and
  `should_answer_unknown_never_done_when_a_delete_reobservation_listing_is_incomplete`.
- **An `Unknown` outcome sticks to its directive id.** Decision 5's table answers a repeat of
  the same id in the session with its first outcome, `Unknown{listing_incomplete}` included, so
  re-sending that id in the session never learns more. The control plane resolves the
  `Unknown` by observation (a complete inventory, ADR 0025) and, if the effect is still wanted,
  issues it again under a new directive id; the next session's table is empty, so a re-delivery
  there executes afresh (decision 1).

## Notes 2026-12-21 (owner decision 1a, DP-10): a VM gone between `tart list` and `tart get`

The owner decided (2026-12-21, option 1a): when `tart get` answers that a VM does not exist, for a
VM that `tart list` showed a moment before, that is an observed absence, not a failure. Decision 4
stands: an incomplete listing is never `Done`. What changes is what counts as incomplete.

- **Why it came up.** The Tart adapter builds its listing from `tart list` and then one `tart get`
  per VM. A VM removed between the two calls made the whole listing `Incomplete{list_failed}`.
  That VM may have been removed by this data plane's own delete, by an operator, or by anyone
  else. The control plane concludes nothing from an incomplete listing (I25), so every such race
  delayed the reading of every other VM by a full inventory period, and re-observations answered
  `Unknown{listing_incomplete}`.
- **The rule.** A listed VM whose `tart get` answers in Tart's exact missing-VM shape is left out,
  and the listing stays `Complete`. On Tart 2.41.1, the only pinned release, that shape is exit 2
  and `the specified VM "<name>" does not exist` for that very name, on one line
  (`parse::is_missing_vm`). That answer is Tart's own observation of the world at that moment.
  Every other failure of the get still makes the whole listing `Incomplete`: another exit code,
  another text, another name, extra or truncated output, a deadline, a lost process, or output
  that does not parse. I25 is unchanged for every other gap.
- **What follows.** The listing is complete without the VM, so absence is read from it as from
  any complete listing. A `DeleteVm` re-observed on it is `Done` with `VmDeleted` (decision 1).
  A recorded VM that mayfly did not delete is a vanish (ADR 0066 as amended, DEC-07). An
  unrecorded `mf-*` VM is no longer reported, because it is gone.
- **Model first.** In `formal/lifecycle.qnt`, `vmVanishedBeforeGet` is the race. It reads the
  absence as `inventoryAbsent` does, in the step that removes the VM. `getFailed` is any other
  failure and reads as `listingIncomplete`. The new invariant `absenceIsObserved` says a vanish
  is recorded only in a step that leaves no VM under the name. The negative control is
  `getFailureReadAsAbsentWith`, which reads every failed get as absence; it violates
  `noAbsenceFromIncomplete` and, while the VM is still there, `absenceIsObserved`.
- **Limitations.**
  - A get that races a delete in progress may fail in some other way. For example, Tart may find
    the VM's directory but no longer its `config.json`. Such a listing stays `Incomplete`,
    conservatively, until the next listing.
  - Storage that disappears in the middle of a listing (a volume unmounted, or `TART_HOME`
    removed) makes Tart answer "does not exist" for every VM still to be described, and they are
    read as absent. The effect is bounded: each recorded VM's attempt is marked vanished and
    closed, VMs that come back are reported as unknown `mf-*` VMs, and nothing is deleted.
  - The missing-VM shape is derived from Tart's source; HW-01 is to confirm it on real Tart
    (pending, owner-gated; its `missing-vm-errors` check runs the adapter's own `get` argv and
    matches the exact text).
- **Pinned by:**
  - `mayfly-adapter-tart`'s
    `tests/tart/calls.rs::should_leave_a_vm_out_of_a_complete_listing_when_it_vanishes_between_list_and_get`
    and `should_report_incomplete_when_the_get_of_a_listed_vm_fails_any_other_way`;
  - `parse::tests::should_read_a_missing_vm_only_when_tart_answers_its_exact_shape`;
  - the model's `vmVanishedBeforeGetIsObservedAbsentTest`, `deleteBetweenListAndGetIsDeletedTest`,
    `getFailureConcludesNothingTest` and the negative controls
    `getFailureReadAsAbsentIsFlaggedTest`, `getFailureAfterRemovalReadAsAbsentIsFlaggedTest` and
    `vanishBesideAPresentVmIsFlaggedTest`;
  - the regression traces of the same names, replayed against the `Attempt` aggregate.

## Amended 2026-12-25 (the orchestrator's, OPS-01C): the re-observation looks for the target (proposed)

The orchestrator's choice with an advisor, for the owner to see; not an owner decision.

- **Why.** After an edit of `tart_home`, VMs stay in the old folder and mayfly goes on managing
  them (ADR 0095 decision 10), so the provider lists several folders. Its inventory is incomplete
  while any of them cannot be read, and decisions 1 and 4 then answer every stop and delete
  `Unknown`: a disk that is away would stop the cleaning up of the VMs a readable folder shows.
- **What changes: what is looked at.** Right before a `StopVm` or `DeleteVm` the data plane asks
  the provider for its target (`VmProvider::reobserve`), not for the whole inventory. Over one
  folder that is the inventory read as before. Over several it reads every folder it can: a
  target one of them shows is answered while another is unread.
- **A folder that hangs** instead of failing is treated as unread after a bound: 10 s for a whole
  look at a former folder, which is then not waited for again while that check still runs, nor
  for a minute after. The configured folder keeps the deadlines of its own calls.
- **A stop or delete that cannot see its target's home** (not read, hung, or its floor file
  cannot be raised) once the effect has begun is `Unknown{listing_incomplete}` too, not a
  refusal: a refusal is retried at once within a budget of two, so one hung look would have
  quarantined the attempt. The next complete listing settles it, and a second send follows from
  that. A name in two folders stays a refusal. The 10 s bound above covers a former folder's file
  checks and `tart list`; the `tart get` of each of its VMs follows under a bound of 15 s that the
  former folders share, and running out of it makes that listing incomplete without marking the
  folder as hung. A look before a stop or delete describes only the VMs that bear on its target.
  Pinned by `crates/mayfly-composition/tests/tart_homes.rs`
  `should_answer_unknown_and_delete_later_when_a_former_home_hangs_during_cleanup` (the look
  before the effect) and `should_answer_unknown_and_delete_later_when_a_former_home_is_lost_after_the_look`
  (the effect itself), and
  `mayfly-adapter-tart`'s `tests/tart/homes.rs`
  `should_answer_for_a_target_when_another_vm_of_a_home_cannot_be_described`.
- **What does not change: the proof and the rules.** The effect needs the same record, exact
  name, generation and instance id (ADR 0026), read right before it. A name in two folders that
  can be read is unproven and never touched. So are another VM in the target's slot and an
  `mf-*` name that does not parse while every folder is read; with one unread they make the look
  incomplete instead, unless the target's own name is shown and cannot be proven: the unread
  folder may explain them, and a quarantine would outlast the disk's absence. Absence, decision 1's ground, needs every folder read, and a
  second listing that agrees; anything less is `Unknown{listing_incomplete}` (decision 4).
- **A delete's own "no such VM"** (before or after `tart delete`) is believed by the same rule as
  absence in the inventory: a listing bears it out, of every folder where there are several.
  Otherwise the delete is refused if nothing ran and `Unknown` if `tart delete` did.
- **`CloneVm` and `StartVm`** still take the whole inventory: new work needs every folder.
- **A limit:** a hand-made copy, in a folder that cannot be read, of a VM being deleted cannot be
  told from it, and is deleted once that folder reads again (ADR 0087's amendment).
- **Pinned by:** the provider contract's VP-18 and VP-19;
  `crates/mayfly-composition/tests/tart_homes.rs`;
  `tests/data_plane/executor.rs::should_answer_the_same_when_the_target_was_looked_for_by_the_provider`;
  `mayfly-adapter-tart`'s
  `tests/tart/homes.rs::should_answer_incomplete_when_another_vm_holds_the_slot_and_a_home_is_unread`
  and `should_answer_for_the_current_home_and_read_the_older_one_again_when_it_hangs_for_a_while`,
  its `tests/tart/calls.rs::should_not_report_a_vm_deleted_when_tart_denies_one_it_still_lists` and
  `should_answer_unknown_when_a_refused_delete_is_followed_by_a_denial_of_a_listed_vm`, and
  `tests/tart/homes.rs::should_not_report_a_vm_deleted_when_one_of_two_homes_denies_a_vm_it_lists`.
