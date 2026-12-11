//! Conservative indentation for literal `easylist` ampersand lists.

use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::source_analysis::SourceAnalysis;
use crate::source_model::SourceModel;
use crate::syntax;
use crate::{CompiledConfig, FormatError};
use std::ops::Range;

/// Collects indentation-only edits for statically proven `easylist` lists.
///
/// This intentionally accepts a very small source subset. An unknown command
/// before a list may affect package options or the active character catcode, so
/// it makes the entire candidate ineligible.
pub fn collect_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let mut plan = RuleEdits::default();
    if !config.config.breaks.enabled
        || source.contains("^^")
        || !source.contains(r"\begin{easylist}")
    {
        return Ok(plan);
    }

    // Malformed or incomplete environments must not turn this optional rule
    // into a formatting error for the whole document.
    let parsed = parsing.snapshot(source, true, false)?;
    let Some(tokens) = parsed.tokens.as_deref() else {
        return Ok(plan);
    };
    let analysis = parsed.analysis(&config.config);
    let model = analysis.model();
    let candidates =
        syntax::environment_ranges_with_tokens(source, tokens, &parsed.protected, &config.config);
    let Ok(environments) = candidates else {
        return Ok(plan);
    };

    for environment in environments.iter().filter(|env| env.name == "easylist") {
        let inspected = 0..environment.end.end;
        plan.reads.push(inspected.clone());
        if !eligible_environment(environment, &parsed.protected, model, &analysis, config) {
            continue;
        }
        let Some((load_start, load_end)) = direct_easylist_load(source, environment.begin.start)
        else {
            continue;
        };
        let context = model.invocation_context_at(environment.begin.start);
        if context.possibly_has_package("easylist")
            && context.package_position("easylist") != Some(load_end)
        {
            continue;
        }
        if context.package_position("easylist") != Some(load_end)
            || has_configured_package_import(config)
        {
            continue;
        }
        // The source prefix proof excludes all commands except one optional
        // document class and the document opener; this cross-check rejects a
        // model state imported from a project/configuration context.
        if model
            .invocation_context_at(load_start)
            .possibly_has_package("easylist")
        {
            continue;
        }
        if !safe_regions(&(load_start..environment.end.end), &parsed.protected, model) {
            continue;
        }

        let Some((body_start, base_indent)) = simple_header_and_base(source, environment) else {
            continue;
        };
        if !safe_body(
            source,
            body_start..environment.body.end,
            &parsed.protected,
            model,
        ) {
            continue;
        }
        collect_line_edits(
            source,
            body_start..environment.body.end,
            &base_indent,
            config,
            &mut plan,
        );
    }
    Ok(plan)
}

fn eligible_environment(
    environment: &syntax::Environment,
    protected: &[Range<usize>],
    model: &SourceModel,
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> bool {
    let begin = environment.begin.start;
    !syntax::overlaps(&environment.begin, protected)
        && !syntax::overlaps(&environment.body, protected)
        && !syntax::overlaps(&environment.begin, model.opaque_ranges())
        && !syntax::overlaps(&environment.body, model.opaque_ranges())
        && !syntax::overlaps(&environment.begin, model.stored_argument_ranges())
        && !syntax::overlaps(&environment.body, model.stored_argument_ranges())
        && !syntax::overlaps(&environment.begin, model.lexical_protection())
        && !syntax::overlaps(&environment.body, model.lexical_protection())
        && !model.conditionals().iter().any(|conditional| {
            conditional.span.start < environment.end.end && begin < conditional.span.end
        })
        && !model
            .declarations()
            .iter()
            .any(|decl| decl.span.start < environment.end.end && begin < decl.span.end)
        && !model
            .environment_declarations()
            .iter()
            .any(|decl| decl.span.start < environment.end.end && begin < decl.span.end)
        && !analysis.declared_environments().contains("easylist")
        && !config
            .config
            .syntax
            .environment_arguments
            .contains_key("easylist")
}

/// Proves the only accepted loader prefix and the exact effective option set.
/// The local grammar intentionally rejects every other command/loader.
fn direct_easylist_load(source: &str, environment_at: usize) -> Option<(usize, usize)> {
    let mut cursor = 0;
    let mut found = None;
    while cursor < environment_at {
        cursor = skip_ascii_space(source, cursor, environment_at);
        if cursor == environment_at {
            break;
        }
        if source.as_bytes().get(cursor) != Some(&b'\\') {
            return None;
        }
        let (command, command_end) = syntax::command_at(source, cursor)?;
        match command {
            "usepackage" if found.is_none() => {
                let option_start = skip_ascii_space(source, command_end, environment_at);
                let option_end = syntax::balanced_end(source, option_start, b'[', b']')?;
                if source.get(option_start..option_end)? != "[ampersand]" {
                    return None;
                }
                let name_start = skip_ascii_space(source, option_end, environment_at);
                let name_end = syntax::balanced_end(source, name_start, b'{', b'}')?;
                if source.get(name_start..name_end)? != "{easylist}" {
                    return None;
                }
                found = Some((cursor, name_end));
                cursor = name_end;
            }
            "documentclass" if found.is_none() => {
                let name_start = skip_ascii_space(source, command_end, environment_at);
                if source.as_bytes().get(name_start) == Some(&b'[') {
                    // Class options can forward package options; fail closed.
                    return None;
                }
                let name_end = syntax::balanced_end(source, name_start, b'{', b'}')?;
                if source[name_start + 1..name_end - 1]
                    .bytes()
                    .any(|byte| !(byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)))
                {
                    return None;
                }
                cursor = name_end;
            }
            "begin" if found.is_some() => {
                let brace = skip_ascii_space(source, command_end, environment_at);
                let end = syntax::balanced_end(source, brace, b'{', b'}')?;
                if source.get(brace..end)? != "{document}" {
                    return None;
                }
                cursor = end;
            }
            // In particular this rejects RequirePackage, PassOptionsToPackage,
            // Activate/Deactivate, catcode changes, conditionals and imports.
            _ => return None,
        }
        if cursor > environment_at {
            return None;
        }
    }
    found
}

const fn skip_ascii_space(source: &str, mut at: usize, limit: usize) -> usize {
    while at < limit && matches!(source.as_bytes()[at], b' ' | b'\t' | b'\r' | b'\n') {
        at += 1;
    }
    at
}

const fn has_configured_package_import(config: &CompiledConfig) -> bool {
    !config.config.syntax.package_load_events.is_empty()
        || !config.config.syntax.environment_alias_events.is_empty()
        || !config.config.syntax.command_import_events.is_empty()
}

fn safe_regions(range: &Range<usize>, protected: &[Range<usize>], model: &SourceModel) -> bool {
    !syntax::overlaps(range, protected)
        && !syntax::overlaps(range, model.opaque_ranges())
        && !syntax::overlaps(range, model.stored_argument_ranges())
        && !syntax::overlaps(range, model.lexical_protection())
        && !model.conditionals().iter().any(|conditional| {
            conditional.span.start < range.end && range.start < conditional.span.end
        })
        && !model
            .declarations()
            .iter()
            .any(|decl| decl.span.start < range.end && range.start < decl.span.end)
        && !model
            .environment_declarations()
            .iter()
            .any(|decl| decl.span.start < range.end && range.start < decl.span.end)
}

fn simple_header_and_base(
    source: &str,
    environment: &syntax::Environment,
) -> Option<(usize, String)> {
    let header_start = skip_ascii_space(source, environment.body.start, environment.body.end);
    let header_end = syntax::balanced_end(source, header_start, b'[', b']')?;
    if source.get(header_start..header_end)? != "[enumerate]" {
        return None;
    }
    let body_start = header_end;
    let after_header = &source[body_start..environment.body.end];
    if !after_header.starts_with('\n') && !after_header.starts_with("\r\n") {
        return None;
    }
    let line_start = syntax::line_start(source, environment.begin.start);
    let prefix = &source[line_start..environment.begin.start];
    if !prefix.bytes().all(|byte| matches!(byte, b' ' | b'\t')) {
        return None;
    }
    Some((body_start, prefix.to_owned()))
}

fn safe_body(
    source: &str,
    body: Range<usize>,
    protected: &[Range<usize>],
    model: &SourceModel,
) -> bool {
    if !safe_regions(&body, protected, model) {
        return false;
    }
    let bytes = source.as_bytes();
    let mut line_start = body.start;
    while line_start < body.end {
        let line_end = source[line_start..body.end]
            .find('\n')
            .map_or(body.end, |offset| line_start + offset);
        let mut content_end = line_end;
        if content_end > line_start && bytes[content_end - 1] == b'\r' {
            content_end -= 1;
        }
        let line = &source[line_start..content_end];
        let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
        let content = &line[indent_len..];
        if !content.is_empty() {
            let mark_len = content.bytes().take_while(|&byte| byte == b'&').count();
            if !(1..=10).contains(&mark_len)
                || !content
                    .as_bytes()
                    .get(mark_len)
                    .is_some_and(u8::is_ascii_whitespace)
                || content[mark_len..].chars().any(|ch| {
                    matches!(
                        ch,
                        '\\' | '%' | '$' | '{' | '}' | '[' | ']' | '&' | '#' | '^' | '_'
                    ) || ch.is_control()
                })
            {
                return false;
            }
        }
        line_start = if line_end < body.end {
            line_end + 1
        } else {
            body.end
        };
    }
    true
}

fn collect_line_edits(
    source: &str,
    body: Range<usize>,
    base_indent: &str,
    config: &CompiledConfig,
    plan: &mut RuleEdits,
) {
    let unit = config.config.indent.unit("environment", "easylist");
    if unit.is_empty() {
        return;
    }
    let maximum = config.config.indent.maximum.unwrap_or(usize::MAX);
    let mut line_start = body.start;
    while line_start < body.end {
        let line_end = source[line_start..body.end]
            .find('\n')
            .map_or(body.end, |offset| line_start + offset);
        let line = source[line_start..line_end].trim_end_matches('\r');
        let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
        let content = &line[indent_len..];
        if !content.is_empty() {
            let depth = content.bytes().take_while(|&byte| byte == b'&').count();
            let mut target = base_indent.to_owned();
            target.push_str(&unit.repeat(depth));
            let mut width = 0;
            if let Some(byte_end) = target.char_indices().find_map(|(index, character)| {
                width += if character == '\t' {
                    config.config.indent.width
                } else {
                    1
                };
                (width > maximum).then_some(index)
            }) {
                target.truncate(byte_end);
            }
            let range = line_start..line_start + indent_len;
            if source[range.clone()] != target {
                plan.edits.replace(range, target);
            }
        }
        line_start = if line_end < body.end {
            line_end + 1
        } else {
            body.end
        };
    }
}
