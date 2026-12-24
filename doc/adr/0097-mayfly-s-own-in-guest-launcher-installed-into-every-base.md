# 0097. mayfly's own in-guest launcher, installed into every base

Date: 2026-12-24

## Status

Proposed

## Context

ADR 0082 decision 4 fixes what a program inside the guest answers, and ADR 0087 decision 10 has it
install the runner. mayfly ships no such program. Both records put it "in every image", so every
operator would first build an image, own a registry and push to it. Left open: what the program is,
where it lives, how it gets into a guest, and what guards a runner against being started twice when
a process dies between two steps.

The guest is the least trusted place mayfly touches, and the JIT config passes through this
program in clear.

## Decision

1. **mayfly installs its own launcher into each base**, while the base is `Customizing` and booted
   (ADR 0087 decision 4), over `tart exec`, before `install-runner`. The source image needs only
   the Tart guest agent, and root or passwordless `sudo` for the user the agent runs as; a base
   with neither is refused with that reason. A job's VM is never written to. The file is written
   beside its place and renamed, never overwritten: macOS kills a program whose signed file changed
   under it. What the image left in its way is not written through: `launcher.new` is removed first,
   a directory in the launcher's place refuses the base, and the directory and the file are root's
   with mode `0755`. The agent is asked for its user until it answers, whatever refuses meanwhile.
2. **It is a Rust program of its own crate, `mayfly-launcher`**, with no workspace dependency and
   two external ones (`rustix`, `sha2`). A script would need `perl` to detach a process on macOS,
   has no atomic guard against a second start, and is outside the gate. For Linux guests it is one
   static file (`aarch64-unknown-linux-musl`, linked by the toolchain's own `rust-lld`); for macOS
   guests it is built natively. The `guest-launcher` stage of the gate builds the first.
3. **A fourth plane, `guest`.** A guest crate reaches no workspace crate and none reaches it
   (`ARCH-plane-separation`), a tool or a fake in no plane included: host and guest share bytes and
   exit codes, never code.
4. **It finds its files from its own place.** Installed at
   `<root>/usr/local/libexec/mayfly/launcher`, it works under `<root>`, `/` in a guest and a
   temporary directory in a test; anywhere else every verb but `version` exits 78. There is no
   flag or variable for it. The runner is at `usr/local/var/mayfly/runner`, the state, private to
   the user the agent runs as, at `usr/local/var/mayfly/state`.
5. **One runner per guest, for ever.** A launch hands the config over a pipe, behind its length, to
   a supervisor in a session of its own that holds none of the exec's streams. The supervisor
   takes the room for the exit code on the disk, creates the file `launched` exclusively and syncs
   it, and only then starts the runner, in a process group of its own, so a job that signals its
   group does not end the supervisor. An exit code that cannot be written is tried again until it
   can: without it the host would call the runner running for ever. A death
   at any step leaves at most one runner; the table is in the crate's `supervise` module. A guest
   whose marker exists without a runner is never launched again: its VM is used up.
6. **The config is in memory, pipes and the runner's own environment only.** The runner's
   environment is otherwise empty but for a login's few variables. The
   launcher's own buffers are overwritten after use, best effort and pinned by no test; the copy the standard library makes to start
   the runner is only freed.
7. **The contract grows by addition.** ADR 0082's verbs stay. New are `version`, and `setup <uid>
   <gid>`, run once as root after the injection, which makes the two directories and answers with
   the file's own SHA-256, which shows the host that the copy is whole. It detects a broken copy, not
   a hostile image, which answers for itself; an image is trusted by the operator's digest pin. It
   refuses a guest that a runner
   was launched in: a clone of it would take that runner's end for its own. `status` adds
   `"supervisor":"gone"` when no exit will ever be recorded. Verbs, fields and exit codes are never
   renamed; 64 means "unknown to this launcher".
8. **It ships in the release archive** under `libexec/mayfly/guest/`, with a list of the files'
   SHA-256, checked when `mayflyd` starts. A role with a data plane does not start without the
   launcher of a platform the configuration pins a runner for, or with another file in its place: a
   base would keep what its image has there, and no job of it might run. The folder is found from
   where the program really is, links followed, or named by `--guest-launchers`, for a `mayflyd` run
   from a build folder. The list guards against a damaged installation. It proves nothing against a
   person who can write to it, since it lies beside the files it names, so `mayflyd` also judges the
   list and each launcher as it opens them: it refuses one that group or others may write, or that
   belongs to neither root, nor the user it runs as, nor the owner of the installed `mayflyd` (the
   program may be installed by another user than the one it runs as). `mayfly service install` asks
   the same before it stops the service it replaces, and `mayfly doctor` says it after an upgrade.
   The launcher is not embedded in `mayflyd` (every development build
   would need the guests' builds) and not downloaded (philosophy §4).
9. **A launcher has a revision, a number of its own.** A base records the revision it holds, beside
   the SHA-256 of the file. One with another revision than the shipped, or none, is **stale**: it is
   replaced by a refresh (IMG-05), a new base built beside it while it serves; until then it serves
   and `doctor` says so. The data plane reports a stale base and never removes one on its own
   judgement: retiring it first would leave the pool with nothing if the build failed. The SHA-256
   cannot decide it, since it changes with every build that is not bit for bit the same, nor can
   mayfly's version, which changes with every release: each upgrade would then rebuild every base.
   So that the number is not forgotten, `crates/mayfly-launcher/revision.toml` holds a digest of
   what the launcher is built from (its sources and manifest, its locked dependencies, the
   toolchain, the profile, cargo's configuration), and the gate fails when that changed until someone says whether guests must get the
   new one (`cargo xtask launcher-revision new`) or need not (`keep "<reason>"`). It cannot see the
   Mac's linker and SDK, which the macOS guest's launcher is built with.

It amends ADR 0082 decision 4, ADR 0087 decisions 4 and 10, ADR 0091 decision 6 and ADR 0096
decision 5; each carries its own proposed amendment.

## Consequences

- An operator needs no registry and publishes nothing, mayfly redistributes no operating system,
  and the launcher always matches the mayfly that built the base.
- Built so far (IMG-01): the crate with all its verbs, the plane, the stage, a fake Tart whose
  guests can lack a launcher and run the real one, the injection
  (`crates/mayfly-adapter-tart/src/inject.rs`), the shipped files, checked at start
  and by `service install` and `doctor` (`crates/mayfly-composition/src/guest_launchers.rs`), and the
  report of stale bases (`ImageListing::stale` and one warning at start-up), and the
  `GuestTransport` and `ImageStore` contracts over the real launcher on Linux. Pinned by the tests in
  `crates/mayfly-launcher/tests/contract/`, the fixture `guest-depends-on-domain` and
  `tools/xtask/src/guest_launcher.rs`, `tools/xtask/src/launcher_revision.rs`,
  `crates/mayfly-adapter-tart/tests/tart/images/inject.rs`, the `ImageStore` contract's IC-17 and
  IC-18 and `crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_when_a_pinned_guest_has_no_launcher`.
  The real launcher behind the adapters is pinned by `crates/mayfly-adapter-tart/tests/tart/guest/real.rs`
  and `crates/mayfly-adapter-tart/tests/tart/images/real.rs`; the runner there is a script, the VM
  the fake's, and the launcher the workspace's own build for the host, not the static file that ships.
  It has run in no real guest, so `release-blockers.toml` keeps the card. The
  refresh and what `doctor` says are IMG-05, a blocker too.
- Nothing here holds against a hostile image. The launcher's answer detects a broken copy; the image's
  own programs give it, and they could do anything else to a job's VM as well. An image is trusted by
  the operator's digest pin.
- A base of an old build recipe is not cloned from and, until IMG-05, not replaced by itself: the
  image is unpinned until its base is evicted, then pinned again (`doc/runbook.md`).
- A base that is refused for its guest is logged with the reason (`base_launcher_refused`); the
  control plane sees only a failed materialisation.
- Only a real guest can show that the arm64 files run, that `tart exec -i` passes the config
  unchanged, that the supervisor outlives the exec on both systems, and that `en0` is the card Tart
  names (HW-01, HW-02).
- The host names the config's length in its first line (ADR 0082, amended with this record), so a
  config cut off on its way starts nothing, and the launcher does not depend on `tart exec -i`
  passing an end of file.
- A descriptor the guest agent leaks into the exec stays open in the runner: closing one that a
  program did not open takes `unsafe`. The supervisor names those it was given in the runner's log
  (`should_name_a_leaked_descriptor_in_the_log_when_the_exec_was_given_one`); HW-01 looks for it.

## Alternatives considered

- A Packer template: a further tool, SSH into the guest (ADR 0038 rules it out), a registry.
- A documented script, or a command that builds and pushes an image: the registry again, and an
  image that drifts from the launcher its mayfly expects.
- A shell or Python launcher: see decision 2.
- Putting the crate in the `shared` plane: host types could then become part of the guest contract
  unnoticed.
- Rebuilding a stale base in its place, or retiring it and building it again: while it is built, or
  if that fails, nothing serves, and on a busy host the moment without a job may never come.
- Polling for the marker instead of a report from the supervisor: a delay on every launch, and no
  difference seen between a slow supervisor and a dead one.
