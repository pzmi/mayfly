//! The commands the release's Homebrew caveats, the runbook and the page on images tell a user to type, read by the
//! real parser (OPS-03).

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;

use mayfly_cli::MayflyCommand;

fn read(path: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The words after `mayfly` of each service, uninstall or image command in `text`: from `mayfly ` to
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
            [
                "--config",
                "service ",
                "uninstall ",
                "image init",
                "image verify",
            ]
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
    let images = commands(&read("doc/images.md"));

    // when
    let refused: Vec<&String> = caveats
        .union(&runbook)
        .chain(&images)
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
    assert!(
        images
            .iter()
            .any(|words| words.starts_with("image init --from")),
        "{images:?}"
    );
}

/// The page's example names the runner the hardware run downloads, and leaves the checksum to the reader.
#[test]
fn should_give_the_pinned_runner_when_the_page_on_images_shows_an_example() {
    // given
    let pins = read("tools/hw01/images.toml");
    let page = read("doc/images.md");
    let after = |text: &str, key: &str| {
        text.split(key)
            .nth(1)
            .and_then(|rest| rest.split([' ', '"', '\n']).find(|word| !word.is_empty()))
            .map(str::to_owned)
    };

    // when
    let shown = (after(&page, "--runner "), after(&page, "--runner-sha256 "));

    // then
    let version = after(&pins, "[runners.\"");
    assert!(version.is_some());
    assert_eq!(shown, (version.clone(), Some("<sha256>".to_owned())));
    assert_eq!(version.as_deref(), Some(mayfly_cli::TESTED_RUNNER));
}
