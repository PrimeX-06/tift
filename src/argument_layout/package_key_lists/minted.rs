//! Comma-boundary layout for known minted options, outside literal code.

use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, packages, syntax};
use std::ops::Range;

pub(super) fn is_active(source: &str) -> bool {
    [r"\inputminted", r"\setminted", r"\newmint"]
        .iter()
        .any(|name| source.contains(name))
}

pub(super) fn allowed_key(key: &str, value: Option<&str>) -> bool {
    match key {
        "gobble" => value.is_some_and(|count| {
            !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit())
        }),
        "linenos" | "breaklines" | "breakanywhere" | "autogobble" | "fontsize"
        | "baselinestretch" | "numbersep" | "frame" | "tabsize" | "fontfamily" | "numbers"
        | "firstline" | "lastline" | "firstnumber" | "samepage" | "showspaces" | "showtabs"
        | "xleftmargin" | "xrightmargin" => true,
        _ => false,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Minted signatures, safety checks, and option rendering form one coordinated rewrite."
)]
pub(super) fn edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Vec<(Range<usize>, String)>, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let mut edits = Vec::new();
    if !config.config.breaks.enabled
        || !config.config.syntax.entry_short_verbs.is_empty()
        || config
            .config
            .syntax
            .special
            .iter()
            .any(|rule| rule.verbatim)
    {
        return Ok(edits);
    }
    let commands = parsed
        .controls(&analysis)
        .map(|control| (control.token.span.start, control.name, control.end, None));
    let factories = parsed.protected.iter().filter_map(|span| {
        let (name, end) = syntax::command_at(source, span.start)?;
        matches!(name, "newminted" | "newmint" | "newmintinline").then_some((
            span.start,
            name,
            end,
            Some(span.end),
        ))
    });
    for (at, name, end, factory_end) in commands.chain(factories) {
        let signature = match name {
            "inputminted" => "omm",
            "setminted" | "setmintedinline" => "om",
            "newminted" | "newmint" | "newmintinline" | "newmintedfile" => "ogg",
            _ => continue,
        };
        if config.config.arguments.rules.contains_key(name)
            || !super::super::repeated::known_call(
                source,
                at,
                name,
                "minted",
                config,
                &analysis,
                if factory_end.is_some() {
                    &[]
                } else {
                    &parsed.protected
                },
            )
        {
            continue;
        }
        let groups =
            crate::layout::signature_argument_ranges(source, end..source.len(), signature.bytes());
        let target = match (name, groups.as_slice()) {
            (_, [.., language, options])
                if signature == "ogg"
                    && source.as_bytes()[language.start] == b'{'
                    && !source[end..options.start].contains('\\') =>
            {
                options
            }
            ("inputminted", [options, language, file])
                if source.as_bytes()[options.start] == b'['
                    && source.as_bytes()[language.start] == b'{'
                    && source.as_bytes()[file.start] == b'{' =>
            {
                options
            }
            ("setminted" | "setmintedinline", [options])
                if source.as_bytes()[options.start] == b'{' =>
            {
                options
            }
            ("setminted" | "setmintedinline", [language, options])
                if source.as_bytes()[language.start] == b'['
                    && source.as_bytes()[options.start] == b'{' =>
            {
                options
            }
            _ => continue,
        };
        if parsed.protected.iter().any(|span| {
            span.start < target.end
                && target.start < span.end
                && (span.start > target.start || span.end < target.end)
        }) {
            continue;
        }
        let last = groups.last().expect("complete minted header");
        if factory_end.is_some_and(|finish| finish != last.end)
            || source[end..last.end].contains(['%', '#', '^'])
        {
            continue;
        }
        let start = syntax::line_start(source, at);
        if config.config.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
            && !source[target.clone()].contains('\n')
            && super::super::column(&source[start..last.end], config.config.indent.width)
                <= config.config.layout.columns
        {
            continue;
        }
        let body = &source[target.start + 1..target.end - 1];
        let entries = packages::keys::definition_entries(body);
        if entries.len() < 2
            || !entries.iter().all(|range| {
                let field = body[range.clone()].trim().trim_end_matches(',').trim();
                let (key, value) = field.split_once('=').map_or((field, None), |(key, value)| {
                    (key.trim(), Some(value.trim()))
                });
                if !allowed_key(key, value) {
                    return false;
                }
                value.is_none_or(|value| {
                    if key == "fontsize" && value.starts_with('\\') {
                        let Some((selector, finish)) = syntax::command_at(value, 0) else {
                            return false;
                        };
                        finish == value.len()
                            && matches!(
                                selector,
                                "tiny"
                                    | "scriptsize"
                                    | "footnotesize"
                                    | "small"
                                    | "normalsize"
                                    | "large"
                                    | "Large"
                                    | "LARGE"
                                    | "huge"
                                    | "Huge"
                            )
                            && !analysis.declared_commands().contains(selector)
                            && !config.config.syntax.commands.contains_key(selector)
                            && !config
                                .config
                                .protect
                                .commands
                                .iter()
                                .any(|name| name == selector)
                    } else {
                        !value.is_empty()
                            && value
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b" .+-".contains(&b))
                    }
                })
            })
        {
            continue;
        }
        let base = &source[start..at];
        let kind = if source.as_bytes()[target.start] == b'[' {
            "optional-argument"
        } else {
            "mandatory-argument"
        };
        let prefix = format!("{base}{}", config.config.indent.unit(kind, "argument"));
        if config
            .config
            .indent
            .maximum
            .is_some_and(|max| super::super::column(&prefix, config.config.indent.width) > max)
        {
            continue;
        }
        let newline = if source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let mut output = source[target.start..=target.start].to_owned();
        for range in entries {
            output.push_str(newline);
            output.push_str(&prefix);
            output.push_str(body[range].trim());
        }
        output.push_str(newline);
        output.push_str(base);
        output.push_str(&source[target.end - 1..target.end]);
        if output != source[target.clone()] {
            edits.push((target.clone(), output));
        }
    }
    Ok(edits)
}
