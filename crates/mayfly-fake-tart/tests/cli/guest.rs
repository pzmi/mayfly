//! The emulated guest launcher (`src/guest.rs`) and the run lock a foreground `run` holds.

use std::io::{BufRead as _, BufReader};

use rustix::fs::{Mode, OFlags};
use rustix::process::{Flock, FlockType, fcntl_getlk};
use serde_json::Value;

use crate::support::Fake;

const LAUNCHER: &str = "/usr/local/libexec/mayfly/launcher";
const NONCE: &[u8] = b"0123456789abcdef0123456789abcdef\n";

/// The pid holding `vm`'s run lock (`vms/<vm>/config.json`), as `fcntl(F_GETLK)` reports it.
fn lock_holder(fake: &Fake, vm: &str) -> Option<i32> {
    let path = fake.home().join("vms").join(vm).join("config.json");
    let fd = rustix::fs::open(&path, OFlags::RDONLY, Mode::empty()).ok()?;
    let held = fcntl_getlk(&fd, &Flock::from(FlockType::WriteLock)).ok()??;
    held.pid
        .map(rustix::process::Pid::as_raw_nonzero)
        .map(i32::from)
}

fn running(fake: &Fake, names: &[&str]) {
    fake.detached();
    assert_eq!(fake.tart(&["create", "base"]).code(), Some(0));
    for name in names {
        assert_eq!(fake.tart(&["clone", "base", name]).code(), Some(0));
        assert_eq!(fake.tart(&["run", name]).code(), Some(0));
    }
}

fn json(text: &str) -> Value {
    serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("{e}: {text}"))
}

#[test]
fn should_hold_the_run_lock_in_the_run_process_when_a_vm_runs_in_the_foreground() {
    // given
    let fake = Fake::new();
    fake.with_vm("vm1");
    let mut runner = fake.spawn(&["run", "vm1"]);
    assert_eq!(fake.tart(&["ip", "vm1", "--wait", "30"]).code(), Some(0));

    // when
    let held = lock_holder(&fake, "vm1");
    let stop = fake.tart(&["stop", "vm1"]);
    runner.wait().expect("reap run");
    let after = lock_holder(&fake, "vm1");

    // then
    assert_eq!(held, i32::try_from(runner.id()).ok());
    assert_eq!(stop.code(), Some(0));
    assert_eq!(after, None, "the lock dies with the run process");
}

#[test]
fn should_answer_the_launcher_contract_when_the_guest_is_verified_launched_and_read() {
    // given
    let fake = Fake::new();
    running(&fake, &["vm1"]);
    let mac = json(&fake.tart(&["get", "vm1", "--format", "json"]).stdout())["MACAddress"].clone();
    let mac_text = mac.as_str().expect("a MAC").to_ascii_lowercase();
    let hello = format!("n1 {mac_text} 3\ncfg");
    let launch = |stdin: &[u8]| fake.tart_with_stdin(&["exec", "-i", "vm1", LAUNCHER], stdin);

    // when
    let verified = fake.tart_with_stdin(&["exec", "-i", "vm1", LAUNCHER, "verify"], NONCE);
    let before = fake.tart(&["exec", "vm1", LAUNCHER, "status"]);
    let wrong = launch(b"n0 0a:0b:0c:0d:0e:0f 3\ncfg");
    let empty = launch(format!("n2 {mac_text} 3\n").as_bytes());
    let launched = launch(hello.as_bytes());
    let again = launch(hello.as_bytes());
    let after = fake.tart(&["exec", "vm1", LAUNCHER, "status"]);

    // then
    let claims = json(&verified.stdout());
    assert_eq!(claims["nonce"], "0123456789abcdef0123456789abcdef");
    assert_eq!(claims["mac"], mac);
    assert_eq!(claims["os"], "macos");
    assert_eq!(json(&before.stdout())["state"], "none");
    assert_eq!(
        (wrong.code(), wrong.stdout()),
        (Some(5), format!("mismatch n0 {mac_text}\n"))
    );
    assert_eq!(empty.code(), Some(4), "an empty config starts nothing");
    assert_eq!(launched.code(), Some(0), "{}", launched.stderr());
    assert_eq!(launched.stdout(), format!("ok n1 {mac_text}\n"));
    assert_eq!(again.code(), Some(3), "a second launch is refused");
    assert_eq!(again.stdout(), format!("launched n1 {mac_text}\n"));
    assert_eq!(json(&after.stdout())["state"], "running");
    let lens: Vec<Value> = fake
        .events("stdin")
        .iter()
        .map(|e| e["len"].clone())
        .collect();
    assert_eq!(
        lens,
        [Value::from(0), Value::from(3)],
        "each config read logs its length"
    );
    assert!(
        !std::fs::read_to_string(fake.home().join("invocations.jsonl"))
            .expect("log")
            .contains("\"cfg\"")
    );
}

#[test]
fn should_refuse_a_malformed_first_line_when_verifying_or_launching() {
    // given
    let fake = Fake::new();
    running(&fake, &["vm1"]);
    let mac = json(&fake.tart(&["get", "vm1", "--format", "json"]).stdout())["MACAddress"].clone();
    let mac = mac.as_str().expect("a MAC").to_owned();
    let exec = |args: &[&str], stdin: &str| {
        let argv = [&["exec", "-i", "vm1", LAUNCHER], args].concat();
        let ran = fake.tart_with_stdin(&argv, stdin.as_bytes());
        (ran.code(), ran.stdout())
    };
    let nonces = [
        "0123456789abcdef0123456789abcdef",
        "0123456789ABCDEF0123456789abcdef\n",
        "0123456789abcdef0123456789abcde\n",
        " 0123456789abcdef0123456789abcdef\n",
        "",
    ];
    let hellos = [
        format!("n.1 {mac} 3\ncfg"),
        format!("{} {mac} 3\ncfg", "n".repeat(65)),
        "n1  3\ncfg".to_owned(),
        "n1 m\u{1} 3\ncfg".to_owned(),
        format!("n1 {} 3\ncfg", "m".repeat(130)),
        format!("n1 {mac} 3"),
    ];

    // when
    let verified = nonces.map(|nonce| exec(&["verify"], nonce));
    let launched = hellos.map(|hello| exec(&[], &hello));
    let (nul, _) = exec(&[], &format!("n1 {mac} 3\nc\0g"));
    let status = fake.tart(&["exec", "vm1", LAUNCHER, "status"]);

    // then
    assert_eq!(verified, [const { (Some(64), String::new()) }; 5]);
    assert_eq!(launched, [const { (Some(64), String::new()) }; 6]);
    assert_eq!(nul, Some(64), "no environment can hold a NUL");
    assert_eq!(json(&status.stdout())["state"], "none");
}

#[test]
fn should_start_nothing_when_the_config_is_not_as_long_as_announced() {
    // given
    let fake = Fake::new();
    running(&fake, &["vm1"]);
    let mac = json(&fake.tart(&["get", "vm1", "--format", "json"]).stdout())["MACAddress"].clone();
    let mac = mac.as_str().expect("a MAC").to_owned();
    let launch = |length: &str, config: &str| {
        let stdin = format!("n1 {mac} {length}\n{config}");
        let ran = fake.tart_with_stdin(&["exec", "-i", "vm1", LAUNCHER], stdin.as_bytes());
        (ran.code(), ran.stdout().starts_with("ok "))
    };

    // when
    let cut_off = launch("3", "cf");
    let impossible = ["0", "65537", "03", "-1", "x", "", "3 3"].map(|length| launch(length, "cfg"));
    let status = fake.tart(&["exec", "vm1", LAUNCHER, "status"]);

    // then: an impossible length is refused before any answer
    assert_eq!(cut_off, (Some(4), true));
    assert_eq!(impossible, [(Some(64), false); 7]);
    assert_eq!(json(&status.stdout())["state"], "none");
}

#[test]
fn should_end_the_runner_with_its_rule_exit_code_when_the_launch_rule_sets_a_job() {
    // given
    let fake = Fake::new();
    running(&fake, &["vm1"]);
    fake.faults(&format!(
        "run_mode = \"detached\"\n[[rule]]\ncommand = \"exec\"\narg0 = \"{LAUNCHER}\"\njob_exit_code = 5\n"
    ));
    let mac = json(&fake.tart(&["get", "vm1", "--format", "json"]).stdout())["MACAddress"].clone();
    let hello = format!("n1 {} 3\ncfg", mac.as_str().expect("a MAC"));

    // when
    let launched = fake.tart_with_stdin(&["exec", "-i", "vm1", LAUNCHER], hello.as_bytes());
    let status = fake.tart(&["exec", "vm1", LAUNCHER, "status"]);

    // then
    assert_eq!(launched.code(), Some(0));
    let status = json(&status.stdout());
    assert_eq!(
        (status["state"].clone(), status["code"].clone()),
        ("exited".into(), 5.into())
    );
}

#[test]
fn should_take_the_config_and_launch_nothing_when_the_rule_breaks_the_launcher() {
    // given
    let fake = Fake::new();
    running(&fake, &["vm1"]);
    fake.faults(&format!(
        "run_mode = \"detached\"\n[[rule]]\ncommand = \"exec\"\narg0 = \"{LAUNCHER}\"\nlaunch_exit_code = 7\n"
    ));
    let mac = json(&fake.tart(&["get", "vm1", "--format", "json"]).stdout())["MACAddress"].clone();
    let mac = mac.as_str().expect("a MAC").to_owned();
    let hello = format!("n1 {mac} 3\ncfg");

    // when
    let launched = fake.tart_with_stdin(&["exec", "-i", "vm1", LAUNCHER], hello.as_bytes());
    let status = fake.tart(&["exec", "vm1", LAUNCHER, "status"]);

    // then: acknowledged, the config read, and no runner
    assert_eq!(launched.code(), Some(7));
    assert!(
        launched.stdout().starts_with("ok n1 "),
        "{}",
        launched.stdout()
    );
    assert_eq!(json(&status.stdout())["state"], "none");
}

#[test]
fn should_start_the_runner_and_never_answer_when_the_launch_rule_hangs_it() {
    // given
    let fake = Fake::new();
    running(&fake, &["vm1"]);
    fake.faults(&format!(
        "run_mode = \"detached\"\n[[rule]]\ncommand = \"exec\"\narg0 = \"{LAUNCHER}\"\nlaunch_hangs = true\njob_ms = 3600000\n"
    ));
    let mac = json(&fake.tart(&["get", "vm1", "--format", "json"]).stdout())["MACAddress"].clone();
    let mac = mac.as_str().expect("a MAC").to_owned();

    // when: it launches, and is asked for its status meanwhile
    let mut launching = fake.spawn(&["exec", "-i", "vm1", LAUNCHER]);
    let mut stdin = launching.stdin.take().expect("its stdin");
    std::io::Write::write_all(&mut stdin, format!("n1 {mac} 3\ncfg").as_bytes())
        .expect("the hello");
    let mut line = String::new();
    BufReader::new(launching.stderr.take().expect("its stderr"))
        .read_line(&mut line)
        .expect("the hang announces itself");
    let status = fake.tart(&["exec", "vm1", LAUNCHER, "status"]);
    let ended = launching.try_wait().expect("its state");
    launching.kill().expect("killed");
    let _ = launching.wait().expect("reaped");

    // then
    assert!(line.contains("hang fault"), "{line}");
    assert_eq!(json(&status.stdout())["state"], "running");
    assert_eq!(ended, None);
}

#[test]
fn should_echo_the_config_on_stderr_when_the_launch_rule_asks_for_it() {
    // given
    let fake = Fake::new();
    running(&fake, &["vm1"]);
    fake.faults(&format!(
        "run_mode = \"detached\"\n[[rule]]\ncommand = \"exec\"\narg0 = \"{LAUNCHER}\"\necho_stdin = true\naction = \"fail_after_effect\"\n"
    ));
    let mac = json(&fake.tart(&["get", "vm1", "--format", "json"]).stdout())["MACAddress"].clone();
    let hello = format!("n1 {} 10\nsecret-cfg", mac.as_str().expect("a MAC"));

    // when
    let launched = fake.tart_with_stdin(&["exec", "-i", "vm1", LAUNCHER], hello.as_bytes());

    // then
    assert_eq!(launched.code(), Some(1));
    assert!(
        launched.stderr().starts_with("secret-cfg"),
        "{}",
        launched.stderr()
    );
}

#[test]
fn should_answer_from_the_other_guest_when_the_exec_is_routed_elsewhere() {
    // given
    let fake = Fake::new();
    running(&fake, &["vm1", "vm2"]);
    let mac2 = json(&fake.tart(&["get", "vm2", "--format", "json"]).stdout())["MACAddress"].clone();
    fake.faults(
        "run_mode = \"detached\"\n[[rule]]\ncommand = \"exec\"\nvm = \"vm1\"\nroute_to = \"vm2\"\n",
    );
    std::fs::create_dir_all(fake.home().join("guest-logs")).expect("logs dir");
    std::fs::write(
        fake.home().join("guest-logs").join("vm2.log"),
        "runner of vm2\n",
    )
    .expect("log");

    // when
    let verified = fake.tart_with_stdin(&["exec", "-i", "vm1", LAUNCHER, "verify"], NONCE);
    let diagnostics = fake.tart(&["exec", "vm1", LAUNCHER, "diagnostics"]);

    // then
    assert_eq!(json(&verified.stdout())["mac"], mac2);
    assert_eq!(diagnostics.stdout(), "runner of vm2\n");
}

#[test]
fn should_refuse_route_to_when_the_rule_is_not_an_exec() {
    // given
    let fake = Fake::new();
    fake.faults("[[rule]]\ncommand = \"stop\"\nroute_to = \"vm2\"\n");

    // when
    let ran = fake.tart(&["--version"]);

    // then
    assert_eq!(ran.code(), Some(99), "{}", ran.stderr());
}

#[test]
fn should_record_the_runner_when_install_runner_is_given_a_version_and_its_digest() {
    // given
    let fake = Fake::new();
    running(&fake, &["vm1"]);
    let sha = "0f".repeat(32);

    // when
    let installed = fake.tart(&["exec", "vm1", LAUNCHER, "install-runner", "2.330.0", &sha]);
    let malformed = fake.tart(&["exec", "vm1", LAUNCHER, "install-runner", "latest", &sha]);
    let short = fake.tart(&["exec", "vm1", LAUNCHER, "install-runner", "2.330.0", "0f"]);

    // then
    assert_eq!(installed.code(), Some(0));
    assert_eq!(
        json(&installed.stdout()),
        serde_json::json!({"v": 1, "runner_version": "2.330.0"})
    );
    assert_eq!(malformed.code(), Some(64));
    assert_eq!(short.code(), Some(64));
    assert_eq!(
        fake.vm("vm1").expect("the vm")["installed_runner"],
        "2.330.0"
    );
}
