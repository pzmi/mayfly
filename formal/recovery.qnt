// -*- mode: Bluespec; -*-
/**
 * The recovery model (KER-07): the startup use case of one host (plan §10) across restarts,
 * and the recovery decision table it applies to each VM. The Rust table is
 * `mayfly_control_domain::operations::recovery::classify`; `classify` below is its
 * abstraction for the inputs this model generates, and the conformance driver (VER-01) maps
 * each action onto the startup use case.
 *
 * Durable state survives a crash: the journal (`j`: the attempts' records, the highest minted
 * epoch, the safe-mode marker of `HostRun`, the GitHub messages recorded), the backup taken
 * before every migration (`backup`), the external epoch floor in `TART_HOME` (`homeFloor`), the
 * provider (`world`, with whether each VM runs and under a live shim), the frames on the link (`net`) and
 * the recovery plan's stream (`plan`). The run (`run`) and the data plane's session (`dp`)
 * are volatile. A crash can happen between any two actions, so it happens at every await of
 * the startup sequence: after the backup, after the epoch is minted and before the floor is
 * raised, between the inventory and each classification, between a GitHub message's record
 * and its ack.
 *
 * Every reply of the data plane is lost: an effect is learned only from an inventory, which
 * is the hardest case for I10. A frame stays on the link after it executes (at-least-once) and
 * may arrive in a later session, where it is never executed (ADR 0042).
 *
 * Terminal mode (RT-05a, RT-05b, ADR 0031's amendments): the first Ctrl-C after recovery
 * completed in a trusted journal is a graceful stop (`stopping`). The run admits nothing new, the
 * stop retires every record whose VM serves no job (`stopRetireWith`), a listening runner only
 * once GitHub removed it (`stopDeregisterWith`), the saga deletes each with its proof as after any
 * retirement, and the daemon exits only once every record is settled (deleted, lost or
 * quarantined: `gracefulExit`). A runner under its job is never retired; the stop follows it to
 * its job's end (`stopJobOverWith`) instead, and the third Ctrl-C (or the busy wait
 * running out) is P24, which this model reads as a `crash`: the volatile run is lost, the
 * journal and the provider are kept, and the next start's recovery continues what the stop left.
 * Admission closes for the stopping run in memory only (the reconciler plans the host as
 * draining, `formal/scheduling.qnt`'s drain), so nothing is left that the next start must undo;
 * the capacity it advertised is re-planned by the next run.
 *
 * **Two `TART_HOME`s** (OPS-01C, ADR 0095 decision 10: a restart after an edit starts in the
 * new places and the VMs in the old home stay managed). Each VM is in the current home, in the
 * old one (`Vm.old`), or, as an operator's copy, in both (`Vm.twin`). One listing covers every
 * home: it is complete only if the old home could be listed (`old.unlisted`) and no name is in
 * two homes, so a VM is never absent because its home was not read. The homes are listed one after
 * another, the current one first, in two passes that must agree, so that a VM an operator moved
 * from one home to the other between two listings is not absent either (`inventoryRaced`; one
 * move in each pass at most: a VM moved back between the passes and away again within the second
 * would be missed by both). Each pass reads the old home or not on its own: unread in either, the
 * listing is incomplete, never compared as empty. A delete's own "no such VM" answer, which
 * records the VM deleted, is a reading of absence by the same rule (`answerAbsent`, ADR 0053).
 * A delete of a listed VM needs no absence: it acts on the VM a listed home shows, by
 * its proof, also while the other home cannot be read, and on no name two listed homes show. A
 * clone, which makes something, waits for every home. The operator can abandon a home gone for good
 * (`abandonHome`, `install --replace --leave-vms`, while the daemon is down): the next recovery
 * records each attempt whose VM no remaining home lists as lost by abandonment, never as
 * deleted, and before the inventory is read as absence. An old home that holds no VM and is no
 * longer listed (drained) is this model's current home alone.
 *
 * A VM given up so is never deleted by mayfly. The places history, outside the journal, keeps
 * that the home was abandoned: the data plane never acts on a VM it finds in that home, also
 * when the home is listed again (`tart_home` set back); a settled record's listed VM is only
 * reported; after a rolled-back journal a safe-mode plan proposes quarantine for a live record's
 * listed VM; and a delete removes only the listing home's copy. That the abandonment was recorded
 * is the journal's own fact (`Journal.abandonRecorded`), so a restore to before it records it
 * again. Every record of this model is older than the abandonment; a later one is not bound by it.
 *
 * The limit: a copy moved by hand out of the abandoned home into a listed one has the name and
 * instance id of a VM mayfly still manages, cannot be told apart from it, and is spared only while
 * it stays in the abandoned home. The same holds of a copy, in another of the homes, of a VM
 * being deleted: a delete that ran while that home could not be read takes the copy too once it
 * reads again, by the retried delete or at the next start as a leaked VM, as it carries the name
 * and instance id and so passes the whole proof. Not modelled: a current home that cannot be
 * read.
 *
 * **A missing floor file** (ADR 0026, ADR 0087). The floor is three records: the current home's
 * file (`homeFloor`), a mark in the state folder (`places.mark`) that every kind of run raises,
 * and the places history (`places.notedFloor`). They differ after a session the history did not
 * take, or one cut between the file and the mark. A start with the file missing goes ahead only
 * under `mayStartWithoutItsFloor`; `tart_home` can be edited (`editHome`), the file, the mark and
 * the history lost (`loseFloorFile`, `loseMark`, `loseHistory`).
 *
 * **What may be minted again** (I17). No epoch a session made something under is minted again
 * (`madeEpochMintedAgain`), unless the mark was lost (`markLost`), and no frame crosses sessions
 * (`noFrameCrossesSessions`), lost or not. The limit behind `markLost`: the mark lost or rolled
 * back, the home's file lost, rolled back or in a folder left unread, and no history covering the
 * session. The model makes by `CLONE_VM` alone and keeps one former home, which stays listed
 * after `loseHistory`: the code takes its former homes from the history, so it would not list it.
 */
module recovery {
  // ---- constants ----------------------------------------------------------------------------

  /// Attempt ids; attempt `a`'s VM is named `a`.
  pure val ATTEMPTS = Set(1, 2)
  /// The image base (`mfb-*`), a VM no attempt names (I05).
  pure val BASE = 0
  /// An `mf-*` name no attempt records (managed-looking, I04).
  pure val STRAY = 3
  pure val NAMES = Set(BASE, 1, 2, STRAY)
  /// The journal streams a plan binds: `HOSTRUN` and each attempt's (stream `a` is attempt `a`'s).
  pure val HOSTRUN = 0
  pure val STREAMS = Set(HOSTRUN, 1, 2)
  /// A plan action whose own write has not run (revisions start at 0).
  pure val UNWRITTEN = -1
  /// Provider instance ids (the random MAC of ADR 0026).
  pure val INSTANCES = Set(1, 2)
  /// GitHub scale-set messages.
  pure val MSGS = Set(1, 2)
  pure val NONE = 0
  /// Pipeline steps of one healthy start: open, verify, mint, welcome, inventory, two
  /// classifications, the stray, completion (I11).
  pure val PIPELINE = 9

  // Record phases (`vm_state` of dm §6.4, the ones recovery meets). `NotStarted`, `Closed` and
  // `Backoff{stage}` are Rust-only rows (a backoff decides as its stage does; see
  // `doc/formal-models.md`).
  pure val RESERVED = "Reserved"
  pure val CLONING = "Cloning"
  pure val BOOTING = "Booting"
  pure val VERIFYING = "Verifying"
  pure val PREPARED = "Prepared"
  pure val ACTIVATING = "Activating"
  pure val LISTENING = "Listening"
  pure val BUSY = "Busy"
  pure val FINISHED = "Finished"
  pure val RETIRING = "Retiring"
  pure val DELETING = "Deleting"
  pure val DELETED = "Deleted"
  pure val LOST = "Lost"
  pure val QUARANTINED = "Quarantined"
  /// Not a phase: the `mf-*` name no attempt records goes through `classify` as this.
  pure val UNRECORDED = "Unrecorded"
  pure val INIT_PHASES = Set(RESERVED, CLONING, VERIFYING, PREPARED, ACTIVATING, LISTENING, BUSY,
                             FINISHED, DELETING, DELETED, QUARANTINED)

  pure val NO_DIRECTIVE = "none"
  pure val CLONE_VM = "CloneVm"
  pure val DELETE_VM = "DeleteVm"

  // Run phases: the startup sequence of plan §10.
  pure val DOWN = "down"
  pure val OPENED = "opened"
  pure val VERIFIED = "verified"
  pure val MINTED = "minted"
  pure val WELCOMED = "welcomed"
  pure val INVENTORIED = "inventoried"
  /// Every record is classified and only the image listing is missing: finished VMs are cleaned
  /// up, nothing is cloned and admission stays closed (OPS-01C).
  pure val CLEANING = "cleaning"
  pure val OPERATING = "operating"
  /// Terminal mode's graceful stop (RT-05a): after recovery, until every record settled.
  pure val STOPPING = "stopping"

  // The attempt's runner registration and GitHub's view of its runner (`GithubView`), an
  // environment choice read at classification: "not_registered" and "issued_not_delivered" are
  // what the journal records of the registration, the others what GitHub shows.
  pure val GH_VIEWS = Set("not_registered", "issued_not_delivered", "online", "busy", "offline",
                          "absent", "unreachable")

  // Decisions (`recovery::Decision`; a proposal in safe mode is `safe:` + its action).
  pure val WAIT = "wait"
  pure val ADOPT = "adopt"
  pure val RETRY = "retry_same_name"
  pure val RETIRE = "retire"
  /// The JIT may have reached something else: deregister the runner by its journaled id
  /// (before any stop, the registration model's `deregisterBeforeStop`), then retire.
  pure val PRESUME_LEAKED = "presume_leaked"
  pure val CONFIRM_DELETED = "confirm_deleted"
  pure val MARK_LOST = "mark_lost"
  pure val DELETE_LEAKED = "delete_leaked"
  pure val SUSPEND = "suspend_cleanup"
  pure val QUARANTINE = "quarantine"
  pure val KEEP = "keep"
  pure val REPORT = "report"
  pure val IGNORE = "ignore"
  /// The attempt's VM is in no remaining home after its home was abandoned: lost, "no longer
  /// managed", which says nothing of whether the VM still exists.
  pure val ABANDON = "abandon"

  // ---- state --------------------------------------------------------------------------------

  type Record = {
    phase: str,
    // recorded from VmCloned; NONE before
    instance: int,
    // the pending overlay; every pending outcome here is Unknown (replies are lost). That is the
    // overlay of a directive the relay recorded sent: the adoption makes it Unknown
    // (`lifecycle.qnt`'s `adopted`, CP-04D). One issued and not recorded sent is not modelled
    // here: it stays in flight, and the relay's re-send under the new epoch resolves it (the data
    // plane re-observes the name, ADR 0042 Decision 4)
    pending: str,
    unknown: bool,
    // the highest run epoch the attempt accepted (`AttemptAdopted`)
    epoch: int,
    // the run epoch of the run that classified it; NONE before
    seen: int,
    // cleanup suspended for inspection
    hold: bool,
  }

  type Journal = {
    // the highest minted epoch (`EpochMinted` of `HostRun`)
    epoch: int,
    // the revision of each stream a plan binds (`HostRun` and the attempts): the heads, per
    // stream, as `RecoveryPlan` binds them (KER-10F)
    heads: int -> int,
    recs: int -> Record,
    // `HostRun.safe_mode`
    safe: bool,
    // every stored kind is known and the structure verifies
    verifies: bool,
    // GitHub messages recorded (the listener's inbox)
    msgs: Set[int],
    // a completed recovery recorded the abandonment of the old home
    abandonRecorded: bool,
    // safe mode was entered with the journal below the epoch floor, among its recorded reasons
    rolledBack: bool,
  }

  /// A VM as the inventory lists it. A stopped VM stands for both rows of plan §10's "stopped"
  /// (its shim wrote `exit.json`, or the host rebooted under it): the table reads them alike.
  /// `old`: it is in the old `TART_HOME`. `twin`: a copy of it (same name and instance id) is in
  /// the other home too.
  type Vm = { exists: bool, instance: int, running: bool, shim: bool, old: bool, twin: bool }

  /// The old home, as the places history has it: whether it can be listed now, whether the
  /// operator abandoned it, and whether the abandoned folder is listed again. The history is
  /// outside the journal, so a restore does not undo it. `forgotten`: nothing outside the
  /// journal names the folder, so no run looks into it. `pathLost`: only the id is left, in a
  /// base record, and nothing says where the folder is: it is `unlisted` (the listing is
  /// incomplete, nothing there is read, no route and no floor) until `tart_home` is set back
  /// to it.
  type OldHome = { unlisted: bool, abandoned: bool, back: bool, forgotten: bool, pathLost: bool }

  type Frame = { epoch: int, name: int, kind: str, proof: int }

  /// What the state folder keeps beside the journal. `mark`: the highest floor this folder's
  /// runs have entered, whatever their kind, `NONE` for a folder of a build that kept none.
  /// `notedFloor`: the highest floor the places history holds, `NONE` when it holds none.
  /// `held`: it has seen a floor in the current home. `basesHere`, `basesElsewhere`: the base
  /// registry records a base of the current home, of another one. `known`: the history has an
  /// entry for the current home, with its id, so that it is listed after another edit.
  /// `hasId`: the current home has its `mayfly-home-id`, which a base record can name.
  /// `idElsewhere`, `heldElsewhere`: `hasId` and `held` of the other home.
  type Places = { mark: int, notedFloor: int, held: bool, basesHere: bool, basesElsewhere: bool,
                  known: bool, hasId: bool, idElsewhere: bool, heldElsewhere: bool }

  type Run = {
    phase: str,
    epoch: int,
    safe: bool,
    // the last inventory: complete or not, and what it listed
    invOk: bool,
    // and whether it listed the image store
    invImages: bool,
    inv: int -> Vm,
    // the old home, not abandoned, could not be listed when that inventory was taken
    invUnlisted: bool,
    // the stray name was classified in this run
    strayDone: bool,
    // the places history holds this session's floor
    noted: bool,
  }

  type Dp = { session: int, safe: bool }

  type Plan = {
    // "none" | "proposed" | "approved" | "refused" | "completed"
    phase: str,
    // the bound heads, advanced only by the plan's own writes
    heads: int -> int,
    ep: int,
    inv: int -> Vm,
    actions: int -> str,
    intent: Set[int],
    // the plan's own write of action `a` (its attempt command's unit): the stream's revision
    // before it, UNWRITTEN until it ran
    wrote: int -> int,
    done: Set[int],
  }

  /// GitHub's side and the guests': its messages, and the attempts whose job is over (its
  /// completion read with the runner's exit, or P12's grace and its probe), set by the environment
  /// alone (`jobEndsWith`). An attempt serves one job, so it stays set.
  type Gh = { pending: Set[int], acked: Set[int], jobsOver: Set[int] }

  type Ghost = {
    // "init" | "pipeline" | "observation" | "saga" | "plan" | "env" | "fault"
    lastKind: str,
    // consecutive pipeline steps since the last fault (I11)
    progress: int,
    // the epochs a session made something under (a clone issued; a start and a launch are not
    // actions of this model)
    made: Set[int],
    // a session was entered at or below an epoch of `made`
    madeEpochMintedAgain: bool,
    // the state folder's mark was lost, and no session entered since was above all that made
    // something, or a number was repeated
    markLost: bool,
    // the frames on the link that sessions before this one sent
    earlier: Set[Frame],
    // one of them was carried out, or answered, in a later session
    crossedSession: bool,
    trustedBelowFloor: bool,
    epochUsedAboveFloor: bool,
    staleExecuted: bool,
    effectInSafe: bool,
    destructiveInSafe: bool,
    deleteWithoutProof: bool,
    deletedUnrecorded: bool,
    // a name no record names got a decision other than wait, report or ignore
    unrecordedTouched: bool,
    baseTargeted: bool,
    quarantinedDeleted: bool,
    busyRetiredWhileRunning: bool,
    unknownClearedWithoutObservation: bool,
    inconsistentResolution: bool,
    absenceFromIncomplete: bool,
    admittedOnIncomplete: bool,
    planUnbound: bool,
    outcomeWithoutIntent: bool,
    ackWithoutRecord: bool,
    // the graceful stop exited with a record that was not settled (RT-05a)
    stopExitUnsettled: bool,
    // an absence was read while a home was not listed
    absenceWhileUnlisted: bool,
    // an effect on an existing VM in a home that could not be read, or on a name two homes showed
    actedOutsideListingHome: bool,
    // a VM was made without every remaining home read, or under a name one of them showed
    newWorkWithoutEveryHome: bool,
    // a record was given up with no abandonment pending or with its VM listed, or one under a
    // pending abandonment ended other than lost by it, or a VM only in the abandoned home was
    // deleted
    abandonedMisrecorded: bool,
    // a clone was issued before recovery completed
    cloneBeforeComplete: bool,
    // admission opened on an inventory without an image listing
    admittedWithoutImages: bool,
    // an effect in a home whose floor file did not hold the session's epoch
    effectBelowFloor: bool,
    // a listing was taken as complete without a VM that a move put past it
    absentButThere: bool,
    // something that makes a VM was issued before the history held the session's floor
    cloneUnnoted: bool,
    // a record was classified twice in one run, or outside the run's one classification
    reclassified: bool,
    // the heads the plan was drawn from, advanced by its own writes only: what a bound plan
    // must still see (KER-10F)
    ownHeads: int -> int,
  }

  var j: Journal
  var backup: Journal
  /// The current home's floor file; `NONE` when it is missing.
  var homeFloor: int
  /// What the places history and the base registry hold, outside the journal and the homes.
  var places: Places
  /// The floor file of the old home.
  var oldFloor: int
  var world: int -> Vm
  var net: Set[Frame]
  var daemon: Run
  var dp: Dp
  var plan: Plan
  var gh: Gh
  var old: OldHome
  /// The world's facts behind `givenUpNeverDeleted`, which no guard reads. A decision to
  /// `abandon` fills `spared` with the name whose VM exists, and `complete` fills `left` with the
  /// names the abandoned home then holds (copies of listed VMs); only the environment empties
  /// them, by removing that VM, or for `left` by moving the copy into a listed home. So the guard
  /// that decides is also what marks a VM as given up: a decision that gives up too early is
  /// caught by `abandonedIsLostNeverDeleted` and by the scenarios, not by this.
  var spared: Set[int]
  var left: Set[int]
  var g: Ghost

  // ---- helpers ------------------------------------------------------------------------------

  pure val NO_VM = { exists: false, instance: NONE, running: false, shim: false, old: false,
                     twin: false }
  pure val EMPTY_INV = NAMES.mapBy(_ => NO_VM)

  pure val ONE_HOME: OldHome = { unlisted: false, abandoned: false, back: false, forgotten: false, pathLost: false }

  pure def inCurrentHome(vm: Vm): bool = vm.exists and (not(vm.old) or vm.twin)
  pure def inOldHome(vm: Vm): bool = vm.exists and (vm.old or vm.twin)

  /// Whether a listing of the remaining homes shows the VM.
  pure def listedIn(h: OldHome, vm: Vm): bool =
    inCurrentHome(vm) or (inOldHome(vm) and (not(h.abandoned) or h.back))

  /// Whether mayfly's listing shows it: `listedIn`, less a home it has forgotten.
  pure def seenIn(h: OldHome, vm: Vm): bool =
    inCurrentHome(vm) or (not(h.forgotten) and listedIn(h, vm))

  /// The record of the folder `tart_home` leaves: listed when the history names it (`known`),
  /// by its id alone when only a base record does (`named`), else forgotten.
  pure def leftHome(h: OldHome, known: bool, named: bool): OldHome =
    { ...h, forgotten: not(known) and not(named), unlisted: not(known) and named,
      pathLost: not(known) and named }

  /// What the former folder is once the history no longer names it: its id alone, when a base
  /// record names it, else forgotten when something is in it.
  pure def unnamedHome(h: OldHome, named: bool, holds: bool): OldHome =
    if (h.abandoned or h.forgotten or h.pathLost) h
    else if (named) { ...h, unlisted: true, pathLost: true }
    else if (holds) { ...h, unlisted: false, forgotten: true }
    else h

  /// Two homes list the name: a copy an operator made, never acted on.
  pure def duplicated(h: OldHome, vm: Vm): bool =
    inCurrentHome(vm) and inOldHome(vm) and (not(h.abandoned) or h.back) and not(h.forgotten)

  /// Whether a home that can be read shows the VM now.
  pure def shownNow(h: OldHome, vm: Vm): bool =
    inCurrentHome(vm) or (not(h.unlisted) and seenIn(h, vm))

  /// Two homes that can be read show the name.
  pure def shownTwice(h: OldHome, vm: Vm): bool = duplicated(h, vm) and not(h.unlisted)

  /// A home the listing must cover cannot be read.
  pure def homeUnlisted(h: OldHome): bool =
    h.unlisted and (not(h.abandoned) or h.back) and not(h.forgotten)

  /// The operator abandoned the old home and the journal does not yet say a completed recovery
  /// recorded it.
  pure def abandonPending(h: OldHome, journal: Journal): bool =
    h.abandoned and not(journal.abandonRecorded)

  /// Whether a listing of every remaining home can be complete over `w`.
  pure def listable(h: OldHome, w: int -> Vm): bool =
    not(homeUnlisted(h)) and NAMES.forall(n => not(duplicated(h, w.get(n))))

  pure def terminal(phase: str): bool = Set(DELETED, LOST).contains(phase)

  pure def max2(x: int, y: int): int = if (x > y) x else y

  /// One append to stream `s`.
  pure def bump(heads: int -> int, s: int): int -> int = heads.set(s, heads.get(s) + 1)

  /// A VM that should be booted and idle with no runner: kept only under a live shim (then
  /// verified again before it is used), else retired.
  pure def preparedVm(vm: Vm): str = if (vm.running and vm.shim) ADOPT else RETIRE

  /// The decision table for one name, abstracted to this model's inputs: an attempt's record, or
  /// `UNRECORDED` for a name no attempt records. GitHub's view is read only for the phases that
  /// can hold a registration (Prepared, Activating, Listening, Busy, Deleting). `safe`: the
  /// journal is not trusted (below the floor, unknown kind, failed verification, safe-mode
  /// marker); the decision is then a plan proposal, never destructive.
  pure def classify(safe: bool, r: Record, vm: Vm, complete: bool, view: str): str =
    if (not(complete)) WAIT
    else if (safe) proposal(r, vm)
    // an `mf-*` name no record names: reported for operator review, never touched (I04)
    else if (r.phase == UNRECORDED) (if (vm.exists) REPORT else IGNORE)
    else if (r.phase == QUARANTINED) KEEP
    else if (vm.exists and r.instance != NONE and vm.instance != r.instance)
      if (terminal(r.phase)) REPORT else QUARANTINE
    else if (r.phase == CLONING)
      if (not(vm.exists)) RETRY
      else if (r.pending == CLONE_VM) ADOPT
      // a VM of our exact name we never asked for: ownership doubt
      else QUARANTINE
    else if (not(vm.exists))
      if (r.phase == DELETING) CONFIRM_DELETED
      else if (terminal(r.phase)) IGNORE
      // nothing was cloned yet: the reservation continues
      else if (r.phase == RESERVED) ADOPT
      else MARK_LOST
    // present, and the recorded instance id matches (or none recorded on a terminal record)
    else if (terminal(r.phase)) (if (r.instance == NONE) REPORT else DELETE_LEAKED)
    // a VM of our name before any clone was issued: ownership doubt
    else if (r.phase == RESERVED) QUARANTINE
    else if (r.phase == BOOTING) (if (vm.running and not(vm.shim)) RETIRE else ADOPT)
    else if (r.phase == VERIFYING) preparedVm(vm)
    // a runner GitHub knows for an attempt that never activated is an outcome the journal
    // cannot prove: quarantined before the VM's liveness is read, so a stopped VM's evidence is
    // kept and nothing is deleted on the doubt (ADR 0025); the runner has no journaled id, so
    // the reaper could only report it (ADR 0029)
    else if (r.phase == PREPARED)
      if (Set("issued_not_delivered", "online", "busy", "offline").contains(view)) QUARANTINE
      else preparedVm(vm)
    // the launch's outcome is unknown, so the JIT is presumed leaked (I22, P13), except that a
    // runner GitHub shows running a job is never retired (F13): adopt and monitor it
    else if (r.phase == ACTIVATING)
      if (view == "not_registered") preparedVm(vm)
      else if (view == "busy") ADOPT
      else PRESUME_LEAKED
    else if (r.phase == LISTENING)
      if (not(vm.running)) RETIRE
      else if (view == "absent") RETIRE
      else if (Set("not_registered", "issued_not_delivered").contains(view)) PRESUME_LEAKED
      else ADOPT
    // a Busy VM that runs is never retired, whatever GitHub says (F13); a stopped one only
    // once GitHub shows its runner offline or gone, never on `unreachable`
    else if (r.phase == BUSY)
      if (not(vm.running) and Set("offline", "absent").contains(view)) RETIRE
      else ADOPT
    else if (r.phase == DELETING)
      if (Set("online", "busy").contains(view)) SUSPEND else ADOPT
    // Finished, Retiring: cleanup continues
    else ADOPT

  /// Safe mode: a proposal for the recovery plan, never destructive (ADR 0025: quarantine
  /// what cannot be proven; nothing is deleted on a doubt).
  pure def proposal(r: Record, vm: Vm): str =
    if (r.phase == UNRECORDED) (if (vm.exists) REPORT else IGNORE)
    else if (r.phase == QUARANTINED) KEEP
    else if (not(vm.exists)) (if (terminal(r.phase)) IGNORE else MARK_LOST)
    else if (terminal(r.phase)) REPORT
    else if (r.instance != NONE and vm.instance == r.instance) ADOPT
    else QUARANTINE

  /// `classify` once a home was abandoned.
  ///
  /// A VM that is listed: a settled record's is reported, never deleted as leaked, and after a
  /// rolled-back journal a live record's is proposed for quarantine, because that journal may
  /// know a VM that was given up, or a copy left in the abandoned home, as its own. Otherwise
  /// safe mode adopts: `Lost` is final, so only a restore makes a given-up record live again.
  ///
  /// A VM that is not listed, while the abandonment is pending: not read as absence (no retry,
  /// no confirmed delete, no vanished VM) but recorded lost by the abandonment, a quarantined
  /// record included. A reservation has no VM yet and goes on; a settled record is left alone.
  pure def abandoning(h: OldHome, pending: bool, rolledBack: bool, d: str, r: Record, vm: Vm): str =
    if (d == WAIT) d
    else if (vm.exists)
      if (h.abandoned and d == DELETE_LEAKED) REPORT
      else if (h.abandoned and rolledBack and not(terminal(r.phase)) and r.phase != QUARANTINED
               and r.phase != UNRECORDED) QUARANTINE
      else d
    else if (pending and not(terminal(r.phase)) and r.phase != RESERVED
             and r.phase != UNRECORDED) ABANDON
    else d

  pure def destructive(d: str): bool = Set(RETRY, RETIRE, PRESUME_LEAKED, DELETE_LEAKED).contains(d)

  /// The only decisions a name no record names may get (I04).
  pure def untouched(d: str): bool = Set(WAIT, REPORT, IGNORE).contains(d)

  /// A quarantined record got a decision other than keep (or wait, on an incomplete inventory):
  /// recovery never retires, deletes, adopts or releases it (I28, ADR 0025). Its release on a
  /// complete inventory without the VM belongs to the attempt's own reading of that inventory
  /// (`lifecycle.qnt`'s `inventoryAbsent`: a recorded VM vanished, DEC-07), not to recovery.
  pure def notKept(r: Record, d: str, vm: Vm, pending: bool): bool =
    r.phase == QUARANTINED and not(Set(KEEP, WAIT).contains(d))
      and not(d == ABANDON and pending and not(vm.exists))

  /// An abandonment read wrongly by a decision: a record given up with none pending or with its
  /// VM listed, or an unlisted one under a pending abandonment read as anything else.
  pure def misread(pending: bool, d: str, r: Record, vm: Vm): bool = or {
    d == ABANDON and (not(pending) or vm.exists),
    pending and not(vm.exists) and r.phase != RESERVED
      and Set(RETRY, CONFIRM_DELETED, MARK_LOST).contains(d),
  }

  /// A running VM whose runner may serve a job was retired (F13): a Busy attempt, or one that
  /// can hold a registration while GitHub shows its runner busy.
  pure def retiredWhileServing(r: Record, d: str, vm: Vm, view: str): bool =
    vm.running and destructive(d)
      and (r.phase == BUSY
           or (view == "busy" and Set(PREPARED, ACTIVATING, LISTENING, DELETING).contains(r.phase)))

  /// Whether the decision reads the VM's absence.
  pure def readsAbsence(d: str): bool =
    Set(RETRY, CONFIRM_DELETED, MARK_LOST, ABANDON).contains(d)

  /// The record after a decision, under run epoch `e`. A pending outcome is resolved here only
  /// by what the inventory showed.
  pure def apply(r: Record, d: str, vm: Vm, e: int): Record = {
    val seen = { ...r, seen: e }
    val cleared = { ...seen, pending: NO_DIRECTIVE, unknown: false }
    if (d == WAIT) r
    else if (d == KEEP or d == REPORT or d == IGNORE) seen
    else if (d == ADOPT)
      if (r.phase == CLONING) { ...cleared, phase: BOOTING, instance: vm.instance, epoch: e }
      // a pending delete of a present VM was not applied; the saga issues it again
      else { ...cleared, epoch: e }
    else if (d == RETRY) { ...cleared, phase: CLONING, epoch: e }
    else if (d == RETIRE or d == PRESUME_LEAKED) { ...cleared, phase: RETIRING, epoch: e }
    else if (d == CONFIRM_DELETED) { ...cleared, phase: DELETED }
    else if (d == MARK_LOST or d == ABANDON) { ...cleared, phase: LOST }
    else if (d == DELETE_LEAKED) { ...cleared, phase: DELETING, epoch: e }
    else if (d == SUSPEND) { ...cleared, hold: true, epoch: e }
    // QUARANTINE
    else { ...cleared, phase: QUARANTINED }
  }

  /// A resolution of an Unknown outcome agrees with what the inventory listed: a present VM
  /// is never read as a clone not applied or as deleted, an absent one never as a clone applied
  /// or as a VM still there.
  pure def consistent(before: Record, after: Record, vm: Vm): bool =
    if (not(before.unknown) or after.unknown) true
    else if (before.pending == CLONE_VM)
      if (vm.exists) not(Set(CLONING, LOST).contains(after.phase))
        and (after.phase != BOOTING or after.instance == vm.instance)
      else after.phase != BOOTING
    else terminal(after.phase) == not(vm.exists)

  pure def clearedUnknown(before: Journal, after: Journal): bool =
    ATTEMPTS.exists(a => before.recs.get(a).unknown and not(after.recs.get(a).unknown))

  /// `kind` "abandonment" is I10's one exception: it clears an Unknown outcome that no listing
  /// showed, and claims nothing about the VM.
  pure def ghostAfter(g0: Ghost, kind: str, before: Journal, after: Journal): Ghost = {
    ...g0,
    lastKind: kind,
    progress:
      if (kind == "pipeline") g0.progress + 1
      else if (kind == "fault") 0
      else g0.progress,
    unknownClearedWithoutObservation: g0.unknownClearedWithoutObservation
      or (clearedUnknown(before, after)
          and not(Set("observation", "abandonment", "fault").contains(kind))),
  }

  action commit(kind: str, j2: Journal, daemon2: Run, ghost: Ghost): bool =
    commitWorld(kind, j2, daemon2, ghost, world)

  action commitWorld(kind: str, j2: Journal, daemon2: Run, ghost: Ghost, w2: int -> Vm): bool = all {
    j' = j2,
    daemon' = daemon2,
    backup' = backup,
    homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor,
    world' = w2,
    net' = net,
    dp' = dp,
    plan' = plan,
    gh' = gh,
    old' = old,
    spared' = spared,
    left' = left,
    g' = ghostAfter(ghost, kind, j, j2),
  }

  /// The old home can be read and is still mayfly's to act in.
  val oldReadable = not(old.unlisted) and not(old.abandoned) and not(old.forgotten)

  /// The floor the state folder records: the mark's or the history's. Either stands in for a
  /// home's missing file.
  val recordedFloor = max2(places.mark, places.notedFloor)

  /// `external` as a start that does not read the mark sees it: its control.
  val externalWithoutMark = {
    val own = max2(homeFloor, places.notedFloor)
    if (oldReadable) max2(own, oldFloor) else own
  }

  /// The external floor a start reads: the mark's, the history's, the current home's file, and
  /// the old home's when it can be read.
  val external = max2(externalWithoutMark, places.mark)

  /// Mayfly's own in the current home: a recorded base, or a VM it lists there. (A current home
  /// that cannot be listed is not modelled.)
  val evidenceHere = places.basesHere
    or ATTEMPTS.union(Set(STRAY)).exists(n => inCurrentHome(world.get(n)))

  /// Whether what is known of former folders covers this host's: the history lists them, or the
  /// base registry records no other one. The mark says how far the sessions went and names no
  /// folder, so it does not count.
  val noFolderForgotten = places.notedFloor != NONE or not(places.basesElsewhere)

  /// Whether a start may go ahead with the current home's floor file missing (ADR 0026, ADR
  /// 0087): only where this folder never held one (an unmounted disk leaves an empty folder at the
  /// same path, and starting there would read its VMs as gone), shows nothing of mayfly's, and no
  /// former folder is forgotten (its VMs would be recorded as gone and hidden).
  val mayStartWithoutItsFloor = not(places.held) and not(evidenceHere) and noFolderForgotten

  /// The plan's bindings hold: journal heads, epoch and a fresh complete inventory (I31).
  val bound = and {
    daemon.phase == INVENTORIED,
    daemon.invOk,
    j.heads == plan.heads,
    daemon.epoch == plan.ep,
    daemon.inv == plan.inv,
  }

  // ---- init ---------------------------------------------------------------------------------

  pure def recWith(phase: str, instance: int): Record = {
    phase: phase,
    instance: if (phase == CLONING or phase == RESERVED) NONE else instance,
    pending: if (phase == CLONING) CLONE_VM else if (phase == DELETING) DELETE_VM else NO_DIRECTIVE,
    unknown: phase == CLONING or phase == DELETING,
    epoch: 1,
    seen: NONE,
    hold: false,
  }

  /// The host after an earlier run of epoch 1 ended (cleanly or not): two attempt records and
  /// the provider as the world left it, the floor (2 if a newer daemon's journal was rolled back
  /// by a restore), whether every stored kind is known, and the earlier daemon's in-flight frames.
  action initWith(r1: Record, r2: Record, w1: Vm, w2: Vm, stray: Vm, fl: int, verifies: bool,
                  frames: Set[Frame]): bool = initHomes(r1, r2, w1, w2, stray, fl, verifies, frames,
                                                        ONE_HOME)

  /// [`initWith`] with an old home beside the current one.
  action initHomes(r1: Record, r2: Record, w1: Vm, w2: Vm, stray: Vm, fl: int, verifies: bool,
                   frames: Set[Frame], home: OldHome): bool = {
    val journal = {
      epoch: 1, heads: STREAMS.mapBy(_ => 0), recs: Map(1 -> r1, 2 -> r2), safe: false,
      verifies: verifies,
      msgs: Set(),
      abandonRecorded: false,
      rolledBack: false,
    }
    all {
      j' = journal,
      backup' = journal,
      homeFloor' = fl,
      places' = { mark: fl, notedFloor: fl, held: true, basesHere: true,
                  basesElsewhere: w1.old or w2.old or stray.old, known: true, hasId: true,
                  idElsewhere: w1.old or w2.old or stray.old,
                  heldElsewhere: w1.old or w2.old or stray.old },
      oldFloor' = 1,
      world' = Map(BASE -> { exists: true, instance: 1, running: false, shim: false, old: false,
                             twin: false },
                   1 -> w1, 2 -> w2, STRAY -> stray),
      old' = home,
      spared' = Set(),
      left' = Set(),
      net' = frames,
      daemon' = { phase: DOWN, epoch: NONE, safe: false, invOk: false, invImages: true, inv: EMPTY_INV,
               invUnlisted: false, strayDone: false, noted: true },
      dp' = { session: fl, safe: false },
      plan' = { phase: "none", heads: STREAMS.mapBy(_ => 0), ep: 0, inv: EMPTY_INV,
                actions: ATTEMPTS.mapBy(_ => KEEP), intent: Set(), wrote: ATTEMPTS.mapBy(_ => UNWRITTEN),
                done: Set() },
      gh' = { pending: Set(), acked: Set(), jobsOver: Set() },
      g' = {
        // the earlier runs made something, at every epoch up to the floor
        lastKind: "init", progress: 0, made: 1.to(fl), madeEpochMintedAgain: false, markLost: false,
        earlier: Set(), crossedSession: false,
        trustedBelowFloor: false, epochUsedAboveFloor: false, staleExecuted: false,
        effectInSafe: false, destructiveInSafe: false, deleteWithoutProof: false,
        deletedUnrecorded: false, unrecordedTouched: false, baseTargeted: false, quarantinedDeleted: false,
        busyRetiredWhileRunning: false,
        unknownClearedWithoutObservation: false, inconsistentResolution: false,
        absenceFromIncomplete: false, admittedOnIncomplete: false, planUnbound: false,
        outcomeWithoutIntent: false, ackWithoutRecord: false, stopExitUnsettled: false,
        absenceWhileUnlisted: false, actedOutsideListingHome: false, newWorkWithoutEveryHome: false, abandonedMisrecorded: false,
        cloneBeforeComplete: false, admittedWithoutImages: false, reclassified: false, effectBelowFloor: false, cloneUnnoted: false,
        absentButThere: false,
        ownHeads: STREAMS.mapBy(_ => 0),
      },
    }
  }

  pure def vmWith(present: bool, instance: int, running: bool, shim: bool): Vm =
    if (present) { exists: true, instance: instance, running: running, shim: shim and running,
                   old: false, twin: false }
    else NO_VM

  /// `vm` in the old home.
  pure def inOld(vm: Vm): Vm = { ...vm, old: true }

  /// The frame of a record's pending directive, sent by the run of epoch 1.
  pure def oldFrame(a: int, r: Record): Frame =
    { epoch: 1, name: a, kind: r.pending, proof: r.instance }

  action init = {
    nondet p1 = INIT_PHASES.oneOf()
    nondet p2 = INIT_PHASES.oneOf()
    nondet i1 = Set(NONE, 1).oneOf()
    nondet i2 = INSTANCES.oneOf()
    nondet e1 = Set(true, false).oneOf()
    nondet e2 = Set(true, false).oneOf()
    nondet es = Set(true, false).oneOf()
    nondet v1 = INSTANCES.oneOf()
    nondet v2 = INSTANCES.oneOf()
    nondet run1 = Set(true, false).oneOf()
    nondet run2 = Set(true, false).oneOf()
    nondet shim1 = Set(true, false).oneOf()
    nondet shim2 = Set(true, false).oneOf()
    nondet fl = Set(1, 2).oneOf()
    nondet verifies = Set(true, false).oneOf()
    nondet sent = Set(true, false).oneOf()
    nondet o1 = Set(true, false).oneOf()
    nondet o2 = Set(true, false).oneOf()
    val r1 = recWith(p1, if (p1 == QUARANTINED) i1 else 1)
    val r2 = recWith(p2, i2)
    val w1 = vmWith(e1, v1, run1, shim1)
    val w2 = vmWith(e2, v2, run2, shim2)
    val ws = vmWith(es, 2, true, true)
    initWith(r1, r2,
      // a stray is never in the old home: unread it equals an incomplete inventory, abandoned an
      // absent one
      { ...w1, old: o1 and e1 }, { ...w2, old: o2 and e2 }, ws, fl, verifies,
      if (sent) ATTEMPTS.filter(a => Map(1 -> r1, 2 -> r2).get(a).pending != NO_DIRECTIVE)
                  .map(a => oldFrame(a, Map(1 -> r1, 2 -> r2).get(a)))
      else Set())
  }

  // ---- the startup pipeline (plan §10) ------------------------------------------------------

  /// Lock the state directory and open the store; the automatic backup precedes any migration.
  action start = startChecking("decided")

  /// `start` with one part of the missing floor's rule left out: its controls.
  action startChecking(rule: str): bool = all {
    daemon.phase == DOWN,
    homeFloor != NONE or mayStartWithoutItsFloor or rule == "ignored"
      or (rule == "heldIgnored" and not(evidenceHere) and noFolderForgotten)
      or (rule == "elsewhereIgnored" and not(places.held) and not(evidenceHere))
      or (rule == "evidenceIgnored" and not(places.held) and noFolderForgotten),
    j' = j,
    backup' = j,
    homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor,
    world' = world,
    net' = net,
    daemon' = { ...daemon, phase: OPENED, safe: false, invOk: false, invImages: true, inv: EMPTY_INV,
                invUnlisted: false, strayDone: false, noted: true },
    dp' = dp,
    plan' = plan,
    gh' = gh,
    old' = old,
    spared' = spared,
    left' = left,
    g' = ghostAfter({ ...g, progress: 0 }, "pipeline", j, j),
  }

  /// Verify the epoch floor, the stored kinds, the structure and the safe-mode marker. A
  /// journal below the floor was rolled back (I17): safe mode, recorded before anything else.
  action verify = verifyAt(external)

  /// `verify` against `floor`.
  action verifyAt(floor: int): bool = {
    val safe = j.epoch < floor or not(j.verifies) or j.safe
    all {
      daemon.phase == OPENED,
      commit("pipeline", { ...j, safe: safe, rolledBack: j.rolledBack or j.epoch < floor },
        { ...daemon, phase: VERIFIED, safe: safe },
        { ...g, trustedBelowFloor: g.trustedBelowFloor or (not(safe) and j.epoch < floor) }),
    }
  }

  /// `StartRun` and `MintEpoch` above both the journal and the floor.
  action mint = mintAt(external)

  /// `mint` against `floor`.
  action mintAt(floor: int): bool = {
    val e = max2(j.epoch, floor) + 1
    all {
      daemon.phase == VERIFIED,
      commit("pipeline", { ...j, epoch: e, heads: bump(j.heads, HOSTRUN) },
        { ...daemon, phase: MINTED, epoch: e }, g),
    }
  }

  /// The handshake: the data plane raises and fsyncs the floor, the home's file and then the
  /// mark, and enters the session strictly above it, in the mode the control plane sends
  /// (`Welcome{epoch, mode}`). The floor noted in the places history as well: the service's
  /// ordinary entry.
  action welcome = welcomeAs(true, true)

  /// The history could not be written (a full disk, a mode): the session is entered all the
  /// same, as its floor file holds the epoch, and makes no VM until the note succeeds. That is
  /// the service's run. A terminal run or a data plane of its own is refused at its start
  /// instead, which is this action not taken; a note that fails later holds it as here.
  action welcomeUnnoted = welcomeAs(false, false)

  /// A control, and no run of any build: it makes VMs and notes nothing outside the state
  /// folder but its mark. `runNotingNothingLosesItsHomeViolatesTest` shows what the note is
  /// for; the mark's scenarios use it for a journal whose history is behind.
  action welcomeUnrecorded = welcomeAs(true, false)

  /// `mayMake`: nothing holds the session's clones. `recorded`: the history takes its floor.
  action welcomeAs(mayMake: bool, recorded: bool): bool = all {
    daemon.phase == MINTED,
    daemon.epoch > homeFloor,
    j' = j,
    backup' = backup,
    homeFloor' = daemon.epoch,
    places' = { ...places, mark: max2(places.mark, daemon.epoch),
                notedFloor: if (recorded) max2(places.notedFloor, daemon.epoch)
                            else places.notedFloor,
                held: places.held or recorded,
                known: places.known or recorded, hasId: places.hasId or recorded },
    oldFloor' = oldFloor,
    world' = world,
    net' = net,
    daemon' = { ...daemon, phase: WELCOMED, noted: mayMake },
    dp' = { session: daemon.epoch, safe: daemon.safe },
    plan' = plan,
    gh' = gh,
    old' = old,
    spared' = spared,
    left' = left,
    g' = { ...ghostAfter(g, "pipeline", j, j),
           madeEpochMintedAgain: g.madeEpochMintedAgain
             or g.made.exists(e => e >= daemon.epoch),
           // a session above everything made ends the excuse: the loss repeated no number
           markLost: g.markLost
             and (g.madeEpochMintedAgain or g.made.exists(e => e >= daemon.epoch)),
           earlier: net },
  }

  /// The data plane's inventory: `tart list` in every remaining home, each shim's lock and
  /// `exit.json`. An incomplete one (a failed or unparseable listing, a home that cannot be read,
  /// a name in two homes) is a fault and lists nothing; it is never absence. `images`: the image
  /// store was listed too. A complete inventory of the VMs without it is a fault for I11: the run
  /// may classify and clean up on it, and may not complete.
  action inventoryListing(complete: bool, images: bool): bool = {
    val whole = complete and listable(old, world)
    all {
      Set(WELCOMED, INVENTORIED, CLEANING, OPERATING, STOPPING).contains(daemon.phase),
      // during recovery a complete inventory is taken once; again only after an incomplete one,
      // of the VMs or of the images
      daemon.phase != INVENTORIED or not(daemon.invOk) or not(daemon.invImages) or daemon.safe,
      commit(if (not(whole) or not(images)) "fault"
             else if (Set(CLEANING, OPERATING, STOPPING).contains(daemon.phase) or daemon.safe) "env"
             else "pipeline",
        j,
        { ...daemon, phase: if (daemon.phase == WELCOMED
                                or (daemon.phase == CLEANING and daemon.safe and whole))
                              INVENTORIED else daemon.phase,
          invOk: whole,
          invImages: images,
          inv: if (whole) NAMES.mapBy(n => if (seenIn(old, world.get(n))) world.get(n) else NO_VM)
               else EMPTY_INV,
          invUnlisted: homeUnlisted(old) },
        g),
    }
  }

  action inventoryWith(complete: bool): bool = inventoryListing(complete, true)

  /// An operator moves a VM's directory from one home to the other.
  pure def movedOver(vm: Vm): Vm = { ...vm, old: not(vm.old) }

  /// Which homes one pass saw the name in: the current one, listed first, as `before` had it, and
  /// the old one, listed after, as `after` has it; nothing of the old one when the pass could not
  /// read it (`reads`).
  pure def passOver(h: OldHome, before: Vm, after: Vm, reads: bool): { cur: bool, old: bool } =
    { cur: inCurrentHome(before), old: reads and seenIn(h, after) and inOldHome(after) }

  /// One name looked for in every home while an operator may move it: two passes (`twice`), a
  /// move during the first (`first`) and during the second (`second`), and whether each pass
  /// read the old home (`r1`, `r2`; never one that is unlisted as the lookup starts). `read`:
  /// every pass read every home. `whole`: what the lookup may be believed on. `empty`: a control
  /// that takes an unread home for an empty one.
  pure def lookup(h: OldHome, w: int -> Vm, n: int, first: bool, second: bool, r1: bool, r2: bool,
                  twice: bool, empty: bool): { read: bool, whole: bool, shown: bool, vm: Vm } = {
    val w0 = w.get(n)
    // none into or out of a forgotten folder: see `noVmInAForgottenHome`
    val movable = w0.exists and not(w0.twin) and not(h.abandoned) and not(h.forgotten)
    val w1 = if (first and movable) movedOver(w0) else w0
    val w2 = if (twice and second and movable) movedOver(w1) else w1
    val reads1 = r1 and not(homeUnlisted(h))
    val reads2 = r2 and not(homeUnlisted(h))
    val pass1 = passOver(h, w0, w1, reads1)
    val pass2 = if (twice) passOver(h, w1, w2, reads2) else pass1
    val read = reads1 and (reads2 or not(twice))
    { read: read,
      whole: (read or empty) and pass1 == pass2 and not(pass2.cur and pass2.old),
      shown: pass2.cur or pass2.old,
      vm: w2 }
  }

  /// `inventory` while an operator moves VM `n` between the two listings of a pass, and the old
  /// home is read in one pass and not in the other.
  action inventoryRaced(n: int, first: bool, second: bool, r1: bool, r2: bool): bool =
    inventoryPasses(n, first, second, r1, r2, true)

  /// `inventoryRaced` in one pass or two: its control takes one.
  action inventoryPasses(n: int, first: bool, second: bool, r1: bool, r2: bool, twice: bool): bool = {
    val found = lookup(old, world, n, first, second, r1, r2, twice, false)
    val world2 = world.set(n, found.vm)
    val whole = found.whole and listable(old, world) and listable(old, world2)
    val inv2 = NAMES.mapBy(m =>
      if (m == n) { if (found.shown) found.vm else NO_VM }
      else if (seenIn(old, world.get(m))) world.get(m) else NO_VM)
    all {
      Set(INVENTORIED, CLEANING, OPERATING, STOPPING).contains(daemon.phase),
      daemon.phase != INVENTORIED or not(daemon.invOk) or not(daemon.invImages) or daemon.safe,
      n != BASE, world.get(n).exists, not(world.get(n).twin), not(old.abandoned),
      commitWorld(if (not(whole)) "fault" else "env", j,
        { ...daemon, invOk: whole, invImages: true, inv: if (whole) inv2 else EMPTY_INV,
          invUnlisted: false },
        { ...g, absentButThere: g.absentButThere or (whole and inv2.get(n) == NO_VM),
          absenceWhileUnlisted: g.absenceWhileUnlisted
            or (whole and inv2.get(n) == NO_VM and not(found.read)) },
        world2),
    }
  }

  /// A delete's own "no such VM" answer (ADR 0053): the data plane looks for the name in every
  /// home, and only when none shows it, both passes having read every home, is the VM recorded
  /// deleted. A moved VM is where the other listing sees it. Otherwise nothing is recorded, which
  /// is this action not taken.
  action answerAbsent(f: Frame, first: bool, second: bool, r1: bool, r2: bool): bool =
    answerAbsentPasses(f, first, second, r1, r2, true, false)

  /// `answerAbsent` with one rule changed for a control: one pass (`twice`), or an unread home
  /// taken for empty (`empty`).
  action answerAbsentPasses(f: Frame, first: bool, second: bool, r1: bool, r2: bool, twice: bool,
                            empty: bool): bool = {
    val found = lookup(old, world, f.name, first, second, r1, r2, twice, empty)
    val r = j.recs.get(f.name)
    val r2rec = { ...r, phase: DELETED, pending: NO_DIRECTIVE, unknown: false }
    all {
      net.contains(f),
      f.kind == DELETE_VM, ATTEMPTS.contains(f.name), f.epoch == dp.session, not(dp.safe),
      Set(CLEANING, OPERATING, STOPPING).contains(daemon.phase), daemon.epoch == f.epoch,
      not(daemon.phase == CLEANING and abandonPending(old, j)),
      r.pending == DELETE_VM,
      found.whole, not(found.shown),
      j' = { ...j, recs: j.recs.set(f.name, r2rec), heads: bump(j.heads, f.name) },
      world' = world.set(f.name, found.vm),
      net' = net.exclude(Set(f)),
      backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, daemon' = daemon, dp' = dp,
      plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
      g' = ghostAfter(
        { ...g,
          absentButThere: g.absentButThere or listedIn(old, found.vm),
          absenceWhileUnlisted: g.absenceWhileUnlisted or not(found.read),
          abandonedMisrecorded: g.abandonedMisrecorded or abandonPending(old, j),
          crossedSession: g.crossedSession or g.earlier.contains(f) },
        "observation", j, { ...j, recs: j.recs.set(f.name, r2rec) }),
    }
  }

  action inventory = {
    nondet complete = Set(true, false).oneOf()
    // most listings carry the images, so that a walk still completes
    nondet image = Set(1, 2, 3).oneOf()
    inventoryListing(complete, image != 3)
  }

  /// Classify one record by the decision table and record the decision (one append each).
  action classifyWith(a: int, view: str): bool = all {
    daemon.phase == INVENTORIED,
    not(daemon.safe),
    j.recs.get(a).seen != daemon.epoch,
    classifyAt(a, view),
  }

  /// The classification of `classifyWith` without its guards: the controls take it as it is.
  action classifyAt(a: int, view: str): bool = {
    val r = j.recs.get(a)
    val vm = daemon.inv.get(a)
    val pending = abandonPending(old, j)
    val d = abandoning(old, pending, j.rolledBack, classify(daemon.safe, r, vm, daemon.invOk, view), r, vm)
    val r2 = apply(r, d, vm, daemon.epoch)
    val j2 = { ...j, recs: j.recs.set(a, r2), heads: if (r2 == r) j.heads else bump(j.heads, a) }
    all {
      j' = j2,
      daemon' = daemon, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, dp' = dp,
      plan' = plan, gh' = gh,
      old' = old,
      spared' = if (d == ABANDON and world.get(a).exists) spared.union(Set(a)) else spared,
      left' = left,
      g' = ghostAfter(
        {
          ...g,
          progress: if (d == WAIT) g.progress else g.progress + 1,
          inconsistentResolution: g.inconsistentResolution or not(consistent(r, r2, vm)),
          absenceFromIncomplete: g.absenceFromIncomplete or (readsAbsence(d) and not(daemon.invOk)),
          absenceWhileUnlisted: g.absenceWhileUnlisted
            or (readsAbsence(d) and daemon.invUnlisted),
          abandonedMisrecorded: g.abandonedMisrecorded or misread(pending, d, r, vm),
          epochUsedAboveFloor: g.epochUsedAboveFloor or (r2.epoch > homeFloor),
          quarantinedDeleted: g.quarantinedDeleted or notKept(r, d, vm, pending),
          reclassified: g.reclassified or r.seen == daemon.epoch or daemon.phase != INVENTORIED,
          busyRetiredWhileRunning: g.busyRetiredWhileRunning or retiredWhileServing(r, d, vm, view),
        },
        if (d == WAIT) "env" else if (d == ABANDON) "abandonment" else "observation",
        j, j2),
    }
  }

  action classifyRecord = {
    nondet a = ATTEMPTS.oneOf()
    nondet view = GH_VIEWS.oneOf()
    classifyWith(a, view)
  }

  /// No attempt records the `mf-*` name: `classify` decides it like any other name, and
  /// anything but a report or nothing is recorded for I04.
  pure val UNRECORDED_REC = { phase: UNRECORDED, instance: NONE, pending: NO_DIRECTIVE,
                              unknown: false, epoch: NONE, seen: NONE, hold: false }

  action classifyStrayWith(view: str): bool = {
    val d = classify(daemon.safe, UNRECORDED_REC, daemon.inv.get(STRAY), daemon.invOk, view)
    all {
      daemon.phase == INVENTORIED,
      daemon.invOk,
      not(daemon.safe),
      not(daemon.strayDone),
      commit("pipeline", j, { ...daemon, strayDone: true },
        { ...g, unrecordedTouched: g.unrecordedTouched or not(untouched(d)) }),
    }
  }

  action classifyStray = {
    nondet view = GH_VIEWS.oneOf()
    classifyStrayWith(view)
  }

  /// The classification is done and the images could not be listed: the attempts are settled and
  /// only `CompleteRecovery` waits, so the saga deletes what is finished.
  action beginCleanup = all {
    daemon.phase == INVENTORIED,
    not(daemon.safe),
    daemon.invOk,
    not(daemon.invImages),
    daemon.strayDone,
    ATTEMPTS.forall(a => j.recs.get(a).seen == daemon.epoch),
    commit("env", j, { ...daemon, phase: CLEANING }, g),
  }

  /// Safe mode entered while cleaning up (a stored kind this build cannot decode, met by a
  /// save): effects are held at once, and the next complete inventory, with or without the
  /// images, ends the wait in safe mode.
  action safeModeWhileCleaning = all {
    daemon.phase == CLEANING,
    not(daemon.safe),
    j' = { ...j, safe: true },
    daemon' = { ...daemon, safe: true },
    dp' = { ...dp, safe: true },
    backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, plan' = plan, gh' = gh,
    old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "fault", j, j),
  }

  /// `CompleteRecovery`: admission opens, then the GitHub sessions.
  action complete = all {
    Set(INVENTORIED, CLEANING).contains(daemon.phase),
    not(daemon.safe),
    daemon.invOk,
    daemon.invImages,
    daemon.strayDone,
    ATTEMPTS.forall(a => j.recs.get(a).seen == daemon.epoch),
    completeAt,
  }

  /// The completion without its guards: the controls take it as it is.
  action completeAt = all {
    // every record was seen, so an abandonment is recorded, with the recovery that did it
    j' = { ...j, abandonRecorded: old.abandoned }, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor,
    world' = world, net' = net,
    daemon' = { ...daemon, phase: OPERATING },
    dp' = dp, plan' = plan, gh' = gh,
    old' = old,
    // and what the abandoned home holds now, copies of listed VMs included, is left there
    spared' = spared,
    left' = if (abandonPending(old, j))
              left.union(ATTEMPTS.filter(n => inOldHome(world.get(n))).exclude(spared))
            else left,
    g' = ghostAfter({ ...g, admittedOnIncomplete: g.admittedOnIncomplete or not(daemon.invOk),
                      admittedWithoutImages: g.admittedWithoutImages or not(daemon.invImages) },
                    "pipeline", j, j),
  }

  // ---- after recovery: the saga, the data plane and the observer ----------------------------

  /// The directive a record's decision leads to: a clone retried by name, or a delete with the
  /// ownership proof built from the record (abstracting the stop and diagnostics before it).
  pure def nextDirective(r: Record): str =
    if (r.pending != NO_DIRECTIVE or r.hold) NO_DIRECTIVE
    else if (r.phase == CLONING) CLONE_VM
    else if (r.phase == RETIRING or r.phase == DELETING) DELETE_VM
    else NO_DIRECTIVE

  /// Recovery has completed in this run.
  val completed = Set(OPERATING, STOPPING).contains(daemon.phase)

  /// The retried note succeeds. It lifts its own hold only: the cleaning one, safe mode's and
  /// the old home's floor stand.
  action noteFloor = all {
    Set(WELCOMED, INVENTORIED, CLEANING, OPERATING, STOPPING).contains(daemon.phase),
    not(daemon.noted),
    daemon' = { ...daemon, noted: true },
    j' = j, backup' = backup, homeFloor' = homeFloor, oldFloor' = oldFloor,
    places' = { ...places, notedFloor: max2(places.notedFloor, dp.session), held: true,
                known: true, hasId: true }, world' = world, net' = net,
    dp' = dp, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  /// `IssueNext`: `DirectiveIssued`, sent under the current session; its reply is lost. While
  /// the run cleans up, a clone waits for the completion (the adapter holds the start, the
  /// guest's verification and the runner's launch too; this model has none of those), and safe
  /// mode, entered meanwhile, holds everything.
  action issueNextWith(a: int): bool = {
    val d = nextDirective(j.recs.get(a))
    all {
      not(daemon.safe),
      completed or (daemon.phase == CLEANING and d == DELETE_VM),
      daemon.noted or d == DELETE_VM,
      issueAt(a),
    }
  }

  /// The issue without its phase guard: the controls take it as it is.
  action issueAt(a: int): bool = {
    val r = j.recs.get(a)
    val d = nextDirective(r)
    val frame = { epoch: daemon.epoch, name: a, kind: d, proof: r.instance }
    all {
      d != NO_DIRECTIVE,
      j' = { ...j, recs: j.recs.set(a, { ...r, pending: d, unknown: true,
                                         phase: if (d == DELETE_VM) DELETING else r.phase }),
             heads: bump(j.heads, a) },
      backup' = backup,
      homeFloor' = homeFloor, // the base of a clone is recorded in the record of the home in use
      places' = if (d == CLONE_VM) { ...places, basesHere: true } else places, oldFloor' = oldFloor,
      world' = world,
      net' = net.union(Set(frame)),
      daemon' = daemon,
      dp' = dp,
      plan' = plan,
      gh' = gh,
      old' = old,
      spared' = spared,
      left' = left,
      g' = { ...ghostAfter(g, "saga", j, j),
             deleteWithoutProof: g.deleteWithoutProof
               or (d == DELETE_VM and (r.instance == NONE)),
             cloneBeforeComplete: g.cloneBeforeComplete or (d == CLONE_VM and not(completed)),
             cloneUnnoted: g.cloneUnnoted or (d == CLONE_VM and not(daemon.noted)),
             made: if (d == CLONE_VM) g.made.union(Set(daemon.epoch)) else g.made,
             earlier: g.earlier.exclude(Set(frame)),
             effectInSafe: g.effectInSafe or daemon.safe,
             destructiveInSafe: g.destructiveInSafe or daemon.safe,
             epochUsedAboveFloor: g.epochUsedAboveFloor or daemon.epoch > homeFloor,
             quarantinedDeleted: g.quarantinedDeleted or r.phase == QUARANTINED },
    }
  }

  action issueNext = {
    nondet a = ATTEMPTS.oneOf()
    issueNextWith(a)
  }

  /// The data plane takes one frame off the link, possibly leaving a duplicate behind. A frame
  /// of another session is never executed (answered Unknown, ADR 0042); in a safe session a
  /// clone or delete is refused (I29); a delete is refused unless the VM's instance id is the
  /// proof's (ADR 0026) and never names a base. A delete acts on the VM a home that can be read
  /// shows, whether or not the other can be read, and on no name two readable homes show; a clone
  /// goes to the current home, only with every remaining home read and none showing the name. A
  /// delete removes one home's copy: one in an abandoned or unread home stays.
  action dpExecuteWith(f: Frame, keep: bool, fresh: int): bool =
    dpExecuteRouted(f, keep, fresh, true, "decided")

  /// `dpExecuteWith` with the old home's floor checked or not: its control leaves it out.
  action dpExecuteChecking(f: Frame, keep: bool, fresh: int, checked: bool): bool =
    dpExecuteRouted(f, keep, fresh, checked, "decided")

  /// The controls, each with one rule changed: a delete waits for every home, as a clone does
  /// ("waits"); it reaches into a home that cannot be read ("blind"); a clone does not wait for
  /// every home ("eager"); a clone does not look at the old home for the name ("deaf"); a delete
  /// acts on a name two homes show ("twice").
  action dpExecuteUnder(f: Frame, keep: bool, fresh: int, rule: str): bool =
    dpExecuteRouted(f, keep, fresh, true, rule)

  action dpExecuteRouted(f: Frame, keep: bool, fresh: int, checked: bool, rule: str): bool = {
    val vm = world.get(f.name)
    val current = f.epoch == dp.session
    val everyHome = not(homeUnlisted(old)) and not(duplicated(old, vm))
    val runs = current and not(dp.safe)
    // never on a VM found in an abandoned home, listed again or not
    val shown = if (rule == "blind") seenIn(old, vm) else shownNow(old, vm)
    val found = inCurrentHome(vm) or (shown and not(old.abandoned))
    // a home is acted in only once its floor file holds the session's epoch
    val inOld = not(inCurrentHome(vm))
    val floored = not(inOld) or oldFloor == dp.session or not(checked)
    val routed = (rule == "twice" or not(shownTwice(old, vm))) and (rule != "waits" or not(homeUnlisted(old)))
    val deletes = runs and routed and f.kind == DELETE_VM and f.name != BASE and found and floored
      and vm.instance == f.proof
    val clones = runs and (everyHome or rule == "eager") and f.kind == CLONE_VM
      and (rule == "deaf" or not(seenIn(old, vm)))
    // a delete reaches one home: a copy in an abandoned one stays
    val world2 =
      if (deletes)
        world.set(f.name, if (inOldHome(vm) and (old.abandoned or old.forgotten
                                                  or (old.unlisted and inCurrentHome(vm))))
                            { ...vm, old: true, twin: false }
                          else NO_VM)
      else if (clones) world.set(f.name, { exists: true, instance: fresh, running: false,
                                           shim: false, old: false, twin: vm.exists })
      else world
    val recEpoch = if (ATTEMPTS.contains(f.name)) j.recs.get(f.name).epoch else NONE
    all {
      net.contains(f),
      j' = j,
      backup' = backup,
      homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor,
      world' = world2,
      net' = if (keep) net else net.exclude(Set(f)),
      daemon' = daemon,
      dp' = dp,
      plan' = plan,
      gh' = gh,
      old' = old,
      spared' = spared,
      // a copy an operator put into a forgotten folder is left there
      left' = if (deletes and old.forgotten and vm.twin) left.union(Set(f.name)) else left,
      g' = {
        ...ghostAfter(g, if (keep) "fault" else "env", j, j),
        actedOutsideListingHome: g.actedOutsideListingHome
          or (deletes and (shownTwice(old, vm) or not(shownNow(old, vm)))),
        newWorkWithoutEveryHome: g.newWorkWithoutEveryHome
          or (clones and (homeUnlisted(old) or listedIn(old, vm))),
        abandonedMisrecorded: g.abandonedMisrecorded
          or (deletes and old.abandoned and not(inCurrentHome(vm))),
        crossedSession: g.crossedSession or ((deletes or clones) and g.earlier.contains(f)),
        staleExecuted: g.staleExecuted or ((deletes or clones)
          and (f.epoch != dp.session
               or f.epoch < recEpoch)),
        effectInSafe: g.effectInSafe or ((deletes or clones) and dp.safe),
        effectBelowFloor: g.effectBelowFloor
          or (deletes and inOld and oldFloor != dp.session)
          or ((deletes or clones) and not(inOld and deletes) and homeFloor < dp.session),
        deletedUnrecorded: g.deletedUnrecorded or (deletes and not(ATTEMPTS.contains(f.name))),
        baseTargeted: g.baseTargeted or f.name == BASE,
        deleteWithoutProof: g.deleteWithoutProof or (deletes and vm.instance != f.proof),
      },
    }
  }

  action dpExecute = {
    nondet f = net.oneOf()
    nondet keep = Set(true, false).oneOf()
    nondet fresh = INSTANCES.oneOf()
    all { net != Set(), dpExecuteWith(f, keep, fresh) }
  }

  /// Before the first effect in the old home, the data plane raises its floor file (fsync); a
  /// write that fails holds effects in that home only, which is this action not taken.
  action raiseOldFloor = all {
    Set(CLEANING, OPERATING, STOPPING).contains(daemon.phase),
    oldReadable,
    oldFloor < dp.session,
    oldFloor' = dp.session,
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, world' = world, net' = net, daemon' = daemon,
    dp' = dp, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  /// A home whose floor file is above the session's epoch is one a later session acted in: the
  /// link is dropped, and the next run mints above it.
  action homeAheadEndsSession = all {
    Set(WELCOMED, INVENTORIED, CLEANING, OPERATING, STOPPING).contains(daemon.phase),
    oldReadable,
    oldFloor > dp.session,
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net,
    daemon' = { phase: DOWN, epoch: NONE, safe: false, invOk: false, invImages: true,
                inv: EMPTY_INV, invUnlisted: false, strayDone: false, noted: true },
    dp' = dp, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "fault", j, j),
  }

  /// Whether a VM lies in the former folder.
  val holdsOld = NAMES.exists(n => world.get(n).exists and world.get(n).old)

  /// The journal and the places history are restored from one older backup while the old home
  /// cannot be read: nothing left says how far the sessions went, until that home is back. The
  /// older history names the folders, or does not yet.
  action restoreWithHistory = {
    nondet names = Set(true, false).oneOf()
    restoreWithHistoryNaming(names)
  }

  action restoreWithHistoryNaming(names: bool): bool = all {
    // the plan is a stream of the same journal, so it goes back with it: a journal never holds
    // a plan of a session above its own epoch counter, and the next run mints above that, where
    // a plan of an earlier epoch is refused (`should_refuse_the_plan_when_it_is_applied_under_a_new_run_epoch`)
    plan' = { ...plan, phase: "none", intent: Set(), wrote: ATTEMPTS.mapBy(_ => UNWRITTEN),
              done: Set() },
    daemon.phase == DOWN,
    old.unlisted,
    not(old.abandoned),
    1 < places.notedFloor,
    // an older backup than the last start's: the epoch of the first session
    j' = { ...backup, epoch: 1 }, backup' = backup, homeFloor' = if (homeFloor == NONE) NONE else 1,
    places' = { ...places, mark: if (places.mark == NONE) NONE else 1, notedFloor: 1,
                known: places.known and names,
                heldElsewhere: places.heldElsewhere and names }, oldFloor' = oldFloor,
    world' = world,
    // the host came back from a backup: no session and no frame of the lost ones is left
    net' = Set(), daemon' = daemon, dp' = { session: 0, safe: false }, gh' = gh,
    old' = if (names) old
           else unnamedHome(old, places.idElsewhere, holdsOld),
    spared' = spared, left' = left,
    // the accepted limit: nothing says how far the lost sessions went, so what they made is not
    // judged
    g' = { ...ghostAfter(g, "fault", j, backup), made: Set(1) },
  }

  /// The observer applies a complete inventory to an Unknown outcome (I10): the only way out.
  action observeWith(a: int): bool = {
    val r = j.recs.get(a)
    val vm = daemon.inv.get(a)
    val r2 =
      if (r.pending == CLONE_VM)
        if (vm.exists) { ...r, phase: BOOTING, instance: vm.instance, pending: NO_DIRECTIVE,
                         unknown: false }
        else { ...r, pending: NO_DIRECTIVE, unknown: false }
      else if (not(vm.exists)) { ...r, phase: DELETED, pending: NO_DIRECTIVE, unknown: false }
      else if (vm.instance == r.instance) { ...r, pending: NO_DIRECTIVE, unknown: false }
      else { ...r, phase: QUARANTINED, pending: NO_DIRECTIVE, unknown: false }
    all {
      Set(CLEANING, OPERATING, STOPPING).contains(daemon.phase),
      // an abandonment is recorded only by the completion, and until then an absence is its own
      not(daemon.phase == CLEANING and abandonPending(old, j)),
      daemon.invOk,
      r.unknown,
      commit("observation", { ...j, recs: j.recs.set(a, r2), heads: bump(j.heads, a) }, daemon,
        { ...g, inconsistentResolution: g.inconsistentResolution or not(consistent(r, r2, vm)),
          absenceFromIncomplete: g.absenceFromIncomplete or not(daemon.invOk),
          absenceWhileUnlisted: g.absenceWhileUnlisted
            or (not(vm.exists) and daemon.invUnlisted),
          abandonedMisrecorded: g.abandonedMisrecorded
            or (abandonPending(old, j) and not(vm.exists)) }),
    }
  }

  action observe = {
    nondet a = ATTEMPTS.oneOf()
    observeWith(a)
  }

  // ---- GitHub: the listener records before it acks (I12) ------------------------------------

  /// The listener polls, records and acks while the run operates (or holds in safe mode), a
  /// graceful stop included: the Busy wait reads its jobs' starts and ends from these messages
  /// (RT-05b). The capacity advertised then is not modelled here: the stopping pass keeps every
  /// pool's wire mode open and still counts the attempts it retires, so GitHub may assign, and the
  /// listener acquire, jobs meanwhile; the stop starts no VM for them. P24 ends it: a message not
  /// acked is redelivered to the next start.
  val listening = Set(OPERATING, STOPPING).contains(daemon.phase)
    or (daemon.safe and daemon.phase == INVENTORIED)

  action ghDeliver(m: int): bool = all {
    listening,
    not(gh.acked.contains(m)),
    not(gh.pending.contains(m)),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = plan,
    gh' = { ...gh, pending: gh.pending.union(Set(m)) }, old' = old,
    spared' = spared,
    left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  /// The message is recorded durably (the inbox entry); in safe mode nothing is acquired, but
  /// a message is still recorded and may then be acked (ADR 0029).
  action ghRecord(m: int): bool = all {
    listening,
    gh.pending.contains(m),
    not(j.msgs.contains(m)),
    commit("env", { ...j, msgs: j.msgs.union(Set(m)) }, daemon, g),
  }

  action ghAck(m: int): bool = all {
    listening,
    gh.pending.contains(m),
    j.msgs.contains(m),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = plan,
    gh' = { ...gh, pending: gh.pending.exclude(Set(m)), acked: gh.acked.union(Set(m)) }, old' = old,
    spared' = spared,
    left' = left,
    g' = { ...ghostAfter(g, "env", j, j),
           ackWithoutRecord: g.ackWithoutRecord or not(j.msgs.contains(m)) },
  }

  action github = {
    nondet m = MSGS.oneOf()
    any { ghDeliver(m), ghRecord(m), ghAck(m) }
  }

  // ---- safe mode: the recovery plan (I31) ---------------------------------------------------

  /// `mayfly recover --dry-run`: a plan bound to the journal heads (per stream), the inventory
  /// and the epoch.
  action proposePlan = all {
    daemon.safe,
    daemon.phase == INVENTORIED,
    daemon.invOk,
    Set("none", "refused").contains(plan.phase),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = {
      phase: "proposed", heads: j.heads, ep: daemon.epoch, inv: daemon.inv,
      actions: ATTEMPTS.mapBy(a => abandoning(old, abandonPending(old, j), j.rolledBack,
        classify(true, j.recs.get(a), daemon.inv.get(a), true, "unreachable"),
        j.recs.get(a), daemon.inv.get(a))),
      intent: Set(), wrote: ATTEMPTS.mapBy(_ => UNWRITTEN), done: Set(),
    },
    gh' = gh, old' = old, spared' = spared, left' = left,
    g' = { ...ghostAfter(g, "plan", j, j),
           ownHeads: j.heads,
           destructiveInSafe: g.destructiveInSafe
             or ATTEMPTS.exists(a => destructive(classify(true, j.recs.get(a), daemon.inv.get(a),
                                                          true, "unreachable"))) },
  }

  /// `--apply <plan-id>` by an operator.
  action approvePlan = all {
    plan.phase == "proposed",
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = { ...plan, phase: "approved" },
    gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "plan", j, j),
  }

  /// Whether the journal still shows exactly the drawn heads advanced by the plan's own writes.
  val ownBound = j.heads == g.ownHeads

  /// The intent of one action, recorded on the plan's stream before the action, only while
  /// bound.
  action planIntentWith(a: int): bool = all {
    plan.phase == "approved",
    not(plan.intent.contains(a)),
    bound,
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = { ...plan, intent: plan.intent.union(Set(a)) },
    gh' = gh, old' = old, spared' = spared, left' = left,
    g' = { ...ghostAfter(g, "plan", j, j), planUnbound: g.planUnbound or not(ownBound) },
  }

  /// The action itself: an ordinary command on attempt `a`, one unit on its stream that reads
  /// every bound head at its bound revision (ADR 0041), so it is refused (disabled here) if any
  /// stream moved since the plan last recorded them. The plan remembers its own write: the
  /// stream's revision before it.
  action planActWith(a: int): bool = {
    val r = j.recs.get(a)
    val d = plan.actions.get(a)
    val r2 = apply(r, d, plan.inv.get(a), daemon.epoch)
    val j2 = { ...j, recs: j.recs.set(a, r2), heads: bump(j.heads, a) }
    all {
      plan.phase == "approved",
      plan.intent.contains(a),
      plan.wrote.get(a) == UNWRITTEN,
      j.heads == plan.heads,
      daemon.epoch == plan.ep,
      j' = j2, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
      plan' = { ...plan, wrote: plan.wrote.set(a, j.heads.get(a)) },
      gh' = gh,
      old' = old,
      spared' = if (d == ABANDON and world.get(a).exists) spared.union(Set(a)) else spared,
      left' = left,
      g' = { ...ghostAfter(g, if (d == ABANDON) "abandonment" else "observation", j, j2),
             ownHeads: bump(g.ownHeads, a),
             planUnbound: g.planUnbound or not(ownBound),
             outcomeWithoutIntent: g.outcomeWithoutIntent or not(plan.intent.contains(a)),
             inconsistentResolution: g.inconsistentResolution
               or not(consistent(r, r2, plan.inv.get(a))),
             destructiveInSafe: g.destructiveInSafe or destructive(d),
             quarantinedDeleted: g.quarantinedDeleted
               or notKept(r, d, plan.inv.get(a), abandonPending(old, j)),
             abandonedMisrecorded: g.abandonedMisrecorded
               or misread(abandonPending(old, j), d, r, plan.inv.get(a)) },
    }
  }

  /// The outcome, recorded on the plan's stream after its own write: the plan advances only
  /// that stream's bound head, from the revision before the write to the one after, so any other
  /// writer's append leaves the plan unbound and `refusePlan` follows (I31, F45; KER-10F). The
  /// refused branch (a write that started past the bound head) cannot be reached in the model,
  /// whose `planActWith` reads every bound head; it mirrors the aggregate's defence in depth.
  action planOutcomeWith(a: int): bool = {
    val before = plan.wrote.get(a)
    all {
      plan.phase == "approved",
      before != UNWRITTEN,
      not(plan.done.contains(a)),
      j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
      plan' = { ...plan, done: plan.done.union(Set(a)),
                heads: if (plan.heads.get(a) == before) plan.heads.set(a, before + 1) else plan.heads,
                phase: if (plan.heads.get(a) == before) plan.phase else "refused" },
      gh' = gh, old' = old, spared' = spared, left' = left,
      g' = { ...ghostAfter(g, "plan", j, j),
             outcomeWithoutIntent: g.outcomeWithoutIntent or not(plan.intent.contains(a)) },
    }
  }

  /// The outcome as KER-10 recorded it, absorbing whatever heads the caller reported: a foreign
  /// write between an intent and the outcome is taken into the binding. In no step relation:
  /// the negative control of `foreignWriteAbsorbedViolatesTest`.
  action planOutcomeAbsorbingWith(a: int): bool = all {
    plan.phase == "approved",
    plan.wrote.get(a) != UNWRITTEN,
    not(plan.done.contains(a)),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = { ...plan, done: plan.done.union(Set(a)), heads: j.heads },
    gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "plan", j, j),
  }

  /// The world, the journal or the epoch moved since the plan was drawn: refused.
  action refusePlan = all {
    plan.phase == "approved",
    not(bound),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = { ...plan, phase: "refused" },
    gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "plan", j, j),
  }

  /// `RecoveryPlanCompleted`, `SafeModeLeft`: the daemon starts again and re-verifies.
  action completePlan = all {
    plan.phase == "approved",
    plan.done == ATTEMPTS,
    bound,
    j.verifies,
    j' = { ...j, safe: false, rolledBack: false },
    backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net,
    daemon' = { ...daemon, phase: DOWN },
    dp' = dp,
    plan' = { ...plan, phase: "completed" },
    gh' = gh, old' = old, spared' = spared, left' = left,
    g' = { ...ghostAfter(g, "plan", j, j), planUnbound: g.planUnbound or not(ownBound) },
  }

  /// Another writer appends to attempt `a`'s stream while the host is in safe mode (the inbox
  /// recording an observation, a delayed reactor): the record is unchanged, its head moves.
  action foreignWriteWith(a: int): bool = all {
    daemon.safe,
    daemon.phase == INVENTORIED,
    j' = { ...j, heads: bump(j.heads, a) },
    backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  action planStep = {
    nondet a = ATTEMPTS.oneOf()
    any { proposePlan, approvePlan, planIntentWith(a), planActWith(a), planOutcomeWith(a),
          refusePlan, completePlan, foreignWriteWith(a) }
  }

  // ---- terminal mode: the graceful stop (RT-05a) -------------------------------------------

  /// The phases the graceful stop retires at once: a VM, or a reservation, that serves no job and
  /// holds no registration, a granted one (still Prepared) included. A Listening runner is asked
  /// of GitHub first (`stopDeregisterWith`, RT-05b); a Busy one is never retired under its job
  /// (F13); an Activating one is launched and then asked as a listening one (the launch is not
  /// modelled here: such a record waits, as for a busy one); a record in cleanup already
  /// (Finished, Retiring, Deleting) goes on.
  pure val STOP_RETIRES = Set(RESERVED, BOOTING, VERIFYING, PREPARED)

  /// A record the graceful stop has nothing left to wait for: its VM's deletion or loss was
  /// observed, or it is quarantined, which only an operator resolves (ADR 0025). The Rust stop
  /// reads the same from the host's leases: one is released only on that evidence, and a
  /// quarantined lease is kept.
  pure def settled(r: Record): bool = Set(DELETED, LOST, QUARANTINED).contains(r.phase)

  /// The retirement the stop records: as `lifecycle.qnt`'s `retire`, a reservation with no VM
  /// is done at once, a VM is retired (its stop and delete follow, with its proof).
  pure def stopRetired(r: Record, e: int): Record =
    if (r.instance == NONE) { ...r, phase: DELETED, seen: e }
    else { ...r, phase: RETIRING, epoch: e, seen: e }

  /// The first Ctrl-C in terminal mode, enabled only once recovery completed in a trusted
  /// journal (`operating`). In safe mode nothing destructive may run (I29), so Ctrl-C is P24
  /// there: `crash`. Before recovery completes the stop is deferred until it does (the Rust stop
  /// waits for the run's recovery), so the model enables it from `operating` only.
  action ctrlC = all {
    daemon.phase == OPERATING,
    not(daemon.safe),
    commit("env", j, { ...daemon, phase: STOPPING }, g),
  }

  /// The stop retires one idle record (the reconciler's drain retirement under the stopping
  /// run): never one with a directive pending or an Unknown outcome, never one held.
  action stopRetireWith(a: int): bool = {
    val r = j.recs.get(a)
    all {
      daemon.phase == STOPPING,
      STOP_RETIRES.contains(r.phase),
      r.pending == NO_DIRECTIVE,
      not(r.unknown),
      not(r.hold),
      commit("saga", { ...j, recs: j.recs.set(a, stopRetired(r, daemon.epoch)),
                       heads: bump(j.heads, a) }, daemon,
        { ...g, busyRetiredWhileRunning: g.busyRetiredWhileRunning
                  or retiredWhileServing(r, RETIRE, world.get(a), "unreachable") }),
    }
  }

  action stopRetire = {
    nondet a = ATTEMPTS.oneOf()
    stopRetireWith(a)
  }

  /// GitHub's answers to a runner's removal that let its VM go: removed (it was online or
  /// offline) or already gone.
  pure val REMOVED_VIEWS = Set("online", "offline", "absent")

  /// The stop asks GitHub to remove a listening runner before its VM stops (P11, RT-05b), the
  /// request and its answer as one step: removed or gone, it is retired; busy, it takes a job, so
  /// the retirement is withdrawn and the record stays Listening with its VM, its job's start read
  /// or not; unreachable, it stays as well, the request pending. How often a busy runner is asked
  /// is `registration.qnt`'s (`busyAskedOnceAWait`).
  action stopDeregisterWith(a: int, view: str): bool = {
    val r = j.recs.get(a)
    val r2 = if (REMOVED_VIEWS.contains(view)) stopRetired(r, daemon.epoch) else r
    all {
      daemon.phase == STOPPING,
      r.phase == LISTENING,
      r.pending == NO_DIRECTIVE,
      not(r.unknown),
      not(r.hold),
      commit("saga", { ...j, recs: j.recs.set(a, r2), heads: bump(j.heads, a) }, daemon,
        { ...g, busyRetiredWhileRunning: g.busyRetiredWhileRunning
                  or (r2.phase == RETIRING and retiredWhileServing(r, RETIRE, world.get(a), view)) }),
    }
  }

  action stopDeregister = {
    nondet a = ATTEMPTS.oneOf()
    nondet view = Set("online", "offline", "absent", "busy", "unreachable").oneOf()
    stopDeregisterWith(a, view)
  }

  /// The job a listening runner took is read from GitHub while the run stops: the listener and the
  /// job facts go on until the run ends.
  action stopJobStartedWith(a: int): bool = {
    val r = j.recs.get(a)
    all {
      daemon.phase == STOPPING,
      r.phase == LISTENING,
      r.pending == NO_DIRECTIVE,
      not(r.unknown),
      commit("env", { ...j, recs: j.recs.set(a, { ...r, phase: BUSY }), heads: bump(j.heads, a) },
             daemon, g),
    }
  }

  /// The job of attempt `a` ends, whatever the daemon does meanwhile: a runner listening (its
  /// job's start not read yet) or busy.
  action jobEndsWith(a: int): bool = all {
    Set(LISTENING, BUSY).contains(j.recs.get(a).phase),
    not(gh.jobsOver.contains(a)),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = plan,
    gh' = { ...gh, jobsOver: gh.jobsOver.union(Set(a)) }, old' = old,
    spared' = spared,
    left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  /// A Busy record is retired by its job's end: only with that end read, else a running VM lost
  /// its runner under a job (F13).
  def retiredUnderItsJob(a: int): bool =
    retiredWhileServing(j.recs.get(a), RETIRE, world.get(a), "unreachable")
      and not(gh.jobsOver.contains(a))

  /// The job is over (`jobEndsWith`; a Finished record says so itself): the attempt is retired
  /// `job_done` and its cleanup follows, so the Busy wait ends with it. Without that guard
  /// `busyNeverRetiredWhileRunning` fails (`stopEndingAnUnfinishedJobViolatesTest`).
  action stopJobOverWith(a: int): bool = {
    val r = j.recs.get(a)
    all {
      daemon.phase == STOPPING,
      Set(BUSY, FINISHED).contains(r.phase),
      r.phase == FINISHED or gh.jobsOver.contains(a),
      r.pending == NO_DIRECTIVE,
      not(r.unknown),
      commit("env", { ...j, recs: j.recs.set(a, stopRetired(r, daemon.epoch)),
                      heads: bump(j.heads, a) }, daemon,
        { ...g, busyRetiredWhileRunning: g.busyRetiredWhileRunning or retiredUnderItsJob(a) }),
    }
  }

  action stopJob = {
    nondet a = ATTEMPTS.oneOf()
    any { jobEndsWith(a), stopJobStartedWith(a), stopJobOverWith(a) }
  }

  /// The stop ends once every record is settled: the run ends clean (`BeginShutdown`,
  /// `EndRun`), the state-dir lock is released, and the process exits.
  action gracefulExit = all {
    daemon.phase == STOPPING,
    ATTEMPTS.forall(a => settled(j.recs.get(a))),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net,
    daemon' = { phase: DOWN, epoch: NONE, safe: false, invOk: false, invImages: true, inv: EMPTY_INV,
                invUnlisted: false, strayDone: false, noted: true },
    dp' = dp, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = { ...ghostAfter(g, "env", j, j),
           stopExitUnsettled: g.stopExitUnsettled
             or ATTEMPTS.exists(a => not(settled(j.recs.get(a)))) },
  }

  /// Negative control (in no step relation): a stop that retires whatever is not terminal, a
  /// Busy runner included. `stopRetiringBusyViolatesTest` shows `busyNeverRetiredWhileRunning`
  /// catches it.
  action stopRetireAnyWith(a: int): bool = {
    val r = j.recs.get(a)
    all {
      daemon.phase == STOPPING,
      not(terminal(r.phase)),
      r.phase != QUARANTINED,
      r.pending == NO_DIRECTIVE,
      commit("saga", { ...j, recs: j.recs.set(a, stopRetired(r, daemon.epoch)),
                       heads: bump(j.heads, a) }, daemon,
        { ...g, busyRetiredWhileRunning: g.busyRetiredWhileRunning
                  or retiredWhileServing(r, RETIRE, world.get(a), "unreachable") }),
    }
  }

  /// Negative control (in no step relation): a stop that retires a listening runner whatever
  /// GitHub answers. `stopIgnoringTheBusyAnswerViolatesTest` shows `busyNeverRetiredWhileRunning`
  /// catches it.
  action stopRetireListeningWith(a: int, view: str): bool = {
    val r = j.recs.get(a)
    all {
      daemon.phase == STOPPING,
      r.phase == LISTENING,
      commit("saga", { ...j, recs: j.recs.set(a, stopRetired(r, daemon.epoch)),
                       heads: bump(j.heads, a) }, daemon,
        { ...g, busyRetiredWhileRunning: g.busyRetiredWhileRunning
                  or retiredWhileServing(r, RETIRE, world.get(a), view) }),
    }
  }

  /// Negative control (in no step relation): a stop that takes a Busy record's job for over
  /// without its end. `stopEndingAnUnfinishedJobViolatesTest` shows `busyNeverRetiredWhileRunning`
  /// catches it.
  action stopJobPresumedOverWith(a: int): bool = {
    val r = j.recs.get(a)
    all {
      daemon.phase == STOPPING,
      r.phase == BUSY,
      commit("env", { ...j, recs: j.recs.set(a, stopRetired(r, daemon.epoch)),
                      heads: bump(j.heads, a) }, daemon,
        { ...g, busyRetiredWhileRunning: g.busyRetiredWhileRunning or retiredUnderItsJob(a) }),
    }
  }

  /// Negative control (in no step relation): an exit once every retirement is requested, before
  /// the deletes are observed. `exitBeforeDeletesObservedViolatesTest` shows
  /// `gracefulStopSettles` catches it.
  action gracefulExitEarly = all {
    daemon.phase == STOPPING,
    ATTEMPTS.forall(a => settled(j.recs.get(a))
                      or Set(RETIRING, DELETING).contains(j.recs.get(a).phase)),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net,
    daemon' = { phase: DOWN, epoch: NONE, safe: false, invOk: false, invImages: true, inv: EMPTY_INV,
                invUnlisted: false, strayDone: false, noted: true },
    dp' = dp, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = { ...ghostAfter(g, "env", j, j),
           stopExitUnsettled: g.stopExitUnsettled
             or ATTEMPTS.exists(a => not(settled(j.recs.get(a)))) },
  }

  action terminalStop = any { ctrlC, stopRetire, stopDeregister, stopJob, gracefulExit }

  // ---- faults -------------------------------------------------------------------------------

  /// The daemon dies at whatever await it was in (SIGKILL, power loss, upgrade), or stops by
  /// P24 (SIGTERM, terminal mode's third Ctrl-C, its busy wait run out): the volatile run is lost
  /// either way, VMs are left as they are and the journal is kept for the next start.
  action crash = all {
    daemon.phase != DOWN,
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net,
    daemon' = { phase: DOWN, epoch: NONE, safe: false, invOk: false, invImages: true, inv: EMPTY_INV,
             invUnlisted: false, strayDone: false, noted: true },
    dp' = dp, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "fault", j, j),
  }

  /// The run ends between the data plane's two writes, or the mark's fails: the home's file holds
  /// the epoch, the mark does not, and the session is never entered.
  action crashAfterTheHomesFile = all {
    daemon.phase == MINTED,
    daemon.epoch > homeFloor,
    homeFloor' = daemon.epoch,
    j' = j, backup' = backup, places' = places, oldFloor' = oldFloor, world' = world, net' = net,
    daemon' = { phase: DOWN, epoch: NONE, safe: false, invOk: false, invImages: true, inv: EMPTY_INV,
             invUnlisted: false, strayDone: false, noted: true },
    dp' = dp, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "fault", j, j),
  }

  /// `mayfly restore <backup>` while the daemon is down: a deeper rollback (ADR 0043).
  action restore = all {
    // the plan is a stream of the same journal, so it goes back with it: a journal never holds
    // a plan of a session above its own epoch counter, and the next run mints above that, where
    // a plan of an earlier epoch is refused (`should_refuse_the_plan_when_it_is_applied_under_a_new_run_epoch`)
    plan' = { ...plan, phase: "none", intent: Set(), wrote: ATTEMPTS.mapBy(_ => UNWRITTEN),
              done: Set() },
    daemon.phase == DOWN,
    j' = backup, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon,
    dp' = dp, gh' = gh, old' = old, spared' = spared, left' = left,
    g' = ghostAfter(g, "fault", j, backup),
  }

  /// The provider changes behind the journal's back: a VM vanishes, is replaced by another of
  /// the same name, stops (its shim writes `exit.json`), or loses its shim.
  action worldChangeWith(n: int, change: str, other: int): bool = {
    val vm = world.get(n)
    val vm2 =
      if (change == "vanish") NO_VM
      else if (change == "replace") { ...vm, instance: other }
      else if (change == "stop") { ...vm, running: false, shim: false }
      else { ...vm, shim: false }
    all {
      n != BASE,
      vm.exists,
      j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world.set(n, vm2), net' = net,
      daemon' = daemon, dp' = dp, plan' = plan, gh' = gh, old' = old,
      // the environment removed that VM: nothing of it is left to spare
      spared' = if (Set("vanish", "replace").contains(change)) spared.exclude(Set(n)) else spared,
      left' = if (Set("vanish", "replace").contains(change)) left.exclude(Set(n)) else left,
      g' = ghostAfter(g, "fault", j, j),
    }
  }

  action worldChange = {
    nondet n = Set(1, 2, STRAY).oneOf()
    nondet change = Set("vanish", "replace", "stop", "shimDies").oneOf()
    nondet other = INSTANCES.oneOf()
    worldChangeWith(n, change, other)
  }

  /// The old home cannot be read (an unmounted disk, a removed folder), or can again.
  action homeUnlistedWith(unlisted: bool): bool = all {
    old.unlisted != unlisted,
    not(old.pathLost),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon,
    dp' = dp, plan' = plan, gh' = gh,
    old' = { ...old, unlisted: unlisted },
    spared' = spared,
    left' = left,
    g' = ghostAfter(g, "fault", j, j),
  }

  /// An operator copies a VM's directory into the other home, or removes such a copy.
  action copyWith(n: int): bool = all {
    n != BASE,
    world.get(n).exists,
    // removing the copy of a VM of the current home removes the old home's, the one spared
    spared' = if (world.get(n).twin and not(world.get(n).old)) spared.exclude(Set(n)) else spared,
    left' = if (world.get(n).twin and not(world.get(n).old)) left.exclude(Set(n)) else left,
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor,
    world' = world.set(n, { ...world.get(n), twin: not(world.get(n).twin) }),
    net' = net, daemon' = daemon, dp' = dp, plan' = plan, gh' = gh, old' = old,
    g' = ghostAfter(g, "fault", j, j),
  }

  /// The abandoned folder is listed again: `tart_home` set back to it, or its directory put
  /// where a listed home is. Its id is still recorded as abandoned.
  action setBack = all {
    old.abandoned,
    not(old.back),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon,
    dp' = dp, plan' = plan, gh' = gh,
    old' = { ...old, back: true },
    spared' = spared, left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  /// A VM moved by hand out of the abandoned home into the current one: nothing tells it apart
  /// there, so a copy of a managed VM is left no longer.
  action moveWith(n: int): bool = all {
    old.abandoned,
    not(old.back),
    inOldHome(world.get(n)) and not(inCurrentHome(world.get(n))),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor,
    world' = world.set(n, { ...world.get(n), old: false }),
    net' = net, daemon' = daemon, dp' = dp, plan' = plan, gh' = gh, old' = old,
    spared' = spared, left' = left.exclude(Set(n)),
    g' = ghostAfter(g, "fault", j, j),
  }

  /// `mayfly service install --replace --leave-vms`: the daemon is stopped and the old home is
  /// given up for good.
  action abandonHome = all {
    daemon.phase == DOWN,
    not(old.abandoned),
    j' = j, backup' = backup, homeFloor' = homeFloor, places' = places, oldFloor' = oldFloor, world' = world, net' = net, daemon' = daemon,
    dp' = dp, plan' = plan, gh' = gh,
    old' = { ...old, abandoned: true },
    spared' = spared,
    left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  /// `[provider] tart_home` is edited while the daemon is down: the current home becomes the
  /// old one with its VMs, its floor and its bases, and the new one is empty. One old home is
  /// all this model has, so only from a host without one.
  action editHome = editHomeKeeping(Set())

  /// `editHome` leaving `frames` on the link.
  action editHomeKeeping(frames: Set[Frame]): bool = all {
    daemon.phase == DOWN,
    { ...old, forgotten: false } == ONE_HOME,
    NAMES.forall(n => not(inOldHome(world.get(n)))),
    j' = j, backup' = backup, net' = frames, daemon' = daemon, plan' = plan, gh' = gh,
    // the folder left stays listed only if a run noted it
    old' = leftHome(old, places.known, places.hasId),
    world' = NAMES.mapBy(n => if (world.get(n).exists) inOld(world.get(n)) else world.get(n)),
    homeFloor' = NONE,
    oldFloor' = homeFloor,
    places' = { ...places, held: false, basesHere: false,
                basesElsewhere: places.basesElsewhere or places.basesHere, known: false,
                hasId: false, idElsewhere: places.hasId, heldElsewhere: places.held },
    // the host's data plane restarts: no session and no frame is left
    dp' = { session: 0, safe: false },
    spared' = spared, left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  /// `tart_home` is set back after an edit: the two homes change places. The folder left is
  /// listed only if a run noted it there; one that noted nothing left its base record unnamed,
  /// which the folder come back to takes for its own.
  action editBack = all {
    daemon.phase == DOWN,
    not(old.abandoned),
    // a current home that cannot be listed is not modelled; one known by its id alone is found
    // by this step
    not(old.unlisted) or old.pathLost,
    // going back to a folder that lost its floor file is not modelled
    oldFloor != NONE,
    NAMES.forall(n => not(world.get(n).twin)),
    j' = j, backup' = backup, plan' = plan, gh' = gh, daemon' = daemon,
    old' = leftHome(old, places.known, places.hasId),
    world' = NAMES.mapBy(n => if (world.get(n).exists) movedOver(world.get(n))
                              else world.get(n)),
    homeFloor' = oldFloor,
    oldFloor' = homeFloor,
    places' = { ...places, known: not(old.forgotten) and not(old.pathLost),
                hasId: places.idElsewhere, idElsewhere: places.hasId,
                held: places.heldElsewhere, heldElsewhere: places.held,
                // a record with no id is taken for the folder come back to
                basesHere: places.basesElsewhere or (not(places.hasId) and places.basesHere),
                basesElsewhere: places.hasId and places.basesHere },
    net' = Set(), dp' = { session: 0, safe: false },
    spared' = spared, left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  /// The current home's floor file is lost while the daemon is down; the history remembers that
  /// the folder held one.
  action loseFloorFile = loseFloorFileKeeping(Set())

  /// `loseFloorFile` leaving `frames` on the link.
  action loseFloorFileKeeping(frames: Set[Frame]): bool = all {
    daemon.phase == DOWN,
    homeFloor != NONE,
    homeFloor' = NONE,
    // a folder the history never took a floor of has nothing but the file: not modelled
    places.held,
    j' = j, backup' = backup, places' = places, oldFloor' = oldFloor, world' = world, net' = frames,
    daemon' = daemon, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    dp' = { session: 0, safe: false },
    g' = ghostAfter(g, "fault", j, j),
  }

  /// The state folder holds no mark, as one of a build that kept none, or with the file
  /// deleted.
  action loseMark = loseMarkKeeping(Set())

  /// `loseMark` leaving `frames` on the link.
  action loseMarkKeeping(frames: Set[Frame]): bool = all {
    daemon.phase == DOWN,
    places.mark != NONE,
    places' = { ...places, mark: NONE },
    j' = j, backup' = backup, homeFloor' = homeFloor, oldFloor' = oldFloor, world' = world,
    daemon' = daemon, plan' = plan, gh' = gh, old' = old, spared' = spared, left' = left,
    net' = frames, dp' = { session: 0, safe: false },
    g' = { ...ghostAfter(g, "fault", j, j), markLost: true },
  }

  /// The places history is lost while the daemon is down. It names no folder from then on:
  /// what still does is the id in a base record.
  action loseHistory = loseHistoryNaming(places.idElsewhere)

  /// `loseHistory` with what names the former folder given: its control takes a base in the
  /// record for that, where the id alone does.
  action loseHistoryNaming(named: bool): bool = all {
    daemon.phase == DOWN,
    places.notedFloor != NONE,
    places' = { ...places, notedFloor: NONE, held: false, heldElsewhere: false, known: false },
    j' = j, backup' = backup, homeFloor' = homeFloor, oldFloor' = oldFloor, world' = world,
    net' = net, daemon' = daemon, plan' = plan, gh' = gh, spared' = spared,
    old' = unnamedHome(old, named, holdsOld),
    left' = left, dp' = dp,
    g' = ghostAfter(g, "fault", j, j),
  }

  /// The current home's base removed, as an eviction or `image rm` does: its record lists none,
  /// and stays, naming the folder by its id. The VMs cloned from it may still be there.
  action dropBases = all {
    daemon.phase == DOWN,
    places.basesHere,
    places' = { ...places, basesHere: false },
    j' = j, backup' = backup, homeFloor' = homeFloor, oldFloor' = oldFloor, world' = world,
    net' = net, daemon' = daemon, dp' = dp, plan' = plan, gh' = gh, old' = old,
    spared' = spared, left' = left,
    g' = ghostAfter(g, "env", j, j),
  }

  action homeChange = {
    nondet n = ATTEMPTS.oneOf()
    nondet first = Set(true, false).oneOf()
    nondet second = Set(true, false).oneOf()
    nondet r1 = Set(true, false).oneOf()
    nondet r2 = Set(true, false).oneOf()
    any { homeUnlistedWith(not(old.unlisted)), copyWith(n), setBack, moveWith(n), abandonHome,
          editHome, editBack, dropBases, loseFloorFile, loseMark, loseHistory,
          inventoryRaced(n, first, second, r1, r2) }
  }

  action absentAnswer = {
    nondet f = net.oneOf()
    nondet first = Set(true, false).oneOf()
    nondet second = Set(true, false).oneOf()
    nondet r1 = Set(true, false).oneOf()
    nondet r2 = Set(true, false).oneOf()
    all { net != Set(), answerAbsent(f, first, second, r1, r2) }
  }

  // ---- the relations ------------------------------------------------------------------------

  action pipeline = any {
    start, verify, mint, welcome, welcomeUnnoted, crashAfterTheHomesFile,
    inventory, classifyRecord, classifyStray, beginCleanup, complete,
  }

  action step = any {
    pipeline,
    terminalStop,
    issueNext,
    dpExecute,
    absentAnswer,
    observe,
    github,
    planStep,
    safeModeWhileCleaning,
    raiseOldFloor,
    noteFloor,
    homeAheadEndsSession,
    restoreWithHistory,
    crash,
    restore,
    worldChange,
    homeChange,
  }

  /// Restarts under stress: the startup sequence with crashes at every await, restores,
  /// incomplete inventories, stale frames, a changing provider and terminal mode's graceful
  /// stop cut short by P24, but no GitHub traffic and no plan, so a bounded check spends its
  /// depth on the pipeline itself.
  action restartStep = any {
    pipeline,
    terminalStop,
    issueNext,
    dpExecute,
    absentAnswer,
    observe,
    safeModeWhileCleaning,
    raiseOldFloor,
    noteFloor,
    homeAheadEndsSession,
    restoreWithHistory,
    crash,
    restore,
    worldChange,
    homeChange,
  }

  /// Repair: safe mode and the recovery plan, under crashes, restores, a moving provider and
  /// GitHub traffic, without the saga and the data plane, which safe mode holds anyway. A
  /// uniform walk of `step` almost never strings proposal, approval, two intents, two outcomes
  /// and completion together without a fault in between; this relation does.
  action repairStep = any {
    pipeline,
    planStep,
    github,
    safeModeWhileCleaning,
    raiseOldFloor,
    noteFloor,
    homeAheadEndsSession,
    restoreWithHistory,
    crash,
    restore,
    worldChange,
    homeChange,
  }

  // ---- invariants ---------------------------------------------------------------------------

  /// I04: an unrecognised VM is never deleted: its decision is a report or nothing, and no
  /// frame names it.
  val i04UnrecognisedNeverDeleted = not(g.deletedUnrecorded) and not(g.unrecordedTouched)
    and net.forall(f => ATTEMPTS.contains(f.name))

  /// I05: a base image is never the target of a directive and is never deleted.
  val i05BaseNeverDeletable = not(g.baseTargeted) and world.get(BASE).exists

  /// I09: no frame executes outside its own session, nor below the epoch the attempt it
  /// targets accepted.
  val i09NoStaleEpochExecutes = not(g.staleExecuted)

  /// I10: an Unknown outcome leaves only on an observation (a restore replaces the journal,
  /// and is a fault, not a resolution), with one exception: an abandonment records it lost, "no
  /// longer managed", which says nothing about the VM.
  val i10UnknownLeavesOnlyOnObservation = not(g.unknownClearedWithoutObservation)

  /// Some step of the startup sequence can still be taken.
  val pipelineEnabled =
    if (daemon.phase == MINTED) daemon.epoch > homeFloor
    else if (daemon.phase == INVENTORIED)
      not(daemon.invOk) or not(daemon.strayDone)
        or ATTEMPTS.exists(a => j.recs.get(a).seen != daemon.epoch)
        or ATTEMPTS.forall(a => j.recs.get(a).seen == daemon.epoch)
    // another listing is always possible
    else Set(OPENED, VERIFIED, WELCOMED, CLEANING).contains(daemon.phase)

  /// I11 (bounded): a fault-free start completes within the pipeline's length, every record
  /// classified, and a start the journal trusts never stalls before admission opens. A graceful
  /// stop is entered only from a completed recovery, so it counts as completed.
  val i11RecoveryCompletes = and {
    (g.progress >= PIPELINE and not(daemon.safe) and daemon.phase != DOWN) implies and {
      Set(OPERATING, STOPPING).contains(daemon.phase),
      ATTEMPTS.forall(a => j.recs.get(a).seen == daemon.epoch),
    },
    (not(daemon.safe) and not(Set(DOWN, OPERATING, STOPPING).contains(daemon.phase)))
      implies pipelineEnabled,
  }

  /// I12: a GitHub message is acked only after its durable record.
  val i12RecordBeforeAck = not(g.ackWithoutRecord)

  /// I17: a session is entered above every epoch that made something, the floor is raised, in
  /// the home's file and in the mark, before an epoch is used, and a journal below the floor is
  /// never trusted (safe mode). `made` holds the epochs a clone was issued under; an image build
  /// leaves a VM too, recorded in the base registry, and is not modelled.
  val i17EpochsIncrease = and {
    g.markLost or not(g.madeEpochMintedAgain),
    not(g.epochUsedAboveFloor),
    not(g.trustedBelowFloor),
    dp.session <= homeFloor,
    dp.session <= places.mark,
  }

  /// Nothing a session sent is carried out or answered in a later one, whatever number that one
  /// has: the link's frames end with either process, and a data plane that lives on refuses a
  /// welcome at its floor, which `formal/link.qnt` checks and this model does not
  /// (`should_enter_nothing_when_the_welcome_is_at_or_below_the_floor`). A `tart` child that
  /// outlives a killed daemon is outside this.
  val noFrameCrossesSessions = not(g.crossedSession)

  /// I25: an incomplete inventory is never read as absence, and admission never opens on one.
  val i25IncompleteNeverAbsence = not(g.absenceFromIncomplete) and not(g.admittedOnIncomplete)

  /// I29: in a safe session no clone or delete executes.
  val i29SafeModeNoEffects = not(g.effectInSafe)

  /// I31: a plan acts only against the heads, inventory and epoch it was drawn from, and each
  /// action's intent precedes its outcome.
  val i31PlanBound = not(g.planUnbound) and not(g.outcomeWithoutIntent)

  /// safeModeNoDestructiveAction: in safe mode no directive is issued and no decision or plan
  /// action retires, retries or deletes.
  val safeModeNoDestructiveAction = not(g.destructiveInSafe)

  /// deleteNeedsProof: a delete carries the record's instance id and executes only on a VM
  /// with that instance id.
  val deleteNeedsProof = not(g.deleteWithoutProof)
    and net.forall(f => f.kind != DELETE_VM or f.proof != NONE)

  /// noAssertion: every resolution of an Unknown outcome agrees with an inventory listing.
  val noAssertion = not(g.inconsistentResolution)

  /// quarantineNeverDeleted: every decision and plan action on a quarantined record is keep
  /// (or lost by a pending abandonment, its VM not listed), and no directive targets it (I28,
  /// ADR 0025).
  val quarantineNeverDeleted = not(g.quarantinedDeleted)

  /// busyNeverRetiredWhileRunning: recovery never retires a running VM whose runner may serve a
  /// job: a Busy attempt's, or a registered attempt's whose runner GitHub shows busy (F13). The
  /// graceful stop retires a Busy one only with its job's end read.
  val busyNeverRetiredWhileRunning = not(g.busyRetiredWhileRunning)

  /// gracefulStopSettles (RT-05a): terminal mode's graceful stop exits only once every record's
  /// VM is observed deleted or lost, or the record is quarantined; what it cannot settle (a busy
  /// runner) keeps it waiting until P24 cuts it short.
  val gracefulStopSettles = not(g.stopExitUnsettled)

  /// noAbsenceWhileAHomeIsUnlisted: no VM is read as not there (retried, confirmed deleted, lost
  /// or given up) from a listing taken while a remaining home could not be read.
  val noAbsenceWhileAHomeIsUnlisted = not(g.absenceWhileUnlisted)

  /// actOnlyInTheListingHome: every effect on an existing VM goes only to a home whose complete
  /// listing shows it, and to no name two such listings show; the proof it needs is
  /// `deleteNeedsProof`'s. This model's only such effect is the delete (a stop is under it).
  val actOnlyInTheListingHome = not(g.actedOutsideListingHome)

  /// newWorkNeedsEveryHome: a VM is made only with every remaining home read and none showing
  /// the name. A start, a verify and a launch, which this model has no actions for, are new work
  /// too; absence is `noAbsenceWhileAHomeIsUnlisted`'s.
  val newWorkNeedsEveryHome = not(g.newWorkWithoutEveryHome)

  /// noAbsenceForAMovedVm: a listing taken as complete shows every VM a move put past one of its
  /// passes.
  val noAbsenceForAMovedVm = not(g.absentButThere)

  /// No VM mayfly made lies in a folder it has forgotten: it would be read as gone. Not held,
  /// and not modelled, for a VM an operator moves by hand into a folder mayfly never worked in
  /// (`lookup` moves none there): that one reads as gone, a limit.
  val noVmInAForgottenHome =
    not(old.forgotten) or old.abandoned
      or NAMES.forall(n => not(world.get(n).exists and world.get(n).old and not(world.get(n).twin)
                            and not(left.contains(n))))

  /// abandonedIsLostNeverDeleted: only a pending abandonment gives a record up, and only one
  /// whose VM no remaining home lists; such a record is recorded lost by it, never as deleted,
  /// vanished or not applied; no directive deletes a VM only in the abandoned home.
  val abandonedIsLostNeverDeleted = not(g.abandonedMisrecorded)

  /// givenUpNeverDeleted, on the world: a VM an abandonment gave up exists until the environment
  /// removes it, and a copy left in the abandoned home until the environment removes it or moves
  /// it into a listed home. mayfly never removes either.
  val givenUpNeverDeleted = spared.union(left).forall(n => world.get(n).exists)

  /// noCloneBeforeComplete: no clone goes out before the run's recovery completed, the cleanup
  /// included. Reservations and grants are not actions of this model: they need admission open,
  /// which only `complete` gives.
  val noCloneBeforeComplete = not(g.cloneBeforeComplete)

  /// admissionNeedsImageListing: admission never opens on an inventory without the image listing.
  val admissionNeedsImageListing = not(g.admittedWithoutImages)

  /// classifiedOncePerRun: a run classifies each record once, and none once it cleans up.
  val classifiedOncePerRun = not(g.reclassified)

  /// noEffectInAHomeBelowItsFloor: a home is acted in only with its floor raised to the
  /// session's epoch.
  val noEffectInAHomeBelowItsFloor = not(g.effectBelowFloor)

  /// noCloneWhileTheFloorIsUnnoted: no VM is made in a session whose floor the history does not
  /// hold. Deletes with their proof go on.
  val noCloneWhileTheFloorIsUnnoted = not(g.cloneUnnoted)

  val allInvariants = and {
    i04UnrecognisedNeverDeleted,
    i05BaseNeverDeletable,
    i09NoStaleEpochExecutes,
    i10UnknownLeavesOnlyOnObservation,
    i11RecoveryCompletes,
    i12RecordBeforeAck,
    i17EpochsIncrease,
    noFrameCrossesSessions,
    i25IncompleteNeverAbsence,
    i29SafeModeNoEffects,
    i31PlanBound,
    safeModeNoDestructiveAction,
    deleteNeedsProof,
    noAssertion,
    quarantineNeverDeleted,
    busyNeverRetiredWhileRunning,
    gracefulStopSettles,
    noAbsenceWhileAHomeIsUnlisted,
    actOnlyInTheListingHome,
    newWorkNeedsEveryHome,
    noAbsenceForAMovedVm,
    noVmInAForgottenHome,
    abandonedIsLostNeverDeleted,
    givenUpNeverDeleted,
    noCloneBeforeComplete,
    admissionNeedsImageListing,
    classifiedOncePerRun,
    noEffectInAHomeBelowItsFloor,
    noCloneWhileTheFloorIsUnnoted,
  }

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

  // An abandonment is recorded by the completion only, so until then an absence is its own and
  // no observation reads one.
  run noObservationUnderAPendingAbandonmentWhileCleaningUpTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), stopped(1), R_ABSENT, R_ABSENT, 1, true,
              Set(), { unlisted: false, abandoned: true, back: false, forgotten: false, pathLost: false })
      .then(start).then(verify).then(mint).then(welcome)
      .then(inventoryListing(true, false))
      .then(classifyWith(1, "absent")).then(classifyWith(2, "unreachable"))
      .then(classifyStrayWith("unreachable")).then(beginCleanup)
      .then(issueNextWith(1))
      .then(worldChangeWith(1, "vanish", 1))
      .then(inventoryListing(true, false))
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

  pure val HOME_GONE: OldHome = { unlisted: true, abandoned: false, back: false, forgotten: false, pathLost: false }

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

  // The old home is gone for good and abandoned: what no home lists is lost by the abandonment,
  // a quarantined record included, never confirmed deleted; the abandonment is recorded when
  // recovery completes.
  run abandonedHomeIsRecordedLostTest = {
    initHomes(recWith(DELETING, 1), recWith(QUARANTINED, 2), inOld(stopped(1)), inOld(running(2)),
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome)
      .then(startTo(true)).expect(daemon.invOk)
      .then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == LOST and j.recs.get(2).phase == LOST)
      .expect(j.abandonRecorded and world.get(1).exists and world.get(2).exists)
      .expect(daemon.phase == OPERATING and allInvariants)
  }

  // A crash between an abandonment and recovery's completion records it again on the next start.
  run abandonmentSurvivesACrashTest = {
    initHomes(recWith(BUSY, 1), recWith(CLONING, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(classifyWith(1, "unreachable"))
      .then(crash).expect(not(j.abandonRecorded))
      .then(startTo(true)).then(finish("unreachable", "unreachable"))
      .expect(j.recs.get(1).phase == LOST and j.recs.get(2).phase == LOST and j.abandonRecorded)
      .expect(allInvariants)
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

  // A quarantined VM given up with its home comes back under a listed one, its runner busy: it
  // is reported, and no directive deletes it.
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

  // The same when a copy of it appears in the current home: the copy is reported too.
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

  // A restore to before the abandonment was recorded arms it again: the safe-mode plan gives
  // the records up, never "vanished".
  run restoreAfterAbandonmentRearmsTest = {
    initHomes(recWith(BUSY, 1), recWith(QUARANTINED, 2), inOld(running(1)), inOld(running(2)),
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(crash).then(restore).then(startTo(true))
      .expect(daemon.safe and not(j.abandonRecorded))
      .then(proposePlan)
      .expect(plan.actions == Map(1 -> ABANDON, 2 -> ABANDON) and allInvariants)
  }

  // A restored journal knows as live a VM whose listed copy was deleted since; the copy left in
  // the abandoned home comes back: the plan proposes quarantine.
  run restoredRecordOfACopyIsQuarantinedTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), { ...stopped(1), twin: true }, R_ABSENT,
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("offline", "unreachable"))
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .then(crash).then(restore).then(moveWith(1)).then(startTo(true))
      .then(proposePlan)
      .expect(plan.actions.get(1) == QUARANTINE and allInvariants)
  }

  // A restored journal knows a given-up VM as live, and it is listed again: the plan proposes
  // quarantine, so mayfly never deletes it.
  run restoredRecordOfAReturnedVmIsQuarantinedTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(crash).then(restore).then(homeUnlistedWith(false)).then(setBack).then(startTo(true))
      .then(proposePlan)
      .expect(plan.actions.get(1) == QUARANTINE and allInvariants)
  }

  // `tart_home` set back under a running daemon: the duplicate of a delete already done, in its
  // own session, does not delete the copy left in the abandoned folder.
  run duplicateFrameSparesTheCopyInASetBackHomeTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), { ...stopped(1), twin: true }, R_ABSENT,
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("offline", "unreachable"))
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, true, 1))
      .then(homeUnlistedWith(false)).then(setBack)
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(world.get(1).exists and allInvariants)
  }

  // The same after a restart: the record is still being deleted, is taken up again and the delete
  // issued again; the data plane does not act on the VM in the abandoned folder.
  run reissuedDeleteSparesTheCopyInASetBackHomeTest = {
    initHomes(recWith(DELETING, 1), recWith(DELETED, 2), { ...stopped(1), twin: true }, R_ABSENT,
              R_ABSENT, 1, true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("offline", "unreachable"))
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 2, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .then(crash).then(homeUnlistedWith(false)).then(setBack).then(startTo(true)).then(finish("offline", "unreachable"))
      .expect(j.recs.get(1).phase == DELETING)
      .then(issueNextWith(1))
      .then(dpExecuteWith({ epoch: 3, name: 1, kind: DELETE_VM, proof: 1 }, false, 1))
      .expect(world.get(1).exists and allInvariants)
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

  // A journal that does not verify was not rolled back: the safe-mode plan proposes no
  // quarantine for a listed VM of the current home.
  run safeModeWithoutRollbackAdoptsAfterAbandonmentTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), running(1), R_ABSENT, R_ABSENT, 1, false,
              Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true))
      .expect(daemon.safe and not(j.rolledBack))
      .then(proposePlan)
      .expect(plan.actions.get(1) != QUARANTINE and allInvariants)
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

  // The rollback stays recorded over a restart: the second start no longer finds the journal
  // below the floor, and the plan still proposes quarantine.
  run rollbackIsRememberedAcrossRestartsTest = {
    initHomes(recWith(BUSY, 1), recWith(DELETED, 2), inOld(running(1)), R_ABSENT, R_ABSENT, 1,
              true, Set(), HOME_GONE)
      .then(abandonHome).then(startTo(true)).then(finish("unreachable", "unreachable"))
      .then(crash).then(restore).then(homeUnlistedWith(false)).then(setBack)
      .then(start).then(verify).then(mint).then(crash)
      .then(startTo(true))
      .expect(daemon.safe and j.epoch >= homeFloor)
      .then(proposePlan)
      .expect(plan.actions.get(1) == QUARANTINE and allInvariants)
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
      .then(inventoryPasses(1, true, false, true, true, false))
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
}
