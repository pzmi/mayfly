//! `tart exec` answered by mayfly's own launcher (`mayfly-launcher`), in clones of a base that the
//! image store built with it: the `GuestTransport` contract, and what only the real program can
//! show, its processes among it. The runner is a shell script (`images::real`).

use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use mayfly_adapter_tart::guest::ALREADY_LAUNCHED;
use mayfly_data::{GuestAnswer, Nonce, RunnerStatus, VmError};
use mayfly_domain::Millis;
use mayfly_testkit_data::guest_contract::{GuestCase, check_case};
use mayfly_testkit_data::provider_contract::proof;
use mayfly_testkit_shared::poll::wait_until;

use super::*;
use crate::images::real::{self, RUNNER_DIR};
use crate::support::{PATIENT, ready_entry};

/// The launcher's own files in a guest.
const STATE: &str = "usr/local/var/mayfly/state";

const LONG: Duration = PATIENT;

/// The contract's world over guests that run the real launcher. What a case asks of the launcher or
/// the runner it arranges in the guest's files; the rest is [`FakeTartGuests`]'s.
struct RealGuests(FakeTartGuests);

impl RealGuests {
    /// Builds the base through the image store.
    fn new() -> Self {
        let images = real::world();
        let (base, made) = runtime().block_on(real::materialise(&images, b"guests"));
        assert_eq!(made, Ok(()), "the base");
        Self(FakeTartGuests::over(images.into_fake(), base, LONG))
    }

    /// `path` in the guest `name`.
    fn at(&self, name: &str, path: &str) -> PathBuf {
        self.0.fake.home().join("guests").join(name).join(path)
    }

    fn file(&self, n: u32, path: &str) -> PathBuf {
        self.at(&vm(n).to_string(), path)
    }

    /// The runner's note `name` in VM `n`, once it is whole: a launch reports a started process, and
    /// the script gets to its notes a moment later.
    fn note(&self, n: u32, name: &str) -> String {
        let path = self.file(n, RUNNER_DIR).join(name);
        let mut text = String::new();
        wait_until(LONG, "the runner's notes", || {
            text = std::fs::read_to_string(&path).unwrap_or_default();
            text.ends_with('\n')
        });
        text
    }

    /// The supervisor's and the runner's pid in VM `n`.
    fn pids(&self, n: u32) -> Vec<i32> {
        let pids = self.note(n, "pids");
        pids.split_whitespace()
            .map(|pid| pid.parse().expect("a pid"))
            .collect()
    }

    /// Boots VM `n` and launches its runner.
    async fn launched(&self, n: u32) -> ProviderInstanceId {
        let id = self.boot(n).await.expect("boot");
        self.hold(handle(), n, CANARY);
        let launched = self.transport().launch(&vm(n), &id, handle()).await;
        assert_eq!(launched, Ok(LaunchAnswer::Delivered));
        id
    }

    /// A launch of VM `n` as the host's, past the status it reads first: the exit code and what the
    /// launcher answered.
    fn launch_again(&self, n: u32) -> (Option<i32>, String) {
        let name = vm(n).to_string();
        let mut child = self
            .0
            .fake
            .tart_command(&["exec", "-i", &name, LAUNCHER])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the fake tart runs");
        let mac = self.0.fake.mac(&name);
        let mut stdin = child.stdin.take().expect("stdin");
        // it answers without reading the config, so the pipe may be closed by then
        let _unread = stdin.write_all(format!("again {mac} 6\nconfig").as_bytes());
        drop(stdin);
        let out = child.wait_with_output().expect("it ends");
        let said = String::from_utf8(out.stdout).expect("text");
        (out.status.code(), said.replace(&mac, "<mac>"))
    }
}

/// Whether the process `pid` runs with its working directory below `tree`.
fn lives_in(pid: i32, tree: &std::path::Path) -> bool {
    std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd.starts_with(tree))
}

impl GuestWorld for RealGuests {
    type Transport = TartGuestTransport<MemorySecrets>;

    fn transport(&self) -> &Self::Transport {
        self.0.transport()
    }

    /// A daemon that comes back once the runners that were told to end did.
    fn restart(&mut self) {
        for n in self.0.ids.get_mut().keys().copied().collect::<Vec<_>>() {
            if self.file(n, RUNNER_DIR).join("exit-code").exists() {
                let exit = self.file(n, STATE).join("exit");
                wait_until(LONG, "the runner's recorded exit", || exit.exists());
            }
        }
        self.0.restart();
    }

    async fn boot(&self, n: u32) -> Result<ProviderInstanceId, String> {
        self.0.boot(n).await
    }

    fn hold(&self, handle: SecretHandle, n: u32, config: &str) {
        self.0.hold(handle, n, config);
    }

    fn foreign_lock(&self, n: u32) {
        self.0.foreign_lock(n);
    }

    fn change_mac(&self, n: u32) {
        self.0.change_mac(n);
    }

    fn misroute(&self, n: u32, to: u32) {
        self.0.misroute(n, to);
    }

    fn without_agent(&self, n: u32) {
        self.0.without_agent(n);
    }

    fn disk_away(&self) {
        self.0.disk_away();
    }

    fn disk_back(&self) {
        self.0.disk_back();
    }

    fn runner_exits(&self, n: u32, code: i32) {
        let file = self.file(n, RUNNER_DIR).join("exit-code");
        std::fs::write(file, code.to_string()).expect("the runner's exit code");
    }

    /// The launcher takes the config and starts the runner, and the exec is lost after it. The real
    /// launcher never prints a config, so nothing here does; the emulated one covers that.
    fn fails_after_config(&self, n: u32) {
        self.0.rule(&format!(
            "vm = \"{}\"\narg0 = \"{LAUNCHER}\"\nskip = 1\ntimes = 1\naction = \"fail_after_effect\"",
            vm(n)
        ));
    }

    fn write_log(&self, n: u32, text: &str) {
        std::fs::write(self.file(n, STATE).join("runner.log"), text).expect("the runner's log");
    }

    fn diagnostics_limit(&self) -> usize {
        self.0.diagnostics_limit()
    }

    /// What the runner says it was given: none when the launcher never claimed the guest for one.
    fn delivered(&self, n: u32) -> Vec<String> {
        if !self.file(n, STATE).join("launched").exists() {
            return Vec::new();
        }
        self.note(n, "received")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn artefact(&self, n: u32) -> Option<Vec<u8>> {
        self.0.artefact(n)
    }

    fn recorded_text(&self) -> Vec<String> {
        self.0.recorded_text()
    }

    fn child_environments(&self) -> Vec<BTreeSet<String>> {
        self.0.child_environments()
    }
}

/// Runs `cases` of the contract and gives those that failed. The contract is in two tests, since on a
/// busy machine all of it comes near the time one test may take.
fn failed(cases: &[GuestCase]) -> Vec<(GuestCase, String)> {
    cases
        .iter()
        .filter_map(|case| Some((*case, check_case(&RealGuests::new, *case).err()?)))
        .collect()
}

#[test]
fn should_pass_the_first_half_of_the_guest_transport_contract_when_the_guests_run_the_real_launcher()
 {
    // given
    let (cases, _) = GuestCase::ALL.split_at(GuestCase::ALL.len() / 2);

    // when
    let failed = failed(cases);

    // then
    assert_eq!(failed, []);
}

#[test]
fn should_pass_the_second_half_of_the_guest_transport_contract_when_the_guests_run_the_real_launcher()
 {
    // given
    let (_, cases) = GuestCase::ALL.split_at(GuestCase::ALL.len() / 2);

    // when
    let failed = failed(cases);

    // then
    assert_eq!(failed, []);
}

#[test]
fn should_answer_with_the_guests_own_facts_when_the_real_launcher_is_challenged() {
    // given
    let world = RealGuests::new();
    runtime().block_on(world.boot(1)).expect("boot");

    // when
    let nonce = Nonce::from_u128(7);
    let answer = runtime().block_on(world.transport().verify(&vm(1), nonce));

    // then
    let Ok(GuestAnswer::Verified(facts)) = answer else {
        panic!("{answer:?}");
    };
    assert_eq!(facts.os, mayfly_data::GuestOs::Linux);
}

#[test]
fn should_read_how_the_job_ended_when_its_runner_ends_after_the_launch() {
    let world = RealGuests::new();
    runtime().block_on(async {
        // given
        world.launched(1).await;
        let before = world.transport().runner_status(&vm(1)).await;
        let runner = world.pids(1)[1];

        // when: the runner ends while nobody asks
        let killed = Command::new("kill").arg(runner.to_string()).status();
        let exit = world.file(1, STATE).join("exit");
        wait_until(LONG, "the runner's recorded exit", || exit.exists());
        let after = world.transport().runner_status(&vm(1)).await;

        // then: 128 and the signal, as a shell has it
        assert!(killed.is_ok_and(|status| status.success()));
        assert_eq!(before, Ok(RunnerStatus::Running));
        assert_eq!(after, Ok(RunnerStatus::Exited { code: 143 }));
    });
}

#[test]
fn should_answer_launched_and_start_nothing_when_a_second_launch_comes() {
    // given
    let world = RealGuests::new();
    runtime().block_on(world.launched(1));

    // when
    let again = world.launch_again(1);

    // then
    let launched = "launched again <mac>\n".to_owned();
    assert_eq!(again, (Some(ALREADY_LAUNCHED), launched));
    assert_eq!(world.delivered(1), [sha256_hex(CANARY.as_bytes())]);
}

/// A clone that holds what a runner left would take that runner's end for its own.
#[test]
fn should_start_no_runner_and_be_no_base_when_a_guest_is_the_clone_of_a_used_one() {
    // given: a VM that ran a job, and an image made of it
    let images = real::world();
    let (base, made) = runtime().block_on(real::materialise(&images, b"guests"));
    assert_eq!(made, Ok(()));
    let mut world = RealGuests(FakeTartGuests::over(images.into_fake(), base, LONG));
    let id = runtime().block_on(world.launched(1));
    world.pids(1);
    let received = world.delivered(1);
    let grace = Millis::new(5_000);
    let stopped = runtime().block_on(world.0.provider.stop(&proof(1, &id), grace));
    assert_eq!(stopped, Ok(()));

    // when: a base of that VM is cloned and launched, as if nobody had looked
    let used = "mfb-used";
    let cloned = world.0.fake.tart(&["clone", &vm(1).to_string(), used]);
    assert!(cloned.status.success());
    let entry = ready_entry(&world.0.fake.home(), used, &world.0.fake.mac(used));
    world
        .0
        .fake
        .records()
        .update(|record| record.bases.insert(used.to_owned(), entry))
        .expect("record the base");
    world.0.base = BaseName::new(used).expect("a base name");
    runtime().block_on(world.boot(2)).expect("boot");
    let launch = world.launch_again(2);
    let set_up = world.0.fake.tart(&[
        "exec",
        &vm(2).to_string(),
        "/usr/bin/sudo",
        "-n",
        LAUNCHER,
        "setup",
        "0",
        "0",
    ]);

    // then
    assert_eq!(launch.0, Some(ALREADY_LAUNCHED));
    assert_eq!(launch.1, "launched again <mac>\n");
    assert_eq!(world.delivered(2), received, "only what the clone brought");
    assert_eq!(set_up.status.code(), Some(14), "{set_up:?}");
}

#[test]
fn should_leave_no_supervisor_and_no_runner_when_the_vm_is_stopped() {
    let world = RealGuests::new();
    runtime().block_on(async {
        // given
        let id = world.launched(1).await;
        let tree = world.file(1, "").canonicalize().expect("the guest's files");
        let pids = world.pids(1);
        let before: Vec<bool> = pids.iter().map(|pid| lives_in(*pid, &tree)).collect();

        // when
        let grace = Millis::new(5_000);
        let stopped = world.0.provider.stop(&proof(1, &id), grace).await;

        // then
        assert_eq!(before, [true, true], "the supervisor and the runner");
        assert_eq!(stopped, Ok(()));
        assert!(!pids.iter().any(|pid| lives_in(*pid, &tree)), "{pids:?}");
        let after = world.transport().runner_status(&vm(1)).await;
        assert_eq!(
            after,
            Err(VmError::Definite),
            "a stopped guest says nothing"
        );
    });
}
