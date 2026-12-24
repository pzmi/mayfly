//! The commands the release's Homebrew caveats and the runbook tell a user to type, read by the
//! real parser (OPS-03).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;

use mayfly_cli::MayflyCommand;

fn read(path: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The words after `mayfly` of each service or uninstall command in `text`: from `mayfly ` to
/// the end of its line or its closing backtick.
fn commands(text: &str) -> BTreeSet<String> {
    text.lines()
        .flat_map(|line| {
            line.match_indices("mayfly ").map(|(at, word)| {
                let rest = &line[at + word.len()..];
                rest.split('`')
                    .next()
                    .unwrap_or(rest)
                    .trim_end_matches(['.', ')'])
            })
        })
        .filter(|words| {
            ["--config", "service ", "uninstall "]
                .iter()
                .any(|start| words.starts_with(start))
        })
        .map(str::to_owned)
        .collect()
}

fn parse(words: &str) -> MayflyCommand {
    let words = words.replace("<config>", "/c.toml");
    MayflyCommand::parse(words.split_whitespace().map(OsString::from).collect())
}

#[test]
fn should_parse_every_command_when_the_release_tells_the_user_to_type_it() {
    // given
    let caveats = commands(&read("tools/xtask/src/release/mayfly.rb.in"));
    let runbook = commands(&read("doc/runbook.md"));

    // when
    let refused: Vec<&String> = caveats
        .union(&runbook)
        // written as not built yet: it must still be refused
        .filter(|words| *words != "uninstall --purge")
        .filter(|words| matches!(parse(words), MayflyCommand::Usage(_)))
        .collect();

    // then
    assert!(refused.is_empty(), "{refused:?}");
    assert!(
        caveats.contains("--config <config> service install --replace"),
        "{caveats:?}"
    );
    assert!(matches!(
        parse("uninstall --purge"),
        MayflyCommand::Usage(_)
    ));
}
