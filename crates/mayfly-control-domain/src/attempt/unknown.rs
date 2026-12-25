//! P19's pace (CP-06): when an effect of unknown outcome is looked at again, and when it is
//! reported as one the provider cannot answer. Both are read from the journaled instant the
//! outcome became unknown. Neither says how the effect ended: only an observation does (I10,
//! ADR 0025), so the re-asking has no end, only gaps that grow to a bound. One exception: a
//! verification is asked [`QUESTIONS`] times, and then its VM is given up (CP-17).

use mayfly_domain::Millis;

const MINUTE: u64 = 60_000;

/// The questions after which a guest that answered none of them is given up (CP-17; that it is given up
/// at all is the owner's decision of 2026-12-25, the number the orchestrator's): the first, and two
/// more at the pace below. The last one runs out about six minutes after the first did, unless one is
/// refused before it began. With one more, three such VMs in a row would hardly fall within the breaker's
/// 30 minutes. Pinned by
/// `crates/mayfly-composition/src/attention.rs::should_trip_the_breaker_at_the_third_hung_guest_when_the_pool_runs_one_vm`.
pub const QUESTIONS: u32 = 3;

/// The pace of re-observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reobserve {
    /// `T_u1`: the age of the first ask, and the first gap after it; each later gap doubles.
    pub first: Millis,
    /// `T_u2`: the age from which the effect is reported as a provider limitation.
    pub alert: Millis,
    /// The longest gap between two asks.
    pub longest_gap: Millis,
}

impl Default for Reobserve {
    /// Two minutes, fifteen and fifteen: asked at 2, 4, 8 and 16 minutes, then every fifteen.
    fn default() -> Self {
        Self {
            first: Millis::new(2 * MINUTE),
            alert: Millis::new(15 * MINUTE),
            longest_gap: Millis::new(15 * MINUTE),
        }
    }
}

/// The asks an effect unknown for some time is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asks {
    /// How many are due by now.
    pub due: u64,
    /// The age at which the next one is.
    pub next: Millis,
}

/// The asks due at `age`. Pinned by
/// `tests/attempt/unknown.rs::should_thin_out_the_asks_when_an_effect_stays_unknown`.
#[must_use]
pub fn asks_at(pace: Reobserve, age: Millis) -> Asks {
    let longest = pace.longest_gap.get().max(1);
    let (mut at, mut gap, mut due) = (pace.first.get().max(1), pace.first.get().max(1), 0);
    while at <= age.get() {
        due += 1;
        if gap >= longest {
            // the gaps no longer grow: count the rest at once
            let more = (age.get() - at) / longest;
            due += more;
            at = at.saturating_add((more + 1).saturating_mul(longest));
            break;
        }
        at = at.saturating_add(gap);
        gap = gap.saturating_mul(2);
        if gap > longest {
            gap = longest;
        }
    }
    Asks {
        due,
        next: Millis::new(at),
    }
}

/// Whether an effect unknown for `age` is reported as a provider limitation: nothing observed
/// has answered it for `T_u2`. Its slot stays held, and it is asked about for ever, but for a
/// verification, whose VM is given up after [`QUESTIONS`] of them.
#[must_use]
pub fn provider_limited(pace: Reobserve, age: Millis) -> bool {
    age >= pace.alert
}
