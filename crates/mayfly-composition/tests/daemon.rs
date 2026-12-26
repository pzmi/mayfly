//! `mayflyd --role all` as a process (integration level, RT-02): the built daemon over
//! `mayfly-fake-tart` (first on its `PATH`), a SQLite journal and a static demand (one pool
//! with `min_prepared = 1`, its image manifest beside the config) in a tempdir state directory.
//!
//! Most tests configure a loopback repository nothing serves, so the placement of the pool's
//! pin (CP-07) fails at once, offline; they wait only on the daemon's documented ready line
//! (`mayfly_composition::daemon::Ready`), read from its stdout through a channel with a bound,
//! and read the journal and the fake's state once the daemon exited. The terms policy (P4,
//! CP-08): a pool pinned from its manifest (OPS-02) is open on its host after the run's ready
//! line, at the pool's current terms revision.
//!
//! The placement tests (`mod placement`, VER-09, Linux only) do pull: `mayfly-fake-registry`
//! serves a synthetic Tart image over HTTPS under a CA made for the test, handed to `mayflyd` as
//! `SSL_CERT_FILE` (ver §7.5), and the same image is seeded in fake-tart's registry, so the
//! daemon pulls, verifies and materialises the pinned image's base, the reconciler reserves
//! for the pool and starts the reservation (P2, CP-10), and the attempt's VM is cloned from the
//! base, booted under its shim and its guest verified until it is Prepared. The ready line
//! promises no placement, so these tests poll `mayfly status --json` (RT-03) with a bound for
//! the documented fact they wait for (the pool's place on the host, `pools[].hosts[]`; an
//! attempt Prepared, `attempts.by_phase`), and read the journal once the daemon exited. A VM
//! they made is stopped with `tart stop` once the daemon exited, and its shim waited for
//! (`placement::Reaped`): the daemon leaves VMs running under their shims by design (ADR 0037).
//!
//! Terminal mode (RT-05a, `mod placement`): the tests send SIGINT to the daemon they started
//! (only that pid), wait for its exit by a bounded poll, and hold a VM's stop where a test needs
//! the graceful stop to wait: a fake-tart `hang` fault on `stop`, whose landing they read from
//! the fake's invocation log (its documented `fault` record), and whose file they remove before
//! anything else runs `tart stop` (`placement::Unfaulted`).
//!
//! GitHub (RT-07, `mod github` and the mint in `mod placement`): every world's `[github]
//! api_url` is a loopback port where nothing serves, so no test reaches GitHub; a test about
//! GitHub serves `mayfly-fake-github` in process on a thread of its own ([`ServedGithub`]),
//! points the config at it and hands the daemon the App key the fake made, through the `env:`
//! reference. Those tests wait by a bounded poll on the fake's own counts, never a log line,
//! and read the journal once the daemon exited.
//!
//! The binaries are found next to this test executable's directory, where a workspace build
//! puts them (`cargo build -p mayfly-cli -p mayfly-fake-tart` at least: `mayfly` runs each VM's
//! shim).

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use mayfly_adapter_sqlite::{SqliteJournal, SqliteOptions};
use mayfly_adapter_tart::FloorFile;
use mayfly_composition::config::Config;
use mayfly_composition::daemon::{
    DaemonError, Options, Ready, child_environment, load_as, run_with,
};
use mayfly_composition::manifest::{Manifest, resolve};
use mayfly_composition::paths::{self, Places, PlatformEnv, Whereabouts};
use mayfly_composition::service::places;
use mayfly_composition::supervise::{Seams, SessionCut, Shutdown, Stops, UnsavedObservations};
use mayfly_composition::trusted_file::effective_uid;
use mayfly_control::journal::Journal as _;
use mayfly_control::placement::image_instance;
use mayfly_control::store::{AggregateStore, NoNotifier, decode_event, stream_of};
use mayfly_control_domain::ControlAggregates;
use mayfly_control_domain::attempt::GuestOs;
use mayfly_control_domain::host::{Host, HostEvent};
use mayfly_control_domain::image::{Image, ImageEvent, ImageManifest, ImageStatus, RunnerVersion};
use mayfly_control_domain::operations::hostrun::{HostRun, HostRunEvent, RunPhase};
use mayfly_control_domain::pool::{Pool, PoolEvent, terms};
use mayfly_domain::{Epoch, EventId, ImageDigest, Millis};
use mayfly_testkit::block_on;
use mayfly_testkit::clock::{FakeClock, SeededRng};
use mayfly_testkit_shared::child_env::cleared;
use serde_json::Value;

/// The value of the daemon's `env:` secret: it must reach no child (ADR 0058).
const SECRET: &str = "a-test-secret-never-resolved";

/// The longest the test waits for a ready line or an exit.
const BOUND: Duration = Duration::from_secs(60);

fn sibling(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("the test executable");
    let dir = exe
        .parent()
        .and_then(Path::parent)
        .expect("target/<profile>/deps/<test>");
    let path = dir.join(name);
    assert!(
        path.is_file(),
        "{} is not built: build the workspace, or `cargo build -p mayfly-cli -p mayfly-fake-tart`",
        path.display()
    );
    path
}

fn private_dir(path: &Path) {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .expect("a private directory");
}

/// A state directory, a `TART_HOME` in it, a `bin` with the fake `tart`, and a config file.
struct World {
    dir: tempfile::TempDir,
    /// Ends the world's fake VMs with this process, however it ends.
    leash: Option<std::fs::File>,
    /// The environment the in-process daemon reads its default places from: `HOME` in the
    /// tempdir, no XDG variables.
    env: PlatformEnv,
    /// The state directory and `TART_HOME` the daemon uses.
    places: Places,
    /// The CA file `mayflyd` trusts through `SSL_CERT_FILE`, when it is given one.
    trust: Option<PathBuf>,
    /// The App key `MAYFLY_APP_KEY` holds: [`SECRET`], which never parses as a key, unless a
    /// test serves a fake GitHub ([`World::serve_github`]).
    app_key: Option<String>,
    /// The config's `api_url` until a test serves a fake GitHub ([`no_github`]).
    api_url: String,
}

/// The `api_url` of every world's config: a loopback port bound and released here, where
/// nothing serves, so a test that is not about GitHub never reaches it (and [`SECRET`] never
/// parses as a key anyway).
fn no_github() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let port = listener.local_addr().expect("its address").port();
    format!("http://127.0.0.1:{port}")
}

const POOL: &str = "lin";

/// The repository the world's config and manifest name: loopback, where nothing serves.
const REPOSITORY: &str = "127.0.0.1/mayfly/runner";

fn digest(hex: char) -> String {
    format!("sha256:{}", hex.to_string().repeat(64))
}

/// A valid manifest of a Linux image `source` (`tests/fixtures/manifest/valid/linux.toml`'s
/// shape).
fn manifest_text(source: &str) -> String {
    format!(
        r#"schema = 1
provider = "tart"
os = "linux"
arch = "arm64"
source = "{source}"
revision = 1

[runner]
version = "2.330.0"
sha256 = "{runner}"

[capabilities]
guest_agent = true
"#,
        runner = "c".repeat(64),
    )
}

impl World {
    /// A world whose config has `[images]` and `[host]`'s sizing when `complete`, and names
    /// its state directory and `TART_HOME`, made `0700` here.
    fn new(complete: bool) -> Self {
        let mut world = Self::build(complete, true, None);
        world.make_places();
        world
    }

    /// A complete world whose config names no place: the daemon takes the platform's defaults
    /// under the world's `HOME`, which nothing creates beforehand.
    fn with_default_places() -> Self {
        Self::build(true, false, None)
    }

    /// `served` replaces a complete world's repository and `[host]` table: `(repository,
    /// host)`.
    ///
    /// This process takes umask 077, as `mayflyd` does before anything else: a daemon run in it,
    /// and the fake `tart` it or the test runs, then make their directories as they do under the
    /// binary, whatever umask the tests were started with.
    fn build(complete: bool, explicit: bool, served: Option<(&str, &str)>) -> Self {
        rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
        // `TMPDIR` is a private dir of the world's, `tmp`, made `0700` below: on macOS, where
        // the tempdir's long path pushes the default socket under `HOME` past the socket-address
        // limit, the daemon falls back to it (RT-03F), as it does on an owner's Mac with a long
        // `HOME`, whose `TMPDIR` is private too. Not the tempdir's root: `tempfile` creates it
        // with the process's default mode (`0755` under the usual umask), which the socket's
        // private-directory check rightly refuses (RT-03G)
        let env = PlatformEnv {
            home: Some(dir.path().join("home")),
            tmpdir: Some(dir.path().join("tmp")),
            ..PlatformEnv::default()
        };
        let places = if explicit {
            Places {
                state_dir: dir.path().join("state"),
                tart_home: dir.path().join("state").join("tart"),
            }
        } else {
            paths::defaults(&env).expect("a default under HOME")
        };
        let world = Self {
            dir,
            leash: None,
            env,
            places,
            trust: None,
            app_key: None,
            api_url: no_github(),
        };
        private_dir(&world.path("bin"));
        private_dir(&world.path("tmp"));
        mayfly_testkit_shared::world::shipped_launchers(&world.launchers()).expect("launchers");
        std::os::unix::fs::symlink(sibling("tart"), world.path("bin").join("tart"))
            .expect("the fake tart on PATH");
        let (repository, host) = served.unwrap_or((
            REPOSITORY,
            "[host]\nvm_slots = 2\nmacos_guests = 0\nimage_disk_gib = 50\nclone_disk_gib = 60\n",
        ));
        let (images, host) = if complete {
            (format!("[images]\nrepository = \"{repository}\"\n"), host)
        } else {
            (String::new(), "")
        };
        let (state, provider) = if explicit {
            (
                format!("state_dir = \"{}\"\n", world.state().display()),
                format!(
                    "[provider]\ntart_home = \"{}\"\n",
                    world.tart_home().display()
                ),
            )
        } else {
            (String::new(), String::new())
        };
        world.write_manifest(&format!("{repository}@{}", digest('a')));
        let manifest = world.manifest().display().to_string();
        let github_extra = format!("api_url = \"{}\"\n", world.api_url);
        let config = format!(
            r#"schema_version = 1
{state}

[github]
organisation = "example-org"
app_client_id = "Iv1.0123456789abcdef"
installation_id = 1
private_key = "env:MAYFLY_APP_KEY"
{github_extra}
{host}
{provider}
{images}
[[pools]]
name = "{POOL}"
tier = "trusted"
image_manifest = "{manifest}"
guest_os = "linux"
cpu = 2
memory_mib = 4096
min_prepared = 1
max_running = 2
"#,
        );
        std::fs::write(world.config(), config).expect("the config");
        world.config_mode(0o644);
        world
    }

    /// The state directory and the `TART_HOME` in it, `0700`, its VMs leashed to this process.
    fn make_places(&mut self) {
        private_dir(&self.state());
        private_dir(&self.tart_home());
        mayfly_testkit_shared::world::guests_without_launcher(&self.tart_home()).expect("guests");
        self.leash =
            Some(mayfly_testkit_shared::world::leash(&self.tart_home()).expect("the leash"));
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// The folder of the launchers this world's `mayflyd` ships.
    fn launchers(&self) -> PathBuf {
        self.path("launchers")
    }

    fn launchers_place(&self) -> mayfly_composition::guest_launchers::Place {
        mayfly_composition::guest_launchers::Place {
            folder: self.launchers(),
            installer: mayfly_composition::trusted_file::effective_uid(),
        }
    }

    fn state(&self) -> PathBuf {
        self.places.state_dir.clone()
    }

    fn tart_home(&self) -> PathBuf {
        self.places.tart_home.clone()
    }

    fn config(&self) -> PathBuf {
        self.path("config.toml")
    }

    fn manifest(&self) -> PathBuf {
        self.path("lin.toml")
    }

    /// Writes the pool's manifest with the image `source`, `0644` whatever the umask.
    fn write_manifest(&self, source: &str) {
        std::fs::write(self.manifest(), manifest_text(source)).expect("the manifest");
        self.manifest_mode(0o644);
    }

    fn manifest_mode(&self, mode: u32) {
        set_mode(&self.manifest(), mode);
    }

    fn config_mode(&self, mode: u32) {
        set_mode(&self.config(), mode);
    }

    /// The fake run directly, as an operator's own `tart` with this home would.
    fn tart(&self, args: &[&str]) -> std::process::Output {
        self.tart_in(&self.tart_home(), args)
    }

    /// [`World::tart`] with another home.
    fn tart_in(&self, home: &Path, args: &[&str]) -> std::process::Output {
        cleared(sibling("tart"))
            .env("TART_HOME", home)
            .args(args)
            .output()
            .expect("run the fake tart")
    }

    fn names(&self) -> Vec<String> {
        self.names_in(&self.tart_home())
    }

    /// The names `tart list` shows in `home`.
    fn names_in(&self, home: &Path) -> Vec<String> {
        let listed: Value =
            serde_json::from_slice(&self.tart_in(home, &["list", "--format", "json"]).stdout)
                .expect("tart list json");
        let mut names: Vec<String> = listed
            .as_array()
            .expect("a list")
            .iter()
            .filter_map(|vm| vm["Name"].as_str().map(str::to_owned))
            .collect();
        names.sort();
        names
    }

    /// Every `tart` subcommand the daemon ran, from the fake's invocation log.
    fn commands(&self) -> Vec<String> {
        std::fs::read_to_string(self.tart_home().join("invocations.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["event"] == "invoke")
            .filter_map(|entry| entry["argv"][0].as_str().map(str::to_owned))
            .collect()
    }

    /// `mayfly --config <config> <args>` against the running daemon.
    fn mayfly(&self, args: &[&str]) -> std::process::Output {
        cleared(sibling("mayfly"))
            .args(["--config", &self.config().display().to_string()])
            .args(args)
            .output()
            .expect("run mayfly")
    }

    /// `mayfly --config <config> status --json` against the running daemon (RT-03): the
    /// documented status, parsed; `Null` when the CLI did not answer one (exit not 0, output
    /// not JSON), so a poll can try again.
    fn try_status(&self) -> Value {
        let output = self.mayfly(&["status", "--json"]);
        if output.status.code() != Some(0) {
            return Value::Null;
        }
        serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
    }

    /// `mayfly --config <config> doctor --json` against the running daemon: its report, parsed
    /// (`tart` is not on the CLI's path here, so that check fails and the exit is 1).
    fn doctor(&self) -> Value {
        doctor_of(&self.config())
    }

    /// [`World::try_status`], which must answer.
    fn status(&self) -> Value {
        let status = self.try_status();
        assert_ne!(status, Value::Null, "mayfly status --json answered nothing");
        status
    }

    /// The pool's entry on `host` in [`World::try_status`] (`pools[].hosts[]`, VER-09's signal),
    /// `Null` while there is none.
    #[cfg(target_os = "linux")]
    fn pool_on(&self, host: &str) -> Value {
        let status = self.try_status();
        status["pools"]
            .as_array()
            .and_then(|pools| pools.iter().find(|p| p["name"] == POOL))
            .and_then(|pool| pool["hosts"].as_array())
            .and_then(|hosts| hosts.iter().find(|h| h["host"] == host))
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn mayflyd(&self, args: &[&str]) -> Command {
        let mut command = cleared(sibling("mayflyd"));
        command
            .env("PATH", self.path("bin"))
            // a run notes its places under `HOME`, and is refused without one: no test can
            // reach the user's own records
            .env("HOME", self.path("home"))
            .env("MAYFLY_APP_KEY", self.app_key.as_deref().unwrap_or(SECRET))
            .envs(self.trust.as_ref().map(|ca| ("SSL_CERT_FILE", ca)))
            .arg("--guest-launchers")
            .arg(self.launchers())
            .args(args);
        command
    }

    /// Adds `github` to the config's `[github]` table and `pool` to its pool's (GH-08's trust
    /// settings).
    fn configure(&self, github: &str, pool: &str) {
        let config = std::fs::read_to_string(self.config()).expect("the config");
        assert!(config.contains("max_running = 2\n"), "{config}");
        std::fs::write(
            self.config(),
            config
                .replacen("[github]\n", &format!("[github]\n{github}\n"), 1)
                .replacen(
                    "max_running = 2\n",
                    &format!("max_running = 2\n{pool}\n"),
                    1,
                ),
        )
        .expect("the config");
    }

    /// Points the config's `[github]` at `github` and hands the daemon its App key.
    fn serve_github(&mut self, github: &ServedGithub) {
        let config = std::fs::read_to_string(self.config()).expect("the config");
        let line = format!("api_url = \"{}\"", self.api_url);
        assert!(config.contains(&line), "{config}");
        std::fs::write(
            self.config(),
            config.replace(&line, &format!("api_url = \"{}\"", github.base)),
        )
        .expect("the config");
        self.app_key = Some(github.keys.private_pem.clone());
    }

    /// Puts the served fake's App key in a `0600` file of a `0700` directory and points the
    /// config's `private_key` at it (`file:`): an in-process daemon reads this process's
    /// environment, which a test does not change.
    fn key_in_file(&self) {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let dir = self.path("secrets");
        private_dir(&dir);
        let key = dir.join("app-key.pem");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&key)
            .expect("the key file");
        file.write_all(self.app_key.as_deref().expect("a served key").as_bytes())
            .expect("the key");
        let config = std::fs::read_to_string(self.config()).expect("the config");
        let line = "private_key = \"env:MAYFLY_APP_KEY\"";
        assert!(config.contains(line), "{config}");
        std::fs::write(
            self.config(),
            config.replace(line, &format!("private_key = \"file:{}\"", key.display())),
        )
        .expect("the config");
    }

    /// Where [`World::start`] writes the daemon's stderr.
    fn log(&self) -> PathBuf {
        self.path("mayflyd.stderr")
    }

    /// Starts `mayflyd`, its stderr to [`World::log`].
    fn start(&self) -> Daemon {
        self.launch(&[], &self.log())
    }

    /// Starts `mayflyd --role <role>` (LNK-01), its stderr to a file of its own. A data plane
    /// gets no App key: it must need none.
    fn start_role(&self, role: &str) -> Daemon {
        self.launch(&["--role", role], &self.path(&format!("{role}.stderr")))
    }

    fn launch(&self, role: &[&str], log: &Path) -> Daemon {
        self.launch_as(role, log, role.contains(&"--installed-state-dir"))
    }

    /// [`World::launch`]; `of_its_user` gives the daemon the world's `HOME`, where the service's
    /// records are.
    fn launch_as(&self, role: &[&str], log: &Path, of_its_user: bool) -> Daemon {
        let log = std::fs::File::create(log).expect("the daemon's log");
        let config = self.config().display().to_string();
        let mut command = self.mayflyd(&["--config", &config]);
        if of_its_user {
            command.env("HOME", self.path("home"));
        }
        if role.contains(&"data") {
            command.env_remove("MAYFLY_APP_KEY");
        }
        let mut child = command
            .args(role)
            .stdout(Stdio::piped())
            .stderr(log)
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
        Daemon { child, received }
    }
}

/// A started `mayflyd`; killed if still running when dropped.
struct Daemon {
    child: Child,
    received: mpsc::Receiver<String>,
}

impl Daemon {
    /// The epoch of the next ready line (the daemon's documented "recovery finished" signal).
    fn ready(&self) -> Epoch {
        let line = self
            .received
            .recv_timeout(BOUND)
            .unwrap_or_else(|e| panic!("no ready line within {BOUND:?}: {e}"));
        assert!(line.starts_with("mayflyd ready "), "{line}");
        assert!(line.ends_with(" mode=normal"), "{line}");
        Self::epoch_in(&line)
    }

    /// The epoch of a data plane's next ready line (its documented "entered the session" signal,
    /// `mayfly_composition::data_role::DataReady`).
    fn joined(&self) -> Epoch {
        let line = self
            .received
            .recv_timeout(BOUND)
            .unwrap_or_else(|e| panic!("no data plane ready line within {BOUND:?}: {e}"));
        assert!(line.starts_with("mayflyd data plane ready host="), "{line}");
        Self::epoch_in(&line)
    }

    fn epoch_in(line: &str) -> Epoch {
        let epoch = line
            .split(' ')
            .find_map(|part| part.strip_prefix("epoch="))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no epoch in {line}"));
        Epoch::new(epoch)
    }

    /// The exit code of a daemon that exits by itself (a start-up refusal), waited for by a
    /// bounded poll.
    fn exit_code(mut self, what: &str) -> Option<i32> {
        let mut status = None;
        mayfly_testkit_shared::poll::wait_until(BOUND, what, || {
            status = self.child.try_wait().expect("try_wait");
            status.is_some()
        });
        status.and_then(|s| s.code())
    }

    fn kill(mut self) {
        self.child.kill().expect("SIGKILL");
        self.child.wait().expect("reaped");
    }

    fn terminate(self) -> Option<i32> {
        self.stop_by(rustix::process::Signal::TERM)
    }

    fn stop_by(self, signal: rustix::process::Signal) -> Option<i32> {
        let pid = rustix::process::Pid::from_child(&self.child);
        rustix::process::kill_process(pid, signal).expect("the signal");
        self.exit_code("mayflyd to exit after the signal")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// [`World::doctor`] for the config at `config`, from any thread.
fn doctor_of(config: &Path) -> Value {
    let output = cleared(sibling("mayfly"))
        .args([
            "--config",
            &config.display().to_string(),
            "doctor",
            "--json",
        ])
        .output()
        .expect("run mayfly");
    serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
}

/// `mayfly-fake-github` served on a loopback port by a thread of its own, whose runtime lives as
/// long as it does; its service and queue URLs are its own base, so `mayflyd` reaches every
/// route over the socket. Dropped, it stops the server and joins the thread: test support that
/// owns a live thread stops it.
struct ServedGithub {
    fake: mayfly_fake_github::FakeGithub,
    base: String,
    keys: mayfly_fake_github::AppKeyPair,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// What the world's installation is granted: GitHub's implied metadata, the self-hosted
/// runners, and the run lookups, the cancel option and the fork check.
const GRANTED: &[(&str, &str)] = &[
    ("metadata", "read"),
    ("organization_self_hosted_runners", "write"),
    ("actions", "write"),
    ("organization_administration", "read"),
];

/// The world's App and installation, as its config names them.
const APP_CLIENT_ID: &str = "Iv1.0123456789abcdef";
const ORGANISATION: &str = "example-org";

impl ServedGithub {
    /// The fake with `knobs`, the world's App installed in its organisation with every
    /// permission the options can need ([`GRANTED`]), and a key pair made for it.
    fn start(knobs: mayfly_fake_github::Knobs) -> Self {
        Self::start_granting(knobs, GRANTED)
    }

    /// [`ServedGithub::start`], the installation granted `permissions` instead.
    fn start_granting(
        knobs: mayfly_fake_github::Knobs,
        permissions: &'static [(&'static str, &'static str)],
    ) -> Self {
        use mayfly_fake_github::{FakeConfig, FakeGithub, FakeServer, Scope};
        let keys = mayfly_fake_github::generate_app_key();
        let (public, private) = (keys.public_pem.clone(), keys.private_pem.clone());
        let (made, received) = mpsc::channel();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("the fake's runtime");
            runtime.block_on(async move {
                let mut fake = None;
                let server = FakeServer::start_with(|base| {
                    let built = FakeGithub::with_knobs(
                        FakeConfig {
                            app_client_id: APP_CLIENT_ID.to_owned(),
                            app_public_key_pem: public,
                            installation_id: 1,
                            scope: Scope::Organization(ORGANISATION.to_owned()),
                            web_base: "https://github.com".to_owned(),
                            service_url: format!("{base}/service"),
                            admin_token_lifetime_secs: 3600,
                            admin_token_key_pem: private,
                            permissions: permissions
                                .iter()
                                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                                .collect(),
                        },
                        knobs,
                        std::sync::Arc::new(|| {
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                        }),
                    );
                    fake = Some(built.clone());
                    built
                })
                .await
                .expect("the fake's port");
                let _ = made.send((fake.expect("the fake"), server.base_url()));
                let _ = stopped.await;
                let _ = server.stop().await;
            });
        });
        let (fake, base) = received.recv_timeout(BOUND).expect("the fake serving");
        Self {
            fake,
            base,
            keys,
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for ServedGithub {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Knobs for a daemon test: GHES's offer flow (an offer is made whatever the advertised
/// capacity, and an acquired one is a trusted job waiting: CP-09's grant), and a poll held one
/// second so the listener's loop turns quickly.
fn daemon_knobs() -> mayfly_fake_github::Knobs {
    mayfly_fake_github::Knobs {
        flow: mayfly_fake_github::Flow::Acquire,
        poll_hold: Duration::from_secs(1),
        ..mayfly_fake_github::Knobs::default()
    }
}

/// A job routed to the world's pool's scale set (labelled with its name, ADR 0040).
fn pool_job(run_id: u64) -> mayfly_fake_github::JobSpec {
    mayfly_fake_github::JobSpec {
        owner: ORGANISATION.to_owned(),
        run_id,
        labels: vec![POOL.to_owned()],
        ..mayfly_fake_github::JobSpec::default()
    }
}

/// A direct-flow job (github.com) of the world's organisation's `repository`, for its pool.
#[cfg(target_os = "linux")]
fn direct_job(
    run_id: u64,
    repository: &str,
    event: &str,
    head: &str,
) -> mayfly_fake_github::JobSpec {
    mayfly_fake_github::JobSpec {
        repository: repository.to_owned(),
        event: event.to_owned(),
        head_repository: head.to_owned(),
        ..pool_job(run_id)
    }
}

/// Knobs for a github.com daemon test: the direct flow, a poll held one second, and the
/// `Default` runner group admitting public repositories.
fn direct_knobs() -> mayfly_fake_github::Knobs {
    let mut knobs = mayfly_fake_github::Knobs {
        flow: mayfly_fake_github::Flow::Direct,
        poll_hold: Duration::from_secs(1),
        ..mayfly_fake_github::Knobs::default()
    };
    knobs.runner_groups[0].allows_public_repositories = true;
    knobs
}

/// The refusals the pool's scale-set stream journaled, as `(run id, reason)`.
#[cfg(target_os = "linux")]
fn refusals(
    journal: &SqliteJournal,
    pool: &str,
) -> Vec<(u64, mayfly_control_domain::demand::RefusalReason)> {
    scale_set_events(journal, pool)
        .into_iter()
        .filter_map(|e| match e {
            mayfly_control_domain::scaleset::ScaleSetEvent::AssignedJobRefused(r) => {
                Some((r.job.run_id.0, r.reason))
            }
            _ => None,
        })
        .collect()
}

/// The `github_trust` check of a `doctor --json` report.
fn trust_check(doctor: &Value) -> Value {
    doctor["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|c| c["name"] == "github_trust"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// The events of `pool`'s scale-set stream.
fn scale_set_events(
    journal: &SqliteJournal,
    pool: &str,
) -> Vec<mayfly_control_domain::scaleset::ScaleSetEvent> {
    let stream = stream_of::<mayfly_control_domain::scaleset::ScaleSet>(pool)
        .expect("the scale set's stream");
    block_on(journal.read_stream(&stream, None, None))
        .map(|events| {
            events
                .iter()
                .map(|e| decode_event(e).expect("a scale-set event"))
                .collect()
        })
        .unwrap_or_default()
}

/// What the daemon wrote to stderr (its stdout holds only ready lines).
fn daemon_output(world: &World) -> String {
    std::fs::read_to_string(world.log()).unwrap_or_default()
}

/// Asserts that no secret of `github`'s reached `out`: the App's private key, any token the
/// fake issued, a JIT config's encoding (ADR 0014).
fn assert_no_secret(out: &str, github: &ServedGithub) {
    let key_body: String = github
        .keys
        .private_pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .take(2)
        .collect();
    assert!(!key_body.is_empty());
    assert!(!out.contains(&key_body), "the App key in the output");
    assert!(!out.contains("PRIVATE KEY"), "a PEM in the output");
    for token in github.fake.issued_tokens() {
        assert!(!out.contains(&token), "a token in the output");
    }
    assert!(!out.contains("encoded_jit_config") && !out.contains("encodedJITConfig"));
}

/// The host run's events and the pool's state, read from the journal once the daemon exited.
fn journal(
    world: &World,
) -> (
    Vec<HostRunEvent>,
    mayfly_control_domain::pool::PoolState,
    u64,
) {
    let journal = SqliteJournal::open(
        &world.state().join("journal.db"),
        SqliteOptions::new(Millis::new(1)),
    )
    .expect("the journal");
    let host = std::fs::read_to_string(world.state().join("host-id")).expect("the host id");
    let host = host.trim_end();
    let stream = stream_of::<HostRun>(host).expect("the host run's stream");
    let events = block_on(journal.read_stream(&stream, None, None))
        .expect("the host run's events")
        .iter()
        .map(|e| decode_event::<HostRunEvent>(e).expect("a host run event"))
        .collect();
    let store = AggregateStore::new::<ControlAggregates>(
        journal,
        FakeClock::at(Millis::new(1)),
        SeededRng::new(1),
        NoNotifier,
    )
    .expect("a store");
    let pool = block_on(store.load::<Pool>(POOL)).expect("the pool");
    let run = block_on(store.load::<HostRun>(host)).expect("the host run");
    assert_eq!(run.phase, RunPhase::Ended, "the last run ended clean");
    (events, pool, run.run_no)
}

#[test]
fn should_converge_on_the_same_inventory_when_the_daemon_is_killed_and_restarted() {
    // given
    let world = World::new(true);
    assert!(world.tart(&["create", "foreign-vm"]).status.success());
    let first = world.start();
    let first_epoch = first.ready();
    assert!(world.tart(&["create", "mf-leftover"]).status.success());
    let refused = world
        .mayflyd(&["--config", &world.config().display().to_string()])
        .output()
        .expect("a second mayflyd");

    // when
    first.kill();
    let second = world.start();
    let second_epoch = second.ready();
    let exit = second.terminate();

    // then
    assert_eq!(
        refused.status.code(),
        Some(69),
        "a second daemon is refused"
    );
    assert_eq!(exit, Some(0), "SIGTERM is a clean stop");
    assert!(second_epoch > first_epoch, "a restart mints a newer epoch");
    assert_eq!(
        FloorFile::in_home(&world.tart_home()).read(),
        Ok(second_epoch),
        "the data plane's floor is the last session's epoch"
    );
    assert_eq!(world.names(), ["foreign-vm", "mf-leftover"]);
    let commands = world.commands();
    assert!(
        commands
            .iter()
            .all(|c| c != "delete" && c != "stop" && c != "clone"),
        "nothing was created, stopped or deleted: {commands:?}"
    );
    let log = std::fs::read_to_string(world.tart_home().join("invocations.jsonl"))
        .expect("the fake's log");
    assert!(
        !log.contains(SECRET) && !log.contains("MAYFLY_APP_KEY"),
        "the daemon's env: secret reached a tart child"
    );
    let (events, pool, runs) = journal(&world);
    assert_eq!(runs, 2);
    let completed: Vec<u32> = events
        .iter()
        .filter_map(|e| match e {
            HostRunEvent::RecoveryCompleted(c) => Some(c.counts.reported),
            _ => None,
        })
        .collect();
    assert_eq!(
        completed,
        [0, 1],
        "the restart's recovery reported the unrecorded mf-* VM that appeared meanwhile"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, HostRunEvent::PreviousRunEndedUnclean(p) if p.run_no == 1)),
        "the killed run is recorded unclean"
    );
    let config = pool.config.expect("the pool is configured");
    assert_eq!(
        (config.revision, config.min_prepared, config.max_running),
        (1, 1, 2),
        "the static demand is applied once, not again on restart"
    );
    let mode = |path: PathBuf| {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(world.state().join("journal.db")), 0o600);
    assert_eq!(mode(world.state().join("host-id")), 0o600);
}

#[test]
fn should_refuse_to_start_when_the_role_or_the_images_are_missing() {
    // given
    let world = World::new(false);
    let config = world.config().display().to_string();

    // when
    let split = ["control", "data"].map(|role| {
        world
            .mayflyd(&["--config", &config, "--role", role])
            .output()
            .expect("mayflyd in one role")
            .status
            .code()
    });
    let no_role = world
        .mayflyd(&["--config", &config, "--role", "both"])
        .output()
        .expect("mayflyd --role both");
    let no_images = world
        .mayflyd(&["--config", &config])
        .output()
        .expect("mayflyd without [images]");
    let no_config = world
        .mayflyd(&[])
        .output()
        .expect("mayflyd without --config");

    // then
    assert_eq!(split, [Some(78), Some(78)]);
    assert_eq!(no_role.status.code(), Some(64));
    assert_eq!(no_images.status.code(), Some(78));
    let report = String::from_utf8_lossy(&no_images.stderr);
    assert!(
        report.contains("images: required to run mayflyd"),
        "{report}"
    );
    assert!(
        !report.contains("host."),
        "no sizing key is required (ADR 0052's amendment): {report}"
    );
    assert_eq!(no_config.status.code(), Some(64));
    assert!(
        !world.state().join("journal.db").exists(),
        "nothing was started"
    );
}

#[test]
fn should_refuse_to_start_when_the_floor_is_missing_beside_our_vms() {
    // given
    let world = World::new(true);
    assert!(world.tart(&["create", "mf-leftover"]).status.success());

    // when
    let started = world
        .mayflyd(&["--config", &world.config().display().to_string()])
        .output()
        .expect("mayflyd");

    // then
    assert_eq!(started.status.code(), Some(1));
    let report = String::from_utf8_lossy(&started.stderr);
    assert!(
        report.contains("epoch floor")
            && report.contains("mf-leftover")
            && report.contains("If this folder has been used before"),
        "{report}"
    );
    assert_eq!(
        FloorFile::in_home(&world.tart_home()).stored(),
        Ok(None),
        "no floor was invented"
    );
    assert_eq!(world.names(), ["mf-leftover"]);
}

/// DP-10 (ADR 0053's note of 2026-12-21): a VM that `tart list` shows and that is gone by its
/// `tart get` is observed absent, so the listing stays complete; before DP-10 the listing was
/// incomplete, and a host without its floor refused to start on it.
#[test]
fn should_start_and_report_nothing_when_a_leftover_vm_vanishes_between_list_and_get() {
    // given
    let world = World::new(true);
    assert!(world.tart(&["create", "mf-leftover"]).status.success());
    std::fs::write(
        world.tart_home().join("faults.toml"),
        "[[rule]]\nid = \"vanish\"\ncommand = \"get\"\nvm = \"mf-leftover\"\ntimes = 1\naction = \"vanish_before_effect\"\n",
    )
    .expect("the faults");

    // when
    let daemon = world.start();
    let epoch = daemon.ready();
    let exit = daemon.terminate();

    // then
    assert!(
        epoch > Epoch::new(0),
        "the daemon started and reached ready"
    );
    assert_eq!(exit, Some(0), "SIGTERM is a clean stop");
    let log = std::fs::read_to_string(world.tart_home().join("invocations.jsonl"))
        .expect("the fake's log");
    assert!(
        log.contains("\"vm_vanished\""),
        "the VM went between the daemon's list and its get"
    );
    assert!(world.names().is_empty(), "nothing else was made");
    let (events, _pool, _runs) = journal(&world);
    let reported: Vec<u32> = events
        .iter()
        .filter_map(|e| match e {
            HostRunEvent::RecoveryCompleted(c) => Some(c.counts.reported),
            _ => None,
        })
        .collect();
    assert_eq!(
        reported,
        [0],
        "the vanished VM is absent, not reported as an unknown mf-* VM"
    );
}

/// Runs the daemon in this process (`daemon::run_with`) beside `script`, its sessions ended
/// through `cut`, each ready report sent to `ready`.
fn in_process(
    world: &World,
    cut: &SessionCut,
    shutdown: &Shutdown,
    script: impl std::future::Future<Output = ()> + Send,
    ready: tokio::sync::mpsc::UnboundedSender<Ready>,
) -> Result<(), DaemonError> {
    let seams = Seams {
        cut: cut.clone(),
        ..Seams::default()
    };
    in_process_with(world, &seams, shutdown, script, ready)
}

/// The stack `mayflyd` runs on: its main thread's, 8 MiB by default on Linux and macOS.
const DAEMON_STACK: usize = 8 * 1024 * 1024;

/// [`in_process`] with any of the run's test seams. The daemon gets a thread with
/// [`DAEMON_STACK`]: a test's own has 2 MiB, and an unoptimised build with coverage needs about
/// that much for one poll of the whole run (1.95 MB overflowed when measured).
fn in_process_with(
    world: &World,
    seams: &Seams,
    shutdown: &Shutdown,
    script: impl std::future::Future<Output = ()> + Send,
    ready: tokio::sync::mpsc::UnboundedSender<Ready>,
) -> Result<(), DaemonError> {
    in_process_installed(world, None, seams, shutdown, script, ready)
}

/// [`in_process_with`] as the service's run, installed for `installed`.
fn in_process_installed(
    world: &World,
    installed: Option<Whereabouts>,
    seams: &Seams,
    shutdown: &Shutdown,
    script: impl std::future::Future<Output = ()> + Send,
    ready: tokio::sync::mpsc::UnboundedSender<Ready>,
) -> Result<(), DaemonError> {
    let stops = Stops {
        force: shutdown.clone(),
        graceful: Shutdown::new(),
    };
    in_process_stops(world, installed, seams, stops, script, ready)
}

/// [`in_process_installed`] with the test's own graceful stop too.
fn in_process_stops(
    world: &World,
    installed: Option<Whereabouts>,
    seams: &Seams,
    stops: Stops,
    script: impl std::future::Future<Output = ()> + Send,
    ready: tokio::sync::mpsc::UnboundedSender<Ready>,
) -> Result<(), DaemonError> {
    let options = Options {
        config: world.config(),
        tart: world.path("bin").join("tart"),
        shim_program: sibling("mayfly"),
        guest_launchers: world.launchers_place(),
        environment: child_environment(std::env::vars_os()),
        installed,
        version: "0.1.0".to_owned(),
        env: world.env.clone(),
    };
    let report = move |r: &Ready| {
        let _ = ready.send(r.clone());
    };
    // the run owns the report, so its sender is dropped when the daemon stops: a script
    // waiting for a ready line then sees the channel close at once (`next_ready` is `None`)
    // and the test reports the daemon's error instead of waiting out its bound
    let daemon = move || {
        let run = async move { run_with(options, stops, &report, seams).await };
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(async {
                let (ran, ()) = tokio::join!(run, script);
                ran
            })
    };
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("mayflyd".to_owned())
            .stack_size(DAEMON_STACK)
            .spawn_scoped(scope, daemon)
            .expect("the daemon's thread")
            .join()
            .unwrap_or_else(|panicked| std::panic::resume_unwind(panicked))
    })
}

/// The next ready report, or `None` once the daemon stopped without one.
async fn next_ready(ready: &mut tokio::sync::mpsc::UnboundedReceiver<Ready>) -> Option<Ready> {
    mayfly_testkit_shared::poll::within(BOUND, "the daemon's ready report", ready.recv())
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn should_start_a_new_run_with_a_newer_epoch_when_the_link_is_lost_after_recovery() {
    // given
    let world = World::new(true);
    assert!(world.tart(&["create", "foreign-vm"]).status.success());
    let (cut, shutdown) = (SessionCut::default(), Shutdown::new());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let seen = std::sync::Mutex::new(Vec::new());

    // when
    let script = async {
        let Some(first) = next_ready(&mut rx).await else {
            return;
        };
        cut.cut();
        let Some(second) = next_ready(&mut rx).await else {
            return;
        };
        seen.lock().expect("seen").extend([first, second]);
        shutdown.cancel();
    };
    let ran = in_process(&world, &cut, &shutdown, script, tx);

    // then
    assert!(ran.is_ok(), "{ran:?}");
    let seen = seen.into_inner().expect("seen");
    assert_eq!(seen.len(), 2);
    assert!(seen[1].epoch > seen[0].epoch, "{seen:?}");
    assert_eq!(world.names(), ["foreign-vm"]);
    let commands = world.commands();
    assert!(
        commands.iter().all(|c| c != "delete" && c != "stop"),
        "{commands:?}"
    );
    let (events, _, runs) = journal(&world);
    assert_eq!(runs, 2);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, HostRunEvent::PreviousRunEndedUnclean(p) if p.run_no == 1)),
        "the run whose link was lost is recorded unclean"
    );
}

#[test]
fn should_record_the_first_report_when_its_first_two_saves_fail() {
    // given: a store that takes none of the run's first two saves of an observation; a session's
    // first observation is its capacity report, and nothing on the host changes after it
    let world = World::new(true);
    let seams = Seams {
        unsaved: UnsavedObservations::first(2),
        ..Seams::default()
    };
    let shutdown = Shutdown::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    // when: the run recovers, which reads a listing sent after the report
    let script = async {
        let _ = next_ready(&mut rx).await;
        shutdown.cancel();
    };
    let ran = in_process_with(&world, &seams, &shutdown, script, tx);

    // then: both failed, and the report is in the journal all the same
    assert!(ran.is_ok(), "{ran:?}");
    assert_eq!(seams.unsaved.left(), 0);
    let host = std::fs::read_to_string(world.state().join("host-id")).expect("the host id");
    let stream = stream_of::<Host>(host.trim()).expect("the host's stream");
    let first_report = block_on(open_journal(&world).read_stream(&stream, None, None))
        .expect("the host's events")
        .iter()
        .find_map(
            |e| match decode_event::<HostEvent>(e).expect("a host event") {
                HostEvent::CapacityReportApplied(e) => Some(e.report_id),
                _ => None,
            },
        );
    assert_eq!(first_report, Some(1));
}

#[test]
fn should_stop_with_exit_one_when_the_link_is_lost_before_recovery_completes() {
    // given
    let world = World::new(true);
    let (cut, shutdown) = (SessionCut::default(), Shutdown::new());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    cut.cut();

    // when
    let ran = in_process(&world, &cut, &shutdown, async {}, tx);

    // then
    let error = ran.expect_err("the daemon stops");
    assert!(matches!(error, DaemonError::SessionLost), "{error}");
    assert_eq!(error.exit_code(), 1);
    let readies: Vec<Ready> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(readies.is_empty(), "no run was ready: {readies:?}");
}

/// The places the service is installed for, over `world`'s state directory and `tart_home`.
fn installed_at(world: &World, tart_home: PathBuf) -> Whereabouts {
    Whereabouts {
        state_dir: world.state(),
        tart_home,
        socket: world.state().join("mayfly.sock"),
    }
}

/// Stops the daemon when dropped.
struct StopOnDrop<'a>(&'a Shutdown);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Runs the service's daemon until its ready line, and until the history has seen a floor in
/// its `TART_HOME`.
fn served_until_noted(world: &World, installed: Whereabouts) {
    let shutdown = Shutdown::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let home = installed.tart_home.clone();
    let script = async {
        if next_ready(&mut rx).await.is_some() {
            let (user, home) = (world.path("home"), home.clone());
            tokio::task::spawn_blocking(move || {
                mayfly_testkit_shared::poll::wait_until(BOUND, "the floor in the history", || {
                    places::read(&user, effective_uid())
                        .ok()
                        .flatten()
                        .is_some_and(|history| {
                            history
                                .places
                                .iter()
                                .any(|used| used.tart_home == home && used.floor.is_some())
                        })
                });
            })
            .await
            .expect("the wait");
            shutdown.cancel();
        }
    };
    let ran = in_process_installed(
        world,
        Some(installed),
        &Seams::default(),
        &shutdown,
        script,
        tx,
    );
    assert!(ran.is_ok(), "{ran:?}");
}

/// Runs the service's daemon until `status` answers that it is ready and names no folder with
/// a base still to settle.
fn served_until_settled(world: &World, installed: Whereabouts) {
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            let _stop = StopOnDrop(&shutdown);
            mayfly_testkit_shared::poll::wait_until(BOUND, "the bases settled", || {
                let status = world.try_status();
                status["run"]["ready"] == true && status["settling_bases"].is_null()
            });
        });
        let ran = in_process_installed(
            world,
            Some(installed),
            &Seams::default(),
            &shutdown,
            async {},
            tx,
        );
        assert!(ran.is_ok(), "{ran:?}");
        watching.join().expect("the watcher");
    });
}

/// Runs the service's daemon beside a base registry that does not read, and says why it
/// refused to start.
fn why_refused(world: &World, installed: Whereabouts) -> String {
    let images = world.state().join("images");
    std::fs::create_dir_all(&images).expect("the images folder");
    std::fs::write(images.join("bases.json"), "no registry").expect("the registry");
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let ran = in_process_installed(
        world,
        Some(installed),
        &Seams::default(),
        &shutdown,
        async {},
        tx,
    );
    match ran {
        Err(error @ DaemonError::FloorMissing { .. }) => error.to_string(),
        other => format!("not refused for the floor: {other:?}"),
    }
}

/// Points the config's `tart_home` at a new folder, which this returns.
fn edit_tart_home(world: &World) -> PathBuf {
    let new = world.state().join("tart-new");
    let line = |home: &Path| format!("tart_home = \"{}\"", home.display());
    let config = std::fs::read_to_string(world.config()).expect("the config");
    let old = line(&world.tart_home());
    assert!(config.contains(&old), "{old}");
    std::fs::write(world.config(), config.replace(&old, &line(&new))).expect("the config");
    new
}

#[test]
fn should_name_the_folder_before_when_no_session_ran_in_this_one() {
    // given: the service ran in one folder; then installed for an empty one
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    let new = edit_tart_home(&world);

    // when
    let why = why_refused(&world, installed_at(&world, new));

    // then
    let old = format!(
        "`[provider] tart_home` was {}:",
        world.tart_home().display()
    );
    assert!(why.contains(&old), "{why}");
}

#[test]
fn should_not_name_an_older_folder_when_this_one_held_a_floor() {
    // given: the service ran in one folder, then one session in another, whose floor is lost
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    let new = edit_tart_home(&world);
    std::fs::create_dir(&new).expect("the new folder");
    set_mode(&new, 0o700);
    let floor = "mayfly-epoch-floor.json";
    std::fs::copy(world.tart_home().join(floor), new.join(floor)).expect("the floor copied");
    served_until_noted(&world, installed_at(&world, new.clone()));
    std::fs::remove_file(new.join(floor)).expect("the floor lost");

    // when
    let why = why_refused(&world, installed_at(&world, new));

    // then
    assert!(why.contains("This folder held a floor"), "{why}");
    assert!(!why.contains("`[provider] tart_home` was"), "{why}");
}

#[test]
fn should_keep_each_homes_bases_when_the_tart_home_is_changed_and_changed_back() {
    // given: a base recorded in the home the service ran in, then the service installed for
    // another, which has the floor
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    let images = world.state().join("images");
    let path = images.join("bases.json");
    let old = home_id_of(&world.tart_home());
    record_a_base(&world, &world.tart_home(), "quarantined");
    let new = edit_tart_home(&world);
    std::fs::create_dir(&new).expect("the new folder");
    set_mode(&new, 0o700);
    let floor = "mayfly-epoch-floor.json";
    std::fs::copy(world.tart_home().join(floor), new.join(floor)).expect("the floor copied");
    let read = |file: &Path| -> Value {
        serde_json::from_str(&std::fs::read_to_string(file).expect("a registry")).expect("reads")
    };

    // when: a session in the new home, then one back in the old
    served_until_noted(&world, installed_at(&world, new.clone()));
    let in_new = read(&path);
    let aside = images.join(format!("bases.{old}.json"));
    let set_aside = read(&aside);
    std::fs::write(
        world.config(),
        std::fs::read_to_string(world.config())
            .expect("the config")
            .replace(
                &new.display().to_string(),
                &world.tart_home().display().to_string(),
            ),
    )
    .expect("the config back");
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    let back = read(&path);

    // then
    assert_eq!(in_new["home"], home_id_of(&new).as_str());
    assert_eq!(in_new["bases"], serde_json::json!({}));
    assert_eq!(set_aside["bases"]["mfb-x"]["state"], "quarantined");
    assert_eq!(back["home"], old.as_str());
    assert_eq!(back["bases"]["mfb-x"]["state"], "quarantined");
    assert!(!aside.exists(), "{}", aside.display());
}

#[test]
fn should_settle_a_former_folders_base_when_the_tart_home_changed_while_it_was_retired() {
    // given: a base being retired recorded in the first folder, which no longer lists it, then
    // the service installed for another
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    let old = home_id_of(&world.tart_home());
    record_a_base(&world, &world.tart_home(), "retiring");
    let new = world.state().join("tart-new");
    point_at(&world, &new);
    let floor = "mayfly-epoch-floor.json";
    std::fs::copy(world.tart_home().join(floor), new.join(floor)).expect("the floor copied");

    // when
    served_until_settled(&world, installed_at(&world, new));

    // then: its record, set aside, is settled
    let aside = world.state().join(format!("images/bases.{old}.json"));
    let record: Value =
        serde_json::from_str(&std::fs::read_to_string(aside).expect("a registry")).expect("reads");
    assert_eq!(record["bases"], serde_json::json!({}));
}

/// CP-26: a `tart delete` that a killed run left at work, killed by the test itself or when dropped.
struct LateDelete(Child);

impl LateDelete {
    fn of(world: &World, base: &str) -> Self {
        let locks = world.state().join("images/locks");
        std::fs::create_dir_all(&locks).expect("the locks' folder");
        set_mode(&locks, 0o700);
        let id = home_id_of(&world.tart_home());
        let lock = std::fs::File::create(locks.join(format!("{id}.base-{base}.lock")));
        let lock = lock.expect("the lock file");
        lock.try_lock().expect("a free lock");
        std::fs::write(
            world.tart_home().join("faults.toml"),
            "[[rule]]\nid = \"late\"\ncommand = \"delete\"\ntimes = 1\naction = \"hang\"\n",
        )
        .expect("the fault");
        let child = cleared(sibling("tart"))
            .env("TART_HOME", world.tart_home())
            .args(["delete", base])
            .stdin(lock)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let late = Self(child.expect("the fake tart"));
        mayfly_testkit_shared::poll::wait_until(BOUND, "the late delete", || {
            world.commands().iter().any(|command| command == "delete")
        });
        late
    }
}

impl Drop for LateDelete {
    fn drop(&mut self) {
        let _killed = self.0.kill();
        let _reaped = self.0.wait();
    }
}

#[test]
fn should_finish_an_eviction_without_a_restart_when_its_late_delete_was_killed() {
    // given: a run killed while it retired a base, whose `tart delete` goes on
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    record_a_base(&world, &world.tart_home(), "retiring");
    let late = LateDelete::of(&world, "mfb-x");
    let recorded = || {
        let record = std::fs::read_to_string(world.state().join("images/bases.json"));
        let record: Value =
            serde_json::from_str(&record.expect("a registry")).expect("the registry reads");
        record["bases"]["mfb-x"].is_object()
    };
    let shutdown = Shutdown::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    // when: the next run is ready, and the late delete then dies without its effect
    let (ran, while_at_work) = std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            let _stop = StopOnDrop(&shutdown);
            mayfly_testkit_shared::poll::wait_until(BOUND, "the daemon's ready report", || {
                rx.try_recv().is_ok()
            });
            let while_at_work = recorded();
            drop(late);
            mayfly_testkit_shared::poll::wait_until(BOUND, "the base settled", || !recorded());
            while_at_work
        });
        let ran = in_process_installed(
            &world,
            Some(installed_at(&world, world.tart_home())),
            &Seams::default(),
            &shutdown,
            async {},
            tx,
        );
        (ran, watching.join())
    });

    // then
    assert!(ran.is_ok(), "{ran:?}");
    assert!(while_at_work.expect("the watcher"), "left alone");
}

#[test]
fn should_say_a_base_is_being_settled_when_the_former_folder_has_no_id() {
    // given: a base being retired recorded in the first folder, the service installed for
    // another, and the first folder's id gone, so nothing may be done in it
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    record_a_base(&world, &world.tart_home(), "retiring");
    let new = world.state().join("tart-new");
    point_at(&world, &new);
    let floor = "mayfly-epoch-floor.json";
    std::fs::copy(world.tart_home().join(floor), new.join(floor)).expect("the floor copied");
    std::fs::remove_file(world.tart_home().join("mayfly-home-id")).expect("the id gone");

    // when: status is asked for once it names the folder
    let installed = Some(installed_at(&world, new));
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let settling = std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            let _stop = StopOnDrop(&shutdown);
            let mut settling = Value::Null;
            mayfly_testkit_shared::poll::wait_until(BOUND, "the settling line", || {
                settling = world.try_status()["settling_bases"].clone();
                settling.is_array()
            });
            settling
        });
        let ran = in_process_installed(
            &world,
            installed,
            &Seams::default(),
            &shutdown,
            async {},
            tx,
        );
        assert!(ran.is_ok(), "{ran:?}");
        watching.join().expect("the watcher")
    });

    // then
    let old = world.tart_home().display().to_string();
    assert_eq!(settling, serde_json::json!([old]));
}

#[test]
fn should_name_the_quarantined_base_when_the_former_folder_holds_one() {
    // given: a quarantined base recorded in the first folder, then the service installed for
    // another
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    record_a_base(&world, &world.tart_home(), "quarantined");
    let new = world.state().join("tart-new");
    point_at(&world, &new);
    let floor = "mayfly-epoch-floor.json";
    std::fs::copy(world.tart_home().join(floor), new.join(floor)).expect("the floor copied");

    // when
    let installed = Some(installed_at(&world, new));
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let named = std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            let _stop = StopOnDrop(&shutdown);
            let mut named = Value::Null;
            mayfly_testkit_shared::poll::wait_until(BOUND, "the quarantined base", || {
                named = world.try_status()["quarantined_former_bases"].clone();
                named.is_array()
            });
            named
        });
        let ran = in_process_installed(
            &world,
            installed,
            &Seams::default(),
            &shutdown,
            async {},
            tx,
        );
        assert!(ran.is_ok(), "{ran:?}");
        watching.join().expect("the watcher")
    });

    // then
    let old = world.tart_home().display().to_string();
    assert_eq!(named[0]["folder"], old);
    assert!(
        named[0]["base"]
            .as_str()
            .is_some_and(|b| b.starts_with("mfb-")),
        "{named}"
    );
}

#[test]
fn should_start_in_an_empty_folder_when_another_folders_record_has_bases() {
    // given: a base being evicted recorded in the first home, then a session in a second that has
    // the floor, where recovery forgot it before homes kept their own records, then the service
    // installed for a third, empty one
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    record_a_base(&world, &world.tart_home(), "retiring");
    let second = edit_tart_home(&world);
    std::fs::create_dir(&second).expect("the second folder");
    set_mode(&second, 0o700);
    let floor = "mayfly-epoch-floor.json";
    std::fs::copy(world.tart_home().join(floor), second.join(floor)).expect("the floor copied");
    served_until_noted(&world, installed_at(&world, second.clone()));
    let third = world.state().join("tart-third");
    let config = std::fs::read_to_string(world.config()).expect("the config");
    let config = config.replace(&second.display().to_string(), &third.display().to_string());
    std::fs::write(world.config(), config).expect("the config");

    // when
    served_until_noted(&world, installed_at(&world, third.clone()));

    // then: it started, and made the folder's floor
    assert!(third.join(floor).exists());
}

#[test]
fn should_refuse_a_former_folder_without_its_floor_when_its_own_record_has_bases() {
    // given: a base recorded in the first home, a session in a second that has the floor, then
    // the first home's floor lost and the service installed for it again
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    record_a_base(&world, &world.tart_home(), "ready");
    let second = edit_tart_home(&world);
    std::fs::create_dir(&second).expect("the second folder");
    set_mode(&second, 0o700);
    let floor = "mayfly-epoch-floor.json";
    std::fs::copy(world.tart_home().join(floor), second.join(floor)).expect("the floor copied");
    served_until_noted(&world, installed_at(&world, second.clone()));
    std::fs::remove_file(world.tart_home().join(floor)).expect("the floor lost");
    let config = std::fs::read_to_string(world.config()).expect("the config");
    let config = config.replace(
        &second.display().to_string(),
        &world.tart_home().display().to_string(),
    );
    std::fs::write(world.config(), config).expect("the config back");
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    // when
    let ran = in_process_installed(
        &world,
        Some(installed_at(&world, world.tart_home())),
        &Seams::default(),
        &shutdown,
        async {},
        tx,
    );

    // then
    let why = ran.expect_err("a refusal").to_string();
    assert!(why.contains("1 recorded base(s)"), "{why}");
}

#[test]
fn should_hold_the_images_when_the_registry_cannot_be_switched() {
    // given: the service ran in one folder, then in a second; the working record names the
    // first, and the one set aside for the second is damaged
    let world = World::new(true);
    let new = ran_in_two_folders(&world);
    record_a_base(&world, &world.tart_home(), "ready");
    let images = world.state().join("images");
    let path = images.join("bases.json");
    let id = home_id_of(&new);
    let other = std::fs::read_to_string(&path).expect("the registry");
    let aside = images.join(format!("bases.{id}.json"));
    std::fs::write(&aside, "no registry").expect("the damaged record");
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    // when
    let (ran, seen) = std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            let _stop = StopOnDrop(&shutdown);
            let mut failing = Value::Null;
            mayfly_testkit_shared::poll::wait_until(BOUND, "the image listing named", || {
                failing = world.try_status()["hosts"][0]["failing_listing"].clone();
                !failing.is_null()
            });
            failing
        });
        let ran = in_process_installed(
            &world,
            Some(installed_at(&world, new.clone())),
            &Seams::default(),
            &shutdown,
            async {},
            tx,
        );
        (ran, watching.join())
    });

    // then: it runs, lists no image and writes over neither record
    assert!(ran.is_ok(), "{ran:?}");
    let failing = seen.expect("the watcher");
    assert_eq!(failing["listing"], "images", "{failing}");
    assert_eq!(std::fs::read_to_string(&path).expect("unchanged"), other);
    assert_eq!(
        std::fs::read_to_string(&aside).expect("unchanged"),
        "no registry"
    );
}

/// The id the service gave the Tart folder at `home`.
fn home_id_of(home: &Path) -> String {
    let id = std::fs::read_to_string(home.join(places::HOME_ID_FILE)).expect("the id");
    id.trim_end().to_owned()
}

/// Writes the base registry as `home`'s, with one base in `state`.
fn record_a_base(world: &World, home: &Path, state: &str) {
    let images = world.state().join("images");
    std::fs::create_dir_all(&images).expect("the images folder");
    set_mode(&images, 0o700);
    let base = serde_json::json!({
        "base_id": "00".repeat(16),
        "deployment_id": "deployment",
        "source_ref": "registry.example/a",
        "source_digest": format!("sha256:{}", "a".repeat(64)),
        "tart_version": "2.41.1",
        "runner_version": "2.330.0",
        "runner_sha256": "5a".repeat(32),
        "build_recipe_version": 2,
        "state": state,
        "signature": { "policy": "digest_only", "result": "not_checked" },
    });
    let registry =
        serde_json::json!({ "v": 1, "home": home_id_of(home), "bases": { "mfb-x": base } });
    std::fs::write(images.join("bases.json"), registry.to_string()).expect("the registry");
}

#[test]
fn should_start_at_the_noted_floor_when_the_floor_file_is_behind_it() {
    // given: the service ran one session, and its records hold a later floor than the file does,
    // as after the file was restored from a backup
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    let path = places::history_path(&world.path("home"));
    let text = std::fs::read_to_string(&path).expect("the history");
    let mut history: Value = serde_json::from_str(&text).expect("the history reads");
    for used in history["places"].as_array_mut().expect("the places") {
        used["floor"] = serde_json::json!(7);
    }
    std::fs::write(&path, history.to_string()).expect("the later floor");
    let shutdown = Shutdown::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    // when
    let (ran, seen) = std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            let _stop = StopOnDrop(&shutdown);
            let mut first = None;
            mayfly_testkit_shared::poll::wait_until(BOUND, "the daemon's ready report", || {
                first = rx.try_recv().ok();
                first.is_some()
            });
            (first, world.status()["run"]["safe_mode_detail"].clone())
        });
        let ran = in_process_installed(
            &world,
            Some(installed_at(&world, world.tart_home())),
            &Seams::default(),
            &shutdown,
            async {},
            tx,
        );
        (ran, watching.join())
    });

    // then: the journal is behind the floor, so the run changes nothing (I17), and says why
    assert!(ran.is_ok(), "{ran:?}");
    let (first, detail) = seen.expect("the watcher");
    let first = first.expect("a ready report");
    assert_eq!(
        (first.epoch, first.mode),
        (Epoch::new(8), mayfly_protocol::Mode::Safe)
    );
    let detail = detail.as_str().unwrap_or_default();
    for said in [
        world.state().display().to_string(),
        world.tart_home().display().to_string(),
        "was probably put back".to_owned(),
        "no command that ends it".to_owned(),
    ] {
        assert!(detail.contains(&said), "{said}: {detail}");
    }
}

/// A base record set aside for a folder no history lists, and no record in use; its path.
fn record_of_a_forgotten_folder(world: &World) -> PathBuf {
    record_a_base(world, &world.tart_home(), "ready");
    let images = world.state().join("images");
    let forgotten = "0".repeat(32);
    let registry = std::fs::read_to_string(images.join("bases.json"))
        .expect("the registry")
        .replace(&home_id_of(&world.tart_home()), &forgotten);
    let record = images.join(format!("bases.{forgotten}.json"));
    std::fs::write(&record, registry).expect("the record");
    set_mode(&record, 0o600);
    std::fs::remove_file(images.join("bases.json")).expect("the record in use gone");
    record
}

/// Points the config's `tart_home` at `home`, made if it is not there.
fn point_at(world: &World, home: &Path) {
    if !home.exists() {
        std::fs::create_dir(home).expect("the folder");
        set_mode(home, 0o700);
    }
    let config = std::fs::read_to_string(world.config()).expect("the config");
    let line = |line: &str| {
        if line.starts_with("tart_home = ") {
            format!("tart_home = \"{}\"", home.display())
        } else {
            line.to_owned()
        }
    };
    let config: Vec<String> = config.lines().map(line).collect();
    std::fs::write(world.config(), config.join("\n") + "\n").expect("the config");
}

/// Runs `mayflyd` until `status` names at least `folders` Tart folders that are wrong, and with
/// none until it says the run is ready. Gives what it names.
fn folder_problems(world: &World, installed: Option<Whereabouts>, folders: usize) -> Value {
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (ran, seen) = std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            let _stop = StopOnDrop(&shutdown);
            let mut problems = Value::Null;
            mayfly_testkit_shared::poll::wait_until(BOUND, "the folder problems", || {
                let status = world.try_status();
                // a folder that is away keeps the run from ever being ready; none wrong is told
                // only once it is
                let answered = status["run"].is_object();
                if !answered || (folders == 0 && status["run"]["ready"] != Value::Bool(true)) {
                    return false;
                }
                // absent when nothing is wrong
                problems = match &status["tart_folders"] {
                    Value::Null => serde_json::json!([]),
                    listed => listed.clone(),
                };
                problems.as_array().is_some_and(|all| all.len() >= folders)
            });
            problems
        });
        let ran =
            in_process_installed(world, installed, &Seams::default(), &shutdown, async {}, tx);
        (ran, watching.join())
    });
    assert!(ran.is_ok(), "{ran:?}");
    seen.expect("the watcher")
}

/// The folder at `home` is moved away, as an unmounted disk is.
fn away(home: &Path) {
    std::fs::rename(home, home.with_extension("away")).expect("the folder goes away");
}

#[test]
fn should_list_every_folder_when_terminal_runs_used_three() {
    // given: mayflyd run by hand in three folders, one after the other
    let world = World::new(true);
    first_ready(&world, None);
    let second = world.state().join("tart-second");
    point_at(&world, &second);
    first_ready(&world, None);
    point_at(&world, &world.state().join("tart-third"));
    first_ready(&world, None);
    let first = world.tart_home();

    // when: the two it left are away
    away(&first);
    away(&second);
    let problems = folder_problems(&world, None, 2).to_string();

    // then: both are listed, so nothing in them is read as gone
    for folder in [first, second] {
        assert!(
            problems.contains(&folder.display().to_string()),
            "{problems}"
        );
    }
}

#[test]
fn should_keep_a_terminal_runs_folder_listed_when_the_service_goes_back_from_it() {
    // given: the service ran in one folder, then mayflyd by hand in another, and the config is
    // set back
    let world = World::new(true);
    let first = world.tart_home();
    served_until_noted(&world, installed_at(&world, first.clone()));
    let by_hand = world.state().join("tart-new");
    point_at(&world, &by_hand);
    first_ready(&world, None);
    point_at(&world, &first);

    // when: the folder used by hand is away
    away(&by_hand);
    let problems = folder_problems(&world, Some(installed_at(&world, first)), 1).to_string();

    // then
    assert!(
        problems.contains(&by_hand.display().to_string()),
        "{problems}"
    );
}

#[test]
fn should_end_before_making_anything_when_a_terminal_run_cannot_note_its_home() {
    // given: the history of places cannot be written, for a reason that may end by itself
    let world = World::new(true);
    let history = places::history_path(&world.path("home"));
    std::fs::create_dir_all(history.with_extension("mayfly-new")).expect("in the way");
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    // when
    let ran = in_process_installed(&world, None, &Seams::default(), &shutdown, async {}, tx);

    // then: it ends, with no session entered and nothing noted
    assert!(matches!(ran, Err(DaemonError::History(_))), "{ran:?}");
    assert!(!world.tart_home().join("mayfly-epoch-floor.json").exists());
    assert!(!mark_of(&world).exists());
    assert!(!history.exists());
}

#[test]
fn should_start_jobs_again_when_a_forgotten_folder_was_started_in_once() {
    // given: a record set aside for a folder no history lists
    let world = World::new(true);
    let first = world.tart_home();
    served_until_noted(&world, installed_at(&world, first.clone()));
    record_of_a_forgotten_folder(&world);
    let forgotten = world.state().join("tart-forgotten");
    point_at(&world, &forgotten);
    let id = forgotten.join(places::HOME_ID_FILE);
    std::fs::write(&id, format!("{}\n", "0".repeat(32))).expect("its id");
    set_mode(&id, 0o600);
    // a folder a run used holds that run's floor
    write_floor(&forgotten.join("mayfly-epoch-floor.json"), 1);

    // when: one start there, and the config set back
    served_until_noted(&world, installed_at(&world, forgotten));
    point_at(&world, &first);
    let ready = first_ready(&world, Some(installed_at(&world, first)));
    let problems = folder_problems(&world, None, 0);

    // then
    assert_eq!(ready.mode, mayfly_protocol::Mode::Normal);
    assert_eq!(problems, serde_json::json!([]), "{problems}");
}

/// The floor file at `path`, holding `epoch`.
fn write_floor(path: &Path, epoch: u64) {
    let floor = serde_json::json!({ "v": 1, "epoch": epoch });
    std::fs::write(path, floor.to_string()).expect("a floor");
}

/// The mark in the state directory.
fn mark_of(world: &World) -> PathBuf {
    world.state().join("images").join("epoch-floor.json")
}

/// The epoch in the floor file at `path`.
fn floor_in(path: &Path) -> u64 {
    let text = std::fs::read_to_string(path).expect("a floor file");
    let floor: Value = serde_json::from_str(&text).expect("a floor");
    floor["epoch"].as_u64().expect("an epoch")
}

/// Runs `mayflyd`, as the service when `installed` names its places, up to its ready report,
/// which this returns.
fn first_ready(world: &World, installed: Option<Whereabouts>) -> Ready {
    let shutdown = Shutdown::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut first = None;
    let script = async {
        first = next_ready(&mut rx).await;
        shutdown.cancel();
    };
    let ran = in_process_installed(world, installed, &Seams::default(), &shutdown, script, tx);
    assert!(ran.is_ok(), "{ran:?}");
    first.expect("a ready report")
}

/// OPS-01C: a terminal run notes nothing in the history, and its sessions are recorded all the
/// same, so their numbers are not minted again.
#[test]
fn should_stay_in_safe_mode_when_the_journal_is_behind_the_mark() {
    // given: a terminal run, then a mark later than the journal and the Tart folder's file, as
    // after both were restored from a backup
    let world = World::new(true);
    let entered = first_ready(&world, None).epoch.get();
    let raised = floor_in(&mark_of(&world));
    write_floor(&mark_of(&world), 7);

    // when
    let next = first_ready(&world, None);

    // then
    assert_eq!(raised, entered);
    assert_eq!(
        (next.epoch, next.mode),
        (Epoch::new(8), mayfly_protocol::Mode::Safe)
    );
}

#[test]
fn should_enter_no_session_when_the_mark_cannot_be_written() {
    // given: the folder the mark is written through first is taken
    let world = World::new(true);
    first_ready(&world, None);
    let before = floor_in(&mark_of(&world));
    let taken = world
        .state()
        .join("images")
        .join(format!("epoch-floor.json.tmp-{}", std::process::id()));
    std::fs::create_dir(&taken).expect("in the way");
    let shutdown = Shutdown::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    // when
    let ran = in_process_installed(&world, None, &Seams::default(), &shutdown, async {}, tx);

    // then: the run ended, though the Tart folder's file took the floor
    assert!(matches!(ran, Err(DaemonError::Session(_))), "{ran:?}");
    assert!(rx.try_recv().is_err());
    assert_eq!(floor_in(&mark_of(&world)), before);
    let file = world.tart_home().join("mayfly-epoch-floor.json");
    assert_eq!(floor_in(&file), before + 1);
}

#[test]
fn should_start_at_the_noted_floor_when_mayflyd_is_run_from_a_terminal() {
    // given: the service ran one session, and its records hold a later floor than any file
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    let path = places::history_path(&world.path("home"));
    let text = std::fs::read_to_string(&path).expect("the history");
    let mut history: Value = serde_json::from_str(&text).expect("the history reads");
    for used in history["places"].as_array_mut().expect("the places") {
        used["floor"] = serde_json::json!(7);
    }
    std::fs::write(&path, history.to_string()).expect("the later floor");
    let noted = std::fs::read_to_string(&path).expect("the history");

    // when
    let ready = first_ready(&world, None);

    // then: above it, and the history's floor raised to the session's, nothing else
    assert_eq!(
        (ready.epoch, ready.mode),
        (Epoch::new(8), mayfly_protocol::Mode::Safe)
    );
    let now = std::fs::read_to_string(&path).expect("the history");
    let mut raised: Value = serde_json::from_str(&noted).expect("the history reads");
    for used in raised["places"].as_array_mut().expect("the places") {
        used["floor"] = serde_json::json!(8);
    }
    assert_eq!(
        serde_json::from_str::<Value>(&now).expect("the history reads"),
        raised
    );
}

#[test]
fn should_refuse_a_folder_that_held_a_floor_when_it_is_empty_and_lost_its_floor() {
    // given: a session, and nothing of mayfly's left in the folder but the history's memory
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    std::fs::remove_file(world.tart_home().join("mayfly-epoch-floor.json")).expect("lost");
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    // when
    let ran = in_process_installed(
        &world,
        Some(installed_at(&world, world.tart_home())),
        &Seams::default(),
        &shutdown,
        async {},
        tx,
    );

    // then
    let why = ran.expect_err("a refusal").to_string();
    assert!(why.contains("earlier floor in this folder"), "{why}");
    assert!(why.contains("name another, empty folder"), "{why}");
}

#[test]
fn should_refuse_an_empty_folder_when_the_history_is_lost_and_another_folder_has_bases() {
    // given: a base record of another folder, set aside or still the one in use, the history
    // gone, and the config on a new one
    for (in_use, evidence) in [
        (false, "another Tart folder's bases"),
        (true, "1 recorded base(s)"),
    ] {
        let world = World::new(true);
        served_until_noted(&world, installed_at(&world, world.tart_home()));
        if in_use {
            record_a_base(&world, &world.tart_home(), "ready");
        } else {
            record_of_a_forgotten_folder(&world);
        }
        std::fs::remove_file(places::history_path(&world.path("home"))).expect("the history lost");
        let new = edit_tart_home(&world);
        std::fs::create_dir(&new).expect("the new folder");
        set_mode(&new, 0o700);
        let id = new.join(places::HOME_ID_FILE);
        std::fs::write(&id, format!("{}\n", "1".repeat(32))).expect("its id");
        set_mode(&id, 0o600);
        let shutdown = Shutdown::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        // when
        let ran = in_process_installed(
            &world,
            Some(installed_at(&world, new)),
            &Seams::default(),
            &shutdown,
            // one that starts after all is stopped, so that the test fails and does not hang
            async {
                if next_ready(&mut rx).await.is_some() {
                    shutdown.cancel();
                }
            },
            tx,
        );

        // then
        let why = ran.expect_err("a refusal").to_string();
        assert!(why.contains(evidence), "{why}");
        assert!(why.contains("put the old value back"), "{why}");
    }
}

#[test]
fn should_start_no_job_when_a_record_is_of_a_folder_the_history_forgot() {
    // given: a record set aside for a folder no history lists
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    let record = record_of_a_forgotten_folder(&world);
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    // when
    let (ran, seen) = std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            let _stop = StopOnDrop(&shutdown);
            let mut problem = Value::Null;
            mayfly_testkit_shared::poll::wait_until(BOUND, "the folder problem", || {
                problem = world.try_status()["tart_folders"][0].clone();
                !problem.is_null()
            });
            problem
        });
        let ran = in_process_installed(
            &world,
            Some(installed_at(&world, world.tart_home())),
            &Seams::default(),
            &shutdown,
            async {},
            tx,
        );
        (ran, watching.join())
    });

    // then
    assert!(ran.is_ok(), "{ran:?}");
    let problem = seen.expect("the watcher");
    assert_eq!(problem["blocks"], true, "{problem}");
    let said = problem["message"].as_str().unwrap_or_default();
    assert!(said.contains(&record.display().to_string()), "{said}");
    assert!(said.contains("no new job starts"), "{said}");
}

#[test]
fn should_start_no_job_when_a_forgotten_folders_record_is_empty() {
    // given: a record with no base, set aside for a folder no history lists
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    let record = record_of_a_forgotten_folder(&world);
    let mut registry: Value =
        serde_json::from_str(&std::fs::read_to_string(&record).expect("the record"))
            .expect("a registry");
    registry["bases"] = serde_json::json!({});
    std::fs::write(&record, registry.to_string()).expect("no base");

    // when
    let installed = installed_at(&world, world.tart_home());
    let problems = folder_problems(&world, Some(installed), 1);

    // then
    assert_eq!(problems[0]["blocks"], true, "{problems}");
    let said = problems[0]["message"].as_str().unwrap_or_default();
    assert!(said.contains(&record.display().to_string()), "{said}");
}

/// The service ran in the first folder, then in a second, which lists the first from then on.
fn ran_in_two_folders(world: &World) -> PathBuf {
    served_until_noted(world, installed_at(world, world.tart_home()));
    let new = edit_tart_home(world);
    std::fs::create_dir(&new).expect("the new folder");
    set_mode(&new, 0o700);
    served_until_noted(world, installed_at(world, new.clone()));
    new
}

#[test]
fn should_start_in_safe_mode_when_a_former_folder_is_ahead() {
    // given: the former folder's floor is later than all else, as after another state directory
    // ran there
    let world = World::new(true);
    let new = ran_in_two_folders(&world);
    write_floor(&world.tart_home().join("mayfly-epoch-floor.json"), 50);

    // when
    let ready = first_ready(&world, Some(installed_at(&world, new)));

    // then
    assert_eq!(
        (ready.epoch, ready.mode),
        (Epoch::new(51), mayfly_protocol::Mode::Safe)
    );
}

#[test]
fn should_end_the_session_when_a_former_folder_comes_back_ahead_of_it() {
    // given: a run that lists a former folder, which reads and is not ahead
    let world = World::new(true);
    let new = ran_in_two_folders(&world);
    let shutdown = Shutdown::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let former = world.tart_home().join("mayfly-epoch-floor.json");

    // when: the former folder's floor turns out to be later than the session
    let (ran, seen) = std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            let _stop = StopOnDrop(&shutdown);
            mayfly_testkit_shared::poll::wait_until(BOUND, "the daemon's ready report", || {
                rx.try_recv().is_ok()
            });
            write_floor(&former, 50);
            let mut detail = Value::Null;
            // the safe mode is told before the data plane has raised its floor: `ready` promises
            // the session is entered, and with it the floor
            mayfly_testkit_shared::poll::wait_until(BOUND, "safe mode, ready", || {
                let run = world.try_status()["run"].clone();
                detail = run["safe_mode_detail"].clone();
                !detail.is_null() && run["ready"] == Value::Bool(true)
            });
            (detail, floor_in(&new.join("mayfly-epoch-floor.json")))
        });
        let ran = in_process_installed(
            &world,
            Some(installed_at(&world, new.clone())),
            &Seams::default(),
            &shutdown,
            async {},
            tx,
        );
        (ran, watching.join())
    });

    // then: a later session, above that floor, changes nothing
    assert!(ran.is_ok(), "{ran:?}");
    let (_, entered) = seen.expect("the watcher");
    assert_eq!(entered, 51);
}

#[test]
fn should_start_as_before_when_the_records_of_an_earlier_build_hold_no_floor() {
    // given: a journal of one session, and records as a build that never saw its floor left them
    let world = World::new(true);
    served_until_noted(&world, installed_at(&world, world.tart_home()));
    let path = places::history_path(&world.path("home"));
    let text = std::fs::read_to_string(&path).expect("the history");
    let mut history: Value = serde_json::from_str(&text).expect("the history reads");
    for used in history["places"].as_array_mut().expect("the places") {
        used.as_object_mut().expect("an entry").remove("floor");
    }
    std::fs::write(&path, history.to_string()).expect("the earlier records");
    let shutdown = Shutdown::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut first = None;

    // when
    let script = async {
        first = next_ready(&mut rx).await;
        shutdown.cancel();
    };
    let ran = in_process_installed(
        &world,
        Some(installed_at(&world, world.tart_home())),
        &Seams::default(),
        &shutdown,
        script,
        tx,
    );

    // then
    assert!(ran.is_ok(), "{ran:?}");
    let first = first.expect("a ready report");
    assert_eq!(
        (first.epoch, first.mode),
        (Epoch::new(2), mayfly_protocol::Mode::Normal)
    );
}

#[test]
fn should_serve_the_configured_socket_when_only_the_socket_differs_from_the_installed_one() {
    // given: the service's run, installed for these places and another socket
    let world = World::with_default_places();
    let installed = Whereabouts {
        state_dir: world.state(),
        tart_home: world.tart_home(),
        socket: world.path("installed.sock"),
    };
    let (cut, shutdown) = (SessionCut::default(), Shutdown::new());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let seams = Seams {
        cut,
        ..Seams::default()
    };
    let mut answered = false;

    // when
    let script = async {
        if next_ready(&mut rx).await.is_some() {
            answered =
                std::os::unix::net::UnixStream::connect(world.state().join("mayfly.sock")).is_ok();
            shutdown.cancel();
        }
    };
    let ran = in_process_installed(&world, Some(installed), &seams, &shutdown, script, tx);

    // then
    assert!(ran.is_ok(), "{ran:?}");
    assert!(answered);
    assert!(!world.path("installed.sock").exists());
    // and the service's run notes the places it used, by the home's own id
    let history = places::read(&world.path("home"), effective_uid())
        .expect("a history that reads")
        .expect("a history");
    let used = history.places.last().expect("an entry");
    assert_eq!(used.tart_home, world.tart_home());
    assert_eq!(used.socket, world.state().join("mayfly.sock"));
    assert!(used.host_id.is_some() && used.home.is_some());
}

#[test]
fn should_start_no_data_plane_when_the_history_cannot_be_trusted() {
    // given: the service's run, with a history that does not read
    let world = World::with_default_places();
    let installed = Whereabouts {
        state_dir: world.state(),
        tart_home: world.tart_home(),
        socket: world.state().join("mayfly.sock"),
    };
    let history = places::history_path(&world.path("home"));
    std::fs::create_dir_all(history.parent().expect("a folder")).expect("its folder");
    std::fs::write(&history, "{").expect("a history");
    let shutdown = Shutdown::new();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

    // when
    let ran = in_process_installed(
        &world,
        Some(installed),
        &Seams::default(),
        &shutdown,
        async {},
        tx,
    );

    // then: refused before `tart` is run at all
    assert!(matches!(ran, Err(DaemonError::History(_))), "{ran:?}");
    assert!(!world.tart_home().join("invocations.jsonl").exists());
}

#[test]
fn should_create_the_platform_places_private_when_the_config_names_none() {
    // given
    let world = World::with_default_places();
    let (cut, shutdown) = (SessionCut::default(), Shutdown::new());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    // when
    let script = async {
        if next_ready(&mut rx).await.is_some() {
            shutdown.cancel();
        }
    };
    let ran = in_process(&world, &cut, &shutdown, script, tx);

    // then
    assert!(ran.is_ok(), "{ran:?}");
    let mode = |path: PathBuf| {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(&path)
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
            .permissions()
            .mode()
            & 0o777
    };
    assert!(
        world.state().starts_with(world.path("home")),
        "{:?}",
        world.places
    );
    assert_eq!(mode(world.state()), 0o700);
    assert_eq!(mode(world.tart_home()), 0o700);
    assert!(world.state().join("journal.db").is_file());
    assert!(
        matches!(FloorFile::in_home(&world.tart_home()).stored(), Ok(Some(_))),
        "the floor is in the default TART_HOME"
    );
}

#[test]
fn should_refuse_before_writing_when_an_ancestor_is_open_to_others() {
    // given
    use std::os::unix::fs::PermissionsExt as _;
    let world = World::new(true);
    let open = world.path("open");
    std::fs::create_dir(&open).expect("a directory");
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).expect("0777");
    let config = std::fs::read_to_string(world.config()).expect("the config");
    let moved = config.replace(
        &world.state().display().to_string(),
        &open.join("state").display().to_string(),
    );
    assert_ne!(config, moved);
    std::fs::write(world.config(), moved).expect("the moved config");

    // when
    let started = world
        .mayflyd(&["--config", &world.config().display().to_string()])
        .output()
        .expect("mayflyd");

    // then
    assert_eq!(started.status.code(), Some(73));
    let report = String::from_utf8_lossy(&started.stderr);
    assert!(report.contains("chmod go-w"), "{report}");
    assert_eq!(
        std::fs::read_dir(&open).expect("open").count(),
        0,
        "nothing was created or written below the open directory"
    );
}

#[test]
fn should_serve_metrics_on_loopback_and_show_them_in_status_when_configured() {
    // given: `[metrics] listen` on a loopback address, its port the kernel's choice
    let world = World::new(true);
    let text = std::fs::read_to_string(world.config()).expect("the config");
    std::fs::write(
        world.config(),
        format!("{text}\n[metrics]\nlisten = \"127.0.0.1:0\"\n"),
    )
    .expect("the config");

    // when: the status read once the ready line is out names the endpoint, and one scrape
    let daemon = world.start();
    daemon.ready();
    let status = world.status();
    let address: std::net::SocketAddr = status["metrics"]
        .as_str()
        .unwrap_or_else(|| panic!("no metrics address in {status}"))
        .parse()
        .expect("an address");
    let answer = {
        use std::io::{Read as _, Write as _};
        let mut stream = std::net::TcpStream::connect(address).expect("connect");
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("ask");
        let mut answer = String::new();
        stream.read_to_string(&mut answer).expect("the answer");
        answer
    };
    let code = daemon.terminate();

    // then: served on loopback, the run's epoch and exactly one effective mode in it
    assert_eq!(code, Some(0));
    assert!(address.ip().is_loopback(), "{address}");
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    let epoch = format!("mayfly_epoch {}\n", status["run"]["epoch"]);
    assert!(answer.contains(&epoch), "{epoch} in {answer}");
    let modes: Vec<&str> = answer
        .lines()
        .filter(|line| line.starts_with("mayfly_mode{") && line.ends_with(" 1"))
        .collect();
    assert_eq!(modes.len(), 1, "{answer}");
}

#[test]
fn should_refuse_to_start_and_write_nothing_when_the_metrics_port_is_taken() {
    // given: `[metrics] listen` names a loopback port another process already holds
    let world = World::new(true);
    let squatter = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a loopback port");
    let taken = squatter.local_addr().expect("its address");
    let text = std::fs::read_to_string(world.config()).expect("the config");
    std::fs::write(
        world.config(),
        format!("{text}\n[metrics]\nlisten = \"{taken}\"\n"),
    )
    .expect("the config");

    // when
    let code = world
        .start()
        .exit_code("mayflyd to refuse the start on the taken port");

    // then: exit 73 naming the setting, before the journal, the host id, the operator socket
    // or the floor exist (ADR 0092 decision 2)
    assert_eq!(code, Some(73));
    let report = std::fs::read_to_string(world.log()).expect("the daemon's log");
    assert!(report.contains("[metrics] listen"), "{report}");
    assert!(!world.state().join("journal.db").exists(), "no journal");
    assert!(!world.state().join("host-id").exists(), "no host id");
    assert!(
        !world.state().join(paths::SOCKET).exists(),
        "no operator socket"
    );
    assert_eq!(
        FloorFile::in_home(&world.tart_home()).stored(),
        Ok(None),
        "no floor"
    );
    drop(squatter);
}

#[test]
fn should_start_and_report_each_sizing_source_when_no_sizing_key_is_configured() {
    // given: the world's config without any `[host]` sizing key
    let world = World::new(true);
    let text = std::fs::read_to_string(world.config()).expect("the config");
    let without_sizing = text.replace(
        "[host]\nvm_slots = 2\nmacos_guests = 0\nimage_disk_gib = 50\nclone_disk_gib = 60\n",
        "",
    );
    assert_ne!(text, without_sizing, "the sizing keys were removed");
    std::fs::write(world.config(), without_sizing).expect("the config");

    // when: the status read once the ready line is out (RT-03 took the start-up report over
    // from stderr, RT-06's note)
    let daemon = world.start();
    daemon.ready();
    let status = world.status();
    let code = daemon.terminate();

    // then: it starts, and the status names every value's source
    assert_eq!(code, Some(0));
    let sizing: Vec<String> = status["sizing"]
        .as_array()
        .expect("the sizing")
        .iter()
        .map(|v| {
            format!(
                "{}={} source={}",
                v["key"].as_str().unwrap_or_default(),
                v["value"].as_str().unwrap_or_default(),
                v["source"].as_str().unwrap_or_default()
            )
        })
        .collect();
    for line in [
        "macos_guests=2 source=apple_limit",
        "reserve_cpus=2 source=default",
        "image_disk_gib=per_image source=manifest",
        "clone_disk_gib=per_image source=manifest",
    ] {
        assert!(sizing.iter().any(|l| l == line), "{line} in {sizing:?}");
    }
    assert!(
        sizing
            .iter()
            .any(|l| l.starts_with("vm_slots=") && l.ends_with("source=measured")),
        "{sizing:?}"
    );
    assert_eq!(status["run"]["ready"], Value::Bool(true));
}

/// The terms of pool `lin` that host `host` applied, in order, as `(revision, open)`.
fn applied_terms(journal: &SqliteJournal, host: &str) -> Vec<(u64, bool)> {
    let stream = stream_of::<Host>(host).expect("the host's stream");
    block_on(journal.read_stream(&stream, None, None))
        .expect("the host's events")
        .iter()
        .filter_map(
            |e| match decode_event::<HostEvent>(e).expect("a host event") {
                HostEvent::PoolTermsApplied(t) if t.pool.as_str() == POOL => {
                    Some((t.revision, t.open))
                }
                _ => None,
            },
        )
        .collect()
}

#[test]
fn should_apply_the_pools_terms_to_its_host_when_the_pool_is_pinned() {
    // given: a run pins the pool from its manifest (OPS-02) before its ready line; the image is
    // on no registry, so the placement fails at once and no pull happens (a real
    // materialisation under mayflyd is VER-09's). The pin precedes the run's first terms pass,
    // so the closed terms of an unpinned pool are never applied here: that is
    // `mayfly-control`'s `tests/store/terms.rs`.
    let world = World::new(true);
    let first = world.start();
    first.ready();
    assert_eq!(first.terminate(), Some(0));
    let host = std::fs::read_to_string(world.state().join("host-id")).expect("the host id");
    let host = host.trim_end().to_owned();
    let (_, pool, _) = journal(&world);
    let before = applied_terms(&open_journal(&world), &host);
    let pinned = terms(&pool).expect("the pool's terms");

    // when: the next run moves the pin to another image (a terms bump)
    world.write_manifest(&format!("{REPOSITORY}@{}", digest('b')));
    let second = world.start();
    second.ready();
    let exit = second.terminate();

    // then: open at the pinned pool's terms revision after each run's ready line
    assert_eq!(exit, Some(0));
    let (_, pool, _) = journal(&world);
    let after = applied_terms(&open_journal(&world), &host);
    let repinned = terms(&pool).expect("the pool's terms");
    assert!(
        pinned.open && repinned.open,
        "a configured, active, pinned pool is open"
    );
    assert!(
        repinned.revision > pinned.revision,
        "the repin bumped the terms"
    );
    assert!(
        before.iter().all(|(_, open)| *open),
        "the pin precedes the first terms pass, so no closed terms were applied: {before:?}"
    );
    assert_eq!(before.last(), Some(&(pinned.revision, true)), "{before:?}");
    assert_eq!(after.last(), Some(&(repinned.revision, true)), "{after:?}");
    assert_eq!(after.first(), before.first(), "{after:?}");
}

fn open_journal(world: &World) -> SqliteJournal {
    SqliteJournal::open(
        &world.state().join("journal.db"),
        SqliteOptions::new(Millis::new(1)),
    )
    .expect("the journal")
}

/// An image stream's events with their ids.
type ImageEvents = Vec<(EventId, ImageEvent)>;

/// Every `ImagePinned` of the pool as (digest, previous, verified_ref).
type Pins = Vec<(ImageDigest, Option<ImageDigest>, EventId)>;

/// The events of `digest`'s image stream and the pool's pins, read from the journal once the
/// daemon exited.
fn catalog(world: &World, digest: &ImageDigest) -> (ImageEvents, Pins) {
    let journal = SqliteJournal::open(
        &world.state().join("journal.db"),
        SqliteOptions::new(Millis::new(1)),
    )
    .expect("the journal");
    let image = stream_of::<Image>(image_instance(digest)).expect("the image's stream");
    let images = block_on(journal.read_stream(&image, None, None))
        .expect("the image's events")
        .iter()
        .map(|e| {
            (
                e.event_id,
                decode_event::<ImageEvent>(e).expect("an image event"),
            )
        })
        .collect();
    let pool = stream_of::<Pool>(POOL).expect("the pool's stream");
    let pins = block_on(journal.read_stream(&pool, None, None))
        .expect("the pool's events")
        .iter()
        .filter_map(
            |e| match decode_event::<PoolEvent>(e).expect("a pool event") {
                PoolEvent::ImagePinned(p) => Some((p.digest, p.previous, p.verified_ref)),
                _ => None,
            },
        )
        .collect();
    (images, pins)
}

fn verified_id(events: &[(EventId, ImageEvent)]) -> EventId {
    events
        .iter()
        .find_map(|(id, e)| matches!(e, ImageEvent::ImageVerified(_)).then_some(*id))
        .expect("the image is verified")
}

#[test]
fn should_pin_each_pool_to_its_manifest_image_when_the_daemon_starts() {
    // given
    let world = World::new(true);
    let (a, b) = (
        ImageDigest::new(&digest('a')).expect("a digest"),
        ImageDigest::new(&digest('b')).expect("a digest"),
    );

    // when: a start with the manifest of image a, then one with image b, then one more with b
    let first = world.start();
    first.ready();
    assert_eq!(first.terminate(), Some(0));
    world.write_manifest(&format!("{REPOSITORY}@{b}"));
    let second = world.start();
    second.ready();
    assert_eq!(second.terminate(), Some(0));
    let (image_b_then, pins_then) = catalog(&world, &b);
    let third = world.start();
    third.ready();
    assert_eq!(third.terminate(), Some(0));

    // then: each image registered from its manifest and verified, the pool pinned to a, then
    // moved to b, each pin naming its image's verification
    let (image_a, pins) = catalog(&world, &a);
    let (image_b, _) = catalog(&world, &b);
    let registered: Vec<&ImageManifest> = image_a
        .iter()
        .filter_map(|(_, e)| match e {
            ImageEvent::ImageRegistered(r) => Some(&r.manifest),
            _ => None,
        })
        .collect();
    assert_eq!(
        registered,
        [&ImageManifest {
            os: GuestOs::Linux,
            runner_version: RunnerVersion::new(2, 330, 0),
            revision: 1,
        }]
    );
    assert_eq!(
        pins,
        [
            (a.clone(), None, verified_id(&image_a)),
            (b.clone(), Some(a.clone()), verified_id(&image_b)),
        ],
        "one pin per manifest change"
    );
    assert_eq!(pins, pins_then, "an unchanged manifest pins nothing again");
    assert_eq!(
        image_b, image_b_then,
        "an unchanged manifest registers and verifies nothing again"
    );
    let store = AggregateStore::new::<ControlAggregates>(
        SqliteJournal::open(
            &world.state().join("journal.db"),
            SqliteOptions::new(Millis::new(1)),
        )
        .expect("the journal"),
        FakeClock::at(Millis::new(1)),
        SeededRng::new(1),
        NoNotifier,
    )
    .expect("a store");
    let image = block_on(store.load::<Image>(image_instance(&b))).expect("image b");
    assert_eq!(image.status, ImageStatus::Verified);
    let pool = block_on(store.load::<Pool>(POOL)).expect("the pool");
    assert_eq!(pool.image_pin, Some(b));
}

#[test]
fn should_log_what_an_image_is_registered_with_when_its_manifest_says_otherwise() {
    // given: an image registered with revision 1
    let world = World::new(true);
    let first = world.start();
    first.ready();
    assert_eq!(first.terminate(), Some(0));
    let written = std::fs::read_to_string(world.manifest()).expect("the manifest");
    let other = written.replace("revision = 1", "revision = 2");
    assert_ne!(other, written);
    std::fs::write(world.manifest(), other).expect("the manifest");

    // when
    let second = world.start();
    second.ready();
    assert_eq!(second.terminate(), Some(0));

    // then: the two values to enter
    let log = std::fs::read_to_string(world.log()).expect("the log");
    let refused: Vec<Value> = log
        .lines()
        .filter(|line| line.contains("image_registration_refused"))
        .map(|line| serde_json::from_str(line).expect("a record"))
        .collect();
    assert_eq!(refused.len(), 1, "{log}");
    let text = refused[0].to_string();
    assert!(text.contains(r#""registered_runner":"2.330.0""#), "{text}");
    assert!(text.contains(r#""registered_revision":1"#), "{text}");
}

#[test]
fn should_refuse_to_start_when_a_pool_manifest_names_a_tag() {
    // given
    let world = World::new(true);
    world.write_manifest(&format!("{REPOSITORY}:latest"));

    // when
    let started = world
        .mayflyd(&["--config", &world.config().display().to_string()])
        .output()
        .expect("mayflyd");

    // then
    assert_eq!(started.status.code(), Some(78));
    let report = String::from_utf8_lossy(&started.stderr);
    assert!(
        report.contains("pools[0].image_manifest (source): is a tag-only reference"),
        "{report}"
    );
    assert!(
        !world.state().join("journal.db").exists(),
        "nothing was started"
    );
}

fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("the mode");
}

/// Refused with the configuration's exit code, the config and its `chmod` named, before an
/// identity or a journal was written.
fn assert_config_refused(world: &World, mode: u32, (code, report): (Option<i32>, String)) {
    assert_eq!(code, Some(78), "{report}");
    let path = world.config().display().to_string();
    let expected = format!(
        "config: {path} is writable by group or others (mode 0{mode:o}): whoever can write it \
         chooses what mayfly runs (fix: chmod go-w '{path}')"
    );
    assert!(report.contains(&expected), "{report}");
    assert!(
        !world.state().join("journal.db").exists() && !world.state().join("host-id").exists(),
        "nothing was started"
    );
}

#[test]
fn should_refuse_to_start_when_the_config_is_writable_in_the_all_role() {
    // given
    let world = World::new(true);
    world.config_mode(0o664);

    // when
    let ended = run_until_exit(&world, "all");

    // then
    assert_config_refused(&world, 0o664, ended);
}

#[test]
fn should_refuse_to_start_when_the_config_is_writable_in_the_control_role() {
    // given: others may write it, the group may not
    let world = World::new(true);
    world.config_mode(0o646);

    // when
    let ended = run_until_exit(&world, "control");

    // then
    assert_config_refused(&world, 0o646, ended);
}

#[test]
fn should_refuse_to_start_when_the_config_is_writable_in_the_data_role() {
    // given
    let world = World::new(true);
    world.config_mode(0o620);

    // when
    let ended = run_until_exit(&world, "data");

    // then
    assert_config_refused(&world, 0o620, ended);
}

/// Makes `path`, one of this user's files, a third user's for the returned mayfly user, and
/// returns its owner too. Only root can give a file away; anyone else asks as a user that does
/// not own it.
fn foreign_to(path: &Path) -> (u32, u32) {
    let me = effective_uid();
    if me == 0 {
        std::os::unix::fs::chown(path, Some(65534), None).expect("give the file away");
        (65534, 0)
    } else {
        (me, me + 1)
    }
}

/// The problem and the command that a third user's file is refused with.
fn assert_names_the_owner(report: &str, path: &Path, (owner, mayfly): (u32, u32)) {
    let path = path.display();
    let problem = format!(
        "{path} is owned by uid {owner}, neither root nor uid {mayfly}, the user mayfly runs as"
    );
    let fix = format!("sudo chown {mayfly} '{path}'");
    assert!(
        report.contains(&problem) && report.contains(&fix),
        "{report}"
    );
}

/// Root gives the file away and runs the binary. No one else can, so there the daemon's own load
/// is asked as a user that does not own the file: the same refusal whoever runs the test.
#[test]
fn should_refuse_to_start_when_a_third_user_owns_the_config() {
    // given
    let world = World::new(true);
    let users = foreign_to(&world.config());

    // when
    let report = if effective_uid() == 0 {
        let (code, report) = run_until_exit(&world, "all");
        assert_eq!(code, Some(78), "{report}");
        report
    } else {
        match load_as(&world.config(), &world.env, users.1) {
            Ok(_) => panic!("the daemon's load took a third user's config"),
            Err(refused) => refused.to_string(),
        }
    };

    // then
    assert_names_the_owner(&report, &world.config(), users);
    assert!(
        !world.state().join("journal.db").exists(),
        "nothing started"
    );
}

/// As root, the binary. Anyone else owns the config too, so asking as another user would refuse
/// that first: there the manifests are read as `daemon::load` reads them.
#[test]
fn should_refuse_to_start_when_a_third_user_owns_a_manifest() {
    // given
    let world = World::new(true);
    let users = foreign_to(&world.manifest());

    // when
    let report = if effective_uid() == 0 {
        let (code, report) = run_until_exit(&world, "all");
        assert_eq!(code, Some(78), "{report}");
        report
    } else {
        let config = Config::load(&world.config()).expect("the config");
        let images = config.images.as_ref().expect("images");
        let problems = resolve(&config.pools, images, |path| {
            Manifest::load_trusted(path, users.1)
        })
        .expect_err("a third user's manifest was taken");
        problems.iter().map(ToString::to_string).collect()
    };

    // then
    assert_names_the_owner(&report, &world.manifest(), users);
    assert!(
        !world.state().join("journal.db").exists(),
        "nothing started"
    );
}

/// Runs `mayflyd --role <role>` until it exits: its exit code and what it wrote to stderr.
fn run_until_exit(world: &World, role: &str) -> (Option<i32>, String) {
    let code = world.start_role(role).exit_code("the daemon's refusal");
    let report = std::fs::read_to_string(world.path(&format!("{role}.stderr"))).expect("stderr");
    (code, report)
}

/// Refused with the configuration's exit code, the manifest and its `chmod` named, before an
/// identity or a journal was written.
fn assert_refused_as_writable(world: &World, mode: u32, (code, report): (Option<i32>, String)) {
    assert_eq!(code, Some(78), "{report}");
    let path = world.manifest().display().to_string();
    let expected = format!(
        "pools[0].image_manifest: {path} is writable by group or others (mode 0{mode:o}): whoever \
         can write it chooses the runner (fix: chmod go-w '{path}')"
    );
    assert!(report.contains(&expected), "{report}");
    assert!(
        !world.state().join("journal.db").exists() && !world.state().join("host-id").exists(),
        "nothing was started"
    );
}

#[test]
fn should_refuse_to_start_when_a_manifest_is_writable_in_the_all_role() {
    // given
    let world = World::new(true);
    world.manifest_mode(0o664);

    // when
    let ended = run_until_exit(&world, "all");

    // then
    assert_refused_as_writable(&world, 0o664, ended);
}

/// The configuration names no `[images.runners]`: the pin is the manifest's, of a Linux image.
#[test]
fn should_refuse_to_start_when_a_pinned_guest_has_no_launcher() {
    for role in ["all", "data"] {
        // given
        let world = World::new(true);
        let list = world.launchers().join("launchers.toml");
        let text = std::fs::read_to_string(&list).expect("the list");
        let without: Vec<&str> = text.lines().filter(|l| !l.starts_with("linux")).collect();
        std::fs::write(&list, without.join("\n")).expect("the list");

        // when
        let (code, report) = run_until_exit(&world, role);

        // then
        assert_eq!(code, Some(1), "{report}");
        assert!(report.contains("pins a runner for linux-arm64"), "{report}");
        assert!(report.contains("linux-arm64/launcher"), "{report}");
        assert!(!world.state().join("journal.db").exists(), "{role}");
    }
}

/// The list beside it still names its SHA-256: who can write one can write the other.
#[test]
fn should_refuse_to_start_when_a_guests_launcher_is_writable() {
    // given
    let world = World::new(true);
    let launcher = world.launchers().join("linux-arm64/launcher");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o666);
    std::fs::set_permissions(&launcher, mode).expect("chmod");

    // when
    let (code, report) = run_until_exit(&world, "all");

    // then
    assert_eq!(code, Some(1), "{report}");
    let fix = format!("Fix: chmod go-w '{}'", launcher.display());
    assert!(report.contains(&fix), "{report}");
    assert!(!world.state().join("journal.db").exists());
}

#[test]
fn should_refuse_to_start_when_a_manifest_pins_another_launcher() {
    // given
    let world = World::new(true);
    let path = world.dir.path().join("lin.toml");
    let text = std::fs::read_to_string(&path).expect("the manifest");
    let pin = format!("{text}\n[launcher]\nsha256 = \"{}\"\n", "d".repeat(64));
    std::fs::write(&path, pin).expect("the pin");

    // when
    let (code, report) = run_until_exit(&world, "all");

    // then
    assert_eq!(code, Some(1), "{report}");
    assert!(
        report.contains(&format!("pins `[launcher] sha256` {}", "d".repeat(64))),
        "{report}"
    );
    assert!(report.contains("Remove `[launcher]`"), "{report}");
    assert!(!world.state().join("journal.db").exists());
}

#[test]
fn should_refuse_to_start_when_a_manifest_is_writable_in_the_control_role() {
    // given: others may write it, the group may not
    let world = World::new(true);
    world.manifest_mode(0o646);

    // when
    let ended = run_until_exit(&world, "control");

    // then
    assert_refused_as_writable(&world, 0o646, ended);
}

#[test]
fn should_refuse_to_start_when_a_manifest_is_writable_in_the_data_role() {
    // given
    let world = World::new(true);
    world.manifest_mode(0o664);

    // when
    let ended = run_until_exit(&world, "data");

    // then
    assert_refused_as_writable(&world, 0o664, ended);
}

/// `mayflyd`'s GitHub side over `mayfly-fake-github` (RT-07): the pool's listener, the reaper and
/// `doctor`. The tests read the fake's own counts and world (the test's oracle, not a signal of
/// the daemon's), wait for them by a bounded poll, and read the journal once the daemon exited.
mod github {
    use mayfly_control_domain::registration::ScaleSetId;
    use mayfly_control_domain::scaleset::ScaleSetEvent;

    use super::*;

    #[test]
    fn should_open_a_session_and_report_an_unrecognised_runner_when_github_serves_the_pool() {
        // given: the App's organisation already holds the pool's scale set (an earlier run's),
        // with a runner of mayfly's name shape that no registration recorded; a job for the pool
        // is queued, which the fake offers nothing of while the scale set advertises no
        // capacity (this world places no image)
        let github = ServedGithub::start(daemon_knobs());
        let set = github
            .fake
            .add_scale_set(POOL, "Default")
            .expect("the pool's scale set");
        let stray = github
            .fake
            .add_runner(set, "mf-left-behind")
            .expect("a stray runner");
        github.fake.queue_job(pool_job(7));
        let mut world = World::new(true);
        world.serve_github(&github);
        let daemon = world.start();
        daemon.ready();

        // when: the listener ensures the scale set and opens a session, and the reaper lists the
        // runners at run start; then `doctor` asks for a sweep within the hour
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            BOUND,
            "a session opened and the runners listed, at the fake",
            || {
                let counts = github.fake.counts();
                counts.sessions_created >= 1 && counts.runner_listings >= 1
            },
        );
        if let Err(timed_out) = waited {
            panic!(
                "{timed_out}; counts: {:?}; world: {}; daemon: {}",
                github.fake.counts(),
                github.fake.state_json()["world"],
                daemon_output(&world)
            );
        }
        let doctor = world.doctor();
        let listings = github.fake.counts().runner_listings;
        let exit = daemon.terminate();

        // then: ensured, opened and closed; nothing recorded or acquired without capacity; the
        // stray runner reported by `doctor`, listed once and never removed; no secret in what
        // the daemon wrote
        assert_eq!(exit, Some(0));
        let journal = open_journal(&world);
        let events = scale_set_events(&journal, POOL);
        assert!(
            events.iter().any(
                |e| matches!(e, ScaleSetEvent::ScaleSetEnsured(x) if x.github_id == ScaleSetId(set))
            ),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ScaleSetEvent::SessionOpened(_))),
            "{events:?}"
        );
        assert_eq!(github.fake.counts().messages_delivered, 0);
        assert!(
            events.iter().any(|e| matches!(
                e,
                ScaleSetEvent::SessionClosed(_) | ScaleSetEvent::SessionDeleted(_)
            )),
            "the session is closed on an orderly stop: {events:?}"
        );
        let reaper = doctor["checks"]
            .as_array()
            .and_then(|checks| checks.iter().find(|c| c["name"] == "reaper"))
            .cloned()
            .unwrap_or(Value::Null);
        assert_eq!(reaper["verdict"], "warn", "{doctor}");
        assert!(
            reaper["detail"]
                .as_str()
                .is_some_and(|d| d.contains("mf-left-behind")),
            "{doctor}"
        );
        assert_eq!(
            listings, 1,
            "the doctor's ask listed nothing within the hour"
        );
        assert!(
            github.fake.world().runners.contains_key(&stray),
            "an unrecognised runner is never removed"
        );
        assert_no_secret(&daemon_output(&world), &github);
        let tart_log = std::fs::read_to_string(world.tart_home().join("invocations.jsonl"))
            .unwrap_or_default();
        assert_no_secret(&tart_log, &github);
    }

    #[test]
    fn should_list_once_when_a_second_run_starts_within_the_hour() {
        // given: the fake serves the App's organisation; the daemon runs in this process, its
        // key read from a file
        let github = ServedGithub::start(daemon_knobs());
        let mut world = World::new(true);
        world.serve_github(&github);
        world.key_in_file();
        let (cut, shutdown) = (SessionCut::default(), Shutdown::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let seen = std::sync::Mutex::new(None);

        // when: the first run lists at its start; its link is cut and a second run starts
        // within the hour; then `doctor` asks, answered only after the second run's own
        // run-start sweep
        let script = async {
            let Some(first) = next_ready(&mut rx).await else {
                return;
            };
            // the daemon runs in this task: wait off it, on a blocking thread
            let fake = github.fake.clone();
            tokio::task::spawn_blocking(move || {
                mayfly_testkit_shared::poll::wait_until(
                    BOUND,
                    "the first run's listing, at the fake",
                    || fake.counts().runner_listings >= 1,
                );
            })
            .await
            .expect("the first listing");
            cut.cut();
            let Some(second) = next_ready(&mut rx).await else {
                return;
            };
            let config = world.config();
            let doctor = tokio::task::spawn_blocking(move || doctor_of(&config))
                .await
                .expect("doctor");
            let listings = github.fake.counts().runner_listings;
            *seen.lock().expect("seen") = Some((first, second, doctor, listings));
            shutdown.cancel();
        };
        let ran = in_process(&world, &cut, &shutdown, script, tx);

        // then: two runs, one listing: P14's budget is the process's, not a run's
        let (first, second, doctor, listings) = seen
            .into_inner()
            .expect("seen")
            .unwrap_or_else(|| panic!("the daemon stopped early: {ran:?}"));
        assert!(ran.is_ok(), "{ran:?}");
        assert!(second.epoch > first.epoch, "a second run");
        assert_eq!(listings, 1, "{doctor}");
        assert!(
            doctor.to_string().contains("the last sweep listed"),
            "{doctor}"
        );
    }

    #[test]
    fn should_list_once_when_a_run_is_cut_while_its_listing_is_in_flight() {
        // given: the fake serves the App's organisation and holds every listing of runners at a
        // gate, unanswered; the daemon runs in this process, its key read from a file
        let github = ServedGithub::start(daemon_knobs());
        let gate = github.fake.hold(mayfly_fake_github::Route::ListRunners);
        let mut world = World::new(true);
        world.serve_github(&github);
        world.key_in_file();
        let (cut, shutdown) = (SessionCut::default(), Shutdown::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let seen = std::sync::Mutex::new(None);

        // when: the first run's run-start listing reaches GitHub and is held there; its link is
        // cut with the listing in flight and a second run starts within the hour; then the gate
        // opens and `doctor` asks
        let script = async {
            let Some(first) = next_ready(&mut rx).await else {
                return;
            };
            gate.arrived().await;
            cut.cut();
            let Some(second) = next_ready(&mut rx).await else {
                return;
            };
            gate.release();
            let config = world.config();
            let doctor = tokio::task::spawn_blocking(move || doctor_of(&config))
                .await
                .expect("doctor");
            *seen.lock().expect("seen") = Some((first, second, doctor));
            shutdown.cancel();
        };
        let ran = in_process(&world, &cut, &shutdown, script, tx);

        // then: two runs, one listing asked of GitHub over the daemon's whole life: the cancelled
        // run's listing spent P14's budget for the process, answered or not
        let (first, second, doctor) = seen
            .into_inner()
            .expect("seen")
            .unwrap_or_else(|| panic!("the daemon stopped early: {ran:?}"));
        assert!(ran.is_ok(), "{ran:?}");
        assert!(second.epoch > first.epoch, "a second run");
        assert_eq!(gate.arrivals(), 1, "{doctor}");
    }

    // ---- GH-08: the start-up trust checks ------------------------------------------------

    #[test]
    fn should_refuse_every_pool_and_report_it_when_fork_workflows_run() {
        // given: `check_fork_pr_setting`, and the organisation runs workflows from fork pull
        // requests in its private repositories
        let mut knobs = direct_knobs();
        knobs.fork_pr_setting.run_workflows_from_fork_pull_requests = true;
        let github = ServedGithub::start(knobs);
        let mut world = World::new(true);
        world.serve_github(&github);
        world.configure(
            "check_fork_pr_setting = true",
            "allowed_repositories = [\"example-org/app\"]",
        );
        github.fake.queue_job(pool_job(7));
        let daemon = world.start();
        daemon.ready();

        // when: `doctor` reads the trust checks (a bounded poll: the read follows recovery)
        let mut doctor = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            BOUND,
            "the fork-PR setting read, in doctor",
            || {
                doctor = world.doctor();
                trust_check(&doctor)["verdict"] == "fail"
            },
        );
        if let Err(timed_out) = waited {
            panic!(
                "{timed_out}; doctor: {doctor}; daemon: {}",
                daemon_output(&world)
            );
        }
        let exit = daemon.terminate();

        // then: refused with its reason, and no pool served: no scale set, no session
        assert_eq!(exit, Some(0));
        let check = trust_check(&doctor);
        assert!(
            check["detail"]
                .as_str()
                .is_some_and(|d| d.contains("fork pull requests")),
            "{doctor}"
        );
        assert_eq!(github.fake.counts().sessions_created, 0);
        let events = scale_set_events(&open_journal(&world), POOL);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ScaleSetEvent::ScaleSetEnsured(_))),
            "{events:?}"
        );
    }

    /// The GH-08 smoke for the subscriber (RT-04): the start-up trust checks' events reach
    /// mayflyd's stderr as JSON lines, through the one subscriber `serve` installs.
    #[test]
    fn should_write_the_trust_checks_events_to_stderr_when_a_permission_lacks_and_forks_run() {
        // given: `check_fork_pr_setting`, the organisation runs fork pull requests' workflows,
        // and the installation lacks "Actions: Read"
        let mut knobs = direct_knobs();
        knobs.fork_pr_setting.run_workflows_from_fork_pull_requests = true;
        let github = ServedGithub::start_granting(
            knobs,
            &[
                ("metadata", "read"),
                ("organization_self_hosted_runners", "write"),
                ("organization_administration", "read"),
            ],
        );
        let mut world = World::new(true);
        world.serve_github(&github);
        world.configure(
            "check_fork_pr_setting = true",
            "allowed_repositories = [\"example-org/app\"]",
        );
        let daemon = world.start();
        daemon.ready();

        // when: both checks have run (`doctor` shows the setting's refusal, read after the
        // permissions)
        let mut doctor = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            BOUND,
            "the trust checks, in doctor",
            || {
                doctor = world.doctor();
                trust_check(&doctor)["verdict"] == "fail"
            },
        );
        if let Err(timed_out) = waited {
            panic!(
                "{timed_out}; doctor: {doctor}; daemon: {}",
                daemon_output(&world)
            );
        }
        let exit = daemon.terminate();

        // then: each event is one JSON line with its level and fields; no secret beside them
        assert_eq!(exit, Some(0));
        let out = daemon_output(&world);
        let lines: Vec<Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
            .collect();
        let event = |name: &str| {
            lines
                .iter()
                .find(|line| line["event"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("no {name} in: {out}"))
        };
        let missing = event("app_permission_missing");
        assert_eq!(missing["level"], "WARN", "{missing}");
        assert_eq!(missing["permission"], "actions: read", "{missing}");
        let refused = event("pools_refused_fork_pr_setting");
        assert_eq!(refused["level"], "ERROR", "{refused}");
        assert_eq!(refused["pools"], 1, "{refused}");
        assert_no_secret(&out, &github);
    }

    #[test]
    fn should_serve_no_pool_and_fail_doctor_when_the_fork_setting_is_denied() {
        // given: `check_fork_pr_setting`, and an installation without "Administration: Read",
        // so GitHub answers every read of the setting 403
        let github = ServedGithub::start_granting(
            direct_knobs(),
            &[
                ("metadata", "read"),
                ("organization_self_hosted_runners", "write"),
                ("actions", "read"),
            ],
        );
        let mut world = World::new(true);
        world.serve_github(&github);
        world.configure(
            "check_fork_pr_setting = true",
            "allowed_repositories = [\"example-org/app\"]",
        );
        github.fake.queue_job(pool_job(7));
        let daemon = world.start();
        daemon.ready();

        // when: `doctor` reads the trust checks, until the denied read is reported (the
        // documented signal: the `trust` answer's `fork_pr_setting`, which is `pending` until
        // its first answer); every later read is denied too
        let mut doctor = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            BOUND,
            "the denied fork-PR setting read, in doctor",
            || {
                doctor = world.doctor();
                trust_check(&doctor)["detail"]
                    .as_str()
                    .is_some_and(|d| d.contains("403 or 404"))
            },
        );
        if let Err(timed_out) = waited {
            panic!(
                "{timed_out}; doctor: {doctor}; daemon: {}",
                daemon_output(&world)
            );
        }
        let sessions = github.fake.counts().sessions_created;
        let exit = daemon.terminate();

        // then: fail closed: doctor fails, and no listener started (no scale set, no session)
        assert_eq!(exit, Some(0));
        assert_eq!(trust_check(&doctor)["verdict"], "fail", "{doctor}");
        assert_eq!(sessions, 0);
        assert_eq!(github.fake.counts().sessions_created, 0);
        let events = scale_set_events(&open_journal(&world), POOL);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ScaleSetEvent::ScaleSetEnsured(_))),
            "{events:?}"
        );
    }

    #[test]
    fn should_serve_the_pool_and_report_its_runner_group_when_the_fork_setting_is_off() {
        // given: `check_fork_pr_setting` with fork workflows off; allowed repositories behind a
        // runner group that admits no public repository
        let mut knobs = direct_knobs();
        knobs.runner_groups[0].allows_public_repositories = false;
        let github = ServedGithub::start(knobs);
        let mut world = World::new(true);
        world.serve_github(&github);
        world.configure(
            "check_fork_pr_setting = true",
            "allowed_repositories = [\"example-org/app\", \"example-org/site\"]",
        );
        let daemon = world.start();
        daemon.ready();

        // when: the pool's session opens and `doctor` reads the report
        let reported = format!(
            "pool {POOL} has allowed repositories but its runner group admits no public repository"
        );
        let mut doctor = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            BOUND,
            "a session opened and the runner group reported, in doctor",
            || {
                doctor = world.doctor();
                github.fake.counts().sessions_created >= 1
                    && trust_check(&doctor)["detail"]
                        .as_str()
                        .is_some_and(|d| d.contains(&reported))
            },
        );
        if let Err(timed_out) = waited {
            panic!(
                "{timed_out}; doctor: {doctor}; daemon: {}",
                daemon_output(&world)
            );
        }
        let exit = daemon.terminate();

        // then: served; the group reported as a possible problem (a warning, not a refusal),
        // naming no repository as public; the fork setting passed
        assert_eq!(exit, Some(0));
        let check = trust_check(&doctor);
        assert_eq!(check["verdict"], "warn", "{doctor}");
        let detail = check["detail"].as_str().unwrap_or_default();
        assert!(!detail.contains("example-org/"), "{doctor}");
        assert!(!detail.contains("fork pull requests"), "{doctor}");
    }
}

/// `--role control` and `--role data` as two processes of one host (LNK-01, ADR 0094).
mod roles {
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    use mayfly_adapter_link::DataPlaneLink;
    use mayfly_adapter_link::uds::UdsWire;
    use mayfly_composition::daemon::COARSE;
    use mayfly_composition::data_role;
    use mayfly_composition::link_socket::{LinkListener, connect};
    use mayfly_composition::operator::server::Operators;
    use mayfly_composition::state_dir::{DATA_LOCK_FILE_NAME, StateDirLock};
    use mayfly_control::recovery::StartupError;
    use mayfly_control::registration::JitBroker;
    use mayfly_data::FloorStore as _;
    use mayfly_domain::{HostId, ObservationId};
    use mayfly_protocol::{
        Capacity, CapacityReport, DirectiveKind, DirectiveRef, DirectiveSource as _, DirectiveTag,
        HandshakeInitiator as _, HandshakeResponder as _, Hello, ImageStoreListing, ListedBase,
        Mode, Observation, ObservationKind, ObservationSink as _, ObservationSource as _,
        RefusalReason, ResourceDimension, SUPPORTED, Welcome,
    };
    use rustix::process::Signal;
    use tokio::io::AsyncReadExt as _;

    use super::*;

    /// A data plane's hello for the host whose id is `host`.
    fn hello(host: &str) -> Hello {
        Hello {
            host_id: HostId::new(host.trim()).expect("the host id"),
            boot_id: "boot".to_owned(),
            dp_version: "0.1.0".to_owned(),
            supported: SUPPORTED.to_vec(),
            capabilities: std::collections::BTreeSet::new(),
            epoch_floor: Epoch::new(0),
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime")
    }

    /// The bytes a data plane's hello is on the socket.
    fn hello_bytes(host: &str) -> Vec<u8> {
        runtime().block_on(async {
            let (ours, mut theirs) = tokio::net::UnixStream::pair().expect("a socket pair");
            let mut link = DataPlaneLink::new(UdsWire::new(ours), SUPPORTED.to_vec());
            let read = async {
                let length = theirs.read_u32().await.expect("the prefix");
                let mut frame = vec![0; usize::try_from(length).expect("a length")];
                theirs.read_exact(&mut frame).await.expect("the frame");
                [length.to_be_bytes().to_vec(), frame].concat()
            };
            tokio::select! {
                answered = link.hello(hello(host)) => panic!("nobody answers: {answered:?}"),
                bytes = read => bytes,
            }
        })
    }

    /// What a data plane run in this process is given.
    fn data_options(world: &World) -> Options {
        Options {
            config: world.config(),
            tart: world.path("bin").join("tart"),
            shim_program: sibling("mayfly"),
            guest_launchers: world.launchers_place(),
            environment: child_environment(std::env::vars_os()),
            installed: None,
            version: "0.1.0".to_owned(),
            env: world.env.clone(),
        }
    }

    /// Runs the data plane in this process until it said hello to `control`, or, with none, until
    /// it first waits; then stops it. The `tart` commands it had run by then.
    async fn data_plane_until(
        world: &World,
        control: Option<&LinkListener>,
    ) -> (Result<(), DaemonError>, Vec<String>) {
        let stops = Stops::default();
        let force = stops.force.clone();
        let options = data_options(world);
        let host = HostId::new(HOST).expect("a host id");
        let script = async {
            let greeted = match control {
                Some(listener) => mayfly_testkit_shared::poll::within(
                    BOUND,
                    "the data plane's hello",
                    listener.greet(&host, Arc::new(JitBroker::new())),
                )
                .await
                .ok(),
                None => None,
            };
            let commands = world.commands();
            force.cancel();
            drop(greeted);
            commands
        };
        // polled in this order: the data plane reaches its first wait before the script looks,
        // and a start-up it began is finished before the stop is seen
        let (ended, seen) = tokio::join!(data_role::run(options, stops, &|_| {}), script);
        let commands = if control.is_none() {
            world.commands()
        } else {
            seen
        };
        (ended, commands)
    }

    /// The id an earlier daemon wrote.
    const HOST: &str = "h0123456789abcde";

    /// Starts `--role control` and waits until its operator socket answers, which it opens
    /// before the link socket's first hello can be read; and its host's id.
    fn control_of(world: &World) -> (Daemon, String) {
        let control = world.start_role("control");
        mayfly_testkit_shared::poll::wait_until(BOUND, "mayfly status answered", || {
            world.try_status() != Value::Null
        });
        let host = std::fs::read_to_string(world.state().join("host-id")).expect("the host id");
        (control, host)
    }

    /// It puts nothing into a guest; the role with the data plane does and is refused.
    #[test]
    fn should_start_the_control_role_when_there_are_no_launchers() {
        // given
        let world = World::new(true);
        std::fs::remove_dir_all(world.launchers()).expect("the folder");

        // when
        let (control, _) = control_of(&world);

        // then
        assert_eq!(control.terminate(), Some(0));
    }

    /// Every `HostRun` event of the world's one host, once its daemons exited.
    fn runs(world: &World) -> Vec<HostRunEvent> {
        let host = std::fs::read_to_string(world.state().join("host-id")).expect("the host id");
        let stream = stream_of::<HostRun>(host.trim()).expect("the run's stream");
        block_on(open_journal(world).read_stream(&stream, None, None))
            .expect("the run's events")
            .iter()
            .map(|e| decode_event::<HostRunEvent>(e).expect("a run event"))
            .collect()
    }

    fn started(events: &[HostRunEvent]) -> usize {
        events
            .iter()
            .filter(|e| matches!(e, HostRunEvent::RunStarted(_)))
            .count()
    }

    #[test]
    fn should_run_the_control_plane_again_when_the_data_plane_alone_is_killed() {
        // given: a control plane that waits for its data plane, answering its operator
        // meanwhile; then a session of the two
        let world = World::new(true);
        let control = world.start_role("control");
        mayfly_testkit_shared::poll::wait_until(BOUND, "mayfly status answered", || {
            world.try_status() != Value::Null
        });
        let waiting = world.status();
        let first = world.start_role("data");
        let (joined, ready) = (first.joined(), control.ready());

        // when: the data plane is SIGKILLed, and started again
        first.kill();
        let second = world.start_role("data");
        let (rejoined, ready_again) = (second.joined(), control.ready());
        let data_exit = second.terminate();
        let control_exit = control.terminate();

        // then: the same control plane recovered in a session of a newer epoch; it journaled no
        // run while it waited, and the one the kill ended is recorded unclean
        assert_eq!(waiting["run"]["ready"], Value::Bool(false), "{waiting}");
        assert_eq!(joined, ready);
        assert_eq!(rejoined, ready_again);
        assert!(rejoined > joined, "{joined:?}, then {rejoined:?}");
        assert_eq!((data_exit, control_exit), (Some(0), Some(0)));
        let events = runs(&world);
        assert_eq!(started(&events), 2, "{events:?}");
        assert!(!world.state().join(paths::LINK_SOCKET).exists());
    }

    #[test]
    fn should_wait_for_the_next_data_plane_when_one_dies_before_recovery_completes() {
        // given: a control plane, its socket open and its host's id written
        let world = World::new(true);
        let (control, host) = control_of(&world);

        // when: a data plane is welcomed and leaves without the inventory recovery waits for;
        // then another comes
        let welcomed = runtime().block_on(async {
            let wire = connect(
                &world.state().join(paths::LINK_SOCKET),
                Operators::this_user(),
            )
            .await
            .expect("connected");
            DataPlaneLink::new(wire, SUPPORTED.to_vec())
                .hello(hello(&host))
                .await
                .expect("a welcome")
        });
        let data = world.start_role("data");
        let (joined, ready) = (data.joined(), control.ready());
        let exits = (data.terminate(), control.terminate());

        // then: the control plane stayed up, and only the second session's recovery completed
        assert_eq!(joined, ready);
        assert!(joined > welcomed.epoch, "{joined:?} after {welcomed:?}");
        assert_eq!(exits, (Some(0), Some(0)));
        let completed = runs(&world)
            .iter()
            .filter(|e| matches!(e, HostRunEvent::RecoveryCompleted(_)))
            .count();
        assert_eq!(completed, 1);
    }

    #[test]
    fn should_space_the_runs_and_take_the_next_data_plane_when_peers_die_before_their_welcome() {
        // given: a control plane
        let world = World::new(true);
        let (control, host) = control_of(&world);
        let bytes = hello_bytes(&host);

        // when: four data planes say hello and can no longer be answered, as one killed between
        // the two; then a sound one comes
        let began = std::time::Instant::now();
        let dead: Vec<UnixStream> = (0..4)
            .map(|_| {
                let mut peer =
                    UnixStream::connect(world.state().join(paths::LINK_SOCKET)).expect("connected");
                peer.shutdown(std::net::Shutdown::Read).expect("shut");
                peer.write_all(&bytes).expect("said hello");
                peer
            })
            .collect();
        let data = world.start_role("data");
        let (joined, ready) = (data.joined(), control.ready());
        let took = began.elapsed();
        drop(dead);
        let exits = (data.terminate(), control.terminate());

        // then: the control plane stayed up through each; it began a run for each, the waits
        // between them doubling from 100 ms, and recovered only with the last
        assert_eq!(joined, ready);
        assert_eq!(exits, (Some(0), Some(0)));
        let events = runs(&world);
        assert_eq!(started(&events), 5, "{events:?}");
        let completed = events
            .iter()
            .filter(|e| matches!(e, HostRunEvent::RecoveryCompleted(_)))
            .count();
        assert_eq!(completed, 1);
        assert!(
            took >= Duration::from_millis(100 + 200 + 400 + 800),
            "{took:?}"
        );
    }

    /// A host with room that reports nothing by itself after its first report.
    fn room(report_id: u64) -> CapacityReport {
        let totals = Capacity {
            vm_slots: 2,
            macos_guests: 0,
            resources: mayfly_domain::Resources::new(64 << 30, 1_000 << 30),
        };
        CapacityReport {
            report_id,
            totals,
            used: Capacity::default(),
            free: totals,
            foreign: Capacity::default(),
            reasons: std::collections::BTreeSet::new(),
            unknown: Vec::new(),
        }
    }

    /// What a data plane with room answers to `asked`, whose host lists `bases` and no VM, and
    /// which refuses every clone; `None` for what it is never asked here.
    fn answer(asked: &DirectiveKind, bases: &mut Vec<ListedBase>) -> Option<ObservationKind> {
        match asked {
            DirectiveKind::ReportInventory => Some(ObservationKind::Inventory {
                vms: Vec::new(),
                image_store: Some(ImageStoreListing {
                    images: bases.iter().map(|b| b.digest.clone()).collect(),
                    bases: bases.clone(),
                }),
                left: Vec::new(),
                open: Vec::new(),
            }),
            DirectiveKind::PullImage { digest } => Some(ObservationKind::ImagePulled {
                digest: digest.clone(),
            }),
            DirectiveKind::MaterialiseImage {
                digest, base_name, ..
            } => {
                bases.push(ListedBase {
                    base_name: base_name.clone(),
                    digest: digest.clone(),
                    disk_bytes: Some(50 << 30),
                });
                Some(ObservationKind::ImageMaterialised {
                    digest: digest.clone(),
                    base_name: base_name.clone(),
                    disk_bytes: Some(50 << 30),
                })
            }
            DirectiveKind::CloneVm { .. } => Some(ObservationKind::DirectiveRefused {
                reason: RefusalReason::InsufficientResources {
                    dimension: ResourceDimension::Disk,
                },
            }),
            _ => None,
        }
    }

    /// Plays the data plane of `host` until it is asked for its capacity: the kinds it was asked
    /// by then, that one the last.
    async fn asked_until_capacity(world: &World, host: &str) -> Vec<DirectiveTag> {
        let wire = connect(
            &world.state().join(paths::LINK_SOCKET),
            Operators::this_user(),
        )
        .await
        .expect("the control plane listens");
        let mut link = DataPlaneLink::new(wire, SUPPORTED.to_vec());
        let epoch = link.hello(hello(host)).await.expect("welcomed").epoch;
        let (mut directives, observations) = link.split().expect("a session");
        let mut sent = 0_u128;
        let mut observed = |answers, kind| {
            sent += 1;
            Observation {
                observation_id: ObservationId::from_u128(sent),
                epoch,
                answers,
                observed_at_dp: Millis::new(1),
                kind,
            }
        };
        let first = observed(None, ObservationKind::CapacityReported(room(1)));
        observations.send(first).await.expect("sent");
        let (mut asked, mut bases) = (Vec::new(), Vec::new());
        loop {
            let directive = directives.recv().await.expect("the session is open");
            asked.push(directive.kind.tag());
            if directive.kind == DirectiveKind::ReportCapacity {
                return asked;
            }
            if let Some(kind) = answer(&directive.kind, &mut bases) {
                let answers = DirectiveRef {
                    directive_id: directive.directive_id,
                    attempt: directive.attempt,
                };
                let reply = observed(Some(answers), kind);
                observations.send(reply).await.expect("sent");
            }
        }
    }

    #[test]
    fn should_ask_a_held_host_when_its_data_plane_reports_nothing_more() {
        // given: a control plane whose pool keeps one VM prepared, and a data plane that says it
        // has room, refuses the clone for want of it, and reports no change
        let world = World::new(true);
        let (control, host) = control_of(&world);

        // when: the bound is the loop's own interval, which a hold that wakes it does not wait for
        let asked = runtime().block_on(mayfly_testkit_shared::poll::within(
            COARSE,
            "the ask for the host's capacity",
            asked_until_capacity(&world, &host),
        ));
        let exit = control.terminate();

        // then: one attempt's tries, and then the ask
        let asked = asked.unwrap_or_else(|e| panic!("{e}"));
        let clones = asked.iter().filter(|t| **t == DirectiveTag::CloneVm);
        assert_eq!(clones.count(), 2, "{asked:?}");
        assert_eq!(asked.last(), Some(&DirectiveTag::ReportCapacity));
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn should_leave_tart_alone_until_a_control_plane_answers_when_the_data_plane_starts() {
        // given: what a daemon of an older build leaves a data plane to see: it holds
        // `mayflyd.lock` alone, its host's id is written, and no socket answers (a stale one is
        // there)
        let world = World::new(true);
        let older = StateDirLock::acquire(&world.state()).expect("the older daemon's lock");
        std::fs::write(world.state().join("host-id"), format!("{HOST}\n")).expect("the host id");
        let socket = world.state().join(paths::LINK_SOCKET);
        drop(std::os::unix::net::UnixListener::bind(&socket).expect("a stale socket"));

        // when: first with no control plane; then with one, up to the data plane's hello
        let (alone, before) = runtime().block_on(data_plane_until(&world, None));
        let locked = world.state().join(DATA_LOCK_FILE_NAME).exists();
        drop(older);
        let (joined, by_the_hello) = runtime().block_on(async {
            let listener = LinkListener::bind(&socket).expect("the control plane's socket");
            data_plane_until(&world, Some(&listener)).await
        });

        // then: no `tart` ran without a control plane; the start-up work was done by the hello
        assert!(locked, "the data plane had started");
        assert!(alone.is_ok() && joined.is_ok(), "{alone:?} {joined:?}");
        assert_eq!(before, Vec::<String>::new());
        assert!(
            by_the_hello.iter().any(|c| c == "list"),
            "the host is listed before the hello: {by_the_hello:?}"
        );
    }

    #[test]
    fn should_end_the_data_plane_when_no_epoch_is_above_its_own_floor() {
        // given: a control plane's socket, and a stored floor with no successor
        let world = World::new(true);
        std::fs::write(world.state().join("host-id"), format!("{HOST}\n")).expect("the host id");
        let _listener = runtime()
            .block_on(async { LinkListener::bind(&world.state().join(paths::LINK_SOCKET)) })
            .expect("the control plane's socket");
        let floor = FloorFile::in_home(&world.tart_home());

        // when
        let ended = runtime().block_on(async {
            floor.raise(Epoch::new(u64::MAX)).await.expect("raised");
            mayfly_testkit_shared::poll::within(
                BOUND,
                "the data plane's end",
                data_role::run(data_options(&world), Stops::default(), &|_| {}),
            )
            .await
        });

        // then: it ends instead of asking again for ever
        assert!(
            matches!(
                ended,
                Ok(Err(DaemonError::Startup(StartupError::Refused(
                    "epoch_exhausted"
                ))))
            ),
            "{ended:?}"
        );
    }

    /// The floor the next hello at `listener` reports, welcomed at the epoch above it; `false`
    /// beside it when the session then carries no report.
    async fn welcomed_above_the_floor(listener: &LinkListener) -> (u64, bool) {
        let host = HostId::new(HOST).expect("a host id");
        let mut greeted = listener.greet(&host, Arc::new(JitBroker::new())).await;
        let floor = greeted
            .next_hello()
            .await
            .expect("its hello")
            .epoch_floor
            .get();
        greeted
            .welcome(Welcome {
                epoch: Epoch::new(floor + 1),
                mode: Mode::Normal,
                accepted_version: SUPPORTED[0],
                cp_clock: None,
            })
            .await
            .expect("welcomed");
        let (_directives, mut observations) = greeted.link.split().expect("a session");
        (floor, observations.recv().await.is_ok())
    }

    #[test]
    fn should_ask_for_no_session_until_the_floor_is_back_when_it_went_away_mid_run() {
        // given: a data plane in a session, and several of its longest waits to watch it in
        const QUIET: Duration = Duration::from_secs(12);
        let world = World::new(true);
        std::fs::write(world.state().join("host-id"), format!("{HOST}\n")).expect("the host id");
        let marker = FloorFile::in_home(&world.tart_home()).path().to_path_buf();
        let stops = Stops::default();
        let force = stops.force.clone();

        // when: the floor file goes away before the session ends, and a later one comes back
        let script = async {
            let listener = LinkListener::bind(&world.state().join(paths::LINK_SOCKET))
                .expect("the control plane's socket");
            let host = HostId::new(HOST).expect("a host id");
            let sessions = async {
                let mut greeted = listener.greet(&host, Arc::new(JitBroker::new())).await;
                greeted.next_hello().await.expect("its hello");
                greeted
                    .welcome(Welcome {
                        epoch: Epoch::new(1),
                        mode: Mode::Normal,
                        accepted_version: SUPPORTED[0],
                        cp_clock: None,
                    })
                    .await
                    .expect("welcomed");
                let (directives, mut observations) = greeted.link.split().expect("a session");
                observations.recv().await.expect("its report");
                std::fs::remove_file(&marker).expect("the floor goes away");
                drop((directives, observations));
                // a real wait: nothing can signal that a connection is not coming
                let next = listener.greet(&host, Arc::new(JitBroker::new()));
                let asked = mayfly_testkit_shared::poll::within(QUIET, "another hello", next)
                    .await
                    .is_ok();
                let made = marker.exists();
                std::fs::write(&marker, r#"{"v":1,"epoch":7}"#).expect("a floor comes back");
                (asked, made, welcomed_above_the_floor(&listener).await)
            };
            let seen = mayfly_testkit_shared::poll::within(BOUND, "two sessions", sessions).await;
            force.cancel();
            seen
        };
        let (ended, seen) = runtime().block_on(async {
            tokio::join!(data_role::run(data_options(&world), stops, &|_| {}), script)
        });

        // then: the same process ran through, asked for nothing while the file was away, wrote
        // no new floor, and reported the one that came back
        assert!(ended.is_ok(), "{ended:?}");
        assert_eq!(seen, Ok((false, false, (7, true))), "{seen:?}");
        let floor = FloorFile::in_home(&world.tart_home()).stored();
        assert_eq!(floor, Ok(Some(Epoch::new(8))));
    }

    #[test]
    fn should_join_the_next_control_plane_when_the_control_plane_alone_is_killed() {
        // given: a data plane started first, before the state directory holds a host id
        let world = World::new(true);
        let data = world.start_role("data");
        let first = world.start_role("control");
        let (joined, ready) = (data.joined(), first.ready());

        // when: the control plane is SIGKILLed (its socket left behind) and started again
        first.kill();
        assert!(world.state().join(paths::LINK_SOCKET).exists());
        let second = world.start_role("control");
        let (rejoined, ready_again) = (data.joined(), second.ready());
        let exits = (data.terminate(), second.terminate());

        // then
        assert_eq!(joined, ready);
        assert_eq!(rejoined, ready_again);
        assert!(rejoined > joined, "{joined:?}, then {rejoined:?}");
        assert_eq!(exits, (Some(0), Some(0)));
    }

    #[test]
    fn should_refuse_a_second_plane_when_one_holds_its_lock() {
        // given
        let world = World::new(true);
        let both = world.start();
        both.ready();

        // when: either role beside both planes; then both planes beside a data plane
        let beside_both =
            ["control", "data"].map(|role| world.start_role(role).exit_code("a refused role"));
        let stopped = both.terminate();
        let control = world.start_role("control");
        let data = world.start_role("data");
        data.joined();
        let second_data = world.start_role("data").exit_code("a second data plane");
        let control_exit = control.terminate();
        let both_beside_data = world.start().exit_code("both planes beside a data plane");
        let data_exit = data.terminate();

        // then: 69, the lock's exit code, each time
        assert_eq!(beside_both, [Some(69), Some(69)]);
        assert_eq!(second_data, Some(69));
        assert_eq!(both_beside_data, Some(69));
        assert_eq!(
            (stopped, control_exit, data_exit),
            (Some(0), Some(0), Some(0))
        );
    }

    #[test]
    fn should_stop_at_once_when_ctrl_c_is_pressed_and_no_data_plane_is_connected() {
        // given: a control plane whose data plane was stopped by one Ctrl-C of its own
        let world = World::new(true);
        let control = world.start_role("control");
        let data = world.start_role("data");
        data.joined();
        control.ready();
        let data_exit = data.stop_by(Signal::INT);
        mayfly_testkit_shared::poll::wait_until(BOUND, "the session's end in status", || {
            world.try_status()["run"]["ready"] == Value::Bool(false)
        });

        // when
        let control_exit = control.stop_by(Signal::INT);

        // then: no wait for the `busy_wait` of a graceful stop
        assert_eq!((data_exit, control_exit), (Some(0), Some(0)));
    }
}

/// A real placement under `mayflyd` (VER-09, ver §7.5). **Linux only, deliberately:** the
/// daemon trusts the registry's CA through `SSL_CERT_FILE` in its environment, which the
/// platform verifier's Linux root loading reads (rustls-native-certs), so no production code or
/// configuration changes for the test; macOS's verifier trusts its keychain alone, which a test
/// cannot write without the owner. CI runs these on Linux.
#[cfg(target_os = "linux")]
mod placement {
    use mayfly_adapter_tart::shim::{self, RunRecord};
    use mayfly_composition::service::launchctl::{LaunchctlError, Launchd};
    use mayfly_composition::service::{self, Request};
    use mayfly_composition::state_dir::StateDirLock;
    use mayfly_control::store::{Outcome, SaveRequest};
    use mayfly_control_domain::attempt::{
        Attempt, AttemptCommand, AttemptEvent, GuestOs, QuarantineReason, RefusalReason,
        RetireReason,
    };
    use mayfly_control_domain::demand::RefusalReason as TrustRefusal;
    use mayfly_control_domain::image::{RunnerVersion, base_name};
    use mayfly_control_domain::placement::{
        ImagePlacement, PlacementDirective, PlacementEvent, placement_instance,
    };
    use mayfly_control_domain::{Actor, Command};
    use mayfly_data::Shim;
    use mayfly_domain::{AttemptId, CommandId, HostId};
    use mayfly_fake_registry::{FakeRegistry, Images, Served, TartImage, seed_tart_home};

    use super::*;

    /// How long the reaping waits for a shim to let go of its lock after its VM stopped.
    const RELEASE: Duration = Duration::from_secs(20);

    /// Stops every VM the daemon left running in the world's `TART_HOME` with `tart stop` and
    /// waits for each shim to exit when dropped (declared before the daemon, so dropped after
    /// it); a `tart run` that does not end is killed by the pid its shim recorded, a process
    /// this test's daemon started. The test support that keeps a child alive stops it.
    struct Reaped<'w>(&'w World);

    impl Drop for Reaped<'_> {
        fn drop(&mut self) {
            let listed = self.0.tart(&["list", "--format", "json"]);
            let entries: Vec<Value> = serde_json::from_slice(&listed.stdout).unwrap_or_default();
            for entry in entries.iter().filter(|e| e["Running"] == true) {
                if let Some(name) = entry["Name"].as_str() {
                    let _stopped = self.0.tart(&["stop", name, "--timeout", "5"]);
                }
            }
            let Ok(dirs) = std::fs::read_dir(self.0.state().join("shims")) else {
                return;
            };
            for dir in dirs.filter_map(Result::ok).map(|e| e.path()) {
                let released = || shim::read(&dir).shim != Shim::Alive;
                let waited = mayfly_testkit_shared::poll::try_wait_until(
                    RELEASE,
                    "a shim to exit after its VM stopped",
                    released,
                );
                if waited.is_ok() {
                    continue;
                }
                if let Some(record) = shim::read_json::<RunRecord>(&dir.join(shim::RECORD))
                    && let Some(pid) = i32::try_from(record.child_pid)
                        .ok()
                        .and_then(rustix::process::Pid::from_raw)
                {
                    let _killed = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
                    let _ = mayfly_testkit_shared::poll::try_wait_until(
                        RELEASE,
                        "a shim to exit after its run was killed",
                        released,
                    );
                }
            }
        }
    }

    /// The repository path the registry publishes the image under.
    const IMAGE_NAME: &str = "mayfly/runner";

    /// The runner the pool's manifest pins (`manifest_text`'s; the fake guest installs any
    /// version given a well-formed checksum).
    const RUNNER: RunnerVersion = RunnerVersion::new(2, 330, 0);

    /// The host's sizing: small enough that the data plane's resource gate (I33) admits the
    /// pull, the base and a clone on a test machine's real free disk and memory, which it
    /// measures (an image of 50 GiB, a clone of 60 GiB or the default 50 GiB disk reserve would
    /// be refused `insufficient_resources` on a small CI disk).
    const HOST: &str = "[host]\nvm_slots = 2\nmacos_guests = 0\nimage_disk_gib = 1\nclone_disk_gib = 1\nreserve_disk_gib = 1\nreserve_memory_mib = 512\n";

    fn image() -> TartImage {
        TartImage::synthetic(b"ver09-runner-image", mayfly_fake_registry::GuestOs::Linux)
    }

    /// What the temporary directory's volume needs free for a placement to fit [`HOST`]; under
    /// about this much the data plane refuses it and a test would only say `failed`.
    const FREE_NEEDED: u64 = 4 << 30;

    fn need_free_space() {
        let dir = std::env::temp_dir();
        let volume = rustix::fs::statvfs(&dir).expect("statvfs");
        let free = volume.f_bavail * volume.f_frsize;
        assert!(
            free >= FREE_NEEDED,
            "not enough free disk for a placement test: {} MiB free at {}, {} MiB needed",
            free >> 20,
            dir.display(),
            FREE_NEEDED >> 20
        );
    }

    /// A Linux Tart image published at [`IMAGE_NAME`] and the registry serving it.
    fn registry() -> (TartImage, FakeRegistry) {
        need_free_space();
        let image = image();
        let registry =
            FakeRegistry::start(Images::new().publish(IMAGE_NAME, &image)).expect("a registry");
        (image, registry)
    }

    /// A complete world whose `[images]` repository is `registry`'s [`IMAGE_NAME`], whose
    /// pool's manifest (OPS-02) pins `image` there by digest, whose fake-tart registry holds
    /// `image` as `registry` serves it, and whose `mayflyd` trusts `registry`'s CA when
    /// `trusted`.
    fn serving(registry: &FakeRegistry, image: &TartImage, trusted: bool) -> World {
        let repository = format!("{}/{IMAGE_NAME}", registry.host());
        let mut world = World::build(true, true, Some((&repository, HOST)));
        // a VM of 1 GiB, the least a pool may configure, so the data plane's gate (I33), which
        // measures the machine's real available memory, admits the clone beside a busy build
        let config = std::fs::read_to_string(world.config()).expect("the config");
        assert!(config.contains("memory_mib = 4096"), "{config}");
        std::fs::write(
            world.config(),
            config.replace("memory_mib = 4096", "memory_mib = 1024"),
        )
        .expect("the config");
        world.make_places();
        world.write_manifest(&format!("{repository}@{}", image.digest()));
        seed_tart_home(&world.tart_home(), &repository, image).expect("fake-tart's registry");
        if trusted {
            let ca = world.path("registry-ca.pem");
            std::fs::write(&ca, registry.ca_pem()).expect("the CA file");
            world.trust = Some(ca);
        }
        world
    }

    fn host_of(world: &World) -> HostId {
        let host = std::fs::read_to_string(world.state().join("host-id")).expect("the host id");
        HostId::new(host.trim_end()).expect("a host id")
    }

    /// The pool's reservations on `host`, as `(pool, os)`.
    fn reservations(journal: &SqliteJournal, host: &HostId) -> Vec<(String, GuestOs)> {
        let stream = stream_of::<Host>(host.as_str()).expect("the host's stream");
        block_on(journal.read_stream(&stream, None, None))
            .expect("the host's events")
            .iter()
            .filter_map(
                |e| match decode_event::<HostEvent>(e).expect("a host event") {
                    HostEvent::SlotReserved(r) => Some((r.pool.as_str().to_owned(), r.os)),
                    _ => None,
                },
            )
            .collect()
    }

    /// The attempts the host reserved a slot for, in order.
    fn reserved_attempts(journal: &SqliteJournal, host: &HostId) -> Vec<AttemptId> {
        let stream = stream_of::<Host>(host.as_str()).expect("the host's stream");
        block_on(journal.read_stream(&stream, None, None))
            .expect("the host's events")
            .iter()
            .filter_map(
                |e| match decode_event::<HostEvent>(e).expect("a host event") {
                    HostEvent::SlotReserved(r) => Some(r.attempt_id),
                    _ => None,
                },
            )
            .collect()
    }

    /// Whether the host released the lease of `attempt`.
    fn released(journal: &SqliteJournal, host: &HostId, attempt: AttemptId) -> bool {
        let stream = stream_of::<Host>(host.as_str()).expect("the host's stream");
        block_on(journal.read_stream(&stream, None, None))
            .expect("the host's events")
            .iter()
            .any(
                |e| match decode_event::<HostEvent>(e).expect("a host event") {
                    HostEvent::SlotReleased(r) => r.attempt_id == attempt,
                    _ => false,
                },
            )
    }

    /// The events of `attempt`'s stream (none before it started).
    fn attempt_events(journal: &SqliteJournal, attempt: AttemptId) -> Vec<AttemptEvent> {
        let stream = stream_of::<Attempt>(&attempt.to_string()).expect("the attempt's stream");
        block_on(journal.read_stream(&stream, None, None))
            .map(|events| {
                events
                    .iter()
                    .map(|e| decode_event::<AttemptEvent>(e).expect("an attempt event"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The first reserved attempt that became Prepared, if any.
    fn prepared(journal: &SqliteJournal, host: &HostId) -> Option<AttemptId> {
        reserved_attempts(journal, host).into_iter().find(|a| {
            attempt_events(journal, *a)
                .iter()
                .any(|e| matches!(e, AttemptEvent::AttemptPrepared(_)))
        })
    }

    /// The events of `digest`'s placement on `host`.
    fn placement(
        journal: &SqliteJournal,
        host: &HostId,
        digest: &ImageDigest,
    ) -> Vec<PlacementEvent> {
        let stream = stream_of::<ImagePlacement>(&placement_instance(host, digest))
            .expect("the placement's stream");
        block_on(journal.read_stream(&stream, None, None))
            .map(|events| {
                events
                    .iter()
                    .map(|e| decode_event::<PlacementEvent>(e).expect("a placement event"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A run that pins the pool from its manifest at start-up (OPS-02), returned with its
    /// host once ready.
    fn pinned_run(world: &World) -> (Daemon, HostId) {
        let daemon = world.start();
        daemon.ready();
        (daemon, host_of(world))
    }

    #[test]
    fn should_materialise_the_pins_base_and_reserve_for_the_pool_when_the_registry_serves_its_image()
     {
        // given: the registry serves the image over HTTPS under a CA mayflyd trusts, fake-tart's
        // registry holds the same bytes, and the pool's manifest pins the image by digest (OPS-02)
        let (image, registry) = registry();
        let digest = ImageDigest::new(image.digest()).expect("a digest");
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let (daemon, host) = pinned_run(&world);

        // when: the placement manager places the pin and the reconciler reserves. A bounded poll
        // of `mayfly status --json` (RT-03) for the pool on this host, admitted (its terms open,
        // its base materialised) and holding a lease: the documented signal of
        // `pools[].hosts[]` (`mayfly_composition::operator::wire::PoolOnHost`). A poll, because
        // the ready line promises recovery and one terms pass, never a placement, and a
        // placement takes a pull of unknown length.
        let mut last = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            BOUND,
            "the pool admitted on the host with a lease, in mayfly status",
            || {
                last = world.pool_on(host.as_str());
                last["terms_open"] == Value::Bool(true)
                    && last["placement"] == "materialised"
                    && last["leases"].as_u64().is_some_and(|n| n >= 1)
            },
        );
        if let Err(timed_out) = waited {
            // Name what the placement ended in: a refusal `insufficient_resources` means the
            // test machine has less free disk than `HOST` needs (ver §7.5).
            let journal = open_journal(&world);
            panic!(
                "{timed_out}; status: {last}; the placement: {:?}",
                placement(&journal, &host, &digest)
            );
        }
        let exit = daemon.terminate();

        // then: the manifest was fetched over HTTPS by digest, Tart pulled and the base was
        // materialised at the pinned runner, with the launcher this mayflyd ships, measured at
        // the image's disk, and the reconciler reserved for the pool on the host
        assert_eq!(exit, Some(0));
        let bases = std::fs::read_to_string(world.state().join("images/bases.json"));
        let bases = bases.expect("the bases' record");
        let list = std::fs::read_to_string(world.launchers().join("launchers.toml"));
        let list = list.expect("the shipped list");
        let shipped = list.split('"').nth(1).expect("a SHA-256");
        assert!(bases.contains(shipped), "{bases}");
        let manifest = format!("/v2/{IMAGE_NAME}/manifests/{digest}");
        assert!(
            registry.served().contains(&Served {
                method: "GET".to_owned(),
                path: manifest,
                status: 200,
            }),
            "{:?}",
            registry.served()
        );
        let journal = open_journal(&world);
        let events = placement(&journal, &host, &digest);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PlacementEvent::ImagePulled(_))),
            "{events:?}"
        );
        let materialised: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                PlacementEvent::ImageMaterialised(m) => Some((m.runner_version, m.disk_bytes)),
                _ => None,
            })
            .collect();
        assert_eq!(
            materialised,
            [(RUNNER, Some(image.disk_bytes()))],
            "{events:?}"
        );
        assert_eq!(
            reservations(&journal, &host).first(),
            Some(&(POOL.to_owned(), GuestOs::Linux))
        );
        assert!(
            world.names().contains(&base_name(&digest, RUNNER)),
            "{:?}",
            world.names()
        );
        let commands = world.commands();
        for command in ["pull", "clone", "exec"] {
            assert!(
                commands.iter().any(|c| c == command),
                "{command}: {commands:?}"
            );
        }
    }

    #[test]
    fn should_prepare_an_attempt_for_the_pool_when_its_reservation_is_started() {
        // given: the registry serves the pool's pinned image (as above), and the pool holds one
        // VM prepared ahead of demand (`min_prepared = 1`)
        let (image, registry) = registry();
        let digest = ImageDigest::new(image.digest()).expect("a digest");
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let (daemon, host) = pinned_run(&world);

        // when: the base is materialised, the reconciler reserves and starts (P2, CP-10), and
        // the saga clones, boots and verifies over fake-tart. A bounded poll of `mayfly status
        // --json` (RT-03) for an attempt in phase `prepared` (`attempts.by_phase`, the attempts
        // projection's phase counts: `mayfly_composition::operator::wire::AttemptStatus`). A
        // poll, because the ready line promises recovery and one terms pass, never a placement
        // or a preparation, and both take a pull and a boot of unknown length.
        let mut last = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            BOUND,
            "an attempt prepared, in mayfly status",
            || {
                last = world.try_status();
                last["attempts"]["by_phase"]["prepared"]
                    .as_u64()
                    .is_some_and(|n| n >= 1)
            },
        );
        if let Err(timed_out) = waited {
            // Name where it stopped: the placement, then each reserved attempt's events.
            let journal = open_journal(&world);
            let attempts: Vec<_> = reserved_attempts(&journal, &host)
                .into_iter()
                .map(|a| (a, attempt_events(&journal, a)))
                .collect();
            panic!(
                "{timed_out}; status: {last}; the placement: {:?}; the attempts: {attempts:?}",
                placement(&journal, &host, &digest)
            );
        }
        let exit = daemon.terminate();

        // then: started by the reconciler on the pool's pin, prepared, its VM cloned from the
        // base and running, its lease still held
        assert_eq!(exit, Some(0));
        let journal = open_journal(&world);
        let attempt = prepared(&journal, &host).expect("a prepared attempt in the journal");
        let events = attempt_events(&journal, attempt);
        let started: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AttemptEvent::AttemptStarted(s) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(started.len(), 1, "{events:?}");
        assert_eq!(started[0].image_digest, digest);
        assert_eq!(started[0].pool.as_str(), POOL);
        assert!(!released(&journal, &host, attempt));
        assert!(
            world.names().contains(&started[0].vm_name.to_string()),
            "{:?}",
            world.names()
        );
        let commands = world.commands();
        for command in ["clone", "run", "exec"] {
            assert!(
                commands.iter().any(|c| c == command),
                "{command}: {commands:?}"
            );
        }
    }

    /// Quarantines the prepared attempt of `world` while no daemon runs, under `epoch`, and
    /// returns it with its VM's name.
    fn quarantine_while_stopped(world: &World, host: &HostId, epoch: Epoch) -> (AttemptId, String) {
        let attempt = prepared(&open_journal(world), host).expect("a prepared attempt");
        let store = AggregateStore::new::<ControlAggregates>(
            open_journal(world),
            FakeClock::at(Millis::new(1)),
            SeededRng::new(1),
            NoNotifier,
        )
        .expect("a store");
        let command = Command::new(
            CommandId::from_u128(0xCA5E),
            Millis::new(1),
            epoch,
            Actor::Automation { policy: "test" },
            AttemptCommand::Quarantine {
                reason: QuarantineReason::ForensicRetention,
            },
        );
        let instance = attempt.to_string();
        let saved = block_on(store.execute::<Attempt>(SaveRequest::new(&instance, command)));
        assert!(matches!(saved, Ok(Outcome::Accepted { .. })), "{saved:?}");
        let state = block_on(store.load::<Attempt>(&instance)).expect("the attempt");
        let vm = state.identity.expect("started").vm_name.to_string();
        (attempt, vm)
    }

    #[test]
    fn should_keep_the_stopped_vm_until_an_operator_resolves_when_an_attempt_was_quarantined() {
        // given: an attempt quarantined between two runs, its VM still running
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let daemon = world.start();
        let epoch = daemon.ready();
        let host = host_of(&world);
        await_attempts(&world, 1);
        assert_eq!(daemon.terminate(), Some(0));
        let (attempt, vm) = quarantine_while_stopped(&world, &host, epoch);

        // when: the next run (bounded polls of `mayfly status --json` for its open cases, and
        // of the journal for the VM's stop, which the quarantine asks for)
        let (daemon, _) = pinned_run(&world);
        let mut last = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            BOUND,
            "the quarantine's case in mayfly status, its VM stopped",
            || {
                last = world.try_status();
                last["attempts"]["quarantine_cases"][0]["attempt"] == attempt.to_string()
                    && attempt_events(&open_journal(&world), attempt)
                        .iter()
                        .any(|e| matches!(e, AttemptEvent::VmStopped(_)))
            },
        );

        // then: the VM is kept and holds its slot
        let events = attempt_events(&open_journal(&world), attempt);
        assert!(waited.is_ok(), "{waited:?}; status: {last}; {events:?}");
        let case = &last["attempts"]["quarantine_cases"][0];
        assert_eq!(case["reason"], "forensic_retention");
        assert!(world.names().contains(&vm), "{:?}", world.names());
        assert!(!released(&open_journal(&world), &host, attempt));

        // when: the operator resolves it (a bounded poll of the journal for the slot's release)
        let id = attempt.to_string();
        let resolved = world.mayfly(&["quarantine", "resolve", &id, "--delete"]);
        let waited =
            mayfly_testkit_shared::poll::try_wait_until(BOUND, "its slot released", || {
                released(&open_journal(&world), &host, attempt)
            });
        let listed = world.mayfly(&["quarantine", "list"]);
        let exit = daemon.terminate();

        // then: the VM was deleted with the proof the case recorded, and its slot is free
        let events = attempt_events(&open_journal(&world), attempt);
        assert_eq!(resolved.status.code(), Some(0), "{resolved:?}");
        assert!(waited.is_ok(), "{waited:?}; {events:?}");
        assert!(!world.names().contains(&vm), "{:?}", world.names());
        assert_eq!(
            String::from_utf8_lossy(&listed.stdout),
            "no quarantined VMs\n"
        );
        assert_eq!(exit, Some(0));
    }

    /// The fault file that holds the first `tart pull` once its effect is done (a fake-tart
    /// `hang_after_effect`): the image is in Tart's store, and the pull never answers.
    const PULL_HANGS_AFTER_EFFECT: &str = "[[rule]]\nid = \"pull-hangs\"\ncommand = \"pull\"\ntimes = 1\naction = \"hang_after_effect\"\n";

    /// The pids of the fake's logged invocations whose command is `command`, in order.
    fn invocations(world: &World, command: &str) -> Vec<u32> {
        log_records(world)
            .into_iter()
            .filter(|entry| entry["event"] == "invoke" && entry["argv"][0] == command)
            .filter_map(|entry| entry["pid"].as_u64().and_then(|p| u32::try_from(p).ok()))
            .collect()
    }

    /// Every record of the fake's invocation log.
    fn log_records(world: &World) -> Vec<Value> {
        std::fs::read_to_string(world.tart_home().join("invocations.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    /// The pid of the invocation the `pull-hangs` fault holds: the `invoke` record of the
    /// invocation (`inv`) whose `fault` record names that rule.
    fn held_pull(world: &World) -> Option<u32> {
        let records = log_records(world);
        let inv = records
            .iter()
            .find(|e| e["event"] == "fault" && e["rule"] == "pull-hangs")
            .map(|e| e["inv"].clone())?;
        records
            .iter()
            .find(|e| e["event"] == "invoke" && e["inv"] == inv)
            .and_then(|e| e["pid"].as_u64())
            .and_then(|p| u32::try_from(p).ok())
    }

    /// Whether `pid` is still that held pull: a live, non-zombie `pull` of this world's
    /// `TART_HOME` (read from `/proc`), never a process that reused its pid.
    fn still_the_held_pull(world: &World, pid: u32) -> bool {
        let proc = PathBuf::from(format!("/proc/{pid}"));
        let live = std::fs::read_to_string(proc.join("stat"))
            .ok()
            .and_then(|stat| {
                stat.rsplit_once(") ")
                    .and_then(|(_, rest)| rest.chars().next())
            })
            .is_some_and(|state| state != 'Z' && state != 'X');
        let pulls = std::fs::read(proc.join("cmdline"))
            .is_ok_and(|cmdline| cmdline.split(|b| *b == 0).nth(1) == Some(b"pull".as_slice()));
        let home = format!("TART_HOME={}", world.tart_home().display());
        let ours = std::fs::read(proc.join("environ"))
            .is_ok_and(|environ| environ.split(|b| *b == 0).any(|v| v == home.as_bytes()));
        live && pulls && ours
    }

    /// Kills the `tart pull` the fault holds, once, when dropped (dropped by the test right after
    /// it killed the first `mayflyd`, or on a panic before): SIGKILL of `mayflyd` does not reach
    /// its children, which run in process groups of their own, so the test support that keeps
    /// that child stops it. Only the pid of the fault's own invocation is killed, and only while
    /// `/proc` shows it is still that pull ([`still_the_held_pull`]).
    struct HeldPullKilled<'w>(&'w World);

    impl Drop for HeldPullKilled<'_> {
        fn drop(&mut self) {
            let Some(pid) = held_pull(self.0) else {
                return;
            };
            if !still_the_held_pull(self.0, pid) {
                return;
            }
            if let Some(raw) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
            {
                let _killed = rustix::process::kill_process(raw, rustix::process::Signal::KILL);
            }
        }
    }

    /// Whether the journal records the pull directive of `digest`'s placement sent, read by a
    /// reader of its own while the daemon runs (a busy store reads as not yet).
    fn pull_sent(world: &World, host: &HostId, digest: &ImageDigest) -> bool {
        let Ok(journal) = SqliteJournal::open(
            &world.state().join("journal.db"),
            SqliteOptions::new(Millis::new(1)),
        ) else {
            return false;
        };
        let stream = stream_of::<ImagePlacement>(&placement_instance(host, digest))
            .expect("the placement's stream");
        block_on(journal.read_stream(&stream, None, None))
            .map(|events| {
                events.iter().any(|e| {
                    matches!(
                        decode_event::<PlacementEvent>(e),
                        Ok(PlacementEvent::PlacementDirectiveSent(_))
                    )
                })
            })
            .unwrap_or(false)
    }

    /// The fault file that holds the attempt's clone once it has cloned (the base's clone of the
    /// pulled image is the first clone and passes): the VM exists, the clone never answers.
    const CLONE_HANGS_AFTER_EFFECT: &str = "[[rule]]\nid = \"attempt-clone-hangs\"\ncommand = \"clone\"\nskip = 1\ntimes = 1\naction = \"hang_after_effect\"\n";

    /// The `tart clone` the `attempt-clone-hangs` fault holds, by the pid of the fault's own
    /// invocation, SIGKILLed once when dropped: a killed `mayflyd` does not take its children
    /// with it (each runs in its own process group), so the test support that keeps it stops it.
    struct HeldClone(Option<rustix::process::Pid>);

    impl HeldClone {
        fn find(world: &World) -> Option<Self> {
            let records = log_records(world);
            let inv = records
                .iter()
                .find(|e| e["event"] == "fault" && e["rule"] == "attempt-clone-hangs")
                .map(|e| e["inv"].clone())?;
            let pid = records
                .iter()
                .find(|e| e["event"] == "invoke" && e["inv"] == inv)
                .and_then(|e| e["pid"].as_u64())
                .and_then(|p| i32::try_from(p).ok())
                .and_then(rustix::process::Pid::from_raw)?;
            Some(Self(Some(pid)))
        }
    }

    impl Drop for HeldClone {
        fn drop(&mut self) {
            if let Some(pid) = self.0.take() {
                let _killed = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }

    /// Leaves in the stopped daemon's journal what a `mayflyd` killed while its attempt saga
    /// handled an event of `stream` leaves ([`hold_leases`]).
    fn hold_the_sagas_lease(
        world: &World,
        stream: &mayfly_control::journal::StreamId,
        ttl: Millis,
    ) {
        hold_leases(
            world,
            mayfly_control::saga::SAGA,
            std::slice::from_ref(stream),
            ttl,
        );
    }

    /// Leaves in the stopped daemon's journal what a `mayflyd` killed while `consumer` handled an
    /// event of each of `streams` leaves: the consumer's live lease on them, for `ttl` from now, and
    /// nothing advanced under it. Taken through the ledger's own claim, by a consumer that starts
    /// over (registered and bootstrapped again, so the streams are marked whatever the killed one had
    /// delivered: a repeated event is judged against where its attempt is now).
    fn hold_leases(
        world: &World,
        consumer: &str,
        streams: &[mayfly_control::journal::StreamId],
        ttl: Millis,
    ) {
        use mayfly_control::delivery::{ConsumerName, DeliveryLedger as _};
        let ledger = open_journal(world)
            .ledger(mayfly_composition::clocks::AnchoredStoreClock::now_anchored());
        let consumer = ConsumerName::new(consumer).expect("a consumer's name");
        block_on(async {
            ledger.retire(&consumer).await.expect("retired");
            ledger.register(&consumer).await.expect("registered");
            let mut after = None;
            while let Some(last) = ledger
                .bootstrap(&consumer, after.as_ref(), 256)
                .await
                .expect("a bootstrap page")
            {
                after = Some(last);
            }
            for stream in streams {
                let claims = ledger
                    .claim(&consumer, ttl, 1, Some(stream))
                    .await
                    .expect("a claim");
                assert_eq!(claims.len(), 1, "the lease on {stream}");
            }
        });
    }

    /// Leaves the registration manager's leases on `attempt`'s two streams, as a `mayflyd` killed
    /// while the manager handled them does, for as long as the daemon's own last.
    fn hold_the_managers_leases(world: &World, attempt: AttemptId) {
        let instance = attempt.to_string();
        let streams = [
            stream_of::<Attempt>(&instance).expect("the attempt's stream"),
            stream_of::<mayfly_control_domain::registration::RunnerRegistration>(&instance)
                .expect("the registration's stream"),
        ];
        hold_leases(
            world,
            mayfly_control::registration::REGISTRATION_MANAGER,
            &streams,
            mayfly_composition::github::registration_delivery().lease_ttl,
        );
    }

    /// Applies `body` to `instance` of `A` in the stopped daemon's journal, as the registration
    /// manager of the run `epoch` that was killed right after it.
    fn left_by_the_manager<A>(world: &World, epoch: Epoch, instance: &str, id: u128, body: A::Body)
    where
        A: mayfly_control_domain::Aggregate,
    {
        let store = AggregateStore::new::<ControlAggregates>(
            open_journal(world),
            FakeClock::at(Millis::new(1)),
            SeededRng::new(1),
            NoNotifier,
        )
        .expect("a store");
        let actor = Actor::Automation {
            policy: mayfly_control::registration::REGISTRATION_MANAGER,
        };
        let command = Command::new(CommandId::from_u128(id), Millis::new(1), epoch, actor, body);
        let saved = block_on(store.execute::<A>(SaveRequest::new(instance, command)));
        assert!(matches!(saved, Ok(Outcome::Accepted { .. })), "{saved:?}");
    }

    /// LNK-01 (E2E-02's finding 5): a `mayflyd` SIGKILLed while its attempt saga holds its
    /// delivery lease leaves the lease live. The next run's saga cannot claim the attempt's
    /// stream until it ends, and the kick of the adoption that asked for it is used up; the
    /// attempt goes on when the lease ends, not at the consumers' coarse catch-up a minute
    /// after the ready line ([`mayfly_composition::daemon::COARSE`]).
    #[test]
    fn should_carry_the_adopted_attempt_on_when_the_killed_runs_saga_lease_ends() {
        // given: the attempt's clone in flight, its send recorded, when mayflyd is killed with
        // its saga's lease on the attempt's stream live
        const LEASE: Duration = Duration::from_secs(20);
        const AFTER_READY: Duration = Duration::from_secs(45);
        const { assert!(AFTER_READY.as_secs() < mayfly_composition::daemon::COARSE.as_secs()) };
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        std::fs::write(
            world.tart_home().join("faults.toml"),
            CLONE_HANGS_AFTER_EFFECT,
        )
        .expect("the faults");
        let _reaped = Reaped(&world);
        let (first, host) = pinned_run(&world);
        let mut held = None;
        let mut attempt = None;
        mayfly_testkit_shared::poll::wait_until(
            BOUND,
            "the attempt's clone held and its send recorded",
            || {
                held = held.take().or_else(|| HeldClone::find(&world));
                // a reader of its own while the daemon runs: a busy store reads as not yet
                let Ok(journal) = SqliteJournal::open(
                    &world.state().join("journal.db"),
                    SqliteOptions::new(Millis::new(1)),
                ) else {
                    return false;
                };
                attempt = reserved_attempts(&journal, &host).into_iter().find(|a| {
                    attempt_events(&journal, *a)
                        .iter()
                        .any(|e| matches!(e, AttemptEvent::DirectiveSent(_)))
                });
                held.is_some() && attempt.is_some()
            },
        );
        let attempt = attempt.expect("the attempt");
        first.kill();
        drop(held);
        let stream = stream_of::<Attempt>(&attempt.to_string()).expect("the attempt's stream");
        let killed = std::time::Instant::now();
        hold_the_sagas_lease(
            &world,
            &stream,
            Millis::new(u64::try_from(LEASE.as_millis()).unwrap_or(u64::MAX)),
        );

        // when
        let second = world.start();
        second.ready();
        let ready_after = killed.elapsed();
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            AFTER_READY,
            "the adopted attempt prepared, in mayfly status",
            || {
                world.try_status()["attempts"]["by_phase"]["prepared"]
                    .as_u64()
                    .is_some_and(|n| n >= 1)
            },
        );
        let prepared_after = killed.elapsed();
        let exit = second.terminate();

        // then: the run was ready while the lease lived, and the attempt went on once it ended
        assert!(
            ready_after < LEASE,
            "the lease outlived the restart: ready after {ready_after:?}"
        );
        let journal = open_journal(&world);
        let events = attempt_events(&journal, attempt);
        assert!(waited.is_ok(), "{waited:?}: {events:?}");
        assert!(
            prepared_after >= LEASE,
            "no second holder of the lease: prepared after {prepared_after:?}"
        );
        assert_eq!(exit, Some(0));
        assert_eq!(prepared(&journal, &host), Some(attempt), "{events:?}");
    }

    /// A backoff only an `expedite` ends within a test.
    const YEARS: Millis = Millis::new(315_000_000_000);

    /// Waits until the clone is sent, or the relay is backed off for longer than a minute: more
    /// than any lease (30 s), so only a refusal does that, and a draw of the full jitter over
    /// years is all but never below it.
    fn wait_until_the_relay_was_refused(world: &World, clones: impl Fn() -> usize, before: usize) {
        wait_until_refused(world, "directive_relay", clones, before);
    }

    /// The same for the consumer `name`.
    fn wait_until_refused(world: &World, name: &str, clones: impl Fn() -> usize, before: usize) {
        use mayfly_control::delivery::{ConsumerName, DeliveryLedger as _};
        let ledger = open_journal(world)
            .ledger(mayfly_composition::clocks::AnchoredStoreClock::now_anchored());
        let relay = ConsumerName::new(name).expect("the relay's name");
        mayfly_testkit_shared::poll::wait_until(
            BOUND,
            "the retried clone sent, or refused",
            || {
                clones() > before
                    || block_on(ledger.due_in(&relay))
                        .expect("due")
                        .is_some_and(|due| due > Millis::new(60_000))
            },
        );
    }

    /// When the `nth` event of `kind` in `stream` was recorded, counted from one.
    fn recorded(
        journal: &SqliteJournal,
        stream: &mayfly_control::journal::StreamId,
        kind: &str,
        nth: usize,
    ) -> Millis {
        block_on(journal.read_stream(stream, None, None))
            .expect("the stream's events")
            .iter()
            .filter(|e| e.kind.event_type == kind)
            .nth(nth - 1)
            .map(|e| e.recorded_at)
            .unwrap_or_else(|| panic!("no {kind} number {nth} in {stream}"))
    }

    /// Asserts the attempt's retried clone was sent once the `run`th recovery had completed.
    fn assert_the_retry_followed_recovery(world: &World, attempt: AttemptId, run: usize) {
        let journal = open_journal(world);
        let host = host_of(world).to_string();
        let runs = stream_of::<HostRun>(&host).expect("the host run's stream");
        let stream = stream_of::<Attempt>(&attempt.to_string()).expect("the attempt's stream");
        let completed = recorded(&journal, &runs, "recovery_completed", run);
        let sent = recorded(&journal, &stream, "directive_sent", 2);
        assert!(completed <= sent, "{completed:?} {sent:?}");
    }

    /// The attempt whose clone is held, its send recorded, and the held invocation.
    fn held_attempt(world: &World, host: &HostId) -> (AttemptId, Option<HeldClone>) {
        let mut held = None;
        let mut attempt = None;
        mayfly_testkit_shared::poll::wait_until(
            BOUND,
            "the attempt's clone held and its send recorded",
            || {
                held = held.take().or_else(|| HeldClone::find(world));
                let Ok(journal) = SqliteJournal::open(
                    &world.state().join("journal.db"),
                    SqliteOptions::new(Millis::new(1)),
                ) else {
                    return false;
                };
                attempt = reserved_attempts(&journal, host).into_iter().find(|a| {
                    attempt_events(&journal, *a)
                        .iter()
                        .any(|e| matches!(e, AttemptEvent::DirectiveSent(_)))
                });
                held.is_some() && attempt.is_some()
            },
        );
        (attempt.expect("the attempt"), held)
    }

    /// `faults` with the images impossible to list as well.
    fn and_no_image_listing(faults: &str) -> String {
        format!(
            "{faults}\n[[rule]]\nid = \"oci-list-fails\"\ncommand = \"list\"\narg0 = \"oci\"\naction = \"fail_before_effect\"\n"
        )
    }

    /// OPS-01C: the base names a clone is composed with outlive a run, so a run that only
    /// cleans up after a lost session could send a retried one. It holds it, and sends it as
    /// soon as recovery completes, not when the backoff it was held with ends.
    #[test]
    fn should_hold_a_retried_clone_when_a_later_run_only_cleans_up() {
        // given: a mayflyd that pulled the base and prepared nothing (only its own process
        // trusts the registry), then a run in this process whose attempt's clone is held before
        // it makes the VM
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let faults = world.tart_home().join("faults.toml");
        let hang = CLONE_HANGS_AFTER_EFFECT
            .replace("hang_after_effect", "hang")
            // the base's clone is behind it
            .replace("skip = 1", "skip = 0");
        let config = std::fs::read_to_string(world.config()).expect("the config");
        assert!(config.contains("min_prepared = 1"), "{config}");
        std::fs::write(
            world.config(),
            config.replace("min_prepared = 1", "min_prepared = 0"),
        )
        .expect("nothing prepared ahead");
        let oci_fails = and_no_image_listing(&hang);
        let (cut, shutdown) = (SessionCut::default(), Shutdown::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let clones = || world.commands().iter().filter(|c| *c == "clone").count();

        // when: the session is lost, the images cannot be listed in the next run, and the
        // clone is retried. The waits below block, so they run beside the daemon's thread.
        let mut ready = || {
            mayfly_testkit_shared::poll::wait_until(BOUND, "the daemon's ready report", || {
                rx.try_recv().is_ok()
            });
        };
        let (first, host) = pinned_run(&world);
        mayfly_testkit_shared::poll::wait_until(BOUND, "the base materialised", || {
            world.pool_on(host.as_str())["placement"] == "materialised"
        });
        assert_eq!(first.terminate(), Some(0));
        std::fs::write(world.config(), &config).expect("one prepared ahead");
        std::fs::write(&faults, &hang).expect("the faults");
        let before_this_process = clones();
        let seams = Seams {
            cut: cut.clone(),
            ..Seams::default()
        };
        let watch = || {
            // a failed wait stops the daemon too, or the test would never end
            let _stop = StopOnDrop(&shutdown);
            ready();
            let (attempt, held) = held_attempt(&world, &host);
            std::fs::write(&faults, &oci_fails).expect("the faults");
            seams.relay_backoff.set(YEARS);
            seams.cut.cut();
            drop(held);
            wait_until_the_relay_was_refused(&world, clones, before_this_process + 1);
            let before = clones() - before_this_process;
            // the images list again
            std::fs::write(&faults, &hang).expect("the faults");
            ready();
            mayfly_testkit_shared::poll::wait_until(BOUND, "the retried clone", || {
                clones() > before_this_process + 1
            });
            (attempt, before, clones() - before_this_process)
        };
        let (ran, seen) = std::thread::scope(|scope| {
            let watching = scope.spawn(watch);
            let ran = in_process_with(&world, &seams, &shutdown, async {}, tx);
            (ran, watching.join())
        });

        // then: no retry while recovery waited, one after it
        assert!(ran.is_ok(), "{ran:?}");
        let (attempt, waiting, after) = seen.unwrap_or_else(|_| panic!("the watcher failed"));
        assert_eq!((waiting, after), (1, 2));
        // the run that pulled the base completed a recovery too
        assert_the_retry_followed_recovery(&world, attempt, 3);
    }

    /// OPS-01C: a new process knows no base name until its first placement pass, and the relay
    /// waits for that pass before it sends what was held, or the clone would be refused and
    /// back off again.
    #[test]
    fn should_send_a_held_clone_at_once_when_mayflyd_restarted_before_the_images_were_listed() {
        // given: a mayflyd killed with its attempt's clone held before it made the VM
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let faults = world.tart_home().join("faults.toml");
        let hang = CLONE_HANGS_AFTER_EFFECT.replace("hang_after_effect", "hang");
        std::fs::write(&faults, &hang).expect("the faults");
        let (first, host) = pinned_run(&world);
        let (attempt, held) = held_attempt(&world, &host);
        first.kill();
        drop(held);
        let clones = || world.commands().iter().filter(|c| *c == "clone").count();
        let before_this_process = clones();
        std::fs::write(&faults, and_no_image_listing(&hang)).expect("the faults");
        let shutdown = Shutdown::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // its first placement pass is late, or the pass could win the race by chance
        let seams = Seams {
            late_first_pass: true,
            ..Seams::default()
        };
        seams.relay_backoff.set(YEARS);

        // when: the next process cannot list the images, retries the clone, then can
        let watch = || {
            let _stop = StopOnDrop(&shutdown);
            wait_until_the_relay_was_refused(&world, clones, before_this_process);
            let waiting = clones() - before_this_process;
            std::fs::write(&faults, &hang).expect("the faults");
            mayfly_testkit_shared::poll::wait_until(BOUND, "the daemon's ready report", || {
                rx.try_recv().is_ok()
            });
            mayfly_testkit_shared::poll::wait_until(BOUND, "the retried clone", || {
                clones() > before_this_process
            });
            (waiting, clones() - before_this_process)
        };
        let (ran, seen) = std::thread::scope(|scope| {
            let watching = scope.spawn(watch);
            let ran = in_process_with(&world, &seams, &shutdown, async {}, tx);
            (ran, watching.join())
        });

        // then
        assert!(ran.is_ok(), "{ran:?}");
        assert_eq!(seen.ok(), Some((0, 1)));
        assert_the_retry_followed_recovery(&world, attempt, 2);
    }

    /// OPS-01C: the process before may have died while it held the clone, and this one lists the
    /// images at once: it never only cleans up, and still sends what was held without waiting.
    #[test]
    fn should_send_a_held_clone_at_once_when_the_process_that_held_it_is_gone() {
        // given: a mayflyd killed with its attempt's clone held before it made the VM, then a
        // run that cannot list the images, retries the clone, holds it and stops
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let faults = world.tart_home().join("faults.toml");
        let hang = CLONE_HANGS_AFTER_EFFECT.replace("hang_after_effect", "hang");
        std::fs::write(&faults, &hang).expect("the faults");
        let (first, host) = pinned_run(&world);
        let (attempt, held) = held_attempt(&world, &host);
        first.kill();
        drop(held);
        let clones = || world.commands().iter().filter(|c| *c == "clone").count();
        let before_this_process = clones();
        std::fs::write(&faults, and_no_image_listing(&hang)).expect("the faults");
        let seams = Seams::default();
        seams.relay_backoff.set(YEARS);
        let shutdown = Shutdown::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (ran, held_back) = std::thread::scope(|scope| {
            let watching = scope.spawn(|| {
                let _stop = StopOnDrop(&shutdown);
                wait_until_the_relay_was_refused(&world, clones, before_this_process);
                clones() - before_this_process
            });
            let ran = in_process_with(&world, &seams, &shutdown, async {}, tx);
            (ran, watching.join())
        });
        assert!(ran.is_ok(), "{ran:?}");
        assert_eq!(held_back.ok(), Some(0));

        // when: the next run lists the images from its start
        std::fs::write(&faults, &hang).expect("the faults");
        let shutdown = Shutdown::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (ran, sent) = std::thread::scope(|scope| {
            let watching = scope.spawn(|| {
                let _stop = StopOnDrop(&shutdown);
                mayfly_testkit_shared::poll::wait_until(BOUND, "the daemon's ready report", || {
                    rx.try_recv().is_ok()
                });
                mayfly_testkit_shared::poll::wait_until(BOUND, "the retried clone", || {
                    clones() > before_this_process
                });
                clones() - before_this_process
            });
            let ran = in_process_with(&world, &Seams::default(), &shutdown, async {}, tx);
            (ran, watching.join())
        });

        // then
        assert!(ran.is_ok(), "{ran:?}");
        assert_eq!(sent.ok(), Some(1));
        // the run that pulled the base completed a recovery, this one the second
        assert_the_retry_followed_recovery(&world, attempt, 2);
    }

    /// OPS-01C: a session whose floor the service's records do not take is entered and makes no
    /// VM; once they take it, what was held goes out without waiting for its backoff.
    #[test]
    fn should_make_no_vm_until_the_floor_is_noted_when_the_records_cannot_be_written() {
        // given: a mayflyd killed with its attempt's clone held before it made the VM; the
        // service's records of these places, which can no longer be written
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let faults = world.tart_home().join("faults.toml");
        let hang = CLONE_HANGS_AFTER_EFFECT.replace("hang_after_effect", "hang");
        std::fs::write(&faults, &hang).expect("the faults");
        let (first, host) = pinned_run(&world);
        let (_, held) = held_attempt(&world, &host);
        first.kill();
        drop(held);
        let clones = || world.commands().iter().filter(|c| *c == "clone").count();
        let before_this_process = clones();
        let installed = installed_at(&world, world.tart_home());
        let user = world.path("home");
        {
            let writing = block_on(places::lock(&user)).expect("the lock");
            places::record(
                &writing,
                &user,
                effective_uid(),
                &installed,
                &installed,
                &host,
            )
            .expect("the records");
        }
        let staged = places::history_path(&user).with_extension("mayfly-new");
        std::fs::create_dir(&staged).expect("a folder where the new records go");
        let seams = Seams::default();
        seams.relay_backoff.set(YEARS);
        let shutdown = Shutdown::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        // when: the run retries the clone, and the records take the floor later
        let watch = || {
            let _stop = StopOnDrop(&shutdown);
            mayfly_testkit_shared::poll::wait_until(BOUND, "the daemon's ready report", || {
                rx.try_recv().is_ok()
            });
            wait_until_the_relay_was_refused(&world, clones, before_this_process);
            let waiting = clones() - before_this_process;
            let said = world.status()["run"]["unnoted"].clone();
            std::fs::remove_dir(&staged).expect("the folder gone");
            mayfly_testkit_shared::poll::wait_until(BOUND, "the retried clone", || {
                clones() > before_this_process
            });
            let after = world.status()["run"]["unnoted"].clone();
            (waiting, said, after)
        };
        let (ran, seen) = std::thread::scope(|scope| {
            let watching = scope.spawn(watch);
            let ran = in_process_installed(
                &world,
                Some(installed.clone()),
                &seams,
                &shutdown,
                async {},
                tx,
            );
            (ran, watching.join())
        });

        // then
        assert!(ran.is_ok(), "{ran:?}");
        let (waiting, said, after) = seen.expect("the watcher");
        assert_eq!(waiting, 0);
        let said = said.as_str().unwrap_or_default();
        assert!(said.contains("places.mayfly-new"), "{said}");
        assert!(said.contains("no image base is built"), "{said}");
        assert_eq!(after, Value::Null);
    }

    /// The pool's base materialised by a run now gone, then deleted, and records of the
    /// installed places that can no longer be written: the next run asks for the base again.
    /// Returns those places and what stands in the records' way.
    fn base_gone_and_records_unwritable(world: &World) -> (Whereabouts, PathBuf) {
        let config = std::fs::read_to_string(world.config()).expect("the config");
        std::fs::write(
            world.config(),
            config.replace("min_prepared = 1", "min_prepared = 0"),
        )
        .expect("nothing prepared ahead");
        let (first, host) = pinned_run(world);
        mayfly_testkit_shared::poll::wait_until(BOUND, "the base materialised", || {
            world.pool_on(host.as_str())["placement"] == "materialised"
        });
        assert_eq!(first.terminate(), Some(0));
        let listed = world.tart(&["list", "--source", "local", "--quiet"]);
        let base = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .find(|name| name.starts_with("mfb-"))
            .expect("the base")
            .to_owned();
        assert!(world.tart(&["delete", &base]).status.success());
        let installed = installed_at(world, world.tart_home());
        let user = world.path("home");
        {
            let writing = block_on(places::lock(&user)).expect("the lock");
            places::record(
                &writing,
                &user,
                effective_uid(),
                &installed,
                &installed,
                &host,
            )
            .expect("the records");
        }
        let staged = places::history_path(&user).with_extension("mayfly-new");
        std::fs::create_dir(&staged).expect("a folder where the new records go");
        (installed, staged)
    }

    /// OPS-01C: building a base clones and boots a VM, so it too waits for the floor to be noted,
    /// and goes without waiting for its backoff once it is.
    #[test]
    fn should_build_no_base_until_the_floor_is_noted_when_the_records_cannot_be_written() {
        // given: the pool's base materialised and then gone, and records of these places that can
        // no longer be written
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let (installed, staged) = base_gone_and_records_unwritable(&world);
        let clones = || world.commands().iter().filter(|c| *c == "clone").count();
        let before = clones();
        let seams = Seams::default();
        seams.placement_backoff.set(YEARS);
        let shutdown = Shutdown::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        // when: the run asks for the base again, and the records take the floor later
        let watch = || {
            let _stop = StopOnDrop(&shutdown);
            mayfly_testkit_shared::poll::wait_until(BOUND, "the daemon's ready report", || {
                rx.try_recv().is_ok()
            });
            wait_until_refused(&world, "placement_relay", clones, before);
            let waiting = clones() - before;
            std::fs::remove_dir(&staged).expect("the folder gone");
            mayfly_testkit_shared::poll::wait_until(BOUND, "the base built", || clones() > before);
            waiting
        };
        let (ran, seen) = std::thread::scope(|scope| {
            let watching = scope.spawn(watch);
            let ran = in_process_installed(
                &world,
                Some(installed.clone()),
                &seams,
                &shutdown,
                async {},
                tx,
            );
            (ran, watching.join())
        });

        // then
        assert!(ran.is_ok(), "{ran:?}");
        assert_eq!(seen.expect("the watcher"), 0);
    }

    /// OPS-01C: the process before may have been stopped while it held the base back, and this
    /// one notes the floor at once: it still sends what was held without waiting.
    #[test]
    fn should_build_the_held_base_at_once_when_the_process_that_held_it_is_gone() {
        // given: a run that asked for the base, held it for want of a noted floor, and stopped
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let (installed, staged) = base_gone_and_records_unwritable(&world);
        let clones = || world.commands().iter().filter(|c| *c == "clone").count();
        let before = clones();
        let seams = Seams::default();
        seams.placement_backoff.set(YEARS);
        let shutdown = Shutdown::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (ran, held) = std::thread::scope(|scope| {
            let watching = scope.spawn(|| {
                let _stop = StopOnDrop(&shutdown);
                wait_until_refused(&world, "placement_relay", clones, before);
                clones() - before
            });
            let ran = in_process_installed(
                &world,
                Some(installed.clone()),
                &seams,
                &shutdown,
                async {},
                tx,
            );
            (ran, watching.join())
        });
        assert!(ran.is_ok(), "{ran:?}");
        assert_eq!(held.ok(), Some(0));

        // when: the next run's records can be written from its start
        std::fs::remove_dir(&staged).expect("the folder gone");
        let shutdown = Shutdown::new();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (ran, built) = std::thread::scope(|scope| {
            let watching = scope.spawn(|| {
                let _stop = StopOnDrop(&shutdown);
                mayfly_testkit_shared::poll::wait_until(BOUND, "the base built", || {
                    clones() > before
                });
                clones() - before
            });
            let ran = in_process_installed(
                &world,
                Some(installed.clone()),
                &Seams::default(),
                &shutdown,
                async {},
                tx,
            );
            (ran, watching.join())
        });

        // then
        assert!(ran.is_ok(), "{ran:?}");
        assert!(built.is_ok());
    }

    /// OPS-01C: nor is a VM reserved, or capacity advertised, while the floor is not noted:
    /// admission is closed by the run itself, and nothing about it is journaled.
    #[test]
    fn should_reserve_nothing_until_the_floor_is_noted_when_the_records_cannot_be_written() {
        // given: the pool's base materialised and no attempt, then one to be prepared ahead, and
        // records that can no longer be written
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let config = std::fs::read_to_string(world.config()).expect("the config");
        std::fs::write(
            world.config(),
            config.replace("min_prepared = 1", "min_prepared = 0"),
        )
        .expect("nothing prepared ahead");
        let (first, host) = pinned_run(&world);
        mayfly_testkit_shared::poll::wait_until(BOUND, "the base materialised", || {
            world.pool_on(host.as_str())["placement"] == "materialised"
        });
        assert_eq!(first.terminate(), Some(0));
        std::fs::write(world.config(), &config).expect("one prepared ahead");
        let installed = installed_at(&world, world.tart_home());
        let user = world.path("home");
        {
            let writing = block_on(places::lock(&user)).expect("the lock");
            places::record(
                &writing,
                &user,
                effective_uid(),
                &installed,
                &installed,
                &host,
            )
            .expect("the records");
        }
        let staged = places::history_path(&user).with_extension("mayfly-new");
        std::fs::create_dir(&staged).expect("a folder where the new records go");
        let shutdown = Shutdown::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        // when: the run is ready, and the records take the floor later
        let watch = || {
            let _stop = StopOnDrop(&shutdown);
            mayfly_testkit_shared::poll::wait_until(BOUND, "the daemon's ready report", || {
                rx.try_recv().is_ok()
            });
            let held = world.pool_on(host.as_str())["leases"].clone();
            std::fs::remove_dir(&staged).expect("the folder gone");
            mayfly_testkit_shared::poll::wait_until(BOUND, "the reservation", || {
                !reserved_attempts(&open_journal(&world), &host).is_empty()
            });
            held
        };
        let (ran, seen) = std::thread::scope(|scope| {
            let watching = scope.spawn(watch);
            let ran = in_process_installed(
                &world,
                Some(installed.clone()),
                &Seams::default(),
                &shutdown,
                async {},
                tx,
            );
            (ran, watching.join())
        });

        // then
        assert!(ran.is_ok(), "{ran:?}");
        assert_eq!(seen.expect("the watcher"), 0);
    }

    /// OPS-01C: the pass that releases a finished VM's lease would reserve its successor, and
    /// reserves none while the floor is not noted. The run is stopped without the closing ever
    /// lifted, so every reservation in the journal is one it made under it.
    #[test]
    fn should_reserve_no_successor_when_a_vm_is_deleted_while_the_floor_is_not_noted() {
        // given: one VM prepared ahead and stopped since its mayflyd ended, and records that can
        // no longer be written
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        let (first, host) = pinned_run(&world);
        let mut prepared = None;
        mayfly_testkit_shared::poll::wait_until(BOUND, "a VM prepared ahead", || {
            let journal = open_journal(&world);
            prepared = reserved_attempts(&journal, &host)
                .into_iter()
                .find_map(|attempt| {
                    let events = attempt_events(&journal, attempt);
                    let vm = events.iter().find_map(|e| match e {
                        AttemptEvent::AttemptStarted(s) => Some(s.vm_name.to_string()),
                        _ => None,
                    })?;
                    events
                        .iter()
                        .any(|e| matches!(e, AttemptEvent::AttemptPrepared(_)))
                        .then_some((attempt, vm))
                });
            prepared.is_some()
        });
        let (attempt, vm) = prepared.expect("the prepared VM");
        assert_eq!(first.terminate(), Some(0));
        assert!(world.tart(&["stop", &vm]).status.success());
        let installed = installed_at(&world, world.tart_home());
        let user = world.path("home");
        {
            let writing = block_on(places::lock(&user)).expect("the lock");
            places::record(
                &writing,
                &user,
                effective_uid(),
                &installed,
                &installed,
                &host,
            )
            .expect("the records");
        }
        let staged = places::history_path(&user).with_extension("mayfly-new");
        std::fs::create_dir(&staged).expect("a folder where the new records go");
        let stops = Stops {
            force: Shutdown::new(),
            graceful: Shutdown::new(),
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        // when: the run deletes the VM and releases its lease, then stops gracefully
        let watch = || {
            let stop = StopOnDrop(&stops.force);
            mayfly_testkit_shared::poll::wait_until(BOUND, "the lease released", || {
                released(&open_journal(&world), &host, attempt)
            });
            stops.graceful.cancel();
            // the report's sender is dropped as the daemon ends: until then nothing forces it
            mayfly_testkit_shared::poll::wait_until(BOUND, "the run ended", || rx.is_closed());
            drop(stop);
        };
        let (ran, watched) = std::thread::scope(|scope| {
            let watching = scope.spawn(watch);
            let ran = in_process_stops(
                &world,
                Some(installed.clone()),
                &Seams::default(),
                stops.clone(),
                async {},
                tx,
            );
            (ran, watching.join())
        });

        // then
        assert_eq!(
            reserved_attempts(&open_journal(&world), &host),
            vec![attempt]
        );
        assert!(ran.is_ok(), "{ran:?}");
        assert!(watched.is_ok(), "the watcher failed");
    }

    /// DP-08, decision B (2026-12-21): a pull the killed run sent is Unknown at the restart and
    /// settled from the restart's own listing at once, not at its deadline (an hour, far past
    /// [`BOUND`]). The data plane lists an image only once its pull returned and was verified
    /// into its registry (ADR 0087), so a pull killed mid-way is settled as not applied and
    /// placed again; the listed path (settled as pulled, no directive again) is pinned in
    /// `mayfly-control`'s `tests/store/placement/restart.rs`.
    #[test]
    fn should_settle_a_pull_sent_before_a_kill_at_the_restart_and_place_the_base_when_the_listing_omits_it()
     {
        // given: the registry serves the pool's pinned image (as above), and the first `tart
        // pull` puts the image in Tart's store and then never answers (a fault)
        let (image, registry) = registry();
        let digest = ImageDigest::new(image.digest()).expect("a digest");
        let world = serving(&registry, &image, true);
        std::fs::write(
            world.tart_home().join("faults.toml"),
            PULL_HANGS_AFTER_EFFECT,
        )
        .expect("the fault file");
        let _reaped = Reaped(&world);
        let pull_killed = HeldPullKilled(&world);
        let (first, host) = pinned_run(&world);
        // The hold has landed (the fault's record in the fake's invocation log, its documented
        // signal) and the journal records the pull sent: a bounded poll of each, because the
        // ready line promises no placement.
        mayfly_testkit_shared::poll::wait_until(BOUND, "the pull held by the fault", || {
            std::fs::read_to_string(world.tart_home().join("invocations.jsonl"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|entry| entry["event"] == "fault" && entry["rule"] == "pull-hangs")
        });
        mayfly_testkit_shared::poll::wait_until(BOUND, "the pull recorded sent", || {
            pull_sent(&world, &host, &digest)
        });

        // when: mayflyd is killed mid-pull and started again; a bounded poll of `mayfly status
        // --json` (RT-03) for the pool admitted on the host (its terms open, its base
        // materialised: `pools[].hosts[]`)
        first.kill();
        drop(pull_killed);
        let second = world.start();
        let second_epoch = second.ready();
        let mut last = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            // the pull settled as not applied is asked again a minute later, in real time
            BOUND + Duration::from_secs(30),
            "the pool admitted on the host after the restart, in mayfly status",
            || {
                last = world.pool_on(host.as_str());
                last["terms_open"] == Value::Bool(true) && last["placement"] == "materialised"
            },
        );
        if let Err(timed_out) = waited {
            let journal = open_journal(&world);
            panic!(
                "{timed_out}; status: {last}; the placement: {:?}",
                placement(&journal, &host, &digest)
            );
        }
        assert_eq!(second.terminate(), Some(0));

        // then: the new run made the sent pull Unknown, its listing settled it as not applied,
        // and the pull placed again under the new run's epoch was pulled and materialised
        let journal = open_journal(&world);
        let events = placement(&journal, &host, &digest);
        let pulls: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                PlacementEvent::PlacementDirectiveIssued(i)
                    if i.directive == PlacementDirective::PullImage =>
                {
                    Some(i.directive_id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(pulls.len(), 2, "{events:?}");
        let at = |found: &dyn Fn(&PlacementEvent) -> bool| {
            events
                .iter()
                .position(found)
                .unwrap_or_else(|| panic!("an event is missing: {events:?}"))
        };
        let advanced = at(
            &|e| matches!(e, PlacementEvent::PlacementEpochAdvanced(a) if a.epoch == second_epoch),
        );
        let unknown = at(
            &|e| matches!(e, PlacementEvent::PlacementOutcomeUnknown(u) if u.directive_id == pulls[0]),
        );
        let not_applied = at(
            &|e| matches!(e, PlacementEvent::PlacementDirectiveNotApplied(n) if n.directive_id == pulls[0]),
        );
        let pulled =
            at(&|e| matches!(e, PlacementEvent::ImagePulled(p) if p.directive_id == pulls[1]));
        let materialised = at(&|e| matches!(e, PlacementEvent::ImageMaterialised(_)));
        assert!(
            advanced < unknown
                && unknown < not_applied
                && not_applied < pulled
                && pulled < materialised,
            "{events:?}"
        );
        assert_eq!(
            invocations(&world, "pull").len(),
            2,
            "{:?}",
            world.commands()
        );
    }

    /// Waits for the data plane's refusal of the pull, stops the daemon and checks that the
    /// refusal was definite (its effect failed: the manifest was not accepted, never a resource
    /// shortfall, which the host's sizing rules out), that Tart was never asked to pull and
    /// that nothing was materialised or reserved.
    fn assert_refused_before_any_pull(
        world: &World,
        daemon: Daemon,
        host: &HostId,
        digest: &ImageDigest,
    ) {
        // A bounded poll of `mayfly status --json` (RT-03) for the placement `failed`, which a
        // refused pull records in the same unit as its refusal (`pools[].hosts[].placement`),
        // because the ready line promises no placement.
        mayfly_testkit_shared::poll::wait_until(
            BOUND,
            "the placement failed by the data plane's refusal, in mayfly status",
            || world.pool_on(host.as_str())["placement"] == "failed",
        );
        assert_eq!(daemon.terminate(), Some(0));
        let journal = open_journal(world);
        let events = placement(&journal, host, digest);
        let refusals: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                PlacementEvent::PlacementDirectiveRefused(r) => Some(r.reason),
                _ => None,
            })
            .collect();
        assert_eq!(
            refusals.first(),
            Some(&RefusalReason::EffectFailed),
            "{events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(
                e,
                PlacementEvent::ImagePulled(_) | PlacementEvent::ImageMaterialised(_)
            )),
            "{events:?}"
        );
        assert!(reservations(&journal, host).is_empty());
        assert!(!world.commands().iter().any(|c| c == "pull"));
        assert!(!world.names().contains(&base_name(digest, RUNNER)));
    }

    #[test]
    fn should_pull_nothing_when_mayflyd_does_not_trust_the_registrys_ca() {
        // given: the same registry and pin, but mayflyd trusts only the system's roots
        let (image, registry) = registry();
        let digest = ImageDigest::new(image.digest()).expect("a digest");
        let world = serving(&registry, &image, false);

        // when
        let (daemon, host) = pinned_run(&world);

        // then: the handshake failed before any request, so the pull was refused before Tart
        assert_refused_before_any_pull(&world, daemon, &host, &digest);
        assert!(registry.served().is_empty(), "{:?}", registry.served());
    }

    #[test]
    fn should_pull_nothing_when_the_registry_serves_other_bytes_at_the_pinned_digest() {
        // given: a trusted registry that answers the pinned digest with another image's
        // manifest (a tampered or substituted manifest); fake-tart's registry holds the pinned
        // image, so only the data plane's own check of the bytes against the digest stops it
        let pinned = image();
        let other = TartImage::synthetic(b"ver09-substitute", mayfly_fake_registry::GuestOs::Linux);
        let digest = ImageDigest::new(pinned.digest()).expect("a digest");
        let registry = FakeRegistry::start(Images::new().publish(IMAGE_NAME, &other).serve_at(
            IMAGE_NAME,
            pinned.digest(),
            other.manifest(),
        ))
        .expect("a registry");
        let world = serving(&registry, &pinned, true);

        // when
        let (daemon, host) = pinned_run(&world);

        // then: the manifest was served (200), and refused for its bytes before any pull
        assert_refused_before_any_pull(&world, daemon, &host, &digest);
        let manifest = format!("/v2/{IMAGE_NAME}/manifests/{digest}");
        assert!(
            registry.served().contains(&Served {
                method: "GET".to_owned(),
                path: manifest,
                status: 200,
            }),
            "{:?}",
            registry.served()
        );
    }

    // ---- terminal mode (RT-05a) -----------------------------------------------------------

    /// The fault file that holds every `tart stop` (a fake-tart `hang`, ADR 0023): a retired
    /// VM's stop never ends, so the graceful stop waits.
    const STOP_HANGS: &str =
        "[[rule]]\nid = \"stop-hangs\"\ncommand = \"stop\"\naction = \"hang\"\n";

    /// Removes the fake's fault file when dropped (declared after [`Reaped`], so dropped before
    /// it): no `tart stop` of the reaping may hang.
    struct Unfaulted<'w>(&'w World);

    impl Drop for Unfaulted<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.tart_home().join("faults.toml"));
        }
    }

    /// A world serving the pool's pinned image (as [`serving`]), whose pool keeps
    /// `min_prepared` VMs ahead of demand on a host with a slot more (a foreign VM a test makes
    /// takes one), with `[shutdown] busy_wait` when given.
    fn terminal(
        registry: &FakeRegistry,
        image: &TartImage,
        min_prepared: u32,
        busy_wait: Option<&str>,
    ) -> World {
        let world = serving(registry, image, true);
        let config = std::fs::read_to_string(world.config()).expect("the config");
        assert!(config.contains("min_prepared = 1"), "{config}");
        assert!(config.contains("vm_slots = 2"), "{config}");
        let mut config = config
            .replace(
                "min_prepared = 1",
                &format!("min_prepared = {min_prepared}"),
            )
            .replace("vm_slots = 2", &format!("vm_slots = {}", min_prepared + 1));
        if let Some(wait) = busy_wait {
            config.push_str(&format!("\n[shutdown]\nbusy_wait = \"{wait}\"\n"));
        }
        std::fs::write(world.config(), config).expect("the config");
        world.config_mode(0o644);
        world
    }

    /// Starts `mayflyd` as [`World::start`] does, with its stderr lines sent to the returned
    /// channel (read to the end even once the channel is dropped, so the pipe never fills).
    fn start_capturing(world: &World) -> (Daemon, mpsc::Receiver<String>) {
        use std::io::BufRead as _;
        let mut child = world
            .mayflyd(&["--config", &world.config().display().to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start mayflyd");
        let forward = |stream: Box<dyn std::io::Read + Send>| {
            let (lines, received) = mpsc::channel();
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let _ = lines.send(line);
                }
            });
            received
        };
        let received = forward(Box::new(child.stdout.take().expect("stdout")));
        let errors = forward(Box::new(child.stderr.take().expect("stderr")));
        (Daemon { child, received }, errors)
    }

    impl Daemon {
        /// Ctrl-C: SIGINT to this test's own daemon, by its pid.
        fn interrupt(&self) {
            let pid = rustix::process::Pid::from_child(&self.child);
            rustix::process::kill_process(pid, rustix::process::Signal::INT).expect("SIGINT");
        }

        /// The exit code, waiting for the exit by a bounded poll; on a timeout, the world's
        /// status names where the stop is.
        fn exited(&mut self, world: &World, what: &str) -> Option<i32> {
            let mut status = None;
            let waited = mayfly_testkit_shared::poll::try_wait_until(BOUND, what, || {
                status = self.child.try_wait().expect("try_wait");
                status.is_some()
            });
            if let Err(timed_out) = waited {
                let opened = open_journal(world);
                let attempts: Vec<_> = reserved_attempts(&opened, &host_of(world))
                    .into_iter()
                    .map(|a| (a, attempt_events(&opened, a)))
                    .collect();
                let stream = stream_of::<Host>(host_of(world).as_str()).expect("the stream");
                let hosted: Vec<HostEvent> = block_on(opened.read_stream(&stream, None, None))
                    .expect("the host's events")
                    .iter()
                    .map(|e| decode_event::<HostEvent>(e).expect("a host event"))
                    .collect();
                panic!(
                    "{timed_out}; status: {}; the attempts: {attempts:?}; the host: {hosted:?}",
                    world.try_status()
                );
            }
            status.and_then(|s| s.code())
        }
    }

    /// The live attempts by phase in `mayfly status --json` (RT-03's `attempts.by_phase`).
    fn live(status: &Value) -> (u64, u64) {
        let count = |phase: &str| status["attempts"]["by_phase"][phase].as_u64().unwrap_or(0);
        let prepared = count("prepared");
        let preparing: u64 = ["reserved", "cloning", "booting", "verifying", "backoff"]
            .iter()
            .map(|p| count(p))
            .sum();
        (prepared, prepared + preparing)
    }

    /// Waits, by a bounded poll of `mayfly status --json` (the ready line promises no
    /// preparation), for `alive` attempts of which at least one is prepared.
    fn await_attempts(world: &World, alive: u64) -> Value {
        let mut last = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            BOUND,
            "attempts alive with one prepared, in mayfly status",
            || {
                last = world.try_status();
                let (prepared, live) = live(&last);
                prepared >= 1 && live >= alive
            },
        );
        if let Err(timed_out) = waited {
            let opened = open_journal(world);
            let host = host_of(world);
            let stream = stream_of::<Host>(host.as_str()).expect("the host's stream");
            let events: Vec<HostEvent> = block_on(opened.read_stream(&stream, None, None))
                .expect("the host's events")
                .iter()
                .map(|e| decode_event::<HostEvent>(e).expect("a host event"))
                .collect();
            panic!("{timed_out}; status: {last}; the host: {events:?}");
        }
        last
    }

    /// Waits for the hold on `tart stop` to land: the fault's record in the fake's invocation
    /// log, which fake-tart writes when the hang takes effect (its documented signal).
    fn await_stop_held(world: &World) {
        mayfly_testkit_shared::poll::wait_until(
            BOUND,
            "a retired VM's tart stop held by the fault",
            || {
                std::fs::read_to_string(world.tart_home().join("invocations.jsonl"))
                    .unwrap_or_default()
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .any(|entry| entry["event"] == "fault" && entry["rule"] == "stop-hangs")
            },
        );
    }

    /// The first line on the daemon's stderr that contains `needle`, read by a bounded poll.
    fn await_line(errors: &mpsc::Receiver<String>, needle: &str) -> String {
        let mut found = None;
        mayfly_testkit_shared::poll::wait_until(BOUND, "the line on mayflyd's stderr", || {
            found = errors.try_iter().find(|line| line.contains(needle));
            found.is_some()
        });
        found.unwrap_or_default()
    }

    /// The VM names `tart delete` was asked for, from the fake's invocation log.
    fn deleted(world: &World) -> Vec<String> {
        std::fs::read_to_string(world.tart_home().join("invocations.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["event"] == "invoke" && entry["argv"][0] == "delete")
            .flat_map(|entry| {
                entry["argv"]
                    .as_array()
                    .map(|argv| {
                        argv.iter()
                            .skip(1)
                            .filter_map(|a| a.as_str().map(str::to_owned))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
            .collect()
    }

    /// Each started attempt's VM name and the reason it was retired, if it was.
    fn retirements(journal: &SqliteJournal, host: &HostId) -> Vec<(String, Option<RetireReason>)> {
        reserved_attempts(journal, host)
            .into_iter()
            .filter_map(|a| {
                let events = attempt_events(journal, a);
                let vm = events.iter().find_map(|e| match e {
                    AttemptEvent::AttemptStarted(s) => Some(s.vm_name.to_string()),
                    _ => None,
                })?;
                let reason = events.iter().find_map(|e| match e {
                    AttemptEvent::AttemptRetired(r) => Some(r.reason),
                    _ => None,
                });
                Some((vm, reason))
            })
            .collect()
    }

    #[test]
    fn should_delete_the_idle_vms_and_exit_when_ctrl_c_is_pressed_once() {
        // given: the pool keeps two VMs ahead of demand, one prepared and the other idle (still
        // preparing, or prepared too by the time the status reads it), beside the pin's base, a
        // foreign VM and an `mf-*` VM no record names
        let (image, registry) = registry();
        let digest = ImageDigest::new(image.digest()).expect("a digest");
        let world = terminal(&registry, &image, 2, None);
        let _reaped = Reaped(&world);
        assert!(world.tart(&["create", "foreign-vm"]).status.success());
        let (mut daemon, errors) = start_capturing(&world);
        daemon.ready();
        let host = host_of(&world);
        assert!(world.tart(&["create", "mf-leftover"]).status.success());
        let before = await_attempts(&world, 2);

        // when: Ctrl-C once
        daemon.interrupt();
        let exit = daemon.exited(&world, "mayflyd to exit after one Ctrl-C");

        // then: a clean exit; every VM of ours retired `drain` and deleted, nothing else
        // deleted; the run ended clean, the lock released, no warning printed
        assert_eq!(exit, Some(0), "status before the Ctrl-C: {before}");
        let opened = open_journal(&world);
        let retired = retirements(&opened, &host);
        assert!(retired.len() >= 2, "{retired:?}");
        for (vm, reason) in &retired {
            assert_eq!(*reason, Some(RetireReason::Drain), "{vm}: {retired:?}");
        }
        let ours: Vec<String> = retired.into_iter().map(|(vm, _)| vm).collect();
        let names = world.names();
        assert!(names.iter().all(|n| !ours.contains(n)), "left: {names:?}");
        assert!(names.contains(&base_name(&digest, RUNNER)), "{names:?}");
        assert!(names.contains(&"foreign-vm".to_owned()), "{names:?}");
        assert!(names.contains(&"mf-leftover".to_owned()), "{names:?}");
        let deleted = deleted(&world);
        assert!(deleted.iter().all(|vm| ours.contains(vm)), "{deleted:?}");
        drop(opened);
        let (events, _, _) = journal(&world);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, HostRunEvent::ShutdownStarted(_))),
            "{events:?}"
        );
        assert!(
            StateDirLock::acquire(&world.state()).is_ok(),
            "the lock is released"
        );
        let printed: Vec<String> = errors.try_iter().collect();
        assert!(
            !printed.iter().any(|l| l.contains("Ctrl-C again")),
            "{printed:?}"
        );
    }

    #[test]
    fn should_force_p24_when_ctrl_c_is_pressed_a_third_time_during_the_wait() {
        // given: one VM prepared, and every `tart stop` held, so the graceful stop waits
        let (image, registry) = registry();
        let world = terminal(&registry, &image, 1, None);
        let _reaped = Reaped(&world);
        let _unfaulted = Unfaulted(&world);
        let (mut daemon, errors) = start_capturing(&world);
        daemon.ready();
        let host = host_of(&world);
        await_attempts(&world, 1);
        std::fs::write(world.tart_home().join("faults.toml"), STOP_HANGS).expect("the faults");

        // when: Ctrl-C, its stop held; Ctrl-C again, read the warning; then a third time
        daemon.interrupt();
        await_stop_held(&world);
        daemon.interrupt();
        let warning = await_line(&errors, "Ctrl-C again");
        daemon.interrupt();
        let exit = daemon.exited(&world, "mayflyd to exit after the third Ctrl-C");

        // then: the warning names the next Ctrl-C; the stop is P24: a clean exit, the run's
        // end recorded, the retired VM left running under its shim with its retirement
        // recorded, nothing deleted
        assert!(warning.contains("press Ctrl-C again"), "{warning}");
        assert_eq!(exit, Some(0));
        let opened = open_journal(&world);
        let retired = retirements(&opened, &host);
        let (vm, reason) = retired.first().cloned().expect("a started attempt");
        assert_eq!(reason, Some(RetireReason::Drain), "{retired:?}");
        assert!(world.names().contains(&vm), "{:?}", world.names());
        assert!(deleted(&world).is_empty(), "{:?}", deleted(&world));
        drop(opened);
        let (events, _, _) = journal(&world);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, HostRunEvent::ShutdownStarted(_))),
            "{events:?}"
        );

        // and then: the next start adopts the retirement it left and finishes it (CP-04D): the
        // adoption makes the stop the old run sent Unknown, the inventory finds the VM still
        // running, so the stop is sent again, then the delete. Its ready line promises the
        // adoption, not how far the stop got by then (a read of `retiring` right after it raced
        // the stop sent again), so the end is waited for by `mayfly status --json`'s
        // `attempts.by_phase`, then read from the journal once the daemon is stopped.
        std::fs::remove_file(world.tart_home().join("faults.toml")).expect("the faults");
        let next = world.start();
        let epoch = next.ready();
        let finished = await_retirement_finished(&world);
        assert_eq!(next.terminate(), Some(0), "{finished}");
        let opened = open_journal(&world);
        let events = events_of_vm(&opened, &host, &vm);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AttemptEvent::AttemptAdopted(a) if a.epoch == epoch)),
            "adopted by the next run: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AttemptEvent::AttemptClosed(_))),
            "closed: {events:?}"
        );
        let retired = retirements(&opened, &host);
        assert!(
            retired.contains(&(vm.clone(), Some(RetireReason::Drain))),
            "{retired:?}"
        );
        assert!(!world.names().contains(&vm), "{:?}", world.names());
        assert!(deleted(&world).contains(&vm), "{:?}", deleted(&world));
    }

    /// Waits, by a bounded poll of `mayfly status --json`'s `attempts.by_phase`, until an
    /// attempt is closed and none is retiring or deleting: the only retired attempt's
    /// retirement finished.
    fn await_retirement_finished(world: &World) -> Value {
        let mut last = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            BOUND,
            "the adopted retirement finished, in mayfly status",
            || {
                last = world.try_status();
                let count = |phase: &str| last["attempts"]["by_phase"][phase].as_u64();
                count("closed").is_some_and(|n| n >= 1)
                    && count("retiring").unwrap_or(0) == 0
                    && count("deleting").unwrap_or(0) == 0
            },
        );
        if let Err(timed_out) = waited {
            panic!("{timed_out}; status: {last}");
        }
        last
    }

    /// The events of the attempt whose VM is `vm`.
    fn events_of_vm(journal: &SqliteJournal, host: &HostId, vm: &str) -> Vec<AttemptEvent> {
        reserved_attempts(journal, host)
            .into_iter()
            .map(|a| attempt_events(journal, a))
            .find(|events| {
                events.iter().any(
                    |e| matches!(e, AttemptEvent::AttemptStarted(s) if s.vm_name.to_string() == vm),
                )
            })
            .unwrap_or_else(|| panic!("no attempt of {vm}"))
    }

    #[test]
    fn should_take_p24_when_the_busy_wait_runs_out() {
        // given: one VM prepared, every `tart stop` held before the Ctrl-C, and a busy wait of
        // fifteen seconds: the retirement and the held stop land well within it (they take
        // about a second over fake-tart). Failure mode: on a machine slower than that, the wait
        // runs out before the retirement is recorded and the `drain` assertion below fails.
        let (image, registry) = registry();
        let world = terminal(&registry, &image, 1, Some("15s"));
        let _reaped = Reaped(&world);
        let _unfaulted = Unfaulted(&world);
        let (mut daemon, errors) = start_capturing(&world);
        daemon.ready();
        let host = host_of(&world);
        await_attempts(&world, 1);
        std::fs::write(world.tart_home().join("faults.toml"), STOP_HANGS).expect("the faults");

        // when: Ctrl-C once, and nothing more
        daemon.interrupt();
        await_stop_held(&world);
        let exit = daemon.exited(&world, "mayflyd to exit once its busy wait ran out");

        // then: P24: a clean exit with the run's end recorded, the retired VM left running
        // under its shim with its retirement recorded for the next start, no warning printed
        assert_eq!(exit, Some(0));
        let opened = open_journal(&world);
        let retired = retirements(&opened, &host);
        let (vm, reason) = retired.first().cloned().expect("a started attempt");
        assert_eq!(reason, Some(RetireReason::Drain), "{retired:?}");
        assert!(world.names().contains(&vm), "{:?}", world.names());
        assert!(deleted(&world).is_empty(), "{:?}", deleted(&world));
        drop(opened);
        let (events, _, _) = journal(&world);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, HostRunEvent::ShutdownStarted(_))),
            "{events:?}"
        );
        let printed: Vec<String> = errors.try_iter().collect();
        assert!(
            !printed.iter().any(|l| l.contains("Ctrl-C again")),
            "{printed:?}"
        );
    }

    /// The registration events of `attempt` (none before its registration was requested).
    fn registration_events(
        journal: &SqliteJournal,
        attempt: AttemptId,
    ) -> Vec<mayfly_control_domain::registration::RegistrationEvent> {
        let stream = stream_of::<mayfly_control_domain::registration::RunnerRegistration>(
            &attempt.to_string(),
        )
        .expect("the registration's stream");
        block_on(journal.read_stream(&stream, None, None))
            .map(|events| {
                events
                    .iter()
                    .map(|e| decode_event(e).expect("a registration event"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// How long the chain up to the launch may take (the pull, the preparation, the offer, the
    /// grant, the mint), within the test runner's own bound (two minutes).
    const TO_LAUNCH: Duration = Duration::from_secs(100);

    /// The SHA-256 of every stdin the fake's guests read (each VM record's `guest_launches`):
    /// the launcher's verify nonces and any config a launch delivered.
    fn guest_stdins(world: &World) -> Vec<String> {
        let dir = world.tart_home().join("vms");
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .filter_map(|p| std::fs::read(p).ok())
            .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .flat_map(|record| {
                record["guest_launches"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|l| l["stdin_sha256"].as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn sha256_hex(text: &str) -> String {
        use sha2::Digest as _;
        sha2::Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn should_mint_once_and_deliver_the_config_to_the_guest_when_an_acquired_job_activates_an_attempt()
     {
        // given: the registry serves the pool's pinned image (as above); the App's organisation
        // offers a job for the pool (GHES's flow), which the listener acquires: a trusted job
        // waiting, for which the reconciler grants a prepared attempt (CP-09)
        use mayfly_control_domain::registration::RegistrationEvent;
        use mayfly_control_domain::scaleset::ScaleSetEvent;
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        let _reaped = Reaped(&world);
        github.fake.queue_job(pool_job(9));
        let (daemon, host) = pinned_run(&world);

        // when: the listener records the offer's message and acquires the job; the activated
        // attempt's runner is minted, and its config crosses the link to the guest launcher's
        // stdin (LNK-02). Its removal on retirement is not driven here: nothing retires a
        // listening attempt under `mayflyd` within the test's bound (no data-plane source of
        // `RunnerExited` yet, and the online deadline is two minutes); `mayfly-cli`'s end-to-end
        // `terminal_stop` drives it, and CP-05's component tests pin P11
        let delivered = |stdins: &[String]| {
            github
                .fake
                .issued_tokens()
                .iter()
                .map(|t| sha256_hex(t))
                .any(|digest| stdins.contains(&digest))
        };
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            TO_LAUNCH,
            "a config minted and delivered to the guest, at the fakes",
            || github.fake.counts().jit_configs >= 1 && delivered(&guest_stdins(&world)),
        );
        if let Err(timed_out) = waited {
            panic!(
                "{timed_out}; counts: {:?}; delivered: {}; status: {}",
                github.fake.counts(),
                delivered(&guest_stdins(&world)),
                world.try_status()
            );
        }
        let exit = daemon.terminate();

        // then: the offer recorded and acquired; one mint, recorded issued once, its config
        // delivered to one guest's stdin once; no secret in what the daemon wrote or ran
        assert_eq!(exit, Some(0));
        assert_eq!(github.fake.counts().jit_configs, 1, "minted once (I19)");
        let journal = open_journal(&world);
        let set_events = scale_set_events(&journal, POOL);
        for (what, seen) in [
            (
                "a message recorded",
                set_events
                    .iter()
                    .any(|e| matches!(e, ScaleSetEvent::MessageRecorded(_))),
            ),
            (
                "an acquire observed",
                set_events
                    .iter()
                    .any(|e| matches!(e, ScaleSetEvent::AcquireObserved(_))),
            ),
        ] {
            assert!(seen, "{what}: {set_events:?}");
        }
        let registrations: Vec<Vec<RegistrationEvent>> = reserved_attempts(&journal, &host)
            .into_iter()
            .map(|a| registration_events(&journal, a))
            .filter(|events| !events.is_empty())
            .collect();
        assert_eq!(registrations.len(), 1, "{registrations:?}");
        let issued = registrations[0]
            .iter()
            .filter(|e| matches!(e, RegistrationEvent::RegistrationIssued(_)))
            .count();
        assert_eq!(issued, 1, "{registrations:?}");
        let stdins = guest_stdins(&world);
        let deliveries = github
            .fake
            .issued_tokens()
            .iter()
            .map(|t| sha256_hex(t))
            .map(|digest| stdins.iter().filter(|s| **s == digest).count())
            .sum::<usize>();
        assert_eq!(deliveries, 1, "one config reached one guest's stdin, once");
        assert_no_secret(&daemon_output(&world), &github);
        let tart_log = std::fs::read_to_string(world.tart_home().join("invocations.jsonl"))
            .unwrap_or_default();
        assert_no_secret(&tart_log, &github);
    }

    // ---- trust on github.com (GH-08) -------------------------------------------------------

    /// Waits, by a bounded poll of the fake's counts and the journal, for `done`; on a timeout
    /// names what the daemon, the fake and the stream showed.
    fn await_trust(
        world: &World,
        github: &ServedGithub,
        what: &str,
        done: impl Fn(&mayfly_fake_github::Counts, &[(u64, TrustRefusal)]) -> bool,
    ) {
        let waited = mayfly_testkit_shared::poll::try_wait_until(TO_LAUNCH, what, || {
            done(&github.fake.counts(), &refusals(&open_journal(world), POOL))
        });
        if let Err(timed_out) = waited {
            panic!(
                "{timed_out}; counts: {:?}; refusals: {:?}; status: {}; daemon: {}",
                github.fake.counts(),
                refusals(&open_journal(world), POOL),
                world.try_status(),
                daemon_output(world)
            );
        }
    }

    fn sorted(mut refused: Vec<(u64, TrustRefusal)>) -> Vec<(u64, TrustRefusal)> {
        refused.sort_by_key(|(run, _)| *run);
        refused
    }

    #[test]
    fn should_mint_only_for_the_trusted_job_when_a_forks_run_is_assigned_beside_it() {
        // given: github.com's direct flow; the pool allows `example-org/app`, behind a runner
        // group that admits public repositories; a fork's pull request and a push to it are
        // assigned together
        use mayfly_control_domain::scaleset::ScaleSetEvent;
        let (image, registry) = registry();
        let github = ServedGithub::start(direct_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        world.configure("", "allowed_repositories = [\"example-org/app\"]");
        let _reaped = Reaped(&world);
        github
            .fake
            .queue_job(direct_job(21, "app", "pull_request", "contributor/app"));
        github.fake.queue_job(direct_job(20, "app", "push", ""));
        let (daemon, _host) = pinned_run(&world);

        // when: both looked up; the push's runner minted
        await_trust(
            &world,
            &github,
            "the fork refused and the push minted",
            |c, r| c.jit_configs >= 1 && !r.is_empty(),
        );
        let exit = daemon.terminate();

        // then: one mint, for the trusted job only; the fork refused as one and journaled;
        // nothing cancelled without the option
        assert_eq!(exit, Some(0));
        assert_eq!(
            github.fake.counts().jit_configs,
            1,
            "no runner for the fork"
        );
        assert_eq!(github.fake.counts().run_cancels, 0);
        let journal = open_journal(&world);
        assert_eq!(refusals(&journal, POOL), [(21, TrustRefusal::Fork)]);
        let trusted: Vec<u64> = scale_set_events(&journal, POOL)
            .into_iter()
            .filter_map(|e| match e {
                ScaleSetEvent::AssignedJobTrusted(t) => Some(t.job.run_id.0),
                _ => None,
            })
            .collect();
        assert_eq!(trusted, [20]);
        // the GH-08 smoke for the subscriber (RT-04): the refusal reached stderr, one JSON line
        let out = daemon_output(&world);
        let refused = out
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|line| line["event"] == "job_refused")
            .unwrap_or_else(|| panic!("no job_refused in: {out}"));
        assert_eq!(
            (&refused["level"], &refused["run_id"], &refused["reason"]),
            (&"WARN".into(), &21.into(), &"fork".into()),
            "{refused}"
        );
        assert_no_secret(&out, &github);
    }

    #[test]
    fn should_cancel_each_refused_run_and_mint_for_the_trusted_job_when_cancel_refused_runs_is_on()
    {
        // given: `cancel_refused_runs`; a job whose lookup is answered 404, then a fork's run
        // and an unlisted repository's push, then a push to the allowed repository
        let (image, registry) = registry();
        let github = ServedGithub::start(direct_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        world.configure(
            "",
            "allowed_repositories = [\"example-org/app\"]\ncancel_refused_runs = true",
        );
        let _reaped = Reaped(&world);
        github.fake.fail_next(
            mayfly_fake_github::Route::WorkflowRun,
            mayfly_fake_github::Fault::status(404),
        );
        github.fake.queue_job(direct_job(30, "app", "push", ""));
        let (daemon, _host) = pinned_run(&world);

        // when: each refused and its run cancelled, one after the other; then the push
        await_trust(
            &world,
            &github,
            "the failed lookup refused and cancelled",
            |c, r| c.run_cancels >= 1 && r.len() == 1,
        );
        github
            .fake
            .queue_job(direct_job(31, "app", "pull_request", "contributor/app"));
        github.fake.queue_job(direct_job(32, "other", "push", ""));
        await_trust(
            &world,
            &github,
            "the fork and the unlisted refused and cancelled",
            |c, r| c.run_cancels >= 3 && r.len() == 3,
        );
        github.fake.queue_job(direct_job(33, "app", "push", ""));
        await_trust(&world, &github, "the push minted", |c, _| {
            c.jit_configs >= 1
        });
        let exit = daemon.terminate();

        // then: three refusals, each run cancelled once and its answer journaled once; one mint,
        // for the trusted job
        assert_eq!(exit, Some(0));
        let journal = open_journal(&world);
        assert_eq!(
            sorted(refusals(&journal, POOL)),
            [
                (30, TrustRefusal::LookupFailed),
                (31, TrustRefusal::Fork),
                (32, TrustRefusal::RepositoryNotAllowed)
            ]
        );
        let answered: Vec<u64> = scale_set_events(&journal, POOL)
            .into_iter()
            .filter_map(|e| match e {
                mayfly_control_domain::scaleset::ScaleSetEvent::CancelAnswered(c) => {
                    Some(c.job.run_id.0)
                }
                _ => None,
            })
            .collect();
        assert_eq!(sorted_ids(answered), [30, 31, 32]);
        assert_eq!(github.fake.counts().run_cancels, 3);
        assert_eq!(github.fake.counts().jit_configs, 1);
        assert_no_secret(&daemon_output(&world), &github);
    }

    fn sorted_ids(mut ids: Vec<u64>) -> Vec<u64> {
        ids.sort_unstable();
        ids
    }

    // ---- a runner's exit (DP-09) -----------------------------------------------------------

    /// What the runner tests may take, within the test runner's own bound (two minutes).
    const RUNNER_TEST: Duration = Duration::from_secs(115);

    /// What is left of [`RUNNER_TEST`] since `started`.
    fn left(started: std::time::Instant) -> Duration {
        RUNNER_TEST.saturating_sub(started.elapsed())
    }

    /// The fake-tart rule that makes every launched runner run for `job_ms` and exit 0 (the
    /// launcher's `job_ms`, `mayfly-fake-tart`'s `guest`).
    fn runner_rule(job_ms: u64) -> String {
        format!(
            "[[rule]]\nid = \"runner-job\"\ncommand = \"exec\"\narg0 = \"{}\"\njob_ms = {job_ms}\n",
            mayfly_adapter_tart::guest::LAUNCHER
        )
    }

    /// The attempt whose runner was launched, and its VM.
    struct Launched {
        attempt: AttemptId,
        vm: String,
    }

    /// Waits, by a bounded poll of the journal, for an attempt of `host` that recorded `wanted`;
    /// on a timeout, the world's status and the attempts' events name where it stopped.
    fn await_attempt(
        world: &World,
        host: &HostId,
        bound: Duration,
        what: &str,
        wanted: impl Fn(&AttemptEvent) -> bool,
    ) -> Launched {
        let mut found = None;
        let waited = mayfly_testkit_shared::poll::try_wait_until(bound, what, || {
            let journal = open_journal(world);
            found = reserved_attempts(&journal, host).into_iter().find_map(|a| {
                let events = attempt_events(&journal, a);
                events.iter().any(&wanted).then(|| {
                    let vm = events.iter().find_map(|e| match e {
                        AttemptEvent::AttemptStarted(s) => Some(s.vm_name.to_string()),
                        _ => None,
                    });
                    Launched {
                        attempt: a,
                        vm: vm.unwrap_or_default(),
                    }
                })
            });
            found.is_some()
        });
        if let Err(timed_out) = waited {
            let journal = open_journal(world);
            let attempts: Vec<_> = reserved_attempts(&journal, host)
                .into_iter()
                .map(|a| (a, attempt_events(&journal, a)))
                .collect();
            panic!(
                "{timed_out}; status: {}; the attempts: {attempts:?}",
                world.try_status()
            );
        }
        found.expect("found")
    }

    /// The id the fake gave the runner registered under `name`.
    fn runner_named(github: &ServedGithub, name: &str) -> u64 {
        github
            .fake
            .world()
            .runners
            .values()
            .find(|r| r.name == name)
            .map(|r| r.id)
            .unwrap_or_else(|| panic!("no runner named {name}: {:?}", github.fake.world().runners))
    }

    fn exits(journal: &SqliteJournal, attempt: AttemptId) -> usize {
        attempt_events(journal, attempt)
            .iter()
            .filter(|e| matches!(e, AttemptEvent::RunnerExited(_)))
            .count()
    }

    /// How long until the first stream of `consumer` that a run left leased (or backed off) in
    /// the stopped daemon's journal can be claimed; `None` when it left none. The ledger answers
    /// with the soonest of all its streams, so every stream that can be claimed now is claimed
    /// for an hour first, and handed back after the question.
    fn leased_for(world: &World, consumer: &str) -> Option<Millis> {
        use mayfly_control::delivery::{ConsumerName, DeliveryLedger as _};
        const HOUR: Millis = Millis::new(3_600_000);
        let ledger = open_journal(world)
            .ledger(mayfly_composition::clocks::AnchoredStoreClock::now_anchored());
        let consumer = ConsumerName::new(consumer).expect("a consumer's name");
        block_on(async {
            let free = ledger
                .claim(&consumer, HOUR, 1_000, None)
                .await
                .expect("claims");
            let due = ledger.due_in(&consumer).await.expect("the ledger");
            for claim in &free {
                ledger.release(claim, None).await.expect("released");
            }
            due.filter(|due| due.get() < HOUR.get() / 2)
        })
    }

    #[test]
    fn should_leave_no_lease_when_a_run_ends_while_github_is_slow() {
        // given: a launched runner, the registration manager's look at it held by GitHub
        // unanswered, so its stream is claimed
        let started = std::time::Instant::now();
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let gate = github.fake.hold(mayfly_fake_github::Route::RunnerById);
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        let _reaped = Reaped(&world);
        std::fs::write(world.tart_home().join("faults.toml"), runner_rule(20_000))
            .expect("the rule");
        let job = github.fake.queue_job(pool_job(9));
        let (daemon, host) = pinned_run(&world);
        let launched = await_attempt(&world, &host, left(started), "a runner launched", |e| {
            matches!(e, AttemptEvent::RunnerLaunched(_))
        });
        mayfly_testkit_shared::poll::wait_until(left(started), "the look at GitHub", || {
            gate.arrivals() > 0
        });

        // when: mayflyd stops
        let exit = daemon.terminate();

        // then: it left no stream of the manager's leased
        assert_eq!(exit, Some(0));
        assert_eq!(
            leased_for(&world, mayfly_control::registration::REGISTRATION_MANAGER),
            None
        );

        // when: the next run sees the job complete first and the runner exit after it, so that
        // the exit, on the attempt's stream, is the last thing the manager can act on
        gate.release();
        let (daemon, _) = pinned_run(&world);
        let ready = std::time::Instant::now();
        let runner = runner_named(&github, &launched.vm);
        github
            .fake
            .start_job(job, runner)
            .expect("the runner takes the job");
        github
            .fake
            .complete_job(job, "succeeded")
            .expect("the job completes");
        mayfly_testkit_shared::poll::wait_until(left(started), "the completion recorded", || {
            registration_events(&open_journal(&world), launched.attempt)
                .iter()
                .any(|e| matches!(e, mayfly_control_domain::registration::RegistrationEvent::RegistrationCompleted(_)))
        });
        assert_eq!(exits(&open_journal(&world), launched.attempt), 0);
        await_attempt(
            &world,
            &host,
            left(started),
            "the runner's exit recorded",
            |e| matches!(e, AttemptEvent::RunnerExited(_)),
        );

        // then: the slot is released before the manager's second pass could stand in for a
        // consumer that waits for a lease (its first ran at recovery, before the exit)
        mayfly_testkit_shared::poll::wait_until(
            BEFORE_THE_SECOND_PASS.saturating_sub(ready.elapsed()),
            "the finished attempt's slot released",
            || released(&open_journal(&world), &host, launched.attempt),
        );
        assert_eq!(daemon.terminate(), Some(0));
    }

    /// Longer than the 30 s that the other consumers' leases of a killed run may still hold the VM's
    /// stop up. Under the manager's second pass (60 s after the one at a run's recovery), which alone would
    /// otherwise finish an attempt whose stream is leased (for about four minutes).
    const BEFORE_THE_SECOND_PASS: Duration = Duration::from_secs(45);

    /// A drain of a runner that waits for its job, asked for and recorded; `mayflyd` is SIGKILLed
    /// while its registration manager handles that request, so the runner's removal was never asked
    /// and the manager's leases on both streams go on for four minutes.
    #[test]
    fn should_release_the_slot_without_waiting_for_the_killed_managers_lease_when_mayflyd_restarts()
    {
        // given
        let started = std::time::Instant::now();
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        let _reaped = Reaped(&world);
        std::fs::write(
            world.tart_home().join("faults.toml"),
            runner_rule(3_600_000),
        )
        .expect("the rule");
        github.fake.queue_job(pool_job(9));
        let first = world.start();
        let epoch = first.ready();
        let host = host_of(&world);
        let launched = await_attempt(&world, &host, left(started), "a runner launched", |e| {
            matches!(e, AttemptEvent::RunnerLaunched(_))
        });
        let runner = runner_named(&github, &launched.vm);
        first.kill();
        left_by_the_manager::<Attempt>(
            &world,
            epoch,
            &launched.attempt.to_string(),
            0xCA5F,
            AttemptCommand::RequestRetirement {
                reason: RetireReason::Drain,
            },
        );
        hold_the_managers_leases(&world, launched.attempt);

        // when
        let next = world.start();
        next.ready();

        // then: the manager's pass at the run's start removes the runner; the VM goes after it
        mayfly_testkit_shared::poll::wait_until(
            BEFORE_THE_SECOND_PASS,
            "the drained attempt's slot released",
            || released(&open_journal(&world), &host, launched.attempt),
        );
        assert!(!github.fake.world().runners.contains_key(&runner));
        assert_eq!(next.terminate(), Some(0));
        assert!(
            leased_for(&world, mayfly_control::registration::REGISTRATION_MANAGER).is_some(),
            "the killed manager's leases outlive the run"
        );
    }

    /// Starts `mayflyd` as the installed service of `world`'s places, keeping its records.
    fn start_installed(world: &World, tart_home: &Path) -> Daemon {
        let [state, home, socket] = [
            world.state(),
            tart_home.to_path_buf(),
            world.state().join("mayfly.sock"),
        ]
        .map(|path| path.display().to_string());
        world.launch(
            &[
                "--installed-state-dir",
                &state,
                "--installed-tart-home",
                &home,
                "--installed-socket",
                &socket,
            ],
            &world.log(),
        )
    }

    /// Queues a job and waits until its runner is launched and takes it.
    fn job_taken(
        world: &World,
        github: &ServedGithub,
        host: &HostId,
        run_id: u64,
        before: &[AttemptId],
        started: std::time::Instant,
    ) -> (Launched, i64) {
        let job = github.fake.queue_job(pool_job(run_id));
        let mut runner = None;
        let mut launched = None;
        until(world, host, started, "a runner took the job", || {
            let journal = open_journal(world);
            for attempt in reserved_attempts(&journal, host) {
                let events = attempt_events(&journal, attempt);
                let is = |e: &AttemptEvent| matches!(e, AttemptEvent::RunnerLaunched(_));
                let exited = |e: &AttemptEvent| matches!(e, AttemptEvent::RunnerExited(_));
                if before.contains(&attempt) || !events.iter().any(is) || events.iter().any(exited)
                {
                    continue;
                }
                let Some(vm) = events.iter().find_map(|e| match e {
                    AttemptEvent::AttemptStarted(s) => Some(s.vm_name.to_string()),
                    _ => None,
                }) else {
                    continue;
                };
                let id = runner_named(github, &vm);
                if github.fake.start_job(job, id).is_ok() {
                    runner = Some(id);
                    launched = Some(Launched { attempt, vm });
                    break;
                }
            }
            runner.is_some()
        });
        let job = i64::try_from(job).expect("a job id");
        (launched.expect("launched"), job)
    }

    /// `poll::wait_until` for the tests with two Tart folders: a timeout prints what `status`
    /// says and every attempt's events, so that a failure names its cause.
    fn until(
        world: &World,
        host: &HostId,
        started: std::time::Instant,
        reason: &str,
        condition: impl FnMut() -> bool,
    ) {
        if let Err(timed_out) =
            mayfly_testkit_shared::poll::try_wait_until(left(started), reason, condition)
        {
            let journal = open_journal(world);
            let attempts: Vec<_> = reserved_attempts(&journal, host)
                .into_iter()
                .map(|attempt| (attempt, attempt_events(&journal, attempt)))
                .collect();
            panic!(
                "{timed_out}; status: {}; the attempts: {attempts:?}",
                world.try_status()
            );
        }
    }

    /// Completes `job` once its runner exited, and waits until its VM is deleted and released.
    fn finished(
        world: &World,
        github: &ServedGithub,
        host: &HostId,
        run: &Launched,
        job: i64,
        started: std::time::Instant,
    ) {
        until(world, host, started, "the runner's exit recorded", || {
            exits(&open_journal(world), run.attempt) == 1
        });
        github
            .fake
            .complete_job(u64::try_from(job).expect("a job id"), "succeeded")
            .expect("the job completes");
        until(
            world,
            host,
            started,
            "the finished attempt's VM deleted and its slot released",
            || released(&open_journal(world), host, run.attempt),
        );
    }

    /// What `status` says of the Tart folders.
    fn folder_messages(world: &World) -> Vec<String> {
        world.try_status()["tart_folders"]
            .as_array()
            .map(|problems| {
                problems
                    .iter()
                    .filter_map(|p| p["message"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Stops the VMs running in another home of a world, when dropped.
    struct StoppedIn<'w>(&'w World, PathBuf);

    impl Drop for StoppedIn<'_> {
        fn drop(&mut self) {
            let listed = self.0.tart_in(&self.1, &["list", "--format", "json"]);
            let entries: Vec<Value> = serde_json::from_slice(&listed.stdout).unwrap_or_default();
            for name in entries
                .iter()
                .filter(|e| e["Running"] == true)
                .filter_map(|e| e["Name"].as_str())
            {
                let _stopped = self.0.tart_in(&self.1, &["stop", name, "--timeout", "5"]);
            }
        }
    }

    /// The installed service ran a job in one Tart folder, was stopped while the job ran, and its
    /// config now names another, made ready for it.
    struct Moved {
        _registry: FakeRegistry,
        github: ServedGithub,
        world: World,
        host: HostId,
        old_run: Launched,
        old_job: i64,
        former: PathBuf,
        new: PathBuf,
        _leash: std::fs::File,
    }

    fn moved_while_a_job_ran(started: std::time::Instant) -> Moved {
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        let repository = format!("{}/{IMAGE_NAME}", registry.host());
        std::fs::write(world.tart_home().join("faults.toml"), runner_rule(3_000))
            .expect("the rule");
        let daemon = start_installed(&world, &world.tart_home());
        daemon.ready();
        let host = host_of(&world);
        let (old_run, old_job) = job_taken(&world, &github, &host, 9, &[], started);
        assert_eq!(daemon.terminate(), Some(0));
        let former = world.tart_home();
        let new = edit_tart_home(&world);
        private_dir(&new);
        mayfly_testkit_shared::world::guests_without_launcher(&new).expect("guests");
        let leash = mayfly_testkit_shared::world::leash(&new).expect("the leash");
        seed_tart_home(&new, &repository, &image).expect("fake-tart's registry");
        std::fs::write(new.join("faults.toml"), runner_rule(3_000)).expect("the rule");
        Moved {
            _registry: registry,
            github,
            world,
            host,
            old_run,
            old_job,
            former,
            new,
            _leash: leash,
        }
    }

    /// The job of the service as launchd would run it: the daemon of the plist placed, in this
    /// test's world.
    struct AgentOf<'w> {
        world: &'w World,
        running: Option<Daemon>,
        stopped_with: Vec<Option<i32>>,
    }

    impl Launchd for AgentOf<'_> {
        fn loaded(&mut self, _label: &str) -> Result<bool, LaunchctlError> {
            Ok(self.running.is_some())
        }

        fn bootstrap(&mut self, plist: &Path) -> Result<(), LaunchctlError> {
            let text = std::fs::read_to_string(plist).expect("the plist");
            let mut lines = text.lines().map(str::trim);
            lines
                .by_ref()
                .find(|line| *line == "<string>--installed-tart-home</string>")
                .expect("the argument");
            let value = lines.next().expect("its value");
            let value = value
                .trim_start_matches("<string>")
                .trim_end_matches("</string>");
            let daemon = start_installed(self.world, Path::new(value));
            daemon.ready();
            self.running = Some(daemon);
            Ok(())
        }

        fn bootout(&mut self, _plist: &Path) -> Result<(), LaunchctlError> {
            let daemon = self.running.take().expect("loaded");
            self.stopped_with.push(daemon.terminate());
            Ok(())
        }

        fn pause(&mut self) {}
    }

    /// `service install` of the world's configuration, its programs stand-ins beside the
    /// launchers: what launchd would start is the world's daemon ([`AgentOf`]).
    fn install_request(world: &World) -> Request {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(world.path("home")).expect("the user's home");
        let prefix = world.path("service");
        let bin = prefix.join("bin");
        std::fs::create_dir_all(&bin).expect("the programs' folder");
        for name in ["mayflyd", "mayfly", "tart"] {
            let program = bin.join(name);
            std::fs::write(&program, "").expect("a program");
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
                .expect("its mode");
        }
        let launchers = prefix.join(mayfly_composition::guest_launchers::FOLDER);
        mayfly_testkit_shared::world::shipped_launchers(&launchers).expect("launchers");
        Request {
            home: world.path("home"),
            // the service refuses root, and root's files are any user's to run
            uid: match effective_uid() {
                0 => 501,
                own => own,
            },
            config: world.config(),
            mayflyd: bin.join("mayflyd"),
            tart: bin.join("tart"),
            replace: false,
            start_looks: 3,
            leave_vms: false,
            leave: Vec::new(),
        }
    }

    /// `from` copied to `to`, as a backup is restored: files, folders and links.
    fn copy_tree(from: &Path, to: &Path, without: &str) {
        private_dir_if_missing(to);
        for entry in std::fs::read_dir(from).expect("the folder") {
            let entry = entry.expect("an entry");
            if entry.file_name() == without {
                continue;
            }
            let (source, target) = (entry.path(), to.join(entry.file_name()));
            let kind = entry.file_type().expect("its kind");
            if kind.is_dir() {
                copy_tree(&source, &target, without);
            } else if kind.is_symlink() {
                let link = std::fs::read_link(&source).expect("the link");
                drop(std::fs::remove_file(&target));
                std::os::unix::fs::symlink(link, &target).expect("the link copied");
            } else if kind.is_file() {
                std::fs::copy(&source, &target).expect("the file copied");
            }
        }
    }

    fn private_dir_if_missing(path: &Path) {
        if !path.is_dir() {
            private_dir(path);
        }
    }

    /// The service installed and a job run; its folder then lost and restored elsewhere, with
    /// the job's VM when `whole`, which `service install --replace --leave-vms` gives up. The
    /// daemon the command starts takes the old job's slot back or keeps managing its VM.
    fn gives_up_the_original_of_a_restored_copy(whole: bool) {
        // given
        let started = std::time::Instant::now();
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        world.key_in_file();
        std::fs::write(world.tart_home().join("faults.toml"), runner_rule(3_000))
            .expect("the rule");
        let _reaped = Reaped(&world);
        let former = world.tart_home();
        let mut request = install_request(&world);
        let env = PlatformEnv {
            home: Some(world.path("home")),
            ..PlatformEnv::default()
        };
        let mut agent = AgentOf {
            world: &world,
            running: None,
            stopped_with: Vec::new(),
        };
        let installed = service::install(&request, &env, &mut agent, &service::ask_vms);
        assert!(installed.is_ok(), "{installed:?}");
        let host = host_of(&world);
        let (old_run, _) = job_taken(&world, &github, &host, 9, &[], started);
        let daemon = agent.running.take().expect("running");
        assert_eq!(daemon.terminate(), Some(0));
        let new = edit_tart_home(&world);
        let without = if whole { "" } else { old_run.vm.as_str() };
        copy_tree(&former, &new, without);
        let _leash = mayfly_testkit_shared::world::leash(&new).expect("the leash");
        let _stopped = StoppedIn(&world, new.clone());
        std::fs::rename(&former, former.with_extension("gone")).expect("the disk dies");
        (request.replace, request.leave_vms) = (true, true);

        // when
        let done = service::install(&request, &env, &mut agent, &service::ask_vms);

        // then: the old path is given up, with the job's VM only when the copy lacks it
        let done = done.expect("given up");
        let given: Vec<&str> = done.given_up.iter().flat_map(|f| f.names()).collect();
        assert_eq!(given.contains(&old_run.vm.as_str()), !whole, "{given:?}");
        until(&world, &host, started, "nothing to say of folders", || {
            folder_messages(&world).is_empty()
        });
        if !whole {
            until(&world, &host, started, "the old slot released", || {
                released(&open_journal(&world), &host, old_run.attempt)
            });
            let events = attempt_events(&open_journal(&world), old_run.attempt);
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, AttemptEvent::AttemptAbandoned(..))),
                "{events:?}"
            );
        } else {
            let events = attempt_events(&open_journal(&world), old_run.attempt);
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, AttemptEvent::AttemptAbandoned(..))),
                "{events:?}"
            );
        }
        let daemon = agent.running.take().expect("running");
        assert_eq!(daemon.terminate(), Some(0));
    }

    #[test]
    fn should_serve_on_when_the_original_of_a_copy_with_all_vms_is_given_up() {
        // given: the whole world of the steps below
        // when
        // then
        gives_up_the_original_of_a_restored_copy(true);
    }

    #[test]
    fn should_record_the_job_lost_when_the_original_of_a_copy_without_its_vm_is_given_up() {
        // given: the whole world of the steps below
        // when
        // then
        gives_up_the_original_of_a_restored_copy(false);
    }

    #[test]
    fn should_finish_the_job_in_the_former_folder_when_the_service_is_replaced_without_a_drain() {
        // given: the service installed, a job running
        let started = std::time::Instant::now();
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        world.key_in_file();
        let repository = format!("{}/{IMAGE_NAME}", registry.host());
        std::fs::write(world.tart_home().join("faults.toml"), runner_rule(3_000))
            .expect("the rule");
        let _reaped = Reaped(&world);
        let former = world.tart_home();
        let mut request = install_request(&world);
        let env = PlatformEnv {
            home: Some(world.path("home")),
            ..PlatformEnv::default()
        };
        let mut agent = AgentOf {
            world: &world,
            running: None,
            stopped_with: Vec::new(),
        };
        let installed = service::install(&request, &env, &mut agent, &service::ask_vms);
        assert!(installed.is_ok(), "{installed:?}");
        let host = host_of(&world);
        let (old_run, old_job) = job_taken(&world, &github, &host, 9, &[], started);

        // when: replaced for another `tart_home`, the job still running
        let new = edit_tart_home(&world);
        private_dir(&new);
        mayfly_testkit_shared::world::guests_without_launcher(&new).expect("guests");
        let _leash = mayfly_testkit_shared::world::leash(&new).expect("the leash");
        seed_tart_home(&new, &repository, &image).expect("fake-tart's registry");
        std::fs::write(new.join("faults.toml"), runner_rule(3_000)).expect("the rule");
        let _stopped = StoppedIn(&world, new.clone());
        request.replace = true;
        let replaced = service::install(&request, &env, &mut agent, &service::ask_vms);

        // then: it went through, and the job's VM runs on in the former folder
        assert!(replaced.is_ok(), "{replaced:?}");
        assert_eq!(agent.stopped_with, [Some(0)]);
        assert!(world.names_in(&former).contains(&old_run.vm));

        // when: the job ends
        finished(&world, &github, &host, &old_run, old_job, started);

        // then: its VM is deleted there
        assert!(!world.names_in(&former).contains(&old_run.vm));

        // when: a job is offered. A VM prepared before the replacement may take it, or one
        // prepared since; the former folder held one such VM at most.
        let at_replace = world.names_in(&former);
        let (mut next, mut next_job) =
            job_taken(&world, &github, &host, 10, &[old_run.attempt], started);
        if at_replace.contains(&next.vm) {
            finished(&world, &github, &host, &next, next_job, started);
            let done = [old_run.attempt, next.attempt];
            (next, next_job) = job_taken(&world, &github, &host, 11, &done, started);
        }
        let _ = next_job;

        // then: it runs in the folder in use
        assert!(world.names_in(&new).contains(&next.vm));
        let daemon = agent.running.take().expect("running");
        assert_eq!(daemon.terminate(), Some(0));
    }

    #[test]
    fn should_delete_the_finished_vm_of_the_former_folder_when_the_tart_home_changed() {
        // given
        let started = std::time::Instant::now();
        let moved = moved_while_a_job_ran(started);
        let Moved {
            github,
            world,
            host,
            old_run,
            old_job,
            former,
            new,
            ..
        } = &moved;
        let _reaped = Reaped(world);
        let _stopped = StoppedIn(world, new.clone());

        // when: it runs with the new folder and the old job ends
        let at_restart = world.names_in(former);
        let daemon = start_installed(world, new);
        daemon.ready();
        finished(world, github, host, old_run, *old_job, started);

        // then: its VM is deleted where it was
        let kept = world.names_in(former);
        assert!(at_restart.contains(&old_run.vm), "{at_restart:?}");
        assert!(!kept.contains(&old_run.vm), "{kept:?}");

        // when: a job is offered. A VM prepared before the move may take it, or one prepared
        // since: which is not fixed. The former folder held one such VM at most, so the job
        // after it runs on a new one.
        let (mut new_run, mut new_job) =
            job_taken(world, github, host, 10, &[old_run.attempt], started);
        if at_restart.contains(&new_run.vm) {
            finished(world, github, host, &new_run, new_job, started);
            let kept = world.names_in(former);
            assert!(!kept.contains(&new_run.vm), "{kept:?}");
            let done = [old_run.attempt, new_run.attempt];
            (new_run, new_job) = job_taken(world, github, host, 11, &done, started);
        }
        let _ = new_job;

        // then: the job's VM is in the folder in use, and nothing is wrong with either
        let made = world.names_in(new);
        assert!(made.contains(&new_run.vm), "{made:?}");
        assert_eq!(folder_messages(world), Vec::<String>::new());
        assert_eq!(daemon.terminate(), Some(0));
    }

    #[test]
    fn should_say_the_former_folder_is_away_and_go_on_when_it_is_back() {
        // given: the former folder is away when the service restarts
        let started = std::time::Instant::now();
        let moved = moved_while_a_job_ran(started);
        let Moved {
            github,
            world,
            host,
            old_run,
            old_job,
            former,
            new,
            ..
        } = &moved;
        let _reaped = Reaped(world);
        let _stopped = StoppedIn(world, new.clone());
        let away = former.with_extension("away");
        std::fs::rename(former, &away).expect("the folder goes away");

        // when
        let daemon = start_installed(world, new);
        let mut said = Vec::new();
        until(world, host, started, "status says so", || {
            said = folder_messages(world);
            !said.is_empty()
        });
        let doctor = world.doctor();

        // then: status and doctor name the folder and the way out
        let folder = former.display().to_string();
        assert!(said[0].contains(&folder), "{said:?}");
        assert!(said[0].contains("Put the folder back"), "{said:?}");
        assert!(doctor.to_string().contains(&folder), "{doctor}");

        // when: it is back
        std::fs::rename(&away, former).expect("the folder is back");
        daemon.ready();
        // the runner's VM may have stopped with its disk away, its exit never seen: which of the
        // two ends the attempt is not fixed
        github
            .fake
            .complete_job(u64::try_from(*old_job).expect("a job id"), "succeeded")
            .expect("the job completes");
        until(world, host, started, "the old slot released", || {
            released(&open_journal(world), host, old_run.attempt)
        });

        // then: nothing is left to say, and the job's VM is gone
        until(world, host, started, "nothing to say", || {
            folder_messages(world).is_empty()
        });
        let kept = world.names_in(former);
        assert!(!kept.contains(&old_run.vm), "{kept:?}");
        assert_eq!(daemon.terminate(), Some(0));
    }

    /// Writes into the history what `service install --replace --leave-vms` writes for `former`
    /// with `vm` on record there.
    fn give_up(world: &World, former: &Path, vm: &str) {
        let path = places::history_path(&world.path("home"));
        let text = std::fs::read_to_string(&path).expect("the history");
        let mut history: Value = serde_json::from_str(&text).expect("the history reads");
        history["v"] = serde_json::json!(2);
        for used in history["places"].as_array_mut().expect("the places") {
            if used["tart_home"] == serde_json::json!(former) {
                used["abandoned"] = serde_json::json!(1);
                used["given_up"] = serde_json::json!([{ "name": vm }]);
            }
        }
        std::fs::write(&path, history.to_string()).expect("the folder given up");
    }

    #[test]
    fn should_record_the_job_lost_and_serve_on_when_its_folder_was_given_up() {
        // given: the former folder is gone for good, and the operator gave it up
        let started = std::time::Instant::now();
        let moved = moved_while_a_job_ran(started);
        let Moved {
            github,
            world,
            host,
            old_run,
            former,
            new,
            ..
        } = &moved;
        let _reaped = Reaped(world);
        let _stopped = StoppedIn(world, new.clone());
        let away = former.with_extension("gone");
        std::fs::rename(former, &away).expect("the folder is gone");
        give_up(world, former, &old_run.vm);

        // when
        let daemon = start_installed(world, new);
        daemon.ready();
        until(world, host, started, "the old slot released", || {
            released(&open_journal(world), host, old_run.attempt)
        });
        let (new_run, _) = job_taken(world, github, host, 10, &[old_run.attempt], started);

        // then: lost, never deleted or waited for, and the next job runs in the folder in use
        let events = attempt_events(&open_journal(world), old_run.attempt);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AttemptEvent::AttemptAbandoned(..))),
            "{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AttemptEvent::VmDeleted(..))),
            "{events:?}"
        );
        assert!(world.names_in(new).contains(&new_run.vm));
        // only that the folder is left alone is said
        let said = folder_messages(world);
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("was given up"), "{said:?}");
        assert_eq!(daemon.terminate(), Some(0));
    }

    #[test]
    fn should_keep_the_former_folder_listed_when_mayflyd_is_run_from_a_terminal() {
        // given: the former folder is away
        let started = std::time::Instant::now();
        let moved = moved_while_a_job_ran(started);
        let Moved {
            world,
            host,
            former,
            new,
            ..
        } = &moved;
        let _reaped = Reaped(world);
        let _stopped = StoppedIn(world, new.clone());
        std::fs::rename(former, former.with_extension("away")).expect("the folder goes away");

        // when: mayflyd is run by hand, by the service's user
        let daemon = world.launch_as(&[], &world.log(), true);
        let mut said = Vec::new();
        until(world, host, started, "status says so", || {
            said = folder_messages(world);
            !said.is_empty()
        });

        // then: it blocks on the former folder, so no VM there is read as gone
        let folder = former.display().to_string();
        assert!(said[0].contains(&folder), "{said:?}");
        assert_eq!(daemon.terminate(), Some(0));
        let events = attempt_events(&open_journal(world), moved.old_run.attempt);
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AttemptEvent::VmVanished(_) | AttemptEvent::VmDeleted(_))),
            "{events:?}"
        );
    }

    #[test]
    fn should_finish_delete_and_release_when_a_launched_runner_exits_after_its_job() {
        // given: the mint test's world (an offered job acquired for the pool, an attempt granted
        // and its runner launched), each launched runner running its job for eight seconds
        let started = std::time::Instant::now();
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        let _reaped = Reaped(&world);
        std::fs::write(world.tart_home().join("faults.toml"), runner_rule(8_000))
            .expect("the rule");
        let job = github.fake.queue_job(pool_job(9));
        let (daemon, host) = pinned_run(&world);
        let launched = await_attempt(&world, &host, left(started), "a runner launched", |e| {
            matches!(e, AttemptEvent::RunnerLaunched(_))
        });

        // when: the runner takes the job, its job ends (the launcher's status says exited, read
        // by the data plane), and GitHub completes the job
        let runner = runner_named(&github, &launched.vm);
        github
            .fake
            .start_job(job, runner)
            .expect("the runner takes the job");
        await_attempt(
            &world,
            &host,
            left(started),
            "the runner's exit recorded",
            |e| matches!(e, AttemptEvent::RunnerExited(_)),
        );
        github
            .fake
            .complete_job(job, "succeeded")
            .expect("the job completes");
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            left(started),
            "the finished attempt's VM deleted and its slot released",
            || released(&open_journal(&world), &host, launched.attempt),
        );
        if let Err(timed_out) = waited {
            let journal = open_journal(&world);
            panic!(
                "{timed_out}; status: {}; the attempt: {:?}",
                world.try_status(),
                attempt_events(&journal, launched.attempt)
            );
        }
        let exit = daemon.terminate();

        // then: the exit recorded once; retired `job_done` with no deregistration (GitHub
        // removed the runner that ran the job: KER-04G, DP-09's amended Accept); the VM deleted
        // and gone; the slot released
        assert_eq!(exit, Some(0));
        let journal = open_journal(&world);
        let events = attempt_events(&journal, launched.attempt);
        assert_eq!(exits(&journal, launched.attempt), 1, "{events:?}");
        assert!(
            events.iter().any(|e| matches!(
                e,
                AttemptEvent::AttemptRetired(r) if r.reason == RetireReason::JobDone
            )),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AttemptEvent::VmDeleted(_))),
            "{events:?}"
        );
        assert!(
            deleted(&world).contains(&launched.vm),
            "{:?}",
            deleted(&world)
        );
        assert!(!world.names().contains(&launched.vm), "{:?}", world.names());
        assert!(
            !github.fake.world().runners.contains_key(&runner),
            "{:?}",
            github.fake.world().runners
        );
    }

    /// Stops an in-process daemon when dropped, so a failed wait never leaves its thread running.
    struct CancelOnDrop<'s>(&'s Shutdown);

    impl Drop for CancelOnDrop<'_> {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }

    /// The failures P15 counted on the pool, and whether its breaker tripped.
    fn failures(journal: &SqliteJournal) -> (Vec<AttemptId>, bool) {
        let stream = stream_of::<Pool>(POOL).expect("the pool's stream");
        let events: Vec<PoolEvent> = block_on(journal.read_stream(&stream, None, None))
            .expect("the pool's events")
            .iter()
            .map(|e| decode_event::<PoolEvent>(e).expect("a pool event"))
            .collect();
        let counted = events
            .iter()
            .filter_map(|e| match e {
                PoolEvent::AttemptFailureCounted(f) => Some(f.attempt_id),
                _ => None,
            })
            .collect();
        let tripped = events
            .iter()
            .any(|e| matches!(e, PoolEvent::PoolBreakerTripped(_)));
        (counted, tripped)
    }

    #[test]
    fn should_stop_starting_attempts_when_every_clone_of_the_pools_image_fails() {
        // given: F36, an image whose clones all fail once its base is made (the first `clone`
        // materialises it), and a pool that holds one VM prepared
        // ahead of demand, so it starts another attempt whenever one is gone
        let (image, registry) = registry();
        let world = serving(&registry, &image, true);
        let _reaped = Reaped(&world);
        std::fs::write(
            world.tart_home().join("faults.toml"),
            "[[rule]]\nid = \"broken-image\"\ncommand = \"clone\"\nskip = 1\naction = \"fail_before_effect\"\nexit_code = 1\n",
        )
        .expect("the rule");
        let (daemon, host) = pinned_run(&world);

        // when
        let at_the_trip = reserved_once_tripped(&world, &host, BOUND);
        let exit = daemon.terminate();

        // then: the threshold's three attempts counted, once each, and no VM reserved after them
        let journal = open_journal(&world);
        let (counted, tripped) = failures(&journal);
        assert_eq!(exit, Some(0));
        assert!(tripped);
        assert_eq!(counted.len(), 3, "{counted:?}");
        assert_eq!(reserved_attempts(&journal, &host), at_the_trip);
    }

    /// Waits until `mayfly status` shows the pool's breaker tripped and returns the attempts
    /// reserved by then, once every counted attempt gave its slot back and the
    /// host's terms closed: so a pass had room for another attempt. No reservation commits after
    /// the trip (I27, CP-06d), so none may join the ones returned, however fast attempts fail;
    /// what forces the moment between the trip and the terms is `mayfly-control`'s
    /// `tests/store/reconciler.rs::should_reserve_nothing_when_the_breaker_tripped_before_the_terms_pass`.
    /// The trip and the reservations are on two streams, which the journal gives no common order
    /// (ADR 0021), so their `recorded_at` is not compared: a reservation stamped after the trip may
    /// have committed before it, rightly.
    fn reserved_once_tripped(
        world: &World,
        host: &HostId,
        bound: std::time::Duration,
    ) -> Vec<AttemptId> {
        let started = std::time::Instant::now();
        let mut last = Value::Null;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            bound,
            "the pool's breaker tripped, in mayfly status",
            || {
                last = world.try_status();
                last["pools"][0]["tripped"]
                    .as_array()
                    .is_some_and(|b| !b.is_empty())
            },
        );
        let journal = open_journal(world);
        let reserved = reserved_attempts(&journal, host);
        let counted = failures(&journal).0;
        assert!(
            waited.is_ok(),
            "{waited:?}; status: {last}; counted: {counted:?}"
        );
        let settled = mayfly_testkit_shared::poll::try_wait_until(
            bound.saturating_sub(started.elapsed()),
            "the counted attempts' slots released and the pool's terms closed",
            || {
                let journal = open_journal(world);
                counted.iter().all(|a| released(&journal, host, *a))
                    && world.pool_on(host.as_str())["terms_open"] == Value::Bool(false)
            },
        );
        assert!(settled.is_ok(), "{settled:?}; counted: {counted:?}");
        reserved
    }

    /// Lets the world's pool hold one VM, so its attempts come one after another.
    fn one_at_a_time(world: &World) {
        let config = std::fs::read_to_string(world.config()).expect("the config");
        assert!(config.contains("max_running = 2\n"), "{config}");
        let config = config.replace("max_running = 2\n", "max_running = 1\n");
        std::fs::write(world.config(), config).expect("the config");
        world.config_mode(0o644);
    }

    #[test]
    fn should_stop_starting_attempts_when_every_launcher_breaks_after_taking_its_config() {
        // given: an image whose launcher takes its config and exits 7, so mayfly cannot know that
        // the launch failed, and one queued job that no runner ever takes
        let started = std::time::Instant::now();
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        one_at_a_time(&world);
        let _reaped = Reaped(&world);
        std::fs::write(
            world.tart_home().join("faults.toml"),
            format!(
                "[[rule]]\nid = \"broken-launcher\"\ncommand = \"exec\"\narg0 = \"{}\"\nlaunch_exit_code = 7\n",
                mayfly_adapter_tart::guest::LAUNCHER
            ),
        )
        .expect("the rule");
        github.fake.queue_job(pool_job(9));
        let (daemon, host) = pinned_run(&world);

        // when: tripped, and every counted attempt's VM deleted, the job still queued
        let at_the_trip = reserved_once_tripped(&world, &host, left(started));
        let exit = daemon.terminate();

        // then: three attempts counted, once each, every one retired with its launch still
        // recorded unknown, and no VM reserved once the breaker had tripped
        let journal = open_journal(&world);
        let (counted, tripped) = failures(&journal);
        assert_eq!(exit, Some(0));
        assert!(tripped);
        assert_eq!(counted.len(), 3, "{counted:?}");
        for attempt in &counted {
            let events = attempt_events(&journal, *attempt);
            let unknown = events
                .iter()
                .any(|e| matches!(e, AttemptEvent::RunnerLaunchUnknown(_)));
            let leaked = events.iter().any(|e| {
                matches!(e, AttemptEvent::AttemptRetired(r)
                    if r.reason == RetireReason::JitPresumedLeaked)
            });
            assert!(unknown && leaked, "{events:?}");
        }
        assert_eq!(reserved_attempts(&journal, &host), at_the_trip);
    }

    #[test]
    fn should_deregister_delete_and_release_when_a_launched_runner_exits_without_a_job() {
        // given: GH-12, a granted attempt whose runner is launched, takes no job (none is started
        // at the fake) and exits after a second, all under `mayflyd` with the configured grace of
        // five minutes, stopped once the exit is recorded (P24: the VM left as it was). The next
        // run is in this process, its grace of two seconds and its pass of one given through the
        // test seam: the configuration refuses less than a minute, and that rule stays. (Two runs,
        // because only a child process can be given the registry's CA.)
        use mayfly_composition::github::JobEndPace;
        use mayfly_control_domain::registration::RegistrationEvent;
        let started = std::time::Instant::now();
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        world.key_in_file();
        one_at_a_time(&world);
        let _reaped = Reaped(&world);
        std::fs::write(world.tart_home().join("faults.toml"), runner_rule(1_000))
            .expect("the rule");
        let job = github.fake.queue_job(pool_job(9));
        let (first, host) = pinned_run(&world);
        let launched = await_attempt(&world, &host, left(started), "a runner's exit", |e| {
            matches!(e, AttemptEvent::RunnerExited(_))
        });
        assert_eq!(first.terminate(), Some(0));
        // no job is left to launch another runner for, so this exit is the only failure
        github.fake.cancel_job(job).expect("the queued job");
        let before = attempt_events(&open_journal(&world), launched.attempt);
        let seams = Seams {
            job_end: Some(JobEndPace {
                grace: Duration::from_secs(2),
                pass_every: Duration::from_secs(1),
            }),
            ..Seams::default()
        };
        let shutdown = Shutdown::new();

        // when: the daemon runs on its own thread, stopped before the scope waits for it, also
        // when the wait below fails
        let ran = std::thread::scope(|scope| {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let (readied, ready) = mpsc::channel();
            let (world, seams, stop) = (&world, &seams, &shutdown);
            let daemon = scope.spawn(move || {
                let script = async {
                    if next_ready(&mut rx).await.is_some() {
                        let _ = readied.send(());
                    }
                };
                in_process_with(world, seams, stop, script, tx)
            });
            let stopped = CancelOnDrop(&shutdown);
            ready.recv_timeout(BOUND).expect("the daemon ready");
            let waited = mayfly_testkit_shared::poll::try_wait_until(
                left(started),
                "the exited runner's VM deleted and its slot released",
                || {
                    let journal = open_journal(world);
                    released(&journal, &host, launched.attempt)
                        && failures(&journal).0.contains(&launched.attempt)
                },
            );
            if let Err(timed_out) = waited {
                let journal = open_journal(world);
                panic!(
                    "{timed_out}; status: {}; the attempt: {:?}; its registration: {:?}",
                    world.try_status(),
                    attempt_events(&journal, launched.attempt),
                    registration_events(&journal, launched.attempt)
                );
            }
            drop(stopped);
            daemon.join().expect("the daemon's thread")
        });

        // then: nothing asked for under the configured grace; after the next run's, retired only
        // once the runner's removal by its journaled id was answered (P11), no job ever bound;
        // counted once as a failure of its pool (P15); the VM deleted and gone; GitHub lists no runner of that id
        assert!(ran.is_ok(), "{ran:?}");
        assert!(
            !before.iter().any(|e| matches!(
                e,
                AttemptEvent::RetirementRequested(_) | AttemptEvent::AttemptRetired(_)
            )),
            "{before:?}"
        );
        let journal = open_journal(&world);
        let events = attempt_events(&journal, launched.attempt);
        let at = |wanted: &dyn Fn(&AttemptEvent) -> bool| events.iter().position(wanted);
        let exited = at(&|e| matches!(e, AttemptEvent::RunnerExited(_)));
        let requested = at(
            &|e| matches!(e, AttemptEvent::RetirementRequested(r) if r.reason == RetireReason::VmStopped),
        );
        let retired = at(
            &|e| matches!(e, AttemptEvent::AttemptRetired(r) if r.reason == RetireReason::VmStopped),
        );
        let removed = at(&|e| matches!(e, AttemptEvent::VmDeleted(_)));
        assert!(
            exited.is_some() && exited < requested && requested < retired && retired < removed,
            "{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AttemptEvent::JobBound(_))),
            "{events:?}"
        );
        assert_eq!(failures(&journal), (vec![launched.attempt], false));
        let registration = registration_events(&journal, launched.attempt);
        let runner = registration
            .iter()
            .find_map(|e| match e {
                RegistrationEvent::RegistrationIssued(issued) => Some(issued.runner_id.0),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{registration:?}"));
        assert!(
            registration
                .iter()
                .any(|e| matches!(e, RegistrationEvent::RegistrationDeregistered(_))),
            "{registration:?}"
        );
        assert!(
            !github.fake.world().runners.contains_key(&runner),
            "{:?}",
            github.fake.world().runners
        );
        assert!(
            deleted(&world).contains(&launched.vm),
            "{:?}",
            deleted(&world)
        );
        assert!(!world.names().contains(&launched.vm), "{:?}", world.names());
    }

    /// A `tart exec` that started a runner and never answers (`launch_hangs`), SIGKILLed once when
    /// dropped: it runs in its own process group, so a killed `mayflyd` leaves it.
    struct HeldLaunch(Option<rustix::process::Pid>);

    impl HeldLaunch {
        fn find(world: &World) -> Option<Self> {
            let records = log_records(world);
            let inv = records
                .iter()
                .find(|e| e["event"] == "effect" && e["kind"] == "runner_launched")
                .map(|e| e["inv"].clone())?;
            let pid = records
                .iter()
                .find(|e| e["event"] == "invoke" && e["inv"] == inv)
                .and_then(|e| e["pid"].as_u64())
                .and_then(|p| i32::try_from(p).ok())
                .and_then(rustix::process::Pid::from_raw)?;
            Some(Self(Some(pid)))
        }
    }

    impl Drop for HeldLaunch {
        fn drop(&mut self) {
            if let Some(pid) = self.0.take() {
                let _killed = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }

    /// Kills `mayflyd` while the launch of the pool's one VM, for the one queued job, is sent and not
    /// answered; its runner lives. The next launch is answered.
    fn killed_during_the_launch(world: &World, started: std::time::Instant) -> (Launched, HostId) {
        let faults = world.tart_home().join("faults.toml");
        std::fs::write(
            &faults,
            format!("{}launch_hangs = true\n", runner_rule(3_600_000)),
        )
        .expect("the rule");
        let (first, host) = pinned_run(world);
        let mut held = None;
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            left(started),
            "a runner launched with no answer, in fake-tart's log",
            || {
                held = held.take().or_else(|| HeldLaunch::find(world));
                held.is_some()
            },
        );
        assert!(waited.is_ok(), "{waited:?}; status: {}", world.try_status());
        first.kill();
        drop(held);
        std::fs::write(&faults, runner_rule(3_600_000)).expect("the rule");
        let launched = await_attempt(world, &host, left(started), "the attempt", |e| {
            matches!(e, AttemptEvent::JitHandleIssued(_))
        });
        (launched, host)
    }

    /// Waits, for at most `bound`, until `attempt`'s VM is deleted and its slot released.
    fn await_released(world: &World, host: &HostId, attempt: AttemptId, bound: Duration) {
        let waited = mayfly_testkit_shared::poll::try_wait_until(
            bound,
            "the attempt's VM deleted and its slot released",
            || released(&open_journal(world), host, attempt),
        );
        if let Err(timed_out) = waited {
            let journal = open_journal(world);
            panic!(
                "{timed_out}; status: {}; the attempt: {:?}; its registration: {:?}",
                world.try_status(),
                attempt_events(&journal, attempt),
                registration_events(&journal, attempt)
            );
        }
    }

    /// Leaves what a run killed right after GitHub's busy answer leaves, whether the killed run
    /// `epoch` had come further or not: `attempt`'s retirement asked for, its runner's removal
    /// answered busy, no withdrawal, and the registration manager's leases live.
    fn killed_before_the_withdrawal(world: &World, epoch: Epoch, attempt: AttemptId) {
        use mayfly_control_domain::registration::{
            DeregistrationAnswer, DeregistrationReason, RegistrationCommand, RunnerRegistration,
        };
        let instance = attempt.to_string();
        let open = attempt_events(&open_journal(world), attempt)
            .iter()
            .rev()
            .find_map(|e| match e {
                AttemptEvent::RetirementRequested(_) => Some(true),
                AttemptEvent::RetirementWithdrawn(_) => Some(false),
                _ => None,
            });
        if open != Some(true) {
            let reason = RetireReason::JitPresumedLeaked;
            let body = AttemptCommand::RequestRetirement { reason };
            left_by_the_manager::<Attempt>(world, epoch, &instance, 0xCA60, body);
            let stream = stream_of::<Attempt>(&instance).expect("the attempt's stream");
            let retirement = block_on(open_journal(world).read_stream(&stream, None, None))
                .expect("the attempt's events")
                .last()
                .expect("the request")
                .event_id;
            let reason = DeregistrationReason::Retirement { retirement };
            for (id, body) in [
                (
                    0xCA61,
                    RegistrationCommand::RequestDeregistration { reason },
                ),
                (
                    0xCA62,
                    RegistrationCommand::RecordDeregistration {
                        answer: DeregistrationAnswer::Busy,
                    },
                ),
            ] {
                left_by_the_manager::<RunnerRegistration>(world, epoch, &instance, id, body);
            }
        }
        hold_the_managers_leases(world, attempt);
    }

    #[test]
    fn should_give_the_waiting_job_another_vm_when_mayflyd_dies_during_the_launch_for_it() {
        // given: CP-17, one queued job, a pool that holds one VM, and `mayflyd` killed before the
        // launch for that job was answered
        let started = std::time::Instant::now();
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        one_at_a_time(&world);
        let _reaped = Reaped(&world);
        github.fake.queue_job(pool_job(9));
        let (cut_off, host) = killed_during_the_launch(&world, started);
        let runner = runner_named(&github, &cut_off.vm);

        // when
        let next = world.start();
        next.ready();
        await_released(&world, &host, cut_off.attempt, left(started));
        let serving = await_attempt(
            &world,
            &host,
            left(started),
            "another runner launched",
            |e| matches!(e, AttemptEvent::RunnerLaunched(_)),
        );
        let counted = mayfly_testkit_shared::poll::try_wait_until(
            left(started),
            "the launch that was cut off counted by the breaker",
            || !failures(&open_journal(&world)).0.is_empty(),
        );
        assert!(counted.is_ok(), "{counted:?}; {}", world.try_status());
        let exit = next.terminate();

        // then: the launch stays unknown and is retired once GitHub removed its runner, before the VM
        // is stopped; it counts once (rule 5 of CP-06); the job has another VM's runner
        assert_eq!(exit, Some(0));
        let journal = open_journal(&world);
        let events = attempt_events(&journal, cut_off.attempt);
        let at = |wanted: &dyn Fn(&AttemptEvent) -> bool| events.iter().position(wanted);
        let unknown = at(&|e| matches!(e, AttemptEvent::DirectiveOutcomeUnknown(_)));
        let retired = at(&|e| {
            matches!(e, AttemptEvent::AttemptRetired(r)
                if r.reason == RetireReason::JitPresumedLeaked)
        });
        let stopped = at(&|e| matches!(e, AttemptEvent::VmStopped(_)));
        assert!(
            unknown.is_some() && unknown < retired && retired < stopped,
            "{events:?}"
        );
        assert!(!github.fake.world().runners.contains_key(&runner));
        assert_ne!(serving.attempt, cut_off.attempt);
        assert_eq!(failures(&journal), (vec![cut_off.attempt], false));
    }

    #[test]
    fn should_never_stop_the_vm_when_a_job_runs_on_a_launch_that_mayflyd_never_saw_answered() {
        // given: CP-17, the same, and the runner takes the job
        use mayfly_control_domain::registration::RegistrationEvent;
        let started = std::time::Instant::now();
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        one_at_a_time(&world);
        let _reaped = Reaped(&world);
        let job = github.fake.queue_job(pool_job(9));
        let (cut_off, host) = killed_during_the_launch(&world, started);
        let runner = runner_named(&github, &cut_off.vm);
        github
            .fake
            .start_job(job, runner)
            .expect("the runner takes the job");
        let refusals = |world: &World| {
            registration_events(&open_journal(world), cut_off.attempt)
                .iter()
                .filter(|e| matches!(e, RegistrationEvent::DeregistrationRefusedBusy(_)))
                .count()
        };
        let stops = |world: &World| {
            attempt_events(&open_journal(world), cut_off.attempt)
                .iter()
                .any(|e| {
                    matches!(
                        e,
                        AttemptEvent::AttemptRetired(_)
                            | AttemptEvent::VmStopped(_)
                            | AttemptEvent::VmDeleted(_)
                    )
                })
        };

        // when: two runs ask GitHub, which answers busy to each, and the second is killed before it
        // withdraws the retirement; then the job completes
        let mut kept = Vec::new();
        let mut epoch = None;
        for asked in 1..=2 {
            let run = world.start();
            epoch = Some(run.ready());
            let waited = mayfly_testkit_shared::poll::try_wait_until(
                left(started),
                "the runner's removal answered busy",
                || refusals(&world) >= asked,
            );
            assert!(waited.is_ok(), "{waited:?}; {}", world.try_status());
            run.kill();
            kept.push(!stops(&world) && world.names().contains(&cut_off.vm));
        }
        killed_before_the_withdrawal(&world, epoch.expect("two runs"), cut_off.attempt);
        github
            .fake
            .complete_job(job, "succeeded")
            .expect("the job completes");
        let last = world.start();
        last.ready();
        let bound = left(started).min(BEFORE_THE_SECOND_PASS);
        await_released(&world, &host, cut_off.attempt, bound);
        let exit = last.terminate();

        // then: the VM left alone under its job, and retired once GitHub removed the runner
        assert_eq!(kept, [true; 2]);
        assert_eq!(exit, Some(0));
        let events = attempt_events(&open_journal(&world), cut_off.attempt);
        assert!(
            events.iter().any(
                |e| matches!(e, AttemptEvent::AttemptRetired(r) if r.reason == RetireReason::JitPresumedLeaked)
            ),
            "{events:?}"
        );
        assert!(deleted(&world).contains(&cut_off.vm));
    }

    #[test]
    fn should_record_an_exit_that_happened_while_mayflyd_was_down_when_it_restarts() {
        // given: a runner launched and recorded listening, whose job would run for an hour;
        // `mayflyd` stopped by SIGTERM (P24: the VM left running, adoptable)
        let started = std::time::Instant::now();
        let (image, registry) = registry();
        let github = ServedGithub::start(daemon_knobs());
        let mut world = serving(&registry, &image, true);
        world.serve_github(&github);
        let _reaped = Reaped(&world);
        std::fs::write(
            world.tart_home().join("faults.toml"),
            runner_rule(3_600_000),
        )
        .expect("the rule");
        github.fake.queue_job(pool_job(9));
        let (daemon, host) = pinned_run(&world);
        let launched = await_attempt(&world, &host, left(started), "a runner launched", |e| {
            matches!(e, AttemptEvent::RunnerLaunched(_))
        });
        assert_eq!(daemon.terminate(), Some(0));
        let before = exits(&open_journal(&world), launched.attempt);

        // when: the runner's job ends while nothing runs (the test ends it in the fake guest's
        // record, which the launcher's status reads), then `mayflyd` starts again
        end_runner_job(&world, &launched.vm);
        let launcher = mayfly_adapter_tart::guest::LAUNCHER;
        let status = world.tart(&["exec", &launched.vm, launcher, "status"]);
        let next = world.start();
        next.ready();
        await_attempt(
            &world,
            &host,
            left(started),
            "the exit recorded after the restart",
            |e| matches!(e, AttemptEvent::RunnerExited(_)),
        );
        let exit = next.terminate();

        // then: the runner could not have exited before the stop, and nothing recorded an exit
        // then; the restarted data plane read the adopted VM's status (no launch reached it in
        // that process) and recorded the exit once
        assert_eq!(before, 0);
        assert!(
            String::from_utf8_lossy(&status.stdout).contains("\"exited\""),
            "{status:?}"
        );
        assert_eq!(exit, Some(0));
        assert_eq!(exits(&open_journal(&world), launched.attempt), 1);
    }

    /// Ends the job of the runner launched in `vm` now, exit code 0, in the fake guest's record
    /// (`$TART_HOME/vms/<name>.json`'s `runner`, which `mayfly-fake-tart`'s launcher reads its
    /// status from), while nothing else writes it (`mayflyd` is stopped).
    ///
    /// The record is replaced by a rename, as the fake writes its own, never rewritten in place:
    /// the VM's foreground `tart run` still reads it every 20 ms, and a read that met the file
    /// truncated and not yet rewritten ended that run as if the VM were gone, so the restarted
    /// daemon observed the VM stopped and never read the exit (about one run in 25).
    fn end_runner_job(world: &World, vm: &str) {
        let dir = world.tart_home().join("vms");
        let path = std::fs::read_dir(&dir)
            .expect("the fake's VM records")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .find(|p| {
                std::fs::read(p)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .is_some_and(|r| r["name"] == vm)
            })
            .unwrap_or_else(|| panic!("no record of {vm} in {}", dir.display()));
        let mut record: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("the record")).expect("json");
        assert!(record["runner"].is_object(), "no runner launched: {record}");
        record["runner"]["job"] = serde_json::json!([0, 0]);
        // a dotted name, which the fake's listing skips, in the same directory as the record
        let staged = dir.join(".end_runner_job.tmp");
        std::fs::write(&staged, serde_json::to_vec(&record).expect("json")).expect("the record");
        std::fs::rename(&staged, &path).expect("the record");
    }
}
