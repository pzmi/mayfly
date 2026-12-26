//! `operate` and `doctor` in process (unit level), against a canned server: a Unix socket in a
//! tempdir served by a test thread that answers each connection with the lines it was given,
//! so every rendering and exit code is pinned without a daemon (the black-box tests in
//! `tests/operator.rs` run the real one).

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;

use mayfly_composition::operator::host_checks::SystemHost;
use mayfly_composition::operator::wire::{
    self, Answer, AttemptStatus, Desync, EventLine, FailingListing, Following, HostStatus,
    ImageOnHost, Lagged, OpenCase, PoolList, PoolOnHost, PoolStatus, ProviderLimited,
    QuarantineList, QuarantineResolution, QuarantinedVm, Reaper, Request, Reset, RunStatus,
    SilentGuest, SizingValue, Status, Sweep, Tripped, Trust, UnreadFolder, UnrecognisedRunner,
    Value, Vm, VmList,
};
use mayfly_composition::paths::PlatformEnv;

use super::{BUSY, REFUSED, Target, UNAVAILABLE, USAGE, doctor_on, operate};

/// A socket that answers its n-th connection with the n-th list of lines, then closes it.
struct Canned {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    thread: Option<std::thread::JoinHandle<Vec<String>>>,
}

impl Canned {
    fn new(answers: Vec<Vec<String>>) -> Self {
        let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let socket = dir.path().join("mayfly.sock");
        let listener = UnixListener::bind(&socket).unwrap_or_else(|e| panic!("{e}"));
        let thread = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for lines in answers {
                let (stream, _) = listener.accept().unwrap_or_else(|e| panic!("{e}"));
                let mut reader = BufReader::new(stream);
                let mut request = String::new();
                let _ = reader.read_line(&mut request);
                requests.push(request);
                let mut stream = reader.into_inner();
                for line in lines {
                    let _ = writeln!(stream, "{line}");
                }
            }
            requests
        });
        Self {
            _dir: dir,
            socket,
            thread: Some(thread),
        }
    }

    fn target(&self) -> Target {
        Target {
            socket: Some(self.socket.clone()),
            config: None,
        }
    }

    /// The request lines the server read.
    fn requests(mut self) -> Vec<String> {
        self.thread
            .take()
            .map(|t| t.join().unwrap_or_else(|_| panic!("the canned server")))
            .unwrap_or_default()
    }
}

fn line(answer: &Answer) -> String {
    wire::compact(answer)
}

/// The served answer line of a result.
macro_rules! served {
    ($result:expr) => {
        line(&Answer::served(&$result))
    };
}

fn failed(code: &str) -> String {
    line(&Answer::failed(code, format!("refused: {code}")))
}

fn value(text: &str) -> Value {
    text.parse().unwrap_or_else(|e| panic!("{e}"))
}

fn status() -> Status {
    Status {
        host: "h1".to_owned(),
        version: "9.9.9".to_owned(),
        run: RunStatus {
            number: 2,
            epoch: 3,
            phase: "operating".to_owned(),
            ready: false,
            cleanup: false,
            safe_mode: Some("epoch_below_floor".to_owned()),
            safe_mode_detail: None,
            unnoted: None,
        },
        sizing: vec![
            SizingValue {
                key: "vm_slots".to_owned(),
                value: "unknown".to_owned(),
                source: "measured".to_owned(),
                reason: Some("cpus_unreadable".to_owned()),
            },
            SizingValue {
                key: "macos_guests".to_owned(),
                value: "2".to_owned(),
                source: "apple_limit".to_owned(),
                reason: None,
            },
        ],
        unmeasured_images: vec!["sha256:ab".to_owned()],
        pools: vec![PoolStatus {
            name: "mac".to_owned(),
            mode: "active".to_owned(),
            image: None,
            max_running: Some(2),
            min_prepared: Some(1),
            tripped: vec![Tripped {
                digest: "sha256:cd".to_owned(),
                at: 1,
            }],
            hosts: vec![PoolOnHost {
                host: "h1".to_owned(),
                terms_open: false,
                placement: None,
                leases: 0,
            }],
        }],
        hosts: vec![HostStatus {
            host: "h1".to_owned(),
            admission_open: false,
            drain: "draining".to_owned(),
            leases: 1,
            unknown_placements: 1,
            failing_listing: Some(FailingListing {
                listing: "images".to_owned(),
                since: 5,
                failing_for_secs: 90,
                recovery_waits: true,
            }),
            images: vec![ImageOnHost {
                image: "sha256:ef".to_owned(),
                phase: "failed".to_owned(),
                pinned: true,
                waiting_for_host: None,
                unknown_since: None,
                fruitless_tries: None,
                next_try_in_secs: None,
                left_behind: vec!["mfb-1".to_owned()],
                held_by: Vec::new(),
            }],
        }],
        attempts: AttemptStatus {
            by_phase: BTreeMap::new(),
            unknown_effects: 1,
            desync: vec![Desync {
                attempt: "a1".to_owned(),
                pool: "mac".to_owned(),
                vm: "mf-1".to_owned(),
                discovered_by: "inventory".to_owned(),
                note: "vanished".to_owned(),
            }],
            quarantine_cases: vec![OpenCase {
                attempt: "a2".to_owned(),
                reason: "ownership_doubt".to_owned(),
                opened_at: 6,
                level: Some("ticket".to_owned()),
                resolution: None,
            }],
            provider_limited: vec![ProviderLimited {
                attempt: "a3".to_owned(),
                pool: "mac".to_owned(),
                directive: "stop_vm".to_owned(),
                since: 7,
                note: "no answer".to_owned(),
            }],
            silent_guests: vec![SilentGuest {
                attempt: "a4".to_owned(),
                pool: "mac".to_owned(),
                vm: "mf-4".to_owned(),
                asked: 2,
                never_began: 0,
                gives_up_after: 3,
                given_up: false,
                note: "asked 2 times".to_owned(),
            }],
            unread_folders: vec![UnreadFolder {
                attempt: "a5".to_owned(),
                pool: "mac".to_owned(),
                vm: "mf-5".to_owned(),
                folders: vec!["/vms/tart".to_owned()],
                since: 9,
                note: "waits".to_owned(),
            }],
        },
        tart_folders: Vec::new(),
        vm_folders: Vec::new(),
        settling_bases: Vec::new(),
        quarantined_former_bases: Vec::new(),
        metrics: Some("127.0.0.1:9464".to_owned()),
    }
}

fn run(target: &Target, request: &Request, json: bool) -> (u8, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = operate(
        target,
        request,
        json,
        &PlatformEnv::default(),
        &mut out,
        &mut err,
    );
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

#[test]
fn should_print_each_answer_for_a_person_when_the_daemon_serves_it() {
    // given
    let vm = Vm {
        attempt: "a1".to_owned(),
        pool: "mac".to_owned(),
        host: "h1".to_owned(),
        vm: "mf-1".to_owned(),
        phase: "lost".to_owned(),
        pending: Some("stop_vm".to_owned()),
        pending_unknown: true,
        job: None,
        desync: Some("stop_vm".to_owned()),
        note: Some("vanished".to_owned()),
        tart_folder: None,
    };
    let canned = Canned::new(vec![
        vec![served!(status())],
        vec![served!(PoolList {
            pools: status().pools,
        })],
        vec![served!(VmList { vms: vec![vm] })],
        vec![served!(VmList { vms: Vec::new() })],
        vec![served!(Reset {
            reset: vec!["sha256:cd".to_owned()],
        })],
        vec![served!(value("{}"))],
        vec![served!(value("{}"))],
        vec![served!(value("{}"))],
        vec![served!(value("{}"))],
        vec![served!(value("{}"))],
        vec![served!(value(r#"{"unexpected": true}"#))],
    ]);
    let target = canned.target();
    let pool = || "mac".to_owned();

    // when
    let printed: Vec<(u8, String, String)> = [
        Request::Status,
        Request::PoolList,
        Request::VmList,
        Request::VmList,
        Request::PoolResetBreaker {
            pool: pool(),
            digest: None,
        },
        Request::PoolPause { pool: pool() },
        Request::PoolResume { pool: pool() },
        Request::PoolDrain { pool: pool() },
        Request::HostDrain {
            deadline_secs: None,
        },
        Request::HostResume,
        Request::Status,
    ]
    .iter()
    .map(|request| run(&target, request, false))
    .collect();

    // then
    assert!(printed.iter().all(|(code, _, _)| *code == 0), "{printed:?}");
    let out: Vec<&str> = printed.iter().map(|(_, out, _)| out.as_str()).collect();
    assert!(
        out[0].starts_with(
            "host h1  mayflyd 9.9.9  run 2 epoch 3 operating not ready  SAFE MODE (epoch_below_floor)\n"
        ),
        "{}",
        out[0]
    );
    for line in [
        "pool mac: active, image none, breaker tripped for sha256:cd\n",
        "  on host h1: terms closed, placement none, leases 0\n",
        "host h1: admission closed, drain draining, leases 1, unknown placements 1\n",
        "host h1: images listing failing for 90 s; recovery waits for it: see `mayfly doctor`\n",
        "host h1: image sha256:ef: the VM mfb-1 is there and is no base mayfly can use",
        "attempts: none; unknown effects 1\n",
        "desync: attempt a1 (pool mac, vm mf-1): vanished\n",
        "no answer: attempt a4 (pool mac, vm mf-4): asked 2 times\n",
        "vm not read: attempt a5 (pool mac, vm mf-5): waits\n",
        "sizing: vm_slots=unknown (measured, cpus_unreadable), macos_guests=2 (apple_limit)\n",
        "sizing: image sha256:ab not measured (its disk is unknown)\n",
        "metrics: http://127.0.0.1:9464/metrics (loopback only)\n",
    ] {
        assert!(out[0].contains(line), "{line} in {}", out[0]);
    }
    assert!(out[1].starts_with("pool mac: active"), "{}", out[1]);
    assert_eq!(
        out[2],
        "a1 mac h1 mf-1 lost waiting on stop_vm (outcome unknown): vanished\n"
    );
    assert_eq!(out[3], "no VMs\n");
    assert_eq!(out[4], "pool mac: breaker reset for sha256:cd\n");
    assert_eq!(
        &out[5..10],
        [
            "pool mac paused\n",
            "pool mac resumed\n",
            "pool mac draining\n",
            "host draining\n",
            "host resumed\n"
        ]
    );
    // a result this build cannot read for a person is printed as its JSON
    assert!(out[10].contains("\"unexpected\": true"), "{}", out[10]);
    let requests = canned.requests();
    assert!(
        requests[0].contains(r#""command":"status""#),
        "{requests:?}"
    );
    assert!(requests.iter().all(|r| r.contains(r#""api":1"#)));
}

#[test]
fn should_stream_events_and_end_with_the_refusal_when_the_daemon_stops_the_stream() {
    // given: the follow's first line, a lag, an event, then a refusal
    let event = EventLine {
        recorded_at: 5,
        stream: "pool-mac".to_owned(),
        revision: 2,
        kind: "pool_paused".to_owned(),
        schema_version: 1,
        payload: Value::Null,
    };
    let lines = vec![
        served!(Following { following: true }),
        served!(Lagged { lagged: 3 }),
        served!(event),
        failed("busy"),
    ];
    let canned = Canned::new(vec![lines.clone(), lines]);
    let target = canned.target();
    let request = Request::Events {
        follow: true,
        since_secs: Some(60),
    };

    // when
    let human = run(&target, &request, false);
    let json = run(&target, &request, true);

    // then
    assert_eq!(human.0, BUSY);
    assert_eq!(
        human.1,
        "(3 committed units not shown: this follower fell behind)\n5 pool-mac@2 pool_paused v1 null\n"
    );
    assert_eq!(human.2, "mayfly: busy: refused: busy\n");
    assert_eq!(json.0, BUSY);
    assert!(json.1.starts_with(r#"{"lagged":3}"#), "{}", json.1);
    assert!(json.1.contains(r#""kind":"pool_paused""#), "{}", json.1);
    assert!(json.1.contains(r#""code": "busy""#), "{}", json.1);
    drop(canned.requests());
}

#[test]
fn should_exit_with_the_matching_code_when_the_daemon_cannot_serve() {
    // given: a refusal, an answer with no failure document, an unreadable line
    let canned = Canned::new(vec![
        vec![failed("already_paused")],
        vec![r#"{"api":1,"ok":false}"#.to_owned()],
        vec!["not json".to_owned()],
    ]);
    let target = canned.target();
    let pause = Request::PoolPause {
        pool: "mac".to_owned(),
    };
    let nowhere = Target {
        socket: Some("/nonexistent/mayfly.sock".into()),
        config: None,
    };
    let bad_config = Target {
        socket: None,
        config: Some("/nonexistent/config.toml".into()),
    };

    // when
    let refused = run(&target, &pause, true);
    let bare = run(&target, &pause, false);
    let garbled = run(&target, &pause, false);
    let unreachable = run(&nowhere, &Request::Status, false);
    let unloadable = run(&bad_config, &Request::Status, false);
    let homeless = run(&Target::default(), &Request::Status, false);

    // then
    assert_eq!(refused.0, REFUSED);
    assert!(
        refused.1.contains(r#""code": "already_paused""#),
        "{}",
        refused.1
    );
    assert_eq!(
        bare,
        (REFUSED, String::new(), "mayfly: refused\n".to_owned())
    );
    assert_eq!(garbled.0, REFUSED);
    assert!(
        garbled
            .2
            .starts_with("mayfly: mayflyd answered something unreadable")
    );
    assert_eq!(unreachable.0, UNAVAILABLE);
    assert_eq!(unloadable.0, 78);
    assert_eq!(homeless.0, USAGE);
    drop(canned.requests());
}

#[test]
fn should_report_each_check_when_doctor_meets_a_daemon_in_trouble() {
    // given: a daemon in safe mode, not ready, a breaker tripped, a desync, an unrecognised
    // runner and its pools refused for the fork-PR setting (GH-08); then an older daemon that
    // knows no `reaper` and no `trust`
    let reaper = Reaper {
        last: Some(Sweep {
            trigger: "run_started".to_owned(),
            at_ms: 1,
            listed: 2,
            deregistered: 0,
            pending: 0,
            unrecognised: vec![UnrecognisedRunner {
                id: 41,
                name: "mf-h0123456789abcde-lin-1".to_owned(),
                scale_set: Some(7),
            }],
            foreign: 1,
        }),
        failure: None,
    };
    let trust = Trust {
        fork_pr_setting: "refused".to_owned(),
        permissions_read: true,
        ..Trust::default()
    };
    let canned = Canned::new(vec![
        vec![served!(status())],
        vec![served!(reaper)],
        vec![served!(trust)],
        vec![served!(status())],
        vec![failed("unknown_command")],
        vec![failed("unknown_command")],
        vec![failed("unauthorised")],
    ]);
    let named = canned.target();
    let bin = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
    let tart = bin.path().join("tart");
    std::fs::write(&tart, "#!/bin/sh\n").unwrap_or_else(|e| panic!("{e}"));
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tart, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("{e}"));
    }
    let path = bin.path().as_os_str().to_owned();
    let doctor_of = |target: &Target, json: bool, path: Option<&std::ffi::OsStr>| {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = doctor_on(
            &mut no_mac_host(&PlatformEnv::default()),
            target,
            json,
            &PlatformEnv::default(),
            path,
            &mut out,
            &mut err,
        );
        let out = String::from_utf8_lossy(&out).into_owned();
        (code, without_host_checks(&out))
    };
    let bad_config = Target {
        socket: None,
        config: Some("/nonexistent/config.toml".into()),
    };

    // when
    let human = doctor_of(&named, false, Some(&path));
    let json = doctor_of(&named, true, None);
    let refused = doctor_of(&named, false, Some(&path));
    let homeless = doctor_of(&bad_config, false, None);

    // then
    assert_eq!(human.0, REFUSED);
    assert_eq!(
        human.1,
        "warn config: no --config given: not checked; the socket is the one --socket names\n\
         warn image_manifests: no --config given: there was no image manifest to check\n\
         warn folders: no --config given: there were no folders to check\n\
         ok   tart: found on PATH\n\
         ok   daemon: mayflyd 9.9.9 answers: run 2, epoch 3, operating\n\
         warn ready: the run has not reported ready yet\n\
         FAIL safe_mode: in safe mode (epoch_below_floor): nothing is created or destroyed\n\
         FAIL listing: the image listing of host h1 has failed for 90 s (since 5 ms Unix time); \
         recovery waits for it, so no job starts: check that `tart list --source oci` and \
         `tart get <base>` answer for mayflyd's user with [provider] tart_home as TART_HOME, within \
         30 s, that <state_dir>/images/bases.json reads, and that its disk is mounted\n\
         warn images: sha256:ef on host h1: the VM mfb-1 is there and is no base mayfly can use; \
         mayfly keeps it: see `A quarantined base` in doc/runbook.md; failed, and tried again once it \
         is pinned anew: see `An image's placement is failed` in doc/runbook.md\n\
         warn drain: h1 is draining: no new job runs until `mayfly host resume`\n\
         warn breakers: tripped in mac: `mayfly pool reset-breaker <pool>` once fixed\n\
         warn desync: 1 VM(s) vanished outside mayfly: a desync; send the diagnostics bundle\n\
         warn quarantine: 1 quarantined VM(s) kept until you resolve them: `mayfly quarantine \
         list`\n\
         warn provider: 1 effect(s) whose outcome the provider cannot tell: each keeps its slot, \
         but a VM whose guest does not answer is given up in the end; \
         see `mayfly status`\n\
         warn waiting_vms: mayfly has not begun the next step for 1 VM(s). Either it cannot read them \
         through Tart in /vms/tart: the disk may not be mounted, mayflyd's user may not read it, or \
         `tart` itself fails; try `tart list`. Or, if that answers and the VM is new, its base is in \
         use: a `tart` that an earlier mayflyd started still works on it (`mayfly status` names it at \
         the image), or mayfly's lock file cannot be used (`image_lock_unusable` in the log). Each \
         keeps its slot until then; mayfly goes on by itself\n\
         ok   metrics: served at http://127.0.0.1:9464/metrics (loopback only)\n\
         warn reaper: 1 runner(s) of mayfly's name shape that no registration recorded: \
         mf-h0123456789abcde-lin-1 (id 41); mayfly never removes them: check each and remove it \
         by hand\n\
         FAIL github_trust: the organisation runs workflows from fork pull requests in private \
         repositories, so `check_fork_pr_setting` started no listener this run: no pool is served; \
         turn that setting off, then restart mayflyd\n"
    );
    assert!(json.1.contains(r#""verdict": "fail""#), "{}", json.1);
    assert!(
        json.1.contains("this mayflyd does not report the reaper"),
        "{}",
        json.1
    );
    assert!(
        json.1
            .contains("this mayflyd does not report its trust checks"),
        "{}",
        json.1
    );
    assert!(
        refused.1.contains("FAIL daemon: refused: unauthorised"),
        "{}",
        refused.1
    );
    // an unloadable configuration and no HOME: nowhere to look for the socket
    assert_eq!(homeless.0, USAGE);
    drop(canned.requests());
}

#[test]
fn should_print_what_holds_and_what_to_do_when_the_daemon_says_more_of_it() {
    // given: a safe mode with its meaning, and a floor the records did not take
    let mut held = status();
    held.run.safe_mode_detail = Some("an older copy was put back".to_owned());
    held.run.unnoted = Some("free disk space".to_owned());
    let canned = Canned::new(vec![
        vec![served!(held)],
        vec![served!(held)],
        vec![failed("unknown_command")],
        vec![failed("unknown_command")],
    ]);
    let target = canned.target();
    let (mut checked, mut err) = (Vec::new(), Vec::new());

    // when
    let (_, printed, _) = run(&target, &Request::Status, false);
    let code = doctor_on(
        &mut no_mac_host(&PlatformEnv::default()),
        &target,
        false,
        &PlatformEnv::default(),
        None,
        &mut checked,
        &mut err,
    );

    // then
    assert!(
        printed.contains("an older copy was put back") && printed.contains("free disk space"),
        "{printed}"
    );
    let checked = String::from_utf8_lossy(&checked);
    assert_eq!(code, REFUSED);
    assert!(
        checked.contains(
            "FAIL safe_mode: in safe mode (epoch_below_floor): nothing is created or destroyed; \
             an older copy was put back\n\
             FAIL floor_record: free disk space\n"
        ),
        "{checked}"
    );
    drop(canned.requests());
}

#[test]
fn should_say_it_is_cleaning_up_when_recovery_waits_for_the_images() {
    // given
    let mut waiting = status();
    waiting.run.phase = "recovering".to_owned();
    waiting.run.cleanup = true;
    waiting.run.safe_mode = None;
    let canned = Canned::new(vec![vec![served!(waiting)]]);

    // when
    let (code, out, _) = run(&canned.target(), &Request::Status, false);

    // then
    assert_eq!(code, 0);
    assert!(
        out.starts_with(
            "host h1  mayflyd 9.9.9  run 2 epoch 3 recovering not ready (cleaning up, nothing is admitted)\n"
        ),
        "{out}"
    );
}

#[test]
fn should_say_to_ask_for_the_delete_again_when_it_was_cut_off() {
    // given: an open case, and one whose delete was cut off
    let cut_off = || {
        let mut status = status();
        let mut case = status.attempts.quarantine_cases[0].clone();
        case.attempt = "a4".to_owned();
        case.resolution = Some("delete_with_proof".to_owned());
        status.attempts.quarantine_cases.push(case);
        status
    };
    let canned = Canned::new(vec![
        vec![served!(cut_off())],
        vec![served!(cut_off())],
        vec![failed("unknown_command")],
        vec![failed("unknown_command")],
    ]);
    let target = canned.target();

    // when
    let (_, shown, _) = run(&target, &Request::Status, false);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let env = PlatformEnv::default();
    doctor_on(
        &mut no_mac_host(&env),
        &target,
        false,
        &env,
        None,
        &mut out,
        &mut err,
    );

    // then
    assert!(
        shown.contains(
            "quarantine: attempt a4 (ownership_doubt, ticket): its delete was cut off and its VM \
             is still kept: resolve it with --delete again\n"
        ),
        "{shown}"
    );
    let checks = String::from_utf8_lossy(&out);
    assert!(
        checks.contains(
            "warn quarantine: 2 quarantined VM(s) kept until you resolve them: `mayfly quarantine \
             list`; 1 with a delete that was cut off: ask for it again\n"
        ),
        "{checks}"
    );
    drop(canned.requests());
}

/// A paged case of a macOS VM whose stop never answered.
fn held_case() -> QuarantinedVm {
    QuarantinedVm {
        attempt: "a1".to_owned(),
        pool: "mac".to_owned(),
        host: "h1".to_owned(),
        vm: "mf-1".to_owned(),
        reason: "ownership_doubt".to_owned(),
        current_reason: Some("ownership_doubt".to_owned()),
        open: true,
        inspected: true,
        opened_at: 5,
        level: Some("page".to_owned()),
        resolution: None,
        phase: "quarantined".to_owned(),
        pending: Some("stop_vm".to_owned()),
        pending_unknown: true,
        disk_bytes: 60 << 30,
        memory_bytes: Some(4 << 30),
        macos_guest: true,
        instance_id: Some("02:00:00:00:00:01".to_owned()),
        evidence: vec!["e1".to_owned(), "e2".to_owned()],
        note: None,
    }
}

/// A kept case with nothing more than its disk recorded.
fn kept_case() -> QuarantinedVm {
    QuarantinedVm {
        attempt: "a2".to_owned(),
        current_reason: Some("delete_refused_repeatedly".to_owned()),
        open: false,
        level: None,
        resolution: Some("keep".to_owned()),
        pending: None,
        pending_unknown: false,
        memory_bytes: None,
        macos_guest: false,
        instance_id: None,
        evidence: Vec::new(),
        note: Some("no proof".to_owned()),
        ..held_case()
    }
}

#[test]
fn should_print_the_quarantined_vms_when_the_operator_asks() {
    // given
    let list = || QuarantineList {
        cases: vec![held_case(), kept_case()],
    };
    let canned = Canned::new(vec![
        vec![served!(list())],
        vec![served!(list())],
        vec![served!(QuarantineList { cases: Vec::new() })],
        vec![served!(held_case())],
        vec![served!(held_case())],
        vec![served!(kept_case())],
        vec![served!(value("{}"))],
        vec![served!(value("{}"))],
        vec![served!(value("{}"))],
        vec![failed("no_listing")],
    ]);
    let target = canned.target();
    let inspect = Request::QuarantineInspect {
        attempt: "a1".to_owned(),
    };
    let resolve = |resolution| Request::QuarantineResolve {
        attempt: "a1".to_owned(),
        resolution,
    };

    // when
    let printed: Vec<(u8, String, String)> = [
        (Request::QuarantineList, true),
        (Request::QuarantineList, false),
        (Request::QuarantineList, false),
        (inspect.clone(), true),
        (inspect.clone(), false),
        (inspect, false),
        (resolve(QuarantineResolution::Delete), false),
        (resolve(QuarantineResolution::Release), false),
        (resolve(QuarantineResolution::Keep), false),
        (resolve(QuarantineResolution::Release), false),
    ]
    .iter()
    .map(|(request, json)| run(&target, request, *json))
    .collect();

    // then: the JSON is golden (ver golden table, "CLI JSON")
    let out: Vec<&str> = printed.iter().map(|(_, out, _)| out.as_str()).collect();
    assert_eq!(
        out[0],
        include_str!("../tests/fixtures/json/quarantine-list.json")
    );
    assert_eq!(
        out[3],
        include_str!("../tests/fixtures/json/quarantine-inspect.json")
    );
    let held = "a1 mac h1 mf-1 ownership_doubt page since 5\n";
    let kept = "a2 mac h1 mf-1 ownership_doubt keep since 5: no proof\n";
    assert_eq!(out[1], format!("{held}{kept}"));
    assert_eq!(out[2], "no quarantined VMs\n");
    assert_eq!(
        out[4],
        format!(
            "{held}  phase quarantined, waiting on stop_vm (outcome unknown)\n  \
             held 60 GiB disk, 4096 MiB memory, a macOS guest slot\n  \
             instance 02:00:00:00:00:01\n  evidence e1, e2\n"
        )
    );
    assert_eq!(
        out[5],
        format!(
            "{kept}  reason now delete_refused_repeatedly\n  phase quarantined\n  held 60 GiB disk\n  instance not recorded\n  \
             evidence none\n"
        )
    );
    assert_eq!(
        &out[6..],
        [
            "attempt a1: its VM will be stopped and deleted\n",
            "attempt a1: case closed, its VM is gone\n",
            "attempt a1: case closed, its VM and its slot are kept\n",
            ""
        ]
    );
    assert_eq!(printed[9].0, REFUSED);
    let requests = canned.requests();
    let resolved: Value = value(&requests[6]);
    assert_eq!(
        resolved,
        value(r#"{"api":1,"command":"quarantine_resolve","attempt":"a1","resolution":"delete"}"#)
    );
}

/// The host `doctor` asks about in these tests: it runs no `launchctl` or `pmset`.
fn no_mac_host(env: &PlatformEnv) -> SystemHost {
    let mut host = SystemHost::from_process(None, env, 501);
    host.mac_tools = false;
    host
}

/// `doctor`'s human output without the host checks' lines, which say what this machine is
/// (`mayfly-composition/tests/host_checks.rs` judges them).
fn without_host_checks(out: &str) -> String {
    let host = |line: &&str| {
        line.split_whitespace()
            .nth(1)
            .and_then(|name| name.strip_suffix(':'))
            .is_some_and(|name| HOST_CHECKS.contains(&name))
    };
    out.split_inclusive('\n')
        .filter(|line| !host(line))
        .collect()
}

const HOST_CHECKS: [&str; 10] = [
    "service",
    "guest_launchers",
    "tart_version",
    "tart_home",
    "disk",
    "memory",
    "socket",
    "secrets",
    "sleep",
    "clock",
];
