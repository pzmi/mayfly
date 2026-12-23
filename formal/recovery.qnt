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
 * before every migration (`backup`), the external epoch floor in `TART_HOME` (`floor`), the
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
 * Ghost state (`g`) records history for the invariants and never feeds a guard.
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
  }

  /// A VM as the inventory lists it. A stopped VM stands for both rows of plan §10's "stopped"
  /// (its shim wrote `exit.json`, or the host rebooted under it): the table reads them alike.
  type Vm = { exists: bool, instance: int, running: bool, shim: bool }

  type Frame = { epoch: int, name: int, kind: str, proof: int }

  type Run = {
    phase: str,
    epoch: int,
    safe: bool,
    // the last inventory: complete or not, and what it listed
    invOk: bool,
    inv: int -> Vm,
    // the stray name was classified in this run
    strayDone: bool,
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
    lastSession: int,
    sessionNotIncreasing: bool,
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
    // the heads the plan was drawn from, advanced by its own writes only: what a bound plan
    // must still see (KER-10F)
    ownHeads: int -> int,
  }

  var j: Journal
  var backup: Journal
  var floor: int
  var world: int -> Vm
  var net: Set[Frame]
  var daemon: Run
  var dp: Dp
  var plan: Plan
  var gh: Gh
  var g: Ghost

  // ---- helpers ------------------------------------------------------------------------------

  pure val NO_VM = { exists: false, instance: NONE, running: false, shim: false }
  pure val EMPTY_INV = NAMES.mapBy(_ => NO_VM)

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

  pure def destructive(d: str): bool = Set(RETRY, RETIRE, PRESUME_LEAKED, DELETE_LEAKED).contains(d)

  /// The only decisions a name no record names may get (I04).
  pure def untouched(d: str): bool = Set(WAIT, REPORT, IGNORE).contains(d)

  /// A quarantined record got a decision other than keep (or wait, on an incomplete inventory):
  /// recovery never retires, deletes, adopts or releases it (I28, ADR 0025). Its release on a
  /// complete inventory without the VM belongs to the attempt's own reading of that inventory
  /// (`lifecycle.qnt`'s `inventoryAbsent`: a recorded VM vanished, DEC-07), not to recovery.
  pure def notKept(r: Record, d: str): bool =
    r.phase == QUARANTINED and not(Set(KEEP, WAIT).contains(d))

  /// A running VM whose runner may serve a job was retired (F13): a Busy attempt, or one that
  /// can hold a registration while GitHub shows its runner busy.
  pure def retiredWhileServing(r: Record, d: str, vm: Vm, view: str): bool =
    vm.running and destructive(d)
      and (r.phase == BUSY
           or (view == "busy" and Set(PREPARED, ACTIVATING, LISTENING, DELETING).contains(r.phase)))

  /// Whether the decision reads the VM's absence.
  pure def readsAbsence(d: str): bool = Set(RETRY, CONFIRM_DELETED, MARK_LOST).contains(d)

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
    else if (d == MARK_LOST) { ...cleared, phase: LOST }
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

  pure def ghostAfter(g0: Ghost, kind: str, before: Journal, after: Journal): Ghost = {
    ...g0,
    lastKind: kind,
    progress:
      if (kind == "pipeline") g0.progress + 1
      else if (kind == "fault") 0
      else g0.progress,
    unknownClearedWithoutObservation: g0.unknownClearedWithoutObservation
      or (clearedUnknown(before, after) and kind != "observation" and kind != "fault"),
  }

  action commit(kind: str, j2: Journal, daemon2: Run, ghost: Ghost): bool = all {
    j' = j2,
    daemon' = daemon2,
    backup' = backup,
    floor' = floor,
    world' = world,
    net' = net,
    dp' = dp,
    plan' = plan,
    gh' = gh,
    g' = ghostAfter(ghost, kind, j, j2),
  }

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
                  frames: Set[Frame]): bool = {
    val journal = {
      epoch: 1, heads: STREAMS.mapBy(_ => 0), recs: Map(1 -> r1, 2 -> r2), safe: false,
      verifies: verifies,
      msgs: Set(),
    }
    all {
      j' = journal,
      backup' = journal,
      floor' = fl,
      world' = Map(BASE -> { exists: true, instance: 1, running: false, shim: false },
                   1 -> w1, 2 -> w2, STRAY -> stray),
      net' = frames,
      daemon' = { phase: DOWN, epoch: NONE, safe: false, invOk: false, inv: EMPTY_INV,
               strayDone: false },
      dp' = { session: fl, safe: false },
      plan' = { phase: "none", heads: STREAMS.mapBy(_ => 0), ep: 0, inv: EMPTY_INV,
                actions: ATTEMPTS.mapBy(_ => KEEP), intent: Set(), wrote: ATTEMPTS.mapBy(_ => UNWRITTEN),
                done: Set() },
      gh' = { pending: Set(), acked: Set(), jobsOver: Set() },
      g' = {
        lastKind: "init", progress: 0, lastSession: fl, sessionNotIncreasing: false,
        trustedBelowFloor: false, epochUsedAboveFloor: false, staleExecuted: false,
        effectInSafe: false, destructiveInSafe: false, deleteWithoutProof: false,
        deletedUnrecorded: false, unrecordedTouched: false, baseTargeted: false, quarantinedDeleted: false,
        busyRetiredWhileRunning: false,
        unknownClearedWithoutObservation: false, inconsistentResolution: false,
        absenceFromIncomplete: false, admittedOnIncomplete: false, planUnbound: false,
        outcomeWithoutIntent: false, ackWithoutRecord: false, stopExitUnsettled: false,
        ownHeads: STREAMS.mapBy(_ => 0),
      },
    }
  }

  pure def vmWith(present: bool, instance: int, running: bool, shim: bool): Vm =
    if (present) { exists: true, instance: instance, running: running, shim: shim and running }
    else NO_VM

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
    val r1 = recWith(p1, if (p1 == QUARANTINED) i1 else 1)
    val r2 = recWith(p2, i2)
    initWith(r1, r2,
      vmWith(e1, v1, run1, shim1), vmWith(e2, v2, run2, shim2),
      vmWith(es, 2, true, true), fl, verifies,
      if (sent) ATTEMPTS.filter(a => Map(1 -> r1, 2 -> r2).get(a).pending != NO_DIRECTIVE)
                  .map(a => oldFrame(a, Map(1 -> r1, 2 -> r2).get(a)))
      else Set())
  }

  // ---- the startup pipeline (plan §10) ------------------------------------------------------

  /// Lock the state directory and open the store; the automatic backup precedes any migration.
  action start = all {
    daemon.phase == DOWN,
    j' = j,
    backup' = j,
    floor' = floor,
    world' = world,
    net' = net,
    daemon' = { ...daemon, phase: OPENED, safe: false, invOk: false, inv: EMPTY_INV, strayDone: false },
    dp' = dp,
    plan' = plan,
    gh' = gh,
    g' = ghostAfter({ ...g, progress: 0 }, "pipeline", j, j),
  }

  /// Verify the epoch floor, the stored kinds, the structure and the safe-mode marker. A
  /// journal below the floor was rolled back (I17): safe mode, recorded before anything else.
  action verify = {
    val safe = j.epoch < floor or not(j.verifies) or j.safe
    all {
      daemon.phase == OPENED,
      commit("pipeline", { ...j, safe: safe }, { ...daemon, phase: VERIFIED, safe: safe },
        { ...g, trustedBelowFloor: g.trustedBelowFloor or (not(safe) and j.epoch < floor) }),
    }
  }

  /// `StartRun` and `MintEpoch` above both the journal and the floor.
  action mint = {
    val e = max2(j.epoch, floor) + 1
    all {
      daemon.phase == VERIFIED,
      commit("pipeline", { ...j, epoch: e, heads: bump(j.heads, HOSTRUN) },
        { ...daemon, phase: MINTED, epoch: e }, g),
    }
  }

  /// The handshake: the data plane raises and fsyncs the floor, then enters the session
  /// strictly above it, in the mode the control plane sends (`Welcome{epoch, mode}`).
  action welcome = all {
    daemon.phase == MINTED,
    daemon.epoch > floor,
    j' = j,
    backup' = backup,
    floor' = daemon.epoch,
    world' = world,
    net' = net,
    daemon' = { ...daemon, phase: WELCOMED },
    dp' = { session: daemon.epoch, safe: daemon.safe },
    plan' = plan,
    gh' = gh,
    g' = { ...ghostAfter(g, "pipeline", j, j),
           lastSession: daemon.epoch,
           sessionNotIncreasing: g.sessionNotIncreasing or daemon.epoch <= g.lastSession },
  }

  /// The data plane's inventory: `tart list`, each shim's lock and `exit.json`. An incomplete
  /// one (a failed or unparseable listing) is a fault and lists nothing; it is never absence.
  action inventoryWith(complete: bool): bool = all {
    Set(WELCOMED, INVENTORIED, OPERATING, STOPPING).contains(daemon.phase),
    // during recovery a complete inventory is taken once; again only after an incomplete one
    daemon.phase != INVENTORIED or not(daemon.invOk) or daemon.safe,
    commit(if (not(complete)) "fault"
           else if (Set(OPERATING, STOPPING).contains(daemon.phase) or daemon.safe) "env"
           else "pipeline",
      j,
      { ...daemon, phase: if (daemon.phase == WELCOMED) INVENTORIED else daemon.phase, invOk: complete,
        inv: if (complete) world else EMPTY_INV },
      g),
  }

  action inventory = {
    nondet complete = Set(true, false).oneOf()
    inventoryWith(complete)
  }

  /// Classify one record by the decision table and record the decision (one append each).
  action classifyWith(a: int, view: str): bool = {
    val r = j.recs.get(a)
    val vm = daemon.inv.get(a)
    val d = classify(daemon.safe, r, vm, daemon.invOk, view)
    val r2 = apply(r, d, vm, daemon.epoch)
    all {
      daemon.phase == INVENTORIED,
      not(daemon.safe),
      r.seen != daemon.epoch,
      commit(if (d == WAIT) "env" else "observation",
        { ...j, recs: j.recs.set(a, r2), heads: if (r2 == r) j.heads else bump(j.heads, a) },
        daemon,
        {
          ...g,
          progress: if (d == WAIT) g.progress else g.progress + 1,
          inconsistentResolution: g.inconsistentResolution or not(consistent(r, r2, vm)),
          absenceFromIncomplete: g.absenceFromIncomplete or (readsAbsence(d) and not(daemon.invOk)),
          epochUsedAboveFloor: g.epochUsedAboveFloor or (r2.epoch > floor),
          quarantinedDeleted: g.quarantinedDeleted or notKept(r, d),
          busyRetiredWhileRunning: g.busyRetiredWhileRunning or retiredWhileServing(r, d, vm, view),
        }),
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

  /// `CompleteRecovery`: admission opens, then the GitHub sessions.
  action complete = all {
    daemon.phase == INVENTORIED,
    not(daemon.safe),
    daemon.invOk,
    daemon.strayDone,
    ATTEMPTS.forall(a => j.recs.get(a).seen == daemon.epoch),
    commit("pipeline", j, { ...daemon, phase: OPERATING },
      { ...g, admittedOnIncomplete: g.admittedOnIncomplete or not(daemon.invOk) }),
  }

  // ---- after recovery: the saga, the data plane and the observer ----------------------------

  /// The directive a record's decision leads to: a clone retried by name, or a delete with the
  /// ownership proof built from the record (abstracting the stop and diagnostics before it).
  pure def nextDirective(r: Record): str =
    if (r.pending != NO_DIRECTIVE or r.hold) NO_DIRECTIVE
    else if (r.phase == CLONING) CLONE_VM
    else if (r.phase == RETIRING or r.phase == DELETING) DELETE_VM
    else NO_DIRECTIVE

  /// `IssueNext`: `DirectiveIssued`, sent under the current session; its reply is lost.
  action issueNextWith(a: int): bool = {
    val r = j.recs.get(a)
    val d = nextDirective(r)
    val frame = { epoch: daemon.epoch, name: a, kind: d, proof: r.instance }
    all {
      Set(OPERATING, STOPPING).contains(daemon.phase),
      d != NO_DIRECTIVE,
      j' = { ...j, recs: j.recs.set(a, { ...r, pending: d, unknown: true,
                                         phase: if (d == DELETE_VM) DELETING else r.phase }),
             heads: bump(j.heads, a) },
      backup' = backup,
      floor' = floor,
      world' = world,
      net' = net.union(Set(frame)),
      daemon' = daemon,
      dp' = dp,
      plan' = plan,
      gh' = gh,
      g' = { ...ghostAfter(g, "saga", j, j),
             deleteWithoutProof: g.deleteWithoutProof
               or (d == DELETE_VM and (r.instance == NONE)),
             effectInSafe: g.effectInSafe or daemon.safe,
             destructiveInSafe: g.destructiveInSafe or daemon.safe,
             epochUsedAboveFloor: g.epochUsedAboveFloor or daemon.epoch > floor,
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
  /// proof's (ADR 0026) and never names a base.
  action dpExecuteWith(f: Frame, keep: bool, fresh: int): bool = {
    val vm = world.get(f.name)
    val current = f.epoch == dp.session
    val runs = current and not(dp.safe)
    val deletes = runs and f.kind == DELETE_VM and f.name != BASE and vm.exists
      and vm.instance == f.proof
    val clones = runs and f.kind == CLONE_VM and not(vm.exists)
    val world2 =
      if (deletes) world.set(f.name, NO_VM)
      else if (clones) world.set(f.name, { exists: true, instance: fresh, running: false,
                                           shim: false })
      else world
    val recEpoch = if (ATTEMPTS.contains(f.name)) j.recs.get(f.name).epoch else NONE
    all {
      net.contains(f),
      j' = j,
      backup' = backup,
      floor' = floor,
      world' = world2,
      net' = if (keep) net else net.exclude(Set(f)),
      daemon' = daemon,
      dp' = dp,
      plan' = plan,
      gh' = gh,
      g' = {
        ...ghostAfter(g, if (keep) "fault" else "env", j, j),
        staleExecuted: g.staleExecuted or ((deletes or clones)
          and (f.epoch != dp.session
               or f.epoch < recEpoch)),
        effectInSafe: g.effectInSafe or ((deletes or clones) and dp.safe),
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
      Set(OPERATING, STOPPING).contains(daemon.phase),
      daemon.invOk,
      r.unknown,
      commit("observation", { ...j, recs: j.recs.set(a, r2), heads: bump(j.heads, a) }, daemon,
        { ...g, inconsistentResolution: g.inconsistentResolution or not(consistent(r, r2, vm)),
          absenceFromIncomplete: g.absenceFromIncomplete or not(daemon.invOk) }),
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
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = plan,
    gh' = { ...gh, pending: gh.pending.union(Set(m)) },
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
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = plan,
    gh' = { ...gh, pending: gh.pending.exclude(Set(m)), acked: gh.acked.union(Set(m)) },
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
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = {
      phase: "proposed", heads: j.heads, ep: daemon.epoch, inv: daemon.inv,
      actions: ATTEMPTS.mapBy(a => classify(true, j.recs.get(a), daemon.inv.get(a), true, "unreachable")),
      intent: Set(), wrote: ATTEMPTS.mapBy(_ => UNWRITTEN), done: Set(),
    },
    gh' = gh,
    g' = { ...ghostAfter(g, "plan", j, j),
           ownHeads: j.heads,
           destructiveInSafe: g.destructiveInSafe
             or ATTEMPTS.exists(a => destructive(classify(true, j.recs.get(a), daemon.inv.get(a),
                                                          true, "unreachable"))) },
  }

  /// `--apply <plan-id>` by an operator.
  action approvePlan = all {
    plan.phase == "proposed",
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = { ...plan, phase: "approved" },
    gh' = gh,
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
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = { ...plan, intent: plan.intent.union(Set(a)) },
    gh' = gh,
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
      j' = j2, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
      plan' = { ...plan, wrote: plan.wrote.set(a, j.heads.get(a)) },
      gh' = gh,
      g' = { ...ghostAfter(g, "observation", j, j2),
             ownHeads: bump(g.ownHeads, a),
             planUnbound: g.planUnbound or not(ownBound),
             outcomeWithoutIntent: g.outcomeWithoutIntent or not(plan.intent.contains(a)),
             inconsistentResolution: g.inconsistentResolution
               or not(consistent(r, r2, plan.inv.get(a))),
             destructiveInSafe: g.destructiveInSafe or destructive(d),
             quarantinedDeleted: g.quarantinedDeleted or notKept(r, d) },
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
      j' = j, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
      plan' = { ...plan, done: plan.done.union(Set(a)),
                heads: if (plan.heads.get(a) == before) plan.heads.set(a, before + 1) else plan.heads,
                phase: if (plan.heads.get(a) == before) plan.phase else "refused" },
      gh' = gh,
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
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = { ...plan, done: plan.done.union(Set(a)), heads: j.heads },
    gh' = gh,
    g' = ghostAfter(g, "plan", j, j),
  }

  /// The world, the journal or the epoch moved since the plan was drawn: refused.
  action refusePlan = all {
    plan.phase == "approved",
    not(bound),
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = { ...plan, phase: "refused" },
    gh' = gh,
    g' = ghostAfter(g, "plan", j, j),
  }

  /// `RecoveryPlanCompleted`, `SafeModeLeft`: the daemon starts again and re-verifies.
  action completePlan = all {
    plan.phase == "approved",
    plan.done == ATTEMPTS,
    bound,
    j.verifies,
    j' = { ...j, safe: false },
    backup' = backup, floor' = floor, world' = world, net' = net,
    daemon' = { ...daemon, phase: DOWN },
    dp' = dp,
    plan' = { ...plan, phase: "completed" },
    gh' = gh,
    g' = { ...ghostAfter(g, "plan", j, j), planUnbound: g.planUnbound or not(ownBound) },
  }

  /// Another writer appends to attempt `a`'s stream while the host is in safe mode (the inbox
  /// recording an observation, a delayed reactor): the record is unchanged, its head moves.
  action foreignWriteWith(a: int): bool = all {
    daemon.safe,
    daemon.phase == INVENTORIED,
    j' = { ...j, heads: bump(j.heads, a) },
    backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = plan, gh' = gh,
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
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon, dp' = dp,
    plan' = plan,
    gh' = { ...gh, jobsOver: gh.jobsOver.union(Set(a)) },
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
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net,
    daemon' = { phase: DOWN, epoch: NONE, safe: false, invOk: false, inv: EMPTY_INV,
                strayDone: false },
    dp' = dp, plan' = plan, gh' = gh,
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
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net,
    daemon' = { phase: DOWN, epoch: NONE, safe: false, invOk: false, inv: EMPTY_INV,
                strayDone: false },
    dp' = dp, plan' = plan, gh' = gh,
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
    j' = j, backup' = backup, floor' = floor, world' = world, net' = net,
    daemon' = { phase: DOWN, epoch: NONE, safe: false, invOk: false, inv: EMPTY_INV,
             strayDone: false },
    dp' = dp, plan' = plan, gh' = gh,
    g' = ghostAfter(g, "fault", j, j),
  }

  /// `mayfly restore <backup>` while the daemon is down: a deeper rollback (ADR 0043).
  action restore = all {
    daemon.phase == DOWN,
    j' = backup, backup' = backup, floor' = floor, world' = world, net' = net, daemon' = daemon,
    dp' = dp, plan' = plan, gh' = gh,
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
      j' = j, backup' = backup, floor' = floor, world' = world.set(n, vm2), net' = net,
      daemon' = daemon, dp' = dp, plan' = plan, gh' = gh,
      g' = ghostAfter(g, "fault", j, j),
    }
  }

  action worldChange = {
    nondet n = Set(1, 2, STRAY).oneOf()
    nondet change = Set("vanish", "replace", "stop", "shimDies").oneOf()
    nondet other = INSTANCES.oneOf()
    worldChangeWith(n, change, other)
  }

  // ---- the relations ------------------------------------------------------------------------

  action pipeline = any {
    start, verify, mint, welcome, inventory, classifyRecord, classifyStray, complete,
  }

  action step = any {
    pipeline,
    terminalStop,
    issueNext,
    dpExecute,
    observe,
    github,
    planStep,
    crash,
    restore,
    worldChange,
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
    observe,
    crash,
    restore,
    worldChange,
  }

  /// Repair: safe mode and the recovery plan, under crashes, restores, a moving provider and
  /// GitHub traffic, without the saga and the data plane, which safe mode holds anyway. A
  /// uniform walk of `step` almost never strings proposal, approval, two intents, two outcomes
  /// and completion together without a fault in between; this relation does.
  action repairStep = any {
    pipeline,
    planStep,
    github,
    crash,
    restore,
    worldChange,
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
  /// and is a fault, not a resolution).
  val i10UnknownLeavesOnlyOnObservation = not(g.unknownClearedWithoutObservation)

  /// Some step of the startup sequence can still be taken.
  val pipelineEnabled =
    if (daemon.phase == MINTED) daemon.epoch > floor
    else if (daemon.phase == INVENTORIED)
      not(daemon.invOk) or not(daemon.strayDone)
        or ATTEMPTS.exists(a => j.recs.get(a).seen != daemon.epoch)
        or ATTEMPTS.forall(a => j.recs.get(a).seen == daemon.epoch)
    else Set(OPENED, VERIFIED, WELCOMED).contains(daemon.phase)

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

  /// I17: sessions are entered at strictly increasing epochs, the floor is raised before an
  /// epoch is used, and a journal below the floor is never trusted (safe mode).
  val i17EpochsIncrease = and {
    not(g.sessionNotIncreasing),
    not(g.epochUsedAboveFloor),
    not(g.trustedBelowFloor),
    dp.session <= floor,
  }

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

  /// quarantineNeverDeleted: every decision and plan action on a quarantined record is keep,
  /// and no directive targets it (I28, ADR 0025).
  val quarantineNeverDeleted = not(g.quarantinedDeleted)

  /// busyNeverRetiredWhileRunning: recovery never retires a running VM whose runner may serve a
  /// job: a Busy attempt's, or a registered attempt's whose runner GitHub shows busy (F13). The
  /// graceful stop retires a Busy one only with its job's end read.
  val busyNeverRetiredWhileRunning = not(g.busyRetiredWhileRunning)

  /// gracefulStopSettles (RT-05a): terminal mode's graceful stop exits only once every record's
  /// VM is observed deleted or lost, or the record is quarantined; what it cannot settle (a busy
  /// runner) keeps it waiting until P24 cuts it short.
  val gracefulStopSettles = not(g.stopExitUnsettled)

  val allInvariants = and {
    i04UnrecognisedNeverDeleted,
    i05BaseNeverDeletable,
    i09NoStaleEpochExecutes,
    i10UnknownLeavesOnlyOnObservation,
    i11RecoveryCompletes,
    i12RecordBeforeAck,
    i17EpochsIncrease,
    i25IncompleteNeverAbsence,
    i29SafeModeNoEffects,
    i31PlanBound,
    safeModeNoDestructiveAction,
    deleteNeedsProof,
    noAssertion,
    quarantineNeverDeleted,
    busyNeverRetiredWhileRunning,
    gracefulStopSettles,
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
      .then(start).then(verify).then(mint).expect(j.epoch == 2 and floor == 1)
      .then(crash).then(startTo(true))
      .expect(j.epoch == 3 and floor == 3 and dp.session == 3 and not(daemon.safe) and allInvariants)
  }

  // "journal epoch < floor": a journal another run already moved past is safe mode; nothing
  // destructive executes; a plan bound to what it saw is applied, then a verified restart.
  run rolledBackJournalIsSafeModeTest = {
    initWith(recWith(BUSY, 1), recWith(CLONING, 2), running(1), running(2), R_ABSENT, 2, true, Set())
      .then(startTo(true))
      .expect(daemon.safe and j.safe and dp.safe and j.epoch == 3 and floor == 3)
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
      .expect(j.epoch == 1 and floor == 2)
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
}
