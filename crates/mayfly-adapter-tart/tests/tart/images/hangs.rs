//! What a build answers and logs when one of Tart's calls never ends.

use mayfly_data::Ambiguity;

use super::*;
use crate::witness;

/// A build of a base whose agent is root while `rules` hold, what it answered and what was logged
/// as `base_not_made`.
fn build(rules: &str) -> (ImageTartWorld, BaseName, Result<(), VmError>, String) {
    let mut images = image_config();
    images.deadlines.install = Duration::from_secs(2);
    let guest = "launcher = \"absent\"\nuid = 0\n";
    let world = ImageTartWorld::over(Fake::hurried(), images, guest);
    let digest = world.publish(b"hangs", GuestOs::Macos);
    let base = base_name(&digest, RUNNER).expect("a base name");
    let runtime = ImageTartWorld::runtime();
    runtime.block_on(world.store.pull(&digest)).expect("pull");
    world.fake.faults(rules);
    let mut answer = Ok(());
    let said = logged("base_not_made", || {
        answer = runtime.block_on(world.store.materialise(&digest, &base, RUNNER));
    });
    (world, base, answer, said)
}

/// The line `event` that `run` logged.
fn logged(event: &str, run: impl FnOnce()) -> String {
    let dir = LinkedDir::new();
    let said = witness::case(&dir.path().join("calls.log"), || {
        run();
        Err(String::new())
    });
    said.expect_err("as told")
        .into_iter()
        .find(|line| line.starts_with(event))
        .unwrap_or_default()
}

fn hang(command: &str, more: &str) -> String {
    format!(
        "[[rule]]\nid = \"{command}\"\ncommand = \"{command}\"\n{more}times = 1\naction = \"hang\"\n"
    )
}

/// `Definite` says that this call left nothing. Where something was made, a limit that ran out never
/// shows that by itself: a complete listing does, after the half-made base was deleted. What an
/// earlier call left (it answered `Ambiguous`) can still be there when the first look of this one
/// runs out of time: its record stays, and a later call removes it.
#[test]
fn should_say_that_no_base_is_there_only_when_that_was_seen() {
    // given
    let late = VmError::Ambiguous(Ambiguity::Deadline);
    let second = format!("arg0 = \"{LAUNCHER}\"\nskip = 1\n");
    let install = hang("exec", &second);
    let cases = [
        ("look", hang("list", ""), VmError::Definite),
        ("clone", hang("clone", ""), late),
        ("boot", hang("run", ""), VmError::Definite),
        ("install_runner", install.clone(), VmError::Definite),
        ("stop", hang("stop", ""), VmError::Definite),
        // the half-made base is still there: its delete ran out of time as well
        ("install_runner", install + &hang("delete", ""), late),
    ];
    let check = |(step, rules, expected): (&str, String, VmError)| {
        // when
        let (world, base, answer, said) = build(&rules);

        // then
        let clean_up = if rules.contains("\"delete\"") {
            " cleanup_step=delete cleanup_timed_out=true"
        } else {
            ""
        };
        assert_eq!(answer, Err(expected), "{step}: {rules}");
        assert_eq!(
            said,
            format!("base_not_made base={base} step={step} timed_out=true{clean_up}")
        );
        if expected == VmError::Definite {
            assert_eq!(world.exists(base.as_str()), None, "{step}");
            assert!(world.entry(base.as_str()).is_none(), "{step}");
        }
    };
    // side by side, as each waits for its limit
    std::thread::scope(|threads| {
        for case in cases {
            threads.spawn(move || check(case));
        }
    });
}

/// A build that was refused is unknown while nothing shows that its half-made base is gone.
#[test]
fn should_keep_a_refused_base_and_build_it_later_when_the_look_before_its_delete_hangs() {
    // given: the second command in the guest is refused, and then a listing hangs, after the one
    // before the clone
    let refuse = "[[rule]]\nid = \"no\"\ncommand = \"exec\"\nskip = 1\ntimes = 1\n\
                  action = \"fail_before_effect\"\n";
    let rules = format!("{refuse}{}", hang("list", "skip = 1\n"));

    // when
    let (world, base, answer, _said) = build(&rules);
    let left = (world.exists(base.as_str()), world.entry(base.as_str()));
    let digest = world.publish(b"hangs", GuestOs::Macos);
    let again = ImageTartWorld::runtime().block_on(world.store.materialise(&digest, &base, RUNNER));

    // then
    let lost = VmError::Ambiguous(Ambiguity::ProcessLost);
    assert_eq!(answer, Err(lost));
    assert_eq!(left.0, Some(false), "there, stopped");
    assert_eq!(
        left.1.map(|entry| entry.state),
        Some(BaseState::Customizing)
    );
    assert_eq!(again, Ok(()));
}

#[test]
fn should_say_that_the_pull_ran_out_of_time_when_it_hangs() {
    // given
    let mut images = image_config();
    images.deadlines.pull = Duration::from_secs(1);
    let world = ImageTartWorld::configured(images, "launcher = \"absent\"\n");
    let digest = world.publish(b"hangs", GuestOs::Macos);
    world.fake.faults(&hang("pull", ""));
    let mut answer = Ok(());

    // when
    let said = logged("image_not_pulled", || {
        answer = ImageTartWorld::runtime().block_on(world.store.pull(&digest));
    });

    // then
    assert_eq!(answer, Err(VmError::Ambiguous(Ambiguity::Deadline)));
    assert_eq!(
        said,
        format!("image_not_pulled digest={digest} step=tart_pull timed_out=true")
    );
}

#[test]
fn should_name_the_step_when_a_build_is_refused_and_no_limit_ran_out() {
    // given
    let refuse = "[[rule]]\nid = \"no\"\ncommand = \"clone\"\naction = \"fail_before_effect\"\n";

    // when
    let (_world, base, answer, said) = build(refuse);

    // then
    assert_eq!(answer, Err(VmError::Definite));
    assert_eq!(
        said,
        format!("base_not_made base={base} step=clone timed_out=false")
    );
}
