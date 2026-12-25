//! The `LaunchAgent` `mayfly service install` writes (ADR 0095): a pure function of the paths
//! it names, so the golden test holds the whole file. It names no secret: the daemon reads the
//! App key by the configuration's reference, and `env:` references are refused at install.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::daemon::{RUNTIME_SHUTDOWN, SHUTDOWN_DEADLINE};
use crate::paths::Whereabouts;

/// The job's label, its plist's file name. Permanent: an installed service is found by it.
pub const LABEL: &str = "io.github.pzmi.mayfly";

/// The least time between two starts. A refusal a restart cannot mend ends the service (the
/// daemon exits 0 under `--launchd`), so this spaces only restarts that may help.
pub const THROTTLE_INTERVAL: Duration = Duration::from_secs(30);

/// What launchd waits beyond the daemon's own stop bounds before it sends `SIGKILL`.
pub const EXIT_MARGIN: Duration = Duration::from_secs(15);

/// `ExitTimeOut`: after `SIGTERM` the daemon stops within [`SHUTDOWN_DEADLINE`] and then
/// [`RUNTIME_SHUTDOWN`] (P24), so launchd's `SIGKILL` comes only for a daemon past its own
/// bounds. A start-up still running does not hear the signal and may be killed; the next start
/// recovers from that as from a crash. Pinned by
/// `tests/service.rs::should_write_the_golden_plist_when_the_paths_are_given`.
pub const EXIT_TIMEOUT: Duration = Duration::from_secs(
    SHUTDOWN_DEADLINE.as_secs() + RUNTIME_SHUTDOWN.as_secs() + EXIT_MARGIN.as_secs(),
);

/// What the system's own tools are found by, after the directory that holds `tart`.
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// The paths a plist names, each absolute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plist {
    /// The `mayflyd` executable.
    pub mayflyd: PathBuf,
    /// The configuration it is given.
    pub config: PathBuf,
    /// The `tart` executable: its directory heads the job's `PATH`, which launchd would
    /// otherwise set to the system's directories alone.
    pub tart: PathBuf,
    /// Where the job's stderr, the daemon's log, goes.
    pub log: PathBuf,
    /// The places the service is installed for: `mayflyd` starts nothing when its
    /// configuration gives another state directory.
    pub installed: Whereabouts,
}

/// A path the property list cannot carry: not UTF-8, holding a control character, or (`tart`'s
/// directory) holding the `:` that separates `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unwritable(pub PathBuf);

fn text(path: &Path) -> Result<&str, Unwritable> {
    path.to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .ok_or_else(|| Unwritable(path.to_path_buf()))
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

impl Plist {
    /// The property list as XML.
    ///
    /// # Errors
    /// [`Unwritable`], naming the path.
    pub fn render(&self) -> Result<String, Unwritable> {
        let tart_dir = self.tart.parent().unwrap_or(&self.tart);
        let dir = text(tart_dir)?;
        if dir.contains(':') {
            return Err(Unwritable(self.tart.clone()));
        }
        let mut out = String::from(concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ",
            "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\">\n",
            "<dict>\n",
        ));
        let string = |value: &str| format!("<string>{}</string>", escape(value));
        let mut key = |name: &str, value: &str| {
            let _ = write!(out, "\t<key>{name}</key>\n\t{value}\n");
        };
        key("Label", &string(LABEL));
        let arguments = [
            text(&self.mayflyd)?,
            "--config",
            text(&self.config)?,
            "--launchd",
            "--installed-state-dir",
            text(&self.installed.state_dir)?,
            "--installed-tart-home",
            text(&self.installed.tart_home)?,
            "--installed-socket",
            text(&self.installed.socket)?,
        ]
        .map(|a| format!("\t\t{}\n", string(a)))
        .concat();
        key(
            "ProgramArguments",
            &format!("<array>\n{arguments}\t</array>"),
        );
        key(
            "EnvironmentVariables",
            &format!(
                "<dict>\n\t\t<key>PATH</key>\n\t\t{}\n\t</dict>",
                string(&format!("{dir}:{SYSTEM_PATH}"))
            ),
        );
        key("RunAtLoad", "<true/>");
        key(
            "KeepAlive",
            "<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>",
        );
        key(
            "ThrottleInterval",
            &format!("<integer>{}</integer>", THROTTLE_INTERVAL.as_secs()),
        );
        key(
            "ExitTimeOut",
            &format!("<integer>{}</integer>", EXIT_TIMEOUT.as_secs()),
        );
        key("ProcessType", &string("Interactive"));
        key("LimitLoadToSessionType", &string("Aqua"));
        // 0o077: the log launchd creates is the user's alone
        key("Umask", "<integer>63</integer>");
        key("StandardErrorPath", &string(text(&self.log)?));
        out.push_str("</dict>\n</plist>\n");
        Ok(out)
    }
}
