//! Every action a driven model can take has a stimulus in its driver (conformance level, ver §2 and
//! §6.2). The committed traces show only the actions they happen to contain, and a generated one
//! only by the luck of its seed; this reads the models' relations and the drivers as text.

use std::collections::BTreeSet;
use std::path::PathBuf;

use mayfly_conformance::run::DRIVEN;

fn read(path: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// `text` without its line comments.
fn code(text: &str) -> String {
    text.lines()
        .map(|line| line.split("//").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
}

/// The name of the action `line` defines at a module's top level.
fn defined(line: &str) -> Option<&str> {
    words(line.strip_prefix("  action ")?).next()
}

/// The model's step relations: `step` and every `<name>Step`, as each model names them.
fn is_relation(name: &str) -> bool {
    name == "step" || name.ends_with("Step")
}

/// The actions the step relations of `model` offer.
fn offered(model: &str) -> BTreeSet<String> {
    let model = code(model);
    let actions: BTreeSet<&str> = model.lines().filter_map(defined).collect();
    let mut offered = BTreeSet::new();
    let mut inside = false;
    for line in model.lines() {
        if let Some(name) = defined(line) {
            inside = is_relation(name);
            continue;
        }
        if inside {
            let named = words(line).filter(|w| actions.contains(w) && !is_relation(w));
            offered.extend(named.map(str::to_owned));
        }
        inside = inside && line != "  }";
    }
    offered
}

/// Those of `actions` that the `apply` of `driver` does not name.
fn without_stimulus(actions: &BTreeSet<String>, driver: &str) -> Vec<String> {
    let driver = code(driver);
    let (_, apply) = driver
        .split_once("fn apply(")
        .unwrap_or_else(|| panic!("a driver without apply"));
    let named = |action: &&String| !apply.contains(&format!("\"{action}\""));
    actions.iter().filter(named).cloned().collect()
}

#[test]
fn should_have_a_stimulus_for_every_action_when_a_model_has_a_driver() {
    for model in DRIVEN {
        // given: the model's step relations
        let actions = offered(&read(&format!("../../formal/{model}.qnt")));
        assert!(actions.len() > 5, "{model}: read only {actions:?}");

        // when
        let missing = without_stimulus(&actions, &read(&format!("src/{model}.rs")));

        // then
        assert!(missing.is_empty(), "{model}: no stimulus for {missing:?}");
    }
}

#[test]
fn should_name_the_action_when_the_driver_lacks_its_stimulus() {
    // given: a relation of two actions, one behind a guard, and one no relation offers
    let model = "module m {\n  action goes(a) = true\n  action rests = true\n  action unused = true\n  \
                 action rowStep = {\n    any {\n      goes(1), // unused\n      all { ready, rests },\n    \
                 }\n  }\n}\n";
    let driver = "fn apply() {\n    match action {\n        \"goes\" => {}\n        // \"rests\"\n    }\n}\n";

    // when
    let missing = without_stimulus(&offered(model), driver);

    // then
    assert_eq!(missing, ["rests"]);
}
