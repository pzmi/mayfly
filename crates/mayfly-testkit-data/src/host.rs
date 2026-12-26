//! The fake image store, guest transport, host probe and floor: scripted answers, shared state.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use mayfly_data::{
    Diagnostics, FloorFailed, FloorStore, GuestAnswer, GuestTransport, HostProbe, ImageListing,
    ImageStore, LaunchAnswer, ProbeFailed, ProcessClock as _, RunnerStatus, VmError,
};
use mayfly_domain::{Epoch, ImageDigest, Millis, OwnedVmName, ProviderInstanceId};
use mayfly_protocol::{BaseName, GuestOs, HostFacts, Nonce, OpenEffect, SecretHandle};
use tokio::sync::{Semaphore, watch};

use crate::clock::FakeClock;

fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An image store over a listing; materialised bases run Linux guests. A digest given a size
/// ([`FakeImageStore::manifest`]) measures to it and is listed with it once pulled, its bases
/// too; any other digest does not measure.
#[derive(Debug, Clone)]
pub struct FakeImageStore {
    state: Arc<Mutex<(ImageListing, Option<VmError>)>>,
    manifests: Arc<Mutex<BTreeMap<ImageDigest, u64>>>,
    measured: Arc<Mutex<Vec<ImageDigest>>>,
    listing_fails: Arc<Mutex<bool>>,
    held_measure: Arc<Mutex<BTreeMap<ImageDigest, Arc<Semaphore>>>>,
    open: Arc<Mutex<Result<Vec<OpenEffect>, VmError>>>,
}

impl Default for FakeImageStore {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            manifests: Arc::default(),
            measured: Arc::default(),
            listing_fails: Arc::default(),
            held_measure: Arc::default(),
            open: Arc::new(Mutex::new(Ok(Vec::new()))),
        }
    }
}

impl FakeImageStore {
    /// What processes of an earlier run work on from now on, or that nobody knows.
    pub fn leave_open(&self, open: Result<Vec<OpenEffect>, VmError>) {
        *lock(&self.open) = open;
    }

    /// Every later listing fails (an unreadable registry), every other call as before; or none
    /// does (`false`).
    pub fn fail_listing(&self, fails: bool) {
        *lock(&self.listing_fails) = fails;
    }

    /// A store holding `listing`.
    #[must_use]
    pub fn new(listing: ImageListing) -> Self {
        Self {
            state: Arc::new(Mutex::new((listing, None))),
            ..Self::default()
        }
    }

    /// The registry's manifest of `digest` states a disk of `disk_bytes`.
    pub fn manifest(&self, digest: &ImageDigest, disk_bytes: u64) {
        lock(&self.manifests).insert(digest.clone(), disk_bytes);
    }

    /// The listing names `digest` with no disk size (its kept manifest no longer reads), and so
    /// does each base made from it.
    pub fn forget_size(&self, digest: &ImageDigest) {
        let mut state = lock(&self.state);
        let listing = &mut state.0;
        listing.disks.images.remove(digest);
        let bases: Vec<BaseName> = listing
            .disks
            .base_images
            .iter()
            .filter(|(_, image)| *image == digest)
            .map(|(base, _)| base.clone())
            .collect();
        for base in bases {
            listing.disks.bases.remove(&base);
        }
    }

    /// Every later measuring of `digest` waits for a permit of what this returns.
    #[must_use]
    pub fn hold_measure(&self, digest: &ImageDigest) -> Arc<Semaphore> {
        let held = Arc::new(Semaphore::new(0));
        lock(&self.held_measure).insert(digest.clone(), Arc::clone(&held));
        held
    }

    /// Every digest measured, in order.
    #[must_use]
    pub fn measured(&self) -> Vec<ImageDigest> {
        lock(&self.measured).clone()
    }

    /// Every later call fails with `error`, or none does (`None`).
    pub fn fail(&self, error: Option<VmError>) {
        lock(&self.state).1 = error;
    }

    /// What it holds now.
    #[must_use]
    pub fn listing(&self) -> ImageListing {
        lock(&self.state).0.clone()
    }

    fn apply(&self, change: impl FnOnce(&mut ImageListing)) -> Result<(), VmError> {
        let mut state = lock(&self.state);
        match state.1 {
            Some(error) => Err(error),
            None => {
                change(&mut state.0);
                Ok(())
            }
        }
    }
}

impl ImageStore for FakeImageStore {
    fn left_open(&self) -> Result<Vec<OpenEffect>, VmError> {
        lock(&self.open).clone()
    }

    async fn list(&self) -> Result<ImageListing, VmError> {
        if *lock(&self.listing_fails) {
            return Err(VmError::Definite);
        }
        let state = lock(&self.state);
        state.1.map_or_else(|| Ok(state.0.clone()), Err)
    }

    async fn measure(&self, digest: &ImageDigest) -> Result<u64, VmError> {
        lock(&self.measured).push(digest.clone());
        let held = lock(&self.held_measure).get(digest).cloned();
        if let Some(held) = held {
            let _permit = held.acquire().await;
        }
        if let Some(error) = lock(&self.state).1 {
            return Err(error);
        }
        lock(&self.manifests)
            .get(digest)
            .copied()
            .ok_or(VmError::Definite)
    }

    async fn pull(&self, digest: &ImageDigest) -> Result<(), VmError> {
        let size = lock(&self.manifests).get(digest).copied();
        self.apply(|listing| {
            listing.images.insert(digest.clone());
            if let Some(size) = size {
                listing.disks.images.insert(digest.clone(), size);
            }
        })
    }

    async fn materialise(
        &self,
        digest: &ImageDigest,
        base: &BaseName,
        _runner_version: &str,
    ) -> Result<(), VmError> {
        let size = lock(&self.manifests).get(digest).copied();
        self.apply(|listing| {
            listing.bases.insert(base.clone(), GuestOs::Linux);
            listing
                .disks
                .base_images
                .insert(base.clone(), digest.clone());
            if let Some(size) = size {
                listing.disks.bases.insert(base.clone(), size);
            }
        })
    }

    async fn evict(&self, base: &BaseName) -> Result<(), VmError> {
        self.apply(|listing| {
            listing.bases.remove(base);
            listing.disks.bases.remove(base);
            listing.disks.base_images.remove(base);
        })
    }
}

/// A guest transport answering every call as scripted, for the executor's tests; the
/// `GuestTransport` contract's world is [`crate::guest::MemoryGuests`]. A status read answers
/// the VM's own status when one is set ([`FakeGuest::set_status`]), else the script's, and never
/// answers for a VM set hanging ([`FakeGuest::hang_status`]); every read is counted by VM. An export
/// can be made to take its time ([`FakeGuest::export_takes`]).
#[derive(Debug, Clone)]
pub struct FakeGuest {
    state: Arc<Mutex<GuestScript>>,
    launches: Arc<Mutex<usize>>,
    statuses: Arc<Mutex<BTreeMap<OwnedVmName, Result<RunnerStatus, VmError>>>>,
    hanging: Arc<Mutex<BTreeSet<OwnedVmName>>>,
    status_reads: Arc<Mutex<Vec<OwnedVmName>>>,
    slow_export: Arc<Mutex<Option<(FakeClock, Millis)>>>,
    exports: Arc<watch::Sender<usize>>,
}

/// What [`FakeGuest`] answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestScript {
    /// The answer to every challenge.
    pub verify: Result<GuestAnswer, VmError>,
    /// The answer to every launch.
    pub launch: Result<LaunchAnswer, VmError>,
    /// The answer to every status read.
    pub status: Result<RunnerStatus, VmError>,
    /// The answer to every export.
    pub export: Result<Diagnostics, VmError>,
}

impl FakeGuest {
    /// A guest answering as `script` says.
    #[must_use]
    pub fn new(script: GuestScript) -> Self {
        Self {
            state: Arc::new(Mutex::new(script)),
            launches: Arc::new(Mutex::new(0)),
            statuses: Arc::new(Mutex::new(BTreeMap::new())),
            hanging: Arc::new(Mutex::new(BTreeSet::new())),
            status_reads: Arc::new(Mutex::new(Vec::new())),
            slow_export: Arc::default(),
            exports: Arc::new(watch::Sender::new(0)),
        }
    }

    /// Every later export answers only once `clock` moved on by `time` since it began, or by what the
    /// caller gave it if that is less, as the call into a guest that hangs does.
    pub fn export_takes(&self, clock: &FakeClock, time: Millis) {
        *lock(&self.slow_export) = Some((clock.clone(), time));
    }

    /// Waits until `n` exports began in all: each has read its clock by then, so moving it on
    /// counts towards its time.
    pub async fn exports_began(&self, n: usize) {
        let _ = self.exports.subscribe().wait_for(|began| *began >= n).await;
    }

    /// How many exports began.
    #[must_use]
    pub fn exports(&self) -> usize {
        *self.exports.borrow()
    }

    /// A status read of `vm` answers `status` from now on, whatever the script says.
    pub fn set_status(&self, vm: &OwnedVmName, status: Result<RunnerStatus, VmError>) {
        lock(&self.statuses).insert(vm.clone(), status);
    }

    /// A status read of `vm` never answers from now on (`true`), or answers again (`false`).
    pub fn hang_status(&self, vm: &OwnedVmName, hangs: bool) {
        let mut hanging = lock(&self.hanging);
        if hangs {
            hanging.insert(vm.clone());
        } else {
            hanging.remove(vm);
        }
    }

    /// How many status reads of `vm` were started.
    #[must_use]
    pub fn status_reads(&self, vm: &OwnedVmName) -> usize {
        lock(&self.status_reads)
            .iter()
            .filter(|read| *read == vm)
            .count()
    }

    /// Answers as `script` says from now on.
    pub fn script(&self, script: GuestScript) {
        *lock(&self.state) = script;
    }

    /// How many launches reached it.
    #[must_use]
    pub fn launches(&self) -> usize {
        *lock(&self.launches)
    }
}

impl GuestTransport for FakeGuest {
    async fn verify(&self, _vm: &OwnedVmName, _nonce: Nonce) -> Result<GuestAnswer, VmError> {
        lock(&self.state).verify
    }

    async fn launch(
        &self,
        _vm: &OwnedVmName,
        _instance_id: &ProviderInstanceId,
        _launch: SecretHandle,
    ) -> Result<LaunchAnswer, VmError> {
        *lock(&self.launches) += 1;
        lock(&self.state).launch
    }

    async fn runner_status(&self, vm: &OwnedVmName) -> Result<RunnerStatus, VmError> {
        lock(&self.status_reads).push(vm.clone());
        let hangs = lock(&self.hanging).contains(vm);
        if hangs {
            return std::future::pending().await;
        }
        let own = lock(&self.statuses).get(vm).copied();
        own.unwrap_or_else(|| lock(&self.state).status)
    }

    async fn export_diagnostics(
        &self,
        _vm: &OwnedVmName,
        within: Duration,
    ) -> Result<Diagnostics, VmError> {
        let slow = lock(&self.slow_export).clone();
        let within = u64::try_from(within.as_millis()).unwrap_or(u64::MAX);
        let ends = slow.map(|(clock, time)| {
            let at = clock
                .monotonic()
                .get()
                .saturating_add(time.get().min(within));
            (clock, Millis::new(at))
        });
        self.exports.send_modify(|began| *began += 1);
        if let Some((clock, at)) = ends {
            clock.sleep_until(at).await;
        }
        lock(&self.state).export
    }
}

/// A host probe answering a settable reading, or failing; it can be put to sleep and then
/// reports a wake once the time slept since the last reported wake reaches a gap.
#[derive(Debug, Clone)]
pub struct FakeHostProbe {
    state: Arc<Mutex<ProbeState>>,
}

#[derive(Debug)]
struct ProbeState {
    reading: mayfly_data_domain::HostProbe,
    facts: HostFacts,
    failing: bool,
    facts_failing: bool,
    asleep: Duration,
    wake_gap: Option<Duration>,
}

impl FakeHostProbe {
    /// A probe reading `reading` and answering `facts`.
    #[must_use]
    pub fn new(reading: mayfly_data_domain::HostProbe, facts: HostFacts) -> Self {
        Self {
            state: Arc::new(Mutex::new(ProbeState {
                reading,
                facts,
                failing: false,
                facts_failing: false,
                asleep: Duration::ZERO,
                wake_gap: None,
            })),
        }
    }

    /// Reads `reading` from now on.
    pub fn set(&self, reading: mayfly_data_domain::HostProbe) {
        lock(&self.state).reading = reading;
    }

    /// Answers `facts` from now on.
    pub fn set_facts(&self, facts: HostFacts) {
        lock(&self.state).facts = facts;
    }

    /// Fails every call from now on, or none.
    pub fn fail(&self, failing: bool) {
        lock(&self.state).failing = failing;
    }

    /// Fails `facts` alone from now on, or not, as an incomplete provider listing does.
    pub fn fail_facts(&self, failing: bool) {
        lock(&self.state).facts_failing = failing;
    }

    /// Reports a wake from now on once the time slept since the last reported wake reaches
    /// `gap`; until called, sleeping is never a wake.
    pub fn wake_after(&self, gap: Duration) {
        lock(&self.state).wake_gap = Some(gap);
    }

    /// The host sleeps for `asleep`: added up until a successful `facts` reports the wake.
    pub fn sleep(&self, asleep: Duration) {
        let mut state = lock(&self.state);
        state.asleep = state.asleep.saturating_add(asleep);
    }

    fn answer<T>(&self, read: impl FnOnce(&ProbeState) -> T) -> Result<T, ProbeFailed> {
        let state = lock(&self.state);
        if state.failing {
            Err(ProbeFailed)
        } else {
            Ok(read(&state))
        }
    }
}

impl HostProbe for FakeHostProbe {
    async fn resources(&self) -> Result<mayfly_data_domain::HostProbe, ProbeFailed> {
        self.answer(|state| state.reading.clone())
    }

    /// A failed call leaves the time slept for the next one.
    async fn facts(&self) -> Result<HostFacts, ProbeFailed> {
        let mut state = lock(&self.state);
        if state.failing || state.facts_failing {
            return Err(ProbeFailed);
        }
        let slept = state.wake_gap.is_some_and(|gap| state.asleep >= gap);
        if slept {
            state.asleep = Duration::ZERO;
        }
        Ok(HostFacts {
            woke: state.facts.woke || slept,
            ..state.facts.clone()
        })
    }
}

/// The epoch floor in memory; it can refuse to sync.
#[derive(Debug, Clone)]
pub struct MemoryFloor {
    state: Arc<Mutex<(Epoch, bool)>>,
}

impl MemoryFloor {
    /// A floor at `floor`.
    #[must_use]
    pub fn new(floor: Epoch) -> Self {
        Self {
            state: Arc::new(Mutex::new((floor, false))),
        }
    }

    /// The floor now.
    #[must_use]
    pub fn floor(&self) -> Epoch {
        lock(&self.state).0
    }

    /// Fails every raise from now on, or none.
    pub fn fail(&self, failing: bool) {
        lock(&self.state).1 = failing;
    }
}

impl FloorStore for MemoryFloor {
    async fn raise(&self, epoch: Epoch) -> Result<(), FloorFailed> {
        let mut state = lock(&self.state);
        if state.1 {
            return Err(FloorFailed);
        }
        state.0 = epoch;
        Ok(())
    }
}
