// -*- mode: Bluespec; -*-
/**
 * The registration model (KER-09): the `RunnerRegistration` streams of two attempts
 * (doc/domain-model.md §6.5), the policies around them (P9 mint and delivery, P10 issue unknown,
 * P11 deregister before stop, P12 job facts, P13 presumed leaked, P14 the reaper) and GitHub's
 * runner list (doc/github-scaleset.md §6, §7). The Rust aggregate is
 * `mayfly_control_domain::registration`, and P11's choice is its pure `retirement_step`; the
 * conformance driver (VER-02) maps each action below onto one of their stimuli.
 *
 * The world is GitHub's runner list (`gh`), whether a runner process lives in each VM
 * (`vmRunner`) and whether GitHub answers (`ghUp`); the registrations (`regs`) and the attempts'
 * retirement side (`atts`) are what the journal records, and they change only on a command or
 * an observation of the world. GitHub's runner id is modelled as the attempt's number: a name
 * is minted at most once, so one name never has two ids. A foreign runner of our name shape
 * (`FOREIGN`), with no journal record, is on GitHub from the start: the reaper must never touch
 * it (ADR 0029).
 *
 * A busy runner's removal answer is "busy": 409 `JobStillRunningException` on the
 * Actions-service path mayfly uses, 422 on the REST path (doc/github-scaleset.md §7). The model
 * and the aggregate name it busy, never by a status code.
 *
 * GitHub's listings lag behind a mint whose reply was lost (CP-05): such a runner exists before
 * any listing shows it (`listed`), so the reaper (P10) records `RecordAbsent` only after a first
 * empty listing by name and a second one past a grace period at least as long as that lag
 * (`emptyListings`, the reaper's memory, which a restart loses: it then lists again).
 *
 * P12's grace (GH-12): a runner's exit may never be reported (`runnerExits` with `seen` false,
 * or a runner that lingers), and a job's completion may never arrive (`jobCompletionLost`). Once
 * one half has been missing for the grace G, the manager probes the runner by its journaled id
 * and `retireOnProbe` asks for the retirement, which P11 then serves as any other. A runner that
 * exited with no job seen on it waits the same G (owner, 2026-12-22): the service holds a job's
 * messages for up to a long poll, so a short job's start and end may be read only after its
 * runner's exit (`jobStartsUnread`, `jobStartRead`, `jobCompletesUnread`, `jobEndRead`).
 * G is time and is not modelled, but for the one thing it promises: by its end, a message GitHub
 * had to deliver has been read (`factsRead`; the configuration's floor is the hold plus the
 * exit's own delay). A message later than G, in an outage the manager does not restart in, is
 * outside this model. Beyond that the probe is allowed at once, so every longer G, and one a
 * restart began again, is covered.
 *
 * Ghost state (`g`) records history for the invariants and never feeds a guard.
 */
module registration {
  // ---- constants ----------------------------------------------------------------------------

  /// Attempts, each with its own registration stream; its number is also its runner name (the
  /// VM name, unique per attempt) and the id GitHub assigns to that name's runner.
  pure val ATTEMPTS = Set(1, 2)
  /// A runner of our name shape that mayfly never journaled.
  pure val FOREIGN = 9
  pure val RUNNER_IDS = Set(1, 2, FOREIGN)
  pure val NONE = 0

  // Phases of a registration (dm §6.5; `PresumedLeaked` and `DeregistrationRequested` are the
  // `leaked` and `dereg` overlays below, as in the aggregate).
  pure val UNREQUESTED = "Unrequested"
  pure val REQUESTED = "Requested"
  pure val ISSUE_UNKNOWN = "IssueUnknown"
  pure val ISSUED = "Issued"
  pure val DELIVERED = "Delivered"
  pure val CONNECTED = "Connected"
  pure val CONSUMED = "Consumed"
  pure val COMPLETED = "Completed"
  pure val DEREGISTERED = "Deregistered"
  pure val ABSENT = "Absent"

  // The deregistration overlay.
  pure val NO_DEREG = "none"
  pure val DEREG_REQUESTED = "requested"

  // An attempt's retirement.
  pure val NOT_RETIRING = "none"
  pure val RETIRE_REQUESTED = "requested"
  pure val RETIRE_CONFIRMED = "confirmed"

  // P11's choice for a requested retirement (`retirement_step` in the aggregate).
  pure val DEREGISTER = "deregister"
  pure val CONFIRM = "confirm"
  pure val WITHDRAW = "withdraw"
  pure val WAIT = "wait"

  // The reaper's empty listings by name of an unknown issue (P10, CP-05): none yet, a first one,
  // and the grace period passed since it.
  pure val NO_LISTING = 0
  pure val FIRST_EMPTY = 1
  pure val GRACE_PASSED = 2

  // ---- state --------------------------------------------------------------------------------

  type Reg = {
    phase: str,
    // journaled from RegistrationIssued or RegistrationFoundByName; NONE before
    runnerId: int,
    // presumed leaked (P13, or found by name after an unknown issue)
    leaked: bool,
    dereg: str,
    // the retirement the pending request serves; NONE for a leaked runner's (P13, P14)
    deregFor: int,
    // the retirement GitHub answered busy for (I21: final for that retirement); NONE if none
    busyFor: int,
  }

  type Att = {
    retire: str,
    vm: bool,
    // RequestRetirement commands so far: each retirement's number
    retirements: int,
    // the launch's outcome is unknown: the attempt recorded RunnerLaunchUnknown, or nothing answered
    // the launch (CP-17). It refuses every `BindJob` then: it does not listen
    launchUnknown: bool,
    // the attempt recorded RunnerExited (GH-12)
    exited: bool,
    // the attempt recorded JobBound (GH-12)
    bound: bool,
    // a restart orphaned the JIT handle while its launch was in flight (`JitHandleOrphaned`): the
    // attempt listens once the launch is answered, and refuses every `BindJob` (GH-12)
    orphaned: bool,
    // GitHub answered busy to a retirement's removal and the wait before the next one runs (CP-12;
    // the reconciler's memory, never journaled)
    waits: bool,
  }

  /// One runner on GitHub's list; `listed` once GitHub's listings show it (they lag behind a mint
  /// whose reply was lost). `startUnread` and `endUnread` (GH-12): its job's `JobStarted` or
  /// `JobCompleted` is waiting to be read.
  type Runner = { present: bool, listed: bool, name: int, online: bool, busy: bool, jobDone: bool,
    startUnread: bool, endUnread: bool }

  type Ghost = {
    // what the last action was: "init" | "command" | "observation" | "world"
    lastKind: str,
    // the kind of the last action, if it took a registration out of IssueUnknown; "" otherwise
    unknownLeftBy: str,
    // generatejitconfig calls per runner name
    mints: int -> int,
    // names whose issue outcome was ever Unknown
    unknownNames: Set[int],
    remintAfterUnknown: bool,
    // a runner removed by an id no registration journaled
    deletedUnjournaled: bool,
    // a VM stopped while its runner was still on GitHub's list, whether the runner lived in it
    // or was seen exiting (GH-12)
    stoppedWhileRegistered: bool,
    // a VM stopped while GitHub had a job running on its runner, which lived in it (GH-12)
    stoppedUnderJob: bool,
    // (attempt, retirement) answered busy, and confirmed
    busyRetirements: Set[(int, int)],
    confirmedRetirements: Set[(int, int)],
    // launches of a JIT config per attempt, unknown outcomes included
    deliveries: int -> int,
    deliveredWhileLeaked: bool,
    // runner ids seen online by the confirmation
    seenOnline: Set[int],
    // attempts whose retirement P12's grace asked for (GH-12)
    graceRetired: Set[int],
    // a job's message read after such a retirement had settled the registration, which refuses
    // it: the job's result is lost (GH-12)
    lostToGrace: bool,
    // a retirement asked again before the wait after a busy answer was over (CP-12)
    askedWhileWaiting: bool,
  }

  var regs: int -> Reg
  var atts: int -> Att
  var gh: int -> Runner
  var vmRunner: int -> bool
  var ghUp: bool
  /// The reaper's empty listings by name per attempt (policy memory, never journaled).
  var emptyListings: int -> int
  var g: Ghost

  // ---- helpers ------------------------------------------------------------------------------

  /// Nothing more happens at GitHub for it: never requested, deregistered or absent.
  pure def settled(r: Reg): bool = Set(UNREQUESTED, DEREGISTERED, ABSENT).contains(r.phase)

  /// The registration holds a runner id GitHub may still list.
  pure def holdsRunner(r: Reg): bool = r.runnerId != NONE and not(settled(r))

  /// On the reaper's list (P10, P13, P14): an unknown issue, or a journaled runner presumed
  /// leaked or waiting for its deregistration.
  pure def onReaperList(r: Reg): bool =
    r.phase == ISSUE_UNKNOWN or (holdsRunner(r) and (r.leaked or r.dereg == DEREG_REQUESTED))

  /// P11: what retirement `k` of the attempt does next, given its registration. A busy answer
  /// for this retirement withdraws it; a runner whose JIT config may have reached the VM is
  /// deregistered first; with no runner that could be in the VM the retirement is confirmed.
  pure def retirementStep(r: Reg, k: int): str =
    if (r.busyFor == k) WITHDRAW
    else if (Set(UNREQUESTED, ISSUE_UNKNOWN, ABSENT, DEREGISTERED).contains(r.phase)) CONFIRM
    else if (r.phase == REQUESTED) WAIT
    else if (r.dereg == DEREG_REQUESTED) WAIT
    else DEREGISTER

  /// P11's step for the attempt's current retirement.
  pure def stepOf(r: Reg, at: Att): str = retirementStep(r, at.retirements)

  pure def leftUnknown(before: int -> Reg, after: int -> Reg): bool =
    ATTEMPTS.exists(i => before.get(i).phase == ISSUE_UNKNOWN and after.get(i).phase != ISSUE_UNKNOWN)

  pure def ghostAfter(g0: Ghost, kind: str, before: int -> Reg, after: int -> Reg): Ghost = {
    ...g0,
    lastKind: kind,
    unknownLeftBy: if (leftUnknown(before, after)) kind else "",
  }

  action commit(kind: str, r: int -> Reg, at: int -> Att, runners: int -> Runner,
                inVm: int -> bool, ghost: Ghost): bool = all {
    regs' = r,
    atts' = at,
    gh' = runners,
    vmRunner' = inVm,
    ghUp' = ghUp,
    emptyListings' = emptyListings,
    g' = ghostAfter(ghost, kind, regs, r),
  }

  /// A reaper's listing by name: what the journal records and the reaper's memory of it.
  action commitListing(r: int -> Reg, listings: int -> int): bool = all {
    regs' = r,
    atts' = atts,
    gh' = gh,
    vmRunner' = vmRunner,
    ghUp' = ghUp,
    emptyListings' = listings,
    g' = ghostAfter(g, "observation", regs, r),
  }

  // ---- init ---------------------------------------------------------------------------------

  action init = all {
    regs' = ATTEMPTS.mapBy(_ => { phase: UNREQUESTED, runnerId: NONE, leaked: false, dereg: NO_DEREG, deregFor: NONE,
      busyFor: NONE }),
    atts' = ATTEMPTS.mapBy(_ => { retire: NOT_RETIRING, vm: true, retirements: 0, launchUnknown: false,
      exited: false, bound: false, orphaned: false, waits: false }),
    gh' = RUNNER_IDS.mapBy(id =>
      if (id == FOREIGN) { present: true, listed: true, name: FOREIGN, online: true, busy: false, jobDone: false,
        startUnread: false, endUnread: false }
      else { present: false, listed: false, name: id, online: false, busy: false, jobDone: false,
        startUnread: false, endUnread: false }),
    vmRunner' = ATTEMPTS.mapBy(_ => false),
    ghUp' = true,
    emptyListings' = ATTEMPTS.mapBy(_ => NO_LISTING),
    g' = {
      lastKind: "init", unknownLeftBy: "", mints: ATTEMPTS.mapBy(_ => 0), unknownNames: Set(),
      remintAfterUnknown: false, deletedUnjournaled: false, stoppedWhileRegistered: false,
      stoppedUnderJob: false,
      busyRetirements: Set(), confirmedRetirements: Set(), deliveries: ATTEMPTS.mapBy(_ => 0),
      deliveredWhileLeaked: false, seenOnline: Set(), graceRetired: Set(), lostToGrace: false,
      askedWhileWaiting: false,
    },
  }

  // ---- registration and mint (P9, P10) ------------------------------------------------------

  /// `RequestRegistration{attempt_id, runner_name}` once the attempt is activated.
  action requestRegistration(i: int): bool = all {
    regs.get(i).phase == UNREQUESTED,
    atts.get(i).vm,
    atts.get(i).retire == NOT_RETIRING,
    commit("command", regs.set(i, { ...regs.get(i), phase: REQUESTED }), atts, gh, vmRunner, g),
  }

  /// The mint's ghost: one more `generatejitconfig` call for this name.
  pure def minted(g0: Ghost, i: int): Ghost = {
    ...g0,
    mints: g0.mints.set(i, g0.mints.get(i) + 1),
    remintAfterUnknown: g0.remintAfterUnknown or g0.unknownNames.contains(i),
  }

  pure def registered(runners: int -> Runner, i: int, listed: bool): int -> Runner =
    runners.set(i, { present: true, listed: listed, name: i, online: false, busy: false, jobDone: false,
      startUnread: false, endUnread: false })

  /// `generatejitconfig` answered: `RecordIssued{runner_id}`.
  action mintAnswered(i: int): bool = all {
    ghUp,
    regs.get(i).phase == REQUESTED,
    commit("observation",
      regs.set(i, { ...regs.get(i), phase: ISSUED, runnerId: i }),
      atts, registered(gh, i, true), vmRunner, minted(g, i)),
  }

  /// The mint's reply was lost: GitHub may or may not have registered the runner, and a runner
  /// it registered is not listed yet; `RecordIssueUnknown`. Never retried with the same name.
  action mintLost(i: int, applied: bool): bool = all {
    regs.get(i).phase == REQUESTED,
    commit("command",
      regs.set(i, { ...regs.get(i), phase: ISSUE_UNKNOWN }),
      atts, if (applied and ghUp) registered(gh, i, false) else gh, vmRunner,
      { ...minted(g, i), unknownNames: g.unknownNames.union(Set(i)) }),
  }

  /// A definite refusal of the mint (nothing was created): `RecordAbsent`.
  action mintRefused(i: int): bool = all {
    ghUp,
    regs.get(i).phase == REQUESTED,
    commit("observation", regs.set(i, { ...regs.get(i), phase: ABSENT }), atts, gh, vmRunner,
      minted(g, i)),
  }

  /// Whether GitHub's listing by name shows a runner named for attempt `i`.
  pure def listedByName(runners: int -> Runner, i: int): bool =
    RUNNER_IDS.exists(id => runners.get(id).present and runners.get(id).listed and runners.get(id).name == i)

  /// P10: the reaper lists runners by the unknown issue's name. A runner listed:
  /// `RecordFoundByName{runner_id}` (journaled, presumed leaked, then deregistered). None: the
  /// first empty listing is only remembered; `RecordAbsent` takes a second empty listing past the
  /// grace period (CP-05), since the listing may lag behind the lost mint.
  action reaperByName(i: int): bool = {
    val r = regs.get(i)
    val found = listedByName(gh, i)
    val seen = emptyListings.get(i)
    all {
      ghUp,
      r.phase == ISSUE_UNKNOWN,
      any {
        all {
          found,
          commitListing(regs.set(i, { ...r, phase: ISSUED, runnerId: i, leaked: true }),
            emptyListings.set(i, NO_LISTING)),
        },
        all {
          not(found),
          seen == NO_LISTING,
          commitListing(regs, emptyListings.set(i, FIRST_EMPTY)),
        },
        all {
          not(found),
          seen == GRACE_PASSED,
          commitListing(regs.set(i, { ...r, phase: ABSENT }), emptyListings.set(i, NO_LISTING)),
        },
      },
    }
  }

  /// The grace period passes after the reaper's first empty listing. It is at least as long as
  /// GitHub's listing lag, so by now every runner of the name is listed.
  action graceElapses(i: int): bool = all {
    emptyListings.get(i) == FIRST_EMPTY,
    regs' = regs,
    atts' = atts,
    gh' = RUNNER_IDS.mapBy(id =>
      if (gh.get(id).present and gh.get(id).name == i) { ...gh.get(id), listed: true } else gh.get(id)),
    vmRunner' = vmRunner,
    ghUp' = ghUp,
    emptyListings' = emptyListings.set(i, GRACE_PASSED),
    g' = ghostAfter(g, "world", regs, regs),
  }

  /// A restart of the daemon: the reaper's memory of its empty listings is lost (it is never
  /// journaled), so each unknown issue starts over with a first listing.
  action reaperRestarts: bool = all {
    regs' = regs,
    atts' = atts,
    gh' = gh,
    vmRunner' = vmRunner,
    ghUp' = ghUp,
    emptyListings' = ATTEMPTS.mapBy(_ => NO_LISTING),
    g' = ghostAfter(g, "world", regs, regs),
  }

  /// The world: GitHub's listings catch up with a runner registered by a lost mint.
  action listingCatchesUp(i: int): bool = all {
    gh.get(i).present,
    not(gh.get(i).listed),
    commit("world", regs, atts, gh.set(i, { ...gh.get(i), listed: true }), vmRunner, g),
  }

  // ---- delivery and confirmation (P9, P13) --------------------------------------------------

  pure def canDeliver(r: Reg, at: Att, delivered: int): bool = and {
    r.phase == ISSUED,
    not(r.leaked),
    at.retire == NOT_RETIRING,
    at.vm,
    delivered == 0,
  }

  /// `LaunchRunner{handle}` succeeded: the runner lives in the VM; `RecordDelivered`.
  action deliver(i: int): bool = all {
    canDeliver(regs.get(i), atts.get(i), g.deliveries.get(i)),
    commit("observation",
      regs.set(i, { ...regs.get(i), phase: DELIVERED }),
      atts, gh, vmRunner.set(i, true),
      { ...g, deliveries: g.deliveries.set(i, g.deliveries.get(i) + 1),
        deliveredWhileLeaked: g.deliveredWhileLeaked or regs.get(i).leaked }),
  }

  /// The launch's outcome is Unknown (`RunnerLaunchUnknown` on the attempt, or a deadline or a restart
  /// with no answer, CP-17): the runner may or may not live in the VM; the registration stays Issued until P13 presumes it leaked.
  action deliverUnknown(i: int, applied: bool): bool = all {
    canDeliver(regs.get(i), atts.get(i), g.deliveries.get(i)),
    commit("command", regs,
      atts.set(i, { ...atts.get(i), launchUnknown: true }), gh, vmRunner.set(i, applied),
      { ...g, deliveries: g.deliveries.set(i, g.deliveries.get(i) + 1),
        deliveredWhileLeaked: g.deliveredWhileLeaked or regs.get(i).leaked }),
  }

  /// The launch took effect, but a restart orphaned its handle before the answer was recorded
  /// (`JitHandleOrphaned`, then `RunnerLaunched`): the runner lives in the VM, the attempt listens
  /// and never binds a job, and the registration stays Issued, since only a taken handle records a
  /// delivery. P13 presumes it leaked.
  action deliverOrphaned(i: int): bool = all {
    canDeliver(regs.get(i), atts.get(i), g.deliveries.get(i)),
    commit("command", regs,
      atts.set(i, { ...atts.get(i), orphaned: true }), gh, vmRunner.set(i, true),
      { ...g, deliveries: g.deliveries.set(i, g.deliveries.get(i) + 1),
        deliveredWhileLeaked: g.deliveredWhileLeaked or regs.get(i).leaked }),
  }

  /// The world: a runner in a running VM connects to GitHub.
  action runnerConnects(i: int): bool = all {
    vmRunner.get(i),
    atts.get(i).vm,
    gh.get(i).present,
    not(gh.get(i).online),
    commit("world", regs, atts, gh.set(i, { ...gh.get(i), online: true }), vmRunner, g),
  }

  /// The confirmation (ADR 0038): the issued runner id is online; `RecordConnected{runner_id}`.
  action confirmOnline(i: int): bool = {
    val r = regs.get(i)
    all {
      ghUp,
      r.phase == DELIVERED,
      gh.get(r.runnerId).present,
      gh.get(r.runnerId).online,
      commit("observation", regs.set(i, { ...r, phase: CONNECTED }), atts, gh, vmRunner,
        { ...g, seenOnline: g.seenOnline.union(Set(r.runnerId)) }),
    }
  }

  /// P13: `PresumeLeaked{reason}` after a launch of unknown outcome or an orphaned handle, or when
  /// a delivered runner is not seen online by the deadline (taken at any time: the deadline is not
  /// modelled). A job already consumed or completed does not disable it (GH-12's review).
  action presumeLeaked(i: int): bool = {
    val r = regs.get(i)
    all {
      Set(ISSUED, DELIVERED, CONNECTED, CONSUMED, COMPLETED).contains(r.phase),
      not(r.leaked),
      atts.get(i).launchUnknown or atts.get(i).orphaned or r.phase == DELIVERED,
      commit("command", regs.set(i, { ...r, leaked: true }), atts, gh, vmRunner, g),
    }
  }

  // ---- jobs (P12) ---------------------------------------------------------------------------

  /// Whether the attempt binds a job of its runner once it listens: not with its handle orphaned, nor
  /// while its launch is unknown.
  pure def bindsJob(at: Att): bool = not(at.orphaned) and not(at.launchUnknown)

  /// GitHub gives an online idle runner its one job; `JobStarted` is recorded (`RecordConsumed`),
  /// and bound unless the attempt's handle is orphaned.
  action jobStarts(i: int): bool = {
    val r = regs.get(i)
    all {
      gh.get(i).present,
      gh.get(i).online,
      not(gh.get(i).busy),
      not(gh.get(i).jobDone),
      commit("observation",
        regs.set(i,
          if (Set(ISSUED, DELIVERED, CONNECTED).contains(r.phase)) { ...r, phase: CONSUMED }
          else r),
        atts.set(i, { ...atts.get(i), bound: bindsJob(atts.get(i)) }),
        gh.set(i, { ...gh.get(i), busy: true }),
        vmRunner, g),
    }
  }

  /// The job completes; the service removes the ephemeral runner; `RecordCompleted{result}`.
  action jobCompletes(i: int): bool = {
    val r = regs.get(i)
    all {
      gh.get(i).busy,
      not(gh.get(i).startUnread),
      commit("observation",
        regs.set(i, { ...r, phase: if (r.phase == CONSUMED) COMPLETED else r.phase }),
        atts,
        gh.set(i, { ...gh.get(i), present: false, online: false, busy: false, jobDone: true }),
        vmRunner, g),
    }
  }

  /// The job completes, the service removes the ephemeral runner, and `JobCompleted` never
  /// reaches the registration (lost, or without a `runnerId`: GH-04's limitation).
  action jobCompletionLost(i: int): bool = all {
    gh.get(i).busy,
    commit("world", regs, atts,
      gh.set(i, { ...gh.get(i), present: false, online: false, busy: false, jobDone: true }),
      vmRunner, g),
  }

  /// A job starts on the runner and its `JobStarted` waits at GitHub (GH-12): up to a long poll,
  /// p90 48 s (doc/github-scaleset.md §4.1).
  action jobStartsUnread(i: int): bool = all {
    gh.get(i).present,
    gh.get(i).online,
    not(gh.get(i).busy),
    not(gh.get(i).jobDone),
    commit("world", regs, atts, gh.set(i, { ...gh.get(i), busy: true, startUnread: true }),
      vmRunner, g),
  }

  /// The job completes and its `JobCompleted` waits too, behind the start's if that is unread.
  action jobCompletesUnread(i: int): bool = all {
    gh.get(i).busy,
    commit("world", regs, atts,
      gh.set(i, { ...gh.get(i), present: false, online: false, busy: false, jobDone: true,
        endUnread: true }),
      vmRunner, g),
  }

  /// The ghost of a job's message read: lost when P12's grace settled the registration before.
  pure def factRead(g0: Ghost, r: Reg, i: int): Ghost =
    { ...g0, lostToGrace: g0.lostToGrace or (settled(r) and g0.graceRetired.contains(i)) }

  /// The late `JobStarted` is read: `RecordConsumed` on the registration, refused once settled,
  /// and `BindJob` on the attempt, refused once its runner exited or its handle was orphaned (the
  /// registration alone knows the job then).
  action jobStartRead(i: int): bool = {
    val r = regs.get(i)
    val at = atts.get(i)
    all {
      gh.get(i).startUnread,
      commit("observation",
        regs.set(i,
          if (Set(ISSUED, DELIVERED, CONNECTED).contains(r.phase)) { ...r, phase: CONSUMED }
          else r),
        atts.set(i, { ...at, bound: at.bound or (at.vm and not(at.exited) and bindsJob(at)) }),
        gh.set(i, { ...gh.get(i), startUnread: false }), vmRunner, factRead(g, r, i)),
    }
  }

  /// The late `JobCompleted` is read, after the start: `RecordCompleted` on the registration.
  action jobEndRead(i: int): bool = {
    val r = regs.get(i)
    all {
      gh.get(i).endUnread,
      not(gh.get(i).startUnread),
      commit("observation",
        regs.set(i, { ...r, phase: if (r.phase == CONSUMED) COMPLETED else r.phase }), atts,
        gh.set(i, { ...gh.get(i), endUnread: false }), vmRunner, factRead(g, r, i)),
    }
  }

  /// The runner process ends, with or without a job done, and GitHub shows it offline; the
  /// attempt records `RunnerExited` when the observation is `seen` (DP-09), and nothing when it
  /// is lost. One that took no job stays on GitHub's list; one that dies under its job stays
  /// busy there until the service gives the job up (`jobCompletes`, `jobCompletionLost`).
  action runnerExits(i: int, seen: bool): bool = all {
    vmRunner.get(i),
    atts.get(i).vm,
    commit(if (seen) "observation" else "world", regs,
      atts.set(i, { ...atts.get(i), exited: seen }),
      if (gh.get(i).present) gh.set(i, { ...gh.get(i), online: false }) else gh,
      vmRunner.set(i, false), g),
  }

  // ---- P12's grace (GH-12) ------------------------------------------------------------------

  /// One of the two ends of a taken job is known: its completion with no exit seen, or the exit
  /// with no completion; or the runner exited with no job seen on it, whose messages may be on
  /// their way. A deregistered runner is a job's end too (`deregisteredRunsNoJob`): a
  /// leaked one is removed by its id once its job is over, and its completion is then refused.
  pure def halfEnded(r: Reg, at: Att): bool = and {
    at.retire == NOT_RETIRING,
    at.vm,
    or {
      r.phase == COMPLETED and not(at.exited),
      r.phase == DEREGISTERED and at.bound and not(at.exited),
      r.phase == CONSUMED and at.exited,
      unboundExit(r, at),
    },
  }

  /// The runner exited and no job of it is known.
  pure def unboundExit(r: Reg, at: Att): bool =
    at.exited and Set(ISSUED, DELIVERED, CONNECTED).contains(r.phase)

  /// What the end of G promises: no message about the runner's job is still to be read.
  pure def factsRead(runner: Runner): bool = not(runner.startUnread) and not(runner.endUnread)

  /// What the probe of the runner by its journaled id reads. Absent, offline or idle, no job can
  /// run on it (a JIT runner takes one); busy is drift and concludes nothing.
  pure def probedBusy(runner: Runner): bool = runner.present and runner.busy

  /// The grace expired and the probe answered: the retirement is requested, and P11 deregisters
  /// before any stop. While GitHub does not answer (`ghUp`), or answers busy, nothing is
  /// concluded and the grace begins again.
  action retireOnProbe(i: int): bool = {
    val at = atts.get(i)
    all {
      ghUp,
      halfEnded(regs.get(i), at),
      factsRead(gh.get(i)),
      not(probedBusy(gh.get(regs.get(i).runnerId))),
      commit("command", regs,
        atts.set(i, { ...at, retire: RETIRE_REQUESTED, retirements: at.retirements + 1 }),
        gh, vmRunner, { ...g, graceRetired: g.graceRetired.union(Set(i)) }),
    }
  }

  // ---- retirement and deregistration (P11, P13, P14) ----------------------------------------

  /// The journal shows the runner's job over: it completed, or the runner exited.
  pure def jobOver(r: Reg, at: Att): bool = r.phase == COMPLETED or at.exited

  /// The ghost after a retirement request on `at`: whether a busy answer's wait still ran.
  pure def askedAfterBusy(g0: Ghost, r: Reg, at: Att): Ghost =
    { ...g0, askedWhileWaiting: g0.askedWhileWaiting or (at.waits and not(jobOver(r, at))) }

  /// The wait after a busy answer passes (five minutes: `reconcile::Settings::busy_retry`). Also
  /// taken by a restart, which loses the wait: one more request, never a loop.
  action waitElapses(i: int): bool = all {
    atts.get(i).waits,
    commit("world", regs, atts.set(i, { ...atts.get(i), waits: false }), gh, vmRunner, g),
  }

  /// `RequestRetirement` on the attempt (never while it is busy: one with an orphaned handle
  /// never is, whatever its registration consumed): a drain's, terminal mode's stop's, an operator's
  /// or a completed job's. It waits for no grace, a runner that exited with its job's messages
  /// unread included: whoever asked accepts that such a job's result is not recorded. A runner
  /// GitHub answered busy for is asked again only once the wait is over (`waitElapses`) or the
  /// journal shows its job over (CP-12). An operator's own request, one per command, is not held
  /// back in the code; it is not told apart here. The ghost flags a request the wait should have
  /// held, whatever the guard lets through: without the guard `busyAskedOnceAWait` fails.
  action requestRetirement(i: int): bool = {
    val at = atts.get(i)
    all {
      at.retire == NOT_RETIRING,
      at.vm,
      regs.get(i).phase != CONSUMED or not(bindsJob(at)),
      not(at.waits) or jobOver(regs.get(i), at),
      commit("command", regs,
        atts.set(i, { ...at, retire: RETIRE_REQUESTED, retirements: at.retirements + 1 }),
        gh, vmRunner, askedAfterBusy(g, regs.get(i), at)),
    }
  }

  /// The automatic stop of a quarantined VM (KER-04F) asks for the deregistration first, as a
  /// retirement does, and P11 serves it the same way (ADR 0076: the attempt's
  /// `StopDeregistrationRequested` is its key). Unlike a retirement it is asked whatever the
  /// registration's phase: a quarantine does not wait for the job to end, and a job the attempt
  /// never saw bound may be running; GitHub then answers busy, the stop is withdrawn and the VM
  /// keeps running (its quarantine holds its capacity anyway). While GitHub cannot be reached
  /// nothing answers, and the stop waits. A quarantine during a pending retirement re-keys it:
  /// the attempt's `AttemptQuarantined` clears its `RetirementRequested` and its
  /// `StopDeregistrationRequested` is the new key (DEC-06F), so a busy answer to the old
  /// retirement's request does not withdraw the stop, and a removal still in flight for it
  /// serves the stop when it answers (`quarantineDuringPendingRetirementTest`). Only a confirmed
  /// retirement is not re-keyed: P11 has already answered it (`Retiring` in the attempt).
  action requestQuarantineStop(i: int): bool = {
    val at = atts.get(i)
    all {
      at.retire != RETIRE_CONFIRMED,
      at.vm,
      commit("command", regs,
        atts.set(i, { ...at, retire: RETIRE_REQUESTED, retirements: at.retirements + 1 }),
        gh, vmRunner, g),
    }
  }

  /// `RequestDeregistration{reason}`: for a retirement (P11), or for a leaked runner (P13, P14);
  /// only with a journaled runner id (I19).
  action requestDeregistration(i: int): bool = {
    val r = regs.get(i)
    val forRetirement = atts.get(i).retire == RETIRE_REQUESTED and stepOf(r, atts.get(i)) == DEREGISTER
    all {
      holdsRunner(r),
      r.dereg == NO_DEREG,
      forRetirement or r.leaked,
      commit("command",
        regs.set(i, { ...r, dereg: DEREG_REQUESTED,
          deregFor: if (forRetirement) atts.get(i).retirements else NONE }),
        atts, gh, vmRunner, g),
    }
  }

  /// The removal call by the journaled id: 204 or 404 deregisters; busy refuses; a lost reply
  /// leaves the request pending (it is retried by id, which is idempotent).
  action deregisterCall(i: int, replyLost: bool): bool = {
    val r = regs.get(i)
    val id = r.runnerId
    val runner = gh.get(id)
    val busy = runner.present and runner.busy
    val after = if (busy) gh else gh.set(id, { ...runner, present: false, online: false })
    val at = atts.get(i)
    all {
      ghUp,
      r.dereg == DEREG_REQUESTED,
      commit("observation",
        if (replyLost) regs
        else if (busy)
          regs.set(i, { ...r, dereg: NO_DEREG, deregFor: NONE,
            busyFor: if (r.deregFor != NONE) r.deregFor else r.busyFor })
        else regs.set(i, { ...r, phase: DEREGISTERED, dereg: NO_DEREG, deregFor: NONE }),
        atts, after, vmRunner,
        {
          ...g,
          deletedUnjournaled: g.deletedUnjournaled
            or (not(busy) and runner.present and not(ATTEMPTS.exists(j => regs.get(j).runnerId == id))),
          busyRetirements:
            if (busy and not(replyLost) and r.deregFor != NONE)
              g.busyRetirements.union(Set((i, r.deregFor)))
            else g.busyRetirements,
        }),
    }
  }

  /// P11: `ConfirmRetirement` when the registration allows the stop.
  action confirmRetirement(i: int): bool = {
    val at = atts.get(i)
    all {
      at.retire == RETIRE_REQUESTED,
      stepOf(regs.get(i), at) == CONFIRM,
      commit("command", regs, atts.set(i, { ...at, retire: RETIRE_CONFIRMED }), gh, vmRunner,
        { ...g, confirmedRetirements: g.confirmedRetirements.union(Set((i, at.retirements))) }),
    }
  }

  /// P11: `WithdrawRetirement` after a busy answer (I21); the wait before the next request begins
  /// (CP-12).
  action withdrawRetirement(i: int): bool = {
    val at = atts.get(i)
    all {
      at.retire == RETIRE_REQUESTED,
      stepOf(regs.get(i), at) == WITHDRAW,
      commit("command", regs, atts.set(i, { ...at, retire: NOT_RETIRING, waits: true }), gh,
        vmRunner, g),
    }
  }

  /// The attempt's cleanup stops the VM: its runner, if any, dies and goes offline.
  action stopVm(i: int): bool = {
    val at = atts.get(i)
    val stillListed = RUNNER_IDS.exists(id => gh.get(id).present and gh.get(id).name == i)
    all {
      at.retire == RETIRE_CONFIRMED,
      at.vm,
      commit("observation", regs, atts.set(i, { ...at, vm: false }),
        if (gh.get(i).present) gh.set(i, { ...gh.get(i), online: false }) else gh,
        vmRunner.set(i, false),
        { ...g,
          stoppedWhileRegistered:
            g.stoppedWhileRegistered or ((vmRunner.get(i) or at.exited) and stillListed),
          stoppedUnderJob: g.stoppedUnderJob or (vmRunner.get(i) and gh.get(i).busy) }),
    }
  }

  /// GitHub becomes unreachable, or reachable again.
  action ghToggles = all {
    regs' = regs,
    atts' = atts,
    gh' = gh,
    vmRunner' = vmRunner,
    ghUp' = not(ghUp),
    emptyListings' = emptyListings,
    g' = ghostAfter(g, "world", regs, regs),
  }

  // ---- step relations -----------------------------------------------------------------------

  /// Every stimulus, for either attempt.
  action step = {
    nondet i = ATTEMPTS.oneOf()
    nondet flag = Set(true, false).oneOf()
    any {
      requestRegistration(i),
      mintAnswered(i),
      mintLost(i, flag),
      mintRefused(i),
      reaperByName(i),
      graceElapses(i),
      listingCatchesUp(i),
      reaperRestarts,
      deliver(i),
      deliverUnknown(i, flag),
      deliverOrphaned(i),
      runnerConnects(i),
      confirmOnline(i),
      presumeLeaked(i),
      jobStarts(i),
      jobCompletes(i),
      jobCompletionLost(i),
      jobStartsUnread(i),
      jobCompletesUnread(i),
      jobStartRead(i),
      jobEndRead(i),
      runnerExits(i, flag),
      retireOnProbe(i),
      waitElapses(i),
      requestRetirement(i),
      requestQuarantineStop(i),
      requestDeregistration(i),
      deregisterCall(i, flag),
      confirmRetirement(i),
      withdrawRetirement(i),
      stopVm(i),
      ghToggles,
    }
  }

  /// The removal race, biased: one attempt, GitHub up and every mint answered, so a walk
  /// delivers and connects a runner and then meets its retirement, a job that starts while the
  /// deregistration is in flight, busy answers, lost replies, a launch of unknown outcome and
  /// the leak path. A uniform walk of `step` spends most of its depth on the other attempt,
  /// outages and unknown issues.
  action raceStep = {
    nondet flag = Set(true, false).oneOf()
    any {
      requestRegistration(1),
      mintAnswered(1),
      deliver(1),
      deliverUnknown(1, flag),
      deliverOrphaned(1),
      runnerConnects(1),
      confirmOnline(1),
      presumeLeaked(1),
      jobStarts(1),
      jobCompletes(1),
      jobCompletionLost(1),
      jobStartsUnread(1),
      jobCompletesUnread(1),
      jobStartRead(1),
      jobEndRead(1),
      runnerExits(1, flag),
      retireOnProbe(1),
      waitElapses(1),
      requestRetirement(1),
      requestQuarantineStop(1),
      requestDeregistration(1),
      deregisterCall(1, flag),
      confirmRetirement(1),
      withdrawRetirement(1),
      stopVm(1),
    }
  }

  // ---- invariants ---------------------------------------------------------------------------

  /// I19: a runner is removed only by an id a registration journaled; the foreign runner of our
  /// name shape stays.
  val i19OnlyJournaledIdsDeregistered = and {
    not(g.deletedUnjournaled),
    gh.get(FOREIGN).present,
  }

  /// I19: a runner name is minted at most once, ever.
  val i19NameIssuedOnce = ATTEMPTS.forall(i => g.mints.get(i) <= 1)

  /// noRemintAfterUnknown: an issue of unknown outcome is never retried with the same name.
  val noRemintAfterUnknown = not(g.remintAfterUnknown)

  /// I20: once its VM is stopped, a registration is settled or on the reaper's list.
  val i20SettledOrOnReaperList =
    ATTEMPTS.forall(i => not(atts.get(i).vm) implies (settled(regs.get(i)) or onReaperList(regs.get(i))))

  /// I21, deregisterBeforeStop: no VM is stopped while its runner is still on GitHub's list,
  /// a runner seen exiting included (GH-12).
  val deregisterBeforeStop = not(g.stoppedWhileRegistered)

  /// GH-12: a registration recorded deregistered has no job running on its runner: GitHub refuses
  /// the removal of a busy one, and a runner it removed takes no job. So the removal is evidence
  /// that a busy attempt's job is over, with no completion recorded.
  val deregisteredRunsNoJob = ATTEMPTS.forall(i =>
    regs.get(i).phase == DEREGISTERED implies not(gh.get(i).present and gh.get(i).busy))

  /// I14, I21 (GH-12): no VM is stopped under a job its runner runs.
  val noStopUnderAJob = not(g.stoppedUnderJob)

  /// graceLosesNoJob (GH-12; owner, 2026-12-22): assuming G outlasts GitHub's delay
  /// (`factsRead`, a guard and not a result), P12's grace never retires an attempt whose runner's
  /// job has a message still to be read, so no short job's result is refused by the registration
  /// that retirement settled.
  val graceLosesNoJob = not(g.lostToGrace)

  /// I21: a busy answer cancels that retirement: it is never confirmed.
  val i21BusyCancelsRetirement = g.busyRetirements.intersect(g.confirmedRetirements) == Set()

  /// busyAskedOnceAWait (CP-12): a runner GitHub answered busy for is not asked to retire again
  /// before the wait is over, unless its job is known to be. While a run stops, each answer's
  /// commit starts a pass, so without the wait the requests would follow each other in a loop.
  val busyAskedOnceAWait = not(g.askedWhileWaiting)

  /// I22 (registration half): a JIT config is minted and launched at most once per
  /// registration, never once it is presumed leaked, and the online confirmation names the
  /// issued runner id.
  val i22IssuedAndDeliveredOnce = and {
    ATTEMPTS.forall(i => g.deliveries.get(i) <= 1),
    not(g.deliveredWhileLeaked),
    ATTEMPTS.forall(i => regs.get(i).phase == CONNECTED implies g.seenOnline.contains(regs.get(i).runnerId)),
  }

  /// An issue of unknown outcome leaves IssueUnknown only on an observation (the reaper's
  /// listing), never on a command or a timeout.
  val issueUnknownLeavesOnlyOnObservation = g.unknownLeftBy == "" or g.unknownLeftBy == "observation"

  /// I20 (CP-05): a registration recorded absent has no runner of its name on GitHub, listed or
  /// not, so an absence never takes a runner off the reaper's list.
  val absentOnlyWhenNoRunner = ATTEMPTS.forall(i =>
    regs.get(i).phase == ABSENT implies not(RUNNER_IDS.exists(id => gh.get(id).present and gh.get(id).name == i)))

  // Every invariant of the model, so a new one cannot be left out of a stage.
  val allInvariants = and {
    i19OnlyJournaledIdsDeregistered,
    i19NameIssuedOnce,
    noRemintAfterUnknown,
    i20SettledOrOnReaperList,
    deregisterBeforeStop,
    noStopUnderAJob,
    deregisteredRunsNoJob,
    graceLosesNoJob,
    i21BusyCancelsRetirement,
    busyAskedOnceAWait,
    i22IssuedAndDeliveredOnce,
    issueUnknownLeavesOnlyOnObservation,
    absentOnlyWhenNoRunner,
  }

  // ---- scenarios ----------------------------------------------------------------------------

  /// Registration, mint and delivery of attempt `i`, its runner online and confirmed.
  action toConnected(i: int): bool =
    requestRegistration(i).then(mintAnswered(i)).then(deliver(i)).then(runnerConnects(i))
      .then(confirmOnline(i))

  // The happy path of dm §2.1: connected, one job, completed, deregistered (404: the service
  // removed the ephemeral runner), then the VM is stopped.
  run happyPathTest = {
    init.then(toConnected(1))
      .expect(regs.get(1).phase == CONNECTED and regs.get(1).runnerId == 1)
      .then(jobStarts(1)).expect(regs.get(1).phase == CONSUMED)
      .then(jobCompletes(1)).expect(regs.get(1).phase == COMPLETED and not(gh.get(1).present))
      .then(requestRetirement(1)).expect(stepOf(regs.get(1), atts.get(1)) == DEREGISTER)
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(regs.get(1).phase == DEREGISTERED)
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and allInvariants)
  }

  // I21: an idle registered runner is deregistered (204) before its VM is stopped.
  run idleRunnerDeregisteredBeforeStopTest = {
    init.then(toConnected(1)).then(requestRetirement(1))
      .expect(stepOf(regs.get(1), atts.get(1)) == DEREGISTER)
      .then(requestDeregistration(1)).expect(stepOf(regs.get(1), atts.get(1)) == WAIT)
      .then(deregisterCall(1, false))
      .expect(regs.get(1).phase == DEREGISTERED and not(gh.get(1).present))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(deregisterBeforeStop and allInvariants)
  }

  // I21, the removal race: a job starts while the deregistration is in flight; GitHub answers
  // busy, the retirement is withdrawn and never confirmed; after the job the runner is
  // deregistered (404) and the VM stopped.
  run busyAnswerWithdrawsRetirementTest = {
    init.then(toConnected(1)).then(requestRetirement(1)).then(requestDeregistration(1))
      .then(jobStarts(1)).expect(regs.get(1).phase == CONSUMED)
      .then(deregisterCall(1, false))
      .expect(regs.get(1).busyFor == 1 and stepOf(regs.get(1), atts.get(1)) == WITHDRAW)
      .then(withdrawRetirement(1)).expect(atts.get(1).retire == NOT_RETIRING)
      .then(jobCompletes(1)).expect(regs.get(1).phase == COMPLETED and regs.get(1).dereg == NO_DEREG)
      .then(requestRetirement(1)).expect(stepOf(regs.get(1), atts.get(1)) == DEREGISTER)
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(regs.get(1).phase == DEREGISTERED)
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(i21BusyCancelsRetirement and allInvariants)
  }

  // A counterexample of the first draft (simulation of raceStep): job evidence after a busy
  // answer let the same retirement deregister the finished runner and stop the VM. A busy answer
  // stays final for its retirement; only a new retirement deregisters.
  run busyRetirementStaysCancelledAfterTheJobTest = {
    init.then(toConnected(1)).then(requestRetirement(1)).then(requestDeregistration(1))
      .then(jobStarts(1)).then(deregisterCall(1, false)).then(jobCompletes(1))
      .expect(atts.get(1).retire == RETIRE_REQUESTED and stepOf(regs.get(1), atts.get(1)) == WITHDRAW)
      .then(withdrawRetirement(1)).expect(i21BusyCancelsRetirement and allInvariants)
  }

  // A lost removal reply leaves the request pending; the retry by id answers 404.
  run lostRemovalReplyIsRetriedTest = {
    init.then(toConnected(1)).then(requestRetirement(1)).then(requestDeregistration(1))
      .then(deregisterCall(1, true))
      .expect(regs.get(1).dereg == DEREG_REQUESTED and not(gh.get(1).present))
      .expect(stepOf(regs.get(1), atts.get(1)) == WAIT)
      .then(deregisterCall(1, false)).expect(regs.get(1).phase == DEREGISTERED)
      .then(confirmRetirement(1)).then(stopVm(1)).expect(allInvariants)
  }

  // P10: an issue of unknown outcome is never minted again; the reaper finds the runner by
  // name, journals its id and deregisters it; the attempt, which never got the config, stops.
  run issueUnknownFoundByNameTest = {
    init.then(requestRegistration(1)).then(mintLost(1, true))
      .expect(regs.get(1).phase == ISSUE_UNKNOWN and gh.get(1).present)
      .expect(not(canDeliver(regs.get(1), atts.get(1), g.deliveries.get(1))) and not(holdsRunner(regs.get(1))))
      .then(requestRetirement(1)).expect(stepOf(regs.get(1), atts.get(1)) == CONFIRM)
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(i20SettledOrOnReaperList and deregisterBeforeStop)
      .then(listingCatchesUp(1)).then(reaperByName(1))
      .expect(regs.get(1).phase == ISSUED and regs.get(1).leaked and regs.get(1).runnerId == 1)
      .expect(issueUnknownLeavesOnlyOnObservation)
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(regs.get(1).phase == DEREGISTERED and noRemintAfterUnknown and allInvariants)
  }

  // P10: the reaper finds nothing by name twice, the grace period between: the registration is
  // absent.
  run issueUnknownAbsentTest = {
    init.then(requestRegistration(1)).then(mintLost(1, false))
      .then(reaperByName(1))
      .expect(regs.get(1).phase == ISSUE_UNKNOWN and emptyListings.get(1) == FIRST_EMPTY)
      .then(graceElapses(1)).then(reaperByName(1))
      .expect(regs.get(1).phase == ABSENT and g.mints.get(1) == 1 and allInvariants)
  }

  // CP-05: the lost mint registered a runner that the first listing does not show yet; the
  // second listing, past the grace period, finds it, and it is deregistered by its id.
  run issueUnknownListedLateTest = {
    init.then(requestRegistration(1)).then(mintLost(1, true))
      .expect(gh.get(1).present and not(gh.get(1).listed))
      .then(reaperByName(1)).expect(regs.get(1).phase == ISSUE_UNKNOWN)
      .then(graceElapses(1)).then(reaperByName(1))
      .expect(regs.get(1).phase == ISSUED and regs.get(1).leaked and regs.get(1).runnerId == 1)
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(regs.get(1).phase == DEREGISTERED and not(gh.get(1).present) and allInvariants)
  }

  // A restart between the two listings forgets the first: the reaper starts over and still
  // records nothing on one empty listing.
  run issueUnknownRestartListsAgainTest = {
    init.then(requestRegistration(1)).then(mintLost(1, false)).then(reaperByName(1))
      .then(graceElapses(1)).then(reaperRestarts)
      .expect(emptyListings.get(1) == NO_LISTING)
      .then(reaperByName(1)).expect(regs.get(1).phase == ISSUE_UNKNOWN)
      .then(graceElapses(1)).then(reaperByName(1))
      .expect(regs.get(1).phase == ABSENT and allInvariants)
  }

  // Before the grace period passes, a second empty listing records nothing.
  run issueUnknownWaitsForTheGraceTest = {
    init.then(requestRegistration(1)).then(mintLost(1, true)).then(reaperByName(1))
      .expect(emptyListings.get(1) == FIRST_EMPTY)
      .then(reaperByName(1).fail())
  }

  // While GitHub is down the unknown issue stays on the reaper's list.
  run issueUnknownWaitsForGitHubTest = {
    init.then(requestRegistration(1)).then(ghToggles).then(mintLost(1, false))
      .expect(not(ghUp) and regs.get(1).phase == ISSUE_UNKNOWN)
      .then(ghToggles).then(reaperByName(1)).then(graceElapses(1)).then(reaperByName(1))
      .expect(regs.get(1).phase == ABSENT)
  }

  // P13: a launch of unknown outcome is presumed leaked, never launched again, deregistered
  // before the VM is stopped.
  run deliveryUnknownPresumedLeakedTest = {
    init.then(requestRegistration(1)).then(mintAnswered(1)).then(deliverUnknown(1, true))
      .expect(not(canDeliver(regs.get(1), atts.get(1), g.deliveries.get(1))))
      .then(presumeLeaked(1)).expect(regs.get(1).leaked and onReaperList(regs.get(1)))
      .then(runnerConnects(1))
      .then(requestRetirement(1)).expect(stepOf(regs.get(1), atts.get(1)) == DEREGISTER)
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(regs.get(1).phase == DEREGISTERED and allInvariants)
  }

  // ADR 0038: a delivered runner not seen online is presumed leaked and deregistered by its id.
  run notSeenOnlinePresumedLeakedTest = {
    init.then(requestRegistration(1)).then(mintAnswered(1)).then(deliver(1))
      .expect(not(gh.get(1).online))
      .then(presumeLeaked(1)).then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(regs.get(1).phase == DEREGISTERED and allInvariants)
  }

  // ADR 0029: the reaper deregisters only journaled ids; the foreign runner of our name shape
  // stays on GitHub's list.
  run reaperSparesTheForeignRunnerTest = {
    init.then(toConnected(1)).then(requestRegistration(2)).then(mintAnswered(2))
      .then(deliver(2)).then(presumeLeaked(2))
      .then(requestDeregistration(2)).then(deregisterCall(2, false))
      .expect(gh.get(FOREIGN).present and regs.get(2).phase == DEREGISTERED)
      .expect(i19OnlyJournaledIdsDeregistered and allInvariants)
  }

  // I19: one name, one mint: no second registration for an attempt.
  run nameIssuedOnceTest = {
    init.then(requestRegistration(1)).then(mintAnswered(1))
      .expect(regs.get(1).phase == ISSUED)
      .expect(g.mints.get(1) == 1 and i19NameIssuedOnce)
  }

  /// Mutant 21 (verification §9), a negative control kept out of every step relation: P11
  /// confirms a retirement without asking the registration, so the VM is stopped before its
  /// runner is deregistered.
  action confirmRetirementStopFirst(i: int): bool = {
    val at = atts.get(i)
    all {
      at.retire == RETIRE_REQUESTED,
      commit("command", regs, atts.set(i, { ...at, retire: RETIRE_CONFIRMED }), gh, vmRunner,
        { ...g, confirmedRetirements: g.confirmedRetirements.union(Set((i, at.retirements))) }),
    }
  }

  // Mutant 21 violates deregisterBeforeStop: the model's invariant kills it.
  run mutant21StopBeforeDeregisterViolatesTest = {
    init.then(toConnected(1)).then(requestRetirement(1))
      .then(confirmRetirementStopFirst(1)).then(stopVm(1))
      .expect(not(deregisterBeforeStop) and not(allInvariants))
  }

  // ADR 0076: a quarantined VM's idle registered runner is deregistered before the stop.
  run quarantineStopDeregistersFirstTest = {
    init.then(toConnected(1)).then(requestQuarantineStop(1))
      .expect(stepOf(regs.get(1), atts.get(1)) == DEREGISTER)
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and deregisterBeforeStop and allInvariants)
  }

  // ADR 0076: a job runs on the quarantined VM's runner: GitHub answers busy, the stop is
  // withdrawn, and the VM keeps running under its job.
  run quarantineStopBusyKeepsRunningTest = {
    init.then(toConnected(1)).then(jobStarts(1)).then(requestQuarantineStop(1))
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(stepOf(regs.get(1), atts.get(1)) == WITHDRAW)
      .then(withdrawRetirement(1))
      .expect(atts.get(1).vm and atts.get(1).retire == NOT_RETIRING and allInvariants)
  }

  // ADR 0076: while GitHub cannot be reached the removal is never answered and the quarantined
  // VM keeps running; once it answers, the stop follows the deregistration.
  run quarantineStopWaitsForGitHubTest = {
    init.then(toConnected(1)).then(ghToggles).then(requestQuarantineStop(1))
      .then(requestDeregistration(1))
      .expect(not(ghUp) and stepOf(regs.get(1), atts.get(1)) == WAIT and atts.get(1).vm)
      .then(ghToggles).then(deregisterCall(1, false))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and allInvariants)
  }

  // DEC-06F: a quarantine while a retirement's removal is in flight re-keys the request; the
  // removal answers 204 and the stop follows it.
  run quarantineDuringPendingRetirementTest = {
    init.then(toConnected(1)).then(requestRetirement(1)).then(requestDeregistration(1))
      .expect(regs.get(1).deregFor == 1)
      .then(requestQuarantineStop(1))
      .expect(atts.get(1).retirements == 2 and stepOf(regs.get(1), atts.get(1)) == WAIT)
      .then(deregisterCall(1, false)).expect(stepOf(regs.get(1), atts.get(1)) == CONFIRM)
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and deregisterBeforeStop and allInvariants)
  }

  // ...and when a job started under the old retirement's removal, its busy answer belongs to the
  // old key: the stop asks again, is answered busy itself, and only then is withdrawn.
  run quarantineDuringPendingRetirementBusyTest = {
    init.then(toConnected(1)).then(requestRetirement(1)).then(requestDeregistration(1))
      .then(jobStarts(1)).then(requestQuarantineStop(1))
      .then(deregisterCall(1, false))
      .expect(regs.get(1).busyFor == 1 and stepOf(regs.get(1), atts.get(1)) == DEREGISTER)
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(stepOf(regs.get(1), atts.get(1)) == WITHDRAW)
      .then(withdrawRetirement(1))
      .expect(atts.get(1).vm and atts.get(1).retire == NOT_RETIRING and allInvariants)
  }

  // GH-12, the first part: the job completed and the runner's exit was never seen (it lingers):
  // the probe finds the runner gone, and the retirement deregisters it by id before the stop.
  run lingeringRunnerProbedAndRetiredTest = {
    init.then(toConnected(1)).then(jobStarts(1))
      .expect(not(halfEnded(regs.get(1), atts.get(1))))
      .then(jobCompletes(1))
      .expect(halfEnded(regs.get(1), atts.get(1)) and vmRunner.get(1))
      .then(retireOnProbe(1)).expect(stepOf(regs.get(1), atts.get(1)) == DEREGISTER)
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and regs.get(1).phase == DEREGISTERED and allInvariants)
  }

  // GH-12: a delivered runner presumed leaked (not seen online in time) takes a job after all.
  // Its removal is refused busy while the job runs, then answered; the completion never came,
  // nor the exit. The deregistered registration ends the job: the probe finds no runner, and the
  // retirement is confirmed with nothing left to deregister.
  run removedRunnerProbedAndRetiredTest = {
    init.then(requestRegistration(1)).then(mintAnswered(1)).then(deliver(1)).then(presumeLeaked(1))
      .then(runnerConnects(1)).then(jobStarts(1))
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(regs.get(1).phase == CONSUMED and not(halfEnded(regs.get(1), atts.get(1))))
      .then(jobCompletionLost(1))
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(regs.get(1).phase == DEREGISTERED and halfEnded(regs.get(1), atts.get(1)))
      .then(retireOnProbe(1)).expect(stepOf(regs.get(1), atts.get(1)) == CONFIRM)
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and allInvariants)
  }

  /// A runner whose handle a restart orphaned, online and running a job it was given.
  action orphanedRunnerTakesAJob(i: int): bool =
    requestRegistration(i).then(mintAnswered(i)).then(deliverOrphaned(i)).then(runnerConnects(i))
      .then(jobStarts(i))

  // CP-17: the runner of a launch nobody answered took a job, which the attempt cannot bind. GitHub
  // answers busy to each removal and the VM is never stopped; once the job is over the removal is
  // answered, and only then does the retirement go on.
  run unansweredLaunchsJobIsNeverStoppedTest = {
    init.then(requestRegistration(1)).then(mintAnswered(1)).then(deliverUnknown(1, true))
      .then(runnerConnects(1)).then(jobStarts(1)).then(presumeLeaked(1))
      .expect(not(atts.get(1).bound) and regs.get(1).phase == CONSUMED)
      .then(3.reps(_ => requestDeregistration(1).then(deregisterCall(1, false))
        .expect(and { atts.get(1).vm, not(settled(regs.get(1))), allInvariants })))
      // a drain meanwhile is withdrawn on GitHub's word, not confirmed
      .then(requestRetirement(1)).then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(stepOf(regs.get(1), atts.get(1)) == WITHDRAW).then(withdrawRetirement(1))
      .then(jobCompletes(1)).then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(waitElapses(1)).then(requestRetirement(1)).then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(g.stoppedUnderJob) and allInvariants)
  }

  // GH-12's review: the runner of an orphaned handle takes a job, which the attempt never binds,
  // and completes it, and its exit is lost. The consumed registration is presumed leaked all the
  // same; the removal is refused while the job runs, then answered, and the attempt retired.
  run orphanedRunnersJobEndsAndIsRetiredTest = {
    init.then(orphanedRunnerTakesAJob(1))
      .expect(regs.get(1).phase == CONSUMED and not(atts.get(1).bound))
      .then(presumeLeaked(1)).then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(regs.get(1).dereg == NO_DEREG and gh.get(1).busy and atts.get(1).vm)
      .then(jobCompletes(1)).expect(regs.get(1).phase == COMPLETED and vmRunner.get(1))
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(regs.get(1).phase == DEREGISTERED)
      .then(requestRetirement(1)).expect(stepOf(regs.get(1), atts.get(1)) == CONFIRM)
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and allInvariants)
  }

  // ...and a drain meanwhile is served, not held back: busy withdraws it while the job runs, and
  // the next one removes the runner before the stop.
  run drainOfAnOrphanedRunnerWaitsForItsJobTest = {
    init.then(orphanedRunnerTakesAJob(1)).then(presumeLeaked(1)).then(requestRetirement(1))
      .then(confirmRetirement(1).fail())
  }

  run drainOfAnOrphanedRunnerFollowsItsJobTest = {
    init.then(orphanedRunnerTakesAJob(1)).then(presumeLeaked(1)).then(requestRetirement(1))
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(stepOf(regs.get(1), atts.get(1)) == WITHDRAW)
      .then(withdrawRetirement(1)).expect(atts.get(1).vm and vmRunner.get(1))
      .then(jobCompletes(1)).then(requestRetirement(1))
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and allInvariants)
  }

  /// A busy answer to the retirement of a runner whose job's start is not read yet: the stop's or
  /// the drain's situation of CP-12.
  action busyBeforeItsStartIsRead(i: int): bool =
    toConnected(i).then(jobStartsUnread(i)).then(requestRetirement(i))
      .then(requestDeregistration(i)).then(deregisterCall(i, false)).then(withdrawRetirement(i))

  // CP-12: asked once, the runner is not asked again before the wait is over...
  run busyRunnerIsNotAskedAgainAtOnceTest = {
    init.then(busyBeforeItsStartIsRead(1)).then(requestRetirement(1).fail())
  }

  // ...then once more; its VM is never stopped under the job, whose late start is bound.
  run busyRunnerIsAskedAgainAfterTheWaitTest = {
    init.then(busyBeforeItsStartIsRead(1)).then(waitElapses(1)).then(requestRetirement(1))
      .then(requestDeregistration(1)).then(deregisterCall(1, false)).then(withdrawRetirement(1))
      .expect(atts.get(1).waits and atts.get(1).vm and vmRunner.get(1))
      .then(jobStartRead(1))
      .expect(regs.get(1).phase == CONSUMED and atts.get(1).bound and allInvariants)
  }

  // CP-12: a job that ends during the wait does not wait it out.
  run jobEndDuringTheWaitRetiresAtOnceTest = {
    init.then(busyBeforeItsStartIsRead(1)).then(jobStartRead(1)).then(jobCompletes(1))
      .expect(atts.get(1).waits and jobOver(regs.get(1), atts.get(1)))
      .then(requestRetirement(1)).then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and allInvariants)
  }

  /// CP-12's negative control, kept out of every step relation: the rule before, a drain's
  /// retirement asked again by the next pass, whatever GitHub just answered.
  action requestRetirementAtOnce(i: int): bool = {
    val at = atts.get(i)
    all {
      at.retire == NOT_RETIRING,
      at.vm,
      commit("command", regs,
        atts.set(i, { ...at, retire: RETIRE_REQUESTED, retirements: at.retirements + 1 }),
        gh, vmRunner, askedAfterBusy(g, regs.get(i), at)),
    }
  }

  // ...which `busyAskedOnceAWait` flags.
  run askingABusyRunnerAtOnceViolatesTest = {
    init.then(busyBeforeItsStartIsRead(1)).then(requestRetirementAtOnce(1))
      .expect(not(busyAskedOnceAWait) and i21BusyCancelsRetirement and noStopUnderAJob)
  }

  /// GH-12's negative control, kept out of every step relation: a removal recorded although
  /// GitHub answered busy.
  action deregisteredDespiteBusy(i: int): bool = all {
    gh.get(i).busy,
    commit("observation", regs.set(i, { ...regs.get(i), phase: DEREGISTERED }), atts, gh,
      vmRunner, g),
  }

  // ...which is no evidence of a job's end.
  run deregisteredDespiteBusyViolatesTest = {
    init.then(toConnected(1)).then(jobStarts(1)).then(deregisteredDespiteBusy(1))
      .expect(halfEnded(regs.get(1), atts.get(1)) and not(deregisteredRunsNoJob))
  }

  // GH-12: a completed job whose runner exits is never probed.
  run exitedAndCompletedIsNotProbedTest = {
    init.then(toConnected(1)).then(jobStarts(1)).then(jobCompletes(1)).then(runnerExits(1, true))
      .expect(not(halfEnded(regs.get(1), atts.get(1))))
      .then(retireOnProbe(1).fail())
  }

  // GH-12: the runner exited under its job and the completion never came. While GitHub shows
  // the runner busy the probe concludes nothing; once it is gone the attempt is retired.
  run exitWithoutCompletionProbedAndRetiredTest = {
    init.then(toConnected(1)).then(jobStarts(1)).then(runnerExits(1, true))
      .expect(halfEnded(regs.get(1), atts.get(1)) and probedBusy(gh.get(1)))
      .then(jobCompletionLost(1))
      .expect(regs.get(1).phase == CONSUMED and not(probedBusy(gh.get(1))))
      .then(retireOnProbe(1)).then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(regs.get(1).phase == DEREGISTERED and allInvariants)
  }

  run probedBusyConcludesNothingTest = {
    init.then(toConnected(1)).then(jobStarts(1)).then(runnerExits(1, true))
      .then(retireOnProbe(1).fail())
  }

  // GH-12: a probe GitHub cannot answer concludes nothing.
  run unansweredProbeConcludesNothingTest = {
    init.then(toConnected(1)).then(jobStarts(1)).then(jobCompletes(1)).then(ghToggles)
      .expect(halfEnded(regs.get(1), atts.get(1)) and not(ghUp))
      .then(retireOnProbe(1).fail())
  }

  // GH-12, the second part: the runner exited and took no job (it crashed). It waits G as any
  // half-ended job; GitHub still lists it, offline; it is removed by its journaled id before the
  // stop.
  run exitWithoutJobDeregisteredFirstTest = {
    init.then(toConnected(1)).then(runnerExits(1, true))
      .expect(gh.get(1).present and not(gh.get(1).online))
      .expect(unboundExit(regs.get(1), atts.get(1)) and halfEnded(regs.get(1), atts.get(1)))
      .then(retireOnProbe(1)).expect(stepOf(regs.get(1), atts.get(1)) == DEREGISTER)
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .expect(regs.get(1).phase == DEREGISTERED and not(gh.get(1).present))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and allInvariants)
  }

  /// A job shorter than the long poll: started and completed on the runner, which exits, before
  /// either message is read.
  action shortJobEndsUnread(i: int): bool =
    toConnected(i).then(jobStartsUnread(i)).then(jobCompletesUnread(i)).then(runnerExits(i, true))

  // GH-12: both messages arrive within G: nothing is retired before them, and the result is
  // recorded; the attempt then retires as any completed job's, its removal answered "gone".
  run lateFactsWithinTheGraceCompleteTest = {
    init.then(shortJobEndsUnread(1))
      .expect(unboundExit(regs.get(1), atts.get(1)) and not(factsRead(gh.get(1))))
      .then(jobStartRead(1)).expect(regs.get(1).phase == CONSUMED and not(atts.get(1).bound))
      .then(jobEndRead(1))
      .expect(regs.get(1).phase == COMPLETED and not(halfEnded(regs.get(1), atts.get(1))))
      .then(requestRetirement(1)).expect(stepOf(regs.get(1), atts.get(1)) == DEREGISTER)
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and allInvariants)
  }

  run graceWaitsForEachLateFactTest = {
    init.then(shortJobEndsUnread(1)).then(retireOnProbe(1).fail())
  }

  // GH-12: the start alone arrives, the completion being lost: probed after G and retired.
  run lateStartAloneProbedAndRetiredTest = {
    init.then(toConnected(1)).then(jobStartsUnread(1)).then(jobCompletionLost(1))
      .then(runnerExits(1, true)).then(jobStartRead(1))
      .expect(regs.get(1).phase == CONSUMED and halfEnded(regs.get(1), atts.get(1)))
      .then(retireOnProbe(1)).then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(confirmRetirement(1)).then(stopVm(1))
      .expect(not(atts.get(1).vm) and allInvariants)
  }

  // GH-12: a drain's retirement of an exited runner does not wait for G. The unread messages of
  // its job, if it had one, are then refused: the drain's cost, not the grace's.
  run drainOfAnExitedRunnerWaitsForNoGraceTest = {
    init.then(shortJobEndsUnread(1)).then(requestRetirement(1))
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(confirmRetirement(1)).then(stopVm(1)).then(jobStartRead(1)).then(jobEndRead(1))
      .expect(regs.get(1).phase == DEREGISTERED and not(atts.get(1).vm) and allInvariants)
  }

  /// GH-12's negative control, kept out of every step relation: the rule before 2026-12-22, an
  /// exit with no job seen retired at once, before G.
  action retireUnboundBeforeGrace(i: int): bool = {
    val at = atts.get(i)
    all {
      halfEnded(regs.get(i), at),
      unboundExit(regs.get(i), at),
      commit("command", regs,
        atts.set(i, { ...at, retire: RETIRE_REQUESTED, retirements: at.retirements + 1 }),
        gh, vmRunner, { ...g, graceRetired: g.graceRetired.union(Set(i)) }),
    }
  }

  // ...which loses the short job's result, though P11 was asked and nothing else is violated.
  run retireUnboundBeforeGraceViolatesTest = {
    init.then(shortJobEndsUnread(1)).then(retireUnboundBeforeGrace(1))
      .then(requestDeregistration(1)).then(deregisterCall(1, false))
      .then(jobStartRead(1)).then(jobEndRead(1))
      .expect(regs.get(1).phase == DEREGISTERED and not(graceLosesNoJob))
      .expect(deregisterBeforeStop and noStopUnderAJob and deregisteredRunsNoJob)
  }

  // GH-12, negative control: the VM of a runner that exited without a job stopped before its
  // removal (mutant 21's action, which skips P11): the runner stays listed.
  run exitWithoutJobStopFirstViolatesTest = {
    init.then(toConnected(1)).then(runnerExits(1, true)).then(requestRetirement(1))
      .then(confirmRetirementStopFirst(1)).then(stopVm(1))
      .expect(gh.get(1).present and not(deregisterBeforeStop) and not(i20SettledOrOnReaperList))
  }

  /// GH-12's negative control, kept out of every step relation: a busy attempt retired with no
  /// evidence that its job is over, and P11 not asked.
  action retireBusyBeforeJobOver(i: int): bool = {
    val at = atts.get(i)
    all {
      at.retire == NOT_RETIRING,
      regs.get(i).phase == CONSUMED,
      commit("command", regs,
        atts.set(i, { ...at, retire: RETIRE_CONFIRMED, retirements: at.retirements + 1 }),
        gh, vmRunner, g),
    }
  }

  // ...which kills the job.
  run retireBusyBeforeJobOverViolatesTest = {
    init.then(toConnected(1)).then(jobStarts(1)).then(retireBusyBeforeJobOver(1)).then(stopVm(1))
      .expect(not(noStopUnderAJob) and not(deregisterBeforeStop))
  }

  /// KER-04F's quarantine stop before ADR 0076, a negative control kept out of every step
  /// relation: the stop of a quarantined VM went ahead without asking the registration.
  action quarantineStopAtOnce(i: int): bool = {
    val at = atts.get(i)
    all {
      at.retire == NOT_RETIRING,
      at.vm,
      commit("command", regs,
        atts.set(i, { ...at, retire: RETIRE_CONFIRMED, retirements: at.retirements + 1 }),
        gh, vmRunner, g),
    }
  }

  // ...which `deregisterBeforeStop` flags with an idle runner registered in the VM.
  run quarantineStopAtOnceViolatesTest = {
    init.then(toConnected(1)).then(quarantineStopAtOnce(1)).then(stopVm(1))
      .expect(not(deregisterBeforeStop) and not(allInvariants))
  }

  /// KER-09's reaper, a negative control kept out of every step relation: one empty listing by
  /// name records the registration absent, trusting a listing that may lag behind the lost mint.
  action reaperAbsentOnOneListing(i: int): bool = {
    val r = regs.get(i)
    all {
      ghUp,
      r.phase == ISSUE_UNKNOWN,
      not(listedByName(gh, i)),
      commitListing(regs.set(i, { ...r, phase: ABSENT }), emptyListings),
    }
  }

  // ...which `absentOnlyWhenNoRunner` flags: the lost mint's runner lives, unlisted, and no
  // reaper list holds it any more.
  run absentOnOneListingViolatesTest = {
    init.then(requestRegistration(1)).then(mintLost(1, true)).then(reaperAbsentOnOneListing(1))
      .expect(regs.get(1).phase == ABSENT and gh.get(1).present)
      .expect(not(absentOnlyWhenNoRunner) and not(allInvariants))
  }
}
