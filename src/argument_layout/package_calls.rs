//! Width-sensitive breaks in standalone calls whose package is known at the call site.
use super::{SourceTokenKind, column};
use crate::edit_plan::EditPlan;
use crate::parse_context::ParseContext;
use crate::source_model::RuleOrigin;
use crate::{CompiledConfig, FormatError, syntax};
use std::{borrow::Cow, ops::Range};

pub(super) fn active(source: &str, config: &CompiledConfig) -> bool {
    config.config.breaks.enabled
        && config.config.arguments.mode != "preserve"
        && matches!(
            config.config.wrap.mode.as_str(),
            "wrap" | "stable" | "rewrap"
        )
        && !source.contains("^^")
        && [r"\includepdfmerge", r"\infer", r"\defbibfilter", r"\alt"]
            .iter()
            .any(|name| source.contains(name))
}

fn pdf_gaps(body: &str) -> Option<Vec<Range<usize>>> {
    let mut gaps = Vec::new();
    let mut start = 0;
    for field in body.split(',') {
        let value = field.trim_matches([' ', '\t']);
        if value.strip_suffix(".pdf").is_some_and(|stem| {
            !stem.is_empty()
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
        }) {
            if start > 0 {
                gaps.push(start..start + field.len() - field.trim_start_matches([' ', '\t']).len());
            }
        } else if start == 0
            || value.is_empty()
            || !value
                .split('-')
                .all(|n| n.bytes().all(|b| b.is_ascii_digit()))
            || value.matches('-').count() > 1
        {
            return None;
        }
        start += field.len() + 1;
    }
    Some(gaps)
}

fn proof_gaps(body: &str) -> Option<Vec<Range<usize>>> {
    let mut cursor = 0;
    let mut gaps = Vec::new();
    while cursor < body.len() {
        match body.as_bytes()[cursor] {
            b'{' => cursor = syntax::literal_group_end(body, cursor)?,
            b'\\' => {
                let (name, end) = syntax::command_at(body, cursor)?;
                if matches!(name, "begin" | "end" | "verb" | "\\") {
                    return None;
                }
                cursor = end;
            }
            b'&' => {
                let prefix = body[..cursor].trim_end_matches([' ', '\t']);
                if prefix.ends_with('\\') {
                    return None; // A control-space token owns this gap.
                }
                gaps.push(prefix.len()..cursor);
                cursor += 1;
            }
            b'$' | b'#' => return None,
            _ => cursor = body.ceil_char_boundary(cursor + 1),
        }
    }
    Some(gaps)
}

fn filter_gaps(body: &str) -> Option<Vec<Range<usize>>> {
    let bytes = body.as_bytes();
    let mut depth = 0usize;
    let mut gaps = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        match bytes[start] {
            b'(' => depth += 1,
            b')' => depth = depth.checked_sub(1)?,
            b' ' | b'\t' => {
                let end = start + body[start..].len()
                    - body[start..].trim_start_matches([' ', '\t']).len();
                if depth == 0
                    && ["or", "and"].iter().any(|op| {
                        body[end..]
                            .strip_prefix(op)
                            .is_some_and(|s| s.starts_with([' ', '\t']))
                    })
                {
                    gaps.push(start..end);
                }
                start = end;
                continue;
            }
            b if b.is_ascii_alphanumeric() || b"=-_:./".contains(&b) => (),
            _ => return None,
        }
        start += 1;
    }
    (depth == 0).then_some(gaps)
}

pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    format_package_calls(source, config, parsing)
}

fn package_signature(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "includepdfmerge" => Some(("pdfpages", "g")),
        "infer" => Some(("proof", "gg")),
        "defbibfilter" => Some(("biblatex", "gg")),
        "alt" => Some(("beamer", "dgg")),
        _ => None,
    }
}

fn is_candidate(
    name: &str,
    package: &str,
    at: usize,
    depth: usize,
    config: &CompiledConfig,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    model: &crate::source_model::SourceModel,
) -> bool {
    let context = model.invocation_context_at(at);
    !(depth != 0
        || !context.has_package(package)
        || name == "infer" && context.possibly_has_package("ebproof")
        || analysis.declared_commands().contains(name)
        || config.config.syntax.commands.contains_key(name)
        || config.config.arguments.rules.contains_key(name)
        || config.config.breaks.rules.contains_key(name)
        || config.config.protect.commands.iter().any(|key| key == name)
        || model
            .invocation_rule(at)
            .is_some_and(|r| r.origin != RuleOrigin::Builtin || r.name != name))
        && (name != "includepdfmerge" || config.config.arguments.split_commas)
}

fn parameter_gaps(
    source: &str,
    name: &str,
    groups: &[Range<usize>],
    last: &Range<usize>,
) -> Option<Vec<Range<usize>>> {
    let offset = last.start + 1;
    let body = &source[offset..last.end - 1];
    if name == "alt" {
        if !source[groups[0].start + 1..groups[0].end - 1]
            .bytes()
            .all(|b| b.is_ascii_digit() || b",-".contains(&b))
        {
            return None;
        }
        return Some(
            groups
                .windows(2)
                .map(|pair| pair[0].end..pair[1].start)
                .collect(),
        );
    }
    let local = match name {
        "includepdfmerge" => pdf_gaps(body),
        "infer" => proof_gaps(body),
        _ => filter_gaps(body),
    }?;
    Some(
        local
            .into_iter()
            .map(|g| offset + g.start..offset + g.end)
            .collect(),
    )
}

fn edit_parameter_separators(
    source: &str,
    name: &str,
    base: &str,
    indent: &crate::config::IndentConfig,
    gaps: Vec<Range<usize>>,
    edits: &mut EditPlan,
) {
    let prefix = format!("{base}{}", indent.unit("mandatory-argument", "argument"));
    if indent
        .maximum
        .is_some_and(|max| column(&prefix, indent.width) > max)
    {
        return;
    }
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    for gap in gaps {
        let comment = if name != "alt" && gap.is_empty() {
            "%"
        } else {
            ""
        };
        edits.replace(gap, format!("{comment}{newline}{prefix}"));
    }
}

fn format_package_calls<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let model = analysis.model();
    let mut edits = EditPlan::new();
    let mut depth = 0usize;
    let indent = &config.config.indent;
    for token in model.tokens() {
        match token.kind {
            SourceTokenKind::OpenGroup => depth += 1,
            SourceTokenKind::CloseGroup => depth = depth.saturating_sub(1),
            _ => (),
        }
        let Some((name, end)) = token.control(source) else {
            continue;
        };
        let Some((package, signature)) = package_signature(name) else {
            continue;
        };
        let at = token.span.start;
        if !is_candidate(name, package, at, depth, config, &analysis, model) {
            continue;
        }
        let base = &source[syntax::line_start(source, at)..at];
        let mut line_end = syntax::line_end(source, at);
        if name == "alt" && source[at..line_end].trim_end().ends_with('>') {
            for _ in 0..2 {
                line_end = syntax::line_end(source, line_end);
            }
        }
        let line = source[at..line_end].trim_end_matches([' ', '\t', '\r', '\n']);
        if !base.trim_matches([' ', '\t']).is_empty()
            || line.contains('%')
            || column(&source[at - base.len()..at + line.len()], indent.width)
                <= config.config.wrap.columns
            || model.conditionals().iter().any(|c| c.span.contains(&at))
        {
            continue;
        }
        let groups = crate::layout::signature_argument_ranges(
            source,
            end..at + line.len(),
            signature.bytes(),
        );
        let Some(last) = groups
            .last()
            .filter(|g| groups.len() == signature.len() && g.end == at + line.len())
        else {
            continue;
        };
        if parsed
            .protected
            .iter()
            .skip_while(|s| s.end <= at)
            .take_while(|s| s.start < last.end)
            .any(|s| name != "defbibfilter" || *s != (groups[0].start..last.end))
        {
            continue;
        }
        if line.contains('\n')
            && (groups.iter().any(|g| source[g.clone()].contains('\n'))
                || groups.windows(2).any(|pair| {
                    source[pair[0].end..pair[1].start]
                        .bytes()
                        .filter(|&b| b == b'\n')
                        .count()
                        != 1
                }))
        {
            continue;
        }
        let Some(gaps) = parameter_gaps(source, name, &groups, last) else {
            continue;
        };
        edit_parameter_separators(source, name, base, indent, gaps, &mut edits);
    }
    edits.apply_borrowing(source)
}
