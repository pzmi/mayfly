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
use mayfly_protocol::{Directive, DirectiveKind, Observation, ObservationKind};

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

#[derive(Debug, Default)]
struct Held {
    asks: BTreeMap<DirectiveId, Millis>,
    listing: Option<Listing>,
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
        let directive_id = DirectiveId::from_u128(derive(
            ID_DOMAIN,
            &[
                self.host.as_str().as_bytes(),
                &epoch.get().to_be_bytes(),
                &now.get().to_be_bytes(),
            ],
        ));
        let mut held = self.held();
        held.asks.insert(directive_id, now);
        while held.asks.len() > MAX_ASKS {
            let oldest = held
                .asks
                .iter()
                .min_by_key(|(_, at)| **at)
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

    /// When the listing `observation` answers was asked for; `None` for one nobody asked for.
    /// Read before [`Self::observed`] takes the ask.
    #[must_use]
    pub fn asked_at(&self, observation: &Observation) -> Option<Millis> {
        let answers = observation.answers?;
        self.held().asks.get(&answers.directive_id).copied()
    }

    /// Takes note of `observation`, once the inbox recorded what each attempt draws from it.
    /// Anything but a listing is ignored. Pinned by
    /// `tests/store/quarantine.rs::should_refuse_the_release_when_the_listing_does_not_prove_the_absence`.
    pub fn observed(&self, observation: &Observation) {
        let names = if let ObservationKind::Inventory { vms, .. } = &observation.kind {
            Some(
                vms.iter()
                    .map(|vm| vm.name.clone())
                    .collect::<BTreeSet<_>>(),
            )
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
            .and_then(|answers| held.asks.remove(&answers.directive_id));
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
