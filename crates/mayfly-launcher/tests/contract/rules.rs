//! The two rules that keep a job from running twice or in the wrong guest, as checks over any
//! launcher, and the proof that they can fail: a launcher that breaks one of them, committed here
//! as a script, is caught (verification §5). The unbroken script passes both, so what is caught is
//! the defect and not the script.

use mayfly_launcher::exit;

use crate::support::{MAC, SHORT_RUNNER, World};

/// The launch of the contract, as a script. It has no lock and waits for its runner, which the real
/// launcher may not do; no check here looks at that.
const SCRIPT: &str = "#!/bin/sh
PATH=/usr/bin:/bin
root=${0%/usr/local/libexec/mayfly/launcher}
state=$root/usr/local/var/mayfly/state
mac=$(tr A-F a-f < \"$root/sys/class/net/eth0/address\")
read -r nonce expected length
if [ -e \"$state/launched\" ]; then echo \"launched $nonce $mac\"; exit 3; fi
if [ \"$expected\" != \"$mac\" ]; then echo \"mismatch $nonce $mac\"; exit 5; fi
echo \"ok $nonce $mac\"
ACTIONS_RUNNER_INPUT_JITCONFIG=$(head -c \"$length\")
export ACTIONS_RUNNER_INPUT_JITCONFIG
mkdir -p \"$state\"
: > \"$state/launched\"
cd \"$root/usr/local/var/mayfly/runner\" || exit 70
./run.sh > /dev/null
echo $? > \"$state/exit\"
";

/// [`SCRIPT`] with `right` replaced by `wrong`.
fn broken(right: &str, wrong: &str) -> String {
    assert!(SCRIPT.contains(right), "{right}");
    SCRIPT.replace(right, wrong)
}

/// A second launch in a guest starts nothing and is answered `launched`.
fn at_most_one_runner(world: &World) -> Result<(), String> {
    let first = world.launch("config");
    if first.code != 0 {
        return Err(format!("the first launch failed: {first:?}"));
    }
    world.wait_exit();
    let second = world.launch("config");
    if second.code == i32::from(exit::LAUNCHED)
        && second.stdout == format!("launched nonce {MAC}\n")
        && world.starts() == 1
    {
        Ok(())
    } else {
        Err(format!("{} runners; {second:?}", world.starts()))
    }
}

/// A launch meant for another guest starts nothing and is answered `mismatch`.
fn only_the_expected_guest(world: &World) -> Result<(), String> {
    let said = world.exec(&[], b"nonce 0a:00:00:00:00:09 6\nconfig");
    if said.code == i32::from(exit::MISMATCH)
        && said.stdout == format!("mismatch nonce {MAC}\n")
        && world.starts() == 0
    {
        Ok(())
    } else {
        Err(format!("{} runners; {said:?}", world.starts()))
    }
}

#[test]
fn should_keep_both_rules_when_the_launcher_is_the_real_one_or_the_unbroken_script() {
    // given
    let worlds = || {
        [
            World::with_runner(SHORT_RUNNER),
            World::with_launcher(SCRIPT),
        ]
    };

    // when
    let once = worlds().each_ref().map(at_most_one_runner);
    let here = worlds().each_ref().map(only_the_expected_guest);

    // then
    assert_eq!(once, [Ok(()), Ok(())]);
    assert_eq!(here, [Ok(()), Ok(())]);
}

#[test]
fn should_catch_a_second_runner_when_the_launcher_ignores_the_marker() {
    // given
    let world = World::with_launcher(&broken("[ -e \"$state/launched\" ]", "false"));

    // when
    let (here, once) = (only_the_expected_guest(&world), at_most_one_runner(&world));

    // then: only the broken rule fails
    assert_eq!(here, Ok(()));
    assert!(
        once.as_ref().is_err_and(|e| e.starts_with("2 runners")),
        "{once:?}"
    );
}

#[test]
fn should_catch_a_runner_in_the_wrong_guest_when_the_launcher_ignores_the_mac() {
    // given
    let launcher = broken("[ \"$expected\" != \"$mac\" ]", "false");

    // when
    let once = at_most_one_runner(&World::with_launcher(&launcher));
    let here = only_the_expected_guest(&World::with_launcher(&launcher));

    // then: only the broken rule fails
    assert_eq!(once, Ok(()));
    assert!(
        here.as_ref().is_err_and(|e| e.starts_with("1 runners")),
        "{here:?}"
    );
}
