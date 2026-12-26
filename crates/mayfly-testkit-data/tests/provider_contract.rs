//! The `VmProvider` contract's own tests (ver §5): the in-memory fake passes every case, and each
//! deliberately broken provider of ver §5 fails the cases that exist to catch it.

use std::future::pending;
use std::time::Duration;

use mayfly_data::{VmError, VmProvider};
use mayfly_data_domain::{Inventory, Reobserved};
use mayfly_domain::{Millis, OwnedVmName, ProviderInstanceId};
use mayfly_protocol::{BaseName, OwnershipProof, RunOptions};
use mayfly_testkit_data::FakeVmProvider;
use mayfly_testkit_data::provider_contract::{
    FakeWorld, ProviderCase, check_case, check_vm_provider_contract,
};

/// Deletes by prefix: every VM of the target's pool and host, and anything whose name starts
/// with the target's.
struct PrefixDeleteProvider(FakeVmProvider);

/// Reports a timeout as a definite failure.
struct AmbiguousAsDefiniteProvider(FakeVmProvider);

/// Stops and deletes by name without re-reading the instance id.
struct MacBlindProvider(FakeVmProvider);

/// Looks only for the target's own name, so another VM in its slot reads as absence.
struct ExactNameProvider(FakeVmProvider);

impl VmProvider for ExactNameProvider {
    async fn inventory(&self) -> Inventory {
        self.0.inventory().await
    }

    async fn reobserve(&self, target: &OwnedVmName) -> Reobserved {
        let text = target.to_string();
        match self.0.reobserve(target).await {
            Reobserved::Unproven => match self.0.inventory().await {
                Inventory::Complete { vms } if vms.iter().all(|vm| vm.name != text) => {
                    Reobserved::Absent
                }
                _ => Reobserved::Unproven,
            },
            found => found,
        }
    }

    async fn clone_vm(
        &self,
        base: &BaseName,
        name: &OwnedVmName,
    ) -> Result<ProviderInstanceId, VmError> {
        self.0.clone_vm(base, name).await
    }

    async fn start(&self, name: &OwnedVmName, options: &RunOptions) -> Result<(), VmError> {
        self.0.start(name, options).await
    }

    async fn stop(&self, proof: &OwnershipProof, grace: Millis) -> Result<(), VmError> {
        self.0.stop(proof, grace).await
    }

    async fn delete(&self, proof: &OwnershipProof) -> Result<(), VmError> {
        self.0.delete(proof).await
    }
}

/// Reads a failed listing as an empty one.
struct EmptyInventoryProvider(FakeVmProvider);

impl VmProvider for PrefixDeleteProvider {
    async fn inventory(&self) -> Inventory {
        self.0.inventory().await
    }

    async fn clone_vm(
        &self,
        base: &BaseName,
        name: &OwnedVmName,
    ) -> Result<ProviderInstanceId, VmError> {
        self.0.clone_vm(base, name).await
    }

    async fn start(&self, name: &OwnedVmName, options: &RunOptions) -> Result<(), VmError> {
        self.0.start(name, options).await
    }

    async fn stop(&self, proof: &OwnershipProof, grace: Millis) -> Result<(), VmError> {
        self.0.stop(proof, grace).await
    }

    async fn delete(&self, proof: &OwnershipProof) -> Result<(), VmError> {
        let name = proof.vm_name.to_string();
        let prefix = format!(
            "mf-{}-{}-",
            proof.vm_name.pool().as_str(),
            proof.host_id.as_str()
        );
        for listed in self.0.vms().keys() {
            if listed.starts_with(&prefix) || listed.starts_with(&name) {
                self.0.remove(listed);
            }
        }
        Ok(())
    }
}

fn definite(result: Result<(), VmError>) -> Result<(), VmError> {
    result.map_err(|_| VmError::Definite)
}

impl VmProvider for AmbiguousAsDefiniteProvider {
    async fn inventory(&self) -> Inventory {
        self.0.inventory().await
    }

    async fn clone_vm(
        &self,
        base: &BaseName,
        name: &OwnedVmName,
    ) -> Result<ProviderInstanceId, VmError> {
        self.0
            .clone_vm(base, name)
            .await
            .map_err(|_| VmError::Definite)
    }

    async fn start(&self, name: &OwnedVmName, options: &RunOptions) -> Result<(), VmError> {
        definite(self.0.start(name, options).await)
    }

    async fn stop(&self, proof: &OwnershipProof, grace: Millis) -> Result<(), VmError> {
        definite(self.0.stop(proof, grace).await)
    }

    async fn delete(&self, proof: &OwnershipProof) -> Result<(), VmError> {
        definite(self.0.delete(proof).await)
    }
}

impl VmProvider for MacBlindProvider {
    async fn inventory(&self) -> Inventory {
        self.0.inventory().await
    }

    async fn clone_vm(
        &self,
        base: &BaseName,
        name: &OwnedVmName,
    ) -> Result<ProviderInstanceId, VmError> {
        self.0.clone_vm(base, name).await
    }

    async fn start(&self, name: &OwnedVmName, options: &RunOptions) -> Result<(), VmError> {
        self.0.start(name, options).await
    }

    async fn stop(&self, proof: &OwnershipProof, _grace: Millis) -> Result<(), VmError> {
        self.0.set_running(&proof.vm_name.to_string(), false);
        Ok(())
    }

    async fn delete(&self, proof: &OwnershipProof) -> Result<(), VmError> {
        self.0.remove(&proof.vm_name.to_string());
        Ok(())
    }
}

impl VmProvider for EmptyInventoryProvider {
    async fn inventory(&self) -> Inventory {
        match self.0.inventory().await {
            Inventory::Incomplete { .. } => Inventory::Complete { vms: Vec::new() },
            complete @ Inventory::Complete { .. } => complete,
        }
    }

    async fn clone_vm(
        &self,
        base: &BaseName,
        name: &OwnedVmName,
    ) -> Result<ProviderInstanceId, VmError> {
        self.0.clone_vm(base, name).await
    }

    async fn start(&self, name: &OwnedVmName, options: &RunOptions) -> Result<(), VmError> {
        self.0.start(name, options).await
    }

    async fn stop(&self, proof: &OwnershipProof, grace: Millis) -> Result<(), VmError> {
        self.0.stop(proof, grace).await
    }

    async fn delete(&self, proof: &OwnershipProof) -> Result<(), VmError> {
        self.0.delete(proof).await
    }
}

#[test]
fn should_pass_every_case_when_the_provider_is_the_in_memory_fake() {
    // given
    let make = FakeWorld::new;

    // when
    let report = check_vm_provider_contract(&make);

    // then
    assert!(report.is_green(), "{report}");
}

#[test]
fn should_fail_the_sibling_case_when_a_provider_deletes_by_prefix() {
    // given
    let make = || FakeWorld::wrapped(PrefixDeleteProvider);

    // when
    let report = check_vm_provider_contract(&make);

    // then
    assert!(
        report
            .failed_cases()
            .contains(&ProviderCase::DeleteTouchesOnlyTarget),
        "{report}"
    );
}

#[test]
fn should_fail_the_hang_case_when_a_provider_reports_a_timeout_as_definite() {
    // given
    let make = || FakeWorld::wrapped(AmbiguousAsDefiniteProvider);

    // when
    let report = check_vm_provider_contract(&make);

    // then
    assert!(
        report
            .failed_cases()
            .contains(&ProviderCase::HangIsAmbiguous),
        "{report}"
    );
}

/// Says of every effect that failed that nothing was seen, also after it ran.
struct EverUnseenProvider(FakeVmProvider);

fn unseen<T>(result: Result<T, VmError>) -> Result<T, VmError> {
    result.map_err(|_| VmError::Unseen)
}

impl VmProvider for EverUnseenProvider {
    async fn inventory(&self) -> Inventory {
        self.0.inventory().await
    }

    async fn clone_vm(
        &self,
        base: &BaseName,
        name: &OwnedVmName,
    ) -> Result<ProviderInstanceId, VmError> {
        unseen(self.0.clone_vm(base, name).await)
    }

    async fn start(&self, name: &OwnedVmName, options: &RunOptions) -> Result<(), VmError> {
        unseen(self.0.start(name, options).await)
    }

    async fn stop(&self, proof: &OwnershipProof, grace: Millis) -> Result<(), VmError> {
        unseen(self.0.stop(proof, grace).await)
    }

    async fn delete(&self, proof: &OwnershipProof) -> Result<(), VmError> {
        unseen(self.0.delete(proof).await)
    }
}

#[test]
fn should_fail_a_case_of_the_unread_folder_when_a_provider_tells_the_two_apart_wrongly() {
    // given: one that spends a try on a folder it could not read, and one that says of a delete that ran
    // that it did not
    let spends = || FakeWorld::wrapped(AmbiguousAsDefiniteProvider);
    let forgets = || FakeWorld::wrapped(EverUnseenProvider);

    // when
    let [spends, forgets] = [
        check_vm_provider_contract(&spends).failed_cases(),
        check_vm_provider_contract(&forgets).failed_cases(),
    ];

    // then
    assert!(
        spends.contains(&ProviderCase::UnseenDidNothing),
        "{spends:?}"
    );
    assert!(
        forgets.contains(&ProviderCase::UnreadAfterADeleteIsAmbiguous),
        "{forgets:?}"
    );
}

#[test]
fn should_fail_the_mismatch_cases_when_a_provider_skips_the_instance_id() {
    // given
    let make = || FakeWorld::wrapped(MacBlindProvider);

    // when
    let report = check_vm_provider_contract(&make);

    // then
    let failed = report.failed_cases();
    assert!(
        failed.contains(&ProviderCase::StopRefusesMismatch)
            && failed.contains(&ProviderCase::DeleteRefusesMismatch),
        "{report}"
    );
}

#[test]
fn should_fail_the_listing_cases_when_a_provider_reads_a_failed_listing_as_empty() {
    // given
    let make = || FakeWorld::wrapped(EmptyInventoryProvider);

    // when
    let report = check_vm_provider_contract(&make);

    // then
    let failed = report.failed_cases();
    assert!(
        failed.contains(&ProviderCase::ListingFailureIncomplete)
            && failed.contains(&ProviderCase::HangIsAmbiguous)
            && failed.contains(&ProviderCase::ReobserveNeverReadsAFailureAsAbsence),
        "{report}"
    );
}

#[test]
fn should_fail_the_reobservation_case_when_a_provider_looks_only_for_the_exact_name() {
    // given
    let make = || FakeWorld::wrapped(ExactNameProvider);

    // when
    let report = check_vm_provider_contract(&make);

    // then
    assert!(
        report
            .failed_cases()
            .contains(&ProviderCase::ReobserveReadsTheTarget),
        "{report}"
    );
}

/// Never answers.
struct SilentProvider;

impl VmProvider for SilentProvider {
    async fn inventory(&self) -> Inventory {
        pending().await
    }

    async fn clone_vm(
        &self,
        _base: &BaseName,
        _name: &OwnedVmName,
    ) -> Result<ProviderInstanceId, VmError> {
        pending().await
    }

    async fn start(&self, _name: &OwnedVmName, _options: &RunOptions) -> Result<(), VmError> {
        pending().await
    }

    async fn stop(&self, _proof: &OwnershipProof, _grace: Millis) -> Result<(), VmError> {
        pending().await
    }

    async fn delete(&self, _proof: &OwnershipProof) -> Result<(), VmError> {
        pending().await
    }
}

#[test]
fn should_end_a_case_at_the_worlds_own_bound_when_a_provider_never_answers() {
    // given
    let make = || FakeWorld::wrapped(|_| SilentProvider).bounded(Duration::from_millis(3));

    // when
    let outcome = check_case(&make, ProviderCase::CloneGivesFreshIdentity);

    // then
    assert!(outcome.is_err_and(|why| why.contains("timed out after 3ms")));
}
