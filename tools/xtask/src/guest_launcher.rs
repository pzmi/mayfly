//! The `guest-launcher` stage: the program mayfly runs inside a Linux guest links as one static
//! aarch64 file, from any host, with the linker that comes with the toolchain (ADR 0097). A guest's
//! C library, or the lack of one, is then never a reason for a launch to fail.
//! Before that it checks that the launcher's revision was looked at since what it is built from
//! changed ([`launcher_revision`]).

use std::fs;
use std::process::{Command, Stdio};

use crate::{check, launcher_revision, repo};

/// The Linux guest's target: Tart runs arm64 guests, and musl links statically.
pub const LINUX_GUEST: &str = "aarch64-unknown-linux-musl";

/// The build, as the catalog shows it.
const BUILD_ARGS: &[&str] = &[
    "build",
    "--locked",
    "--release",
    "-p",
    "mayfly-launcher",
    "--target",
    LINUX_GUEST,
    "--message-format=json-render-diagnostics",
];

/// The stage body. Pinned by `should_run_the_listed_build_when_the_stage_runs` for the command and
/// by [`static_aarch64`]'s tests for the check of the file.
pub fn run() -> i32 {
    let revision = launcher_revision::check(&repo::root());
    match revision.and_then(|()| built()).and_then(|path| {
        let bytes = fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
        static_aarch64(&bytes).map_err(|why| format!("{path}: {why}"))
    }) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("xtask: guest-launcher: {why}");
            1
        }
    }
}

/// Builds the launcher and returns where cargo put it.
fn built() -> Result<String, String> {
    let root = repo::root();
    check::require_target(&root, LINUX_GUEST)?;
    let out = Command::new("cargo")
        .args(BUILD_ARGS)
        .current_dir(&root)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("cannot run cargo: {e}"))?;
    if !out.status.success() {
        return Err("the launcher does not build".into());
    }
    cargo_metadata::Message::parse_stream(out.stdout.as_slice())
        .filter_map(Result::ok)
        .find_map(|message| match message {
            cargo_metadata::Message::CompilerArtifact(artifact)
                if artifact.target.name == "launcher" =>
            {
                artifact.executable
            }
            _ => None,
        })
        .map(cargo_metadata::camino::Utf8PathBuf::into_string)
        .ok_or_else(|| "cargo named no executable".into())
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
        let command = format!("cargo {}", BUILD_ARGS[..7].join(" "));

        // then
        assert!(
            listed.is_some_and(|text| text.starts_with(&command)),
            "{listed:?} does not start with `{command}`"
        );
    }
}
