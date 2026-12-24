//! The disk image a run mounts: `hdiutil`, and what is attached. No call here is cut short by
//! Ctrl-C: macOS mounts through programs of its own, which may finish what a killed `hdiutil`
//! began. Pinned by
//! `hw01::tests::should_leave_no_volume_when_ctrl_c_comes_while_it_is_mounted`.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::child::{self, Call, Finished};

use super::Env;
use super::session::{IMAGE, VOLUME_PREFIX, is_run_id, remove_empty};

/// How long one `hdiutil` call may take.
const DEADLINE: Duration = Duration::from_secs(600);

/// How much of its answer is kept: `info` tells of every image the Mac has attached.
const OUTPUT: usize = 4 << 20;

/// How often an unmount is tried before it is given up.
const TRIES: usize = 5;

/// Runs `hdiutil args…` to its end.
///
/// # Errors
/// There is none, or it could not start.
pub fn hdiutil(env: &Env, args: &[&str]) -> Result<Finished, String> {
    let program = env.hdiutil.as_ref().ok_or("no hdiutil: not macOS")?;
    let mut call = Call::new(program, args, &env.user_env, DEADLINE);
    call.limit = OUTPUT;
    child::run(&call, &AtomicBool::new(false)).map_err(|e| format!("cannot run hdiutil: {e}"))
}

/// How an image is attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    /// The whole disk, `/dev/disk…`. macOS gives the number to another disk once it is free.
    pub device: String,
    /// Where its volumes are mounted.
    pub mounts: Vec<String>,
}

/// How `image` is attached, whatever its volume is called; `None` when it is not.
///
/// # Errors
/// `hdiutil info` did not say, or not in the way it is known.
pub fn attached(env: &Env, image: &Path) -> Result<Option<Attached>, String> {
    let done = hdiutil(env, &["info", "-plist"])?;
    let info = if done.ok() { plist(&done.out()) } else { None };
    let info = info.ok_or_else(|| format!("hdiutil info: {}", done.summary()))?;
    let images = info["images"]
        .as_array()
        .ok_or("hdiutil info lists no `images`")?;
    let image = image.canonicalize().unwrap_or_else(|_| image.to_path_buf());
    let is_it = |path: &str| {
        let path = Path::new(path);
        path == image || path.canonicalize().is_ok_and(|path| path == image)
    };
    let found = images
        .iter()
        .find(|entry| entry["image-path"].as_str().is_some_and(is_it));
    let Some(found) = found else { return Ok(None) };
    let texts = |key: &str| {
        let entities = found["system-entities"].as_array().into_iter().flatten();
        let texts = entities.filter_map(|entity| Some(entity[key].as_str()?.to_owned()));
        texts.collect::<Vec<String>>()
    };
    // the whole disk before its slices, and before the disk APFS makes of a slice
    let device = texts("dev-entry")
        .into_iter()
        .min_by_key(|device| (device.len(), device.clone()))
        .ok_or("hdiutil info names no device of the image")?;
    let mounts = texts("mount-point");
    Ok(Some(Attached { device, mounts }))
}

/// Whether an image is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mounted {
    /// It is not attached.
    No,
    /// It is, and is detached by this: where it is mounted, which names the run and never becomes
    /// another disk's; the device only when it is mounted nowhere.
    As(String),
    /// Why that is not known.
    Unknown(String),
}

/// Whether `image`, whose volume belongs at `mount`, is there now.
pub fn state(env: &Env, mount: &Path, image: &Path) -> Mounted {
    let device = |path: &Path| path.symlink_metadata().ok().map(|meta| meta.dev());
    let volume_there = device(mount).is_some_and(|there| Some(there) != device(&env.volumes));
    match attached(env, image) {
        Err(why) => Mounted::Unknown(why),
        Ok(None) if volume_there => Mounted::Unknown(format!(
            "hdiutil info does not list it, and a volume is at {}",
            mount.display()
        )),
        Ok(None) => Mounted::No,
        Ok(Some(Attached { device, mounts })) => {
            let own = mounts.iter().find(|at| Path::new(at) == mount);
            Mounted::As(own.or(mounts.first()).unwrap_or(&device).clone())
        }
    }
}

/// Detaches `image`, a few times over while it is in use, as it may be while macOS indexes a new
/// volume; never by force. What it is attached as is asked right before each try, and nothing is
/// detached when it is gone or the answer is not known: a disk of someone else's may have got the
/// device since. What it is afterwards, and what `hdiutil` said each time it refused. Pinned by
/// `hw01::tests::should_detach_nothing_more_when_the_image_went_although_hdiutil_refused`.
pub fn detach(env: &Env, mount: &Path, image: &Path) -> (Mounted, Vec<String>) {
    let mut refused = Vec::new();
    for _ in 0..TRIES {
        let target = match state(env, mount, image) {
            Mounted::As(target) => target,
            other => return (other, refused),
        };
        match hdiutil(env, &["detach", &target]) {
            Ok(done) if done.ok() => continue,
            Ok(done) => refused.push(done.summary()),
            Err(why) => refused.push(why),
        }
        thread::sleep(env.pause);
    }
    (state(env, mount, image), refused)
}

/// What an unmount left.
#[derive(Debug, PartialEq, Eq)]
pub enum Left {
    /// Nothing.
    Nothing,
    /// Something that keeps nothing else from being deleted, and what to do about it.
    Something(String),
    /// The image, still attached or perhaps so: its file has to stay. What to do about it.
    Attached(String),
}

/// Detaches the image of the run in `run_dir`, under whatever name it is mounted, and removes the
/// empty folder that may be left at `mount`. An `image` that is not the run's own is left alone, and
/// so is a `mount` no run makes. Pinned by
/// `hw01::tests::should_touch_nothing_foreign_when_the_record_names_it`.
pub fn unmount(env: &Env, run_dir: &Path, mount: &Path, image: &Path) -> Left {
    let own = mount.parent() == Some(env.volumes.as_path())
        && mount
            .file_name()
            .and_then(|name| name.to_str()?.strip_prefix(VOLUME_PREFIX))
            .is_some_and(is_run_id)
        && image == run_dir.join(IMAGE);
    if !own {
        return Left::Something(format!(
            "volume {}: not the run's; left alone",
            mount.display()
        ));
    }
    if env.hdiutil.is_none() {
        return Left::Nothing;
    }
    match detach(env, mount, image).0 {
        Mounted::No => {}
        Mounted::As(target) => {
            return Left::Attached(format!(
                "the run's disk image is still mounted ({target}): close what uses it, then run \
                 `cargo xtask hw01 --cleanup` again, now or later"
            ));
        }
        Mounted::Unknown(why) => {
            return Left::Attached(format!(
                "whether the run's disk image {} is still attached is not known ({why}): run `cargo \
                 xtask hw01 --cleanup` again, now or later; `hdiutil info` lists what is attached",
                image.display()
            ));
        }
    }
    // a folder without files goes, a file never
    remove_empty(mount);
    if mount.symlink_metadata().is_ok() {
        return Left::Something(format!(
            "{}: nothing is mounted there any more, and it is not empty: look into it, then delete it",
            mount.display()
        ));
    }
    Left::Nothing
}

/// The value of an XML property list, its numbers and dates as text. Pinned by
/// `tests::should_find_the_whole_disk_when_an_image_is_attached`.
fn plist(text: &str) -> Option<Value> {
    let mut rest = text;
    loop {
        let tag = next_tag(&mut rest)?;
        if !["?xml", "!DOCTYPE", "plist"].contains(&name(tag)) {
            return value(tag, &mut rest);
        }
    }
}

fn next_tag<'t>(rest: &mut &'t str) -> Option<&'t str> {
    let (_, from) = rest.split_once('<')?;
    let (tag, after) = from.split_once('>')?;
    *rest = after;
    Some(tag)
}

fn name(tag: &str) -> &str {
    let word = tag.split_whitespace().next().unwrap_or_default();
    word.strip_suffix('/').unwrap_or(word)
}

/// The text of an element whose opening tag was read, and its end.
fn content(rest: &mut &str) -> Option<String> {
    let text = rest.split_once('<')?.0;
    next_tag(rest)?.starts_with('/').then(|| {
        let plain = text.replace("&lt;", "<").replace("&gt;", ">");
        let plain = plain.replace("&quot;", "\"").replace("&apos;", "'");
        plain.replace("&amp;", "&")
    })
}

fn value(tag: &str, rest: &mut &str) -> Option<Value> {
    Some(match name(tag) {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "dict" if tag.ends_with('/') => Value::Object(Map::new()),
        "array" if tag.ends_with('/') => Value::Array(Vec::new()),
        "dict" => {
            let mut fields = Map::new();
            loop {
                match next_tag(rest)? {
                    "/dict" => break,
                    "key" => {
                        let key = content(rest)?;
                        let tag = next_tag(rest)?;
                        fields.insert(key, value(tag, rest)?);
                    }
                    _ => return None,
                }
            }
            Value::Object(fields)
        }
        "array" => {
            let mut items = Vec::new();
            loop {
                match next_tag(rest)? {
                    "/array" => break,
                    tag => items.push(value(tag, rest)?),
                }
            }
            Value::Array(items)
        }
        _ if tag.ends_with('/') => Value::String(String::new()),
        _ => Value::String(content(rest)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_find_the_whole_disk_when_an_image_is_attached() {
        // given: as `hdiutil info -plist` is taken to print it; no Mac has shown it yet
        let text = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>framework</key>
	<string>671</string>
	<key>images</key>
	<array>
		<dict>
			<key>blockcount</key>
			<integer>4194304</integer>
			<key>icon-path</key>
			<string/>
			<key>image-path</key>
			<string>/tmp/a &amp; b/volume.sparseimage</string>
			<key>removable</key>
			<true/>
			<key>system-entities</key>
			<array>
				<dict><key>dev-entry</key><string>/dev/disk10</string></dict>
				<dict><key>dev-entry</key><string>/dev/disk9s1</string></dict>
				<dict><key>dev-entry</key><string>/dev/disk9</string></dict>
			</array>
		</dict>
	</array>
	<key>vendor</key>
	<dict/>
</dict>
</plist>"#;

        // when
        let info = plist(text).expect("a property list");
        let cut = plist(&text[..text.len() / 2]);

        // then
        let image = &info["images"][0];
        assert_eq!(image["image-path"], "/tmp/a & b/volume.sparseimage");
        assert_eq!(image["removable"], true);
        assert_eq!(image["system-entities"][2]["dev-entry"], "/dev/disk9");
        assert_eq!(info["vendor"], serde_json::json!({}));
        assert_eq!(cut, None, "half an answer says nothing");
    }
}
