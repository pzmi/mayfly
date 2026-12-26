//! A `tart` process that outlives the run which started it (CP-26): what is held while it works, and
//! what the next run does meanwhile.

use std::fs::{DirBuilder, File};
use std::os::unix::fs::DirBuilderExt;
use std::process::{Child, Stdio};

#[cfg(target_os = "linux")]
use mayfly_adapter_tart::process::runner::{Call, Stdin, run};
#[cfg(target_os = "linux")]
use mayfly_adapter_tart::{Locks, NotTaken};
use mayfly_data::{OpenBy, OpenEffect, OpenTarget};
use mayfly_testkit_shared::poll::wait_until;

use super::*;

/// How long a call of the fake is waited for.
const SOON: Duration = Duration::from_secs(30);

fn lock_file(fake: &Fake, on: &OpenTarget) -> PathBuf {
    let locks = fake.records().dir().join("locks");
    match on {
        OpenTarget::Image(digest) => {
            let hex = digest.as_str().trim_start_matches("sha256:");
            locks.join(format!("image-{hex}.lock"))
        }
        OpenTarget::Base(name) => locks.join(format!("base-{name}.lock")),
    }
}

/// A call of a killed run that goes on: a process that hangs, with the lock and nobody else's.
struct Leftover(Child);

impl Leftover {
    fn new(world: &ImageTartWorld, on: &OpenTarget, call: &[&str]) -> Self {
        let path = lock_file(&world.fake, on);
        let folder = path.parent().expect("a folder");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)
            .expect("the locks' folder");
        let file = File::create(&path).expect("a lock file");
        file.try_lock().expect("a free lock");
        world.fake.faults(&format!(
            "[[rule]]\nid = \"left\"\ncommand = \"{}\"\ntimes = 1\naction = \"hang\"\n",
            call[0]
        ));
        let child = world
            .fake
            .tart_command(call)
            .stdin(Stdio::from(file))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the fake tart");
        std::fs::write(&path, child.id().to_string()).expect("noted");
        let left = Self(child);
        wait_until(SOON, "the call hangs", || {
            !world.fake.events("fault").is_empty()
        });
        left
    }

    fn named(&self, on: OpenTarget) -> OpenEffect {
        let by = OpenBy::Process {
            pid: Some(self.0.id()),
        };
        OpenEffect { on, by }
    }
}

impl Drop for Leftover {
    fn drop(&mut self) {
        let _killed = self.0.kill();
        let _reaped = self.0.wait();
    }
}

#[test]
fn should_do_nothing_to_a_base_when_a_process_of_an_earlier_run_works_on_it() {
    // given: a pulled image, and a `tart clone` of its base that a killed run left at work
    let world = ImageTartWorld::new();
    let digest = world.publish(b"left", GuestOs::Macos);
    let base = base_name(&digest, RUNNER).expect("a base name");
    let on = OpenTarget::Base(base.clone());
    let runtime = ImageTartWorld::runtime();
    runtime.block_on(world.store.pull(&digest)).expect("pull");
    let source = format!("{REPOSITORY}@{digest}");
    let left = Leftover::new(&world, &on, &["clone", &source, base.as_str()]);
    let before = world.invocations().len();

    // when
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));
    let evicted = runtime.block_on(world.store.evict(&base));
    let open = world.store.left_open();

    // then
    assert_eq!(made, Err(VmError::Busy));
    assert_eq!(evicted, Err(VmError::Busy));
    assert_eq!(open, Ok(vec![left.named(on)]));
    assert_eq!(world.invocations().len(), before, "no call of tart");
    assert!(world.entry(base.as_str()).is_none(), "nothing is reserved");

    // and once it has ended without its clone, the base is built
    drop(left);
    assert_eq!(world.store.left_open(), Ok(Vec::new()));
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));
    assert_eq!(made, Ok(()));
}

#[test]
fn should_keep_a_base_when_a_jobs_clone_of_it_outlived_its_run() {
    // given: a killed run left the `tart clone` of a job's VM at work, which Tart does not list yet
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"cloned");
    let on = OpenTarget::Base(base.clone());
    let left = Leftover::new(&world, &on, &["clone", base.as_str(), &vm(1).to_string()]);
    let before = world.invocations().len();

    // when
    let evicted = runtime.block_on(world.store.evict(&base));
    let cloned = runtime.block_on(world.provider.clone_vm(&base, &vm(2)));

    // then: nothing is done beside it
    assert_eq!(world.store.left_open(), Ok(vec![left.named(on)]));
    assert_eq!(
        (evicted, cloned),
        (Err(VmError::Busy), Err(VmError::Unseen))
    );
    assert_eq!(world.invocations().len(), before, "no call of tart");
    assert!(world.exists(base.as_str()).is_some());

    // and once it has ended, the base serves again
    drop(left);
    assert_eq!(
        runtime
            .block_on(world.provider.clone_vm(&base, &vm(2)))
            .map(drop),
        Ok(())
    );
}

#[cfg(target_os = "linux")]
#[test]
fn should_hold_the_bases_lock_when_a_jobs_vm_is_cloned() {
    // given
    let world = ImageTartWorld::new();
    let base = world.ready_base(&ImageTartWorld::runtime(), b"cloned");
    world
        .fake
        .faults("[[rule]]\nid = \"held\"\ncommand = \"clone\"\ntimes = 1\naction = \"hang\"\n");

    // when: the clone of a job's VM hangs
    let stdin = std::thread::scope(|threads| {
        let clone = threads.spawn(|| {
            ImageTartWorld::runtime()
                .block_on(world.provider.clone_vm(&base, &vm(1)))
                .map(drop)
        });
        wait_until(SOON, "the call hangs", || {
            !world.fake.events("fault").is_empty()
        });
        let calls = world.fake.events("invoke");
        let hung = calls.iter().rfind(|call| argv(call)[0] == "clone");
        let pid = hung.and_then(|call| call["pid"].as_i64()).expect("its pid");
        let stdin = std::fs::read_link(format!("/proc/{pid}/fd/0")).expect("its stdin");
        // killed, so that nobody waits for its deadline
        let pid = i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw);
        let kill = rustix::process::Signal::KILL;
        rustix::process::kill_process(pid.expect("a pid"), kill).expect("killed");
        let cloned = clone.join().expect("the clone");
        assert!(cloned.is_err(), "{cloned:?}");
        stdin
    });

    // then
    let path = lock_file(&world.fake, &OpenTarget::Base(base));
    assert_eq!(stdin, std::fs::canonicalize(path).expect("the lock file"));
}

#[test]
fn should_leave_a_base_to_the_late_delete_when_recovery_finds_it_open() {
    // given: a killed run left the `tart delete` of an eviction at work
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"retiring");
    world.crashed_at(base.as_str(), |entry| entry.state = BaseState::Retiring);
    let on = OpenTarget::Base(base.clone());
    let left = Leftover::new(&world, &on, &["delete", base.as_str()]);
    let before = world.invocations().len();

    // when
    let recovered = runtime.block_on(world.store.recover());

    // then
    assert_eq!(recovered, Err(VmError::Busy));
    assert_eq!(world.invocations().len(), before, "no call of tart");
    let state = world.entry(base.as_str()).map(|entry| entry.state);
    assert_eq!(state, Some(BaseState::Retiring));

    // and once it has ended, recovery finishes the eviction
    drop(left);
    assert_eq!(runtime.block_on(world.store.recover()), Ok(()));
    assert_eq!(world.exists(base.as_str()), None);
    assert!(world.entry(base.as_str()).is_none());
}

#[test]
fn should_name_a_base_until_it_was_settled_when_its_process_has_ended() {
    // given: an eviction left at work, which recovery left alone and which then died without its effect
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"settled later");
    world.crashed_at(base.as_str(), |entry| entry.state = BaseState::Retiring);
    let on = OpenTarget::Base(base.clone());
    let left = Leftover::new(&world, &on, &["delete", base.as_str()]);
    assert_eq!(runtime.block_on(world.store.recover()), Err(VmError::Busy));
    drop(left);

    // when
    let waiting = world.store.left_open();
    runtime.block_on(world.store.settle_waiting());

    // then: it is listed as open until this run has finished the eviction
    let by = OpenBy::Queue;
    assert_eq!(waiting, Ok(vec![OpenEffect { on, by }]));
    assert!(!world.store.has_waiting());
    assert_eq!(world.store.left_open(), Ok(Vec::new()));
    assert_eq!(world.exists(base.as_str()), None);
    assert!(world.entry(base.as_str()).is_none());
}

#[test]
fn should_leave_the_linked_entry_when_a_process_works_on_it() {
    // given: B pulled for itself, Tart then links A's digest to its entry, and a killed run left a call
    // at work on B
    let world = ImageTartWorld::new();
    let (a, b) = world.swapped_images();
    let on = OpenTarget::Image(b.clone());
    let source = format!("{REPOSITORY}@{b}");
    let runtime = ImageTartWorld::runtime();
    runtime.block_on(world.store.pull(&b)).expect("the pull");
    let left = Leftover::new(&world, &on, &["delete", &source]);

    // when
    let pulled = runtime.block_on(world.store.pull(&a));

    // then
    assert_eq!(pulled, Err(VmError::Definite));
    let cache = world.fake.home().join("cache/OCIs").join(REPOSITORY);
    assert!(!cache.join(a.as_str()).is_symlink());
    assert!(cache.join(b.as_str()).exists());
    drop(left);
}

/// The group of a dropped call is killed, not what left the group: that still has the lock.
#[cfg(target_os = "linux")]
#[test]
fn should_keep_the_lock_when_a_call_is_dropped_and_something_of_it_goes_on() {
    // given: a call whose child is a session of its own with the call's stdin
    let dir = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
    let [ours, next] = [(); 2].map(|()| Locks::in_dir(dir.path().join("locks")));
    let on = OpenTarget::Base(BaseName::new("mfb-escaped").expect("a base name"));
    let pid_file = dir.path().join("pid");
    let script = format!(
        "exec 3<&0; setsid sh -c 'echo $$ > {}; exec sleep 600' <&3 3<&- & wait",
        pid_file.display()
    );
    let runtime = ImageTartWorld::runtime();
    let held = runtime.block_on(ours.take(None, &on)).expect("taken");
    let path = [("PATH".into(), "/usr/bin:/bin".into())];
    let call = Call {
        program: Path::new("/bin/sh"),
        args: vec!["-c".into(), script.into()],
        environment: &path,
        deadline: Duration::from_secs(600),
        output_limit: 1024,
        stdin: Stdin::Lock(&held),
        redact: &[],
    };

    // when
    let dropped = runtime.block_on(async {
        tokio::select! {
            ran = run(call) => Some(ran),
            () = async {
                while std::fs::read_to_string(&pid_file).map_or(true, |t| !t.ends_with('\n')) {
                    tokio::task::yield_now().await;
                }
            } => None,
        }
    });
    drop(held);

    // then
    assert_eq!(dropped, None);
    let taken = next.try_take(None, &on);
    let escaped = std::fs::read_to_string(&pid_file).expect("its pid");
    let escaped = escaped
        .trim()
        .parse()
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    let kill = rustix::process::Signal::KILL;
    rustix::process::kill_process(escaped.expect("a pid"), kill).expect("killed");
    assert_eq!(taken.err(), Some(NotTaken::Busy));
    wait_until(SOON, "the lock is free once it has ended", || {
        next.try_take(None, &on).is_ok()
    });
}

#[test]
fn should_not_pull_an_image_when_a_process_of_an_earlier_run_pulls_it() {
    // given
    let world = ImageTartWorld::new();
    let digest = world.publish(b"pulled late", GuestOs::Macos);
    let on = OpenTarget::Image(digest.clone());
    let source = format!("{REPOSITORY}@{digest}");
    let left = Leftover::new(&world, &on, &["pull", &source]);
    let before = world.invocations().len();
    let runtime = ImageTartWorld::runtime();

    // when
    let pulled = runtime.block_on(world.store.pull(&digest));

    // then
    assert_eq!(pulled, Err(VmError::Busy));
    assert_eq!(world.store.left_open(), Ok(vec![left.named(on)]));
    assert_eq!(world.invocations().len(), before, "no call of tart");
    drop(left);
    assert_eq!(runtime.block_on(world.store.pull(&digest)), Ok(()));
}

/// What the descriptors of `pid` are open on.
#[cfg(target_os = "linux")]
fn open_files(pid: i64) -> Vec<PathBuf> {
    let files = std::fs::read_dir(format!("/proc/{pid}/fd")).expect("its descriptors");
    let links = files.map(|file| std::fs::read_link(file.expect("a descriptor").path()));
    links.map(|link| link.expect("what it is of")).collect()
}

#[cfg(target_os = "linux")]
fn parent(pid: i64) -> i64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).expect("its status");
    let parent = status.lines().find_map(|line| line.strip_prefix("PPid:"));
    parent
        .and_then(|pid| pid.trim().parse().ok())
        .expect("its parent")
}

/// The calls that change an image or a base have its lock as their stdin, so it lasts as long as
/// they do. A `tart run` lives as long as its VM and an `exec` reads its stdin: neither has it, as its
/// stdin or otherwise, nor has the shim that runs the first.
#[cfg(target_os = "linux")]
#[test]
fn should_hold_the_lock_when_a_call_that_changes_something_runs() {
    let cases = [
        ("pull", Some(true)),
        ("clone", Some(false)),
        ("set", Some(false)),
        ("delete", Some(false)),
        ("list", None),
        ("run", None),
        ("exec", None),
    ];
    let check = |command: &str, locks_the_image: Option<bool>| {
        // given: `command` hangs in a pull, a build and an eviction
        let world = ImageTartWorld::over(Fake::new(), image_config(), "launcher = \"absent\"\n");
        let digest = world.publish(command.as_bytes(), GuestOs::Macos);
        let base = base_name(&digest, RUNNER).expect("a base name");
        world.fake.faults(&format!(
            "[[rule]]\nid = \"held\"\ncommand = \"{command}\"\ntimes = 1\naction = \"hang\"\n"
        ));

        // when
        let (stdin, open) = std::thread::scope(|threads| {
            let effects = threads.spawn(|| {
                ImageTartWorld::runtime().block_on(async {
                    let _pulled = world.store.pull(&digest).await;
                    let _made = world.store.materialise(&digest, &base, RUNNER).await;
                    let _evicted = world.store.evict(&base).await;
                });
            });
            wait_until(SOON, "the call hangs", || {
                !world.fake.events("fault").is_empty()
            });
            let calls = world.fake.events("invoke");
            let hung = calls.iter().rfind(|call| argv(call)[0] == command);
            let pid = hung.and_then(|call| call["pid"].as_i64()).expect("its pid");
            let stdin = std::fs::read_link(format!("/proc/{pid}/fd/0")).expect("its stdin");
            let mut open = open_files(pid);
            if command == "run" {
                open.extend(open_files(parent(pid)));
            }
            // killed, so that nobody waits for its deadline
            let pid = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw);
            let kill = rustix::process::Signal::KILL;
            rustix::process::kill_process(pid.expect("a pid"), kill).expect("killed");
            effects.join().expect("the effects");
            (stdin, open)
        });

        // then
        let expected = locks_the_image.map(|image| {
            let on = if image {
                OpenTarget::Image(digest.clone())
            } else {
                OpenTarget::Base(base.clone())
            };
            let path = lock_file(&world.fake, &on);
            std::fs::canonicalize(path).expect("the lock file")
        });
        match expected {
            Some(path) => assert_eq!(stdin, path, "{command}"),
            None => {
                let locks = world.fake.records().dir().join("locks");
                let locks = std::fs::canonicalize(locks).expect("the locks' folder");
                assert!(
                    open.iter().all(|file| !file.starts_with(&locks)),
                    "{command}: {open:?}"
                );
            }
        }
        world.fake.clean_up();
    };
    std::thread::scope(|threads| {
        for (command, image) in cases {
            threads.spawn(move || check(command, image));
        }
    });
}

#[test]
fn should_keep_the_lock_files_to_this_user_when_they_are_made() {
    use std::os::unix::fs::PermissionsExt;

    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"modes");
    let file = lock_file(&world.fake, &OpenTarget::Base(base));

    // when
    let mode = |path: &Path| std::fs::metadata(path).expect("made").permissions().mode() & 0o7777;

    // then
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(file.parent().expect("a folder")), 0o700);
}
