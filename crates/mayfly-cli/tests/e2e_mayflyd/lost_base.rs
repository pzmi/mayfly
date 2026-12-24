//! A base that goes under a running daemon (OPS-01C), black-box: recorded lost once a later
//! listing confirms it, then pulled and materialised again; and a listing that keeps failing,
//! which `status` and `doctor` name while recovery waits for it.

use mayfly_fake_github::Flow;
use mayfly_testkit_shared::poll;
use serde_json::Value;

use crate::harness::{Reaped, World};
use crate::scale_set::{ALLOWED, Waiting, await_runner, finish, setup};

/// The local image base's name in the world's `TART_HOME`, and every name `tart list` shows that
/// is not an attempt's VM (the base and the pulled image).
fn base_and_image(world: &World) -> (String, Vec<String>) {
    let held: Vec<String> = world
        .all_vms()
        .into_iter()
        .filter(|name| !name.starts_with("mf-"))
        .collect();
    let base = held
        .iter()
        .find(|name| !name.contains('/'))
        .expect("the image base")
        .clone();
    (base, held)
}

/// Waits for the VM of one job to be launched, hands it `job` and runs it to its end.
fn run_job(world: &World, job: u64, earlier: &[&str]) -> Waiting {
    let _launched = world.await_events(
        world.budget.waits(),
        "a runner launched on a new VM, in mayfly events",
        |events| {
            events.attempts().values().any(|h| {
                h.has("runner_launched") && h.vm.as_deref().is_some_and(|vm| !earlier.contains(&vm))
            })
        },
    );
    let waiting = if earlier.is_empty() {
        await_runner(world)
    } else {
        let (attempt, vm) = world
            .events()
            .attempts()
            .into_iter()
            .find_map(|(id, h)| {
                let vm = h.vm.clone()?;
                (h.has("runner_launched") && !earlier.contains(&vm.as_str())).then_some((id, vm))
            })
            .expect("the new attempt");
        let runner = world.github.runner_named(&vm).expect("its runner");
        world
            .github
            .fake
            .set_runner_online(runner, true)
            .expect("the runner reports in");
        Waiting {
            attempt,
            vm,
            runner,
        }
    };
    world
        .github
        .fake
        .start_job(job, waiting.runner)
        .expect("the runner takes the job");
    let _done = finish(world, &waiting, job);
    waiting
}

#[test]
fn should_pull_and_materialise_again_and_run_a_job_when_the_base_is_deleted_under_a_running_daemon()
{
    // given: a daemon that ran one job, its VM gone, and its base and pulled image held
    let world = World::new(&setup(Flow::Direct, 1, ALLOWED));
    let reaped = Reaped(&world);
    let first = world.github.queue(1, "site", "push", "");
    let daemon = world.start();
    let ran = run_job(&world, first, &[]);
    let (_, held) = base_and_image(&world);

    // when: both are deleted by hand, and nothing asks for a VM
    for name in &held {
        world.tart(&["delete", name]);
    }
    let lost = world.await_events(
        world.budget.waits(),
        "the base recorded lost and materialised again, in mayfly events",
        |events| {
            events.payloads("base_lost").count() == 1
                && events.payloads("image_materialised").count() == 2
        },
    );
    let second = world.github.queue(2, "site", "push", "");
    let again = run_job(&world, second, &[&ran.vm]);

    // then: the loss was recorded, which only an asked listing confirms
    // (`tests/store/placement/restart/lost.rs`), and the next job ran on a new VM cloned from
    // the base built again
    assert_eq!(lost.payloads("base_lost").count(), 1);
    assert!(world.github.finished(second, "succeeded"));
    assert_ne!(again.vm, ran.vm);
    let stopped = daemon.terminate();
    drop(reaped);
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
}

/// Replaces fake-tart's `faults.toml`, by a rename: the daemon's `tart` commands read it
/// meanwhile.
fn write_faults(world: &World, rules: &str) {
    let next = world.tart_home().join(".faults.toml.next");
    std::fs::write(&next, rules).expect("the new rules");
    std::fs::rename(&next, world.tart_home().join("faults.toml")).expect("the rules replaced");
}

/// The `listing` check of `mayfly doctor --json`.
fn listing_check(world: &World) -> Value {
    let output = world.mayfly(&["doctor", "--json"]);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    report["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|c| c["name"] == "listing"))
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn should_name_the_failing_image_listing_until_it_answers_when_recovery_waits_for_it() {
    // given: a daemon that placed its image and stopped, and a `tart list --source oci` that now
    // fails, which fails the image listing and leaves the VM listing whole
    let world = World::new(&setup(Flow::Direct, 1, ALLOWED));
    let reaped = Reaped(&world);
    let daemon = world.start();
    let _placed = world.await_events(
        world.budget.waits(),
        "the image materialised, in mayfly events",
        |events| events.payloads("image_materialised").count() == 1,
    );
    assert_eq!(daemon.terminate().code, Some(0));
    let faults = world.tart_home().join("faults.toml");
    let rules = std::fs::read_to_string(&faults).expect("fake-tart's rules");
    let failing = format!(
        "{rules}\n[[rule]]\nid = \"oci-list-fails\"\ncommand = \"list\"\narg0 = \"oci\"\naction = \"fail_before_effect\"\n"
    );
    write_faults(&world, &failing);

    // when: it starts again
    let mut daemon = world.start_unready();
    let mut status = Value::Null;
    poll::wait_until(
        world.budget.waits(),
        "the failing listing, in mayfly status",
        || {
            status = world.status();
            !status["hosts"][0]["failing_listing"].is_null()
        },
    );
    let held = listing_check(&world);
    write_faults(&world, &rules);
    daemon.ready(world.budget.waits());
    let after = world.status();

    // then: status and doctor named the host, the listing and that recovery waited, until the
    // listing answered
    let host = &status["hosts"][0];
    assert_eq!(host["failing_listing"]["listing"], "images", "{status}");
    assert_eq!(host["failing_listing"]["recovery_waits"], true, "{status}");
    assert_eq!(status["run"]["ready"], false, "{status}");
    assert!(
        host["failing_listing"]["since"]
            .as_u64()
            .is_some_and(|at| at > 0)
    );
    assert_eq!(held["verdict"], "fail", "{held}");
    let detail = held["detail"].as_str().unwrap_or_default();
    let name = host["host"].as_str().expect("the host's id");
    assert!(
        detail.contains(name) && detail.contains("tart list --source oci"),
        "{held}"
    );
    assert!(after["hosts"][0]["failing_listing"].is_null(), "{after}");
    let stopped = daemon.terminate();
    drop(reaped);
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
}
