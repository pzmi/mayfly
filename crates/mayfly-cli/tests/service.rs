//! `mayfly service` and `mayflyd --launchd` black-box (ADR 0095). No test runs `launchctl`:
//! off macOS `service` refuses before it looks for anything.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use mayfly_cli::service::{self, Platform};
use mayfly_composition::paths::PlatformEnv;

fn command(bin: &str) -> Command {
    let mut command = Command::cargo_bin(bin).expect("the binary");
    command
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)));
    command
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[cfg(not(target_os = "macos"))]
#[test]
fn should_refuse_service_commands_when_the_platform_has_no_launchd() {
    // given
    let commands: [&[&str]; 2] = [
        &["--config", "/nowhere", "service", "install"],
        &["service", "uninstall"],
    ];

    for args in commands {
        // when
        let output = command("mayfly").args(args).output().expect("run mayfly");

        // then
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            stderr(&output),
            "mayfly: `service` installs a launchd LaunchAgent, on macOS only\n"
        );
    }
}

#[test]
fn should_exit_64_when_a_service_command_is_incomplete_or_has_more() {
    // given
    let commands: [&[&str]; 4] = [
        &["service", "install"],
        &["service", "remove"],
        &["--config", "/c", "service", "uninstall"],
        &["--config", "/c", "service", "install", "--force"],
    ];

    for args in commands {
        // when
        let output = command("mayfly").args(args).output().expect("run mayfly");

        // then
        assert_eq!(output.status.code(), Some(64), "{args:?}");
        assert!(stderr(&output).starts_with("usage: mayfly --config"));
    }
}

#[test]
fn should_exit_0_under_launchd_when_the_configuration_is_refused() {
    // given: a configuration that does not load, and a `tart` for mayflyd to find
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join("config.toml");
    std::fs::write(&config, "schema_version = 9\n").expect("the config");
    let tart = dir.path().join("tart");
    std::fs::write(&tart, "").expect("tart");
    std::fs::set_permissions(&tart, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("executable");
    let run = |flags: &[&str]| {
        command("mayflyd")
            .env("PATH", dir.path())
            .env("HOME", dir.path())
            .arg("--config")
            .arg(&config)
            .args(flags)
            .output()
            .expect("run mayflyd")
    };

    // when
    let (by_hand, service) = (run(&[]), run(&["--launchd"]));

    // then
    assert_eq!(by_hand.status.code(), Some(78), "{}", stderr(&by_hand));
    assert!(!stderr(&by_hand).contains("launchd will not"));
    assert_eq!(service.status.code(), Some(0), "{}", stderr(&service));
    assert!(
        stderr(&service).contains("a restart would not mend this (exit 78 without --launchd)"),
        "{}",
        stderr(&service)
    );
}

/// A home, a configuration `mayflyd` accepts, the three programs, and a `launchctl` script that
/// keeps what is loaded in a file.
struct Service {
    dir: tempfile::TempDir,
    platform: Platform,
}

impl Service {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        set_mode(dir.path(), 0o700);
        for name in ["home", "bin", "state"] {
            std::fs::create_dir(dir.path().join(name)).expect(name);
            set_mode(&dir.path().join(name), 0o700);
        }
        let repository = "127.0.0.1/mayfly/runner";
        let manifest = dir.path().join("lin.toml");
        write(
            &manifest,
            &format!(
                "schema = 1\nprovider = \"tart\"\nos = \"linux\"\narch = \"arm64\"\nsource = \"{repository}@sha256:{}\"\nrevision = 1\n\n[runner]\nversion = \"2.330.0\"\nsha256 = \"{}\"\n\n[launcher]\nsha256 = \"{}\"\n\n[capabilities]\nguest_agent = true\n",
                "a".repeat(64),
                "c".repeat(64),
                "d".repeat(64)
            ),
            0o644,
        );
        let state = dir.path().join("state");
        write(
            &dir.path().join("config.toml"),
            &format!(
                "schema_version = 1\nstate_dir = \"{state}\"\n\n[github]\norganisation = \"example-org\"\napp_client_id = \"Iv1.0123456789abcdef\"\ninstallation_id = 1\nprivate_key = \"file:{state}/app.pem\"\n\n[images]\nrepository = \"{repository}\"\n\n[[pools]]\nallowed_repositories = [\"example-org/app\"]\nname = \"lin\"\ntier = \"trusted\"\nimage_manifest = \"{manifest}\"\nguest_os = \"linux\"\ncpu = 2\nmemory_mib = 4096\nmax_running = 2\n",
                state = state.display(),
                manifest = manifest.display()
            ),
            0o644,
        );
        let bin = dir.path().join("bin");
        for name in ["mayflyd", "mayfly", "tart"] {
            write(&bin.join(name), "", 0o755);
        }
        let launchers = dir.path().join(mayfly_composition::guest_launchers::FOLDER);
        mayfly_testkit_shared::world::shipped_launchers(&launchers).expect("launchers");
        let launchctl = bin.join("launchctl");
        write(
            &launchctl,
            &format!(
                "#!/bin/sh\ncase \"$1\" in\nprint) [ -e '{loaded}' ] || exit 113 ;;\nbootstrap) : > '{loaded}' ;;\nbootout) /bin/rm '{loaded}' ;;\nesac\n",
                loaded = dir.path().join("loaded").display()
            ),
            0o755,
        );
        let platform = Platform {
            supported: true,
            path: Some(bin.clone().into_os_string()),
            program: Some(bin.join("mayfly")),
            // never root, whose files any user may run
            uid: match mayfly_composition::trusted_file::effective_uid() {
                0 => 501,
                own => own,
            },
            launchctl,
            start_looks: 1,
        };
        Self { dir, platform }
    }

    fn env(&self) -> PlatformEnv {
        PlatformEnv {
            home: Some(self.dir.path().join("home")),
            ..PlatformEnv::default()
        }
    }

    fn install(&self, replace: bool) -> (u8, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let config = self.dir.path().join("config.toml");
        let code = service::install(
            &self.platform,
            config,
            replace,
            false,
            &self.env(),
            &mut out,
            &mut err,
        );
        out.extend(err);
        (code, String::from_utf8_lossy(&out).into_owned())
    }

    fn uninstall(&self) -> (u8, String) {
        self.uninstall_with(true)
    }

    fn uninstall_with(&self, leave_vms: bool) -> (u8, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = service::uninstall(&self.platform, leave_vms, &self.env(), &mut out, &mut err);
        out.extend(err);
        (code, String::from_utf8_lossy(&out).into_owned())
    }

    fn plist(&self) -> PathBuf {
        mayfly_composition::service::plist_path(&self.dir.path().join("home"))
    }
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

fn write(path: &Path, text: &str, mode: u32) {
    std::fs::write(path, text).expect("write");
    set_mode(path, mode);
}

#[test]
fn should_say_what_it_did_when_the_service_is_installed_and_removed() {
    // given
    let service = Service::new();

    // when
    let installed = service.install(false);
    // the daemon the next install finds: a listener where the configuration puts its socket
    let state = service.dir.path().join("state");
    std::fs::create_dir_all(&state).expect("state");
    set_mode(&state, 0o700);
    let _daemon = std::os::unix::net::UnixListener::bind(state.join("mayfly.sock")).expect("bind");
    let again = service.install(false);
    drop(_daemon);
    let refused = service.uninstall_with(false);
    let removed = service.uninstall();
    let nothing = service.uninstall();

    // then
    assert_eq!(installed.0, 0, "{}", installed.1);
    assert!(
        installed.1.contains(": installed and loaded\n"),
        "{}",
        installed.1
    );
    assert!(
        installed.1.contains("log (not rotated): "),
        "{}",
        installed.1
    );
    let kickstart = format!(
        "launchctl kickstart gui/{}/io.github.pzmi.mayfly",
        service.platform.uid
    );
    for said in [
        "mayflyd was NOT seen running",
        kickstart.as_str(),
        "check it: mayfly --config '",
    ] {
        assert!(installed.1.contains(said), "{}", installed.1);
    }
    assert!(
        again.1.contains("already installed as asked"),
        "{}",
        again.1
    );
    assert!(again.1.contains("something answers on "), "{}", again.1);
    assert_eq!(refused.0, 1, "{}", refused.1);
    assert!(refused.1.contains("--leave-vms"), "{}", refused.1);
    assert_eq!(removed.0, 0, "{}", removed.1);
    assert!(removed.1.contains("VMs that were running are left running"));
    assert!(installed.1.contains("  state: "), "{}", installed.1);
    assert_eq!(
        nothing,
        (
            0,
            "io.github.pzmi.mayfly: not installed: nothing to remove\n".to_owned()
        )
    );
}

#[test]
fn should_leave_a_loaded_job_and_say_so_when_the_plist_is_gone() {
    // given: installed, then the plist removed by hand
    let service = Service::new();
    service.install(false);
    std::fs::remove_file(service.plist()).expect("remove");

    // when
    let (code, text) = service.uninstall();

    // then
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("plist was already gone"), "{text}");
    assert!(text.contains("launchctl bootout gui/"), "{text}");
}

#[test]
fn should_refuse_and_say_why_when_something_is_in_the_way() {
    // given: a plist that is not mayfly's, and a platform without each thing in turn
    let service = Service::new();
    std::fs::create_dir_all(service.plist().parent().expect("LaunchAgents")).expect("mkdir");
    write(&service.plist(), "theirs", 0o644);
    let foreign = (service.install(true), service.uninstall());
    let without = |change: fn(&mut Platform)| {
        let mut service = Service::new();
        change(&mut service.platform);
        service.install(false)
    };

    // when
    let no_tart = without(|p| p.path = None);
    let no_program = without(|p| p.program = None);
    let elsewhere = without(|p| p.supported = false);

    // then
    for (code, text) in [foreign.0, foreign.1] {
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("did not write"), "{text}");
    }
    assert!(no_tart.1.contains("no executable `tart`"), "{}", no_tart.1);
    assert!(
        no_program.1.contains("cannot tell where"),
        "{}",
        no_program.1
    );
    assert!(elsewhere.1.contains("on macOS only"), "{}", elsewhere.1);
}

#[test]
fn should_refuse_when_home_is_not_an_absolute_path() {
    // given
    let service = Service::new();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let env = PlatformEnv::default();
    let config = service.dir.path().join("config.toml");

    // when
    let installed = service::install(
        &service.platform,
        config,
        false,
        false,
        &env,
        &mut out,
        &mut err,
    );
    let removed = service::uninstall(&service.platform, false, &env, &mut out, &mut err);

    // then
    assert_eq!((installed, removed), (1, 1));
    assert_eq!(
        String::from_utf8_lossy(&err),
        "mayfly: HOME is not set to an absolute path\n".repeat(2)
    );
}

/// The arguments the plist gives `mayflyd`, without the program itself.
fn arguments(plist: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(plist).expect("the plist");
    let (_, after) = text.split_once("<array>").expect("ProgramArguments");
    let (array, _) = after.split_once("</array>").expect("its end");
    array
        .lines()
        .filter_map(|line| line.trim().strip_prefix("<string>"))
        .filter_map(|line| line.strip_suffix("</string>"))
        .skip(1)
        .map(str::to_owned)
        .collect()
}

#[test]
fn should_start_nothing_when_the_configuration_has_left_the_installed_places() {
    // given: installed, then one place at a time moved: `state_dir` or `tart_home` edited
    let service = Service::new();
    service.install(false);
    let config = service.dir.path().join("config.toml");
    let old = service.dir.path().join("state");
    let new = service.dir.path().join("state2");
    let text = std::fs::read_to_string(&config).expect("the config");
    let another_state = text.replace(
        &format!("state_dir = \"{}\"", old.display()),
        &format!("state_dir = \"{}\"", new.display()),
    );
    let another_home = service.dir.path().join("tart2");
    let another_tart_home = format!(
        "{text}\n[provider]\ntart_home = \"{}\"\n",
        another_home.display()
    );
    let installed = arguments(&service.plist());
    let restart = |edited: &str, args: &[String]| {
        write(&config, edited, 0o644);
        command("mayflyd")
            .env("PATH", service.dir.path().join("bin"))
            .env("HOME", service.dir.path().join("home"))
            .args(args)
            .output()
            .expect("run mayflyd")
    };

    // when
    let restarted = [
        restart(&another_tart_home, &installed),
        restart(&another_state, &installed),
    ];
    let removed = service.uninstall_with(false);

    // then: a proven refusal that names the way out, with nothing made in the new place
    for restarted in &restarted {
        let said = stderr(restarted);
        assert_eq!(restarted.status.code(), Some(0), "{said}");
        assert!(
            said.contains("the service was installed for state_dir "),
            "{said}"
        );
        assert!(said.contains("service install --replace"), "{said}");
        assert!(said.contains("(exit 78 without --launchd)"), "{said}");
    }
    assert!(!new.exists() && !another_home.exists());
    assert!(!old.join("mayfly.lock").exists());
    // and uninstall, with nothing answering in the old place, changes nothing and says where
    assert_eq!(removed.0, 1, "{}", removed.1);
    assert!(
        removed.1.contains(&format!(
            "--socket '{}' host drain",
            old.join("mayfly.sock").display()
        )),
        "{}",
        removed.1
    );
    assert!(service.plist().exists());
}

#[test]
fn should_name_the_installed_socket_when_the_configurations_does_not_answer() {
    // given: installed, then `state_dir` edited, and no daemon anywhere
    let service = Service::new();
    service.install(false);
    let config = service.dir.path().join("config.toml");
    let text = std::fs::read_to_string(&config).expect("the config");
    let old = service.dir.path().join("state");
    let ask = |named: &[&str]| {
        command("mayfly")
            .env("HOME", service.dir.path().join("home"))
            .arg("--config")
            .arg(&config)
            .args(named)
            .arg("status")
            .output()
            .expect("run mayfly")
    };

    // when
    let same = ask(&[]);
    write(
        &config,
        &text.replace(
            &format!("state_dir = \"{}\"", old.display()),
            &format!("state_dir = \"{}2\"", old.display()),
        ),
        0o644,
    );
    let moved = ask(&[]);
    // a socket the operator named is theirs to answer for
    let elsewhere = service.dir.path().join("none.sock");
    let named = ask(&["--socket", &elsewhere.display().to_string()]);

    // then
    let said = format!(
        "if you meant the installed service, it is on record for another socket: --socket '{}'",
        old.join("mayfly.sock").display()
    );
    assert_eq!(same.status.code(), Some(69), "{}", stderr(&same));
    assert!(!stderr(&same).contains("on record"), "{}", stderr(&same));
    assert_eq!(moved.status.code(), Some(69), "{}", stderr(&moved));
    assert!(stderr(&moved).contains(&said), "{}", stderr(&moved));
    assert_eq!(named.status.code(), Some(69), "{}", stderr(&named));
    assert!(!stderr(&named).contains("on record"), "{}", stderr(&named));
}

/// Every file below `folder`, by its path in it.
fn files(folder: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(next) = folders.pop() {
        for entry in std::fs::read_dir(&next).expect("a folder") {
            let path = entry.expect("an entry").path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let path = path.strip_prefix(folder).expect("below it");
                found.push(path.display().to_string());
            }
        }
    }
    found.sort();
    found
}

#[test]
fn should_leave_only_the_files_hw01_removes_when_the_service_is_gone() {
    // given: the service as the part `service` of `cargo xtask hw01` installs it, over the fake `tart`
    let service = Service::new();
    let folder = service.dir.path();
    let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/hw01");
    for (from, to) in [
        ("service.toml", "config.toml"),
        ("service-image.toml", "image.toml"),
    ] {
        let held = std::fs::read_to_string(templates.join(from))
            .expect("the template")
            .replace("@SVC@", &folder.display().to_string())
            .replace("@METRICS@", "0");
        write(&folder.join(to), &held, 0o600);
    }
    write(&folder.join("app.pem"), "no key\n", 0o600);
    std::fs::create_dir(folder.join("s")).expect("the state directory");
    set_mode(&folder.join("s"), 0o700);
    let profile = Path::new(env!("CARGO_BIN_EXE_mayflyd")).parent();
    let fake = profile.expect("the profile's folder").join("tart");
    std::fs::copy(&fake, folder.join("bin/tart")).expect("`cargo build -p mayfly-fake-tart`");

    // when
    let (code, said) = service.install(false);
    let mut mayflyd = std::process::Command::new(env!("CARGO_BIN_EXE_mayflyd"))
        .env_clear()
        .env("PATH", folder.join("bin"))
        .env("HOME", folder.join("home"))
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .args(arguments(&service.plist()))
        .arg("--guest-launchers")
        .arg(folder.join(mayfly_composition::guest_launchers::FOLDER))
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("start mayflyd");
    let mut ready = String::new();
    let mut stdout = std::io::BufReader::new(mayflyd.stdout.take().expect("stdout"));
    let read = std::io::BufRead::read_line(&mut stdout, &mut ready);
    let _ended = mayflyd.kill().and_then(|()| mayflyd.wait());
    let installed = files(&folder.join("home"));
    let removed = service.uninstall();
    let left = files(&folder.join("home"));

    // then: a file more is one more for hw01's `Places` (tools/xtask/src/hw01/service.rs) and for
    // doc/hw01.md. The log, which launchd makes, is not here
    assert_eq!(code, 0, "{said}");
    assert!(
        read.is_ok() && ready.starts_with("mayflyd ready "),
        "{ready}"
    );
    assert_eq!(
        installed,
        [
            "Library/Application Support/mayfly/places.json",
            "Library/Application Support/mayfly/places.lock",
            "Library/Application Support/mayfly/service.json",
            "Library/LaunchAgents/io.github.pzmi.mayfly.plist",
        ]
    );
    assert_eq!(removed.0, 0, "{}", removed.1);
    assert_eq!(left, installed[..2]);
}
