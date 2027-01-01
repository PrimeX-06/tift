//! Literal option layouts for selected package declarations and review notes.

use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, packages, syntax};
use std::ops::Range;

pub(super) fn is_active(source: &str) -> bool {
    [
        r"\DeclareFloatingEnvironment",
        r"\DeclareCaptionStyle",
        r"\todo",
        r"\bookmark",
        r"\acsetup",
        r"\setbeamercolor",
    ]
    .iter()
    .any(|command| source.contains(command))
}

#[expect(
    clippy::too_many_lines,
    reason = "Selected package declarations share one validation and edit-collection pass."
)]
pub(super) fn edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Vec<(Range<usize>, String)>, FormatError> {
    let settings = &config.config;
    if settings.arguments.mode == crate::argument_layout::ArgumentsMode::Preserve
        || !settings.arguments.split_commas
        || !settings.breaks.enabled
        || !settings.syntax.entry_short_verbs.is_empty()
        || settings.syntax.special.iter().any(|rule| rule.verbatim)
    {
        return Ok(Vec::new());
    }
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let mut edits = Vec::new();
    for crate::parse_context::Control {
        token,
        name,
        end,
        depth,
        ..
    } in parsed.controls(&analysis)
    {
        let name = if name == "setbeamercolor*" {
            if settings.arguments.rules.contains_key(name)
                || settings.syntax.commands.contains_key(name)
                || settings
                    .protect
                    .commands
                    .iter()
                    .any(|command| command == name)
            {
                continue;
            }
            "setbeamercolor"
        } else {
            name
        };
        if matches!(
            name,
            "bookmark" | "bookmarksetup" | "acsetup" | "setbeamercolor"
        ) && (depth != 0 || settings.breaks.rules.contains_key(name))
        {
            continue;
        }
        let (package, signature) = match name {
            "DeclareFloatingEnvironment" => ("newfloat", "om"),
            "DeclareCaptionStyle" => ("caption", "mom"),
            "todo" => ("todonotes", "om"),
            "bookmark" => ("bookmark", "om"),
            "bookmarksetup" => ("bookmark", "m"),
            "acsetup" => ("acro", "m"),
            "setbeamercolor"
                if settings.beamer.breaks_for(name)
                    && analysis.model().document_class() == Some("beamer") =>
            {
                ("beamer", "mm")
            }
            _ => continue,
        };
        if config.config.arguments.rules.contains_key(name)
            || !super::super::repeated::known_call(
                source,
                token.span.start,
                name,
                package,
                config,
                &analysis,
                &parsed.protected,
            )
        {
            continue;
        }
        let groups =
            crate::layout::signature_argument_ranges(source, end..source.len(), signature.bytes());
        if groups.last().is_none_or(|last| {
            let line_end = syntax::line_end(source, last.end);
            let tail = source[last.end..line_end].trim();
            !(tail.is_empty() || tail.starts_with('%'))
        }) {
            continue;
        }
        let targets: Vec<&Range<usize>> = match (name, groups.as_slice()) {
            ("DeclareFloatingEnvironment", [keys, id])
                if is_group(source, keys, b'[') && is_group(source, id, b'{') =>
            {
                vec![keys]
            }
            ("DeclareCaptionStyle", [id, keys, settings])
                if is_group(source, id, b'{')
                    && is_group(source, keys, b'[')
                    && is_group(source, settings, b'{') =>
            {
                vec![keys, settings]
            }
            ("DeclareCaptionStyle", [id, settings])
                if is_group(source, id, b'{') && is_group(source, settings, b'{') =>
            {
                vec![settings]
            }
            ("bookmarksetup" | "acsetup", [keys]) if is_group(source, keys, b'{') => vec![keys],
            ("setbeamercolor", [id, keys])
                if is_group(source, id, b'{') && is_group(source, keys, b'{') =>
            {
                vec![keys]
            }
            ("todo" | "bookmark", [keys, note])
                if is_group(source, keys, b'[') && is_group(source, note, b'{') =>
            {
                vec![keys]
            }
            _ => continue,
        };
        let last_end = groups.last().expect("complete call").end;
        let header_end = if name == "todo" {
            groups[1].start
        } else {
            last_end
        };
        if source[end..header_end].contains(['%', '#', '^']) {
            continue;
        }
        let first = parsed
            .protected
            .partition_point(|span| span.end <= token.span.start);
        if !parsed.protected[first..]
            .iter()
            .take_while(|span| span.start < groups.last().expect("complete call").end)
            .all(|span| {
                groups.iter().any(|group| group.start == span.start)
                    && groups.iter().any(|group| group.end == span.end)
            })
        {
            continue;
        }
        let line_start = syntax::line_start(source, token.span.start);
        let over_width = source[line_start..last_end].lines().any(|line| {
            super::super::column(line, config.config.indent.width) > config.config.layout.columns
        });
        if config.config.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
            && (config.config.wrap.mode == crate::wrap::WrapMode::Preserve
                || !over_width
                    && !targets
                        .iter()
                        .any(|target| source[(*target).clone()].contains('\n')))
        {
            continue;
        }
        for target in targets {
            let Some(text) = render(source, target, name, config, &analysis) else {
                continue;
            };
            if text != source[target.clone()] {
                edits.push((target.clone(), text));
            }
        }
    }
    Ok(edits)
}

fn is_group(source: &str, group: &Range<usize>, opening: u8) -> bool {
    source.as_bytes().get(group.start) == Some(&opening)
}

fn render(
    source: &str,
    group: &Range<usize>,
    command: &str,
    config: &CompiledConfig,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> Option<String> {
    let body = &source[group.start + 1..group.end - 1];
    if body.contains(['%', '#', '^', '$', '&', '~'])
        || (body.contains(['[', ']']) && command != "bookmarksetup")
        || body.contains("\n\n")
    {
        return None;
    }
    let entries = packages::keys::definition_entries(body);
    if entries.len() < 2 {
        return None;
    }
    let optional = source.as_bytes()[group.start] == b'[';
    let kind = if optional {
        "optional-argument"
    } else {
        "mandatory-argument"
    };
    let before = source[..group.start].rsplit('\n').next()?;
    let base = &before[..before.len() - before.trim_start_matches([' ', '\t']).len()];
    let unit = config.config.indent.unit(kind, "argument");
    if config.config.indent.maximum.is_some_and(|maximum| {
        super::super::column(&format!("{base}{unit}"), config.config.indent.width) > maximum
    }) {
        return None;
    }
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let opening = if optional { '[' } else { '{' };
    let closing = if optional { ']' } else { '}' };
    let mut output = String::from(opening);
    for entry in &entries {
        let spelling = body[entry.clone()].trim_matches([' ', '\t', '\r', '\n']);
        if spelling.contains(['\r', '\n']) {
            return None;
        }
        if !safe_entry(command, spelling, config, analysis) {
            return None;
        }
        output.push_str(newline);
        output.push_str(base);
        output.push_str(&unit);
        output.push_str(spelling);
    }
    output.push_str(newline);
    output.push_str(base);
    output.push(closing);
    Some(output)
}

fn safe_entry(
    command: &str,
    entry: &str,
    config: &CompiledConfig,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> bool {
    let field = entry.strip_suffix(',').unwrap_or(entry).trim();
    let (key, value) = field.split_once('=').map_or((field, None), |(key, value)| {
        (key.trim(), Some(value.trim()))
    });
    if !allowed_key(command, key) {
        return false;
    }
    if value.is_none()
        && matches!(
            (command, key),
            ("acsetup", "index" | "list/local" | "make-links")
                | (
                    "bookmark" | "bookmarksetup",
                    "keeplevel" | "bold" | "italic" | "startatroot" | "open"
                )
        )
    {
        return true;
    }
    if command == "bookmarksetup"
        && key == "color"
        && let Some(rgb) = value.and_then(|text| text.strip_prefix("[rgb]{")?.strip_suffix('}'))
    {
        return rgb.split(',').count() == 3
            && rgb.split(',').all(|part| {
                part.trim()
                    .parse::<f64>()
                    .is_ok_and(|component| (0.0..=1.0).contains(&component))
            });
    }
    if command == "acsetup"
        && key == "format"
        && let Some(selector) = value.and_then(|text| text.strip_prefix('\\'))
    {
        return matches!(selector, "emph" | "itshape" | "bfseries" | "scshape")
            && !analysis.declared_commands().contains(selector)
            && !config.config.syntax.commands.contains_key(selector);
    }
    if matches!(
        (command, key),
        (
            "todo",
            "inline"
                | "noinline"
                | "fancyline"
                | "nofancyline"
                | "line"
                | "noline"
                | "list"
                | "nolist"
                | "disable"
                | "nodisable"
                | "shadow"
                | "noshadow"
                | "prepend"
                | "noprepend"
                | "noauthor"
                | "nocaption"
                | "inlinepar"
                | "noinlinepar"
        ) | ("DeclareFloatingEnvironment", "without")
    ) {
        return value.is_none_or(str::is_empty);
    }
    let Some(value) = value else {
        return false;
    };
    if command == "todo" && key == "size" && value.starts_with('\\') {
        let selector = &value[1..];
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
        ) && !analysis.declared_commands().contains(selector)
            && !config.config.syntax.commands.contains_key(selector)
            && !config.config.arguments.rules.contains_key(selector)
            && !config
                .config
                .protect
                .commands
                .iter()
                .any(|name| name == selector);
    }
    !value.is_empty()
        && value.chars().all(|character| {
            character.is_alphanumeric() || " \t{},.=+-:*/!()'\"".contains(character)
        })
}

fn todo_key(key: &str) -> bool {
    matches!(
        key,
        "inline"
            | "noinline"
            | "fancyline"
            | "noline"
            | "line"
            | "nofancyline"
            | "list"
            | "nolist"
            | "color"
            | "linecolor"
            | "textcolor"
            | "bordercolor"
            | "backgroundcolor"
            | "author"
            | "caption"
            | "size"
            | "prepend"
            | "noprepend"
            | "noauthor"
            | "nocaption"
            | "disable"
            | "nodisable"
            | "shadow"
            | "noshadow"
            | "inlinepar"
            | "noinlinepar"
            | "inlinewidth"
            | "tickmarkheight"
            | "figwidth"
            | "figheight"
            | "figcolor"
    )
}

fn allowed_key(command: &str, key: &str) -> bool {
    match command {
        "bookmark" | "bookmarksetup" => matches!(
            key,
            "level"
                | "rellevel"
                | "keeplevel"
                | "startatroot"
                | "dest"
                | "named"
                | "page"
                | "view"
                | "uri"
                | "gotor"
                | "color"
                | "bold"
                | "italic"
                | "open"
                | "openlevel"
        ),
        "setbeamercolor" => matches!(key, "use" | "parent" | "fg" | "bg"),
        "acsetup" => matches!(
            key,
            "make-links"
                | "index"
                | "index/use"
                | "format"
                | "list/local"
                | "list/display"
                | "list/exclude"
                | "list/include"
                | "list/name"
                | "first-style"
                | "single-style"
        ),
        "DeclareFloatingEnvironment" => matches!(
            key,
            "fileext"
                | "name"
                | "placement"
                | "within"
                | "chapterlistsgaps"
                | "listname"
                | "autorefname"
                | "legendname"
                | "without"
        ),
        "DeclareCaptionStyle" => matches!(
            key,
            "format"
                | "labelformat"
                | "labelsep"
                | "justification"
                | "font"
                | "labelfont"
                | "textfont"
                | "margin"
                | "width"
                | "skip"
                | "position"
                | "list"
                | "indention"
                | "indent"
                | "parindent"
                | "hangindent"
                | "singlelinecheck"
        ),
        "todo" => todo_key(key),
        _ => false,
    }
}
