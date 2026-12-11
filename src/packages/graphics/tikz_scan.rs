//! Shared literal TikZ/pgffor boundaries. Scans borrow their enclosing range.

use std::ops::Range;

use crate::{syntax, trivia};

pub fn path_command(name: &str) -> bool {
    matches!(
        name,
        "draw"
            | "path"
            | "fill"
            | "filldraw"
            | "shade"
            | "shadedraw"
            | "clip"
            | "useasboundingbox"
            | "node"
            | "coordinate"
            | "matrix"
            | "pic"
            // pgfplots: a digit 3 and/or + can follow this control word.
            | "addplot"
    )
}

/// Drawing callbacks and quoted command examples may use a path outside a
/// literal picture. Recognize the option list followed by its operand or by
/// the end of a quoted example before trying url's delimited reader.
pub fn path_option_operand(source: &str, end: usize) -> bool {
    let start = trivia::skip_until(source, end, source.len());
    if source.as_bytes().get(start) != Some(&b'[') {
        return false;
    }
    let Some(after) = syntax::balanced_end(source, start, b'[', b']') else {
        return false;
    };
    let operand = trivia::skip_until(source, after, source.len());
    matches!(
        source.as_bytes().get(operand),
        Some(b'(' | b'{' | b'}' | b';')
    )
}

pub fn environment(name: &str) -> bool {
    if crate::packages::tikz_diagrams::is_tikz_environment(name) {
        return true;
    }
    crate::packages::circuits_timing::is_tikz_environment(name)
        || matches!(
            name,
            "tikzpicture" | "scope" | "axis" | "groupplot" | "circuitikz" | "feynman"
        )
}

pub fn comment_end(source: &str, start: usize, limit: usize) -> usize {
    memchr::memchr(b'\n', &source.as_bytes()[start..limit])
        .map_or(limit, |offset| start + offset + 1)
}

/// Match braces, options or coordinates. Braces protect other delimiters.
/// Counters replace recursive scans, without allocating a nesting stack.
pub fn group_end(
    source: &str,
    start: usize,
    limit: usize,
    protected: &[Range<usize>],
) -> Option<usize> {
    let source = source.get(..limit)?;
    let open = *source.as_bytes().get(start)?;
    let close = match open {
        b'{' => b'}',
        b'[' => b']',
        b'(' => b')',
        _ => return None,
    };
    let mut braces = usize::from(open == b'{');
    let mut delimiters = usize::from(open != b'{');
    let mut cursor = start + 1;
    while cursor < limit {
        if let Some(range) = protected
            .get(protected.partition_point(|range| range.end <= cursor))
            .filter(|range| range.start <= cursor)
        {
            if range.end > limit {
                return None;
            }
            cursor = range.end;
            continue;
        }
        match source.as_bytes()[cursor] {
            b'%' => cursor = comment_end(source, cursor, limit),
            b'\\' => cursor = syntax::command_at(source, cursor)?.1,
            b'{' => {
                braces += 1;
                cursor += 1;
            }
            b'}' if braces > 0 => {
                braces -= 1;
                cursor += 1;
                if open == b'{' && braces == 0 {
                    return Some(cursor);
                }
            }
            byte if braces == 0 && byte == open => {
                delimiters += 1;
                cursor += 1;
            }
            byte if braces == 0 && byte == close => {
                delimiters -= 1;
                cursor += 1;
                if delimiters == 0 {
                    return Some(cursor);
                }
            }
            _ => cursor += 1,
        }
    }
    None
}

/// The initial `$` inside a path coordinate selects `TikZ`'s calc parser.
/// Braced text and option values can contain ordinary parenthesized TeX math.
pub fn calc_openings(
    source: &str,
    body: Range<usize>,
    protected: &[Range<usize>],
    openings: &mut std::collections::HashSet<usize>,
) {
    if !source[body.clone()].contains('$') {
        return;
    }
    let mut cursor = body.start;
    while cursor < body.end {
        if let Some(range) = protected
            .get(protected.partition_point(|range| range.end <= cursor))
            .filter(|range| range.start <= cursor)
        {
            cursor = range.end;
            continue;
        }
        match source.as_bytes()[cursor] {
            b'%' => cursor = comment_end(source, cursor, body.end),
            b'\\' => cursor = syntax::command_at(source, cursor).map_or(cursor + 1, |(_, end)| end),
            open @ (b'(' | b'[' | b'{') => {
                let Some(end) = group_end(source, cursor, body.end, protected) else {
                    return;
                };
                if open == b'(' {
                    let first = trivia::skip_until(source, cursor + 1, end - 1);
                    if source.as_bytes()[first] == b'$' {
                        openings.insert(first);
                    }
                }
                cursor = end;
            }
            _ => cursor += 1,
        }
    }
}

/// Node/matrix text follows literal options, names and `at (coordinate)`.
pub fn node_body(
    source: &str,
    mut cursor: usize,
    limit: usize,
    protected: &[Range<usize>],
) -> Option<Range<usize>> {
    let source = source.get(..limit)?;
    loop {
        cursor = trivia::skip_until(source, cursor, limit);
        match source.as_bytes().get(cursor).copied()? {
            b'[' | b'(' => cursor = group_end(source, cursor, limit, protected)?,
            b'{' => {
                let end = group_end(source, cursor, limit, protected)?;
                return Some(cursor + 1..end - 1);
            }
            b'a' if source[cursor..].starts_with("at")
                && source.as_bytes().get(cursor + 2).is_some_and(|byte| {
                    byte.is_ascii_whitespace() || matches!(byte, b'(' | b'%')
                }) =>
            {
                cursor = trivia::skip_until(source, cursor + 2, limit);
                if source.as_bytes().get(cursor) != Some(&b'(') {
                    return None;
                }
                cursor = group_end(source, cursor, limit, protected)?;
            }
            _ => return None,
        }
    }
}
