//! The part `homes`: what Tart does with a `TART_HOME` that is missing, new, one of two, renamed,
//! or on a volume that is not mounted (OPS-01C). Its VMs are empty ones from `tart create --linux`,
//! never started, so no image is downloaded.
//!
//! What Tart does is the finding: a check that expects something fails when Tart does otherwise, and
//! the ones after it go on.

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::child::Finished;

use super::checks::{check, text, unexpected};
use super::report::CheckResult;
use super::session::{IMAGE, Session, VOLUME_PREFIX, json as parsed, remove_empty};
use super::volume::{self, Mounted};

const TASK: &str = "OPS-01C";

/// Runs every check of the part.
pub fn checks(s: &mut Session<'_>) {
    finding(s, "home-missing", home_missing);
    finding(s, "home-new-makes-no-vms", new_makes_no_vms);
    finding(s, "homes-two", two_homes);
    finding(s, "home-renamed", renamed);
    if s.env.hdiutil.is_some() {
        finding(s, "volume-unmounted", unmounted);
    } else {
        s.results.push(CheckResult::not_run(
            "volume-unmounted",
            TASK,
            "no hdiutil: not macOS",
        ));
    }
}

/// Whether what Tart did is what mayfly takes it to do, and what it did.
type Found = Result<(bool, Vec<Value>), String>;

fn finding(s: &mut Session<'_>, id: &str, f: impl FnOnce(&mut Session<'_>) -> Found) {
    check(s, id, TASK, |s| match f(s) {
        Ok((held, evidence)) => CheckResult::verdict(id, TASK, held, evidence),
        Err(why) => CheckResult::fail(id, TASK, vec![text(why)]),
    });
}

/// A `TART_HOME` of the run, noted and not made.
fn home(s: &mut Session<'_>, name: &str) -> Result<PathBuf, String> {
    let homes = s.run_dir.join("homes");
    fs::create_dir_all(&homes).map_err(|e| format!("a folder for homes: {e}"))?;
    let home = homes.join(name);
    s.add_home(&home)?;
    Ok(home)
}

/// One that is there, empty and for this user alone.
fn made(home: &Path) -> Result<(), String> {
    fs::create_dir(home)
        .and_then(|()| fs::set_permissions(home, fs::Permissions::from_mode(0o700)))
        .map_err(|e| format!("a home: {e}"))
}

/// What is in `folder`, by name; `null` when it is not there.
fn entries(folder: &Path) -> Value {
    let Ok(read) = fs::read_dir(folder) else {
        return Value::Null;
    };
    let mut names: Vec<String> = read
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    json!(names)
}

const LIST: [&str; 5] = ["list", "--format", "json", "--source", "local"];

/// The names `tart list` answered, or whatever it said instead: the run is there to learn that.
/// Pinned by `hw01::tests::should_report_tarts_own_words_when_a_renamed_home_is_refused`.
type Listed = Result<Vec<String>, Value>;

fn listed(done: &Finished) -> Listed {
    let names = |answer: Value| {
        let vms = answer.as_array()?.iter();
        let mut names = vms
            .map(|vm| Some(vm["Name"].as_str()?.to_owned()))
            .collect::<Option<Vec<String>>>()?;
        names.sort();
        Some(names)
    };
    parsed(done)
        .filter(|_| done.ok())
        .and_then(names)
        .ok_or_else(|| unexpected(done))
}

fn list(s: &Session<'_>, home: &Path) -> Result<Listed, String> {
    Ok(listed(&s.tart_at(home, &LIST)?))
}

fn told(listed: &Listed) -> Value {
    listed
        .as_ref()
        .map_or_else(Clone::clone, |names| json!(names))
}

/// Makes the empty VM `name` in `home`.
fn create(s: &Session<'_>, home: &Path, name: &str) -> Result<(), String> {
    let done = s.tart_at(home, &["create", name, "--linux", "--disk-size", "1"])?;
    if done.ok() {
        Ok(())
    } else {
        Err(format!("tart create --linux: {}", done.summary()))
    }
}

/// What tells one VM from another: its MAC, and its folder's and config's file identities and
/// change times.
#[derive(PartialEq, Eq)]
struct Identity {
    /// The MAC, or what `tart get` said instead.
    mac: Result<String, Value>,
    files: Vec<Option<(u64, u64)>>,
    changed: Vec<Option<(i64, i64)>>,
}

fn identity(s: &Session<'_>, home: &Path, vm: &str) -> Result<Identity, String> {
    let got = s.tart_at(home, &["get", vm, "--format", "json"])?;
    let folder = home.join("vms").join(vm);
    let of = |path: &Path| path.symlink_metadata().ok();
    let metas = [of(&folder), of(&folder.join("config.json"))];
    Ok(Identity {
        mac: parsed(&got)
            .and_then(|v| Some(v["MACAddress"].as_str()?.to_owned()))
            .ok_or_else(|| unexpected(&got)),
        files: metas
            .iter()
            .map(|m| m.as_ref().map(|m| (m.dev(), m.ino())))
            .collect(),
        changed: metas
            .iter()
            .map(|m| m.as_ref().map(|m| (m.ctime(), m.ctime_nsec())))
            .collect(),
    })
}

impl Identity {
    fn known(&self) -> bool {
        self.mac.is_ok() && self.files.iter().all(Option::is_some)
    }

    /// What is the same in both; `null` where one of them is not known, and then why.
    fn against(&self, other: &Self) -> Value {
        let macs = self.mac.as_ref().ok().zip(other.mac.as_ref().ok());
        let there = |all: &[Option<(u64, u64)>]| all.iter().all(Option::is_some);
        let files = there(&self.files) && there(&other.files);
        json!({
            "mac_same": macs.map(|(one, two)| one == two),
            "get_said": [self.mac.as_ref().err(), other.mac.as_ref().err()],
            "device_and_inode_same": files.then(|| self.files == other.files),
            "change_times_same": files.then(|| self.changed == other.changed),
        })
    }
}

/// As Tart 2.41.1's source reads: it makes the folder and answers that there is no VM. So an empty
/// answer never says that a home is there and empty.
fn home_missing(s: &mut Session<'_>) -> Found {
    let home = home(s, "missing")?;
    let done = s.tart_at(&home, &LIST)?;
    let names = listed(&done);
    let held = names.as_ref().is_ok_and(Vec::is_empty) && home.is_dir();
    let evidence = json!({
        "list": done.summary(),
        "vms": told(&names),
        "the_folder_was_made": home.is_dir(),
        "in_it": entries(&home),
    });
    Ok((held, vec![evidence]))
}

fn new_makes_no_vms(s: &mut Session<'_>) -> Found {
    let home = home(s, "new")?;
    made(&home)?;
    let names = list(s, &home)?;
    let after_list = entries(&home);
    let none_yet = !home.join("vms").exists();
    let created = create(s, &home, &s.vm("empty"));
    let held = names.as_ref().is_ok_and(Vec::is_empty)
        && none_yet
        && created.is_ok()
        && home.join("vms").is_dir();
    let evidence = json!({
        "listed": told(&names),
        "after_list": after_list,
        "create_failed": created.err(),
        "after_create": entries(&home),
    });
    Ok((held, vec![evidence]))
}

/// Two homes hold a VM of the same name each: neither sees, nor loses, the other's.
fn two_homes(s: &mut Session<'_>) -> Found {
    let vm = s.vm("empty");
    let other = s.vm("other");
    let (a, b) = (home(s, "a")?, home(s, "b")?);
    for home in [&a, &b] {
        made(home)?;
        create(s, home, &vm)?;
    }
    create(s, &b, &other)?;
    let both = (list(s, &a)?, list(s, &b)?);
    let (in_a, in_b) = (identity(s, &a, &vm)?, identity(s, &b, &vm)?);
    let deleted = s.tart_at(&b, &["delete", &vm])?;
    let left = (list(s, &a)?, list(s, &b)?);
    let mut in_both = vec![vm.clone(), other.clone()];
    in_both.sort();
    let stayed = identity(s, &a, &vm)?;
    let held = both == (Ok(vec![vm.clone()]), Ok(in_both))
        && deleted.ok()
        && left == (Ok(vec![vm]), Ok(vec![other]))
        && in_a.known()
        && stayed == in_a;
    let evidence = json!({
        "listed": [told(&both.0), told(&both.1)],
        "same_name_in_both": in_a.against(&in_b),
        "delete_in_the_second": deleted.summary(),
        "listed_after": [told(&left.0), told(&left.1)],
        "the_first_after": in_a.against(&stayed),
    });
    Ok((held, vec![evidence]))
}

fn renamed(s: &mut Session<'_>) -> Found {
    let vm = s.vm("empty");
    let (from, to) = (home(s, "before")?, home(s, "after")?);
    made(&from)?;
    create(s, &from, &vm)?;
    let before = identity(s, &from, &vm)?;
    fs::rename(&from, &to).map_err(|e| format!("renaming a home: {e}"))?;
    let names = list(s, &to)?;
    let after = identity(s, &to, &vm)?;
    let held = names == Ok(vec![vm])
        && before.known()
        && before.mac == after.mac
        && before.files == after.files;
    let evidence = json!({"listed_after": told(&names), "vm": before.against(&after)});
    Ok((held, vec![evidence]))
}

/// How a path looks: what it is, its owner, its mode and whether it is on a device of its own.
fn look(path: &Path) -> Value {
    let Ok(meta) = path.symlink_metadata() else {
        return json!("absent");
    };
    let parent = path.parent().and_then(|p| p.symlink_metadata().ok());
    json!({
        "folder": meta.is_dir(),
        "owner": if meta.uid() == rustix::process::getuid().as_raw() { "you" } else { "another user" },
        "mode": format!("{:o}", meta.mode() & 0o7777),
        "device_of_its_own": parent.is_some_and(|p| p.dev() != meta.dev()),
    })
}

/// Unmounting takes the home's path away, whatever Tart then answers, and mounting again brings the
/// same VM back. What `tart list` says in between is for the report.
fn unmounted(s: &mut Session<'_>) -> Found {
    let image = s.run_dir.join(IMAGE);
    let image_text = image.display().to_string();
    let name = format!("{VOLUME_PREFIX}{}", s.env.run_id);
    let ask = |s: &Session<'_>, args: &[&str]| -> Result<Finished, String> {
        let done = volume::hdiutil(s.env, args)?;
        if done.ok() {
            Ok(done)
        } else {
            Err(format!("hdiutil {}: {}", args[0], done.summary()))
        }
    };
    let mount = s.add_volume(&image)?;
    let create_image = [
        "create",
        "-size",
        "2g",
        "-type",
        "SPARSE",
        "-fs",
        "APFS",
        "-volname",
        &name,
        &image_text,
    ];
    ask(s, &create_image)?;
    let attach = ["attach", "-nobrowse", &image_text];
    s.say(
        "a small disk image is mounted now: if macOS asks whether this terminal may use files on a \
         removable volume, allow it",
    );
    let attached = ask(s, &attach)?;
    let mounted = look(&mount);
    if !mount.is_dir() {
        return Err(format!(
            "the volume is not where its name says: {}",
            attached.out()
        ));
    }

    // what a cleanup goes by; the check does not hang on it
    let found = volume::attached(s.env, &image)
        .map_or_else(|why| json!(why), |device| json!(device.is_some()));

    let vm = s.vm("empty");
    let home = mount.join("home");
    s.add_home(&home)?;
    made(&home)?;
    create(s, &home, &vm)?;
    let before = identity(s, &home, &vm)?;

    let (detached, refused) = volume::detach(s.env, &mount, &image);
    if detached != Mounted::No {
        let state = format!("{detached:?}");
        return Ok((
            false,
            vec![json!({"never_unmounted": refused, "state": state})],
        ));
    }
    let gone = look(&mount);
    let was_absent = gone == json!("absent");
    let answer = s.tart_at(&home, &LIST)?;
    let after_list = look(&mount);
    if was_absent && mount.exists() {
        // Tart made it: the volume would be mounted under another name beside it
        remove_empty(&mount);
    }
    let evidence = |more: Value| {
        vec![
            json!({
                "mounted": &mounted,
                "found_by_its_image": &found,
                "unmount_refused": &refused,
                "unmounted": &gone,
                "after_list": &after_list,
            }),
            json!({
                "list_while_unmounted": answer.summary(),
                "vms_while_unmounted": told(&listed(&answer)),
            }),
            more,
        ]
    };
    if mount.exists() {
        return Ok((
            false,
            evidence(json!("a folder stayed in its place: not mounted again")),
        ));
    }

    if let Err(why) = ask(s, &attach) {
        return Ok((false, evidence(json!(why))));
    }
    let names = list(s, &home)?;
    let after = identity(s, &home, &vm)?;
    let held = was_absent
        && names == Ok(vec![vm])
        && before.known()
        && before.mac == after.mac
        && before
            .files
            .iter()
            .map(|f| f.map(|(_, ino)| ino))
            .eq(after.files.iter().map(|f| f.map(|(_, ino)| ino)));
    // the device number may change with each mount: said, not expected
    let again = json!({"listed_when_mounted_again": told(&names), "vm": before.against(&after)});
    Ok((held, evidence(again)))
}
