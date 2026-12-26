// The scenarios of `recovery.qnt`, which `formal-test` runs (`quint test`). They are apart from
// the model so that what Apalache is sent stays under its message limit: nothing here is
// reachable from `init` and the step relations, and no invariant is defined here.
module recovery_scenarios {
  import recovery.* from "./recovery"

  // ---- scenarios (`quint test`) -------------------------------------------------------------

  pure val R_ABSENT = NO_VM
  pure def running(i: int): Vm = vmWith(true, i, true, true)
  pure def stopped(i: int): Vm = vmWith(true, i, false, false)

  /// A start up to the classification, on a complete or an incomplete inventory.
  action startTo(complete: bool): bool =
    start.then(verify).then(mint).then(welcome).then(inventoryWith(complete))

  /// The rest of a healthy start.
  action finish(v1: str, v2: str): bool =
    classifyWith(1, v1).then(classifyWith(2, v2)).then(classifyStrayWith("unreachable")).then(complete)

  /// A start that classified every record on a VM inventory without the image listing.
  action classifiedWithoutImages(r2: Record): bool =
    initWith(recWith(DELETING, 1), r2, stopped(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(start).then(verify).then(mint).then(welcome)
      .then(inventoryListing(true, false))
      .then(classifyWith(1, "absent")).then(classifyWith(2, "unreachable"))
      .then(classifyStrayWith("unreachable"))

  // OPS-01C: the images cannot be listed. The finished VM is deleted, the retried clone and the
  // admission wait, and the listing that brings the images completes the same classification.
  run cleanupGoesOnWhileImagesAreUnlistedTest = {
    val delete = { epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }
    classifiedWithoutImages(recWith(CLONING, 2))
      .then(beginCleanup)
      .then(issueNextWith(1))
      .then(dpExecuteWith(delete, false, 1))
      .expect(not(world.get(1).exists))
      .then(inventoryListing(true, false))
      .then(observeWith(1))
      .expect(j.recs.get(1).phase == DELETED and daemon.phase == CLEANING and allInvariants)
      .then(inventoryWith(true))
      .then(complete)
      .then(issueNextWith(2))
      .expect(daemon.phase == OPERATING and allInvariants)
  }

  run noCompletionWithoutTheImageListingTest =
    classifiedWithoutImages(recWith(DELETED, 2)).then(complete.fail())

  run noCleanupBeforeEveryRecordIsClassifiedTest =
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), stopped(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(start).then(verify).then(mint).then(welcome)
      .then(inventoryListing(true, false))
      .then(beginCleanup.fail())

  run noSecondClassificationWhileCleaningUpTest =
    classifiedWithoutImages(recWith(DELETED, 2)).then(beginCleanup)
      .then(classifyWith(1, "absent").fail())

  run noCloneWhileCleaningUpTest =
    classifiedWithoutImages(recWith(CLONING, 2)).then(beginCleanup).then(issueNextWith(2).fail())

  // Incomplete while cleaning up: nothing is read from it.
  run noObservationOnAnIncompleteListingWhileCleaningUpTest =
    classifiedWithoutImages(recWith(DELETED, 2)).then(beginCleanup)
      .then(issueNextWith(1))
      .then(inventoryWith(false))
      .then(observeWith(1).fail())

  run safeModeWhileCleaningUpEndsTheWaitTest =
    classifiedWithoutImages(recWith(DELETED, 2)).then(beginCleanup)
      .then(safeModeWhileCleaning)
      .then(inventoryListing(true, false))
      .expect(daemon.phase == INVENTORIED and daemon.safe and dp.safe and allInvariants)

  run noDeleteOnceSafeModeIsEnteredWhileCleaningUpTest =
    classifiedWithoutImages(recWith(DELETED, 2)).then(beginCleanup)
      .then(safeModeWhileCleaning)
      .then(issueNextWith(1).fail())

  // Negative control: a clone sent while the run cleans up.
  run cloneWhileCleaningUpViolatesTest =
    classifiedWithoutImages(recWith(CLONING, 2)).then(beginCleanup).then(issueAt(2))
      .expect(not(noCloneBeforeComplete))

  // The note fails: the finished VM is still deleted and the retried clone waits until the note
  // succeeds.
  run unnotedFloorHoldsClonesAndNotDeletesTest = {
    val delete = { epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }
    initWith(recWith(DELETING, 1), recWith(CLONING, 2), stopped(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(start).then(verify).then(mint).then(welcomeUnnoted).then(inventoryWith(true))
      .then(finish("absent", "absent"))
      .then(issueNextWith(1))
      .then(dpExecuteWith(delete, false, 1))
      .expect(not(world.get(1).exists) and daemon.phase == OPERATING and allInvariants)
      .then(noteFloor)
      .then(issueNextWith(2))
      .expect(allInvariants)
  }

  run noCloneWhileTheFloorIsUnnotedTest =
    initWith(recWith(CLONING, 2), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(start).then(verify).then(mint).then(welcomeUnnoted).then(inventoryWith(true))
      .then(finish("absent", "absent"))
      .then(issueNextWith(1).fail())

  // Two holds, and neither lifts the other's: the note succeeds while the images are unlisted,
  // and recovery completes while the note has not succeeded.
  run noteDoesNotLiftTheCleaningHoldTest =
    initWith(recWith(CLONING, 2), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(start).then(verify).then(mint).then(welcomeUnnoted)
      .then(inventoryListing(true, false))
      .then(classifyWith(1, "absent")).then(classifyWith(2, "absent"))
      .then(classifyStrayWith("unreachable"))
      .then(beginCleanup)
      .then(noteFloor)
      .then(issueNextWith(1).fail())

  run completionDoesNotLiftTheUnnotedHoldTest =
    initWith(recWith(CLONING, 2), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(start).then(verify).then(mint).then(welcomeUnnoted)
      .then(inventoryListing(true, false))
      .then(classifyWith(1, "absent")).then(classifyWith(2, "absent"))
      .then(classifyStrayWith("unreachable"))
      .then(beginCleanup)
      .then(inventoryWith(true))
      .then(complete)
      .then(issueNextWith(1).fail())

  // Negative control: a clone sent while the floor is unnoted.
  run cloneWhileTheFloorIsUnnotedViolatesTest =
    initWith(recWith(CLONING, 2), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(start).then(verify).then(mint).then(welcomeUnnoted).then(inventoryWith(true))
      .then(finish("absent", "absent"))
      .then(issueAt(1))
      .expect(not(noCloneWhileTheFloorIsUnnoted))

  // Negative control: a completion on an inventory without the image listing.
  run completionWithoutTheImageListingViolatesTest =
    classifiedWithoutImages(recWith(DELETED, 2)).then(completeAt)
      .expect(not(admissionNeedsImageListing))

  // Negative control: a second classification of a record while cleaning up.
  run secondClassificationViolatesTest =
    classifiedWithoutImages(recWith(DELETED, 2)).then(beginCleanup).then(classifyAt(1, "absent"))
      .expect(not(classifiedOncePerRun))

  // The abandonment is recorded before anything reads the listing for absences: while the run
  // cleans up, no observation is left to read the given-up VM as deleted.
  run noObservationReadsAGivenUpAbsenceWhileCleaningUpTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), inOld(stopped(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(start).then(verify).then(mint).then(welcome)
      .then(inventoryListing(true, false))
      .then(classifyWith(1, "absent")).then(classifyWith(2, "unreachable"))
      .then(classifyStrayWith("unreachable")).then(beginCleanup)
      .expect(j.recs.get(1).phase == LOST)
      .then(observeWith(1).fail())
  }

  // plan §10 "Listening/Busy | running, shim alive | online/busy": adopt and monitor.
  run busyAdoptedTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true))
      .then(classifyWith(1, "busy"))
      .expect(j.recs.get(1).phase == BUSY and j.recs.get(1).epoch == 2)
      .then(classifyWith(2, "unreachable")).then(classifyStrayWith("unreachable")).then(complete)
      .expect(daemon.phase == OPERATING and g.progress == PIPELINE and allInvariants)
  }

  // "Listening/Busy | running | unreachable": `unreachable` is not `absent`, never delete.
  run unreachableIsNotAbsentTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(classifyWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == BUSY and allInvariants)
      .expect(classify(false, recWith(BUSY, 1), running(1), true, "absent") == ADOPT)
      .expect(classify(false, recWith(BUSY, 1), stopped(1), true, "unreachable") == ADOPT)
      .expect(classify(false, recWith(BUSY, 1), stopped(1), true, "absent") == RETIRE)
  }

  // "Busy | stopped (exit.json) | offline": retire, then delete with proof.
  run stoppedBusyRetiresWithProofTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), stopped(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("offline", "offline"))
      .expect(j.recs.get(1).phase == RETIRING)
      .then(issueNextWith(1))
      .expect(net == Set({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(not(world.get(1).exists))
      .then(inventoryWith(true)).then(observeWith(1))
      .expect(j.recs.get(1).phase == DELETED and allInvariants)
  }

  // "Cloning | absent (complete inventory)": the Unknown clone was not applied; retry by name.
  run unknownCloneAbsentRetriesTest = {
    initWith(recWith(CLONING, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == CLONING and not(j.recs.get(1).unknown))
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: CLONE_VM, proof: NONE }, false, 2))
      .then(inventoryWith(true)).then(observeWith(1))
      .expect(j.recs.get(1).phase == BOOTING and j.recs.get(1).instance == 2 and allInvariants)
  }

  // "Cloning | owned clone exists": adopt, record the observed instance id, continue.
  run unknownCloneAppliedAdoptsTest = {
    initWith(recWith(CLONING, 1), recWith(DELETED, 2), stopped(2), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(classifyWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == BOOTING and j.recs.get(1).instance == 2
        and not(j.recs.get(1).unknown) and allInvariants)
  }

  // "Deleting | absent": confirm the deletion; the slot is released.
  run deletingAbsentConfirmedTest = {
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(classifyWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == DELETED and allInvariants)
  }

  // "Deleting | present | active": suspend cleanup and inspect.
  run activeRunnerSuspendsCleanupTest = {
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .expect(j.recs.get(1).hold and not(j.recs.get(1).unknown))
      .expect(nextDirective(j.recs.get(1)) == NO_DIRECTIVE)
  }

  // "any | inventory incomplete": wait; nothing released; admission stays closed (I25).
  run incompleteInventoryWaitsTest = {
    initWith(recWith(DELETING, 1), recWith(BUSY, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(false)).then(classifyWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == DELETING and j.recs.get(1).unknown)
      .then(classifyWith(2, "unreachable"))
      .expect(j.recs.get(2).phase == BUSY and j.recs.get(2).seen == NONE)
      .expect(not(daemon.invOk) and daemon.phase == INVENTORIED)
  }

  run incompleteThenCompleteTest = {
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(false)).then(inventoryWith(true)).then(finish("unreachable", "unreachable"))
      .expect(daemon.phase == OPERATING and j.recs.get(1).phase == DELETED and allInvariants)
  }

  // "any | name present, instance id differs": quarantine, never delete.
  run instanceMismatchQuarantinesTest = {
    initWith(recWith(PREPARED, 1), recWith(DELETED, 2), running(2), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == QUARANTINED)
      .expect(nextDirective(j.recs.get(1)) == NO_DIRECTIVE)
  }

  // "Quarantined | any | any": keep; the case continues.
  run quarantinedKeptTest = {
    initWith(recWith(QUARANTINED, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == QUARANTINED and world.get(1).exists)
      .expect(nextDirective(j.recs.get(1)) == NO_DIRECTIVE)
  }

  // "Deleted | owned clone present": a leaked VM, deleted with proof.
  run leakedVmDeletedWithProofTest = {
    initWith(recWith(BUSY, 2), recWith(DELETED, 2), running(2), running(2), R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .expect(j.recs.get(2).phase == DELETING)
      .then(issueNextWith(2))
      .then(dpExecuteWith({ epoch: 2, name: 2, kind: DELETE_VM, proof: 2 }, false, 1))
      .expect(not(world.get(2).exists) and world.get(1).exists and allInvariants)
  }

  // "no record | mf-* name": reported, never deleted (I04).
  run strayReportedNeverDeletedTest = {
    initWith(recWith(DELETED, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, running(1), 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(daemon.strayDone and world.get(STRAY).exists and net == Set() and allInvariants)
  }

  // "Prepared | running, shim alive | no registration": adopt; re-verify before activation.
  // A runner GitHub knows for a prepared VM is an outcome the journal cannot prove.
  run preparedAdoptedTest = {
    initWith(recWith(PREPARED, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(classifyWith(1, "absent"))
      .expect(j.recs.get(1).phase == PREPARED and j.recs.get(1).epoch == 2)
  }

  run preparedWithAnUnknownRunnerQuarantinedTest = {
    initWith(recWith(PREPARED, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(classifyWith(1, "online"))
      .expect(j.recs.get(1).phase == QUARANTINED)
  }

  // MED2 of the KER-07 review: the registration is read before the VM's liveness, so a stopped
  // Prepared VM whose runner GitHub knows is quarantined with its evidence, never retired.
  run preparedStoppedWithAnUnknownRunnerQuarantinedTest = {
    initWith(recWith(PREPARED, 1), recWith(DELETED, 2), stopped(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(classifyWith(1, "offline"))
      .expect(j.recs.get(1).phase == QUARANTINED and allInvariants)
      .expect(classify(false, recWith(PREPARED, 1), stopped(1), true, "not_registered") == RETIRE)
  }

  // "Activating | any | registration issued, not delivered": presume leaked; deregister; retire.
  run activatingIssuedNotDeliveredPresumedLeakedTest = {
    initWith(recWith(ACTIVATING, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(classifyWith(1, "issued_not_delivered"))
      .expect(j.recs.get(1).phase == RETIRING and allInvariants)
      .expect(classify(false, recWith(ACTIVATING, 1), running(1), true, "online") == PRESUME_LEAKED)
      .expect(classify(false, recWith(ACTIVATING, 1), running(1), true, "offline") == PRESUME_LEAKED)
      .expect(classify(false, recWith(ACTIVATING, 1), running(1), true, "not_registered") == ADOPT)
  }

  // MED1 of the KER-07 review: an Activating attempt whose runner GitHub shows busy is adopted
  // and monitored, never retired under its job (F13).
  run activatingBusyRunnerAdoptedTest = {
    initWith(recWith(ACTIVATING, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(classifyWith(1, "busy"))
      .expect(j.recs.get(1).phase == ACTIVATING and j.recs.get(1).epoch == 2 and allInvariants)
      .expect(nextDirective(j.recs.get(1)) == NO_DIRECTIVE)
  }

  // "Listening | running | registration absent": retire.
  run listeningAbsentRunnerRetiresTest = {
    initWith(recWith(LISTENING, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(classifyWith(1, "absent"))
      .expect(j.recs.get(1).phase == RETIRING and allInvariants)
      .expect(classify(false, recWith(LISTENING, 1), running(1), true, "online") == ADOPT)
      .expect(classify(false, recWith(LISTENING, 1), running(1), true, "unreachable") == ADOPT)
  }

  // Reserved, Verifying and Finished: a reservation without its VM continues, one with a VM of
  // its name is an ownership doubt; Verifying decides as Prepared without a registration;
  // Finished continues its cleanup.
  run reservedVerifyingFinishedTest = {
    initWith(recWith(RESERVED, 1), recWith(VERIFYING, 2), R_ABSENT, stopped(2), R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == RESERVED and j.recs.get(2).phase == RETIRING and allInvariants)
      .expect(classify(false, recWith(RESERVED, 1), running(1), true, "unreachable") == QUARANTINE)
      .expect(classify(false, recWith(VERIFYING, 1), running(1), true, "unreachable") == ADOPT)
      .expect(classify(false, recWith(FINISHED, 1), stopped(1), true, "absent") == ADOPT)
  }

  // A frame of the run before the restart never executes in the new session (I09, ADR 0042).
  run staleFrameNeverExecutesTest = {
    val old = { epoch: 1, name: 1, kind: DELETE_VM, proof: 1 }
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true,
             Set(old))
      .then(startTo(true))
      .then(dpExecuteWith(old, false, 1))
      .expect(world.get(1).exists and net == Set() and allInvariants)
  }

  // A delete whose VM was replaced under the same name is refused by the proof (ADR 0026).
  run replacedVmNeverDeletedTest = {
    val old = { epoch: 1, name: 1, kind: DELETE_VM, proof: 1 }
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true,
             Set(old))
      .then(worldChangeWith(1, "replace", 2))
      .then(dpExecuteWith(old, false, 1))
      .expect(world.get(1).exists and world.get(1).instance == 2)
      .then(startTo(true)).then(classifyWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == QUARANTINED and allInvariants)
  }

  // A crash after the epoch is minted and before the floor is raised: the next start mints
  // above both, and the floor only ever rises (I17).
  run crashBeforeFloorRaisedTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(start).then(verify).then(mint).expect(j.epoch == 2 and homeFloor == 1)
      .then(crash).then(startTo(true))
      .expect(j.epoch == 3 and homeFloor == 3 and dp.session == 3 and not(daemon.safe) and allInvariants)
  }

  // "journal epoch < floor": a journal another run already moved past is safe mode; nothing
  // destructive executes; a plan bound to what it saw is applied, then a verified restart.
  run rolledBackJournalIsSafeModeTest = {
    initWith(recWith(BUSY, 1), recWith(CLONING, 2), running(1), running(2), R_ABSENT, 2, true, Set())
      .then(startTo(true))
      .expect(daemon.safe and j.safe and dp.safe and j.epoch == 3 and homeFloor == 3)
      .then(proposePlan)
      .expect(plan.actions.get(1) == ADOPT and plan.actions.get(2) == QUARANTINE)
      .then(approvePlan)
      .then(planIntentWith(1)).then(planActWith(1)).then(planOutcomeWith(1))
      .then(planIntentWith(2)).then(planActWith(2)).then(planOutcomeWith(2))
      .then(completePlan)
      .expect(not(j.safe) and daemon.phase == DOWN and j.recs.get(2).phase == QUARANTINED)
      .then(startTo(true)).expect(not(daemon.safe))
      .then(finish("busy", "unreachable"))
      .expect(daemon.phase == OPERATING and allInvariants)
  }

  // A deeper rollback: `mayfly restore` of the pre-migration backup after a run used a newer
  // epoch is below the floor (ADR 0043).
  run restoredBackupIsSafeModeTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .then(crash).then(restore)
      .expect(j.epoch == 1 and homeFloor == 2)
      .then(start).then(verify).expect(daemon.safe and allInvariants)
  }

  // An unknown event kind (a newer build wrote the journal): safe mode, never left by a plan.
  run unknownKindIsSafeModeTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, false, Set())
      .then(startTo(true)).expect(daemon.safe)
      .then(proposePlan).then(approvePlan)
      .then(planIntentWith(1)).then(planActWith(1)).then(planOutcomeWith(1))
      .then(planIntentWith(2)).then(planActWith(2)).then(planOutcomeWith(2))
      .expect(plan.phase == "approved" and plan.done == ATTEMPTS and not(j.verifies))
  }

  // The world moved after the plan was drawn: the plan is refused, not applied (I31).
  run planRefusedWhenTheWorldMovesTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 2, true, Set())
      .then(startTo(true)).then(proposePlan).then(approvePlan)
      .then(worldChangeWith(1, "vanish", 1)).then(inventoryWith(true))
      .expect(not(bound))
      .then(refusePlan).expect(plan.phase == "refused" and allInvariants)
  }

  // A foreign write to another plan stream between an action's intent and its own write: the
  // action's unit reads the moved head and is refused, and so is the plan (I31, KER-10F).
  run foreignWriteBeforeTheActionRefusesTest = {
    initWith(recWith(BUSY, 1), recWith(CLONING, 2), running(1), running(2), R_ABSENT, 2, true, Set())
      .then(startTo(true)).then(proposePlan).then(approvePlan)
      .then(planIntentWith(1)).then(foreignWriteWith(2))
      .expect(not(bound) and allInvariants)
      // the action's unit reads a moved head: the store refuses it (`planActWith` disabled)
      .expect(j.heads != plan.heads)
      .then(refusePlan).expect(plan.phase == "refused" and allInvariants)
  }

  // A foreign write between an action's own write and its outcome: the outcome advances only
  // the plan's own head, the plan is unbound and refused before the next action.
  run foreignWriteBeforeTheOutcomeRefusesTest = {
    initWith(recWith(BUSY, 1), recWith(CLONING, 2), running(1), running(2), R_ABSENT, 2, true, Set())
      .then(startTo(true)).then(proposePlan).then(approvePlan)
      .then(planIntentWith(1)).then(planActWith(1)).then(foreignWriteWith(2))
      .then(planOutcomeWith(1))
      .expect(plan.heads.get(1) == j.heads.get(1) and not(bound) and allInvariants)
      // and no further intent is recorded (`planIntentWith` disabled)
      .then(refusePlan).expect(plan.phase == "refused" and allInvariants)
  }

  // A foreign write to the action's own stream after the plan's own write and before its
  // outcome: the outcome advances the bound head by the plan's write only, so the journal's head
  // is one past it, the plan is unbound and refused before anything else runs. (The outcome's own
  // refused branch, a write that started past the bound revision, is unreachable here: the
  // action's unit reads every bound head. It stays as the aggregate's defence in depth, pinned by
  // `tests/recovery_plan/rules.rs::should_refuse_the_plan_when_its_own_stream_moved_before_its_write`.)
  run foreignWriteOnTheOwnStreamRefusesTest = {
    initWith(recWith(BUSY, 1), recWith(CLONING, 2), running(1), running(2), R_ABSENT, 2, true, Set())
      .then(startTo(true)).then(proposePlan).then(approvePlan)
      .then(planIntentWith(1)).then(planActWith(1)).then(foreignWriteWith(1))
      .then(planOutcomeWith(1))
      .expect(plan.phase == "approved" and not(bound) and allInvariants)
      .then(refusePlan).expect(plan.phase == "refused" and allInvariants)
  }

  // Negative control: KER-10's outcome took the reported heads into the binding, so the same
  // foreign write is absorbed, the next intent is accepted on a moved world and i31 fails.
  run foreignWriteAbsorbedViolatesTest = {
    initWith(recWith(BUSY, 1), recWith(CLONING, 2), running(1), running(2), R_ABSENT, 2, true, Set())
      .then(startTo(true)).then(proposePlan).then(approvePlan)
      .then(planIntentWith(1)).then(planActWith(1)).then(foreignWriteWith(2))
      .then(planOutcomeAbsorbingWith(1))
      .expect(bound)
      .then(planIntentWith(2))
      .expect(not(i31PlanBound))
  }

  // A message recorded, then a crash before its ack: redelivered and acked from its record;
  // a message is never acked before it is recorded (I12).
  run recordBeforeAckTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .then(ghDeliver(1)).expect(not(j.msgs.contains(1)))
      .then(ghRecord(1)).then(crash)
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .then(ghAck(1))
      .expect(gh.acked == Set(1) and allInvariants)
  }

  // A safe session refuses the clone a stale daemon's frame asks for (I29).
  run safeSessionExecutesNothingTest = {
    initWith(recWith(CLONING, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 2, true, Set())
      .then(startTo(true))
      .expect(daemon.safe and dp.safe and daemon.phase != OPERATING)
  }

  // ---- terminal mode (RT-05a) ---------------------------------------------------------------

  /// A healthy start with a Prepared attempt (1) and a booted one still verifying (2), both
  /// running under their shims, a base and an unrecorded `mf-*` VM beside them.
  action operatingWithIdleVms: bool =
    initWith(recWith(PREPARED, 1), recWith(VERIFYING, 2), running(1), running(2), running(2), 1,
             true, Set())
      .then(startTo(true)).then(finish("not_registered", "unreachable"))

  // The first Ctrl-C: both idle VMs are retired and deleted with their proof, the base and the
  // unrecorded VM are untouched, and the daemon exits once both deletions are observed.
  run gracefulStopDeletesIdleVmsWithProofTest = {
    operatingWithIdleVms
      .expect(daemon.phase == OPERATING and allInvariants)
      .then(ctrlC).then(stopRetireWith(1)).then(stopRetireWith(2))
      .expect(j.recs.get(1).phase == RETIRING and j.recs.get(2).phase == RETIRING)
      .then(issueNextWith(1)).then(issueNextWith(2))
      .expect(net == Set({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 },
                         { epoch: 2, name: 2, kind: DELETE_VM, proof: 2 }))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .then(dpExecuteWith({ epoch: 2, name: 2, kind: DELETE_VM, proof: 2 }, false, 1))
      .then(inventoryWith(true)).then(observeWith(1)).then(observeWith(2))
      .expect(j.recs.get(1).phase == DELETED and j.recs.get(2).phase == DELETED)
      .then(gracefulExit)
      .expect(daemon.phase == DOWN and not(world.get(1).exists) and not(world.get(2).exists)
        and world.get(BASE).exists and world.get(STRAY).exists and allInvariants)
  }

  // A Busy runner is not retired by the stop, which waits for it; P24 (the third Ctrl-C, or the
  // busy wait run out) leaves it running, and the next start adopts it with its job.
  run gracefulStopWaitsForBusyThenP24LeavesItTest = {
    initWith(recWith(BUSY, 1), recWith(PREPARED, 2), running(1), running(2), R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(finish("busy", "not_registered"))
      .then(ctrlC).then(stopRetireWith(2))
      .expect(j.recs.get(1).phase == BUSY and not(STOP_RETIRES.contains(j.recs.get(1).phase)))
      .then(issueNextWith(2))
      .then(dpExecuteWith({ epoch: 2, name: 2, kind: DELETE_VM, proof: 2 }, false, 1))
      .then(inventoryWith(true)).then(observeWith(2))
      .expect(j.recs.get(2).phase == DELETED and not(settled(j.recs.get(1))))
      .then(crash)
      .expect(world.get(1).running and j.recs.get(1).phase == BUSY)
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .expect(daemon.phase == OPERATING and j.recs.get(1).phase == BUSY
        and j.recs.get(1).epoch == 3 and allInvariants)
  }

  /// A stopping run with a listening runner (1) and nothing else.
  action stoppingWithListening: bool =
    initWith(recWith(LISTENING, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(finish("online", "unreachable"))
      .then(ctrlC)

  // RT-05b: a listening runner with no job is removed from GitHub, then retired and its VM
  // deleted with its proof, and the stop ends.
  run gracefulStopRemovesAnIdleRunnerTest = {
    stoppingWithListening
      .expect(not(settled(j.recs.get(1))) and not(STOP_RETIRES.contains(j.recs.get(1).phase)))
      .then(stopDeregisterWith(1, "online"))
      .expect(j.recs.get(1).phase == RETIRING)
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .then(inventoryWith(true)).then(observeWith(1)).then(gracefulExit)
      .expect(daemon.phase == DOWN and not(world.get(1).exists) and world.get(BASE).exists
        and allInvariants)
  }

  // RT-05b: the runner turned busy, its job's start not read yet: the answer keeps it and its VM;
  // the start is read, the job runs to its end, and only then is it retired and the stop over.
  run gracefulStopFollowsALateJobToItsEndTest = {
    stoppingWithListening
      .then(stopDeregisterWith(1, "busy"))
      .expect(j.recs.get(1).phase == LISTENING and world.get(1).running)
      .then(ghDeliver(1)).then(ghRecord(1)).then(ghAck(1))
      .then(stopJobStartedWith(1))
      .expect(j.recs.get(1).phase == BUSY and world.get(1).running and not(settled(j.recs.get(1))))
      .then(jobEndsWith(1)).then(stopJobOverWith(1)).then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .then(inventoryWith(true)).then(observeWith(1)).then(gracefulExit)
      .expect(daemon.phase == DOWN and not(world.get(1).exists) and allInvariants)
  }

  /// A stopping run with a runner (1) under its job and nothing else.
  action stoppingWithBusy: bool =
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .then(ctrlC)

  // RT-05b: while its job runs a Busy record is not retired as over.
  run gracefulStopRetiresABusyRunnerOnlyOnceItsJobIsOverTest = {
    stoppingWithBusy.then(stopJobOverWith(1).fail())
  }

  // The job ended while the daemon was down: the next run's stop still reads its end.
  run jobEndedWhileDownIsReadByTheNextStopTest = {
    stoppingWithBusy
      .then(crash).then(jobEndsWith(1))
      .then(startTo(true)).then(finish("busy", "unreachable")).then(ctrlC)
      .then(stopJobOverWith(1))
      .expect(j.recs.get(1).phase == RETIRING and allInvariants)
  }

  // RT-05b: GitHub does not answer: the runner keeps its VM until the wait runs out (P24), and
  // the next start adopts it.
  run gracefulStopWithGitHubDownLeavesTheRunnerTest = {
    stoppingWithListening
      .then(stopDeregisterWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == LISTENING)
      .then(crash)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(daemon.phase == OPERATING and j.recs.get(1).phase == LISTENING
        and world.get(1).running and allInvariants)
  }

  // P24 cuts the stop between the retirement's delete and its execution: the record stays
  // Deleting with its VM, the old session's frame never executes, and the next start's recovery
  // re-issues the delete with its proof under the new epoch.
  run forcedStopMidDeleteIsFinishedByTheNextStartTest = {
    operatingWithIdleVms
      .then(ctrlC).then(stopRetireWith(1)).then(issueNextWith(1))
      .expect(j.recs.get(1).phase == DELETING and j.recs.get(1).unknown)
      .then(crash)
      .expect(world.get(1).exists and j.recs.get(1).phase == DELETING)
      .then(startTo(true)).then(classifyWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == DELETING and not(j.recs.get(1).unknown))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(world.get(1).exists)
      .then(classifyWith(2, "not_registered")).then(classifyStrayWith("unreachable"))
      .then(complete)
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 3, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .then(inventoryWith(true)).then(observeWith(1))
      .expect(j.recs.get(1).phase == DELETED and world.get(BASE).exists and allInvariants)
  }

  // P24 right after the retirement was recorded: the next start reads Retiring and continues
  // the cleanup; the Prepared record the stop had not reached is adopted again.
  run forcedStopAfterRetirementContinuesTest = {
    operatingWithIdleVms
      .then(ctrlC).then(stopRetireWith(1)).then(crash)
      .then(startTo(true)).then(finish("unreachable", "not_registered"))
      .expect(j.recs.get(1).phase == RETIRING and j.recs.get(2).phase == VERIFYING)
      .then(issueNextWith(1))
      .expect(net == Set({ epoch: 3, name: 1, kind: DELETE_VM, proof: 1 }) and allInvariants)
  }

  // No graceful stop in safe mode: nothing destructive may run there (I29); Ctrl-C is P24.
  run noGracefulStopInSafeModeTest = {
    initWith(recWith(PREPARED, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 2, true,
             Set())
      .then(startTo(true))
      .expect(daemon.safe and daemon.phase == INVENTORIED)
      .then(crash)
      .expect(daemon.phase == DOWN and world.get(1).exists and allInvariants)
  }

  // Negative control: a stop that retires any record retires a Busy runner under its job.
  run stopRetiringBusyViolatesTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .then(ctrlC).then(stopRetireAnyWith(1))
      .expect(not(busyNeverRetiredWhileRunning))
  }

  // Negative control: a stop that does not heed GitHub's busy answer stops a VM under its job.
  run stopIgnoringTheBusyAnswerViolatesTest = {
    stoppingWithListening
      .then(stopRetireListeningWith(1, "busy"))
      .expect(not(busyNeverRetiredWhileRunning))
  }

  // Negative control: a job taken for over without its end stops a VM under it; the same step with
  // the end read violates nothing, so it is the missing end the invariant catches.
  run stopEndingAnUnfinishedJobViolatesTest = {
    stoppingWithBusy
      .then(stopJobPresumedOverWith(1))
      .expect(not(busyNeverRetiredWhileRunning))
  }
  run stopEndingAFinishedJobViolatesNothingTest = {
    stoppingWithBusy
      .then(jobEndsWith(1)).then(stopJobPresumedOverWith(1))
      .expect(allInvariants)
  }

  // Negative control: an exit once the retirements are requested, before the deletes are seen.
  run exitBeforeDeletesObservedViolatesTest = {
    operatingWithIdleVms
      .then(ctrlC).then(stopRetireWith(1)).then(stopRetireWith(2))
      .then(gracefulExitEarly)
      .expect(daemon.phase == DOWN and world.get(1).exists and not(gracefulStopSettles))
  }

  // ---- two homes (OPS-01C) ------------------------------------------------------------------

  pure val HOME_GONE: OldHome = { unlisted: true, abandoned: false, back: false, forgotten: false, pathLost: false, lifted: false, frozenHere: false }

  // ---- a missing floor file (OPS-01C) -------------------------------------------------------

  /// A host with no attempt and no VM, its one folder at floor `fl` and noted.
  action initIdle(fl: int): bool =
    initWith(recWith(DELETED, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, fl, true, Set())

  run editedHomeStartsAboveEverySessionTest =
    initIdle(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(editHome)
      // the old home cannot be read: the history alone says how far the sessions went
      .then(homeUnlistedWith(true))
      .then(start).then(verify).then(mint).then(welcome)
      .expect(dp.session == 3 and homeFloor == 3 and not(daemon.safe) and allInvariants)

  run editedHomeWithARestoredJournalIsSafeModeTest =
    initIdle(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(restore).then(editHome)
      .then(start).then(verify)
      .expect(daemon.safe and j.safe and allInvariants)

  run lostFloorOfAFolderThatHeldOneRefusesTheStartTest =
    initIdle(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(editHome)
      .then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(loseFloorFile)
      .then(start.fail())

  /// A clone made in the home `tart_home` was edited to, by a run that noted it (`welcome`,
  /// the service's as a terminal run's) or noted nothing, and then `tart_home` set back.
  action madeInTheNewHomeThenSetBack(noting: bool): bool =
    initWith(recWith(CLONING, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(editHome)
      .then(start).then(verify).then(mint)
      .then(any { all { noting, welcome }, all { not(noting), welcomeUnrecorded } })
      .then(inventoryWith(true)).then(finish("unreachable", "unreachable"))
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: CLONE_VM, proof: 0 }, false, 1))
      .then(crash).then(editBack)

  run aVmOfANotedHomeIsManagedAfterTheWayBackTest =
    madeInTheNewHomeThenSetBack(true)
      .then(startTo(true))
      .expect(world.get(1).old and daemon.inv.get(1).exists and allInvariants)

  // Negative control: the run in the new folder notes nothing, and the way back hides its VM.
  /// A VM moved by hand into the former folder, then `places.json` lost and a new run.
  action movedByHandThenForgotten: bool =
    initWith(recWith(DELETED, 1), recWith(BUSY, 2), R_ABSENT, running(2), R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(inventoryRaced(2, true, false, true, true))
      .then(crash).then(loseHistory)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))

  /// A folder that only a base record names, the history lost, can be given up: the command
  /// accepts it (`abandonHome` refuses a forgotten folder alone).
  run aFolderOnlyARecordNamesCanBeGivenUpTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(editHome)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(crash).then(loseHistory)
      .expect(old.pathLost)
      .then(abandonHome)
      .expect(allInvariants and old.abandoned)
  }

  /// A move by hand into the former folder that no complete listing shows, then `places.json`
  /// lost: the folder is forgotten and the VM in it unknown. Nothing of it is deleted, adopted or
  /// launched.
  run aVmMovedByHandBeforeTheHistoryIsLostIsOnlyUnknownTest = {
    initWith(recWith(DELETED, 1), recWith(BUSY, 2), R_ABSENT, running(2), R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(inventoryRaced(2, true, false, true, true))
      .expect(world.get(2).old)
      .then(crash).then(loseHistory)
      .expect(old.forgotten and g.handled == Set(2))
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(allInvariants
        and world.get(2) == { ...running(2), old: true }
        and not(daemon.inv.get(2).exists)
        and j.recs.get(2).instance == 2
        and j.recs.get(2).phase != BUSY
        and net.filter(f => f.name == 2) == Set())
  }

  /// The same VM looked for once more, two passes, the way the trace of a bounded search had it:
  /// its folder is forgotten, so no pass is to show it.
  run aLookupOfAVmInAForgottenFolderMissesNothingTest = {
    movedByHandThenForgotten
      .then(inventoryRaced(2, true, false, true, true))
      .expect(allInvariants and not(daemon.inv.get(2).exists))
  }

  /// What the exemption hides, said: a VM being deleted that was moved by hand into a folder
  /// forgotten since is recorded deleted by the next run, and stays on disk.
  run aVmBeingDeletedInAForgottenFolderIsRecordedDeletedTest = {
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), stopped(1), R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(inventoryRaced(1, true, false, true, true))
      .then(issueNextWith(1))
      .then(crash).then(loseHistory)
      .expect(old.forgotten)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(allInvariants and j.recs.get(1).phase == DELETED
        and world.get(1) == { ...stopped(1), old: true })
  }

  // Control: a listing that drops a VM of the home in use, a forgotten folder beside it.
  run aVmOfTheHomeInUseDroppedBesideAForgottenFolderViolatesTest = {
    initWith(recWith(BUSY, 1), recWith(BUSY, 2), running(1), running(2), R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(inventoryRaced(2, true, false, true, true))
      .then(crash).then(loseHistory)
      .expect(old.forgotten and not(world.get(1).old))
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(inventoryPasses(1, false, false, true, true, true, true))
      .expect(not(noAbsenceForAMovedVm))
  }

  /// An operator copies a VM into the former folder while it cannot be listed, the data plane
  /// deletes the listed one, and `places.json` is lost: the copy is unknown. Nothing of it is
  /// deleted, adopted or launched.
  run aCopyLeftBeforeTheHistoryIsLostIsOnlyUnknownTest = {
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), stopped(1), R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(homeUnlistedWith(true)).then(copyWith(1))
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 0))
      .expect(world.get(1) == { ...stopped(1), old: true })
      .then(crash).then(loseHistory)
      .expect(old.forgotten and g.handled == Set(1))
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(allInvariants
        and world.get(1) == { ...stopped(1), old: true }
        and not(daemon.inv.get(1).exists)
        and j.recs.get(1).instance == 1
        and net.filter(f => f.name == 1) == Set())
  }

  /// A VM moved by hand out of the given-up folder into one mayfly never worked in, then
  /// `places.json` lost and `tart_home` set back: the folder it lies in is forgotten. Nothing of
  /// it is deleted, adopted or launched.
  run aVmMovedOutOfTheAbandonedHomeAndForgottenIsOnlyUnknownTest = {
    initWith(recWith(DELETING, 1), recWith(RESERVED, 1), stopped(1), running(2), R_ABSENT, 1, true,
             Set())
      .then(editHome).then(abandonHome)
      .expect(g.frozen == Set(1))
      .then(moveWith(2)).then(loseHistory).then(editBack)
      .expect(old.forgotten and world.get(2) == { ...running(2), old: true }
        and g.handled.contains(2))
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(allInvariants
        and world.get(2) == { ...running(2), old: true }
        and not(daemon.inv.get(2).exists)
        and net.filter(f => f.name == 2) == Set())
  }

  // Control: a delete that reaches into a forgotten folder.
  run aDeleteThatReachesAForgottenHomeViolatesTest = {
    initWith(recWith(DELETED, 1), recWith(BUSY, 2), R_ABSENT, running(2), R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(inventoryRaced(2, true, false, true, true))
      .then(crash).then(loseHistory)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(nothingForgottenIsTouched)
      .then(putFrame({ epoch: dp.session, name: 2, kind: DELETE_VM, proof: 2 }))
      .then(dpExecuteUnder({ epoch: dp.session, name: 2, kind: DELETE_VM, proof: 2 }, false, 0,
                           "reaches"))
      .expect(not(world.get(2).exists) and not(nothingForgottenIsTouched))
  }

  // Control: a clone made under the name of a VM in a forgotten folder.
  run aCloneUnderAForgottenNameViolatesTest = {
    initWith(recWith(DELETED, 1), recWith(BUSY, 2), R_ABSENT, running(2), R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(inventoryRaced(2, true, false, true, true))
      .then(crash).then(loseHistory)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(nothingForgottenIsTouched)
      .then(putFrame({ epoch: dp.session, name: 2, kind: CLONE_VM, proof: 0 }))
      .then(dpExecuteWith({ epoch: dp.session, name: 2, kind: CLONE_VM, proof: 0 }, false, 3))
      .expect(not(nothingForgottenIsTouched))
  }

  // Control: a listing that reads a forgotten folder, as an adoption would need.
  run aListingThatReadsAForgottenHomeViolatesTest = {
    initWith(recWith(DELETED, 1), recWith(BUSY, 2), R_ABSENT, running(2), R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(inventoryRaced(2, true, false, true, true))
      .then(crash).then(loseHistory)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(listForgottenToo)
      .expect(not(nothingForgottenIsTouched))
  }

  /// A given-up folder used again: the mark is off, a clone is made there.
  action madeInASetBackHome(rule: str): bool =
    initHomes(recWith(DELETING, 1), recWith(RESERVED, 2), inOld(stopped(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(homeUnlistedWith(false)).then(setBack)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(if (rule == "unlifted") keepTheMark else liftMark)
      .then(startCloning(2)).then(issueNextWith(2)).then(raiseOldFloor)
      .then(dpExecuteUnder({ epoch: dp.session, name: 2, kind: CLONE_VM, proof: 0 }, false, 3, rule))
      .expect(world.get(2).exists and world.get(2).old)
      .then(crash).then(leaveAfterSetBack)

  /// A scenario's: the saga moves a reservation on to its clone.
  action startCloning(a: int): bool = all {
    j' = { ...j, recs: j.recs.set(a, { ...j.recs.get(a), phase: CLONING, epoch: daemon.epoch }),
           heads: bump(j.heads, a) },
    backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net,
    daemon' = daemon, dp' = dp, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "saga", j, { ...j, recs: j.recs.set(a, { ...j.recs.get(a), phase: CLONING }) }),
  }

  action keepTheMark = all {
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net,
    daemon' = daemon, dp' = dp, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  // The folder given up, set back, used and left is a former folder: what was made there is
  // listed and managed.
  run aVmMadeAfterTheSetBackIsManagedWhenTheFolderIsLeftTest = {
    madeInASetBackHome("decided")
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(allInvariants and daemon.inv.get(2).exists and world.get(2).old
        // the frozen name is still not listed, and its VM still there
        and world.get(1).exists and not(daemon.inv.get(1).exists))
      // and the same once the folder is the one in use
      .then(crash).then(editBack)
      .expect(old.frozenHere and world.get(1).exists and not(world.get(1).old))
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(allInvariants and daemon.inv.get(2).exists and not(daemon.inv.get(1).exists))
  }

  // Negative control: a clone made with the mark still on is read as absent once the folder is
  // left.
  run aVmMadeUnderTheMarkReadsAbsentViolatesTest = {
    madeInASetBackHome("unlifted")
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(not(noRecordReadsAGivenUpVmAbsent))
  }

  run runNotingNothingLosesItsHomeViolatesTest =
    madeInTheNewHomeThenSetBack(false)
      .then(startTo(true))
      .expect(world.get(1).exists and not(daemon.inv.get(1).exists)
        and not(noVmInAForgottenHome))

  /// A VM made in the edited folder, the folder's base removed, `tart_home` set back and the
  /// history lost: the record beside lists no base.
  action setBackWithAnEmptyRecordAndNoHistory(byId: bool): bool =
    initWith(recWith(CLONING, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(editHome)
      .then(start).then(verify).then(mint).then(welcome)
      .then(inventoryWith(true)).then(finish("unreachable", "unreachable"))
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: CLONE_VM, proof: 0 }, false, 1))
      .then(crash).then(dropBases).then(editBack)
      .then(loseHistoryNaming(byId or places.basesElsewhere))

  run anEmptyRecordStillNamesItsFolderTest =
    setBackWithAnEmptyRecordAndNoHistory(true)
      .expect(world.get(1).old and homeUnlisted(old) and noVmInAForgottenHome)

  // Negative control: only a record with a base names a folder.
  run onlyABaseNamingAFolderViolatesTest =
    setBackWithAnEmptyRecordAndNoHistory(false)
      .expect(world.get(1).exists and not(noVmInAForgottenHome))

  /// A record that still has its VM to be cloned, the directive not issued.
  action initMaking(fl: int): bool =
    initWith({ ...recWith(CLONING, 0), pending: NO_DIRECTIVE, unknown: false },
             recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, fl, true, Set())

  /// A session the history never took, its folder left, the file lost and the journal
  /// restored: the mark still holds its number.
  action unnotedThenItsFolderLeft =
    initIdle(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(start).then(verify).then(mint).then(welcomeUnnoted).then(crash)
      .then(restore).then(loseFloorFile).then(editHome)

  run theMarkHoldsTheNumberOfAnUnnotedSessionTest =
    unnotedThenItsFolderLeft
      .then(start).then(verify).then(mint).then(welcome)
      .expect(dp.session == 4 and allInvariants)

  /// The accepted repeat: with no mark either, the number of a session that made nothing comes
  /// back.
  run numberOfASessionThatMadeNothingComesBackTest =
    unnotedThenItsFolderLeft.then(loseMark)
      .then(start).then(verify).then(mint).then(welcome)
      .expect(dp.session == 3 and allInvariants)

  // Negative control: the unnoted session makes its VM's clone all the same, and the folder
  // keeps no mark.
  run unnotedSessionThatMakesViolatesTest =
    initMaking(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(start).then(verify).then(mint).then(welcomeUnnoted).then(issueAt(1)).then(crash)
      .then(restore).then(loseFloorFile).then(editHome).then(loseMark)
      .then(start).then(verify).then(mint).then(welcome)
      .expect(dp.session == 3 and g.madeEpochMintedAgain)

  /// A terminal run makes a clone, the journal is restored from before it, the folder left and
  /// the old disk away: the mark alone says how far the sessions went.
  action unrecordedMakerThenAnUnreadFolder =
    initMaking(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(start).then(verify).then(mint).then(welcomeUnrecorded).then(inventoryWith(true))
      .then(finish("absent", "absent")).then(issueNextWith(1)).then(crash)
      .then(restore).then(editHome).then(homeUnlistedWith(true))

  run restoredJournalBelowTheMarkIsSafeModeTest =
    unrecordedMakerThenAnUnreadFolder
      .then(start).then(verify)
      .expect(daemon.safe and j.safe and allInvariants)

  // Negative control: the mark is not read.
  run markIgnoredViolatesTest =
    unrecordedMakerThenAnUnreadFolder
      .then(start).then(verifyAt(externalWithoutMark)).then(mintAt(externalWithoutMark))
      .then(welcome)
      .expect(g.madeEpochMintedAgain)

  run unnotedSessionsLostFloorRefusesTheStartTest =
    initIdle(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(editHome)
      .then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(start).then(verify).then(mint).then(welcomeUnnoted).then(crash)
      .then(loseFloorFile).then(restore).then(start.fail())

  /// A folder that held a floor, then a session the history did not take that made a clone, the
  /// file and the mark lost and the journal restored.
  action lostAfterAnUnnotedSessionThatMade =
    initMaking(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(editHome)
      .then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(start).then(verify).then(mint).then(welcomeUnnoted).then(issueAt(1)).then(crash)
      .then(loseFloorFile).then(restore).then(loseMark)

  // Negative control: the folder's having held a floor is not looked at.
  run heldIgnoredViolatesTest =
    lostAfterAnUnnotedSessionThatMade.then(dropBases)
      .then(startChecking("heldIgnored")).then(verify).then(mint).then(welcome)
      .expect(g.madeEpochMintedAgain)

  run heldRefusesAfterAnUnnotedSessionThatMadeTest =
    lostAfterAnUnnotedSessionThatMade.then(dropBases).then(start.fail())

  /// The history, the mark and part of the journal lost after a session that made a clone, the
  /// home edited and the old one unread.
  action lostHistoryThenAnEditedHome =
    initMaking(1).then(start).then(verify).then(mint).then(welcome).then(issueAt(1)).then(crash)
      .then(restore).then(loseHistory).then(loseMark).then(editHome)

  run anotherFoldersBasesRefuseTheStartWithNoHistoryTest =
    lostHistoryThenAnEditedHome.then(start.fail())

  // Negative control: another folder's bases are not looked at when no floor stands in.
  run otherEvidenceIgnoredViolatesTest =
    lostHistoryThenAnEditedHome
      .then(startChecking("elsewhereIgnored")).then(verify).then(mint).then(welcome)
      .expect(g.madeEpochMintedAgain)

  /// The mark holds the number and names no folder: with the history lost the former folder is
  /// forgotten, so an intact journal does not start in the empty one either.
  run theMarkDoesNotExcuseAnotherFoldersBasesTest =
    initMaking(1).then(start).then(verify).then(mint).then(welcome).then(issueAt(1)).then(crash)
      .then(loseHistory).then(editHome)
      .expect(homeUnlisted(old))
      .then(start.fail())

  /// The way out of that refusal: one start in the old folder writes it into a new history, and
  /// the edit starts after it.
  run oneStartInTheOldFolderMendsALostHistoryTest =
    initMaking(1).then(start).then(verify).then(mint).then(welcome).then(issueAt(1)).then(crash)
      .then(loseHistory)
      .then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(editHome).then(homeUnlistedWith(true))
      .then(start).then(verify).then(mint).then(welcome)
      .expect(dp.session == 4 and not(daemon.safe) and i17EpochsIncrease)

  run theNextStartMintsAboveAFileWrittenWithoutItsMarkTest =
    initIdle(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(start).then(verify).then(mint).then(crashAfterTheHomesFile)
      .then(restore)
      .then(start).then(verify).then(mint).then(welcome)
      .expect(dp.session == 4 and allInvariants)

  /// That folder left unread, the number comes back: its session was never entered.
  run theNumberOfASessionCutBeforeItsMarkComesBackTest =
    initIdle(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(start).then(verify).then(mint).then(crashAfterTheHomesFile)
      .then(restore).then(editHome).then(homeUnlistedWith(true))
      .then(start).then(verify).then(mint).then(welcome)
      .expect(dp.session == 3 and allInvariants)

  /// The branch with a recorded floor: a folder left and come to hold a copy of a VM, after a
  /// terminal run's clone and with no mark.
  action copyInANewFolderAfterAnUnrecordedMaker =
    // a second VM, which goes to the old home and leaves a copy in the new one
    initWith({ ...recWith(CLONING, 0), pending: NO_DIRECTIVE, unknown: false },
             recWith(DELETED, 2), R_ABSENT, stopped(2), R_ABSENT, 1, true, Set())
      .then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(start).then(verify).then(mint).then(welcomeUnrecorded).then(issueAt(1)).then(crash)
      .then(restore).then(loseMark).then(editHome).then(homeUnlistedWith(true)).then(copyWith(2))

  run evidenceInAFolderThatNeverHeldAFloorRefusesTheStartTest =
    copyInANewFolderAfterAnUnrecordedMaker.then(start.fail())

  // Negative control: what the folder shows is not looked at, with a recorded floor.
  run evidenceIgnoredWithARecordedFloorViolatesTest =
    copyInANewFolderAfterAnUnrecordedMaker
      .then(startChecking("evidenceIgnored")).then(verify).then(mint).then(welcome)
      .expect(g.madeEpochMintedAgain)

  /// The branch with none: the file, the history and the mark all lost, the folder's own bases
  /// still recorded.
  action everythingButTheBasesLost =
    initMaking(1).then(start).then(verify).then(mint).then(welcome).then(issueAt(1)).then(crash)
      .then(restore).then(loseFloorFile).then(loseHistory).then(loseMark)

  run thisFoldersBasesRefuseTheStartWithNoFloorTest =
    everythingButTheBasesLost.then(start.fail())

  // Negative control: what the folder shows is not looked at, with no recorded floor.
  run evidenceIgnoredWithNoFloorViolatesTest =
    everythingButTheBasesLost
      .then(startChecking("evidenceIgnored")).then(verify).then(mint).then(welcome)
      .expect(g.madeEpochMintedAgain)

  // Negative control: a delete stays on a link that outlives its data plane, and the start is
  // not looked at. The real link ends with either process.
  run linkThatOutlivesItsDataPlaneViolatesTest =
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), stopped(1), R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(finish("offline", "unreachable")).then(issueNextWith(1))
      .then(crash).then(restore).then(loseFloorFileKeeping(net)).then(loseHistory)
      .then(loseMarkKeeping(net))
      .then(startChecking("ignored")).then(verify).then(mint).then(welcome)
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(not(noFrameCrossesSessions))

  /// The old home unread after an unnoted session and a restored journal: the mark has the
  /// session's number, so the journal is behind it, and nothing is made.
  run unreadHomesUnnotedSessionMakesNothingTest =
    initIdle(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(start).then(verify).then(mint).then(welcomeUnnoted).then(crash)
      .then(restore).then(editHome).then(homeUnlistedWith(true))
      .then(start).then(verify).then(mint).then(welcome).then(inventoryWith(true))
      .expect(dp.session == 4 and daemon.safe and not(daemon.invOk) and allInvariants)
      .then(complete.fail())

  action anUnmarkedStartWithTheOldHomeUnread =
    initIdle(1).then(start).then(verify).then(mint).then(welcome).then(crash)
      .then(start).then(verify).then(mint).then(welcomeUnnoted).then(crash)
      .then(restore).then(editHome).then(loseMark).then(homeUnlistedWith(true))
      .then(start).then(verify).then(mint).then(welcome).then(inventoryWith(true))

  /// With no mark the number comes back and the start is not in safe mode: the unread folder
  /// alone holds everything.
  run unreadHomeAloneHoldsAnUnmarkedStartTest =
    anUnmarkedStartWithTheOldHomeUnread
      .expect(dp.session == 3 and not(daemon.safe) and not(daemon.invOk) and allInvariants)
      .then(complete.fail())

  /// The same start once that folder reads: nothing else held it.
  run theUnmarkedStartCompletesOnceTheOldHomeReadsTest =
    anUnmarkedStartWithTheOldHomeUnread
      .then(homeUnlistedWith(false)).then(inventoryWith(true)).then(finish("absent", "absent"))
      .expect(dp.session == 3 and daemon.phase == OPERATING and allInvariants)

  /// A restored journal holds no plan approved after its backup, so the number of the session
  /// that approved one, minted again, binds nothing.
  run restoredPlanIsNotBoundByARepeatedEpochTest =
    initWith(recWith(BOOTING, 1), recWith(BOOTING, 1), NO_VM, NO_VM, NO_VM, 1, false, Set())
      .then(start).then(verify).then(mint).then(welcomeUnrecorded).then(inventoryWith(true))
      .then(proposePlan).then(approvePlan).then(planIntentWith(1)).then(planIntentWith(2))
      .then(planActWith(1)).then(crash).then(restore)
      .then(loseMark).then(editHome).then(homeUnlistedWith(true))
      .then(start).then(verify).then(mint)
      .then(planActWith(2).fail())

  // A restart after `tart_home` moved: the running job's VM is in the old home, listed with the
  // new one and adopted; `oldHomeVmIsDeletedThereTest` has its deletion there.
  run oldHomeVmStaysManagedTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .expect(daemon.phase == OPERATING and j.recs.get(1).phase == BUSY and allInvariants)
  }

  // The old home cannot be read: the inventory is incomplete, nothing is read as absent and
  // admission stays closed until the home is back.
  run unlistedHomeKeepsAdmissionClosedTest = {
    initHomes(recWith(BUSY, 1), recWith(CLONING, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(startTo(true)).expect(not(daemon.invOk))
      .then(classifyWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == BUSY and allInvariants)
      .then(homeUnlistedWith(false)).then(inventoryWith(true)).expect(daemon.invOk)
      .then(finish("busy", "unreachable"))
      .expect(daemon.phase == OPERATING and allInvariants)
  }

  // A name in both homes (a copied directory): the inventory is incomplete, and a delete of it
  // does nothing in either.
  run duplicateNameIsNeverActedOnTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), stopped(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("offline", "offline"))
      .then(issueNextWith(1)).then(copyWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, true, 1))
      .expect(world.get(1).exists)
      .then(inventoryWith(true)).expect(not(daemon.invOk) and allInvariants)
      .then(copyWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(not(world.get(1).exists) and allInvariants)
  }

  // The old home is gone for good and abandoned: the listed names no home shows are lost by the
  // abandonment, a quarantined record included, never confirmed deleted.
  run abandonedHomeIsRecordedLostTest = {
    initHomes(recWith(DELETING, 1), recWith(QUARANTINED, 2), inOld(stopped(1)), inOld(running(2)),
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome)
      .then(startTo(true)).expect(daemon.invOk)
      .then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == LOST and j.recs.get(2).phase == LOST)
      .expect(places.givenUp == Set(1, 2) and world.get(1).exists and world.get(2).exists)
      .expect(daemon.phase == OPERATING and allInvariants)
  }

  // A crash between two of the abandonments: the next start records the rest, and a clone of
  // unknown outcome, which no listing ever showed, is one of them.
  run abandonmentSurvivesACrashTest = {
    initHomes(recWith(BUSY, 1), recWith(CLONING, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(noteOld(2))
      .then(abandonHome).then(startTo(true)).then(classifyWith(1, "unreachable"))
      .then(crash).expect(j.recs.get(1).phase == LOST and j.recs.get(2).phase == CLONING)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == LOST and j.recs.get(2).phase == LOST)
      .expect(daemon.phase == OPERATING and allInvariants)
  }

  // A VM of the old home is deleted there, by its proof, once its retirement continues.
  // Negative control: a delete in the old home before its floor is raised.
  run effectInAHomeNotRaisedViolatesTest = {
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), inOld(stopped(1)), R_ABSENT, R_ABSENT, 1,
             true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(issueNextWith(1))
      .then(dpExecuteChecking({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1, false))
      .expect(not(noEffectInAHomeBelowItsFloor))
  }

  // The journal and the history restored from a backup while the old home is unmounted: the
  // session minted from them is below what that home saw, and its return ends the session, the
  // next one above both.
  run homeBackWithAHigherFloorEndsTheSessionTest = {
    initWith(recWith(DELETED, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(raiseOldFloor).then(crash)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(raiseOldFloor).then(crash)
      .then(homeUnlistedWith(true)).then(restoreWithHistoryNaming(true))
      .expect(homeFloor == 1 and oldFloor == 3 and allInvariants)
      .then(start).then(verify).then(mint).then(welcome)
      .expect(dp.session == 2 and not(daemon.safe))
      .then(homeUnlistedWith(false))
      .then(homeAheadEndsSession)
      .expect(daemon.phase == DOWN and allInvariants)
      .then(start).then(verify)
      .expect(daemon.safe)
  }

  // A home that cannot be read does not lower the floor: the history holds it.
  run historyKeepsTheFloorOfAnUnlistedHomeTest = {
    initWith(recWith(DELETED, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(raiseOldFloor).then(crash)
      .then(homeUnlistedWith(true)).then(restore)
      .then(start).then(verify)
      .expect(daemon.safe and allInvariants)
  }

  run oldHomeVmIsDeletedThereTest = {
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), inOld(stopped(1)), R_ABSENT, R_ABSENT, 1,
             true, Set())
      .then(startTo(true)).then(finish("offline", "unreachable"))
      .then(issueNextWith(1))
      // not before the old home's floor holds the session's epoch
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, true, 1))
      .expect(world.get(1).exists and allInvariants)
      .then(raiseOldFloor)
      .expect(oldFloor == 2)
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(not(world.get(1).exists) and allInvariants)
  }

  // A quarantined VM given up with its home, the folder configured again, its runner busy: its
  // name is left out of the listing, and no directive reaches it.
  run givenUpVmThatReturnsIsOnlyReportedTest = {
    initHomes(recWith(QUARANTINED, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT,
              1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == LOST and spared == Set(1))
      .then(homeUnlistedWith(false)).then(setBack).then(crash)
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .expect(j.recs.get(1).phase == LOST and world.get(1).exists and allInvariants)
      .then(issueNextWith(1).fail())
  }

  // The same when a copy of it appears in the current home by hand: the copy is reported, never
  // deleted as leaked.
  run givenUpVmThatIsCopiedBackIsOnlyReportedTest = {
    initHomes(recWith(QUARANTINED, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT,
              1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(copyWith(1)).then(crash)
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .expect(j.recs.get(1).phase == LOST and world.get(1).exists and allInvariants)
  }

  // A name in both homes, the old one abandoned: a delete with its proof removes the listed
  // copy only.
  run deleteLeavesTheAbandonedCopyTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), { ...stopped(1), twin: true }, R_ABSENT,
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("offline", "unreachable"))
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(world.get(1).exists and world.get(1).old and not(world.get(1).twin))
      .expect(allInvariants)
  }

  // The same delete delivered twice: its second answer is "no such VM", which holds although the
  // abandoned home still has a copy no listing shows.
  run theAbandonedCopyIsNoVmOfAListedHomeTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), { ...stopped(1), twin: true }, R_ABSENT,
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("offline", "unreachable"))
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, true, 1))
      .then(answerAbsent({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, false, true, true))
      .expect(world.get(1).exists and j.recs.get(1).phase == DELETED and allInvariants)
  }

  // A pending abandonment gives up no VM a remaining home lists, a quarantined one and a
  // running one included.
  run listedVmIsNeverGivenUpTest = {
    initHomes(recWith(QUARANTINED, 1), recWith(BUSY, 2), running(1), running(2), R_ABSENT, 1, true,
              Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("busy", "busy"))
      .expect(j.recs.get(1).phase == QUARANTINED and j.recs.get(2).phase == BUSY)
      .expect(allInvariants)
  }

  // With no abandonment, a quarantined record whose VM is not listed stays quarantined.
  run unlistedQuarantineWithoutAbandonmentIsKeptTest = {
    initWith(recWith(QUARANTINED, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == QUARANTINED and allInvariants)
  }

  // A restore to before the abandonments were recorded: the list is outside the journal, and the
  // safe-mode plan gives the records up again, never "vanished".
  run restoreAfterAbandonmentRearmsTest = {
    initHomes(recWith(BUSY, 1), recWith(QUARANTINED, 2), inOld(running(1)), inOld(running(2)),
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(crash).then(restore).then(startTo(true))
      .expect(daemon.safe and j.recs.get(1).phase == BUSY)
      .then(proposePlan)
      .expect(plan.actions == Map(1 -> ABANDON, 2 -> ABANDON) and allInvariants)
  }

  // A name the command did not list, as a VM of the current home carried it: the copy left in the
  // abandoned home, moved over after a restore, is taken for that VM. The limit: nothing tells
  // them apart.
  run restoredRecordOfACopyIsAdoptedTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), { ...stopped(1), twin: true }, R_ABSENT,
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("offline", "unreachable"))
      .expect(places.givenUp == Set())
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .then(crash).then(restore).then(moveWith(1)).then(startTo(true))
      .then(proposePlan)
      .expect(plan.actions.get(1) == ADOPT and allInvariants)
  }

  // A restored journal knows a given-up VM as live, and it was moved into the current home by
  // hand: the plan proposes quarantine, so mayfly never deletes it.
  run restoredRecordOfAReturnedVmIsQuarantinedTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(crash).then(restore).then(moveWith(1)).then(startTo(true))
      .then(proposePlan)
      .expect(plan.actions.get(1) == QUARANTINE and allInvariants)
  }

  // A duplicate frame reaches a data plane whose abandoned folder is configured again: it does
  // not act on a given-up name there.
  run duplicateFrameSparesAGivenUpVmInASetBackHomeTest = {
    givenUpAndSetBack
      .then(dpExecuteWith({ epoch: 1, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(world.get(1).exists and allInvariants)
  }

  // Negative control: the executor without the guard.
  run unguardedExecutorViolatesTest = {
    givenUpAndSetBack
      .then(dpExecuteUnder({ epoch: 1, name: 1, kind: DELETE_VM, proof: 1 }, false, 1, "unguarded"))
      .expect(not(givenUpNeverDeleted))
  }

  // A copy of a VM mayfly still manages, left in the abandoned folder: set back, the two homes
  // show the name and nothing acts on it.
  run setBackCopyOfAManagedVmIsNotActedOnTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), { ...stopped(1), twin: true }, R_ABSENT,
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("offline", "unreachable"))
      .then(issueNextWith(1))
      .then(homeUnlistedWith(false)).then(setBack)
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, true, 1))
      .expect(world.get(1).exists and world.get(1).twin and allInvariants)
  }

  // The limit: the copy moved by hand into the current home cannot be told from the VM mayfly
  // manages, and the delete takes it.
  run copyMovedByHandIsDeletedAsTheManagedVmTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), { ...stopped(1), twin: true }, R_ABSENT,
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("offline", "unreachable"))
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, true, 1))
      .then(moveWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(not(world.get(1).exists) and allInvariants)
  }

  /// The control's data plane that outlived the command, at the epoch of its frame.
  action keepTheSession = all {
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor,
    world' = world, net' = net, daemon' = daemon, dp' = { session: 1, safe: false }, plan' = plan,
    gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  /// A given-up VM's folder configured again, a delete of it still on a link: the guard's own
  /// check, whatever brought the frame.
  action givenUpAndSetBack: bool =
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), inOld(stopped(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHomeKeeping(Set(oldFrame(1, recWith(DELETING, 1))))).then(homeUnlistedWith(false))
      .then(setBack).then(keepTheSession)

  // The command lists no name that a VM of the current home carries: the copy stays managed.
  run copyInTheCurrentHomeIsNotGivenUpTest = {
    initHomes(recWith(BUSY, 1), recWith(BUSY, 2), { ...running(1), twin: true }, inOld(running(2)),
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome)
      .expect(places.givenUp == Set(2))
      .then(startTo(true)).then(finish("busy", "unreachable"))
      .expect(j.recs.get(1).phase == BUSY and j.recs.get(2).phase == LOST and allInvariants)
  }

  // The command twice: the list only grows, and nothing is recorded anew.
  run abandoningTwiceAddsNothingTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(crash).then(abandonHome).then(startTo(true))
      .expect(places.givenUp == Set(1))
      .then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == LOST and allInvariants)
  }

  // A VM of the current home that vanishes after an abandonment is not given up with it: it
  // reads as vanished.
  run vanishedVmOfAnotherHomeIsNotGivenUpTest = {
    initHomes(recWith(DELETING, 1), recWith(BUSY, 2), stopped(1), inOld(running(2)), R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(worldChangeWith(1, "vanish", 1))
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == DELETED and j.recs.get(2).phase == LOST and allInvariants)
  }

  // Negative control: the rule "every VM no home lists, while a home is abandoned".
  run givingUpEveryUnlistedVmViolatesTest = {
    initHomes(recWith(BUSY, 1), recWith(BUSY, 2), running(1), inOld(running(2)), R_ABSENT, 1, true,
              Set(), HOME_GONE)
      .then(abandonHome).then(worldChangeWith(1, "vanish", 1)).then(startTo(true))
      .then(classifyGiving(1, "unreachable", true))
      .expect(not(givenUpOnlyByEvidence))
  }

  // Negative control: the listing applied to a given-up record before it is given up.
  run listingBeforeTheAbandonmentViolatesTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), inOld(stopped(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true))
      .then(observeBeforeAbandonments(1))
      .expect(not(abandonedIsLostNeverDeleted))
  }

  // Negative control: the list read from the record at each start, after a clone made since.
  run readingTheRecordAgainViolatesTest = {
    initHomes(recWith(BUSY, 1), recWith(RESERVED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(homeUnlistedWith(false)).then(setBack)
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(issueNewClone(2))
      .expect(places.notedOld.contains(2) and places.givenUp == Set(1) and allInvariants)
      .then(crash).then(readTheRecordAgain)
      .expect(not(givenUpIsFrozen))
  }

  // A data plane that does not send the list yields no complete inventory while names are given
  // up.
  run oldSessionNeverReadsAGivenUpAbsenceTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(start).then(verify).then(mint).then(welcome)
      .then(inventoryOf(true, true, false, false))
      .expect(not(daemon.invOk) and allInvariants)
      .then(complete.fail())
  }

  // Negative control: the control plane takes that listing at its word.
  run believingAnOldSessionViolatesTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(start).then(verify).then(mint).then(welcome)
      .then(inventoryOf(true, true, false, true))
      .expect(not(noAbsenceBelowTheList))
  }

  // A given-up VM moved by hand into the current home before recovery recorded it: quarantined,
  // never adopted and deleted.
  run shownGivenUpNameIsQuarantinedTest = {
    movedBeforeRecovery
      .then(classifyWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == QUARANTINED)
      .then(classifyWith(2, "unreachable")).then(classifyStrayWith("unreachable")).then(complete)
      .expect(world.get(1).exists and allInvariants)
      .then(issueNextWith(1).fail())
  }

  // Negative control: the rule of a journal that was not rolled back adopts it, and it is deleted.
  run adoptingAShownGivenUpNameViolatesTest = {
    movedBeforeRecovery
      .then(classifyGiving(1, "unreachable", false))
      .then(classifyWith(2, "unreachable")).then(classifyStrayWith("unreachable")).then(complete)
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(not(givenUpNeverDeleted))
  }

  action movedBeforeRecovery: bool =
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), inOld(stopped(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(moveWith(1)).then(startTo(true))

  // A record ended by an abandonment remembers it: with the history lost, and the folder
  // configured again, its VM is reported, never deleted as leaked.
  run givenUpRecordSurvivesALostHistoryTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(crash).then(loseHistoryNaming(false)).then(moveForgottenVmBack(1))
      .then(startTo(true)).then(classifyWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == LOST and world.get(1).exists and allInvariants)
  }

  // A VM moved by hand between two managed homes is named by the next listing, so that giving
  // that folder up gives it up.
  run aListingNamesAHandedOverVmTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true,
              Set(), ONE_HOME)
      .then(handOver(1)).then(startTo(true))
      .expect(places.notedOld.contains(1))
      .then(crash).then(abandonHome)
      .expect(places.givenUp == Set(1) and allInvariants)
  }

  // Negative control: a record that dropped its names with its base leaves the VM to read as
  // gone.
  run losingNamesViolatesTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(dropBasesLosingNames).then(editHome).then(abandonHome)
      .then(startTo(true)).then(classifyWith(1, "unreachable"))
      .expect(not(noRecordReadsAGivenUpVmAbsent))
  }

  // The same with the names kept: given up, not read as gone.
  run keptNamesAreGivenUpTest = {
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, true, Set())
      .then(dropBases).then(editHome).then(abandonHome)
      .then(startTo(true)).then(classifyWith(1, "unreachable"))
      .expect(j.recs.get(1).phase == LOST and allInvariants)
  }

  // A name a remaining record also holds, its VM in the given-up folder (a retry went
  // elsewhere): still listed.
  run aNameInBothRecordsIsGivenUpByTheDiskTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(noteHere(1)).then(abandonHome)
      .expect(places.givenUp == Set(1) and allInvariants)
  }

  // The abandoned folder is configured again while it cannot be read: a listed home that cannot
  // be read leaves the listing incomplete, and admission closed.
  run unreadableSetBackHomeKeepsAdmissionClosedTest = {
    initHomes(recWith(QUARANTINED, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT,
              1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(crash).then(setBack).then(startTo(true))
      .expect(not(daemon.invOk) and allInvariants)
      .then(complete.fail())
  }

  /// A finished VM of the current home, its delete on the link, and then the old home unmounted.
  action deletingWithTheOldHomeGone: bool =
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), stopped(1), R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(issueNextWith(1)).then(homeUnlistedWith(true))

  run deleteGoesOnWhileAnotherHomeIsUnlistedTest = {
    deletingWithTheOldHomeGone
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(not(world.get(1).exists) and allInvariants)
      .then(inventoryWith(true)).expect(not(daemon.invOk) and j.recs.get(1).unknown)
      .then(homeUnlistedWith(false)).then(inventoryWith(true)).then(observeWith(1))
      .expect(j.recs.get(1).phase == DELETED and allInvariants)
  }

  // Control: with deletes waiting for every home, the finished VM stays as long as the disk is away.
  run waitingWithDeletesLeavesTheFinishedVmTest = {
    deletingWithTheOldHomeGone
      .then(dpExecuteUnder({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, true, 1, "waits"))
      .expect(world.get(1).exists and net.size() == 1)
  }

  run cloneWaitsForEveryHomeTest = {
    initWith(recWith(CLONING, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(issueNextWith(1)).then(homeUnlistedWith(true))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: CLONE_VM, proof: 0 }, false, 1))
      .expect(not(world.get(1).exists) and allInvariants)
  }

  action operatingWithAVmInTheOldHome: bool =
    initWith(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1, true,
             Set())
      .then(startTo(true)).then(finish("busy", "unreachable"))

  run aVmMovedBetweenTwoListingsIsNotAbsentTest = {
    operatingWithAVmInTheOldHome
      .then(inventoryRaced(1, true, false, true, true)).expect(not(daemon.invOk) and allInvariants)
      .then(inventoryWith(true)).expect(daemon.invOk and daemon.inv.get(1).exists)
  }

  run aVmMovedIntoBothListingsIsNotTakenTwiceTest = {
    operatingWithAVmInTheOldHome
      .then(inventoryRaced(1, true, true, true, true))
      .expect(not(daemon.invOk) and allInvariants)
  }

  // Control: one pass reads the moved VM as absent.
  run oneListingPassViolatesTest = {
    operatingWithAVmInTheOldHome
      .then(inventoryPasses(1, true, false, true, true, false, false))
      .expect(not(noAbsenceForAMovedVm))
  }

  // Control: a delete that reaches into the folder that cannot be read.
  run actingInAnUnreadFolderViolatesTest = {
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), inOld(stopped(1)), R_ABSENT, R_ABSENT, 1,
             true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(issueNextWith(1)).then(raiseOldFloor).then(homeUnlistedWith(true))
      .then(dpExecuteUnder({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1, "blind"))
      .expect(not(actOnlyInTheListingHome))
  }

  // Control: a clone that does not wait for every folder.
  run cloningWithoutEveryHomeViolatesTest = {
    initWith(recWith(CLONING, 1), recWith(DELETED, 2), R_ABSENT, R_ABSENT, R_ABSENT, 1, true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(issueNextWith(1)).then(homeUnlistedWith(true))
      .then(dpExecuteUnder({ epoch: 2, name: 1, kind: CLONE_VM, proof: 0 }, false, 1, "eager"))
      .expect(not(newWorkNeedsEveryHome))
  }

  // The same VM also lies in the unread folder (someone copied it): the delete acts in the read
  // one only. Once the other reads again the copy has the name and instance id of the VM being
  // deleted, and nothing tells it apart: the retried delete removes it, as it does a copy moved
  // by hand (`copyMovedByHandIsDeletedAsTheManagedVmTest`).
  run aCopyInAnUnreadFolderIsLeftUntilItIsReadAgainTest = {
    deletingWithTheOldHomeGone
      .then(copyWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(world.get(1).exists and not(inCurrentHome(world.get(1))) and allInvariants)
      .then(homeUnlistedWith(false)).then(inventoryWith(true)).then(observeWith(1))
      .then(issueNextWith(1)).then(raiseOldFloor)
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(not(world.get(1).exists) and allInvariants)
  }

  // The VM moves past the second listing of a pass whose first did not read the old home, so
  // both listings show nothing and only the rule on unread homes tells.
  run aHomeUnreadInTheFirstPassMakesTheListingIncompleteTest = {
    operatingWithAVmInTheOldHome
      .then(inventoryRaced(1, false, true, false, true))
      .expect(not(daemon.invOk) and allInvariants)
  }

  run aHomeUnreadInTheSecondPassMakesTheListingIncompleteTest = {
    operatingWithAVmInTheOldHome
      .then(inventoryRaced(1, false, false, true, false))
      .expect(not(daemon.invOk) and allInvariants)
  }

  run aHomeUnreadInBothPassesMakesTheListingIncompleteTest = {
    operatingWithAVmInTheOldHome
      .then(inventoryRaced(1, false, false, false, false))
      .expect(not(daemon.invOk) and allInvariants)
  }

  /// A clone frame of this session on the link for a name the old home holds: no action makes a
  /// VM there, so the frame is put on the link from the start.
  pure val CLONE_FRAME: Frame = { epoch: 2, name: 1, kind: CLONE_VM, proof: 0 }

  action cloningANameTheOldHomeShows: bool =
    initWith(recWith(CLONING, 1), recWith(DELETED, 2), inOld(stopped(2)), R_ABSENT, R_ABSENT, 1,
             true, Set(CLONE_FRAME))
      .then(startTo(true))

  run cloneLeavesANameAnotherHomeShowsTest = {
    cloningANameTheOldHomeShows
      .then(dpExecuteWith(CLONE_FRAME, false, 1))
      .expect(world.get(1).instance == 2 and not(inCurrentHome(world.get(1))) and allInvariants)
  }

  // Control: a clone that looks for the name in the current home alone.
  run cloningOverAnotherHomesNameViolatesTest = {
    cloningANameTheOldHomeShows
      .then(dpExecuteUnder(CLONE_FRAME, false, 1, "deaf"))
      .expect(not(newWorkNeedsEveryHome))
  }

  // Control: a delete that takes one of two copies.
  run deletingADoubledNameViolatesTest = {
    deletingWithTheOldHomeGone
      .then(homeUnlistedWith(false)).then(copyWith(1))
      .then(dpExecuteUnder({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1, "twice"))
      .expect(not(actOnlyInTheListingHome))
  }

  // After a restart with a home unread nothing is classified, so nothing is deleted: not the
  // finished VM of the current home either.
  run afterARestartNothingIsDeletedWhileAHomeIsUnreadTest = {
    deletingWithTheOldHomeGone
      .then(crash).then(startTo(true))
      .expect(not(daemon.invOk) and world.get(1).exists and allInvariants)
      .then(classifyWith(1, "unreachable")).then(classifyWith(2, "unreachable"))
      .expect(j.recs.get(1).seen != daemon.epoch)
      .then(beginCleanup.fail())
  }

  /// A delete on the link for a VM that is already gone.
  action deletingAGoneVm: bool =
    deletingWithTheOldHomeGone
      .then(homeUnlistedWith(false)).then(worldChangeWith(1, "vanish", 0))

  run aDeleteOfAGoneVmIsRecordedWhenEveryHomeReadsTest = {
    deletingAGoneVm
      .then(answerAbsent({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, false, true, true))
      .expect(j.recs.get(1).phase == DELETED and allInvariants)
  }

  run aGoneVmIsNotBelievedWhileAHomeIsUnreadTest = {
    deletingAGoneVm
      .then(answerAbsent({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, false, true, false)
              .fail())
  }

  action deletingAVmOfTheOldHome: bool =
    initWith(recWith(DELETING, 1), recWith(DELETED, 2), inOld(stopped(1)), R_ABSENT, R_ABSENT, 1,
             true, Set())
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(issueNextWith(1))

  run aVmMovedDuringTheLookupIsNotAnsweredAbsentTest = {
    deletingAVmOfTheOldHome
      .then(answerAbsent({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, true, false, true, true)
              .fail())
  }

  // Control: an absent answer from one pass records a VM that was moved past it.
  run answeringAbsentFromOnePassViolatesTest = {
    deletingAVmOfTheOldHome
      .then(answerAbsentPasses({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, true, false, true,
                               true, false, false))
      .expect(not(noAbsenceForAMovedVm))
  }

  // Control: an absent answer that takes an unread home for an empty one.
  run answeringAbsentOverAnUnreadHomeViolatesTest = {
    deletingAVmOfTheOldHome
      .then(answerAbsentPasses({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, false, false,
                               false, true, true))
      .expect(not(noAbsenceWhileAHomeIsUnlisted))
  }

  // A clone delivered after its VM vanished, into a folder that had not noted the name: the data
  // plane's note puts it on record there, so that giving the folder up gives it up.
  run cloneDeliveredAfterItsVmVanished(rule: str): bool = {
    val frame = oldFrame(2, recWith(CLONING, 2))
    initHomes(recWith(RESERVED, 1), recWith(CLONING, 2), R_ABSENT, inOld(stopped(1)), R_ABSENT, 1,
              true, Set(frame), ONE_HOME)
      .then(worldChangeWith(2, "vanish", 1))
      .then(dpExecuteUnder(frame, true, 1, rule))
      .then(editHome).then(abandonHome)
      .then(startTo(true)).then(classifyWith(2, "unreachable"))
  }

  run aCloneDeliveredAfterItsVmVanishedIsNamedInItsFolderTest = {
    cloneDeliveredAfterItsVmVanished("decided")
      .expect(places.givenUp == Set(2) and j.recs.get(2).phase == LOST and allInvariants)
  }

  // Negative control: a clone that notes nothing leaves its VM to read as absent in the folder
  // given up.
  run aCloneThatNotesNothingViolatesTest = {
    cloneDeliveredAfterItsVmVanished("unnoting")
      .expect(places.givenUp == Set() and not(noRecordReadsAGivenUpVmAbsent))
  }

  // Each name's part of `noVmInAForgottenHome` fails for its own VM, and only for it.
  run eachNamesPartFailsForItsOwnVmViolatesTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(loseHistoryNaming(false))
      .expect(not(noFirstVmInAForgottenHome) and noSecondVmInAForgottenHome
        and noStrayVmInAForgottenHome and noBaseInAForgottenHome and not(noVmInAForgottenHome))
  }
}

