//! mayfly's image manifest through the public API (OPS-02, ADR 0091): golden valid and invalid
//! examples under `tests/fixtures/manifest/`, one invalid example per refusal, and the checks
//! `mayflyd` makes of each pool's manifest against its deployment.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use mayfly_composition::config::{Config, ConfigErrorKind, GuestOs};
use mayfly_composition::manifest::{Arch, Manifest, ManifestErrors, ManifestLoadError, resolve};
use mayfly_composition::trusted_file::{Fault, effective_uid};
use mayfly_control_domain::attempt::GuestOs as DomainOs;
use mayfly_control_domain::image::{ImageManifest, RunnerVersion};
use mayfly_domain::PoolName;

fn fixtures(family: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/manifest")
        .join(family)
}

fn read(family: &str, name: &str) -> String {
    fs::read_to_string(fixtures(family).join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn names(family: &str, extension: &str) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(fixtures(family))
        .unwrap_or_else(|e| panic!("{e}"))
        .map(|entry| {
            entry
                .unwrap_or_else(|e| panic!("{e}"))
                .file_name()
                .into_string()
                .unwrap_or_else(|n| panic!("{n:?}"))
        })
        .filter(|name| name.ends_with(extension))
        .collect();
    found.sort();
    found
}

fn macos() -> Manifest {
    Manifest::parse(&read("valid", "macos.toml")).unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn should_accept_the_input_when_a_fixture_is_valid() {
    // given
    let valid = names("valid", ".toml");

    // when
    let results: Vec<_> = valid
        .iter()
        .map(|name| (name, Manifest::parse(&read("valid", name))))
        .collect();

    // then
    assert!(valid.len() >= 2);
    for (name, result) in results {
        assert!(result.is_ok(), "{name}: {:?}", result.err());
    }
}

#[test]
fn should_read_every_field_when_the_macos_fixture_is_parsed() {
    // given
    let text = read("valid", "macos.toml");

    // when
    let manifest = Manifest::parse(&text).unwrap_or_else(|e| panic!("{e}"));

    // then
    assert_eq!(manifest.os, GuestOs::Macos);
    assert_eq!(manifest.arch, Arch::Arm64);
    assert_eq!(manifest.source.repository, "ghcr.io/acme/runner-macos");
    assert_eq!(
        manifest.source.digest.as_str(),
        format!("sha256:{}", "a".repeat(64))
    );
    assert_eq!(manifest.runner.sha256, "c".repeat(64));
    assert_eq!(manifest.launcher_sha256, Some("d".repeat(64)));
    assert_eq!(
        manifest.recorded(),
        ImageManifest {
            os: DomainOs::Macos,
            runner_version: RunnerVersion::new(2, 330, 0),
            revision: 1,
        }
    );
    assert_eq!(
        manifest.summary(),
        format!(
            "ghcr.io/acme/runner-macos@sha256:{} os=macos arch=arm64 runner=2.330.0 revision=1",
            "a".repeat(64)
        )
    );
}

#[test]
fn should_refuse_the_input_when_a_fixture_is_invalid() {
    // given
    let invalid = names("invalid", ".toml");

    // when
    let reports: Vec<_> = invalid
        .iter()
        .map(|name| {
            let report = Manifest::parse(&read("invalid", name))
                .err()
                .unwrap_or_else(|| panic!("{name} was accepted"))
                .to_string();
            (name, report)
        })
        .collect();

    // then
    assert!(invalid.len() >= 10);
    for (name, report) in reports {
        let golden = read("invalid", &name.replace(".toml", ".errors.txt"));
        assert_eq!(report, golden.trim_end_matches('\n'), "{name}");
    }
}

#[test]
fn should_pair_every_invalid_fixture_with_its_golden_report_when_the_directory_is_listed() {
    // given
    let inputs = names("invalid", ".toml");
    let goldens = names("invalid", ".errors.txt");

    // when
    let expected: Vec<String> = inputs
        .iter()
        .map(|name| name.replace(".toml", ".errors.txt"))
        .collect();

    // then
    assert_eq!(goldens, expected);
}

#[test]
fn should_refuse_a_tag_when_the_source_names_one_with_or_without_a_digest() {
    // given
    let cases = ["tag_only.toml", "tag_and_digest.toml", "no_digest.toml"];
    for fixture in cases {
        // when
        let ManifestErrors(errors) = Manifest::parse(&read("invalid", fixture))
            .err()
            .unwrap_or_else(|| panic!("{fixture} was accepted"));

        // then
        assert_eq!(errors.len(), 1, "{fixture}");
        assert_eq!(errors[0].field, "source", "{fixture}");
        assert_eq!(errors[0].kind, ConfigErrorKind::Invalid, "{fixture}");
    }
}

#[test]
fn should_refuse_the_image_when_it_has_no_guest_agent() {
    // given
    let text = read("invalid", "guest_agent_missing.toml");

    // when
    let ManifestErrors(errors) = Manifest::parse(&text)
        .err()
        .unwrap_or_else(|| panic!("accepted"));

    // then
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].field, "capabilities.guest_agent");
    assert!(errors[0].problem.contains("ADR 0038"), "{}", errors[0]);
}

/// A configuration of `pools` (name, guest OS, manifest path) with `[images]` naming
/// `repository` and `runners`.
fn config(repository: &str, runners: &str, pools: &[(&str, &str, &str)]) -> Config {
    let mut text = format!(
        "schema_version = 1\n[github]\norganisation = \"example-org\"\napp_client_id = \"Iv1.0\"\n\
         installation_id = 1\nprivate_key = \"env:KEY\"\n[images]\nrepository = \"{repository}\"\n\
         {runners}\n"
    );
    for (name, os, path) in pools {
        text.push_str(&format!(
            "[[pools]]\nallowed_repositories = [\"example-org/app\"]\nname = \"{name}\"\ntier = \"trusted\"\nimage_manifest = \"{path}\"\n\
             guest_os = \"{os}\"\ncpu = 2\nmemory_mib = 4096\nmax_running = 1\n"
        ));
    }
    Config::parse(&text).unwrap_or_else(|e| panic!("{e}"))
}

/// A reader over `files`, by path: what `resolve` reads instead of the file system.
fn files(
    files: BTreeMap<&'static str, Manifest>,
) -> impl Fn(&Path) -> Result<Manifest, ManifestLoadError> {
    move |path: &Path| {
        path.to_str()
            .and_then(|p| files.get(p).cloned())
            .ok_or_else(|| ManifestLoadError::Read {
                path: path.to_path_buf(),
                source: std::io::Error::from(std::io::ErrorKind::NotFound),
            })
    }
}

#[test]
fn should_add_each_manifest_runner_pin_when_the_configuration_pins_none() {
    // given
    let config = config(
        "ghcr.io/acme/runner-macos",
        "",
        &[
            ("mac", "macos", "/m/mac.toml"),
            ("mac2", "macos", "/m/mac.toml"),
        ],
    );
    let images = config.images.clone().unwrap_or_else(|| panic!("[images]"));

    // when
    let resolved = resolve(
        &config.pools,
        &images,
        files(BTreeMap::from([("/m/mac.toml", macos())])),
    )
    .unwrap_or_else(|e| panic!("{e:?}"));

    // then
    let pool = |name: &str| PoolName::new(name).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(resolved.manifests.get(&pool("mac")), Some(&macos()));
    assert_eq!(resolved.manifests.get(&pool("mac2")), Some(&macos()));
    assert_eq!(
        resolved.runners,
        BTreeMap::from([(
            "2.330.0".to_owned(),
            BTreeMap::from([("osx-arm64".to_owned(), "c".repeat(64))])
        )])
    );
}

#[test]
fn should_name_each_mismatch_when_a_manifest_disagrees_with_the_deployment() {
    // given: pool 0 reads another repository's image, pool 1 a macOS image as Linux with a
    // runner pin other than [images.runners], pool 2 that pin again, pool 3 a good manifest, and
    // pool 4's manifest is missing
    let config = config(
        "ghcr.io/acme/runner-macos",
        &format!("[images.runners]\n\"2.330.0\" = \"{}\"", "f".repeat(64)),
        &[
            ("other", "macos", "/m/other.toml"),
            ("lin", "linux", "/m/mac.toml"),
            ("pin", "macos", "/m/mac.toml"),
            ("good", "macos", "/m/good.toml"),
            ("gone", "macos", "/m/gone.toml"),
        ],
    );
    let images = config.images.clone().unwrap_or_else(|| panic!("[images]"));
    let mut other = macos();
    other.source.repository = "ghcr.io/acme/elsewhere".to_owned();
    other.runner.sha256 = "f".repeat(64);
    let mut good = other.clone();
    good.source.repository = "ghcr.io/acme/runner-macos".to_owned();
    let read = files(BTreeMap::from([
        ("/m/other.toml", other),
        ("/m/mac.toml", macos()),
        ("/m/good.toml", good),
    ]));

    // when
    let errors = resolve(&config.pools, &images, read)
        .err()
        .unwrap_or_else(|| panic!("accepted"));

    // then
    let found: Vec<(&str, ConfigErrorKind)> =
        errors.iter().map(|e| (e.field.as_str(), e.kind)).collect();
    let invalid = ConfigErrorKind::Invalid;
    assert_eq!(
        found,
        [
            ("pools[0].image_manifest", invalid),
            ("pools[1].image_manifest", invalid),
            ("pools[1].image_manifest", invalid),
            ("pools[2].image_manifest", invalid),
            // a manifest that is not there may appear: a restart can mend it (ADR 0095)
            ("pools[4].image_manifest", ConfigErrorKind::Unreadable),
        ],
        "{errors:#?}"
    );
    assert!(
        errors[0].problem.contains("[images] repository"),
        "{}",
        errors[0]
    );
    assert!(errors[1].problem.contains("guest_os"), "{}", errors[1]);
    assert!(errors[2].problem.contains("osx-arm64"), "{}", errors[2]);
    assert!(errors[3].problem.contains("osx-arm64"), "{}", errors[3]);
    assert!(
        errors[4].problem.contains("cannot be read"),
        "{}",
        errors[4]
    );
}

#[test]
fn should_refuse_a_second_manifest_when_two_pools_describe_one_digest_otherwise() {
    // given
    let config = config(
        "ghcr.io/acme/runner-macos",
        "",
        &[
            ("mac", "macos", "/m/mac.toml"),
            ("twin", "macos", "/m/twin.toml"),
        ],
    );
    let images = config.images.clone().unwrap_or_else(|| panic!("[images]"));
    let mut twin = macos();
    twin.revision = 9;
    let read = files(BTreeMap::from([
        ("/m/mac.toml", macos()),
        ("/m/twin.toml", twin),
    ]));

    // when
    let errors = resolve(&config.pools, &images, read)
        .err()
        .unwrap_or_else(|| panic!("accepted"));

    // then
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].field, "pools[1].image_manifest");
    assert!(errors[0].problem.contains("pools[0]"), "{}", errors[0]);
}

#[test]
fn should_name_the_manifest_field_under_its_pool_when_a_manifest_is_invalid() {
    // given
    let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = dir.path().join("tag.toml");
    fs::write(&path, read("invalid", "tag_only.toml")).unwrap_or_else(|e| panic!("{e}"));
    let config = config(
        "ghcr.io/acme/runner-macos",
        "",
        &[("mac", "macos", &path.display().to_string())],
    );
    let images = config.images.clone().unwrap_or_else(|| panic!("[images]"));

    // when
    let errors = resolve(&config.pools, &images, Manifest::load)
        .err()
        .unwrap_or_else(|| panic!("accepted"));

    // then
    assert_eq!(errors.len(), 1, "{errors:#?}");
    assert_eq!(errors[0].field, "pools[0].image_manifest (source)");
    assert!(errors[0].problem.contains("tag-only"), "{}", errors[0]);
}

/// A valid manifest in `dir`, its mode set whatever the umask.
fn manifest_file(dir: &Path, name: &str, mode: u32) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, read("valid", "macos.toml")).unwrap_or_else(|e| panic!("{e}"));
    chmod(&path, mode);
    path
}

/// Makes the file at `path`, just written here, a third user's for the returned mayfly user, and
/// returns its owner too. Only root can give a file away; anyone else asks as a user that does
/// not own it, so the same refusal is reached whoever runs the test.
fn foreign_to(path: &Path) -> (u32, u32) {
    let me = effective_uid();
    if me == 0 {
        std::os::unix::fs::chown(path, Some(65534), None).unwrap_or_else(|e| panic!("{e}"));
        (65534, 0)
    } else {
        (me, me + 1)
    }
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn should_refuse_the_manifest_when_group_or_others_can_write_it() {
    // given: each way group or others may write, the group's and others' bits alone and both
    let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
    let modes = [0o620, 0o602, 0o664, 0o646, 0o666];

    for mode in modes {
        let path = manifest_file(dir.path(), "mac.toml", mode);

        // when
        let refused = Manifest::load_trusted(&path, effective_uid());

        // then: refused for the configuration's exit code, the file and the mending `chmod` named
        let Err(error @ ManifestLoadError::Refused { .. }) = refused else {
            panic!("{mode:o}: {refused:?}");
        };
        assert_eq!(error.exit_code(), 78);
        assert_eq!(
            error.to_string(),
            format!(
                "{path} is writable by group or others (mode 0{mode:o}): whoever can write it \
                 chooses the runner; run `chmod go-w '{path}'`",
                path = path.display()
            )
        );
    }
}

#[test]
fn should_refuse_the_manifest_when_a_third_user_owns_it() {
    // given: a private manifest of a user that is neither root nor mayfly's
    let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = manifest_file(dir.path(), "mac.toml", 0o600);
    let (owner, mayfly) = foreign_to(&path);

    // when
    let refused = Manifest::load_trusted(&path, mayfly);

    // then
    assert_eq!(
        refused.map(|_| ()).map_err(|e| e.to_string()),
        Err(format!(
            "{path} is owned by uid {owner}, neither root nor uid {mayfly}, the user mayfly runs \
             as: its owner can change it, and whoever can write it chooses the runner; run `sudo \
             chown {mayfly} '{path}'`",
            path = path.display()
        ))
    );
}

#[test]
fn should_read_the_manifest_when_only_its_owner_can_write_it() {
    // given
    let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
    let modes = [0o644, 0o600, 0o400, 0o755];

    for mode in modes {
        let path = manifest_file(dir.path(), &format!("{mode:o}.toml"), mode);

        // when
        let loaded = Manifest::load_trusted(&path, effective_uid());

        // then
        assert_eq!(loaded.ok(), Some(macos()), "{mode:o}");
    }
}

#[test]
fn should_report_the_read_failure_when_the_manifest_cannot_be_read() {
    // given: no file at all, and a directory no one else may write, which opens but does not
    // read
    let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
    let missing = dir.path().join("missing.toml");
    let directory = dir.path().join("directory.toml");
    fs::create_dir(&directory).unwrap_or_else(|e| panic!("{e}"));
    chmod(&directory, 0o755);

    for path in [missing, directory] {
        // when
        let refused = Manifest::load_trusted(&path, effective_uid());

        // then
        assert!(
            matches!(&refused, Err(ManifestLoadError::Read { path: named, .. }) if *named == path),
            "{refused:?}"
        );
    }
}

#[test]
fn should_judge_the_target_when_the_manifest_is_a_symlink() {
    // given: a link to a private file and a link to a group-writable one
    let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
    let private = manifest_file(dir.path(), "private.toml", 0o600);
    let shared = manifest_file(dir.path(), "shared.toml", 0o664);
    let (to_private, to_shared) = (dir.path().join("a.toml"), dir.path().join("b.toml"));
    std::os::unix::fs::symlink(&private, &to_private).unwrap_or_else(|e| panic!("{e}"));
    std::os::unix::fs::symlink(&shared, &to_shared).unwrap_or_else(|e| panic!("{e}"));

    // when
    let (accepted, refused) = (
        Manifest::load_trusted(&to_private, effective_uid()),
        Manifest::load_trusted(&to_shared, effective_uid()),
    );

    // then
    assert!(accepted.is_ok(), "{accepted:?}");
    assert!(
        matches!(&refused, Err(ManifestLoadError::Refused { path, fault: Fault::Writable { mode: 0o664, .. } }) if *path == to_shared),
        "{refused:?}"
    );
}

#[test]
fn should_quote_the_path_in_the_chmod_when_it_holds_a_space_and_a_quote() {
    // given: macOS keeps the default places under `Application Support`
    let dir = mayfly_testkit_shared::world::private_tempdir().unwrap_or_else(|e| panic!("{e}"));
    let path = manifest_file(dir.path(), "Bo's images.toml", 0o664);

    // when
    let refused = Manifest::load_trusted(&path, effective_uid()).map(|_| ());

    // then
    let text = refused.map_or_else(|e| e.to_string(), |()| String::new());
    let quoted = format!(
        "run `chmod go-w '{}/Bo'\\''s images.toml'`",
        dir.path().display()
    );
    assert!(text.ends_with(&quoted), "{text}");
}
