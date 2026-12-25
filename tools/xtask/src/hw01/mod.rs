//! `cargo xtask hw01`: the real-Tart checks the owner runs from a terminal on their Mac (HW-01X,
//! ADR 0015 as amended on 2026-11-11, `doc/hw01.md`).
//!
//! Its checks are in [`parts`], each of which runs alone, the short and safe ones first. Named
//! without one it lists them and starts nothing. Before a part starts, the owner reads what it does,
//! makes, downloads and asks for, and says yes.
//!
//! It refuses to start off macOS ([`supported`]). On a Mac it makes a throwaway run directory and
//! `TART_HOME` (both `0700`, checked as ADR 0087 checks mayfly's private home, never `~/.tart` or
//! the caller's `TART_HOME`), pulls the images `tools/hw01/images.toml` pins by digest when a part
//! needs them, runs the checks ([`host`], [`homes`], [`checks`], [`service`]), writes a redacted
//! JSON report after each one ([`report`], [`redact`]), and cleans up exactly what its record names ([`session`]).
//! Where a run's directory is stays noted until it is gone ([`last`]), so `--cleanup` finds it.
//!
//! Agents never run it on real Tart: its steps are tested here on Linux against `mayfly-fake-tart`
//! through [`execute`], which takes every program and host fact from an [`Env`].

pub mod checks;
pub mod disk;
pub mod homes;
pub mod host;
pub mod jobs;
pub mod last;
pub mod launcher;
pub mod parts;
pub mod pins;
pub mod redact;
pub mod registry;
pub mod report;
pub mod service;
pub mod session;
pub mod volume;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{IsTerminal as _, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

use last::Last;
use parts::{Kept, Part};
use pins::Pins;
use redact::Identity;
use report::{Book, CheckResult, State};
use session::{SHORT, Session, VOLUME_PREFIX};

/// What the owner asked for.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The parts to run, in any order.
    pub parts: Vec<Part>,
    /// Every part but `service`.
    pub all: bool,
    /// `--macos`: the macOS part too.
    pub macos: bool,
    /// The part `service`, which then also starts a VM as this existing, dedicated user.
    pub service_user: Option<String>,
    /// Start without asking.
    pub yes: bool,
    /// Leave the pulled images for the next run.
    pub keep_downloads: bool,
    /// Where the report goes (default `target/hw01-report.json` in the checkout).
    pub report: Option<PathBuf>,
    /// Only clean up an earlier run (`--cleanup`): the last one, or the one in the directory named.
    pub cleanup: Option<Option<PathBuf>>,
}

impl Options {
    fn selected(&self) -> Vec<Part> {
        let user = self.service_user.as_deref();
        parts::select(&self.parts, self.all, self.macos, user)
    }
}

/// Called with the run's home once it exists.
pub type HomeHook = Box<dyn Fn(&Path)>;

/// Called with each step's name and the run's home.
pub type StepHook = Box<dyn Fn(&str, &Path)>;

/// Called with what the owner is told right before it matters.
pub type SayHook = Box<dyn Fn(&str)>;

/// Test seams: called when the home exists, at each step with the home, and with each notice.
#[derive(Default)]
pub struct Hooks {
    /// After the home is made, before anything runs in it.
    pub on_home: Option<HomeHook>,
    /// At each step (check id, `cleanup`, `remove-run-dir`).
    pub on_step: Option<StepHook>,
    /// At each [`Session::say`].
    pub on_say: Option<SayHook>,
}

/// Every program and host fact a run uses.
pub struct Env {
    /// `tart`.
    pub tart: PathBuf,
    /// `cargo`, for the contract suites.
    pub cargo: PathBuf,
    /// The `mayfly` that `cargo` builds in the checkout.
    pub mayfly: PathBuf,
    /// `/usr/bin/pmset` (macOS only).
    pub pmset: Option<PathBuf>,
    /// `/usr/bin/caffeinate` (macOS only).
    pub caffeinate: Option<PathBuf>,
    /// `/bin/launchctl` (macOS only).
    pub launchctl: Option<PathBuf>,
    /// `/usr/bin/top` (macOS only).
    pub top: Option<PathBuf>,
    /// `/usr/bin/hdiutil` (macOS only).
    pub hdiutil: Option<PathBuf>,
    /// Where volumes are mounted: `/Volumes`.
    pub volumes: PathBuf,
    /// `/usr/bin/security` (macOS only).
    pub security: Option<PathBuf>,
    /// `/usr/bin/sudo` (macOS only; the part `service`).
    pub sudo: Option<PathBuf>,
    /// The checkout.
    pub repo: PathBuf,
    /// The pins file.
    pub pins: PathBuf,
    /// The file that says where the last run's directory is.
    pub last: PathBuf,
    /// Where the run directory is made.
    pub temp_parent: PathBuf,
    /// Where it is made when its images stay: `~/mayfly-hw01-images`. macOS deletes old files of the
    /// temporary directory.
    pub keep_parent: PathBuf,
    /// Homes the run must never use (`$TART_HOME`, `~/.tart`).
    pub caller_homes: Vec<PathBuf>,
    /// What the report must never contain.
    pub identity: Identity,
    /// The few variables `cargo`, `security` and `sudo` get.
    pub user_env: Vec<(OsString, OsString)>,
    /// Why this Mac cannot build mayfly's launchers, with what to do about it, or nothing.
    pub no_launchers: Option<String>,
    /// What the owner reads.
    pub out: RefCell<Box<dyn Write>>,
    /// The time between two tries to unmount a volume that is in use.
    pub pause: Duration,
    /// How long two running VMs are asked for their job's state at each period.
    pub window: Duration,
    /// How long is looked whether something launchd ended, or left, stays so.
    pub quiet: Duration,
    /// Set by Ctrl-C, SIGTERM or SIGHUP, or by a full disk.
    pub interrupt: Arc<AtomicBool>,
    /// `ps`, which says what still runs.
    pub ps: PathBuf,
    /// The disk that stays free, and why the run was ended for it.
    pub floor: disk::Floor,
    /// Names this run's VMs (`hw01-<run id>-…`).
    pub run_id: String,
    /// Test seams.
    pub hooks: Hooks,
}

/// How a run ended.
#[derive(Debug)]
pub struct Outcome {
    /// The exit code: 0 all passed or not run, 1 a check failed, 2 the run could not start,
    /// 130 interrupted.
    pub code: i32,
    /// The redacted report, `Null` when the run could not start.
    pub report: Value,
    /// Where the report is, when it could be written.
    pub written: Option<PathBuf>,
    /// The parts that ran.
    pub ran: Vec<Part>,
    /// What cleanup could not delete.
    pub leftovers: Vec<String>,
    /// Processes that may be the run's, still run and were sent no signal.
    pub loose: Vec<String>,
}

/// `hw01` drives real Tart and the Keychain: macOS only.
///
/// # Errors
/// Any other system.
pub fn supported(os: &str) -> Result<(), String> {
    if os == "macos" {
        Ok(())
    } else {
        Err(format!(
            "hw01 runs only on macOS, where it drives real Tart; this is {os}. See doc/hw01.md."
        ))
    }
}

/// Eight random hex digits for the run's names.
fn run_id() -> String {
    let mut bytes = [0u8; 4];
    let read = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
    if read.is_err() {
        bytes = std::process::id().to_be_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    })
}

/// The output of `program args…`, trimmed, if it ran and exited 0.
fn ask(program: &str, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// `"Key" = "value"` from `ioreg` output.
fn ioreg_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let rest = line.split_once(&format!("\"{key}\" = \""))?.1;
        rest.split('"').next().map(str::to_owned)
    })
}

impl Env {
    /// Says `text` to the owner. A terminal that is gone must not end the run before it cleaned up, as
    /// `eprintln!` would. Pinned by
    /// `tests::should_clean_up_when_the_terminal_is_gone`.
    pub fn tell(&self, text: &str) {
        let _nobody_reads = writeln!(self.out.borrow_mut(), "hw01: {text}");
    }

    /// The host's programs and facts (macOS).
    ///
    /// # Errors
    /// `tart` is not on `PATH`.
    pub fn host(interrupt: Arc<AtomicBool>) -> Result<Self, String> {
        let tart = on_path("tart").ok_or("tart is not on PATH: install Tart 2.41.1 first")?;
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let mut hostnames: Vec<String> = Vec::new();
        hostnames.extend(ask("hostname", &[]));
        hostnames.extend(ask("scutil", &["--get", "ComputerName"]));
        hostnames.extend(ask("scutil", &["--get", "LocalHostName"]));
        let ioreg = ask("ioreg", &["-rd1", "-c", "IOPlatformExpertDevice"]).unwrap_or_default();
        let home = var("HOME");
        let mut caller_homes: Vec<PathBuf> =
            var("TART_HOME").map(PathBuf::from).into_iter().collect();
        caller_homes.extend(home.as_ref().map(|h| Path::new(h).join(".tart")));
        let user_env = [
            "HOME",
            "USER",
            "LOGNAME",
            "PATH",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "CARGO_TARGET_DIR",
            "TMPDIR",
            "LANG",
            "TERM",
        ]
        .iter()
        .filter_map(|k| std::env::var_os(k).map(|v| (OsString::from(k), v)))
        .collect();
        let existing = |p: &str| Path::new(p).is_file().then(|| PathBuf::from(p));
        let volumes = PathBuf::from("/Volumes");
        // not the run's own, which the report names `$VOLUME`
        let mounted = std::fs::read_dir(&volumes)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| !name.starts_with(VOLUME_PREFIX))
            .collect();
        let mayfly = std::env::current_exe()
            .map_err(|e| format!("where this program is: {e}"))?
            .with_file_name("mayfly");
        let repo = crate::repo::root();
        let checkout = [Some(repo.clone()), repo.canonicalize().ok()];
        let checkout = checkout.into_iter().flatten();
        Ok(Self {
            tart,
            cargo: var("CARGO").map_or_else(|| PathBuf::from("cargo"), PathBuf::from),
            mayfly,
            pmset: existing("/usr/bin/pmset"),
            caffeinate: existing("/usr/bin/caffeinate"),
            launchctl: existing("/bin/launchctl"),
            top: existing("/usr/bin/top"),
            hdiutil: existing("/usr/bin/hdiutil"),
            volumes,
            security: existing("/usr/bin/security"),
            sudo: existing("/usr/bin/sudo"),
            pins: repo.join("tools/hw01/images.toml"),
            last: repo.join("target/hw01-run.json"),
            temp_parent: std::env::temp_dir(),
            keep_parent: Path::new(home.as_deref().ok_or("HOME is not set")?)
                .join("mayfly-hw01-images"),
            no_launchers: crate::repo::host(&repo)
                .and_then(|host| {
                    crate::guest_launcher::guests(&host)
                        .iter()
                        .try_for_each(|guest| crate::check::require_target(&repo, guest.target))
                })
                .err(),
            out: RefCell::new(Box::new(std::io::stderr())),
            pause: Duration::from_secs(2),
            window: Duration::from_secs(30),
            quiet: Duration::from_secs(40),
            caller_homes,
            identity: Identity {
                hostnames,
                username: var("USER").or_else(|| var("LOGNAME")),
                home,
                serial: ioreg_value(&ioreg, "IOPlatformSerialNumber"),
                hardware_uuid: ioreg_value(&ioreg, "IOPlatformUUID"),
                service_user: None,
                volumes: mounted,
                checkout: checkout.map(|path| path.display().to_string()).collect(),
            },
            repo,
            user_env,
            ps: PathBuf::from(crate::child::PS),
            floor: disk::Floor {
                bytes: Arc::new(AtomicU64::new(disk::RESERVE)),
                why: Arc::default(),
                interrupt: Arc::clone(&interrupt),
            },
            interrupt,
            run_id: run_id(),
            hooks: Hooks::default(),
        })
    }
}

/// Ctrl-C, SIGTERM and SIGHUP set `flag` so the run stops its checks and cleans up; a second Ctrl-C or
/// SIGTERM exits at once (cleanup is then left undone, and the next run refuses to start until
/// `hw01 --cleanup` did it).
fn handle_signals(flag: &Arc<AtomicBool>) -> Result<(), String> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let asked = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        signal_hook::flag::register_conditional_shutdown(signal, 130, Arc::clone(&asked))
            .and_then(|_| signal_hook::flag::register(signal, Arc::clone(&asked)))
            .and_then(|_| signal_hook::flag::register(signal, Arc::clone(flag)))
            .map_err(|e| format!("cannot handle signal {signal}: {e}"))?;
    }
    handle_hangup(flag)
}

/// SIGHUP never exits at once: a terminal that is closed may send it twice, from the shell and from the
/// system (assumed of macOS, not seen). Pinned by
/// `tests::should_only_ask_for_the_end_when_the_terminal_hangs_up_twice`.
fn handle_hangup(flag: &Arc<AtomicBool>) -> Result<(), String> {
    signal_hook::flag::register(signal_hook::consts::SIGHUP, Arc::clone(flag))
        .map(|_| ())
        .map_err(|e| format!("cannot handle a closed terminal: {e}"))
}

/// `cargo xtask hw01`.
pub fn run(options: &Options) -> i32 {
    let refused = |why: String| {
        eprintln!("xtask: hw01: {why}");
        2
    };
    let parts = options.selected();
    if parts.is_empty() && options.cleanup.is_none() {
        return match pins::load(&crate::repo::root().join("tools/hw01/images.toml")) {
            Ok(pins) => {
                print!("{}", list(&pins));
                0
            }
            Err(why) => refused(why),
        };
    }
    if let Err(why) = supported(std::env::consts::OS) {
        return refused(why);
    }
    let interrupt = Arc::new(AtomicBool::new(false));
    let env = match Env::host(Arc::clone(&interrupt)) {
        Ok(env) => env,
        Err(why) => return refused(why),
    };
    if let Some(run_dir) = &options.cleanup {
        if let Err(why) = handle_signals(&interrupt) {
            return refused(why);
        }
        return clean_up(&env, run_dir.as_deref());
    }
    let ready = match prepare(&env, options) {
        Ok(ready) => ready,
        Err(why) => return refused(why),
    };
    env.tell(&format!("the plan\n\n{}", ready.plan));
    let terminal = std::io::stdin().is_terminal();
    let mut answers = std::io::stdin().lock();
    let answer = parts::confirmed(
        options.yes,
        terminal,
        &mut answers,
        &mut *env.out.borrow_mut(),
    )
    .and_then(|yes| {
        let service = ready.parts.contains(&Part::Service);
        if !yes || !service {
            return Ok(yes);
        }
        env.tell(&service::question());
        parts::confirmed_service(terminal, &mut answers, &mut *env.out.borrow_mut())
    });
    match answer {
        Ok(true) => {}
        Ok(false) => {
            env.tell("nothing was started");
            return 0;
        }
        Err(why) => return refused(why),
    }
    // not before: until here nothing was made, and Ctrl-C at the question just ends the command
    if let Err(why) = handle_signals(&interrupt) {
        return refused(why);
    }
    let outcome = execute(&env, options);
    if outcome.report != Value::Null {
        tell(&env, &outcome);
    }
    outcome.code
}

/// The parts and how to run them, for `cargo xtask hw01` alone. Pinned by
/// `tests::should_list_every_part_and_start_nothing_when_none_is_named`.
fn list(pins: &Pins) -> String {
    format!(
        "Checks of mayfly on a real Mac (doc/hw01.md). Each part runs alone; start with the first \
         two:\n\n    cargo xtask hw01 host homes\n\n{}\n`--all` runs every part but `service`. \
         Parts named in one command download an image once.\n",
        parts::describe(&parts::ALL, pins)
    )
}

/// A run that may start.
struct Ready {
    parts: Vec<Part>,
    pins: Pins,
    book: Book,
    /// What an earlier run kept, which this one goes on keeping.
    kept: Option<Kept>,
    plan: String,
}

/// Everything that would stop a run, asked before anything is made: the parts, the pins, a report that
/// cannot be added to, an earlier run that was not cleaned up, too little disk. Pinned by
/// `tests::should_refuse_a_new_part_when_an_earlier_run_was_not_cleaned_up`.
fn prepare(env: &Env, options: &Options) -> Result<Ready, String> {
    let parts = options.selected();
    if let Some(why) = &env.no_launchers
        && let Some(part) = parts.iter().find(|part| part.builds_launchers())
    {
        let part = part.name();
        return Err(format!(
            "the part `{part}` builds mayfly's launchers, and cannot: {why}"
        ));
    }
    let pins = pins::load(&env.pins)?;
    let images = [("linux", &pins.linux), ("macos", &pins.macos)];
    let images =
        images.map(|(name, image)| (name, image.repository.as_str(), image.digest.as_str()));
    let path = options
        .report
        .clone()
        .unwrap_or_else(|| env.repo.join("target").join("hw01-report.json"));
    let book = Book::open(path, &images)?;
    let kept = match last::load(&env.last)? {
        None => {
            // its note is the only way to what it left, and a new run writes over it
            if let Some(Last { run_dir, .. }) = last::noted(&env.last)?
                && !left_outside(env, &run_dir).is_empty()
            {
                return Err(format!(
                    "the folder of an earlier run, {}, is gone, but not everything it made is. \
                     First: `cargo xtask hw01 --cleanup`, then start again",
                    run_dir.display()
                ));
            }
            None
        }
        Some(Last {
            run_dir,
            kept: true,
        }) => Some(Kept {
            images: session::recorded_images(&run_dir)
                .map_err(|why| session::by_hand(env, &run_dir, &why))?,
            bytes: disk::held(&run_dir),
            folder: run_dir,
        }),
        Some(Last { run_dir, .. }) => {
            return Err(format!(
                "an earlier run in {} was not cleaned up, or still goes on in another terminal. \
                 Once it has ended: `cargo xtask hw01 --cleanup`, then start again",
                run_dir.display()
            ));
        }
    };
    let keep_in = options.keep_downloads.then_some(env.keep_parent.as_path());
    if parts.contains(&Part::Service) {
        // after the earlier run, whose service would look like the owner's
        service::free(env)?;
        let folder = match &kept {
            Some(kept) => kept.folder.clone(),
            None => session::run_dir_like(env, keep_in.is_some()),
        };
        service::fits(&folder, kept.is_some() || keep_in.is_some())?;
    }
    let place = match (&kept, keep_in) {
        (Some(kept), _) => kept.folder.as_path(),
        // it may not be there yet
        (None, Some(folder)) => folder.parent().unwrap_or(folder),
        (None, None) => env.temp_parent.as_path(),
    };
    let free = disk::free(place).ok_or_else(|| {
        format!(
            "the free disk space at {} could not be read",
            place.display()
        )
    })?;
    let reserve = env.floor.bytes.load(Ordering::SeqCst);
    parts::fits(&parts, &pins, free, reserve, kept.as_ref())?;
    let plan = parts::plan(&parts, &pins, free, kept.as_ref(), keep_in);
    Ok(Ready {
        parts,
        pins,
        book,
        kept,
        plan,
    })
}

/// How to remove by hand what the run in `run_dir`, which is gone, left elsewhere on this Mac.
fn left_outside(env: &Env, run_dir: &Path) -> Vec<String> {
    let Ok(id) = session::id_of(run_dir) else {
        return Vec::new();
    };
    let mut steps = service::by_hand(env, run_dir, &id);
    steps.extend(session::outside(env, run_dir, &id));
    steps
}

/// [`clean_up`] when the run's folder is gone, and its record with it: macOS deletes old files from
/// the temporary directory. mayfly's service and the job that started a VM are removed, which name the
/// run's folder; anything else that bears the run's name is said. Pinned by
/// `tests::service::should_remove_the_service_when_the_runs_folder_is_gone` and
/// `tests::service::should_name_what_else_a_run_left_when_its_folder_is_gone`.
fn clean_up_outside(env: &Env, run_dir: &Path) -> i32 {
    let id = match session::id_of(run_dir) {
        Ok(id) => id,
        Err(why) => {
            env.tell(&why);
            return 2;
        }
    };
    let folder = run_dir.display();
    let found = !service::by_hand(env, run_dir, &id).is_empty();
    let service::Left { in_use, other } = service::remove(env, run_dir, None);
    let mut left = [in_use, other].concat();
    left.extend(service::unload_vm_job(env, &service::vm_label(&id)).err());
    left.extend(session::outside(env, run_dir, &id));
    for left in &left {
        env.tell(left);
    }
    env.tell(&if !left.is_empty() {
        format!(
            "the folder of the run, {folder}, is gone. NOT everything it left elsewhere was removed: \
             what is left is named above. If none of that is the run's, delete {}, and a new part starts",
            session::quoted(&env.last)
        )
    } else if found {
        format!(
            "the folder of the run, {folder}, was gone already; the service it had installed is removed"
        )
    } else {
        format!(
            "nothing to clean up: the folder of the run, {folder}, is gone, and nothing else that \
             bears its name was found"
        )
    });
    if left.is_empty() {
        last::forget(&env.last, run_dir);
    }
    i32::from(!left.is_empty())
}

/// `hw01 --cleanup [<run dir>]`: replays an earlier run's record (after a crash, a second Ctrl-C, or
/// `--keep-downloads`), deleting exactly what it names and what its own homes still hold, then the
/// directory; prints what it could not delete. Without a directory it is the last run's. Pinned by
/// `tests::should_delete_what_a_crashed_run_recorded_when_cleanup_replays_it`.
pub fn clean_up(env: &Env, run_dir: Option<&Path>) -> i32 {
    let run_dir = match run_dir {
        Some(run_dir) => Ok(Some(run_dir.to_path_buf())),
        None => last::noted(&env.last).map(|last| last.map(|last| last.run_dir)),
    };
    let run_dir = match run_dir {
        Ok(Some(run_dir)) => run_dir,
        Ok(None) => {
            env.tell(&format!(
                "nothing to clean up: {} names no earlier run. After a `cargo clean`, name the run's \
                 folder: `cargo xtask hw01 --cleanup <folder>`",
                env.last.display()
            ));
            return 0;
        }
        Err(why) => {
            env.tell(&why);
            return 2;
        }
    };
    if (run_dir.symlink_metadata()).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return clean_up_outside(env, &run_dir);
    }
    let resumed = pins::load(&env.pins).and_then(|pins| Session::resume(env, pins, &run_dir));
    let mut session = match resumed {
        Ok(session) => session,
        Err(why) => {
            env.tell(&why);
            return 2;
        }
    };
    let leftovers = session.cleanup(false);
    for leftover in &leftovers {
        env.tell(leftover);
    }
    let whole = leftovers.iter().all(|leftover| is_swept(leftover));
    let run_dir = session.run_dir.display();
    env.tell(&if whole {
        format!("cleaned up {run_dir}")
    } else {
        format!("NOT everything of {run_dir} was deleted: what is left is named above")
    });
    i32::from(!whole)
}

/// Whether a leftover is one that cleanup did delete and only reports, since no record named it.
fn is_swept(leftover: &str) -> bool {
    leftover.contains("stopped and deleted")
}

fn version_of(session: &Session<'_>, program: &str, args: &[&str]) -> Option<String> {
    let call = session.user_call(Path::new(program), args, SHORT);
    session.run(&call).ok().filter(|d| d.ok()).map(|d| d.out())
}

fn versions(session: &Session<'_>) -> BTreeMap<String, String> {
    let mut versions = BTreeMap::new();
    let mut put = |key: &str, value: Option<String>| {
        versions.insert(
            key.to_owned(),
            value.unwrap_or_else(|| "unknown".to_owned()),
        );
    };
    put(
        "macos",
        version_of(session, "/usr/bin/sw_vers", &["-productVersion"]),
    );
    put(
        "tart",
        session
            .tart(&["--version"], SHORT)
            .ok()
            .filter(|d| d.ok())
            .map(|d| d.out()),
    );
    put("rustc", version_of(session, "rustc", &["--version"]));
    put("cargo", version_of(session, "cargo", &["--version"]));
    versions
}

/// `caffeinate`, which keeps the Mac from sleeping while nobody touches it: a part can take hours, and
/// a sleeping Mac loses its downloads. Ended when dropped, or by itself when this process has ended.
struct Awake(std::process::Child);

impl Drop for Awake {
    fn drop(&mut self) {
        let _ended = self.0.kill();
        let _reaped = self.0.wait();
    }
}

/// Keeps the Mac awake until the result is dropped, and says so. Pinned by
/// `tests::should_keep_the_mac_awake_when_a_run_starts`.
fn stay_awake(env: &Env) -> Option<Awake> {
    use std::os::unix::process::CommandExt;
    let program = env.caffeinate.as_ref()?;
    let started = std::process::Command::new(program)
        .args(["-i", "-w", &std::process::id().to_string()])
        .env_clear()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // Ctrl-C asks the run to clean up, which it does awake
        .process_group(0)
        .spawn();
    match started {
        Ok(child) => {
            env.tell(
                "this Mac stays awake until the run ends; keep it plugged in and its lid open",
            );
            Some(Awake(child))
        }
        Err(why) => {
            env.tell(&format!(
                "this Mac may fall asleep during the run (caffeinate: {why}): keep it awake yourself"
            ));
            None
        }
    }
}

/// The checkout's commit, `+changes` when it has any.
fn commit(session: &Session<'_>) -> String {
    let repo = session.env.repo.display().to_string();
    let git = |args: &[&str]| {
        let args: Vec<&str> = ["-C", &repo]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        let call = session.user_call(Path::new("git"), &args, SHORT);
        session.run(&call).ok().filter(|d| d.ok()).map(|d| d.out())
    };
    let commit = git(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_owned());
    match git(&["status", "--porcelain"]) {
        Some(changes) if changes.is_empty() => commit,
        _ => format!("{commit}+changes"),
    }
}

/// One whole run: the session, every check of the chosen parts, the report after each, cleanup.
/// Takes every program and fact from `env`, so it runs on Linux against fake-tart in tests.
pub fn execute(env: &Env, options: &Options) -> Outcome {
    let failed = |why: String| {
        env.tell(&why);
        Outcome {
            code: 2,
            report: Value::Null,
            written: None,
            ran: Vec::new(),
            leftovers: Vec::new(),
            loose: Vec::new(),
        }
    };
    let ready = match prepare(env, options) {
        Ok(ready) => ready,
        Err(why) => return failed(why),
    };
    let session = match &ready.kept {
        Some(kept) => Session::reuse(env, ready.pins, &kept.folder),
        None => Session::create(env, ready.pins, options.keep_downloads),
    };
    let mut session = match session {
        Ok(session) => session,
        Err(why) => return failed(why),
    };
    env.tell(&format!(
        "run directory {}; after a crash or a second Ctrl-C, run `cargo xtask hw01 --cleanup`",
        session.run_dir.display()
    ));
    let _awake = stay_awake(env);
    session.about = (commit(&session), versions(&session));
    session.service_user.clone_from(&options.service_user);
    session.book = Some(ready.book);
    let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        checks::all(&mut session, &ready.parts, options.service_user.as_deref());
    }));
    let interrupted = session.interrupted();
    if checked.is_err() {
        session.results.push(CheckResult::fail(
            "hw01",
            "HW-01X",
            vec![Value::String(
                "a check panicked; the run cleaned up and stopped".to_owned(),
            )],
        ));
    }
    if let Some(full) = session.full_disk() {
        env.tell(&full);
        session.results.push(CheckResult::fail(
            "hw01",
            "HW-01X",
            vec![Value::String(full)],
        ));
    }
    session.end_part(if interrupted {
        State::Interrupted
    } else {
        State::Finished
    });
    let leftovers = session.cleanup(options.keep_downloads || ready.kept.is_some());
    let (ran, unwritten) = session.close(&leftovers);
    let book = session.book.take();
    let report = book.as_ref().map_or(Value::Null, |b| b.report().clone());
    let failures = results(&report, &ran)
        .filter(|(status, _)| *status == "fail")
        .count();
    let code = if interrupted && session.full_disk().is_none() {
        130
    } else if failures > 0 || !leftovers.is_empty() || unwritten.is_some() {
        1
    } else {
        0
    };
    Outcome {
        code,
        written: book
            .filter(|_| unwritten.is_none() && !ran.is_empty())
            .map(|b| b.path),
        report,
        ran,
        leftovers,
        loose: session.still_loose(),
    }
}

/// The status and id of each check of `parts` in `report`.
fn results<'r>(report: &'r Value, parts: &'r [Part]) -> impl Iterator<Item = (&'r str, &'r str)> {
    parts
        .iter()
        .filter_map(|part| report["parts"][part.name()]["checks"].as_array())
        .flatten()
        .filter_map(|check| Some((check["status"].as_str()?, check["id"].as_str()?)))
}

/// Says how a run ended: each check, what is left, and where the report is.
fn tell(env: &Env, outcome: &Outcome) {
    let mut counts = BTreeMap::from([("pass", 0), ("fail", 0), ("not_run", 0)]);
    for (status, id) in results(&outcome.report, &outcome.ran) {
        env.tell(&format!("{status:<8} {id}"));
        if let Some(count) = counts.get_mut(status) {
            *count += 1;
        }
    }
    env.tell(&format!(
        "{} pass, {} fail, {} not_run",
        counts["pass"], counts["fail"], counts["not_run"]
    ));
    for leftover in &outcome.leftovers {
        let not = if is_swept(leftover) {
            ""
        } else {
            "NOT deleted: "
        };
        env.tell(&format!("{not}{leftover}"));
    }
    for process in &outcome.loose {
        env.tell(process);
    }
    if let Ok(Some(Last {
        run_dir,
        kept: true,
    })) = last::load(&env.last)
    {
        env.tell(&format!(
            "the images stay in {}, {}; `cargo xtask hw01 --cleanup` removes them",
            run_dir.display(),
            parts::gigabytes(disk::held(&run_dir))
        ));
    }
    if let Some(path) = &outcome.written {
        env.tell(&format!(
            "the report is {}. Nothing was sent: read it, then send that one file yourself \
             (doc/hw01.md)",
            path.display()
        ));
    }
}

#[cfg(test)]
mod tests;
