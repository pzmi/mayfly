//! A guest's own files, and the commands that change them: what a guest is once a launcher has to
//! be put into it (ADR 0097).
//!
//! By default every guest has the emulated launcher (`guest`), no files, and any other command only
//! recorded. A test that needs more writes `$TART_HOME/guest.toml`, apart from `faults.toml` so that
//! a rewritten fault file does not change what the guests are:
//!
//! ```toml
//! launcher = "absent"   # "baked" (default) | "absent" | "real"
//! uid = 501             # optional: who `tart exec` runs as (default: this process's user)
//! gid = 20              # optional (default: this process's group)
//! sudo = true           # optional: whether `sudo -n` works for that user (default true)
//! ```
//!
//! With `absent` and `real` a guest has a file tree, `$TART_HOME/guests/<name>/`. An image's tree is
//! a copy of `$TART_HOME/image-root/` (absent: empty), which the lab may fill with what the image
//! brings, such as `/usr/bin/curl`; a clone of a local VM gets a copy of that VM's tree. `exec` then
//! does these on the tree, and nothing else:
//!
//! ```text
//! /usr/bin/id -u | -g
//! /bin/mkdir -p <path>
//! /bin/dd of=<path>            stdin becomes the file, under `exec -i`
//! /bin/chmod <octal> <path>
//! /bin/mv -f <from> <to>
//! /usr/bin/sudo -n <one of the above, or the launcher>
//! ```
//!
//! Paths are absolute and hold no `..`; the tree is root's, so a change takes uid 0 or `sudo`. A
//! program that is not one of them is recorded, as by default.
//!
//! The launcher answers only once its file is there and executable; before that the exec fails as
//! for any program the guest lacks. Tart's text and exit code for that are assumed, not recorded
//! (HW-01). With `absent` the file is not run: the emulated launcher answers, and `setup` and
//! `version` name the SHA-256 of the file, so a caller sees which bytes arrived.
//!
//! With `real` the file itself runs, as a child of this process on its own standard streams, in a
//! process group of its own: ending `tart exec` need not end what runs in the guest. It finds the
//! guest's MAC and uptime under the tree's `sys` and `proc`. It works from its own path (ADR 0097
//! decision 4), so it needs no word that it is in a fake. Only on Linux, where the guest's processes
//! can be found by their working directory: `stop`, `delete` and the next `run` end them, as the
//! end of a VM does. After a SIGKILL of a foreground `run` they stay until one of those. A fault
//! rule for the emulated launcher (`job_*`, `launch_exit_code`, `echo_stdin`, `corrupt_output`) is
//! refused there, not ignored. The log holds no `stdin` record of a real launcher's: its stdin never
//! passes through the fake.
//!
//! Pinned by `tests/cli/inside.rs`.

use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, lchown, symlink};
use std::os::unix::process::CommandExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::commands::{Ctx, Done, local_vm};
use crate::fail::Fail;
use crate::faults::{Action, Rule};
use crate::guest::LAUNCHER;
use crate::home::{Home, Lock};
use crate::timefmt::now_ms;
use crate::vm::kill_hard;

/// Whether this system has the `/proc` that [`end`] finds a guest's processes in.
#[cfg(target_os = "linux")]
const FINDS_PROCESSES: bool = true;
/// Whether this system has the `/proc` that [`end`] finds a guest's processes in.
#[cfg(not(target_os = "linux"))]
const FINDS_PROCESSES: bool = false;

/// Which launcher the guests have.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Launcher {
    /// The emulated one, from the start; guests have no files.
    #[default]
    Baked,
    /// None until its file was written; then the emulated one answers.
    Absent,
    /// None until its file was written; then that file runs.
    Real,
}

/// The parsed `guest.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Inside {
    #[serde(default)]
    pub launcher: Launcher,
    uid: Option<u32>,
    gid: Option<u32>,
    sudo: Option<bool>,
}

impl Inside {
    /// Parses `guest.toml`.
    pub fn parse(text: &str) -> Result<Self, Fail> {
        let inside: Self = toml::from_str(text)
            .map_err(|e| Fail::fake(&format!("guest.toml is invalid: {}", e.message())))?;
        if inside.launcher == Launcher::Real && !FINDS_PROCESSES {
            return Err(Fail::fake("launcher = \"real\" needs Linux"));
        }
        Ok(inside)
    }

    fn uid(&self) -> u32 {
        self.uid
            .unwrap_or_else(|| rustix::process::geteuid().as_raw())
    }

    fn gid(&self) -> u32 {
        self.gid
            .unwrap_or_else(|| rustix::process::getegid().as_raw())
    }
}

/// One `exec` in a guest that has files.
struct Call<'a> {
    inside: &'a Inside,
    guest: &'a str,
    tree: PathBuf,
    root: bool,
    interactive: bool,
}

/// Runs `argv` in the tree of `guest`; `None` for a program that is not emulated there.
pub(crate) fn exec(
    ctx: &mut Ctx<'_>,
    inside: &Inside,
    guest: &str,
    interactive: bool,
    argv: &[String],
) -> Result<Option<Done>, Fail> {
    let sudo = argv.first().is_some_and(|p| p == "/usr/bin/sudo");
    let argv = match argv {
        [_, flag, rest @ ..] if sudo && flag == "-n" => rest,
        _ if sudo => return Ok(Some(failed(1, "sudo: only -n is emulated"))),
        _ => argv,
    };
    if sudo && inside.uid() != 0 && inside.sudo == Some(false) {
        return Ok(Some(failed(1, "sudo: a password is required")));
    }
    let call = Call {
        inside,
        guest,
        tree: ctx.home.guest_dir(guest),
        root: sudo || inside.uid() == 0,
        interactive,
    };
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let done = match words.as_slice() {
        [LAUNCHER, ..] => call.launcher(ctx, &argv[1..])?,
        ["/usr/bin/id", "-u"] => Done::out(format!("{}\n", if sudo { 0 } else { inside.uid() })),
        ["/usr/bin/id", "-g"] => Done::out(format!("{}\n", if sudo { 0 } else { inside.gid() })),
        ["/bin/mkdir", "-p", path] => {
            call.change("mkdir", &[path], |paths| fs::create_dir_all(&paths[0]))
        }
        ["/bin/dd", target] if target.starts_with("of=") => call.dd(ctx, &target[3..])?,
        ["/bin/chmod", mode, path] => match u32::from_str_radix(mode, 8) {
            Ok(mode) => call.change("chmod", &[path], |paths| {
                fs::set_permissions(&paths[0], Permissions::from_mode(mode))
            }),
            Err(_) => failed(1, &format!("chmod: invalid mode: '{mode}'")),
        },
        ["/bin/mv", "-f", from, to] => {
            call.change("mv", &[from, to], |paths| fs::rename(&paths[0], &paths[1]))
        }
        _ if sudo => failed(1, "sudo: only the emulated programs can be run"),
        _ => return Ok(None),
    };
    Ok(Some(done))
}

fn failed(code: i32, message: &str) -> Done {
    Done {
        code,
        stdout: String::new(),
        stderr: format!("{message}\n"),
        wait: None,
    }
}

impl Call<'_> {
    /// `path` in the tree; `None` when it is not absolute or leaves it.
    fn at(&self, path: &str) -> Option<PathBuf> {
        let relative = Path::new(path).strip_prefix("/").ok()?;
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
            .then(|| self.tree.join(relative))
    }

    /// Lets `change` change the files `paths` name, as root only, and says what `program` would.
    fn change(
        &self,
        program: &str,
        paths: &[&str],
        change: impl FnOnce(&[PathBuf]) -> std::io::Result<()>,
    ) -> Done {
        let named = paths.join(" ");
        let Some(found) = paths.iter().map(|p| self.at(p)).collect::<Option<Vec<_>>>() else {
            return failed(1, &format!("{program}: {named}: not a path the fake takes"));
        };
        if !self.root {
            return failed(1, &format!("{program}: {named}: Permission denied"));
        }
        match change(&found) {
            Ok(()) => Done::out(String::new()),
            Err(e) => failed(1, &format!("{program}: {named}: {e}")),
        }
    }

    fn dd(&self, ctx: &mut Ctx<'_>, target: &str) -> Result<Done, Fail> {
        let mut bytes = Vec::new();
        if self.interactive {
            ctx.stdin
                .read_to_end(&mut bytes)
                .map_err(|e| Fail::fake(&format!("cannot read stdin: {e}")))?;
            crate::guest::digest_bytes(ctx, &bytes)?;
        }
        let mut done = self.change("dd", &[target], |paths| fs::write(&paths[0], &bytes));
        if done.code == 0 {
            done.stderr = format!("{} bytes copied\n", bytes.len());
        }
        Ok(done)
    }

    fn launcher(&self, ctx: &mut Ctx<'_>, args: &[String]) -> Result<Done, Fail> {
        let file = self.tree.join(&LAUNCHER[1..]);
        let missing = |why: &str| Ok(failed(1, &format!("Error: exec: \"{LAUNCHER}\": {why}")));
        match fs::metadata(&file) {
            Ok(meta) if meta.is_file() && meta.mode() & 0o111 != 0 => {}
            Ok(_) => return missing("permission denied"),
            Err(_) => return missing("no such file or directory"),
        }
        if self.inside.launcher == Launcher::Real {
            return self.run(ctx, &file, args);
        }
        crate::guest::installed_launcher(ctx, self.guest, self.interactive, args, self.root, &file)
    }

    /// Runs the launcher that was written into the guest.
    fn run(&self, ctx: &Ctx<'_>, file: &Path, args: &[String]) -> Result<Done, Fail> {
        if ctx.rule.is_some_and(only_emulated) {
            return Err(Fail::fake(
                "a job, launch_exit_code, echo_stdin or corrupt_output rule needs the emulated launcher",
            ));
        }
        let spawned = {
            // under the lock, so a `stop` comes before this and refuses it, or after and ends it
            let _lock = ctx.home.lock()?;
            let vm = local_vm(ctx.home, self.guest)?;
            let Some(run) = vm.run.as_ref().filter(|_| vm.running()) else {
                return Err(Fail::not_running(self.guest));
            };
            let up = now_ms().saturating_sub(run.started_at_ms);
            ctx.home.write_guest_facts(self.guest, &vm.mac, up)?;
            Command::new(file)
                .args(args)
                .env_clear()
                .current_dir(&self.tree)
                .process_group(0)
                .stdin(if self.interactive {
                    Stdio::inherit()
                } else {
                    Stdio::null()
                })
                .spawn()
        };
        let status = match spawned {
            Ok(mut child) => child
                .wait()
                .map_err(|e| Fail::fake(&format!("cannot wait for the launcher: {e}")))?,
            Err(e) => return Ok(failed(1, &format!("Error: exec: \"{LAUNCHER}\": {e}"))),
        };
        ctx.effect("launcher_ran", self.guest)?;
        status.code().map_or_else(
            || Err(Fail::generic("the guest's process was ended by a signal")),
            |code| {
                Ok(Done {
                    code,
                    ..Done::out(String::new())
                })
            },
        )
    }
}

/// Whether `rule` asks for something only the emulated launcher does.
fn only_emulated(rule: &Rule) -> bool {
    rule.job_ms > 0
        || rule.job_exit_code != 0
        || rule.job_stdout.is_some()
        || rule.job_stderr.is_some()
        || rule.launch_exit_code.is_some()
        || rule.echo_stdin
        || rule.action == Action::CorruptOutput
}

/// Gives `guest` its tree under the caller's lock: a copy of `from`'s, or the image's.
pub(crate) fn plant(
    home: &Home,
    _held: &Lock,
    guest: &str,
    from: Option<&str>,
) -> Result<(), Fail> {
    if home.read_inside()?.launcher == Launcher::Baked {
        return Ok(());
    }
    let source = from.map_or_else(|| home.image_root(), |vm| home.guest_dir(vm));
    let tree = home.guest_dir(guest);
    end(home, guest);
    home.remove_guest(guest)?;
    fs::create_dir_all(&tree)
        .and_then(|()| match copy(&source, &tree) {
            Err(e) if e.kind() == ErrorKind::NotFound && !source.exists() => Ok(()),
            other => other,
        })
        .map_err(|e| Fail::fake(&format!("cannot copy a guest's files: {e}")))
}

/// Copies what is in `from` into `to`: directories, files and links with their modes and owners.
/// Anything else (a pipe, a socket) is no part of an image and is left out.
fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let meta = fs::symlink_metadata(&source)?;
        if meta.is_symlink() {
            symlink(fs::read_link(&source)?, &target)?;
        } else if meta.is_dir() {
            fs::create_dir(&target)?;
            copy(&source, &target)?;
        } else if meta.is_file() {
            fs::copy(&source, &target)?;
        } else {
            continue;
        }
        lchown(&target, Some(meta.uid()), Some(meta.gid()))?;
        if !meta.is_symlink() {
            // after the owner, whose change clears some of the bits
            fs::set_permissions(&target, meta.permissions())?;
        }
    }
    Ok(())
}

/// Ends every process that works in the tree of `guest`, as the end of its VM does, and returns once
/// none is left. A process ended here can have started another just before, so it looks again
/// until it finds none.
pub(crate) fn end(home: &Home, guest: &str) {
    let Ok(tree) = home.guest_dir(guest).canonicalize() else {
        return;
    };
    crate::commands::poll(None, || {
        let left = working_in(&tree);
        left.iter().copied().for_each(kill_hard);
        left.is_empty()
    });
}

/// The processes whose working directory is in `tree`, this one left out. None where there is no
/// `/proc`; no real launcher runs there.
fn working_in(tree: &Path) -> Vec<u32> {
    let Ok(processes) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    processes
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().and_then(pid))
        .filter(|pid| *pid != std::process::id())
        .filter(|pid| {
            fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd.starts_with(tree))
        })
        .collect()
}

fn pid(name: &str) -> Option<u32> {
    name.parse().ok()
}
