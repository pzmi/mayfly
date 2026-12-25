//! What a failed case on real Tart would say (`crate::witness`), shown over the fake.

use std::process::Command;

use super::*;
use crate::support::sibling;
use crate::witness;

/// A world whose adapter runs the wrapper around the fake, which logs to `log`.
fn wrapped(log: &Path, faults: &str) -> ImageTartWorld {
    let mut world = ImageTartWorld::new();
    world.fake.faults(faults);
    let mut config = world.fake.config();
    config.tart = world.fake.dir.path().join("wrapped-tart");
    witness::tart(&config.tart, &sibling("tart"), log);
    let records = world.fake.records();
    (world.store, world.provider) =
        ImageTartWorld::build_over(&config, records, &world.fake, world.images.clone());
    world
}

#[test]
fn should_name_the_cause_when_a_case_fails() {
    // given
    let dir = LinkedDir::new();
    let log = dir.path().join("calls.log");
    let faults = "[[rule]]\nid = \"dd\"\ncommand = \"exec\"\narg0 = \"/bin/dd\"\n\
                  action = \"fail_before_effect\"\nexit_code = 7\nstderr = \"No space left\"\n";
    // the fake names the program a guest was asked for, `sudo` where the agent is not root
    let make = || {
        let world = wrapped(&log, faults);
        let guests = "launcher = \"absent\"\nuid = 0\n";
        std::fs::write(world.fake.home().join("guest.toml"), guests).expect("guest.toml");
        world
    };

    // when
    let outcome = witness::case(&log, || check_case(&make, ImageCase::HoldsShippedLauncher));

    // then
    let said = outcome.expect_err("the copy fails");
    assert!(said[0].contains("materialise"), "{said:#?}");
    let warned = said
        .iter()
        .find(|line| line.starts_with("base_launcher_refused"))
        .unwrap_or_else(|| panic!("{said:#?}"));
    assert!(warned.contains("reason=copy_failed"), "{warned}");
    assert!(warned.contains("code=7"), "{warned}");
    let call = said
        .iter()
        .find(|line| line.contains("/bin/dd of="))
        .unwrap_or_else(|| panic!("{said:#?}"));
    assert!(call.starts_with("tart exec -i "), "{call}");
    assert!(call.contains("exit 7: "), "{call}");
    assert!(call.contains("No space left"), "{call}");
}

#[test]
fn should_change_nothing_for_the_store_when_its_calls_are_logged() {
    // given
    let dir = LinkedDir::new();
    let log = dir.path().join("calls.log");
    let make = || wrapped(&log, "");

    // when: it pulls, writes a file through stdin, starts and stops guests and clones
    let outcome = witness::case(&log, || check_case(&make, ImageCase::HoldsShippedLauncher));

    // then: one line a call, its arguments as they were
    assert_eq!(outcome, Ok(()));
    let calls = std::fs::read_to_string(&log).expect("the log");
    let begins = |with: &str| calls.lines().any(|line| line.starts_with(with));
    assert!(
        begins("pull ") && begins("run ") && begins("exec -i "),
        "{calls}"
    );
    assert!(!calls.contains("--insecure"), "{calls}");
}

#[test]
fn should_go_on_when_a_world_panics() {
    // given
    let dir = LinkedDir::new();
    let log = dir.path().join("calls.log");
    let make = || -> ImageTartWorld { panic!("tart get x: exit 2") };

    // when
    let outcome = witness::case(&log, || check_case(&make, ImageCase::PullByDigest));
    witness::verdict("IC-01", "fail", outcome.as_ref().expect_err("it panicked"));

    // then
    assert_eq!(outcome, Err(vec!["tart get x: exit 2".to_owned()]));
}

#[test]
fn should_give_up_a_call_when_it_does_not_end() {
    // given
    let mut hangs = Command::new("/usr/bin/tail");
    let mut ends = Command::new("/bin/sh");

    // when
    let given_up = witness::output(
        hangs.args(["-f", "/dev/null", "/not/there"]),
        Duration::from_millis(500),
    );
    let ended = witness::output(
        ends.args(["-c", "echo out; echo err >&2; exit 3"]),
        Duration::from_secs(20),
    );

    // then
    let why = given_up.expect_err("it never ends");
    assert!(why.contains("timed out after 500ms"), "{why}");
    let ended = ended.expect("it ended");
    assert_eq!(ended.status.code(), Some(3));
    assert_eq!(
        (&*ended.stdout, &*ended.stderr),
        (&b"out\n"[..], &b"err\n"[..])
    );
}

#[test]
fn should_keep_a_name_whole_when_tart_says_much() {
    // given: a home's path where a cut after some hundred bytes would go through it
    let dir = LinkedDir::new();
    let log = dir.path().join("calls.log");
    let said = format!("{}/Users/pat/.tart: denied", "x".repeat(590));
    let faults = format!(
        "[[rule]]\nid = \"get\"\ncommand = \"pull\"\naction = \"fail_before_effect\"\n\
         stderr = \"{said}\"\n"
    );
    let make = || wrapped(&log, &faults);

    // when
    let outcome = witness::case(&log, || check_case(&make, ImageCase::PullByDigest));

    // then
    let told = outcome.expect_err("the pull fails").join("\n");
    assert!(told.contains(&said), "{told}");
    let world = make();
    let direct = world.fake.tart(&["pull", "registry.example/linux:latest"]);
    assert!(witness::told(&direct).contains(&said), "{direct:?}");
}

#[test]
fn should_say_what_a_call_had_said_when_it_was_ended() {
    // given: a Tart that says something and then never ends
    let dir = LinkedDir::new();
    let (log, real) = (dir.path().join("calls.log"), dir.path().join("hangs"));
    std::fs::write(
        &real,
        "#!/bin/sh\necho 'waiting for the guest' >&2\nexec tail -f /dev/null\n",
    )
    .expect("a script");
    std::fs::set_permissions(&real, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .expect("chmod");
    let wrapper = dir.path().join("wrapped");
    witness::tart(&wrapper, &real, &log);
    let mut hangs = Command::new(&wrapper);
    std::os::unix::process::CommandExt::process_group(&mut hangs, 0);
    let mut child = hangs
        .args(["exec", "vm", "true"])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("it starts");
    let words = dir.path().join(format!("calls.log.{}", child.id()));
    mayfly_testkit_shared::poll::wait_until(
        Duration::from_secs(20),
        "the script has spoken",
        || std::fs::read(&words).is_ok_and(|said| said.ends_with(b"\n")),
    );

    // when: the adapter ends a call with its whole group
    let group = rustix::process::Pid::from_child(&child);
    rustix::process::kill_process_group(group, rustix::process::Signal::KILL).expect("it ends");
    let _reaped = child.wait();
    let outcome = witness::case(&log, || Err("timed out".to_owned()));

    // then
    let last = "tart exec vm true: no answer, it was ended while it ran: waiting for the guest";
    assert_eq!(outcome, Err(vec!["timed out".to_owned(), last.to_owned()]));
}

/// A world's folder with a running VM in its home, and `tart` over the fake for that home.
fn running_world() -> (ImageTartWorld, std::path::PathBuf) {
    let world = ImageTartWorld::new();
    let made = world.fake.tart(&["create", "left", "--linux"]);
    assert!(made.status.success(), "{made:?}");
    let folder = world.fake.dir.path().join("world");
    std::fs::create_dir(&folder).expect("the world's folder");
    (world, folder)
}

#[test]
fn should_keep_a_worlds_folder_when_its_vms_cannot_be_listed() {
    // given
    let (world, folder) = running_world();
    world.fail_listings();

    // when
    let kept = crate::world::remove(&folder, |args| Ok(world.fake.tart(args)));

    // then
    assert!(kept.is_err_and(|why| why.contains("could not be listed")));
    assert!(folder.is_dir());
}

#[test]
fn should_remove_a_worlds_folder_when_nothing_runs_there() {
    // given: Tart's answers for a VM that runs until it is stopped, and for one that does not stop
    let (world, folder) = running_world();
    let answer = |running: bool| {
        let mut done = world.fake.tart(&["list", "--format", "json"]);
        done.stdout = json!([{"Name": "left", "Running": running}])
            .to_string()
            .into_bytes();
        Ok(done)
    };
    let stopped = std::cell::Cell::new(false);

    // when
    let kept = crate::world::remove(&folder, |_| answer(true));
    let there = folder.is_dir();
    let gone = crate::world::remove(&folder, |args| {
        stopped.set(stopped.get() || args[0] == "stop");
        answer(!stopped.get())
    });

    // then
    assert_eq!(kept, Err("still running: left".to_owned()));
    assert!(there);
    assert_eq!((gone, folder.exists()), (Ok(()), false));
}
