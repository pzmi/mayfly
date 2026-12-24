# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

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
