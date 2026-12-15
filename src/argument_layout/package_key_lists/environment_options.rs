//! Literal option layout for package-defined list and code environments.

use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, packages, syntax, trivia};
use std::ops::Range;

pub(super) fn is_active(source: &str) -> bool {
    [
        r"\begin{itemize}",
        r"\begin{enumerate}",
        r"\begin{description}",
        r"\begin{minted}",
        r"\begin{ganttchart}",
    ]
    .iter()
    .any(|name| source.contains(name))
}

#[expect(
    clippy::too_many_lines,
    reason = "The environment option rewrite validates context, protection, and layout as one pass."
)]
pub(super) fn edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Vec<(Range<usize>, String)>, FormatError> {
    let settings = &config.config;
    if !settings.breaks.enabled
        || !settings.arguments.split_commas
        || settings.arguments.mode == crate::argument_layout::ArgumentsMode::Preserve
        || (settings.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
            && settings.wrap.mode == crate::wrap::WrapMode::Preserve)
        || ![
            "itemize",
            "enumerate",
            "description",
            "minted",
            "ganttchart",
        ]
        .iter()
        .any(|name| source.contains(name))
    {
        return Ok(Vec::new());
    }
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(settings);
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut edits = Vec::new();
    for token in analysis.model().tokens() {
        let at = token.span.start;
        let Some(("begin", command_end)) = syntax::command_at(source, at) else {
            continue;
        };
        let Some((environment, true, environment_end)) = syntax::env_at(source, at) else {
            continue;
        };
        let package = match environment {
            "itemize" | "enumerate" | "description" => "enumitem",
            "minted" => "minted",
            "ganttchart" => "pgfgantt",
            _ => continue,
        };
        if (environment != "minted" && syntax::is_protected(at, &parsed.protected))
            || !analysis
                .model()
                .invocation_context_at(at)
                .has_package(package)
            || analysis.declared_environments().contains(environment)
            || settings
                .syntax
                .environment_arguments
                .contains_key(environment)
            || settings.arguments.rules.contains_key(environment)
        {
            continue;
        }
        let option_start = trivia::skip(source, environment_end);
        if source.as_bytes().get(option_start) != Some(&b'[') {
            continue;
        }
        let Some(option_end) = syntax::balanced_end(source, option_start, b'[', b']') else {
            continue;
        };
        let option = option_start..option_end;
        let protected_overlap = parsed.protected.iter().any(|span| {
            span.start < option.end
                && option.start < span.end
                && (environment != "minted" || span.start > option.start || span.end < option.end)
        });
        if protected_overlap
            || source[command_end..option_start].contains(['%', '#', '^'])
            || source[option.clone()].contains(['\n', '\r'])
        {
            continue;
        }
        let line_start = syntax::line_start(source, at);
        let line_end = syntax::line_end(source, option.end);
        let line = &source[line_start..line_end];
        if settings.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
            && super::super::column(line.trim_end(), settings.indent.width) <= settings.wrap.columns
        {
            continue;
        }
        let body = &source[option.start + 1..option.end - 1];
        let entries = packages::keys::definition_entries(body);
        if entries.len() < 2
            || !entries.iter().all(|entry| {
                let field = body[entry.clone()].trim().trim_end_matches(',').trim();
                let (key, value) = field
                    .split_once('=')
                    .map_or((field, None), |(k, v)| (k.trim(), Some(v.trim())));
                allowed_entry(environment, key, value)
            })
        {
            continue;
        }
        let base = &source[line_start..at];
        let unit = settings.indent.unit("optional-argument", "argument");
        let environment_indent = if environment == "minted" {
            String::new()
        } else {
            settings.indent.unit("environment", environment)
        };
        let entry_indent = format!("{base}{environment_indent}{unit}");
        let closing_indent = format!("{base}{environment_indent}");
        if settings.indent.maximum.is_some_and(|maximum| {
            super::super::column(&entry_indent, settings.indent.width) > maximum
        }) {
            continue;
        }
        let mut rendered = String::from("[");
        for entry in entries {
            rendered.push_str(newline);
            rendered.push_str(&entry_indent);
            rendered.push_str(body[entry].trim());
        }
        rendered.push_str(newline);
        rendered.push_str(&closing_indent);
        rendered.push(']');
        edits.push((option.clone(), rendered));
    }
    Ok(edits)
}

#[expect(
    clippy::too_many_lines,
    reason = "Explicit allowlists keep supported literal options auditable in one place."
)]
fn allowed_entry(environment: &str, key: &str, value: Option<&str>) -> bool {
    let allowed = match environment {
        "itemize" | "enumerate" | "description" => matches!(
            key,
            "label"
                | "ref"
                | "leftmargin"
                | "rightmargin"
                | "itemindent"
                | "labelsep"
                | "labelwidth"
                | "labelindent"
                | "itemsep"
                | "parsep"
                | "topsep"
                | "partopsep"
                | "widest"
                | "align"
                | "resume"
                | "series"
                | "start"
        ),
        "minted" => matches!(
            key,
            "linenos"
                | "breaklines"
                | "breakanywhere"
                | "autogobble"
                | "fontsize"
                | "baselinestretch"
                | "numbersep"
                | "frame"
                | "tabsize"
                | "fontfamily"
                | "numbers"
                | "firstline"
                | "lastline"
                | "firstnumber"
                | "samepage"
                | "showspaces"
                | "showtabs"
                | "xleftmargin"
                | "xrightmargin"
        ),
        "ganttchart" => matches!(
            key,
            "vgrid"
                | "hgrid"
                | "bar height"
                | "group height"
                | "milestone height"
                | "bar label font"
                | "group label font"
                | "milestone label font"
                | "time slot format"
                | "x unit"
                | "y unit chart"
                | "y unit title"
                | "title height"
                | "title label font"
                | "bar label node/.append style"
        ),
        _ => false,
    };
    if !allowed {
        return false;
    }
    let Some(value) = value else {
        return matches!(
            key,
            "linenos"
                | "breaklines"
                | "breakanywhere"
                | "autogobble"
                | "samepage"
                | "vgrid"
                | "hgrid"
                | "resume"
        );
    };
    if value.is_empty() || value.contains(['%', '#', '^', '$', '&', '~']) {
        return false;
    }
    if environment == "minted" && key == "fontsize" {
        return matches!(
            value,
            r"\tiny"
                | r"\scriptsize"
                | r"\footnotesize"
                | r"\small"
                | r"\normalsize"
                | r"\large"
                | r"\Large"
                | r"\LARGE"
                | r"\huge"
                | r"\Huge"
        );
    }
    if matches!(
        key,
        "bar label font" | "group label font" | "milestone label font" | "title label font"
    ) {
        return matches!(
            value,
            r"\tiny"
                | r"\scriptsize"
                | r"\footnotesize"
                | r"\small"
                | r"\normalsize"
                | r"\large"
                | r"\Large"
                | r"\LARGE"
                | r"\huge"
                | r"\Huge"
                | r"\bfseries"
                | r"\itshape"
                | r"\sffamily"
                | r"\ttfamily"
        );
    }
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b" \t{}.,:+-*/=\\".contains(&byte))
        && (!value.contains('\\')
            || value == r"\,"
            || value.starts_with(r"\text")
            || value.starts_with(r"\arabic")
            || value.starts_with(r"\roman"))
}
