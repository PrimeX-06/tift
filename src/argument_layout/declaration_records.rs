//! Layout of literal records within standalone declarations.

use crate::{CompiledConfig, trivia};
use std::ops::Range;

pub(super) fn glossary_data(
    groups: &[Range<usize>],
    protected: &[Range<usize>],
    command: &Range<usize>,
) -> bool {
    if groups.len() != 2 {
        return false;
    }
    let first = protected.partition_point(|span| span.end <= command.start);
    protected[first..]
        .iter()
        .take_while(|span| span.start < command.end)
        .all(|span| {
            groups.contains(span)
                || (span.start == groups[0].start
                    && span.end == groups[1].end
                    && groups[0].end == groups[1].start)
        })
}

pub(super) fn format(
    name: &str,
    group: &str,
    base: &str,
    newline: &str,
    expand: bool,
    config: &CompiledConfig,
) -> Option<String> {
    let indent = &config.config.indent;
    let unit = indent.unit("mandatory-argument", "argument");
    let options = &config.config.arguments;
    let body = &group[1..group.len() - 1];
    let rows = match name {
        "newglossaryentry"
        | "provideglossaryentry"
        | "longnewglossaryentry"
        | "longprovideglossaryentry"
            if expand =>
        {
            if body
                .match_indices('%')
                .any(|(at, _)| !crate::syntax::is_escaped(body, at))
            {
                if !options.align_equals || body.contains("tift:") || body.contains("tex-fmt:") {
                    return None;
                }
                let aligned = super::align_group_equals(group, config, None, None)?;
                return Some(aligned[1..aligned.len() - 1].to_owned());
            }
            glossary(body, options.align_equals)?
        }
        "lstdefinelanguage" if expand && !body.contains('%') => {
            glossary(body, options.align_equals)?
        }
        "hyphenation" => {
            let words: Vec<_> = body.split_ascii_whitespace().collect();
            if (!expand && words.len() < 4)
                || !words
                    .iter()
                    .all(|word| word.chars().all(|c| c.is_alphabetic() || c == '-'))
            {
                return None;
            }
            words.into_iter().map(str::to_owned).collect()
        }
        "DeclareFontShape" => {
            let width = config.config.wrap.columns;
            let margin = super::column(base, indent.width) + super::column(&unit, indent.width);
            font_sizes(body, width.saturating_sub(margin))?
        }
        _ => return None,
    };
    let wrap_description = name.ends_with("glossaryentry")
        && matches!(
            config.config.wrap.mode.as_str(),
            "wrap" | "rewrap" | "stable"
        );
    if rows.is_empty() || rows.len() < 2 && !wrap_description && name != "lstdefinelanguage" {
        return None;
    }
    let mut out = String::new();
    let prefix = format!("{base}{unit}");
    for row in rows {
        out.push_str(newline);
        out.push_str(base);
        out.push_str(&unit);
        let formatted = if name == "lstdefinelanguage" {
            keyword_row(&row, &prefix, &unit, newline, config)
        } else if wrap_description {
            description_row(&row, &prefix, newline, config)
        } else {
            None
        };
        out.push_str(formatted.as_deref().unwrap_or(&row));
    }
    out.push_str(newline);
    out.push_str(base);
    Some(out)
}

pub(super) fn literal_glossary_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn glossary(body: &str, align_equals: bool) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    let mut widest = 0;
    for span in crate::packages::keys::definition_entries(body) {
        let raw = &body[span];
        let end = raw
            .trim_end_matches(|c: char| c.is_ascii_whitespace())
            .len();
        if end != raw.len() && crate::syntax::is_escaped(raw, end) {
            return None;
        }
        let entry = raw[..end].trim_start_matches(|c: char| c.is_ascii_whitespace());
        if entry.is_empty() {
            continue;
        }
        let (key, value) = entry.split_once('=')?;
        let key = key.trim_end_matches([' ', '\t']);
        if !literal_glossary_key(key) || value.strip_suffix(',').unwrap_or(value).trim().is_empty()
        {
            return None;
        }
        widest = widest.max(key.len());
        fields.push((entry, key, value));
    }
    Some(
        fields
            .into_iter()
            .map(|(entry, key, value)| {
                if !align_equals || widest > 4096 {
                    return entry.to_owned();
                }
                let value = value.trim_start_matches([' ', '\t']);
                let space = if value.starts_with(['\r', '\n']) {
                    ""
                } else {
                    " "
                };
                format!("{key:<widest$} ={space}{value}")
            })
            .collect(),
    )
}

fn valid_size(selector: &str) -> bool {
    let number = |s: &str| {
        !s.is_empty()
            && s.bytes().any(|b| b.is_ascii_digit())
            && s.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            && s.matches('.').count() <= 1
    };
    if let Some((from, to)) = selector.split_once('-') {
        (from.is_empty() || number(from)) && (to.is_empty() || number(to))
    } else {
        number(selector)
    }
}

fn font_sizes(body: &str, columns: usize) -> Option<Vec<String>> {
    // The NFSS table may use % to suppress a line ending between selectors.
    // Keep authored comments and executable font specifications opaque.
    if body.split_inclusive('\n').any(|line| {
        line.split_once('%')
            .is_some_and(|(_, comment)| !comment.trim().is_empty())
    }) {
        return None;
    }
    let mut pos = trivia::skip(body, 0);
    let mut records = Vec::new();
    let mut widest = 0;
    while pos < body.len() {
        let mut sizes = String::new();
        while body[pos..].starts_with('<') {
            let end = pos + body[pos..].find('>')?;
            if !valid_size(&body[pos + 1..end]) {
                return None;
            }
            sizes.push_str(&body[pos..=end]);
            pos = trivia::skip(body, end + 1);
        }
        if sizes.is_empty() {
            return None;
        }
        let end = body[pos..].find(['<', '%']).map_or(body.len(), |i| pos + i);
        let font = body[pos..end].trim_matches(|c: char| c.is_ascii_whitespace());
        if font.is_empty()
            || !font
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/.-_+*[] \t".contains(&c))
        {
            return None;
        }
        widest = widest.max(sizes.len());
        records.push((sizes, font));
        pos = trivia::skip(body, end);
    }
    Some(
        records
            .into_iter()
            .map(|(sizes, font)| {
                if widest + 1 + font.len() <= columns {
                    format!("{sizes:<widest$} {font}")
                } else {
                    format!("{sizes} {font}")
                }
            })
            .collect(),
    )
}

fn braced_field<'a>(row: &'a str, field: &str) -> Option<(&'a str, &'a str, &'a str)> {
    let (key, value) = row.split_once('=')?;
    if key.trim() != field {
        return None;
    }
    let value = value.trim_start();
    let end = crate::syntax::literal_group_end(value, 0)?;
    let offset = row.len() - value.len();
    Some((
        &row[..offset + 1],
        &value[1..end - 1],
        &row[offset + end - 1..],
    ))
}

fn description_row(
    row: &str,
    prefix: &str,
    newline: &str,
    config: &CompiledConfig,
) -> Option<String> {
    let (header, text, tail) = braced_field(row, "description")?;
    if text.contains(['\\', '{', '}', '$', '%', '#', '~', '&', '^', '_'])
        || text.trim() != text
        || text.lines().any(|l| l.trim().is_empty())
    {
        return None;
    }
    let tab = config.config.indent.width;
    let margin = super::column(prefix, tab) + super::column(header, tab);
    let mut column = margin;
    let mut out = header.to_owned();
    let mut words = text.split_ascii_whitespace().peekable();
    let mut first = true;
    while let Some(word) = words.next() {
        let width = super::column(word, tab);
        if !first {
            if column
                + 1
                + width
                + if words.peek().is_none() {
                    tail.len()
                } else {
                    0
                }
                > config.config.wrap.columns
            {
                out.push_str(newline);
                out.extend(std::iter::repeat_n(' ', margin));
                column = margin;
            } else {
                out.push(' ');
                column += 1;
            }
        }
        out.push_str(word);
        column += width;
        first = false;
    }
    out.push_str(tail);
    Some(out)
}

fn keyword_row(
    row: &str,
    prefix: &str,
    unit: &str,
    newline: &str,
    config: &CompiledConfig,
) -> Option<String> {
    let (header, text, tail) = braced_field(row, "morekeywords")?;
    let tab = config.config.indent.width;
    if !text.contains('\n')
        && super::column(prefix, tab) + super::column(row, tab) <= config.config.wrap.columns
    {
        return None;
    }
    let mut out = header.to_owned();
    let margin = super::column(prefix, tab) + super::column(unit, tab);
    let mut width = 0;
    for part in text.split_inclusive(',') {
        let word = part.trim().trim_end_matches(',').trim();
        if word.is_empty()
            || !word
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
        {
            return None;
        }
        let comma = part.trim_end().ends_with(',');
        let length = super::column(word, tab) + usize::from(comma);
        if width == 0 || width + length > config.config.wrap.columns {
            out.push_str(newline);
            out.push_str(prefix);
            out.push_str(unit);
            width = margin;
        }
        out.push_str(word);
        if comma {
            out.push(',');
        }
        width += length;
    }
    out.push_str(newline);
    out.push_str(prefix);
    out.push_str(tail);
    Some(out)
}

pub(super) fn chemical_branches(text: &str, base: &str, unit: &str) -> Option<String> {
    if !text.contains('\n') || !text.contains('(') || text.contains(['%', '\\']) {
        return None;
    }
    let mut depth = 0usize;
    let mut out = String::with_capacity(text.len());
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let body = line.trim_start_matches([' ', '\t']);
        let closing = body.bytes().take_while(|b| *b == b')').count();
        if i > 0 && !body.trim().is_empty() {
            out.push_str(base);
            out.push_str(&unit.repeat(depth.checked_sub(closing)?));
        }
        let mut pos = 0;
        while pos < body.len() {
            match body.as_bytes()[pos] {
                b'(' => depth += 1,
                b')' => depth = depth.checked_sub(1)?,
                b'{' | b'[' => {
                    let open = body.as_bytes()[pos];
                    pos = crate::syntax::balanced_end(
                        body,
                        pos,
                        open,
                        if open == b'{' { b'}' } else { b']' },
                    )?;
                    continue;
                }
                b'}' | b']' => return None,
                _ => (),
            }
            pos += 1;
        }
        out.push_str(if i == 0 { line } else { body });
    }
    (depth == 0 && out != text).then_some(out)
}
