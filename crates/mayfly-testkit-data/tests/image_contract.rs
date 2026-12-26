//! The `ImageStore` contract's own tests (ver §5): the in-memory store passes every case, and
//! each deliberately broken store of ver §5 fails exactly the cases that exist to catch it.

use std::collections::BTreeSet;
use std::future::pending;
use std::time::Duration;

use mayfly_data::{BaseName, ImageListing, ImageStore, OpenEffect, VmError};
use mayfly_domain::ImageDigest;
use mayfly_testkit_data::image_contract::{
    ImageCase, MemoryWorld, check_case, check_image_store_contract,
};
use mayfly_testkit_data::{
    BaseEvictingStore, GuessingSizeStore, InPlaceStore, NameEvictingStore, NeverDoneStore,
    NoLauncherStore, StickyBaseStore, TagPullStore, TrustingMeasureStore,
};

#[test]
fn should_pass_every_case_when_the_store_is_the_in_memory_images() {
    // given
    let make = MemoryWorld::new;

    // when
    let report = check_image_store_contract(&make);

    // then
    assert!(report.is_green(), "{report}");
}

#[test]
fn should_fail_the_digest_and_drift_cases_when_a_store_pulls_by_tag() {
    // given
    let make = || MemoryWorld::wrapped(TagPullStore);

    // when
    let report = check_image_store_contract(&make);

    // then
    assert_eq!(
        report.failed_cases(),
        BTreeSet::from([ImageCase::PullByDigest, ImageCase::PullRefusesDrift]),
        "{report}"
    );
}

#[test]
fn should_fail_the_reference_case_when_a_store_evicts_a_referenced_base() {
    // given
    let make = || MemoryWorld::wrapped(BaseEvictingStore);

    // when
    let report = check_image_store_contract(&make);

    // then
    assert_eq!(
        report.failed_cases(),
        BTreeSet::from([ImageCase::EvictRefusesReferenced]),
        "{report}"
    );
}

#[test]
fn should_fail_the_foreign_and_identity_cases_when_a_store_evicts_by_name() {
    // given
    let make = || MemoryWorld::wrapped(NameEvictingStore);

    // when
    let report = check_image_store_contract(&make);

    // then
    assert_eq!(
        report.failed_cases(),
        BTreeSet::from([
            ImageCase::EvictRefusesForeign,
            ImageCase::EvictRefusesIdentityMismatch
        ]),
        "{report}"
    );
}

#[test]
fn should_fail_the_measure_case_when_a_store_guesses_a_disk() {
    // given
    let make = || MemoryWorld::wrapped(GuessingSizeStore);

    // when
    let report = check_image_store_contract(&make);

    // then
    assert_eq!(
        report.failed_cases(),
        BTreeSet::from([ImageCase::MeasureFromManifest]),
        "{report}"
    );
}

#[test]
fn should_fail_the_measure_case_when_a_store_measures_without_checking_the_digest() {
    // given
    let make = || MemoryWorld::wrapped(TrustingMeasureStore);

    // when
    let report = check_image_store_contract(&make);

    // then
    assert_eq!(
        report.failed_cases(),
        BTreeSet::from([ImageCase::MeasureFromManifest]),
        "{report}"
    );
}

#[test]
fn should_fail_the_rebuild_case_when_a_store_keeps_a_gone_base_on_record() {
    // given
    let make = || MemoryWorld::wrapped(StickyBaseStore);

    // when
    let report = check_image_store_contract(&make);

    // then
    assert_eq!(
        report.failed_cases(),
        BTreeSet::from([ImageCase::RebuildsGoneBase]),
        "{report}"
    );
}

#[test]
fn should_fail_the_launcher_case_when_a_store_records_a_launcher_it_did_not_put_in() {
    // given
    let make = || MemoryWorld::wrapped(NoLauncherStore);

    // when
    let report = check_image_store_contract(&make);

    // then
    assert_eq!(
        report.failed_cases(),
        BTreeSet::from([ImageCase::HoldsShippedLauncher]),
        "{report}"
    );
}

#[test]
fn should_fail_the_upgrade_case_when_a_store_rebuilds_a_stale_base_in_place() {
    // given
    let make = || MemoryWorld::wrapped(InPlaceStore);

    // when
    let report = check_image_store_contract(&make);

    // then
    assert_eq!(
        report.failed_cases(),
        BTreeSet::from([ImageCase::OlderLauncherStillServes]),
        "{report}"
    );
}

#[test]
fn should_fail_the_build_case_when_a_store_names_what_is_over_as_open() {
    // given
    let make = || MemoryWorld::wrapped(NeverDoneStore);

    // when
    let report = check_image_store_contract(&make);

    // then
    assert_eq!(
        report.failed_cases(),
        BTreeSet::from([ImageCase::MaterialiseBase]),
        "{report}"
    );
}

/// Never answers.
struct SilentStore;

impl ImageStore for SilentStore {
    fn left_open(&self) -> Result<Vec<OpenEffect>, VmError> {
        Ok(Vec::new())
    }

    async fn list(&self) -> Result<ImageListing, VmError> {
        pending().await
    }

    async fn measure(&self, _digest: &ImageDigest) -> Result<u64, VmError> {
        pending().await
    }

    async fn pull(&self, _digest: &ImageDigest) -> Result<(), VmError> {
        pending().await
    }

    async fn materialise(
        &self,
        _digest: &ImageDigest,
        _base: &BaseName,
        _runner: &str,
    ) -> Result<(), VmError> {
        pending().await
    }

    async fn evict(&self, _base: &BaseName) -> Result<(), VmError> {
        pending().await
    }
}

#[test]
fn should_end_a_case_at_the_worlds_own_bound_when_a_store_never_answers() {
    // given
    let make = || MemoryWorld::wrapped(|_| SilentStore).bounded(Duration::from_millis(3));

    // when
    let outcome = check_case(&make, ImageCase::PullByDigest);

    // then
    assert!(outcome.is_err_and(|why| why.contains("timed out after 3ms")));
}
