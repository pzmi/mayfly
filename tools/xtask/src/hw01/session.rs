//! One run of `hw01`: its throwaway directory and `TART_HOME`, the record of everything it makes,
//! the `tart` calls (each against that home only), and the cleanup that deletes exactly what the
//! record names.
//!
//! **The record comes first.** Each VM, image, keychain, LaunchDaemon, privileged directory and
//! process is appended to `record.jsonl` in the run directory (and synced) before the call that
//! creates it; a VM's MAC is appended after it is created and after every MAC change the run
//! makes. Cleanup reads only that list: a VM is deleted by its exact name after its MAC is read
//! again and matches the last recorded one (one whose MAC was never recorded, because the run
//! stopped between the clone and the read, is deleted by its exact name in the run's own home), a
//! process is killed by the pid the run started (only while the run still holds its handle), and
//! nothing is ever chosen by prefix, pattern or listing. Then the run directory goes. Whatever
//! could not be deleted is returned as a leftover, for the report and stderr. Pinned by
//! `hw01::tests::should_delete_exactly_the_record_when_a_check_fails_midway` and
//! `should_clean_up_and_stop_its_vm_when_the_run_is_interrupted`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::child::{self, Call, Finished, Process};

use super::Env;
use super::disk;
use super::homes::RUNNING;
use super::last::{self, Last};
use super::parts::Part;
use super::pins::Pins;
use super::redact::Redactor;
use super::registry::Registry;
use super::report::{Book, CheckResult, Section, State};
use super::service;
use super::volume::{self, Left, Mounted};

/// A short `tart` call (`get`, `list`, `set`, `stop`, `delete`).
pub const SHORT: Duration = Duration::from_secs(120);
/// A pull from the run's own registry, on 127.0.0.1.
pub const LOOPBACK: Duration = Duration::from_secs(1800);
/// A pull or a push of a whole image.
pub const TRANSFER: Duration = Duration::from_secs(3 * 3600);
/// A clone.
pub const CLONE: Duration = Duration::from_secs(1800);
/// How long a booting VM or its guest agent may take to answer.
pub const BOOT: Duration = Duration::from_secs(600);

/// One line of the run's record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Entry {
    /// A local VM about to be created in the run's home.
    Vm { name: String },
    /// The MAC a recorded VM has now.
    VmMac { name: String, mac: String },
    /// An OCI image about to be pulled into the run's home.
    Image { reference: String },
    /// A process about to be started.
    Process { id: u32, what: String },
    /// The pid of a started process, and what `ps` showed of it, if it answered.
    ProcessPid {
        id: u32,
        pid: u32,
        #[serde(default)]
        seen: Option<Process>,
    },
    /// A contract suite about to be ended, or a process below it; or one of a job of the run that
    /// launchd dropped and left running.
    Below { process: Process },
    /// A suite about to be ended, of which `ps` did not say what runs below it.
    BelowUnknown,
    /// A keychain file about to be created.
    Keychain { path: String },
    /// The user's keychain search list before the run added `added` (its test keychain).
    SearchList {
        original: Vec<String>,
        added: String,
    },
    /// mayfly's own service about to be installed for this user, and those of its folders that were
    /// not there.
    Service { made: Vec<String> },
    /// A job of this user about to be loaded, which starts a VM's shim.
    VmJob { label: String },
    /// A LaunchDaemon about to be installed.
    LaunchDaemon { label: String, plist: String },
    /// A directory outside the run directory, made with `sudo`.
    PrivilegedDir { path: String },
    /// A second `TART_HOME` about to be made, in the run directory or on the run's volume.
    Home { path: String },
    /// A disk image about to be mounted at `mount`.
    Volume { mount: String, image: String },
}

/// The prefix every privileged directory has; cleanup refuses any other.
pub const PRIVILEGED_PREFIX: &str = "/private/tmp/mayfly-hw01-";

/// What a run's directory is called: this, the run's id and a random word.
const RUN_PREFIX: &str = "mayfly-hw01-";

/// What the volume a run mounts is called: this and the run's id.
pub const VOLUME_PREFIX: &str = "mayfly-hw01-";

/// The file in a run's directory that its process holds locked.
const LOCK: &str = "lock";

/// The part that runs.
struct Current {
    part: Part,
    started: Instant,
    disk: disk::Watch,
}

/// A run in progress.
pub struct Session<'e> {
    /// Where the programs and the host's facts come from.
    pub env: &'e Env,
    /// The pins.
    pub pins: Pins,
    /// The throwaway directory (0700).
    pub run_dir: PathBuf,
    /// The throwaway `TART_HOME` inside it (0700).
    pub home: PathBuf,
    home_id: (u64, u64),
    record: Vec<Entry>,
    /// How long the record's file is, in whole lines.
    recorded: u64,
    children: BTreeMap<u32, Child>,
    /// Secrets the run made (keychain password and items), for the redactor.
    pub secrets: Vec<String>,
    /// The loopback registry, once started.
    pub registry: Option<Registry>,
    /// The verdicts of the part that runs, in order.
    pub results: Vec<CheckResult>,
    /// The report, once the run has one.
    pub book: Option<Book>,
    /// The checkout's commit and the programs' versions.
    pub about: (String, BTreeMap<String, String>),
    /// The `--service-user`, for the redactor.
    pub service_user: Option<String>,
    /// Whether the images an earlier run kept are in the home.
    pub images_were_kept: bool,
    /// The part that runs.
    current: Option<Current>,
    /// The sections of the parts that ran, for their leftovers.
    done: Vec<(Part, Section)>,
    /// Why the report could not be written, said once.
    unwritten: Option<String>,
    /// Processes of a dropped job that left its group: not proven to be the run's any more, so they are
    /// only named, and in no record.
    pub loose: Vec<Process>,
    /// The run's other `TART_HOME`s.
    homes: Vec<PathBuf>,
    /// Where the run mounts its volume.
    volumes: Vec<PathBuf>,
    /// Held for as long as the run lives, so that no other process cleans it up meanwhile.
    _lock: Lock,
    /// Set while cleaning up: calls are no longer cut short by the interruption.
    cleaning: bool,
    calm: AtomicBool,
}

/// Tart 2.41.1's answer for a missing VM `name`, as the adapter reads it from `tart get`
/// (`mayfly-adapter-tart`'s `parse::is_missing_vm`, DP-10); xtask imports no production crate,
/// so the text is spelled here too.
pub fn missing_vm_text(name: &str) -> String {
    format!("the specified VM \"{name}\" does not exist")
}

/// Whether a finished `tart get <name>` answered exactly that `name` is missing, by the
/// adapter's own rule: exit 2 and the raw stderr equal to [`missing_vm_text`] with exactly one
/// trailing `\n` stripped (`parse::is_missing_vm`), never trimmed, so HW-01 holds only where the
/// adapter would read absence. Pinned by
/// `tests::should_read_a_missing_vm_only_when_the_raw_answer_is_exact`.
pub fn is_missing_vm(done: &Finished, name: &str) -> bool {
    let Ok(stderr) = std::str::from_utf8(&done.stderr) else {
        return false;
    };
    done.code == Some(2) && stderr.strip_suffix('\n').unwrap_or(stderr) == missing_vm_text(name)
}

/// Why a directory is not private to this user.
pub(super) fn private(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("{} is not a plain directory", path.display()));
    }
    if meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(format!("{} is owned by another user", path.display()));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{} is open to others ({:o})",
            path.display(),
            meta.mode() & 0o777
        ));
    }
    Ok(())
}

/// No ancestor of `path` may be writable by others unless sticky (as `/tmp`), so nobody else can
/// swap the run directory (ADR 0087's check of a private home).
fn safe_ancestors(path: &Path) -> Result<(), String> {
    for ancestor in path.ancestors().skip(1) {
        let meta =
            fs::symlink_metadata(ancestor).map_err(|e| format!("{}: {e}", ancestor.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("{} is a symlink", ancestor.display()));
        }
        let mode = meta.mode();
        if mode & 0o022 != 0 && mode & 0o1000 == 0 {
            return Err(format!("{} is writable by others", ancestor.display()));
        }
    }
    Ok(())
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

pub(super) fn mkdir_private(path: &Path) -> Result<(), String> {
    fs::create_dir(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("cannot chmod {}: {e}", path.display()))
}

/// Removes `folder` and the folders in it as far as they are empty: never a file, never through a
/// link. Pinned by `hw01::session::tests::should_remove_no_file_when_an_empty_folder_is_removed`.
pub fn remove_empty(folder: &Path) {
    if !folder.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return;
    }
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_empty(&entry.path());
        }
    }
    let _refused = fs::remove_dir(folder);
}

/// The parsed JSON of a call's stdout.
pub fn json(done: &Finished) -> Option<Value> {
    serde_json::from_slice(&done.stdout).ok()
}

/// The record of the run in `run_dir`, and how many of its bytes are whole lines. A last line without
/// its end was cut off by a crash or a full disk; what it names was then never made, since the line
/// comes first. Pinned by
/// `hw01::tests::should_clean_up_when_the_records_last_line_was_cut_off`.
fn recorded(run_dir: &Path) -> Result<(Vec<Entry>, u64), String> {
    let mut bytes = fs::read(run_dir.join("record.jsonl"))
        .map_err(|e| format!("its record cannot be read ({e})"))?;
    bytes.truncate(bytes.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1));
    let entries = bytes
        .split(|b| *b == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
        .map(serde_json::from_slice)
        .collect::<Result<_, _>>()
        .map_err(|e| format!("a line of its record is damaged ({e})"))?;
    Ok((entries, bytes.len() as u64))
}

/// The references of the images the run in `run_dir` recorded: once it kept them, those it kept.
///
/// # Errors
/// Its record cannot be read.
pub fn recorded_images(run_dir: &Path) -> Result<Vec<String>, String> {
    let image = |entry| match entry {
        Entry::Image { reference } => Some(reference),
        _ => None,
    };
    let (entries, _) = recorded(run_dir)?;
    Ok(entries.into_iter().filter_map(image).collect())
}

/// The environment every `tart` child gets: `home`, and nothing of the caller's.
fn tart_env_at(run_dir: &Path, home: &Path) -> Vec<(OsString, OsString)> {
    vec![
        ("TART_HOME".into(), home.as_os_str().to_owned()),
        ("TART_NO_AUTO_PRUNE".into(), "1".into()),
        ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
        ("HOME".into(), run_dir.join("user").into_os_string()),
    ]
}

/// The homes a contract suite made in `run_dir` (`ic/world-*/home`), besides the run's own, and the
/// places that look like one and are not private folders of this user: a link among them could lead
/// to someone's own VMs. Pinned by
/// `hw01::tests::should_leave_foreign_vms_alone_when_a_link_to_them_is_in_the_runs_folder`.
fn own_homes(run_dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let worlds = run_dir.join("ic");
    if worlds.symlink_metadata().is_err() {
        return (Vec::new(), Vec::new());
    }
    if private(&worlds).is_err() {
        return (Vec::new(), vec![worlds]);
    }
    fs::read_dir(&worlds)
        .into_iter()
        .flatten()
        .flatten()
        .map(|world| world.path().join("home"))
        .filter(|home| home.symlink_metadata().is_ok())
        .partition(|home| {
            home.parent().is_some_and(|world| private(world).is_ok()) && private(home).is_ok()
        })
}

/// How long the programs of a stopped VM have to end.
const STOPPED: Duration = Duration::from_secs(5);

/// The further homes of the part `homes` and of a check of `linux` that are there and private; none
/// that is a link. A home that never had a running VM is left out when it is not private: Tart may
/// have made it. Pinned by
/// `hw01::tests::should_stop_the_vm_in_the_renamed_home_when_a_crashed_run_is_cleaned_up`.
///
/// # Errors
/// A VM of the run may run where no `tart` is to be sent, and what to do: the folder of the homes, or
/// a home one ran in, is there and is not a private folder of this user. Pinned by
/// `hw01::tests::should_keep_the_folder_when_its_further_homes_are_not_private`.
fn further_homes(run_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let homes = run_dir.join("homes");
    if (homes.symlink_metadata()).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(Vec::new());
    }
    let look = |path: &Path| {
        private(path).map_err(|why| {
            // a folder of this user's that is only too open can be put right
            let open = path.symlink_metadata().is_ok_and(|meta| {
                meta.is_dir() && meta.uid() == rustix::process::geteuid().as_raw()
            });
            let fix = if open {
                format!("make it private with `chmod 700 {}`", quoted(path))
            } else {
                "see what it is".to_owned()
            };
            format!(
                "a VM of this run may still run in a further home, and none was asked: {why}; {fix}"
            )
        })
    };
    look(&homes)?;
    let unread = |e: std::io::Error| {
        format!("a VM of this run may still run in a further home, and none was asked: {e}")
    };
    let mut found = Vec::new();
    for home in fs::read_dir(&homes).map_err(unread)? {
        let home = home.map_err(unread)?.path();
        if RUNNING.iter().any(|name| home.ends_with(name)) {
            look(&home)?;
        }
        if private(&home).is_ok() {
            found.push(home);
        }
    }
    found.sort();
    Ok(found)
}

/// The file of the keychain a run makes, in its directory.
pub const KEYCHAIN: &str = "hw01.keychain-db";

/// The file of the disk image a run mounts, in its directory.
pub const IMAGE: &str = "volume.sparseimage";

/// Where the LaunchDaemon of the run `id` is, and its label.
pub fn daemon(id: &str) -> (String, String) {
    let label = format!("dev.mayfly.hw01.{id}");
    (format!("/Library/LaunchDaemons/{label}.plist"), label)
}

/// Whether `id` is one [`super::run_id`] makes: eight hex digits.
pub fn is_run_id(id: &str) -> bool {
    id.len() == 8
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The run's id in the name of `run_dir`, when that is a name a run gives.
pub(super) fn id_of(run_dir: &Path) -> Result<String, String> {
    let name = run_dir.file_name().unwrap_or_default().to_string_lossy();
    name.strip_prefix(RUN_PREFIX)
        .and_then(|rest| rest.split_once('-'))
        .filter(|(id, word)| {
            is_run_id(id) && word.len() == 6 && word.bytes().all(|b| b.is_ascii_alphanumeric())
        })
        .map(|(id, _)| id.to_owned())
        .ok_or_else(|| {
            format!(
                "{} is not a run directory of hw01 ({RUN_PREFIX}<8 hex digits>-<6 letters or digits>)",
                run_dir.display()
            )
        })
}

/// What a run puts into its directory; `security` and Finder add the names after them.
const CONTENTS: [&str; 13] = [
    "home",
    "homes",
    "ic",
    "journal",
    "launchers",
    LOCK,
    "logs",
    "record.jsonl",
    "registry",
    service::FOLDER,
    "user",
    IMAGE,
    KEYCHAIN,
];

/// The first entry of `run_dir` that no run makes.
fn stranger_in(run_dir: &Path, id: &str) -> Result<Option<String>, String> {
    let entries = fs::read_dir(run_dir).map_err(|e| format!("{}: {e}", run_dir.display()))?;
    let plist = format!("{}.plist", daemon(id).1);
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", run_dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let known = CONTENTS.contains(&name.as_str())
            || name == plist
            || name == ".DS_Store"
            || name.starts_with(".fl")
            || name.starts_with(KEYCHAIN);
        if !known {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// `path` for a shell, whatever is in it: anyone can make a name in `/private/tmp`.
pub(super) fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// What to do by hand with the run in `run_dir` that no cleanup can replay, because of `why`: only
/// the steps that apply, the VMs and the volume first. A folder is named for deletion only when it is
/// the run's as far as can be told: its name, its owner and mode, and nothing in it that no run
/// makes. Pinned by
/// `hw01::tests::should_say_exactly_what_to_delete_when_a_run_cannot_be_replayed` and
/// `hw01::tests::should_never_say_to_delete_a_folder_when_it_may_not_be_a_runs`.
pub fn by_hand(env: &Env, run_dir: &Path, why: &str) -> String {
    let mut steps = Vec::new();
    let proven = id_of(run_dir).and_then(|id| {
        private(run_dir)?;
        match stranger_in(run_dir, &id)? {
            None => Ok(id),
            Some(name) => Err(format!(
                "{} holds `{name}`, which no run makes, so it may not be a run's folder: look into it. If \
                 it is one, move `{name}` elsewhere, and `cargo xtask hw01 --cleanup` says what to do",
                run_dir.display()
            )),
        }
    });
    let id = match proven {
        Ok(id) => id,
        Err(doubt) => return format!("{doubt} ({why})"),
    };
    let (mut homes, _) = own_homes(run_dir);
    match further_homes(run_dir) {
        Ok(further) => homes.extend(further),
        Err(why) => steps.push(format!("{why}, then start `--cleanup` again")),
    }
    homes.extend(Some(run_dir.join("home")).filter(|home| private(home).is_ok()));
    for home in homes {
        let of = format!("TART_HOME='{}' tart", home.display());
        let args = ["list", "--format", "json", "--source", "local"];
        let mut call = Call::new(&env.tart, &args, &tart_env_at(run_dir, &home), SHORT);
        call.cwd = Some(run_dir.to_path_buf());
        let answer = child::run(&call, &AtomicBool::new(false)).ok();
        match answer.filter(Finished::ok).and_then(|done| json(&done)) {
            Some(vms) => steps.extend(
                vms.as_array()
                    .into_iter()
                    .flatten()
                    .filter(|vm| vm["Running"] == Value::Bool(true))
                    .filter_map(|vm| vm["Name"].as_str())
                    .map(|vm| format!("stop its VM: `{of} stop {vm}`")),
            ),
            None => steps.push(format!(
                "see whether a VM of it still runs: `{of} list`; stop each that does: `{of} stop <name>`"
            )),
        }
    }
    steps.extend(volume_steps(env, run_dir, &id));
    let keychain = run_dir.join(KEYCHAIN);
    if keychain.exists() {
        steps.push(format!(
            "delete its keychain: `security delete-keychain '{}'`",
            keychain.display()
        ));
    }
    steps.extend(service::by_hand(env, run_dir, &id));
    steps.extend(privileged_steps(&id));
    steps.push(format!("delete the folder {}", quoted(run_dir)));
    let steps: Vec<String> = (steps.iter().enumerate())
        .map(|(n, step)| format!("\n  {}. {step}", n + 1))
        .collect();
    format!(
        "the run in {} cannot be cleaned up by itself: {why}. By hand, in this order:{}\nThen a new run \
         can start.",
        run_dir.display(),
        steps.concat()
    )
}

/// How to unmount the volume of the run `id`, if its disk image is attached or that is not known.
fn volume_steps(env: &Env, run_dir: &Path, id: &str) -> Vec<String> {
    let mut steps = Vec::new();
    if env.hdiutil.is_some() {
        let mount = env.volumes.join(format!("{VOLUME_PREFIX}{id}"));
        let stop = "if that fails, stop here and start again after a restart of the Mac";
        match volume::state(env, &mount, &run_dir.join(IMAGE)) {
            Mounted::No => {}
            Mounted::As(at) if at.starts_with("/dev/") => steps.push(format!(
                "unmount its disk image now, not after a restart, when {at} may be another disk: \
                 `hdiutil detach {at}`; {stop}"
            )),
            Mounted::As(at) => steps.push(format!(
                "unmount its volume: `hdiutil detach '{at}'`; {stop}"
            )),
            Mounted::Unknown(_) => steps.push(format!(
                "see whether {0} is there, and if so `hdiutil detach '{0}'`; {stop}",
                mount.display()
            )),
        }
    }
    steps
}

/// How to remove what `--service-user` made as root for the run `id`, as far as it is there.
fn privileged_steps(id: &str) -> Vec<String> {
    let mut steps = Vec::new();
    let (plist, label) = daemon(id);
    if Path::new(&plist).exists() {
        steps.push(format!(
            "remove its LaunchDaemon: `sudo launchctl bootout system/{label}; sudo rm -f {plist}`"
        ));
    }
    let folder = format!("{VOLUME_PREFIX}{id}-service.");
    let tmp = Path::new(PRIVILEGED_PREFIX).parent();
    for entry in tmp
        .and_then(|tmp| fs::read_dir(tmp).ok())
        .into_iter()
        .flatten()
        .flatten()
    {
        if entry.file_name().to_string_lossy().starts_with(&folder) {
            steps.push(format!(
                "remove its LaunchDaemon's folder: `sudo rm -rf {}`",
                quoted(&entry.path())
            ));
        }
    }
    steps
}

/// What of the run `id`, whose folder `run_dir` is gone, is still on this Mac besides mayfly's
/// service, and how to remove it. The folder held the record, so only what bears the run's name can be
/// found, and nothing of it is touched here. Pinned by
/// `hw01::tests::service::should_name_what_else_a_run_left_when_its_folder_is_gone`.
pub fn outside(env: &Env, run_dir: &Path, id: &str) -> Vec<String> {
    // this command may name the folder too
    let named =
        |command: &str| command.contains(&format!("hw01-{id}")) && !command.contains("xtask");
    let mut steps = match child::that(&env.ps, named) {
        Some(found) => (found.iter())
            .map(|process| {
                let (pid, command) = (process.pid, &process.command);
                format!(
                    "process {pid} bears the run's name and runs: {command}. If it is that run's, end \
                     it: `kill {pid}`"
                )
            })
            .collect(),
        None => vec!["see whether a `tart` of it still runs: `ps` does not answer".to_owned()],
    };
    steps.extend(volume_steps(env, run_dir, id));
    let keychain = run_dir.join(KEYCHAIN).display().to_string();
    if let Some(security) = &env.security {
        let args = ["list-keychains", "-d", "user"];
        let call = Call::new(security, &args, &env.user_env, SHORT);
        match child::run(&call, &AtomicBool::new(false)) {
            Ok(done) if done.ok() && !done.out().contains(&keychain) => {}
            Ok(done) if done.ok() => steps.push(format!(
                "your keychain search list still names {keychain}, which is gone: `security \
                 list-keychains -d user` prints the list, and `security list-keychains -d user -s \
                 <the others>` sets it"
            )),
            _ => steps.push(format!(
                "see whether your keychain search list still names {keychain}: `security \
                 list-keychains -d user`"
            )),
        }
    }
    steps.extend(privileged_steps(id));
    steps
}

/// The lock of a run, given back when dropped. Closing the file alone would not do it while a child
/// that another thread is starting holds a copy of it. Pinned by
/// `hw01::session::tests::should_give_the_lock_back_when_a_copy_of_its_file_is_still_open`.
struct Lock(fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _closed_next = self.0.unlock();
    }
}

/// Takes the lock of the run in `run_dir`.
fn locked(run_dir: &Path) -> Result<Lock, String> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(run_dir.join(LOCK))
        .map_err(|e| format!("cannot open the run's lock: {e}"))?;
    match lock.try_lock() {
        Ok(()) => Ok(Lock(lock)),
        Err(fs::TryLockError::WouldBlock) => Err(format!(
            "the run in {} is still going, in another terminal: let it end, or press Ctrl-C there",
            run_dir.display()
        )),
        Err(fs::TryLockError::Error(e)) => Err(format!("cannot lock the run: {e}")),
    }
}

/// Removes `run_dir`, as far as that works, and the folder for kept images when it is the last there.
fn remove_run_dir(env: &Env, run_dir: &Path) {
    let _removed = fs::remove_dir_all(run_dir);
    let kept_there = env.keep_parent.canonicalize();
    if kept_there.is_ok_and(|parent| run_dir.parent() == Some(&parent)) {
        let _only_when_empty = fs::remove_dir(&env.keep_parent);
    }
}

/// A folder [`Session::create`] could make, for how long its path is.
pub fn run_dir_like(env: &Env, keep: bool) -> PathBuf {
    let parent = if keep {
        &env.keep_parent
    } else {
        &env.temp_parent
    };
    // `keep_parent` may not be there yet
    let real = parent.canonicalize().unwrap_or_else(|_| parent.clone());
    real.join(format!("{RUN_PREFIX}{}-XXXXXX", env.run_id))
}

impl<'e> Session<'e> {
    /// Makes the run directory and the home, checks they are private and not a home the caller
    /// uses. A run that will `keep` its images has it in `env.keep_parent`, where macOS deletes
    /// nothing, from its start: a home is not moved once Tart has written into it. Any other has it in
    /// the temporary directory.
    ///
    /// # Errors
    /// Either could not be made, is not private, or is a caller's home.
    pub fn create(env: &'e Env, pins: Pins, keep: bool) -> Result<Self, String> {
        let parent = if keep {
            if env.keep_parent.symlink_metadata().is_err() {
                mkdir_private(&env.keep_parent)?;
            }
            private(&env.keep_parent)?;
            &env.keep_parent
        } else {
            &env.temp_parent
        };
        // The temporary directory's real path, resolved once before anything is made: macOS
        // spells it under `/var`, a root-owned link to `/private/var`, and every path the run
        // checks and uses afterwards has no symlink component at all (`safe_ancestors` refuses
        // one). The run directory and its home are then real `0700` directories.
        let parent = parent
            .canonicalize()
            .map_err(|e| format!("{}: {e}", parent.display()))?;
        let run_dir = tempfile::Builder::new()
            .prefix(&format!("{RUN_PREFIX}{}-", env.run_id))
            .tempdir_in(&parent)
            .map_err(|e| format!("cannot create the run directory: {e}"))?
            .keep();
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot chmod the run directory: {e}"))?;
        let home = run_dir.join("home");
        let made = mkdir_private(&home)
            .and_then(|()| mkdir_private(&run_dir.join("user")))
            .and_then(|()| mkdir_private(&run_dir.join("logs")))
            .and_then(|()| private(&run_dir))
            .and_then(|()| private(&home))
            .and_then(|()| safe_ancestors(&run_dir));
        let caller = env.caller_homes.iter().find(|caller| {
            caller.canonicalize().ok().as_deref() == Some(home.as_path())
                || identity(caller).is_some() && identity(caller) == identity(&home)
        });
        if made.is_err() || caller.is_some() {
            remove_run_dir(env, &run_dir);
            return Err(made.err().unwrap_or_else(|| {
                "the run's home would be a TART_HOME the caller uses".to_owned()
            }));
        }
        let ready = locked(&run_dir).and_then(|lock| {
            fs::write(run_dir.join("record.jsonl"), "")
                .map_err(|e| format!("cannot write the run record: {e}"))?;
            let running = Last {
                run_dir: run_dir.clone(),
                kept: false,
            };
            last::save(&env.last, &running)?;
            Self::over(env, pins, &run_dir, (Vec::new(), 0), lock)
        });
        match ready {
            Ok(session) => {
                if let Some(hook) = &env.hooks.on_home {
                    hook(&session.home);
                }
                Ok(session)
            }
            Err(why) => {
                remove_run_dir(env, &run_dir);
                last::forget(&env.last, &run_dir);
                Err(why)
            }
        }
    }

    /// A session over the directories in `run_dir`, which are there.
    fn over(
        env: &'e Env,
        pins: Pins,
        run_dir: &Path,
        (record, recorded): (Vec<Entry>, u64),
        lock: Lock,
    ) -> Result<Self, String> {
        let home = run_dir.join("home");
        let home_id = identity(&home).ok_or("the home vanished")?;
        Ok(Self {
            env,
            pins,
            run_dir: run_dir.to_path_buf(),
            home,
            home_id,
            record,
            recorded,
            children: BTreeMap::new(),
            secrets: Vec::new(),
            registry: None,
            results: Vec::new(),
            book: None,
            about: Default::default(),
            service_user: None,
            images_were_kept: false,
            current: None,
            done: Vec::new(),
            unwritten: None,
            loose: Vec::new(),
            homes: Vec::new(),
            volumes: Vec::new(),
            _lock: lock,
            cleaning: false,
            calm: AtomicBool::new(false),
        })
    }

    /// A new run in the directory of an earlier one that kept its images (`--keep-downloads`).
    ///
    /// # Errors
    /// As [`Self::resume`].
    pub fn reuse(env: &'e Env, pins: Pins, run_dir: &Path) -> Result<Self, String> {
        let mut session = Self::resume(env, pins, run_dir)?;
        if !session.run_dir.join("logs").is_dir() {
            mkdir_private(&session.run_dir.join("logs"))?;
        }
        // before anything is made: from here on it is a run to clean up
        let running = Last {
            run_dir: session.run_dir.clone(),
            kept: false,
        };
        last::save(&env.last, &running)?;
        session.images_were_kept = true;
        if let Some(hook) = &env.hooks.on_home {
            hook(&session.home);
        }
        Ok(session)
    }

    /// The run directory an earlier run left (a crash, a second Ctrl-C), with its record, for
    /// `hw01 --cleanup <run dir>`: nothing is made, only [`Self::cleanup`] runs.
    ///
    /// # Errors
    /// Not a run directory of `hw01`, not private, a run that is still going, or one whose record or
    /// home is gone or damaged: then what to do [`by_hand`].
    pub fn resume(env: &'e Env, pins: Pins, run_dir: &Path) -> Result<Self, String> {
        let run_dir = run_dir
            .canonicalize()
            .map_err(|e| format!("{}: {e}", run_dir.display()))?;
        // before anything is made in it, the lock included
        id_of(&run_dir)?;
        private(&run_dir)?;
        let lock = locked(&run_dir)?;
        let record = recorded(&run_dir)
            .and_then(|record| private(&run_dir.join("home")).map(|()| record))
            .map_err(|why| by_hand(env, &run_dir, &why))?;
        // The working directory the `tart` children start in; a run that crashed early may not
        // have made it.
        if !run_dir.join("user").is_dir() {
            mkdir_private(&run_dir.join("user"))?;
        }
        Self::over(env, pins, &run_dir, record, lock)
    }

    /// Begins `part`: ends the one before it and gives the new one a section of its own, in the place
    /// of what the report held of it.
    pub fn begin(&mut self, part: Part) {
        self.end_part(State::Finished);
        self.env.tell(&format!("part {}", part.name()));
        self.current = Some(Current {
            part,
            started: Instant::now(),
            disk: disk::Watch::start(&self.run_dir, Some(self.env.floor.clone())),
        });
        self.save();
    }

    /// The section of the part that runs.
    fn section(&self, current: &Current, state: State) -> Section {
        Section {
            commit: self.about.0.clone(),
            versions: self.about.1.clone(),
            state,
            images_were_kept: self.images_were_kept,
            seconds: current.started.elapsed().as_secs(),
            disk_used_peak_bytes: current.disk.peak(),
            checks: self.results.clone(),
            leftovers: Vec::new(),
        }
    }

    /// Writes `section` into the report, every string redacted.
    fn write(&mut self, part: Part, section: &Section) {
        let mut identity = self.env.identity.clone();
        identity.service_user.clone_from(&self.service_user);
        let redactor = Redactor::new(&identity, &self.run_dir, &self.secrets, &self.volumes);
        let json = section.to_json(&redactor);
        let Some(book) = &mut self.book else { return };
        if let Err(why) = book.put(part, json)
            && self.unwritten.is_none()
        {
            self.env.tell(&why);
            self.unwritten = Some(why);
        }
    }

    /// Writes what the part that runs has so far, after each check. Pinned by
    /// `hw01::tests::should_have_written_every_earlier_check_when_a_run_is_cut_off`.
    pub fn save(&mut self) {
        if let Some(current) = &self.current {
            let (part, section) = (current.part, self.section(current, State::Unfinished));
            self.write(part, &section);
        }
    }

    /// Ends the part that runs, with `state`.
    pub fn end_part(&mut self, state: State) {
        if let Some(current) = self.current.take() {
            let section = self.section(&current, state);
            self.write(current.part, &section);
            self.done.push((current.part, section));
            self.results.clear();
        }
    }

    /// Writes what cleanup could not delete into the section of every part of this run. Gives those
    /// parts, and why the report could not be written, if so.
    pub fn close(&mut self, leftovers: &[String]) -> (Vec<Part>, Option<String>) {
        let done = std::mem::take(&mut self.done);
        for (part, section) in &done {
            let mut section = section.clone();
            section.leftovers = leftovers.to_vec();
            self.write(*part, &section);
        }
        let parts = done.iter().map(|(part, _)| *part).collect();
        (parts, self.unwritten.take())
    }

    /// `hw01-<run id>-<role>`: every VM this run makes is named so, and recorded.
    pub fn vm(&self, role: &str) -> String {
        format!("hw01-{}-{role}", self.env.run_id)
    }

    /// Whether Ctrl-C or a termination signal arrived (never while cleaning up, which always
    /// runs to its end).
    pub fn interrupted(&self) -> bool {
        !self.cleaning && self.env.interrupt.load(Ordering::SeqCst)
    }

    /// Why the run ends early.
    pub fn stopped_by(&self) -> String {
        self.full_disk()
            .unwrap_or_else(|| "the run was interrupted".to_owned())
    }

    /// Says so when the run was ended for the disk's sake.
    pub fn full_disk(&self) -> Option<String> {
        let why = self.env.floor.why.get();
        why.map(|why| format!("the run stopped: {why}"))
    }

    /// Whether a large step may start that writes at least `bytes`: with the disk's reserve left, or
    /// the run ends here. Pinned by
    /// `hw01::tests::should_stop_and_clean_up_when_the_disk_would_get_full`.
    ///
    /// # Errors
    /// Why the run ends.
    pub fn room(&self, bytes: u64) -> Result<(), String> {
        if self.env.floor.stops_at(disk::free(&self.run_dir), bytes) {
            return Err(self.stopped_by());
        }
        Ok(())
    }

    /// As [`Self::room`], for a step that begins without a check of its own.
    ///
    /// # Errors
    /// Why the run ends, or that it does already.
    pub fn may_run(&self, bytes: u64) -> Result<(), String> {
        if self.interrupted() {
            return Err(self.stopped_by());
        }
        self.room(bytes)
    }

    /// The flag a child's call is cut short by.
    fn flag(&self) -> &AtomicBool {
        if self.cleaning {
            &self.calm
        } else {
            &self.env.interrupt
        }
    }

    /// Announces `step` to the hook (tests) and stderr.
    pub fn step(&self, step: &str) {
        self.env.tell(step);
        if let Some(hook) = &self.env.hooks.on_step {
            hook(step, &self.home);
        }
    }

    /// Tells the owner `text`, right before it matters: a command that uses `sudo`, a dialog.
    pub fn say(&self, text: &str) {
        self.env.tell(text);
        if let Some(hook) = &self.env.hooks.on_say {
            hook(text);
        }
    }

    /// Appends `entry` to the record and syncs it before the caller creates what it names. A line that
    /// could not be written whole is cut off again, now or before the next one. Pinned by
    /// `hw01::tests::should_write_whole_lines_when_an_earlier_one_was_cut_off`.
    ///
    /// # Errors
    /// The record could not be written: the caller must not create anything.
    pub fn note(&mut self, entry: Entry) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("cannot write the run record: {e}");
        let mut line = serde_json::to_string(&entry).map_err(|e| e.to_string())?;
        line.push('\n');
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(self.run_dir.join("record.jsonl"))
            .map_err(failed)?;
        let written = file
            .set_len(self.recorded)
            .and_then(|()| file.write_all(line.as_bytes()))
            .and_then(|()| file.sync_data());
        if let Err(e) = written {
            let _tried_again_next_time = file.set_len(self.recorded);
            return Err(failed(e));
        }
        self.recorded += line.len() as u64;
        self.record.push(entry);
        Ok(())
    }

    /// The environment every `tart` child gets: the run's home and nothing of the caller's.
    pub fn tart_env(&self) -> Vec<(OsString, OsString)> {
        self.tart_env_at(&self.home)
    }

    fn tart_env_at(&self, home: &Path) -> Vec<(OsString, OsString)> {
        tart_env_at(&self.run_dir, home)
    }

    /// The working directory every `tart` child starts in: the run's own, never the caller's, so
    /// nothing a child writes beside itself lands outside the run directory.
    fn tart_dir(&self) -> PathBuf {
        self.run_dir.join("user")
    }

    /// Refuses unless the home is still the directory this run created.
    fn checked_home(&self) -> Result<(), String> {
        if identity(&self.home) != Some(self.home_id) {
            return Err("refused: the TART_HOME is no longer the one this run created".to_owned());
        }
        private(&self.home)
    }

    /// `tart args…` against the run's home.
    ///
    /// # Errors
    /// The home is not the run's, or `tart` could not start.
    pub fn tart(&self, args: &[&str], deadline: Duration) -> Result<Finished, String> {
        self.tart_call(Call::new(&self.env.tart, args, &self.tart_env(), deadline))
    }

    /// A prepared `tart` call against the run's home.
    ///
    /// # Errors
    /// As [`Self::tart`].
    pub fn tart_call(&self, call: Call) -> Result<Finished, String> {
        self.checked_home()?;
        let mut call = call;
        call.cwd.get_or_insert_with(|| self.tart_dir());
        child::run(&call, self.flag()).map_err(|e| format!("cannot run tart: {e}"))
    }

    /// Notes a second `TART_HOME` of the run, before it is made; it may stay missing.
    ///
    /// # Errors
    /// It is not in the run's directory or on its volume, or could not be recorded.
    pub fn add_home(&mut self, home: &Path) -> Result<(), String> {
        let inside = (self.volumes.iter())
            .chain([&self.run_dir])
            .any(|root| home.starts_with(root) && home != root);
        let plain = home
            .components()
            .all(|c| !matches!(c, std::path::Component::ParentDir));
        if !inside || !plain {
            return Err(format!("refused: {} is not the run's", home.display()));
        }
        self.note(Entry::Home {
            path: home.display().to_string(),
        })?;
        self.homes.push(home.to_path_buf());
        Ok(())
    }

    /// `tart args…` against `home`, one [`Self::add_home`] noted.
    ///
    /// # Errors
    /// It is not one of them, or `tart` could not start.
    pub fn tart_at(&self, home: &Path, args: &[&str]) -> Result<Finished, String> {
        self.at(home, args, SHORT)
    }

    /// `tart args…` against the run's home or one [`Self::add_home`] noted.
    fn at(&self, home: &Path, args: &[&str], deadline: Duration) -> Result<Finished, String> {
        if home == self.home {
            return self.tart(args, deadline);
        }
        if !self.homes.iter().any(|own| own == home) {
            return Err(format!("refused: {} is not the run's", home.display()));
        }
        let mut call = Call::new(&self.env.tart, args, &self.tart_env_at(home), deadline);
        call.cwd = Some(self.tart_dir());
        child::run(&call, self.flag()).map_err(|e| format!("cannot run tart: {e}"))
    }

    /// Runs `call` to its end while `work` is done here; what both came to, and how long the call took.
    pub fn beside<T>(
        &self,
        call: &Call,
        work: impl FnOnce() -> T,
    ) -> ((Result<Finished, String>, Duration), T) {
        let (flag, from) = (self.flag(), Instant::now());
        thread::scope(|scope| {
            let other = scope.spawn(|| (child::run(call, flag), from.elapsed()));
            let done = work();
            let other = match other.join() {
                Ok((ran, took)) => (
                    ran.map_err(|e| format!("{}: {e}", call.program.display())),
                    took,
                ),
                Err(_) => (
                    Err("the call's thread ended early".to_owned()),
                    from.elapsed(),
                ),
            };
            (other, done)
        })
    }

    /// Waits `time`, or until the run is interrupted.
    pub fn wait(&self, time: Duration) {
        let until = Instant::now() + time;
        while !self.interrupted() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            thread::sleep(left.min(Duration::from_millis(100)));
        }
    }

    /// Notes the volume the run mounts, from `image`, before it is mounted; where it will be.
    ///
    /// # Errors
    /// Something is there already, or it could not be recorded.
    pub fn add_volume(&mut self, image: &Path) -> Result<PathBuf, String> {
        let name = format!("{VOLUME_PREFIX}{}", self.env.run_id);
        let mount = self.env.volumes.join(name);
        if mount.symlink_metadata().is_ok() {
            return Err(format!("{} is there already", mount.display()));
        }
        self.note(Entry::Volume {
            mount: mount.display().to_string(),
            image: image.display().to_string(),
        })?;
        self.volumes.push(mount.clone());
        Ok(mount)
    }

    /// `tart get <name> --format json`: (MAC, running), `None` when Tart says it does not exist.
    ///
    /// # Errors
    /// Another failure, or an answer that is not the expected JSON.
    pub fn inspect(&self, name: &str) -> Result<Option<(String, bool)>, String> {
        self.inspect_at(&self.home, name)
    }

    fn inspect_at(&self, home: &Path, name: &str) -> Result<Option<(String, bool)>, String> {
        let done = self.tart_at(home, &["get", name, "--format", "json"])?;
        if !done.ok() {
            if is_missing_vm(&done, name) {
                return Ok(None);
            }
            return Err(done.summary());
        }
        let info = json(&done).ok_or("tart get printed no JSON")?;
        let mac = info["MACAddress"]
            .as_str()
            .ok_or("tart get printed no MACAddress")?
            .to_ascii_lowercase();
        Ok(Some((mac, info["Running"].as_bool().unwrap_or(false))))
    }

    /// Records the MAC `name` has now.
    ///
    /// # Errors
    /// It could not be read or recorded.
    pub fn note_mac(&mut self, name: &str) -> Result<String, String> {
        let (mac, _) = self.inspect(name)?.ok_or("the VM is gone")?;
        self.note(Entry::VmMac {
            name: name.to_owned(),
            mac: mac.clone(),
        })?;
        Ok(mac)
    }

    /// Records `name`, then `tart clone <source> <name>`, then its MAC.
    ///
    /// # Errors
    /// The record, the clone or the MAC read failed (the clone's exit summary).
    pub fn clone_vm(
        &mut self,
        source: &str,
        name: &str,
        extra: &[&str],
    ) -> Result<Finished, String> {
        self.note(Entry::Vm {
            name: name.to_owned(),
        })?;
        let mut args = vec!["clone", source, name];
        args.extend_from_slice(extra);
        let done = self.tart(&args, CLONE)?;
        if !done.ok() {
            return Err(format!("tart clone {}", done.summary()));
        }
        self.note_mac(name)?;
        Ok(done)
    }

    /// `tart set <name> --random-mac`, then records the new MAC.
    ///
    /// # Errors
    /// The set or the read failed.
    pub fn random_mac(&mut self, name: &str) -> Result<String, String> {
        let done = self.tart(&["set", name, "--random-mac"], SHORT)?;
        if !done.ok() {
            return Err(format!("tart set --random-mac {}", done.summary()));
        }
        self.note_mac(name)
    }

    /// Records `reference`, then `tart pull` it.
    ///
    /// # Errors
    /// The record failed or Tart could not start.
    pub fn pull(&mut self, reference: &str, insecure: bool) -> Result<Finished, String> {
        let pinned = [&self.pins.linux, &self.pins.macos];
        // one that an earlier run kept is not downloaded again
        let size = pinned
            .iter()
            .find(|image| image.reference() == reference)
            .filter(|_| !self.images().contains(&reference.to_owned()));
        self.room(size.map_or(0, |image| image.size_bytes))?;
        self.note(Entry::Image {
            reference: reference.to_owned(),
        })?;
        let mut args = vec!["pull", reference];
        let mut deadline = TRANSFER;
        if insecure {
            args.push("--insecure");
            deadline = LOOPBACK;
        }
        self.tart(&args, deadline)
    }

    /// Starts `tart run --no-graphics <name>` as this run's child (recorded first) and waits for
    /// Tart to list it running; returns the child's pid.
    ///
    /// # Errors
    /// It could not start, exited, or was not listed running within [`BOOT`].
    pub fn boot(&mut self, name: &str) -> Result<u32, String> {
        self.checked_home()?;
        self.boot_at(&self.home.clone(), name)
    }

    /// The same in `home`, one [`Self::add_home`] noted.
    ///
    /// # Errors
    /// As [`Self::boot`].
    pub fn boot_at(&mut self, home: &Path, name: &str) -> Result<u32, String> {
        let id = u32::try_from(self.record.len()).unwrap_or(u32::MAX);
        self.note(Entry::Process {
            id,
            what: format!("tart run {name}"),
        })?;
        let log = self.run_dir.join("logs").join(format!("{name}.log"));
        let child = child::spawn(
            &self.env.tart,
            &["run", "--no-graphics", name],
            &self.tart_env_at(home),
            &log,
            &self.tart_dir(),
        )
        .map_err(|e| format!("cannot start tart run: {e}"))?;
        let pid = child.id();
        self.children.insert(id, child);
        let seen = child::seen(&self.env.ps, pid);
        self.note(Entry::ProcessPid { id, pid, seen })?;
        let started = Instant::now();
        loop {
            if let Ok(Some((_, true))) = self.inspect_at(home, name) {
                return Ok(pid);
            }
            let exited = self
                .children
                .get_mut(&id)
                .and_then(|c| c.try_wait().ok().flatten());
            if let Some(status) = exited {
                return Err(format!("tart run exited before the VM ran ({status})"));
            }
            if self.interrupted() || started.elapsed() > BOOT {
                return Err("the VM was not listed running in time".to_owned());
            }
            thread::sleep(Duration::from_millis(500));
        }
    }

    /// Waits until `tart exec <name> true` answers 0: the guest agent is up.
    ///
    /// # Errors
    /// It did not within [`BOOT`].
    pub fn wait_guest(&self, name: &str) -> Result<(), String> {
        self.wait_guest_at(&self.home, name)
    }

    /// The same in `home`.
    ///
    /// # Errors
    /// As [`Self::wait_guest`].
    pub fn wait_guest_at(&self, home: &Path, name: &str) -> Result<(), String> {
        self.first_answer(home, name, Duration::from_secs(2), &mut Vec::new())
    }

    /// The same, asked `every` so often; each other answer goes to `refusals`, once.
    ///
    /// # Errors
    /// As [`Self::wait_guest`].
    pub fn wait_guest_noting(
        &self,
        name: &str,
        every: Duration,
        refusals: &mut Vec<Finished>,
    ) -> Result<(), String> {
        self.first_answer(&self.home, name, every, refusals)
    }

    fn first_answer(
        &self,
        home: &Path,
        name: &str,
        every: Duration,
        refusals: &mut Vec<Finished>,
    ) -> Result<(), String> {
        let started = Instant::now();
        let mut last = String::new();
        while started.elapsed() < BOOT && !self.interrupted() {
            let done = self.at(home, &["exec", name, "true"], Duration::from_secs(30))?;
            if done.ok() {
                return Ok(());
            }
            last = done.summary();
            if !refusals.contains(&done) {
                refusals.push(done);
            }
            self.wait(every);
        }
        Err(format!("the guest agent did not answer: {last}"))
    }

    /// `tart stop <name>`, then waits for this run's `tart run` of it to exit.
    ///
    /// # Errors
    /// The stop failed.
    pub fn halt(&mut self, name: &str) -> Result<Finished, String> {
        self.halt_at(&self.home.clone(), name)
    }

    /// The same in `home`. Pinned by
    /// `hw01::tests::should_stop_the_vm_in_the_renamed_home_when_ctrl_c_comes_after_the_renaming`.
    ///
    /// # Errors
    /// As [`Self::halt`].
    pub fn halt_at(&mut self, home: &Path, name: &str) -> Result<Finished, String> {
        let done = self.tart_at(home, &["stop", name, "--timeout", "60"])?;
        if !done.ok() && self.interrupted() {
            // no stop may start any more, and without one its `tart run` would only be killed: the
            // cleanup stops the VM first
            return Err(format!("tart stop {}", done.summary()));
        }
        let what = format!("tart run {name}");
        let ids: Vec<u32> = self
            .record
            .iter()
            .filter_map(|e| match e {
                Entry::Process { id, what: w } if *w == what => Some(*id),
                _ => None,
            })
            .collect();
        for id in ids {
            self.reap(id, Duration::from_secs(60));
        }
        if done.ok() {
            Ok(done)
        } else {
            Err(format!("tart stop {}", done.summary()))
        }
    }

    /// Waits up to `grace` for child `id` to exit, then kills its group. Only a child this run
    /// still holds a handle to: never a pid it did not start.
    fn reap(&mut self, id: u32, grace: Duration) -> bool {
        let Some(child) = self.children.get_mut(&id) else {
            return true;
        };
        let started = Instant::now();
        while started.elapsed() < grace {
            if let Ok(Some(_)) = child.try_wait() {
                self.children.remove(&id);
                return true;
            }
            thread::sleep(Duration::from_millis(100));
        }
        child::kill_group(child);
        self.children.remove(&id);
        true
    }

    /// The pid of the live child `tart run <name>`, if this run holds one.
    pub fn run_pid(&mut self, name: &str) -> Option<u32> {
        let what = format!("tart run {name}");
        let id = self.record.iter().rev().find_map(|e| match e {
            Entry::Process { id, what: w } if *w == what => Some(*id),
            _ => None,
        })?;
        let child = self.children.get_mut(&id)?;
        match child.try_wait() {
            Ok(None) => Some(child.id()),
            _ => None,
        }
    }

    /// A user-environment call (`cargo`, `security`, `sudo`): the caller's few variables, not
    /// the run's home; run in the checkout.
    pub fn user_call(&self, program: &Path, args: &[&str], deadline: Duration) -> Call {
        let mut call = Call::new(program, args, &self.env.user_env, deadline);
        call.cwd = Some(self.env.repo.clone());
        call
    }

    /// Runs a prepared user-environment call.
    ///
    /// # Errors
    /// The program could not start.
    pub fn run(&self, call: &Call) -> Result<Finished, String> {
        if !self.cleaning {
            self.room(0)?;
        }
        child::run(call, self.flag())
            .map_err(|e| format!("cannot run {}: {e}", call.program.display()))
    }

    /// As [`Self::run`], for a contract suite: before it is asked to end, the record gets every
    /// process below it, so that a later cleanup knows them, also when a second Ctrl-C ends this
    /// program meanwhile. Pinned by
    /// `hw01::tests::should_finish_the_job_when_a_second_ctrl_c_ended_the_run_that_ended_a_suite`.
    ///
    /// # Errors
    /// The program could not start.
    pub fn run_suite(&mut self, call: &Call) -> Result<Finished, String> {
        self.room(0)?;
        let env = self.env;
        let mut call = call.clone();
        call.ps.clone_from(&env.ps);
        let done = child::run_noting(&call, &env.interrupt, &mut |below| self.note_below(below))
            .map_err(|e| format!("cannot run {}: {e}", call.program.display()))?;
        for process in &done.survivors {
            self.env.tell(&format!(
                "process {} did not end with it, the cleanup looks again: {}",
                process.pid, process.command
            ));
        }
        Ok(done)
    }

    fn note_below(&mut self, below: Option<&[Process]>) {
        let entries = below.map_or_else(
            || vec![Entry::BelowUnknown],
            |below| {
                let entry = |process: &Process| Entry::Below {
                    process: process.clone(),
                };
                below.iter().map(entry).collect()
            },
        );
        for entry in entries {
            self.note_or_keep(entry);
        }
        self.step("end-suite");
    }

    /// Notes `entry`; where the record cannot be written, this run's own cleanup still knows it. Pinned
    /// by `hw01::tests::service::should_know_a_process_when_the_record_cannot_be_written`.
    pub fn note_or_keep(&mut self, entry: Entry) {
        if let Err(why) = self.note(entry.clone()) {
            self.env
                .tell(&format!("{why}: only this run's own cleanup knows of it"));
            self.record.push(entry);
        }
    }

    /// What is said at the end of the processes in [`Self::loose`] that still run.
    pub fn still_loose(&self) -> Vec<String> {
        let runs = child::alive(&self.env.ps, &self.loose);
        // one that `ps` does not show for want of an answer may still run
        let runs = runs.as_ref().unwrap_or(&self.loose);
        runs.iter().map(service::left_its_group).collect()
    }

    /// The local VMs Tart lists in `home` (the run's own, or one of its contract worlds'), by
    /// name, and whether each runs.
    ///
    /// # Errors
    /// Tart did not say.
    fn listed_in(&self, home: &Path) -> Result<Vec<(String, bool)>, String> {
        let mut call = Call::new(
            &self.env.tart,
            &["list", "--format", "json", "--source", "local"],
            &self.tart_env_at(home),
            SHORT,
        );
        call.cwd = Some(self.tart_dir());
        let done = child::run(&call, self.flag()).map_err(|e| e.to_string())?;
        let listed = done.ok().then(|| json(&done)).flatten();
        let listed = listed.as_ref().and_then(Value::as_array);
        listed
            .and_then(|vms| {
                vms.iter()
                    .map(|vm| Some((vm["Name"].as_str()?.to_owned(), vm["Running"].as_bool()?)))
                    .collect()
            })
            .ok_or_else(|| format!("tart list: {}", done.summary()))
    }

    /// `path` as the report names it.
    fn in_the_run(&self, path: &Path) -> String {
        let below = path.strip_prefix(&self.run_dir).unwrap_or(path);
        format!("$RUN/{}", below.display())
    }

    /// Why the run's folder stays although everything was tried: a VM or a program of the run runs on
    /// in it, or Tart did not say whether one does. A folder that is deleted under a VM leaves it
    /// running where nobody finds it. Pinned by
    /// `hw01::tests::should_keep_the_folder_when_a_home_cannot_be_listed` and
    /// `hw01::tests::should_know_a_survivor_by_its_start_when_the_record_names_it`; that a process that
    /// holds a VM is named without a `kill`, by
    /// `hw01::tests::should_not_say_to_kill_a_process_when_it_holds_a_vm`.
    fn still_used(&self, homes: &[PathBuf]) -> Vec<String> {
        let mut why = Vec::new();
        for home in homes {
            let (place, of) = (self.in_the_run(home), home.display());
            match self.listed_in(home) {
                Ok(vms) => why.extend(vms.iter().filter(|(_, running)| *running).map(|(vm, _)| {
                    format!("vm {vm} in {place} still runs: `TART_HOME='{of}' tart stop {vm}`")
                })),
                Err(said) => why.push(format!(
                    "the VMs in {place} could not be listed ({said}): see whether one runs with \
                     `TART_HOME='{of}' tart list`, and stop it"
                )),
            }
        }
        let ours: Vec<Process> = (self.record.iter())
            .filter_map(|entry| match entry {
                Entry::Below { process } => Some(process.clone()),
                Entry::ProcessPid { seen, .. } => seen.clone(),
                _ => None,
            })
            .collect();
        // a program whose VM was just stopped has a moment to end
        let asked = Instant::now();
        let mut alive = child::alive(&self.env.ps, &ours);
        while alive.as_ref().is_some_and(|alive| !alive.is_empty()) && asked.elapsed() < STOPPED {
            thread::sleep(Duration::from_millis(100));
            alive = child::alive(&self.env.ps, &ours);
        }
        match alive {
            Some(alive) => why.extend(alive.iter().map(|process| {
                let (pid, command) = (process.pid, &process.command);
                if child::holds_a_vm(process) {
                    format!(
                        "process {pid} still runs and holds a VM: {command}. It was sent no signal, \
                         which would cut the VM's power: stop the VM with `tart stop`, as said \
                         above, and it ends"
                    )
                } else if ours.iter().any(|started| child::same(started, process)) {
                    format!("process {pid} still runs: {command}. End it: `kill {pid}`")
                } else {
                    format!(
                        "process {pid} has the number and the start of one this run started, and is \
                         now: {command}. It was sent no signal; see whether it is the run's"
                    )
                }
            })),
            None => why.push(
                "`ps` does not answer, so whether a program of this run still runs is not known"
                    .to_owned(),
            ),
        }
        if self.record.contains(&Entry::BelowUnknown) {
            why.push(
                "`ps` did not say what a contract suite had started when it was ended: see whether \
                 a `tart` of it still runs"
                    .to_owned(),
            );
        }
        why
    }

    /// `tart args…` against `home`, one of the run's own homes.
    fn tart_in(&self, home: &Path, args: &[&str]) -> bool {
        let mut call = Call::new(&self.env.tart, args, &self.tart_env_at(home), SHORT);
        call.cwd = Some(self.tart_dir());
        child::run(&call, self.flag()).is_ok_and(|d| d.ok())
    }

    /// The user's keychain search list, as `security list-keychains -d user` prints it.
    pub fn search_list(&self, security: &Path) -> Result<Vec<String>, String> {
        let done = self.run(&self.user_call(security, &["list-keychains", "-d", "user"], SHORT))?;
        if !done.ok() {
            return Err(format!("security list-keychains: {}", done.summary()));
        }
        Ok(done
            .out()
            .lines()
            .map(|l| l.trim().trim_matches('"').to_owned())
            .filter(|l| !l.is_empty())
            .collect())
    }

    /// Unloads and deletes mayfly's own service, if this run installed it; what of it is left. Asked
    /// again it finds nothing.
    pub fn remove_service(&self) -> service::Left {
        let made = self.record.iter().rev().find_map(|entry| match entry {
            Entry::Service { made } => Some(made),
            _ => None,
        });
        made.map_or_else(service::Left::default, |made| {
            service::remove(self.env, &self.run_dir, Some(made))
        })
    }

    /// Deletes exactly what the record names, newest first; then stops and deletes what a
    /// contract suite left in the run's own homes (reported, since the record does not name it),
    /// then removes the run directory. With `keep_images` the pinned images that were pulled stay,
    /// and the directory with them, for the next run; the whole directory stays while its disk image is
    /// attached. A path in the record that no run writes is left alone. Returns what it could not
    /// delete, and what it found unrecorded. Pinned by
    /// `hw01::tests::should_touch_nothing_foreign_when_the_record_names_it`.
    pub fn cleanup(&mut self, keep_images: bool) -> Vec<String> {
        self.cleaning = true;
        self.step("cleanup");
        let mut leftovers = Vec::new();
        let entries: Vec<Entry> = self.record.iter().rev().cloned().collect();
        let service::Left { mut in_use, other } = self.remove_service();
        leftovers.extend(other);
        for entry in &entries {
            if let Entry::VmJob { label } = entry {
                if !service::is_vm_label(label) {
                    leftovers.push(format!("job {label}: no run made it; left alone"));
                } else if let Err(why) = service::unload_vm_job(self.env, label) {
                    in_use.push(why);
                }
            }
            if let Entry::LaunchDaemon { label, plist } = entry {
                let own = label.strip_prefix("dev.mayfly.hw01.").is_some_and(|id| {
                    is_run_id(id) && (plist, label) == (&daemon(id).0, &daemon(id).1)
                });
                if !own {
                    leftovers.push(format!("LaunchDaemon {plist}: no run made it; left alone"));
                    continue;
                }
                let _out = self.sudo_n(&["launchctl", "bootout", &format!("system/{label}")]);
                if Path::new(plist).exists() && !self.sudo_n(&["rm", "-f", plist]) {
                    leftovers.push(format!(
                        "LaunchDaemon {label}: sudo launchctl bootout system/{label}; sudo rm -f {plist}"
                    ));
                }
            }
        }
        let last_mac = |record: &[Entry], name: &str| {
            record.iter().rev().find_map(|e| match e {
                Entry::VmMac { name: n, mac } if n == name => Some(mac.clone()),
                _ => None,
            })
        };
        let vms: Vec<String> = entries
            .iter()
            .filter_map(|e| match e {
                Entry::Vm { name } => Some(name.clone()),
                _ => None,
            })
            .collect();
        // What outlived a suite may still write into the run's folder.
        let below: Vec<Process> = entries
            .iter()
            .filter_map(|e| match e {
                Entry::Below { process } => Some(process.clone()),
                _ => None,
            })
            .collect();
        child::end(&self.env.ps, &below, child::END);
        // Stop each recorded VM that runs, then wait for this run's `tart run` children.
        for name in &vms {
            if let Ok(Some((mac, true))) = self.inspect(name)
                && last_mac(&self.record, name).is_none_or(|recorded| recorded == mac)
            {
                let _stopped = self.tart(&["stop", name, "--timeout", "30"], SHORT);
            }
        }
        // one that may not be asked is said below, where the folder stays for it
        for home in further_homes(&self.run_dir).unwrap_or_default() {
            let listed = self.listed_in(&home).unwrap_or_default();
            for (name, _) in listed.iter().filter(|(_, running)| *running) {
                let _stopped = self.tart_in(&home, &["stop", name, "--timeout", "30"]);
            }
        }
        let ids: Vec<u32> = self.children.keys().copied().collect();
        for id in ids {
            self.reap(id, Duration::from_secs(30));
        }
        for entry in &entries {
            // one that `ps` showed is looked for by more than its number, below
            if let Entry::ProcessPid {
                pid, seen: None, ..
            } = entry
                && let Some(now) = child::seen(&self.env.ps, *pid)
            {
                leftovers.push(format!(
                    "process {pid} runs: {}. This run started one of that number; whether it is still \
                     that one is not known",
                    now.command
                ));
            }
        }
        for name in &vms {
            // The MAC is read again right before the delete: a VM whose MAC is not the last one
            // recorded is not this run's.
            match self.inspect(name) {
                Ok(None) => {}
                Ok(Some((mac, _))) if last_mac(&self.record, name).is_some_and(|r| r != mac) => {
                    leftovers.push(format!(
                        "vm {name}: its MAC is not the one recorded; left in place"
                    ));
                }
                Ok(Some(_)) => {
                    if !self
                        .tart(&["delete", name], SHORT)
                        .as_ref()
                        .is_ok_and(Finished::ok)
                    {
                        leftovers.push(format!("vm {name}: tart delete failed"));
                    }
                }
                Err(why) => leftovers.push(format!("vm {name}: cannot be read ({why})")),
            }
        }
        let kept: Vec<Entry> = if keep_images {
            self.pinned_images()
        } else {
            Vec::new()
        };
        for entry in entries.iter().filter(|entry| !kept.contains(entry)) {
            if let Entry::Image { reference } = entry {
                // Already gone (a link deleted with its entry, a refused pull) is fine.
                let _deleted = self.tart(&["delete", reference], SHORT);
            }
        }
        if let Some(security) = self.env.security.clone() {
            for entry in &entries {
                match entry {
                    Entry::SearchList { original, added } => {
                        // Restored only if nobody changed it since: exactly the original plus ours.
                        let mut expected = original.clone();
                        expected.push(added.clone());
                        let same = |a: &String, b: &String| {
                            a == b
                                || Path::new(a).canonicalize().ok().is_some_and(|ca| {
                                    Path::new(b).canonicalize().ok().as_ref() == Some(&ca)
                                })
                        };
                        let current = self.search_list(&security);
                        let unchanged = current.as_ref().is_ok_and(|c| {
                            c.len() == expected.len()
                                && c.iter().zip(&expected).all(|(a, b)| same(a, b))
                        });
                        if !unchanged {
                            leftovers.push(format!(
                                "the keychain search list changed during the run; it was left as it \
                                 is: remove {added} with `security list-keychains -d user -s <the others>`"
                            ));
                            continue;
                        }
                        let mut args = vec!["list-keychains", "-d", "user", "-s"];
                        args.extend(original.iter().map(String::as_str));
                        let restored = self.run(&self.user_call(&security, &args, SHORT));
                        if !restored.is_ok_and(|d| d.ok()) {
                            leftovers.push("the keychain search list was not restored".to_owned());
                        }
                    }
                    Entry::Keychain { path } if Path::new(path) != self.run_dir.join(KEYCHAIN) => {
                        leftovers.push(format!("keychain {path}: not the run's; left alone"));
                    }
                    Entry::Keychain { path } => {
                        let deleted =
                            self.run(&self.user_call(&security, &["delete-keychain", path], SHORT));
                        if !deleted.is_ok_and(|d| d.ok()) && Path::new(path).exists() {
                            leftovers.push(format!("keychain {path}"));
                        }
                    }
                    _ => {}
                }
            }
        }
        for entry in &entries {
            if let Entry::PrivilegedDir { path } = entry {
                let exact = path.starts_with(PRIVILEGED_PREFIX) && !path.contains("..");
                if exact && Path::new(path).exists() && !self.sudo_n(&["rm", "-rf", path]) {
                    leftovers.push(format!("directory {path}: sudo rm -rf {path}"));
                }
            }
        }
        let mut attached = false;
        for entry in &entries {
            if let Entry::Volume { mount, image } = entry {
                match volume::unmount(self.env, &self.run_dir, Path::new(mount), Path::new(image)) {
                    Left::Nothing => {}
                    Left::Something(what) => leftovers.push(what),
                    Left::Attached(what) => {
                        attached = true;
                        leftovers.push(what);
                    }
                }
            }
        }
        // What a contract suite left in the run's own homes: the record cannot name it, the
        // home is the run's, so it is stopped and deleted, and reported.
        let mut homes = Vec::new();
        if self.checked_home().is_ok() {
            let (worlds, foreign) = own_homes(&self.run_dir);
            leftovers.extend(foreign.iter().map(|place| {
                format!(
                    "{}: not a folder a run makes; nothing was deleted through it",
                    place.display()
                )
            }));
            homes.extend(std::iter::once(self.home.clone()).chain(worlds));
            for home in &homes {
                // a home that is not listed is said below
                for (name, running) in self.listed_in(home).unwrap_or_default() {
                    if running {
                        let _stopped = self.tart_in(home, &["stop", &name, "--timeout", "30"]);
                    }
                    let deleted = self.tart_in(home, &["delete", &name]);
                    let place = self.in_the_run(home);
                    leftovers.push(format!(
                        "vm {name} in {place}: not in the record (a contract suite left it); {}",
                        if deleted {
                            "stopped and deleted"
                        } else {
                            "could not be deleted"
                        }
                    ));
                }
            }
        }
        self.registry = None;
        self.step("remove-run-dir");
        if attached {
            leftovers.push(format!(
                "run directory {}: it stays while its disk image is attached",
                self.run_dir.display()
            ));
            return leftovers;
        }
        // the others never had a running VM, and Tart may refuse to list one that was renamed
        let further = further_homes(&self.run_dir);
        homes.extend(
            (further.iter().flatten())
                .filter(|home| RUNNING.iter().any(|name| home.ends_with(name)))
                .cloned(),
        );
        in_use.extend(self.still_used(&homes));
        in_use.extend(further.err());
        if !in_use.is_empty() {
            leftovers.extend(in_use);
            // a service that is still there would start its VM again
            let daemon = |e: &Entry| matches!(e, Entry::LaunchDaemon { plist, .. } if Path::new(plist).exists());
            let again = service::starts_again(self.env, &self.run_dir);
            let way_out = if again || entries.iter().any(daemon) {
                String::new()
            } else {
                format!(
                    ". If that still does not work after a restart of the Mac, nothing of this run \
                     runs any more: delete the folder {}",
                    quoted(&self.run_dir)
                )
            };
            leftovers.push(format!(
                "run directory {}: it stays until that is done; then `cargo xtask hw01 --cleanup`\
                 {way_out}",
                self.run_dir.display()
            ));
            return leftovers;
        }
        if !kept.is_empty() {
            match self.keep(&kept) {
                Ok(()) => return leftovers,
                Err(why) => leftovers.push(format!("the images could not be kept: {why}")),
            }
        }
        if let Err(err) = fs::remove_dir_all(&self.run_dir) {
            leftovers.push(format!("run directory {}: {err}", self.run_dir.display()));
        }
        remove_run_dir(self.env, &self.run_dir);
        last::forget(&self.env.last, &self.run_dir);
        leftovers
    }

    /// The images Tart lists in the run's home; none when it does not answer.
    pub fn images(&self) -> Vec<String> {
        let listed = self.tart(&["list", "--source", "oci", "--format", "json"], SHORT);
        let listed = listed.ok().and_then(|done| json(&done));
        let images = listed.as_ref().and_then(Value::as_array);
        let names = images.into_iter().flatten().map(|image| &image["Name"]);
        names.filter_map(Value::as_str).map(str::to_owned).collect()
    }

    /// The record's entries of the images `images.toml` pins, each once, as far as Tart still lists
    /// them.
    fn pinned_images(&self) -> Vec<Entry> {
        let listed = self.images();
        [&self.pins.linux, &self.pins.macos]
            .map(super::pins::Image::reference)
            .into_iter()
            .filter(|reference| listed.contains(reference))
            .map(|reference| Entry::Image { reference })
            .filter(|entry| self.record.contains(entry))
            .collect()
    }

    /// Leaves `images` and their home in the run directory, and nothing else of the run.
    fn keep(&self, images: &[Entry]) -> Result<(), String> {
        let failed = |e: std::io::Error| e.to_string();
        for entry in fs::read_dir(&self.run_dir).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let name = entry.file_name();
            if ["home", LOCK, "record.jsonl"]
                .iter()
                .any(|own| name == *own)
            {
                continue;
            }
            if entry.file_type().map_err(failed)?.is_dir() {
                fs::remove_dir_all(entry.path()).map_err(failed)?;
            } else {
                fs::remove_file(entry.path()).map_err(failed)?;
            }
        }
        let lines: Result<Vec<String>, _> = images.iter().map(serde_json::to_string).collect();
        let lines = lines.map_err(|e| e.to_string())?.join("\n");
        last::replace(
            &self.run_dir.join("record.jsonl"),
            format!("{lines}\n").as_bytes(),
        )?;
        let kept = Last {
            run_dir: self.run_dir.clone(),
            kept: true,
        };
        last::save(&self.env.last, &kept)
    }

    /// `sudo -n args…` while cleaning up, said first; whether it ran and exited 0.
    fn sudo_n(&self, args: &[&str]) -> bool {
        let Some(sudo) = &self.env.sudo else {
            return false;
        };
        self.say(&format!("sudo, to clean up: {}", args.join(" ")));
        let mut all = vec!["-n"];
        all.extend_from_slice(args);
        self.run(&Call::new(sudo, &all, &self.env.user_env, SHORT))
            .is_ok_and(|d| d.ok())
    }
}

#[cfg(test)]
mod tests {
    use super::{Finished, is_missing_vm, locked, remove_empty};

    fn answered(code: i32, stderr: &str) -> Finished {
        Finished {
            code: Some(code),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
            timed_out: false,
            interrupted: false,
            survivors: Vec::new(),
        }
    }

    #[test]
    fn should_give_the_lock_back_when_a_copy_of_its_file_is_still_open() {
        // given: a copy, as a child has between its fork and its exec
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = locked(dir.path()).expect("free");
        let _copy = lock.0.try_clone().expect("a copy");
        let while_held = locked(dir.path()).map(|_| ());

        // when
        drop(lock);

        // then
        assert!(while_held.is_err_and(|e| e.contains("still going")));
        assert!(locked(dir.path()).is_ok());
    }

    #[test]
    fn should_remove_no_file_when_an_empty_folder_is_removed() {
        // given
        let dir = tempfile::tempdir().expect("tempdir");
        let empty = dir.path().join("empty");
        let holding = dir.path().join("holding");
        std::fs::create_dir_all(empty.join("cache/a")).expect("folders");
        std::fs::create_dir_all(holding.join("cache")).expect("folders");
        std::fs::write(holding.join("vm"), "x").expect("a file");

        let elsewhere = dir.path().join("elsewhere");
        let link = dir.path().join("link");
        std::fs::create_dir_all(elsewhere.join("empty")).expect("folders");
        std::os::unix::fs::symlink(&elsewhere, &link).expect("a link");

        // when
        remove_empty(&link);
        remove_empty(&empty);
        remove_empty(&holding);

        // then
        assert!(!empty.exists());
        assert!(elsewhere.join("empty").is_dir(), "not through a link");
        assert!(holding.join("vm").is_file());
    }

    #[test]
    fn should_read_a_missing_vm_only_when_the_raw_answer_is_exact() {
        // given
        let exact = "the specified VM \"mf-a\" does not exist";
        let looser = [
            answered(2, &format!("{exact}\n\n")),
            answered(2, &format!(" {exact}\n")),
            answered(2, &format!("{exact} \n")),
            answered(2, &format!("{exact}\r\n")),
            answered(2, &format!("Error: {exact}\n")),
            answered(1, &format!("{exact}\n")),
            answered(2, "the specified VM \"mf-b\" does not exist\n"),
        ];

        // when
        let read: Vec<bool> = looser.iter().map(|d| is_missing_vm(d, "mf-a")).collect();

        // then: Tart's line with or without its one line break, and nothing else
        assert!(is_missing_vm(&answered(2, &format!("{exact}\n")), "mf-a"));
        assert!(is_missing_vm(&answered(2, exact), "mf-a"));
        assert_eq!(read, vec![false; looser.len()]);
    }
}
