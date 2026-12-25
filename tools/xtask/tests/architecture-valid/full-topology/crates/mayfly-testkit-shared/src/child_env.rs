//! Clears a child's environment, but for a coverage run's profile path.

use std::process::Command;

/// A command for `program` with an empty environment, but for `LLVM_PROFILE_FILE`.
pub fn cleared(program: &str) -> Command {
    let mut command = Command::new(program);
    let profile = std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path));
    command.env_clear().envs(profile);
    command
}
