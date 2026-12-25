//! `mayfly-composition` (shared plane): config, wiring, runtime, supervision tree, startup
//! sequence and roles.
//!
//! - [`config`]: the configuration schema and its validation (plan §11).
//! - [`manifest`]: mayfly's image manifest, its validation and its checks against the
//!   deployment (OPS-02, ADR 0091).
//! - [`state_dir`]: the state-dir lock, the store's owner lease on SQLite (plan §13).
//! - [`daemon`]: `mayflyd --role all`, both planes wired over the in-process link, the
//!   start-up sequence of plan §10 and the P24 stop (RT-02, ADR 0091); and `--role control`, the
//!   same control plane over the link socket.
//! - [`data_role`]: `mayflyd --role data`, the data plane alone (LNK-01, ADR 0094).
//! - [`link_socket`]: the socket the two roles meet on, and who may use it.
//! - [`supervise`]: the supervision tree's root cancellation, signals and the store's
//!   after-commit notifier.
//! - [`clocks`], [`identity`], [`details`]: the production clocks and randomness, the host's
//!   persisted identity, and what a directive needs from the configuration.
//! - [`github`]: the daemon's GitHub client, its scale-set directory and the reaper's desk
//!   (RT-07).
//! - [`guest_launchers`]: the launchers mayfly ships for its guests, checked at start (ADR 0097).
//! - [`paths`]: the platform's standard places when the configuration names none.
//! - [`operator`]: the operator socket, its wire format, server and client, and `doctor`
//!   (RT-03).
//! - [`sizing`]: the host's sizing in effect and each value's source (RT-06).
//! - [`vm_shim`]: the per-VM shim's entry (ADR 0037).
//! - [`exit_code`]: the daemon's distinct exit codes (ADR 0031).
//! - [`logging`]: the daemon's JSON-lines subscriber and its secret scrub (RT-04, fnd §5).
//! - [`metrics`]: the metric families, their exposition and the loopback endpoint (RT-04,
//!   ADR 0092).

mod attention;
pub mod clocks;
pub mod config;
mod consume;
pub mod daemon;
pub mod data_role;
pub mod details;
pub mod exit_code;
mod former_bases;
pub mod github;
pub mod guest_launchers;
pub mod identity;
pub mod image_init;
pub mod link_socket;
pub mod listings;
pub mod logging;
pub mod manifest;
pub mod metrics;
mod observe;
pub mod operator;
pub mod paths;
pub mod service;
pub mod sizing;
pub mod state_dir;
pub mod supervise;
mod tart_folders;
pub mod trust;
pub mod trusted_file;
pub mod vm_shim;
