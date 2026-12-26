// -*- mode: Bluespec; -*-
/**
 * The lifecycle model (KER-04): one `Attempt` stream (doc/domain-model.md §6.4, plan §6) with
 * the saga that issues its directives, the data plane that executes them and the inventory that
 * observes the provider. The Rust aggregate is `mayfly_control_domain::attempt`; the
 * conformance driver (VER-01) maps each action below onto one of its stimuli.
 *
 * The world (`w`) is what the provider really holds; the attempt (`a`) is what the journal
 * records, and it changes only on a command or an observation of the world. Each action is one
 * stimulus: `saga` (IssueNext), `relay` (the directive sent, `DirectiveSent`), `timeout` (the
 * saga's RecordDirectiveTimeout), `command` (BeginActivation,
 * RecordJitHandle, BindJob, RequestRetirement, ConfirmRetirement, WithdrawRetirement,
 * Quarantine, Adopt, HoldCleanup, ReleaseCleanup, ResolveQuarantine, Close), `observation` (RecordObservation) or `world` (the provider changes
 * on its own; the journal does not move). A data-plane reply is merged with the execution of
 * its effect, so a lost reply is two actions: the effect happened or not, and the outcome is
 * Unknown either way.
 *
 * Ghost state (`g`) records history for the invariants and never feeds a guard.
 */
module lifecycle {
  // ---- constants ----------------------------------------------------------------------------

  /// Directives a stage may issue before a stage failure retires the attempt.
  pure val BUDGET = 2
  /// VM names and slot generations the reservation may hand out (fixed for the attempt).
  pure val NAMES = Set(1, 2)
  pure val GENERATIONS = Set(1, 2)
  /// Instance ids the provider assigns to a clone (the random MAC of ADR 0026).
  pure val INSTANCES = Set(1, 2)
  /// What a guest may claim about itself: a superset of what the provider reports (I30).
  pure val CLAIMS = Set(1, 2, 3)
  /// GitHub job request ids.
  pure val JOBS = Set(1, 2)
  pure val NONE = 0
  /// Questions a verification is asked, carried out and unanswered, before its VM is given up (CP-17).
  pure val QUESTIONS = 3

  // Phases (`vm_state` of dm §6.4, plus the stream's end).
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
  pure val BACKOFF = "Backoff"
  pure val QUARANTINED = "Quarantined"
  pure val CLOSED = "Closed"

  // Directive kinds; "none" when nothing is pending.
  pure val NO_DIRECTIVE = "none"
  pure val CLONE_VM = "CloneVm"
  pure val START_VM = "StartVm"
  pure val VERIFY_GUEST = "VerifyGuest"
  pure val LAUNCH_RUNNER = "LaunchRunner"
  pure val EXPORT_DIAGNOSTICS = "ExportDiagnostics"
  pure val STOP_VM = "StopVm"
  pure val DELETE_VM = "DeleteVm"

  // ---- state --------------------------------------------------------------------------------

  type Attempt = {
    phase: str,
    // the stage a Backoff returns to: "clone" | "boot" | "verify" | "activate"
    stage: str,
    // directives issued in the current stage
    tries: int,
    // the pending overlay: kind and whether its outcome is Unknown
    pending: str,
    unknown: bool,
    // its answer proved that the data plane did nothing (`not_begun`): its outcome is `Unknown` all the same,
    // until a listing ends it, which then gives its try back (CP-35). A verification's question is counted
    // then neither before nor after the record that it was sent, which the answer may overtake (CP-17).
    // Read only while it is pending
    notBegun: bool,
    // the relay put the pending directive on the link (`DirectiveSent`, CP-02): only then does
    // its deadline run, so a directive held unsent never times out
    sent: bool,
    // the questions of the pending verification that were carried out and stayed unanswered before
    // the one asked last, and whether that one counts too: it was sent, and no answer said that it
    // never began (CP-17)
    earlier: int,
    counted: bool,
    name: int,
    generation: int,
    // recorded from VmCloned; NONE before
    instance: int,
    vmRunning: bool,
    epoch: int,
    granted: bool,
    // the epoch of the last GuestVerified while Activating; NONE when none
    freshEpoch: int,
    // "none" | "issued" | "taken" | "orphaned"
    jit: str,
    // the JIT config is presumed leaked (a launch of unknown outcome, or a handle orphaned by a
    // restart): the runner, if one starts, never gets a job
    jitLeaked: bool,
    job: int,
    retireRequested: bool,
    // "none" | "exported" | "lost"
    diagnostics: str,
    runnerExited: bool,
    // the VM the attempt recorded cloning was found absent from a complete listing, by a stop's
    // or start's re-observation or by the inventory, and mayfly had not deleted it: a desync,
    // recorded (`VmVanished`) and surfaced, and the attempt closed for good; the reconciler
    // provisions a fresh one for the remaining demand (ADR 0066 as amended 2026-11-11, DEC-07)
    vanished: bool,
    // the attempt was given up with its home (`abandon`, OPS-01C)
    abandoned: bool,
    // the quarantine stop's deregistration (ADR 0076): "none" (nothing to wait for), "requested"
    // (a runner of the attempt's registration may be registered and idle in the running VM, so
    // P11 deregisters it before the stop), "confirmed" (P11 had the answer: removed or not
    // found) or "busy" (GitHub answered busy: a job runs there, and the VM is not stopped)
    dereg: str,
    // the cleanup is held for inspection (`CleanupHeld`, CP-04C): recovery read a pending
    // delete of a VM whose runner GitHub shows active (plan §10, "Deleting | present | active";
    // `recovery.qnt`'s `hold`); the saga issues nothing and the relay sends nothing while it
    // holds, until `ReleaseCleanup` once GitHub reports the runner offline or gone
    hold: bool,
    // the hold was taken by start-up under the next run's epoch and the attempt is not adopted
    // under that run yet: `ReleaseCleanup`, decided under that run, is refused `not_adopted`
    // until the adoption (the Rust envelope's `run_epoch > epoch`), so it is not enabled
    heldBeforeAdoption: bool,
  }

  /// The provider's truth, and whether the pending directive has taken effect yet; and whether
  /// GitHub reported the runner's job completed (`jobOver`, GH-12: `RegistrationCompleted` on the
  /// registration's stream). The attempt's own stream never records it, so it is the attempt's
  /// world: P12's registration manager reads it and tells the attempt by the reason it retires
  /// with (`retireJobDone`). `runnerGone` is the registration's other word on it: deregistered
  /// (`RegistrationDeregistered`), GitHub holds the attempt's runner no more. GitHub refuses the
  /// removal of a runner that runs a job, so no job runs on it from then on; that is
  /// `registration.qnt`'s to show (`deregisteredRunsNoJob`), and is taken as given here.
  /// `older`: the pending directive was issued in an earlier run, whose data-plane session may have had it
  /// (CP-35): the frame says in which run it was issued, and a session is never entered twice (ADR 0042).
  type World = { exists: bool, instance: int, running: bool, applied: bool, jobOver: bool,
    runnerGone: bool, older: bool }

  type Ghost = {
    // what the last action was: "init" | "saga" | "relay" | "timeout" | "command" |
    // "observation" | "world"
    lastKind: str,
    // whether the pending outcome was Unknown before the last action
    prevUnknown: bool,
    // the phase, and whether the pending directive had been sent, before the last action
    prevPhase: str,
    prevSent: bool,
    // (name, generation) of every CloneVm issued
    cloneTargets: Set[(int, int)],
    // CloneVm directives issued, less those that never began (CP-35)
    clones: int,
    // a directive issued while another was pending, other than a read asked again
    doubleIssue: bool,
    launches: int,
    jobsBound: Set[int],
    // a JIT handle minted without a grant or a fresh verification of the current epoch
    illegalMint: bool,
    // a launch outcome Unknown or an orphaned handle: the JIT is presumed leaked
    leaked: bool,
    // reached Listening, Busy or Finished
    served: bool,
    // AttemptRetired recorded, or Finished reached
    done: bool,
    // a job bound, or an activation begun, after `done`
    servedAfterDone: bool,
    quarantined: bool,
    operatorResolved: bool,
    // a DeleteVm issued while quarantined and not resolved by an operator
    autoDelete: bool,
    // instance ids the provider reported
    providerInstances: Set[int],
    // a LaunchRunner was issued and not refused: a runner of the attempt's registration may be
    // registered in the VM (its config may have reached the launcher)
    runnerMayLive: bool,
    // a retirement was confirmed: P11 had the deregistration's answer (`ConfirmRetirement`)
    deregistered: bool,
    // retired outside quarantine with the VM running (so its stop follows) while such a runner
    // may be registered and idle in it, before the deregistration answered (I21)
    stopBeforeDeregister: bool,
    // a vanished VM was recorded (`VmVanished`): never cleared
    vanishedEver: bool,
    // a directive was issued, or the phase left Lost or Closed for another, after a vanish
    actedAfterVanish: bool,
    // an incomplete listing changed the phase or recorded a vanish: an absence concluded from
    // it (I25)
    concludedFromIncomplete: bool,
    // the saga issued, or the relay sent, a directive while the cleanup was held (CP-04C)
    actedWhileHeld: bool,
    // the questions of the pending verification that began: counted when the relay sends one, taken
    // back when it is refused before it began
    begunQuestions: int,
    lastBegun: bool,
    // a verification was given up (`giveUp`, CP-17)
    gaveUp: bool,
    // given up: something else than a verification, after a launch was issued, or with fewer than
    // `QUESTIONS` questions that began
    gaveUpWrongly: bool,
    // a launch was issued after the attempt had given up
    launchedAfterGivingUp: bool,
    // a retirement dropped a verification of which a question had begun, or another directive (CP-35)
    droppedAQuestion: bool,
    // a VM seen stopped retired the attempt while the answer to its directive could still come
    stopCutAnAnswerOff: bool,
    // the effect of the pending directive was begun, whatever anyone was told (CP-35)
    begun: bool,
    // the directives counted in the present budget, less those that never began
    effects: int,
  }

  var a: Attempt
  var w: World
  var g: Ghost

  // ---- helpers ------------------------------------------------------------------------------

  pure def idle(x: Attempt): bool = x.pending == NO_DIRECTIVE

  /// The launch was sent and its outcome is unknown: the deadline passed, or a restart cut it off,
  /// with no answer (CP-17). No listing of the provider settles it. A runner may live in the VM.
  pure def launchUnanswered(x: Attempt): bool = x.pending == LAUNCH_RUNNER and x.unknown

  pure def terminal(x: Attempt): bool = Set(DELETED, LOST, CLOSED).contains(x.phase)

  pure def stagePhase(stage: str): str =
    if (stage == "clone") CLONING
    else if (stage == "boot") BOOTING
    else if (stage == "verify") VERIFYING
    else ACTIVATING

  pure def stageDirective(stage: str): str =
    if (stage == "clone") CLONE_VM
    else if (stage == "boot") START_VM
    else VERIFY_GUEST

  /// The stage the pending stage directive belongs to.
  pure def pendingStage(x: Attempt): str =
    if (x.pending == CLONE_VM) "clone"
    else if (x.pending == START_VM) "boot"
    else if (x.phase == ACTIVATING) "activate"
    else "verify"

  pure def jobLive(x: Attempt): bool = x.job != NONE and not(x.runnerExited)

  /// Whether the automatic stop of a quarantined VM would leave a runner of the attempt's
  /// registration registered and idle on GitHub (ADR 0076): a JIT was issued, the runner was
  /// not seen exiting, and no retirement passed the deregistration before (a retiring attempt
  /// had P11's answer, or had nothing to wait for); only for a VM the stop would be issued for.
  pure def stopNeedsDeregistration(x: Attempt): bool = and {
    x.jit != "none",
    not(x.runnerExited),
    not(Set(RETIRING, DELETING).contains(x.phase)),
    x.vmRunning,
    x.instance != NONE,
    not(jobLive(x)),
  }

  /// The quarantine stop is not waiting on the deregistration: none was needed, P11 confirmed
  /// it, or the runner has exited since (an exited runner takes no job, I21).
  pure def stopCleared(x: Attempt): bool =
    Set("none", "confirmed").contains(x.dereg) or x.runnerExited

  /// The directive IssueNext issues in this state, or NO_DIRECTIVE. A held cleanup issues
  /// nothing, whatever the phase (CP-04C): not the delete again after the inventory read the
  /// one sent before a restart not applied, nor the quarantine stop a spent budget would lead to.
  pure def nextDirective(x: Attempt): str =
    if (x.hold) NO_DIRECTIVE
    else if (x.phase == RESERVED or x.phase == CLONING) CLONE_VM
    else if (x.phase == BOOTING) START_VM
    else if (x.phase == VERIFYING) VERIFY_GUEST
    // a retirement waiting for its deregistration does not retry the stage (KER-04G)
    else if (x.phase == BACKOFF) (if (x.retireRequested) NO_DIRECTIVE else stageDirective(x.stage))
    else if (x.phase == ACTIVATING)
      if (x.freshEpoch != x.epoch) VERIFY_GUEST
      else if (x.jit == "issued") LAUNCH_RUNNER
      else NO_DIRECTIVE
    else if (x.phase == RETIRING)
      if (x.vmRunning and x.diagnostics == "none") EXPORT_DIAGNOSTICS
      else if (x.vmRunning) STOP_VM
      else if (x.instance != NONE) DELETE_VM
      else NO_DIRECTIVE
    else if (x.phase == DELETING) DELETE_VM
    else if (x.phase == QUARANTINED)
      // stopped with proof, never deleted; a VM without a recorded instance id is not touched;
      // a runner that may be registered in it is deregistered first (ADR 0076)
      if (x.vmRunning and not(jobLive(x)) and x.instance != NONE and stopCleared(x)) STOP_VM
      else NO_DIRECTIVE
    else NO_DIRECTIVE

  pure def isStageDirective(d: str): bool = Set(CLONE_VM, START_VM, VERIFY_GUEST).contains(d)

  pure def isCleanupDirective(d: str): bool = Set(STOP_VM, DELETE_VM).contains(d)

  /// Directives counted against the retry budget: the stage directives, stops and deletes.
  pure def isCounted(d: str): bool = isStageDirective(d) or isCleanupDirective(d)

  /// Retirement decided: cleanup begins, or ends at once when no VM was ever cloned.
  pure def retire(x: Attempt): Attempt =
    { ...x, phase: if (x.instance == NONE) DELETED else RETIRING, retireRequested: false,
      pending: NO_DIRECTIVE, unknown: false, tries: 0, dereg: "none" }

  /// Quarantine; entering it restarts the count of stops, staying in it does not. Entering it
  /// with a runner that may be registered in the running VM requests its deregistration, which
  /// the stop waits for (ADR 0076); staying in it keeps the request where it is.
  pure def quarantine(x: Attempt): Attempt =
    { ...x, phase: QUARANTINED, pending: NO_DIRECTIVE, unknown: false, retireRequested: false,
      tries: if (x.phase == QUARANTINED) x.tries else 0,
      dereg:
        if (x.phase == QUARANTINED) x.dereg
        else if (stopNeedsDeregistration(x)) "requested"
        else "none" }

  /// The recorded VM vanished (`VmVanished`, ADR 0066 as amended 2026-11-11, DEC-07): a VM the
  /// attempt recorded cloning, which mayfly did not delete, is absent from a complete listing.
  /// Like a controller restoring desired state, the attempt does not wait on it: the desync is
  /// recorded, the attempt is lost (its slot released, `Close` follows) and never resurrected;
  /// the reconciler provisions a fresh attempt for the demand that remains. Whatever was
  /// pending is moot, its target gone, and so is a quarantine stop's deregistration (ADR 0076):
  /// there is no VM left to stop. Quarantined or not, the same: quarantine holds only a VM that
  /// is present and does not match the record.
  pure def vanish(x: Attempt): Attempt =
    { ...x, phase: LOST, vmRunning: false, pending: NO_DIRECTIVE, unknown: false, vanished: true,
      dereg: "none" }

  /// What a complete listing without the VM concludes (`inventoryAbsent`, and DP-10's
  /// `vmVanishedBeforeGet`): our delete took effect; an Unknown clone did not; a VM we recorded
  /// and did not delete vanished (`vanish`, the same as a stop's or a start's `target_absent`,
  /// DEC-07); a quarantined VM of our name that we never recorded is released when it is gone
  /// (lost, not a desync: we never knew it was ours).
  pure def absentFrom(x: Attempt): Attempt =
    if (x.pending == DELETE_VM) { ...x, phase: DELETED, vmRunning: false, pending: NO_DIRECTIVE,
                                  unknown: false }
    else if (x.pending == CLONE_VM) (if (x.unknown) observedNotApplied(x) else x)
    else if (x.instance == NONE and x.phase != QUARANTINED) x
    else if (x.instance == NONE) { ...x, phase: LOST, vmRunning: false, pending: NO_DIRECTIVE,
                                   unknown: false }
    else vanish(x)

  /// A listing shows that the pending directive did not take effect: one whose answer proved that nothing
  /// was begun gives its try back (CP-35).
  pure def observedNotApplied(x: Attempt): Attempt =
    notApplied(if (x.notBegun) { ...x, tries: x.tries - 1 } else x)

  /// What an incomplete listing concludes (I25): nothing, but that a directive whose
  /// re-observation it is (a clone, start, stop or delete) has an Unknown outcome.
  pure def incompleteFrom(x: Attempt): Attempt =
    if (Set(CLONE_VM, START_VM, STOP_VM, DELETE_VM).contains(x.pending)) { ...x, unknown: true }
    else x

  /// A stage directive failed definitely (refused, or observed not applied). Once the budget is
  /// spent the attempt retires, but one holding a registration (a JIT was issued: the activate
  /// stage) requests its retirement and waits in Backoff for the deregistration, as a policy's
  /// request would (I21, KER-04G).
  pure def stageFailed(x: Attempt): Attempt = {
    val backoff =
      { ...x, phase: BACKOFF, stage: pendingStage(x), pending: NO_DIRECTIVE, unknown: false }
    if (x.tries < BUDGET) backoff
    else if (x.jit != "none") { ...backoff, retireRequested: true }
    else retire(x)
  }

  /// The pending directive did not take effect.
  pure def notApplied(x: Attempt): Attempt =
    if (isStageDirective(x.pending)) stageFailed(x)
    else if (x.pending == LAUNCH_RUNNER) retire(x)
    else if (x.pending == EXPORT_DIAGNOSTICS)
      { ...x, diagnostics: "lost", pending: NO_DIRECTIVE, unknown: false }
    // a stop or delete is retried within the budget; spent, cleanup ends in quarantine
    // (`delete_refused_repeatedly`), and inside quarantine the stops simply stop
    else if (x.tries < BUDGET or x.phase == QUARANTINED)
      { ...x, pending: NO_DIRECTIVE, unknown: false }
    else quarantine(x)

  /// The attempt after `Adopt` under the next run epoch (`adopt`). A read whose answer said that it never began,
  /// before it was recorded sent, is sent again by this run, and is then a question like any (CP-35).
  pure def adopted(x: Attempt): Attempt =
    { ...x, epoch: x.epoch + 1, jit: if (x.jit == "issued") "orphaned" else x.jit,
      jitLeaked: x.jitLeaked or x.jit == "issued",
      unknown: x.unknown or (not(idle(x)) and x.sent), heldBeforeAdoption: false,
      notBegun: x.notBegun and (x.sent or not(READS.contains(x.pending))) }

  /// Whether a retirement for no particular evidence about the job waits for the deregistration
  /// of the attempt's runner (I21, KER-04G, GH-12).
  pure def retirementWaits(x: Attempt): bool = and {
    x.jit != "none",
    Set(ACTIVATING, LISTENING, BACKOFF).contains(x.phase) or (x.phase == FINISHED and x.job == NONE),
  }

  pure def servedPhase(phase: str): bool = Set(LISTENING, BUSY, FINISHED).contains(phase)

  /// The events after which the effects are counted afresh: cloned, booted, verified, the activation begun, the
  /// retirement or the quarantine entered. Named here by what happened, never read from the attempt's own
  /// `tries`, so that a fault in that count shows (`aTryIsAnEffect`). A stop that worked is one too, and is told
  /// where it is answered or listed: a VM that stopped by itself, its stop then refused, ends the same way.
  pure def progressed(before: Attempt, after: Attempt): bool = or {
    before.phase == CLONING and after.phase == BOOTING,
    before.phase == BOOTING and after.phase == VERIFYING,
    before.phase == VERIFYING and after.phase == PREPARED,
    before.phase == ACTIVATING and after.phase == ACTIVATING and before.pending == VERIFY_GUEST and idle(after),
    before.phase == PREPARED and after.phase == ACTIVATING,
    before.phase != RETIRING and after.phase == RETIRING,
    before.phase != DELETING and before.phase != DELETED and after.phase == DELETED,
    before.phase != QUARANTINED and after.phase == QUARANTINED,
  }

  /// The directives whose issue is an effect of the retry budget, by their kind (CP-35).
  pure val EFFECTS = Set(CLONE_VM, START_VM, VERIFY_GUEST, STOP_VM, DELETE_VM)

  /// Records the history every action shares.
  pure def ghostAfter(g0: Ghost, kind: str, before: Attempt, after: Attempt): Ghost = {
    ...g0,
    lastKind: kind,
    prevUnknown: before.unknown,
    prevPhase: before.phase,
    prevSent: before.sent,
    served: g0.served or servedPhase(after.phase),
    done: g0.done or after.phase == RETIRING or after.phase == FINISHED
      or (before.phase != DELETED and after.phase == DELETED),
    quarantined: g0.quarantined or after.phase == QUARANTINED,
    vanishedEver: g0.vanishedEver or after.vanished,
    actedAfterVanish: g0.actedAfterVanish
      or (g0.vanishedEver and not(Set(LOST, CLOSED).contains(after.phase))),
    concludedFromIncomplete: g0.concludedFromIncomplete or (kind == "incomplete" and or {
      after.phase != before.phase,
      after.vanished != before.vanished,
    }),
    effects: if (progressed(before, after)) 0 else g0.effects,
    actedWhileHeld: g0.actedWhileHeld or (before.hold and Set("saga", "relay").contains(kind)),
    // retiring a running VM commits to its stop (diagnostics, then StopVm): that decision is
    // where deregister-before-stop is kept or lost, so it is checked there, at the bounded
    // depth Apalache reaches (KER-04G)
    stopBeforeDeregister: g0.stopBeforeDeregister or and {
      before.phase != RETIRING,
      after.phase == RETIRING,
      after.vmRunning,
      not(g0.quarantined),
      g0.runnerMayLive,
      not(before.runnerExited),
      not(g0.deregistered),
    } or and {
      // the automatic stop of a quarantined VM is issued while such a runner may be registered
      // and idle in it, before the deregistration answered (ADR 0076)
      before.pending == NO_DIRECTIVE,
      after.phase == QUARANTINED,
      after.pending == STOP_VM,
      g0.runnerMayLive,
      not(after.runnerExited),
      not(g0.deregistered),
      not(g0.operatorResolved),
    },
  }

  action commit(kind: str, after: Attempt, ghost: Ghost): bool = all {
    a' = after,
    w' = w,
    g' = ghostAfter(ghost, kind, a, after),
  }

  action commitWorld(kind: str, after: Attempt, world: World, ghost: Ghost): bool = all {
    a' = after,
    w' = world,
    g' = ghostAfter(ghost, kind, a, after),
  }

  // ---- guards (shared by the actions and the scenarios) -------------------------------------

  pure def canIssueNext(x: Attempt): bool = {
    val d = nextDirective(x)
    and {
      idle(x),
      d != NO_DIRECTIVE,
      not(isCleanupDirective(d)) or x.tries < BUDGET,
    }
  }

  pure def canBeginActivation(x: Attempt): bool = x.phase == PREPARED and idle(x)

  pure def canRecordJitHandle(x: Attempt): bool = and {
    x.phase == ACTIVATING,
    idle(x),
    x.granted,
    x.freshEpoch == x.epoch,
    x.jit == "none",
  }

  pure def canBindJob(x: Attempt): bool = and {
    x.phase == LISTENING,
    x.job == NONE,
    idle(x),
    not(x.jitLeaked),
  }

  /// A verification none of whose questions ever began (CP-35): nothing reached the guest, so there is no
  /// outcome to wait for. One question that began and stayed unanswered, and it is waited for as before.
  pure def neverAsked(x: Attempt): bool = and {
    x.pending == VERIFY_GUEST,
    x.unknown,
    x.notBegun,
    questions(x) == 0,
  }

  /// The attempt retires without the answer to its verification (`giveUp`, `requestRetirement`): at once, or,
  /// holding a registration, once GitHub answered its removal.
  pure def retireUnanswered(x: Attempt): Attempt =
    if (x.jit == "none") retire(x)
    else { ...x, phase: BACKOFF, stage: pendingStage(x), pending: NO_DIRECTIVE, unknown: false,
           retireRequested: true }

  /// Also while its launch is unanswered (CP-17): the request waits for the deregistration beside the
  /// pending launch, which stays `Unknown`. And beside a verification that was never carried out.
  pure def canRequestRetirement(x: Attempt): bool = and {
    idle(x) or launchUnanswered(x) or neverAsked(x),
    Set(RESERVED, BOOTING, VERIFYING, BACKOFF, PREPARED, ACTIVATING, LISTENING, FINISHED)
      .contains(x.phase),
    not(x.retireRequested),
  }

  /// The job of a busy attempt is known over: its completion is recorded, or, with none
  /// recorded, GitHub holds its runner no more.
  pure def jobKnownOver(world: World): bool = world.jobOver or world.runnerGone

  /// `RequestRetirement{job_done}` (P12, GH-12). A finished attempt takes it once its job's
  /// completion is recorded. It is the one retirement a busy attempt takes, once its job is known
  /// over (`jobKnownOver`): its runner's exit was never reported (a lost `RunnerExited`, a runner
  /// that lingers).
  pure def canRetireJobDone(x: Attempt, world: World): bool = and {
    idle(x),
    (x.phase == BUSY and jobKnownOver(world)) or (x.phase == FINISHED and world.jobOver),
    not(x.retireRequested),
  }

  /// `RequestRetirement{guest_died}` (P12, GH-12): the runner exited under its job, and the
  /// job's completion never came. The job is the one the attempt bound, or one whose
  /// `JobStarted` was read only after the exit: the attempt refuses to bind that one, so only the
  /// registration (`Consumed`) knows it, and no field here tells it from no job at all.
  pure def canRetireExitedMidJob(x: Attempt, jobOver: bool): bool = and {
    idle(x),
    not(jobOver),
    x.phase == FINISHED,
    not(x.retireRequested),
  }

  pure def canQuarantine(x: Attempt): bool = idle(x) and not(terminal(x)) and x.phase != QUARANTINED

  /// `HoldCleanup`: only a delete's cleanup is held, once; whatever is pending (CP-04C).
  pure def canHoldCleanup(x: Attempt): bool = x.phase == DELETING and not(x.hold)

  /// `ReleaseCleanup`: a held cleanup, of a stream not closed, adopted under the run that
  /// releases it (the hold is start-up's, before the adoption).
  pure def canReleaseCleanup(x: Attempt): bool =
    x.hold and not(x.heldBeforeAdoption) and x.phase != CLOSED

  // ---- init ---------------------------------------------------------------------------------

  /// `StartAttempt` from `SlotReserved`: the name and generation are fixed here, for good.
  action initWith(name: int, generation: int): bool = {
    all {
      a' = {
        phase: RESERVED, stage: "clone", tries: 0, pending: NO_DIRECTIVE, unknown: false,
        sent: false, earlier: 0, counted: false, notBegun: false,
        name: name, generation: generation, instance: NONE, vmRunning: false, epoch: 1,
        granted: false, freshEpoch: NONE, jit: "none", jitLeaked: false, job: NONE,
        retireRequested: false,
        diagnostics: "none", runnerExited: false, vanished: false, abandoned: false, dereg: "none",
        hold: false,
        heldBeforeAdoption: false,
      },
      w' = { exists: false, instance: NONE, running: false, applied: false, jobOver: false,
        runnerGone: false, older: false },
      g' = {
        lastKind: "init", prevUnknown: false, prevPhase: RESERVED, prevSent: false, cloneTargets: Set(), clones: 0,
        doubleIssue: false, launches: 0, jobsBound: Set(), illegalMint: false, leaked: false,
        served: false, done: false, servedAfterDone: false, quarantined: false,
        operatorResolved: false, autoDelete: false, providerInstances: Set(),
        runnerMayLive: false, deregistered: false, stopBeforeDeregister: false,
        vanishedEver: false, actedAfterVanish: false, concludedFromIncomplete: false,
        actedWhileHeld: false, begunQuestions: 0, lastBegun: false, gaveUp: false,
        gaveUpWrongly: false, launchedAfterGivingUp: false, droppedAQuestion: false, stopCutAnAnswerOff: false,
        begun: false, effects: 0,
      },
    }
  }

  action init = {
    nondet name = NAMES.oneOf()
    nondet generation = GENERATIONS.oneOf()
    initWith(name, generation)
  }

  // ---- saga ---------------------------------------------------------------------------------

  /// `IssueNext`: `DirectiveIssued` for the stage's directive, one at a time per target.
  action issueNext = {
    val d = nextDirective(a)
    all {
      canIssueNext(a),
      commitWorld("saga",
        {
          ...a,
          pending: d,
          unknown: false,
          sent: false,
          earlier: 0,
          counted: false,
          notBegun: false,
          phase:
            if (a.phase == RESERVED) CLONING
            else if (a.phase == BACKOFF) stagePhase(a.stage)
            else if (d == DELETE_VM) DELETING
            else a.phase,
          tries: if (isCounted(d)) a.tries + 1 else a.tries,
        },
        { ...w, applied: false, older: false },
        {
          ...g,
          begun: false,
          doubleIssue: g.doubleIssue or not(idle(a)),
          cloneTargets:
            if (d == CLONE_VM) g.cloneTargets.union(Set((a.name, a.generation)))
            else g.cloneTargets,
          launches: if (d == LAUNCH_RUNNER) g.launches + 1 else g.launches,
          clones: if (d == CLONE_VM) g.clones + 1 else g.clones,
          effects: if (EFFECTS.contains(d)) g.effects + 1 else g.effects,
          autoDelete: g.autoDelete
            or (d == DELETE_VM and g.quarantined and not(g.operatorResolved)),
          actedAfterVanish: g.actedAfterVanish or g.vanishedEver,
          runnerMayLive: g.runnerMayLive or d == LAUNCH_RUNNER,
          begunQuestions: 0,
          lastBegun: false,
          launchedAfterGivingUp: g.launchedAfterGivingUp or (g.gaveUp and d == LAUNCH_RUNNER),
        }),
    }
  }

  // ---- the data plane executes and replies ------------------------------------------------

  /// The world after the pending directive took effect, and whether it created a VM.
  pure def applyEffect(x: Attempt, world: World, fresh: int): World =
    if (x.pending == CLONE_VM)
      // clones are idempotent by name: an existing VM of this name is kept, and a clone is
      // re-observed by name before its effect (plan §8.2, DP-01), so a delivery that finds no
      // VM, even one an earlier delivery cloned and someone then removed, clones afresh; a
      // `VmCloned` always carries the instance id of a listed VM (VER-01F)
      if (world.exists) { ...world, applied: true }
      else { ...world, exists: true, instance: fresh, running: false, applied: true }
    else if (world.applied) world
    else if (x.pending == START_VM) { ...world, running: world.exists, applied: true }
    else if (x.pending == STOP_VM) { ...world, running: false, applied: true }
    else if (x.pending == DELETE_VM)
      { ...world, exists: false, instance: NONE, running: false, applied: true }
    else { ...world, applied: true }

  /// The attempt after the success reply of its pending directive (`world` already applied).
  pure def succeeded(x: Attempt, world: World): Attempt = {
    val cleared = { ...x, pending: NO_DIRECTIVE, unknown: false }
    if (x.pending == CLONE_VM)
      { ...cleared, phase: BOOTING, instance: world.instance, tries: 0 }
    else if (x.pending == START_VM)
      { ...cleared, phase: VERIFYING, vmRunning: true, tries: 0 }
    else if (x.pending == VERIFY_GUEST)
      if (x.phase == ACTIVATING) { ...cleared, freshEpoch: x.epoch, tries: 0 }
      else { ...cleared, phase: PREPARED, tries: 0 }
    // a launch answered after a restart orphaned its handle keeps the handle orphaned
    else if (x.pending == LAUNCH_RUNNER)
      { ...cleared, phase: LISTENING, jit: if (x.jit == "issued") "taken" else x.jit }
    else if (x.pending == EXPORT_DIAGNOSTICS) { ...cleared, diagnostics: "exported" }
    else if (x.pending == STOP_VM) { ...cleared, vmRunning: false, tries: 0 }
    else { ...cleared, phase: DELETED, vmRunning: false }
  }

  /// The effect happened and the reply says so (VmCloned, VmBooted, GuestVerified, ...).
  /// A verification reply carries the guest's own claims, which never set an ownership field.
  action replySucceededWith(fresh: int, claim: int): bool = {
    val world = applyEffect(a, w, fresh)
    all {
      not(idle(a)),
      // answered already: nothing was begun, and in this session nothing will be
      not(a.notBegun),
      // a stop or delete whose target is replaced is refused by the proof check; a delete
      // whose target a complete listing shows absent is done, whoever removed it (ADR 0053)
      not(Set(STOP_VM, DELETE_VM).contains(a.pending)) or (w.exists and w.instance == a.instance)
        or (a.pending == DELETE_VM and not(w.exists)),
      // the guest answers only a running VM
      not(Set(VERIFY_GUEST, LAUNCH_RUNNER, EXPORT_DIAGNOSTICS).contains(a.pending)) or w.running,
      a.pending != START_VM or w.exists,
      // the guest's claim is read by no field of the attempt
      CLAIMS.contains(claim),
      commitWorld("observation", succeeded(a, world), world,
        {
          ...g,
          effects: if (a.pending == STOP_VM) 0 else g.effects,
          providerInstances:
            if (a.pending == CLONE_VM) g.providerInstances.union(Set(world.instance))
            else g.providerInstances,
        }),
    }
  }

  action replySucceeded = {
    nondet fresh = INSTANCES.oneOf()
    nondet claim = CLAIMS.oneOf()
    replySucceededWith(fresh, claim)
  }

  /// `DirectiveRefused`: definitely nothing happened. For a verification nobody answered before, this is
  /// the effect that was tried and failed (`effect_failed`), an answer like any; one that never began is
  /// `replyNotBegun`.
  action replyRefused = all {
    not(idle(a)),
    not(a.notBegun),
    not(w.applied),
    commit("observation", notApplied(a),
      // a launch refused definitely never reached the launcher: no runner in the VM
      { ...g, runnerMayLive: g.runnerMayLive and a.pending != LAUNCH_RUNNER }),
  }

  /// A verification asked again and refused before it began: its deadline had passed, its epoch was over,
  /// the host was in safe mode or had no room (CP-17). That says something of this question and
  /// nothing of the earlier one, whose outcome stays unknown: it settles nothing, spends no try, and the
  /// verification is asked again. The first question's own refusal, when it comes after its timeout was
  /// recorded, is read the same. A refused export stays lost (`replyRefused`). `settles` is false, but for a
  /// negative control. Its kind is its own, as it is no observation of the outcome (I10). The question is
  /// not one of those after which the VM is given up; `counts` says so, but for a negative control.
  action replyNotBegunOf(settles: bool, counts: bool): bool = all {
    a.pending == VERIFY_GUEST,
    a.unknown,
    not(w.applied),
    commit("notBegun", if (settles) notApplied(a) else { ...a, counted: a.counted and counts, notBegun: true },
      { ...g, begunQuestions: g.begunQuestions - (if (g.lastBegun) 1 else 0), lastBegun: false }),
  }
  action replyNotBegun = replyNotBegunOf(false, false)

  /// `DirectiveRefused{proof_mismatch}` for a stop, a delete, a launch or a start whose
  /// target's instance id differs from the recorded one: quarantine (ADR 0026, ADR 0038); inside
  /// quarantine it is one more refused stop. A start is refused so when its exact name is listed
  /// but unproven, or, by a data plane older than protocol 1.2, when its VM is absent (ADR 0066);
  /// the model's world has neither, so for a start this reply over-approximates the data plane.
  action replyProofRefused = all {
    Set(STOP_VM, DELETE_VM, LAUNCH_RUNNER, START_VM).contains(a.pending),
    not(w.exists and w.instance == a.instance),
    w.exists,
    commit("observation", if (a.phase == QUARANTINED) notApplied(a) else quarantine(a), g),
  }

  /// `DirectiveRefused{target_absent}` for a stop or a start whose recorded VM a complete
  /// listing shows absent: we know it was there and did not remove it, so the journal and the
  /// provider have desynced. The desync is recorded and the attempt closed (`vanish`, ADR 0066
  /// as amended 2026-11-11), never read as stopped, a stage failure or retried; inside
  /// quarantine too, since quarantine holds only a VM that is present. A delete of an absent VM
  /// is done instead (`replySucceededWith`, ADR 0053), and a re-observation on an incomplete
  /// listing concludes nothing (`listingIncomplete`).
  action replyTargetAbsent = all {
    Set(STOP_VM, START_VM).contains(a.pending),
    a.instance != NONE,
    not(w.exists),
    commit("observation", vanish(a), g),
  }

  /// `GuestRejected`: the guest failed its identity challenge (U3).
  action replyGuestRejected = all {
    a.pending == VERIFY_GUEST,
    w.running,
    commit("observation", quarantine(a), g),
  }

  /// The reply was lost (deadline): `DirectiveOutcomeUnknown`; the effect happened or not.
  action replyLostWith(fresh: int, applied: bool): bool = {
    val world = if (applied) applyEffect(a, w, fresh) else w
    all {
      not(idle(a)),
      not(a.unknown),
      not(Set(STOP_VM, DELETE_VM).contains(a.pending)) or (w.exists and w.instance == a.instance)
        or not(applied),
      commitWorld("observation", { ...a, unknown: true }, world, g),
    }
  }

  action replyLost = {
    nondet fresh = INSTANCES.oneOf()
    nondet applied = Set(true, false).oneOf()
    replyLostWith(fresh, applied)
  }

  /// The data plane executed the pending directive and its reply has not come: it may still
  /// (`replySucceeded`), or never, when the run that sent it died before it (CP-04D). The
  /// journal does not move; the guards are those of a reply. The relay's record may lag its
  /// send, so the directive need not be recorded sent.
  action effectAppliedWith(fresh: int): bool = all {
    not(idle(a)),
    not(a.notBegun),
    not(w.applied),
    not(Set(STOP_VM, DELETE_VM).contains(a.pending)) or (w.exists and w.instance == a.instance),
    not(Set(VERIFY_GUEST, LAUNCH_RUNNER, EXPORT_DIAGNOSTICS).contains(a.pending)) or w.running,
    a.pending != START_VM or w.exists,
    commitWorld("world", a, applyEffect(a, w, fresh), g),
  }

  action effectApplied = {
    nondet fresh = INSTANCES.oneOf()
    effectAppliedWith(fresh)
  }

  /// A clone of an earlier, superseded directive lands late (CP-04D): a `tart clone` left
  /// running by a killed daemon finishes after the restart's inventory found the name absent
  /// and the attempt backed off. The VM appears under the attempt's name with no reply and no
  /// record; the journal does not move. A retry the provider then finds the name taken for is
  /// answered `Unknown` (`replyLost`), never refused, and the inventory records the VM by the
  /// name (`lateCloneAdoptedByObservationTest`); found while nothing is pending, it is a VM of our
  /// name never recorded, quarantined for ownership doubt as any (`inventoryPresent`).
  action lateCloneLandsWith(fresh: int): bool = all {
    not(w.exists),
    g.clones > (if (a.pending == CLONE_VM and not(begunInTruth)) 1 else 0),
    a.instance == NONE,
    not(terminal(a)),
    commitWorld("world", a, { ...w, exists: true, instance: fresh, running: false }, g),
  }

  action lateCloneLands = {
    nondet fresh = INSTANCES.oneOf()
    lateCloneLandsWith(fresh)
  }

  /// The directives that only read the guest: asked twice, they do nothing twice (an export writes
  /// its one file again).
  pure val READS = Set(VERIFY_GUEST, EXPORT_DIAGNOSTICS)

  /// Whether the relay's sink sends the pending directive: issued, not sent yet, its outcome
  /// known or, for a read, still unknown from the time it was asked before (CP-17), and the cleanup
  /// not held (CP-04C: a delete issued before a restart and still unsent waits for the release).
  pure def canRelaySend(x: Attempt): bool = and {
    not(idle(x)),
    not(x.sent),
    not(x.unknown) or READS.contains(x.pending),
    not(x.hold),
  }

  /// The questions of the pending verification that were carried out, the last one included.
  pure def questions(x: Attempt): int = x.earlier + (if (x.counted) 1 else 0)

  /// Whether the pending read may be asked once more: an export for as long as nobody answers, a
  /// verification until `QUESTIONS` were carried out (`giveUp`).
  pure def canAskAgain(x: Attempt, kinds: Set[str]): bool = and {
    kinds.contains(x.pending),
    x.unknown,
    x.sent,
    not(x.hold),
    x.pending != VERIFY_GUEST or questions(x) < QUESTIONS,
  }

  /// `AskAgain` (CP-17): a read nobody answered is asked once more, under a new directive id. Its outcome
  /// stays unknown, so I10 holds as it stands: only the answer to the question asked last, an
  /// observation, ends it. No try of the stage is spent. One asked and not sent yet is not asked again.
  /// When it is due (P19's pace, and never before the last one's deadline) is time, which this model
  /// does not have. `kinds` is `READS`, but for a negative control.
  action askAgainOf(kinds: Set[str]): bool = all {
    canAskAgain(a, kinds),
    commitWorld("command", { ...a, sent: false, earlier: questions(a), counted: false, notBegun: false },
      { ...w, applied: false, older: false },
      {
        ...g,
        begun: false,
        lastBegun: false,
        launches: if (a.pending == LAUNCH_RUNNER) g.launches + 1 else g.launches,
        doubleIssue: g.doubleIssue or not(READS.contains(a.pending)),
      }),
  }
  action askAgain = askAgainOf(READS)

  /// `DirectiveSent`: the relay put the pending directive on the link and recorded it (CP-02);
  /// from now on its deadline runs. A held directive (safe mode, no session, not adopted, a
  /// held cleanup) is not sent, so it never reaches its timeout.
  /// The answer that a question never began may come before this record: the question counts for nothing
  /// then either; `counts` is false, but for a negative control.
  action relaySendOf(counts: bool): bool = all {
    canRelaySend(a),
    val began = a.pending == VERIFY_GUEST and not(a.notBegun)
    commit("relay", { ...a, sent: true, counted: began or (counts and a.pending == VERIFY_GUEST) },
      { ...g, begunQuestions: g.begunQuestions + (if (began) 1 else 0), lastBegun: began }),
  }
  action relaySend = relaySendOf(false)

  /// `GiveUpVerification` (CP-17, the owner's decision of 2026-12-25): a guest that answered none of
  /// `QUESTIONS` questions is waited for no longer. That is a decision about the attempt and says nothing
  /// of the guest: no outcome is recorded, and an answer that comes later is stale. The attempt retires
  /// as after a spent budget: at once, or, holding a registration (a handle a restart orphaned; no launch
  /// was ever issued), once GitHub answered its removal. The usual cleanup follows, each step with its
  /// proof. When it is due (past the last question's deadline) is time, which this model does not have.
  /// `kinds` and `least` are a verification's and `QUESTIONS`, but for the negative controls.
  pure def canGiveUp(x: Attempt, kinds: Set[str], least: int): bool = and {
    kinds.contains(x.pending),
    x.unknown,
    x.sent,
    not(x.hold),
    questions(x) >= least,
  }
  action giveUpOf(kinds: Set[str], least: int): bool = all {
    canGiveUp(a, kinds, least),
    commit("giveUp",
      retireUnanswered(a),
      {
        ...g,
        gaveUp: true,
        gaveUpWrongly: g.gaveUpWrongly or a.pending != VERIFY_GUEST or g.launches > 0
          or g.begunQuestions < QUESTIONS,
      }),
  }
  action giveUp = giveUpOf(Set(VERIFY_GUEST), QUESTIONS)

  /// Whether the saga's timer may time the pending directive out: only once it was sent.
  pure def canTimeOut(x: Attempt): bool = and { not(idle(x)), x.sent, not(x.unknown) }

  /// The sent directive's deadline passed with no answer: the saga's timer issues
  /// `RecordDirectiveTimeout` (CP-02, ADR 0034), which records `DirectiveOutcomeUnknown`; the
  /// effect happened or not, and nothing is read as success. The same transition as a lost
  /// reply, but its own stimulus (`timeout`), never an observation, so I10 states that a
  /// timeout enters `Unknown` and never leaves it, and `timeoutOnlyAfterSend` and
  /// `timeoutNeverAdvances` state what it may not do. Time is abstract here: the aggregate
  /// refuses a timeout before the deadline (`deadline_not_reached`), which the Rust tests pin.
  action directiveTimeoutWith(fresh: int, applied: bool): bool = {
    val world = if (applied) applyEffect(a, w, fresh) else w
    all {
      canTimeOut(a),
      not(Set(STOP_VM, DELETE_VM).contains(a.pending)) or (w.exists and w.instance == a.instance)
        or not(applied),
      commitWorld("timeout", { ...a, unknown: true }, world, g),
    }
  }

  action directiveTimeout = {
    nondet fresh = INSTANCES.oneOf()
    nondet applied = Set(true, false).oneOf()
    directiveTimeoutWith(fresh, applied)
  }

  /// `RunnerLaunchUnknown`: the launcher may have taken the JIT config; it is presumed leaked
  /// and never launched again (I22).
  action replyLaunchUnknown = all {
    a.pending == LAUNCH_RUNNER,
    commit("observation",
      { ...a, pending: NO_DIRECTIVE, unknown: false,
        jit: if (a.jit == "issued") "taken" else a.jit, jitLeaked: true },
      { ...g, leaked: true }),
  }

  /// The directives the data plane looks up their target's home for, which it leaves alone when it cannot
  /// see it, and whose try a listing gives back then (CP-35). A verification so answered is no question of
  /// those after which the VM is given up, and is asked again (`askAgain`), which spends no try. A launch is
  /// refused, as before.
  pure val LOOKS = Set(CLONE_VM, START_VM, STOP_VM, DELETE_VM)

  /// The data plane begins the effect, and no more is known: it fails, or is cut off (CP-35).
  action effectBegins = all {
    LOOKS.contains(a.pending),
    not(a.notBegun),
    not(g.begun),
    commit("world", a, { ...g, begun: true }),
  }

  /// `OutcomeUnknown{not_begun}` (CP-35): the data plane could not see the home of the directive's target, and
  /// did nothing. It says so only of a directive no other session can have had: one of this run, not begun in
  /// this session. Of any other it answers `Unknown` alone (`listingIncomplete`). The rule is
  /// `certain`, but for a negative control, which believes the first delivery it sees.
  action replyHomeUnseenOf(certain: bool): bool = all {
    LOOKS.union(Set(VERIFY_GUEST)).contains(a.pending),
    // the outcome may be unknown already: its time ran out before this answer, or, for a verification asked
    // again, by the question before
    not(a.unknown) or not(a.notBegun),
    if (certain) not(w.older) and not(begunInTruth) else w.older or not(begunInTruth),
    if (a.pending == VERIFY_GUEST)
      commit("incomplete", { ...a, unknown: true, counted: false, notBegun: true },
        { ...g, begunQuestions: g.begunQuestions - (if (g.lastBegun) 1 else 0), lastBegun: false })
    else
      commit("incomplete", { ...a, unknown: true, notBegun: true }, g),
  }
  action replyHomeUnseen = replyHomeUnseenOf(true)

  val begunInTruth = g.begun or w.applied

  /// The ghost counts after a listing left the attempt as `after`: one less when it ended a directive
  /// that never began.
  def uncounted(after: Attempt): Ghost =
    if (a.notBegun and not(begunInTruth) and after == observedNotApplied(a))
      { ...g, effects: g.effects - 1,
        clones: if (a.pending == CLONE_VM) g.clones - 1 else g.clones }
    else g

  // ---- inventory and other observations ---------------------------------------------------

  /// A complete inventory lists the VM (name, instance id, running).
  action inventoryPresent = {
    val x = a
    val result =
      if (x.instance != NONE and w.instance != x.instance) quarantine(x)
      else if (x.unknown and x.pending == CLONE_VM)
        { ...x, phase: BOOTING, instance: w.instance, pending: NO_DIRECTIVE, unknown: false,
          tries: 0 }
      else if (x.unknown and x.pending == START_VM)
        if (w.running)
          { ...x, phase: VERIFYING, vmRunning: true, pending: NO_DIRECTIVE, unknown: false,
            tries: 0 }
        else observedNotApplied(x)
      // a stop the listing shows took effect is a stop that succeeded: `VmStopped`, as its
      // success reply records, so the next cleanup directive has its own budget (VER-01F)
      else if (x.unknown and x.pending == STOP_VM)
        if (w.running) observedNotApplied(x)
        else { ...x, vmRunning: false, pending: NO_DIRECTIVE, unknown: false, tries: 0 }
      else if (x.unknown and x.pending == DELETE_VM) observedNotApplied(x)
      else if (x.instance == NONE and idle(x) and not(terminal(x)) and x.phase != QUARANTINED)
        // a VM of our exact name that we never recorded cloning
        quarantine(x)
      else x
    all {
      w.exists,
      not(terminal(a)),
      commit("observation", result,
        { ...(if (a.unknown and a.pending == STOP_VM and w.instance == a.instance and not(w.running))
            { ...g, effects: 0 } else uncounted(result)), providerInstances:
            if (a.unknown and a.pending == CLONE_VM) g.providerInstances.union(Set(w.instance))
            else g.providerInstances }),
    }
  }

  /// A complete inventory does not list the VM (`absentFrom`).
  action inventoryAbsent = all {
    not(w.exists),
    not(terminal(a)),
    commit("observation", absentFrom(a), uncounted(absentFrom(a))),
  }

  /// An incomplete listing (I25): the inventory's `InventoryIncomplete`, or the data plane's
  /// `Unknown{listing_incomplete}` for a directive whose re-observation it is (a clone, start,
  /// stop or delete; the data plane touches nothing then). Nothing is concluded from it, least
  /// of all an absence: the inventory's is never routed to the attempt, and an answer makes the
  /// pending outcome Unknown, never vanished, lost or deleted (`noAbsenceFromIncomplete`).
  action listingIncomplete = all {
    not(terminal(a)),
    commit("incomplete", incompleteFrom(a), g),
  }

  // ---- the listing's race: a VM gone between `tart list` and its `tart get` (DP-10) -------

  /// The listing showed the VM, someone removed it before the data plane described it, and
  /// Tart's `get` answered that it does not exist (DP-10; ADR 0053's note of 2026-12-21, the
  /// owner's decision 1a). That answer is an observation of the world at that moment, not a
  /// failure: the VM is left out of a listing that stays complete, and its absence is read as
  /// `inventoryAbsent` reads it, in the same step as the removal (`absenceIsObserved`).
  action vmVanishedBeforeGet = all {
    w.exists,
    not(terminal(a)),
    commitWorld("observation", absentFrom(a),
      { ...w, exists: false, instance: NONE, running: false },
      uncounted(absentFrom(a))),
  }

  /// The listing showed the VM and its `tart get` failed any other way (a deadline, a lost
  /// process, output that does not parse, an exit or a text Tart does not give for a missing
  /// VM): the whole listing is incomplete (I25) and concludes nothing, as `listingIncomplete`,
  /// whether or not the VM went meanwhile (`removed`).
  action getFailedWith(removed: bool): bool = all {
    w.exists,
    not(terminal(a)),
    commitWorld("incomplete", incompleteFrom(a),
      if (removed) { ...w, exists: false, instance: NONE, running: false } else w, g),
  }

  action getFailed = {
    nondet removed = Set(true, false).oneOf()
    getFailedWith(removed)
  }

  /// DP-10's negative control, in no relation: a classifier that reads every failed `tart get`
  /// as the VM's absence. The listing was not observed in full (`incomplete`), and the attempt
  /// is closed as vanished all the same, whether the VM is still there (`removed` false: a get
  /// that timed out) or went meanwhile. `getFailureReadAsAbsentIsFlaggedTest` shows
  /// `noAbsenceFromIncomplete` and `absenceIsObserved` reject it.
  action getFailureReadAsAbsentWith(removed: bool): bool = all {
    w.exists,
    not(terminal(a)),
    commitWorld("incomplete", absentFrom(a),
      if (removed) { ...w, exists: false, instance: NONE, running: false } else w, g),
  }

  /// A verification that nobody answered (CP-17).
  pure def verificationUnanswered(x: Attempt): bool = x.pending == VERIFY_GUEST and x.unknown

  /// What the attempt makes of its VM seen stopped, not by our directive (`VmObservedStopped`): a
  /// serving attempt is retired, and so is one whose verification nobody answered, as the guest of a
  /// stopped VM never will: the observation makes the question pointless. With any other directive
  /// pending, or an answer that may still come, the fact is only recorded. `early` is the negative
  /// control: it does not wait for that answer.
  pure def seenStoppedBy(early: bool, x: Attempt): Attempt =
    val stopped = { ...x, vmRunning: false }
    if ((idle(x) or verificationUnanswered(x) or (early and x.pending == VERIFY_GUEST))
      and Set(VERIFYING, PREPARED, ACTIVATING, LISTENING, BUSY).contains(x.phase))
      retire(stopped)
    else stopped

  pure def seenStopped(x: Attempt): Attempt = seenStoppedBy(false, x)

  /// The VM stops, not by our directive, and the provider reports it.
  action vmObservedStoppedBy(early: bool): bool = {
    val seen = seenStoppedBy(early, a)
    all {
      w.running,
      not(terminal(a)),
      commitWorld("observation", seen, { ...w, running: false }, {
        ...g,
        stopCutAnAnswerOff: g.stopCutAnAnswerOff
          or (not(idle(a)) and not(a.unknown) and idle(seen)),
      }),
    }
  }
  action vmObservedStopped = vmObservedStoppedBy(false)

  /// A complete listing shows our VM stopped while its verification is unanswered: it stopped before the
  /// outcome was unknown, so its stop was only recorded then, or no report of it came.
  action stoppedVmListed = all {
    verificationUnanswered(a),
    w.exists,
    w.instance == a.instance,
    not(w.running),
    commit("observation", seenStopped(a), g),
  }

  /// `RunnerExited{code}`: the runner process ended. An exit under an unanswered launch settles it:
  /// a runner that ended was started, so the launch is recorded as taken before the exit (CP-17), by an
  /// observation. Inside quarantine it is only recorded:
  /// an exited runner takes no job, so the stop no longer waits for its deregistration. Inside
  /// quarantine it is accepted whatever the JIT, as `decide` accepts it (DEC-06F): the
  /// observation is a fact, and with no JIT issued it changes nothing the stop reads.
  action runnerExited = all {
    Set(LISTENING, BUSY).contains(a.phase) or (a.phase == ACTIVATING and a.jit == "taken")
      or launchUnanswered(a) or a.phase == QUARANTINED,
    not(a.runnerExited),
    commit("observation",
      {
        ...a,
        phase: if (a.phase == QUARANTINED) QUARANTINED else FINISHED,
        runnerExited: true,
        jit: if (launchUnanswered(a) and a.jit == "issued") "taken" else a.jit,
        pending: if (launchUnanswered(a)) NO_DIRECTIVE else a.pending,
        unknown: a.unknown and not(launchUnanswered(a)),
      },
      g),
  }

  // ---- the world changes on its own ---------------------------------------------------------

  /// Someone deletes the VM behind our back, or replaces it with another of the same name.
  action vmReplacedOrRemovedWith(other: int, removed: bool): bool = {
    all {
      w.exists,
      commitWorld("world", a,
        if (removed) { ...w, exists: false, instance: NONE, running: false }
        else { ...w, instance: other },
        g),
    }
  }

  action vmReplacedOrRemoved = {
    nondet other = INSTANCES.oneOf()
    nondet removed = Set(true, false).oneOf()
    vmReplacedOrRemovedWith(other, removed)
  }

  // ---- commands -----------------------------------------------------------------------------

  /// `BeginActivation{grant_ref}` after the Host's grant (P9).
  action beginActivation = all {
    canBeginActivation(a),
    commit("command", { ...a, phase: ACTIVATING, granted: true, tries: 0 },
      { ...g, servedAfterDone: g.servedAfterDone or g.done }),
  }

  /// `RecordJitHandle`: needs the grant and a fresh verification in the current epoch (I22).
  action recordJitHandle = all {
    canRecordJitHandle(a),
    commit("command", { ...a, jit: "issued" },
      { ...g, illegalMint: g.illegalMint or not(a.granted) or a.freshEpoch != a.epoch }),
  }

  /// `BindJob{request_id}`: GitHub bound a job to the runner (Listening → Busy).
  action bindJobWith(job: int): bool = {
    all {
      canBindJob(a),
      commit("command", { ...a, phase: BUSY, job: job, retireRequested: false },
        { ...g, jobsBound: g.jobsBound.union(Set(job)),
          servedAfterDone: g.servedAfterDone or g.done }),
    }
  }

  action bindJob = {
    nondet job = JOBS.oneOf()
    bindJobWith(job)
  }

  /// `RequestRetirement{reason}`: a registered runner waits for its deregistration (I21),
  /// whether activating, listening or backing off from a failed fresh verification (KER-04G:
  /// Backoff retired at once and skipped the deregistration). A runner that exited before any
  /// job was bound waits too (GH-12): it took no job, so GitHub, which removes an ephemeral
  /// runner only with its job, may still list it, registered and offline.
  action requestRetirement = all {
    canRequestRetirement(a),
    if (a.pending == VERIFY_GUEST) dropVerification
    else commit("command", if (retirementWaits(a)) { ...a, retireRequested: true } else retire(a), g),
  }

  /// The retirement of an attempt whose verification never began. `Unknown` ends with it by a command, as
  /// there is nothing to know (`onlyAnUnaskedVerificationIsDropped`).
  action dropVerification: bool =
    commit("unasked", retireUnanswered(a),
      { ...g, droppedAQuestion: g.droppedAQuestion or a.pending != VERIFY_GUEST or g.begunQuestions > 0 })

  /// GitHub reports the runner's job completed (`JobCompleted`, recorded on the registration):
  /// the attempt's stream does not move. It may come before or after the runner's exit, or never.
  /// A job shorter than the long-poll hold may have its start and its end read only after the
  /// exit; the attempt, finished, binds no job then (`canBindJob`), and the completion is
  /// recorded with none bound.
  action jobCompletes = all {
    a.job != NONE or a.runnerExited,
    not(w.jobOver),
    commitWorld("world", a, { ...w, jobOver: true }, g),
  }

  /// GitHub holds the attempt's runner no more (`RegistrationDeregistered`): a presumed leaked
  /// runner removed by its id (P13), or a retirement's removal whose attempt then bound a job
  /// read late. The attempt's stream does not move.
  action runnerDeregistered = all {
    a.jit != "none",
    not(w.runnerGone),
    commitWorld("world", a, { ...w, runnerGone: true }, g),
  }

  /// `RequestRetirement{job_done}` once the job is known over (GH-12): a finished attempt that
  /// bound its job retires at once (GitHub removed the ephemeral runner with its job); a busy
  /// one, whose runner may still live in the VM, waits for its deregistration first (I21, P11).
  /// So does a finished one that bound none: its stream shows no job, so it takes no other word
  /// than the removal's answer (`exitWithoutJobDeregisteredFirst`). The grace G and the probe
  /// before it are the policy's (`registration.qnt`'s `retireOnProbe`).
  action retireJobDone = all {
    canRetireJobDone(a, w),
    commit("command",
      if (a.phase == BUSY or retirementWaits(a)) { ...a, retireRequested: true } else retire(a),
      g),
  }

  /// `RequestRetirement{guest_died}` for a runner that exited under a job whose completion
  /// never came (GH-12): GitHub may still list it, so its removal by id comes first.
  action retireExitedMidJob = all {
    canRetireExitedMidJob(a, w.jobOver),
    commit("command", { ...a, retireRequested: true }, g),
  }

  /// Whether P11 has a deregistration of this attempt to answer: a retirement's, or a
  /// quarantine stop's (ADR 0076).
  pure def awaitsDeregistration(x: Attempt): bool =
    x.retireRequested or (x.phase == QUARANTINED and x.dereg == "requested")

  /// `ConfirmRetirement` after the registration was deregistered. The request outlives the
  /// phase it was made in: a failed fresh verification backs off, a runner that exits finishes,
  /// and the deregistration still ends in a confirmation there (VER-01F). A lost VM ends the
  /// attempt instead: it is terminal, and nothing is confirmed after it. Inside quarantine the
  /// confirmation lets the quarantine stop go ahead and retires nothing (ADR 0076).
  action confirmRetirement = all {
    idle(a),
    awaitsDeregistration(a),
    not(terminal(a)),
    commit("command",
      if (a.phase == QUARANTINED) { ...a, dereg: "confirmed" } else retire(a),
      { ...g, deregistered: true }),
  }

  /// GitHub answered the removal of the runner of an unanswered launch: it holds that runner no more
  /// (CP-17; ADR 0025 names GitHub's runner state among the observations). The retirement that waited
  /// for it goes on, and the launch is pending no longer. Whether it started a runner stays unknown:
  /// nothing records it as failed or done. Until this answer nothing stops the VM, and a runner that
  /// runs a job is never gone: GitHub refuses its removal (`registration.qnt`).
  action removalAnswered = all {
    launchUnanswered(a),
    a.retireRequested,
    w.runnerGone,
    commit("observation", retire(a), { ...g, deregistered: true }),
  }

  /// `WithdrawRetirement` after GitHub answered 422 (busy). Inside quarantine a job runs on the
  /// runner: the VM is not stopped (ADR 0076), until the runner is seen exiting. An unanswered launch
  /// stays pending: the busy answer says a runner runs, and it is asked for again (CP-17).
  action withdrawRetirement = all {
    idle(a) or launchUnanswered(a),
    awaitsDeregistration(a),
    not(terminal(a)),
    commit("command",
      if (a.phase == QUARANTINED) { ...a, dereg: "busy" } else { ...a, retireRequested: false },
      g),
  }

  /// `Quarantine{reason}` by a policy (identity doubt after delivery, redaction, ...).
  action quarantineCommand = all {
    canQuarantine(a),
    commit("command", quarantine(a), g),
  }

  /// `Adopt{inventory_ref}` under a new run epoch (restart): the broker is empty by
  /// construction, so a handle issued and not taken is orphaned and presumed leaked, even with
  /// its launch in flight (the launcher may have taken it); a late launch reply is still
  /// recorded, but that runner never gets a job. A verification from the old epoch is no
  /// longer fresh. Adoption is allowed with a directive pending, and moves no phase.
  ///
  /// A directive the relay sent under the older run (`sent`) and that is still in flight is
  /// `Unknown` from the adoption on (CP-04D): the run that sent it is gone, its answer would be
  /// stale, and the relay's checkpoint passed it, so nothing sends it again; only the inventory
  /// resolves it (`inventoryPresent`, `inventoryAbsent`), at recovery rather than at its
  /// deadline, as `recovery.qnt` reads every pending outcome after a restart. It *enters*
  /// `Unknown`, so I10 is kept. A directive issued and not sent is still held by the relay,
  /// which sends it under the new epoch once the attempt is adopted (`relaySend`): it stays in
  /// flight, and a data plane that executed it before the restart answers the new send by
  /// re-observing the name (ADR 0042, Decision 4).
  action adopt = all {
    not(terminal(a)),
    a.epoch < 3,
    commitWorld("command", adopted(a), { ...w, older: not(idle(a)) },
      { ...g, leaked: g.leaked or a.jit == "issued" }),
  }

  /// `HoldCleanup` (CP-04C): start-up read a pending delete of a VM whose runner GitHub shows
  /// active (plan §10, "Deleting | present | active"; `recovery.qnt`'s SUSPEND sets `hold`) and
  /// holds the cleanup before it adopts the attempt, so the relay never sends an unsent delete in
  /// between. It moves nothing else: a directive pending stays as it is (a delete the older run
  /// sent is made `Unknown` by the adoption and read by the inventory; one issued and unsent is
  /// the relay's, which holds it), so I10 is kept. A directive already sent is out of its reach.
  action holdCleanup = all {
    canHoldCleanup(a),
    commit("command", { ...a, hold: true, heldBeforeAdoption: true }, g),
  }

  /// `ReleaseCleanup` (CP-04C): GitHub reports the runner offline or gone; the cleanup resumes
  /// where the journal stands (an unsent delete is sent, a delete read not applied is issued
  /// again). An unreadable GitHub never releases it (`recovery.qnt`, CP-04H).
  action releaseCleanup = all {
    canReleaseCleanup(a),
    commit("command", { ...a, hold: false }, g),
  }

  /// `ResolveQuarantine` by an operator: delete with proof (the data plane re-checks it).
  action resolveQuarantine = all {
    a.phase == QUARANTINED,
    idle(a),
    a.instance != NONE,
    commit("command", retire(a), { ...g, operatorResolved: true }),
  }

  /// `Close` once the VM is deleted or lost.
  action close = all {
    Set(DELETED, LOST).contains(a.phase),
    commit("command", { ...a, phase: CLOSED }, g),
  }

  // ---- a home given up (OPS-01C) ------------------------------------------------------------

  /// `Abandon`: recovery, after the operator gave up a home (`install --replace --leave-vms`),
  /// for an attempt whose VM no remaining home lists (`recovery.qnt`'s ABANDON). The attempt is
  /// lost, its slot released, and whatever was pending is dropped unanswered: I10's one
  /// exception. Its VM, if any, stays where it is, and no directive names it again. A
  /// reservation has no VM to give up and goes on.
  action abandon = all {
    a.phase != RESERVED,
    not(terminal(a)),
    commit("abandonment",
      { ...a, phase: LOST, vmRunning: false, pending: NO_DIRECTIVE, unknown: false,
        abandoned: true, dereg: "none" },
      g),
  }

  // ---- the relation -------------------------------------------------------------------------

  action step = any {
    issueNext,
    replySucceeded,
    replyRefused,
    replyNotBegun,
    replyProofRefused,
    replyTargetAbsent,
    replyGuestRejected,
    replyLost,
    replyHomeUnseen,
    effectBegins,
    effectApplied,
    lateCloneLands,
    relaySend,
    directiveTimeout,
    askAgain,
    giveUp,
    replyLaunchUnknown,
    inventoryPresent,
    inventoryAbsent,
    listingIncomplete,
    vmVanishedBeforeGet,
    getFailed,
    vmObservedStopped,
    stoppedVmListed,
    runnerExited,
    vmReplacedOrRemoved,
    beginActivation,
    recordJitHandle,
    bindJob,
    jobCompletes,
    runnerDeregistered,
    requestRetirement,
    retireJobDone,
    retireExitedMidJob,
    confirmRetirement,
    removalAnswered,
    withdrawRetirement,
    quarantineCommand,
    adopt,
    holdCleanup,
    releaseCleanup,
    resolveQuarantine,
    close,
    abandon,
  }

  /// The serving path, biased towards a job: the stimuli that move an attempt through
  /// activation, binding and reclamation, with lost replies and their resolution by inventory,
  /// restarts and a dying guest, but no policy retirement before the job ends and no
  /// interference with the provider. Random simulation of `step` rarely strings fifteen
  /// stimuli of the happy path together; this relation reaches Busy, Finished and Closed.
  action serveStep = any {
    issueNext,
    replySucceeded,
    replyLost,
    effectApplied,
    relaySend,
    directiveTimeout,
    askAgain,
    replyLaunchUnknown,
    inventoryPresent,
    inventoryAbsent,
    vmObservedStopped,
    stoppedVmListed,
    runnerExited,
    beginActivation,
    recordJitHandle,
    bindJob,
    jobCompletes,
    runnerDeregistered,
    all { Set(FINISHED, ACTIVATING).contains(a.phase), requestRetirement },
    retireJobDone,
    retireExitedMidJob,
    confirmRetirement,
    removalAnswered,
    withdrawRetirement,
    adopt,
    close,
  }

  /// The whole preparation at once (clone, boot and verification all answered), from
  /// `Reserved`, optionally followed by the grant and the fresh verification of activation: a
  /// shortcut for `activationStep` only, so a bounded check spends its depth on activation,
  /// restarts, refusals and quarantine instead of on the preparation `step` and `serveStep`
  /// already cover. It records what those stimuli record.
  action prepareAtOnceWith(instance: int, activated: bool): bool = all {
    a.phase == RESERVED,
    idle(a),
    not(w.exists),
    commitWorld("observation",
      {
        ...a,
        phase: if (activated) ACTIVATING else PREPARED,
        instance: instance,
        vmRunning: true,
        tries: 0,
        granted: activated,
        freshEpoch: if (activated) a.epoch else NONE,
      },
      { ...w, exists: true, instance: instance, running: true, applied: true },
      {
        ...g,
        cloneTargets: g.cloneTargets.union(Set((a.name, a.generation))),
        clones: g.clones + 1,
        providerInstances: g.providerInstances.union(Set(instance)),
      }),
  }

  action prepareAtOnce = {
    nondet instance = INSTANCES.oneOf()
    nondet activated = Set(true, false).oneOf()
    prepareAtOnceWith(instance, activated)
  }

  /// Activation under stress: after a preparation (and possibly the grant and fresh
  /// verification) done at once, the JIT handle, the launch and the job meet restarts, lost
  /// replies, launch outcomes, refused proofs, a replaced VM, quarantine and retirement. This
  /// is where a restart with a launch in flight once let a presumed-leaked runner get a job
  /// (`adoptDuringLaunchNeverServesTest`); `step` needed more depth than Apalache reaches to
  /// find it.
  action activationStep = any {
    prepareAtOnce,
    issueNext,
    replySucceeded,
    replyRefused,
    replyNotBegun,
    replyProofRefused,
    replyTargetAbsent,
    replyLost,
    relaySend,
    directiveTimeout,
    askAgain,
    replyLaunchUnknown,
    inventoryPresent,
    listingIncomplete,
    vmReplacedOrRemoved,
    beginActivation,
    recordJitHandle,
    bindJob,
    jobCompletes,
    runnerDeregistered,
    requestRetirement,
    retireJobDone,
    confirmRetirement,
    removalAnswered,
    quarantineCommand,
    adopt,
  }

  /// A verification asked twice and unanswered, at once from `Reserved`: the first one, or the fresh
  /// one of an activation, which may hold a handle a restart orphaned. A shortcut for `giveUpStep`
  /// only, as `prepareAtOnce` is for `activationStep`: the stimuli before it are twelve or more.
  action unansweredAtOnceWith(activated: bool, orphaned: bool): bool = all {
    a.phase == RESERVED,
    idle(a),
    not(w.exists),
    activated or not(orphaned),
    commitWorld("command",
      {
        ...a,
        phase: if (activated) ACTIVATING else VERIFYING,
        instance: 1,
        vmRunning: true,
        tries: 1,
        granted: activated,
        epoch: if (orphaned) a.epoch + 1 else a.epoch,
        freshEpoch: if (orphaned) a.epoch else NONE,
        jit: if (orphaned) "orphaned" else "none",
        jitLeaked: orphaned,
        pending: VERIFY_GUEST,
        unknown: true,
        sent: true,
        earlier: 1,
        counted: true,
        notBegun: false,
      },
      { ...w, exists: true, instance: 1, running: true, applied: false },
      {
        ...g,
        cloneTargets: g.cloneTargets.union(Set((a.name, a.generation))),
        clones: g.clones + 1,
        providerInstances: g.providerInstances.union(Set(1)),
        leaked: orphaned,
        effects: 1,
        begunQuestions: 2,
        lastBegun: true,
      }),
  }

  action unansweredAtOnce = {
    nondet activated = Set(true, false).oneOf()
    nondet orphaned = Set(true, false).oneOf()
    unansweredAtOnceWith(activated, orphaned)
  }

  /// A verification near its last question: whatever may answer it, stop the VM, replace it or restart
  /// the daemon before and after it is given up (CP-17). No other relation gets that far within
  /// Apalache's depth.
  action giveUpStep = any {
    unansweredAtOnce,
    issueNext,
    replySucceeded,
    replyRefused,
    replyNotBegun,
    replyProofRefused,
    replyGuestRejected,
    replyLost,
    relaySend,
    directiveTimeout,
    askAgain,
    giveUp,
    inventoryPresent,
    inventoryAbsent,
    vmObservedStopped,
    stoppedVmListed,
    vmReplacedOrRemoved,
    recordJitHandle,
    runnerDeregistered,
    requestRetirement,
    confirmRetirement,
    withdrawRetirement,
    adopt,
  }

  // ---- invariants ---------------------------------------------------------------------------

  /// I06: a completed attempt never serves a new job, and a retired one never activates.
  val i06CompletedNeverServesAgain = not(g.servedAfterDone)

  /// busyNeverWarm: no path from Listening, Busy or Finished back to Prepared.
  val busyNeverWarm = g.served implies a.phase != PREPARED

  /// I10: `Unknown` leaves only on an observation: no command, no saga step, no timeout, and no refusal
  /// of a verification that never began. One decision stops the waiting without an answer: a verification
  /// is given up (`giveUp`, the owner's decision), which claims none (`givenUpOnlyUnanswered`). And one of
  /// which no question ever began has no outcome to wait for (`onlyAnUnaskedVerificationIsDropped`). A home
  /// given up (`abandon`) drops its attempts' outcomes unanswered too.
  val i10UnknownLeavesOnlyOnObservation = (g.prevUnknown and not(a.unknown))
    implies Set("observation", "giveUp", "unasked", "abandonment").contains(g.lastKind)

  /// CP-17: only a verification is given up, before any launch, and only after `QUESTIONS` questions that
  /// began and nobody answered; and what it leaves is a retirement, never a verified guest: no launch
  /// follows it.
  val givenUpOnlyUnanswered = and {
    not(g.gaveUpWrongly),
    not(g.launchedAfterGivingUp),
    g.lastKind == "giveUp" implies (a.phase == RETIRING or (a.phase == BACKOFF and a.retireRequested)),
  }

  /// CP-17: a VM seen stopped retires no attempt while the answer to its directive may still come.
  val aStopWaitsForTheAnswer = not(g.stopCutAnAnswerOff)

  /// CP-02: a directive times out only after the relay sent it; one held unsent has a known
  /// outcome (nothing happened) and never becomes `Unknown` by its deadline.
  val timeoutOnlyAfterSend = g.lastKind == "timeout" implies g.prevSent

  /// CP-02: a timeout never moves the lifecycle; it only makes the pending outcome `Unknown`.
  val timeoutNeverAdvances =
    g.lastKind == "timeout" implies (a.phase == g.prevPhase and a.unknown)

  /// I13: at most one in-flight directive per target (a read nobody answered may be replaced by the
  /// same read: `askAgain`), every clone is of the one (name, generation), so the provider's names
  /// keep it to one VM, and the clones are bounded by the stage's retry budget. One that never began
  /// is no clone (CP-35).
  val i13NoDuplicateClones = and {
    not(g.doubleIssue),
    g.cloneTargets.size() <= 1,
    g.clones <= BUDGET,
  }

  /// I14: one VM serves at most one job.
  val i14OneJob = g.jobsBound.size() <= 1

  /// I22 (attempt half): a JIT handle only after the grant and a fresh verification in the
  /// current epoch; delivered at most once; once presumed leaked, no job is ever bound.
  val i22JitMintedOnceAfterGrantAndVerification = and {
    not(g.illegalMint),
    g.launches <= 1,
    g.leaked implies g.jobsBound.size() == 0,
  }

  /// I30: ownership fields come from the control plane and the provider, never from the guest.
  val i30GuestNeverDecidesOwnership =
    a.instance == NONE or g.providerInstances.contains(a.instance)

  /// quarantineTerminal: automation never takes an attempt out of quarantine; only an operator
  /// resolution or an observed absence does (a recorded VM's absence is a vanish, DEC-07).
  val quarantineTerminal =
    (g.quarantined and not(g.operatorResolved)) implies Set(QUARANTINED, LOST, CLOSED).contains(a.phase)

  /// quarantineNeverAutoDeleted: no delete directive while quarantined and unresolved (I28).
  val quarantineNeverAutoDeleted = not(g.autoDelete)

  /// mismatchStaysQuarantined (DEC-07, (i)): while a VM is present under the attempt's name with
  /// another instance id than the recorded one, a quarantined attempt stays quarantined until
  /// an operator resolves it. Quarantine is for a VM that is there and does not match the
  /// record; only its absence (a vanish) or the operator ends it.
  val mismatchStaysQuarantined =
    (and {
      g.quarantined,
      not(g.operatorResolved),
      w.exists,
      a.instance != NONE,
      w.instance != a.instance,
      not(a.abandoned),
    }) implies a.phase == QUARANTINED

  /// vanishedClosedForGood (DEC-07, (ii)): a VM the attempt recorded and did not delete, found
  /// absent from a complete listing, is a recorded desync (`vanished`), and the attempt is
  /// closed for good: lost, then closed, with no directive issued and no phase entered after
  /// it, and the record never cleared. A recorded VM's absence is never a silent loss, and a
  /// VM never recorded never vanishes.
  val vanishedClosedForGood = and {
    a.vanished implies (Set(LOST, CLOSED).contains(a.phase) and a.instance != NONE),
    g.vanishedEver implies a.vanished,
    not(g.actedAfterVanish),
    (a.phase == LOST and a.instance != NONE) implies (a.vanished or a.abandoned),
  }

  /// noAbsenceFromIncomplete (DEC-07, (iii); I25): an incomplete listing moves no phase and
  /// records no vanish; at most it makes a pending outcome Unknown.
  val noAbsenceFromIncomplete = not(g.concludedFromIncomplete)

  /// absenceIsObserved (DP-10, I25): the step that records a vanish leaves no VM under the
  /// name: an absence is read only where it was observed (a complete listing without the VM,
  /// a re-observation's `target_absent`, or Tart's own answer that a VM it had just listed does
  /// not exist), never from a get that failed any other way while the VM is still there.
  val absenceIsObserved =
    (a.vanished and a.phase == LOST and g.prevPhase != LOST) implies not(w.exists)

  /// deletionIsObserved (DP-10, ADR 0053): the step that records a recorded VM deleted leaves
  /// no VM under the name. A delete's success reply removes the world's VM in the same step, and
  /// a complete listing without it reads an absence that is there, so a recorded VM is `Deleted`
  /// only once it is gone; never from a get that failed while the VM is still there. A retirement
  /// with no VM recorded ends `Deleted` at once (`retire`) and is outside it: a late clone it never
  /// knew of may still exist under the name (`lateCloneRefusedRetiresTest`).
  ///
  /// Both invariants trust the world: `w.exists` is the provider's ground truth, and every
  /// observation in the model is a true one. A lying `get` (Tart answering "does not exist" for
  /// a VM it holds) cannot be expressed here; the guard against one is outside the model: the
  /// adapter reads absence only from Tart's exact missing-VM answer (`parse::is_missing_vm`),
  /// and HW-01 is to confirm that answer on real Tart (pending, owner-gated).
  val deletionIsObserved =
    (a.phase == DELETED and g.prevPhase != DELETED and a.instance != NONE) implies not(w.exists)

  /// retryKeepsNameAndGeneration: every clone, first or retried, targets the name and slot
  /// generation fixed at start.
  val retryKeepsNameAndGeneration =
    g.cloneTargets.forall(t => t == (a.name, a.generation))

  /// I21 (attempt half, KER-04G): deregister before stop. While a runner of the attempt's
  /// registration may be registered and idle in the VM (a launch was sent and not refused, and
  /// the runner was not seen exiting), the attempt retires with its VM running, which commits
  /// to stopping it, only after P11 had the deregistration's answer (`ConfirmRetirement`);
  /// `registration.qnt`'s `deregisterBeforeStop` states when that answer may confirm.
  /// The automatic stop of a quarantined VM (KER-04F) is inside it too since ADR 0076: issued
  /// while such a runner may be registered and idle in the VM, it waits for the same answer.
  /// An operator's resolution ends the protection: it retires the attempt on the operator's
  /// word (ADR 0025).
  val i21DeregisterBeforeStop = not(g.stopBeforeDeregister)

  /// I21 (GH-12), busyRetiredOnlyOnceJobOver: a busy attempt has a retirement waiting only once
  /// GitHub reported its job completed; until then its runner is left to its job. That is the
  /// rule for every runner GitHub still holds; one it holds no more runs no job, and is the only
  /// other evidence taken.
  val busyRetiredOnlyOnceJobOver = and {
    (a.phase == BUSY and a.retireRequested and not(w.runnerGone)) implies w.jobOver,
    (a.phase == BUSY and a.retireRequested) implies jobKnownOver(w),
  }

  /// I14, I21 (GH-12), jobNeverStoppedUnderItsRunner: an attempt whose runner was not seen
  /// exiting retires with its VM running, which commits to stopping it, only once its bound job
  /// is known over. An operator's resolution ends the protection (ADR 0025).
  val jobNeverStoppedUnderItsRunner =
    (and {
      a.phase == RETIRING,
      a.vmRunning,
      a.job != NONE,
      not(a.runnerExited),
      not(g.operatorResolved),
    }) implies jobKnownOver(w)

  /// I20, I21 (GH-12), exitWithoutJobDeregisteredFirst: an attempt whose runner exited with no
  /// job bound retires with its VM running only after P11 had the deregistration's answer: if the
  /// runner took no job, GitHub may still list it, registered and offline, and nothing else
  /// removes it by its id once the VM is gone but the reaper's daily listing.
  val exitWithoutJobDeregisteredFirst =
    (and {
      a.phase == RETIRING,
      a.vmRunning,
      a.runnerExited,
      a.job == NONE,
      a.jit != "none",
      not(g.operatorResolved),
    }) implies g.deregistered

  /// heldCleanupIssuesAndSendsNothing (CP-04C; plan §10, "Deleting | present | active"): while
  /// the cleanup is held, the saga issues no directive and the relay sends none, so no delete
  /// (and no stop) reaches a VM whose runner GitHub shows active until the release.
  val heldCleanupIssuesAndSendsNothing = not(g.actedWhileHeld)

  /// CP-35: a directive costs a try exactly when its effect was begun, or nobody can say that it was not:
  /// what never began costs none, so `delete_refused_repeatedly` and `stage_failed` rest on as many effects as
  /// the budget has tries, and an effect that did run is never retried for free.
  val aTryIsAnEffect = a.tries == g.effects

  /// CP-35: a retirement drops a verification only when none of its questions was carried out.
  val onlyAnUnaskedVerificationIsDropped = not(g.droppedAQuestion)

  /// abandonedStaysGivenUp (OPS-01C): an attempt given up is lost, then closed, with nothing
  /// pending: no directive, so no delete, reaches its VM again.
  val abandonedStaysGivenUp =
    a.abandoned implies (Set(LOST, CLOSED).contains(a.phase) and idle(a))

  // Every invariant of the model, so a new one cannot be left out of a stage.
  val allInvariants = and {
    aTryIsAnEffect,
    onlyAnUnaskedVerificationIsDropped,
    i06CompletedNeverServesAgain,
    busyNeverWarm,
    i10UnknownLeavesOnlyOnObservation,
    givenUpOnlyUnanswered,
    aStopWaitsForTheAnswer,
    timeoutOnlyAfterSend,
    timeoutNeverAdvances,
    i13NoDuplicateClones,
    i14OneJob,
    i21DeregisterBeforeStop,
    busyRetiredOnlyOnceJobOver,
    jobNeverStoppedUnderItsRunner,
    exitWithoutJobDeregisteredFirst,
    heldCleanupIssuesAndSendsNothing,
    i22JitMintedOnceAfterGrantAndVerification,
    i30GuestNeverDecidesOwnership,
    quarantineTerminal,
    quarantineNeverAutoDeleted,
    mismatchStaysQuarantined,
    vanishedClosedForGood,
    noAbsenceFromIncomplete,
    absenceIsObserved,
    deletionIsObserved,
    retryKeepsNameAndGeneration,
    abandonedStaysGivenUp,
  }

  // ---- scenarios ----------------------------------------------------------------------------

  /// A success reply with fixed choices (instance 1, a guest claiming 3).
  action ok = replySucceededWith(1, 3)

  /// Clone, boot and verify: the attempt is Prepared.
  action toPrepared = issueNext.then(ok).then(issueNext).then(ok)
    .then(issueNext).then(ok)

  /// From Prepared: grant, fresh verification, mint, launch.
  action toListening = beginActivation.then(issueNext).then(ok).then(recordJitHandle)
    .then(issueNext).then(ok)

  // The happy path of dm §2.1: prepared, activated, bound, finished, retired, deleted, closed.
  run happyPathTest = {
    initWith(1, 1).then(toPrepared)
      .expect(a.phase == PREPARED and a.vmRunning and a.instance != NONE)
      .then(toListening)
      .expect(a.phase == LISTENING and a.jit == "taken")
      .then(bindJobWith(1)).expect(a.phase == BUSY)
      .then(runnerExited).expect(a.phase == FINISHED)
      .then(requestRetirement).expect(a.phase == RETIRING)
      .then(issueNext).expect((a.pending == EXPORT_DIAGNOSTICS)).then(ok)
      .then(issueNext).expect((a.pending == STOP_VM)).then(ok)
      .then(issueNext).expect(a.phase == DELETING and a.pending == DELETE_VM)
      .then(ok).expect(a.phase == DELETED and not(w.exists))
      .then(close).expect(a.phase == CLOSED and allInvariants)
  }

  // U1: a lost clone reply leaves Unknown; no command clears it; the inventory does.
  run unknownCloneResolvedByInventoryTest = {
    initWith(1, 1).then(issueNext).then(replyLostWith(1, true))
      .expect(a.unknown and a.pending == CLONE_VM)
      .expect(not(canIssueNext(a)))
      .expect(not(canRequestRetirement(a)))
      .expect(not(canQuarantine(a)))
      .then(adopt).expect(a.unknown)
      .then(inventoryPresent)
      .expect((not(a.unknown) and a.phase == BOOTING and a.instance == 1
        and i10UnknownLeavesOnlyOnObservation))
  }

  // CP-02: a clone whose deadline passed unanswered is Unknown, never success: the saga's
  // timeout issues nothing new (no second name), and only the inventory resolves it.
  run timeoutIsUnknownNeverSuccessTest = {
    initWith(1, 1).then(issueNext).then(relaySend).then(directiveTimeoutWith(1, true))
      .expect(a.unknown and a.pending == CLONE_VM and a.phase == CLONING and a.instance == NONE)
      .expect(g.lastKind == "timeout" and not(canIssueNext(a)))
      .then(inventoryPresent)
      .expect(not(a.unknown) and a.phase == BOOTING and g.clones == 1
        and retryKeepsNameAndGeneration and allInvariants)
  }

  // CP-02: a directive the relay holds (safe mode) is never timed out; once sent, it may be.
  run heldDirectiveNeverTimesOutTest = {
    initWith(1, 1).then(issueNext)
      .expect(not(canTimeOut(a)) and a.tries == 1)
      .then(relaySend).expect(canTimeOut(a) and a.tries == 1 and allInvariants)
  }

  // CP-04D: the run dies with a clone sent and cloned but not answered. The next run's
  // adoption makes its outcome Unknown at once, and the recovery inventory, which lists the
  // clone, resolves it: the attempt is past cloning at recovery, with the one clone, not at the
  // clone's deadline.
  run cloneInFlightAtCrashResolvedAtRecoveryTest = {
    initWith(1, 1).then(issueNext).then(relaySend).then(effectAppliedWith(1))
      .expect(a.pending == CLONE_VM and a.sent and not(a.unknown) and w.exists)
      .then(adopt)
      .expect(a.unknown and a.phase == CLONING and a.epoch == 2
        and i10UnknownLeavesOnlyOnObservation)
      .then(inventoryPresent)
      .expect(not(a.unknown) and a.phase == BOOTING and a.instance == 1 and g.clones == 1)
      .then(issueNext)
      .expect(a.pending == START_VM and g.clones == 1 and allInvariants)
  }

  // CP-04D: the run dies with a clone sent that never took effect. The adoption makes it
  // Unknown, the recovery inventory's absence backs it off, and the retry clones the same
  // name and generation (I13).
  run cloneInFlightAtCrashAbsentRetriesTest = {
    initWith(1, 1).then(issueNext).then(relaySend)
      .then(adopt).expect(a.unknown and a.phase == CLONING)
      .then(inventoryAbsent)
      .expect(not(a.unknown) and a.phase == BACKOFF and a.stage == "clone")
      .then(issueNext)
      .expect(a.phase == CLONING and a.tries == 2 and g.clones == 2
        and retryKeepsNameAndGeneration and i13NoDuplicateClones and allInvariants)
  }

  // CP-04D: a clone issued and not recorded sent at the crash (held by the relay, or sent
  // before its record) is not Unknown at the adoption: the relay sends it under the new
  // epoch, and the data plane answers it by the name, one clone either way.
  run heldCloneAtCrashSentAfterAdoptionTest = {
    initWith(1, 1).then(issueNext).then(effectAppliedWith(1))
      .then(adopt).expect(not(a.unknown) and not(a.sent) and a.epoch == 2)
      .then(relaySend)
      .then(ok)
      .expect(a.phase == BOOTING and a.instance == 1 and g.clones == 1 and allInvariants)
  }

  // CP-04D: the clone sent before the crash was absent at recovery and backed off; its retry is
  // issued, and then the clone the killed run left running lands under the name. The provider
  // finds the name taken: the retry is answered Unknown (`replyLost`, the effect not applied by
  // it), never refused, so the budget spent does not retire the attempt; the inventory records
  // the late VM by the name, with its instance id, and the attempt moves on with one VM.
  run lateCloneAdoptedByObservationTest = {
    initWith(1, 1).then(issueNext).then(relaySend)
      .then(adopt).then(inventoryAbsent).then(issueNext)
      .expect(a.phase == CLONING and a.tries == BUDGET)
      .then(lateCloneLandsWith(2)).then(replyLostWith(1, false))
      .expect(a.unknown and a.phase == CLONING and w.exists and w.instance == 2)
      .then(inventoryPresent)
      .expect(a.phase == BOOTING and a.instance == 2 and not(a.unknown)
        and i30GuestNeverDecidesOwnership and allInvariants)
  }

  // CP-04D, control: the same late clone answered as a definite refusal (what the provider
  // answered before CP-04D) spends the last try and retires the attempt with no VM recorded,
  // leaving the late VM under our name unrecorded.
  run lateCloneRefusedRetiresTest = {
    initWith(1, 1).then(issueNext).then(relaySend)
      .then(adopt).then(inventoryAbsent).then(issueNext)
      .then(lateCloneLandsWith(2))
      .then(replyRefused)
      .expect(a.phase == DELETED and a.instance == NONE and w.exists)
  }

  // CP-04D, negative control: the adoption before CP-04D, which kept the sent directive in
  // flight (forced here: `adopt` no longer does), leaves the recovery inventory nothing to
  // resolve; only the clone's deadline (`directiveTimeout`) would move it.
  run adoptKeepingInFlightNeverResolvesAtRecoveryTest = {
    initWith(1, 1).then(issueNext).then(relaySend).then(effectAppliedWith(1))
      .then(commit("command", { ...adopted(a), unknown: false }, g))
      .expect(a.epoch == 2 and not(a.unknown))
      .then(inventoryPresent)
      .expect(a.phase == CLONING and a.pending == CLONE_VM and not(a.unknown)
        and a.instance == NONE and canTimeOut(a))
  }

  // U1: a lost clone reply whose effect did not happen: the inventory's absence backs off.
  run unknownCloneNotAppliedBacksOffTest = {
    initWith(1, 1).then(issueNext).then(replyLostWith(1, false))
      .then(inventoryAbsent)
      .expect(not(a.unknown) and a.phase == BACKOFF and a.stage == "clone")
      .then(issueNext).expect(a.phase == CLONING and a.tries == 2 and retryKeepsNameAndGeneration)
  }

  // U2: a stage that keeps failing backs off with the same name and generation, then retires.
  run stageFailureBacksOffThenRetiresTest = {
    initWith(1, 1).then(issueNext).then(replyRefused)
      .expect(a.phase == BACKOFF and a.stage == "clone")
      .then(issueNext).expect(a.phase == CLONING and a.tries == 2)
      .then(replyRefused)
      .expect(a.phase == DELETED and g.clones == 2 and not(w.exists) and retryKeepsNameAndGeneration)
  }

  // U3: a guest that fails its challenge is quarantined; automation never deletes it.
  run guestRejectedIsQuarantinedTest = {
    initWith(1, 1).then(issueNext).then(ok).then(issueNext).then(ok)
      .then(issueNext).then(replyGuestRejected)
      .expect(a.phase == QUARANTINED)
      .then(issueNext).expect((a.pending == STOP_VM)).then(ok)
      .expect(not(canIssueNext(a)))
      .expect(not(canRequestRetirement(a)))
      .then(resolveQuarantine).expect(a.phase == RETIRING and g.operatorResolved)
      .then(issueNext).expect(a.pending == DELETE_VM and quarantineNeverAutoDeleted)
  }

  // I22: a JIT handle is refused before a fresh verification, and after a restart.
  run activationNeedsGrantAndFreshVerificationTest = {
    initWith(1, 1).then(toPrepared)
      .expect(not(canRecordJitHandle(a)))
      .then(beginActivation)
      .expect(not(canRecordJitHandle(a)))
      .then(issueNext).then(ok)
      .then(adopt)
      .expect(not(canRecordJitHandle(a)))
      .then(issueNext).expect((a.pending == VERIFY_GUEST)).then(ok)
      .then(recordJitHandle).expect(a.jit == "issued")
  }

  // U5: a launch outcome Unknown: never launched again, never bound to a job.
  run launchUnknownNeverServesTest = {
    initWith(1, 1).then(toPrepared).then(beginActivation).then(issueNext).then(ok)
      .then(recordJitHandle).then(issueNext).then(replyLaunchUnknown)
      .expect(a.phase == ACTIVATING and g.leaked)
      .expect(not(canIssueNext(a)))
      .expect(not(canBindJob(a)))
      .then(requestRetirement).expect(a.retireRequested)
      .then(confirmRetirement).expect(a.phase == RETIRING and g.launches == 1)
  }

  // I14 and busyNeverWarm: one job, and no way back to Prepared.
  run busyServesOneJobTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1))
      .expect(not(canBindJob(a)))
      .expect(not(canRequestRetirement(a)))
      .expect(not(canBeginActivation(a)))
      .expect(a.phase == BUSY and i14OneJob and busyNeverWarm)
  }

  // U6/I21: a registered runner waits for its deregistration; a 422 withdraws the retirement.
  run retirementWaitsForDeregistrationTest = {
    initWith(1, 1).then(toPrepared).then(toListening)
      .then(requestRetirement).expect(a.phase == LISTENING and a.retireRequested)
      .expect(not(canIssueNext(a)))
      .then(withdrawRetirement).expect(not(a.retireRequested))
      .then(requestRetirement).then(bindJobWith(1))
      .expect(a.phase == BUSY and not(a.retireRequested))
  }

  // ADR 0026: a delete refused because the instance id changed quarantines the attempt.
  run replacedVmQuarantinesOnDeleteTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == DELETE_VM)
      .then(vmReplacedOrRemovedWith(2, false))
      .then(replyProofRefused)
      .expect(a.phase == QUARANTINED and allInvariants)
  }

  // H1 of the KER-04 review: a restart while the launch is in flight orphans the handle; the
  // late launch reply is recorded, and that runner never gets a job.
  run adoptDuringLaunchNeverServesTest = {
    initWith(1, 1).then(toPrepared).then(beginActivation).then(issueNext).then(ok)
      .then(recordJitHandle).then(issueNext).expect(a.pending == LAUNCH_RUNNER)
      .then(adopt).expect(a.jit == "orphaned" and a.jitLeaked and a.pending == LAUNCH_RUNNER)
      .then(ok).expect(a.phase == LISTENING and a.jit == "orphaned")
      .expect(not(canBindJob(a)))
      .then(requestRetirement).then(confirmRetirement)
      .expect(a.phase == RETIRING and g.jobsBound.size() == 0 and allInvariants)
  }

  // GH-12's review: such a runner took a job all the same (its registration alone knows it). A
  // retirement waits for the deregistration; busy withdraws it while the job runs, the attempt
  // still listening with its VM running; the next one is confirmed and the VM stopped.
  run orphanedRunnerRetiredAfterItsBusyAnswerTest = {
    initWith(1, 1).then(toPrepared).then(beginActivation).then(issueNext).then(ok)
      .then(recordJitHandle).then(issueNext).then(adopt).then(ok)
      .then(requestRetirement).expect(a.retireRequested and not(canIssueNext(a)))
      .then(withdrawRetirement)
      .expect(a.phase == LISTENING and a.vmRunning and not(canBindJob(a)) and not(canIssueNext(a)))
      .then(requestRetirement).then(confirmRetirement).expect(a.phase == RETIRING)
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // A delete the data plane keeps refusing ends in quarantine, within the budget.
  run deleteRefusedRepeatedlyQuarantinesTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == DELETE_VM and a.tries == 1)
      .then(replyRefused).expect(a.phase == DELETING and a.pending == NO_DIRECTIVE)
      .then(issueNext).expect(a.tries == 2)
      .then(replyRefused).expect(a.phase == QUARANTINED)
      .expect(not(canIssueNext(a)) and quarantineNeverAutoDeleted)
  }

  action homeUnseenThenListed = replyHomeUnseen.then(inventoryPresent)

  // CP-35: a disk that hangs at the look, however often, costs a cleanup no try; two effects that failed still
  // quarantine, with hangs between them
  action toDelete: bool =
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).then(ok).then(issueNext)
  run aHomeUnseenCostsNoTryTest = {
    toDelete.then(replyHomeUnseen).expect(and { a.unknown, a.tries == 1, not(canIssueNext(a)) })
      .then(inventoryPresent).expect(and { a.phase == DELETING, idle(a), a.tries == 0, allInvariants })
      .then(3.reps(_ => issueNext.then(homeUnseenThenListed)))
      .expect(a.phase == DELETING and canIssueNext(a))
      .then(issueNext).then(replyRefused).then(issueNext).then(homeUnseenThenListed)
      .then(issueNext).then(homeUnseenThenListed).expect(a.phase == DELETING and a.tries == 1)
      .then(issueNext).then(replyRefused).expect(a.phase == QUARANTINED and allInvariants)
  }

  // the answer comes after its time ran out: the listing after it gives the try back all the same
  run aHomeUnseenSaidLateCostsNoTryTest = {
    toDelete.then(relaySend).then(directiveTimeoutWith(1, false)).expect(and { a.unknown, not(a.notBegun) })
      .then(homeUnseenThenListed)
      .expect(and { a.phase == DELETING, a.tries == 0, g.effects == 0, allInvariants })
      .then(issueNext).then(relaySend).then(directiveTimeoutWith(1, false)).then(inventoryPresent)
      .expect(and { a.tries == 1, g.effects == 1, allInvariants })
  }

  // the same of a clone and a start, whose stage does not fail for it
  run aHomeUnseenFailsNoStageTest = {
    initWith(1, 1)
      .then(3.reps(_ => issueNext.then(replyHomeUnseen).then(inventoryAbsent)))
      .expect(and { a.phase == BACKOFF, a.tries == 0, allInvariants })
      .then(issueNext).then(ok).then(3.reps(_ => issueNext.then(homeUnseenThenListed)))
      .expect(and { a.phase == BACKOFF, a.stage == "boot", a.tries == 0, allInvariants })
      .then(requestRetirement).expect(a.phase == RETIRING and allInvariants)
  }

  // the same of a verification: no listing settles it, so it is asked again, and it counts for no give-up
  run aVerificationsHomeUnseenIsNoQuestionTest = {
    toVerification.then(4.reps(_ => relaySend.then(replyHomeUnseen).then(askAgain)))
      .expect(and { questions(a) == 0, a.tries == 1, not(givesUp(a)), allInvariants })
      .then(relaySend).then(ok).expect(a.phase == PREPARED and allInvariants)
  }

  // and a retirement asked for meanwhile is taken at once, its registration's removal first; but not once a
  // question began, though the last one did not
  run aVerificationNeverAskedRetiresTest = {
    toVerification.then(relaySend).then(replyHomeUnseen).then(askAgain)
      .expect(not(canRequestRetirement(a)))
      .then(relaySend).then(replyHomeUnseen).then(requestRetirement)
      .expect(and { a.phase == RETIRING, idle(a), allInvariants })
      .then(issueNext).then(ok).then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }
  run aVerificationNeverAskedHoldingARegistrationWaitsForItsRemovalTest = {
    initWith(1, 1).then(toPrepared).then(beginActivation).then(issueNext).then(ok)
      .then(recordJitHandle).then(adopt).then(issueNext).expect(a.pending == VERIFY_GUEST)
      .then(replyHomeUnseen).then(requestRetirement)
      .expect(and { a.phase == BACKOFF, a.retireRequested, idle(a), not(canIssueNext(a)), allInvariants })
      .then(runnerDeregistered).then(confirmRetirement).expect(a.phase == RETIRING and allInvariants)
  }
  run aVerificationAskedOnceWaitsTest = {
    toVerification.then(relaySend).then(directiveTimeoutWith(1, false)).then(askAgain).then(relaySend)
      .then(replyHomeUnseen).expect(and { questions(a) == 1, a.notBegun, not(canRequestRetirement(a)) })
      .then(requestRetirement.fail())
  }
  run droppingAnAskedVerificationIsCaughtTest = {
    toVerification.then(relaySend).then(directiveTimeoutWith(1, false)).then(dropVerification)
      .expect(not(onlyAnUnaskedVerificationIsDropped))
  }

  // the answer overtakes the record that the question was sent: it is counted neither before nor after
  run aHomeUnseenBeforeItWasRecordedSentIsNoQuestionTest = {
    toVerification.then(replyHomeUnseen).then(relaySend).then(askAgain).then(replyHomeUnseen).then(relaySend)
      .expect(and { questions(a) == 0, g.begunQuestions == 0, allInvariants })
  }

  // a restart before the record: the question is sent again, and now it counts, and is answered
  run aQuestionSentAgainAfterARestartCountsTest = {
    toVerification.then(replyHomeUnseen).then(adopt).then(relaySend)
      .expect(and { questions(a) == 1, g.begunQuestions == 1, not(canRequestRetirement(a)), allInvariants })
      .then(ok).expect(a.phase == PREPARED and allInvariants)
  }

  // a clone or a start waits for a listing first, which ends it, and then the retirement is taken
  run aRetirementWaitsForTheListingOfACloneUnseenTest = {
    initWith(1, 1).then(issueNext).then(replyHomeUnseen).expect(not(canRequestRetirement(a)))
      .then(inventoryAbsent).then(requestRetirement).expect(a.phase == DELETED and allInvariants)
  }

  // "not begun" is never said of a directive an earlier session may have had, begun there or not
  run noDirectiveOfAnEarlierSessionIsSaidUnbegunTest = {
    toDelete.then(effectBegins).then(adopt).then(replyHomeUnseen.fail())
  }
  run norOneThatNoSessionIsKnownToHaveBegunTest = {
    toDelete.then(adopt).then(replyHomeUnseen.fail())
  }

  // an effect cut off spends its try, and so does one an earlier run may have begun
  run anEffectCutOffSpendsItsTryTest = {
    toDelete.then(effectBegins).then(replyLostWith(1, false)).then(inventoryPresent)
      .expect(and { a.phase == DELETING, a.tries == 1, allInvariants })
      .then(issueNext).then(effectBegins).then(adopt).then(listingIncomplete)
      .expect(and { a.unknown, not(a.notBegun) })
      .then(inventoryPresent).expect(a.phase == QUARANTINED and allInvariants)
  }

  // a VM that stopped by itself, its stop then refused: the stop did not work, and its try is spent
  run aStopRefusedOfAStoppedVmSpendsItsTryTest = {
    initWith(1, 1).then(unansweredAtOnceWith(false, false)).then(replyGuestRejected).then(issueNext)
      .expect(a.phase == QUARANTINED and a.pending == STOP_VM)
      .then(vmObservedStopped).then(replyRefused)
      .expect(and { a.tries == 1, g.effects == 1, allInvariants })
  }

  // negative controls: the try spent all the same, as before CP-35, so two hangs quarantine; and "not begun"
  // believed of a frame an earlier session had, so an effect that ran is retried for free
  run aTrySpentForNothingIsCaughtTest = {
    toDelete.then(replyHomeUnseen)
      .then(commit("observation", notApplied(a), { ...g, effects: g.effects - 1 }))
      .expect(not(aTryIsAnEffect))
      .then(issueNext).then(replyHomeUnseen)
      .then(commit("observation", notApplied(a), { ...g, effects: g.effects - 1 }))
      .expect(a.phase == QUARANTINED)
  }
  // and a delete that began and failed, retried for free
  run aFailedEffectForgottenIsCaughtTest = {
    toDelete.then(effectBegins).then(commit("observation", { ...notApplied(a), tries: 0 }, g))
      .expect(a.phase == DELETING and not(aTryIsAnEffect))
  }
  run notBegunOfAnOlderFrameIsCaughtTest = {
    toDelete.then(effectBegins).then(adopt).then(replyHomeUnseenOf(false)).then(inventoryPresent)
      .expect(a.phase == DELETING and not(aTryIsAnEffect))
  }

  // I13 still counts every clone that began, whatever was said of it. A clone an earlier session began, said to
  // have begun nothing: twice, and the next one is one too many
  action cloneSaidUnbegun: bool =
    issueNext.then(effectBegins).then(adopt).then(replyHomeUnseenOf(false))
  run aCloneThatBeganCountsWhateverWasSaidTest = {
    initWith(1, 1).then(2.reps(_ => cloneSaidUnbegun.then(inventoryAbsent)))
      .expect(and { g.clones == 2, a.tries == 0, i13NoDuplicateClones, not(aTryIsAnEffect) })
      .then(issueNext).expect(not(i13NoDuplicateClones))
  }

  // the same clone turns out to exist: listed at once, it is the attempt's VM and no other is cloned; or only
  // after a second one was issued, and then both count and the name keeps them to one VM
  run aCloneSaidUnbegunTurnsUpTest = {
    initWith(1, 1).then(cloneSaidUnbegun).then(lateCloneLandsWith(1)).then(inventoryPresent)
      .expect(and { a.phase == BOOTING, g.clones == 1, allInvariants })
  }
  run aCloneSaidUnbegunTurnsUpAfterTheSecondTest = {
    initWith(1, 1).then(cloneSaidUnbegun).then(inventoryAbsent).then(issueNext).then(lateCloneLandsWith(1))
      .then(replyLostWith(1, false)).then(inventoryPresent)
      .expect(and { a.phase == BOOTING, a.instance == 1, g.clones == 2, g.cloneTargets.size() == 1 })
  }

  // a late clone is of an earlier directive: the pending one, not begun, cannot be the one that lands
  run onlyAnEarlierCloneLandsLateTest = {
    initWith(1, 1).then(issueNext).then(lateCloneLandsWith(1).fail())
  }

  // Inside quarantine, refused stops (a proof refused included) are bounded too.
  run quarantinedStopsAreBoundedTest = {
    initWith(1, 1).then(issueNext).then(ok).then(issueNext).then(ok)
      .then(issueNext).then(replyGuestRejected).expect(a.phase == QUARANTINED and a.tries == 0)
      .then(issueNext).then(replyRefused)
      .then(vmReplacedOrRemovedWith(2, false))
      .then(issueNext).then(replyProofRefused)
      .expect(a.phase == QUARANTINED and a.tries == 2 and not(canIssueNext(a)))
  }

  // ADR 0053: a delete whose target is already gone is answered deleted, never refused.
  run deleteOfAbsentVmIsDoneTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == DELETE_VM)
      .then(vmReplacedOrRemovedWith(1, true))
      .then(ok).expect(a.phase == DELETED and not(w.exists) and allInvariants)
  }

  // ADR 0053: a delete whose reply was lost leaves Unknown; the answer to its re-delivery,
  // the target absent on a complete listing, is the observation that resolves it (I10).
  run deleteLostThenAnsweredDeletedTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).then(ok)
      .then(issueNext).then(replyLostWith(1, true))
      .expect(a.unknown and a.pending == DELETE_VM and not(w.exists))
      .then(ok)
      .expect(a.phase == DELETED and not(a.unknown) and i10UnknownLeavesOnlyOnObservation
        and allInvariants)
  }

  // ADR 0066 as amended 2026-11-11 (DEC-07): a stop whose recorded VM vanished is refused
  // target_absent; the desync is recorded and the attempt closed, never quarantined, stopped
  // or retried; a later inventory's absence changes nothing.
  run stopOfVanishedVmIsClosedAsDesyncTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).expect(a.pending == STOP_VM)
      .then(vmReplacedOrRemovedWith(1, true))
      .then(replyTargetAbsent)
      .expect(a.phase == LOST and a.vanished and not(a.vmRunning) and a.pending == NO_DIRECTIVE)
      .expect(not(canIssueNext(a)) and not(canQuarantine(a)) and not(canRequestRetirement(a)))
      .then(close).expect(a.phase == CLOSED and a.vanished and allInvariants)
  }

  // DEC-07: a start whose cloned VM vanished is closed as a desync too, never a stage failure.
  run startOfVanishedVmIsClosedAsDesyncTest = {
    initWith(1, 1).then(issueNext).then(ok).expect(a.phase == BOOTING)
      .then(vmReplacedOrRemovedWith(1, true))
      .then(issueNext).expect(a.pending == START_VM)
      .then(replyTargetAbsent)
      .expect(a.phase == LOST and a.vanished and g.clones == 1 and allInvariants)
  }

  // DEC-07: the periodic inventory finds a recorded VM gone, with nothing pending: the same
  // desync as a stop's or start's target_absent, never a silent loss.
  run inventoryFindsVanishedVmTest = {
    initWith(1, 1).then(toPrepared).then(toListening)
      .then(vmReplacedOrRemovedWith(1, true))
      .then(inventoryAbsent)
      .expect(a.phase == LOST and a.vanished and not(a.vmRunning) and allInvariants)
      .then(close).expect(a.phase == CLOSED and a.vanished and allInvariants)
  }

  // DEC-07: a quarantined attempt (the guest failed its challenge) whose recorded VM then
  // vanishes is closed as a desync: quarantine holds only a VM that is present.
  run quarantinedVmVanishedIsClosedTest = {
    initWith(1, 1).then(issueNext).then(ok).then(issueNext).then(ok)
      .then(issueNext).then(replyGuestRejected).expect(a.phase == QUARANTINED)
      .then(issueNext).expect(a.pending == STOP_VM)
      .then(vmReplacedOrRemovedWith(1, true))
      .then(replyTargetAbsent)
      .expect(a.phase == LOST and a.vanished and quarantineNeverAutoDeleted and allInvariants)
  }

  // DEC-07, (i): a VM present under our name with another instance id keeps the attempt
  // quarantined, whatever the inventory or the stops say, until the VM goes (a vanish of the
  // recorded VM) or an operator resolves it.
  run mismatchedVmStaysQuarantinedTest = {
    initWith(1, 1).then(toPrepared)
      .then(vmReplacedOrRemovedWith(2, false))
      .then(inventoryPresent).expect(a.phase == QUARANTINED and not(a.vanished))
      .then(issueNext).expect(a.pending == STOP_VM)
      .then(replyProofRefused).expect(a.phase == QUARANTINED)
      .then(inventoryPresent).expect(a.phase == QUARANTINED and mismatchStaysQuarantined)
      .then(vmReplacedOrRemovedWith(2, true))
      .then(inventoryAbsent).expect(a.phase == LOST and a.vanished and allInvariants)
  }

  // DEC-07, (iii): an incomplete listing concludes no absence: a stop re-observed on one is
  // Unknown, never vanished; an inventory one moves nothing. The complete listing decides.
  run incompleteListingConcludesNothingTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).expect(a.pending == STOP_VM)
      .then(vmReplacedOrRemovedWith(1, true))
      .then(listingIncomplete)
      .expect(a.phase == RETIRING and a.unknown and not(a.vanished) and noAbsenceFromIncomplete)
      .then(listingIncomplete).expect(a.phase == RETIRING and not(a.vanished))
      .then(inventoryAbsent)
      .expect(a.phase == LOST and a.vanished and i10UnknownLeavesOnlyOnObservation
        and allInvariants)
  }

  // DEC-07, negative controls: each new invariant flags the behaviour it forbids, forced here
  // by a transition no action allows.
  run vanishFromIncompleteListingIsFlaggedTest = {
    initWith(1, 1).then(toPrepared)
      .then(commit("incomplete", vanish(a), g))
      .expect(not(noAbsenceFromIncomplete))
  }

  run silentLossOfRecordedVmIsFlaggedTest = {
    initWith(1, 1).then(toPrepared)
      .then(commit("observation", { ...a, phase: LOST, vmRunning: false }, g))
      .expect(not(vanishedClosedForGood))
  }

  run resurrectionAfterVanishIsFlaggedTest = {
    initWith(1, 1).then(toPrepared).then(vmReplacedOrRemovedWith(1, true))
      .then(inventoryAbsent).expect(a.vanished)
      .then(commit("command", { ...a, phase: RESERVED, vanished: false }, g))
      .expect(not(vanishedClosedForGood))
  }

  run mismatchReleasedFromQuarantineIsFlaggedTest = {
    initWith(1, 1).then(toPrepared)
      .then(vmReplacedOrRemovedWith(2, false))
      .then(inventoryPresent).expect(a.phase == QUARANTINED)
      .then(commit("observation", vanish(a), g))
      .expect(not(mismatchStaysQuarantined))
  }

  // DP-10 (owner decision 1a, 2026-12-21): a listening attempt's VM listed by `tart list`
  // vanishes before its `tart get`, which answers that it does not exist: the listing stays
  // complete without it, and the attempt is closed as vanished, the same desync as DEC-07's.
  run vmVanishedBeforeGetIsObservedAbsentTest = {
    initWith(1, 1).then(toPrepared).then(toListening)
      .then(vmVanishedBeforeGet)
      .expect(a.phase == LOST and a.vanished and not(w.exists) and absenceIsObserved
        and allInvariants)
      .then(close).expect(a.phase == CLOSED and a.vanished and allInvariants)
  }

  // DP-10: our own delete takes the VM away between the inventory's list and get: the
  // listing stays complete, and the delete in flight is done (ensure absent, ADR 0053).
  run deleteBetweenListAndGetIsDeletedTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == DELETE_VM)
      .then(vmVanishedBeforeGet)
      .expect(a.phase == DELETED and not(a.vanished) and allInvariants)
      .then(close).expect(a.phase == CLOSED and allInvariants)
  }

  // DP-10: any other failure of the get leaves the listing incomplete and concludes nothing,
  // whether the VM is still there or went meanwhile; the complete listing that follows decides.
  run getFailureConcludesNothingTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).expect(a.pending == STOP_VM)
      .then(getFailedWith(false))
      .expect(a.phase == RETIRING and a.unknown and not(a.vanished) and w.exists
        and allInvariants)
      .then(getFailedWith(true))
      .expect(a.phase == RETIRING and not(a.vanished) and not(w.exists) and allInvariants)
      .then(inventoryAbsent)
      .expect(a.phase == LOST and a.vanished and allInvariants)
  }

  // DP-10, negative control: reading every failed get as the VM's absence closes the attempt
  // as vanished from a listing that was not observed (`noAbsenceFromIncomplete`) and, when
  // the VM is still there, records a vanish beside it (`absenceIsObserved`).
  run getFailureReadAsAbsentIsFlaggedTest = {
    initWith(1, 1).then(toPrepared).then(getFailureReadAsAbsentWith(false))
      .expect(a.vanished and not(noAbsenceFromIncomplete) and not(absenceIsObserved))
  }

  // ... and, for a pending delete, records the VM deleted while it is still there
  // (`deletionIsObserved`).
  run getFailureOfADeleteReadAsAbsentIsFlaggedTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == DELETE_VM)
      .then(getFailureReadAsAbsentWith(false))
      .expect(a.phase == DELETED and w.exists and not(noAbsenceFromIncomplete)
        and not(deletionIsObserved))
  }

  run getFailureAfterRemovalReadAsAbsentIsFlaggedTest = {
    initWith(1, 1).then(toPrepared).then(getFailureReadAsAbsentWith(true))
      .expect(a.vanished and not(noAbsenceFromIncomplete))
  }

  // ... and a vanish read beside a VM still there is flagged even when the step claims to be
  // an observation.
  run vanishBesideAPresentVmIsFlaggedTest = {
    initWith(1, 1).then(toPrepared)
      .then(commit("observation", absentFrom(a), g))
      .expect(a.vanished and noAbsenceFromIncomplete and not(absenceIsObserved))
  }

  // ... and so is a delete read beside the recorded VM still there.
  run deleteBesideAPresentVmIsFlaggedTest = {
    initWith(1, 1).then(toPrepared)
      .then(commit("observation", { ...a, phase: DELETED, vmRunning: false,
                                    pending: NO_DIRECTIVE, unknown: false }, g))
      .expect(a.phase == DELETED and w.exists and absenceIsObserved
        and not(deletionIsObserved))
  }

  // The activation relation's shortcut lands where the preparation does.
  run prepareAtOnceTest = {
    initWith(1, 1).then(prepareAtOnceWith(1, false))
      .expect(a.phase == PREPARED and a.vmRunning and w.running and allInvariants)
      .then(beginActivation).then(issueNext).expect(a.pending == VERIFY_GUEST)
  }

  // VER-01F: a lost stop reply resolved by a listing that shows the VM stopped is the stop's
  // success (`VmStopped`): the count of tries restarts, and the delete has its own budget.
  run unknownStopResolvedByListingTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).expect(a.pending == STOP_VM and a.tries == 1)
      .then(replyLostWith(1, true)).expect(a.unknown)
      .then(inventoryPresent)
      .expect(not(a.unknown) and a.pending == NO_DIRECTIVE and not(a.vmRunning) and a.tries == 0
        and i10UnknownLeavesOnlyOnObservation)
      .then(issueNext).expect(a.pending == DELETE_VM and a.tries == 1 and allInvariants)
  }

  // RT-05a: terminal mode's graceful stop retires an idle attempt with `requestRetirement`
  // (`drain`), nothing new at the attempt. P24 (the third Ctrl-C, or the busy wait run out) cuts
  // it after the stop was sent: the outcome is Unknown, the next run adopts the attempt, the
  // listing resolves the stop, and the delete follows under the same name and generation.
  run terminalStopCutByP24IsAdoptedAndFinishedTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).expect(a.pending == STOP_VM)
      .then(replyLostWith(1, true)).expect(a.unknown)
      .then(adopt).expect(a.unknown and a.epoch == 2)
      .then(inventoryPresent)
      .expect(not(a.unknown) and not(a.vmRunning))
      .then(issueNext).expect(a.phase == DELETING and a.pending == DELETE_VM)
      .then(ok).expect(a.phase == DELETED and not(w.exists) and allInvariants)
  }

  // RT-05a: the graceful stop never retires a Busy attempt: it cannot be retired until its
  // runner exits, so the stop waits for it (or P24 leaves it running for the next start).
  run terminalStopNeverRetiresBusyTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1))
      .expect(a.phase == BUSY and not(canRequestRetirement(a)) and allInvariants)
  }

  /// An activated attempt whose launch was sent and timed out, applied (a runner lives) or not.
  action toUnansweredLaunch(applied: bool): bool =
    initWith(1, 1).then(prepareAtOnceWith(1, true)).then(recordJitHandle).then(issueNext)
      .then(relaySend).then(directiveTimeoutWith(1, applied))

  // CP-17: a launch nobody answers is retired through GitHub. The request leaves it pending, GitHub's
  // answer to the removal lets the retirement go on, and nothing is stopped before it.
  run unansweredLaunchRetiresOnTheRemovalTest = {
    toUnansweredLaunch(false)
      .expect(launchUnanswered(a) and not(canIssueNext(a)) and not(canBindJob(a)))
      .then(requestRetirement)
      .expect(and { launchUnanswered(a), a.retireRequested, a.phase == ACTIVATING, allInvariants })
      .expect(not(canIssueNext(a)) and not(canRequestRetirement(a)))
      .then(runnerDeregistered).then(removalAnswered)
      .expect(and { a.phase == RETIRING, idle(a), not(a.unknown), g.launches == 1, allInvariants })
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // CP-17: the removal's answer is what the retirement waits for: none, none goes on.
  run unansweredLaunchWaitsForGitHubTest = {
    toUnansweredLaunch(true).then(requestRetirement).then(removalAnswered).fail()
  }

  run unansweredLaunchIsNotConfirmedByACommandTest = {
    toUnansweredLaunch(true).then(requestRetirement).then(confirmRetirement).fail()
  }

  // CP-17: GitHub answers busy: the request is withdrawn, the launch stays pending, and it is asked
  // again and again; the VM is never stopped meanwhile.
  run unansweredLaunchThatRunsAJobIsLeftAloneTest = {
    toUnansweredLaunch(true)
      .then(3.reps(_ => requestRetirement.then(withdrawRetirement)
        .expect(and { launchUnanswered(a), a.phase == ACTIVATING, a.vmRunning, allInvariants })))
      .then(requestRetirement).then(runnerDeregistered).then(removalAnswered)
      .expect(a.phase == RETIRING and allInvariants)
  }

  // CP-17: a restart during the launch makes it unknown at once, and one between the request and
  // GitHub's answer loses neither the request nor the unknown.
  run unansweredLaunchRetiresAcrossARestartTest = {
    initWith(1, 1).then(prepareAtOnceWith(1, true)).then(recordJitHandle).then(issueNext)
      .then(relaySend).then(adopt).expect(launchUnanswered(a) and a.jit == "orphaned")
      .then(requestRetirement).then(adopt)
      .expect(and { launchUnanswered(a), a.retireRequested, allInvariants })
      .then(runnerDeregistered).then(removalAnswered).expect(a.phase == RETIRING and allInvariants)
  }

  // CP-17: and one between GitHub's answer and the stop asks for neither again.
  run unansweredLaunchStopsAfterARestartTest = {
    toUnansweredLaunch(true).then(requestRetirement).then(runnerDeregistered).then(removalAnswered)
      .then(adopt).expect(a.phase == RETIRING and not(a.retireRequested) and idle(a))
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // CP-17: the launch's own answer may still come: the retirement goes on from where it leads, with
  // GitHub's answer first there too.
  run lateLaunchAnswerKeepsTheRetirementTest = {
    toUnansweredLaunch(true).then(requestRetirement).then(ok)
      .expect(and { a.phase == LISTENING, idle(a), a.retireRequested, allInvariants })
      .then(confirmRetirement).expect(a.phase == RETIRING and allInvariants)
  }

  // CP-17: an exit seen under an unanswered launch settles it; no job is bound, so the retirement of
  // the finished attempt waits for the removal like any other.
  run exitSettlesAnUnansweredLaunchTest = {
    toUnansweredLaunch(true).then(runnerExited)
      .expect(and { a.phase == FINISHED, idle(a), a.jit == "taken", allInvariants })
      .then(requestRetirement).expect(a.phase == FINISHED and a.retireRequested)
      .then(confirmRetirement).expect(a.phase == RETIRING and allInvariants)
  }

  action toVerification: bool =
    initWith(1, 1).then(issueNext).then(ok).then(issueNext).then(ok).then(issueNext)

  // CP-17: a verification nobody answers, over a restart, is asked until the guest answers
  run anUnansweredVerificationIsAskedAgainTest = {
    toVerification.then(relaySend).then(directiveTimeoutWith(1, false))
      .expect(not(canIssueNext(a)))
      .then(askAgain).expect(and { a.unknown, not(a.sent), a.tries == 1, not(canTimeOut(a)) })
      .then(adopt).expect(a.unknown and canRelaySend(a))
      .then(relaySend).then(askAgain).then(relaySend).expect(a.tries == 1 and allInvariants)
      .then(replySucceededWith(1, 3))
      .expect(and { a.phase == PREPARED, idle(a), not(a.unknown), allInvariants })
  }

  // CP-17: refused before it began, however often, it stays unanswered: no try is spent and the VM is
  // kept; a verification that was tried and failed is an answer, and two of them retire the VM
  run aVerificationThatNeverBeganIsAskedAgainTest = {
    toVerification.then(relaySend).then(directiveTimeoutWith(1, false)).then(replyNotBegun)
      .then(askAgain).then(relaySend).then(replyNotBegun)
      .then(askAgain).then(relaySend).then(replyNotBegun)
      .expect(and { a.phase == VERIFYING, a.unknown, a.sent, a.tries == 1, questions(a) == 0,
                    allInvariants })
      .then(askAgain).then(relaySend).then(replyRefused)
      .expect(and { idle(a), not(a.unknown), canIssueNext(a) })
      .then(issueNext).then(relaySend).then(directiveTimeoutWith(1, false)).then(replyNotBegun)
      .expect(a.unknown and a.tries == 2)
      .then(askAgain).then(relaySend).then(replyRefused)
      .expect(a.phase == RETIRING and allInvariants)
  }

  // CP-17: someone stops the VM of a guest that hangs: the attempt retires, whether the stop is seen
  // while the outcome is unknown, asked again or not, or a listing shows it later; no stop is issued, and
  // the VM is deleted with its proof
  run aStoppedVmEndsItsUnansweredVerificationTest = {
    toVerification.then(relaySend).then(directiveTimeoutWith(1, false)).then(askAgain).then(adopt)
      .then(vmObservedStopped)
      .expect(and { a.phase == RETIRING, idle(a), nextDirective(a) == DELETE_VM, allInvariants })
  }
  run aStopSeenBeforeTheTimeoutIsReadFromTheNextListingTest = {
    toVerification.then(relaySend).then(vmObservedStopped)
      .expect(a.phase == VERIFYING and not(a.vmRunning) and not(idle(a)))
      .then(directiveTimeoutWith(1, false)).then(stoppedVmListed)
      .expect(and { a.phase == RETIRING, idle(a), nextDirective(a) == DELETE_VM, allInvariants })
  }

  // negative control: retired at once, the attempt would drop an answer on its way
  run retiringOnAStopWhileTheAnswerMayComeIsCaughtTest = {
    toVerification.then(relaySend).then(vmObservedStoppedBy(true))
      .expect(not(aStopWaitsForTheAnswer))
  }

  // another VM under its name is no such observation: it is quarantined, never deleted
  run anotherVmIsNoStoppedVmTest = {
    toVerification.then(relaySend).then(directiveTimeoutWith(1, false))
      .then(vmReplacedOrRemovedWith(2, false)).expect(w.instance != a.instance)
      .then(inventoryPresent).expect(a.phase == QUARANTINED and allInvariants)
  }

  // negative control: read as an answer, "not begun" would end what nobody answered, and give up its VM
  run aVerificationThatNeverBeganReadAsAnAnswerIsCaughtTest = {
    toVerification.then(relaySend).then(directiveTimeoutWith(1, false)).then(replyNotBegunOf(true, false))
      .expect(not(i10UnknownLeavesOnlyOnObservation))
  }

  /// A question the relay sends and nobody answers, after one that nobody answered.
  action oneMore: bool = askAgain.then(relaySend)
  action allUnanswered: bool =
    toVerification.then(relaySend).then(directiveTimeoutWith(1, false)).then(oneMore).then(oneMore)

  pure def givesUp(x: Attempt): bool = canGiveUp(x, Set(VERIFY_GUEST), QUESTIONS)

  // CP-17, the owner's decision: the third question stays unanswered, and the VM is given up, stopped
  // and deleted; a restart in between neither resets the count nor adds to it
  run aGuestThatNeverAnswersIsGivenUpTest = {
    toVerification.then(relaySend).then(adopt).expect(questions(a) == 1)
      .then(oneMore).expect(questions(a) == 2 and not(givesUp(a)))
      .then(askAgain).then(adopt).expect(questions(a) == 2 and not(givesUp(a)))
      .then(relaySend).expect(givesUp(a) and not(canAskAgain(a, READS)))
      .then(giveUp)
      .expect(and { a.phase == RETIRING, idle(a), nextDirective(a) == EXPORT_DIAGNOSTICS, allInvariants })
      .then(issueNext).then(replyRefused).then(issueNext).expect(a.pending == STOP_VM).then(ok)
      .then(issueNext).expect(a.pending == DELETE_VM).then(ok).then(close)
      .expect(a.phase == CLOSED and allInvariants)
  }

  // a question that never began is not one of the three
  run aQuestionThatNeverBeganGivesNothingUpTest = {
    allUnanswered.then(replyNotBegun).expect(questions(a) == 2 and not(givesUp(a)))
      .then(oneMore).then(giveUp).expect(a.phase == RETIRING and allInvariants)
  }

  // nor when the answer that it never began overtakes the record that it was sent
  run aQuestionThatNeverBeganIsNotCountedOnceRecordedSentTest = {
    refusedBeforeItWasRecordedSent.then(relaySend)
      .expect(and { questions(a) == 2, g.begunQuestions == 2, not(givesUp(a)), allInvariants })
      .then(oneMore).then(giveUp).expect(a.phase == RETIRING and allInvariants)
  }
  action refusedBeforeItWasRecordedSent: bool =
    initWith(1, 1).then(unansweredAtOnceWith(false, false)).then(askAgain).then(replyNotBegun)

  // the answer to the last question still counts: nothing is given up
  run theLastQuestionsAnswerPreparesTheVmTest = {
    allUnanswered.then(ok).expect(a.phase == PREPARED and allInvariants)
  }

  // what an answered verification left unanswered before is not carried into the next one: after a failure,
  // or in the activation, the guest is asked as often as at first
  run aNewVerificationIsAskedFromTheStartTest = {
    initWith(1, 1).then(unansweredAtOnceWith(false, false)).expect(questions(a) == 2)
      .then(replyRefused).then(issueNext).expect(a.pending == VERIFY_GUEST and questions(a) == 0)
      .then(relaySend).then(directiveTimeoutWith(1, false))
      .expect(and { questions(a) == 1, g.begunQuestions == 1, not(givesUp(a)) })
      .then(oneMore).then(ok).expect(a.phase == PREPARED)
      .then(beginActivation).then(issueNext).expect(a.pending == VERIFY_GUEST and questions(a) == 0)
      .then(relaySend).then(directiveTimeoutWith(1, false)).then(oneMore)
      .expect(and { questions(a) == 2, not(givesUp(a)), allInvariants })
      .then(oneMore).expect(givesUp(a))
  }

  // given up while a handle waits that a restart orphaned: GitHub's answer to the removal comes first
  run aVerificationGivenUpHoldingARegistrationWaitsForItsRemovalTest = {
    initWith(1, 1).then(unansweredAtOnceWith(true, true)).then(oneMore).then(giveUp)
      .expect(and { a.phase == BACKOFF, a.retireRequested, not(canIssueNext(a)), allInvariants })
      .then(runnerDeregistered).then(confirmRetirement).expect(a.phase == RETIRING and allInvariants)
  }

  // given up, its stop is refused again and again: quarantine, as for any VM
  run aVmGivenUpWhoseStopFailsIsQuarantinedTest = {
    allUnanswered.then(giveUp).then(issueNext).then(replyRefused)
      .then(issueNext).then(replyRefused).then(issueNext).then(replyRefused)
      .expect(a.phase == QUARANTINED and allInvariants)
  }

  // negative controls: a launch that may have started a runner is never given up; nor is a verification
  // with fewer questions, or with one that never began among the three; and giving up is no answer: read
  // as one, a launch would follow it
  run givingUpALaunchIsCaughtTest = {
    toUnansweredLaunch(true).then(giveUpOf(Set(VERIFY_GUEST, LAUNCH_RUNNER), 0))
      .expect(not(givenUpOnlyUnanswered))
  }
  run givingUpAfterTwoQuestionsIsCaughtTest = {
    initWith(1, 1).then(unansweredAtOnceWith(false, false)).then(giveUpOf(Set(VERIFY_GUEST), 2))
      .expect(not(givenUpOnlyUnanswered))
  }
  run countingAQuestionThatNeverBeganIsCaughtTest = {
    allUnanswered.then(replyNotBegunOf(false, true)).then(giveUp).expect(not(givenUpOnlyUnanswered))
  }
  run countingItOnceRecordedSentIsCaughtTest = {
    refusedBeforeItWasRecordedSent.then(relaySendOf(true)).then(giveUp).expect(not(givenUpOnlyUnanswered))
  }
  run aLaunchAfterGivingUpIsCaughtTest = {
    initWith(1, 1).then(unansweredAtOnceWith(true, false)).then(oneMore)
      .then(commit("giveUp",
        { ...a, pending: NO_DIRECTIVE, unknown: false, freshEpoch: a.epoch, tries: 0 },
        { ...g, gaveUp: true }))
      .expect(not(givenUpOnlyUnanswered))
      .then(recordJitHandle).then(issueNext)
      .expect(a.pending == LAUNCH_RUNNER and g.launchedAfterGivingUp)
  }

  // the same of an export, which holds the stop back until it is answered
  run anUnansweredExportIsAskedAgainTest = {
    toVerification.then(replySucceededWith(1, 3)).then(requestRetirement)
      .expect(a.phase == RETIRING).then(issueNext).expect(a.pending == EXPORT_DIAGNOSTICS)
      .then(relaySend).then(adopt).expect(a.unknown and not(canIssueNext(a)))
      .then(askAgain).then(relaySend).then(replyRefused)
      .expect(and { a.diagnostics == "lost", nextDirective(a) == STOP_VM, allInvariants })
  }

  // negative control: a launch is no read; asked again, it could start a second runner
  run askingALaunchAgainIsCaughtTest = {
    toUnansweredLaunch(true).then(askAgainOf(READS.union(Set(LAUNCH_RUNNER))))
      .expect(not(i22JitMintedOnceAfterGrantAndVerification) and not(i13NoDuplicateClones))
  }

  // Negative controls of CP-17. A request that drops the pending launch reads an outcome out of a
  // command, which I10 catches; a retirement that goes on before GitHub's answer stops a VM whose
  // runner may be registered, which I21 catches.
  run droppingAnUnansweredLaunchIsFlaggedTest = {
    toUnansweredLaunch(true)
      .then(commit("command",
        { ...a, pending: NO_DIRECTIVE, unknown: false, retireRequested: true }, g))
      .expect(not(i10UnknownLeavesOnlyOnObservation))
  }

  run retiringAnUnansweredLaunchUnaskedIsFlaggedTest = {
    toUnansweredLaunch(true).then(requestRetirement)
      .then(commit("observation", retire(a), g))
      .expect(not(i21DeregisterBeforeStop))
  }

  // VER-01F: a retirement requested while activating outlives a failed fresh verification;
  // the deregistration's confirmation retires the attempt from Backoff.
  run confirmRetirementInBackoffTest = {
    initWith(1, 1).then(prepareAtOnceWith(1, true)).then(recordJitHandle).then(adopt)
      .then(requestRetirement).expect(a.phase == ACTIVATING and a.retireRequested)
      .then(issueNext).expect(a.pending == VERIFY_GUEST)
      .then(replyRefused)
      .expect(a.phase == BACKOFF and a.stage == "activate" and a.retireRequested)
      .then(confirmRetirement)
      .expect(a.phase == RETIRING and not(a.retireRequested) and allInvariants)
  }

  // VER-01F: and a runner that exits after a launch of unknown outcome finishes with the
  // request still waiting for its deregistration; the confirmation retires it from Finished.
  run confirmRetirementAfterExitTest = {
    initWith(1, 1).then(prepareAtOnceWith(1, true)).then(recordJitHandle)
      .then(issueNext).expect(a.pending == LAUNCH_RUNNER)
      .then(replyLaunchUnknown).then(requestRetirement).expect(a.retireRequested)
      .then(runnerExited).expect(a.phase == FINISHED and a.retireRequested)
      .then(confirmRetirement)
      .expect(a.phase == RETIRING and not(a.retireRequested) and allInvariants)
  }

  /// A launch of unknown outcome (a runner may be registered in the VM), then a restart, whose
  /// fresh verification is refused: Backoff in the activate stage with the registration held.
  action toBackoffHoldingRegistration =
    prepareAtOnceWith(1, true).then(recordJitHandle).then(issueNext).then(replyLaunchUnknown)
      .then(adopt).then(issueNext).then(replyRefused)

  // KER-04G/I21: a retirement requested in Backoff while the registration is held waits for
  // the deregistration like one in Activating or Listening; no stop before its confirmation.
  // Before KER-04G the request retired at once and the stop followed (a violation of
  // `i21DeregisterBeforeStop`).
  run retirementInBackoffWaitsForDeregistrationTest = {
    initWith(1, 1).then(toBackoffHoldingRegistration)
      .expect(a.phase == BACKOFF and a.stage == "activate" and a.jit == "taken"
        and not(a.retireRequested))
      .then(requestRetirement)
      .expect(a.phase == BACKOFF and a.retireRequested)
      // a retirement waiting for its deregistration does not retry the stage, nor ask twice
      .expect(not(canIssueNext(a)) and not(canRequestRetirement(a)))
      .then(confirmRetirement).expect(a.phase == RETIRING and not(a.retireRequested))
      .then(issueNext).expect(a.pending == EXPORT_DIAGNOSTICS).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // KER-04G/I21: an activation whose budget is spent while the registration is held does not
  // retire at once: it requests the retirement and waits for the deregistration.
  run stageFailureHoldingRegistrationWaitsForDeregistrationTest = {
    initWith(1, 1).then(toBackoffHoldingRegistration)
      .then(issueNext).expect(a.phase == ACTIVATING and a.tries == BUDGET)
      .then(replyRefused)
      .expect(a.phase == BACKOFF and a.stage == "activate" and a.retireRequested)
      .expect(not(canIssueNext(a)))
      .then(confirmRetirement).expect(a.phase == RETIRING)
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // KER-04G, negative controls of `i21DeregisterBeforeStop`: a launch refused definitely
  // leaves no runner in the VM, and a runner that exited after its job can take no other, so
  // either retirement stops the VM at once without a violation. (GH-12: one that exited with no
  // job waits, `exitWithoutJobWaitsForDeregistrationTest`.)
  run stopAfterRefusedLaunchNeedsNoDeregistrationTest = {
    initWith(1, 1).then(prepareAtOnceWith(1, true)).then(recordJitHandle).then(issueNext)
      .then(replyRefused).expect(a.phase == RETIRING and not(g.runnerMayLive))
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and i21DeregisterBeforeStop)
  }

  run stopAfterRunnerExitedNeedsNoDeregistrationTest = {
    initWith(1, 1).then(prepareAtOnceWith(1, true)).then(recordJitHandle).then(issueNext)
      .then(ok).then(bindJobWith(1)).then(runnerExited).then(requestRetirement)
      .expect(a.phase == RETIRING)
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and i21DeregisterBeforeStop)
  }

  // GH-12, the first part: the job completed and the runner never reported its exit. Before the
  // completion a busy attempt takes no retirement; after it the retirement waits for the
  // deregistration, across a restart too, and only its answer stops the VM.
  run lingeringRunnerRetiredAfterItsJobTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1))
      .expect(a.phase == BUSY and not(canRetireJobDone(a, w)))
      .then(jobCompletes).expect(a.phase == BUSY and not(a.retireRequested))
      .then(retireJobDone)
      .expect(a.phase == BUSY and a.retireRequested and not(canIssueNext(a)))
      .then(adopt).expect(a.phase == BUSY and a.retireRequested and a.epoch == 2)
      .then(confirmRetirement).expect(a.phase == RETIRING and allInvariants)
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // GH-12, I21: GitHub answers busy for that removal: only the retirement is withdrawn; the
  // attempt stays busy with its job, and a later one may ask again. The runner's exit meanwhile
  // finishes the attempt with the request still waiting, and the confirmation retires it there.
  run lingeringRunnerBusyWithdrawsOnlyTheRetirementTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1)).then(jobCompletes)
      .then(retireJobDone).then(withdrawRetirement)
      .expect(a.phase == BUSY and not(a.retireRequested) and a.job == 1 and a.vmRunning)
      .expect(not(canIssueNext(a)) and canRetireJobDone(a, w))
      .then(retireJobDone).then(runnerExited).expect(a.phase == FINISHED and a.retireRequested)
      .then(confirmRetirement).expect(a.phase == RETIRING and allInvariants)
  }

  // GH-12: GitHub holds the busy attempt's runner no more, and neither its job's completion nor
  // its exit was recorded (a leaked runner removed by its id: the completion of a job it ran is
  // then refused by the settled registration). The runner may still linger in the VM, so the
  // retirement passes P11, which confirms it at once.
  run removedRunnerRetiresABusyAttemptTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1))
      .expect(not(canRetireJobDone(a, w)))
      .then(runnerDeregistered)
      .expect(a.phase == BUSY and not(w.jobOver) and canRetireJobDone(a, w))
      .then(retireJobDone).expect(a.phase == BUSY and a.retireRequested and allInvariants)
      .then(confirmRetirement).expect(a.phase == RETIRING and allInvariants)
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // GH-12: the removal says nothing of how a finished attempt's job ended: with no completion
  // recorded it is retired `guest_died`, never `job_done`.
  run removedRunnerIsNoCompletionTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1)).then(runnerExited)
      .then(runnerDeregistered)
      .expect(not(canRetireJobDone(a, w)) and canRetireExitedMidJob(a, w.jobOver))
  }

  // GH-12: a job that completed and whose runner exited is retired at once, in either order.
  run exitAndCompletionRetireAtOnceTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1)).then(runnerExited)
      .expect(not(canRetireJobDone(a, w)))
      .then(jobCompletes).then(retireJobDone)
      .expect(a.phase == RETIRING and not(a.retireRequested) and allInvariants)
  }

  // GH-12, the second part: the runner exited before any job was bound: its retirement waits
  // for its removal by id, and only the answer stops the VM.
  run exitWithoutJobWaitsForDeregistrationTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(runnerExited)
      .expect(a.phase == FINISHED and a.job == NONE)
      .then(requestRetirement)
      .expect(a.phase == FINISHED and a.retireRequested and not(canIssueNext(a)))
      .then(confirmRetirement).expect(a.phase == RETIRING and allInvariants)
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // GH-12: the runner exited under its job and the completion never came: the same wait.
  run exitMidJobWaitsForDeregistrationTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1)).then(runnerExited)
      .then(retireExitedMidJob)
      .expect(a.phase == FINISHED and a.retireRequested and not(canIssueNext(a)))
      .then(confirmRetirement).expect(a.phase == RETIRING and allInvariants)
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // GH-12: a short job, its start and its end read only after the runner's exit: the attempt binds
  // nothing, stays finished, and is retired `job_done` after the removal's answer.
  run lateJobRetiredDoneAfterDeregistrationTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(runnerExited)
      .expect(a.phase == FINISHED and a.job == NONE and not(canBindJob(a)))
      .expect(not(canRetireJobDone(a, w)))
      .then(jobCompletes).expect(canRetireJobDone(a, w) and not(canRetireExitedMidJob(a, w.jobOver)))
      .then(retireJobDone)
      .expect(a.phase == FINISHED and a.retireRequested and not(canIssueNext(a)) and allInvariants)
      .then(confirmRetirement).expect(a.phase == RETIRING and a.job == NONE and allInvariants)
      .then(issueNext).then(ok)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // GH-12, I21: a busy answer to that removal withdraws the retirement alone.
  run lateJobBusyWithdrawsOnlyTheRetirementTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(runnerExited).then(jobCompletes)
      .then(retireJobDone).then(withdrawRetirement)
      .expect(a.phase == FINISHED and not(a.retireRequested) and a.vmRunning)
      .expect(canRetireJobDone(a, w) and allInvariants)
  }

  // GH-12: only the late job's start was read: retired `guest_died`, with the same wait.
  run lateStartAloneWaitsForDeregistrationTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(runnerExited).then(retireExitedMidJob)
      .expect(a.phase == FINISHED and a.job == NONE and a.retireRequested and not(canIssueNext(a)))
      .then(confirmRetirement).expect(a.phase == RETIRING and allInvariants)
  }

  // GH-12: neither a quarantined attempt nor one already retiring, its cleanup held or not, is
  // retired by the grace.
  run graceRetiresNothingElseTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1)).then(jobCompletes)
      .then(quarantineCommand)
      .expect(a.phase == QUARANTINED and not(canRetireJobDone(a, w))
        and not(canRetireExitedMidJob(a, w.jobOver)) and not(canRequestRetirement(a)))
  }

  run graceRetiresNoHeldCleanupTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1)).then(runnerExited)
      .then(jobCompletes).then(retireJobDone).expect(not(canRetireJobDone(a, w)))
      .then(issueNext).then(ok).then(issueNext).then(ok).then(issueNext)
      .then(holdCleanup).then(adopt)
      .expect(a.hold and a.phase == DELETING and not(canRetireJobDone(a, w))
        and not(canRetireExitedMidJob(a, w.jobOver)))
  }

  // GH-12, negative control: a busy attempt retired before its job is known over (forced here:
  // `retireJobDone` reads `jobOver`), then confirmed, stops the VM under its job.
  run busyRetiredBeforeItsJobIsOverIsFlaggedTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1))
      .then(commit("command", { ...a, retireRequested: true }, g))
      .expect(not(busyRetiredOnlyOnceJobOver))
      .then(confirmRetirement)
      .expect(a.phase == RETIRING and not(jobNeverStoppedUnderItsRunner))
  }

  // GH-12, negative control: a busy attempt retired at once once its job is over, skipping the
  // deregistration of the runner that may linger in its VM.
  run lingeringRunnerStoppedAtOnceIsFlaggedTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(bindJobWith(1)).then(jobCompletes)
      .then(commit("command", retire(a), g))
      .expect(a.phase == RETIRING and not(i21DeregisterBeforeStop))
  }

  // GH-12, negative control: the rule before GH-12, which stopped the VM of a runner that
  // exited without a job at once, its runner still listed.
  run exitWithoutJobStoppedAtOnceIsFlaggedTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(runnerExited)
      .then(commit("command", retire(a), g))
      .expect(a.phase == RETIRING and not(exitWithoutJobDeregisteredFirst))
  }

  // GH-12, negative control: `job_done` granted at once to a finished attempt that bound no job,
  // on the registration's word alone.
  run lateJobStoppedAtOnceIsFlaggedTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(runnerExited).then(jobCompletes)
      .then(commit("command", retire(a), g))
      .expect(a.phase == RETIRING and not(exitWithoutJobDeregisteredFirst))
  }

  // KER-04G, positive control of `i21DeregisterBeforeStop`: the invariant flags a retirement
  // that skips the deregistration (forced here by retiring a listening runner directly, which
  // no action allows; before KER-04G `requestRetirement` in Backoff did the same).
  run stopBeforeDeregistrationIsFlaggedTest = {
    initWith(1, 1).then(prepareAtOnceWith(1, true)).then(recordJitHandle).then(issueNext)
      .then(ok).expect(a.phase == LISTENING)
      .then(commit("command", retire(a), g))
      .expect(a.phase == RETIRING and not(i21DeregisterBeforeStop))
  }

  // ADR 0076: a quarantined VM whose runner may still be registered is stopped only after
  // the deregistration answered; before ADR 0076 the stop was issued at once (a violation of
  // `i21DeregisterBeforeStop` once the invariant covers quarantine stops).
  run quarantineStopWaitsForDeregistrationTest = {
    initWith(1, 1).then(toPrepared).then(toListening)
      .then(quarantineCommand)
      .expect(a.phase == QUARANTINED and a.vmRunning and a.dereg == "requested")
      .expect(not(canIssueNext(a)))
      .then(confirmRetirement)
      .expect(a.phase == QUARANTINED and a.dereg == "confirmed" and allInvariants)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // ADR 0076: GitHub answered busy (a job runs on the runner): the quarantined VM keeps
  // running and is never stopped under the job; once the runner is seen exiting, it is.
  run quarantineStopBusyKeepsRunningTest = {
    initWith(1, 1).then(toPrepared).then(toListening)
      .then(quarantineCommand).then(withdrawRetirement)
      .expect(a.phase == QUARANTINED and a.dereg == "busy" and a.vmRunning)
      .expect(not(canIssueNext(a)))
      .then(runnerExited).expect(a.phase == QUARANTINED and a.runnerExited)
      .then(issueNext).expect(a.pending == STOP_VM and allInvariants)
  }

  // ADR 0076, negative controls: a quarantine with no runner that could be registered (no JIT
  // issued, or the runner exited) stops at once, and so does one whose VM was already stopped
  // or whose job is live (it waits for the job instead, as before).
  run quarantineStopWithoutRegistrationNeedsNoDeregistrationTest = {
    initWith(1, 1).then(toPrepared).then(quarantineCommand)
      .expect(a.dereg == "none")
      .then(issueNext).expect(a.pending == STOP_VM and i21DeregisterBeforeStop)
  }

  run quarantineStopAfterRunnerExitedNeedsNoDeregistrationTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(runnerExited)
      .then(quarantineCommand).expect(a.dereg == "none")
      .then(issueNext).expect(a.pending == STOP_VM and i21DeregisterBeforeStop)
  }

  // ADR 0076, positive control: the KER-04F stop, issued at once for a quarantined VM whose
  // runner may still be registered (forced here: no action issues it now), is flagged.
  run quarantineStopBeforeDeregistrationIsFlaggedTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(quarantineCommand)
      .then(commitWorld("saga", { ...a, pending: STOP_VM, tries: a.tries + 1 }, w, g))
      .expect(a.pending == STOP_VM and not(i21DeregisterBeforeStop))
  }

  // VER-01F: a clone whose lost reply took effect, and whose VM someone then removed, is
  // cloned afresh by its re-delivery: the reply carries the new VM's instance id.
  run cloneAnsweredAfterRemovalTest = {
    initWith(1, 1).then(issueNext).then(replyLostWith(1, true))
      .then(vmReplacedOrRemovedWith(1, true)).expect(a.unknown and not(w.exists))
      .then(ok)
      .expect(a.phase == BOOTING and a.instance == 1 and w.exists and w.instance == 1
        and i10UnknownLeavesOnlyOnObservation and allInvariants)
  }

  // VER-01F, as DEC-07 left it: an operator's resolution and a policy's quarantine record no
  // vanish; only a recorded VM's absence does.
  run requarantineAfterResolutionTest = {
    initWith(1, 1).then(toPrepared).then(requestRetirement)
      .then(issueNext).then(ok).then(issueNext).then(replyProofRefusedAfterReplace)
      .expect(a.phase == QUARANTINED and not(a.vanished))
      .then(resolveQuarantine).expect(a.phase == RETIRING and not(a.vanished))
      .then(quarantineCommand)
      .expect(a.phase == QUARANTINED and not(a.vanished) and allInvariants)
  }

  /// The VM replaced behind our back, then the pending stop refused for its proof.
  action replyProofRefusedAfterReplace = vmReplacedOrRemovedWith(2, false).then(replyProofRefused)

  /// Retired from Prepared, its diagnostics exported and its VM stopped: the delete is issued,
  /// and not sent yet.
  action toDeleteIssued = toPrepared.then(requestRetirement)
    .then(issueNext).then(ok).then(issueNext).then(ok).then(issueNext)

  // CP-04C ("Deleting | present | active"): the run died with the delete issued and not sent.
  // Start-up holds the cleanup, then adopts: the delete stays in flight and unsent, and the
  // relay holds it; the inventory lists the VM and changes nothing. Released once GitHub
  // reports the runner offline or gone, the relay sends it and its answer deletes the VM.
  run heldCleanupUnsentDeleteWaitsForReleaseTest = {
    initWith(1, 1).then(toDeleteIssued)
      .expect(a.phase == DELETING and a.pending == DELETE_VM and not(a.sent))
      .then(holdCleanup).then(adopt)
      .expect(a.hold and a.epoch == 2 and a.pending == DELETE_VM and not(a.sent)
        and not(a.unknown))
      .expect(not(canRelaySend(a)) and not(canIssueNext(a)))
      .then(inventoryPresent)
      .expect(a.pending == DELETE_VM and not(a.sent) and w.exists and not(canRelaySend(a)))
      .then(releaseCleanup).expect(not(a.hold) and canRelaySend(a))
      .then(relaySend).then(ok)
      .expect(a.phase == DELETED and not(w.exists) and allInvariants)
  }

  // CP-04C: the run died with the delete sent. The adoption makes it Unknown, and the inventory,
  // which lists the VM, reads it not applied; the held cleanup issues it again only once
  // released, with the same proof and within the budget.
  run heldCleanupSentDeleteNotIssuedAgainTest = {
    initWith(1, 1).then(toDeleteIssued).then(relaySend)
      .then(holdCleanup).then(adopt)
      .expect(a.hold and a.unknown and a.pending == DELETE_VM)
      .then(inventoryPresent)
      .expect(a.phase == DELETING and a.pending == NO_DIRECTIVE and a.tries == 1 and a.hold
        and w.exists)
      .expect(not(canIssueNext(a)))
      .then(releaseCleanup)
      .then(issueNext).expect(a.pending == DELETE_VM and a.tries == 2)
      .then(relaySend).then(ok)
      .expect(a.phase == DELETED and not(w.exists) and allInvariants)
  }

  // CP-04C: a hold is taken only on a delete's cleanup, and once; it is released only once the
  // attempt is adopted under the run that took it.
  run holdOnlyOnADeleteTest = {
    initWith(1, 1).then(toPrepared)
      .expect(not(canHoldCleanup(a)) and not(canReleaseCleanup(a)))
      .then(requestRetirement).then(issueNext).then(ok).then(issueNext).then(ok).then(issueNext)
      .then(holdCleanup).expect(a.hold and not(canHoldCleanup(a)) and not(canReleaseCleanup(a)))
      .then(adopt).expect(a.hold and canReleaseCleanup(a))
  }

  // DP-10 with CP-04C: a held cleanup whose VM goes between `tart list` and its `tart get`.
  // Tart's own answer observes the absence the held delete asked for, so the delete is done
  // whoever removed the VM (ADR 0053), as a complete listing without it concludes; the hold
  // only stops mayfly sending or issuing a delete, and none is sent or issued while it holds.
  run heldCleanupVanishedBeforeGetIsDeletedTest = {
    initWith(1, 1).then(toDeleteIssued).then(relaySend).then(holdCleanup).then(adopt)
      .expect(a.hold and a.unknown and a.pending == DELETE_VM and w.exists)
      .then(vmVanishedBeforeGet)
      .expect(a.phase == DELETED and not(a.vanished) and not(w.exists) and a.hold
        and allInvariants)
      .then(close).expect(a.phase == CLOSED and allInvariants)
  }

  // CP-04C, negative control: a sink that ignores the hold (forced here: `relaySend` checks
  // it) sends the held delete, which then takes effect under a runner GitHub shows active.
  run holdIgnoredBySinkSendsTheDeleteTest = {
    initWith(1, 1).then(toDeleteIssued).then(holdCleanup).then(adopt)
      .then(commit("relay", { ...a, sent: true }, g))
      .expect(a.hold and a.sent and not(heldCleanupIssuesAndSendsNothing))
      .then(effectAppliedWith(1))
      .expect(not(w.exists) and a.hold)
  }

  // CP-04C, negative control: a saga that ignores the hold (forced here: `nextDirective`
  // checks it) issues the delete again once the inventory read the sent one not applied.
  run holdIgnoredBySagaIssuesTheDeleteAgainTest = {
    initWith(1, 1).then(toDeleteIssued).then(relaySend).then(holdCleanup).then(adopt)
      .then(inventoryPresent)
      .then(commitWorld("saga",
        { ...a, pending: DELETE_VM, unknown: false, sent: false, tries: a.tries + 1 },
        { ...w, applied: false }, g))
      .expect(a.hold and a.pending == DELETE_VM and not(heldCleanupIssuesAndSendsNothing))
  }

  // ---- a home given up (OPS-01C) ------------------------------------------------------------

  // a serving attempt given up with its home: lost, its VM left running, never deleted
  run abandonedAttemptIsLostAndItsVmLeftTest = {
    initWith(1, 1).then(toPrepared).then(toListening).then(abandon)
      .expect(a.phase == LOST and a.abandoned and w.exists and allInvariants)
      .then(close).expect(a.phase == CLOSED and w.exists and allInvariants)
  }

  // an unknown outcome is dropped unanswered, I10's one exception besides giving up
  run abandonedAttemptDropsAnUnknownOutcomeTest = {
    initWith(1, 1).then(issueNext).then(replyLostWith(1, true)).then(abandon)
      .expect(a.phase == LOST and not(a.unknown) and allInvariants)
  }

  // one that waited for its folder is given up with it: no listing gave the try back (CP-35)
  run abandonedDeleteThatWaitedForItsFolderTest = {
    toDelete.then(replyHomeUnseen).then(abandon)
      .expect(and { a.phase == LOST, idle(a), a.tries == 1, allInvariants })
      .then(close).expect(a.phase == CLOSED and allInvariants)
  }
  run abandonedVerificationThatWaitedForItsFolderTest = {
    toVerification.then(relaySend).then(replyHomeUnseen).then(abandon)
      .expect(and { a.phase == LOST, idle(a), a.tries == 1, allInvariants })
  }

  // given up while its question is open: on its way, and after nobody answered it
  run abandonedVerificationWithAnOpenQuestionTest = {
    toVerification.then(relaySend).then(abandon).expect(a.phase == LOST and idle(a) and allInvariants)
  }
  run abandonedVerificationNobodyAnsweredTest = {
    toVerification.then(relaySend).then(directiveTimeoutWith(1, false)).expect(a.unknown).then(abandon)
      .expect(and { a.phase == LOST, idle(a), not(a.unknown), allInvariants })
  }

  // an answer that comes after it is about nothing that is pending any more
  run noHomeUnseenIsHeardAfterTheAbandonmentTest = {
    toDelete.then(relaySend).then(abandon).then(replyHomeUnseen.fail())
  }

  run takingUpAnAbandonedAttemptIsFlaggedTest = {
    initWith(1, 1).then(toPrepared).then(abandon)
      .then(commit("command", retire(a), g))
      .expect(not(abandonedStaysGivenUp))
  }
}

/**
 * Named runs of `lifecycle` as scripted step relations, so `quint run --mbt` exports each as an
 * ITF regression trace carrying the action and picks of every step (ver §6.2; the pattern of
 * `event_store_traces`). The conformance driver (VER-01) replays them against the `Attempt`
 * aggregate in `mayfly-conformance`'s tests, without Node. A script is a `List[Stim]`, one step
 * per stimulus; `recorded` turns each stimulus' arguments into picks named as the model's own
 * relations name them (`fresh`, `claim`, `applied`, `job`, `other`, `removed`, `instance`,
 * `activated`), and its `any` makes the model action taken `mbt::actionTaken`.
 *
 * The scripts follow the `run`s of `lifecycle` of the same name. Four of them reproduced the
 * divergences the first replays found between the model and the aggregate (VER-01); VER-01F
 * resolved each and keeps its script as a regression trace (`unknownStopResolvedByListing`,
 * `confirmRetirementInBackoff`, `cloneAnsweredAfterRemoval`, and `requarantineAfterVanished`,
 * renamed `requarantineAfterResolution` when DEC-07 made a vanish close the attempt).
 *
 * Each trace is regenerated into `formal/traces/regression/` from the repository root (the
 * scripts are deterministic; the seed is recorded for byte-for-byte freshness, VER-01):
 *
 *   npx --prefix formal --no -- quint run --backend typescript --main lifecycle_traces \
 *     --init tinit --step <script> --max-steps <its length> --mbt --seed 0x5ce1 \
 *     --invariant allInvariants --out-itf formal/traces/regression/lifecycle-<script>.itf.json \
 *     formal/lifecycle.qnt
 */
module lifecycle_traces {
  import lifecycle as L

  /// The `allInvariants` of the model, checked on every exported state.
  val allInvariants = L::allInvariants

  /// The script's position: the stimulus it takes next.
  var pc: int

  /// One stimulus: the action's name in `step` and every argument any action takes.
  type Stim = {
    kind: str, fresh: int, claim: int, applied: bool, job: int, other: int, removed: bool,
    instance: int, activated: bool,
  }

  pure val S0: Stim = {
    kind: "", fresh: 1, claim: 3, applied: true, job: 1, other: 1, removed: false, instance: 1,
    activated: false,
  }

  pure def s(kind: str): Stim = { ...S0, kind: kind }

  pure val ISSUE = s("issueNext")
  /// The success reply of the scenarios (`ok`: instance 1, a guest claiming 3).
  pure val OK = s("replySucceeded")
  pure def lost(applied: bool): Stim = { ...S0, kind: "replyLost", applied: applied }
  /// The pending directive took effect with no reply (instance 1 for a clone).
  pure val APPLIED = s("effectApplied")
  pure val SENT = s("relaySend")
  pure def timedOut(applied: bool): Stim = { ...S0, kind: "directiveTimeout", applied: applied }
  pure def replaced(other: int, removed: bool): Stim =
    { ...S0, kind: "vmReplacedOrRemoved", other: other, removed: removed }
  pure def prepare(activated: bool): Stim = { ...S0, kind: "prepareAtOnce", activated: activated }
  pure def getFailed(removed: bool): Stim = { ...S0, kind: "getFailed", removed: removed }

  pure val TO_PREPARED = [ISSUE, OK, ISSUE, OK, ISSUE, OK]
  pure val TO_LISTENING = [s("beginActivation"), ISSUE, OK, s("recordJitHandle"), ISSUE, OK]
  /// Prepared, then retired: diagnostics exported, and the stop issued.
  pure val TO_STOPPING = TO_PREPARED.concat([s("requestRetirement"), ISSUE, OK, ISSUE])

  pure val HAPPY_PATH = TO_PREPARED.concat(TO_LISTENING).concat([
    s("bindJob"), s("runnerExited"), s("requestRetirement"), ISSUE, OK, ISSUE, OK, ISSUE, OK,
    s("close"),
  ])
  /// CP-02: a clone sent and timed out is Unknown, never cloned, and the inventory resolves it.
  pure val TIMEOUT_IS_UNKNOWN_NEVER_SUCCESS =
    [ISSUE, SENT, timedOut(true), s("inventoryPresent")]
  pure val UNKNOWN_CLONE_RESOLVED_BY_INVENTORY =
    [ISSUE, lost(true), s("adopt"), s("inventoryPresent")]
  /// CP-04D: a clone sent and cloned when the run died: the adoption makes it Unknown and the
  /// recovery inventory resolves it, then the boot is issued.
  pure val CLONE_IN_FLIGHT_AT_CRASH_RESOLVED_AT_RECOVERY =
    [ISSUE, SENT, APPLIED, s("adopt"), s("inventoryPresent"), ISSUE]
  /// CP-04D: a clone sent that never took effect: the recovery inventory's absence backs it
  /// off and the retry clones the same name.
  pure val CLONE_IN_FLIGHT_AT_CRASH_ABSENT_RETRIES =
    [ISSUE, SENT, s("adopt"), s("inventoryAbsent"), ISSUE]
  /// CP-04D: a clone not recorded sent when the run died stays in flight at the adoption; the
  /// relay sends it under the new epoch and its answer is recorded.
  pure val HELD_CLONE_AT_CRASH_SENT_AFTER_ADOPTION =
    [ISSUE, APPLIED, s("adopt"), SENT, OK]
  /// CP-04D: the retry after an absence finds the name taken by a clone of the killed run that
  /// landed late; answered Unknown, it is resolved by the inventory, not retired.
  pure val LATE_CLONE_ADOPTED_BY_OBSERVATION = [
    ISSUE, SENT, s("adopt"), s("inventoryAbsent"), ISSUE, { ...S0, kind: "lateCloneLands", fresh: 2 },
    lost(false), s("inventoryPresent"),
  ]
  pure val STAGE_FAILURE_BACKS_OFF_THEN_RETIRES =
    [ISSUE, s("replyRefused"), ISSUE, s("replyRefused")]
  pure val GUEST_REJECTED_IS_QUARANTINED = [
    ISSUE, OK, ISSUE, OK, ISSUE, s("replyGuestRejected"), ISSUE, OK, s("resolveQuarantine"),
    ISSUE,
  ]
  pure val LAUNCH_UNKNOWN_NEVER_SERVES = TO_PREPARED.concat([
    s("beginActivation"), ISSUE, OK, s("recordJitHandle"), ISSUE, s("replyLaunchUnknown"),
    s("requestRetirement"), s("confirmRetirement"),
  ])
  pure val RETIREMENT_WAITS_FOR_DEREGISTRATION = TO_PREPARED.concat(TO_LISTENING).concat([
    s("requestRetirement"), s("withdrawRetirement"), s("requestRetirement"), s("bindJob"),
  ])
  pure val REPLACED_VM_QUARANTINES_ON_DELETE = TO_PREPARED.concat([
    s("requestRetirement"), ISSUE, OK, ISSUE, OK, ISSUE, replaced(2, false),
    s("replyProofRefused"),
  ])
  pure val ADOPT_DURING_LAUNCH_NEVER_SERVES = TO_PREPARED.concat([
    s("beginActivation"), ISSUE, OK, s("recordJitHandle"), ISSUE, s("adopt"), OK,
    s("requestRetirement"), s("confirmRetirement"),
  ])
  /// GH-12: the same runner took a job; busy withdraws the first retirement.
  pure val ORPHANED_RUNNER_RETIRED_AFTER_ITS_BUSY_ANSWER = TO_PREPARED.concat([
    s("beginActivation"), ISSUE, OK, s("recordJitHandle"), ISSUE, s("adopt"), OK,
    s("requestRetirement"), s("withdrawRetirement"), s("requestRetirement"),
    s("confirmRetirement"), ISSUE, OK, ISSUE,
  ])
  pure val DELETE_REFUSED_REPEATEDLY_QUARANTINES = TO_PREPARED.concat([
    s("requestRetirement"), ISSUE, OK, ISSUE, OK, ISSUE, s("replyRefused"), ISSUE,
    s("replyRefused"),
  ])
  pure val DELETE_LOST_THEN_ANSWERED_DELETED = TO_PREPARED.concat([
    s("requestRetirement"), ISSUE, OK, ISSUE, OK, ISSUE, lost(true), OK, s("close"),
  ])
  pure val STOP_OF_VANISHED_VM_IS_CLOSED_AS_DESYNC =
    TO_STOPPING.concat([replaced(1, true), s("replyTargetAbsent"), s("close")])
  /// DEC-07: a start whose cloned VM vanished.
  pure val START_OF_VANISHED_VM_IS_CLOSED_AS_DESYNC =
    [ISSUE, OK, replaced(1, true), ISSUE, s("replyTargetAbsent")]
  /// DEC-07: the inventory finds a listening attempt's VM gone.
  pure val INVENTORY_FINDS_VANISHED_VM = TO_PREPARED.concat(TO_LISTENING).concat([
    replaced(1, true), s("inventoryAbsent"), s("close"),
  ])
  /// DEC-07: a quarantined attempt whose VM vanishes under its stop.
  pure val QUARANTINED_VM_VANISHED_IS_CLOSED = [
    ISSUE, OK, ISSUE, OK, ISSUE, s("replyGuestRejected"), ISSUE, replaced(1, true),
    s("replyTargetAbsent"),
  ]
  /// DEC-07: a replaced VM keeps the attempt quarantined until it goes.
  pure val MISMATCHED_VM_STAYS_QUARANTINED = TO_PREPARED.concat([
    replaced(2, false), s("inventoryPresent"), ISSUE, s("replyProofRefused"),
    s("inventoryPresent"), replaced(2, true), s("inventoryAbsent"),
  ])
  /// DP-10: a listening attempt's VM vanishes between the listing and its get.
  pure val VM_VANISHED_BEFORE_GET_IS_OBSERVED_ABSENT = TO_PREPARED.concat(TO_LISTENING).concat([
    s("vmVanishedBeforeGet"), s("close"),
  ])
  /// DP-10: our own delete takes the VM between the inventory's list and get.
  pure val DELETE_BETWEEN_LIST_AND_GET_IS_DELETED = TO_STOPPING.concat([
    OK, ISSUE, s("vmVanishedBeforeGet"), s("close"),
  ])
  /// DP-10: any other get failure concludes nothing, the VM there or gone.
  pure val GET_FAILURE_CONCLUDES_NOTHING = TO_STOPPING.concat([
    getFailed(false), getFailed(true), s("inventoryAbsent"),
  ])
  /// DEC-07: incomplete listings conclude nothing; the complete one decides.
  pure val INCOMPLETE_LISTING_CONCLUDES_NOTHING = TO_STOPPING.concat([
    replaced(1, true), s("listingIncomplete"), s("listingIncomplete"), s("inventoryAbsent"),
  ])
  pure val ACTIVATION_AT_ONCE = [
    prepare(true), s("recordJitHandle"), ISSUE, OK, s("bindJob"), s("vmObservedStopped"),
  ]

  // The divergences VER-01 found and VER-01F resolved (see the module docs).
  /// A stop whose reply was lost, resolved by a listing showing the VM stopped.
  pure val UNKNOWN_STOP_RESOLVED_BY_LISTING =
    TO_STOPPING.concat([lost(true), s("inventoryPresent"), ISSUE])
  /// A retirement requested while activating, confirmed after the fresh verification failed.
  pure val CONFIRM_RETIREMENT_IN_BACKOFF = [
    prepare(true), s("recordJitHandle"), s("adopt"), s("requestRetirement"), ISSUE,
    s("replyRefused"), s("confirmRetirement"),
  ]
  /// A retirement requested after a launch of unknown outcome, confirmed after the exit.
  pure val CONFIRM_RETIREMENT_AFTER_EXIT = [
    prepare(true), s("recordJitHandle"), ISSUE, s("replyLaunchUnknown"),
    s("requestRetirement"), s("runnerExited"), s("confirmRetirement"),
  ]
  /// CP-17: a launch nobody answers, busy at first, retired on the removal's answer; its VM stopped.
  pure val UNANSWERED_LAUNCH_RETIRES_ON_THE_REMOVAL = [
    prepare(true), s("recordJitHandle"), ISSUE, s("relaySend"), timedOut(true),
    s("requestRetirement"), s("withdrawRetirement"), s("requestRetirement"),
    s("runnerDeregistered"), s("removalAnswered"), ISSUE, OK, ISSUE, OK,
  ]
  /// CP-17: the same across restarts: one during the launch, one before the answer, one after it.
  pure val UNANSWERED_LAUNCH_RETIRES_ACROSS_RESTARTS = [
    prepare(true), s("recordJitHandle"), ISSUE, s("relaySend"), s("adopt"),
    s("requestRetirement"), s("adopt"), s("runnerDeregistered"), s("removalAnswered"), ISSUE,
  ]
  /// CP-17: the exit of an unanswered launch's runner settles it; retired like an unbound exit.
  pure val EXIT_SETTLES_AN_UNANSWERED_LAUNCH = [
    prepare(true), s("recordJitHandle"), ISSUE, s("relaySend"), timedOut(true), s("runnerExited"),
    s("requestRetirement"), s("runnerDeregistered"), s("confirmRetirement"),
  ]
  /// CP-17: a verification is asked until the guest answers: past its deadline, held unsent over a
  /// restart, and after the next question was refused before it began.
  pure val VERIFICATION_ASKED_AGAIN = [
    ISSUE, OK, ISSUE, OK, ISSUE, SENT, timedOut(false), s("askAgain"), s("adopt"), SENT,
    s("replyNotBegun"), s("askAgain"), SENT, OK,
  ]
  /// CP-17: a verification nobody answers is given up after three questions that were carried out; one
  /// refused before it began is none of them, and a restart changes nothing of the count.
  pure val VERIFICATION_GIVEN_UP = [
    ISSUE, OK, ISSUE, OK, ISSUE, SENT, timedOut(false), s("askAgain"), SENT, s("adopt"),
    s("askAgain"), SENT, s("replyNotBegun"), s("askAgain"), SENT, s("giveUp"),
    ISSUE, s("replyRefused"), ISSUE, OK, ISSUE, OK, s("close"),
  ]
  /// CP-17: the answer that a question never began overtakes the record that it was sent, twice: it is none
  /// of the three, whatever is recorded afterwards.
  pure val VERIFICATION_REFUSED_BEFORE_RECORDED_SENT = [
    ISSUE, OK, ISSUE, OK, ISSUE, SENT, timedOut(false), s("askAgain"), s("replyNotBegun"), SENT,
    s("askAgain"), SENT, s("adopt"), s("askAgain"), s("replyNotBegun"), SENT, s("askAgain"), SENT,
    s("giveUp"), ISSUE,
  ]
  /// CP-17: the same while it holds a registration: GitHub's answer comes before the retirement.
  pure val VERIFICATION_GIVEN_UP_REGISTERED = [
    prepare(true), s("recordJitHandle"), s("adopt"), ISSUE, SENT, timedOut(false),
    s("askAgain"), SENT, s("askAgain"), SENT, s("giveUp"),
    s("runnerDeregistered"), s("confirmRetirement"), ISSUE,
  ]
  /// CP-17: a VM that stopped while its verification was in flight retires once that is unanswered and a
  /// listing shows the VM stopped; it is deleted without a stop.
  pure val STOPPED_VM_LISTED = [
    ISSUE, OK, ISSUE, OK, ISSUE, SENT, s("vmObservedStopped"), timedOut(false), s("stoppedVmListed"),
    ISSUE, OK, s("close"),
  ]
  /// CP-17: an export cut off by a restart is asked again; refused, it lets the stop go on.
  pure val EXPORT_ASKED_AGAIN = [
    ISSUE, OK, ISSUE, OK, ISSUE, OK, s("requestRetirement"), ISSUE, SENT, s("adopt"),
    s("askAgain"), SENT, s("replyRefused"), ISSUE,
  ]
  /// A clone whose reply was lost and whose VM was then removed, answered by a re-delivery.
  pure val CLONE_ANSWERED_AFTER_REMOVAL =
    [ISSUE, lost(true), replaced(1, true), OK]
  /// A quarantine resolved by an operator, then quarantined again by a policy: no vanish is
  /// recorded either way (VER-01F's `requarantineAfterVanished`, as DEC-07 left it).
  pure val REQUARANTINE_AFTER_RESOLUTION = TO_STOPPING.concat([
    replaced(2, false), s("replyProofRefused"), s("resolveQuarantine"), s("quarantineCommand"),
  ])

  // KER-04G: deregister before stop in Backoff (I21), see `i21DeregisterBeforeStop`.
  /// A launch of unknown outcome, a restart, and its fresh verification refused: Backoff in the
  /// activate stage with the registration held.
  pure val TO_BACKOFF_HOLDING_REGISTRATION = [
    prepare(true), s("recordJitHandle"), ISSUE, s("replyLaunchUnknown"), s("adopt"), ISSUE,
    s("replyRefused"),
  ]
  /// A retirement requested there waits for the deregistration; its confirmation stops the VM.
  pure val RETIREMENT_IN_BACKOFF_WAITS_FOR_DEREGISTRATION = TO_BACKOFF_HOLDING_REGISTRATION
    .concat([s("requestRetirement"), s("confirmRetirement"), ISSUE, OK, ISSUE])
  /// The activation's budget spent there requests the retirement instead of retiring at once.
  pure val STAGE_FAILURE_HOLDING_REGISTRATION_WAITS_FOR_DEREGISTRATION =
    TO_BACKOFF_HOLDING_REGISTRATION
      .concat([ISSUE, s("replyRefused"), s("confirmRetirement"), ISSUE, OK, ISSUE])

  // ADR 0076: the quarantine stop deregisters first, see `i21DeregisterBeforeStop`.
  /// A listening runner quarantined: the stop waits for the deregistration's confirmation.
  pure val QUARANTINE_STOP_WAITS_FOR_DEREGISTRATION = TO_PREPARED.concat(TO_LISTENING)
    .concat([s("quarantineCommand"), s("confirmRetirement"), ISSUE])
  /// A busy answer keeps the quarantined VM running until its runner is seen exiting.
  pure val QUARANTINE_STOP_BUSY_KEEPS_RUNNING = TO_PREPARED.concat(TO_LISTENING)
    .concat([s("quarantineCommand"), s("withdrawRetirement"), s("runnerExited"), ISSUE])

  // CP-04C: a held cleanup, see `heldCleanupIssuesAndSendsNothing`.
  /// Retired from Prepared: diagnostics exported, the VM stopped, the delete issued unsent.
  pure val TO_DELETE_ISSUED = TO_PREPARED.concat([s("requestRetirement"), ISSUE, OK, ISSUE, OK, ISSUE])
  /// An unsent delete held at the restart waits for the release, then is sent and answered.
  pure val HELD_CLEANUP_UNSENT_DELETE_WAITS_FOR_RELEASE = TO_DELETE_ISSUED.concat([
    s("holdCleanup"), s("adopt"), s("inventoryPresent"), s("releaseCleanup"), SENT, OK,
  ])
  /// A sent delete held at the restart, read not applied, is issued again only once released.
  pure val HELD_CLEANUP_SENT_DELETE_NOT_ISSUED_AGAIN = TO_DELETE_ISSUED.concat([
    SENT, s("holdCleanup"), s("adopt"), s("inventoryPresent"), s("releaseCleanup"), ISSUE, SENT,
    OK,
  ])
  /// DP-10 with CP-04C: a held sent delete whose VM goes between list and get is done.
  pure val HELD_CLEANUP_VANISHED_BEFORE_GET_IS_DELETED = TO_DELETE_ISSUED.concat([
    SENT, s("holdCleanup"), s("adopt"), s("vmVanishedBeforeGet"), s("close"),
  ])

  // GH-12: P12's grace, see `busyRetiredOnlyOnceJobOver` and `exitWithoutJobDeregisteredFirst`.
  /// A listening runner's job bound.
  pure val TO_BUSY = TO_PREPARED.concat(TO_LISTENING).concat([s("bindJob")])
  /// A job over whose runner lingers: retired after its deregistration, across a restart.
  pure val LINGERING_RUNNER_RETIRED_AFTER_ITS_JOB = TO_BUSY.concat([
    s("jobCompletes"), s("retireJobDone"), s("adopt"), s("confirmRetirement"), ISSUE, OK, ISSUE,
  ])
  /// A busy answer withdraws that retirement only; the next outlives the runner's late exit.
  pure val LINGERING_RUNNER_BUSY_WITHDRAWS_ONLY_THE_RETIREMENT = TO_BUSY.concat([
    s("jobCompletes"), s("retireJobDone"), s("withdrawRetirement"), s("retireJobDone"),
    s("runnerExited"), s("confirmRetirement"),
  ])
  /// A busy attempt whose runner GitHub holds no more, nothing else recorded.
  pure val REMOVED_RUNNER_RETIRES_A_BUSY_ATTEMPT = TO_BUSY.concat([
    s("runnerDeregistered"), s("retireJobDone"), s("confirmRetirement"), ISSUE, OK, ISSUE,
  ])
  /// A runner that exits without a job is deregistered before its VM is stopped.
  pure val EXIT_WITHOUT_JOB_WAITS_FOR_DEREGISTRATION = TO_PREPARED.concat(TO_LISTENING).concat([
    s("runnerExited"), s("requestRetirement"), s("confirmRetirement"), ISSUE, OK, ISSUE,
  ])
  /// A job whose start and end are read only after the exit: done, after the same wait.
  pure val LATE_JOB_RETIRED_DONE_AFTER_DEREGISTRATION = TO_PREPARED.concat(TO_LISTENING).concat([
    s("runnerExited"), s("jobCompletes"), s("retireJobDone"), s("confirmRetirement"),
    ISSUE, OK, ISSUE,
  ])
  /// A runner that exits under a job whose completion never comes: the same.
  pure val EXIT_MID_JOB_WAITS_FOR_DEREGISTRATION = TO_BUSY.concat([
    s("runnerExited"), s("retireExitedMidJob"), s("confirmRetirement"), ISSUE, OK, ISSUE,
  ])

  action tinit = {
    nondet name = Set(1).oneOf()
    nondet generation = Set(1).oneOf()
    all { L::initWith(name, generation), pc' = 0 }
  }

  /// One stimulus, its arguments recorded as the picks of `step`.
  action recorded(x: Stim): bool = {
    nondet fresh = Set(x.fresh).oneOf()
    nondet claim = Set(x.claim).oneOf()
    nondet applied = Set(x.applied).oneOf()
    nondet job = Set(x.job).oneOf()
    nondet other = Set(x.other).oneOf()
    nondet removed = Set(x.removed).oneOf()
    nondet instance = Set(x.instance).oneOf()
    nondet activated = Set(x.activated).oneOf()
    any {
      all { x.kind == "issueNext", L::issueNext },
      all { x.kind == "replySucceeded", L::replySucceededWith(fresh, claim) },
      all { x.kind == "replyRefused", L::replyRefused },
      all { x.kind == "replyNotBegun", L::replyNotBegun },
      all { x.kind == "replyProofRefused", L::replyProofRefused },
      all { x.kind == "replyTargetAbsent", L::replyTargetAbsent },
      all { x.kind == "replyGuestRejected", L::replyGuestRejected },
      all { x.kind == "replyLost", L::replyLostWith(fresh, applied) },
      all { x.kind == "effectApplied", L::effectAppliedWith(fresh) },
      all { x.kind == "lateCloneLands", L::lateCloneLandsWith(fresh) },
      all { x.kind == "relaySend", L::relaySend },
      all { x.kind == "directiveTimeout", L::directiveTimeoutWith(fresh, applied) },
      all { x.kind == "askAgain", L::askAgain },
      all { x.kind == "giveUp", L::giveUp },
      all { x.kind == "replyLaunchUnknown", L::replyLaunchUnknown },
      all { x.kind == "inventoryPresent", L::inventoryPresent },
      all { x.kind == "inventoryAbsent", L::inventoryAbsent },
      all { x.kind == "listingIncomplete", L::listingIncomplete },
      all { x.kind == "vmVanishedBeforeGet", L::vmVanishedBeforeGet },
      all { x.kind == "getFailed", L::getFailedWith(removed) },
      all { x.kind == "vmObservedStopped", L::vmObservedStopped },
      all { x.kind == "stoppedVmListed", L::stoppedVmListed },
      all { x.kind == "runnerExited", L::runnerExited },
      all { x.kind == "vmReplacedOrRemoved", L::vmReplacedOrRemovedWith(other, removed) },
      all { x.kind == "beginActivation", L::beginActivation },
      all { x.kind == "recordJitHandle", L::recordJitHandle },
      all { x.kind == "bindJob", L::bindJobWith(job) },
      all { x.kind == "jobCompletes", L::jobCompletes },
      all { x.kind == "runnerDeregistered", L::runnerDeregistered },
      all { x.kind == "requestRetirement", L::requestRetirement },
      all { x.kind == "retireJobDone", L::retireJobDone },
      all { x.kind == "retireExitedMidJob", L::retireExitedMidJob },
      all { x.kind == "confirmRetirement", L::confirmRetirement },
      all { x.kind == "removalAnswered", L::removalAnswered },
      all { x.kind == "withdrawRetirement", L::withdrawRetirement },
      all { x.kind == "quarantineCommand", L::quarantineCommand },
      all { x.kind == "adopt", L::adopt },
      all { x.kind == "holdCleanup", L::holdCleanup },
      all { x.kind == "releaseCleanup", L::releaseCleanup },
      all { x.kind == "resolveQuarantine", L::resolveQuarantine },
      all { x.kind == "close", L::close },
      all { x.kind == "prepareAtOnce", L::prepareAtOnceWith(instance, activated) },
    }
  }

  action script(S: List[Stim]): bool = all { pc < S.length(), recorded(S[pc]), pc' = pc + 1 }

  action happyPath = script(HAPPY_PATH)
  action timeoutIsUnknownNeverSuccess = script(TIMEOUT_IS_UNKNOWN_NEVER_SUCCESS)
  action unknownCloneResolvedByInventory = script(UNKNOWN_CLONE_RESOLVED_BY_INVENTORY)
  action cloneInFlightAtCrashResolvedAtRecovery =
    script(CLONE_IN_FLIGHT_AT_CRASH_RESOLVED_AT_RECOVERY)
  action cloneInFlightAtCrashAbsentRetries = script(CLONE_IN_FLIGHT_AT_CRASH_ABSENT_RETRIES)
  action heldCloneAtCrashSentAfterAdoption = script(HELD_CLONE_AT_CRASH_SENT_AFTER_ADOPTION)
  action lateCloneAdoptedByObservation = script(LATE_CLONE_ADOPTED_BY_OBSERVATION)
  action stageFailureBacksOffThenRetires = script(STAGE_FAILURE_BACKS_OFF_THEN_RETIRES)
  action guestRejectedIsQuarantined = script(GUEST_REJECTED_IS_QUARANTINED)
  action launchUnknownNeverServes = script(LAUNCH_UNKNOWN_NEVER_SERVES)
  action retirementWaitsForDeregistration = script(RETIREMENT_WAITS_FOR_DEREGISTRATION)
  action replacedVmQuarantinesOnDelete = script(REPLACED_VM_QUARANTINES_ON_DELETE)
  action adoptDuringLaunchNeverServes = script(ADOPT_DURING_LAUNCH_NEVER_SERVES)
  action deleteRefusedRepeatedlyQuarantines = script(DELETE_REFUSED_REPEATEDLY_QUARANTINES)
  action deleteLostThenAnsweredDeleted = script(DELETE_LOST_THEN_ANSWERED_DELETED)
  action stopOfVanishedVmIsClosedAsDesync = script(STOP_OF_VANISHED_VM_IS_CLOSED_AS_DESYNC)
  action startOfVanishedVmIsClosedAsDesync = script(START_OF_VANISHED_VM_IS_CLOSED_AS_DESYNC)
  action inventoryFindsVanishedVm = script(INVENTORY_FINDS_VANISHED_VM)
  action quarantinedVmVanishedIsClosed = script(QUARANTINED_VM_VANISHED_IS_CLOSED)
  action mismatchedVmStaysQuarantined = script(MISMATCHED_VM_STAYS_QUARANTINED)
  action incompleteListingConcludesNothing = script(INCOMPLETE_LISTING_CONCLUDES_NOTHING)
  action activationAtOnce = script(ACTIVATION_AT_ONCE)
  action unknownStopResolvedByListing = script(UNKNOWN_STOP_RESOLVED_BY_LISTING)
  action confirmRetirementInBackoff = script(CONFIRM_RETIREMENT_IN_BACKOFF)
  action confirmRetirementAfterExit = script(CONFIRM_RETIREMENT_AFTER_EXIT)
  action unansweredLaunchRetiresOnTheRemoval = script(UNANSWERED_LAUNCH_RETIRES_ON_THE_REMOVAL)
  action unansweredLaunchRetiresAcrossRestarts = script(UNANSWERED_LAUNCH_RETIRES_ACROSS_RESTARTS)
  action exitSettlesAnUnansweredLaunch = script(EXIT_SETTLES_AN_UNANSWERED_LAUNCH)
  action verificationAskedAgain = script(VERIFICATION_ASKED_AGAIN)
  action exportAskedAgain = script(EXPORT_ASKED_AGAIN)
  action verificationGivenUp = script(VERIFICATION_GIVEN_UP)
  action verificationRefusedBeforeRecordedSent = script(VERIFICATION_REFUSED_BEFORE_RECORDED_SENT)
  action verificationGivenUpRegistered = script(VERIFICATION_GIVEN_UP_REGISTERED)
  action stoppedVmListedRetires = script(STOPPED_VM_LISTED)
  action cloneAnsweredAfterRemoval = script(CLONE_ANSWERED_AFTER_REMOVAL)
  action requarantineAfterResolution = script(REQUARANTINE_AFTER_RESOLUTION)
  action retirementInBackoffWaitsForDeregistration =
    script(RETIREMENT_IN_BACKOFF_WAITS_FOR_DEREGISTRATION)
  action stageFailureHoldingRegistrationWaitsForDeregistration =
    script(STAGE_FAILURE_HOLDING_REGISTRATION_WAITS_FOR_DEREGISTRATION)
  action quarantineStopWaitsForDeregistration = script(QUARANTINE_STOP_WAITS_FOR_DEREGISTRATION)
  action quarantineStopBusyKeepsRunning = script(QUARANTINE_STOP_BUSY_KEEPS_RUNNING)
  action heldCleanupUnsentDeleteWaitsForRelease =
    script(HELD_CLEANUP_UNSENT_DELETE_WAITS_FOR_RELEASE)
  action heldCleanupSentDeleteNotIssuedAgain = script(HELD_CLEANUP_SENT_DELETE_NOT_ISSUED_AGAIN)
  action heldCleanupVanishedBeforeGetIsDeleted =
    script(HELD_CLEANUP_VANISHED_BEFORE_GET_IS_DELETED)
  action vmVanishedBeforeGetIsObservedAbsent = script(VM_VANISHED_BEFORE_GET_IS_OBSERVED_ABSENT)
  action deleteBetweenListAndGetIsDeleted = script(DELETE_BETWEEN_LIST_AND_GET_IS_DELETED)
  action getFailureConcludesNothing = script(GET_FAILURE_CONCLUDES_NOTHING)
  action lingeringRunnerRetiredAfterItsJob = script(LINGERING_RUNNER_RETIRED_AFTER_ITS_JOB)
  action lingeringRunnerBusyWithdrawsOnlyTheRetirement =
    script(LINGERING_RUNNER_BUSY_WITHDRAWS_ONLY_THE_RETIREMENT)
  action removedRunnerRetiresABusyAttempt = script(REMOVED_RUNNER_RETIRES_A_BUSY_ATTEMPT)
  action exitWithoutJobWaitsForDeregistration = script(EXIT_WITHOUT_JOB_WAITS_FOR_DEREGISTRATION)
  action exitMidJobWaitsForDeregistration = script(EXIT_MID_JOB_WAITS_FOR_DEREGISTRATION)
  action lateJobRetiredDoneAfterDeregistration =
    script(LATE_JOB_RETIRED_DONE_AFTER_DEREGISTRATION)
  action orphanedRunnerRetiredAfterItsBusyAnswer =
    script(ORPHANED_RUNNER_RETIRED_AFTER_ITS_BUSY_ANSWER)

}
