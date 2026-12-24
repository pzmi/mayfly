//! Reading what the host and the guest's operating system say, into values of a known alphabet.
//! Everything here is plain text in, value out, on every platform, so the parsers for macOS are
//! tested where no macOS is.

use crate::launch::CONFIG_LIMIT;

/// The most bytes of the launch nonce.
const NONCE_LIMIT: usize = 64;

/// `verify`'s nonce: exactly 32 lowercase hex digits. Pinned by
/// `tests::should_take_only_the_exact_nonce_when_verifying`.
#[must_use]
pub fn verify_nonce(line: &str) -> Option<&str> {
    (line.len() == 32 && line.bytes().all(is_lower_hex)).then_some(line)
}

/// Whether `byte` is a lowercase hex digit.
#[must_use]
pub fn is_lower_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

/// A launch's first line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hello<'a> {
    /// The launch's own nonce: letters, digits, `-` and `_`, echoed in the answer.
    pub nonce: &'a str,
    /// The MAC of the guest the config is for. Only compared, never echoed.
    pub mac: &'a str,
    /// How many bytes of config follow the answer.
    pub length: usize,
}

/// Reads `<nonce> <mac> <length>`, one space between; the length in plain decimal, from 1 to
/// [`CONFIG_LIMIT`]. The expected MAC is any printable word: one that is
/// no MAC is another guest's name, a `mismatch`, not a malformed hello. Pinned by
/// `tests::should_read_a_hello_only_when_it_is_three_plain_words`.
#[must_use]
pub fn hello(line: &str) -> Option<Hello<'_>> {
    let (nonce, rest) = line.split_once(' ')?;
    let (mac, length) = rest.split_once(' ')?;
    let digits = length.bytes().all(|b| b.is_ascii_digit()) && !length.starts_with('0');
    let length = digits.then(|| length.parse().ok())??;
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let good = (1..=NONCE_LIMIT).contains(&nonce.len())
        && nonce.bytes().all(plain)
        && !mac.is_empty()
        && mac.bytes().all(|b| b.is_ascii_graphic())
        && (1..=CONFIG_LIMIT).contains(&length);
    good.then_some(Hello { nonce, mac, length })
}

/// `text` as a MAC of six colon-separated octets, in lower case. Pinned by
/// `tests::should_lower_a_mac_when_it_has_six_octets`.
#[must_use]
pub fn mac(text: &str) -> Option<String> {
    let octets: Vec<&str> = text.trim().split(':').collect();
    let good = octets.len() == 6
        && octets
            .iter()
            .all(|o| o.len() == 2 && o.bytes().all(|b| b.is_ascii_hexdigit()));
    good.then(|| octets.join(":").to_ascii_lowercase())
}

/// The MAC in `ifconfig <interface>`'s output: its `ether` line. Pinned by
/// `tests::should_find_the_ether_line_when_ifconfig_answers`.
#[must_use]
pub fn ifconfig_mac(output: &str) -> Option<String> {
    output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("ether "))
        .find_map(mac)
}

/// Whether `text` is a version `X.Y.Z` of plain numbers. Pinned, with [`is_sha256`], by
/// `tests::should_take_only_exact_pins_when_an_install_is_asked_for`.
#[must_use]
pub fn is_version(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    let number =
        |part: &&str| (1..=9).contains(&part.len()) && part.bytes().all(|b: u8| b.is_ascii_digit());
    parts.len() == 3 && parts.iter().all(number)
}

/// Whether `text` is a SHA-256 in 64 lowercase hex digits.
#[must_use]
pub fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(is_lower_hex)
}

/// The milliseconds of `/proc/uptime`'s first number. Pinned by
/// `tests::should_read_milliseconds_when_proc_uptime_is_given`.
#[must_use]
pub fn proc_uptime_ms(text: &str) -> Option<u64> {
    let (seconds, fraction) = text.split_whitespace().next()?.split_once('.')?;
    let hundredths: u64 = (fraction.len() == 2).then(|| fraction.parse().ok())??;
    let seconds: u64 = seconds.parse().ok()?;
    seconds.checked_mul(1000)?.checked_add(hundredths * 10)
}

/// A user, as the password database names them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    /// The login name.
    pub name: String,
    /// The home directory.
    pub home: String,
    /// The login shell.
    pub shell: String,
}

/// The account of `uid` in `/etc/passwd`'s lines (7 fields) or those of macOS's `id -P`
/// (10 fields): both begin with the name, `*` and the uid, and end with the home and the shell.
/// Pinned by `tests::should_find_the_account_when_either_system_lists_it`.
#[must_use]
pub fn account(lines: &str, uid: u32) -> Option<Account> {
    let uid = uid.to_string();
    lines.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        match fields.as_slice() {
            [name, _, id, .., home, shell] if fields.len() >= 7 && *id == uid => Some(Account {
                name: (*name).to_owned(),
                home: (*home).to_owned(),
                shell: (*shell).to_owned(),
            }),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "0123456789abcdef0011223344556677";

    #[test]
    fn should_take_only_the_exact_nonce_when_verifying() {
        // given
        let upper = NONCE.to_uppercase();
        let padded = format!("{NONCE} ");

        // when
        let taken = [NONCE, &upper, &padded, &NONCE[1..], ""].map(verify_nonce);

        // then
        assert_eq!(taken, [Some(NONCE), None, None, None, None]);
    }

    #[test]
    fn should_read_a_hello_only_when_it_is_three_plain_words() {
        // given
        let long = format!("{} m 1", "n".repeat(65));
        let bad = [
            "",
            "n",
            "n m",
            " m 1",
            "n  1",
            "n m 1 x",
            "n\" m 1",
            "n m\u{1} 1",
            &long,
            "n m ",
            "n m 0",
            "n m 01",
            "n m +1",
            "n m -1",
            "n m 65537",
            "n m 99999999999999999999999",
        ];

        // when
        let good = [hello("a-Z_9 0A:00 1"), hello("a-Z_9 0A:00 65536")];

        // then
        assert_eq!(
            good,
            [1, CONFIG_LIMIT].map(|length| Some(Hello {
                nonce: "a-Z_9",
                mac: "0A:00",
                length
            }))
        );
        assert_eq!(bad.map(hello), [None; 16]);
    }

    #[test]
    fn should_take_only_exact_pins_when_an_install_is_asked_for() {
        // given
        let versions = [
            "2.330.0",
            "2.330",
            "2.330.0.1",
            "v2.330.0",
            "2..0",
            "2.330.0/../x",
            "",
        ];
        let sums = [
            "0a".repeat(32),
            "0A".repeat(32),
            "0a".repeat(31),
            "0g".repeat(32),
        ];

        // when
        let taken = (versions.map(is_version), sums.map(|sum| is_sha256(&sum)));

        // then
        assert_eq!(
            taken,
            (
                [true, false, false, false, false, false, false],
                [true, false, false, false]
            )
        );
    }

    #[test]
    fn should_lower_a_mac_when_it_has_six_octets() {
        // given
        let texts = [
            "7E:0b:14:52:9A:C1\n",
            "7e:0b:14:52:9a",
            "7e:0b:14:52:9a:c1:00",
            "7e:0b:14:52:9a:\"}",
        ];

        // when
        let macs = texts.map(mac);

        // then
        assert_eq!(
            macs,
            [Some("7e:0b:14:52:9a:c1".to_owned()), None, None, None]
        );
    }

    #[test]
    fn should_find_the_ether_line_when_ifconfig_answers() {
        // given
        let output = "en0: flags=8863<UP,BROADCAST> mtu 1500\n\toptions=6460<TSO4>\n\tether 7e:0b:14:52:9a:c1\n\tinet 192.168.64.5 netmask 0xffffff00\n";

        // when
        let found = [ifconfig_mac(output), ifconfig_mac("en0: flags=8863<UP>\n")];

        // then
        assert_eq!(found, [Some("7e:0b:14:52:9a:c1".to_owned()), None]);
    }

    #[test]
    fn should_read_milliseconds_when_proc_uptime_is_given() {
        // given
        let texts = ["350735.47 234388.90\n", "0.05 0.00\n", "12 1\n", "x.10", ""];

        // when
        let read = texts.map(proc_uptime_ms);

        // then
        assert_eq!(read, [Some(350_735_470), Some(50), None, None, None]);
    }

    #[test]
    fn should_find_the_account_when_either_system_lists_it() {
        // given
        let linux = "root:x:0:0:root:/root:/bin/bash\nadmin:x:1000:1000::/home/admin:/bin/sh\n";
        let macos = "admin:********:501:20::0:0:Managed:/Users/admin:/bin/zsh\n";
        let named = |name: &str, home: &str, shell: &str| {
            Some(Account {
                name: name.to_owned(),
                home: home.to_owned(),
                shell: shell.to_owned(),
            })
        };

        // when
        let found = [account(linux, 1000), account(macos, 501), account(linux, 7)];

        // then
        assert_eq!(
            found,
            [
                named("admin", "/home/admin", "/bin/sh"),
                named("admin", "/Users/admin", "/bin/zsh"),
                None
            ]
        );
    }
}
