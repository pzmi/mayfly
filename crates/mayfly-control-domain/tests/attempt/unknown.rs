//! P19's pace: the asks thin out to a bound and never end; the report comes at `T_u2`.

use mayfly_control_domain::attempt::{Reobserve, asks_at, provider_limited};
use mayfly_domain::Millis;

const MINUTE: u64 = 60_000;

#[test]
fn should_thin_out_the_asks_when_an_effect_stays_unknown() {
    // given: the default pace, asked about at 2, 4, 8 and 16 minutes, then every 15
    let pace = Reobserve::default();
    let ages = [0, 1, 2, 3, 4, 7, 8, 15, 16, 30, 31, 45, 46, 16 + 15 * 1_000];

    // when
    let asks: Vec<(u64, u64)> = ages
        .iter()
        .map(|age| asks_at(pace, Millis::new(age * MINUTE)))
        .map(|asks| (asks.due, asks.next.get() / MINUTE))
        .collect();

    // then
    assert_eq!(
        asks,
        [
            (0, 2),
            (0, 2),
            (1, 4),
            (1, 4),
            (2, 8),
            (2, 8),
            (3, 16),
            (3, 16),
            (4, 31),
            (4, 31),
            (5, 46),
            (5, 46),
            (6, 61),
            (1_004, 16 + 15 * 1_001),
        ]
    );
}

#[test]
fn should_name_a_later_instant_when_the_next_ask_is_computed() {
    // given: paces whose first gap is under, at and over the longest
    let paces = [(1, 7), (7, 7), (9, 7), (0, 0)].map(|(first, longest)| Reobserve {
        first: Millis::new(first),
        alert: Millis::new(5),
        longest_gap: Millis::new(longest),
    });

    for pace in paces {
        let mut before = asks_at(pace, Millis::new(0));
        for age in 1..200 {
            // when
            let asks = asks_at(pace, Millis::new(age));

            // then: one more is due exactly when the last answer said so
            assert!(asks.next.get() > age, "{pace:?} at {age}: {asks:?}");
            let expected = before.due + u64::from(before.next.get() == age);
            assert_eq!(asks.due, expected, "{pace:?} at {age}");
            before = asks;
        }
    }
}

#[test]
fn should_report_a_provider_limitation_when_an_effect_is_unknown_for_the_alert_threshold() {
    // given
    let pace = Reobserve::default();

    // when
    let limited =
        [15 * MINUTE - 1, 15 * MINUTE].map(|age| provider_limited(pace, Millis::new(age)));

    // then
    assert_eq!(limited, [false, true]);
}
