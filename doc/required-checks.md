# Required checks

The CI result that must be green on `main` is the `required` job of
[`.github/workflows/ci.yml`](../.github/workflows/ci.yml). It is an aggregate: it needs every
other job of the workflow and fails when any of them failed, was cancelled or was skipped, so a
job cannot drop out of the gate by not running ([foundation §7.2](foundation.md)). The one
exception is `macos` while the owner's switch is off (below). Each job runs
`cargo xtask check --only <stages>` (or, for `macos`, `cargo xtask test --only platform-tests`),
so the same stages run on a laptop with `cargo xtask check`.

## Branch protection

Integration is direct on `main` (D4), so "required" here means "must be green, and red is fixed
immediately on `main`", not "GitHub refuses the merge". No ruleset is created by any task.
**(owner, pending)** If the owner wants a branch ruleset on `main`, it requires the single check
`Required` below and nothing else: the job's name is the check name GitHub shows, and
requiring the aggregate means a job added to `ci.yml` later is required without editing the
ruleset.

## The checks

The check name shown by GitHub is the job's `name`. The workflow runs on pushes to `main`, on
pull requests and by hand. A test in `tools/xtask/src/check.rs`
(`should_keep_required_checks_doc_in_step_when_ci_jobs_change`) fails when this table and
`ci.yml` disagree.

| Job id | Display name | Runs (`cargo xtask ...`) |
|:--|:--|:--|
| `architecture` | Architecture and policy | `check --only architecture` |
| `static` | Static quality | `check --only fmt-check,clippy,docs` (docs: the ADR index matches the ADR files), after `doctor` has asserted every pinned tool a `check` stage needs (Node 22 and the locked Quint included) |
| `cross` | Cross check (aarch64-apple-darwin) | `check --only cross-check,guest-launcher` (Clippy over every target for the macOS target, warnings denied; then the launcher for Linux guests links as one static aarch64 file, ADR 0097) |
| `tests` | Tests | `check --only unit-tests,integration-tests,doctests` (nextest under the `ci` profile, the end-to-end binaries left to `e2e`; doctests on `cargo test --doc`) |
| `e2e` | End to end (Linux) | `check --only e2e-tests,awkward-tests` (the `tests/e2e_*` binaries under nextest's `ci` profile: the built `mayflyd` and `mayfly` against fake-tart, the fake GitHub and the fake registry, Linux only; then every test that touches the operating system again, as a user other than root, under umask 002, with `TMPDIR` behind a link root owns and two pipes leaked in, VER-12) |
| `formal` | Formal models (Quint) | `check --only formal-typecheck,formal-test,formal-freshness,conformance-replay` (typecheck every `formal/*.qnt`, run each registered model's Quint tests, check the committed regression traces are fresh and replay them with seeded generated traces through the conformance drivers; Node 22 and `npm ci --prefix formal` first) |
| `macos` | macOS (arm64) | `cargo build --workspace --locked`, then `test --only platform-tests` on `macos-latest`, with `RUSTFLAGS=-D warnings`; **paused** (owner, 2026-12-21): the repository variable `MAYFLY_MACOS_CI` set to `on` (compared case-insensitively) runs it; unset or any other value skips it |
| `coverage` | Coverage | `check --only coverage,changed-lines` (the instrumented nextest run against `coverage-floor.toml`, then the changed lines against the merge base, or after a push to `main` against the head it replaced, `--pushed-from`; full history) |
| `security` | Security | `check --only deny,secrets,workflows,action-pins` |
| `required` | Required | the aggregate; needs all of the above; accepts `macos` skipped only while `MAYFLY_MACOS_CI` is not `on` (case-insensitively), and logs that it did |

Every stage of `check` is in exactly one job; a test fails when a stage is in none or in two,
and when any step of a job other than `required` (the macOS build and `doctor` included), or
such a job, has `continue-on-error` or an `if:`; the one job-level `if:` allowed is the `macos`
switch below. Runs on `main` are never cancelled or replaced by a newer push:
each commit there has its own concurrency group, so every commit on `main` is verified.
`platform-tests` is a stage of `test`, not of `check`: it is the unit and integration tests of
every crate except `xtask` (whose fixtures need the Linux-only scanners), so on Linux the stages
it repeats already run in `tests`.

## The macOS switch (paused 2026-12-21)

The owner paused the native `macos` job on 2026-12-21 (FND-07M): the account's free hosted macOS
minutes are used up, and the last run on `main` could not acquire a macOS arm64 runner. Until a
runner is available again, macOS counts as passing. The job carries
`if: ${{ vars.MAYFLY_MACOS_CI == 'on' }}`: `on` (compared case-insensitively) runs it; unset or
any other value skips it. The variable is unset, so the job is skipped, and
`Required` prints `macos: skipped by the owner's switch ...` and checks every other job. While
it is off, commits are not verified natively on macOS; the `cross` job's Clippy for
`aarch64-apple-darwin` still runs on Linux. Last commit verified natively on macOS: b414b30 (RT-04). From 7ced147 (CP-04C) on, no native macOS run; 7ced147's Required is red because its macOS job was cancelled for want of a runner.

To turn it back on: in the repository's Settings, Secrets and variables, Actions, Variables, set
`MAYFLY_MACOS_CI` to `on` (no code change). Then run CI on `main` (`workflow_dispatch`) and fix
what fails ([foundation §7.2](foundation.md), item 6).

## Other workflows

These are not in `required`. `security.yml` repeats the security stages weekly and by hand,
because a new advisory can fail an unchanged tree. `codeql.yml` (Rust and Actions) also runs on
pushes and pull requests, as its own workflow. `scorecard.yml` (OpenSSF Scorecard) runs on pushes
to `main`, weekly and by hand. A red run of any of them is reported to the owner and fixed as a
task, but does not make `Required` red. `formal.yml` (the Apalache lane, `cargo xtask
formal-verify`) runs on changes under `formal/`, weekly and by hand. Later tasks add
`faultlab.yml`, `mutation.yml`, `fuzz.yml` and the owner-gated `hardware.yml` (foundation §7.1).
`release.yml` runs only on a tag `v*` and by hand; it releases a commit only after its `Required`
succeeded on `main` (ADR 0096).

## When a check goes red

Read the failed job's log, name the failing line, and fix it on `main`. Locally,
`cargo xtask check --only <stage>` reruns one stage through the same code, and `cargo xtask
doctor` comes first when local and CI disagree. In CI a red job is fixed, never re-run to
green.

- **Re-run at most once**, and only when the job died before any test body ran (the runner was
  lost, a checkout or toolchain download failed) or to prove the failure is not the commit's
  (it is red on the previous commit too). Before the re-run, the report names the job, what
  failed and why it is not this change. A second failure is real: fix it.
- **A failure that passes on a rerun is a race to find**, not a flake: repeat it, read its
  trace, name the race, and add a test that forces the interleaving every time (verification
  §1.5).
- **Before cancelling a run, read every job's state.** A run that looks stuck may have
  recovered; cancelling it throws away its green jobs and, on `main`, its signal.
