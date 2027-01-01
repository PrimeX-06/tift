//! Layout for statically recognized pgfplots error-bar option lists.

use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::source_model::RuleOrigin;
use crate::{CompiledConfig, FormatError, syntax, trivia};
use unicode_width::UnicodeWidthStr;

#[expect(
    clippy::too_many_lines,
    reason = "Error-bar option groups share invocation and literal-data guards before edits are planned."
)]
pub fn error_bar_option_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let mut edits = RuleEdits::default();
    let settings = &config.config;
    if !settings.tikz.enabled
        || !settings.breaks.enabled
        || !settings.arguments.split_commas
        || settings.arguments.mode == crate::argument_layout::ArgumentsMode::Preserve
        || settings
            .protect
            .commands
            .iter()
            .any(|name| name == "addplot")
        || !settings.syntax.entry_short_verbs.is_empty()
        || settings.syntax.special.iter().any(|rule| rule.verbatim)
    {
        return Ok(edits);
    }
    let align = settings.tikz_alignment() && settings.alignment.equals;
    let columns = settings.tikz_columns();
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(settings);
    if analysis.has_translation_risk() {
        return Ok(edits);
    }
    let mut prefix_matches = None;
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    for token in parsed.tokens.as_deref().expect("pgfplots tokens") {
        if token.kind != syntax::TokenKind::Command {
            continue;
        }
        let at = token.span.start;
        let Some((name, command_end)) = syntax::command_at(source, at) else {
            continue;
        };
        if name != "addplot" {
            continue;
        }
        let prefix_matches = prefix_matches.get_or_insert_with(|| {
            (
                PrefixMatches::new(source, reader_override_needles()),
                PrefixMatches::new(
                    source,
                    [
                        "/.code",
                        "/.style",
                        "/.append",
                        "/.prepend",
                        "/.unknown",
                        "/.search",
                    ]
                    .into_iter()
                    .map(str::to_owned),
                ),
            )
        });
        if syntax::is_protected(at, &parsed.protected)
            || analysis.declared_commands().contains(name)
            || settings.syntax.commands.contains_key(name)
            || settings
                .protect
                .commands
                .iter()
                .any(|command| command == name)
            || settings.arguments.rules.contains_key(name)
            || settings.breaks.rules.contains_key(name)
            || !analysis
                .model()
                .invocation_context_at(at)
                .has_package("pgfplots")
            || !analysis
                .model()
                .invocation_context_at(at)
                .environment()
                .is_some_and(plot_environment)
            || analysis
                .model()
                .invocation_rule(at)
                .is_some_and(|rule| rule.origin != RuleOrigin::Builtin)
            || prefix_matches.0.contains_before(at)
        {
            continue;
        }
        let line_start = syntax::line_start(source, at);
        let base = &source[line_start..at];
        if !base.trim_matches([' ', '\t']).is_empty() {
            continue;
        }
        let mut cursor = trivia::skip(source, command_end);
        for suffix in b"3+" {
            if source.as_bytes().get(cursor) == Some(suffix) {
                cursor = trivia::skip(source, cursor + 1);
            }
        }
        if source.as_bytes().get(cursor) != Some(&b'[') {
            continue;
        }
        let Some(end) = syntax::balanced_end(source, cursor, b'[', b']') else {
            continue;
        };
        let options = cursor + 1..end - 1;
        // The options and all reader/data ranges remain disjoint. Only known
        // static keys qualify; a protected option group belongs to its reader.
        if syntax::overlaps(&options, &parsed.protected)
            || source[command_end..cursor].contains('%')
            || prefix_matches.1.contains_before(at)
        {
            continue;
        }
        let body = &source[options.clone()];
        edits.reads.push(line_start..syntax::line_end(source, end));
        if settings.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
            && !body.contains(['\r', '\n'])
            && display_width(
                source[line_start..syntax::line_end(source, end)].trim_end(),
                settings.indent.width,
            ) <= columns
        {
            continue;
        }
        let unit = settings.indent.unit("optional-argument", "argument");
        if settings.indent.maximum.is_some_and(|maximum| {
            display_width(&format!("{base}{unit}"), settings.indent.width) > maximum
        }) {
            continue;
        }
        if let Some(rendered) = render_options(body, base, &unit, newline, align)
            && rendered != body
        {
            edits.edits.replace(options, rendered);
        }
    }
    if settings.arguments.mode != crate::argument_layout::ArgumentsMode::Preserve {
        let mut cursor = 0;
        while let Some(relative) = source[cursor..].find(r"\begin") {
            let at = cursor + relative;
            cursor = at + r"\begin".len();
            let Some((environment, true, environment_end)) = syntax::env_at(source, at) else {
                continue;
            };
            if !plot_environment(environment)
                || syntax::is_protected(at, &parsed.protected)
                || !analysis
                    .model()
                    .invocation_context_at(at)
                    .has_package("pgfplots")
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
            if syntax::overlaps(&option, &parsed.protected)
                || source[environment_end..option.start].contains('%')
            {
                continue;
            }
            let line_start = syntax::line_start(source, at);
            let base = &source[line_start..at];
            if !base.trim_matches([' ', '\t']).is_empty() {
                continue;
            }
            let original_line_end = syntax::line_end(source, option.end);
            let original_line = source[line_start..original_line_end].trim_end();
            let body = &source[option.start + 1..option.end - 1];
            if settings.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
                && !body.contains(['\r', '\n'])
                && display_width(original_line, settings.indent.width) <= columns
            {
                continue;
            }
            let Some(rendered) = render_axis_options(
                body,
                base,
                &settings.indent.unit("optional-argument", "argument"),
                newline,
                align,
            ) else {
                continue;
            };
            if rendered != body {
                edits.reads.push(line_start..original_line_end);
                edits
                    .edits
                    .replace(option.start + 1..option.end - 1, rendered);
            }
        }
    }
    Ok(edits)
}

fn render_axis_options(
    body: &str,
    base: &str,
    unit: &str,
    newline: &str,
    align: bool,
) -> Option<String> {
    let parts = top_level_parts(body)?;
    if parts.len() < 2 {
        return None;
    }
    let entries = parts
        .iter()
        .map(|part| {
            let field = body[part.clone()].trim();
            if field.is_empty() {
                return None;
            }
            let (key, value) = field.split_once('=').map_or((field, None), |(key, value)| {
                (key.trim_end(), Some(value.trim()))
            });
            (key.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b" /_:*.-".contains(&byte))
                && value.is_none_or(|value| {
                    !value.is_empty() && !value.contains(['%', '#', '^', '~', '$', '&'])
                }))
            .then_some((key, value))
        })
        .collect::<Option<Vec<_>>>()?;
    let width = entries
        .iter()
        .filter_map(|(key, value)| value.map(|_| UnicodeWidthStr::width(*key)))
        .max()
        .unwrap_or(0);
    let trailing_comma = body.trim_end().ends_with(',');
    let mut output = String::new();
    for (index, (key, value)) in entries.iter().enumerate() {
        output.push_str(newline);
        output.push_str(base);
        output.push_str(unit);
        output.push_str(key);
        if let Some(value) = value {
            if align {
                output.extend(std::iter::repeat_n(
                    ' ',
                    width - UnicodeWidthStr::width(*key) + 1,
                ));
                output.push_str("= ");
            } else {
                output.push('=');
            }
            output.push_str(value);
        }
        if index + 1 < entries.len() || trailing_comma {
            output.push(',');
        }
    }
    output.push_str(newline);
    output.push_str(base);
    Some(output)
}

struct PrefixMatches {
    ends: Vec<usize>,
    cursor: usize,
}

impl PrefixMatches {
    fn new(source: &str, patterns: impl IntoIterator<Item = String>) -> Self {
        let mut ends = Vec::new();
        for pattern in patterns {
            ends.extend(
                source
                    .match_indices(&pattern)
                    .map(|(start, _)| start + pattern.len()),
            );
        }
        ends.sort_unstable();
        Self { ends, cursor: 0 }
    }

    fn contains_before(&mut self, position: usize) -> bool {
        while self
            .ends
            .get(self.cursor)
            .is_some_and(|&end| end <= position)
        {
            self.cursor += 1;
        }
        self.cursor != 0
    }
}

fn reader_override_needles() -> Vec<String> {
    ["pgfkeys", "pgfplotsset", "tikzset"]
        .into_iter()
        .flat_map(|reader| {
            [
                format!(r"\let\{reader}"),
                format!(r"\def\{reader}"),
                format!(r"\gdef\{reader}"),
                format!(r"\edef\{reader}"),
                format!(r"\xdef\{reader}"),
                format!(r"\newcommand{{\{reader}}}"),
                format!(r"\renewcommand{{\{reader}}}"),
                format!(r"\providecommand{{\{reader}}}"),
                format!(r"\DeclareRobustCommand{{\{reader}}}"),
            ]
        })
        .collect()
}

pub fn plot_environment(name: &str) -> bool {
    matches!(
        name,
        "axis"
            | "semilogxaxis"
            | "semilogyaxis"
            | "loglogaxis"
            | "polaraxis"
            | "ternaryaxis"
            | "smithchartaxis"
            | "smithchart"
            | "groupplot"
    )
}

fn render_options(
    body: &str,
    base: &str,
    unit: &str,
    newline: &str,
    align: bool,
) -> Option<String> {
    if body.contains(['%', '\\', '#', '^', '~', '$', '&']) {
        return None;
    }
    let parts = top_level_parts(body)?;
    let trailing_comma = body.trim_end().ends_with(',');
    let mut entries = Vec::new();
    let mut saw_error = false;
    let mut in_errors = false;
    let mut width = 0;
    for (index, part) in parts.iter().enumerate() {
        // All parser offsets are relative to the option body.
        let field = body[part.clone()].trim();
        if field.is_empty() && trailing_comma && index + 1 == parts.len() {
            continue;
        }
        let (key, value) = field.split_once('=').map_or((field, None), |(key, value)| {
            (key.trim_end(), Some(value.trim()))
        });
        if key == "error bars/.cd" || key == "/pgfplots/error bars/.cd" {
            if value.is_some() {
                return None;
            }
            in_errors = true;
            saw_error = true;
        } else if key == "/pgfplots/.cd" {
            if value.is_some() {
                return None;
            }
            in_errors = false;
        } else if let Some(error) = key
            .strip_prefix("error bars/")
            .or_else(|| key.strip_prefix("/pgfplots/error bars/"))
        {
            if !error_key(error, value) {
                return None;
            }
            saw_error = true;
        } else if in_errors && !key.starts_with('/') {
            if !error_key(key, value) {
                return None;
            }
            saw_error = true;
        } else if !plot_key(key.strip_prefix("/pgfplots/").unwrap_or(key), value) {
            return None;
        }
        if value.is_some_and(|value| value.is_empty() || !static_value(value)) {
            return None;
        }
        if value.is_some() {
            width = width.max(UnicodeWidthStr::width(key));
        }
        entries.push((key, value));
    }
    if !saw_error || entries.len() < 2 {
        return None;
    }
    let mut output = String::new();
    for (index, (key, value)) in entries.iter().enumerate() {
        output.push_str(newline);
        output.push_str(base);
        output.push_str(unit);
        output.push_str(key);
        if let Some(value) = value {
            if align {
                output.extend(std::iter::repeat_n(
                    ' ',
                    width - UnicodeWidthStr::width(*key) + 1,
                ));
                output.push_str("= ");
            } else {
                output.push('=');
            }
            output.push_str(value);
        }
        if index + 1 < entries.len() || trailing_comma {
            output.push(',');
        }
    }
    output.push_str(newline);
    output.push_str(base);
    Some(output)
}

fn error_key(key: &str, value: Option<&str>) -> bool {
    if matches!(
        key,
        "error bar style" | "error mark options" | "error mark" | "allow name path"
    ) {
        return value.is_some();
    }
    let Some((axis, kind)) = key.split_once(' ') else {
        return false;
    };
    if !matches!(axis, "x" | "y" | "z") {
        return false;
    }
    match kind {
        "dir" => value.is_some_and(|value| matches!(value, "plus" | "minus" | "both" | "none")),
        "explicit" | "explicit relative" => value.is_none(),
        "fixed" | "fixed relative" => value.is_some(),
        _ => false,
    }
}

fn plot_key(key: &str, value: Option<&str>) -> bool {
    match key {
        "color"
        | "draw"
        | "fill"
        | "mark"
        | "mark options"
        | "mark size"
        | "line width"
        | "opacity"
        | "draw opacity"
        | "fill opacity"
        | "smooth"
        | "samples"
        | "domain"
        | "restrict x to domain"
        | "restrict y to domain" => value.is_some(),
        "only marks" | "no marks" | "thin" | "thick" | "very thick" | "ultra thick" | "solid"
        | "dashed" | "dotted" => value.is_none(),
        _ => false,
    }
}

fn static_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b" \t\r\n{},.:-+*/=()!_".contains(&byte))
}

fn top_level_parts(source: &str) -> Option<Vec<std::ops::Range<usize>>> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut cursor = 0;
    let mut parens = 0usize;
    while cursor < source.len() {
        match source.as_bytes()[cursor] {
            b'%' | b'\\' | b'}' | b'[' | b']' => return None,
            b'{' => cursor = syntax::balanced_end(source, cursor, b'{', b'}')?,
            b'(' => {
                parens += 1;
                cursor += 1;
            }
            b')' => {
                parens = parens.checked_sub(1)?;
                cursor += 1;
            }
            b',' if parens == 0 => {
                parts.push(start..cursor);
                start = cursor + 1;
                cursor += 1;
            }
            _ => cursor += 1,
        }
    }
    if parens != 0 {
        return None;
    }
    parts.push(start..source.len());
    Some(parts)
}

fn display_width(line: &str, tab_width: usize) -> usize {
    line.split('\t')
        .enumerate()
        .fold(0, |column, (index, part)| {
            let column = if index == 0 {
                column
            } else {
                column + tab_width - column % tab_width
            };
            column + UnicodeWidthStr::width(part)
        })
}
