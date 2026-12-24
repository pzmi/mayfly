//! `set-version`: one command for the version a release is named after. It rewrites
//! `[workspace.package] version`, the `version` of every path dependency between workspace
//! members and the members' entries in `Cargo.lock`, and changes nothing unless it can change
//! all of them. That they still agree is checked in the `unit-tests` stage, by
//! `tests::should_agree_on_one_version_when_the_repository_is_read`.
//!
//! The files are edited as text, to keep their comments and layout, and each result is then
//! compared, parsed, with the parsed original plus exactly the intended changes: a form the text
//! edit does not understand is refused, not half-edited. Editing with `cargo update` instead was
//! rejected: it writes `Cargo.lock` itself, before every other file is known to be editable.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use toml::{Table, Value};

use crate::repo;

const DEPENDENCY_TABLES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// `x.y.z` in numbers without leading zeros: what a tag `v<version>` and the archives take.
fn parse_version(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.split('.');
    let mut number = || {
        let part = parts.next()?;
        let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        let padded = part.len() > 1 && part.starts_with('0');
        if digits && !padded {
            part.parse().ok()
        } else {
            None
        }
    };
    let version = [number()?, number()?, number()?];
    parts.next().is_none().then_some(version)
}

struct File {
    path: PathBuf,
    text: String,
    table: Table,
}

fn read(path: PathBuf) -> Result<File, String> {
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let table = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(File { path, text, table })
}

struct Workspace {
    root: File,
    members: Vec<File>,
    lock: File,
    names: BTreeSet<String>,
}

fn load(dir: &Path) -> Result<Workspace, String> {
    let root = read(dir.join("Cargo.toml"))?;
    let listed = root
        .table
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(Value::as_array)
        .ok_or("Cargo.toml: no [workspace] members")?;
    let mut members = Vec::new();
    let mut names = BTreeSet::new();
    for member in listed {
        let member = member
            .as_str()
            .filter(|m| !m.contains('*'))
            .ok_or("Cargo.toml: each member is named, without a pattern")?;
        let file = read(dir.join(member).join("Cargo.toml"))?;
        let name = file
            .table
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{}: no package name", file.path.display()))?;
        names.insert(name.to_owned());
        members.push(file);
    }
    let lock = read(dir.join("Cargo.lock"))?;
    Ok(Workspace {
        root,
        members,
        lock,
        names,
    })
}

/// Calls `each` with every dependency of `table` that names a member by path.
fn internal_dependencies(
    table: &mut Table,
    names: &BTreeSet<String>,
    each: &mut impl FnMut(&str, &mut Table),
) {
    for (key, value) in table.iter_mut() {
        let Value::Table(inner) = value else { continue };
        if DEPENDENCY_TABLES.contains(&key.as_str()) {
            for (dependency, spec) in inner.iter_mut() {
                let Value::Table(spec) = spec else { continue };
                let package = spec
                    .get("package")
                    .and_then(Value::as_str)
                    .unwrap_or(dependency);
                if spec.contains_key("path") && names.contains(package) {
                    each(dependency, spec);
                }
            }
        } else {
            internal_dependencies(inner, names, each);
        }
    }
}

fn workspace_version_of(table: &mut Table) -> Option<&mut Value> {
    table
        .get_mut("workspace")?
        .get_mut("package")?
        .get_mut("version")
}

/// The members' entries of a parsed `Cargo.lock`: the packages with their names and no source.
fn locked_members<'a>(
    lock: &'a mut Table,
    names: &'a BTreeSet<String>,
) -> impl Iterator<Item = &'a mut Table> {
    lock.get_mut("package")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_table_mut)
        .filter(|p| {
            !p.contains_key("source")
                && p.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| names.contains(n))
        })
}

/// Every place under `dir` whose version is not the workspace's, in words. Empty when all agree.
///
#[cfg(test)]
fn disagreements(dir: &Path) -> Result<Vec<String>, String> {
    let Workspace {
        mut root,
        members,
        mut lock,
        names,
    } = load(dir)?;
    let version = workspace_version_of(&mut root.table)
        .and_then(|v| v.as_str().map(str::to_owned))
        .ok_or("Cargo.toml: no [workspace.package] version")?;
    let mut found = Vec::new();
    for mut file in std::iter::once(root).chain(members) {
        let path = file.path.display().to_string();
        if let Some(package) = file.table.get("package")
            && package.get("version").and_then(|v| v.get("workspace"))
                != Some(&Value::Boolean(true))
        {
            found.push(format!(
                "{path}: the package does not take the workspace's version"
            ));
        }
        internal_dependencies(&mut file.table, &names, &mut |name, spec| {
            if let Some(other) = spec.get("version")
                && other.as_str() != Some(&version)
            {
                found.push(format!("{path}: {name} is {other}, not {version}"));
            }
        });
    }
    let mut locked = BTreeSet::new();
    for package in locked_members(&mut lock.table, &names) {
        let name = package.get("name").and_then(Value::as_str).unwrap_or("?");
        if package.get("version").and_then(Value::as_str) != Some(&version) {
            found.push(format!("Cargo.lock: {name} is not {version}"));
        }
        locked.insert(name.to_owned());
    }
    for name in names.difference(&locked) {
        found.push(format!("Cargo.lock: no entry for {name}"));
    }
    Ok(found)
}

/// Replaces the quoted value of the first `version =` at or after `from` in `line`.
fn replace_version(line: &str, from: usize, new: &str) -> Option<String> {
    let mut at = from;
    loop {
        let key = at + line.get(at..)?.find("version")?;
        at = key + "version".len();
        let after = line[at..].trim_start().strip_prefix('=');
        let Some(value) = after.and_then(|v| v.trim_start().strip_prefix('"')) else {
            continue;
        };
        let open = line.len() - value.len();
        let close = open + value.find('"')?;
        return Some(format!("{}{new}{}", &line[..open], &line[close..]));
    }
}

/// Edits each line of `text` with `edit`, which keeps a line by returning `None`.
fn edit_lines(text: &str, mut edit: impl FnMut(&str) -> Option<String>) -> String {
    text.split_inclusive('\n')
        .map(|line| edit(line).unwrap_or_else(|| line.to_owned()))
        .collect()
}

/// A manifest with the new version: `[workspace.package]`'s, and each inline path dependency's.
fn edit_manifest(text: &str, new: &str) -> String {
    let mut section = String::new();
    edit_lines(text, |line| {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            trimmed.trim_end().clone_into(&mut section);
            None
        } else if section == "[workspace.package]" && trimmed.starts_with("version") {
            replace_version(line, 0, new)
        } else {
            let brace = line.find('{')?;
            line[brace..]
                .contains("path")
                .then(|| replace_version(line, brace, new))?
        }
    })
}

/// `Cargo.lock` with the new version on each member's entry.
fn edit_lock(text: &str, names: &BTreeSet<String>, new: &str) -> String {
    let mut member = false;
    edit_lines(text, |line| {
        if let Some(name) = line.strip_prefix("name = \"") {
            member = names.contains(name.trim_end().trim_end_matches('"'));
            None
        } else if member && line.starts_with("version = ") {
            replace_version(line, 0, new)
        } else {
            None
        }
    })
}

/// The new text of `file`, refused unless it parses to `expected`.
fn checked(file: &File, text: String, expected: &Table) -> Result<Option<Change>, String> {
    let parsed: Result<Table, _> = toml::from_str(&text);
    if parsed.as_ref() != Ok(expected) {
        return Err(format!(
            "{}: cannot rewrite its versions; write each path dependency on one line, \
             `name = {{ version = \"..\", path = \"..\" }}`",
            file.path.display()
        ));
    }
    Ok((text != file.text).then(|| Change {
        path: file.path.clone(),
        before: file.text.clone(),
        after: text,
    }))
}

#[derive(Debug)]
struct Change {
    path: PathBuf,
    before: String,
    after: String,
}

/// Every file's change, the root manifest's last: its version is what `set-version` compares
/// with, so a run cut off half way can be run again with the same version (from the built
/// binary, since `cargo` cannot resolve a half-changed workspace).
fn plan(dir: &Path, new: &str) -> Result<Vec<Change>, String> {
    let wanted = parse_version(new)
        .ok_or_else(|| format!("{new:?} is not a version x.y.z (numbers, no leading zeros)"))?;
    let Workspace {
        root,
        members,
        lock,
        names,
    } = load(dir)?;
    let mut expected_root = root.table.clone();
    let value = workspace_version_of(&mut expected_root)
        .ok_or("Cargo.toml: no [workspace.package] version")?;
    let current = value.as_str().unwrap_or_default().to_owned();
    let now = parse_version(&current)
        .ok_or_else(|| format!("the current version {current:?} is not x.y.z"))?;
    if wanted <= now {
        return Err(format!("{new} is not greater than the current {current}"));
    }
    *value = Value::String(new.to_owned());

    let set = |table: &mut Table| {
        internal_dependencies(table, &names, &mut |_, spec| {
            if let Some(version) = spec.get_mut("version") {
                *version = Value::String(new.to_owned());
            }
        });
    };
    let mut changes = Vec::new();
    for file in &members {
        let mut expected = file.table.clone();
        set(&mut expected);
        changes.extend(checked(file, edit_manifest(&file.text, new), &expected)?);
    }

    let mut expected_lock = lock.table.clone();
    let mut entries = 0;
    for package in locked_members(&mut expected_lock, &names) {
        package.insert("version".to_owned(), Value::String(new.to_owned()));
        entries += 1;
    }
    if entries != names.len() {
        return Err("Cargo.lock does not have one entry per member: run cargo check".to_owned());
    }
    changes.extend(checked(
        &lock,
        edit_lock(&lock.text, &names, new),
        &expected_lock,
    )?);

    set(&mut expected_root);
    changes.extend(checked(
        &root,
        edit_manifest(&root.text, new),
        &expected_root,
    )?);
    Ok(changes)
}

/// Writes `text` beside `path`, with its permissions, ready to be renamed over it.
fn staged(path: &Path, text: &str) -> std::io::Result<tempfile::NamedTempFile> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file()
        .set_permissions(std::fs::metadata(path)?.permissions())?;
    file.as_file().sync_all()?;
    Ok(file)
}

/// Stages every file, then renames them in order with `rename`. A failure puts back what was
/// already renamed, so an error leaves the files as they were.
fn apply(
    changes: &[Change],
    mut rename: impl FnMut(tempfile::NamedTempFile, &Path) -> std::io::Result<()>,
) -> Result<(), String> {
    let failed = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    let mut ready = Vec::new();
    for change in changes {
        let file = staged(&change.path, &change.after).map_err(|e| failed(&change.path, e))?;
        ready.push(file);
    }
    for (done, (change, file)) in changes.iter().zip(ready).enumerate() {
        let Err(err) = rename(file, &change.path) else {
            continue;
        };
        let mut message = failed(&change.path, err);
        for earlier in &changes[..done] {
            let restored =
                staged(&earlier.path, &earlier.before).and_then(|file| rename(file, &earlier.path));
            if let Err(err) = restored {
                message.push_str(&format!("; not restored: {}", failed(&earlier.path, err)));
            }
        }
        return Err(message);
    }
    Ok(())
}

fn persist(file: tempfile::NamedTempFile, path: &Path) -> std::io::Result<()> {
    file.persist(path).map(drop).map_err(|e| e.error)
}

fn set_at(dir: &Path, new: &str) -> Result<usize, String> {
    let changes = plan(dir, new)?;
    apply(&changes, persist)?;
    Ok(changes.len())
}

/// `cargo xtask set-version <x.y.z>`.
pub fn set_version(new: &str) -> Result<(), String> {
    let changed = set_at(&repo::root(), new)?;
    println!(
        "set-version: {new} written to {changed} files\n\
         next:\n\
         \x20 1. add the {new} section to CHANGELOG.md\n\
         \x20 2. review `git diff`, run `cargo xtask check`, commit and land it\n\
         \x20 3. when CI on main is green, follow \"Releasing\" in doc/runbook.md \
         to tag v{new}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "[workspace]\nresolver = \"3\"\nmembers = [\"a\", \"b\"]\n\n\
        [workspace.package]\n# the release's\nversion = \"0.1.0\"\nedition = \"2024\"\n";
    const A: &str = "[package]\nname = \"a\"\nversion.workspace = true\n\
        edition.workspace = true\n";
    const B: &str = "[package]\nname = \"b\"\nversion.workspace = true\n\
        edition.workspace = true\n\n[dependencies]\n\
        a = { version = \"0.1.0\", path = \"../a\" } # kept\n\n[dev-dependencies]\n\
        a = { path = \"../a\" }\n";
    const LOCK: &str = "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n\n\
        [[package]]\nname = \"b\"\nversion = \"0.1.0\"\ndependencies = [\n \"a\",\n]\n";
    const FILES: [&str; 4] = ["Cargo.toml", "a/Cargo.toml", "b/Cargo.toml", "Cargo.lock"];

    fn workspace_with(b: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for (path, text) in FILES.iter().zip([ROOT, A, b, LOCK]) {
            let path = dir.path().join(path);
            let parent = path.parent().expect("parent");
            std::fs::create_dir_all(parent.join("src")).expect("dirs");
            std::fs::write(path, text).expect("write");
        }
        for member in ["a", "b"] {
            std::fs::write(dir.path().join(member).join("src/lib.rs"), "").expect("write");
        }
        dir
    }

    fn contents(dir: &Path) -> Vec<String> {
        FILES
            .iter()
            .map(|f| std::fs::read_to_string(dir.join(f)).expect("read"))
            .collect()
    }

    #[test]
    fn should_agree_on_one_version_when_the_repository_is_read() {
        // given
        let root = repo::root();

        // when
        let found = disagreements(&root);

        // then
        assert_eq!(found, Ok(Vec::new()));
    }

    #[test]
    fn should_report_each_place_when_a_version_differs() {
        // given
        let dir = workspace_with(&B.replace("version = \"0.1.0\"", "version = \"0.0.9\""));
        std::fs::write(
            dir.path().join("Cargo.lock"),
            LOCK.replace(
                "name = \"a\"\nversion = \"0.1.0\"",
                "name = \"a\"\nversion = \"0.2.0\"",
            ),
        )
        .expect("write");

        // when
        let found = disagreements(dir.path()).expect("readable");

        // then
        assert_eq!(found.len(), 2, "{found:?}");
    }

    #[test]
    fn should_change_every_version_and_nothing_else_when_the_new_one_is_greater() {
        // given
        let dir = workspace_with(B);

        // when
        let changed = set_at(dir.path(), "0.10.0");

        // then
        assert_eq!(changed, Ok(3));
        let expected: Vec<String> = [ROOT, A, B, LOCK]
            .iter()
            .map(|t| t.replace("\"0.1.0\"", "\"0.10.0\""))
            .collect();
        assert_eq!(contents(dir.path()), expected);
        assert_eq!(disagreements(dir.path()), Ok(Vec::new()));
    }

    #[test]
    fn should_leave_a_lock_cargo_accepts_when_the_version_is_set() {
        // given
        let dir = workspace_with(B);
        set_at(dir.path(), "1.0.0").expect("set");

        // when
        let cargo = std::process::Command::new(env!("CARGO"))
            .args(["metadata", "--locked", "--offline", "--format-version", "1"])
            .current_dir(dir.path())
            .output()
            .expect("cargo runs");

        // then
        assert!(
            cargo.status.success(),
            "{}",
            String::from_utf8_lossy(&cargo.stderr)
        );
    }

    #[test]
    fn should_change_nothing_when_the_version_is_invalid_or_not_greater() {
        // given
        let dir = workspace_with(B);
        let before = contents(dir.path());
        let bad = [
            "0.1.0",
            "0.0.9",
            "0.2",
            "0.2.0.1",
            "v0.2.0",
            "0.2.0-rc1",
            "0.02.0",
            "+1.0.0",
            "",
        ];

        // when
        let verdicts = bad.map(|v| set_at(dir.path(), v).is_err());

        // then
        assert_eq!(verdicts, [true; 9]);
        assert_eq!(contents(dir.path()), before);
    }

    #[test]
    fn should_change_nothing_when_a_manifest_cannot_be_rewritten() {
        // given
        let table_form = B.replace(
            "a = { version = \"0.1.0\", path = \"../a\" } # kept\n",
            "[dependencies.a]\nversion = \"0.1.0\"\npath = \"../a\"\n",
        );
        let dir = workspace_with(&table_form);
        let before = contents(dir.path());

        // when
        let verdict = set_at(dir.path(), "0.2.0");

        // then
        assert!(verdict.is_err_and(|e| e.contains("cannot rewrite")));
        assert_eq!(contents(dir.path()), before);
    }

    #[test]
    fn should_complete_the_change_when_a_run_was_cut_off_between_its_renames() {
        // given: only the first files were renamed
        let dir = workspace_with(B);
        let changes = plan(dir.path(), "0.2.0").expect("plan");
        apply(&changes[..changes.len() - 1], persist).expect("cut off");

        // when
        let again = set_at(dir.path(), "0.2.0");

        // then
        assert_eq!(again, Ok(1));
        assert_eq!(disagreements(dir.path()), Ok(Vec::new()));
    }

    #[test]
    fn should_put_the_files_back_when_a_later_rename_fails() {
        // given
        let dir = workspace_with(B);
        let before = contents(dir.path());
        let changes = plan(dir.path(), "0.2.0").expect("plan");
        let mut renames = 0;

        // when
        let verdict = apply(&changes, |file, path| {
            renames += 1;
            if renames == 3 {
                Err(std::io::Error::other("disk full"))
            } else {
                persist(file, path)
            }
        });

        // then
        assert!(verdict.is_err_and(|e| e.contains("disk full") && !e.contains("not restored")));
        assert_eq!(contents(dir.path()), before);
        assert_eq!(
            std::fs::read_dir(dir.path().join("a"))
                .expect("dir")
                .count(),
            2
        );
    }
}
