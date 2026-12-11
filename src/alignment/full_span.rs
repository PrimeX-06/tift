//! Fold the printable argument of a single full-table multicolumn cell.

use super::{MeasuredRow, SectionWriter};
use crate::{layout, syntax, wrap};

pub(super) struct Layout {
    pub(super) limit: usize,
    pub(super) newline: &'static str,
    pub(super) unit: String,
}

impl Layout {
    pub(super) fn wrap(
        &self,
        row: &MeasuredRow,
        writer: &SectionWriter,
        columns: usize,
    ) -> Option<String> {
        let [cell] = &*row.cells else { return None };
        if !row.starts_physical_line
            || !row.has_row_break()
            || cell.span < 2
            || cell.span != columns
            || writer.overflow_span != Some(columns)
            || !cell.text.starts_with(r"\multicolumn{")
            || syntax::overlaps(&cell.source, writer.opaque)
        {
            return None;
        }
        let text = cell.text.as_ref();
        let base = &row.prefix[row.prefix.trim_end_matches([' ', '\t']).len()..];
        let width = |s: &str| wrap::display_width(s, 0, writer.tab_width);
        let tail = row.tail_width(writer.settings);
        if width(base) + width(text) + tail <= self.limit || text.contains(['\n', '\r', '%']) {
            return None;
        }
        let groups = layout::signature_argument_ranges(
            text,
            r"\multicolumn".len()..text.len(),
            b"ggg".iter().copied(),
        );
        let [_, spec, arg] = &groups[..] else {
            return None;
        };
        let align = text[spec.start + 1..spec.end - 1].trim().trim_matches('|');
        if arg.end != text.len()
            || !matches!(align, "l" | "c" | "r")
            || writer
                .declared_column_types
                .overrides_column(align.as_bytes()[0])
        {
            return None;
        }
        let body = &text[arg.start + 1..arg.end - 1];
        if body.is_empty() || body.trim_matches(' ') != body || body.contains('\t') {
            return None;
        }
        // Break only at existing spaces. In particular, leave the first and last
        // tokens adjacent to their braces so TeX sees the same argument.
        let mut output = text[..=arg.start].to_owned();
        let mut column = width(base) + width(&output);
        let continuation = format!("{base}{}", self.unit);
        let mut end = 0;
        while end < body.len() {
            let gap = body[end..].bytes().take_while(|&b| b == b' ').count();
            let start = end + gap;
            end = word_end(body, start)?;
            let word = &body[start..end];
            let word_width = width(word);
            let suffix = if end == body.len() { tail + 1 } else { 0 };
            if gap != 0 && column + gap + word_width + suffix > self.limit {
                output.push_str(self.newline);
                output.push_str(&continuation);
                column = width(&continuation);
            } else {
                output.push_str(&body[start - gap..start]);
                column += gap;
            }
            output.push_str(word);
            column += word_width;
        }
        output.push('}');
        output.contains('\n').then_some(output)
    }
}

// Treat formatting commands and their arguments as one word; wrap only at existing spaces outside commands.
fn word_end(body: &str, start: usize) -> Option<usize> {
    let mut at = start;
    while at < body.len() && body.as_bytes()[at] != b' ' {
        if body.as_bytes()[at] == b'\\' {
            let (name, end) = syntax::command_at(body, at)?;
            if !matches!(
                name,
                "textbf" | "textit" | "emph" | "textsf" | "textrm" | "texttt" | "textsc"
            ) {
                return None;
            }
            at = syntax::literal_group_end(body, end)?;
            if !wrap::plain_prose_body(&body[end + 1..at - 1]) {
                return None;
            }
        } else {
            let n = body[at..].find([' ', '\\']).map_or(body.len(), |i| at + i);
            if !wrap::plain_prose_body(&body[at..n]) {
                return None;
            }
            at = n;
        }
    }
    (at > start).then_some(at)
}
