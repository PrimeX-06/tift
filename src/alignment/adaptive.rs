use super::{
    AlignmentConfig, Justification, MeasuredCell, MeasuredRow, RowFold, SectionGrid, SectionWriter,
    cell_justification, trailing_indent_width,
};

const MAX_OUTLIER_PASSES: usize = 16;
const MAX_LINE_CANDIDATES: usize = 256;

#[derive(Clone, Copy, Default)]
struct Column {
    width: usize,
    decimal: usize,
    fraction: usize,
}

impl Column {
    fn include(&mut self, cell: &MeasuredCell) {
        self.width = self.width.max(cell.width);
        if let Some(left) = cell.decimal_at {
            self.decimal = self.decimal.max(left);
            self.fraction = self.fraction.max(cell.width - left);
            self.width = self.width.max(self.decimal + self.fraction);
        }
    }
}

pub(super) struct Plan<'a> {
    columns: Vec<Column>,
    breaks: Vec<usize>,
    fold: &'a RowFold,
}

impl Plan<'_> {
    pub(super) fn write(
        &self,
        row: &MeasuredRow,
        settings: &AlignmentConfig,
        align_break: bool,
        output: &mut String,
    ) {
        let indent = &row.prefix[row.prefix.trim_end_matches([' ', '\t']).len()..];
        let mut cuts = self.breaks.iter().copied().peekable();
        for (index, (cell, column)) in row.cells.iter().zip(&self.columns).enumerate() {
            if index != 0 {
                if cuts.next_if_eq(&index).is_some() {
                    output.push_str(self.fold.newline);
                    output.push_str(indent);
                    output.push_str(&self.fold.unit);
                } else {
                    output.extend(std::iter::repeat_n(' ', settings.spaces_before));
                }
                output.push_str(row.delimiters[index - 1]);
                if !cell.text.is_empty() {
                    output.extend(std::iter::repeat_n(' ', settings.spaces_after));
                }
            }
            let alignment = cell_justification(settings, cell);
            let pad = column.width.saturating_sub(cell.width);
            let (before, after) = cell.padding(alignment, pad, column.decimal);
            let last = index + 1 == row.cells.len();
            if !last || align_break || settings.justification == Justification::Columns {
                output.extend(std::iter::repeat_n(' ', before));
            }
            output.push_str(&cell.text);
            if (last && align_break) || (!last && cuts.peek() != Some(&(index + 1))) {
                output.extend(std::iter::repeat_n(' ', after));
            }
        }
        if row.has_row_break() {
            output.extend(std::iter::repeat_n(' ', settings.spaces_before_row_break));
        }
    }
}

fn overflow(row: &MeasuredRow, writer: &SectionWriter, grid: &SectionGrid, limit: usize) -> bool {
    let settings = writer.settings;
    let mut width = trailing_indent_width(&row.prefix, writer.tab_width) + row.tail_width(settings);
    let align = grid.aligns_break(row, settings);
    let mut start = 0;
    for (index, cell) in row.cells.iter().enumerate() {
        let end = start + cell.span;
        let target =
            grid.sizes.widths[start..end].iter().sum::<usize>() + grid.sizes.gap * (cell.span - 1);
        let pad = target.saturating_sub(cell.width);
        width += cell.width;
        if index < row.delimiters.len() || align {
            width += pad;
        } else if settings.justification == Justification::Columns {
            let decimals = &grid.sizes.decimal_widths;
            let decimal = decimals.get(start).map_or(0, |pair| pair.0);
            let alignment = cell_justification(settings, cell);
            width += cell.padding(alignment, pad, decimal).0;
        }
        if index < row.delimiters.len() {
            let (before, after) = grid.delimiter_spaces(index, row, settings);
            width += before + grid.sizes.delimiter_width + after;
        }
        start = end;
    }
    if align && start < grid.columns {
        width += grid.sizes.widths[start..].iter().sum::<usize>()
            + grid.sizes.gap * (grid.columns - start);
    }
    width > limit
}

pub(super) fn plan<'a>(
    rows: &[MeasuredRow],
    writer: &SectionWriter<'_, 'a>,
    grid: &SectionGrid,
    fold: &'a RowFold,
) -> Vec<Option<Plan<'a>>> {
    let usable = |row: &MeasuredRow| {
        row.eligible()
            && row.starts_physical_line
            && !row.cells.is_empty()
            && row.cells.iter().all(|cell| !cell.text.contains('\n'))
    };
    let needs_layout = |row: &MeasuredRow| row.folded || overflow(row, writer, grid, fold.limit);
    if !rows.iter().any(|row| usable(row) && needs_layout(row)) {
        return Vec::new();
    }
    let mut plans: Vec<_> = (0..rows.len()).map(|_| None).collect();
    let mut start = 0;
    while start < rows.len() {
        let first = &rows[start];
        if !usable(first) {
            start += 1;
            continue;
        }
        let indent = trailing_indent_width(&first.prefix, writer.tab_width);
        let mut end = start + 1;
        while let Some(next) = rows.get(end)
            && usable(next)
            && next.folded == first.folded
            && next.cells.len() == first.cells.len()
            && next
                .cells
                .iter()
                .map(|cell| cell.span)
                .eq(first.cells.iter().map(|cell| cell.span))
            && trailing_indent_width(&next.prefix, writer.tab_width) == indent
        {
            end += 1;
        }
        let group = &rows[start..end];
        if group.iter().any(needs_layout) {
            let layout = Group {
                fold,
                settings: writer.settings,
                indent,
                continuation: indent
                    + trailing_indent_width(&fold.unit, writer.tab_width)
                    + 1
                    + writer.settings.spaces_after,
                gap: grid.sizes.gap,
            };
            if first.folded {
                layout.fold_rows(group, &mut plans[start..end]);
            } else {
                layout.fit_rows(group, &mut plans[start..end]);
            }
        }
        start = end;
    }
    plans
}

struct Group<'a> {
    fold: &'a RowFold,
    settings: &'a AlignmentConfig,
    indent: usize,
    continuation: usize,
    gap: usize,
}

fn include(columns: &mut [Column], row: &MeasuredRow) {
    for (column, cell) in columns.iter_mut().zip(row.cells.iter()) {
        column.include(cell);
    }
}

fn width(columns: &[Column]) -> usize {
    columns.iter().map(|column| column.width).sum()
}

#[derive(Default, Clone)]
struct Peak {
    owner: usize,
    largest: usize,
    second: usize,
}

impl Peak {
    fn add(&mut self, index: usize, value: usize) {
        if value > self.largest {
            self.second = self.largest;
            self.largest = value;
            self.owner = index;
        } else {
            self.second = self.second.max(value);
        }
    }
}

impl<'a> Group<'a> {
    fn budget(&self, row: &MeasuredRow) -> usize {
        self.fold.limit.saturating_sub(
            self.indent + row.tail_width(self.settings) + self.gap * row.delimiters.len(),
        )
    }

    fn fit_rows(&self, rows: &[MeasuredRow], plans: &mut [Option<Plan<'a>>]) {
        let count = rows[0].cells.len();
        let mut active: Vec<_> = (0..rows.len()).collect();
        let mut columns = vec![Column::default(); count];
        for _ in 0..MAX_OUTLIER_PASSES {
            columns.fill(Column::default());
            let mut peaks = vec![Peak::default(); count + 1];
            let mut budget = self.fold.limit;
            for (slot, &index) in active.iter().enumerate() {
                let row = &rows[index];
                include(&mut columns, row);
                budget = budget.min(self.budget(row));
                for (peak, cell) in peaks.iter_mut().zip(row.cells.iter()) {
                    peak.add(slot, cell.width);
                }
                peaks[count].add(slot, row.tail_width(self.settings));
            }
            if width(&columns) <= budget {
                for (row, plan) in rows.iter().zip(plans.iter_mut()) {
                    *plan = Some(self.partial(row, &columns));
                }
                return;
            }
            let mut savings = vec![0; active.len()];
            for peak in peaks {
                savings[peak.owner] += peak.largest - peak.second;
            }
            let Some((slot, &saving)) = savings.iter().enumerate().max_by_key(|(_, n)| **n) else {
                break;
            };
            if saving == 0 || active.len() == 1 {
                break;
            }
            active.remove(slot);
        }
        let mut start = 0;
        while start < rows.len() {
            columns.fill(Column::default());
            include(&mut columns, &rows[start]);
            let mut budget = self.budget(&rows[start]);
            let mut end = start + 1;
            while let Some(next) = rows.get(end) {
                let mut candidate = columns.clone();
                include(&mut candidate, next);
                budget = budget.min(self.budget(next));
                if width(&candidate) > budget {
                    break;
                }
                columns = candidate;
                end += 1;
            }
            for (row, plan) in rows[start..end].iter().zip(&mut plans[start..end]) {
                *plan = Some(self.partial(row, &columns));
            }
            start = end;
        }
    }

    fn partial(&self, row: &MeasuredRow, shared: &[Column]) -> Plan<'a> {
        let mut columns = shared.to_vec();
        let mut spare = self
            .budget(row)
            .saturating_sub(row.cells.iter().map(|cell| cell.width).sum());
        let mut target = 0;
        let mut used = 0;
        for (column, cell) in columns.iter_mut().zip(row.cells.iter()) {
            target += column.width;
            used += cell.width;
            let pad = target.saturating_sub(used);
            column.width = cell.width;
            if pad <= spare && cell.measure {
                column.width += pad;
                used += pad;
                spare -= pad;
            }
        }
        Plan {
            columns,
            breaks: Vec::new(),
            fold: self.fold,
        }
    }

    fn fold_rows(&self, rows: &[MeasuredRow], plans: &mut [Option<Plan<'a>>]) {
        let mut shared = vec![Column::default(); rows[0].cells.len()];
        let mut tail = 0;
        for row in rows {
            include(&mut shared, row);
            tail = tail.max(row.tail_width(self.settings));
        }
        let common = self.cuts(&shared, tail);
        for (row, plan) in rows.iter().zip(plans) {
            let mut columns = vec![Column::default(); row.cells.len()];
            include(&mut columns, row);
            let mut breaks = self.cuts(&columns, row.tail_width(self.settings));
            if common.len() == breaks.len() {
                for (cell, target) in columns.iter_mut().zip(&shared) {
                    if target.width + self.continuation <= self.fold.limit {
                        *cell = *target;
                    }
                }
                breaks.clone_from(&common);
            }
            *plan = Some(Plan {
                columns,
                breaks,
                fold: self.fold,
            });
        }
    }

    fn cuts(&self, columns: &[Column], tail: usize) -> Vec<usize> {
        let count = columns.len();
        let mut best = vec![(0usize, 0u128, count); count + 1];
        for start in (0..count).rev() {
            let mut used = if start == 0 {
                self.indent
            } else {
                self.continuation
            };
            let mut choice = (usize::MAX, u128::MAX, count);
            for end in start + 1..=count.min(start + MAX_LINE_CANDIDATES) {
                used += columns[end - 1].width;
                if end == count {
                    used += tail;
                }
                if used > self.fold.limit && end > start + 1 {
                    break;
                }
                let slack = self.fold.limit.saturating_sub(used) as u128;
                let (lines, cost, _) = best[end];
                choice = choice.min((lines + 1, cost.saturating_add(slack * slack), end));
                used += self.gap;
            }
            best[start] = choice;
        }
        let mut cuts = Vec::new();
        let mut index = best[0].2;
        while index < count {
            cuts.push(index);
            index = best[index].2;
        }
        cuts
    }
}
