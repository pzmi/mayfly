//! The `VmProvider` contract against real Tart (HW-01): macOS only, with the `real-tart`
//! feature, in the dedicated `TART_HOME` the hardware lane names through
//! `cargo xtask test --only real-tart --real-tart-home <DIR>` (which sets
//! `MAYFLY_REAL_TART_HOME`). The home must hold a local base `mfb-contract` (the lane prepares
//! it), which the world records as the deployment's own in a record of its own (ADR 0087). With
//! the feature on and no home, the test fails: it is never skipped.
//!
//! The cases that need an injected fault (VP-11 hangs, VP-12 failed listings) and the child
//! environments (VP-16) are the fake-tart run's: real Tart cannot be made to hang on cue, and it
//! keeps no record of its environment. Signals to `tart run` are read from the shims' `exit.json`
//! (a run a signal ended says which).
//!
//! A case that fails, or whose world panics, prints a line `hw01-case <id> fail <JSON array>` that
//! says why (`witness::case`), and the others go on. Every call of Tart ends: the adapter's at its own
//! deadlines, this file's at [`CALL`]; a case at [`CASE`], the suite at the `hardware` profile's limit
//! (`.config/nextest.toml`). None of them has been measured on a Mac.

#![cfg(all(target_os = "macos", feature = "real-tart"))]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use mayfly_adapter_tart::bases::{
    BaseEntry, BaseState, RECIPE_VERSION, Signature, SignaturePolicy, SignatureResult,
};
use mayfly_adapter_tart::proof::vm_dir;
use mayfly_adapter_tart::shim::{self, ExitRecord};
use mayfly_adapter_tart::verify;
use mayfly_adapter_tart::{BaseRecords, Deadlines, ShimProgram, TartConfig, TartProvider};
use mayfly_data::BaseName;
use mayfly_domain::{ImageDigest, Sample};
use mayfly_testkit_data::Op;
use mayfly_testkit_data::provider_contract::{
    ListingFault, Lost, ProviderCase, ProviderWorld, check_case,
};
use mayfly_testkit_shared::child_env::cleared;

#[path = "tart/witness.rs"]
mod witness;

/// How long one call of Tart by this file may take.
const CALL: Duration = Duration::from_secs(600);

/// How long one case may take: longer than all its steps' own deadlines, so that those say which
/// step it was.
const CASE: Duration = Duration::from_secs(3600);

fn home() -> PathBuf {
    let home = std::env::var_os("MAYFLY_REAL_TART_HOME")
        .expect("MAYFLY_REAL_TART_HOME: run through `cargo xtask test --only real-tart`");
    PathBuf::from(home)
}

fn on_path(name: &str) -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|d| d.join(name))
                .find(|p| p.is_file())
        })
        .unwrap_or_else(|| panic!("{name} is not on PATH"))
}

fn sibling(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("the test executable");
    let path = exe
        .parent()
        .and_then(Path::parent)
        .expect("target/<profile>/deps")
        .join(name);
    assert!(path.is_file(), "{} is not built", path.display());
    path
}

struct RealTart {
    shims: tempfile::TempDir,
    /// The wrapper that logs what the adapter asks of Tart.
    tart: PathBuf,
    records: Arc<BaseRecords>,
    provider: TartProvider,
}

impl RealTart {
    fn new(tart: &Path) -> Self {
        let shims = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        let records = Arc::new(BaseRecords::open(shims.path().join("state/bases.json")));
        let provider = TartProvider::new(Self::config(tart, shims.path()), Arc::clone(&records));
        Self {
            shims,
            tart: tart.to_owned(),
            records,
            provider,
        }
    }

    fn config(tart: &Path, shims: &Path) -> TartConfig {
        TartConfig {
            tart: tart.to_owned(),
            tart_home: home(),
            shims: shims.to_path_buf(),
            shim: ShimProgram {
                program: sibling("mayfly"),
                args: vec!["vm-shim".into()],
            },
            environment: std::env::vars_os().collect(),
            deadlines: Deadlines::host(),
            output_limit: 1 << 20,
            run_log_limit: 1 << 20,
            poll: Duration::from_millis(250),
            redact: Vec::new(),
        }
    }

    /// Real Tart, without the wrapper's log.
    fn ask(&self, args: &[&str]) -> Result<Output, String> {
        let mut command = cleared(on_path("tart"));
        command
            .env("TART_HOME", home())
            .env("TART_NO_AUTO_PRUNE", "1")
            .args(args);
        witness::output(&mut command, CALL).map_err(|e| format!("tart {}: {e}", args.join(" ")))
    }

    /// The same.
    ///
    /// # Panics
    /// It did not end.
    fn tart(&self, args: &[&str]) -> Output {
        self.ask(args).unwrap_or_else(|e| panic!("{e}"))
    }
}

impl Drop for RealTart {
    fn drop(&mut self) {
        let listed = self.ask(&["list", "--format", "json", "--source", "local"]);
        let entries: Vec<serde_json::Value> = listed
            .ok()
            .and_then(|listed| serde_json::from_slice(&listed.stdout).ok())
            .unwrap_or_default();
        for name in entries.iter().filter_map(|e| e["Name"].as_str()) {
            if name.starts_with("mf-")
                || name.ends_with("-copy")
                || name == "foreign-vm"
                || name == "mfb-stray"
            {
                let _stopped = self.ask(&["stop", name, "--timeout", "30"]);
                let _deleted = self.ask(&["delete", name]);
            }
        }
    }
}

impl ProviderWorld for RealTart {
    type Provider = TartProvider;

    fn provider(&self) -> &TartProvider {
        &self.provider
    }

    fn case_bound(&self) -> Duration {
        CASE
    }

    fn restart(&mut self) {
        let config = Self::config(&self.tart, self.shims.path());
        self.provider = TartProvider::new(config, Arc::clone(&self.records));
    }

    fn seed_base(&self, base: &BaseName) {
        let got = self.tart(&["get", base.as_str(), "--format", "json"]);
        assert!(
            got.status.success(),
            "the hardware lane prepares the base {base}: {}",
            witness::told(&got)
        );
        let info: serde_json::Value = serde_json::from_slice(&got.stdout).expect("get json");
        let mac = info["MACAddress"]
            .as_str()
            .expect("a MAC")
            .to_ascii_lowercase();
        let dir = vm_dir(&home(), base.as_str());
        let entry = BaseEntry {
            base_id: "5eed".repeat(8),
            deployment_id: "hardware-lane".to_owned(),
            source_ref: format!("registry.example/seed@{}", ImageDigest::sample()),
            source_digest: ImageDigest::sample(),
            tart_version: "2.41.1".to_owned(),
            runner_version: "2.330.0".to_owned(),
            runner_sha256: "5a".repeat(32),
            launcher_revision: None,
            launcher_sha256: None,
            build_recipe_version: RECIPE_VERSION,
            state: BaseState::Ready,
            quarantine: None,
            vm_mac: Some(mac),
            vm_file_identity: verify::identity(&dir),
            final_fingerprint: verify::fingerprint(&dir),
            signature: Signature {
                policy: SignaturePolicy::DigestOnly,
                result: SignatureResult::NotChecked,
            },
            clones: BTreeMap::new(),
            clone_disks: BTreeMap::new(),
        };
        self.records
            .update(|record| record.bases.insert(base.to_string(), entry))
            .expect("record the base");
    }

    fn seed_foreign(&self, name: &str) {
        let made = self.tart(&["clone", "mfb-contract", name]);
        assert!(
            made.status.success(),
            "tart clone {name}: {}",
            witness::told(&made)
        );
    }

    fn exists(&self, name: &str) -> Option<bool> {
        let out = self.tart(&["get", name, "--format", "json"]);
        out.status.success().then(|| {
            serde_json::from_slice::<serde_json::Value>(&out.stdout)
                .ok()
                .and_then(|v| v["Running"].as_bool())
                .unwrap_or(false)
        })
    }

    fn hang_next(&self, _op: Op) {
        panic!("real Tart cannot be made to hang on cue: VP-11 runs over the fake");
    }

    fn fail_next_listing(&self, _fault: ListingFault) {
        panic!("real Tart cannot be made to fail a listing on cue: VP-12 runs over the fake");
    }

    fn lose_sight(&self, _when: Lost) {
        panic!("real Tart's folder cannot be taken away on cue: VP-20 and VP-21 run over the fake");
    }

    fn signals_to_runs(&self) -> Vec<String> {
        let Ok(dirs) = std::fs::read_dir(self.shims.path()) else {
            return Vec::new();
        };
        dirs.filter_map(Result::ok)
            .filter_map(|d| shim::read_json::<ExitRecord>(&d.path().join(shim::EXIT)))
            .filter_map(|exit| exit.signal.map(|s| format!("signal {s}")))
            .collect()
    }

    fn child_environments(&self) -> Vec<BTreeSet<String>> {
        Vec::new()
    }
}

const ON_REAL_TART: [ProviderCase; 15] = [
    ProviderCase::CloneGivesFreshIdentity,
    ProviderCase::CloneOntoExistingRefused,
    ProviderCase::CloneNeedsLocalBase,
    ProviderCase::StartRuns,
    ProviderCase::StartOfRunningRefused,
    ProviderCase::StopByProof,
    ProviderCase::StopRefusesMismatch,
    ProviderCase::DeleteEnsuresAbsent,
    ProviderCase::DeleteRefusesMismatch,
    ProviderCase::DeleteTouchesOnlyTarget,
    ProviderCase::InventoryExact,
    ProviderCase::RestartReadopts,
    ProviderCase::NoSignalToRun,
    ProviderCase::CloneNeedsOwnedBase,
    ProviderCase::ReobserveReadsTheTarget,
];

#[test]
fn should_pass_the_vm_provider_contract_when_tart_is_real() {
    // given
    let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");

    // when
    let mut failures = Vec::new();
    for case in ON_REAL_TART {
        let log = dir.path().join(format!("{}.log", case.id()));
        let tart = dir.path().join(format!("{}-tart", case.id()));
        witness::tart(&tart, &on_path("tart"), &log);
        if let Err(said) = witness::case(&log, || check_case(&|| RealTart::new(&tart), case)) {
            witness::verdict(case.id(), "fail", &said);
            failures.push(format!("{case}: {}", said[0]));
        }
    }

    // then
    assert!(failures.is_empty(), "{failures:#?}");
}
