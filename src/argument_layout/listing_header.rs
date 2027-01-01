//! Indentation for multiline `lstlisting` option headers.

use crate::edit_plan::EditPlan;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use std::borrow::Cow;

pub(super) fn active(source: &str, config: &CompiledConfig) -> bool {
    config.config.breaks.enabled
        && config.config.arguments.mode != crate::argument_layout::ArgumentsMode::Preserve
        && matches!(
            config.config.wrap.mode,
            crate::wrap::WrapMode::Wrap
                | crate::wrap::WrapMode::Stable
                | crate::wrap::WrapMode::Rewrap
        )
        && source.contains(r"\begin{lstlisting}")
}

pub(super) fn format<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let model = analysis.model();
    let mut edits = EditPlan::new();
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let unit = config.config.indent.unit("mandatory-argument", "argument");

    for crate::parse_context::Control {
        token, name, end, ..
    } in parsed.controls(&analysis)
    {
        if name != "begin" {
            continue;
        }
        let Some((open, cursor, comma_positions, env_end, row_bounds)) =
            header_positions(source, end)
        else {
            continue;
        };
        if !model
            .invocation_context_at(token.span.start)
            .has_package("listings")
            || parsed
                .protected
                .iter()
                .any(|p| p.start < env_end && token.span.start < p.end)
            || parsed
                .protected
                .iter()
                .any(|p| p.start < cursor && open < p.end)
        {
            continue;
        }
        let header = &source[open..=cursor];
        let multiline = header.contains(['\n', '\r']);
        if !multiline && !config.config.arguments.split_commas {
            continue;
        }
        if !multiline
            && header.chars().count()
                + source[..token.span.start]
                    .rsplit(['\n', '\r'])
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .count()
                <= config.config.layout.columns
        {
            continue;
        }
        if config.config.align_equals() {
            let max_key_width = row_bounds.iter().map(|row| row.2).max().unwrap_or(0);
            for &(key_end, eq, key_width) in &row_bounds {
                let padding = " ".repeat(max_key_width - key_width + 1);
                edits.replace(key_end..eq, padding);
            }
        }
        let first_line = syntax::line_start(source, token.span.start);
        let prefix = &source[first_line..token.span.start];
        let continuation = format!("{prefix}{unit}");
        for comma in comma_positions {
            let mut gap_start = comma + 1;
            while matches!(
                source.as_bytes().get(gap_start),
                Some(b' ' | b'\t' | b'\r' | b'\n')
            ) {
                gap_start += 1;
            }
            if gap_start >= cursor {
                continue;
            }
            let expected = format!("{newline}{continuation}");
            if source[comma + 1..gap_start] != expected {
                edits.replace(comma + 1..gap_start, expected);
            }
        }
    }
    edits.apply_borrowing(source)
}

type HeaderRow = (usize, usize, usize);
type HeaderPositions = (usize, usize, Vec<usize>, usize, Vec<HeaderRow>);

fn header_positions(source: &str, mut cursor: usize) -> Option<HeaderPositions> {
    while source
        .as_bytes()
        .get(cursor)
        .is_some_and(u8::is_ascii_whitespace)
    {
        cursor += 1;
    }
    if !source[cursor..].starts_with("{lstlisting}") {
        return None;
    }
    let env_end = cursor + "{lstlisting}".len();
    cursor = env_end;
    while matches!(source.as_bytes().get(cursor), Some(b' ' | b'\t')) {
        cursor += 1;
    }
    if source.as_bytes().get(cursor) != Some(&b'[') {
        return None;
    }
    let open = cursor;
    cursor += 1;
    let mut braces = 0usize;
    let mut parentheses = 0usize;
    let mut comma_positions = Vec::new();
    let mut equals = Vec::new();
    let mut valid = true;
    while cursor < source.len() {
        match source.as_bytes()[cursor] {
            b'\\' => {
                cursor += 1;
                if cursor < source.len() {
                    cursor += source[cursor..].chars().next().unwrap().len_utf8();
                }
                continue;
            }
            b'%' => {
                valid = false;
                break;
            }
            b'{' => braces += 1,
            b'}' => {
                let Some(next) = braces.checked_sub(1) else {
                    valid = false;
                    break;
                };
                braces = next;
            }
            b'(' => parentheses += 1,
            b')' => {
                let Some(next) = parentheses.checked_sub(1) else {
                    valid = false;
                    break;
                };
                parentheses = next;
            }
            b',' if braces == 0 && parentheses == 0 => comma_positions.push(cursor),
            b'=' if braces == 0 && parentheses == 0 => equals.push(cursor),
            b']' if braces == 0 && parentheses == 0 => break,
            _ => (),
        }
        cursor += source[cursor..].chars().next().unwrap().len_utf8();
    }
    if !valid
        || cursor >= source.len()
        || source.as_bytes()[cursor] != b']'
        || comma_positions.is_empty()
    {
        return None;
    }
    let bounds = header_rows(source, open, cursor, &comma_positions, &equals)?;
    Some((open, cursor, comma_positions, env_end, bounds))
}

fn header_rows(
    source: &str,
    open: usize,
    cursor: usize,
    commas: &[usize],
    equals: &[usize],
) -> Option<Vec<(usize, usize, usize)>> {
    let mut rows = Vec::new();
    let mut row_start = open + 1;
    let mut equals_index = 0;
    for end in commas.iter().copied().chain(std::iter::once(cursor)) {
        while equals.get(equals_index).is_some_and(|&at| at <= row_start) {
            equals_index += 1;
        }
        let eq = *equals.get(equals_index).filter(|&&at| at < end)?;
        equals_index += 1;
        if equals.get(equals_index).is_some_and(|&at| at < end) {
            return None;
        }
        let key_start = row_start + source[row_start..eq].len()
            - source[row_start..eq]
                .trim_start_matches([' ', '\t', '\r', '\n'])
                .len();
        let key_end = row_start
            + source[row_start..eq]
                .trim_end_matches([' ', '\t', '\r', '\n'])
                .len();
        let value = source[eq + 1..end].trim_matches([' ', '\t', '\r', '\n']);
        let key = &source[key_start..key_end];
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
            || value.is_empty()
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" \t._/:+-()".contains(&b))
        {
            return None;
        }
        rows.push((key_end, eq, key.len()));
        row_start = end + 1;
    }
    Some(rows)
}
