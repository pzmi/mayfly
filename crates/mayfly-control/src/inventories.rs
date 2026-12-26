//! What the last listing the control plane asked for said (CP-06): the evidence an operator's
//! release of a quarantined VM rests on (I25, KER-10F), and the asks for a new listing.
//!
//! **Asked for, so dated.** An observation's own time is the data plane's clock, for display
//! only. What bounds a listing's age is its ask: the data plane answers a `ReportInventory` with
//! a listing it starts after receiving it (pinned by `mayfly-data`'s
//! `tests/executor/main.rs::should_answer_with_a_later_listing_when_asked_during_one`), so a
//! listing is newer than the instant it was asked at, by the control plane's own clock. A
//! listing nobody asked for proves no absence; what it lists still counts against one.
//!
//! **Memory of one run.** Full listings are not journaled, only the facts each attempt draws
//! from them (`crate::inbox`); a new run starts with none ([`Inventories::restart`]) and the
//! release is refused until a listing is asked for and answered. A resolution journals the
//! observation's id.
//!
//! The model is `formal/quarantine.qnt` (`listing`, `askedAt`, `proves`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};

use mayfly_domain::{Deadline, DirectiveId, Epoch, HostId, Millis, ObservationId};
use mayfly_protocol::{Directive, DirectiveKind, Observation, ObservationKind, OpenEffect};

use crate::ids::derive;

const ID_DOMAIN: &[u8] = b"mayfly-inventory-ask-v1\n";

/// How long the data plane has to find a clean listing.
pub const INVENTORY_DEADLINE: Millis = Millis::new(60_000);

/// Asks remembered while unanswered: the newest of them. A forgotten one's answer counts as a
/// listing nobody asked for.
const MAX_ASKS: usize = 16;

/// Why no listing proves a VM absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotProven {
    /// No listing asked for in this run was answered yet.
    NoListing,
    /// The last one was incomplete: it says nothing of what it does not list (I25).
    Incomplete,
    /// The last one was asked for before the case opened, or at that very instant.
    OlderThanCase,
    /// It lists the VM.
    Listed,
}

impl NotProven {
    /// Every code.
    pub const CODES: [&str; 4] = [
        Self::NoListing.code(),
        Self::Incomplete.code(),
        Self::OlderThanCase.code(),
        Self::Listed.code(),
    ];

    /// Its fixed `snake_case` code, an operator command's refusal.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoListing => "no_listing",
            Self::Incomplete => "listing_incomplete",
            Self::OlderThanCase => "listing_older_than_case",
            Self::Listed => "vm_listed",
        }
    }
}

#[derive(Debug)]
struct Listing {
    observation_id: ObservationId,
    asked_at: Millis,
    /// The names it lists, and those any listing after it did; `None` when it is incomplete.
    names: Option<BTreeSet<String>>,
}

#[derive(Debug, Clone)]
struct Ask {
    number: u64,
    at: Millis,
    /// The image directives whose outcome was known to be unknown when it was made.
    unknown: BTreeSet<DirectiveId>,
}

#[derive(Debug, Default)]
struct Held {
    asks: BTreeMap<DirectiveId, Ask>,
    /// How many asks this run made: their order, which no clock says.
    made: u64,
    listing: Option<Listing>,
    /// What the latest complete listing named as still open.
    open: Vec<OpenEffect>,
    /// The VMs it lists.
    vms: BTreeSet<String>,
}

/// The listings of one host in this run.
#[derive(Debug)]
pub struct Inventories {
    host: HostId,
    held: Mutex<Held>,
}

impl Inventories {
    /// None yet, of `host`.
    #[must_use]
    pub fn new(host: HostId) -> Self {
        Self {
            host,
            held: Mutex::default(),
        }
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The host they are of.
    #[must_use]
    pub const fn host(&self) -> &HostId {
        &self.host
    }

    /// A new run: its session answers no ask of an older one, and nothing is known.
    pub fn restart(&self) {
        *self.held() = Held::default();
    }

    /// The `ReportInventory` to send at `now` under `epoch`, remembered as asked at `now`.
    #[must_use]
    pub fn ask(&self, now: Millis, epoch: Epoch) -> Directive {
        self.ask_for(now, epoch, BTreeSet::new())
    }

    /// [`Self::ask`], made while the outcomes of the image directives `unknown` were known to be
    /// unknown: its answer settles those ([`Self::settles`]). Its id is made of the host, the epoch and
    /// how many asks the run made: made of the time, a clock set back would give it the id of an older
    /// one, which the host answers with the old listing. Pinned by
    /// `tests::should_make_another_id_when_the_clock_stands_still_or_goes_back`.
    #[must_use]
    pub fn ask_for(&self, now: Millis, epoch: Epoch, unknown: BTreeSet<DirectiveId>) -> Directive {
        let mut held = self.held();
        held.made = held.made.saturating_add(1);
        let number = held.made;
        let directive_id = DirectiveId::from_u128(derive(
            ID_DOMAIN,
            &[
                self.host.as_str().as_bytes(),
                &epoch.get().to_be_bytes(),
                &number.to_be_bytes(),
            ],
        ));
        let ask = Ask {
            number,
            at: now,
            unknown,
        };
        held.asks.insert(directive_id, ask);
        while held.asks.len() > MAX_ASKS {
            let oldest = held
                .asks
                .iter()
                .min_by_key(|(_, ask)| ask.number)
                .map(|(id, _)| *id);
            if let Some(oldest) = oldest {
                held.asks.remove(&oldest);
            }
        }
        Directive {
            directive_id,
            epoch,
            issued_in: None,
            attempt: None,
            deadline: Deadline::after(now, INVENTORY_DEADLINE),
            kind: DirectiveKind::ReportInventory,
        }
    }

    /// How many asks this run made so far.
    #[must_use]
    pub fn made(&self) -> u64 {
        self.held().made
    }

    /// Which of the run's asks `observation` answers, from 1; `None` for a listing nobody asked for.
    /// Read before [`Self::observed`] takes the ask.
    #[must_use]
    pub fn answered(&self, observation: &Observation) -> Option<u64> {
        let answers = observation.answers?;
        let held = self.held();
        held.asks.get(&answers.directive_id).map(|ask| ask.number)
    }

    /// Whether `observation` answers an ask made once the outcome of `directive_id` was known to be
    /// unknown. Read before [`Self::observed`] takes the ask.
    #[must_use]
    pub fn settles(&self, observation: &Observation, directive_id: DirectiveId) -> bool {
        observation.answers.is_some_and(|answers| {
            let held = self.held();
            let ask = held.asks.get(&answers.directive_id);
            ask.is_some_and(|ask| ask.unknown.contains(&directive_id))
        })
    }

    /// What was still being done to an image or a base when the latest complete listing began: for
    /// `status`, never for a decision. Pinned by
    /// `tests::should_name_what_the_latest_complete_listing_had_open_when_asked`.
    #[must_use]
    pub fn open(&self) -> Vec<OpenEffect> {
        self.held().open.clone()
    }

    /// The VMs of the latest complete listing: for `status`, never for a decision. Pinned by
    /// `tests::should_name_what_the_latest_complete_listing_had_open_when_asked`.
    #[must_use]
    pub fn vms(&self) -> BTreeSet<String> {
        self.held().vms.clone()
    }

    /// Takes note of `observation`, once the inbox recorded what each attempt draws from it.
    /// Anything but a listing is ignored. Pinned by
    /// `tests/store/quarantine.rs::should_refuse_the_release_when_the_listing_does_not_prove_the_absence`.
    pub fn observed(&self, observation: &Observation) {
        let names = if let ObservationKind::Inventory { vms, open, .. } = &observation.kind {
            let names: BTreeSet<String> = vms.iter().map(|vm| vm.name.clone()).collect();
            let mut held = self.held();
            held.open.clone_from(open);
            held.vms.clone_from(&names);
            Some(names)
        } else if matches!(
            observation.kind,
            ObservationKind::InventoryIncomplete { .. }
        ) {
            None
        } else {
            return;
        };
        let mut held = self.held();
        let asked_at = observation
            .answers
            .and_then(|answers| held.asks.remove(&answers.directive_id))
            .map(|ask| ask.at);
        match (asked_at, names) {
            (Some(asked_at), names) => {
                held.listing = Some(Listing {
                    observation_id: observation.observation_id,
                    asked_at,
                    names,
                });
            }
            (None, Some(names)) => {
                if let Some(known) = held.listing.as_mut().and_then(|l| l.names.as_mut()) {
                    known.extend(names);
                }
            }
            (None, None) => {}
        }
    }

    /// The listing that proves `vm_name` absent since a case opened at `opened_at`: complete,
    /// asked for after that instant, and not listing it. Pinned by
    /// `tests/store/quarantine.rs::should_refuse_the_release_when_the_listing_does_not_prove_the_absence`.
    ///
    /// # Errors
    /// [`NotProven`].
    pub fn absent_since(
        &self,
        vm_name: &str,
        opened_at: Millis,
    ) -> Result<ObservationId, NotProven> {
        let held = self.held();
        let listing = held.listing.as_ref().ok_or(NotProven::NoListing)?;
        let names = listing.names.as_ref().ok_or(NotProven::Incomplete)?;
        if listing.asked_at <= opened_at {
            return Err(NotProven::OlderThanCase);
        }
        if names.contains(vm_name) {
            return Err(NotProven::Listed);
        }
        Ok(listing.observation_id)
    }
}

#[cfg(test)]
mod tests {
    use mayfly_domain::Sample as _;
    use mayfly_protocol::{OpenBy, OpenTarget};

    use super::*;

    #[test]
    fn should_make_another_id_when_the_clock_stands_still_or_goes_back() {
        // given
        let inventories = Inventories::new(HostId::sample());
        let ask = |now| {
            let made = inventories.ask(Millis::new(now), Epoch::new(1));
            made.directive_id
        };

        // when
        let ids: BTreeSet<DirectiveId> = [50, 50, 40].map(ask).into_iter().collect();

        // then
        assert_eq!(ids.len(), 3);
    }

    #[test]
    fn should_name_what_the_latest_complete_listing_had_open_when_asked() {
        // given
        let inventories = Inventories::new(HostId::sample());
        let pull = OpenEffect {
            on: OpenTarget::Image(mayfly_domain::ImageDigest::sample()),
            by: OpenBy::Process { pid: Some(7) },
        };
        let listing = |open| Observation {
            observation_id: ObservationId::from_u128(1),
            epoch: Epoch::new(1),
            answers: None,
            observed_at_dp: Millis::new(0),
            kind: ObservationKind::Inventory {
                vms: Vec::new(),
                image_store: None,
                left: Vec::new(),
                open,
            },
        };

        // when
        inventories.observed(&listing(vec![pull.clone()]));
        let held = inventories.open();
        inventories.observed(&listing(Vec::new()));

        // then
        assert_eq!(held, [pull]);
        assert_eq!(inventories.open(), []);
    }
}
