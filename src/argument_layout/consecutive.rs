//! Align only the separators between complete, adjacent command calls.

use crate::edit_plan::{EditOrigin, EditPlan, RuleEdits};
use crate::parse_context::ParseContext;
use crate::source_model::{RuleMeaning, SourceModel};
use crate::{CompiledConfig, FormatError, syntax, wrap};
use std::ops::Range;

struct Row<'source> {
    name: &'source str,
    family: Option<&'static str>,
    group_key: Option<&'source str>,
    indent: &'source str,
    signature: String,
    slots: Vec<usize>,
    cells: Vec<&'source str>,
    gaps: Vec<Range<usize>>,
}

impl Row<'_> {
    fn matches(&self, other: &Self) -> bool {
        self.indent == other.indent
            && self.group_key == other.group_key
            && (self.signature == other.signature
                || self.name == "setlength" && self.group_key == Some("multicol"))
            && self.slots == other.slots
            && self.cells.len() == other.cells.len()
    }
}

pub fn collect_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let limit = config.config.wrap.columns;
    let tab = config.config.indent.width.max(1);
    let mut group: Vec<Row<'_>> = Vec::new();
    let mut plan = RuleEdits::default();
    let mut offset = 0usize;
    let mut all_share_family = true;
    let mut mixed_names = false;
    for physical in source.split_inclusive('\n') {
        let line = physical.trim_end_matches(['\r', '\n']);
        if line.contains('\\') {
            plan.reads
                .push(offset.saturating_sub(1)..offset + physical.len());
        }
        let next = row(source, line, offset, &analysis, config, &mut plan.reads);
        if !group.last().zip(next.as_ref()).is_some_and(|(last, next)| {
            last.matches(next)
                && ((last.name == next.name && !mixed_names)
                    || (all_share_family && next.family.is_some() && last.family == next.family))
        }) {
            align(source, &group, limit, tab, &mut plan.edits);
            group.clear();
            all_share_family = true;
            mixed_names = false;
        }
        if let Some(next) = next {
            mixed_names |= group.last().is_some_and(|last| last.name != next.name);
            all_share_family &= next.family.is_some();
            group.push(next);
        }
        offset += physical.len();
    }
    align(source, &group, limit, tab, &mut plan.edits);
    Ok(plan)
}

fn alignment_signature(raw: String) -> Option<String> {
    if syntax::xparse::extended(&raw) {
        return Some(raw);
    }
    if raw.contains('l') {
        return None;
    }
    // The internal compact grammar spells tight brackets O and delimited
    // options p or d. Translate them to xparse before reading spacing policy.
    Some(
        raw.chars()
            .map(|c| match c {
                'o' => "o",
                'O' => "!o",
                'p' => "d()",
                'd' => "d<>",
                'm' => "m",
                'g' => "g",
                _ => "",
            })
            .collect(),
    )
}

fn row<'a>(
    source: &str,
    line: &'a str,
    offset: usize,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    config: &CompiledConfig,
    reads: &mut Vec<Range<usize>>,
) -> Option<Row<'a>> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let package_only = !config.config.arguments.align_consecutive;
    if package_only
        && !trimmed.starts_with(r"\definecolor")
        && !trimmed.starts_with(r"\DeclareSIUnit")
        && !trimmed.starts_with(r"\setlength")
    {
        return None;
    }
    let model = analysis.model();
    let indent = &line[..line.len() - trimmed.len()];
    let (control, end) = syntax::command_at(line, indent.len())?;
    let name = control.trim_end_matches('*');
    let at = offset + indent.len();
    if syntax::is_protected(at, model.protected_ranges())
        || config.config.protect.commands.iter().any(|n| n == name)
        || config
            .config
            .syntax
            .commands
            .get(name)
            .is_some_and(|r| r.verbatim || r.preserve_body)
    {
        return None;
    }
    if name == "let" && control == name && !config.config.syntax.commands.contains_key(name) {
        return let_row(line, offset, indent, end);
    }
    let row_source = RowSource {
        line,
        offset,
        indent,
        name,
    };
    if package_only
        && control == "setlength"
        && model.invocation_context_at(at).has_package("multicol")
        && !analysis.declared_commands().contains(name)
        && !config.config.syntax.commands.contains_key(name)
        && !config.config.arguments.rules.contains_key(name)
    {
        return row_source.multicol(end);
    }
    let rule = model.invocation_rule(at)?;
    let unit_declaration = name == "DeclareSIUnit"
        && rule.origin == crate::source_model::RuleOrigin::Builtin
        && model.invocation_context_at(at).has_package("siunitx");
    let palette = name == "definecolor" && model.invocation_context_at(at).has_package("xcolor");
    if package_only && !(unit_declaration || palette) {
        return None;
    }
    let RuleMeaning::Arguments(arguments) = &rule.meaning else {
        return None;
    };
    let raw: String = arguments.slots().map(char::from).collect();
    let spec = alignment_signature(raw)?;
    let grammar = syntax::xparse::Signature::parse(&spec)?;
    let spacing = grammar.alignment_slots()?;
    let start = grammar.invocation_cursor(line, end);
    if control.ends_with('*') && start == end {
        return None;
    }
    let args = grammar.slot_ranges(line, start..line.len())?;
    let tail =
        row_source.trailing_comment(source, &grammar, start, args.last()?, spacing.len(), reads)?;
    // A domain reader can consume different boundaries from its shorthand
    // signature. Use only a matching interpretation of this actual call.
    if !matches_domain_arguments(model, at, offset, &args) {
        return None;
    }
    let unit_row = unit_declaration
        && args
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|arg| line[arg.range.clone()].starts_with('\\'));
    if unit_row || package_only {
        if rule.origin != crate::source_model::RuleOrigin::Builtin
            || analysis.declared_commands().contains(name)
            || config.config.syntax.commands.contains_key(name)
            || config.config.arguments.rules.contains_key(name)
        {
            return None;
        }
        return row_source.package_row(&args, spec, unit_row, palette);
    }
    let mut row = row_source.argument_row(
        &args,
        &spacing,
        spec,
        start,
        grammar.boolean_slots() & 1 != 0,
    )?;
    row.family = row_family(name, rule.origin, &row.slots, &row.gaps, tail);
    Some(row)
}

struct RowSource<'a> {
    line: &'a str,
    offset: usize,
    indent: &'a str,
    name: &'a str,
}

impl<'a> RowSource<'a> {
    fn trailing_comment(
        &self,
        source: &str,
        grammar: &syntax::xparse::Signature,
        start: usize,
        final_arg: &syntax::xparse::ArgumentSlot,
        slot_count: usize,
        reads: &mut Vec<Range<usize>>,
    ) -> Option<&'a str> {
        let offset = self.offset;
        let last = final_arg.range.end;
        // A trailing optional argument may start on the next physical line.
        if final_arg.slot + 1 < slot_count {
            let end = grammar.end(source, offset + start..source.len());
            let lookahead = crate::trivia::skip(source, offset + last);
            reads.push(
                offset + last
                    ..end
                        .unwrap_or(source.len())
                        .max(source.ceil_char_boundary((lookahead + 1).min(source.len()))),
            );
            if end? != offset + last {
                return None;
            }
        }
        let tail = self.line[last..].trim_start_matches([' ', '\t']);
        (tail.is_empty() || tail.starts_with('%')).then_some(tail)
    }

    fn multicol(&self, end: usize) -> Option<Row<'a>> {
        let Self {
            line,
            offset,
            indent,
            name,
        } = *self;
        let args =
            crate::layout::signature_argument_ranges(line, end..line.len(), b"gg".iter().copied());
        let [length, value] = args.as_slice() else {
            return None;
        };
        let register = &line[length.start + 1..length.end - 1];
        let tail = line[value.end..].trim_start();
        if !matches!(register, r"\columnsep" | r"\columnseprule")
            || !tail.is_empty() && !tail.starts_with('%')
        {
            return None;
        }
        Some(Row {
            name,
            family: None,
            group_key: Some("multicol"),
            indent,
            signature: register.to_owned(),
            slots: vec![],
            cells: vec![&line[..length.end], &line[value.start..]],
            gaps: std::iter::once(offset + length.end..offset + value.start).collect(),
        })
    }

    fn package_row(
        &self,
        args: &[syntax::xparse::ArgumentSlot],
        spec: String,
        unit_row: bool,
        palette: bool,
    ) -> Option<Row<'a>> {
        let Self {
            line,
            offset,
            indent,
            name,
        } = *self;
        let (key, left, right) = if unit_row {
            let [options @ .., unit, symbol] = args else {
                return None;
            };
            if !line[unit.range.start + 1..unit.range.end]
                .bytes()
                .all(|b| b.is_ascii_alphabetic())
                || !line[symbol.range.clone()].starts_with('{')
            {
                return None;
            }
            (
                options.first().map_or("", |opt| &line[opt.range.clone()]),
                unit.range.end,
                symbol.range.start,
            )
        } else if palette {
            // xcolor takes the model and specification after the name and optional prefix.
            let [.., prefix, model, value] = args else {
                return None;
            };
            let key = &line[model.body.clone()];
            if !line[model.range.clone()].starts_with('{')
                || !line[value.range.clone()].starts_with('{')
                || key.is_empty()
                || !key.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return None;
            }
            (key, prefix.range.end, model.range.start)
        } else {
            return None;
        };
        Some(Row {
            name,
            family: None,
            group_key: Some(key),
            indent,
            signature: spec,
            slots: args.iter().map(|arg| arg.slot).collect(),
            cells: vec![&line[..left], &line[right..]],
            gaps: std::iter::once(offset + left..offset + right).collect(),
        })
    }

    fn argument_row(
        &self,
        args: &[syntax::xparse::ArgumentSlot],
        spacing: &[bool],
        spec: String,
        start: usize,
        initial_boolean: bool,
    ) -> Option<Row<'a>> {
        let Self {
            line,
            offset,
            indent,
            name,
        } = *self;
        let mut from = 0;
        let mut prev = start;
        let mut cells = Vec::new();
        let mut gaps = Vec::new();
        let mut slots = Vec::new();
        for arg in args {
            let text = &line[arg.range.clone()];
            if !line[prev..arg.range.start]
                .bytes()
                .all(|b| matches!(b, b' ' | b'\t'))
            {
                return None;
            }
            if text == "*" && arg.slot == 0 && initial_boolean {
                prev = arg.range.end;
                continue;
            }
            if arg.body == arg.range || text.starts_with('\\') {
                return None;
            }
            if !slots.is_empty() && spacing[arg.slot] {
                cells.push(&line[from..prev]);
                gaps.push(offset + prev..offset + arg.range.start);
                from = arg.range.start;
            }
            slots.push(arg.slot);
            prev = arg.range.end;
        }
        if gaps.is_empty() {
            return None;
        }
        cells.push(&line[from..]);

        Some(Row {
            name,
            family: None,
            group_key: None,
            indent,
            signature: spec,
            slots,
            cells,
            gaps,
        })
    }
}

fn matches_domain_arguments(
    model: &SourceModel,
    at: usize,
    offset: usize,
    args: &[syntax::xparse::ArgumentSlot],
) -> bool {
    model.invocation_argument_ranges_at(at).is_none_or(|exact| {
        exact.len() == args.len()
            && exact
                .iter()
                .zip(args)
                .all(|(a, b)| a.range == (offset + b.range.start..offset + b.range.end))
    })
}

fn row_family(
    name: &str,
    origin: crate::source_model::RuleOrigin,
    slots: &[usize],
    gaps: &[Range<usize>],
    tail: &str,
) -> Option<&'static str> {
    if origin == crate::source_model::RuleOrigin::Builtin
        && slots == [0, 1]
        && gaps.len() == 1
        && !gaps[0].is_empty()
        && tail.is_empty()
    {
        match name {
            "fancyhead" | "fancyfoot" => Some("page fields"),
            "settowidth" | "settoheight" | "settodepth" => Some("length measurements"),
            _ => None,
        }
    } else {
        None
    }
}

fn let_row<'a>(line: &'a str, offset: usize, indent: &'a str, end: usize) -> Option<Row<'a>> {
    let (_, lhs) = syntax::command_at(
        line,
        end + line[end..].len() - line[end..].trim_start_matches([' ', '\t']).len(),
    )?;
    let equals = line.len() - line[lhs..].trim_start_matches([' ', '\t']).len();
    let rest = line[equals..]
        .strip_prefix('=')?
        .trim_start_matches([' ', '\t']);
    let (rhs, finish) = syntax::command_at(rest, 0)?;
    if equals == lhs || rhs.ends_with('*') || !rest[finish..].trim().is_empty() {
        return None;
    }
    Some(Row {
        name: "let",
        group_key: None,
        family: None,
        indent,
        signature: String::new(),
        slots: vec![],
        cells: vec![&line[..lhs], &line[equals..]],
        gaps: std::iter::once(offset + lhs..offset + equals).collect(),
    })
}

// Measure from the actual column so embedded tabs and wide glyphs align.
fn fitting_column_starts(rows: &[Row<'_>], limit: usize, tab: usize) -> Option<Vec<usize>> {
    let mut result = vec![0];
    let mut start = 0;
    for col in 0..rows.first()?.cells.len() {
        let end = rows
            .iter()
            .map(|r| start + wrap::display_width(r.cells[col], start, tab))
            .max()?;
        if end > limit {
            return None;
        }
        start = end + 1;
        result.push(start);
    }
    Some(result)
}

fn align(source: &str, mut rows: &[Row<'_>], limit: usize, tab: usize, edits: &mut EditPlan<'_>) {
    if let Some(first) = rows
        .first()
        .filter(|r| r.name == "setlength" && r.group_key == Some("multicol"))
        && rows.iter().all(|r| r.signature == first.signature)
    {
        return;
    }
    if rows.first().is_some_and(|row| row.group_key.is_some())
        && fitting_column_starts(rows, limit, tab).is_none()
    {
        return;
    }
    while rows.len() >= 2 {
        let Some(mut columns) = fitting_column_starts(&rows[..2], limit, tab) else {
            rows = &rows[1..];
            continue;
        };
        // Find the maximal fitting prefix without remeasuring every prefix.
        let mut count = 2;
        while count < rows.len() {
            let probe = (count * 2).min(rows.len());
            if let Some(probed_columns) = fitting_column_starts(&rows[..probe], limit, tab) {
                count = probe;
                columns = probed_columns;
                continue;
            }
            let mut high = probe;
            while high - count > 1 {
                let mid = count + (high - count) / 2;
                if let Some(probed_columns) = fitting_column_starts(&rows[..mid], limit, tab) {
                    count = mid;
                    columns = probed_columns;
                } else {
                    high = mid;
                }
            }
            break;
        }
        let (group, rest) = rows.split_at(count);
        for row in group {
            for (col, gap) in row.gaps.iter().enumerate() {
                let end = columns[col] + wrap::display_width(row.cells[col], columns[col], tab);
                let spaces = columns[col + 1] - end;
                if gap.len() != spaces || source[gap.clone()].contains('\t') {
                    edits.replace_from(
                        EditOrigin::ConsecutiveArguments,
                        gap.clone(),
                        " ".repeat(spaces),
                    );
                }
            }
        }
        rows = rest;
    }
}
