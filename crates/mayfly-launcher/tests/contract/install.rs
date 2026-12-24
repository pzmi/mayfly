//! `setup` and `install-runner`: what they make, what they refuse and what a failure leaves. `curl`
//! is a script that hands out a prepared package and notes its arguments; `tar` is the machine's.

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::Path;
use std::process::Command;

use mayfly_launcher::{digest, exit};
use rustix::process::{getegid, geteuid};

use crate::support::{MAC, Said, World};

const VERSION: &str = "2.330.0";

/// Copies `package.tar.gz` of the guest's root to the path after `--output`.
const CURL: &str = r#"#!/bin/sh
cd "${0%/usr/bin/curl}" || exit 1
printf '%s\n' "$@" >> curl.args
env > curl.env
while [ "$1" != --output ]; do shift; done
/bin/cp package.tar.gz "$2" 2>/dev/null || { echo "curl: (22) 404" >&2; exit 22; }
"#;

/// Everything `curl` is told but the package's path and the URL. An option less is a fetch held to
/// less: an error page taken for a package, an older TLS, no end.
const CURL_OPTIONS: &str = "-q --fail --silent --show-error --location --proto =https \
    --proto-redir =https --tlsv1.2 --connect-timeout 30 --retry 3 --retry-max-time 60 \
    --max-time 720 --max-filesize 1073741824 --output";

/// A set-up guest whose `curl` hands out a runner that says it is `reported`; with it, the
/// package's SHA-256.
fn world(reported: &str) -> (World, String) {
    let world = World::bare();
    world.program("usr/bin/curl", CURL);
    world.program(
        "usr/bin/tar",
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"${0%/usr/bin/tar}/tar.args\"\nPATH=/usr/bin:/bin exec tar \"$@\"\n",
    );
    world.program("bin/sync", "#!/bin/sh\n: > \"${0%/bin/sync}/synced\"\n");
    world.program("package/run.sh", "#!/bin/sh\necho the installed runner\n");
    world.program(
        "package/bin/Runner.Listener",
        &format!(
            "#!/bin/sh\n: > '{}/listener.ran'\n[ \"$1\" = --version ] && echo {reported}\n",
            world.root().display()
        ),
    );
    let sha256 = pack(&world);
    (world, sha256)
}

/// Packs the guest's `package` directory into what `curl` hands out, and returns its SHA-256.
fn pack(world: &World) -> String {
    let package = world.root().join("package.tar.gz");
    let packed = Command::new("tar")
        .arg("-czf")
        .arg(&package)
        .arg("-C")
        .arg(world.root().join("package"))
        .arg(".")
        .status()
        .expect("tar runs");
    assert!(packed.success());
    digest::sha256_of(&package).expect("a digest")
}

fn install(world: &World, sha256: &str) -> Said {
    world.exec(&["install-runner", VERSION, sha256], b"")
}

/// Whether an install left its working directory.
fn staged(world: &World) -> bool {
    fs::read_dir(world.root().join("usr/local/var/mayfly"))
        .expect("the launcher's directory")
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with("install"))
}

/// The arguments noted in `file`, one per line.
fn arguments(world: &World, file: &str) -> Vec<String> {
    fs::read_to_string(world.root().join(file))
        .expect("the arguments")
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn should_install_a_runner_that_a_launch_starts_when_the_package_is_the_pinned_one() {
    // given
    let (world, sha256) = world(VERSION);

    // when
    let said = install(&world, &sha256);
    let launched = world.launch("config");
    world.wait_exit();

    // then
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(said.stdout, "{\"v\":1,\"runner_version\":\"2.330.0\"}\n");
    assert_eq!(launched.code, 0, "{}", launched.stderr);
    assert_eq!(
        world.status(),
        "{\"v\":1,\"state\":\"exited\",\"code\":0}\n"
    );
    assert_eq!(
        world.exec(&["diagnostics"], b"").stdout,
        "the installed runner\n"
    );
    assert!(world.root().join("synced").exists());
    assert!(!staged(&world));
}

#[test]
fn should_fetch_only_over_https_from_the_runner_s_releases_when_installing() {
    // given
    let (world, sha256) = world(VERSION);

    // when: with a variable that curl would take a proxy from
    let output = world
        .command(&["install-runner", VERSION, &sha256])
        .env("https_proxy", "http://127.0.0.1:9")
        .output()
        .expect("it runs");

    // then
    let curl = arguments(&world, "curl.args");
    let tar = arguments(&world, "tar.args");
    let environment = fs::read_to_string(world.root().join("curl.env")).expect("the environment");
    let (fixed, varying) = curl.split_at(curl.len() - 2);
    let (package, url) = (&varying[0], &varying[1]);
    let tree = package.replace("package.tar.gz", "runner");
    assert!(output.status.success());
    assert_eq!(fixed.join(" "), CURL_OPTIONS);
    assert!(
        url.starts_with(
            "https://github.com/actions/runner/releases/download/v2.330.0/actions-runner-"
        ) && url.ends_with("-2.330.0.tar.gz"),
        "{url}"
    );
    assert_eq!(tar, ["-xzf", package, "-C", &tree, "--no-same-owner"]);
    assert!(!environment.contains("proxy"), "{environment}");
}

#[test]
fn should_leave_the_old_runner_when_an_install_fails() {
    // given: a guest with a runner, and for each step a package that fails there
    let (good, sha256) = world(VERSION);
    let (other_version, other_sha256) = world("2.329.0");
    let (broken, _) = world(VERSION);
    fs::write(broken.root().join("package.tar.gz"), "no archive").expect("written");
    let broken_sha256 = digest::sha256_of(&broken.root().join("package.tar.gz")).expect("a digest");
    let (absent, _) = world(VERSION);
    fs::remove_file(absent.root().join("package.tar.gz")).expect("removed");
    let (dead, _) = world(VERSION);
    dead.program("package/bin/Runner.Listener", "#!/bin/sh\nexit 134\n");
    let dead_sha256 = pack(&dead);
    let wrong = "0".repeat(64);
    let cases = [
        (&absent, &sha256, exit::FETCH),
        (&good, &wrong, exit::CHECKSUM),
        (&broken, &broken_sha256, exit::UNPACK),
        (&other_version, &other_sha256, exit::VERSION),
        (&dead, &dead_sha256, exit::VERSION),
    ];

    for (world, sha256, code) in cases {
        world.file("usr/local/var/mayfly/runner/old", "");

        // when
        let said = install(world, sha256);

        // then
        assert_eq!(said.code, i32::from(code), "{}", said.stderr);
        assert_eq!(said.stdout, "");
        assert!(world.runner("old").exists(), "{code}");
        assert!(!world.runner("run.sh").exists(), "{code}");
        assert!(!staged(world), "{code}");
        // the pinned checksum comes before the package is touched
        let touched = ["tar.args", "listener.ran"].map(|trace| world.root().join(trace).exists());
        if [exit::FETCH, exit::CHECKSUM].contains(&code) {
            assert_eq!(touched, [false, false], "{code}");
        }
    }
}

#[test]
fn should_replace_the_old_runner_when_installing_again() {
    // given: the rests of an install that was cut off, too
    let (world, sha256) = world(VERSION);
    let first = install(&world, &sha256);
    world.file("usr/local/var/mayfly/runner/old", "");
    world.file("usr/local/var/mayfly/install.tmp.1/runner/rest", "");

    // when
    let second = install(&world, &sha256);

    // then
    assert_eq!((first.code, second.code), (0, 0), "{}", second.stderr);
    assert!(world.runner("run.sh").exists());
    assert!(!world.runner("old").exists() && !world.runner("rest").exists());
    assert!(!staged(&world));
    let mut packages = arguments(&world, "curl.args");
    packages.retain(|arg| arg.ends_with("/package.tar.gz"));
    assert_eq!(packages.len(), 2);
    assert_ne!(
        packages[0], packages[1],
        "each install has a place of its own"
    );
}

#[test]
fn should_fetch_nothing_when_the_pins_are_malformed_or_the_guest_is_used() {
    // given
    let (world, sha256) = world(VERSION);
    let malformed = [
        ["latest", sha256.as_str()],
        ["2.330.0/../x", &sha256],
        [VERSION, "latest"],
    ]
    .map(|[version, sum]| world.exec(&["install-runner", version, sum], b"").code);

    // when: a guest whose runner was launched, also one whose marker someone removed
    let used = ["launched", "exit"].map(|trace| {
        fs::write(world.state(trace), "0\n").expect("a trace");
        let said = install(&world, &sha256);
        fs::remove_file(world.state(trace)).expect("removed");
        said.code
    });

    // then
    assert_eq!(malformed, [i32::from(exit::USAGE); 3]);
    assert_eq!(used, [i32::from(exit::USED); 2]);
    assert!(!world.root().join("curl.args").exists());
}

#[test]
fn should_refuse_to_install_when_a_launch_is_under_way() {
    // given
    let (world, sha256) = world(VERSION);
    world.program("usr/local/var/mayfly/runner/run.sh", "#!/bin/sh\n");
    let mut launch = world.start(&[]);
    launch.send(format!("n {MAC} 6\n").as_bytes());
    let answer = launch.line();

    // when
    let said = install(&world, &sha256);
    let launch = launch.end();

    // then
    assert_eq!(answer, format!("ok n {MAC}\n"));
    assert_eq!(said.code, i32::from(exit::INTERNAL), "{}", said.stderr);
    assert_eq!(launch.code, i32::from(exit::NO_CONFIG));
    assert!(!world.root().join("curl.args").exists());
}

fn facts(path: &Path) -> (bool, u32, u32, u32) {
    let meta = fs::symlink_metadata(path).expect("it is there");
    (meta.is_dir(), meta.uid(), meta.gid(), meta.mode() & 0o7777)
}

#[test]
fn should_give_the_directories_to_the_user_when_set_up() {
    // given: root gives them to another user, anyone else only to itself; one is there already
    let world = World::unprepared();
    let home = world.root().join("usr/local/var/mayfly");
    fs::create_dir_all(home.join("state")).expect("directories");
    fs::set_permissions(home.join("state"), fs::Permissions::from_mode(0o777)).expect("open");
    let (uid, gid) = if geteuid().is_root() {
        (4242, 4343)
    } else {
        (geteuid().as_raw(), getegid().as_raw())
    };
    let args = ["setup", &uid.to_string(), &gid.to_string()];

    // when: twice, as after a cut-off first time
    let first = world.exec(&args, b"");
    let second = world.exec(&args, b"");

    // then
    let version = world.exec(&["version"], b"").stdout;
    assert_eq!((first.code, second.code), (0, 0), "{}", second.stderr);
    assert_eq!([first.stdout, second.stdout], [version.clone(), version]);
    assert_eq!(facts(&home), (true, uid, gid, 0o755));
    assert_eq!(facts(&home.join("runner")), (true, uid, gid, 0o755));
    assert_eq!(facts(&home.join("state")), (true, uid, gid, 0o700));
    assert_eq!(facts(&world.launcher()).1, geteuid().as_raw());
}

#[test]
fn should_refuse_a_link_when_setting_up() {
    // given
    let linked = |name: &str| {
        let world = World::unprepared();
        let elsewhere = world.root().join("elsewhere");
        fs::create_dir(&elsewhere).expect("a directory");
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o711)).expect("a mode");
        let path = format!("usr/local/var/{name}");
        let path = world.root().join(path.trim_end_matches('/'));
        fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
        symlink(&elsewhere, &path).expect("a link");
        (world, elsewhere)
    };

    for name in ["", "mayfly", "mayfly/runner", "mayfly/state"] {
        let (world, elsewhere) = linked(name);

        // when
        let said = world.set_up();

        // then
        assert_eq!(said.code, i32::from(exit::INTERNAL), "{name}");
        assert_eq!(said.stdout, "", "{name}");
        assert_eq!(facts(&elsewhere).3, 0o711, "{name}");
        assert!(
            fs::read_dir(&elsewhere)
                .expect("a directory")
                .next()
                .is_none(),
            "{name}"
        );
    }
}

#[test]
fn should_let_the_user_in_when_the_umask_is_strict() {
    // given: a guest with no `/usr/local/var`, and one whose own is closed
    let worlds = [World::unprepared(), World::unprepared()];
    let var = worlds.each_ref().map(|w| w.root().join("usr/local/var"));
    fs::create_dir(&var[1]).expect("a directory");
    fs::set_permissions(&var[1], fs::Permissions::from_mode(0o711)).expect("a mode");
    let (uid, gid) = (geteuid().as_raw(), getegid().as_raw());

    // when
    let codes = worlds.each_ref().map(|world| {
        Command::new("/bin/sh")
            .args(["-c", "umask 077; exec \"$0\" setup \"$1\" \"$2\""])
            .arg(world.launcher())
            .args([uid.to_string(), gid.to_string()])
            .env_clear()
            .stdout(std::process::Stdio::null())
            .status()
            .expect("it runs")
            .code()
    });

    // then: only what was there keeps its mode
    assert_eq!(codes, [Some(0), Some(0)]);
    assert_eq!(var.each_ref().map(|path| facts(path).3), [0o755, 0o711]);
    assert_eq!(facts(&var[0].join("mayfly")).3, 0o755);
}

#[test]
fn should_refuse_a_used_guest_when_setting_up() {
    for trace in ["launched", "exit", "runner.log"] {
        // given
        let world = World::bare();
        fs::write(world.state(trace), "").expect("a trace");

        // when
        let said = world.set_up();

        // then
        assert_eq!(said.code, i32::from(exit::USED), "{trace}");
        assert_eq!(said.stdout, "", "{trace}");
        assert!(said.stderr.contains("cannot be a base"), "{}", said.stderr);
        assert!(said.stderr.contains(trace), "{}", said.stderr);
    }
}

#[test]
fn should_make_nothing_when_an_id_is_malformed() {
    // given
    let world = World::unprepared();

    // when
    let codes = [["root", "0"], ["0", ""], ["-1", "0"], ["4294967295", "0"]]
        .map(|[uid, gid]| world.exec(&["setup", uid, gid], b"").code);

    // then
    assert_eq!(codes, [i32::from(exit::USAGE); 4]);
    assert!(!world.root().join("usr/local/var").exists());
}
