# 0092. The metrics endpoint: opt-in, loopback only, pulled

Date: 2026-12-21

## Status

Accepted (owner, 2026-12-21). The owner's decisions of that day: the listener is opt-in
(`[metrics] listen`), loopback only and shown in `status`, and `mayfly doctor` notes "metrics
off" when it is not configured; the default log level is INFO; logs go to stderr only (OPS-01
rotates them or documents the lack); a taken port keeps refusing the start (exit 73, see
Consequences); fnd §5.5 is amended to count from journal rows where a projection holds them
(decision 5); plan §12 gains the per-pool labels and the assigned-jobs gap (Consequences); the
families without a producer get their cards (decision 7).

## Context

Plan §12 and dm §8 name mayfly's metrics. OD17's recommendation put them on "loopback HTTP
(scrapable), not the CLI socket"; the owner's decision on OD17 (2026-11-09, ADR 0031) was the
internal watchdog plus launchd `KeepAlive`. ADR 0031 assumed a loopback endpoint (decision 2's
heartbeat) but did not decide its terms, so how the metrics are served is decided here (accepted by the owner, 2026-12-21). Plan §11's `mayfly
metrics` CLI command is superseded by it. RT-04 builds the endpoint. Four
questions are open:

- **A new network listener.** Philosophy §6.1 counts a network listener as a new moving part
  that needs an ADR; §8's decision test asks that a widened default be opt-in, documented and
  visible in `status`. The daemon listens on nothing but its `0600` Unix socket today.
- **Exposure.** The endpoint has no authentication: anyone who can connect reads every pool's
  name, the host's mode and the GitHub request counts. Plan §13 keeps every other interface
  to this user or root.
- **Where the values come from.** Plan §12 lists counters (`mayfly_vms_vanished_total`,
  `mayfly_directives_total`) and fnd §5.5 bumps business counters after commit through a
  telemetry port, so a replay never counts twice. Most families have no producer yet.
- **A local page as a client.** A browser on the host can be steered to a loopback port by a
  web page whose name rebinds to `127.0.0.1` (DNS rebinding); the request then carries the
  attacker's host name.

## Decision

1. **Opt-in.** `[metrics] listen = "<address>:<port>"` serves the endpoint; without the key
   nothing listens. The bound address is shown in `mayfly status` (`metrics`, absent when none)
   so a listener is never invisible, and `mayfly doctor`'s `metrics` check names it or notes
   "metrics off" (an `ok` verdict: off is the default; owner, 2026-12-21; pinned by
   `crates/mayfly-composition/src/operator/doctor.rs::tests::should_note_metrics_off_when_no_endpoint_is_served`).
2. **Loopback only.** The configuration refuses an address that is not loopback (`127.0.0.0/8`
   or `::1`) with exit 78, naming this ADR; a scraper elsewhere goes through the operator's own
   local agent or proxy, which carries the authentication and TLS the endpoint does not. A port
   that cannot be bound refuses the start (exit 73, like the operator socket), before the
   journal, the host id or the operator socket exist. `[::]` and `[::ffff:127.0.0.1]` are
   refused: only `::1` is IPv6 loopback.
3. **Pulled, never pushed.** Prometheus' text format, `GET /metrics` only, one request per
   connection, closed after the answer. Every part of the exchange is bounded: at most 4
   connections at once (a fifth is closed unanswered; the refusals are logged at most once a
   minute, with their count), an 8 KiB request head within 5 s (a silent client gets 400 and
   frees its slot; a longer head gets 431), the scrape within 5 s (else 503) and the answer
   within 10 s. Nothing is sent anywhere (ADR 0036). No HTTP server crate: the route is a few
   dozen lines over Tokio's `TcpListener`, which the daemon already has.
4. **A loopback `Host` only.** The request must carry exactly one `Host` header naming
   `localhost`, a `127.0.0.0/8` literal or `[::1]`, with an optional port; another name gets
   421 and a missing or repeated one 400, so a rebinding page reads nothing.
5. **Read at scrape time, at most once per 5 s.** A scrape reads the host run, the projections
   (attempts, hosts, pools, scale sets, pending effects; each row decoded into only the fields a
   family uses), the GitHub client's request counters and the listeners' last polls. One scrape
   runs at a time; clients that ask while it runs, or within 5 s of it, get its answer. A counter that derives from the journal (`mayfly_vms_vanished_total`) counts the
   rows that record it, so a replay or a rebuild never counts twice and a restart keeps it:
   fnd §5.5 as amended (owner, 2026-12-21): a business counter is counted from rows the journal
   holds where a projection holds them, otherwise bumped after commit, never in `evolve` or a
   projection. The attempts view never prunes a closed attempt's row, which this counter relies
   on (pinned by
   `crates/mayfly-control/tests/store/projections.rs::should_keep_a_closed_attempt_row_and_its_desync_when_the_stream_closes`).
   `mayfly_github_requests_total` counts this process's requests (since start), as a
   Prometheus counter does.
6. **Bounded labels.** A label value comes from a closed set in code (a phase, a reason, a
   mode, an operation, a status class, an age bucket) or names a pool; never an id, a host, a
   VM name, an error text or upstream data (fnd §5.4). A pool label is the configured pool's
   name, except on the families counted from attempt rows (`mayfly_attempt_state`,
   `mayfly_quarantined`, `mayfly_vms_vanished_total`): there it is the row's own pool, which may
   no longer be in the configuration (a pool removed since its attempts ran). It is still
   bounded: every such value is a pool some configuration named, validated as a `PoolName`
   when it was configured, and the set grows only when the operator adds a pool, never from
   upstream data.
7. **Families without a producer** are added by the task that adds the producer, each with its
   golden line (cards created 2026-12-21, owner): RT-04B the journal-derived
   `mayfly_directives_total`, `mayfly_job_result_total`, `mayfly_registrations` and
   `mayfly_provision_seconds`; RT-04C the host-reported `mayfly_capacity`,
   `mayfly_disk_free_bytes`, `mayfly_orphans` and `mayfly_reconcile_errors_total`; SEC-01
   `mayfly_secret_handles_outstanding`; OPS-05 `mayfly_heartbeat_timestamp_seconds` (ADR 0031).
8. **Logs** (owner, 2026-12-21): one JSON object per line on stderr only, no log file (a service
   manager keeps stderr; OPS-01 points it at ADR 0091 decision 5's place and rotates it with a
   `newsyslog.d` entry, or documents that it is not rotated); mayfly's own events at `[log]
   level`, default `info`, every other target at WARN or stricter.

## Consequences

- A daemon without `[metrics]` behaves as before; an older build refuses the section as an
  unknown key (ADR 0046), loudly, rather than serve nothing silently.
- A scrape still walks every row of the attempts view, closed attempts included, page by page:
  `mayfly_attempt_state` and `mayfly_vms_vanished_total` count rows, and no narrower count
  exists without a new projection or query port. Its cost grows with the attempts ever run.
  The cache and the single flight bound it to one walk per 5 s whatever the scrapers do, and
  the 5 s deadline answers 503 rather than hold a connection. If each walk takes more than 5 s,
  the endpoint answers only 503. Follow-up (RT-04, 2026-12-21):
  a count row, or a query over open attempts plus a tally of closed ones, would bound the
  scrape's cost; it is RT-04's recorded follow-up in `doc/tasks.md`.
- **A taken port stops the daemon (exit 73): the owner's decision, 2026-12-21.** Any local
  user can bind the loopback port first, by accident or on purpose, and keep `mayflyd` from
  starting. Under launchd `KeepAlive` that is a crash loop, and ADR 0031's crash-loop detection
  (OPS-05) can then start the host in safe mode: an unprivileged local user can stop the runner service.
  The operator recovers by freeing the port or changing `[metrics] listen`. The alternative
  considered and rejected was to start without metrics, raise an ERROR and show the endpoint as
  configured but unbound in `status`: a configured endpoint that is silently absent hides the
  daemon from the external dead-man alert OD17 recommends. A squatter can also serve spoofed
  metrics: the endpoint is not authenticated in either direction (the scraper cannot tell
  mayfly's answer from another process's), so `mayfly status` over the `0600` socket is the
  authority, and a metric is a signal to look, never proof. Recorded as a limitation in
  `doc/security.md`; the refusal is pinned by
  `tests/daemon.rs::should_refuse_to_start_and_write_nothing_when_the_metrics_port_is_taken`.
- `mayfly_github_assigned_jobs` and `mayfly_last_poll_age_seconds` carry `{pool}` (one scale
  set per pool), and RT-07's assigned-jobs gap is `mayfly_github_assigned_jobs_gap{pool}`;
  plan §12 is amended to match (owner, 2026-12-21). Any `{organisation}` label is settled by
  GH-07 (one scale set per pool per organisation).
- Pinned by `crates/mayfly-composition/tests/metrics.rs` (the golden catalogue and exposition,
  no id in any label, the server's answers and the `Host` check), the bounds and the cache
  by the tests in `crates/mayfly-composition/src/metrics.rs` (`tests::`
  `should_answer_400_and_free_the_slot_when_a_client_stays_silent_past_the_deadline`,
  `should_answer_431_when_the_head_outgrows_its_bound`,
  `should_free_the_slot_at_the_write_deadline_when_a_client_never_reads`,
  `should_close_a_connection_unanswered_when_every_slot_is_held`,
  `should_return_when_stopped_with_connections_open`,
  `should_answer_503_when_the_scrape_outlives_its_deadline`,
  `should_serve_one_scrape_to_every_client_when_they_ask_while_it_is_fresh`) and their values by
  `tests/metrics.rs::should_hold_the_bounds_adr_0092_documents_when_the_server_is_built`, `tests/config.rs` with the
  invalid fixtures `metrics_not_loopback.toml` and `metrics_listen_invalid.toml` and
  `should_refuse_the_metrics_address_when_it_is_unspecified_or_ipv4_mapped`, and
  `tests/daemon.rs::should_serve_metrics_on_loopback_and_show_them_in_status_when_configured`
  and `::should_refuse_to_start_and_write_nothing_when_the_metrics_port_is_taken`.

## Alternatives considered

- **On by default on a fixed loopback port.** Visible and convenient, but a listener the
  operator did not ask for, and a port clash would stop the daemon on hosts that never scrape.
- **Any address, or a non-loopback address with a flag.** An unauthenticated endpoint on a
  network interface widens plan §13's exposure; a local proxy does that job with the operator's
  own authentication.
- **Over the CLI socket** (plan §11's `mayfly metrics`). OD17's recommendation set it aside: a
  scraper cannot read a `0600` Unix socket of another user, and a wedged daemon must be
  visible to an external scraper.
- **No `Host` check.** Simpler, but a rebinding page in a local browser could read the pools'
  names and the host's mode.
- **Start without metrics when the port is taken.** Rejected by the owner, 2026-12-21; see
  Consequences.
- **Push (a Pushgateway, OTLP).** Sends data somewhere by mayfly's initiative; ADR 0036.
- **`hyper` or `axum`.** The production binary's largest dependency for one fixed route.
