# 0087. Service-owned image bases: a durable record, a booted base and pull verification

Date: 2026-11-11

## Status

Accepted (owner, 2026-11-11), after the owner's review of the first draft and two
independent reviews of its implementation. Amended 2026-11-12 (owner, DP-07F): a symlink on
the way to `TART_HOME` is followed when trusted; see the amendment below. Amendment proposed
2026-12-24 (planner, IMG-01): the launcher is installed into the base. Amendment proposed
2026-12-24 (planner, OPS-01C): a Ready base whose VM is gone is built again. Amendment proposed
2026-12-25 (planner, IMG-01): the registry's client uses no proxy, and `image init` follows one redirect. Amendment proposed
2026-12-25 (orchestrator, OPS-01C): the registry is one record per Tart home. Amendment proposed
2026-12-25 (orchestrator, CP-26): a listing names what is still open. Amendment proposed
2026-12-25 (orchestrator, CP-26): a `tart` call of a killed run keeps a lock of what it works on.

## Context

ADR 0039 has `CloneVm` clone only from a "local, service-owned" base (`mfb-…`), materialised by
pulling an image by digest, cloning a base named by digest and runner version, booting it once
and installing the pinned runner through `tart exec`. DP-04's `TartProvider::clone_vm` checked
only that the base was a local VM. DP-07 builds the `ImageStore` and must decide what makes a base
ours, how its content is known to be the image's, how a crash at any step is recovered, and what
it trusts. The properties are distinct, and each needs its own evidence:

| Property | Evidence |
|:--|:--|
| Source identity | the OCI digest |
| Publisher authenticity | a signature or attestation (policy below) |
| Local creation | a durable record of the operation, written ahead of each step |
| VM identity | file identity and fingerprint read from the filesystem; the MAC only as a secondary check |
| Integrity | content verified against the manifest, and protected from modification |
| Build completion | a durable `Ready` written only after verification |
| Safe deletion | ownership, stopped, no remaining dependents |

What Tart gives (2.28.0, the pinned version): a name-based CLI and nothing else to drive it by.
A MAC can be copied or set, so it proves neither ownership nor integrity. `pull` names the cache
entry by the hash of whatever manifest it was served and never compares it with the requested
digest; it caches the manifest re-serialized (`manifest.toJSON()`), so hashing the cached copy
proves nothing; it checks no blob, and DiskV2 checks uncompressed chunk digests only on a resumed
pull. Disk v1 carries no per-chunk uncompressed digests. Tart keeps no clone lineage and no
labels that survive `clone`. Against anyone who can write `TART_HOME`, a check followed by a
name-based `tart clone` or `tart delete` cannot be made atomic.

Deployment (owner, 2026-11-11): the primary mode is **terminal mode**: the owner runs `mayflyd`
from a terminal as their own user and stops it with Ctrl-C; nothing is auto-started. Linux guests
(arm64 runners) matter as much as macOS ones.

## Decision

1. **Trust model.** Root and the daemon's own user are trusted. Anyone else able to write mayfly's
   `TART_HOME` is outside the supported model: Tart's name-based CLI cannot close the
   check-then-act gap against them. mayfly owns its own `TART_HOME`, apart from the user's
   `~/.tart`: a `0700` directory under its state directory (RT-02 places it). At start-up the image
   store checks that `TART_HOME` and the registry's directory are directories (not symlinks) owned
   by the daemon's user with no access for group or others, that `vms/` and `cache/` are writable
   by no one else, that no component of the path as configured is a symlink (or `.`/`..`)
   *(replaced 2026-11-12 by the owner's amendment below: trusted symlinks are followed)*, and
   that every ancestor is owned by root or the daemon's user and is not writable by group or
   others unless sticky; it refuses to start otherwise (`verify::check_private`). The path and
   its ancestors are checked before the registry's directory is created, and every file the
   store hashes is opened with `O_NOFOLLOW`. **Service mode** (a launchd daemon under a dedicated macOS user, the
   same checks) is a documented option for a future server; whether Tart runs VMs under a launchd
   daemon without a GUI session is for HW-01.
2. **The registry of bases** (`mayfly-adapter-tart::bases`) is the source of ownership truth: one
   JSON file in a private directory of the state directory, written to a temporary file, synced,
   renamed, then the directory synced. Each entry holds: `deployment_id`; `base_id` (random,
   distinct from the name and the MAC); `source_ref` and the full `source_digest` (the twelve
   digits in the name are only a name: another digest under the same name is refused); the
   `tart_version`; `runner_version` and `runner_sha256`; `build_recipe_version`; the `state`; the
   MAC (secondary); the file identity (the VM directory's and disk's device, inode and birth
   time); the final fingerprint (each file's identity, size and change time: config, NVRAM, disk,
   saved state); the signature policy and result; and the clones made from it, as references or as
   unresolved intents. The verified raw manifest of each image is kept beside it and re-checked
   against its digest on every read. **A corrupt registry fails closed** (every clone,
   materialisation, eviction and listing refused); **a missing one owns nothing** (nothing is
   cloned from or deleted), and nothing is ever rediscovered by name.

   **Why on the data plane, not in the control plane's journal.** A delete's proof must be a
   local host fact (the file identity, the fingerprint, the MAC, what Tart lists now), decided by
   the data plane without the control-plane link, which may be down when a recovery or an
   eviction runs; it must be written synchronously, and durably, before each host effect it
   permits, which a round trip to the journal cannot promise; and it changes with every effect
   (states, clone intents, fingerprints), which does not belong in immutable events. The journal
   keeps the decisions (`ImagePlacement`, KER-11); this record keeps the host's evidence. If it
   grows (many bases, a history of fingerprints), a host-local SQLite store with the same write
   rules is the upgrade path.
3. **One writer.** Record writes are serialised; clone admission and eviction take one admission
   lock, so an eviction never reads the dependents while a clone is being added; one
   materialisation runs per base.
4. **The state machine**, each state written before the step it permits: Reserved (the name is
   absent from a complete listing) → Cloning (`tart clone <repo>@<digest> <base>`) → Customizing
   (its own MAC by `tart set --random-mac` and its file identity recorded; the clone's files
   verified against the manifest before the first boot; one boot under the per-VM shim; the runner
   installed and checked through `tart exec` *(proposed: the launcher first; Amended 2026-12-24
   below)*) → Verifying (stopped) → Ready (the final fingerprint
   recorded) → Retiring → deleted; plus Quarantined. **Ready is written only after the stop, the
   runner check and the final fingerprint.** Crash recovery is by observation, from what persists:

   | Crash point | Recovery |
   |:--|:--|
   | Before the intent | nothing recorded: no authority |
   | Reserved | retried only when a complete listing shows the name absent; present: quarantined |
   | After the clone, before its MAC (Cloning, present) | unproven: preserved and quarantined, never deleted |
   | Cloning, absent | back to Reserved, retried |
   | Customizing or Verifying (before or during the install, after it, before Ready) | never cloned from; proven: stopped with `tart stop` if a crash left it booted, then retired, deleted and rebuilt; identity changed: quarantined |
   | Ready | revalidated before every use; its VM gone: built again (*amendment proposed 2026-12-24*) |
   | After a job clone's intent, before its instance id | the intent stays and blocks eviction while a VM of that name is listed |
   | Retiring, or after the delete before its record | an observed complete absence settles it; proven and present: deleted again |

5. **Clone only from Ready, after revalidation** (`proof::ready_for_clone`, in
   `TartProvider::clone_vm` itself, under the admission lock): the registry names the base Ready
   by the current recipe, Tart lists it stopped with the recorded MAC, and its file identity and
   fingerprint are the recorded ones. A base that fails is quarantined. The clone's name is
   recorded as an intent before `tart clone` and resolved to its instance id after. An `mfb-*` VM
   the registry does not hold is never cloned from. Absence is always read from a complete
   `tart list` (never a per-name `tart get`), under the base's hold and the admission lock.
6. **Eviction protects mayfly's own clones only**: a base is deleted only when it is Ready (a
   Quarantined base is never deleted by mayfly, nor its entry dropped, whatever its identity or
   presence: only an operator resolves it), its recorded file identity and MAC hold, it is
   stopped, and no recorded clone or unresolved intent is still listed by Tart. Eviction writes
   Retiring, then deletes; the delete (`retire`, shared with recovery) checks the same
   dependents again, although a base that is not Ready has none by construction. That is sound under the dedicated `TART_HOME`; its limit is stated: Tart keeps
   no clone lineage, so a clone made outside mayfly is invisible (it keeps its own copy-on-write
   data). The control plane's lease count (P17) stays the first check.
7. **Full verification of every image**, never from the cached manifest:
   1. the raw manifest is fetched independently by digest over HTTPS (the distribution API with
      the anonymous token flow, reqwest over rustls) and its exact bytes are checked against the
      digest, before `tart pull`; the body is read chunk by chunk and abandoned past 4 MiB (a
      larger stated length is refused before any byte is read); no redirect is followed and one
      deadline bounds the whole fetch. The registry's token challenge is never trusted as a
      destination: its realm must be HTTPS on the registry's host or a host the operator listed,
      never an IP literal, its scope exactly `repository:<path>:pull`, and the token request
      resolves only to public addresses (loopback, link-local, private, shared and unique-local
      refused after resolution); the token is a `Secret`, sent only as the bearer credential.
      Stated limit: a name may resolve differently between that check and the connection the
      resolver hands over (the resolver's answer is the one connected to, so only a resolver
      outside the daemon could change it);
   2. its layout must be Tart's disk v2: exactly one config and one NVRAM layer, at least one
      disk-v2 chunk each with its uncompressed size and digest; disk v1, ASIF overlays and unknown
      media types are refused, before `tart pull`;
   3. after `tart pull`, the cache entry must be a directory (never Tart's symlink to another
      entry), `config.json` and `nvram.bin` must match their descriptors, and every chunk of the
      reconstructed `disk.img` must match its uncompressed size and digest;
   4. the same files are checked again on the fresh `mfb-` clone before its first boot (its
      config compared field by field, the MAC aside).

   On failure the cache entry is deleted (with the entry Tart linked it to, when it named the
   requested digest a link to another manifest's entry: the link's target, absolute or relative,
   is read by its last component and must stay in the same cache directory) and pulled once
   more; a second failure
   is refused. Every hash runs on Tokio's blocking pool, never on a runtime worker.
   Re-checking the compressed blobs is a follow-up: it needs a second download, and the content
   they decompress to is already verified.
8. **Signature policy per pool**, recorded with the result next to the source digest:
   `digest_only` (the default; works for unsigned images), `optional`, `required`. The digest is
   always required. DP-07 records the policy and refuses `required` at configuration
   (`ConfigError::SignaturesUnsupported`) until a verifier exists; `optional` records
   `not_checked`. Verifying signatures (a key, or a certificate identity and issuer, as the trust
   anchor) is SIG-01: it is not small (a sigstore client or a `cosign` child) and nothing the owner
   pulls today is signed.
9. **The shim may run an image base** for its one boot while it is materialised: `ShimTarget` is
   a managed `mf-*` name or an `mfb-*` base name, never anything else; the boot ends by `tart stop`.
10. **The runner is installed by the launcher**: `tart exec <base> <launcher> install-runner
    <version> <sha256>` (ADR 0082's launcher gains the verb), which checks the package against the
    pinned checksum and answers the version it installed; the adapter compares it. *(Proposed: the
    launcher is mayfly's own, installed just before; Amended 2026-12-24 below.)*
11. **The `ImageStore` port's `list`** reports the verified, unchanged images and only the Ready
    bases that pass the clone proof, with their guest (macOS or Linux); any other `mfb-*` VM is
    counted by the ledger from the inventory, in full (DP-06F), so each base is counted once.

## Consequences

- Model first: `formal/image_store.qnt` models one base, its states, crash points and the
  uncontrolled writers, with `cloneAllowedOnlyWhenOwnedReadyIntact` (CloneAllowed ⇒ Owned ∧ Ready
  ∧ IntegrityValid) and `deleteAllowedOnlyWhenOwnedStoppedFree` (DeleteAllowed ⇒ Owned ∧ Stopped ∧
  NoUnresolvedDependents ∧ not Quarantined), negative controls (an eviction ignoring dependents,
  the state guard or the identity proof; a clone skipping the fingerprint), and its conformance
  seam named in
  `doc/formal-models.md` (the driver is VER-08). Eviction is two steps in the model (Retiring,
  then the delete), so a crash between them is checked.
- `mayfly-adapter-tart` depends on reqwest, rustls and rustls-platform-verifier (already the GitHub
  adapter's: aws-lc-rs, the platform verifier) for `RegistryManifests`; `TartImageStore` takes a
  `ManifestSource`. A distribution client crate (oci-client) was tried and dropped: its raw
  manifest pull buffers the whole body before any size check. Registry credentials are a broker secret class
  (domain-model §9.3), wired when a private registry needs them.
- `TartProvider::new` takes the shared registry; composition builds one `BaseRecords`, gives it to
  the provider and the store, and runs `TartImageStore::recover` at start-up (RT-02).
- Pinned by the `ImageStore` contract (`mayfly-testkit-data::image_contract`, IC-01..IC-14, IC-14 a
  Linux base) on `MemoryImages` and over `mayfly-fake-tart`; `TagPullStore` fails IC-01 and IC-02,
  `BaseEvictingStore` IC-10, `NameEvictingStore` IC-11 and IC-12; VP-17 (clone needs an owned
  base); and the fault cases of
  `crates/mayfly-adapter-tart/tests/tart/images.rs`: a wrong manifest from the registry, a
  re-serialized cached manifest, a corrupt config, NVRAM or chunk, an unchecked compressed digest
  (the stated boundary), disk v1, a crash at each state and after the clone before its MAC, a
  base modified after it was verified, a look-alike with the same name and MAC, concurrent clone
  and evict, an unresolved intent, an incomplete listing, unrecorded clone lineage (the stated
  limit), a lost or corrupt registry, a quarantined base never evicted, a crash while the base
  was booted, a digest Tart linked to another manifest's entry, and an unsafe directory layout
  (open modes, a writable ancestor, a symlink anywhere in the path *(an untrusted symlink in
  the path, since the amendment of 2026-11-12)*, another owner: the start-up
  check that is the boundary for a directory swapped between check and effect).
- `mayfly-fake-tart` lays out pulls as Tart 2.28.0 does (an entry named by the served manifest's
  hash, a symlink for another requested name, a re-serialized manifest, no blob checks), keeps
  each VM's `config.json`, `nvram.bin` and `disk.img`, and its launcher has `install-runner`.
- The data plane's durable state is now the epoch floor (ADR 0026), the shims' files (ADR 0037)
  and this registry of image bases, a host fact and never journal state: plan §3.1, ADR 0007's
  note, domain-model §4, foundation §6 and `mayfly-data`'s crate docs say so (`CLAUDE.md` is the
  orchestrator's to update).
- HW-01 confirms on real Tart: pull by digest and its OCI listing's name; the form of the link
  2.28.0 writes from a requested digest to another manifest's entry (absolute or relative) and
  whether `tart list` and `tart delete` know that entry by its digest; the cache layout
  (`cache/OCIs/<repo>/<digest>/` with `config.json`, `nvram.bin`, `disk.img`), that `tart clone`
  from the cached reference does not reach the registry, and that it leaves the base's files'
  change times alone; `tart exec` in a booted base and the launcher's `install-runner`, on a macOS
  and on a Linux image (for example a Cirrus Ubuntu image with the guest agent); whether Tart runs
  VMs under a launchd daemon without a GUI session (service mode).
- The Tart pin stays 2.28.0 here; TART-01 moves it to 2.41.1 and re-checks what this record
  assumes.

## Amended 2026-11-12 (owner): DP-07F, trusted symlinks on the way

Accepted by the owner on 2026-11-12. macOS reaches `/var`, `/tmp` and `/etc` through root's
links into `/private`, so a state directory under `/var` (a service's usual place) failed
decision 1's rule although nothing in its path is anyone else's. Decision 1's clause "no
component of the path as configured is a symlink (or `.`/`..`)" is replaced by:

> the path as configured holds no `.` or `..`, and a symlink on the way is followed only when
> root or the daemon's user owns it, sits in a directory that passes the ancestor rule, holds no
> `.` or `..` in its target and is one of at most 40 followed, its target walked by the same
> rules (macOS reaches `/var`, `/tmp` and `/etc` through root's links into `/private`);
> `TART_HOME` and the registry's directory themselves are never symlinks

The Consequences' "a symlink anywhere in the path" reads "an untrusted symlink in the path".
The rest of the layout rule (owners, modes, the ancestor rule, `O_NOFOLLOW` on every hashed
file) is unchanged. Pinned by `mayfly-adapter-tart`'s
`verify::tests::should_follow_only_a_trusted_link_in_a_safe_directory_when_given_their_facts`
and `tests/tart/images.rs::should_follow_only_trusted_links_when_checking_a_private_directory`.

## Amended 2026-12-24 (planner, IMG-01): the launcher is installed into the base (proposed)

Decision 4's `Customizing` gains a step between the boot and the runner: mayfly writes its own
launcher into the base through `tart exec`, has it make its directories (`setup`) and compares the
SHA-256 it answers with the file that was sent. Decision 10's `<launcher>` is that one, not one the
image brought. The step is inside `Customizing`, so the crash table is unchanged: a base that died
in it is never cloned from. The build recipe's version becomes 2, so a base of the first recipe is no
longer cloned from. A base records its launcher's revision and SHA-256. A Ready base with another
revision than mayfly ships still passes the clone proof; the listing names it as stale, and it is
replaced by a second base built beside it (ADR 0097 decision 9, IMG-05), never in its place. The
reason is ADR 0097: an operator needs no image, registry or credentials of their own. Built under
IMG-01, but for the launcher files a release ships: without them the step is left out.

## Amended 2026-12-24 (planner, OPS-01C): a Ready base whose VM is gone is built again (proposed)

The registry lives in the data plane's state directory, so a base's record outlives its VM when
the VM is deleted by hand or left in another `TART_HOME`; such a base could never be materialised
again. In the crash table, **Ready** is revalidated before every use, and `materialise` of a Ready
base builds it again over its record when `tart get` answers that the VM does not exist, a
complete listing does not name it, the home's epoch floor file reads (ADR 0026) and
`TART_HOME/vms` is a directory of its own that reads or is missing. The file proves the disk is
there: an unmounted one leaves a bare folder, where a `vms` may have been made, and without a
readable file nothing is dropped. A missing `vms` must count: Tart makes it only with a home's
first VM, and `tart pull` makes none. So a new home drops no record before its first session,
which writes the file. An eviction and recovery drop no record of a VM that is gone without the
same, and no clone's disk is forgotten on a `vms` that does not read. A
quarantined record is not replaced. The disks recorded for the clones of a removed or replaced
base are kept while Tart lists their names (`former_clone_disks`, which an older build drops).
Limit: the replaced record was the only proof of the old base, so a base left in another home is
quarantined if that home is used again. And the check of `vms` cannot tell an unmounted mount
point at `vms` itself, which is an empty directory, from an emptied one.

### Amended 2026-12-25 (planner, IMG-01): one redirect for a small blob, and no proxy (proposed)

Decision 7.1 stays for the daemon: it reads manifests only, and follows no redirect. `mayfly image init`
also reads the VM's configuration, which is a blob, and ghcr.io answers for a blob with a redirect to
its storage. For that one kind of request, exactly one redirect is followed: HTTPS only, to a host's name
and never an IP literal, without the token, at most 1 MiB, under the same deadline, and checked against
the size and the digest in the manifest. The name is resolved once, every address it has must be public,
and those are the ones connected to. The address is never printed, because it can hold a signature.

The client uses no proxy, for the daemon too: a proxy would resolve the name itself, and the check of the
address would mean nothing. On a host that reaches the registry only through a proxy, the check of an
image therefore fails, whatever Tart's own pull does there (HW-01 looks whether it takes the proxy from
macOS's settings). A proxy that the configuration names is planned (IMG-10). Pinned by
`oci::tests::should_name_the_address_when_the_token_or_the_blob_is_at_one_that_is_not_public` and
`oci::tests::should_follow_one_redirect_without_the_token_when_a_blob_is_kept_elsewhere`.

## Amended 2026-12-25 (orchestrator, OPS-01C): one record per Tart home (proposed)

The orchestrator's and its advisor's choice, not the owner's. Decision 2's one JSON file becomes one
record for each `TART_HOME`, so that a changed `tart_home` forgets nothing. `bases.json` is the
record of the home in use and names it in an optional `home` field, the id in that folder's
`mayfly-home-id`; every other home's waits beside it in `bases.<id>.json`. At each start, before
anything reads the registry, the record at hand is set aside for its home, `bases.json` is written
with this home's, and this home's file aside is removed; the field alone says after a crash whose
the working file is (`formal/image_homes.qnt`). A start stops when the record reads and cannot be
switched; a registry that does not read fails closed as before.

A record naming no home is this home's: of an older build, or of a run in a folder with no id. What
was set aside for this home is added to it. The same `base_id`: the working entry, with the clones
of both, quarantined if either is. Two bases under one name: the one whose recorded file identity
the folder holds, else the set-aside one; a wrong guess fails the proof before a clone or delete
and quarantines the base.

A start in a folder with no epoch floor is refused while the record in use, or the one set aside
for that folder, has a base; records set aside for other folders are no evidence (ADR 0026).

An older build ignores `home` and the files beside and drops the field. Going back to a former
home on an older build forgets the newer home's records; its bases stay on disk unrecorded.

This replaces the first limit of the 2026-12-24 OPS-01C amendment: a base left in another home is found again
when that home is used again, if a service has run there with this version.

**Deleting while another home is unread (orchestrator's choice; narrows what the model claimed).** A
delete runs on a VM a readable home shows, with the whole proof, while another home cannot be read;
making a VM and reading one as absent still need every home. The proof a delete needs is unchanged;
what is looked at before it (ADR 0053's re-observation) changes with the code that does this. This
holds in a run that has completed recovery: after a restart with a home unread nothing is deleted
until it reads or is given up. A limit: if a VM is deleted while another of the service's folders
cannot be read, a hand-made copy of it there is deleted too once that folder reads again, by the
retried delete or at the next start.

## Amended 2026-12-25 (orchestrator, CP-26): a listing names what is still open (proposed)

The orchestrator's choice, not the owner's. From protocol 1.9 an image directive that finds its image or
base held by something else answers `busy`: nothing was done. A complete inventory names what is still open:
the image and base directives in the queue, and the `tart` processes that outlived their run, once those can
be seen. What it shows of an open image or base settles no outcome.

A name whose shim folder a former Tart folder's VM still holds (step `shim_held` above) is `busy` too, no
longer an unknown outcome, but it is never open and never makes an inventory incomplete: that VM may live
for days, and nothing is at work on the base.

A session below 1.9 has no word for either. `busy` is written there as an unknown outcome and an inventory
with something open as an incomplete one, since read without `open` it would settle as "not applied" or
"evicted" what is still being done. The price: an incomplete inventory covers the whole host, so one process
that never ends holds up everything a listing settles there, not only its base. That is accepted, as both
planes are one binary today and the split into roles is experimental. Naming that process in `status` is
planned with CP-26's last commit.

## Amended 2026-12-25 (orchestrator, CP-26): a call that outlives its run keeps a lock (proposed)

The orchestrator's choice, not the owner's. A killed `mayflyd` leaves the `tart` call it had started
running. Recovery by observation, as decided above, read what such a call had not done yet as something
that will not happen: the control plane then issued the build again beside a clone still at work, and a
late `tart delete` could take a base that was built again under its name.

Each `tart pull`, `clone`, `set` and `delete` of the image store now gets, as its stdin, an open file with
an exclusive `flock` of the image or base it works on. The lock belongs to the open file, so it lasts as
long as the process, whoever started it. The files are in `locks`, beside the registry, not in
`TART_HOME`. While another run's process has a lock, a pull, a build, an eviction and recovery of that
image or base do nothing and answer `busy`. A listing names it as open with the process id, and nothing
it shows of that name settles an outcome. The locks are read before Tart is asked what there is, so a
process that ends in between is named or its work shows. Locks that cannot be read make the listing
incomplete; one that cannot be tried is named as open without a process, and holds up that name only.

A lock is of one Tart folder: the folder's id is in the file's name, and only those of the folder in use
are asked. A base has the same name in every folder, but a process works in the one it was started for. So
after a move of `tart_home`, or once a folder is given up, a process stuck there holds up nothing: an
outcome that was unknown when the folder changed is settled by the new folder's listing, which knows nothing
of the old one. A pull or a build is recorded as not applied and made again in the new folder. **An eviction is
recorded as done, though its base may still be in the old folder**: once it had begun, the base's record there
says so and the settling of former folders finishes it, after the process that works on it has ended; an
eviction that had not begun leaves a ready base there, kept like any other in case the folder is set again.
Telling a move from a restart is planned with IMG-05. A lock whose folder is not known
counts for every folder.

Recovery leaves a base alone while its lock is held, and settles it once the process has ended, without
waiting for a restart. Until then the listing names it as open. The same goes for a base that a failed call
to Tart left half made or half removed, at the start or later: it is named as open and tried again, after 5 s
and then less and less often, at least every five minutes. A base mayfly can still prove is so never read as
left behind; a quarantined one is.

A run lets go of a lock only when the call it gave it to was seen to end. When a call is dropped, its process
group is killed and the file closed, so a process that left the group keeps the lock.

A guest's `tart exec` needs its stdin, and `tart run` lives as long as its VM under its shim (ADR 0037):
neither has the lock. The delete of an attempt's VM does not either; it is settled by the VM's own proof.
The clone of an attempt's VM has the lock of its base: Tart lists it only once it is done, so an eviction
would find no clone, delete the base and forget the clone's name. While such a clone goes on after its run,
the base is named as open and is not evicted, and another clone from it is answered as not begun and issued
again.

Limits. A process that never ends keeps its image or base busy for ever: nothing kills it, as it cannot
be told from another run's work; it is named with its process id. A process started by a version without
the lock is not seen. A foreign VM made under a base's name while that base is being deleted is deleted
with it, as Tart deletes by name.

Modelled first in `formal/image_store.qnt` (`diesDuring`, `leftEnds`, `noReadyBaseIsDeleted`,
`notAppliedOnlyWhenOver`).

## Upstream Tart proposals (listed, not filed)

- Immutable instance UUIDs in `tart get` and `tart list`.
- Atomic compare-and-act: `tart clone --expect-source-mac`, `tart delete --expect-mac` (or by
  UUID), under Tart's own lock.
- Clone lineage recorded on the clone.
- Ownership metadata that `clone` does not inherit (labels cleared or preserved explicitly).
- Pull verification: the manifest against a by-digest reference, every blob against its
  digest and size, every decompressed chunk against its uncompressed digest, and never a link from
  `@sha256:D` to another digest's entry.
- A way to seal and identify a stopped VM (`tart verify <vm>` against its stored manifest).

## Alternatives considered

- Ownership from the name alone, or the MAC alone: either can be made by anyone.
- A marker inside the VM's Tart directory: Tart drops unknown config keys, and any marker there
  is writable by whoever can write the directory.
- Hashing the cached `manifest.json`: Tart 2.28.0 re-serializes it.
- Pulling the whole image with a distribution client instead of Tart: re-implements Tart's cache
  format.
- Hashing the whole base before every clone: tens of seconds per 100 GB per job, and still a
  check-then-act gap; the fingerprint gives the same evidence against the trusted writers' mistakes.
- Requiring signatures by default: no stock Tart image is signed.
- Booting the base with a bounded `tart run` killed at its deadline: signals `tart run`, which
  ADR 0037 forbids.

## Amended 2026-12-26 (orchestrator, OPS-01C): a given-up folder's record (proposed)

No record drops a clone name while its VM may be there: the names of a base that is evicted,
forgotten or restored stay until a complete listing of that home lacks them, and a complete listing
notes the names it shows. They are what an abandonment lists (ADR 0095 decision 10). A given-up
folder's record is not settled, and is restored when the folder is configured as `tart_home` again,
its listing leaving the given-up names out. Pinned by `mayfly-adapter-tart`'s
`tests/tart/homes.rs::should_neither_list_nor_touch_a_given_up_vm_when_its_folder_is_set_back` and
`should_say_what_a_given_up_folder_holds_when_it_is_listed`.
