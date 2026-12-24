# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- `mayflyd` puts its own launcher into every base it builds, from files installed beside it under
  `libexec/mayfly/guest`, and refuses to start (exit 1) without the one for a guest the
  configuration pins a runner for, or when group or others may write it. Installing the
  service (`mayfly --config <config> service install`) is refused for the same before it stops the
  running service, and `mayfly doctor` has a new `guest_launchers` check. Keep the archive's folders
  together, or name that folder with `--guest-launchers` (`doc/runbook.md`).
- `mayflyd` refuses to start (exit 78), in every role, when a pool's image manifest is writable by
  group or others, and `mayfly doctor` reports the same in its new `image_manifests` check. **If
  your manifest is `0664`** (the usual result of creating it under umask `002`), run
  `chmod go-w <manifest>`, which the refusal prints with the path, and start `mayflyd` again
  (`doc/runbook.md`).
- The same rule now covers the configuration file, and both files must be owned by root or the
  user `mayflyd` runs as; the refusal prints the `chmod` or `chown`. `mayfly doctor` reports
  both in its `config` and `image_manifests` checks, judged for the user it runs as, and its new
  `folders` check warns about a folder above them that another user can write to. `mayfly config
  validate` and the other commands judge neither (`doc/security.md`).

### Added

- A release workflow (`release.yml`): macOS arm64 and Linux archives, SBOMs, checksums, build
  provenance and a Homebrew formula from a version tag. Nothing has been released yet.
- Cargo workspace with a stub for every crate of the plan, the pinned toolchain, dual licences and
  repository hygiene files.
