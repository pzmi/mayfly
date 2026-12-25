//! Whole runs of `hw01` on Linux against `mayfly-fake-tart` (the `tart` binary a workspace build
//! puts next to this test executable's directory): cleanup after a failure midway and after an
//! interruption, a caller's home and VM left alone, redaction of planted host facts, and the
//! `ImageStore` contract `not_run` when its image cannot be built.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use super::last::{self, Last};
use super::parts::Part;
use super::redact::Identity;
use super::session::Entry;
use super::session::Session;
use super::{Env, Hooks, Options, execute, supported};
use crate::child::{self, Call, Process};

const RUNNER_SHA: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

/// The fake's `tart`, built beside this test executable by a workspace build.
fn fake_tart() -> PathBuf {
    let exe = std::env::current_exe().expect("the test executable");
    let path = exe
        .parent()
        .and_then(Path::parent)
        .expect("target/<profile>/deps")
        .join("tart");
    assert!(
        path.is_file(),
        "{} is not built: build the workspace, or `cargo build -p mayfly-fake-tart`",
        path.display()
    );
    path
}

/// A command for `program` with an empty environment, but for where a coverage run wants its profile.
/// These tests' own, since xtask uses none of mayfly's crates (`ARCH-test-child-profile`).
fn cleared(program: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)));
    command
}

/// The fake against `home`, directly.
fn tart_in(home: &Path, args: &[&str]) -> std::process::Output {
    let mut command = cleared(&fake_tart());
    command.env("TART_HOME", home).args(args);
    if let Some(parent) = home.parent() {
        command.current_dir(parent);
    }
    command.output().expect("run the fake")
}

/// Synthetic pins: the fake pulls any reference.
fn pins(dir: &Path) -> PathBuf {
    let digest = format!("sha256:{}", "ab".repeat(32));
    let path = dir.join("images.toml");
    std::fs::write(
        &path,
        format!(
            "schema = 1\n[images.linux]\nrepository = \"registry.example/linux\"\ndigest = \
             \"{digest}\"\nsize_bytes = 1\nreason = \"test\"\n[images.macos]\nrepository = \
             \"registry.example/macos\"\ndigest = \"{digest}\"\nsize_bytes = 1\nreason = \
             \"test\"\n[runners.\"2.330.0\"]\nlinux-arm64 = \"{RUNNER_SHA}\"\n\
             osx-arm64 = \"{RUNNER_SHA}\"\n"
        ),
    )
    .expect("write pins");
    path
}

/// An executable script at `path`, written by a child: a file this process had open for writing
/// while another test's thread forked could not be run ("text file busy").
fn script(path: &Path, text: &str) {
    let mut write = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$0" && chmod 755 "$0""#])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("sh");
    let mut stdin = write.stdin.take().expect("its stdin");
    std::io::Write::write_all(&mut stdin, text.as_bytes()).expect("a script");
    drop(stdin);
    assert!(write.wait().expect("sh").success());
}

/// The programs a run uses besides `tart`, as scripts. `tart` is the fake, unless its `TART_HOME` is
/// not in the run's folder or on its volume: then nothing runs, and `strays` names the call. They
/// pass a coverage run's `LLVM_PROFILE_FILE` on themselves, since what starts them may give them an
/// environment of its own: the run, or a job of launchd. Pinned by
/// `should_pass_the_profile_file_on_when_the_stand_in_starts_with_an_empty_environment`.
fn programs(root: &Path, fake: &Path, profile: Option<&str>) {
    let scripts = [
        (
            "tart",
            r#"case "$TART_HOME" in
"$ROOT"/volumes/*) # nobody but root makes a folder beside the volumes
  [ -d "${TART_HOME%/home}" ] || { echo "Error: Permission denied" >&2; exit 1; } ;;
esac
case "$TART_HOME" in
*..*) ;;
"$ROOT"/tmp/mayfly-hw01-*/* | "$ROOT"/mayfly-hw01-images/mayfly-hw01-*/* | \
"$ROOT"/volumes/mayfly-hw01-*/*)
  # Tart knows a VM by its folder, the fake by a file beside it: a folder moved to another home is
  # followed by that file
  case "$TART_HOME" in
  */homes/running) for vm in "$TART_HOME"/vms/*/; do
      name=$(basename "$vm")
      [ ! -f "${TART_HOME%/homes/running}/home/vms/$name.json" ] ||
        mv "${TART_HOME%/homes/running}/home/vms/$name.json" "$TART_HOME/vms/"
    done
    # and a VM that runs has its files open, where the fake reads its home by path: so by one that
    # follows the folder when it is renamed
    [ "$1" != run ] || { cd "$TART_HOME" && TART_HOME=/proc/self/cwd exec "$FAKE" "$@"; } ;;
  esac
  # the job of a launch, which the fake only emulates: its log says what the script would
  launcher=/usr/local/libexec/mayfly/launcher
  case "$*" in
  "exec -i "*" $launcher") cat > "$ROOT/frame-$3"
    sum=$(tail -n +2 "$ROOT/frame-$3" | sha256sum); echo "hw01 config ${sum%% *}" > "$ROOT/log-$3"
    echo "hw01 descriptors 0 1 2 3 / 0 1 2 3" >> "$ROOT/log-$3"
    "$FAKE" "$@" < "$ROOT/frame-$3"; exit ;;
  exec*" $launcher diagnostics") cat "$ROOT/log-$2"; exit ;;
  exec*" $launcher status") [ ! -e "$ROOT/go-$2" ] || { echo '{"v":1,"state":"exited","code":7}'; exit; } ;;
  exec*"/usr/bin/touch "*/go) : > "$ROOT/go-$2"; exit ;;
  exec*" /bin/cat /proc/stat") n=$(cat "$ROOT/stat-$2" 2>/dev/null || echo 1)
    echo $((n + 1)) > "$ROOT/stat-$2"; echo "cpu $n 0 0 $((n * 9)) 0 0 0 0 0 0"; exit ;;
  esac
  [ "$1" = push ] || exec "$FAKE" "$@"
  # which the fake has not: only the manifest reaches the registry's folder
  [ ! -e "$ROOT/push-refused" ] || { echo "Error: the registry refused" >&2; exit 1; }
  for to; do :; done
  dir="${TART_HOME%/home}/registry/manifests/mayfly-contract"
  mkdir -p "$dir" && printf '{"layers":[]}' > "$dir/${to##*:}"; exit ;;
esac
echo "TART_HOME=$TART_HOME tart $*" >> "$ROOT/strays"
exit 97"#,
        ),
        // the disk image is a folder, moved to where it is mounted: under its name, or the one in
        // `other-name`; `busy` holds how often it cannot be unmounted yet
        (
            "hdiutil",
            r#"echo "$*" >> "$ROOT/hdiutil.log"
for last; do :; done
case "$1" in
create) mkdir "$last" "$last/content" && echo "$9" > "$last/name" ;;
attach) at="$ROOT/volumes/$(cat "$ROOT/other-name" 2>/dev/null || cat "$last/name")"
  [ ! -e "$at" ] && mv "$last/content" "$at" && echo "$last" > "$ROOT/attached" &&
  echo "$at" > "$ROOT/mounted" && printf '/dev/disk9s1\tApple_APFS\t%s\n' "$at" ;;
info) echo '<?xml version="1.0"?><plist version="1.0"><dict><key>images</key><array>'
  [ ! -e "$ROOT/attached" ] || echo "<dict><key>image-path</key><string>$(cat "$ROOT/attached")</string>
<key>system-entities</key><array><dict><key>dev-entry</key><string>/dev/disk9s1</string></dict>
<dict><key>dev-entry</key><string>/dev/disk9</string></dict>
$([ -e "$ROOT/no-mount-point" ] || echo "<dict><key>dev-entry</key><string>/dev/disk10s1</string>
<key>mount-point</key><string>$(cat "$ROOT/mounted" 2>/dev/null)</string></dict>")</array></dict>"
  [ ! -e "$ROOT/other-image" ] || echo "<dict><key>image-path</key><string>$ROOT/other.dmg</string>
<key>system-entities</key><array><dict><key>dev-entry</key><string>/dev/disk9</string></dict></array></dict>"
  echo '</array></dict></plist>' ;;
detach) if [ -e "$ROOT/refuses-and-detaches" ]; then
    rm "$ROOT/attached"; echo > "$ROOT/other-image"
    echo 'hdiutil: detach timed out' >&2; exit 16
  fi
  busy=$(cat "$ROOT/busy" 2>/dev/null || echo 0)
  if [ "$busy" -gt 0 ]; then
    echo $((busy - 1)) > "$ROOT/busy"; echo 'hdiutil: detach failed - Resource busy' >&2; exit 16
  fi
  at=$(cat "$ROOT/mounted")
  [ "$last" = /dev/disk9 ] || [ "$last" = "$at" ] || exit 1
  mv "$at" "$(cat "$ROOT/attached")/content" && rm "$ROOT/attached" "$ROOT/mounted" ;;
esac"#,
        ),
        (
            "pmset",
            "printf 'Battery Power:\n sleep 1 (sleep prevented by powerd)\nAC Power:\n sleep 0\n'",
        ),
        ("caffeinate", r#"echo "$*" > "$ROOT/awake""#),
        (
            "top",
            r#"printf 'CPU usage: 90.0%% user\nCPU usage: 3.1%% user, 4.2%% sys, 92.7%% idle\n'"#,
        ),
        ("launchctl", "echo 'Could not find service' >&2; exit 113"),
        (
            "mayfly",
            r#"[ "$*" = "doctor --json" ] || exit 64
echo '{"checks": [{"name": "sleep", "verdict": "fail", "detail": "the host sleeps (Battery Power after 1 min)"}]}'
exit 1"#,
        ),
        // `cargo test` prints what the journal's test prints, a suite how many tests ran, unless
        // `no-tests` is there; a build only succeeds
        (
            "cargo",
            r#"if [ "$1 $2 $3" = "xtask guest-launchers --out" ]; then
  mkdir -p "$4/linux-arm64" "$4/osx-arm64" || exit 1
  printf 'a launcher for Linux' > "$4/linux-arm64/launcher"
  printf 'a launcher for macOS' > "$4/osx-arm64/launcher"
  { printf 'schema = 1\nrevision = 1\n\n[sha256]\n'
    for platform in linux-arm64 osx-arm64; do
      sum=$(sha256sum "$4/$platform/launcher"); echo "$platform = \"${sum%% *}\""
    done; } > "$4/launchers.toml"
  exit 0
fi
if [ -n "$MAYFLY_HW01_LAUNCHERS" ]; then
  echo "$MAYFLY_HW01_LAUNCHER_REVISION $(cat "$MAYFLY_HW01_LAUNCHERS/linux-arm64/launcher")" \
    > "$ROOT/suite-launcher"
fi
case "$*" in
*real-tart* | *nextest*) [ -e "$ROOT/no-tests" ] ||
  echo '     Summary [   0.1s] 1 test run: 1 passed, 9 skipped' >&2 ;;
esac
[ -n "$MAYFLY_HW01_JOURNAL_DIR" ] || exit 0
[ -d "$MAYFLY_HW01_JOURNAL_DIR" ] || exit 1
echo 'test append::tests::x ... hw01-case journal-commit-cost pass {"commits_each":500}'"#,
        ),
    ];
    let bin = root.join("bin");
    std::fs::create_dir(&bin).expect("bin");
    let pass_on = profile.map_or_else(String::new, |file| {
        format!("export LLVM_PROFILE_FILE='{file}'")
    });
    for (name, body) in scripts {
        let text = format!(
            "#!/bin/sh
ROOT='{}'
FAKE='{}'
{pass_on}
echo \"$0 $*\" >> \"$ROOT/calls\"
{body}
",
            root.display(),
            fake.display()
        );
        script(&bin.join(name), &text);
    }
}

/// What a test captured at `remove-run-dir`: the record and the fake's invocation log.
#[derive(Default)]
struct Captured {
    record: Vec<Entry>,
    invocations: Vec<Value>,
}

struct World {
    dir: tempfile::TempDir,
    /// The directory's real path.
    root: PathBuf,
    said: Rc<RefCell<Vec<String>>>,
    caller_home: PathBuf,
    captured: Rc<RefCell<Captured>>,
    interrupt: Arc<AtomicBool>,
    /// Who the guests' agent runs as, user and group alike.
    agent: Cell<u32>,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let caller_home = dir.path().join("caller-home");
        std::fs::create_dir(&caller_home).expect("caller home");
        let created = tart_in(&caller_home, &["create", "caller-vm", "--linux"]);
        assert!(created.status.success(), "{created:?}");
        let tmp = dir.path().join("tmp");
        std::fs::create_dir(&tmp).expect("tmp");
        // `0700` whatever the umask: the run refuses a folder above its own that others may write in
        for above in [dir.path(), &tmp] {
            std::fs::set_permissions(above, std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .expect("a private folder");
        }
        let root = dir.path().canonicalize().expect("a real path");
        std::fs::create_dir(root.join("volumes")).expect("volumes");
        let profile = std::env::var("LLVM_PROFILE_FILE").ok();
        programs(&root, &fake_tart(), profile.as_deref());
        Self {
            dir,
            root,
            said: Rc::new(RefCell::new(Vec::new())),
            caller_home,
            captured: Rc::new(RefCell::new(Captured::default())),
            interrupt: Arc::new(AtomicBool::new(false)),
            agent: Cell::new(1000),
        }
    }

    /// An environment over the fake; `faults` goes to the run's home before anything runs, and
    /// `interrupt_at` sets the interruption when that step starts.
    fn env(&self, faults: &str, identity: Identity, interrupt_at: Option<&'static str>) -> Env {
        let faults = faults.to_owned();
        let captured = Rc::clone(&self.captured);
        let interrupt = Arc::clone(&self.interrupt);
        let on_step = move |step: &str, home: &Path| {
            if Some(step) == interrupt_at {
                interrupt.store(true, Ordering::SeqCst);
            }
            if step == "remove-run-dir" {
                let read = |p: PathBuf| std::fs::read_to_string(p).unwrap_or_default();
                let run_dir = home.parent().expect("the run directory");
                let mut captured = captured.borrow_mut();
                captured.record = read(run_dir.join("record.jsonl"))
                    .lines()
                    .map(|l| serde_json::from_str(l).expect("a record line"))
                    .collect();
                captured.invocations = read(home.join("invocations.jsonl"))
                    .lines()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect();
            }
        };
        let agent = self.agent.get();
        let on_home = move |home: &Path| {
            // A VM this run did not make, in its own home.
            assert!(
                tart_in(home, &["create", "foreign-vm", "--linux"])
                    .status
                    .success()
            );
            // a guest as an image has it: no launcher, and mostly an agent that is not root
            let guest = format!("launcher = \"absent\"\nuid = {agent}\ngid = {agent}\n");
            std::fs::write(home.join("guest.toml"), guest).expect("guest.toml");
            if !faults.is_empty() {
                std::fs::write(home.join("faults.toml"), &faults).expect("faults");
            }
        };
        let bin = self.root.join("bin");
        let said = Rc::clone(&self.said);
        Env {
            tart: bin.join("tart"),
            cargo: bin.join("cargo"),
            mayfly: bin.join("mayfly"),
            pmset: Some(bin.join("pmset")),
            caffeinate: Some(bin.join("caffeinate")),
            launchctl: Some(bin.join("launchctl")),
            top: Some(bin.join("top")),
            hdiutil: Some(bin.join("hdiutil")),
            volumes: self.root.join("volumes"),
            security: None,
            sudo: None,
            repo: crate::repo::root(),
            pins: pins(self.dir.path()),
            last: self.last(),
            temp_parent: self.dir.path().join("tmp"),
            keep_parent: self.root.join("mayfly-hw01-images"),
            no_launchers: None,
            out: RefCell::new(Box::new(std::io::sink())),
            pause: std::time::Duration::ZERO,
            window: std::time::Duration::ZERO,
            quiet: std::time::Duration::ZERO,
            caller_homes: vec![self.caller_home.clone()],
            identity,
            user_env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            interrupt: Arc::clone(&self.interrupt),
            // whatever this machine has free
            ps: PathBuf::from(child::PS),
            floor: super::disk::Floor {
                bytes: Arc::default(),
                why: Arc::default(),
                interrupt: Arc::clone(&self.interrupt),
            },
            run_id: "0a1b2c3d".to_owned(),
            hooks: Hooks {
                on_home: Some(Box::new(on_home)),
                on_step: Some(Box::new(on_step)),
                on_say: Some(Box::new(move |text| {
                    said.borrow_mut().push(text.to_owned())
                })),
            },
        }
    }

    /// Every part that needs no flag.
    fn options(&self) -> Options {
        self.only(&[Part::Linux, Part::Contracts, Part::Keychain])
    }

    fn only(&self, parts: &[Part]) -> Options {
        Options {
            parts: parts.to_vec(),
            report: Some(self.dir.path().join("report.json")),
            ..Options::default()
        }
    }

    fn last(&self) -> PathBuf {
        self.dir.path().join("last.json")
    }

    fn written(&self) -> Value {
        let text = std::fs::read(self.dir.path().join("report.json")).expect("the report");
        serde_json::from_slice(&text).expect("JSON")
    }

    /// The run directories that are there.
    fn run_dirs(&self) -> Vec<PathBuf> {
        ["tmp", "mayfly-hw01-images"]
            .iter()
            .filter_map(|folder| std::fs::read_dir(self.root.join(folder)).ok())
            .flatten()
            .map(|entry| entry.expect("an entry").path())
            .collect()
    }

    /// No `tart` was asked about a home that is not the run's.
    fn assert_no_strays(&self) {
        let strays = std::fs::read_to_string(self.root.join("strays")).unwrap_or_default();
        assert_eq!(strays, "", "calls outside the run's homes");
    }

    /// The VM names the fake was asked to stop or delete.
    fn removed(&self) -> BTreeSet<String> {
        self.captured
            .borrow()
            .invocations
            .iter()
            .filter(|r| r["event"] == "invoke")
            .filter_map(|r| r["argv"].as_array())
            .filter(|argv| {
                matches!(
                    argv.first().and_then(Value::as_str),
                    Some("stop" | "delete")
                )
            })
            .filter_map(|argv| argv.get(1).and_then(Value::as_str).map(str::to_owned))
            .collect()
    }

    fn recorded(&self, kind: fn(&Entry) -> Option<String>) -> BTreeSet<String> {
        self.captured
            .borrow()
            .record
            .iter()
            .filter_map(kind)
            .collect()
    }

    fn assert_clean(&self) {
        let calls = std::fs::read_to_string(self.root.join("calls")).unwrap_or_default();
        assert!(!calls.contains("-force"), "nothing is forced: {calls}");
        let left: Vec<_> = std::fs::read_dir(self.dir.path().join("tmp"))
            .expect("tmp")
            .collect();
        assert!(left.is_empty(), "the run directory is gone: {left:?}");
        assert!(!self.last().exists(), "and nothing points to it");
        let kept = self.root.join("mayfly-hw01-images");
        assert!(!kept.exists(), "nor is there a folder for kept images");
        let volumes = std::fs::read_dir(self.root.join("volumes")).expect("volumes");
        assert_eq!(volumes.count(), 0, "nothing is mounted");
        self.assert_no_strays();
        let caller = tart_in(&self.caller_home, &["get", "caller-vm", "--format", "json"]);
        assert!(caller.status.success(), "the caller's VM is untouched");
        let removed = self.removed();
        assert!(!removed.contains("caller-vm"), "{removed:?}");
        for pid in self.recorded(|e| match e {
            Entry::ProcessPid { pid, .. } => Some(pid.to_string()),
            _ => None,
        }) {
            assert!(
                !Path::new("/proc").join(&pid).exists(),
                "process {pid} still runs"
            );
        }
    }
}

/// The only leftover: the VM planted in the run's own home, which the record does not name,
/// stopped and deleted by the final sweep and reported.
fn assert_only_the_swept_foreign_vm(leftovers: &[String]) {
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
    assert!(
        leftovers[0].contains("vm foreign-vm in $RUN/home")
            && leftovers[0].contains("stopped and deleted"),
        "{leftovers:?}"
    );
}

fn vm_name(entry: &Entry) -> Option<String> {
    match entry {
        Entry::Vm { name } => Some(name.clone()),
        _ => None,
    }
}

fn image_name(entry: &Entry) -> Option<String> {
    match entry {
        Entry::Image { reference } => Some(reference.clone()),
        _ => None,
    }
}

fn status(report: &Value, id: &str) -> (String, String) {
    let check = report["parts"]
        .as_object()
        .expect("parts")
        .values()
        .flat_map(|part| part["checks"].as_array().expect("checks"))
        .find(|c| c["id"] == id)
        .unwrap_or_else(|| panic!("no check {id}"));
    (
        check["status"].as_str().unwrap_or_default().to_owned(),
        check["reason"].as_str().unwrap_or_default().to_owned(),
    )
}

/// Else an instrumented fake writes its profile into the working folder of whoever started it, which
/// only the stage `coverage` sees.
#[test]
fn should_pass_the_profile_file_on_when_the_stand_in_starts_with_an_empty_environment() {
    // given: `env` in the fake's place
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().canonicalize().expect("a real path");
    programs(&root, Path::new("/usr/bin/env"), Some("/profiles/%p"));

    // when
    // cleared here on purpose: not even a coverage run's variable may come from outside
    let done = Command::new(root.join("bin/tart"))
        .env_clear()
        .env("TART_HOME", root.join("tmp/mayfly-hw01-0a1b2c3d/home"))
        .output()
        .expect("run the stand-in");

    // then
    let said = String::from_utf8_lossy(&done.stdout);
    assert!(
        said.lines()
            .any(|line| line == "LLVM_PROFILE_FILE=/profiles/%p"),
        "{done:?}"
    );
}

#[test]
fn should_refuse_to_start_when_the_system_is_not_macos() {
    // given
    let systems = ["linux", "windows", "macos"];

    // when
    let verdicts = systems.map(supported);

    // then
    assert!(verdicts[0].is_err() && verdicts[1].is_err() && verdicts[2].is_ok());
    #[cfg(not(target_os = "macos"))]
    {
        let options = |parts: &[Part]| Options {
            parts: parts.to_vec(),
            yes: true,
            ..Options::default()
        };
        assert_eq!(super::run(&options(&[Part::Host])), 2);
        assert_eq!(super::run(&options(&[])), 0, "the list");
    }
}

#[test]
fn should_delete_exactly_the_record_when_a_check_fails_midway() {
    // given: the Linux base never boots
    let world = World::new();
    let faults = "[[rule]]\ncommand = \"run\"\nvm = \"hw01-0a1b2c3d-linux\"\naction = \"fail_before_effect\"\n";
    let env = world.env(faults, Identity::default(), None);

    // when
    let outcome = execute(&env, &world.options());

    // then
    assert_eq!(outcome.code, 1, "{:#}", outcome.report);
    assert_only_the_swept_foreign_vm(&outcome.leftovers);
    assert_eq!(status(&outcome.report, "run-lock-holder").0, "fail");
    assert_eq!(status(&outcome.report, "exec-guest").0, "not_run");
    let recorded = world.recorded(vm_name);
    assert!(
        recorded.contains("hw01-0a1b2c3d-linux") && recorded.contains("mfb-contract"),
        "{recorded:?}"
    );
    let deleted: BTreeSet<String> = world
        .removed()
        .into_iter()
        .filter(|n| !n.starts_with("hw01-0a1b2c3d-absent"))
        // The planted VM goes only in the final sweep of the run's home, and is reported.
        .filter(|n| n != "foreign-vm")
        .collect();
    let images = world.recorded(image_name);
    assert!(
        deleted.is_subset(&recorded.union(&images).cloned().collect()),
        "{deleted:?}"
    );
    // one VM moved to a second home, and goes with that folder
    let left: Vec<&String> = recorded.difference(&deleted).collect();
    assert_eq!(left, ["hw01-0a1b2c3d-moved"], "every other VM deleted");
    world.assert_clean();
}

#[test]
fn should_clean_up_and_stop_its_vm_when_the_run_is_interrupted() {
    // given: Ctrl-C arrives while the Linux base runs
    let world = World::new();
    let env = world.env("", Identity::default(), Some("exec-guest"));

    // when
    let outcome = execute(&env, &world.options());

    // then
    assert_eq!(outcome.code, 130);
    let parts = &outcome.report["parts"];
    assert_eq!(parts["linux"]["state"], "interrupted");
    assert!(parts.get("contracts").is_none(), "it never began");
    assert_ne!(status(&outcome.report, "run-lock-holder").0, "not_run");
    assert_ne!(status(&outcome.report, "exec-guest").0, "pass", "cut short");
    for id in ["exec-interactive-redirected", "install-runner-linux"] {
        assert_eq!(status(&outcome.report, id).0, "not_run", "{id}");
    }
    assert!(world.removed().contains("hw01-0a1b2c3d-linux"));
    assert_only_the_swept_foreign_vm(&outcome.leftovers);
    world.assert_clean();
}

/// The run's environment, where from `step` on no disk is free enough.
fn full_from(world: &World, step: &'static str) -> Env {
    let mut env = world.env("", Identity::default(), None);
    let (bytes, before) = (Arc::clone(&env.floor.bytes), env.hooks.on_step.take());
    env.hooks.on_step = Some(Box::new(move |now, home| {
        if now == step {
            bytes.store(u64::MAX, Ordering::SeqCst);
        }
        if let Some(before) = &before {
            before(now, home);
        }
    }));
    env
}

#[test]
fn should_stop_and_clean_up_when_the_disk_would_get_full() {
    for (step, at) in [
        ("pull-by-digest", "pull-by-digest"),
        ("image-store-contract", "public-manifest-fetch"),
    ] {
        // given
        let world = World::new();
        let env = full_from(&world, step);
        let page = Page::of(&env);

        // when
        let outcome = execute(&env, &world.options());

        // then: the step did not begin, the reason is said, and nothing stays
        assert_eq!(outcome.code, 1, "{step}");
        let (_, reason) = status(&outcome.report, at);
        let evidence = evidence(&outcome.report, at).to_string();
        let why = "have to stay free. Make room";
        assert!(
            reason.contains(why) || evidence.contains(why),
            "{step}: {reason} {evidence}"
        );
        assert!(page.text().contains("the run stopped: "), "{step}");
        assert!(!world.root.join("suite-launcher").exists(), "{step}");
        world.assert_clean();
    }
}

/// A `ps` that shows only `command`: every crashed run of these tests has the same id, and tests that
/// run at the same time start programs that bear it.
fn ps(world: &World, command: &str) -> PathBuf {
    let ps = world.root.join("bin/ps");
    script(
        &ps,
        &format!("#!/bin/sh\necho '4711 1 4711 S Thu Dec 25 10:00:00 2026 {command}'\n"),
    );
    ps
}

#[test]
fn should_keep_the_folder_when_a_home_cannot_be_listed() {
    // given: a home whose VMs Tart does not say
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let run_dir = crashed(&world, Some(""));
    let good = std::mem::replace(
        &mut env.tart,
        odd_tart(
            &world,
            "\"list \"*) echo 'the home is locked' >&2; exit 3 ;;",
        ),
    );
    let page = Page::of(&env);
    let part = world.only(&[Part::Keychain]);

    // when
    let code = super::clean_up(&env, None);
    let kept = run_dir.join("home").is_dir();
    let refused = super::prepare(&env, &part).is_err();
    let spare = world.root.join("spare");
    std::fs::rename(&run_dir, &spare).expect("the folder gone, as by hand");
    let real = std::mem::replace(&mut env.ps, ps(&world, "/sbin/launchd"));
    let next = super::prepare(&env, &part).map(|_| ());
    env.ps = real;
    std::fs::rename(&spare, &run_dir).expect("the folder back");
    env.tart = good;
    let again = super::clean_up(&env, None);

    // then: said with Tart's words and the way out, and a later cleanup ends it
    let text = page.text();
    assert_eq!((code, kept), (1, true), "{text}");
    assert!(
        text.contains("the VMs in $RUN/home could not be listed"),
        "{text}"
    );
    assert!(text.contains("the home is locked"), "{text}");
    let way_out = format!(
        "after a restart of the Mac, nothing of this run runs any more: delete the folder '{}'",
        run_dir.display()
    );
    assert!(text.contains(&way_out), "{text}");
    assert_eq!((refused, next), (true, Ok(())));
    assert_eq!((again, run_dir.exists()), (0, false), "{}", page.text());
}

/// A process that waits for good, in a group of its own, and what `ps` shows of it.
fn waiting() -> (std::process::Child, Process) {
    let mut command = Command::new("/bin/sh");
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .args(["-c", "echo; read x"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("it starts");
    let mut said = [0u8; 1];
    let out = child.stdout.as_mut().expect("its stdout");
    std::io::Read::read_exact(out, &mut said).expect("it speaks");
    let seen = child::seen(Path::new(child::PS), child.id()).expect("it runs");
    (child, seen)
}

#[test]
fn should_know_a_survivor_by_its_start_when_the_record_names_it() {
    // given: a process of an earlier run that still runs, one whose number is another's by now, and a
    // `ps` that says nothing
    let (mut child, seen) = waiting();
    let mut earlier = seen.clone();
    "Thu Dec 25 10:00:00 2025".clone_into(&mut earlier.started);
    let cleaned = |seen: &Process, ps: &str| {
        let world = World::new();
        let mut env = world.env("", Identity::default(), None);
        env.ps = PathBuf::from(ps);
        let entry = Entry::ProcessPid {
            id: 0,
            pid: child.id(),
            seen: Some(seen.clone()),
        };
        let record = serde_json::to_string(&entry).expect("an entry") + "\n";
        let run_dir = crashed(&world, Some(&record));
        let page = Page::of(&env);
        let code = super::clean_up(&env, None);
        (code, run_dir.is_dir(), page.text())
    };

    // when
    let (code, kept, text) = cleaned(&seen, child::PS);
    let (other_code, other_kept, other_text) = cleaned(&earlier, child::PS);
    let (_, silent_kept, silent) = cleaned(&seen, "/bin/false");
    let untouched = child.try_wait().expect("asked").is_none();
    child.kill().expect("it is ended");
    let _reaped = child.wait();

    // then
    assert_eq!((code, kept), (1, true), "{text}");
    let named = format!("process {} still runs: {}", seen.pid, seen.command);
    assert!(text.contains(&named), "{text}");
    assert_eq!((other_code, other_kept), (0, false), "{other_text}");
    assert!(
        silent_kept && silent.contains("`ps` does not answer"),
        "{silent}"
    );
    assert!(untouched);
}

#[test]
fn should_not_say_to_kill_a_process_when_it_holds_a_vm() {
    // given: a `ps` that shows the shim of a VM
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    env.ps = world.root.join("bin/ps");
    let shim = "/x/mayfly vm-shim --tart /x/tart --vm vm";
    let line = format!("4242 1 4242 S Thu Dec 25 10:00:00 2025 {shim}");
    script(&env.ps, &format!("#!/bin/sh\necho '{line}'\n"));
    let process = child::seen(&env.ps, 4242).expect("it is shown");
    let record = serde_json::to_string(&Entry::Below { process }).expect("an entry") + "\n";
    let run_dir = crashed(&world, Some(&record));
    let page = Page::of(&env);

    // when
    let code = super::clean_up(&env, None);

    // then
    let text = page.text();
    assert_eq!((code, run_dir.is_dir()), (1, true), "{text}");
    assert!(
        text.contains("process 4242 still runs and holds a VM"),
        "{text}"
    );
    assert!(!text.contains("kill"), "{text}");
}

#[test]
fn should_keep_the_folder_when_ps_never_ends() {
    // given
    let (mut child, seen) = waiting();
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    env.ps = world.root.join("bin/ps");
    script(&env.ps, "#!/bin/sh\nexec tail -f /dev/null\n");
    let entry = Entry::ProcessPid {
        id: 0,
        pid: child.id(),
        seen: Some(seen),
    };
    let record = serde_json::to_string(&entry).expect("an entry") + "\n";
    let run_dir = crashed(&world, Some(&record));
    let page = Page::of(&env);

    // when: it returns at all
    let code = super::clean_up(&env, None);
    child.kill().expect("it is ended");
    let _reaped = child.wait();

    // then
    let text = page.text();
    assert_eq!((code, run_dir.is_dir()), (1, true), "{text}");
    assert!(text.contains("`ps` does not answer"), "{text}");
}

#[test]
fn should_clean_up_to_the_end_when_the_record_holds_impossible_numbers() {
    // given
    let (mut child, seen) = waiting();
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let lines = [-5, 0, 1].map(|pid| {
        let mut process = seen.clone();
        process.pid = pid;
        serde_json::to_string(&Entry::Below { process }).expect("an entry") + "\n"
    });
    let run_dir = crashed(&world, Some(&lines.concat()));
    let page = Page::of(&env);

    // when
    let code = super::clean_up(&env, None);
    let untouched = child.try_wait().expect("asked").is_none();
    child.kill().expect("it is ended");
    let _reaped = child.wait();

    // then
    assert_eq!((code, run_dir.exists()), (0, false), "{}", page.text());
    assert!(untouched);
}

#[test]
fn should_finish_the_job_when_a_second_ctrl_c_ended_the_run_that_ended_a_suite() {
    // given: a suite with a call in a group of its own, and a run that ends without a cleanup, as at
    // a second Ctrl-C, while the suite is asked to end
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    env.hooks.on_step = Some(Box::new(|step, _| {
        assert_ne!(step, "end-suite", "the second Ctrl-C");
    }));
    let pins = super::pins::load(&env.pins).expect("pins");
    let mut session = Session::create(&env, pins, false).expect("a session");
    let run_dir = session.run_dir.clone();
    let ready = world.root.join("ready");
    let never = world.root.join("never");
    for fifo in [&ready, &never] {
        let made = Command::new("mkfifo").arg(fifo).status().expect("mkfifo");
        assert!(made.success());
    }
    let body = format!(
        "setsid /bin/sh -c 'echo $$ > \"$0\"; read x < \"$1\"' '{}' '{}' &\nwait",
        ready.display(),
        never.display()
    );
    let mut call = Call::new(
        Path::new("/bin/sh"),
        &["-c", &body],
        &[],
        std::time::Duration::from_secs(60),
    );
    call.grace = std::time::Duration::from_secs(30);
    let interrupt = Arc::clone(&world.interrupt);
    let waits = std::thread::spawn(move || {
        let pid = std::fs::read_to_string(&ready).expect("the number");
        interrupt.store(true, Ordering::SeqCst);
        pid
    });
    let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| session.run_suite(&call)));
    drop(session);
    let pid = waits.join().expect("a number").trim().to_owned();
    let runs = || {
        let pid = pid.parse().expect("a number");
        child::seen(Path::new(child::PS), pid).is_some()
    };
    let before = (cut.is_err(), runs(), run_dir.is_dir());
    let env = world.env("", Identity::default(), None);
    let page = Page::of(&env);

    // when
    let code = super::clean_up(&env, None);

    // then
    assert_eq!(before, (true, true, true));
    assert!(!runs(), "{}", page.text());
    assert!(!run_dir.exists(), "{}", page.text());
    assert_eq!(code, 0, "{}", page.text());
}

#[test]
fn should_not_count_a_kept_image_as_a_download_when_a_part_runs_again() {
    // given: a kept image, then no room for another one like it
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let first = execute(
        &env,
        &Options {
            keep_downloads: true,
            ..world.only(&[Part::Macos])
        },
    );
    let env = world.env("", Identity::default(), None);
    let pins = std::fs::read_to_string(&env.pins).expect("pins");
    let large = pins.replace("size_bytes = 1\n", "size_bytes = 1000000000000000000\n");
    std::fs::write(&env.pins, large).expect("pins");

    // when
    let again = execute(&env, &world.only(&[Part::Macos]));

    // then
    let id = "macos-pull";
    assert_eq!(status(&first.report, id), status(&again.report, id));
    assert_eq!(status(&again.report, id).0, "pass");
    assert_eq!(env.floor.why.get(), None);
    let _cleaned = super::clean_up(&env, None);
    world.assert_clean();
}

#[test]
fn should_report_the_image_store_contract_not_run_when_its_image_cannot_be_built() {
    // given
    let world = World::new();
    std::fs::write(world.root.join("push-refused"), "").expect("a mark");
    let env = world.env("", Identity::default(), None);

    // when
    let outcome = execute(&env, &world.options());

    // then
    for id in super::checks::IC_CASES {
        let (status, reason) = status(&outcome.report, id);
        assert_eq!(status, "not_run", "{id}");
        assert!(reason.contains("not built: push: "), "{id}: {reason}");
    }
    assert_eq!(status(&outcome.report, "contract-image").0, "fail");
    assert_eq!(status(&outcome.report, "launcher-verify").0, "pass");
    world.assert_clean();
}

#[test]
fn should_put_mayflys_own_launcher_into_the_guest_when_the_linux_part_runs() {
    // given: guests without a launcher, whose agent is not root
    let world = World::new();
    let env = world.env("", Identity::default(), None);

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux, Part::Contracts]));

    // then: the one this checkout builds, which then installs the runner
    let report = &outcome.report;
    for id in [
        "guest-launchers",
        "launcher-verify",
        "install-runner-linux",
        "contract-image",
    ] {
        assert_eq!(
            status(report, id).0,
            "pass",
            "{id}: {:#}",
            evidence(report, id)
        );
    }
    let installed = &evidence(report, "launcher-verify")[0];
    assert_eq!(installed["agent_uid"], "1000", "{installed}");
    assert_eq!(installed["same_file"], true, "{installed}");
    let suite = std::fs::read_to_string(world.root.join("suite-launcher")).expect("it ran");
    assert_eq!(
        suite, "1 a launcher for Linux\n",
        "the contract gets the same"
    );
    world.assert_clean();
}

#[test]
fn should_follow_a_job_to_its_exit_code_when_a_script_is_its_runner() {
    // given
    let world = World::new();
    let env = world.env("", Identity::default(), None);

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux]));

    // then: launched, asked about beside a second one, and followed to its end
    let report = &outcome.report;
    for id in ["launch-script-runner", "status-cost", "runner-end"] {
        let why = evidence(report, id);
        assert_eq!(status(report, id).0, "pass", "{id}: {why:#}");
    }
    let launched = &evidence(report, "launch-script-runner")[0];
    assert_eq!(launched["config_bytes"], 65536, "{launched}");
    let cost = evidence(report, "status-cost");
    let rows = cost.as_array().expect("rows");
    let asked: Vec<&Value> = rows.iter().map(|row| &row["asked"]).collect();
    assert_eq!(asked, [0, 2, 2, 2], "two VMs, one round each");
    assert_eq!(
        rows[3]["guests_busy_per_mille"],
        serde_json::json!([100, 100])
    );
    assert_eq!(
        rows[0]["mac"], "CPU usage: 3.1% user, 4.2% sys, 92.7% idle",
        "the second sample, which is the measured one"
    );
    let end = &evidence(report, "runner-end")[0];
    assert_eq!(end["status_at_the_end"]["code"], 7, "{end}");
    world.assert_clean();
}

#[test]
fn should_report_tarts_own_words_when_the_guests_agent_is_not_up_yet() {
    // given: the words mayfly knows, then others
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let root = world.root.display();
    env.tart = odd_tart(
        &world,
        &format!(
            "\"exec \"*) if [ \"$2 $3\" = \"hw01-0a1b2c3d-launcher true\" ]; then\n\
             n=$(cat '{root}/tries' 2>/dev/null || echo 0); echo $((n + 1)) > '{root}/tries'\n\
             case $n in 0) echo 'is the Tart Guest Agent running?' >&2; exit 1 ;;\n\
             1) echo 'the socket is not there' >&2; exit 2 ;; esac; fi ;;"
        ),
    );

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux]));

    // then: a finding, and the guest is used all the same
    let report = &outcome.report;
    assert_eq!(status(report, "agent-not-up").0, "fail");
    let said = evidence(report, "agent-not-up");
    assert_eq!(
        said[0]["refusals"],
        serde_json::json!([
            {"answered": "exit 1: is the Tart Guest Agent running?", "printed": ""},
            {"answered": "exit 2: the socket is not there", "printed": ""},
        ])
    );
    assert_eq!(status(report, "exec-missing-program").0, "pass");
    assert_eq!(status(report, "launcher-verify").0, "pass");
    world.assert_clean();
}

#[test]
fn should_stop_the_vm_of_a_second_home_when_the_home_was_renamed() {
    // given
    let world = World::new();
    let env = world.env("", Identity::default(), None);

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux]));

    // then
    let said = evidence(&outcome.report, "home-of-a-running-vm");
    assert_eq!(said[0]["second_home"]["running"], true, "{said:#}");
    assert_eq!(
        said[0]["renamed_while_it_ran"]["exec"], "exit 0",
        "{said:#}"
    );
    assert_eq!(said[0]["stopped_after_the_rename"], "exit 0", "{said:#}");
    world.assert_clean();
}

#[test]
fn should_go_on_without_the_launcher_when_it_cannot_be_put_into_the_guest() {
    // given
    let world = World::new();
    let faults = "[[rule]]\ncommand = \"exec\"\nvm = \"hw01-0a1b2c3d-launcher\"\narg0 = \"/usr/bin/sudo\"\n\
                  action = \"fail_before_effect\"\nstderr = \"no such user\"\n";
    let env = world.env(faults, Identity::default(), None);

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux]));

    // then
    assert_eq!(status(&outcome.report, "launcher-verify").0, "fail");
    let said = evidence(&outcome.report, "launcher-verify").to_string();
    assert!(said.contains("install the launcher"), "{said}");
    let (runner, why) = status(&outcome.report, "install-runner-linux");
    assert_eq!(runner, "not_run");
    assert!(why.contains("no guest holds the launcher"), "{why}");
    assert_eq!(status(&outcome.report, "contract-image").0, "pass");
    world.assert_clean();
}

#[test]
fn should_download_nothing_when_the_launchers_cannot_be_built() {
    // given
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    env.no_launchers = Some("target x missing: run 'rustup target add x'".to_owned());

    // when
    let refused = [Part::Linux, Part::Contracts, Part::Macos]
        .map(|part| super::prepare(&env, &world.only(&[part])).map(|_| ()));
    let without = super::prepare(&env, &world.only(&[Part::Host, Part::Homes])).map(|_| ());

    // then: said before anything starts, with what to do
    for why in refused {
        assert!(why.is_err_and(|why| why.contains("run 'rustup target add x'")));
    }
    assert_eq!(without, Ok(()));
}

#[test]
fn should_find_no_planted_identity_when_the_report_is_written() {
    // given: Tart's output carries the host's names, a real MAC and a token
    let world = World::new();
    let planted = "owners-mac pat /Users/pat/Library/x C02XK1ABJG5H A1B2C3D4-0000-1111-2222-333344445555 \
         8e:22:11:00:aa:01";
    let token = super::redact::planted_token();
    let faults = format!(
        "[[rule]]\ncommand = \"get\"\nvm = \"hw01-0a1b2c3d-absent\"\naction = \"fail_before_effect\"\n\
         exit_code = 2\nstderr = \"does not exist on {planted}\"\n\
         [[rule]]\ncommand = \"exec\"\narg0 = \"uname\"\njob_stdout = \"Linux {token}\"\n"
    );
    let identity = Identity {
        hostnames: vec!["owners-mac.local".to_owned()],
        username: Some("pat".to_owned()),
        home: Some("/Users/pat".to_owned()),
        serial: Some("C02XK1ABJG5H".to_owned()),
        hardware_uuid: Some("A1B2C3D4-0000-1111-2222-333344445555".to_owned()),
        service_user: None,
        volumes: vec!["Backup of Pat".to_owned()],
        checkout: Vec::new(),
    };
    let env = world.env(&faults, identity, None);

    // when
    let outcome = execute(&env, &world.options());

    // then
    let written = std::fs::read_to_string(world.dir.path().join("report.json")).expect("report");
    for leak in [
        "owners-mac",
        "C02XK1ABJG5H",
        "A1B2C3D4",
        "8e:22:11:00:aa:01",
        "ghp_",
        "/home/",
        "/tmp/",
        "/Users/",
    ] {
        assert!(!written.contains(leak), "{leak} in {written}");
    }
    assert_eq!(
        super::redact::find_word(&written, "pat"),
        None,
        "the user name, as a word"
    );
    assert!(written.contains("<home>/Library/x"), "{written}");
    assert!(
        !super::redact::Redactor::new(&Identity::default(), world.dir.path(), &[], &[])
            .text(&written)
            .contains(&token)
    );
    assert!(
        written.contains("<hostname>") && written.contains("<serial>"),
        "{written}"
    );
    let (exec, reason) = status(&outcome.report, "exec-guest");
    assert_eq!(
        (exec.as_str(), reason.contains("redaction")),
        ("fail", true),
        "{reason}"
    );
    super::report::validate(&outcome.report).expect("schema");
}

#[test]
fn should_delete_what_a_crashed_run_recorded_when_cleanup_replays_it() {
    // given: a run directory as a crash leaves it: a recorded VM, an unrecorded one a contract
    // suite left in the run's home, and a VM in the caller's home
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let run_dir = world
        .dir
        .path()
        .join("tmp")
        .join("mayfly-hw01-0a1b2c3d-crashd");
    let home = run_dir.join("home");
    for dir in [&run_dir, &home] {
        std::fs::create_dir(dir).expect("mkdir");
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("chmod");
    }
    for name in ["hw01-0a1b2c3d-linux", "left-by-a-suite"] {
        assert!(
            tart_in(&home, &["create", name, "--linux"])
                .status
                .success()
        );
    }
    std::fs::write(
        run_dir.join("record.jsonl"),
        "{\"kind\":\"vm\",\"name\":\"hw01-0a1b2c3d-linux\"}\n",
    )
    .expect("record");
    let crashed = Last {
        run_dir: run_dir.clone(),
        kept: false,
    };
    last::save(&env.last, &crashed).expect("the note of it");

    // when: no directory is named
    let code = super::clean_up(&env, None);

    // then
    assert!(!run_dir.exists(), "the run directory is gone");
    assert!(!env.last.exists(), "and nothing points to it");
    assert_eq!(super::clean_up(&env, None), 0, "nothing is left to do");
    assert_eq!(
        code, 0,
        "the unrecorded VM was stopped and deleted, and reported"
    );
    let caller = tart_in(
        &world.caller_home,
        &["get", "caller-vm", "--format", "json"],
    );
    assert!(caller.status.success(), "the caller's VM is untouched");
}

#[test]
fn should_refuse_a_directory_when_it_is_not_a_run_of_hw01() {
    // given
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let other = world.dir.path().join("tmp").join("something-else");
    std::fs::create_dir(&other).expect("mkdir");
    std::fs::write(other.join("keep"), "x").expect("file");

    // when
    let code = super::clean_up(&env, Some(&other));

    // then
    assert_eq!(code, 2);
    assert!(other.join("keep").exists(), "nothing removed");
}

#[test]
fn should_answer_every_check_when_the_parts_without_an_image_run() {
    // given
    let world = World::new();
    let env = world.env("", Identity::default(), None);

    // when
    let outcome = execute(&env, &world.only(&[Part::Homes, Part::Host]));

    // then
    assert_eq!(
        outcome.leftovers.len(),
        1,
        "the planted VM: {:?}",
        outcome.leftovers
    );
    for id in [
        "tart-version",
        "sleep-settings",
        "launchctl-unknown-job",
        "journal-commit-cost",
        "home-missing",
        "home-new-makes-no-vms",
        "homes-two",
        "home-renamed",
        "volume-unmounted",
    ] {
        assert_eq!(
            status(&outcome.report, id).0,
            "pass",
            "{:#}",
            outcome.report
        );
    }
    let parts = &outcome.report["parts"];
    let names: Vec<&String> = parts.as_object().expect("parts").keys().collect();
    assert_eq!(names, ["homes", "host"], "no other part has a row");
    assert_eq!(parts["host"]["state"], "finished");
    let text = outcome.report.to_string();
    assert!(
        text.contains("sleep prevented by <program>"),
        "as printed, but for the programs: {text}"
    );
    assert!(text.contains("commits_each"), "{text}");
    assert_eq!(outcome.report, world.written());
    assert!(world.recorded(image_name).is_empty(), "nothing was pulled");
    let said = world.said.borrow();
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("removable volume, allow it"), "{said:?}");
    world.assert_clean();
}

#[test]
fn should_go_on_with_the_other_homes_when_tart_answers_otherwise() {
    // given: deleting a VM fails in the home where that is tried
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let odd = world.root.join("bin/odd-tart");
    let tart = world.root.join("bin/tart");
    let text = format!(
        "#!/bin/sh\ncase \"$1 $TART_HOME\" in \"delete \"*/homes/b) echo no >&2; exit 1 ;; esac\nexec '{}' \"$@\"\n",
        tart.display()
    );
    script(&odd, &text);
    env.tart = odd;

    // when
    let outcome = execute(&env, &world.only(&[Part::Homes]));

    // then
    assert_eq!(outcome.code, 1);
    assert_eq!(status(&outcome.report, "homes-two").0, "fail");
    for id in ["home-renamed", "volume-unmounted"] {
        assert_eq!(status(&outcome.report, id).0, "pass", "{id}");
    }
    world.assert_clean();
}

#[test]
fn should_unmount_its_volume_when_the_check_that_mounted_it_fails() {
    // given: no VM can be made on the volume
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let odd = world.root.join("bin/odd-tart");
    let text = format!(
        "#!/bin/sh\ncase \"$1 $TART_HOME\" in \"create \"*/volumes/*) exit 1 ;; esac\nexec '{}' \"$@\"\n",
        world.root.join("bin/tart").display()
    );
    script(&odd, &text);
    env.tart = odd;

    // when
    let outcome = execute(&env, &world.only(&[Part::Homes]));

    // then
    assert_eq!(status(&outcome.report, "volume-unmounted").0, "fail");
    let log = std::fs::read_to_string(world.root.join("hdiutil.log")).expect("a log");
    let verbs: Vec<&str> = log.lines().filter_map(|l| l.split(' ').next()).collect();
    assert_eq!(
        verbs,
        ["create", "attach", "info", "info", "detach", "info"],
        "{log}"
    );
    world.assert_clean();
}

#[test]
fn should_mount_its_volume_again_when_tart_made_a_folder_in_its_place() {
    // given: a Tart that can make folders where volumes are mounted
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let odd = world.root.join("bin/odd-tart");
    let text = format!(
        "#!/bin/sh\ncase \"$TART_HOME\" in */volumes/*)\n  [ -d \"${{TART_HOME%/home}}\" ] || {{ mkdir -p \"$TART_HOME/cache\"; echo '[]'; exit 0; }} ;;\nesac\nexec '{}' \"$@\"\n",
        world.root.join("bin/tart").display()
    );
    script(&odd, &text);
    env.tart = odd;

    // when
    let outcome = execute(&env, &world.only(&[Part::Homes]));

    // then: it is said, removed, and the volume is where it was
    let part = &outcome.report["parts"]["homes"];
    let check = part["checks"]
        .as_array()
        .and_then(|c| c.last())
        .expect("a check");
    assert_eq!(
        (&check["id"], &check["status"]),
        (&"volume-unmounted".into(), &"pass".into())
    );
    assert_eq!(check["evidence"][0]["unmounted"], "absent");
    assert_eq!(check["evidence"][0]["after_list"]["folder"], true);
    assert_eq!(
        check["evidence"][1]["vms_while_unmounted"],
        serde_json::json!([])
    );
    world.assert_clean();
}

#[test]
fn should_have_written_every_earlier_check_when_a_run_is_cut_off() {
    // given: what the file holds when a later check starts is what a crash would leave
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let seen = Rc::new(RefCell::new(None));
    let file = world.dir.path().join("report.json");
    let on_step = env.hooks.on_step.take().expect("a hook");
    let at = Rc::clone(&seen);
    env.hooks.on_step = Some(Box::new(move |step, home| {
        if step == "homes-two" {
            let text = std::fs::read(&file).expect("a report");
            let report: Value = serde_json::from_slice(&text).expect("a whole one");
            *at.borrow_mut() = Some(report);
        }
        on_step(step, home);
    }));

    // when
    let _outcome = execute(&env, &world.only(&[Part::Homes]));

    // then
    let report = seen.borrow().clone().expect("the check started");
    super::report::validate(&report).expect("schema");
    let homes = &report["parts"]["homes"];
    assert_eq!(homes["state"], "unfinished");
    let ids: Vec<&str> = homes["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert_eq!(ids, ["home-missing", "home-new-makes-no-vms"]);
}

#[test]
fn should_refuse_a_new_part_when_an_earlier_run_was_not_cleaned_up() {
    // given
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let run_dir = world.root.join("tmp/mayfly-hw01-crashed");
    std::fs::create_dir(&run_dir).expect("mkdir");
    let crashed = Last {
        run_dir: run_dir.clone(),
        kept: false,
    };
    last::save(&env.last, &crashed).expect("the note of it");

    // when
    let refused = super::prepare(&env, &world.only(&[Part::Homes])).map(|_| ());
    let code = execute(&env, &world.only(&[Part::Homes])).code;
    std::fs::remove_dir(&run_dir).expect("removed by hand");
    let after = super::prepare(&env, &world.only(&[Part::Homes])).map(|_| ());

    // then
    let why = refused.expect_err("refused");
    assert!(why.contains("cargo xtask hw01 --cleanup"), "{why}");
    assert_eq!(code, 2);
    assert_eq!(world.run_dirs().len(), 0, "nothing was made");
    assert_eq!(after, Ok(()), "a folder that is gone stops nobody");
}

#[test]
fn should_leave_a_run_alone_when_it_still_goes_on() {
    // given: a run whose process lives
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let pins = super::pins::load(&env.pins).expect("pins");
    let session = super::session::Session::create(&env, pins, false).expect("a run");

    // when
    let code = super::clean_up(&env, None);

    // then
    assert_eq!(code, 2);
    assert!(session.home.is_dir(), "untouched");
}

#[test]
fn should_keep_only_the_images_for_the_next_run_when_asked_to() {
    // given
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let keep = Options {
        keep_downloads: true,
        ..world.only(&[Part::Linux])
    };

    // when: a run keeps them, and one that does not ask finds them and leaves them
    let first = execute(&env, &keep);
    let kept = world.run_dirs();
    let note = last::load(&env.last).expect("a note");
    let left: BTreeSet<String> = std::fs::read_dir(&kept[0])
        .expect("the run directory")
        .map(|e| {
            e.expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let vms = tart_in(&kept[0].join("home"), &["list", "--quiet"]);
    let next = super::prepare(&env, &world.only(&[Part::Linux])).expect("it may start");
    let second = execute(&env, &world.only(&[Part::Linux]));
    let still = world.run_dirs();

    // then: not where macOS deletes old files
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].parent(), Some(env.keep_parent.as_path()));
    assert_eq!(
        note,
        Some(Last {
            run_dir: kept[0].clone(),
            kept: true
        })
    );
    assert_eq!(
        left,
        ["home", "lock", "record.jsonl"].map(str::to_owned).into()
    );
    let vms = String::from_utf8_lossy(&vms.stdout).into_owned();
    let lines: Vec<&str> = vms.lines().collect();
    assert_eq!(lines.len(), 1, "the image and no VM: {vms}");
    assert!(lines[0].starts_with("registry.example/linux"), "{vms}");
    assert!(next.plan.contains("are used again"), "{}", next.plan);
    let (_, why) = status(&second.report, "pull-makes-no-vms");
    assert!(
        why.contains("was there already"),
        "nothing was pulled: {why}"
    );
    let reused =
        |outcome: &super::Outcome| outcome.report["parts"]["linux"]["images_were_kept"].as_bool();
    assert_eq!((reused(&first), reused(&second)), (Some(false), Some(true)));
    assert_eq!(still, kept, "only a cleanup removes them");
    assert_eq!(super::clean_up(&env, None), 0);
    world.assert_clean();
}

#[test]
fn should_name_each_command_first_when_it_uses_sudo() {
    // given: a sudo that notes its arguments and makes what `mktemp` would
    let world = World::new();
    let identity = Identity {
        home: Some(world.root.join("owner").display().to_string()),
        ..Identity::default()
    };
    let mut env = world.env("", identity, None);
    let sudo = world.root.join("bin/sudo");
    let text = format!(
        "#!/bin/sh\necho \"$*\" >> '{}/sudo.log'\n[ \"$2\" != mktemp ]\n",
        world.root.display()
    );
    script(&sudo, &text);
    env.sudo = Some(sudo);
    let options = Options {
        service_user: Some("nobody".to_owned()),
        ..world.only(&[])
    };

    // when
    let outcome = execute(&env, &options);

    // then: the folder was refused, so nothing after it ran
    let log = std::fs::read_to_string(world.root.join("sudo.log")).expect("sudo ran");
    let ran: Vec<&str> = log.lines().collect();
    assert_eq!(ran.len(), 2, "{log}");
    assert_eq!(ran[0], "-v");
    let said = world.said.borrow();
    assert_eq!(said.len(), 3, "{said:?}");
    assert!(
        said[0].contains("`sudo launchctl bootout system/"),
        "{said:?}"
    );
    assert!(said[1].contains("password"), "{said:?}");
    let command = ran[1].strip_prefix("-n ").expect("never asks by itself");
    assert_eq!(
        said[2],
        format!("sudo, to make the service's folder: {command}")
    );
    assert_eq!(status(&outcome.report, "launchd-service-mode").0, "fail");
    world.assert_clean();
}

#[test]
fn should_list_every_part_and_start_nothing_when_none_is_named() {
    // given
    let pins = super::pins::load(&crate::repo::root().join("tools/hw01/images.toml"));

    // when
    let list = super::list(&pins.expect("the committed pins"));

    // then
    for part in super::parts::ALL {
        assert!(list.contains(&format!("\n{}\n", part.name())), "{list}");
    }
    assert!(list.contains("cargo xtask hw01 host homes"), "{list}");
}

#[test]
fn should_notice_when_tart_is_asked_about_a_home_that_is_not_the_runs() {
    // given: a missing `TART_HOME`, the caller's own, and one reached from the run's folder
    let world = World::new();
    let tart = world.root.join("bin/tart");
    let run = world.root.join("tmp/mayfly-hw01-x/../../caller-home");
    let homes = [None, Some(world.caller_home.clone()), Some(run)];

    // when
    let codes = homes.map(|home| {
        let mut call = Command::new(&tart);
        call.env_remove("TART_HOME").arg("list");
        call.envs(home.map(|home| ("TART_HOME", home)));
        call.status().expect("the script").code()
    });

    // then
    assert_eq!(codes, [Some(97); 3]);
    let strays = std::fs::read_to_string(world.root.join("strays")).expect("noted");
    assert_eq!(strays.lines().count(), 3, "{strays}");
}

/// A `tart` that runs `case` first, a shell `case` on `"$1 $TART_HOME"`, and else is the world's.
fn odd_tart(world: &World, case: &str) -> PathBuf {
    let odd = world.root.join("bin/odd-tart");
    let text = format!(
        "#!/bin/sh\ncase \"$1 $TART_HOME\" in {case} esac\nexec '{}' \"$@\"\n",
        world.root.join("bin/tart").display()
    );
    script(&odd, &text);
    odd
}

fn evidence(report: &Value, id: &str) -> Value {
    let checks = report["parts"].as_object().expect("parts").values();
    checks
        .flat_map(|part| part["checks"].as_array().expect("checks"))
        .find(|check| check["id"] == id)
        .map_or(Value::Null, |check| check["evidence"].clone())
}

/// The directory of a run that crashed, with `record`, and the note of it.
fn crashed(world: &World, record: Option<&str>) -> PathBuf {
    let run_dir = world.root.join("tmp/mayfly-hw01-0a1b2c3d-crashd");
    for dir in [&run_dir, &run_dir.join("home")] {
        std::fs::create_dir(dir).expect("mkdir");
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("chmod");
    }
    if let Some(record) = record {
        std::fs::write(run_dir.join("record.jsonl"), record).expect("record");
    }
    let last = Last {
        run_dir: run_dir.clone(),
        kept: false,
    };
    last::save(&world.last(), &last).expect("the note of it");
    run_dir
}

/// What the owner reads, for a test to read.
#[derive(Clone, Default)]
struct Page(Rc<RefCell<Vec<u8>>>);

impl std::io::Write for Page {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Page {
    fn of(env: &Env) -> Self {
        let page = Self::default();
        *env.out.borrow_mut() = Box::new(page.clone());
        page
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.borrow()).into_owned()
    }
}

#[test]
fn should_report_tarts_own_words_when_a_renamed_home_is_refused() {
    // given: Tart fails in the home after its renaming, in one call in words and in one with an
    // answer nobody expected
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let case = "\"list \"*/homes/after) echo 'this home was moved' >&2; exit 3 ;;\n\
                \"get \"*/homes/after) echo '{\"State\": \"odd\"}'; exit 0 ;;";
    env.tart = odd_tart(&world, case);

    // when
    let outcome = execute(&env, &world.only(&[Part::Homes]));

    // then
    assert_eq!(status(&outcome.report, "home-renamed").0, "fail");
    let said = &evidence(&outcome.report, "home-renamed")[0];
    assert_eq!(
        said["listed_after"]["answered"], "exit 3: this home was moved",
        "{said:#}"
    );
    assert_eq!(said["vm"]["mac_same"], Value::Null, "not known: {said:#}");
    assert_eq!(said["vm"]["get_said"][1]["printed"], "{\"State\": \"odd\"}");
    assert_eq!(said["vm"]["device_and_inode_same"], true);
    world.assert_clean();
}

#[test]
fn should_clean_up_when_the_terminal_is_gone() {
    // given: nobody reads what the run writes any more
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    *env.out.borrow_mut() = Box::new(writer);

    // when
    let outcome = execute(&env, &world.only(&[Part::Homes]));
    super::tell(&env, &outcome);

    // then
    assert_eq!(status(&outcome.report, "volume-unmounted").0, "pass");
    world.assert_clean();
}

#[test]
fn should_only_ask_for_the_end_when_the_terminal_hangs_up_twice() {
    // given
    let flag = Arc::new(AtomicBool::new(false));
    super::handle_hangup(&flag).expect("a handler");
    let hang_up = || signal_hook::low_level::raise(signal_hook::consts::SIGHUP).expect("sent");

    // when: the handler has run when `raise` returns
    hang_up();
    hang_up();

    // then: this process lives to say so
    assert!(flag.load(Ordering::SeqCst));
}

#[test]
fn should_leave_no_volume_when_ctrl_c_comes_while_it_is_mounted() {
    // given: Ctrl-C is there before the first `hdiutil` call
    let world = World::new();
    let env = world.env("", Identity::default(), Some("volume-unmounted"));

    // when
    let outcome = execute(&env, &world.only(&[Part::Homes]));

    // then: it was mounted whole, and unmounted
    assert_eq!(outcome.code, 130);
    let log = std::fs::read_to_string(world.root.join("hdiutil.log")).expect("a log");
    assert!(log.contains("\nattach "), "{log}");
    world.assert_clean();
}

#[test]
fn should_unmount_its_volume_when_it_was_mounted_under_another_name() {
    // given
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    std::fs::write(world.root.join("other-name"), "mayfly-hw01-0a1b2c3d 1").expect("a name");

    // when
    let outcome = execute(&env, &world.only(&[Part::Homes]));

    // then: the report says where it was
    let said = evidence(&outcome.report, "volume-unmounted").to_string();
    assert!(
        said.contains("not where its name says: /dev/disk9s1"),
        "{said}"
    );
    world.assert_clean();
}

#[test]
fn should_try_again_and_say_so_when_a_volume_is_in_use_at_first() {
    // given
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    std::fs::write(world.root.join("busy"), "2").expect("busy");

    // when
    let outcome = execute(&env, &world.only(&[Part::Homes]));

    // then
    assert_eq!(status(&outcome.report, "volume-unmounted").0, "pass");
    let refused = &evidence(&outcome.report, "volume-unmounted")[0]["unmount_refused"];
    let busy = "exit 16: hdiutil: detach failed - Resource busy";
    assert_eq!(*refused, serde_json::json!([busy, busy]));
    let found = &evidence(&outcome.report, "volume-unmounted")[0]["found_by_its_image"];
    assert_eq!(*found, true, "what a cleanup goes by");
    world.assert_clean();
}

#[test]
fn should_keep_the_run_until_its_image_is_detached_when_that_fails() {
    // given: the volume stays in use for longer than the run tries
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    std::fs::write(world.root.join("busy"), "1000").expect("busy");

    // when
    let first = execute(&env, &world.only(&[Part::Homes]));
    let kept = world.run_dirs();
    let refused = super::prepare(&env, &world.only(&[Part::Homes])).map(|_| ());
    let page = Page::of(&env);
    let second = super::clean_up(&env, None);
    let still = page.text();
    std::fs::write(world.root.join("busy"), "0").expect("free");
    let third = super::clean_up(&env, None);

    // then: nothing it still needs was deleted, and the next cleanup knows of it
    assert_eq!(kept.len(), 1);
    let left = first.leftovers.join("\n");
    let mount = world.root.join("volumes/mayfly-hw01-0a1b2c3d");
    let still_there = format!("still mounted ({})", mount.display());
    assert!(left.contains(&still_there), "{left}");
    assert!(left.contains("--cleanup` again, now or later"), "{left}");
    assert!(refused.is_err_and(|why| why.contains("--cleanup")));
    assert_eq!(second, 1);
    assert!(still.contains("NOT everything"), "{still}");
    assert!(!still.contains("cleaned up"), "{still}");
    assert_eq!(third, 0);
    world.assert_clean();
}

#[test]
fn should_clean_up_when_the_records_last_line_was_cut_off() {
    // given: a crash, or a full disk, in the middle of a line, and of a letter
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let run_dir = crashed(&world, None);
    let home = run_dir.join("home");
    let created = tart_in(&home, &["create", "hw01-0a1b2c3d-linux", "--linux"]);
    assert!(created.status.success());
    let mut record =
        b"{\"kind\":\"vm\",\"name\":\"hw01-0a1b2c3d-linux\"}\n{\"kind\":\"vm\",\"na".to_vec();
    record.push(0xC5);
    std::fs::write(run_dir.join("record.jsonl"), record).expect("record");

    // when
    let code = super::clean_up(&env, None);

    // then
    assert_eq!(code, 0);
    world.assert_clean();
}

#[test]
fn should_write_whole_lines_when_an_earlier_one_was_cut_off() {
    // given: what a full disk leaves of a line
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let pins = super::pins::load(&env.pins).expect("pins");
    let mut session = super::session::Session::create(&env, pins, false).expect("a run");
    let vm = |name: &str| Entry::Vm {
        name: name.to_owned(),
    };
    session.note(vm("a")).expect("noted");
    let file = session.run_dir.join("record.jsonl");
    let mut text = std::fs::read_to_string(&file).expect("the record");
    let whole = text.clone();
    text.push_str("{\"kind\":");
    std::fs::write(&file, text).expect("half a line");

    // when
    session.note(vm("b")).expect("noted");

    // then
    let text = std::fs::read_to_string(&file).expect("the record");
    let added = text.strip_prefix(&whole).expect("the first line stays");
    assert_eq!(added, "{\"kind\":\"vm\",\"name\":\"b\"}\n");
}

#[test]
fn should_say_exactly_what_to_delete_when_a_run_cannot_be_replayed() {
    // given: macOS deleted the record of a run that has a VM running and its volume mounted
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let run_dir = crashed(&world, None);
    let home = run_dir.join("home");
    let running = r#"[{"Name": "left", "Running": true}, {"Name": "idle", "Running": false}]"#;
    let case = format!("\"list \"*-crashd/home) echo '{running}'; exit 0 ;;");
    env.tart = odd_tart(&world, &case);
    let image = run_dir.join("volume.sparseimage");
    std::fs::write(world.root.join("attached"), image.display().to_string()).expect("attached");
    std::fs::write(world.root.join("no-mount-point"), "").expect("attached only");
    std::fs::write(&image, "").expect("an image");
    let page = Page::of(&env);

    // when
    let code = super::clean_up(&env, None);
    let there = home.is_dir();
    env.ps = ps(&world, "/sbin/launchd");
    std::fs::remove_dir_all(&run_dir).expect("deleted by hand");
    let early = super::prepare(&env, &world.only(&[Part::Homes])).map(|_| ());
    std::fs::remove_file(world.root.join("attached")).expect("unmounted by hand");
    let after = super::prepare(&env, &world.only(&[Part::Homes])).map(|_| ());

    // then
    let text = page.text();
    assert_eq!(code, 2);
    assert!(there, "nothing was deleted");
    let steps: Vec<usize> = [
        format!(
            "1. stop its VM: `TART_HOME='{}' tart stop left`",
            home.display()
        ),
        "2. unmount its disk image now, not after a restart, when /dev/disk9 may be another disk: \
         `hdiutil detach /dev/disk9`; if that fails, stop here"
            .to_owned(),
        format!("3. delete the folder '{}'\n", run_dir.display()),
    ]
    .iter()
    .filter_map(|step| text.find(step.as_str()))
    .collect();
    assert_eq!(steps.len(), 3, "{text}");
    assert!(steps.is_sorted(), "{text}");
    assert!(early.is_err(), "its disk image is still attached");
    assert_eq!(after, Ok(()), "that was all there was to do");
}

#[test]
fn should_leave_foreign_vms_alone_when_a_link_to_them_is_in_the_runs_folder() {
    // given: the places a contract suite's homes have, as links to the caller's home
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let run_dir = crashed(&world, Some(""));
    let private = |dir: &Path| {
        std::fs::create_dir(dir).expect("mkdir");
        std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("chmod");
    };
    let private_home = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(&world.caller_home, private_home).expect("chmod");
    let foreign = world.root.join("foreign");
    private(&foreign);
    let link = |to: &Path, at: &Path| std::os::unix::fs::symlink(to, at).expect("a link");
    link(&world.caller_home, &foreign.join("home"));
    private(&run_dir.join("ic"));
    private(&run_dir.join("ic/world-0"));
    link(&world.caller_home, &run_dir.join("ic/world-0/home"));
    link(&foreign, &run_dir.join("ic/world-1"));
    let page = Page::of(&env);

    // when
    let code = super::clean_up(&env, None);

    // then: said, and only the links went
    assert_eq!(code, 1);
    let text = page.text();
    let said = "not a folder a run makes; nothing was deleted through it";
    assert_eq!(text.matches(said).count(), 2, "{text}");
    world.assert_clean();
}

#[test]
fn should_touch_nothing_foreign_when_the_record_names_it() {
    // given: a record that names a keychain, a service and a disk image no run makes
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    for name in ["security", "sudo"] {
        let text = format!(
            "#!/bin/sh\necho \"{name} $*\" >> '{}/foreign.log'\n",
            world.root.display()
        );
        script(&world.root.join("bin").join(name), &text);
    }
    env.security = Some(world.root.join("bin/security"));
    env.sudo = Some(world.root.join("bin/sudo"));
    let keychain = world.root.join("login.keychain-db");
    std::fs::write(&keychain, "x").expect("a file");
    let entries = [
        Entry::Keychain {
            path: keychain.display().to_string(),
        },
        Entry::LaunchDaemon {
            label: "dev.mayfly.hw01.0a1b2c3d".to_owned(),
            plist: keychain.display().to_string(),
        },
        Entry::VmJob {
            label: "com.example.somebodys".to_owned(),
        },
        Entry::Volume {
            mount: env
                .volumes
                .join("mayfly-hw01-0a1b2c3d")
                .display()
                .to_string(),
            image: world.root.join("foreign.dmg").display().to_string(),
        },
    ];
    let foreign = world.root.join("foreign.dmg").display().to_string();
    std::fs::write(world.root.join("attached"), foreign).expect("a foreign image, attached");
    let lines = entries.map(|e| serde_json::to_string(&e).expect("a line") + "\n");
    crashed(&world, Some(&lines.concat()));

    // when
    let code = super::clean_up(&env, None);

    // then
    assert_eq!(code, 1);
    assert!(!world.root.join("foreign.log").exists(), "nothing was run");
    let calls = std::fs::read_to_string(world.root.join("calls")).unwrap_or_default();
    assert!(!calls.contains("bootout"), "{calls}");
    assert!(!world.root.join("hdiutil.log").exists(), "nor asked");
    assert!(keychain.exists());
    world.assert_clean();
}

#[test]
fn should_report_the_error_when_cargo_fails_after_many_lines() {
    // given
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    env.cargo = world.root.join("bin/failing-cargo");
    let text = "#!/bin/sh\nfor n in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do\n\
                echo \"   Compiling a-crate-with-quite-a-long-name-number-$n v1.0.0\" >&2; done\n\
                echo 'error: linker `cc` not found' >&2; exit 101\n";
    script(&env.cargo, text);

    // when
    let outcome = execute(&env, &world.only(&[Part::Host]));

    // then
    for id in ["sleep-settings", "journal-commit-cost"] {
        assert_eq!(status(&outcome.report, id).0, "fail", "{id}");
        let said = evidence(&outcome.report, id).to_string();
        assert!(said.contains(": exit 101"), "{said}");
        assert!(said.contains("error: linker `cc` not found"), "{said}");
    }
    world.assert_clean();
}

#[test]
fn should_detach_nothing_more_when_the_image_went_although_hdiutil_refused() {
    // given: a crash with the image attached, and an `hdiutil` that says no and detaches it, after
    // which another disk gets its device
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let run_dir = crashed(&world, None);
    let volume = Entry::Volume {
        mount: env
            .volumes
            .join("mayfly-hw01-0a1b2c3d")
            .display()
            .to_string(),
        image: run_dir.join("volume.sparseimage").display().to_string(),
    };
    let line = serde_json::to_string(&volume).expect("a line") + "\n";
    std::fs::write(run_dir.join("record.jsonl"), line).expect("record");
    let image = run_dir.join("volume.sparseimage");
    std::fs::write(&image, "").expect("an image");
    std::fs::write(world.root.join("attached"), image.display().to_string()).expect("attached");
    for mark in ["no-mount-point", "refuses-and-detaches"] {
        std::fs::write(world.root.join(mark), "").expect("a mark");
    }

    // when
    let code = super::clean_up(&env, None);

    // then
    assert_eq!(code, 0);
    let log = std::fs::read_to_string(world.root.join("hdiutil.log")).expect("a log");
    let calls: Vec<&str> = log.lines().collect();
    assert_eq!(calls, ["info -plist", "detach /dev/disk9", "info -plist"]);
    world.assert_clean();
}

#[test]
fn should_detach_nothing_when_what_is_attached_is_not_known() {
    // given: an answer without the list of images
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let odd = world.root.join("bin/odd-hdiutil");
    let text = format!(
        "#!/bin/sh\necho \"$1\" >> '{}/odd.log'\necho '<plist><dict><key>x</key><true/></dict></plist>'\n",
        world.root.display()
    );
    script(&odd, &text);
    env.hdiutil = Some(odd);
    let run_dir = crashed(&world, None);
    let volume = Entry::Volume {
        mount: env
            .volumes
            .join("mayfly-hw01-0a1b2c3d")
            .display()
            .to_string(),
        image: run_dir.join("volume.sparseimage").display().to_string(),
    };
    let line = serde_json::to_string(&volume).expect("a line") + "\n";
    std::fs::write(run_dir.join("record.jsonl"), line).expect("record");

    // when
    let code = super::clean_up(&env, None);

    // then
    assert_eq!(code, 1);
    let log = std::fs::read_to_string(world.root.join("odd.log")).expect("a log");
    assert_eq!(log, "info\n", "asked once, and nothing detached");
    assert!(run_dir.is_dir(), "the image may be in use");
}

#[test]
fn should_never_say_to_delete_a_folder_when_it_may_not_be_a_runs() {
    // given: folders of the owner's own that are private and called like a run's, or hold more
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let named = world.root.join("tmp/mayfly-hw01-my-notes");
    let holding = world.root.join("tmp/mayfly-hw01-0a1b2c3d-abc123");
    for folder in [&named, &holding] {
        std::fs::create_dir(folder).expect("mkdir");
        std::fs::set_permissions(folder, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("chmod");
        std::fs::write(folder.join("notes.txt"), "x").expect("a note");
    }

    for folder in [&named, &holding] {
        let page = Page::of(&env);

        // when
        let code = super::clean_up(&env, Some(folder));

        // then
        let text = page.text();
        assert_eq!(code, 2);
        assert!(!text.contains("delete"), "{text}");
    }
    assert!(!named.join("lock").exists(), "nothing was made in it");
}

/// The commands `mayfly-adapter-tart` puts a launcher into a guest with, which that crate's own test
/// `should_run_exactly_these_commands_when_the_agent_runs_as_root_or_not` holds it to.
const STEPS: &str = "crates/mayfly-adapter-tart/tests/tart/images/launcher-steps.txt";

#[test]
fn should_run_the_adapters_commands_when_a_launcher_is_put_into_a_guest() {
    let steps = std::fs::read_to_string(crate::repo::root().join(STEPS)).expect("the steps");
    for (agent, sudo) in [(1000, "/usr/bin/sudo -n "), (0, "")] {
        // given
        let world = World::new();
        world.agent.set(agent);
        let env = world.env("", Identity::default(), None);

        // when
        let outcome = execute(&env, &world.only(&[Part::Linux]));

        // then
        assert_eq!(status(&outcome.report, "launcher-verify").0, "pass");
        let expected: Vec<String> = steps
            .lines()
            .filter(|line| !sudo.is_empty() || !line.starts_with("{unless root}"))
            .map(|line| {
                line.replace("{unless root}", sudo)
                    .replace("{sudo}", sudo)
                    .replace("{chown}", "/bin/chown")
                    .replace("{test}", "/usr/bin/test")
                    .replace("{uid}", &agent.to_string())
                    .replace("{gid}", &agent.to_string())
            })
            .collect();
        let captured = world.captured.borrow();
        let ran: Vec<String> = captured
            .invocations
            .iter()
            .filter(|record| record["event"] == "invoke")
            .filter_map(|record| {
                let argv: Vec<&str> = record["argv"]
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                Some(
                    argv.join(" ")
                        .strip_prefix("exec ")?
                        .replace("hw01-0a1b2c3d-launcher ", ""),
                )
            })
            .collect();
        let from = ran
            .windows(expected.len())
            .position(|some| some == expected);
        assert!(from.is_some(), "{expected:#?}\nare not in\n{ran:#?}");
    }
}

#[test]
fn should_build_the_launchers_before_any_download_when_a_part_needs_both() {
    for (parts, pull) in [
        (&[Part::Linux][..], "pull-by-digest"),
        (&[Part::Contracts], "pull-by-digest"),
        (&[Part::Macos], "macos-pull"),
    ] {
        // given
        let world = World::new();
        let env = world.env("", Identity::default(), None);

        // when
        let outcome = execute(&env, &world.only(parts));

        // then
        let ids: Vec<&str> = outcome.report["parts"]
            .as_object()
            .expect("parts")
            .values()
            .flat_map(|part| part["checks"].as_array().expect("checks"))
            .filter_map(|check| check["id"].as_str())
            .collect();
        let at = |id: &str| ids.iter().position(|other| *other == id);
        assert!(
            at("guest-launchers").is_some() && at(pull).is_some(),
            "{ids:?}"
        );
        assert!(at("guest-launchers") < at(pull), "{ids:?}");
    }
}

#[test]
fn should_keep_the_mac_awake_when_a_run_starts() {
    // given
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let page = Page::of(&env);

    // when
    let mut awake = super::stay_awake(&env).expect("it started");
    let ended = awake.0.wait().expect("the script ends");
    let asked = std::fs::read_to_string(world.root.join("awake")).expect("what it was asked");
    let ran = execute(&env, &world.only(&[Part::Host]));
    env.caffeinate = Some(world.root.join("not-there"));
    let without = execute(&env, &world.only(&[Part::Host]));

    // then: until this process ends, whatever becomes of the run
    assert!(ended.success());
    assert_eq!(asked, format!("-i -w {}\n", std::process::id()));
    // 1: every world holds a VM the run did not make
    assert_eq!((ran.code, without.code), (1, 1));
    let said = page.text();
    let times = |words| said.matches(words).count();
    assert_eq!(
        (times("stays awake"), times("may fall asleep")),
        (2, 1),
        "{said}"
    );
}

/// The home `name` a run of the part `homes` or `linux` would have made in the crashed run `run_dir`,
/// there and noted, with the code of those parts.
fn further_home(env: &Env, run_dir: &Path, name: &str) -> PathBuf {
    let pins = super::pins::load(&env.pins).expect("pins");
    let mut session = Session::resume(env, pins, run_dir).expect("a session");
    let home = super::homes::home(&mut session, name).expect("a home");
    super::homes::made(&home).expect("made");
    home
}

fn mode(path: &Path) -> u32 {
    let meta = path.symlink_metadata().expect("it is there");
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o7777
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))
        .expect("chmod");
}

#[test]
fn should_keep_further_homes_in_a_private_folder_when_one_is_made() {
    // given: whatever the umask of this process is
    let world = World::new();
    let env = world.env("", Identity::default(), None);
    let run_dir = crashed(&world, Some(""));

    // when
    let home = further_home(&env, &run_dir, "running");

    // then
    assert_eq!((mode(&run_dir.join("homes")), mode(&home)), (0o700, 0o700));
}

#[test]
fn should_stop_the_vm_in_the_renamed_home_when_ctrl_c_comes_after_the_renaming() {
    // given
    let world = World::new();
    let mut env = world.env("", Identity::default(), Some("second-home-renamed"));
    let stops = world.root.join("stops");
    let case = format!(
        "\"stop \"*) echo \"$TART_HOME $2\" >> '{}' ;;",
        stops.display()
    );
    env.tart = odd_tart(&world, &case);

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux]));

    // then: by the cleanup, since the interrupted check can start nothing more
    assert_eq!(outcome.code, 130);
    let stops = std::fs::read_to_string(stops).expect("a stop");
    let there = |line: &str| line.ends_with("/homes/running-renamed hw01-0a1b2c3d-moved");
    assert!(stops.lines().any(there), "{stops}");
    assert_only_the_swept_foreign_vm(&outcome.leftovers);
    world.assert_clean();
}

#[test]
fn should_stop_the_vm_in_the_renamed_home_when_a_crashed_run_is_cleaned_up() {
    // given: a VM runs there, and nothing in the record says so
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let run_dir = crashed(&world, Some(""));
    further_home(&env, &run_dir, "running-renamed");
    let stopped = world.root.join("stopped");
    let case = format!(
        "\"list \"*/homes/running-renamed) [ -e '{0}' ] && echo '[]' ||\n\
         echo '[{{\"Name\": \"left\", \"Running\": true}}]'; exit 0 ;;\n\
         \"stop \"*/homes/running-renamed) echo \"$2\" > '{0}'; exit 0 ;;",
        stopped.display()
    );
    env.tart = odd_tart(&world, &case);
    let page = Page::of(&env);

    // when
    let code = super::clean_up(&env, None);

    // then
    assert_eq!((code, run_dir.exists()), (0, false), "{}", page.text());
    let stopped = std::fs::read_to_string(stopped).expect("a stop");
    assert_eq!(stopped, "left\n");
}

#[test]
fn should_keep_the_folder_when_the_renamed_home_cannot_be_listed() {
    // given
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let run_dir = crashed(&world, Some(""));
    let home = further_home(&env, &run_dir, "running-renamed");
    let case = "\"list \"*/homes/running-renamed) echo 'it was moved' >&2; exit 3 ;;";
    env.tart = odd_tart(&world, case);
    let page = Page::of(&env);

    // when
    let code = super::clean_up(&env, None);

    // then
    let text = page.text();
    assert_eq!((code, home.is_dir()), (1, true), "{text}");
    assert!(
        text.contains(
            "$RUN/homes/running-renamed could not be listed (tart list: exit 3: it was moved)"
        ),
        "{text}"
    );
    let command = format!("TART_HOME='{}' tart list", home.display());
    assert!(text.contains(&command), "{text}");
}

#[test]
fn should_keep_the_folder_when_its_further_homes_are_not_private() {
    // given: the folder of the homes open to others, or one that a VM ran in; and the first in a run
    // that has lost its record
    for (open, record) in [
        ("homes", Some("")),
        ("homes/running", Some("")),
        ("homes", None),
    ] {
        let world = World::new();
        let env = world.env("", Identity::default(), None);
        let run_dir = crashed(&world, Some(""));
        further_home(&env, &run_dir, "running");
        if record.is_none() {
            std::fs::remove_file(run_dir.join("record.jsonl")).expect("a lost record");
        }
        let open = run_dir.join(open);
        chmod(&open, 0o755);
        let page = Page::of(&env);

        // when
        let code = super::clean_up(&env, None);
        let kept = run_dir.join("homes/running").is_dir();
        chmod(&open, 0o700);
        let again = super::clean_up(&env, None);

        // then: said with the way out, which works
        let text = page.text();
        assert_eq!((code == 0, kept), (false, true), "{text}");
        assert!(text.contains("may still run in a further home"), "{text}");
        let fix = format!("chmod 700 '{}'", open.display());
        assert!(text.contains(&fix), "{text}");
        assert!(text.contains("--cleanup"), "{text}");
        assert_eq!(again == 0, record.is_some(), "{text}");
        assert_eq!(run_dir.exists(), record.is_none(), "{text}");
    }
}

#[test]
fn should_not_pass_when_the_guest_answered_at_the_first_try() {
    // given
    let world = World::new();
    let env = world.env("", Identity::default(), None);

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux]));

    // then: the times are there all the same
    let (state, why) = status(&outcome.report, "agent-not-up");
    assert_eq!(state, "not_run");
    assert_eq!(why, "the guest answered at the first try");
    let said = &evidence(&outcome.report, "agent-not-up")[0];
    assert_eq!(said["refusals"], serde_json::json!([]), "{said}");
    assert!(said["answered_after_ms"].is_u64(), "{said}");
    assert_eq!(status(&outcome.report, "exec-missing-program").0, "pass");
    world.assert_clean();
}

#[test]
fn should_fail_when_the_guest_is_gone_after_a_missing_program() {
    // given: from the question about the program on, once, nothing is answered
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let gone = world.root.join("gone");
    let case = format!(
        "\"exec \"*) case \"$2 $4\" in\n\
         'hw01-0a1b2c3d-launcher version') : > '{0}'; echo 'no VM' >&2; exit 1 ;; esac\n\
         [ ! -e '{0}' ] || {{ rm '{0}'; echo 'no VM' >&2; exit 1; }} ;;",
        gone.display()
    );
    env.tart = odd_tart(&world, &case);

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux]));

    // then
    assert_eq!(status(&outcome.report, "exec-missing-program").0, "fail");
    let said = evidence(&outcome.report, "exec-missing-program");
    assert_eq!(said[1]["then_the_guest_said"]["answered"], "exit 1: no VM");
    world.assert_clean();
}

#[test]
fn should_fail_the_measurement_when_a_number_is_missing() {
    // given: `top` fails, or the guests' load cannot be read
    for no_top in [true, false] {
        let world = World::new();
        let mut env = world.env("", Identity::default(), None);
        if no_top {
            script(
                &world.root.join("bin/top"),
                "#!/bin/sh\necho 'no samples' >&2\nexit 1\n",
            );
        } else {
            let case = "\"exec \"*) [ \"$3\" != /bin/cat ] || exit 1 ;;";
            env.tart = odd_tart(&world, case);
        }

        // when
        let outcome = execute(&env, &world.only(&[Part::Linux]));

        // then: with the numbers that were there
        assert_eq!(status(&outcome.report, "status-cost").0, "fail");
        let row = &evidence(&outcome.report, "status-cost")[1];
        assert!(row["median_ms"].is_u64(), "{row}");
        let (mac, guests) = (&row["mac"], &row["guests_busy_per_mille"]);
        if no_top {
            assert_eq!(mac["answered"], "exit 1: no samples", "{row}");
            assert_eq!(*guests, serde_json::json!([100, 100]), "{row}");
        } else {
            assert!(mac.as_str().is_some_and(|mac| mac.starts_with("CPU usage")));
            assert_eq!(*guests, serde_json::json!([null, null]), "{row}");
        }
        world.assert_clean();
    }
}

/// Runs `more` too at every step, with the run's home.
fn at_steps(env: &mut Env, more: impl Fn(&str, &Path) + 'static) {
    let before = env.hooks.on_step.take().expect("a hook");
    env.hooks.on_step = Some(Box::new(move |step, home| {
        more(step, home);
        before(step, home);
    }));
}

/// The shell `case` in which a pull makes the cache entry real Tart makes: a folder named by the
/// manifest the run's registry served, marked as pulled by its `own` digest or not, and a link to it
/// for another digest that was asked for; only the link where `$0.dangling` is there.
const CACHING: &str = r#""pull "*) at="$TART_HOME/cache/OCIs/${2%@*}" asked=${2#*@}
  served="${TART_HOME%/home}/registry/manifests/mayfly-contract/$asked"
  [ -e "$served" ] && sum=$(sha256sum < "$served") && real="sha256:${sum%% *}" || real=$asked
  mkdir -p "$at"
  if [ ! -e "$at/$real" ] && { [ "$real" = "$asked" ] || [ ! -e "$0.dangling" ]; }; then
    mkdir "$at/$real" && echo '{"macAddress":"x","ecid":"e"}' > "$at/$real/config.json" &&
    echo x > "$at/$real/nvram.bin" && echo x > "$at/$real/disk.img"
  fi
  if [ "$real" = "$asked" ]; then : > "$at/$real/own"; else ln -s "$at/$real" "$at/$asked"; fi ;;"#;

#[test]
fn should_not_pass_when_nothing_was_seen_to_change() {
    // given: the MAC before cannot be read; a VM with the memory that is asked for first, which Tart
    // does not change
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let blind = world.root.join("blind");
    let case = format!(
        "\"get \"*) [ ! -e '{0}' ] || {{ rm '{0}'; exit 3; }} ;;\n\
         \"set \"*) [ \"$3\" != --memory ] || exit 0 ;;",
        blind.display()
    );
    env.tart = odd_tart(&world, &case);
    at_steps(&mut env, move |step, home| {
        if step == "set-random-mac" {
            std::fs::write(&blind, "").expect("a mark");
        }
        if step == "set-memory" {
            let args = ["set", "hw01-0a1b2c3d-linux", "--memory", "2048"];
            assert!(tart_in(home, &args).status.success());
        }
    });

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux]));

    // then
    let report = &outcome.report;
    assert_eq!(status(report, "set-random-mac").0, "fail");
    let mac = &evidence(report, "set-random-mac")[0];
    assert_eq!(mac["read_back_is_a_mac"], true, "{mac}");
    assert_eq!(mac["changed"], Value::Null, "{mac}");
    assert_eq!(status(report, "set-memory").0, "fail");
    let memory = &evidence(report, "set-memory")[0];
    assert_eq!(memory["set"], "exit 0", "{memory}");
    assert_eq!(memory["memory_before"], 2048, "{memory}");
    assert_eq!(memory["memory_wanted"], 3072, "{memory}");
    world.assert_clean();
}

#[test]
fn should_see_the_order_of_the_names_when_vms_are_listed() {
    // given: a `tart list` that lists the VMs as they were made
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let vm = |name: &str, source: &str| format!(r#"{{"Name":"{name}","Source":"{source}"}}"#);
    let listed = [
        vm("hw01-0a1b2c3d-linux", "local"),
        vm("hw01-0a1b2c3d-another", "local"),
        vm("registry.example/linux", "OCI"),
    ];
    let case = format!(
        "\"list \"*) [ \"$*\" != 'list --format json' ] || {{ echo '[{}]'; exit 0; }} ;;",
        listed.join(",")
    );
    let ordered = execute(&env, &world.only(&[Part::Linux]));
    env.tart = odd_tart(&world, &case);

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux]));

    // then
    let why = evidence(&ordered.report, "list-get-json");
    assert_eq!(status(&ordered.report, "list-get-json").0, "pass", "{why}");
    assert_eq!(why[0]["sorted_by_name_per_source"], true, "{why}");
    assert_eq!(status(&outcome.report, "list-get-json").0, "fail");
    let said = &evidence(&outcome.report, "list-get-json")[0];
    assert_eq!(said["sorted_by_name_per_source"], false, "{said}");
    world.assert_clean();
}

#[test]
fn should_not_pass_when_the_registry_was_not_seen_to_be_asked() {
    // given: pulls that work and that the registry's log does not hold, and that make a link to
    // nothing; then pulls that fail before Tart was given a manifest
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let refuse = world.root.join("refuse");
    let case = format!(
        "\"pull \"*) if [ -e '{}' ]; then echo 'connection refused' >&2; exit 1; fi ;;",
        refuse.display()
    );
    let caching = odd_tart(&world, CACHING);
    let below = world.root.join("bin/caching-tart");
    std::fs::rename(caching, &below).expect("moved");
    std::fs::write(world.root.join("bin/caching-tart.dangling"), "").expect("a mark");
    let odd = world.root.join("bin/odd-tart");
    let text = format!(
        "#!/bin/sh\ncase \"$1 $TART_HOME\" in {case}\n\"delete \"*) at=\"$TART_HOME/cache/OCIs/${{2%@*}}/${{2#*@}}\"\n\
         [ ! -L \"$at\" ] || rm \"$at\" ;; esac\nexec '{}' \"$@\"\n",
        below.display()
    );
    script(&odd, &text);
    env.tart = odd;
    at_steps(&mut env, move |step, _| {
        if step == "pull-refusals" {
            std::fs::write(&refuse, "").expect("a mark");
        }
    });

    // when
    let outcome = execute(&env, &world.only(&[Part::Linux]));

    // then
    let report = &outcome.report;
    let offline = &evidence(report, "clone-offline")[0];
    assert_eq!(offline["clone"], "exit 0", "{offline}");
    assert_eq!(offline["cache_files_change_times_unchanged"], true);
    assert_eq!(offline["registry_saw_the_pull"], false, "{offline}");
    assert_eq!(status(report, "clone-offline").0, "fail");
    let link = &evidence(report, "pull-link-form")[0];
    for seen in ["is_link", "names_the_served_manifest", "link_removed"] {
        assert_eq!(link[seen], true, "{link}");
    }
    assert_eq!(link["linked_entry_was_there"], false, "{link}");
    assert_eq!(status(report, "pull-link-form").0, "fail");
    let refused = &evidence(report, "pull-refusals")[0];
    assert_eq!(refused["layers_out_of_order"], "exit 1: connection refused");
    assert_eq!(refused["registry_gave_it"], false, "{refused}");
    assert_eq!(status(report, "pull-refusals").0, "fail");
    assert_eq!(status(report, "two-pulls-at-once").0, "fail");
    world.assert_clean();
}

/// Beside [`CACHING`], what `tart delete` does with a cache entry: deleted by its own digest it goes,
/// but nothing does where `$0.stuck` is there; a link goes, and with it the entry it led to, unless
/// that was pulled by its own digest.
const COLLECTING: &str = r#""delete "*) case "$2" in *@*) ;; *) exec "${0%/*}/tart" "$@" ;; esac
  all="$TART_HOME/cache/OCIs" at="$TART_HOME/cache/OCIs/${2%@*}/${2#*@}"
  if [ -L "$at" ]; then
    to=$(readlink "$at"); rm "$at"; [ -e "$to/own" ] || rm -r "$to"
  elif [ -d "$at" ] && [ ! -e "$0.stuck" ]; then rm -r "$at"; fi
  # the fake forgets the image, and does not find the entry it would delete
  mv "$all" "$all.kept"; "${0%/*}/tart" "$@"; code=$?; rm -rf "$all"; mv "$all.kept" "$all"
  exit $code ;;"#;

#[test]
fn should_pass_the_link_check_when_only_the_link_brought_the_entry_in() {
    for stuck in [false, true] {
        // given: a Tart that keeps what was pulled by its own digest, and one that also does not
        // delete it when it is told to
        let world = World::new();
        let mut env = world.env("", Identity::default(), None);
        env.tart = odd_tart(&world, &format!("{CACHING}\n{COLLECTING}"));
        if stuck {
            std::fs::write(world.root.join("bin/odd-tart.stuck"), "").expect("a mark");
        }

        // when
        let outcome = execute(&env, &world.only(&[Part::Linux]));

        // then
        let said = &evidence(&outcome.report, "pull-link-form")[0];
        let expected = if stuck { "fail" } else { "pass" };
        assert_eq!(
            status(&outcome.report, "pull-link-form").0,
            expected,
            "{said:#}"
        );
        assert_eq!(said["absent_before"], !stuck, "{said:#}");
        assert_eq!(said["linked_entry_removed"], !stuck, "{said:#}");
        world.assert_clean();
    }
}

#[test]
fn should_not_pass_when_the_new_serial_cannot_be_read() {
    // given: a VM whose configuration has no `ecid` any more after `--random-serial`
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    let below = world.root.join("bin/tart");
    let case = format!(
        "{CACHING}\n\"set \"*) if [ \"$3\" = --random-serial ]; then '{}' \"$@\" || exit; \n\
         at=\"$TART_HOME/vms/$2/config.json\"; sed 's/\"ecid\"/\"other\"/' \"$at\" > \"$at.new\" &&\n\
         mv \"$at.new\" \"$at\"; exit; fi ;;",
        below.display()
    );
    env.tart = odd_tart(&world, &case);

    // when
    let outcome = execute(&env, &world.only(&[Part::Macos]));

    // then
    let said = &evidence(&outcome.report, "macos-random-serial")[0];
    assert_eq!(said["set"], "exit 0", "{said}");
    assert_eq!(said["booted"], Value::Null, "{said}");
    assert_eq!(said["mac_kept_across_boot"], true, "{said}");
    assert_eq!(said["ecid_changed"], Value::Null, "{said}");
    assert_eq!(status(&outcome.report, "macos-random-serial").0, "fail");
    world.assert_clean();
}

#[test]
fn should_fail_a_contract_when_its_suite_ran_no_test() {
    for (ran, expected) in [(true, "pass"), (false, "fail")] {
        // given: a suite that ends well either way
        let world = World::new();
        let env = world.env("", Identity::default(), None);
        if !ran {
            std::fs::write(world.root.join("no-tests"), "").expect("a mark");
        }

        // when
        let outcome = execute(&env, &world.only(&[Part::Contracts]));

        // then
        let said = &evidence(&outcome.report, "vm-provider-contract")[0];
        assert_eq!(said["result"], "exit 0", "{said}");
        assert_eq!(said["tests_run"].as_u64(), ran.then_some(1), "{said}");
        assert_eq!(status(&outcome.report, "vm-provider-contract").0, expected);
        world.assert_clean();
    }
}

#[test]
fn should_not_say_that_a_pull_makes_no_vms_when_the_image_was_kept() {
    // given: a home with the kept image and without a VM's folder
    let world = World::new();
    let mut env = world.env("", Identity::default(), None);
    env.hooks.on_home = None;
    let keep = Options {
        keep_downloads: true,
        ..world.only(&[Part::Linux])
    };
    let first = execute(&env, &keep);
    let home = world.run_dirs()[0].join("home");
    std::fs::remove_dir_all(home.join("vms")).expect("no VM is there");
    let mut env = world.env("", Identity::default(), Some("cache-layout"));
    env.hooks.on_home = None;

    // when
    let second = execute(&env, &world.only(&[Part::Linux]));

    // then
    let id = "pull-makes-no-vms";
    assert_eq!(status(&first.report, id).0, "pass");
    let (state, why) = status(&second.report, id);
    assert_eq!(state, "not_run");
    assert!(why.contains("was there already"), "{why}");
    let _cleaned = super::clean_up(&env, None);
    world.assert_clean();
}

mod service;
