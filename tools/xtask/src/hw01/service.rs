//! The first half of the part `service`: mayfly's own service, installed for this user by `mayfly
//! service install` as anybody would, started, ended and started again by launchd, and uninstalled
//! (OPS-01, ADR 0095); and a VM whose launchd job is unloaded (ADR 0037).
//!
//! The job's name and its files are the ones a real installation has, so the part refuses to start
//! where any of them exists ([`free`]), and takes back only what the run's record names and what is
//! still the run's by its content ([`remove`]): the plist and mayfly's own notes name the run's
//! folder, whose name holds a random word.

use std::fmt::Write as _;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::child::{self, Call, Finished, Process};
use crate::guest_launcher::LIST;

use super::Env;
use super::checks::{after, text, unexpected};
use super::host::{NO_SUCH_JOB, cargo};
use super::launcher::Launchers;
use super::report::CheckResult;
use super::session::{BOOT, Entry, SHORT, Session, daemon, is_run_id, mkdir_private, quoted};

/// The name of mayfly's job. Pinned by
/// `tests::should_name_the_job_as_mayfly_does_when_the_part_installs_it`.
pub const LABEL: &str = "io.github.pzmi.mayfly";

/// The folder of this half in the run's: short, because the path of a socket is.
pub const FOLDER: &str = "svc";

/// Where `mayflyd` looks for the guests' launchers, from the folder above its own.
const LAUNCHERS: &str = "libexec/mayfly/guest";

/// How long launchd may take to start `mayflyd` again: more than three of its pauses of 30 s.
const AGAIN: Duration = Duration::from_secs(100);

/// How long an unloaded job may take to be gone: more than its `ExitTimeOut` of 45 s.
const GONE: Duration = Duration::from_secs(60);

/// How long `mayfly service` may take: it waits for a job to end, and for a daemon to answer.
const SERVICE: Duration = Duration::from_secs(300);

/// Between two looks.
const LOOK: Duration = Duration::from_millis(500);

/// Everything a check of this half answers to.
const TASK: &str = "OPS-01";

/// The user's folders and files a service has.
struct Places {
    agents: PathBuf,
    notes: PathBuf,
    logs: PathBuf,
}

impl Places {
    fn of(env: &Env) -> Option<Self> {
        let library = Path::new(env.identity.home.as_ref()?).join("Library");
        Some(Self {
            agents: library.join("LaunchAgents"),
            notes: library.join("Application Support").join("mayfly"),
            logs: library.join("Logs").join("mayfly"),
        })
    }

    fn plist(&self) -> PathBuf {
        self.agents.join(format!("{LABEL}.plist"))
    }

    fn record(&self) -> PathBuf {
        self.notes.join("service.json")
    }

    /// The plist and mayfly's notes, each also as it is while it is written: whatever is the run's
    /// names the run's folder. Together with [`Self::nameless`] it is all the service leaves in the home
    /// folder, which
    /// `crates/mayfly-cli/tests/service.rs::should_leave_only_the_files_hw01_removes_when_the_service_is_gone`
    /// pins: a file added there is added here and in `doc/hw01.md`.
    fn named(&self) -> [PathBuf; 6] {
        let (plist, record) = (self.plist(), self.record());
        let places = self.notes.join("places.json");
        [
            plist.with_extension("mayfly-new"),
            record.with_extension("mayfly-new"),
            places.with_extension("mayfly-new"),
            plist,
            record,
            places,
        ]
    }

    fn log(&self) -> PathBuf {
        self.logs.join("mayflyd.log")
    }

    /// The files that do not say whose they are.
    fn nameless(&self) -> [PathBuf; 2] {
        [self.notes.join("places.lock"), self.log()]
    }

    fn all(&self) -> impl Iterator<Item = PathBuf> {
        self.named().into_iter().chain(self.nameless())
    }

    fn folders(&self) -> [&PathBuf; 3] {
        [&self.agents, &self.notes, &self.logs]
    }
}

/// What launchd says of a job of this user.
pub enum Job {
    /// It holds none of the name.
    None,
    /// It holds one, and this is what it prints of it.
    Loaded(String),
    /// It did not say.
    Unknown(String),
}

fn target(label: &str) -> String {
    format!("{}/{label}", domain())
}

fn domain() -> String {
    format!("gui/{}", rustix::process::getuid().as_raw())
}

/// `launchctl args…`, to its end whatever else goes on.
fn launchctl(env: &Env, args: &[&str]) -> Result<Finished, String> {
    let program = (env.launchctl.as_ref()).ok_or("no launchctl: not macOS")?;
    child::run(
        &Call::new(program, args, &env.user_env, SHORT),
        &AtomicBool::new(false),
    )
    .map_err(|e| format!("cannot run launchctl: {e}"))
}

fn job(env: &Env, label: &str) -> Job {
    match launchctl(env, &["print", &target(label)]) {
        Ok(done) if done.ok() => Job::Loaded(done.out()),
        Ok(done) if done.code == Some(NO_SUCH_JOB) => Job::None,
        Ok(done) => Job::Unknown(format!("launchctl print: {}", done.summary())),
        Err(why) => Job::Unknown(why),
    }
}

/// Whether nothing of mayfly's service is here. Pinned by
/// `hw01::tests::service::should_refuse_the_service_when_anything_of_a_real_one_is_there`.
///
/// # Errors
/// What is, and what can be done.
pub fn free(env: &Env) -> Result<(), String> {
    let places =
        Places::of(env).ok_or("HOME is not set, so where the service goes is not known")?;
    let there = places.all().find(|path| path.symlink_metadata().is_ok());
    let there = there.map(|path| format!("{} is there", path.display()));
    let found = there.or_else(|| match job(env, LABEL) {
        Job::None => None,
        Job::Loaded(_) => Some(format!("launchd holds a job named {LABEL}")),
        Job::Unknown(why) => Some(format!("whether launchd holds one is not known ({why})")),
    });
    found.map_or(Ok(()), |found| {
        Err(format!(
            "the part `service` installs mayfly's real service for some minutes, and this user has \
             one or had one: {found}. Nothing of it is touched. Run the part as another user of this \
             Mac; or, if the service is uninstalled and you need no file it left, move that file \
             away and start again"
        ))
    })
}

/// The state directory of the run's `mayflyd`, in this half's folder: a short name, since a socket is
/// in it.
const STATE: &str = "s";

/// The longest path of a socket on macOS, as `mayfly_composition::paths::SOCKET_PATH_MAX` has it.
const SOCKET_MAX: usize = 103;

/// The socket of the run's `mayflyd`, the only one with a long path: the shim makes none, and Tart
/// reaches its own from the VM's folder.
fn socket(run_dir: &Path) -> PathBuf {
    run_dir.join(FOLDER).join(STATE).join("mayfly.sock")
}

/// Whether `mayflyd` can make its socket in a run's folder like `run_dir`. Pinned by
/// `tests::should_fit_the_socket_when_the_run_is_in_a_macs_temporary_folder` and
/// `hw01::tests::service::should_refuse_the_service_when_its_sockets_path_would_be_too_long`.
///
/// # Errors
/// It cannot, and what to do; `keeps` when the folder is already the one of `--keep-downloads`.
pub fn fits(run_dir: &Path, keeps: bool) -> Result<(), String> {
    let length = socket(run_dir).as_os_str().len();
    if length <= SOCKET_MAX {
        return Ok(());
    }
    let way_out = if keeps {
        "Run the part without `--keep-downloads`, after `cargo xtask hw01 --cleanup` if images are \
         kept there, or as a user with a shorter home folder"
    } else {
        "Add `--keep-downloads`: the run's folder is then in your home folder (`--cleanup` deletes it)"
    };
    Err(format!(
        "the part `service` cannot run in {}: the path of mayflyd's socket would have {length} bytes, \
         and macOS takes {SOCKET_MAX}. {way_out}",
        run_dir.display()
    ))
}

/// What is asked before the part starts, besides the question for every part.
pub fn question() -> String {
    format!(
        "the part `service` installs mayfly's real service, the job {LABEL}, for this user, as \
         `mayfly service install` does, and uninstalls it some minutes later. macOS may show that an \
         item was added that runs in the background"
    )
}

/// How to undo the part by hand, said before anything of it is made.
pub fn undo(env: &Env, service_user: bool) -> String {
    let files: String = Places::of(env)
        .map(|places| {
            places
                .all()
                .map(|path| format!(" {}", quoted(&path)))
                .collect()
        })
        .unwrap_or_default();
    let mut how = format!(
        "to undo this part by hand, unless you installed mayfly since: `launchctl bootout {}; launchctl bootout {}; rm -f\
         {files}`",
        target(LABEL),
        target(&vm_label(&env.run_id)),
    );
    if service_user {
        let (plist, label) = daemon(&env.run_id);
        let _infallible = write!(
            how,
            "; and `sudo launchctl bootout system/{label}; sudo rm -f {plist}`"
        );
    }
    how + ". `cargo xtask hw01 --cleanup` does that and deletes the rest of the run"
}

/// What every file of the run's service holds: the name of the run's folder, and this half's in it.
fn mark(run_dir: &Path) -> String {
    let name = run_dir.file_name().unwrap_or_default().to_string_lossy();
    format!("/{name}/{FOLDER}/")
}

/// Whether `path` is a file of the run's service: a file, no link, that names the run's folder; and
/// mayfly's list of the places it used, only if it names no other. Pinned by
/// `hw01::tests::service::should_not_say_to_delete_the_list_of_places_when_it_names_another_too`.
fn is_ours(path: &Path, run_dir: &Path) -> bool {
    let held = path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
        .then(|| fs::read_to_string(path).ok())
        .flatten()
        .filter(|held| held.contains(&mark(run_dir)));
    let Some(held) = held else { return false };
    match path.file_stem() {
        Some(stem) if stem == "places" => match serde_json::from_str::<Value>(&held) {
            Ok(list) => only_ours(&list, run_dir),
            // cut off while it was written, before it became the list
            Err(_) => path.extension().is_some_and(|end| end != "json"),
        },
        _ => true,
    }
}

/// Whether `list`, mayfly's list of the places it used, names only the run's.
fn only_ours(list: &Value, run_dir: &Path) -> bool {
    list["places"].as_array().is_some_and(|places| {
        places.iter().all(|place| {
            let state = place["state_dir"].as_str();
            state.is_some_and(|dir| format!("{dir}/").contains(&mark(run_dir)))
        })
    })
}

/// Unloads `label` and waits until launchd no longer holds it; else why not.
fn unload(env: &Env, label: &str) -> Result<(), String> {
    let asked = launchctl(env, &["bootout", &target(label)]);
    let started = Instant::now();
    loop {
        let still = match job(env, label) {
            Job::None => return Ok(()),
            Job::Loaded(_) => "launchd still holds it".to_owned(),
            Job::Unknown(why) => why,
        };
        // it was asked, and has its `ExitTimeOut` to end; a refusal is final
        let refused = asked
            .as_ref()
            .map_or(true, |done| !done.ok() && !in_progress(done));
        if refused || started.elapsed() > GONE {
            let said = asked.map_or_else(|why| why, |done| done.summary());
            return Err(format!("{still}; launchctl bootout: {said}"));
        }
        std::thread::sleep(LOOK);
    }
}

/// `launchctl`'s "Operation now in progress": the job is ending.
fn in_progress(done: &Finished) -> bool {
    // 37: "Operation already in progress", for one asked before
    matches!(done.code, Some(36 | 37))
}

/// What [`remove`] left.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Left {
    /// Something of the run that is still loaded or installed, whose program is in the run's folder.
    pub in_use: Vec<String>,
    /// Anything else.
    pub other: Vec<String>,
}

/// Unloads the service this run installed and deletes its files, and the folders in `made` as far as
/// they are empty. `made` is `None` when the run's record is gone: then the files that do not say whose
/// they are go only with one that does. What is no longer the run's, because somebody installed mayfly since, stays, with
/// everything that may belong to it. Pinned by
/// `hw01::tests::service::should_unload_and_delete_the_service_when_a_crashed_run_is_cleaned_up` and
/// `hw01::tests::service::should_leave_a_service_alone_when_somebody_installed_one_after_a_crash`.
pub fn remove(env: &Env, run_dir: &Path, made: Option<&[String]>) -> Left {
    let mut left = Left::default();
    // there was none before the run, so what does not name the run is somebody's since
    let mut others = false;
    let mut proven = made.is_some();
    let Some(places) = Places::of(env) else {
        left.other
            .push("mayfly's service: HOME is not set, so its files were not looked for".to_owned());
        return left;
    };
    let plist = places.plist();
    let by_hand = format!("unload it: `launchctl bootout {}`", target(LABEL));
    match job(env, LABEL) {
        Job::None => {}
        Job::Loaded(printed) if printed.contains(&mark(run_dir)) || is_ours(&plist, run_dir) => {
            proven = true;
            if let Err(why) = unload(env, LABEL) {
                left.in_use.push(format!(
                    "the job {LABEL} is still loaded ({why}): {by_hand}"
                ));
            }
        }
        Job::Loaded(_) => {
            others = true;
            env.tell(&format!(
                "launchd holds a job {LABEL} that is not this run's; it was left alone"
            ));
        }
        Job::Unknown(why) if is_ours(&plist, run_dir) => {
            if unload(env, LABEL).is_err() {
                left.in_use.push(format!(
                    "whether launchd still holds the job {LABEL} is not known ({why}): {by_hand}"
                ));
            }
        }
        Job::Unknown(_) => {}
    }
    for path in places.named() {
        if path.symlink_metadata().is_err() {
            continue;
        }
        if !is_ours(&path, run_dir) {
            others = true;
            env.tell(&format!(
                "{} is not this run's; it was left alone",
                path.display()
            ));
            continue;
        }
        proven = true;
        if let Err(why) = fs::remove_file(&path) {
            let what = format!("{}: {why}: delete it", path.display());
            if path == plist {
                left.in_use.push(what);
            } else {
                left.other.push(what);
            }
        }
    }
    // the run's as long as no other service may have written them
    let nameless = places.nameless();
    for path in nameless
        .iter()
        .filter(|path| path.symlink_metadata().is_ok())
    {
        if others || !proven {
            env.tell(&format!(
                "{} does not say whose it is; it was left alone",
                path.display()
            ));
        } else if let Err(why) = fs::remove_file(path) {
            left.other
                .push(format!("{}: {why}: delete it", path.display()));
        }
    }
    for folder in places.folders() {
        if made
            .unwrap_or_default()
            .contains(&folder.display().to_string())
        {
            let _only_when_empty = fs::remove_dir(folder);
        }
    }
    left
}

/// Whether launchd would start the run's service again when this user logs in.
pub fn starts_again(env: &Env, run_dir: &Path) -> bool {
    Places::of(env).is_some_and(|places| is_ours(&places.plist(), run_dir))
}

/// The steps that undo by hand what of the run's service can be proven to be it.
pub fn by_hand(env: &Env, run_dir: &Path, id: &str) -> Vec<String> {
    let mut steps = Vec::new();
    let Some(places) = Places::of(env) else {
        return steps;
    };
    let ours: Vec<PathBuf> = (places.named().into_iter())
        .filter(|path| is_ours(path, run_dir))
        .collect();
    let labels = [LABEL.to_owned(), vm_label(id)];
    for label in labels {
        let loaded = matches!(job(env, &label), Job::Loaded(printed)
            if printed.contains(&mark(run_dir)) || (label == LABEL && ours.contains(&places.plist())));
        if loaded {
            steps.push(format!(
                "unload its job: `launchctl bootout {}`",
                target(&label)
            ));
        }
    }
    if !ours.is_empty() {
        let files: String = ours
            .iter()
            .map(|path| format!(" {}", quoted(path)))
            .collect();
        steps.push(format!("delete its service's files: `rm{files}`"));
    }
    steps
}

/// The job that starts a VM's shim, of the run `id`.
pub fn vm_label(id: &str) -> String {
    format!("dev.mayfly.hw01.{id}.vm")
}

/// Whether `label` is a name [`vm_label`] gives. Pinned by
/// `hw01::tests::should_touch_nothing_foreign_when_the_record_names_it`.
pub fn is_vm_label(label: &str) -> bool {
    let id = label.split('.').nth(3).unwrap_or_default();
    is_run_id(id) && label == vm_label(id)
}

/// Unloads `label`, a job that started a VM's shim.
///
/// # Errors
/// launchd still holds it, or did not say.
pub fn unload_vm_job(env: &Env, label: &str) -> Result<(), String> {
    match job(env, label) {
        Job::None => Ok(()),
        _ => unload(env, label).map_err(|why| {
            format!(
                "the job {label} is still loaded ({why}): `launchctl bootout {}`",
                target(label)
            )
        }),
    }
}

/// The service as this half has it.
struct Service {
    folder: PathBuf,
    places: Places,
    /// Held so that `mayflyd` cannot start.
    port: Option<TcpListener>,
    installed: Finished,
    seconds: u64,
}

/// Runs every check of this half that needs no VM.
pub fn checks(s: &mut Session<'_>, launchers: &Result<Launchers, String>) {
    let mut service = Err("the service was not installed".to_owned());
    after(
        s,
        launchers,
        "service-install",
        TASK,
        |s, launchers| match install(s, launchers) {
            Ok(made) => {
                let there = made.places.plist().is_file() && made.places.record().is_file();
                let loaded = job(s.env, LABEL);
                let evidence = vec![json!({
                    "seconds": made.seconds,
                    "printed": made.installed.out(),
                    "plist_and_record_are_there": there,
                    "launchd": of_job(&loaded),
                })];
                let good = there && matches!(loaded, Job::Loaded(_));
                service = Ok(made);
                CheckResult::verdict("service-install", TASK, good, evidence)
            }
            Err(said) => CheckResult::fail("service-install", TASK, said),
        },
    );
    retries(s, &mut service);
    stays_stopped(s, &service);
    uninstall(s, &service);
}

/// What `launchctl print` puts before the number of a job's program: one tab deep, as everything of
/// the job itself is. What it prints of the job's surroundings is deeper.
const PID: &str = "\tpid = ";

/// What the program of a [`outlives`] job is once its script has started the shim.
const HOLDS_ON: &str = "/bin/sleep 3600";

/// The program of `job`, which runs `script`, and what runs in its process group. `None` when launchd
/// names none, `ps` does not show it, or nothing proves that the group is the job's: the program must
/// lead it, be what this run gave launchd, and not share the run's own group. Pinned by
/// `hw01::tests::service::should_not_know_a_jobs_processes_when_the_group_may_be_anothers`.
pub fn members(ps: &Path, job: &Job, script: &Path) -> Option<Vec<Process>> {
    let Job::Loaded(said) = job else {
        return None;
    };
    let pid = (said.lines()).find_map(|line| line.strip_prefix(PID)?.parse().ok())?;
    let ours = [HOLDS_ON.to_owned(), format!("/bin/sh {}", script.display())];
    child::led_by(ps, pid, &ours)
}

/// What became of the `members` of a job after its unload, for the report. One that still runs is
/// named to the owner, and noted when its number, start and group are those of before, so that the
/// cleanup ends it. Pinned by
/// `hw01::tests::service::should_name_and_end_a_process_when_launchd_left_it_running`,
/// `hw01::tests::service::should_say_what_ends_a_process_when_it_outlived_its_job` and
/// `hw01::tests::service::should_name_a_process_at_the_end_when_it_left_the_jobs_group`.
pub fn afterwards(s: &mut Session<'_>, members: Option<&[Process]>) -> Value {
    let Some(members) = members else {
        return text(
            "not known: launchd named no process of the job, or `ps` did not show that it is the job's",
        );
    };
    let commands: Vec<&str> = members.iter().map(|p| p.command.as_str()).collect();
    let Some(left) = child::alive(&s.env.ps, members) else {
        return json!({"before": commands, "gone": "not known: `ps` did not answer"});
    };
    let mut still = Vec::new();
    for process in &left {
        // the number, the start and the group are those of before: it is the job's, so the cleanup may
        // end it. The command may have changed, as when a shell became what it ran.
        let before = members
            .iter()
            .any(|m| m.pid == process.pid && m.group == process.group);
        let said = still_runs(process, before);
        s.say(&said);
        still.push(said);
        if before {
            s.note_or_keep(Entry::Below {
                process: process.clone(),
            });
        } else {
            s.loose.push(process.clone());
        }
    }
    json!({"before": commands, "gone": left.is_empty(), "still_run": still})
}

/// What is said of a `process` that outlived its job, and of what ends it; `before` when it is still
/// in the job's process group.
pub fn still_runs(process: &Process, before: bool) -> String {
    let what = if !before {
        return left_its_group(process);
    } else if child::holds_a_vm(process) {
        "`tart stop` ends it"
    } else {
        "the cleanup ends it"
    };
    format!(
        "process {} still runs after its job was unloaded: {}; {what}",
        process.pid, process.command
    )
}

/// What is said of a `process` that left the process group of its job, when it is seen and at the end.
pub fn left_its_group(process: &Process) -> String {
    let what = if child::holds_a_vm(process) {
        "`tart stop` for its VM ends it"
    } else {
        "you can end it if it is still the same one"
    };
    format!(
        "process {pid} still runs after its job was unloaded: {}; it left the job's process group, so \
         this run sends it no signal. Look with `ps -p {pid}`: {what}",
        process.command,
        pid = process.pid
    )
}

/// Whether a program of `job` runs, which `launchctl print` names by its number; `None` when launchd
/// did not say or holds no such job.
fn runs(job: &Job) -> Option<bool> {
    match job {
        Job::Loaded(said) => Some(said.lines().any(|line| line.starts_with(PID))),
        Job::None | Job::Unknown(_) => None,
    }
}

fn of_job(job: &Job) -> Value {
    match job {
        Job::None => text("holds no such job"),
        Job::Loaded(_) => text("holds the job"),
        Job::Unknown(why) => text(why.clone()),
    }
}

/// Builds `mayfly` and `mayflyd`, puts them into the run's folder as an installation has them, and
/// installs the service, while its metrics port is taken.
fn install(s: &mut Session<'_>, launchers: &Launchers) -> Result<Service, Vec<Value>> {
    let said = |why: String| vec![text(why)];
    cargo(
        s,
        &[
            "build",
            "--locked",
            "-p",
            "mayfly-cli",
            "--bin",
            "mayfly",
            "--bin",
            "mayflyd",
        ],
        None,
    )?;
    let folder = s.run_dir.join(FOLDER);
    let port = prepare(s, &folder, launchers).map_err(said)?;
    // asked again: the first time is a build and a download ago
    free(s.env).map_err(said)?;
    let places = Places::of(s.env).ok_or_else(|| said("HOME is not set".to_owned()))?;
    let made = (places.folders().iter())
        .filter(|folder| folder.symlink_metadata().is_err())
        .map(|folder| folder.display().to_string())
        .collect();
    s.note(Entry::Service { made }).map_err(said)?;
    s.step("service-installs");
    let started = Instant::now();
    let installed = mayfly(s, &folder, &["service", "install"]).map_err(said)?;
    if !installed.ok() {
        return Err(vec![unexpected(&installed)]);
    }
    Ok(Service {
        folder,
        places,
        port: Some(port),
        installed,
        seconds: started.elapsed().as_secs(),
    })
}

/// The programs, their launchers and the configuration, in `folder`; the metrics port, taken.
fn prepare(s: &Session<'_>, folder: &Path, launchers: &Launchers) -> Result<TcpListener, String> {
    let failed = |e: std::io::Error| format!("the service's folder: {e}");
    mkdir_private(folder)?;
    mkdir_private(&folder.join(STATE))?;
    fs::create_dir(folder.join("bin")).map_err(failed)?;
    fs::create_dir_all(folder.join(LAUNCHERS)).map_err(failed)?;
    let to = folder.join("bin").display().to_string();
    let mayfly = s.env.mayfly.display().to_string();
    let mayflyd = s.env.mayfly.with_file_name("mayflyd").display().to_string();
    copy(s, &["-p", &mayfly, &mayflyd, &to])?;
    let shipped = folder.join(LAUNCHERS).display().to_string();
    let of = |name: &str| launchers.folder.join(name).display().to_string();
    let mut args = vec!["-Rp".to_owned(), of(LIST)];
    args.extend(launchers.sha256.keys().map(|platform| of(platform)));
    args.push(shipped);
    copy(s, &args.iter().map(String::as_str).collect::<Vec<_>>())?;
    let port = TcpListener::bind("127.0.0.1:0").map_err(failed)?;
    let number = port.local_addr().map_err(failed)?.port().to_string();
    for (from, name) in [
        ("service.toml", "config.toml"),
        ("service-image.toml", "image.toml"),
    ] {
        let path = s.env.repo.join("tools/hw01").join(from);
        let held = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let held = held
            .replace("@SVC@", &folder.display().to_string())
            .replace("@METRICS@", &number);
        private_file(&folder.join(name), &held)?;
    }
    private_file(
        &folder.join("app.pem"),
        "no key: this mayflyd reaches no GitHub\n",
    )?;
    Ok(port)
}

fn private_file(path: &Path, held: &str) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(held.as_bytes()))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// `cp args…`: a program this process had open for writing might not start while another of its
/// threads starts one.
fn copy(s: &Session<'_>, args: &[&str]) -> Result<(), String> {
    let done = s.run(&s.user_call(Path::new("/bin/cp"), args, SHORT))?;
    if done.ok() {
        Ok(())
    } else {
        Err(format!("cp: {}", done.summary()))
    }
}

/// The run's own `mayfly` with its configuration, `tart`'s folder first on its path. `uninstall`
/// takes no configuration.
fn mayfly(s: &Session<'_>, folder: &Path, args: &[&str]) -> Result<Finished, String> {
    let config = folder.join("config.toml").display().to_string();
    let mut all = vec!["--config", &config];
    if args.contains(&"uninstall") {
        all.clear();
    }
    all.extend_from_slice(args);
    let mut call = s.user_call(&folder.join("bin/mayfly"), &all, SHORT);
    let tart = s.env.tart.parent().unwrap_or(Path::new("/"));
    let mut path = tart.as_os_str().to_owned();
    if let Some((_, rest)) = call.env.iter().find(|(name, _)| name == "PATH") {
        path.push(":");
        path.push(rest);
    }
    call.env.retain(|(name, _)| name != "PATH");
    call.env.push(("PATH".into(), path));
    if !args.contains(&"service") {
        return s.run(&call);
    }
    // Never cut short: `launchctl`, which it runs, would go on by itself and could load the job
    // after the cleanup looked.
    call.deadline = SERVICE;
    s.say("Ctrl-C is heeded once this has ended, usually within a minute");
    child::run(&call, &AtomicBool::new(false)).map_err(|e| format!("cannot run mayfly: {e}"))
}

/// Looks until `seen`, or for `limit`; how long it took.
fn until(s: &Session<'_>, limit: Duration, mut seen: impl FnMut() -> bool) -> Option<Duration> {
    let started = Instant::now();
    while !s.interrupted() {
        if seen() {
            return Some(started.elapsed());
        }
        if started.elapsed() > limit {
            return None;
        }
        s.wait(LOOK);
    }
    None
}

fn answers(s: &Session<'_>, service: &Service) -> bool {
    mayfly(s, &service.folder, &["status"]).is_ok_and(|done| done.ok())
}

fn seconds(time: Option<Duration>) -> Value {
    time.map_or(Value::Null, |time| json!(time.as_secs()))
}

/// How often `mayflyd` ended because its port was taken, by its log.
fn failures(service: &Service) -> usize {
    let log = fs::read_to_string(service.places.log()).unwrap_or_default();
    refused(&log)
}

/// What `mayflyd` says when its metrics port is taken, on Linux and on macOS.
const TAKEN: [&str; 2] = ["`[metrics] listen`", "Address already in use"];

/// The lines of `log` in which `mayflyd` says that its port is taken: one each time.
/// Pinned by `tests::should_count_only_the_taken_port_when_mayflyd_ended_for_other_reasons_too` and
/// `crates/mayfly-cli/tests/operator.rs::should_start_with_hw01s_configuration_when_its_port_is_free`.
fn refused(log: &str) -> usize {
    log.lines()
        .filter(|line| line.starts_with("mayflyd: ") && TAKEN.iter().all(|t| line.contains(t)))
        .count()
}

/// A start that failed for something that may pass, here a taken port, is tried again by launchd,
/// and comes up by itself once the port is free.
fn retries(s: &mut Session<'_>, service: &mut Result<Service, String>) {
    let id = "service-retries";
    let mut port = service
        .as_mut()
        .ok()
        .and_then(|service| service.port.take());
    after(s, service, id, TASK, |s, service| {
        let before = failures(service);
        let first = until(s, AGAIN, || failures(service) > 0);
        let second = until(s, AGAIN, || failures(service) > 1);
        let failed = failures(service);
        drop(port.take());
        let up = until(s, AGAIN, || answers(s, service));
        let log = fs::read_to_string(service.places.log()).unwrap_or_default();
        CheckResult::verdict(
            id,
            TASK,
            second.is_some() && up.is_some(),
            vec![json!({
                "failed_starts_when_installed": before,
                "seconds_to_the_first": seconds(first),
                "seconds_from_there_to_the_second": seconds(second),
                "failed_starts_until_the_port_was_free": failed,
                "seconds_to_an_answer_then": seconds(up),
                "log": child::last_lines(&log, 10),
            })],
        )
    });
}

/// A `mayflyd` that ended well stays down, and `launchctl kickstart`, which mayfly's messages name,
/// starts it. That it is down is launchd's word: `mayfly status` fails for other reasons too. Pinned
/// by `hw01::tests::service::should_not_say_that_it_stays_stopped_when_it_was_not_seen_to_run`. When
/// mayfly answers and launchd, which holds the job, names no process this run can read, it is launchd's
/// text that was not understood: the check is `not_run`, with that text's lines on a process.
fn stays_stopped(s: &mut Session<'_>, service: &Result<Service, String>) {
    let id = "service-stays-stopped";
    after(s, service, id, TASK, |s, service| {
        let asked = target(LABEL);
        let at_first = job(s.env, LABEL);
        let before = (answers(s, service), runs(&at_first));
        let ended = launchctl(s.env, &["kill", "SIGTERM", &asked]);
        let is_down =
            |s: &Session<'_>| runs(&job(s.env, LABEL)) == Some(false) && !answers(s, service);
        let down = until(s, GONE, || is_down(s));
        // longer than the 30 s launchd waits between two starts
        s.wait(s.env.quiet);
        let stayed = down.is_some() && !s.interrupted() && is_down(s);
        let loaded = job(s.env, LABEL);
        let started = launchctl(s.env, &["kickstart", &asked]);
        let up = until(s, AGAIN, || answers(s, service));
        let good = |call: &Result<Finished, String>| call.as_ref().is_ok_and(Finished::ok);
        let held = before == (true, Some(true))
            && good(&ended)
            && stayed
            && good(&started)
            && up.is_some();
        let mut evidence = vec![json!({
            "before": {"answered": before.0, "launchd_named_its_process": before.1},
            "kill": how(&ended),
            "seconds_to_its_end": seconds(down),
            "stayed_down_for_seconds": s.env.quiet.as_secs(),
            "stayed_down": stayed,
            "launchd": of_job(&loaded),
            "launchd_names_a_process": runs(&loaded),
            "kickstart": how(&started),
            "seconds_to_an_answer": seconds(up),
        })];
        if let (Job::Loaded(said), (true, Some(false))) = (&at_first, before) {
            let lines = said
                .lines()
                .filter(|line| line.contains("pid") || line.contains("state"));
            evidence.push(json!({"launchd_said": lines.take(10).collect::<Vec<_>>()}));
            let why = "launchd's text was not understood: `mayfly status` answered, launchd holds the \
                       job, and its text names no process in the way this check reads";
            return CheckResult::not_run(id, TASK, why).with(evidence);
        }
        CheckResult::verdict(id, TASK, held, evidence)
    });
}

fn how(call: &Result<Finished, String>) -> Value {
    text(match call {
        Ok(done) => done.summary(),
        Err(why) => why.clone(),
    })
}

/// `mayfly service uninstall` asks the daemon, unloads the job and removes its files. Whatever it
/// left goes at once, so that nothing is loaded while the rest of the part runs. Pinned by
/// `hw01::tests::service::should_not_pass_when_the_job_was_not_loaded_before_it_was_unloaded`.
fn uninstall(s: &mut Session<'_>, service: &Result<Service, String>) {
    let id = "service-uninstall";
    after(s, service, id, TASK, |s, service| {
        let before = (answers(s, service), job(s.env, LABEL));
        let started = Instant::now();
        let done = mayfly(s, &service.folder, &["service", "uninstall"]);
        let time = started.elapsed().as_secs();
        let loaded = job(s.env, LABEL);
        let places = &service.places;
        let gone = [places.plist(), places.record()]
            .iter()
            .all(|path| path.symlink_metadata().is_err());
        CheckResult::verdict(
            id,
            TASK,
            before.0
                && matches!(before.1, Job::Loaded(_))
                && done.as_ref().is_ok_and(Finished::ok)
                && gone
                && matches!(loaded, Job::None),
            vec![json!({
                "before": {"answered": before.0, "launchd": of_job(&before.1)},
                "seconds": time,
                "answered": how(&done),
                "printed": done.map(|done| done.out()).unwrap_or_default(),
                "plist_and_record_are_gone": gone,
                "launchd": of_job(&loaded),
            })],
        )
    });
    s.remove_service();
}

/// A VM goes on when the launchd job that started its shim is unloaded: launchd ends what is left
/// in a job's process group, and the shim has left it. `mayflyd` starts its VMs through the same
/// `mayfly vm-shim`; here a script does, in a job of the run's own. Pinned by
/// `hw01::tests::service::should_not_pass_when_the_job_was_not_loaded_before_it_was_unloaded` and
/// `hw01::tests::service::should_not_say_that_a_vm_goes_on_when_its_shim_stayed_in_the_jobs_process_group`.
pub fn vm_outlives_its_job(s: &mut Session<'_>, base: &Result<String, String>) {
    let (id, task) = ("vm-outlives-bootout", "DP-07");
    after(s, base, id, task, |s, base| match outlives(s, base) {
        Ok((good, evidence)) => CheckResult::verdict(id, task, good, vec![evidence]),
        Err(why) => CheckResult::fail(id, task, vec![text(why)]),
    });
}

fn outlives(s: &mut Session<'_>, base: &str) -> Result<(bool, Value), String> {
    let folder = s.run_dir.join(FOLDER);
    let program = folder.join("bin/mayfly");
    if !program.is_file() {
        return Err("mayfly was not built (see `service-install`)".to_owned());
    }
    // a name the shim takes
    let vm = format!("mfb-hw01-{}", s.env.run_id);
    s.clone_vm(base, &vm, &[])?;
    let shim = folder.join("shim");
    mkdir_private(&shim)?;
    let script = folder.join("vm.sh");
    private_file(
        &script,
        &format!(
            "{} vm-shim --tart {} --vm {vm} --dir {} --run-id hw01 --log-limit 1048576 &\n\
             exec {HOLDS_ON}\n",
            quoted(&program),
            quoted(&s.env.tart),
            quoted(&shim),
        ),
    )?;
    let label = vm_label(&s.env.run_id);
    let plist = folder.join("vm.plist");
    let log = folder.join("vm.log");
    private_file(&plist, &vm_plist(&label, &script, &log, &s.tart_env()))?;
    s.note(Entry::VmJob {
        label: label.clone(),
    })?;
    let loaded = launchctl(
        s.env,
        &["bootstrap", &domain(), &plist.display().to_string()],
    )?;
    if !loaded.ok() {
        return Err(format!("launchctl bootstrap: {}", loaded.summary()));
    }
    let running = |s: &Session<'_>| matches!(s.inspect(&vm), Ok(Some((_, true))));
    let ran = until(s, BOOT, || running(s));
    let before = job(s.env, &label);
    let members = members(&s.env.ps, &before, &script);
    let unloaded = unload(s.env, &label);
    let at_once = running(s);
    s.wait(s.env.quiet);
    let later = running(s);
    // told, not judged: what launchd does here decides nothing about the VM
    let processes = if unloaded.is_ok() {
        afterwards(s, members.as_deref())
    } else {
        text("not known: launchd did not confirm that the job was unloaded")
    };
    let _stopped = s.tart(&["stop", &vm, "--timeout", "60"], SHORT);
    // a VM that ended with the job took its shim along, or the shim noted its end long ago
    let noted = later.then(|| until(s, GONE, || shim.join("exit.json").is_file()).is_some());
    let log = fs::read_to_string(&log).unwrap_or_default();
    Ok((
        ran.is_some()
            && matches!(before, Job::Loaded(_))
            && unloaded.is_ok()
            && at_once
            && later
            && noted == Some(true),
        json!({
            "seconds_to_run": seconds(ran),
            "launchd_before": of_job(&before),
            "unloaded": unloaded.map_or_else(text, |()| json!(true)),
            "processes_of_the_job": processes,
            "runs_right_after": at_once,
            "runs_seconds_later": {"seconds": s.env.quiet.as_secs(), "runs": later},
            "shim_noted_the_end_after_tart_stop": noted,
            "log": child::last_lines(&log, 5),
        }),
    ))
}

fn vm_plist(
    label: &str,
    script: &Path,
    log: &Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> String {
    let escape = |t: &str| {
        t.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let env: String = env
        .iter()
        .map(|(name, value)| {
            format!(
                "<key>{}</key><string>{}</string>\n",
                escape(&name.to_string_lossy()),
                escape(&value.to_string_lossy())
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\
         <key>Label</key><string>{}</string>\n\
         <key>ProgramArguments</key><array><string>/bin/sh</string>\n<string>{}</string></array>\n\
         <key>EnvironmentVariables</key><dict>\n{env}</dict>\n\
         <key>StandardErrorPath</key><string>{}</string>\n\
         <key>RunAtLoad</key><true/>\n</dict>\n</plist>\n",
        escape(label),
        escape(&script.display().to_string()),
        escape(&log.display().to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_count_only_the_taken_port_when_mayflyd_ended_for_other_reasons_too() {
        // given
        let taken =
            "cannot serve metrics on the `[metrics] listen` address: Address already in use";
        let log = format!("mayflyd: no disk\nmayflyd: {taken} (os error 48)\nWARN {taken}\n");

        // when
        let count = refused(&log);

        // then
        assert_eq!(count, 1);
    }

    #[test]
    fn should_fit_the_socket_when_the_run_is_in_a_macs_temporary_folder() {
        // given: what macOS gives every user, and a folder as `Session::create` names it
        let temporary = format!("/private/var/folders/xy/{}/T", "a".repeat(30));
        let run_dir = Path::new(&temporary).join("mayfly-hw01-0a1b2c3d-abcdef");
        let template = crate::repo::root().join("tools/hw01/service.toml");

        // when
        let held = fs::read_to_string(template).expect("the configuration");
        let state = held.lines().find(|line| line.starts_with("state_dir"));

        // then: 103 at the most, and the configuration puts the socket there
        assert_eq!(temporary.len(), 56);
        assert_eq!(socket(&run_dir).as_os_str().len(), 102);
        assert_eq!(fits(&run_dir, false), Ok(()));
        assert_eq!(
            state,
            Some(format!("state_dir = \"@SVC@/{STATE}\"").as_str())
        );
    }

    #[test]
    fn should_name_the_job_as_mayfly_does_when_the_part_installs_it() {
        // given
        let of = |path: &str| {
            fs::read_to_string(
                crate::repo::root()
                    .join("crates/mayfly-composition/src")
                    .join(path),
            )
            .expect("a source file")
        };

        // when
        let (plist, service) = (of("service/plist.rs"), of("service/mod.rs"));
        let (places, launchers) = (of("service/places.rs"), of("guest_launchers.rs"));

        // then: the names spelled here too, since xtask uses no production crate
        assert!(plist.contains(&format!("pub const LABEL: &str = \"{LABEL}\";")));
        assert!(launchers.contains(&format!("pub const FOLDER: &str = \"{LAUNCHERS}\";")));
        assert!(places.contains(".with_file_name(\"places.json\")"));
        assert!(places.contains("history.with_extension(\"lock\")"));
        let paths = of("paths.rs");
        assert!(paths.contains(&format!("pub const SOCKET_PATH_MAX: usize = {SOCKET_MAX};")));
        assert!(paths.contains("pub const SOCKET: &str = \"mayfly.sock\";"));
        for name in ["service.json", "mayflyd.log", "LaunchAgents", "mayfly-new"] {
            assert!(service.contains(&format!("\"{name}\"")), "{name}");
        }
    }
}
