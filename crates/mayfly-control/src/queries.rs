//! Queries (plan §5.4): read models computed at query time over projection rows. A count across
//! streams (failures per pool, leases per host, unknown effects) is computed here from
//! stream-local rows, never kept by an inline write that would make one row a contention point
//! of many streams (ES-I10, `doc/event-store.md` §3.6).
//!
//! Queries take the read port [`ProjectionStore`] only, never a write port, and page through a
//! projection by key ([`ProjectionStore::rows`]), never by time or position (ES-I17).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::de::DeserializeOwned;

use mayfly_domain::AttemptId;

use crate::journal::{MAX_PAGE, ProjectionName, StorageError};
use crate::projection::views::{
    AttemptRow, FailureRow, HostRow, ImageRow, PendingEffectRow, PlacementRow, PoolRow,
    QuarantineCaseRow, Removal, ScaleSetRow, SlotRow,
};
use crate::projection::{ProjectionSpec, ProjectionStore, views};

/// Why a query failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryError {
    /// The store failed.
    Storage(StorageError),
    /// A stored row is not of its projection's shape (rows of another version are rebuilt at
    /// start, so this is corruption).
    Row {
        /// The projection.
        projection: &'static str,
    },
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "query failed: {e}"),
            Self::Row { projection } => write!(f, "query failed: a {projection} row is unreadable"),
        }
    }
}

impl std::error::Error for QueryError {}

/// Every row of projection `S`, by key.
///
/// Paged through [`ProjectionStore::rows`], one read per page, so the result is not one
/// snapshot of the store: a unit that commits between two pages shows on a later page only, and
/// a cutover between two pages switches generation from that page on. Each row is still the
/// committed fold of its stream, which is what every query here counts; a view that needs
/// several streams at one instant cannot be computed from this (none does). A single read
/// transaction across the pages would need a port method returning every row at once, which
/// the paging by key (ES-I17, bounded pages) rules out.
///
/// # Errors
/// [`QueryError`].
pub async fn all_rows<S: ProjectionSpec, P: ProjectionStore>(
    store: &P,
) -> Result<Vec<(String, S::Row)>, QueryError> {
    let spec = ProjectionName::new(S::NAME).map_err(|_| QueryError::Row {
        projection: S::NAME,
    })?;
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = store
            .rows(&spec, after.as_deref(), MAX_PAGE)
            .await
            .map_err(QueryError::Storage)?;
        let Some((last, _)) = page.last() else {
            break;
        };
        after = Some(last.clone());
        for (key, payload) in page {
            out.push((key, decode::<S::Row>(S::NAME, payload.as_str())?));
        }
    }
    Ok(out)
}

fn decode<R: DeserializeOwned>(projection: &'static str, text: &str) -> Result<R, QueryError> {
    serde_json::from_str(text).map_err(|_| QueryError::Row { projection })
}

/// The stream a row key belongs to: the key up to its first `/`.
fn stream_of_key(key: &str) -> &str {
    key.split_once('/').map_or(key, |(stream, _)| stream)
}

/// The failures each pool's breakers count, by pool stream: the breaker panel's numbers.
/// Pinned by `crates/mayfly-control/tests/store/projections.rs::should_count_failures_per_pool_when_queried_across_streams`.
///
/// # Errors
/// [`QueryError`].
pub async fn failures_by_pool<P: ProjectionStore>(
    store: &P,
) -> Result<BTreeMap<String, Vec<FailureRow>>, QueryError> {
    let mut out: BTreeMap<String, Vec<FailureRow>> = BTreeMap::new();
    for (key, row) in all_rows::<views::RecentFailures, P>(store).await? {
        out.entry(stream_of_key(&key).to_owned())
            .or_default()
            .push(row);
    }
    Ok(out)
}

/// The live leases of each host, by host stream: the allocation side of `CapacityBoard`.
/// Pinned by `crates/mayfly-control/tests/store/projections.rs::should_list_leases_per_host_when_queried_across_streams`.
///
/// # Errors
/// [`QueryError`].
pub async fn leases_by_host<P: ProjectionStore>(
    store: &P,
) -> Result<BTreeMap<String, Vec<SlotRow>>, QueryError> {
    let mut out: BTreeMap<String, Vec<SlotRow>> = BTreeMap::new();
    for (key, row) in all_rows::<views::Slots, P>(store).await? {
        out.entry(stream_of_key(&key).to_owned())
            .or_default()
            .push(row);
    }
    Ok(out)
}

/// Every directive in flight or of unknown outcome, and how many are unknown: the
/// `PendingEffects` view and the `mayfly_unknown_effects` gauge's input (P19). Pinned by
/// `crates/mayfly-control/tests/store/projections.rs::should_list_pending_effects_and_count_the_unknown_when_queried`.
///
/// # Errors
/// [`QueryError`].
pub async fn pending_effects<P: ProjectionStore>(
    store: &P,
) -> Result<(Vec<PendingEffectRow>, usize), QueryError> {
    let rows: Vec<PendingEffectRow> = all_rows::<views::PendingEffects, P>(store)
        .await?
        .into_iter()
        .map(|(_, row)| row)
        .collect();
    let unknown = rows.iter().filter(|r| r.unknown_since.is_some()).count();
    Ok((rows, unknown))
}

/// The quarantine cases, resolved ones included, by attempt (P16). Pinned by
/// `crates/mayfly-control/tests/store/quarantine.rs::should_open_one_case_and_hold_the_slot_when_an_attempt_is_quarantined`.
///
/// # Errors
/// [`QueryError`].
pub async fn quarantine_cases<P: ProjectionStore>(
    store: &P,
) -> Result<BTreeMap<AttemptId, QuarantineCaseRow>, QueryError> {
    Ok(all_rows::<views::QuarantineCases, P>(store)
        .await?
        .into_iter()
        .map(|(_, row)| (row.attempt_id, row))
        .collect())
}

/// What the reconciler reads (CP-03): every host, its live leases, every attempt, which of them
/// their registrations say were given a job (CP-12), every pool
/// and every scale set, each by its stream (attempts by id); and, for the reconciler's placement
/// check and the placement manager (CP-07), every image and every placement by its stream. Rows of different projections are
/// read page by page, not as one snapshot ([`all_rows`]); the reconciler is level-triggered and
/// its commands are checked again by the aggregates that decide them, so a pass over rows a
/// unit moved meanwhile plans at worst what the next pass corrects (P5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FleetView {
    /// Each host's admission inputs, by host stream.
    pub hosts: BTreeMap<String, HostRow>,
    /// Each host's live leases, by host stream.
    pub leases: BTreeMap<String, Vec<SlotRow>>,
    /// Every started attempt, by id.
    pub attempts: BTreeMap<AttemptId, AttemptRow>,
    /// The attempts whose registration consumed a job and is not settled (CP-12): their runners run
    /// it, or did, whether the attempt bound it or not.
    pub given_a_job: BTreeSet<AttemptId>,
    /// How the removal of each runner stands at GitHub, by the attempt of a registration that is not
    /// settled.
    pub removals: BTreeMap<AttemptId, Option<Removal>>,
    /// Every pool, by pool stream.
    pub pools: BTreeMap<String, PoolRow>,
    /// Every scale set, by scale-set stream.
    pub scale_sets: BTreeMap<String, ScaleSetRow>,
    /// Every image, by image stream.
    pub images: BTreeMap<String, ImageRow>,
    /// Every placement of an image on a host, by placement stream.
    pub placements: BTreeMap<String, PlacementRow>,
}

/// The reconciler's [`FleetView`]. Pinned by
/// `crates/mayfly-control/tests/store/reconciler.rs::should_reserve_for_trusted_jobs_when_a_pass_reads_the_fleet`.
///
/// # Errors
/// [`QueryError`].
pub async fn fleet<P: ProjectionStore>(store: &P) -> Result<FleetView, QueryError> {
    let registrations = all_rows::<views::OpenRegistrations, P>(store).await?;
    Ok(FleetView {
        hosts: all_rows::<views::Hosts, P>(store)
            .await?
            .into_iter()
            .collect(),
        leases: leases_by_host(store).await?,
        attempts: all_rows::<views::Attempts, P>(store)
            .await?
            .into_iter()
            .map(|(_, row)| (row.attempt_id, row))
            .collect(),
        given_a_job: registrations
            .iter()
            .filter(|(_, row)| row.given_a_job())
            .map(|(_, row)| row.attempt_id)
            .collect(),
        removals: registrations
            .iter()
            .map(|(_, row)| (row.attempt_id, row.removal))
            .collect(),
        pools: all_rows::<views::Pools, P>(store)
            .await?
            .into_iter()
            .collect(),
        scale_sets: all_rows::<views::ScaleSets, P>(store)
            .await?
            .into_iter()
            .collect(),
        images: all_rows::<views::Images, P>(store)
            .await?
            .into_iter()
            .collect(),
        placements: all_rows::<views::Placements, P>(store)
            .await?
            .into_iter()
            .collect(),
    })
}
