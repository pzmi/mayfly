# Security

SEC-01 writes mayfly's threat model here (plan §13: assets, actors, boundaries, mitigations
with their tests, residual risks). Until it lands, this file records the limitations decided
so far, each with the decision behind it and the test that pins the behaviour.

## Limitations

### A squatter on the metrics port (RT-04, ADR 0092; owner, 2026-12-21)

The metrics endpoint is opt-in (`[metrics] listen`) and binds a loopback address only. Every
local user can bind a loopback port, so:

- **Any local user can hold the port first**, by accident or on purpose. `mayflyd` then refuses
  to start (exit 73), naming the setting, before the journal, the host id or the epoch floor
  exist. Pinned by
  `crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_and_write_nothing_when_the_metrics_port_is_taken`.
- **The installed service retries every 30 s** (ADR 0095): a taken port may free itself, so it
  is not one of the refusals the service stays stopped for. Pinned by
  `crates/mayfly-composition/src/daemon.rs` `tests::should_say_whether_a_restart_can_mend_each_error_when_asked`.
- **The operator recovers by freeing the port or changing `[metrics] listen`** (another port, or
  removing the key, which turns the endpoint off).
- **Considered and rejected:** starting without metrics, raising an ERROR and showing the
  endpoint as configured but unbound in `status`. The owner kept the refusal, because a
  configured endpoint that is silently absent hides the daemon from an external dead-man alert
  on its metrics.
- **A squatter can serve spoofed metrics.** The endpoint is not authenticated in either
  direction: mayfly does not authenticate the scraper, and the scraper cannot tell mayfly's
  answer from another process's on the same port. A metric is a signal to look, never proof:
  `mayfly status` over the `0600` operator socket (its peers limited to the daemon's uid,
  pinned by
  `crates/mayfly-composition/tests/operator.rs::should_refuse_every_request_when_the_peer_is_not_an_operator`)
  is the authority on what the daemon holds.

### Refused jobs of a public repository fill the pool's count at GitHub (CP-11, ADR 0090; owner, 2026-12-22)

**Before a pool's `allowed_repositories` names a public repository, set `cancel_refused_runs = true`
on that pool.** The rule holds until IMG-03 (the refusal sink) lands. mayfly does not enforce it or
warn about it: it does not read a repository's visibility.

- **Why.** A pull request from a fork is refused: it starts no VM and gets no runner of its own
  (pinned by
  `crates/mayfly-control-domain/tests/reconcile.rs::should_reserve_nothing_when_the_assigned_jobs_are_refused_or_pending`).
  But GitHub counts it against the pool's `maxCapacity` until it is gone, by default when GitHub
  gives up on it at its third release. So anyone who can open pull requests can keep the pool's
  trusted jobs from being assigned. A private repository without outside contributors is not
  exposed.
- **What the setting does.** mayfly asks GitHub to cancel the run of each refused job. A cancel is
  one answered request for each refused job: whatever GitHub answers, it is not asked again, and a
  lost answer is. (Pinned by
  `crates/mayfly-control/tests/store/listener.rs::should_cancel_each_refused_run_once_when_the_option_is_on`
  and `should_hold_cancels_and_ask_again_when_a_cancel_answer_is_lost`.)
- **What it costs.** The GitHub App needs "Actions: Write" on the pool's repositories instead of
  "Actions: Read". The whole workflow run is cancelled, so its jobs on other runners, GitHub-hosted
  ones included, stop too. It applies to every refusal, not only a fork's: also a run whose event or
  repository is not allowed, one that cannot be classified, and one whose lookup failed, which may
  be a trusted job's: at once on a definite answer such as 404, after three tries in a row without
  an answer. (Pinned there by `should_refuse_a_job_at_once_when_its_run_is_not_found` and
  `should_refuse_a_job_when_its_lookups_stay_unavailable`.)
- **What is left.** A refused job still holds its place until its run is looked up and the cancel
  takes effect, and a cancel GitHub refuses is not asked again. An assignment that names no repository
  gets no cancel request: it is recorded refused, and holds its place until GitHub's release.
  (Pinned there by `should_record_refused_without_a_call_when_a_cancel_can_never_be_sent`.)
- **What it is not.** A trust boundary: GitHub may still hand a runner started for a trusted job a
  fork's job assigned beside it. The in-guest hook that fails such a job before any step is IMG-02's,
  not built yet.

### Releases (OPS-03, ADR 0096)

- **Not signed, not notarised.** Provenance is GitHub's build attestation, which says which
  workflow run built a file: `gh attestation verify <file> --repo pzmi/mayfly
  --signer-workflow pzmi/mayfly/.github/workflows/release.yml --source-ref refs/tags/v<version>`.
- **What provenance does not prove**: that the build's dependencies or the runner were honest.
  A build script of a dependency runs in the job that compiles with it, so it can change what
  that job builds, and in the job that assembles the release it could change `SHA256SUMS` and the
  formula. The jobs that attest and publish build nothing, and check the archives and SBOMs
  against the digests their build jobs recorded, which keeps one job from changing another's.
  Pinned by `tools/xtask/src/release/workflow_tests.rs`.
- **The release checks guard against mistakes, not against someone who may push tags**: the
  workflow is read from the tagged commit. Protect `v*` tags and the `release` environment
  (`doc/runbook.md`).
- **The SBOM lists crates.** The SQLite and AWS-LC sources compiled in are `libsqlite3-sys` and
  `aws-lc-sys` there, with the crate's version, not the C library's. Crates that only build the
  binaries are listed with scope `excluded`; the standard library's licences are in the
  archive's `THIRD-PARTY-NOTICES-std.html`, not in the SBOM.

### The launchd service (OPS-01, ADR 0095)

- **Automatic login means the disk is not encrypted by FileVault** on a Mac that holds the App
  key: the service is a LaunchAgent and runs only in a logged-in session, and macOS offers no
  automatic login with FileVault on. Keep such a Mac physically secure.
- **The log is not rotated.** The service's stderr goes to
  `~/Library/Logs/mayfly/mayflyd.log` and grows until someone truncates it (the runbook says how).
- **The job holds no secret**: the plist names paths and a `PATH`, and `service install` refuses an
  `env:` App key reference. Pinned by
  `crates/mayfly-composition/tests/service.rs::should_write_and_load_the_service_when_nothing_is_installed`
  and `should_write_nothing_when_the_daemon_would_refuse_what_is_asked`.
- **The plist's programs are not verified.** It names `mayflyd` beside the `mayfly` that installed
  it and the first `tart` on the installer's `PATH`; whoever can write those files runs as the
  service's user.
- **Uninstall trusts the record** in the user's own home: whoever runs as that user can write
  both, and can do anything the installer can anyway. It is followed only for mayfly's own label
  and plist path, so it cannot point uninstall at another agent; the places it names to be asked
  for VMs are believed.
- **The service's daemon starts only in the places it was installed for**, which the plist names
  (ADR 0095 decision 10); a link above them pointed elsewhere is not seen. Pinned by
  `crates/mayfly-cli/tests/service.rs::should_start_nothing_when_the_configuration_has_left_the_installed_places`.
- **`--leave-vms` leaves VMs that nothing manages**, running whatever job they hold, until a
  `mayflyd` runs again with the same state directory.

### What `mayfly doctor` does with a configuration (OPS-01)

It runs only what a trusted configuration names (owned by root or the user `doctor` runs as,
writable by neither group nor others): the App key's reference is resolved, which for `exec:`
runs the command (the line says so), and one unauthenticated request goes to `api_url`. As root it resolves no
secret. Pinned by `crates/mayfly-composition/tests/host_checks.rs::should_read_no_secret_when_doctor_runs_as_root`,
`should_read_the_date_of_the_api_without_a_credential_when_the_system_is_asked` and
`crates/mayfly-cli/tests/operator.rs::should_fail_doctor_when_the_config_is_writable`.

### Who may have written the configuration and the image manifests (OPS-10, OPS-12; ADR 0091 decision 8, owner, 2026-12-21 and 2026-12-23)

The configuration says which manifests to use and can name a command to run for a secret
(`exec:`); a pool's image manifest carries the runner's checksum. So `mayflyd` refuses to start
(exit 78), in every role, when either file is writable by group or others, or is owned by neither
root nor the user `mayflyd` runs as. It judges the opened file that it then reads, so a symlink
is followed and its target judged, and a refused configuration is not read at all. The refusal
names the `chmod` or `chown`. Pinned by `crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_when_the_config_is_writable_in_the_all_role`
and `should_refuse_to_start_when_a_manifest_is_writable_in_the_all_role` (each with `_control_role`
and `_data_role`), `should_refuse_to_start_when_a_third_user_owns_the_config` and
`should_refuse_to_start_when_a_third_user_owns_a_manifest`, and
`tests/manifest.rs::should_judge_the_target_when_the_manifest_is_a_symlink`.

A folder above either file that another user can write to is **not** refused: `mayfly doctor`
warns and names it, and `mayflyd` starts (owner, 2026-12-23; turning the warning into a refusal
is left open). Whoever can write such a folder can rename the file away and put
another there. The owner rule stops a file of their own, not another file of root's or `mayflyd`'s
moved or linked there, such as an older one. The rule is that of the daemon's own directories: a folder must
belong to root or the user, and not be writable by group or others unless it is sticky. For a
symlink, the folders above the link and above its target are judged, the first unsafe one of each
named; a folder above a link between two others is not looked at, and a path with `..` is
reported as not fully judged. The warning says whether a folder or link is another user's, which
it judges for the user `doctor` runs as, or writable by group or others. Without a configuration
that loads it says the manifests' folders were not checked. Pinned by
`crates/mayfly-cli/tests/operator.rs::should_warn_in_doctor_when_others_can_write_a_folder_above`,
`should_say_the_manifests_folders_were_not_checked_when_the_config_does_not_load`,
`trusted_file::tests::should_say_it_could_not_judge_all_when_a_path_steps_back`,
`trusted_file::tests::should_tell_the_owner_from_the_mode_when_a_folder_is_unsafe`
and `trusted_file::tests::should_name_the_folders_of_both_chains_when_the_file_is_a_symlink`.

**Which commands judge.** `mayflyd` refuses. `mayfly doctor` reports: it judges as the user *it*
runs as, which need not be `mayflyd`'s, so run it as `mayflyd`'s user. Beside an owner refusal it
says whom it judged for; run as root over another user's file it warns and suggests no `chown`,
since it cannot tell whether that user is `mayflyd`'s, and it fails when the files belong to two
users besides root (pinned by
`doctor::tests::should_say_only_what_it_can_when_the_owner_is_another_user` and
`should_fail_as_root_when_the_files_belong_to_two_users`). The other commands
**judge nothing**: `mayfly config validate` checks the content and can say "valid" of a file
`mayflyd` refuses; `status`, `pool`, `host`, `vm`, `events` and `doctor` take `state_dir` from
`--config` to find the socket, so whoever can write that file chooses the socket they talk to
(pinned by
`crates/mayfly-cli/tests/operator.rs::should_validate_a_configuration_offline_when_config_validate_runs`);
`mayfly image verify` checks a manifest's content only.

Limitations:

- **Access the mode bits do not show**, such as a macOS ACL: mayfly reads no ACL.
- **A change after the start.** The files are judged when `mayflyd` starts, and what was read
  then is used until it stops.
- **The wait on a FIFO at a path.** `mayflyd` opens it and waits at start for something to write
  to it: until then there is no refusal and no ready line; once it opens, it is refused like
  anything that is not a regular file, with no command to run (pinned by
  `crates/mayfly-composition/tests/config.rs::should_suggest_no_command_when_the_config_is_not_a_regular_file`).
  For a manifest, `mayfly doctor` does not open what is not a regular file and warns instead
  (pinned by
  `crates/mayfly-cli/tests/operator.rs::should_warn_without_opening_it_when_a_manifest_is_not_a_regular_file`);
  a FIFO at the `--config` path makes every command that reads it wait too.

### What `mayfly image init` asks of a registry (IMG-01)

The command writes the manifest that chooses the runner, from what a registry says. What it takes from
there is the image's manifest, by whose SHA-256 the image is pinned, and the VM's configuration, checked
against that manifest. It never takes the runner's checksum: the operator gives it.

- A tag is what the registry says at that moment. Whoever controls the registry chooses the image, as
  with any image that is named by its tag; from then on the digest holds.
- A registry may send the request for the VM's configuration on to another host. One such redirect is
  followed: HTTPS only, to a host's name, without the registry's token. The name is looked up once; every
  address it has must be public, and only those are connected to. A proxy would look it up again, so none
  is used. A second redirect is refused. Size and time are bounded.
- Nothing of the address is printed: such an address can hold a signature that gives access.
- A host's name that the registry gives for its tokens is offered for the command line only when it has
  the form of one.

Pinned by the tests of `crates/mayfly-adapter-tart/src/oci.rs`
(`should_follow_one_redirect_without_the_token_when_a_blob_is_kept_elsewhere`,
`should_not_follow_when_a_blob_is_sent_on_twice_or_without_https`,
`should_name_the_address_when_the_token_or_the_blob_is_at_one_that_is_not_public`,
`should_follow_a_redirect_only_when_it_stays_on_https_and_names_a_host`,
`should_give_no_blob_when_it_is_another_or_larger_than_said`) and
`crates/mayfly-cli/tests/image_init.rs::should_write_nothing_and_say_why_when_the_registry_or_the_image_will_not_do`.

### Who may have written the launchers for the guests (IMG-01; ADR 0097 decision 8, Proposed)

`mayflyd` puts a program of its own into every base, which starts the runner of every job. It reads
that program from `libexec/mayfly/guest` beside its own `bin`, or from the folder that
`--guest-launchers` names. The list there holds the SHA-256 of each file and finds a damaged
installation; it lies in the same folder and proves nothing against a person who can write there.
So the list and each launcher are judged as they are opened: a role with a data plane refuses to
start (exit 1) when one of them may be written by group or others, or belongs to neither root, nor
the user `mayflyd` runs as, nor the owner of the `mayflyd` file (links followed; Homebrew may be
another user's). The refusal names the `chmod` or `chown`. A file over 64 MiB is refused too. Pinned by
`guest_launchers::tests::should_refuse_a_file_when_others_may_write_it`,
`should_accept_the_owner_of_mayflyd_and_no_other_when_a_file_is_judged`,
`should_refuse_with_the_platform_and_the_file_when_a_pinned_launcher_is_not_whole` and
`crates/mayfly-composition/tests/daemon.rs::should_refuse_to_start_when_a_guests_launcher_is_writable`.

Limitations: the folders above are neither judged nor warned about, the installation's and the one
`--guest-launchers` names alike. A person who can write to such a folder, but to none of the files, can
remove a file, so that `mayflyd` does not start, or move in files of another trusted owner, such as
an older list with its older launchers; a file of their own is refused by its owner. Name only a folder
that nobody else can write to. Access the mode bits do not show, and a change after the start, are as for
the configuration above. What is no regular file is refused without being opened; a FIFO put there
between that look and the open would make `mayflyd` wait, as above.

### The link between split roles trusts the daemon's user (LNK-01, ADR 0094; experimental)

`mayflyd --role control` and `--role data` meet on `<state_dir>/link.sock`, which carries JIT
configs one way and directives that delete VMs the other. The socket is `0600` in a private
directory and each end admits only a peer of its own effective uid, pinned by
`crates/mayfly-composition/tests/link_socket.rs`. Nothing else authenticates a peer: **a process
that already runs as the daemon's user can pose as either plane**. Such a process can read the
state directory and whatever App key source that user can read, so the socket adds no new holder of
power; `--role all`, the default, opens no such socket. Both planes must run as the same user: **the
split is no privilege separation**, and a compromised data plane is a compromised daemon. A peer of
that user can also hold the real data plane back, 10 s for each connection it opens and leaves silent.
The split roles are experimental (ADR 0094 lists what is missing).
