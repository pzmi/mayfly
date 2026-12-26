//! The data plane's ports (plan §8.1, ADR 0009): native async traits used through generics.
//!
//! Every effect answers definitely or ambiguously ([`VmError`]); a listing answers complete or
//! not ([`Inventory`]), never an error that a caller could read as "nothing listed" (I25).
//! Time and ids arrive only through [`ProcessClock`] and [`ObservationIds`] (fnd §2.3).
//!
//! **Effects are never dropped.** The executor polls an effect's future (`clone_vm`, `start`,
//! `stop`, `delete`, the image and guest effects) to completion, whatever its directive's
//! deadline: at the deadline it answers `Unknown{deadline}` and keeps the target busy, the
//! effect's slot taken and every listing tainted until the future completes. So an adapter
//! bounds each call itself (its per-call deadline, DP-04), and its future completes only once
//! nothing it started still runs: a hung `tart` child is stopped and reaped first, and a
//! `start` whose shim may still be bringing the VM up returns `Ambiguous` only once the shim is
//! settled (ADR 0037 forbids signalling `tart run`, and no `Drop` can run `tart stop`). Reads
//! (`inventory`, `list`, `resources`, `facts`, `runner_status`) may be dropped at their
//! deadline: they change nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;

/// What the launcher's status file says, defined beside the watch that reads it (DP-09).
pub use mayfly_data_domain::RunnerStatus;
use mayfly_data_domain::{Inventory, MeasuredDisks, Reobserved, reobserve};
use mayfly_domain::{
    Epoch, ImageDigest, Millis, ObservationId, OwnedVmName, ProviderInstanceId, Secret,
};
use mayfly_protocol::{
    BaseName, DiagnosticsLoss, GuestFacts, GuestOs, GuestRejection, HostFacts, LeftVm, Nonce,
    OpenEffect, OwnershipProof, RunOptions, SecretHandle, UnknownReason,
};

/// Why an effect's outcome is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ambiguity {
    /// The call did not finish by its own deadline and was stopped there.
    Deadline,
    /// The process that ran it was lost.
    ProcessLost,
    /// The host slept while it ran.
    HostSlept,
}

impl Ambiguity {
    /// The unknown reason the answer carries.
    #[must_use]
    pub const fn reason(self) -> UnknownReason {
        match self {
            Self::Deadline => UnknownReason::Deadline,
            Self::ProcessLost => UnknownReason::ProcessLost,
            Self::HostSlept => UnknownReason::HostSlept,
        }
    }
}

/// How an effect failed (plan §8.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmError {
    /// Nothing happened: the provider refused before acting. Answered `effect_failed`.
    Definite,
    /// It may or may not have happened. Answered `Unknown`, never success and never a refusal
    /// (I10, ADR 0025).
    Ambiguous(Ambiguity),
    /// Nothing was done: the home of the target could not be seen before the effect was tried (CP-35),
    /// two looks at the homes disagreed, or a clone's base is still used by a process of an earlier run (CP-26); never one that ran and whose result could not be read. Answered `Unknown{listing_incomplete}`,
    /// `not_begun` when the directive was issued in this session; a launch, an export and the image
    /// store answer it as [`VmError::Definite`]. Pinned by
    /// `tests/executor/main.rs::should_answer_not_begun_when_an_effect_saw_no_home_and_refuse_when_it_failed`.
    Unseen,
    /// Nothing happened: the hypervisor refused another running macOS guest (a `start` only,
    /// domain-model §9.2). Definite like [`VmError::Definite`], but the host's answer, not the
    /// image's failure: refused `insufficient_resources{macos_guests}`, and the capacity report
    /// then shows the limit (`DataPlane::hypervisor_refused`, CP-18). `HypervisorLimitHit` is not
    /// sent: the report says it. Pinned by
    /// `tests/executor/main.rs::should_try_a_macos_start_again_when_the_hypervisors_refusal_lapsed`.
    HypervisorLimit,
    /// Nothing happened: something else holds the image or the base's name (an image store only,
    /// CP-26). Definite, and nothing is wrong with the image: refused `busy`.
    Busy,
}

/// The VM provider (plan §8.1; Tart in DP-04).
pub trait VmProvider: Send + Sync {
    /// Every VM the provider lists, foreign ones included, or [`Inventory::Incomplete`] when the
    /// listing failed, did not parse or did not finish (I25). A provider that lists names and
    /// then describes each leaves out a VM it observed gone in between (the provider itself
    /// answered that the VM does not exist) and stays complete; any other failure to describe a
    /// listed VM is incomplete (DP-10, ADR 0053's note of 2026-12-21; the Tart adapter's
    /// `tests/tart/calls.rs` pins both).
    fn inventory(&self) -> impl Future<Output = Inventory> + Send;

    /// The names the last [`VmProvider::inventory`] left out because they were given up with
    /// their folder, and whether each was seen there. By default none: only a provider over
    /// several homes gives a folder up.
    fn left_behind(&self) -> Vec<LeftVm> {
        Vec::new()
    }

    /// What the provider shows of `target`, right before a stop or delete of it (ADR 0026,
    /// ADR 0053). By default it is [`reobserve`] over [`VmProvider::inventory`]. A provider
    /// over several homes overrides it (ADR 0053's amendment): a target listed in a home it can
    /// read is answered while another home is unread; [`Reobserved::Absent`] needs every home
    /// read, and [`Reobserved::Incomplete`] is never read as absence (I25). Like the other
    /// reads it changes nothing and may be dropped. Pinned by the provider contract's VP-18
    /// and VP-19 (`mayfly-testkit-data/src/provider_contract.rs::reobserve_reads_the_target`,
    /// `reobserve_never_reads_a_failure_as_absence`).
    fn reobserve(&self, target: &OwnedVmName) -> impl Future<Output = Reobserved> + Send {
        async move { reobserve(&self.inventory().await, target) }
    }

    /// Clones `name` from the local base `base` and gives it a random MAC; returns that
    /// instance id (ADR 0026, ADR 0039). Cloning onto a name that exists never overwrites it and
    /// is answered [`VmError::Ambiguous`] (`ProcessLost`), never `Definite`: the executor
    /// re-observes the name before it clones, so the VM appeared since, made by a process this
    /// call did not run (a clone left running by a killed daemon), and only an observation can
    /// say whose it is (CP-04D). Pinned by the provider contract's VP-02
    /// (`mayfly-testkit-data/src/provider_contract.rs::clone_onto_existing_refused`).
    ///
    /// # Errors
    /// [`VmError`].
    fn clone_vm(
        &self,
        base: &BaseName,
        name: &OwnedVmName,
    ) -> impl Future<Output = Result<ProviderInstanceId, VmError>> + Send;

    /// Starts `name` under its per-VM shim (ADR 0037). Starting a VM that runs is an error, as
    /// it is for Tart; the executor re-observes before it starts one.
    ///
    /// # Errors
    /// [`VmError`].
    fn start(
        &self,
        name: &OwnedVmName,
        options: &RunOptions,
    ) -> impl Future<Output = Result<(), VmError>> + Send;

    /// Stops the proven VM with the provider's own stop, giving its guest `grace`.
    ///
    /// # Errors
    /// [`VmError`].
    fn stop(
        &self,
        proof: &OwnershipProof,
        grace: Millis,
    ) -> impl Future<Output = Result<(), VmError>> + Send;

    /// Deletes the proven VM.
    ///
    /// # Errors
    /// [`VmError`].
    fn delete(&self, proof: &OwnershipProof) -> impl Future<Output = Result<(), VmError>> + Send;
}

/// What the image store holds: pulled images and materialised bases with their guests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageListing {
    /// Pulled images, each verified against its digest.
    pub images: BTreeSet<ImageDigest>,
    /// The bases this deployment made that are Ready and pass the clone proof (ADR 0087), and
    /// the guest their clones run (macOS or Linux). An `mfb-*` VM not listed here is counted by
    /// the ledger from the inventory, in full (`Ledger::base_vm`), so every base is counted once.
    pub bases: BTreeMap<BaseName, GuestOs>,
    /// The disk each listed image and base reconstructs to, measured from its verified
    /// manifest (ADR 0052's amendment of 2026-11-12); one the store could not measure is left
    /// out and counted unknown, never at a default.
    pub disks: MeasuredDisks,
    /// The Ready bases that are not what this mayfly would build now, and why. One stale by its
    /// launcher is in [`ImageListing::bases`] too, and serves clones until a refresh replaces it
    /// (IMG-05); one of another recipe is not.
    pub stale: BTreeMap<BaseName, StaleReason>,
}

/// Why a Ready base is not what this mayfly would build now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    /// It holds another launcher than the one mayfly ships, or one nobody recorded (ADR 0097).
    Launcher,
    /// It was built by another recipe: no clone is made from it.
    Recipe,
}

/// The local image cache and the bases made from it (plan §8.1, domain-model §9.3, ADR 0039,
/// ADR 0087). Every promise below is a case of the `ImageStore` contract
/// (`mayfly-testkit-data`'s `image_contract`, IC-01..IC-18), run on the in-memory store and on
/// the Tart adapter over `mayfly-fake-tart`; the adapter's own fault cases pin the rest.
pub trait ImageStore: Send + Sync {
    /// What is held now.
    ///
    /// # Errors
    /// [`VmError`]: the listing says nothing, and the ledger keeps what it had.
    fn list(&self) -> impl Future<Output = Result<ImageListing, VmError>> + Send;

    /// The images and bases that something of an earlier run is still to be waited for (CP-26): a
    /// process that works on it, or a base that is settled only after one. Read before a listing begins,
    /// so what ends meanwhile is named here, or what it did shows in the listing (pinned by
    /// `tests/executor/effects.rs::should_name_what_was_open_before_the_listing_when_it_ended_during_it`).
    /// None of this run's own effects: nothing is listed while one runs.
    ///
    /// # Errors
    /// [`VmError`]: nobody knows, so what is listed settles nothing.
    fn left_open(&self) -> Result<Vec<OpenEffect>, VmError>;

    /// The disk `digest` reconstructs to, by its manifest fetched by digest and checked to hash
    /// to it, before any layer is pulled (IC-15): the disk layers' uncompressed sizes summed.
    /// Reads only; nothing is kept or created.
    ///
    /// # Errors
    /// [`VmError::Definite`] for a digest the registry does not hold, a manifest that does not
    /// hash to it, or one whose sizes do not read: the size stays unknown.
    fn measure(&self, digest: &ImageDigest) -> impl Future<Output = Result<u64, VmError>> + Send;

    /// Pulls `digest`, by digest only, never a tag (IC-01), and keeps it only when its raw
    /// manifest hashes to the digest and its content matches that manifest (IC-02). One pull per digest at a time: a concurrent pull of the
    /// same digest waits and finds it pulled (IC-04). A pulled image is done.
    ///
    /// # Errors
    /// [`VmError`]: `Definite` for an unknown digest or drifted content, nothing kept.
    fn pull(&self, digest: &ImageDigest) -> impl Future<Output = Result<(), VmError>> + Send;

    /// Materialises `base` from the pulled `digest` with the runner `runner_version` installed
    /// (one boot, the install through `tart exec`, stopped) and records it as this deployment's
    /// own (IC-05). `base` must be the name the digest and runner version give, and the runner
    /// must have a pinned checksum (IC-06); the image must be pulled already (IC-07); a VM of
    /// that name the store did not make is never touched (IC-08). A base already materialised
    /// from the same digest and runner is done.
    ///
    /// # Errors
    /// [`VmError`].
    fn materialise(
        &self,
        digest: &ImageDigest,
        base: &BaseName,
        runner_version: &str,
    ) -> impl Future<Output = Result<(), VmError>> + Send;

    /// Evicts `base`: only one this deployment made, with its recorded identity (IC-11,
    /// IC-12), that no live clone references (IC-10). A base that is gone is done (IC-09).
    ///
    /// # Errors
    /// [`VmError`]: `Definite` for a refusal, the base left as it is.
    fn evict(&self, base: &BaseName) -> impl Future<Output = Result<(), VmError>> + Send;
}

/// What a guest challenge showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestAnswer {
    /// The guest answered; its claims never decide ownership (I30).
    Verified(GuestFacts),
    /// The guest failed the challenge.
    Rejected(GuestRejection),
}

/// What a diagnostics export produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Diagnostics {
    /// A `0600` artefact; only its size and digest cross the link.
    Exported {
        /// Size in bytes.
        bytes: u64,
        /// SHA-256 of the artefact.
        sha256: [u8; 32],
    },
    /// Nothing exported, and why.
    Lost(DiagnosticsLoss),
}

/// What a launch did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchAnswer {
    /// The launcher took the JIT config and started the runner, now or on an earlier delivery
    /// (its status file says so): answered `RunnerLaunched`.
    Delivered,
    /// The identity check right before delivery failed (ADR 0038 decision 2): the VM's run
    /// lock is not held by its shim's child, or its instance id is not the recorded one.
    /// Nothing was delivered; answered `proof_mismatch`, which quarantines the attempt.
    IdentityRefused,
    /// No config is held for this launch: none came, a new session emptied the store, or the one
    /// held is for another VM. Nothing was delivered; answered `launch_config_absent`, which the
    /// control plane does not count when an earlier session issued the config (CP-23).
    ConfigAbsent,
}

/// The JIT configs held for delivery on the data plane, by handle (ADR 0014, ADR 0082): the
/// link's data-plane end puts each config it receives in the non-`Serialize` wire frame there,
/// bound to its VM, instance id and deadline ([`crate::LaunchStore`]), in memory only, and the
/// guest transport takes it once, right before the launcher's stdin, and discards the handle
/// whatever the launch's outcome. Nothing journals, logs or persists it; a restart empties it.
pub trait LaunchSecrets: Send + Sync {
    /// The config behind `handle`, removed, when it was held for `vm` with `instance_id`; a
    /// config held for another VM or instance id is discarded and `None` answered.
    fn take(
        &self,
        handle: SecretHandle,
        vm: &OwnedVmName,
        instance_id: &ProviderInstanceId,
    ) -> Option<Secret<String>>;

    /// Drops the config behind `handle`, if any is held.
    fn discard(&self, handle: SecretHandle);
}

/// The guest transport (plan §8.3; `tart exec` in DP-05, ADR 0038, ADR 0082).
pub trait GuestTransport: Send + Sync {
    /// Challenges the guest of `vm` with `nonce`.
    ///
    /// # Errors
    /// [`VmError`].
    fn verify(
        &self,
        vm: &OwnedVmName,
        nonce: Nonce,
    ) -> impl Future<Output = Result<GuestAnswer, VmError>> + Send;

    /// Launches the runner of `vm` with the JIT config behind `launch`, taken from the data
    /// plane's [`LaunchSecrets`] and written only to the launcher's stdin (ADR 0038, ADR 0082),
    /// after checking, right before the delivery, that the VM's run lock is held by its shim's
    /// child (ADR 0037) and that its instance id is `instance_id` (ADR 0026); either mismatch
    /// is [`LaunchAnswer::IdentityRefused`]; with no config behind the handle for this VM it is
    /// [`LaunchAnswer::ConfigAbsent`]. A launcher that already started a runner answers
    /// [`LaunchAnswer::Delivered`] without a second delivery. Pinned by the `GuestTransport`
    /// contract (`mayfly-testkit-data/src/guest_contract.rs`).
    ///
    /// # Errors
    /// [`VmError`]: `Definite` when nothing was delivered (the launcher refused), `Ambiguous` when it may have been, answered `RunnerLaunchUnknown`
    /// (I22).
    fn launch(
        &self,
        vm: &OwnedVmName,
        instance_id: &ProviderInstanceId,
        launch: SecretHandle,
    ) -> impl Future<Output = Result<LaunchAnswer, VmError>> + Send;

    /// What the launcher's status file in the guest of `vm` says, readable by a data plane
    /// restarted since the launch. A read: the executor polls it for the VMs its runner watch
    /// names (DP-09, `mayfly_data_domain::runners`) and may drop it at its deadline, so an
    /// implementation stops what it started when dropped.
    ///
    /// # Errors
    /// [`VmError`]: the guest did not answer, or answered something that does not parse.
    fn runner_status(
        &self,
        vm: &OwnedVmName,
    ) -> impl Future<Output = Result<RunnerStatus, VmError>> + Send;

    /// Exports bounded, redacted diagnostics of `vm`. The guest is given up as unreachable after
    /// `within`, or sooner by the transport's own bound.
    ///
    /// # Errors
    /// [`VmError`].
    fn export_diagnostics(
        &self,
        vm: &OwnedVmName,
        within: Duration,
    ) -> impl Future<Output = Result<Diagnostics, VmError>> + Send;
}

/// A probe that could not read the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeFailed;

/// The host's resources and facts (DP-06).
pub trait HostProbe: Send + Sync {
    /// Totals, the operator reserve, foreign use and the pressure flags. Foreign use counts
    /// only VMs whose names are neither `mf-*` nor a base's `mfb-*`: the ledger counts
    /// malformed `mf-*` VMs and bases itself (`mayfly_data_domain::foreign_use`).
    ///
    /// # Errors
    /// [`ProbeFailed`]: foreign use is then unknown in every dimension (ADR 0052).
    fn resources(
        &self,
    ) -> impl Future<Output = Result<mayfly_data_domain::HostProbe, ProbeFailed>> + Send;

    /// The facts `ReportHostFacts` answers with.
    ///
    /// # Errors
    /// [`ProbeFailed`].
    fn facts(&self) -> impl Future<Output = Result<HostFacts, ProbeFailed>> + Send;
}

/// The data plane's clocks (ADR 0020, amendment proposed 2026-11-10). Every wait and every
/// cadence (the observer, a deadline's timer) is on the monotonic clock, so a step of the wall
/// clock moves none of them. The wall clock is read where a reading must be compared with the
/// control plane's (a directive's deadline, at receipt) and for an observation's display-only
/// `observed_at_dp`; the executor reads deadlines in one place, so the amendment's other option
/// (a clock offset taken at the handshake) changes only that place.
pub trait ProcessClock: Send + Sync {
    /// The wall clock: milliseconds since the Unix epoch, the clock the control plane writes
    /// directive deadlines in on this host.
    fn wall(&self) -> Millis;

    /// A monotonic reading, meaningful only within this process.
    fn monotonic(&self) -> Millis;

    /// Completes once the monotonic reading is at or past `at`.
    fn sleep_until(&self, at: Millis) -> impl Future<Output = ()> + Send;
}

/// Mints observation ids (the inbox key, plan §3.2).
pub trait ObservationIds: Send + Sync {
    /// A fresh id, never minted before.
    fn next_id(&self) -> ObservationId;
}

/// The epoch floor kept in `TART_HOME` (ADR 0026): the one durable thing the data plane writes.
pub trait FloorStore: Send + Sync {
    /// Makes `epoch` the floor and syncs it to disk before returning, so no frame of a session
    /// runs before its floor is durable (I17).
    ///
    /// # Errors
    /// [`FloorFailed`]: the session is not entered.
    fn raise(&self, epoch: Epoch) -> impl Future<Output = Result<(), FloorFailed>> + Send;
}

/// The floor could not be made durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FloorFailed;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_answer_the_matching_unknown_reason_when_an_effect_is_ambiguous() {
        // given
        let causes = [
            Ambiguity::Deadline,
            Ambiguity::ProcessLost,
            Ambiguity::HostSlept,
        ];

        // when
        let reasons = causes.map(Ambiguity::reason);

        // then
        assert_eq!(
            reasons,
            [
                UnknownReason::Deadline,
                UnknownReason::ProcessLost,
                UnknownReason::HostSlept
            ]
        );
    }
}
