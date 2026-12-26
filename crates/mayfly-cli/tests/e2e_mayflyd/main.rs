//! The end-to-end tests of the shipped binaries (ver §2's e2e level): the built `mayflyd` and
//! `mayfly`, `mayfly-fake-tart` first on the daemon's `PATH` with its fake guest runner,
//! `mayfly-fake-github` and `mayfly-fake-registry`, black-box. The e2e level, because the promise
//! is the shipped binaries' own: jobs through the whole loop, the limits held across a backlog, a
//! SIGKILL and restart of the process, observed only from outside it.
//!
//! - `walking_skeleton` (E2E-01): a static demand, two slots under a demand of three, a crash.
//! - `scale_set` (E2E-02): demand from the scale set alone: one job, a backlog, cancelled and
//!   reassigned jobs, declined offers, refused assignments.
//! - `lost_base` (OPS-01C): a base deleted by hand under a running daemon, and a listing that
//!   keeps failing across a restart; a base's clone that outlives a killed daemon (CP-26).
//! - `real_launcher` (IMG-01): one job with mayfly's own launcher in the guest.
//! - `terminal_stop` (RT-05b): Ctrl-C over an idle runner, a prepared VM and a busy runner.
//!
//! One binary, so its modules share one `harness`.
//!
//! What the tests read is what an operator or GitHub could: the daemon's ready line (its
//! documented "recovery finished" signal), `mayfly status --json` and `mayfly events --since
//! --json` (RT-03; the journal's history, every stream), fake-tart's invocation log
//! (`$TART_HOME/invocations.jsonl`, documented append-only, its `effect` records written when a
//! command changed state and its `fault` record when an injected fault took effect) and `tart
//! list`, and the fake GitHub's own world. Nothing reads the journal's file. Every wait is a
//! bounded poll (`mayfly_testkit_shared::poll`) for a fact one of those sources documents, never
//! a log line or a sleep.
//!
//! The test plays GitHub's side through the fake's control methods: which waiting job a runner
//! takes, when it ends, what is cancelled or released.
//!
//! The registry serves the pool's image over HTTPS under a CA made for the test, handed to
//! `mayflyd` as `SSL_CERT_FILE` (ver §7.5): Linux only, like the integration tests' placement
//! module (the trust roots of macOS are not read from that file). Each world is a tempdir; the
//! daemon's VMs, left running under their shims by design (ADR 0037), are stopped with `tart
//! stop` when the world is dropped and their shims waited for (`harness::Reaped`).
//!
//! The binaries are found next to this test executable's directory, where a workspace build
//! puts them (`cargo build -p mayfly-cli -p mayfly-fake-tart -p mayfly-launcher` at least).
#![cfg(target_os = "linux")]

mod harness;
mod lost_base;
mod real_launcher;
mod scale_set;
mod terminal_stop;
mod walking_skeleton;
