//! A guest in a temporary directory: the launcher in its place, the files the platform code reads,
//! and a runner that is a shell script waiting at a gate the test holds.

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::time::Duration;

use mayfly_testkit_shared::poll::{try_wait_until, wait_until};
use mayfly_testkit_shared::world::private_tempdir;
use rustix::process::{getegid, geteuid};
use tempfile::TempDir;

/// The guest's own MAC as its system prints it, and as the launcher answers it.
pub const SYSTEM_MAC: &str = "7E:0B:14:52:9A:C1";
pub const MAC: &str = "7e:0b:14:52:9a:c1";

/// Long enough for a loaded machine; a passing test never waits this long.
pub const LONG: Duration = Duration::from_secs(60);

/// A runner that notes each start, its pid and its parent's, then waits for its exit code at the
/// gate. Once nobody holds the gate open it ends by itself, also when the test was killed.
pub const RUNNER: &str = "#!/bin/sh
echo started >> starts
echo runner output
echo \"$PPID\" > supervisor.pid
echo \"$$\" > runner.pid
read -r code < gate || exit 99
exit \"$code\"
";

/// A runner that notes its start and ends.
pub const SHORT_RUNNER: &str = "#!/bin/sh\necho started >> starts\n";

pub struct World {
    dir: TempDir,
    gate: Option<File>,
}

impl World {
    /// A guest with [`RUNNER`] installed, no runner launched.
    pub fn new() -> Self {
        Self::with_runner(RUNNER)
    }

    /// A guest whose `run.sh` is `script`.
    pub fn with_runner(script: &str) -> Self {
        let mut world = Self::bare();
        world.program("usr/local/var/mayfly/runner/run.sh", script);
        let gate = world.runner("gate");
        run(Command::new("mkfifo").arg(&gate));
        // both ends, so opening waits for nobody and the runner finds a writer
        world.gate = Some(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&gate)
                .expect("the gate opens"),
        );
        world
    }

    /// A guest whose launcher is the shell script `launcher`, and whose `run.sh` notes its start and
    /// ends.
    pub fn with_launcher(launcher: &str) -> Self {
        let world = Self::unprepared();
        world.program("usr/local/libexec/mayfly/launcher", launcher);
        world.program("usr/local/var/mayfly/runner/run.sh", SHORT_RUNNER);
        world
    }

    /// A guest with its system files and the launcher, set up for the user the test runs as.
    pub fn bare() -> Self {
        let world = Self::unprepared();
        let said = world.set_up();
        assert_eq!(said.code, 0, "{}", said.stderr);
        world
    }

    /// Runs `setup` for the user the test runs as, all another user than root may do.
    pub fn set_up(&self) -> Said {
        let (uid, gid) = (geteuid().as_raw(), getegid().as_raw());
        self.exec(&["setup", &uid.to_string(), &gid.to_string()], b"")
    }

    /// A guest as it is right after the launcher was written into it.
    pub fn unprepared() -> Self {
        let world = Self {
            dir: private_tempdir().expect("a directory"),
            gate: None,
        };
        let launcher = world.launcher();
        fs::create_dir_all(launcher.parent().expect("a parent")).expect("directories");
        // written by another process: a file this one still held open for writing in a child it
        // forks at the same moment could not be executed
        run(Command::new("cp")
            .arg(env!("CARGO_BIN_EXE_launcher"))
            .arg(&launcher));
        world.interface("eth0", 2, SYSTEM_MAC, true);
        world.file("proc/uptime", "42.50 80.00\n");
        world.program(
            "sbin/ifconfig",
            &format!("#!/bin/sh\necho \"$1: flags=8863<UP>\"\necho \"\tether {SYSTEM_MAC}\"\n"),
        );
        world
    }

    /// A Linux network interface; only one with a `device` is a card.
    pub fn interface(&self, name: &str, index: u32, mac: &str, device: bool) {
        self.file(
            &format!("sys/class/net/{name}/address"),
            &format!("{mac}\n"),
        );
        self.file(
            &format!("sys/class/net/{name}/ifindex"),
            &format!("{index}\n"),
        );
        if device {
            self.file(&format!("sys/class/net/{name}/device/vendor"), "0x1af4\n");
        }
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn launcher(&self) -> PathBuf {
        self.root().join("usr/local/libexec/mayfly/launcher")
    }

    pub fn runner(&self, name: &str) -> PathBuf {
        self.root().join("usr/local/var/mayfly/runner").join(name)
    }

    pub fn state(&self, name: &str) -> PathBuf {
        self.root().join("usr/local/var/mayfly/state").join(name)
    }

    /// Writes `text` at `path` under the root.
    pub fn file(&self, path: &str, text: &str) {
        let path = self.root().join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
        fs::write(path, text).expect("written");
    }

    /// Writes an executable, by another process for the reason in [`World::bare`].
    pub fn program(&self, path: &str, script: &str) {
        let path = self.root().join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("directories");
        let mut child = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .expect("sh runs");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(script.as_bytes()).expect("written");
        drop(stdin);
        assert!(child.wait().expect("sh ends").success());
    }

    /// The launcher as `tart exec` runs it: `args`, and an environment of nothing (but a coverage
    /// run's profile path).
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = bare_command(&self.launcher());
        command.args(args);
        command
    }

    /// [`World::command`] through a shell that runs `script` first, for what an exec can bring along:
    /// a umask, a limit, a descriptor. `script` starts the launcher as `exec "$0" "$@"`.
    pub fn command_through(&self, script: &str, args: &[&str]) -> Command {
        let mut command = bare_command(Path::new("/bin/sh"));
        command.args(["-c", script]).arg(self.launcher()).args(args);
        command
    }

    /// Starts the launcher with a pipe for its stdin.
    pub fn start(&self, args: &[&str]) -> Exec {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .spawn()
            .expect("the launcher runs");
        Exec {
            stdin: child.stdin.take(),
            stdout: child.stdout.take().expect("stdout"),
            child,
        }
    }

    /// Runs the launcher with `stdin` to the end of both its streams.
    pub fn exec(&self, args: &[&str], stdin: &[u8]) -> Said {
        let mut exec = self.start(args);
        exec.send(stdin);
        exec.end()
    }

    /// A launch the host would make of this guest, `config` in one go.
    pub fn launch(&self, config: &str) -> Said {
        self.exec(
            &[],
            format!("nonce {MAC} {}\n{config}", config.len()).as_bytes(),
        )
    }

    /// The answer to `status`.
    pub fn status(&self) -> String {
        let said = self.exec(&["status"], b"");
        assert_eq!(said.code, 0, "{}", said.stderr);
        said.stdout
    }

    /// Whether a runner was ever started, by its own notes.
    pub fn starts(&self) -> usize {
        fs::read_to_string(self.runner("starts")).map_or(0, |text| text.lines().count())
    }

    /// The pid a running [`RUNNER`] noted in `file`, once it has: the launch reports a started
    /// process, and the script gets to its notes a moment later.
    pub fn pid(&self, file: &str) -> i32 {
        let path = self.runner(file);
        let mut pid = None;
        wait_until(LONG, "the runner's notes", || {
            pid = fs::read_to_string(&path)
                .ok()
                .filter(|text| text.ends_with('\n'))
                .and_then(|text| text.trim().parse().ok());
            pid.is_some()
        });
        pid.expect("a pid")
    }

    /// Lets the runner end with `code` and waits for the launcher to have recorded it: the
    /// supervisor is another process, and its record is the only sign of it.
    pub fn finish(&mut self, code: u8) {
        let gate = self.gate.as_mut().expect("a gate");
        writeln!(gate, "{code}").expect("the runner reads");
        self.wait_exit();
    }

    /// Waits for the runner's exit to be recorded.
    pub fn wait_exit(&self) {
        wait_until(LONG, "the runner's recorded exit", || {
            self.state("exit").exists()
        });
    }

    fn supervisor_ended(&self) -> bool {
        File::open(self.state("supervisor.lock")).map_or(true, |lock| lock.try_lock().is_ok())
    }
}

impl Drop for World {
    /// Ends the runner by letting go of the gate, and waits for the supervisor to have written
    /// its last file before the tree is removed.
    fn drop(&mut self) {
        self.gate = None;
        let _ended = try_wait_until(LONG, "the supervisor's end", || self.supervisor_ended());
    }
}

/// A launcher under way, as the host sees it.
pub struct Exec {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
}

impl Exec {
    /// Writes to its stdin; a launcher that ended without reading is no error, as for the host.
    pub fn send(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        let _unread = stdin.write_all(bytes);
    }

    /// Closes its stdin: the end of the config.
    pub fn close(&mut self) {
        drop(self.stdin.take());
    }

    /// Reads exactly one line.
    pub fn line(&mut self) -> String {
        let mut line = Vec::new();
        let mut byte = [0_u8; 1];
        while !line.ends_with(b"\n") && self.stdout.read(&mut byte).expect("stdout") == 1 {
            line.push(byte[0]);
        }
        String::from_utf8(line).expect("text")
    }

    /// Kills it, as a guest agent might.
    pub fn kill(mut self) {
        self.child.kill().expect("killed");
        self.child.wait().expect("reaped");
    }

    /// Closes stdin and reads both streams to their end: it returns once nobody holds them.
    pub fn end(mut self) -> Said {
        self.close();
        self.finish()
    }

    /// Reads both streams to their end with stdin left as it is.
    pub fn finish(mut self) -> Said {
        let mut stdout = String::new();
        self.stdout.read_to_string(&mut stdout).expect("stdout");
        let Output { status, stderr, .. } = self.child.wait_with_output().expect("it ends");
        Said {
            code: status.code().expect("an exit code"),
            stdout,
            stderr: String::from_utf8(stderr).expect("text"),
        }
    }
}

/// What a finished launcher said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn run(command: &mut Command) {
    let status = command.status().expect("it runs");
    assert!(status.success(), "{command:?}");
}

/// Closes every descriptor above 2 and becomes the program its arguments name. Whoever runs the tests
/// can have leaked some into them (GitHub's runner leaves two pipes open in every step), and they
/// would reach the launcher as a guest agent's do. `bash`, as `sh` may know no descriptor above 9;
/// without its start-up files, which it reads when its stdin is a socket, and without the variables
/// it adds.
const WITHOUT_DESCRIPTORS: &str = r#"
for fd in /dev/fd/*; do
  fd=${fd##*/}
  if [ "$fd" -gt 2 ]; then eval "exec $fd>&-"; fi
done
exec /usr/bin/env -u PWD -u OLDPWD -u SHLVL -u _ "$0" "$@"
"#;

/// Runs `program` with no descriptor but its three streams, nothing on its stdin and an environment of nothing but a coverage run's
/// profile path. The only place these tests clear an environment: an instrumented launcher without
/// that path writes its profile into the directory the test runs in, which is the source tree.
fn bare_command(program: &Path) -> Command {
    let mut command = Command::new("/bin/bash");
    command
        .args(["--norc", "--noprofile", "-c", WITHOUT_DESCRIPTORS])
        .arg(program)
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}
