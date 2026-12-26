//! The watch over effects of unknown outcome (P19, CP-06; component level): F47, a provider
//! that never answers, and the pace of the asks.

use mayfly_control::unknown::{UnknownWatch, Watched, ask_again, give_up, limited};
use mayfly_control::{projection::views::PendingEffectRow, queries};
use mayfly_control_domain::Actor;
use mayfly_control_domain::attempt::{
    AttemptCommand, DirectiveKind, DirectiveTag, Fact, Outcome, Phase, QuarantineReason, Reobserve,
    RetireReason,
};
use mayfly_control_domain::image::RunnerVersion;
use mayfly_control_domain::placement::{ImagePlacement, PlacementCommand, placement_instance};
use mayfly_domain::{AttemptId, Deadline, DirectiveId, HostId, ImageDigest, Millis, Sample as _};
use mayfly_testkit::block_on;
use mayfly_testkit::clock::FakeClock;
use mayfly_testkit::failing::attempt_stream;
use mayfly_testkit::fleet::{self, EPOCH, T0, World};
use mayfly_testkit::held::HeldAttempts;
use mayfly_testkit::journal::MemoryJournal;

const MINUTE: u64 = 60_000;

fn pass(kit: &HeldAttempts, watch: &UnknownWatch) -> Watched {
    block_on(watch.pass(&kit.world.journal, kit.now())).unwrap_or_else(|e| panic!("{e}"))
}

fn unknown(kit: &HeldAttempts, n: u128) -> Option<DirectiveId> {
    kit.attempt(n)
        .pending
        .filter(|p| matches!(p.outcome, Outcome::Unknown { .. }))
        .map(|p| p.directive_id)
}

fn directives(rows: &[PendingEffectRow]) -> Vec<DirectiveId> {
    rows.iter().map(|row| row.directive_id).collect()
}

/// F47: the provider answers no listing that says how the effect ended.
#[test]
fn should_hold_the_slot_and_report_when_the_provider_cannot_answer() {
    // given: the guest's verification went unanswered
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    let directive = kit.lose_the_answer(1);
    let watch = UnknownWatch::new(Reobserve::default());
    let events = kit.world.stream(&attempt_stream(1)).len();

    // when: a day of a pass a minute, each ask answered by a listing, every other incomplete
    let (mut asks, mut reported) = (Vec::new(), Vec::new());
    for minute in 1..=24 * 60 {
        kit.pass_time(Millis::new(MINUTE));
        let watched = pass(&kit, &watch);
        if watched.ask {
            asks.push(minute);
            kit.ask_and_list(asks.len() % 2 == 0);
        }
        if !watched.newly_limited.is_empty() {
            reported.push((minute, directives(&watched.newly_limited)));
        }
    }

    // then: asked for ever at growing gaps, reported once, and nothing recorded or released
    assert_eq!(asks[..6], [2, 4, 8, 16, 31, 46]);
    assert_eq!(asks.len(), 4 + (24 * 60 - 16) / 15);
    assert_eq!(reported, [(15, vec![directive])]);
    assert_eq!(unknown(&kit, 1), Some(directive));
    assert_eq!(kit.world.stream(&attempt_stream(1)).len(), events);
    assert!(kit.host().leases.contains_key(&AttemptId::from_u128(1)));
    assert!(kit.has_vm(1));
    let (rows, _) =
        block_on(queries::pending_effects(&kit.world.journal)).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(limited(&rows, Reobserve::default(), kit.now()).len(), 1);
}

/// CP-35: nothing is wrong with the provider, which was asked nothing.
#[test]
fn should_report_the_folder_and_no_silent_provider_when_a_folder_stays_away() {
    // given: a check that began nothing, since its VM's folder could not be read
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    let deadline = Deadline::after(kit.now(), Millis::new(MINUTE));
    let first = DirectiveId::from_u128(0xF01D);
    for body in [
        AttemptCommand::IssueNext {
            directive_id: first,
            deadline,
        },
        AttemptCommand::RecordDirectiveSent {
            directive_id: first,
            deadline,
        },
    ] {
        kit.world.attempt(1, body);
    }
    let away_since = kit.now();
    kit.world.observe(
        1,
        Fact::NotBegun {
            directive_id: first,
        },
    );
    let watch = UnknownWatch::new(Reobserve::default());

    // when: a day of a pass a minute, and every check asked again begins nothing either
    let (mut asked, mut reported, mut named) = (0, 0, 0);
    for _ in 1..=24 * 60 {
        kit.pass_time(Millis::new(MINUTE));
        let watched = ask_what_is_due(&mut kit, &watch);
        assert!(watched.spent.is_empty());
        assert!(watched.next_due.is_some_and(|due| due > kit.now()));
        reported += watched.newly_limited.len();
        named += watched.folder_unseen.len();
        if !watched.again.is_empty() {
            asked += 1;
            let directive_id = unknown(&kit, 1).unwrap_or_else(|| panic!("no question"));
            kit.world.observe(1, Fact::NotBegun { directive_id });
        }
    }

    // then: asked at the pace of the listings, never reported as the provider's, and away since the first
    let (rows, _) =
        block_on(queries::pending_effects(&kit.world.journal)).unwrap_or_else(|e| panic!("{e}"));
    let fleet = block_on(queries::fleet(&kit.world.journal)).unwrap_or_else(|e| panic!("{e}"));
    let unseen: Vec<_> = fleet.attempts.values().map(|row| row.home_unseen).collect();
    assert_eq!(asked, 4 + (24 * 60 - 16) / 15);
    assert_eq!((reported, named), (0, 24 * 60));
    assert!(limited(&rows, Reobserve::default(), kit.now()).is_empty());
    assert_eq!(unseen, [Some(away_since)]);
    assert_eq!(kit.attempt(1).phase, Phase::Verifying);
}

/// Asks each read again that `watch` names, and the relay sends it with two minutes to answer.
fn ask_what_is_due(kit: &mut HeldAttempts, watch: &UnknownWatch) -> Watched {
    let watched = pass(kit, watch);
    for row in &watched.again {
        block_on(ask_again(kit.store(), EPOCH, row)).unwrap_or_else(|e| panic!("{e}"));
        let directive_id = unknown(kit, 1).unwrap_or_else(|| panic!("no question"));
        assert_ne!(directive_id, row.directive_id);
        let deadline = Deadline::after(kit.now(), Millis::new(2 * MINUTE));
        kit.world.attempt(
            1,
            AttemptCommand::RecordDirectiveSent {
                directive_id,
                deadline,
            },
        );
    }
    watched
}

/// What a pass a minute did about attempt 1, whose guest never answers: the minutes it was asked again,
/// the minute it was given up, and how often it was reported. A new run takes over at each of `runs`.
fn left_silent(
    kit: &mut HeldAttempts,
    minutes: u64,
    runs: &[u64],
) -> (Vec<u64>, Option<u64>, usize) {
    let mut watch = UnknownWatch::new(Reobserve::default());
    let (mut asked, mut given_up, mut reported) = (Vec::new(), None, 0);
    for minute in 1..=minutes {
        kit.pass_time(Millis::new(MINUTE));
        if runs.contains(&minute) {
            watch = UnknownWatch::new(Reobserve::default());
        }
        let watched = ask_what_is_due(kit, &watch);
        if !watched.again.is_empty() {
            asked.push(minute);
        }
        for row in &watched.spent {
            let done = block_on(give_up(kit.store(), EPOCH, row));
            assert_eq!((done, given_up.replace(minute)), (Ok(true), None));
        }
        reported += watched.newly_limited.len();
    }
    (asked, given_up, reported)
}

#[test]
fn should_give_the_vm_up_after_the_third_question_when_the_guest_never_answers() {
    // given
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.lose_the_answer(1);

    // when: an hour of a pass a minute; then its VM is worked off, and the guest answers after all
    let watched = left_silent(&mut kit, 60, &[]);
    let given_up = kit.attempt(1);
    let done: Vec<_> = kit.work_off(1).iter().map(DirectiveKind::tag).collect();

    // then: two more questions, never while an answer may still come, and at the pace of the
    // listings; given up once the last one's time is over, before it would be reported
    assert_eq!(watched, (vec![2, 5], Some(8), 0));
    assert_eq!(
        (given_up.phase, given_up.retire_reason),
        (Phase::Retiring, Some(RetireReason::StageFailed))
    );
    assert_eq!(done.last(), Some(&DirectiveTag::DeleteVm));
    assert!(!kit.has_vm(1));
}

#[test]
fn should_give_a_vm_up_at_the_same_pace_when_mayfly_restarts_in_between() {
    // given
    let silent = |runs: &[u64]| {
        let mut kit = HeldAttempts::new();
        kit.appear(1);
        kit.lose_the_answer(1);
        left_silent(&mut kit, 30, runs)
    };

    // when: one run throughout, and another run each minute
    let (one, many) = (silent(&[]), silent(&(1..=30).collect::<Vec<_>>()));

    // then
    assert_eq!(one, many);
    assert_eq!(one.1, Some(8));
}

#[test]
fn should_ask_an_export_again_for_ever_when_nobody_answers() {
    // given: an export of a retiring attempt, whose answer was lost
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.world.attempt(
        1,
        AttemptCommand::RequestRetirement {
            reason: RetireReason::Drain,
        },
    );
    kit.lose_the_answer(1);

    // when: a day, with another run after twelve hours and ten minutes
    let (asked, given_up, reported) = left_silent(&mut kit, 24 * 60, &[730]);

    // then: at the pace, which the new run keeps; reported once a run
    assert_eq!(asked[..6], [2, 5, 8, 16, 31, 46]);
    assert_eq!(asked.len(), 4 + (24 * 60 - 16) / 15);
    assert_eq!((given_up, reported), (None, 2));
}

#[test]
fn should_wait_for_the_later_of_pace_and_deadline_when_a_read_went_unanswered() {
    // given: a verification that has just run out, whose next question is due in two minutes
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.lose_the_answer(1);
    let watch = UnknownWatch::new(Reobserve::default());
    let lost = kit.now();
    let due = |kit: &HeldAttempts, watched: Watched| {
        let named = watched.again.len() + watched.spent.len();
        let due = watched.next_due.map_or(0, Millis::get);
        (named, due - kit.now().get())
    };

    // when: at once; asked at two minutes, with two more to answer; and a second past that time
    let first = due(&kit, pass(&kit, &watch));
    kit.pass_time(Millis::new(2 * MINUTE));
    let _ = ask_what_is_due(&mut kit, &watch);
    kit.pass_time(Millis::new(2 * MINUTE + 1_000));
    let answer_may_come = due(&kit, pass(&kit, &watch));

    // then: the pace is waited for while it is the later, not the grace of the last answer; and that
    // grace, five seconds, while the pace has already come
    assert_eq!(kit.now(), Millis::new(lost.get() + 4 * MINUTE + 1_000));
    assert_eq!(first, (0, 2 * MINUTE));
    assert_eq!(answer_may_come, (0, 4_000));
}

#[test]
fn should_give_up_once_when_two_workers_try() {
    // given: the last question's time is over
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.lose_the_answer(1);
    let _ = left_silent(&mut kit, 7, &[]);
    let watch = UnknownWatch::new(Reobserve::default());
    kit.pass_time(Millis::new(MINUTE));
    let named = pass(&kit, &watch).spent;
    let events = kit.world.stream(&attempt_stream(1)).len();

    // when
    let given_up = [&named[0]; 2].map(|row| block_on(give_up(kit.store(), EPOCH, row)));

    // then: both hear that it was done, and it was done once
    assert_eq!(given_up, [Ok(true), Ok(true)]);
    assert_eq!(kit.world.stream(&attempt_stream(1)).len(), events + 2);
}

#[test]
fn should_name_a_read_until_it_was_asked_again_when_a_pass_could_not() {
    // given: a verification due
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.lose_the_answer(1);
    let watch = UnknownWatch::new(Reobserve::default());
    kit.pass_time(Millis::new(2 * MINUTE));

    // when: two passes ask nothing; then it is asked, and again by a second worker
    let named = [pass(&kit, &watch).again, pass(&kit, &watch).again];
    let asked =
        [&named[0][0], &named[1][0]].map(|row| block_on(ask_again(kit.store(), EPOCH, row)));
    let after = pass(&kit, &watch).again;
    kit.pass_time(Millis::new(20 * MINUTE));
    let unsent = pass(&kit, &watch).again;

    // then: one new directive, whoever asks, and none while it was not sent
    assert_eq!(named[0], named[1]);
    assert_eq!(asked, [Ok(()), Ok(())]);
    assert_eq!([after, unsent], [[], []]);
    let issued = kit
        .world
        .stream(&attempt_stream(1))
        .iter()
        .filter(|e| e.kind.event_type.as_str() == "directive_issued")
        .count();
    assert_eq!(issued, 4);
}

#[test]
fn should_give_the_slot_back_when_the_stopped_vm_of_an_unanswered_verification_is_listed() {
    // given: two guests that hang, their VMs stopped by hand: of the first nothing was reported, of the
    // second it was while its answer could still come
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.lose_the_answer(1);
    kit.appear(2);
    let (directive_id, deadline) = (DirectiveId::from_u128(0xF2), Deadline::at(kit.now()));
    for body in [
        AttemptCommand::IssueNext {
            directive_id,
            deadline,
        },
        AttemptCommand::RecordDirectiveSent {
            directive_id,
            deadline,
        },
    ] {
        kit.world.attempt(2, body);
    }
    kit.world.observe(2, Fact::VmObservedStopped);
    kit.world
        .attempt(2, AttemptCommand::RecordDirectiveTimeout { directive_id });
    kit.halt(1);
    let watch = UnknownWatch::new(Reobserve::default());

    // when: an incomplete listing, then a complete one; what is left is worked off
    kit.list(None, false);
    let after_none = [1, 2].map(|n| kit.attempt(n).phase);
    kit.list(None, true);
    let retired = [1, 2].map(|n| (kit.attempt(n).phase, kit.attempt(n).retire_reason));
    let due = pass(&kit, &watch);
    let done = [1, 2].map(|n| {
        kit.work_off(n)
            .iter()
            .map(DirectiveKind::tag)
            .collect::<Vec<_>>()
    });

    // then: an observation retired them, no longer asked about, and the VMs are deleted, not
    // quarantined
    assert_eq!(after_none, [Phase::Verifying; 2]);
    assert_eq!(
        retired,
        [(Phase::Retiring, Some(RetireReason::VmStopped)); 2]
    );
    assert_eq!(due.again, []);
    assert_eq!(done, [[DirectiveTag::DeleteVm], [DirectiveTag::DeleteVm]]);
    assert!(![1, 2].into_iter().any(|n| kit.has_vm(n)));
}

#[test]
fn should_stop_asking_when_an_observation_answers() {
    // given: a quarantine's stop of unknown outcome, asked about once
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.quarantine(1, QuarantineReason::ForensicRetention);
    kit.lose_the_answer(1);
    let watch = UnknownWatch::new(Reobserve::default());
    kit.pass_time(Millis::new(2 * MINUTE));
    assert!(pass(&kit, &watch).ask);

    // when: a complete listing shows the VM still running
    kit.ask_and_list(true);
    kit.pass_time(Millis::new(60 * MINUTE));
    let after = pass(&kit, &watch);

    // then
    assert_eq!(unknown(&kit, 1), None);
    assert_eq!(after, Watched::default());
}

#[test]
fn should_ask_once_more_when_a_run_restarts() {
    // given: an effect asked about at two and four minutes
    let mut kit = HeldAttempts::new();
    kit.appear(1);
    kit.lose_the_answer(1);
    let watch = UnknownWatch::new(Reobserve::default());
    let since = kit.now().get();
    let mut asked = 0;
    for _ in 0..5 {
        kit.pass_time(Millis::new(MINUTE));
        asked += u32::from(pass(&kit, &watch).ask);
    }

    // when: a new run, twice in the same instant
    let next_run = UnknownWatch::new(Reobserve::default());
    let passes = [pass(&kit, &next_run), pass(&kit, &next_run)];

    // then: one ask, and the next at eight minutes as before
    assert_eq!(asked, 2);
    assert_eq!(passes.each_ref().map(|p| p.ask), [true, false]);
    let due = Some(Millis::new(since + 8 * MINUTE));
    assert_eq!(passes.each_ref().map(|p| p.next_due), [due; 2]);
}

#[test]
fn should_ask_once_when_several_effects_are_due() {
    // given: two unknown effects, a minute apart
    let mut kit = HeldAttempts::new();
    for n in [1, 2] {
        kit.appear(n);
        kit.lose_the_answer(n);
        kit.pass_time(Millis::new(MINUTE));
    }
    let watch = UnknownWatch::new(Reobserve::default());

    // when
    kit.pass_time(Millis::new(10 * MINUTE));
    let watched = pass(&kit, &watch);
    let ask = kit.inventories.ask(kit.now(), EPOCH);

    // then: one listing for both, and the next look is at the first report
    assert!(watched.ask && !pass(&kit, &watch).ask);
    assert_eq!(ask.attempt, None);
    let first_report = kit.now().get() + 3 * MINUTE;
    assert_eq!(watched.next_due, Some(Millis::new(first_report)));
}

/// Records an image's pull whose deadline passed unanswered at [`T0`].
fn lost_pull(world: &mut World<'_>) -> (String, DirectiveId) {
    let instance = placement_instance(&HostId::sample(), &ImageDigest::sample());
    let pull = DirectiveId::from_u128(0xF1);
    let deadline = Deadline::at(T0);
    for body in [
        PlacementCommand::RequestPlacement {
            host_id: HostId::sample(),
            digest: ImageDigest::sample(),
            runner_version: RunnerVersion::new(2, 330, 0),
        },
        PlacementCommand::IssueDirective {
            directive_id: pull,
            deadline,
            pins: Vec::new(),
        },
        PlacementCommand::RecordSent {
            directive_id: pull,
            deadline,
        },
        PlacementCommand::RecordOutcomeUnknown { directive_id: pull },
    ] {
        let policy = "placement_manager";
        let recorded =
            world.command::<ImagePlacement>(&instance, Actor::Automation { policy }, body);
        assert_eq!(recorded, Ok(()));
    }
    (instance, pull)
}

#[test]
fn should_ask_on_when_the_clock_was_set_back() {
    // given: a pull unknown since T0, asked about at the pace, and a clock then set back by six hours, before
    // T0; and a run that begins with such a clock
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = fleet::store(&journal, &clock);
    let _pull = lost_pull(&mut World::new(&store));
    let (watch, begun_late) = (
        UnknownWatch::new(Reobserve::default()),
        UnknownWatch::new(Reobserve::default()),
    );
    let at = |watch: &UnknownWatch, now: u64| {
        block_on(watch.pass(&journal, Millis::new(now))).unwrap_or_else(|e| panic!("{e}"))
    };
    let back = T0.get() - 6 * 60 * MINUTE;
    let before = [2, 4].map(|minute| at(&watch, T0.get() + minute * MINUTE).ask);

    // when: a pass each minute of the next hour, by that clock
    let first = at(&watch, back);
    let asks = |watch| {
        let minutes = 1..=60_u64;
        minutes
            .filter(|minute| at(watch, back + minute * MINUTE).ask)
            .collect::<Vec<_>>()
    };
    let asked = asks(&watch);
    let late = (at(&begun_late, back).ask, asks(&begun_late));

    // then: at once, and then at the longest gap
    let longest = Reobserve::default().longest_gap.get();
    let every: Vec<u64> = (1..=60)
        .filter(|minute| (minute * MINUTE).is_multiple_of(longest))
        .collect();
    assert_eq!(before, [true, true]);
    assert!(first.ask);
    assert_eq!(first.next_due, Some(Millis::new(back + longest)));
    assert!(!every.is_empty());
    assert_eq!(asked, every);
    assert_eq!(late, (true, every));
}

#[test]
fn should_ask_for_a_placement_when_its_outcome_is_unknown() {
    // given
    let journal = MemoryJournal::new();
    let clock = FakeClock::at(T0);
    let store = fleet::store(&journal, &clock);
    let mut world = World::new(&store);
    let (instance, pull) = lost_pull(&mut world);
    let watch = UnknownWatch::new(Reobserve::default());
    let at = |minutes: u64| {
        let now = Millis::new(T0.get() + minutes * MINUTE);
        block_on(watch.pass(&journal, now)).unwrap_or_else(|e| panic!("{e}"))
    };

    // when
    let asks: Vec<u64> = (0..=16).filter(|minute| at(*minute).ask).collect();
    let after = at(20);
    let policy = "observation_inbox";
    let settled = world.command::<ImagePlacement>(
        &instance,
        Actor::Automation { policy },
        PlacementCommand::RecordNotApplied { directive_id: pull },
    );
    assert_eq!(settled, Ok(()));
    let once_settled = at(60);

    // then: at the pace of an attempt's effect, for that directive, until it is settled
    assert_eq!(asks, [2, 4, 8, 16]);
    assert_eq!(after.placements, [pull].into());
    assert_eq!(after.newly_limited, Vec::new());
    assert_eq!(once_settled, Watched::default());
}
