//! A base left half made or half removed because a call to Tart failed (CP-26): mayfly can still prove it,
//! so it is listed as open and tried again, and never read as left behind.

use mayfly_data::{OpenBy, OpenEffect, OpenTarget};

use super::*;

fn fails(id: &str, command: &str, times: u32) -> String {
    format!(
        "[[rule]]\nid = \"{id}\"\ncommand = \"{command}\"\ntimes = {times}\naction = \"fail_before_effect\"\n"
    )
}

fn queued(base: &BaseName) -> Result<Vec<OpenEffect>, VmError> {
    Ok(vec![OpenEffect {
        on: OpenTarget::Base(base.clone()),
        by: OpenBy::Queue,
    }])
}

#[test]
fn should_finish_an_eviction_when_tart_refused_its_delete_once() {
    // given
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"refused once");
    world.fake.faults(&fails("no", "delete", 1));

    // when
    let evicted = runtime.block_on(world.store.evict(&base));
    let (there, open) = (world.exists(base.as_str()), world.store.left_open());
    runtime.block_on(world.store.settle_waiting());

    // then: refused with the VM there, which waits until the next look removed it
    assert_eq!(evicted, Err(VmError::Definite));
    assert_eq!(there, Some(false));
    assert_eq!(open, queued(&base));
    assert_eq!(world.exists(base.as_str()), None);
    assert!(world.entry(base.as_str()).is_none());
    assert_eq!(world.store.left_open(), Ok(Vec::new()));
}

#[test]
fn should_remove_a_failed_build_when_its_clean_up_failed_once() {
    // given: the second command in the guest is refused, and then a delete fails once
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let digest = world.publish(b"clean-up", GuestOs::Macos);
    let base = base_name(&digest, RUNNER).expect("a base name");
    runtime.block_on(world.store.pull(&digest)).expect("pull");
    let refused = fails("exec", "exec", 1).replace("times", "skip = 1\ntimes");
    world.fake.faults(&(refused + &fails("no", "delete", 1)));

    // when
    let made = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));
    let (there, open) = (world.exists(base.as_str()), world.store.left_open());
    runtime.block_on(world.store.settle_waiting());

    // then: unknown while it is there, and gone after the next look
    assert!(matches!(made, Err(VmError::Ambiguous(_))), "{made:?}");
    assert_eq!(there, Some(false));
    assert_eq!(open, queued(&base));
    assert_eq!(world.exists(base.as_str()), None);
    assert_eq!(world.store.left_open(), Ok(Vec::new()));
}

#[test]
fn should_keep_a_base_open_when_a_look_at_it_fails_at_the_start() {
    for command in ["list", "get", "delete"] {
        // given: a base that a killed run was removing, and one call that fails at the next start
        let world = ImageTartWorld::new();
        let runtime = ImageTartWorld::runtime();
        let base = world.ready_base(&runtime, b"start");
        world.crashed_at(base.as_str(), |entry| entry.state = BaseState::Retiring);
        world.fake.faults(&fails("no", command, 1));

        // when
        let recovered = runtime.block_on(world.store.recover());
        let (there, open) = (world.exists(base.as_str()), world.store.left_open());
        runtime.block_on(world.store.settle_waiting());

        // then
        assert!(recovered.is_err(), "{command}");
        assert_eq!(there, Some(false), "{command}");
        assert_eq!(open, queued(&base), "{command}");
        assert_eq!(world.exists(base.as_str()), None, "{command}");
        assert_eq!(world.store.left_open(), Ok(Vec::new()), "{command}");
    }
}

#[test]
fn should_wait_no_more_when_the_base_that_failed_is_quarantined() {
    // given: a base under removal whose VM is no longer the recorded one
    let world = ImageTartWorld::new();
    let runtime = ImageTartWorld::runtime();
    let base = world.ready_base(&runtime, b"changed");
    world.crashed_at(base.as_str(), |entry| {
        entry.state = BaseState::Retiring;
        entry.vm_mac = Some("0a:00:00:00:00:99".to_owned());
    });
    world.fake.faults(&fails("no", "get", 1));

    // when
    let recovered = runtime.block_on(world.store.recover());
    runtime.block_on(world.store.settle_waiting());

    // then: it is kept, and shown as it is: nothing proves it any more
    assert!(recovered.is_err());
    assert_eq!(world.exists(base.as_str()), Some(false));
    let state = world.entry(base.as_str()).map(|entry| entry.state);
    assert_eq!(state, Some(BaseState::Quarantined));
    assert_eq!(world.store.left_open(), Ok(Vec::new()));
}
