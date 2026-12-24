//! `release-verify`: whether the tag being built may be released. It refuses unless the tag is
//! `v<workspace version>`, the repository's owner pushed it, the version is not published yet,
//! no release blocker is listed, the tagged commit is on `main` and that commit's CI on `main`
//! succeeded.
//!
//! It guards against a mistaken tag, not against someone who may push tags: the workflow that
//! calls it is read from the tagged commit, so a tag ruleset and a protected `release`
//! environment are what stop that (doc/runbook.md).

use std::path::Path;
use std::process::Command;

use serde::Deserialize;

use super::{blockers, version};
use crate::repo;

/// The workflow whose run on `main` is the commit's required check (doc/required-checks.md).
const CI: &str = ".github/workflows/ci.yml";

/// What the tag push says about itself.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// The pushed tag's name.
    pub tag: &'a str,
    /// The tagged commit.
    pub sha: &'a str,
    /// `owner/name` of the repository.
    pub repository: &'a str,
    /// Who pushed the tag.
    pub actor: &'a str,
    /// Who owns the repository.
    pub owner: &'a str,
}

/// Every word that reaches `git` or a URL has a known shape first.
fn check_shapes(request: &Request<'_>) -> Result<(), String> {
    let sha = request.sha;
    if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{sha:?} is not a 40-digit commit id"));
    }
    let word = |w: &str| {
        !w.is_empty()
            && !w.starts_with(['.', '-'])
            && w.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    match request.repository.split_once('/') {
        Some((owner, name)) if word(owner) && word(name) => Ok(()),
        _ => Err(format!(
            "{:?} is not an owner/name repository",
            request.repository
        )),
    }
}

/// The tag is exactly `v<version>`: what the binaries print and the archives are named after.
fn check_tag(tag: &str, version: &str) -> Result<(), String> {
    if tag.strip_prefix('v') == Some(version) {
        Ok(())
    } else {
        Err(format!(
            "tag {tag:?} is not v{version}, the workspace version in Cargo.toml"
        ))
    }
}

fn check_actor(actor: &str, owner: &str) -> Result<(), String> {
    if !owner.is_empty() && actor.eq_ignore_ascii_case(owner) {
        Ok(())
    } else {
        Err(format!(
            "tag pushed by {actor:?}: only the repository's owner releases"
        ))
    }
}

#[derive(Debug, Deserialize)]
struct Runs {
    workflow_runs: Vec<Run>,
}

#[derive(Debug, Deserialize)]
struct Run {
    path: String,
    event: String,
    head_branch: Option<String>,
    head_sha: String,
    head_repository: Option<Repository>,
    status: String,
    conclusion: Option<String>,
    run_number: u64,
    run_attempt: u64,
}

#[derive(Debug, Deserialize)]
struct Repository {
    full_name: String,
}

/// Judges the API's list of CI runs: the newest run of `ci.yml` that `main` itself started for
/// the commit (a push, or a run by hand) must have succeeded. A pull request's run is not
/// counted, whatever its branch is called, and neither is a fork's.
fn judge_ci(json: &str, sha: &str, repository: &str) -> Result<(), String> {
    let runs: Runs =
        serde_json::from_str(json).map_err(|e| format!("cannot read the list of CI runs: {e}"))?;
    let newest = runs
        .workflow_runs
        .iter()
        .filter(|r| {
            r.path == CI
                && matches!(r.event.as_str(), "push" | "workflow_dispatch")
                && r.head_branch.as_deref() == Some("main")
                && r.head_sha == sha
                && r.head_repository
                    .as_ref()
                    .is_some_and(|h| h.full_name.eq_ignore_ascii_case(repository))
        })
        .max_by_key(|r| (r.run_number, r.run_attempt));
    match newest {
        None => Err(format!(
            "no CI run on main for {sha}: its required checks have not passed"
        )),
        Some(run) if run.status == "completed" && run.conclusion.as_deref() == Some("success") => {
            Ok(())
        }
        Some(run) => Err(format!(
            "the newest CI run on main for {sha} is {} ({}), not a success",
            run.status,
            run.conclusion.as_deref().unwrap_or("no conclusion")
        )),
    }
}

/// `HEAD` is the tagged commit, and `origin/main` contains it. Needs the full history.
fn check_on_main(root: &Path, sha: &str) -> Result<(), String> {
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .map_err(|e| format!("cannot run git: {e}"))
    };
    let head = git(&["rev-parse", "HEAD"])?;
    if !head.status.success() || String::from_utf8_lossy(&head.stdout).trim() != sha {
        return Err(format!("the checkout is not at the tagged commit {sha}"));
    }
    if git(&["merge-base", "--is-ancestor", sha, "origin/main"])?
        .status
        .success()
    {
        Ok(())
    } else {
        Err(format!("commit {sha} is not on origin/main"))
    }
}

/// One `gh api` call (preinstalled on the runner, reading `GH_TOKEN`).
fn gh(arguments: &[&str]) -> Result<String, String> {
    let out = Command::new("gh")
        .arg("api")
        .args(arguments)
        .output()
        .map_err(|e| format!("cannot run gh: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "gh api {arguments:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The list of `ci.yml` runs for the commit.
fn ci_runs(request: &Request<'_>) -> Result<String, String> {
    gh(&[&format!(
        "repos/{}/actions/workflows/ci.yml/runs?head_sha={}&per_page=100",
        request.repository, request.sha
    )])
}

/// Every release of the repository that this token sees.
fn releases(request: &Request<'_>) -> Result<String, String> {
    gh(&[
        "--paginate",
        &format!("repos/{}/releases?per_page=100", request.repository),
    ])
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
}

/// Judges the API's pages of releases: the tag's version must not be published already. A draft
/// is `release.yml`'s to replace.
fn judge_releases(json: &str, tag: &str) -> Result<(), String> {
    // `gh api --paginate` writes one array per page, one after the other.
    for page in serde_json::Deserializer::from_str(json).into_iter::<Vec<Release>>() {
        let page = page.map_err(|e| format!("cannot read the list of releases: {e}"))?;
        if page.iter().any(|r| r.tag_name == tag && !r.draft) {
            return Err(format!(
                "{tag} is published already: release a new version (cargo xtask set-version)"
            ));
        }
    }
    Ok(())
}

/// What GitHub says about the repository.
struct Api<R, P> {
    runs: R,
    releases: P,
}

/// The checks in order, cheapest first.
fn verify_at(
    root: &Path,
    version: &str,
    request: &Request<'_>,
    api: Api<
        impl FnOnce(&Request<'_>) -> Result<String, String>,
        impl FnOnce(&Request<'_>) -> Result<String, String>,
    >,
) -> Result<(), String> {
    check_shapes(request)?;
    check_tag(request.tag, version)?;
    check_actor(request.actor, request.owner)?;
    blockers::check(root)?;
    check_on_main(root, request.sha)?;
    judge_releases(&(api.releases)(request)?, request.tag)?;
    judge_ci(&(api.runs)(request)?, request.sha, request.repository)
}

/// `cargo xtask release-verify`.
pub fn verify(request: &Request<'_>) -> Result<(), String> {
    let api = Api {
        runs: ci_runs,
        releases,
    };
    verify_at(&repo::root(), &version()?, request, api)?;
    println!("release-verify: {} may be released", request.tag);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789012345678901234567890123456789";

    fn run(event: &str, branch: &str, conclusion: &str, number: u64) -> String {
        format!(
            r#"{{"path":"{CI}","event":"{event}","head_branch":"{branch}","head_sha":"{SHA}",
            "head_repository":{{"full_name":"o/r"}},"status":"completed",
            "conclusion":"{conclusion}","run_number":{number},"run_attempt":1}}"#
        )
    }

    fn list(runs: &[String]) -> String {
        format!(r#"{{"workflow_runs":[{}]}}"#, runs.join(","))
    }

    #[test]
    fn should_accept_the_tag_only_when_it_is_v_and_the_workspace_version() {
        // given
        let version = "0.1.0";

        // when
        let verdicts: Vec<_> = ["v0.1.0", "0.1.0", "v0.1.1", "v0.1.0-rc1", "vv0.1.0"]
            .iter()
            .map(|tag| check_tag(tag, version).is_ok())
            .collect();

        // then
        assert_eq!(verdicts, [true, false, false, false, false]);
    }

    #[test]
    fn should_refuse_the_release_when_another_account_pushed_the_tag() {
        // given
        let owner = "owner";

        // when
        let other = check_actor("someone", owner);
        let same = check_actor("Owner", owner);
        let unknown = check_actor("", "");

        // then
        assert!(other.is_err() && unknown.is_err());
        assert_eq!(same, Ok(()));
    }

    #[test]
    fn should_refuse_a_word_when_it_has_no_commit_or_repository_shape() {
        // given
        let good = Request {
            tag: "v1",
            sha: SHA,
            repository: "o/r",
            actor: "o",
            owner: "o",
        };
        let bad = [
            Request {
                sha: "main",
                ..good
            },
            Request {
                repository: "o/r?x=1",
                ..good
            },
            Request {
                repository: "../r",
                ..good
            },
            Request {
                repository: "o",
                ..good
            },
        ];

        // when
        let verdicts: Vec<_> = bad.iter().map(|r| check_shapes(r).is_err()).collect();

        // then
        assert_eq!(check_shapes(&good), Ok(()));
        assert_eq!(verdicts, [true; 4]);
    }

    #[test]
    fn should_accept_the_commit_when_its_newest_ci_run_on_main_succeeded() {
        // given
        let json = list(&[
            run("push", "main", "failure", 1),
            run("workflow_dispatch", "main", "success", 2),
        ]);

        // when
        let verdict = judge_ci(&json, SHA, "o/r");

        // then
        assert_eq!(verdict, Ok(()));
    }

    #[test]
    fn should_refuse_the_commit_when_its_newest_ci_run_on_main_did_not_succeed() {
        // given
        let failed_later = list(&[
            run("push", "main", "success", 1),
            run("workflow_dispatch", "main", "failure", 2),
        ]);
        let running = failed_later.replace(
            r#""status":"completed",
            "conclusion":"failure""#,
            r#""status":"in_progress",
            "conclusion":null"#,
        );
        let cancelled = list(&[run("push", "main", "cancelled", 1)]);

        // when
        let verdicts =
            [&failed_later, &running, &cancelled].map(|json| judge_ci(json, SHA, "o/r").is_err());

        // then
        assert_ne!(running, failed_later);
        assert_eq!(verdicts, [true; 3]);
    }

    #[test]
    fn should_not_count_a_ci_run_when_main_did_not_start_it_for_the_commit() {
        // given
        let good = run("push", "main", "success", 1);
        let others = [
            run("pull_request", "main", "success", 1),
            run("push", "lane", "success", 1),
            good.replace("o/r", "fork/r"),
            good.replace(SHA, "ffffffffffffffffffffffffffffffffffffffff"),
            good.replace(CI, ".github/workflows/other.yml"),
        ];

        // when
        let verdicts: Vec<_> = others
            .iter()
            .map(|r| judge_ci(&list(std::slice::from_ref(r)), SHA, "o/r").is_err())
            .collect();

        // then
        assert_eq!(judge_ci(&list(&[good]), SHA, "o/r"), Ok(()));
        assert_eq!(verdicts, [true; 5]);
        assert!(judge_ci(&list(&[]), SHA, "o/r").is_err());
        assert!(judge_ci("not json", SHA, "o/r").is_err());
    }

    /// A repository with `origin/main` at its first commit and `HEAD` one commit ahead.
    fn history() -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let main = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/main", &main]);
        git(&["commit", "-q", "--allow-empty", "-m", "two"]);
        let ahead = git(&["rev-parse", "HEAD"]);
        (dir, main, ahead)
    }

    #[test]
    fn should_refuse_the_commit_when_it_is_not_on_main_or_not_checked_out() {
        // given
        let (dir, on_main, ahead) = history();

        // when
        let off_main = check_on_main(dir.path(), &ahead);
        let not_head = check_on_main(dir.path(), &on_main);

        // then
        assert!(off_main.is_err_and(|e| e.contains("not on origin/main")));
        assert!(not_head.is_err_and(|e| e.contains("not at the tagged commit")));
    }

    type Answer = Box<dyn FnOnce(&Request<'_>) -> Result<String, String>>;

    /// GitHub answering with these releases and CI runs.
    fn api(releases: &str, runs: String) -> Api<Answer, Answer> {
        Api {
            runs: Box::new(move |_| Ok(runs)),
            releases: Box::new({
                let releases = releases.to_owned();
                move |_| Ok(releases)
            }),
        }
    }

    #[test]
    fn should_refuse_the_tag_when_its_version_is_published_already() {
        // given: two pages, the tag published on the second; a draft of it alone
        let published = r#"[{"tag_name":"v0.9.0","draft":false}]
            [{"tag_name":"v1.0.0","draft":false}]"#;
        let drafted = r#"[{"tag_name":"v1.0.0","draft":true}]"#;

        // when
        let verdicts = [published, drafted, "[]", "not json"].map(|r| judge_releases(r, "v1.0.0"));

        // then
        assert!(
            verdicts[0]
                .as_ref()
                .is_err_and(|e| e.contains("published already"))
        );
        assert_eq!(verdicts[1], Ok(()));
        assert_eq!(verdicts[2], Ok(()));
        assert!(verdicts[3].is_err());
    }

    #[test]
    fn should_refuse_the_release_when_a_blocker_is_listed() {
        // given
        let (dir, sha, _) = history();
        std::fs::write(
            dir.path().join(blockers::LIST),
            "blocker = [{ card = \"A-1\", reason = \"not built\" }]\n",
        )
        .expect("write");
        let request = Request {
            tag: "v0.1.0",
            sha: &sha,
            repository: "o/r",
            actor: "o",
            owner: "o",
        };

        // when
        let listed = verify_at(dir.path(), "0.1.0", &request, api("[]", String::new()));
        std::fs::remove_file(dir.path().join(blockers::LIST)).expect("remove");
        let missing = verify_at(dir.path(), "0.1.0", &request, api("[]", String::new()));

        // then
        assert!(listed.is_err_and(|e| e.contains("A-1: not built")));
        assert!(missing.is_err_and(|e| e.contains("cannot read the release blockers")));
    }

    #[test]
    fn should_release_only_when_every_check_holds() {
        // given
        let (dir, _, sha) = history();
        std::fs::write(dir.path().join(blockers::LIST), "blocker = []\n").expect("write");
        let head = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["update-ref", "refs/remotes/origin/main", &sha])
            .status()
            .expect("git runs");
        let request = Request {
            tag: "v1.0.0",
            sha: &sha,
            repository: "o/r",
            actor: "o",
            owner: "o",
        };
        let green = list(&[run("push", "main", "success", 1).replace(SHA, &sha)]);

        // when
        let released = verify_at(dir.path(), "1.0.0", &request, api("[]", green.clone()));
        let no_checks = verify_at(dir.path(), "1.0.0", &request, api("[]", list(&[])));
        let wrong_tag = verify_at(dir.path(), "1.0.1", &request, api("[]", green.clone()));

        let published = verify_at(
            dir.path(),
            "1.0.0",
            &request,
            api(r#"[{"tag_name":"v1.0.0","draft":false}]"#, green.clone()),
        );

        let someone = Request {
            actor: "x",
            ..request
        };
        let stranger = verify_at(dir.path(), "1.0.0", &someone, api("[]", green.clone()));
        let moved = Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["update-ref", "refs/remotes/origin/main", "HEAD~1"])
            .status()
            .expect("git runs");
        let off_main = verify_at(dir.path(), "1.0.0", &request, api("[]", green.clone()));

        // then
        assert!(head.success() && moved.success());
        assert_eq!(released, Ok(()));
        assert!(no_checks.is_err() && wrong_tag.is_err());
        assert!(stranger.is_err() && off_main.is_err());
        assert!(published.is_err_and(|e| e.contains("published already")));
    }
}
