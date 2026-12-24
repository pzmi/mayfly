//! The Homebrew formula of a release (ADR 0044): rendered from the archives' checksums and
//! published with them, for the owner to commit to the tap.

use super::{LINUX, MACOS, REPOSITORY_URL, archive_name};

const TEMPLATE: &str = include_str!("mayfly.rb.in");

/// The formula for `version`, with the SHA-256 of the macOS and the Linux archive.
pub fn formula(version: &str, macos_sha256: &str, linux_sha256: &str) -> String {
    let url = |target| {
        format!(
            "{REPOSITORY_URL}/releases/download/v{version}/{}.tar.gz",
            archive_name(version, target)
        )
    };
    TEMPLATE
        .replace("@REPOSITORY@", REPOSITORY_URL)
        .replace("@MACOS_URL@", &url(MACOS))
        .replace("@MACOS_SHA256@", macos_sha256)
        .replace("@LINUX_URL@", &url(LINUX))
        .replace("@LINUX_SHA256@", linux_sha256)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_name_each_archive_and_its_checksum_when_the_formula_is_rendered() {
        // given
        let (mac, linux) = ("a".repeat(64), "b".repeat(64));

        // when
        let formula = formula("1.2.3", &mac, &linux);

        // then
        for wanted in [
            "releases/download/v1.2.3/mayfly-1.2.3-aarch64-apple-darwin.tar.gz",
            "releases/download/v1.2.3/mayfly-1.2.3-x86_64-unknown-linux-gnu.tar.gz",
            mac.as_str(),
            linux.as_str(),
        ] {
            assert!(formula.contains(wanted), "{wanted}");
        }
        assert!(!formula.contains('@'), "every placeholder is filled");
        // Homebrew reads the version from the URL, and its audit refuses it written again
        assert!(!formula.contains("\n  version "));
    }

    /// The keg's `libexec`, not a name in it: `mayflyd` looks for `libexec/mayfly/guest` beside its
    /// own `bin`.
    #[test]
    fn should_install_the_guest_launchers_beside_the_programs_when_the_formula_is_rendered() {
        // given
        let digest = "a".repeat(64);

        // when
        let formula = formula("1.2.3", &digest, &digest);

        // then
        assert!(crate::guest_launcher::FOLDER.starts_with("libexec/mayfly/"));
        assert!(formula.contains("\n    libexec.install \"libexec/mayfly\"\n"));
    }

    #[test]
    fn should_give_the_service_caveats_and_no_service_block_when_the_formula_is_rendered() {
        // given
        let digest = "a".repeat(64);

        // when
        let formula = formula("1.2.3", &digest, &digest);

        // then
        assert!(
            !formula.contains("service do"),
            "mayfly service install owns the job"
        );
        for wanted in [
            "mayfly service uninstall",
            "brew uninstall mayfly",
            "brew upgrade mayfly",
            "launchctl kickstart -k gui/$(id -u)/io.github.pzmi.mayfly",
            "mayfly --config <config> service install --replace",
            "~/Library/LaunchAgents/io.github.pzmi.mayfly.plist",
            "`mayfly uninstall --purge`",
            "is not built yet",
            "cancel_refused_runs = true",
        ] {
            assert!(formula.contains(wanted), "{wanted}");
        }
    }
}
