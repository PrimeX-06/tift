//! Token-preserving layout of literal array column-type definitions.

use super::{DeclaredTypes, PreambleBoundary, group, parse, render_preamble, skip};
use crate::alignment::ColumnSpecLayout;
use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

/// Called before the environment-only fast path in `preamble_edits`.
#[expect(
    clippy::too_many_lines,
    reason = "Declaration parsing, validation, and edit construction share one ordered token-preserving pass."
)]
pub(super) fn collect(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let mut plan = RuleEdits::default();
    let settings = &config.config;
    let mode = settings.alignment.column_spec;
    let name = "newcolumntype";
    if mode == ColumnSpecLayout::Preserve
        || !source.contains(r"\newcolumntype")
        || settings.syntax.commands.contains_key(name)
        || settings.arguments.rules.contains_key(name)
        || settings
            .protect
            .commands
            .iter()
            .any(|command| command == name)
        || !settings.syntax.entry_short_verbs.is_empty()
        || settings.syntax.special.iter().any(|rule| rule.verbatim)
    {
        return Ok(plan);
    }
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(settings);
    let model = analysis.model();
    if analysis.has_translation_risk() || analysis.declared_commands().contains(name) {
        return Ok(plan);
    }
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    for token in model.tokens() {
        let Some(("newcolumntype", end)) = token.control(source) else {
            continue;
        };
        let at = token.span.start;
        let line = syntax::line_start(source, at);
        if !source[line..at].trim_matches([' ', '\t']).is_empty()
            || syntax::is_protected(at, &parsed.protected)
            || model
                .conditionals()
                .iter()
                .any(|branch| branch.span.contains(&at))
        {
            continue;
        }
        let arguments = crate::layout::signature_argument_ranges(
            source,
            end..source.len(),
            b"mom".iter().copied(),
        );
        let (id, count, body) = match arguments.as_slice() {
            [id, body] => (id, None, body),
            [id, count, body] => (id, Some(count), body),
            _ => continue,
        };
        if source.as_bytes()[id.start] != b'{'
            || source.as_bytes()[body.start] != b'{'
            || !matches!(&source.as_bytes()[id.start + 1..id.end - 1], [letter] if letter.is_ascii_alphabetic())
            || source[end..body.start].contains('%')
        {
            continue;
        }
        let arity = match count {
            None => 0,
            Some(count) if source.as_bytes()[count.start] == b'[' => {
                let value = source[count.start + 1..count.end - 1].trim();
                let Ok(arity) = value.parse::<u8>() else {
                    continue;
                };
                if arity > 9 {
                    continue;
                }
                arity
            }
            _ => continue,
        };
        let tail = source[body.end..syntax::line_end(source, body.end)].trim();
        if !(tail.is_empty() || tail.starts_with('%'))
            || parsed.protected.iter().any(|range| {
                range.start < body.end
                    && at < range.end
                    && !(arguments
                        .iter()
                        .any(|argument| argument.start == range.start)
                        && arguments.iter().any(|argument| argument.end == range.end))
            })
            || super::has_format_directive(&source[body.clone()])
        {
            continue;
        }
        plan.reads.push(line..body.end);
        if mode == ColumnSpecLayout::Auto
            && !source[line..body.end]
                .lines()
                .any(|line| line.width() > settings.layout.columns)
        {
            continue;
        }
        let text = &source[body.start + 1..body.end - 1];
        let Some(parts) = components(text, arity) else {
            continue;
        };
        if parts.len() < 2 {
            continue;
        }
        let base = &source[line..at];
        let unit = settings.indent.unit("mandatory-argument", "argument");
        if settings.indent.maximum.is_some_and(|maximum| {
            crate::wrap::display_width(&format!("{base}{unit}"), 0, settings.indent.width) > maximum
        }) {
            continue;
        }
        let replacement =
            render_preamble(text, &parts, PreambleBoundary::Braces, newline, base, &unit);
        if replacement != text {
            plan.edits
                .replace(body.start + 1..body.end - 1, replacement);
        }
    }
    Ok(plan)
}

fn components(source: &str, arity: u8) -> Option<Vec<Range<usize>>> {
    // Validate the bounded column grammar without interpreting width or hook bodies.
    parse(source, &DeclaredTypes::default())?;
    let mut cursor = 0;
    while cursor < source.len() {
        match source.as_bytes()[cursor] {
            b'%' => cursor = super::comment_end(source, cursor),
            b'\\' => cursor = syntax::command_at(source, cursor)?.1,
            b'#' => {
                let parameter = *source.as_bytes().get(cursor + 1)?;
                if !(b'1'..=b'0' + arity).contains(&parameter) {
                    return None;
                }
                cursor += 2;
            }
            _ => cursor += source[cursor..].chars().next()?.len_utf8(),
        }
    }
    let mut parts = Vec::new();
    cursor = skip(source, 0);
    while cursor < source.len() {
        let start = cursor;
        let kind = source.as_bytes()[cursor];
        cursor += 1;
        let arguments = match kind {
            b'>' | b'<' | b'@' | b'!' | b'p' | b'm' | b'b' => 1,
            b'*' | b'w' | b'W' => 2,
            b'D' => 3,
            b'l' | b'c' | b'r' | b'|' => 0,
            _ => return None,
        };
        for _ in 0..arguments {
            cursor = skip(source, cursor);
            cursor = group(source, cursor, b'{', b'}')?.end + 1;
        }
        parts.push(start..cursor);
        cursor = skip(source, cursor);
    }
    Some(parts)
}
