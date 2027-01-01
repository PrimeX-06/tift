//! Wrapping of plain-text captions in `listings` file input commands.

use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::source_model::{RuleMeaning, RuleOrigin};
use crate::{CompiledConfig, FormatError, layout, syntax};
use std::ops::Range;

#[expect(
    clippy::too_many_lines,
    reason = "Caption edits share invocation guards and a single non-overlapping option-list edit plan."
)]
pub(super) fn edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let wrap = &config.config.wrap;
    if !matches!(
        wrap.mode,
        crate::wrap::WrapMode::Wrap | crate::wrap::WrapMode::Stable | crate::wrap::WrapMode::Rewrap
    ) || config.config.arguments.mode == crate::argument_layout::ArgumentsMode::Preserve
        || !config.config.protect.dynamic_catcodes
        || config.config.syntax.command_pattern.is_some()
        || config.config.syntax.environment_pattern.is_some()
        || config.config.syntax.condition_pattern.is_some()
        || config.config.syntax.item_pattern.is_some()
        || config.config.syntax.argument_between.is_some()
        || !config.config.syntax.special.is_empty()
        || config
            .config
            .arguments
            .rules
            .contains_key("lstinputlisting")
        || config
            .config
            .syntax
            .commands
            .contains_key("lstinputlisting")
        || wrap.text_commands.is_some() && !config.text.text_commands.contains("caption")
        || config
            .config
            .syntax
            .headings
            .contains_key("lstinputlisting")
        || config
            .config
            .syntax
            .items
            .iter()
            .any(|name| name == "lstinputlisting")
        || config
            .config
            .syntax
            .conditions
            .iter()
            .any(|name| name == "lstinputlisting")
    {
        return Ok(RuleEdits::default());
    }

    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let model = analysis.model();
    let mut result = RuleEdits::default();
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    for token in model.tokens() {
        let Some((name, end)) = token.control(source) else {
            continue;
        };
        let at = token.span.start;
        if name != "lstinputlisting"
            || config
                .config
                .protect
                .commands
                .iter()
                .any(|protected| protected == name)
            || model
                .invocation_rule(at)
                .map(|rule| (&rule.name, rule.origin, &rule.meaning))
                .or_else(|| {
                    model
                        .resolved_rule(name)
                        .map(|rule| (&rule.name, rule.origin, &rule.meaning))
                })
                .is_none_or(|(rule_name, origin, meaning)| {
                    rule_name != name
                        || origin != RuleOrigin::Builtin
                        || !matches!(meaning, RuleMeaning::Arguments(_))
                })
            || !model.invocation_context_at(at).has_package("listings")
            || model
                .conditionals()
                .iter()
                .any(|condition| condition.span.contains(&at))
            || model
                .declarations()
                .iter()
                .any(|declaration| declaration.span.contains(&at))
            || model
                .environment_declarations()
                .iter()
                .any(|declaration| declaration.span.contains(&at))
        {
            continue;
        }

        let args = layout::signature_argument_ranges(source, end..source.len(), "om".bytes());
        let [options, filename] = args.as_slice() else {
            continue;
        };
        if !source[options.clone()].starts_with('[') || !source[filename.clone()].starts_with('{') {
            continue;
        }

        let call = at..filename.end;
        // Built-in option data and filenames can be opaque operands. User
        // regions covering the command and stored macro operands still win.
        let operand_only = |ranges: &[Range<usize>]| {
            ranges
                .iter()
                .filter(|span| span.start < call.end && call.start < span.end)
                .all(|span| {
                    span == options
                        || span == filename
                        || (span.start == options.start + 1 && span.end == options.end - 1)
                        || (filename.start <= span.start && span.end <= filename.end)
                        || (span.start == options.start && span.end == filename.end)
                })
        };
        if !operand_only(&parsed.protected)
            || !operand_only(model.lexical_protection())
            || !operand_only(model.opaque_ranges())
            || syntax::overlaps(&call, model.stored_argument_ranges())
        {
            continue;
        }

        let Some(caption) = caption_value(source, options.clone()) else {
            continue;
        };
        if !super::plain_prose_body(&source[caption.clone()]) {
            continue;
        }
        let line_start = syntax::line_start(source, at);
        let line_end = syntax::line_end(source, filename.end);
        let line = &source[line_start..line_end];
        let over_width = line.lines().any(|line| {
            super::display_width(line, 0, config.config.indent.width) > config.config.layout.columns
        });
        result.reads.push(line_start..line_end);
        if !over_width {
            continue;
        }

        let base_indent = &source[line_start..at];
        if !base_indent.bytes().all(|byte| matches!(byte, b' ' | b'\t')) {
            continue;
        }
        let unit = config.config.indent.unit("optional-argument", "argument");
        let inner = format!("{base_indent}{unit}");
        let continuation = format!("{inner}{unit}");
        if config.config.indent.maximum.is_some_and(|maximum| {
            super::display_width(&continuation, 0, config.config.indent.width) > maximum
        }) {
            continue;
        }
        let Some(entries) = top_level_entries(source, options.start + 1..options.end - 1) else {
            continue;
        };
        let declared = analysis.declared_commands();
        let context = super::ArgumentSource {
            source,
            config,
            declared,
        };
        let mut scratch = super::ProseScratch::default();
        let mut replacement = String::new();
        for entry in entries {
            let comma = source.as_bytes().get(entry.end) == Some(&b',');
            let entry = trim_range(source, entry);
            if entry.is_empty() {
                continue;
            }
            replacement.push_str(newline);
            replacement.push_str(&inner);
            if entry.start <= caption.start && caption.end <= entry.end {
                let prefix = format!("{inner}{}", &source[entry.start..caption.start]);
                replacement.push_str(&source[entry.start..caption.start]);
                replacement.push_str(&super::wrap_text_argument(
                    &context,
                    caption.clone(),
                    &prefix,
                    &continuation,
                    "listing caption",
                    &mut scratch,
                ));
                replacement.push_str(&source[caption.end..entry.end]);
            } else {
                replacement.push_str(&source[entry.clone()]);
            }
            if comma {
                replacement.push(',');
            }
        }
        replacement.push_str(newline);
        replacement.push_str(base_indent);
        if replacement != source[options.start + 1..options.end - 1] {
            result
                .edits
                .replace(options.start + 1..options.end - 1, replacement);
        }
    }

    Ok(result)
}

fn caption_value(source: &str, options: Range<usize>) -> Option<Range<usize>> {
    let inner = options.start + 1..options.end.checked_sub(1)?;
    let mut found = None;
    for entry in top_level_entries(source, inner)? {
        let entry = trim_range(source, entry);
        if entry.is_empty() {
            continue;
        }
        let Some(equal) = top_level_equal(source, entry.clone()) else {
            // Bare boolean keys are valid listings options.
            if source[entry.clone()].trim() == "caption" {
                return None;
            }
            continue;
        };
        let key = source[entry.start..equal].trim();
        if key != "caption" {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let value = trim_range(source, equal + 1..entry.end);
        if value.is_empty() {
            return None;
        }
        let span = if source.as_bytes()[value.start] == b'{' {
            let end = syntax::balanced_end(source, value.start, b'{', b'}')?;
            if end != value.end {
                return None;
            }
            value.start + 1..end - 1
        } else {
            value
        };
        if span.is_empty() {
            return None;
        }
        found = Some(span);
    }
    found
}

fn top_level_entries(source: &str, range: Range<usize>) -> Option<Vec<Range<usize>>> {
    let mut entries = Vec::new();
    let mut start = range.start;
    let mut cursor = start;
    let mut braces = 0usize;
    let mut parentheses = 0usize;
    let mut brackets = 0usize;
    while cursor < range.end {
        match source.as_bytes()[cursor] {
            b'%' => return None,
            b'\\' => {
                let (_, end) = syntax::command_at(source, cursor)?;
                if end > range.end {
                    return None;
                }
                cursor = end;
                continue;
            }
            b'{' => braces += 1,
            b'}' => braces = braces.checked_sub(1)?,
            b'(' if braces == 0 => parentheses += 1,
            b')' if braces == 0 => parentheses = parentheses.checked_sub(1)?,
            b'[' if braces == 0 => brackets += 1,
            b']' if braces == 0 => brackets = brackets.checked_sub(1)?,
            b',' if braces == 0 && parentheses == 0 && brackets == 0 => {
                entries.push(start..cursor);
                start = cursor + 1;
            }
            _ => (),
        }
        cursor += source[cursor..].chars().next()?.len_utf8();
    }
    if braces != 0 || parentheses != 0 || brackets != 0 {
        return None;
    }
    entries.push(start..range.end);
    Some(entries)
}

fn top_level_equal(source: &str, range: Range<usize>) -> Option<usize> {
    let mut cursor = range.start;
    let mut braces = 0usize;
    let mut parentheses = 0usize;
    let mut brackets = 0usize;
    let mut found = None;
    while cursor < range.end {
        match source.as_bytes()[cursor] {
            b'%' => return None,
            b'\\' => {
                let (_, end) = syntax::command_at(source, cursor)?;
                if end > range.end {
                    return None;
                }
                cursor = end;
                continue;
            }
            b'{' => braces += 1,
            b'}' => braces = braces.checked_sub(1)?,
            b'(' if braces == 0 => parentheses += 1,
            b')' if braces == 0 => parentheses = parentheses.checked_sub(1)?,
            b'[' if braces == 0 => brackets += 1,
            b']' if braces == 0 => brackets = brackets.checked_sub(1)?,
            b'=' if braces == 0
                && parentheses == 0
                && brackets == 0
                && found.replace(cursor).is_some() =>
            {
                return None;
            }
            b'=' if braces == 0 && parentheses == 0 && brackets == 0 => found = Some(cursor),
            _ => (),
        }
        cursor += source[cursor..].chars().next()?.len_utf8();
    }
    (braces == 0 && parentheses == 0 && brackets == 0).then_some(found?)
}

fn trim_range(source: &str, range: Range<usize>) -> Range<usize> {
    let text = &source[range.clone()];
    let left = text.len() - text.trim_start_matches(char::is_whitespace).len();
    let right = text.trim_end_matches(char::is_whitespace).len();
    range.start + left..range.start + right.max(left)
}
