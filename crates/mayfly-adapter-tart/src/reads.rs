//! Whether a `TART_HOME` can be read, asked before an effect and around a listing: the provider and
//! the guest transport of one home share one [`HomeReads`] (CP-35).

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use mayfly_data::VmError;

use crate::process::blocking::blocking;
use crate::process::gate::Gate;
use crate::tart::CallError;

/// How a `TART_HOME`'s `vms` is checked: whether a listing of the home says anything of its
/// VMs.
pub type VmsCheck = fn(PathBuf) -> Pin<Box<dyn Future<Output = bool> + Send>>;

/// The reads of one home that come before anything is done in it.
#[derive(Debug)]
pub(crate) struct HomeReads {
    home: PathBuf,
    check: VmsCheck,
    /// How long a check that is bounded may take.
    bound: Duration,
    /// Set for the current home of several: what bounds every check of its `vms`.
    gate: OnceLock<Gate>,
    /// What bounds the check before an effect otherwise.
    effects: Gate,
    /// The reasons a read before an effect failed for that this run has named.
    named: Mutex<BTreeSet<&'static str>>,
}

impl HomeReads {
    /// The reads of `home`, each bounded check by `bound`.
    pub(crate) fn new(home: &Path, bound: Duration) -> Self {
        Self::checked_by(home, bound, |home| Box::pin(vms_reads(home)))
    }

    /// The same with `check` in place of the read of `vms`.
    pub(crate) fn checked_by(home: &Path, bound: Duration, check: VmsCheck) -> Self {
        Self {
            home: home.to_path_buf(),
            check,
            bound,
            gate: OnceLock::new(),
            effects: Gate::new(),
            named: Mutex::default(),
        }
    }

    /// Bounds every `vms` check, one at a time through `gate`: the current home of several, whose hung
    /// disk must not block what is done in another home. Pinned by
    /// `tests/tart/homes.rs::should_delete_in_the_older_home_when_the_current_homes_vms_hang`.
    pub(crate) fn bound_by(&self, gate: Gate) {
        let _set_once = self.gate.set(gate);
    }

    /// Whether `vms` reads; a check that does not end within its bound says it does not. Without
    /// [`HomeReads::bound_by`] this check, which a listing makes, has no bound of its own.
    pub(crate) async fn vms_read(&self) -> bool {
        match self.gate.get() {
            Some(gate) => self.within(gate).await,
            None => (self.check)(self.home.clone()).await,
        }
    }

    async fn within(&self, gate: &Gate) -> bool {
        let check = (self.check)(self.home.clone());
        gate.ask(self.bound, Duration::ZERO, check).await == Ok(true)
    }

    /// What `tart` saying "no such VM" before an effect comes to: nothing was done, and it says nothing
    /// of the VM when the home cannot be read, as with a link to a disk that is not mounted. Bounded in
    /// every home, since a clone holds its base meanwhile. Pinned by
    /// `tests/tart/calls.rs::should_do_nothing_when_one_homes_disk_is_away` and
    /// `tests/tart/homes.rs::should_say_that_nothing_was_seen_when_the_disk_hangs_before_an_effect`.
    pub(crate) async fn not_there(&self) -> VmError {
        if self.within(self.gate.get().unwrap_or(&self.effects)).await {
            VmError::Definite
        } else {
            self.name("vms_unread", None);
            VmError::Unseen
        }
    }

    /// A read before the effect failed: whatever it was, nothing was done yet, and a later try may
    /// see what this one could not. Pinned by
    /// `tests/tart/calls.rs::should_say_that_nothing_was_seen_when_the_read_before_an_effect_fails`.
    pub(crate) fn before_effect(&self, err: &CallError) -> VmError {
        let detail = match err {
            CallError::Refused { stderr, .. } => Some(stderr.as_str()),
            CallError::TimedOut
            | CallError::Lost
            | CallError::SpawnFailed
            | CallError::Unparseable => None,
        };
        self.name(err.reason(), detail);
        VmError::Unseen
    }

    /// Says why a read before an effect failed, each reason once a run: the control plane learns only
    /// that nothing was begun. Pinned by
    /// `tests/tart/calls.rs::should_say_each_reason_once_when_reads_before_effects_fail`.
    fn name(&self, reason: &'static str, detail: Option<&str>) {
        let mut named = self.named.lock().unwrap_or_else(PoisonError::into_inner);
        if named.insert(reason) {
            tracing::warn!(folder = %self.home.display(), reason, detail, "tart_read_failed");
        }
    }
}

/// Whether a listing of `home` says anything of its VMs: `vms` is a folder that reads, through a
/// link too, or is not there (Tart makes it with its first VM). A link to a disk that is not
/// mounted makes `tart list` list nothing, as would a file in its place; an empty mount point is
/// not told apart from an empty folder.
async fn vms_reads(home: PathBuf) -> bool {
    let vms = home.join("vms");
    blocking(move || match std::fs::symlink_metadata(&vms) {
        Ok(_) => std::fs::read_dir(&vms).map(drop),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    })
    .await
    .is_ok()
}
