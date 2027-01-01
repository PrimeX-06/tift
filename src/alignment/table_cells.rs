//! Fold wide mathematical table cells while preserving nested matrix boundaries.

use super::RowFold;
use crate::{syntax, wrap};

pub(super) fn layout(
    text: &str,
    indent: &str,
    fold: &RowFold,
    after: usize,
    tab_width: usize,
) -> Option<String> {
    if text.contains(['%', '#']) || text.contains("^^") {
        return None;
    }
    let unit = fold.unit.as_str();
    let limit = fold.limit;
    let newline = fold.newline;
    let margin =
        wrap::display_width(indent, 0, tab_width) + wrap::display_width(unit, 0, tab_width);
    let continuation = format!("{indent}{unit}{unit}");
    let start_column = margin + 1 + after;
    let (prefix, math, suffix) = if let Some(arg) = text.strip_prefix(r"\parbox") {
        let width_end = syntax::balanced_end(arg, 0, b'{', b'}')?;
        let body_end = syntax::balanced_end(arg, width_end, b'{', b'}')?;
        if body_end != arg.len() {
            return None;
        }
        let start = text.len() - arg.len() + width_end + 1;
        (
            &text[..start],
            text[start..text.len() - 1].trim_start(),
            "}",
        )
    } else {
        ("", text, "")
    };
    if let Some(body) = math
        .strip_prefix(r"$\begin{matrix}")
        .and_then(|body| body.strip_suffix(r"\end{matrix}$"))
    {
        if fold.table_math != super::TableMath::CompactMatrices {
            return None;
        }
        if body.contains(['&', '$']) || body.contains(r"\begin") || body.contains(r"\end") {
            return None;
        }
        let body = body.trim();
        let mut cursor = 0;
        let (first, second) = loop {
            if body[cursor..].starts_with(r"\\") {
                break (&body[..cursor], &body[cursor + 2..]);
            }
            cursor = match *body.as_bytes().get(cursor)? {
                b'{' => syntax::balanced_end(body, cursor, b'{', b'}')?,
                b'\\' => syntax::command_at(body, cursor)?.1,
                _ => cursor + body[cursor..].chars().next()?.len_utf8(),
            };
        };
        let second = second.trim();
        if second.is_empty() || second.starts_with(['[', '*']) || second.contains(r"\\") {
            return None;
        }
        let first = first.trim();
        if first.is_empty() || first.contains(['\r', '\n']) || second.contains(['\r', '\n']) {
            return None;
        }
        let rows = format!(r"{first} \\ {second}");
        let open = format!(r"{prefix}$\begin{{matrix}}");
        let close = format!(r"\end{{matrix}}${suffix}");
        let compact = format!("{open}{rows}{close}");
        let fits = |value: &str, offset| {
            offset + wrap::display_width(value, offset, tab_width) + 3 <= limit
        };
        if fits(&compact, start_column) {
            return Some(compact);
        }
        let close_indent = format!("{indent}{unit}");
        let inner_column = wrap::display_width(&continuation, 0, tab_width);
        let rows = if fits(&rows, inner_column) {
            rows
        } else {
            let first = wrap_math(
                first,
                inner_column,
                &format!("{continuation}{unit}"),
                limit,
                newline,
                tab_width,
            )
            .unwrap_or_else(|| first.into());
            format!(r"{first} \\{newline}{continuation}{second}")
        };
        return Some(format!(
            "{open}{newline}{continuation}{rows}{newline}{close_indent}{close}"
        ));
    }
    let body = text.strip_prefix('$')?.strip_suffix('$')?;
    if body.contains(['$', '\n', '\r']) {
        return None;
    }
    wrap_math(text, start_column, &continuation, limit, newline, tab_width)
}

fn wrap_math(
    text: &str,
    start_column: usize,
    continuation: &str,
    limit: usize,
    newline: &str,
    tab_width: usize,
) -> Option<String> {
    if start_column + wrap::display_width(text, start_column, tab_width) <= limit {
        return None;
    }
    let mut gaps = Vec::new();
    let mut cursor = 0;
    while cursor < text.len() {
        match text.as_bytes()[cursor] {
            b'{' => cursor = syntax::balanced_end(text, cursor, b'{', b'}')?,
            b'\\' => cursor = syntax::command_at(text, cursor)?.1,
            b' ' | b'\t' => {
                let start = cursor;
                cursor +=
                    text[cursor..].len() - text[cursor..].trim_start_matches([' ', '\t']).len();
                if !text[..start].ends_with(['[', '(']) && !text[cursor..].starts_with([']', ')']) {
                    gaps.push(start..cursor);
                }
            }
            _ => cursor += text[cursor..].chars().next()?.len_utf8(),
        }
    }
    let mut result = String::new();
    let mut column = start_column;
    let mut split = false;
    let mut start = 0;
    for (index, gap) in gaps.iter().enumerate() {
        let part = &text[start..gap.start];
        result.push_str(part);
        column += wrap::display_width(part, column, tab_width);
        let next = gaps.get(index + 1).map_or(text.len(), |next| next.start);
        if column + wrap::display_width(&text[gap.start..next], column, tab_width) > limit {
            result.push_str(newline);
            result.push_str(continuation);
            column = wrap::display_width(continuation, 0, tab_width);
            split = true;
        } else {
            result.push_str(&text[gap.clone()]);
            column += wrap::display_width(&text[gap.clone()], column, tab_width);
        }
        start = gap.end;
    }
    result.push_str(&text[start..]);
    split.then_some(result)
}
