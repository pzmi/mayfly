//! One job through the shipped `mayflyd` with mayfly's own launcher in the guest (IMG-01): the daemon
//! reads the launcher from its folder, the base is made with it, and the runner is started by it,
//! as a process that outlives the `tart exec` of its launch. Only the VM and the runner are made up:
//! fake-tart runs the launcher's file as the guest's program, and the runner is a shell script.
//!
//! It waits for the daemon's ready line, for events of the attempt (`runner_launched`,
//! `runner_exited`, `vm_deleted`, `slot_released`) and for the note its own runner makes by a rename.

use std::io::Write as _;

use mayfly_fake_github::Flow;
use mayfly_testkit_shared::poll;

use crate::harness::{Demand, Reaped, Setup, World};

/// Notes the config it was given, then runs until its test writes an exit code into `end`. Left
/// alone it ends by itself, once no test can still wait for it.
const RUN: &str = r#"#!/bin/bash
mkfifo end
exec 3<>end
printf '%s' "$ACTIONS_RUNNER_INPUT_JITCONFIG" > config.new
mv config.new config
read -r -t 120 code <&3
exit "${code:-99}"
"#;

#[test]
fn should_run_one_job_to_its_exit_code_when_the_guest_has_the_real_launcher() {
    // given
    let world = World::new(&Setup {
        demand: Demand {
            vm_slots: 1,
            min_prepared: 1,
            max_running: 1,
        },
        flow: Flow::Acquire,
        pool: "",
        job_ms: None,
        faults: "",
    })
    .with_the_real_launcher(RUN);
    let reaped = Reaped(&world);
    let job = world.github.queue_job(9);
    let daemon = world.start();

    // when: the runner is started and given the job, and ends
    let launched = world.await_events(
        world.budget.waits(),
        "the runner launched, in mayfly events",
        |events| {
            let attempts = events.attempts();
            attempts.values().any(|h| h.has("runner_launched"))
        },
    );
    let attempts = launched.attempts();
    let (attempt, vm) = attempts
        .iter()
        .find(|(_, h)| h.has("runner_launched"))
        .and_then(|(id, h)| Some((id.clone(), h.vm.clone()?)))
        .expect("the attempt and its VM");
    let runner = world.runner_dir(&vm);
    // `runner_launched` says that it was started; its note comes a moment later
    poll::wait_until(world.budget.waits(), "the runner's note", || {
        runner.join("config").exists()
    });
    let config = std::fs::read_to_string(runner.join("config")).expect("the note");
    let registered = world
        .github
        .runner_named(&vm)
        .expect("the runner at GitHub");
    poll::wait_until(world.budget.waits(), "GitHub gives it the job", || {
        world.github.fake.start_job(job, registered).is_ok()
    });
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(runner.join("end"))
        .and_then(|mut end| end.write_all(b"7\n"))
        .expect("the runner is told to end");
    let mut completed = false;
    let events = world.await_events(
        world.budget.waits(),
        "the runner's exit recorded, its VM deleted and its slot released, in mayfly events",
        |events| {
            if !completed && events.has(&attempt, "runner_exited") {
                let done = world.github.fake.complete_job(job, "failed");
                completed = done.is_ok();
            }
            events.has(&attempt, "vm_deleted") && events.released(&attempt)
        },
    );
    let stopped = daemon.terminate();
    drop(reaped);

    // then
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
    assert!(
        world.github.fake.issued_tokens().contains(&config),
        "the runner was given a config that GitHub issued"
    );
    let codes: Vec<_> = events
        .payloads("runner_exited")
        .map(|exited| exited["code"].clone())
        .collect();
    assert_eq!(codes, [7]);
    assert!(world.github.finished(job, "failed"));
    assert!(world.effects("vm_deleted").contains(&vm), "deleted by tart");
    assert!(!runner.exists(), "and its files with it");
    let log = std::fs::read_to_string(world.tart_home().join("invocations.jsonl"));
    world
        .github
        .assert_absent_from(&log.expect("the fake's log"), "the tart log");
    world
        .github
        .assert_absent_from(&world.daemon_output(), "mayflyd's stderr");
}
