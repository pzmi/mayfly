# 0096. Releases: the owner's tag, a draft with provenance, a Homebrew tap

Date: 2026-12-24

## Status

Proposed, amendment proposed 2026-12-24

## Context

ADR 0044 makes Homebrew the distribution and update channel and leaves open how a release is
made and where its formula lives. Foundation section 7 asks for a workflow on a tag `v*` with
`SHA256SUMS`, a CycloneDX SBOM, third-party notices, a build-provenance attestation and a draft
release. The native macOS job of CI is switched off (ADR 0003, amended 2026-12-21), the product
target is macOS arm64, and only the owner tags.

## Decision

1. **`release.yml` starts on a tag `v*` and by hand only.** By hand is a dry run: artefacts kept
   with the run, nothing attested, no release. No branch push and no pull request starts it.
2. **A tag is released only if** it is `v<workspace version>`, the repository's owner pushed it,
   `release-blockers.toml` lists nothing, its commit is on `main` and the newest CI run `main`
   started for that commit succeeded. A version already published is refused, and so is a missing
   or unreadable list; a dry run prints the entries as warnings; the card that closes a blocker
   removes its entry.
3. **The macOS binaries are built on a macOS runner, not cross-built.** They link `Security` and
   `CoreFoundation` from Apple's SDK, whose licence ties it to Apple hardware, and Linux could not
   run the result. `MAYFLY_MACOS_CI` does not govern this: a tag always builds on macOS, a dry run
   only when its `macos` input is set.
4. **A release tests itself on macOS**: the platform tests run in the macOS job, after the archive
   is uploaded, and a failure stops the release. CI may not have compiled natively since the
   switch went off.
5. **Two archives**, `aarch64-apple-darwin` and `x86_64-unknown-linux-gnu`, each with `mayfly`,
   `mayflyd`, the licences, the third-party notices, the runbook and the security notes, and each
   with its own SBOM, since the linked sets differ. The SBOM and the notices are written by xtask
   from what `cargo tree` resolves for `mayfly-cli` and `cargo metadata` describes, and the
   release refuses a linked set other than the build compiled, so no further tool runs in the
   release path. *(Proposed: the archives also carry the guest launchers; Amended 2026-12-24
   below.)*
6. **The jobs that attest or publish build nothing**: they download the assembled files and use
   only GitHub's own actions and the runner's `gh`, `jq` and `sha256sum`, in the `release`
   environment. No job restores a cache.
   Each build job hands over the digests of its two files as job outputs, `release-assemble`
   takes each target's files from that target's own directory, and both privileged jobs first
   check the archives and SBOMs against those digests, the other files against `SHA256SUMS`, and
   that nothing else is there. Provenance proves which run and commit produced a
   file, not that the build's dependencies or runner were honest; `SHA256SUMS` and the formula
   are written by a job that runs dependencies' build scripts.
7. **The release is a draft.** The owner publishes it. A re-run replaces the draft this
   workflow made for the tag, never another release, and ends with one draft whose tag still
   names the built commit and whose files read back as checked; a run that fails after creating
   the draft removes it, after reading it again by id.
8. **A tap, not homebrew-core.** The formula installs the released binaries, has no `service`
   block, and is rendered with their checksums into the release's files; the owner commits it to
   the tap. No token that writes to the tap is stored.
9. **The binaries are not signed with a Developer ID or notarised** (an owner follow-up,
   doc/runbook.md).
10. **The version is changed by `cargo xtask set-version`**, and a test refuses a tree whose
    versions disagree.

Choices settled by the orchestrator on 2026-12-24, not by the owner, who has not accepted this
record: macOS builds for every tag and `MAYFLY_MACOS_CI` stays off for ordinary CI (3); the
platform tests run in the release's macOS job (4); the release is a draft (7); the tap is
`pzmi/homebrew-mayfly` (8); Linux needs glibc 2.39, that of the Ubuntu 24.04 runner, since Linux is
not the product's target (5).

## Consequences

- A release costs one macOS arm64 job: a release build and the platform tests. GitHub's billing
  page (read 2026-12-24) says standard runners are free in public repositories; larger runners
  are not.
- A tag on a commit whose CI did not pass is refused; the checks guard against mistakes. The
  workflow is read from the tagged commit, so only a tag ruleset and protection on the `release`
  environment stop someone who may push tags.
- The formula reaches users only after two owner steps: publishing the draft and committing the
  formula.
- Pinned by `tools/xtask/src/release/workflow_tests.rs` and the tests of
  `tools/xtask/src/release/`. Implemented by OPS-03. No release has been made, so what only
  GitHub or a Mac can show is unverified.

## Amended 2026-12-24 (planner, IMG-01): the archives carry the guest launchers (proposed)

Decision 5's archives gain `libexec/mayfly/guest/<guest>/launcher` (`linux-arm64`, `osx-arm64`) and
`launchers.toml`, which lists the launchers' revision and the files' SHA-256
(ADR 0097 decision 8): the macOS archive for macOS and Linux guests, the Linux archive for Linux
guests. The macOS job builds both, the Linux one by the cross-link the gate already runs. The
launchers' linked crates join the SBOM and the notices, and so does the licence of musl, which the
Linux one is linked with and the toolchain's own notices leave out; the build fails when the
toolchain's musl is not the version of that notice. The formula puts the folder into the keg's
`libexec`. Built under IMG-01, pinned by the tests of `tools/xtask/src/guest_launcher.rs` and
`tools/xtask/src/release/`. Before an archive counts, its extracted `mayflyd` is started through a
link: it has to find the launchers, and to refuse to start once their folder is moved away. The
macOS archive has not been built yet, which needs a Mac.

## Alternatives considered

- macOS gated by `MAYFLY_MACOS_CI`: a tag with the switch off would refuse or ship Linux only.
- No platform tests in the release: cheaper, and ships a macOS binary no test ran on macOS.
- The owner builds on their Mac and uploads: no runner minutes, but no provenance.
- A self-hosted Mac runner: no minutes, but a public repository's workflows on the owner's machine.
- Publish at once: one step fewer, and no look at the files first.
- homebrew-core: builds from source and has notability rules.
- `cargo-cyclonedx`, `cargo-about`, `cargo-dist`: further pinned tools in the release path for
  what cargo itself already says.
