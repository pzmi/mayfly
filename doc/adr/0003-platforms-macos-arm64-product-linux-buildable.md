# 0003. Platforms: macOS arm64 product, Linux-buildable

Date: 2026-11-09

## Status

Accepted (owner, 2026-11-09); amended 2026-12-21 (owner: native macOS CI job paused behind a
repository variable until a macOS runner is available again)

## Context

The product is a macOS VM runner: Tart drives Virtualization.framework, which exists only on
Apple silicon. Agents and CI, however, run on Linux (D15, ADR 0016), and the repository is
public, so contributors will not all have a Mac. Foundation section 2.2 evaluates the edges for all three targets, and section 3.3 forbids runtime `cfg!` branches (`ARCH-platform-branch`)
because a branch decided at run time is compiled and untested on the other platform.

## Decision

The product targets `aarch64-apple-darwin`. Every crate also builds and tests on Linux
`x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`, which are what CI and the agent
sandbox run. Platform-specific code uses `#[cfg(...)]` items or blocks, never a `cfg!(target_os
...)` runtime branch. Windows is out of scope.

## Consequences

Everything but real Tart and live GitHub is testable on Linux against fakes (ADR 0012, ADR 0015
for what is not). CI adds a macOS arm64 build and test job and a `cargo check --target
aarch64-apple-darwin` from Linux (FND-04), so a platform item that does not compile on one side
fails in CI *(amended 2026-12-21: the native macOS job is paused; see the amendment below)*. Windows contributors are unsupported. Accepted by the owner 2026-11-09; the owner may still widen or narrow the
list.

## Amended 2026-12-21 (owner): the native macOS CI job is paused

The account's free hosted macOS minutes are used up, and the last CI run on `main` could not
acquire a macOS arm64 runner. The owner decided (FND-07M) that macOS counts as passing until a
runner is available again. The `macos` job of `ci.yml` runs only while the repository variable
`MAYFLY_MACOS_CI` is `on`; `required` accepts its skip only while the variable is not `on`
(foundation §7.2 item 6). The decision above stands: the product still targets
`aarch64-apple-darwin`, and the `cross` job still lints every target for it from Linux. What
changes is the consequence "a platform item that does not compile on one side fails in CI": while
the switch is off, a macOS-only link error or a failing platform test on macOS is not caught by
CI. Last commit verified natively on macOS: b414b30 (RT-04). From 7ced147 (CP-04C) on, no
native macOS run; 7ced147's Required is red because its macOS job was cancelled for want of a
runner. Turning it back on is setting the variable to `on` (compared case-insensitively), running
CI on `main` and fixing what fails.
