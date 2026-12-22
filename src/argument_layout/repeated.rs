//! Package-proven repeated citation groups and literal siunitx number lists.

use super::command_rules::PackageCalls;
use super::{Settings, column, trim_region};
use crate::edit_plan::EditPlan;
use crate::parse_context::ParseContext;
use crate::source_analysis::SourceAnalysis;
use crate::{CompiledConfig, FormatError, syntax, trivia};
use std::ops::Range;

pub(super) fn is_active(source: &str, config: &CompiledConfig) -> bool {
    ["parencites", "qtylist", "numlist"]
        .iter()
        .any(|name| source.contains(name) && options(name, config).is_some())
}

fn options(name: &str, config: &CompiledConfig) -> Option<Settings> {
    if config.config.arguments.rules.contains_key(name) {
        return super::settings(name, config)
            .filter(|settings| settings.argument == 0 && settings.optional_argument.is_none());
    }
    let mode = config.config.arguments.mode;
    let width = matches!(
        config.config.wrap.mode,
        crate::wrap::WrapMode::Wrap | crate::wrap::WrapMode::Stable | crate::wrap::WrapMode::Rewrap
    )
    .then_some(config.config.wrap.columns);
    (mode != crate::argument_layout::ArgumentsMode::Preserve
        && (mode == crate::argument_layout::ArgumentsMode::Expand || width.is_some()))
    .then_some(Settings {
        mode,
        width,
        argument: 0,
        optional_argument: None,
        commas: false,
        equals: false,
        align_equals: false,
    })
}

pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<std::borrow::Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut edits = EditPlan::new();
    let mut consumed = 0;
    let mut verified_units = None;
    for token in analysis.model().tokens() {
        let Some((name, end)) = token.control(source) else {
            continue;
        };
        if token.span.start < consumed || !matches!(name, "parencites" | "qtylist" | "numlist") {
            continue;
        }
        let Some(settings) = options(name, config) else {
            continue;
        };
        let at = token.span.start;
        let package = if name == "parencites" {
            "biblatex"
        } else {
            "siunitx"
        };
        if !known_call(
            source,
            at,
            name,
            package,
            config,
            &analysis,
            &parsed.protected,
        ) {
            continue;
        }
        let rendered = if name == "parencites" {
            citation(
                source,
                at,
                end,
                &settings,
                config,
                &parsed.protected,
                newline,
            )
        } else if default_units(source, at, config, &analysis, &mut verified_units) {
            number_list(
                source,
                at,
                end,
                &settings,
                config,
                &parsed.protected,
                newline,
            )
        } else {
            None
        };
        if let Some((range, text)) = rendered {
            consumed = range.end;
            if source[range.clone()] != text {
                edits.replace(range, text);
            }
        }
    }
    edits.resolve_first_wins().apply_borrowing(source)
}

pub(super) fn known_call(
    source: &str,
    at: usize,
    name: &str,
    package: &str,
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
    protected: &[Range<usize>],
) -> bool {
    PackageCalls {
        source,
        config,
        analysis,
        protected,
    }
    .standalone(at, name, package)
}

fn spaced_start(source: &str, at: usize) -> Option<usize> {
    let rest = source[at..].trim_start_matches([' ', '\t', '\r', '\n']);
    let start = source.len() - rest.len();
    (source[at..start]
        .bytes()
        .filter(|&byte| byte == b'\n')
        .count()
        <= 1)
        .then_some(start)
}

fn brace(source: &str, start: usize) -> Option<Range<usize>> {
    (source.as_bytes().get(start) == Some(&b'{'))
        .then(|| syntax::balanced_end(source, start, b'{', b'}'))
        .flatten()
        .map(|end| start..end)
}

fn should_expand(
    source: &str,
    call: Range<usize>,
    settings: &Settings,
    config: &CompiledConfig,
) -> bool {
    settings.mode == crate::argument_layout::ArgumentsMode::Expand
        || source[call.clone()].contains('\n')
        || settings.width.is_some_and(|width| {
            let line_start = syntax::line_start(source, call.start);
            let end = source[call.end..]
                .find('\n')
                .map_or(source.len(), |n| call.end + n);
            column(
                source[line_start..end].trim_end_matches('\r'),
                config.config.indent.width,
            ) > width
        })
}

fn citation(
    source: &str,
    at: usize,
    end: usize,
    settings: &Settings,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    newline: &str,
) -> Option<(Range<usize>, String)> {
    let mut groups = Vec::new();
    let mut cursor = end;
    loop {
        let start = spaced_start(source, cursor)?;
        if !matches!(source.as_bytes().get(start), Some(b'[' | b'{')) {
            // Comments and a generated next operand make the call boundary
            // uncertain. A closing environment command remains ordinary tail.
            if source.as_bytes().get(start) == Some(&b'%')
                || source.as_bytes().get(start) == Some(&b'\\')
                    && !source[start..].starts_with("\\end{")
            {
                return None;
            }
            break;
        }
        let mut finish = start;
        for _ in 0..2 {
            let next = spaced_start(source, finish)?;
            if source.as_bytes().get(next) != Some(&b'[') {
                break;
            }
            finish = syntax::balanced_end(source, next, b'[', b']')?;
        }
        let keys = brace(source, spaced_start(source, finish)?)?;
        let literal_keys = &source[keys.start + 1..keys.end - 1];
        if literal_keys.split(',').any(|key| {
            key.is_empty()
                || !key
                    .chars()
                    .all(|c| c.is_alphanumeric() || "-_:./+".contains(c))
        }) || source[start..keys.end].contains(['%', '\\', '\n', '\r'])
        {
            return None;
        }
        groups.push(start..keys.end);
        cursor = keys.end;
    }
    if groups.len() < 2
        || !should_expand(source, at..cursor, settings, config)
        || syntax::overlaps(&(at..cursor), protected)
    {
        return None;
    }
    let base = &source[syntax::line_start(source, at)..at];
    let unit = config.config.indent.unit("mandatory-argument", "argument");
    let mut text = String::new();
    for group in groups {
        text.push_str(newline);
        text.push_str(base);
        text.push_str(&unit);
        text.push_str(&source[group]);
    }
    Some((end..cursor, text))
}

struct VerifiedUnits {
    load: usize,
    through: usize,
}

/// A definite package flag is not evidence that its unrecorded options/defaults
/// are known. Require the actual, option-free source load at its semantic load
/// position; project-injected package events intentionally do not qualify.
fn default_units(
    source: &str,
    at: usize,
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
    verified: &mut Option<VerifiedUnits>,
) -> bool {
    if !config.config.protect.dynamic_catcodes
        || !config.config.syntax.package_load_events.is_empty()
        || !config.config.syntax.command_import_events.is_empty()
        || analysis
            .model()
            .declarations()
            .iter()
            .any(|definition| definition.span.start < at)
    {
        return false;
    }
    let Some(load) = analysis
        .model()
        .invocation_context_at(at)
        .package_position("siunitx")
    else {
        return false;
    };
    // Calls are visited in source order. The previous call starts with a
    // backslash, so a literal "sisetup" cannot straddle the checkpoint.
    let previous = verified.as_ref().filter(|prefix| prefix.load == load);
    let start = previous.map_or(0, |prefix| prefix.through);
    if source[start..at].contains("sisetup") {
        return false;
    }
    let mut found = previous.is_some();
    let tokens = analysis.model().tokens();
    let first = tokens.partition_point(|token| token.span.start < start);
    for token in tokens[first..]
        .iter()
        .take_while(|token| token.span.start < at)
    {
        let Some((name, end)) = token.control(source) else {
            continue;
        };
        if matches!(
            name,
            "sisetup"
                | "PassOptionsToPackage"
                | "PassOptionsToClass"
                | "input"
                | "include"
                | "RequirePackageWithOptions"
                | "LoadClassWithOptions"
        ) {
            return false;
        }
        if !matches!(
            name,
            "usepackage" | "RequirePackage" | "documentclass" | "LoadClass"
        ) {
            continue;
        }
        let mut cursor = trivia::skip(source, end);
        if source.as_bytes().get(cursor) == Some(&b'[') {
            let Some(finish) = syntax::balanced_end(source, cursor, b'[', b']') else {
                return false;
            };
            if !source[cursor + 1..finish - 1].trim().is_empty() {
                return false;
            }
            cursor = trivia::skip(source, finish);
        }
        let Some(group) = brace(source, cursor) else {
            return false;
        };
        let names = source[group.start + 1..group.end - 1].trim();
        if matches!(name, "documentclass" | "LoadClass") {
            if !matches!(names, "article" | "report" | "book") {
                return false;
            }
        } else if names != "siunitx" {
            // Other source loaders may configure siunitx as an implementation detail.
            return false;
        } else if group.end == load {
            found = true;
        }
    }
    if found {
        *verified = Some(VerifiedUnits { load, through: at });
    }
    found
}

fn number_list(
    source: &str,
    at: usize,
    end: usize,
    settings: &Settings,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    newline: &str,
) -> Option<(Range<usize>, String)> {
    let mut cursor = spaced_start(source, end)?;
    let mut args = Vec::new();
    if source.as_bytes().get(cursor) == Some(&b'[') {
        let finish = syntax::balanced_end(source, cursor, b'[', b']')?;
        if !source[cursor + 1..finish - 1].trim().is_empty() {
            return None;
        }
        args.push(cursor..finish);
        cursor = spaced_start(source, finish)?;
    }
    let group = brace(source, cursor)?;
    args.push(group.clone());
    if source[at..end] == *r"\qtylist" {
        let unit = brace(source, spaced_start(source, group.end)?)?;
        args.push(unit);
    }
    let call_end = args.last()?.end;
    // Keep U protection in the syntax model. This operation is authorized only
    // when every overlapping protected byte is covered by this call's operands.
    let first = protected.partition_point(|span| span.end <= at);
    if protected[first..]
        .iter()
        .take_while(|span| span.start < call_end)
        .any(|span| {
            let mut cursor = span.start;
            for arg in &args {
                if arg.start <= cursor && cursor < arg.end {
                    cursor = arg.end.min(span.end);
                }
            }
            cursor < span.end || span.start < end
        })
        || !should_expand(source, at..call_end, settings, config)
    {
        return None;
    }
    let body = group.start + 1..group.end - 1;
    let mut items = Vec::new();
    let mut start = body.start;
    for finish in source[body.clone()]
        .match_indices(';')
        .map(|(offset, _)| body.start + offset + 1)
        .chain(std::iter::once(body.end))
    {
        let item = trim_region(source, start..finish);
        let number = source[item.clone()].trim_end_matches(';');
        if !literal_number(number) {
            return None;
        }
        items.push(item);
        start = finish;
    }
    if items.len() < 2 {
        return None;
    }
    let base = &source[syntax::line_start(source, at)..at];
    let unit = config.config.indent.unit("mandatory-argument", "argument");
    let mut text = String::from("{");
    for item in items {
        text.push_str(newline);
        text.push_str(base);
        text.push_str(&unit);
        text.push_str(&source[item]);
    }
    text.push_str(newline);
    text.push_str(base);
    text.push('}');
    Some((group, text))
}

fn literal_number(number: &str) -> bool {
    let mut pieces = number.split(['e', 'E']);
    let mantissa = pieces.next().unwrap_or("");
    let mantissa = mantissa.strip_prefix(['+', '-']).unwrap_or(mantissa);
    let mut decimals = mantissa.split('.');
    let integer = decimals.next().unwrap_or("");
    let fraction = decimals.next();
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if decimals.next().is_some()
        || !digits(integer)
        || !fraction.is_none_or(digits)
        || integer.is_empty() && fraction.is_none_or(str::is_empty)
    {
        return false;
    }
    if let Some(exponent) = pieces.next() {
        let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if exponent.is_empty() || !digits(exponent) {
            return false;
        }
    }
    pieces.next().is_none()
}
