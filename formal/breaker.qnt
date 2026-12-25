// -*- mode: Bluespec; -*-
/**
 * P15, one pool's breakers counted from the attempts' journals (CP-06, `doc/domain-model.md`
 * §7; owner, 2026-12-22 for the unbound exit, and 2026-12-23 for what the host declined, a failed
 * launch, a launch of unknown outcome that served no job, a failure read too late and a
 * quarantined VM that vanishes; CP-23 reads two refusals by the same rules: a try whose deadline
 * passed before it started, and a launch whose one-time config the host no longer holds; CP-17
 * adds a verification nobody answered: given up by the owner's decision of 2026-12-25, or its VM
 * seen stopped, the orchestrator's choice).
 *
 * The world writes each attempt's stream (`log`) and its registration's one fact that matters
 * here (`consumed`: a job of this runner is known). The policy is a durable consumer: it reads
 * each stream in order, any stream next, each event at least once (`deliver`, and
 * `deliverUnacked` for a crash between the count and the checkpoint), and counts on the pool.
 * The guards of the world are those of `formal/lifecycle.qnt` and `formal/registration.qnt`,
 * reduced to the order of the events that P15 reads.
 *
 * What the policy decides (`failureAt`) is what `mayfly_control_domain::pool::failures` decides,
 * and what the pool counts (`countOn`) what `Pool`'s `CountAttemptFailure` does;
 * `mayfly-conformance`'s `breaker` driver replays both. `formal/scheduling.qnt`'s `countFailure`
 * is this model's `countOn` seen from the host: a failure counted, whatever its cause.
 */
module breaker {
  pure val ATTEMPTS = Set(1, 2, 3)
  pure val DIGESTS = Set(1, 2)
  /// Failures inside the window that trip a digest's breaker (production: 3).
  pure val N = 2
  /// The window, in ticks (production: 30 min): two failures `WINDOW` apart are not in one.
  pure val WINDOW = 2
  pure val MAX_NOW = 4

  // The events of an attempt's stream that P15 reads.
  /// The final `AttemptBackedOff`, or `AttemptRetired{stage_failed}` when it is the first.
  pure val STAGE_FAILED = "stageFailed"
  pure val REJECTED = "rejected"
  pure val VANISHED = "vanished"
  pure val EXITED = "exited"
  /// `RetirementRequested{vm_stopped}` and with any other reason.
  pure val ASKED_STOPPED = "askedStopped"
  pure val ASKED_OTHER = "askedOther"
  /// `RetirementRequested{jit_presumed_leaked}`.
  pure val ASKED_LEAKED = "askedLeaked"
  /// `RunnerLaunchUnknown`: the launch was answered, and the answer is that its outcome is unknown.
  pure val LAUNCH_UNKNOWN = "launchUnknown"
  /// The launch's `DirectiveOutcomeUnknown` (CP-17): nothing answered it, because its deadline
  /// passed or a restart cut it off.
  pure val LAUNCH_UNANSWERED = "launchUnanswered"
  /// A verification's `DirectiveOutcomeUnknown` (CP-17): it was asked, and its time ran out.
  pure val VERIFY_UNANSWERED = "verifyUnanswered"
  /// `AttemptAdopted` beside a verification nobody answered: a new session. It cut the question off,
  /// or found it unknown already.
  pure val VERIFY_CUT_OFF = "verifyCutOff"
  /// `VerificationGivenUp` (owner, 2026-12-25): the guest answered none of the questions. The
  /// retirement as `stage_failed` that follows is the same failure.
  pure val GIVEN_UP = "givenUp"
  /// `AttemptRetired{launch_refused}`: the runner's launch did not happen.
  pure val LAUNCH_REFUSED = "launchRefused"
  /// `AttemptRetired{vm_stopped}`, `{jit_presumed_leaked}` and with any other reason.
  pure val RETIRED_STOPPED = "retiredStopped"
  pure val RETIRED_LEAKED = "retiredLeaked"
  pure val RETIRED_OTHER = "retiredOther"

  pure val ASKS = Set(ASKED_STOPPED, ASKED_OTHER, ASKED_LEAKED)

  // What the stream before an event says of it: why the directive it ends on did not happen, or,
  // of a vanish, that the attempt was quarantined. The code folds it from the events before.
  pure val PLAIN = "plain"
  /// The last refusal was of an effect that was tried and failed.
  pure val TRIED = "tried"
  /// Every refusal was the host's: no room, or safe mode. Nothing was tried.
  pure val DECLINED = "declined"
  /// An effect failed first, and the host declined the last try.
  pure val MIXED = "mixed"
  /// The last try's deadline passed before it started, whatever the ones before met.
  pure val EXPIRED = "expired"
  /// The host does not hold the launch's config, which was issued in this session, so only a
  /// fault of mayfly explains it, or in an earlier one, whose end emptied the host's store.
  pure val UNHELD = "unheld"
  pure val ORPHANED = "orphaned"
  pure val IN_QUARANTINE = "inQuarantine"
  /// Its VM was seen stopped while its verification stood unanswered.
  pure val UNVERIFIED = "unverified"

  type Event = { kind: str, by: str, at: int }

  // The attempt's phases, as far as the world's guards need them.
  pure val PREPARING = "preparing"
  pure val SERVING = "serving"
  pure val ENDING = "ending"
  pure val HELD = "held"
  pure val GONE = "gone"

  type Attempt = {
    digest: int, phase: str, log: List[Event],
    // a job of its runner is known to the registration
    consumed: bool,
    // the reason of the retirement asked and not answered: "" or one of ASKS
    asked: str,
    exited: bool,
    // its launch's outcome is unknown, and stays so whatever is read later
    unsure: bool,
    // its verification was asked, and nobody answered it yet
    unverified: bool,
    // the checkpoint of the policy on this stream: events handled
    done: int,
  }

  type Failure = { attempt: int, at: int }
  type Breaker = { failures: Set[Failure], tripped: bool }

  type Ghost = {
    // the attempts that did fail, by the world's own account, and when
    truth: Set[Failure],
    // which event of its stream is each attempt's failure, or -1, and when it was first read
    which: int -> int,
    read: int -> int,
    // when the pool counted each attempt, or -1
    countedAt: int -> int,
    // how many times the pool recorded each attempt, for ever (resets included)
    counted: int -> int,
    // the failures that tripped each breaker now tripped
    by: int -> Set[Failure],
    // an event was handled after a later one of another stream
    disordered: bool,
    newest: int,
    reset: bool,
  }

  var now: int
  var attempts: int -> Attempt
  var breakers: int -> Breaker
  /// The commands the pool answered, by (attempt, event): `CountAttemptFailure`'s id is derived
  /// from the event, so a redelivery is answered by its receipt.
  var receipts: Set[(int, int)]
  var g: Ghost

  // ---- the policy ---------------------------------------------------------------------------

  /// The rules the policy may decide by: `RULE` is P15's, the others are negative controls.
  pure val RULE = "rule"
  /// Takes any `vm_stopped` end of an attempt with an exit in its folded state.
  pure val FOLDED = "folded"
  /// Does not ask the registration for a job.
  pure val NO_JOB_CHECK = "noJobCheck"
  /// Counts each failure of an attempt, not its first.
  pure val EVERY = "every"
  /// Counts a stage the host declined to try.
  pure val DECLINED_COUNTS = "declinedCounts"
  /// Counts a budget of which any try failed, whatever the last one was.
  pure val ANY_TRY = "anyTry"
  /// Counts no launch.
  pure val NO_LAUNCH = "noLaunch"
  /// Counts a launch the host declined to try.
  pure val DECLINED_LAUNCH = "declinedLaunch"
  /// Counts a try that expired before it started, as if it had failed.
  pure val EXPIRY_COUNTS = "expiryCounts"
  /// Counts any launch whose config was not held, whichever session it was issued in.
  pure val ANY_UNHELD = "anyUnheld"
  /// Counts none of them.
  pure val NO_UNHELD = "noUnheld"
  /// Counts no launch of unknown outcome.
  pure val NO_UNKNOWN = "noUnknown"
  /// Counts no launch that nobody answered.
  pure val NO_UNANSWERED = "noUnanswered"
  /// Counts no VM seen stopped while its verification stood unanswered.
  pure val NO_UNVERIFIED = "noUnverified"
  /// Counts each of them, a restart in between or not.
  pure val ANY_UNVERIFIED = "anyUnverified"
  /// Counts no verification given up.
  pure val NO_GIVING_UP = "noGivingUp"
  /// Counts any attempt whose config is presumed leaked, its launch answered or not.
  pure val ANY_LEAK = "anyLeak"
  /// Counts a quarantined VM that vanished.
  pure val HELD_VANISH = "heldVanish"
  /// Counts a failure however old it is when it is read.
  pure val ANY_AGE = "anyAge"

  pure def exitedBefore(log: List[Event], i: int): bool =
    log.indices().exists(e => e < i and log[e].kind == EXITED)

  /// The last retirement asked before event `i`, or -1.
  pure def lastAsked(log: List[Event], i: int): int =
    log.indices().filter(r => r < i and ASKS.contains(log[r].kind))
      .fold(-1, (m, r) => if (r > m) r else m)

  /// Whether a verification ran out of time before event `i` in the session `i` belongs to.
  pure def ranOutBefore(log: List[Event], i: int): bool = log.indices().exists(e => and {
    e < i,
    log[e].kind == VERIFY_UNANSWERED,
    not(log.indices().exists(r => e < r and r < i and log[r].kind == VERIFY_CUT_OFF)),
  })

  /// Whether event `i` is a pool failure by itself. An unbound exit is told from the other
  /// `vm_stopped` ends by order: the exit comes before the last retirement asked.
  pure def isFailure(rule: str, log: List[Event], consumed: bool, i: int): bool = or {
    log[i].kind == REJECTED,
    log[i].kind == STAGE_FAILED and or {
      log[i].by == TRIED,
      rule == DECLINED_COUNTS,
      rule == ANY_TRY and log[i].by == MIXED,
      rule == EXPIRY_COUNTS and log[i].by == EXPIRED,
    },
    log[i].kind == LAUNCH_REFUSED and rule != NO_LAUNCH and or {
      log[i].by == TRIED,
      log[i].by == UNHELD and rule != NO_UNHELD,
      rule == DECLINED_LAUNCH,
      rule == ANY_UNHELD and log[i].by == ORPHANED,
    },
    log[i].kind == VANISHED and (log[i].by != IN_QUARANTINE or rule == HELD_VANISH),
    and {
      log[i].kind == RETIRED_STOPPED,
      if (rule == FOLDED) exitedBefore(log, i) else exitedBefore(log, lastAsked(log, i)),
      rule == NO_JOB_CHECK or not(consumed),
    },
    // the guest let a question run out and its VM stopped: a guest that hangs and shuts itself down.
    // Not after a restart, which may have stopped the VM and explains the silence
    and {
      log[i].kind == RETIRED_STOPPED,
      log[i].by == UNVERIFIED,
      rule != NO_UNVERIFIED,
      rule == ANY_UNVERIFIED or ranOutBefore(log, i),
    },
    log[i].kind == GIVEN_UP and rule != NO_GIVING_UP,
    // a launch of unknown outcome that served no job, once its runner is removed: treated like an
    // unbound exit. The launch stays unknown; what counts is that no job ran.
    and {
      log[i].kind == RETIRED_LEAKED,
      rule != NO_UNKNOWN,
      rule == ANY_LEAK or log.indices().exists(e => e < i and or {
        log[e].kind == LAUNCH_UNKNOWN,
        rule != NO_UNANSWERED and log[e].kind == LAUNCH_UNANSWERED,
      }),
      rule == NO_JOB_CHECK or not(consumed),
    },
  }

  /// Whether event `i` counts: the attempt's first failure, and no later one. One attempt is one
  /// failure whatever follows, and the pool's own check (once per attempt) forgets at a reset.
  pure def failureAt(rule: str, log: List[Event], consumed: bool, i: int): bool =
    isFailure(rule, log, consumed, i) and (rule == EVERY
      or not(log.indices().exists(e => e < i and isFailure(rule, log, consumed, e))))

  /// Whether a failure at `at` is read too late at `t` to count: more than a window after it.
  pure def tooOld(at: int, t: int): bool = t - at > WINDOW

  /// The window's end: the newest failure known, since streams are not delivered in time order.
  pure def newestOf(fs: Set[Failure], at: int): int =
    fs.fold(at, (m, f) => if (f.at > m) f.at else m)

  /// `CountAttemptFailure` on the pool: once per attempt while closed; the failures kept are
  /// those within the window of the newest, and `N` of them trip.
  pure def countOn(b: Breaker, f: Failure): Breaker =
    if (b.tripped or b.failures.exists(k => k.attempt == f.attempt)) b
    else {
      val known = b.failures.union(Set(f))
      val end = newestOf(b.failures, f.at)
      val kept = known.filter(k => end - k.at < WINDOW)
      { failures: kept, tripped: kept.size() >= N }
    }

  /// The same, reading the window from the failure being counted, as if time order were given.
  pure def countFromArrival(b: Breaker, f: Failure): Breaker =
    if (b.tripped or b.failures.exists(k => k.attempt == f.attempt)) b
    else {
      val kept = b.failures.filter(k => f.at - k.at < WINDOW).union(Set(f))
      { failures: kept, tripped: kept.size() >= N }
    }

  // ---- the world ----------------------------------------------------------------------------

  action initWith(digests: int -> int): bool = all {
    now' = 0,
    attempts' = ATTEMPTS.mapBy(a => {
      digest: digests.get(a), phase: PREPARING, log: [], consumed: false, asked: "",
      exited: false, unsure: false, unverified: false, done: 0,
    }),
    breakers' = DIGESTS.mapBy(_ => { failures: Set(), tripped: false }),
    receipts' = Set(),
    g' = {
      truth: Set(), which: ATTEMPTS.mapBy(_ => -1), read: ATTEMPTS.mapBy(_ => -1), countedAt: ATTEMPTS.mapBy(_ => -1), counted: ATTEMPTS.mapBy(_ => 0), by: DIGESTS.mapBy(_ => Set()),
      disordered: false, newest: 0, reset: false,
    },
  }

  action init = {
    nondet other = DIGESTS.oneOf()
    initWith(ATTEMPTS.mapBy(a => if (a == 3) other else 1))
  }

  action tick = all {
    now < MAX_NOW,
    now' = now + 1,
    attempts' = attempts, breakers' = breakers, receipts' = receipts, g' = g,
  }

  /// Attempt `a` becomes `x` with `kind` recorded now; `failed` when it is a pool failure.
  action record(a: int, x: Attempt, kind: str, failed: bool): bool =
    recordBy(a, x, kind, PLAIN, failed)

  /// The same, with what the stream says of it.
  action recordBy(a: int, x: Attempt, kind: str, by: str, failed: bool): bool = all {
    attempts' = attempts.set(a, { ...x, log: x.log.append({ kind: kind, by: by, at: now }) }),
    g' = { ...g, truth:
      if (failed and not(g.truth.exists(f => f.attempt == a)))
        g.truth.union(Set({ attempt: a, at: now }))
      else g.truth,
      which: if (failed and g.which.get(a) < 0) g.which.set(a, x.log.length()) else g.which },
    now' = now, breakers' = breakers, receipts' = receipts,
  }

  /// The attempt is prepared, activated and its runner listens.
  action serves(a: int): bool = all {
    attempts.get(a).phase == PREPARING,
    attempts' = attempts.setBy(a, x => { ...x, phase: SERVING, unverified: false }),
    now' = now, breakers' = breakers, receipts' = receipts, g' = g,
  }

  /// A stage fails with its budget spent, its last try an effect that failed.
  action stageFails(a: int): bool = {
    val x = attempts.get(a)
    all { x.phase == PREPARING, recordBy(a, { ...x, phase: ENDING }, STAGE_FAILED, TRIED, true) }
  }

  /// The host declines the last try of a stage's budget: every one (`DECLINED`), or after one
  /// that failed (`MIXED`), or finds its deadline passed before it starts (`EXPIRED`). The image
  /// is not at fault.
  action hostDeclines(a: int, by: str): bool = {
    val x = attempts.get(a)
    all { x.phase == PREPARING, recordBy(a, { ...x, phase: ENDING }, STAGE_FAILED, by, false) }
  }

  /// A verification is asked and its time runs out (CP-17), as the stream knows it: its timeout is
  /// recorded, or another one is asked after it, which is never done before. The first in a session is
  /// the one that matters, so the model has no more. Any other stimulus of a preparing attempt is its
  /// late answer, or what follows one.
  action verifyTimesOut(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == PREPARING,
      not(ranOutBefore(x.log, x.log.length())),
      record(a, { ...x, unverified: true }, VERIFY_UNANSWERED, false),
    }
  }

  /// mayfly, or the whole Mac, restarts while a verification waits or stands unanswered: once for an
  /// attempt, as a second restart does what the first did.
  action verifyCutOff(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == PREPARING,
      not(x.log.indices().exists(e => x.log[e].kind == VERIFY_CUT_OFF)),
      record(a, { ...x, unverified: true }, VERIFY_CUT_OFF, false),
    }
  }

  /// The guest answered none of the questions and is given up (owner, 2026-12-25), which is one
  /// failure. How many questions that takes is `formal/lifecycle.qnt`'s.
  action givesUp(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == PREPARING, x.unverified,
      record(a, { ...x, phase: ENDING }, GIVEN_UP, true),
    }
  }

  /// The runner's launch is tried and fails: it is not tried again.
  action launchFails(a: int): bool = {
    val x = attempts.get(a)
    all { x.phase == PREPARING, recordBy(a, { ...x, phase: ENDING }, LAUNCH_REFUSED, TRIED, true) }
  }

  /// The host declines to try the launch.
  action launchDeclined(a: int): bool = {
    val x = attempts.get(a)
    all { x.phase == PREPARING, recordBy(a, { ...x, phase: ENDING }, LAUNCH_REFUSED, DECLINED, false) }
  }

  /// The host holds no config for a launch issued and sent in one session: mayfly lost it, and
  /// would lose the next one too.
  action launchUnheld(a: int): bool = {
    val x = attempts.get(a)
    all { x.phase == PREPARING, recordBy(a, { ...x, phase: ENDING }, LAUNCH_REFUSED, UNHELD, true) }
  }

  /// A launch issued in one session is sent in the next, whose host never got the config: a
  /// restart or a lost link explains it, and each needs a session of its own.
  action launchOrphaned(a: int): bool = {
    val x = attempts.get(a)
    all { x.phase == PREPARING, recordBy(a, { ...x, phase: ENDING }, LAUNCH_REFUSED, ORPHANED, false) }
  }

  /// The launch is sent and answered unknown: it failed or timed out after the config was written.
  /// A runner may be up, so a job or an exit may still be read.
  action launchUnknown(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == PREPARING,
      record(a, { ...x, phase: SERVING, unsure: true }, LAUNCH_UNKNOWN, false),
    }
  }

  /// Nothing answers the launch by its deadline (CP-17). It counts like one answered unknown (the
  /// owner's rule 5 of 2026-12-23), but it stays pending, so its VM seen stopped retires nothing.
  action launchUnanswered(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == PREPARING,
      record(a, { ...x, phase: SERVING, unsure: true }, LAUNCH_UNANSWERED, false),
    }
  }

  /// A restart cuts the launch off before its answer: the same to the policy ("a launch that was cut
  /// off or timed out counts too"), and a step of its own only for the driver, which restarts.
  action launchCutOff(a: int): bool = launchUnanswered(a)

  /// The attempt is quarantined for a reason that is no failure of its image. P15 reads the
  /// phase, not the event, so the log does not hold it.
  action quarantines(a: int): bool = all {
    Set(PREPARING, SERVING, ENDING).contains(attempts.get(a).phase),
    attempts' = attempts.setBy(a, x => { ...x, phase: HELD, asked: "" }),
    now' = now, breakers' = breakers, receipts' = receipts, g' = g,
  }

  /// The guest fails its challenge: rejected and quarantined.
  action guestRejected(a: int): bool = {
    val x = attempts.get(a)
    all { x.phase == PREPARING, record(a, { ...x, phase: HELD }, REJECTED, true) }
  }

  /// A VM mayfly did not delete is absent from a complete listing, in any phase before its end.
  /// While it is quarantined that is no failure: an operator may have removed it by hand.
  action vmVanishes(a: int): bool = {
    val x = attempts.get(a)
    val by = if (x.phase == HELD) IN_QUARANTINE else PLAIN
    all {
      x.phase != GONE,
      recordBy(a, { ...x, phase: GONE, asked: "" }, VANISHED, by, x.phase != HELD),
    }
  }

  /// `RunnerExited`: read while the attempt serves, a retirement waiting or not.
  action runnerExits(a: int): bool = {
    val x = attempts.get(a)
    all { x.phase == SERVING, not(x.exited), record(a, { ...x, exited: true }, EXITED, false) }
  }

  /// A job of the runner is read, any time before the registration is settled: before the exit,
  /// late within P12's grace, or while a retirement waits.
  action jobRead(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == SERVING, not(x.consumed),
      attempts' = attempts.set(a, { ...x, consumed: true }),
      now' = now, breakers' = breakers, receipts' = receipts, g' = g,
    }
  }

  /// P12's grace ran out on an exited runner with nothing asked, and its probe did not say busy:
  /// `vm_stopped` when no job is known, another reason when one is.
  action graceOver(a: int): bool = {
    val x = attempts.get(a)
    val asked = if (x.consumed) ASKED_OTHER else ASKED_STOPPED
    all {
      x.phase == SERVING, x.exited, not(x.unsure), x.asked == "",
      record(a, { ...x, asked: asked }, asked, false),
    }
  }

  /// A drain, a surplus or a moved pin asks for the retirement, the runner exited or not.
  action drainAsks(a: int): bool = {
    val x = attempts.get(a)
    all { x.phase == SERVING, x.asked == "", record(a, { ...x, asked: ASKED_OTHER }, ASKED_OTHER, false) }
  }

  /// Recovery finds the VM of a listening attempt stopped: it asks before any exit is read, and
  /// an exit may still be read while the request waits.
  action recoveryAsks(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == SERVING, not(x.exited), not(x.unsure), x.asked == "",
      record(a, { ...x, asked: ASKED_STOPPED }, ASKED_STOPPED, false),
    }
  }

  /// The config is presumed leaked (P13): the launch's outcome is unknown, or a restart orphaned
  /// the handle of a launch that is answered all the same, which is no failure.
  action leakAsks(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == SERVING, x.asked == "",
      record(a, { ...x, asked: ASKED_LEAKED }, ASKED_LEAKED, false),
    }
  }

  /// GitHub said busy: the request is withdrawn.
  action withdraws(a: int): bool = {
    val x = attempts.get(a)
    all {
      x.phase == SERVING, x.asked != "", x.consumed,
      attempts' = attempts.set(a, { ...x, asked: "" }),
      now' = now, breakers' = breakers, receipts' = receipts, g' = g,
    }
  }

  /// The runner is deregistered and the retirement confirmed. It is a pool failure when the
  /// request was the grace's (the exit came first), or presumed the config of a launch of unknown
  /// outcome leaked, and still no job is known. The removal settles the registration: a job read
  /// later is refused, so what is known here is final.
  action retires(a: int): bool = {
    val x = attempts.get(a)
    val stopped = x.asked == ASKED_STOPPED
    val leaked = x.asked == ASKED_LEAKED
    val graces = exitedBefore(x.log, lastAsked(x.log, x.log.length()))
    all {
      x.phase == SERVING, x.asked != "",
      record(a, { ...x, phase: ENDING, asked: "" },
        if (stopped) RETIRED_STOPPED else if (leaked) RETIRED_LEAKED else RETIRED_OTHER,
        ((stopped and graces) or (leaked and x.unsure)) and not(x.consumed)),
    }
  }

  /// The provider reports the VM of a runner that never exited stopped: retired at once. Not one whose
  /// launch nobody answered: that is only recorded, since GitHub may still hold a runner of it, and its
  /// attempt retires on the removal like any presumed leak (CP-17). One seen stopped while its
  /// verification stands unanswered retires too, and is a failure when a question ran out of time in
  /// this session: a hung guest that shut itself down. An operator's `tart stop` looks the same and
  /// is one failure as well; a restart of the Mac is none.
  action vmSeenStopped(a: int): bool = {
    val x = attempts.get(a)
    all {
      or {
        x.phase == PREPARING and x.unverified,
        x.phase == SERVING and not(x.exited) and x.asked == "" and not(x.consumed),
      },
      if (x.phase == PREPARING) recordBy(a, { ...x, phase: ENDING }, RETIRED_STOPPED, UNVERIFIED,
        ranOutBefore(x.log, x.log.length()))
      else if (x.log.indices().exists(e => x.log[e].kind == LAUNCH_UNANSWERED)) all {
        attempts' = attempts, breakers' = breakers, receipts' = receipts, g' = g, now' = now,
      } else record(a, { ...x, phase: ENDING }, RETIRED_STOPPED, false),
    }
  }

  // ---- the consumer -------------------------------------------------------------------------

  /// The next event of `a` handled by `rule`, counted as `count` counts; `acked` moves the
  /// checkpoint, and an unacked one is delivered again.
  action deliverBy(a: int, rule: str, arrival: bool, acked: bool): bool = {
    val x = attempts.get(a)
    val i = x.done
    all {
      i < x.log.length(),
      val counts = failureAt(rule, x.log, x.consumed, i)
      // the receipt is bound to the event: the first reading decides, a later one repeats it
      val old = rule != ANY_AGE and tooOld(x.log[i].at, now)
      val fresh = counts and not(old) and not(receipts.contains((a, i)))
      val f = { attempt: a, at: x.log[i].at }
      val b = breakers.get(x.digest)
      val after = if (not(fresh)) b else if (arrival) countFromArrival(b, f) else countOn(b, f)
      all {
        breakers' = breakers.set(x.digest, after),
        receipts' = if (counts) receipts.union(Set((a, i))) else receipts,
        attempts' = attempts.set(a, if (acked) { ...x, done: i + 1 } else x),
        val grew = after.failures.contains(f) and not(b.failures.contains(f))
        g' = { ...g,
          read: if (i == g.which.get(a) and g.read.get(a) < 0) g.read.set(a, now) else g.read,
          countedAt: if (grew) g.countedAt.set(a, now) else g.countedAt,
          counted: if (grew) g.counted.setBy(a, n => n + 1) else g.counted,
          by: if (after.tripped and not(b.tripped)) g.by.set(x.digest, after.failures) else g.by,
          disordered: g.disordered or (fresh and f.at < g.newest),
          newest: if (fresh and f.at > g.newest) f.at else g.newest },
        now' = now,
      },
    }
  }

  action deliver(a: int): bool = deliverBy(a, RULE, false, true)
  action deliverUnacked(a: int): bool = deliverBy(a, RULE, false, false)

  /// `mayfly pool reset-breaker`: only an operator closes a tripped breaker.
  action operatorResets(d: int): bool = all {
    breakers.get(d).tripped,
    breakers' = breakers.set(d, { failures: Set(), tripped: false }),
    g' = { ...g, by: g.by.set(d, Set()), reset: true },
    now' = now, attempts' = attempts, receipts' = receipts,
  }

  action step = {
    nondet a = ATTEMPTS.oneOf()
    nondet d = DIGESTS.oneOf()
    nondet by = Set(DECLINED, MIXED, EXPIRED).oneOf()
    any {
      tick,
      serves(a),
      stageFails(a),
      hostDeclines(a, by),
      verifyTimesOut(a),
      verifyCutOff(a),
      givesUp(a),
      launchFails(a),
      launchDeclined(a),
      launchUnheld(a),
      launchOrphaned(a),
      launchUnknown(a),
      launchUnanswered(a),
      launchCutOff(a),
      quarantines(a),
      guestRejected(a),
      vmVanishes(a),
      runnerExits(a),
      jobRead(a),
      graceOver(a),
      drainAsks(a),
      recoveryAsks(a),
      leakAsks(a),
      withdraws(a),
      retires(a),
      vmSeenStopped(a),
      deliver(a),
      deliverUnacked(a),
      operatorResets(d),
    }
  }

  /// The biased relation of verification §6: one attempt's serving life, so that the bounded
  /// verification reaches an unbound exit counted, seven steps from its start, and a launch of
  /// unknown outcome counted, six from it, which `step`'s width puts out of its reach.
  action exitStep = {
    nondet a = Set(1).oneOf()
    any {
      tick,
      serves(a),
      verifyTimesOut(a),
      verifyCutOff(a),
      givesUp(a),
      launchUnknown(a),
      launchUnanswered(a),
      launchCutOff(a),
      vmVanishes(a),
      runnerExits(a),
      jobRead(a),
      graceOver(a),
      drainAsks(a),
      recoveryAsks(a),
      leakAsks(a),
      withdraws(a),
      retires(a),
      vmSeenStopped(a),
      deliver(a),
      deliverUnacked(a),
    }
  }

  // ---- invariants ---------------------------------------------------------------------------

  /// countedAtMostOnce: an attempt is one failure at most, whatever is delivered again, whatever
  /// it goes through afterwards and whether an operator reset the breaker in between.
  val countedAtMostOnce = ATTEMPTS.forall(a => g.counted.get(a) <= 1)

  /// onlyPoolFailuresCount: only an attempt that failed is counted: never a job read within the
  /// grace, a drain's retirement, a VM seen stopped, unless its guest let a question run out in the
  /// same session, or recovery's retirement of one, a stage or a
  /// launch the host declined or whose deadline passed first, a launch whose config an earlier
  /// session took with it, a launch of unknown outcome with a job known, a leaked config whose
  /// launch was answered or cut off by a restart, or a quarantined VM that vanished.
  val onlyPoolFailuresCount = ATTEMPTS.forall(a =>
    g.counted.get(a) > 0 implies g.truth.exists(f => f.attempt == a))

  /// noOldFailureCounts (owner, 2026-12-23): a failure is counted at most a window after it
  /// happened, whenever the policy comes to read it.
  val noOldFailureCounts = ATTEMPTS.forall(a =>
    g.truth.forall(f => f.attempt == a and g.countedAt.get(a) >= 0
      implies g.countedAt.get(a) - f.at <= WINDOW))

  /// tripsOnlyInsideOneWindow (I27): a breaker trips on `N` failures of its digest, every two of
  /// them less than a window apart, in whatever order they were delivered.
  val tripsOnlyInsideOneWindow = DIGESTS.forall(d => breakers.get(d).tripped implies {
    val fs = g.by.get(d)
    and {
      fs.size() >= N,
      fs.subseteq(g.truth),
      fs.forall(f => attempts.get(f.attempt).digest == d),
      fs.forall(f => fs.forall(h => f.at - h.at < WINDOW)),
    }
  })

  /// The failures of digest `d`, by the world's account.
  def failuresOf(d: int): Set[Failure] = g.truth.filter(f => attempts.get(f.attempt).digest == d)

  /// everyWindowTrips: once every event is handled, `N` failures of a digest inside one window
  /// have tripped its breaker, unless an operator reset it. A failure first read more than a
  /// window after it happened is not one of them (owner, 2026-12-23). Failures handled out of order may
  /// miss a window only when a failure more than a window newer was handled first.
  val everyWindowTrips = DIGESTS.forall(d => {
    val fs = failuresOf(d).filter(f => not(tooOld(f.at, g.read.get(f.attempt))))
    and {
      ATTEMPTS.forall(a => attempts.get(a).done == attempts.get(a).log.length()),
      not(g.reset),
      fs.exists(end => fs.filter(f => f.at <= end.at and end.at - f.at < WINDOW).size() >= N),
      not(g.disordered) or fs.forall(f => fs.forall(h => f.at - h.at < WINDOW)),
    } implies breakers.get(d).tripped
  })

  /// breakerBounded (I27): the failures kept never exceed the threshold.
  val breakerBounded = DIGESTS.forall(d => and {
    breakers.get(d).failures.size() <= N,
    breakers.get(d).tripped iff breakers.get(d).failures.size() >= N,
  })

  val allInvariants = and {
    countedAtMostOnce,
    onlyPoolFailuresCount,
    noOldFailureCounts,
    tripsOnlyInsideOneWindow,
    everyWindowTrips,
    breakerBounded,
  }

  // ---- scenarios ----------------------------------------------------------------------------

  /// Every attempt runs image 1.
  action oneImage = initWith(ATTEMPTS.mapBy(_ => 1))

  /// An unbound exit: the runner exits, the grace passes, the retirement is confirmed.
  action unboundExit(a: int): bool =
    serves(a).then(runnerExits(a)).then(graceOver(a)).then(retires(a))
  action deliver3(a: int): bool = deliver(a).then(deliver(a)).then(deliver(a))

  run twoVanishesTripTest = {
    oneImage.then(vmVanishes(1)).then(serves(2)).then(tick).then(vmVanishes(2))
      .then(deliver(1)).expect(not(breakers.get(1).tripped))
      .then(deliver(2)).expect(breakers.get(1).tripped and allInvariants)
  }

  run unboundExitsTripTest = {
    oneImage.then(unboundExit(1)).then(unboundExit(2))
      .then(deliver3(1)).then(deliver3(2))
      .expect(breakers.get(1).tripped and allInvariants)
  }

  // the CP-06 card's cases that must not count, and recovery's own
  run aJobReadWithinTheGraceDoesNotCountTest = {
    oneImage.then(serves(1)).then(runnerExits(1)).then(jobRead(1)).then(graceOver(1))
      .then(retires(1)).then(deliver3(1))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  run aDrainOfAnExitedRunnerDoesNotCountTest = {
    oneImage.then(serves(1)).then(runnerExits(1)).then(drainAsks(1)).then(retires(1))
      .then(deliver3(1))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  run aVmSeenStoppedDoesNotCountTest = {
    oneImage.then(serves(1)).then(vmSeenStopped(1)).then(deliver(1))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  // the stop is only recorded: the attempt goes on serving until GitHub removed its runner, and then
  // counts once. `unansweredLaunchesTrip` and `cutOffLaunchesTrip` replay it against the code
  run anUnansweredLaunchIsNotRetiredByItsStoppedVmTest = {
    oneImage.then(launchUnanswered(1)).then(vmSeenStopped(1))
      .expect(attempts.get(1).phase == SERVING and attempts.get(1).log.length() == 1)
      .then(leakAsks(1)).then(retires(1)).then(deliver3(1))
      .expect(attempts.get(1).log[2].kind == RETIRED_LEAKED and g.counted.get(1) == 1
        and allInvariants)
  }

  run aCutOffLaunchIsNotRetiredByItsStoppedVmTest = {
    oneImage.then(launchCutOff(1)).then(vmSeenStopped(1))
      .expect(attempts.get(1).phase == SERVING and attempts.get(1).log.length() == 1)
      .then(leakAsks(1)).then(retires(1)).then(deliver3(1))
      .expect(attempts.get(1).log[2].kind == RETIRED_LEAKED and g.counted.get(1) == 1
        and allInvariants)
  }

  run anExitReadWhileRecoverysRequestWaitsDoesNotCountTest = {
    oneImage.then(serves(1)).then(recoveryAsks(1)).then(runnerExits(1)).then(retires(1))
      .then(deliver3(1))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  // the owner's four cases of 2026-12-23, each beside one that still counts
  run onlyTheLastTryDecidesTest = {
    oneImage.then(hostDeclines(1, DECLINED)).then(hostDeclines(2, MIXED)).then(stageFails(3))
      .then(deliver(1)).then(deliver(2)).then(deliver(3))
      .expect(breakers.get(1).failures == Set({ attempt: 3, at: 0 }) and allInvariants)
  }

  run onlyALaunchThatWasTriedCountsTest = {
    oneImage.then(launchDeclined(1)).then(deliver(1)).expect(breakers.get(1).failures == Set())
      .then(launchFails(2)).then(launchFails(3)).then(deliver(2)).then(deliver(3))
      .expect(breakers.get(1).tripped and allInvariants)
  }

  // CP-23: what was never tried does not count, and a config lost in its own session does
  run aTryThatExpiredDoesNotCountTest = {
    oneImage.then(hostDeclines(1, EXPIRED)).then(hostDeclines(2, EXPIRED)).then(stageFails(3))
      .then(deliver(1)).then(deliver(2)).then(deliver(3))
      .expect(breakers.get(1).failures == Set({ attempt: 3, at: 0 }) and allInvariants)
  }

  run onlyAConfigLostInItsOwnSessionCountsTest = {
    oneImage.then(launchOrphaned(1)).then(deliver(1)).expect(breakers.get(1).failures == Set())
      .then(launchUnheld(2)).then(launchUnheld(3)).then(deliver(2)).then(deliver(3))
      .expect(breakers.get(1).tripped and allInvariants)
  }

  // the owner's fifth case: a launch of unknown outcome that served no job
  action unknownLaunch(a: int): bool = launchUnknown(a).then(leakAsks(a)).then(retires(a))

  run unknownLaunchesThatServedNoJobTripTest = {
    oneImage.then(unknownLaunch(1)).then(unknownLaunch(2))
      .then(deliver3(1)).expect(breakers.get(1).failures == Set({ attempt: 1, at: 0 }))
      .then(deliver3(2)).expect(breakers.get(1).tripped and allInvariants)
  }

  run anUnknownLaunchWithAJobKnownDoesNotCountTest = {
    oneImage.then(launchUnknown(1)).then(leakAsks(1)).then(jobRead(1)).then(retires(1))
      .then(deliver3(1))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  // CP-17: a restart cut the launch off, whether its runner is seen exiting or not
  run launchesCutOffByARestartTripTest = {
    oneImage.then(launchCutOff(1)).then(leakAsks(1)).then(retires(1)).then(deliver3(1))
      .expect(breakers.get(1).failures == Set({ attempt: 1, at: 0 }))
      .then(launchCutOff(2)).then(leakAsks(2)).then(runnerExits(2)).then(retires(2))
      .then(deliver3(2)).then(deliver(2))
      .expect(breakers.get(1).tripped and allInvariants)
  }

  run aLaunchCutOffWithAJobKnownDoesNotCountTest = {
    oneImage.then(launchCutOff(1)).then(leakAsks(1)).then(jobRead(1)).then(retires(1))
      .then(deliver3(1))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  run anAnsweredLaunchWhoseConfigLeakedDoesNotCountTest = {
    oneImage.then(serves(1)).then(leakAsks(1)).then(retires(1)).then(deliver(1)).then(deliver(1))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  // the count is final and single: delivered again, and the VM gone during its cleanup
  run anUnknownLaunchCountsOnceTest = {
    oneImage.then(unknownLaunch(1)).then(deliver(1)).then(deliver(1)).then(deliverUnacked(1))
      .then(vmVanishes(1)).then(deliver(1)).then(deliver(1))
      .expect(g.counted.get(1) == 1 and not(breakers.get(1).tripped) and allInvariants)
  }

  run aQuarantinedVmThatVanishesDoesNotCountTest = {
    oneImage.then(quarantines(1)).then(vmVanishes(1)).then(serves(2)).then(quarantines(2))
      .then(vmVanishes(2)).then(vmVanishes(3))
      .then(deliver(1)).then(deliver(2)).then(deliver(3))
      .expect(breakers.get(1).failures == Set({ attempt: 3, at: 0 }) and allInvariants)
  }

  // failures of before a long stop, read together after it, and then a fresh burst
  run failuresReadTooLateDoNotTripTest = {
    oneImage.then(stageFails(1)).then(vmVanishes(2)).then(tick).then(tick).then(tick)
      .then(deliver(1)).then(deliver(2))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  run aFailureAWindowOldStillCountsTest = {
    oneImage.then(stageFails(1)).then(launchFails(2)).then(tick).then(tick)
      .then(deliver(1)).then(deliver(2))
      .expect(breakers.get(1).tripped and allInvariants)
  }

  // a count is not undone, nor repeated, when it is delivered again once it is old
  run aCountedFailureStandsWhenItIsReadAgainLateTest = {
    oneImage.then(stageFails(1)).then(deliverUnacked(1)).then(tick).then(tick).then(tick)
      .then(deliver(1))
      .expect(breakers.get(1).failures.size() == 1 and g.counted.get(1) == 1 and allInvariants)
  }

  // a crash after the count and before the checkpoint: the receipt answers the redelivery, even
  // after an operator reset the breaker
  run redeliveryCountsOnceTest = {
    oneImage.then(stageFails(1)).then(deliverUnacked(1)).then(deliverUnacked(1)).then(deliver(1))
      .expect(g.counted.get(1) == 1 and not(breakers.get(1).tripped))
      .then(guestRejected(2)).then(deliverUnacked(2)).expect(breakers.get(1).tripped)
      .then(operatorResets(1)).then(deliver(2))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  // the guest hangs past its time and its VM stops: a guest that shuts itself down at each boot
  run guestsThatHangAndStopTripTest = {
    oneImage.then(verifyTimesOut(1)).then(vmSeenStopped(1))
      .then(verifyTimesOut(2)).then(vmSeenStopped(2))
      .then(deliver(1)).then(deliver(1)).expect(g.counted.get(1) == 1)
      .then(deliver(2)).then(deliver(2))
      .expect(breakers.get(1).tripped and allInvariants)
  }

  // the Mac restarts: its VMs are seen stopped, whatever their guests had left unanswered
  run aRestartThatStopsTheVmsDoesNotCountTest = {
    oneImage.then(verifyCutOff(1)).then(vmSeenStopped(1))
      .then(verifyTimesOut(2)).then(verifyCutOff(2)).then(vmSeenStopped(2))
      .then(deliver(1)).then(deliver(1))
      .then(deliver(2)).then(deliver(2)).then(deliver(2))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  // asked again after the restart, the guest hangs again before its VM stops
  run aGuestThatHangsAfterTheRestartCountsTest = {
    oneImage.then(verifyCutOff(1)).then(verifyTimesOut(1)).then(vmSeenStopped(1))
      .then(deliver(1)).then(deliver(1)).then(deliver(1))
      .expect(g.counted.get(1) == 1 and allInvariants)
  }

  // it answered after all: its VM seen stopped later is no failure
  run aGuestThatAnsweredLateDoesNotCountTest = {
    oneImage.then(verifyTimesOut(1)).then(serves(1)).then(vmSeenStopped(1))
      .then(deliver(1)).then(deliver(1))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  // given up, and its VM vanishes while it is cleaned up: one failure, a restart before or not
  run aGuestGivenUpCountsOnceTest = {
    oneImage.then(verifyTimesOut(1)).then(verifyCutOff(1)).then(givesUp(1)).then(vmVanishes(1))
      .then(deliver(1)).then(deliver(1)).then(deliver(1)).then(deliver(1))
      .expect(g.counted.get(1) == 1 and not(breakers.get(1).tripped) and allInvariants)
      .then(verifyTimesOut(2)).then(givesUp(2)).then(deliver(2)).then(deliver(2))
      .expect(breakers.get(1).tripped and allInvariants)
  }

  // a stage failed, its breaker reset, and then the VM vanishes while it is cleaned up: one failure
  run aFailedAttemptThatVanishesLaterCountsOnceTest = {
    oneImage.then(stageFails(1)).then(guestRejected(2)).then(deliver(1)).then(deliver(2))
      .then(operatorResets(1)).then(vmVanishes(1)).then(deliver(1))
      .expect(breakers.get(1).failures == Set() and allInvariants)
  }

  run anotherImageIsUnaffectedTest = {
    initWith(ATTEMPTS.mapBy(a => if (a == 3) 2 else 1))
      .then(stageFails(1)).then(stageFails(3)).then(deliver(1)).then(deliver(3))
      .expect(not(breakers.get(1).tripped) and not(breakers.get(2).tripped) and allInvariants)
  }

  // failures a window apart do not trip, delivered in order or not
  run aWindowApartDoesNotTripTest = {
    oneImage.then(stageFails(1)).then(tick).then(tick).then(stageFails(2))
      .then(deliver(2)).then(deliver(1))
      .expect(not(breakers.get(1).tripped) and allInvariants)
  }

  // negative controls: each is the real relation with one rule of the policy changed
  run foldedExitIsCaughtTest = {
    oneImage.then(serves(1)).then(recoveryAsks(1)).then(runnerExits(1)).then(retires(1))
      .then(deliverBy(1, FOLDED, false, true)).then(deliverBy(1, FOLDED, false, true))
      .then(deliverBy(1, FOLDED, false, true))
      .expect(not(onlyPoolFailuresCount))
  }

  run ignoringTheJobIsCaughtTest = {
    oneImage.then(serves(1)).then(runnerExits(1)).then(graceOver(1)).then(jobRead(1))
      .then(retires(1))
      .then(deliverBy(1, NO_JOB_CHECK, false, true)).then(deliverBy(1, NO_JOB_CHECK, false, true))
      .then(deliverBy(1, NO_JOB_CHECK, false, true))
      .expect(not(onlyPoolFailuresCount))
  }

  run countingEveryFailureIsCaughtTest = {
    oneImage.then(stageFails(1)).then(guestRejected(2)).then(deliver(1)).then(deliver(2))
      .then(operatorResets(1)).then(vmVanishes(1)).then(deliverBy(1, EVERY, false, true))
      .expect(not(countedAtMostOnce))
  }

  run countingWhatTheHostDeclinedIsCaughtTest = {
    oneImage.then(hostDeclines(1, DECLINED)).then(deliverBy(1, DECLINED_COUNTS, false, true))
      .expect(not(onlyPoolFailuresCount))
  }

  run countingAnyTryIsCaughtTest = {
    oneImage.then(hostDeclines(1, MIXED)).then(deliverBy(1, ANY_TRY, false, true))
      .expect(not(onlyPoolFailuresCount))
  }

  run ignoringAFailedLaunchIsCaughtTest = {
    oneImage.then(launchFails(1)).then(launchFails(2))
      .then(deliverBy(1, NO_LAUNCH, false, true)).then(deliverBy(2, NO_LAUNCH, false, true))
      .expect(not(everyWindowTrips))
  }

  run countingADeclinedLaunchIsCaughtTest = {
    oneImage.then(launchDeclined(1)).then(deliverBy(1, DECLINED_LAUNCH, false, true))
      .expect(not(onlyPoolFailuresCount))
  }

  run countingAnExpiredTryIsCaughtTest = {
    oneImage.then(hostDeclines(1, EXPIRED)).then(deliverBy(1, EXPIRY_COUNTS, false, true))
      .expect(not(onlyPoolFailuresCount))
  }

  run countingAConfigAnEarlierSessionTookIsCaughtTest = {
    oneImage.then(launchOrphaned(1)).then(deliverBy(1, ANY_UNHELD, false, true))
      .expect(not(onlyPoolFailuresCount))
  }

  run ignoringAConfigLostInItsSessionIsCaughtTest = {
    oneImage.then(launchUnheld(1)).then(launchUnheld(2))
      .then(deliverBy(1, NO_UNHELD, false, true)).then(deliverBy(2, NO_UNHELD, false, true))
      .expect(not(everyWindowTrips))
  }

  action deliver3By(a: int, rule: str): bool =
    deliverBy(a, rule, false, true).then(deliverBy(a, rule, false, true))
      .then(deliverBy(a, rule, false, true))

  run ignoringAnUnknownLaunchIsCaughtTest = {
    oneImage.then(unknownLaunch(1)).then(unknownLaunch(2))
      .then(deliver3By(1, NO_UNKNOWN)).then(deliver3By(2, NO_UNKNOWN))
      .expect(not(everyWindowTrips))
  }

  run countingAnUnknownLaunchThatServedAJobIsCaughtTest = {
    oneImage.then(launchUnknown(1)).then(leakAsks(1)).then(jobRead(1)).then(retires(1))
      .then(deliver3By(1, NO_JOB_CHECK))
      .expect(not(onlyPoolFailuresCount))
  }

  run ignoringAnUnansweredLaunchIsCaughtTest = {
    oneImage.then(launchCutOff(1)).then(leakAsks(1)).then(retires(1))
      .then(launchCutOff(2)).then(leakAsks(2)).then(retires(2))
      .then(deliver3By(1, NO_UNANSWERED)).then(deliver3By(2, NO_UNANSWERED))
      .expect(not(everyWindowTrips))
  }

  run ignoringAHungGuestThatStopsIsCaughtTest = {
    oneImage.then(verifyTimesOut(1)).then(vmSeenStopped(1)).then(verifyTimesOut(2))
      .then(vmSeenStopped(2))
      .then(deliverBy(1, NO_UNVERIFIED, false, true)).then(deliverBy(1, NO_UNVERIFIED, false, true))
      .then(deliverBy(2, NO_UNVERIFIED, false, true)).then(deliverBy(2, NO_UNVERIFIED, false, true))
      .expect(not(everyWindowTrips))
  }

  run countingAStopARestartExplainsIsCaughtTest = {
    oneImage.then(verifyTimesOut(1)).then(verifyCutOff(1)).then(vmSeenStopped(1))
      .then(deliver3By(1, ANY_UNVERIFIED))
      .expect(not(onlyPoolFailuresCount))
  }

  run ignoringAGuestGivenUpIsCaughtTest = {
    oneImage.then(verifyTimesOut(1)).then(givesUp(1)).then(verifyTimesOut(2)).then(givesUp(2))
      .then(deliverBy(1, NO_GIVING_UP, false, true)).then(deliverBy(1, NO_GIVING_UP, false, true))
      .then(deliverBy(2, NO_GIVING_UP, false, true)).then(deliverBy(2, NO_GIVING_UP, false, true))
      .expect(not(everyWindowTrips))
  }

  run countingEveryLeakIsCaughtTest = {
    oneImage.then(serves(1)).then(leakAsks(1)).then(retires(1))
      .then(deliverBy(1, ANY_LEAK, false, true)).then(deliverBy(1, ANY_LEAK, false, true))
      .expect(not(onlyPoolFailuresCount))
  }

  run countingAQuarantinedVmsVanishIsCaughtTest = {
    oneImage.then(quarantines(1)).then(vmVanishes(1)).then(deliverBy(1, HELD_VANISH, false, true))
      .expect(not(onlyPoolFailuresCount))
  }

  run countingAnOldFailureIsCaughtTest = {
    oneImage.then(stageFails(1)).then(tick).then(tick).then(tick)
      .then(deliverBy(1, ANY_AGE, false, true))
      .expect(not(noOldFailureCounts))
  }

  run readingTheWindowFromTheArrivalIsCaughtTest = {
    oneImage.then(stageFails(1)).then(tick).then(tick).then(stageFails(2))
      .then(deliver(2)).then(deliverBy(1, RULE, true, true))
      .expect(not(tripsOnlyInsideOneWindow))
  }
}

/**
 * The regression scripts of the breaker, exported as traces under `formal/traces/regression/`
 * (`main = "breaker_traces"`, `init = "tinit"`; see the manifest) and replayed by
 * `mayfly-conformance`'s `breaker` driver. One step per stimulus.
 */
module breaker_traces {
  import breaker as B

  val allInvariants = B::allInvariants

  var pc: int

  type Stim = { kind: str, a: int }
  pure def s(kind: str, a: int): Stim = { kind: kind, a: a }
  pure def unbound(a: int): List[Stim] =
    [s("serves", a), s("runnerExits", a), s("graceOver", a), s("retires", a)]
  pure def three(a: int): List[Stim] = [s("deliver", a), s("deliver", a), s("deliver", a)]

  pure val UNBOUND_EXITS_TRIP = unbound(1).concat(unbound(2)).concat(three(1)).concat(three(2))
  pure val VANISHES_TRIP_ONCE = [
    s("serves", 2), s("vmVanishes", 1), s("tick", 1), s("vmVanishes", 2), s("deliverUnacked", 1),
    s("deliver", 1), s("deliverUnacked", 2), s("operatorResets", 1), s("deliver", 2),
  ]
  pure val OTHER_ENDS_DO_NOT_COUNT = [
    s("serves", 1), s("runnerExits", 1), s("graceOver", 1), s("jobRead", 1), s("retires", 1),
    s("serves", 2), s("runnerExits", 2), s("drainAsks", 2), s("retires", 2),
    s("serves", 3), s("recoveryAsks", 3), s("runnerExits", 3), s("retires", 3),
  ].concat(three(1)).concat(three(2)).concat(three(3))
  pure val OUT_OF_ORDER_DOES_NOT_TRIP = [
    s("stageFails", 1), s("tick", 1), s("tick", 1), s("guestRejected", 2), s("deliver", 2),
    s("deliver", 1),
  ]

  pure val ONLY_WHAT_FAILED_COUNTS = [
    s("hostDeclined", 1), s("hostMixed", 2), s("quarantines", 3), s("vmVanishes", 3),
    s("deliver", 1), s("deliver", 2), s("deliver", 3),
  ]
  pure val LAUNCHES = [
    s("launchDeclined", 1), s("launchFails", 2), s("launchFails", 3),
    s("deliver", 1), s("deliver", 2), s("deliver", 3),
  ]
  pure val EXPIRED_TRIES = [
    s("hostExpired", 1), s("hostExpired", 2), s("stageFails", 3),
    s("deliver", 1), s("deliver", 2), s("deliver", 3),
  ]
  // the first was taken by an earlier session, the two others trip it
  pure val LOST_CONFIGS = [
    s("launchOrphaned", 1), s("launchUnheld", 2), s("launchUnheld", 3),
    s("deliver", 1), s("deliver", 2), s("deliver", 3),
  ]
  // two trip it; the third served a job
  pure val UNKNOWN_LAUNCHES = [
    s("launchUnknown", 3), s("leakAsks", 3), s("jobRead", 3), s("retires", 3),
    s("launchUnknown", 1), s("leakAsks", 1), s("retires", 1),
    s("launchUnknown", 2), s("runnerExits", 2), s("leakAsks", 2), s("retires", 2),
  ].concat(three(3)).concat(three(1)).concat(three(2))
    .concat([s("deliverUnacked", 2), s("deliver", 2)])
  // CP-17: launches a restart cut off: two trip it, one of them seen exiting; the third served a job.
  // The first one's VM is seen stopped: that retires nothing, only the removal of its runner does
  pure val CUT_OFF_LAUNCHES = [
    s("launchCutOff", 3), s("leakAsks", 3), s("jobRead", 3), s("retires", 3),
    s("launchCutOff", 1), s("vmSeenStopped", 1), s("leakAsks", 1), s("retires", 1),
    s("launchCutOff", 2), s("leakAsks", 2), s("runnerExits", 2), s("retires", 2),
  ].concat(three(3)).concat(three(1)).concat(three(2)).concat([s("deliver", 2)])
  // CP-17: launches never answered by their deadline: the same, one served a job
  pure val UNANSWERED_LAUNCHES = [
    s("launchUnanswered", 3), s("leakAsks", 3), s("jobRead", 3), s("retires", 3),
    s("launchUnanswered", 1), s("vmSeenStopped", 1), s("leakAsks", 1), s("retires", 1),
    s("launchUnanswered", 2), s("leakAsks", 2), s("runnerExits", 2), s("retires", 2),
  ].concat(three(3)).concat(three(1)).concat(three(2)).concat([s("deliver", 2)])
  // CP-17: guests that let a question run out: one after a restart, one before it, which with its
  // stop is no failure, and one given up
  pure val HUNG_GUESTS = [
    s("verifyTimesOut", 3), s("verifyCutOff", 3), s("vmSeenStopped", 3),
    s("verifyCutOff", 1), s("verifyTimesOut", 1), s("vmSeenStopped", 1),
    s("verifyTimesOut", 2), s("givesUp", 2), s("vmVanishes", 2),
  ].concat(three(3)).concat(three(1)).concat(three(2))
  // a restart orphaned the handle of a launch that was answered
  pure val ANSWERED_LEAK = [
    s("serves", 1), s("leakAsks", 1), s("retires", 1), s("deliver", 1), s("deliver", 1),
  ]
  pure val READ_TOO_LATE = [
    s("stageFails", 1), s("deliverUnacked", 1), s("tick", 1), s("stageFails", 2), s("tick", 1),
    s("tick", 1), s("deliver", 1), s("deliver", 2), s("tick", 1), s("vmVanishes", 3),
    s("deliver", 3),
  ]
  pure val OLD_ONES_DO_NOT_TRIP = [
    s("launchFails", 1), s("stageFails", 2), s("tick", 1), s("tick", 1), s("tick", 1),
    s("deliver", 1), s("deliver", 2),
  ]

  action tinit = all { B::oneImage, pc' = 0 }

  action recorded(st: Stim): bool = {
    nondet a = Set(st.a).oneOf()
    nondet d = Set(1).oneOf()
    nondet by = Set(
      if (st.kind == "hostMixed") B::MIXED
      else if (st.kind == "hostExpired") B::EXPIRED else B::DECLINED
    ).oneOf()
    any {
      all { st.kind == "tick", B::tick },
      all { st.kind == "serves", B::serves(a) },
      all { st.kind == "stageFails", B::stageFails(a) },
      all {
        Set("hostDeclined", "hostMixed", "hostExpired").contains(st.kind),
        B::hostDeclines(a, by),
      },
      all { st.kind == "verifyTimesOut", B::verifyTimesOut(a) },
      all { st.kind == "verifyCutOff", B::verifyCutOff(a) },
      all { st.kind == "givesUp", B::givesUp(a) },
      all { st.kind == "launchFails", B::launchFails(a) },
      all { st.kind == "launchDeclined", B::launchDeclined(a) },
      all { st.kind == "launchUnheld", B::launchUnheld(a) },
      all { st.kind == "launchOrphaned", B::launchOrphaned(a) },
      all { st.kind == "launchUnknown", B::launchUnknown(a) },
      all { st.kind == "launchUnanswered", B::launchUnanswered(a) },
      all { st.kind == "launchCutOff", B::launchCutOff(a) },
      all { st.kind == "leakAsks", B::leakAsks(a) },
      all { st.kind == "quarantines", B::quarantines(a) },
      all { st.kind == "guestRejected", B::guestRejected(a) },
      all { st.kind == "vmVanishes", B::vmVanishes(a) },
      all { st.kind == "runnerExits", B::runnerExits(a) },
      all { st.kind == "jobRead", B::jobRead(a) },
      all { st.kind == "graceOver", B::graceOver(a) },
      all { st.kind == "drainAsks", B::drainAsks(a) },
      all { st.kind == "recoveryAsks", B::recoveryAsks(a) },
      all { st.kind == "retires", B::retires(a) },
      all { st.kind == "vmSeenStopped", B::vmSeenStopped(a) },
      all { st.kind == "deliver", B::deliver(a) },
      all { st.kind == "deliverUnacked", B::deliverUnacked(a) },
      all { st.kind == "operatorResets", B::operatorResets(d) },
    }
  }

  action script(L: List[Stim]): bool = all { pc < L.length(), recorded(L[pc]), pc' = pc + 1 }

  action unboundExitsTrip = script(UNBOUND_EXITS_TRIP)
  action vanishesTripOnce = script(VANISHES_TRIP_ONCE)
  action otherEndsDoNotCount = script(OTHER_ENDS_DO_NOT_COUNT)
  action outOfOrderDoesNotTrip = script(OUT_OF_ORDER_DOES_NOT_TRIP)
  action onlyWhatFailedCounts = script(ONLY_WHAT_FAILED_COUNTS)
  action onlyATriedLaunchCounts = script(LAUNCHES)
  action anExpiredTryDoesNotCount = script(EXPIRED_TRIES)
  action configsLostInTheirSessionTrip = script(LOST_CONFIGS)
  action unknownLaunchesTrip = script(UNKNOWN_LAUNCHES)
  action unansweredLaunchesTrip = script(UNANSWERED_LAUNCHES)
  action cutOffLaunchesTrip = script(CUT_OFF_LAUNCHES)
  action hungGuestsTrip = script(HUNG_GUESTS)
  action anAnsweredLeakDoesNotCount = script(ANSWERED_LEAK)
  action aCountStandsWhenReadLate = script(READ_TOO_LATE)
  action oldOnesDoNotTrip = script(OLD_ONES_DO_NOT_TRIP)
}
