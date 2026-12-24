//! The pool's own rules (`doc/domain-model.md` §6.2): the breaker (I27), the verified pin,
//! configuration revisions, `min_prepared`'s default and the run-epoch fence (I18).

use mayfly_control_domain::pool::{
    ConfigurePool, MIN_PREPARED_DEFAULT, PoolCommand, PoolEvent, TripReason, terms,
};
use mayfly_domain::{EventId, ImageDigest};

use super::support::{
    OPERATOR, POLICY, apply, at, auto, auto_at, configure, digest, failure, outcome, pin, reach,
    runner_version_expired,
};

#[test]
fn should_close_the_terms_when_the_runner_version_trips_the_breaker() {
    // given: one failure in the window, below the threshold of 3
    let state = reach([configure(1, None), pin(), failure(1, 1_000)]);
    let open = terms(&state);

    // when
    let (tripped, events) =
        apply(&state, auto(runner_version_expired(2_000))).unwrap_or_else(|r| panic!("{r:?}"));
    let (_, again) =
        apply(&tripped, auto(runner_version_expired(3_000))).unwrap_or_else(|r| panic!("{r:?}"));

    // then: P18 trips whatever the count, names its reason, and closes the terms
    assert!(matches!(
        events.as_slice(),
        [PoolEvent::PoolBreakerTripped(t)]
            if t.reason == Some(TripReason::RunnerVersion) && t.failures == 1
    ));
    assert!(again.is_empty(), "a tripped breaker trips once");
    let closed = terms(&tripped);
    assert!(open.is_some_and(|t| t.open));
    assert!(closed.is_some_and(|t| !t.open));
    assert!(closed.map(|t| t.revision) > open.map(|t| t.revision));
    assert_eq!(
        outcome(
            &tripped,
            auto(PoolCommand::ResetBreaker { digest: digest() })
        ),
        "operator_only"
    );
}

#[test]
fn should_default_min_prepared_to_zero_when_the_configuration_names_none() {
    // given
    let state = reach([]);

    // when
    let (configured, _) =
        apply(&state, auto(configure(1, None))).unwrap_or_else(|r| panic!("{r:?}"));
    let (overridden, _) =
        apply(&configured, auto(configure(2, Some(2)))).unwrap_or_else(|r| panic!("{r:?}"));

    // then: ADR 0028, macOS pools included
    assert_eq!(MIN_PREPARED_DEFAULT, 0);
    assert_eq!(configured.config.map(|c| c.min_prepared), Some(0));
    assert_eq!(overridden.config.map(|c| c.min_prepared), Some(2));
}

#[test]
fn should_refuse_a_configuration_when_its_revision_is_not_newer() {
    // given
    let state = reach([configure(3, None)]);

    // when
    let same = outcome(&state, auto(configure(3, None)));
    let older = outcome(&state, auto(configure(2, None)));

    // then
    assert_eq!(same, "stale_revision");
    assert_eq!(older, "stale_revision");
}

#[test]
fn should_refuse_a_pin_when_the_image_is_not_verified() {
    // given
    let state = reach([configure(1, None)]);

    // when
    let unverified = outcome(
        &state,
        auto(PoolCommand::PinImage {
            digest: digest(),
            verified_ref: None,
        }),
    );

    // then
    assert_eq!(unverified, "image_not_verified");
    assert!(
        terms(&state).is_some_and(|t| !t.open),
        "no pin, no admission"
    );
    let (pinned, _) = apply(&state, auto(pin())).unwrap_or_else(|r| panic!("{r:?}"));
    assert!(terms(&pinned).is_some_and(|t| t.open));
}

#[test]
fn should_trip_at_the_threshold_and_count_nothing_more_when_failures_repeat() {
    // given: threshold 3 in a ten-minute window
    let state = reach([
        configure(1, None),
        pin(),
        failure(1, 1_000),
        failure(2, 2_000),
    ]);

    // when
    let (tripped, events) =
        apply(&state, auto(failure(3, 3_000))).unwrap_or_else(|r| panic!("{r:?}"));
    let (after, more) =
        apply(&tripped, auto(failure(4, 4_000))).unwrap_or_else(|r| panic!("{r:?}"));

    // then
    assert!(
        matches!(events.as_slice(), [PoolEvent::AttemptFailureCounted(_), PoolEvent::PoolBreakerTripped(t)] if t.failures == 3)
    );
    assert!(
        more.is_empty(),
        "a tripped breaker counts nothing: the count stays bounded"
    );
    assert_eq!(
        after.breakers.get(&digest()).map(|b| b.failures.len()),
        Some(3)
    );
    let repeat = apply(&state, auto(failure(2, 2_500)))
        .unwrap_or_else(|r| panic!("{r:?}"))
        .1;
    assert!(repeat.is_empty(), "one attempt is counted once");
}

/// The breaker after `failures` of two attempts under a threshold of two, counted in this order.
fn counted(failures: &[(u128, u64)]) -> (bool, Vec<u64>) {
    let PoolCommand::ConfigurePool(config) = configure(1, None) else {
        panic!("not a configuration")
    };
    let configured = PoolCommand::ConfigurePool(ConfigurePool {
        breaker_threshold: 2,
        ..config
    });
    let state = reach(
        [configured, pin()]
            .into_iter()
            .chain(failures.iter().map(|(n, at)| failure(*n, *at))),
    );
    state
        .breakers
        .get(&digest())
        .map_or((false, Vec::new()), |b| {
            let kept = b.failures.iter().map(|f| f.at.get()).collect();
            (b.tripped_at.is_some(), kept)
        })
}

#[test]
fn should_not_trip_when_failures_a_window_apart_are_counted_newest_first() {
    // given: two failures exactly the ten-minute window apart, each stream read in its own time

    // when
    let (in_order, newest_first) = (
        counted(&[(1, 0), (2, 600_000)]),
        counted(&[(2, 600_000), (1, 0)]),
    );

    // then
    assert_eq!(in_order, (false, vec![600_000]));
    assert_eq!(newest_first, (false, vec![600_000]));
}

#[test]
fn should_trip_when_failures_in_one_window_are_counted_in_any_order() {
    // given: two failures just inside the window

    // when
    let (in_order, newest_first) = (
        counted(&[(1, 0), (2, 599_999)]),
        counted(&[(2, 599_999), (1, 0)]),
    );

    // then
    assert!(in_order.0 && newest_first.0);
}

#[test]
fn should_not_trip_when_failures_fall_outside_the_window() {
    // given: two failures, the second eleven minutes after the first
    let state = reach([
        configure(1, None),
        pin(),
        failure(1, 0),
        failure(2, 660_000),
    ]);

    // when
    let (state, events) =
        apply(&state, auto(failure(3, 700_000))).unwrap_or_else(|r| panic!("{r:?}"));

    // then: only two are inside the window
    assert_eq!(events.len(), 1);
    assert_eq!(
        state.breakers.get(&digest()).map(|b| b.failures.len()),
        Some(2)
    );
}

#[test]
fn should_count_a_failure_only_when_it_is_read_within_a_window() {
    // given: a window of ten minutes, a failure at one second, and when it is read
    let state = reach([configure(1, None), pin()]);
    let cases = [
        ("at once", 1_000, 1),
        ("exactly a window later", 601_000, 1),
        ("just over a window later", 601_001, 0),
        ("sixty days later", 5_184_000_000, 0),
        ("after the clock went back", 0, 1),
    ];

    for (name, now, want) in cases {
        // when
        let (_, events) =
            apply(&state, auto_at(now, failure(1, 1_000))).unwrap_or_else(|r| panic!("{r:?}"));

        // then
        assert_eq!(events.len(), want, "{name}: {events:?}");
    }
}

#[test]
fn should_close_the_terms_when_the_breaker_of_the_pin_trips() {
    // given
    let state = reach([configure(1, None), pin()]);
    let open = terms(&state);

    // when
    let tripped = reach([
        configure(1, None),
        pin(),
        failure(1, 1_000),
        failure(2, 2_000),
        failure(3, 3_000),
    ]);

    // then: the terms close at a higher revision, which the Host must apply
    let closed = terms(&tripped);
    assert!(open.is_some_and(|t| t.open));
    assert!(closed.is_some_and(|t| !t.open));
    assert!(closed.map(|t| t.revision) > open.map(|t| t.revision));
}

#[test]
fn should_stay_closed_when_a_tripped_image_is_pinned_again() {
    // given: the image's breaker tripped, then the pool pinned to another image
    let tripped = reach([
        configure(1, None),
        pin(),
        failure(1, 1_000),
        failure(2, 2_000),
        failure(3, 3_000),
    ]);
    let other = ImageDigest::new(&format!("sha256:{}", "b".repeat(64)));
    let other = PoolCommand::PinImage {
        digest: other.unwrap_or_else(|e| panic!("{e}")),
        verified_ref: Some(EventId::from_u128(0xE2)),
    };
    let (moved, _) = apply(&tripped, auto(other)).unwrap_or_else(|r| panic!("{r:?}"));

    // when
    let (back, _) = apply(&moved, auto(pin())).unwrap_or_else(|r| panic!("{r:?}"));
    let (reset, _) = apply(
        &back,
        at(1, OPERATOR, PoolCommand::ResetBreaker { digest: digest() }),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));

    // then: the trip is the image's, whatever is pinned meanwhile; only the reset ends it
    let open = [&moved, &back, &reset].map(|state| terms(state).map(|t| t.open));
    assert_eq!(open, [Some(true), Some(false), Some(true)]);
}

#[test]
fn should_reset_only_by_an_operator_when_a_breaker_is_tripped() {
    // given
    let tripped = reach([
        configure(1, None),
        pin(),
        failure(1, 1_000),
        failure(2, 2_000),
        failure(3, 3_000),
    ]);

    // when
    let by_automation = outcome(
        &tripped,
        auto(PoolCommand::ResetBreaker { digest: digest() }),
    );
    let (reset, _) = apply(
        &tripped,
        at(1, OPERATOR, PoolCommand::ResetBreaker { digest: digest() }),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));

    // then
    assert_eq!(by_automation, "operator_only");
    assert!(terms(&reset).is_some_and(|t| t.open));
    assert!(!reset.breakers.contains_key(&digest()));
}

#[test]
fn should_refuse_an_older_run_epoch_when_a_newer_one_was_accepted() {
    // given
    let state = reach([configure(1, None), pin()]);

    // when
    let (newer, events) =
        apply(&state, at(2, POLICY, PoolCommand::PausePool)).unwrap_or_else(|r| panic!("{r:?}"));

    // then
    assert!(matches!(events.first(), Some(PoolEvent::PoolEpochAdvanced(e)) if e.epoch.get() == 2));
    assert_eq!(
        outcome(&newer, at(1, POLICY, PoolCommand::ResumePool)),
        "stale_run"
    );
    assert_eq!(
        outcome(&newer, at(2, POLICY, PoolCommand::ResumePool)),
        "accepted"
    );
}
