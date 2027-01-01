//! Split known biblatex driver calls without adding tokens to stored macro bodies.

use crate::{CompiledConfig, source_analysis::SourceAnalysis, syntax};
use std::ops::Range;

pub(super) fn format(
    source: &str,
    token: &syntax::LayoutToken,
    groups: &[Range<usize>],
    protected: &[Range<usize>],
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> Option<(Range<usize>, String)> {
    let [id, group] = groups else { return None };
    let settings = &config.config;
    let at = token.span.start;
    if !settings.breaks.enabled
        || !super::super::repeated::known_call(
            source,
            at,
            "DeclareBibliographyDriver",
            "biblatex",
            config,
            analysis,
            protected,
        )
        || !settings.syntax.entry_short_verbs.is_empty()
        || settings.syntax.special.iter().any(|rule| rule.verbatim)
        || source[at..group.end].contains(['#', '^'])
        || !groups.iter().all(|g| source.as_bytes()[g.start] == b'{')
        || !literal_name(&source[id.start + 1..id.end - 1])
        || !super::super::declaration_records::glossary_data(groups, protected, &(at..group.end))
        || !source[token.span.end..id.start]
            .trim_matches([' ', '\t'])
            .is_empty()
        || !source[id.end..group.start]
            .trim_matches([' ', '\t'])
            .is_empty()
    {
        return None;
    }
    let tail = source[group.end..syntax::line_end(source, group.end)].trim();
    if !tail.is_empty() && !tail.starts_with('%') {
        return None;
    }
    let line_start = syntax::line_start(source, at);
    let column = |text: &str| super::super::column(text, settings.indent.width);
    if settings.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
        && (settings.wrap.mode == crate::wrap::WrapMode::Preserve
            || !source[group.clone()].contains('\n')
                && column(&source[line_start..group.end]) <= settings.layout.columns)
    {
        return None;
    }
    let base = &source[line_start..at];
    let prefix = format!(
        "{base}{}",
        settings.indent.unit("mandatory-argument", "argument")
    );
    if settings
        .indent
        .maximum
        .is_some_and(|max| column(&prefix) > max)
    {
        return None;
    }
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let body = &source[group.start + 1..group.end - 1];
    let mut cursor = 0;
    let mut output = String::from("{");
    let mut count = 0;
    loop {
        let (start, has_space) = separator(body, cursor)?;
        // A bare endline after a brace contributes a space token to a macro.
        // Existing spaces remain spaces; adjacency and empty comments stay tokenless.
        if !has_space {
            output.push('%');
        }
        output.push_str(newline);
        if start == body.len() {
            output.push_str(base);
            break;
        }
        let (name, end) = syntax::command_at(body, start)?;
        if analysis.declared_commands().contains(name)
            || settings.syntax.commands.contains_key(name)
            || settings.arguments.rules.contains_key(name)
            || settings.protect.commands.iter().any(|key| key == name)
        {
            return None;
        }
        cursor = call_end(body, name, end)?;
        output.push_str(&prefix);
        output.push_str(&body[start..cursor]);
        count += 1;
    }
    output.push('}');
    (count >= 2 && output != source[group.clone()]).then(|| (group.clone(), output))
}

fn literal_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-:+/".contains(&b))
}

fn call_end(body: &str, name: &str, mut end: usize) -> Option<usize> {
    match name {
        "newunit" | "newblock" | "finentry" => return Some(end),
        "usebibmacro" | "printfield" | "printnames" | "printlist" | "setunit" | "setunit*" => (),
        _ => return None,
    }
    // Keep the supported grammar narrow: one optional format and one braced
    // argument. Extended name/list ranges and parameterized bibmacros stay opaque.
    end += body[end..].len() - body[end..].trim_start_matches([' ', '\t']).len();
    if matches!(name, "printfield" | "printnames" | "printlist")
        && body.as_bytes().get(end) == Some(&b'[')
    {
        let close = syntax::balanced_end(body, end, b'[', b']')?;
        if !literal_name(&body[end + 1..close - 1]) {
            return None;
        }
        end = close;
        end += body[end..].len() - body[end..].trim_start_matches([' ', '\t']).len();
    }
    let close = syntax::balanced_end(body, end, b'{', b'}')?;
    let value = &body[end + 1..close - 1];
    if name == "usebibmacro" {
        // These standard.bbx macros consume no arguments following their name.
        if !matches!(
            value,
            "bibindex"
                | "begentry"
                | "finentry"
                | "title"
                | "author/translator+others"
                | "author/editor+others/translator+others"
                | "byauthor"
                | "bytranslator+others"
                | "byeditor+others"
                | "journal+issuetitle"
                | "maintitle+title"
                | "publisher+location+date"
                | "note+pages"
                | "chapter+pages"
                | "doi+eprint+url"
                | "pageref"
        ) {
            return None;
        }
    } else if name.starts_with("print") && !literal_name(value) {
        return None;
    }
    // Real comments and catcode-sensitive constructs inside arguments are left opaque.
    (!value.contains(['%', '#', '^'])).then_some(close)
}

fn separator(body: &str, mut cursor: usize) -> Option<(usize, bool)> {
    let mut has_space = false;
    let mut newlines = 0;
    loop {
        match body.as_bytes().get(cursor) {
            Some(b' ' | b'\t' | b'\r') => {
                has_space = true;
                cursor += 1;
            }
            Some(b'\n') => {
                has_space = true;
                newlines += 1;
                if newlines > 1 {
                    return None;
                }
                cursor += 1;
            }
            Some(b'%') => {
                let newline = body[cursor..].find('\n')? + cursor;
                if !body[cursor + 1..newline].trim_end_matches('\r').is_empty() {
                    return None;
                }
                cursor = newline + 1;
                // Leading indentation after a suppressed endline is ignored by TeX.
                cursor +=
                    body[cursor..].len() - body[cursor..].trim_start_matches([' ', '\t']).len();
            }
            _ => return Some((cursor, has_space)),
        }
    }
}
