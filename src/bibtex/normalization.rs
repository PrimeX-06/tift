//! Normalization and ordering reuse the value lexer to preserve expression
//! syntax.

use super::{BibtexConfig, cleanup, layout};
use crate::{Diagnostic, FormatError, Severity};
use std::borrow::Cow;
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

const CANONICAL_FIELDS: &[&str] = &[
    "title",
    "subtitle",
    "titleaddon",
    "shorttitle",
    "author",
    "shortauthor",
    "editor",
    "shorteditor",
    "editortype",
    "translator",
    "bookauthor",
    "journaltitle",
    "journal",
    "journalsubtitle",
    "shortjournal",
    "booktitle",
    "booksubtitle",
    "booktitleaddon",
    "maintitle",
    "mainsubtitle",
    "maintitleaddon",
    "eventtitle",
    "eventtitleaddon",
    "date",
    "year",
    "month",
    "day",
    "eventdate",
    "publisher",
    "institution",
    "school",
    "organization",
    "location",
    "address",
    "series",
    "volume",
    "volumes",
    "number",
    "issue",
    "edition",
    "version",
    "chapter",
    "part",
    "pages",
    "pagetotal",
    "eid",
    "doi",
    "eprint",
    "eprinttype",
    "archiveprefix",
    "eprintclass",
    "primaryclass",
    "isbn",
    "issn",
    "url",
    "urldate",
    "type",
    "howpublished",
    "pubstate",
    "language",
    "langid",
    "note",
    "addendum",
    "abstract",
    "annotation",
    "annote",
    "keywords",
    "crossref",
    "xref",
    "xdata",
    "related",
    "relatedtype",
    "relatedstring",
    "file",
];

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':'))
}

pub(super) fn validate(config: &BibtexConfig) -> Result<(), String> {
    if !matches!(config.name_case.as_str(), "preserve" | "lower" | "upper") {
        return Err("bibtex.name-case must be preserve, lower, or upper".into());
    }
    if !matches!(
        config.value_delimiters.as_str(),
        "preserve" | "braces" | "quotes"
    ) {
        return Err("bibtex.value-delimiters must be preserve, braces, or quotes".into());
    }
    if config.sort_by.is_empty() {
        return Err("bibtex.sort-by must contain at least one criterion".into());
    }
    if config
        .sort_by
        .iter()
        .any(|criterion| !valid_name(criterion.strip_prefix(['-', '+']).unwrap_or(criterion)))
    {
        return Err(
            "bibtex.sort-by requires field names or key, optionally prefixed with + or -".into(),
        );
    }
    if config.field_order.iter().any(|name| !valid_name(name)) {
        return Err("bibtex.field-order requires nonempty field names".into());
    }
    if config.field_order.len() > 1
        && config
            .field_order
            .iter()
            .any(|name| matches!(name.as_str(), "canonical" | "alphabetical"))
    {
        return Err("bibtex.field-order canonical and alphabetical must be used alone".into());
    }
    let mut unique = HashSet::new();
    if config
        .field_order
        .iter()
        .any(|name| !unique.insert(name.to_ascii_lowercase()))
    {
        return Err("bibtex.field-order contains repeated field names".into());
    }
    Ok(())
}

pub(super) struct Field<'source> {
    pub(super) name: &'source str,
    pub(super) value: Cow<'source, str>,
    pub(super) span: Range<usize>,
    pub(super) before: Vec<&'source str>,
    pub(super) after: Vec<&'source str>,
}

pub(super) struct EntryBody<'source> {
    pub(super) key: Cow<'source, str>,
    pub(super) fields: Vec<Field<'source>>,
    pub(super) trailing: Vec<&'source str>,
}

pub(super) fn parse_fields(
    source: &str,
    start: usize,
    end: usize,
) -> Result<EntryBody<'_>, FormatError> {
    let (mut cursor, mut before) = layout::skip_trivia(source, start, end);
    let comma = source[cursor..end].find(',').map(|offset| cursor + offset);
    let key_end = comma.unwrap_or(end);
    let key = source[cursor..key_end].trim();
    if !layout::valid_citation_key(key, source.as_bytes()[start - 1] == b'{') {
        return Err(layout::syntax_error(cursor, "invalid citation key"));
    }
    let Some(comma) = comma else {
        return Ok(EntryBody {
            key: Cow::Borrowed(key),
            fields: Vec::new(),
            trailing: before,
        });
    };
    cursor = comma + 1;
    let mut fields = Vec::new();
    loop {
        let mut after = Vec::new();
        let Some(layout::FieldLocation { name, value, comma }) =
            layout::next_field(source, &mut cursor, end, |comment, trailing| {
                if trailing {
                    after.push(comment);
                } else {
                    before.push(comment);
                }
            })?
        else {
            return Ok(EntryBody {
                key: Cow::Borrowed(key),
                fields,
                trailing: before,
            });
        };
        if comma {
            // A comment immediately following the comma binds to this field.
            let horizontal = cursor;
            while cursor < end && matches!(source.as_bytes()[cursor], b' ' | b'\t') {
                cursor += 1;
            }
            if source.as_bytes().get(cursor) == Some(&b'%') {
                let finish = layout::line_end(source, cursor, end);
                after.push(source[cursor..finish].trim_end_matches(['\r', '\n']));
                cursor = finish;
                loop {
                    let next = layout::skip_whitespace(source, cursor, end);
                    if source[cursor..next].matches('\n').count() > 0
                        || source.as_bytes().get(next) != Some(&b'%')
                    {
                        break;
                    }
                    let finish = layout::line_end(source, next, end);
                    after.push(source[next..finish].trim_end_matches(['\r', '\n']));
                    cursor = finish;
                }
            } else {
                cursor = horizontal;
            }
        }
        fields.push(Field {
            name,
            value: Cow::Borrowed(&source[value.clone()]),
            span: value,
            before,
            after,
        });
        before = Vec::new();
    }
}

fn field_order(fields: &mut [Field<'_>], order: &[String]) {
    if order.is_empty() {
        return;
    }
    if order[0] == "alphabetical" {
        fields.sort_by_cached_key(|field| field.name.to_ascii_lowercase());
        return;
    }
    let canonical = order[0] == "canonical";
    let ranks: HashMap<_, _> = if canonical {
        CANONICAL_FIELDS
            .iter()
            .enumerate()
            .map(|(rank, name)| ((*name).to_owned(), rank))
            .collect()
    } else {
        order
            .iter()
            .enumerate()
            .map(|(rank, name)| (name.to_ascii_lowercase(), rank))
            .collect()
    };
    fields.sort_by_cached_key(|field| {
        let name = field.name.to_ascii_lowercase();
        match ranks.get(&name) {
            Some(&rank) => (0, rank, String::new()),
            None => (1, 0, if canonical { name } else { String::new() }),
        }
    });
}

pub(super) fn write_value(output: &mut String, value: &str, field: &str, config: &BibtexConfig) {
    let normalized;
    let value = if config.normalize_chinese_names
        && super::chinese_names::name_field(field)
        && let Some(result) = super::chinese_names::normalize(value)
    {
        normalized = result;
        &normalized
    } else {
        value
    };
    let mode = config.value_delimiters.as_str();
    let preserve_spaces = config.wrap_values
        && value.contains('#')
        && !value.is_empty()
        && layout::value_token_end(value, 0, value.len()).is_ok_and(|end| end < value.len());
    if (mode == "preserve" && (preserve_spaces || !value.contains("  "))) || is_atomic_field(field)
    {
        output.push_str(value);
        return;
    }
    let mut cursor = 0;
    let mut copied = 0;
    while cursor < value.len() {
        cursor = crate::trivia::skip_until(value, cursor, value.len());
        if cursor == value.len() {
            break;
        }
        let opening = value.as_bytes()[cursor];
        if opening == b'#' {
            cursor += 1;
            continue;
        }
        // Cleanup can supply its own value. Leave an unrecognized remainder intact.
        let Ok(end) = layout::value_token_end(value, cursor, value.len()) else {
            break;
        };
        if matches!(opening, b'{' | b'"') {
            let inner = &value[cursor + 1..end - 1];
            let (left, right) = if mode == "braces" || opening == b'{' && mode != "quotes" {
                ('{', '}')
            } else if opening == b'"' || quote_safe(inner) {
                ('"', '"')
            } else {
                ('{', '}')
            };
            output.push_str(&value[copied..cursor]);
            output.push(left);
            if preserve_spaces {
                output.push_str(inner);
            } else {
                write_literal(output, inner);
            }
            output.push(right);
            copied = end;
        }
        cursor = end;
    }
    output.push_str(&value[copied..]);
}

fn write_literal(output: &mut String, literal: &str) {
    let protected = literal_code_and_comments(literal);
    let mut spans = protected.iter().peekable();
    let mut copied = 0;
    let mut offset = 0;
    for (index, line) in literal.split_inclusive('\n').enumerate() {
        let text = line.trim_end_matches(['\r', '\n']);
        // Preserve physical line margins and any explicit TeX control space.
        let start = if index == 0 {
            0
        } else {
            text.len() - text.trim_start_matches([' ', '\t']).len()
        };
        let end = if line.ends_with('\n') {
            text.trim_end_matches([' ', '\t']).len()
        } else {
            text.len()
        };
        if start < end {
            for spaces in crate::trivia::repeated_spaces(&text[start..end]) {
                let at = start + spaces.start;
                while spans.next_if(|r| r.end <= offset + at).is_some() {}
                if spans
                    .peek()
                    .is_some_and(|r| r.start < offset + start + spaces.end)
                {
                    continue;
                }
                if !crate::syntax::is_escaped(line, at) {
                    output.push_str(&literal[copied..=offset + at]);
                    copied = offset + start + spaces.end;
                }
            }
        }
        offset += line.len();
    }
    output.push_str(&literal[copied..]);
}

fn literal_code_and_comments(literal: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while let Some(delta) = memchr::memchr2(b'\\', b'%', &literal.as_bytes()[cursor..]) {
        let start = cursor + delta;
        if literal.as_bytes()[start] == b'%' {
            cursor = literal[start..]
                .find('\n')
                .map_or(literal.len(), |n| start + n);
            ranges.push(start..cursor);
            continue;
        }
        let Some((name, end)) = crate::syntax::command_at(literal, start) else {
            break;
        };
        cursor = end;
        // Ordinary LaTeX allows _, : and @ as verb delimiters.
        let word = name.split(['_', ':', '@']).next().unwrap_or(name);
        let base = word.trim_end_matches('*');
        if matches!(base, "verb" | "lstinline" | "mintinline")
            || crate::packages::code::INLINE_CODE_COMMANDS.contains(&base)
            || crate::packages::code_environments::INLINE_VERBATIM_COMMANDS.contains(&base)
        {
            let after = start + 1 + word.len();
            cursor = crate::syntax::inline_end(literal, word, after).unwrap_or_else(|| {
                literal[after..]
                    .find('\n')
                    .map_or(literal.len(), |n| after + n)
            });
            ranges.push(start..cursor);
        }
    }
    ranges
}

fn quote_safe(inner: &str) -> bool {
    let mut braces = 0usize;
    let mut escaped = false;
    for character in inner.chars() {
        // BibTeX closes a quoted value at every outer-level quote. A
        // backslash before the quote belongs to TeX's accent command and does
        // not escape BibTeX's delimiter.
        if character == '"' && braces == 0 {
            return false;
        }
        if escaped {
            escaped = false;
        } else {
            match character {
                '\\' => escaped = true,
                '{' => braces += 1,
                '}' => braces = braces.saturating_sub(1),
                _ => (),
            }
        }
    }
    !escaped && braces == 0
}

fn is_atomic_field(field: &str) -> bool {
    matches!(
        field.to_ascii_lowercase().as_str(),
        "url" | "uri" | "doi" | "eprint" | "file" | "pdf" | "verba" | "verbb" | "verbc" | "execute"
    )
}

fn wrap_plain_literal(
    output: &mut String,
    start: usize,
    field: &str,
    indent: &str,
    newline: &str,
    columns: usize,
    comma: bool,
) {
    if is_atomic_field(field) {
        return;
    }
    let value = &output[start..];
    if value.contains(['\\', '%', '#', '$', '\n', '\r'])
        || value.contains("://")
        || value.to_ascii_lowercase().contains("www.")
        || !matches!(value.as_bytes().first(), Some(b'{' | b'"'))
        || layout::value_token_end(value, 0, value.len()).ok() != Some(value.len())
    {
        return;
    }
    let prefix = output[..start].rsplit('\n').next().unwrap_or("").to_owned();
    let prefix_width = UnicodeWidthStr::width(prefix.as_str());
    if prefix_width + UnicodeWidthStr::width(value) + usize::from(comma) <= columns {
        return;
    }
    let inner = &value[1..value.len() - 1];
    if inner.is_empty() || inner.trim() != inner || inner.contains(['\t', '\n', '\r']) {
        return;
    }
    let mut words = Vec::new();
    let mut word_start = 0;
    let mut depth = 0usize;
    for (index, byte) in inner.bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b' ' if depth == 0 => {
                if index == word_start || index + 1 == inner.len() {
                    return;
                }
                words.push(&inner[word_start..index]);
                word_start = index + 1;
            }
            _ => (),
        }
    }
    words.push(&inner[word_start..]);
    if words.len() < 2 {
        return;
    }
    let padding =
        UnicodeWidthStr::width(prefix.strip_prefix(indent).unwrap_or(prefix.as_str())) + 1;
    let continuation = format!("{newline}{indent}{}", " ".repeat(padding));
    let continuation_width = UnicodeWidthStr::width(indent) + padding;
    let mut formatted = String::with_capacity(value.len() + continuation.len() * 2);
    formatted.push(value.as_bytes()[0] as char);
    let mut line_width = prefix_width + 1;
    for (index, word) in words.iter().enumerate() {
        if index != 0 {
            let width = UnicodeWidthStr::width(*word);
            let suffix = if index + 1 == words.len() {
                1 + usize::from(comma)
            } else {
                0
            };
            if line_width + 1 + width + suffix > columns {
                formatted.push_str(&continuation);
                line_width = continuation_width;
            } else {
                formatted.push(' ');
                line_width += 1;
            }
        }
        formatted.push_str(word);
        line_width += UnicodeWidthStr::width(*word);
    }
    formatted.push(value.as_bytes()[value.len() - 1] as char);
    output.replace_range(start.., &formatted);
}

fn wrap_related(
    output: &mut String,
    start: usize,
    base: &str,
    indent: &str,
    newline: &str,
    columns: usize,
) {
    let field = output.rsplit('\n').next().unwrap_or("");
    let value = &output[start..];
    if !value.starts_with(['{', '"'])
        || (!value.contains('\n') && UnicodeWidthStr::width(field) < columns)
        || layout::value_token_end(value, 0, value.len()).ok() != Some(value.len())
    {
        return;
    }
    let inner = &value[1..value.len() - 1];
    if !inner.contains(',') {
        return;
    }
    let keys = inner
        .split(',')
        .map(|key| key.trim_matches(|c: char| c.is_ascii_whitespace()));
    if !keys.clone().all(|key| {
        !key.is_empty() && layout::valid_citation_key(key, true) && !key.contains(['%', '#', '\\'])
    }) {
        return;
    }
    let mut formatted = String::from(&value[..1]);
    let unit = indent.strip_prefix(base).unwrap_or(indent);
    for (i, key) in keys.enumerate() {
        if i != 0 {
            formatted.push(',');
        }
        formatted.push_str(newline);
        formatted.push_str(indent);
        formatted.push_str(unit);
        formatted.push_str(key);
    }
    formatted.push_str(newline);
    formatted.push_str(indent);
    formatted.push_str(&value[value.len() - 1..]);
    output.replace_range(start.., &formatted);
}

fn wrap_literal_list(
    output: &mut String,
    start: usize,
    indent: &str,
    newline: &str,
    columns: usize,
    keywords: bool,
) {
    let value = &output[start..];
    if !value.starts_with(['{', '"'])
        || value.contains('%')
        || layout::value_token_end(value, 0, value.len()).ok() != Some(value.len())
    {
        return;
    }
    let prefix = output[..start].rsplit('\n').next().unwrap_or("");
    if !value.contains('\n')
        && UnicodeWidthStr::width(prefix) + UnicodeWidthStr::width(value) < columns
    {
        return;
    }
    let inner = &value[1..value.len() - 1];
    let separators = if keywords {
        let mut ends = Vec::new();
        let mut pos = 0;
        while pos < inner.len() {
            match inner.as_bytes()[pos] {
                b'{' => {
                    let Some(end) = crate::syntax::balanced_end(inner, pos, b'{', b'}') else {
                        return;
                    };
                    pos = end;
                }
                b'\\' => {
                    let Some((_, end)) = crate::syntax::command_at(inner, pos) else {
                        return;
                    };
                    pos = end;
                }
                b',' => {
                    pos += 1;
                    ends.push(pos);
                }
                _ => pos += 1,
            }
        }
        ends
    } else {
        cleanup::name_separators(inner)
            .into_iter()
            .filter(|&at| !crate::syntax::is_escaped(value, at))
            .map(|at| at + "and".len())
            .collect()
    };
    if separators.is_empty() {
        return;
    }
    let padding = UnicodeWidthStr::width(prefix.strip_prefix(indent).unwrap_or(prefix)) + 1;
    let continuation = format!("{newline}{indent}{}", " ".repeat(padding));
    let value = output.split_off(start);
    let mut copied = 0;
    for end in separators {
        let start = 1 + end;
        let tail = &value[start..];
        // Preserve explicit TeX spaces and nonbreaking Unicode whitespace.
        let whitespace = tail.len()
            - tail
                .trim_start_matches(|c: char| c.is_ascii_whitespace())
                .len();
        if (!keywords && whitespace == 0) || (keywords && start + whitespace == value.len() - 1) {
            continue;
        }
        output.push_str(&value[copied..start]);
        output.push_str(&continuation);
        copied = start + whitespace;
    }
    output.push_str(&value[copied..]);
}

pub(super) fn wrap_concat(
    output: &mut String,
    start: usize,
    indent: &str,
    newline: &str,
    columns: usize,
    comma: bool,
) {
    let field = output[..start]
        .rsplit('\n')
        .next()
        .and_then(|line| line.split_once('='))
        .map_or_else(String::new, |(name, _)| name.trim().to_owned());
    if is_atomic_field(&field) {
        return;
    }
    if !output[start..].contains('#') {
        wrap_plain_literal(output, start, &field, indent, newline, columns, comma);
        return;
    }
    let value = &output[start..];
    let prefix = output[..start].rsplit('\n').next().unwrap_or("").to_owned();
    let mut margin = UnicodeWidthStr::width(prefix.as_str());
    let exceeds = value.split_inclusive('\n').any(|line| {
        let width = margin + UnicodeWidthStr::width(line.trim_end_matches(['\r', '\n']));
        margin = 0;
        width + usize::from(comma && !line.ends_with('\n')) > columns
    });
    if !exceeds {
        return;
    }
    let mut gaps = Vec::new();
    let mut cursor = 0;
    while cursor < value.len() {
        let Ok(end) = layout::value_token_end(value, cursor, value.len()) else {
            return;
        };
        if end == value.len() {
            break;
        }
        let operator = layout::skip_whitespace(value, end, value.len());
        if value.as_bytes().get(operator) != Some(&b'#') {
            // Preserve comments between operands and their operators.
            return;
        }
        cursor = layout::skip_whitespace(value, operator + 1, value.len());
        gaps.push(end..cursor);
    }
    if gaps.is_empty() {
        return;
    }
    let padding = UnicodeWidthStr::width(prefix.strip_prefix(indent).unwrap_or(prefix.as_str()));
    let continuation = format!("{newline}{indent}{}# ", " ".repeat(padding));
    let value = output.split_off(start);
    let mut copied = 0;
    for gap in gaps {
        output.push_str(&value[copied..gap.start]);
        output.push_str(&continuation);
        copied = gap.end;
    }
    output.push_str(&value[copied..]);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn format_fields(
    output: &mut String,
    source: &str,
    start: usize,
    end: usize,
    opening: &str,
    closing: &str,
    base: &str,
    indent: &str,
    newline: &str,
    config: &BibtexConfig,
    columns: usize,
    sort: Option<&mut SortIndex>,
) -> Result<(), FormatError> {
    let mut entry = parse_fields(source, start, end)?;
    format_parsed_fields(
        output,
        source,
        &mut entry,
        Some(start..end),
        opening,
        closing,
        base,
        indent,
        newline,
        config,
        columns,
        sort,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn format_parsed_fields(
    output: &mut String,
    source: &str,
    entry: &mut EntryBody<'_>,
    original_body: Option<Range<usize>>,
    opening: &str,
    closing: &str,
    base: &str,
    indent: &str,
    newline: &str,
    config: &BibtexConfig,
    columns: usize,
    mut sort: Option<&mut SortIndex>,
) {
    field_order(&mut entry.fields, &config.field_order);
    output.push_str(opening);
    let key_start = output.len();
    output.push_str(&entry.key);
    if entry.fields.is_empty() {
        if !entry.trailing.is_empty() || entry.key.is_empty() {
            if let Some(body) = original_body {
                output.truncate(key_start);
                output.push_str(&source[body]);
            } else {
                output.push(',');
                output.push_str(newline);
                layout::write_comments(output, &entry.trailing, indent, newline);
                output.push_str(base);
            }
        }
        output.push_str(closing);
        return;
    }
    output.push(',');
    output.push_str(newline);
    let width = if config.normalize && config.align_fields {
        entry
            .fields
            .iter()
            .map(|field| UnicodeWidthStr::width(field.name))
            .max()
            .unwrap_or(0)
    } else {
        0
    };
    for field in &entry.fields {
        layout::write_comments(output, &field.before, indent, newline);
        output.push_str(indent);
        let name = config.name(field.name);
        let name_start = output.len();
        output.push_str(&name);
        let name_end = output.len();
        output.extend(std::iter::repeat_n(
            ' ',
            width.saturating_sub(UnicodeWidthStr::width(name.as_ref())),
        ));
        output.push_str(" = ");
        let printed_start = output.len();
        write_value(output, &field.value, field.name, config);
        if config.wrap_name_lists
            && (field.name.eq_ignore_ascii_case("author")
                || field.name.eq_ignore_ascii_case("editor"))
        {
            wrap_literal_list(output, printed_start, indent, newline, columns, false);
        }
        if field.name.eq_ignore_ascii_case("keywords") && config.wrap_keyword_lists {
            wrap_literal_list(output, printed_start, indent, newline, columns, true);
        }
        if field.name.eq_ignore_ascii_case("related") && config.wrap_related_lists {
            wrap_related(output, printed_start, base, indent, newline, columns);
        }
        if config.wrap_values {
            wrap_concat(output, printed_start, indent, newline, columns, true);
        }
        if let Some(sort) = &mut sort {
            sort.field(
                output,
                name_start..name_end,
                printed_start..output.len(),
                field.span.clone(),
                false,
            );
        }
        output.push(',');
        if let Some(comment) = field.after.first() {
            output.push(' ');
            output.push_str(comment);
        }
        output.push_str(newline);
        if field.after.len() > 1 {
            layout::write_comments(output, &field.after[1..], indent, newline);
        }
    }
    layout::write_comments(output, &entry.trailing, indent, newline);
    output.push_str(base);
    output.push_str(closing);
}

struct Entry<'source> {
    range: Range<usize>,
    key: &'source str,
    kind: &'source str,
    values: HashMap<&'source str, String>,
    indent: &'source str,
    resolvable: bool,
}

fn resolve_value(
    source: &str,
    value: Range<usize>,
    macros: &HashMap<String, Option<String>>,
    remaining: &mut usize,
) -> Option<String> {
    let mut result = String::new();
    let mut cursor = value.start;
    while cursor < value.end {
        cursor = layout::read_trivia(source, cursor, value.end, |_| {});
        if cursor == value.end {
            break;
        }
        match source.as_bytes()[cursor] {
            b'{' | b'"' => {
                let end = if source.as_bytes()[cursor] == b'{' {
                    layout::braced_value_end(source, cursor, value.end)
                } else {
                    layout::quoted_value_end(source, cursor, value.end)
                };
                let Ok(end) = end else {
                    return None;
                };
                let piece = &source[cursor + 1..end - 1];
                *remaining = remaining.checked_sub(piece.len())?;
                result.push_str(piece);
                cursor = end;
            }
            b'#' => cursor += 1,
            _ => {
                let start = cursor;
                while cursor < value.end
                    && !source.as_bytes()[cursor].is_ascii_whitespace()
                    && !matches!(source.as_bytes()[cursor], b'#' | b'%')
                {
                    cursor = source.ceil_char_boundary(cursor + 1);
                }
                if start == cursor {
                    cursor += 1;
                    continue;
                }
                let token = &source[start..cursor];
                let piece = match macros.get(&token.to_ascii_lowercase()) {
                    Some(Some(value)) => value.as_str(),
                    Some(None) => return None,
                    None => token,
                };
                *remaining = remaining.checked_sub(piece.len())?;
                result.push_str(piece);
            }
        }
    }
    Some(result)
}

struct PrintedField {
    name: Range<usize>,
    value: Range<usize>,
    original: Range<usize>,
    sort_name: usize,
}

struct PrintedEntry {
    range: Range<usize>,
    kind: Range<usize>,
    key: Option<Range<usize>>,
    fields: Range<usize>,
}

pub(super) struct SortIndex {
    criteria: Vec<SortCriterion>,
    names: Vec<String>,
    entries: Vec<PrintedEntry>,
    fields: Vec<PrintedField>,
}

impl SortIndex {
    pub(super) fn new(config: &BibtexConfig) -> Self {
        let criteria: Vec<_> = config
            .sort_by
            .iter()
            .map(|name| SortCriterion::parse(name))
            .collect();
        let mut names: Vec<_> = ["crossref", "xref", "xdata"].map(String::from).into();
        for criterion in &criteria {
            if !names.contains(&criterion.name) {
                names.push(criterion.name.clone());
            }
        }
        if names.iter().any(|name| name == "year") && !names.iter().any(|name| name == "date") {
            names.push("date".into());
        }
        Self {
            criteria,
            names,
            entries: Vec::new(),
            fields: Vec::new(),
        }
    }

    pub(super) const fn field_count(&self) -> usize {
        self.fields.len()
    }

    pub(super) fn field(
        &mut self,
        output: &str,
        name: Range<usize>,
        value: Range<usize>,
        original: Range<usize>,
        string_definition: bool,
    ) {
        let sort_name = if string_definition {
            0
        } else if let Some(index) = self
            .names
            .iter()
            .position(|needed| needed.eq_ignore_ascii_case(&output[name.clone()]))
        {
            index
        } else {
            return;
        };
        self.fields.push(PrintedField {
            name,
            value,
            original,
            sort_name,
        });
    }

    pub(super) fn entry(
        &mut self,
        output: &str,
        start: usize,
        opening_len: usize,
        first_field: usize,
        string_definition: bool,
    ) {
        let end = output.len();
        let body = start + opening_len;
        let key = if string_definition {
            None
        } else {
            let key_start = layout::read_trivia(output, body, end - 1, |_| {});
            let key = output[key_start..end - 1]
                .split(',')
                .next()
                .unwrap_or("")
                .trim();
            if key.is_empty() {
                self.fields.truncate(first_field);
                return;
            }
            let key_start = key.as_ptr() as usize - output.as_ptr() as usize;
            Some(key_start..key_start + key.len())
        };
        self.entries.push(PrintedEntry {
            range: start..end,
            kind: start + 1..body - 1,
            key,
            fields: first_field..self.fields.len(),
        });
    }

    pub(super) fn render(
        self,
        source: &str,
        config: &BibtexConfig,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Option<String> {
        let protected = layout::protected_ranges(source);
        let mut entries = Vec::new();
        let mut macros = HashMap::new();
        let mut remaining = source.len().saturating_mul(4);
        for entry in self.entries {
            if crate::syntax::is_protected(entry.range.start, &protected) {
                continue;
            }
            let fields = &self.fields[entry.fields];
            let Some(key) = entry.key else {
                for field in fields {
                    let name = source[field.name.clone()].to_ascii_lowercase();
                    let resolved =
                        resolve_value(source, field.value.clone(), &macros, &mut remaining);
                    if resolved.is_none() {
                        expansion_warning(diagnostics, field.original.clone(), &name);
                    }
                    macros.insert(name, resolved);
                }
                continue;
            };
            let mut values = HashMap::new();
            let mut resolvable = true;
            for field in fields {
                values
                    .entry(self.names[field.sort_name].as_str())
                    .or_insert_with(|| {
                        resolve_value(source, field.value.clone(), &macros, &mut remaining)
                            .unwrap_or_else(|| {
                                resolvable = false;
                                expansion_warning(
                                    diagnostics,
                                    field.original.clone(),
                                    &source[field.name.clone()],
                                );
                                source[field.value.clone()].to_owned()
                            })
                    });
            }
            let attached_comment = config.separate_entries
                && has_attached_comment(source, entry.range.clone(), &protected);
            entries.push(Entry {
                indent: layout::entry_indent_prefix(source, entry.range.start),
                range: entry.range,
                key: &source[key],
                kind: &source[entry.kind],
                values,
                resolvable: resolvable && !attached_comment,
            });
        }
        render_sorted_runs(source, &entries, config, &self.criteria)
    }
}

fn has_attached_comment(source: &str, entry: Range<usize>, protected: &[Range<usize>]) -> bool {
    let line_start = layout::physical_line_start(source, entry.start);
    line_start > 0
        && !crate::syntax::is_protected(line_start - 1, protected)
        && source[..line_start]
            .lines()
            .next_back()
            .is_some_and(|line| line.trim_start().starts_with('%'))
        || source[entry.end..]
            .trim_start_matches([' ', '\t'])
            .starts_with('%')
}

fn render_sorted_runs(
    source: &str,
    entries: &[Entry<'_>],
    config: &BibtexConfig,
    criteria: &[SortCriterion],
) -> Option<String> {
    let mut counts = HashMap::new();
    for entry in entries {
        *counts.entry(entry.key).or_insert(0usize) += 1;
    }
    let mut output = None;
    let mut copied = 0;
    let mut begin = 0;
    while begin < entries.len() {
        let mut end = begin + 1;
        if counts[entries[begin].key] == 1 && entries[begin].resolvable {
            while end < entries.len()
                && counts[entries[end].key] == 1
                && entries[end].resolvable
                && source[entries[end - 1].range.end..entries[end].range.start]
                    .trim()
                    .is_empty()
                && entries[end].indent == entries[begin].indent
            {
                end += 1;
            }
        }
        let run = &entries[begin..end];
        if run.len() > 1 {
            let order = ordered_run(run, config, criteria);
            if order.iter().copied().ne(0..run.len()) {
                let output = output.get_or_insert_with(|| String::with_capacity(source.len()));
                output.push_str(&source[copied..entries[begin].range.start]);
                for (slot, &entry_index) in order.iter().enumerate() {
                    if slot > 0 {
                        output.push_str(&source[run[slot - 1].range.end..run[slot].range.start]);
                    }
                    output.push_str(&source[run[entry_index].range.clone()]);
                }
                copied = entries[end - 1].range.end;
            }
        }
        begin = end;
    }
    if let Some(output) = &mut output {
        output.push_str(&source[copied..]);
    }
    output
}

fn expansion_warning(diagnostics: &mut Vec<Diagnostic>, span: Range<usize>, name: &str) {
    diagnostics.push(Diagnostic {
        severity: Severity::Warning,
        message: format!(
            "BibTeX sort preserved {name} expression: string expansion exceeds the \
            input-sized allocation budget or depends on an unresolved string"
        ),
        span,
    });
}

fn plain(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut whitespace = false;
    for character in text.chars() {
        if matches!(character, '{' | '}') {
            continue;
        }
        if character.is_whitespace() {
            whitespace = !output.is_empty();
        } else {
            if whitespace {
                output.push(' ');
                whitespace = false;
            }
            output.push(character);
        }
    }
    output
}

fn top_level_split<'a>(text: &'a str, delimiter: &str) -> Vec<&'a str> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut cursor = 0;
    let mut braces = 0usize;
    while cursor < text.len() {
        match text.as_bytes()[cursor] {
            b'\\' => {
                cursor += 1;
                if cursor < text.len() {
                    cursor = text.ceil_char_boundary(cursor + 1);
                }
            }
            b'{' => {
                braces += 1;
                cursor += 1;
            }
            b'}' => {
                braces = braces.saturating_sub(1);
                cursor += 1;
            }
            _ if braces == 0
                && text[cursor..]
                    .get(..delimiter.len())
                    .is_some_and(|part| part.eq_ignore_ascii_case(delimiter)) =>
            {
                result.push(&text[start..cursor]);
                cursor += delimiter.len();
                start = cursor;
            }
            _ => cursor = text.ceil_char_boundary(cursor + 1),
        }
    }
    result.push(&text[start..]);
    result
}

fn author_key(value: &str, pinyin: bool) -> String {
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    top_level_split(&value, " and ")
        .into_iter()
        .map(|author| {
            let author = author.trim();
            if author.starts_with('{')
                && layout::braced_value_end(author, 0, author.len())
                    .is_ok_and(|end| end == author.len())
            {
                return plain(author);
            }
            if pinyin && let Some(key) = super::chinese_names::sort_key(author) {
                return key;
            }
            let comma = top_level_split(author, ",");
            if comma.len() > 1 {
                return format!(
                    "{}\0{}",
                    plain(comma[0]),
                    comma[1..]
                        .iter()
                        .map(|part| plain(part))
                        .collect::<Vec<_>>()
                        .join("\0")
                );
            }
            let words: Vec<_> = author.split_whitespace().collect();
            if words.len() < 2 {
                return plain(author);
            }
            let family = words
                .iter()
                .take(words.len() - 1)
                .position(|word| {
                    word.trim_start_matches('{')
                        .chars()
                        .find(|character| character.is_alphabetic())
                        .is_some_and(char::is_lowercase)
                })
                .unwrap_or(words.len() - 1);
            format!(
                "{}\0{}",
                plain(&words[family..].join(" ")),
                plain(&words[..family].join(" "))
            )
        })
        .collect::<Vec<_>>()
        .join("\u{1}")
}

fn sort_value(entry: &Entry, criterion: &str, config: &BibtexConfig) -> String {
    let value = match criterion {
        "key" | "entry-key" => entry.key.to_owned(),
        "entry-type" => entry.kind.to_ascii_lowercase(),
        "author" | "editor" | "translator" | "sortname" => entry
            .values
            .get(criterion)
            .map_or_else(String::new, |value| author_key(value, config.pinyin_sort)),
        "year" => {
            let value = entry
                .values
                .get("year")
                .or_else(|| entry.values.get("date"))
                .map_or("", String::as_str);
            let value = plain(value);
            if !entry.values.contains_key("year")
                && value
                    .as_bytes()
                    .get(..4)
                    .is_some_and(|bytes| bytes.iter().all(u8::is_ascii_digit))
            {
                value[..4].into()
            } else {
                value
            }
        }
        _ => entry
            .values
            .get(criterion)
            .map_or_else(String::new, |value| plain(value)),
    };
    if config.case_sensitive {
        value
    } else {
        value.to_lowercase()
    }
}

struct SortCriterion {
    name: String,
    numeric: bool,
    descending: bool,
}

impl SortCriterion {
    fn parse(setting: &str) -> Self {
        let name = setting
            .strip_prefix(['-', '+'])
            .unwrap_or(setting)
            .to_ascii_lowercase();
        Self {
            numeric: matches!(name.as_str(), "year" | "volume" | "number"),
            descending: setting.starts_with('-'),
            name,
        }
    }

    fn compare(&self, left: &str, right: &str) -> Ordering {
        match (left.is_empty(), right.is_empty()) {
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            _ => (),
        }
        let order = if self.numeric {
            match (left.parse::<i64>(), right.parse::<i64>()) {
                (Ok(left), Ok(right)) => left.cmp(&right),
                (Ok(_), Err(_)) => Ordering::Less,
                (Err(_), Ok(_)) => Ordering::Greater,
                (Err(_), Err(_)) => left.cmp(right),
            }
        } else {
            left.cmp(right)
        };
        if self.descending {
            order.reverse()
        } else {
            order
        }
    }
}

fn ordered_run(
    entries: &[Entry<'_>],
    config: &BibtexConfig,
    criteria: &[SortCriterion],
) -> Vec<usize> {
    let values: Vec<Vec<String>> = entries
        .iter()
        .map(|entry| {
            criteria
                .iter()
                .map(|criterion| sort_value(entry, &criterion.name, config))
                .collect()
        })
        .collect();
    let mut priority: Vec<_> = (0..entries.len()).collect();
    priority.sort_by(|&left, &right| {
        for (index, criterion) in criteria.iter().enumerate() {
            let order = criterion.compare(&values[left][index], &values[right][index]);
            if order != Ordering::Equal {
                return order;
            }
        }
        Ordering::Equal
    });
    if !entries.iter().any(|entry| {
        ["crossref", "xref", "xdata"]
            .iter()
            .any(|name| entry.values.contains_key(name))
    }) {
        return priority;
    }
    // Preserve every existing dependency's source-relative order. Independent
    // entries can still take their requested positions around that constraint.
    let keys: HashMap<_, _> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.key, index))
        .collect();
    let mut edges: Vec<HashSet<usize>> = vec![HashSet::new(); entries.len()];
    let mut indegree = vec![0usize; entries.len()];
    for (index, entry) in entries.iter().enumerate() {
        for name in ["crossref", "xref", "xdata"] {
            if let Some(value) = entry.values.get(name) {
                for key in top_level_split(value, ",") {
                    if let Some(&target) = keys.get(plain(key).trim())
                        && index != target
                    {
                        let (from, to) = if index < target {
                            (index, target)
                        } else {
                            (target, index)
                        };
                        if edges[from].insert(to) {
                            indegree[to] += 1;
                        }
                    }
                }
            }
        }
    }
    let mut ranks = vec![0; entries.len()];
    for (rank, &index) in priority.iter().enumerate() {
        ranks[index] = rank;
    }
    let mut ready: BinaryHeap<_> = indegree
        .iter()
        .enumerate()
        .filter(|(_, degree)| **degree == 0)
        .map(|(index, _)| Reverse((ranks[index], index)))
        .collect();
    let mut order = Vec::with_capacity(entries.len());
    while let Some(Reverse((_, next))) = ready.pop() {
        order.push(next);
        for &target in &edges[next] {
            indegree[target] -= 1;
            if indegree[target] == 0 {
                ready.push(Reverse((ranks[target], target)));
            }
        }
    }
    if order.len() == entries.len() {
        order
    } else {
        (0..entries.len()).collect()
    }
}
