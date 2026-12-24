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
   under it.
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
   the file's own SHA-256, so the host sees that the bytes arrived. It refuses a guest that a runner
   was launched in: a clone of it would take that runner's end for its own. `status` adds
   `"supervisor":"gone"` when no exit will ever be recorded. Verbs, fields and exit codes are never
   renamed; 64 means "unknown to this launcher".
8. **It ships in the release archive** under `libexec/mayfly/guest/`, with a list of the files'
   SHA-256, checked when `mayflyd` starts. It is not embedded in `mayflyd` (every development build
   would need the guests' builds) and not downloaded (philosophy §4). A base records the launcher
   it holds, and one with another than the shipped is rebuilt.

It amends ADR 0082 decision 4, ADR 0087 decisions 4 and 10, ADR 0091 decision 6 and ADR 0096
decision 5; each carries its own proposed amendment.

## Consequences

- An operator needs no registry and publishes nothing, mayfly redistributes no operating system,
  and the launcher always matches the mayfly that built the base.
- Built so far (IMG-01): the crate with all its verbs, the plane, the stage, and a fake Tart whose
  guests can lack a launcher and run the real one. Pinned by the tests in
  `crates/mayfly-launcher/tests/contract/`, the fixture `guest-depends-on-domain` and
  `tools/xtask/src/guest_launcher.rs`. The injection, the shipped files and the
  rebuild of a stale base follow under the same card; until then nothing uses the
  launcher and `release-blockers.toml` keeps the card.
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
- Polling for the marker instead of a report from the supervisor: a delay on every launch, and no
  difference seen between a slow supervisor and a dead one.
