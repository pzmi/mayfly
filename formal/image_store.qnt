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
 * cannot write Ready; a `tart clone` or `tart delete` of a killed `mayflyd` can go on, see `link.left`
 * below; a half-done pull is not modelled), and an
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
 * An image or a base can be gone afterwards (OPS-01C): a restart after `tart_home` moved finds
 * the new home without the pulled image and without the base's VM (`homeMoved`), while the
 * registry, which lives in the data plane's state directory, still names the base; or an
 * operator deletes the VM by hand (`handDelete`). The data plane drops the record of a base that
 * a complete listing no longer shows (`recoverAbsent`); for a Ready one `materialise` does so by
 * building over it, and this action stands for that. The control plane records the loss
 * (`recordBaseLost`, `ImagePlacement`'s `BaseLost`), which returns the placement to `Wanted`, so
 * the image is pulled again, and drops a directive held unsent with it (it did nothing, ADR
 * 0025; sent later it would be refused and end the placement `Failed`). It does so from a
 * listing that comes after what it lost: one of a later session than the send, or, mid-run, one
 * the control plane asked for after it saw the base missing (`askListing`), since observations
 * are unordered and a listing read now may have been taken before the build. After a move,
 * recovery completes (`completeRecovery`) only once that check ran, and nothing is issued, sent
 * or pulled before.
 *
 * Two cases still end such a placement `Failed` (CP-31 retries it), and `noFailureFromALostHome`
 * leaves them out: a
 * VM that is not the base under the base's name in the new home hides the loss
 * (`g.nameTaken`), and a quarantined entry, which stays in the registry across the move, refuses
 * the materialisation although the name is free (`answerRefusedQuarantined`).
 *
 * A `tart clone` or `tart delete` that a killed run started can go on (CP-26). The run gave it, as its stdin,
 * an open file with the lock of the base's name, and the lock lasts as long as the process does. `link.left`
 * is that process: while it lives, nothing is done to the name (the answer is `busy`), a listing names it as
 * open, and an open name settles nothing. It ends with or without its effect (`leftEnds`). The lock is of the
 * name in one home, and the process works in the home it was started for. So a move of `tart_home` leaves both
 * behind (`homeMoved`), and an outcome that was unknown is settled by what the new home shows. A move back to
 * the first home while the process still runs is not modelled: its lock is found there again. A listing names a
 * base open a little longer than here, until recovery has looked at it once: it then settles later, never
 * something else. A `tart set` that goes on is not modelled: it leaves an unproven clone, as the
 * crash before it does. A foreign VM made under the name of a base that is being deleted, before the delete
 * ends, is outside the model, like the directory swapped between a check and its effect: Tart deletes by name.
 *
 * The model describes a store with a launcher configured for the image's guest. Without one, as the
 * daemon runs until a release ships the files, a base keeps the launcher its image brought and
 * records none: `installLauncher` and `clonedOnlyWithItsLauncher` do not describe such a store.
 *
 * Every base gets mayfly's launcher in the one boot it has (`installLauncher`, ADR 0097), and its
 * record names it once the runner is installed too. That a later mayfly ships another launcher, and
 * the second base that then replaces this one while it serves, are not modelled yet (IMG-05).
 *
 * Not modelled: the disks recorded for a gone base's clones (the adapter's tests alone cover
 * them). Old clones stay listed here after a move, where the data plane of one home would not
 * see them, so the model's eviction is stricter than the code. A move back to a home that has
 * its base is not covered here either: each home keeps its own record (`image_homes.qnt`).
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
  /// The placement's image is to be pulled again: after a loss. `Idle` above is `Pulled`, where
  /// a materialisation may be issued; the model starts with the image pulled.
  pure val CP_WANTED = "Wanted"
  /// The materialisation was refused and the placement gave up (`Failed`).
  pure val CP_FAILED = "Failed"

  /// The `tart` process of a killed run that goes on under the base's name.
  pure val NOTHING_LEFT = "NothingLeft"
  pure val LEFT_CLONE = "LeftClone"
  pure val LEFT_DELETE = "LeftDelete"

  // ---- state --------------------------------------------------------------------------------

  /// `launcher`: the record names the launcher that was installed and answered for (ADR 0097).
  type Entry = { state: str, identity: bool, launcher: bool }
  /// `launcher`: mayfly's launcher is in the guest. The image never brings it.
  type Vm = { exists: bool, ours: bool, running: bool, intact: bool, launcher: bool }
  type Facts = {
    owned: bool, ready: bool, integrity: bool, stopped: bool, noDeps: bool, quarantined: bool,
    launcher: bool,
  }
  type Ghost = {
    clonedWith: Set[Facts], deletedWith: Set[Facts],
    materialisedWith: Set[Materialisation], issuedWhileUnknown: bool, lostWith: Set[Loss],
    nameTaken: bool, quarantineRefused: bool, notAppliedWhileOpen: bool,
  }
  /// A loss the control plane recorded: whether the listing it rests on comes after what was
  /// lost (a later session, or the answer to its own ask), and whether that listing showed it.
  type Loss = { fresh: bool, shown: bool }
  /// A materialisation the control plane recorded: the facts of the observation it rests on,
  /// and whether that observation was made after the directive it resolves was issued.
  type Materialisation = { at: Facts, fresh: bool }
  /// The data plane's session (its run epoch), whether its run's recovery trusted the journal
  /// (a run in safe mode records nothing at start-up), whether the pending directive was sent,
  /// the session it was sent in, and how many directives were issued (ghost: it feeds no guard,
  /// only `fresh`). `cached`: the current home holds the pulled image; `pulledIn`: the session
  /// that pulled it. `recovering`: a run after a move has not completed its recovery.
  /// `asking`, `asks`: the control plane asked for a listing to confirm a base missing, and how
  /// often it asked. `overHeld`: a refresh is issued over the materialised base and held unsent.
  /// `left`: the process of a killed run that works in this home.
  type Link = {
    session: int, trusted: bool, sent: bool, sentIn: int, issues: int, cached: bool,
    pulledIn: int, recovering: bool, asking: bool, asks: int, overHeld: bool,
    left: str,
  }
  /// One image listing as the data plane sent it: whether it lists the base (Ready and proven),
  /// whether the inventory beside it lists a VM under the name, whether it lists the image, the
  /// facts when it was taken, and the asks made before it was taken. `open`: it names a process that still
  /// works under the name; `running` (ghost): one did.
  type Listing = {
    taken: bool, listed: bool, vmListed: bool, image: bool, at: Facts, session: int, issue: int,
    asks: int, open: bool, running: bool,
  }

  var rec: Entry
  var vm: Vm
  var clones: Set[int]
  var intents: Set[int]
  var g: Ghost
  var cp: str
  var seen: Listing
  var link: Link

  pure val NO_VM = { exists: false, ours: false, running: false, intact: false, launcher: false }
  /// The facts of a listing never taken: it lists nothing, so they are never read.
  pure val NO_FACTS: Facts = {
    owned: false, ready: false, integrity: false, stopped: true, noDeps: true, quarantined: false,
    launcher: false,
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
    launcher: rec.launcher and vm.launcher,
  }

  action init = all {
    rec' = { state: ABSENT, identity: false, launcher: false },
    vm' = NO_VM,
    clones' = Set(),
    intents' = Set(),
    g' = {
      clonedWith: Set(), deletedWith: Set(), materialisedWith: Set(), issuedWhileUnknown: false,
      lostWith: Set(), nameTaken: false, quarantineRefused: false,
      notAppliedWhileOpen: false,
    },
    cp' = CP_IDLE,
    seen' = {
      taken: false, listed: false, vmListed: false, image: false, at: NO_FACTS, session: 0,
      issue: 0, asks: 0, open: false, running: false,
    },
    link' = {
      session: 0, trusted: true, sent: false, sentIn: 0, issues: 0, cached: true, pulledIn: 0,
      recovering: false, asking: false, asks: 0, overHeld: false,
      left: NOTHING_LEFT,
    },
  }

  action unchangedClones = all { clones' = clones, intents' = intents }

  // ---- the build (images::materialise) ------------------------------------------------------

  /// Nothing of an earlier run works under the name: its lock is free.
  val isFree = link.left == NOTHING_LEFT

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
    cp' = cp, seen' = seen, link' = link, isFree,
    canReserve,
    rec' = { state: RESERVED, identity: false, launcher: false },
    vm' = vm, unchangedClones, g' = g,
  }

  /// `Cloning` is written before `tart clone`.
  action beginClone = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state == RESERVED, not(vm.exists),
    rec' = { ...rec, state: CLONING },
    vm' = vm, unchangedClones, g' = g,
  }

  /// `tart clone <reference> <base>`: the VM exists, ours, unproven until its MAC is recorded.
  action cloneEffect = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state == CLONING, not(vm.exists), link.cached,
    vm' = { exists: true, ours: true, running: false, intact: true, launcher: false },
    rec' = rec, unchangedClones, g' = g,
  }

  /// Its own MAC and file identity recorded: `Customizing`.
  action prove = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state == CLONING, vm.exists, vm.ours,
    rec' = { state: CUSTOMIZING, identity: true, launcher: false },
    vm' = vm, unchangedClones, g' = g,
  }

  /// One boot under the shim, after the fresh clone's content was verified.
  action boot = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state == CUSTOMIZING, identityHolds, not(vm.running), vm.intact,
    vm' = { ...vm, running: true },
    rec' = rec, unchangedClones, g' = g,
  }

  /// mayfly's launcher written into the booted base, `setup` run, and the digest it answers with
  /// the one that was sent (ADR 0097 decision 1). Nothing is recorded yet: a crash after this step
  /// leaves a `Customizing` base, which is retired like any other.
  action installLauncher = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state == CUSTOMIZING, vm.running, vm.ours, not(vm.launcher),
    vm' = { ...vm, launcher: true },
    rec' = rec, unchangedClones, g' = g,
  }

  /// The runner installed by that launcher and checked, then `tart stop`, then `Verifying` written
  /// with the launcher's digest.
  action installAndStop = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state == CUSTOMIZING, vm.running, vm.launcher,
    vm' = { ...vm, running: false },
    rec' = { ...rec, state: VERIFYING, launcher: true },
    unchangedClones, g' = g,
  }

  /// Stopped, identity checked, the final fingerprint taken: `Ready`.
  action markReady = all {
    cp' = cp, seen' = seen, link' = link, isFree,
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
    cp' = cp, seen' = seen, link' = link, isFree,
    canEvict,
    rec' = { ...rec, state: RETIRING },
    vm' = vm, clones' = clones, intents' = intents.intersect(clones), g' = g,
  }

  // ---- recovery after a crash (images::settle), from what persists ---------------------------

  /// `Reserved` or `Cloning` with a VM under the name: unproven, preserved, quarantined.
  action recoverUnproven = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state.in(Set(RESERVED, CLONING)), vm.exists,
    rec' = { ...rec, state: QUARANTINED },
    vm' = vm, unchangedClones, g' = g,
  }

  /// `Cloning` and the name absent on a complete listing: retry from `Reserved`.
  action recoverRetry = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state == CLONING, not(vm.exists),
    rec' = { ...rec, state: RESERVED },
    vm' = vm, unchangedClones, g' = g,
  }

  /// `Customizing`, `Verifying` or `Retiring`, proven and still running (a crash while it was
  /// booted): stopped with `tart stop` first.
  action recoverStop = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state.in(Set(CUSTOMIZING, VERIFYING, RETIRING)), identityHolds, vm.running,
    vm' = { ...vm, running: false },
    rec' = rec, unchangedClones, g' = g,
  }

  /// The delete (`images::retire`), after an eviction's `Retiring` or in recovery from
  /// `Customizing`, `Verifying` or `Retiring`: proven, stopped, and no recorded clone or intent
  /// still listed (the same guard as eviction; by construction a base not Ready has none, and
  /// the implementation checks it all the same).
  action retire = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state.in(Set(CUSTOMIZING, VERIFYING, RETIRING)), identityHolds, not(vm.running),
    intents.intersect(clones) == Set(),
    g' = { ...g, deletedWith: g.deletedWith.union(Set(facts)) },
    vm' = NO_VM,
    rec' = { state: ABSENT, identity: false, launcher: false },
    unchangedClones,
  }

  /// A recorded base no longer listed: its entry is dropped (an observed complete absence).
  /// Clones made from it stay VMs, but are no dependents of any base rebuilt under the name
  /// (a new `base_id`), so they leave this base's books with it.
  action recoverAbsent = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state.in(Set(CUSTOMIZING, VERIFYING, RETIRING, READY)), not(vm.exists),
    rec' = { state: ABSENT, identity: false, launcher: false },
    vm' = vm, clones' = Set(), intents' = Set(), g' = g,
  }

  /// A recorded base whose identity no longer holds: quarantined, never deleted.
  action recoverChanged = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state.in(Set(CUSTOMIZING, VERIFYING, RETIRING, READY)), vm.exists, not(identityHolds),
    rec' = { ...rec, state: QUARANTINED },
    vm' = vm, unchangedClones, g' = g,
  }

  /// A Ready base whose fingerprint changed: quarantined at the next clone attempt.
  action quarantineTampered = all {
    cp' = cp, seen' = seen, link' = link, isFree,
    rec.state == READY, identityHolds, not(integrityHolds),
    rec' = { ...rec, state: QUARANTINED },
    vm' = vm, unchangedClones, g' = g,
  }

  // ---- a base gone after it was materialised (OPS-01C) ------------------------------------

  /// `tart_home` moved and the daemon was restarted: the new home holds neither the pulled
  /// image nor the base's VM, the registry (in the state directory) is as it was, the run is a
  /// new one, and its recovery has not completed.
  action homeMoved = all {
    vm' = NO_VM,
    link' = {
      ...link, session: link.session + 1, trusted: true, cached: false, recovering: true,
      asking: false, left: NOTHING_LEFT,
    },
    cp' = if (cp == CP_IN_FLIGHT and link.sent) CP_UNKNOWN else cp,
    rec' = rec, unchangedClones, g' = g, seen' = seen,
  }

  /// The operator deletes the base's VM by hand.
  action handDelete = all {
    cp' = cp, seen' = seen, link' = link,
    vm.exists, vm.ours, not(vm.running),
    vm' = NO_VM,
    rec' = rec, unchangedClones, g' = g,
  }

  /// The listing answers the control plane's own ask, made while the placement stood as it does
  /// (`askListing`; an answered or issued directive ends the ask).
  val confirmed = link.asking and seen.asks == link.asks

  /// The materialised base is shown missing.
  val missingBase = seen.taken and cp == CP_MATERIALISED
    and not(seen.listed) and not(seen.vmListed) and not(seen.open)

  /// The placement stands on a pulled image with no directive on the way, one held unsent
  /// included, and a later session's listing omits the image.
  val missingImage = seen.taken and seen.session > link.pulledIn and not(seen.image)
    and (cp.in(Set(CP_IDLE, CP_NOT_APPLIED)) or (cp == CP_IN_FLIGHT and not(link.sent)))

  /// The control plane records what is lost.
  val lossDue = link.trusted
    and ((missingBase and (seen.session > link.sentIn or confirmed)) or missingImage)

  /// `BaseLost`: the placement is `Wanted` again.
  action lose(fresh: bool, shown: bool): bool = all {
    cp' = CP_WANTED,
    g' = { ...g, lostWith: g.lostWith.union(Set({ fresh: fresh, shown: shown })) },
    seen' = seen, unchangedStore,
  }

  /// A directive held unsent is dropped with what it needed.
  action recordBaseLost = all {
    lossDue,
    link' = { ...link, asking: false, overHeld: false },
    lose(if (cp == CP_MATERIALISED) seen.session > link.sentIn or confirmed
         else seen.session > link.pulledIn,
      if (cp == CP_MATERIALISED) seen.listed or seen.vmListed else seen.image),
  }

  /// Mid-run, a listing that lacks the materialised base only makes the control plane ask for
  /// another (`ReportInventory`): the data plane starts that listing after it got the ask.
  action askListing = all {
    missingBase, link.trusted, not(link.recovering),
    link' = { ...link, asking: true, asks: link.asks + 1 },
    cp' = cp, g' = g, seen' = seen, unchangedStore,
  }

  /// The loss returned the placement to `Wanted`: the image is pulled into the current home
  /// (the directive and its answer at once).
  action pull = all {
    cp == CP_WANTED, not(link.recovering),
    cp' = CP_IDLE,
    link' = { ...link, cached: true, pulledIn: link.session },
    g' = g, seen' = seen, unchangedStore,
  }

  /// Recovery after a move completes, and admission opens: from a listing of this session,
  /// with every unknown outcome it can resolve resolved and no loss left to record.
  action completeRecovery = all {
    link.recovering, link.trusted,
    seen.taken, seen.session == link.session,
    cp != CP_UNKNOWN or seen.listed or seen.vmListed or seen.open,
    not(lossDue),
    link' = { ...link, recovering: false },
    cp' = cp, g' = g, seen' = seen, unchangedStore,
  }

  /// A refresh is issued over the materialised base and the relay holds it.
  action issueRefreshHeld = all {
    cp == CP_MATERIALISED, not(link.overHeld), not(link.recovering),
    link' = { ...link, overHeld: true, asking: false },
    cp' = cp, g' = g, seen' = seen, unchangedStore,
  }

  /// The relay sends the held refresh.
  action sendRefresh = all {
    link.overHeld, cp.in(Set(CP_MATERIALISED, CP_WANTED)), not(link.recovering),
    link' = {
      ...link, overHeld: false, sent: true, sentIn: link.session, issues: link.issues + 1,
    },
    cp' = CP_IN_FLIGHT, g' = g, seen' = seen, unchangedStore,
  }

  /// The data plane refuses a materialisation of an image its home does not hold, and the
  /// placement, with no base, ends `Failed`. A refusal for a taken name is not this one.
  action answerRefused = all {
    cp == CP_IN_FLIGHT, link.sent, not(link.cached), not(vm.exists), rec.state != QUARANTINED,
    cp' = CP_FAILED,
    link' = link, g' = g, seen' = seen, unchangedStore,
  }

  /// A quarantined entry refuses its materialisation, with the name free (a VM under it is the
  /// other exception, `g.nameTaken`).
  action answerRefusedQuarantined = all {
    cp == CP_IN_FLIGHT, link.sent, rec.state == QUARANTINED, not(vm.exists),
    cp' = CP_FAILED,
    g' = { ...g, quarantineRefused: true },
    link' = link, seen' = seen, unchangedStore,
  }

  // ---- writers mayfly does not control ------------------------------------------------------

  /// A foreign VM appears under the base's name.
  action foreignCreate = all {
    cp' = cp, seen' = seen, link' = link, link.left != LEFT_DELETE,
    not(vm.exists),
    vm' = { exists: true, ours: false, running: false, intact: false, launcher: false },
    rec' = rec, unchangedClones, g' = { ...g, nameTaken: true },
  }

  /// The base's VM is deleted and a look-alike made in its place (another file identity).
  action replace = all {
    cp' = cp, seen' = seen, link' = link, link.left != LEFT_DELETE,
    vm.exists, vm.ours, not(vm.running),
    vm' = { exists: true, ours: false, running: false, intact: false, launcher: false },
    rec' = rec, unchangedClones, g' = { ...g, nameTaken: true },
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
    rec' = { state: ABSENT, identity: false, launcher: false },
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
    image: link.cached,
    at: facts,
    session: link.session,
    issue: link.issues,
    asks: link.asks,
    open: not(isFree),
    running: not(isFree),
  }

  action unchangedStore = all {
    rec' = rec, vm' = vm, clones' = clones, intents' = intents,
  }

  /// The placement manager issues `MaterialiseImage` and the relay sends it at once: never
  /// while an outcome is unknown (P7).
  action issue = all {
    cp.in(Set(CP_IDLE, CP_NOT_APPLIED)), not(link.recovering),
    cp' = CP_IN_FLIGHT,
    g' = { ...g, issuedWhileUnknown: g.issuedWhileUnknown or cp == CP_UNKNOWN },
    link' = {
      ...link, sent: true, sentIn: link.session, issues: link.issues + 1, asking: false,
    },
    seen' = seen, unchangedStore,
  }

  /// The placement manager issues `MaterialiseImage` and the relay holds it unsent (safe mode,
  /// or no session yet): it did nothing, and it cannot time out (ADR 0025).
  action issueHeld = all {
    cp.in(Set(CP_IDLE, CP_NOT_APPLIED)), not(link.recovering),
    cp' = CP_IN_FLIGHT,
    g' = { ...g, issuedWhileUnknown: g.issuedWhileUnknown or cp == CP_UNKNOWN },
    link' = { ...link, sent: false, issues: link.issues + 1, asking: false },
    seen' = seen, unchangedStore,
  }

  /// The relay sends a held directive, in the current session (`RecordSent` records its epoch).
  action send = all {
    cp == CP_IN_FLIGHT, not(link.sent), not(link.recovering),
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
  /// registry ended with it (a `tart` process that goes on is `diesDuring`), and the
  /// run epoch rises. A directive the old run sent and
  /// left in flight is `Unknown` at once (DP-08's decision B, as CP-04D's adoption does for an
  /// attempt's directive): its answer cannot come. One held unsent stays in flight for `send`.
  action newRun = all {
    link' = { ...link, session: link.session + 1, trusted: true, asking: false },
    cp' = if (cp == CP_IN_FLIGHT and link.sent) CP_UNKNOWN else cp,
    g' = g, seen' = seen, unchangedStore,
  }

  /// A new run whose recovery found the journal untrusted (safe mode): recovery returns before
  /// its pass, so it records nothing, and a directive the old run sent stays in flight until its
  /// deadline (`answerLost`) or a later trusted run (`newRun`). The Rust does the same
  /// (`Startup::recover` returns `SafeMode` before `pass`).
  action newSafeRun = all {
    link' = { ...link, session: link.session + 1, trusted: false, asking: false },
    cp' = cp, g' = g, seen' = seen, unchangedStore,
  }

  /// The control plane evicts the materialised base and, the pin wanting it again, will issue
  /// a new materialisation of the same name: the cycle a stale listing could be read across.
  action cpEvicted = all {
    cp == CP_MATERIALISED, not(link.overHeld),
    cp' = CP_IDLE,
    g' = g, seen' = seen, link' = { ...link, asking: false }, unchangedStore,
  }

  /// The data plane's own answer to a directive it was sent, once its build is Ready (or a late
  /// one).
  action answer = all {
    cp.in(Set(CP_IN_FLIGHT, CP_UNKNOWN)), link.sent, listingNow.listed,
    cp' = CP_MATERIALISED,
    g' = { ...g, materialisedWith: g.materialisedWith.union(Set({ at: facts, fresh: true })) },
    seen' = seen, link' = { ...link, asking: false }, unchangedStore,
  }

  /// The data plane lists its image store beside a complete inventory (a clean observer pass).
  action observe = all {
    seen' = listingNow,
    cp' = cp, g' = g, link' = link, unchangedStore,
  }

  /// The inbox resolves an unknown outcome from the last listing: the base listed Ready by a
  /// session later than the send, it was materialised; neither it nor a VM under its name
  /// listed, and no process at work under it, it was not applied; otherwise the outcome stays unknown.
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
      not(seen.vmListed), not(seen.open),
      cp' = CP_NOT_APPLIED,
      g' = { ...g, notAppliedWhileOpen: g.notAppliedWhileOpen or seen.running },
    },
    seen' = seen, link' = { ...link, asking: false }, unchangedStore,
  }

  // ---- a tart process that outlives its run (CP-26) ------------------------------------------

  /// The run is killed in the middle of the `tart clone` or the `tart delete` of the base, a new trusted run
  /// opens its session (as in `newRun`), and the process goes on.
  action diesDuring(work: str): bool = all {
    isFree,
    if (work == LEFT_CLONE) rec.state == CLONING and not(vm.exists) and link.cached
      else rec.state == RETIRING and identityHolds and not(vm.running)
        and intents.intersect(clones) == Set(),
    link' = {
      ...link, session: link.session + 1, trusted: true, asking: false, left: work,
    },
    cp' = if (cp == CP_IN_FLIGHT and link.sent) CP_UNKNOWN else cp,
    g' = g, seen' = seen, unchangedStore,
  }

  /// The process ends, with its effect (`works`) or without. A clone gives way to whatever has the name
  /// (Tart never replaces a VM); a delete takes whatever has it.
  action leftEnds(works: bool): bool = all {
    not(isFree),
    works implies (if (link.left == LEFT_CLONE) not(vm.exists) and link.cached else vm.exists),
    vm' = if (not(works)) vm else if (link.left == LEFT_DELETE) NO_VM
      else { exists: true, ours: true, running: false, intact: true, launcher: false },
    g' = if (works and link.left == LEFT_DELETE)
        { ...g, deletedWith: g.deletedWith.union(Set(facts)) } else g,
    link' = { ...link, left: NOTHING_LEFT },
    rec' = rec, unchangedClones, cp' = cp, seen' = seen,
  }

  action step = {
    nondet j = JOBS.oneOf()
    nondet work = Set(LEFT_CLONE, LEFT_DELETE).oneOf()
    nondet works = Set(true, false).oneOf()
    any {
      reserve, beginClone, cloneEffect, prove, boot, installLauncher, installAndStop,
      markReady,
      jobClone(j), jobCloneIntentOnly(j), jobGone(j),
      evict,
      recoverUnproven, recoverRetry, recoverStop, retire, recoverAbsent, recoverChanged,
      quarantineTampered,
      foreignCreate, replace, tamper, foreignRemove, operatorResolves,
      issue, issueHeld, send, answerLost, answer, observe, resolve, newRun, newSafeRun,
      cpEvicted, homeMoved, handDelete, recordBaseLost, askListing, pull, completeRecovery,
      issueRefreshHeld, sendRefresh, answerRefused, answerRefusedQuarantined,
      diesDuring(work), leftEnds(works),
    }
  }

  /// The preparation of `lossStep`: a base built, Ready and answered for, at once, as
  /// `toReady` between `issue` and `answer` leaves it. Only from the initial state.
  action prepareMaterialised = all {
    link.cached, not(link.recovering),
    link.issues == 0, rec.state == ABSENT, not(vm.exists),
    rec' = { state: READY, identity: true, launcher: true },
    vm' = { exists: true, ours: true, running: false, intact: true, launcher: true },
    unchangedClones,
    cp' = CP_MATERIALISED,
    link' = { ...link, sent: true, sentIn: link.session, pulledIn: link.session, issues: 1 },
    g' = { ...g, materialisedWith: g.materialisedWith.union(Set({
      at: { owned: true, ready: true, integrity: true, stopped: true, noDeps: true,
            quarantined: false, launcher: true },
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
    cpEvicted, recordBaseLost, askListing, pull, completeRecovery, issueRefreshHeld, sendRefresh,
    answerRefused, answerRefusedQuarantined,
  }

  /// The build of a free name in one step, as `toReady` leaves it.
  action builds = all {
    isFree, canReserve, link.cached, buildsUnlocked,
  }
  action buildsUnlocked = all {
    rec' = { state: READY, identity: true, launcher: true },
    vm' = { exists: true, ours: true, running: false, intact: true, launcher: true },
    unchangedClones, cp' = cp, link' = link, g' = g, seen' = seen,
  }

  /// A base and the process of a killed run: what can happen around it, with the build in one step. A base
  /// deleted late and built again takes more steps from `init` than a bounded check of `step` reaches.
  action leftStep = {
    nondet work = Set(LEFT_CLONE, LEFT_DELETE).oneOf()
    nondet works = Set(true, false).oneOf()
    any {
      prepareMaterialised, builds, reserve, beginClone, evict, retire,
      recoverUnproven, recoverRetry, recoverAbsent, recoverChanged,
      foreignCreate, handDelete, homeMoved,
      issue, answerLost, answer, observe, resolve, newRun, cpEvicted, recordBaseLost, askListing, pull,
      completeRecovery, diesDuring(work), leftEnds(works),
    }
  }

  /// Whether the manager may issue the materialisation now.
  val canIssue = cp.in(Set(CP_IDLE, CP_NOT_APPLIED)) and not(link.recovering)

  // ---- invariants ---------------------------------------------------------------------------

  /// CloneAllowed(b) ⇒ Owned ∧ Ready ∧ IntegrityValid: every job clone was made under those.
  val cloneAllowedOnlyWhenOwnedReadyIntact =
    g.clonedWith.forall(f => f.owned and f.ready and f.integrity and f.stopped)

  /// Every job clone was made from a base that holds the launcher its record names, so the host
  /// speaks to a launcher of its own in every guest it starts (ADR 0097).
  val clonedOnlyWithItsLauncher = g.clonedWith.forall(f => f.launcher)

  /// DeleteAllowed(b) ⇒ Owned ∧ Stopped ∧ NoUnresolvedDependents, and never a quarantined
  /// base: every deletion of the base.
  val deleteAllowedOnlyWhenOwnedStoppedFree =
    g.deletedWith.forall(f => f.owned and f.stopped and f.noDeps and not(f.quarantined))

  /// A base is deleted only while its entry says so: never one that is Ready, as a late `tart delete` would
  /// do to a base built again under the name (CP-26).
  val noReadyBaseIsDeleted = g.deletedWith.forall(f => not(f.ready))

  /// An outcome is recorded as not applied only from a listing taken when no process worked under the name.
  val notAppliedOnlyWhenOver = not(g.notAppliedWhileOpen)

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

  /// A loss is recorded only from a listing that comes after what was lost and does not show
  /// it.
  val baseLostOnlyWhenGone = g.lostWith.forall(l => l.fresh and not(l.shown))

  /// A home that moved never ends a placement `Failed`: what it lost is recorded before
  /// anything is issued or sent. Said only while nobody else wrote a VM under the base's name,
  /// which hides the loss, and no quarantined entry refused it (see the module's doc).
  val noFailureFromALostHome = cp != CP_FAILED or g.nameTaken or g.quarantineRefused

  // Every invariant of the model, so a new one cannot be left out of a stage.
  val allInvariants = and {
    cloneAllowedOnlyWhenOwnedReadyIntact,
    clonedOnlyWithItsLauncher,
    deleteAllowedOnlyWhenOwnedStoppedFree,
    noReadyBaseIsDeleted,
    notAppliedOnlyWhenOver,
    clonesRecorded,
    materialisedOnlyFromReady,
    noDirectiveWhileUnknown,
    noSentDirectiveOutlivesItsRun,
    baseLostOnlyWhenGone,
    noFailureFromALostHome,
  }

  // ---- scenarios ----------------------------------------------------------------------------

  action toReady = reserve.then(beginClone).then(cloneEffect).then(prove).then(boot)
    .then(installLauncher).then(installAndStop).then(markReady)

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

  // A crash after the launcher was installed and before anything recorded it: the base is retired,
  // and the next build installs it again.
  run crashAfterTheLauncherRetiresTest = {
    init.then(reserve).then(beginClone).then(cloneEffect).then(prove).then(boot)
      .then(installLauncher).expect(vm.launcher and not(rec.launcher))
      .then(recoverStop).then(retire).expect(rec.state == ABSENT and not(vm.exists))
      .then(toReady).expect(rec.launcher and vm.launcher and allInvariants)
  }

  // The runner is never installed before the launcher that installs it.
  run noRunnerWithoutTheLauncherTest = {
    init.then(reserve).then(beginClone).then(cloneEffect).then(prove).then(boot)
      .then(installAndStop.fail())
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
      .then(installLauncher).then(installAndStop).then(answerLost).then(observe)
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

  // The run is killed during `tart clone` and Tart goes on: the new run lists the name as open, does nothing
  // to it and settles nothing, until the clone has ended. Then the clone is there, unproven, and is
  // quarantined.
  run aCloneThatGoesOnIsWaitedForTest = {
    init.then(issue).then(reserve).then(beginClone).then(diesDuring(LEFT_CLONE)).then(observe)
      .expect(and { cp == CP_UNKNOWN, seen.open, not(seen.vmListed) })
      .then(all { not(isFree), leftEnds(true) }).then(recoverUnproven)
      .expect(and { rec.state == QUARANTINED, vm.exists, allInvariants })
      .then(resolve.fail())
  }

  // The same with a clone that ends without a VM: the next listing settles it and the base is built.
  run aCloneThatGoesOnAndFailsIsNotAppliedTest = {
    init.then(issue).then(reserve).then(beginClone).then(diesDuring(LEFT_CLONE)).then(leftEnds(false))
      .then(observe).then(resolve).expect(cp == CP_NOT_APPLIED)
      .then(recoverRetry).then(issue).then(beginClone).then(cloneEffect)
      .expect(rec.state == CLONING and allInvariants)
  }

  // An open name is neither recovered nor built over.
  run nothingTouchesAnOpenNameTest = {
    init.then(reserve).then(beginClone).then(diesDuring(LEFT_CLONE)).then(recoverRetry.fail())
  }

  // The run is killed during the `tart delete` of an eviction: the name waits, and once the delete is done
  // the base is built again and stays.
  run aDeleteThatGoesOnIsWaitedForTest = {
    init.then(prepareMaterialised).then(evict).then(diesDuring(LEFT_DELETE))
      .expect(and { not(isFree), vm.exists })
      .then(leftEnds(true)).then(recoverAbsent).then(builds)
      .expect(and { rec.state == READY, vm.exists, isFree, allInvariants })
  }

  // `tart_home` moves while the process goes on: it works in the home it was started for, so it holds up nothing
  // in the new one. The outcome is settled as not applied there, and the base is built again.
  run aMoveLeavesTheLockBehindTest = {
    init.then(issue).then(reserve).then(beginClone).then(diesDuring(LEFT_CLONE)).then(homeMoved)
      .then(observe).expect(isFree and not(seen.open)).then(resolve).expect(cp == CP_NOT_APPLIED)
      .then(recordBaseLost).then(completeRecovery).then(pull).then(issue)
      .then(recoverRetry).then(beginClone).then(cloneEffect)
      .expect(and { rec.state == CLONING, vm.ours, allInvariants })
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
  // base, nothing is issued and recovery waits until the loss is recorded.
  run recoveryWaitsForTheLossToBeRecordedTest = {
    init.then(issue).then(toReady).then(answer).expect(cp == CP_MATERIALISED)
      .then(homeMoved).then(recoverAbsent).then(observe)
      .expect(not(canIssue)).then(completeRecovery.fail())
  }

  run baseLostWithItsHomeIsMaterialisedAgainTest = {
    init.then(issue).then(toReady).then(answer).then(homeMoved).then(recoverAbsent)
      .then(observe).then(recordBaseLost).expect(cp == CP_WANTED)
      .then(completeRecovery).then(pull).then(issue).then(toReady).then(answer)
      .expect(cp == CP_MATERIALISED and link.issues == 2 and allInvariants)
  }

  // The new home lacks the pulled image too: a placement not yet materialised waits for it.
  run pulledImageLostWithItsHomeHoldsRecoveryTest = {
    init.then(homeMoved).then(observe).expect(not(seen.image))
      .then(completeRecovery.fail())
  }

  // A materialisation held unsent is dropped with the image it needs.
  run heldMaterialisationIsDroppedWithItsImageTest = {
    init.then(issueHeld).then(homeMoved).then(observe).then(recordBaseLost)
      .expect(cp == CP_WANTED).then(completeRecovery)
      .expect(allInvariants)
      .then(send.fail())
  }

  // So is a refresh held over a materialised base that is lost.
  run heldRefreshIsDroppedWithItsBaseTest = {
    init.then(prepareMaterialised).then(issueRefreshHeld).then(homeMoved).then(observe)
      .then(recordBaseLost).expect(cp == CP_WANTED and not(link.overHeld))
      .then(completeRecovery).then(sendRefresh.fail())
  }

  // A materialisation sent when the home moved is resolved first, then what it stood on is
  // recorded lost.
  run sentAtTheMoveHoldsRecoveryTest = {
    init.then(issue).then(homeMoved).then(observe).expect(cp == CP_UNKNOWN)
      .then(completeRecovery.fail())
  }

  run sentAtTheMoveIsResolvedThenLostTest = {
    init.then(issue).then(homeMoved).then(observe).then(resolve).expect(cp == CP_NOT_APPLIED)
      .then(recordBaseLost).expect(cp == CP_WANTED).then(completeRecovery)
      .expect(allInvariants)
  }

  // A base deleted by hand is recorded lost at the next run.
  run handDeletedBaseIsLostAtTheNextRunTest = {
    init.then(issue).then(toReady).then(answer).then(handDelete).then(recoverAbsent)
      .then(newRun).then(observe).then(recordBaseLost)
      .expect(cp == CP_WANTED and allInvariants)
  }

  // Mid-run, a listing of the send's own session records nothing by itself.
  run sameSessionListingLosesNothingTest = {
    init.then(prepareMaterialised).then(handDelete).then(observe)
      .then(recordBaseLost.fail())
  }

  // The control plane asks again, and the answer to that ask records the loss.
  run handDeletedBaseIsLostMidRunOnceAskedAgainTest = {
    init.then(prepareMaterialised).then(handDelete).then(observe).then(askListing)
      .expect(not(confirmed))
      .then(observe).then(recordBaseLost)
      .expect(cp == CP_WANTED and allInvariants)
  }

  // A listing taken before the base was built, read after its answer, costs one more ask and
  // loses nothing.
  run listingFromBeforeTheAnswerLosesNothingTest = {
    init.then(issue).then(observe).then(toReady).then(answer).then(askListing)
      .then(observe).expect(seen.listed)
      .then(recordBaseLost.fail())
  }

  // A quarantined entry stays across a move and refuses the rebuilt placement, name free or not.
  run quarantinedBaseIsRefusedAfterAMoveTest = {
    init.then(prepareMaterialised).then(tamper).then(quarantineTampered).then(homeMoved)
      .then(observe).then(recordBaseLost).then(completeRecovery).then(pull).then(issue)
      .then(answerRefusedQuarantined)
      .expect(cp == CP_FAILED and not(vm.exists) and not(g.nameTaken))
  }

  // A run in safe mode records no loss.
  run safeRunRecordsNoLossTest = {
    init.then(prepareMaterialised).then(handDelete).then(newSafeRun).then(observe)
      .then(recordBaseLost.fail())
  }

  // A listing from before the image was pulled again says nothing of it.
  run listingFromBeforeThePullLosesNoImageTest = {
    init.then(homeMoved).then(observe).then(recordBaseLost).then(completeRecovery).then(pull)
      .then(recordBaseLost.fail())
  }

  // Recovery after a move needs a listing of its own session.
  run recoveryNeedsAListingOfItsSessionTest = {
    init.then(observe).then(homeMoved).then(completeRecovery.fail())
  }

  // Nothing is issued, and nothing held is sent, before recovery completes.
  run nothingIsIssuedBeforeRecoveryCompletesTest = {
    init.then(homeMoved).then(issue.fail())
  }

  run nothingHeldIsSentBeforeRecoveryCompletesTest = {
    init.then(issueHeld).then(homeMoved).then(send.fail())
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
      .then(homeMoved).then(observe).then(recordBaseLost).then(completeRecovery).then(pull)
      .then(issue)
      .expect(cp == CP_IN_FLIGHT and link.issues == 2 and allInvariants)
  }

  // ---- negative controls: a guard dropped is caught by its invariant ------------------------

  /// An eviction that ignores the clones that depend on the base.
  action evictIgnoringDependents = all {
    cp' = cp, seen' = seen, link' = link,
    identityHolds, not(vm.running),
    g' = { ...g, deletedWith: g.deletedWith.union(Set(facts)) },
    vm' = NO_VM, rec' = { state: ABSENT, identity: false, launcher: false },
    clones' = clones, intents' = intents,
  }

  /// A build that skips the launcher and says it is there.
  action installWithoutLauncher = all {
    cp' = cp, seen' = seen, link' = link,
    rec.state == CUSTOMIZING, vm.running,
    vm' = { ...vm, running: false },
    rec' = { ...rec, state: VERIFYING, launcher: true },
    unchangedClones, g' = g,
  }

  run installWithoutLauncherIsFlaggedTest = {
    init.then(reserve).then(beginClone).then(cloneEffect).then(prove).then(boot)
      .then(installWithoutLauncher).then(markReady).then(jobClone(1))
      .expect(not(clonedOnlyWithItsLauncher))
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
    vm' = NO_VM, rec' = { state: ABSENT, identity: false, launcher: false },
    clones' = Set(), intents' = Set(),
  }

  /// An eviction by name: no ownership or identity proof.
  action evictByName = all {
    cp' = cp, seen' = seen, link' = link,
    vm.exists, not(vm.running), intents.intersect(clones) == Set(),
    g' = { ...g, deletedWith: g.deletedWith.union(Set(facts)) },
    vm' = NO_VM, rec' = { state: ABSENT, identity: false, launcher: false },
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
  /// A loss recorded from a listing that may predate the base.
  action recordBaseLostUnconfirmed = all {
    missingBase,
    link' = link,
    lose(seen.session > link.sentIn or confirmed, seen.listed or seen.vmListed),
  }

  /// A loss that leaves the held refresh pending.
  action recordBaseLostKeepingHeld = all {
    lossDue,
    link' = link,
    lose(true, false),
  }

  /// A recovery that opens admission before the loss is recorded.
  action completeRecoveryIgnoringLoss = all {
    link.recovering,
    link' = { ...link, recovering: false },
    cp' = cp, g' = g, seen' = seen, unchangedStore,
  }

  /// A listing that names no process at work, as before CP-26.
  action observeWithoutLocks = all {
    seen' = { ...listingNow, open: false },
    cp' = cp, g' = g, link' = link, unchangedStore,
  }

  /// A delete, an absence and a build that do not wait for the lock.
  action retireUnlocked = all {
    rec.state == RETIRING, identityHolds,
    g' = { ...g, deletedWith: g.deletedWith.union(Set(facts)) },
    vm' = NO_VM, rec' = { state: ABSENT, identity: false, launcher: false },
    unchangedClones, cp' = cp, link' = link, seen' = seen,
  }

  run aListingWithoutLocksIsFlaggedTest = {
    init.then(issue).then(reserve).then(beginClone).then(diesDuring(LEFT_CLONE))
      .then(observeWithoutLocks).then(resolve).expect(not(notAppliedOnlyWhenOver))
  }

  run aBuildBesideALateDeleteIsFlaggedTest = {
    init.then(prepareMaterialised).then(evict).then(diesDuring(LEFT_DELETE)).then(retireUnlocked)
      .then(buildsUnlocked).then(leftEnds(true)).expect(not(noReadyBaseIsDeleted))
  }

  run unconfirmedLossIsFlaggedTest = {
    init.then(issue).then(observe).then(toReady).then(answer).then(recordBaseLostUnconfirmed)
      .expect(not(baseLostOnlyWhenGone))
  }

  run heldRefreshKeptIsFlaggedTest = {
    init.then(prepareMaterialised).then(issueRefreshHeld).then(homeMoved).then(observe)
      .then(recordBaseLostKeepingHeld).then(completeRecovery).then(sendRefresh)
      .then(answerRefused)
      .expect(not(noFailureFromALostHome))
  }

  run issueBeforeTheLossIsRecordedIsFlaggedTest = {
    init.then(homeMoved).then(observe).then(completeRecoveryIgnoringLoss).then(issue)
      .then(answerRefused)
      .expect(not(noFailureFromALostHome))
  }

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
    "reserve", "beginClone", "cloneEffect", "prove", "boot", "installLauncher",
    "installAndStop", "markReady",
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
    all { kind == "installLauncher", S::installLauncher },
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
