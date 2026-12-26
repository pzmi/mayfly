# mayfly: task breakdown

This file cuts the build of [`plan.md`](plan.md) (product and architecture), [`foundation.md`](foundation.md)
(engineering rules) and [`verification.md`](verification.md) (test levels, formal models, fault lab)
into small tasks in dependency order. The three documents own *what*; a citation "plan §5.2",
"fnd §3" or "ver §4" points to a section of one of them. This file owns *order* and *size*. Each
task is one focused commit that a fresh agent can finish after reading only what the task names.

**Live gate:** the fallback gate (`cargo fmt --all --check && cargo clippy --workspace
--all-targets --locked -- -D warnings && cargo test --workspace --locked`) until FND-02 lands,
then `cargo xtask check` (and `cargo xtask quick` while iterating).

## Decisions

D1–D15 were the plan's first decisions; D*n* is ADR *n*+1 and stays a valid alias. From ADR 0017
on, the ADR number is the decision id and no new D-id is minted (ADR 0001, amended 2026-11-09);
rows below list every ADR that binds tasks. **Proposed** decisions are planner defaults the owner
may override; until then tasks follow them as written (the owner accepted
ADRs 0003, 0004, 0006-0020, 0023, 0041 and 0042 on 2026-11-09). Only the owner flips a decision to
Accepted. The owner's answers to `doc/domain-model.md` §10 (OD1–OD20) and `doc/event-store.md`
§8.3 (E1–E9) are ADRs 0021 and 0024–0040; the answers on upgrades, distribution and the App's permissions are ADRs 0043–0045.

| D | Decision | Status |
|---|---|---|
| [D1](adr/0002-control-plane-and-data-plane-in-a-multi-crate-workspace.md) | The multi-crate workspace of plan §4, with the control plane / data plane split of plan §3, is the code structure. The split is enforced by `architecture.toml` edges, not by convention. | Accepted |
| [D2](adr/0003-platforms-macos-arm64-product-linux-buildable.md) | Platforms: the product targets `aarch64-apple-darwin`; every crate also builds and tests on Linux x86_64/arm64 (CI and agent sandbox). Platform code uses `#[cfg]` items, never `cfg!` branches. Windows is out of scope. Amended 2026-12-21 (owner, FND-07M): the native macOS CI job is paused behind `MAYFLY_MACOS_CI` until a macOS runner is available. | Accepted (owner, 2026-11-09); amended by the owner, 2026-12-21 |
| [D3](adr/0004-port-xtask-from-site-preview.md) | `tools/xtask` is ported from `pzmi/site-preview` (same owner, MIT OR Apache-2.0) and adapted, not rewritten: architecture checker with negative fixtures, check catalog, `doctor` with `tools/versions.toml`, `adr`, `land`, action-pin check. Site-preview-specific stages (bench, docs, release specifics) are dropped until needed. | Accepted (owner, 2026-11-09) |
| [D4](adr/0005-integrate-on-main-one-signed-commit-per-task.md) | The whole plan is integrated directly on `main`: one DCO-signed commit per task, subject `<ID>: <summary>`, landed by the orchestrator with `cargo xtask land` after a green gate on the merged tree; implementing agents never push. ⛳ checkpoints and CI on `main` are the quality net. | Accepted |
| [D5](adr/0006-pinned-stable-toolchain-edition-2024-dual-licence.md) | Toolchain pinned to stable 1.97.0, edition 2024, resolver 3; `Cargo.lock` committed; CI uses `--locked`. License `MIT OR Apache-2.0`; no crates.io publishing. | Accepted (owner, 2026-11-09) |
| [D6](adr/0007-event-sourcing-and-cqrs-in-the-control-plane-only.md) | Event sourcing and CQRS live in the **control plane only** (plan §5). The data plane keeps no durable state and re-observes the provider on start (plan §3.1). | Accepted (owner, 2026-11-09) |
| [D7](adr/0008-sqlite-through-rusqlite-as-the-first-journal-adapter.md) | Persistence is behind the storage-neutral `Journal` port (ADR 0021: the stream-scoped event store design, no global order). SQLite through `rusqlite` (bundled) is the first adapter, with WAL, `synchronous=FULL` and forward-only raw-SQL migrations; a PostgreSQL adapter follows. A single writer thread is an implementation detail of the SQLite adapter, never a premise of the port; `sqlx` is rejected (compile-time DB, two SQLite stacks). | Accepted (owner, 2026-11-09); amended by 0021 |
| [D8](adr/0009-native-async-ports-used-through-generics.md) | Ports are native `async fn`/RPITIT traits used through generics; `async_trait` and `dyn` ports only where object safety is proven necessary (with a note in the ADR). | Accepted (owner, 2026-11-09) |
| [D9](adr/0010-serde-json-link-protocol-with-an-explicit-version.md) | The CP↔DP protocol is serde JSON with an explicit `protocol_version`; the in-process transport still encodes and decodes every message. Secrets cross only as `SecretHandle` (plan §3.2). `serde` derive in `mayfly-domain` is ADR 0017. | Accepted (owner, 2026-11-09) |
| [D10](adr/0011-model-first-with-quint-conformance.md) | **Model first from day one** (unlike site-preview's retrofit): the lifecycle, scheduling, recovery, scaleset and link Quint models precede the Rust code they govern; conformance replays ITF traces against production code (ver §6). | Accepted (owner, 2026-11-09) |
| [D11](adr/0012-independent-fault-lab-and-fakes.md) | The fault lab (`tools/faultlab`) imports **no** production crate: it drives the binaries, reads SQLite with its own SQL and fake-tart/fake-github state with its own parsers, and has its own checker (ver §8). `mayfly-fake-tart` and `mayfly-fake-github` likewise implement their wire behaviour independently. | Accepted (owner, 2026-11-09) |
| [D12](adr/0013-tart-through-its-cli-by-argv-guests-by-tart-exec-or-ssh.md) | Tart is driven only through its CLI by argv. Guests are reached by `tart exec` where the image supports it, else the system `ssh` binary with a pinned per-image host key; no Rust SSH library in v0.x. | Accepted (owner, 2026-11-09) |
| [D13](adr/0014-secrets-are-never-persisted-by-mayfly.md) | Secrets are never persisted by mayfly: `Secret<T>` with redacting `Debug`/`Display`, no `Serialize`; JIT configs live in memory and go to the guest launcher over stdin. A redaction test and the secret scan guard it. | Accepted (owner, 2026-11-09) |
| [D14](adr/0015-owner-gated-real-world-lanes.md) | Real-world lanes (real Tart on macOS, live GitHub scale set) are owner-gated: the owner runs `cargo xtask hw01` from a terminal on their Mac (`hardware.yml` optional) and uses a disposable GitHub repository/App. Agents deliver everything up to them. | Accepted (owner, 2026-11-09); amended by the owner, 2026-11-11 |
| [D15](adr/0016-agent-sandbox-and-fail-closed-tools.md) | Agent sandbox: Linux, no Docker, no macOS, no Tart. Quint (Node) and Apalache (JVM) are dev-only tools pinned in `tools/versions.toml`; a missing tool fails closed (never a skipped-but-green check). Actions are pinned by commit SHA. | Accepted (owner, 2026-11-09) |
| [ADR 0017](adr/0017-serde-derive-in-the-shared-kernel.md) | `mayfly-domain` depends on `serde` with `derive` and on no format crate; encoding stays in `mayfly-protocol`, the journal adapter and the golden-fixture harness. | Accepted (owner, 2026-11-09) |
| [ADR 0018](adr/0018-event-codec-and-aggregate-registry.md) | Events implement `DomainEvent`; an aggregate's events form one `event_set!` enum with a codec and a registry, so every kind has its schema version and golden fixture. | Accepted (owner, 2026-11-09) |
| [ADR 0019](adr/0019-plane-separation-over-dev-closures-and-policy-driven-planes.md) | Plane membership and the purity and independence roles are data in `architecture.toml` (`[planes]`, `[purity]`), pinned by a repository test, instead of dev-dependency closures. | Accepted (owner, 2026-11-09) |
| [ADR 0020](adr/0020-control-plane-time-and-the-journal-s-recorded-at.md) | The control plane's `Clock` port reads wall-clock milliseconds since the Unix epoch; every persisted instant is such a reading, and the journal records `recorded_at`. Amended 2026-11-10: the data plane reads directive deadlines in the control plane's clock by an offset to its monotonic clock taken at the handshake (`Welcome.cp_clock`), falling back to its wall clock at receipt without it. | Accepted (owner, 2026-11-09; amendment 2026-11-10) |
| [ADR 0021](adr/0021-a-storage-neutral-stream-scoped-event-store.md) | The `Journal` port follows the stream-scoped event store design (`doc/event-store.md`): no global order, readers enumerate streams and read each after a revision. Amends ADR 0008; amended by 0034. | Accepted |
| [ADR 0022](adr/0022-strategic-ddd-with-a-data-oriented-implementation.md) | DDD is strategic (contexts, language, consistency boundaries in `doc/domain-model.md`); code is data-oriented: plain data, free pure functions and tables. | Accepted |
| [ADR 0023](adr/0023-fake-tool-binaries-may-wait-in-real-time.md) | Fake tool binaries may wait in real time (DP-03). | Accepted (owner, 2026-11-09) |
| [ADR 0024](adr/0024-the-data-plane-owns-host-resource-accounting.md) | The data plane accounts for and enforces host resources (memory, disk, macOS-guest slots incl. foreign VMs), refuses directives that do not fit and reports capacity; the control plane allocates only within reported capacity (OD4). Amended by 0052. | Accepted |
| [ADR 0025](adr/0025-quarantine-keeps-evidence-and-unknown-resolves-only-by-observation.md) | Quarantine whenever ownership or an outcome cannot be proven; never auto-delete a quarantined VM; capacity loss accepted; `Unknown` resolves only by re-observation, no operator assertion (OD9, OD10). | Accepted |
| [ADR 0026](adr/0026-provider-instance-identity-in-the-ownership-proof-and-an-external-epoch-floor.md) | Ownership proof includes the provider instance id (random MAC per clone, re-observed before delete); external epoch floor in `TART_HOME` (OD6, OD7). Amended by 0053. | Accepted |
| [ADR 0027](adr/0027-trusted-only-trust-tier-in-v0-x.md) | Trusted-only tier in v0.x; untrusted offers declined before acquire; `allow_untrusted_prs` refused (OD3). Partly superseded by 0090: classify-before-acquire on GHES only. | Accepted |
| [ADR 0028](adr/0028-scale-sets-only-with-prepared-unregistered-vms.md) | Scale sets only, no classic mode; only prepared, unregistered VMs ahead of demand, no registered standby (OD18, OD8). Amended by 0048 (registration token as an auth-chain step only; accepted by the owner, 2026-11-10). Amended 2026-12-22 (CP-11, accepted by the owner): demand counts the trusted jobs that wait, `totalAssignedJobs` only its ceiling. | Accepted; amended by the owner, 2026-12-22 |
| [ADR 0029](adr/0029-registration-reaper-and-the-wire-behaviour-of-pause-drain-and-safe-mode.md) | Registration aggregate and reaper; `maxCapacity` and acquisition under pause, drain and safe mode (OD11, OD15). | Accepted |
| [ADR 0030](adr/0030-runner-baked-into-the-image-with-refresh-tooling.md) | Runner baked in, self-update off, breaker on expiry, `mayfly image refresh` (OD12). | Accepted |
| [ADR 0031](adr/0031-service-modes-and-the-internal-watchdog.md) | `mayflyd` in the foreground by hand or under launchd; internal watchdog plus `KeepAlive` (OD16, OD17). Amended 2026-11-12: Ctrl-C escalates (a graceful stop of idle VMs, a warning, then P24); SIGTERM stays P24. Amended 2026-12-22 (RT-05b): the stop removes listening runners at GitHub and follows jobs to their end. Amended 2026-12-22 for the split roles: Ctrl-C in a shared terminal stops the data plane at once (ADR 0094). | Accepted; amended by the owner, 2026-11-12 and 2026-12-22 |
| [ADR 0032](adr/0032-support-softnet-with-the-daemon-kept-non-root.md) | Support Softnet; privilege model by NET-01's ADR; the daemon stays non-root (OD19). | Accepted |
| [ADR 0033](adr/0033-secret-providers-selected-by-uri.md) | `SecretProvider` port, backends selected per secret by URI (`keychain:`, `file:`, `env:`, `exec:`) (OD20). | Accepted |
| [ADR 0034](adr/0034-event-store-choices-for-directives-receipts-epochs-snapshots-and-rebuild.md) | Directives as events (no outbox table), refusal receipts bound to a revision, epochs now, model before delivery, snapshots, online projection rebuild (E2, E3, E6–E9). | Accepted |
| [ADR 0035](adr/0035-postgresql-contract-tests-in-docker-and-knossos-as-the-store-lab-checker.md) | PostgreSQL contract tests in Docker everywhere, failing closed; Knossos checks the store lab (E4, E5). | Accepted |
| [ADR 0036](adr/0036-no-telemetry-and-a-local-diagnostics-bundle.md) | No telemetry ever; a local, redacted `mayfly diagnostics bundle` sent by hand (P2). | Accepted |
| [ADR 0037](adr/0037-a-per-vm-shim-owns-each-tart-run-process.md) | A per-VM shim (`mayfly vm-shim`) owns each `tart run`; re-adoption on start; stop only via `tart stop` (OD1). | Accepted |
| [ADR 0038](adr/0038-jit-delivery-through-tart-exec-with-a-checked-guest-identity.md) | JIT over `tart exec -i` stdin to the exact VM after the lock-PID and instance-id checks; GitHub confirms the runner online; no SSH (OD5). | Accepted |
| [ADR 0039](adr/0039-clones-only-from-local-service-owned-image-bases.md) | Never pull at job time; clones only from local service-owned bases; `mayfly image refresh <pool>` (OD13). | Accepted |
| [ADR 0040](adr/0040-one-scale-set-per-pool-at-organisation-scope.md) | One scale set per pool, organisation scope, never deleted automatically (OD14). Amended 2026-11-11 (owner, GH-00R): enterprise scope unsupported (no App auth there); several organisations next (GH-07). | Accepted |
| [ADR 0041](adr/0041-aggregatestore-one-write-path-intent-digests-and-refusals-bound-to-every-read.md) | `AggregateStore`'s write path; refusal receipts bound to every stream the decision read; `CommandBody` with a canonical intent digest; derived event ids; `ARCH-single-append`. Amends 0034 (E3). | Accepted (owner, 2026-11-09) |
| [ADR 0042](adr/0042-a-frame-of-an-older-session-is-answered-unknown-never-refused.md) | A frame of an older session is answered `Unknown`, never refused (amends plan §3.2's `stale_epoch`). | Accepted (owner, 2026-11-09) |
| [ADR 0043](adr/0043-upgrades-jump-forward-any-distance-rollback-is-one-release-deeper-rollback-restores-a-backup.md) | Forward upgrades of any distance (upgrade matrix from every release); rollback one release; deeper rollback restores the pre-migration backup (`mayfly restore`); older build refuses writes on newer streams; deep-rollback recovery quarantines what it cannot prove (OD2). | Accepted (owner, 2026-11-09) |
| [ADR 0044](adr/0044-homebrew-distributes-and-updates-mayfly-mayfly-uninstall-purge-removes-what-it-created.md) | Homebrew distributes and updates; no self-update; `brew uninstall` removes the program; `mayfly uninstall --purge` removes what mayfly created, with ownership proof (P1, P3). | Accepted (owner, 2026-11-09) |
| [ADR 0045](adr/0045-the-github-app-permission-list-is-a-published-commitment.md) | The minimal GitHub App permission list and the reason for each is published; widening needs docs and an ADR first; `doctor` warns on excess (P4; list to be verified by GH-00/HW-02). Amended 2026-11-12 (owner, GH-00S): the list, "Self-hosted runners: Read and write" and "Actions: Read", optionally "Actions: Write" and "Administration: Read". (`doc/github-scaleset.md` §13). | Accepted (owner, 2026-11-09) |
| [ADR 0048](adr/0048-our-own-scale-set-client-informed-by-reading-actions-scaleset.md) | mayfly writes its own idiomatic Rust Scale Set client, informed by reading `actions/scaleset` (MIT) and copying no code or tests; the protocol is specified in `doc/github-scaleset.md` and pinned by our own fixtures; the fake is built from that spec and GH-00; any copied upstream fragment ships in `THIRD-PARTY-NOTICES`. Amends 0028 (registration token as an auth-chain step only; accepted 2026-11-10). Amended 2026-11-11 (owner, PLAN-01, GH-00R): every fact carries its evidence strength; "until GH-00's capture" reads "until it is server-observed". | Accepted (owner, 2026-11-10) |
| [ADR 0052](adr/0052-no-defaults-for-unknown-facts-the-data-plane-fails-safe.md) | The data plane assumes no fact it does not have: an unknown VM size or guest, or a listing not read yet, makes the dimension unknown; what needs it is refused `capacity_unknown`; `CapacityReported` lists the unknown dimensions with their causes and nothing free; protocol 1.1, compatible. Amends 0024. | Accepted (owner, 2026-11-10) |
| [ADR 0053](adr/0053-destructive-data-plane-directives-are-idempotent-by-outcome.md) | `DeleteVm` is "ensure absent" (a complete re-observation without the target is `Done`), `StopVm` of a proven stopped VM is `Done`; a mismatching present target is still refused; an incomplete re-observation is `Unknown{listing_incomplete}`, never `Done`. Amends 0026; amended by 0066. | Accepted (owner, 2026-11-10) |
| [ADR 0066](adr/0066-a-vanished-vm-is-quarantined-as-a-desync.md) | A `StopVm` or `StartVm` whose recorded VM a complete listing shows absent is refused `target_absent` and the attempt quarantined `vm_vanished_externally` for review (a desync, never read as stopped or lost, not released by the inventory); status and the diagnostics bundle name it; a start refused `proof_mismatch` quarantines too; protocol 1.2, written `proof_mismatch` below. Amends 0053. Amended 2026-11-11 (DEC-07): a recorded VM absent from a complete listing, found by a stop, a start or the inventory, records `VmVanished` and closes the attempt (no quarantine); the `attempts` view's `desync`, the breaker counts it; quarantine only for a present, mismatched VM. | Accepted (owner, 2026-11-10); amended 2026-11-11 (owner) |
| [ADR 0064](adr/0064-github-client-crypto-and-tls-aws-lc-rs-and-rustls-no-jwt-crate.md) | The GitHub client's crypto and TLS: `aws-lc-rs` as the `rustls` provider and for RS256, `rustls-platform-verifier`, `reqwest` 0.13, the App JWT built by hand (no JWT crate). Amends foundation.md §2.4. | Accepted (owner, 2026-11-10) |
| [ADR 0069](adr/0069-the-capacity-carve-keeps-the-headroom-and-what-quarantines-owe.md) | The capacity carve: an open pool keeps its headroom and what its quarantines owe ahead of later pools (`EXACT`); per pool, `capacity_policy = "demand"` keeps only for the VMs it waits for (`DEMAND`), default `"exact"` until GH-00 answers whether `maxCapacity` caps `totalAssignedJobs`. Refines 0024. Amended 2026-11-11 (owner, GH-00R): public evidence says it caps it at 0; `demand` stays an explicit, experimental opt-in. Amended 2026-12-22 (CP-11, accepted by the owner): a `demand` pool's `waiting` counts trusted jobs. | Accepted (owner, 2026-11-10); amended 2026-12-22 (owner) |
| [ADR 0076](adr/0076-quarantine-stops-deregister-first.md) | The automatic stop of a quarantined VM whose runner may be registered waits for P11's deregistration (I21): confirmed, it stops; busy, the VM runs until the runner exits; unanswered, it waits. Amends 0025. | Accepted (owner, 2026-11-10) |
| [ADR 0087](adr/0087-service-owned-image-bases-a-durable-record-a-booted-base-and-pull-verification.md) | Service-owned image bases: mayfly's own private `TART_HOME`; a durable, fail-closed registry of the bases it made, kept on the data plane as host evidence; the Reserved → … → Ready → Retiring state machine with recovery by observation; clone only from a revalidated Ready base, never delete a quarantined one; full verification from a raw manifest fetched by digest; signature policy recorded. Amends 0039. | Accepted (owner, 2026-11-11) |
| [ADR 0090](adr/0090-trust-on-github-com-every-assigned-job-s-run-looked-up-before-a-runner.md) | Trust on github.com, where jobs are assigned with no offer: any plan, public repositories allowed, no runner group required; every assigned job's repository must be configured and its workflow run is looked up ("Actions: Read"), and a runner starts only for a job classified trusted (the pool's `allowed_events`, a default list); the hard boundary is every image's in-guest job-started hook, which fails an untrusted job before any step; refusals are journaled and logged (`job_refused`); a refused job holds nothing and goes to a refusal sink (a disposable Linux VM whose hook fails it, `maxCapacity` pinned meanwhile) or, with `cancel_refused_runs`, is cancelled; `check_fork_pr_setting` is an option; GHES keeps 0027. Partly supersedes 0027. | Accepted (owner, 2026-11-11 and 2026-11-12) |
| [ADR 0091](adr/0091-the-daemon-s-composition-one-run-per-session-its-configuration-and-identity.md) | The daemon's composition (RT-02): the host id generated once and never replaced, `[images]` required by `mayflyd`, a link that ends is a run that ends (a new run mints the new epoch), the start-up `ReportInventory` sent outside the journal (an exception to ADR 0034), the platform's standard places when the configuration names none (owner, 2026-11-12); and (OPS-02) the image manifest, a TOML file of schema 1, digest-pinned only, the guest agent required; `Verified` means the manifest passed `mayflyd`'s checks against its deployment (a mismatch refuses the start, never a permanent rejection; the content is verified at the pull); a manifest's runner pin joins the data plane's pin table; the journal's manifest stays `{os, runner_version, revision}`. | Accepted (owner, 2026-12-21), a start refused when a manifest is writable by group or others included (built by OPS-10); decision 3 amended by ADR 0094; decision 8 amended (owner, 2026-12-23): the configuration and each file's owner refused too, the folders warned about (OPS-12) |
| [ADR 0092](adr/0092-the-metrics-endpoint-opt-in-loopback-only-pulled.md) | The metrics endpoint (RT-04): opt-in `[metrics] listen`, loopback only, a loopback `Host` required, shown in `status` and noted "metrics off" by `doctor`; pulled, never pushed; a taken port refuses the start (73), a local squatter recorded as a limitation in `doc/security.md`; counters counted from journal rows where a projection holds them (fnd §5.5 amended); labels bounded, an attempt row's pool included; logs JSON on stderr only, INFO by default. | Accepted (owner, 2026-12-21) |
| [ADR 0093](adr/0093-a-delivery-worker-wakes-when-a-marked-stream-falls-due.md) | A delivery worker wakes when a marked stream falls due (LNK-01): a dead run's lease or a failed stream's backoff ends the wait, not the once-a-minute catch-up; a stream that keeps failing is handled about 10 times in its first minute, then about 3 times a minute. | Accepted (owner, 2026-12-22) |
| [ADR 0094](adr/0094-split-roles-the-two-planes-as-two-processes-over-a-unix-socket.md) | Split roles (LNK-01), EXPERIMENTAL: `--role control` serves `link.sock`, `--role data` connects, each admitting only its own user (no privilege separation); a lost peer is waited for; one lock per plane; frames of at most 4 MiB, 10 s for a hello, 0.1 s to 5 s between tries. | Accepted (owner, 2026-12-22) |
| [ADR 0097](adr/0097-mayfly-s-own-in-guest-launcher-installed-into-every-base.md) | mayfly's own in-guest launcher (IMG-01): the crate `mayfly-launcher` on a `guest` plane of its own, installed into every base while it is materialised, shipped in the release archive; one runner per guest for ever. | Proposed |

Decided by the owner on 2026-11-09 after the rows above: **OD2** upgrade and rollback (ADR 0043),
**P1/P3** Homebrew and `mayfly uninstall --purge` (ADR 0044), **P4** the published App permission
list (ADR 0045). Decided on 2026-11-10: inspect `actions/scaleset`, never port it (ADR 0048,
DEC-03); at the KER-08 checkpoint, no defaults for unknown facts (ADR 0052), idempotent
destructive directives (ADR 0053) and ADR 0048's amendment of ADR 0028 accepted (DEC-04); a
vanished VM quarantined as a desync (ADR 0066), deadlines by the handshake's clock offset (ADR
0020's amendment) and the Apalache lane weekly only (DEC-05); ADR 0064 accepted, the event
store's `storeOnlyStep` kept at depth 4 (weekly), ADR 0069 accepted with a per-pool `DEMAND`
option (default `EXACT`) and quarantine stops deregistering first (ADR 0076) (DEC-06). Decided on 2026-11-11 (DEC-07):
ADR 0058 accepted (the secrets adapter's command runner); a vanished VM converges like a
controller's, its desync recorded and its attempt closed (ADR 0066's amendment). Decided on
2026-11-11 (PLAN-01): the scale-set spec is settled from public evidence first (GH-00R; read,
never port, ADR 0048), GH-00 shrinks to the live remainder recorded in HW-02's session, and the
real-Tart lane becomes one command the owner runs from a terminal (HW-01X, `cargo xtask hw01`;
`hardware.yml` optional); GH-00R and HW-01X record the dated amendments of ADRs 0048 and 0015.
Decided on 2026-11-11 (GH-00R): `capacity_policy = "demand"` stays, experimental, since public
evidence says `maxCapacity` 0 gets nothing assigned (ADR 0069 amended); organisation scope only,
enterprise unsupported, several organisations next (ADR 0040 amended, GH-07). Decided on
2026-11-11 and 2026-11-12 (GH-00R, ADR 0090): on github.com a runner starts only for a job whose
workflow run was looked up and classified trusted; any plan and public repositories work;
cancelling refused runs and the fork-PR setting check are options, default off. Decided on
2026-11-12 (GH-00S, ADR 0090 amended, ADR 0045 amended): every image's in-guest job-started hook
is the hard trust boundary (IMG-02); the allowed events are a per-pool default list; refused jobs
hold nothing and go to a refusal sink (IMG-03) or, optionally, are cancelled; the hold, its
release window and the operator release are withdrawn (GH-09); the App permission list is
accepted. Decided on 2026-12-21 (RT-04, ADR 0092 accepted): the metrics endpoint is opt-in,
loopback only and shown in `status` (`doctor` notes "metrics off"); logs go to stderr only at
INFO by default (OPS-01 rotates them or documents that it does not); a taken metrics port keeps
refusing the start (73), its squatter a limitation in `doc/security.md`; fnd §5.5 counts a
business counter from journal rows where a projection holds them, else after commit; plan §12
gains `{pool}` on the assigned-jobs and poll-age gauges and the assigned-jobs gap, any
`{organisation}` label left to GH-07; the families without a producer go to RT-04B, RT-04C and
SEC-01. Decided on 2026-12-21 (FND-07M, ADR 0003 amended): the native macOS CI job is paused
behind the repository variable `MAYFLY_MACOS_CI` (runs only when `on`, case-insensitively) while the owner has no
hosted macOS minutes; `required` accepts its skip only while the switch is off, and until it is
back on commits are verified for macOS only by the Linux `cross` Clippy (fnd §7.2 item 6).
Decided on 2026-12-22 (E2E-02's findings): the per-push backlog test queues 100 jobs and runs the
first four to their end, and all 100 run weekly and by hand (E2E-03); only jobs classified trusted
count as demand, before any public repository is allowed, and a surplus listening runner is retired
after the 5-minute hysteresis, before two pools share a host (CP-11); until IMG-03, a public
repository requires `cancel_refused_runs` (ADR 0090, amended), and neither the release nor the
cutover waits for IMG-03; the runner-status period stays
10 s until HW-01 measures shorter ones; the stall after a SIGKILL is reproduced and fixed with
LNK-01.
Still planner defaults: the remaining sub-items of **OD20** (socket
authorisation, audit). Owner items still pending: the branch ruleset (FND-04), the live remainder
of the scale-set spec (GH-00, in HW-02's session), the real-Tart report (HW-01) and turning the
macOS CI job back on (FND-07M).

## Rules for every task

1. **Read first:** this file's Decisions, then the sections the task cites, then existing files it
   changes. Do not read the spec documents whole.
2. **Green after every task:** the live gate passes on the exact tree you commit.
3. **Commit:** exactly one DCO-signed commit per task, subject `<ID>: <summary>`, body says why and
   carries an `Impact:` line, trailer block last (`Signed-off-by`, `Co-Authored-By`,
   `Claude-Session`, written by hand). Implementing agents never push, tag or change remote settings.
4. **Tests:** `should_<outcome>_when_<condition>`, `// given` / `// when` / `// then`. No sleeps in
   deterministic tests (fake clock, `tokio::time::pause`, channels); no mocking frameworks; tempdirs
   and port 0. A test lives at the lowest level that can fail for the reason it exists (ver §2).
5. **No silencing:** no `#[ignore]`, no `#[allow]`/`#[expect]` without an `architecture.toml`
   exception citing an ADR, no production `todo!`/`unimplemented!`/`dbg!`. Never delete a failing
   test, weaken a modelled invariant or rewrite a golden fixture to get green.
6. **New crate or dependency:** `members` + `architecture.toml` in the same commit; third-party
   crates added with `cargo add` (latest stable, locked) and listed in the crate's external
   allowlist; named with its reason in the commit message.
7. **Model first:** a change to lifecycle, scheduling, recovery, the scale-set session or the link
   updates the Quint model, its scenarios and the conformance driver before the Rust code.
8. **Decisions:** a new or reversed architectural decision adds an ADR (`cargo xtask adr new`,
   with `--number N` when reserved), or amends or supersedes one, in the same commit, together
   with the tests and rules that pin it. An ADR is a record, not a rule: when a better option
   appears, propose the change on the record instead of following or ignoring the old one.
   Agents never flip Proposed to Accepted; an agent's amendment of an Accepted ADR is marked
   proposed until the owner accepts it.
9. **Scope:** do not edit `CLAUDE.md` or `.claude/` (maintained by the orchestrator); report a
   needed change instead.
10. **Owner-only criteria** start with `(owner)`: deliver everything up to them and report them as
    pending.
11. **Parallelism:** tasks run concurrently only in separate worktrees with disjoint file sets; the
    shared files (`Cargo.toml`, `Cargo.lock`, `architecture.toml`, `tools/xtask/`, the model
    registry) follow the orchestrator's serialisation table.

**Model key:** `opus` — design, security boundaries, concurrency, protocols, formal models, the
architecture checker. `sonnet` — well-specified implementation. `haiku` —
mechanical docs and config.

**Review checkpoints (⛳):** after a ⛳ task lands green, the orchestrator runs `/review` plus an
adversarial second review over the range since the previous `checkpoint-*` tag, lands the fixes,
tags `checkpoint-<ID>` locally and reports to the owner. Checkpoints: **FND-04** (gate + CI), **DDD-01** (domain model),
**KER-08** (kernel and models), **ES-04** (journal), **ES-09** (the store on two engines),
**E2E-01** (walking skeleton), **E2E-02**
(scale-set demand), **VER-04** (fault lab), **OPS-03** (release).

## Overview

| ID | Title | Depends on | Model | ⛳ |
|---|---|---|---|---|
| FND-01 | Workspace, toolchain, crate stubs, licences, repo hygiene | — | sonnet | |
| FND-02 | Port xtask core and architecture law from site-preview | FND-01 | opus | |
| FND-03 | ADRs for D1–D15 and the ADR index | FND-02 | haiku | |
| FND-04 | CI, security and supply-chain workflows | FND-02 | sonnet | ⛳ |
| FND-05 | nextest profiles, testkit poll helper, coverage stage | FND-04 | sonnet | |
| FND-05G | Make the test that runs all of `cargo xtask architecture` faster | FND-05 | sonnet | |
| FND-05H | A real guest's tests wait patiently, and a failed build names its step | FND-05, IMG-01 | opus | |
| FND-06 | Formal toolchain: Quint and Apalache pins, `formal` stages | FND-04 | sonnet | |
| FND-07 | ADR parser: `Rejected` status and decider annotations | FND-02 | haiku | |
| FND-07M | Pause the native macOS CI job behind a repository switch | FND-04 | sonnet | |
| ARCH-01 | Align the architecture policy with fnd §2–§3 | FND-04 | opus | |
| ARCH-02 | Close the checker bypasses of the second FND-04 review | ARCH-01 | opus | |
| ARCH-03 | Close the third FND-04 review's bypasses; checker threat model | ARCH-02 | opus | |
| ARCH-04 | Architecture rules behind the event shape tracer; KER-03G leftovers | ARCH-03, KER-03 | opus | |
| ARCH-05 | `ARCH-secret-serialize` keyed by path, not by a type's simple name | ARCH-04 | opus | |
| ARCH-06 | Every test named in a comment or a document exists | ARCH-05 | opus | |
| ARCH-07 | What the review of ARCH-06 and VER-12 left open | ARCH-06, VER-12 | opus | |
| ARCH-08 | A test's child with a cleared environment keeps `LLVM_PROFILE_FILE` | IMG-01 | opus | |
| KER-01 | Shared kernel: ids, VM names, generations, epochs, fences, ownership proof | FND-02 | sonnet | |
| DDD-01 | Event storming and domain model: contexts, language, aggregates | KER-01 | opus | ⛳ |
| DEC-01 | Record the owner's decisions as ADRs and apply them to the documents | DDD-01 | opus | |
| DEC-02 | Record the owner's upgrade, distribution and ADR decisions (ADRs 0043-0045, batch acceptance) | DEC-01 | opus | |
| DEC-03 | Specify the Scale Set protocol (`doc/github-scaleset.md`); ADR 0048, our own client | DEC-02 | opus | |
| KER-02 | CP↔DP protocol messages, versions, SecretHandle, link ports | KER-01, FND-06, DEC-01 | opus | |
| KER-03 | Event-sourcing kernel: aggregate, event registry, goldens, determinism | KER-01 | opus | |
| KER-04 | Lifecycle model and `Attempt` aggregate | KER-03, FND-06, DEC-01 | opus | |
| KER-05 | Scheduling model, `Host`/`Pool` aggregates, capacity policy | KER-03, FND-06, DEC-01 | opus | |
| KER-06 | Scale-set model, `ScaleSet` aggregate, demand, trust | KER-03, FND-06, DEC-01 | opus | |
| KER-09 | Registration model and `RunnerRegistration` aggregate | KER-03, FND-06, DEC-01 | opus | |
| KER-07 | Recovery model and decision table | KER-04, KER-05, KER-09, DEC-01 | opus | |
| KER-10 | Operations aggregates: `HostRun`, `RecoveryPlan`, `QuarantineCase`, effective mode | KER-03, KER-07 | opus | |
| KER-10F | Review fixes: per-stream plan heads, fenced plan epoch, plan exit restarts, crash loop at mint, resolution proof | KER-10 | opus | |
| KER-10G | Review fixes: typed plan reads, current-revision plan units, plan exit only while recovering | KER-10F | opus | |
| KER-11 | Image catalog: `Image`, `ImagePlacement` | KER-03, KER-02 | sonnet | |
| KER-08 | Data-plane domain: executor, supervisor, resource ledger, fencing | KER-02, DEC-01 | opus | ⛳ |
| DEC-04 | Record and implement the KER-08 owner decisions (ADRs 0052, 0053; 0028 amended) | KER-08 | opus | |
| DEC-05 | Record and implement the owner decisions of 2026-11-10: ADR 0066, ADR 0020's amendment, a weekly formal lane | DEC-04, DP-01 | opus | |
| DEC-06 | Record and implement the owner decisions of 2026-11-10 (round 7): ADRs 0064, 0069 with `DEMAND`, 0076; store-only depth 4 | DEC-05, KER-05, KER-04, KER-09 | opus | |
| DEC-07 | Record and implement the owner decisions of 2026-11-11: ADR 0058 accepted; a vanished VM converges (ADR 0066 amended) | DEC-06, ES-04 | opus | |
| ES-01 | Storage-neutral journal port, memory journal, journal contract (landed) | KER-03 | opus | |
| ES-01F | Align the landed journal port with the owner's decisions and its review | ES-01, DEC-01 | opus | |
| ES-02 | SQLite journal adapter: schema, triggers, classification, five modes | ES-01F | opus | |
| ES-03 | `AggregateStore`: single write path, receipts, epochs, retry, reactors | ES-01F | opus | |
| ES-03R | Remaining store rules: `ARCH-no-global-order`, `ARCH-journal-sql`, `ARCH-migration-frozen`, `fixtures.lock` | ES-02, ES-03 | opus | |
| ES-04 | Projections: stream-local inline specs, generations, rebuild, first read models | ES-02, ES-03 | sonnet | ⛳ |
| ES-06 | Event-store Quint model and scenarios | FND-06, ES-01F | opus | |
| ES-05 | Durable delivery ledger, worker and `catch_up`; the directive relay | ES-02, ES-03, ES-06 | opus | |
| ES-07 | Event-store conformance driver over memory and SQLite | ES-06, ES-05, VER-01 | opus | |
| ES-08 | Snapshots: port, memory and SQLite, worker, snapshot + tail load | ES-03, ES-07 | opus | |
| ES-09 | PostgreSQL adapter in Docker, schema parity, `contract-postgres` stage and CI job | ES-04, ES-05, ES-08 | opus | ⛳ |
| ES-10 | Store lab: worker, store workloads, Knossos checker, mutants | VER-03, ES-05, ES-09 | opus | |
| ES-11 | Compatibility harness N → N+1 → N and upgrade matrix | OPS-03, ES-09 | sonnet | |
| ES-12 | Online projection rebuild: shadow generations, dual writes, cutover fence | ES-04, ES-05, ES-07 | opus | |
| ES-13 | Release a consumer's claims when a run ends in order | LNK-01 | sonnet | |
| ES-14 | The SQLite journal reaches the disk on macOS (`fullfsync`); before the first tag | ES-02 | sonnet | |
| ES-15 | The copy before a migration is whole, checked and never trusted blindly | ES-02 | opus | |
| ES-16 | The journal in crates of its own that know nothing of runners or VMs; after the first release | ES-08, OPS-08 | opus | |
| ES-17 | The store as a library of its own, published | ES-09, ES-10, ES-16 | opus | ⛳ |
| ES-18 | A new process ends the leases of the dead one, model first; before HW-03 | LNK-01, ES-13 | opus | |
| CP-01 | Commands and queries (CQRS rule live), operator use cases | ES-04, KER-05 | sonnet | |
| CP-02 | Attempt saga and directive relay as durable consumers | ES-05, KER-04, KER-02 | opus | |
| CP-03 | Reconciler: desired vs reported capacity, admission, retirement | CP-02, KER-07 | opus | |
| CP-04 | Observation inbox and startup recovery / safe mode | CP-03, KER-10 | opus | |
| CP-04B | Our non-VM use in the capacity report | CP-04, DP-07 | sonnet | |
| CP-04C | Hold an attempt's cleanup after adoption | CP-04 | opus | |
| CP-04D | Resolve a directive in flight at a restart by the recovery inventory | E2E-01 | opus | |
| CP-05 | Registration manager and reaper | KER-09, GH-03, CP-02 | opus | |
| CP-06 | Breaker, quarantine and Unknown-escalation policies | KER-10, CP-03 | sonnet | |
| CP-07 | Image placement manager | KER-11, DP-07 | sonnet | |
| CP-08 | Terms policy P4: a pool's terms applied on every host | CP-07, RT-02 | sonnet | |
| CP-09 | Activation grant: P9's `GrantActivation` and `BeginActivation` from the reconciler | CP-05, CP-03, KER-06G | opus | |
| CP-10 | Start reserved leases: P2's driver in the reconciler pass | CP-03, CP-07, CP-09, VER-09 | opus | |
| CP-11 | Demand counts trusted waiting jobs only; surplus listening runners retired, model first | CP-05, CP-09, CP-10, GH-08, E2E-02 | opus | |
| CP-12 | A busy orphaned runner is asked to retire once an interval, not in a loop during a graceful stop, model first | CP-11, GH-12, RT-05a | opus | |
| CP-13 | Trusted jobs that wait beyond `totalAssignedJobs`: a WARN when it lasts, and their expiry on evidence | CP-11 | opus | |
| CP-14 | A stop or a drain retires at once an activation whose registration was never requested, model first | CP-12, RT-05b | opus | |
| CP-15 | A stop or a host drain advertises no room for new jobs, model first | CP-11, RT-05b | opus | |
| CP-16 | No VM is placed on a host whose capacity report shows pressure, model first | CP-06 | opus | |
| CP-17 | A launch nobody answers does not hold its slot for good, model first | CP-06 | opus | |
| CP-18 | One table of every refusal reason and what follows from it | CP-16 | opus | |
| CP-19 | A restarted data plane's capacity reports replace the ones before it, model first | CP-04 | opus | |
| CP-20 | A capacity report that could not be recorded is asked for again | CP-19 | opus | |
| CP-21 | `mayfly status` and `doctor` say why a job waits | CP-16 | opus | |
| CP-22 | A reservation that cannot start is released at once when another host has room, model first | CP-16 | opus | |
| CP-23 | A refusal of something never tried does not count for the breaker, model first; before the first tag | CP-18, CP-20 | opus | |
| CP-23F | A VM that boots does not end the pace of a launch refused, model first | CP-23, CP-30 | opus | |
| CP-24 | A VM found gone after its job is no failure of the image, model first | CP-18 | opus | |
| CP-25 | A cleanup the host declines waits instead of quarantining, model first | CP-18, CP-20 | opus | |
| CP-26 | An image placement the host declines waits for room, and an unknown one is always settled, model first; before the first tag (release blocker) | CP-18, CP-20, CP-23 | opus | |
| CP-27 | Preparing a base takes its memory and macOS guest on both planes, model first | CP-18, CP-26 | opus | |
| CP-28 | A table of what the data plane makes of each provider, image, guest and launch error | CP-18 | opus | |
| CP-29 | An image that was pulled or made ready, its answer lost, is settled by any later listing, model first: goes into CP-26 | CP-20, DP-08 | opus | |
| CP-30 | A host that keeps refusing a pool is tried ever less often, model first | CP-18, CP-20 | opus | |
| CP-31 | A failed image placement is requested again, model first; before the first tag (release blocker) | CP-26, CP-38, OPS-01C (commit 4) | opus | |
| CP-32 | The reconciler measures time with a clock that is never set back | CP-30 | opus | |
| CP-33 | A scale set is not told of prepared VMs that cannot be granted, model first; before HW-03 | CP-09 | opus | |
| CP-34 | A stop leaves no stream leased: every delivery loop ends the event in hand and releases it | CP-06 | opus | |
| CP-35 | An effect that did not begin costs no try, model first; with OPS-01C's commits 6 to 8 | CP-17, OPS-01C (5c) | opus | |
| CP-36 | An unread VM says why | CP-35 | sonnet | |
| CP-38 | A hanging clone holds up no other clone of its base; before CP-31's rule for open bases | CP-26 | opus | |
| DP-08 | Image listing on the link: resolve `Unknown` placements after a restart | CP-07, VER-09 | opus | |
| DP-09 | Observe a runner's exit: `RunnerExited` from the guest's runner status | DP-05, LNK-02, RT-07 | opus | |
| DP-10 | A VM gone between `tart list` and `tart get` is observed absent; the listing stays complete, model first | DP-04, TART-01, DEC-07 | opus | |
| DP-11 | Run the registry's token flow against the fake registry | DP-07, VER-09 | sonnet | |
| DP-01 | Data-plane executor and observer, resource ledger, fake provider | KER-08 | opus | |
| DP-02 | In-process link transport and link contract suite | KER-02 | sonnet | |
| DP-03 | `mayfly-fake-tart` binary with fault knobs (landed) | FND-02 | sonnet | |
| DP-04 | Process runner, per-VM shim and Tart adapter, VmProvider contract suite | DP-01, DP-03 | opus | |
| DP-05 | Guest transport (`tart exec`) and runner launcher | DP-04 | opus | |
| DP-06 | Host resource probes | DP-01 | sonnet | |
| DP-07 | Image cache directives and `ImageStore` port | DP-04, KER-11 | opus | |
| SIG-01 | Image signature verification for pools that require it | DP-07, SEC-02 | opus | |
| NET-01 | Softnet privilege model: design, ADR, `doctor` checks | DP-04 | opus | |
| RT-01 | Config schema, validation, state-dir lock | KER-01 | sonnet | |
| SEC-02 | `SecretProvider` port and backends by URI | RT-01 | opus | |
| RT-02 | Composition: wiring, supervision tree, startup, `mayflyd` | CP-04, DP-02, DP-04, DP-06, ES-05, RT-01, SEC-02 | opus | |
| RT-03 | Operator socket API and `mayfly` CLI | RT-02 | sonnet | |
| RT-04 | Observability: tracing JSON, metrics, redaction tests | RT-02 | sonnet | |
| RT-04B | Journal-derived metrics: directives, job results, registrations, provision time | RT-04 | sonnet | |
| RT-05a | Terminal mode: escalating Ctrl-C, a graceful stop of idle and Prepared VMs | RT-02, CP-10 | opus | |
| RT-05b | Terminal mode over real jobs: deregistration on stop and the Busy wait | RT-05a, GH-04, GH-08, GH-10, RT-07, LNK-02 | opus | |
| RT-06 | Measured host sizing | RT-02, DP-06, DP-07 | opus | |
| RT-04C | Host-reported metrics: capacity, disk free, orphans, reconcile errors | RT-04, CP-04B, RT-06 | sonnet | |
| RT-07 | `mayflyd`'s GitHub wiring: the client, the registration manager and the reaper | CP-05, GH-04, RT-02 | sonnet | |
| RT-08 | Recovery plan drawer, `mayfly recover` and `mayfly safe-mode enter` | RT-03, RT-07 | opus | |
| RT-09 | A journal query by `recorded_at` for `mayfly events --since` | RT-03, ES-09 | sonnet | |
| RT-10 | `mayfly status` names a run that is stopping and what it waits for | RT-03, RT-05b | sonnet | |
| E2E-01 | Walking skeleton: static demand, fake-tart, one job end to end | RT-03, DP-05, VER-09, CP-10, DP-09 | opus | ⛳ |
| GH-00R | Settle the scale-set spec from public evidence | DEC-03 | opus | |
| GH-01 | `mayfly-fake-github`: Scale Set and REST fake server | FND-02, GH-00R, DEC-03 | opus | |
| GH-02 | GitHub App auth, HTTP client, rate limits | RT-01, SEC-02, DEC-03 | sonnet | |
| GH-03 | Scale Set client and recorded-fixture contract | GH-01, GH-02 | opus | |
| GH-02H | GitHub transport hardening: service and queue host rule, HTTP/2 health, JIT throttling | GH-02 | sonnet | |
| KER-06G | `ScaleSet` aggregate follows GH-00R's model: assigned-job classification, numbering restart, scale set re-created | KER-06, GH-00R | opus | |
| GH-04 | Listener use case: inbox, statistics demand, acquire policy, ack after commit | GH-03, KER-06G, CP-04 | opus | |
| GH-11 | (Not planned: owner, 2026-12-22, see GH-15) GHES: plan the acquirable jobs listed when a session opens, model first | GH-04 | opus | |
| GH-12 | P12's grace: a job ended whose runner never reports its exit, and an exit without a completed job, model first | GH-04, CP-05, DP-09 | opus | |
| GH-10 | Workflow-run lookup of assigned jobs and the cancel of refused runs | GH-02, KER-06G | sonnet | |
| GH-08 | Trust on github.com: the trust config, the start-up checks, refusals wired | GH-03, GH-10, KER-06G, RT-01 | opus | |
| GH-09 | (Withdrawn by GH-00S) Operator release of a refusal and the release window | — | — | |
| GH-13 | Pace run lookups for a burst of assigned jobs | CP-11 | sonnet | |
| GH-14 | A GitHub rate limit's reset becomes the failing stream's `retry_at` | LNK-01 | sonnet | |
| GH-15 | GitHub Enterprise Server is not planned: say so, and list what exists only for it | GH-04, RT-07 | sonnet | |
| E2E-02 | Scale-set end to end, 100-job backlog on 2 slots | GH-04, GH-08, CP-05, CP-09, LNK-02, RT-07, E2E-01, DP-09 | sonnet | ⛳ |
| E2E-03 | The full 100-job backlog as its own weekly stage | E2E-02 | sonnet | |
| GH-07 | Several organisations: one scale set per pool per organisation, one App | E2E-02, GH-08, CP-11, VER-10 | opus | |
| LNK-01 | UDS transport and split control/data roles | DP-02, RT-02 | sonnet | |
| LNK-02 | The JIT config on the link: the broker to the data plane's `LaunchStore`, model first | CP-05, DP-05, DP-02 | opus | |
| LNK-03 | Notice a hung peer: a liveness check on the link, model first | LNK-01 | opus | |
| LNK-04 | Serve a new session while the old one's effects finish, model first | LNK-01 | opus | |
| VER-01 | Conformance crate: ITF replay, lifecycle driver | KER-04, FND-06 | opus | |
| VER-02 | Conformance drivers: scheduling, recovery, scaleset, link, registration | VER-01, CP-04, GH-04, KER-06G, LNK-01, KER-09 | opus | |
| VER-03 | Fault lab: controller, history, verdicts, guardrails | E2E-01 | opus | |
| VER-04 | Fault lab: nemesis, checker, core scenarios (ver §8.4) | VER-03, E2E-02, LNK-01 | opus | ⛳ |
| VER-05 | Curated mutants (negative controls) and mutation lane | VER-02, VER-04 | sonnet | |
| VER-06 | Fuzz targets and nightly fuzz lane | DP-04, GH-03, RT-01 | sonnet | |
| VER-07 | Apalache invariant verification lane | KER-07, KER-06, KER-09 | sonnet | |
| VER-08 | Conformance driver for the image store model | VER-01, DP-07 | opus | |
| VER-09 | Local OCI registry for daemon tests | CP-08 | sonnet | |
| VER-10 | Split the scheduling model, at its next growth or before GH-07 | CP-11 | opus | |
| VER-11 | The test suite passes under umask 002 (absorbed by VER-12) | — | sonnet | |
| VER-12 | The file and daemon tests pass as another user, behind a symlinked `TMPDIR` and under umask 002 | — | opus | |
| VER-13 | A stale fake Tart says so itself | — | sonnet | |
| VER-14 | A garbled `rustc --print=cfg` failed an architecture fixture once: find the race | — | opus | |
| SEC-01 | Threat model and secret-handling audit | RT-04, DP-05 | opus | |
| OPS-01 | launchd service and foreground mode, install/uninstall, real `doctor` checks | RT-03 | sonnet | |
| OPS-01C | A restart after a place was edited starts in the new places | OPS-01, CP-06 | opus | |
| OPS-02 | Image manifest, `mayfly image verify`, digest pinning | RT-01 | sonnet | |
| IMG-01 | The product in-guest launcher and a reproducible image recipe | DP-05, DP-07 | opus | |
| IMG-02 | In-guest job-started hook: the hard trust boundary (ADR 0090) | DP-05, GH-08, IMG-01 | opus | |
| IMG-03 | Refusal sink: a disposable Linux runner VM whose hook fails its job | IMG-02, GH-10, KER-06G | opus | |
| IMG-04 | Variables for the runner's environment, `runner.env`, if HW-02 shows the need | IMG-01, HW-02 | sonnet | |
| IMG-05 | A stale base is replaced by one built beside it | IMG-01, OPS-01C | opus | |
| IMG-06 | The launcher closes descriptors the guest's agent leaks, if HW-01 finds any | IMG-01, HW-01 | opus | |
| IMG-07 | A newer runner on the same image; before a first release | IMG-05 | opus | |
| IMG-08 | An image's repository from its manifest, not one for the host | IMG-01 | opus | |
| IMG-09 | Why an image isn't ready, in `status` | IMG-01, CP-31 | opus | |
| IMG-10 | A proxy named in the configuration | IMG-01, HW-01 | opus | |
| OPS-03 | Release workflow: macOS binaries, checksums, provenance, SBOM | FND-04, OPS-01, CP-11 | sonnet | ⛳ |
| OPS-04 | Runbooks and operator docs | OPS-01, VER-04 | haiku | |
| OPS-05 | Watchdog, heartbeat metric, distinct exit codes | RT-02, RT-04 | sonnet | |
| OPS-06 | `mayfly image refresh <pool>` and runner-age warnings | CP-07, DP-05, OPS-02 | sonnet | |
| OPS-07 | `mayfly diagnostics bundle` | RT-03, RT-04 | sonnet | |
| OPS-08 | `mayfly restore <backup>` and `mayfly uninstall --purge` | RT-03, OPS-01, CP-07 | opus | |
| OPS-09 | Service install for the split roles | LNK-01, OPS-01 | sonnet | |
| OPS-10 | Refuse an image manifest writable by group or others, at start and in `doctor` | OPS-02, LNK-01 | sonnet | |
| OPS-11 | Escape control characters in paths shown to an operator | OPS-10 | sonnet | |
| OPS-12 | Refuse a configuration or manifest someone else may have written; warn about the folders | OPS-10 | sonnet | |
| OPS-13 | A contract suite for `mayfly doctor` | OPS-01 | opus | |
| OPS-14 | A pulled image no pool needs is deleted; before IMG-05 and a first release | OPS-01C | opus | |
| TART-01 | Tart 2.28.0 → 2.41.1: re-check the CLI, fake-tart parity | DP-07 | opus | |
| DEP-01 | Dependency and tool refresh | — | sonnet | |
| HW-01X | `cargo xtask hw01`: real-Tart checks from a terminal | DP-05, DP-07, SEC-02 | opus | |
| HW-01 | (owner) Run `cargo xtask hw01` on the owner's Mac and send the report | HW-01X | sonnet | |
| GH-00 | (owner) Live remainder of the scale-set spec, folded into HW-02 | GH-00R, GH-03 | sonnet | |
| HW-02 | (owner) Live GitHub scale set on a disposable organisation | GH-04, HW-01, GH-00, IMG-01 | sonnet | |
| HW-03 | (owner) Canary next to Tartelet, then cutover | E2E-02, HW-02, OPS-03, OPS-12, CP-11, CP-16, CP-17, CP-19, CP-20, CP-21, CP-23, CP-26, CP-27, CP-30, ES-18; CP-06 and CP-12 before the cutover | sonnet | |

## Tasks

### Phase 0 — foundation

#### FND-01 Workspace, toolchain, crate stubs, licences, repo hygiene
Cites: plan §4, fnd §2, D1, D2, D5. (Landed; `rust-toolchain.toml` was already present.)
Create the Cargo workspace with every crate of plan §4 as a stub (`lib.rs` with a crate doc
comment stating its role and plane; `mayfly-cli` with two `[[bin]]`s `mayflyd` and `mayfly` that
print the version; `mayfly-fake-tart` with a `tart` binary stub). Copy `[workspace.lints]`,
`[workspace.package]` shape, `rust-toolchain.toml`, `deny.toml`, `.cargo/config.toml` (xtask alias)
and `.gitignore` (`/target`, `/.work/`) from site-preview, adapted. README (what, status, design
links), CHANGELOG, SECURITY, CONTRIBUTING (DCO), CODE_OF_CONDUCT.
Accept: fallback gate green; `cargo metadata` lists all crates; `publish = false` everywhere;
`unsafe_code = "forbid"`; edition 2024, resolver 3; no third-party dependency yet.

#### FND-02 Port xtask core and architecture law from site-preview
Cites: fnd §2–§3, §9, D3, D11.
Port `tools/xtask` from [site-preview](https://github.com/pzmi/site-preview) `tools/xtask` (and its tests and fixtures): cli,
process, tools/doctor + `tools/versions.toml`, catalog + `check`/`quick`/`list-checks`,
architecture (graph, policy, external allowlist, inventory, semantic rules for purity, hygiene and
CQRS adapted to mayfly's crate names), adr, land, action pins, secret scan. Drop bench, docs,
release, coverage, mutation, fuzz, conformance, formal for now (later tasks bring their own
stages). Write mayfly's `architecture.toml`: production / test_only / tool_only crates, edges of
plan §4, **CP↔DP separation**, pure crates (`mayfly-domain`, `mayfly-protocol`, `*-domain`),
`std::process` allowed only in `mayfly-adapter-tart`, `mayfly-composition`
and test tools, faultlab/fake binaries importing no production crate. Negative fixtures: a
control crate depending on a data crate, the data plane naming a journal type, a domain crate using
`std::fs`, faultlab importing `mayfly-control-domain`, a test without `should_` naming.
Accept: `cargo xtask check` and `quick` green; `cargo xtask architecture` fails each negative
fixture with a named rule; `cargo xtask doctor` reports pinned tools; `cargo xtask adr new` and
`land --no-push` work on a scratch repo test; CLAUDE.md commands all exist.

#### FND-03 ADRs for D1–D15 and the ADR index
Cites: this file's Decisions. Create ADR 0001 (record decisions) and 0002–0016 for D1–D15 with
`cargo xtask adr new`, Nygard format, Status as in the table. Accept: `cargo xtask adr index`
clean; every D row links its ADR.

#### FND-04 ⛳ CI, security and supply-chain workflows
Cites: fnd §7, ver §10, D2, D15.
`ci.yml` (push to `main`, PR, manual): static (fmt, clippy, architecture, action pins, deny), Linux
tests (nextest), macOS arm64 build + tests (`macos-latest`), `cargo check --target
aarch64-apple-darwin` from Linux. `security.yml` (gitleaks, cargo-deny advisories, scheduled),
`codeql.yml`, `scorecard.yml`, `.github/dependabot.yml` (cargo, actions, npm in `formal/`).
`doc/required-checks.md`. Every action pinned by SHA (the pin check enforces it).
Accept: all workflows green on `main`; actionlint clean; (owner) branch ruleset requiring the
listed checks, if the owner wants one (pending: the owner will add it later).

#### FND-05 nextest profiles, testkit poll helper, coverage stage
Cites: ver §2, §10, ADR 0019. `.config/nextest.toml` (default, ci, serial profiles), the `poll`
helper (the only place a test may wait on a real-OS condition, bounded, with a reason) in the
plane-neutral shared test kit `mayfly-testkit-shared` (test_only, plane `shared`, no workspace
edge), which this task creates (ADR 0019: data-plane tests cannot use the control plane's
`mayfly-testkit`; `ARCH-test-sleep`'s selector moves with it and `POLL_HELPER_REQUIRED` is on),
coverage stage
with `cargo-llvm-cov` and `coverage-floor.toml` (start 85% overall, 90% changed lines, ratcheted).
Accept: `check` runs nextest; a sleeping test fails the hygiene rule; coverage stage in CI.

#### FND-05G A faster test of the whole architecture check
Cites: fnd §3, ver §2. `should_exit_zero_when_repository_and_fixtures_are_checked` runs all of
`cargo xtask architecture`, instrumented in the `coverage` stage: 39 s in CI, but close to
nextest's 120 s limit on a loaded machine, and over it once. The other tests of
`tools/xtask/tests/architecture_fixtures.rs` check the same fixtures a second time. Check each
fixture once, or split the test, so that no part comes near the limit.
Accept: every fixture and the repository are still checked in `check` and by the coverage run; the
limit in `.config/nextest.toml` is unchanged; the time before and after is in the commit.

#### FND-05H A real guest's tests wait patiently, and a failed build names its step
Cites: ver §2, ADR 0087, ADR 0097. Two tests over real launchers failed on a machine at load 14 to 16,
as the world lifted one limit of the many it uses: a call of Tart had 2 s, a start 3 s. Which of them
ran out nothing said, since the store logged a reason for the launcher alone.
Accept: a world of real programs has limits no passing test reaches, and the limits of production are
unchanged; `base_not_made` and `image_not_pulled` name the step and whether a limit ran out; a test
hangs each step and shows that `Definite` is answered only when the base was seen to be gone.
As built later (2026-12-25): the same limits ran out in a test over the fake `tart` alone, so every
world has the patient ones but a test that makes a call hang; `base_not_made` also names the step at
which the removal of the half-made base stopped (`cleanup_step`, `cleanup_timed_out`).

#### FND-06 Formal toolchain
Cites: ver §6, D10, D15. `formal/package.json` + lockfile pinning Quint; Apalache pinned with
SHA-256 in `tools/versions.toml`; xtask stages `formal-typecheck` (all `.qnt`), `formal-test`
(Quint tests), the `MODELS` registry (empty), `formal.yml` workflow. A trivial `formal/smoke.qnt`.
Accept: stages fail closed when Quint is missing; CI runs them.

#### FND-07 ADR parser: `Rejected` status and decider annotations
Cites: ADR 0001 (amended 2026-11-09), `doc/adr/README.md`, fnd §10.3. `tools/xtask/src/adr_files.rs`
`parse_status` accepts `Rejected` (with the same annotation rules as the other kinds) and the
index shows it; the template's status placeholder lists it (`Proposed | Accepted | Rejected |
Superseded by NNNN`, kept in step with `TEMPLATE_STATUS`); fixtures for `Rejected (owner,
YYYY-MM-DD)`, `Accepted (owner, …); amended …` and a bad status.
Accept: `cargo xtask adr index` clean; the new fixtures pass; a misspelt status still fails.
Landed in the ARCH-04 commit (a small change beside the ADR 0018 amendment): `StatusKind::Rejected`,
`TEMPLATE_STATUS` and `doc/adr/template.md` list `Rejected`, which already ends in the optional
`## Alternatives considered`; `Accepted (owner, …)` already parsed as annotation.

#### FND-07M Pause the native macOS CI job behind a repository switch
Cites: fnd §7.2, ADR 0003 (amended 2026-12-21), `doc/required-checks.md`. Owner decision
(2026-12-21): the account's free hosted macOS minutes are used up and the last run on `main`
could not acquire a macOS arm64 runner; macOS counts as passing until the owner has a runner
again. The `macos` job of `ci.yml` gets the job-level `if: ${{ vars.MAYFLY_MACOS_CI == 'on' }}`
(`on`, compared case-insensitively, runs it; unset or any other value skips it, and it is
unset); `required` accepts `macos` skipped only while `MAYFLY_MACOS_CI` is not `on`
(case-insensitively), logs that on one line, and still requires `success` of every other
job and of `macos` with the switch on. The CI self-tests allow that one job-level `if:`, only on
`macos` and only in exactly that form, with negative cases (another job, another form, a step).
Accept: `cargo xtask check` green; the switch's negative cases flag; fnd §7.2 item 6 says what is
not verified while it is off and how to turn it back on.
Last commit verified natively on macOS: b414b30 (RT-04). From 7ced147 (CP-04C) on, no native macOS run; 7ced147's Required is red because its macOS job was cancelled for want of a runner.
Pending (owner): set `MAYFLY_MACOS_CI` to `on` once a macOS runner is available, run CI on
`main` and fix what fails.

#### ARCH-01 Align the architecture policy with fnd §2–§3
Cites: fnd §2.2, §3.1, §3.3. FND-02 ported site-preview's checker with the edges of the FND-02 card;
foundation.md, written in parallel, is stricter. Bring code and document into one agreement:
(1) edges per fnd §2.2 (`mayfly-data-domain` → `mayfly-protocol`; CP adapters reach only
`mayfly-domain`, `mayfly-control-domain` where needed and `mayfly-control`; DP adapters likewise on
the data side; conformance may drive the Tart adapter); (2) either data-driven `[planes]` and
`[purity]` tables in `architecture.toml` as fnd §3.1 describes, or amend fnd §3.1 to the
code-named design, whichever keeps the checker simpler (say which, and why, in the commit);
(3) the rules fnd §3.3 assigns to FND-02 that are missing: `ARCH-anyhow-in-library`,
`ARCH-unbounded-channel`, `ARCH-detached-spawn`, `ARCH-secret-serialize`, each with a negative
fixture; (4) the fault lab's package name (`mayfly-faultlab`) in fnd.
Accept: `cargo xtask check` green; each new rule fails its fixture; fnd §2–§3 describe the code exactly.

#### ARCH-03 Close the third FND-04 review's bypasses; checker threat model
Cites: fnd §2.3, §3.6, ADR 0019 (2026-11-09 amendment). Landed: lint levels through macro
metavariables refused (ARCH-lint-suppression), build-steering cargo config and environment refused
(ARCH-lint-config, xtask preflight), ARCH-nightly-features, wider pure-crate clippy layer
(`disallowed-macros`, Unix sockets, DNS), CI lockstep refuses failure-swallowing steps and YAML
merge keys, non-literal include paths refused, and fnd §3.6's threat model: the checker defends
against honest mistakes, shortcuts and drift, not a determined insider; review is the backstop.
Accept: each bypass has a negative fixture or test; `cargo xtask check` green.

#### ARCH-02 Close the checker bypasses of the second FND-04 review
Cites: fnd §2–§3, ADR 0019. The adversarial re-review of ARCH-01 bypassed the checker with a renamed
`include!`, `include!` inside macros, clock and fs reads through aliases, `Self` and associated
types, cross-crate `pub type` aliases, exported macros and declarations of the other plane's
vocabulary. Landed: ARCH-include-macro, ARCH-pure-clippy-config (semantic `clippy.toml` layer per
pure crate), ARCH-macro-export, declaration checks in ARCH-plane-vocabulary, YAML-parsed CI
lockstep, the xtask checkout preflight, shared-crate dev edges (ADR 0019 amended).
Accept: each bypass has a negative fixture failing for its rule; `cargo xtask check` green.

#### ARCH-05 `ARCH-secret-serialize` keyed by path, not by a type's simple name
Cites: fnd §3; plan §13 (D13); CP-05's build (2026-11-13). The rule's set of secret holders is
built from simple type names across every package: CP-05's test-only `World` and a private
`Held` that held a `Secret` made fake-github's `World` and `Session`, fake-tart's `State` and an
xtask `Entry` read as secret holders, and the rule refused their `Serialize` derives (renamed
away in CP-05). Key holders by package and module path; seed the set from production
declarations only (a test type never makes a production one a holder); treat a type alias, a
generic parameter bound to a holder and `dyn` of a holder as holders; consider a compile-time
assertion in `mayfly-domain` that `Secret<T>` is not `Serialize`, beside the syntactic rule.
Accept: a negative fixture where a same-named, secret-free type in another crate is not flagged
while the real holder is; fixtures for an alias and a generic holder; the rule's own tests.
Landed: holders keyed by item path (the target's crate name, module and name; a non-library
target by a key no path spells), field, generic and alias paths resolved through the scopes and
workspace re-exports; built from production structs, enums and aliases only, test code
unchecked (it cannot serialise the wrapper); `Secret` itself still matched by last segment,
and a path no scope resolves fails closed against holders' simple names.
Fixtures `secret-holder-same-name-elsewhere` (with the new `absent:` expectation key),
`secret-holder-through-alias`, `secret-holder-generic-default`; a compile-time assertion in
`mayfly-domain`'s `tests/secret.rs` that `Secret<T>` is not `Serialize` (no new dependency).
CP-05's renamed test types keep their names.

#### ARCH-06 Every test named in a comment or a document exists
One of the four guardrails the owner agreed to (2026-12-23), with VER-12, CP-18 and OPS-13. Cites:
fnd §3.3; CLAUDE.md ("A doc comment's behavioural claim names the test that pins it"). Nothing
checked those names, so a renamed test left its claim pointing at nothing.
An architecture rule. In Rust comments, every `path::name` after "Pinned by" resolves to a real test:
the file exists and holds it, generated by a macro or not; a bare name exists somewhere in the tests.
In `doc/`, the changelog and the configuration's comments, every full test name exists, unless the
sentence says it was renamed or removed. Prefixes name at least one test; Quint scenarios named as
such exist. The match is exact and the error gives the nearest existing name.
Accept: a negative fixture for each way a reference can be wrong and a positive one for each form
that is right; text the rule cannot read is reported, never passed over; the repository is clean. A
claim whose test is gone gets a test or is corrected, never only stripped of its reference.

#### ARCH-07 What the review of ARCH-06 and VER-12 left open
Cites: fnd §3.3, ver §2 rule 6; CLAUDE.md ("A doc comment's behavioural claim names the test that
pins it"). Found by the review of the two guardrails (2026-12-24); neither lets a fault through
that a test shows today.
`ARCH-test-reference`:
- about 40 claims name only a file, where CLAUDE.md asks for `<path>::<name>`: refuse a new one, and
  keep the present ones in a list that may only shrink;
- a claim is satisfied by any later reference in its paragraph, also an unrelated one: tie it to the
  names of its own sentence;
- `#[doc = "…"]` is not read, nor is Markdown outside the root, the packages' own directories and
  the listed trees;
- false alarms: a test name in bold, and a path that starts with the crate's name;
- a bare name that two crates have passes for either: ask for the path.
`awkward-tests`:
- the guard on the packages left out misses grouped imports such as `use std::{process::Command}`:
  read the syntax tree, not the text;
- the run's directory stays when the stage itself is killed: remove an earlier run's at the start,
  only when nothing uses it;
- a missing `unshare` or `setpriv` is reported as a failed start: name the tool and the condition;
- a person's own process is killed when they started it from a shell inside the run's directory and
  the stage runs as that same user: `PWD` in its environment names the directory, which is what
  marks a process as the run's. Tell the two apart, and only name such a process.
Accept: a negative fixture or test for each that fails before the change; the list of file-only
claims fails when it grows and when a line of it is stale; no new false alarm on the repository.

#### ARCH-08 A test's child with a cleared environment keeps `LLVM_PROFILE_FILE`
Cites: fnd §3.3, §7, ver §2, ADR 0058. Under `coverage` every program of the workspace is instrumented
and writes its profile where `LLVM_PROFILE_FILE` says. A test that starts one with `env_clear()` and does
not pass the variable on makes it write into the crate's folder, and `coverage` fails for it at the end
of a landing, after more than an hour. It happened to one landing, and a second was stopped just before
(2026-12-25). Some twenty files repeat the same line today.
- One helper in `mayfly-testkit-shared` gives a `Command` with an empty environment but for that
  variable, for `std` and for Tokio. The tests and kits that may use the kit do.
- An architecture rule, `ARCH-test-child-profile`: in test code and test kits `env_clear` is called only
  in that helper, on whatever it is called and however it is imported. Production code stays with
  `ARCH-child-environment`.
- Crates that cannot use the shared kit keep a helper of their own, one per crate, named in the rule:
  `tools/xtask` and the fakes, which import no production crate (D11). A test that wants the variable
  gone names an exception with its reason, as the fake Tart's `/dev/null` for a guest's program.
- **What the rule cannot see:** a program that a script starts, or one started by a program that clears
  the environment itself, such as the child of a child. There the helper of the script passes the
  variable on, with a test of its own, as
  `hw01::tests::should_pass_the_profile_file_on_when_the_stand_in_starts_with_an_empty_environment` has.
  Such a commit runs its crate's tests under `cargo llvm-cov` once before it is handed over. Make that a
  command of `xtask` for one crate, if it is cheap.
Accept: a negative fixture for a chained call, one through a variable and one on Tokio's `Command`, each
refused with the helper's name; the positive fixture with the helper; no `env_clear` left in tests
outside the helpers and the named exceptions, and an exception that is not used any more fails.
Landed in the ARCH-08 commit: `child_env::cleared` (Tokio's and `assert_cmd`'s commands are made from
it), the rule, and rows for the fake `tart` and xtask's tests in `architecture.toml` instead of names in
the rule, so that a stale one fails; the other fakes clear nothing. The command for one crate is
`cargo xtask coverage --leftovers <package>…`.

#### ARCH-04 Architecture rules behind the event shape tracer; KER-03G leftovers
Cites: ADR 0018 (amended 2026-11-09, ARCH-04), fnd §3.3. The tracer passes, by design, what serde
does not show it: an enum coded as a string or integer whose conversion accepts any value, a
`#[serde(other)]` catch-all, an alias. Landed: `ARCH-event-payload-serde` (`mayfly-control-domain`
and `mayfly-domain` production code writes no `#[serde(..)]` with `try_from`, `from`, `into`, `with`,
`deserialize_with`, `serialize_with`, `alias`, `other`, `untagged`, `tag`, `content`, `flatten`
or unparsable arguments, on containers, fields or variants, through `cfg_attr` and in macro
tokens, and no hand-written `Serialize`/`Deserialize`; a `mayfly-domain` struct may convert, an
enum may not; fixtures `event-payload-try-from-enum`,
`event-payload-alias-field`, `event-payload-flatten`); `ARCH-sample-coverage` (every
`mayfly-domain` type decoded through a non-integer container `try_from`, macro-declared ones
resolved through their invocations, implements `Sample` and is in `shape.rs`'s `texts()`; fixture
`validated-type-without-sample`); `ARCH-event-set-macro` (`impl EventSet for` only in the body
of `macro_rules! event_set` in `src/event.rs`, or in test code; fixture `event-set-by-hand`).
KER-03G leftovers: the field and variant names of the tracer's container identity pinned by a
test (same name, length and visitor, different field list); `DirectiveId`, `EventId` and
`ObservationId` in the value-type leaf test; the catch-all limitation in ADR 0018 and the shape
module doc. FND-07 rides along.
Accept: each rule fails its fixture and passes the workspace; the identity test fails when the
names are dropped from `Identity`; `cargo xtask check` green.

### Phase 1 — kernel (pure crates, models first)

#### KER-01 Shared kernel
Cites: plan §4, §8.4. `mayfly-domain`: `PoolName` and `HostId` restricted to `[a-z0-9]{1,16}` so the name separators are unambiguous, `AttemptId`, `HostId`, `PoolName`, `DirectiveId`,
`ObservationId`, `CommandId`, `Generation`, `Epoch`, `Fence`, `OwnedVmName` (format and strict
parse of `mf-<pool>-<host>-s<slot>-g<gen>-<short>`; rejects anything else), `ImageDigest`,
`Resources`, `Millis`/`Deadline` value types (no clock), error types. No serde in the domain unless
the ADR for D9 allows `serde` derive here (decide and record).
Accept: proptest round-trip format/parse; rejection table for malformed names; foreign names never
parse as owned.
DEC-01 adds: `OwnershipProof {attempt_id, host_id, run_epoch, slot, generation, vm_name,
provider_instance_id}`, `ProviderInstanceId` (a MAC for Tart, ADR 0026), `TrustTier` (only
`Trusted` accepted in v0.x, ADR 0027), `GuestOs`, `ImageRevision`, `SlotGeneration` (rename of
`Generation`), the image-base name codec (`mfb-<digest12>-r<runner>`; never parses as owned),
`RunEpoch` semantics (dm §5.3), `Resources` per dimension (memory, disk, macOS slot).

#### DDD-01 ⛳ Event storming and domain model
Cites: plan §2–§10, ver §6.1. Domain-driven design pass before any real aggregate exists. Big
Picture and Process Level event storming from four perspectives (GitHub demand, VM fleet, SRE/ops,
security), merged into `doc/domain-model.md`: event timeline with pivotal events and swimlanes,
bounded contexts and context map (upstream/downstream, anti-corruption layers for GitHub and the VM
provider, published language for the CP↔DP protocol), ubiquitous language glossary, aggregates with
their invariants (mapped to I01–I16), commands, policies (→ process managers), read models
(→ projections), external systems, and hot spots. Proposes the changes to plan.md and to KER-02..08
it implies; the orchestrator applies them after the ⛳ owner review.
Accept: every KER-04..08 aggregate and every policy traces to the model; (owner) hot spots decided.
(Landed: `doc/domain-model.md`; the owner reviewed it on 2026-11-09, applied by DEC-01. The ⛳ checkpoint is satisfied by the owner's decisions: every hot spot is decided and recorded as ADRs 0024-0045 by DEC-01 and DEC-02.)

#### DEC-01 Record the owner's decisions as ADRs and apply them
Cites: dm §10–§11, event-store §8, philosophy, ADR 0001. ADRs 0024–0040 for OD1, OD3–OD20, E2–E9,
P2; ADR 0021 Accepted; ADR 0001 amended (record-not-rule, dated amendments, `Rejected`, ADR number
as id); plan, domain model, event store, verification, philosophy, foundation, CLAUDE.md and this
file follow; GH-05 removed. Open then: OD2, P1/P3, P4 (decided by DEC-02).
Accept: `cargo xtask check --only docs` green; every decided OD/E names its ADR.

#### DEC-02 Record the owner's upgrade, distribution and ADR decisions
Cites: ADR 0001, dm §10.1 OD2, philosophy P1/P3/P4. New ADRs 0043 (upgrades and rollback), 0044
(Homebrew and `uninstall --purge`), 0045 (the App permission list); ADRs 0041 and 0042 and the
batch 0003, 0004, 0006-0020, 0023 Accepted (owner, 2026-11-09), with the amendments marked
proposed inside them; dm OD2, event-store §6, plan, philosophy and this file follow. Docs only.
Accept: `cargo xtask check --only docs` green; no open owner item left in philosophy.

#### DEC-03 Specify the Scale Set protocol; our own client
Cites: plan §7, ADRs 0028, 0029, 0033, 0038, 0040, 0045. The owner decided to inspect
`actions/scaleset`, not port it (ADR 0048, Accepted (owner, 2026-11-10)). New
`doc/github-scaleset.md`: mayfly's specification of the auth chain, endpoints, session, long
poll, messages and ack, statistics and capacity, acquire, JIT and the guest side, runner removal,
retry and rate limits, mayfly's differences from the reference listener, attribution, and the
open questions GH-00 answers; each fact cites the upstream file and function at a pinned commit
or is marked unverified. ADR 0028 carries a proposed amendment (registration token as an
auth-chain step only); GH-00..GH-04, plan §7 and ver §7.3 follow. Docs only.
Accept: `cargo xtask check --only docs` green; no upstream code or test in the repository.

#### DEC-04 Record and implement the KER-08 checkpoint's owner decisions
Cites: plan §3.2, §6, §8.4, §9; ADRs 0024, 0025, 0026, 0028, 0048. The owner decided on
2026-11-10: no defaults for unknown facts (ADR 0052), destructive directives idempotent by
outcome (ADR 0053), and ADR 0048's amendment of ADR 0028 accepted. Model first:
`formal/scheduling.qnt` (`noStartWhileCapacityUnknown`) and `formal/lifecycle.qnt` (a delete of
an absent VM is done). `mayfly-protocol` 1.1 (`capacity_unknown`, `listing_incomplete`,
`CapacityReport::unknown`, the `VmObservation` facts; a 1.0 session is written without them);
`mayfly-data-domain`'s ledger and executor follow, and the KER-08 notes are removed.
Accept: the named tests of ADRs 0052 and 0053; the regenerated `matrix/ledger.txt`,
`directive.txt` and `link.txt`; the affected Apalache relations at their bounded depths.
Owner decision (2026-11-10, DEC-05, ADR 0066): a `StopVm` (or `StartVm`) whose VM a complete
listing shows absent is refused `target_absent` and quarantined as a desync
(`vm_vanished_externally`), not the proposed non-quarantining refusal. Amended by the owner on
2026-11-11 (DEC-07): the desync is recorded and the attempt closed instead.

#### DEC-05 Record and implement the owner decisions of 2026-11-10
Cites: plan §3.2, §6, §8.4; ver §6; ADRs 0020, 0025, 0026, 0042, 0052, 0053. The owner decided on
2026-11-10: (a) "If we know it was there and we didn't do it it should be quarantined for
review- this is invalid state, we desynced somehow and we must inform user about it and us to
ship eventual fix." (ADR 0066); (b) ADR 0020's amendment, option 2: the clock offset at the
handshake; (c) "We want to run it on a weekly ci only": the Apalache lane. Model first:
`formal/lifecycle.qnt` (`replyTargetAbsent`, `vanishedStaysQuarantined`). `mayfly-protocol` 1.2
(`target_absent`, `Welcome.cp_clock`; a 1.1 session is written `proof_mismatch`);
`mayfly-data-domain`, `mayfly-data` and the `Attempt` aggregate follow. `formal.yml` loses its
push and pull-request triggers and runs one job per model (`cargo xtask formal-verify --model
<name>`); the per-push typecheck and Quint tests stay in `ci.yml`.
Accept: the named tests of ADR 0066 and of ADR 0020's amendment; the regenerated
`matrix/directive.txt`, `link.txt`, `matrix/attempt.txt` and `decisions/attempt.txt`; the
lifecycle relations at their bounded depths; `actionlint` and `action-pins` green.

Amended 2026-11-11 (DEC-07): the vanished VM's quarantine and `vanishedStaysQuarantined` are
replaced; a vanish closes the attempt (ADR 0066's amendment).

#### DEC-06 Record and implement the owner decisions of 2026-11-10 (round 7)
Cites: plan §6, §9, §11; ver §6; dm §6.3.1, §6.4; ADRs 0024, 0025, 0046, 0064, 0069;
`doc/github-scaleset.md` §12 item 6 (§5 and §12 item 3 since GH-00R). The owner decided on 2026-11-10: (a) ADR 0064: "accept";
(b) the event store's `storeOnlyStep` depth: "depth 4" (`BOUNDED` unchanged, weekly runs only;
recorded in `doc/formal-models.md`); (c) ADR 0069 and its `DEMAND` option: "implement both now":
a per-pool `capacity_policy = "exact" | "demand"` (optional, default `"exact"` until GH-00
answers item 6; an older build refuses the key), `capacity::CapacityPolicy` in `capacity::plan`;
(d) the quarantine stop: "deregister" (ADR 0076). Model first: `formal/scheduling.qnt` (the
policy and the waiting jobs as `init` parameters, `carveMonotoneDemand`,
`demandFixesThe13GiBCaseTest`, `demandStarvesWhenDemandIsInvisibleTest`,
`demandLetsTheLaterPoolInTest`), `formal/lifecycle.qnt` (`i21DeregisterBeforeStop` covers the
quarantine stop; the attempt's `dereg`) and `formal/registration.qnt` (`requestQuarantineStop`).
The `Attempt` aggregate gains `StopDeregistrationRequested`, `StopDeregistrationConfirmed` and
`StopDeregistrationRefusedBusy`; the conformance driver compares `dereg`.
Accept: the named tests of ADRs 0069 (DEC-06's) and 0076; KER-05H's and KER-05D's capacity tests
unchanged in what they assert; the regenerated `matrix/attempt.txt`, `decisions/attempt.txt`,
`intents/attempt.txt`, the lifecycle regression traces and two new ones; the conformance replay
and a 1000-trace sweep of lifecycle green; the lifecycle and scheduling relations at their
bounded depths.

#### DEC-07 Record and implement the owner decisions of 2026-11-11
Cites: plan §3.4, §6, §10; dm §6.4, P15; ver §6; ADRs 0025, 0058, 0066, 0076. The owner decided on
2026-11-11: (a) "If we need secrets in control plane that's ok, just need to do it reasonably.":
ADR 0058 accepted (plan §3.4 names the exception; `CLAUDE.md` is the orchestrator's); (b) "maybe
we should treat it like a k8s controller? we want desired state and try to restore it? keep
log/audit/journal for debugging?", option A: a VM the attempt recorded and mayfly did not
delete, absent from a complete listing, whether a stop's or start's re-observation
(`target_absent`) or the inventory finds it, records `VmVanished{discovered_by, instance_id,
vm}` and closes the attempt (never resurrected; the reconciler provisions afresh), surfaced in
the `attempts` view (`desync`, spec 2) and counted by the breaker (P15, CP-06); quarantine only
for a present VM that does not match the record, whose stop deregisters first (ADR 0076;
a vanish ends any such wait, nothing being left to stop); an incomplete listing concludes nothing (I25).
Model first: `formal/lifecycle.qnt` (`vanish`, `listingIncomplete`; `mismatchStaysQuarantined`,
`vanishedClosedForGood`, `noAbsenceFromIncomplete` replace `vanishedStaysQuarantined`).
Accept: the named tests of ADR 0066's amendment; the regenerated lifecycle regression traces,
`matrix/attempt.txt`, `decisions/attempt.txt` and `intents/attempt.txt`; conformance replay and
two seeded sweeps; the lifecycle relations at their bounded depths.

#### KER-02 CP↔DP protocol
Cites: plan §3.2, D9, D13. Model first: `formal/link.qnt` (at-least-once, duplicates,
reordering, epoch fencing; invariant: no directive from an older epoch executes; every directive
id executes at most once per epoch). `mayfly-protocol`: `Hello`/`Welcome`, `Directive`,
`Observation`, `DirectiveOutcome` (`Refused` definite vs `Unknown`), `SecretHandle`,
`ProtocolVersion` negotiation (pure fn), link port traits (`DirectiveSink`, `ObservationSink`, and
their receiving halves) as transport-agnostic async traits.
Accept: golden JSON fixture per message kind and version; unknown-major refusal test; model typechecks and its tests pass.
DEC-01 adds (dm §11.1 §3.2, ADRs 0024, 0026, 0029, 0037–0039): `Hello` carries the epoch floor,
`Welcome{epoch, mode}`; directive kinds `PullImage`, `MaterialiseImage`, `EvictImage`,
`CloneVm{base_name, vm_name}`, `VerifyGuest{nonce}`, `ExportDiagnostics`, `StopVm{proof}`,
`DeleteVm{proof}`, `ReportCapacity`, `ReportHostFacts`; observations `VmCloned{instance_id}`,
`GuestVerified`, `GuestRejected`, `RunnerLaunchUnknown`, `InventoryIncomplete`,
`CapacityReported`, `HostFacts`, `HypervisorLimitHit`, `ImagePulled`, `ImageMaterialised`;
`DirectiveRefused` reasons include `insufficient_resources`, `proof_mismatch`, `safe_mode`;
stored vs wire form of `LaunchRunner` (R14). The link model adds I18 and "safe mode holds
create/destroy kinds" (I29). Accept adds: a refused-reason golden per reason.

#### KER-03 Event-sourcing kernel
Cites: plan §5.1–§5.3. In `mayfly-control-domain`: `Aggregate` trait (`decide`, `evolve`,
`initial`), `DomainEvent` (`EVENT_TYPE`, `SCHEMA_VERSION`), event registry and upcaster hook,
`Command` envelope (`command_id`, `issued_at` supplied by the caller), `Rejection`. In
`mayfly-testkit`: the golden-fixture harness (every registered event has a fixture under
`crates/mayfly-control-domain/tests/fixtures/events/<type>/v<n>.json`, round-trips, and an
unregistered fixture fails) and the `DETERMINISM_CASES` harness (each case decided twice from
equal state gives equal results, refusals included; every aggregate module must contribute
accepted and refused cases).
Accept: harnesses fail on a missing fixture and on an aggregate without cases (tests prove it).
DEC-01 adds: the command envelope carries `run_epoch` and `actor`; the run-epoch fence (I18) is a
kernel rule with accepted and refused determinism cases (F43); `Aggregate::SUPPORTED_EPOCH` and
`EventSet::required_epoch` (event-store §6.2) if ES-03 has not added them; "one command, one stream"
as an architecture rule.

#### KER-04 Lifecycle model and `Attempt` aggregate
Cites: plan §6, ver §6, D10. Model first: `formal/lifecycle.qnt` with invariants I06, I10, I13, I14
(names in ver §6.1), scenario tests. Adds the `ARCH-exhaustive-transition` rule (fnd §3.3). Then the `Attempt` aggregate: states and stimuli of plan §6,
exhaustive State × Stimulus matrix (no wildcard arms; an architecture or unit test proves every
pair is listed), events with goldens, determinism cases.
Accept: matrix test covers every pair; model tests pass; register the model in `MODELS`.
DEC-01: the lifecycle of dm §6.4 replaces plan §6's draft (Verifying, Prepared, Listening, Lost,
`pending` overlay, no Draining state); invariants add I22 (attempt half), I30, model-local
`quarantineNeverAutoDeleted`; there is **no** `AssertOutcome` (ADR 0025): `Unknown` leaves only on
an observation. Directives are `DirectiveIssued` events (ADR 0034). Accept adds: activation without
a grant ref or a fresh verification is refused; no stimulus but an observation leaves `Unknown`
(mutant 27).

#### KER-05 Scheduling model, `Host`/`Pool`, capacity policy
Cites: plan §9, §5.1. Model first: `formal/scheduling.qnt` (I01, I02, I03, I07, I08, I13). `Host`
aggregate (epoch, slots, monotonic generations, reservations, drain, safe mode), `Pool` aggregate,
pure `capacity::plan(inputs) -> CapacityReport + decisions`.
Accept: proptest "admitted ≤ every limit" over random inputs; two macOS guests max; drain admits
nothing; generations strictly increase per slot.
DEC-01 (ADR 0024): `Host` allocates within the last applied `CapacityReported` (dm §6.3) and keeps
leases as allocation bookkeeping; pool terms, gate and drain as dm §6.3; I24, I26, I27, I28 (no
cap-driven deletion, quarantined leases hold capacity), I33's control-plane half (never allocate
beyond a report); `Pool` with breaker. The scheduling model adds `externalConsumptionShrinksAdmissible`,
`noGrantWhileClosed`, `quarantineHoldsCapacity`, `allocationWithinReport`. Accept adds: a stale
report never allocates beyond the newer one; `min_prepared` defaults to 0.

#### KER-06 Scale-set model, `ScaleSet` aggregate, demand
Cites: plan §7.2. Model first: `formal/scaleset.qnt` (redelivery, ack loss, >50 messages,
reassignment; invariants: no double reservation per request id, desired derives from latest
statistics only, ack only after durable record; I12, shared with recovery). `ScaleSet` aggregate (session FSM, cursor,
statistics, acquired ids) and pure `demand::desired(stats, deliverable)` (no standby: DEC-01).
Accept: tests for the mutants "count messages", "add TotalRunningJobs", "ack before record" fail
the model or the unit tests (ver §9 items 4–7).
DEC-01 (ADRs 0027–0029, 0040): `PlanAcquire` (I23: acquire only while assigned < deliverable),
trust classification (I32: trusted only; `pull_request_target`, `workflow_run`, `issue_comment`
and unclassifiable offers declined), per-scale-set carve-out input with a revision, `desired =
min(deliverable, assigned)` (no standby), initial statistics authoritative, unknown message types
(R7), the wire behaviour of pause, drain and safe mode; stream `scaleset-<pool>`. Mutants add
"acquire every offer" (19).
Note (KER-06F, the KER-06 review): "initial statistics authoritative" holds until the session
records a message above its floor. No id tells a message emitted before the open from a newer
one, so its older statistics apply until the backlog is consumed (A6, `doc/github-scaleset.md`
§12): within I23 by A2, and the model now checks desired against GitHub's own count once the
stream has seen everything (keeping the opening's statistics never converges, mutant
`OPEN_WINS`). A message at or below the floor applies nothing; one A1 does not explain degrades
the session (`message_ids_regressed`); the fifth 409 in a row is escalated
(`SESSION_CONFLICT_ESCALATION`, owner-tunable); unclassifiable offers are declined
`unclassifiable`; a degraded or closing session plans no offer.

#### KER-07 Recovery model and decision table
Cites: plan §10, dm §11.3, ADRs 0025, 0026, 0037. Model first: `formal/recovery.qnt` (crash at every
await, epochs and the external floor, unknown outcomes, incomplete inventories; I04, I05, I09,
I10, I11, I12, I17, I25, I29, I31; model-local `noAssertion`). Pure
`operations::recovery::classify(journal_view, provider_view, github_view) -> Decision` covering
every row of plan §10's table (shim alive or gone, `exit.json`, instance-id mismatch → quarantine,
inventory incomplete → wait) plus safe mode. No row asserts an outcome or deletes a quarantined VM.
Accept: exhaustive table test; `mf-*` VM unknown to the journal is never `Delete`; an instance-id
mismatch is never `Delete`; an incomplete inventory releases nothing.
Note (DEC-07, ADR 0066 amended): the table is unchanged and consistent with the new rule:
`MarkLost` reads a complete listing's absence, and the attempt it reaches records `VmVanished`
(a desync) rather than a silent loss; a quarantined record is kept by recovery and converges
through the attempt's own reading of the inventory.

#### KER-08 ⛳ Data-plane domain
Cites: plan §3.1, §6 (DP FSMs), §8.4, §9; ADRs 0024, 0026, 0037. `mayfly-data-domain`: directive
executor FSM (`Received → Executing → Done | Refused | Unknown`), idempotency table semantics (same
`directive_id` → same outcome), epoch fencing and the floor, safe-mode refusals (I29),
ownership-proof check for `StopVm`/`DeleteVm` **after re-observing the instance id** and refusal of
any base name, VM supervisor FSM derived from observations (shim alive, `exit.json`,
`ProcessLost`), inventory `Complete | Incomplete` (I25), and the **resource ledger** (pure: totals,
used by ours and foreign VMs, in-flight reservations, fit check per directive, `CapacityReported`
content) with refusal `insufficient_resources` (I33).
Accept: exhaustive matrices; stale epoch never executed (answered `Unknown{stale_epoch}`,
ADR 0042); delete without matching proof or with a changed instance id refused; a directive that
does not fit is refused whatever the CP sent (mutant 24).
Owner decisions of the KER-08 review, decided 2026-11-10 and implemented by DEC-04: (a) unknown
sizes are not assumed: an unknown VM size or guest makes the dimension unknown and what needs it
is refused `capacity_unknown` (ADR 0052); (b) a `DeleteVm` whose target a complete listing shows
absent answers `VmDeleted`, a `StopVm` of a proven stopped VM `VmStopped`, an incomplete
re-observation `Unknown{listing_incomplete}` (ADR 0053).

#### KER-09 Registration model and `RunnerRegistration` aggregate
Cites: dm §6.5, P10–P14, ADRs 0028, 0029, 0038. Model first: `formal/registration.qnt` (I19, I20,
I21, I22's registration half; deregister-before-stop, the busy race (409 on the Actions-service
path, 422 on REST: `doc/github-scaleset.md` §7), issue unknown; model-local
`noRemintAfterUnknown`, `deregisterBeforeStop`). The aggregate with its matrix, goldens and
determinism cases; the online confirmation after delivery (runner id seen online, else presumed
leaked).
Accept: model scenarios pass; mutant 21 (stop before deregister) fails the model and a unit test;
a runner name is never issued twice.

#### KER-10 Operations aggregates: `HostRun`, `RecoveryPlan`, `QuarantineCase`, effective mode
Cites: dm §6.8–§6.10, §8 (`OperatingMode`), ADRs 0025, 0026, 0031. `HostRun` (I17: epoch above the
stored maximum and the floor; safe mode entered and left only by a completed plan or a verified
restart), `RecoveryPlan` (I31: bindings refuse when stale; no `assert_outcome` action),
`QuarantineCase` (operator-only resolution; dispositions `delete_with_proof`,
`released_observed_absent`, `keep`; escalation never acts), the pure mode precedence function
with an exhaustive table.
Accept: I17 and I31 unit tests; a plan applied after the world moved is refused (F45); no case
resolves without an operator actor.

#### KER-10F Review fixes to the Operations aggregates
Cites: KER-10's review; ADR 0041; `formal/recovery.qnt`. H1: a plan binds each stream's revision
(`RecoveryPlanDrawn`, replacing KER-10's digest-bound `RecoveryPlanProposed`, which still decodes
and is refused when applied); an outcome carries the plan's own write (`RecoveryActionRecorded`)
and advances only that head, only from where it was bound; the model splits an action into
intent, the attempt command's own unit and the outcome, with a foreign writer and a negative
control. H2: the command's fenced run epoch must be the plan's. M1: a plan exit carries the plan's
epoch and a fresh verification, and the run restarts before recovery completes (the model's
`completePlan`). M2: `MintEpoch` carries the crash-loop finding. M4: `QuarantineCaseResolved` v2
records the instance id a delete relies on. LOW: `HostRun`'s fence is two-sided after the mint;
a quarantine stream refuses another attempt and an open case another reason.
Accept: the model's foreign-write scenarios pass and the absorbing outcome fails `i31PlanBound`;
unit tests for each item; `formal-verify --model recovery` at the bounded depths.

#### KER-10G Review fixes to KER-10F
Cites: KER-10F's review; ADR 0041. `BeginAction`/`CompletePlan` take `Observed`, whose heads are a
`HeadsRead` built only by `Bindings::read_now`; `Bindings::read_conditions` conditions the
attempt command; the CP-04 card's rule corrected (plan units read current revisions); a plan exit
only while `Recovering`; `ApprovePlan` refused under another run epoch; `crash_loop` named as
OPS-05's input.
Accept: unit tests for each; the read set equals the bound heads; `formal-verify --model
recovery` at the bounded depths.

#### KER-11 Image catalog: `Image`, `ImagePlacement`
Cites: dm §6.6–§6.7, P17, P18, ADRs 0030, 0039. `Image` (status monotonic, runner version and its
expiry), `ImagePlacement` (single pull per host and digest, materialise to a base named by digest
and runner version, eviction only from `Materialised` with zero references, pool base pointer with
the previous one kept for rollback).
Accept: matrices; eviction refused while referenced; a withdrawn image never becomes Verified.

### Phase 2 — journal (control plane)

#### ES-01 Journal port, in-memory journal, contract suite (landed)
Cites: plan §5.2, ver §5, ADR 0020, ADR 0021. Landed (f75829d) before the owner's store decisions:
the port, `MemoryJournal` and the first journal contract, with an outbox table in the port and
unbound refusal receipts. ES-01F realigns it.

#### ES-01F Align the landed journal port with the owner's decisions and its review
Cites: event-store §2, §3.1–§3.3, §5.3, §7.1; ADRs 0021, 0034. The ES-01 independent review and the
decisions E2, E3, E6:
- **E2:** remove the outbox table, its rows and transitions from the port, the unit and the suite;
  directives become `DirectiveIssued` events (delivery is ES-05).
- **E3 (review M6):** refusal receipts bound to `(stream, revision)` with the canonical intent
  digest; a repeat at the same revision gets the recorded refusal, after the stream moved it is
  decided afresh and its outcome replaces the refusal receipt; `CommandIdReused` for a reused id
  with another intent; JC-12..JC-14 and JC-28.
- **E6:** `supported_epochs`, `required_epoch`, `EpochAboveBuild`, `StreamEpochUnsupported` (JC-18);
  `reads` (JC-11), `lookup_event`, `streams` (key order, byte-wise / `COLLATE "C"`), `stored_kinds`.
- **M1:** `OutcomeUnknown` resolved by re-appending the identical unit (answered by its receipt or
  `DuplicateEventId` at the same place), with a factory hook that drops the reply (JC-25 on memory).
- **M2:** concurrent cases: two units with the same command id, the same inbox key and the same
  directive/event id across different streams; exactly one commits.
- **M3:** the suite documents that it checks interleavings, not freedom from a global lock; the
  PostgreSQL structural check (`pg_blocking_pids`) belongs to ES-09 (JC-22's blocking half).
- **M4:** the lock order of event-store §4.2 stated separately from the reporting order (JC-09
  pins the latter); isolation `READ COMMITTED` with row locks named for ES-09; `Busy` variant;
  `AppendError` `#[non_exhaustive]`.
- **M5:** inline projection rows applied inside the adapter's transaction, with a concurrent
  reader case (nothing visible before commit).
- **M7:** doc drift: plan §5.2 (done by DEC-01), ver §5 (done), ES-04's watermark (gone), the
  contracts' doc comments still saying "sequence".
- **LOW:** pin or explicitly leave unspecified the check order; NUL refused before any write
  (JC-19); a `usize::MAX` page limit clamped; `Unknown` → `Pending` retry semantics removed with the
  outbox; a `JournalFactory` crash hook for ES-02's crash mode.
Accept: the contract green on memory; each broken journal of event-store §7.6 that exists at this
stage fails exactly its named cases; no port method returns events of more than one stream; no
`outbox` left in `mayfly-control` or the testkit.

#### ES-02 SQLite journal adapter
Cites: event-store §4.1–§4.3, D7. Migrations (`schema_meta` with `compat_floor`; an automatic backup
before each migration), triggers refusing `UPDATE`/`DELETE` of journal rows and lowering heads or
epochs, durability verification at open, one writer thread plus the two test-only modes,
classification by extended code and constraint name, `StoreHooks` with `NoHooks`, refusal-receipt
storage (E3). Contract in modes fresh, reopened, two-connection, two-handle, crash-injected; JC-23,
JC-25..JC-28. Migration test from empty and from the previous schema fixture.
Accept: all JC cases green in five modes; `ARCH-store-sql` refuses an `INSERT OR IGNORE` fixture.
Folded in from the ES-01F review: JC-29b (racing re-decisions of a command whose refusal receipt
went stale; the receipt is replaced by compare-and-set) with a blind-upsert negative control,
JC-32 read in both stream orders, JC-25 lost replies of a refusal receipt and of an inbox-only
unit, and the receipt row named in ES-I16's lock order.

#### ES-03 `AggregateStore`
Cites: event-store §3.7, §6.2–§6.3; ADR 0034. The single write path with the step order of §3.7
(epoch check before the receipt answer; refusal receipts bound to the decided revision), derived
event ids (golden-tested), canonical intent digests per command type (a test fails on a command
without one), `with_revision_retry` (only `WrongExpectedRevision` and `ProjectionGenerationMoved`;
load and decide inside), `OutcomeUnknown` resolution by receipt, after-commit kicks,
`SUPPORTED_EPOCH`/`required_epoch`, the start-up kind check feeding safe mode; architecture rules
`ARCH-single-append`, `ARCH-no-global-order`, `ARCH-migration-frozen`, the epoch rule, the
golden-fixture `fixtures.lock` (fnd §3.3).
Accept: fixtures fail a second `append` caller and a global-order query; a retried command returns
its receipt; a refusal is replayed at the same revision and re-decided after it moved; a reused id
with another intent is refused; an unknown stored kind starts safe mode.
Landed with ADR 0041: refusal receipts bound to every stream the decision read (port, memory,
SQLite, JC-28's two-read half); `CommandBody`; `ARCH-single-append`. The epoch rule holds by
construction (epochs come from the registry) and in the golden harness. The global-order fixture,
`ARCH-journal-sql`, `ARCH-migration-frozen` and `fixtures.lock` moved to ES-03R.
`with_revision_retry` retries `Conflict` (`WrongExpectedRevision`) only: `ProjectionGenerationMoved`
does not exist before ES-12, which adds it as the second retried error (`SaveError` is
`#[non_exhaustive]`, and `definite` matches `AppendError` exhaustively so the new variant fails to
compile until its retry is decided).

#### ES-03R Remaining store rules
Cites: event-store §4.3, §6.1; fnd §3.3; ver §4.1; ADR 0041. `ARCH-no-global-order` (adapter SQL
ordering by `rowid`, a time column or a revision across streams; a store-port method returning
events of several streams), `ARCH-journal-sql`, `ARCH-migration-frozen` over `migrations.lock`, and
`fixtures.lock` (the hashes of every frozen event fixture, checked by the golden harness).
Accept: each rule's negative fixture fails it; changing a frozen fixture or a released migration
fails the gate.
Landed with ADR 0041's amendment: the four rules (`fixtures.lock` as `ARCH-fixtures-lock`, in the
architecture stage rather than the golden harness, so one check covers every family and crate),
`migrations.lock` and `fixtures.lock` at the repository root; the ES-03 review's fixes
(`ARCH-single-append` by path shape, narrowed exemptions, `execute` refusing reads).

#### ES-04 ⛳ Projections
Cites: event-store §3.6, §6.1, §6.4, I16. `ProjectionSpec`, stream-local inline projections computed
outside the transaction, `projection_row` documents with generations, rebuild by stream enumeration
with applied revisions (offline form here; online in ES-12), first projections `attempts`,
`slots`, `pools`, `pending_effects`, `recent_failures` (query-time views for cross-stream counts).
PC-01..PC-06 on memory and SQLite; `ARCH-projection-locality`.
Accept: PC green; "rebuild equals live" property; a cross-stream inline write is refused.
Note (ES-04, as built; event-store §3.6 "As built (ES-04)"): PC-01..PC-06 run on memory and SQLite
(fresh, reopened, two writers, crash-reopened); "rebuild equals live" is a property over seeded
pool histories (`tests/store/projections.rs`); a cross-stream write is `Malformed` in every journal
and `ARCH-projection-locality` in the code. Later tasks: CP-04 runs `projection::prepare` after the
stored-kinds check and before any writer, and RT-02 builds `AggregateStore::with_projections`
with `projection::control()` and a `BuildId` from the build; CP-01 makes `queries` the operator
use cases' read side; ES-08 must read the rows at the snapshot's revision (`stream_rows` with
`applied`) instead of folding from revision 0 once a load starts from a snapshot; ES-09 ports
migration 0004 and runs PC on PostgreSQL; ES-12 adds dual writes into the shadow generation and
the cutover fence to the unit.
Note (ES-04F, the ES-04 checkpoint review; event-store §3.6 "As fixed (ES-04F)"): a unit writes
its streams' whole row sets, `prepare` also rebuilds a projection with a stream behind its head,
the offline cutover is refused while a stream moved after its fold, and a rebuild claims its
generation (migration 0005, floor 2); PC-10..PC-12 and "rebuild equals live" over pool, host and
attempt histories run on memory and SQLite. ES-09 ports migration 0005 and the `behind` and
cutover checks; ES-12 keeps the claim for its shadow generation.

#### ES-06 Event-store model
Cites: event-store §7.3, D10, ver §6; ADR 0034 (E7: before delivery). `formal/event_store.qnt` and
its scenarios module with `step`, `implStepSerial`, the biased relation and `allInvariants`,
including refusal receipts bound to revisions (`refusalReplayedAtSameRevision`) and, for ES-12, the
rebuild-generation part (`shadowRebuildDualWrite`, `cutoverFence`); every invariant shown to catch a
scratch mutation; registered in `MODELS`; regression traces exported.
Accept: scenarios pass; the two negative worlds break their invariants; `formal-freshness` green.
Note (ES-06F, the ES-06 review): the model splits the store's epoch check from its receipt read
(`request`, `decide`) and found the journals answering a replay before the epoch: a rolled-back
build racing a newer one could answer for the newer build's outcome. Every journal now judges
the epochs of the streams a receipt's answer is for with the receipt (JC-33), and the store
re-reads them after the receipt; a refusal receipt carrying an inbox key is
`Malformed(RefusalWithInbox)` (JC-34, ADR 0041 rule 6); `EpochAboveBuild` names the lowest
stream. Component relations `storeOnlyStep` and `deliveryOnlyStep` take Apalache to where
ES-I14, ES-I15 and `directivesFromJournal` are reached (`doc/formal-models.md`, "event_store").

#### ES-05 Durable delivery
Cites: event-store §3.4, §5; ADR 0034 (E2). `DeliveryLedger` (memory, SQLite), marks written by the
append for registered consumers, `DeliveryWorker`, `catch_up`, kicks, `retry_after` with jittered
backoff, DC-01..DC-25 with `UnfencedLedger`, `ClearAllMarksLedger`, `HeadTrustingWorker`,
`SkippingLedger`; the `DirectiveIssued` event shape and the `directive_relay` consumer skeleton.
Accept: DC green on memory and SQLite (all modes); every broken ledger fails its cases.
ES-03 (ADR 0041 rule 6): a refusal consumes no inbox key, so a consumer or observation handler
that deduplicates by inbox treats `Outcome::Refused` as handled (acked) and never reads
"not in the inbox" as "not yet decided"; the refusal receipt answers a redelivery.
Note (ES-05, as built; event-store §3.4 "As built", §5.1): the model gained `retire` and the
scenario `retireThenRegister` first. Later tasks: CP-02 implements `DirectiveSink` (the relay
hands it the decoded `DirectiveIssued` with stream, revision, event id and fence) and keeps the
data plane's dedupe by `directive_id`; CP-04 and RT-02 call `DeliveryWorker::catch_up` per
consumer after the start-up checks, own the `Kicks` wiring (one per consumer, `AggregateStore`'s
notifier) and the coarse timer, and pass the SQLite ledger a store clock; ES-07 maps the model's
consumer actions onto the ledger (the claim's fence is its token); ES-09 ports migration 0002
(floor 2) and runs the DC suite in its modes.
Note (ES-05F, the review of ES-05; event-store §3.4 "As built (ES-05F)"): the worker cuts a
`handle` at `DeliveryConfig::handle_budget` (below the lease) on a `DeliveryTimer` and releases
with a backoff (DC-26), claims one stream at a time (DC-27), backs off and reports a read that ends
short of its mark; migration 0003 (floor 2) refuses lowering a dispatch mark, which ES-09 ports.
CP-04 picks the production store clock on SQLite: one that does not step forward (a forward step
ends leases early, which costs only duplicates), and RT-02's supervision passes the runtime clock
as the worker's `DeliveryTimer`.
Note (ES-05G, the review of ES-05F; event-store §3.4 "As built (ES-05G)"): a drain handles a
stream it gave up on (failed, cut, short read, lost) at most once and returns when discovery comes
back round to it (DC-28, `CursorlessLedger`); the short-read ERROR has its own book; the worker's
books evict the least recently touched entry; a worker without its `handle` deadline is DC-26's
negative control. The ES-09 PostgreSQL ledger keeps the round-robin cursor DC-28 requires.

#### ES-07 Event-store conformance driver
Cites: event-store §7.3, ver §6.2. Driver over memory (`step`) and SQLite (`implStepSerial`, two
connections), reading state through the ports only; the driver mutants of §7.3 each fail a named
committed trace at a named step; generated traces per push.
Accept: committed and 30 generated traces replay clean; each mutant caught where declared.

#### ES-08 Snapshots
Cites: event-store §3.5, ES-I8; ADR 0034 (E8). Port, memory and SQLite stores, worker, restore path
reachable only from `AggregateStore` (architecture rule), SC-01..SC-11, model actions and scenarios
added to ES-06's model with traces replayed by ES-07's driver, a property "snapshot plus tail
equals whole fold".
Accept: SC green; `BlindSnapshotUpsert` and `ResealingSnapshots` caught by contract and trace.

#### ES-09 ⛳ PostgreSQL adapter
Cites: event-store §4, §7.1, §7.3; ADR 0035 (E4). New crate `mayfly-adapter-postgres` (members,
`architecture.toml`, external allowlist: the PostgreSQL client crate its ADR picks, `tokio`,
`serde_json`, `tracing`, `thiserror`); migrations mirroring ES-02's numbers; `cargo xtask
schema-parity`; journal, delivery, snapshot and projection stores; owner lease (§4.5);
`cargo xtask` stage `contract-postgres` that starts a throwaway PostgreSQL 17 **Docker container**
from `mirror.gcr.io/library/postgres` pinned by digest in `tools/versions.toml` (labelled with
the run id, `127.0.0.1`, free port, removed afterwards); `doctor` checks Docker and the image; a
missing CLI or stopped daemon fails closed with a message; every contract in the PostgreSQL modes;
ES-07's driver on PostgreSQL with `pg_blocking_pids` checks; a `postgres` job in `ci.yml` under
`required` running the same stage. ADR for the client crate.
Accept: every JC/DC/SC/PC case green on PostgreSQL locally and in CI; committed traces replay with
blocker checks; parity green; `GlobalLockJournal` caught by JC-22's blocking half; the stage fails
(not skips) without Docker.
Note (ES-05F, marks against a concurrent registration): under `READ COMMITTED` (or snapshot
isolation) an append reads `delivery_consumer` at its first statement, so a `register` plus that
consumer's bootstrap page can commit between the append's read and its commit: the append marks
no row for the new consumer, and the bootstrap, which read the stream's head before the append
committed, marked it only up to the old head. The new event is then never marked: a skip. SQLite
cannot show it (one writer at a time). The PostgreSQL adapter must order the two: the append
takes a shared lock on the consumer set (`SELECT … FROM delivery_consumer FOR SHARE`, or a shared
advisory lock on a fixed key) before it writes its marks, and `register` takes the exclusive one
(`LOCK TABLE delivery_consumer IN SHARE ROW EXCLUSIVE MODE`, or the exclusive advisory lock), so a
registration commits wholly before or wholly after each unit; then the bootstrap sees every unit
that did not mark the consumer. ES-09 adds a contract case for it (the next free DC id: a
registration and its bootstrap racing appends on two connections, with the append held between
its consumer read and its commit by a test hook; every committed event is marked or covered by the
bootstrap) and the lock's place in §4.2's order (it is taken before any stream head, so it adds no
wait-for cycle with ES-I16).

#### ES-10 Store lab
Cites: event-store §7.5, ver §8, D11; ADR 0035 (E5). `tools/storelab-worker`, `ARCH-store-hooks`,
workloads SW1–SW10 on SQLite and PostgreSQL (Docker), nemesis of §7.5; histories exported to
**Knossos** (pinned JAR with SHA-256 in `tools/versions.toml`, on the pinned JVM) with one CAS
register per stream; identity and delivery as audit assertions; fixture histories with expected
verdicts (legal, illegal, ambiguous, harness-broken) through the real checker; the lab mutants of
§7.6 each turning its workload `FAIL` with a witness; `faultlab suite --only store-` in the weekly
lane. If Knossos does not scale, measure and propose Elle by an amendment of ADR 0035.
Accept: fixtures give their verdicts; core store workloads PASS; each mutant FAIL; a scenario
whose fault never hits is `INCONCLUSIVE`; a missing Knossos fails closed.

#### ES-11 Compatibility harness and upgrade matrix
Cites: event-store §6.1a, §6.5; ADR 0043. `cargo xtask compat` with a scenario corpus,
run as N → N+1 → N on SQLite locally and on both engines in CI, plus an **upgrade matrix** from
every released version to the current build (forward jumps of any size), from the first tagged
release on: CI opens the journal of **every released version** and upgrades it straight to the
current build, never only the previous one (ADR 0043).
Accept: a deliberately incompatible event change (a rename) fails it; a skipped-version upgrade in
the matrix passes; the matrix has one row per released version.

#### ES-12 Online projection rebuild
Cites: event-store §3.6, ES-I11, §6.4; ADR 0034 (E9). Shadow generations built stream by stream in
the background; dual writes of inline rows to the active and the shadow generation; the cutover
fence (one transaction flips the active generation; a unit computed for the old set is refused
`ProjectionGenerationMoved` and retried); resumable after a crash from applied revisions;
PC-07..PC-09 on memory, SQLite and PostgreSQL; the model's rebuild scenarios replayed by ES-07's
driver; `mayfly recover --rebuild-projections` triggers it.
Accept: PC-07..PC-09 green; admission is never blocked by a version mismatch; a driver mutant that
skips the dual write is caught.

#### ES-13 Release claims when a run ends in order (done)
Built with CP-34, the same card under its later name: every delivery loop ends through
`consume::until_stopped`, which calls `DeliveryWorker::stop`, then `DeliveryWorker::cut` after 5 s
(ADR 0091's proposed amendment). Cites: ADR 0093; `doc/event-store.md` §5. Before it, a run that
ended in order (SIGTERM, a session's end) could leave a lease on a stream it was handling, and the
next run waited for it, up to 30 s (about four minutes for the registration manager's). Release the claims a consumer holds when its loop is stopped, without
moving a checkpoint; a killed run's leases still run out by themselves.
Accept: after an orderly end with a handler in flight, the next run claims that stream at once; the
event is delivered again, never skipped.

#### ES-14 The SQLite journal reaches the disk on macOS (done)
Cites: `doc/event-store.md` ES-I19. The orchestrator's card (2026-12-24). The journal set
`synchronous = FULL` but neither `fullfsync` nor `checkpoint_fullfsync`, so on macOS the last committed
units could be lost in a power cut or a kernel panic. Built (8479dd0): both are set where a connection
is opened and read back like the others; ES-I19 and the durability row say so. No Linux test can show
the effect; HW-01 measures the cost.

#### ES-15 A whole copy before every migration
Cites: `doc/event-store.md` §6.1a, ADR 0043. Any file under the copy's name used to count as the
copy, so a crash midway left a broken one for good, and after a full disk the second start migrated
with an empty file for a copy. Now: written under a temporary name, synced, checked, renamed; one
already there is checked again and set aside, never deleted, when it is damaged or older than the
journal; no room refuses the migration and says how much is needed. After its review: one copy per
start, the free space read before anything is written, and stream heads compared too.
Accept: a partial copy present at start is replaced and kept; a full disk refuses at every start and
leaves nothing behind; the runbook says where the copy is, when it can go and how to go back.
Left open: after going back, `epoch_below_floor` holds the host in safe mode, and no command ends
that yet (`recover --apply` of plan §11 is not built); OPS-08 needs it.

#### ES-16 The journal in crates of its own
Cites: `doc/event-store.md` §1.1, §3, §4; plan §4. The orchestrator's card (2026-12-25), planned and
not started; not before the first release. The store is storage-neutral, but its port and values live in
`mayfly-control` and the SQLite adapter depends on that crate, so the store cannot be used, tested or
read without the rest of the control plane. Move the journal's values, the unit of work, its checks,
results and errors into a pure crate, and the journal, delivery and projection contracts into a crate
beside it; `mayfly-control` re-exports what it uses. Event kinds, epochs, projection specs and consumers
stay with their owners and are passed in. Nothing else changes: no schema, no file format, no invariant,
no error order. An ADR for the crates and their names; `architecture.toml` keeps product crates out of
them. ES-09 is best built after this, so that the PostgreSQL adapter is written against the neutral
crate; the port stays internal until both adapters pass.
Accept: the contracts, the conformance traces and the store's tests pass unchanged; a journal written by
the build before opens, grows, and opens again with that build; an architecture fixture refuses a
product crate inside the new ones.

#### ES-17 ⛳ The store as a library of its own
Cites: `doc/event-store.md` §1.1, §7; ADR 0035. The orchestrator's card (2026-12-25), planned. Only once
SQLite and PostgreSQL pass the same contracts and the store lab has run on both: an interface that one
engine alone has shaped would change again. The guide to its guarantees and limits, which errors a
caller may retry, a policy for versions, and an example that is not mayfly. The PostgreSQL adapter works
with any connection setup, direct or pooled: it relies on no session settings, session locks or named
statements. The contracts pin it by giving every transaction another session; no pooler is needed. No
server and no second storage layout.
Accept: **the owner decides** whether it is published, its name, its repository and its licence.
mayfly builds against the published version with every gate green, or the card is closed with the reason.

#### ES-18 A new process ends the leases of the dead one
Cites: `doc/event-store.md` §4.5, §5; ADRs 0091, 0093; ES-13; LNK-01's note. The orchestrator's card
(2026-12-25); before HW-03. A killed `mayflyd` leaves its consumers' leases: the next one is given
nothing of those streams until they end, up to 30 s, and up to 241 s for the registration manager's,
because one call to GitHub may take that long. The manager's pass at a run's start covers what was left
undone (`placement::should_release_the_slot_without_waiting_for_the_killed_managers_lease_when_mayflyd_restarts`),
but an event that comes later, a job's end for one, waits for the next pass, up to a minute; and that
test's drained VM waited almost 30 s for the relay's lease before it was stopped.
Change: under the state-dir lock, before any consumer starts, a new process ends every lease of the
store. The lengths stay as they are.
What was checked in the code (2026-12-25), and nothing speaks against it on SQLite:
- *Split roles*: only the process that holds the control plane's lock opens the ledger; `--role data`
  takes another lock and opens no journal.
- *Another holder in the same process*: done once per process, right after the lock and never at a
  run's start, so no worker exists yet. A run that ends in order releases its own (ES-13).
- *A holder that is alive after all*: the fence stays and rises with the next claim, so its `renew`,
  `advance` and `release` are refused, as after any takeover. An effect already in flight may happen
  twice, which every consumer must bear already (§5, "What the lease fences").
- *A call to GitHub the dead process had sent*: it may still take effect. A mint is recorded before it is
  sent and never sent again; its runner is found by name, and absent only after two empty listings with
  the grace between them, which does not depend on the lease. A removal may be asked twice.
- *PostgreSQL*: a session's advisory lock can be lost while its process lives, so it proves no death.
The ledger port gets one operation for it, which a store without an exclusive owner refuses; there the
leases run out as today. It also ends the wait a wall clock set back between two runs would lengthen.
Model first: `formal/event_store.qnt` gets the step (every lease ended at once, fences kept), possible
only when no worker of the process before it is left, and a scenario with the dead worker's late
`advance` refused.
Accept: contract cases for the memory and SQLite ledgers (a lease ended is claimed at once with a higher
fence; the old claim is refused; marks, checkpoints and backoffs unchanged) and one for a ledger that
refuses; a daemon test in which an event that comes after a kill's restart is handled at once although
the dead manager's lease had minutes left; the two daemon tests that place such leases
(LNK-01's and the one above) keep proving what they prove, by the pass or the wake alone.

### Phase 3 — the two planes and the walking skeleton

#### CP-01 Commands and queries
Cites: plan §5.4. `commands` and `queries` modules of `mayfly-control`; the CQRS semantic rule of
xtask selects them (commands name no query/projection type and return no read DTO; queries take no
write port). Operator use cases: drain, resume, pause, status, attempt timeline.
Accept: architecture fixtures for both directions; component tests with `MemoryJournal`.
Note (RT-03, pre-empted): RT-03 created `mayfly_control::commands` (the operator's pool
pause/resume/drain, breaker reset and host drain/resume, each taking the caller's `Actor`) and
serves status, `pool list` and `vm list` from the existing `queries::fleet` and
`queries::pending_effects` (the mapping to the wire is composition's
`operator::status`). Left to CP-01: setting `CQRS_SELECTORS_REQUIRED` with its
`missing-query-selector` fixture, "queries take no write port", and the attempt timeline
(`mayfly vm inspect`).

#### CP-02 Attempt saga and directive relay
Cites: plan §5.4, §6, §3.2; event-store §5.2–§5.3; ADR 0034. Both are durable consumers on ES-05. The
saga turns lifecycle events into the next command (dm P6); the `directive_relay` delivers
`DirectiveIssued` events over the link stamped with the current epoch, holds create/destroy kinds
in safe mode (I29), and a deadline is the saga's `RecordDirectiveTimeout` command, which moves the
attempt to `Unknown` (never to success).
Accept: component tests: lost reply → `Unknown`, not retry-with-new-name; same directive id on
resend; a relay killed between send and advance resends the same `directive_id`.
Note (ES-05F): the relay's sends are at least once and **not ordered** across a takeover: a stale
relay worker whose lease ran out mid-send can put directive 5 on the link after the new holder sent
5 and 6 (the checkpoint stays fenced; the link is not). The `DirectiveSink` and the data plane
therefore dedupe by `directive_id` (derived from the `IssueNext` command's id,
`saga::directive_of`) and judge each directive on its own (generation,
host epoch, the attempt's state), never by per-stream order or "the one after the last seen"; a
component test sends 6 before a late 5 and shows 5 neither undoes 6 nor runs twice. `send` puts
its own deadline below the relay's `handle_budget` (DC-26).
As built: `mayfly_control::saga::AttemptSaga` (the pure table `attempt::next_step`),
`Attempt`'s new `RecordDirectiveSent` (event `DirectiveSent`, recorded by the sink once the link
took the frame: a deadline runs only from the send, so a held directive never times out) and
`RecordDirectiveTimeout`, `delivery::LinkSink` with the `DirectiveDetails` port, and
`sessions::HostSessions`; `doc/event-store.md` §5.2 "As built (CP-02)". The cross-plane
component tests are `crates/mayfly-composition/tests/directive_loop/` (one also on SQLite).

Note (CP-07): P2's `start_attempt` answers `Started::NotPlaced` when the pin's base is not
materialised on the host; whoever drives P2 waits for a placement kick and starts again then,
never releasing the lease or retrying at once.

#### CP-03 Reconciler
Cites: plan §9, §10; dm P5, P22, P23; ADRs 0024, 0028. Level-triggered pass (≤ 1/min plus events):
desired from the scale sets, capacity from the latest **reported** capacity per host, per-scale-set
carve-outs (I24), shortfall, `min_prepared`, hysteresis; reserve, retire, cleanup commands through
the capacity policy and the recovery table; a data-plane `insufficient_resources` refusal is a
definite no and re-read next pass.
Accept: 1,000-step seeded simulation in testkit never violates I02/I03/I04/I07/I08/I23/I24/I26/I27
and never allocates beyond a report.
Note (DEC-06F, ADR 0069): each pass hands `capacity::plan` every pool's policy through
`mayfly_composition::config::plan_policy` (a pool's `capacity_policy`; RT-02 wires it where
composition builds the plan's pool inputs). For a `demand` pool the pass derives `waiting` = the
pool's scale set's latest `totalAssignedJobs` beyond its live runners, plus its `min_prepared`
deficit, never capped by the pool's carve-out or the `maxCapacity` sent (a capped count feeds back:
carved nothing, told nothing; `formal/scheduling.qnt`'s `demandStarvesWhenDemandIsInvisibleTest`).
Accept adds: a `demand` pool with no waiting job keeps nothing ahead of a later pool, and one with
assigned jobs beyond its runners is carved for them (component test through the config).
Note (CP-03, as built): the pure pass is `mayfly_control_domain::reconcile::plan_pass`, the
driver `mayfly_control::reconciler` (reads `queries::fleet` over the new `hosts` and
`scale_sets` projections and the `attempts` row's `refused` and `vm_gone`, attempts v3).
Hysteresis: a pool's prepared surplus (prepared beyond its shortfall and `min_prepared`) is
retired `surplus` only once it has lasted `Settings::hysteresis` (5 min); reservations are never
delayed. An `insufficient_resources` refusal holds its host (nothing reserved, the scale set told
its runners only) until a newer report is applied. Cleanup: `ReleaseSlot` on `vm_deleted` /
`attempt_lost` evidence or `attempt_never_started` after `Settings::start_grace`, and
`CompleteHostDrain` / `CompletePoolDrain`. The recovery table is not consulted by the pass: its
inventory-driven rows stay CP-04's. Composition maps `capacity_policy` with
`config::reconciler_policies`; RT-02 wires the driver's `Kicks` and timer. `max_prepared_age`
retirement is not built here (it needs the prepared instant; CP-06 or OPS-06).
Note (CP-03F, review of CP-03): `ReleaseSlot{attempt_never_started}` stays planned by the pass
but is decided at the save: the reconciler saves it with a read of the attempt stream expecting
no stream, and P2's `StartAttempt` (the fleet kit's `World::start`) reads the host stream at the
revision showing the lease, so either order keeps a live VM's slot held
(`formal/scheduling.qnt`: `startAttempt`, `releaseUnstarted`, `noVmWithoutLease`). The
attempts projection is v4: `capacity_refused_at` (the revision of the latest
`insufficient_resources` refusal, kept after a retry) holds the host even when the attempt
retried before the pass, and `retirement_requested` keeps the pass from asking again or counting
the attempt. A draining host's preparing, prepared and listening VMs are left out of the pool's
need (no over-retirement below `min_prepared`). Reservation ids carry host, pool and terms
revision; releases are issued before reservations. The simulation adds the data plane's real
capacity (refusals only when a clone does not fit it), `target_absent` vanishes, pool drains,
image pin changes, a read lag, an independent I03, a held-host check and a no-VM-without-lease
check, and a negative control (`should_find_violations_when_a_plan_ignores_admission`). A longer
seeded run in a slower lane is not wired: the weekly `formal.yml` lane has no `xtask` stage that
runs the fleet simulation yet (a follow-up: a `--seeds/--steps` flag beside `conformance`).

#### CP-04 Observation inbox and startup recovery
Cites: plan §10, §3.2; dm P1, P3; event-store §5.4, §6.3; ADRs 0025, 0026, 0037. Observations enter
through units with `InboxKey { data_plane, observation_id }` (stale generations and epochs recorded
as ignored); the startup use case P1: migration floor and stored-kinds checks, epoch floor (I17),
`StartRun`/`MintEpoch`, handshake, inventory with shim locks and `exit.json`, `Unknown` resolved
only by observation, classification, `AdmissionOpened{recovery_done}`, then `catch_up`.
Accept: component tests for each recovery row; safe mode admits nothing and deletes nothing; F35,
F42, F43 at component level.
Note (DEC-04F, ADR 0052's correction): the unit that maps `CapacityReported` into the `Host`'s
`ReportedCapacity` zeroes what each dimension listed in the report's `unknown` can deliver (its
`total` share, `vm_slots` or `macos_guests`), because `capacity::admissible` reads totals,
foreign and base use, never `free`; until then the control plane may propose in an unknown
dimension and be refused `capacity_unknown` by the data plane. Accept adds: a report with an
unknown dimension admits nothing there (component test).
Note (DEC-05): the handshake's `Welcome` carries `cp_clock`, the `Clock` port's reading when it
is written (ADR 0020's amendment); the link's mapping of an answer reads `target_absent` as the
`Attempt`'s `RefusalReason::TargetAbsent` (ADR 0066). Accept adds: a welcome carries the clock.
Note (CP-02): the handshake records each session in `mayfly_control::sessions::HostSessions`
(`open` with the welcome's epoch and mode, `set_mode` on entering or leaving safe mode): the saga
issues no command and the relay's sink sends nothing for a host without one. The saga's deadline
timers are memory: after adopting the attempts, recovery calls `AttemptSaga::reconsider` for each
so a directive still in flight gets its timeout again. The sink holds a directive decided under
an older epoch (`attempt_not_adopted`) until the attempt is adopted; recovery decides what an
adopted attempt's pending directive becomes (inventory first, plan §10) before that redelivery
sends it. The inbox's mapping of an answer to a `Fact` replaces the test stand-in `Cp::record`
of `crates/mayfly-composition/tests/directive_loop/support.rs`.
Note (KER-10F, corrected by KER-10G; the repair use case of P20): a recovery plan's `heads` are
the revisions of the streams it read, the attempts it acts on included, and the use case keeps
the aggregate's input honest through the store, not as a value the caller echoes: (1)
`ProposePlan` is issued under the run's own epoch with `bindings.epoch` equal to it (and
`ApprovePlan` in the same run); (2) a **plan-stream** unit (`BeginAction`, `CompletePlan`) carries
`Observed { heads: bindings.read_now(..), .. }`, the bound streams read **now**, and appends with
`HeadsRead::read_conditions()`, those **current** revisions, as its ADR 0041 reads (built inside
its own `with_revision_retry` closure): a stream that moves after the read refuses the unit and
the retry reads it again, and the aggregate compares the current revisions with the bound ones and
records `RecoveryPlanRefused{journal_heads}` when they differ. Conditioning these units on the
bound revisions would refuse forever the unit that must record the refusal. (3) Only an action's
**attempt command** unit is conditioned on the **bound** revisions, `Bindings::read_conditions()`
(the attempt's own stream as its expected revision), so it never runs on a moved world (the
model's `planActWith`). (4) `RecordOutcome` carries the attempt unit's receipt (stream, revision
before and after), never a recomputed digest. Accept adds: a component test in which another
writer appends to a bound attempt stream between an action's intent and its attempt command: the
command is refused, the next `BeginAction` (conditioned on the current heads) is accepted and
records the plan refused, and no further action executes; and one in which a command under a new
run epoch refuses the plan
(`formal/recovery.qnt`: `foreignWriteBeforeTheActionRefusesTest`,
`foreignWriteBeforeTheOutcomeRefusesTest`). Leaving safe mode by a plan passes the plan's epoch
and a verification taken after `RecoveryPlanCompleted`; the daemon then restarts
(`restart_required` refuses `CompleteRecovery` in that run). `MintEpoch.crash_loop` is the
service manager's start count of P25.

Note (CP-04, as built): `mayfly_control::start` (P2: the lease and the host's revision read in
one fold, `AggregateStore::load_with_head`, the unit conditioned on that revision),
`mayfly_control::inbox` (P8: `InboxKey{dp-<host digest>, <epoch>/<observation id>}`, since a data
plane restarted under a new epoch may reuse ids; one unit per target with a command id derived
from host, epoch, observation and target; `Ok` is the licence to ack; a refusal is handled and
consumes no key; an inventory becomes `VmPresent`, `VmObservedStopped` or `VmAbsent` per attempt
the `Host` leases, keyed `<epoch>/<observation>/<attempt>/<n>`, the host's leases being the
bounded, host-scoped index of attempts that may have a VM; `RunnerExited` and
`VmObservedStopped` routed by exact VM name among them; a capacity report zeroes each unknown
dimension), `mayfly_control::recovery` (P1: verify through the `StructureCheck` port,
`projection::prepare` before any writer unless a kind is unknown, `StartRun`, hello,
`MintEpoch` with the floor and the `crash_loop` input OPS-05 computes, a verified restart,
`CloseAdmission{recovering}` on a registered host, `Welcome` with `cp_clock`,
`HostSessions::open`; then per inventory: wait on an incomplete one, propose only in safe mode,
else adopt, record the inventory through the inbox, `RequestRetirement`/`Quarantine` for the
rows that ask, `AttemptSaga::reconsider` per adopted attempt, and, unless a listed VM said
nothing (`Recovery::Waiting`), `CompleteRecovery` and `OpenAdmission{recovering}`;
`enter_safe_mode` calls `set_mode`, `session_ended` calls `close`) and
`mayfly_control::recovery::repair` (P20 application: plan units read now and conditioned on the
current heads, the attempt command on the bound ones through `SaveRequest::with_expected` for its
own stream, an open intent resumed by re-running the attempt command so its receipt answers, the
outcome from the attempt unit's receipt, `LeaveSafeMode{plan_completed}` with a verification taken
after the completion). Left for later tasks: `DeleteLeaked` and `Report` rows are reported (no
attempt command deletes for a terminal attempt). `SuspendCleanup`: the model adopts the attempt
with its effect held (`hold`), but the `Attempt` aggregate cannot hold a directive in flight after
an adoption (the relay would send the pending delete again; `Quarantine` is refused while a
directive is in flight), so the attempt is left unadopted: the sink holds its delete, its lease
keeps its slot, recovery completes and reopens admission with it in `Recovered::held`, and
`Startup::resume_held` classifies it again on every later inventory (RT-02 calls it) until GitHub
reports the runner offline or gone (an unreadable GitHub keeps it held, CP-04H). The divergence
was recorded in `doc/formal-models.md`;
CP-04C closed it model first (the attempt is now adopted with its cleanup held; see its card). A pass that waits keeps its counts for the one that completes. A
plan's quarantine adopts first, after checking purely that the quarantine would be accepted on
the adopted state. A shared
`inventory_ref` derives an adoption's reference from the inventory observation or the plan's
inventory digest (no inventory event); a plan's `report`/`ignore` actions have no command
(`Applied::NoCommand`: the drawer leaves them out); the listing carries no shim or `exit.json`
facts (a running VM's shim is read as alive); a reconnect's new epoch, the per-consumer
`catch_up` and the wiring are RT-02's; F42 (restart within the session TTL) needs the listener
and moves to GH-04; the capacity report's `base` is recorded as zero (CP-04B).

#### CP-04B Our non-VM use in the capacity report
Cites: ADR 0024, ADR 0052, plan §3.2, `doc/event-store.md` §6 (compatibility). The protocol's
`CapacityReport` does not separate our own use outside any VM (image files, bases, pulls in
flight) from `used`, so CP-04's inbox records `ReportedCapacity::base` as zero and the control
plane may propose a VM the data plane's ledger then refuses `insufficient_resources` (the host is
held until a newer report, CP-03). Add an optional `base: Capacity` to `CapacityReport`
(additive; a reader that ignores it stays correct), written by the data plane's ledger
(`images` + `bases` + in-flight pulls) in a release that only writes it, read by the inbox in the
next (prepare, then activate). Interim, until then: the inbox derives a conservative `base` as
`used − foreign − Σ` the footprints of the host's leases, floored at zero per dimension, so the
control plane over-estimates our own use and under-admits rather than proposing what will be
refused.
Accept: a report with `base` records it; one without it records the interim estimate, never
more admissible than with it (property); a session older than the field gets none (`written_in`).

#### CP-04C Hold an attempt's cleanup after adoption
Cites: plan §10 ("Deleting | present | active"), `formal/recovery.qnt` (`apply`'s `hold`,
`activeRunnerSuspendsCleanupTest`), `doc/formal-models.md` (recovery, "Code diverges from the
model"), ADRs 0025, 0034. CP-04 leaves a held cleanup's attempt unadopted, because the `Attempt`
cannot hold a directive in flight after an adoption. Model first in `formal/lifecycle.qnt`: an
adoption reads a directive in flight as `Unknown` (as `recovery.qnt` already assumes), and a
`HoldCleanup` command (with its release) records the hold that the saga's next step and the
relay's sink respect; then the aggregate, its matrix, goldens and determinism cases, and start-up
adopting a held attempt with its cleanup held, as the model does.
Accept: the model's scenarios pass with a negative control (a hold the sink ignores sends the
delete); a held attempt is adopted and no delete is sent until the hold is released, which
happens only once GitHub reports the runner offline or gone (an unreadable GitHub keeps it); the
divergence note in `doc/formal-models.md` is removed.
Note (2026-11-16, CP-04D): the model change this card plans first, "an adoption reads a
directive in flight as `Unknown`", is made by CP-04D: `formal/lifecycle.qnt`'s `adopted` and
`decide_adopt` record `DirectiveOutcomeUnknown` for a pending directive recorded sent
(`DirectiveSent`); one issued and not sent stays in flight for the relay to send under the new
epoch. Build the hold on it: a held cleanup's sent delete is `Unknown` from the adoption, and the
inventory then reads it not applied while the VM is listed, so the hold must keep the saga from
issuing the delete again, not only the relay's sink from sending it (an unsent delete stays in
flight and is the sink's to hold).
As built (CP-04C): `formal/lifecycle.qnt` gains the attempt's `hold`, the commands `holdCleanup`
(a `Deleting` attempt not held; start-up's, under the next run before the adoption) and
`releaseCleanup` (held, and adopted under that run: `heldBeforeAdoption`), `nextDirective`
answering none while held, `canRelaySend` refusing while held, and the invariant
`heldCleanupIssuesAndSendsNothing` (a ghost `actedWhileHeld`); scenarios
`heldCleanupUnsentDeleteWaitsForReleaseTest`, `heldCleanupSentDeleteNotIssuedAgainTest` (both
regression traces), `holdOnlyOnADeleteTest`, and the controls `holdIgnoredBySinkSendsTheDeleteTest`
and `holdIgnoredBySagaIssuesTheDeleteAgainTest`. Bounded verification at depth 8 barely reaches
the hold; the invariant is checked mainly by the scenarios and by simulation.
The `Attempt` gains the commands `HoldCleanup` and `ReleaseCleanup`, the events `CleanupHeld` and
`CleanupReleased` (new types, v1, empty), `AttemptState::cleanup_held`, and the refusals
`cleanup_held` (an `IssueNext` while held), `no_cleanup_to_hold`, `cleanup_not_held` and
`startup_only` (both commands are start-up's alone, as `ResolveQuarantine` is an operator's);
`HoldCleanup` is taken under a newer run epoch (it is recorded before the adoption) and with a
directive pending; a `RecordDirectiveSent` is still accepted while held (the frame did go out).
Start-up recovery records `HoldCleanup`, then `Adopt`, for a `SuspendCleanup` row; a hold taken
on a later pass of the run, after an earlier pass adopted the attempt, is best-effort: a delete
the saga issued and the sink took before the hold commits can still go out.
`Recovered::held` is read back from the journal as `resume_held` reads it (held, not ended), so a
refused hold is not listed. `Startup::resume_held` records `ReleaseCleanup` and has the saga
reconsider only when GitHub's view is `offline` or `absent` (unreachable, missing or active keeps
it). The relay's `LinkSink` answers `cleanup_held` (counted in `SinkStats::held_cleanup`) while
held. The hold survives a quarantine and its resolution (nothing is issued until start-up releases
it); there is no operator release. Limitation: terminal mode's graceful stop does not settle while
a cleanup is held (its lease is not quarantined, `stop_settled`), so it ends at `busy_wait`, then
P24. The conformance driver maps both commands (the hold under the next run's epoch) and observes
`hold` and `issues_while_held`; the sink half of the hold is not driven and is pinned by the Rust
tests only.
Compatibility: an older build that meets `CleanupHeld` or `CleanupReleased` meets an unknown kind
and enters safe mode (event-store §6.3), which admits and deletes nothing; a build that skipped
them would send a held delete, which is why they are new types. One commit is acceptable only
because no release has shipped yet (no tags): `doc/event-store.md` §6.1 and §6.1a require prepare
then activate for a change release N must not ignore, and safe mode is the backstop, not the
licence. After the first release the same change needs a prepare release first (N+1 decodes and
honours the hold, N+2 records it).
Pinned by
`tests/attempt/lifecycle.rs::should_hold_an_unsent_delete_across_the_adoption_when_the_cleanup_is_held_first`,
`should_issue_no_delete_while_the_cleanup_is_held_when_an_adopted_delete_was_read_not_applied`,
`should_hold_only_a_deleting_cleanup_when_a_hold_is_asked_elsewhere`,
`should_refuse_a_hold_or_release_when_the_actor_is_not_startup`,
`should_keep_the_cleanup_held_when_a_held_attempt_is_quarantined_and_resolved`;
`crates/mayfly-control/tests/store/recovery.rs::should_suspend_the_cleanup_when_a_deleting_vm_runs_a_busy_runner`,
`should_resume_a_held_cleanup_when_github_reports_the_runner_offline`,
`should_keep_the_cleanup_held_when_github_cannot_be_read`,
`should_hold_the_cleanup_best_effort_on_a_later_pass_when_the_runner_shows_active_after_an_adoption`;
`tests/store/link_sink.rs::should_hold_the_pending_delete_when_the_attempt_s_cleanup_is_held`,
`should_send_no_delete_until_the_hold_is_released_when_a_held_attempt_is_adopted`; conformance
`should_catch_a_forgotten_hold_at_the_hold_when_a_held_cleanup_trace_is_replayed`,
`should_catch_a_saga_that_ignores_the_hold_when_a_held_delete_is_read_not_applied`. Limitation:
the daemon passes recovery no GitHub view yet (GH-04, CP-05), and `unreachable` at recovery reads
a deleting attempt `Adopt(Continue)` (plan §10's table), so the hold is reached in the daemon only
once a view is passed; no daemon-level test is possible before then.

#### CP-05 Registration manager and reaper
Cites: dm §6.5, P9–P14; ADRs 0029, 0038. Mint JIT through the scale-set client once per
registration, record issued/unknown, deregister-before-stop with the 422 race, the online
confirmation after delivery, the reaper (run start, long outage, daily, `doctor`; ≤ 1 listing/hour;
only journaled ids; unrecognised reported). After an unknown issue, record `RecordAbsent` only
after a second listing by name past a grace period (GitHub's listing may lag a lost mint; KER-09).
Accept: F06, F07, F32 component tests; only journaled ids deleted; unrecognised reported; no
name-pattern deletion (`NameGuessingRegistry` fails the contract).
Note (DEC-06F, ADR 0076): P11 serves the quarantine stop too. It reads an attempt's
`StopDeregistrationRequested` as a retirement key (`registration::retirement_step`, the model's
`requestQuarantineStop`) and answers it with `RequestDeregistration{Retirement}`, then
`ConfirmRetirement` or `WithdrawRetirement` on the attempt, which inside quarantine records
`StopDeregistrationConfirmed` or `StopDeregistrationRefusedBusy`. Without it a quarantined VM
whose runner may be registered is never stopped. A quarantine during a pending retirement
re-keys it: the newer event is the key, and a busy answer to the older request does not withdraw
the stop (`quarantineDuringPendingRetirementBusyTest`). Accept adds: a component test in which a
quarantined VM's idle runner is deregistered and the VM then stopped, and one in which a busy
answer keeps it running.

Note (GH-03): `RunnerRegistry` reads by id and lists by exact name only; the reaper's listing of
every runner of the scale set (to report unrecognised ones) needs a list call this port does not
have yet (`GET {svc}/_apis/distributedtask/pools/0/agents` without `agentName`, spec §2): add it
here with its contract case. `RunnerInfo::online` is the runner's `status`, apart from `busy`
(client-assumed shape); `FakeScaleSetApi::set_runner_online` scripts it.

Note (GH-00R): a removal answering 204 means the runner is gone, not that mayfly removed it
(GitHub's 2022 design record: 204 also for an absent runner), so the outcome is recorded as
gone; busy is told by `typeName` (400 or 409). Ghost runners (spec §6.3): a runner whose own job
acquire failed is deregistered by GitHub while its process keeps listening, so a registered VM
whose runner id reads 404 is retired by mayfly's observation and the attempt's deadline, never
by waiting for the guest to exit.

Note (CP-05, as built; scope option A, coordinator 2026-11-13): `mayfly_control::registration`.
`RegistrationManager` is a durable consumer of the `attempt-*` and `registration-*` streams and
a level-triggered `pass`; for one attempt it reads both streams and takes the next step of a
pure decision table (`manager::next`, unit-tested): the mint once (`RequestRegistration` under
the VM name, `generate_jit_config`, then `RecordIssued`, or `RecordAbsent` for a definite
refusal, or `RecordIssueUnknown`, a taken name included), the config into the single-take
`JitBroker` (bound to attempt and epoch; restart empties it) and only its handle to the attempt
(`RecordJitHandle`); a `Requested` that no mint of this process answers is an unknown issue; P13
presumes leaked an orphaned handle, a launch of unknown outcome, a config that reached no handle
(F32) and a runner not seen online within `online_deadline` (2 min), removes it by its id and
retires the attempt; P11 (the retirement's or the quarantine stop's latest event as the key)
through `retirement_step`; P10 in the pass: found by exact name, or absent only on a second
empty listing `listing_grace` (10 min) after the first, model first (`formal/registration.qnt`:
`listed`, `graceElapses`, `absentOnlyWhenNoRunner`, the negative control
`absentOnOneListingViolatesTest`). P14 is `RegistrationManager::sweep`: at most one listing of
every runner per `listing_interval` (1 h); a journaled id whose attempt's VM is gone is removed
(`NotLive`), an unjournaled runner of our name shape reported at WARN
(`unrecognised_runner_reported`) and in the sweep's report, never removed. `RunnerRegistry`
gains `list_runners` (contract RR-05 on the fake, the adapter over fake-github in both flows
and the synthetic `rr-05.json`; `StaleListingRegistry` fails it, and `NameGuessingRegistry` now fails it beside RR-02). The testkit fake gains
`lose_next_jit_answer`, listings that lag a lost mint (`catch_up_listings`), `add_runner`,
`runner` and `runner_listings`. Component tests in `crates/mayfly-control/tests/store/registration.rs`
(F06, F07, F32, the online confirmation, P11's busy race, DEC-06F's quarantine stop, the sweep).
Review fixes (2026-11-13): steps of one attempt never overlap (a second answers `stepping`, so
no step decides on a stale `Requested`); a busy answer to a leaked runner's removal holds the
next request back for `busy_retry` (5 min) unless the journal shows the job over, so a long job
is not a hot loop; a listed runner that does not decode is drift; the broker forgets a settled
registration's handle; `listing_grace` is never below ten minutes (`MIN_LISTING_GRACE`); the
model's `reaperRestarts` resets the reaper's memory.
Left to new cards: P9's grant (CP-09), the config's frame on the link (LNK-02), the daemon's
wiring (RT-07); P12 to GH-04 (its note).
#### CP-06 Breaker, quarantine and Unknown-escalation policies
Cites: dm P15, P16, P19; ADR 0025. Breaker counting and trips per (pool, digest); quarantine opening
(ERROR, metric, status), escalation levels T_q1/T_q2 that never act on the VM, no timer and no cap
deleting anything (I28); `Unknown` re-observation at T_u1/T_u2 and the provider-limitation report.
There is no operator assertion.
Note (DEC-05, ADR 0066): a `vm_vanished_externally` case opens like any other (ERROR, metric,
status) and says it is a desync to report; nothing resolves it but an operator.
Note (DEC-07, ADR 0066 amended): no `vm_vanished_externally` case opens any more; P15 counts
`VmVanished` as a pool failure (`CountAttemptFailure` with the attempt's digest, under the stage
of the phase it vanished in; CP-06 fixes that mapping), so repeated vanishes open the breaker,
and the desync logs at ERROR (a defect to report). Accept adds: a component test where two vanishes in the window trip
the breaker.
Accept: F36, F46, F47 component tests on the fake clock; mutant 26 (delete on a timer) and 27
(resolve without observation) caught.
Note (GH-12; owner, 2026-12-22): **P15 also counts a runner that exited unbound**, once P12's grace
is over and its probe did not say busy, and this card is done before HW-03's cutover. No new event
or reason is needed; the journal tells it apart from the other `vm_stopped` ends. On
`AttemptRetired{vm_stopped}`, count it when both hold:
(a) in the attempt's stream a `RunnerExited` comes before its last `RetirementRequested`. A VM seen stopped retires with no exit recorded, and
recovery requests its `vm_stopped` before any exit (it never retires a finished attempt). The folded
state is not enough: `runner_exited` is also set by an exit read while recovery's request waits
(pinned by `mayfly-control-domain`'s
`tests/attempt/lifecycle.rs::should_record_the_exit_before_the_retirement_only_when_an_unbound_exit_retires_as_vm_stopped`);
(b) the registration's stream has no `RegistrationConsumed` (`request_id` is none): it is settled by then, so
no later fact changes the answer.
G and the probe need no check: a busy probe requests nothing and a busy removal withdraws the
request, so the event itself says that both passed (the one retirement before G is of an exited
runner whose registration was settled already, where no later fact could be accepted). `RunnerExited` gives the exit code for the
report. `CountAttemptFailure` needs a stage and `Stage` has none for a runner: use `activate`, whose
directive launches it, or decide otherwise here. A job whose `JobStarted` and `JobCompleted` were
both lost looks the same and is counted.
Accept adds: component tests where N unbound exits in the window trip the breaker, and where a short
job read within G, a drain's retirement of an exited runner and a VM seen stopped do not count.
Note (KER-10F): `QuarantineCase` trusts its inputs at three points the policies must check. (1) A
case is addressed as `quarantine-<attempt_id>` from the command's own `attempt_id` (the aggregate
refuses another attempt once a case exists, not a wrong stream). (2) `released_observed_absent`
names an observation id; before resolving, the policy loads that stored observation and checks
that it is a complete inventory (never `InventoryIncomplete`, I25), taken after the case's
`opened_at`, that does not list this attempt's VM; otherwise it refuses. (3) A
`delete_with_proof` resolution records the case's instance id (`QuarantineCaseResolved` v2); the
`DeleteVm` issued for it must carry exactly that id as its proof, and a resolution of v1 (no id)
falls back to the attempt's recorded one. Accept adds: a component test of each refusal (an
incomplete inventory, one older than the case, one that lists the VM) and one in which the
`DeleteVm` proof equals the resolved instance id.
Note (RT-03, deferred here): `mayfly quarantine list|inspect|resolve` lands with this task, since
nothing opens a `QuarantineCase` before it and `resolve` must pass the checks above. Add each as a
request of the operator socket's wire (`mayfly_composition::operator::wire::Request`, API 1: a
new command an older daemon answers `unknown_command`), served in
`mayfly-composition/src/operator/server.rs` under the peer's `Actor::Operator` (the only place
one is built, `ARCH-operator-actor`), with a `--json` golden in
`crates/mayfly-cli/tests/fixtures/json/` and the `vm_vanished_externally`/desync wording of
DEC-05/DEC-07.
Split at implementation, each part sound by itself: **CP-06a** the breaker, **CP-06b** quarantine
and `Unknown`, **CP-06c** the operator's commands.
As built (CP-06a): the durable consumer `breaker_policy` (`mayfly_control::breaker`) counts an
attempt's **first** pool failure and nothing after it, so an attempt whose stage failed and whose
VM then vanishes is one failure, an operator's reset in between or not
(`tests/store/breaker.rs::should_count_once_when_a_failure_is_delivered_again_after_a_reset`). What
is a failure is the pure `mayfly_control_domain::pool::first_failure`, by rules (a) and (b) above,
which still hold after CP-12, RT-05b and LNK-01. The stage is that of the phase the attempt failed
in; one that vanished while it retired takes the last stage it entered, and an unbound exit
`activate`. A failure counts at its journaled instant, not its delivery's, and the window ends at
the newest failure the pool knows, since streams are not delivered in time order: a failure more
than a window older than one already counted records nothing. The policy runs in safe mode, where
it can only close admission. A breaker closes only by `mayfly pool reset-breaker` (I27).
Decided (owner, 2026-12-23), and built in CP-06a:
1. a host that turned an attempt down (short of memory, disk or VM slots, or in safe mode) does
   not count;
2. a runner launch that was tried and failed counts; a launch the host declined to try does not;
3. a failure already more than the breaker window (30 min by default) old when the breaker reads
   it does not count. Accepted cost: failures from just before a long stop may be missed;
4. a VM that disappears while quarantined does not count. One that disappears during normal work
   still does;
5. an attempt whose launch outcome stayed unknown and on which no job ever ran counts once, treated
   like a runner that exits without ever getting a job: a launcher that breaks after it took its
   config would otherwise be tried for ever. The launch stays recorded as unknown. Accepted cost:
   a launch that was cut off or timed out counts too.

Chosen by the implementation, not by the owner: a `stale_epoch` refusal is treated like rule 1
(the host declined, nothing was tried); an attempt whose budget was spent on a mix counts only if
its final failure counts (the model showed no better rule); a failure exactly one window old still
counts. Rule 5 is read at `AttemptRetired{jit_presumed_leaked}` after a `RunnerLaunchUnknown`, once the
runner is removed at GitHub, so what the registration knows of a job is final: with a job known the
attempt does not count, and a job read after the removal is refused `terminal`, its result not
recorded, and changes neither the count nor a trip
(`tests/store/breaker.rs::should_refuse_a_late_job_when_the_unknown_launch_was_counted`). As for an
unbound exit, one that a drain or another request retired first, or whose VM was seen stopped, does
not count (beside a launch with no answer at all a stopped VM retires nothing, so that one still
counts), nor does a launch that was answered and whose handle a restart orphaned. A sent launch that a restart or its deadline left with no answer at all (`DirectiveOutcomeUnknown`) counts the same
way, once GitHub removed its runner and the attempt retired (CP-17; before that it could not retire).
Pinned by `mayfly-control-domain`'s `tests/attempt/failures.rs` (rules 1, 2, 4, 5) and
`tests/pool/rules.rs::should_count_a_failure_only_when_it_is_read_within_a_window` (rule 3), and
over the store by `tests/store/breaker.rs`; rule 5 also through the built daemon, by
`mayfly-composition`'s
`tests/daemon.rs::should_stop_starting_attempts_when_every_launcher_breaks_after_taking_its_config`.
Rule 3 compares two wall-clock times, the failure's and that of its first reading. A clock that
jumped forward between them can make a fresh failure read as old, which is missed; one that went
back gives it age zero, which counts. The first answer is kept by the command's receipt: a
redelivery neither counts again nor changes it, wherever the clock went
(`tests/store/breaker.rs::should_keep_the_first_answer_when_the_clock_moves_before_a_redelivery`).
A failure counted while the clock was ahead stays the newest known, so later ones a window behind
it count nothing until the clock passes it or an operator resets the breaker.
The reading may also come late in one run. A first catch-up that takes longer than the window, over
a long journal, reads its last streams too late, and the failures among them are missed. A killed
run leaves its delivery lease on the stream it was handling, which ends after 30 s, and retries back
off up to a minute: only a window set near its minimum of a minute could miss a failure for those. A
stop, or a run that ends for a reconnect, leaves no lease: the event in hand is finished and its
stream released (`mayfly-composition`'s
`src/consume.rs::should_leave_no_lease_when_cancelled_during_a_catch_up`), unless it takes more than
5 s.
Limits: a job whose `JobStarted` and `JobCompleted` were both lost counts as an unbound exit; an
attempt already on its way when the breaker trips still runs its course; once an operator resolves a
quarantine with a delete, a vanish counts again. The table of every refusal reason and what follows from
it is `crates/mayfly-control/tests/fixtures/refusals.txt` (CP-18); a directive that expired before it
started, and a launch whose config a restart took, do not count (CP-23).
As built (CP-06b): the durable consumer `quarantine_policy` (`mayfly_control::quarantine`) holds
the lease and opens the case; the loop `mayfly_composition::attention` escalates (4 h, 24 h:
OD9's recommendation, which the owner's decision does not restate) and asks for a listing while an
outcome is unknown (at 2, 4, 8 and 16 minutes, then every 15), one ask per pass whatever the number
of effects, and reports an effect as a provider limitation from 15 minutes on (both the
implementer's proposal, for the owner to confirm). Neither touches a VM or an outcome. It runs in safe mode too. ERROR events:
`attempt_quarantined`, `vm_vanished_outside_mayfly`, `quarantine_case_escalated`,
`provider_cannot_answer`; metrics `mayfly_quarantine_cases{level}` and
`mayfly_provider_limited_effects`; `status` lists both. Of KER-10F's points: (1) the case is
addressed by the attempt; (2) the listing a release rests on is held in memory by the run that
asked for it (`mayfly_control::inventories`), not loaded from the journal, which stores of an
inventory only what each attempt draws from it. After a restart a release is refused until a new
listing is in, so this fails closed. It must be **asked for** after the case opened, since a
listing may be older than its arrival; (3) the delete is refused unless the attempt's recorded id,
which the `DeleteVm` carries, is the case's. The data plane now answers a `ReportInventory` that
arrives during a listing with the next one
(`mayfly-data`'s `tests/executor/main.rs::should_answer_with_a_later_listing_when_asked_during_one`).
Limits: placements of unknown outcome are counted in `status`, not watched here; `provider_cannot_answer`
is logged once per effect and run, so a link that keeps dropping, each time a new run, repeats it; a data
plane older than this answers an ask with the listing it is already running, which may be older than the
ask, and this control plane cannot tell; a case whose VM an observation ended stops escalating and stays open until an operator
releases it; a wall clock set back between an ask and an opening can make the age check wrong, and
the VM must still be missing from the listing.
As built (CP-06d): a trip stops new VMs at once. The terms policy tells the host of a trip on its
next pass, up to its floor of a second later, and until then the reconciler kept reserving under
the open terms the host held: a job whose attempts fail fast got one or more VMs after the trip.
The pass now reads the breaker of the pool's pin from the pool itself, as it read a pause already,
and a reservation or a grant was saved with a read of the pool's stream before, so none commits
once the trip has. A trip closes sooner by that second; opening after a reset still waits for the
terms. An attempt reserved before the trip runs its course. One not started yet is released after
the start grace, unless a pass that read the pool before the trip starts it just after: a start is
not conditioned on the pool's stream. Model first: `formal/scheduling.qnt`'s `reserve` and `grant`, and
I27 without the terms the host holds. Pinned by `mayfly-control`'s
`tests/store/reconciler.rs::should_reserve_nothing_when_the_breaker_tripped_before_the_terms_pass`
and `should_reserve_nothing_when_the_breaker_trips_between_the_read_and_the_reservation`.
As built (CP-06c): `mayfly quarantine list [--json]`, `inspect <attempt> [--json]` (which records who
looked at an open case) and `resolve <attempt> --delete|--release|--keep`, named by the attempt, as
the case is. A release that no listing proves yet asks for one and says to try again
(`mayfly-composition`'s `tests/operator.rs::should_release_only_when_an_asked_for_listing_proves_the_vm_absent`);
a kept VM stays listed and may be resolved again. A refusal of a resolved case names the recorded
disposition, and a delete that a crash cut off between the case and the attempt waits for the operator in
`status` and `doctor` until it is asked for again (`tests/operator.rs::should_name_the_recorded_resolution_when_a_resolved_case_is_resolved_again`);
`inspect` shows the attempt's present reason next to the one its case opened with. No option asserts that a VM is gone. `doctor`
gains the checks `quarantine` and `provider`. `tests/daemon.rs`
(`should_keep_the_stopped_vm_until_an_operator_resolves_when_an_attempt_was_quarantined`) drives a
quarantine and its delete through the built daemon.

#### CP-07 Image placement manager
Cites: dm P17, P18; ADRs 0030, 0039. Pin → placement on every host serving the pool; the pool is
admissible on a host only once its base is materialised; prepared attempts on an old digest
retired; unreferenced digests evicted; `WithdrawImage` refused while pinned; runner-version expiry
trips the breaker.
Accept: component tests on fakes; withdraw refused while pinned; never a clone from an OCI
reference; a pool's `vm_resources` disk becomes its placed base's measured disk (the image's
manifest, ADR 0052's amendment of 2026-11-12) when `clone_disk_gib` is not configured. Until
CP-07, such a pool is planned with 0 disk and the data plane's gate (I33) refuses what does not
fit: the backstop, pinned by RT-06's ledger tests.
Note (KER-11 review): the placement stream is keyed by the host and the digest's first twelve hex
digits, so the manager passes the full digest it read (`PlacementState::digest`) as its proof:
`RequestPlacement` with another digest of the same prefix is refused `placement_differs`
(`tests/placement/rules.rs::should_refuse_another_digest_when_it_shares_the_twelve_digit_prefix`).
`RequestPlacement` while the placement is under way or `Materialised` records nothing, whatever its
runner version: a runner refresh is `RequestRefresh`, never a second request.
Size: LARGE (production code in four crates, a durable consumer, the inbox, a model change).
Note (CP-07, scope): `mayflyd` admits a pool on its host only once three tasks have landed: CP-07
(the pin placed, the base materialised, `Placements` filled), CP-08 (P4: the pool's terms applied
on the host; without them `Host` refuses every reservation) and OPS-02 (an image registered,
verified and pinned from the pool's manifest; nothing in `mayflyd` pins one before it).
Note (CP-07, as built): model first, `formal/scheduling.qnt` gains each pool's pin and the bases
materialised on the host (`placedOn`, `materialise`, `repin`, `evict`), the invariant
`leasesKeepTheirBase` and two negative controls (`startWithoutPlacementViolatesTest`,
`evictWhileReferencedViolatesTest`). An attempt takes the pool's pin when it starts (P2), not at
its reservation, and starts only while that pin's base is materialised on its host: the start is
saved with a read of the placement stream (`start::Started::NotPlaced`, which means "wait for a
placement kick", never a release or a hot retry;
`tests/store/start.rs::should_start_nothing_when_the_pin_is_not_materialised_on_the_host`,
`should_refuse_the_start_at_commit_when_the_placement_moves_after_the_read`; the model's
`repinBetweenReserveAndStartTest`). An eviction is saved with a read of the host stream and of
every pool stream at the revisions its pass read, and a lease whose attempt the pass did not see
counts as referencing every base on its host (fail closed), so the reference check holds at the
commit (`tests/store/placement.rs::should_refuse_the_eviction_when_a_lease_is_reserved_between_the_read_and_the_save`,
`should_keep_every_base_on_a_host_when_a_lease_there_has_no_attempt_yet`; the model's `evict`
says why one atomic step is faithful). In safe mode the manager records only timeouts
(`should_record_only_timeouts_when_the_manager_is_in_safe_mode`). The admission check is the reconciler's, not `Host`'s (decided
2026-11-12, `Host` unchanged): `reconcile::HostView::placed` from the new `placements` projection; a pool whose pin
is not materialised on a host is carved nothing, told nothing beyond its live runners and reserved
nothing there (`tests/reconcile.rs::should_reserve_nothing_on_a_host_when_the_pin_is_not_placed_there`).
The pure pass is `placement::policy::plan` (request per host, the due directive, timeouts, eviction
of an unpinned base no live lease references, P18's trip); the driver is
`mayfly_control::placement::PlacementManager`, the relay the new `placement_relay` consumer
(`delivery::PlacementRelay`, held in safe mode), and the inbox records the answers on the placement
stream through the manager's `PlacementIndex`; a complete inventory resolves an `Unknown`
materialisation or eviction by the base's absence only (a listed base proves nothing, ADR 0025),
and an `Unknown` pull only by its late answer. **Limitation (recorded at the review, 2026-11-12):**
nothing on the link proves that a pull or a materialisation *completed*: the inventory lists a
base's VM but not that it is `Ready`, and no observation carries the data plane's image listing.
A placement whose pull or materialisation became `Unknown` (its answer lost, for instance over a
restart) therefore stays `Unknown`, and its pool not admissible on that host, until a late answer
arrives; no new directive is issued while it is unknown (P7), and no operator asserts its outcome
(ADR 0025). The fix is DP-08: a protocol minor carrying the data plane's image listing (pulled
images verified against their digests, `Ready` bases of the owned-base registry), from which the
inbox resolves it. (DP-08 built the listing and the resolution of an `Unknown` outcome; since the
owner's decision B of 2026-12-21, a directive sent before a restart becomes `Unknown` at the new
run and is settled from that run's first listing, DP-08's restart note.) A failed placement is not requested again (P17's
failure path); the operator path is OPS-06's `mayfly image refresh <pool>`, which requests the
pool's placements again, a failed one included (planned there), or a new pin. P18: `Pool`'s new `TripBreaker{digest, reason, at}` (`PoolBreakerTripped` v2 with
an optional `reason`; v1 upcast to `None`); the manager trips under a command id derived from
the pool, the digest and the expiry's instant, so an operator's reset is final for that expiry
(`should_leave_the_breaker_reset_when_an_operator_resets_it_after_the_expiry`). `withdraw_image` is refused while a pool pins the
image: the pools are listed on every try, and the withdrawal saved with a read of every pool
stream (`should_refuse_a_withdrawal_when_a_pin_commits_between_the_check_and_the_save`). `mayflyd` runs the manager and the relay, and
replaces `Placements` with this host's materialised bases after every pass. The measured disk
(owner, 2026-11-12, F3): protocol 1.4 adds `ImageMaterialised`'s optional `disk_bytes` (the data
plane answers a materialisation with the base's disk from its store's listing, measured from the
manifest), the journal's `ImageMaterialised` v2 records it (v1 upcast to `None`), the
`placements` row carries it, and `reconcile::vm_on` plans a pool whose disk is not configured at
its placed base's disk on that host
(`tests/reconcile.rs::should_cap_reservations_by_the_hosts_disk_when_the_placed_base_is_measured`,
`tests/store/placement.rs::should_cap_reservations_by_the_hosts_disk_when_the_placed_base_reports_its_disk`);
an answer without it (a 1.3 data plane) reads as unknown, and the clone is planned with 0 disk, the
data plane's gate (I33) refusing what does not fit
(`tests/store/placement.rs::should_plan_no_disk_when_the_materialised_answer_carries_none`). The
model's disk accounting needs no change for F3: it already plans every VM at a disk of its own
(`VM_DISK`), which the Rust plan now matches where it planned 0 before; the data plane reports the
base's disk from its listing (`mayfly-data`'s
`tests/executor/effects.rs::should_answer_the_bases_measured_disk_when_a_materialisation_is_applied`,
`should_answer_no_disk_when_the_listing_fails_after_a_materialisation`). The link matrix
gains `welcome_e6_v1.5` as the unspoken minor.

#### DP-08 Image listing on the link: resolve `Unknown` placements after a restart
Cites: dm P7, P17, §6.7; plan §3.2; ADRs 0025, 0039, 0087. Near the front of the queue: a terminal
Ctrl-C during a pull (RT-05a) leaves its outcome `Unknown` routinely, and until this lands such a
placement stays `Unknown` and its pool not admissible on that host (CP-07's limitation). A protocol
minor carries the data plane's image listing (the pulled images, each verified against its
digest, and the `Ready` bases of the owned-base registry, ADR 0087) in an observation, sent with
or beside the inventory; an older session gets none. The inbox resolves an `Unknown` pull from it
(the image listed: `RecordPulled`; a complete listing without it: `RecordNotApplied`) and an
`Unknown` materialisation (the base listed `Ready`: `RecordMaterialised`, with its disk; absent:
`RecordNotApplied`), never issuing a new directive while the outcome is unknown (P7) and never
asserting one (ADR 0025). Model first: the image store model (`formal/image_store.qnt`) or the
scheduling model's placement, whichever the resolution's safety rests on, with a negative control
(a listing read as completion before `Ready`).
Accept: over fake-tart, `mayflyd` restarted mid-pull resolves the placement from the listing
without a new directive, and the pool becomes admissible once the base is `Ready`; a listed base
that is not `Ready` resolves nothing; a 1.4 session is written without the listing.
Amended (owner decision, 2026-12-21): the restart part of the Accept reads: over fake-tart, a pull
interrupted by a `mayflyd` restart is settled at the new run as not applied and placed again, and
the pool becomes admissible once the base is `Ready`
(`tests/daemon.rs::placement::should_settle_a_pull_sent_before_a_kill_at_the_restart_and_place_the_base_when_the_listing_omits_it`);
a pull that completed but whose answer was lost is settled from the listing with no new directive,
pinned at component level
(`mayfly-control`'s `tests/store/placement/restart.rs::should_resolve_a_pull_sent_before_the_restart_from_the_recovery_listing_when_its_image_is_listed`).
A half-finished pull is never listed (the data plane lists an image only once its pull returned and
was verified into its registry, ADR 0087), so "without a new directive" cannot hold for it; no
daemon-level fault seam is needed now.
Note (CP-08): the `mayflyd` part of this Accept needs a registry `mayflyd` can pull from, which
VER-09 builds; until then nothing serves `mayflyd` an image.
Note (VER-09): built: `mayfly-fake-registry` (ver §7.5); VER-09's note says how a test starts one,
seeds fake-tart with the same image and has `mayflyd` trust it (`tests/daemon.rs`, `mod placement`).
Note (DP-08, intake, 2026-11-13): a runtime prerequisite is missing. After a restart (or any
session that ends), a placement directive sent in the previous run stays in flight until its
deadline (two hours for a pull, one for a materialisation, `PlacementTimeouts::default()`): the
relay never sends a sent directive again, a data plane answers only in the session it ran in, and
nothing at a new run makes the directive's outcome `Unknown`. The resolution below applies only to
`Unknown`, so the `mayflyd` restart part of the Accept cannot resolve in bounded time. The way a
directive of an earlier run becomes resolvable changes how I10 is read, so it is the owner's
(options put: resolve from a newer session's listing; record the outcome unknown at the new run
because no answer can come; configurable timeouts; or move the restart test to a follow-up). Pending
that decision, the parts every option shares are built.
Note (DP-08, as built): model first, `formal/image_store.qnt` gains the control plane's view of
the base's `MaterialiseImage` (in flight, unknown, materialised, not applied), the listing the data
plane sends (the base only while Ready and proven, any VM under the name) and the inbox's
resolution, with invariants `materialisedOnlyFromReady` and `noDirectiveWhileUnknown` and negative
controls `listingBeforeReadyIsFlaggedTest` (a listing that shows a base being built as a base) and
`issueWhileUnknownIsFlaggedTest`. Protocol 1.5 (`IMAGE_LISTING`): `Inventory`'s optional
`image_store: {images, bases: [{base_name, disk_bytes?}]}`, written out below 1.5
(`ObservationKind::written_in`;
`observation.rs::should_leave_the_image_listing_out_when_the_session_is_older_than_image_listing`);
the link matrix speaks 1.5 and keeps `welcome_e6_v1.6` unspoken. The data plane puts its store's
listing beside the inventory of a clean observer pass, none when the store could not be listed
(`mayfly-data`'s
`tests/executor/effects.rs::should_send_the_image_listing_beside_the_inventory_when_a_pass_is_clean`,
`should_send_no_image_listing_when_the_store_cannot_be_listed`). The inbox resolves an `Unknown`
pull from it (`RecordPulled` when listed, `RecordNotApplied` when a listing omits it) and an
`Unknown` materialisation (`RecordMaterialised` with the base's disk when the base is listed
`Ready`, matched by name and image digest, by a listing of a later run epoch than the directive's
send; `RecordNotApplied` only when neither the listing nor the inventory shows the base; a VM that
is not a listed `Ready` base resolves nothing), issuing nothing meanwhile (`mayfly-control`'s
`tests/store/placement.rs::should_resolve_an_unknown_pull_from_the_listing_when_its_image_is_listed`,
`should_resolve_an_unknown_pull_as_not_applied_when_a_listing_omits_its_image`,
`should_resolve_an_unknown_materialisation_when_the_listing_shows_its_base_ready`,
`should_fail_the_placement_when_the_listed_base_is_quarantined` (since CP-26, which ends such a one),
`should_resolve_nothing_when_the_listing_is_of_the_sends_own_epoch`,
`should_resolve_nothing_from_a_listing_when_the_directive_is_in_flight`). One seam takes the
owner's decision: `inbox::resolvable`, today `Unknown` only.
**Ordering (found at the review, 2026-11-13):** the link gives no order to observations (plan
§3.2: no sequence number on a frame, and observation ids are random in production), so a listing
can be read long after it was taken. A stale listing showing a base `Ready`, read after that base
was evicted and a new materialisation of the same name went `Unknown`, would record a
materialisation that never happened, admitting the pool on a host without its base. So
`PlacementDirectiveSent` v2 records the run epoch the frame was stamped with
(`Pending::sent_epoch`; v1 upcast to `None`, which no listing resolves positively), and a
materialisation or a pull is read as completed only from a listing of a later epoch, which comes
after both the effect and any removal: the session that sent the directive ended, and every
registry write it could make ended with it (a child that survives a killed data plane cannot write
the registry's Ready or a verified image; it may still be running as a Tart process, which the
restart note's residual names), and an eviction that removed an earlier base was resolved
before this directive was issued (no directive is issued while one is pending). Pulls take the same
rule because a listed image can go too: a later pull's failed check deletes the cache entry Tart
linked it to, which may be another verified digest's, and a change outside mayfly can alter an
entry. The cost: an `Unknown` pull or materialisation whose effect completed inside its own session
is resolved only by its late answer or by a later session's listing. The model has the evict and re-materialise cycle,
sessions, `materialisedOnlyFromReady` over observations made after the issue, and the negative
control `staleListingIsFlaggedTest`.
**Residual (recorded 2026-11-13):** a listing taken before a directive ran and read after its
outcome became `Unknown` can still record `RecordNotApplied` for a directive that did apply. It
costs one more directive, which the image store makes a no-op: a pull of a verified, unchanged image
returns before any registry fetch
(`mayfly-adapter-tart`'s `tests/tart/images.rs::should_fetch_nothing_when_the_image_is_already_pulled_and_unchanged`),
and the materialisation of a `Ready` base from the same digest and runner is done. The
inventory-based resolution of CP-07 carries the same window; the model reaches it and claims no
exactness for a not-applied outcome.
Note (DP-08, owner decision B, 2026-12-21): of the intake note's options the owner chose to
record the outcome unknown at the new run, because no answer can come: when a run starts, each
placement directive an older run *sent* that is still in flight becomes `Unknown`, as CP-04D made
an attempt's in-flight action `Unknown` at adoption. Only a directive recorded sent qualifies: one
issued but not yet sent stays in flight and the relay sends it under the new epoch. The `Unknown`
is then settled by the listing resolution above from the new run's first image listing, of a later
epoch than the send; an observation, never a command, settles it (I10, ADR 0025; ADR 0025's
amendment of 2026-12-21 records the decision).
Note (DP-08, restart, as built): model first, `formal/image_store.qnt`'s link records whether the
directive was sent and in which run (`issueHeld`, `send`), `newSession` becomes `newRun`, which
makes a sent, in-flight directive `Unknown`; the new invariant `noSentDirectiveOutlivesItsRun`
joins `allInvariants` beside `materialisedOnlyFromReady` and `noDirectiveWhileUnknown`; scenarios
`sentAtRestartListedResolvesTest`, `sentAtRestartAbsentNotAppliedTest`,
`heldAtRestartSentUnderNewRunTest`, `sentAtRestartNotReadyResolvesNothingTest`, the negative
control `restartKeepingInFlightIsFlaggedTest` (a restart that keeps a sent directive in flight),
the scope scenario `safeRunKeepsSentInFlightTest` (`newSafeRun`: the invariant holds in trusted
runs, as the Rust records the `Unknown` only in a trusted pass),
and three regression traces (`image_store-sentAtRestart*`, `image_store-heldAtRestartSentUnderNewRun`).
The image store has no conformance driver (the driven models are the lifecycle's), so the traces
are decoded and checked, not replayed against the Rust code. No event is added: `decide` accepts
`RecordOutcomeUnknown` before the deadline once the send's recorded epoch is older than the
command's run epoch (`mayfly-control-domain`'s
`tests/placement/rules.rs::should_make_a_sent_directive_unknown_when_a_later_run_records_it`,
`should_refuse_an_unknown_outcome_at_a_later_run_when_the_directive_was_held`; determinism cases
`pull_unknown_at_a_later_run`, `materialise_unknown_at_a_later_run`,
`held_not_unknown_at_a_later_run`). Two exceptions keep the deadline rule: a v1 send (no recorded
epoch; `should_wait_for_the_deadline_at_a_later_run_when_the_send_recorded_no_epoch`, which folds
the committed v1 golden), and a run in safe mode, whose `Startup::recover` returns before its
pass and records nothing. Recovery
(`Startup::pass`) records it under `Actor::Startup` before the recovery inventory goes through the
inbox, which settles it from that inventory's listing at once; `Startup::open` fills the placement
index from the `placements` projection, and `mayflyd` hands the same index to the session's
manager (`mayfly-control`'s `tests/store/placement/restart.rs`:
`should_resolve_a_pull_sent_before_the_restart_from_the_recovery_listing_when_its_image_is_listed`,
`should_resolve_a_pull_sent_before_the_restart_as_not_applied_when_the_recovery_listing_omits_it`,
`should_resolve_a_materialisation_sent_before_the_restart_when_the_recovery_listing_shows_its_base_ready`,
`should_resolve_a_materialisation_sent_before_the_restart_as_not_applied_when_its_base_is_absent`,
`should_keep_a_pull_sent_before_the_restart_unknown_and_counted_when_the_recovery_inventory_has_no_listing`,
`should_send_a_held_pull_under_the_new_epoch_when_the_first_run_never_sent_it`,
`should_record_the_unknown_once_and_resolve_it_at_a_later_restart_when_the_first_restart_had_no_listing`:
two passes in one run and a second restart record the `Unknown` once). `mayfly status`
counts a host's `Unknown` placements (`hosts[].unknown_placements`, an added field, `0` from an
older daemon;
`operator/status.rs::should_count_a_hosts_placements_of_unknown_outcome_when_hosts_are_mapped`,
`operator/wire.rs::should_read_no_unknown_placements_when_an_older_daemon_omits_the_field`).
Over fake-tart, `mayflyd` killed mid-pull settles the pull at the restart, not at its deadline, and
the pool is admitted once the base is `Ready`
(`tests/daemon.rs::placement::should_settle_a_pull_sent_before_a_kill_at_the_restart_and_place_the_base_when_the_listing_omits_it`).
**Residual (review, 2026-12-21; the owner chose on 2026-12-21 to land with it documented, behaviour unchanged):**
a `tart pull` or `tart clone` started by a killed `mayflyd` keeps running: SIGKILL does not reach
its children, which run in process groups of their own, and nothing reaps them. The run that ended
writes the image store's registry no more, but the Tart process may still be working. Since decision
B the new run makes its directive `Unknown` at once; the listing omits a half-done pull, so
`RecordNotApplied` follows and the pull issued again can overlap the orphan, a window that opened
only at the deadline before. Worst case: the orphaned pull and the new pull run at once; if Tart
does not serialise two pulls of one reference, both of the new pull's verifications (`PULL_TRIES`
= 2, `mayfly-adapter-tart`'s `images.rs` `pull`) can fail and answer `Definite`, so the placement
becomes `Failed`, which P17 does not request again until a new pin or OPS-06's `mayfly image
refresh`. An availability risk, not a safety one: nothing unverified is listed and ownership is
untouched. A materialisation is mostly unchanged by B: an orphaned clone is quarantined as
`clone_unproven`, as before. Follow-ups, proposed tasks (owner, 2026-12-21; not built, no id
reserved yet): (1) during HW-01, observe two concurrent `tart pull`s of one reference on real Tart
(does Tart serialise them, and what do the verifications see); (2) in `mayfly-adapter-tart`, a
cross-run single flight per digest, and per base, through a `flock` handed to the Tart child as its
stdin, so a run's pull or materialisation waits for an orphan of a killed run to end; adapter only,
with no reaping of orphaned processes, so decision 2a stands. (2) is built with CP-26: the new run
answers `busy` and names the process as open; the residual stays for a process that an older version left.

#### DP-09 Observe a runner's exit: `RunnerExited` from the guest's runner status
Cites: plan §3.2, §6, §8; dm P11, P12, I14, I21; ADRs 0038, 0082; `formal/lifecycle.qnt`. Found at
RT-07's review (2026-11-13): `ObservationKind::RunnerExited { vm_name, code }` exists, but
nothing in `mayfly-data` calls `GuestTransport::runner_status` (only the testkit fakes do), so no
runner's exit is ever observed: a `Busy` attempt never reaches `Finished`, and a `Listening` one
leaves only by its online deadline or a stop. The observer polls `runner_status` for each VM it
launched a runner in (each launch's VM, kept with the ledger's leases) on its interval and
reports `RunnerExited{vm_name, code}` once per launch when the runner ended, through the inbox as
every observation; an answer that cannot be read is `Unknown`, never an exit (plan §6). After a
restart the data plane polls the VMs whose launch it adopted (ADR 0082: the guest keeps the
runner's status), so an exit during the outage is observed late, never lost. Model first if the
lifecycle's `runnerExits` step or its observation changes; otherwise state why the model already
covers it.
Accept: under `mayflyd` over fake-tart and fake-github, a launch whose fake-tart rule sets
`job_ms` ends, `RunnerExited` is observed once, the attempt finishes, its runner is deregistered
by id before its VM stops (P11: the daemon path RT-07 could not drive), the VM is deleted and the
slot released; an unreadable status records nothing; after a restart a runner that ended during
the outage is observed.
*Amended at intake (owner, 2026-11-13): the P11 clause was wrong. An exited ephemeral runner needs
no deregistration: from `Finished` a retirement stops the VM at once (`decide_request_retirement`;
domain-model, KER-04G: "an exited runner leaves no idle runner"; `formal/lifecycle.qnt`'s
`stopAfterRunnerExitedNeedsNoDeregistrationTest`), and GitHub removes a runner that ran a job
when the job completes (`doc/github-scaleset.md` §6.3). The Accept is now:* under `mayflyd` over
fake-tart and fake-github (Linux), a job started at the fake whose runner's launch rule sets
`job_ms`: the exit is observed and `RunnerExited` recorded once, the job completed at the fake,
the attempt retired `job_done`, its VM deleted with proof and its slot released, the fake listing
no runner of that id; after a restart (SIGTERM, P24) a runner that ended during the outage is
recorded exited; at component level, an unreadable status records nothing. A runner that exits
without a completed job (Listening to `Finished`, or a `JobCompleted` that never arrives) leaves
its attempt holding the VM and slot: GH-12's second part.
Note (DP-09, as built): no model change: `formal/lifecycle.qnt`'s `runnerExited` already is a
world stimulus in Listening, Busy, Activating with the JIT taken and Quarantined, a repeat is
answered with no event by `decide`, and the link model loses and duplicates observations; DP-09
gives the stimulus its data-plane source. The data plane's `RunnerWatch`
(`mayfly-data-domain`'s `runners`, plain data) names the VMs whose launcher status is read: each
VM a launch reached in this process (applied or of unknown outcome), and, after a restart, each of
ours the process's first complete inventory lists running, VMs this process started before it
included when the start's listing was incomplete (read once, dropped when its guest says no launch
reached it); only a VM the ledger counts running, and a VM a complete inventory no
longer lists is forgotten. The executor reads them every `Config::status_every` (`mayflyd`: 10 s)
and as a session opens (the loop wakes for the period only while a VM is due; a period below
`MIN_STATUS_EVERY`, 1 s, is read as it:
`mayfly-data`'s `tests/executor/runners.rs::should_read_no_faster_than_the_least_period_when_status_every_is_zero`),
one read per VM at a time (`should_read_a_vm_once_at_a_time_when_its_read_hangs`); no read starts
on a VM a directive works on (`should_skip_the_read_when_a_directive_works_on_the_vm`), though a
directive may start beside a read in flight (a read changes nothing). Reads take no room in the
directive bound and are dropped at `listing_timeout`
(`should_start_a_directive_when_a_status_read_hangs`) and, not awaited, when the session ends
(`should_end_the_session_when_a_status_read_hangs`), so a guest that does not answer holds back
neither an effect nor a stop.
`Exited{code}` is an unsolicited `RunnerExited{vm_name, code}`, once per session
(`should_report_an_exit_once_when_a_launched_runner_exits`) and sent again from memory when a
new session opens, since the link accepts an observation without promising its delivery
(`should_send_a_reported_exit_again_once_when_a_new_session_opens`); an answer that cannot be
read records nothing (`should_record_nothing_when_the_status_cannot_be_read`); a VM no launch
reached is never read (`should_read_no_runner_when_no_launch_reached_its_vm`); a restart reports
an exit of the outage (`should_report_an_exit_during_an_outage_when_the_executor_restarts`).
Under `mayflyd` (Linux, `tests/daemon.rs::placement`):
`should_finish_delete_and_release_when_a_launched_runner_exits_after_its_job` and
`should_record_an_exit_that_happened_while_mayflyd_was_down_when_it_restarts`. `RunnerStatus`
moved to `mayfly-data-domain` beside the watch (re-exported by `mayfly_data`).

#### DP-10 A VM gone between `tart list` and `tart get` is observed absent
Cites: plan §8.2; dm I25, §9.2; ADRs 0025, 0053, 0066; TART-01 and its HW-01 note;
`formal/lifecycle.qnt`. The Tart adapter builds its listing from `tart list` and then one `tart
get` per listed VM. A VM removed between the two calls made the whole listing
`Incomplete{list_failed}`. The remover may be the data plane's own delete, an operator or anyone
else. Nothing is concluded from an incomplete listing (I25), so each such race held back the
reading of every other VM by an inventory period, and a re-observation answered
`Unknown{listing_incomplete}`.

The owner decided on 2026-12-21 (option 1a, on I25 and ADR 0053): when `tart get` answers that a
VM does not exist, for a VM that `tart list` just showed, that is an observed absence, not a
failure. The VM is dropped from the listing, and the listing stays `Complete`. Any other failure
of the get still makes the whole listing `Incomplete`; I25 is unchanged for every other gap.

Model first: the race and every other failure of the get, with scenarios, regression traces, the
driver's mapping, and a negative control that reads every failed get as absence. Then the adapter
recognises only Tart's exact missing-VM answer, and `mayfly-fake-tart` gains a fault that removes
a VM between the list and its get, signalled in its invocation log.

Accept:
- over fake-tart, a VM that vanishes between the list and its get is left out of a complete
  listing;
- every other failure of the get leaves the listing incomplete: another exit code, another
  text, another name, a prefix, output that does not parse, a hang;
- a daemon whose leftover `mf-*` VM vanishes mid-listing starts and reports nothing, instead of
  refusing on an incomplete listing;
- the model's scenarios and negative control pass, and the new regression traces replay clean
  against the `Attempt` aggregate;
- ADR 0053 carries a dated note of the decision.

Note (DP-10, as built):

- **The model.** `formal/lifecycle.qnt` gains `vmVanishedBeforeGet`: the listing showed the VM,
  it went, and its get answered "does not exist". That step removes the VM and reads its absence
  as `inventoryAbsent` does (`absentFrom`). It also gains `getFailedWith(removed)`: any other
  failure of the get, the VM there or gone, read as `listingIncomplete` (`incompleteFrom`). Both
  are in `step`. The new invariant `absenceIsObserved` says the step that records a vanish leaves
  no VM under the name.
- **Scenarios and controls.** The scenarios are `vmVanishedBeforeGetIsObservedAbsentTest`,
  `deleteBetweenListAndGetIsDeletedTest` (our own delete in flight is done, ADR 0053 decision 1)
  and `getFailureConcludesNothingTest`, each also a regression trace (`formal/traces/regression/`).
  With CP-04C's hold, `heldCleanupVanishedBeforeGetIsDeletedTest` (also a trace): a held sent
  delete whose VM goes between list and get is done, and nothing is sent or issued while held.
  The negative control is `getFailureReadAsAbsentWith`, in no relation: it reads every failed get
  as absence and violates `noAbsenceFromIncomplete` (`getFailureReadAsAbsentIsFlaggedTest`,
  `getFailureAfterRemovalReadAsAbsentIsFlaggedTest`). While the VM is still there it also
  violates `absenceIsObserved`, which flags a vanish beside a present VM even in a step labelled
  an observation (`vanishBesideAPresentVmIsFlaggedTest`).
- **The driver.** `mayfly-conformance`'s lifecycle driver sends `VmAbsent` for
  `vmVanishedBeforeGet` and the incomplete listing's stimulus for `getFailed`. No existing trace
  changed: the state is unchanged.
- **The adapter.** `parse::is_missing_vm` accepts Tart 2.41.1's exact answer and nothing else:
  exit 2 and `the specified VM "<name>" does not exist` for that very name, on one line
  (`RuntimeError.VMDoesNotExist`, printed bare by `Root.swift`). Pinned by
  `parse::tests::should_read_a_missing_vm_only_when_tart_answers_its_exact_shape`.
  `TartCli::get` now reads `None` only from that answer, where it used to match any exit 2 whose
  stderr contained "does not exist". This tightens every caller: each one treats an error at
  least as conservatively as a missing VM.
- **The listing.** `TartProvider::inventory` leaves such a VM out and stays `Complete`
  (`tests/tart/calls.rs::should_leave_a_vm_out_of_a_complete_listing_when_it_vanishes_between_list_and_get`).
  Every other failure of the get is `Incomplete`
  (`should_report_incomplete_when_the_get_of_a_listed_vm_fails_any_other_way`: exit 2 of another
  kind, the missing-VM text with exit 1, for another VM or behind a prefix, garbled output, a
  hang).
- **fake-tart.** `action = "vanish_before_effect"` (with `vm`, required) removes the named local
  VM before the command runs, as an outside stop and delete would. Its `fault` record and a
  `vm_vanished` effect record in the invocation log are the signal; there is no sleep
  (`tests/cli/faults.rs::should_answer_does_not_exist_for_a_listed_vm_when_a_vanish_fault_removes_it_before_its_get`).
- **The daemon.** Under `mayflyd`,
  `tests/daemon.rs::should_start_and_report_nothing_when_a_leftover_vm_vanishes_between_list_and_get`:
  on a host without its floor, an `mf-*` VM that goes between the start-up check's list and get
  no longer refuses the start, and recovery reports nothing.
- **Limitations.**
  - A get that races a delete in progress and fails some other way (Tart finding the VM's
    directory but not its `config.json`, say) stays `Incomplete` until the next listing,
    conservatively.
  - Storage that disappears mid-listing (a volume unmounted, `TART_HOME` removed) is read as
    absent for every VM still to be described: bounded, since each recorded VM's attempt is
    marked vanished and closed, VMs that come back are reported as unknown `mf-*` VMs, and
    nothing is deleted (ADR 0053's note).
  - The missing-VM shape is derived from Tart's source. HW-01 is to confirm it on real Tart
    (pending, owner-gated): its `missing-vm-errors` check now runs `get` with the adapter's own
    argv (`--format json`) and matches the exact text, as `session::inspect` does.

#### DP-11 Run the registry's token flow against the fake registry
Cites: plan §8.2, §13; ADR 0087 (decision 7); ver §7.5. A registry that answers a manifest fetch
with 401 and a `Bearer` challenge is asked for an anonymous token, and the fetch is sent again with
it. Tests cover reading the challenge and where it may lead; none runs `token()` or the retry in
`crates/mayfly-adapter-tart/src/oci.rs`, and `mayfly-fake-registry` asks for no token.
The client that asks for a token refuses every address that is not public, and the fake registry
listens on loopback: a test needs a way past that guard which production cannot take (no
configuration key, no variable), and the guard keeps its own tests.
Accept:
- the fake registry, told to, answers 401 with a challenge, issues a token, and serves the manifest
  only with that token; the adapter then fetches the manifest;
- a refused token request, an answer that is no JSON, one without a token and one over the size
  limit each fail the fetch cleanly, and so does a second 401: one retry, no loop;
- the token is in no log and no error, `Debug` included.

#### CP-08 Terms policy P4
Cites: dm P4, §6.2, §6.3; ADR 0024. Issue `ApplyPoolTerms` (`pool::terms`) to every host serving
the pool on any `Pool` event that bumps `terms_revision` (configuration, pin, pause, resume, drain,
a breaker trip or reset), keyed `(pool, revision)`, retried with backoff; an older revision is
refused by `Host`, and no gap can open admission. Today only the fleet test kit applies terms
(`World::apply_terms`), so under `mayflyd` `Host` refuses every reservation.
Accept: component tests on fakes (each terms-bumping event reaches every host, a stale revision is
refused, a tripped breaker closes the terms there); `mayflyd` over fake-tart applies the pool's
terms to its host: closed while the pool has no pin, and, once the pool is pinned (through the store
in the test until OPS-02), `PoolTermsApplied` at the pool's current terms revision, open. *Amended
at intake (2026-11-12): the Accept first asked for the pool opened once its base is materialised
under `mayflyd`; no test can serve `mayflyd` an image to pull yet (its pull fetches the manifest
over HTTPS), so that part is VER-09's.*
Note (CP-08, as built): model first, `formal/scheduling.qnt`'s `applyTerms` already was P4 as one
atomic step (the pool's current terms, only at a newer revision); its documentation now says why
one step is faithful, and the scenario `termsFollowEveryBumpTest` drives pause, resume, repin, a
trip and a reset through it (each applied at the pool's revision, never the same revision twice).
P4 is `mayfly_control::terms::TermsPolicy`, a level-triggered pass like P5 and P17 rather than a
durable consumer of pool events (domain-model §7's P4 row says so): it reads each pool's stream
for its terms (`pool::terms`, the authoritative `terms_revision`) and the `hosts` projection for the
revision each registered host applied, and saves `ApplyPoolTerms` where a host lags, under a
command id derived from the pool, the revision and the host, on the host stream with a read of the
pool stream at the revision it read, under the store's revision retry (a conflict on either
stream reads the pool again and saves at its revision then). So a host registered after the pool's last event gets its
terms (`tests/store/terms.rs::should_apply_the_current_terms_when_a_host_registers_after_the_pool_changed`),
terms a newer pool event superseded are refused at the commit and never applied, the retry
applying the newer ones (`should_apply_nothing_superseded_when_the_pool_moves_between_the_read_and_the_save`),
a host stream that moves meanwhile costs a retry, not the pass
(`should_apply_the_terms_in_the_same_pass_when_the_host_moves_between_the_read_and_the_save`), an older revision is
refused by `Host` (`should_refuse_a_stale_revision_when_the_host_holds_a_newer_one`), each bump
(configure, pin, pause, resume, reconfigure, trip, reset, drain) reaches both hosts
(`should_apply_every_bump_on_every_host_when_the_pool_changes`), a trip closes the terms and a
reservation under them is refused `terms_closed`
(`should_close_the_terms_on_every_host_when_the_breaker_of_the_pin_trips`), a repeated pass applies
nothing (`should_apply_nothing_twice_when_a_pass_is_repeated`), two passes racing record the terms
once, the later answered by the receipt
(`should_record_the_terms_once_when_two_passes_apply_the_same_terms`), and in safe mode a pass applies
nothing, as the reconciler and the placement manager decide nothing new
(`should_apply_nothing_when_the_policy_is_in_safe_mode`). What a pass leaves
undecided (retries spent, a store fault, a pool unread) it reports (`TermsReport::complete`), and
the next pass, on a kick on a pool or host stream (at least a second after the last pass) or the
one-minute interval, reads again. In safe mode a pass applies nothing and is complete whatever it could not read (a pool stream
ending in a kind this build does not decode is what raises safe mode mid-run;
`should_complete_in_safe_mode_when_a_pool_stream_holds_an_unknown_kind`). In `mayflyd` the ready
line's promise now includes one complete terms pass after the consumers' first catch-up (retried
with their backoff until complete, so a store fault that persists in normal mode holds the ready
line back, as it does a consumer's catch-up), and
the policy's own loop, on its kicks (`Notifier::terms`), starts only after the ready line, so the
two never race on the host stream
(`tests/daemon.rs::should_apply_the_pools_terms_to_its_host_when_the_pool_is_pinned`).
"Opens and reserves after a real materialisation under `mayflyd`" is VER-09's (done: VER-09,
`tests/daemon.rs`, `mod placement`).
Note (OPS-02): `mayflyd` now pins every pool from its manifest at each run's start
(`daemon::pin_images`, after `configure_pools`), so the test above pins through the manifest, not
the store; the tests' World writes a manifest whose repository is a loopback address nothing
serves, so a placement fails at once, offline (a materialisation under `mayflyd` is VER-09's;
done: VER-09, `mod placement`).

#### CP-09 Activation grant: P9's first half
Cites: dm P9, §6.3 (`GrantActivation`), §6.4 (`BeginActivation`); ADRs 0028, 0090; CP-03,
KER-06G, GH-08. Found at CP-05's intake (2026-11-13): nothing issues the Host's
`GrantActivation` or the attempt's `BeginActivation`, so in `mayflyd` no attempt leaves
`Prepared` and the registration manager never mints. A reconciler action beside `ReserveSlot`:
for a pool whose shortfall exceeds its activating, listening and busy runners, and only while
`ScaleSetState::runner_may_start` holds (GH-08), pick a prepared attempt of the pool's current
digest (the oldest first), `GrantActivation` on its host, then `BeginActivation{grant_ref}` on
the attempt with a read of the host stream at the grant's revision; a refused grant leaves it
`Prepared` for the next pass. Model: check `formal/scheduling.qnt` and `formal/lifecycle.qnt`
first; the lifecycle model already has the grant, the scheduling model may need it beside the
reservation.
Accept: component tests: a prepared attempt with demand is granted and activated once, never
while `runner_may_start` is false nor beyond the shortfall; a racing pass grants no second
attempt for the same demand; the registration manager (CP-05) then mints for it.
Note (CP-09, as built): model first, `formal/scheduling.qnt`'s `grant` is bounded by
`host.jobs` (the jobs a runner may start for, chosen by `init`, lowered by the world's
`jobLeaves`) and granted only for a started lease (`canGrant`), with the invariant
`grantsWithinDemand` (no grant beyond the jobs at its commit), the scenarios
`racingGrantKeepsTheBoundTest`, `grantOnlyAStartedAttemptTest` and
`jobLeavingBeforeTheGrantKeepsTheBoundTest`, and the negative controls
`grantOnStaleReadViolatesTest` and `grantOnStaleScaleSetReadViolatesTest`; the model has one
host (a second host's grant is covered by the Rust reads below). The pure pass plans `PassCommand::Activate`
(`reconcile::activations`): per pool the oldest prepared attempts of its pin (the attempts
projection's new `prepared_at`, v5) on a host whose gate and the pool's terms are open, as many
as the fewest of the shortfall and the room `demand::runner_may_start` leaves beside the idle
runners (the `scale_sets` projection's new `waiting` and `active`, v2), never in safe mode;
granted attempts are never retired as surplus. A lease the host shows granted whose attempt is
still Prepared is `RunnerStage::Granted`: counted as an activating runner and activated again by
the next pass (a granted lease whose attempt backs off from activation counts as activating
too). The driver saves `GrantActivation` under `reconciler::grant_command_id(attempt)` with the
host stream expected where the pass read it and reads of every other host stream, the attempt,
the pool and its scale set; the pass's own commits move those revisions only when they follow
them directly, and a unit of the pass that appended past a foreign write leaves that stream
unknown, so a later grant on it is not decided (`Heads`, review of CP-09). Then
`BeginActivation{grant_ref}` with a read of the host stream; a grant recorded before is
answered by its receipt, which names its `LeaseActivated`. Tests:
`crates/mayfly-control-domain/tests/reconcile.rs` (`should_grant_*`, a property over random
inputs), `crates/mayfly-control/tests/store/activation.rs` (once, none without a trusted job,
the shortfall, a racing pass on the same host and on another
(`should_grant_no_second_attempt_when_a_racing_pass_on_another_host_read_before_the_first_grant`),
a job leaving the scale set before the pass's own capacity write
(`should_grant_nothing_when_a_job_leaves_the_scale_set_before_the_pass_applies_its_capacity`),
a host closing after the read, a lost activation, the mint, the projections), and the fleet
simulation's new P9 check, behind the journal too. The grant also reads the attempt streams of
the pool's granted runners the read showed retiring, so a job bound to one after the read
(its retirement withdrawn, so it counts again) refuses the grant
(`should_grant_nothing_when_a_retiring_runner_binds_a_job_after_the_read`); any other change of
another attempt only makes a read count more runners. A `Granted` attempt in a drained scope
(its host or pool draining) is retired `drain` rather than activated
(`crates/mayfly-control-domain/tests/reconcile.rs::should_retire_a_granted_attempt_rather_than_activate_it_when_its_scope_drains`).
Deferred, unreachable today: a `Granted` attempt that cannot begin its activation (its lease
granted under another id than the reconciler's, which no code does) is planned again each pass
and refused `already_activated`; a grace that retires it could reuse an existing reason
(`Surplus`). Left open: a
grant follows a preparation by up to the reconciler's interval (a minute) unless a host, pool,
scale-set or placement stream kicks a pass first (attempt streams do not), CP-10's item (1); and
under `mayflyd` nothing grants yet, since nothing drives P2's `start_attempt` there (CP-10) and
nothing records a trusted or acquired job (GH-04, GH-10, GH-08). (CP-10 closed both of its
parts: P2 is driven by the pass, and an `AttemptPrepared` kicks one.)

#### CP-10 Start reserved leases: P2's driver
Cites: dm P2, P5, P17; CP-03 and CP-03F (start grace, `attempt_never_started`), CP-07's note
(`start::Started::NotPlaced`), CP-09's note; `formal/scheduling.qnt` (`startAttempt`,
`releaseUnstarted`). Found at CP-09's intake (2026-11-13): nothing in `mayflyd` calls
`mayfly_control::start::start_attempt` (only tests and the fleet kit), so every reservation is
released `attempt_never_started` after the start grace and no attempt reaches Prepared. The
reconciler pass calls `start_attempt` for each `NotStarted` lease (the retry budget from the
pool's configuration); `Started::NotPlaced` waits for a placement kick (never a release or a hot
retry), and the start grace still releases a lease that never starts. Also on this card:
(1) **grant latency**: a Prepared VM waits up to the reconciler's interval (a minute) for its
grant, since attempt-stream kicks do not trigger a pass; kick a pass on an attempt's
`AttemptPrepared` specifically, leaving the rule pinned by
`tests/store/reconciler.rs::should_pass_at_most_once_an_interval_when_no_relevant_stream_is_kicked`
(attempt kicks in general trigger nothing) in place, or justify the latency on the record;
(2) **surplus while a job waits** (CP-03): a pool's surplus counts preparing VMs as spare
(`reconcile::need_of`), so after the hysteresis prepared VMs can be retired `Surplus` while a job
waits for them; decide the rule and fix it here, with a test.
Accept: a component test that a reserved lease is started by the next pass and a `NotPlaced` one
is started once its placement materialises; a Linux daemon test under `mayflyd` over fake-tart
with VER-09's registry in which an attempt reaches Prepared; tests for (1) and (2).
Note (CP-10, as built): model first, `formal/scheduling.qnt`'s `startAttempt` was already P2's
step (the pin placed, a read of the host and placement streams); its documentation now names the
pass as its driver, which plans a start more strictly than the guard, and two scenarios pin the
waiting: `unplacedStartWaitsForItsBaseTest` (no start until the new pin's base is materialised,
then on it) and `unplacedLeaseReleasedAfterTheGraceTest` (never placed: released
`attempt_never_started`, the start disabled after). The fleet simulation now checks that the
pass starts only a lease its host held, on a host admitting when read fresh, and counts the starts
that appended. The pure pass plans `PassCommand::Start` for each lease
with no `AttemptStarted` on a host that would admit for its pool now (gate open, no drain, terms
open, the pool active: a VM is not cloned where nothing new would be admitted) whose pin is
placed there, not on a host held by a data-plane refusal until a newer report (each start
would spend its tries on the same refusal at once;
`should_start_no_reservation_on_a_host_when_a_refusal_holds_it_until_a_newer_report`), never for a
lease the same pass releases, never in safe mode
(`crates/mayfly-control-domain/tests/reconcile.rs::should_start_a_reserved_lease_only_when_its_host_admits_and_its_pin_is_placed`,
a property over random inputs); the driver calls `start::start_attempt`, whose guards, retry and
ids stay the only ones: started by the next pass
(`crates/mayfly-control/tests/store/reconciler.rs::should_start_a_reserved_lease_when_the_next_pass_runs`),
once over a stale read (`should_start_once_when_a_stale_read_plans_the_start_again`, the
receipt), `NotPlaced` at the save reported `failed`/`not_placed` with the lease held and
started by the pass after its placement
(`should_start_a_lease_once_its_placement_materialises_when_its_pin_was_not_placed`), and
released after the start grace when its pin is never placed
(`should_release_a_lease_after_the_start_grace_when_its_pin_is_never_placed`). The two CP-03F
release tests now pause the pool so the pass leaves the reservation unstarted. **Deviation:** the
retry budget is `ReconcilerConfig::retry_budget` (2, `formal/lifecycle.qnt`'s `BUDGET`), not the
pool's configuration, which carries none; a per-pool budget is a configuration change for later.
(1) `Committed` (the store's after-commit notification, in memory only) now names the kinds the
unit appended; `reconciler::kick_prepared` kicks the reconciler's own `prepared` set for an
attempt stream that appended `attempt_prepared`, and `Reconciler::with_prepared` passes on it,
so the grant follows the preparation at once; the prefix rule for every other kick is unchanged
(`should_pass_at_most_once_an_interval_when_no_relevant_stream_is_kicked` as it was;
`should_pass_at_once_when_an_attempt_becomes_prepared_and_not_on_its_other_events`;
`mayfly-composition`'s `supervise::tests::should_kick_the_prepared_wake_only_when_an_attempt_is_prepared_given_its_job_or_exited`).
(2) The rule: the surplus counts prepared VMs alone, beyond the shortfall and `min_prepared`; a
VM still preparing never makes a prepared one surplus (it may fail or take long, and the job it
was counted for would wait while a ready VM was retired); `waiting` still counts both, so
nothing more is reserved
(`crates/mayfly-control-domain/tests/reconcile.rs::should_retire_no_prepared_vm_as_surplus_when_a_job_waits_and_others_are_preparing`).
No model change for (1) and (2): one is timing, the other which of the pass's retirements of a
Prepared VM (always safe in `formal/lifecycle.qnt`) it plans. **Data-plane prerequisite, fixed
here (a production bug the daemon test found):** the ledger recorded a materialised base with no
guest OS until the image store's next listing (the observer's pass, every 30 s), so a clone made
before it carried none and its `StartVm` was refused `capacity_unknown{macos_guests}`; the
attempt spent its boot budget in milliseconds and retired `stage_failed`. The executor already
lists the store right after a `MaterialiseImage` it applied (for the base's disk); it now also
takes the base's guest from that listing (the store's own record of the base, checked by its
clone proof, and the provider's report of the VM: the source every listing uses) and records it
(`Ledger::learn_base_guest`, after the commit, only for a base the ledger holds and whose guest
it does not know), so a clone inherits it
(`crates/mayfly-data-domain/tests/data_plane/ledger.rs::should_admit_the_start_of_a_clone_when_its_base_was_just_materialised`,
which also shows the old refusal;
`crates/mayfly-data/tests/executor/effects.rs::should_boot_a_clone_at_once_when_its_base_was_just_materialised`,
which fails without the fix); a base known only from a listing still gives its clones the
listing's guest (`should_give_a_clone_its_bases_guest_when_the_base_is_known_from_the_image_listing_only`).
No model covers the ledger's knowledge of a guest OS (`formal/scheduling.qnt` abstracts unknown
facts as unknown memory, `noStartWhileCapacityUnknown`, which still holds: the guest is learned
from the listing, never assumed). Under `mayflyd`, an attempt is
started and Prepared over fake-tart with VER-09's registry
(`crates/mayfly-composition/tests/daemon.rs`, `mod placement`,
`should_prepare_an_attempt_for_the_pool_when_its_reservation_is_started`, a bounded poll of
`mayfly status --json` for `attempts.by_phase.prepared`); the placement tests now stop the VMs the daemon leaves
running and reap their shims (`placement::Reaped`), and their pool asks 1 GiB per VM so the
data plane's real memory gate admits the clone.

#### CP-11 Demand counts trusted waiting jobs only; surplus listening runners retired
Cites: plan §7.2; dm U6, P5, P11, I21; ADRs 0028, 0090; CP-03, CP-09 and CP-10's notes, E2E-02's
note. Owner, 2026-12-22, on two findings of E2E-02: only trusted jobs count as demand, before any
public repository is allowed; a surplus listening runner is retired after the 5-minute hysteresis,
before two pools share a host. These are the implementation plan's choices, not the owner's: that
the surplus path is proven in component tests rather than end to end, that plan §7.2's formula is
left as it is until this task, and how (1) treats GHES and the run lookup. Model first in
`formal/scheduling.qnt` (its `reserve` is not bounded by the jobs today, only its `grant` is, by
`host.jobs`; it counts granted leases without telling a listening runner from a busy one, and has no
rule for a surplus one), with a negative control for each part, then
`mayfly_control_domain::reconcile`.
(1) **A refused or not yet classified job starts no VM.** `need_of` takes its shortfall from
`totalAssignedJobs`, so an outsider's fork pull requests make a pool clone VMs up to its limit, and
may take another pool's slots. Reserve only for jobs classified trusted that wait for a runner (the
`waiting` of the `scale_sets` projection, which CP-09's grant already reads; on GHES the acquired
offers), at the cost of one run lookup before a clone. Plan §7.2's "a refused job holds nothing"
stands, and its `desired = min(deliverable, assigned)`, which contradicts it, is corrected with the
places that repeat it (dm, `doc/github-scaleset.md`, `doc/formal-models.md`, and ADR 0028 decision
2, which needs a dated amendment that the owner accepts). The task also decides and records whether
the journaled `desired` (`crates/mayfly-control-domain/src/scaleset/events.rs`) and the invariant
`desiredFromLatestStatistics` (`formal/scaleset.qnt`) keep their meaning, `min(deliverable,
totalAssignedJobs)`: a journaled field is never repurposed, so a count of trusted jobs is a new
optional field or is derived elsewhere. Busy runners' jobs have left `waiting`, so the shortfall
must not subtract busy runners from it. Must land before any pool allows a public repository: a
dependency of HW-03, and a limit on HW-02's fork check (its card).
(2) **A listening runner with no trusted waiting job for it is retired** (`surplus`) once that has
lasted the existing surplus hysteresis (`Settings::hysteresis`, 5 min), as U6 says: through P11,
its runner removed by its journaled id first, and a busy answer withdraws the retirement (I21).
Today only a drain retires one, so a job cancelled before it starts leaves its runner on a slot
until the pool's next job. Must land before two pools share a host: a dependency of GH-07 and HW-03.
Accept: model scenarios and negative controls for both parts; rules and properties in
`crates/mayfly-control-domain/tests/reconcile.rs` (no reservation for a refused or pending job, one
for each trusted job no runner or prepared VM serves, none retired before the hysteresis or while a
trusted job waits); component tests of a surplus listening runner deregistered before its stop and
of the busy answer that keeps it. E2E-02's tests changed with it: the two refusal tests assert one
VM in all (`assert_only_vm`, not `assert_only_runner`), and the two deregistration tests retire
their runner without `mayfly pool drain`, or, since the hysteresis outlasts a test here, keep the
drain as an operator's drain and leave the surplus path to the component tests, on the record.
Note (CP-11, as built, 2026-12-22):
- **Model first.** `formal/scheduling.qnt`: `host.jobs` (trusted jobs that wait) now bounds the
  reservations too (`needsVm`), beside `host.pending` (assigned, refused or not classified);
  `jobClassified`, `jobStarts`, `retireSurplus`, `retireUnregistered` and `withdrawRetirement` are
  new, `host.busy` and `host.retiring` name the runners so, and `grantsWithinDemand` counts
  idle runners, since a busy one's job has left `jobs`. New invariants: `reservationsWithinDemand`,
  `surplusKeepsNeededRunners`, `busyRunnerNeverRetiring`; scenarios and negative controls in
  `doc/formal-models.md`. `formal-verify --model scheduling` passes in 77 min beside another
  lane's runs (it was about 13 at DEC-06), so its weekly timeout is 210 min; the orchestrator set
  `lifecycle`'s and `registration`'s to 120 min for GH-12's models. `formal/scaleset.qnt` is unchanged. No trace changes: the conformance
  replay does not drive this model.
- **(1)** `demand::jobs_waiting` = `min(waiting, totalAssignedJobs)`, and `demand::shortfall`
  subtracts activating and listening runners only. Without the ceiling a trusted job whose
  `JobCompleted` never came (its message expired while the daemon was down), or came without a job
  key, would hold a VM for ever. It is a bound, not a repair: such a job still counts while GitHub
  counts any other job, so a pool that is never quiet can keep one listening runner too many for
  each (CP-13). Its cost: a message without statistics keeps the previous ones (and counts as
  protocol drift), so a job it brings may wait under the older, lower count until a message carries
  statistics. `min_prepared` VMs are the operator's and still start
  with no job. The reservation is now saved with the host stream where the pass read it and reads
  of the other hosts, the pool and its scale set, so a job that left meanwhile gets no VM; and a
  `job_bound` or a `runner_exited` wakes a pass, as `attempt_prepared` does, so a runner that was
  just given its job, or exited without one, does not hide a waiting one until the next interval.
- **The journaled `desired`** and `desiredFromLatestStatistics` keep their meaning; the trusted
  count is `ScaleSetState::waiting`, already folded and projected, so no event, field or
  projection version changes.
- **GHES**: `waiting` counts the acquired offers there, so the same rule holds.
- **Lookups**: unchanged (GH-08): refused `lookup_failed`, logged, at once on a definite answer such
  as 404 and after three tries in a row without one; at most four in one listener tick
  (`should_look_up_at_most_the_cap_in_one_tick_when_many_jobs_are_pending`), which polls once, up to
  about 50 s. A tick looks up before its poll and after its message, so of the jobs one message
  assigns eight are looked up before the next poll and each four more may wait for another: the last
  of 50, a message's most, for 11 polls, about 9 minutes (GH-13). Before this task the clone ran
  beside the lookup.
- **(2)** `reconcile::surplus_runners`: each listening runner is timed on its own
  (`PassMemory::idle_since`) while its pool has more listening runners than jobs that wait. The time
  restarts when that ends, when the session is not active, when its scope drains, in safe mode, on
  a restart, and once the retirement is requested, so a withdrawn one is asked again only after
  another 5 minutes. A paused pool's runners are retired too. P11 and I21 are CP-05's, unchanged. The
  request is saved with a read of the pool's scale set, so a job classified trusted after the pass's
  read refuses it and keeps its runner (a prepared VM's surplus likewise); the conflict leaves it to
  the next pass with the 5 minutes kept (`reconcile::keep_idle_since`).
- **Whose choices.** The owner decided that only trusted jobs count, and that a surplus listening
  runner is retired after 5 minutes, removed from GitHub first. The implementer proposed the ceiling
  and that busy runners are not subtracted; the owner accepted both on 2026-12-22 with the
  amendments of ADRs 0028 and 0069. The implementer alone chose when the 5 minutes restart, that a
  paused pool's idle runners are retired, and the 210-minute timeout (accepted by the orchestrator,
  who also decided that an exited runner with no job does not count as serving a waiting job).
- **Public repositories until IMG-03** (owner, 2026-12-22): the operator sets
  `cancel_refused_runs = true` first (ADR 0090, amended; `doc/security.md`). Documentation only:
  mayfly does not read a repository's visibility, so it neither refuses nor warns.
- **Tests**: `crates/mayfly-control-domain/tests/reconcile.rs`, `tests/demand.rs`;
  `crates/mayfly-control/tests/store/reconciler.rs`
  (`should_reserve_only_for_the_job_its_lookup_trusts_when_three_are_assigned`,
  `should_reserve_nothing_when_the_job_leaves_between_the_read_and_the_reservation`,
  `should_reserve_no_second_vm_when_a_racing_pass_reserved_on_the_same_host`,
  `should_reserve_no_second_vm_when_a_racing_pass_reserved_on_another_host`,
  `should_reserve_nothing_when_the_pool_changed_after_the_read`,
  `should_keep_a_prepared_vm_when_a_job_is_trusted_after_the_read`),
  `tests/store/activation.rs`
  (`should_keep_the_surplus_runner_when_a_job_is_trusted_after_the_read`,
  `should_retire_the_surplus_runner_at_the_next_pass_when_its_retirement_met_a_conflict`,
  `should_deregister_a_surplus_listening_runner_before_its_vm_stops_when_its_job_was_cancelled`,
  `should_keep_the_surplus_runner_when_github_answers_busy_for_its_removal`); the fleet
  simulation's new P5 check, with a control that counts every assigned job. End to end, the two
  refusal tests assert one VM in all; the two deregistration tests keep the drain as an operator's,
  since five minutes outlast a test.
- **Limits.** A runner that exited with no job bound serves none, so a short job whose `JobStarted`
  comes late may be given a second VM, which serves the next job or is retired as surplus; the first
  attempt still holds its slot for GH-12's grace, so one short job can hold two slots. Between a
  `JobStarted` recorded on the scale set and the `job_bound` on its attempt, the runner given the
  job still counts as idle, so a truly idle one may be retired in its place while another job waits;
  that job gets a new VM. A runner whose JIT handle a restart orphaned listened while it ran a job
  (GH-12) and hid one other waiting job of its pool until that job ended (fixed by CP-12). A job
  that comes while its pool's only idle runner is being retired gets a VM of its own even if it then
  lands on that runner. The hysteresis reads the wall clock, as the prepared surplus's does, so
  after a host's sleep a surplus runner may be asked to go at once: GitHub's answer still decides,
  and a job it had not told of gets a VM. A refused job still counts against `maxCapacity` at GitHub
  until it is sunk (IMG-03), cancelled or released, so a pool can be kept from being assigned
  trusted jobs that way.

#### CP-12 A busy orphaned runner is asked to retire once an interval, not in a loop
Open; before HW-03's cutover. Cites: GH-12's note (*An orphaned handle*), `reconcile::stopping_pass`,
P11, plan §10. Found in GH-12's last review (2026-12-22). A restart during a launch orphans the JIT
handle; the runner may take a job all the same, and its attempt stays `Listening` while GitHub calls
the runner busy. With its host draining and a graceful stop requested, `reconcile_loop` passes on
every commit and `stopping_pass` skips its `Listening` filter (`if view.draining { return
plan(inputs) }`). Each pass requests the retirement, GitHub answers busy, and the withdrawal's commit
wakes the next pass: a tight loop until the job ends or `[shutdown] busy_wait` runs out (measured in a
component test: 200 passes, 200 removals and 800 events with no time passing). In normal running it
is one a minute.
Suggested: `PassMemory` remembers when each `Listening` attempt was last asked to retire, and asks
again only after an interval.
Also to settle here (found at CP-11's rebase, read in the code, no test yet): such a runner counts as
listening while its job has left the jobs that wait, so it hides one other waiting job of its pool,
which gets no VM until the runner's job ends. Before CP-11 it had a VM prepared ahead but no runner
either (`demand::runner_may_start` counts the same idle runner); now it also waits for a clone.
Accept: model first where the model covers it; a test that reproduces the loop; a bounded number of
removals during a graceful stop; a waiting job beside a busy orphaned runner gets a VM and a runner.

As built (CP-12, 2026-12-22):
- **The rule.** After GitHub answers busy for a runner, whoever asked leaves it alone for 5 minutes,
  unless the journal shows an end of its job first. Two parts of mayfly ask: the reconciler, for a
  drain's, a stop's or a surplus's retirement (`reconcile::Settings::busy_retry`, kept in
  `PassMemory::asked`), and the registration manager, for a leaked runner's own removal
  (`RegistrationConfig::busy_retry`, now set by the busy answer to a retirement too). Each keeps
  its own wait, so a leaked runner gets at most two removals in 5 minutes, with these exceptions:
  - each end of the job newly recorded lifts the manager's wait, so it adds one request;
  - an operator's or a quarantine's request is not held back;
  - a restart forgets both waits, and each asker may ask once more; so does a new run of the same
    daemon, for example when a data plane reconnects in the split roles: the reconciler and the
    registration manager are built again for each run, so each may then ask once per run, and
    runs are spaced by up to 5 s while sessions stay short;
  - a wall clock set back ends a wait begun before it, so each asker may ask once more;
  - the reconciler's wait runs from the last pass that saw the request pending, not from GitHub's
    answer, so it can end up to a pass's interval (about a minute) short of 5 minutes after it.
- **The bound is the owner's** (2026-12-22, "Keep 5 minutes"): for stops and drains alike, with no
  setting. Its cost: a runner GitHub wrongly calls busy (its job just cancelled, say) can hold a stop
  or a drain for about 5 minutes more; an ordinary drain used to ask again every minute.
- **How it relates to the others.** CP-11's 5 minutes of surplus come before the first request and
  run again after a withdrawal, so a surplus runner already waited. GH-12's grace starts at an end of
  the job and asks for the retirement itself, so a finished job is cleaned up without waiting for
  this interval.
- **Measured** on a draining host with a busy listening runner, 600 passes over 5 minutes of a
  graceful stop: 600 removals before, 2 after. An hour of an ordinary drain, a pass a minute: 60
  before, 12 after.
- **Beside LNK-01a's retries.** A busy answer is no failure of the manager's `handle`, so the delivery
  worker does not come back for it and the counts above hold (pinned by
  `activation/busy.rs::should_ask_no_more_when_the_delivery_worker_carries_the_busy_answers`). A
  removal GitHub fails to answer is one: it is asked again on the worker's backoff, about 10 times in
  the first minute and 3 times a minute after (ADR 0093, GH-14), which no wait here changes.
- **The orphan's job.** A runner whose registration consumed a job counts as busy even when its
  attempt never binds it (`reconciler::stage_of`), so a waiting job beside it gets a VM and a
  runner; `registration_consumed` wakes the pass. A drain or stop asks such a runner nothing: the
  manager removes it when GitHub lets it and retires it once its job is over. GitHub's busy answer
  alone does not make it busy here: until `JobStarted` is read, that job still counts as waiting.
- **Decided by the implementer**: one rule and one length for both askers; and that a new end of the job lifts the manager's wait even when the other end was
  already known.
- **Models**: `formal/registration.qnt` (`busyAskedOnceAWait`, flagged by the request itself, so a
  request without the rule violates it), `formal/scheduling.qnt` (the control
  `orphanedRunnersJobUncountedStarvesTest`).
- **Tests**: `mayfly-control`'s `tests/store/activation/busy.rs`, `tests/store/registration/job_end.rs`
  (`should_not_repeat_a_drains_busy_answer_when_the_runner_is_leaked`,
  `should_retire_at_once_when_the_completion_follows_a_busy_answer_given_after_the_exit`);
  `mayfly-control-domain`'s `tests/reconcile.rs`.

#### CP-13 Trusted jobs that wait beyond the assigned count
Open. Cites: CP-11's note; ADR 0028 (amended 2026-12-22), point 2. A trusted job whose
`JobCompleted` never came, or came without a job key, stays on the scale set's stream and counts as
waiting while GitHub counts any other job. (1) A WARN, once per episode, when the trusted jobs that
wait exceed `totalAssignedJobs` for long. (2) Such a job expires on evidence that it is over (its
workflow run read as completed, for example), never on a timer alone.
Accept: a component test of each; model first where the expiry changes `formal/scaleset.qnt`.

#### CP-14 A stop or a drain retires an activation nobody asked GitHub about
Open. Cites: ADR 0031 (amended 2026-12-22, known limitations); dm P9, P11, P23, I19, I21; RT-05b's note.
The pass never retires an `Activating` attempt (`reconcile::retirements`), so a stop and an
operator's host drain both wait for its runner to come up. While its scale set is degraded the
registration manager requests no registration (`scale_set_degraded`, P21), so such an attempt has no
directive, no JIT config and no runner, and is waited for until the scale set recovers or, in a
stop, `busy_wait` runs out.
Rule: a stop or a drain retires at once an `Activating` attempt whose registration is `Unrequested`,
read in the same save as the retirement, so a request made meanwhile makes the retirement stale and
nothing is retired. Not on the attempt's `Jit::None` alone: the registration is `Requested`, and even
`Issued`, before the attempt records its handle, and the attempt itself would then accept the
retirement and leave a runner behind. `retirements` is shared with P23, so an operator's drain
changes too.
Accept: model first (`formal/registration.qnt`, and `formal/recovery.qnt`'s `STOP_RETIRES`) with a
negative control that reads the handle alone; component tests: a stop and a drain with a degraded
scale set each end with no wait; a crash in the middle of a mint is not retired this way; a mint
that races the retirement leaves no runner registered.

#### CP-15 A stop or a host drain advertises no room for new jobs
Open. Cites: ADR 0029 decision 2, ADR 0031 (amended 2026-12-22, known limitations), ADR 0090 (the
sink's pin); `formal/scaleset.qnt`; `doc/github-scaleset.md` §12 items 3 and 12. While a run stops or
a host drains, nothing new is reserved, started or granted, but the pool's wire mode stays `Open` and
`reported_max` counts every live lease that is not quarantined, prepared VMs being deleted included
(`capacity::plan`). GitHub assigns jobs up to that number, and they wait for the next start, or for
another host.
Suggested: pin the wire max at the assigned count, never above `reported_max`, as the refusal sink's
`sink_pin` does (`demand::wire_max`). Not 0: what GitHub does with a max below the assigned count is
not verified (HW-02, items 3 and 12). A pool that another host still serves keeps that host's room.
If the offer flow still exists (GH-15), its offers are declined `Held`, as `Budget::frozen` does.
Does not gate HW-03: the orchestrator's reading of the owner's answer of 2026-12-22 (GH-15), not the
owner's words.
Accept: model first (`formal/scaleset.qnt`'s `wireMax`), with a negative control; an amendment of ADR
0029 put to the owner; a component test that a stop and a host drain advertise no more than the
assigned count; an e2e test that a job queued during a stop is not assigned to it.

#### CP-19 A restarted data plane's capacity reports replace the ones before it
Built; found in CP-16's review. Cites: ADR 0024; plan §3.2; `mayfly_control_domain::host`. Every
data-plane process numbers its capacity reports from 1, and the `Host` ordered them by that number
alone, although the protocol orders them by `(epoch, report_id)`. After a restart of mayfly every
report was ignored until its number passed the last one applied: a host recorded without room stayed
unused, and one recorded with room it no longer had was given VMs the data plane refused.
As built: `HostState` keeps the run epoch the applied report came under, and a report is newer by
that epoch and then its number. `CapacityReportApplied` is unchanged: `evolve` takes the epoch from
the stream, where `HostEpochAdvanced` precedes it, so a journal written before has it too. The inbox
drops a report of a session other than its run's: each session opens with its own report. The
reconciler's hold after a refusal compares the same pair, which the `hosts` rows now carry (version
2, rebuilt at the first start). One release: an older build reads every event, and orders by the
number alone as it did.
Tests: `mayfly-control-domain`'s
`tests/host/rules.rs::should_apply_the_first_report_of_a_newer_epoch_when_the_last_ones_id_was_higher`,
`tests/reconcile.rs::should_end_the_hold_when_a_newer_epochs_report_has_a_lower_id`;
`mayfly-control`'s
`tests/store/inbox.rs::should_follow_the_open_sessions_reports_when_a_restarted_data_plane_counts_from_one_again`,
`tests/store/reconciler.rs::should_end_the_hold_when_the_next_runs_first_report_has_a_lower_id`;
the model's `newestReportApplied`.

#### CP-16 No VM is placed on a host under pressure
Built; before HW-03 (the owner agreed to it with CP-06's rule 1, 2026-12-23). Cites: ADR 0024;
`mayfly_control_domain::reconcile` (the hold after a refusal, CP-03F); CP-06's limits. The control
plane places no VM on a host whose capacity report shows pressure.
Facts, read in the code on 2026-12-23:
- the data plane refuses a directive that needs memory, disk or a macOS guest while its probe flags
  that dimension's pressure, whatever is free (`Ledger::fits`), and reports the flag in the
  report's `reasons` (`memory_pressure`, `disk_low_water`, `hypervisor_limit`);
- `hypervisor_limit` is not only pressure: `Ledger::report` also sets it when the macOS guests in
  use reach the total, which is ordinary fullness. Admission counts those guests already, so the
  reason alone must not be read as pressure, nor hold back a Linux VM;
- admission ignores both `reasons` and `free`: `inbox::reported_capacity` keeps the report's totals,
  foreign use, slots and unknown dimensions only;
- `HostCommand::RecordResourceThreshold` has no production caller, only the domain's own cases and
  tests, so the `Host` never learns of pressure that way either;
- a clone needs no memory, so under memory pressure it succeeds and the start is refused. The
  attempt retires and its clone is deleted; both change the ledger, the data plane sends a new
  report (`capacity_on_change`), and the newer report lifts the reconciler's hold. The next attempt
  does the same. The breaker does not cap it (CP-06, rule 1). Both halves are tested, not the whole
  loop: `mayfly-data`'s `tests/executor/main.rs::should_send_a_newer_report_after_the_delete_when_a_start_was_refused_under_memory_pressure`,
  and `mayfly-control-domain`'s
  `tests/reconcile.rs::should_start_no_reservation_on_a_host_when_a_refusal_holds_it_until_a_newer_report`.
  A pass that first reads the refusal after that report holds until the next one.

`reasons` also holds `operator_reserve` and `foreign_guests`, which are no pressure: they are in the
totals and the foreign use already.
Accept: model first (`formal/scheduling.qnt`), with a negative control; a component test that a host
whose report shows memory pressure, low disk or the hypervisor's limit is given no VM that needs
that dimension, and is again once a report shows none; one that a host merely full of macOS guests
is still given a Linux VM; one that a refused start under lasting
pressure is not followed by another clone; CP-06's limit removed from its card.

As built (CP-16): `inbox::reported_capacity` reads a dimension under pressure as it reads an unknown
one, delivering nothing: memory, disk, or the macOS-guest slots when fewer guests are in use than the
total. The `Host`, the plan and the room advertised to GitHub follow from that one reading. Nothing
new enters an event or the link: `reasons` was always sent, and an older build reads the recorded
capacity correctly, so it is one release.
- **A reservation from before the pressure** is not started where the report admits no VM of its size
  at all (`reconcile::has_room_at_all`). The start grace (2 min) releases it, and the job may go to
  another host. This holds for any reason the report leaves less than one VM, not only pressure
  (the model's `noStartWithoutRoom`).
- **An attempt already under way** runs on: its start is refused, and it is retired and deleted once.
  A start is not conditioned on the report, so one planned just before the report still commits.
- **Prepared and running VMs** are kept. A prepared one still gets a job, since a launch needs no more
  resources. Nothing is retired to relieve the host, and a surplus is retired as ever. A warm pool
  (`min_prepared`) short of a VM waits for the pressure to end, then is filled once.
- **A host that flaps** in and out of pressure cannot clone and delete in a tight loop: after a
  refusal its report still shows the pressure, and nothing is placed until the probe, read every
  30 s, no longer does. Each time the pressure comes back it can cost the attempts then under way.
  The probe has one threshold and no hysteresis; none is added here.
- **The hypervisor's limit** below the total is something no probe can see
  (`HostReading::hypervisor_limit` is always false): the data plane reports it once a start met it
  (CP-18).
Limits: neither `mayfly status` nor `doctor` says that a host is under pressure, or that this is why a
job waits (CP-21). The plan's hold reason, which nothing shows yet, names the dimension without capacity, or
`quarantine_held` where a quarantined VM's holds would make room for one, even under pressure. Image
pulls and materialisations are not held back: the data plane refuses them on low disk, as before.
The hold after a refusal (CP-03F) can outlast the pressure: when a pass first reads the refusal
together with the report that ended the pressure, the hold waits for a newer report than that one,
and an idle host sends none until something on it changes. A refused start leaves a VM to delete, which
changes the ledger; a clone refused on low disk leaves nothing. CP-20 closed this: a host still held is
asked for a report.
Tests: `mayfly-control`'s
`tests/store/inbox.rs::should_admit_nothing_until_a_report_without_pressure_when_the_host_is_under_it`,
`should_keep_the_macos_slots_when_the_host_is_merely_full_of_macos_guests`; both planes in one loop,
`mayfly-composition`'s
`tests/directive_loop/pressure.rs::should_place_one_vm_after_the_pressure_when_a_start_was_refused_under_it`
(12 clones in 12 rounds without the change, one with it, and exactly one more once the pressure
ends), `should_place_one_vm_after_the_disk_recovers_when_a_clone_was_refused_on_low_disk` (a refused
clone changes no ledger, so the hold alone already ended that loop),
`should_fill_a_warm_pool_once_after_the_pressure_when_no_job_waits` and, over CP-19 too,
`should_place_a_vm_when_a_restarted_data_plane_reports_the_pressure_gone`; `mayfly-control-domain`'s
`tests/reconcile.rs::should_start_no_reservation_when_the_hosts_report_admits_no_vm_of_its_size`,
`should_keep_and_grant_a_prepared_vm_when_its_host_comes_under_pressure`.

#### CP-20 A capacity report that could not be recorded is asked for again
Built; from CP-19's review; before HW-03. Cites: ADR 0024; plan §3.2; CP-16, CP-19. The data plane
sends a report only when it differs from the last one sent, and counts it as sent once it is on the
link. When the inbox could not save one, the daemon logged `observation_not_recorded` and dropped it:
nothing sent it again, although `Inbox::record`'s documentation said a redelivery records it. If it
was the report that ended a pressure, an idle host stayed unused; if it was the one that showed it, the
host was given VMs it refused. Nothing in production sent `ReportCapacity`.
Accept: first, a list of the other observations lost the same way and what heals each; a report that
could not be saved is recorded in the end without anything changing on the host, after one failed save
and after repeated ones, with a pause between tries; a host held after a refusal (CP-03F) is not left
held when no newer report is coming; the comment corrected; model first if the link's behaviour
changes.
Every observation was dropped the same way. What made up for each, read in the code on 2026-12-24:
- a capacity report: nothing, until something on the host changed or mayfly restarted;
- an answer about a VM (cloned, booted, verified, launched, stopped, deleted, refused): the
  directive's deadline makes the outcome unknown. A later listing settles a clone, a start, a stop and a
  delete, slowly; it never settles a verification, a launch or an export of diagnostics (CP-17). What only
  the answer said (a refusal's reason, the guest's facts) is gone;
- an answer about an image: the placement's deadline, then unknown. A listing settles it as not applied
  when the image or base is not there. One that did succeed is settled only by a listing of a later
  session, so the image stayed unusable on the host until mayfly or its data plane restarted (CP-29);
- a runner's exit: the data plane sends it again only in its next session, else GitHub's own word that
  the job completed; an exit without a job had neither;
- a VM seen stopped, and the listing itself: the next listing, about 30 s later;
- `HostFacts`: it is not journaled at all, so nothing was lost.
As built, two parts, since one report can be lost and another can simply never come:
- **Nothing is dropped while the store may recover.** The daemon keeps the observation and records it
  again until it is saved, after 250 ms, doubling to 5 s (`mayfly_composition::observe`). The ones
  behind it wait on the link, which is bounded and drops nothing, so their order stays. Only a store
  that is unavailable as a whole is waited for (a lock, the disk, the file, a connection:
  `StorageError::is_unavailable`). A fault no later try can change (an unreadable row, an event this
  build cannot read, a reused id) is an ERROR `observation_dropped` naming the streams it was for, and
  that one is dropped, or it would hold every other for good, and hide a lost session. The logs name the error and the kind:
  one WARNING `observation_not_recorded` per observation, not per try, and an ERROR
  `observations_held_back` once the wait is at its longest (after about 8 s) and every 5 min after;
- **One attempt costs only itself.** An attempt or placement this build cannot read or decide no longer
  ends a listing for the others: they are recorded, and the error is told at the end;
- **A held host is asked.** A host the reconciler still holds after 10 s is sent `ReportCapacity`; the
  answer has a new number whatever it says, and ends the hold (`mayfly_control::holds`). A refusal
  makes a pass due at once (`reconciler::kick_prepared`; before, the hold began only with the next pass,
  up to a minute later, which the test of the daemon's own loops found), and the pass that begins the
  hold wakes the attention loop, so the ask comes about 10 s after the refusal. The wait doubles to
  5 min while the host keeps being held again, so a clone that is refused every time costs one try in
  5 min, not a loop. **Only a refused clone is paced so**: a refused start leaves a VM to delete, the
  ledger changes, and the report of that ends the hold before anyone asks (CP-30).
No model changed: the link carries what it carried, and `formal/scheduling.qnt` already lets a report
come at any time or not at all; the hold is a rule of the pass that the model does not have.
Limits: an observation held back this way is lost if mayfly stops first; the next session opens with a
new report and a new listing. While the store fails, no observation is recorded, listings included, and
a lost session is noticed only once it recovers; a new one could not be recorded before that either.
The first listings of a run go through the recovery instead (`Startup::recover`), where one failed save
ends the daemon with a start-up error, as every other fault of the start-up does. While an attempt
cannot be read, a listing with it is not whole: it proves no other VM absent for an operator's release
and releases no held cleanup, and it is an ERROR each time (about every 30 s).
Tests: `mayfly-composition`'s
`src/observe.rs::should_record_the_report_when_the_first_save_fails`,
`should_record_the_report_when_the_store_fails_for_long`, `should_stop_trying_when_the_run_ends`,
`should_drop_it_when_no_try_can_record_it`,
`should_record_the_next_one_when_the_first_meets_an_unreadable_row`,
`should_say_it_at_the_longest_wait_and_every_five_minutes_when_it_lasts`,
`src/attention.rs::should_ask_a_held_host_for_its_capacity_when_no_newer_report_comes` and, over both
planes,
`tests/directive_loop/pressure.rs::should_place_a_vm_when_a_held_host_that_reports_nothing_more_is_asked`
(without the ask the job waited to the end of the test on a host with room); `mayfly-control`'s
`src/holds.rs::should_ask_ever_less_often_when_every_answer_is_followed_by_a_refusal`,
`tests/store/reconciler.rs::should_say_a_host_is_held_until_a_newer_report_when_it_refused` and
`should_pass_at_once_when_a_directive_is_refused`,
`tests/store/inbox.rs::should_record_the_other_attempts_when_one_of_a_listing_cannot_be_read` and
`should_route_an_exit_when_another_attempt_cannot_be_read`; `mayfly-adapter-sqlite`'s
`tests/codes.rs::should_say_which_codes_may_pass_when_every_code_is_listed`, which reads the codes from
the sources, so a new one fails it until it is decided. The
daemon's own loops: `mayfly-composition`'s
`tests/daemon.rs::should_record_the_first_report_when_its_first_two_saves_fail` (through a test seam,
`UnsavedObservations`, since the real store is not made to fail from outside) and
`should_ask_a_held_host_when_its_data_plane_reports_nothing_more` (a scripted data plane on the link
socket).

#### CP-21 `mayfly status` and `doctor` say why a job waits
Open; from CP-16's review; before HW-03. Cites: plan §11; CP-16. A job can wait because its host is
short of memory or disk, or because no host has room, and nothing mayfly prints says so: the operator
sees a queued job and an idle host.
Facts, read in the code on 2026-12-24:
- the plan already names why a pool reserves nothing (`capacity::HoldReason`), and nothing shows it;
- the inbox turns a report's pressure into zero capacity (`inbox::reported_capacity`), so the `hosts`
  row cannot tell pressure from an unknown dimension or a small host. The reasons must be kept beside
  the capacity, as an optional field an older build ignores;
- under pressure the hold reason can read `quarantine_held` when a quarantined VM's share would make
  room; the pressure is to be named first.
Accept: `status` says, per host and pool, why jobs wait and how many, in words an operator can act on
(for example "host short of memory, 1 job waiting"), and `doctor` names the pressure and what to do;
`--json` carries the same as a stable code; tests for memory, disk, macOS guests, an unknown
dimension, the hypervisor's own refusal of a macOS guest (CP-18: a limit that never lifts shows only as
a WARNING each time a start meets it, about every 5 min), a host on which directives keep expiring
(CP-23), a placement that waits for the host (CP-26), a quarantined VM and no reason at all; and that
observations are held back because the store takes none, since when and with which error (CP-20); and
that a pool is held on a host after a refusal, the refusal's reason and the end of the hold: a newer report,
or the time its pace gives (`PassMemory::held` and `paces`, CP-20, CP-30). `capacity::HoldReason` names such
a pool `terms_closed` today, which is to be told apart.

#### CP-22 A reservation that cannot start is released at once when another host has room
Open; from CP-16's review. Cites: CP-10, CP-16; `reconcile::has_room_at_all`. A reservation whose
host comes under pressure before it starts waits for the start grace (2 min) and is then released,
even while another host could take the job at once.
Accept: model first; a reservation that never started, on a host whose report admits no VM of its
size, is released in the same pass when another host has room for it, and keeps its place when none
has; no job is given two VMs; a host that flaps does not make the reservation move back and forth.

#### CP-23 A refusal of something never tried does not count
Built; from CP-18's review; before HW-03. Cites: CP-06's rules 1 and 2, CP-18; ADRs 0066, 0082;
`doc/event-store.md` §6. The orchestrator's decision with an advisor (2026-12-24), reading the owner's
rules: rule 1 for what was never tried, rule 2 for a launch that failed.
- `deadline_expired` does not count, and holds the host until a newer capacity report, as
  `insufficient_resources` does; a pool it happens to again there is paced and tried with one VM at a
  time (CP-30). Both read `capacity_refused_at` of the `attempts` projection, whose meaning so widens:
  version 6. The protocol already had the reason; the inbox folded it into `effect_failed`. A host whose directives always expire admits
  little and trips nothing, so the first one of each session is a WARNING,
  `directive_expired_before_its_start`, with what the directive asked, its attempt and pool; in the same
  session it is said again only after a directive of an attempt was carried out (`doc/runbook.md`). The
  reason in `status` is CP-21's.
- A launch whose one-time config the data plane does not hold does not count when the config was issued
  in an earlier session (a restart or a lost link emptied it), and counts when it was issued in the same
  one, where only a fault of mayfly explains it. The data plane says so with a new refusal,
  `launch_config_absent`, at protocol 1.7; a session below 1.7 is written `effect_failed`, as
  `target_absent` was, and an older control plane counts it as before.
- Only the last try decides, as CP-06 has it: a start that failed and was then retried into an expired
  deadline counts nothing. That cannot hide a broken image for ever: a try that expires ran nothing, so
  once the host is in time again the image's last try fails by itself and counts.
**Must land before the first tag.** Both add a value to the journal's `DirectiveRefused`, which an older
build cannot read. ADR 0066 gives the reason one commit is enough: "No release has been cut, so no
journal holds the old shape; after the first release such a change ships as prepare then activate."
The epoch, checked at intake: no new field is needed. The broker binds a config to the epoch it was
minted in, and each new epoch adopts the attempt, which records `JitHandleOrphaned` while no runner took
the handle. An orphan after the last `JitHandleIssued` so means an earlier session
(`pool::failures::config_orphaned`).
Model: `formal/breaker.qnt` (`failureAt`; `launchUnheld`, `launchOrphaned`, `EXPIRED`), with two more
regression traces.
Limits: a placement reads both reasons by its own rule (CP-26); ADR 0082's consequence that a launch
with no config held "is a definite failure" still holds, but the answer now has its own name, a
dated note for the owner to accept.
Tests: rows of both reasons in `refusals.txt`, walked; golden fixtures of both values;
`mayfly-control-domain`'s
`tests/attempt/failures.rs::should_count_nothing_when_the_last_try_expired_before_it_started`,
`should_count_nothing_when_the_config_was_taken_in_an_earlier_session` and
`should_count_a_failed_launch_when_the_config_is_absent_in_its_own_session`; `mayfly-control`'s
`tests/store/reconciler.rs::should_hold_the_host_until_a_newer_report_when_a_directive_expired` and
`should_try_a_pool_ever_less_often_when_its_host_refuses_every_try` (now for both reasons);
`mayfly-data`'s
`tests/executor/effects.rs::should_refuse_launch_config_absent_when_no_config_is_held_for_the_launch`;
`mayfly-protocol`'s `src/observation.rs::should_write_effect_failed_when_the_session_is_below_1_7`;
`mayfly-composition`'s
`src/observe.rs::should_say_it_once_until_an_attempts_directive_is_done_when_directives_expire` and
`should_name_the_directive_the_attempt_and_the_pool_when_a_directive_expired`.
CP-30's pace got its test over both planes in the same commit; it refuses for want of room and shows nothing
about this card's reasons:
`tests/directive_loop/pressure.rs::should_try_ever_less_often_when_a_host_shows_room_and_refuses_each_start`.

#### CP-23F A VM that boots does not end the pace of a refused launch
Built; from CP-23's review. Cites: CP-23, CP-30; P5. CP-23 took expired launches from the breaker, and
CP-30's pace ended with each VM that became Prepared. A host in time for every boot and for no launch
so went round at the speed of its boots, and each round cost a VM and a runner's registration at GitHub.
The rules, the orchestrator's choice (2026-12-24), not the owner's (`mayfly_control_domain::pace`):
- once a launch was refused, or the verification right before it, for want of room or time, no VM that
  becomes Prepared ends the pool's pace there. A runner launched since does, whenever its VM was started,
  and so do 5 min without a hold, as before;
- the one VM tried at a time is under way until its runner is launched. One whose launch or verification
  has an unknown outcome is not waited for: that can take long (CP-17), and the refusals of
  another pool keep the 5 min from passing meanwhile. Nor is one whose retirement was
  requested;
- the pace limits new VMs only: those that were Prepared by then are all still granted to waiting jobs, at
  once, though the host is held for a report or the pool waits, and the first of them to be launched ends
  the pace;
- a start refused in between lengthens the wait and keeps this; a refused stop or delete is no launch
  (`launch_refused_at` of the `attempts` projection, version 7).
What it costs a healthy pool:
- launches that expired by chance, as on a Mac that slept, are one refused try however many there were:
  the pool waits for the next report, then starts whatever that has room for, as before;
- only if the next try's launch expires too does it wait 30 s and then try one VM at a time. With jobs
  waiting that lasts until the first launch gets through: about one boot and one launch if the next one
  does, and as many of both, with the waits between, as launches are refused or their outcome is unknown;
- where the outcome of every verification stays unknown, the pool's VMs are tried one after the other,
  each once the last one's outcome is unknown. They stop when such attempts hold every slot the pool may
  have, or number its waiting jobs plus `min_prepared`, whichever is first: that is the limit then, not
  the pace, and they serve no job until their VMs are given up (17B), usually about 6 minutes later. Until then this
  rule helps only the jobs beyond the number of stuck attempts. A launch of unknown outcome is not such a one,
  answered or not (17A): its attempt retires, and the breaker stops the image after three;
- without a job nothing is launched, so the pool keeps the one VM it tried, below its `min_prepared` too,
  until 5 min passed without a hold. Every hold of the host begins those 5 min again, whichever pool it
  is for: while another pool there is refused again and again, this one stays at one VM. That is
  acceptable: such a pool has no job waiting,
  the first one that comes takes the Prepared VM and its launch ends the pace, and preparing more VMs on
  a host that twice launched none is what this rule is to stop. Nothing shows it yet; CP-21 does.
Model: `formal/pace.qnt` (`runs`, `late`, `unanswered`, `launchStep`; the controls `PREPARED_ENDS` and
`SILENCE_HOLDS`; `anUnansweredLaunchDoesNotBarTheNextTryTest` with a second pool refused throughout).
`waitIsBounded` refuses a policy that waits for an unknown one. Nothing there bounds how long any other
try is under way: one without a job is not launched at all.
Tests: `mayfly-control-domain`'s
`src/pace.rs::should_stay_the_pace_of_a_launch_when_a_start_is_refused_next`,
`tests/reconcile.rs::should_keep_the_pace_when_a_vm_became_prepared_after_a_refused_launch`,
`should_end_the_pace_of_a_refused_launch_when_a_runner_was_launched_since`,
`should_keep_the_pace_of_a_launch_when_a_refused_start_is_carried_out_after_all`,
`should_try_the_next_vm_when_the_launch_of_the_last_is_unanswered`,
`should_grant_every_prepared_vm_when_a_launch_was_refused`,
`should_read_a_refused_launch_once_when_the_cleanup_of_its_vm_is_refused_later`; `mayfly-control`'s
`tests/store/projections.rs::should_tell_a_launch_from_a_start_or_cleanup_when_each_is_refused` and
`tests/store/reconciler.rs::should_try_a_pool_ever_less_often_when_its_host_refuses_every_try` (now
also for a host that lets only the activation expire) and
`src/reconciler.rs::should_be_unanswered_only_when_no_listing_answers_the_unknown_directive`;
`mayfly-conformance`'s `tests/pace.rs::should_diverge_when_a_prepared_vm_ends_the_pace_of_a_refused_launch`.

#### CP-24 A VM found gone after its job is no failure
Open; from CP-18's review. Cites: P15; CP-06's rule 4. The orchestrator's decision with an advisor
(2026-12-24): it narrows P15's sentence that a vanish counts unless the attempt was quarantined, and is
to be recorded there as the orchestrator's reading, not as the owner's. After a `job_done` retirement a
vanished VM says nothing about the image; before or during a job, and in the cleanup of any other
retirement, it counts as today. The event is recorded either way. It cannot loop: each needs a
completed job.
Model: `formal/breaker.qnt`.
Accept: P15 and the table's text changed in the same commit. Tests: nothing counts when the VM vanishes
after a `job_done` retirement; it counts when it vanishes during a job, and in a surplus cleanup.

#### CP-25 A cleanup the host declines waits
Open; from CP-18's review. Cites: ADR 0025, I28; CP-18. The orchestrator's decision with an advisor
(2026-12-24). Today a stop or delete the host declined twice (no room, safe mode, a stale epoch)
quarantines the VM, which holds its slot until an operator acts. Quarantine is for an ownership or an
outcome that cannot be proven, and "not now" is neither. The attempt stays in cleanup and keeps its
lease, and the directive is issued again after a newer capacity report or in a new session, one try for
each. The delete still needs its full proof; `proof_mismatch` and `target_absent` are unchanged. Not
through `CleanupHeld`, which means a runner still active on GitHub.
Model: `formal/lifecycle.qnt` and `formal/quarantine.qnt`, with the invariant that nothing is quarantined
without a doubt about ownership or outcome.
Accept: the stop and delete cells of the host's reasons read "waits"; the glossary's "Quarantine" agrees.
Tests: the lease is kept while the host declines a delete; the delete is sent again on a newer report,
and in a new session; a proof that does not match still quarantines.

#### CP-26 An image placement the host declines waits for room
Open; from CP-18's review; before HW-03. Cites: P17; ADR 0024; `placement::decide`, `placement::policy`.
The orchestrator's decision with an advisor (2026-12-24; the design settled 2026-12-25). Any refusal of a
pull or first materialisation fails the placement, and a failed one is never requested again: with the
disk low for a moment when an image is pinned, the pool gets nothing on that host, also once there is
room. A declined eviction is worse off in another way: the next pass, which the refusal itself kicks,
requests it again, with no pause.
A refusal by the host is a **decline**: `insufficient_resources` and `capacity_unknown` for want of room;
`safe_mode`, `deadline_expired` and `busy` (new) of the moment. It leaves what was due due, and the
placement waits:
- For room: until a capacity report newer than the decline shows the short dimension free, one try for
  each report, or until the delay passed. The delay is there because an idle host sends no newer report,
  and because a registry that is down at the first pull reads as `capacity_unknown{disk}`.
- For the moment: until the delay passed.
- The delay counts from the latest decline: 1, 2, then every 5 minutes, the first rows of CP-31's table.
- An answer, a lost base, a new request, a rollback and an eviction request end the wait. An unknown
  outcome neither counts nor ends it.
- The declines, their times and the reason are in the journal; the report at the decline is in memory, so
  a restart gives one try if the report of the new session shows room.
Any other refusal fails the placement as today, so a bad image is not retried here (CP-31 does that). The
operator sees the state `waiting_for_host` with the dimension, since when and the next try, one WARNING
when it begins, and the same reason in CP-21's status.
**Must land before the first tag**, for ADR 0066's reason: "No release has been cut, so no journal holds
the old shape; after the first release such a change ships as prepare then activate." Three events are new:
`PlacementDirectiveDeclined`; `PlacementDirectiveWithdrawn { directive_id }`, for one that was issued and
never sent, because the pin asks for it no more or, for an eviction, because `mayflyd` starts anew; and
`PlacementLeftBehind`, for a build or an eviction that is over and left something under the name, or a base
whose eviction the host refuses for good. An eviction that was requested and not yet issued has no directive
to name; it ends with the same event, whose id is then absent. The stored
"not applied" also changes its meaning for an eviction: today the placement stays `Evicting`, then it is
`Materialised` and decided again. That is fine only while no released journal holds one. A build that does
not know an event starts **the whole host in safe mode** (`doc/event-store.md` §6.3 rule 2; pinned by
`tests/store/save.rs::should_start_in_safe_mode_when_a_stored_kind_is_unknown`), not only that placement: no
new VM and no pull, and stops and deletes are held too, so finished VMs stay and keep their memory and disk
until mayfly is rolled forward.
**An outcome that is unknown always gets settled** (the orchestrator's choice, 2026-12-25; takes in CP-29).
Two defects of today, read in `mayfly_control::inbox`'s `resolution`:
- A build whose base is there but not `Ready` (quarantined after a crash in the clone, or half made and not
  removed) stays unknown for as long as it is there, and that host never gets the image.
- An unknown eviction that did nothing stays `Evicting`, so a pool that pins the image again gets none there.
The rule: a listing taken once the effect was over settles it. That is the first of a later run, or the
answer to an ask sent after the outcome became unknown: a count of the asks gives the order, never a clock,
and the answer already names its directive (`Observation::answers`). The ask's id is made of the host, the
epoch and that count: made of the time, as today, a clock set back gives a new ask the id of an old one, and
the host answers it with the old listing. `record_losses` compares two times of the control plane's clock for
the same purpose and takes the count too. The host lists only while none of its effects runs, and names what
is still open: a directive in its queue, or a process whose lock is held. **It reads the locks before the
listing begins**; read afterwards, a clone that ends in between would be in neither. Such a listing says:
- done;
- not done: a pull or build is due again, and an eviction is decided again;
- with the VM in the inventory and no `Ready` base of that name, left behind: the build or the eviction of
  the only base failed. When the previous base was to go, the one that serves is not touched by it.
No new field is needed for that. A listing that is lost, incomplete or without its images settles nothing (a
`Ready` base would read as left behind), and another is asked for at P19's pace. A listing waits for ever for
an effect that hangs in the same run, and with it every outcome of the host: `status` names that effect.
**What is left behind is quarantined, never what mayfly can still prove** (the orchestrator's choice,
2026-12-26). A base whose build, eviction or recovery stopped half-way because a call to Tart failed stays in
the data plane's list of bases to settle and is named as open, so no listing gives it up. It is tried again by
itself, after 5 s and then less and less often, at least every 5 minutes. Before, one refused `tart delete`
was enough for a placement to fail for good.
**A failed placement is requested again once for each new pin** (the same day): another pin is new evidence,
told as below by the pins of the latest issue. A pool that only leaves the image is no new pin. The rest of
the retries is CP-31's.
**An answer that comes late**, in the run that sent the directive, settles it when it says what happened:
done, refused, left behind. A late `deadline_expired`, or another decline of a directive that never began, is
"not done", never a decline.
**A try that ended with nothing done has a pace of its own**: 1, 2, then every 5 minutes, or a `mayflyd` that
dies in each build would begin it again at every start. Its count and time are in the journal, so a restart
does not end it. An answer clears it (done, declined, refused); another pin or `mayfly image retry` (CP-31)
skips the wait. Another pin is told by the journal: the issue of each try names the pools that pinned the image
then, each with the revision of its pin, and a list that differs from today's is another pin, also when one
went and came back between two passes or over a restart. No positions are compared: the journal has no order
across streams (ES-I17). An image that no pool pinned at the try, that one pinned since and none pins now has
the same empty list again and counts as unchanged. That is on purpose: the eviction is wanted as it was, and
nothing speaks for a better outcome, so it waits its time (`aPinThatCameAndWentIsNoOtherOneTest`). A refused
eviction keeps the same pace, where today the next pass requests it again at once.
**An eviction looks at the pin again right before it is sent.** One of the only base is withdrawn when a
pool pins the image; one of the previous base is not, since that goes while the image is pinned
(`EvictionScope`). Every eviction that was held unsent is dropped at a start and decided again. A pull or a
build that was held is withdrawn too when no pool pins the image any more. `PlacementDirectiveSent` is
recorded before the frame is sent, so a withdrawal and a sending exclude each other on the stream's version.
**An eviction is of one base.** While a previous base is there the policy asks for `EvictionScope::Previous`
alone, also for an image no pool pins, and for `Placement` once it is gone (`PlacementView` gets `previous`).
Today one eviction with the scope `Placement` takes both in turn, and something left behind by the first
would fail a placement whose serving base is fine.
**A base that can never go holds nothing up.** The host refuses to evict one that nobody can prove any more,
every time, and today that keeps the serving base of an unpinned image, and every refresh of a pinned one,
waiting for ever. When a listing shows the base of a refused eviction present and not `Ready`, it counts as
left behind: the placement gives the previous one up, or has failed with its only one. `status` names it;
nothing is deleted.
**A `tart` process that outlives a killed `mayflyd`** can still work after the next run's listing. Every call
that changes something (`pull`, `clone`, `set`, `delete`) gets, as its stdin, an open file with a lock of its
image or base; the lock lasts as long as the process. Only those calls: never a `tart run`, whose shim has a
lock of its own, nor a guest `exec`, which needs its stdin. The lock files are in mayfly's own folder
(`<state_dir>/images/`), never in the Tart folder, and hold the process id, written once the process runs.
Each names the Tart folder it is of, and only those of the folder in use count: giving up a folder, or moving
from it, ends the waiting for what is stuck there. An outcome that was unknown at the move is settled by the
new folder's listing: a pull or a build as not applied, and made again there, an eviction as done, though the
base may still be in the old folder (ADR 0087). A
run that finds one held leaves that entry alone, answers `busy` to a directive for it, and says in the listing
that it is still open. A process that never ends keeps its base `busy`: `status` and `doctor` say so with the
process id, or that it is not known, and the listings are asked for at P19's pace as before. A process without
the lock (an older release started it): its late clone is a base no record proves, so it is quarantined, the
build is refused and the placement fails visibly. Its late delete is a lost base, and if one was built again
under that name by then, the delete takes that one: only the lock prevents it. Tart's source (2.41.1, read
2026-12-25; to confirm in HW-01) checks the clone's name again under a lock of the whole folder and lets the
pulls of one registry host wait for each other.
**A link below 1.9** has no word for what is open. `busy` is written there as an unknown outcome, and a
listing with an open effect as an incomplete one: without its images it would read as "not applied" or
"evicted" to an older control plane. The price: an incomplete listing covers the whole host, so one process
that never ends holds up what every listing settles there, not only its base. That is accepted (the
orchestrator's choice, 2026-12-25), since both planes are one binary today and the split into roles is
experimental; `status` names the process. Only a held lock and the queue count as open. A shim folder that a
former Tart folder's VM holds (`shim_held`) never does: that VM may live for days. Its base is then `busy`, or
unknown and not done below 1.9, and tried again at the pace. An older data plane names nothing open: its
process that outlives a run is the one without a lock, above.
**The limit until IMG-05:** a build of one runner version has the same name each time, so a quarantined base
refuses every later try, CP-31's too, until the operator removes it. IMG-05 gives each build a name of its own
and comes before the first release (IMG-07 depends on it and blocks it). What is known of a name, and the
wait, are then per base, no longer per placement. Until then the placement's text in `status` names the
quarantined base and points to the runbook's section, which has the exact steps.
Commits:
1. `formal/placement.qnt`, a model of its own (`image_store` is at the limit of what can be verified and
   two other cards change it): the wait and the unknown outcome, with room for CP-31's half. Apalache found
   nothing in its four relations (17, 16, 12 and 14 steps), and found each of four wrong rules put into it, at
   7, 5, 5 and 6 steps (`doc/formal-models.md`). Its conformance driver and traces come with commit 4, and
   with them the new request of a failed placement.
2. Protocol 1.9: `busy`, for a base's name whose shim folder a former Tart folder's VM holds, which today
   is answered as an unknown outcome, and for a name whose lock is held; to a session below 1.9 it is
   written as that, and the listing as above. The listing's optional names of what is still open, the queue
   among them. Until commit 4 the control plane reads `busy` as an unknown outcome, since a refusal still
   fails a placement, and settles nothing for a name that is listed as open, or a build whose lock is held
   would read as not applied and be issued again.
3. The Tart adapter: the lock, in `formal/image_store.qnt` first. It comes before the rule that settles,
   because only the lock keeps a late delete from a base that was built again.
4. Control plane. First the two defects as failing tests. Then the three events and their commands, the wait
   and the pace in the state, the policy's gate and delay table, the inbox's table and the rule above, the
   ask's count, the second look before the sending, additive projection columns, `status`, the WARNING, P17
   rewritten; `formal/image_store.qnt`'s rule, DP-08's text and its tests that settle "not applied" from any
   listing; the runbook on a base left behind.
`status` and `doctor` show an image only for what can still come of it: the count of tries that came to nothing
and the time of the next one, a leftover only while the last listing has its VM, and of an image no pool pins
only its eviction and what is on the disk. A report ends a wait for the disk when it shows 1 GiB more, not
for the drift of a used Mac. A clock that is set back ends no pace and stops no ask.
Accept: a placement column in `refusals.txt`, walked; P17's failure path rewritten. Tests: the placement
stays wanted when the host has no disk; no pull is sent while the report lacks room and the delay has not
passed; one is when a newer report has it, and one after the delay with no report; an image refused for
itself fails; a pass over its own result still plans nothing new; both defects are gone, within the run; an
ask sent before the outcome became unknown settles nothing, whatever the clock says, and with the clock set
back the next ask has an id of its own; a listing without its images settles nothing; a daemon that dies in
each build begins it no faster than the pace; an eviction held while a pool pins the image is never sent,
and one of two bases that leaves something behind does not fail the placement; a pin that went and came back
over a restart skips the pace; a previous base that nobody can prove is given up after one refusal and one
listing, and a refresh follows; one that was refused for another reason is not.
With fake-tart: the daemon is killed, the clone goes on, the new run answers `busy` and lists it as open, the
clone ends and the next look settles it; one without a lock is never adopted. The lock file passes
`awkward-tests`.

Commit 3 also turns 6b's `Unknown` for a held shim folder (`base_not_made`, step `shim_held`) into `busy`.

#### CP-31 A failed image placement is requested again
Open; after CP-26, CP-38 and OPS-01C commit 4; before the first tag (**release blocker**, with CP-26: what CP-26
fails as "left behind" is asked for again only here). Cites: P17; ADR 0025
(the 2026-12-21 amendment), 0087. Decided by the orchestrator with an advisor (2026-12-24). Today any
definite refusal of a pull or first materialisation fails the placement for good: a registry outage, an
unreadable Tart folder or a taken name leaves a pool with nothing and no command to recover.
A failed placement is requested again on evidence that the cause passed (a new session, a newer image
listing for `store_unavailable`, a changed manifest), otherwise after 1, 2, 5, 15, 30 and then every 60
minutes. A new session or listing counts as evidence once a minute has passed since the failure, or a daemon
that restarts in a loop would pull in a loop. `base_quarantined` goes straight to the hourly try: nothing
clears it yet but the operator's hand. `mayfly image retry <pool> [--host H]` asks at once. Only content
that did not verify (`content_rejected`) and an unsupported guest (`unsupported`) stop until the manifest
changes or the operator asks. The cause is an optional field of the refusal observation (next protocol
minor), of `PlacementDirectiveRefused` and of `PlacementFailed`; it is set where mayfly itself judges, never
from Tart's stderr, and an absent one is retried. CP-26 is unchanged: a host refusal stays `Wanted`.
What a build left behind (CP-26) is a cause too. A base the host can prove is removed by the next build. A
quarantined one is not: each hourly try is refused while it has the name, until the operator removes it or
IMG-05 gives each build a name of its own. A definite refusal of an eviction leaves the base `Materialised`,
and the next pass asks again at once today: CP-26 gives it the pace of a try with nothing done.
**A base half removed does not serve** (found at CP-26's review, 2026-12-26). When the host refused an
eviction half-way and a pool pins the image again, the placement counts as `Materialised` until a listing
shows the base gone: attempts start, each clone is refused (`NotReady`), and the pool's breaker can trip. A
base that the host names as open is to count as not placed (P17). It is a change of what admission reads,
which today is the journal's facts alone, so the open names go into the journal or the pass's memory, and
into the model first (commit 1).
Five commits:
1. The other half of `formal/placement.qnt` (CP-26): the cause, a bounded failure count, the retries after a
   delay, on a new session, on a listing and by the operator;
   `rejectedContentLeavesFailedOnlyByOperatorOrManifest`, `oneAutomaticRequestPerFailure`,
   `noRequestBeforeDelayOrEvidence`. In `formal/image_store.qnt` a failed placement asked for again, a
   `busy` answer and `readyOnlyAfterThisTrysVerification`.
2. Control domain: the optional cause, `failures`, a pure `retry_delay(failures, floor)` table and the
   policy's rules; P17's text and CP-07's notes rewritten.
3. Additive projection columns; `status`, a `doctor` check `image_placements`, one WARNING for each
   failure with cause and next try, ERROR for a permanent one; a runbook section.
4. The protocol field and the data plane's classification. Until it lands every cause is unclassified,
   so a digest mismatch is pulled again hourly: land it before the release.
5. `mayfly image retry`.
Commits 1 to 3 and 5 block the release. IMG-05 reuses `retry_delay` with a 15-minute floor, since the old
base keeps serving. ADR 0025 gets a note on the residual risk it describes.

**A shim folder removed under a new build** (OPS-01C): a former folder's base of the same name
being settled removes the shim folder when no shim holds it, also between the new build making it
and its shim locking it; that build then fails.

**A way out for a quarantined base** (a sixth commit; the orchestrator's choice, 2026-12-25). Nothing in the
product clears a `quarantined` entry of the base registry: no clone is made from the base, eviction and
materialise refuse it, and neither `status` nor `doctor` names it. `status` and `doctor` are to name it with
its reason, and an operator command removes it:
- Without the confirming flag it deletes nothing. It shows the VM's exact name, its folder and size, what
  mayfly's record says of it, and which part of the proof is missing. With the flag, which takes that exact
  name, it looks at everything again and only then deletes.
- Only a base whose entry in mayfly's own record is `quarantined`. A VM that only bears a name of mayfly's
  pattern is shown with the way to remove it by hand, never deleted: the ownership rule (plan §8.4, G4) knows
  no delete by name, and to loosen it is the owner's decision (open).
- Never while a clone, a running VM or an open intent needs it, nor a base that is not quarantined, a foreign
  VM or a pulled image. A folder that cannot be listed completely stops it.
- What it can prove: the entry is mayfly's, the name is the recorded one, and nothing uses it. What it cannot:
  that the VM is the one mayfly made (`clone_unproven`: its MAC was never recorded; `identity_changed`: it
  differs from the record). The command says so, and the operator's confirmation stands for it.
- The case of the entry is closed as the operator's delete, and the placement is asked for again, also when it
  is already `Failed`.
The runbook then no longer edits `bases.json` by hand. Running the command is a destructive step on a real
host: an agent never does.

#### CP-27 Preparing a base takes its room
Open; from CP-18's review; before HW-03. Cites: I33; ADR 0024; CP-18. The orchestrator's decision with an
advisor (2026-12-24). Preparing a base boots a VM, but the ledger counts only its disk, a gap against I33:
two running macOS jobs and a newly pinned image meet the hypervisor's limit, which fails the placement;
and a base being prepared can cost a job's start and the 5 min that follow.
- Data plane: preparing a base demands the base VM's memory and, for a macOS image, one macOS guest. A
  hypervisor's refusal of its boot is the host's, remembered as for a start. It takes no VM slot, which
  caps runner VMs; the ledger's documentation says so.
- Control plane: while a macOS base is due or being prepared on a host, admission treats one macOS guest
  and its memory as taken, or two busy macOS pools could starve a new image for good. No running job is
  interrupted, so the wait is at most the longest one.
Model: `formal/scheduling.qnt`: no base boots without its memory and macOS guest, and a due macOS base is
not starved.
Accept: the `materialise_image` rows of `matrix/ledger.txt` change in this commit only; I33's wording
agrees. Tests: a materialisation is refused while both macOS guests run; the hypervisor's refusal of a
base is answered as the host's; one macOS guest fewer is admitted while a macOS base is due; the base is
prepared when a guest ends; no running job is interrupted for one. On a real Mac only: that a base VM
counts against the two guests, and Tart's sentence when a base meets the limit.

#### CP-28 A table of what the data plane makes of each error
Open; from CP-18's review; independent of the others. Cites: CP-18. The defect CP-18 fixed lay between the
provider's error and the refusal the control plane is told: `VmError::HypervisorLimit` was read as a
failed effect. The compiler asks for an arm for each new error, and nothing shows whether the choice was
meant.
Accept: one table in `mayfly-data`, from every error of the provider, the image store, the guest
transport and the launch to its answer (a refusal and its reason, or unknown), walked through the real
functions; a new error fails it until it has a row, and a wrong row fails it.

#### CP-29 A later listing settles an image that succeeded unheard
**Goes into CP-26** (2026-12-25), which settles every unknown outcome this way, a failed one included.
Nothing is left of it: it is done with CP-26's commit 4, and has no commit of its own. From CP-20's review.
Cites: ADR 0025, ADR 0087; DP-08; P7, P17; `mayfly_control::inbox`'s module docs.
A pull or a materialisation that succeeded, but whose answer was lost, stays of unknown outcome until a
listing of a **later session** shows it, so the image stays unusable on that host until mayfly or its data
plane restarts. The rule is there because a listing carries no order: one of the send's own session may
have been taken before the effect. A listing the control plane asked for is dated, though: the data plane
starts it after it receives the ask (`mayfly_control::inventories`, CP-06).
To check at intake: that a complete listing asked for after the outcome became unknown is proof enough
that what it shows is there, an eviction and a later pull's failed check included. Nothing asks for a
listing on a placement's account today: P19 watches attempts only.
Model: `formal/image_store.qnt`.
Accept: an unknown pull and an unknown materialisation are settled as succeeded, in the session that sent
them, by a complete listing asked for after they became unknown; such a listing is asked for without an
operator, paced as P19's; one taken before the effect settles nothing; one that does **not** show the
image never settles it as failed while the effect may still be running (a pull can outlast its deadline),
and what tells that it no longer runs is decided at intake; a restart is no longer needed.

#### CP-30 A host that keeps refusing a pool is tried ever less often
Built; from CP-20's review; before HW-03. Cites: ADR 0024; P5; CP-03F, CP-16, CP-18, CP-20. After a
refusal for want of room the host is held until a newer report (CP-03F). That paces a refused clone,
which leaves the host as it was. A refused start does not: its VM is deleted, the ledger changes, the
report of that ends the hold, and where the report shows room the next VM is cloned, refused and deleted
at once, for as long as it lasts. The breaker does not count refusals (CP-06, rule 1).
The rules, the orchestrator's choice (2026-12-24), not the owner's (`mayfly_control_domain::pace`):
- **A pool refused again on a host is held back there by time**, 30 s after the second refusal in a row,
  1 min after the third and 2 min after each one from the fourth, whatever newer reports say. The first
  refusal costs a report only, as before: one is usually a race;
- **per pool, not per host.** `insufficient_resources` and `capacity_unknown` both depend on the VM's
  size and guest OS (`tests/fixtures/refusals.txt`), and the attempt keeps no dimension. A pool with a
  big VM or a macOS guest so does not stop the others, which go on once the host has reported. If the
  whole host is short, each pool paces itself;
- **one try is one step.** What is started together is refused together, on both of its tries; only an
  attempt started since the last step lengthens the wait. Refusals that one pass reads have no order: they
  are one refusal, and a refused VM that is Prepared by then ends the pace before the others count;
- **one VM a try**, from the second refusal in a row on, where the wait by time begins too: one VM of the
  pool at a time is reserved and started there, until one became Prepared. A report that wrongly shows
  room for eight then costs one VM, not eight, to disprove. A single refusal does not limit the next try:
  it is often a race that the newer report settles, and must not serialize a pool behind a boot. The
  price is one more full round of VMs, once per incident;
- **what ends it**: a VM of the pool seen Prepared there that was started since the latest refused try, or
  refused in it and tried again; or 5 min without any hold, after which it is forgotten, so that a later
  hold for another pool's refusal does not bring it back. A report that shows new room does not, since
  each round of the loop brings one. The pace so adds at most 2 min after a refusal, well below the 5 min
  of CP-20's ask, because no report ends it. The host's hold for a report is separate: it may last longer,
  and another pool's refusal renews it;
- **memory only**: a restart begins the schedule again, two tries at once, both with
  every VM the report has room for, then 30 s; refusals of leases still live hold the host once more. A wall clock set back to before the refusal ends the wait, and one
  set back within it costs at most one more wait; until the clock is past the last pass again, only a kick
  runs a pass (CP-32).
While it is held back the pool offers GitHub no room on that host beyond its running VMs, and one VM more
while it is tried again; another host may take the job, and a reservation that waits is released by the
start grace.
Model: `formal/pace.qnt` (new, with its driver), since `formal/scheduling.qnt` has no
time. `triesAreFew` bounds a pool's refused tries in any time without a success, a restart or a quiet
pool.
Limits: nothing shows the hold yet (CP-21); a row of refusals is told from a quiet pool by the last pass
that saw the hold, so by up to a minute; the 5 min count from the end of the pool's own wait or of any
hold of the host for a report.
Tests: `mayfly-control-domain`'s
`src/pace.rs::should_wait_ever_longer_up_to_the_longest_when_each_try_is_refused`,
`should_wait_no_longer_when_a_known_attempt_is_refused_again`,
`should_take_one_step_when_a_known_and_a_new_attempt_are_refused_together`,
`should_begin_anew_when_the_pool_was_free_for_long`,
`should_hold_nothing_back_when_the_clock_is_set_back_before_the_refusal`,
`tests/reconcile.rs::should_hold_back_only_the_refused_pool_when_it_is_refused_again_soon`,
`should_reserve_elsewhere_when_a_pool_is_held_back_on_one_host`,
`should_try_one_vm_at_a_time_when_a_pool_was_refused_again`,
`should_try_the_pool_again_at_once_when_a_vm_that_was_tried_became_prepared`,
`should_not_forget_the_pace_when_the_host_was_held_for_long`,
`should_count_a_first_refusal_when_another_pool_was_refused_after_a_quiet_time`,
`should_read_the_same_when_refused_attempts_come_in_another_order`; `mayfly-control`'s
`tests/store/reconciler.rs::should_try_a_pool_ever_less_often_when_its_host_refuses_every_try` (eight
jobs: two rounds of eight VMs at once, then eight single VMs in 15 min; without the pace the loop has no pause at all);
`mayfly-conformance`'s `tests/pace.rs`.

#### CP-32 The reconciler measures time with a clock that is never set back
Open; from CP-30's review. Cites: ADR 0020; CP-30, CP-03. The pass memory (`paces`, `idle_since`,
`surplus_since`, the start grace's instants) and `Reconciler::next_due` compare readings of the wall
clock. After it is set back by an hour no timer pass is due for that hour, only kicked ones run, and a
window or a pace that is under way begins again; after it is set forward one ends early. All of it lives
in memory, so a monotonic clock, read through a port, can serve it; what is compared with an instant
from the journal stays on the wall clock.
Accept: a pass is due one interval after the last whatever the wall clock does, and a pace, a surplus
window and a start grace last as long as they say when it is set back or forward within them, each with
a test on a fake clock.

#### CP-33 A scale set is not told of prepared VMs that cannot be granted
Open; from OPS-01C's review, before HW-03. Cites: ADR 0029; dm §5.3, OD15; I07; CP-09. With
admission closed, a pool's `reported_max` and `deliverable` are its live, unquarantined leases
(`reportedMaxOf` in `formal/scheduling.qnt`, `capacity::plan`), prepared VMs among them. A closed
host gate (low disk, for one) or a paused pool grants none of them, so GitHub is told of runners
that will not be launched: a job assigned for one waits as long as the gate or the pause lasts. A
process's own closing (the floor not noted) already tells 0 and is not part of this.
The orchestrator's reading of OD15, not a new decision of the owner's: a prepared VM is not a live
runner. OD15 says a pause reports "live runners of the pool (no new offers)", and a VM with no
launched runner can take no job, so counting only activating, listening and busy attempts carries
out what was decided.
**Problem** (read in the code, not reproduced): after recovery, a listener's first poll of a run
can carry the capacity journaled by the run before, under a drain, safe mode and the process's own
closing, as the listener and the reconciler start side by side. After a process restart that is very
unlikely; after a lost session in the same process it is a real race.
Model first: `reportedMaxOf` and its invariants, then the planner.
Accept: under each closed gate and under a pause, a pool with a prepared VM and nothing running
tells GitHub of no runner it will not grant, with a model scenario and a planner test each. No
listener polls in a run before that run's first reconciler pass has completed, with a test that
holds the pass back; a failed pass does not hold the listener for good, which waits for the next
one that succeeds. (On GHES, lost acquisitions are also asked again while the mode is `Open`; GHES
is a non-goal.)

#### CP-34 A stop leaves no stream leased
Open; from CP-06's review. Cites: ADR 0031; plan §10; CP-06. On a stop, the breaker's and the
quarantine's consumers finish the event in hand and release its stream (`Consuming::run`,
`DeliveryWorker::stop`), and the other loops do not. The registration manager's turn is cut where it
stands (`consume_registrations`), so the stream in hand stays leased for up to 30 s and the next run
waits for it. The loop of the saga, the relay and the placement relay, and the job facts', finish the
whole turn instead, and leave the lease only when the stop's deadline (`SHUTDOWN_DEADLINE`) drops them in the
middle.
Accept: each of these loops leaves no lease on a stop, or the card says why one must (a mint may wait
minutes on GitHub), with a test like `should_leave_no_lease_when_cancelled_during_a_catch_up`; and a
stop takes no longer than before.

#### CP-35 An effect that did not begin costs no try
Open; the orchestrator's decision (2026-12-25), from OPS-01C's commits 5c. Cites: ADR 0025, ADR 0053; I10, I25;
CP-17 (a verification that never began), CP-25. Lands with OPS-01C's commits 6 to 8.
When the data plane cannot look at the Tart home of a stop's or delete's target, it does nothing and answers
`Unknown{listing_incomplete}` (OPS-01C, 5c). The try was counted when the directive was issued. The next complete
listing shows the VM, so the directive did not happen (`DirectiveObservedNotApplied`), and that try stays spent.
Two separate hangs of a disk within one cleanup so quarantine a finished VM (`delete_refused_repeatedly`), and it
holds its slot until an operator acts. "Not begun" says nothing about the VM.

**The rule.** An answer that proves nothing was done gives its try back. The outcome stays `Unknown` until an
observation ends it, as now (I10), and only then is the directive issued again.
**What proves it.** The reason does not, today: `listing_incomplete` is documented as "an earlier delivery may have
taken effect", and nothing stops a later adapter from answering it after an effect. So the answer says it itself,
additively: an optional `not_begun` on the protocol's `OutcomeUnknown`, absent meaning "not proven". The data plane
sets it where it knows: the look before the effect failed (`Stage::ReObserve`), or the port answered that it
touched nothing. The port gets a value of its own for that, apart from the ambiguous ones, so an effect that ran
and whose result could not be read (`deadline`, `process_lost`, `host_slept`, a home unread **after** `tart
delete` was tried) cannot be mistaken for it. Nor can one cut off by a restart: the adoption makes it `Unknown`
with nothing proven, and its try stays spent.
- The fact, the event `DirectiveOutcomeUnknown` and the pending state carry it as an optional field. An older
  control plane ignores it and spends the try, as today: later at the goal, never less safe, so one commit;
- `effect_failed` and `proof_mismatch` spend a try as before; the budget of 2, and that a quarantined VM is never
  deleted by itself, are unchanged. A refusal by the host (no room, safe mode, a stale epoch, the deadline)
  is CP-25's; whichever comes second uses the other's rule and pace;
- a stop inside quarantine gets its try back alike.
**The pace.** A retry needs a complete listing first, so a disk that hangs for hours issues nothing. One that
answers the listing and hangs at the look would go round with each listing, every 30 s. So the first retry
comes with the listing that settles the outcome, and those after it at P19's pace (2 minutes, doubling to 15),
counted from the first answer in a row that began nothing. An effect that began ends the row. The count comes from
the journal, so a restart does not start it again. `status` shows such a cleanup as waiting for the Tart folder.
**Clone, start and verification too.** Where their home was not read they answer `effect_failed` today, although
nothing was tried: that spends a try of the stage, and two retire the attempt (`stage_failed`). They answer
`Unknown` with `not_begun` instead, by the same rule and at the same pace:
- a clone or a start is settled by the next complete listing. No listing settles a verification, so it is issued
  again under a new directive id, as CP-17 asks one again that nobody answered;
- **the end of the attempt goes first**: once it is retired, nothing is issued again but its cleanup. A
  retirement is taken as soon as a listing settles the clone or the start; beside a verification **at once, when
  none of its questions ever began** (the orchestrator's decision): nothing reached the guest, so no outcome is
  unknown, and no listing would ever end the wait (ADR 0025's note, the orchestrator's reading, proposed);
- **a limit, accepted** (the orchestrator's decision): when one question began, or a restart left it open whether
  it did, and the folder is away from then on, CP-17's rule stays. The attempt waits for the folder: later
  questions do not count towards the giving up, and a retirement is not taken before an answer or the giving up.
  A question sent again after a restart counts although the guest may never have got it. Its VM could not be
  deleted before the folder is back either;
- **somebody has to ask for it.** The reconciler asks no attempt to retire that is still being prepared or
  activated (`RunnerStage::Preparing` and `Activating` in `reconcile.rs`), as both ended by themselves, within two
  tries. One that waits for its folder may stay there for ever. The case is told **by what the attempt waits for,
  not by its stage**: its latest directive began nothing, and none has begun since. The listing that gives its try
  back does not end the case, or a clone that goes round (home not seen, listing, wait, home not seen) could
  never be asked; a directive that begins does. A VM that merely takes long to prepare is never meant. Such an
  attempt is asked to retire
  - under a drain, of the host or the pool, at once. In `Activating` (prepared, granted, the fresh verification
    waits) too; one that holds a registration deregisters it first (I21);
  - when its image was replaced;
  - as surplus, after the hysteresis like any. `needed` is the jobs that no **other** runner covers, plus
    `min_prepared`; an attempt that waits in `Activating` is not among those runners. `spare` is the prepared VMs
    and the waiting attempts (of the current image, in either stage), less `needed`. Waiting ones go first, at
    most `spare`. Prepared ones go at most as many as today, and at most what is left of `spare`. So a ready VM is
    never retired in the place of a stuck one, whichever attempt id is higher.

  It is asked only when it can take the request (idle, or `neverAsked`). Each pass plans from the projections, so a
  request refused or lost comes again by itself, after a restart too. `formal/scheduling.qnt` lets an attempt
  without a runner retire at any time (`retireUnregistered`);
- **it goes on serving its job**, and stays the one under way in "one at a time" (CP-30; the orchestrator's
  decision). A new VM needs every folder read (`HomesProvider::clone_vm`), so another one for the same job would
  wait for the same disk. `status` and `doctor` say that the job waits for that folder;
- **a launch stays as it is** (the orchestrator's decision): with its home unread it is refused and retires the
  attempt. To launch again the data plane would have to keep a configuration, a credential, longer than ADR 0082
  allows, and a second launch is the one effect where a wrong "not begun" does harm.
**Not for a frame that may have run before.** `not_begun` speaks for the directive, not for one delivery of it.
The data plane says it only for the first delivery it saw in its own session, and never for one it cannot rule
out an earlier delivery of (a frame sent again after a restart or in a new session). Such an answer
proves nothing and spends its try.
**How it knows** (intake, 2026-12-25). The table of a session holds every directive the session received, and a
session is never entered twice (ADR 0042), so within one the first delivery is known. What it cannot know is an
earlier session, so the frame says it: an optional `issued_in`, the run epoch the directive was issued in, set by
the relay from the attempt's state (an adoption marks the pending directive as older; no new event). Only
`issued_in` equal to the session's epoch lets the data plane say `not_begun`. Absent, from an older control plane,
it says nothing. Both fields are written from protocol 1.8.
**What it waits for, in the journal.** `DirectiveOutcomeUnknown` has two optional fields: `not_begun`, also set for a
check that was refused before it began (CP-17: too late, safe mode, no room), and `folder_unseen`, set only from the
protocol's `not_begun`, so never without the first. Only `folder_unseen` makes `status` say "waits for its Tart
folder" and the plan count the attempt as waiting. Absent it says nothing.
**The row ends with a question that began.** A verification whose folder was away is asked again, that question begins
and the guest is silent: from its end on, as the data plane says or as its deadline shows (the saga's timer), the
attempt waits for the guest and no longer for the folder. Its outcome stays unknown since the first question
(`DirectiveOutcomeUnknown` with the old `since`, `not_begun` false), so no new event type. A listing that shows the
effect done after all (the clone exists, the VM stopped) ends the row too.
**What the operator sees.** An attempt that waits for its folder is left out of `status`'s list of effects the
provider cannot answer, of the gauge that counts them and of the `provider_cannot_answer` error: the provider was
asked nothing. `status`, `vm list` and `doctor` name the folder: the VM's own, or, when that one is read, those that are
not, since a clone, a start and a check need every folder read. The log says `tart_folder_unread` once for each folder
and run.
**The reason is not told.** `not_begun` says that a read before the effect failed, not why: a disk that is away, a
folder mayflyd's user may not read, a `tart` that is gone or answers in another shape, one other VM that does not
read. So every text names the folder and the possible reasons, and `tart list` to find out. The data plane logs its
own reason (`tart_read_failed`, each once a run). To carry it to the operator is CP-36.
**The same disk before the effect.** Also a failed `tart get` before an effect, or one that says "no such VM" while the
folder does not read, began nothing (one home or several). `tart set`, before a start, did write: it spends the try.
**A verification needs no try back**: its outcome stays `Unknown`, and asking again issues it without a new try
(CP-17). It only must stop answering `effect_failed` when its home was not read. Such a question is none of the
three after which the VM is given up, so a folder that stays away puts the giving up off without end. `status`,
`vm list` and the runbook say so: the verification waits for its Tart folder, and which one, and not that the VM
is given up after about 10 minutes.
**An older data plane** never sends the field, and keeps today's behaviour: its unread home spends a try, as
`effect_failed` or as an `Unknown` with nothing proven.
Model: `formal/lifecycle.qnt`. `replyHomeUnseen` is the answer that began nothing,
`observedNotApplied` the listing that ends it and gives the try back, and `aTryIsAnEffect` the invariant: a
directive costs a try exactly when its effect was begun or nobody can say that it was not (a ghost counts
them by the kind of each directive issued, and afresh at each progress, never from the attempt's own count), so
both budgets rest on effects. Scenarios `aHomeUnseenCostsNoTryTest`, `aHomeUnseenFailsNoStageTest`,
`anEffectCutOffSpendsItsTryTest`. Negative controls: `aTrySpentForNothingIsCaughtTest` (the code before: two hangs
quarantine), `aFailedEffectForgottenIsCaughtTest` (a delete that began and failed is retried for free) and
`notBegunOfAnOlderFrameIsCaughtTest` (the same of an effect an earlier session began). That "not begun" is never
said of a directive an earlier session may have had: `noDirectiveOfAnEarlierSessionIsSaidUnbegunTest`,
`norOneThatNoSessionIsKnownToHaveBegunTest`. The retirement: `aVerificationNeverAskedRetiresTest`,
`aVerificationNeverAskedHoldingARegistrationWaitsForItsRemovalTest`, `aVerificationAskedOnceWaitsTest`,
`aRetirementWaitsForTheListingOfACloneUnseenTest`, the invariant `onlyAnUnaskedVerificationIsDropped` and its
control `droppingAnAskedVerificationIsCaughtTest`. The question count: `aVerificationsHomeUnseenIsNoQuestionTest`,
`aHomeUnseenBeforeItWasRecordedSentIsNoQuestionTest`. A stop refused of a VM that had stopped by itself spends
its try (`aStopRefusedOfAStoppedVmSpendsItsTryTest`).
"Not begun" may come after the time ran out, when the outcome is unknown already: it gives the try back all the same
(`aHomeUnseenSaidLateCostsNoTryTest`), unless an earlier session may have begun the directive.
**A restart between the answer and the record that it was sent.** The next run sends the question again, so it is
really asked. The adoption therefore takes "never began" back for a read that was not recorded sent, in the model
(`adopted`, `aQuestionSentAgainAfterARestartCountsTest`) and in `evolve`. A journal already written folds to one
question more there. An older build does not count that question and asks once more before it gives the VM up:
later, never sooner, so one commit. A projection that stores the number of questions, or whether an attempt waits
for its folder, gets a new spec version: its old rows would keep the old number (`attempts` 9, `pending_effects` 4).
**What changes in `i13NoDuplicateClones`.** Its text stays; its ghost `clones` changes its meaning. It was "the
clones issued"; it is "the clones issued, less those that a listing ended and that in truth never began". What it
forbids is what it forbade: more clones that may have run than the budget has tries, or one under a second name.
Twenty hangs issue twenty directives, and none of them ran `tart clone`. The ghost takes a clone out only by what
happened (`begun`, `applied`), never by what the data plane said, so a wrong "not begun" does not hide one:
`aCloneThatBeganCountsWhateverWasSaidTest` (said to have begun nothing, it still counts, and the third is caught),
`aCloneSaidUnbegunTurnsUpTest` (it turns out to exist: the attempt takes it, and no second is cloned) and
`aCloneSaidUnbegunTurnsUpAfterTheSecondTest` (it turns up under the second: both count, one name). A clone that
lands late is always an earlier directive's (`onlyAnEarlierCloneLandsLateTest`).
**What reaches the new actions.** Of the four relations only `step` has `replyHomeUnseen` and `effectBegins`: for a
clone at step 2, its try back at step 3 and the next clone at step 4; for a delete, after a retirement before the
boot, at step 5 and the next one at step 7; for a start at step 4; for a verification at step 6, its attempt
retired at step 7 or asked again at step 8. A retirement of a running VM first exports its diagnostics, so its
stop and the delete after it lie beyond the 8 steps: scenarios and simulation only. `serveStep`, `activationStep` and
`giveUpStep` do not have them, but use actions this card changes, so all four are verified again.
The pace is time, which this model does not have: the Rust tests pin it.
Accept: two, and twenty, hangs within one cleanup leave the VM in cleanup, and it is deleted once the disk answers;
two effects that failed still quarantine, with any number of hangs between them; an effect cut off at its
deadline or by a restart spends its try. Hangs before a clone, a start or a verification retire nothing,
and the job runs once the disk answers. Under a drain, or when the job goes meanwhile, the attempt retires: at
once beside a verification that never began, else as soon as a listing settles the clone or start; also when the
daemon restarted in between, and without anybody asking twice. The same in `Activating`, its registration removed
first. With one question that began, or that a restart left open, before the folder went, it waits for the folder
(the limit). Under a drain a clone that goes round, home not seen after each listing, is retired too.
A preparation that takes longer than the hysteresis, with no job, is left alone. One single "home not seen" with
`min_prepared` = 1 retires nothing. One job and one attempt that waits for its folder in `Activating` retires nothing.
One stuck VM, no job and `min_prepared` = 0: it goes after the hysteresis. With one stuck and one ready VM and one
of them surplus, the stuck one goes, in both orders of their ids. A job whose attempt waits for its folder gets no
second VM, and `status` and `doctor` name the folder it waits for.
Tests: the domain's cases and matrix; the data plane's matrix for what sets `not_begun` and what never does; the
provider contract over several homes with one unread before, and one after, the delete was tried; the
directive loop over a disk that hangs for a day (a bounded count of directives and events, over a restart);
an answer without the field, as an older data plane sends it.

#### CP-36 An unread VM says why
CP-35 lets the data plane say that a read before an effect failed (`not_begun`), and every text then lists what may be
the reason. The data plane knows it and logs it (`tart_read_failed`); the operator should not have to look there.
- Protocol: an optional `not_begun_because` on `OutcomeUnknown`, only beside `not_begun`: `folder_unread`,
  `tart_missing`, `tart_refused`, `tart_unparseable`, `tart_timed_out`, `other_vm_unread`, and for a clone
  `base_in_use` and `lock_unusable` (CP-26). A code, never Tart's own
  words. A value an older control plane does not know leaves the answer readable: it is read as "no reason given". The
  next free protocol minor (1.8 is CP-35's, 1.9 CP-26's).
- Journal: an optional field of `DirectiveOutcomeUnknown`, which decides nothing: no retry, count or give-up reads it.
- `status`, `vm list` and `doctor` then say the one reason and what helps with it, and the list of reasons only when
  none is given. `waiting_vms` names a missing `tart` as that, not as a folder.
- `VmError::Unseen` carries the reason from the adapter; the contract case VP-20 checks it for each.
Accept: each reason from the fake `tart` to the text of `status`; an answer without the field, and one with an unknown
value, give today's text; the golden rows of 1.8 unchanged.

#### CP-38 A hanging clone holds up no other clone of its base
Open; before or together with CP-31's rule that a base named as open is not placed. The orchestrator's
card, from the review of CP-26's clone lock (2026-12-26). Cites: CP-26, ADR 0087 (the lock's amendment),
CP-04D. CP-26 gives the `tart clone` of a job's VM the exclusive lock of its base, so one that outlived its
run and hangs stops every new clone from that base, although a clone only reads it. With CP-31 the pool
stops altogether.
- A clone takes the lock shared (`LOCK_SH`), and keeps the base's `hold` and the run's turn, so within a run
  clones still go one after another and an eviction is not starved. A pull, a build, an eviction and recovery
  take it exclusive. An eviction answers `busy` until the last clone has ended.
- `Locks::left` does not name a base whose lock is only shared: what a listing shows of it is true. The check
  of lock files that name no folder tries shared too.
- `settle_each`: a start locks every base exclusively, `Ready` ones as well. When that is refused, it tries
  shared: if that works and the base is `Ready` or `Quarantined`, there is nothing to settle and the base must
  not wait as open.
- The same VM name: after a restart a clone is settled as not applied and issued again under the same name,
  beside its own leftover. When the exclusive lock is not free and the base's `clones` holds this name without
  an instance id, the answer is `Unseen` (not begun). Clones under other names go on.
- A shared holder clears the process id in the file and notes none, as several may share it. `status` says "a
  clone that an earlier mayflyd started". The runbook: `lsof <the base's .lock file>`, as mayflyd's user, names
  the process exactly.
- Limit, by our reading of Tart and for HW-01 to confirm: a clone checks names under a lock of the whole
  folder, so one that is stuck there stops every clone, whatever mayfly does.
Accept: two leftover clones at once: a new clone goes through, an eviction answers `busy`, and runs once the
last has ended; `left` names an exclusive holder and not a shared one; the start's case through `recover()`;
the same name answered `Unseen` and another cloned; `status`' words.

#### CP-17 A launch nobody answers does not hold its slot for good
Built: the launch (17A), and a verification or an export of diagnostics, asked again and, for a
verification, given up in the end (17B). Found in CP-06's review; before HW-03. Cites: ADR 0025 (its
amendment of 2026-12-25, and its note of that day, proposed); I10, I20, I21; plan §6, §10; CP-06's rule 5.
What was wrong, read in the code on 2026-12-23: a launch that was sent and is unanswered at a restart
(`decide_adopt`) or past its deadline (`RecordDirectiveTimeout`) is `Unknown`. Nothing sends it again, no
listing settles it, and beside it the attempt refused every retirement. So it held its slot until
someone removed its VM, which then counted as a failure of the image, and with one job waiting no
other VM was started for it: the reconciler counted the attempt as that job's runner.

**17A, the launch, as built** (the orchestrator's decisions, with an advisor, 2026-12-25). GitHub knows whether
a runner lives, and ADR 0025 names its runner state among the observations:
- an unanswered launch is presumed leaked like one answered unknown (P13), and its runner removed by the
  journaled id. The request for the retirement, or its withdrawal, leaves the launch pending and `Unknown`;
- GitHub's answer to that removal, "gone", is recorded as an observation (`Fact::RunnerRemoved`), and only
  it lets the attempt retire. `ConfirmRetirement`, a command, stays refused: were it enough, an outcome
  would leave `Unknown` by a command, which I10 forbids. No event says that the launch failed or took
  effect, and there is no new event, field or protocol message: an older build goes on waiting;
- busy withdraws the request and it is asked again as for any leaked runner (after 5 minutes, at once
  when the job ends, and by a new run). **Only that answer protects a job there**: the attempt binds none
  while its launch is unknown;
- the runner's exit, seen under an unanswered launch, settles it: a runner that ended was started. It was
  refused before, and lost: the inbox acks what it refuses, and the data plane reports an exit once in a
  session;
- the reconciler no longer counts such an attempt as a waiting job's runner, so the job gets another VM
  at once where the pool and the host have room, else once the slot is free. One whose **verification**
  is unanswered still counts, until it is given up (17B): a job whose verifications hang holds one VM at a
  time, not the whole pool;
- `mayfly vm list`, and `mayfly status` from 15 minutes on, say what such a launch waits for: GitHub not
  asked yet, asked and no answer, busy with a job, or asked again after busy, and each time not to remove
  the VM, since a job may be running in it. The runbook says the same;
- the breaker counts it once by the owner's rule 5 of CP-06, whether its deadline passed or a restart cut
  it off, when it retires with no job known. One answered after all does not count; its runner's exit,
  which settles it with no job known, is no such answer.

**Open, for the owner: a restart can close a pool whose image is fine.** Rule 5 counts a launch that a
restart cut off. When `mayflyd` dies (or the Mac does) with three launches of one image under way, all
three count once their runners are removed, and the breaker trips at its default of three. Such a failure
is dated when its attempt retires, not when the launch was cut off: after a long GitHub outage, launches
from far apart retire together and count as close together. A Mac runs at
most two macOS guests, so there it takes two such restarts within 30 minutes; Linux guests can do it in
one. The pool then starts no VM of that image, though nothing is wrong with it: its jobs wait. `mayfly
doctor` warns `tripped in <pool>: mayfly pool reset-breaker <pool> once fixed`, without saying that a
restart caused it, and the operator has to run that command. The alternative is not to count a launch
that a restart cut off, only one whose deadline passed; its cost is that an image whose launch brings
`mayflyd` or the Mac down each time would be tried for ever. Not built.

**Assumed, for HW-02 to check:** that a config whose runner GitHub removed, or answers 404 for, can start
no runner afterwards. If it can, a slow guest could still register after "gone", take a job and lose its
VM. The same is assumed of every presumed leak (P13).
**Cost, accepted:** a healthy runner whose launch only lost its answer is removed when it is idle, and its VM
with it; the job gets another. Nothing asks the guest first.
Model: `formal/lifecycle.qnt` (`removalAnswered`, `launchUnanswered`; the controls
`droppingAnUnansweredLaunchIsFlaggedTest`, `retiringAnUnansweredLaunchUnaskedIsFlaggedTest`),
`formal/registration.qnt` (`unansweredLaunchsJobIsNeverStoppedTest`) and `formal/breaker.qnt`
(`launchUnanswered`, `launchCutOff`, `launchesCutOffByARestartTripTest`, `aLaunchCutOffWithAJobKnownDoesNotCountTest`,
`anUnansweredLaunchIsNotRetiredByItsStoppedVmTest`, `aCutOffLaunchIsNotRetiredByItsStoppedVmTest`; the
control `ignoringAnUnansweredLaunchIsCaughtTest`).
Pinned by `mayfly-control-domain`'s
`tests/attempt/lifecycle.rs::should_retire_an_unanswered_launch_only_on_the_removals_answer_when_a_retirement_waits`,
`should_keep_an_unanswered_launch_pending_when_github_answers_busy_again_and_again`,
`should_wait_for_github_when_the_vm_of_an_unanswered_launch_is_seen_stopped`,
`should_settle_an_unanswered_launch_when_its_runner_is_seen_exiting`,
`should_keep_the_retirement_of_an_unanswered_launch_when_the_daemon_restarts_again`,
`tests/attempt/failures.rs::should_count_an_unanswered_launch_once_retired_when_no_job_is_known`,
`should_count_a_launch_a_restart_cut_off_when_nothing_answered_it`,
`tests/reconcile.rs::should_start_another_vm_when_the_launch_for_the_only_job_is_unanswered`,
`should_give_a_job_one_vm_when_every_verification_hangs`; `mayfly-composition`'s
`src/operator/status.rs::should_say_what_an_unanswered_launch_waits_for_when_its_removal_stands_anywhere`; `mayfly-control`'s
`tests/store/breaker.rs::should_trip_at_the_third_launch_when_restarts_cut_them_off_and_no_job_is_known`,
`tests/store/registration/job_end.rs::should_never_stop_an_unanswered_launchs_runner_when_its_job_runs_and_github_keeps_answering_busy`,
`should_retire_an_unanswered_launch_across_restarts_when_github_answers_only_in_the_last_run`; and under
`mayflyd`, killed during a launch,
`tests/daemon.rs::should_give_the_waiting_job_another_vm_when_mayflyd_dies_during_the_launch_for_it`,
`should_never_stop_the_vm_when_a_job_runs_on_a_launch_that_mayflyd_never_saw_answered`.

**17B, the reads, as built** (the orchestrator's decisions, 2026-12-25). `VerifyGuest` and
`ExportDiagnostics` are not settled by a listing either, but both only read the guest: asked twice, they do
nothing twice (an export writes its one file again).
- One of unknown outcome is issued again as a new directive (`AskAgain`, a `DirectiveIssued` as any), at
  P19's pace (2 minutes, doubling to 15), and never before the last one's deadline and the reply grace are
  over: an export without end, a verification three times in all (below). When the last one was asked is read
  from its deadline in the journal, so a new run asks no sooner and no later;
- its outcome stays `Unknown` since the same instant until the answer to the last question, so I10 holds as
  it stands, and the alert and its age go on. No try of the stage is spent. An answer to an earlier question
  is stale, as any for a directive no longer pending. I13 gains this one exception: a read nobody answered
  is replaced by the same read;
- a launch is never asked again: it could start a second runner. Nor a clone, a start, a stop or a delete,
  which a listing settles.

**A question that never began settles nothing.** The data plane can refuse a later question before it begins
(`deadline_expired`, when other work held its places past the deadline; `stale_epoch`, `safe_mode`,
`insufficient_resources` are read alike). For a verification nobody answered that is no answer: its outcome stays
`Unknown`, no try is spent, it is asked again at the pace, and it does not count towards giving up (`not_begun` of
`DirectiveOutcomeUnknown`, a new optional field). `effect_failed` stays an answer and spends a try: `tart get`
failed, the VM is not there, or the call did not start. Two of those still retire the VM (`stage_failed`). A
refused export stays lost, whatever the reason: its stop waits for it.
**What this does for an export:** one from a guest that hangs is `lost`. The call into the guest gets the smaller
of 90 s and what is left of the directive's 120 s less 30 s (`GUEST_DEADLINES`, `ANSWER_MARGIN`; it had 120 s
like its directive, and the late "lost" was dropped). So the data plane answers each export it starts, with the
file or with "lost", however long that waited for a place. With less than 5 s for the call it is lost without
one, and past its deadline it is refused, which is lost too. What still leaves one unknown is an answer lost on
the way, a restart, or a wait so long that the next asking replaced it; asking again ends that. So diagnostics
need no rule for giving up. The 30 s are for reaching the data plane, reaping the hung call, and writing up to
8 MiB; nothing else runs inside the directive.
**A verification nobody answers is given up** (a commit of its own). The owner decided it on 2026-12-25: a VM
that does not answer mayfly's check before the launch, even after repeated questions, is given up and deleted,
with proof that it is mayfly's own. This changes ADR 0025's decision 5 and P19's "the slot stays held" for this
case only; a launch, a stop, a delete and a quarantined VM keep their rules. The rest is the orchestrator's:
- **after three questions** that were carried out and stayed unanswered, the first and two more at the pace.
  Usually about 6 minutes after the first one ran out. Four were planned at first. But a pool that runs one VM at
  a time would then have needed about 14 minutes for each hung VM, beside the delete, the clone and the boot, and
  three failures would hardly ever have fallen within the breaker's 30 minutes; with three it is about 10. One the data plane
  refused before it began does not count; one a restart cut off counts if it was sent. The number is counted from
  the journal;
- the watch issues `GiveUpVerification`, which records `VerificationGivenUp{questions}` and retires the attempt as
  `stage_failed`, whatever is left of the stage's budget. The stop and the delete follow with the full proof,
  re-observed right before, and if one of them goes unanswered, its own rules hold, quarantine included. An attempt
  that holds a registration retires once GitHub answered its removal (I21), as any stage that fails for good;
- **how the verification ended stays unknown**: giving up is a decision about the attempt and no claim that the
  check failed (I10). An answer that comes later is stale, and no launch can follow, since the attempt retires and
  its config, if it had one, is orphaned already;
- the job that waits gets another VM the usual way, once the reconciler sees the attempt retire;
- `mayfly status` and `mayfly vm list` say before how often mayfly asked how many checks never
  began, and that it gives up after the third, and afterwards that it did and why (`silent_guests` of the
  status, additive). `provider_limited` has a note of its own for such a VM. The runbook has a section.

**The breaker** counts a VM given up once (P15), under the stage it hung in, and never a second time for what
becomes of its VM. It also counts a VM **seen stopped** while its verification is unanswered, once a question ran
out of time in the session the stop was seen in: a guest that hangs and then shuts itself down at each boot was
otherwise started without end. The orchestrator's choice, on the reviewer's suggestion. So **one `tart stop` by hand on
a VM that hangs is one failure of three**: the two look the same. What ran out before a restart of mayfly or of the
Mac does not count, since the restart explains the silence and the stop. *Known gap:* asked again after the restart,
the first question is known to have run out only when the next one is asked, up to 4 minutes later at the first
instants, 15 at the last; a VM that stops in between is not counted, though it hung. That needs a restart each
time, so a broken image cannot go round that way. The same holds for a question asked after one that never began.
A question whose time ran out and that turns out never to have begun is taken back, so a VM stopped before any
question began does not count.
*Limit:* questions that never begin in every round, or a Mac that needs more than about 4 minutes to delete a VM and
start the next, put three failures more than 30 minutes apart in a pool that runs one VM at a time; then the breaker
does not trip. The runbook says so.
**A VM seen stopped makes the question pointless** (a commit of its own, the reviewer's L4). A complete listing
that shows our VM stopped while its verification is unanswered retires the attempt (`vm_stopped`): the guest of a
stopped VM never answers. That is an observation, as I10 asks, and no giving up; how the verification ended stays
unknown. A report of the stop from the data plane itself would do the same, but nothing sends one yet, so it takes
the next complete listing (every 30 s). The VM is then deleted with the usual proof, re-observed right before. So
`tart stop` on a VM that hangs, or a restart of the Mac, gives its slot back. Asked on instead, the stopped VM
would answer "no agent" and be quarantined.
- *A listing older than the VM's start* cannot say it: the data plane discards a listing that a start overlapped,
  and one sent before it arrives before `vm_booted`. *Another VM under the name* quarantines, as before;
- *in flight*, the stop is recorded only, and the next listing after the timeout is read again;
- *started again by hand* right after: the attempt retires all the same, and the delete re-observes its VM;
- *a suspended VM* should read as not running, and is then retired and deleted, as a prepared one already is.
  Expected, not checked: what real Tart reports while a VM starts, stops or is suspended belongs to HW-01;
- *a restart of the Mac* is tested as a restart of mayfly whose first listing shows the VM stopped, not on a Mac;
- *the breaker* counts it only if a question ran out in the same session (below);
- *an answer that comes late* is stale. An export needs none of this: its own answer comes, and nothing waits
  for a stopped guest longer than the call.
Pinned by `should_retire_when_the_vm_of_an_unanswered_verification_is_seen_stopped` (`tests/attempt/lifecycle.rs`)
and `should_give_the_slot_back_when_the_stopped_vm_of_an_unanswered_verification_is_listed`
(`tests/store/unknown.rs`), `should_retire_at_recovery_when_the_vm_of_a_verification_sent_before_the_crash_stopped`
(`tests/store/recovery.rs`); model `stoppedVmListed` (`aStoppedVmEndsItsUnansweredVerificationTest`,
`aStopSeenBeforeTheTimeoutIsReadFromTheNextListingTest`, `anotherVmIsNoStoppedVmTest`).

**After the first release** a change like this ships as prepare, then activate: an older build reads a question
asked again as one more try in flight, so after a downgrade the budget looks spent and the alert's age restarts;
and it does not know `verification_given_up` at all. Before it, one commit is enough.
Model of giving up: `formal/lifecycle.qnt` (`giveUp`, the relation `giveUpStep`, `givenUpOnlyUnanswered`; the
controls `givingUpALaunchIsCaughtTest`, `givingUpAfterTwoQuestionsIsCaughtTest`,
`countingAQuestionThatNeverBeganIsCaughtTest`, `aLaunchAfterGivingUpIsCaughtTest`;
`countingItOnceRecordedSentIsCaughtTest`; `aNewVerificationIsAskedFromTheStartTest`; and, for the VM seen stopped,
`retiringOnAStopWhileTheAnswerMayComeIsCaughtTest`) and `formal/breaker.qnt` (`verifyTimesOut`, `verifyCutOff`,
`givesUp`; `guestsThatHangAndStopTripTest`, `aRestartThatStopsTheVmsDoesNotCountTest`,
`aGuestThatHangsAfterTheRestartCountsTest`, `aGuestThatAnsweredLateDoesNotCountTest`,
`aGuestGivenUpCountsOnceTest`; the controls `ignoringAHungGuestThatStopsIsCaughtTest`,
`countingAStopARestartExplainsIsCaughtTest`, `ignoringAGuestGivenUpIsCaughtTest`). Pinned by
`mayfly-control-domain`'s `tests/attempt/giving_up.rs::should_count_only_the_questions_that_began_when_a_guest_never_answers`,
`should_not_count_a_question_that_never_began_when_it_is_recorded_sent_afterwards`,
`should_retire_without_an_outcome_when_the_last_question_went_unanswered`,
`should_wait_for_the_removal_when_the_attempt_given_up_holds_a_registration`,
`should_refuse_to_give_up_when_anything_else_than_a_spent_verification_is_pending`,
`tests/attempt/failures.rs::should_count_a_guest_given_up_once_when_its_attempt_retires`,
`should_count_a_hung_guest_seen_stopped_when_its_time_ran_out_in_the_session`,
`should_count_nothing_when_no_question_to_the_stopped_guest_began`,
`should_count_nothing_when_a_restart_explains_the_silence_and_the_stop`; `mayfly-control`'s
`tests/store/unknown.rs::should_give_the_vm_up_after_the_third_question_when_the_guest_never_answers` (to the
delete), `should_give_a_vm_up_at_the_same_pace_when_mayfly_restarts_in_between`,
`should_give_up_once_when_two_workers_try`; `mayfly-composition`'s
`src/attention.rs::should_give_a_silent_guest_up_when_its_last_question_ran_out`,
`should_trip_the_breaker_at_the_third_hung_guest_when_the_pool_runs_one_vm` (the number, with the real pace,
deadlines and grace), `should_name_a_refusal_once_when_it_is_met_at_every_turn` and
`src/operator/status.rs::should_say_what_becomes_of_a_vm_when_its_guest_does_not_answer`.
Model of asking again: `formal/lifecycle.qnt` (`askAgain`, `replyNotBegun`; `anUnansweredVerificationIsAskedAgainTest`,
`aVerificationThatNeverBeganIsAskedAgainTest`, `anUnansweredExportIsAskedAgainTest`; the controls
`askingALaunchAgainIsCaughtTest` and `aVerificationThatNeverBeganReadAsAnAnswerIsCaughtTest`).
Pinned by `mayfly-control-domain`'s
`tests/attempt/lifecycle.rs::should_ask_a_read_again_when_nobody_answers_it`,
`should_refuse_to_ask_again_when_it_is_no_read_or_its_answer_may_still_come`,
`should_keep_an_unanswered_verification_unknown_when_a_later_one_never_began`; `mayfly-control`'s
`tests/store/unknown.rs::should_ask_an_export_again_for_ever_when_nobody_answers` (a day, with a
restart), `should_name_a_read_until_it_was_asked_again_when_a_pass_could_not`,
`tests/store/link_sink.rs::should_send_a_read_asked_again_with_a_fresh_deadline_when_nobody_answered_it`; and
`mayfly-composition`'s `src/attention.rs::should_issue_a_read_again_once_an_instant_when_it_is_due`, and for the
hanging export `tests/directive_loop/main.rs::should_stop_and_delete_the_vm_when_its_export_hangs` (the
VM goes, through both planes; it fails when a call may last 150 s, not at 120 s, where both ends fall together),
`src/daemon.rs::should_end_each_read_of_a_guest_before_its_directive_when_the_guest_hangs` (the 60 and 90 s
themselves), `mayfly-data`'s `tests/executor/effects.rs::should_answer_an_export_in_time_when_it_waited_for_a_place`
(60 s of waiting) and `should_lose_an_export_without_asking_the_guest_when_too_little_time_is_left`, and
`mayfly-adapter-tart`'s
`tests/tart/guest.rs::should_give_the_guest_up_when_an_export_has_less_time_than_the_transports_bound`. Not run
under `mayflyd` with a hanging guest: the first asking comes after more than four minutes.

#### CP-18 One table of every refusal reason
Built. One of the four guardrails the owner agreed to (2026-12-23). Cites:
ADRs 0024, 0025, 0066; I33; CP-06's rules 1 and 2; CP-03F. What follows from a refusal is decided in
several places, each with a `match` of its own: the inbox maps the protocol's reason to the attempt's
(`mayfly_control::inbox::refusal`), the attempt decides on quarantine, retry and cleanup
(`attempt/decide.rs`), the breaker on what counts (`pool/failures.rs`), the reconciler on the hold.
Each is exhaustive, so the compiler asks for an arm, but not for one that agrees with the others.
One table: each reason of `mayfly_protocol::RefusalReason` and of the attempt's own `RefusalReason`,
with what it is read as, whether it counts for the breaker, whether it spends the retry budget, what
it does to a cleanup and whether it holds the host.
It names the merges of its day, which lose the cause (CP-23 split two of them): `deadline_expired` (nothing was tried) becomes
`effect_failed`, and so do the hypervisor's refusal of a macOS guest and a launch whose config the data
plane no longer holds, already merged in the data plane, so all three count as failures of the image;
`capacity_unknown` becomes `insufficient_resources`, and `protected_target` becomes `proof_mismatch`.
Splitting one that crosses the link needs a protocol value and two releases (`doc/event-store.md` §6);
the card proposes which, the owner decides what then counts.
Accept: a test walks every reason through the real functions and compares each with its row; a new
reason in either enum fails it until its row is filled in; the test's own test shows that a wrong
row fails; CP-06's limits point at the table.

As built (CP-18): the table is `crates/mayfly-control/tests/fixtures/refusals.txt`. The walk,
`mayfly-control`'s
`tests/store/refusals.rs::should_do_what_the_table_says_when_each_reason_is_walked_through_the_code`,
drives an attempt to every directive that can be refused, refuses it until nothing more is sent, and
reads the outcome from `inbox::refusal`, the attempt's `decide`, the saga's `next_step`,
`pool::first_failure` and a reconciler's pass. It takes the reasons from serde's own list of each
enum's variants, so a new one fails until it has a row. The table's own test
(`should_name_the_row_when_a_cell_is_wrong_or_a_row_is_missing_or_unknown`) changes every cell,
leaves out every row and adds one. What the data plane merges is written in the table's text, not
walked: the control plane's tests may not see that plane.
**The hypervisor's refusal of a macOS guest no longer counts.** The host turned the try down, which the
owner's rule 1 of CP-06 (a try the host turned down does not count) is read as covering. The start is answered `insufficient_resources{macos_guests}`, a
value every build reads, so it is one release. Not counting alone would have cloned and deleted
without end, so the ledger remembers the refusal (`Ledger::remember_hypervisor_refusal`), reports
`hypervisor_limit` and admits no macOS guest, and CP-16 places none; the daemon logs the WARNING
`hypervisor_refused_macos_guest` each time it begins. It is forgotten when a macOS guest
is seen to end, and after 5 min (`HYPERVISOR_RETRY`): the guest that took the place may be one
mayfly cannot list. A limit nobody lifts so costs one clone each 5 min, and Linux VMs start all along.
A refusal of a VM that is not macOS stays `effect_failed` and counts, since that limit does not speak
of it. Pinned over both planes by `mayfly-composition`'s
`tests/directive_loop/pressure.rs::should_place_no_other_macos_vm_until_a_guest_ends_when_the_hypervisor_refused_one`,
and by `mayfly-data`'s
`tests/executor/main.rs::should_try_a_macos_start_again_when_the_hypervisors_refusal_lapsed`.
Limits: the wording Tart prints for this limit is matched as its source has it, to be checked on a Mac
(HW-01). The refusal is read as the host's only for the start of a VM, not for preparing a macOS base
(CP-27). The table speaks of an attempt's directives, not of image placements (CP-26), and what the
data plane makes of its own errors is not enforced (CP-28).
What the card was to propose is decided by the orchestrator with an advisor (2026-12-24), as readings
of the owner's rules in CP-06, not as decisions of the owner's; until each is built, the table shows
today's behaviour: a passed deadline and a launch whose config is gone (CP-23), a VM found gone after
its job (CP-24), a cleanup the host declined (CP-25).

#### DP-01 Data-plane executor and observer
Cites: plan §3.1, §8.1, §9; ADR 0024. `mayfly-data`: ports `VmProvider`, `ImageStore`,
`GuestTransport`, `HostProbe`; executor applying the KER-08 FSM with per-directive deadlines and
bounded concurrency; the resource ledger fed by inventory and probes, refusing what does not fit
and emitting `CapacityReported` on handshake, change and request; inventory observer emitting
`Inventory`/`InventoryIncomplete`; in-memory fake provider with scripted faults in the data-plane
test kit (ADR 0019).
Accept: component tests: duplicate directive executes once; ambiguous provider error → `Unknown`;
restart rebuilds ledger and inventory from observation; an over-allocating CP is refused (I33).
Note (KER-08 review): `Ledger::apply_inventory` treats a complete listing as the truth and drops
every VM absent from it, so the executor serialises inventory listing against VM effects (a
listing that overlapped an effect is discarded, never applied); `HostProbe::foreign` counts only
non-`mf-*` VMs, since the ledger counts malformed `mf-*` VMs itself from the inventory.
Note (DEC-04F): the re-observation before a `StopVm`/`DeleteVm` passes the provider's
`Inventory` (complete or not) to `DataPlane::reobserved`, which reads absence itself (ADR 0053's
notes); the executor never builds an "absent" answer of its own.

#### DP-02 In-process link and link contract suite
Cites: plan §3.3. `mayfly-adapter-link::inproc` with bounded channels and serde round-trip; the
**link contract suite** (handshake, version refusal, at-least-once, ordering not assumed,
backpressure, close semantics) in the shared test kit (ADR 0019) as factory-parameterised functions.
Accept: suite green on inproc.

#### DP-03 `mayfly-fake-tart`
Cites: ver §7, D11. A `tart`-compatible CLI (`clone`, `run`, `ip`, `list --format json`, `stop`,
`delete`, `exec`, `--version`) over a state directory, with a fault file (delay, hang, fail before
or after effect, crash) read per invocation. Independent of production crates.
Accept: its own tests; architecture rule shows no production edge.

#### DP-04 Process runner, per-VM shim and Tart adapter
Cites: plan §8.2, D12; ADRs 0026, 0037, 0039. Process runner (argv, env allowlist, deadline,
process-group kill, bounded output, redaction; `TART_NO_AUTO_PRUNE` on every call); the
`mayfly vm-shim` subcommand (`setsid`, `tart run` as its child, stdio to bounded files never a
pipe, own lock, atomic `exit.json`) and re-adoption inputs; stop only by `tart stop`; clone only
from a local base, then `tart set --random-mac` and MAC read-back; Tart commands with version
probe, JSON parsing against version-pinned fixtures; inventory `Incomplete` on any parse or exit
failure; `HypervisorLimitHit`. **VmProvider contract suite** run against the in-memory fake, the
fake-tart binary, and (gated by `MAYFLY_REAL_TART_HOME`, macOS only, run by HW-01X's `cargo xtask
hw01`) real Tart.
Note (DP-01 review): the executor never drops an effect's future (`mayfly-data::ports`): each
call carries the adapter's own deadline and its future completes, `Ambiguous(Deadline)` at worst,
only once what it started is stopped and reaped; a `start` returns only once its shim is settled,
since `tart run` is never signalled (ADR 0037) and no `Drop` can run `tart stop`. `clone_vm`
onto an existing name and `start` of a running VM fail `Definite`, as Tart does.
Accept: contract green on both fakes; hang → deadline → `Ambiguous` + re-inspect; a daemon killed
and restarted re-adopts a running VM through its shim (F48 at integration level); no signal is ever
sent to `tart run`.
SEC-02 (ADR 0058): every child is built with a cleared environment plus an explicit allowlist
(`ARCH-child-environment`), so no `env:` secret of the daemon reaches `tart` or the shim; the
`VmProvider` contract reuses `mayfly-testkit-shared::child_env` for an EX-04-style case.

#### DP-05 Guest transport and runner launcher
Cites: plan §8.3, D13; ADR 0038. `tart exec` transport only (no SSH): nonce verification
(`VerifyGuest`), typed bounded claims, the fixed launcher contract with the JIT config over
`tart exec -i` stdin after the lock-PID = shim-child and instance-id checks, launcher status file
for runner exit after a restart, diagnostics export bounded and redacted. fake-tart `exec` emulates
a guest whose runner "runs a job" per its fault file.
Accept: secret never appears in argv/env/log (the fake's recorded invocations); a foreign lock PID
or a changed MAC refuses delivery (F39); `UncheckedLockTransport` fails the contract.
SEC-02 (ADR 0058): `tart exec` children get a cleared environment plus an explicit allowlist
(`ARCH-child-environment`); the `GuestTransport` contract adds the `child_env` probe.
Decided (DP-05, ADR 0082, accepted by the owner 2026-11-11): the data plane takes the JIT config
by handle from an in-memory `LaunchStore`, bound to its VM, instance id and deadline, which the
link's data-plane end fills (still to be wired, RT-02); `LaunchRunner` carries the recorded
instance id from protocol 1.3; the launch exec holds a MAC handshake before the config; the
empty `mayfly-adapter-guest` crate is removed. The launcher's contract and Tart's run lock
(`vms/<vm>/config.json`, `F_GETLK`) are pending HW-01 on real Tart (`cargo xtask hw01`, HW-01X).

#### DP-06 Host resource probes
Cites: plan §9; ADR 0024. Disk free for the provider's home, available memory, boot id, clock gap
(wake), `#[cfg]` per OS, via an allowed crate (decide `rustix`/`sysinfo` in the commit; no
`unsafe`); readings feed the resource ledger, never the CP directly.
Accept: Linux test; macOS compiles in CI.

#### DP-07 Image cache directives and `ImageStore` port
Cites: dm §6.7, §9.3; ADR 0039. `ImageStore` (pull by digest, re-hash, materialise a base named by
digest and runner version through boot-once and runner install via `tart exec`, evict an
unreferenced base, list bases) with its contract suite on the fake and fake-tart; base deletion
refused by identity; single-flight pull per host.
Accept: contract green on fake and fake-tart; `TagPullStore` and `BaseEvictingStore` fail it.
Note (DP-04 review): `TartProvider::clone_vm` checks only that the base is a local Tart VM named
`mfb-…` (`tart get`), not that the service owns it (ADR 0039: "local, service-owned"); the record
of which bases this deployment materialised is DP-07's, and so is the check that `CloneVm` names
one of them. DP-06/DP-07 also decide how a base listed by `tart list` is counted, so its disk is
not counted twice (once as an image base, once as a stopped VM in the inventory).
Note (DP-06): the host probe's foreign use (`mayfly_data_domain::foreign_use`) skips every
`mfb-*` name, leaving bases to the image store's listing, so `ImageStore::list` must name every
`mfb-*` VM the provider lists (one it leaves out is counted nowhere), with its disk.
As built (DP-07, ADR 0087, revised after the owner's review): mayfly owns a private
`TART_HOME` checked at start-up with its ancestors (root and the daemon's user are trusted, nobody
else may write there); a durable registry of bases (`mayfly-adapter-tart::bases`: `base_id`, full
source digest, Tart and runner versions, recipe, state, file identity, final fingerprint, MAC as a
secondary check, clone references and intents) fails closed and is never rediscovered by name;
each base moves Reserved → Cloning → Customizing → Verifying → Ready → Retiring (+ Quarantined),
each state written before its step, with crash recovery by observation; `TartProvider::clone_vm`
clones only from Ready after revalidation (VP-17), and eviction protects mayfly's own clones only
(no Tart lineage), and never deletes a Quarantined base. Every image is verified from its raw
manifest fetched by digest over HTTPS with a size cap,
never Tart's cached copy (re-serialized by 2.28.0, as served by 2.41.1, unchecked by both): the layout (disk v2 only), config and NVRAM
against their descriptors, every disk chunk against its uncompressed digest, on the cache and
again on the fresh clone before its first boot; one retry, then refused. Signature policy is
recorded per source and `required` refused until SIG-01. `list` names only Ready bases that pass
the clone proof; every other `mfb-*` VM is counted by the inventory (DP-06F). Model:
`formal/image_store.qnt` (driver: VER-08). A drift is answered `effect_failed`;
`ImageDriftDetected` needs a protocol observation.
Note (DP-07F): the start-up check refused every symlink on the path, and macOS reaches `/var`,
`/tmp` and `/etc` through root's links into `/private`, so it refused every temporary directory
and every deployment under them (the macOS CI job, red since DP-07). `verify::check_path` now
walks the path from `/`: a link on the way is followed only when root or the daemon's user owns
it, in a directory that passes the ancestor rule, with no `.` or `..` in its target and at most
`verify::MAX_LINKS` followed, and its target is walked by the same rules; `TART_HOME` and the
registry's directory are still never links. The daemon keeps the configured path (every link and
directory on it is writable only by trusted users, so its resolution cannot change outside the
trust model; a later canonical path would be a second, unchecked resolution). The secrets walk
(`mayfly-adapter-secrets::path`) already followed only trusted links but let the kernel resolve
their targets; it now walks a target's components too. The tart tests reach their tempdirs
through a link (`support::LinkedDir`), so Linux CI catches a check that refuses one. Pinned by
`tests/tart/images.rs::should_follow_only_trusted_links_when_checking_a_private_directory` and
`tests/contract.rs::should_check_every_directory_a_trusted_link_leads_through_when_walking_to_a_secret`.
As built (HW-01X): the runner packages are pinned per version and platform
(`ImageConfig::runners`: version → `linux-arm64` / `osx-arm64` → SHA-256), because the runner
ships one package per platform; the image's guest OS (its cached `config.json`) selects the pin
before anything is created, and a platform with no pin is refused `Definite` (pinned by
`tests/tart/images.rs::should_pick_the_pin_of_the_image_guest_when_a_version_has_one_per_platform`).
An implementation detail of ADR 0087's pinned runner packages, not a new decision; no released
config held the per-version shape.

#### SIG-01 Image signature verification for pools that require it
Cites: ADR 0087 decision 8, dm §9.3, ADR 0033. DP-07 records each source's signature policy
(`digest_only`, `optional`, `required`) and refuses `required`. Verify a signature over the pinned
digest before the pull, against a trust anchor in the pool config (a public key by secret
reference, or a certificate identity and issuer): a sigstore client crate (licence per `deny.toml`)
or a `cosign` child under the process rules (argv, cleared environment, deadline); record the
result next to the source digest; `optional` checks when a signature exists. The default path
stays digest-only and works for unsigned images.
Accept: `required` with a valid, an invalid and a missing signature (fixtures, synthetic keys);
`optional` without a signature passes and records it; no key material in any log or record.

#### NET-01 Softnet privilege model
Cites: ADR 0032, plan §8.2, §13. Design and ADR choosing between Tart's softnet behind a narrow
`sudoers` rule and a privileged helper; the daemon stays non-root; `run` options for Softnet in the
Tart adapter; `mayfly service install` and `doctor` set up and check the chosen path; SEC-01's
reachability tests run with and without Softnet (hardware lane).
Accept: the ADR (owner decides); `doctor` fails on a missing or too-wide privilege; argv golden for
Softnet runs.

#### RT-01 Config and state-dir lock
Cites: plan §11, §13; ADRs 0027, 0028, 0033, 0040. TOML schema v1 with validation errors that name
the field: pools with `tier` (only `trusted`), `min_prepared`, `max_prepared_age`, breaker N/W;
`[github]` organisation scope (repository scope allowed for testing); secret values only as
reference URIs (parsed here, resolved by SEC-02); refused keys `allow_untrusted_prs` and a classic
`mode` with a message; `flock` on the state dir (second instance exits with a distinct code).
Accept: config golden examples (valid/invalid, including each refused key).

#### SEC-02 `SecretProvider` port and backends by URI
Cites: ADR 0033, ADR 0014, plan §7.1, §13. The port in `mayfly-control`; adapters in
`mayfly-adapter-secrets`: `keychain:` (macOS), `file:` (owner-only `0600` file in a `0700` dir; no
symlink, absolute path), `env:` (read once, never passed to a child), `exec:` (argv only, no shell,
deadline, bounded output); re-resolution on refresh; `doctor` resolves each reference without
printing it. The `SecretProvider` contract suite (ver §5) with `PermissiveFileProvider` and
`ShellExecProvider` failing it.
Accept: contract green on memory, file, env and exec; Keychain compiles on macOS and runs in
`cargo xtask hw01` (HW-01X); no secret in any `Debug` output.

#### RT-02 Composition and `mayflyd`
Cites: plan §3, §10, §4. Wire both planes with the inproc link; supervision tree with a root
cancellation token; startup sequence of plan §10; SIGTERM → drain-safe shutdown; `--role all`.
Accept: integration test starts `mayflyd` against fake-tart and a static demand, kills it, restarts it, and the inventory converges.
DEC-01: registers the store's consumers, takes the owner lease, runs event-store §6.3 then
`catch_up`, owns the kick wiring and timer; secrets through SEC-02; foreground mode with
Ctrl-C → P24 (ADR 0031; since RT-05a, Ctrl-C escalates: ADR 0031's amendment of 2026-11-12).
SEC-02: build the secrets with `UriSecretProvider::from_process(references, deadline)` (it
captures `env:` names and withholds them from every child it runs); any child composition
spawns clears its environment (ADR 0058, `ARCH-child-environment`); `doctor` calls
`mayfly_control::secrets::check_references`.
CP-02: run `AttemptSaga` and `DirectiveRelay<LinkSink<..>>` as consumers (`catch_up` and kicks
each), a timer loop sleeping until `AttemptSaga::next_due` then calling `expire_due`, the
`DirectiveDetails` from the pool config and image placement (a nonce per directive id, the same
on every resend), the relay's `send` deadline through `delivery::send_deadline`, and one
`HostSessions` shared by the handshake, the saga and the sink. The per-kind deadlines are
`SagaConfig` (defaults; P6's per-guest-OS deadlines are config to add).
As built (RT-02, ADR 0091): `mayfly_composition::daemon` runs `mayflyd --role all`
(`--role control|data` exits 64 until LNK-01; `--config` is required, OPS-01 passes it).
Places (ADR 0091 decision 5, owner 2026-11-12): `state_dir` and `tart_home` are optional; the
defaults are `mayfly_composition::paths` (macOS `~/Library/Application Support/mayfly` with
`TART_HOME` at `<state>/tart`; Linux `$XDG_STATE_HOME/mayfly` and `$XDG_DATA_HOME/mayfly/tart`),
a configured `state_dir` alone puts `TART_HOME` at `<state_dir>/tart`; the configuration
overrides every path; RT-02 writes no logs. Both places are held to ADR 0087's layout rule
before anything is written (`paths::prepare_private`): `verify::check_path` on each (every
ancestor owned by root or the daemon's user and not writable by others unless sticky, a link on
the way only when trusted, the place itself never a symlink, so a symlinked `state_dir` that
RT-01's lock followed is now refused), then each missing level created alone `0700` by `mkdir`
and `verify::check_private` on it, all before the state-dir lock (exit 73 on a refusal). The
shims, diagnostics and image directories are created the same way. The host id is read without
following a link: a dangling `host-id` link, or one a permission error hides, is refused, never
regenerated.
Start-up: the state-dir lock (the owner lease on SQLite); the host id kept in
`<state_dir>/host-id` (ADR 0091 decision 1); the journal `<state_dir>/journal.db` opened with its
`StructureCheck` (`PRAGMA quick_check`); the data plane from observation only: the epoch floor
`<TART_HOME>/mayfly-epoch-floor.json` (`FloorFile`; an unreadable one is refused, and a missing
one is refused while the host holds a recorded base or an `mf-*`/`mfb-*` VM, ADR 0026), one
shared `BaseRecords` at `<state_dir>/images/bases.json`, `TartImageStore::recover`,
`RegistryManifests` with the configured realm hosts, `OsProbe` over its own `TartProvider`,
shims under `<state_dir>/shims`, diagnostics under `<state_dir>/diagnostics`, `TART_HOME`
created `0700`, `tart` the first on `PATH`, `mayfly` beside `mayflyd`,
the daemon under umask `077`, children given only the allowlisted environment. Then per run:
`Startup::open` (ES-04's `prepare` with a `BuildId` of the version), the configured pools
applied (`ConfigurePool` only when one changed: the static demand), `ReportInventory` sent
outside the journal (ADR 0091 decision 4), every inventory to the run's one `Startup` until
`recover` completes, every observation through the `Inbox`, `resume_held` on each later
inventory while one is held; after recovery `catch_up` per consumer (saga and relay, each with
its own worker and `Kicks`), retried with a doubling backoff (0.5 s to 30 s) until both return
`Ok` or the run is cancelled, then the ready line on stdout, `mayflyd ready host=<id> epoch=<n>
mode=<normal|safe>` (its promise: this run's recovery finished and every consumer caught up
once); kicks drained, a 60 s coarse timer, the saga's `next_due` timer calling `expire_due`, the
reconciler with `reconciler_policies` ticking on its kicks and `next_due`, the SQLite ledger on
an `AnchoredStoreClock` (wall at start plus monotonic), the runtime clock as each worker's
`DeliveryTimer`, the relay's `send` bounded by `send_deadline`, one `HostSessions` per run shared
by the handshake, saga and sink, `DirectiveDetails` from the pools (`ConfigDetails`: run options,
a keyed nonce per directive id, `Placements`), a mid-run unknown kind entering safe mode. A link
that ends is a run that ends (ADR 0091 decision 3). SIGTERM and SIGINT both mean P24 until RT-05
gives Ctrl-C its terminal-mode stop: loops end between units of work, `BeginShutdown`/`EndRun`,
VMs left under their shims, the loops bounded at 25 s and the runtime's shutdown at 5 s more.
Config: `[images] repository, runners, realm_hosts` (required by `mayflyd`, ADR 0091 decision 2)
and `[host] vm_slots, macos_guests (at most 2), image_disk_gib, clone_disk_gib`, optional in the
schema with no default and required by `mayflyd` (ADR 0052: exit 78 naming each missing key);
*optional and measured since RT-06 (ADR 0052's amendment of 2026-11-12).*
Pinned by `crates/mayfly-composition/tests/daemon.rs`: start over fake-tart, SIGKILL, restart,
the unrecorded VM reported, nothing deleted, the floor at the last epoch, the pool configured
once, a second daemon 69, SIGTERM exit 0, the journal `0600`; a link lost after recovery gives a
second ready at a newer epoch and records run 1 unclean, one lost before recovery exits 1 (the
`SessionCut` seam); a missing floor beside an `mf-*` VM exits 1; a missing role, `[images]` or
sizing key is refused; with no place configured, the platform's places are created `0700` under
an injected `HOME`; a state directory under a `0777` ancestor exits 73 with nothing written. Run as non-root too: `setpriv --reuid=65534 --regid=65534 --clear-groups
env -i PATH=/usr/bin:/bin HOME=/tmp TMPDIR=/tmp <test binary>` for `tests/daemon.rs` (7 tests),
`mayfly-composition`'s unit tests (22, `identity` and `paths` among them) and
`mayfly-adapter-tart`'s `floor` tests (4), from a world-readable copy of the binaries (the session
scratchpad is root-only): all passed. `env -i` because the sandbox's `SSL_CERT_FILE` names a
root-only file, which the in-process tests' registry client cannot read as another user. Left to their tasks: GitHub's view in
recovery (none is passed: every runner reads `unreachable` and a held cleanup stays held; GH-04,
CP-05), the secrets provider built (`UriSecretProvider::from_process`) but read by no client yet
(GH-02), the `LaunchStore` shared with the guest transport and filled by no link end yet (CP-05,
ADR 0082), `Placements` filled by CP-07 (until then a clone is held `image_base_unknown`), P4's
pool terms on the host (CP-08, built; no pool is open before an image is pinned, OPS-02), `crash_loop` (OPS-05), the
operator socket (RT-03), logging's subscriber (RT-04), Ctrl-C's terminal mode (RT-05), and per-OS
stop graces (a fixed 30 s).

#### RT-03 Operator socket API and `mayfly` CLI
Cites: plan §11. Unix socket `0600`, JSON request/response, commands of plan §11 that exist so far
(`status`, `vm list`, `events --follow`, `pool drain|resume|pause`, `recover --dry-run|--apply`,
`config validate`, `doctor` basic).
Accept: `assert_cmd` black-box tests; `--json` outputs are golden-tested.
DEC-01 adds the CLI of plan §11: `host drain|resume`, `pool reset-breaker`, `quarantine
list|inspect|resolve`, `safe-mode enter`, `events --follow` per event-store §5.6; peer-uid check;
an actor on every mutating command. No `attempt assert` (ADR 0025).
Note (DEC-05, ADR 0066): `status` and `quarantine list|inspect` name `vm_vanished_externally` in
plain words (the VM vanished outside mayfly: a desync; send the diagnostics bundle).
Note (VER-09): the placement tests under `mayflyd` (`crates/mayfly-composition/tests/daemon.rs`,
`mod placement`) wait by a bounded poll of the journal for the pool's `SlotReserved` (or the
placement's refusal), because the ready line promises no placement. `status --json` gains a
documented field those tests can wait on instead (a pool admitted on a host, its placement
materialised), and they switch to it here.
Note (DEC-07, ADR 0066 amended): a vanish is no longer a quarantine: `status` and `vm
list|inspect` show the `attempts` view's `desync` (how it was found) on the lost attempt in the
same plain words.
Note (KER-10F): only the socket layer constructs `Actor::Operator { uid }`, from the peer
credentials of the `0600` socket (`SO_PEERCRED`/`getpeereid`); nothing a client sends names an
actor. `quarantine resolve --release` passes an observation id the CP-06 policy verifies (see its
card). Accept adds: a test that a request claiming an operator in its body is decided under the
peer's uid, and that a non-socket caller (a policy, startup) cannot obtain an operator actor.

Note (RT-02, ADR 0091 decision 5): the socket's default place, when the configuration names
none, is `$XDG_RUNTIME_DIR/mayfly.sock` on Linux and `<state dir>/mayfly.sock` on macOS
(`mayfly_composition::paths` holds the other defaults).
Size: LARGE (found at intake, 2026-11-13: the socket, a compatibility surface, production code in
`mayfly-control`, `mayfly-composition` and `mayfly-cli`, and an architecture rule).
As built (RT-03; scope agreed 2026-11-13: the commands whose use cases exist): `mayfly status
[--json]`, `pool list [--json]|pause|resume|drain <pool>`, `pool reset-breaker <pool> [--digest
<d>]` (every tripped breaker without `--digest`), `host drain [--deadline <duration>]|resume`
(default deadline 6h; past it P23 alerts, never forces), `vm list [--json]`, `events [--follow]
[--since <duration>] [--json]` (with `--follow` a documented first line, `{"following":true}`,
once subscribed; history by enumerating streams, a page at a time, the newest 10 000 kept in a
bounded heap, `--since` capped at 7 days, RT-09; the follow from the store notifier, best
effort, a lag reported), `doctor [--json]`
(basic: config, `tart` on PATH, the daemon, ready, safe mode, breakers, desync) and `config
validate <path>`, each taking `--socket <path>` or `--config <path>` (`doctor` reports an
invalid configuration as its `config` check and runs the rest). Exit codes: 0, 1 refused (the
aggregate's code on stderr; with `--json` the failure document on stdout) or a doctor failure,
64 usage, 69 no daemon answers, 75 `busy` (all 16 connection slots taken), 78 invalid
configuration. The CLI talks only to a socket served by its own user or root. The socket (`mayfly_composition::operator`): NDJSON, `{"api":1,"command":..}`,
unknown fields ignored both ways, an unknown command answered `unknown_command`, a higher API
`unsupported_api`; `0600` in a directory private to the daemon's user; at
`<state_dir>/mayfly.sock` when `state_dir` is configured, else per ADR 0091 decision 5 (Linux
without an absolute `$XDG_RUNTIME_DIR`: `<state>/mayfly.sock`; at most 103 bytes); a stale
socket of this user that nothing answers on is replaced, anything else at the path (a live
daemon's socket included, since the lock does not cover the runtime directory) refuses the
start (73). Every answer line must be written within 10 s and every `events` send races the
stop; on stop the server waits at most `SHUTDOWN_DEADLINE` for commands in flight, so a client
that stops reading cannot keep the daemon from exiting. Peer
allowlist: the daemon's own effective uid only (root refused unless the daemon is root; no
configuration key, OD20's item stays a planner default). Every mutating command is one
`mayfly_control::commands` use case saved through `AggregateStore` (journaled before it acts)
under `Actor::Operator { uid: <peer> }`, built only in
`mayfly-composition/src/operator/server.rs` (`ARCH-operator-actor`, with
`policy-builds-operator-actor`; `placement::withdraw_image` now takes its actor). Signals:
`status`'s `run.ready` has the ready line's promise; `pools[].hosts[]` (`terms_open`,
`placement`, `leases`) is VER-09's, and the placement tests poll it; the sizing report moved
from stderr to `status` (RT-06's note). Pinned by `crates/mayfly-cli/tests/operator.rs`
(`assert_cmd`, goldens in `tests/fixtures/json/`), `crates/mayfly-composition/tests/operator.rs`
(peer refused, a body claiming an operator decided under the peer's uid, unknown fields and
commands, the socket `0600`, the follow) and `crates/mayfly-control/tests/store/operator.rs`.
Note (RT-03F, found by main's macOS CI, 2026-11-13): on macOS a long `HOME` (a test's tempdir
under `/var/folders/…/T`) put the default socket past the 103-byte socket-address limit, so the
bind refused and the daemon stopped; a default place too long now falls back on macOS to
`$TMPDIR/mayfly-<uid>.sock` (`paths::socket`, ADR 0091 decision 5), the in-process daemon tests
report the daemon's error at once instead of waiting out their bound, and the oversized-request
test ignores the error macOS gives a write to a closed peer (EPIPE or EPROTOTYPE). The fallback
reads `TMPDIR` (a CLI without it needs `--socket`), and macOS may purge an unused file in
`/var/folders/…/T` after days; both are limitations of the rare long-`HOME` case.
Note (RT-03G): the daemon test's world first named its tempdir root as `TMPDIR`, which
`tempfile` creates with the default mode (`0755`), so the fallback's private-directory check
refused it on macOS; the world now gives `TMPDIR` a dedicated `0700` directory, as macOS gives
each user, and the check is unchanged.
Deferred: `quarantine list|inspect|resolve` (CP-06's card), `recover --dry-run|--apply` and
`safe-mode enter` (RT-08), `image withdraw` (OPS-02's note: model first), `vm list
--owned-only` and `vm inspect|logs` (no provider listing or timeline on the control plane yet),
the reaper's report in `doctor` (RT-07).

#### RT-04 Observability
Cites: plan §12. tracing JSON subscriber in composition, event naming rule, metrics endpoint
(socket or loopback), redaction test feeding secrets through every log path.
Accept: metric names and labels golden-tested; no id-valued label.
Note (RT-07): the assigned-jobs gap (GH-04's note, `Polled::gap`) still has no gauge; export it
per pool here. The GitHub client's `RequestMetrics` (`ScaleSetClient::auth().metrics()`) are
held by `mayfly_composition::github::GithubSide::client` for the endpoint.
DEC-01: the metrics of dm §8 (loopback HTTP endpoint), the quarantine ERROR event, nothing sent
anywhere (ADR 0036).
Note (DEC-07, ADR 0066 amended): a counter of vanished VMs, `mayfly_vms_vanished_total{pool,
discovered_by}` (`inventory`, `stop_vm`, `start_vm`), fed by `VmVanished`; the control plane has
no metrics port yet, so DEC-07 adds none.

Note (RT-02, ADR 0091 decision 5): log files, if any, default to `~/Library/Logs/mayfly` on
macOS and `$XDG_STATE_HOME/mayfly/logs` on Linux (`mayfly_composition::paths`); RT-02 writes none.

Note (GH-08, 2026-11-16): `mayflyd` installs no tracing subscriber yet, so its WARN and ERROR
events go nowhere. The subscriber must route GH-08's `job_refused`, `pools_refused_fork_pr_setting`
and `app_permission_missing` (with the rest), with a smoke test that one event of each reaches
the output, and must land before any release (OPS-03). Logs stay unasserted otherwise (fnd §5).

Note (RT-04, as built; ADR 0092, accepted by the owner 2026-12-21): **logs.** `mayflyd` installs one subscriber
(`mayfly_composition::logging`) before anything runs: one JSON object per line on stderr, every
key (the line's own and the event's fields) in one alphabetical order; an error field carries
its source chain; a panic is one ERROR line, `daemon_panicked`; mayfly's targets at
`[log] level` (default `info`), every other target at WARN or the stricter level; every string a
line carries goes through `logging::scrub` (PEM, GitHub tokens, JWTs, long base64 runs,
registration tokens) as fnd §5.3's second line. No log file: stderr only, which a service
manager keeps (OPS-01 points launchd and systemd at ADR 0091 decision 5's places). `mayfly` (the
CLI, the VM shim) installs none: it logs no event. The GH-08 smoke is
`tests/daemon.rs::github::should_write_the_trust_checks_events_to_stderr_when_a_permission_lacks_and_forks_run`
(`app_permission_missing`, `pools_refused_fork_pr_setting`) and the `job_refused` assertion in
`placement::should_mint_only_for_the_trusted_job_when_a_forks_run_is_assigned_beside_it`; the
quarantine ERROR (`attempt_quarantined`, DEC-01) is raised by the store notifier after commit,
for the stream that carries the event (a log, so no test asserts it, fnd §5.6).
`ARCH-log-event-name` is live. **Metrics.** `[metrics] listen` (opt-in, loopback only, shown in
`mayfly status`) serves `GET /metrics` to a request whose `Host` is loopback (421 otherwise:
DNS rebinding), every part of the exchange bounded (4 connections, an 8 KiB head in 5 s, else
400 or 431; the scrape in 5 s, else 503; the answer in 10 s). A scrape reads the projections
(narrow rows: only the fields a family uses), the client's `RequestMetrics` and the listeners'
last polls, single-flight and cached for 5 s (`mayfly_composition::metrics`); it still walks the
whole attempts view (ADR 0092's Consequences). A taken port exits 73 before anything is written
(the owner's decision, 2026-12-21; the squatter is a limitation in `doc/security.md`). `mayfly
doctor`'s `metrics` check names the address or notes "metrics off"
(`operator::doctor::tests::should_note_metrics_off_when_no_endpoint_is_served`). The families:
`mayfly_attempt_state`, `mayfly_github_requests_total`, `mayfly_github_assigned_jobs{pool}`,
`mayfly_github_assigned_jobs_gap{pool}` (RT-07's gap), `mayfly_last_poll_age_seconds{pool}`,
`mayfly_mode`, `mayfly_epoch`, `mayfly_unknown_effects`, `mayfly_quarantined`,
`mayfly_breaker_open` and `mayfly_vms_vanished_total` (DEC-07, counted from the attempts view's
`desync`, so no metrics port was needed; fnd §5.5 as amended 2026-12-21). Its pool label, and
`mayfly_attempt_state`'s and `mayfly_quarantined`'s, is the attempt row's pool, which may no
longer be configured (ADR 0092 decision 6). Left open, each now with its card (owner,
2026-12-21): RT-04B `mayfly_directives_total`, `mayfly_job_result_total`,
`mayfly_registrations` and `mayfly_provision_seconds`; RT-04C `mayfly_capacity`,
`mayfly_disk_free_bytes`, `mayfly_orphans` and `mayfly_reconcile_errors_total`; SEC-01
`mayfly_secret_handles_outstanding`; OPS-05 `mayfly_heartbeat_timestamp_seconds`. A new family
adds its golden line in `tests/fixtures/metrics/`.
Follow-up (RT-04, 2026-12-21): a scrape walks the whole attempts view, and its cost grows with
the attempt history, because the view never prunes a closed row (`mayfly_vms_vanished_total`
counts them; pinned by
`mayfly-control/tests/store/projections.rs::should_keep_a_closed_attempt_row_and_its_desync_when_the_stream_closes`).
A count row, or a query over open attempts plus a tally of closed ones, would bound it; no card
yet, taken up when the walk shows beside the reconciler's reads.

#### RT-05 Terminal mode: a clean stop on Ctrl-C (split into RT-05a and RT-05b)
Cites: plan §10 (P23 drain, P24 shutdown), §11; ADR 0031; ADR 0087 decision 1. The owner runs
`mayflyd` from a terminal as their own user (the primary deployment) and stops it with Ctrl-C.
P24 leaves VMs running under their shims for a service restart; in terminal mode Ctrl-C means
"stop working here": close admission and stop acquiring, retire Prepared and Listening attempts
(deregister first, P11), let Busy jobs finish up to a configured bound (a second Ctrl-C stops
waiting), stop and delete our VMs with their ownership proof, finish durable writes, release the
state-dir lock and exit; never touch a base or a foreign VM. The choice between P24 and this stop
is the run mode's, decided by the owner (an amendment to ADR 0031).
Accept: integration test over fake-tart and fake-github: Ctrl-C with an idle, a Prepared and a Busy
attempt ends with no runner registered, no `mf-*` VM left and the bases untouched; a second Ctrl-C
during the wait stops at once and leaves what remains recorded for the next start.

Split (owner, 2026-11-12; recorded at CP-09, 2026-11-13): the card above is the record of the
need; its work is RT-05a and RT-05b below, which replace its Accept.

#### RT-05a Terminal mode: escalating Ctrl-C
Cites: as RT-05; ADR 0031 (a dated owner amendment, 2026-11-12: written here, model first).
Deps: RT-02, CP-10. Ctrl-C escalates: the **first** SIGINT is a graceful stop: close admission and
stop acquiring, retire idle and Prepared attempts and stop and delete their VMs with their
ownership proof (never a base or a foreign VM), and wait for Busy attempts up to `[shutdown]
busy_wait` (default 30 min); the **second** prints a warning that the next one forces the stop;
the **third** is exactly SIGTERM, P24: VMs left under their shims, the unsettled state recorded
within the 25 s loop bound and 5 s of runtime shutdown, for the next start to adopt. The
lifecycle and recovery models gain the graceful stop before the Rust code.
Accept: a Linux daemon test over fake-tart: the first Ctrl-C with an idle and a Prepared attempt
ends with no `mf-*` VM left, the bases untouched and the state-dir lock released; the second
prints the warning; the third during a wait behaves as SIGTERM and leaves what remains recorded
for the next start; a `busy_wait` that runs out takes the same P24 path (VMs left under their
shims, the unsettled state recorded).
As built (RT-05a): `mayfly_composition::supervise::on_signals` counts Ctrl-C (`escalation`):
the first cancels `Stops::graceful`, the second writes `FORCE_WARNING` on stderr, the third and
SIGTERM cancel `Stops::force` (P24, unchanged). Once the run's recovery completed in normal
mode, the reconciler plans the host as draining for the rest of the run
(`Reconciler::set_stopping` and the pure `reconcile::stopping_pass`, in memory: no
`StartHostDrain`, no new event; a `CompleteHostDrain` the host's stream would refuse is not
issued; the capacity inputs recorded are re-planned by the next run), so nothing is reserved,
started or granted there, prepared attempts are retired `drain` (an attempt still preparing is
retired once Prepared; granted and listening ones waited like busy ones until RT-05b), and unstarted
reservations are released at once (a
draining host's start grace is nil, P23 included: `reconcile.rs`); the saga stops and deletes
each VM with its proof. The daemon reads the host's leases after every commit and ends the run
clean (`BeginShutdown`, `EndRun`, exit 0, the lock released) once every lease left is
quarantined or none is. `[shutdown] busy_wait` (1 s to 7 d, default 30 min) bounds the whole
stop from the first Ctrl-C, then P24 (`terminal_stop_wait_expired`); in safe mode, or after an
unknown kind, the first Ctrl-C is P24 at once. Model: `formal/recovery.qnt` (`ctrlC`,
`stopRetireWith`, `gracefulExit`, `gracefulStopSettles`, negative controls
`stopRetiringBusyViolatesTest`, `exitBeforeDeletesObservedViolatesTest`; in `step` and
`restartStep`) and two `formal/lifecycle.qnt` scenarios (no new action: the stop is a
`requestRetirement`). Pinned by `crates/mayfly-composition/tests/daemon.rs` (`mod placement`,
Linux): one Ctrl-C with the pool's two VMs (one Prepared, the other idle: preparing or
prepared when the status is read) ends with every VM of ours deleted, the base, a foreign VM
and an unrecorded `mf-*` VM untouched, the lock free; with every `tart stop` held by a fake-tart
fault, the second Ctrl-C's warning, the third's P24 (the retired VM left under its shim, its
retirement recorded, and the next start's `status` showing it adopted as `retiring`) and a
`busy_wait` of 15 s running out. The next start finishing what a forced stop left is recovery's
adoption (Retiring: cleanup continues), modelled by
`forcedStopMidDeleteIsFinishedByTheNextStartTest`; its end is not driven here: the left stop is in
flight under the previous run, so it is read again only after its directive's 2-minute deadline,
beyond a test's 120 s bound. Not here: an idle *Listening* runner and the Busy wait over a real job (RT-05b,
GitHub), `mayfly status` naming a stopping run (RT-10).

#### RT-05b Terminal mode over real jobs: deregistration and the Busy wait
Cites: as RT-05; dm P11, P12. Deps: RT-05a, GH-04, GH-08, GH-10, RT-07, LNK-02. The graceful stop
deregisters each Listening runner before its VM stops (P11; a busy answer keeps it running), and
the Busy wait follows real jobs to their end.
Note (RT-05a): until this lands the graceful stop does not retire a granted or listening attempt
(`reconcile::stopping_pass` spares them; `formal/recovery.qnt`'s `STOP_RETIRES` excludes
them): they wait like a busy one, bounded by `busy_wait`, then P24. This task adds them to the
stop's retirements with their deregistration first (P11), model first.
Accept: an e2e test over fake-tart and fake-github: Ctrl-C with an idle, a Prepared and a Busy
attempt ends with no runner registered, no `mf-*` VM left and the bases untouched once the job
ends; during the wait the second Ctrl-C warns and the third forces the stop, leaving what
remains recorded.

As built (RT-05b, 2026-12-22):
- **What changed.** `reconcile::stopping_pass` spares no attempt any more: it is the drain's plan
  without its completion. A granted attempt is retired at once (nothing is registered for it). A
  listening one is asked of GitHub first (P11): removed, its attempt is retired and its VM deleted;
  busy, the retirement is withdrawn and the VM kept. The listener, the job facts and the
  registration manager already ran until the run's end, so a job's start and end are read during the
  wait.
- **No loop.** A runner that turns busy is asked once in 5 minutes (CP-12's rule), and never once its
  job's start is read. In a component test 101 passes at one instant ask GitHub once. A job that
  ends is cleaned up at once: its end, not another request, retires it.
- **An activation half done is finished, not cut**: while its launch is in flight the attempt would
  refuse the retirement; once its runner listens the next pass asks for it. One whose registration
  was never requested could be retired at once and is not (CP-14). An attempt still preparing is
  likewise retired once Prepared.
- **GitHub does not answer:** the request stays pending and the VM up until GitHub answers or
  `busy_wait` runs out; then P24 leaves the VM running under its shim with the request recorded.
- **P12's grace** (5 min) of a runner that exited runs inside `busy_wait`; what is left when that
  runs out is P24's.
- **Accepted by the owner** (2026-12-22): ADR 0031's amendment, which marks what is the implementer's
  in it. Its costs and known limitations are listed there.
- **Models:** `formal/recovery.qnt` (`stopDeregisterWith`, `stopJobStartedWith`, `jobEndsWith`,
  `stopJobOverWith`, the negative controls `stopIgnoringTheBusyAnswerViolatesTest` and
  `stopEndingAnUnfinishedJobViolatesTest`).
- **Tests:** `mayfly-cli`'s `tests/e2e_mayflyd/terminal_stop.rs` (the Accept's; GitHub silent and an
  exited runner's grace outlasting `busy_wait`), `mayfly-control`'s `tests/store/activation/stop.rs`,
  `mayfly-control-domain`'s
  `tests/reconcile.rs::should_retire_every_attempt_without_a_job_when_the_run_stops`.
- **Split roles** (ADR 0094). A Ctrl-C that reaches `--role control` alone does the same stop. One that
  reaches both planes, or a data plane that leaves during the stop, ends it at once: no job is waited
  for and VMs stay. Pinned in `terminal_stop.rs`:
  `should_follow_the_job_to_its_end_when_ctrl_c_reaches_the_control_plane_alone`,
  `should_end_without_waiting_for_the_job_when_one_ctrl_c_reaches_both_planes`,
  `should_end_the_stop_when_the_data_plane_leaves_while_the_job_is_waited_for`.
- **Limits.** A listening or activating runner may still be given a job after the first Ctrl-C; the
  stop then waits for it. A trusted job whose VM the stop retired gets no other one from this run; it
  waits at GitHub for the next start (read in the code, no test). While it stops, the run still
  advertises its live leases to GitHub (CP-15). `mayfly status` does not name a stopping run (RT-10).

#### RT-06 Measured host sizing
Cites: ADR 0052 (amended 2026-11-12), ADR 0024, ADR 0087, plan §9, §11. The owner (2026-11-12):
usable out of the box with reasonable defaults, host sizing measured, not guessed. `[host]`'s
sizing keys become optional (no rename; a configured value overrides): `macos_guests` is 2,
Apple's limit, and a configured value is capped at 2; the image and clone disk ceilings are each
image's verified manifest's disk (the disk layers' `org.cirruslabs.tart.uncompressed-size`
summed), unknown until measured (`capacity_unknown`); `vm_slots` is derived from the host probe's
RAM and CPUs less a reserve (`reserve_memory_mib`, measured as max(25 % of RAM, 8 GiB) when
absent; the new `reserve_cpus`, default 2), divided by the largest memory and the most CPUs of
any pool (the safer divisors: the ledger does not track CPUs) and bounded by both; a probe that cannot read them leaves the value unknown. The start-up report
shows each value and its source until RT-03's status takes it (done: RT-03 moved it to `mayfly
status`'s `sizing`, and `mayflyd` no longer writes it to stderr).
Accept: unit tests of the measured slots on a scripted probe (64 GiB / 10 CPUs with 8 GiB,
2-CPU VMs → 4), the reserve configured, unreadable CPUs → `vm_slots` unknown, manifest-derived
disk ceilings and a pull measured before admission, configured values overriding,
`macos_guests` capped at 2, and the start-up report's sources; the `ImageStore` contract's
IC-15 on the in-memory store and the Tart adapter over fake-tart, with a guessing store failing it.
As built (RT-06): the probe (`mayfly_adapter_host::{vm_slots, reserve_memory}`) measures on
every reading, reading the CPUs only when slots are not configured; unreadable CPUs report
`vm_slots` unsized through the existing `foreign_vm_unsized` cause (owner, 2026-11-12: no new
protocol cause). `ImageStore::measure` fetches the manifest by digest and checks its hash before
any layer is pulled ("verified", owner 2026-11-12); the executor measures a `PullImage` whose
ceiling is neither configured nor known before admitting it, and the listing carries each
image's and base's disk from the manifest kept at its pull (`MeasuredDisks`, with each base's
image); a listed image whose kept manifest no longer reads is measured again on every observer
pass, and stays unknown (`images_not_read`, never dropped, which would undercount) until it
measures. A `PullImage` is fenced (session, version, epoch, duplicate, deadline, safe mode)
before its manifest is fetched. On Linux the probe's memory is bounded by the cgroup v2
`memory.max`, as its CPU count is by the quota. `mayflyd` writes
`mayflyd sizing <key>=<value> source=<configured|configured_capped_at_apple_limit|measured|manifest|apple_limit|default>`
lines to stderr at start-up, with ` reason=cpus_unreadable` (or `probe_unreadable`) on an
unknown value and one `unmeasured_image=<digest> reason=manifest_unreadable` line per image
that did not measure (`mayfly_composition::sizing`); stdout keeps only the ready line.
Until CP-07 places a pool's image, a pool without `clone_disk_gib` is planned with no disk and
the data plane's gate refuses what does not fit. Model: none, an input-side change: the
scheduling model takes slots and disk as given, and unknown capacity refuses through the
`capacity_unknown` path it already models. Also in this commit, the owner's accepted amendment of
ADR 0087 decision 1 (DP-07F's trusted symlinks), recorded in the ADR.

#### RT-07 `mayflyd`'s GitHub wiring: the client, the registration manager and the reaper
Cites: plan §7, §11; dm P9–P14; ADRs 0029, 0033, 0045. Found at CP-05's intake (2026-11-13):
GH-02 and GH-03 built the client and CP-05 the registration manager, but `mayflyd` builds
neither. Composition builds the `ScaleSetClient` over the configured App, a
`ScaleSetDirectory` over the `scale_sets` projection (each pool's scale set and its session's
health), one `JitBroker` shared with the link's control-plane end (LNK-02), and the
`RegistrationManager` as a durable consumer of the delivery worker, with its `pass` on the
supervision tree's timer (at most once a minute) and its `sweep` at run start, daily, when a
session reopens after a long outage and from `mayfly doctor` (RT-03), which shows the last
report's unrecognised runners; and passes GitHub's view to recovery (RT-02's note). One client
serves the listener too (GH-04). CP-05's pass folds every registration stream ever written
once a minute (settled ones are skipped after that fold): before it runs in production, give it
an `open_registrations` projection (or the delivery ledger's per-stream marks) so it reads only
registrations not yet settled. The consumer, the pass and the sweep share one
`RegistrationManager` (its per-attempt step guard, busy backoffs and listing memory live in it);
the consumer's handle deadline (`DeliveryConfig::handle_deadline`) must exceed the mint's call
budget, `Retry-After` waits included, or a mint dropped mid-call is recorded as an unknown
issue every time.
Accept: daemon tests over fake-github: an activating attempt minted once and its runner
deregistered on retirement; the reaper runs at start and lists at most once an hour; `doctor`
lists an unrecognised runner; no secret in the daemon's output or logs.
Note (GH-04): the daemon also drives each pool's `mayfly_control::listener::Listener` (`tick`
in a loop, sleeping until a `Tick::Waiting` instant, one listener per scale set under a local
lease, `close` on an orderly stop), registers `JobFacts` as a durable consumer, and passes the
listener the reconciler's `Kicks`. The assigned-jobs gap (`Polled::gap`, spec §3.4) needs a
metric: the control plane has none, so GH-04 reports it per poll and logs
`assigned_jobs_gap_persists` once at WARN; export it as a gauge per pool (bounded labels: the
pool, never a job id) with RT-04's metrics, so the operator's alarm is a metric rule, not a log
search.
Note (LNK-02, 2026-11-13): `mayflyd` already builds the one `JitBroker` (`Daemon::broker`) and
hands it to each run's control-plane link end; give that same broker to the registration
manager. LNK-02's daemon-level launch moves here: a daemon test over fake-github and fake-tart in
which an activating attempt's minted config crosses the link and reaches the guest launcher's
stdin only (fake-tart's VM record shows its length and SHA-256), appears in no output, log,
journal row, argv or child environment, and a resend launches nothing new.
Note (RT-07, as built; ADR 0091 decisions 11 to 16): `[github]` gained the optional `api_url`
and `web_url` (github.com when absent; `https`, or plain `http` to loopback only; owner
2026-11-13), and a pool's scale set is named after the pool, in the runner group `Default`,
with its name as its one label (owner 2026-11-13: no new pool keys). `mayfly_composition::github`
builds one `ScaleSetClient` (the App key asked of the daemon's `UriSecretProvider`), the
`Directory` (each pool's scale set and session health, refreshed by its listener after every
tick) and the `ReaperDesk`; each run (`GithubRun`) drives, once recovery reported, one listener
per pool under a local lease with the reconciler's kicks (closed on the run's end, bounded at
10 s; a fenced one stops), `JobFacts` and the `RegistrationManager` as durable consumers on their
own workers (the manager's handle deadline is the mint's call budget plus a minute, its lease a
third longer), the pass once a minute (from 2026-12-25 also at the run's start, see ES-18), and the sweeps: at run start once every pool's scale set
is journaled, daily, after a session opens following 15 minutes or more without one, and on
`doctor` (a new additive `reaper` request; `doctor`'s `reaper` check lists unrecognised runners).
At most one listing an hour across the process's runs: each listing asked is kept on the reaper's
desk and seeds the next run's manager (`seed_listing`); the busy backoffs and online deadlines
start afresh each run. None is in the ready line's promise (the host side's consumers only). The pass reads the new `open_registrations` projection and
the live attempts' rows, not every registration stream. The daemon holds the broker as
`Daemon::broker` (`Arc<JitBroker>`), which LNK-02's link end shares. Pinned by
`tests/daemon.rs::github::should_open_a_session_and_report_an_unrecognised_runner_when_github_serves_the_pool`
(ensure, session, close on stop; the reaper's one listing; `doctor`'s unrecognised runner; no
secret in the daemon's output; no capacity is advertised in that world, so nothing is offered)
and, on Linux,
`placement::should_mint_once_and_deliver_the_config_to_the_guest_when_an_acquired_job_activates_an_attempt`
(GHES's offer flow: a recorded message, an acquired job, a granted attempt, one mint, its config
on one guest launcher's stdin once, by SHA-256, and in no output: LNK-02's daemon-level launch).
Not driven by a daemon test: the runner's removal on retirement (P11, pinned by CP-05's
component tests), since nothing retires a listening attempt under `mayflyd` within the test
runner's 120 s bound: the online deadline is two minutes, and Ctrl-C spared a listening runner
until RT-05b, whose end-to-end test drives it. *Corrected 2026-11-13 (DP-09's intake):* this note first said DP-09's observed exit
would drive P11; it does not, since an exited runner is retired with no deregistration (KER-04G)
and GitHub removes a runner that ran a job itself; DP-09 drives the job path's exit, retirement,
delete and release instead. Also pinned:
`github::should_list_once_when_a_second_run_starts_within_the_hour` (a link cut within the hour
lists nothing more). The link's `DirectiveSender::configs_lost()` still has no reader (status or
doctor: left for RT-04's metrics). Left open: recovery's GitHub
view (RT-08: every runner still `unreachable`); github.com's direct flow grants nothing until
GH-08 and GH-10 classify assignments; the assigned-jobs gap's gauge (RT-04: no metrics yet).

#### RT-08 Recovery plan drawer, `mayfly recover` and `mayfly safe-mode enter`
Cites: plan §10, §11; dm P20, I31; ADRs 0025, 0034, 0043; `formal/recovery.qnt`. Found at RT-03's
intake (2026-11-13): in safe mode `Startup::recover` returns each attempt's and name's proposal
and writes nothing, and nothing issues `ProposePlan`, so no plan reaches `Approved` for
`recovery::repair::apply` (CP-04, KER-10G). Draw the plan from those proposals with its bindings
(the bound streams' heads, the complete inventory's digest, GitHub's runner listing, which needs
RT-07's view: until then `unreachable`), under the run's epoch; serve `mayfly recover --dry-run`
(the drawn plan, `--json` golden) and `--apply <plan-id>` (`ApprovePlan` under the peer's
operator actor, then P20) as requests of the operator socket (RT-03's wire, API 1). `mayfly
safe-mode enter` needs an operator reason, which `SafeModeReason` lacks: an older build that met
a new variant of `SafeModeEntered`'s stored enum could not decode it, so it is a new event type
(or a prepare-then-activate pair of releases, `doc/event-store.md` §6), model first.
Accept: F35 and F45 at the component level; a dry run that writes nothing; an apply refused
`stale` after the world moved; `safe-mode enter` recorded under the peer's uid and left only by a
plan or a verified restart.

#### RT-09 A journal query by `recorded_at` for `mayfly events --since`
Cites: `doc/event-store.md` §3.3, §5.6; ES-I17. Found at RT-03's review (2026-11-13): `events
--since` enumerates every stream and reads each whole (`streams`, `read_stream`), keeping the
newest 10 000 in a bounded heap and capping the window at 7 days, which costs a read of the
whole journal per call. Give the `Journal` port a display-only read of the events recorded in
a time window (an index on `recorded_at` in both adapters, a new contract case; ordered for
display, never read by a decision, so ES-I17's "no global order" for decisions stands), and
serve `--since` from it.
Accept: the contract case on memory, SQLite and PostgreSQL; `events --since` reads no stream
outside the window.

#### RT-10 `mayfly status` names a stopping run
Open. Cites: ADR 0031 (amended 2026-12-22, known limitations); plan §10, §11. After the first Ctrl-C the
run's phase stays `operating` until the stop ends: the stop is kept in memory
(`Reconciler::set_stopping`) and `status` reads the `HostRun` stream (`operator::status::run`). Show
that the run is stopping, when `busy_wait` runs out, and what it waits for: each attempt left, with
its job, its removal pending at GitHub, a busy answer being waited out, or its grace. Additive fields
only (no socket field is renamed); nothing is journaled for it.
Accept: tests of the mapping for each thing waited for; an e2e test that `mayfly status --json` names
the busy attempt while the graceful stop waits for its job.

#### RT-04B Journal-derived metrics
Cites: plan §12, fnd §5.4, §5.5 (amended 2026-12-21), ADR 0092 decisions 5-7. Created on the
owner's decision, 2026-12-21. The control plane's families of plan §12 that RT-04 left without a producer:
`mayfly_directives_total{kind,outcome}`, `mayfly_job_result_total{pool,result}`,
`mayfly_registrations{phase}` and `mayfly_provision_seconds{pool,stage}`. Each is counted from
rows the journal holds where a projection holds them (a new or versioned spec if none does),
otherwise bumped by a telemetry port after `AggregateStore::save` commits; never in `evolve` or
a projection. Labels from closed sets in code or a pool (fnd §5.4); a histogram's buckets fixed
in code.
Note (GH-12, 2026-12-22): count `mayfly_job_result_total` from the registration's
`RegistrationCompleted{result}`, never from the attempt: a short job read after its runner's exit
has no `JobBound` there, and no attempt event holds a result at all (`job_done` may even be a job
with no completion recorded). The pool is the attempt's (`AttemptStarted`, by the same attempt id).
Accept: each family's golden lines in `crates/mayfly-composition/tests/fixtures/metrics/`
(catalogue and exposition); a projection rebuild and a restart neither re-count nor lose a
counter (component test); no id-valued label
(`tests/metrics.rs::should_show_no_id_when_the_fleet_holds_attempts_hosts_and_jobs` extended).

#### RT-04C Host-reported metrics
Cites: plan §12, §9, fnd §5.4, ADRs 0024, 0052, 0092. Created on the owner's decision,
2026-12-21. The families of plan §12 that come from what the data plane reports: `mayfly_capacity{pool,kind}`
(the reported capacity and each pool's carve, CP-04B's `base` included), `mayfly_disk_free_bytes`
(RT-06's measured host), `mayfly_orphans` (unknown `mf-*` VMs the inventory reports, never
deleted, plan §8.4) and `mayfly_reconcile_errors_total{kind}`. Read from what the control plane
already holds of the reports where it holds them; a new field on a report is additive and
follows the two-release rule (`doc/event-store.md` §6).
Accept: each family's golden lines (catalogue and exposition); `kind` and the error kinds from
closed sets; a component test that a report moves each gauge and a restart keeps the counter's
meaning (since start, or counted from rows, stated beside it).

#### E2E-01 ⛳ Walking skeleton
Cites: plan §14 phase 3, ver §2. Black-box: `mayflyd` (static demand 1) + `mayfly-fake-tart` +
fake guest runner completes one "job", VM deleted, slot released; then a demand of 3 with 2 slots
never exceeds 2; then kill -9 mid-clone and restart converges without duplicates.
Accept: these tests in the e2e level (the `e2e-tests` stage, registered here), green in CI on Linux.
Note (E2E-01, as built): `crates/mayfly-cli/tests/e2e_mayflyd/walking_skeleton.rs` (its own
binary `e2e_walking_skeleton` until E2E-02 shared its harness; Linux only, as the
placement tests: the registry's CA reaches `mayflyd` as `SSL_CERT_FILE`) runs the built `mayflyd`
and `mayfly` over fake-tart, `mayfly-fake-registry` and `mayfly-fake-github` (in process, GHES's
offer flow), and reads only what an operator or GitHub could: the ready line, `mayfly status
--json`, `mayfly events --since --json`, fake-tart's invocation log and `tart list`, the fake's
world. The test plays GitHub: it hands the job to the runner once mayfly recorded its launch and
completes it once mayfly recorded its exit. `should_run_one_job_delete_its_vm_and_release_its_slot_when_the_static_demand_is_one`
(`min_prepared = 1`, one job), `should_never_hold_more_than_two_vms_when_three_are_wanted_on_two_slots`
(`min_prepared = max_running = 3` on `vm_slots = 2`, three jobs run through: the host stream's
leases and fake-tart's `vm_cloned`/`vm_deleted` effects peak at exactly 2, a third VM starts once
a slot is released), and
`should_adopt_the_clone_without_a_duplicate_when_mayflyd_is_killed_mid_clone_and_restarted`
(fake-tart's `hang_after_effect` on the first attempt clone, SIGKILL to `mayflyd`, then to the
clone it left; the restart records the run unclean, recovers and adopts the cloning attempt
with its VM; before the kill it also waits for the clone's `directive_sent` in `mayfly events`
(the relay hands the frame to the link before it records the send, and a kill between the two
takes the held path, which records no `Unknown`); since CP-04D the test then waits, within its
whole budget, for that attempt to be
`prepared`, and asserts one attempt, one lease, one VM and one clone, no name cloned twice, and
no effect left `Unknown`). The stage is
`e2e-tests` (`kind(test) and binary(/^e2e_/)`; `integration-tests` leaves those binaries out),
CI job `e2e`. No model change.
**Accept 3 is met through CP-04D** (as first committed, E2E-01 met it only in part: a snapshot
as recovery completed). The owner decided on 2026-11-16 that E2E-01 lands only together with
CP-04D, so that Accept 3 is fully met when they land. What E2E-01 found, as it stood before
CP-04D: the restart did not *converge* in the e2e budget. An attempt whose directive was in flight when its run died was adopted with the
directive still in flight (`formal/lifecycle.qnt` `adopt`: "it moves nothing";
`mayfly_control::recovery`: the saga re-arms its deadline), nothing resends it to the new run's
data plane (the relay's checkpoint passed it), and the old run's answer would be stale, so the
inventory, which resolves only an `Unknown` outcome (`decide_vm_present`), leaves it alone until
the directive's deadline makes it `Unknown`: ten minutes from the first send for a clone, two for
the other kinds (`DirectiveTimeouts`). Measured: the attempt reached `prepared` 636 s after the
crash. This is a divergence from what is already decided, not a new choice:
`formal/recovery.qnt:127` reads every pending outcome after a restart as `Unknown` ("replies are
lost") and its ADOPT of a CLONING record moves it on with the listed instance (`apply`, `:345`;
the classification step, `:579`); the recovery table's `AttemptRecord::pending` says the same, and
its `Adoption::Clone(instance)` is discarded by `act` (`Decision::Adopt(_) => None`); ver §8.4
F02 and F31 expect an in-flight outcome resolved by the inventory; ADR 0042 rejected "learn
nothing until the directive's deadline". It slipped through because the component row
`crates/mayfly-control/tests/store/recovery.rs:211`
(`should_adopt_and_record_the_clone_when_a_cloning_attempt_finds_its_owned_clone`) builds only
`path::unknown_clone`, whose outcome was already `Unknown`; no test crashed with an outcome
merely in flight. The fix brings `lifecycle.qnt`'s `adopt` and `decide_adopt` into line with
those (CP-04D). Re-sending the directive under the new epoch is a complement whose data-plane
half already exists (ADR 0042, Decision 4 and its Consequences; `mayfly-data/src/executor.rs`'s
re-observation by name; `mayfly_data_domain::executor::reobserve_name`). Making the timeouts
configurable is rejected: it hides the divergence. With CP-04D the whole test, crash and
restart included, takes 3 to 7 s locally, against 636 s from the crash to `prepared` before.

#### CP-04D Resolve a directive in flight at a restart by the recovery inventory
Cites: plan §10, `formal/recovery.qnt` (`:127`, `apply`, the classification step),
`formal/lifecycle.qnt` (`adopt`), ver §8.4 F02 and F31, ADRs 0025, 0034, 0042; E2E-01's note.
Found by E2E-01: an attempt whose directive was in flight when its run died waits for the
directive's deadline (ten minutes for a clone) after the restart, though the recovery model, the
recovery table and ADR 0042 read its outcome as `Unknown` at once.
- **Model first.** In `formal/lifecycle.qnt`, an adoption under a newer epoch records a directive
  in flight as `Unknown` (it *enters* `Unknown`, so I10, "leaves only on an observation", is
  kept); scenarios for a clone in flight at a crash, then the conformance driver. CP-04C's card
  names the same model change for a held cleanup: whichever lands first makes it, the other
  builds on it.
- **The aggregate.** `decide_adopt` records `DirectiveOutcomeUnknown` for a pending directive
  `InFlight` (reuse that event; its `since` from the command; if a new field or kind is needed,
  ask whether an older build that ignores it is still correct, `doc/event-store.md` §6), with its
  matrix rows and accepted and refused `DETERMINISM_CASES`; the matrix golden changes only for
  those rows, as the model says.
- **Recovery.** `recovery::pass`/`act` use the inventory's `Adoption::Clone(instance)`: a cloning
  attempt whose clone is listed records `VmCloned` and moves on at recovery, not at the
  deadline; one whose clone is absent retries by the same name and generation (I13).
- **Status.** `mayfly status --json` counts the outcome in `attempts.unknown_effects` until the
  inventory resolves it.
- **Optional complement:** the relay re-sends a pending directive under the new epoch after an
  adoption, which the data plane already answers by re-observation (ADR 0042, Decision 4).
- **The orphaned clone.** A `tart clone` left by a killed `mayflyd` keeps running in its own
  process group and nothing reaps it; a retried clone of the same name may race it (Tart refuses
  an existing name, exit 64, so the retry must read that by observation, never as success). State
  the handling (wait for it by the inventory, or end it by its recorded process group) and test it.
Accept: a recovery component test that crashes with a clone sent but not yet `Unknown` and finds
the attempt past `cloning` once recovery completes (and one with the clone absent retrying by
the same name); the model's scenarios with a negative control (an adoption that keeps the
directive in flight never resolves at recovery); E2E-01's third test then waits for the adopted
attempt `prepared` and asserts exactly one lease, one VM and one clone.
Note (CP-04D, as built): **the adoption records a directive the older run sent `Unknown`.**
`formal/lifecycle.qnt`'s `adopt` (`adopted`) and `decide_adopt` add `DirectiveOutcomeUnknown`
(the existing event, `since` the `Adopt` command's time) for a pending directive that is
`InFlight` and recorded sent (`DirectiveSent`): its run is gone, its answer would be stale, and
the relay's checkpoint passed it. It *enters* `Unknown`, so I10 is kept. A directive issued and not
recorded sent stays in flight: the relay still holds it (the sink answers `attempt_not_adopted`
and keeps its checkpoint), sends it under the new epoch once the attempt is adopted, and a data
plane that executed it before the restart answers by re-observing the name (ADR 0042, Decision 4;
making it `Unknown` would drop it from the relay and leave a guest-side directive to P19).
Compatibility: no new event, field or value; an older build folds the same events and would
have reached the same `Unknown` at the deadline. The model gains the world action
`effectApplied` (the effect before its reply); scenarios
`cloneInFlightAtCrashResolvedAtRecoveryTest`, `cloneInFlightAtCrashAbsentRetriesTest` and
`heldCloneAtCrashSentAfterAdoptionTest`, each a regression trace (`lifecycle-*.itf.json`), and the
negative control `adoptKeepingInFlightNeverResolvesAtRecoveryTest`; no existing trace changed.
Conformance's negative control:
`crates/mayfly-conformance/tests/lifecycle.rs::should_catch_an_adoption_that_keeps_a_sent_directive_in_flight_when_its_trace_is_replayed`.
The aggregate: `tests/attempt/lifecycle.rs::should_make_a_sent_directive_unknown_when_its_attempt_is_adopted`
and `should_keep_a_held_directive_in_flight_when_its_attempt_is_adopted`; DETERMINISM_CASES
`adopt_makes_sent_clone_unknown`, `adopt_keeps_held_clone_in_flight`,
`inventory_resolves_adopted_clone`, `inventory_absence_backs_off_adopted_clone`,
`adopt_makes_sent_delete_unknown`, `adopt_makes_sent_launch_unknown_and_orphans_handle` (accepted),
`adopt_sent_clone_already_current`, `outcome_unknown_after_adopting_a_sent_clone` (refused); the
KER-04 matrix golden changes in one row, `cloning/sent x adopt`, now `attempt_adopted
directive_outcome_unknown` (the only matrix state with a sent directive). Recovery
(`mayfly_control::recovery`): the pass adopts, then records the inventory through the inbox, whose
`VmPresent` carries the instance id the table's `Adoption::Clone(instance)` read and records
`VmCloned`, and whose `VmAbsent` backs the clone off for its retry by the same name and
generation (`RetryClone`); `act` names both rows explicitly, with no command of its own (the
observation, never a command, resolves an `Unknown`, I10). Pinned by
`crates/mayfly-control/tests/store/recovery.rs::should_move_past_cloning_at_recovery_when_a_clone_sent_before_the_crash_is_listed`,
`should_retry_by_the_same_name_at_recovery_when_a_clone_sent_before_the_crash_is_absent`,
`should_send_a_held_directive_under_the_new_epoch_when_its_attempt_is_adopted` (which replaces
`should_rearm_the_deadline_of_a_directive_in_flight_when_its_attempt_is_adopted`: nothing of the
older run is re-armed now) and, for status, `should_count_the_outcome_unknown_when_a_directive_sent_before_the_crash_has_no_inventory_answer`
(`attempts.unknown_effects` reads the `pending_effects` query, which counts the adoption's
`Unknown` until an observation resolves it; no status code changed). A resumed held cleanup
(`should_resume_a_held_cleanup_when_github_reports_the_runner_offline`) now reads its sent delete
`Unknown` at the adoption and, the VM listed, not applied, so the delete is due again at once, as
`recovery.qnt`'s ADOPT says. So does a retirement P24 left with its stop sent and the VM running
(`should_stop_again_at_recovery_when_a_stop_sent_before_the_crash_left_the_vm_running`): the stop
is due again at once, so the next start finishes the retirement within seconds. The daemon test
`should_force_p24_when_ctrl_c_is_pressed_a_third_time_during_the_wait` read `retiring` once right
after the next ready line, which promises the adoption, not how far the stop sent again got: a
race this change opened (10 failures in 46 runs, none in 20 before it). It now waits, by
`attempts.by_phase`, for the retirement to finish and reads the adoption, the close and the
deleted VM from the journal and fake-tart. The e2e: E2E-01's
`should_adopt_the_clone_without_a_duplicate_when_mayflyd_is_killed_mid_clone_and_restarted`.
Left as a note, not built: the optional re-send under the new epoch (option b: nothing needs it,
since the adoption hands a sent directive to the inventory and an unsent one is sent anyway).

**The orphaned clone, as built.** A `tart clone` left running by a killed `mayflyd` is not reaped,
and it may finish after the restart's inventory found the name absent, so the retry's `tart clone`
can find the name taken (Tart: exit 64, `VM "<name>" already exists`). That is no longer read as
"nothing happened": `mayfly-adapter-tart`'s `clone_failed` (`parse::is_name_taken`) answers it
`Ambiguous(ProcessLost)` and leaves the VM it did not make as it is (no `set --random-mac`, no
`--overwrite`), and the `VmProvider` contract's VP-02 now requires that of every provider
(`mayfly_data::VmProvider::clone_vm`, the in-memory fake, plan §8). The attempt's outcome is then
`Unknown`, no try is spent on a refusal, and the next inventory records the VM by the name. Pinned
by `crates/mayfly-adapter-tart/tests/tart/calls.rs::should_answer_unknown_and_touch_nothing_when_the_clone_name_appeared_meanwhile`
(over fake-tart: the name made just before the adapter's clone),
`tests/tart/contract.rs::should_answer_unknown_and_keep_the_vm_when_cloning_onto_an_existing_name`
and `src/parse.rs`'s `should_read_the_name_taken_only_when_a_clone_is_refused_for_an_existing_vm`;
at the control plane by
`crates/mayfly-control/tests/store/recovery.rs::should_record_the_late_clone_by_observation_when_the_retry_finds_its_name_taken`
(the last try of the budget answered `Unknown`, then the inventory: `Booting` with the late VM,
never retired); in the model by the world action `lateCloneLands` (a superseded clone's VM
appearing under the name), `lateCloneAdoptedByObservationTest` (a regression trace too) and the
control `lateCloneRefusedRetiresTest` (a definite refusal spends the last try and retires the
attempt with the VM left unrecorded). A late clone found while nothing is pending (the attempt
backed off, its retry not issued yet) is a VM of our name never recorded: quarantined for
ownership doubt, as any such VM (safe, but it holds the slot until an operator resolves it).
**Open for the owner:** reaping the orphan by its recorded process group. It needs the process
group recorded durably, which the data plane does not do (it stores nothing durable but its epoch
floor and its bases, ADR 0087).

**The `StartVm` race (2026-11-16, not built).** The same shape for a start: a shim left by a killed
`mayflyd` may still be booting its VM when the restart's inventory runs, which then lists it
stopped, so an `Unknown` start is read not applied; the re-issued start's shim finds the VM's lock
held and refuses before spawning, which `TartProvider::settled` answers `Definite`
(`effect_failed`), spending a try. Before CP-04D the start's two-minute deadline acted as a settle
time. Answering `Ambiguous` when another live shim holds the lock needs the settled path to tell
that refusal from an I/O one (it reads only that this run's shim exited without a run record),
which is more than a small change here: a follow-up for the Tart adapter, with a fake-tart test in
which the orphan's shim holds the lock.

**Follow-up (2026-11-16): a clone adopted without its random MAC.** A listed clone whose
`tart set --random-mac` never ran (the daemon died between the clone and it) carries its base's
MAC, and the inventory, recovery included, would record that as the attempt's instance id, losing
ADR 0026's random MAC per clone. The adapter's `describe` should report such a VM with
`instance_id: None` (unproven) when the bases registry's intent for the name is unresolved or its
MAC equals a base's, which routes it to `Wait` or quarantine as ADR 0087 does for bases.

### Phase 4 — GitHub

#### GH-00R Settle the scale-set spec from public evidence
Cites: `doc/github-scaleset.md` (its sources, §1–§12), dm §9.1, `formal/scaleset.qnt`
(A1–A6), ADRs 0027, 0040, 0045, 0048, 0069. The owner decided on 2026-11-11 to settle the spec
from public evidence before any live session: mayfly reads `actions/scaleset`, ARC,
`actions/runner` and GitHub's documentation and uses what they show, as ADR 0048 says: read,
never port (no code, test, test vector or recorded payload is copied). The input is the GH-00R
research, a report of findings with their citations; the output is the spec, not the report.
- **Every open item answered or listed.** For each question of §12 and each item marked
  [unverified: GH-00] elsewhere in the spec, the spec records the answer, its evidence strength
  and a citation. Strengths: **server-observed** (a public source shows the service's own
  response: a recorded payload, a status or error body quoted from a real run), **client-assumed**
  (what a reference client sends, expects or tolerates: evidence of what the service accepts
  from it, not of what it does), **doc-stated** (GitHub's documentation says so). A citation names
  the repository, file and function or lines at a pinned commit (the spec's sources table pins
  each), or a documentation page with the date it was read. The header's marks follow: the three
  strengths replace [unverified: GH-00], and **[open: HW-02]** marks an item no public source
  settles.
- **Client-assumed stays an assumption.** A client-assumed answer remains a named assumption, a
  fake knob and a test name (ADR 0048), marked client-assumed wherever it is used: the spec,
  `formal/scaleset.qnt`'s A1–A6, GH-01's knob and the test that names it.
- **New behaviour joins the spec.** What the research finds that the spec does not yet state is
  added with its strength and citation. A finding that changes what the scale-set model allows or
  assumes (an A1–A6 refuted, a new message or error class) changes `formal/scaleset.qnt`, its
  scenarios and the conformance driver first (rule 7), then the spec and the cards that follow.
- **§12 becomes the HW-02 remainder:** the items without server-observed evidence that a live
  session can settle, each with what to capture, for GH-00. Item 6 (whether
  `X-ScaleSetMaxCapacity` caps `totalAssignedJobs`) stays on it, and `capacity_policy` keeps
  the default `exact` (ADR 0069) until item 6 is server-observed, whatever a client assumes or a
  page states.
- **The record follows.** ADR 0048 gets a dated amendment (owner, 2026-11-11): each fact carries
  its evidence strength, and "until GH-00's capture settles it" becomes "until it is
  server-observed"; plan §7.4, ver §7.3, dm §9.1 and `doc/formal-models.md` follow where they say
  the capture answers an item.
Accept: no §12 question and no item formerly marked [unverified: GH-00] is left without either a
citation with its strength or an explicit entry in the HW-02 remainder list; no upstream code,
test or payload in the repository (or each listed in `THIRD-PARTY-NOTICES`, ADR 0048); `cargo
xtask check --only docs` green, and the formal stages and conformance replay when the model
changed.
Note (GH-00R, done; review fixes 2026-11-11): the spec carries each fact's strength and citation (§1–§11), §12 is the
HW-02 remainder (eleven items), §13 the drafted App permission list. Design-changing findings went
model first into `formal/scaleset.qnt` (both flows, direct assignment capped by `maxCapacity`, the
trust gate of ADR 0090, a restarted numbering recovered, a dormant scale set re-created) and into
the cards GH-02H, KER-06G, GH-08, GH-09, GH-10 and GH-07 and the notes on GH-01, GH-03, GH-04, CP-05, SEC-01,
E2E-02 and VER-02. Ids were already `u64`; in code only doc comments changed (`demand` marked
experimental, the HW-02 item numbers).

#### GH-01 `mayfly-fake-github`
Cites: `doc/github-scaleset.md`, ver §7.3, ADRs 0012, 0028, 0040, 0048. An Axum fake built from
the spec as GH-00R settles it, never from upstream's tests, test server or fixtures (ADR 0048),
importing no production crate: the auth chain (installation token, registration token as an
auth step only, runner-registration with short-lived admin JWTs signed by a key generated at
test time), scale-set lookup and create, one live session per scale set (409 on a second),
refresh and delete, the long poll with a 202 hold and redelivery until delete, the 50-message
cap, statistics, acquire, JIT, runner get/list/remove, and a scripted job-queue control API for
e2e. Fault knobs: 401, 403, 409, 422, 429 with `Retry-After`, a rate-limited 403, a response
dropped after its effect, a stalled poll, session expiry. Every behaviour GH-00R leaves
client-assumed or open is a named knob or assumption until it is server-observed (GH-00, in
HW-02's session). A contract suite for the `ScaleSetApi` and
`RunnerRegistry` wire behaviour runs against the fake and, owner-gated, against a live
disposable organisation (HW-02).
Accept: its own tests; the contract suite green against the fake, and its own tests prove a
deliberately broken fake fails it (ver §5); the live run listed as pending (owner).
Note (GH-00R): the fake serves both flows of spec §6.1, selected per fake: github.com's direct
assignment (a `JobAssigned` with `runnerRequestId` 0, no offer, nothing assigned beyond the last
poll's `maxCapacity`, so 0 assigns nothing) and GHES's offers with acquire and `acquirablejobs`
(200 or 204); release and requeue of an assigned job no runner takes, three times, then failed;
409 `RunnerScaleSetSessionConflictException` on a second session; a refresh answering 400
`RunnerScaleSetSessionExpiredException`; a 200 with an empty body; runner removal answering 204
for an absent runner and 400 or 409 `JobStillRunningException` for a busy one (knob); 429
`ConfigureTooManyRunnersException` on JIT; dormant deletion of a scale set (404 after); a
restarted message numbering; and the REST workflow-run lookup and cancel routes of ADR 0090 (a
run with `head_repository` differing from `repository`, a lookup that fails, a cancel answering
202, 409 or lost), the fork-PR setting route and the runner-group read of the public-repository
report (spec §2, §6.2). Each client-assumed or open behaviour is a named knob.
Note (GH-01, done): `Knobs` names every client-assumed or open behaviour with its HW-02 item;
`Fault` covers the status overrides, `Retry-After`, the rate-limited 403, the 200 with an empty
body, a stall, a response dropped after its effect and a delay; the control API (`/_fake/`, and
the same as methods) queues, starts, completes, releases and cancels jobs, expires a session or
its token, deletes a dormant scale set, restarts a numbering and dumps the state without tokens.
The wire contract is `mayfly_fake_github::contract` (WC-01..WC-15, ver §7.3); its live run needs
a `WireWorld` over a TLS client and the App's credentials, which HW-02 adds (owner, pending).

#### GH-02 GitHub App auth and HTTP client
Cites: `doc/github-scaleset.md` §1, §2, §8, plan §7.1, ADRs 0014, 0033, 0045, 0048. The App JWT
(RS256, backdated issue, ≤ 10 min) from a `SecretProvider` key, the installation token, the
registration token and the runner-registration exchange to the admin token and service URL,
with lazy single-flight refresh 60 s before expiry; reqwest + rustls; the retry policy of spec
§8 as plain values (transport errors, 429, 5xx except 501; exponential backoff with jitter from
the randomness port; `Retry-After` honoured; rate-limit classification of 403 and 429), every
request with a deadline; request metrics with bounded labels; error text without query strings
or bodies.
Accept: tests against fake-github under `tokio::time::pause`; no token in Debug output or errors;
admin-token refresh exercised by a short-lived token.
ADR 0045: the client reads the installation's granted permissions so `mayfly doctor` can warn when
they exceed the published minimal list (the list is drafted by GH-00R from GitHub's documentation
and verified by GH-00/HW-02).

#### GH-03 Scale Set client
Cites: `doc/github-scaleset.md` §2-§7, plan §7.2, §7.4, ADRs 0040, 0048. The `ScaleSetApi` and
`RunnerRegistry` port implementations in `mayfly-adapter-github` on GH-02's client: scale set
lookup and create (never delete, ADR 0040), session create, refresh on 401 and delete, the long
poll with `lastMessageId` and `X-ScaleSetMaxCapacity`, message decoding in arrival order with
unknown types kept as protocol drift, ack, acquire returning the observed acquired set, JIT
generation, runner get/list/remove by id. Recorded, redacted fixtures
(`tests/fixtures/github-scaleset/`) are the contract: synthetic and labelled so until GH-00's
capture replaces them, replayed by a fixture replayer and run against fake-github.
Accept: session expiry, 409 on open, 429, ack after a lost response, partial acquire, JIT name
collision and busy-runner removal cases.
DEC-01: organisation scope (repository scope for tests); scale sets never deleted by the client
(ADR 0040); runner list/get/delete by id for CP-05.
Note (GH-02 review): `messageQueueUrl` receives the queue token, so it passes the same rule as the
Actions service URL and the configured bases (`credential_base_problem`: https, or http only to
loopback; no query, fragment or user info) before any call, refused as protocol drift otherwise.
Note (GH-00R): classify errors by `typeName` only, never by status (spec §2); a refresh answering
`RunnerScaleSetSessionExpiredException` is a lost session, created anew, never refreshed again;
a 200 whose body is empty or undecodable is a transient poll failure (no record, no ack); a
remove answering 204 is "gone", not proof that mayfly removed it; a create or read answering 404
for the journaled scale set reports it gone (KER-06G re-creates it); `JobAssigned` decodes with
`runnerRequestId` 0 and its classifying fields (repository, owner, event, labels) as optional,
missing meaning unclassifiable; on GHES, after a session opens with available or assigned jobs in
its statistics, list `acquirablejobs` and hand them to the domain as offers (spec §6.1). Fixture
cases add: session expired on refresh, 200 with empty body, 204 for an absent runner, a busy
runner at 400, direct assignment with request id 0. The listener's duplicate check follows
KER-06G: a receipt counts as a duplicate only for the cursor's id.
Note (GH-03, as built): the ports are `mayfly_control::github` (`ScaleSetApi`, `RunnerRegistry`,
their values and the failure classes, decided by `typeName` before status); no earlier card
defined them. The adapter's `ScaleSetClient` holds each session's queue URL and token (never
crossing the port; the session id does), refreshes on 401 once for racing callers, drops a session
whose refresh answers expired, passes every queue URL through `credential_base_problem`, sends
`api-version` in every service call's query and the query to the fake in process, and decodes
messages through its own ACL (`wire.rs`: arrival order, unknown types as `MessageItem::Unknown`,
bounded strings). A session's refreshes are serialised per scale set. A 404 reads as the scale set
gone only on a session create or a scale-set read; on a session delete it is done, on a refresh the
session is lost. A create answering an unusable session deletes it at once (best effort) and
returns drift. The contract is `mayfly_testkit::contracts::scaleset` (SS-01..SS-13,
RR-01..RR-04) over `FakeScaleSetApi`/`FakeRunnerRegistry`, the adapter over fake-github (both
flows) and the adapter over the synthetic recordings in
`crates/mayfly-adapter-github/tests/fixtures/github-scaleset/` (one per case, replayed strictly);
`NoCursorApi`, `RetryAfterIgnoringApi` and `NameGuessingRegistry` fail SS-04, SS-06 and RR-02.
Left to later cards: the GH-02H host suffix and HTTP/2 health, the run lookup and cancel (GH-10),
the listener (GH-04). The live run is HW-02's (owner, pending).

#### GH-04 Listener use case
Cites: plan §7.2, KER-06, `doc/github-scaleset.md` §3, §5, §6, §9 (ADR 0048). Poll → record
(inbox + statistics + desired + the acquire plan: `RecordMessage` runs `PlanAcquire` and
journals it before the call) → ack, and `AcquireJobs` for exactly the event's `acquire` list →
`RecordAcquireResult` (KER-06); empty poll still reconciles; never blocks on VM work; the session
id and the last acked message id are journaled for crash recovery.
Accept: component tests F08, F09, F10, F11, F25, F27 (ver §8.4) on fakes. (KER-06G) Each poll
sends `ScaleSetState::wire_max()` (pinned while a refusal sink is up), never
`CapacityApplied.wire_max`, a snapshot; a receipt counts as a `DuplicateMessage` only when
`ScaleSetState::is_duplicate(id)`, and a reused id with a receipt is recorded anew under its own
command id (a component test for each).
DEC-01: the record step is one unit with `InboxKey { github, message_id }`; ack after commit;
`DuplicateMessage` acked without a write; `PlanAcquire` before `AcquireJobs` (I23, I32); wire
behaviour of pause, drain and safe mode (ADR 0029); adds F41, F42, F44.
ES-03 (ADR 0041 rule 6): a refused command's unit carries no inbox key, so `inbox_contains` stays
false after a refusal. The listener acks a refused message once `save` answered
`Outcome::Refused` (the refusal receipt committed), never by `inbox_contains`; a redelivery after
a lost ack is answered by that receipt while its bound streams are unchanged and decided afresh
once they moved. A component test pins the ack of a refused message and its redelivery.
Note (GH-00R): on github.com there is no acquire: the record step classifies each `JobAssigned`
(KER-06G) and the reconciler starts a runner only through KER-06G's gate. A gap between
`totalAssignedJobs` and running jobs that stays wide (spec §3.4, a stale count GitHub keeps across
session re-creates) is a metric and an operator alarm, never a reason to delete the scale set.
Component tests add: an assigned untrusted job refused and acked, no runner started while it is
assigned; a restarted numbering recorded and the session kept; a 404 on create re-ensures.
Note (GH-03 review): `PolledMessage::statistics` is `None` when the envelope lacked any of the
seven counts; record such a message without statistics (an older count is never replaced by
none) and count it as protocol drift, as an unknown type is. A `ProtocolDrift` from
`create_session` journals no session: the client deletes the session GitHub made, best effort
(the error's detail says whether that went through). When that delete fails, the session may still
block the next create: the 409 handling of A3 applies as for any conflict.
Note (CP-05): P12 is the listener's to wire, since its input is the recorded `JobStarted` and
`JobCompleted`: find the registration by the runner's name (the attempt's VM name),
`BindJob` on the attempt and `RecordConsumed` on the registration, `RecordCompleted{result}`,
then `RequestRetirement{job_done}` once the runner exited or the grace passed. CP-05's manager
leaves those commands to it and reads their results (a consumed or completed registration is
still removed by id before a stop).
Note (GH-04, as built): `mayfly_control::listener`. `Listener::tick` takes one step of
`formal/scaleset.qnt`'s listener (ensure or re-create, delete the stale session, open with a
30 s backoff doubling to 5 min, or one poll); the model's header names the mapping, and a
message without statistics is recorded with one unknown item added (drift). A poll sends
`ScaleSetState::wire_max()` with `lastMessageId` = the journaled cursor; a record consumes
`InboxKey{gh-<session>, <id>}` under the command id `(session, message)`; the cursor's message
with its key consumed is a duplicate acked without a write, any other consumed id is recorded
anew under an id derived with the stream head; the ack follows an accepted or duplicate save and
is retried, never re-acquiring. A refused message is never acked, following `formal/scaleset.qnt`
(`ack` requires the record; acking a refusal is its `ackBeforeRecord` mutant), which supersedes
the ES-03 sentence above: its refusal consumed no key (ADR 0041 rule 6), so GitHub redelivers it
and the next session records it; `stale_run` stops the listener (`ListenerError::Fenced`). The
acquire is the journaled `MessageRecorded.acquire` list (only a 400 refuses the batch), and the
pending set is asked again while open after a lost answer, under its own backoff that an answered
poll does not end. A poll answered `NoSession` is a
restart (`RecordSessionLoss{restarted}`), `SessionExpired` a loss, an unavailable or throttled poll
keeps the session. Every failed GitHub call backs off (30 s doubling to 5 min, `Tick::Waiting`),
and only a poll that answers ends the run of failures; the port carries no `Retry-After` past the
client's deadline, and the aggregate has no degraded cause for repeated call failures (left so). An empty poll kicks the scale-set stream. The
assigned-running gap beyond the jobs the stream knows is in every poll's report and logged once at
WARN (`assigned_jobs_gap_persists`) after 15 min; there is no metric in the control plane yet
(RT-07 or OPS wire one). P12: `JobFacts`, a durable consumer of `MessageRecorded`, binds and
consumes on `JobStarted` (registration found by runner name, else id; a runner that took its job
before its launch was journaled is consumed now and bound by the registration manager once its
attempt listens, so the stream is never blocked) and records
consumed and completed on `JobCompleted` (one without a `runnerId` is unmatched: GH-12); the
registration manager retires a finished attempt whose job
completed (`job_done`). Component tests `crates/mayfly-control/tests/store/listener.rs` (F08,
F09, F10, F11, F25, F27, F42, F44, the KER-06G and ES-03 cases, the GH-00R and GH-03 notes) and
`tests/store/registration.rs::should_bind_complete_and_retire_the_attempt_when_its_runner_takes_a_job`.
The testkit fake gained `drop_next_poll`, `lose_next_acquire_answer`, `script_message`,
`complete_job`, `restart_client` and accessors; its `JobStarted` names a VM runner as the ACL does.
Left open: listing `acquirablejobs` when a GHES session opens (GH-11); P12's grace G and probe
for a job that ended while its runner never reports its exit (GH-12); the daemon's driver, its
local lease, the job-facts consumer's registration and the gap's metric (RT-07).

#### GH-11 GHES: the acquirable jobs listed when a session opens
*Not planned (owner, 2026-12-22), see GH-15.*
Cites: `doc/github-scaleset.md` §6.1, plan §7.2 step 5, `formal/scaleset.qnt`, GH-03's GH-00R
note, GH-04's note. Found at GH-04 (2026-11-13): an offer made while no session lived is not
offered again to the next one, so a GHES listener lists `acquirablejobs` after a session opens
whose initial statistics show available or assigned jobs (client-assumed, spec §6.1). The
`ScaleSet` aggregate plans offers only inside `RecordMessage`, and the model has no such step.
Model first: an action that lists the offers GitHub holds for the set after `openSession` and
plans them with `offerStep` against the same budget (I23, I32, `noDoubleReservationPerRequest`:
an offer listed and later delivered in a message is reserved once), a scenario for each and a
negative control; then a new command (`RecordAcquirableJobs{session_id, offers}`, its event a
new type with a golden fixture, `DETERMINISM_CASES` accepted and refused), and the listener lists
them once per opened session (only on GHES: the flow is the pool's, never guessed) and acquires the
journaled plan as it does a message's. github.com never calls it.
Accept: model scenarios and the negative control; aggregate rules and a property test on the new
command; a listener component test over the fake's acquire flow: an offer made while no session
lived is acquired once after the open, and not again when a message delivers it later.

#### GH-12 P12's grace: a job ended whose runner never reports its exit
*Extended 2026-11-13 (owner, at DP-09's intake): the second part at the end of this card.*
Cites: dm P12, P11, I14, I21; `formal/lifecycle.qnt`, `formal/registration.qnt`; ADR 0038;
`doc/github-scaleset.md` §4.1 (a held poll delivers `JobCompleted` up to a hold late), §6.3
(a deregistered runner may keep running), GH-04's note. Found at GH-04 (2026-11-13): GH-04
retires a finished attempt (its runner exited) whose registration completed (`job_done`). P12's
other branch, "or grace G expires (then probe)", is not built: G is defined nowhere, and an
attempt in `Busy` refuses `RequestRetirement` (`busy`), so a job that completed while its runner
never reported its exit (a lost `RunnerExited`, a runner process that lingers) holds its VM and
slot until the attempt's own deadlines act. Model first (`lifecycle.qnt`: a busy attempt whose
job is known over may be retired through P11's deregistration first; the negative control: a
retirement before the job is known over violates I14/I21), then the attempt's rule and the
registration manager's step: once the registration is `Completed` for G with the runner not
exited, probe the runner by its journaled id (`get_runner`): absent or offline is retired
`job_done` (deregistration by id first, P11); online and busy (a new job bound to a reused runner
is impossible for a JIT runner, so this is drift) is reported and probed again after G; online and
idle is retired the same way (its process outlives its job, spec §6.3).
Proposed default, for the owner to confirm when this is picked up: **G = 5 minutes**. Reasoning:
`JobCompleted` already arrives up to one long-poll hold (about 50 s) after the job ended, and an
ephemeral runner exits within seconds of finishing, so a healthy runner's exit is normally
journaled long before G; 5 minutes leaves room for log upload and the guest's own shutdown, matches
the registration manager's other tuning values (`busy_retry` 5 min, above `online_deadline` 2 min),
and costs at most one slot for 5 minutes per lost exit, while a shorter G would probe GitHub for
runners that are about to exit. A tuning value, never below the hold plus the runner's exit.
Accept: model scenarios and the negative control; attempt rules for the new transition with
`DETERMINISM_CASES`; component tests: a completed job whose runner exits is retired at once (no
probe); one whose exit never comes is probed after G and retired, its runner deregistered by id
first; a busy answer withdraws nothing it should not (I21).

Note (RT-07's review): DP-09 observes a runner's exit from the guest's status; this grace is the
fallback when that observation misses an exit (a lost status, a runner that lingers).
**Second part (2026-11-13, DP-09's intake): an exit without a completed job.** The mirror case:
DP-09 records `RunnerExited`, but the registration never completes, because the runner exited
before binding any job (Listening to `Finished`: a runner that crashed or refused its config) or
because the job's `JobCompleted` never arrives (lost, or one without a `runnerId`, GH-04's
limitation). Today the registration manager retires a `Finished` attempt only once its
registration is `Completed`, so such an attempt holds its VM and slot for good. Model first
(`lifecycle.qnt` and `registration.qnt`: a finished attempt with no completed job is retired; a
runner of its registration GitHub may still list, registered and offline since it took no job,
is removed by its journaled id first; the negative control: a stop before that removal while the
runner is listed), then the rule: retire it with an existing reason (no new `RetireReason`
variant, so no event schema change; `GuestDied` or `VmStopped`, chosen when the card is picked
up), after a deregistration by id when the registration holds a runner id and no job completed
(P11's `retirement_step`; a busy answer is impossible for an exited runner and is reported as
drift), after G and the probe, as above, whether a job was bound and its `JobCompleted` is missing
or none was (owner, 2026-12-22; first written "at once when no job was bound"). Also record and
settle the domain model's mismatch: U7 says
`RunnerExited` while `Busy` becomes `AttemptRetired{guest_died}`, while the code (and
`lifecycle.qnt`) goes `Busy` to `Finished` and waits for the job's completion; the doc or the
rule changes, on the record.
Accept (second part): model scenarios and the negative control; the attempt's or the manager's
rules with `DETERMINISM_CASES` where the attempt changes; component tests: a runner that exits
listening is probed after G and retired, its runner removed by id first; a short job whose start
and end are read after its runner's exit ends `job_done`, its result recorded; one whose job's
completion never comes is
probed after G and retired; under `mayflyd` over fake-tart, a launch whose `job_ms` ends with no
job started is retired, its VM deleted and its slot released.
Decided (owner, 2026-12-21): **G is 5 minutes by default and configurable**, and the configuration
refuses a value below the long-poll hold plus the runner's exit time.
Decided (owner, 2026-12-22): **a runner that exits with no job bound waits the same G**, then is
probed by its journaled id and retired, removed from GitHub first where it may still be listed.
`JobStarted` can arrive about 48 s late (p90), so a short job often looks unbound at its runner's
exit. This replaces this card's "at once".
Decided (owner, 2026-12-22): **the breaker counts such an exit** (P15) when G is over and the probe
did not say busy, and CP-06 is done before HW-03's cutover; the watched canary may run first.
Decided (orchestrator, an implementation choice, 2026-12-22): a finished attempt with no job bound
goes on refusing a late `BindJob` (`job_already_bound`). The registration is the record of such a
job and its result, and the attempt's `job_done` then waits for P11's removal by id. *Considered
and not taken:* recording the late job on the finished attempt. It changes what `JobBound` means to
`evolve`, which makes the attempt `Busy`: an older build would read a finished attempt as busy; and
it reads `i06CompletedNeverServesAgain` anew, since the binding would come after the attempt was
done.
Note (GH-12, as built).
*The floor* is `mayfly_composition::config::JOB_END_GRACE_FLOOR`, 60 s: the hold, 50 s
(`mayfly_control::github::LONG_POLL_HOLD`, spec §4.1), plus the runner's exit time as mayfly sees
it, 10 s (`RUNNER_STATUS_EVERY`, the longest an exit waits for the data plane's next read). The key is
`[github] job_end_grace`; the 10 s stands for the exit time and does not measure the runner's
shutdown, and the 50 s is GitHub's "about 50 s". The number 60 s, and the cap of a day, are this
task's, not the owner's. Both sides of the boundary are pinned by
`tests/config.rs::should_refuse_the_job_end_grace_when_it_is_below_the_poll_hold_and_the_exit`.
Not the adapter's two-minute bound of a poll attempt: that bounds a stalled call, not the hold.
*The reason* (left to pick-up): both existing ones, by what the runner exited from, as the attempt
already names a VM that stops: `guest_died` when a job is known, `vm_stopped` when none is (kept on
2026-12-22: the breaker can tell it from the other `vm_stopped` ends, CP-06's note). One
reason for both would call a runner that never served a death under a job, or the reverse.
*U7* (left to pick-up): the domain model is corrected to the code and the model (`Busy` to
`Finished`, then the completion or G), with a dated note there. The documented rule was not the
safer one: every healthy job's runner exits, normally before its `JobCompleted` is read, so it
would have retired every finished job as `guest_died`.
*The late job (2026-12-22):* within G its `JobStarted` and `JobCompleted` are accepted by the
registration, and the next step retires the attempt `job_done`, with no probe, once the removal by
id is answered: one removal call per short job, normally "gone" at once; unanswered, it holds the
VM rather than stopping it
(`job_end.rs::should_finish_a_short_job_as_done_when_its_start_and_end_are_read_after_the_exit`).
With the start alone, G still runs from the exit and the attempt ends `guest_died` after the probe
(`should_retire_as_a_dead_guest_after_the_probe_when_only_the_start_of_a_late_job_arrives`). A
retirement requested meanwhile waits for no G
(`should_not_wait_out_the_grace_when_a_drain_or_an_operator_retires_an_exited_runner`).
*The attempt:* no new command or event. `RequestRetirement{job_done}` is accepted while `Busy` (the
reason carries the policy's evidence that the job is over) and waits for P11; every other reason is
still refused `busy`. From `Finished`, a retirement waits for P11 when no job was bound, whatever its
reason, or for `guest_died`.
*The manager:* `half_ended` and the grace in `registration/manager.rs`. G runs from when the manager
first sees one end without the other, in memory: a restart, and each new run of one process
(`GithubRun::new`), begins it again (a reading of the journal's time would expire it over an outage,
before the late exits and completions are read); a requested retirement is journaled and goes on. It
is timed by the delivery ledger's store clock, anchored to the monotonic clock, so a host's sleep
does not count. Nothing bounds a daemon whose runs all end sooner than G: an attempt has no
deadline of its own. While G runs the attempt holds its slot, so a newly assigned job may wait up to
G plus the pass interval. An answer without `busy`
(its shape is client-assumed) is left to the removal by id, which GitHub refuses while a job runs.
A `Busy` attempt whose registration is already deregistered (a leaked runner removed) is covered
too, as `job_done` with no completion recorded: GitHub refuses the removal of a runner that runs a
job (`deregisteredRunsNoJob`). So is a finished one, which before was held for good.
*Models:* `lifecycle.qnt` (`jobCompletes`, `retireJobDone`, `retireExitedMidJob`, three invariants,
seven regression traces) and `registration.qnt` (`runnerExits`, `jobCompletionLost`, the late
messages, `retireOnProbe`, `noStopUnderAJob`, `deregisteredRunsNoJob`, `graceLosesNoJob`);
`doc/formal-models.md`, which also says why their scenarios and the bounded verification, not simulation, are the evidence. Both
models passed `cargo xtask formal-verify` (Apalache 0.62.1, 2026-12-22).
*Pinned by* `mayfly-control`'s `tests/store/registration/job_end.rs`, `mayfly-control-domain`'s
`tests/attempt/lifecycle.rs`, `mayfly-conformance`'s `tests/lifecycle.rs`, and under `mayflyd`
`tests/daemon.rs::placement::should_deregister_delete_and_release_when_a_launched_runner_exits_without_a_job`.
The daemon test runs `mayflyd` until the exit is recorded, then a second run in the test's process
with a grace of two seconds through a test
seam (`mayfly_composition::supervise::Seams`), which no configuration, flag or variable reaches; the
floor is unchanged.
*Limitations.* (1) An image whose runner crashes at launch still loops, more slowly: about one start
per G and slot, which it holds meanwhile, until CP-06's breaker. (2) A job's facts read later than G
are refused `terminal` and its result is not recorded; so are those of an exited runner that was
presumed leaked, or that something else retired, within G. A leaked runner that has not exited has no
grace at all: if its removal is answered before its `JobCompleted` is read, that job's result is
refused. (3) The attempt's own stream has no
`JobBound` for a job read after its runner's exit: `mayfly status` shows no job for it, and a
result must be read from the registration. Nothing reads one from the attempt's stream today
(checked 2026-12-22: `status`, the metrics); RT-04B's counter is told so on its card. (4) The
reconciler requests no retirement for a finished attempt, so the drain of a pool or a host completes
only once G is over for one that exited unbound, as it does for a missing completion. Terminal mode's
graceful stop waits on the same lease, so a G longer than what is left of `[shutdown] busy_wait` (30
min by default) ends it in P24. The wait is G plus up to one pass (a minute), longer while GitHub
answers busy or does not answer, and it begins again with each run.
*An orphaned handle (the review, 2026-12-22).* A restart during a launch orphans the JIT handle; the
runner may start and take a job all the same. Its attempt listens and refuses the job for good
(`jit_presumed_leaked`), but the manager asked it to bind on every step and reached none of its later
rules, a drain's retirement included, so with the runner's exit lost the VM and slot were held for
good (before this task too). Such a job is no longer offered: the registration is presumed leaked, the
runner removed by its id once GitHub stops answering busy, and the attempt retired
(`job_end.rs::should_remove_and_retire_an_orphaned_handles_runner_when_its_job_completed_and_its_exit_is_lost`,
`should_serve_a_drain_only_after_the_job_when_an_orphaned_handles_runner_runs_one`). No other choice of
the manager is one its stream refuses for good; one refused while a directive is in flight, or before
adoption, is only waiting
(`manager.rs::tests::should_choose_no_command_its_stream_refuses_for_good_when_every_state_is_tried`).
**Open follow-up:** a drain, or a graceful stop, retiring a finished attempt with no job bound at once.
The attempt accepts it; the reconciler would have to request it, model first, and a short job whose
messages are still unread would lose its result.
**Open follow-up:** neither end known. A `JobCompleted` that is lost or carries no `runnerId`,
together with a runner that lingers, leaves the attempt `Busy` with its registration `Consumed`:
no G runs, and the VM and slot are held for good (before this task too). A probe of a long-`Busy`
runner GitHub shows idle or gone would close it; how long is long, for jobs that may run for
hours, is to be decided.

#### GH-02H GitHub transport hardening
Cites: `doc/github-scaleset.md` §1, §4.1, §6.3, §8, ADRs 0045, 0048. Code on GH-02's client:
(1) when the API base is `https://api.github.com`, the Actions service URL and every queue URL
must have a host ending in `.actions.githubusercontent.com` (on top of `credential_base_problem`;
GHES keeps the https rule only); (2) HTTP/2 health: ping a silent connection (30 s, 10 s
timeout) or drop a connection whose attempt timed out, so a retry never reuses a dead one;
(3) 429 `ConfigureTooManyRunnersException` on JIT is a throttle of minutes: backed off within the
directive's deadline, never re-minted under a new name (I19).
Accept: tests over fake-github: a service URL on another host refused before any token is sent;
a stalled connection replaced on retry under `tokio::time::pause`; a JIT 429 backs off and
reports without a second name.

#### KER-06G `ScaleSet` aggregate follows GH-00R's model
Cites: `formal/scaleset.qnt` (GH-00R), `doc/github-scaleset.md` §3.1, §4.1, §4.3, §6, ADRs 0027,
0040, 0090. Rule 7: the model is already changed; this is the Rust side.
(1) **Assigned jobs** (ADR 0090, owner 2026-11-11 and 2026-11-12): `JobAssigned` facts carry
the classifying fields (repository, owner, `workflowRunId`, event, labels), keyed by `(jobId,
workflowRunId)`, never by `runnerRequestId` (0 on github.com); an assignment is `pending` until
its run lookup's observation (`RecordRunLookup{job, run facts | failed}`, from GH-10) classifies
it through a pure `demand::classify_assigned` (the pool's `allowed_repositories`, the scale set's
name, head repository against base, event); the stream keeps `pending`, `trusted` and `refused`
sets released by `JobStarted` or `JobCompleted`, a new assignment or a re-created scale set;
`AssignedJobRefused{reason}` is a journaled event and leads to a `StartSink` directive (once per
refusal, one sink at a time, only while nothing trusted or pending is known; the wire max pinned
at the assigned count while the sink is up, `demand::wire_max`) or, with `cancel_refused_runs`,
a `CancelRun` directive (once; its answer recorded); a pure `demand::runner_may_start` (a
classified-trusted job waiting, open and active; refusals hold nothing, GH-00S) gates the
reconciler's shortfall (CP-03) and minting. (2) **Restarted
numbering**: a session's first message strictly below the floor records `MessageIdsRestarted`,
applies as new, and restarts cursor and floor; later regressions still degrade. A message is a
`DuplicateMessage` only when its receipt exists and its id equals the cursor; any other id at or
below the cursor degrades (the receipt check alone would drop a reused id silently). (3) **Re-ensure**: a 404 for the
journaled scale set returns the stream to `Unconfigured`; `RecordScaleSetRecreated{id}` resets
cursor and floor and drops reservations, classifications and refusals on that observation.
New events are new types (schema 1), with golden fixtures and `DETERMINISM_CASES` accepted and
refused.
`demand::trust` takes the pool's `allowed_events` (default: `push`, `pull_request` from the base
repository, `workflow_dispatch`, `schedule`, `merge_group`, `release`; owner, 2026-11-12); every
other event is refused. A new assignment of a job replaces its earlier classification. Every
refusal is logged at WARN as `job_refused` (`repository`, `event`, `reason`, `run_id`).
Accept: rules and property tests naming the model's invariants `vmOnlyForAJobClassifiedTrusted`,
`assignedJobsClassified`, `cancelOnlyRefused`, `sinkOnlyForARefusedJob` and the renumbered branch
of `a1RefutationIsFlagged`; the mutants RUN_ASSIGNED and CANCEL_ANY fail them
(`noStepOfAnUntrustedJobRuns` and `sinkRunsNoStep` are the hook's, IMG-02 and IMG-03).
Note (KER-06G, as built): the trust policy enters the stream as `ApplyTrustPolicy`
(`TrustPolicyApplied`; none applied refuses every assignment) and the scale set's name is part of
it (an assignment's labels must name the set); the 404 is its own observation,
`RecordScaleSetVanished{id}` (`ScaleSetVanished`, back to `Unconfigured`; `EnsureScaleSet` is then
refused `scale_set_vanished`), before `RecordScaleSetRecreated{id}`; `StartSink` journals
`SinkStarted`, `RecordSinkEnded` lifts the pin, `RecordCancelAnswer` journals `CancelAnswered`, and
`ScaleSetState::refusal_action` names the next sink or cancel. The duplicate rule is
`ScaleSetState::is_duplicate` for the listener (GH-04: a receipt for any other id is recorded anew
under its own command id). The `job_refused` WARN log and the reconciler's use of
`runner_may_start` are wired by GH-08, where the use cases that record lookups live. Golden
fixtures were added, none rewritten; the decisions and matrix goldens were regenerated (a
session's first message below its floor now restarts, an earlier id later in a session degrades).
The scaleset conformance driver is VER-02's; the stream's state carries the model's `pending`,
`trusted`, `refused`, `cancelTried`, `sinkLive`, `sinkTried` and `renumbered` for it.
Review fixes (KER-06G): a `JobAssigned` without an event name is unclassifiable; pending and
trusted entries keep their `runnerRequestId`, and an acquire answer that names one drops it, so a
GHES job assigned while its acquire answer was lost counts once (the model's `acquired ∪
trusted`); a changed trust policy sends every trusted job back to `pending` for a new lookup (the
aggregate's own fail-closed rule: the model's `TRUST` is fixed). Gaps kept on the record: a
`JobAssigned` with no `jobId` or `workflowRunId` cannot be keyed, so it is never trusted and backs
no runner, but no refusal is journaled and no sink or cancel can target it (HW-02 item 8 shows
whether github.com ever omits them; the hook still fails it); the scale set's name is carried in
the trust policy rather than taken from `ScaleSetEnsured`, which does not hold it (adding it
there is an optional field on an existing event, left to GH-08 if wanted).

#### GH-08 Trust on github.com
Cites: ADR 0090 (owner, 2026-11-11 and 2026-11-12), `doc/github-scaleset.md` §2, §6.2, §13, ADR
0045. Config: a pool's `allowed_repositories` (required on github.com; full names; public allowed;
refused empty), `allowed_events` (default the list of ADR 0090) and `cancel_refused_runs`
(default false); an organisation's `check_fork_pr_setting` (default
false); an enterprise scope is refused with a message naming ADR 0040. Start-up and before every
session open: the scale set exists (or is created) and its session is reachable; nothing about
runner groups or the GitHub plan. With `check_fork_pr_setting`, the start-up read of the
organisation's fork-PR setting for private repositories refuses the organisation's pools (an
operator-visible state with the reason, `doctor` shows it) when
`run_workflows_from_fork_pull_requests` is true. `doctor` checks the App's permissions against
what the pools' options need (ADR 0045). Public repositories: it reads the scale set's runner
group (`GET /orgs/{org}/actions/runner-groups/{group_id}`, "Self-hosted runners") and reports, at
start-up and in `doctor`, each allowed repository that is public while the group's
`allows_public_repositories` is false (GitHub routes it nothing then); a report, not a refusal.
Wires KER-06G's classification and GH-10's lookup and cancel into the listener and the
reconciler, and hands the pool's lists to the launcher for the hook (IMG-02).
Accept: tests over fake-github: a public allowed repository's trusted job runs; a fork's run, an
unlisted repository and a failed lookup are refused end to end and no runner is started for
them; a trusted job's runner starts beside a refused one; with `cancel_refused_runs` the refused
run is cancelled; with
`check_fork_pr_setting` an enabled fork setting refuses to start and a disabled one starts; a
public allowed repository behind a group that does not admit public repositories is reported.
(KER-06G) Every `AssignedJobRefused` is logged at WARN as `job_refused` (`repository`, `event`,
`reason`, `run_id`, from the lookup's command), and the reconciler starts and mints a runner only
while `ScaleSetState::runner_may_start(idle)` holds (a test for each); the pool's settings reach
the stream as `ApplyTrustPolicy`.
Note (RT-07): `mayflyd` now drives the listener and `JobFacts`, so what is left here runs under
the daemon as soon as the classification is recorded; until then a `JobAssigned` on github.com
is recorded and never granted (RT-07's daemon test uses GHES's offer flow for its mint).
Note (CP-09): the reconciler's half is built: its grant reads `runner_may_start` from the
`scale_sets` projection's `waiting` and `active`
(`crates/mayfly-control/tests/store/activation.rs::should_grant_nothing_when_no_runner_may_start`),
and the registration manager mints only for an attempt the grant activated; what is left here
is recording the lookups and acquisitions under `mayflyd` that make `waiting` non-zero.
Note (GH-08, as built): the listener applies `PoolConfig::trust_policy` (`ApplyTrustPolicy`) when
the stream's differs and looks up the pending assignments before each poll and after each
record, at most `lookups_per_tick` (4) in one tick, so a backlog delays the poll and its ack by a
bounded number of lookups. An `unavailable` or `throttled` lookup holds that job alone for the
call backoff, doubling (no job holds another's), and refuses it only at the third in a row; any
definite failure refuses at once. It logs `job_refused` at WARN for each refusal it records and
sends each due `RefusalAction::CancelRun` through `cancel_refused` with the assignment's
repository, which the stream now keeps while the job is refused (`refused_repositories`, state
only, no event change; a lost answer holds cancels for a doubling backoff). No model change: the
listener performs `lookupRun` and `cancelRun`. Repository names compare ignoring ASCII case, as
GitHub's do, in the classification (`RepositoryName::same`) and in the configuration's
duplicate check. `allowed_events` takes only a subset of ADR 0090's list (adding an event is a
new decision, its point 2): `pull_request_target`, `workflow_run`, `issue_comment` and any other
event are refused naming ADR 0090. `mayflyd` reads the App's permissions against what the
options need ("Metadata: Read-only" is neither needed nor counted as excess: GitHub grants it
with any repository permission and mayfly does not use it, ADR 0045), then the fork-PR setting
before any listener starts: no listener starts for the run when fork workflows run; while the
read fails the listeners wait and it is read again (fail closed), `unread` with no definite
answer, `denied` on a 403 or 404, which `doctor` fails. Once a pool's scale set is ensured, its
runner group is read beside the ticks (never delaying a session open or a poll); a group that
admits no public repository, for a pool listing allowed repositories, is reported as a possible
problem. mayfly does not read a repository's visibility (ADR 0045), so the report names no
repository as public, and a repository that does not exist or is out of reach shows up as its
jobs' `lookup_failed` refusals instead. `doctor` shows all this as `github_trust` (`trust`
request; fail for the fork setting on or denied, or a missing permission; warn otherwise).
Deviations: the hand-off of the pool's lists to the launcher is left to IMG-02, whose card
already holds it with the launcher contract test (it changes the `Launch` directive). Logs are
not asserted (fnd §5: tests do not assert log lines), so the card's "a test for each" is met for
the journaled facts the logs accompany (`AssignedJobRefused`, the desk's `trust` report), not
for `job_refused`, `pools_refused_fork_pr_setting` or `app_permission_missing` themselves;
`mayflyd` installs no subscriber yet (RT-04's note). The reconciler's gate is CP-09's test.
Limitations: `throttled` does not read GitHub's `Retry-After`, so a secondary rate limit longer
than the backoffs refuses the trusted jobs it outlasts (they fail closed); a GHE.com host
(`api.<subdomain>.ghe.com`) is not recognised as github.com, so its pools get no
`allowed_repositories` requirement (an empty list there still refuses every assignment).
For the release notes: a github.com configuration without `allowed_repositories` is now refused
at start-up, and an older build refuses the new keys (`allowed_repositories`, `allowed_events`,
`cancel_refused_runs`, `check_fork_pr_setting`), so rolling back means removing them first.
Pinned by `crates/mayfly-control/tests/store/listener.rs` (the GH-08 section),
`crates/mayfly-control-domain/tests/demand.rs::should_compare_repositories_ignoring_case_when_an_assignment_is_classified`,
`crates/mayfly-composition/src/trust.rs` (`should_keep_the_listeners_waiting_when_the_fork_setting_is_not_read`),
the `trust_*` config fixtures and
`crates/mayfly-composition/tests/daemon.rs` (`github::should_refuse_every_pool_and_report_it_when_fork_workflows_run`,
`github::should_serve_no_pool_and_fail_doctor_when_the_fork_setting_is_denied`,
`github::should_serve_the_pool_and_report_its_runner_group_when_the_fork_setting_is_off`,
`placement::should_mint_only_for_the_trusted_job_when_a_forks_run_is_assigned_beside_it`,
`placement::should_cancel_each_refused_run_and_mint_for_the_trusted_job_when_cancel_refused_runs_is_on`).

#### GH-09 (Withdrawn) Operator release of a refusal
Withdrawn by GH-00S (owner, 2026-11-12, ADR 0090 amended): refused jobs hold nothing any more
(every runner's hook fails an untrusted job, and a refusal sink or a cancel disposes of a refused
one), so neither the release window nor an operator release is needed.

#### GH-10 Workflow-run lookup and cancel
Cites: ADR 0090 (owner, 2026-11-12), `doc/github-scaleset.md` §2, §6.2, §13. In
`mayfly-adapter-github`, with the installation token: `GET
/repos/{owner}/{repo}/actions/runs/{run_id}` ("Actions: Read") for each pending assignment,
decoded into run facts (repository, head repository, event, actor), every request with a
deadline, a failure (error, timeout, 404, a missing field) answered as `failed` so the domain
refuses; `POST .../actions/runs/{run_id}/cancel` ("Actions: Write") for a `CancelRun` directive,
its answer (202, 409, an error, or none) recorded as an observation, never retried past one
answered attempt. Strings are untrusted input, length-bounded.
Accept: tests over fake-github: a fork's run decoded as one; a lookup timeout answered `failed`;
a cancel's 202, 409 and lost answer each recorded; no token in an error.
Note (KER-06G review): the domain compares head and base repositories by full name; a rename
between assignment and lookup reads as a mismatch (refused, the safe side). Decoding and comparing
`head_repository.id` against `repository.id` as well would close that; decide it here.
Note (GH-10, as built): decided to keep full names: the message carries no repository id, and
head and base come from one answer in which full names are unique, so ids would close nothing; a
rename still refuses (the safe side, `doc/github-scaleset.md` §6.2). The port is
`mayfly_control::github::WorkflowRuns` (`workflow_run`, `cancel_run`, the value `WorkflowRun`),
with `run_lookup` (any failure is `RunLookup::Failed`), `cancel_observation` (an answer is
`RecordCancelAnswer`, a lost one nothing) and `cancel_refused` (the call and its observation for
a `RefusalAction::CancelRun`). `ScaleSetClient` implements it on an installation token held until
60 s before its expiry (single-flight, dropped after a 401); one call deadline covers a call's
mint, its attempts and its resend after a 401. The lookup is retried by spec §8; the cancel is
one attempt (`ApiClient::call_once`): any status answer is its answer (2xx accepted, any other
refused), a 401, which did nothing, is resent once with a fresh token, and only no answer is an
error. A cancel that can never be sent is final, never due again: a repository that is not a
plain `owner/name` is refused with no request (a lookup of it fails as drift), and a refused job
whose assignment named no repository (an unclassifiable refusal) leaves the cancel queue through
`cancel_refused(…, None)`, which records `CancelAnswered{refused}` at once without a call. The
refused set holds only job keys, so GH-08 takes the repository from the job's `JobAssigned`. The
aggregate's behaviour is unchanged (no model change). `actor` is decoded into `WorkflowRun` only,
never into `RunFacts` or the journal. The contract is `mayfly_testkit::contracts::runs`
(WR-01..WR-05, CR-01..CR-03) over `FakeScaleSetApi` (its `start_run`, `inject_run`;
`ForkBlindRuns` fails WR-02, `RetryingCancelRuns` CR-02), the adapter over fake-github and the
recordings `wr-*.json`, `cr-*.json`; component tests in
`crates/mayfly-control/tests/store/listener.rs` record lookups and cancel answers through the
aggregate. Left to GH-08: calling them from the listener for each pending assignment and each
`RefusalAction::CancelRun`, with GH-04's call backoff on `Unavailable` and `Throttled`, and the
`job_refused` log.

#### GH-13 Pace run lookups for a burst
Open. Cites: CP-11's note (Lookups); GH-08. At most four run lookups are asked per listener tick, and
a tick can hold a poll of about 50 s, so the last VMs of a burst are cloned minutes later (about 9
for 50 jobs). Look up the pending jobs without waiting for the poll, within GitHub's rate budget and
without delaying the ack.
Accept: a component test that a burst's lookups do not wait for one poll per four jobs.

#### GH-14 A rate limit's reset becomes the stream's `retry_at`
Open. Cites: ADR 0093; `doc/event-store.md` §5; `mayfly_adapter_github::retry`. Found in LNK-01's
review: a durable consumer whose GitHub call is rate limited fails its `handle`, and the worker
retries it on its own jittered backoff (100 ms doubling to 60 s), about 10 times in the first minute
and about 3 times a minute after, for every failing stream. A `Retry-After` or a rate limit's reset
that fits the call budget is waited out inside the call; one beyond it is lost. Carry it out of the
failed `handle`, so the claim is released with it as `retry_at` (never earlier than the backoff,
bounded by a stated cap, so a wrong header cannot park a stream for ever).
Accept: a component test over the fake GitHub in which a limit resetting after the call budget leaves
the stream unasked until the reset, then asks it once; a failure that names no wait keeps the backoff;
a wait above the cap is cut to it.

#### GH-15 GitHub Enterprise Server is not planned
Open. The owner, 2026-12-22, asked when mayfly must stop taking jobs while it stops: "We don't plan
supporting enterprise server". Say so: a non-goal in plan §1.2, in §7.2's two flows and §11's
`[github]` keys, and in the configuration reference (`mayfly_composition::config`'s documentation).
Then list what exists only for it:
- the offer and acquire flow: `demand::decide_offer` and `plan_acquire`, the `ScaleSet` stream's
  reservations, the listener's acquire step, the client's `acquire_jobs` and `acquirable_jobs`, and GH-11,
  not built;
- `[github] api_url` and `web_url` for an Enterprise host (tests also use them for a loopback fake);
- `allowed_repositories` being optional off github.com;
- the acquire half of `formal/scaleset.qnt` (`initAcquire`) and its traces;
- `Flow::Acquire` in the fake and in the contract suites, and the offers' fixtures.
**Tests that use it to drive demand:** the walking skeleton, `mayfly-composition`'s `tests/daemon.rs`
(its launch and mint tests) and many of `mayfly-control`'s `tests/store/listener.rs`. They would have
to move to direct assignment before any of it could go.
**Open for the owner:** whether that code is then removed or kept, unsupported. This card removes
none. A removal needs its own card and ADR, since journaled events stay readable.
Accept: the non-goal in each place named; the list checked against the code; the question put to the
owner with the cost of each choice.

#### GH-07 Several organisations
Cites: ADR 0040 (amended 2026-11-11), `doc/github-scaleset.md` §1. One daemon serves pools in
several organisations, one scale set per pool in its organisation, with the same GitHub App
installed in each: per-organisation installation ids, tokens, start-up checks (GH-08) and
rate budgets; nothing shared between organisations but the App key. Enterprise scope stays
unsupported unless the owner asks (a new ADR on the classic token).
Accept: an e2e test over two fake organisations, each with its own scale set and installation;
a failure in one organisation leaves the other's pools running.
Depends on CP-11: two organisations are at least two pools on one host, where a listening runner
that is never retired can starve the other pool.
Depends on VER-10: the scheduling model is split before this card makes it grow.
Note (RT-04, owner, 2026-12-21): plan §12's per-pool GitHub gauges
(`mayfly_github_assigned_jobs{pool}`, `mayfly_github_assigned_jobs_gap{pool}`,
`mayfly_last_poll_age_seconds{pool}`) stay per pool, one scale set per pool per organisation;
this card settles whether any family gains an `{organisation}` label (bounded: organisations the
configuration names) and amends plan §12 with it.

#### E2E-02 ⛳ Scale-set end to end
Cites: plan §7.2, §9. `mayflyd` + fake-tart + fake-github: queue 1 job → 1 VM → job done → deleted;
queue 100 jobs with 2 slots → never more than 2 VMs, all jobs complete, no double provision;
cancel/reassign case.
Accept (reworded by the owner, 2026-12-22): e2e tests green in CI. On every push the backlog test
queues 100 jobs on 2 slots and runs the first four to their end: never more than 2 VMs, none
provisioned twice. All 100 run to their end under the same assertions in a weekly and by-hand job,
which is E2E-03.
DEC-01: adds the decline of an untrusted offer and a cancel during deregistration (F33).
Note (GH-00R, GH-00S): on fake-github's direct flow, adds the refusal of a fork's run and of an
unlisted repository's job (taken by a refusal sink and failed, or, with `cancel_refused_runs`,
cancelled), a trusted job whose runner starts beside a refused one, and a public allowed
repository's job that runs (ADR 0090).
Note (E2E-02, as built, 2026-12-22): the module
`scale_set` of `crates/mayfly-cli/tests/e2e_mayflyd/` (stage `e2e-tests`), beside E2E-01's tests
on one shared `harness`. No VM is prepared ahead of demand. No model or product change. The tests
that start `mayflyd` or a fake binary now share nextest's group `processes`, two at a time (ver §2
rule 4).
- One job, and a public allowed repository's job:
  `should_run_the_only_queued_job_on_one_vm_when_its_repository_is_allowed` (the fake knows no
  visibility, so "public" is shown only as far as mayfly sees it: an allowed repository behind a
  runner group that admits public ones).
- The backlog:
  `should_never_hold_more_than_two_vms_when_a_backlog_of_a_hundred_jobs_waits_for_two_slots`: 100
  jobs queued, the first four run to their end; the maximum is read from fake-tart's whole log and
  from the host's stream, checked to have no gap; each VM cloned and launched in once, each
  runner name minted once.
- Cancel and reassign:
  `should_serve_the_next_job_on_the_waiting_runner_when_its_own_is_reassigned_then_cancelled` and
  `should_deregister_the_waiting_runner_before_its_vm_stops_when_its_job_is_cancelled_and_the_pool_drains`.
- F33: `should_keep_the_runner_and_serve_the_job_when_one_lands_during_its_deregistration`.
- The untrusted offer (GHES's flow):
  `should_decline_the_untrusted_offer_and_run_the_trusted_job_when_both_are_offered`.
- Refusals (direct flow):
  `should_start_no_vm_for_the_refused_jobs_and_run_the_trusted_one_beside_them_when_all_are_assigned`
  (no sink exists before IMG-03, so GitHub's third release fails the refused jobs, ADR 0090's
  fallback; the sink's own e2e test is IMG-03's Accept) and
  `should_cancel_the_refused_runs_and_run_the_trusted_job_when_cancel_refused_runs_is_on`.

The full run, repeated by hand after the rebase onto DP-10: all 100 jobs done in 511 s, at most 2
VMs at once, 100 clones, 100 runners minted, no unknown outcome.

Found here and not changed. The owner decided (1), (3), (4) and (5) on 2026-12-22; (2) only follows
from the weekly run decided in (1): (1) **Not all of the backlog runs in a per-push test.** A
runner's exit is read every 10 s (`RUNNER_STATUS_EVERY`), so two slots end at most two jobs in 10 s.
All 100 jobs, run once by hand before DP-10 with the test's assertions as they then were, took 635 s
(never more than two VMs, 100 clones, 100 runners minted, 100 jobs done), against nextest's two
minutes a test and ver §2's five for the level. A shorter period alone does not fit it either: at 1
s it took 110 s, past the 95 s a test here may wait. The whole backlog gets its own stage:
**E2E-03**. The period stays 10 s until **HW-01** measures shorter ones. (2) **F11's "more than 50
messages" is not exercised**: four jobs exchange a handful (all 100 took 119), so that demand never
comes from a message count is shown at the component level only (GH-04) until **E2E-03**. (3) **A
listening runner whose job was cancelled is never retired** outside a drain, though domain-model U6
retires it as surplus: it holds its VM and slot until the pool's next job. The two deregistration
tests drain the pool for that reason. **CP-11** (built). (4) **A refused job gets a VM.** The shortfall
counts `totalAssignedJobs`, refused jobs included, so a VM is prepared for each (never a runner) and
stays until the surplus hysteresis (5 min), against plan §7.2's "a refused job holds nothing".
**CP-11** (built). (5) **After a SIGKILL, an adopted attempt's next directive sometimes waits for the 60 s
catch-up** (5 of 33 runs of E2E-01's third test under load took 67 to 72 s). The cause as read in
the code, **not confirmed** by a test: a delivery lease (30 s) the killed run held on the attempt's
stream survives it; `claim` skips a leased stream, and the kick that asked for it is used up;
nothing wakes the worker when the lease runs out, so the next try is the `COARSE` `catch_up`. The
same gap applies to a stream waiting for its `retry_at`. **LNK-01**, which confirmed the cause and
fixed it (its note).

#### E2E-03 The full 100-job backlog as its own stage
Cites: ver §2, §8.4 (F11); E2E-02's note. Owner, 2026-12-22: the whole backlog runs weekly and by
hand, not on every push. An `xtask` stage outside `check` (for example `e2e-backlog`) runs one
separately selected test of the e2e binaries: E2E-02's backlog with all 100 jobs run to their end.
No `#[ignore]` and no inline environment variable: `e2e-tests`, `coverage` and a plain workspace
run leave it out by their filters, and the stage selects it by name with a nextest slow-timeout and
a test budget of its own (measured: 635 s before DP-10, 511 s after). A workflow runs the stage
weekly and on `workflow_dispatch`, with its own timeout, never as a required check.
Accept: the stage green in that workflow: 100 jobs queued on 2 slots all complete, never more than
2 VMs, none provisioned twice (E2E-02's assertions, shared, not copied); more than 50 scale-set
messages recorded, asserted from the journal, and the desired count never above what the latest
statistics give, so F11 is really exercised; `list-checks` names the stage, and a test pins that
`check` does not run it.
Note: F11 is also one of VER-04's core scenarios, in the fault lab with its independent checker;
VER-04 cites this stage rather than building a second load world, or says why it needs one.

#### LNK-01 UDS transport and split roles
Cites: plan §3.3. Length-prefixed JSON over a Unix socket; `mayflyd --role control|data`; link
contract suite on UDS; e2e variant with two processes.
Accept: killing the data-plane process alone is recovered by the control plane.
Note (LNK-02): run the link contract's JIT config cases LK-17..19 over UDS too (the factory's
`*_with_configs` methods); the config member is the endpoints', so the UDS wire carries it
unchanged. Split roles read a directive's deadline through the handshake's clock offset, so the
data plane's `LaunchStore` expiry (composition's `LAUNCH_EXPIRY_EVERY` tick, today on the
control plane's clock, one host's clock under `--role all`) must read the same offset there.
Note (E2E-02's finding 5; owner, 2026-12-22): fix here the stall of about 60 s that sometimes
follows a SIGKILL. First reproduce it deterministically (a kill while the attempt saga holds its
delivery lease on the attempt's stream), which also confirms or refutes the cause E2E-02's note
reads in the code; then fix it. Candidates: wake the worker at the earliest lease expiry or
`retry_at`; or expire the dead run's leases at start under the state-dir lock, which is unsound for
PostgreSQL, where that lock does not exclude another holder. Accept adds: that reproduction as a
test, red before the fix and green after.
Note (LNK-01a, as built: the stall). **The cause is confirmed.** Deterministically:
`mayfly-composition`'s
`tests/daemon.rs::placement::should_carry_the_adopted_attempt_on_when_the_killed_runs_saga_lease_ends`
SIGKILLs `mayflyd` with a clone in flight and its saga's lease on the attempt's stream live, and
restarts it; before the fix the attempt was still waiting 45 s after the ready line, now it goes on
when the lease ends. In the wild: 48 runs of E2E-01's third test, eight at a time, with the leases
read from outside: 11 stalled (66 to 94 s), exactly the 11 whose killed run left the saga's lease on
the attempt's stream; with the fix, 9 of 48 left one and went on when it ended. The fix (ADR 0093):
the ledger says when a marked stream falls due (`due_in`, DC-29), and every durable consumer's loop
(`mayfly-composition::consume`) wakes then, for a lease's end and a `retry_at` alike. No model
changes: when a worker looks is liveness, which `event_store.qnt` does not state.
What remains: a restart still waits for the dead run's lease, up to 30 s, and a stream that keeps
failing is handled about 10 times in its first minute, then about 3 times a minute (it was once):
GH-14 makes GitHub's own reset the stream's `retry_at`.
Note (as built: the roles; ADR 0094, EXPERIMENTAL). `mayfly-adapter-link`'s `uds` wire passes LK-01..19
(`tests/uds.rs`, with the framing's own cases). `--role control` binds `<state_dir>/link.sock` and
`--role data` connects to it, each admitting only its own uid (`mayfly-composition`'s
`tests/link_socket.rs`); each plane has its lock, and `--role all` takes both. Accept: `mayfly-cli`'s
`tests/e2e_mayflyd/walking_skeleton.rs::should_carry_the_attempt_on_and_run_its_job_when_the_data_plane_alone_is_killed_mid_clone`
(the attempt adopted, one clone, a job run on its VM, its JIT config over the socket and in neither
process's output) and `mayfly-composition`'s `tests/daemon.rs::roles` (the control plane killed
alone, the locks, the stops). `LaunchStore` expiry reads the session's clock (`SessionClock`) in both
roles that have a data plane. Limits: macOS's peer credentials and socket behaviour are untested (no
macOS CI); a data plane finishes its effects in flight, a long pull included, before it connects
again (LNK-04); a data plane that hangs without dying is not noticed, the run staying ready (LNK-03);
a data plane that flaps costs a journaled run every few seconds (OPS-05's note); two services for a
split host have no installer (OPS-09). The data role touches nothing in `TART_HOME` until a control
plane answers, since an older `mayflyd` does not take its lock
(`roles::should_leave_tart_alone_until_a_control_plane_answers_when_the_data_plane_starts`). Model:
`cpRestart` in `formal/link.qnt`, the control plane restarting alone.

#### LNK-03 Notice a hung peer
Open. Cites: ADR 0094 (Consequences); plan §3.2, §12; `formal/link.qnt`. Under split roles a peer that
dies closes its socket; one that hangs (stopped, wedged, swapped out) does not. The control plane then
stays `ready` with no limit in time while its directives time out one by one, and a data plane waits on
a hung control plane likewise. Model first: a session whose peer is silent past a bound ends, and
ending it never makes an outcome definite. The bound is the owner's to choose; it must exceed what a
busy executor may take to answer. An older peer that sends no liveness frame must stay served (a
protocol minor).
Accept: a data plane stopped with SIGSTOP ends the run within the bound, `status` says so, and the same
process continued joins again at a newer epoch with nothing executed twice; a data plane busy with a
long pull is not taken for a hung one.

#### LNK-04 Serve a new session while old effects finish
Open. Cites: ADR 0094 (Consequences); ADR 0042; `formal/link.qnt`. The executor finishes its effects in
flight before it enters another session, so a control plane restarted during an image pull takes no job
until the pull ends, up to an hour for each of its two tries. Model first: `dpDeliver` in two steps (start, finish), so that a
session is entered while an older epoch's effect still runs, its target stays held, and its outcome
reaches the new session only as an observation. Until then, or first: a WARN and a `status` field that
say what the wait is for.
Accept: a control plane killed during a pull has a session, and starts a job on another image, before
the pull ends; no target has two effects at once.

#### LNK-02 The JIT config on the link
Cites: plan §3.1, §3.2 ("Secrets cross the link only as `SecretHandle`"); ADRs 0010, 0014,
0038, 0082; `formal/link.qnt`. Found at CP-05's intake (2026-11-13): CP-05 holds each minted
config in `mayfly_control::registration::JitBroker` (single take, bound to its attempt and run
epoch) and records only its handle, but nothing carries it to the data plane, so every launch
finds no config held (ADR 0082) and retires its attempt. Model first in `formal/link.qnt`: a
frame that carries the config, at most one delivery per handle, a resend after a lost frame
carrying nothing once taken, a stale session's frame never delivered. The control-plane end
takes the config from the broker when it sends the `LaunchRunner` (its attempt and the
session's epoch; the directive bound at the take) into a frame that is not `Serialize` and
that no log, error or ledger sees; the data-plane end puts it in `LaunchStore` with the VM, the
recorded instance id and the directive's deadline before the executor sees the directive. A
protocol minor (the next free one) adds the frame; an older peer gets none and the launch fails
definitely, as now.
Note (RT-07): the registration manager mints into the daemon's one broker (`Daemon::broker`),
and RT-07's Linux daemon test
(`placement::should_mint_once_and_deliver_the_config_to_the_guest_when_an_acquired_job_activates_an_attempt`)
is the daemon-level launch: one minted config on one guest launcher's stdin.
Accept: the link model's scenarios and a negative control (a resend that carries the config
twice); the link contract over inproc and UDS: one delivery per handle, no secret in any other
encoded frame or in a transport error; an end-to-end launch over fake-tart with the config on
the guest's stdin only.
Amended at intake (2026-11-13, the orchestrator's choice): LNK-01's UDS wire is not on main and
RT-07's minting is not either, so the link contract runs over inproc here and LNK-01 runs its
config cases over UDS (its note); the end-to-end launch is a composition test over the in-process
link, the Tart guest transport and fake-tart, and the daemon-level launch moves to RT-07 (its
note).
Note (LNK-02, as built): model first, `formal/link.qnt` gains the launch (id 3, held in safe
mode), the broker (`cpMint`, single take in `relaySendWith`), the data plane's store (put in
`dpDeliverWith` before anything else, only for its session's epoch, refused when used; keyed by
the handle alone like `LaunchStore`; emptied when a session is entered and by `dpRestart`;
`dpExpire`) and the 1.6 flag a hello offers; invariants `configSentOnce`,
`configDeliveredOnce`, `configOnlyInItsEpoch`; scenarios `launchCarriesConfigOnceTest`,
`resendAfterLostFrameCarriesNothingTest`, `duplicateConfigFramePutOnceTest`,
`overtakenConfigExpiresTest`, `staleSessionConfigNeverDeliveredTest`,
`heldConfigNeverCrossesSessionsTest`, `unsentConfigOfEarlierSessionDiscardedTest`, `olderPeerGetsNoConfigTest` and the negative control
`resendCarryingConfigTwiceIsFlaggedTest` (`relaySendReplayingWith`, in no relation). Protocol 1.6
(`LAUNCH_CONFIG`): the launch frame's `launch_config` member, written and read by
`mayfly-adapter-link`'s codec by hand (a deserialise-only private struct, wrapped in `Secret` at
once, read from directive frames only); the ports `LaunchConfigSource` (`JitBroker`) and
`LaunchConfigSink` (`LaunchStore`, emptied by `discard_held` when a welcome opens a session);
the endpoints' `with_launch_configs`; `Discards::configs`; the control plane takes only for a
launch the data plane would put (an instance id, the session's epoch) and counts a config taken
by a send that then failed or was cancelled (`DirectiveSender::configs_lost`; the launch then
fails `no_config` and P13 deregisters); the data plane puts only from a frame written in 1.6 or
newer. `LaunchStore` forgets a used handle `USED_GRACE` (10 min) after its deadline, so its
memory is bounded. Link contract LK-17..19 over inproc: `ConfigStrippingLink` fails LK-17 and
LK-18, `ConfigReplayingLink` LK-18, `ConfigLeakingLink` LK-19 alone (and the version-blind,
lossy-close, deaf-close and corrupting doubles fail the config cases that need what they
break). `mayflyd` holds one `JitBroker`
(empty until RT-07) for each run's control-plane link end, gives the data-plane end the guest
transport's `SharedLaunches`, and drops expired configs every 30 s on the control plane's clock
(the planes' join is boxed beside that loop: inline, it overflowed a debug build's 2 MiB
test-thread stack in three in-process daemon tests).
`crates/mayfly-composition/tests/launch_link.rs` crosses a launch from the broker to fake-tart's
launcher stdin. `mayfly-data-domain`'s `matrix/link.txt` regenerated deliberately (1.6 spoken,
`welcome_e6_v1.7` the unspoken minor).

### Phase 5–6 — evidence

#### VER-01 Conformance crate
Cites: ver §6. ITF decoding, seeded trace generation via `quint run --mbt`, per-step comparison of
canonical observations (initial state included), regression trace manifest, `QUINT_SEED` replay,
divergence report; lifecycle driver against the `Attempt` aggregate + saga with `MemoryJournal`.
Accept: a negative control (mutated transition) is caught at the first divergent step.
Note (VER-01F): the four divergences VER-01's replays found are resolved (the model's stop
resolution by listing, clone re-delivery, vanished flag and terminal retirement; the aggregate's
`ConfirmRetirement`/`WithdrawRetirement` in `Backoff` and `Finished`); each script replays clean
and `KNOWN_DIVERGENCES` is empty (`doc/formal-models.md`, lifecycle).

#### VER-02 Conformance drivers
Cites: ver §6. Drivers for scheduling (capacity policy + Host), recovery (startup use case with
SQLite journal and fake provider), scaleset (listener with fake ScaleSetApi), link (inproc and
UDS).
Accept: each driver has a negative control; CI runs bounded seeds per model.
DEC-01: adds the registration driver (KER-09) and the resource-ledger comparison in scheduling.

Note (GH-00R): the scaleset driver replays both inits (`initDirect`, `initAcquire`) and the
actions GH-00R added (`ghAssigns`, `startVm`, `dormantDeleted`, `recreateScaleSet`, the
renumbering branch of `record`) against KER-06G's aggregate.
#### VER-03 Fault lab skeleton
Cites: ver §8, D11. `tools/faultlab`: scenario schema, independent controller with monotonic clock,
fsync-before-dispatch history JSONL, subprocess workers driving `mayfly` CLI, artefact folder,
four verdicts with exit codes, guardrails (only harness-created state dirs; refuses real Tart unless
an ownership manifest and the explicit flag are present).
Accept: a scenario whose fault never lands is INCONCLUSIVE; malformed history is HARNESS_ERROR.

#### VER-04 ⛳ Fault lab nemesis and checker
Cites: ver §8. Nemesis (SIGKILL daemon at observed history points, fake-tart fault file, fake-github
faults, data-plane process kill with LNK-01), independent checker (temporal safety invariants at
every observation cut, bounded liveness after the healthy tail), the core scenarios F01–F16, F19, F20, F24, F31 (ver §8.4),
`cargo xtask faultlab suite|check|replay`, `doc/verification-status.md`.
Accept: core scenarios PASS on fakes in a weekly CI lane and on demand; each scenario has a mutant
that turns it FAIL.
DEC-01: core scenarios become F01–F16, F19, F20, F24, F31–F36, F39, F41–F43, F47, F48 (ver §8.4).

#### VER-05 Curated mutants
Cites: ver §9. The 18 negative controls of ver §9 as source patches applied by `cargo xtask mutants-curated`,
each expected to be killed by a named test; `cargo-mutants` nightly lane with a baseline document.
Accept: every curated mutant killed; survivors listed in `doc/mutation-baseline.md`.
DEC-01: the table has 27 rows (ver §9 adds 19–27).

#### VER-06 Fuzz
Cites: ver §10. cargo-fuzz targets (outside the workspace, pinned nightly): protocol decode, Tart
JSON parse, config parse, GitHub message decode, OwnedVmName parse. Nightly lane with a time budget.
Accept: targets build; corpus seeded from golden fixtures.

#### VER-07 Apalache verification lane
Cites: ver §6. `quint verify` with Apalache for each model's invariants at bounded depth in
`formal.yml` (weekly and by hand only, one job per model: owner, 2026-11-10, DEC-05); depths and
timings in `doc/formal-models.md`.
Accept: every invariant listed in ver §6.1 is checked; a seeded bad invariant fails.
DEC-01: adds `registration` and `event_store` to the lane.

#### VER-08 Conformance driver for the image store model
Cites: ver §6, ADR 0087, `doc/formal-models.md` (image_store, its conformance seam). Replay
`formal/image_store.qnt` traces against `TartImageStore` and `TartProvider::clone_vm` over
`mayfly-fake-tart` (crash points as a dropped store rebuilt over the same registry, the uncontrolled
writers as direct `tart` calls), comparing the registry entry's state and identity, Tart's listing
of the base and the listed clones after each step.
Accept: seeded traces replay clean; a negative control (an eviction that ignores intents) diverges
at its first step.

#### VER-09 Local OCI registry for daemon tests
Cites: ver §2; ADRs 0039, 0087; CP-07, CP-08. `mayflyd`'s pull fetches the image's manifest over
HTTPS from the configured repository (`RegistryManifests`, HTTPS only, the operating system's
trust roots), so no process-level test can place an image yet. A test-only HTTPS registry
(dependencies justified at this task) serving a manifest and its blobs by digest, its CA passed to
`mayflyd` through the test's environment, the same manifest and blobs seeded in fake-tart's
registry so its pull and the data plane's verification agree, and the runner pins of `[images]
runners` with the fake guest's install.
Accept: `mayflyd` over fake-tart, the pool pinned through the store (until OPS-02), materialises the
pin's base on its host and the reconciler reserves for the pool there. DP-08's `mayflyd` test and
E2E-01's walking skeleton need it too.
Amended (2026-11-13): OPS-02 landed first; the pool is pinned from its manifest at start-up.
Note (VER-09, as built; ver §7.5): `mayfly-fake-registry` is a test-only library and an
independent oracle (D11, ADR 0012): the OCI pull subset over HTTP/1.1 behind TLS on `127.0.0.1:0`, its CA
and server certificate generated by rcgen when it starts (nothing committed), synthetic Tart
disk-v2 images (`TartImage::synthetic`) and `seed_tart_home`, which writes the same manifest and
blobs into fake-tart's registry (`crates/mayfly-fake-registry/tests/registry.rs`, its unit tests).
The CA reaches `mayflyd` as `SSL_CERT_FILE` in the test's cleared environment, which the platform
verifier's Linux root loading reads, so production is unchanged and the placement tests under
`mayflyd` are Linux-only (macOS trusts its keychain alone). The ready line promises no placement,
so the test polls (bounded) for the pool's `SlotReserved` in the journal, then stops the daemon:
`tests/daemon.rs::placement::should_materialise_the_pins_base_and_reserve_for_the_pool_when_the_registry_serves_its_image`
(the manifest fetched by digest over HTTPS, `ImagePulled`, `ImageMaterialised` at the pinned
runner and the image's measured disk, the base listed by Tart, the reservation), and its negative
control `should_pull_nothing_when_mayflyd_does_not_trust_the_registrys_ca` (the handshake fails
before any request; Tart is never asked to pull). The pool is pinned by OPS-02's path: its
manifest file names the registry's repository and the image's digest, and `mayflyd` pins it at
start-up. The placement worlds size the host small (1 GiB image, clone and disk reserve, 512 MiB
memory reserve), because the data plane's gate (I33) measures the test machine's real free disk.

#### VER-10 Split the scheduling model
Open. Cites: `doc/formal-models.md` (scheduling), CP-11's note. `formal-verify --model scheduling`
takes over an hour since CP-11. Split it so that each part verifies in its own job, with no invariant
removed or weakened. Trigger: the model's next growth, or before GH-07.
Accept: every invariant of `allInvariants` is still checked by Apalache at today's depth or deeper.

#### VER-11 The test suite under umask 002
Absorbed by VER-12 (2026-12-23), which also keeps it true. Cites: ver §2; ADR 0087 (the directory layout rule). Under `umask 002` many daemon tests, the
end-to-end tests, several CLI operator tests and `paths`' unit tests fail: `tempfile` makes `0775`
roots, which the directory check refuses (`UnsafeAncestor`), rightly. Make the test worlds private
whatever the umask; the check does not change.
Accept: `cargo nextest run --workspace` is green under `umask 002` and under `umask 022`.

#### VER-12 The file and daemon tests in awkward environments
One of the four guardrails the owner agreed to (2026-12-23); absorbs VER-11. Cites: ver §2, fnd §7.2;
ADR 0087. The sandbox runs the tests as root with umask 022 and a plain `/tmp`, so a test that only
passes there is found late, by CI or on a Mac: root passes every ownership check, macOS puts `TMPDIR`
behind a root-owned symlink, and some systems give each user a group and umask 002.
A stage of `check` runs the test binaries that touch files, ownership, modes or sockets, or start the
daemon or the CLI, as a user that is not root with `TMPDIR` behind a root-owned symlink and umask 022,
and under umask 002. A new crate cannot escape the choice of binaries silently. A condition that
cannot be made fails the stage, or is reported by name; it is never skipped and green.
Accept: the stage is green as root in the sandbox and as CI's user, and each condition is shown to
fail a test that depends on its opposite; VER-11's failures are fixed by making the test worlds
private, the directory check unchanged; the added time is measured and under five minutes warm.
As built: one run makes all three conditions at once (`awkward-tests`, `tools/xtask/src/awkward.rs`);
the run with umask 022 was done by hand and is green too. Every package runs but the ones listed
there with a reason, and a test fails when a listed one starts to touch files. The runner notes each
test's start, and fewer notes than tests fail the stage. `xtask`'s own tests need the developer's
toolchain, so they run after the others as the same user under umask 002, without the ones
that check the whole tree or a scanner (about six seconds). The fake VMs of a test that is killed
now end with it (`world::leash`), and the stage fails when a process still names its directory; it
kills only those the run started. The run takes 310 to 440 s warm beside other build lanes on the four
CPUs, not the five minutes aimed for: its length is that of the end-to-end and daemon tests, two at
a time (`processes` in `.config/nextest.toml`).
A fourth condition came with IMG-01: two pipes leaked in at high descriptors. GitHub's runner leaves
such pipes open in every step, and two tests of the launcher failed only there.

#### VER-13 A stale fake Tart says so itself
Open; found when CP-23 was rebased over IMG-01. The Tart adapter's tests run the `tart` binary that
`mayfly-fake-tart` builds, found beside the test executable. A test run of that crate alone does not
build it, so after a rebase an older one stays there: 45 image tests then failed for commands the old fake
did not know, and passed once it was built again.
Accept: the test support refuses a fake that was not built from the current sources, with one message that
names the build command, or whatever runs the tests builds it first; the daemon's and the operator's
tests, which start built binaries too, get the same; a test shows the refusal for a stale binary.

#### VER-14 A garbled `rustc --print=cfg` in an architecture fixture
Open; seen once (2026-12-24), unexplained. In `check --only fmt-check,docs,architecture,secrets`,
fixture `cli-bypasses-composition` expected `ARCH-forbidden-edge` and got:
`ARCH-metadata: cargo metadata failed: ... error: failed to parse the cfg from `rustc --print=cfg``,
followed by the output, its lines cut and mixed, and
`failed to parse `nknown"` as a cfg expression: unexpected content `"` found after cfg expression`.
`nknown"` is the tail of a `target_..="unknown"` line, and the output also held library file names,
a sysroot path and the split-debuginfo values: two answers of `rustc` in one. It passed when run
again. Running then: the same checkout's `formal-verify` (no cargo build) and another worktree's
gate with its own target directory; the run had `CARGO_TARGET_DIR` set and one build job. The
fixtures run on up to 8 threads (4 on the machine seen), and each loads one `cargo metadata` per
target on parallel threads, all inheriting that target directory
(`tools/xtask/src/architecture/fixtures.rs`, `mod.rs`).
Question: do concurrent `cargo metadata` calls that share a target directory corrupt, or read half
written, cargo's cache of `rustc` answers (`<target>/.rustc_info.json`)? Not shown.
Accept: a test or a loop that brings the failure back, the cause named, and the fixtures no longer
share what races (or the calls no longer run at once).

#### SEC-01 Threat model and secret audit
Cites: plan §13. `doc/security.md` (assets, actors, boundaries, mitigations with tests),
audit of every secret path, fixes as needed.
Accept: every mitigation names its test; `mayfly_secret_handles_outstanding` (plan §12, no id label)
with its golden lines (owner,
2026-12-21). `doc/security.md` exists (RT-04 recorded the metrics port's squatter as a
limitation there); the threat model extends it.
DEC-01: trust tier and fork-approval settings (ADR 0027), reachability with and without Softnet
(ADR 0032, NET-01), the secret providers (ADR 0033), the diagnostics bundle (ADR 0036), the
planned rule that only the GitHub adapter opens outbound connections, residual risks (a JIT config
is visible to the workflow it serves; hypervisor escape).
Note (GH-00R, GH-00S, ADR 0090): the threat model adds the github.com trust controls (the
configured repositories and events, the per-job workflow-run lookup and its refusals, the
in-guest job-started hook as the hard boundary, the refusal sink, the cancel option, the optional
fork-PR setting check) and public repositories being allowed. Residual risk: an untrusted job
that reaches a runner (assigned after the last message mayfly recorded, or picked for that
runner by GitHub) is failed by the hook before any step, but only after the runner has
downloaded and unpacked its actions inside the disposable VM; and a sink may fail a trusted job
assigned before its pinned poll.
Note (VER-09): the threat model records that on Linux the operating system's roots, which the
data plane's registry client and the GitHub client trust, follow OpenSSL's `SSL_CERT_FILE` and
`SSL_CERT_DIR` convention (rustls-native-certs under the platform verifier), so `mayflyd`'s
environment can override them: operator-controlled, as the environment is, and what the placement
tests use to trust their registry's CA (ver §7.5). macOS reads the keychain only.
Note (GH-08, 2026-11-16): the threat model records IMG-02's open window: until the in-guest hook
lands, a runner started for a trusted job on github.com can be handed a fork's job assigned
beside it (GitHub picks the job), so there is no hard boundary yet; it must close before any
release (OPS-03).

### Phase 7 — operate

#### OPS-01 launchd service, foreground mode and doctor
Cites: plan §11, §13; ADR 0031. Foreground `mayflyd` documented for local use; LaunchAgent plist
(auto-login session, `KeepAlive` with exit-code handling so a lock refusal is not restarted
forever, `ThrottleInterval`, `ExitTimeOut`), `mayfly service install|uninstall`, `doctor` checks
(provider version, `TART_HOME` `0700` and its deployment marker, disk, memory, socket permissions,
secret references resolvable, sleep settings FAIL, clock). `service uninstall` removes what the service
install created and nothing else (philosophy §4.3); the purge of state, VMs and bases is OPS-08
(ADR 0044). `doctor` also warns when the GitHub App holds more permissions than ADR 0045's list
needs (once GH-02 exposes them).
Accept: plist golden; doctor JSON golden on Linux with fakes; (owner) install on the Mac.
The plist golden names ADR 0091 decision 5's log place for stderr, and that log is rotated by a
`newsyslog.d` entry `service install` writes (and `service uninstall` removes), or the lack of
rotation is documented as a limitation (owner, 2026-12-21; logs go to stderr only, ADR 0092).

Note (RT-02): a P24 stop takes up to 25 s for the loops and 5 s for the runtime
(`daemon::SHUTDOWN_DEADLINE`, `RUNTIME_SHUTDOWN`), so the plist's `ExitTimeOut` is at least 30 s;
the plist passes `--config`, which `mayflyd` requires.

**As built** (ADR 0095, decisions 1 to 4 accepted by the owner 2026-12-23): `mayfly service install|uninstall`
(with `--leave-vms`), `mayflyd --launchd` with `--installed-state-dir|-tart-home|-socket` (ADR 0095
decision 10: the refusal they drive is the orchestrator's; the owner answered on 2026-12-24 that a
restart starts in the new places instead, which OPS-01C builds, and the refusal stands until
then), the plist golden
(`crates/mayfly-composition/tests/fixtures/service/`), the log not rotated (a documented
limitation), `ExitTimeOut` 45 s. `doctor`'s host checks are `operator/host_checks.rs` with their
JSON golden (`tests/fixtures/doctor/host-healthy.json`). Softnet is not checked; the App's
permissions are GH-08's `github_trust`. Owner, 2026-12-23: the label `io.github.pzmi.mayfly`, the
per-user state directory, staying stopped only for proven refusals, uninstall refused while VMs
run. (owner) still open: install on the Mac, and there check that `bootstrap`, `bootout` and
`kickstart` behave as their manual pages say; what `bootout` answers while a job is still going;
that `launchctl print` exits 113 for a job it does not hold; that a VM and its shim outlive
`bootout`; that `current_exe()` under Homebrew gives the versioned Cellar path (which an upgrade
removes) or the linked one; what the Login Items background controls show and do to the job; that
`tart` and the Keychain key are reached from the LaunchAgent; that the log is appended to after
truncation; and that `doctor`'s `sleep` check reads `pmset -g custom` as that Mac prints it.

#### OPS-01C A restart after a place was edited starts in the new places
Cites: ADR 0095 decision 10; ADRs 0025, 0087; dm I17, I25, I28; plan §8, §10. The owner decided on
2026-12-24: a restart after an edit of `state_dir`, `tart_home` or the socket starts in the new
places; mayfly keeps managing the VMs in the old Tart folder; a folder gone for good is released
only by `mayfly service install --replace --leave-vms`, and its VMs are recorded as lost, never
deleted; prefer robust and user-friendly over small. **Everything else below is the orchestrator's
and its advisor's choice, not the owner's.** Until a case lands, the daemon goes on refusing it
(exit 78, or 0 under `--launchd`): no commit lifts the refusal for more than it makes safe.

Eight commits, each safe alone:
1. Models: `formal/recovery.qnt` (two homes, an unlisted one, a name in two, abandonment;
   `noAbsenceWhileAHomeIsUnlisted`, `actOnlyInTheListingHome`, `abandonedIsLostNeverDeleted`,
   `givenUpNeverDeleted`; with commit 5 `newWorkNeedsEveryHome` and `noAbsenceForAMovedVm`) and `formal/image_store.qnt` (a materialised base lost, then
   materialised again, with the relation `lossStep` from a materialised base;
   `baseLostOnlyWhenGone`). Neither model has a conformance driver (`DRIVEN`).
2. Socket only: lift the refusal when only the socket differs; `--replace` asks no daemon whose
   state directory and `TART_HOME` it keeps; `uninstall` asks on the recorded and the configured
   socket, and believes an empty list only from a daemon whose `status` names the host id in the
   state directory. No
   configuration key names a socket, so this arises mostly from a build that changes the socket's
   place.
3. History and home ids: `service/places.rs`, `places.json` under its own lock (never the
   `service` commands' lock), seeded from `--installed-*`; a random `mayfly-home-id` in each home,
   recorded with the home directory's file identity before first use. One entry per host id and
   places, each carrying the highest epoch floor seen in its home, read at each start. Unwritable
   is retried (a full disk only warns: nothing reads the history yet); foreign-owned or
   unparsable is a proven refusal that names the way out. Nothing reads it yet, so no behaviour
   change. **What the later commits must hold:**
   - 5: once the history is acted on, a full disk is no longer passed over: before `tart` runs on
     a home, its entry and id file are written, and a failure holds effects (retried), never a
     run without them. A home's floor is the highest over the entries of this host and that
     folder; another host's entries do not bind it. A new host's id may sit in an empty mount
     point whose disk is mounted later: a folder whose id any entry records is that folder. A
     disk mounted later that carries no id is never used: `doctor` says so, and the explicit
     command (8) releases it. A registry per home, so that a quarantined entry does not follow
     a move and refuse the rebuilt placement, and so that the record of a base is kept, not
     replaced, before the first rebuild in a new home (and `prune_clone_disks` must then judge by
     the listings of every home, not the current one's): until then, after A, B and A again, the
     healthy base in A no longer matches its record and is quarantined, never deleted, and its
     image stays blocked for an operator. When commit 5 lifts `FloorMissing` for a new home,
     keep the proof that forgetting a base rests on (ADR 0087): the floor file is made only in a
     home known to be the right one and never again where it was (ADR 0026), and once homes have
     ids, require the id to read and be the expected one.
   - 6: an entry's "drained" mark names the run epoch it was made in, and counts only if that
     home's own `mayfly-epoch-floor.json` is readable and not above that epoch; otherwise the home
     is listed again. The history alone cannot tell: an entry never shows its own run's epoch, so
     a run of an older build, which keeps the mark as an unknown field, or one with a full disk
     leaves no trace in it.
   - 6 and 7: an entry seeded from `--installed-*` takes `known_host_id` of the installed state
     directory. Before following a rename, look at the old path for a folder with the same id
     and another device or inode (a copy, not a rename). A rename after the device number changed
     is not followed: it needs a way out.
   - In the default layout `places.json`, the journal and the Tart folder are all below the state
     directory: a backup of it restores history and floor together with the journal, so the
     history's floor covers an old journal restored alone, not the whole directory.
4. `BaseLost`: an `ImagePlacement` command and event (event additive, new golden,
   `DETERMINISM_CASES`), recorded by the inbox from a complete image listing of a later run epoch
   than the materialising send that shows neither the base nor a VM under its name, nothing
   pending; the placement returns to `Wanted`, so it is pulled again. It heals a base deleted by
   hand too. Change `formal/image_store.qnt` first:
   - Tart's image cache lives under `TART_HOME`, so a move loses the pull too: a placement back in
     `Pulled` would answer `materialise` with a definite failure, end `Failed` and not be asked
     for again (CP-31 changes that). Cover a `Pulled` placement whose image the complete listing omits, not only a
     materialised one.
   - A materialised placement with a refresh or an eviction pending at the move is handled: the
     loss check runs after the sent directives are resolved; a directive held and unsent keeps the
     placement pending, so recovery waits for it or the loss is allowed with it pending. The model
     cannot yet express a placement both materialised and pending.
   - A listing that keeps failing (`tart get`, the registry) keeps admission closed: `status` and
     `doctor` name it.
   **Also mid-run** (model first, a second guard of `recordBaseLost`): a listing that lacks a
   materialised base proves nothing by itself, as observations are unordered (plan §3.2), and
   only makes the control plane ask `ReportInventory`, remembering the placement's revision. The
   answer to that ask is a listing begun after the data plane received it
   (`Inventories`), so after the base was answered for; if it still shows neither base nor VM and
   the revision is unchanged, record `BaseLost`. A run that ends forgets the ask, and the
   later-epoch rule covers it.
   **As built.** `ImagePlacement`'s `RecordBaseLost` and `BaseLost` (v1). The inbox records it from
   a complete inventory with the image store's listing beside it, after a trusted recovery pass and
   not in safe mode: from a later run than the send at once; within a run for a materialised base
   only, once the listing answering a later ask still lacks it. An image alone is lost only to a
   later run, as the model has it. Recovery waits while the inventory has no image listing and the
   host has a materialised placement, unless its session is older than the listing (1.5). While it
   waits it says so (`recovery_waits_for_image_listing`) every five minutes, and `status`
   (`failing_listing`) and `doctor` (`listing`) name the host, the listing and since when, after
   recovery too. A digest no pool pins is neither pulled nor built.
   **Cleanup while it waits** (the orchestrator's choice with an advisor, 2026-12-24; model
   first: `formal/recovery.qnt`'s `cleaning` phase). With every attempt classified and only the
   image listing missing, the attempt saga and the directive relay run, so finished VMs are
   deleted and held cleanups reconsidered; `CloneVm`, `StartVm`, `VerifyGuest` and
   `LaunchRunner` are held at the link sink (safe mode entered meanwhile ends the wait), and
   `CompleteRecovery`, admission, the placement relay, the terms pass and the ready line wait.
   The attempt pass does not run again: the first listing with the images completes recovery with
   that pass's counts (`Startup::complete_placements`). `status` says `run.cleanup`. An
   incomplete inventory of the VMs stays fully closed. The quarantine and attention consumers
   still start with recovery. Abandonments are recorded before the inventory is read for absences
   (item 8), so no observation of the cleanup reads a given-up VM as vanished.
5. Adapter: a composite over one `TartProvider` and guest transport per home (clones to the
   current home; an operation acts only where exactly one home lists the name, every home
   readable), an ordered list of shim directories, a base registry per home (restored on a move
   back; until then the runbook tells a user who goes back to a folder to delete its `mfb-*`
   first, as that sentence's reason ends here), an epoch floor per home (all raised before an effect). The highest floor in the places
   history counts beside the homes' floor files: a journal below it is never trusted, so a home
   that is unmounted while an old journal is restored does not lower it, and a home that returns
   with a higher floor ends the session. The history's floor is raised before each effect, not
   only read at a start, and `tart` is never run on a home whose id file is missing. Wired with one home: no behaviour change. Tested on
   `mayfly-fake-tart` with two homes, the routing rule included (a clone only to the current home
   and only when no home lists the name), which the model states but does not record per home.
   Tested there too: homes are listed one after another, so a VM moved between two listings is
   not read as absent; and a move back to a home that still has its base registry.
   **The route per effect (the orchestrator's choice with an advisor, 2026-12-25; model first,
   `formal/recovery.qnt`), replacing "only where exactly one home lists the name, every home
   readable" above.** A stop, a delete, a runner status and a diagnostics export act on a VM a
   readable home shows, with the full proof, while another home cannot be read, and on no name two
   homes show; a clone, a start, a verification, a launch and any reading of absence need every
   home. Two listing passes that disagree give an incomplete inventory, with no loop; a home unread
   in either pass does too. ADR 0087's amendment has the narrowing.
   **The executor's re-observation changes with it (in the adapter commit).** Today it reads the
   whole inventory before a stop or delete, which is incomplete with a home unread: the port gets a
   re-observation per target (listed with its proof facts, unproven, absent with every home read and
   two passes agreeing, or incomplete), ADR 0053 a proposed amendment. A stop's and a delete's "not
   listed" answer follows the inventory's absence rule in all three places it is read, with a test
   each.
   **Two paths, one folder** (a link, a mount): both entries stay and every listing pass compares
   what each path is then (a live `stat`, never a recorded device number), so a path retargeted
   later is listed again; a path that cannot be read is an unread home, never dropped. While two
   listed homes have one id (a copied folder), neither's listing may forget what the shared base
   record holds of clones.
   **As built (commit 3).** The service's run manages the home in use and every other one
   `places.json` records, with an id, for its journal and host; every run, a terminal's and
   `--role data` too, notes its home there before it makes anything (commit 6a). A
   former home shows its `mf-*` VMs only, so that an old base does not count as the current
   one's; its clones' disks come from its record set aside (`bases.<id>.json`, shared by a copy);
   its floor file is raised to the session's floor by the first look at it, and one that cannot be
   raised is unread. Homes are told apart by path and id. A former home recorded with no id is not
   read: where a session ran it counts as unread, so admission stays closed; elsewhere `doctor`
   names it. With `--role control`, `status` says nothing of folders. The host probe still counts foreign VMs in the
   home in use only. `status` (`tart_folders`) and `doctor` name a home that did not answer, is
   not there, is not the one used or cannot be read, a name in two homes, and two homes with one
   id. A VM prepared in a former home may still take a job there. **Commit 3 lands together with
   commits 6 and 8** (the orchestrator's, 2026-12-25; commit 7 lands alone, later): alone, a former home deleted for good keeps
   admission closed and the runbook's move of a gone folder no longer works; nobody writes a home
   id by hand. Commit 8 writes the runbook's final text, with the command.
   **What this does not do.** It holds in a run that has completed recovery. After a restart with a
   home unread nothing is deleted until it reads or is given up: without a complete listing
   recovery classifies nothing. `doctor` and `status` say so, with the folder and the way out
   (commit 3). A delete whose reply was lost stays `Unknown` while the home is away, and a graceful
   stop then ends only by the further Ctrl-C.
   **A limit:** if a VM is deleted while another of the service's folders cannot be read, a
   hand-made copy of it there is deleted too once that folder reads again, by the retried delete or
   at the next start.
   **A limit:** a delete's try is counted when it is sent, so two effects that find their home
   unread within one cleanup still quarantine the attempt. CP-35, which gives a try back for an
   effect that never began, is the full fix.
6. Lift the refusal for a `TART_HOME` change: old homes listed until a complete listing shows no
   `mf-*` VM there (drained); an unreadable one keeps the inventory incomplete and admission
   closed; warnings, `doctor` and uninstall rules (a drained place needs no answer, an undrained
   one refuses without `--leave-vms`, which item 8 narrows to a folder gone for good). A renamed
   home is recognised by its id and file identity.
   Uninstall removes history entries proven drained (a complete listing of the home, its id file
   matching) and keeps the rest, so a reinstall still knows about homes that may hold VMs, and
   `doctor` lists them. It never removes an abandoned home's entry or the highest floor.
   Several old homes at once (the model has one) are tested here: each is drained on its own.
   Commit 6b also: a base being built (`mfb-*` running) in a former folder is looked after, or
   the edit is refused while one runs; bases there that are not `Ready` are settled or retired;
   `none_being_built` names the folder of the record it reads; and `vm
   list` and `status` say which folder a VM is in. Done: former folders'
   bases are settled there, both
   views say the folder. `drained` stays about VMs; `status` says when a
   former folder's base is still being settled.
   **A replacement needs no drain (the owner's answer: the next restart starts in the new places,
   and the VMs of the old folder are managed until they are done).** As built in 6a a restart does
   that, and `install --replace` with another `tart_home` still refuses while the old daemon has
   VMs or cannot be asked, naming the drain and the restart, never `--leave-vms`, while the old
   folder reads. Before this item is done it goes through without a drain when the old folder
   reads, since the new run manages both; it asks the old daemon only what stopping it safely
   takes. Tests with a job running in the old folder: the job ends as usual, its VM is deleted and
   the new folder takes new jobs. Done: the replacement goes through; `BaseBeingBuilt` stays
   only for a `state_dir` move, which also refuses a base being deleted and a record that does
   not read, and a `tart_home` move refuses an unfinished base in a record that names no
   folder (the orchestrator's choices, not the owner's).
   **From the runbook's move (commit 4's procedures), decide here:** an old home recorded by this
   build whose folder was deleted on the runbook's advice can never be listed, so it must not keep
   admission closed (no release has shipped either way); and the refusals a move meets today,
   `service install`'s `has_floor` and `BaseBeingBuilt`, `FloorMissing`, and the runbook's "Moving
   the Tart folder", change with this commit. Keep the refusal where the history says the folder
   once held a floor.
   **The mark and the refusal (the orchestrator's, 2026-12-25).**
   - The mark, `images/epoch-floor.json` in the state directory, is raised by every kind of run and
     both roles with a data plane: the home's file, then the mark, then the history. A mark that
     cannot be written fails the raise and ends the run. A start takes the highest of the three
     and of the floor files of the former homes it can read.
   - `recorded_bases` tells this folder's records from another's. The record in use is this
     folder's when it names this folder's id or none; one set aside is when it has this id. For a
     current folder with no id file, a record that names a folder is another's.
   - The refusal for a missing floor names its ways out: the old `tart_home` back, one start as the
     service, then the edit again (every run notes its home, so one start is enough).
     It names commit 8's command only once that exists.
   **Before the refusal is lifted (the orchestrator's, 2026-12-25).** A lost history forgets the
   former folders, and their VMs would be recorded as gone. At every start a base record
   (`bases.<id>.json`), with bases or none, of an id neither the current folder's nor a listed former
   one's, counts as an unread former folder: inventory incomplete, admission closed, named by
   `status` and `doctor`. Not judged by the records' `clones`, which are pruned only at an
   eviction.
   **Added with 5b (the orchestrator's, 2026-12-25).** When the refusal is lifted, only this
   home's own record is evidence against a start without a floor file; other homes' records count
   only when the history holds no floor for this journal and host; the refusal stays when the
   history says this folder once held a floor. That commit needs a test of the start in an empty
   home while the old one has bases. Once old homes are managed in the same process, a base
   record that cannot be switched holds as a registry that does not read does (the image listing
   fails, recovery waits, finished VMs are still deleted, `doctor` names it, the switch is
   retried) instead of stopping the start. Not taken from the advisor's design, decided by the
   orchestrator: a `vms` on another device stays trusted (a working link would be refused), and a
   missing `vms` still lists as no VM after one was seen (a removed `vms` has its base built
   again, as tested). The gap that stays: a `vms` folder that vanishes some other way counts as
   empty.
7. Lift it for a `state_dir` change by adopting the state. **It comes after commit 8 and lands
   alone** (the orchestrator's, 2026-12-25): commits 3 to 6 and 8 land with today's refusals for a
   changed `state_dir`. Model first, `formal/adoption.qnt` (on its own branch until then). Its
   first form failed its review: a run of its own `step` actions leaves an old journal live,
   after which the newest one is emptied. **The rule to model (the orchestrator's, from that
   review):**
   - A folder is live when it has `host-id` and no pending note; its liveness is read from itself,
     never from how the other one looks. Order: the pending note in the target; `moved-to` in the
     source as an intention (no force while the source has `host-id`); copy and verify all; **the
     one switch**, an atomic rename in the source, `host-id` to `host-id.moved`, folder synced; the
     target's `host-id`, then the note removed; the source marked complete. The target serves for
     the first time only after that mark is durable: a source that is away then makes the target
     refuse until it reads once. So "not complete" proves the target never served.
   - **Copies and restored folders:** `places.json` is the witness: per host id the current
     `state_dir`, its folder id (device and inode) and a move counter. A folder with `host-id` that
     is not the recorded one refuses and names the recorded one. Without a history there is no
     protection: a documented limit.
   - **Nothing is ever wiped.** A target's old contents are set aside under a name. A target with a
     journal and no readable `host-id` (unless its note shows an unfinished copy), or with a
     journal ahead of the source's, is refused. Clearing is modelled as separate steps with a
     crash between each; before a note is overwritten its older source is marked complete, and if
     that source is away, refuse.
   - **Actions the model lacked:** a folder emptied for good; a folder copied; a folder going away
     during an adoption; a target that is an empty mount point at the start (compare its device
     with the parent's and the last known one, and refuse when in doubt); the first start ever,
     which counts as a fresh install only if the history knows no other `state_dir` for this user,
     and else refuses.
   - **A target lost for good after it served:** refuse, a documented limitation. No command
     releases it; one would be a new exception, the owner's to decide.
   - An older build started in the old folder refuses once `host-id` is renamed away
     (`MissingWithJournal`, whose message says to restore the file): the tombstone and the runbook
     warn against doing so, and a new build honours the tombstone when a `host-id` reappears.
   - Controls take one clause of the rule off at a time, with one for ignoring the complete mark,
     one for the clearing order and one for wiping a foreign target. Longer simulations or
     Apalache before the Rust.
   **For the Rust (same review).** The source is found from `--installed-state-dir` and
   `places.json`, never guessed: several candidates, or one that does not read, is a refusal.
   Source and target are compared by device and inode before anything is written; one nested in
   the other is refused; note and tombstone hold absolute paths and folder ids. `mayflyd.lock` and
   `mayflyd-data.lock` of both folders are held from before the first read until after the
   complete mark, taken without waiting, retried for a bounded time (the old daemon may be shutting
   down), and no clearing deletes or replaces them; a test pins that only one process adopts. The
   journal: `VACUUM INTO` a temporary name, sync, integrity check, head compared with the
   source's, rename, folder synced, no `-wal`, `-shm` or `-journal` left, a newer schema refused
   (`backup.rs` has most of it, the free-space check included). `images/`: `bases.json`, every
   other base record, the manifests and `epoch-floor.json`, synced before the switch, the mark not
   below the source's. **`places.json` is keyed by `state_dir`** (`highest_floor`, `held`,
   `homes`, `renamed`): its entries are carried over before the switch, else old VMs are no longer
   managed and an old epoch could be accepted. The shim adapter has one folder: reads, listing and
   removal search the old ones too, new VMs go to the new one, the list recorded durably in the
   target, and the runbook and tombstone say the old folder stays while its VMs run. Adoption runs
   before the host id is made and before the journal is opened; `--role data` never adopts and
   waits or refuses while a note is pending. Note, tombstone, switch, `host-id` and mark are each
   synced with their folder, 0700 and 0600, same owner, tested as a non-root user. A full disk or
   I/O error before the switch leaves the source live and says so. Decide for `diagnostics/`, the
   pre-migration backups and the socket paths whether each is copied, left or made again. Tests: a
   crash after every step, started again with the old and with the new configuration; an older
   build's refusal in the old folder; both locks held by another process; the review's cases as
   scenarios.
   **The message about a name in two homes (commit 3)** names both folders and, where they have
   one id, says so, with the way out once commit 8 has built it.
8. Abandonment: `mayfly service install --replace --leave-vms` gives up a former Tart folder gone
   for good. The design is the orchestrator's, with an advisor (2026-12-25), inside the owner's
   decision (ADR 0095 decision 10); every rule below is their choice, not the owner's.
   - **The evidence is a list of names, frozen by the command.** The mark in `places.json` carries,
     on the same entry and in one replace, when the folder was given up and `given_up: [{name,
     instance?}]`: every clone name in that folder's base record, less a name a remaining folder
     **holds on disk** (a plain read of its `vms`). A record elsewhere that names it too is no
     reason to drop it: a name stays in a record after a retry elsewhere. A second run takes the
     union and the later time. No daemon run adds to the list, so a clone made later is never in
     it. The preview and the final text print the frozen list.
   - **No record drops a name while its VM may be there** (the model's review): the names of a
     forgotten base (`evict`, `forget_base`, a restore of the record) stay until a complete listing
     of that home lacks them, and a complete listing notes the names it shows (written only on a
     change), so a VM moved by hand between managed folders is named too. Both are code of this
     commit (`images.rs`, `bases.rs`). A VM moved by hand that no listing showed, and one whose
     base record was deleted by hand, are in no record and read as absent; so does the VM of a clone
     that outlived a killed `mayflyd`, when its base was evicted before a listing showed it and the
     folder is lost before the next one. That lasts until CP-26, which locks the base for the per-VM
     clone and has to add the test that a clone left running keeps its base from eviction; after it,
     the limit remains for a former folder (a lock counts only for the folder in use) and for a
     process an older build started. The runbook says so, and
     names the limit of a leftover copy (a copy of a managed VM cannot be told from it).
   - **Recovery** (trusted, complete inventory) saves `Abandon` (event `attempt_abandoned`,
     `Actor::Startup` only) for each live attempt, quarantined ones included, whose VM name is in
     the list and is shown by no listed folder, **before** the inventory is recorded, whatever
     instance id the list holds: never absence. The command id comes from the attempt and the
     folder id, so a repeat meets its receipt. There is no journal flag "an abandonment is
     pending" and no "abandonment recorded" fact: the list and one event per attempt are enough,
     and the rule runs at every start.
   - **A given-up name shown all the same** (moved or copied by hand into another folder; agreed
     by the orchestrator, 2026-12-25): the recovery reads the list here too. A live record's is
     **always** quarantined, rolled-back journal or not, and so is one whose instance id
     disagrees; a settled record's is reported, never deleted as leaked.
   - **An attempt ended by an abandonment keeps that in its own state** (from
     `attempt_abandoned`) and its VM is always reported, never deleted as leaked: the list is lost
     with the places history (`loseHistory` in the model), the journal is not.
   - **A quarantined attempt's case is closed** (the orchestrator's choice, in ADR 0025's proposed
     amendment): the quarantine policy resolves an open case on `attempt_abandoned` as
     `Disposition::GivenUp`, once however often the event is delivered, and never as
     `released_observed_absent`. It claims nothing about the VM. `status`, `quarantine list` and
     `doctor` show it as given up with its folder, neither open nor released; a later `resolve
     --release` or delete request is refused with that reason; the metric counts it apart. A
     quarantine after the abandonment cannot happen (the attempt is `Lost`), pinned by a test.
     `quarantine.qnt`: an invariant that a given-up case never reads as released or deleted, with
     the mutant that releases it. The ADR says what an older build does with the unknown word: it
     is already in safe mode from `attempt_abandoned`.
   - A session is a run (`daemon.rs`, "A session that ends is a run that ends"), so there is no
     list to compare between sessions: a data plane that restarts with a longer list is read by the
     new run's recovery, pinned by a daemon test.
   - **The command reads no journal and runs no `tart`.** Plain `install --replace` is the
     preview: for each former folder that cannot be managed it names the path, the id, why, to
     mount its volume or move it back (under `/Volumes/<X>` with `/Volumes/<X>` missing, that the
     volume is not mounted: a hint, never a decision), and, if it is gone for good, the
     `--leave-vms` command with the VM names on record there: each is recorded lost, never deleted,
     one that still runs keeps running, uses memory mayfly no longer counts and is the operator's
     to delete with `tart`, and this cannot be undone. **No text of the command, `doctor` or the
     runbook tells the operator to create a folder** (pinned by a test).
   - **More than one former folder cannot be managed** (the orchestrator's addition): a bare
     `--leave-vms` refuses, lists each with its reason (not mounted, missing, ...), and asks for
     `--leave-vms=<path or id>`, repeatable, so that a folder that is only unmounted is never given
     up by accident; a name that is no such folder is refused. With one folder the flag works
     alone.
   - `--leave-vms` checks again after the old job is unloaded and before the mark. It refuses,
     writing nothing: `FolderStillThere` (a folder with the id reads, at any path on record or as
     the new `tart_home`); `FolderHoldsItsVms` (the path has no id file or another id and its `vms`
     holds a recorded name); `FolderUnread`; `BaseRecordUnread`; `SameIdInAFormerFolder` (another
     former folder reads with that id); `UnnamedRecord` (the record in use names no folder and
     holds clones). Accepted: the path is missing, or holds none of the recorded names (wiped, or
     an empty mount point); that it is gone is the operator's word. The folders are those of the
     install record, the history and, with no history, the base records set aside under an id no
     entry lists. It prints each folder given up and its names. With nothing to give up the flag
     changes nothing and says so. For a `state_dir` change `--leave-vms` keeps today's meaning
     (no mark, no journal written); `uninstall --leave-vms` is unchanged and removes no entry.
   - **A copied folder as the new `tart_home` is accepted, with no new id:** its VMs are on disk in
     a remaining folder, so they are not in the list and stay managed. Folders are given up, lifted
     and listed by path and id, so the lost original can be given up beside its copy. The model has
     one former folder and does not cover two with one id: the service tests do (formal-models.md).
   - **The limit of a forgotten folder:** a VM moved by hand into a folder that is then forgotten
     (the history lost, no base record naming it) is recorded as gone and stays on disk.
   - **The data plane** reads the given-up folders and names at start. A given-up folder at a
     former path gets no provider and no `tart` call, one `read_dir` of its `vms` and one read of
     its id file per listing. One
     configured again as `tart_home` is used and its record restored, its listing leaving the
     given-up names out. No stop, delete, start, verification, launch, status, diagnostics or
     re-observation acts on a given-up name in a given-up folder. `Inventory` gains an optional
     `left: [{name, home, seen}]`, omitted when empty, at protocol 1.8 (shared with CP-35's
     `not_begun`, landed together); a session below it with a non-empty list gets
     `InventoryIncomplete`. A given-up VM seen in the folder in use counts as foreign in the host
     probe; settling and the drained mark skip a given-up id; `doctor` says when it was given up
     (`ok`, a warning only while given-up VMs are seen),
     that mayfly does not look into it, which VMs it holds, and how to delete them or use the
     folder again (set `tart_home` to it). Nothing is taken up again when it comes back.
   - **Compatibility:** an older build over a journal with `attempt_abandoned` enters safe mode for
     the whole host, names the kind and deletes nothing. No release has shipped, so one landing.
     `places.json`'s `abandoned` and `given_up` are optional and kept by an older build.
   - **Models first:** `recovery.qnt` (the frozen list, the invariants `noRecordReadsAGivenUpVmAbsent`, `givenUpOnlyByEvidence`,
     `abandonedIsLostNeverDeleted`, `givenUpIsFrozen`, `givenUpNeverDeleted`,
     `noAbsenceBelowTheList`, each with its mutant), `lifecycle.qnt` with its driver (after CP-17
     is on main), `quarantine.qnt`, and one scenario in `image_homes.qnt` (a given-up folder's
     record is never settled and is restored on a move back). Never drop an invariant.
   - **Amendments**, all proposed for the owner: ADR 0095 decision 10, ADRs 0025, 0026, 0087; dm
     I10 (the exception), I17, I25, I28, a proposed I34 (a VM given up is never deleted), the
     "Lost" entry.
   - **Pinned too:** a name in both records with the VM in either folder; folder A given up and C
     later.
   - **Accept:** six sequences. (1) A crash between two `Abandon`s: the next start records the
     rest and the inventory is complete. (2) The folder returns: before the command it reads and
     nothing is given up, and the command refuses `FolderStillThere`; after it, it is not looked
     into and `doctor` names it. (3) Two folders lost: both given up, one start records both; only
     one given up, the other is unread, nothing is recorded and admission stays closed. (4) The
     command twice: lists unioned, no new event. (5) A job running in the given-up folder: its
     attempt is `Lost`, the slot free, no directive names the VM, the reaper removes the runner
     later, the VM stays until the operator deletes it. (6) A rolled-back journal: safe mode, and
     the plan proposes `abandon` for the listed names no folder shows. And one row per crash
     point:

     | Crash after | Next start |
     |:--|:--|
     | the command's checks | as before the command: nothing was written |
     | the mark and list, job not loaded | recovery records every `Abandon` |
     | some `Abandon`s | the `Lost` ones are skipped, the rest recorded; no inventory was recorded |
     | all of them, or `CompleteRecovery` | no live attempt is in the list; recovery goes on |

Intake findings (read at 95fc8fb, for the commit named):
- **(8) A lost attempt's registration** is removed by the reaper: a journaled runner id whose
  attempt's VM is gone (`Lost` included) gets `RequestDeregistration{NotLive}`
  (`registration/reaper.rs`), and its run-start sweep waits for recovery
  (`composition/github.rs`, `reap`). A runner still busy is tried again only at the next sweep
  (daily, after an outage, or `doctor`).
- **(4) The image listing** travels beside the recovery inventory (`mayfly-data`'s `beside`) and
  the inbox applies it inside recovery's pass, before `CompleteRecovery` and `OpenAdmission`. It is
  absent when the image store could not be listed, and admission then opens all the same; clones
  from a base that is gone would fail and count toward the breaker. Adopted (orchestrator):
  recovery keeps waiting while the host has a materialised placement and the inventory carries no
  image listing.
- **(8) Abandonment clears an `Unknown` outcome that no listing observed.** The owner accepted
  this on 2026-12-24 as a small exception to the rule that nobody declares an outcome (the
  explicit command: the VMs are recorded lost, never deleted, and memory may be over-committed if
  any still run). State it where I10 is: "no longer managed" claims nothing about the VM. In safe
  mode a recovery plan must propose `abandon` too, not `lost` (item 8).

Verified for item 8, on `formal/recovery.qnt` with SHA-256 64065436 and `formal/lifecycle.qnt`
with 0c271721 (times in `doc/formal-models.md`). Apalache on `recovery`, no violation: every
invariant but the four forgotten-folder ones to depth 10 in `step`, `restartStep` and
`repairStep`, `repairStep` to depth 11; the four to depth 9 in `step` and to depth 8 in the other
two; all 37 from a start with a forgotten folder to depth 6. An earlier run found `noRecordReadsAGivenUpVmAbsent` violated at state 10: the model
noted a clone's name at the issue only, not where the data plane notes it, before `tart clone`; no
code was wrong, and a test now pins that order.

**Open:** no first release before the runs to depth 11 of the first set in `step` and
`restartStep`, and to depth 9 of the four in `restartStep` and `repairStep`, are through and clean
on the text being released.

(owner, on the Mac; with HW-01) still to confirm, none of it checkable here: `tart` calls against
two homes, `tart stop` and `tart exec` on a VM whose shim runs with the old `TART_HOME` included;
what `tart list` does with a missing home; that a renamed home still lists its running VM and keeps
file identities; how an unmounted volume's mount point appears; launchd's retries on the mendable
exits; that `tart pull` and `tart list` in a new `TART_HOME` make no `vms` folder and only the first
clone or create does (read in Tart 2.41.1's `Config` and `VMStorageLocal`, and what a gone base is
judged by).

#### IMG-01 The product in-guest launcher and a reproducible image recipe
Cites: ADR 0082 decision 4 (the launcher contract), ADR 0087 decision 10 (`install-runner`), ADRs
0030, 0038, plan §8.3, `crates/mayfly-adapter-tart/src/guest.rs` and `guest/claims.rs`.
When this card was written mayfly shipped no in-guest launcher: `cargo xtask hw01` used a test script
with two verbs (with no verb it exited 64, so no job could start), and `mayfly-fake-tart`
(`src/guest.rs`) only emulated the contract. Build the launcher and the recipe that makes an image
holding it. An image holds:
- the Tart guest agent (ADR 0038: an image without it is refused);
- the launcher at `/usr/local/libexec/mayfly/launcher`, runnable by the user `tart exec` runs as,
  with these verbs:
  - the launch handshake, with no verb under `exec -i`: read `<nonce> <mac> <length>`; with the guest's
    own MAC and no runner yet, answer exactly `ok <nonce> <mac>\n` with the MAC in lower case,
    flushed before the config is read (the launch nonce is the secret handle's id, not the
    32-hex form of `verify`'s), read the `length` bytes of the JIT config
    (fewer: exit 4), start the runner with it in `ACTIONS_RUNNER_INPUT_JITCONFIG` and exit 0.
    Another MAC: `mismatch …`, exit 5. A runner already launched: `launched …`, exit 3. The guard
    against a second launch is atomic. The config reaches no argv, file or log (ADR 0014);
  - `verify`: read a nonce, print one line `{"v":1,"nonce","os":"linux"|"macos","uptime_ms","mac"}`;
  - `status`: one line `{"v":1,"state":"none"|"running"}` or
    `{"v":1,"state":"exited","code":N}`, from a file that outlives the daemon; a fresh clone
    reports `none`;
  - `diagnostics`: the runner's log on stdout (the host bounds and redacts it);
  - `install-runner <X.Y.Z> <sha256>`: fetch that runner package, refuse another checksum,
    install it and answer `{"v":1,"runner_version":"X.Y.Z"}` (run on a base while it is
    materialised); malformed arguments exit 64;
- a runner that **outlives the `tart exec` that started it**, with its exit code and its log
  recorded in the guest for `status` and `diagnostics`; the detached runner holds none of the
  exec's stdin, stdout or stderr;
- the runner itself, as the base holds it after `install-runner` (ADR 0030).

The image recipe is reproducible: pinned source image by digest, pinned agent and runner versions
and checksums, one command. The launcher's language, where it lives, whether it ships in the
release archive and how an image is published are decided here, with an ADR. Its SHA-256 is what a
manifest's `[launcher] sha256` names; comparing that with the image stays planned (OPS-02).
IMG-02 adds the job-started hook and the launcher's setting of it; HW-02 runs a live job with it.
Accept: the real launcher passes the `GuestTransport` contract and the `install-runner` cases of
the `ImageStore` contract on Linux with a fake runner, including a runner that outlives the exec
and reports its exit code; the recipe builds a macOS image that the hardware lane can check. The
change that lands it removes the `IMG-01` entry of `release-blockers.toml` and corrects
`doc/runbook.md`'s "Before the first tag".

As built so far (ADR 0097, Proposed; the card lands in several commits): `crates/mayfly-launcher`
with every verb of the contract, `setup` and `version`, and the `guest-launcher` stage that builds
it for Linux guests. The recipe is no image of mayfly's: mayfly will install the launcher into each
base while it is materialised. `mayfly-fake-tart` can hold guests that have no launcher until one is
written into them, answer the commands that do it, copy a guest's files with a clone and run the
launcher it finds there (`crates/mayfly-fake-tart/src/inside.rs`).
The launch's first line names the config's length, in the launcher, the transport and the fake. The
image store puts the launcher it is given into each base before the runner
(`crates/mayfly-adapter-tart/src/inject.rs`), refuses a base whose guest does not answer with that
file's SHA-256 and revision, records both, and lists a base with another revision as stale while it
serves on (contract cases IC-17, IC-18); the build recipe is version 2. The revision is the launcher's
own number, kept by `cargo xtask launcher-revision`. The release archive
holds the launchers and their list under `libexec/mayfly/guest` (`tools/xtask/src/guest_launcher.rs`),
and `mayflyd` checks and uses them (`crates/mayfly-composition/src/guest_launchers.rs`); it refuses to
start when it has none for a platform the configuration pins a runner for, or one that others may
write, naming the platform and the file; `service install` and `doctor` ask the same. The store's
mode without a launcher, where a base keeps its image's own, stays for tests alone.

On Linux the real launcher passes the `GuestTransport` and `ImageStore` contracts inside the fake
(`launcher = "real"`), with a script as the runner. Neither crate depends on the other: the tests read
the launcher's file where the build puts it. They hold the injection, `setup`, `install-runner` and a
launch through the adapter's own transport; how a job ended, read through `status`; a second launch,
answered `launched`; a clone of a used guest, refused as a base and for a launch; and `stop`, which
leaves no supervisor and no runner (`crates/mayfly-adapter-tart/tests/tart/guest/real.rs` and
`images/real.rs`). One job runs through the built `mayflyd` with it, to the runner's exit code
(`crates/mayfly-cli/tests/e2e_mayflyd/real_launcher.rs`). `release-check` starts the `mayflyd` of the archive it packed, which has to find its
launchers there (`tools/xtask/src/release/package.rs`). The packaging needs no part of its own: it
came with the fifth.

`cargo xtask hw01` builds the same launchers, puts one into a real guest and asks it to prove itself,
and gives them to the `ImageStore` contract on real Tart (IC-17 and IC-18 included); no Mac has run
that yet.

Open: the hardware checks, a real guest and a real runner first, and the macOS archive with both
launchers, which has not been built. The `IMG-01` entry of `release-blockers.toml` stays until the
launcher has run a job in a real guest.

#### IMG-02 In-guest job-started hook: the hard trust boundary
Cites: ADR 0090 (amended 2026-11-12, owner: accepted and required), ADRs 0030, 0082,
`doc/github-scaleset.md` §6.2. Bake a fixed job-started hook into every image beside the runner,
and have the launcher set `ACTIONS_RUNNER_HOOK_JOB_STARTED` to it and hand it the pool's
`allowed_repositories` and `allowed_events` as data (never interpolated into a command). The
hook reads `GITHUB_EVENT_NAME`, `GITHUB_REPOSITORY` and the payload at `GITHUB_EVENT_PATH`
(`pull_request.head.repo.full_name` against `repository.full_name`); a trusted job exits 0, any
other prints `::error title=Refused by mayfly::<reason>` and exits non-zero, failing closed
(missing or unreadable input refuses). It writes its verdict where the launcher reads it, so the
launcher reports a refusal as an observation and the control plane journals
`AssignedJobRefused{reason, by: hook}` and logs `job_refused`. The runner unpacks a job's
actions before the hook runs, so it never runs outside a disposable VM.
Accept: tests of the hook over synthetic payloads (each refused event, a fork, a missing or
unreadable payload: non-zero with its reason; each allowed event: zero); the launcher contract
test that the variable is set and the verdict reported; the image checks (OPS-02) refuse an image
without the hook. The timing, the failed job and what a fork PR's author sees are HW-02 checks
(spec §12 item 11, owner).
Closes a release blocker: the change that lands this card removes the `IMG-02` entry of
`release-blockers.toml`.
Note (GH-08, 2026-11-16): **no hard boundary on github.com until this card lands.** GH-08 starts
a runner only for an assignment its run lookup classified trusted, but GitHub, not mayfly, picks
which assigned job a runner takes: a runner started for a trusted job can be handed a fork's job
assigned beside it, and nothing in the guest refuses it yet. The window is open on every
github.com pool from GH-08 on, and it must close before any release (OPS-03); no guard code
narrows it meanwhile.

#### IMG-03 Refusal sink
Cites: ADR 0090 (amended 2026-11-12, owner: option A), `doc/github-scaleset.md` §5, §6.2, ADRs
0024, 0030, 0082. A small Linux image (official runner, IMG-02's hook set to refuse every job)
and a `StartSink` directive: the data plane clones and boots a disposable Linux VM (no macOS
slot), the control plane mints a JIT runner for it (I19), and the VM is deleted after its job or
at its deadline. KER-06G decides when (once per refusal, one at a time, only while nothing
trusted or pending is known) and pins the wire max at the assigned count while it is up. When no
sink can start (no capacity, no sink image), nothing waits: GitHub's release fails the job.
Accept: an e2e test over fake-github and fake-tart: a refused job is taken by the sink and
failed, the sink VM deleted, and the wire max pinned then restored; no sink while a trusted job
is assigned; no sink with `cancel_refused_runs`. Whether a Linux runner in a scale set whose jobs
ask for macOS labels receives them, the sink's latency and the pin with a backlog are HW-02
checks (spec §12 item 12, owner).
Until this lands, a public repository requires `cancel_refused_runs = true` (owner, 2026-12-22, ADR
0090); OPS-03 and HW-03 do not wait for it. This card lifts that rule where it is written: ADR 0090,
plan §7.2 and its configuration paragraph, `doc/github-scaleset.md` §6.2, `doc/security.md`,
`PoolConfig::cancel_refused_runs`'s doc, and the OPS-03, OPS-04 and HW-03 cards.

#### IMG-04 Variables for the runner's environment
Cites: ADR 0082 decision 4, ADR 0097 decision 6, philosophy §8. The launcher starts the runner with a
login's few variables and nothing else, so a job sees none that an image's own login scripts set: a
tool outside the default `PATH`, a `JAVA_HOME`, a proxy. Only HW-02 can show whether jobs miss one;
if none does, this card is closed without a change. Otherwise: a file `runner.env` in the image,
beside the launcher, `NAME=value` a line, read as text and never by a shell, whose variables the
launcher adds to the runner's environment and to nothing else. It is used only when it and its
directory are root's and nobody else may write them; a malformed line, or a name mayfly sets itself
(`ACTIONS_RUNNER_INPUT_JITCONFIG`), refuses the launch before its answer, so no config is sent. It
holds no secrets: every job of the image can read it, and the runbook says so.
Accept: contract tests of the launcher for an absent file, each variable delivered to the runner
alone, and each refusal; an ADR amendment; the runbook's image section.

#### IMG-05 A stale base is replaced by one built beside it
Cites: ADR 0097 decision 9, ADR 0087 decisions 4 and 6, ADRs 0024, 0025, 0026, 0039; dm §6.7, §9.3;
plan §9. Decided by the orchestrator with an advisor, 2026-12-24; the ADR is Proposed. A base with
another launcher than mayfly ships (`ImageListing::stale`, IMG-01) serves on while the control plane
has a second one built through the placement's refresh path. Once that is Ready new clones use it, and
the old one is evicted after its last clone is gone. The data plane only reports; it never retires a
base on its own judgement. A **release blocker** at least up to and including commit 5: after a first
tag the new fields would need two releases, prepare then activate, and every upgrade would leave old
launchers behind.
Eight commits, each safe alone, after OPS-01C's fourth (both edit the model and the listing's
handling):
1. Model first, `formal/image_store.qnt`: a second base, clones tagged by base, the shipped launcher
   changed by an upgrade, the control plane's pointer and previous base, and `requestRefresh`,
   `switch`, `rollBack` and `evictPrevious`. Invariants: `oldServesUntilNewReady` (the pointed base's
   entry and VM do not change while a refresh is pending, failed or crashed),
   `pointerOnlyAtReadyIntact`, `atMostTwoBases`, `atMostOneBaseBooted`,
   `deleteAllowedOnlyWhenOwnedStoppedFree` per base, `refreshOnlyFromCurrentRunListing`,
   `noCloneOutsideRecipeFloor`. Scenarios: an upgrade with a clone alive throughout still switches; a
   refused refresh keeps serving; a downgrade rolls back.
2. A base's `revision` (its generation under one digest and runner version, not the launcher's): 0
   keeps today's name, n ≥ 1 appends `-g<n>`. `BaseRef { runner_version, revision }` in the
   placement's state; optional fields, left out when 0, on `BaseRefreshRequested`,
   `ImageMaterialised`, `ImageEvicted`, `BaseRolledBack` and the two placement directives, with new
   goldens beside the old; the store's name check takes the new form.
3. `ListedBase.stale` (`launcher` or `recipe`), optional, in the next protocol minor, through the
   inbox to the view; and the policy, from a listing of the current run only: a stale pointed base
   with no previous one and nothing pending asks for a refresh with the next revision; a stale one
   whose previous base is listed and current rolls back, with no build; a refused refresh is tried
   again after a fixed backoff; one refresh at a time per host.
4. Capacity: a build takes a VM slot and its memory in the ledger as well as its disk, and the
   reconciler keeps that free of new prepares while a refresh is wanted, so a full host starts it at
   the next job's end. One that does not fit is refused and the old base serves.
5. References counted per base; a stale previous base evicted at zero by `EvictImage` and its proof
   (one that is not stale stays for a rollback); prepared, unassigned attempts on the old base
   retired.
6. `mayfly status` per image: `base current`, `refreshing (launcher)`, `waiting: macOS slot`,
   `waiting: disk, needs N GiB`, `refresh refused: <reason>, retry <time>`. `doctor`'s `image_bases`
   warns of a base stale for over 24 hours, with the reason. INFO `base_refreshed`, WARN
   `base_refresh_refused`, metric `bases_stale{reason}`. No setting.
7. Ready bases of another recipe: listed as unusable, their placement not admissible, refreshed;
   nothing serves from them, so in place is acceptable. **An upgrade by itself must never close a
   pool:** a clone refused because its base is of another recipe does not count for the pool's
   breaker, as it does today (`EffectFailed`), and a trip such refusals caused before is cleared, or
   never comes about because nothing asks for the clone.
8. A host whose disk never holds two bases: stop admitting, wait for the last clone, evict, build.
Limits to write down: on a full host the new launcher waits for the next job's end and the build;
running jobs end on the old one; small disks wait for commit 8 with the reason shown.
Accept: the model's invariants and scenarios; `DETERMINISM_CASES` and the placement matrix over
`BaseRef`; an end-to-end upgrade over fake-tart with a clone alive throughout, a build that fails, and
a restart at each step; ADR amendments; commit 5 removes the `IMG-05` entry of
`release-blockers.toml`.

#### IMG-06 The launcher closes descriptors the guest's agent leaks
Cites: ADR 0097 (its consequence on leaked descriptors), ADR 0014, `supervise` in
`crates/mayfly-launcher`. A descriptor the guest's agent leaves open in what `tart exec` starts stays
open in the runner and its job. The supervisor names such descriptors in the runner's log and cannot
close them: closing one the program did not open takes `unsafe`. HW-01 shows whether Tart's agent
leaks any, on macOS and on Linux; if it leaks none, this card is closed without a change. Otherwise,
as proposed: `supervise`, which lists the leaked ones first, replaces itself (same process id, the
config still unread in its pipe) with `/bin/bash` running a fixed script that closes every descriptor
over 2 and starts `supervise` again. A fixed marker argument on the second start stops a loop; that
start logs what was closed and anything still open. Without `/bin/bash` it carries on and logs as it
does now. When nothing leaked nothing changes. In a trial on Linux the script closed descriptors 9,
142 and 1000, and 301 of them in about 20 ms; macOS's bash 3.2 is to be checked. Rejected so far:
`rustix`, whose `close` is `unsafe` and whose `fcntl_setfd` needs a borrowed descriptor; `nix`, a new
dependency whose `close` is safe to call but sound only before the program opens anything.
Accept: contract tests with low, high and many leaked descriptors, none of them open in the runner; no
second replacement; no bash; the config nowhere but in the pipe and the runner; an amendment of ADR
0097 for the owner.

#### IMG-07 A newer runner on the same image
Cites: ADR 0091 decision 10 (its amendment of 2026-12-25, proposed), ADRs 0030, 0039, OD12, P17, P18,
IMG-05, OPS-06. **Blocks a first release**, with the first two parts of OPS-06; an entry in
`release-blockers.toml`. A digest keeps the runner version it was first registered with
(`manifest_immutable`), so a newer runner needs an image with another digest, even when the image is
fine. After IMG-05, whose side-by-side replacement it uses.
1. A manifest that names a newer runner for a known digest: the next start asks for a refresh
   (`RequestRefresh`), a base with that runner is built beside the current one, new clones move over once
   it is ready, and the old one stays for a rollback. Jobs go on meanwhile. No ERROR, and no other digest
   needed. An older version than the current one is a rollback, if its base is still there.
2. `mayfly image refresh <pool>` (OPS-06) leads to the same path; there is no second one.
3. Model, domain model (`Image`: what of a manifest is fixed by its digest) and ADR 0091 decision 10
   first.
4. `mayfly image init --replace` then writes the change it refuses today, and `doc/images.md` loses the
   limitation.
What GitHub refuses, read on 2026-12-25 at
<https://docs.github.com/en/actions/reference/runners/self-hosted-runners> ("Runner software updates on
self-hosted runners"): "If you do not update your runner within 63 days of a new major, minor, or patch
version becoming available, the GitHub Actions service will not assign jobs to it. If a critical security
update is required, the service will not assign jobs until the runner is updated." That is of github.com
and GitHub Enterprise Cloud; for GitHub Enterprise Server the same page says 30 days. It says too that
the day a version becomes available can differ from its release date. ADR 0030 said 30 for all; its
correction is proposed there. The numbers can change, so the text names the product and the date read.
5. The dates of a version come from GitHub, read the same day at
   <https://docs.github.com/en/rest/actions/self-hosted-runners>:
   `GET /orgs/{org}/actions/runners/deprecations/{version}` and, for a repository's runners,
   `GET /repos/{owner}/{repo}/actions/runners/deprecations/{version}`. They answer
   `registration_deprecates_at`, from when the version can no longer register, and
   `runtime_deprecates_at`, from when it gets no jobs; `null` means no date is set.
6. Permissions: the organisation's needs "Self-hosted runners", read, which the App of an organisation
   has (ADR 0045, `doc/github-scaleset.md` §13). The repository's needs "Administration", read, which an
   App for repository runners has as "Read and write". So no wider permission is expected. Should one be
   needed after all (GHES, a later change), that is a decision for ADR 0045 and never a detail of this card.
7. Without an answer (no permission, GHES without the endpoint, offline) `status` and `doctor` count from
   the release date of the next version plus the documented days, say that this is an estimate, and never
   refuse or delay a job because of it. Without either they say that the age is not known.
Accept: e2e on fake-tart: a newer runner on the same digest with a job running throughout; a build that
fails keeps the old base serving; a rollback; an older build that reads the new events; the three
sources of the date (GitHub's answer, the estimate, none), the last two with jobs still running.

#### IMG-08 An image's repository from its manifest
Cites: ADR 0091 decision 7 and its alternatives, ADR 0087, `doc/event-store.md` §6. A host pulls from one
`[images] repository`, so a macOS and a Linux pool from two public repositories do not work on one host:
the operator has to push both images to one of their own. The repository is in each manifest already. As
proposed: it goes with the pull directive (an optional field; prepare, then activate, if an older data
plane would pull from the wrong place), `[images] repository` becomes the default, and the registry's
realm hosts stay a list for the host. Not a release blocker.
Accept: two pools from two repositories on one host over fake-tart; an older peer refuses rather than
pulls something else; `doc/images.md` loses the limitation.

#### IMG-09 Why an image isn't ready, in `status`
Cites: plan §3.3, §5.2, §11, `doc/event-store.md` §6, FND-05H, CP-31. `mayfly status` and `doctor` say
only `failed` of an image that could not be placed; the reason is a line in the log of the data plane,
`image_not_pulled` or `base_not_made`. It is the first thing a new user runs into. The refusal carries
an optional reason: the step, from a bounded set of words, and whether a limit ran out. It goes from
the data plane through the protocol and the placement's event to the projection, and `status` and
`doctor` show it, with the log's event to look for. A placement that is tried again (CP-31) shows the
same reason and when the next try is. An older build ignores the field, so one commit is enough. Not a
release blocker, but done before the text of the first release is written.
Accept: each step's reason seen in `status --json` and in `doctor` over fake-tart, and an unknown word
from a newer build shown as it is; goldens for the event with and without the reason; the text of the
runbook.
**And a manifest that was not taken** (`image_registration_refused`, the review of `image init`): its
digest is registered with another runner version or revision, and the pool stays on the image it had.
Today only `mayflyd`'s log says so, with the registered values. `status` and `doctor` say for the pool
that its manifest was not taken, which image goes on serving, and the runner version and revision that
are registered, so that they can be entered, with that runner version's own SHA-256.

#### IMG-10 A proxy named in the configuration
Cites: ADR 0087 (its amendment of 2026-12-25), ADR 0064, plan §13. mayfly uses no proxy, so a host that
reaches the registry or GitHub only through one cannot work. As proposed: a field of the configuration
names it, never the environment; through it only hosts the operator named are asked, the registry and
`[images] realm_hosts`. The operator's list then stands in for the check of the address, which a proxy
makes itself. For `mayfly image init` a redirect's host must be listed too. GitHub's client gets the
same field. First HW-01's answer: whether Tart's pull takes the proxy from macOS's settings. Not a
release blocker.
Accept: over a fake proxy: a pull's check and a GitHub call go through it, a host that is not listed is
refused before anything is sent, and the environment's proxy is still ignored; runbook and `doc/images.md`.

#### OPS-02 Image manifest
Cites: plan §8, OPS. Manifest schema (`schema`, provider, OS, arch, digest-pinned source, runner
version, capabilities, host requirements), `mayfly image verify`, refusal of tag-only references.
Accept: valid/invalid fixtures.
DEC-01: manifest fields runner version and its SHA, launcher hash, guest-agent requirement (images
without it refused, ADR 0038); `image withdraw` with CP-07.
Note (CP-07): the pin use case saves `PinImage` with a read of the image's `Image` stream and
refuses a withdrawn image. That closes the one window `withdraw_image` cannot: a pool stream
created and pinned after the withdrawal's last listing of the pools. *(Superseded by OPS-02's
correction below: the read narrows that window without closing it.)*
As built (OPS-02, ADR 0091's OPS-02 section): the manifest is `mayfly-composition::manifest`, a TOML
file of schema 1 (`schema`, `provider = "tart"`, `os`, `arch = "arm64"`, `source =
"<repository>@sha256:<64 hex>"`, `revision`, `[runner] version sha256`, `[launcher] sha256`,
`[capabilities] guest_agent = true`) read like the configuration: a tag-only source, a tag beside
the digest and any other digest form are refused, and so is an image without the guest agent
(golden reports under `tests/fixtures/manifest/`, `tests/manifest.rs`). `mayfly image verify
<manifest>` checks one file alone, offline: 0 and a summary line, 78 and the report, 64 for a
command line that does not parse (`mayfly-cli`'s `tests/image_verify.rs`). `mayflyd` reads every
pool's manifest at start (`daemon::load`, `manifest::resolve`) and refuses to start (78, each
problem under its pool, `pools[0].image_manifest (source)`) when one does not read or disagrees
with the deployment: another repository than `[images] repository`, another guest than the
pool's `guest_os`, a runner pin other than another pin of the same package, or another manifest
for a digest another pool names; each manifest's runner pin joins the data plane's pin table, so
`[images.runners]` stays optional. Every run, after `ConfigurePool`, registers each pool's image
(`ImageRegistered{digest, manifest: {os, runner_version, revision}}`, unchanged v1: the
checksums and the architecture stay in the file), records its verification and pins the pool
(`mayfly_control::images::{register_image, record_verification, pin_image}`), each idempotent by
a derived command id, the pin's including the pool's revision read, so pinning back to an earlier
image is a new command (`tests/store/images.rs::should_record_each_move_when_a_pool_is_pinned_back_to_an_earlier_image`).
The pin is refused unless the image is `Verified`, names the stream's `ImageVerified` event as
`verified_ref`, and is saved with a read of the image stream, so a withdrawal committed between
its read and its save refuses it
(`should_refuse_the_pin_at_commit_when_the_image_is_withdrawn_after_the_read`). A refusal at run
time (`manifest_immutable`, a rejected or withdrawn image) leaves the pin as it was, logged at
ERROR (`image_registration_refused`, `image_pin_refused`). Pinned under `mayflyd` by
`tests/daemon.rs::should_pin_each_pool_to_its_manifest_image_when_the_daemon_starts` (a, then b
after a restart with `previous`) and `should_refuse_to_start_when_a_pool_manifest_names_a_tag`.
**Correction to CP-07's note (found at OPS-02):** the pin's read narrows the window without
closing it. When a pin of a pool created after the withdrawal's listing commits *first*, the
withdrawal still commits after it (it never read that pool's stream, and the pin wrote none it
reads), leaving a withdrawn image pinned. Closing it needs a stream both units touch, for
example a two-step withdrawal (`WithdrawalRequested` on the image stream before the listing, a
pin refused while it stands, `ImageWithdrawn` saved with the reads of the pools listed after it):
an `Image` change, model and decision first, for the task that gives `mayfly image withdraw` its
caller (RT-03; nothing withdraws under `mayflyd` today).
Needs VER-09: no daemon test pulls an image (the daemon tests' repository is a loopback address
nothing serves, so the pin's placement fails at once, offline); a `mayflyd` test that takes a
pool's manifest through pull and materialisation to an admissible pool (with CP-08's terms)
waits for the local OCI registry harness (done: VER-09, `tests/daemon.rs`, `mod placement`).
Planned, no task yet: comparing `[launcher] sha256` with the image's launcher (today it is
recorded and format-checked only), and recording `ImageRejected` when a pull drifts (today the
drifted pull fails at the data plane: the placement `Failed`, the pool not admissible there).
Deferred: a minimum host OS version as a host requirement (no probe reads it yet; a new key of
the schema) and a `--config` check in `mayfly image verify` against a deployment (`mayflyd`
makes those checks at start).

#### OPS-03 ⛳ Release workflow
Cites: fnd §7. Tag-triggered release: macOS arm64 (and Linux) archives, `SHA256SUMS`, build
provenance attestation, CycloneDX SBOM; signing/notarisation documented as (owner) follow-up.
Accept: dry-run on a branch produces artefacts; (owner) first tag.
Depends on CP-11: a release lets any operator allow a public repository, where an outsider's fork
pull requests must start no VM. It does not wait for IMG-03 (owner, 2026-12-22): the release's docs say
that a public repository requires `cancel_refused_runs = true`, why and at what cost
(`doc/security.md`).
ADR 0044: Homebrew is the distribution and update channel (a formula or tap, with a caveat that
points to `mayfly uninstall --purge`); no self-update or update check exists anywhere.
Note (OPS-01): the formula has no `service` block (`mayfly service install` owns the
LaunchAgent); its caveats say `mayfly service uninstall` before `brew uninstall`, a
`launchctl kickstart -k` after `brew upgrade`, and the manual removal (`doc/runbook.md`).
As built (OPS-03, ADR 0096, Proposed): `.github/workflows/release.yml` over `cargo xtask
release-verify|release-check|release-assemble|sbom` (`tools/xtask/src/release/`); a tap's formula
rendered into the release, its caveat naming `mayfly uninstall --purge` as not built (OPS-08).
The binaries are built on their own target; the SBOM and notices come from `cargo tree` and
`cargo metadata`, checked against what the build compiled.
(owner) still open: the dry run (no workflow has run; the workflow must be on `main` first), the
macOS build, its platform tests and formula under Homebrew, the attestation and the draft, the
first tag, the tap, signing and notarisation. Before the first tag (`doc/runbook.md`): the
entries of `release-blockers.toml`, which `release-verify` refuses on (IMG-02, GH-08's note;
IMG-01, the launcher and image), and tag and environment protection. `cargo xtask set-version`
changes the version.

#### OPS-04 Runbooks
Cites: plan §10. `doc/runbook.md`: stale runner, disk full, GitHub outage, lost guest, orphan
review, keychain locked, safe mode, upgrade/rollback.
DEC-01 adds: quarantine cases (never auto-deleted; how to resolve), provider limitation reports,
image refresh, diagnostics bundle, the external dead-man alert on the heartbeat metric.
OPS-01C (with its commit 8) adds: a Tart folder gone for good (`install --replace --leave-vms`):
its VMs are recorded lost and never deleted, also if the folder returns; do not move or copy
`mf-*` VMs from it into the configured folder by hand, since mayfly cannot tell such a copy from
the VM it manages under that name, and may delete it.
CP-11 adds: allowing a public repository (`cancel_refused_runs = true` first, until IMG-03).

#### OPS-05 Watchdog, heartbeat metric, distinct exit codes
Cites: dm P25, ADR 0031. Heartbeats per supervised loop, stall > T_wd exits with the watchdog code,
crash-loop detection starts into safe mode, `mayfly_heartbeat_timestamp_seconds`, distinct codes
for lock refused, watchdog and invalid config.
Accept: F40 at integration level; the codes are distinct and documented.
Note (OPS-01, ADR 0095): the proven refusals under `--launchd` exit 0 and are not crashes; crash-loop
detection must not count them.
Note (KER-10F/G): the crash-loop finding is the input `HostRun`'s `MintEpoch.crash_loop` takes
(K starts within W before `RecoveryCompleted`, from the watchdog's own start record outside the
journal, so it holds when the journal is what crashes). Accept adds: a component test in which
the K-th start within W mints with `crash_loop` and that run is refused a verified restart.
Note (LNK-01, ADR 0094): under `--role control` one process begins many runs, one for each data plane
that says hello, so a count of process starts does not see a data plane that flaps. Count runs that
ended before `RecoveryCompleted` too, or say why not; the daemon spaces them by up to 5 s meanwhile.

#### OPS-06 `mayfly image refresh <pool>`
Cites: ADRs 0030, 0039; dm P17, P18. The command (pull by digest and record it; base named by
digest and runner version; boot once and install the pinned SHA-checked runner via `tart exec`;
verify; move the pool's base pointer keeping the previous; GC unreferenced bases), runner-age
warnings in `status`, the optional daily runner-only refresh per pool, rollback to the previous
base.
**Blocks a first release:** the warning in `mayfly status` and `doctor` before GitHub stops giving jobs to
the pinned runner (from the dates GitHub gives for its version, IMG-07), and the newer runner on a known
digest, which is IMG-07's. The rest (the daily refresh, the collection of unused bases) does not.
Accept: e2e on fake-tart: refresh, use, roll back; a SHA mismatch refuses the runner; the warning at its
threshold, and `doctor` when GitHub does not answer.
Note (CP-07): the operator path for a `Failed` placement (P17's failure path: a refused pull or
first materialisation, or a drift) is this command: it requests the pool's placements again, a
failed one included (`RequestPlacement` after `Failed` starts again); the placement manager never
does it on its own.

#### OPS-07 `mayfly diagnostics bundle`
Cites: ADR 0036, philosophy §5.1. A local, redacted archive (version, config with references only,
`doctor --json`, `status --json`, recent logs, event kinds and counts, projection summaries,
provider and OS versions) and its listing; nothing sent anywhere.
Accept: a canary-secret test over every bundle file; golden listing.
Note (OPS-01): `doctor` runs an `exec:` secret command and sends a request to `api_url`; the
bundle must not do either without an opt-out.
Note (DEC-05, ADR 0066): the bundle carries every open quarantine case with its reason and
evidence, `vm_vanished_externally` included (golden listing).
Note (DEC-07, ADR 0066 amended): it also carries every attempt with a recorded desync (the
`attempts` view's `desync`, its `VmVanished` event and the stream's events before it), since a
vanish closes the attempt instead of opening a case (golden listing).
Note (OPS-10, OPS-12): `doctor`'s `config`, `image_manifests` and `folders` details hold full paths,
which may contain a user name, so the bundle redacts them.

#### OPS-08 `mayfly restore` and `mayfly uninstall --purge`
Cites: ADR 0043, ADR 0044, plan §8.4, §10, §11. `mayfly restore <backup>` restores the automatic
pre-migration backup (taken before every migration; ES-09's restore path), refuses a backup of a
newer schema than the binary, and leaves the daemon in the recovery path of plan §10 so that VMs
created after the backup are quarantined (`ownership_doubt`), never deleted or asserted.
`mayfly uninstall --purge [--dry-run | --apply <plan-id>]` plans first, then removes exactly what
mayfly created: journal and state, its VMs and image bases (each only with the ownership proof:
journal record, exact `OwnedVmName` and generation; foreign or unprovable VMs and bases are
reported and left) and its runner registrations; Homebrew's caveat points to it. Both are
destructive operations on a real host: run only by the owner or on the owner's explicit request,
never by an agent (CLAUDE.md); agents test them on the fakes.
Wanted before a first release. Two states have no way out today and each needs one that is safe:
- **Safe mode with a journal older than what the host has run** (`epoch_below_floor`): the floor
  file or the places history holds a later epoch than the journal, as when an older copy of the
  state directory was put back. No command ends it, and putting the newer journal back does not
  either once a safe run has raised the floor.
- **`journal.db` and `tart/` deleted by hand, `host-id` and `places.json` left:** the new journal is
  below the floor the history holds, so the daemon is in safe mode. Starting over must be possible
  without taking an empty folder as proof that the old VMs are gone.
Accept: on the fake provider and fake-github, a purge removes only owned VMs, bases and
registrations and leaves a foreign VM and a base it did not create; `--dry-run` changes nothing;
a restore of an older backup quarantines later VMs and deletes none; each of the two states above
has a documented command that ends it and deletes nothing without proof; (owner) on the real Mac.

#### OPS-09 Service install for the split roles
Open. Cites: ADR 0031, ADR 0094. `mayfly service install` writes one LaunchAgent for `--role all`. Two
for `--role control` and `--role data`: same user and configuration, each restarted alone, the data role
stopped first on an upgrade, a rollback or a change of roles, and the all-in-one agent never beside them.
Accept: the plists as goldens; an install over the other shape is refused with what to do; (owner) on the
real Mac.

#### OPS-10 Refuse a writable image manifest
Built (the As built note below). Cites: ADR 0091 decision 8 (owner, 2026-12-21); `doc/security.md`. A manifest carries the runner's
checksum, so whoever can write it chooses the runner. `mayflyd` refuses to start when an image manifest
is writable by group or others, naming the file and the `chmod` that mends it, and `mayfly doctor`
reports the same. It holds in every role: `--role data` reads the manifests too.
Accept: a test per role and one for `doctor`, passing as a non-root user; the refusal's exit code is the
configuration's; the runbook and the release notes say what an operator with a `0664` manifest does.
As built (OPS-10): `manifest::open_trusted` opens the manifest once (following a symlink),
refuses `mode & 0o022` from that descriptor, and the same file is read. `daemon::load`, which all three
roles go through, reads with it (exit 78, `chmod go-w '<path>'`); `mayfly doctor` gained the
`image_manifests` check (`fail` with the daemon's line; `warn`, nothing to check, without a
configuration that loads, or for what is not a regular file), which opens each regular manifest and
does not parse it. `mayfly image verify` is
unchanged: it checks content, not the mode. Not judged, recorded in `doc/security.md`: owner,
directories, ACLs, a change after the start, the configuration file (OPS-12 later judged the owner and
the configuration, and warns about the folders). `doc/runbook.md` starts here with
this one entry; OPS-04 writes the rest.

#### OPS-11 Escape control characters in shown paths
Open. Cites: fnd §5; OPS-10. A path from the configuration is printed as it is by `mayfly doctor`, by
start-up refusals and by configuration errors, so a newline or a terminal escape sequence in it can
forge or hide lines of what an operator reads. Show control characters escaped on all three.
Accept: a test per surface with a path holding a newline and an escape byte; a path without control
characters is shown as today, the `chmod` line of the manifest refusal included.

#### OPS-12 Refuse a file someone else may have written
Built (the As built note below). Cites: ADR 0091 decision 8 (amended, owner, 2026-12-23);
`doc/security.md`. The configuration says which manifests to use and can name a command to run, so
`mayflyd` refuses one writable by group or others, and refuses the configuration or a manifest owned
by neither root nor the user it runs as (owner, 2026-12-23). A folder above them that another user
can write to is a warning in `mayfly doctor` only (owner, 2026-12-23). Before HW-03.
Accept: for both files a test per role, group and others bits, `0644` and `0600` accepted, a foreign
owner; all passing as root and as a non-root user; `doctor` reports both refusals and the folders.
As built (OPS-12): `trusted_file` holds the rule for both files (`judge`, `open`); `Config::load_trusted`
and `Manifest::load_trusted` take the user's uid, and `daemon::load` passes the effective one
(`load_as` for a test). `mayflyd` reads its log level through the same check. `doctor` judges for its
own user and gained `folders` (`verify::check_path` over the path and its resolved target).
`Config::load` still judges nothing: `config validate` and `--config` for the socket. Limitations: ACLs,
a change after the start, a FIFO, the folders of a middle link in a chain of links; a path with `..`
is reported as not fully judged.

#### OPS-13 A contract suite for `mayfly doctor`
Open. One of the four guardrails the owner agreed to (2026-12-23). Cites: plan §11; OPS-01, OPS-10,
OPS-12; `mayfly_composition::operator::doctor`. Each check has tests of its own, and nothing holds
all of them, or the next one, to the same promises:
1. a check that could not look (no permission, a missing tool, a daemon that does not answer, output it
   cannot read) never reports `ok`;
2. every command it suggests, run as printed by the reader it is printed for (the user it names, with
   or without `sudo`), repairs the fault it is printed beside and breaks nothing that was healthy;
3. no check outlasts its deadline, whatever it asks.

Accept: one suite over the list of checks, so that a new one is in it without being added by hand; each
check driven through its faults against fakes and temporary folders (never a real `tart`, `launchctl` or
`sudo`); suggested commands taken from the printed text and run, not rebuilt by the test; for each
promise, a deliberately broken check that the suite fails.

#### OPS-14 A pulled image no pool needs is deleted
Open; after OPS-01C (commit 4); before IMG-05 (both edit `formal/image_store.qnt`); before a first
release, as an entry written without its origin can never be deleted automatically. Cites: ADR 0087
(amendment proposed with commit 5 below), 0039 (decision 2). Decided by the orchestrator with an
advisor (2026-12-24); not the owner's decision.

Today eviction deletes only the base: a pulled image and its registry entry stay for good.

- **Control plane:** `RequestEviction` also from an idle `Pulled` or `Failed` placement. Evict when no
  pool pins it, no lease references it, nothing is pending and it is not a pool's previous pin. A
  previous pin goes, oldest first, only when a pull or materialise of a current pin on that host was
  refused for disk.
- **Protocol (next minor):** optional `EvictImage.release_image`, the digest, scope placement only; an
  older data plane ignores it. The data plane infers no digest from a base's name.
- **Registry (additive):** `ImageEntry.origin`, `created` only when a complete OCI listing did not name
  the reference and its cache folder was absent before `tart pull`, else `found`; `releasing`, written
  before the delete. `found` or absent is never deleted automatically.
- **Proof before `tart delete <repository>@<digest>`,** under the digest's and the admission lock: the
  entry reads and its `source_ref` is the configured repository at that digest; `origin` is `created`;
  no base entry in any state has this source digest; a real folder whose stamps match the record; no
  link in the repository's cache folder resolves to it; a complete OCI listing names it. Then
  `releasing`, delete, absence from a complete listing, drop the entry and its manifest. A failed
  check keeps the image and says why. `recover` finishes a `releasing` entry only if the proof still
  holds.
- **Model first:** image entry absent, created or found; releasing, tagged, pinned, a second base;
  invariants `imageDeletedOnlyWhenCreatedUnusedUntagged`, `noImageDeleteWhileBaseRecorded`,
  `noImageDeleteWhilePinnedOrPrevious`, `releaseOnlyOnControlPlaneRequest`; a scenario that an
  unpinned image is in the end gone; negative controls (by prefix, a quarantined base, a found entry).
- **User:** no setting. `status` counts images in use, kept for rollback and not removed; `doctor`
  `image_cache` warns and names the manual command; one WARNING `image_kept_unproven` per entry.
- Commits: model; registry fields, release, contract cases with a broken store and fake-tart's gc;
  protocol field; control plane; status, doctor, runbook, the ADR 0087 amendment (proposed) and a note
  on ADR 0039.
- Limits: entries already on hosts stay until removed by hand; APFS sharing and the installed Tart's gc
  are to confirm in HW-01; an unpinned `Failed` placement is evictable, not retried (CP-31).

#### TART-01 Tart 2.28.0 → 2.41.1
Cites: plan §8.2, ADR 0039, ADR 0087. Tart moved to github.com/openai/tart (licence FSL-1.1,
Apache-2.0 future; mayfly drives it by argv only). Bump the pin (`parse::SUPPORTED_VERSIONS`), re-read
every command and JSON shape the adapter parses (`list`, `get`, `clone`, `set`, `run`, `stop`,
`delete`, `exec`, `pull`; `tart set --mac` exists since 2.41.0, so the MAC is even weaker evidence),
record new fixtures under `tests/fixtures/tart-2.41.1/`, bring `mayfly-fake-tart` to parity (pull
layout, cache naming, chunk checks, new flags refused or accepted as Tart does), and re-check what
ADR 0087 assumed of 2.28.0 (the re-serialized cached manifest, unchecked blobs, the symlink of a
requested digest).
Accept: both versions' fixtures parse; the VmProvider, GuestTransport and ImageStore contracts green
over fake-tart in 2.41.1 mode; HW-01X's command gains the 2.41.1 confirmations.
Accept changed (TART-01): "both versions' fixtures parse" became "the 2.41.1 fixtures parse and
the 2.28.0 `get` shape is refused", since only 2.41.1 is supported (a version update needs no
ADR, owner 2026-11-11).
As built (TART-01): 2.41.1 only, since 2.28.0 cannot work: its `get` prints no `MACAddress` (no
instance id, ADR 0026), its `exec` aborts (`try! Term.GetSize()`) when stdout is not a terminal,
as under the process runner, and its `clone` silently replaces an existing VM (no
`--overwrite`). The licence changed with the release: 2.28.0 is under the Fair Source License
0.9, 2.41.1 under FSL-1.1-ALv2 (plan §1.3); mayfly only runs Tart as a separate program. So only
the 2.41.1 fixtures parse (derived from its source, `tests/fixtures/tart-2.41.1/README.md`) and the
2.28.0 `get` shape is pinned as refused (`parse::tests::should_refuse_tart_2_28_0_when_its_get_prints_no_mac`).
Units: `Disk` is whole decimal GB rounded down, `null` whenever Tart's read of the size fails
(for one, a running VM's ASIF disk); the ceiling is the larger of `(Disk + 1) × 10⁹` and `Disk`
GiB. Because an unknown disk closes disk admission host-wide (ADR 0052), `clone_vm` reads each
new clone while it is stopped and records its ceiling in the base registry (`clone_disks`, an
optional field, with the instance id it was read for); the inventory uses it only when Tart
prints `null` and the VM still has that instance id, else the disk stays unknown; an older build
ignores the field (pinned by `tests/tart/calls.rs::should_count_the_disk_recorded_at_clone_time_when_tart_prints_none`).
A macOS job clone gets `tart set --random-mac --random-serial` (a new machine identifier; the
flag exists in arm64 builds only), a base `--random-mac` only, since its config must stay the
image's but for the MAC (pinned by `tests/tart/calls.rs::should_clone_from_the_local_base_then_draw_a_random_mac_when_cloning`).
2.41.1 caches a pulled manifest as served (2.28.0 re-serialized it); it is still never compared
with the requested digest, so the image store still never reads it (pinned by
`tests/tart/images.rs::should_never_read_the_cached_manifest_when_verifying_an_image`). Tart
refuses disk v1 and a manifest out of order, and `verify::layout` now requires that order too;
`tart set --mac` (2.41.0) makes the MAC weaker evidence still; a linked digest is listed
`<repo>:<digest>` and `tart delete` of the link also collects its entry; 2.41.1 creates
`cache/content/` under `TART_HOME`. `TRACEPARENT`, `TRACESTATE`, `OTEL_*` and `SENTRY_DSN` never
reach Tart (foundation §3, child environment); the hypervisor limit is matched on Tart's own
wording. fake-tart emulates 2.41.1 only: served manifest bytes cached, the layout checked as Tart
does, a linked digest listed `<repo>:<digest>` and collected after its last link is deleted,
`set --mac` and `--random-serial`, short-only `exec -i`/`-t`, bare `RuntimeError` messages, an
ASIF disk printed `null` while it runs; its known gaps are listed in `fail.rs`.

#### DEP-01 Dependency and tool refresh
Cites: fnd §2, §7, §9; `deny.toml`; `tools/versions.toml`. `cargo update` within semver and the
gate; `cargo deny check`; each major bump one at a time, in its own commit with its reason; the
Rust toolchain, Quint, Apalache and Node pins; the GitHub Actions SHAs (with their version
comments).
Accept: the full gate green after each step; no new `deny.toml` exception without its audit.

#### HW-01X `cargo xtask hw01`: real-Tart checks from a terminal
Cites: ver §2, §5; fnd §9; ADRs 0015, 0026, 0037, 0038, 0039, 0058, 0082, 0087; the DEC-01,
SEC-02, DP-04 and DP-07 notes under HW-01. The owner decided on 2026-11-11 that the real-Tart
lane is one command the owner runs on their Mac from a checkout (Rust and Tart installed), with
no self-hosted runner. Agents build and test it against fake-tart; no agent runs it on real
Tart (CLAUDE.md). It now runs in parts, says beforehand what each does, adds to one report after
each check and can keep the images (`doc/hw01.md`; ADR 0015's proposed amendment); below is the
card as first built, `cargo xtask hw01 [--macos] [--service-mode --service-user <user>] [--report
<file>]`:
- **A throwaway home.** It creates a `TART_HOME` in a fresh temp dir (`0700`, checked as ADR 0087
  checks mayfly's private home) and passes it explicitly to every `tart` call; it never reads or
  writes `~/.tart` or the caller's `TART_HOME`, and refuses to go on if the home a call would use
  is not the one it created.
- **Pinned images, explicit network.** It pulls small test images by digest only, each pinned
  with its repository, digest, size and reason in a committed `tools/hw01/images.toml` (a tag is
  refused): an arm64 Linux image with the Tart guest agent, always; a macOS image only with
  `--macos`, because macOS images are tens of gigabytes. The same file names every network need:
  anonymous pulls from the public registry hosting those images, and the runner release the
  launcher's `install-runner` downloads (host, version and SHA-256 pinned). Nothing else leaves
  the Mac.
- **Everything HW-01 lists today.** The real-Tart `VmProvider` contract (`cargo xtask test --only
  real-tart --real-tart-home <its home>`: VP-01..VP-10, VP-13..VP-15) and VP-17; the generic
  `SecretProvider` contract (SP-01..SP-08) on `KeychainProvider::system` against a disposable
  test keychain it creates, and ADR 0058's `security -w` facts; and every DEC-01, SEC-02, DP-04
  and DP-07 confirmation under HW-01: the pull by digest and its listing name, the cache layout
  including the link form, `tart clone` from a cached digest not reaching the registry and
  leaving the base's change times alone, and `tart exec` and `install-runner` in a booted base on
  Linux (and on macOS with `--macos`). TART-01's confirmations join when it lands. The launchd
  service-mode check runs only with `--service-mode`: the owner names an existing dedicated
  user; the command installs a uniquely named temporary LaunchDaemon (one `sudo` prompt), boots
  the Linux image under it without a GUI session and removes the daemon. It never creates or
  deletes a user.
- **The `ImageStore` contract's image.** IC-01..IC-18 need a registry holding an image, and
  mayfly's launchers, which the store puts into each base itself (ADR 0097). The command clones the
  pinned Linux image and pushes it, unchanged, with `tart push --insecure` to a loopback OCI
  registry it serves itself on `127.0.0.1` (port 0) for the run, and builds the launchers with
  `cargo xtask guest-launchers` (at first it pushed an image with a test launcher in it, and IC-17
  and IC-18 were `not_run`); the gated contract
  world beside `tests/tart/images.rs` (`tests/real_tart_images.rs`) then pulls it by digest. Its
  `ManifestSource` reads the loopback registry's directory, because `RegistryManifests` speaks
  HTTPS only; `RegistryManifests` is checked against the public registry instead
  (`public-manifest-fetch`, the pinned Linux image). IC-14 (a macOS base beside a Linux one) runs
  with `--macos`, which also pushes a macOS contract image, and both runner pins; without them it
  is `not_run`. If any step of that fails, IC-01..IC-18 are reported `not_run` with
  the failing step, never passed; a check that needs `--macos` or `--service-mode` without the
  flag is `not_run` too.
- **It cleans up what it made, and only that.** Each VM, image, keychain, LaunchDaemon, process
  and file is written to the run's record (in the temp dir) before it is created. On every exit,
  success, failure or Ctrl-C, the command deletes exactly what the record names: a VM by its
  exact name after re-reading the MAC it recorded, a process by the PID it started, never by
  prefix, pattern or listing; then the temp dir. What it could not delete is listed in the report
  and on stderr.
- **A redacted, machine-readable report.** A versioned JSON file: per check `pass`, `fail` (with
  bounded evidence: exit codes, JSON shapes with values replaced by their types, the wording that
  matters) or `not_run` (with the reason), plus the macOS, Tart and toolchain versions and the
  image digests. Redaction happens before anything is written: no hostname, username, home path,
  serial number, hardware UUID, token or keychain content; MACs only synthetic (each real one
  replaced by a stable placeholder per VM); paths relative to the temp home. Evidence that fails
  redaction makes its check `fail` and is dropped. The owner sends the report back; agents turn it
  into fixtures (`crates/mayfly-adapter-tart/tests/fixtures/tart-<version>/`) and fixes.
Accept: the command refuses to start off macOS; its steps are tested on Linux against fake-tart:
a run creates and then deletes exactly its record's entries, leaving a VM and a home it did not
create untouched, also when a check fails midway and when the run is interrupted; the report's
schema test, and a redaction test that plants a hostname, username, serial number, real MAC and
token in check output and finds none in the report; an unbuildable contract image yields
`not_run` for IC-01..IC-18; `tools/hw01/images.toml` holds digests only. ADR 0015 gets a dated
amendment (owner, 2026-11-11): the real-Tart lane is `cargo xtask hw01` from a terminal and
`hardware.yml` is optional; the D14 row, fnd §7 and ver §2's hardware row follow. `cargo xtask
check` green.

#### HW-01 (owner) Real Tart checks: run `cargo xtask hw01` and send the report
Reworked by the owner's decision of 2026-11-11: no self-hosted runner. (owner) on the Mac, from a
checkout at the commit to check, runs the parts of `cargo xtask hw01`, `host homes` first, and
sends the one report back (`doc/hw01.md`).
Agents turn the report into fixtures and fixes, each in its own task; a `fail` or `not_run` stays
listed here until a later report passes it. Before the first run, (owner) confirms the runner pin
of `tools/hw01/images.toml` (`[runners."2.338.2"]` with its `linux-arm64` and `osx-arm64` package
checksums, computed from github.com's release downloads and not yet cross-checked) against the
v2.338.2 release page. `hardware.yml` is optional: should the owner register
a self-hosted runner later, it runs the same command and uploads the report. What is asked and
where it is answered ("planned": no part does it yet):

| Task | What is asked | Where |
|:--|:--|:--|
| TART-01 | `tart --version` | `host` |
| OPS-01 | `pmset -g custom` as printed and through `doctor`; `launchctl print` of an unknown job exits 113 | `host` |
| ES-14 | what a journal commit costs with both full-flush settings on and off (median, 99th percentile) | `host` |
| ES-14 | that a commit calls `fcntl(F_FULLFSYNC)` | by hand (`fs_usage`) |
| OPS-01C | a missing home; `list` in a new home makes no `vms`, `create` does; two homes; a renamed home and its file identities; a home on an unmounted volume | `homes` |
| OPS-01C | `tart stop` and `tart exec` on a running VM of a second and of a renamed home; that `tart pull` makes no `vms` | `linux` |
| OPS-01, OPS-01C | `mayfly service install` and `uninstall` under the real launchd; its retries on an exit that may mend, here a taken port; that a `mayflyd` that ended well stays down until `launchctl kickstart` | `service` |
| DP-07 | that a VM goes on when the launchd job that started its shim is unloaded | `service` |
| DP-07 | whether launchd ends the processes of a job when it drops the job (evidence of `vm-outlives-bootout`, not a verdict) | `service` |
| OPS-01C | how long a whole look at a home with many VMs and bases takes (one `tart get` each). Near 10 s, the `get`s run side by side or the bound of a former home grows: else new VMs would wait for good | planned |
| TART-01, DEC-01, DP-07 | the Tart command line, the run lock, the cache, `tart exec`, `install-runner` | `linux`, `macos` |
| DP-04, DP-07 | the `VmProvider` and `ImageStore` contracts (IC-14 with `macos` too) | `contracts` |
| SEC-02 | the `SecretProvider` contract and `security -w` | `keychain` |
| DP-07 | a VM under a launchd daemon of a dedicated user | `service --service-user` |
| IMG-01 | mayfly's own launcher built, put into a guest and answering for it (`guest-launchers`, `launcher-verify`), and installing the runner | `linux`, `macos` |
| IMG-01 | the store's launcher in a base, and a base with an older one (IC-17, IC-18) | `contracts` |
| IMG-01 | inherited descriptors, the exec's end, the config's bytes, an agent that is not up | `linux`, `macos` |
| IMG-01 | `brew install`, then a start of `mayflyd` | by hand |
| IMG-10 | open question: whether `tart pull` takes the proxy from macOS's settings, which mayfly's own requests do not | by hand, on a Mac with one set |
| E2E-02 | what one `status` costs at 5, 2 and 1 s with two VMs | `linux` |
| DP-08 | two pulls of one image at once | `linux` |
| CP-17 | what a running `tart exec` prints and exits with when `tart stop` ends its VM: mayfly reads a non-zero exit as a guest that failed its check, and quarantines | planned |
| CP-26 | that a pull waits for another of the same registry host | planned |
| CP-26 | that `tart clone` checks the new name again under a lock of the Tart folder: of two clones to one name, one is refused and the other's VM stays as it is | planned |
| CP-26 | that a `tart` child on macOS keeps the lock given to it as its stdin (`flock` on an inherited descriptor) until it ends, also once `mayflyd` was killed | planned |
| CP-27 | that a clone that only booted, as a base does, counts against the two macOS guests, and Tart's words then | `macos` |

In detail:
DEC-01: also verifies `tart set --random-mac` and MAC read-back, `tart exec -i`, the run lock and
its PID, shim survival across a daemon kill and `tart stop` semantics.
SEC-02: also runs the generic `SecretProvider` contract (SP-01..SP-08) on the real Keychain
(`KeychainProvider::system`, a disposable item in a test keychain), and confirms what ADR 0058
assumes of `security -w`: its trailing line break, exit 44 for an absent item, 36/51 for a locked
keychain, and hex output for a non-printable password.
DP-04: the command runs `cargo xtask test --only real-tart --real-tart-home <DIR>` (feature
`real-tart` of `mayfly-adapter-tart`, `tests/real_tart.rs`; the home holds only a local base
`mfb-contract`), which runs VP-01..VP-10 and VP-13..VP-15 (VP-11, VP-12 and VP-16 need injected
faults or an environment log: fake-tart only). It also confirms what the adapter assumed and the
fixtures in `crates/mayfly-adapter-tart/tests/fixtures/tart-<version>/` pin: the `--version`
string, the `list`/`get` JSON shapes, `Memory` in MiB and `Disk` in whole decimal GB rounded down (TART-01), exit 2
with "does not exist", the hypervisor-limit wording of `tart run`, `tart set --memory` before a
run, and that `tart run` under the shim keeps its VM when the daemon is killed.
DP-07: `tests/real_tart.rs` also runs VP-17 (the world records `mfb-contract` as owned and
`Ready` with its fingerprint). The `ImageStore` contract (IC-01..IC-18) on real Tart needs a
registry holding an image and mayfly's launchers: HW-01X pushes the one and builds the others, for
the gated world beside `tests/tart/images.rs`, or reports the contract `not_run`. HW-01 confirms
what ADR 0087 assumes, on Tart 2.41.1 (TART-01's note): `tart pull <repo>@sha256:…` and the OCI listing's `Name` for
it (`<repo>@<digest>` for an entry, `<repo>:<digest>` for a link); the cache layout (`cache/OCIs/<repo>/<digest>/` with `config.json`, `nvram.bin`, `disk.img`, the
entry named by the served manifest's hash, and the link from a requested digest to it: absolute or
relative, and whether `tart list`/`tart delete` know the linked entry by its digest); that `tart clone <repo>@<digest>` does not reach the
registry once cached and leaves the base's files' change times alone; `tart exec` in a booted base
and the launcher's `install-runner`, on a macOS image and on an arm64 Linux image (for example a
Cirrus Ubuntu image with the Tart guest agent); and, for service mode, whether Tart runs VMs under a
launchd daemon of a dedicated user without a GUI session.
IMG-01: whether `tart exec` leaks descriptors above 2 into the guest's process: one that stays open in
the runner would keep the exec from ending until the job ends. The launcher names those it was given
in the runner's log (`launcher: inherited descriptors: […]`, in `diagnostics`); the check launches
a runner, wants no such line on Linux and macOS, and wants the exec to end while the runner runs. The
config's bytes arrive unchanged through `tart exec -i`. What `tart exec` says and how it exits while
a guest boots and its agent is not up, on Linux and macOS: mayfly assumes exit 1 with "Guest Agent" in
the text and has never recorded it. The report holds the real text and code. And by hand, once there
is a formula with the launchers in it: `brew install`, then a start of `mayflyd`. Homebrew may rewrite or
sign programs it installs, and a launcher that is not byte for byte the shipped one is refused.
TART-01: everything above on Tart 2.41.1, capturing the fixtures of
`tests/fixtures/tart-2.41.1/` (derived from the source until then), and in particular: `tart
--version` prints `2.41.1`; `get --format json` prints `MACAddress`, `Memory` in MiB and `Disk`
in whole decimal GB rounded down, `null` when the read fails (for one, a running VM's ASIF
disk); `list --format json`
prints `Disk` the same way and lists local VMs, then OCI entries, each sorted by name; `tart
run` prints "The number of VMs exceeds the system limit (other running VMs: …)" and exits 1 at
the hypervisor's limit; `tart exec -i` works with stdout and stderr redirected to files and
passes the guest's exit code; `tart clone` onto an existing name exits 64 without
`--overwrite`; `tart stop` and `tart delete` exit 2 with "does not exist" for a missing VM, and
`tart get <name> --format json` exits 2 with exactly `the specified VM "<name>" does not exist`
(the one answer DP-10 reads as absence; the check runs the adapter's own argv), `stop`
exits 2 "is not running" for a stopped one, `delete` exits 1 "is running" for a running one; the
run lock is still a POSIX write lock on `vms/<vm>/config.json` held by the `tart run` process;
`tart set --random-serial` (arm64 builds only) gives a macOS clone a new `ecid` in its `config.json`, the guest
boots, keeps its MAC and runs its runner; `tart pull` writes the served manifest's bytes to
`manifest.json`, refuses disk v1 and a manifest out of order, links a requested digest with an
absolute symlink, and `tart delete` of that link also removes the entry it named; `tart clone`
and `tart get` change the VM directory's access time only, never its files' change times; with
`TART_NO_AUTO_PRUNE` set, neither `clone` nor `pull` deletes a cache entry; `TART_HOME` gains
`cache/content/` on a pull or a delete.
E2E-02 (owner, 2026-12-22): `RUNNER_STATUS_EVERY` stays 10 s, so a finished job may hold its VM and
slot up to 10 s longer; measure what one `tart exec <vm> <launcher> status` costs on the Mac (its
duration, and the host's and guest's CPU, with two VMs running a job) at shorter periods, for
example 5, 2 and 1 s. The owner decides the period after that report.

#### GH-00 (owner) Live remainder of the scale-set spec, folded into HW-02
Cites: `doc/github-scaleset.md` §12 (the HW-02 remainder GH-00R leaves), dm §9.1, ADRs 0045,
0048, 0069. Reworked by the owner's decision of 2026-11-11: no broad live capture. Only the items
GH-00R leaves without server-observed evidence are recorded, during HW-02's session on its
disposable App and organisation, not in a session of their own. Agents build a redacting capture
mode for HW-02's gated live contract suite (GH-01, over GH-03's client): it records only the
exchanges a remainder item names, writes synthetic names for the organisation, repository, scale
set, runners and hosts, and never writes a token, JIT config, key or credential-bearing URL; a
test over fake-github plants each and finds none in the recorded fixture. (owner) runs it in
HW-02's session.
Item 6, whether `X-ScaleSetMaxCapacity` caps `totalAssignedJobs`, keeps `capacity_policy`'s
default `exact` (ADR 0069) until it is server-observed here; neither a client's assumption nor
GitHub's documentation changes that default. (GH-00R: public evidence shows the cap at 0, so
`exact` stays and `demand` is experimental; the remainder is spec §12's items, the capacity
beyond 0 among them as item 3, and item 8 asks whether a `JobAssigned` carries enough to classify
a job, ADR 0090.)
Accept: each remainder item the session answers is committed as a redacted fixture under
`tests/fixtures/github-scaleset/`, and its spec entry is raised to server-observed, citing that
fixture (a refuted assumption changes the model first, rule 7); the minimal GitHub App permission
list, verified, is committed for ADR 0045; an item the session could not settle stays on the
remainder list with the reason. Pending owner item.

#### HW-02 (owner) Live GitHub scale set
Depends on IMG-01: a live job needs the product launcher in an image.
Disposable repository and GitHub App with the permissions of ADR 0045's list (verified here, with the reason for each); gated live test of GH-03/GH-04;
(owner) creates the App and secrets. GH-00's remainder is recorded in the same session, with its
capture mode. GH-00S adds (spec §12 items 11 and 12): when the job-started hook runs relative to a
job container's setup, that a failing hook fails the job with no step run, and what a fork PR's
author sees (the annotation, the job page, the Checks tab) from a second account; that a Linux
runner in a scale set whose jobs ask for macOS labels receives its jobs; the refusal sink's
latency from assignment to failure; and that the pinned `maxCapacity` stops new assignments while
a sink is up, with a backlog behind it.
CP-17 adds one assumption to check: a JIT config whose runner GitHub removed, or answers 404 for, before
the guest registered, starts no runner afterwards. mayfly deletes the VM on that answer.
Until CP-11 lands, no pool here allows a public repository and one pool runs on the host at a time
(a refused job still gets a VM, and a surplus listening runner keeps its slot). The fork checks
(spec §12 items 8 and 11) use a fork of a private repository, with the disposable organisation set
to allow such forks and to run workflows from their pull requests, `check_fork_pr_setting` off (its
default) and read access for the second account; what only a public repository can show waits for
CP-11. The rest of this card does not.

#### HW-03 (owner) Canary and cutover
New scale set and `runs-on` label beside Tartelet; compare queue time, failures, cleanup, disk;
(owner) moves workflows and retires Tartelet.
Depends on CP-11: this is the first host with real workflows, where a pool may allow a public
repository and several pools may share the host. The cutover does not wait for IMG-03 (owner,
2026-12-22): until it lands, a pool sets `cancel_refused_runs = true` before it lists a public
repository, and the App has "Actions: Write" (`doc/security.md`).
Order (owner, 2026-12-22): the watched canary may start before CP-06; the cutover may not. Until
its breaker exists, an image whose runner crashes at launch is started again without limit (GH-12).
CP-12 was also required before the cutover, and is built.
Depends on CP-21: the operator must see why a job waits. Depends on CP-20: a report lost
to a failed save must not leave the host unused. Depends on CP-17: a launch or a
verification whose outcome is never learned must not hold its slot, and the job it was to serve, for good.
Depends on CP-23, CP-26 and CP-27: a busy or briefly
full host must neither block a healthy image nor lose a new one. Depended on CP-16 too (the owner agreed,
2026-12-23) and on CP-19, both built: a host under memory pressure is given no VM, and a restarted
mayfly follows its new reports.
Open (CP-11): count on the canary the extra VMs started because a short job's `JobStarted` came late
(its attempt still holds a slot for GH-12's grace beside them).
