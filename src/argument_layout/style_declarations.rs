//! Width-sensitive layout for standalone microtype and csquotes declarations.

use super::command_rules::{PackageCalls, operand_protection, package_rules};
use super::{ArgumentsMode, column, punctuation};
use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::wrap::WrapMode;
use crate::{CompiledConfig, FormatError, syntax};
use std::ops::Range;

enum Style {
    Protrusion,
    Quotes,
}

package_rules! {
    declaration, has_declaration, Style;
    "SetProtrusion" => ("microtype", "gg", Style::Protrusion),
    "DeclareQuoteStyle" => ("csquotes", "oggggg", Style::Quotes),
}

pub(super) fn collect_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let settings = &config.config;
    let mut plan = RuleEdits::default();
    let expand = settings.arguments.mode == ArgumentsMode::Expand;
    if !settings.breaks.enabled
        || settings.breaks.categories.contains_key("command")
        || settings.arguments.mode == ArgumentsMode::Preserve
        || !expand && matches!(settings.wrap.mode, WrapMode::Preserve | WrapMode::Unwrap)
        || !has_declaration(source)
    {
        return Ok(plan);
    }
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(settings);
    let calls = PackageCalls {
        source,
        config,
        analysis: &analysis,
        protected: &parsed.protected,
    };
    let indent = &settings.indent;
    let unit = indent.unit("mandatory-argument", "argument");
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    for control in parsed.controls(&analysis) {
        let Some(rule) = declaration(control.name) else {
            continue;
        };
        let at = control.token.span.start;
        if control.depth != 0
            || settings.arguments.rules.contains_key(rule.command)
            || settings.breaks.rules.contains_key(rule.command)
            || matches!(rule.kind, Style::Protrusion) && !settings.arguments.split_commas
            || !calls.standalone(at, rule.command, rule.package)
        {
            continue;
        }
        let start = syntax::line_start(source, at);
        let end = syntax::line_end(source, at);
        plan.reads.push(start..end);
        let line = source[start..end].trim_end_matches([' ', '\t', '\r', '\n']);
        if line.contains(['%', '#'])
            || !expand && column(line, indent.width) <= settings.layout.columns
        {
            continue;
        }
        let finish = start + line.len();
        let groups = crate::layout::signature_argument_ranges(
            source,
            control.end..finish,
            rule.signature.bytes(),
        );
        if groups.last().is_none_or(|group| group.end != finish)
            || !operand_protection(calls.protected, &groups, at..finish)
        {
            continue;
        }
        let base = &source[start..at];
        let prefix = format!("{base}{unit}");
        let extra = match rule.kind {
            Style::Protrusion => 3,
            Style::Quotes => 0,
        };
        if indent
            .maximum
            .is_some_and(|max| column(&prefix, indent.width) + extra > max)
        {
            continue;
        }
        let continuation = format!("{newline}{prefix}");
        match rule.kind {
            Style::Quotes => quote_pairs(source, &groups, &continuation, &mut plan),
            Style::Protrusion => {
                let [fonts, characters] = groups.as_slice() else {
                    continue;
                };
                let align = settings.align_equals();
                let (Some(filters), Some(pairs)) = (
                    assignments(&source[fonts.clone()], false),
                    assignments(&source[characters.clone()], true),
                ) else {
                    continue;
                };
                if filters.len() == 1 && pairs.len() == 1 {
                    continue;
                }
                let mut output = String::new();
                for rows in [filters, pairs] {
                    append_group(&mut output, &rows, &continuation, align);
                }
                plan.edits.replace(control.end..finish, output);
            }
        }
    }
    Ok(plan)
}

fn quote_pairs(source: &str, groups: &[Range<usize>], continuation: &str, plan: &mut RuleEdits) {
    let mandatory = if source.as_bytes()[groups[0].start] == b'[' {
        &groups[1..]
    } else {
        groups
    };
    let [name, outer_open, outer_close, inner_open, inner_close] = mandatory else {
        return;
    };
    for (left, right, gap) in [
        (name, outer_open, continuation),
        (outer_open, outer_close, ""),
        (outer_close, inner_open, continuation),
        (inner_open, inner_close, ""),
    ] {
        if left.end != right.start || !gap.is_empty() {
            plan.edits.replace(left.end..right.start, gap.to_owned());
        }
    }
}

fn assignments(group: &str, characters: bool) -> Option<Vec<(&str, &str)>> {
    let body = &group[1..group.len() - 1];
    let marks = punctuation(body, 0..body.len(), &[])?;
    let mut rows = Vec::new();
    let mut start = 0;
    let mut equals = None;
    for (end, mark) in marks.points.into_iter().chain([(body.len(), b',')]) {
        if mark == b'=' {
            if equals.replace(end).is_some() {
                return None;
            }
            continue;
        }
        let split = equals.take()?;
        let key = body[start..split].trim_matches([' ', '\t']);
        let value = body[split + 1..end].trim_matches([' ', '\t']);
        if characters {
            if !character_pair(key, value) {
                return None;
            }
        } else if key.is_empty()
            || !key.bytes().all(|byte| byte.is_ascii_alphabetic())
            || value.is_empty()
            || value.contains(['\\', '$', '~', '&'])
        {
            return None;
        }
        rows.push((key, value));
        start = end + 1;
    }
    Some(rows)
}

fn character_pair(key: &str, value: &str) -> bool {
    let literal = key.chars().count() == 1 && !key.contains(['\\', '$', '~', '&']);
    let control = key.starts_with('\\')
        && syntax::command_at(key, 0).is_some_and(|(name, end)| {
            end == key.len() && !matches!(name, "csname" | "expandafter" | "the" | "number")
        });
    let Some(pair) = value
        .strip_prefix('{')
        .and_then(|body| body.strip_suffix('}'))
        .and_then(|body| body.split_once(','))
    else {
        return false;
    };
    (literal || control)
        && <[_; 2]>::from(pair).iter().all(|slot| {
            let number = slot.trim_matches([' ', '\t']);
            number.is_empty() || number.parse::<i32>().is_ok()
        })
}

fn append_group(output: &mut String, rows: &[(&str, &str)], continuation: &str, align: bool) {
    let width = if align {
        rows.iter()
            .map(|(key, _)| column(key, 1))
            .max()
            .unwrap_or(0)
    } else {
        0
    };
    for (index, &(key, value)) in rows.iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        output.push_str(continuation);
        output.push_str(if index == 0 { " { " } else { "   " });
        output.push_str(key);
        output.extend(std::iter::repeat_n(
            ' ',
            width.saturating_sub(column(key, 1)),
        ));
        output.push_str(" = ");
        output.push_str(value);
    }
    output.push_str(" }");
}
