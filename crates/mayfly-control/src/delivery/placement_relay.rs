//! The `placement_relay` consumer (policy P7 for image placements; `doc/event-store.md` §5.2,
//! §5.3; ADR 0034; CP-07): delivers every committed `PlacementDirectiveIssued`, at least once,
//! over the link as the protocol's `PullImage`, `MaterialiseImage` or `EvictImage`, stamped with
//! the host session's epoch, once it recorded `RecordSent` with the deadline its first send fixes.
//!
//! **The pins are looked at again right before the first send** (CP-26, `formal/placement.qnt`'s
//! `sends`): a directive held for long may not be wanted any more, and one that evicts the only base of
//! an image a pool pins again must not go. `RecordSent` is saved with a read of every pool's stream at
//! the revision looked at, so a pin that commits in between refuses it, and it is committed before
//! the frame goes, so a withdrawal and a sending exclude each other on the placement's stream. One not
//! wanted is not sent (`not_wanted`), and the placement manager takes it back.
//!
//! A separate consumer from the attempts' `directive_relay`, with its own checkpoint: a
//! placement directive is judged against its placement stream, an attempt's against its attempt,
//! and neither waits on the other's stream.
//!
//! **Each directive is judged on its own**, as the attempts' sink judges them: sends are at
//! least once and not ordered across a takeover, so a directive is sent only while it is its
//! placement's pending, in-flight directive, and dropped as answered or superseded otherwise.
//! A directive still pending is sent again on every redelivery with its one id, which the data
//! plane executes at most once per epoch; under a new run's epoch it is executed again, which
//! the data plane's image store makes harmless (a pull of a present image, the materialisation
//! of a ready base and the eviction of an absent one each succeed doing nothing; DP-07).
//!
//! **Safe mode holds them** (I29): every placement kind is one
//! [`mayfly_protocol::DirectiveKind::held_in_safe_mode`] names, so in safe mode the sink answers
//! `held_in_safe_mode` and the relay delivers it again after a backoff.
//!
//! **Bases only by name** (ADR 0039): a `MaterialiseImage` or `EvictImage` names its base
//! `mfb-<digest12>-r<major>-<minor>-<patch>` (`image::base_name`), validated as a
//! [`BaseName`], which no OCI reference can be.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mayfly_control_domain::image::{RunnerVersion, base_name};
use mayfly_control_domain::placement::policy::{is_wanted, kind_of};
use mayfly_control_domain::placement::{
    EvictionScope, ImagePlacement, Pending, PendingOutcome, PlacementCommand, PlacementDirective,
    PlacementDirectiveIssued, PlacementEvent,
};
use mayfly_control_domain::{Actor, Command, DomainEvent};
use mayfly_domain::{Deadline, Epoch, ImageDigest, Millis};
use mayfly_protocol::{BaseName, Directive, DirectiveKind, DirectiveSink as Link, LinkError, Mode};

use super::worker::within;
use super::{Consumer, ConsumerError, Delivery, DeliveryConfig, DeliveryTimer, send_deadline};
use crate::journal::{ExpectedRevision, Journal, StreamId, StreamRevision};
use crate::placement::{PendingPlacement, PlacementIndex, PlacementTimeouts};
use crate::projection::ProjectionStore;
use crate::projection::views::Pools;
use crate::queries;
use crate::saga::sent_of;
use crate::sessions::HostSessions;
use crate::store::{AggregateStore, Clock, Outcome, Rng, SaveRequest, StoreNotifier, decode_event};

/// The relay's name: the delivery ledger's consumer and the actor of its commands.
pub const PLACEMENT_RELAY: &str = "placement_relay";

/// The runner version as the data plane's image store reads it: canonical `X.Y.Z`.
fn version_text(version: RunnerVersion) -> String {
    format!("{}.{}.{}", version.major, version.minor, version.patch)
}

/// The protocol's kind of a placement directive of `digest`. Pinned by
/// `tests/store/placement.rs::should_send_only_named_local_bases_when_placement_directives_are_relayed`.
///
/// # Errors
/// `base_name_malformed` when the base name is not a valid `mfb-*` name (never for a digest and
/// a runner version, whose name is built from hex digits and numbers).
pub fn compose_placement(
    digest: &ImageDigest,
    directive: PlacementDirective,
) -> Result<DirectiveKind, ConsumerError> {
    let base = |version| {
        BaseName::new(&base_name(digest, version))
            .map_err(|_| ConsumerError::new("base_name_malformed"))
    };
    Ok(match directive {
        PlacementDirective::PullImage => DirectiveKind::PullImage {
            digest: digest.clone(),
        },
        PlacementDirective::MaterialiseImage { runner_version } => {
            DirectiveKind::MaterialiseImage {
                digest: digest.clone(),
                base_name: base(runner_version)?,
                runner_version: version_text(runner_version),
            }
        }
        PlacementDirective::EvictImage { runner_version } => DirectiveKind::EvictImage {
            base_name: base(runner_version)?,
        },
    })
}

/// The relay's settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacementRelayConfig {
    /// Each kind's time from its first send: the deadline the frame carries.
    pub timeouts: PlacementTimeouts,
    /// The deadline wanted for one send, bounded by [`send_deadline`].
    pub send: Millis,
}

impl Default for PlacementRelayConfig {
    /// The default timeouts, and five seconds for a send.
    fn default() -> Self {
        Self {
            timeouts: PlacementTimeouts::default(),
            send: Millis::new(5_000),
        }
    }
}

/// The `placement_relay` consumer over the link's sending half `L`.
pub struct PlacementRelay<'s, J, C, R, N, L, T> {
    store: &'s AggregateStore<J, C, R, N>,
    link: L,
    timer: T,
    sessions: HostSessions,
    timeouts: PlacementTimeouts,
    send_deadline: Millis,
    index: PlacementIndex,
    hold_unnoted: Option<Arc<AtomicBool>>,
}

impl<J, C, R, N, L, T> std::fmt::Debug for PlacementRelay<'_, J, C, R, N, L, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlacementRelay")
            .field("send_deadline", &self.send_deadline)
            .finish_non_exhaustive()
    }
}

impl<'s, J, C, R, N, L, T> PlacementRelay<'s, J, C, R, N, L, T>
where
    J: Journal,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
    L: Link,
    T: DeliveryTimer,
{
    /// A relay over `store` sending over `link`, each send cut at
    /// [`send_deadline`]`(config.send, delivery)` by `timer`; every directive it sends is noted
    /// in `index` for the inbox.
    pub fn new(
        store: &'s AggregateStore<J, C, R, N>,
        link: L,
        timer: T,
        sessions: HostSessions,
        config: PlacementRelayConfig,
        delivery: &DeliveryConfig,
        index: PlacementIndex,
    ) -> Self {
        Self {
            store,
            link,
            timer,
            sessions,
            timeouts: config.timeouts,
            send_deadline: send_deadline(config.send, delivery),
            index,
            hold_unnoted: None,
        }
    }

    /// While `hold` is set, a materialisation is refused unsent (`floor_unnoted`): it builds
    /// and boots a VM, and the session's floor is not in the service's records. A pull and an
    /// eviction go on. Unsent, it has no deadline running. Pinned by
    /// `tests/store/placement.rs::should_hold_the_materialisation_and_send_the_pull_when_the_floor_is_not_noted`.
    #[must_use]
    pub fn holding_unnoted(mut self, hold: Arc<AtomicBool>) -> Self {
        self.hold_unnoted = Some(hold);
        self
    }
}

impl<J, C, R, N, L, T> Consumer for PlacementRelay<'_, J, C, R, N, L, T>
where
    J: Journal + ProjectionStore,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
    L: Link,
    T: DeliveryTimer,
{
    const NAME: &'static str = PLACEMENT_RELAY;

    /// Sends the event's directive if it is still its placement's pending, in-flight directive;
    /// its first send fixes the deadline (now plus the kind's timeout) and records `RecordSent`
    /// before the frame goes, so a directive held unsent never times out, and one whose frame the link
    /// did not take is given again with the deadline it has. Every other event passes. Pinned by
    /// `tests/store/placement.rs::should_place_the_pin_and_admit_the_pool_when_the_base_is_materialised`
    /// and `tests/store/placement/settled.rs::should_never_send_a_held_eviction_when_a_pool_pins_the_image_again`.
    async fn handle(&self, delivery: Delivery<'_>) -> Result<(), ConsumerError> {
        let event = delivery.event;
        if event.kind.event_type != PlacementDirectiveIssued::EVENT_TYPE {
            return Ok(());
        }
        let Ok(PlacementEvent::PlacementDirectiveIssued(issued)) =
            decode_event::<PlacementEvent>(event)
        else {
            return Err(ConsumerError::new("directive_undecodable"));
        };
        let instance = event
            .stream
            .as_str()
            .strip_prefix("placement-")
            .ok_or(ConsumerError::new("placement_unreadable"))?;
        let state = self
            .store
            .load::<ImagePlacement>(instance)
            .await
            .map_err(|_| ConsumerError::new("placement_unreadable"))?;
        let pending = state.pending.filter(|p| {
            p.directive_id == issued.directive_id && p.outcome == PendingOutcome::InFlight
        });
        let (Some(pending), Some(host), Some(digest)) = (pending, &state.host_id, &state.digest)
        else {
            return Ok(());
        };
        let session = self
            .sessions
            .get(host)
            .ok_or(ConsumerError::new("no_session"))?;
        let kind = compose_placement(digest, pending.directive)?;
        if session.mode == Mode::Safe && kind.held_in_safe_mode() {
            return Err(ConsumerError::new("held_in_safe_mode"));
        }
        let unnoted = self.hold_unnoted.as_ref();
        if kind.tag().held_while_floor_unnoted()
            && unnoted.is_some_and(|hold| hold.load(Ordering::Acquire))
        {
            return Err(ConsumerError::new("floor_unnoted"));
        }
        let now = self.store.clock().now();
        let deadline = if pending.sent {
            pending.deadline
        } else {
            Deadline::after(now, self.timeouts.timeout(pending.directive))
        };
        if !pending.sent {
            let wanted = Wanted {
                instance,
                pending: &pending,
                eviction: state.eviction,
                digest,
            };
            if !self
                .record_sent(wanted, session.epoch, now, deadline)
                .await?
            {
                return Ok(());
            }
        }
        self.index.insert(
            pending.directive_id,
            PendingPlacement {
                instance: instance.to_owned(),
                host_id: host.clone(),
                digest: digest.clone(),
            },
        );
        let frame = Directive {
            directive_id: pending.directive_id,
            epoch: session.epoch,
            issued_in: None,
            attempt: None,
            deadline,
            kind,
        };
        match within(self.timer.sleep(self.send_deadline), self.link.send(frame)).await {
            Some(Ok(())) => {}
            Some(Err(LinkError::Closed)) => return Err(ConsumerError::new("link_closed")),
            Some(Err(
                LinkError::Refused(..) | LinkError::Version(..) | LinkError::Transport(..),
            )) => return Err(ConsumerError::new("link_failed")),
            None => return Err(ConsumerError::new("send_deadline")),
        }
        Ok(())
    }
}

/// A directive about to be sent for the first time.
struct Wanted<'a> {
    instance: &'a str,
    pending: &'a Pending,
    eviction: Option<EvictionScope>,
    digest: &'a ImageDigest,
}

impl<J, C, R, N, L, T> PlacementRelay<'_, J, C, R, N, L, T>
where
    J: Journal + ProjectionStore,
    C: Clock,
    R: Rng,
    N: StoreNotifier,
{
    /// Looks at the pins and records the sending under them: a pool that is pinned meanwhile refuses it. Only a
    /// pool created and pinned within that moment is not among the streams it reads; the base is then evicted
    /// all the same, and pulled and built again. `false` when the placement refused it: it
    /// was answered or taken back meanwhile, and nothing is to be sent.
    async fn record_sent(
        &self,
        directive: Wanted<'_>,
        epoch: Epoch,
        now: Millis,
        deadline: Deadline,
    ) -> Result<bool, ConsumerError> {
        let Wanted {
            instance,
            pending,
            eviction,
            digest,
        } = directive;
        let pools = queries::all_rows::<Pools, J>(self.store.journal())
            .await
            .map_err(|_| ConsumerError::new("pins_unreadable"))?;
        let pinned = pools
            .iter()
            .any(|(_, pool)| pool.image_pin.as_ref() == Some(digest));
        if !is_wanted(kind_of(pending.directive), eviction, pinned) {
            return Err(ConsumerError::new("not_wanted"));
        }
        let command = Command::new(
            sent_of(pending.directive_id),
            now,
            epoch,
            Actor::Automation {
                policy: PLACEMENT_RELAY,
            },
            PlacementCommand::RecordSent {
                directive_id: pending.directive_id,
                deadline,
            },
        );
        let mut request = SaveRequest::new(instance, command);
        for (key, pool) in &pools {
            let stream =
                StreamId::new(key).map_err(|_| ConsumerError::new("record_sent_failed"))?;
            let read = ExpectedRevision::Exactly(StreamRevision::new(pool.revision));
            request = request.with_read(stream, read);
        }
        // never retried here, as a retry would look at the same revisions: the event is delivered again,
        // and by then another worker's sending or a moved pin is read
        match self.store.save::<ImagePlacement>(request).await {
            Ok(Outcome::Accepted { .. }) => Ok(true),
            Ok(Outcome::Refused { .. }) => Ok(false),
            Err(_) => Err(ConsumerError::new("record_sent_failed")),
        }
    }
}
