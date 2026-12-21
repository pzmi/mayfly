//! `ARCH-log-event-name` (foundation.md section 5.1, RT-04): every `tracing` event in
//! production code is named by one fixed `snake_case` string literal, its message, and carries
//! everything that varies in fields. A message that is missing, is not `snake_case`, or is
//! followed by format arguments (`warn!("vm {} gone", name)`) is refused: such a line cannot be
//! searched for by its name, and a format argument puts data where the second-line scrub and
//! the field names cannot see it.
//!
//! The collector records each invocation of `trace!`, `debug!`, `info!`, `warn!`, `error!` and
//! `event!` whose path resolves to the `tracing` crate (`tracing::warn!`, or `warn!` imported
//! from it), in any workspace crate; the rule reads those written in production code. A call
//! inside another macro's tokens is not seen (no production macro logs today).
//!
//! Pinned by `should_report_log_event_name_when_a_message_is_formatted_missing_or_not_snake_case`
//! and `should_accept_a_fixed_snake_case_name_when_fields_carry_the_data`.

use proc_macro2::{Delimiter, TokenStream, TokenTree};

use super::super::report::{Diagnostic, Rule};
use super::{Context, Facts};

/// The `tracing` macros that write an event.
pub const LOG_MACROS: &[&str] = &["trace", "debug", "info", "warn", "error", "event"];

/// What a log macro's arguments hold, as far as the rule reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogShape {
    /// The message literal's text, when there is one.
    pub message: Option<String>,
    /// Whether format arguments follow the message.
    pub format_args: bool,
}

/// The shape of a log macro's `tokens`; `event` for `event!`, whose first argument is the level.
pub fn shape(tokens: &TokenStream, event: bool) -> LogShape {
    let mut segments = split(tokens).into_iter().filter(|s| !s.is_empty());
    if event {
        segments.next();
    }
    let mut segments = segments.skip_while(|segment| is_directive(segment));
    for segment in segments.by_ref() {
        if let Some(message) = message_literal(&segment) {
            return LogShape {
                message: Some(message),
                format_args: segments.next().is_some(),
            };
        }
    }
    LogShape {
        message: None,
        format_args: false,
    }
}

/// The top-level, comma-separated segments of `tokens`.
fn split(tokens: &TokenStream) -> Vec<Vec<TokenTree>> {
    let mut out = vec![Vec::new()];
    for tree in tokens.clone() {
        match &tree {
            TokenTree::Punct(p) if p.as_char() == ',' => out.push(Vec::new()),
            _ => {
                if let Some(last) = out.last_mut() {
                    last.push(tree);
                }
            }
        }
    }
    out
}

/// `target: ..`, `parent: ..` or `name: ..`: a directive, not a field or the message.
fn is_directive(segment: &[TokenTree]) -> bool {
    match segment {
        [TokenTree::Ident(ident), TokenTree::Punct(colon), rest @ ..] => {
            let joint_path =
                matches!(rest.first(), Some(TokenTree::Punct(p)) if p.as_char() == ':');
            colon.as_char() == ':'
                && !joint_path
                && matches!(ident.to_string().as_str(), "target" | "parent" | "name")
        }
        _ => false,
    }
}

/// The text of a segment that is one string literal (possibly in an invisible group).
fn message_literal(segment: &[TokenTree]) -> Option<String> {
    match segment {
        [TokenTree::Literal(literal)] => {
            let text = literal.to_string();
            let body = text
                .strip_prefix('"')
                .and_then(|t| t.strip_suffix('"'))
                .or_else(|| text.strip_prefix("r\"").and_then(|t| t.strip_suffix('"')))?;
            Some(body.to_owned())
        }
        [TokenTree::Group(group)] if group.delimiter() == Delimiter::None => {
            let inner: Vec<TokenTree> = group.stream().into_iter().collect();
            message_literal(&inner)
        }
        _ => None,
    }
}

/// `^[a-z][a-z0-9]*(_[a-z0-9]+)*$`.
pub fn is_snake_case(name: &str) -> bool {
    let mut parts = name.split('_');
    let Some(first) = parts.next() else {
        return false;
    };
    first.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && first
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && parts.all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

/// The diagnostics of `ARCH-log-event-name` for one package.
pub fn check(facts: &Facts) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for call in facts
        .log_calls
        .iter()
        .filter(|call| call.site.context == Context::Production)
    {
        let problem = match (&call.shape.message, call.shape.format_args) {
            (None, _) => {
                "has no message literal: name the event with one fixed snake_case string".to_owned()
            }
            (Some(message), true) => format!(
                "formats its message \"{message}\" with arguments: name the event with a fixed snake_case string and put the data in fields"
            ),
            (Some(message), false) if !is_snake_case(message) => format!(
                "names its event \"{message}\", which is not snake_case (`^[a-z][a-z0-9]*(_[a-z0-9]+)*$`)"
            ),
            (Some(_), false) => continue,
        };
        out.push(Diagnostic::new(
            Rule::LogEventName,
            format!(
                "{} logs with `{}!` that {problem}",
                facts.package, call.name
            ),
            call.site.at(),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::testing::{facts_for, rendered};
    use super::*;

    fn diagnostics(source: &str) -> Vec<String> {
        rendered(&check(&facts_for(
            "mayfly-composition",
            &[("src/lib.rs", source)],
        )))
    }

    #[test]
    fn should_report_log_event_name_when_a_message_is_formatted_missing_or_not_snake_case() {
        // given: through the crate path, an import and a renamed import; `event!` with a level
        let source = "use tracing::warn;\nuse tracing::error as fail;\npub fn f(name: &str) {\n    tracing::info!(\"vm {} gone\", name);\n    warn!(name);\n    fail!(attempt = name, \"Attempt quarantined\");\n    tracing::event!(tracing::Level::WARN, \"vm-gone\");\n}\n";

        // when
        let got = diagnostics(source);

        // then: one per call, at its line
        let lines: Vec<&str> = got
            .iter()
            .filter(|d| d.starts_with("ARCH-log-event-name"))
            .map(|d| d.rsplit(':').next().unwrap_or(""))
            .collect();
        assert_eq!(lines, ["4)", "5)", "6)", "7)"], "{got:?}");
        assert!(got[0].contains("formats its message"), "{got:?}");
        assert!(got[1].contains("has no message literal"), "{got:?}");
        assert!(got[2].contains("not snake_case"), "{got:?}");
    }

    #[test]
    fn should_accept_a_fixed_snake_case_name_when_fields_carry_the_data() {
        // given: fields of every form, a target directive, `event!`; another crate's `warn!`
        // and test code are not this rule's
        let source = "use tracing::{info, warn};\nmacro_rules! warn_other { () => {} }\npub fn f(name: &str, n: u32) {\n    info!(target: \"mayfly::x\", vm = %name, n, ?n, \"vm_gone\");\n    warn!(attempt.id = name, n = n + 1, \"attempt_quarantined\",);\n    tracing::event!(tracing::Level::ERROR, n, \"store_unwritable_2\");\n    warn_other!();\n}\n#[cfg(test)]\nmod tests {\n    fn g(name: &str) { tracing::warn!(\"in test {}\", name); }\n}\n";

        // when
        let got = diagnostics(source);

        // then
        assert!(
            !got.iter().any(|d| d.starts_with("ARCH-log-event-name")),
            "{got:?}"
        );
    }

    #[test]
    fn should_read_snake_case_when_names_are_checked() {
        // given
        let names = [
            ("job_refused", true),
            ("a", true),
            ("store_v2_open", true),
            ("Job_refused", false),
            ("job__refused", false),
            ("job_refused_", false),
            ("_job", false),
            ("2fa", false),
            ("job refused", false),
            ("", false),
        ];
        for (name, expected) in names {
            // when
            let snake = is_snake_case(name);

            // then
            assert_eq!(snake, expected, "{name}");
        }
    }
}
