//! The checks of `hw01`, in the order they run. Each confirms an assumption a task made about
//! real Tart, the Keychain or launchd (`doc/tasks.md`, HW-01): it passes, fails with bounded
//! evidence, or is `not_run` with its reason (a missing prerequisite, a flag not given, a pin not
//! filled in, an interruption). Evidence is exit codes, booleans, JSON shapes and Tart's wording;
//! never a value the redactor would have to hide if it can be avoided.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::child::{Call, Finished, last_lines};
use crate::test::HARDWARE;

use super::launcher::{self, LAUNCHER, Launchers};
use super::parts::Part;
use super::registry::{self, Asked, Registry};
use super::report::{CheckResult, shape};
use super::session::{
    BOOT, CLONE, Entry, KEYCHAIN, PRIVILEGED_PREFIX, SHORT, Session, TRANSFER, daemon,
    is_missing_vm, json,
};
use super::{homes, host, jobs, service};

/// The Tart release this checkout supports (TART-01).
pub(super) const TART_VERSION: &str = "2.41.1";

/// The IC cases of the `ImageStore` contract.
pub const IC_CASES: [&str; 18] = [
    "IC-01", "IC-02", "IC-03", "IC-04", "IC-05", "IC-06", "IC-07", "IC-08", "IC-09", "IC-10",
    "IC-11", "IC-12", "IC-13", "IC-14", "IC-15", "IC-16", "IC-17", "IC-18",
];

/// The repository the contract image is pushed to on the loopback registry.
const CONTRACT_REPOSITORY: &str = "mayfly-contract";

/// How long a contract suite run through cargo may take, its first build included. With the macOS
/// image each case of the `ImageStore` contract unpacks 25 GB into a home of its own.
pub const SUITE: Duration = Duration::from_secs(8 * 3600);

/// How long a command may take that may ask the person at the Mac: `sudo`, a Keychain dialog.
const ASKED: Duration = Duration::from_secs(300);

/// How long a suite has to end after it was asked to: nextest gives its test 10 s before it kills it.
const GRACE: Duration = Duration::from_secs(30);

/// What the session knows of the Linux base after the Tart checks.
#[derive(Debug, Clone)]
struct Pulled {
    reference: String,
    digest: String,
    repository: String,
}

/// The contract image on the loopback registry.
#[derive(Debug, Clone)]
struct ContractImage {
    /// `127.0.0.1:<port>/mayfly-contract`.
    repository: String,
    digest: String,
    manifest: Vec<u8>,
}

pub(super) fn text(s: impl Into<String>) -> Value {
    Value::String(s.into())
}

/// An answer nobody expected, in its own words.
pub(super) fn unexpected(done: &Finished) -> Value {
    json!({"answered": done.summary(), "printed": done.out()})
}

/// What a call said, unless it was the `expected` answer: then nothing.
fn said(call: &Result<Finished, String>, expected: bool) -> Value {
    match call {
        _ if expected => Value::Null,
        Ok(done) => unexpected(done),
        Err(why) => text(why.clone()),
    }
}

pub(super) fn check(
    s: &mut Session<'_>,
    id: &str,
    task: &'static str,
    f: impl FnOnce(&mut Session<'_>) -> CheckResult,
) {
    if s.interrupted() {
        s.results
            .push(CheckResult::not_run(id, task, &s.stopped_by()));
        return;
    }
    s.step(id);
    let result = f(s);
    s.results.push(result);
    s.save();
}

pub(super) fn after<T>(
    s: &mut Session<'_>,
    prerequisite: &Result<T, String>,
    id: &str,
    task: &'static str,
    f: impl FnOnce(&mut Session<'_>, &T) -> CheckResult,
) {
    match prerequisite {
        Ok(value) => check(s, id, task, |s| f(s, value)),
        Err(reason) => s.results.push(CheckResult::not_run(id, task, reason)),
    }
}

fn cache_entry(home: &Path, repository: &str, digest: &str) -> PathBuf {
    let mut path = home.join("cache").join("OCIs");
    for part in repository.split('/') {
        path.push(part);
    }
    path.push(digest);
    path
}

/// Change times of a VM directory's or cache entry's files (the link followed).
fn change_times(dir: &Path) -> BTreeMap<String, (i64, i64)> {
    ["config.json", "nvram.bin", "disk.img", "manifest.json"]
        .iter()
        .filter_map(|name| {
            fs::metadata(dir.join(name))
                .ok()
                .map(|m| ((*name).to_owned(), (m.ctime(), m.ctime_nsec())))
        })
        .collect()
}

/// Every cache entry under `cache/OCIs`, by path relative to it.
fn cache_entries(home: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("sha256:") {
                out.insert(
                    path.strip_prefix(root)
                        .unwrap_or(&path)
                        .display()
                        .to_string(),
                );
            } else if entry.file_type().is_ok_and(|t| t.is_dir()) {
                walk(root, &path, out);
            }
        }
    }
    let root = home.join("cache").join("OCIs");
    let mut out = BTreeSet::new();
    walk(&root, &root, &mut out);
    out
}

/// The run lock's holder on `vms/<vm>/config.json`, by `fcntl(F_GETLK)` (ADR 0082).
fn lock_holder(home: &Path, vm: &str) -> Result<Option<u32>, String> {
    use rustix::fs::{Mode, OFlags};
    use rustix::process::{Flock, FlockType, fcntl_getlk};
    let path = home.join("vms").join(vm).join("config.json");
    let fd = rustix::fs::open(&path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
        .map_err(|e| format!("open config.json: {e}"))?;
    let held = fcntl_getlk(&fd, &Flock::from(FlockType::WriteLock))
        .map_err(|e| format!("F_GETLK: {e}"))?;
    Ok(held
        .and_then(|lock| lock.pid)
        .and_then(|pid| u32::try_from(pid.as_raw_nonzero().get()).ok()))
}

fn is_mac(text: &str) -> bool {
    text.len() == 17
        && text.bytes().enumerate().all(|(i, b)| {
            if i % 3 == 2 {
                b == b':'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub(super) fn nonce() -> String {
    let mut bytes = [0u8; 16];
    let random = fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
    if random.is_err() {
        let seed = format!("{:?}{}", Instant::now(), std::process::id());
        bytes.copy_from_slice(&registry::digest(seed.as_bytes()).as_bytes()[7..23]);
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What more than one part needs, made by the first of them.
#[derive(Default)]
struct Shared {
    pulled: Option<Result<Pulled, String>>,
    contract: Option<Result<ContractImage, String>>,
    launchers: Option<Result<Launchers, String>>,
    base: Option<Result<String, String>>,
    macos: Option<Result<String, String>>,
}

impl Shared {
    fn pulled(&mut self, s: &mut Session<'_>) -> Result<Pulled, String> {
        self.pulled.get_or_insert_with(|| pull_linux(s)).clone()
    }

    fn contract(&mut self, s: &mut Session<'_>) -> Result<ContractImage, String> {
        let pulled = self.pulled(s);
        self.contract
            .get_or_insert_with(|| contract_image(s, &pulled))
            .clone()
    }

    fn launchers(&mut self, s: &mut Session<'_>) -> Result<Launchers, String> {
        self.launchers
            .get_or_insert_with(|| guest_launchers(s))
            .clone()
    }
}

/// Runs the checks of `parts`, in order. A part that an interruption kept from starting leaves what
/// the report holds of it. The launchers are built before an image is downloaded, so that a failed
/// build does not cost a download. Pinned by
/// `hw01::tests::should_build_the_launchers_before_any_download_when_a_part_needs_both`.
pub fn all(s: &mut Session<'_>, parts: &[Part], service_user: Option<&str>) {
    let mut shared = Shared::default();
    for part in parts {
        if s.interrupted() {
            return;
        }
        if *part == Part::Service {
            s.say(&service::undo(s.env, service_user.is_some()));
        }
        s.begin(*part);
        match part {
            Part::Host => host::checks(s),
            Part::Homes => homes::checks(s),
            Part::Linux => {
                let launchers = shared.launchers(s);
                let pulled = shared.pulled(s);
                shared.base = Some(tart_basics(s, &pulled));
                let guest = launcher_verify(s, &pulled, &launchers);
                let installed = install_runner_linux(s, &guest);
                // the script takes the place of a runner; without one the launcher is enough
                jobs::linux(s, &installed.or(guest));
                homes::running(s, &pulled.map(|p| p.reference));
                let contract = shared.contract(s);
                registry_checks(s, &contract);
                if let Ok(c) = &contract {
                    let reference = format!("{}@{}", c.repository, c.digest);
                    let entry = cache_entry(&s.home, &c.repository, &c.digest);
                    jobs::two_pulls(s, &reference, &entry, &c.manifest);
                }
            }
            Part::Contracts => {
                let launchers = shared.launchers(s);
                let pulled = shared.pulled(s);
                vm_provider_contract(s, &pulled);
                let contract = shared.contract(s);
                // IC-14 wants a macOS base beside the Linux one
                let macos = if parts.contains(&Part::Macos) {
                    let pulled = pull_macos(s);
                    shared.macos = Some(pulled.clone());
                    macos_contract_image(s, &pulled, &contract).ok()
                } else {
                    None
                };
                image_store_contract(s, &contract, macos.as_ref(), &pulled, &launchers);
            }
            Part::Keychain => keychain(s),
            Part::Macos => {
                let launchers = shared.launchers(s);
                let pulled = shared.macos.take().unwrap_or_else(|| pull_macos(s));
                macos_checks(s, &pulled, &launchers);
            }
            Part::Service => {
                let launchers = shared.launchers(s);
                service::checks(s, &launchers);
                let pulled = shared.pulled(s);
                let base = shared.base.take().unwrap_or_else(|| {
                    let base = s.vm("linux");
                    pulled.and_then(|p| s.clone_vm(&p.reference, &base, &[]).map(|_| base))
                });
                service::vm_outlives_its_job(s, &base);
                service_mode(s, service_user, &base);
            }
        }
    }
}

fn pull_linux(s: &mut Session<'_>) -> Result<Pulled, String> {
    let image = s.pins.linux.clone();
    let pulled = Pulled {
        reference: image.reference(),
        digest: image.digest.clone(),
        repository: image.repository.clone(),
    };
    let mut outcome = Err("the run was interrupted before the pull".to_owned());
    // before the look at `vms`, since `tart list` is the first call in a new home
    let kept = s.images().contains(&pulled.reference)
        || cache_entry(&s.home, &pulled.repository, &pulled.digest)
            .symlink_metadata()
            .is_ok();
    let vms = s.home.join("vms");
    let without = !vms.exists();
    check(s, "pull-by-digest", "DP-07", |s| {
        let done = match s.pull(&pulled.reference, false) {
            Ok(done) => done,
            Err(e) => {
                outcome = Err(e.clone());
                return CheckResult::fail("pull-by-digest", "DP-07", vec![text(e)]);
            }
        };
        let listed = s.tart(&["list", "--source", "oci", "--format", "json"], SHORT);
        let entries = listed.as_ref().ok().and_then(json).unwrap_or(Value::Null);
        let names: Vec<String> = entries
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["Name"].as_str().map(str::to_owned))
            .filter(|n| n.starts_with(&pulled.repository))
            .collect();
        let held = done.ok() && names.contains(&pulled.reference);
        outcome = if done.ok() {
            Ok(pulled.clone())
        } else {
            Err(format!(
                "the Linux image was not pulled: {}",
                done.summary()
            ))
        };
        CheckResult::verdict(
            "pull-by-digest",
            "DP-07",
            held,
            vec![
                text(done.summary()),
                json!({"oci_names_for_the_repository": names}),
                json!({"oci_entry_shape": entries.get(0).map(shape)}),
                json!({"list_said": said(&listed, entries.is_array())}),
            ],
        )
    });
    if without && !kept && outcome.is_ok() {
        check(s, "pull-makes-no-vms", "OPS-01C", |_| {
            let made = vms.exists();
            let evidence = vec![json!({"vms_after_the_pull": made})];
            CheckResult::verdict("pull-makes-no-vms", "OPS-01C", !made, evidence)
        });
    } else {
        let why = match &outcome {
            Err(why) => why.as_str(),
            Ok(_) if kept => "the image was there already, so nothing was pulled",
            Ok(_) => "the home held VMs before the pull",
        };
        let result = CheckResult::not_run("pull-makes-no-vms", "OPS-01C", why);
        s.results.push(result);
    }
    if outcome.is_ok() {
        after(s, &outcome, "cache-layout", "DP-07", |s, p| {
            cache_layout(s, p)
        });
    } else {
        s.results.push(CheckResult::not_run(
            "cache-layout",
            "DP-07",
            "the Linux image was not pulled",
        ));
    }
    outcome
}

fn cache_layout(s: &mut Session<'_>, p: &Pulled) -> CheckResult {
    let entry = cache_entry(&s.home, &p.repository, &p.digest);
    let meta = fs::symlink_metadata(&entry);
    let (kind, link) = match &meta {
        Ok(m) if m.file_type().is_symlink() => {
            let target = fs::read_link(&entry)
                .map(|t| t.display().to_string())
                .unwrap_or_default();
            (
                "link",
                Some(
                    json!({"absolute": target.starts_with('/'), "target_last": Path::new(&target).file_name().map(|n| n.to_string_lossy().into_owned())}),
                ),
            )
        }
        Ok(m) if m.is_dir() => ("directory", None),
        Ok(_) => ("other", None),
        Err(_) => ("absent", None),
    };
    let files: BTreeMap<&str, bool> = ["config.json", "nvram.bin", "disk.img", "manifest.json"]
        .iter()
        .map(|f| (*f, entry.join(f).is_file()))
        .collect();
    let manifest_digest = fs::read(entry.join("manifest.json"))
        .ok()
        .map(|b| registry::digest(&b));
    let content = s.home.join("cache").join("content").is_dir();
    let held = matches!(kind, "directory" | "link")
        && files.values().take(3).all(|f| *f)
        && files.get("disk.img").copied().unwrap_or(false);
    CheckResult::verdict(
        "cache-layout",
        "DP-07",
        held,
        vec![json!({
            "entry": format!("cache/OCIs/{}/{}", p.repository, p.digest),
            "kind": kind,
            "link": link,
            "files": files,
            "manifest_json_hashes_to_the_digest": manifest_digest.as_deref() == Some(p.digest.as_str()),
            "cache_content_dir": content,
        })],
    )
}

/// The Tart CLI checks on a clone of the Linux image; returns the base's name.
fn tart_basics(s: &mut Session<'_>, pulled: &Result<Pulled, String>) -> Result<String, String> {
    let base = s.vm("linux");
    let mut cloned: Result<String, String> = Err("the Linux image was not pulled".to_owned());
    after(s, pulled, "clone-from-digest", "DP-07", |s, p| {
        let entry = cache_entry(&s.home, &p.repository, &p.digest);
        let before = change_times(&entry);
        let done = s.clone_vm(&p.reference, &base, &[]);
        let after = change_times(&entry);
        cloned = done.as_ref().map(|_| base.clone()).map_err(Clone::clone);
        CheckResult::verdict(
            "clone-from-digest",
            "DP-07",
            done.is_ok() && !before.is_empty() && before == after,
            vec![json!({
                "clone": done.as_ref().map(Finished::summary).unwrap_or_else(Clone::clone),
                "cache_files_change_times_unchanged": before == after,
                "cache_files_seen": before.keys().collect::<Vec<_>>(),
            })],
        )
    });
    after(
        s,
        &cloned,
        "get-keeps-change-times",
        "TART-01",
        |s, base| {
            let dir = s.home.join("vms").join(base);
            let before = change_times(&dir);
            let got = s.tart(&["get", base, "--format", "json"], SHORT);
            let after = change_times(&dir);
            CheckResult::verdict(
                "get-keeps-change-times",
                "TART-01",
                got.as_ref().is_ok_and(Finished::ok) && !before.is_empty() && before == after,
                vec![
                    json!({"files": before.keys().collect::<Vec<_>>(), "unchanged": before == after}),
                ],
            )
        },
    );
    after(s, &cloned, "list-get-json", "TART-01", |s, base| {
        list_get_json(s, base)
    });
    after(s, &cloned, "clone-onto-existing", "TART-01", |s, base| {
        let source = s.pins.linux.reference();
        match s.tart(&["clone", &source, base], CLONE) {
            Ok(done) => CheckResult::verdict(
                "clone-onto-existing",
                "TART-01",
                done.code == Some(64),
                vec![text(done.summary())],
            ),
            Err(e) => CheckResult::fail("clone-onto-existing", "TART-01", vec![text(e)]),
        }
    });
    after(s, &cloned, "set-random-mac", "DEC-01", |s, base| {
        let before = s.inspect(base).ok().flatten().map(|(mac, _)| mac);
        match s.random_mac(base) {
            Ok(after) => {
                let changed = before.map(|before| before != after);
                let evidence = json!({"read_back_is_a_mac": is_mac(&after), "changed": changed});
                let held = is_mac(&after) && changed == Some(true);
                CheckResult::verdict("set-random-mac", "DEC-01", held, vec![evidence])
            }
            Err(e) => CheckResult::fail("set-random-mac", "DEC-01", vec![text(e)]),
        }
    });
    after(s, &cloned, "set-memory", "DP-04", |s, base| {
        let ask = |s: &Session<'_>| {
            let got = s.tart(&["get", base, "--format", "json"], SHORT);
            let memory = got.as_ref().ok().and_then(json);
            (memory.and_then(|v| v["Memory"].as_u64()), got)
        };
        let (before, _) = ask(s);
        // another than it has, so that the change is seen
        let wanted: u64 = if before == Some(2048) { 3072 } else { 2048 };
        let set = s.tart(&["set", base, "--memory", &wanted.to_string()], SHORT);
        let (after, got) = ask(s);
        let read = after == Some(wanted);
        CheckResult::verdict(
            "set-memory",
            "DP-04",
            set.as_ref().is_ok_and(Finished::ok) && before.is_some() && read,
            vec![json!({
                "set": set.map(|d| d.summary()).unwrap_or_else(|e| e),
                "memory_before": before,
                "memory_wanted": wanted,
                "memory_after": after,
                "get_said": said(&got, read),
            })],
        )
    });
    check(s, "missing-vm-errors", "TART-01", |s| {
        let absent = s.vm("absent");
        let mut evidence = Vec::new();
        let mut held = true;
        // `get` with the adapter's own argv (`TartCli::get`) and read exactly as the adapter
        // reads a missing VM (DP-10, `parse::is_missing_vm`): exit 2 and this one line, the raw
        // stderr with exactly one trailing line break stripped; `stop` and `delete` by their
        // stable part only
        for verb in ["get", "stop", "delete"] {
            let argv: Vec<&str> = if verb == "get" {
                vec!["get", &absent, "--format", "json"]
            } else {
                vec![verb, &absent]
            };
            let done = s.tart(&argv, SHORT);
            let ok = done.as_ref().is_ok_and(|d| {
                if verb == "get" {
                    is_missing_vm(d, &absent)
                } else {
                    d.code == Some(2) && d.err().contains("does not exist")
                }
            });
            held &= ok;
            evidence.push(json!({verb: done.map(|d| d.summary()).unwrap_or_else(|e| e)}));
        }
        CheckResult::verdict("missing-vm-errors", "TART-01", held, evidence)
    });
    let mut booted: Result<String, String> = Err("the Linux base was not cloned".to_owned());
    after(s, &cloned, "run-lock-holder", "DEC-01", |s, base| {
        let pid = match s.boot(base) {
            Ok(pid) => pid,
            Err(e) => {
                booted = Err(format!("the Linux base did not boot: {e}"));
                return CheckResult::fail("run-lock-holder", "DEC-01", vec![text(e)]);
            }
        };
        booted = Ok(base.clone());
        let holder = lock_holder(&s.home, base);
        CheckResult::verdict(
            "run-lock-holder",
            "DEC-01",
            holder.as_ref().is_ok_and(|h| *h == Some(pid)),
            vec![json!({
                "holder_is_the_tart_run_child": holder.as_ref().is_ok_and(|h| *h == Some(pid)),
                "lock_held": holder.as_ref().map(Option::is_some).unwrap_or(false),
                "error": holder.err(),
            })],
        )
    });
    after(s, &booted, "get-running", "TART-01", |s, base| {
        let got = s.tart(&["get", base, "--format", "json"], SHORT);
        let info = got.as_ref().ok().and_then(json).unwrap_or(Value::Null);
        CheckResult::verdict(
            "get-running",
            "TART-01",
            info["Running"] == json!(true),
            vec![json!({
                "shape": shape(&info),
                "disk": info.get("Disk").map(shape),
                "get_said": said(&got, info["Running"] == json!(true)),
            })],
        )
    });
    after(s, &booted, "exec-guest", "DEC-01", |s, base| {
        if let Err(e) = s.wait_guest(base) {
            return CheckResult::fail("exec-guest", "DEC-01", vec![text(e)]);
        }
        let uname = s.tart(&["exec", base, "uname", "-s"], SHORT);
        let failing = s.tart(&["exec", base, "false"], SHORT);
        let named = uname.as_ref().is_ok_and(|d| d.ok() && d.out() == "Linux");
        let passed_through = failing.as_ref().is_ok_and(|d| d.code == Some(1));
        let uname_said = said(&uname, named);
        CheckResult::verdict(
            "exec-guest",
            "DEC-01",
            named && passed_through,
            vec![json!({
                "uname": uname.map(|d| d.out()).unwrap_or_else(|e| e),
                "uname_said": uname_said,
                "guest_exit_1_passed_through": passed_through,
                "false_said": said(&failing, passed_through),
            })],
        )
    });
    after(
        s,
        &booted,
        "exec-interactive-redirected",
        "TART-01",
        |s, base| {
            let probe = format!("hw01-stdin-probe-{}\n", nonce());
            let mut call = Call::new(
                &s.env.tart,
                &["exec", "-i", base, "cat"],
                &s.tart_env(),
                SHORT,
            )
            .input(probe.as_bytes());
            call.to_files = Some((
                s.run_dir.join("logs/exec.out"),
                s.run_dir.join("logs/exec.err"),
            ));
            match s.tart_call(call) {
                Ok(done) => CheckResult::verdict(
                    "exec-interactive-redirected",
                    "TART-01",
                    done.ok() && done.stdout == probe.as_bytes(),
                    vec![
                        json!({"exit": done.code, "stdout_matches_stdin": done.stdout == probe.as_bytes()}),
                    ],
                ),
                Err(e) => {
                    CheckResult::fail("exec-interactive-redirected", "TART-01", vec![text(e)])
                }
            }
        },
    );
    after(s, &booted, "stop-delete-semantics", "TART-01", |s, base| {
        let delete_running = s.tart(&["delete", base], SHORT);
        let stop = s.halt(base);
        let stop_again = s.tart(&["stop", base], SHORT);
        let ok_delete = delete_running
            .as_ref()
            .is_ok_and(|d| d.code == Some(1) && d.err().contains("is running"));
        let ok_stop = stop.is_ok();
        let ok_again = stop_again
            .as_ref()
            .is_ok_and(|d| d.code == Some(2) && d.err().contains("is not running"));
        CheckResult::verdict(
            "stop-delete-semantics",
            "TART-01",
            ok_delete && ok_stop && ok_again,
            vec![json!({
                "delete_running": delete_running.map(|d| d.summary()).unwrap_or_else(|e| e),
                "stop": stop.map(|d| d.summary()).unwrap_or_else(|e| e),
                "stop_stopped": stop_again.map(|d| d.summary()).unwrap_or_else(|e| e),
            })],
        )
    });
    // Interrupted, the cleanup stops it with the rest.
    if !s.interrupted() && s.run_pid(&base).is_some() {
        let _stopped = s.halt(&base);
    }
    cloned
}

fn list_get_json(s: &mut Session<'_>, base: &str) -> CheckResult {
    // made after `base` and named before it, so that the order of the names is seen
    let reference = s.pins.linux.reference();
    if let Err(e) = s.clone_vm(&reference, &s.vm("another"), &[]) {
        return CheckResult::fail("list-get-json", "TART-01", vec![text(e)]);
    }
    let got = s.tart(&["get", base, "--format", "json"], SHORT);
    let listed = s.tart(&["list", "--format", "json"], SHORT);
    let info = got.as_ref().ok().and_then(json).unwrap_or(Value::Null);
    let list = listed.as_ref().ok().and_then(json).unwrap_or(Value::Null);
    let entries = list.as_array().cloned().unwrap_or_default();
    let sources: Vec<String> = entries
        .iter()
        .map(|e| e["Source"].as_str().unwrap_or("?").to_ascii_lowercase())
        .collect();
    let local_first = sources
        .iter()
        .skip_while(|s| *s == "local")
        .all(|s| *s != "local");
    let sorted = ["local", "oci"].iter().all(|source| {
        let names: Vec<&str> = entries
            .iter()
            .filter(|e| {
                e["Source"]
                    .as_str()
                    .unwrap_or("")
                    .eq_ignore_ascii_case(source)
            })
            .filter_map(|e| e["Name"].as_str())
            .collect();
        names.windows(2).all(|w| w[0] <= w[1])
    });
    let of = |source: &str| sources.iter().filter(|s| *s == source).count();
    let comparable = of("local") >= 2 && of("oci") >= 1;
    let integers = info["Memory"].is_u64() && (info["Disk"].is_u64() || info["Disk"].is_null());
    let held = info["MACAddress"].is_string() && integers && local_first && sorted && comparable;
    CheckResult::verdict(
        "list-get-json",
        "TART-01",
        held,
        vec![json!({
            "get_said": said(&got, info.is_object()),
            "list_said": said(&listed, !entries.is_empty()),
            "get_shape": shape(&info),
            "list_entry_shape": entries.first().map(shape),
            "memory_mib": info["Memory"],
            "disk_gb": info["Disk"],
            "listed": {"local": of("local"), "oci": of("oci")},
            "local_before_oci": comparable.then_some(local_first),
            "sorted_by_name_per_source": comparable.then_some(sorted),
        })],
    )
}

fn user_env_with(
    s: &Session<'_>,
    extra: &[(&str, String)],
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut env = s.env.user_env.clone();
    env.extend(extra.iter().map(|(k, v)| ((*k).into(), v.into())));
    env
}

/// What a suite said of its cases, by their id: the status and why, from its lines
/// `hw01-case <id> <status> <JSON array>`; libtest may have begun such a line with the test's name.
/// Pinned by `tests::should_read_what_each_case_said_when_a_suite_ran`.
fn verdicts(done: &Finished) -> BTreeMap<String, (String, Vec<Value>)> {
    [done.out(), done.err()]
        .iter()
        .flat_map(|output| output.lines())
        .filter_map(|line| {
            let (_, rest) = line.split_once("hw01-case ")?;
            let mut parts = rest.trim().splitn(3, ' ');
            let (id, status) = (parts.next()?, parts.next()?);
            let said = parts.next().unwrap_or_default();
            let said = serde_json::from_str(said).unwrap_or_else(|_| vec![text(said)]);
            Some((id.to_owned(), (status.to_owned(), said)))
        })
        .collect()
}

/// Whether `id` is `<prefix>NN`.
fn is_case(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .is_some_and(|n| n.len() == 2 && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The last lines of a suite's output that say what failed, bounded.
fn tail(done: &Finished) -> Vec<Value> {
    let all = format!(
        "{}\n{}",
        String::from_utf8_lossy(&done.stdout),
        String::from_utf8_lossy(&done.stderr)
    );
    let found: Vec<Value> = all
        .lines()
        .filter(|l| !l.contains("hw01-case "))
        .filter(|l| {
            l.contains("FAIL") || l.contains("VP-") || l.contains("SP-") || l.contains("panicked")
        })
        .rev()
        .take(20)
        .map(|l| text(l.trim()))
        .collect();
    if found.is_empty() {
        // it did not get as far as its tests
        return last_lines(&all, 15).into_iter().map(text).collect();
    }
    found
}

/// How many tests nextest says it ran, in its last line: `Summary [ 0.1s] 1 test run: 1 passed`.
fn tests_run(done: &Finished) -> Option<u64> {
    [done.out(), done.err()]
        .iter()
        .flat_map(|output| output.lines())
        .filter_map(|line| {
            line.trim_start()
                .strip_prefix("Summary [")?
                .split_once("] ")
        })
        // `1/3 tests run` when it was ended early
        .filter_map(|(_, ran)| ran.split([' ', '/']).next()?.parse().ok())
        .next_back()
}

/// What the contract suite `id`, one test that goes through `cases`, came to: it passes only when it
/// says that a test ran. Pinned by
/// `tests::should_fail_a_suite_when_it_does_not_say_that_a_test_ran`.
fn suite(id: &str, task: &'static str, cases: &str, done: &Finished) -> CheckResult {
    let ran = tests_run(done);
    let mut evidence = vec![json!({"cases": cases, "result": done.how(), "tests_run": ran})];
    evidence.extend(
        verdicts(done)
            .into_iter()
            // a compiler's message may quote the line that prints them
            .filter(|(case, _)| is_case(case, "VP-"))
            .map(|(case, (_, said))| json!({"failed": case, "said": said})),
    );
    evidence.extend(tail(done));
    let held = done.ok() && ran.is_some_and(|ran| ran > 0);
    CheckResult::verdict(id, task, held, evidence)
}

fn vm_provider_contract(s: &mut Session<'_>, pulled: &Result<Pulled, String>) {
    after(s, pulled, "vm-provider-contract", "DP-04", |s, p| {
        if let Err(e) = s.clone_vm(&p.reference, "mfb-contract", &[]) {
            return CheckResult::fail(
                "vm-provider-contract",
                "DP-04",
                vec![text(format!("preparing mfb-contract: {e}"))],
            );
        }
        let home = s.home.display().to_string();
        let mut call = s.user_call(
            &s.env.cargo,
            &[
                "xtask",
                "test",
                "--only",
                "real-tart",
                "--real-tart-home",
                &home,
            ],
            SUITE,
        );
        call.limit = 4 << 20;
        call.grace = GRACE;
        match s.run_suite(&call) {
            Ok(done) => {
                let cases = "VP-01..VP-10, VP-13..VP-15, VP-17 and VP-18";
                suite("vm-provider-contract", "DP-04", cases, &done)
            }
            Err(e) => CheckResult::fail("vm-provider-contract", "DP-04", vec![text(e)]),
        }
    });
}

/// The launchers of this checkout, in the run's folder.
fn guest_launchers(s: &mut Session<'_>) -> Result<Launchers, String> {
    let mut built = Err("the launchers were not built".to_owned());
    check(s, "guest-launchers", "IMG-01", |s| {
        built = launcher::build(s).map_err(|e| format!("the launchers were not built: {e}"));
        match &built {
            Ok(l) => CheckResult::pass(
                "guest-launchers",
                "IMG-01",
                vec![json!({
                    "revision": l.revision,
                    "sha256": l.sha256,
                })],
            ),
            Err(e) => CheckResult::fail("guest-launchers", "IMG-01", vec![text(e.clone())]),
        }
    });
    built
}

/// A VM of the Linux image with mayfly's launcher in it, which proves itself; stopped, its name.
fn launcher_verify(
    s: &mut Session<'_>,
    pulled: &Result<Pulled, String>,
    launchers: &Result<Launchers, String>,
) -> Result<String, String> {
    let vm = s.vm("launcher");
    let source = pulled.clone().map(|p| Some(p.reference));
    let up = jobs::first_answers(s, &source, &vm, ["agent-not-up", "exec-missing-program"]);
    let ready = up.and_then(|()| launchers.clone());
    let mut guest = Err("no guest holds the launcher".to_owned());
    after(s, &ready, "launcher-verify", "DP-05", |s, launchers| {
        let result = (|| -> Result<Vec<Value>, Value> {
            let installed = launcher::install(s, launchers, &vm, "linux-arm64")?;
            Ok(vec![installed, launcher::verify(s, &vm, &nonce())?])
        })();
        let stopped = s.halt(&vm).map_err(|e| text(format!("stop: {e}")));
        match result.and_then(|evidence| stopped.map(|_| evidence)) {
            Ok(evidence) => {
                guest = Ok(vm.clone());
                CheckResult::pass("launcher-verify", "DP-05", evidence)
            }
            Err(e) => {
                guest = Err("no guest holds the launcher: see `launcher-verify`".to_owned());
                CheckResult::fail("launcher-verify", "DP-05", vec![e])
            }
        }
    });
    if !s.interrupted() && s.run_pid(&vm).is_some() {
        let _stopped = s.halt(&vm);
    }
    guest
}

/// The image `reference`, pushed as it is to the loopback registry under `tag`: mayfly puts its
/// launcher into each base itself. The registry starts with the first push. The manifest it serves.
fn push_contract(s: &mut Session<'_>, reference: &str, tag: &str) -> Result<Vec<u8>, String> {
    let source = s.vm(&format!("push-{tag}"));
    s.clone_vm(reference, &source, &[])
        .map_err(|e| format!("clone: {e}"))?;
    let dir = s.run_dir.join("registry");
    if s.registry.is_none() {
        let registry =
            Registry::start(&dir).map_err(|e| format!("start the loopback registry: {e}"))?;
        s.registry = Some(registry);
    }
    let host = s.registry.as_ref().ok_or("no registry")?.host();
    let target = format!("{host}/{CONTRACT_REPOSITORY}:{tag}");
    let pinned = [&s.pins.linux, &s.pins.macos];
    let size = pinned.iter().find(|image| image.reference() == reference);
    s.room(size.map_or(0, |image| image.size_bytes))?;
    let done = s.tart(&["push", "--insecure", &source, &target], TRANSFER)?;
    if !done.ok() {
        return Err(format!("push: {}", done.summary()));
    }
    fs::read(registry::manifest_path(&dir, CONTRACT_REPOSITORY, tag))
        .map_err(|e| format!("push: the registry holds no manifest ({e})"))
}

fn contract_image(
    s: &mut Session<'_>,
    pulled: &Result<Pulled, String>,
) -> Result<ContractImage, String> {
    let mut pushed = Err("the contract image was not built".to_owned());
    after(s, pulled, "contract-image", "DP-07", |s, p| {
        let built = push_contract(s, &p.reference, "linux").map(|manifest| ContractImage {
            repository: format!(
                "{}/{CONTRACT_REPOSITORY}",
                s.registry.as_ref().map(Registry::host).unwrap_or_default()
            ),
            digest: registry::digest(&manifest),
            manifest,
        });
        pushed = built.map_err(|e| format!("the contract image was not built: {e}"));
        match &pushed {
            Ok(_) => CheckResult::pass("contract-image", "DP-07", vec![json!({"pushed": true})]),
            Err(e) => CheckResult::fail("contract-image", "DP-07", vec![text(e.clone())]),
        }
    });
    if let Err(e) = pulled {
        return Err(e.clone());
    }
    pushed
}

fn install_runner(s: &mut Session<'_>, vm: &str, os: &str) -> Result<Value, Value> {
    let (version, sha) = s.pins.runner.for_os(os)?;
    let (version, sha) = (version.to_owned(), sha.to_owned());
    s.boot(vm).map_err(|e| format!("boot: {e}"))?;
    s.wait_guest(vm).map_err(|e| format!("guest agent: {e}"))?;
    let done = s.tart(
        &["exec", vm, LAUNCHER, "install-runner", &version, &sha],
        Duration::from_secs(1800),
    )?;
    let answer = json(&done).unwrap_or(Value::Null);
    let _stopped = s.halt(vm);
    if done.ok() && answer == json!({"v": 1, "runner_version": version}) {
        Ok(json!({"exit": done.code, "answer": answer, "stderr": done.err()}))
    } else {
        Err(unexpected(&done))
    }
}

/// In a clone of the VM `guest`, which has the launcher.
fn install_runner_linux(
    s: &mut Session<'_>,
    guest: &Result<String, String>,
) -> Result<String, String> {
    let mut installed = Err("no guest has a runner".to_owned());
    let ready = guest
        .clone()
        .and_then(|guest| s.pins.runner.for_os("linux").map(|_| guest));
    after(s, &ready, "install-runner-linux", "DP-07", |s, source| {
        let vm = s.vm("install");
        if let Err(e) = s.clone_vm(source, &vm, &[]) {
            return CheckResult::fail("install-runner-linux", "DP-07", vec![text(e)]);
        }
        match install_runner(s, &vm, "linux") {
            Ok(evidence) => {
                installed = Ok(vm);
                CheckResult::pass("install-runner-linux", "DP-07", vec![evidence])
            }
            Err(e) => CheckResult::fail("install-runner-linux", "DP-07", vec![e]),
        }
    });
    installed
}

/// What the run's registry was asked for; `None` when that is not known.
pub(super) fn asked(s: &Session<'_>) -> Option<Asked> {
    s.registry.as_ref().and_then(Registry::asked)
}

/// Whether no cache entry went away between two looks, `before` a pull and a clone that both `worked`
/// and after them. Pinned by `tests::should_say_nothing_of_pruning_when_nothing_could_be_pruned`.
fn no_auto_prune(before: &BTreeSet<String>, after: &BTreeSet<String>, worked: bool) -> CheckResult {
    let (id, task) = ("no-auto-prune", "TART-01");
    let gone = before.difference(after).count();
    let evidence = vec![json!({"entries_before": before.len(), "entries_gone": gone})];
    if gone == 0 && before.is_empty() {
        CheckResult::not_run(id, task, "no cache entry was seen before the pull").with(evidence)
    } else if gone == 0 && !worked {
        CheckResult::not_run(
            id,
            task,
            "the pull or the clone failed: see `clone-offline`",
        )
        .with(evidence)
    } else {
        CheckResult::verdict(id, task, gone == 0, evidence)
    }
}

/// Stores `bytes` as a manifest of the contract repository under `reference`.
fn serve_manifest(s: &Session<'_>, reference: &str, bytes: &[u8]) -> Result<(), String> {
    let registry = s.registry.as_ref().ok_or("no registry")?;
    let path = registry::manifest_path(&registry.dir, CONTRACT_REPOSITORY, reference);
    fs::write(path, bytes).map_err(|e| e.to_string())
}

fn registry_checks(s: &mut Session<'_>, contract: &Result<ContractImage, String>) {
    after(s, contract, "clone-offline", "DP-07", |s, c| {
        let reference = format!("{}@{}", c.repository, c.digest);
        let entries_before = cache_entries(&s.home);
        let at_first = asked(s).unwrap_or_default();
        let pulled = s.pull(&reference, true);
        let entry = cache_entry(&s.home, &c.repository, &c.digest);
        let times = change_times(&entry);
        let after_pull = asked(s);
        let vm = s.vm("offline");
        let cloned = s.clone_vm(&reference, &vm, &[]);
        // the pull has to be in the log, or a quiet log says nothing of the clone
        let logged = (after_pull.as_ref())
            .is_some_and(|asked| asked.since(&at_first).for_manifest(&c.digest));
        let during_clone = (asked(s).zip(after_pull))
            .map(|(now, before)| now.since(&before))
            .map(|asked| asked.manifests.len() + asked.blobs.len());
        let quiet = logged && during_clone == Some(0);
        let unchanged = !times.is_empty() && change_times(&entry) == times;
        let worked = pulled.as_ref().is_ok_and(Finished::ok) && cloned.is_ok();
        let entries_after = cache_entries(&s.home);
        s.results
            .push(no_auto_prune(&entries_before, &entries_after, worked));
        CheckResult::verdict(
            "clone-offline",
            "DP-07",
            worked && quiet && unchanged,
            vec![json!({
                "pull": pulled.map(|d| d.summary()).unwrap_or_else(|e| e),
                "clone": cloned.map(|d| d.summary()).unwrap_or_else(|e| e),
                "registry_saw_the_pull": logged,
                "registry_requests_during_clone": during_clone,
                "cache_files_change_times_unchanged": unchanged,
            })],
        )
    });
    after(s, contract, "pull-link-form", "TART-01", |s, c| {
        // The registry answers a request for another digest with the contract's manifest.
        let mut other = c.manifest.clone();
        other.push(b'\n');
        let requested = registry::digest(&other);
        if let Err(e) = serve_manifest(s, &requested, &c.manifest) {
            return CheckResult::fail("pull-link-form", "TART-01", vec![text(e)]);
        }
        let reference = format!("{}@{requested}", c.repository);
        let link = cache_entry(&s.home, &c.repository, &requested);
        let target = cache_entry(&s.home, &c.repository, &c.digest);
        // Tart keeps an entry that was pulled by its own digest, as `clone-offline` did, whatever
        // links to it: the claim is about one that only the link brought in. Pinned by
        // `hw01::tests::should_pass_the_link_check_when_only_the_link_brought_the_entry_in`.
        let own = format!("{}@{}", c.repository, c.digest);
        let own_deleted = s.tart(&["delete", &own], SHORT);
        let absent = fs::symlink_metadata(&target).is_err();
        let pulled = s.pull(&reference, true);
        let read = fs::read_link(&link).ok();
        let target_there = target.is_dir();
        let absolute = read.as_ref().is_some_and(|t| t.is_absolute());
        let names_served = read
            .as_ref()
            .and_then(|t| t.file_name())
            .is_some_and(|n| n.to_string_lossy() == c.digest);
        let deleted = s.tart(&["delete", &reference], SHORT);
        let link_gone = fs::symlink_metadata(&link).is_err();
        let target_gone = fs::symlink_metadata(&target).is_err();
        CheckResult::verdict(
            "pull-link-form",
            "TART-01",
            pulled.as_ref().is_ok_and(Finished::ok)
                && absolute
                && names_served
                && absent
                && target_there
                && link_gone
                && target_gone,
            vec![json!({
                "absent_before": absent,
                "delete_by_its_own_digest": own_deleted.map(|d| d.summary()).unwrap_or_else(|e| e),
                "pull": pulled.map(|d| d.summary()).unwrap_or_else(|e| e),
                "is_link": read.is_some(),
                "absolute": absolute,
                "names_the_served_manifest": names_served,
                "delete": deleted.map(|d| d.summary()).unwrap_or_else(|e| e),
                "link_removed": link_gone,
                "linked_entry_was_there": target_there,
                "linked_entry_removed": target_there && target_gone,
            })],
        )
    });
    after(s, contract, "pull-refusals", "TART-01", |s, c| {
        let Ok(mut manifest) = serde_json::from_slice::<Value>(&c.manifest) else {
            return CheckResult::fail(
                "pull-refusals",
                "TART-01",
                vec![text("the contract manifest is not JSON")],
            );
        };
        let mut evidence = Vec::new();
        let mut held = true;
        let mut reordered = manifest.clone();
        if let Some(layers) = reordered["layers"].as_array_mut() {
            let one = layers.len().min(1);
            layers.rotate_left(one);
        }
        if let Some(layers) = manifest["layers"].as_array_mut() {
            for layer in layers {
                if layer["mediaType"] == json!("application/vnd.cirruslabs.tart.disk.v2") {
                    layer["mediaType"] = json!("application/vnd.cirruslabs.tart.disk.v1");
                }
            }
        }
        for (name, variant) in [("layers_out_of_order", reordered), ("disk_v1", manifest)] {
            let bytes = serde_json::to_vec(&variant).unwrap_or_default();
            let digest = registry::digest(&bytes);
            if let Err(e) = serve_manifest(s, &digest, &bytes) {
                return CheckResult::fail("pull-refusals", "TART-01", vec![text(e)]);
            }
            let before = asked(s).unwrap_or_default();
            let done = s.pull(&format!("{}@{digest}", c.repository), true);
            // only a manifest that is another one, and that Tart was given, can be refused for it
            let changed = serde_json::from_slice::<Value>(&c.manifest).ok() != Some(variant);
            let given = asked(s).is_some_and(|now| now.since(&before).for_manifest(&digest));
            let failed = done
                .as_ref()
                .is_ok_and(|d| d.code.is_some_and(|code| code != 0));
            held &= changed && given && failed;
            evidence.push(json!({
                name: done.map(|d| d.summary()).unwrap_or_else(|e| e),
                "manifest_changed": changed,
                "registry_gave_it": given,
                "refused": changed && given && failed,
            }));
        }
        CheckResult::verdict("pull-refusals", "TART-01", held, evidence)
    });
}

fn image_store_contract(
    s: &mut Session<'_>,
    contract: &Result<ContractImage, String>,
    macos_digest: Option<&String>,
    pulled: &Result<Pulled, String>,
    launchers: &Result<Launchers, String>,
) {
    let ready = contract.clone().and_then(|c| {
        let (version, sha) = s.pins.runner.for_os("linux")?;
        Ok((c, version.to_owned(), sha.to_owned(), launchers.clone()?))
    });
    // The osx-arm64 pin and the macOS contract image only matter to IC-14; without them the
    // world reports it `not_run`.
    let osx = s
        .pins
        .runner
        .for_os("osx")
        .ok()
        .map(|(_, sha)| sha.to_owned());
    let (contract, version, sha, launchers) = match ready {
        Ok(ready) => ready,
        Err(reason) => {
            for id in IC_CASES.iter().chain(["public-manifest-fetch"].iter()) {
                s.results.push(CheckResult::not_run(id, "DP-07", &reason));
            }
            return;
        }
    };
    let macos = if macos_digest.is_some() {
        s.pins.macos.size_bytes
    } else {
        0
    };
    if !s.interrupted() {
        s.step("image-store-contract");
    }
    if let Err(why) = s.may_run(s.pins.linux.size_bytes.saturating_add(macos)) {
        for id in IC_CASES.iter().chain(["public-manifest-fetch"].iter()) {
            s.results.push(CheckResult::not_run(id, "DP-07", &why));
        }
        return;
    }
    let root = s.run_dir.join("ic");
    let made = fs::create_dir(&root).and_then(|()| {
        fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700))
    });
    let registry = s
        .registry
        .as_ref()
        .map(|r| (r.host(), r.dir.display().to_string()));
    let (Ok(()), Some((host, dir))) = (made, registry) else {
        for id in IC_CASES.iter().chain(["public-manifest-fetch"].iter()) {
            s.results.push(CheckResult::fail(
                id,
                "DP-07",
                vec![text("the contract world's directory could not be made")],
            ));
        }
        return;
    };
    let public = pulled
        .as_ref()
        .map(|p| p.reference.clone())
        .unwrap_or_default();
    let env = user_env_with(
        s,
        &[
            ("MAYFLY_HW01_IC_ROOT", root.display().to_string()),
            ("MAYFLY_HW01_REGISTRY", host),
            ("MAYFLY_HW01_REGISTRY_DIR", dir),
            (
                "MAYFLY_HW01_CONTRACT",
                format!("{}@{}", contract.repository, contract.digest),
            ),
            ("MAYFLY_HW01_RUNNER", version),
            ("MAYFLY_HW01_RUNNER_SHA256_LINUX_ARM64", sha),
            (
                "MAYFLY_HW01_RUNNER_SHA256_OSX_ARM64",
                osx.unwrap_or_default(),
            ),
            (
                "MAYFLY_HW01_CONTRACT_MACOS",
                macos_digest
                    .map(|d| format!("{}@{d}", contract.repository))
                    .unwrap_or_default(),
            ),
            ("MAYFLY_HW01_PUBLIC_IMAGE", public),
            (
                "MAYFLY_HW01_LAUNCHERS",
                launchers.folder.display().to_string(),
            ),
            (
                "MAYFLY_HW01_LAUNCHER_REVISION",
                launchers.revision.to_string(),
            ),
        ],
    );
    let args = [
        "nextest",
        "run",
        "--workspace",
        "--locked",
        "--profile",
        HARDWARE,
        "--no-capture",
        "--features",
        "mayfly-adapter-tart/real-tart",
        "-E",
        "binary(real_tart_images)",
    ];
    let mut call = Call::new(&s.env.cargo, &args, &env, SUITE);
    call.cwd = Some(s.env.repo.clone());
    call.limit = 4 << 20;
    call.grace = GRACE;
    let done = s.run_suite(&call);
    let verdicts = done.as_ref().map(verdicts).unwrap_or_default();
    // the suite writes much, and why it failed at the end
    let mut silent = vec![text("the suite printed no verdict")];
    match &done {
        Ok(done) => {
            silent.push(text(done.how()));
            silent.extend(last_lines(&done.err(), 15).into_iter().map(text));
        }
        Err(why) => silent.push(text(why.clone())),
    }
    for id in IC_CASES.iter().chain(["public-manifest-fetch"].iter()) {
        let result = match verdicts.get(*id) {
            Some((status, said)) if status == "pass" => {
                CheckResult::pass(id, "DP-07", said.clone())
            }
            Some((status, said)) if status == "not_run" => {
                let why = said.first().and_then(Value::as_str).unwrap_or_default();
                CheckResult::not_run(id, "DP-07", why)
            }
            Some((_, said)) => CheckResult::fail(id, "DP-07", said.clone()),
            None => CheckResult::fail(id, "DP-07", silent.clone()),
        };
        s.results.push(result);
    }
}

fn keychain(s: &mut Session<'_>) {
    const FACTS: [&str; 4] = [
        "security-trailing-newline",
        "security-absent-exit",
        "security-hex-output",
        "security-locked-exit",
    ];
    let Some(security) = s.env.security.clone() else {
        for id in FACTS.iter().chain(["secret-provider-contract"].iter()) {
            s.results.push(CheckResult::not_run(
                id,
                "SEC-02",
                "no /usr/bin/security: not macOS",
            ));
        }
        return;
    };
    if s.interrupted() {
        for id in FACTS.iter().chain(["secret-provider-contract"].iter()) {
            s.results
                .push(CheckResult::not_run(id, "SEC-02", &s.stopped_by()));
        }
        return;
    }
    s.step("keychain");
    s.say(
        "the keychain part locks a keychain of its own and reads from it: if macOS shows a \
         password dialog for hw01.keychain-db, press Cancel",
    );
    let path = s.run_dir.join(KEYCHAIN).display().to_string();
    let password = nonce();
    let value = nonce();
    s.secrets.extend([password.clone(), value.clone()]);
    let service = format!("mayfly-hw01-{}", s.env.run_id);
    let sec = |s: &Session<'_>, args: &[&str]| s.run(&s.user_call(&security, args, ASKED));
    let prepared = (|| -> Result<(), String> {
        s.note(Entry::Keychain { path: path.clone() })?;
        for args in [
            vec!["create-keychain", "-p", &password, &path],
            vec!["set-keychain-settings", &path],
            vec!["unlock-keychain", "-p", &password, &path],
        ] {
            let done = sec(s, &args)?;
            if !done.ok() {
                return Err(format!("security {}: {}", args[0], done.summary()));
            }
        }
        // The list is changed only when it was read whole and holds the login keychain: an
        // empty or unreadable list is never written back over the user's.
        let original = s.search_list(&security)?;
        let login = original.iter().any(|k| {
            Path::new(k)
                .file_name()
                .is_some_and(|n| n == "login.keychain-db" || n == "login.keychain")
        });
        if !login {
            return Err(
                "the keychain search list was unreadable, empty or without the login keychain; \
                 it was left untouched"
                    .to_owned(),
            );
        }
        s.note(Entry::SearchList {
            original: original.clone(),
            added: path.clone(),
        })?;
        let mut args = vec!["list-keychains", "-d", "user", "-s"];
        args.extend(original.iter().map(String::as_str));
        args.push(&path);
        let done = sec(s, &args)?;
        if done.ok() {
            Ok(())
        } else {
            Err(format!("security list-keychains: {}", done.summary()))
        }
    })();
    if let Err(e) = prepared {
        for id in FACTS.iter().chain(["secret-provider-contract"].iter()) {
            s.results.push(CheckResult::fail(
                id,
                "SEC-02",
                vec![text(format!("the test keychain: {e}"))],
            ));
        }
        return;
    }
    let add = sec(
        s,
        &[
            "add-generic-password",
            "-s",
            &service,
            "-a",
            "fact",
            "-w",
            &value,
            &path,
        ],
    );
    let found = sec(
        s,
        &["find-generic-password", "-s", &service, "-a", "fact", "-w"],
    );
    let newline = found
        .as_ref()
        .is_ok_and(|d| d.ok() && d.stdout == format!("{value}\n").as_bytes());
    s.results.push(CheckResult::verdict(
        "security-trailing-newline",
        "SEC-02",
        add.as_ref().is_ok_and(Finished::ok) && newline,
        vec![json!({"exit": found.as_ref().ok().and_then(|d| d.code), "value_then_one_line_break": newline, "add_said": said(&add, add.as_ref().is_ok_and(Finished::ok)), "said": said(&found, newline)})],
    ));
    let absent = sec(
        s,
        &[
            "find-generic-password",
            "-s",
            &format!("{service}-absent"),
            "-a",
            "fact",
            "-w",
        ],
    );
    s.results.push(CheckResult::verdict(
        "security-absent-exit",
        "SEC-02",
        absent.as_ref().is_ok_and(|d| d.code == Some(44)),
        vec![json!({"exit": absent.as_ref().ok().and_then(|d| d.code), "said": said(&absent, false)})],
    ));
    let hex_service = format!("{service}-hex");
    let added = sec(
        s,
        &[
            "add-generic-password",
            "-s",
            &hex_service,
            "-a",
            "fact",
            "-X",
            "00ff41",
            &path,
        ],
    );
    let hex = sec(
        s,
        &[
            "find-generic-password",
            "-s",
            &hex_service,
            "-a",
            "fact",
            "-w",
        ],
    );
    s.results.push(CheckResult::verdict(
        "security-hex-output",
        "SEC-02",
        added.as_ref().is_ok_and(Finished::ok) && hex.as_ref().is_ok_and(|d| d.ok() && d.out() == "00ff41"),
        vec![json!({"exit": hex.as_ref().ok().and_then(|d| d.code), "printed": hex.as_ref().map(|d| d.out()).unwrap_or_default(), "add_said": said(&added, added.as_ref().is_ok_and(Finished::ok)), "said": said(&hex, false)})],
    ));
    s.say("the locked keychain is read now: Cancel, if a dialog comes");
    let locked = sec(s, &["lock-keychain", &path]).and_then(|_| {
        sec(
            s,
            &["find-generic-password", "-s", &service, "-a", "fact", "-w"],
        )
    });
    let _unlocked = sec(s, &["unlock-keychain", "-p", &password, &path]);
    s.results.push(CheckResult::verdict(
        "security-locked-exit",
        "SEC-02",
        locked.as_ref().is_ok_and(|d| matches!(d.code, Some(36 | 51))),
        vec![json!({"exit": locked.as_ref().ok().and_then(|d| d.code), "timed_out": locked.as_ref().is_ok_and(|d| d.timed_out), "said": said(&locked, false)})],
    ));
    check(s, "secret-provider-contract", "SEC-02", |s| {
        let env = user_env_with(
            s,
            &[
                ("MAYFLY_REAL_KEYCHAIN", path.clone()),
                (
                    "MAYFLY_REAL_KEYCHAIN_SERVICE",
                    format!("{service}-contract"),
                ),
            ],
        );
        let args = [
            "nextest",
            "run",
            "--workspace",
            "--locked",
            "--profile",
            HARDWARE,
            "--features",
            "mayfly-adapter-secrets/real-keychain",
            "-E",
            "binary(real_keychain)",
        ];
        let mut call = Call::new(&s.env.cargo, &args, &env, SUITE);
        call.cwd = Some(s.env.repo.clone());
        call.limit = 4 << 20;
        call.grace = GRACE;
        match s.run_suite(&call) {
            Ok(done) => suite("secret-provider-contract", "SEC-02", "SP-01..SP-08", &done),
            Err(e) => CheckResult::fail("secret-provider-contract", "SEC-02", vec![text(e)]),
        }
    });
}

/// Whether both are the same; `None` when one of them is not known. Pinned by
/// `tests::should_not_know_what_is_the_same_when_one_was_not_read`.
fn same<T: PartialEq>(one: Option<T>, other: Option<T>) -> Option<bool> {
    one.zip(other).map(|(one, other)| one == other)
}

fn config_ecid(s: &Session<'_>, vm: &str) -> Option<Value> {
    let config: Value =
        serde_json::from_slice(&fs::read(s.home.join("vms").join(vm).join("config.json")).ok()?)
            .ok()?;
    config.get("ecid").cloned()
}

/// With the parts `macos` and `contracts` together: the macOS image, pushed beside the Linux contract
/// image (another tag of the same repository), so IC-14 has a macOS base beside a Linux one.
/// Returns its digest.
fn macos_contract_image(
    s: &mut Session<'_>,
    macos: &Result<String, String>,
    contract: &Result<ContractImage, String>,
) -> Result<String, String> {
    let ready = match (macos, contract) {
        (Ok(reference), Ok(contract)) => Ok((reference.clone(), contract.clone())),
        (Err(e), _) | (_, Err(e)) => Err(e.clone()),
    };
    let mut built = Err("the macOS contract image was not built".to_owned());
    after(
        s,
        &ready,
        "contract-image-macos",
        "DP-07",
        |s, (reference, _)| {
            let result = push_contract(s, reference, "macos").map(|m| registry::digest(&m));
            built = result.clone();
            match result {
                Ok(_) => CheckResult::pass(
                    "contract-image-macos",
                    "DP-07",
                    vec![json!({"pushed": true})],
                ),
                Err(e) => CheckResult::fail("contract-image-macos", "DP-07", vec![text(e)]),
            }
        },
    );
    built
}

fn pull_macos(s: &mut Session<'_>) -> Result<String, String> {
    let reference = s.pins.macos.reference();
    let mut pulled: Result<String, String> = Err("the macOS image was not pulled".to_owned());
    check(s, "macos-pull", "DP-07", |s| {
        match s.pull(&reference, false) {
            Ok(done) => {
                if done.ok() {
                    pulled = Ok(reference.clone());
                }
                CheckResult::verdict("macos-pull", "DP-07", done.ok(), vec![text(done.summary())])
            }
            Err(e) => CheckResult::fail("macos-pull", "DP-07", vec![text(e)]),
        }
    });
    pulled
}

fn macos_checks(
    s: &mut Session<'_>,
    pulled: &Result<String, String>,
    launchers: &Result<Launchers, String>,
) {
    let mut cloned: Result<String, String> = Err("the macOS image was not cloned".to_owned());
    after(
        s,
        pulled,
        "macos-random-serial",
        "TART-01",
        |s, reference| {
            let vm = s.vm("macos");
            if let Err(e) = s.clone_vm(reference, &vm, &[]) {
                return CheckResult::fail("macos-random-serial", "TART-01", vec![text(e)]);
            }
            cloned = Ok(vm.clone());
            let before = config_ecid(s, &vm);
            let set = s.tart(&["set", &vm, "--random-serial"], SHORT);
            let after = config_ecid(s, &vm);
            let mac = s.inspect(&vm).ok().flatten().map(|(m, _)| m);
            let booted = s.boot(&vm).and_then(|_| s.wait_guest(&vm));
            let mac_after = s.inspect(&vm).ok().flatten().map(|(m, _)| m);
            let _stopped = s.halt(&vm);
            let (ecid_kept, mac_kept) = (same(before, after), same(mac, mac_after));
            CheckResult::verdict(
                "macos-random-serial",
                "TART-01",
                set.as_ref().is_ok_and(Finished::ok)
                    && ecid_kept == Some(false)
                    && booted.is_ok()
                    && mac_kept == Some(true),
                vec![json!({
                    "set": set.map(|d| d.summary()).unwrap_or_else(|e| e),
                    "ecid_changed": ecid_kept.map(|kept| !kept),
                    "booted": booted.err(),
                    "mac_kept_across_boot": mac_kept,
                })],
            )
        },
    );
    let up = cloned.and_then(|vm| {
        let ids = ["macos-agent-not-up", "macos-exec-missing-program"];
        jobs::first_answers(s, &Ok(None), &vm, ids).map(|()| vm)
    });
    let running = up.clone().ok();
    let ready = up.and_then(|vm| Ok((vm, launchers.clone()?)));
    let mut installed = Err("no macOS guest holds the launcher".to_owned());
    after(
        s,
        &ready,
        "macos-exec-install-runner",
        "DP-07",
        |s, (vm, launchers)| {
            let result = (|| -> Result<Vec<Value>, Value> {
                let put = launcher::install(s, launchers, vm, "osx-arm64")?;
                installed = Ok(vm.clone());
                let verified = launcher::verify(s, vm, &nonce())?;
                s.halt(vm)?;
                Ok(vec![put, verified, install_runner(s, vm, "osx")?])
            })();
            match result {
                Ok(evidence) => CheckResult::pass("macos-exec-install-runner", "DP-07", evidence),
                Err(e) => CheckResult::fail("macos-exec-install-runner", "DP-07", vec![e]),
            }
        },
    );
    // stopped, also when the launchers were not built
    if let Some(vm) = running
        && !s.interrupted()
        && s.run_pid(&vm).is_some()
    {
        let _stopped = s.halt(&vm);
    }
    let job = jobs::launched(s, &installed, "macos-job", "macos-launch-script-runner");
    jobs::ended(s, &job, "macos-runner-end");
    after(s, pulled, "hypervisor-limit", "DP-04", |s, reference| {
        let vms: Vec<String> = (1..=3).map(|n| s.vm(&format!("limit-{n}"))).collect();
        for vm in &vms {
            if let Err(e) = s.clone_vm(reference, vm, &[]) {
                return CheckResult::fail("hypervisor-limit", "DP-04", vec![text(e)]);
            }
        }
        for vm in &vms[..2] {
            if let Err(e) = s.boot(vm) {
                return CheckResult::fail(
                    "hypervisor-limit",
                    "DP-04",
                    vec![text(format!("boot {vm}: {e}"))],
                );
            }
        }
        // The third `tart run` is this run's child like the others, never killed: started
        // over the limit it exits by itself; started anyway, it is stopped with `tart stop`.
        let third = s.boot(&vms[2]);
        let log = fs::read_to_string(s.run_dir.join("logs").join(format!("{}.log", vms[2])))
            .unwrap_or_default();
        let wording = log
            .lines()
            .find(|l| l.contains("exceeds the system limit"))
            .map(str::to_owned);
        for vm in &vms {
            if s.run_pid(vm).is_some() {
                let _stopped = s.halt(vm);
            }
        }
        let refused = third.as_ref().is_err_and(|e| e.contains("exit status: 1"))
            && wording
                .as_deref()
                .is_some_and(|w| w.contains("The number of VMs exceeds the system limit"));
        CheckResult::verdict(
            "hypervisor-limit",
            "DP-04",
            refused,
            vec![json!({
                "third_run": third.map(|_| "ran".to_owned()).unwrap_or_else(|e| e),
                "wording": wording,
            })],
        )
    });
}

fn plist(label: &str, tart: &Path, user: &str, home: &str, vm: &str) -> String {
    let escape = |t: &str| {
        t.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\
         <key>Label</key><string>{}</string>\n<key>UserName</key><string>{}</string>\n\
         <key>ProgramArguments</key><array><string>{}</string><string>run</string>\
         <string>--no-graphics</string><string>{}</string></array>\n\
         <key>EnvironmentVariables</key><dict><key>TART_HOME</key><string>{}</string></dict>\n\
         <key>RunAtLoad</key><true/>\n</dict>\n</plist>\n",
        escape(label),
        escape(user),
        escape(&tart.display().to_string()),
        escape(vm),
        escape(home),
    )
}

fn service_mode(s: &mut Session<'_>, user: Option<&str>, base: &Result<String, String>) {
    let Some(user) = user else {
        s.results.push(CheckResult::not_run(
            "launchd-service-mode",
            "DP-07",
            "needs --service-user <user>",
        ));
        return;
    };
    let Some(sudo) = s.env.sudo.clone() else {
        s.results.push(CheckResult::not_run(
            "launchd-service-mode",
            "DP-07",
            "no sudo: not macOS",
        ));
        return;
    };
    let user = user.to_owned();
    after(s, base, "launchd-service-mode", "DP-07", |s, base| {
        let result = (|| -> Result<Value, String> {
            let id = s.run(&s.user_call(Path::new("/usr/bin/id"), &["-u", &user], SHORT))?;
            let uid: u32 = id.out().parse().map_err(|_| {
                "the service user does not exist (hw01 never creates one)".to_owned()
            })?;
            if uid < 200 {
                return Err("the service user must be a dedicated, non-system user".to_owned());
            }
            if s.env.identity.username.as_deref() == Some(user.as_str())
                || uid == rustix::process::getuid().as_raw()
            {
                return Err("the service user must not be the user running hw01".to_owned());
            }
            s.say("sudo asks for your password now: it is needed to run a VM as another user");
            let mut ask = s.user_call(&sudo, &["-v"], ASKED);
            ask.foreground = true;
            if !s.run(&ask)?.ok() {
                return Err("sudo was refused".to_owned());
            }
            let sudo_n = |s: &Session<'_>, what: &str, args: &[&str]| {
                s.say(&format!("sudo, to {what}: {}", args.join(" ")));
                let mut all = vec!["-n"];
                all.extend_from_slice(args);
                s.run(&s.user_call(&sudo, &all, CLONE)).and_then(|d| {
                    if d.ok() {
                        Ok(d)
                    } else {
                        Err(format!("sudo {}: {}", args[0], d.summary()))
                    }
                })
            };
            let vm = s.vm("service");
            let (plist_path, label) = daemon(&s.env.run_id);
            if Path::new(&plist_path).exists() {
                return Err(format!(
                    "{plist_path} already exists; hw01 never replaces one"
                ));
            }
            // mktemp makes the directory under a name nobody can have chosen; it is recorded the
            // moment its name is known (a crash in between leaves it, see doc/hw01.md).
            let template = format!("{PRIVILEGED_PREFIX}{}-service.XXXXXXXX", s.env.run_id);
            let dir = sudo_n(s, "make the service's folder", &["mktemp", "-d", &template])?.out();
            let tail = dir.strip_prefix(PRIVILEGED_PREFIX).unwrap_or_default();
            if tail.is_empty() || tail.contains('/') || dir.contains("..") || dir.contains('\n') {
                return Err(format!("mktemp answered an unexpected path: {dir}"));
            }
            s.note(Entry::PrivilegedDir { path: dir.clone() })?;
            sudo_n(s, "give it to the user", &["chown", &user, &dir])?;
            sudo_n(s, "close it to others", &["chmod", "0700", &dir])?;
            sudo_n(
                s,
                "make its VM folder",
                &[
                    "install",
                    "-d",
                    "-o",
                    &user,
                    "-m",
                    "0700",
                    &format!("{dir}/vms"),
                ],
            )?;
            let source = s.home.join("vms").join(base).display().to_string();
            let target = format!("{dir}/vms/{vm}");
            sudo_n(
                s,
                "copy the VM there",
                &["cp", "-c", "-R", &source, &target],
            )?;
            sudo_n(
                s,
                "give the copy to the user",
                &["chown", "-R", &user, &target],
            )?;
            let local = s.run_dir.join(format!("{label}.plist"));
            fs::write(&local, plist(&label, &s.env.tart, &user, &dir, &vm))
                .map_err(|e| e.to_string())?;
            s.note(Entry::LaunchDaemon {
                label: label.clone(),
                plist: plist_path.clone(),
            })?;
            sudo_n(
                s,
                "put the service's file in place",
                &[
                    "install",
                    "-o",
                    "root",
                    "-g",
                    "wheel",
                    "-m",
                    "0644",
                    &local.display().to_string(),
                    &plist_path,
                ],
            )?;
            sudo_n(
                s,
                "start the service",
                &["launchctl", "bootstrap", "system", &plist_path],
            )?;
            let tart = s.env.tart.display().to_string();
            let home_var = format!("TART_HOME={dir}");
            let started = Instant::now();
            let mut running = false;
            while started.elapsed() < BOOT && !s.interrupted() {
                let got = sudo_n(
                    s,
                    "see whether the VM runs",
                    &[
                        "-u",
                        &user,
                        "/usr/bin/env",
                        &home_var,
                        &tart,
                        "get",
                        &vm,
                        "--format",
                        "json",
                    ],
                );
                if got
                    .as_ref()
                    .ok()
                    .and_then(json)
                    .is_some_and(|v| v["Running"] == json!(true))
                {
                    running = true;
                    break;
                }
                std::thread::sleep(Duration::from_secs(3));
            }
            let _stopped = sudo_n(
                s,
                "stop the VM",
                &["-u", &user, "/usr/bin/env", &home_var, &tart, "stop", &vm],
            );
            let _out = sudo_n(
                s,
                "unload the service",
                &["launchctl", "bootout", &format!("system/{label}")],
            );
            // Removed now, while sudo's credentials are fresh, so a crash later leaves no daemon
            // that loads at boot.
            let _removed = sudo_n(s, "remove its file", &["rm", "-f", &plist_path]);
            if running {
                Ok(json!({"ran_under_a_launch_daemon_without_a_gui_session": true}))
            } else {
                Err("Tart did not list the VM running under the LaunchDaemon".to_owned())
            }
        })();
        match result {
            Ok(evidence) => CheckResult::pass("launchd-service-mode", "DP-07", vec![evidence]),
            Err(e) => CheckResult::fail("launchd-service-mode", "DP-07", vec![text(e)]),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hw01::report::Status;

    fn finished(out: &str, err: &str) -> Finished {
        Finished {
            code: Some(0),
            stdout: out.as_bytes().to_vec(),
            stderr: err.as_bytes().to_vec(),
            timed_out: false,
            interrupted: false,
            survivors: Vec::new(),
        }
    }

    #[test]
    fn should_fail_a_suite_when_it_does_not_say_that_a_test_ran() {
        // given: all of them exit 0
        let said = [
            "     Summary [   0.005s] 1 test run: 1 passed, 3 skipped\n",
            "     Summary [  12.105s] 1/3 tests run: 1 passed, 0 skipped\n",
            "     Summary [   0.000s] 0 tests run: 0 passed, 3 skipped\n",
            "    Finished `test` profile\n",
        ]
        .map(|err| finished("", err));

        // when
        let ran = said.each_ref().map(tests_run);
        let results = said.each_ref().map(|done| {
            ["vm-provider-contract", "secret-provider-contract"]
                .map(|id| suite(id, "DP-04", "", done).status)
        });

        // then
        assert_eq!(ran, [Some(1), Some(1), Some(0), None]);
        let of = |status: Status| [status.clone(), status];
        let [pass, fail] = [Status::Pass, Status::Fail].map(of);
        assert_eq!(results, [pass.clone(), pass, fail.clone(), fail]);
    }

    #[test]
    fn should_say_nothing_of_pruning_when_nothing_could_be_pruned() {
        // given
        let set = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        let (none, one, two) = (set(&[]), set(&["a"]), set(&["a", "b"]));

        // when
        let results = [
            no_auto_prune(&one, &two, true),
            no_auto_prune(&none, &two, true),
            no_auto_prune(&one, &one, false),
            no_auto_prune(&two, &one, true),
            no_auto_prune(&two, &one, false),
        ];

        // then
        let seen = results.map(|result| match result.status {
            Status::Pass => "pass",
            Status::Fail => "fail",
            Status::NotRun(_) => "not_run",
        });
        assert_eq!(seen, ["pass", "not_run", "not_run", "fail", "fail"]);
    }

    #[test]
    fn should_not_know_what_is_the_same_when_one_was_not_read() {
        // given
        let mac = Some("a");

        // when
        let known = [same(mac, mac), same(mac, Some("b"))];
        let unknown = [same(mac, None), same(None, mac), same::<&str>(None, None)];

        // then
        assert_eq!(known, [Some(true), Some(false)]);
        assert_eq!(unknown, [None; 3]);
    }

    #[test]
    fn should_read_what_each_case_said_when_a_suite_ran() {
        // given: the first line begun by libtest, one indented by nextest, one in plain words
        let done = Finished {
            code: Some(1),
            stdout: b"test x ... hw01-case IC-01 pass [\"IC-01 PullByDigest\"]\n\
                      hw01-case journal pass 12 ms\n"
                .to_vec(),
            stderr:
                b"    hw01-case IC-17 fail [\"got Definite\",\"tart pull x: exit 1: a [b] c\"]\n\
                      hw01-case\nother words\n"
                    .to_vec(),
            timed_out: false,
            interrupted: false,
            survivors: Vec::new(),
        };

        // when
        let said = verdicts(&done);

        // then
        let of = |id: &str| said.get(id).cloned();
        let one = |status: &str, words: &[&str]| {
            Some((
                status.to_owned(),
                words.iter().map(|w| text(*w)).collect::<Vec<_>>(),
            ))
        };
        assert_eq!(of("IC-01"), one("pass", &["IC-01 PullByDigest"]));
        let why = ["got Definite", "tart pull x: exit 1: a [b] c"];
        assert_eq!(of("IC-17"), one("fail", &why));
        assert_eq!(of("journal"), one("pass", &["12 ms"]));
        assert_eq!(said.len(), 3);
        let ids = ["VP-03", "VP-3", "VP-{id}", "{id}", "IC-03"];
        assert_eq!(
            ids.map(|id| is_case(id, "VP-")),
            [true, false, false, false, false]
        );
    }
}
