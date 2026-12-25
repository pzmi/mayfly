// -*- mode: Bluespec; -*-
/**
 * The image registry over two Tart homes (OPS-01C): `bases.json` in the data plane's state
 * directory speaks of one home, named in its `home` field, and each other home's records wait in
 * `bases.<home id>.json` beside it. The Rust side is `BaseRecords::use_home` of
 * `mayfly-adapter-tart`, run at every start before anything reads the registry.
 *
 * A start on another home takes three durable writes, and a crash may fall between any two: the
 * records at hand are set aside, the working file is written with the new home's records and its
 * id, and the new home's set-aside file is removed. The `home` field alone says after a crash whose
 * records the working file holds.
 *
 * Two runs do not know the home: one of this build in a home with no id file (`idlessRun`), which
 * sets the records of a named home aside first and clears the field; and one of an older build
 * (`olderRun`), which clears the field, sets nothing aside and forgets what its home does not list.
 * What it forgets is its doing and no invariant claims it back. Nor does one claim the records of
 * another home that are in a working file naming none: nothing tells them apart, and the listing of
 * the next home forgets them, as it did before this field.
 *
 * A run settles a half-built base of a former home on that home's set-aside records, by that
 * home's listing.
 *
 * A record stands for a base's whole entry, named by the home it was made in. What a listing then
 * forgets, and the base itself, are `image_store.qnt`'s.
 */
module image_homes {
  pure val HOMES = Set("a", "b")
  /// The working file names no home: a record of an older build, or of a run without an id.
  pure val NONE = "none"
  /// Records ever made, to bound the state.
  pure val MOST = 3

  pure val STOPPED = "Stopped"
  pure val SAVED = "Saved"
  pure val SWITCHED = "Switched"
  pure val RUNNING = "Running"

  type Entry = { home: str, n: int }
  type Working = { home: str, recs: Set[Entry] }
  type Aside = { there: bool, recs: Set[Entry] }

  /// `bases.json`.
  var main: Working
  /// `bases.<id>.json`, by home.
  var side: str -> Aside
  /// The configured `tart_home`.
  var here: str
  /// Where this run's start is.
  var phase: str
  /// Ghost: the records made in each home that no older build forgot. Feeds no guard.
  var truth: str -> Set[Entry]
  var made: int

  pure val NOTHING: Aside = { there: false, recs: Set() }

  pure def madeIn(recs: Set[Entry], home: str): Set[Entry] = recs.filter(r => r.home == home)

  /// The ghost once a listing in `home` forgot what else the working file held and no file
  /// set aside has.
  def forgetting(home: str): str -> Set[Entry] =
    val gone = main.recs.exclude(madeIn(main.recs, home))
    truth.keys().mapBy(h => truth.get(h).exclude(gone.exclude(side.get(h).recs)))

  action init = all {
    main' = { home: NONE, recs: Set() },
    side' = HOMES.mapBy(_ => NOTHING),
    here' = "a",
    phase' = STOPPED,
    truth' = HOMES.mapBy(_ => Set()),
    made' = 0,
  }

  /// The operator edits `tart_home` while nothing runs.
  action move(h: str): bool = all {
    phase == STOPPED, h != here,
    here' = h,
    main' = main, side' = side, phase' = phase, truth' = truth, made' = made,
  }

  /// The working file is this home's: a set-aside file a crash left behind goes.
  action startHome = all {
    phase == STOPPED, main.home == here,
    side' = side.set(here, NOTHING),
    phase' = RUNNING,
    main' = main, here' = here, truth' = truth, made' = made,
  }

  /// The working file names no home: it is this home's, with what was set aside for it.
  action startAdopting = all {
    phase == STOPPED, main.home == NONE,
    main' = { home: here, recs: madeIn(main.recs, here).union(side.get(here).recs) },
    truth' = forgetting(here),
    phase' = SWITCHED,
    side' = side, here' = here, made' = made,
  }

  /// Another home's: its records are set aside first.
  action save = all {
    phase == STOPPED, main.home != here, main.home != NONE,
    side' = side.set(main.home, { there: true, recs: main.recs }),
    phase' = SAVED,
    main' = main, here' = here, truth' = truth, made' = made,
  }

  /// The working file is replaced by this home's records, under its id.
  action switch = all {
    phase == SAVED,
    main' = { home: here, recs: side.get(here).recs },
    phase' = SWITCHED,
    side' = side, here' = here, truth' = truth, made' = made,
  }

  /// This home's set-aside file is removed.
  action dropAside = all {
    phase == SWITCHED,
    side' = side.set(here, NOTHING),
    phase' = RUNNING,
    main' = main, here' = here, truth' = truth, made' = made,
  }

  /// A base is made and recorded.
  action record = all {
    phase == RUNNING, made < MOST,
    val r = { home: here, n: made }
    all {
      main' = { ...main, recs: main.recs.union(Set(r)) },
      truth' = truth.set(here, truth.get(here).union(Set(r))),
    },
    made' = made + 1,
    side' = side, here' = here, phase' = phase,
  }

  /// A base half built in a former home is settled there: its own folder's listing shows it,
  /// it is deleted and its record, set aside, forgets it (OPS-01C).
  action settleAside(h: str): bool = all {
    phase == RUNNING, h != here,
    side.get(h).recs != Set(),
    nondet gone = side.get(h).recs.oneOf()
    all {
      side' = side.set(h, { ...side.get(h), recs: side.get(h).recs.exclude(Set(gone)) }),
      truth' = truth.set(h, truth.get(h).exclude(Set(gone))),
    },
    main' = main, here' = here, phase' = phase, made' = made,
  }

  /// The process ends, at any step.
  action end = all {
    phase != STOPPED,
    phase' = STOPPED,
    main' = main, side' = side, here' = here, truth' = truth, made' = made,
  }

  /// A run of this build in a home with no id: a named home's records are set aside, the field is
  /// cleared, and the listing forgets what this home does not hold.
  action idlessRun = all {
    phase == STOPPED,
    side' =
      if (main.home != NONE and main.home != here)
        side.set(main.home, { there: true, recs: main.recs })
      else side,
    main' = { home: NONE, recs: madeIn(main.recs, here) },
    // a named home's records were just set aside
    truth' = if (main.home == NONE) forgetting(here) else truth,
    here' = here, phase' = phase, made' = made,
  }

  /// A run of an older build: the field is dropped, nothing is set aside, and what this home does
  /// not list is forgotten.
  action olderRun = all {
    phase == STOPPED,
    main' = { home: NONE, recs: madeIn(main.recs, here) },
    truth' = forgetting(here),
    side' = side, here' = here, phase' = phase, made' = made,
  }

  action step = {
    nondet h = HOMES.oneOf()
    any {
      move(h), startHome, startAdopting, save, switch, dropAside, record, end, idlessRun, olderRun,
      settleAside(h),
    }
  }

  // ---- invariants ---------------------------------------------------------------------------

  /// A record made is in the working file or set aside for its home.
  val nothingLost = HOMES.forall(h =>
    truth.get(h).subseteq(main.recs.union(side.get(h).recs)))

  /// A run works on a file that names its home and holds every record made there.
  val runsOnItsOwnRecords =
    phase == RUNNING implies (main.home == here and truth.get(here).subseteq(main.recs))

  val allInvariants = and {
    nothingLost,
    runsOnItsOwnRecords,
  }

  // ---- scenarios ----------------------------------------------------------------------------

  action start = startAdopting.then(dropAside)
  action toOther = save.then(switch).then(dropAside)

  run aMoveSetsTheRecordsAsideAndAMoveBackRestoresThemTest = {
    init.then(start).then(record).then(end)
      .then(move("b")).then(toOther).expect(main.recs == Set() and side.get("a").there)
      .then(record).then(end)
      .then(move("a")).then(toOther)
      .expect(main.recs == Set({ home: "a", n: 0 }) and not(side.get("a").there))
      .expect(allInvariants)
  }

  run aCrashAfterSettingAsideLosesNothingTest = {
    init.then(start).then(record).then(end).then(move("b")).then(save).then(end)
      .expect(allInvariants)
      .then(move("a")).then(startHome).expect(allInvariants and main.recs.size() == 1)
  }

  run aCrashAfterTheSwitchLeavesTheFieldToDecideTest = {
    init.then(start).then(record).then(end).then(move("b")).then(toOther).then(record).then(end)
      .then(move("a")).then(save).then(switch).then(end)
      .expect(side.get("a").there and allInvariants)
      .then(startHome).expect(not(side.get("a").there) and allInvariants)
  }

  run aRunWithoutAnIdLosesNothingTest = {
    init.then(start).then(record).then(end).then(move("b")).then(idlessRun)
      .expect(allInvariants)
      .then(move("a")).then(start).expect(allInvariants and main.recs.size() == 1)
  }

  run anOlderBuildOnItsOwnHomeKeepsEverythingTest = {
    init.then(start).then(record).then(end).then(olderRun)
      .then(start).expect(allInvariants and main.recs.size() == 1)
  }

  // ---- negative controls --------------------------------------------------------------------

  /// The working file replaced before the records at hand were set aside.
  action switchWithoutSaving = all {
    phase == STOPPED, main.home != here, main.home != NONE,
    main' = { home: here, recs: side.get(here).recs },
    phase' = SWITCHED,
    side' = side, here' = here, truth' = truth, made' = made,
  }

  run switchingWithoutSavingIsFlaggedTest = {
    init.then(start).then(record).then(end).then(move("b")).then(switchWithoutSaving)
      .expect(not(nothingLost))
  }

  /// This home's set-aside file removed before the working file holds it.
  action dropBeforeSwitching = all {
    phase == SAVED,
    side' = side.set(here, NOTHING),
    phase' = STOPPED,
    main' = main, here' = here, truth' = truth, made' = made,
  }

  run droppingBeforeTheSwitchIsFlaggedTest = {
    init.then(start).then(record).then(end).then(move("b")).then(toOther).then(record).then(end)
      .then(move("a")).then(save).then(dropBeforeSwitching).expect(not(nothingLost))
  }

  /// A file that names no home taken as this home's without what was set aside for it.
  action adoptIgnoringAside = all {
    phase == STOPPED, main.home == NONE,
    main' = { home: here, recs: madeIn(main.recs, here) },
    phase' = SWITCHED,
    side' = side, here' = here, truth' = truth, made' = made,
  }

  run adoptingWithoutTheAsideIsFlaggedTest = {
    init.then(start).then(record).then(end).then(move("b")).then(idlessRun).then(move("a"))
      .then(adoptIgnoringAside).then(dropAside).expect(not(runsOnItsOwnRecords))
  }

  run aHalfBuiltBaseOfAFormerHomeIsSettledThereTest = {
    init.then(start).then(record).then(end).then(move("b")).then(toOther)
      .then(settleAside("a")).expect(side.get("a").recs == Set() and allInvariants)
  }

  /// Settled against the listing of the folder in use, which does not have it: the record goes
  /// and the base stays in its own folder, unrecorded.
  action settleAgainstTheCurrentFolder(h: str): bool = all {
    phase == RUNNING, h != here,
    side' = side.set(h, { ...side.get(h), recs: Set() }),
    main' = main, here' = here, phase' = phase, truth' = truth, made' = made,
  }

  run settlingAgainstTheCurrentFolderIsFlaggedTest = {
    init.then(start).then(record).then(end).then(move("b")).then(toOther)
      .then(settleAgainstTheCurrentFolder("a")).expect(not(nothingLost))
  }
}
