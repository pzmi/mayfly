//! Command-line surface of `cargo xtask` (foundation.md section 9), as far as the foundation
//! tasks have built it; later tasks add their commands here and to the catalog together.

use std::path::PathBuf;

use clap::{ArgGroup, Parser, Subcommand};

/// Repository automation: gate, architecture checker and tool management.
#[derive(Debug, Parser)]
#[command(name = "xtask", version)]
pub struct Cli {
    /// The command to run.
    #[command(subcommand)]
    pub command: Command,
}

/// Every command of the surface. Names are the kebab-case variant names.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Apply formatting.
    Fmt,
    /// Formatter check, architecture policy, Clippy and fast tests. Not equivalent to `check`.
    Quick,
    /// Crate and module policy plus negative fixtures.
    Architecture {
        /// Check only the workspace with this root manifest (no fixtures); its root holds
        /// `architecture.toml` and `Cargo.lock`.
        #[arg(long, value_name = "PATH")]
        manifest_path: Option<PathBuf>,
    },
    /// The ordinary test levels: unit, integration and doctests.
    Test {
        /// Run only this stage (a `test` stage id such as `browser`), not the others.
        #[arg(long, value_name = "STAGE")]
        only: Option<String>,
        /// The dedicated `TART_HOME` the `real-tart` stage runs the VmProvider contract in
        /// (macOS, hardware lane, HW-01); required by `--only real-tart`, refused otherwise.
        #[arg(long, value_name = "DIR")]
        real_tart_home: Option<PathBuf>,
    },
    /// Show what `release-blockers.toml` says still blocks a release, as warnings (OPS-03).
    ReleaseBlockers,
    /// Set the workspace's version everywhere it is written, or change nothing (OPS-03).
    SetVersion {
        /// The new version, `x.y.z`, greater than the current one.
        version: String,
    },
    /// Whether a pushed tag may be released: it is `v<workspace version>`, the repository's
    /// owner pushed it, its commit is on `main` and that commit's CI on `main` succeeded.
    ReleaseVerify {
        /// The pushed tag's name.
        #[arg(long)]
        tag: String,
        /// The tagged commit, 40 hex digits.
        #[arg(long)]
        sha: String,
        /// `owner/name` of the repository.
        #[arg(long)]
        repository: String,
        /// Who pushed the tag.
        #[arg(long)]
        actor: String,
        /// Who owns the repository.
        #[arg(long)]
        owner: String,
    },
    /// Build the release binaries of this host's target, package them with the licences and an
    /// SBOM, then extract the archive and run what came out.
    ReleaseCheck {
        /// The target to release, which must be this host's.
        #[arg(long, value_name = "TARGET")]
        target: String,
        /// Where the archive and its SBOM are written.
        #[arg(long, value_name = "DIR", default_value = "target/release-dist")]
        out: PathBuf,
    },
    /// The CycloneDX SBOM of one target's binaries.
    Sbom {
        /// The target whose linked packages are listed.
        #[arg(long, value_name = "TARGET")]
        target: String,
        /// The file to write.
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
    },
    /// Check the files of a release and write `SHA256SUMS` and the Homebrew formula.
    ReleaseAssemble {
        /// The directory holding one directory per target, each with that target's archive and
        /// SBOM, and nothing else.
        #[arg(long, value_name = "DIR")]
        from: PathBuf,
        /// The new or empty directory the release's files are written to.
        #[arg(long, value_name = "DIR")]
        dir: PathBuf,
        /// A dry run whose macOS build did not run: Linux only, no formula.
        #[arg(long)]
        without_macos: bool,
    },
    /// Line coverage of the in-process suites against `coverage-floor.toml`, then the
    /// changed-line gate.
    Coverage {
        /// The revision the changed-line gate diffs against (default: the merge base with
        /// `origin/main`, or the last commit when `HEAD` is that base on a clean tree).
        #[arg(long, value_name = "REV")]
        changed_since: Option<String>,
        /// Only run the instrumented tests of these packages, and fail when they leave a file in the
        /// tree: a test that starts an instrumented program without `LLVM_PROFILE_FILE`. Name the
        /// packages whose programs the tests start too; it says which are missing. For the Tart
        /// adapter: `mayfly-adapter-tart mayfly-cli mayfly-fake-tart mayfly-launcher`. It judges no
        /// floor.
        #[arg(long, value_name = "PACKAGE", num_args = 1.., conflicts_with = "changed_since")]
        leftovers: Vec<String>,
    },
    /// Dependency policy, secret scan and action pins.
    Security,
    /// The full blocking PR-quality gate.
    Check {
        /// Run only these stages (catalog ids such as `clippy`), in the gate's order and
        /// through the same stage code as the full run. Repeat or separate with commas. An
        /// unknown name exits 2 and lists the stage names.
        #[arg(long, value_name = "STAGE", action = clap::ArgAction::Append, value_delimiter = ',')]
        only: Vec<String>,
        /// The head a push to `main` replaced, for `changed-lines` to compare with (CI). Ignored when
        /// it is empty, all zeros or no commit below `HEAD`.
        #[arg(long, value_name = "SHA")]
        pushed_from: Option<String>,
    },
    /// Print the check catalog as JSON.
    ListChecks,
    /// Report every pinned tool a `check` stage needs: found, missing or at the wrong version,
    /// with its install hint. Exits 1 when any is missing or wrong.
    Doctor {
        /// Print the report as a JSON array instead of one line per tool.
        #[arg(long)]
        json: bool,
        /// Also report every other pinned tool (Java and Apalache, which only `formal-verify`
        /// needs).
        #[arg(long)]
        all: bool,
    },
    /// Typecheck every Quint model in `formal/`.
    FormalTypecheck,
    /// Run the Quint tests of every registered model.
    FormalTest,
    /// Apalache bounded verification and a long multi-seed simulation of every registered
    /// model (the weekly lane; not part of `check`).
    FormalVerify {
        /// Verify only this model of `MODELS` (`lifecycle` or `lifecycle.qnt`): each job of
        /// `formal.yml` runs one. An unknown name exits 2 and lists the models.
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// Verify the model only under this step relation, as the jobs of a model whose
        /// relations do not fit one job together do. An unknown one exits 2 and lists them.
        #[arg(long, value_name = "RELATION", requires = "model")]
        step: Option<String>,
        /// Run only the invariants of the model that are verified apart from the rest
        /// (`APART`), as their own job does.
        #[arg(long, requires = "model")]
        apart: bool,
    },
    /// Generate seeded model-based traces with `quint run --mbt` and replay them, with the
    /// committed regression traces, through the conformance drivers (verification.md section
    /// 6.2). The `conformance-replay` stage of `check` is this with the gate's budget; a failed
    /// run prints the command that repeats it.
    Conformance {
        /// Only this driven model (`lifecycle` or `lifecycle.qnt`). An unknown name exits 2.
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// The seed (decimal or 0x hex, as printed by an earlier run); a fresh one by default.
        #[arg(long, value_name = "SEED")]
        seed: Option<String>,
        /// Traces per step relation.
        #[arg(long, value_name = "K", default_value_t = crate::conformance::GATE_TRACES, value_parser = clap::value_parser!(u32).range(1..))]
        traces: u32,
        /// Steps per trace.
        #[arg(long, value_name = "N", default_value_t = crate::conformance::GATE_STEPS, value_parser = clap::value_parser!(u32).range(1..))]
        steps: u32,
    },
    /// The real-Tart checks, run by the owner from a terminal on a Mac with Tart 2.41.1 (HW-01X,
    /// doc/hw01.md), in parts. Without one it lists them and starts nothing. A throwaway TART_HOME,
    /// images pinned by digest, one redacted JSON report. Runs on macOS only.
    Hw01 {
        /// The parts to run, in any order.
        #[arg(value_name = "PART")]
        parts: Vec<crate::hw01::parts::Part>,
        /// Every part but `service`.
        #[arg(long)]
        all: bool,
        /// The part `macos` too (an image of tens of gigabytes).
        #[arg(long)]
        macos: bool,
        /// The part `service` too.
        #[arg(long, requires = "service_user")]
        service_mode: bool,
        /// The part `service`, and a VM in it as this existing, dedicated user (never created or
        /// deleted).
        #[arg(long, value_name = "USER")]
        service_user: Option<String>,
        /// Start without asking.
        #[arg(long)]
        yes: bool,
        /// Leave the pulled images for the next run; `--cleanup` removes them.
        #[arg(long)]
        keep_downloads: bool,
        /// The report, to which each run adds its parts (default: target/hw01-report.json).
        #[arg(long, value_name = "FILE")]
        report: Option<PathBuf>,
        /// Only clean up the last run, after a crash, a second Ctrl-C or `--keep-downloads`, or the
        /// run in RUN_DIR: deletes exactly what its record names, then its folder.
        #[arg(long, value_name = "RUN_DIR", num_args = 0..=1, conflicts_with_all = ["parts", "all", "macos", "service_mode", "service_user", "yes", "keep_downloads", "report"])]
        cleanup: Option<Option<PathBuf>>,
    },
    /// Install pinned dev tools.
    InstallTools {
        /// Tools to install; all when empty.
        tools: Vec<String>,
    },
    /// Build the in-guest launchers this host can build and write them, with their list, where a
    /// `mayflyd` of the same target directory looks for them.
    GuestLaunchers {
        /// Another folder, for `mayflyd --guest-launchers`.
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
    },
    /// Say whether the in-guest launcher is another one since it changed (the `guest-launcher`
    /// stage asks).
    LauncherRevision {
        /// Which it is.
        #[command(subcommand)]
        action: RevisionAction,
    },
    /// Architecture decision records: allocate a new one, or check and fix the index.
    Adr {
        /// What to do.
        #[command(subcommand)]
        action: AdrAction,
    },
    /// Cherry-pick commits onto a clean, current `main`, run `check`, push only when green.
    #[command(group(ArgGroup::new("target").required(true).args(["push", "no_push"])))]
    Land {
        /// Commits to land, in order; `a..b` lands a range.
        #[arg(required = true, value_name = "REF")]
        refs: Vec<String>,
        /// Push the landed branch to this remote and branch (the checkout must be on BRANCH).
        #[arg(long, num_args = 2, value_names = ["REMOTE", "BRANCH"])]
        push: Option<Vec<String>>,
        /// Also set this remote branch to the landed commit. Repeatable.
        #[arg(
            long,
            value_name = "BRANCH",
            requires = "push",
            conflicts_with = "no_push"
        )]
        also: Vec<String>,
        /// Land on the local `main` only (its base is `origin/main`).
        #[arg(long)]
        no_push: bool,
        /// Write the output of `cargo xtask check` to this file instead of the terminal.
        #[arg(long, value_name = "PATH")]
        log: Option<PathBuf>,
    },
}

/// `cargo xtask launcher-revision` actions.
#[derive(Debug, Subcommand)]
pub enum RevisionAction {
    /// Another launcher: every base with the old one becomes stale.
    New,
    /// The same launcher to a guest: bases stay as they are.
    Keep {
        /// Why no base needs it.
        reason: String,
    },
}

/// `cargo xtask adr` actions.
#[derive(Debug, Subcommand)]
pub enum AdrAction {
    /// Create `doc/adr/NNNN-<slug>.md` from the template and insert its index row.
    New {
        /// The decision's title.
        title: String,
        /// Use this number (reserved by an orchestrator) instead of the next free one.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u16).range(1..=9999))]
        number: Option<u16>,
        /// The record's date, YYYY-MM-DD (default: today, UTC).
        #[arg(long, value_name = "DATE")]
        date: Option<String>,
        /// The status section's text.
        #[arg(long, value_name = "TEXT", default_value = "Proposed")]
        status: String,
    },
    /// Check that the index rows match the ADR files; `--fix` rewrites them.
    Index {
        /// Rewrite the rows: sorted, one per file, titles and statuses from the files.
        #[arg(long)]
        fix: bool,
    },
}

impl Command {
    /// The subcommand name, which is also the catalog id (tests).
    #[cfg(test)]
    pub fn id(&self) -> &'static str {
        match self {
            Self::Fmt => "fmt",
            Self::Quick => "quick",
            Self::Architecture { .. } => "architecture",
            Self::Test { .. } => "test",
            Self::Security => "security",
            Self::Check { .. } => "check",
            Self::Coverage { .. } => "coverage",
            Self::ListChecks => "list-checks",
            Self::Doctor { .. } => "doctor",
            Self::FormalTypecheck => "formal-typecheck",
            Self::FormalTest => "formal-test",
            Self::FormalVerify { .. } => "formal-verify",
            Self::Conformance { .. } => "conformance",
            Self::Hw01 { .. } => "hw01",
            Self::InstallTools { .. } => "install-tools",
            Self::GuestLaunchers { .. } => "guest-launchers",
            Self::LauncherRevision { .. } => "launcher-revision",
            Self::Adr { .. } => "adr",
            Self::Land { .. } => "land",
            Self::ReleaseVerify { .. } => "release-verify",
            Self::ReleaseBlockers => "release-blockers",
            Self::SetVersion { .. } => "set-version",
            Self::ReleaseCheck { .. } => "release-check",
            Self::Sbom { .. } => "sbom",
            Self::ReleaseAssemble { .. } => "release-assemble",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn should_match_clap_names_when_ids_are_derived() {
        // given
        let parsed = Cli::try_parse_from(["xtask", "list-checks"]).unwrap();

        // when
        let id = parsed.command.id();

        // then
        assert_eq!(id, "list-checks");
    }

    #[test]
    fn should_require_an_explicit_target_when_land_is_parsed() {
        // given
        let parse = |args: &[&str]| {
            Cli::try_parse_from(["xtask", "land"].iter().chain(args)).map(|c| c.command)
        };

        // when
        let none = parse(&["abc"]);
        let both = parse(&["abc", "--no-push", "--push", "origin", "main"]);
        let also_alone = parse(&["abc", "--no-push", "--also", "lane"]);
        let one_value = parse(&["abc", "--push", "origin"]);
        let full = parse(&[
            "a", "b", "--push", "origin", "main", "--also", "x", "--also", "y",
        ]);

        // then
        assert!(none.is_err() && both.is_err() && also_alone.is_err() && one_value.is_err());
        assert!(matches!(
            full.unwrap(),
            Command::Land { refs, push: Some(push), also, no_push: false, log: None }
                if refs == ["a", "b"] && push == ["origin", "main"] && also == ["x", "y"]
        ));
    }

    #[test]
    fn should_parse_adr_actions_when_new_and_index_are_given() {
        // given
        let new = [
            "xtask",
            "adr",
            "new",
            "A title",
            "--number",
            "81",
            "--date",
            "2026-10-14",
        ];
        let fix = ["xtask", "adr", "index", "--fix"];

        // when
        let (new, fix) = (
            Cli::try_parse_from(new).unwrap(),
            Cli::try_parse_from(fix).unwrap(),
        );

        // then
        assert!(matches!(
            new.command,
            Command::Adr { action: AdrAction::New { ref title, number: Some(81), date: Some(ref d), ref status } }
                if title == "A title" && d == "2026-10-14" && status == "Proposed"
        ));
        assert!(matches!(
            fix.command,
            Command::Adr {
                action: AdrAction::Index { fix: true }
            }
        ));
        assert!(Cli::try_parse_from(["xtask", "adr", "new", "T", "--number", "0"]).is_err());
    }

    #[test]
    fn should_take_one_model_when_formal_verify_is_given_a_model() {
        // given
        let one = ["xtask", "formal-verify", "--model", "lifecycle"];
        let all = ["xtask", "formal-verify"];
        let [step, orphan] = [
            vec![
                "xtask",
                "formal-verify",
                "--model",
                "pace",
                "--step",
                "rowStep",
            ],
            vec!["xtask", "formal-verify", "--step", "rowStep"],
        ];

        // when
        let parsed = [one.as_slice(), all.as_slice(), step.as_slice()]
            .map(|args| Cli::try_parse_from(args).unwrap().command);

        // then
        assert!(matches!(
            &parsed[0],
            Command::FormalVerify { model: Some(m), step: None, .. } if m == "lifecycle"
        ));
        assert!(matches!(
            &parsed[1],
            Command::FormalVerify {
                model: None,
                step: None,
                ..
            }
        ));
        assert!(matches!(
            &parsed[2],
            Command::FormalVerify { model: Some(m), step: Some(s), .. } if m == "pace" && s == "rowStep"
        ));
        assert!(Cli::try_parse_from(orphan).is_err(), "a step needs a model");
    }

    #[test]
    fn should_need_a_user_when_the_hw01_service_check_is_asked_for() {
        // given
        let parse = |args: &[&str]| Cli::try_parse_from(["xtask", "hw01"].iter().chain(args));

        // when
        let alone = parse(&["--service-mode"]);
        let both = parse(&["--service-mode", "--service-user", "runner", "--macos"]);

        // then
        assert!(alone.is_err());
        assert!(matches!(
            both.unwrap().command,
            Command::Hw01 { macos: true, service_mode: true, service_user: Some(ref u), report: None, cleanup: None, .. } if u == "runner"
        ));
    }

    #[test]
    fn should_take_parts_or_a_cleanup_when_hw01_is_parsed() {
        // given
        use crate::hw01::parts::Part;
        let parse = |args: &[&str]| Cli::try_parse_from(["xtask", "hw01"].iter().chain(args));

        // when
        let parts = parse(&["homes", "host", "--keep-downloads"]);
        let last = parse(&["--cleanup"]);
        let named = parse(&["--cleanup", "/tmp/x"]);

        // then
        assert!(parse(&["other"]).is_err());
        assert!(parse(&["host", "--cleanup"]).is_err());
        assert!(parse(&["--cleanup", "/tmp/x", "--macos"]).is_err());
        assert!(matches!(
            parts.unwrap().command,
            Command::Hw01 { parts, keep_downloads: true, .. } if parts == [Part::Homes, Part::Host]
        ));
        assert!(matches!(
            last.unwrap().command,
            Command::Hw01 {
                cleanup: Some(None),
                ..
            }
        ));
        assert!(matches!(
            named.unwrap().command,
            Command::Hw01 { cleanup: Some(Some(dir)), .. } if dir.as_os_str() == "/tmp/x"
        ));
    }

    #[test]
    fn should_have_valid_definition_when_clap_asserts_it() {
        // given
        let command = Cli::command();

        // when
        let name = command.get_name().to_owned();

        // then
        command.debug_assert();
        assert_eq!(name, "xtask");
    }
}
