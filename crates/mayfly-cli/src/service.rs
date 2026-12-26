//! `mayfly service install|uninstall`: finds the programs, calls
//! `mayfly_composition::service` and prints what it did (ADR 0095).

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

use mayfly_composition::paths::PlatformEnv;
use mayfly_composition::service::launchctl::{LAUNCHCTL, Launchctl};
use mayfly_composition::service::plist::LABEL;
use mayfly_composition::service::{self, Installed, Request, Uninstalled};
use mayfly_composition::trusted_file;

use crate::{REFUSED, find_on_path};

const NOT_HERE: &str = "mayfly: `service` installs a launchd LaunchAgent, on macOS only";

fn refuse(err: &mut dyn Write, why: &str) -> u8 {
    let _ = writeln!(err, "{why}");
    REFUSED
}

/// What `service` takes from the process it runs in. [`Platform::from_process`] is the only
/// one `mayfly` builds; tests name their own, `launchctl` a script.
#[derive(Debug, Clone)]
pub struct Platform {
    /// Whether launchd is here.
    pub supported: bool,
    /// `PATH`, where `tart` is looked for.
    pub path: Option<OsString>,
    /// This `mayfly` executable.
    pub program: Option<PathBuf>,
    /// The user's id.
    pub uid: u32,
    /// The `launchctl` to run.
    pub launchctl: PathBuf,
    /// How many times, half a second apart, `install` looks for the daemon it started.
    pub start_looks: u32,
}

impl Platform {
    /// This process's.
    #[must_use]
    pub fn from_process() -> Self {
        Self {
            supported: service::supported(),
            path: std::env::var_os("PATH"),
            program: std::env::current_exe().ok(),
            uid: trusted_file::effective_uid(),
            launchctl: LAUNCHCTL.into(),
            // ten seconds: a start that needs no image is ready by then
            start_looks: 20,
        }
    }
}

/// The user's home, absolute.
fn home(env: &PlatformEnv) -> Option<&Path> {
    env.home.as_deref().filter(|h| h.is_absolute())
}

/// What the flags of `mayfly service install` ask for.
#[derive(Debug, Clone, Default)]
pub struct InstallFlags {
    /// `--replace`.
    pub replace: bool,
    /// `--leave-vms`.
    pub leave_vms: bool,
    /// The folders `--leave-vms=<path or id>` named.
    pub leave: Vec<String>,
}

/// `mayfly service install`: `mayflyd` is the one beside this `mayfly`, `tart` the one on
/// `PATH`. Exit 0, 1, or 78 for a configuration the daemon would refuse.
pub fn install(
    platform: &Platform,
    config: PathBuf,
    flags: InstallFlags,
    env: &PlatformEnv,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    if !platform.supported {
        return refuse(err, NOT_HERE);
    }
    let Some(home) = home(env) else {
        return refuse(err, "mayfly: HOME is not set to an absolute path");
    };
    let tart = platform.path.as_deref();
    let Some(tart) = tart.and_then(|path| find_on_path("tart", path)) else {
        return refuse(err, "mayfly: no executable `tart` on PATH");
    };
    let (Some(mayfly), Ok(config)) = (&platform.program, std::path::absolute(config)) else {
        return refuse(
            err,
            "mayfly: cannot tell where this program or the configuration is",
        );
    };
    let uid = platform.uid;
    let request = Request {
        home: home.to_path_buf(),
        uid,
        config,
        mayflyd: mayfly.with_file_name("mayflyd"),
        tart,
        replace: flags.replace,
        start_looks: platform.start_looks,
        leave_vms: flags.leave_vms,
        leave: flags.leave,
    };
    let mut launchd = Launchctl::new(platform.launchctl.clone(), uid);
    match service::install(&request, env, &mut launchd, &service::ask_vms) {
        Ok(done) => {
            let installed = match done.installed {
                Installed::New => "installed and loaded",
                Installed::Replaced => "replaced and loaded again",
                Installed::Unchanged => "already installed as asked, and loaded",
            };
            let log = service::log_path(home);
            let _ = writeln!(
                out,
                "{LABEL}: {installed}\n  state: {}\n  plist: {}\n  runs: {} --config {}\n  tart: {}\n  log (not rotated): {}",
                done.state_dir.display(),
                service::plist_path(home).display(),
                request.mayflyd.display(),
                request.config.display(),
                request.tart.display(),
                log.display(),
            );
            let _ = if done.answered {
                writeln!(
                    out,
                    "something answers on {}; whether it is this service's job was not checked (a mayflyd started by hand answers there too)",
                    done.socket.display()
                )
            } else {
                writeln!(
                    out,
                    "mayflyd was NOT seen running: no answer on {}. Read {}, then: launchctl kickstart gui/{uid}/{LABEL}",
                    done.socket.display(),
                    log.display()
                )
            };
            for folder in &done.unmanaged {
                let _ = writeln!(
                    out,
                    "warning: a former Tart folder cannot be managed: {} (id {}): {}. No new VM starts while it is so. If it is gone for good: mayfly --config {} service install --replace --leave-vms={}",
                    folder.shown(),
                    folder.id,
                    folder.why,
                    trusted_file::shell_quoted(&request.config),
                    folder.id
                );
            }
            for folder in &done.given_up {
                if folder.again {
                    let _ = writeln!(
                        out,
                        "given up already: {} (id {}). Nothing was changed for it",
                        folder.shown(),
                        folder.id
                    );
                    continue;
                }
                let _ = writeln!(
                    out,
                    "given up: {} (id {}). Recorded as lost, never as deleted, when mayflyd starts: {}. One that still runs is yours to delete with `tart`",
                    folder.shown(),
                    folder.id,
                    match folder.names().join(", ") {
                        none if none.is_empty() => "no VM".to_owned(),
                        names => names,
                    }
                );
            }
            if request.leave_vms && done.given_up.is_empty() {
                let _ = writeln!(out, "no folder was given up");
            }
            let _ = writeln!(
                out,
                "check it: mayfly --config {} doctor",
                trusted_file::shell_quoted(&request.config)
            );
            0
        }
        Err(e) => {
            let _ = writeln!(err, "mayfly: {e}");
            e.exit_code()
        }
    }
}

fn say_left(out: &mut dyn Write, left: Option<PathBuf>) {
    if let Some(path) = left {
        let _ = writeln!(
            out,
            "left in place, as mayfly cannot prove it wrote it: {}",
            path.display()
        );
    }
}

/// `mayfly service uninstall`. Exit 0 or 1.
pub fn uninstall(
    platform: &Platform,
    leave_vms: bool,
    env: &PlatformEnv,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    if !platform.supported {
        return refuse(err, NOT_HERE);
    }
    let Some(home) = home(env) else {
        return refuse(err, "mayfly: HOME is not set to an absolute path");
    };
    let uid = platform.uid;
    let mut launchd = Launchctl::new(platform.launchctl.clone(), uid);
    match service::uninstall(home, uid, env, leave_vms, &mut launchd, &service::ask_vms) {
        Ok(Uninstalled::Nothing) => {
            let _ = writeln!(out, "{LABEL}: not installed: nothing to remove");
            0
        }
        Ok(Uninstalled::Removed { left }) => {
            let _ = writeln!(
                out,
                "{LABEL}: unloaded and removed. State, images and logs are kept.{}",
                if leave_vms {
                    " VMs that were running are left running: nothing manages or removes them until a mayflyd runs again with this state directory."
                } else {
                    ""
                }
            );
            say_left(out, left);
            0
        }
        Ok(Uninstalled::RecordOnly {
            loaded,
            label,
            left,
        }) => {
            let _ = writeln!(
                out,
                "{label}: its plist was already gone; the record is removed."
            );
            if loaded {
                let _ = writeln!(
                    out,
                    "launchd still holds a job of this name, which mayfly leaves: `launchctl bootout gui/{uid}/{label}`"
                );
            }
            say_left(out, left);
            0
        }
        Err(e) => {
            let _ = writeln!(err, "mayfly: {e}");
            e.exit_code()
        }
    }
}
