//! Layout of literal records within standalone declarations.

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
    config: &crate::CompiledConfig,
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
            let width = options.line_width.unwrap_or(config.config.wrap.columns);
            let margin = super::column(base, indent.width) + super::column(&unit, indent.width);
            font_sizes(body, width.saturating_sub(margin))?
        }
        _ => return None,
    };
    if rows.len() < 2 {
        return None;
    }
    let mut out = String::new();
    for row in rows {
        out.push_str(newline);
        out.push_str(base);
        out.push_str(&unit);
        out.push_str(&row);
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
    let mut pos = crate::trivia::skip(body, 0);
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
            pos = crate::trivia::skip(body, end + 1);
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
        pos = crate::trivia::skip(body, end);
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
