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
- **Under launchd `KeepAlive` that is a crash loop**, and ADR 0031's crash-loop detection
  (OPS-05, planned) can then start the host in safe mode: an unprivileged local user can stop
  the runner service on a host with metrics configured.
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
