// -*- mode: Bluespec; -*-
/**
 * How the control plane asks one host for one image (P17 of `doc/domain-model.md` §7; CP-26): which
 * directive of a placement is due, and when it is issued again after the host declined it. A host that
 * declines says that it began nothing and that nothing is wrong with the image: it has no room, or its
 * answer is of the moment (safe mode, a deadline that was over, a name that something else holds). So
 * the placement keeps what it wants and waits. A host that refuses says that the image or the effect
 * failed: the placement fails.
 *
 * One host, one image, one short dimension. What waits is asked again on a newer capacity report that
 * shows room, one try for each report, or once a delay has passed since the latest decline. Neither
 * alone is enough: an idle host sends no newer report, and a delay alone would leave a host that has
 * room again without its image for minutes. A decline and the pass that reads it are one step, as in
 * `formal/pace.qnt`: the inbox kicks a pass. The delay (1, 2, then every 5 min) is one flag here;
 * how long it is, is `decline_delay`'s.
 *
 * A directive is issued and then sent, and may be held between the two (no session, safe mode). The pin is
 * looked at again right before the sending, and a start drops an eviction that was held, to decide it anew.
 *
 * An outcome that is unknown is settled by an answer that comes late, or by what a listing shows (`look`).
 * Only one that answers an ask made after the outcome became unknown counts, or the first of a later run:
 * after is the order of the asks, never two clocks compared. The host lists only while none of its effects
 * runs, and names what is still open: a directive in its queue, and a process whose lock is held, which
 * is read before the listing begins. So such a listing says how it ended: done, not done, something left
 * behind that the next build removes, or something quarantined, which only an operator removes. `fate` is
 * what really became of it; no policy reads it. A listing that is lost, incomplete or without its images
 * settles nothing, and another is asked for once the pace allows.
 *
 * A try that ended without anything done is no decline, but it has a pace of its own (`stall`; as long as a
 * decline's), or a mayflyd that dies in each build would begin it again at every start. It is in the
 * journal, so a restart does not end it. An answer clears it; another pin or the operator skips the wait.
 * A refused eviction waits by it too. When a listing shows that the base it was of is there and not `Ready`
 * (`broken`), the host will refuse it for good: it counts as left behind, or one previous base that nobody
 * can prove would keep the serving one and every refresh waiting for ever.
 *
 * A `tart` process outlives a mayflyd that is killed, and nothing reaps it. Each one that changes
 * something holds a lock of its base or image until it ends, so the next run knows of it. One that nobody
 * knows of (`late`: started by a release without the lock) may still do its work after the listing that
 * did not show it. Then a base is there that no record proves, under the name of the next build (`taken`):
 * the host quarantines it and refuses the build, so the placement fails for all to see, and nothing is
 * adopted. A late delete is a lost base; if one was built again under that name by then, the delete takes
 * that one. Only the lock prevents it. Two pulls at once rest on Tart's own lock.
 *
 * `room` means that the report shows the dimension measured and with more free than at the decline; the
 * amounts are `mayfly_control_domain::capacity`'s.
 *
 * Not here: what a base goes through on the host (`formal/image_store.qnt`);
 * a second base and going back to it (`formal/base_refresh.qnt`), so a refresh is built under the same
 * name here, which lets a quarantined one refuse more than it does; the clones that need a base (`image_store` and the data
 * plane's proof); a clock that is set back. A failed placement stays failed: CP-31 adds how it is asked
 * again, to this model.
 *
 * Planned real code: `mayfly_control_domain::placement` (`decide`, `evolve`) and
 * `placement::policy::plan`, with a conformance driver that replays this model against them. The asks and
 * what a listing settles are `mayfly_control`'s (`inventories`, `inbox`), which the driver stands in for.
 */
module placement {
  // ---- the placement ------------------------------------------------------------------------

  /// No placement was asked for, or its image is gone from the host again.
  pure val NOTHING = "nothing"
  pure val WANTED = "wanted"
  pure val PULLING = "pulling"
  pure val PULLED = "pulled"
  /// A base serves; with `refresh` another one is wanted beside it.
  pure val READY = "ready"
  pure val EVICTING = "evicting"
  pure val FAILED = "failed"

  /// The directives, and `NONE` for no directive.
  pure val NONE = "none"
  pure val PULL = "pull"
  pure val BUILD = "build"
  pure val EVICT = "evict"

  /// Issued and not sent.
  pure val HELD = "held"
  pure val IN_FLIGHT = "inFlight"
  pure val UNKNOWN = "unknown"

  /// What is to go: the placement's only base, or the previous one beside the serving one.
  pure val WHOLE = "whole"
  pure val PREVIOUS = "previous"

  /// What became of a directive whose outcome is unknown: `RUNNING` while it may still have an effect, or
  /// waits in the host's queue.
  pure val RUNNING = "running"
  pure val APPLIED = "applied"
  pure val NOTHING_DONE = "nothingDone"
  /// Something half made or half removed is there. The host can prove it, so the next build removes it.
  pure val LEFT = "left"
  /// What is there no record proves, or it changed: it keeps the name until an operator removes it.
  pure val QUARANTINED = "quarantined"

  /// The listing that an unknown outcome waits for. `OLD`: none was asked for since it became unknown;
  /// `OPEN`: one was, or the session of a new run begins with one; `REST`: that one settled nothing;
  /// `DUE`: the pace allows another.
  pure val OLD = "old"
  pure val OPEN = "open"
  pure val REST = "rest"
  pure val DUE = "due"

  /// How far `declines` counts: from the third on the delay is the same.
  pure val MAX_DECLINES = 3

  /// `byRoom`: for want of room, so a newer report can end it; else the delay alone does.
  type Wait = { on: bool, byRoom: bool, declines: int }
  pure val NO_WAIT: Wait = { on: false, byRoom: false, declines: 0 }

  /// `on`: the next try waits for its time; `tries`: those that ended without anything done since the
  /// latest answer.
  type Stall = { on: bool, tries: int }
  pure val NO_STALL: Stall = { on: false, tries: 0 }

  /// `previous`: another base is there beside the serving one. `scope`: what an eviction is of.
  /// `pending`: the outcome of the directive `asked`, or `NONE`. `evictionRefused`: the latest directive was
  /// an eviction, and the host refused it. `moved`: the pins of the image are not those that the latest
  /// directive was issued for, also when one went and came back; `bare`: it was issued with none.
  type Placement = {
    phase: str, refresh: bool, previous: bool, scope: str, asked: str, pending: str, wait: Wait,
    stall: Stall, evictionRefused: bool, moved: bool, bare: bool,
  }
  pure val EMPTY: Placement = {
    phase: NOTHING, refresh: false, previous: false, scope: NONE, asked: NONE, pending: NONE,
    wait: NO_WAIT, stall: NO_STALL, evictionRefused: false, moved: false, bare: false,
  }

  /// A listing on its way. `after`: it answers an ask made after the outcome became unknown. `shown`: how
  /// it says that the directive ended, `RUNNING` where it names it as open. `broken`: the base that goes next
  /// is there and not `Ready`.
  type Look = { on: bool, after: bool, shown: str, broken: bool }
  pure val NO_LOOK: Look = { on: false, after: false, shown: NONE, broken: false }

  type Report = { id: int, room: bool }

  /// What happened, kept apart from the policy's memory. `last`: the latest answer, `NONE` before one
  /// and once something else decided; `asked`: what it answered; `declines`: the declines in a row,
  /// up to `MAX_DECLINES`; `fruitless` and `resting`: the tries without anything done since an answer, and
  /// whether nothing speaks for another yet; `surprised`: a process nobody knew of did its work since the
  /// latest try; `byRoom` and `report`: of the latest, its reason and the report then in
  /// force; `triedOn`: the report whose room was the reason of the latest try, 0 for none; `blocked`: a base
  /// that can never go was shown and still counted; `forgotten`: one that can go was given up; `newPin`: a
  /// pool pinned the image since the latest issue; `inVain`: a failed placement was asked for again without.
  type Ghost = {
    last: str, asked: str, declines: int, byRoom: bool, report: int, triedOn: int,
    early: bool, twice: bool, beside: bool, unpinned: bool, pinnedGone: bool, misread: bool,
    adopted: bool, hurried: bool, unheard: bool, fruitless: int, resting: bool, tooSoon: bool,
    surprised: bool, blocked: bool, forgotten: bool, newPin: bool, inVain: bool,
  }
  pure val DECLINED = "declined"
  pure val REFUSED = "refused"
  pure val DONE = "done"
  /// A listing showed what the directive left behind.
  pure val LEFT_BEHIND = "leftBehind"

  var p: Placement
  /// The truth on the host while `p.pending` is `UNKNOWN`, `NONE` otherwise. No policy reads it.
  var fate: str
  var ask: str
  var look: Look
  /// The directive was sent in this run, so its answer may still come.
  var answerable: bool
  /// A process of an earlier run that nobody knows of still works: a `BUILD` or an `EVICT`.
  var late: str
  /// Something no record proves has the name of the next build.
  var taken: bool
  /// The base that an eviction would take next is there and nobody can prove it, so the host never removes it.
  var broken: bool
  /// A pool pins the image.
  var pinned: bool
  /// Whether the host has room for it, which the control plane sees only in a report.
  var room: bool
  var report: Report
  /// The report in force at the latest decline, in the manager's memory; 0: a restart lost it.
  var anchor: int
  /// The delay has passed since the latest decline.
  var delayed: bool
  /// The time since the latest try without anything done has passed.
  var rested: bool
  var g: Ghost

  // ---- the policy ---------------------------------------------------------------------------

  /// `RULE` is the real policy; each of the others changes one rule, a negative control.
  pure val RULE = "rule"
  /// A decline is a failure: the code before CP-26.
  pure val DECLINE_FAILS = "declineFails"
  /// A declined eviction is dropped, and requested again by the next pass: the code before CP-26.
  pure val DECLINE_DROPS = "declineDrops"
  /// A declined directive is issued again by the next pass.
  pure val WAIT_IGNORED = "waitIgnored"
  /// A report that shows room is good for one try after another.
  pure val SAME_REPORT = "sameReport"
  /// Only a newer report ends a wait for room.
  pure val REPORT_ONLY = "reportOnly"
  /// Any newer report ends a wait, whatever it shows and whatever is waited for.
  pure val ANY_REPORT = "anyReport"
  /// An unknown outcome counts as a decline.
  pure val SILENCE_COUNTS = "silenceCounts"
  /// A directive is issued beside one whose outcome is unknown.
  pure val UNKNOWN_IGNORED = "unknownIgnored"
  /// A listing settles an unknown outcome whatever ask it answers.
  pure val ANY_LISTING = "anyListing"
  /// The locks are read once the listing is there.
  pure val LOCKS_LAST = "locksLast"
  /// What is left behind answers nothing, nor does a base that was to go and is still there: the code
  /// before CP-26.
  pure val LEFT_IGNORED = "leftIgnored"
  /// An eviction goes on although a pool pins the image again: the code before CP-26.
  pure val EVICTS_PINNED = "evictsPinned"
  /// What was held is sent without another look at the pin: the code before CP-26.
  pure val SENDS_HELD = "sendsHeld"
  /// The previous base stays while a pool pins the image, so no refresh can follow another.
  pure val PREVIOUS_KEPT = "previousKept"
  /// A refused eviction is asked for again for ever, whatever a listing shows: the code before CP-26.
  pure val REFUSED_FOR_EVER = "refusedForEver"
  /// A refused eviction gives the base up at once.
  pure val DROPS_REFUSED = "dropsRefused"
  /// A try that ended without anything done is made again at once: the code before CP-26.
  pure val STALL_IGNORED = "stallIgnored"
  /// A restart forgets that pace.
  pure val STALL_FORGOTTEN = "stallForgotten"
  /// What stands under the base's name is taken for the base.
  pure val NAME_ADOPTED = "nameAdopted"
  /// A listing is asked for as soon as the one before it settled nothing.
  pure val ASKS_AT_ONCE = "asksAtOnce"
  /// A listing is asked for once.
  pure val ASKS_ONCE = "asksOnce"
  /// An image no pool pins is asked for.
  pure val PIN_IGNORED = "pinIgnored"
  /// An eviction waits for the room that the refresh before it was declined for.
  pure val WAIT_KEPT = "waitKept"

  /// A failed placement is never asked for again: the code before CP-26.
  pure val FAILED_FOR_EVER = "failedForEver"
  /// A failed placement is asked for again by the next pass.
  pure val FAILED_AGAIN = "failedAgain"

  /// The directive due, were none pending.
  pure def dueOf(x: Placement): str =
    if (x.phase == WANTED) PULL
    else if (x.phase == PULLED or (x.phase == READY and x.refresh)) BUILD
    else if (x.phase == EVICTING) EVICT
    else NONE

  /// Whether the report in force ends the wait: it is newer than the one at the decline and shows
  /// room. After a restart the one in force is that of the new session, so any is newer.
  def roomSeenBy(rule: str): bool =
    if (rule == ANY_REPORT) report.id > anchor
    else and { p.wait.byRoom, report.room, report.id > anchor or rule == SAME_REPORT }

  /// The pace of the tries that ended without anything done allows another.
  def isRestedBy(rule: str): bool = or { not(p.stall.on), p.moved, rested, rule == STALL_IGNORED }

  def mayTryBy(rule: str): bool = and {
    isRestedBy(rule),
    or { not(p.wait.on), rule == WAIT_IGNORED, delayed and rule != REPORT_ONLY, roomSeenBy(rule) },
  }

  /// Whether the pin still asks for the directive `kind`: the only base goes when no pool pins the image, and
  /// the previous one whether or not one does.
  def isWantedBy(rule: str, kind: str): bool =
    if (kind != EVICT) pinned or rule == PIN_IGNORED
    else if (p.scope == PREVIOUS) not(pinned and rule == PREVIOUS_KEPT)
    else not(pinned) or rule == EVICTS_PINNED

  def canIssueBy(rule: str): bool = and {
    dueOf(p) != NONE,
    p.pending == NONE or (p.pending == UNKNOWN and rule == UNKNOWN_IGNORED),
    isWantedBy(rule, dueOf(p)),
    mayTryBy(rule),
  }
  def canIssue: bool = canIssueBy(RULE)

  def canAskBy(rule: str): bool = and {
    p.pending == UNKNOWN,
    or {
      ask == OLD,
      ask == DUE and rule != ASKS_ONCE,
      ask == REST and rule == ASKS_AT_ONCE,
    },
  }

  /// Whether the listing `x` settles the unknown outcome.
  def settlesBy(rule: str, x: Look): bool = and {
    p.pending == UNKNOWN,
    x.after or rule == ANY_LISTING,
    x.shown != RUNNING,
    not(rule == LEFT_IGNORED and (Set(LEFT, QUARANTINED).contains(x.shown)
      or (x.shown == NOTHING_DONE and p.asked == EVICT))),
  }

  // ---- the control plane's steps ------------------------------------------------------------

  action init = all {
    p' = EMPTY, fate' = NONE, ask' = OLD, look' = NO_LOOK, answerable' = false, late' = NONE, taken' = false,
    broken' = false, pinned' = true, room' = true, report' = { id: 1, room: true }, anchor' = 0,
    delayed' = false, rested' = false,
    g' = {
      last: NONE, asked: NONE, declines: 0, byRoom: false, report: 0, triedOn: 0,
      early: false, twice: false, beside: false, unpinned: false, pinnedGone: false, misread: false,
      adopted: false, hurried: false, unheard: false, fruitless: 0, resting: false, tooSoon: false,
      surprised: false, blocked: false, forgotten: false, newPin: false, inVain: false,
    },
  }

  /// Nothing is unknown any more. A listing on its way stays on its way.
  action outcomeOver = all {
    fate' = NONE, ask' = OLD, answerable' = false, look' = { ...look, after: false },
  }
  action outcomeStays = all { fate' = fate, ask' = ask, answerable' = answerable, look' = look }
  action orphanStays = all { late' = late, taken' = taken, broken' = broken }
  action poolsStay = all { pinned' = pinned, room' = room, report' = report }
  action world = all { poolsStay, orphanStays }

  /// The placement becomes `x` by something other than a decline, and nothing waits for the host any more.
  /// Only an answer (`last`) ends the pace of the tries without anything done.
  action moves(x: Placement, last: str): bool = all { movesOn(x, last), orphanStays }
  action movesOn(x: Placement, last: str): bool = {
    val answered = last != NONE
    all {
      p' = { ...x, wait: NO_WAIT, stall: if (answered) NO_STALL else x.stall },
      g' = { ...g, last: last, asked: if (answered) p.asked else NONE, declines: 0, triedOn: 0,
        fruitless: if (answered) 0 else g.fruitless, resting: g.resting and not(answered) },
      outcomeOver, anchor' = 0, delayed' = false, rested' = rested, poolsStay,
    }
  }

  /// A pass asks for a pinned image the host does not have. One that failed is asked for again once for each
  /// new pin, which is new evidence: what made it fail may be over, or the operator has seen to it.
  def canRequestBy(rule: str): bool = and {
    pinned,
    or {
      p.phase == NOTHING,
      p.phase == FAILED and (p.moved or rule == FAILED_AGAIN) and rule != FAILED_FOR_EVER,
    },
  }
  action requestsBy(rule: str): bool = all {
    canRequestBy(rule),
    p' = { ...p, phase: WANTED, wait: NO_WAIT },
    g' = { ...g, last: NONE, asked: NONE, declines: 0, triedOn: 0,
      inVain: g.inVain or (p.phase == FAILED and not(g.newPin)) },
    outcomeOver, anchor' = 0, delayed' = false, rested' = rested, world,
  }
  action requests = requestsBy(RULE)

  /// A pass issues the directive that is due. It is sent at once or held (`now`).
  action issuesBy(rule: str, now: bool): bool = {
    val due = dueOf(p)
    val newer = report.id > g.report and report.room and g.byRoom
    val waits = g.last == DECLINED
    // the room in the report is why, and not the delay
    val onReport = waits and not(delayed)
    all {
      canIssueBy(rule),
      p' = { ...p, phase: if (due == PULL) PULLING else p.phase, asked: due,
        pending: if (now) IN_FLIGHT else HELD, stall: { ...p.stall, on: false }, moved: false,
        bare: not(pinned), evictionRefused: false },
      g' = { ...g,
        early: g.early or (waits and not(delayed) and not(newer)),
        twice: g.twice or (onReport and g.triedOn == report.id),
        triedOn: if (onReport) report.id else g.triedOn,
        beside: g.beside or p.pending != NONE,
        tooSoon: g.tooSoon or g.resting, surprised: false, newPin: false,
        unpinned: g.unpinned or (now and not(pinned) and due != EVICT),
        pinnedGone: g.pinnedGone or (now and pinned and due == EVICT and p.scope == WHOLE),
      },
      fate' = NONE, ask' = OLD, answerable' = now, look' = { ...look, after: false },
      anchor' = anchor, delayed' = delayed, rested' = rested, world,
    }
  }
  action issues = issuesBy(RULE, true)
  action holds = issuesBy(RULE, false)

  /// What was held is sent, if the pin still asks for it.
  def canSendBy(rule: str): bool =
    p.pending == HELD and (isWantedBy(rule, p.asked) or rule == SENDS_HELD)
  action sendsBy(rule: str): bool = all {
    canSendBy(rule),
    p' = { ...p, pending: IN_FLIGHT },
    g' = { ...g,
      unpinned: g.unpinned or (not(pinned) and p.asked != EVICT),
      pinnedGone: g.pinnedGone or (pinned and p.asked == EVICT and p.scope == WHOLE),
    },
    fate' = fate, ask' = ask, answerable' = true, look' = look,
    anchor' = anchor, delayed' = delayed, rested' = rested, world,
  }
  action sends = sendsBy(RULE)

  /// The pin does not ask for it any more: what was held did nothing, so nothing is due.
  action withdrawsHeld = all {
    p.pending == HELD, not(isWantedBy(RULE, p.asked)),
    if (p.asked == EVICT) moves({ ...undone, phase: READY, scope: NONE }, NONE)
    else all {
      p' = undone,
      // the report was not tried on after all
      g' = if (delayed) g else { ...g, triedOn: 0 },
      outcomeOver, anchor' = anchor, delayed' = delayed, rested' = rested, world,
    },
  }

  /// The operator has another base built beside the serving one, once the one before it is gone: two bases
  /// at most.
  action ordersRefresh = all {
    p.phase == READY, not(p.refresh), not(p.previous), p.pending == NONE,
    p' = { ...p, refresh: true },
    outcomeStays, g' = g, anchor' = anchor, delayed' = delayed, rested' = rested, world,
  }

  /// A pass gives up a base: the only one once no pool pins the image, or the previous one, which a refresh
  /// after the last one needs gone. What a refresh waited for is not what the eviction needs, which frees
  /// the disk instead. The request is the try, so the pace of the tries holds it back. Of an unpinned
  /// image the previous base is asked for first, on its own, so an eviction is always of one base.
  def canRequestEvictionBy(rule: str, scope: str): bool = and {
    p.phase == READY, p.pending == NONE, isRestedBy(rule),
    if (scope == PREVIOUS) p.previous else not(pinned) and not(p.previous),
  }
  action requestsEvictionBy(rule: str, scope: str): bool = {
    val x = { ...p, phase: EVICTING, refresh: false, scope: scope, stall: { ...p.stall, on: false },
      evictionRefused: false }
    all {
      canRequestEvictionBy(rule, scope),
      p' = if (rule == WAIT_KEPT) x else { ...x, wait: NO_WAIT },
      g' = { ...g, last: NONE, asked: NONE, declines: 0, triedOn: 0, tooSoon: g.tooSoon or g.resting },
      outcomeOver, rested' = rested, world,
      if (rule == WAIT_KEPT) all { anchor' = anchor, delayed' = delayed }
      else all { anchor' = 0, delayed' = false },
    }
  }
  action requestsEviction(scope: str): bool = requestsEvictionBy(RULE, scope)

  /// A pool pins the image again before the eviction of its only base was issued, or while that waits: the
  /// base stays. The previous base goes all the same.
  action withdrawsEviction = all {
    p.phase == EVICTING, p.pending == NONE, not(isWantedBy(RULE, EVICT)),
    moves({ ...p, phase: READY, scope: NONE }, NONE),
  }

  /// `mayfly image retry`: the operator does not wait for the pace.
  action operatorRetries = all {
    p.stall.on, p.pending == NONE,
    p' = { ...p, stall: { ...p.stall, on: false } }, g' = { ...g, resting: false },
    outcomeStays, anchor' = anchor, delayed' = delayed, rested' = rested, world,
  }

  // ---- what the host answers ----------------------------------------------------------------

  /// The placement once the directive did nothing: what was due is due again.
  def undone: Placement =
    { ...p, phase: if (p.phase == PULLING) WANTED else p.phase, asked: NONE, pending: NONE }

  pure def oneMore(n: int): int = if (n < MAX_DECLINES) n + 1 else n

  /// The host declines, for want of room or for the moment. It may do so for want of room while it has
  /// some: what the image needs could not be measured.
  action declinesBy(rule: str, byRoom: bool): bool = {
    val x = undone
    val phase = if (rule == DECLINE_FAILS and p.asked != EVICT) FAILED
      else if (rule == DECLINE_DROPS and p.asked == EVICT) READY
      else x.phase
    all {
      p.pending == IN_FLIGHT,
      p' = { ...x, phase: phase,
        wait: { on: true, byRoom: byRoom, declines: oneMore(p.wait.declines) }, stall: NO_STALL },
      g' = { ...g, fruitless: 0, resting: false,
        last: DECLINED, asked: p.asked, declines: oneMore(g.declines),
        byRoom: byRoom, report: report.id,
      },
      outcomeOver, anchor' = report.id, delayed' = false, rested' = rested, world,
    }
  }
  action declines(byRoom: bool): bool = declinesBy(RULE, byRoom)

  /// The placement once the host refused. Without a base it fails; a refresh is dropped, and a base that was
  /// to go stays.
  def refused: Placement = { ...undone,
    phase: if (p.asked == EVICT or p.phase == READY) READY else FAILED, refresh: false, scope: NONE }

  /// Nothing was done by the try: the next one waits its time, unless a pin changed since it was issued.
  def stalled(x: Placement): Placement =
    { ...x, stall: { ...p.stall, on: true, tries: oneMore(p.stall.tries) } }

  /// A refused eviction would be requested again by the next pass, so it keeps the pace too. `unproven`: the
  /// host refused it because it cannot prove the base, now and ever after.
  action refusesNowBy(rule: str, unproven: bool): bool = if (p.asked != EVICT) moves(refused, REFUSED)
    else all {
      p' = { ...stalled(refused), wait: NO_WAIT, evictionRefused: true,
        previous: p.previous and rule != DROPS_REFUSED },
      g' = { ...g, last: REFUSED, asked: EVICT, declines: 0, triedOn: 0,
        fruitless: oneMore(g.fruitless), resting: not(p.moved),
        forgotten: g.forgotten or (p.previous and rule == DROPS_REFUSED and not(broken or unproven)) },
      late' = late, taken' = taken, broken' = (broken or unproven),
      outcomeOver, anchor' = 0, delayed' = false, rested' = false, poolsStay,
    }
  action refusesBy(rule: str, unproven: bool): bool = all {
    p.pending == IN_FLIGHT, unproven implies p.asked == EVICT, refusesNowBy(rule, unproven),
  }
  action refuses = refusesBy(RULE, false)
  action refusesForGood = refusesBy(RULE, true)

  /// What was asked for is there, or gone.
  def done: Placement = { ...p,
    phase: if (p.asked == PULL) PULLED
      else if (p.asked == BUILD or p.scope == PREVIOUS) READY else NOTHING,
    previous: (p.previous and p.scope != PREVIOUS) or (p.asked == BUILD and p.phase == READY),
    refresh: false, scope: NONE, asked: NONE, pending: NONE }

  /// The host calls a base done only with its own record of how it was made.
  val canComplete = and {
    p.pending == IN_FLIGHT, not(p.asked == BUILD and taken), not(p.asked == EVICT and broken),
  }
  action completes = all {
    canComplete, moves(done, DONE),
  }

  /// How an effect of `asked` can end, the host's word aside.
  def ends(asked: str): Set[str] =
    if (asked == PULL) Set(APPLIED, NOTHING_DONE)
    else if (asked == BUILD and taken) Set(QUARANTINED)
    else if (asked == EVICT and broken) Set(NOTHING_DONE, QUARANTINED)
    else Set(APPLIED, NOTHING_DONE, LEFT, QUARANTINED)

  /// The deadline passes without an answer, while the effect may still go on or wait in the queue, or
  /// (`end`) the host itself says that it does not know how it ended.
  action losesTheAnswerBy(rule: str, end: str): bool = all {
    p.pending == IN_FLIGHT, end == RUNNING or ends(p.asked).contains(end),
    p' = { ...p, pending: UNKNOWN,
      wait: if (rule == SILENCE_COUNTS) { ...p.wait, on: true, declines: oneMore(p.wait.declines) }
        else p.wait },
    fate' = end, ask' = OLD, answerable' = answerable, look' = { ...look, after: false },
    g' = g, anchor' = anchor, delayed' = delayed, rested' = rested, world,
  }
  action losesTheAnswer(end: str): bool = losesTheAnswerBy(RULE, end)

  action effectEnds(end: str): bool = all {
    fate == RUNNING, ends(p.asked).contains(end),
    fate' = end, ask' = ask, answerable' = answerable, look' = look,
    p' = p, g' = g, anchor' = anchor, delayed' = delayed, rested' = rested, world,
  }

  /// What became of an unknown outcome is known.
  /// - Not done: a wait it was tried in goes on as it was, and the same report or delay is good for the try
  ///   that takes its place, once its pace allows one. An eviction is not tried again but decided again.
  /// - Left behind: a refresh is dropped, and the previous base counts as gone; without a base that serves
  ///   the placement has failed. A quarantined one keeps the name.
  action resolves(shown: str, misread: bool, coming: Look): bool = {
    val seen = { ...g, misread: g.misread or misread,
      adopted: g.adopted or (p.asked == BUILD and shown == APPLIED and (taken or fate == QUARANTINED)) }
    val serves = p.phase == READY or p.scope == PREVIOUS
    val left = { ...undone, phase: if (serves) READY else FAILED, refresh: false, scope: NONE,
      previous: p.previous and p.scope != PREVIOUS }
    all {
      fate' = NONE, ask' = OLD, answerable' = false, look' = coming,
      late' = late, pinned' = pinned, room' = room, report' = report,
      taken' = (taken or (shown == QUARANTINED and fate == QUARANTINED)),
      broken' = (broken and (p.asked != EVICT or shown == NOTHING_DONE)),
      if (shown == NOTHING_DONE and p.asked != EVICT) all {
        p' = stalled(undone),
        g' = { ...seen, triedOn: 0, fruitless: oneMore(g.fruitless), resting: not(p.moved) },
        anchor' = anchor, delayed' = delayed, rested' = false,
      }
      else if (shown == NOTHING_DONE) all {
        p' = { ...stalled(undone), phase: READY, scope: NONE, wait: NO_WAIT },
        g' = { ...seen, last: NONE, asked: NONE, declines: 0, triedOn: 0,
          fruitless: oneMore(g.fruitless), resting: not(p.moved) },
        anchor' = 0, delayed' = false, rested' = false,
      }
      else all {
        p' = { ...(if (shown == APPLIED) done else left), wait: NO_WAIT, stall: NO_STALL },
        g' = { ...seen, last: if (shown == APPLIED) DONE else LEFT_BEHIND, asked: p.asked, declines: 0,
          triedOn: 0, fruitless: 0, resting: false },
        anchor' = 0, delayed' = false, rested' = rested,
      },
    }
  }

  action asksBy(rule: str): bool = all {
    canAskBy(rule),
    ask' = OPEN, g' = { ...g, hurried: g.hurried or ask == REST },
    fate' = fate, answerable' = answerable, look' = look,
    p' = p, anchor' = anchor, delayed' = delayed, rested' = rested, world,
  }
  action asks = asksBy(RULE)

  /// What a listing taken now says of the directive. A process whose lock is held is open; with the locks
  /// read last, one that ended in between is not, and what it did is missing from the names.
  def shownBy(rule: str): str =
    if (p.pending != UNKNOWN) NOTHING_DONE
    else if (rule == NAME_ADOPTED and p.asked == BUILD and fate == QUARANTINED) APPLIED
    else if (rule == LOCKS_LAST and fate == RUNNING and not(answerable)) NOTHING_DONE
    else fate

  /// The host lists, asked or not. While an effect of its own runs it does not; what waits in its queue is
  /// open.
  action looksBy(rule: str): bool = all {
    not(look.on),
    look' = {
      on: true, after: p.pending == UNKNOWN and ask == OPEN, shown: shownBy(rule), broken: broken,
    },
    fate' = fate, ask' = ask, answerable' = answerable,
    p' = p, g' = g, anchor' = anchor, delayed' = delayed, rested' = rested, world,
  }
  action looks = looksBy(RULE)

  /// The listing shows that the base whose eviction was refused is there and can never go. Nobody can prove a
  /// base again once it is so, so an older listing is as good. The placement gives it up: the previous one, or
  /// with the only one it has failed. Nothing is deleted, and the operator is told of it.
  def showsABrokenBase(x: Look): bool = p.evictionRefused and p.pending == NONE and x.broken
  action givesTheBaseUp = all {
    p' = if (p.previous)
        { ...p, previous: false, evictionRefused: false, stall: { ...p.stall, on: false } }
      else { ...p, phase: FAILED, refresh: false, evictionRefused: false, stall: NO_STALL, wait: NO_WAIT },
    g' = if (p.previous) { ...g, resting: false }
      else { ...g, last: LEFT_BEHIND, asked: EVICT, declines: 0, triedOn: 0, fruitless: 0, resting: false },
    anchor' = if (p.previous) anchor else 0, delayed' = (delayed and p.previous),
    look' = NO_LOOK, ask' = ask, fate' = fate, answerable' = answerable, rested' = rested,
    late' = late, taken' = true, broken' = false, poolsStay,
  }

  /// The listing arrives.
  action readsBy(rule: str): bool = all {
    look.on,
    if (settlesBy(rule, look))
      resolves(look.shown, look.shown != fate and not(g.surprised), NO_LOOK)
    else if (showsABrokenBase(look) and rule != REFUSED_FOR_EVER) givesTheBaseUp
    else all {
      look' = NO_LOOK, ask' = if (look.after) REST else ask, fate' = fate, answerable' = answerable,
      g' = { ...g, unheard: g.unheard or (look.after and look.shown == fate and fate != RUNNING),
        blocked: g.blocked or showsABrokenBase(look) },
      p' = p, anchor' = anchor, delayed' = delayed, rested' = rested, world,
    },
  }
  action reads = readsBy(RULE)

  /// The listing asked for never comes, is incomplete, or lacks its images.
  action listingIsLost = all {
    p.pending == UNKNOWN, ask == OPEN,
    ask' = REST, look' = if (look.after) NO_LOOK else look, fate' = fate, answerable' = answerable,
    p' = p, g' = g, anchor' = anchor, delayed' = delayed, rested' = rested, world,
  }

  action askIsDue = all {
    ask == REST,
    ask' = DUE, fate' = fate, answerable' = answerable, look' = look,
    p' = p, g' = g, anchor' = anchor, delayed' = delayed, rested' = rested, world,
  }

  /// The answer comes after its deadline, in the run that sent the directive. What it says happened is what
  /// happened. A decline, or that the deadline was over before it began, is a try without anything done:
  /// counting it as a decline would count a silence.
  action answersLateWith(isRefusal: bool, unproven: bool): bool = all {
    p.pending == UNKNOWN, answerable, fate != RUNNING, unproven implies isRefusal and p.asked == EVICT,
    if (fate == NOTHING_DONE and isRefusal) refusesNowBy(RULE, unproven)
    else resolves(fate, false, { ...look, after: false }),
  }
  action answersLate(isRefusal: bool): bool = answersLateWith(isRefusal, false)

  /// A listing shows that what the placement stands on is gone: it is wanted again. During an eviction that
  /// is the eviction's end. What was held did nothing, and is dropped with what it needed.
  action losesTheBase = all {
    Set(PULLED, READY).contains(p.phase), Set(NONE, HELD).contains(p.pending),
    movesOn({ ...undone, phase: WANTED, refresh: false, previous: false, evictionRefused: false }, NONE),
    late' = late, taken' = taken, broken' = false,
  }

  // ---- the host, the pools and the time -----------------------------------------------------

  action placementStays = all { p' = p, outcomeStays, g' = g }
  action timeStays = all { anchor' = anchor, delayed' = delayed, rested' = rested }

  action roomChanges = all {
    room' = not(room), pinned' = pinned, report' = report, timeStays, orphanStays, placementStays,
  }

  /// The host sends one when its ledger changed, never because somebody waits.
  action reports = all {
    report' = { id: report.id + 1, room: room },
    pinned' = pinned, room' = room, timeStays, orphanStays, placementStays,
  }

  action delayPasses = all {
    p.wait.on, not(delayed),
    delayed' = true, anchor' = anchor, rested' = rested, world, placementStays,
  }

  action restPasses = all {
    p.stall.on, not(rested),
    rested' = true, anchor' = anchor, delayed' = delayed, world,
    p' = p, outcomeStays, g' = { ...g, resting: false },
  }

  /// Another pin is new evidence, so it skips the pace, and asks again for what had failed. It counts from the
  /// issue of the latest try: the pins it was issued for are in the journal beside it, and compared with those
  /// of now.
  action pinChanges = all {
    pinned' = not(pinned),
    // no pin at all is the same list each time
    p' = { ...p, moved: not(pinned) or not(p.bare) },
    g' = { ...g, resting: false, newPin: g.newPin or not(pinned) }, outcomeStays,
    room' = room, report' = report, timeStays, orphanStays,
  }

  /// mayfly restarts. The wait is in the journal, so its delay goes on; the report it was declined
  /// under is forgotten. The new session begins with a report and a listing, and no answer of the old one
  /// comes. What was under way ended (`end`), or its process still works and the lock says so
  /// (`RUNNING`), or it still works and nobody knows (`hidden`). What was held did nothing: a pull or a
  /// build stays held, and an eviction is dropped, to be decided anew.
  action restartsBy(rule: str, end: str, hidden: bool): bool = {
    val open = p.pending == IN_FLIGHT or fate == RUNNING
    val drops = p.pending == HELD and p.asked == EVICT
    val x = if (p.pending == IN_FLIGHT) { ...p, pending: UNKNOWN }
      else if (drops) { ...undone, phase: READY, scope: NONE, wait: NO_WAIT }
      else p
    all {
      if (open) end == RUNNING or ends(p.asked).contains(end) else end == NOTHING_DONE,
      hidden implies and { open, end == NOTHING_DONE, late == NONE, p.asked != PULL },
      p' = if (rule == STALL_FORGOTTEN) { ...x, stall: { ...x.stall, on: false } } else x,
      g' = if (drops) { ...g, last: NONE, asked: NONE, declines: 0, triedOn: 0 } else g,
      fate' = if (open) end else fate, answerable' = false, look' = NO_LOOK,
      ask' = if (x.pending == UNKNOWN) OPEN else OLD,
      late' = if (hidden) p.asked else late, taken' = taken, broken' = broken,
      report' = { id: report.id + 1, room: room }, anchor' = 0, rested' = rested,
      delayed' = (delayed and not(drops)), pinned' = pinned, room' = room,
    }
  }
  action restarts(end: str, hidden: bool): bool = restartsBy(RULE, end, hidden)

  /// Whether the name of the build whose outcome is unknown is free: its own base has it otherwise.
  val isNameFree = not(p.asked == BUILD and Set(APPLIED, LEFT, QUARANTINED).contains(fate))

  /// The process nobody knew of does its work. A clone finds the name free (`takes`), or gives way: Tart
  /// never replaces a VM. A delete was proven by the run that sent it.
  action surfaces(takes: bool): bool = {
    val end = if (fate != NOTHING_DONE or p.asked != late) fate
      else if (late == EVICT) APPLIED
      else if (takes) QUARANTINED else fate
    all {
      late != NONE, takes implies late == BUILD and isNameFree,
      late' = NONE, taken' = (taken or takes), broken' = (broken and late != EVICT), fate' = end,
      ask' = ask, answerable' = answerable, look' = look,
      // one that changed nothing excuses nothing
      p' = p, g' = { ...g, surprised: g.surprised or end != fate or (takes and not(taken)) }, timeStays,
      poolsStay,
    }
  }

  /// The operator removes what nobody can prove to be mayfly's.
  action operatorRemovesIt = all {
    taken, p.pending == NONE,
    taken' = false, late' = late, broken' = broken, timeStays, poolsStay, placementStays,
  }

  pure val ENDS = Set(RUNNING, APPLIED, NOTHING_DONE, LEFT, QUARANTINED)

  action step = {
    nondet end = ENDS.oneOf()
    nondet flag = Set(true, false).oneOf()
    nondet scope = Set(WHOLE, PREVIOUS).oneOf()
    any {
      requests, issues, holds, sends, withdrawsHeld, ordersRefresh, requestsEviction(scope),
      withdrawsEviction, operatorRetries, declines(flag), refuses, refusesForGood, completes,
      losesTheAnswer(end), effectEnds(end), asks, looks, reads, listingIsLost, askIsDue,
      answersLateWith(flag, end == QUARANTINED), losesTheBase, roomChanges, reports, delayPasses,
      restPasses, pinChanges, restarts(end, flag), surfaces(flag), operatorRemovesIt,
    }
  }

  /// The biased relation of verification §6: a host that keeps declining a pinned image, so that the
  /// bounded verification reaches a third try and the wait after it.
  action waitStep = {
    nondet byRoom = Set(true, false).oneOf()
    any {
      requests, issues, declines(byRoom), losesTheAnswer(NOTHING_DONE), answersLate(false),
      roomChanges, reports, delayPasses, restPasses, restarts(NOTHING_DONE, false), looks, reads,
    }
  }

  /// The state of `served`, which takes five steps (`theServedStartIsItsStepsTest`).
  action isServed = all {
    p.phase == NOTHING, g.last == NONE, pinned,
    p' = { ...p, phase: READY }, g' = { ...g, last: DONE, asked: BUILD },
    outcomeOver, anchor' = 0, delayed' = false, rested' = false, world,
  }

  /// Another: from an image that is served already, its refresh, its evictions, what follows a failed one and
  /// restarts among them,
  /// which `step` reaches too late.
  action servedStep = {
    nondet end = ENDS.oneOf()
    nondet flag = Set(true, false).oneOf()
    nondet scope = Set(WHOLE, PREVIOUS).oneOf()
    any {
      isServed, requests, issues, holds, sends, withdrawsHeld, ordersRefresh, requestsEviction(scope),
      withdrawsEviction, declines(flag), refuses, refusesForGood, completes,
      losesTheAnswer(end), effectEnds(end), asks, looks, reads, listingIsLost, askIsDue,
      answersLateWith(flag, end == QUARANTINED), losesTheBase, delayPasses, restPasses, pinChanges,
      restarts(end, flag), surfaces(flag),
    }
  }

  /// The state of an image that was just pulled, which takes three steps
  /// (`thePulledStartIsItsStepsTest`).
  action isPulled = all {
    p.phase == NOTHING, g.last == NONE, pinned,
    p' = { ...p, phase: PULLED }, g' = { ...g, last: DONE, asked: PULL },
    outcomeOver, anchor' = 0, delayed' = false, rested' = false, world,
  }

  /// Another: from an image that was pulled, its build, restarts in the middle of it, the processes they
  /// leave and the listings that are to tell how it ended.
  action orphanStep = {
    nondet end = ENDS.oneOf()
    nondet flag = Set(true, false).oneOf()
    any {
      isPulled, issues, completes, refuses, losesTheAnswer(end), effectEnds(end), asks, looks,
      reads, listingIsLost, askIsDue, answersLateWith(flag, end == QUARANTINED), restPasses,
      restarts(end, flag), surfaces(flag),
    }
  }

  // ---- invariants ---------------------------------------------------------------------------

  /// declineNeverFails: a placement fails only on a refusal, or on what a directive left behind.
  val declineNeverFails = p.phase == FAILED implies Set(REFUSED, LEFT_BEHIND).contains(g.last)

  /// aDeclineLeavesItDue: what the host declined is still what the placement asks for.
  val aDeclineLeavesItDue =
    (g.last == DECLINED and p.pending == NONE) implies dueOf(p) == g.asked

  /// noTryWithoutEvidence: what was declined is not issued again before the delay passed or, if room was
  /// short, a report newer than the decline shows some.
  val noTryWithoutEvidence = not(g.early)

  /// oneTryPerReport: the room one report shows is the reason of one try, unless that was never
  /// answered.
  val oneTryPerReport = not(g.twice)

  /// theDelayAlwaysEndsAWait: once it passed, nothing else is waited for. So no placement waits for a
  /// report that never comes.
  val theDelayAlwaysEndsAWait = and {
    p.wait.on, delayed, isRestedBy(RULE), p.pending == NONE, isWantedBy(RULE, dueOf(p)),
  } implies canIssue

  /// aWaitIsForWhatWasDeclined: a placement waits exactly while its latest answer is a decline of what is
  /// due: an eviction never waits for what a refresh was declined for.
  val aWaitIsForWhatWasDeclined = p.wait.on == (g.last == DECLINED)

  /// unknownCountsNothing: only a decline counts as one.
  val unknownCountsNothing = p.wait.declines == g.declines

  /// noDirectiveBesideAnother: nothing is issued while another is under way or its outcome is unknown.
  val noDirectiveBesideAnother = not(g.beside)

  /// nothingForAnUnpinnedImage: an image no pool pins is neither pulled nor built.
  val nothingForAnUnpinnedImage = not(g.unpinned)

  /// nothingEvictedWhilePinned: the order to remove the only base is sent only while no pool pins the image.
  val nothingEvictedWhilePinned = not(g.pinnedGone)

  /// aPreviousBaseCanGo: the pin does not keep the previous base, or no refresh could follow another.
  val aPreviousBaseCanGo = and {
    p.phase == EVICTING, p.scope == PREVIOUS, p.pending == NONE, not(p.wait.on), isRestedBy(RULE),
  } implies canIssue

  /// noOutcomeMisread: an unknown outcome is read as what it was, and never while it is still open, unless a
  /// process nobody knew of did its work meanwhile.
  val noOutcomeMisread = not(g.misread)

  /// everyOutcomeIsAnswered: a listing that was asked for and shows how it ended settles it, whatever that
  /// is. So no placement stands still for ever on an unknown one.
  val everyOutcomeIsAnswered = not(g.unheard)

  /// aStallIsPaced: after a try that ended without anything done, and after a refused eviction, none is made
  /// before its time, unless the pin changed or the operator asked.
  val aStallIsPaced = not(g.tooSoon)

  /// everyStallCounts: each of them lengthens the pace until an answer comes, over restarts too.
  val everyStallCounts = p.stall.tries == g.fruitless

  /// aListingIsAskedAgain: a listing that settled nothing is followed by another ask.
  val aListingIsAskedAgain = (p.pending == UNKNOWN and Set(OLD, DUE).contains(ask)) implies canAskBy(RULE)

  /// asksArePaced: no ask before the pace allows it.
  val asksArePaced = not(g.hurried)

  /// nothingUnprovenIsAdopted: what stands under the base's name without a record of how it was made is
  /// never taken for the base.
  val nothingUnprovenIsAdopted = not(g.adopted)

  /// aBaseThatCannotGoHoldsNothingUp: once a listing showed that the base of a refused eviction is there and not
  /// `Ready`, the placement no longer counts it, so the other base can go and a refresh can follow.
  val aBaseThatCannotGoHoldsNothingUp = not(g.blocked)

  /// noBaseIsGivenUp: a base that can still be proven is never given up for a refusal.
  val noBaseIsGivenUp = not(g.forgotten)

  /// aNewPinIsTriedAgain: a placement that failed is asked for again once a pool pins the image anew, or its
  /// host would stay without the image for ever.
  val aNewPinIsTriedAgain = (p.phase == FAILED and pinned and g.newPin) implies canRequestBy(RULE)

  /// aFailureIsNotTriedInVain: without a new pin it is not.
  val aFailureIsNotTriedInVain = not(g.inVain)

  val allInvariants = and {
    declineNeverFails, aDeclineLeavesItDue, noTryWithoutEvidence, oneTryPerReport,
    theDelayAlwaysEndsAWait, aWaitIsForWhatWasDeclined, unknownCountsNothing, noDirectiveBesideAnother,
    nothingForAnUnpinnedImage, nothingEvictedWhilePinned, aPreviousBaseCanGo, noOutcomeMisread,
    everyOutcomeIsAnswered, aStallIsPaced, everyStallCounts,
    aListingIsAskedAgain, asksArePaced, nothingUnprovenIsAdopted, aBaseThatCannotGoHoldsNothingUp,
    noBaseIsGivenUp, aNewPinIsTriedAgain, aFailureIsNotTriedInVain,
  }

  // ---- scenarios ----------------------------------------------------------------------------

  /// The pull of a pinned image is under way.
  action pulling = init.then(requests).then(issues)
  /// It was declined for want of room, on a host whose report says so.
  action short = init.then(roomChanges).then(reports).then(requests).then(issues).then(declines(true))
  /// A listing is taken and arrives.
  action tells = looks.then(reads)
  action served = pulling.then(completes).then(issues).then(completes)

  run aHostWithRoomGetsTheImageTest =
    served.expect(and { p.phase == READY, dueOf(p) == NONE, allInvariants })

  // the case CP-26 is about: the disk is low for a moment while an image is pinned
  run aReportWithRoomEndsTheWaitTest = {
    short.expect(and { p.phase == WANTED, p.wait.on, not(canIssue) })
      .then(reports).expect(not(canIssue))
      .then(roomChanges).expect(not(canIssue))
      .then(reports).expect(canIssue)
      .then(issues).then(completes).expect(and { p.phase == PULLED, not(p.wait.on) })
      .then(issues).then(completes).expect(and { p.phase == READY, allInvariants })
  }

  // the report said so before the host declined: a race, or a need that could not be measured
  run theReportOfTheDeclineEndsNothingTest = {
    pulling.then(declines(true)).expect(and { report.room, not(canIssue) })
      .then(reports).expect(canIssue)
      .then(issues).then(declines(true))
      .expect(and { not(canIssue), p.wait.declines == 2, allInvariants })
  }

  run anIdleHostIsAskedAgainAfterTheDelayTest = {
    short.then(delayPasses).expect(canIssue)
      .then(issues).then(declines(true)).expect(and { not(canIssue), p.wait.declines == 2 })
      .then(delayPasses).then(issues).then(completes)
      .expect(and { p.phase == PULLED, p.wait.declines == 0, allInvariants })
  }

  // safe mode, a deadline that was over, a name that is held: no report says that it is past
  run aWaitForTheMomentEndsByTheDelayAloneTest = {
    pulling.then(declines(false)).then(reports).expect(not(canIssue))
      .then(delayPasses).expect(and { canIssue, allInvariants })
  }

  run aBuildThatIsDeclinedWaitsTooTest = {
    pulling.then(completes).then(issues).then(declines(true))
      .expect(and { p.phase == PULLED, dueOf(p) == BUILD, not(canIssue) })
      .then(delayPasses).then(issues).then(declines(false)).then(delayPasses).then(issues)
      .then(declines(true)).then(delayPasses).then(issues).then(completes)
      .expect(and { p.phase == READY, allInvariants })
  }

  run anImageRefusedForItselfFailsTest = {
    pulling.then(declines(true)).then(delayPasses).then(issues).then(refuses)
      .expect(and { p.phase == FAILED, not(p.wait.on), not(canIssue), allInvariants })
  }

  run aDeclinedRefreshWaitsBesideTheServingBaseTest = {
    served.then(ordersRefresh).then(issues).then(declines(true))
      .expect(and { p.phase == READY, p.refresh, not(canIssue) })
      .then(delayPasses).then(issues).then(refuses)
      .expect(and { p.phase == READY, not(p.refresh), not(p.wait.on), allInvariants })
  }

  // it frees the disk the refresh waits for
  run anEvictionDoesNotWaitForTheRefreshBeforeItTest = {
    served.then(ordersRefresh).then(issues).then(declines(true)).then(pinChanges).expect(not(canIssue))
      .then(requestsEviction(WHOLE)).expect(canIssue).then(issues).then(completes)
      .expect(and { p.phase == NOTHING, allInvariants })
  }

  // today it is dropped and requested again by the pass that the decline itself starts
  run aDeclinedEvictionWaitsTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(declines(false))
      .expect(and { p.phase == EVICTING, not(canIssue) })
      .then(delayPasses).expect(and { canIssue, allInvariants })
  }

  // an image that is no longer pinned is asked for no more, and resumes where it was once it is again
  run anUnpinnedImageIsNotAskedForTest = {
    short.then(delayPasses).then(pinChanges).expect(and { not(canIssue), allInvariants })
      .then(restarts(NOTHING_DONE, false)).expect(not(canIssue))
      .then(pinChanges).expect(and { canIssue, p.wait.declines == 1, allInvariants })
  }

  run aBaseLostWhileWaitingIsWantedAtOnceTest = {
    served.then(ordersRefresh).then(issues).then(declines(true)).then(losesTheBase)
      .expect(and { p.phase == WANTED, canIssue, not(p.wait.on), allInvariants })
  }

  run theServedStartIsItsStepsTest = {
    init.then(isServed).expect(and {
      p == { ...EMPTY, phase: READY }, look == NO_LOOK, not(rested), not(answerable),
      fate == NONE, anchor == 0, not(delayed), g.last == DONE, g.asked == BUILD, g.declines == 0,
    }).then(served).expect(and {
      p == { ...EMPTY, phase: READY }, look == NO_LOOK, not(rested), not(answerable),
      fate == NONE, anchor == 0, not(delayed), g.last == DONE, g.asked == BUILD, g.declines == 0,
      g.triedOn == 0, g.report == 0, not(g.byRoom), allInvariants,
    })
  }

  // a pool pins the image again while its eviction waits: the base is there and stays
  run anEvictionIsWithdrawnWhenTheImageIsPinnedAgainTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(declines(false)).then(delayPasses)
      .then(pinChanges).expect(not(canIssue))
      .then(withdrawsEviction).expect(and { p.phase == READY, not(p.wait.on), allInvariants })
  }

  // a build whose clone could not be proven after a crash is quarantined: it is there for ever, and today
  // the placement waits for it as long
  run aBuildThatLeftSomethingBehindHasFailedTest = {
    pulling.then(completes).then(issues).then(restarts(LEFT, false)).then(tells)
      .expect(and { p.phase == FAILED, p.pending == NONE, allInvariants })
      .then(served).then(ordersRefresh).then(issues).then(losesTheAnswer(LEFT)).then(asks)
      .then(tells)
      .expect(and { p.phase == READY, not(p.refresh), dueOf(p) == NONE, allInvariants })
  }

  // today nothing is concluded while the VM is listed, so a pool that pins the image again gets none
  run anEvictionThatDidNothingIsDecidedAgainTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(restarts(NOTHING_DONE, false))
      .then(pinChanges).then(tells)
      .expect(and { p.phase == READY, dueOf(p) == NONE, allInvariants })
  }

  run anEvictionThatLeftSomethingBehindHasFailedTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(losesTheAnswer(LEFT)).then(asks)
      .then(tells).expect(and { p.phase == FAILED, allInvariants })
  }

  // the previous base goes while the image is pinned: a refresh after the last one needs it gone, and what
  // it leaves behind is no failure of the base that serves
  run aPreviousBaseGoesWhileTheImageIsPinnedTest = {
    served.then(ordersRefresh).then(issues).then(completes).expect(p.previous)
      .then(requestsEviction(PREVIOUS)).expect(and { canIssue, isWantedBy(RULE, EVICT) })
      .then(issues).then(completes).expect(and { p.phase == READY, not(p.previous), allInvariants })
      .then(ordersRefresh).then(issues).then(completes).then(requestsEviction(PREVIOUS)).then(issues)
      .then(losesTheAnswer(QUARANTINED)).then(asks).then(tells)
      .expect(and { p.phase == READY, not(p.previous), taken, allInvariants })
  }

  // it was held, a pool pins the image again, and the base stays: at the sending, or at a start
  run aHeldEvictionLooksAtThePinAgainTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(holds).then(pinChanges)
      .expect(not(canSendBy(RULE))).then(withdrawsHeld)
      .expect(and { p.phase == READY, p.pending == NONE, allInvariants })
      .then(served).then(pinChanges).then(requestsEviction(WHOLE)).then(holds)
      .then(restarts(NOTHING_DONE, false))
      .expect(and { p.phase == READY, p.pending == NONE, allInvariants })
  }

  // a pull that was held for a pin that went away was no try: the report it was held for is still good
  run aHeldPullTakenBackIsNoTryTest = {
    pulling.then(declines(true)).then(reports).then(holds).then(pinChanges).then(withdrawsHeld)
      .expect(not(canIssue)).then(pinChanges).expect(canIssue).then(issues)
      .expect(and { p.phase == PULLING, allInvariants })
  }

  // mayflyd dies in each build: each try waits longer, over the restarts, until one is answered
  run aBuildThatNeverEndsIsPacedTest = {
    pulling.then(completes).then(issues).then(restarts(NOTHING_DONE, false)).then(tells)
      .expect(and { not(canIssue), p.stall.tries == 1 })
      .then(restarts(NOTHING_DONE, false)).expect(not(canIssue)).then(restPasses).then(issues)
      .then(restarts(NOTHING_DONE, false)).then(tells)
      .expect(and { not(canIssue), p.stall.tries == 2, not(p.wait.on) })
      .then(operatorRetries).expect(canIssue).then(issues).then(completes)
      .expect(and { p.phase == READY, p.stall == NO_STALL, allInvariants })
  }

  run anotherPinSkipsThePaceTest = {
    pulling.then(losesTheAnswer(NOTHING_DONE)).then(asks).then(tells).expect(not(canIssue))
      .then(pinChanges).then(pinChanges).expect(and { canIssue, p.stall.tries == 1, allInvariants })
      // as well when it went and came back while the try was under way, but only once
      .then(issues).then(pinChanges).then(pinChanges).then(losesTheAnswer(NOTHING_DONE)).then(asks).then(tells)
      .expect(and { canIssue, p.stall.tries == 2, allInvariants })
      .then(issues).then(losesTheAnswer(NOTHING_DONE)).then(asks).then(tells)
      .expect(and { not(canIssue), p.stall.tries == 3, allInvariants })
  }

  // no pool pinned it at the try, and none does now: on purpose the same, whatever was pinned between
  run aPinThatCameAndWentIsNoOtherOneTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(refuses)
      .then(pinChanges).expect(isRestedBy(RULE)).then(pinChanges)
      .expect(and { not(canRequestEvictionBy(RULE, WHOLE)), allInvariants })
  }

  // today the next pass requests it again at once
  run aRefusedEvictionIsPacedTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(refuses)
      .expect(and { p.phase == READY, not(canRequestEvictionBy(RULE, WHOLE)) })
      .then(restPasses).then(requestsEviction(WHOLE)).then(issues).then(refuses)
      .expect(and { p.stall.tries == 2, not(canRequestEvictionBy(RULE, WHOLE)), allInvariants })
  }

  // the answer comes after its deadline: what it says happened is what happened
  run aLateAnswerSettlesTest = {
    pulling.then(losesTheAnswer(APPLIED)).then(answersLate(false))
      .expect(and { p.phase == PULLED, allInvariants })
      .then(issues).then(losesTheAnswer(LEFT)).then(answersLate(false))
      .expect(and { p.phase == FAILED, allInvariants })
      .then(pulling).then(losesTheAnswer(NOTHING_DONE)).then(answersLate(true))
      .expect(and { p.phase == FAILED, allInvariants })
  }

  // it waited in the host's queue until its deadline was over: a listing calls it open, and the late
  // refusal is a try without anything done, not a decline
  run aDirectiveThatNeverBeganIsNoDeclineTest = {
    pulling.then(losesTheAnswer(RUNNING)).then(asks).then(tells).expect(p.pending == UNKNOWN)
      .then(effectEnds(NOTHING_DONE)).then(answersLate(false))
      .expect(and { p.phase == WANTED, not(p.wait.on), p.stall.tries == 1, allInvariants })
  }

  // a base that a build could not finish removing is removed by the next one; a quarantined one is not
  run onlyAQuarantinedBaseKeepsTheNameTest = {
    served.then(ordersRefresh).then(issues).then(losesTheAnswer(LEFT)).then(asks).then(tells)
      .then(ordersRefresh).then(issues).then(completes).expect(p.phase == READY)
      .then(served).then(ordersRefresh).then(issues).then(losesTheAnswer(QUARANTINED)).then(asks).then(tells)
      .then(ordersRefresh).then(issues).expect(and { taken, not(canComplete), allInvariants })
  }

  // a listing taken before the clone shows nothing: it says nothing of a build that still runs
  // it was asked for before the outcome became unknown, or by nobody, and shows no base: not yet
  run aListingBeforeTheEndAnswersNothingTest = {
    pulling.then(completes).then(issues).then(looks).then(losesTheAnswer(RUNNING)).then(reads)
      .expect(and { p.pending == UNKNOWN, ask == OLD })
      .then(looks).then(asks).then(reads).expect(and { p.pending == UNKNOWN, ask == OPEN })
      .then(tells).expect(and { p.pending == UNKNOWN, ask == REST })
      .then(effectEnds(APPLIED)).then(askIsDue).then(asks).then(tells)
      .expect(and { p.phase == READY, allInvariants })
  }

  run thePulledStartIsItsStepsTest = {
    init.then(isPulled).expect(and {
      p == { ...EMPTY, phase: PULLED }, look == NO_LOOK, not(rested), not(answerable),
      fate == NONE, ask == OLD, anchor == 0, not(delayed), g.last == DONE, g.asked == PULL,
    }).then(pulling).then(completes).expect(and {
      p == { ...EMPTY, phase: PULLED }, look == NO_LOOK, not(rested), not(answerable),
      fate == NONE, ask == OLD, anchor == 0, not(delayed), g.last == DONE, g.asked == PULL,
      g.declines == 0, g.triedOn == 0, g.report == 0, not(g.byRoom), late == NONE, not(taken), allInvariants,
    })
  }

  // mayflyd is killed while Tart clones, and the clone goes on: the lock says so, and the new run waits
  run aCloneThatOutlivesItsRunIsWaitedForTest = {
    pulling.then(completes).then(issues).then(restarts(RUNNING, false))
      .then(tells).expect(and { p.pending == UNKNOWN, not(canIssue), not(canAskBy(RULE)) })
      .then(askIsDue).then(effectEnds(LEFT)).then(asks).then(tells)
      .expect(and { p.phase == FAILED, p.pending == NONE, allInvariants })
  }

  // nobody knows of it: the listing says that nothing was done, the build is issued again, and then the
  // clone appears under the name, before the build or while it runs
  run aCloneThatAppearsAfterTheListingIsNotAdoptedTest = {
    pulling.then(completes).then(issues).then(restarts(NOTHING_DONE, true)).then(tells)
      .then(restPasses).then(surfaces(true)).then(issues).then(refuses)
      .expect(and { p.phase == FAILED, taken, allInvariants })
      .then(operatorRemovesIt).expect(not(taken))
      .then(pulling).then(completes).then(issues).then(restarts(NOTHING_DONE, true))
      .then(tells).then(restPasses).then(issues).then(surfaces(true)).then(losesTheAnswer(QUARANTINED))
      .then(asks).then(tells).expect(and { p.phase == FAILED, allInvariants })
  }

  // the build was done first: Tart refuses the late clone the name
  run aCloneThatComesTooLateChangesNothingTest = {
    pulling.then(completes).then(issues).then(restarts(NOTHING_DONE, true)).then(tells)
      .then(restPasses).then(issues).then(completes).then(surfaces(false))
      .expect(and { p.phase == READY, not(taken), late == NONE, allInvariants })
  }

  // the base was there when it was listed, so a pool that pins the image again keeps it; then it goes
  run aDeleteThatAppearsAfterTheListingIsALostBaseTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(restarts(NOTHING_DONE, true))
      .then(tells).then(pinChanges).expect(p.phase == READY)
      .then(surfaces(false)).then(losesTheBase).expect(and { p.phase == WANTED, canIssue, allInvariants })
      .then(served).then(pinChanges).then(requestsEviction(WHOLE)).then(issues)
      .then(restarts(NOTHING_DONE, true)).then(surfaces(false)).then(tells)
      .expect(and { p.phase == NOTHING, allInvariants })
  }

  run aListingThatSettlesNothingIsAskedForAgainTest = {
    pulling.then(losesTheAnswer(APPLIED)).then(asks).then(listingIsLost)
      .expect(and { p.pending == UNKNOWN, not(canAskBy(RULE)) })
      .then(askIsDue).then(asks).then(tells)
      .expect(and { p.phase == PULLED, ask == OLD, allInvariants })
  }

  run anUnknownOutcomeIsNoDeclineTest = {
    pulling.then(losesTheAnswer(NOTHING_DONE)).expect(not(canIssue)).then(reports).expect(not(canIssue))
      .then(asks)
      .then(tells).then(restPasses).expect(and { canIssue, not(p.wait.on), allInvariants })
  }

  // the try that was never answered used up neither the report nor the delay
  run aTryThatWasLostWhileWaitingIsMadeAgainTest = {
    pulling.then(declines(true)).then(reports).then(issues).then(losesTheAnswer(NOTHING_DONE)).then(asks)
      .then(tells).then(restPasses).expect(and { canIssue, p.wait.declines == 1 })
      .then(issues).then(declines(true))
      .expect(and { not(canIssue), p.wait.declines == 2, allInvariants })
  }

  // one try at once if the new session's report shows room, then the wait goes on
  run aRestartWhileWaitingGivesOneTryTest = {
    pulling.then(declines(true)).then(restarts(NOTHING_DONE, false)).expect(canIssue)
      .then(issues).then(declines(true)).expect(and { not(canIssue), allInvariants })
  }

  run aRestartGivesNoTryWithoutRoomTest = {
    short.then(restarts(NOTHING_DONE, false)).expect(and { not(canIssue), p.wait.declines == 1 })
      .then(delayPasses).expect(and { canIssue, allInvariants })
      .then(init).then(requests).then(issues).then(declines(false)).then(restarts(NOTHING_DONE, false))
      .expect(and { not(canIssue), allInvariants })
  }

  // the first build's process is not known of, the second build is done, and then the first one's clone
  // comes: the name is not free, so it gives way, and the base is the one the second build made
  run aLateCloneGivesWayToABaseThatIsThereTest = {
    init.then(isPulled).then(issues).then(restarts(NOTHING_DONE, true)).then(looks).then(reads)
      .then(restPasses).then(issues).then(losesTheAnswer(APPLIED))
      .expect(and { late == BUILD, not(isNameFree) })
      .then(surfaces(false)).expect(not(g.surprised)).then(answersLate(false))
      .expect(and { p.phase == READY, not(taken), allInvariants })
  }

  // an unpinned image with two bases: the previous one goes, then the only one is asked for, and a pool that
  // pins the image in between or before the sending keeps it
  run twoBasesOfAnUnpinnedImageGoOneByOneTest = {
    served.then(ordersRefresh).then(issues).then(completes).then(pinChanges)
      .expect(and { p.previous, not(canRequestEvictionBy(RULE, WHOLE)) })
      .then(requestsEviction(PREVIOUS)).then(issues).then(completes)
      .expect(and { p.phase == READY, not(p.previous), canRequestEvictionBy(RULE, WHOLE) })
      .then(pinChanges).expect(not(canRequestEvictionBy(RULE, WHOLE)))
      .then(pinChanges).then(requestsEviction(WHOLE)).then(holds).then(pinChanges).then(withdrawsHeld)
      .expect(and { p.phase == READY, p.pending == NONE })
      .then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(completes)
      .expect(and { p.phase == NOTHING, allInvariants })
  }

  // a previous base that nobody can prove any more: the host refuses for good, the next listing says why, and
  // then the serving one can go, or a refresh can follow
  run aPreviousBaseThatCannotGoIsGivenUpTest = {
    served.then(ordersRefresh).then(issues).then(completes).then(pinChanges)
      .then(requestsEviction(PREVIOUS)).then(issues).then(refusesForGood)
      .expect(and { p.previous, not(canRequestEvictionBy(RULE, WHOLE)) }).then(tells)
      .expect(and { p.phase == READY, not(p.previous), taken, canRequestEvictionBy(RULE, WHOLE) })
      .then(requestsEviction(WHOLE)).then(issues).then(completes)
      .expect(and { p.phase == NOTHING, allInvariants })
  }

  // the only base: nothing is left to serve, so the placement has failed for all to see. One that the host
  // refused for another reason stays
  run anOnlyBaseThatCannotGoHasFailedTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(refusesForGood).then(tells)
      .expect(and { p.phase == FAILED, g.last == LEFT_BEHIND, allInvariants })
      .then(served).then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(refuses).then(tells)
      .expect(and { p.phase == READY, p.stall.on, allInvariants })
  }

  // a new pin is new evidence, once: the same one asks for nothing. The base that could not go is still there
  // and fails the build; once an operator removed it, the next pin serves
  run aNewPinAsksForAFailedImageAgainTest = {
    pulling.then(refuses).expect(and { p.phase == FAILED, not(canRequestBy(RULE)) })
      .then(pinChanges).expect(not(canRequestBy(RULE))).then(pinChanges).then(requests).then(issues)
      .then(refuses).expect(and { p.phase == FAILED, not(canRequestBy(RULE)), allInvariants })
      .then(served).then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(refusesForGood).then(tells)
      .expect(and { p.phase == FAILED, not(canRequestBy(RULE)) }).then(pinChanges).then(requests)
      .then(issues).then(completes).then(issues).expect(not(canComplete)).then(refuses)
      .expect(and { p.phase == FAILED, not(canRequestBy(RULE)) }).then(operatorRemovesIt)
      .then(pinChanges).then(pinChanges).then(requests).then(issues).then(completes).then(issues)
      .then(completes).expect(and { p.phase == READY, allInvariants })
  }

  // the negative controls
  // the invariant speaks of the policy's own admission, so this control asks it of the other rule's
  run leavingAFailedImageForEverIsCaughtTest = {
    pulling.then(refuses).then(pinChanges).then(pinChanges)
      .expect(and { p.phase == FAILED, g.newPin, not(canRequestBy(FAILED_FOR_EVER)), canRequestBy(RULE) })
  }

  run askingForAFailedImageAtOnceIsCaughtTest =
    pulling.then(refuses).then(requestsBy(FAILED_AGAIN)).expect(not(aFailureIsNotTriedInVain))

  run askingForABaseThatCannotGoIsCaughtTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(refusesForGood).then(looks)
      .then(readsBy(REFUSED_FOR_EVER)).expect(not(aBaseThatCannotGoHoldsNothingUp))
  }

  run givingABaseUpForARefusalIsCaughtTest = {
    served.then(ordersRefresh).then(issues).then(completes).then(requestsEviction(PREVIOUS)).then(issues)
      .then(refusesBy(DROPS_REFUSED, false)).expect(not(noBaseIsGivenUp))
  }

  run aDeclineThatFailsThePlacementIsCaughtTest =
    pulling.then(declinesBy(DECLINE_FAILS, true)).expect(not(declineNeverFails))

  run aDeclineThatDropsTheEvictionIsCaughtTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(declinesBy(DECLINE_DROPS, false))
      .expect(not(aDeclineLeavesItDue))
  }

  run ignoringTheWaitIsCaughtTest =
    short.then(issuesBy(WAIT_IGNORED, true)).expect(not(noTryWithoutEvidence))

  run aReportWithoutRoomThatEndsTheWaitIsCaughtTest = {
    short.then(reports).then(issuesBy(ANY_REPORT, true)).expect(not(noTryWithoutEvidence))
      .then(init).then(requests).then(issues).then(declines(false)).then(reports)
      .then(issuesBy(ANY_REPORT, true)).expect(not(noTryWithoutEvidence))
  }

  run tryingAgainOnTheSameReportIsCaughtTest = {
    pulling.then(declines(true)).then(reports).then(issues).then(declines(true))
      .then(issuesBy(SAME_REPORT, true)).expect(not(oneTryPerReport))
  }

  // the invariant speaks of the policy's own admission, so this control asks it of the other rule's
  run waitingForAReportAloneIsCaughtTest = {
    short.then(delayPasses).then(reports)
      .expect(and { theDelayAlwaysEndsAWait, delayed, not(canIssueBy(REPORT_ONLY)), canIssue })
  }

  run anEvictionThatWaitsForTheRefreshIsCaughtTest = {
    served.then(ordersRefresh).then(issues).then(declines(true)).then(pinChanges)
      .then(requestsEvictionBy(WAIT_KEPT, WHOLE))
      .expect(and { not(canIssue), not(aWaitIsForWhatWasDeclined) })
  }

  run countingAnUnknownOutcomeIsCaughtTest =
    pulling.then(losesTheAnswerBy(SILENCE_COUNTS, NOTHING_DONE)).expect(not(unknownCountsNothing))

  run issuingBesideAnUnknownOutcomeIsCaughtTest = {
    served.then(ordersRefresh).then(issues).then(losesTheAnswer(NOTHING_DONE))
      .then(issuesBy(UNKNOWN_IGNORED, true))
      .expect(not(noDirectiveBesideAnother))
  }

  // a data plane that lists as Ready whatever has the name
  run adoptingWhatHasTheNameIsCaughtTest = {
    pulling.then(completes).then(issues).then(restarts(NOTHING_DONE, true)).then(surfaces(true))
      .then(looksBy(NAME_ADOPTED)).then(reads).expect(not(nothingUnprovenIsAdopted))
      .then(pulling).then(completes).then(issues).then(losesTheAnswer(QUARANTINED)).then(asks)
      .then(looksBy(NAME_ADOPTED)).then(reads).expect(not(nothingUnprovenIsAdopted))
  }

  run askingAtOnceIsCaughtTest = {
    pulling.then(losesTheAnswer(APPLIED)).then(asks).then(listingIsLost)
      .then(asksBy(ASKS_AT_ONCE)).expect(not(asksArePaced))
  }

  // the invariant speaks of the policy's own rule, so this control asks it of the other
  run askingOnceIsCaughtTest = {
    pulling.then(losesTheAnswer(APPLIED)).then(asks).then(listingIsLost).then(askIsDue)
      .expect(and { aListingIsAskedAgain, not(canAskBy(ASKS_ONCE)) })
  }

  run evictingAPinnedImageIsCaughtTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(pinChanges).then(issuesBy(EVICTS_PINNED, true))
      .expect(not(nothingEvictedWhilePinned))
  }

  // one that nobody asked for since the outcome became unknown, and one that was taken before the build was
  // issued and arrives after an ask
  run believingAnyListingIsCaughtTest = {
    pulling.then(completes).then(issues).then(looks).then(losesTheAnswer(APPLIED))
      .then(readsBy(ANY_LISTING)).expect(not(noOutcomeMisread))
      .then(pulling).then(completes).then(looks).then(issues).then(losesTheAnswer(LEFT)).then(asks)
      .then(readsBy(ANY_LISTING)).expect(not(noOutcomeMisread))
  }

  // the clone ends between the names and the locks: it is in neither
  run readingTheLocksLastIsCaughtTest = {
    pulling.then(completes).then(issues).then(restarts(RUNNING, false)).then(looksBy(LOCKS_LAST))
      .then(effectEnds(QUARANTINED)).then(reads).expect(not(noOutcomeMisread))
  }

  run ignoringWhatIsLeftIsCaughtTest = {
    pulling.then(completes).then(issues).then(restarts(QUARANTINED, false)).then(looks)
      .then(readsBy(LEFT_IGNORED)).expect(not(everyOutcomeIsAnswered))
      .then(served).then(pinChanges).then(requestsEviction(WHOLE)).then(issues)
      .then(restarts(NOTHING_DONE, false)).then(looks)
      .then(readsBy(LEFT_IGNORED)).expect(not(everyOutcomeIsAnswered))
  }

  run sendingWhatWasHeldIsCaughtTest = {
    served.then(pinChanges).then(requestsEviction(WHOLE)).then(holds).then(pinChanges)
      .then(sendsBy(SENDS_HELD)).expect(not(nothingEvictedWhilePinned))
  }

  // the invariant speaks of the policy's own rule, so this control asks it of the other
  run keepingThePreviousBaseIsCaughtTest = {
    served.then(ordersRefresh).then(issues).then(completes).then(requestsEviction(PREVIOUS))
      .expect(and { aPreviousBaseCanGo, not(canIssueBy(PREVIOUS_KEPT)) })
  }

  run ignoringTheStallIsCaughtTest = {
    pulling.then(completes).then(issues).then(restarts(NOTHING_DONE, false)).then(tells)
      .then(issuesBy(STALL_IGNORED, true)).expect(not(aStallIsPaced))
      .then(served).then(pinChanges).then(requestsEviction(WHOLE)).then(issues).then(refuses)
      .then(requestsEvictionBy(STALL_IGNORED, WHOLE)).expect(not(aStallIsPaced))
  }

  run forgettingTheStallAtAStartIsCaughtTest = {
    pulling.then(completes).then(issues).then(restarts(NOTHING_DONE, false)).then(tells)
      .then(restartsBy(STALL_FORGOTTEN, NOTHING_DONE, false)).then(issues).expect(not(aStallIsPaced))
  }

  // an answer that is not one resets the count
  run countingNoStallIsCaughtTest = {
    pulling.then(losesTheAnswer(NOTHING_DONE)).then(asks).then(tells)
      .then(all {
        p' = { ...p, stall: NO_STALL }, g' = g, outcomeStays, timeStays, world,
      }).expect(not(everyStallCounts))
  }

  run askingForAnUnpinnedImageIsCaughtTest = {
    init.then(requests).then(pinChanges).then(issuesBy(PIN_IGNORED, true))
      .expect(not(nothingForAnUnpinnedImage))
  }
}

/**
 * The regression scripts, for traces under `formal/traces/regression/` (`main = "placement_traces"`,
 * `init = "tinit"`) that the conformance driver of CP-26 is to replay. One step per stimulus.
 */
module placement_traces {
  import placement as P

  val allInvariants = P::allInvariants

  var pc: int

  type Stim = { kind: str, byRoom: bool, end: str, flag: bool }
  pure def s(kind: str): Stim = { kind: kind, byRoom: true, end: P::NOTHING_DONE, flag: false }
  pure def declined(byRoom: bool): Stim = { ...s("declines"), byRoom: byRoom }
  pure def evicts(scope: str): Stim = { ...s("requestsEviction"), end: scope }
  pure def ended(kind: str, end: str): Stim = { ...s(kind), end: end }
  /// A restart that leaves a process nobody knows of, and its clone taking the name.
  pure def unseen(kind: str): Stim = { ...s(kind), flag: true }
  pure val SERVED = [s("requests"), s("issues"), s("completes"), s("issues"), s("completes")]

  // a full disk, reports without and with room, a report that promised too much, then the image is there
  pure val WAITS_FOR_ROOM = [
    s("roomChanges"), s("reports"), s("requests"), s("issues"), declined(true), s("reports"),
    s("roomChanges"), s("reports"), s("issues"), declined(true), s("reports"), s("issues"),
    s("completes"), s("issues"), s("completes"),
  ]
  // no report at all: every delay, a lost answer and a restart between them
  pure val WAITS_BY_TIME = [
    s("requests"), s("issues"), declined(false), s("delayPasses"), s("issues"), declined(true),
    s("delayPasses"), s("issues"), s("losesTheAnswer"), s("asks"), s("looks"), s("reads"),
    s("restPasses"), s("issues"), declined(true), s("restarts"), s("issues"), declined(false),
    s("restarts"), s("delayPasses"), s("issues"), s("refuses"),
  ]
  // a refresh is declined and given up for the eviction, which is declined in its turn
  pure val EVICTION_AFTER_A_REFRESH = SERVED.concat([
    s("ordersRefresh"), s("issues"), declined(true), s("pinChanges"), evicts(P::WHOLE), s("issues"),
    declined(false), s("delayPasses"), s("issues"), s("completes"), s("pinChanges"), s("requests"),
  ])

  // what a listing settles: a build that is done and one that left something behind, an eviction that did
  // nothing, for an image pinned again and for one that is not
  pure val UNKNOWN_OUTCOMES = [
    s("requests"), s("issues"), ended("losesTheAnswer", P::RUNNING), s("asks"), s("looks"), s("reads"),
    ended("effectEnds", P::APPLIED), s("askIsDue"), s("asks"), s("listingIsLost"), s("askIsDue"),
    s("asks"), s("looks"), s("reads"), s("issues"), ended("restarts", P::APPLIED), s("looks"), s("reads"),
    s("ordersRefresh"), s("issues"), ended("losesTheAnswer", P::LEFT), s("asks"), s("looks"), s("reads"),
    s("pinChanges"), evicts(P::WHOLE), s("issues"), s("restarts"), s("looks"), s("reads"),
    s("restPasses"), evicts(P::WHOLE), s("pinChanges"), s("withdrawsEviction"), s("pinChanges"),
    evicts(P::WHOLE), s("issues"), ended("restarts", P::LEFT), s("looks"), s("reads"),
  ]

  // processes that outlive their run: one the lock tells of, and one that nobody knows of
  pure val ORPHANS = [
    s("requests"), s("issues"), ended("restarts", P::RUNNING), s("looks"), s("reads"),
    s("effectEnds"), s("askIsDue"), s("asks"), s("looks"), s("reads"), s("restPasses"), s("issues"),
    s("completes"), s("issues"), unseen("restarts"), s("looks"), s("reads"), unseen("surfaces"),
    s("restPasses"), s("issues"), s("refuses"),
  ]

  // what is held when the pin changes or mayfly starts, the previous base, a refused eviction and its pace,
  // and answers that come late
  pure val HELD_AND_PACED = SERVED.concat([
    s("ordersRefresh"), s("holds"), s("restarts"), s("sends"), s("completes"), evicts(P::PREVIOUS),
    s("issues"), s("completes"), s("pinChanges"), evicts(P::WHOLE), s("holds"), s("pinChanges"),
    s("withdrawsHeld"), s("pinChanges"), evicts(P::WHOLE), s("holds"), s("restarts"), evicts(P::WHOLE),
    s("issues"), s("refuses"), s("restPasses"), evicts(P::WHOLE), s("issues"), s("refuses"),
    s("operatorRetries"), evicts(P::WHOLE), s("issues"), ended("losesTheAnswer", P::APPLIED),
    s("answersLate"), s("pinChanges"), s("requests"), s("issues"), s("losesTheAnswer"), s("answersLate"),
    s("restPasses"), s("issues"), s("losesTheAnswer"), unseen("answersLate"),
  ])

  // two bases of an image no pool pins: the previous one can never go and is given up, a pin keeps the other
  // before its eviction is sent, and then it goes
  pure val TWO_BASES = SERVED.concat([
    s("ordersRefresh"), s("issues"), s("completes"), s("pinChanges"), evicts(P::PREVIOUS), s("issues"),
    s("refusesForGood"), s("looks"), s("reads"), evicts(P::WHOLE), s("holds"), s("pinChanges"),
    s("withdrawsHeld"), s("pinChanges"), evicts(P::WHOLE), s("issues"), s("completes"),
  ])

  // the only base can never go; another pin asks for the image again, and once more after the build failed
  pure val FAILED_AND_PINNED = SERVED.concat([
    s("pinChanges"), evicts(P::WHOLE), s("issues"), s("refusesForGood"), s("looks"), s("reads"),
    s("pinChanges"), s("requests"), s("issues"), s("completes"), s("issues"), s("refuses"),
    s("pinChanges"), s("pinChanges"), s("requests"), s("issues"), s("refuses"),
  ])

  action tinit = all { P::init, pc' = 0 }

  action recorded(st: Stim): bool = {
    nondet byRoom = Set(st.byRoom).oneOf()
    nondet end = Set(st.end).oneOf()
    nondet flag = Set(st.flag).oneOf()
    any {
      all { st.kind == "requests", P::requests },
      all { st.kind == "issues", P::issues },
      all { st.kind == "ordersRefresh", P::ordersRefresh },
      all { st.kind == "requestsEviction", P::requestsEviction(end) },
      all { st.kind == "declines", P::declines(byRoom) },
      all { st.kind == "refuses", P::refuses },
      all { st.kind == "refusesForGood", P::refusesForGood },
      all { st.kind == "completes", P::completes },
      all { st.kind == "withdrawsEviction", P::withdrawsEviction },
      all { st.kind == "losesTheAnswer", P::losesTheAnswer(end) },
      all { st.kind == "effectEnds", P::effectEnds(end) },
      all { st.kind == "holds", P::holds },
      all { st.kind == "sends", P::sends },
      all { st.kind == "withdrawsHeld", P::withdrawsHeld },
      all { st.kind == "operatorRetries", P::operatorRetries },
      all { st.kind == "restPasses", P::restPasses },
      all { st.kind == "looks", P::looks },
      all { st.kind == "reads", P::reads },
      all { st.kind == "answersLate", P::answersLate(flag) },
      all { st.kind == "roomChanges", P::roomChanges },
      all { st.kind == "reports", P::reports },
      all { st.kind == "delayPasses", P::delayPasses },
      all { st.kind == "pinChanges", P::pinChanges },
      all { st.kind == "restarts", P::restarts(end, flag) },
      all { st.kind == "surfaces", P::surfaces(flag) },
      all { st.kind == "asks", P::asks },
      all { st.kind == "listingIsLost", P::listingIsLost },
      all { st.kind == "askIsDue", P::askIsDue },
    }
  }

  action script(L: List[Stim]): bool = all { pc < L.length(), recorded(L[pc]), pc' = pc + 1 }

  action waitsForRoom = script(WAITS_FOR_ROOM)
  action waitsByTime = script(WAITS_BY_TIME)
  action evictionAfterARefresh = script(EVICTION_AFTER_A_REFRESH)
  action unknownOutcomes = script(UNKNOWN_OUTCOMES)
  action orphans = script(ORPHANS)
  action heldAndPaced = script(HELD_AND_PACED)
  action twoBases = script(TWO_BASES)
  action failedAndPinned = script(FAILED_AND_PINNED)

  run everyScriptRunsToItsEndTest = {
    tinit.then(WAITS_FOR_ROOM.length().reps(_ => waitsForRoom)).expect(P::p.phase == P::READY)
      .then(tinit).then(WAITS_BY_TIME.length().reps(_ => waitsByTime)).expect(P::p.phase == P::FAILED)
      .then(tinit).then(EVICTION_AFTER_A_REFRESH.length().reps(_ => evictionAfterARefresh))
      .expect(and { P::p.phase == P::WANTED, allInvariants })
      .then(tinit).then(UNKNOWN_OUTCOMES.length().reps(_ => unknownOutcomes))
      .expect(and { P::p.phase == P::FAILED, allInvariants })
      .then(tinit).then(ORPHANS.length().reps(_ => orphans))
      .expect(and { P::p.phase == P::FAILED, P::taken, allInvariants })
      .then(tinit).then(HELD_AND_PACED.length().reps(_ => heldAndPaced))
      .expect(and { P::p.phase == P::FAILED, allInvariants })
      .then(tinit).then(TWO_BASES.length().reps(_ => twoBases))
      .expect(and { P::p.phase == P::NOTHING, allInvariants })
      .then(tinit).then(FAILED_AND_PINNED.length().reps(_ => failedAndPinned))
      .expect(and { P::p.phase == P::FAILED, allInvariants })
  }
}
