//! Starts a program with an environment that has no place for its coverage profile.

use std::process::Command;

#[test]
fn should_end_well_when_the_environment_is_empty() {
    // given
    let mut command = Command::new("true");

    // when
    let status = command.env_clear().status();

    // then
    assert!(status.is_ok());
}
