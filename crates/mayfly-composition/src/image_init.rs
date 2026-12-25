//! `mayfly image init`: writes the image manifest ([`crate::manifest`]) of an image that is in a
//! registry, so that nobody has to look up its digest or its guest by hand (IMG-01).
//!
//! It resolves the tag once, reads the image's OCI manifest and the VM configuration that names,
//! each checked against its SHA-256, and writes one file. It downloads no disk, starts no VM and
//! runs no Tart. Only the file is written, whole or not at all.
//!
//! **What it cannot know it says**: whether the image has Tart's guest agent, and whether the
//! checksum is the runner's. The checksum is the operator's to give: one read from the place the
//! package comes from would prove nothing. Building the base checks both.
//!
//! **A file that is there** is left as it is when it says the same already, and otherwise only
//! replaced on `--replace`. One case is refused even then: the same image with another runner
//! version. A digest keeps what it was first registered with (the catalog's `manifest_immutable`,
//! ADR 0091 decision 10), so `mayflyd` would log an error and stay with the old pin (planned:
//! IMG-07). The same goes for the revision: it stays with the image, and another image starts at 1,
//! so that going back to one used before gives what it was registered with. A pinned launcher is kept.
//!
//! **What the registry wrote is never printed** but a host's name in the form of one: a manifest can
//! hold anything, control characters for a terminal too.
//!
//! Pinned by the tests below and `mayfly-cli`'s `tests/image_init.rs`.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::net::IpAddr;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use mayfly_adapter_tart::images::{config_arch, config_guest};
use mayfly_adapter_tart::oci::matches;
use mayfly_adapter_tart::verify::{Refusal, download_bytes, layout, sha256_hex};
use mayfly_adapter_tart::{RegistryManifests, RegistryProblem};
use mayfly_control_domain::image::RunnerVersion;
use mayfly_domain::ImageDigest;
use toml::Value;

use crate::config::{
    GuestOs, ProviderKind, image_repository_ok, realm_host_ok, runner_version_ok, sha256_ok,
};
use crate::exit_code::{CONFIG_INVALID, LOCK_REFUSED, STATE_DIR_UNUSABLE};
use crate::manifest::{Arch, ImageSource, Manifest, ManifestLoadError, RunnerPin, runner_version};
use crate::trusted_file;

/// The command line does not say what is wanted (`EX_USAGE`).
const USAGE: u8 = 64;
/// The registry did not answer (`EX_UNAVAILABLE`): trying again may help.
const UNAVAILABLE: u8 = LOCK_REFUSED;
/// The image cannot be used (`EX_CONFIG`).
const UNUSABLE: u8 = CONFIG_INVALID;
/// The file was not written (`EX_CANTCREAT`).
const NOT_WRITTEN: u8 = STATE_DIR_UNUSABLE;

/// The runner release `cargo xtask hw01` pins (`tools/hw01/images.toml`), for an example. Pinned by
/// `crates/mayfly-cli/tests/release_docs.rs::should_give_the_pinned_runner_when_the_page_on_images_shows_an_example`.
pub const TESTED_RUNNER: &str = "2.338.2";

/// The options as given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Asked {
    /// `--from <repository>[:<tag>|@<digest>]`.
    pub from: Option<String>,
    /// `--runner <X.Y.Z>`.
    pub runner: Option<String>,
    /// `--runner-sha256 <hex>`.
    pub runner_sha256: Option<String>,
    /// `--out <file>`.
    pub out: Option<PathBuf>,
    /// `--replace`.
    pub replace: bool,
    /// `--realm-host <host>`, once for each.
    pub realm_hosts: Vec<String>,
}

/// Why nothing was written: the exit code and what to do.
pub type Refused = (u8, String);

/// The options, checked.
#[derive(Debug, PartialEq, Eq)]
struct Wanted {
    repository: String,
    reference: String,
    runner: RunnerPin,
    version: String,
    out: PathBuf,
}

/// The name of the runner's package for `platform`.
fn package(platform: &str, version: &str) -> String {
    format!("actions-runner-{platform}-{version}.tar.gz")
}

/// Where the checksum of a runner's package is found.
fn checksum_help(version: &str) -> String {
    format!(
        "It is among the checksums in the release notes, \
         https://github.com/actions/runner/releases/tag/v{version}, in the line of\n\
         \x20 {} for a macOS image,\n\
         \x20 {} for a Linux image.\n\
         Of a package you downloaded: shasum -a 256 <file>",
        package("osx-arm64", version),
        package("linux-arm64", version),
    )
}

fn usage(text: String) -> Refused {
    (USAGE, text)
}

impl Wanted {
    fn read(asked: &Asked) -> Result<Self, Refused> {
        let missing = |option: &str, what: &str| usage(format!("{option} is missing: {what}"));
        let from = asked.from.as_deref().ok_or_else(|| {
            missing(
                "--from",
                "the image, like ghcr.io/cirruslabs/macos-sequoia-base:latest",
            )
        })?;
        let (repository, reference) = reference(from).ok_or_else(|| {
            usage(format!(
                "--from {from:?} is not an image: write host/path:tag or host/path@sha256:<64 hex digits>"
            ))
        })?;
        let version = asked.runner.as_deref().ok_or_else(|| {
            missing(
                "--runner",
                "the version of GitHub's runner, from https://github.com/actions/runner/releases",
            )
        })?;
        let number = Some(version)
            .filter(|v| runner_version_ok(v))
            .and_then(runner_version)
            .ok_or_else(|| {
                usage(format!(
                    "--runner {version:?} is not a version: write it like {TESTED_RUNNER}"
                ))
            })?;
        let sha256 = asked.runner_sha256.as_deref().ok_or_else(|| {
            missing(
                "--runner-sha256",
                &format!(
                    "the SHA-256 of the runner's package.\n{}",
                    checksum_help(version)
                ),
            )
        })?;
        let sha256 = sha256.to_ascii_lowercase();
        if !sha256_ok(&sha256) {
            return Err(usage(format!(
                "--runner-sha256 is not 64 hex digits.\n{}",
                checksum_help(version)
            )));
        }
        if let Some(host) = asked.realm_hosts.iter().find(|host| !realm_host_ok(host)) {
            return Err(usage(format!(
                "--realm-host {host:?} is not a host's name in lowercase"
            )));
        }
        let out = asked
            .out
            .as_deref()
            .ok_or_else(|| missing("--out", "the file to write, like mac.toml"))?;
        Ok(Self {
            repository,
            reference,
            runner: RunnerPin {
                version: number,
                sha256,
            },
            version: version.to_owned(),
            out: out.to_owned(),
        })
    }
}

/// The repository and the tag or digest of `from`; `latest` when it names neither, as Tart and
/// Docker read it.
fn reference(from: &str) -> Option<(String, String)> {
    let (repository, reference) = if let Some((name, digest)) = from.split_once('@') {
        (name, ImageDigest::new(digest).ok()?.as_str().to_owned())
    } else {
        let slash = from.rfind('/')?;
        match from[slash..].split_once(':') {
            Some((last, tag)) if tag_ok(tag) => (&from[..slash + last.len()], tag.to_owned()),
            Some(_) => return None,
            None => (from, "latest".to_owned()),
        }
    };
    image_repository_ok(repository).then(|| (repository.to_owned(), reference))
}

/// The distribution API's form of a tag.
fn tag_ok(tag: &str) -> bool {
    (1..=128).contains(&tag.len())
        && !tag.starts_with(['.', '-'])
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// What the registry says the image is.
#[derive(Debug, PartialEq, Eq)]
struct Image {
    digest: ImageDigest,
    os: GuestOs,
    download: u64,
    disk: u64,
}

/// The image of `raw`, whose digest is `digest`, and its VM configuration.
fn judged(digest: ImageDigest, raw: &[u8], config: &[u8]) -> Result<Image, String> {
    let layout = layout(raw).map_err(|why| not_tart(&why))?;
    if config_arch(config).is_some_and(|arch| arch != "arm64") {
        return Err(
            "it is for another processor: Tart runs arm64 guests on Apple silicon".to_owned(),
        );
    }
    let os = match config_guest(config) {
        Some(mayfly_data::GuestOs::Macos) => GuestOs::Macos,
        Some(mayfly_data::GuestOs::Linux) => GuestOs::Linux,
        None => return Err("its VM configuration names neither macOS nor Linux".to_owned()),
    };
    Ok(Image {
        digest,
        os,
        download: download_bytes(raw).map_err(|why| not_tart(&why))?,
        disk: layout.disk_bytes(),
    })
}

/// How the media types of a Tart image's layers begin.
const TART_LAYER: &str = "application/vnd.cirruslabs.tart.";

fn not_tart(why: &Refusal) -> String {
    match why {
        // the registry wrote `kind`: only a known one is named, in our own words
        Refusal::UnsupportedLayer(kind) if kind == "application/vnd.cirruslabs.tart.disk.v1" => {
            "it is a Tart image in an old form (disk.v1): push it again with a current Tart"
                .to_owned()
        }
        Refusal::UnsupportedLayer(kind) if kind.starts_with(TART_LAYER) => {
            "it is a Tart image in a form mayfly does not take: it takes disk.v2 alone".to_owned()
        }
        Refusal::Annotations => "it is a Tart image without the checksums of its disk's parts: \
             push it again with a current Tart"
            .to_owned(),
        Refusal::UnsupportedLayer(_)
        | Refusal::Unparseable
        | Refusal::Layers
        | Refusal::Content(_) => {
            "it is not an image of a Tart VM (a container's image, say)".to_owned()
        }
    }
}

/// What a person does when `host` has `address` here. The range 198.18.0.0/15 is for benchmarks; what
/// answers with it on somebody's computer is, as a rule, a tool that sends all traffic elsewhere.
fn not_public(host: &str, address: IpAddr) -> Refused {
    // a redirect's host comes from the registry: it is shown only in the form of one
    let host = if realm_host_ok(host) {
        host
    } else {
        "a host it needs"
    };
    let text = format!(
        "{host} has the address {address} on this computer, which is not a public one, and mayfly \
         sends nothing there"
    );
    let made_up = match address {
        IpAddr::V4(v4) => v4.octets()[0] == 198 && v4.octets()[1] & 0xfe == 18,
        IpAddr::V6(_) => false,
    };
    if made_up {
        let cause = "The usual cause is a proxy or VPN tool on this computer that answers names with \
                     made-up addresses. Make an exception for the registry's hosts in that tool, and \
                     run this again";
        (UNAVAILABLE, format!("{text}. {cause}"))
    } else {
        (UNUSABLE, text)
    }
}

/// What a person does about `problem`, met while asking for `what`.
fn told(problem: &RegistryProblem, repository: &str, what: &str) -> Refused {
    let host = repository.split('/').next().unwrap_or(repository);
    let (code, text) = match problem {
        RegistryProblem::Unreachable => (
            UNAVAILABLE,
            format!(
                "{host}, or the host it keeps its data at, did not answer. Check the network and the \
                 name (mayfly uses no proxy), and run it again"
            ),
        ),
        RegistryProblem::Answered(status) => (
            UNAVAILABLE,
            format!("{host} answered with status {status}. Run it again later"),
        ),
        RegistryProblem::NotFound => (UNUSABLE, format!("{host} has no {what} in {repository}")),
        RegistryProblem::TooLarge => (
            UNUSABLE,
            format!("what {host} sent for {what} is larger than any Tart image's"),
        ),
        RegistryProblem::LoginNeeded => (
            UNUSABLE,
            format!(
                "{host} gives {repository} to nobody who is not logged in, or does not have it. \
                 mayfly pulls without a login only: check the name, or make the image public"
            ),
        ),
        // the registry wrote this name: it is offered for a command line only when it is one
        RegistryProblem::TokenElsewhere(realm) if realm_host_ok(realm) => (
            UNUSABLE,
            format!(
                "{host} hands out its pull tokens at {realm:?}. If that is right, add \
                 --realm-host {realm}, and put it into `[images] realm_hosts` too"
            ),
        ),
        RegistryProblem::Challenge | RegistryProblem::TokenElsewhere(_) => (
            UNUSABLE,
            format!("{host} asks for a kind of login mayfly does not know"),
        ),
        RegistryProblem::SentOn => (
            UNUSABLE,
            format!(
                "{host} answered with another address, which mayfly does not follow here: name the \
                 registry that has {repository} itself"
            ),
        ),
        RegistryProblem::Redirected => (
            UNUSABLE,
            format!(
                "{host} keeps {what} where mayfly does not go: it follows one redirect, to a public \
                 HTTPS address"
            ),
        ),
        RegistryProblem::NotPublic { host, address } => not_public(host, *address),
        RegistryProblem::OtherContent => (
            UNUSABLE,
            format!("{host} served something else than {what}: its SHA-256 is another"),
        ),
    };
    (code, format!("{text}. Nothing was written."))
}

/// Asks the registry for the image `wanted` names.
async fn look(wanted: &Wanted, registry: &RegistryManifests) -> Result<Image, Refused> {
    let Wanted {
        repository,
        reference,
        ..
    } = wanted;
    let named = format!("{reference:?}");
    let said = |problem, what: &str| told(&problem, repository, what);
    let raw = registry
        .manifest(repository, reference)
        .await
        .map_err(|problem| said(problem, &named))?;
    let digest = match ImageDigest::new(reference) {
        Ok(digest) if matches(&raw, &digest) => digest,
        Ok(_) => return Err(said(RegistryProblem::OtherContent, &named)),
        Err(_) => ImageDigest::new(&format!("sha256:{}", sha256_hex(&raw)))
            .map_err(|_| said(RegistryProblem::OtherContent, &named))?,
    };
    let unusable = |why: String| {
        (
            UNUSABLE,
            format!("{repository} at {named} cannot be used: {why}. Nothing was written."),
        )
    };
    let config = layout(&raw).map_err(|why| unusable(not_tart(&why)))?.config;
    let config = registry
        .small_blob(repository, &config)
        .await
        .map_err(|problem| said(problem, "the image's VM configuration"))?;
    judged(digest, &raw, &config).map_err(unusable)
}

fn quoted(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}

/// The file's text.
fn rendered(manifest: &Manifest, from: &str, version: &str) -> String {
    format!(
        "# Written by `mayfly image init` from {from}.\n\
         # `mayfly image verify <this file>` checks it after a change by hand.\n\
         schema = 1\n\
         provider = \"tart\"\n\
         os = {os}\n\
         arch = \"arm64\"\n\
         source = {source}\n\
         revision = {revision}\n\
         \n\
         # The runner mayfly puts into the image's base, and the SHA-256 of\n\
         # {package}.\n\
         [runner]\n\
         version = {quoted_version}\n\
         sha256 = {sha256}\n\
         \n\
         # Tart's guest agent, which mayfly needs in the image; checked when the base is built.\n\
         [capabilities]\n\
         guest_agent = true\n\
         {launcher}",
        os = quoted(manifest.os.as_str()),
        source = quoted(&manifest.source.to_string()),
        revision = manifest.revision,
        package = package(manifest.os.runner_platform(), version),
        quoted_version = quoted(version),
        sha256 = quoted(&manifest.runner.sha256),
        launcher = manifest
            .launcher_sha256
            .as_ref()
            .map_or_else(String::new, |pin| {
                format!(
                    "\n# The launcher this file pins: mayflyd starts with this one only.\n\
                     [launcher]\nsha256 = {}\n",
                    quoted(pin)
                )
            }),
    )
}

/// What to do about the file that is there.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// It says the same.
    Keep,
    /// Write it, with this revision, over the one that is there if there is one.
    Write { revision: u64, over: bool },
}

/// What to do when the file pins the launcher of the other guest: with the pin kept, `mayflyd` would
/// not start, and dropping it is the operator's to do. Pinned by
/// `crates/mayfly-cli/tests/image_init.rs::should_say_which_lines_to_remove_when_the_pin_is_for_the_other_guest`.
fn other_guest(held: &Manifest, new: &Manifest, pin: &str, out: &str) -> String {
    format!(
        "{out} pins mayfly's launcher for {} guests, and this image is for {} guests, which have \
         another launcher. It was left as it is.\n\
         To keep it, name another file with --out.\n\
         To replace it, remove these two lines from {out}:\n\
         \x20 [launcher]\n\
         \x20 sha256 = \"{pin}\"\n\
         and run this again with --replace: mayfly then uses the launcher it ships.\n\
         To pin that one, add the two lines to the new file with the SHA-256 that mayfly's own list \
         has for {platform}: {}/{} in the folder mayfly is installed in.",
        held.os.as_str(),
        new.os.as_str(),
        crate::guest_launchers::FOLDER,
        crate::guest_launchers::LIST,
        platform = new.os.runner_platform(),
    )
}

/// Compares `new` with the file that is there, `None` when there is none. Pinned by
/// `tests::should_replace_only_what_mayflyd_would_take_when_the_file_is_there`.
fn step(
    held: Option<&Manifest>,
    new: &Manifest,
    replace: bool,
    out: &str,
) -> Result<Step, Refused> {
    let Some(held) = held else {
        return Ok(Step::Write {
            revision: 1,
            over: false,
        });
    };
    let same_image = held.source.digest == new.source.digest;
    // what the catalog keeps of an image for good, the revision set to the one that is there
    let kept = |manifest: &Manifest| (manifest.recorded().os, manifest.runner.version);
    let differs = differences(held, new);
    if differs.is_empty() {
        return Ok(Step::Keep);
    }
    let list = differs.join("\n  ");
    if same_image && kept(held) != kept(new) {
        return Err((
            NOT_WRITTEN,
            format!(
                "{out} is for the same image with another runner or guest, and was left as it is:\n  \
                 {list}\n\
                 mayfly keeps the runner version an image was first used with: mayflyd would log an \
                 error and go on with the old one. A newer runner needs an image with another digest, \
                 which any new push has. If no mayflyd has started with {out} yet, delete it and run \
                 this again."
            ),
        ));
    }
    if let Some(pin) = held.launcher_sha256.as_ref().filter(|_| held.os != new.os) {
        return Err((NOT_WRITTEN, other_guest(held, new, pin, out)));
    }
    if !replace {
        return Err((
            NOT_WRITTEN,
            format!(
                "{out} is there and says something else, so it was left as it is:\n  {list}\n\
                 Add --replace to write it anew; what was changed in it by hand is lost."
            ),
        ));
    }
    Ok(Step::Write {
        // another image starts anew: the catalog compares it with what that image had before
        revision: if same_image { held.revision } else { 1 },
        over: true,
    })
}

/// What `new` says otherwise than `held`, the revision aside; a launcher pinned there stays pinned.
fn differences(held: &Manifest, new: &Manifest) -> Vec<String> {
    let mut found = Vec::new();
    let mut compare = |what: &str, old: String, now: String| {
        if old != now {
            found.push(format!("{what}: {old} there, {now} now"));
        }
    };
    let version = |v: RunnerVersion| format!("{}.{}.{}", v.major, v.minor, v.patch);
    compare("image", held.source.to_string(), new.source.to_string());
    compare(
        "guest",
        held.os.as_str().to_owned(),
        new.os.as_str().to_owned(),
    );
    compare(
        "runner",
        version(held.runner.version),
        version(new.runner.version),
    );
    compare(
        "runner's SHA-256",
        held.runner.sha256.clone(),
        new.runner.sha256.clone(),
    );
    found
}

fn unwritten(path: &Path, why: impl std::fmt::Display) -> Refused {
    (
        NOT_WRITTEN,
        format!("{}: {why}. Nothing was written.", path.display()),
    )
}

/// The file `out` names, absolute, a link followed: `mayflyd` follows one too. Its folder must be
/// there.
fn target(out: &Path) -> Result<PathBuf, Refused> {
    if out.symlink_metadata().is_ok() {
        return out.canonicalize().map_err(|why| unwritten(out, why));
    }
    let name = out
        .file_name()
        .ok_or_else(|| unwritten(out, "not the name of a file"))?;
    let folder = match out.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    let folder = folder
        .canonicalize()
        .map_err(|why| unwritten(folder, why))?;
    Ok(folder.join(name))
}

/// The manifest at `path`, `None` when nothing is there. What is no manifest is never written over.
fn held(path: &Path) -> Result<Option<Manifest>, Refused> {
    let foreign = |why: String| {
        (
            NOT_WRITTEN,
            format!(
                "{} is there and is no valid image manifest, so it was left as it is: name another \
                 file, or move it away. {why}",
                path.display()
            ),
        )
    };
    match fs::symlink_metadata(path) {
        Err(why) if why.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(why) => return Err(unwritten(path, why)),
        Ok(meta) if !meta.is_file() => return Err(foreign("It is no regular file.".to_owned())),
        Ok(_) => {}
    }
    match Manifest::load_trusted(path, trusted_file::effective_uid()) {
        Ok(manifest) => Ok(Some(manifest)),
        // `mayflyd` would refuse it whatever it says
        Err(why @ ManifestLoadError::Refused { .. }) => {
            Err((NOT_WRITTEN, format!("{why}. Nothing was written.")))
        }
        Err(why) => Err(foreign(why.to_string())),
    }
}

/// Puts `text` at `path`, whole or not at all: written beside it first, mode 0644 whatever the umask
/// (`mayflyd` refuses a manifest that others may write), then put in place. Without `over` a file
/// that came in between is left alone. Pinned by
/// `tests::should_leave_no_other_file_when_one_is_put_in_place`.
fn put(path: &Path, text: &str, over: bool) -> io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let beside = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&beside)?;
    let placed = file
        .set_permissions(fs::Permissions::from_mode(0o644))
        .and_then(|()| file.write_all(text.as_bytes()))
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            if over {
                fs::rename(&beside, path)
            } else {
                fs::hard_link(&beside, path)
            }
        });
    // after a rename there is none
    let _ = fs::remove_file(&beside);
    placed
}

/// `bytes` as a person reads it, in the units a Mac shows.
fn size(bytes: u64) -> String {
    let tenths = |unit: u64| {
        let tenths = bytes.saturating_add(unit / 20) / (unit / 10);
        format!("{}.{}", tenths / 10, tenths % 10)
    };
    match bytes {
        0..1_000_000 => format!("{bytes} bytes"),
        1_000_000..1_000_000_000 => format!("{} MB", tenths(1_000_000)),
        _ => format!("{} GB", tenths(1_000_000_000)),
    }
}

/// What a person reads after a run that found or wrote the file.
fn report(
    wrote: bool,
    path: &Path,
    from: &str,
    image: &Image,
    manifest: &Manifest,
    asked: &Asked,
    version: &str,
) -> String {
    let mut out = String::new();
    let first = if wrote {
        "wrote"
    } else {
        "unchanged, it says this already:"
    };
    let repository = &manifest.source.repository;
    let _ = write!(
        out,
        "{first} {path}\n\
         \x20 image     {repository}@{digest}\n\
         \x20 from      {from}\n\
         \x20 guest     {os}, arm64\n\
         \x20 size      {download} to download, {disk} unpacked\n\
         \x20 runner    {version}, revision {revision}\n{launcher}\
         \n\
         In mayfly's configuration:\n\
         \n\
         \x20 [images]\n\
         \x20 repository = {quoted_repository}\n",
        path = path.display(),
        digest = manifest.source.digest,
        os = manifest.os.as_str(),
        download = size(image.download),
        disk = size(image.disk),
        revision = manifest.revision,
        launcher = manifest
            .launcher_sha256
            .as_ref()
            .map_or_else(String::new, |pin| format!(
                "  launcher  pinned to {pin}, as before\n"
            )),
        quoted_repository = quoted(repository),
    );
    if !asked.realm_hosts.is_empty() {
        let hosts: Vec<String> = asked.realm_hosts.iter().map(|host| quoted(host)).collect();
        let _ = writeln!(out, "  realm_hosts = [{}]", hosts.join(", "));
    }
    let _ = write!(
        out,
        "\n\
         \x20 [[pools]]\n\
         \x20 guest_os = {os}\n\
         \x20 image_manifest = {path}\n\
         \n\
         Not checked: that the image has Tart's guest agent, that the agent's user is root or has\n\
         sudo without a password, and that the SHA-256 is that of\n\
         {package}. mayflyd checks all three when it builds the base.\n\
         An image mayflyd has used before must have the runner version and the revision it had then.",
        os = quoted(manifest.os.as_str()),
        path = quoted(&path.display().to_string()),
        package = package(manifest.os.runner_platform(), version),
    );
    out
}

/// Runs the command: `Ok` with what to print, or the exit code and why not.
///
/// # Errors
/// [`Refused`]: 64 for the options, 69 when the registry did not answer, 78 for an image that
/// cannot be used, 73 when the file was not written.
pub fn run(asked: &Asked) -> Result<String, Refused> {
    let wanted = Wanted::read(asked)?;
    // before anything is asked of the registry
    let path = target(&wanted.out)?;
    let there = held(&path)?;
    let unready = |why: &str| {
        (
            crate::exit_code::FAILED,
            format!("{why}. Nothing was written."),
        )
    };
    let registry = RegistryManifests::with_realm_hosts(asked.realm_hosts.clone())
        .map_err(|_| unready("the certificates this computer trusts could not be read"))?;
    let image = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| unready("the network could not be used"))?
        .block_on(look(&wanted, &registry))?;
    let mut manifest = Manifest {
        provider: ProviderKind::Tart,
        os: image.os,
        arch: Arch::Arm64,
        source: ImageSource {
            repository: wanted.repository.clone(),
            digest: image.digest.clone(),
        },
        revision: there.as_ref().map_or(1, |held| held.revision),
        runner: wanted.runner.clone(),
        // the operator's choice, whatever the image
        launcher_sha256: there.as_ref().and_then(|held| held.launcher_sha256.clone()),
    };
    let shown = path.display().to_string();
    let separator = if ImageDigest::new(&wanted.reference).is_ok() {
        '@'
    } else {
        ':'
    };
    let from = format!("{}{separator}{}", wanted.repository, wanted.reference);
    let wrote = match step(there.as_ref(), &manifest, asked.replace, &shown)? {
        Step::Keep => false,
        Step::Write { revision, over } => {
            manifest.revision = revision;
            let text = rendered(&manifest, &from, &wanted.version);
            put(&path, &text, over).map_err(|why| unwritten(&path, why))?;
            true
        }
    };
    Ok(report(
        wrote,
        &path,
        &from,
        &image,
        &manifest,
        asked,
        &wanted.version,
    ))
}

#[cfg(test)]
mod tests {
    use mayfly_control::store::{AggregateStore, Clock as _};
    use mayfly_control_domain::Actor;
    use mayfly_domain::Epoch;
    use mayfly_testkit_shared::world::private_tempdir;

    use super::*;
    use crate::clocks::{OsRng, SystemClock};
    use crate::supervise::Notifier;

    fn asked() -> Asked {
        Asked {
            from: Some("ghcr.io/acme/mac:latest".to_owned()),
            runner: Some("2.330.0".to_owned()),
            runner_sha256: Some("c".repeat(64)),
            out: Some(PathBuf::from("mac.toml")),
            ..Asked::default()
        }
    }

    fn manifest(digest: char, version: RunnerVersion, sha256: char) -> Manifest {
        Manifest {
            provider: ProviderKind::Tart,
            os: GuestOs::Macos,
            arch: Arch::Arm64,
            source: ImageSource {
                repository: "ghcr.io/acme/mac".to_owned(),
                digest: ImageDigest::new(&format!("sha256:{}", digest.to_string().repeat(64)))
                    .unwrap_or_else(|e| panic!("{e}")),
            },
            revision: 4,
            runner: RunnerPin {
                version,
                sha256: sha256.to_string().repeat(64),
            },
            launcher_sha256: None,
        }
    }

    #[test]
    fn should_read_the_tag_or_the_digest_when_an_image_is_named() {
        // given
        let pinned = format!("sha256:{}", "a".repeat(64));
        let digest = format!("ghcr.io/acme/mac@{pinned}");
        let cases = [
            ("ghcr.io/acme/mac:14.5", Some(("ghcr.io/acme/mac", "14.5"))),
            ("ghcr.io/acme/mac", Some(("ghcr.io/acme/mac", "latest"))),
            ("localhost:5000/mac", Some(("localhost:5000/mac", "latest"))),
            ("localhost:5000/mac:x", Some(("localhost:5000/mac", "x"))),
            (&digest, Some(("ghcr.io/acme/mac", pinned.as_str()))),
            ("mac:latest", None),
            ("ghcr.io/acme/mac:", None),
            ("ghcr.io/acme/mac:a?b", None),
            ("ghcr.io/acme/mac@sha256:12", None),
            ("https://ghcr.io/acme/mac:x", None),
            ("ghcr.io/Acme/mac:x", None),
        ];

        for (from, expected) in cases {
            // when
            let read = reference(from);

            // then
            let expected = expected.map(|(r, t)| (r.to_owned(), t.to_owned()));
            assert_eq!(read, expected, "{from}");
        }
    }

    #[test]
    fn should_say_where_the_checksum_is_when_it_is_missing_or_none() {
        for given in [None, Some("abc".to_owned())] {
            // given
            let asked = Asked {
                runner_sha256: given,
                ..asked()
            };

            // when
            let refused = Wanted::read(&asked);

            // then
            let (code, text) = refused.err().unwrap_or_default();
            assert_eq!(code, 64);
            for part in [
                "https://github.com/actions/runner/releases/tag/v2.330.0",
                "among the checksums in the release notes",
                "actions-runner-osx-arm64-2.330.0.tar.gz for a macOS image",
                "actions-runner-linux-arm64-2.330.0.tar.gz for a Linux image",
                "shasum -a 256 <file>",
            ] {
                assert!(text.contains(part), "{part}: {text}");
            }
        }
    }

    #[test]
    fn should_name_the_option_when_one_is_missing_or_wrong() {
        // given
        let none = |change: fn(&mut Asked)| {
            let mut asked = asked();
            change(&mut asked);
            asked
        };
        let cases = [
            (none(|a| a.from = None), "--from is missing"),
            (none(|a| a.from = Some("mac".into())), "--from \"mac\""),
            (none(|a| a.runner = None), "--runner is missing"),
            (
                none(|a| a.runner = Some("v2.330".into())),
                "--runner \"v2.330\"",
            ),
            (
                none(|a| a.runner = Some("2.330.99999999999".into())),
                "--runner",
            ),
            (none(|a| a.out = None), "--out is missing"),
            (none(|a| a.realm_hosts = vec!["A b".into()]), "--realm-host"),
        ];

        for (asked, said) in cases {
            // when
            let refused = run(&asked);

            // then
            let (code, text) = refused.err().unwrap_or_default();
            assert_eq!(code, 64, "{text}");
            assert!(text.starts_with(said), "{text}");
        }
    }

    #[test]
    fn should_replace_only_what_mayflyd_would_take_when_the_file_is_there() {
        // given
        let (old, newer) = (RunnerVersion::new(2, 330, 0), RunnerVersion::new(2, 331, 0));
        let there = manifest('a', old, 'c');
        let pinned = Manifest {
            launcher_sha256: Some("d".repeat(64)),
            ..there.clone()
        };
        let linux = Manifest {
            os: GuestOs::Linux,
            ..manifest('b', old, 'c')
        };
        let write = |revision, over| Ok(Step::Write { revision, over });
        let cases = [
            (None, manifest('a', old, 'c'), false, write(1, false)),
            (Some(&there), manifest('a', old, 'c'), false, Ok(Step::Keep)),
            (Some(&there), manifest('a', old, 'c'), true, Ok(Step::Keep)),
            (
                Some(&there),
                manifest('a', old, 'd'),
                false,
                Err("Add --replace"),
            ),
            // the same image keeps its revision: another would be refused by the catalog
            (Some(&there), manifest('a', old, 'd'), true, write(4, true)),
            (
                Some(&pinned),
                manifest('a', old, 'c'),
                false,
                Ok(Step::Keep),
            ),
            (Some(&pinned), linux.clone(), false, Err("[launcher]")),
            (Some(&pinned), linux.clone(), true, Err("[launcher]")),
            (Some(&there), linux, true, write(1, true)),
            (
                Some(&there),
                manifest('b', newer, 'd'),
                true,
                write(1, true),
            ),
            (
                Some(&there),
                manifest('a', newer, 'd'),
                true,
                Err("another digest"),
            ),
            (
                Some(&there),
                manifest('a', newer, 'd'),
                false,
                Err("another digest"),
            ),
        ];

        for (index, (held, new, replace, expected)) in cases.into_iter().enumerate() {
            // when
            let found = step(held, &new, replace, "/m/mac.toml");

            // then
            match (found, expected) {
                (Err((code, text)), Err(part)) => {
                    assert_eq!(code, 73, "{index}");
                    assert!(text.contains(part), "{index}: {text}");
                }
                (found, expected) => {
                    assert_eq!(
                        found.map_err(|e| e.1),
                        expected.map_err(str::to_owned),
                        "{index}"
                    );
                }
            }
        }
    }

    #[test]
    fn should_say_the_same_as_the_manifest_when_the_file_is_read_again() {
        // given
        for pin in [None, Some("d".repeat(64))] {
            let manifest = Manifest {
                launcher_sha256: pin,
                ..manifest('a', RunnerVersion::new(2, 330, 0), 'c')
            };

            // when
            let text = rendered(&manifest, "ghcr.io/acme/mac:latest", "2.330.0");

            // then
            assert_eq!(Manifest::parse(&text), Ok(manifest), "{text}");
            assert!(text.contains("actions-runner-osx-arm64-2.330.0.tar.gz"));
        }
    }

    #[test]
    fn should_leave_no_other_file_when_one_is_put_in_place() {
        // given
        let dir = private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("mac.toml");
        let read = || fs::read_to_string(&path).unwrap_or_default();

        // when
        let first = put(&path, "one", false).map_err(|e| e.kind());
        let second = put(&path, "two", false).map_err(|e| e.kind());
        let kept = read();
        let third = put(&path, "three", true).map_err(|e| e.kind());

        // then
        assert_eq!(
            (first, second, third),
            (Ok(()), Err(io::ErrorKind::AlreadyExists), Ok(()))
        );
        assert_eq!((kept.as_str(), read().as_str()), ("one", "three"));
        let names = fs::read_dir(dir.path()).map(Iterator::count);
        assert_eq!(names.unwrap_or_default(), 1);
        let mode = fs::metadata(&path).map(|m| m.permissions().mode() & 0o777);
        assert_eq!(mode.unwrap_or_default(), 0o644);
    }

    #[test]
    fn should_say_what_to_do_when_the_registry_gives_nothing() {
        // given
        let not_public = |host: &str, address: [u8; 4]| RegistryProblem::NotPublic {
            host: host.to_owned(),
            address: address.into(),
        };
        let cases = [
            (RegistryProblem::Unreachable, 69, "mayfly uses no proxy"),
            (RegistryProblem::Answered(503), 69, "status 503"),
            (RegistryProblem::NotFound, 78, "ghcr.io has no \"x\" in"),
            (RegistryProblem::TooLarge, 78, "larger"),
            (RegistryProblem::LoginNeeded, 78, "without a login only"),
            (
                RegistryProblem::TokenElsewhere("auth.example.com".to_owned()),
                78,
                "add --realm-host auth.example.com, and put it into `[images] realm_hosts`",
            ),
            (
                RegistryProblem::TokenElsewhere("a.b;id".to_owned()),
                78,
                "a kind of login",
            ),
            (RegistryProblem::Challenge, 78, "a kind of login"),
            (
                RegistryProblem::TokenElsewhere("\u{1b}[2J".to_owned()),
                78,
                "a kind of login",
            ),
            (RegistryProblem::SentOn, 78, "another address"),
            (RegistryProblem::Redirected, 78, "follows one redirect"),
            (
                not_public("auth.example.com", [198, 19, 0, 7]),
                69,
                "auth.example.com has the address 198.19.0.7 on this computer",
            ),
            (
                not_public("auth.example.com", [198, 18, 0, 7]),
                69,
                "The usual cause is a proxy or VPN tool",
            ),
            (
                not_public("auth.example.com", [10, 0, 0, 7]),
                78,
                "10.0.0.7 on this computer, which is not a public one, and mayfly sends nothing \
                 there. Nothing",
            ),
            (
                not_public("a;\u{1b}[2J", [10, 0, 0, 7]),
                78,
                "a host it needs has the address",
            ),
            (RegistryProblem::OtherContent, 78, "its SHA-256 is another"),
        ];

        for (problem, code, said) in cases {
            // when
            let refused = told(&problem, "ghcr.io/acme/mac", "\"x\"");

            // then
            assert_eq!(refused.0, code);
            assert!(refused.1.contains(said), "{}", refused.1);
            assert!(refused.1.ends_with("Nothing was written."));
            assert!(!refused.1.contains(char::is_control), "{:?}", refused.1);
        }
    }

    #[test]
    fn should_say_what_the_image_is_when_it_cannot_be_used() {
        // given
        let digest = || {
            manifest('a', RunnerVersion::new(2, 330, 0), 'c')
                .source
                .digest
        };
        let layer = |kind: &str| {
            format!(
                r#"{{"mediaType":"application/vnd.cirruslabs.tart.{kind}","digest":"sha256:{}","size":3,"annotations":{{"org.cirruslabs.tart.uncompressed-size":"40","org.cirruslabs.tart.uncompressed-content-digest":"sha256:{}"}}}}"#,
                "b".repeat(64),
                "b".repeat(64)
            )
        };
        let raw = |disk: &str| {
            format!(
                r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","layers":[{},{},{}]}}"#,
                layer("config.v1"),
                layer(disk),
                layer("nvram.v1")
            )
        };
        let index = r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[]}"#;
        let mac = r#"{"os":"darwin","arch":"arm64"}"#;
        let cases = [
            (index.to_owned(), mac, "not an image of a Tart VM"),
            (raw("disk.v1"), mac, "push it again with a current Tart"),
            (
                raw("disk.asif.overlay.v1"),
                mac,
                "does not take: it takes disk.v2 alone",
            ),
            (
                raw("disk.v2"),
                r#"{"os":"darwin","arch":"amd64"}"#,
                "for another processor",
            ),
            (
                raw("disk.v2"),
                r#"{"os":"plan9"}"#,
                "neither macOS nor Linux",
            ),
        ];

        for (raw, config, said) in cases {
            // when
            let found = judged(digest(), raw.as_bytes(), config.as_bytes());

            // then
            let why = found.err().unwrap_or_default();
            assert!(why.contains(said), "{why}");
        }
        let good = judged(digest(), raw("disk.v2").as_bytes(), mac.as_bytes());
        assert_eq!(
            good.map(|image| (image.os, image.download, image.disk)),
            Ok((GuestOs::Macos, 9, 40))
        );
    }

    /// `text` with `field`'s value replaced by one that would clear a terminal.
    fn hostile(text: &str, field: &str) -> String {
        let start = format!("\"{field}\":\"");
        let mut parts = text.split(&start);
        let mut out = parts.next().unwrap_or_default().to_owned();
        for part in parts {
            let rest = part.find('"').map_or("", |end| &part[end..]);
            let _ = write!(
                out,
                "{start}application/vnd.cirruslabs.tart.\\u001b[2J\\u0007{rest}"
            );
        }
        out
    }

    #[test]
    fn should_print_nothing_the_registry_wrote_when_a_field_holds_control_characters() {
        // given: an image whose fields hold an escape, one after the other
        let digest = || {
            manifest('a', RunnerVersion::new(2, 330, 0), 'c')
                .source
                .digest
        };
        let layer = |kind: &str| {
            format!(
                r#"{{"mediaType":"application/vnd.cirruslabs.tart.{kind}","digest":"sha256:{0}","size":3,"annotations":{{"org.cirruslabs.tart.uncompressed-size":"40","org.cirruslabs.tart.uncompressed-content-digest":"sha256:{0}"}}}}"#,
                "b".repeat(64),
            )
        };
        let raw = format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","layers":[{},{},{}]}}"#,
            layer("config.v1"),
            layer("disk.v2"),
            layer("nvram.v1")
        );
        let config = r#"{"os":"darwin","arch":"arm64"}"#;
        let fields = [
            "mediaType",
            "digest",
            "org.cirruslabs.tart.uncompressed-size",
            "org.cirruslabs.tart.uncompressed-content-digest",
        ];
        let mut cases: Vec<(String, String)> = fields
            .iter()
            .map(|field| (hostile(&raw, field), config.to_owned()))
            .collect();
        // the kind of one layer alone
        cases.push((
            raw.replace("tart.disk.v2", "tart.disk.v2\\u001b[2J"),
            config.to_owned(),
        ));
        cases.push((raw.clone(), hostile(config, "os")));
        cases.push((raw.clone(), hostile(config, "arch")));

        for (raw, config) in cases {
            // when
            let found = judged(digest(), raw.as_bytes(), config.as_bytes());

            // then
            let why = found.err().unwrap_or_default();
            assert!(!why.is_empty(), "{raw} {config}");
            assert!(!why.contains(char::is_control), "{why:?}");
            assert!(!why.contains("[2J"), "{why:?}");
        }
    }

    /// The catalog itself decides: an image that was replaced is taken again when it comes back.
    #[test]
    fn should_give_what_the_catalog_takes_when_the_image_goes_back_to_an_earlier_one() {
        // given
        let dir = private_tempdir().unwrap_or_else(|e| panic!("{e}"));
        let journal = mayfly_adapter_sqlite::SqliteJournal::open(
            &dir.path().join("journal.sqlite3"),
            mayfly_adapter_sqlite::SqliteOptions::new(SystemClock.now()),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let store = AggregateStore::new::<mayfly_control_domain::ControlAggregates>(
            journal,
            SystemClock,
            OsRng::seeded().unwrap_or_else(|e| panic!("{e}")),
            Notifier::new(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let runner = RunnerVersion::new(2, 330, 0);
        let images = ['a', 'b', 'a'].map(|digest| manifest(digest, runner, 'c'));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|e| panic!("{e}"));

        // when
        let mut held: Option<Manifest> = None;
        let mut taken = Vec::new();
        for mut image in images {
            let next = step(held.as_ref(), &image, true, "mac.toml");
            let Ok(Step::Write { revision, .. }) = next else {
                panic!("{next:?}");
            };
            image.revision = revision;
            taken.push(runtime.block_on(mayfly_control::images::register_image(
                &store,
                &image.source.digest,
                image.recorded(),
                Actor::Startup,
                Epoch::FIRST,
            )));
            held = Some(image);
        }

        // then
        assert_eq!(taken, [Ok(()), Ok(()), Ok(())]);
    }

    #[test]
    fn should_write_a_size_as_a_person_reads_it_when_it_is_shown() {
        // given
        let sizes = [999_999, 1_000_000, 25_411_969_700, 49_960_000_000];

        // when
        let said = sizes.map(size);

        // then
        assert_eq!(said, ["999999 bytes", "1.0 MB", "25.4 GB", "50.0 GB"]);
    }
}
