//! Layout explicit nicematrix code phases without changing cell contents.

use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use std::borrow::Cow;

pub(super) fn active(source: &str, config: &CompiledConfig) -> bool {
    config.config.breaks.enabled && source.contains(r"\CodeBefore") && source.contains(r"\Body")
}

#[expect(
    clippy::too_many_lines,
    reason = "The nicematrix phases share environment scopes and exact cell-data spans while editing only code-before regions."
)]
pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, true, true)?;
    let analysis = parsed.analysis(&config.config);
    let blocks = parsed.blocks.as_deref().expect("nicematrix structure");
    let mut edits = super::EditPlan::new();
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    for (parent, _) in
        crate::packages::tables::code_before_body_markers(source, blocks, &config.config, &analysis)
    {
        let env = &blocks[parent];
        if !analysis
            .model()
            .invocation_context_at(env.begin.start)
            .has_package("nicematrix")
            || config
                .config
                .protect
                .environments
                .iter()
                .any(|name| name == env.name.as_str())
            || source[env.begin.start..env.end.end].contains(['%', '^'])
            || ["CodeBefore", "Body", "CodeAfter", "rowcolor"]
                .iter()
                .any(|name| {
                    analysis.declared_commands().contains(*name)
                        || config.config.syntax.commands.contains_key(*name)
                        || config
                            .config
                            .protect
                            .commands
                            .iter()
                            .any(|item| item == name)
                })
        {
            continue;
        }
        let Some(before) = blocks
            .iter()
            .find(|block| block.parent == Some(parent) && block.name == "CodeBefore")
        else {
            continue;
        };
        let Some(body) = blocks.iter().find(|block| {
            block.parent == Some(parent)
                && block.name == "Body"
                && block.begin.start > before.begin.start
        }) else {
            continue;
        };
        let mut cursor = skip_space(source, before.begin.end, body.begin.start);
        let mut calls = Vec::new();
        let mut valid = true;
        while cursor < body.begin.start {
            let Some((name, end)) = syntax::command_at(source, cursor) else {
                valid = false;
                break;
            };
            if name != "rowcolor" {
                valid = false;
                break;
            }
            let groups = crate::layout::signature_argument_ranges(
                source,
                end..body.begin.start,
                b"mm".iter().copied(),
            );
            let [color, rows] = groups.as_slice() else {
                valid = false;
                break;
            };
            if [color, rows].iter().any(|range| {
                source.as_bytes().get(range.start) != Some(&b'{')
                    || !source[range.start + 1..range.end - 1]
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"!., -".contains(&b))
            }) {
                valid = false;
                break;
            }
            calls.push(cursor..rows.end);
            cursor = skip_space(source, rows.end, body.begin.start);
        }
        if !valid || calls.is_empty() {
            continue;
        }
        let start = syntax::line_start(source, env.begin.start);
        if !source[start..env.begin.start]
            .trim_matches([' ', '\t'])
            .is_empty()
        {
            continue;
        }
        let base = format!(
            "{}{}",
            &source[start..env.begin.start],
            config.config.indent.unit(&env.name, "environment")
        );
        let inner = format!(
            "{base}{}",
            config.config.indent.unit(&env.name, "environment")
        );
        if config
            .config
            .indent
            .maximum
            .is_some_and(|max| super::column(&inner, config.config.indent.width) > max)
        {
            continue;
        }
        for (at, indent) in std::iter::once((before.begin.start, base.as_str()))
            .chain(calls.iter().map(|call| (call.start, inner.as_str())))
            .chain(std::iter::once((body.begin.start, base.as_str())))
        {
            let start = source[..at].trim_end_matches([' ', '\t', '\r', '\n']).len();
            let expected = format!("{newline}{indent}");
            if source[start..at] != expected {
                edits.replace(start..at, expected);
            }
        }
        let next = skip_space(source, body.begin.end, env.body.end);
        if next < env.body.end {
            let expected = format!("{newline}{base}");
            if source[body.begin.end..next] != expected {
                edits.replace(body.begin.end..next, expected);
            }
        }
    }
    edits.resolve_first_wins().apply_borrowing(source)
}

fn skip_space(source: &str, start: usize, end: usize) -> usize {
    end - source[start..end]
        .trim_start_matches([' ', '\t', '\r', '\n'])
        .len()
}
