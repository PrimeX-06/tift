use super::{BTreeMap, BlockKind, CompiledConfig, ParsedText, syntax};
use crate::config::Config;

pub(super) fn page_style_bodies(
    source: &str,
    settings: &Config,
    parsed: &ParsedText,
    limit: usize,
) -> Vec<std::ops::Range<usize>> {
    if !source[..limit].contains(r"\makepsmarks")
        || settings.code.macro_bodies == crate::code_layout::MacroMode::Preserve
        || settings.syntax.commands.contains_key("makepsmarks")
    {
        return Vec::new();
    }
    let analysis = parsed.analysis(settings);
    if analysis.declared_commands().contains("makepsmarks") {
        return Vec::new();
    }
    parsed
        .controls(&analysis)
        .take_while(|command| command.token.span.start < limit)
        .filter(|command| command.depth == 0 && command.name == "makepsmarks")
        .filter_map(|command| {
            let header = crate::packages::page_styles::command_header_end(
                source,
                command.name,
                command.end,
            )?;
            let start = crate::trivia::header_trivia_end(source, header, limit)?;
            let end = syntax::balanced_end(&source[..limit], start, b'{', b'}')?;
            Some(start..end)
        })
        .collect()
}

pub(super) fn normalized_lines(
    source: &str,
    config: &CompiledConfig,
    parsed: &ParsedText,
) -> BTreeMap<usize, String> {
    let settings = &config.config;
    let mut lines = BTreeMap::new();
    if !settings.preamble.indent
        || !source.contains(r"\set") && !source.trim_start().starts_with(r"\iffalse meta-comment")
        || parsed.analysis(settings).has_translation_risk()
    {
        return lines;
    }
    if source.trim_start().starts_with(r"\iffalse meta-comment") {
        metadata(source, settings, parsed, &mut lines);
    }
    if !source.contains(r"\setmathfont")
        && !source.contains(r"\setmainfont")
        && !source.contains(r"\setsansfont")
        && !source.contains(r"\setmonofont")
    {
        return lines;
    }
    let analysis = parsed.analysis(settings);
    let document = parsed
        .blocks
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|block| block.kind == BlockKind::Environment && block.name == "document")
        .map_or(source.len(), |block| block.begin.start);
    for command in parsed.controls(&analysis) {
        let at = command.token.span.start;
        if at >= document {
            break;
        }
        if command.depth != 0
            || !matches!(
                command.name,
                "setmathfont" | "setmainfont" | "setsansfont" | "setmonofont"
            )
            || analysis.declared_commands().contains(command.name)
            || settings.syntax.commands.contains_key(command.name)
            || settings
                .protect
                .commands
                .iter()
                .any(|name| name == command.name)
            || syntax::is_protected(at, &parsed.protected)
            || !source[syntax::line_start(source, at)..at].trim().is_empty()
        {
            continue;
        }
        let Some(groups) = crate::syntax::xparse::Signature::parse("omo")
            .and_then(|signature| signature.slot_ranges(source, command.end..document))
        else {
            continue;
        };
        for group in groups.into_iter().filter(|group| group.slot != 1) {
            let value = &source[group.body.clone()];
            if !value.contains('\n') || value.contains(['%', '\\', '#', '$', '~', '&']) {
                continue;
            }
            let indent = settings.indent.unit("optional-argument", command.name);
            let mut offset = syntax::line_end(source, group.body.start);
            while offset < group.range.end {
                let end = syntax::line_end(source, offset);
                let line = &source[offset..end];
                let text = line.trim_start_matches([' ', '\t']);
                let prefix = if text.starts_with(']') || text.trim().is_empty() {
                    ""
                } else {
                    &indent
                };
                let body = text.trim_end_matches(['\r', '\n']);
                let content = if settings.whitespace.remove_trailing
                    && (end <= group.range.end || source[group.range.end..end].trim().is_empty())
                {
                    body.trim_end_matches([' ', '\t'])
                } else {
                    body
                };
                lines.insert(offset, format!("{prefix}{content}{}", &text[body.len()..]));
                offset = end;
            }
        }
    }
    lines
}

fn metadata(
    source: &str,
    settings: &Config,
    parsed: &ParsedText,
    lines: &mut BTreeMap<usize, String>,
) {
    let start = source.len() - source.trim_start().len();
    let body = syntax::line_end(source, start);
    if source[start..body].trim_end() != r"\iffalse meta-comment"
        || syntax::is_protected(start, &parsed.protected)
        || !syntax::is_protected(body, &parsed.protected)
        || settings.syntax.commands.contains_key("iffalse")
    {
        return;
    }
    let Some(marker) = source[body..].find('\\').map(|pos| body + pos) else {
        return;
    };
    let end = syntax::line_start(source, marker);
    if source[end..syntax::line_end(source, marker)].trim() != r"\fi"
        || source[body..end].contains(['%', '{', '}', '#', '$', '&', '~'])
    {
        return;
    }
    let mut blanks = 0;
    let mut offset = body;
    while offset <= marker {
        let next = syntax::line_end(source, offset);
        let line = &source[offset..next];
        let content = line.trim_end_matches(['\r', '\n']);
        let mut normal = content
            .split_ascii_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !settings.whitespace.remove_trailing && !normal.is_empty() {
            normal.push_str(&content[content.trim_end_matches([' ', '\t']).len()..]);
        }
        if normal.is_empty() {
            blanks += 1;
        } else {
            blanks = 0;
        }
        if settings
            .whitespace
            .blank_lines
            .limit()
            .is_none_or(|limit| blanks <= limit)
        {
            normal.push_str(&line[content.len()..]);
        }
        lines.insert(offset, normal);
        offset = next;
    }
}
