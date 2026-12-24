//! The release blockers: the checked-in `release-blockers.toml`. While it names one,
//! `release-verify` refuses, so what must land before a release is not only a sentence in a
//! runbook. It fails closed: a list that is missing or that does not parse refuses too. Pinned by
//! the tests below and `release::verify::tests::should_refuse_the_release_when_a_blocker_is_listed`.

use std::path::Path;

use serde::Deserialize;

use crate::repo;

/// The list's path from the repository's root.
pub const LIST: &str = "release-blockers.toml";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    /// Required: an empty file is not an empty list.
    blocker: Vec<Blocker>,
}

/// One thing that must land before a release.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Blocker {
    /// The card of `doc/tasks.md` whose landing removes the entry.
    pub card: String,
    /// What a release without it would get wrong.
    pub reason: String,
}

/// The blockers listed under `root`.
///
/// # Errors
/// A list that cannot be read, does not have the list's shape, or has a blank entry.
pub fn load(root: &Path) -> Result<Vec<Blocker>, String> {
    let path = root.join(LIST);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read the release blockers, {LIST}: {e}"))?;
    let list: List = toml::from_str(&text)
        .map_err(|e| format!("cannot read the release blockers, {LIST}: {e}"))?;
    if list
        .blocker
        .iter()
        .any(|b| b.card.trim().is_empty() || b.reason.trim().is_empty())
    {
        return Err(format!("{LIST}: a blocker without a card or a reason"));
    }
    Ok(list.blocker)
}

/// Refuses while anything is listed, naming each blocker and its card.
pub fn check(root: &Path) -> Result<(), String> {
    let blockers = load(root)?;
    if blockers.is_empty() {
        return Ok(());
    }
    let named: Vec<String> = blockers
        .iter()
        .map(|b| format!("\n  {}: {}", b.card, b.reason))
        .collect();
    Err(format!(
        "{LIST} still blocks a release (doc/tasks.md has each card):{}",
        named.concat()
    ))
}

/// What a dry run prints: one warning per blocker, as a GitHub annotation when `annotate`.
fn warnings(blockers: &[Blocker], annotate: bool) -> Vec<String> {
    // An annotation ends at a line break, and `%` starts one of its escapes.
    let escape = |text: String| {
        text.replace('%', "%25")
            .replace('\r', "%0D")
            .replace('\n', "%0A")
    };
    blockers
        .iter()
        .map(|b| {
            let text = format!("release blocker {}: {}", b.card, b.reason);
            if annotate {
                format!("::warning::{}", escape(text))
            } else {
                format!("warning: {text}")
            }
        })
        .collect()
}

/// `cargo xtask release-blockers`: shows what would refuse a tag, and succeeds. Only a list that
/// cannot be read fails.
pub fn show() -> Result<(), String> {
    let annotate = std::env::var_os("GITHUB_ACTIONS").is_some_and(|v| v == "true");
    let blockers = load(&repo::root())?;
    for line in warnings(&blockers, annotate) {
        println!("{line}");
    }
    println!(
        "release-blockers: {} listed in {LIST}; a tag is refused while any is",
        blockers.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_with(list: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        if let Some(text) = list {
            std::fs::write(dir.path().join(LIST), text).expect("write");
        }
        dir
    }

    #[test]
    fn should_pass_when_the_list_is_empty() {
        // given
        let root = root_with(Some("# nothing\nblocker = []\n"));

        // when
        let verdict = check(root.path());

        // then
        assert_eq!(verdict, Ok(()));
    }

    #[test]
    fn should_refuse_and_name_each_card_when_blockers_are_listed() {
        // given
        let root = root_with(Some(
            "blocker = [{ card = \"A-1\", reason = \"one\" }, { card = \"B-2\", reason = \"two\" }]\n",
        ));

        // when
        let refusal = check(root.path()).expect_err("refused");

        // then
        assert!(refusal.contains("A-1: one") && refusal.contains("B-2: two"));
    }

    #[test]
    fn should_refuse_when_the_list_is_missing() {
        // given
        let root = root_with(None);

        // when
        let verdict = check(root.path());

        // then
        assert!(verdict.is_err_and(|e| e.contains("cannot read")));
    }

    #[test]
    fn should_refuse_when_the_list_does_not_have_its_shape() {
        // given
        let lists = [
            "",
            "not toml [",
            "blocker = \"IMG-02\"\n",
            "blockers = []\n",
            "blocker = []\nextra = 1\n",
            "blocker = [{ card = \"A-1\" }]\n",
            "blocker = [{ card = \"A-1\", reason = \"r\", waived = true }]\n",
            "blocker = [{ card = \" \", reason = \"r\" }]\n",
            "blocker = [{ card = \"A-1\", reason = \"\" }]\n",
        ];

        // when
        let verdicts = lists.map(|list| check(root_with(Some(list)).path()).is_err());

        // then
        assert_eq!(verdicts, [true; 9]);
    }

    #[test]
    fn should_warn_of_each_blocker_on_one_line_when_a_run_only_looks() {
        // given
        let blockers = [Blocker {
            card: "A-1".to_owned(),
            reason: "50% done\nnot more".to_owned(),
        }];

        // when
        let annotated = warnings(&blockers, true);
        let plain = warnings(&blockers, false);

        // then
        assert_eq!(
            annotated,
            ["::warning::release blocker A-1: 50%25 done%0Anot more"]
        );
        assert_eq!(plain, ["warning: release blocker A-1: 50% done\nnot more"]);
    }

    #[test]
    fn should_name_a_card_that_removes_the_entry_when_the_repository_lists_a_blocker() {
        // given
        let root = repo::root();
        let tasks = std::fs::read_to_string(root.join("doc/tasks.md")).expect("doc/tasks.md");

        // when
        let blockers = load(&root).expect("the checked-in list reads");

        // then
        for blocker in blockers {
            let card = tasks
                .split("\n#### ")
                .find(|c| c.starts_with(&format!("{} ", blocker.card)))
                .unwrap_or_else(|| panic!("no card for {}", blocker.card));
            assert!(
                card.contains(LIST),
                "{} does not remove its entry",
                blocker.card
            );
        }
    }
}
