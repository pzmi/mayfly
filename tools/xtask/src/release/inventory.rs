//! What is linked into the shipped binaries: the CycloneDX SBOM and the third-party notices,
//! read from `cargo` for one target, so neither needs another tool in the release path. The
//! linked set is what `cargo tree` resolves for `mayfly-cli` alone and for `mayfly-launcher` on each
//! guest's target, proc macros left out, since
//! the workspace-wide resolution of `cargo metadata` turns on features, and so crates, that only
//! other members ask for. `release-check` also compares the set with what its build compiled for
//! the target ([`check_compiled`]). The crates that only build it (build dependencies, proc
//! macros and theirs) are listed with CycloneDX scope `excluded`.
//!
//! The C libraries two crates compile in (SQLite in `libsqlite3-sys`, AWS-LC in `aws-lc-sys`)
//! appear as those crates, not as components of their own. The C library of the launcher for Linux
//! guests (musl) comes with the toolchain and no crate, so it is one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, PackageId};
use serde_json::{Value, json};

use super::version;
use crate::{guest_launcher, repo};

/// The package whose binaries a release ships.
const SHIPPED: &str = "mayfly-cli";
/// The notice of the C library in the launcher for Linux guests, which every archive holds: the
/// toolchain brings the library and leaves it out of its own notices. [`check_musl`] keeps it on the
/// version the toolchain has.
const MUSL: &str = include_str!("musl-notice.txt");

/// One package of the release build.
#[derive(Debug, Clone)]
pub struct Linked {
    /// Cargo's package id.
    pub id: String,
    /// Used to build the binaries, not linked into them.
    pub excluded: bool,
    pub name: String,
    pub version: String,
    /// The SPDX expression of its manifest.
    pub license: Option<String>,
    /// Its source directory.
    pub dir: PathBuf,
    /// A member of this workspace, not third party.
    pub ours: bool,
    /// The linked packages it depends on, as `purl`s.
    pub depends_on: BTreeSet<String>,
}

impl Linked {
    fn purl(&self) -> String {
        format!("pkg:cargo/{}@{}", self.name, self.version)
    }
}

/// The version [`MUSL`] is the notice of.
fn musl_version() -> Result<&'static str, String> {
    MUSL.strip_prefix("musl libc ")
        .and_then(|rest| rest.split(',').next())
        .ok_or_else(|| "musl-notice.txt names no version".to_owned())
}

/// Refuses a C library (`libc.a`) of another version than [`MUSL`] is the notice of, so that a new
/// toolchain asks for the new notice. Pinned by
/// `tests::should_refuse_the_c_library_when_the_notice_is_of_another_version`.
pub fn check_musl(library: &[u8]) -> Result<(), String> {
    let version = musl_version()?;
    let text = [b"\0", version.as_bytes(), b"\0"].concat();
    if library.windows(text.len()).any(|w| w == text) {
        Ok(())
    } else {
        Err(format!(
            "the toolchain's musl is not {version}: put its COPYRIGHT and version into \
             tools/xtask/src/release/musl-notice.txt"
        ))
    }
}

/// A package's name and version.
type Named = (String, String);

/// The packages `cargo tree` resolves for `package` alone over `edges`.
fn tree(root: &Path, package: &str, target: &str, edges: &str) -> Result<BTreeSet<Named>, String> {
    let out = Command::new("cargo")
        .args(["tree", "--locked", "--package", package, "--target", target])
        .args(["--edges", edges, "--prefix", "none", "--format", "{p}"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("cannot run cargo tree: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo tree: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(named(&String::from_utf8_lossy(&out.stdout)))
}

/// Reads `name vX.Y.Z …` lines.
fn named(lines: &str) -> BTreeSet<Named> {
    lines
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let name = words.next()?;
            let version = words.next()?.strip_prefix('v')?;
            Some((name.to_owned(), version.to_owned()))
        })
        .collect()
}

/// The packages of `target`'s release build, sorted by name then version: the linked ones,
/// [`SHIPPED`] and the launcher for the guests included, and the build-time ones, marked excluded.
pub fn linked(root: &Path, target: &str) -> Result<Vec<Linked>, String> {
    let mut all = linked_into(root, SHIPPED, target)?;
    for guest in guest_launcher::guests(target) {
        merge(
            &mut all,
            linked_into(root, guest_launcher::PACKAGE, guest.target)?,
        );
    }
    Ok(all)
}

/// Adds `more` to `all`: a package both have is linked when it is in either, and depends on what it
/// does in both. Pinned by `tests::should_list_a_package_once_when_two_programs_link_it`.
fn merge(all: &mut Vec<Linked>, more: Vec<Linked>) {
    for package in more {
        match all.iter_mut().find(|p| p.id == package.id) {
            Some(there) => {
                there.excluded &= package.excluded;
                there.depends_on.extend(package.depends_on);
            }
            None => all.push(package),
        }
    }
    all.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
}

/// The packages of the build of `package` for `target`.
fn linked_into(root: &Path, package: &str, target: &str) -> Result<Vec<Linked>, String> {
    let metadata = MetadataCommand::new()
        .manifest_path(root.join("Cargo.toml"))
        .other_options(vec![
            "--locked".to_owned(),
            "--filter-platform".to_owned(),
            target.to_owned(),
        ])
        .exec()
        .map_err(|e| format!("cargo metadata: {e}"))?;
    let shipped = tree(root, package, target, "normal,no-proc-macro")?;
    let built = tree(root, package, target, "normal,build")?;
    closure(&metadata, &shipped, &built)
}

fn closure(
    metadata: &Metadata,
    shipped: &BTreeSet<Named>,
    built: &BTreeSet<Named>,
) -> Result<Vec<Linked>, String> {
    let packages: BTreeMap<&PackageId, &cargo_metadata::Package> =
        metadata.packages.iter().map(|p| (&p.id, p)).collect();
    let by_name: BTreeMap<Named, &cargo_metadata::Package> = metadata
        .packages
        .iter()
        .map(|p| ((p.name.to_string(), p.version.to_string()), p))
        .collect();
    let nodes: BTreeMap<&PackageId, &cargo_metadata::Node> = metadata
        .resolve
        .as_ref()
        .ok_or("cargo metadata resolved nothing")?
        .nodes
        .iter()
        .map(|n| (&n.id, n))
        .collect();
    let members: BTreeSet<&PackageId> = metadata.workspace_members.iter().collect();
    let purl = |p: &cargo_metadata::Package| format!("pkg:cargo/{}@{}", p.name, p.version);
    let linked_deps = |id: &PackageId| -> BTreeSet<String> {
        nodes
            .get(id)
            .into_iter()
            .flat_map(|node| &node.deps)
            .filter(|d| d.dep_kinds.iter().any(|k| k.kind == DependencyKind::Normal))
            .filter_map(|d| packages.get(&d.pkg))
            .filter(|p| shipped.contains(&(p.name.to_string(), p.version.to_string())))
            .map(|p| purl(p))
            .collect()
    };
    let mut out = Vec::new();
    for key in shipped.union(built) {
        let package = by_name
            .get(key)
            .ok_or_else(|| format!("cargo metadata names no package {} {}", key.0, key.1))?;
        let excluded = !shipped.contains(key);
        out.push(Linked {
            id: package.id.repr.clone(),
            excluded,
            name: key.0.clone(),
            version: key.1.clone(),
            license: package.license.clone(),
            dir: package
                .manifest_path
                .parent()
                .map_or_else(PathBuf::new, |p| p.as_std_path().to_path_buf()),
            ours: members.contains(&package.id),
            depends_on: if excluded {
                BTreeSet::new()
            } else {
                linked_deps(&package.id)
            },
        });
    }
    Ok(out)
}

/// Refuses when what the release build compiled for its target is not the linked set.
pub fn check_compiled(packages: &[Linked], compiled: &BTreeSet<String>) -> Result<(), String> {
    let listed: BTreeSet<&str> = packages
        .iter()
        .filter(|p| !p.excluded)
        .map(|p| p.id.as_str())
        .collect();
    let compiled: BTreeSet<&str> = compiled.iter().map(String::as_str).collect();
    if listed == compiled {
        return Ok(());
    }
    Err(format!(
        "the SBOM's linked set is not what the build compiled: only compiled {:?}, only listed {:?}",
        compiled.difference(&listed).collect::<Vec<_>>(),
        listed.difference(&compiled).collect::<Vec<_>>()
    ))
}

/// The checksums `Cargo.lock` records for registry packages, by `purl`.
fn locked_checksums(lock: &str) -> Result<BTreeMap<String, String>, String> {
    let lock: toml::Table = toml::from_str(lock).map_err(|e| format!("Cargo.lock: {e}"))?;
    let text =
        |p: &toml::Value, key: &str| p.get(key).and_then(toml::Value::as_str).map(str::to_owned);
    Ok(lock
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let purl = format!("pkg:cargo/{}@{}", text(p, "name")?, text(p, "version")?);
            Some((purl, text(p, "checksum")?))
        })
        .collect())
}

/// A CycloneDX 1.5 document. It carries no random serial number and the commit's time, not the
/// clock's, so the same commit gives the same bytes.
pub fn document(
    packages: &[Linked],
    checksums: &BTreeMap<String, String>,
    version: &str,
    target: &str,
    timestamp: &str,
) -> Result<Value, String> {
    let application = format!("pkg:cargo/mayfly@{version}");
    let components: Vec<Value> = packages
        .iter()
        .map(|p| {
            let purl = p.purl();
            let mut component = json!({
                "type": "library",
                "bom-ref": purl,
                "name": p.name,
                "version": p.version,
                "purl": purl,
            });
            if p.excluded {
                component["scope"] = json!("excluded");
            }
            if let Some(license) = &p.license {
                component["licenses"] = json!([{ "expression": license.replace('/', " OR ") }]);
            }
            if let Some(checksum) = checksums.get(&purl) {
                component["hashes"] = json!([{ "alg": "SHA-256", "content": checksum }]);
            }
            component
        })
        .collect();
    let mut components = components;
    let mut dependencies = vec![json!({
        "ref": application,
        "dependsOn": packages
            .iter()
            .filter(|p| [SHIPPED, guest_launcher::PACKAGE].contains(&p.name.as_str()))
            .map(Linked::purl)
            .collect::<Vec<_>>(),
    })];
    dependencies.extend(
        packages
            .iter()
            .filter(|p| !p.excluded)
            .map(|p| json!({ "ref": p.purl(), "dependsOn": p.depends_on })),
    );
    let launcher = guest_launcher::PACKAGE;
    if let Some(at) = packages.iter().position(|p| p.name == launcher) {
        let version = musl_version()?;
        let purl = format!("pkg:generic/musl@{version}");
        components.push(json!({
            "type": "library",
            "bom-ref": purl,
            "name": "musl",
            "version": version,
            "purl": purl,
            "licenses": [{ "expression": "MIT" }],
        }));
        let mut of_launcher = packages[at].depends_on.clone();
        of_launcher.insert(purl.clone());
        let launcher = packages[at].purl();
        for edge in dependencies.iter_mut().filter(|d| d["ref"] == launcher) {
            edge["dependsOn"] = json!(of_launcher);
        }
        dependencies.push(json!({ "ref": purl, "dependsOn": [] }));
    }
    Ok(json!({
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {
            "timestamp": timestamp,
            "component": {
                "type": "application",
                "bom-ref": application,
                "name": "mayfly",
                "version": version,
                "purl": application,
                "licenses": [{ "expression": "MIT OR Apache-2.0" }],
                "properties": [{ "name": "mayfly:target", "value": target }],
            },
        },
        "components": components,
        "dependencies": dependencies,
    }))
}

/// The commit's own time, strict ISO 8601.
fn commit_time(root: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "-1", "--format=%cI"])
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    let time = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if out.status.success() && !time.is_empty() {
        Ok(time)
    } else {
        Err("git cannot say when HEAD was committed".into())
    }
}

/// The SBOM of `target`'s binaries as text.
pub fn render_sbom(
    root: &Path,
    packages: &[Linked],
    target: &str,
    version: &str,
) -> Result<String, String> {
    let lock =
        std::fs::read_to_string(root.join("Cargo.lock")).map_err(|e| format!("Cargo.lock: {e}"))?;
    let document = document(
        packages,
        &locked_checksums(&lock)?,
        version,
        target,
        &commit_time(root)?,
    )?;
    serde_json::to_string_pretty(&document)
        .map(|text| text + "\n")
        .map_err(|e| e.to_string())
}

/// `cargo xtask sbom`.
pub fn sbom(target: &str, out: &Path) -> Result<(), String> {
    let root = repo::root();
    let text = render_sbom(&root, &linked(&root, target)?, target, &version()?)?;
    std::fs::write(out, text).map_err(|e| format!("{}: {e}", out.display()))
}

/// Whether a file of a package is one of its licence or notice texts.
fn is_licence_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let named = [
        "license",
        "licence",
        "copying",
        "copyright",
        "notice",
        "unlicense",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix));
    let source = Path::new(&name).extension().is_some_and(|e| {
        [
            "rs", "c", "h", "cc", "py", "go", "sh", "pl", "json", "toml", "cmake",
        ]
        .iter()
        .any(|code| e == *code)
    });
    named && !source
}

/// Every licence text below `dir`, nested ones included (a vendored C library keeps its own),
/// sorted by path.
fn licence_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let listing = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in listing {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if kind.is_dir() {
            licence_files(&path, out)?;
        } else if kind.is_file() && is_licence_file(&entry.file_name().to_string_lossy()) {
            out.push(path);
        }
    }
    out.sort();
    Ok(())
}

/// The notices file: each third-party package with the licence texts it publishes. A package
/// that publishes none fails the release, so a licence is never silently left out.
pub fn notices(packages: &[Linked], target: &str) -> Result<String, String> {
    let mut out = format!(
        "Third-party software linked into the mayfly binaries for {target}, and into the program\n\
         they put into a guest (libexec/mayfly/guest).\n\
         The Rust standard library is linked too (MIT OR Apache-2.0); the licences of what it\n\
         holds are in THIRD-PARTY-NOTICES-std.html beside this file.\n"
    );
    for package in packages.iter().filter(|p| !p.ours && !p.excluded) {
        let mut files = Vec::new();
        licence_files(&package.dir, &mut files)?;
        if files.is_empty() {
            return Err(format!(
                "{} {} publishes no licence file: add its text to the notices before releasing",
                package.name, package.version
            ));
        }
        out.push_str(&format!(
            "\n================\n{} {} ({})\n",
            package.name,
            package.version,
            package.license.as_deref().unwrap_or("see the texts below")
        ));
        for file in files {
            let text = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            let name = file.strip_prefix(&package.dir).unwrap_or(&file);
            out.push_str(&format!(
                "---- {} ----\n{}\n",
                name.display(),
                String::from_utf8_lossy(&text).trim_end()
            ));
        }
    }
    out.push_str(&format!("\n================\n{MUSL}"));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(name: &str, dir: &Path, ours: bool) -> Linked {
        Linked {
            id: name.into(),
            excluded: false,
            name: name.into(),
            version: "1.2.3".into(),
            license: Some("MIT/Apache-2.0".into()),
            dir: dir.to_path_buf(),
            ours,
            depends_on: BTreeSet::new(),
        }
    }

    #[test]
    fn should_list_what_the_binaries_link_when_the_workspace_is_read() {
        // given
        let root = repo::root();

        // when
        let linux = linked(&root, super::super::LINUX).expect("linux closure");
        let mac = linked(&root, super::super::MACOS).expect("macos closure");

        // then
        let names = |set: &[Linked]| {
            set.iter()
                .filter(|p| !p.excluded)
                .map(|p| p.name.clone())
                .collect::<BTreeSet<_>>()
        };
        let (linux, mac) = (names(&linux), names(&mac));
        for name in [
            SHIPPED,
            "mayfly-launcher",
            "mayfly-composition",
            "libsqlite3-sys",
            "aws-lc-sys",
        ] {
            assert!(linux.contains(name) && mac.contains(name), "{name}");
        }
        assert!(mac.contains("security-framework") && !linux.contains("security-framework"));
        for name in [
            "mayfly-testkit",
            "mayfly-fake-tart",
            "serde_derive",
            "cc",
            "xtask",
        ] {
            assert!(!linux.contains(name), "{name} is not linked");
        }
        // other members' features turn `ring` on in a workspace-wide resolution
        assert!(!linux.contains("ring") && !mac.contains("ring"));
    }

    #[test]
    fn should_refuse_the_c_library_when_the_notice_is_of_another_version() {
        // given
        let (own, other) = (b"x\x001.2.5\0y", b"x\x001.2.6\0y");

        // when
        let verdicts = [check_musl(own), check_musl(other)];

        // then
        assert!(verdicts[0].is_ok() && verdicts[1].is_err(), "{verdicts:?}");
    }

    #[test]
    fn should_list_a_package_once_when_two_programs_link_it() {
        // given: one that only builds the first program and is linked into the second
        let one = |name: &str, excluded, depends_on: &str| Linked {
            excluded,
            depends_on: BTreeSet::from([depends_on.to_owned()]),
            ..package(name, Path::new("/x"), false)
        };
        let mut all = vec![one("b", true, "c")];

        // when
        merge(&mut all, vec![one("b", false, "d"), one("a", false, "b")]);

        // then
        let seen: Vec<_> = all
            .iter()
            .map(|p| (p.name.as_str(), p.excluded, p.depends_on.len()))
            .collect();
        assert_eq!(seen, [("a", false, 1), ("b", false, 2)]);
    }

    #[test]
    fn should_publish_a_notice_for_every_third_party_package_when_the_workspace_is_read() {
        // given
        let root = repo::root();

        // when
        let texts = [super::super::LINUX, super::super::MACOS]
            .map(|t| notices(&linked(&root, t).expect("closure"), t).expect("notices"));

        // then
        for text in texts {
            assert!(text.contains("\naws-lc-sys "), "aws-lc is named");
            assert!(text.contains("\nmusl libc "), "the guest's C library");
            assert!(
                text.contains("---- aws-lc/LICENSE ----"),
                "its nested licence"
            );
            assert!(
                !text.contains("\nmayfly-"),
                "our crates are not third party"
            );
        }
    }

    #[test]
    fn should_list_build_time_crates_as_excluded_when_the_workspace_is_read() {
        // given
        let root = repo::root();

        // when
        let packages = linked(&root, super::super::LINUX).expect("closure");

        // then
        let excluded = |name: &str| packages.iter().find(|p| p.name == name).map(|p| p.excluded);
        assert_eq!(excluded("serde_derive"), Some(true));
        assert_eq!(excluded("cc"), Some(true));
        assert_eq!(excluded("serde"), Some(false));
        let bom = document(&packages, &BTreeMap::new(), "0.1.0", "t", "now").expect("bom");
        let scope = |name: &str| {
            bom["components"]
                .as_array()
                .and_then(|all| all.iter().find(|c| c["name"] == name))
                .map(|c| c["scope"].clone())
        };
        assert_eq!(scope("cc"), Some(json!("excluded")));
        assert_eq!(scope("serde"), Some(Value::Null));
        let text = notices(&packages, "t").expect("notices");
        assert!(
            !text.contains("\nserde_derive "),
            "not linked, so no notice"
        );
    }

    #[test]
    fn should_refuse_the_release_when_the_build_compiled_another_set_than_listed() {
        // given
        let mut tool = package("tool", Path::new("/nowhere"), false);
        tool.excluded = true;
        let packages = [package("dep", Path::new("/nowhere"), false), tool];
        let set = |ids: &[&str]| ids.iter().map(|i| (*i).to_owned()).collect::<BTreeSet<_>>();

        // when
        let same = check_compiled(&packages, &set(&["dep"]));
        let more = check_compiled(&packages, &set(&["dep", "ring"]));
        let less = check_compiled(&packages, &set(&[]));

        // then
        assert_eq!(same, Ok(()));
        assert!(more.is_err_and(|e| e.contains("ring")));
        assert!(less.is_err());
    }

    #[test]
    fn should_describe_each_linked_package_when_the_sbom_is_built() {
        // given
        let dir = Path::new("/nowhere");
        let mut cli = package(SHIPPED, dir, true);
        cli.depends_on.insert("pkg:cargo/dep@1.2.3".into());
        let packages = [cli, package("dep", dir, false)];
        let checksums = locked_checksums(
            "[[package]]\nname = \"dep\"\nversion = \"1.2.3\"\nchecksum = \"abc\"\n",
        )
        .expect("lock");

        // when
        let bom = document(
            &packages,
            &checksums,
            "0.1.0",
            "t",
            "2026-01-01T00:00:00+00:00",
        )
        .expect("bom");

        // then
        assert_eq!(bom["bomFormat"], "CycloneDX");
        assert_eq!(bom["specVersion"], "1.5");
        assert_eq!(bom["metadata"]["component"]["version"], "0.1.0");
        assert_eq!(bom["components"][1]["purl"], "pkg:cargo/dep@1.2.3");
        assert_eq!(bom["components"][1]["hashes"][0]["content"], "abc");
        assert_eq!(
            bom["components"][1]["licenses"][0]["expression"],
            "MIT OR Apache-2.0"
        );
        assert_eq!(
            bom["dependencies"][0]["dependsOn"][0],
            "pkg:cargo/mayfly-cli@1.2.3"
        );
        assert_eq!(
            bom["dependencies"][1]["dependsOn"][0],
            "pkg:cargo/dep@1.2.3"
        );
    }

    #[test]
    fn should_name_the_guests_c_library_when_the_launcher_is_shipped() {
        // given
        let dir = Path::new("/nowhere");
        let launcher = package(guest_launcher::PACKAGE, dir, true);

        // when
        let bom = document(&[launcher], &BTreeMap::new(), "0.1.0", "t", "now").expect("bom");

        // then
        let musl = format!("pkg:generic/musl@{}", musl_version().expect("a version"));
        assert_eq!(bom["components"][1]["name"], "musl");
        assert_eq!(bom["components"][1]["purl"], musl);
        assert_eq!(bom["dependencies"][1]["dependsOn"][0], musl);
        assert_eq!(bom["dependencies"][2]["ref"], musl);
    }

    #[test]
    fn should_refuse_the_notices_when_a_package_publishes_no_licence() {
        // given
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("license.rs"), "code").expect("write");

        // when
        let verdict = notices(&[package("bare", dir.path(), false)], "t");

        // then
        assert!(verdict.is_err_and(|e| e.contains("bare 1.2.3 publishes no licence file")));
    }
}
