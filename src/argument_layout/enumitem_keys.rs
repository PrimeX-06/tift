//! Paired list hooks are stored commands, not a live environment in the key list.

use super::{ArgumentsMode, column, command_rules::PackageCalls, punctuation, trim_region};
use crate::edit_plan::EditPlan;
use crate::parse_context::ParsedText;
use crate::source_analysis::SourceAnalysis;
use crate::{CompiledConfig, syntax};
use std::collections::HashSet;
use std::ops::Range;

const COMMAND: &str = "SetEnumitemKey";

pub fn layout(
    source: &str,
    config: &CompiledConfig,
    parsed: &ParsedText,
    analysis: &SourceAnalysis<'_>,
    edits: &mut EditPlan<'_>,
) -> HashSet<usize> {
    let mut hooks = HashSet::new();
    let settings = &config.config;
    if !source.contains(COMMAND)
        || settings.arguments.rules.contains_key(COMMAND)
        || settings.breaks.rules.contains_key(COMMAND)
    {
        return hooks;
    }
    let calls = PackageCalls {
        source,
        config,
        analysis,
        protected: &parsed.protected,
    };
    for control in parsed.controls(analysis) {
        let at = control.token.span.start;
        if control.name != COMMAND
            || control.depth != 0
            || !calls.standalone(at, COMMAND, "enumitem")
        {
            continue;
        }
        let groups = crate::layout::signature_argument_ranges(
            source,
            control.end..source.len(),
            "gg".bytes(),
        );
        let [key, options] = groups.as_slice() else {
            continue;
        };
        let start = syntax::line_start(source, at);
        let end = syntax::line_end(source, options.end);
        if !source[options.end..end].trim().is_empty()
            || source[control.end..options.end].contains(['%', '#', '^'])
            || source[key.start..key.end].contains('\\')
            || syntax::overlaps(options, &parsed.protected)
        {
            continue;
        }
        let body = options.start + 1..options.end - 1;
        let Some((begin, rows)) = hook_rows(source, body.clone()) else {
            continue;
        };
        hooks.insert(begin);
        let arguments = &settings.arguments;
        let line = source[start..end].trim_end();
        if arguments.mode == ArgumentsMode::Preserve
            || !arguments.split_commas
            || arguments.mode == ArgumentsMode::Auto
                && !line.contains('\n')
                && (matches!(
                    settings.wrap.mode,
                    crate::wrap::WrapMode::Preserve | crate::wrap::WrapMode::Unwrap
                ) || column(line, settings.indent.width) <= settings.layout.columns)
        {
            continue;
        }
        let width = if settings.align_equals() {
            rows.iter()
                .map(|(key, _)| key.len())
                .max()
                .unwrap_or_default()
        } else {
            0
        };
        let base = &source[start..at];
        let unit = settings.indent.unit("mandatory-argument", "argument");
        if settings.indent.maximum.is_some_and(|max| {
            column(base, settings.indent.width) + column(&unit, settings.indent.width) > max
        }) {
            continue;
        }
        let newline = if source[start..end].contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let result = rows
            .iter()
            .map(|(key, value)| format!("{newline}{base}{unit}{key:width$} = {value}"))
            .collect::<Vec<_>>()
            .join(",");
        if source[body.clone()] != result {
            edits.replace(body, result);
        }
    }
    hooks
}

fn hook_rows(source: &str, body: Range<usize>) -> Option<(usize, Vec<(&str, &str)>)> {
    let mut rows = Vec::new();
    let mut begin = None;
    let mut end = None;
    let mut start = body.start;
    let mut equals = None;
    let marks = punctuation(source, body.clone(), &[])?;
    for (pos, mark) in marks.points.into_iter().chain([(body.end, b',')]) {
        if mark == b'=' {
            if equals.replace(pos).is_some() {
                return None;
            }
            continue;
        }
        let split = equals.take()?;
        let key = &source[trim_region(source, start..split)];
        let range = trim_region(source, split + 1..pos);
        let value = &source[range.clone()];
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphabetic())
            || value.is_empty()
            || value.contains('\n')
        {
            return None;
        }
        match key {
            "before" if begin.is_none() => {
                let offset = value.find(r"\begin{")?;
                let (name, true, _) = syntax::env_at(value, offset)? else {
                    return None;
                };
                if !name.bytes().all(|b| b.is_ascii_alphabetic() || b == b'*') || name.is_empty() {
                    return None;
                }
                begin = Some((range.start + offset, name));
            }
            "after" if end.is_none() => {
                let (name, false, finish) = syntax::env_at(value, 0)? else {
                    return None;
                };
                if finish != value.len() {
                    return None;
                }
                end = Some(name);
            }
            "before" | "after" => return None,
            _ => {}
        }
        rows.push((key, value));
        start = pos + 1;
    }
    let (at, name) = begin?;
    (end? == name).then_some((at, rows))
}
