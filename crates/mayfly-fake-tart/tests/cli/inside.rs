//! Guests with files of their own (`src/inside.rs`): the launcher put into a guest, the copy a clone
//! gets, and a launcher that really runs. The launcher here is a script of the test's: the fake
//! shares nothing with mayfly's.

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::PathBuf;

use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::support::{Fake, Ran};

const LAUNCHER: &str = "/usr/local/libexec/mayfly/launcher";
const NEW: &str = "/usr/local/libexec/mayfly/launcher.new";
const SUDO: &[&str] = &["/usr/bin/sudo", "-n"];

/// A home whose guests are `inside`, with the VM `base` running.
fn fake(inside: &str) -> Fake {
    let fake = Fake::new();
    fake.detached();
    fs::write(fake.home().join("guest.toml"), inside).expect("guest.toml");
    assert_eq!(fake.tart(&["create", "base", "--linux"]).code(), Some(0));
    assert_eq!(fake.tart(&["run", "base"]).code(), Some(0));
    fake
}

fn exec(fake: &Fake, vm: &str, argv: &[&[&str]]) -> Ran {
    let argv = [&["exec", vm], argv.concat().as_slice()].concat();
    fake.tart(&argv)
}

fn exec_with(fake: &Fake, vm: &str, argv: &[&[&str]], stdin: &[u8]) -> Ran {
    let argv = [&["exec", "-i", vm], argv.concat().as_slice()].concat();
    fake.tart_with_stdin(&argv, stdin)
}

/// Puts `launcher` into `vm` the way mayfly does, and returns the answer of its `setup`.
fn inject(fake: &Fake, vm: &str, launcher: &[u8]) -> Ran {
    let steps = [
        exec(
            fake,
            vm,
            &[SUDO, &["/bin/mkdir", "-p", "/usr/local/libexec/mayfly"]],
        ),
        exec_with(
            fake,
            vm,
            &[SUDO, &["/bin/dd", &format!("of={NEW}")]],
            launcher,
        ),
        exec(fake, vm, &[SUDO, &["/bin/chmod", "0755", NEW]]),
        exec(fake, vm, &[SUDO, &["/bin/mv", "-f", NEW, LAUNCHER]]),
    ];
    for step in steps {
        assert_eq!(step.code(), Some(0), "{}", step.stderr());
    }
    exec(fake, vm, &[SUDO, &[LAUNCHER, "setup", "501", "20"]])
}

fn install_runner(fake: &Fake, vm: &str) -> Ran {
    let sha256 = "0f".repeat(32);
    exec(
        fake,
        vm,
        &[&[LAUNCHER, "install-runner", "2.330.0", &sha256]],
    )
}

fn json(ran: &Ran) -> Value {
    let text = ran.stdout();
    serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("{e}: {text}: {}", ran.stderr()))
}

fn tree(fake: &Fake, vm: &str) -> PathBuf {
    fake.home().join("guests").join(vm)
}

fn hello(fake: &Fake, vm: &str) -> String {
    let mac = fake.vm(vm).expect("the vm")["mac"].clone();
    format!("n {} 6\nconfig", mac.as_str().expect("a MAC"))
}

#[test]
fn should_have_no_launcher_until_one_was_put_into_the_guest_when_images_bring_none() {
    // given
    let fake = fake("launcher = \"absent\"\nuid = 501\ngid = 20\n");

    // when
    let ids = ["-u", "-g"].map(|flag| exec(&fake, "base", &[&["/usr/bin/id", flag]]).stdout());
    let before = exec(&fake, "base", &[&[LAUNCHER, "status"]]);
    let setup = inject(&fake, "base", b"some program");
    let version = exec(&fake, "base", &[&[LAUNCHER, "version"]]);
    let status = exec(&fake, "base", &[&[LAUNCHER, "status"]]);
    let too_early = exec_with(
        &fake,
        "base",
        &[&[LAUNCHER]],
        hello(&fake, "base").as_bytes(),
    );
    let installed = install_runner(&fake, "base");
    let launch = exec_with(
        &fake,
        "base",
        &[&[LAUNCHER]],
        hello(&fake, "base").as_bytes(),
    );
    let used = exec(&fake, "base", &[SUDO, &[LAUNCHER, "setup", "501", "20"]]);

    // then: the answers name the bytes that arrived
    let sha256: String = Sha256::digest(b"some program")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(ids, ["501\n", "20\n"]);
    assert_eq!(before.code(), Some(1));
    assert!(
        before.stderr().contains("no such file"),
        "{}",
        before.stderr()
    );
    assert_eq!(json(&setup)["sha256"], sha256.as_str());
    assert_eq!(json(&version), json(&setup));
    assert_eq!(json(&status)["state"], "none");
    assert_eq!(
        (too_early.code(), too_early.stdout()),
        (Some(70), String::new()),
        "no runner is installed"
    );
    assert_eq!(installed.code(), Some(0), "{}", installed.stderr());
    assert_eq!(launch.code(), Some(0), "{}", launch.stderr());
    assert_eq!(used.code(), Some(14), "a used guest is no base");
}

#[test]
fn should_refuse_each_step_when_the_ones_before_it_are_missing() {
    // given
    let fake = fake("launcher = \"absent\"\nuid = 501\n");
    let dd = &["/bin/dd", &format!("of={LAUNCHER}")];
    let sha256 = "0f".repeat(32);

    // when
    let no_directory = exec_with(&fake, "base", &[SUDO, dd], b"program");
    exec(
        &fake,
        "base",
        &[SUDO, &["/bin/mkdir", "-p", "/usr/local/libexec/mayfly"]],
    );
    let written = exec_with(&fake, "base", &[SUDO, dd], b"program");
    let no_mode = exec(&fake, "base", &[&[LAUNCHER, "version"]]);
    exec(&fake, "base", &[SUDO, &["/bin/chmod", "0755", LAUNCHER]]);
    let launch = exec_with(
        &fake,
        "base",
        &[&[LAUNCHER]],
        // more than a pipe holds: the launcher ends while this is still being written
        &vec![b'x'; 1 << 20],
    );
    let install = exec(
        &fake,
        "base",
        &[&[LAUNCHER, "install-runner", "2.330.0", &sha256]],
    );
    let not_root = exec(&fake, "base", &[&[LAUNCHER, "setup", "501", "20"]]);

    // then
    assert_eq!(no_directory.code(), Some(1));
    assert_eq!(written.code(), Some(0), "{}", written.stderr());
    assert!(
        no_mode.stderr().contains("permission denied"),
        "{}",
        no_mode.stderr()
    );
    assert_eq!(
        [launch.code(), install.code(), not_root.code()],
        [Some(70); 3]
    );
}

#[test]
fn should_change_nothing_when_the_user_is_not_root_or_the_path_leaves_the_guest() {
    // given
    let fake = fake("launcher = \"absent\"\nuid = 501\nsudo = false\n");
    let mkdir = |path| vec!["/bin/mkdir", "-p", path];

    // when
    let plain = exec(&fake, "base", &[&mkdir("/usr/local")]);
    let sudo = exec(&fake, "base", &[SUDO, &mkdir("/usr/local")]);
    fs::write(
        fake.home().join("guest.toml"),
        "launcher = \"absent\"\nuid = 0\n",
    )
    .expect("written");
    let outside = exec(&fake, "base", &[&mkdir("/../escaped")]);
    let root = exec(&fake, "base", &[&mkdir("/usr/local")]);

    // then
    assert!(
        plain.stderr().contains("Permission denied"),
        "{}",
        plain.stderr()
    );
    assert!(
        sudo.stderr().contains("a password is required"),
        "{}",
        sudo.stderr()
    );
    assert_eq!([plain.code(), sudo.code(), outside.code()], [Some(1); 3]);
    assert_eq!(root.code(), Some(0), "{}", root.stderr());
    assert!(!fake.home().join("guests/escaped").exists());
}

#[test]
fn should_follow_no_link_when_a_path_goes_through_one() {
    // given: an image with links out of the guest, to a directory and to a file
    let fake = Fake::new();
    fake.detached();
    fs::write(
        fake.home().join("guest.toml"),
        "launcher = \"absent\"\nuid = 0\n",
    )
    .expect("guest.toml");
    let host = tempfile::tempdir().expect("a directory");
    fs::write(host.path().join("file"), "the host's").expect("a file");
    let image = fake.home().join("image-root");
    fs::create_dir_all(image.join("usr")).expect("directories");
    symlink(host.path(), image.join("usr/local")).expect("a link");
    symlink(host.path().join("file"), image.join("file")).expect("a link");
    fake.tart(&["create", "base"]);
    fake.tart(&["run", "base"]);

    // when
    let refused = [
        exec(
            &fake,
            "base",
            &[&["/bin/mkdir", "-p", "/usr/local/libexec"]],
        ),
        exec_with(&fake, "base", &[&["/bin/dd", "of=/usr/local/new"]], b"x"),
        exec_with(&fake, "base", &[&["/bin/dd", "of=/file"]], b"x"),
        exec(&fake, "base", &[&["/bin/chmod", "0000", "/file"]]),
        exec(
            &fake,
            "base",
            &[&["/bin/mv", "-f", "/usr/local/file", "/x"]],
        ),
        exec(
            &fake,
            "base",
            &[&["/bin/mv", "-f", "/file", "/usr/local/x"]],
        ),
        exec(&fake, "base", &[&[LAUNCHER, "status"]]),
    ];
    let moved = exec(&fake, "base", &[&["/bin/mv", "-f", "/file", "/moved"]]);

    // then: nothing of the host's changed, and `mv` moved the link itself
    for ran in refused {
        assert_eq!(ran.code(), Some(99), "{}", ran.stderr());
        assert!(ran.stderr().contains("through a link"), "{}", ran.stderr());
    }
    assert_eq!(moved.code(), Some(0), "{}", moved.stderr());
    assert!(tree(&fake, "base").join("moved").is_symlink());
    let left: Vec<_> = fs::read_dir(host.path())
        .expect("the directory")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    assert_eq!(left, ["file"]);
    let file = fs::read_to_string(host.path().join("file")).expect("the file");
    assert_eq!(file, "the host's");
    let mode = fs::metadata(host.path().join("file")).expect("the file");
    assert_ne!(mode.permissions().mode() & 0o777, 0);
}

#[test]
fn should_remove_a_file_or_a_link_and_tell_a_directory_when_asked() {
    // given: a link out of the guest and a directory
    let fake = Fake::new();
    fake.detached();
    let settings = "launcher = \"absent\"\nuid = 0\n";
    fs::write(fake.home().join("guest.toml"), settings).expect("guest.toml");
    let host = tempfile::tempdir().expect("a directory");
    let kept = host.path().join("file");
    fs::write(&kept, "the host's").expect("a file");
    let image = fake.home().join("image-root");
    fs::create_dir_all(image.join("opt")).expect("a directory");
    symlink(&kept, image.join("opt/link")).expect("a link");
    fake.tart(&["create", "base"]);
    fake.tart(&["run", "base"]);
    let run = |argv: &[&str]| exec(&fake, "base", &[argv]).code();

    // when
    let removed = run(&["/bin/rm", "-f", "/opt/link"]);
    let absent = run(&["/bin/rm", "-f", "/opt/link"]);
    let directory = run(&["/bin/rm", "-f", "/opt"]);
    let tested = ["/bin/test", "/usr/bin/test"]
        .map(|test| ["/opt", "/opt/none"].map(|path| run(&[test, "!", "-d", path])));
    let owned = ["/usr/sbin/chown", "/bin/chown"].map(|chown| run(&[chown, "0:0", "/opt"]));
    let none = run(&["/bin/chown", "0:0", "/opt", "/opt/none"]);

    // then
    assert_eq!([removed, absent, directory], [Some(0), Some(0), Some(1)]);
    assert_eq!(tested, [[Some(1), Some(0)]; 2]);
    assert_eq!((owned, none), ([Some(0); 2], Some(1)));
    assert!(!tree(&fake, "base").join("opt/link").is_symlink());
    assert_eq!(fs::read_to_string(kept).expect("the file"), "the host's");
}

#[test]
fn should_put_the_state_nowhere_else_when_a_link_is_in_its_place() {
    // given: the launcher's file is in place, the directory above its state is a link
    let fake = Fake::new();
    fake.detached();
    fs::write(fake.home().join("guest.toml"), "launcher = \"absent\"\n").expect("guest.toml");
    let host = tempfile::tempdir().expect("a directory");
    let image = fake.home().join("image-root");
    fs::create_dir_all(image.join("usr/local")).expect("directories");
    symlink(host.path(), image.join("usr/local/var")).expect("a link");
    fake.tart(&["create", "base"]);
    fake.tart(&["run", "base"]);

    // when
    let setup = inject(&fake, "base", b"program");

    // then
    assert_eq!(setup.code(), Some(99), "{}", setup.stderr());
    assert_eq!(fs::read_dir(host.path()).expect("it").count(), 0);
}

#[test]
fn should_take_a_clone_for_used_when_its_source_ran_a_runner() {
    // given: one source whose runner ended, one whose runner still ran
    let fake = fake("launcher = \"absent\"\n");
    inject(&fake, "base", b"program");
    install_runner(&fake, "base");
    fake.tart(&["clone", "base", "ended"]);
    let rules = |job: &str| {
        fake.faults(&format!(
            "run_mode = \"detached\"\n[[rule]]\ncommand = \"exec\"\narg0 = \"{LAUNCHER}\"\n{job}\n"
        ));
    };
    let launch = |vm: &str| {
        let ran = exec_with(&fake, vm, &[&[LAUNCHER]], hello(&fake, vm).as_bytes());
        (ran.code(), ran.stdout().starts_with("launched "))
    };
    fake.tart(&["run", "ended"]);
    rules("job_exit_code = 5");
    let first = launch("ended");
    rules("job_ms = 3600000");
    let second = launch("base");

    // when
    let clones = ["ended", "base"].map(|source| {
        let vm = format!("{source}-clone");
        fake.tart(&["clone", source, &vm]);
        fake.tart(&["run", &vm]);
        let state = json(&exec(&fake, &vm, &[&[LAUNCHER, "status"]]))["state"].clone();
        let setup = exec(&fake, &vm, &[SUDO, &[LAUNCHER, "setup", "501", "20"]]);
        let install = install_runner(&fake, &vm);
        (state, setup.code(), install.code(), launch(&vm))
    });

    // then
    assert_eq!([first, second], [(Some(0), false); 2]);
    let used = |state: &str| (state.into(), Some(14), Some(14), (Some(3), true));
    assert_eq!(clones, [used("exited"), used("running")]);
}

#[test]
fn should_copy_the_files_when_a_vm_is_cloned_and_remove_them_when_it_is_deleted() {
    // given: a file of the image's and one written into the guest
    let fake = Fake::new();
    fake.detached();
    fs::write(fake.home().join("guest.toml"), "launcher = \"absent\"\n").expect("guest.toml");
    fs::create_dir_all(fake.home().join("image-root/usr/bin")).expect("directories");
    fs::write(fake.home().join("image-root/usr/bin/curl"), "curl").expect("a file");
    fake.tart(&["create", "base"]);
    fake.tart(&["run", "base"]);
    inject(&fake, "base", b"program");

    // when: the clone is changed and deleted
    let cloned = fake.tart(&["clone", "base", "vm1"]);
    let copied = fs::read(tree(&fake, "vm1").join(&LAUNCHER[1..])).ok();
    let mode = fs::metadata(tree(&fake, "vm1").join(&LAUNCHER[1..]))
        .map(|meta| meta.permissions().mode() & 0o777)
        .ok();
    let image = fs::read(tree(&fake, "vm1").join("usr/bin/curl")).ok();
    fake.tart(&["run", "vm1"]);
    let version = exec(&fake, "vm1", &[&[LAUNCHER, "version"]]);
    exec_with(
        &fake,
        "vm1",
        &[SUDO, &["/bin/dd", &format!("of={LAUNCHER}")]],
        b"other",
    );
    fake.tart(&["stop", "vm1"]);
    let deleted = fake.tart(&["delete", "vm1"]);

    // then
    assert_eq!((cloned.code(), deleted.code()), (Some(0), Some(0)));
    assert_eq!(copied.as_deref(), Some(b"program".as_slice()));
    assert_eq!(mode, Some(0o755));
    assert_eq!(image.as_deref(), Some(b"curl".as_slice()));
    assert_eq!(version.code(), Some(0), "{}", version.stderr());
    assert!(!tree(&fake, "vm1").exists());
    assert_eq!(
        fs::read(tree(&fake, "base").join(&LAUNCHER[1..]))
            .ok()
            .as_deref(),
        Some(b"program".as_slice()),
        "the base keeps its own"
    );
}

#[test]
fn should_give_the_guests_no_files_when_nothing_asks_for_them() {
    // given
    let fake = Fake::new();
    fake.detached();
    fake.with_vm("vm1");
    fake.tart(&["run", "vm1"]);

    // when: a command the other guests would act on
    let mkdir = exec(&fake, "vm1", &[&["/bin/mkdir", "-p", "/usr/local"]]);
    let setup = exec(&fake, "vm1", &[&[LAUNCHER, "setup", "0", "0"]]);

    // then: recorded, as any other
    let launches = fake.vm("vm1").expect("the vm")["guest_launches"].clone();
    assert_eq!(mkdir.code(), Some(0));
    assert_eq!(launches[0]["argv"][0], "/bin/mkdir");
    assert_eq!(
        setup.code(),
        Some(64),
        "the baked launcher has no such verb"
    );
    assert!(!fake.home().join("guests").exists());
}

#[test]
fn should_refuse_guest_settings_when_they_are_unknown() {
    // given
    let fake = Fake::new();
    fs::write(fake.home().join("guest.toml"), "launcher = \"gone\"\n").expect("written");

    // when
    let ran = fake.tart(&["create", "base"]);

    // then
    assert_eq!(ran.code(), Some(99), "{}", ran.stderr());
}

/// A launcher that detaches two processes, which wait on a pipe that nobody writes to, and answers
/// with what it was given and what it finds. One of the two leaves the guest's tree, the other has no
/// environment.
#[cfg(target_os = "linux")]
const SCRIPT: &[u8] = b"#!/bin/sh
root=${0%/usr/local/libexec/mayfly/launcher}
case $1 in
setup) echo \"{\\\"ids\\\":\\\"$2 $3\\\"}\" ;;
hold)
  mkfifo \"$root/pipe\"
  setsid sh -c 'echo $$ > held.new; mv held.new held; cd /; read -r _ <> \"$0\"' \"$root/pipe\" </dev/null >/dev/null 2>&1 &
  env -i /bin/sh -c 'echo $$ > bare.new; mv bare.new bare; read -r _ <> pipe' </dev/null >/dev/null 2>&1 &
  while [ ! -e \"$root/held\" ] || [ ! -e \"$root/bare\" ]; do :; done ;;
*)
  read -r line
  echo \"line $line\"
  cat
  echo \"profile $LLVM_PROFILE_FILE\"
  echo \"mac $(cat \"$root/sys/class/net/eth0/address\") up $(cut -d. -f1 \"$root/proc/uptime\")\"
  exit 9 ;;
esac
";

#[cfg(target_os = "linux")]
#[test]
fn should_run_the_guest_s_own_launcher_when_it_is_real() {
    // given
    let fake = fake("launcher = \"real\"\n");
    let setup = inject(&fake, "base", SCRIPT);
    let mac = fake.vm("base").expect("the vm")["mac"].clone();

    // when
    let ran = exec_with(&fake, "base", &[&[LAUNCHER]], b"hello\nthe rest");

    // then
    assert_eq!(json(&setup)["ids"], "501 20");
    assert_eq!(ran.code(), Some(9), "{}", ran.stderr());
    let stdout = ran.stdout();
    let want = format!(
        "line hello\nthe restprofile /dev/null\nmac {} up ",
        mac.as_str().expect("a MAC")
    );
    assert!(stdout.starts_with(&want), "{stdout}");
    let log = fs::read_to_string(fake.home().join("invocations.jsonl")).expect("the log");
    assert!(!log.contains("the rest"));
}

/// Whether process `pid` is there and no zombie.
#[cfg(target_os = "linux")]
fn lives(pid: &str) -> bool {
    fs::read_link(format!("/proc/{}/cwd", pid.trim())).is_ok()
}

#[cfg(target_os = "linux")]
#[test]
fn should_end_the_guest_s_processes_only_when_its_vm_stops() {
    // given: a second guest of the same kind, which must be left alone
    let fake = fake("launcher = \"real\"\n");
    inject(&fake, "base", SCRIPT);
    fake.tart(&["clone", "base", "vm1"]);
    fake.tart(&["run", "vm1"]);
    let held = |vm: &str| {
        let ran = exec(&fake, vm, &[&[LAUNCHER, "hold"]]);
        assert_eq!(ran.code(), Some(0), "{}", ran.stderr());
        ["held", "bare"].map(|file| fs::read_to_string(tree(&fake, vm).join(file)).expect("a pid"))
    };
    let (one, other) = (held("vm1"), held("base"));
    // and somebody else's process that stands in the first one's tree
    let mut foreign = std::process::Command::new("/bin/sh")
        .args(["-c", "read -r _"])
        .current_dir(tree(&fake, "vm1"))
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("a shell");
    let lives = |pids: &[String; 2]| pids.each_ref().map(|pid| lives(pid));

    // when
    let before = (lives(&one), lives(&other));
    let stopped = fake.tart(&["stop", "vm1"]);
    let after = (lives(&one), lives(&other));
    fake.tart(&["stop", "base"]);
    drop(foreign.stdin.take());
    let foreign = foreign.wait().expect("its end");

    // then: the shell ended by itself, at the end of its stdin
    assert_eq!(foreign.code(), Some(1), "{foreign}");
    assert_eq!(before, ([true; 2], [true; 2]));
    assert_eq!(stopped.code(), Some(0));
    assert_eq!(after, ([false; 2], [true; 2]));
    assert_eq!(lives(&other), [false; 2]);
}

#[cfg(target_os = "linux")]
#[test]
fn should_refuse_a_rule_for_the_emulated_launcher_when_the_launcher_is_real() {
    // given
    let fake = fake("launcher = \"real\"\n");
    inject(&fake, "base", SCRIPT);
    fake.faults(&format!(
        "run_mode = \"detached\"\n[[rule]]\ncommand = \"exec\"\narg0 = \"{LAUNCHER}\"\njob_exit_code = 5\n"
    ));

    // when
    let ran = exec_with(&fake, "base", &[&[LAUNCHER]], b"hello\n");

    // then
    assert_eq!(ran.code(), Some(99), "{}", ran.stderr());
}

#[cfg(target_os = "linux")]
#[test]
fn should_refuse_a_setup_without_root_when_the_launcher_is_real() {
    // given
    let fake = fake("launcher = \"real\"\nuid = 501\n");
    let as_root = inject(&fake, "base", SCRIPT);

    // when
    let plain = exec(&fake, "base", &[&[LAUNCHER, "setup", "501", "20"]]);

    // then
    assert_eq!(as_root.code(), Some(0), "{}", as_root.stderr());
    assert_eq!((plain.code(), plain.stdout()), (Some(70), String::new()));
}
