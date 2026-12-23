//! `ARCH-test-reference` (foundation.md section 3.3): every test a comment or a document names
//! exists. A behavioural claim points at the test that pins it (CLAUDE.md); once that test is
//! renamed or removed, the pointer still reads as proof, so this rule resolves every one.
//!
//! It is an architecture rule and not a step of the `docs` stage because the semantic layer has
//! already parsed every test of the workspace, `proptest!` bodies and every `cfg` branch
//! included, so "a real test" means a function with a test attribute, not a line that looks
//! like one; and because the negative fixtures of section 3.4 then prove that it can fail.
//!
//! Read are the comments of every analysed Rust file, and, whole, the Markdown, TOML, YAML and
//! Quint files at the workspace root, directly in each package, and under [`DOC_DIRS`]. In them:
//!
//! - a name `should_..` is a test somewhere in the workspace;
//! - `<path>.rs::<module>::should_..` is a test in that file (or in a module file below it),
//!   under that module. The path is relative to the workspace or to the comment's package, or a tail
//!   of either (`observation.rs`); the package's own file wins over another package's;
//! - `<module>::should_..` is a test under that module; `tests::should_..` in a comment is one of
//!   the same file (or of a module file below it);
//! - `<path>.rs::<item>` is an item the file declares;
//! - `should_<word>` in any other spelling (a slash, a dot or a single colon where `::` belongs)
//!   is reported, because nothing could resolve it;
//! - after `Pinned by`, a bare `<path>.rs` is a file that holds code of the workspace; and in a
//!   Rust comment the claim, capital or not, names at least one thing this rule can resolve, so
//!   "by the tests below" fails: a reader cannot tell which test, and nobody notices when it
//!   goes. Only a value "pinned by digest" claims no behaviour;
//! - a backticked `..Test` in camel case is a Quint `run` of `formal/`;
//! - `should_..*` is a prefix at least one test has; `should_` alone and a name with `<..>` are
//!   patterns, not names.
//!
//! In a document, never in a Rust comment, a name may be of a test that is gone when the text
//! says so right there: `` `old` (renamed `new` ..) ``, `` `old` (removed ..) `` or
//! `` replaces `old` ``. The new name is checked like any other, and a name said to be removed
//! that still exists is reported.
//!
//! Quint invariants are not checked: nothing in their spelling tells them from any other
//! backticked identifier. Pinned by
//! `should_report_each_reference_when_the_test_it_names_does_not_exist`,
//! `should_accept_each_form_when_the_test_it_names_exists`,
//! `should_accept_a_dead_name_only_when_a_document_says_it_is_gone`,
//! `should_report_a_claim_when_it_names_nothing_that_resolves` and
//! `should_read_only_comments_when_a_source_has_strings_that_look_like_them`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::super::report::{Diagnostic, Rule};
use super::{Facts, TestFn, relative};

/// Directories whose documents are read, whole trees, relative to the workspace root.
const DOC_DIRS: &[&str] = &["doc", ".config", ".github", "formal"];

/// Extensions of the documents read.
const DOC_EXTENSIONS: &[&str] = &["md", "toml", "yml", "yaml", "qnt"];

/// Generated or downloaded trees below [`DOC_DIRS`].
const NOT_DOCS: &[&str] = &["node_modules", "target"];

/// What a claim starts with (`Pinned by`, `pinned by`).
const CLAIM: &str = "inned by";

/// What follows [`CLAIM`] where it claims nothing: a backtick (the text speaks of the marker) or
/// a digest (a value is pinned, not a behaviour).
const NO_CLAIM: &[&str] = &["`", " digest"];

/// One run of text without a blank line: consecutive comment lines, or a document's paragraph.
#[derive(Debug, Default, PartialEq, Eq)]
struct Block {
    text: String,
    /// Where each line starts in `text`, with its 1-based number in the file.
    lines: Vec<(usize, usize)>,
}

impl Block {
    /// Appends a line. A path wrapped after `::` is joined without a space, so it reads as one
    /// reference.
    fn push(&mut self, line: usize, text: &str) {
        if !self.text.is_empty() && !self.text.ends_with("::") {
            self.text.push(' ');
        }
        self.lines.push((self.text.len(), line));
        self.text.push_str(text);
    }

    fn line_at(&self, offset: usize) -> usize {
        self.lines
            .iter()
            .rev()
            .find(|(start, _)| *start <= offset)
            .map_or(1, |(_, line)| *line)
    }
}

/// Splits numbered lines into blocks at blank lines and at gaps in the numbering.
fn blocks<'a>(lines: impl Iterator<Item = (usize, &'a str)>) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    let mut last = None;
    for (number, text) in lines {
        let text = text.trim();
        if text.is_empty() {
            last = None;
            continue;
        }
        if last.is_none_or(|l| number > l + 1) {
            out.push(Block::default());
        }
        if let Some(block) = out.last_mut() {
            block.push(number, text);
        }
        last = Some(number);
    }
    out
}

/// The comments of a Rust source, one entry per comment line with its markers removed. Strings,
/// raw strings and character literals are skipped, so a `//` inside one is not a comment. The
/// file has already parsed as Rust, so every literal and block comment in it ends.
fn comment_lines(source: &str) -> Vec<(usize, String)> {
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut line = 1;
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = end_of_line(bytes, i);
                let text = source[start..i].trim_start_matches('/');
                out.push((line, text.trim_start_matches('!').to_owned()));
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = end_of_block_comment(bytes, i);
                for (n, text) in source[start..i].lines().enumerate() {
                    let text = text.trim().trim_end_matches("*/");
                    let text = text.trim_start_matches(['/', '*', '!']);
                    out.push((line + n, text.to_owned()));
                }
            }
            b'"' => i = end_of_string(bytes, i),
            b'r' if (i == 0 || !is_name_byte(bytes[i - 1]) || raw_prefix(bytes, i)) => {
                i = end_of_raw_string(bytes, i).unwrap_or(i + 1);
            }
            b'\'' => i = end_of_char_or_lifetime(source, i),
            _ => i += 1,
        }
        line += bytes[start..i.min(bytes.len())]
            .iter()
            .filter(|b| **b == b'\n')
            .count();
    }
    out
}

const fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Whether the `r` at `i` is the second letter of a `br".."` or `cr".."` prefix.
fn raw_prefix(bytes: &[u8], i: usize) -> bool {
    matches!(bytes[i - 1], b'b' | b'c') && (i == 1 || !is_name_byte(bytes[i - 2]))
}

fn end_of_line(bytes: &[u8], from: usize) -> usize {
    bytes[from..]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(bytes.len(), |n| from + n)
}

/// The end of the block comment at `from`; block comments nest.
fn end_of_block_comment(bytes: &[u8], from: usize) -> usize {
    let mut depth = 0_usize;
    let mut i = from;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if bytes[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn end_of_string(bytes: &[u8], from: usize) -> usize {
    let mut i = from + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// The end of the raw string whose `r` is at `from`; `None` when no raw string starts there (a
/// name, or a raw identifier such as `r#type`).
fn end_of_raw_string(bytes: &[u8], from: usize) -> Option<usize> {
    let hashes = bytes[from + 1..].iter().take_while(|b| **b == b'#').count();
    let open = from + 1 + hashes;
    if bytes.get(open) != Some(&b'"') {
        return None;
    }
    let mut close = vec![b'"'];
    close.resize(1 + hashes, b'#');
    let body = &bytes[open + 1..];
    Some(
        body.windows(close.len())
            .position(|w| w == close)
            .map_or(bytes.len(), |n| open + 1 + n + close.len()),
    )
}

/// The end of the character literal at `from`, or just past the quote of a lifetime.
fn end_of_char_or_lifetime(source: &str, from: usize) -> usize {
    let mut rest = source[from + 1..].char_indices();
    match rest.next() {
        Some((_, '\\')) => {
            let after = from + 3;
            source
                .get(after..)
                .and_then(|r| r.find('\''))
                .map_or(source.len(), |n| after + n + 1)
        }
        Some(_) => match rest.next() {
            Some((n, '\'')) => from + 1 + n + 1,
            _ => from + 1,
        },
        None => source.len(),
    }
}

/// What a token of the text refers to.
#[derive(Debug, PartialEq, Eq)]
enum Target<'a> {
    /// `[file::][module::]should_..`.
    Test {
        file: Option<&'a str>,
        module: Vec<&'a str>,
        name: &'a str,
    },
    /// `[file::][module::]should_..*`.
    Prefix(&'a str),
    /// `<file>.rs::<item>`.
    Item { file: &'a str, name: &'a str },
    /// `file.rs`.
    File(&'a str),
    /// A backticked `..Test`.
    Quint(&'a str),
    /// A test name that holds something no test name can.
    Unreadable,
}

/// One reference, with its byte range in the block.
#[derive(Debug, PartialEq, Eq)]
struct Found<'a> {
    start: usize,
    end: usize,
    target: Target<'a>,
}

/// Every reference in `text`, in order.
fn references(text: &str) -> Vec<Found<'_>> {
    let part = |c: char| c.is_ascii_alphanumeric() || "_./:-*<>".contains(c);
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(n) = text[from..].find(part) {
        let mut start = from + n;
        let mut end = text[start..]
            .find(|c| !part(c))
            .map_or(text.len(), |n| start + n);
        from = end;
        let token = &text[start..end];
        start += token.len()
            - token
                .trim_start_matches(['.', ':', '-', '*', '<', '>'])
                .len();
        end = start
            + text[start..end]
                .trim_end_matches(['.', ':', '-', '/'])
                .len();
        if start >= end {
            continue;
        }
        let quoted = text[..start].ends_with('`') && text[end..].starts_with('`');
        if let Some(target) = target(&text[start..end], quoted) {
            out.push(Found { start, end, target });
        }
    }
    out
}

fn target(token: &str, quoted: bool) -> Option<Target<'_>> {
    let mut segments: Vec<&str> = token.split("::").collect();
    let last = segments.pop()?;
    let file = segments
        .first()
        .copied()
        .filter(|first| first.ends_with(".rs"));
    if file.is_some() {
        segments.remove(0);
    }
    if let Some(rest) = last.strip_prefix("should_") {
        if !rest.starts_with(|c: char| c.is_ascii_alphanumeric()) || rest.contains('<') {
            return None;
        }
        let readable = |name: &str| {
            name.bytes()
                .all(|b| is_name_byte(b) && !b.is_ascii_uppercase())
        };
        return Some(match last.strip_suffix('*') {
            Some(prefix) if readable(prefix) => Target::Prefix(prefix),
            None if readable(last) && !last.ends_with('_') => Target::Test {
                file,
                module: segments,
                name: last,
            },
            _ => Target::Unreadable,
        });
    }
    if holds_a_test_name(token) {
        return Some(Target::Unreadable);
    }
    if last.is_empty()
        || !last
            .bytes()
            .all(|b| is_name_byte(b) || b == b'.' || b == b'/' || b == b'-')
    {
        return None;
    }
    if let Some(file) = file {
        return Some(Target::Item { file, name: last });
    }
    if segments.is_empty() && last.ends_with(".rs") {
        return Some(Target::File(last));
    }
    let camel =
        last.starts_with(|c: char| c.is_ascii_lowercase()) && last.bytes().all(is_name_byte);
    let model = segments.iter().all(|s| s.ends_with(".qnt"));
    (quoted && camel && model && last.len() > 4 && last.ends_with("Test"))
        .then_some(Target::Quint(last))
}

/// Whether `should_<word>` stands anywhere in `token`: a name nobody could follow, if it was not
/// read as one (a slash, a dot or a single colon before it instead of `::`).
fn holds_a_test_name(token: &str) -> bool {
    token
        .match_indices("should_")
        .any(|(at, word)| token[at + word.len()..].starts_with(|c: char| c.is_ascii_alphanumeric()))
}

/// How a document says that the name at `found` is of a test that is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gone {
    Removed,
    Replaced,
}

fn gone(text: &str, found: &Found<'_>) -> Option<Gone> {
    let after = text[found.end..].strip_prefix('`')?;
    let before = text[..found.start].strip_suffix('`')?;
    if after.starts_with(" (removed") {
        return Some(Gone::Removed);
    }
    let renamed = after
        .strip_prefix(" (renamed ")
        .map(|rest| rest.strip_prefix("to ").unwrap_or(rest))
        .is_some_and(|rest| rest.starts_with('`'));
    (renamed || before.ends_with("replaces ")).then_some(Gone::Replaced)
}

/// Every name the workspace declares that a reference may resolve to.
struct Index<'a> {
    tests: BTreeMap<&'a str, Vec<&'a TestFn>>,
    items: BTreeMap<&'a str, BTreeSet<&'a str>>,
    files: BTreeSet<&'a str>,
    scenarios: BTreeSet<String>,
}

impl<'a> Index<'a> {
    fn new(every: &'a [Facts], documents: &[(String, String)]) -> Self {
        let mut tests: BTreeMap<&str, Vec<&TestFn>> = BTreeMap::new();
        let mut items: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for facts in every {
            for test in &facts.tests {
                tests.entry(&test.name).or_default().push(test);
            }
            for item in &facts.declarations {
                items.entry(&item.site.file).or_default().insert(&item.name);
            }
        }
        Self {
            tests,
            items,
            files: every
                .iter()
                .flat_map(|f| f.sources.keys().map(String::as_str))
                .collect(),
            scenarios: documents
                .iter()
                .filter(|(path, _)| has_extension(path, "qnt"))
                .flat_map(|(_, text)| text.lines().filter_map(scenario))
                .collect(),
        }
    }

    /// The files `written` may be: the package's own when it has one, else any package's.
    fn files(&self, written: &str, package: Option<&str>) -> Vec<&'a str> {
        let tail = format!("/{written}");
        let all: Vec<&str> = self
            .files
            .iter()
            .copied()
            .filter(|f| *f == written || f.ends_with(&tail))
            .collect();
        let own: Vec<&str> = all
            .iter()
            .copied()
            .filter(|f| package.is_some_and(|p| within(f, p)))
            .collect();
        if own.is_empty() { all } else { own }
    }

    /// The existing name closest to `name`, and where it is: one that `name` is the start of (or
    /// the reverse) before one a few edits away.
    fn nearest(&self, name: &str) -> String {
        self.tests
            .iter()
            .min_by_key(|(candidate, _)| {
                let extends = candidate.starts_with(name) || name.starts_with(*candidate);
                (!extends, distance(name, candidate))
            })
            .and_then(|(candidate, found)| {
                let test = found.first()?;
                Some(format!(
                    "the nearest existing test is `{candidate}` ({})",
                    test.site.at()
                ))
            })
            .unwrap_or_else(|| "the workspace has no test".to_owned())
    }

    /// Why `found` resolves to nothing; `None` when it resolves.
    fn problem(&self, found: &Target<'_>, from: &Origin<'_>) -> Option<String> {
        match found {
            Target::Test { file, module, name } => {
                let Some(tests) = self.tests.get(name) else {
                    return Some(format!("no test is named `{name}`; {}", self.nearest(name)));
                };
                let elsewhere = || {
                    let places: Vec<String> = tests.iter().map(|t| place(t)).collect();
                    format!("`{name}` is in {}", places.join(", "))
                };
                if let Some(file) = file {
                    let files = self.files(file, from.package);
                    if files.is_empty() {
                        return Some(format!("no file `{file}`; {}", elsewhere()));
                    }
                    let held = tests.iter().any(|t| {
                        ends_with(&t.module, module)
                            && files.iter().any(|f| at_or_below(&t.site.file, f))
                    });
                    return (!held).then(|| {
                        format!("no such test in `{}`; {}", files.join("`, `"), elsewhere())
                    });
                }
                let here = module.first() == Some(&"tests");
                let held = module.is_empty()
                    || tests.iter().any(|t| {
                        ends_with(&t.module, module)
                            && (!here
                                || from.package.is_none()
                                || at_or_below(&t.site.file, from.file))
                    });
                (!held).then(|| format!("no such test there; {}", elsewhere()))
            }
            Target::Prefix(prefix) => {
                let any = self.tests.keys().any(|name| name.starts_with(prefix));
                (!any).then(|| format!("no test's name starts with `{prefix}`"))
            }
            Target::Item { file, name } => {
                let files = self.files(file, from.package);
                if files.is_empty() {
                    return Some(format!("no file `{file}`"));
                }
                let held = files
                    .iter()
                    .any(|f| self.items.get(f).is_some_and(|items| items.contains(name)));
                (!held).then(|| format!("`{}` declares no `{name}`", files.join("`, `")))
            }
            Target::File(file) => self
                .files(file, from.package)
                .is_empty()
                .then(|| format!("no file `{file}`")),
            Target::Quint(name) => {
                (!self.scenarios.contains(*name)).then(|| format!("no Quint run is named `{name}`"))
            }
            Target::Unreadable => {
                Some("not a test name: write the full name, or a prefix as `should_..*`".to_owned())
            }
        }
    }
}

/// Where a text is from: its file, and for a Rust comment the package's directory.
struct Origin<'a> {
    file: &'a str,
    package: Option<&'a str>,
}

fn place(test: &TestFn) -> String {
    if test.module.is_empty() {
        test.site.at()
    } else {
        format!("{} (module {})", test.site.at(), test.module.join("::"))
    }
}

fn within(file: &str, dir: &str) -> bool {
    dir.is_empty()
        || file
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether `file` is `module_file` or a file its `mod` items load: below the directory named
/// after it, or below its own directory for a crate root or a `mod.rs`.
fn at_or_below(file: &str, module_file: &str) -> bool {
    if file == module_file {
        return true;
    }
    let stem = module_file.strip_suffix(".rs").unwrap_or(module_file);
    let (dir, name) = stem.rsplit_once('/').unwrap_or(("", stem));
    within(file, stem) || (matches!(name, "lib" | "main" | "mod") && within(file, dir))
}

fn ends_with(module: &[String], written: &[&str]) -> bool {
    module.len() >= written.len() && module[module.len() - written.len()..].iter().eq(written)
}

/// The name of a Quint `run`, when `line` declares one.
fn scenario(line: &str) -> Option<String> {
    let rest = line.trim_start().strip_prefix("run ")?.trim_start();
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// The edit distance between two names.
fn distance(a: &str, b: &str) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.bytes().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.bytes().enumerate() {
            let substituted = diagonal + usize::from(x != y);
            diagonal = row[j + 1];
            row[j + 1] = substituted.min(diagonal + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// The diagnostics of the workspace at `root` whose packages are `every`.
pub fn check(root: &Path, every: &[Facts]) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let documents = documents(root, every, &mut out);
    let index = Index::new(every, &documents);
    for facts in every {
        for (file, source) in &facts.sources {
            let lines = comment_lines(source);
            let origin = Origin {
                file,
                package: Some(&facts.dir),
            };
            for block in blocks(lines.iter().map(|(n, text)| (*n, text.as_str()))) {
                check_block(&index, &block, &origin, &mut out);
            }
        }
    }
    for (file, text) in &documents {
        let origin = Origin {
            file,
            package: None,
        };
        for block in blocks(text.lines().enumerate().map(|(n, line)| (n + 1, line))) {
            check_block(&index, &block, &origin, &mut out);
        }
    }
    out
}

fn check_block(index: &Index<'_>, block: &Block, origin: &Origin<'_>, out: &mut Vec<Diagnostic>) {
    let text = block.text.as_str();
    let found = references(text);
    let claims: Vec<usize> = text
        .match_indices(CLAIM)
        .map(|(at, _)| at)
        .filter(|at| {
            let after = &text[at + CLAIM.len()..];
            !NO_CLAIM.iter().any(|no| after.starts_with(no))
        })
        .collect();
    let mut report = |offset: usize, message: String| {
        out.push(Diagnostic::new(
            Rule::TestReference,
            message,
            format!("{}:{}", origin.file, block.line_at(offset)),
        ));
    };
    for reference in &found {
        let claimed = claims.first().is_some_and(|at| *at < reference.start);
        if matches!(reference.target, Target::File(_)) && !claimed {
            continue;
        }
        let written = &text[reference.start..reference.end];
        let problem = index.problem(&reference.target, origin);
        let gone = if origin.package.is_none() {
            gone(text, reference)
        } else {
            None
        };
        match (problem, gone) {
            (Some(problem), None) => report(reference.start, format!("`{written}`: {problem}")),
            (None, Some(Gone::Removed)) => report(
                reference.start,
                format!("`{written}` is said to be removed, but it exists"),
            ),
            _ => {}
        }
    }
    if origin.package.is_none() {
        return;
    }
    for (n, at) in claims.iter().enumerate() {
        let end = claims.get(n + 1).copied().unwrap_or(text.len());
        if !found.iter().any(|r| r.start > *at && r.start < end) {
            report(
                *at,
                "a `Pinned by` that names no test, item or file: write `<path>::<name>`, or the test's name".to_owned(),
            );
        }
    }
}

/// Every document of the workspace, by workspace-relative path, with its text. One that cannot be
/// read is reported.
fn documents(root: &Path, every: &[Facts], out: &mut Vec<Diagnostic>) -> Vec<(String, String)> {
    let mut paths = BTreeSet::new();
    let mut unreadable = Vec::new();
    collect_documents(root, false, &mut paths, &mut unreadable);
    for facts in every {
        collect_documents(&root.join(&facts.dir), false, &mut paths, &mut unreadable);
    }
    for dir in DOC_DIRS {
        let dir = root.join(dir);
        if dir.is_dir() {
            collect_documents(&dir, true, &mut paths, &mut unreadable);
        }
    }
    let mut documents = Vec::new();
    for path in paths {
        match fs::read_to_string(&path) {
            Ok(text) => documents.push((relative(root, &path), text)),
            Err(err) => unreadable.push((path, err)),
        }
    }
    out.extend(unreadable.into_iter().map(|(path, err)| {
        Diagnostic::new(
            Rule::TestReference,
            format!("cannot be read, so the tests it names are unchecked: {err}"),
            relative(root, &path),
        )
    }));
    documents
}

fn collect_documents(
    dir: &Path,
    recursive: bool,
    out: &mut BTreeSet<PathBuf>,
    unreadable: &mut Vec<(PathBuf, std::io::Error)>,
) {
    let entries = match fs::read_dir(dir).and_then(Iterator::collect::<Result<Vec<_>, _>>) {
        Ok(entries) => entries,
        Err(err) => {
            unreadable.push((dir.to_path_buf(), err));
            return;
        }
    };
    for path in entries.into_iter().map(|e| e.path()) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if path.is_dir() {
            if recursive && !NOT_DOCS.contains(&&*name) {
                collect_documents(&path, true, out, unreadable);
            }
        } else if DOC_EXTENSIONS.iter().any(|e| has_extension(&name, e)) {
            out.insert(path);
        }
    }
}

fn has_extension(path: &str, extension: &str) -> bool {
    Path::new(path).extension().is_some_and(|e| e == extension)
}

#[cfg(test)]
mod tests {
    use super::super::testing::facts_for;
    use super::*;

    const TESTS: &str = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn should_light_when_switched_on() {}\n    proptest::proptest! {\n        #[test]\n        fn should_stay_dark_when_switched_off(n in 0u8..2) {}\n    }\n    fn should_help_when_called() {}\n}\n";

    /// The rule's diagnostics, as `<where>: <message>`, for one package holding `lib` and then
    /// [`TESTS`], beside the documents `documents`.
    fn found(lib: &str, documents: &[(&str, &str)]) -> Vec<String> {
        let source = format!("{lib}{TESTS}");
        let facts = facts_for("p", &[("src/lib.rs", source.as_str())]);
        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("crates/p")).unwrap();
        for (path, text) in documents {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        check(dir.path(), &[facts])
            .iter()
            .map(|d| format!("{}: {}", d.at, d.message))
            .collect()
    }

    fn assert_each(got: &[String], want: &[(&str, &str)]) {
        assert_eq!(got.len(), want.len(), "{got:#?}");
        for ((at, part), line) in want.iter().zip(got) {
            assert!(
                line.starts_with(&format!("{at}: ")) && line.contains(part),
                "{line}\nwants {at} {part}"
            );
        }
    }

    #[test]
    fn should_report_each_reference_when_the_test_it_names_does_not_exist() {
        // given: a missing name, one cut short, a function that is no test, a wrong module, a
        // missing file, a missing item, a prefix no test has, a name no test can have, and four
        // names not joined by `::`
        let lib = "//! See should_light_when_switched and `should_light_when`.\n//!\n//! `should_help_when_called`\n//!\n//! `other::should_light_when_switched_on`\n//!\n//! `tests/gone.rs::\n//! should_light_when_switched_on`\n//!\n//! `lib.rs::gone`\n\n/* `should_glow_*`\n * `should_Light_when_on` */\n\n// `tests/lib/should_gone_a`, lib:should_gone_b,\n// lib.should_gone_c and `lib.rs::x/should_gone_d`\n";

        // when
        let got = found(lib, &[]);

        // then: an exact match only, the nearest name offered, each at its own line
        assert_each(
            &got,
            &[
                (
                    "crates/p/src/lib.rs:1",
                    "`should_light_when_switched`; the nearest existing test is `should_light_when_switched_on` (crates/p/src/lib.rs:20)",
                ),
                (
                    "crates/p/src/lib.rs:1",
                    "no test is named `should_light_when`",
                ),
                (
                    "crates/p/src/lib.rs:3",
                    "no test is named `should_help_when_called`",
                ),
                ("crates/p/src/lib.rs:5", "no such test there"),
                ("crates/p/src/lib.rs:7", "no file `tests/gone.rs`"),
                ("crates/p/src/lib.rs:10", "declares no `gone`"),
                (
                    "crates/p/src/lib.rs:12",
                    "no test's name starts with `should_glow_`",
                ),
                ("crates/p/src/lib.rs:13", "not a test name"),
                (
                    "crates/p/src/lib.rs:15",
                    "`tests/lib/should_gone_a`: not a test name",
                ),
                (
                    "crates/p/src/lib.rs:15",
                    "`lib:should_gone_b`: not a test name",
                ),
                (
                    "crates/p/src/lib.rs:16",
                    "`lib.should_gone_c`: not a test name",
                ),
                (
                    "crates/p/src/lib.rs:16",
                    "`lib.rs::x/should_gone_d`: not a test name",
                ),
            ],
        );
    }

    #[test]
    fn should_accept_each_form_when_the_test_it_names_exists() {
        // given
        let lib = "//! Pinned by `tests::should_light_when_switched_on`,\n//! `crates/p/src/lib.rs::tests::should_stay_dark_when_switched_off`, `src/lib.rs::\n//! should_light_when_switched_on`, the `should_light_*` tests and `lib.rs`.\n//! Written `should_<outcome>_when_<condition>`, or `should_*`.\n";
        let documents = [
            (
                "README.md",
                "`lib.rs::tests` and `lampLightsTest`, `formal/lamp.qnt::lampLightsTest`\n",
            ),
            ("formal/lamp.qnt", "  run lampLightsTest = init\n"),
            (
                ".github/workflows/ci.yml",
                "# should_light_when_switched_on\n",
            ),
            ("doc/target/x.md", "should_be_skipped_when_generated\n"),
        ];

        // when
        let got = found(lib, &documents);

        // then
        assert!(got.is_empty(), "{got:#?}");
    }

    #[test]
    fn should_accept_a_dead_name_only_when_a_document_says_it_is_gone() {
        // given: the three statements, then a false one, one without a new name, one whose new
        // name is dead too, and a statement about the test before it
        let document = "`should_a_when_b` (renamed `should_light_when_switched_on` in X).\n`should_c_when_d` (removed\nby X). This replaces `should_e_when_f`.\n\n`should_light_when_switched_on` (removed by X)\n\n`should_g_when_h` (renamed in X)\n\n`should_i_when_j` (renamed to `should_k_when_l`)\n\n`should_m_when_n`, `should_o_when_p` (removed)\n";
        let lib = "// `should_a_when_b` (removed by X)\n";

        // when
        let got = found(lib, &[("doc/a.md", document)]);

        // then: and code never names a dead test
        assert_each(
            &got,
            &[
                ("crates/p/src/lib.rs:1", "`should_a_when_b`"),
                ("doc/a.md:5", "said to be removed, but it exists"),
                ("doc/a.md:7", "`should_g_when_h`"),
                ("doc/a.md:9", "`should_k_when_l`"),
                ("doc/a.md:11", "`should_m_when_n`"),
            ],
        );
    }

    #[test]
    fn should_report_a_claim_when_it_names_nothing_that_resolves() {
        // given: prose, a claim cut off by a blank line, a second claim without a name, and a
        // file that is not there; then a sentence that only speaks of the marker and of a digest,
        // and a claim in the middle of a sentence
        let lib = "//! Pinned by the tests below.\n//!\n//! Pinned by\n//!\n//! `tests::should_light_when_switched_on`. Pinned by `lib.rs`; also Pinned by the same.\n//!\n//! Pinned by `tests/gone.rs`.\n//!\n//! After `Pinned by`, a name; an image pinned by digest.\n//!\n//! Its behaviour is pinned by the tests\n//! below.\n";

        // when
        let got = found(lib, &[("doc/a.md", "Pinned by nothing yet.\n")]);

        // then
        assert_each(
            &got,
            &[
                ("crates/p/src/lib.rs:1", "names no test, item or file"),
                ("crates/p/src/lib.rs:3", "names no test, item or file"),
                ("crates/p/src/lib.rs:5", "names no test, item or file"),
                ("crates/p/src/lib.rs:7", "no file `tests/gone.rs`"),
                ("crates/p/src/lib.rs:11", "names no test, item or file"),
            ],
        );
    }

    #[test]
    fn should_report_the_document_when_it_cannot_be_read() {
        // given: bytes that are not UTF-8
        let facts = facts_for("p", &[("src/lib.rs", TESTS)]);
        let dir = tempfile::TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("crates/p")).unwrap();
        fs::write(dir.path().join("CHANGELOG.md"), [0xff, 0xfe]).unwrap();

        // when
        let got = check(dir.path(), &[facts]);

        // then
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].at, "CHANGELOG.md");
        assert!(
            got[0].message.starts_with("cannot be read"),
            "{}",
            got[0].message
        );
    }

    #[test]
    fn should_read_only_comments_when_a_source_has_strings_that_look_like_them() {
        // given
        let source = "let a = \"// no \\\" // no\"; // one\nlet b = r#\"// no \" // no\"#; //! two\nlet c = '\"'; let d = '\\''; let r#type = br\"\\\"; // three\nfn f<'a>(x: &'a str) {} /* four\n * /* five */ */ // six\nlet for_r = 'é'; let s = b\"//\"; /// seven\n";

        // when
        let got = comment_lines(source);

        // then
        let got: Vec<(usize, &str)> = got.iter().map(|(n, text)| (*n, text.trim())).collect();
        assert_eq!(
            got,
            [
                (1, "one"),
                (2, "two"),
                (3, "three"),
                (4, "four"),
                (5, "/* five */"),
                (5, "six"),
                (6, "seven")
            ]
        );
    }
}
