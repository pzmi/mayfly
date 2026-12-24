//! `mayfly-control` (control plane): Control-plane application: command bus, AggregateStore, projections, queries, reactors, reconciler, listener and durable consumers (directive relay, attempt saga), with the ports Journal, Clock, Ids, ScaleSetApi, RunnerRegistry and SecretProvider.
//!
//! - [`journal`]: the `Journal` port and the unit of work it commits atomically (plan §5.2,
//!   `doc/event-store.md` §3).
//! - [`store`]: `AggregateStore`, the one write path over the journal, with its `Clock`, `Rng`
//!   and `StoreNotifier` ports (`doc/event-store.md` §3.7).
//! - [`projection`]: projection specs, their inline folds, the `ProjectionStore` and
//!   `ProjectionRebuild` ports, the offline rebuild and the first read models (`doc/event-store.md`
//!   §3.6).
//! - [`commands`]: the operator's use cases (RT-03): a pool paused, resumed or drained, its
//!   breakers reset, a host drained or resumed, each by the actor its caller names.
//! - [`queries`]: cross-stream views computed at query time over projection rows.
//! - [`delivery`]: durable delivery: the `DeliveryLedger` port, the `Consumer` trait, the
//!   `DeliveryWorker` with `catch_up` and kicks, the `directive_relay` consumer and its sink
//!   over the link (`doc/event-store.md` §3.4, §5).
//! - [`images`]: the image catalog's use cases: an image registered and its verification
//!   recorded, and a pool pinned to a verified image under a read of its stream, so a withdrawal
//!   that commits first refuses the pin (OPS-02).
//! - [`placement`]: the image placement manager (P17, P18): pins placed on every host, bases
//!   materialised and evicted, runner-version expiry tripping the breaker, withdrawal refused
//!   while pinned (CP-07).
//! - [`reconciler`]: the reconciler (P5): a pass that reads the fleet, plans with the pure
//!   `reconcile::plan_pass` and issues reservations, retirements, releases and capacity inputs.
//! - [`saga`]: the `attempt_saga` durable consumer: the next command per attempt (P6) and the
//!   deadline timeouts that make an unanswered directive `Unknown` (P7).
//! - [`sessions`]: the data-plane sessions by host: the epoch the relay stamps and the saga
//!   issues under, and the mode that holds effects (I29).
//! - [`start`]: policy P2, an attempt started from its host's lease under a read of the host
//!   stream at the revision the lease was read at.
//! - [`inbox`]: the observation inbox (P8): observations as the units they map to, keyed by
//!   data plane and observation, acked only after they commit.
//! - [`recovery`]: the startup use case (P1) and the application of a recovery plan (P20).
//! - [`secrets`]: the `SecretProvider` port, its refusals and the `doctor` check (ADR 0033).
//! - [`github`]: the `ScaleSetApi` and `RunnerRegistry` ports (plan §7.2, §7.3), their value
//!   types and failure classes (GH-03).
//! - [`breaker`]: the breaker policy (P15): each failed attempt counted once on its pool, by
//!   image digest, by a durable consumer of attempt streams (CP-06).
//! - [`quarantine`]: the quarantine policy (P16): the case of each quarantined attempt opened, its
//!   lease held, the case escalated with time, and an operator's resolution carried out; no
//!   policy deletes or stops anything (CP-06).
//! - [`unknown`]: the watch over effects of unknown outcome (P19): listings asked for at growing
//!   gaps and a provider that cannot answer reported, never an outcome (CP-06).
//! - [`inventories`]: the last listing asked for: what proves a quarantined VM absent (CP-06).
//! - [`terms`]: the terms policy (P4): each pool's terms applied on every host, at the pool's
//!   terms revision, by a level-triggered pass (CP-08).
//! - [`registration`]: the registration manager and the reaper (P9 to P14, P12 with
//!   [`listener`]): each attempt's JIT runner minted once, held in the single-take broker,
//!   confirmed online, deregistered by its journaled id before its VM stops, a finished
//!   attempt whose job completed retired, and the runners no journal record explains reported,
//!   never removed (CP-05, GH-04).
//! - [`listener`]: the scale-set listener (plan §7.2, GH-04): the scale set ensured and its
//!   session opened, each message recorded with its inbox key before it is acked, the planned
//!   acquisitions made, and the job facts turned into registration and attempt commands (P12).

pub mod breaker;
pub mod commands;
pub mod delivery;
pub mod github;
pub mod holds;
mod ids;
pub mod images;
pub mod inbox;
pub mod inventories;
pub mod journal;
pub mod listener;
pub mod placement;
pub mod projection;
pub mod quarantine;
pub mod queries;
pub mod reconciler;
pub mod recovery;
pub mod registration;
pub mod saga;
pub mod secrets;
pub mod sessions;
pub mod start;
pub mod store;
pub mod terms;
pub mod unknown;
