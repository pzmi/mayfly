//! `doctor`'s checks of the host (OPS-01): each judgement over a fake [`Host`] and real files in
//! a tempdir, the JSON golden, and [`SystemHost`] over scripts and a loopback server: no test
//! runs a real `tart`, `launchctl` or `pmset`.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mayfly_adapter_github::Url;
use mayfly_adapter_host::{Memory, Volume};
use mayfly_composition::config::Config;
use mayfly_composition::guest_launchers::FOLDER;
use mayfly_composition::operator::doctor::{self, Check, Report, SocketFrom, Verdict};
use mayfly_composition::operator::host_checks::{
    Host, LOG_WARNING_BYTES, Subject, SystemHost, checks,
};
use mayfly_composition::paths::PlatformEnv;
use mayfly_composition::service::{NextStart, State, Whereabouts};
use mayfly_domain::SecretRef;

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|e| panic!("{e:?}"))
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    ok(std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(mode),
    ));
}

fn write(path: &Path, text: &str, bits: u32) {
    ok(std::fs::write(path, text));
    set_mode(path, bits);
}

const GIB: u64 = 1 << 30;

/// Long enough for a script or a loopback answer on a loaded machine.
const DEADLINE: Duration = Duration::from_secs(30);

/// A host that answers what it is told.
#[derive(Debug, Clone)]
struct Fake {
    service: Option<Result<State, String>>,
    tart: Result<String, String>,
    free: Result<u64, String>,
    memory: Result<(u64, u64), String>,
    secret: Result<(), String>,
    sleep: Option<Result<String, String>>,
    clock: Result<(u64, u64), String>,
    resolved: u32,
    log: Option<u64>,
    versions: u32,
    mayflyd: Option<PathBuf>,
}

impl Fake {
    fn healthy() -> Self {
        Self {
            service: Some(Ok(State::Installed {
                loaded: true,
                next: NextStart::AsInstalled,
            })),
            tart: Ok("2.41.1".to_owned()),
            free: Ok(200 * GIB),
            memory: Ok((32 * GIB, 20 * GIB)),
            secret: Ok(()),
            sleep: Some(Ok(
                "Battery Power:\n sleep                0\n displaysleep         2\nAC Power:\n sleep                0 (sleep prevented by x)\n".to_owned(),
            )),
            clock: Ok((1_000_000, 1_000_002)),
            resolved: 0,
            log: Some(0),
            versions: 0,
            mayflyd: None,
        }
    }
}

impl Host for Fake {
    fn mayflyd(&mut self) -> Option<PathBuf> {
        self.mayflyd.clone()
    }

    fn service(&mut self) -> Option<Result<State, String>> {
        self.service.clone()
    }

    fn log(&mut self) -> Option<(PathBuf, u64)> {
        self.log
            .map(|bytes| (PathBuf::from("/logs/mayflyd.log"), bytes))
    }

    fn tart_version(&mut self, _home: Option<&Path>) -> Result<String, String> {
        self.versions += 1;
        self.tart.clone()
    }

    fn volume(&mut self, _path: &Path) -> Result<Volume, String> {
        self.free.clone().map(|free_bytes| Volume {
            total_bytes: 500 * GIB,
            free_bytes,
        })
    }

    fn memory(&mut self) -> Result<Memory, String> {
        self.memory
            .clone()
            .map(|(total_bytes, available_bytes)| Memory {
                total_bytes,
                available_bytes,
            })
    }

    fn resolve(&mut self, _reference: &SecretRef) -> Result<(), String> {
        self.resolved += 1;
        self.secret.clone()
    }

    fn sleep_settings(&mut self) -> Option<Result<String, String>> {
        self.sleep.clone()
    }

    fn clock(&mut self, _api_url: &Url) -> Result<(u64, u64), String> {
        self.clock.clone()
    }
}

/// A state directory with its `TART_HOME`, its marker and a socket, and a configuration.
struct World {
    dir: tempfile::TempDir,
    config: Config,
    socket: PathBuf,
    euid: u32,
    _listener: UnixListener,
}

impl World {
    fn new(private_key: &str) -> Self {
        let dir = ok(tempfile::tempdir());
        set_mode(dir.path(), 0o700);
        let state = dir.path().join("state");
        for made in [&state, &state.join("tart")] {
            ok(std::fs::create_dir(made));
            set_mode(made, 0o700);
        }
        write(
            &state.join("tart").join("mayfly-epoch-floor.json"),
            "{\"v\":1,\"epoch\":3}",
            0o600,
        );
        let manifest = dir.path().join("lin.toml");
        write(
            &manifest,
            &format!(
                "schema = 1\nprovider = \"tart\"\nos = \"linux\"\narch = \"arm64\"\nsource = \"127.0.0.1/mayfly/runner@sha256:{}\"\nrevision = 1\n\n[runner]\nversion = \"2.330.0\"\nsha256 = \"{}\"\n\n[capabilities]\nguest_agent = true\n",
                "a".repeat(64),
                "c".repeat(64)
            ),
            0o644,
        );
        ok(std::fs::create_dir(dir.path().join("bin")));
        write(&dir.path().join("bin/mayflyd"), "", 0o755);
        ok(mayfly_testkit_shared::world::shipped_launchers(
            &dir.path().join(FOLDER),
        ));
        let text = format!(
            r#"schema_version = 1
state_dir = "{state}"

[github]
organisation = "example-org"
app_client_id = "Iv1.0123456789abcdef"
installation_id = 1
private_key = "{private_key}"

[images]
repository = "127.0.0.1/mayfly/runner"

[[pools]]
allowed_repositories = ["example-org/app"]
name = "lin"
tier = "trusted"
image_manifest = "{manifest}"
guest_os = "linux"
cpu = 2
memory_mib = 4096
max_running = 2
"#,
            state = state.display(),
            manifest = manifest.display()
        );
        let path = dir.path().join("config.toml");
        write(&path, &text, 0o644);
        let config = ok(Config::load(&path));
        let socket = state.join("mayfly.sock");
        let listener = ok(UnixListener::bind(&socket));
        set_mode(&socket, 0o600);
        // a user that is not root, who owns the socket
        let mut euid = mayfly_composition::trusted_file::effective_uid();
        if euid == 0 {
            euid = 501;
            ok(std::os::unix::fs::chown(&socket, Some(euid), None));
        }
        Self {
            dir,
            config,
            socket,
            euid,
            _listener: listener,
        }
    }

    /// The installed daemon, with its launchers.
    fn mayflyd(&self) -> PathBuf {
        self.dir.path().join("bin/mayflyd")
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("state").join("tart")
    }

    fn checks(&self, host: &mut dyn Host) -> Vec<Check> {
        let env = PlatformEnv::default();
        checks(
            Subject {
                config: Some(&self.config),
                socket: &self.socket,
                euid: self.euid,
                env: &env,
            },
            host,
        )
    }

    fn check(&self, host: &mut dyn Host, name: &str) -> (Verdict, String) {
        self.checks(host)
            .into_iter()
            .find(|c| c.name == name)
            .map(|c| (c.verdict, c.detail))
            .unwrap_or_else(|| panic!("no {name} check"))
    }

    fn normalised(&self, checks: Vec<Check>) -> String {
        let json = ok(serde_json::to_string_pretty(&Report { checks }));
        // the launchers' folder is named by its real path (`guest_launchers::beside`)
        let real = ok(self.dir.path().canonicalize());
        json.replace(&real.display().to_string(), "DIR")
            .replace(&self.dir.path().display().to_string(), "DIR")
            .replace(&format!("uid {}", self.euid), "uid UID")
            + "\n"
    }
}

const FILE_KEY: &str = "file:/keys/app.pem";

#[test]
fn should_match_the_golden_json_when_the_host_is_healthy() {
    // given
    let world = World::new(FILE_KEY);

    // when
    let report = world.checks(&mut Fake {
        mayflyd: Some(world.mayflyd()),
        ..Fake::healthy()
    });

    // then
    assert_eq!(
        world.normalised(report),
        include_str!("fixtures/doctor/host-healthy.json")
    );
}

#[test]
fn should_say_not_checked_when_nothing_can_be_asked() {
    // given: every question unanswered, and no configuration
    let world = World::new(FILE_KEY);
    let no = || "no answer".to_owned();
    let mut host = Fake {
        service: None,
        tart: Err(no()),
        sleep: None,
        ..Fake::healthy()
    };
    let env = PlatformEnv::default();
    let socket = world.dir.path().join("gone.sock");

    // when
    let report = checks(
        Subject {
            config: None,
            socket: &socket,
            euid: world.euid,
            env: &env,
        },
        &mut host,
    );

    // then
    for check in &report {
        assert_eq!(check.verdict, Verdict::Warn, "{check:?}");
        assert!(check.detail.starts_with("not checked: "), "{check:?}");
    }
    assert_eq!(report.len(), 10);
    assert_eq!(host.resolved, 0);
}

#[test]
fn should_fail_or_warn_when_the_host_answers_badly() {
    // given: each bad answer and the check that must say so
    let world = World::new(FILE_KEY);
    let healthy = Fake::healthy;
    let cases: [(Fake, &str, Verdict, &str); 16] = [
        (
            Fake {
                service: Some(Ok(State::Installed {
                    loaded: false,
                    next: NextStart::AsInstalled,
                })),
                ..healthy()
            },
            "service",
            Verdict::Warn,
            "not loaded",
        ),
        (
            Fake {
                service: Some(Ok(State::ProgramGone {
                    program: "/b/mayflyd".into(),
                    config: "/c.toml".into(),
                })),
                ..healthy()
            },
            "service",
            Verdict::Fail,
            "/b/mayflyd",
        ),
        (
            Fake {
                service: Some(Ok(State::NotOurs("/p".into()))),
                ..healthy()
            },
            "service",
            Verdict::Warn,
            "not as",
        ),
        (
            Fake {
                service: Some(Err("launchd said no".to_owned())),
                ..healthy()
            },
            "service",
            Verdict::Warn,
            "not checked: launchd said no",
        ),
        (
            Fake {
                tart: Ok("2.99.0".to_owned()),
                ..healthy()
            },
            "tart_version",
            Verdict::Fail,
            "2.99.0 is not supported",
        ),
        (
            Fake {
                free: Ok(GIB),
                ..healthy()
            },
            "disk",
            Verdict::Fail,
            "no VM fits",
        ),
        (
            Fake {
                memory: Ok((32 * GIB, GIB)),
                ..healthy()
            },
            "memory",
            Verdict::Warn,
            "less is available",
        ),
        (
            Fake {
                memory: Ok((8 * GIB, 6 * GIB)),
                ..healthy()
            },
            "memory",
            Verdict::Fail,
            "no pool's VM fits",
        ),
        (
            Fake {
                secret: Err("no such file".to_owned()),
                ..healthy()
            },
            "secrets",
            Verdict::Fail,
            "file:/keys/app.pem) for uid",
        ),
        (
            Fake {
                sleep: Some(Ok("AC Power:\n sleep  10\n".to_owned())),
                ..healthy()
            },
            "sleep",
            Verdict::Fail,
            "AC Power after 10 min",
        ),
        (
            Fake {
                sleep: Some(Ok("AC Power:\n displaysleep 10\n".to_owned())),
                ..healthy()
            },
            "sleep",
            Verdict::Warn,
            "not checked",
        ),
        (
            Fake {
                clock: Ok((1_000_000, 1_000_045)),
                ..healthy()
            },
            "clock",
            Verdict::Warn,
            "45s ahead of",
        ),
        (
            Fake {
                clock: Ok((1_000_000, 1_000_061)),
                ..healthy()
            },
            "clock",
            Verdict::Fail,
            "61s ahead of",
        ),
        (
            Fake {
                clock: Ok((1_000_000, 999_900)),
                ..healthy()
            },
            "clock",
            Verdict::Warn,
            "100s behind",
        ),
        (
            Fake {
                clock: Ok((1_000_000, 999_459)),
                ..healthy()
            },
            "clock",
            Verdict::Fail,
            "541s behind",
        ),
        (
            Fake {
                clock: Err("api_url did not answer".to_owned()),
                ..healthy()
            },
            "clock",
            Verdict::Warn,
            "not checked: api_url did not answer",
        ),
    ];

    for (mut host, name, verdict, says) in cases {
        // when
        let (found, detail) = world.check(&mut host, name);

        // then
        assert_eq!(found, verdict, "{name}: {detail}");
        assert!(detail.contains(says), "{name}: {detail}");
    }
}

#[test]
fn should_only_warn_when_an_environment_secret_is_not_in_doctors_environment() {
    // given
    let world = World::new("env:APP_KEY");
    let mut host = Fake {
        secret: Err("unset".to_owned()),
        ..Fake::healthy()
    };

    // when
    let (verdict, _) = world.check(&mut host, "secrets");

    // then
    assert_eq!(verdict, Verdict::Warn);
}

#[test]
fn should_read_no_secret_when_doctor_runs_as_root() {
    // given
    let mut world = World::new(FILE_KEY);
    world.euid = 0;
    let mut host = Fake::healthy();

    // when
    let (verdict, detail) = world.check(&mut host, "secrets");

    // then
    assert_eq!(verdict, Verdict::Warn, "{detail}");
    assert_eq!(host.resolved, 0);
}

#[test]
fn should_judge_tart_home_when_it_is_missing_open_or_unmarked() {
    // given
    let world = World::new(FILE_KEY);
    let home = world.home();
    let marker = home.join("mayfly-epoch-floor.json");
    let judge = || world.check(&mut Fake::healthy(), "tart_home");

    // when: a marker that does not read, then none, an open directory, no directory
    write(&marker, "not json", 0o600);
    let corrupt = judge();
    ok(std::fs::remove_file(&marker));
    let unmarked = judge();
    set_mode(&home, 0o770);
    let open = judge();
    ok(std::fs::remove_dir(&home));
    let missing = judge();

    // then
    assert_eq!(corrupt.0, Verdict::Fail, "{}", corrupt.1);
    assert_eq!(unmarked.0, Verdict::Warn, "{}", unmarked.1);
    assert!(unmarked.1.contains("without the deployment marker"));
    assert!(
        unmarked.1.contains("bases that are not listed are kept"),
        "{}",
        unmarked.1
    );
    assert_eq!(open.0, Verdict::Fail, "{}", open.1);
    assert!(open.1.contains("not private"), "{}", open.1);
    assert_eq!(missing.0, Verdict::Warn, "{}", missing.1);
}

#[test]
fn should_say_tart_homes_vms_is_a_link_when_it_is_one() {
    // given: `vms` linked to a folder elsewhere
    let world = World::new(FILE_KEY);
    let vms = world.home().join("vms");
    let elsewhere = world.dir.path().join("elsewhere");
    ok(std::fs::create_dir(&elsewhere));
    ok(std::os::unix::fs::symlink(&elsewhere, &vms));

    // when
    let (verdict, detail) = world.check(&mut Fake::healthy(), "tart_home");

    // then
    assert_eq!(verdict, Verdict::Fail, "{detail}");
    assert!(detail.contains("vms is a link"), "{detail}");
    assert!(detail.contains("set `tart_home` to a folder"), "{detail}");
}

#[test]
fn should_fail_the_socket_when_it_or_its_directory_is_open_to_others() {
    // given
    let world = World::new(FILE_KEY);
    let state = world.dir.path().join("state");
    let judge = || world.check(&mut Fake::healthy(), "socket");

    // when
    let good = judge();
    set_mode(&world.socket, 0o660);
    let open = judge();
    set_mode(&world.socket, 0o600);
    set_mode(&state, 0o750);
    let directory = judge();
    set_mode(&state, 0o700);
    ok(std::fs::remove_file(&world.socket));
    write(&world.socket, "", 0o600);
    let file = judge();

    // then
    assert_eq!(good.0, Verdict::Ok, "{}", good.1);
    for (verdict, detail) in [open, directory, file] {
        assert_eq!(verdict, Verdict::Fail, "{detail}");
    }
}

/// [`SystemHost`] whose `tart` is a script printing `prints` and exiting with `code`.
fn system(dir: &Path, prints: &str, code: u8) -> SystemHost {
    let tart = dir.join("tart");
    write(
        &tart,
        &format!(
            "#!/bin/sh\n[ \"$1\" = --version ] || exit 9\necho '{prints}'\necho \"${{TART_HOME:-none}}\" > '{seen}'\nexit {code}\n",
            seen = dir.join("home-seen").display()
        ),
        0o755,
    );
    SystemHost {
        env: PlatformEnv::default(),
        tart: Some(tart),
        environment: Vec::new(),
        home: None,
        euid: 501,
        deadline: DEADLINE,
        mac_tools: false,
    }
}

#[test]
fn should_ask_tart_its_version_when_the_system_is_asked() {
    // given
    let dir = ok(tempfile::tempdir());

    // when
    let seen = || ok(std::fs::read_to_string(dir.path().join("home-seen")));
    let version = system(dir.path(), "2.41.1", 0).tart_version(Some(dir.path()));
    let with_home = seen();
    let failed = system(dir.path(), "2.41.1", 3).tart_version(Some(&dir.path().join("absent")));
    let without_home = seen();
    let mut none = SystemHost {
        env: PlatformEnv::default(),
        tart: None,
        ..system(dir.path(), "", 0)
    };

    // then
    assert_eq!(version, Ok("2.41.1".to_owned()));
    assert!(failed.is_err_and(|why| why.contains("failed")));
    assert!(none.tart_version(None).is_err());
    assert_eq!(with_home, format!("{}\n", dir.path().display()));
    assert_eq!(without_home, "none\n");
}

#[test]
fn should_read_a_file_secret_and_refuse_a_missing_one_when_the_system_is_asked() {
    // given
    let dir = ok(tempfile::tempdir());
    set_mode(dir.path(), 0o700);
    let key = dir.path().join("app.pem");
    write(&key, "not-a-key", 0o600);
    let mut host = system(dir.path(), "", 0);
    let file = |path: &Path| SecretRef::File {
        path: path.to_path_buf(),
    };

    // when
    let found = host.resolve(&file(&key));
    let missing = host.resolve(&file(&dir.path().join("none")));

    // then
    assert_eq!(found, Ok(()));
    assert!(missing.is_err_and(|why| !why.contains("not-a-key")));
}

#[test]
fn should_read_the_date_of_the_api_without_a_credential_when_the_system_is_asked() {
    // given: a server that answers one request with a date
    let listener = ok(std::net::TcpListener::bind("127.0.0.1:0"));
    let port = ok(listener.local_addr()).port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = ok(listener.accept());
        let mut request = Vec::new();
        let mut buffer = [0; 512];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = ok(stream.read(&mut buffer));
            assert!(n > 0, "the request ended early");
            request.extend_from_slice(&buffer[..n]);
        }
        ok(stream.write_all(
            b"HTTP/1.1 403 Forbidden\r\nDate: Sun, 06 Nov 1994 08:49:37 GMT\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ));
        String::from_utf8_lossy(&request).to_lowercase()
    });
    let dir = ok(tempfile::tempdir());
    let url = ok(Url::parse(&format!("http://127.0.0.1:{port}")));

    // when
    let (there, here) = ok(system(dir.path(), "", 0).clock(&url));
    let request = ok(server.join());

    // then
    assert_eq!(there, 784_111_777);
    assert!(here > there);
    assert!(!request.contains("authorization"), "{request}");
}

#[test]
fn should_only_warn_when_root_looks_at_another_users_tart_home() {
    // given: a TART_HOME that is not root's
    let mut world = World::new(FILE_KEY);
    if mayfly_composition::trusted_file::effective_uid() == 0 {
        ok(std::os::unix::fs::chown(world.home(), Some(501), None));
    }
    world.euid = 0;

    // when
    let (verdict, detail) = world.check(&mut Fake::healthy(), "tart_home");

    // then
    assert_eq!(verdict, Verdict::Warn, "{detail}");
    assert!(detail.contains("run doctor as mayflyd's user"), "{detail}");
}

#[test]
fn should_change_the_verdict_when_a_threshold_is_passed_by_one_unit() {
    // given: the reserves of this configuration, and a host one unit either side of each limit
    let world = World::new(FILE_KEY);
    let disk = world.config.host.reserve_disk_bytes();
    let reserve = 8 * GIB;
    let smallest = 4096 << 20;
    let at = |check: &str, edit: &dyn Fn(&mut Fake)| {
        let mut host = Fake::healthy();
        edit(&mut host);
        world.check(&mut host, check).0
    };
    let clock = |here: u64| at("clock", &|h| h.clock = Ok((1_000_000, here)));
    let behind = |by: u64| clock(1_000_000 - by);
    let ahead = |by: u64| clock(1_000_000 + by);
    let free = |bytes: u64| at("disk", &|h| h.free = Ok(bytes));
    let memory = |total: u64, available: u64| at("memory", &|h| h.memory = Ok((total, available)));
    let log = |bytes: u64| at("service", &|h| h.log = Some(bytes));
    use Verdict::{Fail, Ok as Fine, Warn};

    // when
    let found = [
        (free(disk), Fine),
        (free(disk - 1), Fail),
        (memory(32 * GIB, reserve), Fine),
        (memory(32 * GIB, reserve - 1), Warn),
        (memory(reserve + smallest, reserve), Fine),
        (memory(reserve + smallest - 1, reserve), Fail),
        (ahead(30), Fine),
        (ahead(31), Warn),
        (ahead(60), Warn),
        (ahead(61), Fail),
        (behind(30), Fine),
        (behind(31), Warn),
        (behind(540), Warn),
        (behind(541), Fail),
        (log(LOG_WARNING_BYTES), Fine),
        (log(LOG_WARNING_BYTES + 1), Warn),
    ];

    // then
    for (index, (got, expected)) in found.into_iter().enumerate() {
        assert_eq!(got, expected, "case {index}");
    }
}

#[test]
fn should_say_what_is_wrong_with_the_service_when_it_is_not_as_installed() {
    // given
    let world = World::new(FILE_KEY);
    let judge = |state: State| {
        let mut host = Fake {
            service: Some(Ok(state)),
            ..Fake::healthy()
        };
        world.check(&mut host, "service")
    };
    let config = PathBuf::from("/etc/may fly.toml");

    // when
    let gone = judge(State::PlistGone {
        plist: "/h/x.plist".into(),
        config: config.clone(),
    });
    let program = judge(State::ProgramGone {
        program: "/h/mayflyd".into(),
        config,
    });
    let other = judge(State::NotOurs("/h/x.plist".into()));

    // then
    let command = "mayfly --config '/etc/may fly.toml' service install --replace";
    assert_eq!(gone.0, Verdict::Warn);
    assert!(gone.1.contains(command), "{}", gone.1);
    assert_eq!(program.0, Verdict::Fail);
    assert!(program.1.contains(command), "{}", program.1);
    assert_eq!(other.0, Verdict::Warn);
}

#[test]
fn should_run_no_tart_when_doctor_runs_as_root() {
    // given
    let mut world = World::new(FILE_KEY);
    world.euid = 0;
    let mut host = Fake::healthy();

    // when
    let (verdict, detail) = world.check(&mut host, "tart_version");

    // then
    assert_eq!(verdict, Verdict::Warn, "{detail}");
    assert_eq!(host.versions, 0);
}

#[test]
fn should_say_it_ran_the_command_when_the_secret_is_an_exec_reference() {
    // given
    let exec = World::new("exec:/usr/bin/true");
    let file = World::new(FILE_KEY);

    // when
    let ran = exec.check(&mut Fake::healthy(), "secrets").1;
    let read = file.check(&mut Fake::healthy(), "secrets").1;

    // then
    assert!(ran.contains("doctor ran the command"), "{ran}");
    assert!(!read.contains("ran the command"), "{read}");
}

/// After an upgrade the old daemon runs on, so `doctor` alone can say that the new one lacks a file.
#[test]
fn should_fail_when_the_installed_service_lacks_a_launcher() {
    // given: an installation, and a pool whose manifest pins a runner for Linux guests
    let mut world = World::new(FILE_KEY);
    let mayflyd = world.mayflyd();
    // named by its real path (`guest_launchers::beside`)
    let prefix = ok(world.dir.path().canonicalize());
    let launcher = prefix.join(FOLDER).join("linux-arm64/launcher");
    let mut host = Fake {
        mayflyd: Some(mayflyd.clone()),
        ..Fake::healthy()
    };

    let manifest = world.dir.path().join("lin.toml");
    let text = ok(std::fs::read_to_string(&manifest));

    // when
    let whole = world.check(&mut host, "guest_launchers");
    let pin = format!("{text}\n[launcher]\nsha256 = \"{}\"\n", "d".repeat(64));
    ok(std::fs::write(&manifest, pin));
    let pinned = world.check(&mut host, "guest_launchers");
    ok(std::fs::write(&manifest, text));
    set_mode(&launcher, 0o666);
    let writable = world.check(&mut host, "guest_launchers");
    ok(std::fs::remove_file(&launcher));
    let gone = world.check(&mut host, "guest_launchers");
    host.service = Some(Ok(State::NotInstalled));
    let by_hand = world.check(&mut host, "guest_launchers");
    let elsewhere = world.check(&mut Fake::healthy(), "guest_launchers");
    world.config.pools[0].image_manifest = "/nowhere/lin.toml".into();
    let unread = world.check(&mut host, "guest_launchers");

    // then: one started by hand may be given another folder, so it is told the same as a warning
    assert_eq!(by_hand, (Verdict::Warn, gone.1.clone()));
    assert_eq!(unread.0, Verdict::Warn, "{}", unread.1);
    assert_eq!(whole.0, Verdict::Ok, "{}", whole.1);
    assert_eq!(pinned.0, Verdict::Fail, "{}", pinned.1);
    assert!(pinned.1.contains("Remove `[launcher]`"), "{}", pinned.1);
    for ((verdict, detail), said) in [(writable, "chmod go-w"), (gone, "Install mayfly again")] {
        assert_eq!(verdict, Verdict::Fail, "{detail}");
        let named = [mayflyd.as_path(), launcher.as_path()]
            .iter()
            .all(|path| detail.contains(&path.display().to_string()));
        assert!(named && detail.contains(said), "{detail}");
        assert!(!detail.contains("Nothing was started"), "{detail}");
    }
    assert_eq!(elsewhere.0, Verdict::Warn, "{}", elsewhere.1);
}

#[test]
fn should_name_the_log_and_the_restart_when_an_installed_service_does_not_answer() {
    // given: no daemon on the socket
    let world = World::new(FILE_KEY);
    let env = PlatformEnv::default();
    let socket = world.dir.path().join("none.sock");
    let run = |host: &mut Fake| {
        doctor::run(None, &socket, SocketFrom::Named, None, &env, host)
            .checks
            .into_iter()
            .map(|c| format!("{:?} {} {}", c.verdict, c.name, c.detail))
            .collect::<Vec<_>>()
    };

    // when
    let loaded = run(&mut Fake::healthy());
    let unloaded = run(&mut Fake {
        service: Some(Ok(State::Installed {
            loaded: false,
            next: NextStart::AsInstalled,
        })),
        ..Fake::healthy()
    });
    let unknown = run(&mut Fake {
        service: Some(Err("print failed".to_owned())),
        ..Fake::healthy()
    });
    let absent = run(&mut Fake {
        service: Some(Ok(State::NotInstalled)),
        ..Fake::healthy()
    });

    // then: the whole output's names in order, and the daemon's line
    let names: Vec<&str> = loaded
        .iter()
        .filter_map(|line| line.split(' ').nth(1))
        .collect();
    assert_eq!(
        names,
        [
            "config",
            "image_manifests",
            "folders",
            "tart",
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
            "daemon"
        ]
    );
    let last = |lines: &[String]| lines.last().cloned().unwrap_or_default();
    // as root (the sandbox) no command is given; the commands themselves are pinned by
    // `doctor::tests::should_print_no_command_when_it_would_be_a_guess_or_roots`
    if mayfly_composition::trusted_file::effective_uid() == 0 {
        assert!(!last(&loaded).contains("launchctl"), "{loaded:?}");
    } else {
        assert!(last(&loaded).contains("/logs/mayflyd.log"), "{loaded:?}");
        assert!(
            last(&loaded).contains("launchctl kickstart gui/"),
            "{loaded:?}"
        );
        assert!(
            last(&unloaded).contains("launchctl bootstrap gui/"),
            "{unloaded:?}"
        );
    }
    assert!(!last(&absent).contains("launchctl"), "{absent:?}");
    assert!(!last(&unknown).contains("launchctl"), "{unknown:?}");
    assert!(
        last(&unknown).contains("run doctor as mayflyd's user"),
        "{unknown:?}"
    );
}

#[test]
fn should_read_the_disk_and_the_memory_of_this_host_when_the_system_is_asked() {
    // given
    let dir = ok(tempfile::tempdir());
    let mut host = system(dir.path(), "", 0);

    // when
    let volume = ok(host.volume(dir.path()));
    let absent = host.volume(&dir.path().join("none"));
    let memory = ok(host.memory());

    // then
    assert!(volume.total_bytes > 0 && volume.free_bytes <= volume.total_bytes);
    assert!(absent.is_err());
    assert!(memory.available_bytes > 0 && memory.available_bytes <= memory.total_bytes);
    // the host's own figure, which no constant would be on every machine
    let own = ok(mayfly_adapter_host::HostSource::memory(
        &mayfly_adapter_host::Os::new(),
    ));
    assert_eq!(memory.total_bytes, own.total_bytes);
}

#[test]
fn should_give_up_when_a_program_or_a_server_does_not_answer() {
    // given: a `tart` that hangs, a server that accepts and says nothing and a secret
    // command that never ends
    let dir = ok(tempfile::tempdir());
    let listener = ok(std::net::TcpListener::bind("127.0.0.1:0"));
    let url = ok(Url::parse(&format!(
        "http://127.0.0.1:{}",
        ok(listener.local_addr()).port()
    )));
    let mut host = system(dir.path(), "", 0);
    host.deadline = Duration::from_millis(300);
    write(
        &dir.path().join("tart"),
        "#!/bin/sh\nexec sleep 30\n",
        0o755,
    );
    let command = dir.path().join("secret");
    write(&command, "#!/bin/sh\nexec sleep 30\n", 0o755);
    let reference = SecretRef::Exec { path: command };

    // when
    let (done, returned) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        done.send((
            host.tart_version(None),
            host.clock(&url),
            host.resolve(&reference),
        ))
    });
    // a real wait, which a deadline that is not the host's own outlasts
    let (version, clock, secret) = ok(returned.recv_timeout(Duration::from_secs(20)));

    // then
    assert!(version.is_err_and(|why| why.contains("did not end in time")));
    assert!(clock.is_err_and(|why| why.contains("did not answer in time")));
    // the command's own bound, which is the host's deadline, ends it before the outer one
    assert!(secret.is_err_and(|why| !why.contains("did not resolve in time")));
}

#[test]
fn should_fail_the_service_check_when_the_next_restart_would_start_nothing() {
    // given: a configuration that has left the installed places, one that left an install
    // cut short, and one that is refused
    let at = |name: &str| Whereabouts {
        state_dir: format!("/{name}").into(),
        tart_home: format!("/{name}/tart").into(),
        socket: format!("/{name}/mayfly.sock").into(),
    };
    let world = World::new(FILE_KEY);
    let judge = |next| {
        let mut host = Fake {
            service: Some(Ok(State::Installed { loaded: true, next })),
            ..Fake::healthy()
        };
        world.check(&mut host, "service")
    };
    let moved = |recorded| NextStart::Moved {
        config: "/c.toml".into(),
        recorded,
        configured: Box::new(at("new")),
    };

    // when
    let one = judge(moved(vec![at("old")]));
    let two = judge(moved(vec![at("old"), at("new")]));
    let untold = judge(NextStart::Untold {
        config: "/c.toml".into(),
        why: "broken".to_owned(),
    });

    // then
    assert_eq!(one.0, Verdict::Fail);
    for said in [
        "installed for state_dir /old, tart_home /old/tart, socket /old/mayfly.sock",
        "/c.toml now gives state_dir /new, tart_home /new/tart, socket /new/mayfly.sock",
        "the next restart of the service (a login, a crash, a `kickstart`) starts nothing",
        "Put the old values back in /c.toml",
        "`mayfly --socket '/old/mayfly.sock' host drain`",
        "`mayfly --config '/c.toml' service install --replace`",
    ] {
        assert!(one.1.contains(said), "{}", one.1);
    }
    assert_eq!(two.0, Verdict::Fail);
    assert!(two.1.contains("an install was cut short"), "{}", two.1);
    assert_eq!(untold.0, Verdict::Warn);
    assert!(untold.1.contains("/c.toml does not load"), "{}", untold.1);
}
