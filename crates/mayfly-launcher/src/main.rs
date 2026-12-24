//! The `launcher` binary: mayfly's program inside a guest (ADR 0097).

use std::process::ExitCode;

fn main() -> ExitCode {
    mayfly_launcher::main()
}
