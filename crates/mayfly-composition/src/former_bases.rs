//! The half-built bases of former Tart folders (OPS-01C): a base being made when `tart_home` was
//! edited is left in the folder it was made in, maybe booted, and no directive names it again. It
//! is settled there by the start-up recovery's table, on that folder's own record
//! (`formal/image_homes.qnt`'s `settleAside`). A `Ready` base is kept: the folder may be set
//! again. A quarantined base counts as settled, as mayfly never deletes it, and `status`
//! names it.
//!
//! And the bases of the folder in use that a `tart` process of a killed run still worked on when
//! this one began (CP-26): the start-up recovery left them alone, so they are settled once it has ended. So
//! are those that a failed call to Tart left half made or half removed, at the start or later.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use mayfly_adapter_tart::bases::BaseState;
use mayfly_adapter_tart::{
    BaseRecords, HUNG_HOME_AGAIN, OLDER_HOME_BOUND, TartImageStore, holds_home_id,
};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout_at};

/// How often the bases that wait to be settled are looked at again. A look at one whose lock is taken starts
/// nothing, and one that Tart could not answer for is passed over in more and more of them.
const LEFT_AGAIN: Duration = Duration::from_secs(5);

/// Makes the image store over a former folder; `None` while it cannot be made.
pub(crate) type OpenStore = Box<dyn Fn() -> Option<TartImageStore> + Send + Sync>;

/// A former folder, its id, its record and how to reach the bases in it. The store is made only
/// once the folder answers with its id: it asks for a folder that is there and private, and a
/// former folder that is away must not hold the start. Pinned by
/// `tests/daemon.rs::should_list_every_folder_when_terminal_runs_used_three`.
pub(crate) struct FormerBases {
    pub(crate) folder: PathBuf,
    pub(crate) id: String,
    pub(crate) records: Arc<BaseRecords>,
    pub(crate) open: OpenStore,
}

/// What one try to settle a former folder's bases came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tried {
    /// Nothing is left to settle.
    Settled,
    /// The folder does not answer with its id: it is not acted in.
    Away,
    /// The folder answered and a base could not be settled.
    Failed,
}

impl FormerBases {
    /// The folder is asked only when something is left to settle, and acted in only while it
    /// holds the id its record was made under: another folder at the same path would not list
    /// the base, and the record would be forgotten.
    async fn settle(&self) -> Tried {
        if !self.records.has_unsettled() {
            return Tried::Settled;
        }
        if !holds_home_id(&self.folder, &self.id).await {
            return Tried::Away;
        }
        match (self.open)() {
            Some(store) if store.settle_bases().await.is_ok() => Tried::Settled,
            _ => Tried::Failed,
        }
    }

    /// The bases its record holds as quarantined; none from a record that does not read, which
    /// counts as unsettled.
    fn quarantined(&self) -> Vec<String> {
        self.records.read().map_or_else(
            |_| Vec::new(),
            |record| {
                let quarantined = record.bases.into_iter();
                quarantined
                    .filter(|(_, entry)| entry.state == BaseState::Quarantined)
                    .map(|(name, _)| name)
                    .collect()
            },
        )
    }
}

/// What `status` says of the bases in former folders.
#[derive(Debug, Clone, Default)]
pub(crate) struct Former(Arc<Mutex<Found>>);

#[derive(Debug, Default)]
struct Found {
    unsettled: BTreeSet<PathBuf>,
    quarantined: BTreeSet<(PathBuf, String)>,
}

impl Former {
    /// The folders that hold a base still to settle.
    pub(crate) fn unsettled(&self) -> Vec<PathBuf> {
        self.found().unsettled.iter().cloned().collect()
    }

    /// The quarantined bases, each with its folder.
    pub(crate) fn quarantined(&self) -> Vec<(PathBuf, String)> {
        self.found().quarantined.iter().cloned().collect()
    }

    fn found(&self) -> std::sync::MutexGuard<'_, Found> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note(&self, former: &FormerBases, unsettled: bool) {
        let quarantined = former.quarantined();
        let mut found = self.found();
        if unsettled {
            found.unsettled.insert(former.folder.clone());
        } else {
            found.unsettled.remove(&former.folder);
        }
        let names = quarantined.into_iter();
        found
            .quarantined
            .extend(names.map(|name| (former.folder.clone(), name)));
    }
}

/// Settles each of `former` in a task of its own, again every [`HUNG_HOME_AGAIN`] until it is
/// settled, and waits at most [`OLDER_HOME_BOUND`] for the first try of all: a folder that does
/// not answer holds no start. The tasks end when the returned set is dropped.
pub(crate) async fn settle(former: Vec<FormerBases>) -> (JoinSet<()>, Former) {
    let mut tasks = JoinSet::new();
    let found = Former::default();
    let mut first = Vec::new();
    for one in former {
        let (tried, done) = oneshot::channel();
        first.push(done);
        found.note(&one, one.records.has_unsettled());
        tasks.spawn(try_until_settled(
            one,
            found.clone(),
            tried,
            HUNG_HOME_AGAIN,
        ));
    }
    let until = Instant::now() + OLDER_HOME_BOUND;
    for done in first {
        let _tried = timeout_at(until, done).await;
    }
    (tasks, found)
}

/// Settles the bases `store` has waiting, in a task of `tasks` that ends with it: those a process of an
/// earlier run still worked on, and those that a failed call to Tart left half made or half removed. Until
/// then they are listed as open. Pinned by
/// `tests/daemon.rs::should_finish_an_eviction_without_a_restart_when_its_late_delete_was_killed` and
/// `mayfly-cli`'s `tests/e2e_mayflyd/lost_base.rs::should_build_the_image_again_when_tart_refused_its_eviction_once`.
pub(crate) fn settle_left(tasks: &mut JoinSet<()>, store: TartImageStore) {
    tasks.spawn(async move {
        loop {
            sleep(LEFT_AGAIN).await;
            store.settle_waiting().await;
        }
    });
}

/// `former_bases_not_settled` is logged when a folder starts to fail, not at every try.
async fn try_until_settled(
    former: FormerBases,
    found: Former,
    tried: oneshot::Sender<()>,
    again: Duration,
) {
    let mut first = Some(tried);
    let mut last = Tried::Settled;
    loop {
        let now = former.settle().await;
        found.note(&former, now != Tried::Settled);
        if now == Tried::Failed && last != Tried::Failed {
            tracing::warn!(path = %former.folder.display(), "former_bases_not_settled");
        }
        last = now;
        if let Some(tried) = first.take() {
            let _waited_no_longer = tried.send(());
        }
        if now == Tried::Settled {
            return;
        }
        sleep(again).await;
    }
}
