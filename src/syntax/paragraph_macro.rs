use super::{MacroDefinition, balanced_end, command_at, macro_body, skip_space};
use crate::Config;

fn safe_controls(text: &str, config: &Config) -> bool {
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find('\\') {
        let Some((name, end)) = command_at(text, cursor + offset) else {
            return false;
        };
        let name = name.trim_end_matches('*');
        if matches!(
            name,
            "catcode"
                | "obeyspaces"
                | "obeylines"
                | "scantokens"
                | "endlinechar"
                | "ExplSyntaxOn"
                | "verb"
                | "Verb"
                | "begin"
                | "end"
                | "string"
                | "expandafter"
                | "csname"
                | "edef"
                | "xdef"
                | "let"
                | "futurelet"
                | "\n"
                | "\r"
        ) || config.protect.commands.iter().any(|entry| entry == name)
            || config.syntax.commands.contains_key(name)
        {
            return false;
        }
        cursor = end;
    }
    true
}

fn spacing_end(body: &str) -> Option<(usize, bool)> {
    let ("par", end) = command_at(body, 0)? else {
        return None;
    };
    let ("addvspace", end) = command_at(body, skip_space(body, end))? else {
        return None;
    };
    let argument = skip_space(body, end);
    if let Some((name, end)) = command_at(body, argument) {
        return name
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic())
            .then_some((end, true));
    }
    balanced_end(body, argument, b'{', b'}').map(|end| (end, false))
}

fn local_definition(group: &str) -> Option<(usize, usize)> {
    let mut cursor = 0;
    while let Some(offset) = group[cursor..].find('\\') {
        let start = cursor + offset;
        let (name, end) = command_at(group, start)?;
        if matches!(name, "def" | "gdef") {
            let (_, target_end) = command_at(group, skip_space(group, end))?;
            let body = macro_body(group, name, end)?;
            if body.start != skip_space(group, target_end) {
                return None;
            }
            return Some((start, body.end));
        }
        cursor = end;
    }
    None
}

const fn guard(adjacent: bool) -> &'static str {
    if adjacent { "%" } else { "" }
}

pub(super) fn layout(
    source: &str,
    definition: &MacroDefinition,
    base: &str,
    config: &Config,
) -> Option<String> {
    if !config.breaks.enabled || !matches!(definition.name.as_str(), "def" | "gdef") {
        return None;
    }
    let range = definition.bodies.first()?;
    let body = &source[range.clone()];
    let declaration = &source[definition.start..range.end];
    if !body.starts_with(r"\par")
        || !body.contains('\n')
        || declaration.contains('%')
        || declaration.contains("^^")
        || body
            .chars()
            .any(|ch| ch.is_whitespace() && !matches!(ch, ' ' | '\t' | '\r' | '\n'))
        || body.lines().any(|line| line.trim().is_empty())
        || !safe_controls(declaration, config)
    {
        return None;
    }
    let (spacing, control_word) = spacing_end(body)?;
    let open = skip_space(body, spacing);
    let close = balanced_end(body, open, b'{', b'}')?;
    if !body[close..].trim().is_empty() {
        return None;
    }
    let group = &body[open + 1..close - 1];
    let (start, end) = local_definition(group)?;
    let setup = group[..start].trim();
    let paragraph = group[end..].trim_start();
    if setup.is_empty()
        || setup.contains(['{', '}', '\n'])
        || command_at(paragraph, 0)?.0 != "noindent"
        || !paragraph.ends_with(r"\par")
        || paragraph.contains('\n')
    {
        return None;
    }
    let nested = group[start..end]
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    let unit = config.indent.unit("mandatory-argument", "argument");
    let outer = format!("{base}{unit}");
    let inner = format!("{outer}{unit}");
    let newline = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let space = body[r"\par".len()..spacing].trim_start();
    let after_space = guard(!control_word && spacing == open);
    let after_open = guard(!group.starts_with(char::is_whitespace));
    let after_setup = guard(!group[..start].ends_with(char::is_whitespace));
    let after_def = guard(!group[end..].starts_with(char::is_whitespace));
    let after_close = guard(close == body.len());
    Some(format!(
        "%{newline}{outer}\\par{newline}{outer}{space}{after_space}{newline}\
         {outer}{{{after_open}{newline}{inner}{setup}{after_setup}{newline}\
         {inner}{nested}{after_def}{newline}{inner}{paragraph}{newline}\
         {outer}}}{after_close}{newline}{base}"
    ))
}
