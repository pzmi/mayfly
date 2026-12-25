//! mayfly's launcher put into a base (ADR 0097): the exact commands, who they run as, what refuses
//! a base, and what an upgrade makes of the bases there are.

use mayfly_adapter_tart::floor::FLOOR_FILE_NAME;
use mayfly_data::StaleReason;

use super::*;

/// The directory the launcher is in.
const DIRECTORY: &str = "/usr/local/libexec/mayfly";

/// The commands that put a launcher into a guest, one a line; `{unless root}` begins one that only an
/// agent that is not root runs, through `sudo`. xtask's `hw01` puts launchers into guests by code of
/// its own, and `tools/xtask/src/hw01/tests.rs` holds it to the same file.
const STEPS: &str = include_str!("launcher-steps.txt");

/// A world whose guests have no launcher and are as `guests` says.
fn world(guests: &str) -> ImageTartWorld {
    let guests = format!("launcher = \"absent\"\n{guests}");
    ImageTartWorld::configured(image_config(), &guests)
}

/// Publishes and pulls an image, then asks for its base.
fn materialise(world: &ImageTartWorld) -> (BaseName, Result<(), VmError>) {
    materialise_guest(world, GuestOs::Macos)
}

fn materialise_guest(world: &ImageTartWorld, guest: GuestOs) -> (BaseName, Result<(), VmError>) {
    let digest = world.publish(b"injected", guest);
    let base = base_name(&digest, RUNNER).expect("a base name");
    let made = ImageTartWorld::runtime().block_on(async {
        world.store.pull(&digest).await.expect("pull");
        world.store.materialise(&digest, &base, RUNNER).await
    });
    (base, made)
}

/// What was run in the guest of `base`: each `exec`'s arguments after the VM's name, `-i` first.
fn commands(world: &ImageTartWorld, base: &BaseName) -> Vec<String> {
    world
        .invocations()
        .into_iter()
        .filter(|args| args[0] == "exec")
        .map(|args| args[1..].join(" ").replace(&format!("{base} "), ""))
        .collect()
}

/// Asserts that `base` was refused and nothing of it is left.
fn assert_refused(world: &ImageTartWorld, base: &BaseName, made: Result<(), VmError>, why: &str) {
    assert_eq!(made, Err(VmError::Definite), "{why}");
    assert_eq!(world.exists(base.as_str()), None, "{why}: no VM");
    assert_eq!(world.entry(base.as_str()), None, "{why}: no record");
}

#[test]
fn should_run_exactly_these_commands_when_the_agent_runs_as_root_or_not() {
    let (macos, linux) = (GuestOs::Macos, GuestOs::Linux);
    let sudo = "/usr/bin/sudo -n ";
    let mac = ("/usr/sbin/chown", "/bin/test", RUNNER_SHA256);
    let other = ("/bin/chown", "/usr/bin/test", LINUX_RUNNER_SHA256);
    for (guest, uid, gid, sudo, (chown, test, pin)) in [
        (macos, 0, 0, "", mac),
        (macos, 501, 20, sudo, mac),
        (linux, 1000, 1000, sudo, other),
    ] {
        // given
        let world = world(&format!("uid = {uid}\ngid = {gid}\n"));

        // when
        let (base, made) = materialise_guest(&world, guest);

        // then
        assert_eq!(made, Ok(()));
        let mut expected: Vec<String> = STEPS
            .lines()
            .filter(|line| !sudo.is_empty() || !line.starts_with("{unless root}"))
            .map(|line| {
                line.replace("{unless root}", sudo)
                    .replace("{sudo}", sudo)
                    .replace("{chown}", chown)
                    .replace("{test}", test)
                    .replace("{uid}", &uid.to_string())
                    .replace("{gid}", &gid.to_string())
            })
            .collect();
        expected.push(format!("{LAUNCHER} install-runner {RUNNER} {pin}"));
        assert_eq!(commands(&world, &base), expected);
        let entry = world.entry(base.as_str()).expect("an entry");
        assert_eq!(entry.launcher_revision, Some(1));
        let shipped = world.images.launchers[&RunnerPlatform::for_guest(guest)].sha256();
        assert_eq!(entry.launcher_sha256.as_deref(), Some(shipped));
        assert_eq!(world.launcher_in(&base).as_deref(), Some(shipped));
    }
}

#[test]
fn should_make_no_base_when_the_agents_user_cannot_become_root() {
    // given
    let world = world("uid = 501\ngid = 20\nsudo = false\n");

    // when
    let (base, made) = materialise(&world);

    // then
    assert_refused(&world, &base, made, "no sudo");
    assert_eq!(commands(&world, &base).len(), 3, "nothing was written");
}

#[test]
fn should_wait_for_the_guests_agent_when_it_is_not_up_yet() {
    // given: refusals in the words we assume of Tart, and in others with other codes
    let no_agent =
        "Failed to connect to the VM using its control socket: is the Tart Guest Agent running?";
    for (code, stderr) in [
        (1, no_agent),
        (1, "not in these words"),
        (69, "nor this code"),
    ] {
        let refusal = format!(
            "[[rule]]\nid = \"agent\"\ncommand = \"exec\"\naction = \"fail_before_effect\"\n\
             exit_code = {code}\nstderr = \"{stderr}\"\n"
        );
        let late = world("uid = 0\n");
        late.fake.faults(&format!("{refusal}times = 3\n"));
        let mut images = image_config();
        images.deadlines.launcher = Duration::from_millis(400);
        let never = ImageTartWorld::configured(images, "launcher = \"absent\"\nuid = 0\n");
        never.fake.faults(&refusal);

        // when
        let (base, made) = materialise(&late);
        let (other, refused) = materialise(&never);

        // then
        assert_eq!(made, Ok(()), "{stderr}");
        let asked = commands(&late, &base);
        assert_eq!(asked[..4], ["/usr/bin/id -u"; 4], "{stderr}");
        assert_eq!(asked[4], "/usr/bin/id -g", "{stderr}");
        assert_refused(&never, &other, refused, stderr);
    }
}

/// A machine under load answers late, which is no failure: the refusal stays one. The delay is
/// longer than any limit of a world whose calls hang (`support::hurried`).
#[test]
fn should_still_refuse_when_the_clean_up_after_a_refusal_is_slow() {
    // given: the second command in the guest is refused, and the listing after it is slow
    let world = world("uid = 0\n");
    world.fake.faults(
        "[[rule]]\nid = \"no\"\ncommand = \"exec\"\nskip = 1\ntimes = 1\n\
         action = \"fail_before_effect\"\n\
         [[rule]]\nid = \"slow\"\ncommand = \"list\"\nskip = 1\ntimes = 1\ndelay_ms = 2500\n",
    );

    // when
    let (base, made) = materialise(&world);

    // then
    assert_refused(&world, &base, made, "a slow clean-up");
}

#[test]
fn should_make_no_base_and_try_afresh_when_any_step_fails() {
    // given: the eleven commands of a guest whose agent is root; the first is asked again
    for step in 1..11 {
        let world = world("uid = 0\n");
        world.fake.faults(&format!(
            "[[rule]]\nid = \"step\"\ncommand = \"exec\"\nskip = {step}\ntimes = 1\n\
             action = \"fail_before_effect\"\nstderr = \"boom\"\n"
        ));

        // when
        let (base, failed) = materialise(&world);
        let ran = commands(&world, &base).len();
        let gone = world.exists(base.as_str());
        let (_, again) = materialise(&world);

        // then
        assert_eq!(failed, Err(VmError::Definite), "step {step}");
        assert_eq!((ran, gone), (step + 1, None), "step {step}: stopped there");
        assert_eq!(again, Ok(()), "step {step}");
        assert_eq!(world.launcher_in(&base), Some(world.shipped_launcher()));
    }
}

/// What an image may hold where the launcher goes.
#[test]
fn should_write_through_nothing_the_image_left_when_the_launcher_is_put_in() {
    // given: a link in the place of the file that is written first, to a file of the guest's own
    let linked = world("uid = 0\n");
    let place = linked.fake.home().join("image-root").join(&DIRECTORY[1..]);
    std::fs::create_dir_all(&place).expect("the directory");
    std::fs::write(place.join("own"), "the image's").expect("a file");
    std::os::unix::fs::symlink("own", place.join("launcher.new")).expect("a link");
    // and one with a directory in the launcher's place, which `mv` would move the file into
    let taken = world("uid = 0\n");
    let place = taken.fake.home().join("image-root").join(&LAUNCHER[1..]);
    std::fs::create_dir_all(place).expect("the directory");

    // when
    let (base, made) = materialise(&linked);
    let (other, refused) = materialise(&taken);

    // then
    assert_eq!(made, Ok(()));
    assert_eq!(linked.launcher_in(&base), Some(linked.shipped_launcher()));
    let tree = linked.fake.home().join("guests").join(base.as_str());
    let own = std::fs::read_to_string(tree.join(&DIRECTORY[1..]).join("own"));
    assert_eq!(own.expect("the image's file"), "the image's");
    assert_refused(&taken, &other, refused, "a directory");
    let asked = commands(&taken, &other);
    assert_eq!(asked.last(), Some(&format!("/bin/test ! -d {LAUNCHER}")));
}

#[test]
fn should_build_a_base_of_an_old_recipe_anew_when_it_is_gone() {
    // given
    let world = world("");
    let (base, made) = materialise(&world);
    assert_eq!(made, Ok(()));
    world.crashed_at(base.as_str(), |entry| entry.build_recipe_version -= 1);

    // when
    let (_, while_there) = materialise(&world);
    let evicted = ImageTartWorld::runtime().block_on(world.store.evict(&base));
    let (_, after) = materialise(&world);

    // then
    assert_eq!(while_there, Err(VmError::Definite));
    assert_eq!((evicted, after), (Ok(()), Ok(())));
    let entry = world.entry(base.as_str()).expect("an entry");
    assert_eq!(entry.build_recipe_version, RECIPE_VERSION);

    // given: an old recipe's again, on a host with its epoch floor, and when its VM is deleted by
    // hand
    let floor = world.fake.home().join(FLOOR_FILE_NAME);
    std::fs::write(floor, r#"{"v":1,"epoch":1}"#).expect("the floor");
    world.crashed_at(base.as_str(), |entry| entry.build_recipe_version -= 1);
    assert!(world.fake.tart(&["delete", base.as_str()]).status.success());
    let (_, deleted) = materialise(&world);

    // then: built anew over its entry
    assert_eq!(deleted, Ok(()));
    let entry = world.entry(base.as_str()).expect("an entry");
    assert_eq!(entry.build_recipe_version, RECIPE_VERSION);
}

/// A guest runs the file that was written into it, so these launchers are scripts that say what
/// the real one never would. The fake runs one only on Linux.
#[cfg(target_os = "linux")]
#[test]
fn should_make_no_base_when_the_launcher_answers_another_digest() {
    let answer = |revision: u32, sha: &str| {
        format!(
            "#!/bin/sh\necho '{{\"v\":1,\"launcher\":{revision},\"contract\":1,\"sha256\":\"{sha}\"}}'\n"
        )
    };
    let own = "$(sha256sum \"$0\" | cut -d\" \" -f1)";
    let ends_quote = |sha: &str| answer(1, &format!("'\"{sha}\"'"));
    for (why, script, revision, past_setup) in [
        ("another digest", answer(1, &"0".repeat(64)), 1, false),
        ("another revision", ends_quote(own), 2, false),
        ("no answer", "#!/bin/sh\n".to_owned(), 1, false),
        ("a used image", "#!/bin/sh\nexit 14\n".to_owned(), 1, false),
        ("its own digest and revision", ends_quote(own), 1, true),
    ] {
        // given
        let mut images = image_config();
        let launcher = GuestLauncher::new(revision, script.as_bytes());
        images.launchers.insert(RunnerPlatform::OsxArm64, launcher);
        let world = ImageTartWorld::configured(images, "launcher = \"real\"\nuid = 0\n");

        // when
        let (base, made) = materialise(&world);

        // then: the last script passes the check and fails only at the runner it cannot install
        assert_refused(&world, &base, made, why);
        let installs = world.installs(&base).len();
        assert_eq!(installs == 1, past_setup, "{why}");
    }
}

#[test]
fn should_keep_the_images_own_launcher_when_none_is_shipped_for_its_guest() {
    // given
    let mut images = image_config();
    images.launchers.remove(&RunnerPlatform::OsxArm64);
    let world = ImageTartWorld::configured(images, "launcher = \"baked\"\n");

    // when
    let (base, made) = materialise(&world);
    let listing = ImageTartWorld::runtime().block_on(world.store.list());

    // then
    assert_eq!(made, Ok(()));
    let install = format!("{LAUNCHER} install-runner {RUNNER} {RUNNER_SHA256}");
    assert_eq!(commands(&world, &base), [install]);
    let entry = world.entry(base.as_str()).expect("an entry");
    assert_eq!(
        (entry.launcher_revision, entry.launcher_sha256),
        (None, None)
    );
    assert!(listing.expect("a listing").stale.is_empty());
}

#[test]
fn should_hold_the_shipped_launcher_when_a_base_is_made() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::HoldsShippedLauncher);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_keep_serving_a_base_when_mayfly_ships_another_launcher() {
    // given
    let world = ImageTartWorld::new;

    // when
    let outcome = check_case(&world, ImageCase::OlderLauncherStillServes);

    // then
    assert_eq!(outcome, Ok(()));
}

#[test]
fn should_say_why_a_base_is_stale_and_remove_none_when_the_daemon_starts() {
    // given: a base recorded before launchers were, and one of another recipe
    for (reason, serves) in [(StaleReason::Launcher, true), (StaleReason::Recipe, false)] {
        let world = world("");
        let (base, made) = materialise(&world);
        assert_eq!(made, Ok(()));
        world.crashed_at(base.as_str(), |entry| match reason {
            StaleReason::Launcher => entry.launcher_revision = None,
            StaleReason::Recipe => entry.build_recipe_version -= 1,
        });
        let before = world.entry(base.as_str());

        // when
        let runtime = ImageTartWorld::runtime();
        let recovered = runtime.block_on(world.store.recover());
        let listing = runtime.block_on(world.store.list()).expect("a listing");
        let (_, asked_again) = materialise(&world);
        let cloned = runtime.block_on(world.provider.clone_vm(&base, &vm(1)));

        // then
        assert_eq!(recovered, Ok(()));
        assert_eq!(listing.stale, BTreeMap::from([(base.clone(), reason)]));
        assert_eq!(listing.bases.contains_key(&base), serves, "{reason:?}");
        assert_eq!(asked_again.is_ok(), serves, "{reason:?}");
        assert_eq!(cloned.is_ok(), serves, "{reason:?}");
        let mut after = world.entry(base.as_str()).expect("still recorded");
        after.clones.clear();
        after.clone_disks.clear();
        assert_eq!(Some(after), before);
        assert_eq!(world.exists(base.as_str()), Some(false), "still there");
    }
}
