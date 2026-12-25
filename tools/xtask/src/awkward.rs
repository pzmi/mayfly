//! The `awkward-tests` stage (VER-12): the tests that touch the operating system, run once more
//! in the surroundings a test tends to forget.
//!
//! The other stages run as whoever started them, with their umask, `TMPDIR` and descriptors. A test that
//! passes there can still depend on being root (root passes every ownership check), on umask 022
//! (under 002 every directory a test makes is open to its group, which mayfly refuses), on a
//! `TMPDIR` without links (on macOS `/tmp` and `/var` are links root owns), or on being given no
//! descriptor but its three streams (GitHub's runner leaves two pipes open in every step). This stage
//! makes all four true in one run: another user than root, umask 002, a `TMPDIR` reached through
//! a link root owns, and two pipes at the descriptors [`LEAKED`]. One run is enough because no condition hides another: each adds a refusal
//! or takes a privilege away, and a failure names the path or the call it happened on.
//!
//! **A condition that cannot be made fails the stage by its name**, and [`judge`] checks all of
//! them from inside, through the same runner the tests get, before any test starts. There is no
//! way to run it with fewer.
//!
//! How each is made:
//! - *The user*: started as root (a container), every test binary drops to uid 65534 through
//!   `setpriv`; started as anyone else, that user is kept.
//! - *The link*: root makes it itself; another user takes `/tmp` where that is already such a
//!   link (macOS), else asks `sudo -n`.
//! - *The pipes*: a shell opens them and becomes `cargo`; they go down to the tests as they do in
//!   CI, and the runner refuses to start a test that did not get them.
//! - *Reading the build*: where a directory above the checkout or the target directory is
//!   closed to the other user, the run gets a mount namespace of its own, in which that directory
//!   holds only what the run needs. No mode, owner or mount outside the namespace changes.
//!
//! nextest might still start a test without the runner (a misspelled variable is ignored), so the
//! runner notes each start, and fewer notes than tests fail the stage.
//!
//! What runs is everything but [`LEFT_OUT`], so a new crate is in without anyone remembering it.
//! xtask's own tests then run under umask 002 and with the pipes alone ([`XTASK_FILTER`]).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, chown, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::process::Stage;
use crate::repo;

/// The stage's catalog id.
pub const NAME: &str = "awkward-tests";

/// The stage's display, equal to its catalog command.
pub const DISPLAY: &str = "cargo nextest run --workspace --locked --no-fail-fast -E <all but awkward::LEFT_OUT>, as a user other than root, with umask 002, TMPDIR behind a link root owns and two pipes leaked in";

/// The user and group the tests run as when the stage is started as root: `nobody`, which owns
/// nothing here.
const OTHER_USER: u32 = 65534;

/// The descriptors of the two leaked pipes: as high as the ones GitHub's runner was seen to leak, out
/// of the way of what a test opens itself.
const LEAKED: [u32; 2] = [142, 145];

/// How long processes of the run may take to end after the last test.
const SETTLE: Duration = Duration::from_secs(5);

/// A package this stage does not run, or not whole.
struct LeftOut {
    /// The package.
    package: &'static str,
    /// Why its tests cannot depend on the user, the umask or `TMPDIR`, or cannot run here.
    /// Printed by the stage.
    why: &'static str,
    /// The part that does run, as a nextest filter.
    but: Option<&'static str>,
}

/// The packages left out. Every other package of the workspace runs, a new one included. A
/// package stays here only while its files name no file, process or socket API (the exceptions,
/// run through `but` or read-only, are in the test). Pinned by `should_leave_out_only_code_that_touches_no_file_when_the_list_is_read`.
const LEFT_OUT: &[LeftOut] = &[
    LeftOut {
        package: "xtask",
        why: "runs the developer's own cargo, rustc, git and scanners, which another user cannot; its tests run after this under umask 002 and with the pipes",
        but: None,
    },
    LeftOut {
        package: "mayfly-domain",
        why: "pure",
        but: None,
    },
    LeftOut {
        package: "mayfly-protocol",
        why: "pure",
        but: None,
    },
    LeftOut {
        package: "mayfly-control-domain",
        why: "pure",
        but: None,
    },
    LeftOut {
        package: "mayfly-data-domain",
        why: "pure",
        but: None,
    },
    LeftOut {
        package: "mayfly-control",
        why: "in memory; one test reads committed fixtures",
        but: None,
    },
    LeftOut {
        package: "mayfly-adapter-github",
        why: "loopback HTTP only; one test reads committed fixtures",
        but: None,
    },
    LeftOut {
        package: "mayfly-fake-github",
        why: "loopback HTTP only, but for the tests that start its binary, which run",
        but: Some("test(/^process::/)"),
    },
];

/// The stage, for `test::stages`.
pub fn stage() -> Stage {
    Stage::in_process(NAME, DISPLAY, run).needs("cargo-nextest")
}

/// `program` with the pipes [`LEAKED`] open in it. `bash`, which gets there without a process in
/// between, and as `sh` may know no descriptor above 9. Nobody writes to them.
fn leaking(program: &Path) -> Command {
    let [one, other] = LEAKED;
    let script = format!("exec {one}< <(:) {other}< <(:)\nexec \"$0\" \"$@\"");
    let mut command = Command::new("/bin/bash");
    command
        .args(["--norc", "--noprofile", "-c", &script])
        .arg(program);
    command
}

/// The lines that refuse to start anything without the pipes [`LEAKED`].
fn need_pipes() -> String {
    let [one, other] = LEAKED;
    format!(
        "[ -p /dev/fd/{one} ] && [ -p /dev/fd/{other} ] || {{ echo 'the condition \"two leaked pipes\" does not hold' >&2; exit 1; }}\n"
    )
}

/// The nextest filter: everything but [`LEFT_OUT`].
fn filter() -> String {
    LEFT_OUT
        .iter()
        .map(|out| {
            let package = out.package;
            match out.but {
                None => format!("not package(={package})"),
                Some(but) => format!("(not package(={package}) or {but})"),
            }
        })
        .collect::<Vec<_>>()
        .join(" and ")
}

/// Runs the stage; prints what failed and returns the exit code.
fn run() -> i32 {
    for out in LEFT_OUT {
        eprintln!("xtask: {NAME}: left out: {} ({})", out.package, out.why);
    }
    match try_run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("xtask: {NAME}: {message}");
            1
        }
    }
}

fn try_run() -> Result<i32, String> {
    let surroundings = Surroundings::make()?;
    let ran = both_passes(&surroundings);
    // whatever happened: nothing of the run stays, and what a test left is said
    let left = left_running(surroundings.dir.path(), surroundings.root)?;
    remove(surroundings.dir)?;
    let code = ran?;
    if !left.is_empty() {
        return Err(format!(
            "these processes still name the run's directory; a test that starts one owns its stop:\n{}",
            left.join("\n")
        ));
    }
    Ok(code)
}

/// The run under every condition, then xtask's own tests under umask 002 and with the pipes, as this
/// user:
/// the developer's toolchain is readable to nobody else. Both run, whatever the first finds.
fn both_passes(at: &Surroundings) -> Result<i32, String> {
    let seen = probe(at.command(Path::new("/bin/sh")).arg(&at.runner), PROBE)?;
    judge(&seen, &at.real)?;
    let mut all = at.command(Path::new("cargo"));
    let first = nextest(
        &mut all,
        &filter(),
        &at.runner,
        &at.dir.path().join("starts"),
    );

    let mut shell = leaking(Path::new("/bin/sh"));
    let seen = probe(shell.arg(&at.umask_runner), "umask")?;
    if !is_002(seen.trim()) {
        return Err(format!(
            "conditions that do not hold: umask 002 for xtask ({})",
            seen.trim()
        ));
    }
    let mut own = leaking(Path::new("cargo"));
    own.current_dir(repo::root());
    let starts = at.dir.path().join("xtask-starts");
    let second = nextest(&mut own, XTASK_FILTER, &at.umask_runner, &starts);
    match (first, second) {
        (Err(a), Err(b)) => Err(format!("{a}; {b}")),
        (first, second) => {
            let (first, second) = (first?, second?);
            Ok(if first == 0 { second } else { first })
        }
    }
}

/// xtask's own tests, for the run under umask 002: all but the ones that check the whole tree or
/// a pinned scanner, by name, so a new test is in. They take minutes together and make no file
/// whose mode is judged; the scanners are not installed where this stage runs in CI.
const XTASK_FILTER: &str = "package(=xtask) and not test(/^architecture::/) and not binary(architecture_fixtures) and not binary(security_fixtures)";

/// What `script` prints when `sh` runs it through the runner `command` names.
fn probe(command: &mut Command, script: &str) -> Result<String, String> {
    let seen = command
        .args(["/bin/sh", "-c", script])
        .current_dir(repo::root())
        .output()
        .map_err(|e| format!("cannot start the probe: {e}"))?;
    if !seen.status.success() {
        return Err(format!(
            "the conditions cannot be made here ({}): {}",
            seen.status,
            String::from_utf8_lossy(&seen.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&seen.stdout).into_owned())
}

/// Cargo's arguments for the tests `filter` picks. Never coloured, whatever `CARGO_TERM_COLOR`
/// says (CI sets it to `always`): [`tests_run`] reads the output.
/// Pinned by `should_read_the_count_when_the_environment_asks_for_colour`.
fn nextest_arguments(filter: &str) -> [&str; 9] {
    [
        "nextest",
        "run",
        "--color",
        "never",
        "--workspace",
        "--locked",
        "--no-fail-fast",
        "-E",
        filter,
    ]
}

/// Runs the tests `filter` picks through `runner`, which notes each start in `starts`, and fails
/// when a test ran past it: then none of the conditions held for that test.
fn nextest(
    command: &mut Command,
    filter: &str,
    runner: &Path,
    starts: &Path,
) -> Result<i32, String> {
    // the probe's own start is no test's
    std::fs::write(starts, "").map_err(|e| format!("cannot count the starts: {e}"))?;
    let mut child = command
        .args(nextest_arguments(filter))
        .env(
            runner_variable(&host_triple()?),
            format!("/bin/sh {}", runner.display()),
        )
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run cargo nextest: {e}"))?;
    let mut ran = None;
    let mut stderr = BufReader::new(child.stderr.take().ok_or("nextest has no stderr")?);
    let mut raw = Vec::new();
    while stderr.read_until(b'\n', &mut raw).is_ok_and(|n| n > 0) {
        let line = String::from_utf8_lossy(&raw);
        eprint!("{line}");
        ran = tests_run(&line).or(ran);
        raw.clear();
    }
    let status = child
        .wait()
        .map_err(|e| format!("cannot wait for cargo nextest: {e}"))?;
    let code = status.code().unwrap_or(1);
    match ran {
        Some(ran) => through_the_runner(ran, &std::fs::read_to_string(starts).unwrap_or_default())
            .map(|()| code),
        // a build that failed says so itself
        None if code != 0 => Ok(code),
        None => Err("nextest did not say how many tests it ran".to_owned()),
    }
}

/// The number of tests in nextest's summary line (`Summary [ 1.2s] 3 tests run: ..`, or
/// `2/3 tests run` when it stopped early); `None` for any other line.
fn tests_run(line: &str) -> Option<usize> {
    let (_, counted) = line
        .trim_start()
        .strip_prefix("Summary [")?
        .split_once(']')?;
    let mut words = counted.split_whitespace();
    let ran = words.next()?.split('/').next()?.parse().ok()?;
    words
        .next()
        .is_some_and(|word| word.starts_with("test"))
        .then_some(ran)
}

/// Checks that each of `ran` tests was started by the runner, which wrote one line of `starts`
/// for each.
fn through_the_runner(ran: usize, starts: &str) -> Result<(), String> {
    let started = starts.lines().count();
    if started < ran {
        return Err(format!(
            "conditions that did not hold: only {started} of {ran} tests were started through the runner that makes them"
        ));
    }
    Ok(())
}

/// Removes the run's directory, with the folders in it that a test made read-only, which their
/// owner cannot empty otherwise.
fn remove(dir: tempfile::TempDir) -> Result<(), String> {
    // what stays closed shows in the removal
    let _ = Command::new("chmod")
        .args(["-R", "u+rwx"])
        .arg(dir.path())
        .output();
    let path = dir.path().to_path_buf();
    dir.close()
        .map_err(|e| format!("cannot remove {}: {e}", path.display()))
}

/// Prints what a test finds: its user, its umask, where `TMPDIR` leads, and that it can write
/// there and read the checkout. Runs in the checkout, through the runner.
const PROBE: &str = r#"set -eu
echo "uid $(id -u)"
echo "umask $(umask)"
echo "tmpdir $(cd "$TMPDIR" && pwd -P)"
for fd in /dev/fd/*; do if [ -p "$fd" ]; then echo "pipe ${fd##*/}"; fi; done
mkdir "$TMPDIR/probe"
rmdir "$TMPDIR/probe"
cat Cargo.toml > /dev/null
"#;

/// Whether a shell's `umask` printed 002, in any of its spellings.
fn is_002(umask: &str) -> bool {
    umask.trim_start_matches('0') == "2"
}

/// Checks the probe's answers against the promised conditions; `real` is where the link leads.
/// Names every condition that does not hold.
fn judge(seen: &str, real: &Path) -> Result<(), String> {
    let answer = |key: &str| {
        seen.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
            .unwrap_or("not told")
    };
    let mut wrong = Vec::new();
    let uid = answer("uid");
    if !uid.parse::<u32>().is_ok_and(|uid| uid != 0) {
        wrong.push(format!("a user other than root (uid {uid})"));
    }
    let umask = answer("umask");
    if !is_002(umask) {
        wrong.push(format!("umask 002 (umask {umask})"));
    }
    let tmpdir = answer("tmpdir");
    if Path::new(tmpdir) != real {
        wrong.push(format!(
            "TMPDIR behind a link root owns (it leads to {tmpdir}, not {})",
            real.display()
        ));
    }
    for fd in LEAKED {
        if !seen.lines().any(|line| line == format!("pipe {fd}")) {
            wrong.push(format!("a leaked pipe at descriptor {fd}"));
        }
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(format!("conditions that do not hold: {}", wrong.join("; ")))
    }
}

/// The run's directory and how to start a program in its surroundings.
struct Surroundings {
    /// Removed on drop.
    dir: tempfile::TempDir,
    /// Where `TMPDIR` leads, without links.
    real: PathBuf,
    /// The script every test binary is started through.
    runner: PathBuf,
    /// The script xtask's own tests are started through, which sets the umask alone.
    umask_runner: PathBuf,
    /// Whether the stage was started as root, so that its tests run as [`OTHER_USER`].
    root: bool,
    /// The script that makes the mount namespace, when one is needed.
    namespace: Option<PathBuf>,
}

impl Surroundings {
    fn make() -> Result<Self, String> {
        let root = rustix::process::geteuid().is_root();
        // Always `/tmp`: a `TMPDIR` of one's own may be long, and a socket's path is limited to
        // about a hundred bytes.
        let temp = Path::new("/tmp");
        let dir = tempfile::Builder::new()
            .prefix("mfawk")
            .tempdir_in(temp)
            .map_err(|e| format!("cannot make a directory in /tmp: {e}"))?;
        let io = |what: &str, e: std::io::Error| format!("cannot {what}: {e}");
        let open = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .map_err(|e| io("set a mode", e))
        };
        open(dir.path(), 0o755)?;
        for name in ["real", "home"] {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).map_err(|e| io("make a directory", e))?;
            open(&path, 0o700)?;
            if root {
                chown(&path, Some(OTHER_USER), Some(OTHER_USER))
                    .map_err(|e| io("give a directory to the other user", e))?;
            }
        }
        let made = dir.path().join("real");
        let real = made
            .canonicalize()
            .map_err(|e| io("follow the directory", e))?;
        let tmpdir = if link_of_root(temp) {
            made
        } else {
            let link = dir.path().join("link");
            make_link_of_root(&made, &link, root)?;
            link
        };
        let runner = dir.path().join("runner");
        let host = runner_variable(&host_triple()?);
        let home = dir.path().join("home");
        let starts = dir.path().join("starts");
        let script = runner_script(&host, &starts, &home, &tmpdir, root);
        std::fs::write(&runner, script).map_err(|e| io("write the runner", e))?;
        open(&runner, 0o755)?;
        // without links, which `hw01` refuses above its folder
        let top = real.parent().unwrap_or(&real);
        let plain = top.join("plain");
        std::fs::create_dir(&plain).map_err(|e| io("make a directory", e))?;
        open(&plain, 0o700)?;
        let umask_runner = dir.path().join("umask-runner");
        let script = umask_runner_script(&host, &top.join("xtask-starts"), &plain);
        std::fs::write(&umask_runner, script).map_err(|e| io("write the runner", e))?;
        let namespace = if root {
            namespace_script(dir.path(), &needed()?)
                .map(|script| {
                    let path = dir.path().join("namespace");
                    std::fs::write(&path, script).map_err(|e| io("write the namespace", e))?;
                    Ok::<_, String>(path)
                })
                .transpose()?
        } else {
            None
        };
        Ok(Self {
            dir,
            real,
            runner,
            umask_runner,
            root,
            namespace,
        })
    }

    /// `program` in the checkout, inside the mount namespace when one is needed.
    fn command(&self, program: &Path) -> Command {
        let mut command = match &self.namespace {
            None => leaking(program),
            Some(script) => {
                let mut command = leaking(Path::new("unshare"));
                command
                    .args(["--mount", "/bin/sh"])
                    .arg(script)
                    .arg(program);
                command
            }
        };
        command.current_dir(repo::root());
        command
    }
}

/// Whether `path` is a symbolic link owned by root.
fn link_of_root(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink() && m.uid() == 0)
}

/// Makes `link`, owned by root, to `target`.
fn make_link_of_root(target: &Path, link: &Path, root: bool) -> Result<(), String> {
    let made = if root {
        symlink(target, link).map_err(|e| e.to_string())
    } else {
        Command::new("sudo")
            .args(["-n", "ln", "-s"])
            .args([target, link])
            .output()
            .map_err(|e| format!("sudo: {e}"))
            .and_then(|out| {
                if out.status.success() {
                    Ok(())
                } else {
                    Err(String::from_utf8_lossy(&out.stderr).trim().to_owned())
                }
            })
    };
    made.and_then(|()| {
        if link_of_root(link) {
            Ok(())
        } else {
            Err("the link is not root's".to_owned())
        }
    })
    .map_err(|e| {
        format!(
            "cannot make the condition \"TMPDIR behind a link root owns\": {e}. It takes root, or sudo without a password (`sudo -v` first)"
        )
    })
}

/// The lines that note a test's start in `starts`: one for each, none when nextest only asks a
/// binary for its list.
fn note_start(starts: &Path) -> String {
    format!(
        "case \" $* \" in *' --list '*) ;; *) echo start >> {} ;; esac\n",
        quoted(starts)
    )
}

/// The script each test binary runs through. It takes the runner's variable away again, because
/// `assert_cmd` would start the binaries under test through it, and the certificate variables,
/// which may name a file only the first user can read.
fn runner_script(variable: &str, starts: &Path, home: &Path, tmpdir: &Path, root: bool) -> String {
    let drop = if root {
        format!("setpriv --reuid={OTHER_USER} --regid={OTHER_USER} --clear-groups ")
    } else {
        String::new()
    };
    let note = note_start(starts) + &need_pipes();
    let home = quoted(home);
    let tmpdir = quoted(tmpdir);
    format!(
        "#!/bin/sh\nset -eu\n{note}umask 002\nunset {variable} SSL_CERT_FILE SSL_CERT_DIR\nexport HOME={home} TMPDIR={tmpdir} TMP={tmpdir} TEMP={tmpdir}\nexec {drop}\"$@\"\n"
    )
}

/// The script xtask's own tests run through: this user, umask 002, the pipes, and a `TMPDIR` in the run's
/// directory, by which a process they leave behind is found.
fn umask_runner_script(variable: &str, starts: &Path, tmpdir: &Path) -> String {
    let note = note_start(starts) + &need_pipes();
    let tmpdir = quoted(tmpdir);
    format!(
        "#!/bin/sh\nset -eu\n{note}umask 002\nunset {variable}\nexport TMPDIR={tmpdir} TMP={tmpdir} TEMP={tmpdir}\nexec \"$@\"\n"
    )
}

/// The directories the run reads: the checkout, the target directory, and Cargo's and rustup's.
fn needed() -> Result<Vec<PathBuf>, String> {
    let metadata = cargo_metadata::MetadataCommand::new()
        .manifest_path(repo::root().join("Cargo.toml"))
        .no_deps()
        .exec()
        .map_err(|e| format!("cargo metadata: {e}"))?;
    let target = metadata.target_directory.into_std_path_buf();
    std::fs::create_dir_all(&target).map_err(|e| format!("the target directory: {e}"))?;
    let mut dirs = vec![repo::root(), target];
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    for (variable, default) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        dirs.extend(
            std::env::var_os(variable)
                .map(PathBuf::from)
                .or_else(|| user_home.as_ref().map(|home| home.join(default)))
                .filter(|dir| dir.is_dir()),
        );
    }
    Ok(dirs)
}

/// The highest directory above `path` that other users cannot enter.
fn closed_above(path: &Path) -> Option<PathBuf> {
    let mut above: Vec<&Path> = path.ancestors().skip(1).collect();
    above.reverse();
    above
        .into_iter()
        .find(|dir| std::fs::metadata(dir).is_ok_and(|m| m.mode() & 0o001 == 0))
        .map(Path::to_path_buf)
}

/// The script that opens the way to the first two of `needed` (the checkout and the target
/// directory) in a mount namespace, or `None` when nothing above them is closed: each closed
/// directory is covered by an empty one, in which the needed directories below it appear again.
/// Pinned by `should_cover_only_the_closed_directory_when_the_way_to_the_checkout_is_closed`.
fn namespace_script(dir: &Path, needed: &[PathBuf]) -> Option<String> {
    let mut covered: Vec<PathBuf> = needed
        .iter()
        .take(2)
        .filter_map(|p| closed_above(p))
        .collect();
    covered.sort();
    covered.dedup();
    if covered.is_empty() {
        return None;
    }
    let below: Vec<&PathBuf> = needed
        .iter()
        .filter(|path| covered.iter().any(|top| path.starts_with(top)))
        .filter(|path| !needed.iter().any(|p| p != *path && path.starts_with(p)))
        .collect();
    let mut script = String::from("set -eu\n");
    for (i, path) in below.iter().enumerate() {
        let kept = quoted(&dir.join(format!("kept{i}")));
        let _ = writeln!(
            script,
            "mkdir -p {kept}\nmount --rbind {} {kept}",
            quoted(path)
        );
    }
    for top in &covered {
        let _ = writeln!(script, "mount -t tmpfs -o mode=0755 none {}", quoted(top));
    }
    for (i, path) in below.iter().enumerate() {
        let kept = quoted(&dir.join(format!("kept{i}")));
        let path = quoted(path);
        let _ = writeln!(script, "mkdir -p {path}\nmount --rbind {kept} {path}");
    }
    let _ = writeln!(script, "cd {}\nexec \"$@\"", quoted(needed.first()?));
    Some(script)
}

/// `path` as one word of a shell script.
fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

/// The triple this toolchain builds for by default.
fn host_triple() -> Result<String, String> {
    let out = Command::new("rustc")
        .arg("-vV")
        .current_dir(repo::root())
        .output()
        .map_err(|e| format!("rustc -vV: {e}"))?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::to_owned)
        .ok_or_else(|| "rustc -vV names no host".to_owned())
}

/// The variable that names Cargo's (and nextest's) target runner for `triple`.
fn runner_variable(triple: &str) -> String {
    format!(
        "CARGO_TARGET_{}_RUNNER",
        triple.to_uppercase().replace(['-', '.'], "_")
    )
}

/// The options of `ps` that list every process, whole lines, without and with its environment
/// after its arguments: a VM's shim and `tart run` may name the test's directory only there.
#[cfg(target_os = "macos")]
const PS: [&str; 2] = ["-axww", "-axEww"];
/// The options of `ps` that list every process, whole lines, without and with its environment
/// after its arguments: a VM's shim and `tart run` may name the test's directory only there.
#[cfg(not(target_os = "macos"))]
const PS: [&str; 2] = ["axww", "axeww"];

/// A process that names the run's directory.
#[derive(Debug, PartialEq, Eq)]
struct Left {
    pid: i32,
    /// Its arguments, never its environment, which may hold a secret.
    args: String,
    /// Whether the run started it, as far as can be told: only then it is killed.
    ours: bool,
}

/// The processes that still name `dir` once [`SETTLE`] has passed, one line each. Those the run
/// started are killed; any other (someone's `tail` of a file in there) is only named. A process
/// that names `dir` in neither its arguments nor its environment is not found.
fn left_running(dir: &Path, root: bool) -> Result<Vec<String>, String> {
    let me = rustix::process::geteuid().as_raw();
    let other = root.then_some(OTHER_USER);
    let start = Instant::now();
    loop {
        let [plain, whole] = PS.map(processes);
        let found = naming(&plain?, &whole?, dir, me, other);
        if !found.is_empty() && start.elapsed() < SETTLE {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        for left in found.iter().filter(|left| left.ours) {
            if let Some(pid) = rustix::process::Pid::from_raw(left.pid) {
                // one that ended by itself in between is what was wanted
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
        return Ok(found
            .into_iter()
            .map(|left| {
                let done = if left.ours {
                    "killed"
                } else {
                    "not killed: maybe not a test's"
                };
                format!("  {} {} ({done})", left.pid, left.args)
            })
            .collect());
    }
}

/// `ps` under `options`: the id, user and arguments of every process.
fn processes(options: &str) -> Result<String, String> {
    let out = Command::new("ps")
        .args([options, "-o", "pid=,uid=,args="])
        .output()
        .map_err(|e| format!("cannot list the processes the tests left: {e}"))?;
    if !out.status.success() {
        return Err(format!("ps failed: {}", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The processes of two `ps` listings, `plain` and `whole` (the same with environments), that
/// name `dir`. One is the run's own when the user `other`, whom only the run uses, runs it, or
/// when `me` does and its environment names `dir`: a person's command names it as an argument.
fn naming(plain: &str, whole: &str, dir: &Path, me: u32, other: Option<u32>) -> Vec<Left> {
    let dir = dir.display().to_string();
    let read = |line: &str| -> Option<(i32, u32, String)> {
        let (pid, rest) = line.trim_start().split_once(' ')?;
        let (uid, args) = rest.trim_start().split_once(' ')?;
        Some((pid.parse().ok()?, uid.parse().ok()?, args.trim().to_owned()))
    };
    let shown: BTreeMap<i32, String> = plain
        .lines()
        .filter_map(read)
        .map(|(pid, _, args)| (pid, args))
        .collect();
    whole
        .lines()
        .filter(|line| line.contains(&dir))
        .filter_map(read)
        .map(|(pid, uid, line)| {
            // one that started between the two listings shows no arguments and is not killed
            let environment = shown.get(&pid).and_then(|args| line.strip_prefix(args));
            Left {
                pid,
                args: shown.get(&pid).cloned().unwrap_or_default(),
                ours: other == Some(uid)
                    || (uid == me && environment.is_some_and(|e| e.contains(&dir))),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a source file names when it reaches for a file, a process or a socket file.
    const TOUCHES: &[&str] = &[
        "fs::",
        "std::fs",
        "std::process",
        "tokio::process",
        "std::os::",
        "tempfile",
        "temp_dir",
        "rustix",
        "UnixStream",
        "UnixListener",
        "assert_cmd",
        "testkit_shared::world",
    ];

    /// Files of [`LEFT_OUT`] packages that touch it all the same: they read committed fixtures
    /// only, or run through `but`.
    const TOUCHING: &[(&str, &str)] = &[
        ("mayfly-control", "tests/store/codec.rs"),
        ("mayfly-control", "tests/store/quarantine.rs"),
        ("mayfly-adapter-github", "tests/client/replay.rs"),
        ("mayfly-fake-github", "src/bin/mayfly-fake-github.rs"),
        ("mayfly-fake-github", "tests/wire/process.rs"),
    ];

    fn sources(dir: &Path, into: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                sources(&path, into);
            } else if path.extension().is_some_and(|e| e == "rs") {
                into.push(path);
            }
        }
    }

    #[test]
    fn should_leave_out_only_code_that_touches_no_file_when_the_list_is_read() {
        // given: every package left out but xtask, whose reason is another
        let crates = LEFT_OUT.iter().filter(|out| out.package != "xtask");
        let mut wrong = Vec::new();

        // when
        for out in crates {
            let root = repo::root().join("crates").join(out.package);
            let mut files = Vec::new();
            for part in ["src", "tests", "benches"] {
                sources(&root.join(part), &mut files);
            }
            assert!(!files.is_empty(), "no such crate: {}", out.package);
            let touching: Vec<PathBuf> = TOUCHING
                .iter()
                .filter(|(package, _)| *package == out.package)
                .map(|(_, file)| root.join(file))
                .collect();
            for file in &files {
                let text = std::fs::read_to_string(file).expect("a source file");
                let touches = TOUCHES.iter().any(|t| text.contains(t));
                if touches != touching.contains(file) {
                    wrong.push(file.display().to_string());
                }
            }
            for file in touching {
                assert!(files.contains(&file), "stale: {}", file.display());
            }
        }

        // then
        assert!(
            wrong.is_empty(),
            "these files touch the operating system but would not run in {NAME}, or are listed and touch nothing: {wrong:#?}"
        );
    }

    #[test]
    fn should_run_every_package_not_named_when_the_filter_is_built() {
        // given
        let names: Vec<&str> = LEFT_OUT.iter().map(|out| out.package).collect();

        // when
        let filter = filter();

        // then: only exclusions, so a new crate runs
        assert_eq!(filter.matches("not package(=").count(), names.len());
        assert!(filter.contains("not package(=xtask) and "), "{filter}");
        assert!(
            filter.contains("(not package(=mayfly-fake-github) or test(/^process::/))"),
            "{filter}"
        );
    }

    #[test]
    fn should_name_each_condition_that_does_not_hold_when_the_probe_answers() {
        // given
        let real = Path::new("/private/run/real");
        let good = "uid 65534\numask 0002\ntmpdir /private/run/real\npipe 1\npipe 142\npipe 145\n";
        let cases = [
            (
                "uid 0\numask 0002\ntmpdir /private/run/real\n",
                "a user other than root",
            ),
            (
                "uid 501\numask 0022\ntmpdir /private/run/real\n",
                "umask 002 (umask 0022)",
            ),
            (
                "uid 501\numask 002\ntmpdir /tmp\n",
                "TMPDIR behind a link root owns",
            ),
            ("", "a user other than root (uid not told); umask 002"),
            (
                "uid 501\numask 002\ntmpdir /private/run/real\npipe 142\n",
                "a leaked pipe at descriptor 145",
            ),
        ];

        // when
        let held = judge(good, real);
        let refused = cases.map(|(seen, _)| judge(seen, real));

        // then
        assert_eq!(held, Ok(()));
        for (answer, (_, name)) in refused.iter().zip(cases) {
            let message = answer.as_ref().expect_err("refused");
            assert!(message.contains(name), "{message}");
        }
    }

    #[test]
    fn should_hand_the_pipes_down_and_refuse_a_start_without_them_when_a_runner_starts() {
        // given: both runners, with a file of their own for the starts
        let dir = tempfile::tempdir().expect("tempdir");
        let (starts, tmpdir) = (dir.path().join("starts"), dir.path());
        let scripts = [
            runner_script("RUNNER", &starts, tmpdir, tmpdir, false),
            umask_runner_script("RUNNER", &starts, tmpdir),
        ];
        let sees = r#"for fd in /dev/fd/*; do if [ -p "$fd" ]; then echo "${fd##*/}"; fi; done"#;

        // when
        let ran = scripts.map(|script| {
            let runner = dir.path().join("runner");
            std::fs::write(&runner, script).expect("written");
            // this test may have been given such pipes itself
            let mut closed = Command::new("/bin/bash");
            closed.args(["-c", "exec 142<&- 145<&-; exec \"$0\" \"$@\"", "/bin/sh"]);
            [leaking(Path::new("/bin/sh")), closed].map(|mut shell| {
                let out = shell
                    .arg(&runner)
                    .args(["/bin/sh", "-c", sees])
                    .output()
                    .expect("it runs");
                let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
                (out.status.success(), text(&out.stdout), text(&out.stderr))
            })
        });

        // then
        for [with, without] in ran {
            let seen: Vec<&str> = with.1.lines().collect();
            assert!(with.0, "{}", with.2);
            assert!(seen.contains(&"142") && seen.contains(&"145"), "{seen:?}");
            assert!(!without.0);
            assert!(without.2.contains("two leaked pipes"), "{}", without.2);
        }
    }

    #[test]
    fn should_cover_only_the_closed_directory_when_the_way_to_the_checkout_is_closed() {
        // given
        // in `/tmp`, open to all whatever `TMPDIR` is: only `closed` may close the way
        let dir = tempfile::tempdir_in("/tmp").expect("tempdir");
        let top = dir.path().canonicalize().expect("the directory");
        let mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
        };
        mode(&top, 0o755);
        let closed = top.join("closed");
        let repo = closed.join("it's");
        std::fs::create_dir_all(repo.join("target")).expect("a checkout");
        std::fs::create_dir_all(closed.join("cargo")).expect("a cargo home");
        mode(&closed, 0o700);
        let needed = [repo.clone(), repo.join("target"), closed.join("cargo")];
        let run = Path::new("/run-dir");

        // when
        let script = namespace_script(run, &needed);
        mode(&closed, 0o755);
        let open = namespace_script(run, &needed);

        // then: the target directory comes with the checkout it lies in
        let script = script.expect("a namespace");
        let quoted_repo = format!("'{}/it'\\''s'", closed.display());
        assert!(
            script.contains(&format!(
                "mkdir -p '/run-dir/kept0'\nmount --rbind {quoted_repo} '/run-dir/kept0'"
            )),
            "{script}"
        );
        assert!(
            script.contains(&format!("none '{}'\n", closed.display())),
            "{script}"
        );
        assert_eq!(script.matches("mount -t tmpfs").count(), 1, "{script}");
        assert_eq!(script.matches("--rbind").count(), 4, "{script}");
        assert_eq!(open, None);
    }

    #[test]
    fn should_drop_the_user_only_when_started_as_root() {
        // given
        let (home, tmpdir) = (Path::new("/r/home"), Path::new("/r/link"));
        let starts = Path::new("/r/starts");

        // when
        let root = runner_script("CARGO_TARGET_X_RUNNER", starts, home, tmpdir, true);
        let other = runner_script("CARGO_TARGET_X_RUNNER", starts, home, tmpdir, false);

        // then
        assert!(root.contains("exec setpriv --reuid=65534 --regid=65534 --clear-groups \"$@\""));
        assert!(other.contains("exec \"$@\""));
        for script in [root, other] {
            assert!(script.contains("umask 002\n"), "{script}");
            assert!(script.contains("TMPDIR='/r/link'"), "{script}");
            assert!(script.contains("unset CARGO_TARGET_X_RUNNER "), "{script}");
        }
        assert_eq!(
            runner_variable("aarch64-apple-darwin"),
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER"
        );
    }

    #[test]
    fn should_kill_only_what_the_run_started_when_a_process_names_the_directory() {
        // given: a VM of the other user, one of this user, this user's `tail` of a log in there,
        // someone else's process, and one that names another directory
        let dir = Path::new("/tmp/mfawkA");
        let plain = "   41 65534 /t/tart run mf-1\n   42 1000 /t/tart run mf-2\n   43 1000 tail -f /tmp/mfawkA/log\n   44 0 ls /tmp/mfawkA\n   45 1000 /t/tart run mf-3\n";
        let whole = "   41 65534 /t/tart run mf-1 TART_HOME=/tmp/mfawkA/w TOKEN=secret\n   42 1000 /t/tart run mf-2 TART_HOME=/tmp/mfawkA/w\n   43 1000 tail -f /tmp/mfawkA/log HOME=/h\n   44 0 ls /tmp/mfawkA HOME=/\n   45 1000 /t/tart run mf-3 TART_HOME=/tmp/other\n";
        let left = |pid, args: &str, ours| Left {
            pid,
            args: args.to_owned(),
            ours,
        };

        // when
        let found = naming(plain, whole, dir, 1000, Some(65534));

        // then: and no environment is shown
        assert_eq!(
            found,
            [
                left(41, "/t/tart run mf-1", true),
                left(42, "/t/tart run mf-2", true),
                left(43, "tail -f /tmp/mfawkA/log", false),
                left(44, "ls /tmp/mfawkA", false),
            ]
        );
    }

    #[test]
    fn should_fail_when_tests_ran_past_the_runner() {
        // given
        let whole = "     Summary [ 329.843s] 1071 tests run: 1071 passed (3 slow), 55 skipped\n";
        let cut = "     Summary [  29.090s] 379/463 tests run: 378 passed, 1 failed, 0 skipped\n";
        let one = "     Summary [   0.009s] 1 test run: 1 passed, 3 skipped\n";
        let other = "        PASS [   0.001s] (1/1) p should_say_3_tests_run\n";

        // when
        let counts = [whole, cut, one, other].map(tests_run);

        // then
        assert_eq!(counts, [Some(1071), Some(379), Some(1), None]);
        assert_eq!(through_the_runner(2, "start\nstart\n"), Ok(()));
        for (starts, said) in [("", "only 0 of 2"), ("start\n", "only 1 of 2")] {
            let message = through_the_runner(2, starts).expect_err("refused");
            assert!(message.contains(said), "{message}");
        }
    }

    #[test]
    fn should_read_the_count_when_the_environment_asks_for_colour() {
        // given: the summary as nextest writes it under CARGO_TERM_COLOR=always
        let coloured = "\u{1b}[32;1m     Summary\u{1b}[0m [   0.009s] \u{1b}[1m1\u{1b}[0m test run: \u{1b}[1m1\u{1b}[0m \u{1b}[32;1mpassed\u{1b}[0m\n";
        let plain = "     Summary [   0.009s] 1 test run: 1 passed\n";

        // when
        let arguments = nextest_arguments("all()");

        // then: a coloured line would give no count, so none is asked for, over the variable
        assert_eq!([coloured, plain].map(tests_run), [None, Some(1)]);
        let colour = arguments.windows(2).find(|pair| pair[0] == "--color");
        assert_eq!(colour, Some(&["--color", "never"][..]));
        assert_eq!(arguments.last(), Some(&"all()"));
    }

    #[test]
    fn should_note_a_start_but_no_listing_when_a_script_runs_a_test() {
        // given
        let dir = tempfile::tempdir().expect("tempdir");
        let (script, starts) = (dir.path().join("runner"), dir.path().join("starts"));
        let text = umask_runner_script("CARGO_TARGET_X_RUNNER", &starts, dir.path());
        std::fs::write(&script, text).expect("the runner");
        let run = |args: &[&str]| {
            let mut command = leaking(Path::new("/bin/sh"));
            command
                .arg(&script)
                .args(["/bin/sh", "-c", "umask; echo $TMPDIR"]);
            command.args(args).output().expect("run it")
        };

        // when
        let ran = run(&["test", "--exact", "a"]);
        let listed = run(&["test", "--list", "--format", "terse"]);

        // then
        let shown = String::from_utf8_lossy(&ran.stdout);
        let (umask, tmpdir) = shown.trim().split_once('\n').expect("two lines");
        assert!(is_002(umask), "{shown}");
        assert_eq!(Path::new(tmpdir), dir.path());
        assert!(listed.status.success());
        assert_eq!(std::fs::read_to_string(&starts).expect("starts"), "start\n");
    }

    #[test]
    fn should_leave_nothing_behind_when_a_test_made_a_read_only_folder() {
        // given
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_path_buf();
        let closed = path.join("closed");
        std::fs::create_dir(&closed).expect("a folder");
        std::fs::write(closed.join("file"), "").expect("a file");
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o500)).expect("mode");

        // when
        let removed = remove(dir);

        // then
        assert_eq!(removed, Ok(()));
        assert!(!path.exists());
    }

    #[test]
    fn should_kill_a_leftover_and_spare_a_reader_when_both_name_the_directory() {
        // given: a child whose environment names a directory of ours, and one whose arguments do
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("log");
        std::fs::write(&log, "").expect("a log");
        let mut child = Command::new("sleep")
            .arg("600")
            .env("TART_HOME", dir.path())
            .spawn()
            .expect("a process to leave behind");
        let mut reader = Command::new("tail")
            .arg("-f")
            .arg(&log)
            .env_remove("TMPDIR")
            .spawn()
            .expect("a reader");

        // when
        let left = left_running(dir.path(), false).expect("a listing");
        let spared = reader.try_wait().expect("look at the reader");
        reader.kill().expect("stop the reader");
        reader.wait().expect("reap the reader");
        let status = child.wait().expect("reap the leftover");

        // then
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(left.contains(&format!("  {} sleep 600 (killed)", child.id())));
        assert!(
            left.iter()
                .any(|l| l.contains("tail -f") && l.contains("(not killed")),
            "{left:?}"
        );
        assert!(!status.success(), "killed: {status}");
        assert_eq!(spared, None, "the reader still runs");
    }
}
