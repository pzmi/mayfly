//! The launch: the handshake, at most one runner, what a crash leaves, and where the config is.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use mayfly_launcher::exit;
use mayfly_launcher::launch::CONFIG_LIMIT;
use rustix::process::{Pid, Signal, getsid, kill_process};

use crate::support::{MAC, RUNNER, World};

const RUNNING: &str = "{\"v\":1,\"state\":\"running\"}\n";
const NONE: &str = "{\"v\":1,\"state\":\"none\"}\n";
const ORPHANED: &str = "{\"v\":1,\"state\":\"running\",\"supervisor\":\"gone\"}\n";

/// [`RUNNER`], keeping the config it was given.
fn keeping_the_config() -> String {
    RUNNER.replace(
        "echo runner output\n",
        "printf %s \"$ACTIONS_RUNNER_INPUT_JITCONFIG\" > config\n",
    )
}

fn pid(raw: i32) -> Pid {
    Pid::from_raw(raw).expect("a pid")
}

#[test]
fn should_answer_before_the_config_is_sent_when_the_guest_is_the_expected_one() {
    // given: the host writes the MAC as Tart lists it, in either case
    let mut world = World::with_runner(&keeping_the_config());
    let config = "eyJjb25maWciOiAiJCgpYCdcIiJ9 with 'every' \"kind\"\nof $byte\t\u{e9}";
    let mut exec = world.start(&[]);

    // when
    exec.send(format!("41 {} {}\n", MAC.to_uppercase(), config.len()).as_bytes());
    let answer = exec.line();
    let starts_before = world.starts();
    exec.send(config.as_bytes());
    let said = exec.end();
    world.finish(0);

    // then
    assert_eq!(answer, format!("ok 41 {MAC}\n"));
    assert_eq!(starts_before, 0);
    assert_eq!(
        (said.code, said.stdout.as_str()),
        (0, ""),
        "{}",
        said.stderr
    );
    assert_eq!(
        fs::read_to_string(world.runner("config")).ok().as_deref(),
        Some(config)
    );
}

#[test]
fn should_end_the_exec_while_the_runner_runs_when_it_was_started() {
    // given
    let world = World::new();

    // when: the exec's streams are read to their end, which comes when nobody holds them
    let said = world.launch("config");

    // then: the runner lives on in a session of its supervisor's
    let (runner, supervisor) = (world.pid("runner.pid"), world.pid("supervisor.pid"));
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(world.status(), RUNNING);
    assert_eq!(getsid(Some(pid(runner))), Ok(pid(supervisor)));
    assert_ne!(getsid(None), Ok(pid(supervisor)));
}

#[cfg(target_os = "linux")]
#[test]
fn should_give_the_runner_only_files_and_dev_null_when_it_was_started() {
    // given
    let world = World::new();
    let log = world.state("runner.log").canonicalize();

    // when
    let said = world.launch("config");
    let runner = world.pid("runner.pid");
    let stream = |fd: u32| fs::read_link(format!("/proc/{runner}/fd/{fd}")).expect("a stream");

    // then: whatever else it holds is the shell's own
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert!(log.is_err(), "no log before the launch");
    let mode =
        fs::metadata(world.state("runner.log")).map(|meta| meta.permissions().mode() & 0o777);
    assert_eq!(mode.ok(), Some(0o600));
    let log = world.state("runner.log").canonicalize().expect("a log");
    assert_eq!([1, 2].map(stream), [log.clone(), log]);
    let held: Vec<_> = fs::read_dir(format!("/proc/{runner}/fd"))
        .expect("its streams")
        .flatten()
        .filter_map(|fd| fs::read_link(fd.path()).ok())
        .filter(|target| target.to_string_lossy().starts_with("pipe:"))
        .collect();
    assert!(held.is_empty(), "{held:?}");
}

#[test]
fn should_name_a_leaked_descriptor_in_the_log_when_the_exec_was_given_one() {
    // given: an exec whose agent left descriptor 9 open
    let mut world = World::new();
    let mut leaking = std::process::Command::new("/bin/sh");
    leaking
        .args(["-c", "exec \"$0\" 9< /dev/null"])
        .arg(world.launcher())
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null());

    // when
    let mut child = leaking.spawn().expect("it runs");
    let mut stdin = child.stdin.take().expect("stdin");
    std::io::Write::write_all(&mut stdin, format!("n {MAC} 6\nconfig").as_bytes()).expect("sent");
    drop(stdin);
    let status = child.wait().expect("it ends");
    world.finish(0);

    // then
    let log = world.exec(&["diagnostics"], b"").stdout;
    let named = log
        .lines()
        .find_map(|line| line.strip_prefix("launcher: inherited descriptors: ["))
        .is_some_and(|list| list.trim_end_matches(']').split(", ").any(|fd| fd == "9"));
    assert_eq!(status.code(), Some(0));
    assert!(named, "{log}");
}

#[test]
fn should_read_and_start_nothing_when_the_expected_guest_is_another() {
    // given
    let world = World::new();

    // when: also for a name that is no MAC at all
    let said = ["0a:00:00:00:00:09", "other"]
        .map(|mac| world.exec(&[], format!("n {mac} 6\nconfig").as_bytes()));

    // then
    for one in said {
        assert_eq!(one.code, i32::from(exit::MISMATCH));
        assert_eq!(one.stdout, format!("mismatch n {MAC}\n"));
    }
    assert_eq!(world.status(), NONE);
}

#[test]
fn should_answer_launched_when_a_runner_was_launched_whatever_the_mac() {
    // given
    let mut world = World::new();
    let first = world.launch("config");

    // when: while it runs, and after it ended
    let during = world.exec(&[], b"n other 6\n");
    world.finish(0);
    let after = world.exec(&[], format!("n {MAC} 6\n").as_bytes());

    // then
    assert_eq!(first.code, 0, "{}", first.stderr);
    for one in [during, after] {
        assert_eq!(one.code, i32::from(exit::LAUNCHED));
        assert_eq!(one.stdout, format!("launched n {MAC}\n"));
    }
    assert_eq!(world.starts(), 1);
}

#[test]
fn should_start_nothing_when_the_config_is_missing_or_malformed() {
    // given
    let world = World::new();

    // when
    let hello = format!("n {MAC} 6\n");
    let codes = ["", "confi", "con\0ig"]
        .map(|config| world.exec(&[], format!("{hello}{config}").as_bytes()).code);
    let unanswered = [0, CONFIG_LIMIT + 1]
        .map(|length| world.exec(&[], format!("n {MAC} {length}\nconfig").as_bytes()));

    // then: a cut-off config is no config, and an impossible length gets no answer
    assert_eq!(
        codes,
        [exit::NO_CONFIG, exit::NO_CONFIG, exit::USAGE].map(i32::from)
    );
    for one in unanswered {
        assert_eq!(
            (one.code, one.stdout.as_str()),
            (i32::from(exit::USAGE), "")
        );
    }
    assert_eq!(world.status(), NONE);
}

#[test]
fn should_deliver_the_whole_config_when_it_is_as_long_as_allowed() {
    // given
    let mut world = World::with_runner(&keeping_the_config());

    // when
    let said = world.launch(&"c".repeat(CONFIG_LIMIT));
    world.finish(0);

    // then
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(
        fs::metadata(world.runner("config")).ok().map(|m| m.len()),
        u64::try_from(CONFIG_LIMIT).ok()
    );
}

#[test]
fn should_answer_the_second_launch_launched_when_two_overlap() {
    // given: the first is answered and holds the guest while its config is on the way
    let mut world = World::new();
    let hello = format!("n {MAC} 6\n");
    let mut first = world.start(&[]);
    first.send(hello.as_bytes());
    let answer = first.line();
    let mut second = world.start(&[]);
    second.send(hello.as_bytes());

    // when
    first.send(b"config");
    let first = first.end();
    let second = second.end();
    world.finish(0);

    // then
    assert_eq!(answer, format!("ok n {MAC}\n"));
    assert_eq!(first.code, 0, "{}", first.stderr);
    assert_eq!(second.code, i32::from(exit::LAUNCHED));
    assert_eq!(second.stdout, format!("launched n {MAC}\n"));
    assert_eq!(world.starts(), 1);
}

#[test]
fn should_start_one_runner_when_many_launches_race() {
    // given
    let mut world = World::new();
    let mut execs: Vec<_> = (0..8).map(|_| world.start(&[])).collect();

    // when
    for exec in &mut execs {
        exec.send(format!("n {MAC} 6\nconfig").as_bytes());
        exec.close();
    }
    let mut codes: Vec<i32> = execs.into_iter().map(|exec| exec.end().code).collect();
    world.finish(0);

    // then
    codes.sort_unstable();
    assert_eq!(codes, [0, 3, 3, 3, 3, 3, 3, 3]);
    assert_eq!(world.starts(), 1);
}

#[test]
fn should_start_one_runner_when_many_supervisors_race() {
    // given: supervisors started without the launch and its lock, so only their own guards hold
    let mut world = World::new();
    let mut execs: Vec<_> = (0..8).map(|_| world.start(&["supervise"])).collect();

    // when
    for exec in &mut execs {
        exec.send(b"6\nconfig");
        exec.close();
    }
    // the winner ends only with its runner, so the losers are read first
    world.pid("runner.pid");
    world.finish(0);
    let mut said: Vec<_> = execs.into_iter().map(|exec| exec.end()).collect();
    let late = world.exec(&["supervise"], b"6\nconfig");

    // then
    said.sort_by_key(|one| one.code);
    let codes: Vec<i32> = said.iter().map(|one| one.code).collect();
    assert_eq!(codes, [0, 3, 3, 3, 3, 3, 3, 3]);
    assert_eq!(said[0].stdout, "started\n");
    assert_eq!(late.code, i32::from(exit::LAUNCHED));
    assert_eq!(world.starts(), 1);
}

#[test]
fn should_start_nothing_when_the_config_was_cut_short_on_its_way() {
    // given: what a supervisor reads when its launcher dies while handing over
    let world = World::new();
    let frames: [&[u8]; 5] = [b"6\nconf", b"6\n", b"6", b"", b"0\n"];

    // when
    let codes = frames.map(|frame| world.exec(&["supervise"], frame).code);

    // then
    let (short, malformed) = (i32::from(exit::NO_CONFIG), i32::from(exit::USAGE));
    assert_eq!(codes, [short, short, malformed, malformed, malformed]);
    assert_eq!(world.status(), NONE);
}

#[test]
fn should_let_the_next_launch_start_when_a_launcher_died_before_the_config() {
    // given
    let mut world = World::new();
    let mut dying = world.start(&[]);
    dying.send(format!("n {MAC} 6\n").as_bytes());
    let answer = dying.line();

    // when
    dying.kill();
    let between = world.status();
    let next = world.launch("config");
    world.finish(0);

    // then
    assert_eq!(answer, format!("ok n {MAC}\n"));
    assert_eq!(between, NONE);
    assert_eq!(next.code, 0, "{}", next.stderr);
    assert_eq!(world.starts(), 1);
}

#[test]
fn should_say_the_supervisor_is_gone_when_it_was_killed() {
    // given
    let world = World::new();
    let first = world.launch("config");
    let supervisor = world.pid("supervisor.pid");

    // when
    kill_process(pid(supervisor), Signal::KILL).expect("killed");
    mayfly_testkit_shared::poll::wait_until(
        crate::support::LONG,
        "the kernel to end the killed supervisor",
        || world.status() == ORPHANED,
    );
    let next = world.launch("config");

    // then: nobody claims to know how the runner ended, and none is started beside it
    assert_eq!(first.code, 0, "{}", first.stderr);
    assert_eq!(next.code, i32::from(exit::LAUNCHED));
    assert_eq!(world.status(), ORPHANED);
    assert_eq!(world.starts(), 1);
}

#[test]
fn should_see_the_runner_to_its_end_when_the_launcher_died_after_the_hand_over() {
    // given: a supervisor that nobody listens to any more
    let mut world = World::new();
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    let mut supervisor = world
        .command(&["supervise"])
        .stdin(std::process::Stdio::piped())
        .stdout(writer)
        .spawn()
        .expect("it runs");
    let mut stdin = supervisor.stdin.take().expect("stdin");
    std::io::Write::write_all(&mut stdin, b"6\nconfig").expect("sent");
    drop(stdin);

    // when
    world.pid("runner.pid");
    let next = world.launch("config");
    world.finish(5);
    let ended = supervisor.wait().expect("it ends");

    // then
    assert!(ended.success(), "{ended}");
    assert_eq!(next.code, i32::from(exit::LAUNCHED));
    assert_eq!(
        world.status(),
        "{\"v\":1,\"state\":\"exited\",\"code\":5}\n"
    );
    assert_eq!(world.starts(), 1);
}

#[test]
fn should_never_start_a_runner_when_only_the_marker_is_there() {
    // given: a supervisor or a guest that died right after the marker was written
    let world = World::new();
    fs::write(world.state("launched"), "").expect("the marker");

    // when
    let said = world.launch("config");

    // then
    assert_eq!(said.code, i32::from(exit::LAUNCHED));
    assert_eq!(world.status(), ORPHANED);
    assert_eq!(world.starts(), 0);
}

#[test]
fn should_record_127_and_say_why_when_the_runner_cannot_be_started() {
    // given: a runner whose interpreter is not there
    let world = World::with_runner("#!/no/such/shell\n");

    // when
    let said = world.launch("config");
    world.wait_exit();

    // then
    let log = world.exec(&["diagnostics"], b"").stdout;
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(
        world.status(),
        "{\"v\":1,\"state\":\"exited\",\"code\":127}\n"
    );
    assert!(
        log.contains("launcher: run.sh could not be started: "),
        "{log}"
    );
}

#[test]
fn should_answer_nothing_when_no_runner_is_installed() {
    // given
    let world = World::bare();

    // when
    let said = world.launch("config");

    // then: the host keeps its config, and the guest can still be used
    assert_eq!(said.code, i32::from(exit::INTERNAL));
    assert_eq!(said.stdout, "");
    assert!(said.stderr.contains("no runner"), "{}", said.stderr);
    assert_eq!(world.status(), NONE);
}

#[test]
fn should_start_the_runner_when_the_host_keeps_stdin_open_after_the_config() {
    // given: a guest agent that passes no end of file on
    let mut world = World::with_runner(&keeping_the_config());
    let mut exec = world.start(&[]);

    // when: one byte more than announced
    exec.send(format!("n {MAC} 6\nconfig+").as_bytes());
    let said = exec.finish();
    world.finish(0);

    // then
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(
        fs::read_to_string(world.runner("config")).ok().as_deref(),
        Some("config")
    );
}

#[test]
fn should_count_a_guest_as_used_when_only_an_exit_is_left() {
    // given: a guest whose marker someone removed
    let mut world = World::new();
    let first = world.launch("config");
    world.finish(0);
    fs::remove_file(world.state("launched")).expect("removed");

    // when
    let next = world.launch("config");
    let direct = world.exec(&["supervise"], b"6\nconfig");

    // then
    assert_eq!(first.code, 0, "{}", first.stderr);
    assert_eq!([next.code, direct.code], [i32::from(exit::LAUNCHED); 2]);
    assert_eq!(next.stdout, format!("launched nonce {MAC}\n"));
    assert_eq!(
        world.status(),
        "{\"v\":1,\"state\":\"exited\",\"code\":0}\n"
    );
    assert_eq!(world.starts(), 1);
}

#[test]
fn should_start_nothing_and_say_why_when_the_exit_has_no_room() {
    // given: a launch that can write not one byte to a file, as on a full disk
    let mut world = World::new();
    let mut full = std::process::Command::new("/bin/sh");
    full.args(["-c", "trap '' XFSZ; ulimit -f 0; exec \"$0\""])
        .arg(world.launcher())
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());

    // when
    let mut child = full.spawn().expect("it runs");
    let mut stdin = child.stdin.take().expect("stdin");
    std::io::Write::write_all(&mut stdin, format!("n {MAC} 6\nconfig").as_bytes()).expect("sent");
    let output = child.wait_with_output().expect("it ends");
    let status = world.status();
    let next = world.launch("config");
    world.finish(0);

    // then: the guest can be launched once there is room
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(i32::from(exit::INTERNAL)));
    assert!(
        stderr.contains("room for the runner's exit code"),
        "{stderr}"
    );
    assert_eq!(status, NONE);
    assert_eq!(next.code, 0, "{}", next.stderr);
    assert_eq!(world.starts(), 1);
}

#[test]
fn should_record_the_exit_once_it_can_when_the_first_try_failed() {
    // given: a link to nowhere where the exit is written first, so that fails until it is gone
    let world = World::with_runner("#!/bin/sh\nln -sfn nowhere/exit ../state/exit.part\nexit 5\n");
    let said = world.launch("config");

    // when: the supervisor says that a try failed
    let mut log = String::new();
    mayfly_testkit_shared::poll::wait_until(
        crate::support::LONG,
        "the supervisor to say in the log that the exit is not recorded",
        || {
            log = world.exec(&["diagnostics"], b"").stdout;
            log.contains("the exit code is not recorded yet")
        },
    );
    fs::remove_file(world.state("exit.part")).expect("removed");
    world.wait_exit();

    // then
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(
        world.status(),
        "{\"v\":1,\"state\":\"exited\",\"code\":5}\n"
    );
}

#[test]
fn should_end_the_supervisor_when_the_state_directory_is_gone() {
    // given: a job that removes it, one that puts a file in its place, and one that does so above it
    let jobs = [
        "rm -rf ../state",
        "mv ../state ../old; echo > ../state",
        "cd ../..; mv mayfly old; echo > mayfly",
    ];
    for job in jobs {
        let world = World::with_runner(&format!("#!/bin/sh\n{job}\n"));

        // when: run as this test's child, so its end is seen
        let said = world.exec(&["supervise"], b"6\nconfig");

        // then
        assert_eq!(said.code, 0, "{job}: {}", said.stderr);
        assert_eq!(said.stdout, "started\n", "{job}");
    }
}

#[test]
fn should_record_the_exit_when_the_job_left_directories_in_its_place() {
    // given
    let world = World::with_runner(
        "#!/bin/sh\ncd ../state\nrm exit.part\nmkdir -p exit/full exit.part/full\nexit 5\n",
    );

    // when
    let said = world.exec(&["supervise"], b"6\nconfig");

    // then
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(
        world.status(),
        "{\"v\":1,\"state\":\"exited\",\"code\":5}\n"
    );
}

#[test]
fn should_record_the_signal_when_the_runner_signals_its_own_group() {
    // given: what `trap 'kill 0' EXIT` in a job does
    let world = World::with_runner("#!/bin/sh\nkill -TERM 0\n");

    // when
    let said = world.launch("config");
    world.wait_exit();

    // then
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(
        world.status(),
        "{\"v\":1,\"state\":\"exited\",\"code\":143}\n"
    );
}

#[test]
fn should_record_the_signal_when_one_ended_the_runner() {
    // given
    let world = World::with_runner("#!/bin/sh\nkill -TERM $$\n");

    // when
    let said = world.launch("config");
    world.wait_exit();

    // then
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(
        world.status(),
        "{\"v\":1,\"state\":\"exited\",\"code\":143}\n"
    );
}

#[test]
fn should_start_nothing_when_the_state_directory_is_not_private() {
    // given: open to others, then a link, then a file
    let world = World::new();
    let state = world.state("");
    let state = Path::new(state.to_str().expect("text").trim_end_matches('/')).to_owned();
    let elsewhere = world.root().join("elsewhere");
    fs::create_dir_all(&elsewhere).expect("a directory");
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o700)).expect("private");
    let refused = || {
        let said = world.launch("config");
        (said.code, said.stdout, said.stderr.contains("mode 0700"))
    };

    // when
    fs::set_permissions(&state, fs::Permissions::from_mode(0o750)).expect("open");
    let open = refused();
    fs::remove_dir_all(&state).expect("removed");
    std::os::unix::fs::symlink(&elsewhere, &state).expect("a link");
    let linked = refused();
    fs::remove_file(&state).expect("removed");
    fs::write(&state, "").expect("a file");
    let file = refused();
    fs::remove_file(&state).expect("removed");
    let missing = world.launch("config");

    // only root can give it to another user
    if rustix::process::geteuid().is_root() {
        fs::create_dir(&state).expect("a directory");
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).expect("private");
        std::os::unix::fs::chown(&state, Some(4242), None).expect("given away");
        assert_eq!(
            refused(),
            (i32::from(exit::INTERNAL), String::new(), true),
            "another user's"
        );
    }

    // then: no answer, so the host sends no config
    let want = (i32::from(exit::INTERNAL), String::new(), true);
    assert_eq!([open, linked, file], [want.clone(), want.clone(), want]);
    assert_eq!(missing.code, i32::from(exit::INTERNAL));
    assert!(
        missing.stderr.contains("launcher setup"),
        "{}",
        missing.stderr
    );
    assert_eq!(world.starts(), 0);
}

/// The names and values the runner's shell sees, less those it sets itself.
fn environment(world: &World) -> Vec<String> {
    let text = fs::read_to_string(world.runner("environment")).expect("the environment");
    let mut lines: Vec<String> = text
        .lines()
        .filter(|line| {
            !["PWD=", "OLDPWD=", "SHLVL=", "_="]
                .iter()
                .any(|own| line.starts_with(own))
        })
        .map(str::to_owned)
        .collect();
    lines.sort();
    lines
}

fn root_only() -> Vec<String> {
    if rustix::process::geteuid().is_root() {
        vec!["RUNNER_ALLOW_RUNASROOT=1".to_owned()]
    } else {
        Vec::new()
    }
}

const PRINTING_ITS_ENVIRONMENT: &str = "#!/bin/sh\nenv > environment\n";

#[test]
fn should_give_the_runner_a_login_s_environment_when_the_exec_has_none() {
    // given: the user's account, in the form each system keeps it
    let world = World::with_runner(PRINTING_ITS_ENVIRONMENT);
    let uid = rustix::process::geteuid().as_raw();
    world.file(
        "etc/passwd",
        &format!(
            "other:x:4242:4242::/home/other:/bin/false\nadmin:x:{uid}:20::/home/admin:/bin/bash\n"
        ),
    );
    world.program(
        "usr/bin/id",
        &format!("#!/bin/sh\necho 'admin:*:{uid}:20::0:0:A:/home/admin:/bin/bash'\n"),
    );

    // when
    let said = world.launch("config");
    world.wait_exit();

    // then
    let got = environment(&world);
    let mut want = root_only();
    want.extend(
        [
            "ACTIONS_RUNNER_INPUT_JITCONFIG=config",
            "HOME=/home/admin",
            "LOGNAME=admin",
            "SHELL=/bin/bash",
            "USER=admin",
        ]
        .map(str::to_owned),
    );
    want.push(format!("LANG={}", mayfly_launcher::platform::LANG));
    want.push(format!("PATH={}", mayfly_launcher::platform::PATH));
    want.sort();
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(got, want);
}

#[test]
fn should_pass_on_only_a_login_s_variables_when_the_exec_has_more() {
    // given
    let world = World::with_runner(PRINTING_ITS_ENVIRONMENT);
    let passed = [
        ("HOME", "/h"),
        ("LANG", "C"),
        ("LOGNAME", "l"),
        ("PATH", "/usr/bin:/bin"),
        ("SHELL", "/bin/sh"),
        ("TMPDIR", "/t"),
        ("USER", "u"),
    ];
    let mut command = world.command(&[]);
    command
        .envs(passed)
        .env("GITHUB_TOKEN", "synthetic")
        .env("LD_PRELOAD_NOT", "x")
        .stdin(std::process::Stdio::piped());

    // when
    let mut child = command.spawn().expect("it runs");
    let mut stdin = child.stdin.take().expect("stdin");
    std::io::Write::write_all(&mut stdin, format!("n {MAC} 6\nconfig").as_bytes()).expect("sent");
    drop(stdin);
    let output = child.wait_with_output().expect("it ends");
    world.wait_exit();

    // then
    let mut want = root_only();
    want.push("ACTIONS_RUNNER_INPUT_JITCONFIG=config".to_owned());
    want.extend(passed.map(|(name, value)| format!("{name}={value}")));
    want.sort();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(environment(&world), want);
}

/// Every file under `dir` that holds `needle`, FIFOs left out.
#[cfg(target_os = "linux")]
fn files_holding(dir: &Path, needle: &[u8], found: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).expect("a directory").flatten() {
        let kind = entry.file_type().expect("a type");
        if kind.is_dir() {
            files_holding(&entry.path(), needle, found);
        } else if kind.is_file() && holds(&fs::read(entry.path()).expect("a file"), needle) {
            found.push(entry.path());
        }
    }
}

#[cfg(target_os = "linux")]
fn holds(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|window| window == needle)
}

/// The pids of all processes whose `/proc/<pid>/<file>` holds `needle`.
#[cfg(target_os = "linux")]
fn processes_holding(file: &str, needle: &[u8]) -> Vec<i32> {
    fs::read_dir("/proc")
        .expect("/proc")
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|pid| {
            fs::read(format!("/proc/{pid}/{file}")).is_ok_and(|bytes| holds(&bytes, needle))
        })
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn should_leave_the_config_only_in_the_runner_s_environment_when_a_runner_started() {
    // given
    let mut world = World::new();
    let canary = format!("canary-{}-{}", std::process::id(), world.root().display());
    let needle = canary.as_bytes();

    // when: looked for while the runner and its supervisor live
    let said = world.launch(&canary);
    let runner = world.pid("runner.pid");
    let supervisor = world.pid("supervisor.pid");
    let environments = processes_holding("environ", needle);
    let arguments = processes_holding("cmdline", needle);
    let supervisor_s = fs::read(format!("/proc/{supervisor}/environ"));
    let mut files = Vec::new();
    files_holding(world.root(), needle, &mut files);
    world.finish(0);
    files_holding(world.root(), needle, &mut files);
    let log = world.exec(&["diagnostics"], b"");

    // then
    assert_eq!(said.code, 0, "{}", said.stderr);
    assert_eq!(environments, [runner]);
    assert_eq!(arguments, [0_i32; 0]);
    assert!(supervisor_s.is_ok_and(|bytes| !holds(&bytes, needle)));
    assert!(files.is_empty(), "{files:?}");
    for text in [said.stdout, said.stderr, log.stdout] {
        assert!(!text.contains(&canary), "{text}");
    }
}
