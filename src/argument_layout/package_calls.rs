//! Width-sensitive breaks in standalone calls whose package is known at the call site.
use super::command_rules::{PackageCalls, PackageRule, package_rules};
use super::{ArgumentsMode, column};
use crate::edit_plan::EditPlan;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use std::{borrow::Cow, ops::Range};

pub(super) fn active(source: &str, config: &CompiledConfig) -> bool {
    config.config.breaks.enabled
        && config.config.arguments.mode != ArgumentsMode::Preserve
        && (wrapping(config)
            || source.contains(r"\fancy") && source.contains("width")
            || config.config.arguments.mode == ArgumentsMode::Expand
                && source.contains("multiformat"))
        && has_package_call(source)
}

const fn wrapping(config: &CompiledConfig) -> bool {
    matches!(
        config.config.wrap.mode,
        crate::wrap::WrapMode::Wrap | crate::wrap::WrapMode::Stable | crate::wrap::WrapMode::Rewrap
    )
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

#[derive(Clone, Copy)]
enum GapKind {
    PdfFiles,
    ProofAlignment,
    BooleanFilter,
    Overlay,
    PageWidths,
    MultiFormat,
}

package_rules! {
    package_rule, has_package_call, GapKind;
    "includepdfmerge" => ("pdfpages", "g", GapKind::PdfFiles),
    "infer" => ("proof", "gg", GapKind::ProofAlignment),
    "defbibfilter" => ("biblatex", "gg", GapKind::BooleanFilter),
    "alt" => ("beamer", "dgg", GapKind::Overlay),
    "fancyheadwidth" => ("fancyhdr", "oog", GapKind::PageWidths),
    "fancyfootwidth" => ("fancyhdr", "oog", GapKind::PageWidths),
    "fancyhfwidth" => ("fancyhdr", "oog", GapKind::PageWidths),
    "crefmultiformat" => ("cleveref", "ggggg", GapKind::MultiFormat),
    "Crefmultiformat" => ("cleveref", "ggggg", GapKind::MultiFormat),
    "crefrangemultiformat" => ("cleveref", "ggggg", GapKind::MultiFormat),
    "Crefrangemultiformat" => ("cleveref", "ggggg", GapKind::MultiFormat),
    "labelcrefmultiformat" => ("cleveref", "ggggg", GapKind::MultiFormat),
    "labelcrefrangemultiformat" => ("cleveref", "ggggg", GapKind::MultiFormat),
}

fn is_candidate(
    rule: &PackageRule<GapKind>,
    at: usize,
    depth: usize,
    calls: &PackageCalls<'_, '_>,
) -> bool {
    let name = rule.command;
    let settings = &calls.config.config;
    let enabled = match rule.kind {
        GapKind::Overlay => settings.beamer.breaks_for(name) && wrapping(calls.config),
        GapKind::PageWidths => !settings.breaks.categories.contains_key("command"),
        GapKind::MultiFormat => {
            !settings.breaks.categories.contains_key("command")
                && (wrapping(calls.config) || settings.arguments.mode == ArgumentsMode::Expand)
        }
        _ => wrapping(calls.config),
    };
    depth == 0
        && enabled
        && calls.builtin(at, name, rule.package)
        && !(name == "infer"
            && calls
                .analysis
                .model()
                .invocation_context_at(at)
                .possibly_has_package("ebproof"))
        && !settings.arguments.rules.contains_key(name)
        && !settings.breaks.rules.contains_key(name)
        && calls
            .analysis
            .model()
            .invocation_rule(at)
            .is_none_or(|r| r.name == name)
        && (name != "includepdfmerge" || settings.arguments.split_commas)
}

fn page_width(value: &str) -> bool {
    let value = value.trim();
    if let Some((factor, register)) = value.split_once('\\') {
        return matches!(
            register,
            "headwidth" | "textwidth" | "linewidth" | "columnwidth"
        ) && (factor.is_empty()
            || factor
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
                && factor.parse::<f64>().is_ok());
    }
    crate::packages::tikz_diagrams::literal_dimension(value)
}

fn page_width_gaps(calls: &PackageCalls<'_, '_>, line: Range<usize>) -> Option<Vec<Range<usize>>> {
    let source = calls.source;
    let mut gaps = Vec::new();
    let mut at = line.start;
    while at < line.end {
        let (name, end) = syntax::command_at(source, at)?;
        let rule = package_rule(name)?;
        if !matches!(rule.kind, GapKind::PageWidths) || !is_candidate(rule, at, 0, calls) {
            return None;
        }
        let groups =
            crate::layout::signature_argument_ranges(source, end..line.end, rule.signature.bytes());
        let (width, options) = groups.split_last()?;
        if source.as_bytes()[width.start] != b'{'
            || syntax::overlaps(&(at..end), calls.protected)
            || !page_width(&source[width.start + 1..width.end - 1])
            || options.iter().any(|option| {
                !source[option.start + 1..option.end - 1]
                    .bytes()
                    .all(|byte| byte.is_ascii_alphabetic() || b", -".contains(&byte))
            })
        {
            return None;
        }
        at = crate::trivia::skip_until(source, width.end, line.end);
        if at < line.end {
            if width.end < at && syntax::overlaps(&(width.end..at), calls.protected) {
                return None;
            }
            gaps.push(width.end..at);
        }
    }
    Some(gaps)
}

fn protected_outside_groups(
    protected: &[Range<usize>],
    groups: &[Range<usize>],
    call: Range<usize>,
) -> bool {
    let first = protected.partition_point(|span| span.end <= call.start);
    protected[first..]
        .iter()
        .take_while(|span| span.start < call.end)
        .any(|span| {
            !groups
                .iter()
                .any(|group| group.start <= span.start && span.end <= group.end)
        })
}

fn parameter_gaps(
    source: &str,
    rule: &PackageRule<GapKind>,
    groups: &[Range<usize>],
    last: &Range<usize>,
) -> Option<Vec<Range<usize>>> {
    let offset = last.start + 1;
    let body = &source[offset..last.end - 1];
    if matches!(rule.kind, GapKind::Overlay | GapKind::MultiFormat) {
        if matches!(rule.kind, GapKind::Overlay)
            && !source[groups[0].start + 1..groups[0].end - 1]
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
    let local = match rule.kind {
        GapKind::PdfFiles => pdf_gaps(body),
        GapKind::ProofAlignment => proof_gaps(body),
        GapKind::BooleanFilter => filter_gaps(body),
        GapKind::Overlay | GapKind::MultiFormat | GapKind::PageWidths => return None,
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
    kind: GapKind,
    base: &str,
    indent: &crate::config::IndentConfig,
    gaps: Vec<Range<usize>>,
    edits: &mut EditPlan,
) {
    let prefix = match kind {
        GapKind::MultiFormat | GapKind::PageWidths => base.to_owned(),
        _ => format!("{base}{}", indent.unit("mandatory-argument", "argument")),
    };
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
        let suppress_space = match kind {
            GapKind::MultiFormat => true,
            GapKind::Overlay | GapKind::PageWidths => false,
            _ => gap.is_empty(),
        };
        let comment = if suppress_space { "%" } else { "" };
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
    if analysis.has_translation_risk() {
        return Ok(Cow::Borrowed(source));
    }
    let calls = PackageCalls {
        source,
        config,
        analysis: &analysis,
        protected: &parsed.protected,
    };
    let mut edits = EditPlan::new();
    let indent = &config.config.indent;
    for crate::parse_context::Control {
        token,
        name,
        end,
        depth,
        ..
    } in parsed.controls(&analysis)
    {
        let Some(rule) = package_rule(name) else {
            continue;
        };
        let at = token.span.start;
        if !is_candidate(rule, at, depth, &calls) {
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
            || !(matches!(rule.kind, GapKind::MultiFormat)
                && config.config.arguments.mode == ArgumentsMode::Expand)
                && column(&source[at - base.len()..at + line.len()], indent.width)
                    <= config.config.layout.columns
            || calls.conditional(at)
        {
            continue;
        }
        if matches!(rule.kind, GapKind::PageWidths) {
            if let Some(gaps) = page_width_gaps(&calls, at..at + line.len()) {
                edit_parameter_separators(source, rule.kind, base, indent, gaps, &mut edits);
            }
            continue;
        }
        let groups = crate::layout::signature_argument_ranges(
            source,
            end..at + line.len(),
            rule.signature.bytes(),
        );
        let Some(last) = groups
            .last()
            .filter(|g| groups.len() == rule.signature.len() && g.end == at + line.len())
        else {
            continue;
        };
        if matches!(rule.kind, GapKind::MultiFormat) {
            if line.contains(r"\verb")
                || line.contains(r"\catcode")
                || protected_outside_groups(&parsed.protected, &groups, at..last.end)
            {
                continue;
            }
        } else if parsed
            .protected
            .iter()
            .skip_while(|s| s.end <= at)
            .take_while(|s| s.start < last.end)
            .any(|s| rule.command != "defbibfilter" || *s != (groups[0].start..last.end))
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
        let Some(gaps) = parameter_gaps(source, rule, &groups, last) else {
            continue;
        };
        edit_parameter_separators(source, rule.kind, base, indent, gaps, &mut edits);
    }
    edits.apply_borrowing(source)
}
