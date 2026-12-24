//! What `release.yml` promises, read from the file: what starts it, what each job may do, and
//! that no push to a branch and no pull request reaches a macOS runner.

use yaml_rust2::{Yaml, YamlLoader};

use crate::repo;

fn load(path: &std::path::Path) -> Yaml {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    YamlLoader::load_from_str(&text)
        .expect("a workflow parses")
        .remove(0)
}

fn workflow() -> Yaml {
    load(&repo::root().join(".github/workflows/release.yml"))
}

fn keys(map: &Yaml) -> Vec<String> {
    map.as_hash()
        .into_iter()
        .flatten()
        .filter_map(|(k, _)| k.as_str().map(str::to_owned))
        .collect()
}

/// A scalar or a list of scalars.
fn words(value: &Yaml) -> Vec<String> {
    match value {
        Yaml::String(s) => vec![s.clone()],
        Yaml::Array(all) => all
            .iter()
            .filter_map(Yaml::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn jobs(workflow: &Yaml) -> Vec<(String, Yaml)> {
    workflow["jobs"]
        .as_hash()
        .expect("jobs")
        .iter()
        .map(|(k, v)| (k.as_str().expect("job id").to_owned(), v.clone()))
        .collect()
}

fn steps(job: &Yaml) -> Vec<Yaml> {
    job["steps"].as_vec().cloned().unwrap_or_default()
}

fn runs(job: &Yaml) -> String {
    steps(job)
        .iter()
        .filter_map(|s| s["run"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn uses(job: &Yaml) -> Vec<String> {
    steps(job)
        .iter()
        .filter_map(|s| s["uses"].as_str())
        .map(|u| u.split_once('@').map_or(u, |(name, _)| name).to_owned())
        .collect()
}

/// The jobs that hold a permission to write, and what they hold.
fn writers(workflow: &Yaml) -> Vec<(String, Vec<String>)> {
    jobs(workflow)
        .into_iter()
        .filter_map(|(id, job)| {
            let writes: Vec<String> = keys(&job["permissions"])
                .into_iter()
                .filter(|k| job["permissions"][k.as_str()].as_str() == Some("write"))
                .collect();
            (!writes.is_empty()).then_some((id, writes))
        })
        .collect()
}

#[test]
fn should_start_only_on_a_version_tag_or_by_hand_when_the_release_triggers_are_read() {
    // given
    let workflow = workflow();

    // when
    let on = &workflow["on"];

    // then
    assert_eq!(keys(on), ["push", "workflow_dispatch"]);
    assert_eq!(
        keys(&on["push"]),
        ["tags"],
        "no branch push starts a release"
    );
    assert_eq!(words(&on["push"]["tags"]), ["v*"]);
}

#[test]
fn should_start_no_macos_runner_when_a_branch_push_or_pull_request_starts_a_workflow() {
    // given
    let dir = repo::root().join(".github/workflows");
    let files: Vec<_> = std::fs::read_dir(dir)
        .expect("workflows")
        .map(|e| e.expect("entry").path())
        .collect();

    // when
    let mut found = Vec::new();
    for file in &files {
        let workflow = load(file);
        let on = &workflow["on"];
        let ordinary = keys(on).iter().any(|k| {
            k == "pull_request"
                || k == "pull_request_target"
                || (k == "push" && on["push"]["tags"].is_badvalue())
        }) || words(on).iter().any(|w| w == "push" || w == "pull_request");
        for (id, job) in jobs(&workflow) {
            let macos = format!("{:?}{:?}", job["runs-on"], job["strategy"]).contains("macos");
            let switched = job["if"].as_str() == Some("${{ vars.MAYFLY_MACOS_CI == 'on' }}");
            if ordinary && macos && !switched {
                found.push(format!("{}: {id}", file.display()));
            }
        }
    }

    // then
    assert!(!files.is_empty());
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn should_grant_write_only_to_the_attest_and_publish_jobs_when_permissions_are_read() {
    // given
    let workflow = workflow();

    // when
    let writers = writers(&workflow);

    // then
    assert_eq!(keys(&workflow["permissions"]), ["contents"]);
    assert_eq!(workflow["permissions"]["contents"].as_str(), Some("read"));
    assert_eq!(
        writers,
        [
            (
                "attest".to_owned(),
                vec!["id-token".to_owned(), "attestations".to_owned()]
            ),
            ("publish".to_owned(), vec!["contents".to_owned()]),
        ]
    );
}

#[test]
fn should_build_nothing_when_a_job_can_attest_or_publish() {
    // given
    let workflow = workflow();

    // when
    let privileged: Vec<_> = jobs(&workflow)
        .into_iter()
        .filter(|(id, _)| writers(&workflow).iter().any(|(w, _)| w == id))
        .collect();

    // then: only GitHub's own download and attest actions, and no toolchain
    assert_eq!(privileged.len(), 2);
    for (id, job) in privileged {
        for action in uses(&job) {
            assert!(
                [
                    "actions/download-artifact",
                    "actions/attest-build-provenance"
                ]
                .contains(&action.as_str()),
                "{id}: {action}"
            );
        }
        let run = runs(&job);
        for tool in ["cargo", "rustc", "rustup", "npm", "curl"] {
            assert!(!run.contains(tool), "{id} runs {tool}");
        }
        assert_eq!(job["environment"].as_str(), Some("release"), "{id}");
    }
}

#[test]
fn should_attest_and_publish_only_when_a_version_tag_was_pushed() {
    // given
    let workflow = workflow();

    // when
    let guards = ["attest", "publish"].map(|id| {
        workflow["jobs"][id]["if"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    });

    // then
    for guard in guards {
        assert_eq!(
            guard,
            "${{ github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') }}"
        );
    }
    assert_eq!(
        words(&workflow["jobs"]["attest"]["needs"]),
        ["assemble", "linux", "macos"]
    );
    assert_eq!(
        words(&workflow["jobs"]["publish"]["needs"]),
        ["assemble", "attest", "linux", "macos"]
    );
    assert!(runs(&workflow["jobs"]["publish"]).contains("--draft --verify-tag"));
}

#[test]
fn should_build_nothing_before_the_tag_is_verified_when_the_jobs_are_ordered() {
    // given
    let workflow = workflow();

    // when
    let needs: Vec<_> = ["linux", "macos", "assemble"]
        .map(|id| words(&workflow["jobs"][id]["needs"]))
        .into_iter()
        .collect();
    let verify = runs(&workflow["jobs"]["verify"]);

    // then
    assert_eq!(needs[0], ["verify"]);
    assert_eq!(needs[1], ["verify"]);
    assert_eq!(needs[2], ["verify", "linux", "macos"]);
    assert!(
        verify.contains("cargo xtask release-verify --tag \"$TAG\""),
        "{verify}"
    );
    for (id, job) in jobs(&workflow) {
        assert!(job["continue-on-error"].is_badvalue(), "{id}");
        assert!(
            steps(&job)
                .iter()
                .all(|s| s["continue-on-error"].is_badvalue()),
            "{id}"
        );
    }
}

#[test]
fn should_keep_every_expression_out_of_a_script_when_the_release_is_read() {
    // given: a tag or branch name is someone's text, so it reaches a script through `env` only
    let workflow = workflow();

    // when
    let found: Vec<_> = jobs(&workflow)
        .into_iter()
        .filter(|(_, job)| runs(job).contains("${{"))
        .map(|(id, _)| id)
        .collect();

    // then
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn should_restore_no_cache_when_a_release_is_built() {
    // given
    let workflow = workflow();

    // when
    let actions: Vec<_> = jobs(&workflow)
        .iter()
        .flat_map(|(_, job)| uses(job))
        .collect();

    // then
    for action in actions {
        assert!(
            !action.contains("cache") && !action.starts_with("./"),
            "{action}"
        );
    }
}

#[test]
fn should_upload_the_macos_archive_before_its_tests_run_when_the_job_is_read() {
    // given
    let workflow = workflow();

    // when
    let steps = steps(&workflow["jobs"]["macos"]);
    let at = |needle: &str| {
        steps
            .iter()
            .position(|s| {
                [&s["uses"], &s["run"]]
                    .iter()
                    .any(|v| v.as_str().is_some_and(|v| v.contains(needle)))
            })
            .unwrap_or_else(|| panic!("no step with {needle}"))
    };

    // then
    assert!(at("release-check --target aarch64-apple-darwin") < at("upload-artifact"));
    assert!(at("upload-artifact") < at("test --only platform-tests"));
}

/// The `if` of a job or step. One that is not a string (`if: false`) is shown as what it is, so
/// it never passes for absent.
fn condition(node: &Yaml) -> Option<String> {
    match &node["if"] {
        Yaml::BadValue => None,
        Yaml::String(guard) => Some(guard.trim().to_owned()),
        other => Some(format!("not a string: {other:?}")),
    }
}

#[test]
fn should_show_a_condition_when_it_is_not_a_string() {
    // given
    let steps = YamlLoader::load_from_str("[{if: false}, {if: 0}, {if: null}, {if: a}, {}]")
        .expect("yaml")
        .remove(0);

    // when
    let shown: Vec<_> = steps
        .as_vec()
        .expect("list")
        .iter()
        .map(|s| condition(s).is_some())
        .collect();

    // then
    assert_eq!(shown, [true, true, true, true, false]);
}

#[test]
fn should_guard_each_step_and_job_with_exactly_its_condition_when_the_release_is_read() {
    // given
    let workflow = workflow();

    // when
    let mut found = Vec::new();
    for (id, job) in jobs(&workflow) {
        if let Some(guard) = condition(&job) {
            found.push(format!("{id}: {guard}"));
        }
        for step in steps(&job) {
            if let Some(guard) = condition(&step) {
                let what = step["name"].as_str().or_else(|| step["uses"].as_str());
                let what = what
                    .unwrap_or_default()
                    .split('@')
                    .next()
                    .unwrap_or_default();
                found.push(format!("{id}/{what}: {guard}"));
            }
        }
    }

    // then
    let tag_only = "${{ github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') }}";
    assert_eq!(
        found,
        [
            "verify/Warn of the release blockers: github.event_name != 'push'".to_owned(),
            "verify/Verify the tag: github.event_name == 'push'".to_owned(),
            "macos: ${{ github.event_name == 'push' || inputs.macos }}".to_owned(),
            "assemble: ${{ !cancelled() && needs.linux.result == 'success' && \
             (needs.macos.result == 'success' || (github.event_name == 'workflow_dispatch' && \
             needs.macos.result == 'skipped')) }}"
                .to_owned(),
            "assemble/actions/download-artifact: needs.macos.result == 'success'".to_owned(),
            format!("attest: {tag_only}"),
            format!("publish: {tag_only}"),
        ]
    );
}

#[test]
fn should_name_each_permission_and_keep_no_credential_when_a_job_is_read() {
    // given
    let workflow = workflow();

    // when: `write-all` is a word, not a map, and `writers` would not see it
    let words: Vec<_> = jobs(&workflow)
        .into_iter()
        .filter(|(_, job)| {
            !job["permissions"].is_badvalue() && job["permissions"].as_hash().is_none()
        })
        .map(|(id, _)| id)
        .collect();
    let checkouts: Vec<Option<bool>> = jobs(&workflow)
        .iter()
        .flat_map(|(_, job)| steps(job))
        .filter(|s| {
            s["uses"]
                .as_str()
                .is_some_and(|u| u.starts_with("actions/checkout@"))
        })
        .map(|s| s["with"]["persist-credentials"].as_bool())
        .collect();

    // then
    assert!(words.is_empty(), "{words:?}");
    assert!(workflow["permissions"].as_hash().is_some());
    assert_eq!(checkouts, [Some(false); 4]);
}

#[test]
fn should_check_the_files_before_they_are_attested_or_published_when_the_steps_are_read() {
    // given
    let workflow = workflow();

    // when
    let order = ["attest", "publish"].map(|id| {
        let steps = steps(&workflow["jobs"][id]);
        let at = |needle: &str| {
            steps.iter().position(|s| {
                [&s["name"], &s["uses"]]
                    .iter()
                    .any(|v| v.as_str().is_some_and(|v| v.contains(needle)))
            })
        };
        let act = if id == "attest" {
            "actions/attest-build-provenance"
        } else {
            "Create the draft release"
        };
        (at(CHECK), at(act), script(&workflow, id, CHECK))
    });

    // then
    for (check, act, _) in &order {
        assert!(check.is_some() && check < act, "{check:?} {act:?}");
    }
    assert_eq!(order[0].2, order[1].2, "both jobs check the same way");
}

const CHECK: &str = "Check the files against what the build jobs built";

fn script(workflow: &Yaml, job: &str, step: &str) -> String {
    steps(&workflow["jobs"][job])
        .iter()
        .find(|s| s["name"].as_str() == Some(step))
        .and_then(|s| s["run"].as_str())
        .unwrap_or_else(|| panic!("no step {step} in {job}"))
        .to_owned()
}

/// Stands for `gh`: releases, their assets and one tag, kept in files.
const FAKE_GH: &str = r#"#!/usr/bin/env bash
set -eu
state="$FAKE_STATE"
if [ "$1 $2" = "release create" ]; then
  tag="$3"; shift 3
  notes=""; files=()
  while [ $# -gt 0 ]; do
    case "$1" in
      --notes) notes="$2"; shift ;;
      --title) shift ;;
      --draft|--verify-tag) ;;
      *) files+=("$1") ;;
    esac
    shift
  done
  id=$(($(cat "$state/last") + 1)); echo "$id" > "$state/last"
  assets='[]'
  for file in "${files[@]}"; do
    name="$(basename "$file")"
    cp "$file" "$state/assets/$id-$name"
    assets="$(jq -c --arg id "$id-$name" --arg name "$name" '. + [{id: $id, name: $name}]' <<< "$assets")"
    [ -e "$state/upload_fails" ] && break
  done
  jq -c --argjson id "$id" --arg tag "$tag" --arg body "$notes" --argjson assets "$assets" \
    '. + [{id: $id, tag_name: $tag, draft: true, author: {login: "github-actions[bot]"},
      body: $body, html_url: "url/\($id)", assets: $assets}]' \
    "$state/releases" > "$state/new" && mv "$state/new" "$state/releases"
  if [ -e "$state/tag_after" ]; then cp "$state/tag_after" "$state/tag"; fi
  if [ -e "$state/lag" ]; then cp "$state/lag" "$state/hidden"; fi
  [ ! -e "$state/upload_fails" ]
  exit
fi
[ "$1" = api ]; shift
method=GET; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    --method) method="$2"; shift ;;
    -H) shift ;;
    --paginate) ;;
    *) url="$1" ;;
  esac
  shift
done
case "$method $url" in
  "GET repos/o/r/releases?per_page=100")
    hidden=$(cat "$state/hidden" 2> /dev/null || echo 0)
    if [ "$hidden" -gt 0 ]; then echo $((hidden - 1)) > "$state/hidden"; echo "[]"
    else cat "$state/releases"; fi ;;
  "GET repos/o/r/git/ref/tags/v1.0.0") echo '{"object":{"type":"tag","sha":"annotated"}}' ;;
  "GET repos/o/r/git/tags/annotated") jq -n --arg sha "$(cat "$state/tag")" '{object: {sha: $sha}}' ;;
  "GET repos/o/r/releases/assets/"*)
    cat "$state/assets/${url##*/}"
    if [ -e "$state/corrupt" ]; then echo x; fi ;;
  "GET repos/o/r/releases/"[0-9]*)
    jq -c --argjson id "${url##*/}" --argjson draft "$([ -e "$state/published_meanwhile" ] && echo false || echo true)" \
      '.[] | select(.id == $id) | .draft = (.draft and $draft)' "$state/releases" ;;
  "DELETE repos/o/r/releases/"*)
    jq -c --argjson id "${url##*/}" 'map(select(.id != $id))' "$state/releases" > "$state/new"
    mv "$state/new" "$state/releases" ;;
  *) echo "fake gh: $method $url" >&2; exit 1 ;;
esac
"#;

/// A directory with an assembled release in `dist` and the fake's state beside it.
struct Stage {
    dir: tempfile::TempDir,
}

impl Stage {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let stage = Self {
            dir: tempfile::tempdir().expect("tempdir"),
        };
        for target in super::TARGETS {
            let name = format!("mayfly-1.0.0-{target}");
            stage.write(&format!("built/{target}/{name}.tar.gz"), &name);
            stage.write(&format!("built/{target}/{name}.cdx.json"), "{}");
        }
        let at = |p: &str| stage.dir.path().join(p);
        super::package::assemble_at(&at("built"), &at("work/dist"), "1.0.0", super::TARGETS)
            .expect("assembled");
        stage.write("state/releases", "[]");
        stage.write("state/last", "0");
        stage.write("state/tag", "built-commit");
        std::fs::create_dir_all(at("state/assets")).expect("assets");
        stage.write("bin/gh", FAKE_GH);
        // the script's waits pass at once
        stage.write("bin/sleep", "#!/bin/sh\n");
        for program in ["bin/gh", "bin/sleep"] {
            std::fs::set_permissions(at(program), std::fs::Permissions::from_mode(0o755))
                .expect("mode");
        }
        stage
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.dir.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, text).expect("write");
    }

    /// The digests the build jobs would have recorded.
    fn digests(&self) -> Vec<(String, String)> {
        use sha2::{Digest, Sha256};
        [("LINUX", super::LINUX), ("MACOS", super::MACOS)]
            .iter()
            .flat_map(|(os, target)| {
                [("ARCHIVE", "tar.gz"), ("SBOM", "cdx.json")].map(|(what, ext)| {
                    let file = format!("work/dist/mayfly-1.0.0-{target}.{ext}");
                    let bytes = std::fs::read(self.dir.path().join(file)).expect("built file");
                    let hex = Sha256::digest(bytes)
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    (format!("{os}_{what}"), hex)
                })
            })
            .collect()
    }

    /// Runs a step's script the way `shell: bash` does; `Err` holds what it printed.
    fn run(&self, job: &str, step: &str, env: &[(String, String)]) -> Result<(), String> {
        let work = self.dir.path().join("work");
        let _ = std::fs::remove_dir_all(self.dir.path().join("uploaded"));
        let _ = std::fs::remove_dir_all(work.join("uploaded"));
        let path = std::env::var("PATH").unwrap_or_default();
        let out = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-eo", "pipefail", "-c"])
            .arg(script(&workflow(), job, step))
            .current_dir(&work)
            .env(
                "PATH",
                format!("{}:{path}", self.dir.path().join("bin").display()),
            )
            .env("FAKE_STATE", self.dir.path().join("state"))
            .env("GH_REPO", "o/r")
            .env("TAG", "v1.0.0")
            .env("SHA", "built-commit")
            .env("DOCS", "docs")
            .envs(env.iter().cloned())
            .output()
            .expect("bash runs");
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ))
        }
    }

    fn publish(&self) -> Result<(), String> {
        self.run("publish", "Create the draft release", &[])
    }

    fn releases(&self) -> serde_json::Value {
        let text = std::fs::read_to_string(self.dir.path().join("state/releases")).expect("state");
        serde_json::from_str(&text).expect("json")
    }

    fn drafts_and_files(&self) -> Vec<(bool, usize)> {
        self.releases()
            .as_array()
            .expect("array")
            .iter()
            .map(|r| {
                let assets = r["assets"].as_array().map_or(0, Vec::len);
                (r["draft"] == true, assets)
            })
            .collect()
    }
}

#[test]
fn should_accept_the_files_only_when_they_are_what_the_build_jobs_built() {
    // given: the set as built; then one with an archive changed and its sum rewritten to match,
    // one with a file added, and one with no digest handed over
    let good = Stage::new();
    let changed = Stage::new();
    let built = changed.digests();
    let name = format!("mayfly-1.0.0-{}.tar.gz", super::MACOS);
    changed.write(&format!("built/{}/{name}", super::MACOS), "other");
    std::fs::remove_dir_all(changed.dir.path().join("work/dist")).expect("remove");
    super::package::assemble_at(
        &changed.dir.path().join("built"),
        &changed.dir.path().join("work/dist"),
        "1.0.0",
        super::TARGETS,
    )
    .expect("assembled again");
    // an SBOM changed the same way: the formula does not name it
    let sbom = Stage::new();
    let sbom_built = sbom.digests();
    sbom.write(
        &format!(
            "built/{}/mayfly-1.0.0-{}.cdx.json",
            super::LINUX,
            super::LINUX
        ),
        "[]",
    );
    std::fs::remove_dir_all(sbom.dir.path().join("work/dist")).expect("remove");
    super::package::assemble_at(
        &sbom.dir.path().join("built"),
        &sbom.dir.path().join("work/dist"),
        "1.0.0",
        super::TARGETS,
    )
    .expect("assembled again");
    // the formula changed after it was summed
    let formula = Stage::new();
    let path = formula.dir.path().join("work/dist/mayfly.rb");
    let text = std::fs::read_to_string(&path).expect("formula");
    std::fs::write(&path, text + "# added\n").expect("write");
    let added = Stage::new();
    added.write("work/dist/.extra", "x");
    let unsaid = Stage::new();
    let mut without = unsaid.digests();
    without[2].1.clear();

    // when
    let verdicts = [
        good.run("attest", CHECK, &good.digests()),
        changed.run("attest", CHECK, &built),
        sbom.run("attest", CHECK, &sbom_built),
        formula.run("publish", CHECK, &formula.digests()),
        added.run("publish", CHECK, &added.digests()),
        unsaid.run("publish", CHECK, &without),
    ];

    // then
    assert_eq!(verdicts[0], Ok(()));
    assert!(verdicts[1..].iter().all(Result::is_err), "{verdicts:?}");
}

/// A draft as `release.yml` leaves one.
fn own_draft() -> String {
    r#"[{"id":7,"tag_name":"v1.0.0","draft":true,"author":{"login":"github-actions[bot]"},"body":"<!-- release.yml -->","html_url":"u","assets":[]}]"#
        .to_owned()
}

#[test]
fn should_end_with_one_complete_draft_when_an_earlier_run_left_one() {
    // given: what a run that was killed half way leaves
    let stage = Stage::new();
    stage.write("state/releases", &own_draft());
    stage.write("state/last", "7");

    // when
    let verdict = stage.publish();

    // then
    assert_eq!(verdict, Ok(()));
    assert_eq!(stage.drafts_and_files(), [(true, 6)]);
}

#[test]
fn should_leave_no_draft_of_its_own_when_the_upload_the_read_back_or_the_tag_check_fails() {
    // given
    let half = Stage::new();
    half.write("state/upload_fails", "");
    let corrupt = Stage::new();
    corrupt.write("state/corrupt", "");
    let moved_after = Stage::new();
    moved_after.write("state/tag_after", "another-commit");

    // when
    let stages = [half, corrupt, moved_after];
    let outcomes: Vec<_> = stages
        .iter()
        .map(|s| (s.publish().is_err(), s.drafts_and_files().len()))
        .collect();

    // then
    assert_eq!(outcomes, [(true, 0); 3]);
}

#[test]
fn should_read_the_release_back_when_the_listing_lags_behind_the_upload() {
    // given: the new draft shows at the third asking, or never in time
    let late = Stage::new();
    late.write("state/lag", "2");
    let never = Stage::new();
    never.write("state/lag", "5");

    // when
    let verdicts = [late.publish(), never.publish()];

    // then
    assert_eq!(verdicts[0], Ok(()));
    assert!(verdicts[1].is_err(), "{verdicts:?}");
}

#[test]
fn should_delete_nothing_when_the_draft_was_published_after_it_was_listed() {
    // given
    let stage = Stage::new();
    stage.write("state/releases", &own_draft());
    stage.write("state/published_meanwhile", "");

    // when
    let verdict = stage.publish();

    // then
    assert!(verdict.is_err_and(|e| e.contains("not deleted")));
    assert_eq!(stage.releases()[0]["id"], 7);
    assert_eq!(stage.drafts_and_files().len(), 1);
}

#[test]
fn should_leave_a_release_alone_when_it_is_published_or_not_this_workflows() {
    // given: the same tag published, drafted by a person, and drafted without the mark
    let release = |draft: bool, login: &str, body: &str| {
        format!(
            r#"[{{"id":7,"tag_name":"v1.0.0","draft":{draft},"author":{{"login":"{login}"}},"body":"{body}","html_url":"u","assets":[]}}]"#
        )
    };
    let existing = [
        release(false, "github-actions[bot]", "<!-- release.yml -->"),
        release(true, "owner", "<!-- release.yml -->"),
        release(true, "github-actions[bot]", "notes"),
    ];

    // when
    let outcomes = existing.map(|releases| {
        let stage = Stage::new();
        stage.write("state/releases", &releases);
        let verdict = stage.publish();
        (
            verdict.is_err(),
            stage.releases()[0]["id"] == 7,
            stage.drafts_and_files().len(),
        )
    });

    // then
    assert_eq!(outcomes, [(true, true, 1); 3]);
}

#[test]
fn should_delete_nothing_when_one_release_of_the_tag_is_not_this_workflows() {
    // given: this workflow's draft listed before a published release, or a person's draft
    let beside = |field: &str, value: serde_json::Value| {
        let mut releases: Vec<serde_json::Value> =
            serde_json::from_str(&own_draft()).expect("json");
        let mut other = releases[0].clone();
        other["id"] = 8.into();
        other[field] = value;
        releases.push(other);
        serde_json::Value::from(releases).to_string()
    };
    let existing = [
        beside("draft", false.into()),
        beside("author", serde_json::json!({ "login": "owner" })),
    ];

    // when
    let outcomes = existing.map(|releases| {
        let stage = Stage::new();
        stage.write("state/releases", &releases);
        (stage.publish().is_err(), stage.drafts_and_files().len())
    });

    // then
    assert_eq!(outcomes, [(true, 2); 2]);
}

#[test]
fn should_fail_when_the_tag_moved_or_the_upload_reads_back_differently() {
    // given
    let moved = Stage::new();
    moved.write("state/tag", "another-commit");
    let corrupt = Stage::new();
    corrupt.write("state/corrupt", "");

    // when
    let verdicts = [moved.publish(), corrupt.publish()];

    // then
    assert!(
        verdicts[0]
            .as_ref()
            .is_err_and(|e| e.contains("not the built commit"))
    );
    assert_eq!(moved.drafts_and_files(), [], "nothing was created");
    assert!(verdicts[1].is_err(), "{verdicts:?}");
}

#[test]
fn should_show_the_blockers_when_the_release_is_a_dry_run() {
    // given
    let workflow = workflow();

    // when
    let guards: Vec<_> = steps(&workflow["jobs"]["verify"])
        .iter()
        .filter(|s| s["run"].as_str() == Some("cargo xtask release-blockers"))
        .map(|s| s["if"].as_str().unwrap_or_default().to_owned())
        .collect();

    // then: a tag does not need it, release-verify refuses there
    assert_eq!(guards, ["github.event_name != 'push'"]);
}
