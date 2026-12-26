//! The metrics endpoint through the public API (RT-04, plan §12, dm §8, ADR 0092): the
//! catalogue of names, types and labels and one rendered exposition, both golden
//! (`tests/fixtures/metrics/`); no id in any label; and the loopback server's answers,
//! the Host check (DNS rebinding, ADR 0092) included.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use mayfly_adapter_github::{Operation, RequestCount, StatusClass};
use mayfly_composition::metrics::{
    self, CONTENT_TYPE, Endpoint, FAMILIES, Fleet, Inputs, PoolPoll, Scrape, render,
};
use mayfly_composition::supervise::Shutdown;
use mayfly_control::projection::views::{
    AttemptRow, HostRow, PendingEffectRow, PoolRow, QuarantineCaseRow, ScaleSetRow, TrippedBreaker,
};
use mayfly_control_domain::attempt::{QuarantineReason, RunnerRequestId, VanishDiscovery};
use mayfly_control_domain::demand::Capacity;
use mayfly_control_domain::operations::hostrun::{HostRunState, RunPhase};
use mayfly_control_domain::operations::quarantine::{EscalationLevel, Holds};
use mayfly_domain::{
    AttemptId, Deadline, DirectiveId, Epoch, Generation, HostId, ImageDigest, Millis, OwnedVmName,
    PoolName, Resources, Sample as _, Slot,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

/// Now, on the control plane's clock, in every synthetic input.
const NOW: u64 = 10_000_000;

fn golden(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/metrics")
        .join(name);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn pool(name: &str) -> PoolName {
    PoolName::new(name).unwrap_or_else(|e| panic!("{e}"))
}

fn attempt(id: u128, pool_name: &str, phase: &str) -> AttemptRow {
    AttemptRow {
        attempt_id: AttemptId::from_u128(id),
        pool: pool(pool_name),
        host_id: HostId::sample(),
        slot: Slot::new(0),
        generation: Generation::FIRST,
        vm_name: OwnedVmName::sample(),
        image_digest: ImageDigest::sample(),
        phase: phase.to_owned(),
        backoff_stage: None,
        backoff: None,
        quarantine: None,
        pending: None,
        pending_unknown: false,
        job: Some(RunnerRequestId(4_242_424_242)),
        retire_reason: None,
        desync: None,
        refused: None,
        vm_gone: None,
        capacity_refused_at: None,
        launch_refused_at: None,
        retirement_requested: None,
        unanswered: None,
        given_up: None,
        never_began: 0,
        home_unseen: None,
        takes_retirement: true,
        prepared_at: None,
        revision: 1,
        updated_at: Millis::new(1),
    }
}

fn pool_row(tripped: bool) -> PoolRow {
    PoolRow {
        mode: "active".to_owned(),
        config_revision: Some(1),
        tier: None,
        os: None,
        vm_resources: None,
        max_running: Some(2),
        min_prepared: Some(0),
        image_pin: None,
        pin_revision: None,
        tripped: if tripped {
            vec![TrippedBreaker {
                digest: ImageDigest::sample(),
                at: Millis::new(1),
            }]
        } else {
            Vec::new()
        },
        revision: 1,
    }
}

fn scale_set(pool_name: &str, assigned: u32) -> ScaleSetRow {
    ScaleSetRow {
        pool: Some(pool(pool_name)),
        phase: "active".to_owned(),
        assigned: Some(assigned),
        capacity: Capacity::NONE,
        waiting: 0,
        active: true,
        revision: 1,
    }
}

fn effect(id: u128, unknown_for_ms: Option<u64>) -> PendingEffectRow {
    PendingEffectRow {
        attempt_id: AttemptId::from_u128(id),
        pool: pool("mac"),
        host_id: HostId::sample(),
        directive_id: DirectiveId::from_u128(id + 1000),
        directive: "clone_vm".to_owned(),
        sent: true,
        unknown_since: unknown_for_ms.map(|age| Millis::new(NOW - age)),
        deadline: Deadline::at(Millis::new(NOW + 60_000)),
        questions: 0,
        folder_unseen: false,
    }
}

/// A view's row as the metrics decode it: through its stored JSON, so the narrow decode is
/// pinned against the views' own row types.
fn narrow<R: serde::Serialize, F: serde::de::DeserializeOwned>(row: &R) -> F {
    let value = serde_json::to_value(row).unwrap_or_else(|e| panic!("{e}"));
    serde_json::from_value(value).unwrap_or_else(|e| panic!("{e}"))
}

/// The attempts of [`fleet`]: several phases (one closed, one quarantined, two vanished).
fn attempts() -> Vec<AttemptRow> {
    let mut quarantined = attempt(3, "mac", "quarantined");
    quarantined.quarantine = Some(QuarantineReason::OwnershipDoubt);
    let mut vanished = attempt(4, "lin", "closed");
    vanished.desync = Some(VanishDiscovery::Inventory);
    let mut lost = attempt(5, "mac", "lost");
    lost.desync = Some(VanishDiscovery::StopVm);
    vec![
        attempt(1, "mac", "busy"),
        attempt(2, "mac", "busy"),
        quarantined,
        vanished,
        lost,
        attempt(6, "lin", "prepared"),
    ]
}

/// A fleet with a sample in every family: two pools, the [`attempts`], a host draining, a
/// tripped breaker, cases open and resolved; `mac` also has retired scale sets, inactive, before and after its active one,
/// whose counts are not its pool's.
fn fleet() -> Fleet {
    let host = HostRow {
        report_id: None,
        report_epoch: None,
        report: None,
        reserves: Resources::new(0, 0),
        admission_open: false,
        drain: "draining".to_owned(),
        terms: Vec::new(),
        revision: 1,
    };
    let mut retired = scale_set("mac", 9);
    retired.active = false;
    retired.phase = "deleted".to_owned();
    Fleet {
        attempts: attempts().iter().map(narrow).collect(),
        hosts: vec![narrow(&host)],
        pools: [
            ("pool-lin".to_owned(), narrow(&pool_row(false))),
            ("pool-mac".to_owned(), narrow(&pool_row(true))),
        ]
        .into_iter()
        .collect(),
        scale_sets: [
            retired.clone(),
            scale_set("mac", 3),
            scale_set("lin", 0),
            retired,
        ]
        .iter()
        .map(narrow)
        .collect(),
        cases: [
            (true, None),
            (true, Some(EscalationLevel::Page)),
            (false, Some(EscalationLevel::Page)),
        ]
        .map(|(open, escalation)| narrow(&case(open, escalation)))
        .to_vec(),
    }
}

fn case(open: bool, escalation: Option<EscalationLevel>) -> QuarantineCaseRow {
    QuarantineCaseRow {
        attempt_id: AttemptId::from_u128(3),
        open,
        inspected: false,
        reason: QuarantineReason::OwnershipDoubt,
        instance_id: None,
        holds: Holds {
            disk_bytes: 1,
            memory_bytes: None,
            macos_guest: false,
        },
        evidence: Vec::new(),
        opened_at: Millis::new(NOW - 1_000),
        escalation,
        resolution: None,
        revision: 1,
    }
}

fn run() -> HostRunState {
    HostRunState {
        phase: RunPhase::Operating,
        epoch: Epoch::new(7),
        ..HostRunState::initial()
    }
}

fn effects() -> Vec<PendingEffectRow> {
    vec![
        effect(11, Some(5_000)),
        effect(12, Some(120_000)),
        effect(13, Some(7_200_000)),
        effect(14, None),
    ]
}

fn requests() -> Vec<RequestCount> {
    vec![
        RequestCount {
            op: Operation::Poll,
            status_class: StatusClass::Success,
            count: 12,
        },
        RequestCount {
            op: Operation::InstallationToken,
            status_class: StatusClass::RateLimited,
            count: 1,
        },
    ]
}

fn polls() -> BTreeMap<PoolName, PoolPoll> {
    [
        (
            pool("mac"),
            PoolPoll {
                gap: 2,
                answered_at: Some(Millis::new(NOW - 1_250)),
            },
        ),
        (
            pool("lin"),
            PoolPoll {
                gap: 0,
                answered_at: None,
            },
        ),
    ]
    .into_iter()
    .collect()
}

fn exposition() -> String {
    let (run, view, effects, requests, polls) = (run(), fleet(), effects(), requests(), polls());
    render(&Inputs {
        run: &run,
        view: &view,
        effects: &effects,
        requests: &requests,
        polls: &polls,
        now: Millis::new(NOW),
    })
}

#[test]
fn should_match_the_golden_catalogue_when_the_families_are_listed() {
    // given
    let expected = golden("catalogue.txt");

    // when
    let listed: String = FAMILIES
        .iter()
        .map(|f| {
            let labels = if f.labels.is_empty() {
                "-".to_owned()
            } else {
                f.labels.join(",")
            };
            format!("{} {} {labels}\n", f.name, f.kind.as_str())
        })
        .collect();

    // then: a rename, a new label or a dropped family is a deliberate change of this golden
    assert!(listed == expected, "catalogue differs; listed:\n{listed}");
    for family in FAMILIES {
        assert!(family.name.starts_with("mayfly_"), "{}", family.name);
        assert_eq!(
            family.name.ends_with("_total"),
            family.kind == metrics::Kind::Counter,
            "{}",
            family.name
        );
        for label in family.labels {
            assert!(
                !label.contains("id") && !label.contains("name") && !label.contains("host"),
                "{}: {label} is not a bounded label",
                family.name
            );
        }
    }
}

#[test]
fn should_render_the_golden_exposition_when_every_family_has_a_sample() {
    // given
    let expected = golden("exposition.prom");

    // when
    let rendered = exposition();

    // then
    assert!(
        rendered == expected,
        "exposition differs; rendered:\n{rendered}"
    );
}

#[test]
fn should_show_no_id_when_the_fleet_holds_attempts_hosts_and_jobs() {
    // given
    let ids: Vec<String> = attempts()
        .iter()
        .flat_map(|row| {
            [
                row.attempt_id.to_string(),
                row.host_id.as_str().to_owned(),
                row.vm_name.to_string(),
                row.image_digest.to_string(),
                row.job.map(|job| job.0.to_string()).unwrap_or_default(),
            ]
        })
        .chain(effects().iter().map(|e| e.directive_id.to_string()))
        .collect();

    // when
    let rendered = exposition();

    // then
    for id in ids.iter().filter(|id| !id.is_empty()) {
        assert!(!rendered.contains(id.as_str()), "{id} in:\n{rendered}");
    }
}

/// A source that answers a fixed text, or fails.
struct Fixed(Result<String, String>);

impl Scrape for Fixed {
    async fn scrape(&self) -> Result<String, String> {
        self.0.clone()
    }
}

async fn ask(address: std::net::SocketAddr, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(address)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    stream
        .write_all(request)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let mut answer = String::new();
    stream
        .read_to_string(&mut answer)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    answer
}

#[tokio::test]
async fn should_answer_each_request_when_the_endpoint_serves() {
    // given
    let endpoint = Endpoint::bind(([127, 0, 0, 1], 0).into())
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let failing = Endpoint::bind(([127, 0, 0, 1], 0).into())
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let (address, failing_address) = (endpoint.address(), failing.address());
    let (source, broken) = (
        Fixed(Ok("mayfly_epoch 7\n".to_owned())),
        Fixed(Err("the host run does not read".to_owned())),
    );
    let stop = Shutdown::new();

    // when
    let script = async {
        let answers = [
            ask(address, b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n").await,
            ask(
                address,
                b"GET /other HTTP/1.1\r\nHost: 127.0.0.1:9464\r\n\r\n",
            )
            .await,
            ask(address, b"POST /metrics HTTP/1.1\r\nHost: [::1]\r\n\r\n").await,
            ask(address, b"nonsense\r\n\r\n").await,
            ask(address, b"GET /metrics HTTP/1.1\r\n\r\n").await,
            ask(
                address,
                b"GET /metrics HTTP/1.1\r\nHost: attacker.example\r\n\r\n",
            )
            .await,
            ask(
                failing_address,
                b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await,
        ];
        stop.cancel();
        answers
    };
    let ((), (), answers) = tokio::join!(
        metrics::serve(&endpoint, &source, stop.signal()),
        metrics::serve(&failing, &broken, stop.signal()),
        script
    );

    // then
    let [ok, missing, method, bad, hostless, rebound, unavailable] = answers;
    assert!(ok.starts_with("HTTP/1.1 200 OK\r\n"), "{ok}");
    assert!(
        ok.contains(&format!("Content-Type: {CONTENT_TYPE}\r\n")),
        "{ok}"
    );
    assert!(ok.contains("Connection: close\r\n"), "{ok}");
    assert!(ok.ends_with("\r\n\r\nmayfly_epoch 7\n"), "{ok}");
    assert!(missing.starts_with("HTTP/1.1 404 "), "{missing}");
    assert!(method.starts_with("HTTP/1.1 405 "), "{method}");
    assert!(method.contains("Allow: GET\r\n"), "{method}");
    assert!(bad.starts_with("HTTP/1.1 400 "), "{bad}");
    assert!(hostless.starts_with("HTTP/1.1 400 "), "{hostless}");
    assert!(rebound.starts_with("HTTP/1.1 421 "), "{rebound}");
    assert!(!rebound.contains("mayfly_epoch"), "{rebound}");
    assert!(unavailable.starts_with("HTTP/1.1 503 "), "{unavailable}");
    assert!(address.ip().is_loopback());
}

#[test]
fn should_hold_the_bounds_adr_0092_documents_when_the_server_is_built() {
    // given: the bounds ADR 0092 decision 3 and 5 promise; the server's own tests pin that each
    // is enforced, this one that none moved (a change is the owner's, with the ADR)
    let documented = (
        4,
        8 * 1024,
        Duration::from_secs(5),
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_secs(5),
    );

    // when
    let built = (
        metrics::MAX_CONNECTIONS,
        metrics::MAX_REQUEST_HEAD,
        metrics::REQUEST_DEADLINE,
        metrics::SCRAPE_DEADLINE,
        metrics::WRITE_DEADLINE,
        metrics::FRESH_FOR,
    );

    // then
    assert_eq!(built, documented);
}
