//! A Linux guest, read from `/sys`, `/proc` and `/etc/passwd`.

use std::fs;

use crate::guest::Guest;
use crate::parse::{self, Account};
use crate::{Failure, exit};

/// The name of this operating system in a claim.
pub const OS: &str = "linux";

/// The runner packages' name of this operating system.
pub const RUNNER_OS: &str = "linux";

/// Where the kernel lists this process's open descriptors.
pub const DESCRIPTORS: &str = "/proc/self/fd";

/// `PATH` for a runner whose exec has none.
pub const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// `LANG` for a runner whose exec has none.
pub const LANG: &str = "C.UTF-8";

/// The MAC of the guest's network card: of the interfaces backed by a device (which leaves out
/// the loopback, bridges and containers' links) the one with the lowest index, the card Tart gave
/// the VM. Pinned by
/// `tests/contract/questions.rs::should_name_the_lowest_device_s_mac_when_the_guest_has_other_links`.
///
/// # Errors
/// [`exit::INTERNAL`] when there is no such interface or it has no MAC.
pub fn mac(guest: &Guest) -> Result<String, Failure> {
    let links = fs::read_dir(guest.at("sys/class/net"))
        .map_err(|e| Failure::io("the network interfaces", &e))?;
    links
        .flatten()
        .map(|link| link.path())
        .filter(|link| link.join("device").exists())
        .filter_map(|link| {
            let index = fs::read_to_string(link.join("ifindex")).ok()?;
            Some((index.trim().parse::<u32>().ok()?, link))
        })
        .min()
        .and_then(|(_, link)| parse::mac(&fs::read_to_string(link.join("address")).ok()?))
        .ok_or_else(|| Failure::new(exit::INTERNAL, "this guest has no network card with a MAC"))
}

/// Milliseconds since the guest booted.
///
/// # Errors
/// [`exit::INTERNAL`] when `/proc/uptime` does not say.
pub fn uptime_ms(guest: &Guest) -> Result<u64, Failure> {
    let text =
        fs::read_to_string(guest.at("proc/uptime")).map_err(|e| Failure::io("/proc/uptime", &e))?;
    parse::proc_uptime_ms(&text)
        .ok_or_else(|| Failure::new(exit::INTERNAL, "/proc/uptime names no uptime"))
}

/// The account of `uid` in `/etc/passwd`, if it is listed there.
#[must_use]
pub fn account(guest: &Guest, uid: u32) -> Option<Account> {
    parse::account(&fs::read_to_string(guest.at("etc/passwd")).ok()?, uid)
}
