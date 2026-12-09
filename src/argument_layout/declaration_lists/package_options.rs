//! One-line package declarations whose option reader trims top-level comma separators.

use crate::{CompiledConfig, packages, source_analysis::SourceAnalysis, syntax};
use std::ops::Range;

pub(super) fn package(name: &str) -> Option<&'static str> {
    Some(match name {
        "lstdefinestyle" => "listings",
        "sisetup" => "siunitx",
        "declaretheorem" => "thmtools",
        "newacronym" => "glossaries",
        _ => return None,
    })
}

pub(super) fn is_active(source: &str, config: &CompiledConfig) -> bool {
    config.config.arguments.split_commas
        && (config.config.arguments.mode == "expand" || config.config.wrap.mode != "preserve")
        && [
            r"\lstdefinestyle",
            r"\sisetup",
            r"\declaretheorem",
            r"\newacronym",
        ]
        .iter()
        .any(|key| source.contains(key))
}

pub(super) fn format(
    source: &str,
    token: &syntax::LayoutToken,
    groups: &[Range<usize>],
    protected: &[Range<usize>],
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> Option<(Range<usize>, String)> {
    let at = token.span.start;
    let name = &source[at + 1..token.span.end];
    let settings = &config.config;
    let last = groups.last()?;
    let line_start = syntax::line_start(source, at);
    let line = &source[at..syntax::line_end(source, at)];
    let width = |text: &str| super::super::column(text, settings.indent.width);
    if !settings.arguments.split_commas
        || !settings.breaks.enabled
        || settings.arguments.mode != "expand"
            && (settings.wrap.mode == "preserve"
                || width(&source[line_start..last.end]) <= settings.wrap.columns)
        || last.end > at + line.trim_end_matches(['\r', '\n']).len()
        || !super::super::repeated::known_call(
            source,
            at,
            name,
            package(name)?,
            config,
            analysis,
            protected,
        )
        || !settings.syntax.entry_short_verbs.is_empty()
        || settings.syntax.special.iter().any(|rule| rule.verbatim)
        || source[at..last.end].contains(['%', '#', '^'])
    {
        return None;
    }
    let brace = |group: &Range<usize>| source.as_bytes()[group.start] == b'{';
    let target = match (name, groups) {
        ("lstdefinestyle", [id, keys]) if brace(id) && brace(keys) => keys,
        ("sisetup", [keys]) if brace(keys) => keys,
        ("declaretheorem", [keys, id]) if !brace(keys) && brace(id) => {
            if source[crate::trivia::skip(source, id.end)..].starts_with('[') {
                return None;
            }
            keys
        }
        ("newacronym", [keys, id, short, long])
            if !brace(keys) && brace(id) && brace(short) && brace(long) =>
        {
            keys
        }
        _ => return None,
    };
    let first = protected.partition_point(|span| span.end <= at);
    if !protected[first..]
        .iter()
        .take_while(|span| span.start < last.end)
        .all(|span| {
            // The protection index merges adjacent package-owned argument spans.
            groups.iter().any(|group| group.start == span.start)
                && groups.iter().any(|group| group.end == span.end)
        })
    {
        return None;
    }
    let tail = source[last.end..syntax::line_end(source, last.end)].trim();
    if !(tail.is_empty() || tail.starts_with('%')) {
        return None;
    }
    let prefix = &source[line_start..at];
    let newline = if line.ends_with("\r\n") { "\r\n" } else { "\n" };
    let kind = if brace(target) {
        "mandatory-argument"
    } else {
        "optional-argument"
    };
    if settings.indent.maximum.is_some_and(|max| {
        width(&format!(
            "{prefix}{}",
            settings.indent.unit(kind, "argument")
        )) > max
    }) || !literal_entries(name, &source[target.start + 1..target.end - 1])
    {
        return None;
    }
    let text = super::super::format_key_entries(source, target.clone(), config, newline)?;
    Some((target.clone(), text))
}

fn literal_entries(name: &str, body: &str) -> bool {
    let entries = packages::keys::definition_entries(body);
    entries.len() >= 2
        && entries.into_iter().all(|range| {
            let field = body[range].trim_matches([' ', '\t']);
            let field = field.strip_suffix(',').unwrap_or(field);
            let Some((key, value)) = field.split_once('=') else {
                return false;
            };
            let key = key.trim_end_matches([' ', '\t']);
            let value = value.trim_matches([' ', '\t']);
            if !super::super::declaration_records::literal_glossary_key(key)
                || value.is_empty()
                || name == "lstdefinestyle" && !super::simple_listing_option(key)
            {
                return false;
            }
            // listings font selectors are common literal style values. Other control
            // sequences may invoke a custom reader or introduce an active delimiter.
            if name == "lstdefinestyle"
                && key.ends_with("style")
                && matches!(
                    value,
                    r"\ttfamily" | r"\bfseries" | r"\itshape" | r"\sffamily"
                )
            {
                return true;
            }
            value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" \t{},.-+:*/".contains(&b))
        })
}
