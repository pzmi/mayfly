//! What the adapter promises about every `tart` call, read from the fake's invocation log: the
//! environment (`TART_HOME` and `TART_NO_AUTO_PRUNE` on every call, plan §8.2), argv shapes
//! (clone never `--overwrite`, clone only from a local base then `set --random-mac`, with
//! `--random-serial` for a macOS base), and the version probe.

use mayfly_adapter_tart::{ProbeError, TartProvider};
use mayfly_data::{Ambiguity, Inventory, InventoryGap, VmError, VmProvider};
use mayfly_domain::Millis;
use mayfly_testkit_data::provider_contract::{START_MEMORY, base, proof, vm};
use serde_json::Value;

use crate::support::Fake;
use crate::witness;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

fn argv(record: &Value) -> Vec<String> {
    record["argv"]
        .as_array()
        .map(|args| {
            args.iter()
                .filter_map(|a| a.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn should_set_tart_home_and_no_auto_prune_on_every_call_when_the_adapter_runs_tart() {
    // given
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let seeding = fake.events("invoke").len();
    let provider = fake.provider();
    let runtime = runtime();
    let options = mayfly_data::RunOptions {
        resources: mayfly_domain::Resources::new(START_MEMORY, 0),
    };

    // when
    runtime.block_on(async {
        let id = provider.clone_vm(&base(), &vm(1)).await.expect("clone");
        provider.start(&vm(1), &options).await.expect("start");
        let _listed = provider.inventory().await;
        provider
            .stop(&proof(1, &id), Millis::new(5_000))
            .await
            .expect("stop");
        provider.delete(&proof(1, &id)).await.expect("delete");
        provider.probe().await.expect("probe");
    });

    // then
    let calls: Vec<Value> = fake.events("invoke").into_iter().skip(seeding).collect();
    let commands: Vec<String> = calls.iter().map(|c| argv(c)[0].clone()).collect();
    for command in [
        "get",
        "clone",
        "set",
        "run",
        "list",
        "stop",
        "delete",
        "--version",
    ] {
        assert!(
            commands.iter().any(|c| c == command),
            "{command} in {commands:?}"
        );
    }
    for call in &calls {
        let env = call["env"].as_object().expect("env");
        assert!(env.contains_key("TART_NO_AUTO_PRUNE"), "{call}");
        assert_eq!(
            env["TART_HOME"].as_str(),
            Some(fake.home().to_str().expect("utf-8")),
            "{call}"
        );
    }
}

#[test]
fn should_clone_from_the_local_base_then_draw_a_random_mac_when_cloning() {
    for linux in [false, true] {
        // given
        let fake = Fake::new();
        if linux {
            fake.seed_linux_base(base().as_str());
        } else {
            fake.seed_base(base().as_str());
        }
        let seeding = fake.events("invoke").len();
        let provider = fake.provider();

        // when
        let id = runtime()
            .block_on(provider.clone_vm(&base(), &vm(1)))
            .expect("clone");

        // then: a macOS clone also gets its own serial; a Linux one has none
        let calls: Vec<Vec<String>> = fake
            .events("invoke")
            .iter()
            .skip(seeding)
            .map(argv)
            .collect();
        let name = vm(1).to_string();
        let set = if linux {
            vec!["set", name.as_str(), "--random-mac"]
        } else {
            vec!["set", name.as_str(), "--random-mac", "--random-serial"]
        };
        assert_eq!(
            calls,
            vec![
                vec!["get", base().as_str(), "--format", "json"],
                vec!["clone", base().as_str(), name.as_str()],
                set,
                vec!["get", name.as_str(), "--format", "json"],
            ]
            .into_iter()
            .map(|args| args.into_iter().map(str::to_owned).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
            "linux: {linux}"
        );
        let info: Value =
            serde_json::from_slice(&fake.tart(&["get", &name, "--format", "json"]).stdout)
                .expect("get json");
        assert_eq!(info["MACAddress"].as_str(), Some(id.as_str()));
    }
}

#[test]
fn should_answer_unknown_and_touch_nothing_when_the_clone_name_appeared_meanwhile() {
    // given: the executor re-observed the name and found nothing; then a `tart clone` of that
    // name left running by a killed daemon finished, before this clone runs
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let name = vm(1).to_string();
    let orphan = fake.tart(&["clone", base().as_str(), &name]);
    assert!(orphan.status.success(), "{orphan:?}");
    let before: Value =
        serde_json::from_slice(&fake.tart(&["get", &name, "--format", "json"]).stdout)
            .expect("get json");
    let seeding = fake.events("invoke").len();
    let provider = fake.provider();

    // when
    let answer = runtime().block_on(provider.clone_vm(&base(), &vm(1)));

    // then: Unknown, which the inventory resolves by the name, never a definite refusal; and
    // the VM it did not make is left as it was (no `set`, no overwrite)
    assert_eq!(answer, Err(VmError::Ambiguous(Ambiguity::ProcessLost)));
    let calls: Vec<Vec<String>> = fake
        .events("invoke")
        .iter()
        .skip(seeding)
        .map(argv)
        .collect();
    assert!(
        calls
            .iter()
            .all(|c| c[0] != "set" && !c.iter().any(|a| a == "--overwrite")),
        "{calls:?}"
    );
    assert!(calls.iter().any(|c| c[0] == "clone"), "{calls:?}");
    let after: Value =
        serde_json::from_slice(&fake.tart(&["get", &name, "--format", "json"]).stdout)
            .expect("get json");
    assert_eq!(after["MACAddress"], before["MACAddress"]);
}

#[test]
fn should_refuse_to_clone_an_oci_image_when_it_is_not_a_local_base() {
    // given
    let fake = Fake::new();
    assert!(fake.tart(&["pull", base().as_str()]).status.success());
    let provider = fake.provider();

    // when
    let cloned = runtime().block_on(provider.clone_vm(&base(), &vm(1)));

    // then
    assert_eq!(cloned, Err(mayfly_data::VmError::Definite));
    assert!(
        fake.events("invoke")
            .iter()
            .all(|r| r["argv"][0] != "clone")
    );
}

#[test]
fn should_report_incomplete_when_a_vm_description_does_not_parse() {
    // given
    let fake = Fake::new();
    assert!(fake.tart(&["create", "foreign-vm"]).status.success());
    fake.faults(
        "[[rule]]\ncommand = \"get\"\naction = \"corrupt_output\"\ncorrupt = \"truncate\"\n",
    );
    let provider = fake.provider();

    // when
    let inventory = runtime().block_on(provider.inventory());

    // then
    assert_eq!(
        inventory,
        Inventory::Incomplete {
            reason: InventoryGap::Unparseable
        }
    );
}

fn listed_names(inventory: &Inventory) -> Option<Vec<String>> {
    match inventory {
        Inventory::Complete { vms } => Some(vms.iter().map(|vm| vm.name.clone()).collect()),
        Inventory::Incomplete { .. } => None,
    }
}

#[test]
fn should_leave_a_vm_out_of_a_complete_listing_when_it_vanishes_between_list_and_get() {
    // given
    let fake = Fake::new();
    assert!(fake.tart(&["create", "foreign-a"]).status.success());
    assert!(fake.tart(&["create", "foreign-b"]).status.success());
    fake.faults(
        "[[rule]]\ncommand = \"get\"\nvm = \"foreign-a\"\ntimes = 1\naction = \"vanish_before_effect\"\n",
    );
    let provider = fake.provider();

    // when
    let inventory = runtime().block_on(provider.inventory());

    // then
    assert_eq!(
        listed_names(&inventory),
        Some(vec!["foreign-b".to_owned()]),
        "{inventory:?}"
    );
    let commands: Vec<Vec<String>> = fake.events("invoke").iter().map(argv).collect();
    let listed_at = commands.iter().position(|c| c[0] == "list");
    let got_at = commands
        .iter()
        .position(|c| c[0] == "get" && c[1] == "foreign-a");
    assert!(
        matches!((listed_at, got_at), (Some(l), Some(g)) if l < g),
        "the list showed the VM, then its get found it gone: {commands:?}"
    );
    assert_eq!(fake.exists("foreign-a"), None);
}

#[test]
fn should_report_incomplete_when_the_get_of_a_listed_vm_fails_any_other_way() {
    // given: every answer Tart does not give for a missing VM (what the adapter sees does not
    // depend on whether the VM went meanwhile)
    let failures = [
        (
            "an exit 2 of another kind",
            "action = \"fail_before_effect\"\nexit_code = 2\nstderr = \"VM \\\"foreign-a\\\" is not running\"",
            InventoryGap::ListFailed,
        ),
        (
            "the missing-VM text with exit 1",
            "action = \"fail_before_effect\"\nexit_code = 1\nstderr = \"the specified VM \\\"foreign-a\\\" does not exist\"",
            InventoryGap::ListFailed,
        ),
        (
            "the missing-VM text for another VM",
            "action = \"fail_before_effect\"\nexit_code = 2\nstderr = \"the specified VM \\\"foreign-b\\\" does not exist\"",
            InventoryGap::ListFailed,
        ),
        (
            "the missing-VM text behind a prefix",
            "action = \"fail_before_effect\"\nexit_code = 2\nstderr = \"Error: the specified VM \\\"foreign-a\\\" does not exist\"",
            InventoryGap::ListFailed,
        ),
        (
            "a get that does not parse",
            "action = \"corrupt_output\"\ncorrupt = \"garbage\"",
            InventoryGap::Unparseable,
        ),
        ("a hung get", "action = \"hang\"", InventoryGap::Deadline),
    ];

    for (what, action, reason) in failures {
        let fake = if reason == InventoryGap::Deadline {
            Fake::hurried()
        } else {
            Fake::new()
        };
        assert!(fake.tart(&["create", "foreign-a"]).status.success());
        assert!(fake.tart(&["create", "foreign-b"]).status.success());
        fake.faults(&format!(
            "[[rule]]\ncommand = \"get\"\nvm = \"foreign-a\"\ntimes = 1\n{action}\n"
        ));
        let provider = fake.provider();

        // when
        let inventory = runtime().block_on(provider.inventory());

        // then
        assert_eq!(inventory, Inventory::Incomplete { reason }, "{what}");
    }
}

#[test]
fn should_report_incomplete_when_vms_does_not_read() {
    // given: a VM, then `vms` as a link to a disk that is away, a file, and the folder again
    // behind a link
    let fake = Fake::new();
    assert!(fake.tart(&["create", "foreign-a"]).status.success());
    let provider = fake.provider();
    let runtime = runtime();
    let vms = fake.home().join("vms");
    let away = fake.home().join("disk");
    std::fs::rename(&vms, &away).expect("the disk away");
    let listed = || runtime.block_on(provider.inventory());
    let unlisted = Inventory::Incomplete {
        reason: InventoryGap::ListFailed,
    };

    // when
    let missing = listed();
    std::os::unix::fs::symlink(fake.home().join("nowhere"), &vms).expect("a dangling link");
    let dangling = listed();
    std::fs::remove_file(&vms).expect("the link");
    std::fs::write(&vms, "").expect("a file");
    let file = listed();
    std::fs::remove_file(&vms).expect("the file");
    std::os::unix::fs::symlink(&away, &vms).expect("a link that reads");
    let linked = listed();

    // then
    assert_eq!(missing, Inventory::Complete { vms: Vec::new() });
    assert_eq!(dangling, unlisted);
    assert_eq!(file, unlisted);
    let Inventory::Complete { vms } = linked else {
        panic!("{linked:?}");
    };
    assert_eq!(vms.len(), 1);
}

#[test]
fn should_report_incomplete_when_vms_goes_while_the_vms_are_described() {
    // given: `vms` turns into a link to nowhere as a listed VM is described
    let fake = Fake::new();
    assert!(fake.tart(&["create", "foreign-a"]).status.success());
    fake.faults(
        "[[rule]]\ncommand = \"get\"\nvm = \"foreign-a\"\naction = \"unmount_before_effect\"\n",
    );
    let provider = fake.provider();

    // when
    let inventory = runtime().block_on(provider.inventory());

    // then
    assert_eq!(
        inventory,
        Inventory::Incomplete {
            reason: InventoryGap::ListFailed
        }
    );
}

#[test]
fn should_not_report_a_vm_deleted_when_vms_does_not_read() {
    // given: a clone, then `vms` a link to a disk that is away
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let provider = fake.provider();
    let runtime = runtime();
    let id = runtime
        .block_on(provider.clone_vm(&base(), &vm(1)))
        .expect("clone");
    let vms = fake.home().join("vms");
    std::fs::rename(&vms, fake.home().join("disk")).expect("the disk away");
    std::os::unix::fs::symlink(fake.home().join("nowhere"), &vms).expect("a dangling link");

    // when
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then: nothing was done, and nothing is known of the VM
    assert_eq!(deleted, Err(VmError::Unseen));
}

#[test]
fn should_accept_the_pinned_version_and_refuse_another_when_probing() {
    // given
    let fake = Fake::new();
    let provider = fake.provider();
    let runtime = runtime();
    let pinned = runtime.block_on(provider.probe());

    // when
    fake.faults("[[rule]]\ncommand = \"--version\"\nversion = \"9.9.9\"\n");
    let other = runtime.block_on(provider.probe());
    fake.faults("[[rule]]\ncommand = \"--version\"\nversion = \"2.28.0\"\n");
    let older = runtime.block_on(provider.probe());

    // then
    assert_eq!(pinned, Ok("2.41.1".to_owned()));
    assert_eq!(other, Err(ProbeError::Unsupported("9.9.9".to_owned())));
    assert_eq!(older, Err(ProbeError::Unsupported("2.28.0".to_owned())));
}

#[test]
fn should_count_the_disk_recorded_at_clone_time_when_tart_prints_none() {
    // given: two running clones of a base whose ASIF disk Tart cannot read while they run;
    // the second's MAC was changed behind the adapter's back after it was cloned
    let fake = Fake::new();
    fake.seed_asif_base(base().as_str());
    let provider = fake.provider();
    let options = mayfly_data::RunOptions {
        resources: mayfly_domain::Resources::new(START_MEMORY, 0),
    };
    let (first, second) = (vm(1).to_string(), vm(2).to_string());
    runtime().block_on(async {
        provider.clone_vm(&base(), &vm(1)).await.expect("clone");
        provider.clone_vm(&base(), &vm(2)).await.expect("clone");
    });
    assert!(
        fake.tart(&["set", &second, "--random-mac"])
            .status
            .success()
    );
    runtime().block_on(async {
        provider.start(&vm(1), &options).await.expect("start");
        provider.start(&vm(2), &options).await.expect("start");
    });
    let printed: Value =
        serde_json::from_slice(&fake.tart(&["get", &first, "--format", "json"]).stdout)
            .expect("get json");

    // when
    let inventory = runtime().block_on(provider.inventory());

    // then: the recorded ceiling for the incarnation it was read for, unknown for another
    assert_eq!(printed["Disk"], Value::Null);
    let Inventory::Complete { vms } = inventory else {
        panic!("a complete inventory: {inventory:?}");
    };
    let disk = |name: &str| vms.iter().find(|v| v.name == name).map(|v| v.disk_bytes);
    assert_eq!(disk(&first), Some(Some(50 * (1 << 30))));
    assert_eq!(disk(&second), Some(None));
    for name in [&first, &second] {
        assert!(fake.tart(&["stop", name]).status.success(), "stop {name}");
    }
}

fn started(fake: &Fake) -> (TartProvider, mayfly_domain::ProviderInstanceId) {
    fake.seed_base(base().as_str());
    let provider = fake.provider();
    let options = mayfly_data::RunOptions {
        resources: mayfly_domain::Resources::new(START_MEMORY, 0),
    };
    let id = runtime().block_on(async {
        let id = provider.clone_vm(&base(), &vm(1)).await.expect("clone");
        provider.start(&vm(1), &options).await.expect("start");
        id
    });
    (provider, id)
}

#[test]
fn should_answer_done_when_tart_stop_fails_after_the_vm_stopped() {
    // given
    let fake = Fake::new();
    let (provider, id) = started(&fake);
    fake.faults("[[rule]]\ncommand = \"stop\"\naction = \"fail_after_effect\"\nexit_code = 2\n");

    // when
    let stopped = runtime().block_on(provider.stop(&proof(1, &id), Millis::new(5_000)));

    // then
    assert_eq!(stopped, Ok(()));
    assert_eq!(fake.exists(&vm(1).to_string()), Some(false));
}

#[test]
fn should_refuse_definite_when_tart_stop_fails_and_the_vm_still_runs() {
    // given
    let fake = Fake::new();
    let (provider, id) = started(&fake);
    fake.faults("[[rule]]\ncommand = \"stop\"\naction = \"fail_before_effect\"\n");

    // when
    let stopped = runtime().block_on(provider.stop(&proof(1, &id), Millis::new(5_000)));

    // then
    assert_eq!(stopped, Err(mayfly_data::VmError::Definite));
    assert_eq!(fake.exists(&vm(1).to_string()), Some(true));
}

#[test]
fn should_answer_done_when_tart_delete_fails_after_removing_the_vm() {
    // given
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let provider = fake.provider();
    let runtime = runtime();
    let id = runtime
        .block_on(provider.clone_vm(&base(), &vm(1)))
        .expect("clone");
    fake.faults("[[rule]]\ncommand = \"delete\"\naction = \"fail_after_effect\"\n");

    // when
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then
    assert_eq!(deleted, Ok(()));
    assert_eq!(fake.exists(&vm(1).to_string()), None);
}

#[test]
fn should_say_unseen_and_run_no_delete_when_the_re_get_answers_a_missing_text_that_is_not_exact() {
    // given: the re-observation before the delete answers Tart's missing-VM text behind a
    // prefix, which the adapter must not read as absence (DP-10)
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let provider = fake.provider();
    let runtime = runtime();
    let id = runtime
        .block_on(provider.clone_vm(&base(), &vm(1)))
        .expect("clone");
    let name = vm(1).to_string();
    fake.faults(&format!(
        "[[rule]]\ncommand = \"get\"\nvm = \"{name}\"\ntimes = 1\naction = \"fail_before_effect\"\nexit_code = 2\nstderr = \"Error: the specified VM \\\"{name}\\\" does not exist\"\n"
    ));
    let seeding = fake.events("invoke").len();

    // when
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then: nothing was seen and nothing done: no `tart delete` ran, and the VM is still there
    assert_eq!(deleted, Err(mayfly_data::VmError::Unseen));
    let commands: Vec<String> = fake
        .events("invoke")
        .iter()
        .skip(seeding)
        .map(|c| argv(c)[0].clone())
        .collect();
    assert_eq!(commands, ["get"]);
    assert_eq!(fake.exists(&name), Some(false));
}

#[test]
fn should_say_that_nothing_was_seen_when_the_read_before_an_effect_fails() {
    // given: a stopped VM and a base, and `tart get` failing once before each effect
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let provider = fake.provider();
    let runtime = runtime();
    let id = runtime
        .block_on(provider.clone_vm(&base(), &vm(1)))
        .expect("clone");
    let own = proof(1, &id);
    let options = mayfly_data::RunOptions {
        resources: mayfly_domain::Resources::new(START_MEMORY, 0),
    };
    // a new id each time: the fake counts how often a rule fired by its id
    let fail_get = |id: &str| {
        fake.faults(&format!(
            "[[rule]]\nid = \"{id}\"\ncommand = \"get\"\ntimes = 1\naction = \"fail_before_effect\"\nexit_code = 1\nstderr = \"the disk hangs\"\n"
        ));
    };
    let before = fake.events("invoke").len();

    // when
    fail_get("clone");
    let cloned = runtime.block_on(provider.clone_vm(&base(), &vm(2)));
    fail_get("start");
    let started = runtime.block_on(provider.start(&vm(1), &options));
    fail_get("stop");
    let stopped = runtime.block_on(provider.stop(&own, Millis::new(1_000)));
    fail_get("delete");
    let deleted = runtime.block_on(provider.delete(&own));

    // then: nothing but the reads ran
    assert_eq!(cloned.map(drop), Err(VmError::Unseen));
    assert_eq!([started, stopped, deleted], [Err(VmError::Unseen); 3]);
    let invoked = fake.events("invoke");
    let ran: Vec<String> = invoked[before..]
        .iter()
        .map(|c| argv(c)[0].clone())
        .collect();
    assert_eq!(ran, ["get"; 4]);
}

#[test]
fn should_say_each_reason_once_when_reads_before_effects_fail() {
    // given: a stopped VM, whose `get` is refused twice before an effect and then hangs
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let provider = fake.provider();
    let runtime = runtime();
    let id = runtime
        .block_on(provider.clone_vm(&base(), &vm(1)))
        .expect("clone");
    let own = proof(1, &id);
    fake.faults(
        "[[rule]]\nid = \"refused\"\ncommand = \"get\"\ntimes = 2\naction = \"fail_before_effect\"\nexit_code = 1\nstderr = \"no such option\"\n\
         [[rule]]\nid = \"hung\"\ncommand = \"get\"\nskip = 2\ntimes = 1\naction = \"hang\"\n",
    );

    // when
    let said = witness::case(&fake.home().join("calls.log"), || {
        let stops = [(); 3].map(|()| runtime.block_on(provider.stop(&own, Millis::new(1_000))));
        Err(format!("{stops:?}"))
    })
    .expect_err("as told");

    // then
    assert_eq!(said[0], format!("{:?}", [Err::<(), _>(VmError::Unseen); 3]));
    let named: Vec<&String> = said
        .iter()
        .filter(|line| line.starts_with("tart_read_failed"))
        .collect();
    assert_eq!(named.len(), 2, "{said:?}");
    assert!(named[0].contains("reason=refused") && named[0].contains("no such option"));
    assert!(named[1].contains("reason=timed_out"));
}

#[test]
fn should_do_nothing_when_one_homes_disk_is_away() {
    // given: a stopped VM, then `vms` a link to a disk that is away
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let provider = fake.provider();
    let runtime = runtime();
    let id = runtime
        .block_on(provider.clone_vm(&base(), &vm(1)))
        .expect("clone");
    let own = proof(1, &id);
    let options = mayfly_data::RunOptions {
        resources: mayfly_domain::Resources::new(START_MEMORY, 0),
    };
    let vms = fake.home().join("vms");
    std::fs::rename(&vms, fake.home().join("disk")).expect("the disk away");
    std::os::unix::fs::symlink(fake.home().join("nowhere"), &vms).expect("a dangling link");

    // when: tart says of each VM that there is none
    let cloned = runtime.block_on(provider.clone_vm(&base(), &vm(2)));
    let started = runtime.block_on(provider.start(&vm(1), &options));
    let stopped = runtime.block_on(provider.stop(&own, Millis::new(1_000)));

    // then
    assert_eq!(cloned.map(drop), Err(VmError::Unseen));
    assert_eq!([started, stopped], [Err(VmError::Unseen); 2]);
}

/// A fault rule: `get` of `name` answers Tart's exact missing-VM text, once, after `skip` calls.
fn denied(name: &str, skip: u32) -> String {
    format!(
        "[[rule]]\ncommand = \"get\"\nvm = \"{name}\"\nskip = {skip}\ntimes = 1\naction = \"fail_before_effect\"\nexit_code = 2\nstderr = \"the specified VM \\\"{name}\\\" does not exist\"\n"
    )
}

#[test]
fn should_not_report_a_vm_deleted_when_tart_denies_one_it_still_lists() {
    // given
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let provider = fake.provider();
    let runtime = runtime();
    let id = runtime
        .block_on(provider.clone_vm(&base(), &vm(1)))
        .expect("clone");
    fake.faults(&denied(&vm(1).to_string(), 0));

    // when
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then: the listing does not bear the denial out
    assert_eq!(deleted, Err(mayfly_data::VmError::Definite));
    assert_eq!(fake.exists(&vm(1).to_string()), Some(false));
}

#[test]
fn should_answer_unknown_when_a_refused_delete_is_followed_by_a_denial_of_a_listed_vm() {
    // given: `tart delete` is refused, and the look after it says there is no such VM
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let provider = fake.provider();
    let runtime = runtime();
    let id = runtime
        .block_on(provider.clone_vm(&base(), &vm(1)))
        .expect("clone");
    fake.faults(&format!(
        "[[rule]]\ncommand = \"delete\"\naction = \"fail_before_effect\"\n{}",
        denied(&vm(1).to_string(), 1)
    ));

    // when
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then
    assert_eq!(
        deleted,
        Err(mayfly_data::VmError::Ambiguous(
            mayfly_data::Ambiguity::ProcessLost
        ))
    );
    assert_eq!(fake.exists(&vm(1).to_string()), Some(false));
}

#[test]
fn should_refuse_definite_when_tart_delete_fails_and_the_vm_remains() {
    // given
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let provider = fake.provider();
    let runtime = runtime();
    let id = runtime
        .block_on(provider.clone_vm(&base(), &vm(1)))
        .expect("clone");
    fake.faults("[[rule]]\ncommand = \"delete\"\naction = \"fail_before_effect\"\n");

    // when
    let deleted = runtime.block_on(provider.delete(&proof(1, &id)));

    // then
    assert_eq!(deleted, Err(mayfly_data::VmError::Definite));
    assert_eq!(fake.exists(&vm(1).to_string()), Some(false));
}

/// Whether the record of bases holds `name` as a clone of the base.
fn on_record(fake: &Fake, name: &str) -> bool {
    let record = fake.records().read().expect("the record");
    record
        .bases
        .get(base().as_str())
        .is_some_and(|entry| entry.clones.contains_key(name))
}

#[test]
fn should_have_the_name_on_record_when_tart_clone_is_still_running() {
    // given: a `tart clone` that does not come back by itself, under patient deadlines
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    fake.faults("[[rule]]\ncommand = \"clone\"\ntimes = 1\naction = \"hang\"\n");
    let provider = fake.provider();
    let name = vm(1).to_string();

    // when: what is on record is read while the call hangs
    let (held, running, answer) = std::thread::scope(|scope| {
        let clone = scope.spawn(|| runtime().block_on(provider.clone_vm(&base(), &vm(1))));
        mayfly_testkit_shared::poll::wait_until(
            // only a bound on a failing run: the hang is seen as soon as it starts
            std::time::Duration::from_secs(60),
            "`tart clone` to hang",
            || !fake.events("fault").is_empty(),
        );
        let held = on_record(&fake, &name);
        let running = !clone.is_finished();
        // killed before anything is asserted, so that no call outlives a failing test
        let calls = fake.events("invoke");
        let hung = calls.iter().rfind(|call| argv(call)[0] == "clone");
        let pid = hung
            .and_then(|call| call["pid"].as_i64())
            .and_then(|pid| i32::try_from(pid).ok())
            .and_then(rustix::process::Pid::from_raw)
            .expect("its pid");
        rustix::process::kill_process(pid, rustix::process::Signal::KILL).expect("killed");
        (held, running, clone.join().expect("the clone"))
    });

    // then
    assert_eq!((held, running), (true, true));
    assert!(answer.is_err(), "{answer:?}");
}

#[test]
fn should_start_no_tart_clone_when_the_record_cannot_be_written() {
    // given: a directory where the record's next write would make its file
    let fake = Fake::new();
    fake.seed_base(base().as_str());
    let record = fake.records().path().to_path_buf();
    let next = record.with_file_name(format!(".bases.json.{}.tmp", std::process::id()));
    std::fs::create_dir(&next).expect("in the way");
    let provider = fake.provider();

    // when
    let answer = runtime().block_on(provider.clone_vm(&base(), &vm(1)));

    // then
    assert_eq!(answer, Err(VmError::Definite));
    let cloned = fake
        .events("invoke")
        .iter()
        .any(|call| argv(call).contains(&vm(1).to_string()));
    assert!(!cloned);
}
