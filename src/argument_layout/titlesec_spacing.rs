//! Put long `titlesec` spacing arguments on separate lines.

use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use std::borrow::Cow;

pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let settings = &config.config;
    if !settings.breaks.enabled
        || settings.arguments.mode == crate::argument_layout::ArgumentsMode::Preserve
        || (settings.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
            && settings.wrap.mode == crate::wrap::WrapMode::Preserve)
        || !source.contains(r"\titlespacing")
    {
        return Ok(Cow::Borrowed(source));
    }
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(settings);
    let mut edits = crate::edit_plan::EditPlan::new();
    for control in parsed.controls(&analysis) {
        if control.name != "titlespacing" {
            continue;
        }
        let at = control.token.span.start;
        let end = control.end;
        if syntax::is_protected(at, &parsed.protected)
            || analysis.declared_commands().contains("titlespacing")
            || settings.syntax.commands.contains_key("titlespacing")
            || settings.arguments.rules.contains_key("titlespacing")
            || !analysis
                .model()
                .invocation_context_at(at)
                .has_package("titlesec")
            || source.as_bytes().get(end) == Some(&b'*')
        {
            continue;
        }
        let groups = crate::layout::signature_argument_ranges(
            source,
            end..source.len(),
            b"mmmmo".iter().copied(),
        );
        if !matches!(groups.len(), 4 | 5)
            || groups[..4]
                .iter()
                .any(|group| source.as_bytes().get(group.start) != Some(&b'{'))
            || groups
                .get(4)
                .is_some_and(|group| source.as_bytes().get(group.start) != Some(&b'['))
        {
            continue;
        }
        let last = groups.last().expect("titlesec spacing arguments");
        let line_start = syntax::line_start(source, at);
        let line_end = syntax::line_end(source, last.end);
        if settings.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
            && crate::wrap::display_width(
                source[line_start..line_end].trim_end(),
                0,
                settings.indent.width,
            ) <= settings.layout.columns
        {
            continue;
        }
        let prefix = &source[line_start..at];
        let unit = settings.indent.unit("mandatory-argument", "argument");
        if settings.indent.maximum.is_some_and(|maximum| {
            crate::wrap::display_width(&format!("{prefix}{unit}"), 0, settings.indent.width)
                > maximum
        }) {
            continue;
        }
        let mut previous = end;
        let mut safe = true;
        for group in &groups {
            let gap = &source[previous..group.start];
            if gap.contains(['%', '#', '^']) || gap.contains(['\n', '\r']) {
                safe = false;
                break;
            }
            previous = group.end;
        }
        if !safe || source[at..last.end].contains(['%', '#', '^']) {
            continue;
        }
        let newline = if source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let continuation = format!("{newline}{prefix}{unit}");
        let mut previous_end = end;
        for group in &groups {
            edits.replace(previous_end..group.start, continuation.clone());
            previous_end = group.end;
        }
    }
    Ok(edits
        .apply_ordered(source)
        .map_or(Cow::Borrowed(source), Cow::Owned))
}
