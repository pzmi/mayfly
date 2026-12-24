//! `launcher-revision`: which launcher the one in the tree is (ADR 0097 decision 9).
//!
//! A base with another launcher than mayfly ships is stale and gets replaced, which costs its host
//! the build of a base. The file's SHA-256 cannot decide that, since it changes with every build
//! that is not bit for bit the same, and mayfly's version changes with every release. So the
//! launcher has a number of its own, `REVISION` in its `answer` module, and this module sees to it
//! that the number is not forgotten: `crates/mayfly-launcher/revision.toml` holds a digest of what
//! the launcher is built from, and the `guest-launcher` stage fails once that differs, until
//! someone says which of the two it is:
//!
//! ```text
//! cargo xtask launcher-revision new                 another launcher: bases get it
//! cargo xtask launcher-revision keep "<reason>"     the same one: bases stay as they are
//! ```
//!
//! What it is built from: the crate's `src/`, its `build.rs`, its manifest but for the version and
//! the test dependencies, every package its other dependencies (build ones and those of one target
//! too) lead to in `Cargo.lock` with its version, source and checksum, the workspace's edition,
//! shared dependencies and release profile, the toolchain's channel, and `.cargo/config.toml` but
//! for its aliases. `Cargo.lock` does not say which of a package's dependencies are for other
//! systems, so one of those can ask the question for nothing; the answer is then `keep`. A fix that
//! must reach the guests although nothing of this changed is `new` too.
//!
//! **Limits.** Not seen: the linker and the SDK of the Mac that builds the macOS guest's launcher, a
//! cargo configuration outside the repository, and the arguments cargo is run with
//! (`guest_launcher`). When one of those changes the launcher, that is `new` by hand.
//! A build script, target or cargo configuration of the crate where it would not be seen is refused.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use toml::{Table, Value};

const CRATE: &str = "crates/mayfly-launcher";
const NAME: &str = "mayfly-launcher";
const RECORD: &str = "crates/mayfly-launcher/revision.toml";
const ANSWER: &str = "crates/mayfly-launcher/src/answer.rs";
const LINE: &str = "pub const REVISION: u32 = ";

/// What the person said about a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Said<'a> {
    /// It is another launcher.
    New,
    /// It is the same launcher, and why.
    Keep(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
struct Record {
    revision: u32,
    inputs: String,
}

fn text(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn table(path: &Path) -> Result<Table, String> {
    toml::from_str(&text(path)?).map_err(|e| format!("{}: {e}", path.display()))
}

/// The revision the crate names, and where its number is in `source`.
fn named(source: &str) -> Result<(u32, std::ops::Range<usize>), String> {
    let missing = || format!("{ANSWER}: no line `{LINE}<number>;`");
    let start = source.find(LINE).ok_or_else(missing)? + LINE.len();
    let end = start + source[start..].find(';').ok_or_else(missing)?;
    let number = source[start..end].parse().map_err(|_| missing())?;
    Ok((number, start..end))
}

fn recorded(root: &Path) -> Result<Record, String> {
    let read = table(&root.join(RECORD))?;
    let revision = read.get("revision").and_then(Value::as_integer);
    let inputs = read.get("inputs").and_then(Value::as_str);
    match (revision.and_then(|r| u32::try_from(r).ok()), inputs) {
        (Some(revision), Some(inputs)) => Ok(Record {
            revision,
            inputs: inputs.to_owned(),
        }),
        _ => Err(format!("{RECORD}: needs `revision` and `inputs`")),
    }
}

/// Every file under `dir`, in order.
fn files(dir: &Path, found: &mut Vec<PathBuf>) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", dir.display());
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir).map_err(failed)? {
        entries.push(entry.map_err(failed)?.path());
    }
    entries.sort();
    for path in entries {
        if path.is_dir() {
            files(&path, found)?;
        } else {
            found.push(path);
        }
    }
    Ok(())
}

/// The packages, by their own names, that `manifest` needs to build the launcher: not those only a
/// test needs.
fn needed(manifest: &Table) -> BTreeSet<String> {
    let targets = manifest.get("target").and_then(Value::as_table);
    let targets = targets.into_iter().flat_map(Table::values);
    let mut names = BTreeSet::new();
    for table in targets.filter_map(Value::as_table).chain([manifest]) {
        for key in ["dependencies", "build-dependencies"] {
            for (name, asked) in table
                .get(key)
                .and_then(Value::as_table)
                .into_iter()
                .flatten()
            {
                let renamed = asked.get("package").and_then(Value::as_str);
                names.insert(renamed.unwrap_or(name).to_owned());
            }
        }
    }
    names
}

/// `manifest` without what changes no launcher: the version, which every release moves, and the
/// dependencies of its tests.
fn without_version_and_tests(mut manifest: Table) -> Table {
    if let Some(package) = manifest.get_mut("package").and_then(Value::as_table_mut) {
        package.remove("version");
    }
    manifest.remove("dev-dependencies");
    if let Some(targets) = manifest.get_mut("target").and_then(Value::as_table_mut) {
        for (_, target) in targets.iter_mut() {
            if let Some(target) = target.as_table_mut() {
                target.remove("dev-dependencies");
            }
        }
    }
    manifest
}

/// Every package in `lock` that `first` lead to, one line each.
fn closure(lock: &Table, first: &BTreeSet<String>) -> Result<BTreeSet<String>, String> {
    let mut packages: BTreeMap<&str, Vec<&Table>> = BTreeMap::new();
    let listed = lock.get("package").and_then(Value::as_array);
    for package in listed.into_iter().flatten().filter_map(Value::as_table) {
        if let Some(name) = package.get("name").and_then(Value::as_str) {
            packages.entry(name).or_default().push(package);
        }
    }
    let of = |package: &Table, key: &str| {
        let value = package.get(key).and_then(Value::as_str);
        value.unwrap_or_default().to_owned()
    };
    // the launcher's own entry names a version where two are locked, as every entry does
    let own = packages
        .get(NAME)
        .and_then(|p| p.first())
        .ok_or_else(|| format!("Cargo.lock: no entry for {NAME}"))?;
    let named = |package: &Table| -> Vec<String> {
        let list = package.get("dependencies").and_then(Value::as_array);
        let names = list.into_iter().flatten().filter_map(Value::as_str);
        names.map(str::to_owned).collect()
    };
    let name_of = |wanted: &str| wanted.split(' ').next().unwrap_or_default().to_owned();
    let mut open = named(own);
    open.retain(|wanted| first.contains(&name_of(wanted)));
    if open.iter().map(|w| name_of(w)).collect::<BTreeSet<_>>() != *first {
        return Err(format!("Cargo.lock does not hold {first:?} for {NAME}"));
    }
    let mut lines = BTreeSet::new();
    while let Some(wanted) = open.pop() {
        let mut words = wanted.split(' ');
        let (name, version) = (words.next().unwrap_or_default(), words.next());
        let package = packages
            .get(name)
            .into_iter()
            .flatten()
            .find(|p| version.is_none_or(|v| of(p, "version") == v))
            .ok_or_else(|| format!("Cargo.lock: no entry for {wanted}"))?;
        let source = of(package, "source");
        if source.is_empty() {
            return Err(format!(
                "Cargo.lock: {name} comes from a path, whose files nothing here looks at"
            ));
        }
        let (version, checksum) = (of(package, "version"), of(package, "checksum"));
        let line = format!("{name} {version} {source} {checksum}");
        if lines.insert(line) {
            open.extend(named(package));
        }
    }
    Ok(lines)
}

/// Refuses what would build the launcher from a file [`inputs`] does not look at: a build script or
/// a target outside `src/` and `build.rs`, and a cargo configuration in or just above the crate's
/// directory, which cargo reads when it is started there. Pinned by
/// `tests::should_refuse_a_file_of_the_build_when_its_changes_would_not_be_seen`.
fn only_seen_files(root: &Path, manifest: &Table) -> Result<(), String> {
    for folder in [CRATE, "crates"] {
        for name in ["config.toml", "config"] {
            let config = format!("{folder}/.cargo/{name}");
            if fs::symlink_metadata(root.join(&config)).is_ok() {
                return Err(format!(
                    "{config}: put it into .cargo/config.toml, which is looked at"
                ));
            }
        }
    }
    let of = |table: Option<&Value>, key: &str| {
        let value = table.and_then(|t| t.get(key)).and_then(Value::as_str);
        value.map(str::to_owned)
    };
    let mut named = vec![
        of(manifest.get("package"), "build"),
        of(manifest.get("lib"), "path"),
    ];
    let bins = manifest.get("bin").and_then(Value::as_array);
    named.extend(bins.into_iter().flatten().map(|bin| of(Some(bin), "path")));
    for path in named.into_iter().flatten() {
        let seen = path == "build.rs" || path.starts_with("src/");
        if !seen || path.split('/').any(|part| part == "..") {
            return Err(format!(
                "{CRATE}/Cargo.toml: {path} is outside src/ and build.rs, where its changes are not \
                 seen"
            ));
        }
    }
    Ok(())
}

/// The digest of what the launcher under `root` is built from.
fn inputs(root: &Path) -> Result<String, String> {
    let mut hash = Sha256::new();
    let mut add = |what: &str, bytes: &[u8]| {
        hash.update(format!("{what} {}\n", bytes.len()));
        hash.update(bytes);
    };
    let mut sources = Vec::new();
    files(&root.join(CRATE).join("src"), &mut sources)?;
    let script = root.join(CRATE).join("build.rs");
    if script.exists() {
        sources.push(script);
    }
    for path in sources {
        let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let name = path.strip_prefix(root).unwrap_or(&path);
        add(&name.display().to_string(), &bytes);
    }
    let manifest = table(&root.join(CRATE).join("Cargo.toml"))?;
    only_seen_files(root, &manifest)?;
    let direct = needed(&manifest);
    let manifest = without_version_and_tests(manifest);
    add("manifest", manifest.to_string().as_bytes());
    for line in closure(&table(&root.join("Cargo.lock"))?, &direct)? {
        add("locked", line.as_bytes());
    }
    let at = |file: &str, path: &[&str]| -> Result<String, String> {
        let mut value = Value::Table(table(&root.join(file))?);
        for key in path {
            match value.get(key) {
                Some(inner) => value = inner.clone(),
                None => return Ok(String::new()),
            }
        }
        Ok(value.to_string())
    };
    for (file, path) in [
        ("rust-toolchain.toml", ["toolchain", "channel"].as_slice()),
        ("Cargo.toml", &["profile", "release"]),
        ("Cargo.toml", &["workspace", "package", "edition"]),
        ("Cargo.toml", &["workspace", "dependencies"]),
    ] {
        add(&path.join("."), at(file, path)?.as_bytes());
    }
    let mut config = table(&root.join(".cargo/config.toml"))?;
    config.remove("alias");
    add("cargo", config.to_string().as_bytes());
    let mut hex = String::new();
    for byte in hash.finalize() {
        let _infallible = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// The revision under `root`, when it still stands for what the launcher is built from. Pinned by
/// `tests::should_ask_again_when_anything_the_launcher_is_built_from_changed`.
///
/// # Errors
/// What differs and what to run.
pub fn check(root: &Path) -> Result<u32, String> {
    let record = recorded(root)?;
    let (revision, _) = named(&text(&root.join(ANSWER))?)?;
    if (revision, inputs(root)?) == (record.revision, record.inputs) {
        return Ok(revision);
    }
    Err(format!(
        "what the launcher is built from changed since revision {} was recorded in {RECORD}. If the \
         bases on people's hosts must get this launcher, run `cargo xtask launcher-revision new`; \
         if it behaves the same (a comment, a test, a dependency for another system, a toolchain \
         without a fix that matters in a guest), run `cargo xtask launcher-revision keep \
         \"<reason>\"`",
        record.revision
    ))
}

/// Records what was `said` about the launcher under `root`; the revision it now has.
fn record(root: &Path, said: Said<'_>) -> Result<u32, String> {
    let before = recorded(root)?.revision;
    let path = root.join(ANSWER);
    let source = text(&path)?;
    let (_, place) = named(&source)?;
    let (revision, reason) = match said {
        Said::New => (
            before.checked_add(1).ok_or("no revision is left")?,
            "another launcher",
        ),
        Said::Keep(reason) if reason.trim().is_empty() => {
            return Err("say why bases need not get this launcher".into());
        }
        Said::Keep(reason) => (before, reason),
    };
    let write = |path: &Path, text: &str| {
        fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
    };
    let edited = [
        &source[..place.start],
        &revision.to_string(),
        &source[place.end..],
    ]
    .concat();
    if edited != source {
        write(&path, &edited)?;
    }
    let inputs = inputs(root)?;
    let reason = Value::String(reason.to_owned());
    write(
        &root.join(RECORD),
        &format!(
            "# Which launcher the source here is, and of what. Written by `cargo xtask launcher-revision`\n\
             # (tools/xtask/src/launcher_revision.rs says when it asks).\n\
             revision = {revision}\ninputs = \"{inputs}\"\nreason = {reason}\n"
        ),
    )?;
    Ok(revision)
}

/// The command. The exit code.
pub fn run(root: &Path, said: Said<'_>) -> i32 {
    match record(root, said) {
        Ok(revision) => {
            println!("the launcher is revision {revision}");
            0
        }
        Err(why) => {
            eprintln!("xtask: launcher-revision: {why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"
[[package]]
name = "mayfly-launcher"
version = "0.1.0"
dependencies = ["maker", "mac", "rustix", "tempfile"]
[[package]]
name = "rustix"
version = "1.0.0"
source = "registry+one"
checksum = "aa"
dependencies = ["bits 2.0.0"]
[[package]]
name = "bits"
version = "1.0.0"
source = "registry+one"
checksum = "b1"
[[package]]
name = "bits"
version = "2.0.0"
source = "registry+two"
checksum = "b2"
[[package]]
name = "mac"
version = "1.0.0"
source = "registry+one"
checksum = "dd"
[[package]]
name = "maker"
version = "1.0.0"
source = "registry+one"
checksum = "ee"
[[package]]
name = "tempfile"
version = "3.0.0"
source = "registry+one"
checksum = "cc"
"#;

    const MANIFEST: &str = r#"
[package]
name = "mayfly-launcher"
version = "0.1.0"
edition.workspace = true
[[bin]]
name = "launcher"
path = "src/main.rs"
[dependencies]
rustix = "1"
[build-dependencies]
made = { package = "maker", version = "1" }
[target.'cfg(target_os = "macos")'.dependencies]
mac = "1"
[target.'cfg(target_os = "macos")'.dev-dependencies]
tempfile = "3"
[dev-dependencies]
tempfile = "3"
"#;

    fn put(root: &Path, file: &str, text: &str) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A tree with a launcher recorded as revision 1.
    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, ANSWER, "//! doc\npub const REVISION: u32 = 1;\n");
        put(root, "crates/mayfly-launcher/src/platform/linux.rs", "x");
        put(root, "crates/mayfly-launcher/build.rs", "fn main() {}");
        put(root, "crates/mayfly-launcher/Cargo.toml", MANIFEST);
        put(root, "Cargo.lock", LOCK);
        put(
            root,
            "Cargo.toml",
            "[workspace.package]\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        put(
            root,
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.0.0\"\n",
        );
        put(
            root,
            ".cargo/config.toml",
            "[alias]\nx = \"y\"\n[build]\nrustflags = [\"-Cone\"]\n",
        );
        put(root, RECORD, "revision = 1\ninputs = \"\"\n");
        record(root, Said::Keep("the first")).unwrap();
        dir
    }

    #[test]
    fn should_ask_again_when_anything_the_launcher_is_built_from_changed() {
        // given
        const CARGO: &str = "crates/mayfly-launcher/Cargo.toml";
        let changes = [
            ("crates/mayfly-launcher/src/platform/linux.rs", "x", "y"),
            ("crates/mayfly-launcher/build.rs", "{}", "{ }"),
            // the manifest: a dependency, its features, how the program is built
            (CARGO, "rustix = \"1\"", "rustix = \"1.0\""),
            (CARGO, "src/main.rs", "src/other.rs"),
            (CARGO, "edition.workspace = true", "edition = \"2021\""),
            // the lock: a dependency, one behind it, a build one, one of a target
            ("Cargo.lock", "\"aa\"", "\"ab\""),
            ("Cargo.lock", "\"b2\"", "\"b3\""),
            ("Cargo.lock", "\"ee\"", "\"ef\""),
            ("Cargo.lock", "\"dd\"", "\"de\""),
            // the same version and checksum from elsewhere
            ("Cargo.lock", "registry+two", "git+https://example.test"),
            ("rust-toolchain.toml", "1.0.0", "1.0.1"),
            ("Cargo.toml", "edition = \"2024\"", "edition = \"2021\""),
            (
                "Cargo.toml",
                "[workspace.package]",
                "[profile.release]\nlto = true\n[workspace.package]",
            ),
            (
                "Cargo.toml",
                "[workspace.package]",
                "[workspace.dependencies]\nrustix = \"1\"\n[workspace.package]",
            ),
            (".cargo/config.toml", "-Cone", "-Ctwo"),
            (ANSWER, "u32 = 1", "u32 = 2"),
        ];

        // when
        let asked = changes.map(|(file, from, to)| {
            let dir = tree();
            let before = check(dir.path());
            let text = fs::read_to_string(dir.path().join(file)).unwrap();
            put(dir.path(), file, &text.replace(from, to));
            (file, to, before.is_ok(), check(dir.path()).is_err())
        });

        // then
        for (file, to, before, after) in asked {
            assert_eq!((before, after), (true, true), "{file}: {to}");
        }
    }

    #[test]
    fn should_not_ask_when_only_mayflys_version_or_a_test_dependency_changed() {
        // given
        let dir = tree();
        let manifest = "crates/mayfly-launcher/Cargo.toml";
        let text = fs::read_to_string(dir.path().join(manifest)).unwrap();

        // when
        put(
            dir.path(),
            manifest,
            &text.replace("0.1.0", "0.2.0").replace("\"3\"", "\"4\""),
        );
        let config = "[alias]\nx = \"z\"\n[build]\nrustflags = [\"-Cone\"]\n";
        put(dir.path(), ".cargo/config.toml", config);
        let lock = LOCK
            .replace("0.1.0", "0.2.0")
            .replace("cc", "cd")
            .replace("b1", "b0");
        put(dir.path(), "Cargo.lock", &lock);

        // then
        assert_eq!(check(dir.path()), Ok(1));
    }

    #[test]
    fn should_refuse_a_dependency_when_nothing_says_what_is_in_it() {
        // given: one from a path, and one the lock does not know
        let path = LOCK.replacen("source = \"registry+one\"\nchecksum = \"aa\"\n", "", 1);
        let unknown = LOCK.replace("\"rustix\"", "\"other\"");

        // when
        let refused = [path, unknown].map(|lock| {
            let dir = tree();
            put(dir.path(), "Cargo.lock", &lock);
            check(dir.path()).unwrap_err()
        });

        // then
        assert!(refused[0].contains("comes from a path"), "{}", refused[0]);
        assert!(refused[1].contains("does not hold"), "{}", refused[1]);
    }

    #[test]
    fn should_refuse_a_file_of_the_build_when_its_changes_would_not_be_seen() {
        // given
        const CARGO: &str = "crates/mayfly-launcher/Cargo.toml";
        let edition = "edition.workspace = true";
        let build = |path: &str| MANIFEST.replace(edition, &format!("build = \"{path}\""));
        let bin = |path: &str| MANIFEST.replace("src/main.rs", path);
        let lib = format!("{MANIFEST}[lib]\npath = \"../lib.rs\"\n");
        let refused = [
            (CARGO, build("make.rs"), "make.rs is outside"),
            (CARGO, build("src/../make.rs"), "src/../make.rs is outside"),
            (CARGO, bin("../main.rs"), "../main.rs is outside"),
            (CARGO, lib, "../lib.rs is outside"),
            (
                "crates/mayfly-launcher/.cargo/config.toml",
                String::new(),
                "crates/mayfly-launcher/.cargo/config.toml: put",
            ),
            (
                "crates/.cargo/config",
                String::new(),
                "crates/.cargo/config: put",
            ),
        ];
        let taken = [build("build.rs"), build("src/make.rs"), bin("src/other.rs")];

        // when
        let said = |file: &str, text: &str| {
            let dir = tree();
            put(dir.path(), file, text);
            inputs(dir.path())
        };

        // then
        for (file, text, why) in &refused {
            let error = said(file, text).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
        for text in &taken {
            assert!(said(CARGO, text).is_ok(), "{text}");
        }
    }

    #[test]
    fn should_move_the_revision_only_when_it_is_said_to_be_another_launcher() {
        // given
        let dir = tree();
        let root = dir.path();
        let revision = || named(&text(&root.join(ANSWER)).unwrap()).unwrap().0;
        put(root, "crates/mayfly-launcher/src/platform/linux.rs", "y");

        // when
        let silent = record(root, Said::Keep(" "));
        let kept = record(root, Said::Keep("a \"comment\""));
        let after_keep = (revision(), check(root));
        let new = record(root, Said::New);

        // then
        assert!(silent.is_err());
        assert_eq!((kept, after_keep), (Ok(1), (1, Ok(1))));
        assert_eq!((new, revision(), check(root)), (Ok(2), 2, Ok(2)));
    }
}
