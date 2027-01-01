//! Width-sensitive option and argument boundaries for csvsimple readers.

use crate::edit_plan::EditPlan;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use std::{borrow::Cow, ops::Range};

pub(super) fn active(source: &str, config: &CompiledConfig) -> bool {
    let settings = &config.config;
    settings.breaks.enabled
        && settings.arguments.mode != crate::argument_layout::ArgumentsMode::Preserve
        && settings.arguments.split_commas
        && !settings.arguments.rules.contains_key("csvreader")
        && !settings.breaks.rules.contains_key("csvreader")
        && matches!(
            settings.wrap.mode,
            crate::wrap::WrapMode::Wrap
                | crate::wrap::WrapMode::Stable
                | crate::wrap::WrapMode::Rewrap
        )
        && source.contains(r"\csvreader")
}

fn known_reader(
    source: &str,
    at: usize,
    config: &CompiledConfig,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    protected: &[Range<usize>],
) -> bool {
    let context = analysis.model().invocation_context_at(at);
    ["csvsimple", "csvsimple-l3", "csvsimple-legacy"]
        .iter()
        .any(|package| {
            context.has_package(package)
                && super::repeated::known_call(
                    source,
                    at,
                    "csvreader",
                    package,
                    config,
                    analysis,
                    protected,
                )
        })
}

pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    if analysis.has_translation_risk() {
        return Ok(Cow::Borrowed(source));
    }
    let mut edits = EditPlan::new();
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    for crate::parse_context::Control {
        token,
        name,
        end: command_end,
        ..
    } in parsed.controls(&analysis)
    {
        if name != "csvreader" {
            continue;
        }
        let at = token.span.start;
        if !known_reader(source, at, config, &analysis, &parsed.protected) {
            continue;
        }
        let groups = crate::layout::signature_argument_ranges(
            source,
            command_end..source.len(),
            "ommm".bytes(),
        );
        let [options, filename, bindings, row] = groups.as_slice() else {
            continue;
        };
        if source.as_bytes()[options.start] != b'['
            || [filename, bindings, row]
                .iter()
                .any(|group| source.as_bytes()[group.start] != b'{')
            || has_comment(&source[at..row.end])
        {
            continue;
        }
        let line_start = syntax::line_start(source, at);
        let prefix = &source[line_start..at];
        if !source[at..row.end].contains(['\n', '\r'])
            && super::column(&source[line_start..row.end], config.config.indent.width)
                <= config.config.layout.columns
        {
            continue;
        }
        let inner = format!(
            "{prefix}{}",
            config.config.indent.unit("mandatory-argument", "argument")
        );
        if config
            .config
            .indent
            .maximum
            .is_some_and(|max| super::column(&inner, config.config.indent.width) > max)
        {
            continue;
        }
        let Some(gaps) = option_gaps(source, options, config) else {
            continue;
        };
        let boundaries = [
            options.end..filename.start,
            filename.end..bindings.start,
            bindings.end..row.start,
        ];
        if boundaries
            .iter()
            .any(|gap| !whitespace_gap(&source[gap.clone()]))
        {
            continue;
        }
        for (gap, closing) in gaps {
            edits.replace(
                gap,
                format!("{newline}{}", if closing { prefix } else { &inner }),
            );
        }
        // The filename remains attached to the optional-argument closer.
        edits.replace(options.end..filename.start, "");
        for gap in &boundaries[1..] {
            edits.replace(gap.clone(), format!("{newline}{inner}"));
        }
    }
    edits.apply_borrowing(source)
}

fn whitespace_gap(text: &str) -> bool {
    text.bytes()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        && text.bytes().filter(|byte| *byte == b'\n').count() <= 1
}

fn option_gaps(
    source: &str,
    options: &Range<usize>,
    config: &CompiledConfig,
) -> Option<Vec<(Range<usize>, bool)>> {
    let body = options.start + 1..options.end - 1;
    let trimmed = super::trim_region(source, body.clone());
    if trimmed.is_empty()
        || !config.config.syntax.entry_short_verbs.is_empty()
        || config
            .config
            .syntax
            .special
            .iter()
            .any(|rule| rule.verbatim)
    {
        return None;
    }
    // Inspect the key list independently of csvsimple's opaque argument domain.
    // Explicitly protected commands and literal regions keep their own commas.
    let local = &source[body.clone()];
    if !syntax::protected_ranges_with_syntax(local, &config.config, &config.syntax)
        .ok()?
        .is_empty()
    {
        return None;
    }
    let mut gaps = vec![(body.start..trimmed.start, false)];
    let mut cursor = trimmed.start;
    while cursor < trimmed.end {
        match source.as_bytes()[cursor] {
            b'{' => cursor = syntax::balanced_end(source, cursor, b'{', b'}')?,
            b'\\' => cursor = syntax::command_at(source, cursor)?.1,
            b',' => {
                let start = cursor + 1;
                cursor = start;
                while cursor < trimmed.end && source.as_bytes()[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                // A trailing comma shares the closing-delimiter gap.
                if cursor < trimmed.end {
                    gaps.push((start..cursor, false));
                }
            }
            b'[' | b']' | b'}' | b'$' | b'&' | b'~' | b'#' | b'^' => return None,
            _ => cursor = source.ceil_char_boundary(cursor + 1),
        }
    }
    gaps.push((trimmed.end..body.end, true));
    gaps.iter()
        .all(|(gap, _)| whitespace_gap(&source[gap.clone()]))
        .then_some(gaps)
}

const fn has_comment(source: &str) -> bool {
    let mut cursor = 0;
    while cursor < source.len() {
        match source.as_bytes()[cursor] {
            b'\\' => cursor = source.ceil_char_boundary(cursor + 2),
            b'%' => return true,
            _ => cursor += 1,
        }
    }
    false
}
