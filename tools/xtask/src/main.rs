//! Repository automation entry point, invoked as `cargo xtask`.
//!
//! Ported from site-preview (<https://github.com/pzmi/site-preview>, same owner, MIT OR
//! Apache-2.0; mayfly D3) and cut to the foundation: the gate (`quick`, `check`), the
//! architecture checker, the pinned-tool doctor, ADRs, `land` and the supply-chain stages.
//! The formal toolchain (FND-06) is in `formal`, `apalache` and `formal_verify`. Later tasks
//! register their own stages (fuzz, mutation; conformance is in `conformance`, VER-01; the release
//! steps, outside `check`, are in `release`, OPS-03); a stage that does not exist yet is absent from the
//! catalog, never a skipped row.

mod action_pins;
mod adr;
mod adr_files;
mod apalache;
mod architecture;
mod awkward;
mod catalog;
mod check;
mod child;
mod cli;
mod conformance;
mod coverage;
mod formal;
mod formal_verify;
mod guest_launcher;
mod hw01;
mod land;
mod launcher_revision;
mod process;
mod quick;
mod release;
mod repo;
mod security;
mod test;
mod tools;

use std::process::{Command as Proc, ExitCode};

use clap::Parser;
use cli::{AdrAction, Cli, Command, RevisionAction};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cwd = std::env::current_dir().unwrap_or_default();
    let vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os().collect();
    if let Err(err) = repo::preflight(
        &repo::root(),
        &cwd,
        vars.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())),
    ) {
        eprintln!("xtask: {err}");
        return ExitCode::from(2);
    }
    let code = match &cli.command {
        Command::Quick => quick::run(),
        Command::Test {
            only,
            real_tart_home,
        } => test::run(only.as_deref(), real_tart_home.as_deref()),
        Command::Check { only, pushed_from } => check::run(only, pushed_from.as_deref()),
        Command::Coverage { leftovers, .. } if !leftovers.is_empty() => {
            coverage::leftovers(leftovers)
        }
        Command::Coverage { changed_since, .. } => coverage::command(changed_since.as_deref()),
        Command::Security => security::run(),
        Command::Fmt => run_fmt(),
        Command::Architecture { manifest_path } => architecture::run(manifest_path.as_deref()),
        Command::ListChecks => {
            print!("{}", catalog::to_json(&catalog::all_rows()));
            0
        }
        Command::Doctor { json, all } => tools::doctor(*json, *all),
        Command::FormalTypecheck => formal::run_stage("formal-typecheck"),
        Command::FormalTest => formal::run_stage("formal-test"),
        Command::FormalVerify { model, step, apart } => {
            formal_verify::run(model.as_deref(), step.as_deref(), *apart)
        }
        Command::Conformance {
            model,
            seed,
            traces,
            steps,
        } => conformance::run(model.as_deref(), seed.as_deref(), *traces, *steps),
        Command::Hw01 {
            parts,
            all,
            macos,
            service_mode: _,
            service_user,
            yes,
            keep_downloads,
            report,
            cleanup,
        } => hw01::run(&hw01::Options {
            parts: parts.clone(),
            all: *all,
            macos: *macos,
            service_user: service_user.clone(),
            yes: *yes,
            keep_downloads: *keep_downloads,
            report: report.clone(),
            cleanup: cleanup.clone(),
        }),
        Command::InstallTools { tools } => tools::install(tools),
        Command::ReleaseVerify {
            tag,
            sha,
            repository,
            actor,
            owner,
        } => release::report(
            "release-verify",
            release::verify(&release::VerifyRequest {
                tag,
                sha,
                repository,
                actor,
                owner,
            }),
        ),
        Command::ReleaseBlockers => release::report("release-blockers", release::show_blockers()),
        Command::SetVersion { version } => {
            release::report("set-version", release::set_version(version))
        }
        Command::ReleaseCheck { target, out } => {
            release::report("release-check", release::check(target, out))
        }
        Command::Sbom { target, out } => release::report("sbom", release::sbom(target, out)),
        Command::ReleaseAssemble {
            from,
            dir,
            without_macos,
        } => release::report(
            "release-assemble",
            release::assemble(from, dir, *without_macos),
        ),
        Command::GuestLaunchers { out } => {
            release::report("guest-launchers", guest_launcher::install(out.as_deref()))
        }
        Command::LauncherRevision { action } => launcher_revision::run(
            &repo::root(),
            match action {
                RevisionAction::New => launcher_revision::Said::New,
                RevisionAction::Keep { reason } => launcher_revision::Said::Keep(reason),
            },
        ),
        Command::Adr { action } => match action {
            AdrAction::New {
                title,
                number,
                date,
                status,
            } => adr::run_new(&adr::NewAdr {
                title,
                number: *number,
                date: date.as_deref(),
                status,
            }),
            AdrAction::Index { fix } => adr::run_index(*fix),
        },
        Command::Land {
            refs,
            push,
            also,
            no_push: _,
            log,
        } => {
            let target = match push.as_deref() {
                Some([remote, branch]) => land::Target::Push {
                    remote: remote.clone(),
                    branch: branch.clone(),
                    also: also.clone(),
                },
                _ => land::Target::NoPush,
            };
            land::run(refs, &target, log.clone())
        }
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// `cargo fmt --all`.
fn run_fmt() -> i32 {
    match Proc::new("cargo").args(["fmt", "--all"]).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!("xtask: cannot run cargo fmt: {err}");
            1
        }
    }
}
