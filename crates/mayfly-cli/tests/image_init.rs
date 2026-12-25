//! `mayfly image init` end to end (IMG-01): the built binary against `mayfly-fake-registry` over
//! HTTPS. Linux only: the binary trusts the operating system's roots alone, and only there can a test
//! add its own (`SSL_CERT_FILE`).
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Output};

use mayfly_composition::manifest::Manifest;
use mayfly_fake_registry::{FakeRegistry, GuestOs, Images, TartImage};

const NAME: &str = "acme/mac";
const SHA256: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

struct World {
    dir: tempfile::TempDir,
    registry: FakeRegistry,
}

impl World {
    fn new(images: Images) -> Self {
        let dir = mayfly_testkit_shared::world::private_tempdir().expect("a folder");
        let registry = FakeRegistry::start(images).expect("a registry");
        std::fs::write(dir.path().join("ca.pem"), registry.ca_pem()).expect("the CA");
        std::fs::create_dir(dir.path().join("out")).expect("a folder");
        Self { dir, registry }
    }

    fn out(&self) -> PathBuf {
        let folder = self.dir.path().join("out").canonicalize();
        folder.expect("the folder").join("mac.toml")
    }

    fn repository(&self) -> String {
        format!("localhost:{}/{NAME}", self.registry.addr().port())
    }

    fn init(&self, reference: &str, runner: &str, more: &[&str]) -> Output {
        mayfly()
            .env("SSL_CERT_FILE", self.dir.path().join("ca.pem"))
            // a proxy that nothing serves: none is used
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .args(["image", "init", "--runner", runner])
            .arg("--from")
            .arg(format!("{}{reference}", self.repository()))
            .arg("--out")
            .arg(self.out())
            .args(["--runner-sha256", SHA256])
            .args(more)
            .output()
            .expect("run mayfly")
    }

    fn files(&self) -> usize {
        std::fs::read_dir(self.dir.path().join("out"))
            .expect("the folder")
            .count()
    }
}

/// `mayfly` with an empty environment, but for where a coverage run wants its profile: else it is
/// written into the crate's folder.
fn mayfly() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mayfly"));
    command
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)));
    command
}

fn image(content: &[u8]) -> TartImage {
    TartImage::synthetic(content, GuestOs::Macos)
}

fn tagged(images: Images, tag: &str, image: &TartImage) -> Images {
    images
        .publish(NAME, image)
        .serve_at(NAME, tag, image.manifest())
}

fn said(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn should_write_a_manifest_mayfly_reads_when_the_image_is_named_by_its_tag() {
    // given
    let image = image(b"one");
    let world = World::new(tagged(Images::new(), "latest", &image));

    // when
    let output = world.init(":latest", "2.330.0", &[]);

    // then
    let text = said(&output);
    assert_eq!(output.status.code(), Some(0), "{text}");
    let manifest = Manifest::load(&world.out()).expect("a manifest");
    assert_eq!(manifest.source.digest.as_str(), image.digest());
    assert_eq!(manifest.source.repository, world.repository());
    assert_eq!(manifest.os.as_str(), "macos");
    assert_eq!((manifest.revision, manifest.launcher_sha256), (1, None));
    let mode = std::fs::metadata(world.out()).expect("the file");
    assert_eq!(mode.permissions().mode() & 0o777, 0o644);
    for line in [
        format!("wrote {}\n", world.out().display()),
        format!("  repository = \"{}\"\n", world.repository()),
        "  guest_os = \"macos\"\n".to_owned(),
        format!("  image_manifest = \"{}\"\n", world.out().display()),
        "Not checked: that the image has Tart's guest agent".to_owned(),
    ] {
        assert!(text.contains(&line), "{line}: {text}");
    }
    // the disk's parts were not asked for: the manifest, and the VM's configuration
    assert_eq!(world.registry.served().len(), 2);
}

#[test]
fn should_change_the_file_only_when_told_to_and_the_image_moved() {
    // given: a tag that moves after the first run
    let (one, two) = (image(b"one"), image(b"two"));
    let images = tagged(tagged(Images::new(), "old", &one), "new", &two);
    let world = World::new(images);
    let first = world.init(":old", "2.330.0", &[]);
    let read = || std::fs::read_to_string(world.out()).expect("the file");
    let before = read();

    // when
    let again = world.init(":old", "2.330.0", &[]);
    let moved = world.init(":new", "2.331.0", &[]);
    let runner = world.init(":old", "2.331.0", &["--replace"]);
    let kept = read();
    let replaced = world.init(":new", "2.331.0", &["--replace"]);

    // then
    let codes = [&first, &again, &moved, &runner, &replaced].map(|o| o.status.code());
    assert_eq!(codes, [Some(0), Some(0), Some(73), Some(73), Some(0)]);
    assert!(said(&again).starts_with("unchanged"), "{}", said(&again));
    assert!(said(&moved).contains("Add --replace"), "{}", said(&moved));
    assert!(
        said(&runner).contains("needs an image with another digest"),
        "{}",
        said(&runner)
    );
    assert_eq!(kept, before);
    let manifest = Manifest::load(&world.out()).expect("a manifest");
    assert_eq!(manifest.source.digest.as_str(), two.digest());
    assert_eq!(manifest.revision, 1);
    assert_eq!(world.files(), 1);
}

#[test]
fn should_keep_the_pinned_launcher_when_the_image_is_replaced() {
    // given
    let (one, two) = (image(b"one"), image(b"two"));
    let images = tagged(tagged(Images::new(), "old", &one), "new", &two);
    let world = World::new(images);
    let first = world.init(":old", "2.330.0", &[]);
    let pin = "d".repeat(64);
    let written = std::fs::read_to_string(world.out()).expect("the file");
    let pinned = format!("{written}[launcher]\nsha256 = \"{pin}\"\n");
    std::fs::write(world.out(), pinned).expect("the pin");

    // when
    let again = world.init(":old", "2.330.0", &[]);
    let replaced = world.init(":new", "2.330.0", &["--replace"]);

    // then
    let codes = [&first, &again, &replaced].map(|o| o.status.code());
    assert_eq!(codes, [Some(0); 3], "{}{}", said(&again), said(&replaced));
    assert!(said(&again).starts_with("unchanged"), "{}", said(&again));
    for output in [&again, &replaced] {
        let text = said(output);
        assert!(text.contains(&format!("pinned to {pin}")), "{text}");
    }
    let manifest = Manifest::load(&world.out()).expect("a manifest");
    assert_eq!(manifest.source.digest.as_str(), two.digest());
    assert_eq!(manifest.launcher_sha256, Some(pin));
}

#[test]
fn should_say_which_lines_to_remove_when_the_pin_is_for_the_other_guest() {
    // given: a file for macOS guests that pins their launcher, and an image for Linux
    let (mac, linux) = (image(b"one"), TartImage::synthetic(b"two", GuestOs::Linux));
    let images = tagged(tagged(Images::new(), "mac", &mac), "linux", &linux);
    let world = World::new(images);
    let first = world.init(":mac", "2.330.0", &[]);
    let written = std::fs::read_to_string(world.out()).expect("the file");
    let lines = [
        "[launcher]".to_owned(),
        format!("sha256 = \"{}\"", "d".repeat(64)),
    ];
    let pinned = format!("{written}{}\n", lines.join("\n"));
    std::fs::write(world.out(), &pinned).expect("the pin");

    // when: the refusal, and what it says to do
    let refused = world.init(":linux", "2.330.0", &["--replace"]);
    let kept = std::fs::read_to_string(world.out()).expect("the file");
    let without: Vec<&str> = kept
        .lines()
        .filter(|line| !lines.iter().any(|said| said == line))
        .collect();
    std::fs::write(world.out(), without.join("\n")).expect("the lines removed");
    let again = world.init(":linux", "2.330.0", &["--replace"]);

    // then
    assert_eq!(first.status.code(), Some(0), "{}", said(&first));
    assert_eq!(refused.status.code(), Some(73), "{}", said(&refused));
    assert_eq!(kept, pinned);
    let text = said(&refused);
    for wanted in [
        "To keep it, name another file with --out.\nTo replace it, remove".to_owned(),
        format!("remove these two lines from {}:", world.out().display()),
        format!("  {}\n  {}\n", lines[0], lines[1]),
        "run this again with --replace".to_owned(),
        "for linux-arm64: libexec/mayfly/guest/launchers.toml".to_owned(),
    ] {
        assert!(text.contains(&wanted), "{wanted}: {text}");
    }
    assert_eq!(again.status.code(), Some(0), "{}", said(&again));
    let manifest = Manifest::load(&world.out()).expect("a manifest");
    assert_eq!(manifest.source.digest.as_str(), linux.digest());
    assert_eq!(manifest.launcher_sha256, None);
}

#[test]
fn should_write_nothing_and_say_why_when_the_registry_or_the_image_will_not_do() {
    // given
    let one = image(b"one");
    let sent_on = "https://localhost:9/{digest}?signature=secret";
    let index = br#"{"schemaVersion":2,"manifests":[]}"#;
    let digest = format!("@{}", one.digest());
    let lying = Images::new().serve_at(NAME, one.digest(), b"{}");
    let cases = [
        (Images::new(), ":latest", 78, "has no \"latest\" in"),
        (
            Images::new().serve_at(NAME, "latest", index),
            ":latest",
            78,
            "not an image of a Tart VM",
        ),
        (lying, digest.as_str(), 78, "its SHA-256 is another"),
        (
            tagged(Images::new(), "latest", &one).redirect_blobs(sent_on),
            ":latest",
            78,
            "which is not a public one, and mayfly sends nothing there",
        ),
    ];

    for (images, reference, code, why) in cases {
        let world = World::new(images);

        // when
        let output = world.init(reference, "2.330.0", &[]);

        // then
        let text = said(&output);
        assert_eq!(output.status.code(), Some(code), "{text}");
        assert!(text.contains(why), "{text}");
        assert!(!text.contains("signature"), "{text}");
        assert_eq!(world.files(), 0);
    }
}

#[test]
fn should_ask_nothing_of_the_registry_when_the_file_cannot_be_written() {
    // given
    let world = World::new(tagged(Images::new(), "latest", &image(b"one")));
    std::fs::write(world.out(), "notes of mine\n").expect("a file");
    // a group that may write it, as a umask of 002 leaves it, would be refused for that
    std::fs::set_permissions(world.out(), std::fs::Permissions::from_mode(0o644)).expect("chmod");

    // when
    let foreign = world.init(":latest", "2.330.0", &["--replace"]);
    std::fs::remove_dir_all(world.dir.path().join("out")).expect("the folder goes");
    std::fs::write(world.dir.path().join("out"), "").expect("a file in its place");
    let output = mayfly()
        .args(["image", "init", "--from", "localhost:9/a:x"])
        .args(["--runner", "2.330.0", "--runner-sha256", SHA256, "--out"])
        .arg(world.dir.path().join("out/mac.toml"))
        .output()
        .expect("run mayfly");

    // then
    let text = said(&foreign);
    assert_eq!(foreign.status.code(), Some(73), "{text}");
    assert!(text.contains("no valid image manifest"), "{text}");
    assert_eq!(output.status.code(), Some(73), "{}", said(&output));
    assert!(world.registry.served().is_empty());
}

#[test]
fn should_name_the_place_of_the_checksum_when_none_is_given() {
    // given
    let args = ["image", "init", "--from", "g.io/a:x", "--runner", "2.330.0"];

    // when
    let output = mayfly().args(args).output().expect("run mayfly");

    // then
    let text = said(&output);
    assert_eq!(output.status.code(), Some(64), "{text}");
    assert!(
        text.contains("https://github.com/actions/runner/releases/tag/v2.330.0"),
        "{text}"
    );
    assert!(text.contains("shasum -a 256 <file>"), "{text}");
}
