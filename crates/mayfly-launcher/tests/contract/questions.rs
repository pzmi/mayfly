//! The verbs that only answer: `verify`, `status`, `diagnostics`, `version`.

use std::fs;
use std::io::Write as _;

use mayfly_launcher::diagnostics::LIMIT;
use mayfly_launcher::{digest, exit};

use crate::support::{MAC, World};

const NONCE: &str = "0123456789abcdef0011223344556677";

#[cfg(target_os = "macos")]
const OS: &str = "macos";
#[cfg(not(target_os = "macos"))]
const OS: &str = "linux";

#[test]
fn should_echo_the_nonce_and_name_the_guest_when_verifying() {
    // given
    let world = World::bare();

    // when
    let said = world.exec(&["verify"], format!("{NONCE}\n").as_bytes());

    // then
    let (before, rest) = said.stdout.split_once("\"uptime_ms\":").unwrap_or_default();
    let (uptime, after) = rest.split_once(',').unwrap_or_default();
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(
        before,
        format!("{{\"v\":1,\"nonce\":\"{NONCE}\",\"os\":\"{OS}\",")
    );
    assert!(uptime.parse::<u64>().is_ok_and(|ms| ms > 0), "{uptime}");
    assert_eq!(after, format!("\"mac\":\"{MAC}\"}}\n"));
}

#[cfg(target_os = "linux")]
#[test]
fn should_name_the_lowest_device_s_mac_when_the_guest_has_other_links() {
    // given: the loopback and a bridge come first, a second card later
    let world = World::bare();
    world.interface("lo", 0, "00:00:00:00:00:00", false);
    world.interface("docker0", 1, "02:42:00:00:00:01", false);
    world.interface("eth1", 10, "0a:00:00:00:00:02", true);

    // when
    let said = world.exec(&["verify"], format!("{NONCE}\n").as_bytes());

    // then
    assert_eq!(
        said.stdout,
        format!(
            "{{\"v\":1,\"nonce\":\"{NONCE}\",\"os\":\"linux\",\"uptime_ms\":42500,\"mac\":\"{MAC}\"}}\n"
        )
    );
}

#[test]
fn should_refuse_and_never_echo_when_the_nonce_or_hello_is_malformed() {
    // given
    let world = World::new();
    let bad = "BAD\"INPUT";
    let long = format!("{}{bad} {MAC} 6\n", "n".repeat(128));

    // when
    let said = [
        world.exec(&["verify"], format!("{bad}\n").as_bytes()),
        world.exec(&["verify"], NONCE.as_bytes()),
        world.exec(&["verify"], b""),
        world.exec(&[], format!("{bad} {MAC} 6\nconfig").as_bytes()),
        world.exec(&[], format!("{bad}\nconfig").as_bytes()),
        world.exec(&[], format!("n {MAC} {bad}\nconfig").as_bytes()),
        world.exec(&[], format!("n {MAC}\nconfig").as_bytes()),
        world.exec(&[], long.as_bytes()),
        world.exec(&[], b""),
    ];

    // then
    for one in &said {
        assert_eq!(one.code, i32::from(exit::USAGE), "{one:?}");
        assert_eq!(one.stdout, "");
        assert!(!one.stderr.contains("BAD"), "{one:?}");
    }
    assert_eq!(world.status(), "{\"v\":1,\"state\":\"none\"}\n");
}

#[test]
fn should_answer_each_status_when_a_runner_starts_and_ends() {
    // given
    let mut world = World::new();

    // when
    let before = world.status();
    let launched = world.launch("config");
    let during = world.status();
    world.finish(7);
    let after = world.status();

    // then
    assert_eq!(launched.code, 0, "{}", launched.stderr);
    assert_eq!(before, "{\"v\":1,\"state\":\"none\"}\n");
    assert_eq!(during, "{\"v\":1,\"state\":\"running\"}\n");
    assert_eq!(after, "{\"v\":1,\"state\":\"exited\",\"code\":7}\n");
}

#[test]
fn should_export_the_runner_s_output_when_it_wrote_some() {
    // given
    let mut world = World::new();
    let none = world.exec(&["diagnostics"], b"");
    let launched = world.launch("config");
    world.finish(0);

    // when
    let some = world.exec(&["diagnostics"], b"");

    // then
    assert_eq!(launched.code, 0, "{}", launched.stderr);
    assert_eq!((none.code, none.stdout.as_str()), (0, ""));
    // a line about descriptors that whoever runs the tests leaked may come first
    assert_eq!(some.code, 0);
    assert!(some.stdout.ends_with("runner output\n"), "{}", some.stdout);
}

#[test]
fn should_export_the_end_from_a_line_start_when_the_log_is_long() {
    // given: a log over the limit whose cut falls inside a line
    let world = World::bare();
    let mut log = fs::File::create(world.state("runner.log")).expect("a log");
    let line = "0123456789abcde\n";
    let limit = usize::try_from(LIMIT).expect("it fits");
    log.write_all(b"first\n").expect("written");
    log.write_all(line.repeat(limit / line.len()).as_bytes())
        .expect("written");
    log.write_all(b"the end\n").expect("written");

    // when
    let said = world.exec(&["diagnostics"], b"");

    // then
    let (note, rest) = said.stdout.split_once('\n').unwrap_or_default();
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert!(note.starts_with("launcher: the log is "), "{note}");
    assert!(rest.len() <= limit, "{}", rest.len());
    assert!(rest.starts_with(line) && rest.ends_with("the end\n"));
    assert!(rest.len() > limit - line.len(), "{}", rest.len());
}

#[test]
fn should_name_its_own_file_when_asked_for_its_version() {
    // given: `version` works wherever the launcher is, so a shipped file can be asked too
    let world = World::bare();
    let sha256 = digest::sha256_of(&world.launcher()).expect("a digest");
    let elsewhere = world.root().join("launcher");
    fs::rename(world.launcher(), &elsewhere).expect("moved");

    // when
    let version = std::process::Command::new(&elsewhere)
        .arg("version")
        .output()
        .expect("it runs");
    let status = std::process::Command::new(&elsewhere)
        .arg("status")
        .output()
        .expect("it runs");

    // then
    assert_eq!(
        String::from_utf8_lossy(&version.stdout),
        format!(
            "{{\"v\":1,\"launcher\":\"{}\",\"contract\":1,\"sha256\":\"{sha256}\"}}\n",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert_eq!(status.status.code(), Some(i32::from(exit::MISPLACED)));
}

#[test]
fn should_exit_64_when_the_verb_or_its_arguments_are_unknown() {
    // given
    let world = World::bare();
    let calls: [&[&str]; 6] = [
        &["nope"],
        &["status", "x"],
        &["verify", "x"],
        &["install-runner", "2.330.0"],
        &["setup", "0"],
        &["--help"],
    ];

    // when
    let codes = calls.map(|args| world.exec(args, b"").code);

    // then
    assert_eq!(codes, [i32::from(exit::USAGE); 6]);
}
