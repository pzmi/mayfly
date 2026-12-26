//! A base that goes under a running daemon (OPS-01C), black-box: recorded lost once a later
//! listing confirms it, then pulled and materialised again; a listing that keeps failing,
//! which `status` and `doctor` name while recovery waits for it; and a base whose `tart clone` goes
//! on after its run was killed (CP-26).

use mayfly_fake_github::Flow;
use mayfly_testkit_shared::poll;
use serde_json::Value;

use crate::harness::{Events, Reaped, World};
use crate::scale_set::{ALLOWED, Waiting, await_runner, finish, setup};
use crate::walking_skeleton::HungClone;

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

#[test]
fn should_delete_the_finished_vm_and_admit_nothing_when_the_images_cannot_be_listed() {
    // given: a runner launched and not yet taken, mayflyd killed, its VM stopped since, and a
    // `tart list --source oci` that fails
    let world = World::new(&setup(Flow::Direct, 1, ALLOWED));
    let reaped = Reaped(&world);
    let first = world.start();
    world.github.queue(1, "site", "push", "");
    let launched = world.await_events(
        world.budget.waits(),
        "a runner launched, in mayfly events",
        |events| events.attempts().values().any(|h| h.has("runner_launched")),
    );
    let vm = launched
        .attempts()
        .into_values()
        .find_map(|h| h.vm.clone())
        .expect("its VM");
    first.kill();
    world.tart(&["stop", &vm]);
    let faults = world.tart_home().join("faults.toml");
    let rules = std::fs::read_to_string(&faults).expect("fake-tart's rules");
    write_faults(
        &world,
        &format!(
            "{rules}\n[[rule]]\nid = \"oci-list-fails\"\ncommand = \"list\"\narg0 = \"oci\"\naction = \"fail_before_effect\"\n"
        ),
    );

    // when: it starts again
    let mut daemon = world.start_unready();
    poll::wait_until(world.budget.waits(), "the stopped VM deleted", || {
        !world.vms().contains(&vm)
    });
    let mut status = Value::Null;
    poll::wait_until(
        world.budget.waits(),
        "the cleanup, in mayfly status",
        || {
            status = world.status();
            status["run"]["cleanup"] == true
        },
    );
    write_faults(&world, &rules);
    daemon.ready(world.budget.waits());
    let after = world.status();

    // then: deleted while nothing was admitted, and the run completed once the images listed
    assert_eq!(status["run"]["ready"], false, "{status}");
    assert_eq!(status["hosts"][0]["admission_open"], false, "{status}");
    assert!(after["run"]["cleanup"].is_null(), "{after}");
    assert_eq!(after["hosts"][0]["admission_open"], true, "{after}");
    let stopped = daemon.terminate();
    drop(reaped);
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
}

#[test]
fn should_hold_the_next_start_when_the_images_cannot_be_listed() {
    // given: one runner launched, a second attempt's clone held once it has cloned, then
    // mayflyd killed, the first VM stopped since, and a `tart list --source oci` that fails
    let world = World::new(&setup(Flow::Direct, 2, ALLOWED));
    let reaped = Reaped(&world);
    let first = world.start();
    world.github.queue(1, "site", "push", "");
    let launched = world.await_events(
        world.budget.waits(),
        "a runner launched, in mayfly events",
        |events| events.attempts().values().any(|h| h.has("runner_launched")),
    );
    let finished = launched
        .attempts()
        .into_values()
        .find_map(|h| h.vm.clone())
        .expect("its VM");
    let faults = world.tart_home().join("faults.toml");
    let rules = std::fs::read_to_string(&faults).expect("fake-tart's rules");
    write_faults(
        &world,
        &format!(
            "{rules}\n[[rule]]\nid = \"attempt-clone-hangs\"\ncommand = \"clone\"\ntimes = 1\naction = \"hang_after_effect\"\n"
        ),
    );
    world.github.queue(2, "site", "push", "");
    let (mut hung, argv) = HungClone::landed(&world);
    let second = argv.get(2).cloned().unwrap_or_default();
    let cloning = world.await_events(
        world.budget.waits(),
        "the held clone's send recorded (`directive_sent`), in mayfly events",
        |events| {
            events
                .attempts()
                .values()
                .any(|h| h.vm.as_deref() == Some(second.as_str()) && h.has("directive_sent"))
        },
    );
    let attempt = cloning
        .attempts()
        .into_iter()
        .find_map(|(id, h)| (h.vm.as_deref() == Some(second.as_str())).then_some(id))
        .expect("the second attempt");
    first.kill();
    hung.end();
    world.tart(&["stop", &finished]);
    write_faults(
        &world,
        &format!(
            "{rules}\n[[rule]]\nid = \"oci-list-fails\"\ncommand = \"list\"\narg0 = \"oci\"\naction = \"fail_before_effect\"\n"
        ),
    );

    // when: it starts again, the first VM is deleted and the second attempt's start is issued,
    // and only then are the images listed
    let mut daemon = world.start_unready();
    let stream = format!("attempt-{attempt}");
    let issued = |events: &Events| {
        events
            .0
            .iter()
            .filter(|e| e["stream"] == stream.as_str() && e["kind"] == "directive_issued")
            .count()
    };
    let waiting = world.await_events(
        world.budget.waits(),
        "the second attempt's start issued, in mayfly events",
        |events| issued(events) == 2,
    );
    poll::wait_until(world.budget.waits(), "the stopped VM deleted", || {
        !world.vms().contains(&finished)
    });
    let held = world.effects("vm_started");
    write_faults(&world, &rules);
    daemon.ready(world.budget.waits());
    let events = world.await_events(
        world.budget.waits(),
        "the second attempt's VM booted, in mayfly events",
        |events| events.has(&attempt, "vm_booted"),
    );
    let stopped = daemon.terminate();
    drop(reaped);

    // then: the start went out only once recovery had completed, and no failure was counted
    // against the pool
    assert_eq!(issued(&waiting), 2);
    assert!(!held.contains(&second), "{held:?}");
    // `mayfly events` groups by stream, so the order across streams is read from the store's
    // clock
    let second_of = |kind: &str, stream: &str| {
        events
            .0
            .iter()
            .filter(|e| {
                e["kind"] == kind && e["stream"].as_str().is_some_and(|s| s.starts_with(stream))
            })
            .filter_map(|e| e["recorded_at"].as_u64())
            .nth(1)
    };
    let completed = second_of("recovery_completed", "hostrun-");
    let sent = second_of("directive_sent", &stream);
    assert!(
        completed.is_some() && completed <= sent,
        "{completed:?} {sent:?}"
    );
    assert_eq!(events.payloads("attempt_failure_counted").count(), 0);
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
}

/// A daemon that ran one job on `world`'s `TART_HOME`, then was drained and stopped: what every
/// procedure of the runbook's "Moving the Tart folder" starts from.
fn ran_drained_and_stopped(world: &World) -> Waiting {
    let first = world.github.queue(1, "site", "push", "");
    let daemon = world.start();
    let ran = run_job(world, first, &[]);
    assert!(world.mayfly(&["host", "drain"]).status.success());
    poll::wait_until(
        world.budget.waits(),
        "no VM left, in mayfly vm list",
        || {
            let listed = world.mayfly(&["vm", "list", "--json"]).stdout;
            serde_json::from_slice::<Value>(&listed)
                .is_ok_and(|listed| listed["vms"].as_array().is_some_and(Vec::is_empty))
        },
    );
    assert_eq!(daemon.terminate().code, Some(0));
    ran
}

/// Starts again, resumes the host and runs a second job; the journal's events afterwards.
fn resumed_and_ran(world: &World, earlier: &Waiting) -> Events {
    let daemon = world.start();
    assert!(world.mayfly(&["host", "resume"]).status.success());
    let second = world.github.queue(2, "site", "push", "");
    let again = run_job(world, second, &[&earlier.vm]);
    assert!(world.github.finished(second, "succeeded"));
    assert_ne!(again.vm, earlier.vm);
    let events = world.events();
    assert_eq!(daemon.terminate().code, Some(0));
    events
}

#[test]
fn should_run_again_on_a_new_tart_home_when_it_has_no_floor_file() {
    // given: a drained and stopped host, and its config edited to an empty folder
    let world = World::new(&setup(Flow::Direct, 1, ALLOWED));
    let reaped = Reaped(&world);
    let ran = ran_drained_and_stopped(&world);
    let old = world.tart_home();
    let new = world.state().join("tart-new");
    let _leash = world.new_tart_home(&new);
    world.move_tart_home(&new);

    // when: it is started as it is
    let events = resumed_and_ran(&world, &ran);

    // then: the base was recorded lost and built again in the new folder, and a job ran; the
    // old folder kept its base
    assert_eq!(events.payloads("base_lost").count(), 1);
    assert_eq!(events.payloads("image_materialised").count(), 2);
    let kept = old
        .join("vms")
        .read_dir()
        .expect("the old folder's VMs")
        .any(|entry| entry.is_ok_and(|e| e.file_name().to_string_lossy().starts_with("mfb-")));
    assert!(kept, "the old folder keeps its base");
    drop(reaped);
}

#[test]
fn should_run_on_the_same_base_when_the_tart_home_is_renamed() {
    // given: a drained and stopped host
    let world = World::new(&setup(Flow::Direct, 1, ALLOWED));
    let reaped = Reaped(&world);
    let ran = ran_drained_and_stopped(&world);
    let (base, _) = base_and_image(&world);

    // when: the folder is renamed on its volume and the config follows
    let new = world.state().join("tart-renamed");
    std::fs::rename(world.tart_home(), &new).expect("renamed");
    world.move_tart_home(&new);
    let events = resumed_and_ran(&world, &ran);

    // then: nothing was lost or built again
    assert_eq!(events.payloads("base_lost").count(), 0);
    assert_eq!(events.payloads("image_materialised").count(), 1);
    assert_eq!(base_and_image(&world).0, base);
    drop(reaped);
}

#[test]
fn should_build_the_base_again_when_a_quarantined_entry_and_its_vm_are_removed() {
    // given: a stopped host whose one base is quarantined. No daemon starts between this and
    // the removal, so this pins the way out, not the refusal of a quarantined base
    // (`tests/tart/images.rs` of the adapter does)
    let world = World::new(&setup(Flow::Direct, 1, ALLOWED));
    let reaped = Reaped(&world);
    let ran = ran_drained_and_stopped(&world);
    let (base, _) = base_and_image(&world);
    let registry = world.state().join("images").join("bases.json");
    let read = || -> Value {
        serde_json::from_slice(&std::fs::read(&registry).expect("the registry")).expect("json")
    };
    let mut record = read();
    record["bases"][&base]["state"] = "quarantined".into();
    record["bases"][&base]["quarantine"] = "integrity_changed".into();
    std::fs::write(&registry, record.to_string()).expect("quarantined");

    // when: the runbook's way out, the VM and then the entry
    world.tart(&["delete", &base]);
    let mut record = read();
    record["bases"]
        .as_object_mut()
        .expect("the bases")
        .remove(&base);
    std::fs::write(&registry, record.to_string()).expect("the entry removed");
    let events = resumed_and_ran(&world, &ran);

    // then: the base was recorded lost, built again, and a job ran on it
    assert_eq!(events.payloads("base_lost").count(), 1);
    assert_eq!(events.payloads("image_materialised").count(), 2);
    assert_eq!(read()["bases"][&base]["state"], "ready");
    drop(reaped);
}

/// CP-26: the run is killed in the middle of the base's `tart clone`, which goes on. A listing without
/// the base says nothing of how it ends, so the next run waits for it and builds nothing beside it. The
/// build that follows waits a minute (`tests/store/placement/waits.rs` of the control plane).
#[test]
fn should_settle_the_build_only_after_the_clone_has_ended_when_its_run_was_killed() {
    // given: a daemon killed while the first clone, the base's, hangs before it did anything
    let world = World::new(&setup(Flow::Direct, 1, ALLOWED));
    let faults = world.tart_home().join("faults.toml");
    let rules = std::fs::read_to_string(&faults).expect("fake-tart's rules");
    write_faults(
        &world,
        &format!(
            "{rules}\n[[rule]]\nid = \"attempt-clone-hangs\"\ncommand = \"clone\"\ntimes = 1\naction = \"hang\"\n"
        ),
    );
    let reaped = Reaped(&world);
    let first = world.start();
    let (mut hung, argv) = HungClone::landed(&world);
    let base = argv.get(2).cloned().unwrap_or_default();
    assert!(base.starts_with("mfb-"), "{argv:?}");
    let _sent = world.await_events(
        world.budget.waits(),
        "the build's send recorded, in mayfly events",
        |events| events.payloads("placement_directive_sent").count() == 2,
    );
    first.kill();

    // when: the next run has recovered, which takes a complete listing
    let second = world.start();
    let open = world.events();
    let clones = |world: &World| {
        let calls = world.invocations().into_iter();
        let made = calls.filter(|r| r["event"] == "effect" && r["kind"] == "vm_cloned");
        made.filter(|r| r["vm"] == base.as_str()).count()
    };
    let beside = clones(&world);
    hung.end();
    let settled = world.await_events(
        world.budget.waits(),
        "the build settled, in mayfly events",
        |events| events.payloads("placement_directive_not_applied").count() == 1,
    );

    // then: the build stayed unknown while the clone was at work, and is due again after it
    let count = |events: &Events, kind: &str| events.payloads(kind).count();
    assert_eq!(count(&open, "placement_outcome_unknown"), 1);
    assert_eq!(count(&open, "placement_directive_not_applied"), 0);
    assert_eq!(beside, 0);
    assert_eq!(count(&settled, "placement_left_behind"), 0);
    assert_eq!(count(&settled, "placement_failed"), 0);
    let stopped = second.terminate();
    drop(reaped);
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
}

/// CP-26: the same, once the clone has made its VM. Nothing proves that VM to be the base, so it is kept,
/// nothing is built over it, and `status` and `doctor` name it.
#[test]
fn should_fail_the_image_and_name_the_vm_when_a_killed_runs_clone_left_one() {
    // given: a daemon killed while the base's clone hangs, its VM made
    let world = World::new(&setup(Flow::Direct, 1, ALLOWED));
    let faults = world.tart_home().join("faults.toml");
    let rules = std::fs::read_to_string(&faults).expect("fake-tart's rules");
    write_faults(
        &world,
        &format!(
            "{rules}\n[[rule]]\nid = \"attempt-clone-hangs\"\ncommand = \"clone\"\ntimes = 1\naction = \"hang_after_effect\"\n"
        ),
    );
    let reaped = Reaped(&world);
    let first = world.start();
    let (mut hung, argv) = HungClone::landed(&world);
    let base = argv.get(2).cloned().unwrap_or_default();
    let _sent = world.await_events(
        world.budget.waits(),
        "the build's send recorded, in mayfly events",
        |events| events.payloads("placement_directive_sent").count() == 2,
    );
    first.kill();

    // when: the next run has recovered, and the clone then ends
    let second = world.start();
    let open = world.events();
    hung.end();
    let settled = world.await_events(
        world.budget.waits(),
        "what the clone left, in mayfly events",
        |events| events.payloads("placement_left_behind").count() == 1,
    );
    let status = world.status();
    let doctor = world.mayfly(&["doctor", "--json"]);

    // then: not before the clone had ended, and the VM is still there
    let count = |events: &Events, kind: &str| events.payloads(kind).count();
    assert_eq!(count(&open, "placement_left_behind"), 0);
    assert_eq!(
        count(&settled, "placement_directive_issued"),
        2,
        "none since"
    );
    assert!(world.all_vms().contains(&base));
    let image = &status["hosts"][0]["images"][0];
    assert_eq!(image["phase"], "failed", "{status}");
    assert_eq!(image["left_behind"], serde_json::json!([base]), "{status}");
    let doctor = String::from_utf8_lossy(&doctor.stdout).into_owned();
    assert!(doctor.contains(&base), "{doctor}");
    let stopped = second.terminate();
    drop(reaped);
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
}

/// CP-26: an image goes back and forth. Tart refuses to delete its base once, which leaves it half removed:
/// mayfly removes it by itself, so the image is not lost for the pool that pins it again.
#[test]
fn should_build_the_image_again_when_tart_refused_its_eviction_once() {
    // given: an image placed, and then another one pinned, with a `tart delete` that fails once
    let world = World::new(&setup(Flow::Direct, 1, ALLOWED));
    let reaped = Reaped(&world);
    let built = |world: &World, n: usize| {
        world.await_events(
            world.budget.waits(),
            "the pinned image materialised, in mayfly events",
            |events| events.payloads("image_materialised").count() == n,
        )
    };
    let first = world.start();
    let _placed = built(&world, 1);
    let (base, _) = base_and_image(&world);
    assert_eq!(first.terminate().code, Some(0));
    let rules = std::fs::read_to_string(world.tart_home().join("faults.toml"));
    write_faults(
        &world,
        &format!(
            "{}\n[[rule]]\nid = \"delete-fails\"\ncommand = \"delete\"\ntimes = 1\naction = \"fail_before_effect\"\n",
            rules.expect("fake-tart's rules")
        ),
    );
    world.swap_the_pin();

    // when: the eviction is refused and the base goes all the same, without a restart; and the first image
    // is pinned again
    let second = world.start();
    let _refused = world.await_events(
        world.budget.waits(),
        "the eviction refused, in mayfly events",
        |events| events.payloads("placement_directive_refused").count() == 1,
    );
    poll::wait_until(world.budget.waits(), "the half-removed base gone", || {
        !world.all_vms().contains(&base)
    });
    let _other = built(&world, 2);
    assert_eq!(second.terminate().code, Some(0));
    world.swap_the_pin();
    let third = world.start();
    let again = built(&world, 3);

    // then: no placement failed over it
    assert!(world.all_vms().contains(&base));
    for kind in ["placement_left_behind", "placement_failed"] {
        assert_eq!(again.payloads(kind).count(), 0, "{kind}");
    }
    let stopped = third.terminate();
    drop(reaped);
    assert_eq!(stopped.code, Some(0), "SIGTERM is a clean stop");
}
