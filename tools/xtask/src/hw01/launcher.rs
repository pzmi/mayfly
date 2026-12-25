//! mayfly's own launcher in the run's guests (IMG-01, ADR 0097): built from this checkout for the
//! guests this Mac runs, put into a booted VM as mayfly puts it into a base, and asked who it is in.
//!
//! The steps are the ones `mayfly-adapter-tart`'s `inject.rs` takes, written again here because xtask
//! uses no production crate; the adapter's own take them in the `ImageStore` contract. Both are held to
//! one list of commands, here by
//! `hw01::tests::should_run_the_adapters_commands_when_a_launcher_is_put_into_a_guest`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::child::{Call, last_lines};
use crate::guest_launcher::LIST;

use super::checks::unexpected;
use super::registry;
use super::report::shape;
use super::session::{SHORT, Session, json};

/// Where mayfly puts its launcher in a guest (ADR 0082).
pub const LAUNCHER: &str = "/usr/local/libexec/mayfly/launcher";

/// How long both builds may take, the first time.
const BUILD: Duration = Duration::from_secs(3600);

/// The launchers of a run, each of the bytes its list names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launchers {
    /// The folder of `<platform>/launcher`.
    pub folder: PathBuf,
    /// Which launcher they are.
    pub revision: u32,
    /// The SHA-256 of each, by its platform (`linux-arm64`, `osx-arm64`).
    pub sha256: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct List {
    schema: u32,
    revision: u32,
    sha256: BTreeMap<String, String>,
}

/// Builds the launchers into the run's folder: the same build as a release's, without the release's
/// path remapping, so the files may differ from the ones a release ships.
///
/// # Errors
/// The build failed, or a file is not the one the list names.
pub fn build(s: &Session<'_>) -> Result<Launchers, String> {
    let folder = s.run_dir.join("launchers");
    let out = folder.display().to_string();
    let mut call = Call::new(
        &s.env.cargo,
        &["xtask", "guest-launchers", "--out", &out],
        &s.env.user_env,
        BUILD,
    );
    call.cwd = Some(s.env.repo.clone());
    call.limit = 4 << 20;
    let done = s.run(&call)?;
    if done.ok() {
        read(&folder)
    } else {
        // the linker's words can lie well above cargo's last ones
        let why = last_lines(&done.err(), 15).join("; ");
        Err(format!(
            "cargo xtask guest-launchers: {}: {why}",
            done.how()
        ))
    }
}

/// The launchers in `folder`, checked against its list. Pinned by
/// `tests::should_refuse_a_launcher_when_it_is_not_the_one_the_list_names`.
fn read(folder: &Path) -> Result<Launchers, String> {
    let of = |path: PathBuf| fs::read(&path).map_err(|e| format!("{}: {e}", path.display()));
    let text = String::from_utf8(of(folder.join(LIST))?).map_err(|e| format!("{LIST}: {e}"))?;
    let list: List = toml::from_str(&text).map_err(|e| format!("{LIST}: {}", e.message()))?;
    if list.schema != 1 {
        return Err(format!("{LIST}: schema {}, not 1", list.schema));
    }
    if list.sha256.is_empty() {
        return Err(format!("{LIST} names no launcher"));
    }
    for (platform, sha256) in &list.sha256 {
        let bytes = of(folder.join(platform).join("launcher"))?;
        if registry::digest(&bytes) != format!("sha256:{sha256}") {
            return Err(format!("the {platform} launcher is not the one in {LIST}"));
        }
    }
    Ok(Launchers {
        folder: folder.to_owned(),
        revision: list.revision,
        sha256: list.sha256,
    })
}

/// What `tart exec <vm> <argv>…` printed, `stdin` given to it.
///
/// # Errors
/// It could not start, or did not exit 0.
pub fn exec(
    s: &Session<'_>,
    vm: &str,
    argv: &[&str],
    stdin: Option<&[u8]>,
) -> Result<String, String> {
    let mut args = vec!["exec"];
    args.extend(stdin.map(|_| "-i"));
    args.push(vm);
    args.extend(argv);
    let mut call = Call::new(&s.env.tart, &args, &s.tart_env(), SHORT);
    if let Some(bytes) = stdin {
        call = call.input(bytes);
    }
    let done = s.tart_call(call)?;
    if done.ok() {
        Ok(done.out())
    } else {
        Err(format!("tart {}: {}", args.join(" "), done.summary()))
    }
}

/// [`exec`] as root, with `sudo` unless the user `uid`, whom `tart exec` runs as, is root.
///
/// # Errors
/// As [`exec`].
pub fn as_root(
    s: &Session<'_>,
    vm: &str,
    uid: &str,
    argv: &[&str],
    stdin: Option<&[u8]>,
) -> Result<String, String> {
    let sudo: &[&str] = if uid == "0" {
        &[]
    } else {
        &["/usr/bin/sudo", "-n"]
    };
    exec(s, vm, &[sudo, argv].concat(), stdin)
}

/// Puts the launcher of `platform` into the booted `vm` and sets it up for the user `tart exec` runs
/// as; the evidence is what `setup` answered and who that user is. Pinned by
/// `hw01::tests::should_put_mayflys_own_launcher_into_the_guest_when_the_linux_part_runs`.
///
/// # Errors
/// A step failed, or another launcher answered.
pub fn install(
    s: &Session<'_>,
    launchers: &Launchers,
    vm: &str,
    platform: &str,
) -> Result<Value, Value> {
    put(s, launchers, vm, platform).map_err(|why| json!({"install the launcher": why}))
}

fn put(s: &Session<'_>, launchers: &Launchers, vm: &str, platform: &str) -> Result<Value, Value> {
    let sha256 = launchers
        .sha256
        .get(platform)
        .ok_or_else(|| format!("no launcher was built for {platform}"))?;
    let bytes = fs::read(launchers.folder.join(platform).join("launcher"))
        .map_err(|e| format!("read the launcher: {e}"))?;
    let (chown, test) = match platform {
        "osx-arm64" => ("/usr/sbin/chown", "/bin/test"),
        _ => ("/bin/chown", "/usr/bin/test"),
    };
    let directory = LAUNCHER.trim_end_matches("/launcher");
    let beside = format!("{LAUNCHER}.new");
    let to = format!("of={beside}");

    let uid = exec(s, vm, &["/usr/bin/id", "-u"], None)?;
    let gid = exec(s, vm, &["/usr/bin/id", "-g"], None)?;
    let as_root = |argv: &[&str], stdin| as_root(s, vm, &uid, argv, stdin);
    if uid != "0" {
        let root = as_root(&["/usr/bin/id", "-u"], None)?;
        if root != "0" {
            return Err(json!({"sudo_runs_as_uid": root, "expected": "0"}));
        }
    }
    as_root(&["/bin/mkdir", "-p", directory], None)?;
    as_root(&[test, "!", "-d", LAUNCHER], None)?;
    as_root(&["/bin/rm", "-f", &beside], None)?;
    as_root(&["/bin/dd", &to], Some(&bytes))?;
    as_root(&[chown, "0:0", directory, &beside], None)?;
    as_root(&["/bin/chmod", "0755", directory, &beside], None)?;
    as_root(&["/bin/mv", "-f", &beside, LAUNCHER], None)?;
    let printed = as_root(&[LAUNCHER, "setup", &uid, &gid], None)?;
    let said: Value = serde_json::from_str(&printed).unwrap_or(Value::Null);
    let same = said["sha256"] == json!(sha256);
    let evidence = json!({
        "agent_uid": uid,
        "agent_gid": gid,
        "v": said["v"],
        "launcher": said["launcher"],
        "contract": said["contract"],
        "same_file": same,
    });
    let speaks = said["v"] == json!(1) && said["contract"] == json!(1);
    if same && speaks && said["launcher"] == json!(launchers.revision) {
        Ok(evidence)
    } else {
        Err(json!({"setup_answered_for_another_launcher": evidence, "printed": printed}))
    }
}

/// Asks the launcher in the booted `vm` to prove which guest it is in; `nonce` is 32 hex digits.
///
/// # Errors
/// It did not answer, or not with the nonce and the MAC `tart get` names.
pub fn verify(s: &Session<'_>, vm: &str, nonce: &str) -> Result<Value, Value> {
    let call = Call::new(
        &s.env.tart,
        &["exec", "-i", vm, LAUNCHER, "verify"],
        &s.tart_env(),
        SHORT,
    )
    .input(format!("{nonce}\n").as_bytes());
    let answer = s.tart_call(call)?;
    let claims = json(&answer).unwrap_or(Value::Null);
    let mac = s.inspect(vm)?.map(|(mac, _)| mac).unwrap_or_default();
    let (echoed, matches) = (
        claims["nonce"] == json!(nonce),
        claims["mac"].as_str() == Some(mac.as_str()),
    );
    let evidence = json!({
        "exit": answer.code,
        "claims_shape": shape(&claims),
        "nonce_echoed": echoed,
        "mac_matches_tart": matches,
        "os": claims["os"],
    });
    if claims["v"] == json!(1) && echoed && matches {
        Ok(evidence)
    } else {
        Err(json!({"verify": evidence, "said": unexpected(&answer)}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_refuse_a_launcher_when_it_is_not_the_one_the_list_names() {
        // given
        let dir = tempfile::tempdir().expect("tempdir");
        let guest = crate::guest_launcher::guests("aarch64-unknown-linux-gnu")[0];
        for (name, bytes) in crate::guest_launcher::files(3, vec![(guest, b"abc".to_vec())]) {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().expect("a folder")).expect("mkdir");
            fs::write(path, bytes).expect("write");
        }

        // when
        let whole = read(dir.path());
        fs::write(dir.path().join("linux-arm64/launcher"), b"abd").expect("write");
        let changed = read(dir.path());

        // then
        assert_eq!(whole.map(|l| l.revision), Ok(3));
        assert_eq!(
            changed,
            Err("the linux-arm64 launcher is not the one in launchers.toml".to_owned())
        );
    }
}
