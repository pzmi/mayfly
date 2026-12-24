//! The `guest-launcher` stage: the program mayfly runs inside a Linux guest links as one static
//! aarch64 file, from any host, with the linker that comes with the toolchain (ADR 0097). A guest's
//! C library, or the lack of one, is then never a reason for a launch to fail.
//! Before that it checks that the launcher's revision was looked at since what it is built from
//! changed ([`launcher_revision`]).
//!
//! And the files a release ships (decision 8): `cargo xtask guest-launchers` builds the launcher for
//! each guest this host can build for and writes them with their list, where a `mayflyd` built in
//! the same target directory looks for them; `release-check` packs the same files.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

use crate::{check, launcher_revision, repo};

/// The Linux guest's target: Tart runs arm64 guests, and musl links statically.
pub const LINUX_GUEST: &str = "aarch64-unknown-linux-musl";

/// The package of the launcher.
pub const PACKAGE: &str = "mayfly-launcher";

/// The folder of the files in an archive, and from the folder above a `bin/` or a profile's.
pub const FOLDER: &str = "libexec/mayfly/guest";

/// The list's name in it.
pub const LIST: &str = "launchers.toml";

/// A guest a launcher is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guest {
    /// The platform as the runner's packages and mayfly's configuration spell it.
    pub platform: &'static str,
    /// The target triple.
    pub target: &'static str,
}

const LINUX: Guest = Guest {
    platform: "linux-arm64",
    target: LINUX_GUEST,
};
const MACOS: Guest = Guest {
    platform: "osx-arm64",
    target: "aarch64-apple-darwin",
};

/// The guests a host of target `host` builds launchers for: Linux ones anywhere, macOS ones on an
/// Apple silicon Mac alone, since that build needs Apple's SDK. Pinned by
/// `tests::should_build_for_macos_guests_only_on_a_mac_when_the_guests_are_asked_for`.
pub fn guests(host: &str) -> &'static [Guest] {
    if host == MACOS.target {
        &[LINUX, MACOS]
    } else {
        &[LINUX]
    }
}

/// The build for `target`, as the catalog shows it.
const fn build_args(target: &str) -> [&str; 8] {
    [
        "build",
        "--locked",
        "--release",
        "-p",
        PACKAGE,
        "--target",
        target,
        "--message-format=json-render-diagnostics",
    ]
}

/// The stage body. Pinned by `should_run_the_listed_build_when_the_stage_runs` for the command and
/// by [`static_aarch64`]'s tests for the check of the file.
pub fn run() -> i32 {
    let revision = launcher_revision::check(&repo::root());
    match revision.and_then(|_| build(LINUX, &[])) {
        Ok(_) => 0,
        Err(why) => {
            eprintln!("xtask: guest-launcher: {why}");
            1
        }
    }
}

/// A launcher that was built and looked at.
pub struct Built {
    pub guest: Guest,
    pub bytes: Vec<u8>,
    /// What cargo said of the build, one JSON message a line.
    pub messages: Vec<u8>,
}

/// Builds the launcher for `guest` with `environment` added to cargo's, and checks the file: a static
/// program for a Linux guest; for a macOS guest, one that runs on this Mac and answers with the
/// revision in the tree.
pub fn build(guest: Guest, environment: &[(String, String)]) -> Result<Built, String> {
    let root = repo::root();
    check::require_target(&root, guest.target)?;
    let out = Command::new("cargo")
        .args(build_args(guest.target))
        .envs(environment.iter().cloned())
        .current_dir(&root)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "the launcher does not build for {}",
            guest.platform
        ));
    }
    let path = cargo_metadata::Message::parse_stream(out.stdout.as_slice())
        .filter_map(Result::ok)
        .find_map(|message| match message {
            cargo_metadata::Message::CompilerArtifact(artifact)
                if artifact.target.name == "launcher" =>
            {
                artifact.executable
            }
            _ => None,
        })
        .ok_or("cargo named no executable")?;
    let bytes = fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
    if guest == LINUX {
        static_aarch64(&bytes)
    } else {
        // `version` is the one verb it answers outside its place in a guest
        let said = Command::new(&path)
            .arg("version")
            .output()
            .map_err(|e| format!("{path}: does not run: {e}"))?;
        launcher_revision::check(&root).and_then(|revision| answers(&said.stdout, &bytes, revision))
    }
    .map_err(|why| format!("{path}: {why}"))?;
    Ok(Built {
        guest,
        bytes,
        messages: out.stdout,
    })
}

/// Whether a launcher's answer to `version` says that it is `bytes` and of `revision`. Pinned by
/// `tests::should_refuse_the_launcher_when_it_answers_for_another_file_or_revision`.
fn answers(said: &[u8], bytes: &[u8], revision: u32) -> Result<(), String> {
    let said: serde_json::Value =
        serde_json::from_slice(said).map_err(|e| format!("answers no JSON: {e}"))?;
    if said["launcher"] == revision && said["sha256"] == sha256(bytes) {
        Ok(())
    } else {
        Err(format!("says {said}, and is revision {revision}"))
    }
}

fn sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The files of [`FOLDER`] for `built`, each with its path there: the launchers and the list
/// `mayflyd` checks them against (`mayfly_composition::guest_launchers`).
pub fn files(revision: u32, built: Vec<(Guest, Vec<u8>)>) -> Vec<(String, Vec<u8>)> {
    let mut list = format!(
        "# The launchers mayfly puts into its guests (ADR 0097): mayflyd checks each file it uses against\n\
         # this list when it starts.\nschema = 1\nrevision = {revision}\n\n[sha256]\n"
    );
    let mut files = Vec::new();
    for (guest, bytes) in built {
        list.push_str(&format!("{} = \"{}\"\n", guest.platform, sha256(&bytes)));
        files.push((format!("{}/launcher", guest.platform), bytes));
    }
    files.push((LIST.to_owned(), list.into_bytes()));
    files
}

/// `cargo xtask guest-launchers`: writes the files into `out`, or [`FOLDER`] in the target
/// directory, where the `mayflyd` of a profile looks.
pub fn install(out: Option<&Path>) -> Result<(), String> {
    let root = repo::root();
    let revision = launcher_revision::check(&root)?;
    let host = repo::host(&root)?;
    let built = guests(&host)
        .iter()
        .map(|guest| build(*guest, &[]).map(|built| (built.guest, built.bytes)))
        .collect::<Result<_, _>>()?;
    let folder = match out {
        Some(folder) => folder.to_owned(),
        None => repo::target_directory(&root)?.join(FOLDER),
    };
    put(&folder, files(revision, built))?;
    println!("guest-launchers: {}", folder.display());
    Ok(())
}

/// Writes `files` below `folder`, the list last, and nothing over a file: each is written beside its
/// place and renamed, since a `mayflyd` may be starting. Only the owner may write them, whatever the
/// umask, or `mayflyd` would refuse them.
fn put(folder: &Path, files: Vec<(String, Vec<u8>)>) -> Result<(), String> {
    for (name, bytes) in files {
        let path: PathBuf = folder.join(name);
        let beside = path.with_extension("new");
        path.parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&beside, bytes))
            .and_then(|()| fs::set_permissions(&beside, fs::Permissions::from_mode(0o644)))
            .and_then(|()| fs::rename(&beside, &path))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// `size` little-endian bytes of `bytes` at `at`.
fn number(bytes: &[u8], at: usize, size: usize) -> Result<usize, String> {
    let field = at
        .checked_add(size)
        .and_then(|end| bytes.get(at..end))
        .ok_or("a truncated ELF file")?;
    let value = field
        .iter()
        .rev()
        .fold(0_u64, |value, byte| value << 8 | u64::from(*byte));
    usize::try_from(value).map_err(|_| "an ELF offset over this host's".into())
}

/// Whether `bytes` are a 64-bit aarch64 ELF program that needs neither a loader (`PT_INTERP`) nor
/// a library (`PT_DYNAMIC`). Pinned by `should_accept_only_a_static_aarch64_program_when_read`.
fn static_aarch64(bytes: &[u8]) -> Result<(), String> {
    const AARCH64: usize = 183;
    const DYNAMIC: usize = 2;
    const INTERP: usize = 3;
    if !bytes.starts_with(b"\x7fELF\x02\x01") {
        return Err("not a 64-bit little-endian ELF file".into());
    }
    let machine = number(bytes, 18, 2)?;
    if machine != AARCH64 {
        return Err(format!("built for ELF machine {machine}, not aarch64"));
    }
    let (table, size, count) = (
        number(bytes, 32, 8)?,
        number(bytes, 54, 2)?,
        number(bytes, 56, 2)?,
    );
    if count == 0 {
        return Err("no program header, so not a program".into());
    }
    for index in 0..count {
        match number(bytes, table.saturating_add(index * size), 4)? {
            INTERP => return Err("it asks for a loader, so it is not static".into()),
            DYNAMIC => return Err("it has a dynamic section, so it is not static".into()),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog;

    /// An ELF header for `machine` with one program header per type in `segments`.
    fn elf(machine: u8, segments: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0_u8; 64];
        bytes[..6].copy_from_slice(b"\x7fELF\x02\x01");
        bytes[18] = machine;
        bytes[32] = 64;
        bytes[54] = 56;
        bytes[56] = u8::try_from(segments.len()).unwrap();
        for kind in segments {
            let mut header = vec![0_u8; 56];
            header[0] = *kind;
            bytes.extend(header);
        }
        bytes
    }

    #[test]
    fn should_accept_only_a_static_aarch64_program_when_read() {
        // given: a loadable segment, then with a loader, a dynamic section, another machine
        let good = elf(183, &[1, 1]);
        let bad = [
            elf(183, &[1, 3]),
            elf(183, &[1, 2]),
            elf(62, &[1]),
            elf(183, &[]),
            good[..100].to_vec(),
            b"#!/bin/sh\n".to_vec(),
        ];

        // when
        let accepted = static_aarch64(&good);
        let refused = bad.map(|bytes| static_aarch64(&bytes).unwrap_err());

        // then
        assert_eq!(accepted, Ok(()));
        assert_eq!(
            refused,
            [
                "it asks for a loader, so it is not static",
                "it has a dynamic section, so it is not static",
                "built for ELF machine 62, not aarch64",
                "no program header, so not a program",
                "a truncated ELF file",
                "not a 64-bit little-endian ELF file",
            ]
        );
    }

    #[test]
    fn should_run_the_listed_build_when_the_stage_runs() {
        // given
        let listed = catalog::find("guest-launcher").map(|c| c.command);

        // when
        let command = format!("cargo {}", build_args(LINUX_GUEST)[..7].join(" "));

        // then
        assert!(
            listed.is_some_and(|text| text.starts_with(&command)),
            "{listed:?} does not start with `{command}`"
        );
    }

    #[test]
    fn should_build_for_macos_guests_only_on_a_mac_when_the_guests_are_asked_for() {
        // given
        let hosts = ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"];

        // when
        let platforms: [Vec<&str>; 2] =
            hosts.map(|host| guests(host).iter().map(|g| g.platform).collect());

        // then
        let both = vec!["linux-arm64", "osx-arm64"];
        assert_eq!(platforms, [both, vec!["linux-arm64"]]);
    }

    #[test]
    fn should_write_the_list_mayflyd_reads_when_the_launchers_are_put_down() {
        // given: the list the reader's own tests read
        let read = "crates/mayfly-composition/tests/fixtures/guest/launchers.toml";
        let read = fs::read_to_string(repo::root().join(read)).expect("the reader's list");
        let dir = tempfile::tempdir().expect("tempdir");
        let built = vec![(LINUX, b"linux".to_vec()), (MACOS, b"mac".to_vec())];

        // when: twice, the second time over the first
        put(dir.path(), files(6, built.clone())).expect("written");
        put(dir.path(), files(7, built)).expect("written again");

        // then
        let text = |name: &str| fs::read_to_string(dir.path().join(name)).expect("a file");
        assert_eq!(text(LIST), read);
        assert_eq!(text("linux-arm64/launcher"), "linux");
        assert_eq!(text("osx-arm64/launcher"), "mac");
        assert_eq!(fs::read_dir(dir.path()).expect("the folder").count(), 3);
        for name in [LIST, "linux-arm64/launcher"] {
            let facts = fs::metadata(dir.path().join(name)).expect("a file");
            assert_eq!(facts.permissions().mode() & 0o7777, 0o644, "{name}");
        }
    }

    #[test]
    fn should_ship_the_launchers_where_mayflyd_looks_when_the_folder_is_named() {
        // given
        let reader = "crates/mayfly-composition/src/guest_launchers.rs";
        let reader = fs::read_to_string(repo::root().join(reader)).expect("the reader");

        // when
        let named = format!("pub const FOLDER: &str = \"{FOLDER}\";");

        // then
        assert!(reader.contains(&named), "{named}");
    }

    #[test]
    fn should_refuse_the_launcher_when_it_answers_for_another_file_or_revision() {
        // given: the answer of revision 1 with the bytes `x`
        let said = format!(
            r#"{{"v":1,"launcher":1,"contract":1,"sha256":"{}"}}"#,
            sha256(b"x")
        );
        let said = said.as_bytes();

        // when
        let own = answers(said, b"x", 1);
        let others = [answers(said, b"y", 1), answers(said, b"x", 2)];
        let missing = answers(b"", b"x", 1);

        // then
        assert_eq!(own, Ok(()));
        assert!(others.iter().all(Result::is_err) && missing.is_err());
    }
}
