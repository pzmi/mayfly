//! `mayfly service install|uninstall` (ADR 0095) over a tempdir home and a fake launchd, and
//! the `launchctl` adapter over a script in its place: no test runs a real `launchctl`.

use std::path::{Path, PathBuf};

use mayfly_composition::paths;
use mayfly_composition::paths::{PlatformEnv, Whereabouts};
use mayfly_composition::service::launchctl::{Launchctl, LaunchctlError, Launchd};
use mayfly_composition::service::places;
use mayfly_composition::service::plist::{EXIT_TIMEOUT, LABEL, Plist};
use mayfly_composition::service::{
    self, Done, Installed, NextStart, Request, ServiceError, State, Told, Uninstalled,
    abandonment::Refusal, log_path, plist_path, record_path,
};
use mayfly_composition::state_dir::StateDirLock;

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

/// The Tart folder `folder` with the VMs `vms`, made if need be: private whatever the umask,
/// since a `vms` the group can write in is refused.
fn private_tart_folder(folder: &Path, vms: &[&str]) {
    ok(std::fs::create_dir_all(folder.join("vms")));
    set_mode(folder, 0o700);
    set_mode(&folder.join("vms"), 0o700);
    for vm in vms {
        ok(std::fs::create_dir_all(folder.join("vms").join(vm)));
    }
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    ok(std::fs::metadata(path)).permissions().mode() & 0o7777
}

fn write(path: &Path, text: &str, bits: u32) {
    ok(std::fs::write(path, text));
    set_mode(path, bits);
}

/// Something done to the world in the middle of an install.
type Hook = Box<dyn FnMut()>;

/// A launchd in memory.
#[derive(Default)]
struct Fake {
    loaded: bool,
    calls: Vec<String>,
    bootstrap_fails: bool,
    /// `bootout` answers but the job stays.
    stuck: bool,
    /// `bootout` answers "Operation now in progress" and the job is gone this many looks later.
    leaving: Option<u32>,
    going: Option<u32>,
    on_loaded: Option<Hook>,
    on_bootstrap: Option<Hook>,
    /// `print` fails once `bootout` was asked.
    mute_after_bootout: bool,
    on_bootout: Option<Hook>,
    /// Where `bootstrap` makes a daemon answer.
    daemon: Option<PathBuf>,
    listener: Option<std::os::unix::net::UnixListener>,
}

impl Fake {
    fn failed(subcommand: &'static str) -> LaunchctlError {
        LaunchctlError {
            subcommand,
            why: "exited 5: a fake failure".to_owned(),
        }
    }
}

impl Launchd for Fake {
    fn loaded(&mut self, label: &str) -> Result<bool, LaunchctlError> {
        assert_eq!(label, "io.github.pzmi.mayfly");
        if let Some(hook) = &mut self.on_loaded {
            hook();
        }
        if self.mute_after_bootout && self.calls.iter().any(|call| call == "bootout") {
            return Err(Self::failed("print"));
        }
        match self.going {
            Some(0) => (self.going, self.loaded) = (None, false),
            Some(looks) => self.going = Some(looks - 1),
            None => {}
        }
        Ok(self.loaded)
    }

    fn bootstrap(&mut self, _plist: &Path) -> Result<(), LaunchctlError> {
        self.calls.push("bootstrap".to_owned());
        if let Some(hook) = &mut self.on_bootstrap {
            hook();
        }
        if self.bootstrap_fails {
            return Err(Self::failed("bootstrap"));
        }
        self.loaded = true;
        if let Some(socket) = &self.daemon {
            let _ = std::fs::remove_file(socket);
            self.listener = Some(ok(std::os::unix::net::UnixListener::bind(socket)));
        }
        Ok(())
    }

    fn bootout(&mut self, _plist: &Path) -> Result<(), LaunchctlError> {
        self.calls.push("bootout".to_owned());
        if let Some(hook) = &mut self.on_bootout {
            hook();
        }
        if !self.loaded {
            return Err(Self::failed("bootout"));
        }
        if let Some(looks) = self.leaving {
            self.going = Some(looks);
            return Err(Self::failed("bootout"));
        }
        self.loaded = self.stuck;
        Ok(())
    }

    fn pause(&mut self) {}
}

/// A user's home, a configuration `mayflyd` accepts and the three programs.
struct World {
    dir: tempfile::TempDir,
    request: Request,
    /// What the daemon answers when asked for its VMs.
    vms: Result<usize, String>,
}

/// The host id the world's state directory holds.
const HOST: &str = "h1";

/// What the daemon of the world's state directory tells with `vms` VMs.
fn told(vms: usize) -> Told {
    Told {
        vms,
        host: HOST.to_owned(),
    }
}

/// The user asked for: root's files are any user's to run, so a root test asks as another.
fn uid() -> u32 {
    match mayfly_composition::trusted_file::effective_uid() {
        0 => 501,
        own => own,
    }
}

impl World {
    fn new() -> Self {
        let dir = ok(tempfile::tempdir());
        set_mode(dir.path(), 0o700);
        let at = |name: &str| dir.path().join(name);
        for name in ["home", "bin", "state"] {
            ok(std::fs::create_dir(at(name)));
            set_mode(&at(name), 0o700);
        }
        for name in ["mayflyd", "mayfly", "tart"] {
            write(&at("bin").join(name), "", 0o755);
        }
        let launchers = at(mayfly_composition::guest_launchers::FOLDER);
        ok(mayfly_testkit_shared::world::shipped_launchers(&launchers));
        write(&at("state").join("host-id"), "h1\n", 0o600);
        let repository = "127.0.0.1/mayfly/runner";
        write(
            &at("lin.toml"),
            &format!(
                "schema = 1\nprovider = \"tart\"\nos = \"linux\"\narch = \"arm64\"\nsource = \"{repository}@sha256:{}\"\nrevision = 1\n\n[runner]\nversion = \"2.330.0\"\nsha256 = \"{}\"\n\n[capabilities]\nguest_agent = true\n",
                "a".repeat(64),
                "c".repeat(64)
            ),
            0o644,
        );
        write(
            &at("config.toml"),
            &format!(
                r#"schema_version = 1
state_dir = "{state}"

[github]
organisation = "example-org"
app_client_id = "Iv1.0123456789abcdef"
installation_id = 1
private_key = "file:{state}/app.pem"

[images]
repository = "{repository}"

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
                state = at("state").display(),
                manifest = at("lin.toml").display(),
            ),
            0o644,
        );
        let request = Request {
            home: at("home"),
            uid: uid(),
            config: at("config.toml"),
            mayflyd: at("bin").join("mayflyd"),
            tart: at("bin").join("tart"),
            replace: false,
            start_looks: 3,
            leave_vms: false,
            leave: Vec::new(),
        };
        Self {
            dir,
            request,
            vms: Ok(0),
        }
    }

    fn env(&self) -> PlatformEnv {
        PlatformEnv {
            home: Some(self.request.home.clone()),
            ..PlatformEnv::default()
        }
    }

    fn vms(&self, socket: &Path) -> Result<usize, String> {
        assert!(socket.ends_with("mayfly.sock"), "{}", socket.display());
        self.vms.clone()
    }

    fn edit_config(&self, from: &str, to: &str) {
        let text = ok(std::fs::read_to_string(&self.request.config));
        assert!(text.contains(from), "{from}");
        write(&self.request.config, &text.replace(from, to), 0o644);
    }

    fn install(&self, launchd: &mut Fake) -> Result<Installed, ServiceError> {
        self.done(launchd).map(|done| done.installed)
    }

    fn done(&self, launchd: &mut Fake) -> Result<Done, ServiceError> {
        let env = self.env();
        service::install(&self.request, &env, launchd, &|socket| {
            self.vms(socket).map(told)
        })
    }

    fn uninstall(&self, launchd: &mut Fake) -> Result<Uninstalled, ServiceError> {
        service::uninstall(
            &self.request.home,
            self.request.uid,
            &self.env(),
            false,
            launchd,
            &|socket| self.vms(socket).map(told),
        )
    }

    fn inspect(&self, launchd: &mut Fake) -> State {
        ok(service::inspect(
            &self.request.home,
            self.request.uid,
            &self.env(),
            launchd,
        ))
    }

    fn plist(&self) -> PathBuf {
        plist_path(&self.request.home)
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    /// The configuration asked for, now at another path: a replacement.
    fn ask_for_another_config(&mut self) {
        let other = self.dir.path().join("other.toml");
        ok(std::fs::copy(&self.request.config, &other));
        set_mode(&other, 0o644);
        self.request.config = other;
        self.request.replace = true;
    }

    /// Every file under the home, sorted, relative to it.
    fn files(&self) -> Vec<String> {
        fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
            for entry in ok(std::fs::read_dir(dir)).map(ok) {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, root, out);
                } else {
                    out.push(ok(path.strip_prefix(root)).display().to_string());
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.request.home, &self.request.home, &mut out);
        out.sort();
        out
    }
}

const PLIST: &str = "Library/LaunchAgents/io.github.pzmi.mayfly.plist";
const RECORD: &str = "Library/Application Support/mayfly/service.json";

#[test]
fn should_write_the_golden_plist_when_the_paths_are_given() {
    // given: a path with characters XML reserves
    let plist = Plist {
        mayflyd: "/opt/homebrew/bin/mayflyd".into(),
        config: "/Users/ci/a&b <c>/mayfly.toml".into(),
        tart: "/opt/homebrew/bin/tart".into(),
        log: "/Users/ci/Library/Logs/mayfly/mayflyd.log".into(),
        installed: paths::Whereabouts {
            state_dir: "/Users/ci/Library/Application Support/mayfly".into(),
            tart_home: "/Volumes/a&b/tart".into(),
            socket: "/Users/ci/Library/Application Support/mayfly/mayfly.sock".into(),
        },
    };

    // when
    let text = ok(plist.render());

    // then: and the wait before SIGKILL is past the daemon's own stop bounds
    assert_eq!(
        text,
        include_str!("fixtures/service/io.github.pzmi.mayfly.plist")
    );
    assert_eq!(EXIT_TIMEOUT.as_secs(), 45);
    let bounds = mayfly_composition::daemon::SHUTDOWN_DEADLINE
        + mayfly_composition::daemon::RUNTIME_SHUTDOWN;
    assert!(EXIT_TIMEOUT > bounds);
}

#[test]
fn should_refuse_a_path_when_the_plist_cannot_carry_it() {
    // given
    let good = Plist {
        mayflyd: "/b/mayflyd".into(),
        config: "/c".into(),
        tart: "/b/tart".into(),
        log: "/l".into(),
        installed: paths::Whereabouts::default(),
    };
    let newline = Plist {
        config: "/c\nd".into(),
        ..good.clone()
    };
    let colon = Plist {
        tart: "/a:b/tart".into(),
        ..good.clone()
    };

    // when
    let rendered = [good, newline, colon].map(|p| p.render().is_ok());

    // then
    assert_eq!(rendered, [true, false, false]);
}

#[test]
fn should_write_and_load_the_service_when_nothing_is_installed() {
    // given
    let world = World::new();
    let mut launchd = Fake::default();

    // when
    let installed = ok(world.install(&mut launchd));

    // then
    assert_eq!(installed, Installed::New);
    assert_eq!(launchd.calls, ["bootstrap"]);
    assert_eq!(world.files(), [RECORD, PLIST]);
    assert_eq!(mode(&world.plist()), 0o644);
    assert_eq!(mode(&record_path(&world.request.home)), 0o600);
    let log = log_path(&world.request.home);
    assert_eq!(mode(log.parent().expect("the log's directory")), 0o700);
    let plist = ok(std::fs::read_to_string(world.plist()));
    for part in [
        world.request.config.display().to_string(),
        world.request.mayflyd.display().to_string(),
        log.display().to_string(),
        "<string>--launchd</string>".to_owned(),
    ] {
        assert!(plist.contains(&part), "{part}: {plist}");
    }
    assert!(!plist.contains("app.pem"), "{plist}");
    assert_eq!(
        world.inspect(&mut launchd),
        State::Installed {
            loaded: true,
            next: NextStart::AsInstalled,
        }
    );
}

#[test]
fn should_only_load_it_when_the_same_service_is_installed_again() {
    // given: installed, then unloaded
    let world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let before = ok(std::fs::read(world.plist()));

    // when
    let loaded = ok(world.install(&mut launchd));
    launchd.loaded = false;
    let unloaded = ok(world.install(&mut launchd));

    // then
    assert_eq!(
        (loaded, unloaded),
        (Installed::Unchanged, Installed::Unchanged)
    );
    assert_eq!(launchd.calls, ["bootstrap", "bootstrap"]);
    assert_eq!(ok(std::fs::read(world.plist())), before);
}

#[test]
fn should_replace_its_own_service_only_when_asked() {
    // given: installed, then another configuration asked for
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let first = ok(std::fs::read(world.plist()));
    let other = world.dir.path().join("other.toml");
    ok(std::fs::copy(&world.request.config, &other));
    set_mode(&other, 0o644);
    world.request.config = other;

    // when
    let refused = world.install(&mut launchd);
    let kept = ok(std::fs::read(world.plist()));
    world.request.replace = true;
    let replaced = ok(world.install(&mut launchd));

    // then: the old job is unloaded before the new one is loaded
    assert!(
        matches!(refused, Err(ServiceError::Differs { .. })),
        "{refused:?}"
    );
    assert_eq!(kept, first);
    assert_eq!(replaced, Installed::Replaced);
    assert_eq!(launchd.calls, ["bootstrap", "bootout", "bootstrap"]);
    assert_eq!(world.files(), [RECORD, PLIST]);
    assert_eq!(
        ok(world.uninstall(&mut launchd)),
        Uninstalled::Removed { left: None }
    );
}

/// Writes the state directory's base registry with one base in `state`.
fn record_a_base(world: &World, state: &str) {
    let images = world.state().join("images");
    ok(std::fs::create_dir(&images));
    set_mode(&images, 0o700);
    let digest = format!("sha256:{}", "a".repeat(64));
    write(
        &images.join("bases.json"),
        &format!(
            r#"{{"v":1,"bases":{{"mfb-aaaaaaaaaaaa-r2.330.0":{{"base_id":"{id}","deployment_id":"d","source_ref":"r@{digest}","source_digest":"{digest}","tart_version":"2.28.0","runner_version":"2.330.0","runner_sha256":"{id}","build_recipe_version":1,"state":"{state}","vm_mac":null,"vm_file_identity":null,"final_fingerprint":null,"signature":{{"policy":"digest_only","result":"not_checked"}},"clones":{{}}}}}}}}"#,
            id = "0".repeat(32),
        ),
        0o600,
    );
}

/// Installed, then `[provider] tart_home` pointed at a new private folder, a replacement asked.
fn installed_then_moved(world: &mut World, launchd: &mut Fake) -> PathBuf {
    ok(world.install(launchd));
    let new = world.dir.path().join("moved");
    ok(std::fs::create_dir(&new));
    set_mode(&new, 0o700);
    let text = ok(std::fs::read_to_string(&world.request.config));
    write(
        &world.request.config,
        &format!("{text}\n[provider]\ntart_home = \"{}\"\n", new.display()),
        0o644,
    );
    world.request.replace = true;
    new
}

#[test]
fn should_leave_the_daemon_running_when_the_floor_does_not_read() {
    // given: the new folder holds a floor cut short
    let mut world = World::new();
    let mut launchd = Fake::default();
    let new = installed_then_moved(&mut world, &mut launchd);
    write(&new.join("mayfly-epoch-floor.json"), "{\"v\":1,", 0o600);

    // when
    let refused = world.install(&mut launchd);

    // then
    assert!(
        matches!(refused, Err(ServiceError::FloorUnreadable(_))),
        "{refused:?}"
    );
    assert_eq!(launchd.calls, ["bootstrap"]);
}

#[test]
fn should_install_for_a_renamed_tart_home_when_the_service_was_uninstalled_first() {
    // given: installed, one base and its floor, then uninstalled while the daemon could say it
    // has no VM, and the folder renamed
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let old = world.state().join("tart");
    ok(std::fs::create_dir(&old));
    set_mode(&old, 0o700);
    write(
        &old.join("mayfly-epoch-floor.json"),
        r#"{"v":1,"epoch":1}"#,
        0o600,
    );
    record_a_base(&world, "ready");
    ok(world.uninstall(&mut launchd));
    let new = world.state().join("renamed");
    ok(std::fs::rename(&old, &new));
    let text = ok(std::fs::read_to_string(&world.request.config));
    write(
        &world.request.config,
        &format!("{text}\n[provider]\ntart_home = \"{}\"\n", new.display()),
        0o644,
    );
    world.vms = Err("no daemon answers".to_owned());

    // when
    let installed = world.install(&mut launchd);

    // then: nothing asked of the stopped daemon, and the floor went with the folder
    assert!(matches!(installed, Ok(Installed::New)), "{installed:?}");
}

#[test]
fn should_leave_the_daemon_running_when_the_new_tart_home_has_no_floor() {
    // given: installed, one base recorded, then `tart_home` edited to a folder with no floor
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let first = ok(std::fs::read(world.plist()));
    record_a_base(&world, "ready");
    let new = world.dir.path().join("moved");
    ok(std::fs::create_dir(&new));
    set_mode(&new, 0o700);
    let text = ok(std::fs::read_to_string(&world.request.config));
    write(
        &world.request.config,
        &format!("{text}\n[provider]\ntart_home = \"{}\"\n", new.display()),
        0o644,
    );
    world.request.replace = true;

    // when: replaced without the floor, then with it copied over
    let refused = world.install(&mut launchd);
    let kept = ok(std::fs::read(world.plist()));
    let calls = launchd.calls.clone();
    write(
        &new.join("mayfly-epoch-floor.json"),
        r#"{"v":1,"epoch":1}"#,
        0o600,
    );
    let replaced = ok(world.install(&mut launchd));

    // then: nothing was unloaded or rewritten by the refusal, which names both folders
    let message = refused.map(|_| ()).map_err(|e| e.to_string());
    let old = world.state().join("tart");
    assert!(
        message
            .as_ref()
            .is_err_and(|m| m.contains("1 recorded base(s)")
                && m.contains(&format!("from {}", old.display()))
                && m.contains(&new.join("mayfly-epoch-floor.json").display().to_string())),
        "{message:?}"
    );
    assert_eq!(kept, first);
    assert_eq!(calls, ["bootstrap"]);
    assert_eq!(replaced, Installed::Replaced);
}

/// Installed, with `TART_HOME` at `state/tart` holding one base, and the service's daemon
/// recorded to have used it; then stopped, so that nothing answers for it.
fn installed_and_used(world: &mut World, launchd: &mut Fake) -> PathBuf {
    ok(world.install(launchd));
    let old = world.state().join("tart");
    private_tart_folder(&old, &["mfb-1"]);
    write(
        &old.join("mayfly-epoch-floor.json"),
        r#"{"v":1,"epoch":1}"#,
        0o600,
    );
    used(world, &old);
    world.vms = Err("no daemon answers".to_owned());
    world.request.replace = true;
    old
}

/// What a start of the service's daemon records for `tart_home`.
fn used(world: &World, tart_home: &Path) {
    let at = Whereabouts {
        state_dir: world.state(),
        tart_home: tart_home.to_path_buf(),
        socket: world.state().join("mayfly.sock"),
    };
    let runtime = ok(tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build());
    let writing = ok(runtime.block_on(places::lock(&world.request.home)));
    ok(places::record(
        &writing,
        &world.request.home,
        world.request.uid,
        &at,
        &at,
        &ok(HOST.parse()),
    ));
}

/// Points `[provider] tart_home` at `home`.
fn configure_tart_home(world: &World, home: &Path) {
    let text = ok(std::fs::read_to_string(&world.request.config));
    let text = text
        .split("\n[provider]")
        .next()
        .unwrap_or_default()
        .to_owned();
    write(
        &world.request.config,
        &format!("{text}\n[provider]\ntart_home = \"{}\"\n", home.display()),
        0o644,
    );
}

#[test]
fn should_replace_without_asking_when_the_tart_home_was_renamed() {
    // given: installed and used, the daemon stopped, the folder renamed and the config edited
    let mut world = World::new();
    let mut launchd = Fake::default();
    let old = installed_and_used(&mut world, &mut launchd);
    let new = world.state().join("renamed");
    ok(std::fs::rename(&old, &new));
    configure_tart_home(&world, &new);

    // when: installed again, and the new daemon records where it is
    let replaced = ok(world.install(&mut launchd));
    used(&world, &new);

    // then: accepted, the VMs still in the folder, and the history follows it
    assert_eq!(replaced, Installed::Replaced);
    assert!(new.join("vms").join("mfb-1").is_dir());
    let history = ok(places::read(&world.request.home, world.request.uid)).map(|h| h.places);
    let homes: Vec<_> = history
        .into_iter()
        .flatten()
        .map(|used| (used.tart_home, used.floor.map(|floor| floor.get())))
        .collect();
    assert_eq!(homes, [(new, Some(1))]);
}

#[test]
fn should_refuse_and_name_no_way_around_when_the_folder_is_not_the_same_one() {
    // given: a copy of the home's id in another folder, the config pointing at it
    let mut world = World::new();
    let mut launchd = Fake::default();
    let old = installed_and_used(&mut world, &mut launchd);
    let copy = world.state().join("copy");
    ok(std::fs::create_dir(&copy));
    set_mode(&copy, 0o700);
    for file in ["mayfly-home-id", "mayfly-epoch-floor.json"] {
        ok(std::fs::copy(old.join(file), copy.join(file)));
    }
    configure_tart_home(&world, &copy);
    let why = |world: &World, launchd: &mut Fake| match world.install(launchd) {
        Err(error @ ServiceError::NotRenamed { .. }) => error.to_string(),
        other => format!("not refused as renamed: {other:?}"),
    };

    // when: with the original there, without it, as a renamed folder on another device, and
    // with another folder in the original's place then
    let beside = why(&world, &mut launchd);
    let aside = world.state().join("aside");
    ok(std::fs::rename(&old, &aside));
    let copied = why(&world, &mut launchd);
    configure_tart_home(&world, &aside);
    let path = places::history_path(&world.request.home);
    let mut history: serde_json::Value = ok(serde_json::from_slice(&ok(std::fs::read(&path))));
    history["places"][0]["home"]["dev"] = 0.into();
    write(&path, &history.to_string(), 0o600);
    let device = why(&world, &mut launchd);
    ok(std::fs::create_dir(&old));
    let unknown = why(&world, &mut launchd);

    // then
    assert!(
        beside.contains("is a copy; the folder mayflyd used is still at")
            && beside.contains(&old.display().to_string())
            && beside.contains(&copy.display().to_string()),
        "{beside}"
    );
    assert!(copied.contains("is a copy of the folder"), "{copied}");
    assert!(
        device.contains("another device number") && device.contains("Moving the Tart folder"),
        "{device}"
    );
    assert!(
        unknown.contains("cannot be told") && !unknown.contains(&old.display().to_string()),
        "{unknown}"
    );
    assert!(
        ![beside, copied, device, unknown]
            .iter()
            .any(|m| m.contains("leave-vms"))
    );
    assert_eq!(launchd.calls, ["bootstrap"]);
}

#[test]
fn should_say_which_folder_to_move_away_when_an_empty_one_took_the_old_name() {
    // given: renamed under the service, which started again before the config was edited
    let mut world = World::new();
    let mut launchd = Fake::default();
    let old = installed_and_used(&mut world, &mut launchd);
    let new = world.state().join("renamed");
    ok(std::fs::rename(&old, &new));
    ok(std::fs::create_dir(&old));
    set_mode(&old, 0o700);
    used(&world, &old);
    configure_tart_home(&world, &new);

    // when
    let refused = world.install(&mut launchd);
    let why = match &refused {
        Err(error) => error.to_string(),
        Ok(installed) => format!("{installed:?}"),
    };
    ok(std::fs::remove_dir(&old));
    let after = world.install(&mut launchd);

    // then
    let used_one = format!("{} is the folder mayflyd used", new.display());
    assert!(
        why.contains(&used_one) && why.contains("move that one away"),
        "{why}"
    );
    assert!(matches!(after, Ok(Installed::Replaced)), "{after:?}");
}

#[test]
fn should_leave_a_plist_when_install_did_not_write_it() {
    // given: a file of somebody's at the plist's path, then a link there
    let mut world = World::new();
    world.request.replace = true;
    let agents = world.plist();
    let agents = agents.parent().expect("LaunchAgents");
    ok(std::fs::create_dir_all(agents));
    let mut launchd = Fake {
        loaded: true,
        ..Fake::default()
    };

    for make in [
        |path: &Path| write(path, "theirs", 0o644),
        |path: &Path| ok(std::os::unix::fs::symlink("/nowhere", path)),
    ] {
        make(&world.plist());

        // when
        let installed = world.install(&mut launchd);
        let uninstalled = world.uninstall(&mut launchd);

        // then
        assert!(
            matches!(installed, Err(ServiceError::Foreign(_))),
            "{installed:?}"
        );
        assert!(
            matches!(uninstalled, Err(ServiceError::Foreign(_))),
            "{uninstalled:?}"
        );
        assert!(ok(std::fs::symlink_metadata(world.plist())).len() > 0);
        assert!(launchd.calls.is_empty(), "{:?}", launchd.calls);
        assert!(!record_path(&world.request.home).exists());
        assert!(matches!(world.inspect(&mut launchd), State::NotOurs(_)));
        ok(std::fs::remove_file(world.plist()));
    }
}

#[test]
fn should_leave_a_plist_when_it_was_changed_after_the_install() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let mut changed = ok(std::fs::read_to_string(world.plist()));
    changed.push_str("<!-- mine -->\n");
    ok(std::fs::write(world.plist(), &changed));
    world.request.replace = true;

    // when
    let installed = world.install(&mut launchd);
    let uninstalled = world.uninstall(&mut launchd);

    // then
    assert!(
        matches!(installed, Err(ServiceError::Modified(_))),
        "{installed:?}"
    );
    assert!(
        matches!(uninstalled, Err(ServiceError::Modified(_))),
        "{uninstalled:?}"
    );
    assert_eq!(ok(std::fs::read_to_string(world.plist())), changed);
    assert_eq!(launchd.calls, ["bootstrap"]);
    assert!(record_path(&world.request.home).exists());
}

#[test]
fn should_refuse_to_install_when_a_job_of_the_name_is_loaded_without_its_plist() {
    // given
    let world = World::new();
    let mut launchd = Fake {
        loaded: true,
        ..Fake::default()
    };

    // when
    let installed = world.install(&mut launchd);

    // then
    assert!(
        matches!(installed, Err(ServiceError::LoadedElsewhere(_))),
        "{installed:?}"
    );
    assert!(world.files().is_empty());
    assert!(launchd.calls.is_empty());
}

#[test]
fn should_write_nothing_when_the_daemon_would_refuse_what_is_asked() {
    // given: each thing in turn that would leave a service that cannot run
    type Spoil = fn(&mut World);
    let spoils: [(Spoil, &str, u8); 6] = [
        (
            |w| set_mode(&w.request.config, 0o664),
            "writable by group or others",
            78,
        ),
        (
            |w| set_mode(&w.dir.path().join("lin.toml"), 0o664),
            "writable by group or others",
            78,
        ),
        (
            |w| {
                let file = format!("file:{}/app.pem", w.dir.path().join("state").display());
                w.edit_config(&file, "env:APP_KEY");
            },
            "`env:` reference cannot be used",
            78,
        ),
        (
            |w| set_mode(&w.dir.path().join("state"), 0o750),
            "mayflyd could not use this directory",
            1,
        ),
        (
            |w| {
                let home = w.dir.path().join("state").join("tart");
                ok(std::fs::create_dir(&home));
                set_mode(&home, 0o777);
            },
            "mayflyd could not use this directory",
            1,
        ),
        (
            |w| set_mode(&w.request.tart, 0o644),
            "not an executable file",
            1,
        ),
    ];

    for (spoil, says, code) in spoils {
        let mut world = World::new();
        spoil(&mut world);
        let mut launchd = Fake::default();

        // when
        let refused = world.install(&mut launchd);

        // then
        let error = refused.expect_err(says);
        assert!(error.to_string().contains(says), "{error}");
        assert_eq!(error.exit_code(), code, "{error}");
        assert!(world.files().is_empty(), "{says}");
        assert!(launchd.calls.is_empty(), "{says}");
    }
}

/// Someone copies only `bin/` of a new archive over the old one: the running host must not be
/// stopped for a `mayflyd` that would not start.
#[test]
fn should_keep_the_old_service_when_the_new_files_lack_a_launcher() {
    // given: a service that runs
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let (before, calls) = (ok(std::fs::read(world.plist())), launchd.calls.len());
    // named by its real path (`guest_launchers::beside`)
    let prefix = ok(world.dir.path().canonicalize());
    let launchers = prefix.join(mayfly_composition::guest_launchers::FOLDER);
    ok(std::fs::remove_dir_all(&launchers));
    world.ask_for_another_config();

    // when
    let refused = world.install(&mut launchd);

    // then
    let error = refused.expect_err("no launcher");
    let text = error.to_string();
    let list = launchers.join("launchers.toml");
    assert!(
        text.contains(&format!("cannot read {}", list.display()))
            && text.contains("Nothing was started. Install mayfly again"),
        "{text}"
    );
    assert_eq!(error.exit_code(), 1);
    assert_eq!(launchd.calls.len(), calls, "nothing unloaded");
    assert!(launchd.loaded);
    assert_eq!(ok(std::fs::read(world.plist())), before);
}

#[test]
fn should_install_nothing_when_a_manifest_pins_another_launcher() {
    // given
    let world = World::new();
    let path = world.dir.path().join("lin.toml");
    let text = ok(std::fs::read_to_string(&path));
    let pin = format!("{text}\n[launcher]\nsha256 = \"{}\"\n", "d".repeat(64));
    ok(std::fs::write(&path, pin));
    let mut launchd = Fake::default();

    // when
    let refused = world.install(&mut launchd);

    // then
    let text = refused.expect_err("another launcher").to_string();
    assert!(text.contains("pins `[launcher] sha256`"), "{text}");
    assert_eq!(launchd.calls, Vec::<String>::new());
    assert!(!world.plist().exists());
}

#[test]
fn should_refuse_root_when_asked_to_install_or_uninstall() {
    // given
    let mut world = World::new();
    world.request.uid = 0;
    let mut launchd = Fake::default();

    // when
    let (installed, uninstalled) = (world.install(&mut launchd), world.uninstall(&mut launchd));

    // then
    assert!(
        matches!(installed, Err(ServiceError::Root)),
        "{installed:?}"
    );
    assert!(
        matches!(uninstalled, Err(ServiceError::Root)),
        "{uninstalled:?}"
    );
    assert!(world.files().is_empty());
}

#[test]
fn should_remove_only_what_install_made_when_uninstalled() {
    // given: another agent beside ours, a log, and state
    let world = World::new();
    let mut launchd = Fake::default();
    let agents = world.request.home.join("Library/LaunchAgents");
    ok(std::fs::create_dir_all(&agents));
    write(&agents.join("other.plist"), "theirs", 0o644);
    ok(world.install(&mut launchd));
    write(&log_path(&world.request.home), "a line", 0o600);
    let state = world.dir.path().join("state");
    write(&state.join("journal.db"), "journal", 0o600);

    // when
    let removed = ok(world.uninstall(&mut launchd));
    let again = ok(world.uninstall(&mut launchd));

    // then: the record's directory, made empty, goes; the log's, with a log, stays
    assert_eq!(
        (removed, again),
        (Uninstalled::Removed { left: None }, Uninstalled::Nothing)
    );
    assert!(!launchd.loaded);
    assert_eq!(
        world.files(),
        [
            "Library/LaunchAgents/other.plist",
            "Library/Logs/mayfly/mayflyd.log"
        ]
    );
    assert!(
        !world
            .request
            .home
            .join("Library/Application Support/mayfly")
            .exists()
    );
    assert!(state.join("journal.db").exists());
    assert!(world.request.config.exists());
}

#[test]
fn should_keep_the_directories_when_they_were_there_before_the_install() {
    // given
    let world = World::new();
    let mut launchd = Fake::default();
    let record = record_path(&world.request.home);
    let log = log_path(&world.request.home);
    let dirs = [record.parent(), log.parent()].map(|d| d.expect("a directory"));
    for dir in dirs {
        ok(std::fs::create_dir_all(dir));
    }
    ok(world.install(&mut launchd));

    // when
    ok(world.uninstall(&mut launchd));

    // then
    assert!(dirs.iter().all(|d| d.is_dir()));
}

#[test]
fn should_remove_nothing_when_the_job_does_not_unload() {
    // given: installed, then a launchd that keeps the job
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    launchd.stuck = true;
    world.edit_config("cpu = 2", "cpu = 1");
    let other = world.dir.path().join("other.toml");
    ok(std::fs::copy(&world.request.config, &other));
    set_mode(&other, 0o644);
    let first = world.request.config.clone();
    world.request.config = other;
    world.request.replace = true;

    // when: a replacement and then an uninstall meet it
    let replaced = world.install(&mut launchd);
    let removed = world.uninstall(&mut launchd);

    // then
    assert!(
        matches!(replaced, Err(ServiceError::StillLoaded { .. })),
        "{replaced:?}"
    );
    assert!(
        matches!(removed, Err(ServiceError::StillLoaded { .. })),
        "{removed:?}"
    );
    assert_eq!(world.files(), [RECORD, PLIST]);
    let plist = ok(std::fs::read_to_string(world.plist()));
    assert!(plist.contains(&first.display().to_string()), "{plist}");

    // then: the cut-short replacement left the old plist provably ours
    launchd.stuck = false;
    assert_eq!(
        ok(world.uninstall(&mut launchd)),
        Uninstalled::Removed { left: None }
    );
}

#[test]
fn should_keep_the_proof_when_launchd_does_not_load_the_service() {
    // given
    let world = World::new();
    let mut launchd = Fake {
        bootstrap_fails: true,
        ..Fake::default()
    };

    // when
    let installed = world.install(&mut launchd);

    // then
    assert!(
        matches!(installed, Err(ServiceError::NotStarted(_))),
        "{installed:?}"
    );
    assert_eq!(
        world.inspect(&mut launchd),
        State::Installed {
            loaded: false,
            next: NextStart::AsInstalled,
        }
    );
    assert_eq!(
        ok(world.uninstall(&mut launchd)),
        Uninstalled::Removed { left: None }
    );
    assert!(world.files().is_empty());
}

#[test]
fn should_leave_a_loaded_job_when_its_plist_is_already_gone() {
    // given
    let world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    ok(std::fs::remove_file(world.plist()));
    let seen = world.inspect(&mut launchd);

    // when
    let removed = ok(world.uninstall(&mut launchd));

    // then
    assert!(matches!(seen, State::PlistGone { .. }), "{seen:?}");
    assert_eq!(
        removed,
        Uninstalled::RecordOnly {
            loaded: true,
            label: "io.github.pzmi.mayfly".to_owned(),
            left: None
        }
    );
    assert_eq!(launchd.calls, ["bootstrap"]);
    assert!(world.files().is_empty());
}

#[test]
fn should_change_nothing_when_the_record_cannot_be_trusted() {
    // given: a record others may write, then one of a newer mayfly
    let world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let record = record_path(&world.request.home);
    let text = ok(std::fs::read_to_string(&record));
    for (content, bits) in [
        (text.clone(), 0o620),
        (text.replace("\"v\": 1", "\"v\": 2"), 0o600),
    ] {
        write(&record, &content, bits);

        // when
        let removed = world.uninstall(&mut launchd);

        // then
        assert!(
            matches!(removed, Err(ServiceError::BadRecord(_))),
            "{removed:?}"
        );
        assert_eq!(world.files(), [RECORD, PLIST]);
    }
    assert_eq!(launchd.calls, ["bootstrap"]);
}

#[test]
fn should_say_the_program_is_gone_when_the_plist_names_a_missing_one() {
    // given
    let world = World::new();
    let mut launchd = Fake::default();
    let nothing = world.inspect(&mut launchd);
    ok(world.install(&mut launchd));

    // when
    ok(std::fs::remove_file(&world.request.mayflyd));
    let gone = world.inspect(&mut launchd);

    // then
    assert_eq!(nothing, State::NotInstalled);
    assert_eq!(
        gone,
        State::ProgramGone {
            program: world.request.mayflyd.clone(),
            config: world.request.config.clone()
        }
    );
}

#[test]
fn should_call_launchctl_by_argv_with_no_environment_when_asked() {
    // given: a script in launchctl's place, which fails `print`
    let dir = ok(tempfile::tempdir());
    let script = dir.path().join("launchctl");
    let log = dir.path().join("calls");
    write(
        &script,
        &format!(
            "#!/bin/sh\nprintf '%s|' \"$@\" >> '{log}'\nprintf '[%s]\\n' \"${{HOME:-}}\" >> '{log}'\n[ \"$1\" != print ] || exit 113\n[ \"$1\" != bootout ] || {{ echo nope >&2; exit 5; }}\n",
            log = log.display()
        ),
        0o755,
    );
    let mut launchctl = Launchctl::new(script, 501);
    let plist = Path::new("/h/a b.plist");

    // when
    let loaded = ok(launchctl.loaded(LABEL));
    ok(launchctl.bootstrap(plist));
    let refused = launchctl.bootout(plist);

    // then
    assert!(!loaded);
    assert_eq!(
        refused.expect_err("bootout fails").to_string(),
        "`launchctl bootout` exited 5: nope"
    );
    assert_eq!(
        ok(std::fs::read_to_string(&log)),
        "print|gui/501/io.github.pzmi.mayfly|[]\n\
         bootstrap|gui/501|/h/a b.plist|[]\n\
         bootout|gui/501|/h/a b.plist|[]\n"
    );
}

#[test]
fn should_hold_the_proof_before_the_plist_when_writing_the_plist_fails() {
    // given: installed, then a replacement that dies before the new plist takes its place
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    world.ask_for_another_config();
    launchd.on_bootout = Some(Box::new(|| panic!("the process dies here")));

    // when
    let died =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| world.install(&mut launchd)));

    // then: the record already vouches for both contents, so uninstall clears what is left
    assert!(died.is_err());
    let record = ok(std::fs::read_to_string(record_path(&world.request.home)));
    let record: serde_json::Value = ok(serde_json::from_str(&record));
    assert_eq!(record["plist_sha256"].as_array().map(Vec::len), Some(2));
    launchd.on_bootout = None;
    assert_eq!(
        ok(world.uninstall(&mut launchd)),
        Uninstalled::Removed { left: None }
    );
}

#[test]
fn should_name_the_way_out_when_each_refusal_is_printed() {
    // given
    let path = || PathBuf::from("/p");
    let failed = || Fake::failed("bootstrap");
    let at = || {
        Box::new(paths::Whereabouts {
            state_dir: "/s x".into(),
            tart_home: "/s x/tart".into(),
            socket: "/s x/mayfly.sock".into(),
        })
    };
    let cases = [
        (ServiceError::Root, "not as root"),
        (ServiceError::Foreign(path()), "did not write"),
        (
            ServiceError::Modified(path()),
            "not as `mayfly service install` wrote it",
        ),
        (
            ServiceError::Differs {
                plist: path(),
                config: "/a b/c.toml".into(),
            },
            "mayfly --config '/a b/c.toml' service install --replace",
        ),
        (ServiceError::AlreadyRuns(path()), "stop it"),
        (
            ServiceError::VmsRunning { count: 3, at: at() },
            "`mayfly --socket '/s x/mayfly.sock' host drain`",
        ),
        (
            ServiceError::VmsRunning { count: 1, at: at() },
            "`mayfly --socket '/s x/mayfly.sock' quarantine resolve <attempt> --delete|--release`; one resolved with --keep stays listed",
        ),
        (ServiceError::OtherRecord(path()), "another label or plist"),
        (
            ServiceError::RecordNotSettled {
                error: Box::new(ServiceError::Root),
                loaded: true,
            },
            "in place and loaded",
        ),
        (
            ServiceError::RecordNotSettled {
                error: Box::new(ServiceError::Root),
                loaded: false,
            },
            "NOT loaded",
        ),
        (
            ServiceError::VmsUnknown {
                why: "no answer".to_owned(),
                at: at(),
                config: path(),
            },
            "put state_dir /s x and tart_home /s x/tart back in /p, run `mayfly --config '/p' service install --replace`",
        ),
        (
            ServiceError::RecordOwner {
                path: path(),
                owner: 7,
            },
            "belongs to uid 7",
        ),
        (
            ServiceError::Unloaded {
                error: Box::new(ServiceError::Root),
                restored: true,
            },
            "loaded it again",
        ),
        (
            ServiceError::Unloaded {
                error: Box::new(ServiceError::Root),
                restored: false,
            },
            "NOT loaded now",
        ),
        (ServiceError::LoadedElsewhere(501), "bootout gui/501/"),
        (ServiceError::BadRecord(path()), "nothing was changed"),
        (
            ServiceError::StillLoaded {
                why: "why".to_owned(),
                plist: path(),
            },
            "may be stopped, or still stopping: why. Nothing was removed",
        ),
        (ServiceError::NotStarted(failed()), "launchctl enable"),
        (
            ServiceError::Launchctl(failed()),
            "`launchctl bootstrap` exited 5",
        ),
        (
            ServiceError::Unwritable(mayfly_composition::service::plist::Unwritable(path())),
            "cannot carry",
        ),
        (
            ServiceError::Io {
                path: path(),
                error: std::io::Error::other("broken"),
            },
            "/p: broken",
        ),
    ];

    for (error, says) in cases {
        // when
        let line = error.to_string();

        // then
        assert!(line.contains(says), "{line}");
        assert_eq!(error.exit_code(), 1, "{line}");
    }
}

#[test]
fn should_install_when_the_state_directory_is_missing_but_can_be_made() {
    // given
    let world = World::new();
    ok(std::fs::remove_dir_all(world.dir.path().join("state")));

    // when
    let installed = ok(world.install(&mut Fake::default()));

    // then: and nothing made it
    assert_eq!(installed, Installed::New);
    assert!(!world.dir.path().join("state").exists());
}

#[test]
fn should_say_how_launchctl_failed_when_it_cannot_run_or_is_killed() {
    // given: no program there, then a script that kills itself
    let dir = ok(tempfile::tempdir());
    let script = dir.path().join("launchctl");
    let absent = Launchctl::new(dir.path().join("none"), 501).loaded(LABEL);
    write(&script, "#!/bin/sh\nkill -9 $$\n", 0o755);

    // when
    let killed = Launchctl::new(script, 501).loaded(LABEL);

    // then
    assert_eq!(
        absent.expect_err("no program").to_string(),
        "`launchctl print` could not be started"
    );
    assert_eq!(
        killed.expect_err("killed").to_string(),
        "`launchctl print` was killed by a signal"
    );
}

#[test]
fn should_load_the_old_service_again_when_the_replacement_fails_after_the_unload() {
    // given: installed, then the staged plist lost while the old job is unloaded
    for restores in [true, false] {
        let mut world = World::new();
        let mut launchd = Fake::default();
        ok(world.install(&mut launchd));
        let old = ok(std::fs::read(world.plist()));
        world.ask_for_another_config();
        let staged = world.plist().with_extension("mayfly-new");
        launchd.on_bootout = Some(Box::new(move || ok(std::fs::remove_file(&staged))));
        launchd.bootstrap_fails = !restores;

        // when
        let replaced = world.install(&mut launchd);

        // then
        let Err(ServiceError::Unloaded { restored, .. }) = replaced else {
            panic!("{replaced:?}");
        };
        assert_eq!(restored, restores);
        assert_eq!(launchd.loaded, restores);
        assert_eq!(ok(std::fs::read(world.plist())), old);
    }
}

#[test]
fn should_wait_out_the_bound_when_bootout_fails_while_the_job_is_going() {
    // given: launchd answers "in progress" and lets the job go later
    let world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    launchd.leaving = Some(50);

    // when
    let removed = world.uninstall(&mut launchd);

    // then
    assert_eq!(ok(removed), Uninstalled::Removed { left: None });
    assert!(!launchd.loaded);
}

#[test]
fn should_keep_the_other_file_when_one_appears_at_the_plists_path() {
    // given: somebody's file appears after install has looked
    let world = World::new();
    let plist = world.plist();
    let appears = plist.clone();
    let mut launchd = Fake {
        on_loaded: Some(Box::new(move || write(&appears, "theirs", 0o644))),
        ..Fake::default()
    };
    ok(std::fs::create_dir_all(
        plist.parent().expect("LaunchAgents"),
    ));

    // when
    let installed = world.install(&mut launchd);

    // then: placed by a link, which writes over nothing
    assert!(
        matches!(installed, Err(ServiceError::Io { .. })),
        "{installed:?}"
    );
    assert_eq!(ok(std::fs::read_to_string(&plist)), "theirs");
}

#[test]
fn should_refuse_to_install_when_a_mayflyd_holds_the_state_directory() {
    // given: a mayflyd running by hand
    let world = World::new();
    let _running = ok(StateDirLock::acquire(&world.state()));
    let mut launchd = Fake::default();

    // when
    let installed = world.install(&mut launchd);

    // then
    assert!(
        matches!(installed, Err(ServiceError::AlreadyRuns(_))),
        "{installed:?}"
    );
    assert!(world.files().is_empty());
}

#[test]
fn should_refuse_to_install_when_the_socket_path_is_too_long() {
    // given
    let world = World::new();
    let long = world.dir.path().join("s".repeat(100));
    world.edit_config(
        &format!("state_dir = \"{}\"", world.state().display()),
        &format!("state_dir = \"{}\"", long.display()),
    );

    // when
    let installed = world.install(&mut Fake::default());

    // then
    let error = installed.expect_err("too long");
    assert!(matches!(error, ServiceError::SocketTooLong(_)), "{error:?}");
    assert_eq!(error.exit_code(), 78);
    assert!(world.files().is_empty());
}

#[test]
fn should_say_whether_the_daemon_answered_when_the_job_is_loaded() {
    // given
    let silent = World::new();
    let answering = World::new();
    let socket = answering.state().join("mayfly.sock");
    let mut launchd = Fake {
        daemon: Some(socket.clone()),
        ..Fake::default()
    };

    // when
    let quiet = ok(silent.done(&mut Fake::default()));
    let heard = ok(answering.done(&mut launchd));

    // then
    assert!(!quiet.answered);
    assert!(heard.answered);
    assert_eq!(heard.socket, socket);
}

#[test]
fn should_remove_a_staged_plist_only_when_the_record_proves_it() {
    // given: after an install, a staged file that is the plist, then one that is not
    let world = World::new();
    let mut launchd = Fake::default();
    let staged = world.plist().with_extension("mayfly-new");
    for (content, left) in [(None, false), (Some("half"), true)] {
        ok(world.install(&mut launchd));
        match content {
            None => {
                ok(std::fs::copy(world.plist(), &staged));
            }
            Some(text) => write(&staged, text, 0o644),
        }

        // when
        let removed = ok(world.uninstall(&mut launchd));

        // then
        let expected = left.then(|| staged.clone());
        assert_eq!(removed, Uninstalled::Removed { left: expected });
        assert_eq!(staged.exists(), left);
    }

    // then: and install writes over neither
    let installed = world.install(&mut launchd);
    assert!(
        matches!(installed, Err(ServiceError::Foreign(_))),
        "{installed:?}"
    );
}

#[test]
fn should_remove_the_agents_directory_when_install_made_it() {
    // given
    let made = World::new();
    let found = World::new();
    let agents = found.request.home.join("Library/LaunchAgents");
    ok(std::fs::create_dir_all(&agents));
    let mut launchd = Fake::default();
    ok(made.install(&mut launchd));
    let mut other = Fake::default();
    ok(found.install(&mut other));

    // when
    ok(made.uninstall(&mut launchd));
    ok(found.uninstall(&mut other));

    // then
    assert!(!made.request.home.join("Library/LaunchAgents").exists());
    assert!(agents.is_dir());
}

#[test]
fn should_change_nothing_when_the_record_names_another_label_or_plist() {
    // given: a record pointing at another agent, whose plist and hash it vouches for
    for (from, to) in [
        ("\"io.github.pzmi.mayfly\"", "\"example.other\""),
        (
            "LaunchAgents/io.github.pzmi.mayfly.plist",
            "LaunchAgents/example.other.plist",
        ),
    ] {
        let world = World::new();
        let mut launchd = Fake::default();
        ok(world.install(&mut launchd));
        let other = world.plist().with_file_name("example.other.plist");
        ok(std::fs::copy(world.plist(), &other));
        let record = record_path(&world.request.home);
        let text = ok(std::fs::read_to_string(&record)).replace(from, to);
        write(&record, &text, 0o600);

        // when
        let removed = world.uninstall(&mut launchd);
        let installed = world.install(&mut launchd);
        let seen = service::inspect(
            &world.request.home,
            world.request.uid,
            &world.env(),
            &mut launchd,
        );

        // then
        assert!(
            matches!(removed, Err(ServiceError::OtherRecord(_))),
            "{removed:?}"
        );
        assert!(
            matches!(installed, Err(ServiceError::OtherRecord(_))),
            "{installed:?}"
        );
        assert!(
            matches!(seen, Err(ServiceError::OtherRecord(_))),
            "{seen:?}"
        );
        assert_eq!(launchd.calls, ["bootstrap"]);
        assert!(other.exists() && world.plist().exists());
    }
}

#[test]
fn should_name_the_owner_when_another_user_owns_the_record() {
    // given: a record that is not the asking user's, nor root's
    let world = World::new();
    ok(world.install(&mut Fake::default()));
    let record = record_path(&world.request.home);
    let mut owner = mayfly_composition::trusted_file::effective_uid();
    if owner == 0 {
        owner = 501;
        ok(std::os::unix::fs::chown(&record, Some(owner), None));
    }

    // when
    let asked = service::inspect(
        &world.request.home,
        owner + 1,
        &world.env(),
        &mut Fake::default(),
    );

    // then
    assert!(
        matches!(asked, Err(ServiceError::RecordOwner { owner: found, .. }) if found == owner),
        "{asked:?}"
    );
}

#[test]
fn should_fail_rather_than_say_not_loaded_when_print_fails_another_way() {
    // given: `print` that exits as for no domain, then one that does not end
    let dir = ok(tempfile::tempdir());
    let script = dir.path().join("launchctl");
    write(&script, "#!/bin/sh\nexit 125\n", 0o755);
    let other = Launchctl::new(script.clone(), 501).loaded(LABEL);
    write(&script, "#!/bin/sh\nsleep 30\n", 0o755);

    // when
    let hung = Launchctl::new(script, 501)
        .within(std::time::Duration::from_millis(200))
        .loaded(LABEL);

    // then
    assert!(other.is_err_and(|e| e.why.contains("exited 125")));
    assert!(hung.is_err_and(|e| e.why.contains("did not end in time")));
}

#[test]
fn should_use_the_per_user_state_directory_when_the_configuration_names_none() {
    // given: the place a run from a terminal would use
    let world = World::new();
    world.edit_config("state_dir =", "# state_dir =");
    let key = format!("file:{}/app.pem", world.state().display());
    world.edit_config(&key, "file:/keys/app.pem");
    let env = PlatformEnv {
        home: Some(world.request.home.clone()),
        ..PlatformEnv::default()
    };
    let expected = paths::defaults(&env).map(|places| places.state_dir);

    // when
    let done = ok(world.done(&mut Fake::default()));

    // then
    assert_eq!(Some(done.state_dir), expected);
}

#[test]
fn should_refuse_to_uninstall_when_vms_may_be_running_or_nothing_answers() {
    // given: installed
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));

    for (answer, loaded) in [
        (Ok(2), true),
        (Err("no answer".to_owned()), true),
        (Err("no answer".to_owned()), false),
    ] {
        world.vms = answer.clone();
        launchd.loaded = loaded;

        // when
        let removed = world.uninstall(&mut launchd);

        // then: nothing is unloaded or removed
        assert!(
            matches!(
                (&answer, &removed),
                (Ok(2), Err(ServiceError::VmsRunning { count: 2, .. }))
                    | (Err(_), Err(ServiceError::VmsUnknown { .. }))
            ),
            "{removed:?}"
        );
        assert_eq!(launchd.loaded, loaded);
        assert!(world.plist().exists());
        assert_eq!(launchd.calls, ["bootstrap"]);
    }
}

#[test]
fn should_uninstall_when_told_to_leave_the_vms() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    world.vms = Ok(2);

    // when
    let removed = service::uninstall(
        &world.request.home,
        world.request.uid,
        &world.env(),
        true,
        &mut launchd,
        &|_| panic!("asked although told to leave them"),
    );

    // then
    assert_eq!(ok(removed), Uninstalled::Removed { left: None });
}

#[test]
fn should_replace_while_vms_run_only_when_the_new_daemon_would_take_them_over() {
    // given: installed, with a VM running
    let mut same = World::new();
    let mut moved = World::new();
    let mut launchd = [Fake::default(), Fake::default()];
    ok(same.install(&mut launchd[0]));
    ok(moved.install(&mut launchd[1]));
    same.ask_for_another_config();
    moved.ask_for_another_config();
    let other = moved.dir.path().join("state2");
    moved.edit_config(
        &format!("state_dir = \"{}\"", moved.state().display()),
        &format!("state_dir = \"{}\"", other.display()),
    );
    (same.vms, moved.vms) = (Ok(1), Ok(1));

    // when
    let adopted = same.install(&mut launchd[0]);
    let refused = moved.install(&mut launchd[1]);
    moved.request.leave_vms = true;
    let forced = moved.install(&mut launchd[1]);

    // then
    assert_eq!(ok(adopted), Installed::Replaced);
    assert!(
        matches!(refused, Err(ServiceError::VmsRunning { count: 1, .. })),
        "{refused:?}"
    );
    assert_eq!(ok(forced), Installed::Replaced);
}

#[test]
fn should_count_the_vms_that_may_exist_when_the_daemon_lists_them() {
    // given: a socket that answers `vm list` with one VM there and one vanished
    let dir = ok(tempfile::tempdir());
    let socket = dir.path().join("mayfly.sock");
    let listener = ok(std::os::unix::net::UnixListener::bind(&socket));
    let vm = |desync: &str| {
        format!(
            r#"{{"attempt":"a","pool":"p","host":"h","vm":"v","phase":"busy","pending":null,"pending_unknown":false,"job":null,"desync":{desync},"note":null}}"#
        )
    };
    let line = format!(
        "{{\"api\":1,\"ok\":true,\"result\":{{\"vms\":[{},{}]}}}}\n",
        vm("null"),
        vm("\"inventory\"")
    );
    let status = "{\"api\":1,\"ok\":true,\"result\":{\"host\":\"h1\"}}\n".to_owned();
    let server = std::thread::spawn(move || {
        use std::io::{BufRead as _, Write as _};
        let mut asked = String::new();
        for answer in [status, line] {
            let (stream, _) = ok(listener.accept());
            let mut reader = std::io::BufReader::new(stream);
            ok(reader.read_line(&mut asked));
            ok(reader.into_inner().write_all(answer.as_bytes()));
        }
        asked
    });

    // when
    let count = service::ask_vms(&socket);
    let asked = ok(server.join().map_err(|_| "panicked"));
    let nobody = service::ask_vms(&dir.path().join("none.sock"));

    // then
    assert_eq!(count, Ok(told(1)), "asked {asked}");
    assert!(nobody.is_err());
}

/// An installed service whose configuration then moved its state directory, and a replacement
/// asked for. The old daemon answers with no VM until `vms` says otherwise.
struct Move {
    world: World,
    launchd: Fake,
    old: String,
}

impl Move {
    fn new() -> Self {
        let mut world = World::new();
        let mut launchd = Fake::default();
        ok(world.install(&mut launchd));
        let old = ok(std::fs::read_to_string(record_path(&world.request.home)));
        let moved = world.dir.path().join("state2");
        world.edit_config(
            &format!("state_dir = \"{}\"", world.state().display()),
            &format!("state_dir = \"{}\"", moved.display()),
        );
        world.request.replace = true;
        Self {
            world,
            launchd,
            old,
        }
    }

    fn record(&self) -> String {
        ok(std::fs::read_to_string(record_path(
            &self.world.request.home,
        )))
    }

    /// The state directories the record still holds.
    fn places(&self) -> Vec<PathBuf> {
        let record: serde_json::Value = ok(serde_json::from_str(&self.record()));
        record["daemons"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["state_dir"].as_str().map(PathBuf::from))
            .collect()
    }

    fn staged_record(&self) -> PathBuf {
        record_path(&self.world.request.home).with_extension("mayfly-new")
    }

    fn staged_plist(&self) -> PathBuf {
        self.world.plist().with_extension("mayfly-new")
    }

    /// Five VMs turn up in the old places: every later command must notice.
    fn then_refuses_to_abandon_them(&mut self) {
        self.launchd.on_bootout = None;
        self.launchd.on_loaded = None;
        (self.launchd.stuck, self.launchd.bootstrap_fails) = (false, false);
        self.world.vms = Ok(5);
        let again = self.world.install(&mut self.launchd);
        let removed = self.world.uninstall(&mut self.launchd);
        assert!(
            matches!(again, Err(ServiceError::VmsRunning { count: 5, .. })),
            "{again:?}"
        );
        assert!(
            matches!(removed, Err(ServiceError::VmsRunning { count: 5, .. })),
            "{removed:?}"
        );
    }
}

#[test]
fn should_refuse_to_move_the_state_directory_when_a_base_is_being_built() {
    // given: the daemon there has no VM and a base in its first boot, in the record in use or
    // in one set aside for another folder
    for (record, state) in [
        ("bases.json", "customizing"),
        ("bases.0000000000000000000000000000000a.json", "customizing"),
        ("bases.json", "retiring"),
    ] {
        let mut case = Move::new();
        let tart = case.world.state().join("tart");
        ok(std::fs::create_dir(&tart));
        set_mode(&tart, 0o700);
        record_a_base(&case.world, state);
        let images = case.world.state().join("images");
        ok(std::fs::rename(
            images.join("bases.json"),
            images.join(record),
        ));

        // when
        let refused = case.world.install(&mut case.launchd);
        case.world.request.leave_vms = true;
        let forced = case.world.install(&mut case.launchd);

        // then
        assert!(
            matches!(refused, Err(ServiceError::BaseBeingBuilt { .. })),
            "{record} {state}: {refused:?}"
        );
        assert_eq!(ok(forced), Installed::Replaced);
    }
}

#[test]
fn should_refuse_to_move_the_state_directory_when_a_base_record_does_not_read() {
    // given: the record in use or one set aside does not parse, or its directory is a file
    for damaged in [
        Some("bases.json"),
        Some("bases.0000000000000000000000000000000a.json"),
        None,
    ] {
        let mut case = Move::new();
        let tart = case.world.state().join("tart");
        ok(std::fs::create_dir(&tart));
        set_mode(&tart, 0o700);
        let images = case.world.state().join("images");
        if let Some(name) = damaged {
            ok(std::fs::create_dir(&images));
            set_mode(&images, 0o700);
            write(&images.join(name), "not a record", 0o600);
        } else {
            write(&images, "", 0o600);
        }

        // when
        let refused = case.world.install(&mut case.launchd);
        case.world.request.leave_vms = true;
        let forced = case.world.install(&mut case.launchd);

        // then
        assert!(
            matches!(refused, Err(ServiceError::BaseRecordUnread { .. })),
            "{damaged:?}: {refused:?}"
        );
        assert_eq!(ok(forced), Installed::Replaced);
    }
}

#[test]
fn should_change_nothing_when_the_record_cannot_be_written() {
    // given: row 1
    let mut case = Move::new();
    let staged = case.staged_record();
    case.launchd.on_loaded = Some(Box::new(move || {
        ok(std::fs::create_dir_all(&staged));
    }));

    // when
    let installed = case.world.install(&mut case.launchd);

    // then
    assert!(
        matches!(installed, Err(ServiceError::Io { .. })),
        "{installed:?}"
    );
    assert_eq!(case.record(), case.old);
    assert_eq!(case.launchd.calls, ["bootstrap"]);
    ok(std::fs::remove_dir(case.staged_record()));
    case.then_refuses_to_abandon_them();
}

#[test]
fn should_keep_the_old_places_when_the_old_job_does_not_unload() {
    // given: rows 2 and 3
    let mut case = Move::new();
    case.launchd.stuck = true;

    // when
    let installed = case.world.install(&mut case.launchd);

    // then
    assert!(
        matches!(installed, Err(ServiceError::StillLoaded { .. })),
        "{installed:?}"
    );
    assert_eq!(case.record(), case.old);
    assert!(!case.staged_plist().exists());
    case.then_refuses_to_abandon_them();
}

#[test]
fn should_keep_the_old_places_when_the_new_plist_cannot_be_put_in_place() {
    // given: row 4
    let mut case = Move::new();
    let staged = case.staged_plist();
    case.launchd.on_bootout = Some(Box::new(move || ok(std::fs::remove_file(&staged))));

    // when
    let installed = case.world.install(&mut case.launchd);

    // then
    assert!(
        matches!(
            installed,
            Err(ServiceError::Unloaded { restored: true, .. })
        ),
        "{installed:?}"
    );
    assert_eq!(case.record(), case.old);
    assert!(case.launchd.loaded);
    // and what was loaded again names the old places alone: the edited configuration gives
    // others, so it starts nothing (`daemon.rs`), and the old record is the true one
    assert_eq!(installed_in(&case.world.plist())[0], case.world.state());
    case.then_refuses_to_abandon_them();
}

#[test]
fn should_say_the_record_is_unsettled_when_only_its_second_write_fails() {
    // given: row 5
    let mut case = Move::new();
    let staged = case.staged_record();
    case.launchd.on_bootout = Some(Box::new(move || {
        ok(std::fs::create_dir_all(&staged));
    }));

    // when
    let installed = case.world.install(&mut case.launchd);

    // then: the new job runs, both places stay on record
    assert!(
        matches!(
            installed,
            Err(ServiceError::RecordNotSettled { loaded: true, .. })
        ),
        "{installed:?}"
    );
    assert!(case.launchd.loaded);
    assert_eq!(case.places().len(), 2);
    ok(std::fs::remove_dir(case.staged_record()));
    case.then_refuses_to_abandon_them();
}

#[test]
fn should_hold_only_the_new_places_when_the_new_job_does_not_load() {
    // given: row 6, the old daemon having said it had no VM
    let mut case = Move::new();
    case.launchd.bootstrap_fails = true;

    // when
    let installed = case.world.install(&mut case.launchd);

    // then
    assert!(
        matches!(installed, Err(ServiceError::NotStarted(_))),
        "{installed:?}"
    );
    assert_eq!(case.places(), [case.world.dir.path().join("state2")]);
}

#[test]
fn should_still_ask_the_old_places_when_an_install_dies_part_way() {
    // given: the process dies at the unload, before and after the job is gone, the new plist
    // staged
    for gone in [false, true] {
        let mut case = Move::new();
        case.launchd.on_bootout = Some(Box::new(|| panic!("the process dies here")));
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            case.world.install(&mut case.launchd)
        }));
        assert!(died.is_err());
        case.launchd.loaded = !gone;

        // when the operator goes on

        // then
        assert_eq!(case.places().len(), 2);
        assert!(case.staged_plist().exists());
        case.then_refuses_to_abandon_them();
    }
}

#[test]
fn should_ask_the_old_places_when_an_install_died_after_the_new_plist_was_placed() {
    // given: the disk as a death between rows 4 and 5 leaves it
    let mut case = Move::new();
    let staged = case.staged_record();
    case.launchd.on_bootout = Some(Box::new(move || {
        ok(std::fs::create_dir_all(&staged));
    }));
    assert!(case.world.install(&mut case.launchd).is_err());
    ok(std::fs::remove_dir(case.staged_record()));
    case.launchd.loaded = false;

    // when the operator goes on

    // then
    case.then_refuses_to_abandon_them();
}

/// The text between `from` and `to` in a refusal.
fn between<'a>(said: &'a str, from: &str, to: &str) -> &'a str {
    let after = said.split_once(from).map(|(_, after)| after);
    after
        .and_then(|after| after.split_once(to))
        .map_or_else(|| panic!("no `{from}` in: {said}"), |(found, _)| found)
}

#[test]
fn should_end_in_a_service_when_the_printed_advice_is_followed_after_a_cut_off_install() {
    // given: a death after the new plist was placed, and no daemon answering anywhere
    let mut case = Move::new();
    let staged = case.staged_record();
    case.launchd.on_bootout = Some(Box::new(move || {
        ok(std::fs::create_dir_all(&staged));
    }));
    assert!(case.world.install(&mut case.launchd).is_err());
    ok(std::fs::remove_dir(case.staged_record()));
    (case.launchd.loaded, case.launchd.on_bootout) = (false, None);
    case.world.vms = Err("no answer".to_owned());
    case.world.request.replace = true;
    let new = case.world.dir.path().join("state2");

    // when: each refusal's advice is followed
    let first = case.world.install(&mut case.launchd);
    let first = first.expect_err("the old daemon is silent").to_string();
    let old = between(&first, "put state_dir ", " and tart_home ").to_owned();
    case.world.edit_config(
        &format!("state_dir = \"{}\"", new.display()),
        &format!("state_dir = \"{old}\""),
    );
    assert!(first.contains("service install --replace`"), "{first}");
    let second = case.world.install(&mut case.launchd);
    let second = second
        .expect_err("the new daemon is silent too")
        .to_string();
    assert!(second.contains("run it with --leave-vms"), "{second}");
    case.world.request.leave_vms = true;
    let last = case.world.install(&mut case.launchd);

    // then
    assert!(
        second.contains(&format!("state_dir {}", new.display())),
        "{second}"
    );
    assert!(last.is_ok(), "{last:?}");
    assert_eq!(case.places(), [case.world.state()]);
}

#[test]
fn should_refuse_to_install_when_the_socket_would_come_from_the_environment() {
    // given: no `state_dir` named, and an environment that says where the socket goes: the
    // runtime directory here, TMPDIR on macOS when the default path is too long
    let world = World::new();
    world.edit_config(
        &format!("state_dir = \"{}\"\n", world.state().display()),
        "",
    );
    let env = PlatformEnv {
        home: Some(world.request.home.clone()),
        xdg_runtime_dir: Some(world.dir.path().join("run")),
        ..PlatformEnv::default()
    };

    // when
    let installed = service::install(&world.request, &env, &mut Fake::default(), &|socket| {
        world.vms(socket).map(told)
    });

    // then
    let error = installed.expect_err("a socket of the shell's");
    assert_eq!(error.exit_code(), 78);
    assert!(
        error.to_string().contains("name a `state_dir` in "),
        "{error}"
    );
    assert!(world.files().is_empty());
}

#[test]
fn should_treat_an_edited_state_directory_as_a_replacement_when_the_path_stays() {
    // given: the same configuration path
    let mut case = Move::new();
    case.world.vms = Ok(5);

    // when
    case.world.request.replace = false;
    let unasked = case.world.install(&mut case.launchd);
    case.world.request.replace = true;
    let refused = case.world.install(&mut case.launchd);
    case.world.request.leave_vms = true;
    let forced = case.world.install(&mut case.launchd);

    // then
    assert!(
        matches!(unasked, Err(ServiceError::Differs { .. })),
        "{unasked:?}"
    );
    assert!(
        matches!(refused, Err(ServiceError::VmsRunning { count: 5, .. })),
        "{refused:?}"
    );
    assert_eq!(ok(forced), Installed::Replaced);
    assert_eq!(case.launchd.calls, ["bootstrap", "bootout", "bootstrap"]);
    assert_eq!(case.places(), [case.world.dir.path().join("state2")]);
}

#[test]
fn should_treat_an_edited_tart_home_as_a_replacement_when_the_state_directory_stays() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let home = world.dir.path().join("elsewhere");
    world.edit_config(
        "[github]",
        &format!("[provider]\ntart_home = \"{}\"\n\n[github]", home.display()),
    );
    world.request.replace = true;
    world.vms = Ok(1);

    // when
    let refused = world.install(&mut launchd);

    // then: the folder it had was never made, so nothing says it can be managed
    assert!(
        matches!(refused, Err(ServiceError::VmsRunning { count: 1, .. })),
        "{refused:?}"
    );
    assert_eq!(launchd.calls, ["bootstrap"]);
}

/// Installed and used in the folder returned, then `tart_home` edited to a new private one.
fn used_then_moved(world: &mut World, launchd: &mut Fake) -> (PathBuf, PathBuf) {
    let old = installed_and_used(world, launchd);
    let new = world.dir.path().join("tart-new");
    ok(std::fs::create_dir(&new));
    set_mode(&new, 0o700);
    configure_tart_home(world, &new);
    (old, new)
}

/// The `TART_HOME`s the history of places lists.
fn listed_homes(world: &World) -> Vec<PathBuf> {
    let history = ok(places::read(&world.request.home, world.request.uid));
    history
        .into_iter()
        .flat_map(|history| history.places)
        .map(|used| used.tart_home)
        .collect()
}

#[test]
fn should_replace_without_a_drain_when_the_former_tart_folder_is_there() {
    // given: a daemon with a job running, one that does not answer, and a base half built
    for vms in [Ok(2), Err("no answer".to_owned())] {
        let mut world = World::new();
        let mut launchd = Fake::default();
        let (old, _new) = used_then_moved(&mut world, &mut launchd);
        record_a_base(&world, "customizing");
        let record = world.state().join("images").join("bases.json");
        let id = ok(std::fs::read_to_string(old.join("mayfly-home-id")));
        let of_old = format!(r#"{{"v":1,"home":"{}","#, id.trim_end());
        let registry = ok(std::fs::read_to_string(&record));
        write(&record, &registry.replacen(r#"{"v":1,"#, &of_old, 1), 0o600);
        world.vms = vms;

        // when
        let replaced = world.install(&mut launchd);

        // then: replaced, the former folder listed for the new daemon
        assert_eq!(ok(replaced), Installed::Replaced);
        assert!(listed_homes(&world).contains(&old));
    }
}

#[test]
fn should_list_the_former_folder_when_its_replacement_finds_it_unrecorded() {
    // given: a folder the daemon with VMs never noted
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let old = world.state().join("tart");
    ok(std::fs::create_dir(&old));
    set_mode(&old, 0o700);
    let new = world.dir.path().join("tart-new");
    ok(std::fs::create_dir(&new));
    set_mode(&new, 0o700);
    configure_tart_home(&world, &new);
    (world.request.replace, world.vms) = (true, Ok(1));

    // when
    let replaced = world.install(&mut launchd);

    // then
    assert_eq!(ok(replaced), Installed::Replaced);
    assert!(listed_homes(&world).contains(&old));
    assert!(old.join("mayfly-home-id").exists());
}

#[test]
fn should_refuse_the_replacement_when_an_unfinished_base_names_no_folder() {
    // given: no VM, and a base half built in a record that does not say its folder, as one of a
    // build that kept no history
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, new) = used_then_moved(&mut world, &mut launchd);
    let floor = "mayfly-epoch-floor.json";
    ok(std::fs::copy(old.join(floor), new.join(floor)));
    record_a_base(&world, "customizing");
    let history = places::history_path(&world.request.home);
    let before = std::fs::read(&history).ok();
    world.vms = Ok(0);

    // when
    let refused = world.install(&mut launchd);

    // then: refused, saying to start on the old folder first, and nothing written
    let said = refused.expect_err("refused").to_string();
    assert!(said.contains("Start the service once"), "{said}");
    assert!(said.contains(&old.display().to_string()), "{said}");
    assert_eq!(std::fs::read(&history).ok(), before);
    assert_eq!(launchd.calls, ["bootstrap"]);
}

#[test]
fn should_refuse_the_replacement_when_the_former_folders_vms_is_a_dangling_link() {
    // given: `vms` of the former folder links to a disk that is not there, and no VM is known
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, _new) = used_then_moved(&mut world, &mut launchd);
    let _removed = std::fs::remove_dir_all(old.join("vms"));
    ok(std::os::unix::fs::symlink(
        world.dir.path().join("gone"),
        old.join("vms"),
    ));
    world.vms = Ok(0);

    // when
    let refused = world.install(&mut launchd);

    // then
    assert!(
        matches!(refused, Err(ServiceError::FormerFolderLost { .. })),
        "{refused:?}"
    );
}

#[test]
fn should_refuse_the_replacement_when_the_former_tart_folder_does_not_read() {
    // given: `vms` of the former folder is not a directory
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, _new) = used_then_moved(&mut world, &mut launchd);
    ok(std::fs::remove_dir_all(old.join("vms")));
    write(&old.join("vms"), "", 0o600);
    world.vms = Ok(1);

    // when
    let refused = world.install(&mut launchd);

    // then
    let said = refused.expect_err("refused").to_string();
    assert!(
        said.contains(&old.join("vms").display().to_string()),
        "{said}"
    );
    assert!(said.contains("install again"), "{said}");
    assert!(!said.contains("leave-vms"), "{said}");
    assert_eq!(launchd.calls, ["bootstrap"]);
}

#[test]
fn should_refuse_the_replacement_when_another_folder_took_the_former_ones_path() {
    // given: the former folder's id is not the one recorded
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, _new) = used_then_moved(&mut world, &mut launchd);
    write(&old.join("mayfly-home-id"), &"a".repeat(32), 0o600);
    world.vms = Ok(1);

    // when
    let refused = world.install(&mut launchd);

    // then
    assert!(
        matches!(refused, Err(ServiceError::FoldersLost { .. })),
        "{refused:?}"
    );
    assert_eq!(launchd.calls, ["bootstrap"]);
}

#[test]
fn should_refuse_uninstall_when_only_an_older_place_still_has_vms() {
    // given: a replacement whose record could not be settled, so both places are on it, and
    // only the daemon of the old one has a VM
    let mut case = Move::new();
    let staged = case.staged_record();
    case.launchd.on_bootout = Some(Box::new(move || {
        ok(std::fs::create_dir_all(&staged));
    }));
    assert!(case.world.install(&mut case.launchd).is_err());
    ok(std::fs::remove_dir(case.staged_record()));
    case.launchd.on_bootout = None;
    let old = case.world.state().join("mayfly.sock");
    let record: serde_json::Value = ok(serde_json::from_str(&case.record()));
    assert_eq!(record["daemons"][0]["socket"].as_str(), old.to_str());

    // when
    let removed = service::uninstall(
        &case.world.request.home,
        case.world.request.uid,
        &case.world.env(),
        false,
        &mut case.launchd,
        &|socket| Ok(told(usize::from(socket == old))),
    );

    // then
    assert!(
        matches!(removed, Err(ServiceError::VmsRunning { count: 1, .. })),
        "{removed:?}"
    );
}

/// The values of the plist's `--installed-*` arguments: state_dir, `TART_HOME`, socket.
fn installed_in(plist: &Path) -> Vec<PathBuf> {
    let text = ok(std::fs::read_to_string(plist));
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let value = |line: &str| {
        PathBuf::from(
            line.trim_start_matches("<string>")
                .trim_end_matches("</string>"),
        )
    };
    lines
        .windows(2)
        .filter(|pair| pair[0].starts_with("<string>--installed-"))
        .map(|pair| value(pair[1]))
        .collect()
}

#[test]
fn should_name_the_places_in_the_plist_when_it_is_written_and_replaced() {
    // given
    let mut case = Move::new();
    let before = installed_in(&case.world.plist());

    // when
    let replaced = ok(case.world.install(&mut case.launchd));

    // then: the places are part of the plist, so a place that moves changes its bytes
    let old = case.world.state();
    let new = case.world.dir.path().join("state2");
    assert_eq!(
        before,
        [old.clone(), old.join("tart"), old.join("mayfly.sock")]
    );
    assert_eq!(replaced, Installed::Replaced);
    assert_eq!(
        installed_in(&case.world.plist()),
        [new.clone(), new.join("tart"), new.join("mayfly.sock")]
    );
}

#[test]
fn should_refuse_uninstall_when_the_plist_is_gone_and_vms_may_be_running() {
    // given: installed, the plist removed by hand
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    ok(std::fs::remove_file(world.plist()));
    for answer in [Ok(5), Err("no answer".to_owned())] {
        world.vms = answer;

        // when
        let removed = world.uninstall(&mut launchd);

        // then: the record, which names the places, stays
        assert!(
            matches!(
                removed,
                Err(ServiceError::VmsRunning { .. } | ServiceError::VmsUnknown { .. })
            ),
            "{removed:?}"
        );
        assert!(record_path(&world.request.home).exists());
    }
}

#[test]
fn should_uninstall_nothing_when_the_configuration_moved_and_the_old_daemon_is_silent() {
    // given: the reviewer's case: state_dir edited, the service restarted. The plist still
    // names the old places, so no daemon of the service can have started in the new ones
    // (`daemon.rs` refuses them); five VMs there would not be its own
    let case = Move::new();
    let Move {
        world, mut launchd, ..
    } = case;
    let old = world.state();
    assert_eq!(installed_in(&world.plist())[0], old);
    let asked = old.join("mayfly.sock");

    // when
    let removed = service::uninstall(
        &world.request.home,
        world.request.uid,
        &world.env(),
        false,
        &mut launchd,
        &|socket| {
            if socket == asked {
                Err("nobody".to_owned())
            } else {
                Ok(told(5))
            }
        },
    );

    // then: the way out names the old socket and the old state_dir
    let line = removed.map(drop).expect_err("refused").to_string();
    assert!(
        line.contains(&format!("put state_dir {}", old.display())),
        "{line}"
    );
    assert!(
        line.contains(&format!("--socket '{}' host drain", asked.display())),
        "{line}"
    );
    assert!(world.plist().exists() && launchd.loaded);
}

#[test]
fn should_ask_every_recorded_place_when_the_first_has_no_vm() {
    // given: a replacement whose record could not be settled, so both places are on it
    let mut case = Move::new();
    let staged = case.staged_record();
    case.launchd.on_bootout = Some(Box::new(move || {
        ok(std::fs::create_dir_all(&staged));
    }));
    assert!(case.world.install(&mut case.launchd).is_err());
    ok(std::fs::remove_dir(case.staged_record()));
    case.launchd.on_bootout = None;
    let first = case.world.state().join("mayfly.sock");
    let only_second = |socket: &Path| Ok(told(usize::from(socket != first) * 2));
    let env = PlatformEnv {
        home: Some(case.world.request.home.clone()),
        ..PlatformEnv::default()
    };
    case.world.ask_for_another_config();

    // when
    let removed = service::uninstall(
        &case.world.request.home,
        case.world.request.uid,
        &case.world.env(),
        false,
        &mut case.launchd,
        &only_second,
    );
    case.world.edit_config("state2", "state3");
    let installed = service::install(&case.world.request, &env, &mut case.launchd, &only_second);

    // then
    assert!(
        matches!(removed, Err(ServiceError::VmsRunning { count: 2, .. })),
        "{removed:?}"
    );
    assert!(
        matches!(installed, Err(ServiceError::VmsRunning { count: 2, .. })),
        "{installed:?}"
    );
}

#[test]
fn should_ask_the_places_on_record_when_an_install_dies_between_any_two_steps() {
    // given: the process dies after step 1 (the record written, nothing staged), after step 2
    // (staged), after step 3 (unloaded), after step 5 (settled, not loaded)
    for after in [1, 2, 3, 5] {
        let mut case = Move::new();
        let die = || -> Hook { Box::new(|| panic!("the process dies here")) };
        if after == 5 {
            case.launchd.on_bootstrap = Some(die());
        } else {
            case.launchd.on_bootout = Some(die());
        }
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            case.world.install(&mut case.launchd)
        }));
        assert!(died.is_err(), "after {after}");
        case.launchd.on_bootstrap = None;
        case.launchd.loaded = after < 3;
        if after == 1 {
            ok(std::fs::remove_file(case.staged_plist()));
        }

        // when the operator goes on
        let expected = if after == 5 { 1 } else { 2 };

        // then: the plist can start a daemon only in a place on record
        assert_eq!(case.places().len(), expected, "after {after}");
        assert!(
            case.places()
                .contains(&installed_in(&case.world.plist())[0]),
            "after {after}"
        );
        if after == 5 {
            // the new places are the only ones left: installing them again abandons nothing
            case.world.vms = Ok(5);
            let removed = case.world.uninstall(&mut case.launchd);
            assert!(
                matches!(removed, Err(ServiceError::VmsRunning { count: 5, .. })),
                "{removed:?}"
            );
        } else {
            case.then_refuses_to_abandon_them();
        }
    }
}

#[test]
fn should_leave_nothing_behind_when_a_first_install_fails_before_its_plist() {
    // given: rows 1 and 4 of a first install: the record cannot be written; the plist cannot
    // be placed
    let unwritable = World::new();
    let staged = record_path(&unwritable.request.home).with_extension("mayfly-new");
    let occupied = World::new();
    let plist = occupied.plist();
    let cases = [
        (
            unwritable,
            Box::new(move || ok(std::fs::create_dir_all(&staged))) as Hook,
        ),
        (occupied, {
            ok(std::fs::create_dir_all(
                plist.parent().expect("LaunchAgents"),
            ));
            Box::new(move || write(&plist, "theirs", 0o644)) as Hook
        }),
    ];

    for (world, hook) in cases {
        let mut launchd = Fake {
            on_loaded: Some(hook),
            ..Fake::default()
        };

        // when
        let installed = world.install(&mut launchd);

        // then
        assert!(installed.is_err(), "{installed:?}");
        assert!(!record_path(&world.request.home).exists());
        assert!(!world.plist().with_extension("mayfly-new").exists());
    }
}

#[test]
fn should_say_the_service_may_be_stopped_when_launchd_cannot_be_asked_after_bootout() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    world.ask_for_another_config();
    launchd.mute_after_bootout = true;

    // when
    let replaced = world.install(&mut launchd);
    let removed = world.uninstall(&mut launchd);

    // then: both say what to run next
    for result in [replaced.map(drop), removed.map(drop)] {
        let line = result.expect_err("refused").to_string();
        assert!(line.contains("may be stopped"), "{line}");
        assert!(
            line.contains("launchctl bootstrap gui/$(id -u) '"),
            "{line}"
        );
    }
    assert!(world.plist().exists());
}

#[test]
fn should_keep_a_plist_when_it_changes_while_the_job_is_unloaded() {
    // given: someone writes the plist between the first look and the change
    for replacing in [true, false] {
        let mut world = World::new();
        let mut launchd = Fake::default();
        ok(world.install(&mut launchd));
        world.ask_for_another_config();
        let plist = world.plist();
        launchd.on_bootout = Some(Box::new(move || write(&plist, "theirs", 0o644)));

        // when
        let done = if replacing {
            world.install(&mut launchd).map(drop)
        } else {
            world.uninstall(&mut launchd).map(drop)
        };

        // then: neither written over nor removed, and not loaded again
        assert!(
            matches!(
                &done,
                Err(ServiceError::Unloaded { error, restored: false })
                    if matches!(**error, ServiceError::Modified(_))
            ),
            "{done:?}"
        );
        assert_eq!(ok(std::fs::read_to_string(world.plist())), "theirs");
        assert!(!world.plist().with_extension("mayfly-new").exists());
        assert!(!launchd.loaded);
    }
}

#[test]
fn should_refuse_both_commands_when_another_is_at_work() {
    // given: the lock another `service` command of this user holds
    let world = World::new();
    let other = ok(std::fs::File::open(&world.request.home));
    ok(other.lock());
    let mut launchd = Fake::default();

    // when
    let installed = world.install(&mut launchd);
    let removed = world.uninstall(&mut launchd);

    // then
    assert!(
        matches!(installed, Err(ServiceError::Busy)),
        "{installed:?}"
    );
    assert!(matches!(removed, Err(ServiceError::Busy)), "{removed:?}");
    assert!(world.files().is_empty());
}

#[test]
fn should_see_a_moved_place_when_the_configuration_changes_under_the_installed_service() {
    // given
    let world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let other = world.dir.path().join("state2");
    let config = ok(std::fs::read_to_string(&world.request.config));
    let next = |launchd: &mut Fake| match world.inspect(launchd) {
        State::Installed { next, .. } => next,
        state => panic!("{state:?}"),
    };

    // when: the state directory edited, then `tart_home` alone, then the file refused, then
    // put back; and an install cut short, which leaves two places on record
    world.edit_config(
        &format!("state_dir = \"{}\"", world.state().display()),
        &format!("state_dir = \"{}\"", other.display()),
    );
    let moved = next(&mut launchd);
    let elsewhere = world.dir.path().join("tart2");
    write(
        &world.request.config,
        &format!(
            "{config}\n[provider]\ntart_home = \"{}\"\n",
            elsewhere.display()
        ),
        0o644,
    );
    let tart_moved = next(&mut launchd);
    write(&world.request.config, "schema_version = 9\n", 0o644);
    let refused = next(&mut launchd);
    write(&world.request.config, &config, 0o644);
    let back = next(&mut launchd);
    let mut case = Move::new();
    let staged = case.staged_record();
    case.launchd.on_bootout = Some(Box::new(move || {
        ok(std::fs::create_dir_all(&staged));
    }));
    assert!(case.world.install(&mut case.launchd).is_err());
    let two = case.world.inspect(&mut case.launchd);

    // then
    let NextStart::Moved {
        recorded,
        configured,
        ..
    } = moved
    else {
        panic!("{moved:?}");
    };
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].state_dir, world.state());
    assert_eq!(configured.state_dir, other);
    assert!(matches!(refused, NextStart::Untold { .. }), "{refused:?}");
    assert_eq!(back, NextStart::AsInstalled);
    // another `tart_home` alone starts, so it is no move that stops the service (OPS-01C)
    assert_eq!(tart_moved, NextStart::AsInstalled);
    assert!(
        matches!(&two, State::Installed { next: NextStart::Moved { recorded, .. }, .. }
            if recorded.len() == 2),
        "{two:?}"
    );
}

/// Rewrites the record so that its daemon is on `old.sock` of the state directory, as a build
/// with another rule for the socket would have left it.
fn record_another_socket(world: &World) {
    let record = record_path(&world.request.home);
    let text = ok(std::fs::read_to_string(&record));
    let now = format!("\"{}\"", world.state().join("mayfly.sock").display());
    assert!(text.contains(&now), "{text}");
    let old = format!("\"{}\"", world.state().join("old.sock").display());
    write(&record, &text.replace(&now, &old), 0o600);
}

#[test]
fn should_ask_no_daemon_when_the_replacement_changes_only_the_socket() {
    // given: installed, VMs running, and the daemon on record at another socket
    let mut world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    record_another_socket(&world);
    let seen = world.inspect(&mut launchd);
    let env = world.env();

    // when
    let unasked = world.install(&mut launchd);
    world.request.replace = true;
    let replaced = service::install(&world.request, &env, &mut launchd, &|_| {
        panic!("asked although the new daemon takes the VMs over")
    });

    // then
    assert!(
        matches!(
            seen,
            State::Installed {
                next: NextStart::AsInstalled,
                ..
            }
        ),
        "{seen:?}"
    );
    assert!(
        matches!(unasked, Err(ServiceError::Differs { .. })),
        "{unasked:?}"
    );
    assert_eq!(ok(replaced).installed, Installed::Replaced);
}

#[test]
fn should_ask_the_configured_socket_when_only_the_socket_moved() {
    // given: the daemon answers where the configuration puts the socket now
    let world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    record_another_socket(&world);
    let now = world.state().join("mayfly.sock");

    // when
    let removed = service::uninstall(
        &world.request.home,
        world.request.uid,
        &world.env(),
        false,
        &mut launchd,
        &|socket| {
            if socket == now {
                Ok(told(2))
            } else {
                Err("nobody".to_owned())
            }
        },
    );

    // then
    assert!(
        matches!(&removed, Err(ServiceError::VmsRunning { count: 2, at }) if at.socket == now),
        "{removed:?}"
    );
    assert!(world.plist().exists() && launchd.loaded);
}

#[test]
fn should_believe_an_empty_list_only_when_it_is_from_the_host_of_the_state_directory() {
    // given: nothing answers on record; something on the configured socket lists no VM
    let world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    record_another_socket(&world);
    let now = world.state().join("mayfly.sock");
    let env = world.env();
    let uninstall = |launchd: &mut Fake, host: &str| {
        service::uninstall(
            &world.request.home,
            world.request.uid,
            &env,
            false,
            launchd,
            &|socket| {
                if socket == now {
                    Ok(Told {
                        vms: 0,
                        host: host.to_owned(),
                    })
                } else {
                    Err("nobody".to_owned())
                }
            },
        )
    };

    // when: another host's daemon answers, while the state directory is held
    let held = ok(StateDirLock::acquire(&world.state()));
    let another = uninstall(&mut launchd, "h2");
    drop(held);
    let host_id = world.state().join("host-id");
    ok(std::fs::remove_file(&host_id));
    let unnamed = uninstall(&mut launchd, HOST);
    write(&host_id, "h1\n", 0o600);
    let own = uninstall(&mut launchd, HOST);

    // then
    let Err(refused @ ServiceError::VmsUnknown { .. }) = another else {
        panic!("{another:?}");
    };
    let drain = format!("`mayfly --socket '{}' host drain`", now.display());
    assert!(refused.to_string().contains(&drain), "{refused}");
    let said = unnamed.map_err(|e| e.to_string());
    let missing = format!("{} is missing", host_id.display());
    assert!(
        matches!(&said, Err(said) if said.contains(&missing)),
        "{said:?}"
    );
    assert_eq!(ok(own), Uninstalled::Removed { left: None });
}

#[test]
fn should_ask_every_recorded_socket_when_records_differ_only_by_socket() {
    // given: two records of one state directory and `TART_HOME`, as an install cut short
    // leaves them, and a configuration that no longer loads
    let world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let record = record_path(&world.request.home);
    let mut kept: serde_json::Value =
        ok(serde_json::from_str(&ok(std::fs::read_to_string(&record))));
    let mut other = kept["daemons"][0].clone();
    let old = world.state().join("old.sock");
    other["socket"] = serde_json::json!(old);
    let Some(daemons) = kept["daemons"].as_array_mut() else {
        panic!("{kept}");
    };
    daemons.push(other);
    write(&record, &kept.to_string(), 0o600);
    write(&world.request.config, "schema_version = 1\n", 0o644);

    // when: only the second socket lists VMs
    let removed = service::uninstall(
        &world.request.home,
        world.request.uid,
        &world.env(),
        false,
        &mut launchd,
        &|socket| Ok(told(if socket == old { 3 } else { 0 })),
    );

    // then
    assert!(
        matches!(&removed, Err(ServiceError::VmsRunning { count: 3, at }) if at.socket == old),
        "{removed:?}"
    );
    assert!(world.plist().exists() && launchd.loaded);
}

#[test]
fn should_keep_the_daemons_history_when_the_service_is_uninstalled() {
    // given: installed, and the history the service's daemon keeps beside the record
    let world = World::new();
    let mut launchd = Fake::default();
    ok(world.install(&mut launchd));
    let history = service::places::history_path(&world.request.home);
    write(&history, "{}", 0o600);

    // when
    let removed = world.uninstall(&mut launchd);

    // then
    assert_eq!(ok(removed), Uninstalled::Removed { left: None });
    assert!(history.exists());
}

/// A base record of the folder with `id` naming `clones`.
fn record_clones(world: &World, id: &str, clones: &[&str]) {
    record_a_base(world, "ready");
    let record = world.state().join("images").join("bases.json");
    let registry = ok(std::fs::read_to_string(&record));
    let clones: Vec<String> = clones
        .iter()
        .map(|name| format!(r#""{name}":null"#))
        .collect();
    let registry = registry
        .replacen(r#"{"v":1,"#, &format!(r#"{{"v":1,"home":"{id}","#), 1)
        .replace(
            r#""clones":{}"#,
            &format!(r#""clones":{{{}}}"#, clones.join(",")),
        );
    write(&record, &registry, 0o600);
}

/// Installed and used, then `tart_home` moved and the former folder removed, its record naming
/// two VMs. Gives the former folder and its id.
fn lost_after_a_move(world: &mut World, launchd: &mut Fake) -> (PathBuf, String) {
    let (old, _new) = used_then_moved(world, launchd);
    let id = ok(std::fs::read_to_string(old.join("mayfly-home-id")))
        .trim_end()
        .to_owned();
    record_clones(world, &id, &["mf-a", "mf-b"]);
    ok(std::fs::remove_dir_all(&old));
    (old, id)
}

/// The names the history gives up for the folder with `id`.
fn given_up(world: &World, id: &str) -> Vec<String> {
    ok(places::read(&world.request.home, world.request.uid))
        .into_iter()
        .flat_map(|history| history.places)
        .filter(|used| {
            used.abandoned.is_some() && used.home.as_ref().is_some_and(|home| home.id == id)
        })
        .flat_map(|used| used.given_up)
        .map(|vm| vm.name)
        .collect()
}

#[test]
fn should_name_the_vms_and_the_way_out_when_a_former_folder_is_gone() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, id) = lost_after_a_move(&mut world, &mut launchd);
    let history = places::history_path(&world.request.home);
    let before = std::fs::read(&history).ok();

    // when
    let refused = world.install(&mut launchd);

    // then: nothing written, and no text says to make a folder
    let said = refused.expect_err("refused").to_string();
    for part in [
        old.display().to_string().as_str(),
        &id,
        "mf-a, mf-b",
        "--leave-vms",
        "never as deleted",
        "cannot be undone",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(
        !said.contains("create") && !said.contains("mkdir"),
        "{said}"
    );
    assert_eq!(std::fs::read(&history).ok(), before);
    assert_eq!(launchd.calls, ["bootstrap"]);
}

#[test]
fn should_give_the_folder_up_with_its_names_when_told_to_leave_the_vms() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (_old, id) = lost_after_a_move(&mut world, &mut launchd);
    world.request.leave_vms = true;

    // when
    let done = ok(world.done(&mut launchd));

    // then
    assert_eq!(done.installed, Installed::Replaced);
    assert_eq!(done.given_up.len(), 1);
    assert_eq!(done.given_up[0].names(), ["mf-a", "mf-b"]);
    assert_eq!(given_up(&world, &id), ["mf-a", "mf-b"]);
}

#[test]
fn should_leave_out_a_name_when_a_remaining_folder_holds_it_on_disk() {
    // given: `mf-a` copied by hand into the folder in use
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (_old, id) = lost_after_a_move(&mut world, &mut launchd);
    private_tart_folder(&world.dir.path().join("tart-new"), &["mf-a"]);
    world.request.leave_vms = true;

    // when
    let done = ok(world.done(&mut launchd));

    // then
    assert_eq!(done.given_up[0].names(), ["mf-b"]);
    assert_eq!(given_up(&world, &id), ["mf-b"]);
}

#[test]
fn should_give_nothing_up_when_the_folder_reads() {
    // given: the former folder is there
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (_old, _new) = used_then_moved(&mut world, &mut launchd);
    (world.request.leave_vms, world.vms) = (true, Ok(1));

    // when
    let refused = world.install(&mut launchd);

    // then
    assert!(
        matches!(&refused, Err(ServiceError::NotGivenUp { why, .. })
            if matches!(**why, Refusal::FolderStillThere { .. })),
        "{refused:?}"
    );
}

#[test]
fn should_give_nothing_up_when_the_folder_at_the_path_holds_its_vms() {
    // given: another folder at the path, holding a recorded name
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, id) = lost_after_a_move(&mut world, &mut launchd);
    private_tart_folder(&old, &["mf-a"]);
    set_mode(&old, 0o700);
    world.request.leave_vms = true;

    // when
    let refused = world.install(&mut launchd);

    // then
    assert!(
        matches!(&refused, Err(ServiceError::NotGivenUp { why, .. })
            if matches!(**why, Refusal::FolderHoldsItsVms { .. })),
        "{refused:?}"
    );
    assert_eq!(given_up(&world, &id), Vec::<String>::new());
}

#[test]
fn should_ask_for_each_folder_by_name_when_two_are_gone() {
    // given: two former folders, both removed
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (first, id) = lost_after_a_move(&mut world, &mut launchd);
    let second = world.dir.path().join("second");
    ok(std::fs::create_dir(&second));
    set_mode(&second, 0o700);
    write(&second.join("mayfly-home-id"), &"b".repeat(32), 0o600);
    used(&world, &second);
    ok(std::fs::remove_dir_all(&second));
    world.request.leave_vms = true;

    // when
    let bare = world.install(&mut launchd);
    world.request.leave = vec![first.display().to_string()];
    let named = ok(world.done(&mut launchd));

    // then
    let said = bare.expect_err("refused").to_string();
    assert!(
        said.contains("--leave-vms=") && said.contains(&id),
        "{said}"
    );
    assert_eq!(named.given_up.len(), 1);
    assert_eq!(named.given_up[0].id, id);
    assert_eq!(given_up(&world, &"b".repeat(32)), Vec::<String>::new());
}

#[test]
fn should_give_nothing_up_when_a_daemon_started_between_the_unload_and_the_mark() {
    // given: a mayflyd takes the state directory once the job is unloaded
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (_old, id) = lost_after_a_move(&mut world, &mut launchd);
    world.request.leave_vms = true;
    let state = world.state();
    let held = std::rc::Rc::new(std::cell::RefCell::new(None));
    let holder = held.clone();
    launchd.on_bootout = Some(Box::new(move || {
        *holder.borrow_mut() = StateDirLock::acquire(&state).ok();
    }));

    // when
    let refused = world.install(&mut launchd);

    // then: refused, nothing marked, the old job loaded again
    let said = refused.expect_err("refused").to_string();
    assert!(said.contains("nothing was given up"), "{said}");
    assert!(held.borrow().is_some());
    assert_eq!(given_up(&world, &id), Vec::<String>::new());
    assert_eq!(launchd.calls, ["bootstrap", "bootout", "bootstrap"]);
}

/// A folder made where a lost one was looks like the lost one emptied: no text may ask for it.
#[test]
fn should_never_say_to_make_a_folder_when_the_runbook_and_messages_are_read() {
    // given: the runbook and the sources that word the command's and doctor's messages
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let texts = [
        "../../doc/runbook.md",
        "src/service/mod.rs",
        "src/service/abandonment.rs",
        "src/tart_folders.rs",
    ];

    // when
    let said: Vec<(&str, String)> = texts
        .iter()
        .map(|at| {
            (
                *at,
                ok(std::fs::read_to_string(root.join(at))).to_lowercase(),
            )
        })
        .collect();

    // then
    for (at, text) in said {
        let told = [
            "mkdir",
            "create a folder",
            "create the folder",
            "make a folder",
        ];
        for told in told {
            assert!(!text.contains(told), "{at}: {told}");
        }
    }
}

/// The folders the daemon of the world's state directory would look into or has left, with
/// `tart_home` in use, as it reads them from the history of places.
fn homes_read(world: &World, tart_home: &Path) -> places::Homes {
    let history = ok(places::read(&world.request.home, world.request.uid)).expect("a history");
    places::homes(&history, &world.state(), tart_home, HOST)
}

/// The former folders a run with `tart_home` in use would look into, and so keep jobs from
/// starting while they are away.
fn looked_into(world: &World, tart_home: &Path) -> Vec<PathBuf> {
    let homes = homes_read(world, tart_home);
    homes
        .older
        .into_iter()
        .map(|(path, _)| path)
        .chain(homes.unrecorded)
        .collect()
}

/// A private folder under the world's directory holding the id `id`.
fn folder_with_id(world: &World, name: &str, id: &str) -> PathBuf {
    let folder = world.dir.path().join(name);
    ok(std::fs::create_dir(&folder));
    set_mode(&folder, 0o700);
    write(&folder.join("mayfly-home-id"), &format!("{id}\n"), 0o600);
    folder
}

fn id_in(folder: &Path) -> String {
    ok(std::fs::read_to_string(folder.join("mayfly-home-id")))
        .trim_end()
        .to_owned()
}

/// The refusal of a command that gave nothing up.
fn why_not(done: Result<Done, ServiceError>) -> Refusal {
    match done {
        Err(ServiceError::NotGivenUp { why, .. }) => *why,
        other => panic!("not refused so: {other:?}"),
    }
}

#[test]
fn should_give_up_a_folder_only_a_record_names_when_the_history_is_lost() {
    // given: two folders' records set aside, no history, and the install record on the new one
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, new) = used_then_moved(&mut world, &mut launchd);
    world.vms = Ok(0);
    // the daemon ran in the new folder
    write(
        &new.join("mayfly-epoch-floor.json"),
        r#"{"v":1,"epoch":1}"#,
        0o600,
    );
    ok(world.install(&mut launchd));
    let (one, two) = ("1".repeat(32), "2".repeat(32));
    record_clones(&world, &one, &["mf-a"]);
    let images = world.state().join("images");
    let registry = ok(std::fs::read_to_string(images.join("bases.json")));
    write(&images.join(format!("bases.{one}.json")), &registry, 0o600);
    write(
        &images.join(format!("bases.{two}.json")),
        &registry.replace(&one, &two).replace("mf-a", "mf-b"),
        0o600,
    );
    ok(std::fs::remove_file(images.join("bases.json")));
    ok(std::fs::remove_file(places::history_path(
        &world.request.home,
    )));
    ok(std::fs::remove_dir_all(&old));
    world.request.leave_vms = true;
    world.request.leave = vec![one.clone(), two.clone()];

    // when
    let done = ok(world.done(&mut launchd));
    (world.request.leave_vms, world.request.leave) = (false, Vec::new());
    world.ask_for_another_config();
    let next = ok(world.done(&mut launchd));

    // then: both given up with their own names, and nothing is left to say or look into
    assert_eq!(done.given_up.len(), 2);
    assert_eq!(given_up(&world, &one), ["mf-a"]);
    assert_eq!(given_up(&world, &two), ["mf-b"]);
    assert_eq!(next.unmanaged, []);
    assert_eq!(looked_into(&world, &new), Vec::<PathBuf>::new());
}

/// A folder with VMs `mf-a` and `mf-b` on record whose disk dies, restored with the VMs
/// `restored` at another path, which is configured; `ran` when a daemon ran there before the
/// command. Gives the lost folder, the restored one and their id.
fn restored_elsewhere(
    world: &mut World,
    launchd: &mut Fake,
    restored: &[&str],
    ran: bool,
) -> (PathBuf, PathBuf, String) {
    let old = installed_and_used(world, launchd);
    let id = id_in(&old);
    record_clones(world, &id, &["mf-a", "mf-b"]);
    let copy = folder_with_id(world, "copy", &id);
    write(
        &copy.join("mayfly-epoch-floor.json"),
        r#"{"v":1,"epoch":1}"#,
        0o600,
    );
    private_tart_folder(&copy, restored);
    ok(std::fs::remove_dir_all(&old));
    configure_tart_home(world, &copy);
    if ran {
        used(world, &copy);
    }
    (old, copy, id)
}

#[test]
fn should_give_the_old_path_up_when_a_copy_holding_some_vms_is_configured() {
    for ran in [false, true] {
        // given
        let mut world = World::new();
        let mut launchd = Fake::default();
        let (old, copy, id) = restored_elsewhere(&mut world, &mut launchd, &["mf-a"], ran);
        world.request.leave_vms = true;

        // when
        let done = ok(world.done(&mut launchd));
        used(&world, &copy);

        // then: only the VM the copy lacks, and the old path is looked into no more
        assert_eq!(done.given_up.len(), 1, "ran: {ran}");
        assert_eq!(done.given_up[0].path(), Some(old.as_path()));
        assert_eq!(given_up(&world, &id), ["mf-b"], "ran: {ran}");
        assert_eq!(
            looked_into(&world, &copy),
            Vec::<PathBuf>::new(),
            "ran: {ran}"
        );
    }
}

#[test]
fn should_give_the_old_path_up_when_a_copy_holding_all_vms_is_configured() {
    for ran in [false, true] {
        // given
        let mut world = World::new();
        let mut launchd = Fake::default();
        let (old, copy, id) = restored_elsewhere(&mut world, &mut launchd, &["mf-a", "mf-b"], ran);
        assert_eq!(looked_into(&world, &copy), std::slice::from_ref(&old));
        world.request.leave_vms = true;

        // when
        let done = ok(world.done(&mut launchd));
        used(&world, &copy);

        // then: nothing to give up but the path itself
        assert_eq!(done.given_up.len(), 1, "ran: {ran}");
        assert_eq!(given_up(&world, &id), Vec::<String>::new(), "ran: {ran}");
        assert_eq!(
            looked_into(&world, &copy),
            Vec::<PathBuf>::new(),
            "ran: {ran}"
        );
    }
}

#[test]
fn should_go_through_when_the_state_directory_goes_back_and_a_former_folder_reads() {
    // given: a state directory that used two folders, both there, and the service since moved
    // to another state directory, whose daemon does not answer
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (_old, new) = used_then_moved(&mut world, &mut launchd);
    world.vms = Ok(0);
    ok(world.install(&mut launchd));
    used(&world, &new);
    let second = world.dir.path().join("state2");
    ok(std::fs::create_dir(&second));
    set_mode(&second, 0o700);
    write(&second.join("host-id"), "h1\n", 0o600);
    let line = |dir: &Path| format!("state_dir = \"{}\"", dir.display());
    world.edit_config(&line(&world.state()), &line(&second));
    world.request.leave_vms = true;
    ok(world.install(&mut launchd));
    world.edit_config(&line(&second), &line(&world.state()));
    world.vms = Err("no daemon answers".to_owned());

    // when
    let back = world.install(&mut launchd);

    // then
    assert!(matches!(back, Ok(Installed::Replaced)), "{back:?}");
}

#[test]
fn should_give_nothing_new_up_when_the_command_is_repeated_after_a_cut_install() {
    // given: a lost folder, a healthy former one, and a command cut after the mark and before
    // the plist was placed: the old plist and install record are back, the job unloaded
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, id) = lost_after_a_move(&mut world, &mut launchd);
    let healthy = folder_with_id(&world, "healthy", &"c".repeat(32));
    used(&world, &healthy);
    let record = world.request.home.join(RECORD);
    let before = [record, world.plist()].map(|path| (ok(std::fs::read(&path)), path));
    world.request.leave_vms = true;
    ok(world.install(&mut launchd));
    let marked = given_up(&world, &id);
    let cut = |world: &World| {
        for (bytes, path) in &before {
            ok(std::fs::write(path, bytes));
        }
        let _ = world;
        Fake::default()
    };

    // when: repeated bare, by id, by path, and without the flag
    let repeats = [
        (true, Vec::new()),
        (true, vec![id.clone()]),
        (true, vec![old.display().to_string()]),
        (false, Vec::new()),
    ];
    for (leave_vms, leave) in repeats {
        let mut launchd = cut(&world);
        (world.request.leave_vms, world.request.leave) = (leave_vms, leave.clone());
        let done = world.done(&mut launchd);

        // then
        assert!(done.is_ok(), "{leave_vms} {leave:?}: {done:?}");
        assert_eq!(given_up(&world, &id), marked, "{leave_vms} {leave:?}");
        let again = ok(done).given_up;
        assert!(again.iter().all(|folder| folder.again), "{again:?}");
        assert_eq!(again.len(), usize::from(!leave.is_empty()), "{leave:?}");
    }
    assert_eq!(marked, ["mf-a", "mf-b"]);
}

#[test]
fn should_warn_and_go_through_when_an_upgrade_finds_a_former_folder_missing() {
    // given: installed on the new folder, then the former one unmounted
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, _new) = used_then_moved(&mut world, &mut launchd);
    world.vms = Ok(0);
    ok(world.install(&mut launchd));
    ok(std::fs::remove_dir_all(&old));
    world.ask_for_another_config();

    // when
    let done = ok(world.done(&mut launchd));

    // then
    assert_eq!(done.installed, Installed::Replaced);
    assert_eq!(done.unmanaged.len(), 1);
    assert_eq!(done.unmanaged[0].path(), Some(old.as_path()));
}

#[test]
fn should_give_nothing_up_when_another_folder_is_lost_while_the_service_stops() {
    // given: one folder lost and one there, which change places once the job is unloaded
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, id) = lost_after_a_move(&mut world, &mut launchd);
    let second = folder_with_id(&world, "second", &"d".repeat(32));
    used(&world, &second);
    let (back, gone, back_id) = (old.clone(), second.clone(), id.clone());
    launchd.on_bootout = Some(Box::new(move || {
        private_tart_folder(&back, &[]);
        write(&back.join("mayfly-home-id"), &back_id, 0o600);
        ok(std::fs::remove_dir_all(&gone));
    }));
    world.request.leave_vms = true;

    // when
    let refused = world.done(&mut launchd);

    // then: refused after the unload, the old job loaded again
    assert!(
        matches!(&refused, Err(ServiceError::Unloaded { error, restored: true })
            if matches!(&**error, ServiceError::NotGivenUp { why, .. } if **why == Refusal::Changed)),
        "{refused:?}"
    );
    assert_eq!(given_up(&world, &id), Vec::<String>::new());
    assert_eq!(given_up(&world, &"d".repeat(32)), Vec::<String>::new());
}

#[test]
fn should_touch_nothing_when_the_history_of_places_does_not_read() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (_old, _id) = lost_after_a_move(&mut world, &mut launchd);
    write(&places::history_path(&world.request.home), "{", 0o600);
    world.request.leave_vms = true;

    // when
    let refused = world.install(&mut launchd);

    // then
    assert!(
        matches!(refused, Err(ServiceError::HistoryUnread { .. })),
        "{refused:?}"
    );
    assert_eq!(launchd.calls, ["bootstrap"]);
}

#[test]
fn should_give_nothing_up_when_the_new_folders_vms_cannot_be_listed() {
    // given: what the folder in use holds is not known
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (_old, id) = lost_after_a_move(&mut world, &mut launchd);
    // its `vms` becomes a link to a disk that is not mounted once the job is unloaded, after
    // the checks of the configuration
    let vms = world.dir.path().join("tart-new").join("vms");
    let nowhere = world.dir.path().join("nowhere");
    launchd.on_bootout = Some(Box::new(move || {
        ok(std::os::unix::fs::symlink(&nowhere, &vms));
    }));
    world.request.leave_vms = true;

    // when
    let refused = world.done(&mut launchd);

    // then
    assert!(
        matches!(&refused, Err(ServiceError::Unloaded { error, .. })
            if matches!(&**error, ServiceError::NotGivenUp { why, .. }
                if matches!(**why, Refusal::FolderUnread { .. }))),
        "{refused:?}"
    );
    assert_eq!(given_up(&world, &id), Vec::<String>::new());
}

#[test]
fn should_give_nothing_up_when_what_is_lost_cannot_be_told() {
    // the folder's path does not read; its record does not read; the record names no folder;
    // the name given is none of them
    type Case = (&'static str, fn(&mut World, &Path, &str));
    let cases: [Case; 4] = [
        ("unread", |_, old, _| write(old, "", 0o600)),
        ("record", |world, _, _| {
            write(&world.state().join("images").join("bases.json"), "{", 0o600);
        }),
        ("unnamed", |world, _, id| {
            let record = world.state().join("images").join("bases.json");
            let registry = ok(std::fs::read_to_string(&record));
            write(
                &record,
                &registry.replace(&format!(r#""home":"{id}","#), ""),
                0o600,
            );
        }),
        ("no such", |world, _, _| {
            world.request.leave = vec!["nothing".to_owned()];
        }),
    ];
    for (name, spoil) in cases {
        // given
        let mut world = World::new();
        let mut launchd = Fake::default();
        let (old, id) = lost_after_a_move(&mut world, &mut launchd);
        spoil(&mut world, &old, &id);
        world.request.leave_vms = true;

        // when
        let done = world.done(&mut launchd);
        assert!(done.is_err(), "{name}: {done:?}");
        let why = why_not(done);

        // then
        let expected = match why {
            Refusal::FolderUnread { .. } => "unread",
            Refusal::BaseRecordUnread { .. } => "record",
            Refusal::UnnamedRecord { .. } => "unnamed",
            Refusal::NoSuchFolder { .. } => "no such",
            _ => "another",
        };
        assert_eq!(expected, name, "{why:?}");
        assert_eq!(given_up(&world, &id), Vec::<String>::new(), "{name}");
    }
}

#[test]
fn should_give_the_folder_up_again_when_it_was_set_back_and_is_gone_again() {
    // given: given up, set back as `tart_home` and used, then left and gone once more
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, id) = lost_after_a_move(&mut world, &mut launchd);
    let new = world.dir.path().join("tart-new");
    world.request.leave_vms = true;
    ok(world.install(&mut launchd));
    let back = folder_with_id(&world, "state/tart", &id);
    assert_eq!(back, old);
    used(&world, &back);
    used(&world, &new);
    ok(std::fs::remove_dir_all(&old));
    world.ask_for_another_config();

    // when
    let done = ok(world.done(&mut launchd));

    // then: its names stay, and it is looked into no more
    assert_eq!(done.given_up.len(), 1);
    assert_eq!(given_up(&world, &id), ["mf-a", "mf-b"]);
    assert_eq!(looked_into(&world, &new), Vec::<PathBuf>::new());
}

#[test]
fn should_give_nothing_up_when_another_former_folder_has_the_lost_folders_id() {
    // given: a copy made and used while the folder was still there, which is then gone
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, _new) = used_then_moved(&mut world, &mut launchd);
    let id = id_in(&old);
    record_clones(&world, &id, &["mf-a"]);
    let copy = folder_with_id(&world, "copy", &id);
    used(&world, &copy);
    ok(std::fs::remove_dir_all(&old));
    world.request.leave_vms = true;

    // when
    let why = why_not(world.done(&mut launchd));

    // then
    assert_eq!(why, Refusal::SameIdInAFormerFolder { other: copy });
    assert_eq!(given_up(&world, &id), Vec::<String>::new());
}

#[test]
fn should_go_through_without_the_flag_when_the_given_up_folders_path_holds_a_file() {
    // given: a command cut before the plist was placed, and a file where the folder was
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, _id) = lost_after_a_move(&mut world, &mut launchd);
    let record = world.request.home.join(RECORD);
    let before = [record, world.plist()].map(|path| (ok(std::fs::read(&path)), path));
    world.request.leave_vms = true;
    ok(world.install(&mut launchd));
    for (bytes, path) in &before {
        ok(std::fs::write(path, bytes));
    }
    write(&old, "", 0o600);
    world.request.leave_vms = false;

    // when
    let done = world.done(&mut Fake::default());

    // then
    assert!(done.is_ok(), "{done:?}");
}

fn write_over(path: &Path, text: &str) {
    ok(std::fs::write(path, text));
}

// The config edits after a folder was given up, which `formal/recovery.qnt` does not have (it
// has two folders, one state directory and no uninstall).

/// A former folder lost and given up, and a run of the new folder since. Returns both and the
/// lost one's id.
fn given_up_after_a_move(world: &mut World, launchd: &mut Fake) -> (PathBuf, PathBuf, String) {
    let (old, id) = lost_after_a_move(world, launchd);
    let new = world.dir.path().join("tart-new");
    world.request.leave_vms = true;
    ok(world.install(launchd));
    world.request.leave_vms = false;
    used(world, &new);
    (old, new, id)
}

#[test]
fn should_leave_the_given_up_folder_alone_when_tart_home_moves_to_a_third_folder() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (_old, new, id) = given_up_after_a_move(&mut world, &mut launchd);
    let third = folder_with_id(&world, "third", &"c".repeat(32));
    configure_tart_home(&world, &third);
    world.ask_for_another_config();

    // when
    ok(world.install(&mut launchd));
    used(&world, &third);

    // then: the second folder is looked into, the given-up one is not
    assert_eq!(looked_into(&world, &third), [new]);
    assert_eq!(given_up(&world, &id), ["mf-a", "mf-b"]);
}

#[test]
fn should_look_into_the_path_again_when_another_disk_is_at_a_given_up_path() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, new, id) = given_up_after_a_move(&mut world, &mut launchd);
    let other = folder_with_id(&world, "state/tart", &"d".repeat(32));
    assert_eq!(other, old);

    // when: a run uses that path, and leaves it
    used(&world, &other);
    let in_use = homes_read(&world, &other).current;
    used(&world, &new);

    // then: it is another folder, looked into; the names stay with the lost one's id
    assert_eq!(in_use, Some("d".repeat(32)));
    assert_eq!(looked_into(&world, &new), [old]);
    assert_eq!(given_up(&world, &id), ["mf-a", "mf-b"]);
}

#[test]
fn should_give_nothing_up_in_another_state_directory_when_a_folder_was_given_up() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (_old, new, _id) = given_up_after_a_move(&mut world, &mut launchd);
    let history = ok(places::read(&world.request.home, world.request.uid)).expect("a history");

    // when
    let elsewhere = world.dir.path().join("state-new");
    let homes = places::homes(&history, &elsewhere, &new, HOST);

    // then: what a VM of the lost folder is called there, nothing knows
    assert_eq!(homes.abandoned, []);
    assert_eq!(homes.older, []);
}

#[test]
fn should_keep_the_first_folders_names_when_a_second_is_given_up_while_the_first_is_in_use() {
    // given: the first set back as `tart_home` and used, the second then gone
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, new, id) = given_up_after_a_move(&mut world, &mut launchd);
    let back = folder_with_id(&world, "state/tart", &id);
    assert_eq!(back, old);
    write(
        &back.join("mayfly-epoch-floor.json"),
        r#"{"v":1,"epoch":1}"#,
        0o600,
    );
    configure_tart_home(&world, &back);
    world.ask_for_another_config();
    ok(world.install(&mut launchd));
    used(&world, &back);
    let second = id_in(&new);
    let record = world.state().join("images").join("bases.json");
    let registry = ok(std::fs::read_to_string(&record));
    let registry = registry
        .replace(&id, &second)
        .replace(r#""mf-a":null,"mf-b":null"#, r#""mf-c":null"#);
    write_over(&record, &registry);
    ok(std::fs::remove_dir_all(&new));
    world.request.leave_vms = true;

    // when
    let done = ok(world.done(&mut launchd));

    // then: each folder keeps its own names, and the second is looked into no more
    assert_eq!(done.given_up.len(), 1);
    assert_eq!(given_up(&world, &second), ["mf-c"]);
    let homes = homes_read(&world, &back);
    let kept: Vec<&str> = homes
        .abandoned
        .iter()
        .filter(|home| home.id == id)
        .flat_map(|home| &home.vms)
        .map(|vm| vm.name.as_str())
        .collect();
    assert_eq!(kept, ["mf-a", "mf-b"]);
    assert_eq!(looked_into(&world, &back), Vec::<PathBuf>::new());
}

#[test]
fn should_keep_the_folder_given_up_when_the_service_is_uninstalled_and_installed_again() {
    // given
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (_old, new, id) = given_up_after_a_move(&mut world, &mut launchd);
    world.vms = Ok(0);

    // when
    ok(world.uninstall(&mut launchd));
    world.request.replace = false;
    ok(world.install(&mut launchd));

    // then
    assert_eq!(looked_into(&world, &new), Vec::<PathBuf>::new());
    assert_eq!(given_up(&world, &id), ["mf-a", "mf-b"]);
}

#[test]
fn should_warn_of_a_folder_that_does_not_read_when_an_upgrade_changes_no_place() {
    // given: moved and installed, the former folder's `vms` then leading nowhere
    let mut world = World::new();
    let mut launchd = Fake::default();
    let (old, new) = used_then_moved(&mut world, &mut launchd);
    ok(world.install(&mut launchd));
    used(&world, &new);
    ok(std::fs::remove_dir_all(old.join("vms")));
    ok(std::os::unix::fs::symlink(
        world.dir.path().join("away"),
        old.join("vms"),
    ));

    // when
    let done = ok(world.done(&mut launchd));

    // then
    let said: Vec<_> = done.unmanaged.iter().map(|folder| folder.path()).collect();
    assert_eq!(said, [Some(old.as_path())]);
}
