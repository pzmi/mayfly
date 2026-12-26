//! The harness of the end-to-end tests: a [`World`] of the built `mayflyd` and `mayfly`, the fake
//! `tart`, the fake GitHub and the fake registry, and what a test reads of it ([`Events`], the
//! fakes' own records). The sources and the signals are the binary's module documentation's.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mayfly_fake_github::{FakeConfig, FakeGithub, FakeServer, Flow, JobSpec, JobState, Scope};
use mayfly_fake_registry::{FakeRegistry, GuestOs, Images, TartImage, seed_tart_home};
use mayfly_testkit_shared::child_env::cleared;
use mayfly_testkit_shared::poll;
use serde_json::Value;

/// The longest the fake GitHub's thread may take to report its port.
pub const BOUND: Duration = Duration::from_secs(60);

/// What one test may take in all, its cleanup included, within the test runner's own bound
/// (nextest's `ci` profile ends a test after four 30 s periods).
pub const WHOLE_TEST: Duration = Duration::from_secs(115);

/// The part of [`WHOLE_TEST`] kept for the cleanup (stopping the daemon, its VMs and a hung
/// clone), so a test whose waits ran out still cleans up before the runner kills it.
pub const CLEANUP: Duration = Duration::from_secs(20);

/// A test's time, from when its world was made: every wait takes what is left of it, so a
/// failing test ends inside [`WHOLE_TEST`] and leaks no process.
#[derive(Debug, Clone, Copy)]
pub struct Budget(Instant);

impl Budget {
    /// What is left for the test's waits: [`WHOLE_TEST`] less [`CLEANUP`].
    pub fn waits(self) -> Duration {
        WHOLE_TEST
            .saturating_sub(CLEANUP)
            .saturating_sub(self.0.elapsed())
    }

    /// What is left for the cleanup: the rest of [`WHOLE_TEST`].
    pub fn cleanup(self) -> Duration {
        WHOLE_TEST.saturating_sub(self.0.elapsed())
    }
}

pub const POOL: &str = "lin";
pub const ORGANISATION: &str = "example-org";

/// The repository of the organisation the pool's jobs come from unless a test names another.
pub const REPOSITORY: &str = "app";

pub const APP_CLIENT_ID: &str = "Iv1.0123456789abcdef";

/// The repository path the registry publishes the image under.
pub const IMAGE_NAME: &str = "mayfly/runner";

/// The runner version the pool's manifest pins.
const RUNNER_VERSION: &str = "2.330.0";

/// The guest launcher's path in a runner image (the guest contract of DP-05,
/// `mayfly_adapter_tart::guest::LAUNCHER`): the program a launch `exec`s, which fake-tart's rule
/// gives a job.
pub const LAUNCHER: &str = "/usr/local/libexec/mayfly/launcher";

/// What the world's installation is granted (GitHub's implied metadata, the self-hosted runners,
/// the run lookups and the fork check).
pub const GRANTED: &[(&str, &str)] = &[
    ("metadata", "read"),
    ("organization_self_hosted_runners", "write"),
    ("actions", "write"),
    ("organization_administration", "read"),
];

pub fn sibling(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("the test executable");
    let path = exe
        .parent()
        .and_then(Path::parent)
        .expect("target/<profile>/deps/<test>")
        .join(name);
    assert!(
        path.is_file(),
        "{} is not built: `cargo build -p mayfly-cli -p mayfly-fake-tart -p mayfly-launcher`",
        path.display()
    );
    path
}

/// Sets `path`'s permission bits, so that a test's file is not what the umask made it.
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("the mode");
}

pub fn private_dir(path: &Path) {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .expect("a private directory");
}

// ---- the fake GitHub ------------------------------------------------------------------------

/// `mayfly-fake-github` served on a loopback port by a thread of its own, its service URL its
/// own base (so `mayflyd` reaches every route over the socket), in the flow the test names, a poll
/// held one second, its `Default` runner group admitting public repositories (an option of a real
/// group, off by default; `doc/github-scaleset.md` §6.2). Dropped, it stops the server and joins
/// the thread: test support that owns a live thread stops it.
pub struct Github {
    pub fake: FakeGithub,
    pub base: String,
    pub private_pem: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Github {
    pub fn start(flow: Flow) -> Self {
        let keys = mayfly_fake_github::generate_app_key();
        let (public, private) = (keys.public_pem.clone(), keys.private_pem.clone());
        let mut knobs = mayfly_fake_github::Knobs {
            flow,
            poll_hold: Duration::from_secs(1),
            ..mayfly_fake_github::Knobs::default()
        };
        for group in &mut knobs.runner_groups {
            group.allows_public_repositories = true;
        }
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
                            permissions: GRANTED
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
            private_pem: keys.private_pem,
            stop: Some(stop),
            thread: Some(thread),
        }
    }

    /// Queues a push's job of [`REPOSITORY`] for the pool's scale set; returns its id.
    pub fn queue_job(&self, run_id: u64) -> u64 {
        self.queue(run_id, REPOSITORY, "push", "")
    }

    /// Queues a job of the world's organisation for the pool's scale set (labelled with its
    /// name, ADR 0040): of `repository`, triggered by `event`, from the fork `head` (empty: from
    /// the repository itself); returns its id.
    pub fn queue(&self, run_id: u64, repository: &str, event: &str, head: &str) -> u64 {
        self.fake.queue_job(JobSpec {
            owner: ORGANISATION.to_owned(),
            repository: repository.to_owned(),
            run_id,
            event: event.to_owned(),
            head_repository: head.to_owned(),
            labels: vec![POOL.to_owned()],
            ..JobSpec::default()
        })
    }

    /// Where job `job` is.
    pub fn job(&self, job: u64) -> JobState {
        self.fake.world().jobs[&job].state.clone()
    }

    /// Whether job `job` is assigned to the scale set and waits for a runner.
    pub fn waiting(&self, job: u64) -> bool {
        matches!(self.job(job), JobState::Assigned { .. })
    }

    /// The id of the runner registered under `name` (mayfly names a runner after its VM).
    pub fn runner_named(&self, name: &str) -> Option<u64> {
        self.fake
            .world()
            .runners
            .values()
            .find(|r| r.name == name)
            .map(|r| r.id)
    }

    /// Whether the fake holds job `job` finished with `result`.
    pub fn finished(&self, job: u64, result: &str) -> bool {
        matches!(self.job(job), JobState::Finished { result: r } if r == result)
    }

    /// Asserts that no secret of the fake's reached `out`: the App's private key, any token or
    /// JIT config the fake issued (ADR 0014).
    pub fn assert_absent_from(&self, out: &str, what: &str) {
        let key_body: String = self
            .private_pem
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .take(2)
            .collect();
        assert!(!key_body.is_empty());
        assert!(!out.contains(&key_body), "the App key in {what}");
        assert!(!out.contains("PRIVATE KEY"), "a PEM in {what}");
        for token in self.fake.issued_tokens() {
            assert!(!out.contains(&token), "a token in {what}");
        }
    }
}

impl Drop for Github {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// ---- the world --------------------------------------------------------------------------------

/// The pool's demand and the host's slots.
pub struct Demand {
    pub vm_slots: u32,
    pub min_prepared: u32,
    pub max_running: u32,
}

/// What a world is made with.
pub struct Setup {
    pub demand: Demand,
    /// How GitHub hands out jobs: offers ([`Flow::Acquire`], GHES) or direct assignments
    /// ([`Flow::Direct`], github.com).
    pub flow: Flow,
    /// More lines of the pool's table in the configuration.
    pub pool: &'static str,
    /// How long each launched runner runs in its guest, then exits 0; `None`: until
    /// [`World::end_runner`] ends it.
    pub job_ms: Option<u64>,
    /// More rules of fake-tart's `faults.toml`.
    pub faults: &'static str,
}

/// A tempdir holding the state directory, fake-tart's `TART_HOME` in it, a `bin` with the fake
/// `tart`, the pool's manifest and the config; the registry serving the pool's pinned image
/// (seeded in fake-tart's registry too, so its pull and the data plane's verification agree);
/// the fake GitHub the config points at.
pub struct World {
    pub budget: Budget,
    /// Ends the world's fake VMs with this process, however it ends.
    leash: Option<std::fs::File>,
    dir: tempfile::TempDir,
    registry: FakeRegistry,
    image: TartImage,
    /// Another image the registries serve, for [`World::swap_the_pin`].
    other: TartImage,
    moved: std::sync::OnceLock<PathBuf>,
    pub github: Github,
}

impl World {
    /// A world as `setup` says, with fake-tart's `faults.toml` holding the runner's job rule and
    /// the setup's own.
    pub fn new(setup: &Setup) -> Self {
        let Demand {
            vm_slots,
            min_prepared,
            max_running,
        } = setup.demand;
        let budget = Budget(Instant::now());
        let image = TartImage::synthetic(b"e2e-runner-image", GuestOs::Linux);
        let other = TartImage::synthetic(b"e2e-other-image", GuestOs::Linux);
        let served = Images::new()
            .publish(IMAGE_NAME, &image)
            .publish(IMAGE_NAME, &other);
        let registry = FakeRegistry::start(served).expect("a registry");
        let mut world = Self {
            budget,
            leash: None,
            dir: mayfly_testkit_shared::world::private_tempdir().expect("tempdir"),
            registry,
            image: image.clone(),
            other: other.clone(),
            moved: std::sync::OnceLock::new(),
            github: Github::start(setup.flow),
        };
        private_dir(&world.state());
        private_dir(&world.tart_home());
        world.leash =
            Some(mayfly_testkit_shared::world::leash(&world.tart_home()).expect("the leash"));
        mayfly_testkit_shared::world::guests_without_launcher(&world.tart_home()).expect("guests");
        mayfly_testkit_shared::world::shipped_launchers(&world.path("launchers"))
            .expect("launchers");
        private_dir(&world.path("bin"));
        std::os::unix::fs::symlink(sibling("tart"), world.path("bin").join("tart"))
            .expect("the fake tart on PATH");
        let repository = format!("{}/{IMAGE_NAME}", world.registry.host());
        for image in [&image, &other] {
            seed_tart_home(&world.tart_home(), &repository, image).expect("fake-tart's registry");
        }
        std::fs::write(world.path("registry-ca.pem"), world.registry.ca_pem()).expect("the CA");
        std::fs::write(
            world.manifest(),
            format!(
                "schema = 1\nprovider = \"tart\"\nos = \"linux\"\narch = \"arm64\"\nsource = \"{repository}@{digest}\"\nrevision = 1\n\n[runner]\nversion = \"{RUNNER_VERSION}\"\nsha256 = \"{runner}\"\n\n[capabilities]\nguest_agent = true\n",
                digest = image.digest(),
                runner = "c".repeat(64),
            ),
        )
        .expect("the manifest");
        set_mode(&world.manifest(), 0o644);
        // The host's sizing is small enough that the data plane's resource gate (I33), which
        // measures the machine's real free disk and memory, admits the pull, the base and the
        // clones on a CI runner (ver §7.5).
        std::fs::write(
            world.config(),
            format!(
                r#"schema_version = 1
state_dir = "{state}"

[github]
organisation = "{ORGANISATION}"
app_client_id = "{APP_CLIENT_ID}"
installation_id = 1
private_key = "env:MAYFLY_APP_KEY"
api_url = "{api}"

[host]
vm_slots = {slots}
macos_guests = 0
image_disk_gib = 1
clone_disk_gib = 1
reserve_disk_gib = 1
reserve_memory_mib = 512

[provider]
tart_home = "{tart_home}"

[images]
repository = "{repository}"

[[pools]]
name = "{POOL}"
tier = "trusted"
image_manifest = "{manifest}"
guest_os = "linux"
cpu = 2
memory_mib = 1024
min_prepared = {min_prepared}
max_running = {max_running}
{pool}
"#,
                state = world.state().display(),
                api = world.github.base,
                slots = vm_slots,
                pool = setup.pool,
                tart_home = world.tart_home().display(),
                manifest = world.manifest().display(),
            ),
        )
        .expect("the config");
        set_mode(&world.config(), 0o644);
        let runner = setup.job_ms.map_or_else(String::new, |ms| {
            format!("[[rule]]\nid = \"runner-job\"\ncommand = \"exec\"\narg0 = \"{LAUNCHER}\"\njob_ms = {ms}\n")
        });
        std::fs::write(world.tart_home().join("faults.toml"), runner + setup.faults)
            .expect("fake-tart's rules");
        world
    }

    /// Gives the guests mayfly's own launcher, run by fake-tart as a guest's program, and a runner
    /// package whose `run.sh` is `run`; before [`World::start`]. The setup has no `job_ms`: a rule
    /// for the emulated launcher is refused there.
    pub fn with_the_real_launcher(self, run: &str) -> Self {
        let home = self.tart_home();
        std::fs::remove_dir_all(self.path("launchers")).expect("the emulated launchers");
        mayfly_testkit_shared::world::real_launcher(
            &self.path("launchers"),
            &home,
            &sibling("launcher"),
        )
        .expect("the launcher");
        let image = home.join("image-root");
        let package = mayfly_testkit_shared::world::runner_package(RUNNER_VERSION, run, |_| Ok(()))
            .expect("a runner package");
        mayfly_testkit_shared::world::guest_programs(&image, &package)
            .expect("the guests' programs");
        let sum = Command::new("sha256sum")
            .arg(image.join("package.tar.gz"))
            .output()
            .expect("sha256sum");
        let sum = String::from_utf8(sum.stdout).expect("text");
        let manifest = std::fs::read_to_string(self.manifest()).expect("the manifest");
        std::fs::write(
            self.manifest(),
            manifest.replace(&"c".repeat(64), &sum[..64]),
        )
        .expect("the package's checksum");
        self
    }

    /// The runner's folder in the guest `vm`, when fake-tart's guests have files.
    pub fn runner_dir(&self, vm: &str) -> PathBuf {
        let guest = self.tart_home().join("guests").join(vm);
        guest.join("usr/local/var/mayfly/runner")
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn state(&self) -> PathBuf {
        self.path("state")
    }

    pub fn tart_home(&self) -> PathBuf {
        self.moved
            .get()
            .cloned()
            .unwrap_or_else(|| self.state().join("tart"))
    }

    /// Points the config, and this world's own `tart`, at `to`. Once per world.
    pub fn move_tart_home(&self, to: &Path) {
        let text = std::fs::read_to_string(self.config()).expect("the config");
        let line = |home: &Path| format!("tart_home = \"{}\"", home.display());
        let old = line(&self.tart_home());
        assert!(text.contains(&old), "{old}");
        std::fs::write(self.config(), text.replace(&old, &line(to))).expect("the config");
        self.moved.set(to.to_path_buf()).expect("one move");
    }

    /// Makes `home` a `TART_HOME` of its own, empty but for fake-tart's registry and the old
    /// one's rules and kind of guests, with a leash for its VMs.
    pub fn new_tart_home(&self, home: &Path) -> std::fs::File {
        private_dir(home);
        let repository = format!("{}/{IMAGE_NAME}", self.registry.host());
        seed_tart_home(home, &repository, &self.image).expect("fake-tart's registry");
        for file in ["faults.toml", "guest.toml"] {
            std::fs::copy(self.tart_home().join(file), home.join(file)).expect("fake-tart's rules");
        }
        mayfly_testkit_shared::world::leash(home).expect("the leash")
    }

    /// Points the pool's manifest at the other image, or back at the first: the next start pins it.
    pub fn swap_the_pin(&self) {
        let text = std::fs::read_to_string(self.manifest()).expect("the manifest");
        let (first, other) = (self.image.digest(), self.other.digest());
        let (from, to) = if text.contains(first) {
            (first, other)
        } else {
            (other, first)
        };
        std::fs::write(self.manifest(), text.replace(from, to)).expect("the manifest");
    }

    pub fn config(&self) -> PathBuf {
        self.path("config.toml")
    }

    pub fn manifest(&self) -> PathBuf {
        self.path("lin.toml")
    }

    /// Where [`World::start`] writes the daemon's stderr.
    pub fn log(&self) -> PathBuf {
        self.path("mayflyd.stderr")
    }

    /// Starts `mayflyd` (the built binary) with a cleared environment: the fake `tart` on
    /// `PATH`, the App key behind the config's `env:` reference, the registry's CA as its trust,
    /// and waits for its ready line within the test's budget. Its stdout (ready lines only) goes
    /// to a channel through a reader thread the [`Daemon`] joins, its stderr to [`World::log`].
    pub fn start(&self) -> Daemon {
        let mut daemon = self.launch(&self.log(), |command| {
            command
                .env("MAYFLY_APP_KEY", &self.github.private_pem)
                .env("SSL_CERT_FILE", self.path("registry-ca.pem"));
        });
        daemon.ready(self.budget.waits());
        daemon
    }

    /// [`World::start`] without the wait for the ready line: for a run whose recovery is held,
    /// which answers its operator meanwhile.
    pub fn start_unready(&self) -> Daemon {
        self.launch(&self.log(), |command| {
            command
                .env("MAYFLY_APP_KEY", &self.github.private_pem)
                .env("SSL_CERT_FILE", self.path("registry-ca.pem"));
        })
    }

    /// The fake `tart` over the world's `TART_HOME`, as an operator's own would be run.
    pub fn tart(&self, args: &[&str]) {
        let ran = cleared(sibling("tart"))
            .env("TART_HOME", self.tart_home())
            .args(args)
            .output()
            .expect("run the fake tart");
        assert!(ran.status.success(), "tart {args:?}: {ran:?}");
    }

    /// Starts `mayflyd --role control` (LNK-01): the App key, and no registry trust, since it
    /// pulls nothing. Its first ready line follows only once a data plane joined.
    pub fn start_control(&self) -> Daemon {
        self.launch(&self.log(), |command| {
            command
                .env("MAYFLY_APP_KEY", &self.github.private_pem)
                .args(["--role", "control"]);
        })
    }

    /// Where [`World::start_data`] writes the data plane's stderr.
    pub fn data_log(&self) -> PathBuf {
        self.path("mayflyd-data.stderr")
    }

    /// Starts `mayflyd --role data`: the registry's trust, and no App key, since it asks GitHub
    /// nothing.
    pub fn start_data(&self) -> Daemon {
        self.launch(&self.data_log(), |command| {
            command
                .env("SSL_CERT_FILE", self.path("registry-ca.pem"))
                .args(["--role", "data"]);
        })
    }

    fn launch(&self, log: &Path, with: impl FnOnce(&mut Command)) -> Daemon {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .expect("the daemon's log");
        let mut command = cleared(assert_cmd::cargo::cargo_bin("mayflyd"));
        command
            .env("PATH", self.path("bin"))
            .env("HOME", self.path("home"))
            .arg("--config")
            .arg(self.config())
            .arg("--guest-launchers")
            .arg(self.path("launchers"));
        with(&mut command);
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .expect("start mayflyd");
        let stdout = child.stdout.take().expect("stdout");
        let (lines, received) = mpsc::channel();
        let (done, finished) = mpsc::channel::<()>();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if lines.send(line).is_err() {
                    break;
                }
            }
            let _ = done.send(());
        });
        Daemon {
            child,
            received,
            reader: Some((reader, finished)),
            stdout: Vec::new(),
            budget: self.budget,
        }
    }

    /// `mayfly --config <config> <args>` (the built binary), with a cleared environment.
    pub fn mayfly(&self, args: &[&str]) -> std::process::Output {
        cleared(assert_cmd::cargo::cargo_bin("mayfly"))
            .arg("--config")
            .arg(self.config())
            .args(args)
            .output()
            .expect("run mayfly")
    }

    /// `mayfly status --json`, parsed; `Null` when it did not answer one (a poll tries again).
    pub fn status(&self) -> Value {
        let output = self.mayfly(&["status", "--json"]);
        if output.status.code() != Some(0) {
            return Value::Null;
        }
        serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
    }

    /// Every event the journal recorded in the last hour, every stream, as `mayfly events
    /// --since 1h --json` answers them (RT-03's `EventLine`s), in stream-revision order per
    /// stream. Empty when the daemon did not answer.
    pub fn events(&self) -> Events {
        let output = self.mayfly(&["events", "--since", "1h", "--json"]);
        if output.status.code() != Some(0) {
            return Events(Vec::new());
        }
        let mut lines: Vec<Value> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|l| l["stream"].is_string() && l["revision"].is_u64())
            .collect();
        lines.sort_by(|a, b| {
            (a["stream"].as_str(), a["revision"].as_u64())
                .cmp(&(b["stream"].as_str(), b["revision"].as_u64()))
        });
        Events(lines)
    }

    /// The fake's invocation log, parsed line by line.
    pub fn invocations(&self) -> Vec<Value> {
        std::fs::read_to_string(self.tart_home().join("invocations.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect()
    }

    /// The fake's `effect` records of `kind` on an `mf-*` VM (an attempt's, never the base's),
    /// in log order: the VMs' names.
    pub fn effects(&self, kind: &str) -> Vec<String> {
        self.invocations()
            .iter()
            .filter(|r| r["event"] == "effect" && r["kind"] == kind)
            .filter_map(|r| r["vm"].as_str().filter(|vm| vm.starts_with("mf-")))
            .map(str::to_owned)
            .collect()
    }

    /// The most `mf-*` VMs that existed at once in fake-tart, from its `vm_cloned` and
    /// `vm_deleted` effects in log order (each written when the command changed state).
    pub fn peak_vms(&self) -> usize {
        let mut live = BTreeSet::new();
        let mut peak = 0;
        for record in self.invocations() {
            let Some(vm) = record["vm"].as_str().filter(|vm| vm.starts_with("mf-")) else {
                continue;
            };
            match record["kind"].as_str() {
                Some("vm_cloned") => {
                    live.insert(vm.to_owned());
                }
                Some("vm_deleted") => {
                    live.remove(vm);
                }
                _ => {}
            }
            peak = peak.max(live.len());
        }
        peak
    }

    /// How often the data plane asked the guest of `vm` for its runner's status
    /// (`exec <vm> <launcher> status` in the invocation log): once every ten seconds while the VM
    /// runs (`mayfly_composition::daemon`'s `RUNNER_STATUS_EVERY`), whatever the control plane does.
    pub fn status_reads(&self, vm: &str) -> usize {
        let read = serde_json::json!(["exec", vm, LAUNCHER, "status"]);
        self.invocations()
            .iter()
            .filter(|r| r["event"] == "invoke" && r["argv"] == read)
            .count()
    }

    /// Ends the runner launched in `vm`, exit code 0: its guest's record in fake-tart
    /// (`vms/<name>.json`, whose `runner.job` is the run's length and exit code) is changed as
    /// fake-tart changes one, under the home's lock and by a rename, since the daemon's `tart`
    /// commands read and write the same record meanwhile.
    pub fn end_runner(&self, vm: &str) {
        let home = self.tart_home();
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .open(home.join("fake-tart.lock"))
            .expect("fake-tart's lock file");
        lock.lock().expect("fake-tart's lock");
        let path = home.join("vms").join(format!("{vm}.json"));
        let mut record: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("the VM's record")).expect("json");
        assert!(record["runner"].is_object(), "no runner launched: {record}");
        record["runner"]["job"] = serde_json::json!([0, 0]);
        let next = home.join("vms").join(format!(".{vm}.e2e.tmp"));
        std::fs::write(&next, serde_json::to_vec(&record).expect("json")).expect("the new record");
        std::fs::rename(&next, &path).expect("the record replaced");
    }

    /// The `mf-*` VMs `tart list` shows now, as an operator's own `tart` would list them.
    pub fn vms(&self) -> BTreeSet<String> {
        self.all_vms()
            .into_iter()
            .filter(|name| name.starts_with("mf-"))
            .collect()
    }

    /// Every VM `tart list` shows now, the image base included.
    pub fn all_vms(&self) -> BTreeSet<String> {
        let listed = cleared(sibling("tart"))
            .env("TART_HOME", self.tart_home())
            .args(["list", "--format", "json"])
            .output()
            .expect("run the fake tart");
        let listed: Value = serde_json::from_slice(&listed.stdout).expect("tart list json");
        listed
            .as_array()
            .expect("a list")
            .iter()
            .filter_map(|vm| vm["Name"].as_str())
            .map(str::to_owned)
            .collect()
    }

    pub fn daemon_output(&self) -> String {
        std::fs::read_to_string(self.log()).unwrap_or_default()
    }

    /// The last lines of mayflyd's stderr, for a failure's message.
    fn daemon_output_end(&self) -> String {
        let output = self.daemon_output();
        let lines: Vec<&str> = output.lines().collect();
        lines[lines.len().saturating_sub(40)..].join("\n")
    }

    /// Waits, by a bounded poll of `mayfly events`, until `done` holds of the journal's history;
    /// on a timeout names what the status and the history showed.
    pub fn await_events(
        &self,
        bound: Duration,
        what: &str,
        mut done: impl FnMut(&Events) -> bool,
    ) -> Events {
        let mut last = Events(Vec::new());
        let waited = poll::try_wait_until(bound, what, || {
            last = self.events();
            done(&last)
        });
        if let Err(timed_out) = waited {
            panic!(
                "{timed_out}; status: {}; attempts: {:?}; placements: {}; the end of mayflyd's log:\n{}",
                self.status(),
                last.attempts(),
                last.placements(),
                self.daemon_output_end()
            );
        }
        last
    }
}

/// Stops every VM the daemon left running in the world's `TART_HOME` with `tart stop` and waits
/// for each shim to exit, when dropped (declared after the world and before the daemon, so
/// dropped after the daemon and before the world). A `tart run` that does not end is killed by
/// the pid its shim recorded, a process this test's daemon started.
pub struct Reaped<'w>(pub &'w World);

impl Drop for Reaped<'_> {
    fn drop(&mut self) {
        let tart = |args: &[&str]| {
            cleared(sibling("tart"))
                .env("TART_HOME", self.0.tart_home())
                .args(args)
                .output()
        };
        let entries: Vec<Value> = tart(&["list", "--format", "json"])
            .ok()
            .and_then(|out| serde_json::from_slice(&out.stdout).ok())
            .unwrap_or_default();
        for entry in entries.iter().filter(|e| e["Running"] == true) {
            if let Some(name) = entry["Name"].as_str() {
                let _stopped = tart(&["stop", name, "--timeout", "5"]);
            }
        }
        let Ok(dirs) = std::fs::read_dir(self.0.state().join("shims")) else {
            return;
        };
        for dir in dirs.filter_map(Result::ok).map(|e| e.path()) {
            // the shim's record names the `tart run` child it started
            let record = || -> Value {
                std::fs::read(dir.join("shim.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or(Value::Null)
            };
            let released = || shim_released(&dir);
            let bound = self.0.budget.cleanup();
            if poll::try_wait_until(bound, "a shim to exit after its VM stopped", released).is_ok()
            {
                continue;
            }
            if let Some(pid) = record()["child_pid"]
                .as_u64()
                .and_then(|p| i32::try_from(p).ok())
                .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
                let _ = poll::try_wait_until(
                    self.0.budget.cleanup(),
                    "a shim to exit after its run was killed",
                    || shim_released(&dir),
                );
            }
        }
    }
}

/// Whether the shim of `dir` let go of its lock (its process exited): a shim holds an exclusive
/// `flock` on `shim.lock` for as long as it lives (ADR 0037, `mayfly_adapter_tart::shim`), so a
/// non-blocking lock of ours succeeds only once it is gone (and is dropped at once).
pub fn shim_released(dir: &Path) -> bool {
    let Ok(file) = std::fs::File::open(dir.join("shim.lock")) else {
        return true;
    };
    file.try_lock_shared().is_ok()
}

/// A started `mayflyd`; killed if still running when dropped, and its stdout reader joined
/// once it exited. The reader ends at the pipe's end, which the daemon's exit closes because
/// no child of `mayflyd` inherits its stdout (every child it starts gets its own pipes or
/// `/dev/null`); the join still waits only for the reader's done signal, bounded by the budget.
pub struct Daemon {
    child: Child,
    received: mpsc::Receiver<String>,
    /// The stdout reader and its done signal, until joined.
    reader: Option<(std::thread::JoinHandle<()>, mpsc::Receiver<()>)>,
    /// Every stdout line read so far.
    stdout: Vec<String>,
    budget: Budget,
}

/// How a [`Daemon`] stopped on a signal.
pub struct Stopped {
    pub code: Option<i32>,
    /// Everything it wrote to stdout.
    pub stdout: String,
}

impl Daemon {
    /// Waits up to `bound` for the next ready line, the daemon's documented "recovery finished"
    /// signal.
    pub fn ready(&mut self, bound: Duration) {
        let line = self
            .received
            .recv_timeout(bound)
            .unwrap_or_else(|e| panic!("no ready line within {bound:?}: {e}"));
        assert!(line.starts_with("mayflyd ready "), "{line}");
        assert!(line.ends_with(" mode=normal"), "{line}");
        self.stdout.push(line);
    }

    /// Joins the stdout reader of an exited daemon once it signalled its end, within the
    /// cleanup budget, and keeps what it read last. `Err` names a reader still blocked: some
    /// process holds the daemon's stdout open, against the invariant on [`Daemon`].
    pub fn join_reader(&mut self) -> Result<(), String> {
        if let Some((reader, finished)) = self.reader.take() {
            let bound = self.budget.cleanup();
            if finished.recv_timeout(bound).is_err() {
                return Err(format!(
                    "mayflyd's stdout still open {bound:?} after its exit: a process inherited it"
                ));
            }
            let _ = reader.join();
        }
        self.stdout.extend(self.received.try_iter());
        Ok(())
    }

    /// SIGKILL, then reaped: the crash the third test injects.
    pub fn kill(mut self) {
        self.child.kill().expect("SIGKILL");
        self.child.wait().expect("reaped");
        self.join_reader().unwrap_or_else(|why| panic!("{why}"));
    }

    /// SIGTERM to this test's own daemon, by its pid; its exit code and its stdout once it
    /// exited.
    pub fn terminate(self) -> Stopped {
        self.signal(rustix::process::Signal::TERM);
        let bound = self.budget.cleanup();
        self.exited(bound, "mayflyd to exit after SIGTERM")
    }

    /// Ctrl-C to this test's own daemon: one SIGINT, by its pid.
    pub fn interrupt(&self) {
        self.signal(rustix::process::Signal::INT);
    }

    fn signal(&self, signal: rustix::process::Signal) {
        let pid = rustix::process::Pid::from_child(&self.child);
        rustix::process::kill_process(pid, signal).expect("a signal to the daemon");
    }

    /// Waits up to `bound` for the daemon to exit by itself; its exit code and its stdout.
    pub fn exited(mut self, bound: Duration, what: &str) -> Stopped {
        let mut status = None;
        poll::wait_until(bound, what, || {
            status = self.child.try_wait().expect("try_wait");
            status.is_some()
        });
        self.join_reader().unwrap_or_else(|why| panic!("{why}"));
        Stopped {
            code: status.and_then(|s| s.code()),
            stdout: self.stdout.join("\n"),
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // never a panic in a drop (it may run while unwinding): a reader still blocked is left
        let _ = self.join_reader();
    }
}

// ---- the journal's history, as `mayfly events` shows it -------------------------------------

/// One attempt's events, from its stream.
#[derive(Debug, Default)]
pub struct AttemptHistory {
    /// Its VM, from `attempt_started`.
    pub vm: Option<String>,
    /// Its event kinds, in revision order.
    pub kinds: Vec<String>,
    /// The reason of its `attempt_retired`.
    pub retired: Option<String>,
}

impl AttemptHistory {
    pub fn has(&self, kind: &str) -> bool {
        self.kinds.iter().any(|k| k == kind)
    }
}

/// `mayfly events --since 1h --json`'s lines, ordered by stream and revision.
pub struct Events(pub Vec<Value>);

impl Events {
    /// Each attempt's history, by attempt id.
    pub fn attempts(&self) -> BTreeMap<String, AttemptHistory> {
        let mut attempts: BTreeMap<String, AttemptHistory> = BTreeMap::new();
        for line in &self.0 {
            let Some(id) = line["stream"]
                .as_str()
                .and_then(|s| s.strip_prefix("attempt-"))
            else {
                continue;
            };
            let entry = attempts.entry(id.to_owned()).or_default();
            let kind = line["kind"].as_str().unwrap_or_default();
            match kind {
                "attempt_started" => {
                    entry.vm = line["payload"]["vm_name"].as_str().map(str::to_owned);
                }
                "attempt_retired" => {
                    entry.retired = line["payload"]["reason"].as_str().map(str::to_owned);
                }
                _ => {}
            }
            entry.kinds.push(kind.to_owned());
        }
        attempts
    }

    /// The host stream's slot events in revision order, as `(kind, attempt id)`.
    pub fn slots(&self) -> Vec<(String, String)> {
        self.0
            .iter()
            .filter(|l| l["stream"].as_str().is_some_and(|s| s.starts_with("host-")))
            .filter(|l| matches!(l["kind"].as_str(), Some("slot_reserved" | "slot_released")))
            .map(|l| {
                (
                    l["kind"].as_str().unwrap_or_default().to_owned(),
                    l["payload"]["attempt_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                )
            })
            .collect()
    }

    /// The most leases the host held at once, replaying its stream in order.
    pub fn peak_leases(&self) -> usize {
        let mut held = BTreeSet::new();
        let mut peak = 0;
        for (kind, attempt) in self.slots() {
            if kind == "slot_reserved" {
                held.insert(attempt);
            } else {
                held.remove(&attempt);
            }
            peak = peak.max(held.len());
        }
        peak
    }

    /// Whether the stream of `attempt` holds an event of `kind`: false of a history that did not
    /// answer, so a poll asks again.
    pub fn has(&self, attempt: &str, kind: &str) -> bool {
        self.attempts().get(attempt).is_some_and(|h| h.has(kind))
    }

    /// When the first event of `kind` of `stream` was recorded, in store milliseconds.
    pub fn recorded_at(&self, stream: &str, kind: &str) -> Option<u64> {
        self.0
            .iter()
            .find(|l| l["stream"] == stream && l["kind"] == kind)
            .and_then(|l| l["recorded_at"].as_u64())
    }

    /// Each runner name whose registration was requested, with how many times GitHub's mint for
    /// it was journaled (one stream may ask once only, I19; two streams could name one runner).
    pub fn issues_by_name(&self) -> BTreeMap<String, usize> {
        let of = |kind: &'static str| self.0.iter().filter(move |l| l["kind"] == kind);
        let mut issues = BTreeMap::new();
        for requested in of("registration_requested") {
            let name = requested["payload"]["runner_name"]
                .as_str()
                .unwrap_or_default();
            *issues.entry(name.to_owned()).or_default() += of("registration_issued")
                .filter(|l| l["stream"] == requested["stream"])
                .count();
        }
        issues
    }

    /// The payloads of the events of `kind`, in revision order per stream.
    pub fn payloads<'e>(&'e self, kind: &'e str) -> impl Iterator<Item = &'e Value> {
        self.0
            .iter()
            .filter(move |l| l["kind"] == kind)
            .map(|l| &l["payload"])
    }

    /// The streams whose revisions here do not run from 0 without a gap: none when the history is
    /// complete (`mayfly events` answers the newest events only, up to a limit).
    pub fn gaps(&self) -> Vec<String> {
        let mut next: BTreeMap<&str, u64> = BTreeMap::new();
        let mut gaps = Vec::new();
        for line in &self.0 {
            let stream = line["stream"].as_str().unwrap_or_default();
            let expected = next.entry(stream).or_default();
            if line["revision"] != *expected {
                gaps.push(format!("{stream} at {expected}"));
            }
            *expected += 1;
        }
        gaps
    }

    /// The events of the image placements, a line each, for a failure's message: a refused one
    /// says why.
    fn placements(&self) -> String {
        let of_a_placement = |l: &&Value| {
            let stream = l["stream"].as_str();
            stream.is_some_and(|stream| stream.contains("placement"))
        };
        let lines = self.0.iter().filter(of_a_placement);
        lines.map(|l| format!("\n{l}")).collect()
    }

    /// Whether the host released the lease of `attempt`.
    pub fn released(&self, attempt: &str) -> bool {
        self.slots()
            .iter()
            .any(|(kind, a)| kind == "slot_released" && a == attempt)
    }

    /// The kinds of the host runs' events, in order.
    pub fn host_run_kinds(&self) -> Vec<String> {
        self.0
            .iter()
            .filter(|l| {
                l["stream"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("hostrun-"))
            })
            .filter_map(|l| l["kind"].as_str().map(str::to_owned))
            .collect()
    }
}
