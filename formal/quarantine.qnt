// -*- mode: Bluespec; -*-
/**
 * P16 and P19 over the attempts of one host (CP-06, `doc/domain-model.md` §7; ADR 0025): a
 * quarantined VM is kept until an operator decides, and an effect of unknown outcome until an
 * observation answers it. The policies open cases, escalate, ask for listings and report; they
 * never touch a VM nor say how an effect ended.
 *
 * The attempt's own rules are `formal/lifecycle.qnt`'s, reduced here to what the policies meet:
 * a VM that is there or not, a quarantine, one effect whose outcome may be unknown, and the
 * operator's delete. A listing is taken and recorded in one step: the link is FIFO and the data
 * plane reports no listing an effect ran beside, so none is recorded after a newer fact. Each
 * listing carries the instant it was asked for (`NEVER` when nobody asked): the data plane
 * starts it after the ask, which is all the control plane knows of its age.
 *
 * A home given up (`abandons`, OPS-01C: `install --replace --leave-vms`) ends an attempt without
 * an observation: its VM, there or not, is no longer mayfly's, no listing shows it again and it
 * is never deleted. That is the one exception to I10 and to "gone only when absent". An open
 * case of such an attempt is resolved once as given up (`givesUp`), which carries the operator's
 * command: the one resolution no operator makes on the case, and never "released".
 *
 * `mayfly-conformance`'s `quarantine` driver replays it against the real consumer, passes,
 * inbox and operator commands. Not modelled: the lease (`formal/scheduling.qnt`), a second
 * quarantine of one attempt, and a quarantine that arrives while an effect is unknown.
 */
module quarantine {
  pure val ATTEMPTS = Set(1, 2)
  /// The escalation thresholds, in ticks since the case opened (production: 4 h and 24 h).
  pure val T_Q1 = 1
  pure val T_Q2 = 3
  pure val MAX_NOW = 4
  pure val NEVER = -1

  // the attempt's phases
  pure val RESERVED = "reserved"
  pure val LIVE = "live"
  pure val HELD = "held"
  /// An operator resolved the quarantine: the VM is being deleted with its proof.
  pure val RETIRING = "retiring"
  pure val GONE = "gone"

  // the case's
  pure val NO_CASE = "none"
  pure val OPEN = "open"
  pure val DELETE = "delete"
  pure val RELEASED = "released"
  pure val KEEP = "keep"
  /// The attempt's home was given up: resolved with it, whatever became of the VM.
  pure val GIVEN_UP = "given_up"

  type Attempt = {
    phase: str,
    // the VM exists, whatever the journal says
    vm: bool,
    // when the pending effect's outcome became unknown, or NEVER
    unknownSince: int,
    // an effect of this phase was already of unknown outcome: one each is enough
    tried: bool,
    // its home was given up (`abandons`)
    abandoned: bool,
  }
  type Case = { phase: str, openedAt: int, level: int }
  /// The last listing recorded in this run that was asked for.
  type Listing = { got: bool, askedAt: int, complete: bool, vms: Set[int] }

  type Ghost = {
    // cases the policy opened, per attempt
    opens: int -> int,
    // who resolved each case
    by: int -> str,
    // an effect is of unknown outcome and nothing observed has answered it
    unanswered: int -> bool,
    // the policy's asks for each unknown effect in this run
    asks: int -> int,
  }

  var now: int
  var attempts: int -> Attempt
  var cases: int -> Case
  /// The quarantines whose `OpenCase` has a receipt.
  var receipts: Set[int]
  /// Memory of one run: the last listing asked for, when the ask not answered yet was sent, and how many
  /// asks were made for each unknown effect.
  var listing: Listing
  var askedAt: int
  var asked: int -> int
  var g: Ghost

  pure val NO_LISTING = { got: false, askedAt: NEVER, complete: false, vms: Set() }

  // ---- the policies -------------------------------------------------------------------------

  /// The rules the policies may decide by: `RULE` is the real one, the others are negative
  /// controls.
  pure val RULE = "rule"

  /// The level a case open for `age` is due.
  pure def levelDue(age: int): int = if (age >= T_Q2) 2 else if (age >= T_Q1) 1 else 0

  /// How many asks are due for an effect unknown for `age`: at 1 (T_u1), then after gaps that
  /// double: 2, 4.
  pure def asksDue(age: int): int =
    if (age >= 4) 3 else if (age >= 2) 2 else if (age >= 1) 1 else 0

  /// Whether `l` proves the VM of `a` absent since its case opened: complete, asked for after
  /// the opening, and not listing it. The same tick proves nothing.
  pure def proves(rule: str, l: Listing, c: Case, a: int): bool = and {
    l.got,
    l.complete or rule == "incomplete",
    l.askedAt > c.openedAt or rule == "stale",
    not(l.vms.contains(a)) or rule == "listed",
  }

  // ---- the world ----------------------------------------------------------------------------

  action init = all {
    now' = 0,
    attempts' = ATTEMPTS.mapBy(_ =>
      { phase: RESERVED, vm: false, unknownSince: NEVER, tried: false, abandoned: false }),
    cases' = ATTEMPTS.mapBy(_ => { phase: NO_CASE, openedAt: NEVER, level: 0 }),
    receipts' = Set(),
    listing' = NO_LISTING,
    askedAt' = NEVER,
    asked' = ATTEMPTS.mapBy(_ => 0),
    g' = {
      opens: ATTEMPTS.mapBy(_ => 0), by: ATTEMPTS.mapBy(_ => ""),
      unanswered: ATTEMPTS.mapBy(_ => false), asks: ATTEMPTS.mapBy(_ => 0),
    },
  }

  action run_same = all { listing' = listing, askedAt' = askedAt, asked' = asked }
  action case_same = all { cases' = cases, receipts' = receipts }

  action tick = all {
    now < MAX_NOW,
    now' = now + 1,
    attempts' = attempts, case_same, run_same, g' = g,
  }

  /// Attempt `a` becomes `x`, and nothing else changes but the ghost.
  action becomes(a: int, x: Attempt, ghost: Ghost): bool = all {
    attempts' = attempts.set(a, x),
    now' = now, case_same, run_same, g' = ghost,
  }

  /// The VM is cloned and boots.
  action appears(a: int): bool = {
    val x = attempts.get(a)
    all { x.phase == RESERVED, becomes(a, { ...x, phase: LIVE, vm: true }, g) }
  }

  /// The outcome of an effect becomes unknown: the guest's verification while the attempt is
  /// live, the quarantine's own stop while it is held.
  action effectUnknown(a: int): bool = {
    val x = attempts.get(a)
    all {
      Set(LIVE, HELD).contains(x.phase), x.unknownSince == NEVER, not(x.tried),
      attempts' = attempts.set(a, { ...x, unknownSince: now, tried: true }),
      // another effect, another count of asks
      asked' = asked.set(a, 0), listing' = listing, askedAt' = askedAt,
      g' = { ...g, unanswered: g.unanswered.set(a, true), asks: g.asks.set(a, 0) },
      now' = now, case_same,
    }
  }

  /// The guest's answer arrives late: an observation. No listing gives it.
  action answers(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == LIVE, x.vm, x.unknownSince != NEVER,
      becomes(a, { ...x, unknownSince: NEVER }, { ...g, unanswered: g.unanswered.set(a, false) }),
    }
  }

  action quarantined(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == LIVE, x.unknownSince == NEVER,
      becomes(a, { ...x, phase: HELD, tried: false }, g),
    }
  }

  /// Something other than mayfly removes the VM; nothing is recorded.
  action vmVanishes(a: int): bool = {
    val x = attempts.get(a)
    all { x.vm, becomes(a, { ...x, vm: false }, g) }
  }

  /// The data plane deletes the VM of a resolved quarantine, with its proof, and says so.
  action deletes(a: int): bool = {
    val x = attempts.get(a)
    all { x.phase == RETIRING, x.vm, becomes(a, { ...x, phase: GONE, vm: false }, g) }
  }

  /// The data plane lists the provider: the answer to the ask that waits, or nobody's. A
  /// complete listing tells of every VM; an incomplete one names none and concludes nothing. The
  /// control `believes` reads an incomplete one as if it were complete.
  action listsBy(complete: bool, rule: str): bool = {
    // a home given up is listed no more
    val present = ATTEMPTS.filter(a => attempts.get(a).vm and not(attempts.get(a).abandoned))
    val absent = ATTEMPTS.filter(a =>
      attempts.get(a).phase != RESERVED
        and if (complete) not(present.contains(a)) else rule == "believes")
    // a listing answers the quarantine's stop, never the guest's verification
    val told = ATTEMPTS.filter(a => absent.contains(a) or (complete and attempts.get(a).phase == HELD))
    all {
      attempts' = ATTEMPTS.mapBy(a => {
        val x = attempts.get(a)
        { ...x,
          phase: if (absent.contains(a)) GONE else x.phase,
          unknownSince: if (told.contains(a)) NEVER else x.unknownSince }
      }),
      // one nobody asked for proves nothing about its age, so it replaces none that does
      listing' = if (askedAt == NEVER) listing else
        { got: true, askedAt: askedAt, complete: complete, vms: if (complete) present else Set() },
      askedAt' = NEVER, asked' = asked,
      now' = now, case_same,
      g' = { ...g, unanswered: ATTEMPTS.mapBy(a => g.unanswered.get(a) and not(told.contains(a))) },
    }
  }

  action lists(complete: bool): bool = listsBy(complete, RULE)

  /// The run ends and another starts: what a run remembers is gone.
  action restarts = all {
    listing' = NO_LISTING, askedAt' = NEVER, asked' = ATTEMPTS.mapBy(_ => 0),
    now' = now, attempts' = attempts, case_same,
    g' = { ...g, asks: ATTEMPTS.mapBy(_ => 0) },
  }

  // ---- a home given up (OPS-01C) ------------------------------------------------------------

  /// Recovery records an attempt whose VM no remaining home lists as abandoned: it is gone for
  /// mayfly, an unknown effect with it (I10's exception), and its VM, if any, stays where it is.
  /// A case stays as the operator left it.
  action abandons(a: int): bool = {
    val x = attempts.get(a)
    all {
      Set(LIVE, HELD, RETIRING).contains(x.phase),
      becomes(a, { ...x, phase: GONE, unknownSince: NEVER, abandoned: true },
        { ...g, unanswered: g.unanswered.set(a, false) }),
    }
  }

  // ---- P16 ----------------------------------------------------------------------------------

  /// The quarantine of `a` is delivered, at least once: its case opens once per quarantine, and
  /// not at all when an observation already ended it.
  action deliverBy(a: int, rule: str): bool = {
    val x = attempts.get(a)
    val opens = and {
      x.phase == HELD,
      not(receipts.contains(a)) or rule == "noReceipt",
      cases.get(a).phase != OPEN,
    }
    all {
      Set(HELD, RETIRING, GONE).contains(x.phase),
      cases' = if (opens) cases.set(a, { phase: OPEN, openedAt: now, level: 0 }) else cases,
      receipts' = if (x.phase == HELD) receipts.union(Set(a)) else receipts,
      g' = if (opens) { ...g, opens: g.opens.setBy(a, n => n + 1), by: g.by.set(a, "") } else g,
      now' = now, attempts' = attempts, run_same,
    }
  }
  action deliver(a: int): bool = deliverBy(a, RULE)

  /// A pass over the open cases: each rises to the level its age is due while its VM is held.
  /// The control `acts` deletes at the last level, `early` counts a tick too many.
  action escalateBy(rule: str): bool = {
    def level(a: int): int = levelDue(now - cases.get(a).openedAt + (if (rule == "early") 1 else 0))
    val due = ATTEMPTS.filter(a => and {
      cases.get(a).phase == OPEN,
      attempts.get(a).phase == HELD,
      level(a) > cases.get(a).level,
    })
    val acts = due.filter(a => rule == "acts" and now - cases.get(a).openedAt >= T_Q2)
    all {
      due != Set(),
      cases' = ATTEMPTS.mapBy(a => if (due.contains(a))
        { ...cases.get(a), level: level(a) } else cases.get(a)),
      attempts' = ATTEMPTS.mapBy(a => if (acts.contains(a))
        { ...attempts.get(a), phase: RETIRING } else attempts.get(a)),
      now' = now, receipts' = receipts, run_same, g' = g,
    }
  }
  action escalates = escalateBy(RULE)

  // ---- P19 ----------------------------------------------------------------------------------

  /// A pass over the unknown effects: one listing is asked for when any of them is due another
  /// ask. The control `gives_up` calls the outcome at the last ask, `forgets` keeps no count.
  action watchBy(rule: str): bool = {
    val due = ATTEMPTS.filter(a => and {
      attempts.get(a).unknownSince != NEVER,
      asksDue(now - attempts.get(a).unknownSince) > (if (rule == "forgets") 0 else asked.get(a)),
    })
    all {
      due != Set(),
      askedAt' = now,
      asked' = ATTEMPTS.mapBy(a =>
        if (due.contains(a)) asksDue(now - attempts.get(a).unknownSince) else asked.get(a)),
      attempts' = ATTEMPTS.mapBy(a => if (rule == "gives_up" and due.contains(a))
        { ...attempts.get(a), unknownSince: NEVER } else attempts.get(a)),
      g' = { ...g, asks: ATTEMPTS.mapBy(a =>
        if (due.contains(a)) g.asks.get(a) + 1 else g.asks.get(a)) },
      now' = now, case_same, listing' = listing,
    }
  }
  action watches = watchBy(RULE)

  // ---- the operator -------------------------------------------------------------------------

  action resolves(a: int, disposition: str, actor: str): bool = all {
    cases.get(a).phase == OPEN,
    cases' = cases.setBy(a, c => { ...c, phase: disposition }),
    g' = { ...g, by: g.by.set(a, actor) },
    now' = now, receipts' = receipts, run_same,
  }

  /// The policy resolves the open case of an attempt whose home was given up.
  action givesUp(a: int): bool = all {
    attempts.get(a).abandoned,
    resolves(a, GIVEN_UP, "quarantine_policy"),
    attempts' = attempts,
  }

  /// `resolve --release`: on a listing that proves the absence. A given-up attempt's VM is in no
  /// listing and may be there all the same, so no listing releases its case; the control
  /// `givenUpReleased` does.
  action releaseBy(a: int, rule: str): bool = all {
    proves(rule, listing, cases.get(a), a),
    not(attempts.get(a).abandoned) or rule == "givenUpReleased",
    resolves(a, RELEASED, "operator"),
    attempts' = attempts,
  }
  action releases(a: int): bool = releaseBy(a, RULE)

  /// `resolve --release` without such a listing: refused, and one is asked for.
  action releaseAsks(a: int): bool = all {
    cases.get(a).phase == OPEN,
    not(proves(RULE, listing, cases.get(a), a)),
    askedAt' = now,
    now' = now, attempts' = attempts, case_same, listing' = listing, asked' = asked, g' = g,
  }

  /// `resolve --keep`; refused of a given-up attempt, as every resolution is.
  action keeps(a: int): bool = all {
    not(attempts.get(a).abandoned),
    resolves(a, KEEP, "operator"),
    attempts' = attempts,
  }

  /// `resolve --delete`: the case, then the attempt; refused while an effect is unknown.
  action deleteAsked(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == HELD, x.unknownSince == NEVER,
      resolves(a, DELETE, "operator"),
      attempts' = attempts.set(a, { ...x, phase: RETIRING }),
    }
  }

  /// The same, cut off by a crash after the case.
  action deleteCutOff(a: int): bool = all {
    attempts.get(a).phase == HELD, attempts.get(a).unknownSince == NEVER,
    resolves(a, DELETE, "operator"),
    attempts' = attempts,
  }

  /// `resolve --delete` again after that: the attempt follows its resolved case.
  action deleteFinished(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == HELD, x.unknownSince == NEVER, cases.get(a).phase == DELETE,
      becomes(a, { ...x, phase: RETIRING }, g),
    }
  }

  /// An operator takes up again a VM once kept: the case opens anew.
  action reopens(a: int): bool = all {
    attempts.get(a).phase == HELD, cases.get(a).phase == KEEP,
    cases' = cases.set(a, { phase: OPEN, openedAt: now, level: 0 }),
    g' = { ...g, by: g.by.set(a, "") },
    now' = now, attempts' = attempts, receipts' = receipts, run_same,
  }

  action step = {
    nondet a = ATTEMPTS.oneOf()
    nondet complete = Set(true, false).oneOf()
    any {
      tick,
      appears(a),
      effectUnknown(a),
      answers(a),
      quarantined(a),
      vmVanishes(a),
      deletes(a),
      abandons(a),
      givesUp(a),
      lists(complete),
      restarts,
      deliver(a),
      escalates,
      watches,
      releases(a),
      releaseAsks(a),
      keeps(a),
      deleteAsked(a),
      deleteCutOff(a),
      deleteFinished(a),
      reopens(a),
    }
  }

  // ---- invariants ---------------------------------------------------------------------------

  /// quarantinedVmIsKept (I28, ADR 0025): a VM leaves quarantine for deletion only by an
  /// operator's resolution, whatever the time, the level or the restarts.
  val quarantinedVmIsKept = ATTEMPTS.forall(a =>
    attempts.get(a).phase == RETIRING implies
      cases.get(a).phase == DELETE and g.by.get(a) == "operator")

  /// resolvedOnlyByTheOperator (I28): no timer, cap or policy resolves a case.
  val resolvedOnlyByTheOperator = ATTEMPTS.forall(a =>
    Set(DELETE, RELEASED, KEEP).contains(cases.get(a).phase) implies g.by.get(a) == "operator")

  /// unknownLeavesOnObservation (I10): an unknown outcome stays unknown until something observed
  /// answers it; nobody asserts one.
  val unknownLeavesOnObservation = ATTEMPTS.forall(a =>
    g.unanswered.get(a) iff attempts.get(a).unknownSince != NEVER)

  /// releasedOnlyWhenAbsent (I25): a case is released only when its VM is gone.
  val releasedOnlyWhenAbsent = ATTEMPTS.forall(a =>
    cases.get(a).phase == RELEASED implies not(attempts.get(a).vm))

  /// givenUpOnlyWithItsFolder: a case is resolved as given up only when its attempt's home was.
  val givenUpOnlyWithItsFolder = ATTEMPTS.forall(a =>
    cases.get(a).phase == GIVEN_UP implies attempts.get(a).abandoned)

  /// goneOnlyWhenAbsent (I25): an attempt ends only when its VM is gone, or its home was given
  /// up.
  val goneOnlyWhenAbsent = ATTEMPTS.forall(a =>
    attempts.get(a).phase == GONE implies
      (not(attempts.get(a).vm) or attempts.get(a).abandoned))

  /// abandonedStaysGone: an attempt given up is never taken up again, so no delete of its VM is
  /// ever asked (a VM given up is never deleted).
  val abandonedStaysGone = ATTEMPTS.forall(a =>
    attempts.get(a).abandoned implies attempts.get(a).phase == GONE)

  /// oneCasePerQuarantine: a redelivered quarantine opens nothing again, resolved or not.
  val oneCasePerQuarantine = ATTEMPTS.forall(a => g.opens.get(a) <= 1)

  /// escalatesOnTime: a level is reached no sooner than its threshold.
  val escalatesOnTime = ATTEMPTS.forall(a =>
    cases.get(a).level > 0 implies cases.get(a).level <= levelDue(now - cases.get(a).openedAt))

  /// asksBounded: within a run, the asks for one unknown effect never exceed those its age is
  /// due, so they thin out as it ages.
  val asksBounded = ATTEMPTS.forall(a => attempts.get(a).unknownSince != NEVER implies
    g.asks.get(a) <= asksDue(now - attempts.get(a).unknownSince))

  val allInvariants = and {
    quarantinedVmIsKept,
    resolvedOnlyByTheOperator,
    unknownLeavesOnObservation,
    releasedOnlyWhenAbsent,
    givenUpOnlyWithItsFolder,
    goneOnlyWhenAbsent,
    abandonedStaysGone,
    oneCasePerQuarantine,
    escalatesOnTime,
    asksBounded,
  }

  // ---- scenarios ----------------------------------------------------------------------------

  /// Attempt `a` is quarantined and its case opened.
  action held(a: int): bool = appears(a).then(quarantined(a)).then(deliver(a))
  action ticks2 = tick.then(tick)

  // F46: whatever the time and the escalations, the VM stays, across a restart too
  run aQuarantinedVmIsKeptTest = {
    init.then(held(1)).then(tick).then(escalates).expect(cases.get(1).level == 1)
      .then(lists(true)).then(ticks2).then(restarts).then(escalates).then(lists(true))
      .expect(and {
        cases.get(1).level == 2, attempts.get(1).phase == HELD, attempts.get(1).vm, allInvariants,
      })
  }

  // F47: the provider cannot answer: asked again and again, the outcome stays unknown
  run anUnansweredEffectStaysUnknownTest = {
    init.then(appears(1)).then(effectUnknown(1)).then(tick).then(watches).then(lists(true))
      .then(tick).then(watches).then(lists(false)).then(ticks2).then(watches).then(lists(true))
      .expect(attempts.get(1).unknownSince == 0 and allInvariants)
      .then(answers(1)).expect(attempts.get(1).unknownSince == NEVER and allInvariants)
  }

  run aListingAnswersTheQuarantinesStopTest = {
    init.then(held(1)).then(effectUnknown(1)).then(tick).then(watches).then(lists(false))
      .expect(attempts.get(1).unknownSince == 0)
      .then(lists(true)).expect(attempts.get(1).unknownSince == NEVER and allInvariants)
  }

  run aRestartAsksOnceMoreTest = {
    init.then(appears(1)).then(effectUnknown(1)).then(tick).then(watches).then(restarts)
      .then(watches).expect(asked.get(1) == 1 and allInvariants)
  }

  run aReleaseNeedsAListingAskedForAfterTheCaseTest = {
    init.then(held(1)).then(vmVanishes(1)).then(releaseAsks(1)).then(lists(true))
      // the same tick proves nothing
      .expect(not(proves(RULE, listing, cases.get(1), 1)))
      .then(tick).then(releaseAsks(1)).then(lists(false))
      .expect(not(proves(RULE, listing, cases.get(1), 1)))
      .then(releaseAsks(1)).then(lists(true)).then(releases(1))
      .expect(cases.get(1).phase == RELEASED and attempts.get(1).phase == GONE and allInvariants)
  }

  run anOperatorsDeleteTest = {
    init.then(held(1)).then(deleteAsked(1)).then(deletes(1))
      .expect(attempts.get(1).phase == GONE and allInvariants)
  }

  run aDeleteCutOffIsFinishedTest = {
    init.then(held(1)).then(deleteCutOff(1)).expect(attempts.get(1).phase == HELD)
      .then(deleteFinished(1)).then(deletes(1))
      .expect(attempts.get(1).phase == GONE and allInvariants)
  }

  run aRedeliveryOpensNothingAgainTest = {
    init.then(held(1)).then(deliver(1)).then(keeps(1)).then(deliver(1))
      .expect(cases.get(1).phase == KEEP and allInvariants)
      .then(tick).then(reopens(1)).then(deliver(1)).then(tick).then(escalates)
      .expect(cases.get(1).openedAt == 1 and cases.get(1).level == 1 and allInvariants)
  }

  run aQuarantineEndedByAListingOpensNoCaseTest = {
    init.then(appears(1)).then(quarantined(1)).then(vmVanishes(1)).then(lists(true))
      .then(deliver(1)).expect(cases.get(1).phase == NO_CASE and allInvariants)
  }

  // a home given up ends the attempt, its VM left and never deleted, whatever its case says
  run anAbandonedAttemptKeepsItsVmTest = {
    init.then(held(1)).then(effectUnknown(1)).then(abandons(1))
      .expect(and {
        attempts.get(1).phase == GONE, attempts.get(1).vm, attempts.get(1).unknownSince == NEVER,
        allInvariants,
      })
      .then(givesUp(1))
      .expect(cases.get(1).phase == GIVEN_UP and attempts.get(1).vm and allInvariants)
      // and its redelivered quarantine opens nothing again
      .then(deliver(1)).expect(cases.get(1).phase == GIVEN_UP and allInvariants)
  }

  // a quarantine delivered after the home was given up opens no case
  run aQuarantineOfAGivenUpAttemptOpensNoCaseTest = {
    init.then(appears(1)).then(quarantined(1)).then(abandons(1)).then(deliver(1))
      .expect(cases.get(1).phase == NO_CASE and allInvariants)
  }

  run releasingAGivenUpVmIsCaughtTest = {
    init.then(held(1)).then(abandons(1)).then(releaseAsks(1)).then(lists(true)).then(tick)
      .then(releaseAsks(1)).then(lists(true)).then(releaseBy(1, "givenUpReleased"))
      .expect(not(releasedOnlyWhenAbsent))
  }

  run givingUpWithoutTheFolderIsCaughtTest = {
    init.then(held(1)).then(all { resolves(1, GIVEN_UP, "quarantine_policy"), attempts' = attempts })
      .expect(not(givenUpOnlyWithItsFolder))
  }

  // negative controls: each is the real relation with one rule changed
  run retiringOnATimerIsCaughtTest = {
    init.then(held(1)).then(ticks2).then(tick).then(escalateBy("acts"))
      .expect(not(quarantinedVmIsKept))
  }

  run resolvingOnATimerIsCaughtTest = {
    init.then(held(1)).then(all { resolves(1, DELETE, "quarantine_policy"), attempts' = attempts })
      .expect(not(resolvedOnlyByTheOperator))
  }

  run assertingAnOutcomeIsCaughtTest = {
    init.then(appears(1)).then(effectUnknown(1)).then(tick).then(watchBy("gives_up"))
      .expect(not(unknownLeavesOnObservation))
  }

  run askingWithoutCountingIsCaughtTest = {
    init.then(appears(1)).then(effectUnknown(1)).then(tick).then(watchBy("forgets"))
      .then(watchBy("forgets")).expect(not(asksBounded))
  }

  run releasingOnAnIncompleteListingIsCaughtTest = {
    init.then(held(1)).then(tick).then(releaseAsks(1)).then(lists(false))
      .then(releaseBy(1, "incomplete")).expect(not(releasedOnlyWhenAbsent))
  }

  run releasingOnAnOlderListingIsCaughtTest = {
    init.then(held(2)).then(releaseAsks(2)).then(lists(true)).then(held(1))
      .then(releaseBy(1, "stale"))
      .expect(not(releasedOnlyWhenAbsent))
  }

  run releasingAListedVmIsCaughtTest = {
    init.then(held(1)).then(tick).then(releaseAsks(1)).then(lists(true))
      .then(releaseBy(1, "listed")).expect(not(releasedOnlyWhenAbsent))
  }

  run believingAnIncompleteListingIsCaughtTest = {
    init.then(appears(1)).then(listsBy(false, "believes")).expect(not(goneOnlyWhenAbsent))
  }

  run openingWithoutAReceiptIsCaughtTest = {
    init.then(held(1)).then(keeps(1)).then(deliverBy(1, "noReceipt"))
      .expect(not(oneCasePerQuarantine))
  }

  run escalatingEarlyIsCaughtTest = {
    init.then(held(1)).then(escalateBy("early")).expect(not(escalatesOnTime))
  }

  run takingUpAnAbandonedAttemptIsCaughtTest = {
    init.then(held(1)).then(abandons(1))
      .then(becomes(1, { ...attempts.get(1), phase: RETIRING }, g))
      .expect(not(abandonedStaysGone))
  }
}

/**
 * The regression scripts, exported as traces under `formal/traces/regression/`
 * (`main = "quarantine_traces"`, `init = "tinit"`; see the manifest) and replayed by
 * `mayfly-conformance`'s `quarantine` driver. One step per stimulus.
 */
module quarantine_traces {
  import quarantine as Q

  val allInvariants = Q::allInvariants

  var pc: int

  type Stim = { kind: str, a: int }
  pure def s(kind: str, a: int): Stim = { kind: kind, a: a }
  pure def heldBy(a: int): List[Stim] = [s("appears", a), s("quarantined", a), s("deliver", a)]
  pure val LISTS = s("lists", 1)
  pure val FAILS = s("listsNothing", 1)
  pure val TICK = s("tick", 1)

  pure val KEPT_WHATEVER_THE_TIME = heldBy(1).concat([
    TICK, s("escalates", 1), LISTS, s("appears", 2), s("quarantined", 2), s("deliver", 2), TICK,
    s("restarts", 1), TICK, s("escalates", 1), LISTS, s("deliver", 1),
  ])
  pure val UNKNOWN_UNTIL_OBSERVED = [
    s("appears", 1), s("effectUnknown", 1), TICK, s("watches", 1), LISTS, TICK, s("watches", 1),
    FAILS, s("restarts", 1), s("watches", 1), TICK, TICK, s("watches", 1), LISTS, s("answers", 1),
    s("quarantined", 1), s("deliver", 1), s("effectUnknown", 1), FAILS, LISTS,
  ]
  pure val RELEASED_ON_PROOF = heldBy(1).concat([
    s("vmVanishes", 1), s("releaseAsks", 1), FAILS, TICK, s("releaseAsks", 1), FAILS,
    s("releaseAsks", 1), LISTS, s("releases", 1), s("deliver", 1),
  ])
  pure val DELETED_BY_THE_OPERATOR = heldBy(1).concat(heldBy(2)).concat([
    s("keeps", 2), s("deliver", 2), s("deleteCutOff", 1), s("deleteFinished", 1), s("deletes", 1),
    TICK, s("reopens", 2), s("deleteAsked", 2), s("deletes", 2), LISTS,
  ])

  // a home given up takes a quarantined attempt with an unknown effect: its case is resolved
  // with the folder, and its redelivered quarantine opens nothing
  pure val GIVEN_UP = heldBy(1).concat([
    s("effectUnknown", 1), s("abandons", 1), s("givesUp", 1), LISTS, TICK, s("deliver", 1),
  ])

  action tinit = all { Q::init, pc' = 0 }

  action recorded(st: Stim): bool = {
    nondet a = Set(st.a).oneOf()
    nondet complete = Set(st.kind == "lists").oneOf()
    any {
      all { st.kind == "tick", Q::tick },
      all { st.kind == "appears", Q::appears(a) },
      all { st.kind == "effectUnknown", Q::effectUnknown(a) },
      all { st.kind == "answers", Q::answers(a) },
      all { st.kind == "quarantined", Q::quarantined(a) },
      all { st.kind == "vmVanishes", Q::vmVanishes(a) },
      all { st.kind == "deletes", Q::deletes(a) },
      all { Set("lists", "listsNothing").contains(st.kind), Q::lists(complete) },
      all { st.kind == "restarts", Q::restarts },
      all { st.kind == "deliver", Q::deliver(a) },
      all { st.kind == "escalates", Q::escalates },
      all { st.kind == "watches", Q::watches },
      all { st.kind == "releases", Q::releases(a) },
      all { st.kind == "releaseAsks", Q::releaseAsks(a) },
      all { st.kind == "keeps", Q::keeps(a) },
      all { st.kind == "deleteAsked", Q::deleteAsked(a) },
      all { st.kind == "deleteCutOff", Q::deleteCutOff(a) },
      all { st.kind == "deleteFinished", Q::deleteFinished(a) },
      all { st.kind == "reopens", Q::reopens(a) },
      all { st.kind == "abandons", Q::abandons(a) },
      all { st.kind == "givesUp", Q::givesUp(a) },
    }
  }

  action script(L: List[Stim]): bool = all { pc < L.length(), recorded(L[pc]), pc' = pc + 1 }

  action keptWhateverTheTime = script(KEPT_WHATEVER_THE_TIME)
  action unknownUntilObserved = script(UNKNOWN_UNTIL_OBSERVED)
  action releasedOnProof = script(RELEASED_ON_PROOF)
  action deletedByTheOperator = script(DELETED_BY_THE_OPERATOR)
  action givenUp = script(GIVEN_UP)
}
