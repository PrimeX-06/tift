//! Secondary alignment within individual equation columns.

use super::{
    Justification, MeasuredRow, SectionWriter, cell_justification, measure_width, syntax,
    trailing_indent_width, trim_cell_end,
};

pub(super) fn supports(environment: &str) -> bool {
    matches!(
        environment.trim_end_matches('*'),
        "align"
            | "aligned"
            | "alignat"
            | "alignedat"
            | "xalignat"
            | "xxalignat"
            | "flalign"
            | "eqnarray"
            | "split"
    )
}

pub(super) fn has_separator(text: &str, separators: &[String]) -> bool {
    separators
        .iter()
        .any(|name| text.split('\\').skip(1).any(|tail| tail.starts_with(name)))
}

// Only the first outer separator belongs to the formula/condition boundary.
fn separator(text: &str, separators: &[String]) -> Option<usize> {
    if !has_separator(text, separators) {
        return None;
    }
    let mut at = 0;
    let mut depth = 0usize;
    while at < text.len() {
        match text.as_bytes()[at] {
            b'{' => at = syntax::balanced_end(text, at, b'{', b'}')?,
            b'(' | b'[' => {
                depth += 1;
                at += 1;
            }
            b')' | b']' => {
                depth = depth.checked_sub(1)?;
                at += 1;
            }
            b'\\' => {
                let (name, end) = syntax::command_at(text, at)?;
                if depth == 0 && separators.iter().any(|s| s == name) {
                    return (at > 0 && !text[end..].trim().is_empty()).then_some(at);
                }
                if matches!(name, "begin" | "end") {
                    return None;
                }
                at = end;
            }
            _ => at += 1,
        }
    }
    None
}

impl SectionWriter<'_, '_> {
    pub(super) fn align_conditions(
        &self,
        source: &str,
        rows: &mut [MeasuredRow],
        columns: usize,
        limit: usize,
        separators: &[String],
    ) {
        let width = self.settings.width;
        let mut targets = vec![(0, 0); columns];
        let mut anchors = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            if !row.eligible()
                || row.folded
                || !row.starts_physical_line
                || row
                    .cells
                    .iter()
                    .any(|cell| cell.span != 1 || cell.text.contains(['\n', '%', '#', '$']))
            {
                continue;
            }
            for (column, cell) in row.cells.iter().enumerate() {
                if !cell.measure || cell_justification(self.settings, cell) != Justification::Left {
                    continue;
                }
                let Some(at) = separator(&cell.text, separators) else {
                    continue;
                };
                // The extracted trailing tag can contain protected arguments.
                // Only the source prefix through the separator needs to be editable.
                if syntax::overlaps(&cell.source, self.opaque) {
                    let raw = source[cell.source.clone()].trim_ascii_start();
                    let start = cell.source.end - raw.len();
                    if !raw.starts_with(cell.text.as_ref())
                        || syntax::overlaps(&(start..start + at + 1), self.opaque)
                    {
                        continue;
                    }
                }
                let prefix = trim_cell_end(&cell.text[..at]);
                let left = measure_width(prefix, width);
                let (count, target) = &mut targets[column];
                *count += 1;
                *target = (*target).max(left + 1);
                anchors.push((index, column, prefix.len()..at, left));
            }
        }
        for group in anchors.chunk_by(|a, b| a.0 == b.0) {
            let row = &mut rows[group[0].0];
            let indent = trailing_indent_width(&row.prefix, self.tab_width);
            let label = row
                .equation_label
                .map_or(0, |s| 1 + measure_width(s.text, width));
            let mut current = row.natural_width(self.settings, indent) + label;
            for &(_, column, ref gap, left) in group {
                let (count, target) = targets[column];
                if count < 2 {
                    continue;
                }
                let cell = &mut row.cells[column];
                let padding = target - left;
                let original = &cell.text[gap.clone()];
                let next = current.saturating_sub(measure_width(original, width)) + padding;
                if next <= limit && (gap.len() != padding || original.contains('\t')) {
                    cell.text
                        .to_mut()
                        .replace_range(gap.clone(), &" ".repeat(padding));
                    cell.width = measure_width(&cell.text, width);
                    current = next;
                }
            }
        }
    }
}
