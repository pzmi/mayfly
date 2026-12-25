//! The half-built bases of former Tart folders (OPS-01C): a base being made when `tart_home` was
//! edited is left in the folder it was made in, maybe booted, and no directive names it again. It
//! is settled there by the start-up recovery's table, on that folder's own record
//! (`formal/image_homes.qnt`'s `settleAside`). A `Ready` base is kept: the folder may be set
//! again.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mayfly_adapter_tart::{
    BaseRecords, HUNG_HOME_AGAIN, OLDER_HOME_BOUND, TartImageStore, holds_home_id,
};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout_at};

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

impl FormerBases {
    /// Whether nothing is left to settle. The folder is asked only when something is, and acted
    /// in only while it holds the id its record was made under: another folder at the same path
    /// would not list the base, and the record would be forgotten.
    async fn settle(&self) -> bool {
        if !self.records.has_unsettled() {
            return true;
        }
        if !holds_home_id(&self.folder, &self.id).await {
            return false;
        }
        let settled = match (self.open)() {
            Some(store) => store.settle_bases().await.is_ok(),
            None => false,
        };
        if !settled {
            tracing::warn!(path = %self.folder.display(), "former_bases_not_settled");
        }
        settled
    }
}

/// Settles each of `former` in a task of its own, again every [`HUNG_HOME_AGAIN`] until it is
/// settled, and waits at most [`OLDER_HOME_BOUND`] for the first try of all: a folder that does
/// not answer holds no start. The tasks end when the returned set is dropped.
pub(crate) async fn settle(former: Vec<FormerBases>) -> JoinSet<()> {
    let mut tasks = JoinSet::new();
    let mut first = Vec::new();
    for one in former {
        let (tried, done) = oneshot::channel();
        first.push(done);
        tasks.spawn(try_until_settled(one, tried, HUNG_HOME_AGAIN));
    }
    let until = Instant::now() + OLDER_HOME_BOUND;
    for done in first {
        let _tried = timeout_at(until, done).await;
    }
    tasks
}

async fn try_until_settled(former: FormerBases, tried: oneshot::Sender<()>, again: Duration) {
    let mut settled = former.settle().await;
    let _waited_no_longer = tried.send(());
    while !settled {
        sleep(again).await;
        settled = former.settle().await;
    }
}
