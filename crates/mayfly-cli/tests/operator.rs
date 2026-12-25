//! `mayfly`'s operator commands end to end (RT-03): the built `mayflyd` over
//! `mayfly-fake-tart` in a tempdir world, and the built `mayfly` driven black-box through
//! `assert_cmd`. The world's repository is a loopback address nothing serves, so the pool's
//! placement fails at once, offline, and admits nothing: the state the goldens show is final.
//!
//! `--json` outputs are golden-tested (ver golden table, "CLI JSON"): each equals
//! `tests/fixtures/json/<command>.json` after [`normalised`], the one place that lists what
//! varies between runs (the host id, the build version).
//!
//! `mayfly-fake-tart` is found next to this test executable's directory, where a workspace
//! build puts it (`cargo build -p mayfly-fake-tart`).

use mayfly_cli::Target;
use mayfly_composition::operator::doctor::{Check, Report, Verdict as HostVerdict};
use mayfly_composition::operator::host_checks::SystemHost;
use mayfly_composition::paths::PlatformEnv;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use assert_cmd::Command;

/// The longest the test waits for the ready line or a fact in the status.
const BOUND: Duration = Duration::from_secs(60);

const POOL: &str = "lin";

fn sibling(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("the test executable");
    let path = exe
        .parent()
        .and_then(Path::parent)
        .expect("target/<profile>/deps/<test>")
        .join(name);
    assert!(
        path.is_file(),
        "{} is not built: `cargo build -p mayfly-fake-tart`",
        path.display()
    );
    path
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("the mode");
}

fn private_dir(path: &Path) {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .expect("a private directory");
}

/// A tempdir with a state directory, the fake `tart` on a `bin` path, a pool manifest and a
/// complete configuration naming them.
struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let world = Self {
            dir: mayfly_testkit_shared::world::private_tempdir().expect("tempdir"),
        };
        private_dir(&world.path("state"));
        private_dir(&world.path("state").join("tart"));
        private_dir(&world.path("bin"));
        mayfly_testkit_shared::world::shipped_launchers(&world.path("launchers"))
            .expect("launchers");
        std::os::unix::fs::symlink(sibling("tart"), world.path("bin").join("tart"))
            .expect("the fake tart on PATH");
        let repository = "127.0.0.1/mayfly/runner";
        std::fs::write(
            world.path("lin.toml"),
            format!(
                "schema = 1\nprovider = \"tart\"\nos = \"linux\"\narch = \"arm64\"\nsource = \"{repository}@sha256:{}\"\nrevision = 1\n\n[runner]\nversion = \"2.330.0\"\nsha256 = \"{}\"\n\n[launcher]\nsha256 = \"{}\"\n\n[capabilities]\nguest_agent = true\n",
                "a".repeat(64),
                "c".repeat(64),
                "d".repeat(64)
            ),
        )
        .expect("the manifest");
        world.manifest_mode(0o644);
        std::fs::write(
            world.config(),
            format!(
                r#"schema_version = 1
state_dir = "{state}"

[github]
organisation = "example-org"
app_client_id = "Iv1.0123456789abcdef"
installation_id = 1
private_key = "env:MAYFLY_APP_KEY"
# loopback, where nothing serves: no test reaches GitHub (and the key never parses)
api_url = "http://127.0.0.1:9"

[host]
vm_slots = 2
macos_guests = 0
image_disk_gib = 50
clone_disk_gib = 60
reserve_memory_mib = 512
reserve_cpus = 1

[provider]
tart_home = "{state}/tart"

[images]
repository = "{repository}"

[[pools]]
allowed_repositories = ["example-org/app"]
name = "{POOL}"
tier = "trusted"
image_manifest = "{manifest}"
guest_os = "linux"
cpu = 2
memory_mib = 4096
min_prepared = 1
max_running = 2
"#,
                state = world.path("state").display(),
                manifest = world.path("lin.toml").display(),
            ),
        )
        .expect("the config");
        set_mode(&world.config(), 0o644);
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn config(&self) -> PathBuf {
        self.path("config.toml")
    }

    /// The pool manifest's permission bits, whatever the umask made them.
    fn manifest_mode(&self, mode: u32) {
        set_mode(&self.path("lin.toml"), mode);
    }

    /// `mayfly doctor`'s stdout, failing if it has not ended within the bound: a `doctor`
    /// that opened a FIFO would never end.
    fn doctor_within_the_bound(&self) -> String {
        let (done, ended) = std::sync::mpsc::channel();
        let (config, path) = (self.config(), self.path("bin"));
        std::thread::spawn(move || done.send(doctor_in_process(Some(config), None, false, &path)));
        // a real wait: what is timed is a blocking read of the file system
        let output = ended.recv_timeout(BOUND).expect("doctor to end");
        text(&output.stdout)
    }

    /// `mayfly --config <config> <args>`, with a cleared environment but `PATH` (for doctor).
    fn mayfly(&self, args: &[&str]) -> std::process::Output {
        let doctor = match args {
            ["doctor"] => Some((None, false)),
            ["doctor", "--json"] => Some((None, true)),
            ["--socket", socket, "doctor"] => Some((Some(PathBuf::from(socket)), false)),
            _ => None,
        };
        if let Some((socket, json)) = doctor {
            return doctor_in_process(Some(self.config()), socket, json, &self.path("bin"));
        }
        Command::cargo_bin("mayfly")
            .expect("the mayfly binary")
            .env_clear()
            .env("PATH", self.path("bin"))
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
            .arg("--config")
            .arg(self.config())
            .args(args)
            .output()
            .expect("run mayfly")
    }

    /// Starts `mayflyd` and waits for its ready line.
    fn start(&self) -> Daemon {
        let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("mayflyd"))
            .env_clear()
            .env("PATH", self.path("bin"))
            .env("MAYFLY_APP_KEY", "a-test-secret-never-resolved")
            .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
            .arg("--config")
            .arg(self.config())
            .arg("--guest-launchers")
            .arg(self.path("launchers"))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start mayflyd");
        let stdout = child.stdout.take().expect("stdout");
        let (lines, received) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if lines.send(line).is_err() {
                    break;
                }
            }
        });
        let line = received
            .recv_timeout(BOUND)
            .unwrap_or_else(|e| panic!("no ready line within {BOUND:?}: {e}"));
        assert!(line.starts_with("mayflyd ready "), "{line}");
        let daemon = Daemon { child };
        // the placement of the pool's pin fails offline; wait for that final state, the
        // documented `pools[].hosts[].placement`, so what the goldens show no longer moves
        mayfly_testkit_shared::poll::wait_until(BOUND, "the placement failed offline", || {
            let output = self.mayfly(&["status", "--json"]);
            String::from_utf8_lossy(&output.stdout).contains(r#""placement": "failed""#)
        });
        daemon
    }

    /// The host id the daemon generated.
    fn host(&self) -> String {
        std::fs::read_to_string(self.path("state").join("host-id"))
            .expect("the host id")
            .trim_end()
            .to_owned()
    }

    /// `text` with what varies between runs replaced by placeholders: the one list of the
    /// normalised fields (the host id, the build version).
    fn normalised(&self, text: &str) -> String {
        text.replace(&self.host(), "<host>")
            .replace(env!("CARGO_PKG_VERSION"), "<version>")
    }
}

/// A started `mayflyd`; killed when dropped (the world is thrown away with it).
struct Daemon {
    child: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The checks of the host, between `tart` and `daemon`.
/// `mayfly doctor` in this process, with `bin` as its `PATH` and no home.
fn doctor_in_process(
    config: Option<PathBuf>,
    socket: Option<PathBuf>,
    json: bool,
    bin: &Path,
) -> std::process::Output {
    let env = PlatformEnv::default();
    let tart = Some(bin.join("tart")).filter(|t| t.is_file());
    let euid = mayfly_composition::trusted_file::effective_uid();
    let mut host = SystemHost::from_process(tart, &env, euid);
    host.mac_tools = false;
    let target = Target { socket, config };
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = mayfly_cli::doctor_on(
        &mut host,
        &target,
        json,
        &env,
        Some(bin.as_os_str()),
        &mut out,
        &mut err,
    );
    std::process::Output {
        status: std::os::unix::process::ExitStatusExt::from_raw(i32::from(code) << 8),
        stdout: out,
        stderr: err,
    }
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

fn golden(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/json")
        .join(format!("{name}.json"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn should_answer_status_when_the_cli_is_given_the_daemons_config() {
    // given
    let world = World::new();
    let _daemon = world.start();

    // when
    let json = world.mayfly(&["status", "--json"]);
    let human = world.mayfly(&["status"]);

    // then
    assert_eq!(json.status.code(), Some(0), "{}", text(&json.stderr));
    assert_eq!(world.normalised(&text(&json.stdout)), golden("status"));
    assert_eq!(human.status.code(), Some(0), "{}", text(&human.stderr));
    let human = world.normalised(&text(&human.stdout));
    assert!(
        human.starts_with("host <host>  mayflyd <version>  run 1 epoch 1 operating ready\n"),
        "{human}"
    );
    assert!(
        human.contains("  on host <host>: terms open, placement failed, leases 0\n"),
        "{human}"
    );
}

#[test]
fn should_list_pools_and_vms_when_asked_for_json() {
    // given
    let world = World::new();
    let _daemon = world.start();

    // when
    let pools = world.mayfly(&["pool", "list", "--json"]);
    let vms = world.mayfly(&["vm", "list", "--json"]);
    let vms_human = world.mayfly(&["vm", "list"]);

    // then
    assert_eq!(pools.status.code(), Some(0), "{}", text(&pools.stderr));
    assert_eq!(world.normalised(&text(&pools.stdout)), golden("pool-list"));
    assert_eq!(vms.status.code(), Some(0), "{}", text(&vms.stderr));
    assert_eq!(world.normalised(&text(&vms.stdout)), golden("vm-list"));
    assert_eq!(text(&vms_human.stdout), "no VMs\n");
}

#[test]
fn should_pause_resume_and_answer_the_refusal_when_pool_commands_run() {
    // given
    let world = World::new();
    let _daemon = world.start();

    // when
    let paused = world.mayfly(&["pool", "pause", POOL]);
    let again = world.mayfly(&["pool", "pause", POOL]);
    let listed = world.mayfly(&["pool", "list"]);
    let resumed = world.mayfly(&["pool", "resume", POOL]);
    let reset = world.mayfly(&["pool", "reset-breaker", POOL]);
    let history = world.mayfly(&["events", "--since", "1h", "--json"]);

    // then: each journaled, a refusal named by the aggregate's code with exit 1
    assert_eq!(paused.status.code(), Some(0), "{}", text(&paused.stderr));
    assert_eq!(text(&paused.stdout), format!("pool {POOL} paused\n"));
    assert_eq!(again.status.code(), Some(1));
    assert_eq!(
        text(&again.stderr),
        "mayfly: already_paused: refused: already_paused\n"
    );
    assert!(
        text(&listed.stdout).starts_with(&format!("pool {POOL}: paused, image sha256:")),
        "{}",
        text(&listed.stdout)
    );
    assert_eq!(resumed.status.code(), Some(0), "{}", text(&resumed.stderr));
    assert_eq!(reset.status.code(), Some(1));
    assert!(
        text(&reset.stderr).starts_with("mayfly: not_tripped: "),
        "{}",
        text(&reset.stderr)
    );
    assert_eq!(history.status.code(), Some(0), "{}", text(&history.stderr));
    let kinds: Vec<String> = text(&history.stdout)
        .lines()
        .filter(|l| l.contains(&format!(r#""stream":"pool-{POOL}""#)))
        .filter_map(|l| {
            l.split(r#""kind":""#)
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .map(str::to_owned)
        })
        .collect();
    assert!(
        kinds.ends_with(&["pool_paused".to_owned(), "pool_resumed".to_owned()]),
        "{kinds:?}"
    );
}

#[test]
fn should_drain_and_resume_the_host_when_host_commands_run() {
    // given
    let world = World::new();
    let _daemon = world.start();

    // when
    let drained = world.mayfly(&["host", "drain", "--deadline", "30m"]);
    let status = world.mayfly(&["status"]);
    let resumed = world.mayfly(&["host", "resume"]);

    // then
    assert_eq!(drained.status.code(), Some(0), "{}", text(&drained.stderr));
    assert_eq!(text(&drained.stdout), "host draining\n");
    let status = world.normalised(&text(&status.stdout));
    assert!(
        status.contains("host <host>: admission closed, drain draining, leases 0\n")
            || status.contains("host <host>: admission closed, drain drained, leases 0\n"),
        "{status}"
    );
    assert_eq!(resumed.status.code(), Some(0), "{}", text(&resumed.stderr));
}

#[test]
fn should_answer_the_quarantine_commands_when_nothing_is_quarantined() {
    // given
    let world = World::new();
    let _daemon = world.start();
    let attempt = "00000000000000000000000000000001";

    // when
    let listed = world.mayfly(&["quarantine", "list"]);
    let inspected = world.mayfly(&["quarantine", "inspect", attempt]);
    let resolved = world.mayfly(&["quarantine", "resolve", attempt, "--delete"]);

    // then
    assert_eq!(listed.status.code(), Some(0), "{}", text(&listed.stderr));
    assert_eq!(text(&listed.stdout), "no quarantined VMs\n");
    for refused in [inspected, resolved] {
        assert_eq!(refused.status.code(), Some(1));
        assert!(
            text(&refused.stderr).starts_with("mayfly: not_open: "),
            "{}",
            text(&refused.stderr)
        );
    }
}

#[test]
fn should_report_every_check_when_doctor_runs_against_a_ready_daemon() {
    // given
    let world = World::new();
    let _daemon = world.start();

    // when
    let json = world.mayfly(&["doctor", "--json"]);
    let human = world.mayfly(&["doctor"]);

    // then: the host's checks say what this machine is (judged with a fake in
    // `mayfly-composition/tests/host_checks.rs`), so only their names and what the daemon and
    // the configuration decide are pinned here
    let mut report: Report = serde_json::from_slice(&json.stdout).expect("a report");
    let is_host = |c: &Check| HOST_CHECKS.contains(&c.name.as_str());
    let host: Vec<Check> = report
        .checks
        .iter()
        .filter(|c| is_host(c))
        .cloned()
        .collect();
    report.checks.retain(|c| !is_host(c));
    let names: Vec<&str> = host.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, HOST_CHECKS);
    let verdict = |name: &str| host.iter().find(|c| c.name == name).map(|c| c.verdict);
    for name in ["tart_home", "socket"] {
        assert_eq!(verdict(name), Some(HostVerdict::Ok), "{host:?}");
    }
    // as root, doctor runs no `tart`
    let tart_version = if mayfly_composition::trusted_file::effective_uid() == 0 {
        HostVerdict::Warn
    } else {
        HostVerdict::Ok
    };
    assert_eq!(verdict("tart_version"), Some(tart_version), "{host:?}");
    let failed = host.iter().any(|c| c.verdict == HostVerdict::Fail);
    assert_eq!(
        json.status.code(),
        Some(i32::from(failed)),
        "{}",
        text(&json.stdout)
    );
    let rest = serde_json::to_string_pretty(&report).expect("json") + "\n";
    assert_eq!(world.normalised(&rest), golden("doctor"));
    assert!(
        text(&human.stdout).starts_with(
            "ok   config: valid\nok   image_manifests: every pool's manifest is owned by root or the \
             user doctor runs as, and is not writable by group or others\nok   folders: no folder \
             above the configuration or a manifest lets another user swap it\nok   tart: found on \
             PATH\n"
        ),
        "{}",
        text(&human.stdout)
    );
}

#[test]
fn should_fail_doctor_when_a_pool_manifest_is_writable() {
    // given: a group-writable manifest, then one others may write; no daemon runs, as after a
    // start refused for it
    let world = World::new();
    let manifest = world.path("lin.toml").display().to_string();

    for mode in [0o664, 0o646] {
        world.manifest_mode(mode);

        // when
        let doctor = world.mayfly(&["doctor"]);

        // then
        assert_eq!(doctor.status.code(), Some(1));
        let expected = format!(
            "FAIL image_manifests: pools[0].image_manifest: {manifest} is writable by group or \
             others (mode 0{mode:o}): whoever can write it chooses the runner (fix: chmod go-w \
             '{manifest}')\n"
        );
        assert!(
            text(&doctor.stdout).contains(&expected),
            "{}",
            text(&doctor.stdout)
        );
    }
}

#[test]
fn should_fail_doctor_when_the_config_is_writable() {
    // given: the config group-writable, then writable by others; no daemon runs
    let world = World::new();
    let config = world.config().display().to_string();
    let socket = world.path("no.sock").display().to_string();

    for mode in [0o664, 0o646] {
        set_mode(&world.config(), mode);
        set_mode(&world.path("lin.toml"), mode);

        // when
        let doctor = world.mayfly(&["--socket", &socket, "doctor"]);

        // then: both refusals, the config's and the manifest's, each in the daemon's own line
        assert_eq!(doctor.status.code(), Some(1));
        let stdout = text(&doctor.stdout);
        for expected in [
            format!(
                "FAIL config: config: {config} is writable by group or others (mode 0{mode:o}): \
                 whoever can write it chooses what mayfly runs (fix: chmod go-w '{config}')\n"
            ),
            format!(
                "FAIL image_manifests: pools[0].image_manifest: {}",
                world.path("lin.toml").display()
            ),
            // and nothing it names is read or run
            "warn secrets: not checked: no usable --config\n".to_owned(),
            "warn clock: not checked: no usable --config\n".to_owned(),
        ] {
            assert!(stdout.contains(&expected), "{stdout}");
        }
    }
}

#[test]
fn should_warn_in_doctor_when_others_can_write_a_folder_above() {
    // given: the config and the manifest in private folders beside each other, so that neither
    // folder is above the other file; no daemon runs
    let world = World::new();
    let [conf, images] = ["conf", "images"].map(|name| world.path(name));
    private_dir(&conf);
    private_dir(&images);
    std::fs::rename(world.path("lin.toml"), images.join("lin.toml")).expect("move the manifest");
    let config = conf.join("config.toml");
    let text_of = std::fs::read_to_string(world.config()).expect("the config");
    std::fs::write(&config, text_of.replace("lin.toml", "images/lin.toml")).expect("the config");
    set_mode(&config, 0o644);
    let socket = world.path("no.sock");
    let doctor = || {
        let none = world.path("none");
        let output = doctor_in_process(Some(config.clone()), Some(socket.clone()), false, &none);
        text(&output.stdout)
    };
    let warned = |folder: &Path| {
        format!(
            "{}: group or others can write to this folder",
            folder.display()
        )
    };

    // when
    set_mode(&images, 0o770);
    let one = doctor();
    set_mode(&conf, 0o707);
    let two = doctor();

    // then: each unsafe folder is named, once, as a warning
    assert!(
        one.contains(&format!("warn folders: {}", warned(&images))),
        "{one}"
    );
    assert_eq!(one.matches("can write to this folder").count(), 1, "{one}");
    assert!(two.contains(&warned(&conf)), "{two}");
    assert!(two.contains(&warned(&images)), "{two}");
    assert_eq!(two.matches("can write to this folder").count(), 2, "{two}");
    assert!(two.contains("ok   config: valid\n"), "{two}");
}

#[test]
fn should_say_the_manifests_folders_were_not_checked_when_the_config_does_not_load() {
    // given: a config that does not parse, then none at its path
    let world = World::new();
    std::fs::write(world.config(), "schema_version = 7\n").expect("the config");
    let socket = world.path("no.sock").display().to_string();
    let expected = "warn folders: the configuration did not load: the manifests' folders were not \
                    checked\n";

    // when
    let unparsed = text(&world.mayfly(&["--socket", &socket, "doctor"]).stdout);
    std::fs::remove_file(world.config()).expect("remove the config");
    let missing = text(&world.mayfly(&["--socket", &socket, "doctor"]).stdout);

    // then
    for stdout in [unparsed, missing] {
        assert!(stdout.contains(expected), "{stdout}");
    }
}

#[test]
fn should_name_the_second_pool_when_only_its_manifest_is_writable() {
    // given: a second pool with a manifest of its own, group-writable
    let world = World::new();
    let second = world.path("second.toml");
    std::fs::copy(world.path("lin.toml"), &second).expect("the second manifest");
    set_mode(&second, 0o664);
    let config = std::fs::read_to_string(world.config()).expect("the config");
    let pool = &config[config.find("[[pools]]").expect("a pool")..];
    let pool = pool
        .replace(&format!("name = \"{POOL}\""), "name = \"other\"")
        .replace("lin.toml", "second.toml");
    std::fs::write(world.config(), format!("{config}\n{pool}")).expect("the config");

    // when
    let doctor = world.mayfly(&["doctor"]);

    // then
    let expected = format!(
        "FAIL image_manifests: pools[1].image_manifest: {} is writable by group or others",
        second.display()
    );
    assert!(
        text(&doctor.stdout).contains(&expected),
        "{}",
        text(&doctor.stdout)
    );
}

#[test]
fn should_warn_without_opening_it_when_a_manifest_is_not_a_regular_file() {
    // given: a FIFO nothing writes to, which an open would wait on for ever, then a directory
    let world = World::new();
    let manifest = world.path("lin.toml");
    let expected = format!(
        "warn image_manifests: pools[0].image_manifest: {}: not a regular file: not checked\n",
        manifest.display()
    );
    std::fs::remove_file(&manifest).expect("remove the manifest");
    let made = std::process::Command::new("mkfifo")
        .arg(&manifest)
        .status()
        .expect("mkfifo");
    assert!(made.success(), "{made}");

    // when
    let over_fifo = world.doctor_within_the_bound();
    std::fs::remove_file(&manifest).expect("remove the FIFO");
    private_dir(&manifest);
    let over_directory = world.doctor_within_the_bound();

    // then
    for stdout in [over_fifo, over_directory] {
        assert!(stdout.contains(&expected), "{stdout}");
    }
}

#[test]
fn should_fail_doctor_when_a_pool_manifest_is_missing() {
    // given: `mayflyd` would refuse to start over it
    let world = World::new();
    std::fs::remove_file(world.path("lin.toml")).expect("remove the manifest");

    // when
    let doctor = world.mayfly(&["doctor"]);

    // then
    assert_eq!(doctor.status.code(), Some(1));
    assert!(
        text(&doctor.stdout)
            .contains("FAIL image_manifests: pools[0].image_manifest: cannot be read: "),
        "{}",
        text(&doctor.stdout)
    );
}

#[test]
fn should_say_there_was_nothing_to_check_when_the_config_does_not_load() {
    // given
    let world = World::new();
    std::fs::write(world.config(), "schema_version = 7\n").expect("the config");

    // when
    let socket = world.path("no.sock").display().to_string();
    let doctor = world.mayfly(&["--socket", &socket, "doctor"]);

    // then
    assert!(
        text(&doctor.stdout).contains(
            "warn image_manifests: the configuration did not load: there was no image manifest \
             to check\n"
        ),
        "{}",
        text(&doctor.stdout)
    );
}

#[test]
fn should_say_there_was_nothing_to_check_when_doctor_has_no_config() {
    // given
    let world = World::new();

    // when
    let doctor = Command::cargo_bin("mayfly")
        .expect("the mayfly binary")
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .args(["--socket"])
        .arg(world.path("no.sock"))
        .arg("doctor")
        .output()
        .expect("run mayfly");

    // then
    assert!(
        text(&doctor.stdout).contains(
            "warn image_manifests: no --config given: there was no image manifest to check\n"
        ),
        "{}",
        text(&doctor.stdout)
    );
}

#[test]
fn should_exit_69_when_no_daemon_answers() {
    // given: a configuration whose daemon is not running
    let world = World::new();

    // when
    let status = world.mayfly(&["status"]);
    let doctor = world.mayfly(&["doctor"]);
    let elsewhere = Command::cargo_bin("mayfly")
        .expect("the mayfly binary")
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .args([
            "--socket",
            "/nonexistent/mayfly.sock",
            "pool",
            "pause",
            POOL,
        ])
        .output()
        .expect("run mayfly");

    // then
    assert_eq!(status.status.code(), Some(69));
    assert!(
        text(&status.stderr).starts_with("mayfly: cannot reach mayflyd at "),
        "{}",
        text(&status.stderr)
    );
    assert_eq!(doctor.status.code(), Some(1));
    assert!(
        text(&doctor.stdout).contains("FAIL daemon: cannot reach mayflyd at "),
        "{}",
        text(&doctor.stdout)
    );
    assert_eq!(elsewhere.status.code(), Some(69));
}

#[test]
fn should_validate_a_configuration_offline_when_config_validate_runs() {
    // given
    let world = World::new();
    std::fs::write(
        world.path("bad.toml"),
        "schema_version = 1\nmode = \"classic\"\n",
    )
    .expect("a bad config");

    // and a configuration `mayflyd` would refuse to start over: validate reads it all the same
    set_mode(&world.config(), 0o666);

    // when
    let valid = world.mayfly(&["config", "validate", &world.config().display().to_string()]);
    let invalid = world.mayfly(&[
        "config",
        "validate",
        &world.path("bad.toml").display().to_string(),
    ]);
    let usage = world.mayfly(&["pool", "frobnicate"]);
    let status = world.mayfly(&["status"]);

    // then: status read it too, to find the socket, where no daemon listens
    assert_eq!(status.status.code(), Some(69), "{}", text(&status.stderr));
    assert_eq!(valid.status.code(), Some(0), "{}", text(&valid.stderr));
    assert!(
        text(&valid.stdout).starts_with("configuration valid: "),
        "{}",
        text(&valid.stdout)
    );
    assert_eq!(invalid.status.code(), Some(78));
    assert!(!invalid.stderr.is_empty());
    assert_eq!(usage.status.code(), Some(64));
}

#[test]
fn should_start_with_hw01s_configuration_when_its_port_is_free() {
    // given: what the part `service` of `cargo xtask hw01` gives mayflyd, and its port taken
    let world = World::new();
    let port = std::net::TcpListener::bind("127.0.0.1:0").expect("a port");
    let number = port.local_addr().expect("its address").port().to_string();
    let templates = [
        ("service.toml", world.config()),
        ("service-image.toml", world.path("image.toml")),
    ];
    for (name, to) in templates {
        let from = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tools/hw01")
            .join(name);
        let held = std::fs::read_to_string(from)
            .expect("the template")
            .replace("@SVC@", &world.dir.path().display().to_string())
            .replace("@METRICS@", &number);
        std::fs::write(&to, held).expect("write");
        set_mode(&to, 0o600);
    }
    std::fs::write(world.path("app.pem"), "no key\n").expect("the key's file");
    set_mode(&world.path("app.pem"), 0o600);

    // when
    let refused = Command::cargo_bin("mayflyd")
        .expect("the mayflyd binary")
        .env_clear()
        .env("PATH", world.path("bin"))
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .arg("--config")
        .arg(world.config())
        .arg("--launchd")
        .arg("--guest-launchers")
        .arg(world.path("launchers"))
        .timeout(BOUND)
        .output()
        .expect("run mayflyd");
    drop(port);
    let _daemon = world.start();
    let status = world.mayfly(&["status"]);

    // then: launchd starts it again after the first, which says one line that names it and its port's setting
    let said = text(&refused.stderr);
    assert_eq!(refused.status.code(), Some(73), "{said}");
    let named = |line: &&str| {
        line.starts_with("mayflyd: ")
            && line.contains("`[metrics] listen`")
            && line.contains("Address already in use")
    };
    assert_eq!(said.lines().filter(named).count(), 1, "{said}");
    assert!(status.status.success(), "{}", text(&status.stderr));
}
