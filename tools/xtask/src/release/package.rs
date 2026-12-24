//! `release-check` and `release-assemble`: the release build of the host's own target, its
//! archive (extracted again and run before it counts), and the checksums of a release's files.
//!
//! Only the host's target is built. The macOS binaries link Apple's frameworks
//! (`Security`, `CoreFoundation`), whose SDK is licensed for Apple hardware, and a Linux host
//! could not run what it cross-built, so they are built on macOS.
//!
//! The archive is deterministic given the binaries: sorted entries, no owner, the commit's time,
//! `gzip -n`. Whether two builds of one commit give the same binaries is not checked.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::{LINUX, MACOS, TARGETS, archive_name, brew, inventory, version};
use crate::guest_launcher::{self, FOLDER};
use crate::hw01::proc::{self, Call};
use crate::launcher_revision;
use crate::repo;

/// The binaries a host needs: `mayfly service install` takes the `mayflyd` beside `mayfly`, and
/// `mayflyd` runs each VM through `mayfly vm-shim` beside itself.
const BINARIES: &[&str] = &["mayfly", "mayflyd"];
/// The repository's files that go with them.
const FILES: &[&str] = &[
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "README.md",
    "doc/runbook.md",
    "doc/security.md",
];
const NOTICES: &str = "THIRD-PARTY-NOTICES.txt";
/// The standard library's own notices, as the toolchain ships them: it bundles licensed code.
const STD_NOTICES: &str = "THIRD-PARTY-NOTICES-std.html";
const SUMS: &str = "SHA256SUMS";

/// How long the extracted `mayflyd` may take to end; it needs a second or two.
const START: Duration = Duration::from_secs(120);

/// What [`finds_its_launchers`] starts `mayflyd` with; `@PINS@` a runner's checksum for each guest.
const CONFIG: &str = r#"schema_version = 1
state_dir = "@DIR@/state"

[github]
organisation = "example-org"
app_client_id = "Iv1.0123456789abcdef"
installation_id = 1
private_key = "file:@DIR@/no-key.pem"

[images]
repository = "127.0.0.1/mayfly/runner"

[images.runners."2.330.0"]
@PINS@
[[pools]]
allowed_repositories = ["example-org/app"]
name = "linux"
tier = "trusted"
image_manifest = "@DIR@/linux.toml"
guest_os = "linux"
cpu = 1
memory_mib = 1024
max_running = 1
"#;
/// The manifest of its one pool.
const MANIFEST: &str = r#"schema = 1
provider = "tart"
os = "linux"
arch = "arm64"
source = "127.0.0.1/mayfly/runner@sha256:@SHA256@"
revision = 1

[runner]
version = "2.330.0"
sha256 = "@SHA256@"

[launcher]
sha256 = "@SHA256@"

[capabilities]
guest_agent = true
"#;
const FORMULA: &str = "mayfly.rb";

/// One file of the archive, below its top directory.
struct Entry {
    path: String,
    mode: u32,
    bytes: Vec<u8>,
}

/// A ustar header block; names longer than ustar holds are refused, not truncated.
fn header(path: &str, mode: u32, size: usize, mtime: u64, kind: u8) -> Result<[u8; 512], String> {
    let mut block = [0_u8; 512];
    if path.len() > 100 {
        return Err(format!("{path}: too long for a tar header"));
    }
    block[..path.len()].copy_from_slice(path.as_bytes());
    let mut octal = |at: usize, width: usize, value: u64| {
        let text = format!("{value:0digits$o}", digits = width - 1);
        block[at..at + width - 1].copy_from_slice(&text.as_bytes()[text.len() - (width - 1)..]);
    };
    octal(100, 8, u64::from(mode));
    octal(108, 8, 0);
    octal(116, 8, 0);
    octal(124, 12, size as u64);
    octal(136, 12, mtime);
    block[148..156].fill(b' ');
    block[156] = kind;
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    let sum: u32 = block.iter().map(|b| u32::from(*b)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    Ok(block)
}

/// A tar of `entries` under the directory `top`, directories first as they are met.
fn tar(top: &str, entries: &[Entry], mtime: u64) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut directories = Vec::new();
    for entry in entries {
        let path = format!("{top}/{}", entry.path);
        for (at, _) in path.match_indices('/') {
            let directory = path[..=at].to_owned();
            if !directories.contains(&directory) {
                out.extend(header(&directory, 0o755, 0, mtime, b'5')?);
                directories.push(directory);
            }
        }
        out.extend(header(&path, entry.mode, entry.bytes.len(), mtime, b'0')?);
        out.extend(&entry.bytes);
        out.resize(out.len().next_multiple_of(512), 0);
    }
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::write(path, bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// Runs `command` and returns its standard output; a missing program or a failure is an error.
fn output(command: &mut Command) -> Result<String, String> {
    let shown = format!("{command:?}");
    let out = command
        .output()
        .map_err(|e| format!("cannot run {shown}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(format!(
            "{shown}: {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The files `guests` ([`guest_launcher::files`]), by their path below [`FOLDER`].
type Guests = [(String, Vec<u8>)];

/// What goes into the archive: the binaries of `binaries`, the launchers for the guests, [`FILES`]
/// of `root` and the notices, the linked crates' and the standard library's.
fn entries(
    root: &Path,
    binaries: &Path,
    guests: &Guests,
    (notices, std_notices): (&str, &[u8]),
) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    for name in BINARIES {
        entries.push(Entry {
            path: format!("bin/{name}"),
            mode: 0o755,
            bytes: read(&binaries.join(name))?,
        });
    }
    for (name, bytes) in guests {
        // nothing runs them on the host, so none is executable there
        entries.push(Entry {
            path: format!("{FOLDER}/{name}"),
            mode: 0o644,
            bytes: bytes.clone(),
        });
    }
    for name in FILES {
        entries.push(Entry {
            path: (*name).to_owned(),
            mode: 0o644,
            bytes: read(&root.join(name))?,
        });
    }
    entries.push(Entry {
        path: NOTICES.to_owned(),
        mode: 0o644,
        bytes: notices.as_bytes().to_vec(),
    });
    entries.push(Entry {
        path: STD_NOTICES.to_owned(),
        mode: 0o644,
        bytes: std_notices.to_vec(),
    });
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

/// Writes `<name>.tar.gz` into `out`.
fn pack(out: &Path, name: &str, entries: &[Entry], mtime: u64) -> Result<PathBuf, String> {
    let plain = out.join(format!("{name}.tar"));
    write(&plain, &tar(name, entries, mtime)?)?;
    output(Command::new("gzip").args(["-n", "-9", "-f"]).arg(&plain))?;
    Ok(out.join(format!("{name}.tar.gz")))
}

/// Extracts `archive` with the system's `tar` and runs what came out: the files and their modes
/// are those packed, each binary says it is `version`, and `mayflyd` finds its launchers.
fn smoke(
    archive: &Path,
    name: &str,
    entries: &[Entry],
    (version, target): (&str, &str),
) -> Result<(), String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    output(
        Command::new("tar")
            .arg("-xzf")
            .arg(archive)
            .arg("-C")
            .arg(dir.path()),
    )?;
    let top = dir.path().join(name);
    for entry in entries {
        let path = top.join(&entry.path);
        if read(&path)? != entry.bytes {
            return Err(format!("{}: not the bytes packed", entry.path));
        }
        let mode = fs::metadata(&path)
            .map_err(|e| format!("{}: {e}", entry.path))?
            .permissions()
            .mode();
        if (mode & 0o100 != 0) != (entry.mode & 0o100 != 0) {
            return Err(format!("{}: mode {mode:o}", entry.path));
        }
    }
    for binary in BINARIES {
        let said = output(Command::new(top.join("bin").join(binary)).arg("--version"))?;
        if said != format!("{binary} {version}") {
            return Err(format!(
                "{binary} --version says {said:?}, not version {version}"
            ));
        }
    }
    finds_its_launchers(&top, target, START)
}

/// Starts the extracted `mayflyd` of `top` through a link, as Homebrew has it, with a runner pinned
/// for each guest the archive has a launcher for, and no word of where the launchers are. It has to
/// get past them; and once their folder is moved away, it has to refuse and name the list.
///
/// It ends by itself soon after: its `tart` is a script that fails, so it can list no VMs, and beside
/// a missing epoch floor that is a reason not to start (ADR 0026). One that has not ended `within`
/// is killed, and the archive refused. That it got past the launchers shows in the journal it made,
/// which it opens only later. Pinned by
/// `tests::should_refuse_the_archive_when_mayflyd_does_not_look_for_its_launchers` and
/// `tests::should_kill_mayflyd_and_refuse_when_it_does_not_end`.
fn finds_its_launchers(top: &Path, target: &str, within: Duration) -> Result<(), String> {
    let private = fs::Permissions::from_mode(0o700);
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    // macOS's temporary folder is behind a link, which mayflyd refuses above its own folders
    let dir = dir.path().canonicalize().map(|real| (dir, real));
    let (_kept, dir) = dir.map_err(|e| e.to_string())?;
    let (state, path) = (dir.join("state"), dir.join("path"));
    for folder in [&dir, &state, &path] {
        fs::create_dir_all(folder)
            .and_then(|()| fs::set_permissions(folder, private.clone()))
            .map_err(|e| format!("{}: {e}", folder.display()))?;
    }
    let put = |name: &str, text: &str, mode| {
        let file = dir.join(name);
        write(&file, text.as_bytes())?;
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())
    };
    put("path/tart", "#!/bin/sh\nexit 1\n", 0o755)?;
    let sha256 = "a".repeat(64);
    let pins: String = guest_launcher::guests(target)
        .iter()
        .map(|guest| format!("{} = \"{sha256}\"\n", guest.platform))
        .collect();
    put("linux.toml", &MANIFEST.replace("@SHA256@", &sha256), 0o644)?;
    let config = CONFIG
        .replace("@PINS@", &pins)
        .replace("@DIR@", &dir.to_string_lossy());
    put("config.toml", &config, 0o644)?;
    let linked = dir.join("mayflyd");
    std::os::unix::fs::symlink(top.join("bin/mayflyd"), &linked).map_err(|e| e.to_string())?;
    let start = || {
        let env = [("PATH", &path), ("HOME", &dir)].map(|(name, at)| (name.into(), at.into()));
        let config = dir.join("config.toml");
        let call = Call::new(
            &linked,
            &["--config", &config.to_string_lossy()],
            &env,
            within,
        );
        let ended =
            proc::run(&call, &AtomicBool::new(false)).map_err(|e| format!("mayflyd: {e}"))?;
        if ended.timed_out {
            return Err(format!(
                "the extracted mayflyd was killed: it had not ended after {} s: {}",
                within.as_secs(),
                ended.err()
            ));
        }
        Ok((state.join("journal.db").exists(), ended.err()))
    };

    let (started, said) = start()?;
    if !started {
        return Err(format!(
            "the extracted mayflyd does not get past its launchers: {said}"
        ));
    }
    let put_away = |e: std::io::Error| format!("{}: {e}", top.display());
    fs::remove_dir_all(&state).map_err(put_away)?;
    fs::create_dir(&state).map_err(put_away)?;
    fs::set_permissions(&state, private).map_err(put_away)?;
    fs::rename(top.join("libexec"), top.join("moved")).map_err(put_away)?;
    let top = top.canonicalize().map_err(put_away)?;
    let list = top.join(FOLDER).join(guest_launcher::LIST);
    let (started, said) = start()?;
    if started || !said.contains(&*list.to_string_lossy()) {
        return Err(format!(
            "the extracted mayflyd does not refuse to start without {}: {}",
            list.display(),
            said
        ));
    }
    Ok(())
}

/// The first of `needles` that `bytes` contain: a path of the building host left in a binary.
fn leaked<'a>(bytes: &[u8], needles: &'a [String]) -> Option<&'a str> {
    needles
        .iter()
        .find(|n| bytes.windows(n.len()).any(|w| w == n.as_bytes()))
        .map(String::as_str)
}

/// The directories of the building host, each with the name it is given in the binaries. A
/// later pair wins where one directory holds another.
struct Places(Vec<(String, &'static str)>);

impl Places {
    fn new(cargo_home: &Path, root: &Path, target_dir: &Path) -> Result<Self, String> {
        let text = |path: &Path| {
            path.to_str()
                .filter(|p| !p.contains(char::is_whitespace) && p.len() > 1)
                .map(str::to_owned)
                .ok_or_else(|| {
                    format!(
                        "{}: cannot be remapped out of the binaries (whitespace, or no name)",
                        path.display()
                    )
                })
        };
        Ok(Self(vec![
            (text(cargo_home)?, "/cargo"),
            (text(root)?, "/mayfly"),
            (text(target_dir)?, "/target"),
        ]))
    }

    /// The child's environment: rustc's and the C compiler's remapping (bundled SQLite and
    /// AWS-LC name their source files).
    fn environment(&self, target: &str) -> Vec<(String, String)> {
        let rust: Vec<String> = self
            .0
            .iter()
            .map(|(from, to)| format!("--remap-path-prefix={from}={to}"))
            .collect();
        let c: Vec<String> = self
            .0
            .iter()
            .map(|(from, to)| format!("-ffile-prefix-map={from}={to}"))
            .collect();
        let suffix = target.replace('-', "_");
        vec![
            ("CARGO_ENCODED_RUSTFLAGS".into(), rust.join("\x1f")),
            (format!("CFLAGS_{suffix}"), c.join(" ")),
            (format!("CXXFLAGS_{suffix}"), c.join(" ")),
            ("CARGO_INCREMENTAL".into(), "0".into()),
        ]
    }

    fn needles(&self) -> Vec<String> {
        self.0.iter().map(|(from, _)| format!("{from}/")).collect()
    }
}

fn check_host(target: &str, host: &str) -> Result<(), String> {
    if !TARGETS.contains(&target) {
        return Err(format!(
            "no release for {target}; the targets are {TARGETS:?}"
        ));
    }
    if target == host {
        Ok(())
    } else {
        Err(format!(
            "{target} is not this host ({host}): a release is built and run on its own target"
        ))
    }
}

/// What the release build left.
struct Built {
    binaries: PathBuf,
    /// What none of the binaries may name.
    needles: Vec<String>,
    /// The launchers for the guests and their list.
    guests: Vec<(String, Vec<u8>)>,
    /// The packages compiled for the target and for the guests, by package id.
    compiled: BTreeSet<String>,
}

/// The packages of cargo's messages that were compiled into a library or binary of the target:
/// build scripts and proc macros are built for the host, outside the target's directory.
fn compiled_for(messages: &[u8], target_directory: &Path) -> Result<BTreeSet<String>, String> {
    let mut compiled = BTreeSet::new();
    for message in cargo_metadata::Message::parse_stream(messages) {
        let message = message.map_err(|e| format!("cargo's messages: {e}"))?;
        if let cargo_metadata::Message::CompilerArtifact(artifact) = message
            && artifact
                .filenames
                .iter()
                .any(|f| f.as_std_path().starts_with(target_directory))
        {
            compiled.insert(artifact.package_id.repr);
        }
    }
    Ok(compiled)
}

/// Builds the release binaries, and the launchers for the guests of a host of `target`.
fn build(root: &Path, target: &str) -> Result<Built, String> {
    let target_dir = repo::target_directory(root)?;
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")))
        .ok_or("neither CARGO_HOME nor HOME is set")?;
    let places = Places::new(&cargo_home, root, &target_dir)?;
    let out = Command::new("cargo")
        .args([
            "build",
            "--release",
            "--locked",
            "-p",
            "mayfly-cli",
            "--bins",
            "--message-format=json-render-diagnostics",
        ])
        .args(["--target", target])
        .envs(places.environment(target))
        .current_dir(root)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if !out.status.success() {
        return Err("the release build failed".into());
    }
    let compiled_to = target_dir.join(target);
    let mut compiled = compiled_for(&out.stdout, &compiled_to)?;
    let mut launchers = Vec::new();
    for guest in guest_launcher::guests(target) {
        let built = guest_launcher::build(*guest, &places.environment(guest.target))?;
        compiled.extend(compiled_for(
            &built.messages,
            &target_dir.join(guest.target),
        )?);
        launchers.push((built.guest, built.bytes));
    }
    Ok(Built {
        guests: guest_launcher::files(launcher_revision::check(root)?, launchers),
        compiled,
        binaries: compiled_to.join("release"),
        needles: places.needles(),
    })
}

/// Packs, extracts and runs one target's archive, and writes its SBOM beside it. A binary or a
/// launcher that names one of `needles`, a directory of the building host, is not packed.
fn package(
    root: &Path,
    (binaries, guests, needles): (&Path, &Guests, &[String]),
    out: &Path,
    (version, target): (&str, &str),
    (notices, std_notices, sbom): (&str, &[u8], &str),
    mtime: u64,
) -> Result<PathBuf, String> {
    fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let name = archive_name(version, target);
    let entries = entries(root, binaries, guests, (notices, std_notices))?;
    let built = |e: &&Entry| e.path.starts_with("bin/") || e.path.starts_with(FOLDER);
    for entry in entries.iter().filter(built) {
        if let Some(needle) = leaked(&entry.bytes, needles) {
            return Err(format!(
                "{} names {needle}, a directory of the building host",
                entry.path
            ));
        }
    }
    let archive = pack(out, &name, &entries, mtime)?;
    smoke(&archive, &name, &entries, (version, target))?;
    write(&out.join(format!("{name}.cdx.json")), sbom.as_bytes())?;
    Ok(archive)
}

/// `cargo xtask release-check`.
pub fn check(target: &str, out: &Path) -> Result<(), String> {
    let root = repo::root();
    check_host(target, &repo::host(&root)?)?;
    let version = version()?;
    let mtime: u64 =
        output(
            Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["log", "-1", "--format=%ct"]),
        )?
        .parse()
        .map_err(|e| format!("git's commit time: {e}"))?;
    let packages = inventory::linked(&root, target)?;
    let notices = inventory::notices(&packages, target)?;
    let sbom = inventory::render_sbom(&root, &packages, target, &version)?;
    let sysroot = output(
        Command::new("rustc")
            .args(["--print", "sysroot"])
            .current_dir(&root),
    )?;
    inventory::check_musl(&read(
        &Path::new(&sysroot)
            .join("lib/rustlib")
            .join(guest_launcher::LINUX_GUEST)
            .join("lib/self-contained/libc.a"),
    )?)?;
    let std_notices = read(&Path::new(&sysroot).join("share/doc/rust/COPYRIGHT-library.html"))?;
    let built = build(&root, target)?;
    inventory::check_compiled(&packages, &built.compiled)?;
    let archive = package(
        &root,
        (&built.binaries, &built.guests, &built.needles),
        out,
        (&version, target),
        (&notices, &std_notices, &sbom),
        mtime,
    )?;
    println!("release-check: {}", archive.display());
    Ok(())
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The names in `dir`, sorted.
fn listing_of(dir: &Path) -> Result<Vec<String>, String> {
    let failed = |e: std::io::Error| format!("{}: {e}", dir.display());
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(failed)? {
        let name = entry.map_err(failed)?.file_name();
        names.push(name.to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

fn expect_holds(dir: &Path, names: &[String]) -> Result<(), String> {
    let found = listing_of(dir)?;
    let mut wanted = names.to_vec();
    wanted.sort();
    if found == wanted {
        Ok(())
    } else {
        Err(format!(
            "{} must hold exactly {wanted:?}, and holds {found:?}",
            dir.display()
        ))
    }
}

/// `from` holds one directory per target, each with exactly that target's archive and SBOM, so
/// one target's build job cannot supply another's file. Copies them into `dir`, which must be
/// new or empty, then writes the formula (with both archives only) and `SHA256SUMS` over
/// everything but itself.
pub(super) fn assemble_at(
    from: &Path,
    dir: &Path,
    version: &str,
    targets: &[&str],
) -> Result<(), String> {
    let names: Vec<String> = targets.iter().map(|t| (*t).to_owned()).collect();
    expect_holds(from, &names)?;
    let files = |target: &str| {
        let name = archive_name(version, target);
        [format!("{name}.cdx.json"), format!("{name}.tar.gz")]
    };
    for target in targets {
        expect_holds(&from.join(target), &files(target))?;
    }
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    expect_holds(dir, &[])?;
    let mut sums = BTreeMap::new();
    for target in targets {
        for name in files(target) {
            let bytes = read(&from.join(target).join(&name))?;
            write(&dir.join(&name), &bytes)?;
            sums.insert(name, hex_sha256(&bytes));
        }
    }
    let archive = |target| sums.get(&format!("{}.tar.gz", archive_name(version, target)));
    if let (Some(macos), Some(linux)) = (archive(MACOS), archive(LINUX)) {
        let formula = brew::formula(version, macos, linux);
        write(&dir.join(FORMULA), formula.as_bytes())?;
        sums.insert(FORMULA.to_owned(), hex_sha256(formula.as_bytes()));
    }
    let lines: String = sums
        .iter()
        .map(|(name, sum)| format!("{sum}  {name}\n"))
        .collect();
    write(&dir.join(SUMS), lines.as_bytes())
}

/// `cargo xtask release-assemble`. Without macOS only for a dry run whose macOS job did not run:
/// such a set has no formula, and `release.yml` publishes nothing from a dry run.
pub fn assemble(from: &Path, dir: &Path, without_macos: bool) -> Result<(), String> {
    let targets = if without_macos { &[LINUX][..] } else { TARGETS };
    assemble_at(from, dir, &version()?, targets)?;
    println!("release-assemble: {}", dir.join(SUMS).display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::host_of;

    /// What a fake `mayflyd` does when it is started: refuses without the list beside its real
    /// place, else makes a journal and ends.
    const STARTS: &str = r#"
program=$(/usr/bin/readlink -f "$0")
list=${program%/bin/mayflyd}/libexec/mayfly/guest/launchers.toml
if [ ! -f "$list" ]; then echo "no $list" >&2; exit 1; fi
"#;
    const JOURNALS: &str = r#"
state=$(/usr/bin/sed -n 's/^state_dir = "\(.*\)"$/\1/p' "$2")
: > "$state/journal.db"
exit 1
"#;

    /// A shell script as a binary that answers `--version`, and is `started` otherwise.
    fn fake(path: &Path, name: &str, version: &str, started: &str) {
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo {name} {version}; exit; fi\n{started}"
        );
        fs::write(path, script).expect("binary");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("mode");
    }

    /// A repository root with the files an archive takes, and two fake binaries.
    fn tree(version: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("doc")).expect("doc");
        for name in FILES {
            fs::write(dir.path().join(name), format!("{name}\n")).expect("file");
        }
        let binaries = dir.path().join("bin");
        fs::create_dir(&binaries).expect("bin");
        for name in BINARIES {
            let started = [STARTS, JOURNALS].concat();
            fake(&binaries.join(name), name, version, &started);
        }
        (dir, binaries)
    }

    fn guests() -> Vec<(String, Vec<u8>)> {
        ["launchers.toml", "linux-arm64/launcher"]
            .map(|name| (name.to_owned(), name.as_bytes().to_vec()))
            .into()
    }

    fn listing(archive: &Path) -> Vec<String> {
        output(Command::new("tar").arg("-tzf").arg(archive))
            .expect("tar lists it")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn should_pack_the_binaries_launchers_licences_and_notices_when_a_release_is_packaged() {
        // given
        let (root, binaries) = tree("1.0.0");
        let out = root.path().join("dist");

        // when
        let archive = package(
            root.path(),
            (&binaries, &guests(), &[]),
            &out,
            ("1.0.0", LINUX),
            ("notices", b"std", "{}\n"),
            1_700_000_000,
        )
        .expect("packaged");

        // then
        let top = format!("mayfly-1.0.0-{LINUX}");
        let files: Vec<_> = listing(&archive)
            .into_iter()
            .filter(|l| !l.ends_with('/'))
            .collect();
        assert_eq!(
            files,
            [
                "LICENSE-APACHE",
                "LICENSE-MIT",
                "README.md",
                STD_NOTICES,
                NOTICES,
                "bin/mayfly",
                "bin/mayflyd",
                "doc/runbook.md",
                "doc/security.md",
                "libexec/mayfly/guest/launchers.toml",
                "libexec/mayfly/guest/linux-arm64/launcher",
            ]
            .map(|f| format!("{top}/{f}"))
        );
        assert!(out.join(format!("{top}.cdx.json")).is_file());
    }

    #[test]
    fn should_give_the_same_bytes_when_the_same_files_are_packed_again() {
        // given
        let (root, binaries) = tree("1.0.0");
        let entries = entries(root.path(), &binaries, &guests(), ("n", b"s")).expect("entries");
        let (a, b) = (root.path().join("a"), root.path().join("b"));
        fs::create_dir(&a).expect("a");
        fs::create_dir(&b).expect("b");

        // when
        let first = pack(&a, "x", &entries, 7).expect("packed");
        let second = pack(&b, "x", &entries, 7).expect("packed");

        // then
        assert_eq!(read(&first), read(&second));
    }

    #[test]
    fn should_refuse_the_archive_when_a_binary_reports_another_version() {
        // given
        let (root, binaries) = tree("0.9.0");

        // when
        let verdict = package(
            root.path(),
            (&binaries, &guests(), &[]),
            &root.path().join("dist"),
            ("1.0.0", LINUX),
            ("n", b"s", "{}"),
            0,
        );

        // then
        assert!(verdict.is_err_and(|e| e.contains("not version 1.0.0")));
    }

    #[test]
    fn should_refuse_the_archive_when_mayflyd_does_not_look_for_its_launchers() {
        // given: one that never gets as far as a journal, and one that does without the launchers
        let cases = [
            (STARTS, "does not get past its launchers"),
            (JOURNALS, "does not refuse to start without"),
        ];
        for (started, said) in cases {
            let (root, binaries) = tree("1.0.0");
            fake(&binaries.join("mayflyd"), "mayflyd", "1.0.0", started);

            // when
            let verdict = package(
                root.path(),
                (&binaries, &guests(), &[]),
                &root.path().join("dist"),
                ("1.0.0", LINUX),
                ("n", b"s", "{}"),
                0,
            );

            // then
            assert!(
                verdict.as_ref().is_err_and(|e| e.contains(said)),
                "{verdict:?}"
            );
        }
    }

    #[test]
    fn should_kill_mayflyd_and_refuse_when_it_does_not_end() {
        // given: one that says something and stays
        let (root, binaries) = tree("1.0.0");
        let stays = "echo waiting >&2\nexec /usr/bin/tail -f /dev/null\n";
        fake(&binaries.join("mayflyd"), "mayflyd", "1.0.0", stays);

        // when
        let verdict = finds_its_launchers(root.path(), LINUX, Duration::from_secs(5));

        // then
        let said = verdict.expect_err("refused");
        assert!(said.ends_with("after 5 s: waiting"), "{said}");
    }

    #[test]
    fn should_refuse_the_archive_when_a_packed_file_is_not_what_was_given() {
        // given
        let (root, binaries) = tree("1.0.0");
        let mut entries = entries(root.path(), &binaries, &guests(), ("n", b"s")).expect("entries");
        let archive = pack(root.path(), "x", &entries, 0).expect("packed");
        entries[0].bytes.push(b'!');

        // when
        let verdict = smoke(&archive, "x", &entries, ("1.0.0", LINUX));

        // then
        assert!(verdict.is_err_and(|e| e.contains("not the bytes packed")));
    }

    #[test]
    fn should_refuse_the_archive_when_a_binary_names_a_directory_of_the_building_host() {
        // given: the fake binary says its own version, so the script itself names it
        let (root, binaries) = tree("1.0.0");
        let out = root.path().join("dist");

        // when
        let verdict = package(
            root.path(),
            (&binaries, &guests(), &["echo mayflyd".to_owned()]),
            &out,
            ("1.0.0", LINUX),
            ("n", b"s", "{}"),
            0,
        );

        let launcher = package(
            root.path(),
            (&binaries, &guests(), &["arm64/launcher".to_owned()]),
            &out,
            ("1.0.0", LINUX),
            ("n", b"s", "{}"),
            0,
        );

        // then
        assert!(verdict.is_err_and(|e| e.contains("bin/mayflyd names echo mayflyd")));
        assert!(launcher.is_err_and(|e| e.contains("linux-arm64/launcher names")));
        assert!(!out.join(format!("mayfly-1.0.0-{LINUX}.tar.gz")).exists());
    }

    #[test]
    fn should_refuse_a_name_when_it_does_not_fit_a_tar_header() {
        // given
        let long = "a".repeat(101);

        // when
        let verdict = header(&long, 0o644, 0, 0, b'0');

        // then
        assert!(verdict.is_err());
    }

    #[test]
    fn should_build_only_the_hosts_own_target_when_a_release_is_checked() {
        // given
        let host = host_of("rustc 1\nhost: x86_64-unknown-linux-gnu\n").expect("host");

        // when
        let own = check_host(LINUX, host);
        let cross = check_host(MACOS, host);
        let unknown = check_host("x86_64-pc-windows-msvc", "x86_64-pc-windows-msvc");

        // then
        assert_eq!(own, Ok(()));
        assert!(cross.is_err() && unknown.is_err());
    }

    #[test]
    fn should_remap_and_look_for_each_host_directory_when_the_release_is_built() {
        // given
        let places = Places::new(
            Path::new("/h/.cargo"),
            Path::new("/h/repo"),
            Path::new("/h/repo/target"),
        )
        .expect("places");

        // when
        let env = places.environment(MACOS);
        let needles = places.needles();
        let found = leaked(b"xx/h/repo/src/main.rs", &needles);
        let clean = leaked(b"/mayfly/src/main.rs /cargo/registry", &needles);

        // then
        assert_eq!(
            env[0].1.split('\x1f').next_back(),
            Some("--remap-path-prefix=/h/repo/target=/target")
        );
        assert_eq!(env[1].0, "CFLAGS_aarch64_apple_darwin");
        assert!(env[1].1.contains("-ffile-prefix-map=/h/.cargo=/cargo"));
        assert_eq!(found, Some("/h/repo/"));
        assert_eq!(clean, None);
        assert!(Places::new(Path::new("/a b"), Path::new("/r"), Path::new("/t")).is_err());
    }

    /// One directory per target, as the workflow downloads them.
    fn built(version: &str, targets: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for target in targets {
            let name = archive_name(version, target);
            let of = dir.path().join("built").join(target);
            fs::create_dir_all(&of).expect("target dir");
            fs::write(of.join(format!("{name}.tar.gz")), &name).expect("archive");
            fs::write(of.join(format!("{name}.cdx.json")), "{}").expect("sbom");
        }
        dir
    }

    fn assemble_in(dir: &tempfile::TempDir, targets: &[&str]) -> Result<(), String> {
        let (from, out) = (dir.path().join("built"), dir.path().join("dist"));
        assemble_at(&from, &out, "1.0.0", targets)
    }

    #[test]
    fn should_sum_every_file_and_render_the_formula_when_both_targets_are_there() {
        // given
        let dir = built("1.0.0", TARGETS);

        // when
        assemble_in(&dir, TARGETS).expect("assembled");

        // then: `sha256sum` agrees with every line
        let out = dir.path().join("dist");
        let sums = fs::read_to_string(out.join(SUMS)).expect("sums");
        assert_eq!(sums.lines().count(), 5, "{sums}");
        assert!(sums.contains("  mayfly.rb\n"), "{sums}");
        output(
            Command::new("sha256sum")
                .args(["--check", "--strict", SUMS])
                .current_dir(out),
        )
        .expect("checksums hold");
    }

    #[test]
    fn should_render_no_formula_when_only_linux_was_built() {
        // given
        let dir = built("1.0.0", &[LINUX]);

        // when
        assemble_in(&dir, &[LINUX]).expect("assembled");

        // then
        assert!(!dir.path().join("dist").join(FORMULA).exists());
    }

    #[test]
    fn should_refuse_the_set_when_a_target_does_not_hold_exactly_its_files() {
        // given: a missing target, a stray file, and one target's file beside another's
        let missing = built("1.0.0", &[LINUX]);
        let stray = built("1.0.0", TARGETS);
        fs::write(stray.path().join("built/notes.txt"), "x").expect("stray");
        let swapped = built("1.0.0", TARGETS);
        let other = format!("{}.tar.gz", archive_name("1.0.0", MACOS));
        fs::write(swapped.path().join("built").join(LINUX).join(&other), "x").expect("write");
        let used = built("1.0.0", TARGETS);
        fs::create_dir(used.path().join("dist")).expect("dist");
        fs::write(used.path().join("dist/old"), "x").expect("old");

        // when
        let verdicts = [missing, stray, swapped, used].map(|d| assemble_in(&d, TARGETS));

        // then
        let said: Vec<String> = verdicts.into_iter().filter_map(Result::err).collect();
        assert_eq!(said.len(), 4, "{said:?}");
        assert!(said[2].contains("apple-darwin"), "{said:?}");
    }

    #[test]
    fn should_count_only_what_was_compiled_for_the_target_when_cargo_reports_its_build() {
        // given: an artifact of the target's and a proc macro's, built for the host
        let artifact = |id: &str, file: &str| {
            format!(
                "{{\"reason\":\"compiler-artifact\",\"package_id\":\"{id}\",\"manifest_path\":\"/m\",\
                 \"target\":{{\"kind\":[\"lib\"],\"crate_types\":[\"lib\"],\"name\":\"x\",\"src_path\":\"/s\",\
                 \"edition\":\"2024\",\"doc\":true,\"doctest\":true,\"test\":true}},\"profile\":{{\"opt_level\":\"3\",\
                 \"debuginfo\":0,\"debug_assertions\":false,\"overflow_checks\":false,\"test\":false}},\"features\":[],\
                 \"filenames\":[\"{file}\"],\"executable\":null,\"fresh\":false}}\n"
            )
        };
        let messages = artifact("a", "/t/x86/release/deps/liba.rlib")
            + &artifact("m", "/t/release/deps/libm.so");

        // when
        let compiled = compiled_for(messages.as_bytes(), Path::new("/t/x86"));

        // then
        assert_eq!(compiled, Ok(BTreeSet::from(["a".to_owned()])));
    }
}
