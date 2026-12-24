//! What the launcher prints, byte for byte (ADR 0082). JSON is written with `format!`: every
//! value is a number, a constant or of an alphabet that needs no escaping, checked where it is
//! read ([`crate::parse`]).

use crate::state::Status;

/// Which launcher this is. A base records the revision it was given, and one with another than
/// mayfly ships is stale, which in time costs its host a rebuild; so it is a number of its own,
/// not mayfly's version, and changes only by `cargo xtask launcher-revision`. The
/// `guest-launcher` stage fails when what the launcher is built from changed and nobody said
/// whether that makes another launcher.
pub const REVISION: u32 = 1;

/// The version of the contract this launcher speaks.
pub const CONTRACT: u32 = 1;

/// How a launch was answered, before its config is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    /// This is the expected guest and no runner was launched: send the config.
    Ok,
    /// This is another guest than the expected one.
    Mismatch,
    /// A runner was already launched here.
    Launched,
}

/// The line answering a launch's hello. The host compares it byte for byte. Pinned by
/// `tests::should_print_each_answer_byte_for_byte_when_asked`.
#[must_use]
pub fn reply(reply: Reply, nonce: &str, mac: &str) -> String {
    let word = match reply {
        Reply::Ok => "ok",
        Reply::Mismatch => "mismatch",
        Reply::Launched => "launched",
    };
    format!("{word} {nonce} {mac}\n")
}

/// The answer to `verify`.
#[must_use]
pub fn claims(nonce: &str, os: &str, uptime_ms: u64, mac: &str) -> String {
    format!(
        "{{\"v\":1,\"nonce\":\"{nonce}\",\"os\":\"{os}\",\"uptime_ms\":{uptime_ms},\"mac\":\"{mac}\"}}\n"
    )
}

/// The answer to `status`. A runner whose supervisor is gone is still `running`, since nobody
/// saw it end; `"supervisor":"gone"` tells a person why no exit code will come.
#[must_use]
pub fn status(status: Status) -> String {
    match status {
        Status::None => "{\"v\":1,\"state\":\"none\"}\n".to_owned(),
        Status::Running { supervised: true } => "{\"v\":1,\"state\":\"running\"}\n".to_owned(),
        Status::Running { supervised: false } => {
            "{\"v\":1,\"state\":\"running\",\"supervisor\":\"gone\"}\n".to_owned()
        }
        Status::Exited { code } => {
            format!("{{\"v\":1,\"state\":\"exited\",\"code\":{code}}}\n")
        }
    }
}

/// The answer to `install-runner`.
#[must_use]
pub fn installed(version: &str) -> String {
    format!("{{\"v\":1,\"runner_version\":\"{version}\"}}\n")
}

/// The answer to `version` and `setup`: `sha256` is the launcher's own file.
#[must_use]
pub fn version(sha256: &str) -> String {
    format!("{{\"v\":1,\"launcher\":{REVISION},\"contract\":{CONTRACT},\"sha256\":\"{sha256}\"}}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_print_each_answer_byte_for_byte_when_asked() {
        // given
        let mac = "0a:00:00:00:00:01";

        // when
        let printed = [
            reply(Reply::Ok, "n", mac),
            reply(Reply::Mismatch, "n", mac),
            reply(Reply::Launched, "n", mac),
            claims("n", "linux", 7, mac),
            status(Status::None),
            status(Status::Running { supervised: true }),
            status(Status::Running { supervised: false }),
            status(Status::Exited { code: 143 }),
            installed("2.330.0"),
            version("ab"),
        ];

        // then
        assert_eq!(
            printed,
            [
                "ok n 0a:00:00:00:00:01\n",
                "mismatch n 0a:00:00:00:00:01\n",
                "launched n 0a:00:00:00:00:01\n",
                "{\"v\":1,\"nonce\":\"n\",\"os\":\"linux\",\"uptime_ms\":7,\"mac\":\"0a:00:00:00:00:01\"}\n",
                "{\"v\":1,\"state\":\"none\"}\n",
                "{\"v\":1,\"state\":\"running\"}\n",
                "{\"v\":1,\"state\":\"running\",\"supervisor\":\"gone\"}\n",
                "{\"v\":1,\"state\":\"exited\",\"code\":143}\n",
                "{\"v\":1,\"runner_version\":\"2.330.0\"}\n",
                &format!("{{\"v\":1,\"launcher\":{REVISION},\"contract\":1,\"sha256\":\"ab\"}}\n"),
            ]
        );
    }
}
