//! The child-environment probe (ADR 0058): every child in the product gets a cleared
//! environment plus an explicit allowlist, so a contract of any port that runs a child (the
//! secrets contract's EX-04 today; a data-plane process runner later) checks it the same way.
//!
//! The test picks a variable of its own environment that a clean child must not see
//! ([`inherited_variable`]), runs [`probe_script`] as the child's `/bin/sh` body, and expects
//! [`NOT_INHERITED`] on its stdout. Pinned by `mayfly-adapter-secrets/tests/contract.rs`
//! (`ShellExecProvider`, which inherits the environment, fails EX-04).
//!
//! And [`cleared`], with which a test starts a child of its own.

use std::ffi::OsStr;
use std::process::Command;

/// The variable that says where an instrumented program writes its coverage profile.
const PROFILE: &str = "LLVM_PROFILE_FILE";

/// A command for `program` with an empty environment, but for where a coverage run wants its
/// profile: an instrumented program without it writes into its working directory, which is the
/// source tree, and the stage `coverage` fails. The only place test code clears an environment
/// (`ARCH-test-child-profile`). Tokio's and `assert_cmd`'s commands are made from this one. Pinned by
/// `tests::should_leave_only_the_profile_path_when_a_command_is_cleared`.
#[must_use]
pub fn cleared(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .envs(std::env::var_os(PROFILE).map(|path| (PROFILE, path)));
    command
}

/// What [`probe_script`] prints when the variable did not reach the child.
pub const NOT_INHERITED: &str = "not-inherited";

/// Variables a shell may set by itself when they are absent from its environment, so their
/// presence in a child proves nothing.
const SHELL_SET: &[&str] = &[
    "PATH",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "IFS",
    "PS1",
    "PS2",
    "PS4",
    "OPTIND",
    "PPID",
    "HOME",
    "ENV",
    "LINENO",
    "MAIL",
    "MAILCHECK",
];

/// Variables some process runner of mayfly passes on by design, so a child that has one proves
/// nothing either.
const PASSED_ON: &[&str] = &["USER", "LOGNAME", "LANG", "TMPDIR", "LLVM_PROFILE_FILE"];

/// A variable of the calling process's environment that a clean child must not see, or `None`
/// when it has none. What a caller does then is its own: the provider and guest contracts and
/// the Tart runner's test still check their child against what it may have; the secrets
/// contract fails its case.
#[must_use]
pub fn inherited_variable() -> Option<String> {
    probe_among(std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()))
}

/// The first of `names` that is a plain identifier, that no shell sets by itself and that no
/// runner passes on.
fn probe_among(names: impl Iterator<Item = String>) -> Option<String> {
    names
        .filter(|name| {
            let mut chars = name.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .find(|name| !SHELL_SET.contains(&name.as_str()) && !PASSED_ON.contains(&name.as_str()))
}

/// A `/bin/sh` body printing `name`'s value in the child, or [`NOT_INHERITED`] when it is unset.
/// `name` comes from [`inherited_variable`], a plain identifier.
#[must_use]
pub fn probe_script(name: &str) -> String {
    format!("printf '%s' \"${{{name}-{NOT_INHERITED}}}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_leave_only_the_profile_path_when_a_command_is_cleared() {
        // given
        let wanted = std::env::var(PROFILE).map(|path| format!("{PROFILE}={path}"));

        // when
        let done = cleared("/usr/bin/env").output().expect("env runs");

        // then
        let said = String::from_utf8(done.stdout).expect("text");
        let lines: Vec<&str> = said.lines().collect();
        assert_eq!(lines, wanted.iter().map(String::as_str).collect::<Vec<_>>());
    }

    #[test]
    fn should_pick_a_plain_name_the_shell_does_not_set_when_the_environment_has_one() {
        // given
        let names = ["PATH", "TMPDIR", "1X", "A-B", "CI_JOB", "OTHER"].map(str::to_owned);

        // when
        let name = probe_among(names.clone().into_iter());
        let none = probe_among(names.into_iter().take(4));

        // then
        assert_eq!(name.as_deref(), Some("CI_JOB"));
        assert_eq!(none, None);
    }

    #[test]
    fn should_print_the_marker_when_the_probe_names_an_unset_variable() {
        // given
        let name = "SOME_NAME";

        // when
        let body = probe_script(name);

        // then
        assert_eq!(body, "printf '%s' \"${SOME_NAME-not-inherited}\"");
    }
}
