//! Literal PGF namespace runs shared by rendering, padding and indentation.

use super::{Settings, protected_at, settings, trim_region};
use crate::source_analysis::SourceAnalysis;
use crate::source_model::RuleOrigin;
use crate::{CompiledConfig, trivia};
use std::ops::Range;

pub(super) struct Entry {
    pub(super) span: Range<usize>,
    pub(super) namespace: Option<usize>,
    pub(super) axis: usize,
}

/// Scan only the direct entries of one brace-delimited key list. A handler,
/// macro key, relative .cd or ordinary absolute key ends a relative run. Values
/// are opaque: punctuation in their nested groups is never a namespace marker.
pub(super) fn entries(source: &str) -> Option<Vec<Entry>> {
    if !source.starts_with('{') || !source.ends_with('}') {
        return None;
    }
    let body = 1..source.len() - 1;
    let parsed = super::scan_punctuation(source, body.clone(), &[], true)?;
    let mut output = Vec::new();
    let mut start = body.start;
    let mut axis = 0;
    let mut namespace = None;
    let mut saw_namespace = false;
    for end in parsed
        .points
        .iter()
        .filter(|(_, byte)| *byte == b',')
        .map(|(at, _)| at + 1)
        .chain(std::iter::once(body.end))
    {
        let span = trim_region(source, start..end);
        start = end;
        if span.is_empty() {
            continue;
        }
        let text = source[span.clone()].trim_end_matches(',').trim_end();
        let first = parsed.points.partition_point(|(at, _)| *at < span.start);
        let equal = parsed.points[first..]
            .iter()
            .take_while(|(at, _)| *at < span.end)
            .find_map(|&(at, byte)| (byte == b'=').then_some(at));
        let key = equal.map_or(text, |at| source[span.start..at].trim_end());
        let literal = !key.is_empty()
            && key
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '/' | '.' | ':'));
        let absolute_cd = literal
            && equal.is_none()
            && key.starts_with('/')
            && key.ends_with("/.cd")
            && !key[..key.len() - 4].contains("/.")
            && key[..key.len() - 4]
                .split('/')
                .skip(1)
                .all(|part| !part.is_empty() && part != "." && part != "..");
        let ordinary = literal && !key.starts_with(['/', '.']) && !key.contains("/.");
        if absolute_cd {
            axis += 1;
            namespace = Some(axis);
            saw_namespace = true;
            output.push(Entry {
                span,
                namespace: None,
                axis,
            });
        } else if ordinary {
            output.push(Entry {
                span,
                namespace,
                axis,
            });
        } else {
            axis += 1;
            namespace = None;
            output.push(Entry {
                span,
                namespace: None,
                axis,
            });
            axis += 1;
        }
    }
    saw_namespace.then_some(output)
}

pub(super) fn axis(entries: Option<&[Entry]>, key_start: usize) -> usize {
    entries
        .and_then(|entries| {
            entries
                .get(entries.partition_point(|entry| entry.span.end <= key_start))
                .filter(|entry| entry.span.start <= key_start)
        })
        .map_or(0, |entry| entry.axis)
}

pub(super) fn render_indent(
    source: &str,
    group: &Range<usize>,
    expanded: Option<String>,
    namespaces: bool,
    config: &CompiledConfig,
) -> Option<String> {
    if namespaces {
        let text = expanded
            .as_deref()
            .unwrap_or_else(|| &source[group.clone()]);
        if let Some(text) = indent_group(source, group.start, text, config) {
            return Some(text);
        }
    }
    expanded
}

fn indent_group(
    source: &str,
    group_start: usize,
    group: &str,
    config: &CompiledConfig,
) -> Option<String> {
    let entries = entries(group)?;
    let before = source[..group_start].rsplit('\n').next().unwrap_or("");
    let base = &before[..before.len() - before.trim_start_matches([' ', '\t']).len()];
    let unit = config.config.indent.unit("mandatory-argument", "argument");
    let mut edits = crate::edit_plan::EditPlan::new();
    for entry in entries {
        if entry.namespace.is_none() {
            continue;
        }
        let line = group[..entry.span.start].rfind('\n').map_or(0, |at| at + 1);
        if line > 0
            && group[line..entry.span.start]
                .bytes()
                .all(|b| matches!(b, b' ' | b'\t'))
        {
            edits.replace(line..entry.span.start, format!("{base}{unit}{unit}"));
        }
    }
    if edits.is_empty() {
        None
    } else {
        edits.apply_first_wins(group).ok()
    }
}

pub(super) fn eligible(
    token: &crate::lexical_index::SourceToken,
    name: &str,
    options: &Settings,
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> bool {
    let at = token.span.start;
    if name != "pgfkeys"
        || options.argument != 0
        || options.optional_argument.is_some()
        || config.config.syntax.commands.contains_key(name)
        || config.config.protect.commands.iter().any(|key| key == name)
        || analysis.declared_commands().contains(name)
        || analysis
            .model()
            .invocation_rule(at)
            .is_some_and(|rule| rule.origin != RuleOrigin::Builtin)
        || analysis.has_translation_risk()
    {
        return false;
    }
    let context = analysis.model().invocation_context_at(at);
    ["pgf", "tikz", "pgfplots", "pgfkeys"]
        .iter()
        .any(|package| context.has_package(package))
}

/// Absolute byte ranges of consecutive ordinary relative keys after a literal
/// absolute .cd. The caller can add one mandatory-argument indent in each range
/// in both the initial indentation pass and post-argument reindentation.
pub fn namespace_indent_ranges(
    source: &str,
    config: &CompiledConfig,
    parsed: &crate::parse_context::ParsedText,
    analysis: &SourceAnalysis<'_>,
) -> Vec<Range<usize>> {
    let protected = &parsed.protected;
    let Some(options) = settings("pgfkeys", config) else {
        return Vec::new();
    };
    let mut output: Vec<Range<usize>> = Vec::new();
    for crate::parse_context::Control {
        token, name, end, ..
    } in parsed.controls(analysis)
    {
        if protected_at(token.span.start, protected).is_some()
            || !eligible(token, name, &options, config, analysis)
        {
            continue;
        }
        let start = trivia::skip(source, end);
        if source.as_bytes().get(start) != Some(&b'{') || protected_at(start, protected).is_some() {
            continue;
        }
        let Some(end) = super::group_end(source, start, protected) else {
            continue;
        };
        let Some(entries) = entries(&source[start..end]) else {
            continue;
        };
        let mut previous = None;
        for entry in entries {
            if let Some(namespace) = entry.namespace {
                if previous == Some(namespace) {
                    if let Some(last) = output.last_mut() {
                        last.end = start + entry.span.end;
                    }
                } else {
                    output.push(start + entry.span.start..start + entry.span.end);
                }
            }
            previous = entry.namespace;
        }
    }
    output
}
