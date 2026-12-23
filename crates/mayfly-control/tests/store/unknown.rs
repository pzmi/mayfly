//! The watch over effects of unknown outcome (P19, CP-06; component level): F47, a provider
//! that never answers, and the pace of the asks.

use mayfly_control::unknown::{UnknownWatch, Watched, limited};
use mayfly_control::{projection::views::PendingEffectRow, queries};
use mayfly_control_domain::attempt::{Outcome, QuarantineReason, Reobserve};
use mayfly_domain::{AttemptId, DirectiveId, Millis};
use mayfly_testkit::block_on;
use mayfly_testkit::failing::attempt_stream;
use mayfly_testkit::fleet::EPOCH;
use mayfly_testkit::held::HeldAttempts;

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
