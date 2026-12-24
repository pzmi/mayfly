//! What differs between a Linux and a macOS guest: how a MAC, the uptime and an account are read,
//! and the defaults of a login there. Each side is a module of its own behind `#[cfg]`.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::{DESCRIPTORS, LANG, OS, PATH, RUNNER_OS, account, mac, uptime_ms};

#[cfg(not(target_os = "macos"))]
mod linux;
#[cfg(not(target_os = "macos"))]
pub use linux::{DESCRIPTORS, LANG, OS, PATH, RUNNER_OS, account, mac, uptime_ms};
