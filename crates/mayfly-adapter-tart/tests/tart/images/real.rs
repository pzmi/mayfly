//! Images whose guests run mayfly's own launcher (`mayfly-launcher`, found beside `tart` as built):
//! the `ImageStore` contract over it, each base with the launcher written into it, `setup` and
//! `install-runner` run there for real. Only what is outside the guest is made up: `curl` hands
//! out a package of the world's, whose runner is a shell script.

use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;

use super::*;
use crate::support::sibling;

/// The runner's place in a guest.
pub const RUNNER_DIR: &str = "usr/local/var/mayfly/runner";

/// Copies the image's package to the path after `--output`.
const CURL: &str = r#"#!/bin/sh
root=${0%/usr/bin/curl}
while [ "$1" != --output ]; do shift; done
exec /bin/cp "$root/package.tar.gz" "$2"
"#;

/// Notes its supervisor and itself in `pids` and the SHA-256 of the config it was given in
/// `received`, a line for each start. It ends with the code in `exit-code` when that file is there,
/// else never by itself while the process `@TEST@` lives.
const RUN: &str = r#"#!/bin/sh
echo "$PPID $$" > pids
printf '%s' "$ACTIONS_RUNNER_INPUT_JITCONFIG" | sha256sum | cut -d' ' -f1 >> received
if [ -f exit-code ]; then exit "$(cat exit-code)"; fi
exec tail --pid=@TEST@ -f /dev/null
"#;

/// The launcher's revision, as it says itself: `version` is the verb it answers outside a guest.
fn revision() -> u32 {
    let said = Command::new(sibling("launcher"))
        .arg("version")
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .output()
        .expect("the launcher runs");
    let said: serde_json::Value = serde_json::from_slice(&said.stdout).expect("its answer");
    let revision = said["launcher"].as_u64().expect("a revision");
    u32::try_from(revision).expect("a small number")
}

/// A runner package that the launcher installs when its checksum is the pinned one, with whatever
/// `more` adds to its folder.
fn package(more: impl FnOnce(&Path)) -> Vec<u8> {
    let made = mayfly_testkit_shared::world::private_tempdir().expect("tempdir");
    let (runner, package) = (
        made.path().join("runner"),
        made.path().join("package.tar.gz"),
    );
    let run = RUN.replace("@TEST@", &std::process::id().to_string());
    program(&runner.join("run.sh"), &run);
    program(
        &runner.join("bin/Runner.Listener"),
        &format!("#!/bin/sh\necho {RUNNER}\n"),
    );
    more(&runner);
    let packed = Command::new("tar")
        .arg("-czf")
        .arg(&package)
        .arg("-C")
        .arg(&runner)
        .arg(".")
        .status()
        .expect("tar runs");
    assert!(packed.success());
    std::fs::read(package).expect("the package")
}

/// A world whose images hold what the launcher runs in a guest, and whose store ships the real
/// launcher and pins the package that `curl` hands out.
pub fn world() -> ImageTartWorld {
    let package = package(|_| {});
    let sha256 = sha256_hex(&package);

    let launcher = std::fs::read(sibling("launcher")).expect("the launcher");
    let mut images = image_config_with(
        [RunnerPlatform::OsxArm64, RunnerPlatform::LinuxArm64]
            .map(|platform| (platform, sha256.clone()))
            .into(),
    );
    for shipped in images.launchers.values_mut() {
        *shipped = GuestLauncher::new(revision(), &launcher);
    }
    // several programs are run, on a machine that may be busy
    images.deadlines.install = Duration::from_secs(60);
    let world = ImageTartWorld::configured(images, "launcher = \"real\"\n");
    enter_a_session(&world.fake.home());

    let image = world.fake.home().join("image-root");
    program(&image.join("usr/bin/curl"), CURL);
    program(
        &image.join("usr/bin/tar"),
        "#!/bin/sh\nPATH=/usr/bin:/bin exec tar \"$@\"\n",
    );
    program(&image.join("bin/sync"), "#!/bin/sh\n");
    std::fs::write(image.join("package.tar.gz"), package).expect("the package");
    world
}

/// Writes an executable. The fake runs a copy of it that another process made, so none that is
/// still open for writing in some child of this one.
fn program(path: &Path, script: &str) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
    std::fs::write(path, script).expect("a program");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("its mode");
}

/// Makes the image `content` with a Linux guest and its base.
pub async fn materialise(
    world: &ImageTartWorld,
    content: &[u8],
) -> (BaseName, Result<(), VmError>) {
    let digest = world.publish(content, GuestOs::Linux);
    let base = base_name(&digest, RUNNER).expect("a base name");
    world.store.pull(&digest).await.expect("pull");
    let made = world.store.materialise(&digest, &base, RUNNER).await;
    (base, made)
}

/// Runs `cases` of the contract and gives those that failed. The contract is in two tests, since on a
/// busy machine all of it comes near the time one test may take.
fn failed(cases: &[ImageCase]) -> Vec<(ImageCase, String)> {
    cases
        .iter()
        .filter_map(|case| Some((*case, check_case(&world, *case).err()?)))
        .collect()
}

#[test]
fn should_pass_the_first_half_of_the_image_store_contract_when_the_guests_run_the_real_launcher() {
    // given
    let (cases, _) = ImageCase::ALL.split_at(ImageCase::ALL.len() / 2);

    // when
    let failed = failed(cases);

    // then
    assert_eq!(failed, []);
}

#[test]
fn should_pass_the_second_half_of_the_image_store_contract_when_the_guests_run_the_real_launcher() {
    // given
    let (_, cases) = ImageCase::ALL.split_at(ImageCase::ALL.len() / 2);

    // when
    let failed = failed(cases);

    // then
    assert_eq!(failed, []);
}

#[test]
fn should_make_no_base_when_the_real_launcher_fetched_another_runner_than_the_pinned() {
    // given: a package that would install and run as the pinned one does, but for one more file, so
    // that nothing except its checksum can refuse it
    let world = world();
    let package = world.fake.home().join("image-root/package.tar.gz");
    let another = self::package(|runner| std::fs::write(runner.join("more"), "").expect("a file"));
    std::fs::write(package, another).expect("another package");

    // when
    let (base, made) = ImageTartWorld::runtime().block_on(materialise(&world, b"drifted"));

    // then
    assert_eq!(made, Err(VmError::Definite));
    assert_eq!(world.installs(&base).len(), 1, "it came as far as that");
    assert_eq!(world.exists(base.as_str()), None);
}

/// A clone of a guest that ran a job, taken for an image: its base would hold that runner's end.
#[test]
fn should_make_no_base_when_the_image_was_made_of_a_guest_that_ran_a_runner() {
    // given: what a launch leaves in the state directory
    let world = world();
    let image = world.fake.home().join("image-root");
    let state = image.join("usr/local/var/mayfly/state");
    std::fs::create_dir_all(&state).expect("the state directory");
    std::fs::write(state.join("launched"), "").expect("the marker");

    // when
    let (base, made) = ImageTartWorld::runtime().block_on(materialise(&world, b"used"));

    // then
    assert_eq!(made, Err(VmError::Definite));
    assert!(world.installs(&base).is_empty(), "refused at `setup`");
    assert_eq!(world.exists(base.as_str()), None);
}
