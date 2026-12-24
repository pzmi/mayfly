// -*- mode: Bluespec; -*-
/**
 * How often a pool is tried again on a host that keeps refusing it (CP-30; P5 of
 * `doc/domain-model.md` §7; ADR 0024). A refusal for want of room holds the whole host until a newer
 * capacity report. That alone paces nothing: a refused start leaves a VM to delete, its deletion
 * changes the data plane's ledger, and the report of it ends the hold. So a pool refused again soon
 * after is also held back there by time, twice as long each time up to a bound, whatever the
 * reports say. And until a VM of it became Prepared there, it is then tried with one VM at a time.
 * A host may also be in time for a VM's boot and never for its launch. Once a launch was refused, a
 * VM that only became Prepared so shows nothing: the pace lasts until a runner is launched (CP-23F).
 *
 * One host, two pools. An attempt is reduced to what the pace reads: it was started, it became
 * Prepared (`works`), its runner was launched (`runs`), a directive of it was refused (of a Prepared
 * one, its launch), the outcome of its verification or its launch is unknown (`unanswered`), or it
 * ended. A refusal and the pass that reads it are one step (a refusal makes a pass due at once,
 * CP-20); so is each other step, as a pass follows every one that matters. The memory is one run's: a restart loses it, and the first pass
 * then reads the refusals of the live leases again.
 *
 * Real code: `mayfly_control_domain::pace`, read by `reconcile::plan_pass`; `mayfly-conformance`'s
 * `pace` driver replays this model against it. The host's capacity, the leases and the jobs are
 * `formal/scheduling.qnt`'s, whose guards this only narrows: it delays a reservation or a start and
 * adds none.
 */
module pace {
  pure val ATTEMPTS = 1.to(6)
  pure val POOLS = Set("a", "b")
  /// In ticks of 30 s: the first wait, the longest, and how long a pool must be free of any hold
  /// for its next refusal to be a first one again (production: 30 s, 2 min, 5 min).
  pure val FIRST = 1
  pure val MAX = 4
  pure val QUIET = 10
  /// How far one step lets the time go on.
  pure val JUMPS = Set(1, 4, 10)
  pure val MAX_NOW = 40
  pure val MAX_TRIES = 2
  pure val NEVER = -100

  pure val NONE = "none"
  pure val STARTED = "started"
  pure val WORKED = "worked"
  pure val RUNS = "runs"
  pure val GONE = "gone"

  /// `tries`: refusals of it so far; its retry budget bounds them. `late`: the latest of them was of its
  /// launch. `silent`: the outcome of its verification or its launch is recorded unknown. No listing
  /// answers those two, so it may stay so for good (CP-17).
  type Attempt = { phase: str, pool: str, tries: int, late: bool, silent: bool }

  /// The pace of a pool on the host: how long it waits after its latest refusal in a row, until
  /// when, when a pass last saw the host held for it, and the attempts already started at that
  /// refusal, whose own refusals tell nothing new. `again`: those of them refused since; one that
  /// works after all proves as much as a new one. `launch`: a launch was refused, and only one that
  /// gets through ends the pace.
  type Pace = {
    paced: bool, wait: int, until: int, held: int, known: Set[int], again: Set[int],
    launch: bool,
  }
  pure val FREE: Pace =
    { paced: false, wait: 0, until: NEVER, held: NEVER, known: Set(), again: Set(), launch: false }

  /// What happened, kept apart from the policy's memory. `rows`: per pool, the refused tries in a
  /// row, a try being whatever was started since the one before was refused; `tryOf`: the row
  /// each attempt was started in; `last`: when the latest of them was refused; `heldAt`: when the
  /// pool was last refused, or the host seen held for a report as time went on; `first`: when the first of the row was
  /// refused; `refusedIn`: the row each attempt was last refused in; `tooMany`: a VM was started
  /// beside another of the same try; `late`: a launch was refused in the row.
  type Ghost = {
    rows: str -> int, first: str -> int, last: str -> int, tryOf: int -> int,
    heldAt: str -> int,
    refusedIn: int -> int, late: str -> bool, tooSoon: bool, tooMany: bool,
  }

  var now: int
  var attempts: int -> Attempt
  /// The host waits for a report newer than the one it had at the refusal.
  var held: bool
  var paces: str -> Pace
  var g: Ghost

  // ---- the policy ---------------------------------------------------------------------------

  /// `RULE` is the real policy; each of the others changes one rule, a negative control.
  pure val RULE = "rule"
  /// A newer report ends every hold: the code before CP-30.
  pure val REPORT_ENDS = "reportEnds"
  /// Every refusal lengthens the wait, that of an attempt started before the hold too.
  pure val EACH_REFUSAL = "eachRefusal"
  /// The host's other pools wait as well.
  pure val WHOLE_HOST = "wholeHost"
  /// The wait has no bound.
  pure val NO_BOUND = "noBound"
  /// A VM that became Prepared changes nothing.
  pure val SUCCESS_IGNORED = "successIgnored"
  /// Nor does one that was refused before.
  pure val SECOND_TRY_IGNORED = "secondTryIgnored"
  /// A pool refused again starts whatever the report has room for.
  pure val ALL_AT_ONCE = "allAtOnce"
  /// A pace that went quiet is kept, and the next hold makes it count again.
  pure val QUIET_KEPT = "quietKept"
  /// A VM that became Prepared ends the pace after a refused launch too: the code before CP-23F.
  pure val PREPARED_ENDS = "preparedEnds"
  /// An attempt of unknown outcome is under way for as long as it lasts.
  pure val SILENCE_HOLDS = "silenceHolds"

  pure def min2(x: int, y: int): int = if (x < y) x else y
  pure def max2(x: int, y: int): int = if (x > y) x else y

  /// Whether the pace holds its pool back at `t`.
  pure def waits(p: Pace, t: int): bool = p.paced and t < p.until
  /// Whether the pool was free of any hold for long enough at `t` to forget the pace.
  pure def quiet(p: Pace, t: int): bool = t - max2(p.until, p.held) >= QUIET

  /// The pace after attempt `a` of its pool was refused at `t`, `started` being the pool's attempts
  /// started and not gone; `launch`: what was refused is its launch.
  pure def refusedPace(rule: str, p: Pace, a: int, started: Set[int], t: int, launch: bool): Pace =
    if (not(p.paced) or quiet(p, t))
      { paced: true, wait: 0, until: t, held: t, known: started, again: Set(a), launch: launch }
    else if ((waits(p, t) or p.known.contains(a)) and rule != EACH_REFUSAL)
      { ...p, held: t, again: p.again.union(Set(a)), launch: p.launch or launch }
    else {
      val doubled = if (p.wait == 0) FIRST else 2 * p.wait
      val wait = if (rule == NO_BOUND) doubled else min2(doubled, MAX)
      {
        paced: true, wait: wait, until: t + wait, held: t, known: started, again: Set(a),
        launch: p.launch or launch,
      }
    }

  def startedOf(pool: str): Set[int] = ATTEMPTS.filter(a =>
    attempts.get(a).pool == pool and Set(STARTED, WORKED, RUNS).contains(attempts.get(a).phase))

  /// Whether a VM of `pool`, started since the latest refused try, is still to become Prepared, or,
  /// once a launch was refused, still to have its runner launched: after the second refused try in a
  /// row no other is started beside it, until it does or the pace is forgotten. Not one whose
  /// outcome is unknown: nothing bounds how long it stays so, and it keeps its slot, which bounds how
  /// many are.
  def tryUnderWay(rule: str, pool: str): bool = and {
    paces.get(pool).wait > 0,
    ATTEMPTS.exists(a => and {
      attempts.get(a).pool == pool,
      attempts.get(a).phase == STARTED or (paces.get(pool).launch and attempts.get(a).phase == WORKED),
      not(attempts.get(a).silent) or rule == SILENCE_HOLDS,
      not(paces.get(pool).known.contains(a)),
    }),
  }

  /// Whether a pass starts an attempt of `pool` on the host now.
  def admitsBy(rule: str, pool: str): bool = and {
    not(held),
    not(tryUnderWay(rule, pool)) or rule == ALL_AT_ONCE,
    if (rule == REPORT_ENDS) true
    else if (rule == WHOLE_HOST) POOLS.forall(p => not(waits(paces.get(p), now)))
    else not(waits(paces.get(pool), now)),
  }
  def admits(pool: str): bool = admitsBy(RULE, pool)

  // ---- the steps ----------------------------------------------------------------------------

  action init = all {
    now' = 0,
    attempts' = ATTEMPTS.mapBy(_ => { phase: NONE, pool: "a", tries: 0, late: false, silent: false }),
    held' = false,
    paces' = POOLS.mapBy(_ => FREE),
    g' = {
      rows: POOLS.mapBy(_ => 0), first: POOLS.mapBy(_ => NEVER), last: POOLS.mapBy(_ => NEVER),
      tryOf: ATTEMPTS.mapBy(_ => 0), refusedIn: ATTEMPTS.mapBy(_ => 0),
      heldAt: POOLS.mapBy(_ => NEVER),
      late: POOLS.mapBy(_ => false), tooSoon: false, tooMany: false,
    },
  }

  /// The least time the policy owes between the refusal that ended a row of `n` and the next try.
  pure def owed(n: int): int =
    if (n <= 1) 0 else if (n == 2) FIRST else if (n == 3) 2 * FIRST else MAX

  /// How long a row of `n` refused tries takes at the least, first to last.
  pure def spent(n: int): int =
    if (n <= 2) 0 else if (n == 3) FIRST else 3 * FIRST + MAX * (n - 4)

  /// Whether the pool's row is over at `t` because it was free of any hold for long.
  def rowIsOverAt(p: str, t: int): bool =
    g.rows.get(p) == 0
      or t - max2(g.last.get(p) + owed(g.rows.get(p)), g.heldAt.get(p)) >= QUIET
  def rowIsOver(p: str): bool = rowIsOverAt(p, now)

  /// The ghost once the rows of `over` are over: what was started or refused in them counts no more.
  def without(over: Set[str]): Ghost = { ...g,
    rows: POOLS.mapBy(p => if (over.contains(p)) 0 else g.rows.get(p)),
    first: POOLS.mapBy(p => if (over.contains(p)) NEVER else g.first.get(p)),
    last: POOLS.mapBy(p => if (over.contains(p)) NEVER else g.last.get(p)),
    tryOf: ATTEMPTS.mapBy(b => if (over.contains(attempts.get(b).pool)) 0 else g.tryOf.get(b)),
    refusedIn: ATTEMPTS.mapBy(b =>
      if (over.contains(attempts.get(b).pool)) 0 else g.refusedIn.get(b)),
    late: POOLS.mapBy(p => not(over.contains(p)) and g.late.get(p)),
  }

  /// The VMs of the pool's try under way: started since the latest refused one, neither gone nor
  /// Prepared, or launched if a launch was refused in the row. Nor of unknown
  /// outcome.
  def ofThisTry(p: str): Set[int] = ATTEMPTS.filter(b => and {
    attempts.get(b).pool == p,
    attempts.get(b).phase == STARTED or (g.late.get(p) and attempts.get(b).phase == WORKED),
    not(attempts.get(b).silent),
    g.tryOf.get(b) == g.rows.get(p),
  })

  action startsBy(rule: str, a: int, pool: str): bool = startsIn(rule, a, pool, STARTED)
  /// `phase`: `WORKED` for a VM whose boot is not looked at (`launchStep`).
  action startsIn(rule: str, a: int, pool: str, phase: str): bool = all {
    attempts.get(a).phase == NONE,
    // the ids are taken in order
    ATTEMPTS.forall(b => b < a implies attempts.get(b).phase != NONE),
    admitsBy(rule, pool),
    attempts' = attempts.set(a, { phase: phase, pool: pool, tries: 0, late: false, silent: false }),
    g' = { ...g,
      tryOf: g.tryOf.set(a, g.rows.get(pool)),
      tooSoon: g.tooSoon or now - g.last.get(pool) < owed(g.rows.get(pool)),
      tooMany: g.tooMany
        or (g.rows.get(pool) > 1 and not(rowIsOver(pool)) and ofThisTry(pool).size() > 0),
    },
    now' = now, held' = held, paces' = paces,
  }
  action starts(a: int, pool: str): bool = startsBy(RULE, a, pool)
  action boots(a: int, pool: str): bool = startsIn(RULE, a, pool, WORKED)

  /// The host refuses a directive of `a`, for want of room or because its time was over, and a pass
  /// reads it. Of a Prepared VM that is its launch, tried again or not.
  action refusedBy(rule: str, a: int): bool = {
    val x = attempts.get(a)
    val p = x.pool
    val launch = x.phase == WORKED
    val late = g.late.set(p, launch or g.late.get(p))
    val heldAt = g.heldAt.set(p, now)
    val anew = rowIsOver(p)
    // of a try not refused before: a row goes on, unless the pool was free for long in between
    val first = anew or g.tryOf.get(a) == g.rows.get(p)
    val row = if (anew) 1 else g.rows.get(p) + 1
    all {
      Set(STARTED, WORKED).contains(x.phase),
      x.tries < MAX_TRIES,
      attempts' = attempts.set(a, { ...x, tries: x.tries + 1, late: launch, silent: false }),
      held' = true,
      paces' = paces.set(p, refusedPace(rule, paces.get(p), a, startedOf(p), now, launch)),
      g' = if (not(first)) { ...g, refusedIn: g.refusedIn.set(a, g.rows.get(p)), late: late, heldAt: heldAt }
      else { ...g,
        late: if (anew) g.late.set(p, launch) else late,
        heldAt: heldAt,
        rows: g.rows.set(p, row),
        first: if (anew) g.first.set(p, now) else g.first,
        refusedIn: ATTEMPTS.mapBy(b =>
          if (b == a) row else if (attempts.get(b).pool == p) 0 else g.refusedIn.get(b)),
        last: g.last.set(p, now),
        // those already started are of the refused try
        tryOf: ATTEMPTS.mapBy(b =>
          if (attempts.get(b).pool == p and attempts.get(b).phase != NONE) row - 1
          else g.tryOf.get(b)),
      },
      now' = now,
    }
  }
  action refused(a: int): bool = refusedBy(RULE, a)

  /// `a`'s VM booted and was verified. One started since the pool's latest refused try, or refused in
  /// it and tried again, proves that the host has room for it: the pool's pace ends. Not once a launch
  /// was refused: that this VM booted says nothing of its launch.
  action worksBy(rule: str, a: int): bool = {
    val x = attempts.get(a)
    val p = x.pool
    val again = paces.get(p).again.contains(a) and rule != SECOND_TRY_IGNORED
    val proves = and {
      paces.get(p).paced,
      not(paces.get(p).known.contains(a)) or again,
      not(paces.get(p).launch) or rule == PREPARED_ENDS,
    }
    val row = g.rows.get(p)
    all {
      x.phase == STARTED,
      attempts' = attempts.set(a, { ...x, phase: WORKED, silent: false }),
      paces' = if (proves and rule != SUCCESS_IGNORED) paces.set(p, FREE) else paces,
      g' = if (and {
        row > 0, not(g.late.get(p)), g.tryOf.get(a) == row or g.refusedIn.get(a) == row,
      }) without(Set(p)) else g,
      now' = now, held' = held,
    }
  }
  action works(a: int): bool = worksBy(RULE, a)

  /// The launcher took `a`'s runner config. Whenever its VM was started, the host was in time for a
  /// launch since the latest one refused: a pace begun or kept by such a refusal ends.
  action runsBy(rule: str, a: int): bool = {
    val x = attempts.get(a)
    val p = x.pool
    all {
      x.phase == WORKED,
      attempts' = attempts.set(a, { ...x, phase: RUNS, silent: false }),
      paces' = if (paces.get(p).launch and rule != SUCCESS_IGNORED) paces.set(p, FREE) else paces,
      g' = if (g.late.get(p)) without(Set(p)) else g,
      now' = now, held' = held,
    }
  }
  action runs(a: int): bool = runsBy(RULE, a)

  /// The outcome of the verification or the launch of `a` is recorded unknown: at its deadline, or
  /// earlier when the call was lost or a restart cut it off. A late answer (`works`, `runs`, `refused`)
  /// or its end is all that changes this.
  action unanswered(a: int): bool = all {
    Set(STARTED, WORKED).contains(attempts.get(a).phase),
    not(attempts.get(a).silent),
    attempts' = attempts.setBy(a, x => { ...x, silent: true }),
    now' = now, held' = held, paces' = paces, g' = g,
  }

  /// `a` ended, and its lease is released.
  action ends(a: int): bool = all {
    Set(STARTED, WORKED, RUNS).contains(attempts.get(a).phase),
    attempts' = attempts.setBy(a, x => { ...x, phase: GONE }),
    now' = now, held' = held, paces' = paces, g' = g,
  }

  /// A newer capacity report is applied: by itself, or because the held host was asked (CP-20).
  action reports = all {
    held,
    held' = false,
    now' = now, attempts' = attempts, paces' = paces, g' = g,
  }

  /// Time goes on, and a pass runs. While the host is held no pool is free of a hold; else a pool free
  /// for long has its pace forgotten there and then, so that a later hold, for whichever pool, does not
  /// bring it back.
  action passesBy(rule: str, d: int): bool = all {
    now + d <= MAX_NOW,
    now' = now + d,
    paces' = paces.keys().mapBy(p =>
      if (held) { ...paces.get(p), held: now + d }
      else if (quiet(paces.get(p), now + d) and rule != QUIET_KEPT) FREE
      else paces.get(p)),
    g' = if (held) { ...g, heldAt: POOLS.mapBy(_ => now + d) }
      else without(POOLS.filter(p => rowIsOverAt(p, now + d))),
    held' = held, attempts' = attempts,
  }
  action passes(d: int): bool = passesBy(RULE, d)

  /// mayfly restarts: the pace is lost, and the first pass reads the refusals of the live leases as
  /// new: they hold the host again, and those of VMs still to become Prepared, or of launches not
  /// carried out since, begin a pace. A restart is
  /// an operator's or a fault's, never the refusal's doing, so what a row owes starts anew with it.
  action restarts = {
    val refusedLive = ATTEMPTS.filter(a =>
      Set(STARTED, WORKED, RUNS).contains(attempts.get(a).phase) and attempts.get(a).tries > 0)
    def lateOf(p: str): Set[int] = refusedLive.filter(a => and {
      attempts.get(a).pool == p, attempts.get(a).phase == WORKED, attempts.get(a).late,
    })
    def refusedOf(p: str): Set[int] = refusedLive.filter(a =>
      attempts.get(a).pool == p and attempts.get(a).phase == STARTED).union(lateOf(p))
    val again = POOLS.filter(p => refusedOf(p).size() > 0)
    all {
      held' = (refusedLive.size() > 0),
      paces' = POOLS.mapBy(p => if (again.contains(p))
        {
          paced: true, wait: 0, until: now, held: now, known: startedOf(p), again: refusedOf(p),
          launch: lateOf(p).size() > 0,
        }
        else FREE),
      g' = { ...g,
        rows: POOLS.mapBy(p => if (again.contains(p)) 1 else 0),
        first: POOLS.mapBy(p => if (again.contains(p)) now else NEVER),
        last: POOLS.mapBy(p => if (again.contains(p)) now else NEVER),
        tryOf: ATTEMPTS.mapBy(_ => 0),
        refusedIn: ATTEMPTS.mapBy(a => if (refusedOf(attempts.get(a).pool).contains(a)) 1 else 0),
        late: POOLS.mapBy(p => lateOf(p).size() > 0),
      },
      now' = now, attempts' = attempts,
    }
  }

  action step = {
    nondet a = ATTEMPTS.oneOf()
    nondet pool = POOLS.oneOf()
    nondet d = JUMPS.oneOf()
    any {
      starts(a, pool),
      refused(a),
      works(a),
      runs(a),
      unanswered(a),
      ends(a),
      reports,
      passes(d),
      restarts,
    }
  }

  /// The first try of "a" and its end in one step: attempt 1 is started, refused, and the report of that
  /// comes. A shortcut for `rowStep` and `launchStep` only, which take those steps one by one too: it
  /// brings what follows a second refused try two steps closer. `phase` as in `startsIn`.
  /// `theFirstTryAtOnceIsItsThreeStepsTest` holds the two ways equal.
  action firstTryRefused(phase: str): bool = {
    val launch = phase == WORKED
    all {
      now == 0, not(held), ATTEMPTS.forall(b => attempts.get(b).phase == NONE),
      attempts' = attempts.set(1, { phase: phase, pool: "a", tries: 1, late: launch, silent: false }),
      paces' = paces.set("a",
        { paced: true, wait: 0, until: 0, held: 0, known: Set(1), again: Set(1), launch: launch }),
      g' = { ...g,
        rows: g.rows.set("a", 1), first: g.first.set("a", 0), last: g.last.set("a", 0),
        refusedIn: g.refusedIn.set(1, 1), heldAt: g.heldAt.set("a", 0), late: g.late.set("a", launch),
      },
      now' = now, held' = held,
    }
  }

  /// The biased relation of verification §6: a row of refused tries of one pool, four attempts and no
  /// restart, so that the bounded verification reaches a VM started beside a third try, seven steps
  /// from the start, which `step`'s width puts out of its reach. No launch: `launchStep` has them.
  action rowStep = {
    nondet a = 1.to(4).oneOf()
    // one pool, picked all the same: the conformance driver reads the picks
    nondet pool = Set("a").oneOf()
    nondet d = Set(1, 10).oneOf()
    any {
      firstTryRefused(STARTED),
      starts(a, pool),
      all { attempts.get(a).phase == STARTED, refused(a) },
      works(a),
      ends(a),
      reports,
      passes(d),
    }
  }

  /// The same of refused launches: every VM of the pool becomes Prepared, in one step with its start,
  /// and only launches are refused.
  action launchStep = {
    nondet a = 1.to(4).oneOf()
    nondet pool = Set("a").oneOf()
    nondet d = Set(1, 10).oneOf()
    any {
      firstTryRefused(WORKED),
      boots(a, pool),
      refused(a),
      runs(a),
      unanswered(a),
      ends(a),
      reports,
      passes(d),
    }
  }

  // ---- invariants ---------------------------------------------------------------------------

  /// triesArePaced: after the n-th refused try in a row (n > 1) the pool is not tried again on the
  /// host before 30 s, 1 min, then 2 min have passed.
  val triesArePaced = not(g.tooSoon)

  /// oneVmATry: from the second refused try in a row on, until the row is over, no VM of the pool is
  /// started there beside one still to become Prepared or, once a launch was refused in the row, still
  /// to have its runner launched. One whose outcome is unknown is no such VM.
  val oneVmATry = not(g.tooMany)

  /// triesAreFew: so a row of refused tries takes 30 s, 1 min, then 2 min each, first to last: within
  /// any time there are at most four more of them than 2 min fit into it.
  val triesAreFew = POOLS.forall(p =>
    g.rows.get(p) > 0 implies g.last.get(p) - g.first.get(p) >= spent(g.rows.get(p)))

  /// waitIsBounded: a pool is held back by time for MAX at most after its latest refused try, and
  /// not at all before a second refusal or once the row is over: a VM of it became Prepared or, if a
  /// launch was refused in the row, a runner of it was launched. Then only a report is waited for, or a
  /// try under way: a VM still to become Prepared or to be launched, never one whose outcome is
  /// unknown. How long such a try takes is not bounded here: one without a job is not launched at all.
  val waitIsBounded = POOLS.forall(p => and {
    now - g.last.get(p) >= MAX implies (held or ofThisTry(p).size() > 0 or admits(p)),
    g.rows.get(p) == 0 implies (held or admits(p)),
  })

  /// waitIsEarned: the wait is as long as the refused tries in a row account for: neither a retry
  /// of a refused attempt nor one started beside it lengthens it. And a pace is there for as long as
  /// the row: what ends the one ends the other.
  val waitIsEarned = POOLS.forall(p => and {
    paces.get(p).wait == owed(g.rows.get(p)), paces.get(p).paced == (g.rows.get(p) > 0),
  })

  /// othersGoOn: a pool the host refused nothing is held back by the report alone. It follows from
  /// waitIsEarned (no row, no pace) and so is no evidence of its own.
  val othersGoOn = POOLS.forall(p => g.rows.get(p) == 0 implies not(waits(paces.get(p), now)))

  val allInvariants = and {
    triesArePaced, oneVmATry, triesAreFew, waitIsBounded, waitIsEarned, othersGoOn,
  }

  // ---- scenarios ----------------------------------------------------------------------------

  /// Attempt `a` of `pool` is started, refused on both tries and deleted, and the report of that
  /// ends the host's hold: what a host short of memory does to a clone it took.
  action refusedStartBy(rule: str, a: int, pool: str): bool =
    startsBy(rule, a, pool).then(refusedBy(rule, a)).then(refusedBy(rule, a)).then(ends(a)).then(reports)
  action refusedStart(a: int, pool: str): bool = refusedStartBy(RULE, a, pool)

  // the first refusal costs a report, the next ones 30 s, 1 min and 2 min, and it stays at that
  run aHostThatKeepsRefusingIsTriedEverLessOftenTest = {
    init.then(refusedStart(1, "a")).expect(admits("a"))
      .then(refusedStart(2, "a")).expect(not(admits("a")))
      .then(passes(1)).expect(admits("a"))
      .then(refusedStart(3, "a")).then(passes(1)).expect(not(admits("a")))
      .then(passes(1)).expect(admits("a"))
      .then(refusedStart(4, "a")).then(passes(1)).then(passes(1)).then(passes(1))
      .expect(not(admits("a"))).then(passes(1)).expect(admits("a"))
      .then(refusedStart(5, "a")).expect(paces.get("a").wait == MAX)
      .then(passes(4)).expect(and { admits("a"), allInvariants })
  }

  run aRowTakesTheSumOfItsWaitsTest =
    init.expect(2.to(8).forall(n => spent(n + 1) == spent(n) + owed(n)))

  // the pool that is refused waits; the other goes on once the host reported
  run anotherPoolGoesOnTest = {
    init.then(refusedStart(1, "a")).then(refusedStart(2, "a"))
      .expect(and { not(admits("a")), admits("b"), allInvariants })
  }

  // two attempts started together and refused are one refused try
  run attemptsStartedTogetherCountOnceTest = {
    init.then(starts(1, "a")).then(starts(2, "a")).then(refused(1)).then(reports)
      .then(passes(1)).then(refused(2)).then(refused(2)).then(reports)
      .expect(and { admits("a"), paces.get("a").wait == 0, allInvariants })
  }

  run aWorkingVmEndsThePaceTest = {
    init.then(refusedStart(1, "a")).then(refusedStart(2, "a")).then(passes(1))
      .then(starts(3, "a")).then(works(3)).expect(not(paces.get("a").paced))
      .then(refusedStart(4, "a")).expect(and { admits("a"), allInvariants })
  }

  // what was refused and works on its second try proves the room as well
  run aRefusedVmThatWorksAfterAllEndsThePaceTest = {
    init.then(refusedStart(1, "a")).then(starts(2, "a")).then(refused(2)).then(works(2))
      .expect(and { not(paces.get("a").paced), allInvariants })
      .then(reports).expect(admits("a"))
  }

  run aRefusedSiblingThatWorksAfterAllEndsThePaceTest = {
    init.then(starts(1, "a")).then(starts(2, "a")).then(refused(1)).then(refused(2)).then(works(2))
      .expect(and { not(paces.get("a").paced), allInvariants })
  }

  // the first two tries are of all VMs the report has room for; then one at a time, until one is Prepared
  run oneVmIsTriedAtATimeTest = {
    init.then(starts(1, "a")).then(starts(2, "a")).then(refused(1)).then(refused(2)).then(reports)
      .then(starts(3, "a")).expect(admits("a")).then(starts(4, "a")).then(refused(3))
      .then(refused(4)).then(reports).then(passes(1)).then(starts(5, "a"))
      .expect(and { not(admits("a")), admits("b"), allInvariants })
      .then(works(5)).expect(admits("a")).then(starts(6, "a")).expect(and { admits("a"), allInvariants })
  }

  // a VM that takes long to become Prepared does not keep the others for ever
  run aSlowTryEndsWithTheQuietTest = {
    init.then(refusedStart(1, "a")).then(refusedStart(2, "a")).then(passes(1))
      .then(starts(3, "a")).then(passes(4)).expect(not(admits("a")))
      .then(passes(4)).then(passes(1)).then(passes(1)).expect(admits("a"))
      .then(starts(4, "a")).expect(allInvariants)
  }

  // one started before the refusal proves nothing about the room there is since
  run anOlderVmThatWorksEndsNothingTest = {
    init.then(starts(1, "a")).then(starts(2, "a")).then(refused(1)).then(reports)
      .then(starts(3, "a")).then(refused(3)).then(works(2)).then(reports).expect(and { not(admits("a")), allInvariants })
  }

  // 5 min without a hold and the next refusal is a first one; 2 min and it goes on
  run aQuietPoolStartsAfreshTest = {
    init.then(refusedStart(1, "a")).then(passes(4)).then(refusedStart(2, "a"))
      .expect(paces.get("a").wait == FIRST)
      .then(passes(1)).then(passes(10)).then(refusedStart(3, "a"))
      .expect(and { admits("a"), paces.get("a").wait == 0, allInvariants })
  }

  // the pace is forgotten then, and another pool's refusal does not bring it back
  run anotherPoolsHoldBringsNoPaceBackTest = {
    init.then(refusedStart(1, "a")).then(refusedStart(2, "a")).then(passes(1)).then(passes(10))
      .expect(not(paces.get("a").paced))
      .then(starts(3, "b")).then(refused(3)).then(passes(1)).then(reports)
      .then(starts(4, "a")).expect(admits("a")).then(starts(5, "a")).then(refused(4))
      .expect(and { paces.get("a").wait == 0, allInvariants })
  }

  // a host held for long, no report coming, is not quiet
  run aLongHoldIsNotQuietTest = {
    init.then(refusedStart(1, "a")).then(starts(2, "a")).then(refused(2)).then(passes(1))
      .then(passes(10)).then(reports).expect(admits("a")).then(refusedStart(3, "a"))
      .expect(and { paces.get("a").wait == 2, allInvariants })
  }

  run aSecondTryRefusedLateKeepsThePaceTest = {
    init.then(refusedStart(1, "a")).then(starts(2, "a")).then(refused(2)).then(reports)
      .then(passes(4)).then(refused(2)).then(ends(2)).then(reports)
      .then(passes(4)).then(passes(1)).then(passes(1)).then(passes(1)).expect(allInvariants)
  }

  // a restart begins the schedule again: two tries at once, then 30 s
  run aRestartForgetsThePaceTest = {
    init.then(refusedStart(1, "a")).then(refusedStart(2, "a")).then(restarts)
      .expect(and { admits("a"), allInvariants })
      .then(starts(3, "a")).then(refused(3)).then(restarts).expect(and { held, allInvariants })
  }

  // the negative controls
  run aReportThatEndsThePaceIsCaughtTest = {
    init.then(refusedStart(1, "a")).then(refusedStart(2, "a"))
      .then(startsBy(REPORT_ENDS, 3, "a")).expect(not(triesArePaced))
      .then(refused(3)).expect(not(triesAreFew))
  }

  // the shortest such path: nine steps, seven with the first try at once
  run startingAllAtOnceIsCaughtTest = {
    init.then(starts(1, "a")).then(refused(1)).then(reports).then(starts(2, "a")).then(refused(2))
      .then(reports).then(passes(1)).then(starts(3, "a")).then(startsBy(ALL_AT_ONCE, 4, "a"))
      .expect(not(oneVmATry))
  }

  run startingAllAtOnceIsCaughtAfterAFirstTryAtOnceTest = {
    init.then(firstTryRefused(STARTED)).then(starts(2, "a")).then(refused(2)).then(reports)
      .then(passes(1)).then(starts(3, "a")).then(startsBy(ALL_AT_ONCE, 4, "a")).expect(not(oneVmATry))
  }

  // the same beside a launch still to come: seven steps of `launchStep`
  run launchingAllAtOnceIsCaughtAfterAFirstTryAtOnceTest = {
    init.then(firstTryRefused(WORKED)).then(boots(2, "a")).then(refused(2)).then(reports)
      .then(passes(1)).then(boots(3, "a")).then(startsIn(ALL_AT_ONCE, 4, "a", WORKED))
      .expect(not(oneVmATry))
  }

  // each side's whole state is written out: what the one step leaves is what the three leave
  pure val AFTER_A_FIRST_TRY = Set(STARTED, WORKED).mapBy(phase => {
    attempts: ATTEMPTS.mapBy(a => if (a == 1)
      { phase: phase, pool: "a", tries: 1, late: phase == WORKED, silent: false }
      else { phase: NONE, pool: "a", tries: 0, late: false, silent: false }),
    paces: POOLS.mapBy(p => if (p == "a")
      { paced: true, wait: 0, until: 0, held: 0, known: Set(1), again: Set(1), launch: phase == WORKED }
      else FREE),
    g: {
      rows: POOLS.mapBy(p => if (p == "a") 1 else 0),
      first: POOLS.mapBy(p => if (p == "a") 0 else NEVER),
      last: POOLS.mapBy(p => if (p == "a") 0 else NEVER),
      tryOf: ATTEMPTS.mapBy(_ => 0), refusedIn: ATTEMPTS.mapBy(a => if (a == 1) 1 else 0),
      heldAt: POOLS.mapBy(p => if (p == "a") 0 else NEVER),
      late: POOLS.mapBy(p => p == "a" and phase == WORKED), tooSoon: false, tooMany: false,
    },
  })
  def isAfterAFirstTry(phase: str): bool = {
    val x = AFTER_A_FIRST_TRY.get(phase)
    and { now == 0, not(held), attempts == x.attempts, paces == x.paces, g == x.g }
  }
  run theFirstTryAtOnceIsItsThreeStepsTest = {
    init.then(firstTryRefused(STARTED)).expect(isAfterAFirstTry(STARTED))
      .then(init).then(starts(1, "a")).then(refused(1)).then(reports).expect(isAfterAFirstTry(STARTED))
      .then(init).then(firstTryRefused(WORKED)).expect(isAfterAFirstTry(WORKED))
      .then(init).then(boots(1, "a")).then(refused(1)).then(reports).expect(isAfterAFirstTry(WORKED))
  }

  run countingEachRefusalIsCaughtTest = {
    init.then(starts(1, "a")).then(refused(1)).then(refusedBy(EACH_REFUSAL, 1))
      .expect(not(waitIsEarned))
  }

  // the invariants speak of the policy's own admission, so this control asks waitIsBounded's second
  // part of a pace kept for the whole host: it holds back a pool that was refused nothing
  run holdingTheWholeHostIsCaughtTest = {
    init.then(refusedStart(1, "a")).then(refusedStart(2, "a"))
      .expect(and {
        not(g.rows.get("b") == 0 implies (held or admitsBy(WHOLE_HOST, "b"))),
        waitIsBounded, not(held),
      })
  }

  run aWaitWithoutABoundIsCaughtTest = {
    init.then(refusedStart(1, "a")).then(refusedStart(2, "a")).then(passes(1))
      .then(refusedStart(3, "a")).then(passes(1)).then(passes(1)).then(refusedStart(4, "a"))
      .then(passes(4)).then(starts(5, "a")).then(refusedBy(NO_BOUND, 5))
      .expect(not(waitIsEarned)).then(reports).then(passes(4)).expect(not(waitIsBounded))
  }

  run keepingAQuietPaceIsCaughtTest = {
    init.then(refusedStart(1, "a")).then(refusedStart(2, "a")).then(passes(1))
      .then(passesBy(QUIET_KEPT, 10)).expect(not(waitIsEarned))
      .then(starts(3, "b")).then(refused(3)).then(passes(1)).then(reports)
      .then(starts(4, "a")).expect(not(admits("a")))
  }

  run ignoringASuccessIsCaughtTest = {
    init.then(refusedStart(1, "a")).then(refusedStart(2, "a")).then(passes(1))
      .then(starts(3, "a")).then(worksBy(SUCCESS_IGNORED, 3)).expect(not(waitIsEarned))
  }

  /// A VM of "a" that becomes Prepared, whose launch is refused, and which is gone.
  action refusedLaunchBy(rule: str, a: int): bool =
    startsBy(rule, a, "a").then(worksBy(rule, a)).then(refusedBy(rule, a)).then(ends(a)).then(reports)
  action refusedLaunch(a: int): bool = refusedLaunchBy(RULE, a)

  run launchesThatAreRefusedAreTriedEverLessOftenTest = {
    init.then(refusedLaunch(1)).expect(admits("a"))
      .then(refusedLaunch(2)).expect(and { not(admits("a")), admits("b") }).then(passes(1))
      .then(refusedLaunch(3)).expect(paces.get("a").wait == 2).then(passes(1)).then(passes(1))
      .then(refusedLaunch(4)).expect(and { paces.get("a").wait == MAX, allInvariants })
  }

  run aLaunchThatGetsThroughEndsThePaceTest = {
    init.then(refusedLaunch(1)).then(refusedLaunch(2)).then(passes(1))
      .then(starts(3, "a")).then(works(3)).expect(and { not(admits("a")), allInvariants })
      .then(runs(3)).expect(and { admits("a"), not(paces.get("a").paced), allInvariants })
  }

  // three VMs, one launched before the refusal, one Prepared by then, one started since
  run anOlderVmThatIsLaunchedEndsThePaceTest = {
    init.then(starts(1, "a")).then(starts(2, "a")).then(starts(3, "a")).then(works(1)).then(runs(1))
      .then(works(2)).then(works(3)).then(refused(3)).then(reports)
      .expect(and { paces.get("a").launch, allInvariants })
      .then(runs(2)).expect(and { not(paces.get("a").paced), allInvariants })
  }

  // a pool that has no job keeps one Prepared VM beside a launch pace, until it was quiet for long
  run aPreparedVmWithoutAJobWaitsForTheQuietTest = {
    init.then(refusedLaunch(1)).then(refusedLaunch(2)).then(passes(1)).then(starts(3, "a"))
      .then(works(3)).then(passes(4)).then(passes(4)).expect(not(admits("a")))
      .then(passes(1)).then(passes(1)).expect(and { admits("a"), allInvariants })
  }

  run aRefusedStartKeepsWhatARefusedLaunchBeganTest = {
    init.then(refusedLaunch(1)).then(refusedStart(2, "a")).then(passes(1)).then(starts(3, "a"))
      .then(works(3)).expect(and { paces.get("a").wait == FIRST, not(admits("a")), allInvariants })
  }

  /// The host refuses `a` of "b" and is held for a while, a pass running meanwhile, until its report.
  action heldFor(a: int): bool =
    starts(a, "b").then(refused(a)).then(passes(1)).then(ends(a)).then(reports)

  // "b", refused throughout, keeps "a" from ever going quiet: its one VM bars the next for as long as
  // it is on its way, and once its launch's outcome is unknown no more, however long that lasts
  run anUnansweredLaunchDoesNotBarTheNextTryTest = {
    init.then(refusedLaunch(1)).then(refusedLaunch(2)).then(passes(1)).then(starts(3, "a"))
      .then(works(3)).then(heldFor(4)).then(passes(4)).then(heldFor(5)).then(passes(4))
      .then(heldFor(6)).then(passes(4))
      .expect(and { now - paces.get("a").until > QUIET, not(held), not(admits("a")), allInvariants })
      .then(unanswered(3))
      .expect(and { admits("a"), not(admitsBy(SILENCE_HOLDS, "a")), allInvariants })
      .then(passes(4)).expect(and { paces.get("a").paced, admits("a"), allInvariants })
  }

  // each whose outcome is unknown lets one more be tried, and none beside that one
  run unansweredLaunchesAreFollowedOneByOneTest = {
    init.then(refusedLaunch(1)).then(refusedLaunch(2)).then(passes(1))
      .then(starts(3, "a")).then(works(3)).then(unanswered(3))
      .then(starts(4, "a")).expect(not(admits("a"))).then(works(4)).expect(not(admits("a")))
      .then(unanswered(4)).then(starts(5, "a")).expect(and { not(admits("a")), allInvariants })
      .then(runs(3)).expect(and { not(paces.get("a").paced), allInvariants })
  }

  // a VM Prepared all along has its launch refused while the pool waits for two refused starts
  run aLaunchRefusedDuringAWaitCountsAsOneTest = {
    init.then(starts(1, "a")).then(works(1)).then(refusedStart(2, "a")).then(refusedStart(3, "a"))
      .then(refused(1)).expect(and { paces.get("a").wait == FIRST, paces.get("a").launch })
      .then(reports).then(passes(1)).then(starts(4, "a")).then(works(4))
      .expect(and { paces.get("a").paced, not(admits("a")), allInvariants })
  }

  run aRestartReadsARefusedLaunchAgainTest = {
    init.then(starts(1, "a")).then(works(1)).then(refused(1)).then(restarts)
      .expect(and { held, paces.get("a").launch, allInvariants })
      .then(runs(1)).expect(not(paces.get("a").paced)).then(restarts)
      .expect(and { held, not(paces.get("a").paced), allInvariants })
  }

  run aPreparedVmThatEndsALaunchPaceIsCaughtTest = {
    init.then(refusedLaunchBy(PREPARED_ENDS, 1)).then(refusedLaunchBy(PREPARED_ENDS, 2))
      .expect(not(waitIsEarned))
      .then(startsBy(PREPARED_ENDS, 3, "a")).expect(not(triesArePaced))
  }

  run ignoringALaunchThatGotThroughIsCaughtTest = {
    init.then(refusedLaunch(1)).then(refusedLaunch(2)).then(passes(1))
      .then(starts(3, "a")).then(works(3)).then(runsBy(SUCCESS_IGNORED, 3)).expect(not(waitIsEarned))
  }

  run ignoringASecondTryIsCaughtTest = {
    init.then(refusedStart(1, "a")).then(starts(2, "a")).then(refused(2))
      .then(worksBy(SECOND_TRY_IGNORED, 2)).expect(not(waitIsEarned))
  }
}

/**
 * The regression scripts, exported as traces under `formal/traces/regression/`
 * (`main = "pace_traces"`, `init = "tinit"`; see the manifest) and replayed by
 * `mayfly-conformance`'s `pace` driver. One step per stimulus.
 */
module pace_traces {
  import pace as P

  val allInvariants = P::allInvariants

  var pc: int

  type Stim = { kind: str, a: int, pool: str, d: int }
  pure def s(kind: str, a: int, pool: str): Stim = { kind: kind, a: a, pool: pool, d: 1 }
  pure def wait(d: int): Stim = { kind: "passes", a: 1, pool: "a", d: d }
  pure val REPORTS = s("reports", 1, "a")
  pure def refusedStart(a: int, pool: str): List[Stim] =
    [s("starts", a, pool), s("refused", a, pool), s("refused", a, pool), s("ends", a, pool), REPORTS]

  pure val REFUSED_EVERY_TIME = refusedStart(1, "a").concat(refusedStart(2, "a"))
    .concat([wait(1)]).concat(refusedStart(3, "a")).concat([wait(1), wait(1)])
    .concat(refusedStart(4, "a")).concat([wait(4)]).concat(refusedStart(5, "a"))
    .concat([wait(1), wait(4), s("starts", 6, "a"), s("works", 6, "a")])
  pure val ONE_TRY_OF_TWO_POOLS = [
    s("starts", 1, "a"), s("starts", 2, "a"), s("starts", 3, "b"), s("refused", 1, "a"), REPORTS,
    wait(1), s("refused", 2, "a"), s("works", 3, "b"), REPORTS, s("ends", 2, "a"),
    s("starts", 4, "a"), s("refused", 4, "a"), REPORTS, s("starts", 5, "b"), s("restarts", 1, "a"),
    REPORTS, s("starts", 6, "a"),
  ]
  pure val QUIET_OR_LONG_HELD = refusedStart(1, "a").concat([wait(4)])
    .concat([s("starts", 2, "a"), s("refused", 2, "a"), wait(1), wait(10), REPORTS])
    .concat(refusedStart(3, "a")).concat([wait(4), wait(10)]).concat(refusedStart(4, "a"))

  // two rounds of two, then one at a time, refused once and working on its second try, then the rest
  pure val ONE_VM_AT_A_TIME = [
    s("starts", 1, "a"), s("starts", 2, "a"), s("refused", 1, "a"), s("refused", 2, "a"),
    s("ends", 1, "a"), s("ends", 2, "a"), REPORTS, s("starts", 3, "a"), s("starts", 4, "a"),
    s("refused", 3, "a"), s("refused", 4, "a"), s("ends", 3, "a"), s("ends", 4, "a"), REPORTS, wait(1),
    s("starts", 5, "a"), s("refused", 5, "a"), s("works", 5, "a"), REPORTS, s("starts", 6, "a"),
  ]

  // "a" refused twice, then quiet; the host held for "b"; then two of "a" together, a first refusal
  pure val HELD_FOR_ANOTHER = refusedStart(1, "a").concat(refusedStart(2, "a"))
    .concat([wait(1), wait(10), s("starts", 3, "b"), s("refused", 3, "b"), wait(1), REPORTS])
    .concat([s("starts", 4, "a"), s("starts", 5, "a"), s("refused", 4, "a"), REPORTS])

  pure def refusedLaunch(a: int): List[Stim] =
    [s("starts", a, "a"), s("works", a, "a"), s("refused", a, "a"), s("ends", a, "a"), REPORTS]

  // a launch refused beside a running VM; the next one's too; then a VM boots, and is launched
  pure val LAUNCHES_REFUSED = [s("starts", 1, "a"), s("works", 1, "a"), s("runs", 1, "a")]
    .concat(refusedLaunch(2)).concat(refusedLaunch(3))
    .concat([wait(1), s("starts", 4, "a"), s("works", 4, "a"), s("restarts", 1, "a")])
    .concat([s("starts", 5, "a"), s("works", 5, "a"), s("refused", 5, "a"), s("restarts", 1, "a")])
    .concat([s("refused", 5, "a"), REPORTS, s("runs", 5, "a"), s("starts", 6, "a")])

  // two launches refused, the next two of unknown outcome, each followed by another VM; then one gets through
  pure val LAUNCHES_UNANSWERED = refusedLaunch(1).concat(refusedLaunch(2)).concat([wait(1)])
    .concat([s("starts", 3, "a"), s("works", 3, "a"), s("unanswered", 3, "a"), s("starts", 4, "a")])
    .concat([s("works", 4, "a"), s("unanswered", 4, "a"), s("starts", 5, "a")])
    .concat([s("unanswered", 5, "a"), s("starts", 6, "a"), s("runs", 3, "a")])

  action tinit = all { P::init, pc' = 0 }

  action recorded(st: Stim): bool = {
    nondet a = Set(st.a).oneOf()
    nondet pool = Set(st.pool).oneOf()
    nondet d = Set(st.d).oneOf()
    any {
      all { st.kind == "starts", P::starts(a, pool) },
      all { st.kind == "refused", P::refused(a) },
      all { st.kind == "works", P::works(a) },
      all { st.kind == "runs", P::runs(a) },
      all { st.kind == "unanswered", P::unanswered(a) },
      all { st.kind == "ends", P::ends(a) },
      all { st.kind == "reports", P::reports },
      all { st.kind == "passes", P::passes(d) },
      all { st.kind == "restarts", P::restarts },
    }
  }

  action script(L: List[Stim]): bool = all { pc < L.length(), recorded(L[pc]), pc' = pc + 1 }

  action refusedEveryTime = script(REFUSED_EVERY_TIME)
  action oneTryOfTwoPools = script(ONE_TRY_OF_TWO_POOLS)
  action quietOrLongHeld = script(QUIET_OR_LONG_HELD)
  action oneVmAtATime = script(ONE_VM_AT_A_TIME)
  action heldForAnother = script(HELD_FOR_ANOTHER)
  action launchesRefused = script(LAUNCHES_REFUSED)
  action launchesUnanswered = script(LAUNCHES_UNANSWERED)
}
