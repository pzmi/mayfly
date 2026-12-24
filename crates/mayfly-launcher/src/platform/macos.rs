//! A macOS guest, read from `ifconfig`, `id` and the monotonic clock.

use rustix::time::{ClockId, clock_gettime};

use crate::child;
use crate::guest::Guest;
use crate::parse::{self, Account};
use crate::{Failure, exit};

/// The name of this operating system in a claim.
pub const OS: &str = "macos";

/// The runner packages' name of this operating system.
pub const RUNNER_OS: &str = "osx";

/// Where the kernel lists this process's open descriptors.
pub const DESCRIPTORS: &str = "/dev/fd";

/// `PATH` for a runner whose exec has none, Homebrew's directories on Apple silicon first.
pub const PATH: &str =
    "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// `LANG` for a runner whose exec has none.
pub const LANG: &str = "en_US.UTF-8";

/// The MAC of `en0`, the card Tart gives the VM.
///
/// # Errors
/// [`exit::INTERNAL`] when `ifconfig` does not say.
pub fn mac(guest: &Guest) -> Result<String, Failure> {
    let output = child::output(&guest.at("sbin/ifconfig"), &["en0"])
        .map_err(|e| Failure::io("ifconfig en0", &e))?;
    parse::ifconfig_mac(&output)
        .ok_or_else(|| Failure::new(exit::INTERNAL, "ifconfig names no MAC for en0"))
}

/// Milliseconds since the guest booted: macOS's monotonic clock counts from there.
///
/// # Errors
/// [`exit::INTERNAL`] when the clock reads negative.
pub fn uptime_ms(_guest: &Guest) -> Result<u64, Failure> {
    let now = clock_gettime(ClockId::Monotonic);
    let whole = u64::try_from(now.tv_sec).ok();
    let part = u64::try_from(now.tv_nsec).ok();
    whole
        .zip(part)
        .map(|(s, ns)| s.saturating_mul(1000).saturating_add(ns / 1_000_000))
        .ok_or_else(|| Failure::new(exit::INTERNAL, "the clock reads before the boot"))
}

/// This process's own account, as `id -P` prints it (macOS keeps its users out of `/etc/passwd`).
#[must_use]
pub fn account(guest: &Guest, uid: u32) -> Option<Account> {
    parse::account(&child::output(&guest.at("usr/bin/id"), &["-P"]).ok()?, uid)
}
