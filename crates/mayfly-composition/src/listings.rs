//! Which of the data plane's listings keeps failing, and since when: what `status` and `doctor`
//! say when a host waits silently (recovery, and recording a base as lost, wait for a listing).
//!
//! Kept in memory, per run: an observation that failed to list is no event, and a new run asks
//! again from the start.

use std::sync::{Mutex, MutexGuard, PoisonError};

use mayfly_domain::Millis;
use mayfly_protocol::{IMAGE_LISTING, ObservationKind, ProtocolVersion};

use crate::operator::wire::FailingListing;

/// How often it is said again that recovery waits for the image listing, while that lasts.
const SAY_AGAIN_MS: u64 = 5 * 60 * 1000;

/// The listing that failed on the last pass, when one did.
#[derive(Debug, Default)]
pub struct Listings(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    failing: Option<Failing>,
    /// The session is older than the image listing, so its absence is no failure.
    no_image_listing: bool,
    /// When it was last said that recovery waits.
    said: Option<Millis>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Failing {
    listing: Failed,
    /// The first pass that failed in a row.
    since: Millis,
    /// How many failed in a row.
    passes: u32,
    /// Recovery waited for this listing on the last of them.
    recovery_waits: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failed {
    Vms,
    Images,
}

impl Failed {
    const fn name(self) -> &'static str {
        match self {
            Self::Vms => "vms",
            Self::Images => "images",
        }
    }
}

impl Listings {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new run over a session of `version`: nothing listed yet, and its recovery is to come.
    pub fn new_run(&self, version: ProtocolVersion) {
        *self.state() = State {
            no_image_listing: version < IMAGE_LISTING,
            ..State::default()
        };
    }

    /// Whether to say at `now` that recovery waits for the image listing: the first time, and
    /// every five minutes while it lasts. Pinned by
    /// `tests::should_say_the_wait_again_when_five_minutes_passed`.
    #[must_use]
    pub fn say_waiting(&self, now: Millis) -> bool {
        let mut state = self.state();
        let due = state
            .said
            .is_none_or(|said| now < said || now.get() - said.get() >= SAY_AGAIN_MS);
        if due {
            state.said = Some(now);
        }
        due
    }

    /// Takes in one observation at `now`; anything but a listing is ignored. `waits` is what
    /// recovery made of it: `None` when it does not wait (or is over), else whether it waits for
    /// the image listing (`Recovery::Waiting`); an incomplete VM listing is what it waits for
    /// whenever it waits. A failure keeps the time of the first pass that failed in a row, of the
    /// same listing. Pinned by
    /// `tests::should_keep_the_first_failures_time_when_a_listing_keeps_failing` and
    /// `should_not_blame_the_listing_when_recovery_waits_for_something_else`.
    pub fn observed(&self, kind: &ObservationKind, now: Millis, waits: Option<bool>) {
        let mut state = self.state();
        let listing = match kind {
            ObservationKind::InventoryIncomplete { .. } => Some(Failed::Vms),
            ObservationKind::Inventory {
                image_store: None, ..
            } if !state.no_image_listing => Some(Failed::Images),
            ObservationKind::Inventory { .. } => None,
            _ => return,
        };
        state.failing = listing.map(|listing| {
            let before = state.failing.filter(|before| before.listing == listing);
            Failing {
                listing,
                since: before.map_or(now, |before| before.since),
                passes: before.map_or(1, |before| before.passes.saturating_add(1)),
                recovery_waits: match listing {
                    Failed::Vms => waits.is_some(),
                    Failed::Images => waits == Some(true),
                },
            }
        });
    }

    /// The failing listing as `status` shows it at `now`: at once while recovery waits for it,
    /// else after two passes in a row, as one failed pass may be chance. Pinned by
    /// `tests::should_show_a_failure_after_two_passes_when_nothing_waits_for_it`.
    #[must_use]
    pub fn failing(&self, now: Millis) -> Option<FailingListing> {
        self.state()
            .failing
            .filter(|failing| failing.recovery_waits || failing.passes >= 2)
            .map(|failing| FailingListing {
                listing: failing.listing.name().to_owned(),
                since: failing.since.get(),
                failing_for_secs: now.get().saturating_sub(failing.since.get()) / 1000,
                recovery_waits: failing.recovery_waits,
            })
    }
}

#[cfg(test)]
mod tests {
    use mayfly_protocol::{ImageStoreListing, InventoryGap};

    use super::*;

    fn listing(image_store: Option<ImageStoreListing>) -> ObservationKind {
        ObservationKind::Inventory {
            vms: Vec::new(),
            image_store,
            left: Vec::new(),
            open: Vec::new(),
        }
    }

    #[test]
    fn should_keep_the_first_failures_time_when_a_listing_keeps_failing() {
        // given: a run whose recovery waits for the image listing
        let listings = Listings::default();

        // when: it fails twice
        listings.observed(&listing(None), Millis::new(1_000), Some(true));
        listings.observed(&listing(None), Millis::new(31_000), Some(true));
        let failing = listings.failing(Millis::new(41_000));

        // then: it is named with the first failure's time
        assert_eq!(
            failing,
            Some(FailingListing {
                listing: "images".to_owned(),
                since: 1_000,
                failing_for_secs: 40,
                recovery_waits: true,
            })
        );
    }

    #[test]
    fn should_not_blame_the_listing_when_recovery_waits_for_something_else() {
        // given
        let listings = Listings::default();

        // when: the image listing fails twice while recovery waits for attempts alone
        listings.observed(&listing(None), Millis::new(1_000), Some(false));
        listings.observed(&listing(None), Millis::new(2_000), Some(false));
        let failing = listings.failing(Millis::new(2_000));

        // then
        assert_eq!(failing.map(|f| f.recovery_waits), Some(false));
    }

    #[test]
    fn should_show_a_failure_after_two_passes_when_nothing_waits_for_it() {
        // given: an image listing that failed once
        let listings = Listings::default();
        listings.observed(&listing(None), Millis::new(1_000), None);
        let once = listings.failing(Millis::new(1_000));

        // when: it fails again, then the VM listing fails once, then twice, then all answer
        listings.observed(&listing(None), Millis::new(2_000), None);
        let twice = listings.failing(Millis::new(2_000));
        let gap = ObservationKind::InventoryIncomplete {
            reason: InventoryGap::Deadline,
        };
        listings.observed(&gap, Millis::new(3_000), None);
        let other = listings.failing(Millis::new(3_000));
        listings.observed(&gap, Millis::new(4_000), None);
        let vms = listings.failing(Millis::new(4_000));
        let answered = listing(Some(ImageStoreListing::default()));
        listings.observed(&answered, Millis::new(5_000), None);
        let after = listings.failing(Millis::new(5_000));

        // then
        assert_eq!((once, other, after), (None, None, None));
        assert_eq!(twice.map(|f| f.since), Some(1_000));
        assert_eq!(
            vms.map(|f| (f.listing, f.since)),
            Some(("vms".to_owned(), 3_000))
        );
    }

    #[test]
    fn should_name_no_image_listing_when_the_session_is_older_than_it() {
        // given
        let listings = Listings::default();
        listings.new_run(ProtocolVersion::new(1, 4));

        // when
        listings.observed(&listing(None), Millis::new(1_000), Some(true));

        // then
        assert_eq!(listings.failing(Millis::new(2_000)), None);
    }

    #[test]
    fn should_say_the_wait_again_when_five_minutes_passed() {
        // given
        let listings = Listings::default();

        // when
        let said: Vec<bool> = [1_000, 31_000, 300_999, 301_000, 302_000]
            .into_iter()
            .map(|at| listings.say_waiting(Millis::new(at)))
            .collect();

        // then: at first, then five minutes after that
        assert_eq!(said, [true, false, false, true, false]);
    }

    #[test]
    fn should_forget_the_failure_when_a_new_run_begins() {
        // given
        let listings = Listings::default();
        listings.observed(&listing(None), Millis::new(1_000), Some(true));

        // when
        listings.new_run(IMAGE_LISTING);

        // then
        assert_eq!(listings.failing(Millis::new(2_000)), None);
    }
}
