// -*- mode: Bluespec; -*-
/**
 * The image-store model (DP-07, ADR 0087): one image base on one host, the data plane's
 * registry entry for it (`rec`), the VM Tart lists under its name (`vm`), the job clones made
 * from it and the clone intents recorded before them, and the writers mayfly does not control (a
 * foreign VM created under the base's name, a modified disk). The Rust side is
 * `mayfly-adapter-tart`'s `images` (the state machine and recovery), `proof` (the clone and
 * delete proofs) and `provider::clone_vm`; the `ImageStore` contract and the fault cases of
 * `tests/tart/images.rs` pin it.
 *
 * Every action is one atomic step of the implementation: the registry writes a state before the
 * effect it permits, and a crash may fall between any two actions, so recovery (`recover*`)
 * reads only what persists: `rec` and the world. Checks read the world exactly (the file
 * identity, the fingerprint, the MAC and the stopped state are observations); a writer swapping
 * a directory between a check and its effect is outside the model, as it is outside the trust
 * model (ADR 0087: only root and the daemon's user may write `TART_HOME`, checked at start-up).
 * Clone lineage made outside mayfly is not modelled: Tart keeps none, and eviction cannot see it.
 *
 * Ghost state (`g`) records the facts at each clone and delete for the invariants and never
 * feeds a guard.
 *
 * The control plane's view (DP-08): `cp` is the outcome of the one `MaterialiseImage` the
 * placement manager issued for this base (`ImagePlacement`'s pending directive), and `seen` the
 * last image listing the data plane sent on the link (protocol 1.5, beside a complete
 * inventory). The listing lists the base only while it is Ready and passes the clone proof
 * (`TartImageStore::list`), and lists the VM under the name whatever its state (the
 * inventory). `link` holds the data plane's session (its run epoch: one session per run of
 * `mayflyd`), whether its run's recovery trusted the journal, whether the pending directive was
 * sent, the session it was sent in, and a ghost count of the directives issued. A new trusted
 * run (`newRun`) makes a directive an older run sent and left in flight `Unknown` at once
 * (owner, 2026-12-21, DP-08's decision B): no answer to it can come, since the data plane
 * answers only in the session it ran in, and a sent directive is not sent again in a later run
 * (recovery makes it `Unknown` before the relay starts; within a run the relay does re-send on
 * redelivery). A directive issued and not yet sent (held: safe
 * mode or no session) stays in flight, and the relay sends it under the new run (`send`). Two
 * exceptions keep the deadline rule, as in the Rust, which records the `Unknown` only in a
 * trusted recovery pass: a run in safe mode (`newSafeRun`; the invariant is scoped to trusted
 * runs) and a send recorded without its epoch (`PlacementDirectiveSent` v1, not modelled).
 * Observations are not ordered on the link (plan §3.2: no sequence number), so a listing may be read long after it
 * was taken, even after the base it shows Ready was evicted and a new materialisation of the
 * same name issued (`cpEvicted` closes that cycle). The inbox therefore resolves an `Unknown`
 * outcome to materialised only from a listing of a later session than the send, which comes
 * after both the directive's effect and any removal: a session that ends has finished or lost
 * every effect it ran as far as the registry goes (a child that survives a killed data plane
 * cannot write Ready; it can still be running as a Tart process, DP-08's residual: a half-done
 * pull or clone of a killed `mayflyd` is not reaped, and a directive issued again after the new
 * run records it not applied can overlap it), and an
 * eviction that removed an earlier base was resolved before this directive was issued (the
 * control plane issues nothing while a directive is pending). Neither the base nor a VM under its name listed
 * is `RecordNotApplied`, from any listing; anything else resolves nothing (ADR 0025: no outcome
 * asserted; P7: no new directive while unknown). The build is not tied to the directive: the
 * build actions are a superset of what a directive does, so any interleaving of the data
 * plane's work, crashes and recovery with the control plane's view is reached. A stale listing
 * can make `RecordNotApplied` wrong; the model reaches it, and it costs one more
 * `MaterialiseImage`, which the store makes a no-op on a Ready base: a residual, not a
 * violation, since no invariant claims a not-applied outcome exact.
 *
 * A materialised base can be gone afterwards (OPS-01C): a restart after `tart_home` moved finds
 * the new home without it, with that home's own registry (`homeMoved`), or an operator deletes
 * its VM by hand (`handDelete`, then `recoverAbsent`). The control plane records it lost
 * (`recordBaseLost`, `ImagePlacement`'s `BaseLost`) from a listing of a later session than the
 * materialising send that shows neither the base nor a VM under its name, and may then issue
 * the materialisation again. A listing of the send's own session may predate the build and
 * proves no loss.
 */
module image_store {
  // ---- constants ----------------------------------------------------------------------------

  pure val ABSENT = "Absent"
  pure val RESERVED = "Reserved"
  pure val CLONING = "Cloning"
  pure val CUSTOMIZING = "Customizing"
  pure val VERIFYING = "Verifying"
  pure val READY = "Ready"
  pure val RETIRING = "Retiring"
  pure val QUARANTINED = "Quarantined"

  /// Job clones (attempts' VMs) that may be made from the base.
  pure val JOBS = Set(1, 2)

  /// The control plane's outcome of the base's `MaterialiseImage` (`ImagePlacement`).
  pure val CP_IDLE = "Idle"
  pure val CP_IN_FLIGHT = "InFlight"
  pure val CP_UNKNOWN = "Unknown"
  pure val CP_MATERIALISED = "Materialised"
  pure val CP_NOT_APPLIED = "NotApplied"

  // ---- state --------------------------------------------------------------------------------

  type Entry = { state: str, identity: bool }
  type Vm = { exists: bool, ours: bool, running: bool, intact: bool }
  type Facts = {
    owned: bool, ready: bool, integrity: bool, stopped: bool, noDeps: bool, quarantined: bool,
  }
  type Ghost = {
    clonedWith: Set[Facts], deletedWith: Set[Facts],
    materialisedWith: Set[Materialisation], issuedWhileUnknown: bool, lostWith: Set[Loss],
  }
  /// A base the control plane recorded lost: whether the listing it rests on is of a later
  /// session than the materialising send, and what that listing showed.
  type Loss = { later: bool, listed: bool, vmListed: bool }
  /// A materialisation the control plane recorded: the facts of the observation it rests on,
  /// and whether that observation was made after the directive it resolves was issued.
  type Materialisation = { at: Facts, fresh: bool }
  /// The data plane's session (its run epoch), whether its run's recovery trusted the journal
  /// (a run in safe mode records nothing at start-up), whether the pending directive was sent,
  /// the session it was sent in, and how many directives were issued (ghost: it feeds no guard,
  /// only `fresh`).
  type Link = { session: int, trusted: bool, sent: bool, sentIn: int, issues: int }
  /// One image listing as the data plane sent it: whether it lists the base (Ready and proven),
  /// whether the inventory beside it lists a VM under the name, and the facts when it was taken.
  type Listing = {
    taken: bool, listed: bool, vmListed: bool, at: Facts, session: int, issue: int,
  }

  var rec: Entry
  var vm: Vm
  var clones: Set[int]
  var intents: Set[int]
  var g: Ghost
  var cp: str
  var seen: Listing
  var link: Link

  pure val NO_VM = { exists: false, ours: false, running: false, intact: false }
  /// The facts of a listing never taken: it lists nothing, so they are never read.
  pure val NO_FACTS: Facts = {
    owned: false, ready: false, integrity: false, stopped: true, noDeps: true, quarantined: false,
  }

  // ---- observations (what the implementation can check) -------------------------------------

  /// The VM under the name is the one recorded: file identity and MAC (`proof::identity_holds`).
  val identityHolds = vm.exists and vm.ours and rec.identity
  /// Its files are as fingerprinted when it became Ready (`proof::ready_for_clone`).
  val integrityHolds = vm.exists and vm.intact
  /// The facts an effect on the base is taken under.
  val facts: Facts = {
    owned: vm.exists and vm.ours,
    ready: rec.state == READY,
    integrity: integrityHolds,
    stopped: not(vm.running),
    noDeps: clones == Set(),
    quarantined: rec.state == QUARANTINED,
  }

  action init = all {
    rec' = { state: ABSENT, identity: false },
    vm' = NO_VM,
    clones' = Set(),
    intents' = Set(),
    g' = {
      clonedWith: Set(), deletedWith: Set(), materialisedWith: Set(), issuedWhileUnknown: false,
      lostWith: Set(),
    },
    cp' = CP_IDLE,
    seen' = {
      taken: false, listed: false, vmListed: false, at: NO_FACTS, session: 0, issue: 0,
    },
    link' = { session: 0, trusted: true, sent: false, sentIn: 0, issues: 0 },
  }

  action unchangedClones = all { clones' = clones, intents' = intents }

  // ---- the build (images::materialise) ------------------------------------------------------

  /// A name may be reserved: no entry, and a complete listing shows it absent.
  val canReserve = rec.state == ABSENT and not(vm.exists)

  /// CloneAllowed: Ready, the recorded identity holds, the fingerprint holds, stopped.
  def canJobClone(j: int): bool =
    not(intents.contains(j)) and rec.state == READY and identityHolds and integrityHolds
      and not(vm.running)

  /// DeleteAllowed: Ready (never Quarantined), the recorded identity holds, stopped, no recorded
  /// clone or intent exists.
  val canEvict = rec.state == READY and rec.identity and identityHolds and not(vm.running)
    and intents.intersect(clones) == Set()

  /// A complete listing shows the name absent: the entry is written `Reserved`.
  action reserve = all {
    cp' = cp, seen' = seen, link' = link,
    canReserve,
    rec' = { state: RESERVED, identity: false },
    vm' = vm, unchangedClones, g' = g,
  }

  /// `Cloning` is written before `tart clone`.
  action beginClone = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == RESERVED, not(vm.exists),
    rec' = { ...rec, state: CLONING },
    vm' = vm, unchangedClones, g' = g,
  }

  /// `tart clone <reference> <base>`: the VM exists, ours, unproven until its MAC is recorded.
  action cloneEffect = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == CLONING, not(vm.exists),
    vm' = { exists: true, ours: true, running: false, intact: true },
    rec' = rec, unchangedClones, g' = g,
  }

  /// Its own MAC and file identity recorded: `Customizing`.
  action prove = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == CLONING, vm.exists, vm.ours,
    rec' = { state: CUSTOMIZING, identity: true },
    vm' = vm, unchangedClones, g' = g,
  }

  /// One boot under the shim, after the fresh clone's content was verified.
  action boot = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == CUSTOMIZING, identityHolds, not(vm.running), vm.intact,
    vm' = { ...vm, running: true },
    rec' = rec, unchangedClones, g' = g,
  }

  /// The runner installed and checked, then `tart stop`, then `Verifying` written.
  action installAndStop = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == CUSTOMIZING, vm.running,
    vm' = { ...vm, running: false },
    rec' = { ...rec, state: VERIFYING },
    unchangedClones, g' = g,
  }

  /// Stopped, identity checked, the final fingerprint taken: `Ready`.
  action markReady = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == VERIFYING, identityHolds, not(vm.running),
    rec' = { ...rec, state: READY },
    vm' = { ...vm, intact: true },
    unchangedClones, g' = g,
  }

  // ---- job clones (provider::clone_vm) and their VMs ----------------------------------------

  /// Under the admission lock: revalidate (Ready, stopped, identity, fingerprint), record the
  /// intent, clone. CloneAllowed ⇒ Owned ∧ Ready ∧ IntegrityValid.
  action jobClone(j: int): bool = all {
    cp' = cp, seen' = seen, link' = link,
    canJobClone(j),
    intents' = intents.union(Set(j)),
    clones' = clones.union(Set(j)),
    g' = { ...g, clonedWith: g.clonedWith.union(Set(facts)) },
    rec' = rec, vm' = vm,
  }

  /// A crash after the intent was written and before (or during) `tart clone`: the clone may
  /// exist with no instance id recorded; the intent stays.
  action jobCloneIntentOnly(j: int): bool = all {
    cp' = cp, seen' = seen, link' = link,
    canJobClone(j),
    intents' = intents.union(Set(j)),
    clones' = clones,
    rec' = rec, vm' = vm, g' = g,
  }

  /// An attempt's VM is deleted (DeleteVm, with its own proof).
  action jobGone(j: int): bool = all {
    cp' = cp, seen' = seen, link' = link,
    clones.contains(j),
    clones' = clones.exclude(Set(j)), intents' = intents,
    rec' = rec, vm' = vm, g' = g,
  }

  // ---- eviction (images::evict) -------------------------------------------------------------

  /// Under the admission lock: identity, stopped, and no recorded clone or intent that still
  /// exists; `Retiring`, then `tart delete`. DeleteAllowed ⇒ Owned ∧ Stopped ∧ NoDeps.
  /// The first half of an eviction: `Retiring` is written (absent clones pruned); the delete is
  /// [`retire`], a separate step, so a crash between them is a state the model reaches.
  action evict = all {
    cp' = cp, seen' = seen, link' = link,
    canEvict,
    rec' = { ...rec, state: RETIRING },
    vm' = vm, clones' = clones, intents' = intents.intersect(clones), g' = g,
  }

  // ---- recovery after a crash (images::settle), from what persists ---------------------------

  /// `Reserved` or `Cloning` with a VM under the name: unproven, preserved, quarantined.
  action recoverUnproven = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state.in(Set(RESERVED, CLONING)), vm.exists,
    rec' = { ...rec, state: QUARANTINED },
    vm' = vm, unchangedClones, g' = g,
  }

  /// `Cloning` and the name absent on a complete listing: retry from `Reserved`.
  action recoverRetry = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == CLONING, not(vm.exists),
    rec' = { ...rec, state: RESERVED },
    vm' = vm, unchangedClones, g' = g,
  }

  /// `Customizing`, `Verifying` or `Retiring`, proven and still running (a crash while it was
  /// booted): stopped with `tart stop` first.
  action recoverStop = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state.in(Set(CUSTOMIZING, VERIFYING, RETIRING)), identityHolds, vm.running,
    vm' = { ...vm, running: false },
    rec' = rec, unchangedClones, g' = g,
  }

  /// The delete (`images::retire`), after an eviction's `Retiring` or in recovery from
  /// `Customizing`, `Verifying` or `Retiring`: proven, stopped, and no recorded clone or intent
  /// still listed (the same guard as eviction; by construction a base not Ready has none, and
  /// the implementation checks it all the same).
  action retire = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state.in(Set(CUSTOMIZING, VERIFYING, RETIRING)), identityHolds, not(vm.running),
    intents.intersect(clones) == Set(),
    g' = { ...g, deletedWith: g.deletedWith.union(Set(facts)) },
    vm' = NO_VM,
    rec' = { state: ABSENT, identity: false },
    unchangedClones,
  }

  /// A recorded base no longer listed: its entry is dropped (an observed complete absence).
  /// Clones made from it stay VMs, but are no dependents of any base rebuilt under the name
  /// (a new `base_id`), so they leave this base's books with it.
  action recoverAbsent = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state.in(Set(CUSTOMIZING, VERIFYING, RETIRING, READY)), not(vm.exists),
    rec' = { state: ABSENT, identity: false },
    vm' = vm, clones' = Set(), intents' = Set(), g' = g,
  }

  /// A recorded base whose identity no longer holds: quarantined, never deleted.
  action recoverChanged = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state.in(Set(CUSTOMIZING, VERIFYING, RETIRING, READY)), vm.exists, not(identityHolds),
    rec' = { ...rec, state: QUARANTINED },
    vm' = vm, unchangedClones, g' = g,
  }

  /// A Ready base whose fingerprint changed: quarantined at the next clone attempt.
  action quarantineTampered = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == READY, identityHolds, not(integrityHolds),
    rec' = { ...rec, state: QUARANTINED },
    vm' = vm, unchangedClones, g' = g,
  }

  // ---- a base gone after it was materialised (OPS-01C) ------------------------------------

  /// A new run after `tart_home` moved: its home holds neither the base nor its registry entry
  /// (each home has its own). A directive the old run sent is `Unknown`, as at any new run.
  action homeMoved = all {
    rec' = { state: ABSENT, identity: false },
    vm' = NO_VM,
    clones' = Set(), intents' = Set(),
    link' = { ...link, session: link.session + 1, trusted: true },
    cp' = if (cp == CP_IN_FLIGHT and link.sent) CP_UNKNOWN else cp,
    g' = g, seen' = seen,
  }

  /// The operator deletes the base's VM by hand.
  action handDelete = all {
    cp' = cp, seen' = seen, link' = link,
    vm.exists, vm.ours, not(vm.running),
    vm' = NO_VM,
    rec' = rec, unchangedClones, g' = g,
  }

  /// The inbox records a materialised base lost: nothing pending, and a listing of a later
  /// session than the materialising send shows neither the base nor a VM under its name. The
  /// placement is free to be materialised again.
  action recordBaseLost = all {
    cp == CP_MATERIALISED, seen.taken,
    seen.session > link.sentIn,
    not(seen.listed), not(seen.vmListed),
    cp' = CP_IDLE,
    g' = { ...g, lostWith: g.lostWith.union(Set({
      later: seen.session > link.sentIn, listed: seen.listed, vmListed: seen.vmListed,
    })) },
    seen' = seen, link' = link, unchangedStore,
  }

  // ---- writers mayfly does not control ------------------------------------------------------

  /// A foreign VM appears under the base's name.
  action foreignCreate = all {
    cp' = cp, seen' = seen, link' = link,
    not(vm.exists),
    vm' = { exists: true, ours: false, running: false, intact: false },
    rec' = rec, unchangedClones, g' = g,
  }

  /// The base's VM is deleted and a look-alike made in its place (another file identity).
  action replace = all {
    cp' = cp, seen' = seen, link' = link,
    vm.exists, vm.ours, not(vm.running),
    vm' = { exists: true, ours: false, running: false, intact: false },
    rec' = rec, unchangedClones, g' = g,
  }

  /// The base's disk is modified after it was fingerprinted.
  action tamper = all {
    cp' = cp, seen' = seen, link' = link,
    vm.exists, vm.intact,
    vm' = { ...vm, intact: false },
    rec' = rec, unchangedClones, g' = g,
  }

  /// An operator removes a VM that is not mayfly's (by hand, never mayfly).
  action foreignRemove = all {
    cp' = cp, seen' = seen, link' = link,
    vm.exists, not(vm.ours),
    vm' = NO_VM,
    rec' = rec, unchangedClones, g' = g,
  }

  /// An operator resolves a quarantine: the entry is dropped, the VM left to them.
  action operatorResolves = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == QUARANTINED,
    rec' = { state: ABSENT, identity: false },
    vm' = { ...vm, ours: false },
    clones' = Set(), intents' = Set(), g' = g,
  }

  // ---- the control plane's view of the materialisation (DP-08) ----------------------------

  /// What a listing taken now says: the base only while Ready, proven and intact
  /// (`TartImageStore::list`), and any VM under the name (the inventory).
  val listingNow: Listing = {
    taken: true,
    listed: rec.state == READY and identityHolds and integrityHolds,
    vmListed: vm.exists,
    at: facts,
    session: link.session,
    issue: link.issues,
  }

  action unchangedStore = all {
    rec' = rec, vm' = vm, clones' = clones, intents' = intents,
  }

  /// The placement manager issues `MaterialiseImage` and the relay sends it at once: never
  /// while an outcome is unknown (P7).
  action issue = all {
    cp.in(Set(CP_IDLE, CP_NOT_APPLIED)),
    cp' = CP_IN_FLIGHT,
    g' = { ...g, issuedWhileUnknown: g.issuedWhileUnknown or cp == CP_UNKNOWN },
    link' = { ...link, sent: true, sentIn: link.session, issues: link.issues + 1 },
    seen' = seen, unchangedStore,
  }

  /// The placement manager issues `MaterialiseImage` and the relay holds it unsent (safe mode,
  /// or no session yet): it did nothing, and it cannot time out (ADR 0025).
  action issueHeld = all {
    cp.in(Set(CP_IDLE, CP_NOT_APPLIED)),
    cp' = CP_IN_FLIGHT,
    g' = { ...g, issuedWhileUnknown: g.issuedWhileUnknown or cp == CP_UNKNOWN },
    link' = { ...link, sent: false, issues: link.issues + 1 },
    seen' = seen, unchangedStore,
  }

  /// The relay sends a held directive, in the current session (`RecordSent` records its epoch).
  action send = all {
    cp == CP_IN_FLIGHT, not(link.sent),
    link' = { ...link, sent: true, sentIn: link.session },
    cp' = cp, g' = g, seen' = seen, unchangedStore,
  }

  /// The outcome of a sent directive becomes unknown once its deadline passed unanswered (I10).
  /// Whether it took effect is not known.
  action answerLost = all {
    cp == CP_IN_FLIGHT, link.sent,
    cp' = CP_UNKNOWN,
    g' = g, seen' = seen, link' = link, unchangedStore,
  }

  /// The run ends and a new trusted one opens its session: the old session's writes to the
  /// registry ended with it (an orphaned Tart process may still run: DP-08's residual), and the
  /// run epoch rises. A directive the old run sent and
  /// left in flight is `Unknown` at once (DP-08's decision B, as CP-04D's adoption does for an
  /// attempt's directive): its answer cannot come. One held unsent stays in flight for `send`.
  action newRun = all {
    link' = { ...link, session: link.session + 1, trusted: true },
    cp' = if (cp == CP_IN_FLIGHT and link.sent) CP_UNKNOWN else cp,
    g' = g, seen' = seen, unchangedStore,
  }

  /// A new run whose recovery found the journal untrusted (safe mode): recovery returns before
  /// its pass, so it records nothing, and a directive the old run sent stays in flight until its
  /// deadline (`answerLost`) or a later trusted run (`newRun`). The Rust does the same
  /// (`Startup::recover` returns `SafeMode` before `pass`).
  action newSafeRun = all {
    link' = { ...link, session: link.session + 1, trusted: false },
    cp' = cp, g' = g, seen' = seen, unchangedStore,
  }

  /// The control plane evicts the materialised base and, the pin wanting it again, will issue
  /// a new materialisation of the same name: the cycle a stale listing could be read across.
  action cpEvicted = all {
    cp == CP_MATERIALISED,
    cp' = CP_IDLE,
    g' = g, seen' = seen, link' = link, unchangedStore,
  }

  /// The data plane's own answer to a directive it was sent, once its build is Ready (or a late
  /// one).
  action answer = all {
    cp.in(Set(CP_IN_FLIGHT, CP_UNKNOWN)), link.sent, listingNow.listed,
    cp' = CP_MATERIALISED,
    g' = { ...g, materialisedWith: g.materialisedWith.union(Set({ at: facts, fresh: true })) },
    seen' = seen, link' = link, unchangedStore,
  }

  /// The data plane lists its image store beside a complete inventory (a clean observer pass).
  action observe = all {
    seen' = listingNow,
    cp' = cp, g' = g, link' = link, unchangedStore,
  }

  /// The inbox resolves an unknown outcome from the last listing: the base listed Ready by a
  /// session later than the send, it was materialised; neither it nor a VM under its name
  /// listed, it was not applied; otherwise the outcome stays unknown.
  action resolve = all {
    cp == CP_UNKNOWN, seen.taken,
    if (seen.listed and seen.session > link.sentIn) all {
      cp' = CP_MATERIALISED,
      g' = {
        ...g,
        materialisedWith: g.materialisedWith.union(Set({
          at: seen.at, fresh: seen.issue == link.issues,
        })),
      },
    } else all {
      not(seen.vmListed),
      cp' = CP_NOT_APPLIED,
      g' = g,
    },
    seen' = seen, link' = link, unchangedStore,
  }

  action step = {
    nondet j = JOBS.oneOf()
    any {
      reserve, beginClone, cloneEffect, prove, boot, installAndStop, markReady,
      jobClone(j), jobCloneIntentOnly(j), jobGone(j),
      evict,
      recoverUnproven, recoverRetry, recoverStop, retire, recoverAbsent, recoverChanged,
      quarantineTampered,
      foreignCreate, replace, tamper, foreignRemove, operatorResolves,
      issue, issueHeld, send, answerLost, answer, observe, resolve, newRun, newSafeRun,
      cpEvicted, homeMoved, handDelete, recordBaseLost,
    }
  }

  /// The preparation of `lossStep`: a base built, Ready and answered for, at once, as
  /// `toReady` between `issue` and `answer` leaves it. Only from the initial state.
  action prepareMaterialised = all {
    link.issues == 0, rec.state == ABSENT, not(vm.exists),
    rec' = { state: READY, identity: true },
    vm' = { exists: true, ours: true, running: false, intact: true },
    unchangedClones,
    cp' = CP_MATERIALISED,
    link' = { ...link, sent: true, sentIn: link.session, issues: 1 },
    g' = { ...g, materialisedWith: g.materialisedWith.union(Set({
      at: { owned: true, ready: true, integrity: true, stopped: true, noDeps: true,
            quarantined: false },
      fresh: true,
    })) },
    seen' = seen,
  }

  /// A materialised base and what can take it away: after the preparation, the losses, the
  /// runs, the listings and the control plane's records, without the build. A loss takes more
  /// steps from `init` than a bounded check of `step` reaches.
  action lossStep = any {
    prepareMaterialised,
    handDelete, homeMoved, recoverAbsent, recoverChanged, quarantineTampered, tamper,
    foreignCreate, foreignRemove, reserve, beginClone,
    issue, issueHeld, send, answerLost, answer, observe, resolve, newRun, newSafeRun,
    cpEvicted, recordBaseLost,
  }

  // ---- invariants ---------------------------------------------------------------------------

  /// CloneAllowed(b) ⇒ Owned ∧ Ready ∧ IntegrityValid: every job clone was made under those.
  val cloneAllowedOnlyWhenOwnedReadyIntact =
    g.clonedWith.forall(f => f.owned and f.ready and f.integrity and f.stopped)

  /// DeleteAllowed(b) ⇒ Owned ∧ Stopped ∧ NoUnresolvedDependents, and never a quarantined
  /// base: every deletion of the base.
  val deleteAllowedOnlyWhenOwnedStoppedFree =
    g.deletedWith.forall(f => f.owned and f.stopped and f.noDeps and not(f.quarantined))

  /// Every clone that exists was recorded first (as an intent or a reference).
  val clonesRecorded = clones.subseteq(intents)

  /// The control plane records a materialisation (an answer, or a listing resolving an unknown
  /// outcome) only from a base observed Ready, ours and intact after the directive it resolves
  /// was issued (DP-08).
  val materialisedOnlyFromReady =
    g.materialisedWith.forall(m => m.fresh and m.at.owned and m.at.ready and m.at.integrity)

  /// P7: no `MaterialiseImage` is issued while the previous one's outcome is unknown.
  val noDirectiveWhileUnknown = not(g.issuedWhileUnknown)

  /// DP-08's decision B: in a run whose recovery trusted the journal, no directive sent in an
  /// earlier run is still in flight, waiting for an answer that cannot come; it is `Unknown`,
  /// resolvable by the new run's listing. Scoped to trusted runs as the Rust is: a run in safe
  /// mode records nothing at start-up (`newSafeRun`). A send recorded without its epoch
  /// (`PlacementDirectiveSent` v1) keeps the deadline rule in the Rust; the model has no such send.
  val noSentDirectiveOutlivesItsRun =
    not(link.trusted and cp == CP_IN_FLIGHT and link.sent and link.sentIn != link.session)

  /// A base is recorded lost only from a listing that comes after its materialisation and shows
  /// nothing of it: neither the base nor a VM under its name.
  val baseLostOnlyWhenGone =
    g.lostWith.forall(l => l.later and not(l.listed) and not(l.vmListed))

  // Every invariant of the model, so a new one cannot be left out of a stage.
  val allInvariants = and {
    cloneAllowedOnlyWhenOwnedReadyIntact,
    deleteAllowedOnlyWhenOwnedStoppedFree,
    clonesRecorded,
    materialisedOnlyFromReady,
    noDirectiveWhileUnknown,
    noSentDirectiveOutlivesItsRun,
    baseLostOnlyWhenGone,
  }

  // ---- scenarios ----------------------------------------------------------------------------

  action toReady = reserve.then(beginClone).then(cloneEffect).then(prove).then(boot)
    .then(installAndStop).then(markReady)

  // The build reaches Ready, a job clone is made from it, and once the job's VM is gone the
  // base is evicted.
  run buildCloneEvictTest = {
    init.then(toReady).expect(rec.state == READY and identityHolds)
      .then(jobClone(1)).expect(clones == Set(1))
      .expect(not(canEvict))
      .then(jobGone(1)).then(evict).expect(rec.state == RETIRING).then(retire)
      .expect(not(vm.exists) and allInvariants)
  }

  // A crash after the clone and before its MAC: the clone is preserved and quarantined, never
  // cloned from and never evicted.
  run crashAfterCloneQuarantinesTest = {
    init.then(reserve).then(beginClone).then(cloneEffect)
      .then(recoverUnproven).expect(rec.state == QUARANTINED and vm.exists)
      .expect(not(canJobClone(1)))
      .expect(not(canEvict))
  }

  // A crash while the base was booted: recovery stops it with `tart stop`, then retires it.
  run crashWhileBootedTest = {
    init.then(reserve).then(beginClone).then(cloneEffect).then(prove).then(boot)
      .expect(vm.running)
      .then(recoverStop).then(retire)
      .expect(rec.state == ABSENT and not(vm.exists) and allInvariants)
  }

  // A crash between `Retiring` and the delete: recovery deletes it; one whose VM a complete
  // listing no longer shows is settled by that absence.
  run crashWhileRetiringTest = {
    init.then(toReady).then(evict).expect(rec.state == RETIRING and vm.exists)
      .expect(not(canJobClone(1)))
      .then(retire).expect(rec.state == ABSENT and not(vm.exists) and allInvariants)
  }

  // A quarantined base whose identity still holds is never evicted.
  run quarantinedNeverEvictedTest = {
    init.then(toReady).then(tamper).then(quarantineTampered)
      .expect(identityHolds and not(canEvict))
  }

  // A crash while customizing: a proven, stopped base is retired and the build starts again.
  run crashWhileCustomizingRetiresTest = {
    init.then(reserve).then(beginClone).then(cloneEffect).then(prove)
      .then(retire).expect(rec.state == ABSENT and not(vm.exists))
      .then(toReady).expect(rec.state == READY and allInvariants)
  }

  // A crash after the clone intent and before the clone: the intent blocks eviction only while a
  // VM it names exists; with none listed, eviction proceeds.
  run lostIntentDoesNotBlockForeverTest = {
    init.then(toReady).then(jobCloneIntentOnly(1)).expect(intents == Set(1) and clones == Set())
      .then(evict).then(retire).expect(not(vm.exists) and allInvariants)
  }

  // A disk modified after Ready: no clone; the base is quarantined.
  run tamperedBaseIsNeverClonedTest = {
    init.then(toReady).then(tamper)
      .expect(not(canJobClone(1)))
      .then(quarantineTampered).expect(rec.state == QUARANTINED)
  }

  // A look-alike in the base's place is never evicted and never cloned from.
  run lookAlikeNeverTouchedTest = {
    init.then(toReady).then(replace)
      .expect(not(canEvict))
      .expect(not(canJobClone(1)))
      .then(recoverChanged).expect(rec.state == QUARANTINED and vm.exists)
  }

  // A foreign VM under the name is never reserved over.
  run foreignNameNeverReservedTest = {
    init.then(foreignCreate).expect(not(canReserve))
  }

  // The answer lost after the build reached Ready: a listing of a later session resolves the
  // unknown outcome to materialised, with no new directive. (`answerLost` is the outcome
  // becoming unknown at the deadline.)
  run listedReadyResolvesTest = {
    init.then(issue).then(toReady).then(answerLost).expect(cp == CP_UNKNOWN)
      .then(newRun).then(observe).then(resolve)
      .expect(cp == CP_MATERIALISED and allInvariants)
  }

  // A listing of the send's own session proves nothing positive: it may predate the effect.
  run sameSessionListingResolvesNothingTest = {
    init.then(issue).then(toReady).then(answerLost).then(observe)
      .expect(seen.listed)
      .then(resolve.fail())
  }

  // A stale listing: the base was Ready, then evicted, and a new materialisation of the same
  // name is issued and its answer lost; the old listing, read now, resolves nothing.
  run staleListingResolvesNothingTest = {
    init.then(issue).then(toReady).then(answer).then(observe).expect(seen.listed)
      .then(cpEvicted).then(evict).then(retire).expect(not(vm.exists))
      .then(issue).then(answerLost)
      .then(resolve.fail())
  }

  // A base left unproven by a crash (quarantined, never Ready) is listed as a VM but not as a
  // base: the outcome stays unknown.
  run notReadyResolvesNothingTest = {
    init.then(issue).then(reserve).then(beginClone).then(cloneEffect).then(answerLost)
      .then(recoverUnproven).then(observe)
      .expect(seen.vmListed and not(seen.listed))
      .then(resolve.fail())
  }

  // P7: while the outcome is unknown, the manager issues nothing for the base.
  run unknownHoldsTheNextDirectiveTest = {
    init.then(issue).then(answerLost).then(issue.fail())
  }

  // A base still Verifying when the listing is taken resolves nothing either.
  run verifyingResolvesNothingTest = {
    init.then(issue).then(reserve).then(beginClone).then(cloneEffect).then(prove).then(boot)
      .then(installAndStop).then(answerLost).then(observe)
      .expect(rec.state == VERIFYING and seen.vmListed and not(seen.listed))
      .then(resolve.fail())
  }

  // A crash mid-build: recovery stops and retires the half-made base, the listing shows
  // nothing under the name, the outcome is not applied, and only then a new directive builds
  // it. (`answerLost` stands for the outcome becoming unknown, as above.)
  run crashMidBuildTest = {
    init.then(issue).then(reserve).then(beginClone).then(cloneEffect).then(prove).then(boot)
      .then(answerLost).then(newRun).then(recoverStop).then(retire).then(observe)
      .then(resolve)
      .expect(cp == CP_NOT_APPLIED)
      .then(issue).then(toReady).then(answer)
      .expect(cp == CP_MATERIALISED and allInvariants)
  }

  // DP-08's decision B (owner, 2026-12-21): a materialisation sent when the run ended, whose
  // build reached Ready, is Unknown at the new run, before its deadline, and the new run's first
  // listing resolves it to materialised, with no new directive.
  run sentAtRestartListedResolvesTest = {
    init.then(issue).then(toReady).then(newRun)
      .expect(cp == CP_UNKNOWN and allInvariants)
      .then(observe).then(resolve)
      .expect(cp == CP_MATERIALISED and link.issues == 1 and allInvariants)
  }

  // Decision B: a materialisation sent when the run ended that never took effect is Unknown at
  // the new run; the listing shows neither the base nor a VM under its name, so it was not
  // applied, and only then is it issued again.
  run sentAtRestartAbsentNotAppliedTest = {
    init.then(issue).then(newRun).expect(cp == CP_UNKNOWN)
      .then(observe).then(resolve).expect(cp == CP_NOT_APPLIED)
      .then(issue).expect(cp == CP_IN_FLIGHT and link.issues == 2 and allInvariants)
  }

  // Decision B: a materialisation issued and held unsent when the run ended did nothing; it
  // stays in flight at the new run, the relay sends it under the new run's epoch, and its own
  // answer is recorded.
  run heldAtRestartSentUnderNewRunTest = {
    init.then(issueHeld).then(newRun)
      .expect(cp == CP_IN_FLIGHT and not(link.sent) and allInvariants)
      .then(send).expect(link.sentIn == link.session)
      .then(toReady).then(answer)
      .expect(cp == CP_MATERIALISED and link.issues == 1 and allInvariants)
  }

  // Decision B: the new run's listing taken while the base is still being built (a child of the
  // killed run cannot finish it) resolves nothing: the outcome stays unknown.
  run sentAtRestartNotReadyResolvesNothingTest = {
    init.then(issue).then(reserve).then(beginClone).then(cloneEffect).then(newRun)
      .then(recoverUnproven).then(observe)
      .expect(cp == CP_UNKNOWN and seen.vmListed and not(seen.listed))
      .then(resolve.fail())
  }

  // Decision B's exception: a run in safe mode records nothing at start-up, so a directive the
  // old run sent stays in flight (the invariant is scoped to trusted runs) until the next
  // trusted run makes it unknown.
  run safeRunKeepsSentInFlightTest = {
    init.then(issue).then(newSafeRun)
      .expect(cp == CP_IN_FLIGHT and link.sent and not(link.trusted) and allInvariants)
      .then(newRun).expect(cp == CP_UNKNOWN and allInvariants)
  }

  // A restart after `tart_home` moved: the new home's listing shows nothing of the materialised
  // base, it is recorded lost and materialised again in the new home.
  run baseLostWithItsHomeIsMaterialisedAgainTest = {
    init.then(issue).then(toReady).then(answer).expect(cp == CP_MATERIALISED)
      .then(homeMoved).then(observe).then(recordBaseLost).expect(cp == CP_IDLE)
      .then(issue).then(toReady).then(answer)
      .expect(cp == CP_MATERIALISED and link.issues == 2 and allInvariants)
  }

  // A base deleted by hand is recorded lost at the next run, and not from a listing of the
  // session that sent its materialisation.
  run handDeletedBaseIsLostAtTheNextRunTest = {
    init.then(issue).then(toReady).then(answer).then(handDelete).then(recoverAbsent)
      .then(observe).expect(not(seen.listed) and seen.session == link.sentIn)
      .then(newRun).then(observe).then(recordBaseLost)
      .expect(cp == CP_IDLE and allInvariants)
  }

  // A listing of the send's own session proves no loss.
  run sameSessionListingLosesNothingTest = {
    init.then(issue).then(toReady).then(answer).then(handDelete).then(recoverAbsent)
      .then(observe)
      .then(recordBaseLost.fail())
  }

  // A base still there is not lost.
  run presentBaseIsNotLostTest = {
    init.then(issue).then(toReady).then(answer).then(newRun).then(observe)
      .then(recordBaseLost.fail())
  }

  // A VM under its name that is not listed as a base (quarantined) is not lost either.
  run quarantinedBaseIsNotLostTest = {
    init.then(issue).then(toReady).then(answer).then(newRun)
      .then(tamper).then(quarantineTampered).then(observe)
      .expect(not(seen.listed) and seen.vmListed)
      .then(recordBaseLost.fail())
  }

  // The preparation of `lossStep` is a materialised base: it is lost and issued again.
  run preparedBaseIsLostAndIssuedAgainTest = {
    init.then(prepareMaterialised).expect(allInvariants and canJobClone(1))
      .then(homeMoved).then(observe).then(recordBaseLost).then(issue)
      .expect(cp == CP_IN_FLIGHT and link.issues == 2 and allInvariants)
  }

  // ---- negative controls: a guard dropped is caught by its invariant ------------------------

  /// An eviction that ignores the clones that depend on the base.
  action evictIgnoringDependents = all {
    cp' = cp, seen' = seen, link' = link,
    identityHolds, not(vm.running),
    g' = { ...g, deletedWith: g.deletedWith.union(Set(facts)) },
    vm' = NO_VM, rec' = { state: ABSENT, identity: false },
    clones' = clones, intents' = intents,
  }

  /// A clone that skips the fingerprint.
  action cloneIgnoringIntegrity(j: int): bool = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == READY, identityHolds, not(vm.running),
    intents' = intents.union(Set(j)), clones' = clones.union(Set(j)),
    g' = { ...g, clonedWith: g.clonedWith.union(Set(facts)) },
    rec' = rec, vm' = vm,
  }

  /// An eviction that skips the state guard: deletes a quarantined base.
  action evictQuarantined = all {
    cp' = cp, seen' = seen, link' = link,
    identityHolds, not(vm.running), intents.intersect(clones) == Set(),
    g' = { ...g, deletedWith: g.deletedWith.union(Set(facts)) },
    vm' = NO_VM, rec' = { state: ABSENT, identity: false },
    clones' = Set(), intents' = Set(),
  }

  /// An eviction by name: no ownership or identity proof.
  action evictByName = all {
    cp' = cp, seen' = seen, link' = link,
    vm.exists, not(vm.running), intents.intersect(clones) == Set(),
    g' = { ...g, deletedWith: g.deletedWith.union(Set(facts)) },
    vm' = NO_VM, rec' = { state: ABSENT, identity: false },
    clones' = Set(), intents' = Set(),
  }

  /// A listing that lists every VM under a base's name as a base, Ready or not.
  action observeAnyBase = all {
    seen' = { ...listingNow, listed: vm.exists },
    cp' = cp, g' = g, link' = link, unchangedStore,
  }

  /// A resolution that reads any listing as current, whatever session it came from.
  action resolveIgnoringSession = all {
    cp == CP_UNKNOWN, seen.taken, seen.listed,
    cp' = CP_MATERIALISED,
    g' = {
      ...g,
      materialisedWith: g.materialisedWith.union(Set({
        at: seen.at, fresh: seen.issue == link.issues,
      })),
    },
    seen' = seen, link' = link, unchangedStore,
  }

  /// A new run that keeps a sent directive in flight (before DP-08's decision B): it waits for
  /// an answer that cannot come, and no listing resolves it until its deadline.
  action restartKeepingInFlight = all {
    link' = { ...link, session: link.session + 1, trusted: true },
    cp' = cp, g' = g, seen' = seen, unchangedStore,
  }

  /// An issue that ignores an unknown outcome.
  action issueIgnoringUnknown = all {
    cp.in(Set(CP_IDLE, CP_NOT_APPLIED, CP_UNKNOWN)),
    cp' = CP_IN_FLIGHT,
    g' = { ...g, issuedWhileUnknown: g.issuedWhileUnknown or cp == CP_UNKNOWN },
    link' = { ...link, sent: true, sentIn: link.session, issues: link.issues + 1 },
    seen' = seen, unchangedStore,
  }

  // A listing read as completion before Ready: a base still being built is recorded as
  // materialised.
  run listingBeforeReadyIsFlaggedTest = {
    init.then(issue).then(reserve).then(beginClone).then(cloneEffect).then(answerLost)
      .then(newRun).then(observeAnyBase).then(resolve)
      .expect(cp == CP_MATERIALISED and not(materialisedOnlyFromReady))
  }

  // A stale positive: the listing of the evicted base read as completion of the new directive.
  run staleListingIsFlaggedTest = {
    init.then(issue).then(toReady).then(answer).then(observe)
      .then(cpEvicted).then(evict).then(retire)
      .then(issue).then(answerLost)
      .then(resolveIgnoringSession)
      .expect(cp == CP_MATERIALISED and not(materialisedOnlyFromReady))
  }

  // A restart that keeps a sent directive in flight: flagged, and the new run's listing, though
  // it shows the base Ready, never resolves it.
  run restartKeepingInFlightIsFlaggedTest = {
    init.then(issue).then(toReady).then(restartKeepingInFlight)
      .expect(cp == CP_IN_FLIGHT and not(noSentDirectiveOutlivesItsRun))
      .then(observe).expect(seen.listed)
      .then(resolve.fail())
  }

  run issueWhileUnknownIsFlaggedTest = {
    init.then(issue).then(answerLost).then(issueIgnoringUnknown)
      .expect(not(noDirectiveWhileUnknown))
  }

  run evictQuarantinedIsFlaggedTest = {
    init.then(toReady).then(tamper).then(quarantineTampered).then(evictQuarantined)
      .expect(not(deleteAllowedOnlyWhenOwnedStoppedFree))
  }

  run evictByNameIsFlaggedTest = {
    init.then(toReady).then(replace).then(evictByName)
      .expect(not(deleteAllowedOnlyWhenOwnedStoppedFree))
  }

  run evictIgnoringDependentsIsFlaggedTest = {
    init.then(toReady).then(jobClone(1)).then(evictIgnoringDependents)
      .expect(not(deleteAllowedOnlyWhenOwnedStoppedFree))
  }

  run cloneIgnoringIntegrityIsFlaggedTest = {
    init.then(toReady).then(tamper).then(cloneIgnoringIntegrity(1))
      .expect(not(cloneAllowedOnlyWhenOwnedReadyIntact))
  }
}

/**
 * The regression scripts of DP-08's decision B (owner, 2026-12-21), exported as traces under
 * `formal/traces/regression/` (`main = "image_store_traces"`, `init = "tinit"`; see the
 * manifest). Each script takes exactly the actions of the `run` of the same name
 * (`<script>Test`), one step per action, so a scenario and its trace cannot drift. The image
 * store has no conformance driver yet (`mayfly-conformance`'s `DRIVEN`): its traces are decoded
 * and checked against `allInvariants` while they are made, not replayed.
 */
module image_store_traces {
  import image_store as S

  /// The `allInvariants` of the model, checked on every exported state.
  val allInvariants = S::allInvariants

  /// The script's position: the action it takes next.
  var pc: int

  pure val TO_READY = [
    "reserve", "beginClone", "cloneEffect", "prove", "boot", "installAndStop", "markReady",
  ]
  pure val SENT_AT_RESTART_LISTED_RESOLVES =
    ["issue"].concat(TO_READY).concat(["newRun", "observe", "resolve"])
  pure val SENT_AT_RESTART_ABSENT_NOT_APPLIED =
    ["issue", "newRun", "observe", "resolve", "issue"]
  pure val HELD_AT_RESTART_SENT_UNDER_NEW_RUN =
    ["issueHeld", "newRun", "send"].concat(TO_READY).concat(["answer"])

  action tinit = all { S::init, pc' = 0 }

  /// One action of the model, by name.
  action recorded(kind: str): bool = any {
    all { kind == "reserve", S::reserve },
    all { kind == "beginClone", S::beginClone },
    all { kind == "cloneEffect", S::cloneEffect },
    all { kind == "prove", S::prove },
    all { kind == "boot", S::boot },
    all { kind == "installAndStop", S::installAndStop },
    all { kind == "markReady", S::markReady },
    all { kind == "issue", S::issue },
    all { kind == "issueHeld", S::issueHeld },
    all { kind == "send", S::send },
    all { kind == "answer", S::answer },
    all { kind == "newRun", S::newRun },
    all { kind == "observe", S::observe },
    all { kind == "resolve", S::resolve },
  }

  action script(L: List[str]): bool = all { pc < L.length(), recorded(L[pc]), pc' = pc + 1 }

  action sentAtRestartListedResolves = script(SENT_AT_RESTART_LISTED_RESOLVES)
  action sentAtRestartAbsentNotApplied = script(SENT_AT_RESTART_ABSENT_NOT_APPLIED)
  action heldAtRestartSentUnderNewRun = script(HELD_AT_RESTART_SENT_UNDER_NEW_RUN)
}
