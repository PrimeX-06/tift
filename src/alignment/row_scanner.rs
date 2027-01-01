//! Split alignment bodies into cell, delimiter and row-tail byte ranges.

use std::ops::Range;

use super::{CompiledRule, DEFAULT_ROW_BREAK, equation_labels};
use crate::{FormatError, layout, packages, syntax, trivia};

pub(super) struct Row<'a> {
    pub(super) cells: &'a [Range<usize>],
    pub(super) delimiters: &'a [Range<usize>],
    pub(super) tail: Range<usize>,
    pub(super) full: Range<usize>,
    pub(super) terminator_length: usize,
    pub(super) standalone: bool,
}

impl Row<'_> {
    pub(super) const fn measured_cells(&self, measure_standalone: bool) -> &[Range<usize>] {
        if self.standalone && !measure_standalone {
            &[]
        } else {
            self.cells
        }
    }
}

struct RowEnd {
    cells: usize,
    delimiters: usize,
    tail: Range<usize>,
    full: Range<usize>,
    terminator_length: usize,
    standalone: bool,
}

#[derive(Default)]
pub(super) struct AlignmentRows {
    ends: Vec<RowEnd>,
    cells: Vec<Range<usize>>,
    delimiters: Vec<Range<usize>>,
}

impl AlignmentRows {
    fn at_row_start(&self) -> bool {
        self.cells.len() == self.ends.last().map_or(0, |row| row.cells)
    }

    fn finish(
        &mut self,
        full: Range<usize>,
        tail: Range<usize>,
        terminator_length: usize,
        standalone: bool,
    ) {
        self.ends.push(RowEnd {
            cells: self.cells.len(),
            delimiters: self.delimiters.len(),
            tail,
            full,
            terminator_length,
            standalone,
        });
    }

    fn standalone(&mut self, full: Range<usize>) {
        self.cells.push(full.clone());
        let end = full.end;
        self.finish(full, end..end, 0, true);
    }

    pub(super) fn iter(&self) -> impl ExactSizeIterator<Item = Row<'_>> {
        let (mut cell_start, mut delimiter_start) = (0, 0);
        self.ends.iter().map(move |end| {
            let cells = &self.cells[cell_start..end.cells];
            let delimiters = &self.delimiters[delimiter_start..end.delimiters];
            cell_start = end.cells;
            delimiter_start = end.delimiters;
            Row {
                cells,
                delimiters,
                tail: end.tail.clone(),
                full: end.full.clone(),
                terminator_length: end.terminator_length,
                standalone: end.standalone,
            }
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DelimiterKind {
    Column,
    Row,
}

struct DelimiterMatch {
    start: usize,
    end: usize,
    kind: DelimiterKind,
}

fn row_delimiters(
    source: &str,
    range: &Range<usize>,
    rule: &CompiledRule,
) -> Result<Vec<DelimiterMatch>, FormatError> {
    let mut candidates = Vec::new();
    let mut delimiter_matches = rule
        .delimiter
        .find_iter(&source[range.clone()], rule.settings.delimiter_group);
    let mut row_matches = rule
        .row_break
        .find_iter(&source[range.clone()], rule.settings.row_break_group);
    let mut delimiter_match = delimiter_matches.next().transpose()?;
    let mut row_match = row_matches.next().transpose()?;
    loop {
        let (kind, matched) = match (&delimiter_match, &row_match) {
            (Some(delimiter), Some(row)) if delimiter.start < row.start => {
                (DelimiterKind::Column, delimiter.clone())
            }
            (_, Some(row)) => (DelimiterKind::Row, row.clone()),
            (Some(delimiter), None) => (DelimiterKind::Column, delimiter.clone()),
            (None, None) => break,
        };
        match kind {
            DelimiterKind::Row => row_match = row_matches.next().transpose()?,
            DelimiterKind::Column => delimiter_match = delimiter_matches.next().transpose()?,
        }
        if matched.is_empty() {
            return Err(FormatError::Syntax(
                "alignment delimiter matched an empty string".into(),
            ));
        }
        let start = range.start + matched.start;
        if kind == DelimiterKind::Row
            && rule.settings.row_break == DEFAULT_ROW_BREAK
            && source[start..].starts_with("\\tabularnewline")
            && syntax::command_at(source, start)
                .is_none_or(|(name, _)| name.trim_end_matches('*') != "tabularnewline")
        {
            continue;
        }
        candidates.push(DelimiterMatch {
            start,
            end: range.start + matched.end,
            kind,
        });
    }
    Ok(candidates)
}
#[derive(Default)]
struct RowScanner {
    cursor: usize,
    next_syntax: usize,
    depth: usize,
    candidate_index: usize,
    opaque_index: usize,
    row_start: usize,
    cell_start: usize,
    rows: AlignmentRows,
}
impl RowScanner {
    fn skip_opaque(
        &mut self,
        source: &str,
        range: &Range<usize>,
        opaque: &[Range<usize>],
        fold_rows: bool,
        candidates: &[DelimiterMatch],
    ) -> bool {
        let bytes = source.as_bytes();
        while opaque
            .get(self.opaque_index)
            .is_some_and(|r| r.end <= self.cursor)
        {
            self.opaque_index += 1;
        }
        if let Some(protected) = opaque
            .get(self.opaque_index)
            .filter(|r| r.start <= self.cursor && self.cursor < r.end)
        {
            // A standalone child block belongs between alignment rows. Keep it
            // separate from the next first cell so its indentation and markup
            // never contribute to that cell's measured width.
            let standalone_end =
                if source.as_bytes().get(protected.end.wrapping_sub(1)) == Some(&b'\n') {
                    Some(protected.end)
                } else {
                    let mut after = protected.end;
                    while after < range.end && matches!(bytes[after], b' ' | b'\t' | b'\r') {
                        after += 1;
                    }
                    (bytes.get(after) == Some(&b'\n')).then_some(after + 1)
                };
            if self.depth == 0
                && self.rows.at_row_start()
                && source[self.row_start..protected.start].trim().is_empty()
                && let Some(end) = standalone_end
                && !(fold_rows && delimiters_follow(source, end, range.end, candidates))
            {
                self.rows.standalone(self.row_start..end);
                self.row_start = end;
                self.cell_start = end;
                self.cursor = end;
                return true;
            }
            self.cursor = protected.end;
            return true;
        }
        false
    }
    fn take_structural_row(
        &mut self,
        source: &str,
        range: &Range<usize>,
        rule: &CompiledRule,
        environment: &str,
        enabled: &impl Fn(&str) -> bool,
    ) -> bool {
        let bytes = source.as_bytes();
        if self.depth != 0 || bytes[self.cursor] != b'\\' {
            return false;
        }
        let separator =
            equation_labels::separator_line_end(source, self.cursor, range.end, enabled);
        if let Some(end) = separator
            && let Some(newline) = source[self.cell_start..self.cursor].rfind('\n')
            && let boundary = self.cell_start + newline + 1
            && source[boundary..self.cursor].trim().is_empty()
            && !source[self.row_start..boundary].trim().is_empty()
        {
            self.rows.cells.push(self.cell_start..boundary);
            self.rows
                .finish(self.row_start..boundary, boundary..boundary, 0, false);
            self.rows.standalone(boundary..end);
            self.row_start = end;
            self.cell_start = end;
            self.cursor = end;
            return true;
        }
        if self.rows.at_row_start()
            && let Some(end) = standalone_rule_end(
                source,
                self.cursor,
                range.end,
                environment,
                self.row_start == range.start,
            )
            .or(separator)
            && (source[self.row_start..self.cursor].trim().is_empty()
                || (rule.settings.by_section
                    || packages::tables::is_tabularray(environment)
                        && source[self.cursor..].starts_with(r"\SetRow")
                    || packages::tables::is_table(environment)
                        && source[self.cursor..].starts_with(r"\cmidrule"))
                    && trivia::skip_until(source, self.row_start, self.cursor) == self.cursor)
        {
            self.rows.standalone(self.row_start..end);
            self.row_start = end;
            self.cell_start = end;
            self.cursor = end;
            return true;
        }
        if environment == "tikzcd"
            && let Some(newline) = source[self.cell_start..self.cursor].rfind('\n')
            && source[self.cell_start + newline + 1..self.cursor]
                .trim()
                .is_empty()
            && trailing_diagram_arrows(
                source,
                self.cursor,
                range.end,
                rule.features.diagram_arrows != crate::argument_layout::ArgumentsMode::Preserve,
            )
        {
            let end = self.cell_start + newline + 1;
            self.rows.cells.push(self.cell_start..end);
            self.rows
                .finish(self.row_start..end, range.end..range.end, 0, false);
            self.rows.standalone(end..range.end);
            self.cell_start = range.end;
            self.cursor = range.end;
            return true;
        }
        false
    }
    fn take_delimiter(
        &mut self,
        source: &str,
        range: &Range<usize>,
        rule: &CompiledRule,
        candidates: &[DelimiterMatch],
        kill: bool,
        group_breaks: bool,
    ) -> bool {
        while candidates
            .get(self.candidate_index)
            .is_some_and(|candidate| candidate.start < self.cursor)
        {
            self.candidate_index += 1;
        }
        if self.depth != 0 {
            return false;
        }
        let candidate = candidates
            .get(self.candidate_index)
            .filter(|candidate| candidate.start == self.cursor);
        let delimiter = candidate.map(|m| (m.end, m.kind)).or_else(|| {
            if kill
                && source[self.cursor..].starts_with(r"\kill")
                && let Some(("kill", end)) = syntax::command_at(source, self.cursor)
            {
                Some((end, DelimiterKind::Row))
            } else {
                None
            }
        });
        if let Some((end, kind)) = delimiter {
            self.rows.cells.push(self.cell_start..self.cursor);
            if kind == DelimiterKind::Row {
                // Only regular row breaks take a trailing optional spacing argument.
                let (mut terminator_end, mut tail_end) = if candidate.is_some() {
                    row_suffix_end(source, end, range.end)
                } else {
                    row_comment_end(source, end, range.end)
                };
                if group_breaks && terminator_end == end && &source[self.cursor..end] == r"\\" {
                    while tail_end == terminator_end
                        && source[tail_end..range.end].starts_with(r" \\")
                        && let Some(next) =
                            layout::next_plain_row_break(source, tail_end, range.end)
                    {
                        (terminator_end, tail_end) = row_comment_end(source, next + 2, range.end);
                    }
                }
                if rule.settings.row_terminators == super::RowTerminators::WithContent {
                    let physical_end = super::line_end(source, terminator_end, range.end);
                    if !source[terminator_end..physical_end]
                        .trim_matches([' ', '\t', '\r', '\n'])
                        .is_empty()
                    {
                        tail_end = physical_end;
                    }
                }
                self.rows.finish(
                    self.row_start..tail_end,
                    self.cursor..tail_end,
                    terminator_end - self.cursor,
                    false,
                );
                self.row_start = tail_end;
                self.cell_start = tail_end;
                self.cursor = tail_end;
            } else {
                self.rows.delimiters.push(self.cursor..end);
                self.cell_start = end;
                self.cursor = end;
            }
            return true;
        }
        false
    }
    fn advance(
        &mut self,
        source: &str,
        range: &Range<usize>,
        opaque: &[Range<usize>],
        candidates: &[DelimiterMatch],
    ) {
        let bytes = source.as_bytes();
        match bytes[self.cursor] {
            b'\\' => {
                self.cursor += 1;
                if self.cursor < range.end {
                    if bytes[self.cursor].is_ascii_alphabetic() || bytes[self.cursor] == b'@' {
                        while self.cursor < range.end
                            && (bytes[self.cursor].is_ascii_alphabetic()
                                || bytes[self.cursor] == b'@')
                        {
                            self.cursor += 1;
                        }
                    } else {
                        self.cursor += source[self.cursor..]
                            .chars()
                            .next()
                            .expect("cursor precedes the end of the source range")
                            .len_utf8();
                    }
                }
            }
            b'{' => {
                self.depth += 1;
                self.cursor += 1;
            }
            b'}' => {
                self.depth = self.depth.saturating_sub(1);
                self.cursor += 1;
            }
            _ => {
                self.cursor += source[self.cursor..]
                    .chars()
                    .next()
                    .expect("cursor precedes the end of the source range")
                    .len_utf8();
                // Ordinary cell bytes do not change nesting. Stop at the next
                // delimiter candidate, protected span, or TeX syntax byte.
                while candidates
                    .get(self.candidate_index)
                    .is_some_and(|candidate| candidate.start < self.cursor)
                {
                    self.candidate_index += 1;
                }
                let stop = candidates
                    .get(self.candidate_index)
                    .map_or(range.end, |candidate| candidate.start)
                    .min(
                        opaque
                            .get(self.opaque_index)
                            .map_or(range.end, |opaque| opaque.start),
                    );
                // Keep the first search result across closing braces so a
                // run of `}` does not rescan the rest of the cell each time.
                if self.next_syntax < self.cursor {
                    self.next_syntax =
                        memchr::memchr3(b'\\', b'%', b'{', &bytes[self.cursor..stop])
                            .map_or(stop, |at| self.cursor + at);
                }
                let stop = stop.min(self.next_syntax);
                self.cursor = memchr::memchr(b'}', &bytes[self.cursor..stop])
                    .map_or(stop, |at| self.cursor + at);
            }
        }
    }
}
// A single mathtools box spans both cells. Keep its braces in the source
// ranges so ordinary column measurement includes the visible command prefix.
fn aboxed_anchor(source: &str, row: Range<usize>, opaque: &[Range<usize>]) -> Option<usize> {
    let raw = &source[row.clone()];
    let text = raw.trim_start_matches([' ', '\t', '\r', '\n']);
    let start = row.start + (raw.len() - text.len()) + r"\Aboxed{".len();
    let body = text
        .trim_end()
        .strip_prefix(r"\Aboxed{")?
        .strip_suffix('}')?;
    if body.contains(['\n', '\r', '%', '#', '$'])
        || body.contains(r"\Aboxed")
        || syntax::overlaps(&row, opaque)
    {
        return None;
    }
    let mut anchor = None;
    let mut at = 0;
    while at < body.len() {
        match body.as_bytes()[at] {
            b'{' => at = syntax::balanced_end(body, at, b'{', b'}')?,
            b'}' => return None,
            b'\\' => at = syntax::command_at(body, at)?.1,
            b'&' => {
                if anchor.replace(at).is_some() {
                    return None;
                }
                at += 1;
            }
            _ => at += 1,
        }
    }
    anchor.map(|offset| start + offset)
}

pub(super) fn split_rows(
    source: &str,
    range: Range<usize>,
    rule: &CompiledRule,
    opaque: &[Range<usize>],
    environment: &str,
    fold_rows: bool,
    intertext: bool,
) -> Result<AlignmentRows, FormatError> {
    split_with_commands(
        source,
        range,
        rule,
        opaque,
        environment,
        fold_rows,
        |name| intertext && matches!(name, "intertext" | "shortintertext"),
    )
}

pub(super) fn split_with_commands(
    source: &str,
    range: Range<usize>,
    rule: &CompiledRule,
    opaque: &[Range<usize>],
    environment: &str,
    fold_rows: bool,
    enabled: impl Fn(&str) -> bool,
) -> Result<AlignmentRows, FormatError> {
    let candidates = row_delimiters(source, &range, rule)?;
    let kill = enabled("kill");
    let group_breaks =
        rule.settings.row_break == DEFAULT_ROW_BREAK && super::is_tabular_environment(environment);
    let aboxed = rule.settings.delimiter == "&"
        && rule.settings.row_break == DEFAULT_ROW_BREAK
        && source[range.clone()].contains(r"\Aboxed{")
        && enabled("Aboxed");
    let mut scan = RowScanner {
        cursor: range.start,
        next_syntax: range.start,
        row_start: range.start,
        cell_start: range.start,
        opaque_index: opaque.partition_point(|span| span.end <= range.start),
        ..Default::default()
    };
    while scan.cursor < range.end {
        if scan.skip_opaque(source, &range, opaque, fold_rows, &candidates) {
            continue;
        }
        if source.as_bytes()[scan.cursor] == b'%' {
            scan.cursor = super::line_end(source, scan.cursor, range.end);
            continue;
        }
        if scan.take_structural_row(source, &range, rule, environment, &enabled)
            || scan.take_delimiter(source, &range, rule, &candidates, kill, group_breaks)
        {
            continue;
        }
        scan.advance(source, &range, opaque, &candidates);
    }
    if scan.cell_start < range.end || !scan.rows.at_row_start() {
        scan.rows.cells.push(scan.cell_start..range.end);
        scan.rows
            .finish(scan.row_start..range.end, range.end..range.end, 0, false);
    }
    if aboxed {
        let mut rows = AlignmentRows::default();
        for row in scan.rows.iter() {
            if !row.standalone
                && row.cells.len() == 1
                && let Some(at) = aboxed_anchor(source, row.cells[0].clone(), opaque)
            {
                rows.cells.push(row.cells[0].start..at);
                rows.delimiters.push(at..at + 1);
                rows.cells.push(at + 1..row.cells[0].end);
            } else {
                rows.cells.extend_from_slice(row.cells);
                rows.delimiters.extend_from_slice(row.delimiters);
            }
            rows.finish(row.full, row.tail, row.terminator_length, row.standalone);
        }
        return Ok(rows);
    }
    Ok(scan.rows)
}

fn delimiters_follow(
    source: &str,
    start: usize,
    end: usize,
    candidates: &[DelimiterMatch],
) -> bool {
    let next = trivia::skip_until(source, start, end);
    candidates
        .get(candidates.partition_point(|candidate| candidate.start < next))
        .is_some_and(|candidate| candidate.start == next && candidate.kind == DelimiterKind::Column)
}

fn trailing_diagram_arrows(
    source: &str,
    mut cursor: usize,
    end: usize,
    explicit_only: bool,
) -> bool {
    while let Some((name, after)) = syntax::command_at(source, cursor) {
        if !matches!(name, "arrow" | "ar") {
            return false;
        }
        let arguments = layout::signature_argument_ranges(source, after..end, b"o".iter().copied());
        let Some(argument) = arguments.last() else {
            return false;
        };
        if explicit_only
            && !super::explicit_arrow_source(&source[argument.start + 1..argument.end - 1])
        {
            return false;
        }
        let next = trivia::skip_until(source, argument.end, end);
        if next == end {
            return true;
        }
        if !source[argument.end..next].contains('\n') {
            return false;
        }
        cursor = next;
    }
    false
}

/// Standalone table rules sit between logical rows. Their source stays outside
/// the following first cell, including rule parameters and any trailing
/// comment.
fn standalone_rule_end(
    source: &str,
    start: usize,
    end: usize,
    environment: &str,
    leading: bool,
) -> Option<usize> {
    if (leading || equation_labels::environment(environment))
        && let Some(("label", after)) = syntax::command_at(source, start)
    {
        let group = trivia::skip_until(source, after, end);
        let close = syntax::balanced_end(&source[..end], group, b'{', b'}')?;
        let line_end = super::line_end(source, close, end);
        let tail = source[close..line_end].trim();
        return (tail.is_empty() || tail.starts_with('%')).then_some(line_end);
    }
    if matches!(
        environment,
        "longtable" | "xltabular" | "tabularx" | "longtabu"
    ) && let Some((name, after)) = syntax::command_at(source, start)
        && let Some(shape) = match name.trim_end_matches('*') {
            "caption" | "captionabove" | "captionbelow" => Some("om"),
            "bicaption" => packages::equation_floats::command_signature(source, name, after),
            _ => None,
        }
        && let Some(caption_end) = syntax::arguments::signature_end(&source[..end], after, shape)
    {
        let label = trivia::skip_until(source, caption_end, end);
        let after = if let Some(("label", after)) = syntax::command_at(source, label) {
            layout::signature_argument_ranges(source, after..end, b"m".iter().copied())
                .last()
                .map_or(caption_end, |argument| argument.end)
        } else {
            caption_end
        };
        let row_break = trivia::skip_until(source, after, end);
        if row_break == end {
            return Some(end);
        }
        if let Some((r"\" | "tabularnewline", after)) = syntax::command_at(source, row_break) {
            return Some(row_suffix_end(source, after, end).1);
        }
    }
    let mut cursor = crate::packages::table_rules::rule_end(source, start, end, environment)?;
    while cursor < end {
        match source.as_bytes()[cursor] {
            b' ' | b'\t' | b'\r' => cursor += 1,
            b'\n' => return Some(cursor + 1),
            b'%' => return Some(super::line_end(source, cursor, end)),
            b'\\' => {
                cursor = crate::packages::table_rules::rule_end(source, cursor, end, environment)?;
            }
            _ => return None,
        }
    }
    Some(end)
}

fn row_suffix_end(source: &str, cursor: usize, end: usize) -> (usize, usize) {
    // The row regex may have already consumed the star. Only a raw double
    // backslash can still accept one; a second star belongs to the next row.
    let allow_star =
        source[..cursor].ends_with("\\\\") || source[..cursor].ends_with("\\tabularnewline");
    let cursor = layout::row_terminator_end(source, cursor, end, allow_star);
    row_comment_end(source, cursor, end)
}

fn row_comment_end(source: &str, mut cursor: usize, end: usize) -> (usize, usize) {
    let bytes = source.as_bytes();
    let after_option = cursor;
    while cursor < end && matches!(bytes[cursor], b' ' | b'\t') {
        cursor += 1;
    }
    if bytes.get(cursor) == Some(&b'%') {
        return (after_option, super::line_end(source, cursor, end));
    }
    (after_option, after_option)
}
