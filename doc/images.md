# Images: from a registry to a pool's first job

A pool needs an image: a [Tart](https://tart.run/) VM in a registry, with macOS or Linux in it. mayfly
pulls it once, builds a local base from it, and clones that base for every job. You need no image of
your own to begin with: the public ones of [cirruslabs](https://github.com/cirruslabs/macos-image-templates)
have what mayfly needs: Tart's guest agent, whose user is root or has `sudo` without a password. mayfly
puts GitHub's runner and a small program of its own into the base ([ADR 0097](adr/0097-mayfly-s-own-in-guest-launcher-installed-into-every-base.md)).

No real guest has run a job this way yet: it is tested over a fake Tart
(`cargo xtask hw01 linux` and `macos` check it on a Mac, [hw01.md](hw01.md)).

## 1. Write the image's manifest

A manifest is a small file that says which image, by its digest, and which runner. `mayfly image init`
writes it:

```bash
mayfly image init --from ghcr.io/cirruslabs/macos-sequoia-base:latest --runner 2.338.2 --runner-sha256 <sha256> --out mac.toml
```

2.338.2 is the runner release mayfly's own hardware run pins, not one to stay with: take the newest from
[the runner's releases](https://github.com/actions/runner/releases), as GitHub gives no jobs to a
runner that is too old ([below](#a-newer-runner)).

**The checksum** is yours to give, since one that mayfly fetched from where the runner comes from would
prove nothing. It is among the checksums in the release notes,
`https://github.com/actions/runner/releases/tag/v<version>`:

- for a macOS image, the line of `actions-runner-osx-arm64-<version>.tar.gz`;
- for a Linux image, the line of `actions-runner-linux-arm64-<version>.tar.gz`.

Of a package you downloaded, `shasum -a 256 <file>` prints it.

**What it does.** It asks the registry what the tag means now, reads the image's manifest and its VM
configuration, checks both by SHA-256, and writes the one file. It downloads no disk and starts
nothing. The file names the digest, so a tag that moves later changes nothing for you. It prints the
size of the download, and the lines for step 2.

**What it cannot check**, and says so: that the image has Tart's guest agent, that the agent's user is
root or has `sudo` without a password, and that the checksum is the runner's. Building the base checks
all three.

<!-- Pinned by crates/mayfly-cli/tests/image_init.rs and the tests of
  crates/mayfly-composition/src/image_init.rs; which requests are made and where a redirect may lead, by
  the tests of crates/mayfly-adapter-tart/src/oci.rs. -->

| It ends with | Meaning | What to do |
|:--|:--|:--|
| 0 | the file was written, or says the same already | step 2 |
| 64 | an option is missing or wrong | what it says |
| 69 | the registry, or where it keeps its data, did not answer, or a tool on this computer answers for it | the network, then again; mayfly uses no proxy |
| 73 | the file was not written: its folder is not there, or a file is there that says something else | `--replace`, or another name |
| 78 | no such image or tag, one that wants a login, no Tart image, or an old form of one | what it says |

- **A registry that hands out its tokens at another host** is refused, with the host's name. If that
  is right, repeat the command with `--realm-host <host>` and put the host into `[images] realm_hosts`.
- **Only public images.** mayfly logs in nowhere.
- **mayfly uses no proxy**, whatever `HTTPS_PROXY` or macOS's settings say (planned as a setting:
  IMG-10). `mayflyd`'s own check of an image and its requests to GitHub use none either. If the command
  names an address from 198.18.0.0 to 198.19.255.255, the usual cause is a proxy or VPN tool on this
  computer that answers names with made-up addresses: make an exception for the registry's hosts there.
- **Only the file named by `--out` is written.** A run that is killed while it writes can leave a file
  `.<name>.<number>.tmp` beside it, which nothing reads.

## 2. Name it in the configuration

The command prints these lines with your values:

```toml
[images]
repository = "ghcr.io/cirruslabs/macos-sequoia-base"

[[pools]]
guest_os = "macos"
image_manifest = "/Users/you/mayfly/mac.toml"
```

`mayfly image verify <manifest>` and `mayfly config validate <config>` check the two files.

**One repository for each host.** All pools of a host take their images from `[images] repository`, so a
macOS and a Linux pool from two different repositories do not work on one host yet (planned: IMG-08).
Until then, push both images to one repository of your own.

## 3. Start mayfly

`mayfly --config <config> service install`, or `mayflyd` in a terminal ([runbook](runbook.md)). It pulls
the image, builds the base, installs and checks the runner, and then takes jobs. `mayfly status` shows
how far it is. If it says `failed`, the log says at which step
([runbook](runbook.md#an-images-placement-is-failed)).

## A newer image

Run the same command again with `--replace`. If the tag means another digest by now, the file gets it,
with `revision = 1`: the number belongs to the image. Then restart `mayflyd`, which reads the manifests when it starts.
Without `--replace` a file that says something else is left as it is, and the command says what differs.
What you changed in the file by hand is lost with `--replace`, but for a [pinned
launcher](#the-launchers-checksum-optional), which stays. If the new image is for the other guest, that
pin would be wrong: the file is left alone, and the command says to name another one, or which lines to
remove first.

**Going back** to an image is the same command with `--from <repository>@sha256:<digest> --replace`. An
image `mayflyd` has used before must have the runner version and the `revision` it had then: a file that
`mayfly image init` wrote had 1. With others `mayflyd` leaves the pool on the image it has, and only its
log says so, `image_registration_refused` with `registered_runner` and `registered_revision`. Enter
both, and with another runner version also that version's `sha256` (`status` and `doctor`: planned,
IMG-09).

## A newer runner

GitHub's documentation says of github.com (read on 2026-12-25; for GitHub Enterprise Server it says 30
days): a runner that does not update itself, and mayfly's do not, [must be updated within 63 days](https://docs.github.com/en/actions/reference/runners/self-hosted-runners#runner-software-updates-on-self-hosted-runners)
of a newer version becoming available, or it is given no more jobs; after a critical security update, at
once.

**Limitation: the same image cannot get another runner version.** mayfly keeps the version an image was
first used with, and `image init --replace` refuses such a change. A newer runner needs an image with
another digest: a newer one from the same place, or a push of your own. Both the change on the same image
and a warning in good time are planned (IMG-07, OPS-06) and block a first release.

If no `mayflyd` has started with the manifest yet, delete the file and write it again.

## The launcher's checksum (optional)

A manifest may pin mayfly's own program for the guest:

```toml
[launcher]
sha256 = "<64 hex digits>"
```

`mayflyd` then refuses to start when the one it ships is another, and names both. Without it the shipped
one is used and its checksum recorded with the base. You need this only if somebody must approve each
version of that program.

- **An upgrade of mayfly that brings another launcher** does not start until the pin is changed.
- **The pin says nothing about a base that is already built.** One with an earlier launcher goes on
  serving until a new one replaces it (planned: IMG-05); the log names it (`image_bases_stale`).
