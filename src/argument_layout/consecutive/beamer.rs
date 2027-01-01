//! Beamer declarations with interchangeable template forms and optional theme options.

use super::super::command_rules::{PackageCalls, operand_protection};
use crate::alignment::{BeamerLayout, Consecutive};
use crate::edit_plan::{EditOrigin, RuleEdits};
use crate::parse_context::Control;
use crate::{layout, packages, syntax, wrap};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Color,
    Font,
    Template,
    Theme,
}

pub(super) fn kind(name: &str) -> Option<Kind> {
    match name {
        "setbeamercolor" => Some(Kind::Color),
        "setbeamerfont" => Some(Kind::Font),
        "setbeamertemplate" => Some(Kind::Template),
        "usetheme" | "usecolortheme" | "usefonttheme" | "useinnertheme" | "useoutertheme" => {
            Some(Kind::Theme)
        }
        _ => None,
    }
}

struct Row<'a> {
    kind: Kind,
    indent: &'a str,
    line: Range<usize>,
    head_end: usize,
    option: Option<Range<usize>>,
    value_start: usize,
    keys: Vec<&'a str>,
    separators: Vec<Range<usize>>,
}

pub(super) fn collect<'a>(
    calls: &PackageCalls<'_, '_>,
    controls: impl Iterator<Item = Control<'a>>,
    plan: &mut RuleEdits,
) {
    let mut group: Vec<Row<'_>> = Vec::new();
    let settings = &calls.config.config;
    let mut previous_name = "";
    for control in controls {
        let name = control.name.trim_end_matches('*');
        let Some(kind) = kind(name) else { continue };
        let at = control.token.span.start;
        if control.depth != 0
            || settings.beamer.alignment_for(name) == BeamerLayout::Preserve
            || !calls.standalone(at, name, "beamer")
            || [name, control.name].iter().any(|&key| {
                settings.arguments.rules.contains_key(key)
                    || settings.breaks.rules.contains_key(key)
                    || settings.syntax.commands.contains_key(key)
                    || settings.protect.commands.iter().any(|cmd| cmd == key)
                    || calls.analysis.declared_commands().contains(key)
            })
            || (control.name != name && !matches!(kind, Kind::Color | Kind::Font))
        {
            continue;
        }
        let Some(row) = parse(calls, at, control.end, kind) else {
            continue;
        };
        if group.last().is_some_and(|last| {
            last.kind != kind
                || settings.alignment.consecutive == Consecutive::SameCommand
                    && previous_name != name
                || last.indent != row.indent
                || !matches!(&calls.source[last.line.end..row.line.start], "\n" | "\r\n")
        }) {
            align(calls, &group, plan);
            group.clear();
        }
        previous_name = name;
        group.push(row);
    }
    align(calls, &group, plan);
}

fn parse<'a>(calls: &PackageCalls<'_, 'a>, at: usize, end: usize, kind: Kind) -> Option<Row<'a>> {
    let source = calls.source;
    let start = syntax::line_start(source, at);
    let finish = start
        + source[start..syntax::line_end(source, at)]
            .trim_end_matches(['\r', '\n'])
            .len();
    let mut cursor = end;
    let mut groups = Vec::new();
    // Only the first selector is part of Beamer's template dispatcher. Keep
    // all subsequent template-specific arguments and their spacing verbatim.
    let line_source = &source[..finish];
    while let Some(group) = layout::environment_argument_range(line_source, cursor, finish, b'g')
        .or_else(|| layout::environment_argument_range(line_source, cursor, finish, b'o'))
    {
        if !source[cursor..group.start]
            .trim_matches([' ', '\t'])
            .is_empty()
        {
            return None;
        }
        cursor = group.end;
        groups.push(group);
        if groups.len() >= 2 && kind != Kind::Template {
            break;
        }
    }
    let tail = source[cursor..finish].trim_start_matches([' ', '\t']);
    if !(tail.is_empty() || tail.starts_with('%'))
        || source[end..cursor].contains(['%', '#', '^'])
        || !operand_protection(calls.protected, &groups, at..cursor)
        // The built-in template reader shields both operands together. Only
        // their parsed separator is editable, never the template body.
        || kind != Kind::Template && groups.windows(2).any(|pair| {
            let boundary = pair[0].end;
            super::super::protected_at(boundary, calls.protected)
                .is_some_and(|span| span.start < boundary)
        })
    {
        return None;
    }
    let brace = |group: &Range<usize>| source.as_bytes()[group.start] == b'{';
    let (head_end, option, value) = match (kind, groups.as_slice()) {
        (Kind::Theme, [value]) if brace(value) => (end, None, value),
        (Kind::Theme, [opt, value]) if !brace(opt) && brace(value) => {
            (end, Some(opt.clone()), value)
        }
        (Kind::Template, [id, value, rest @ ..])
            if brace(id) && (rest.is_empty() || !brace(value)) =>
        {
            (id.end, None, value)
        }
        (Kind::Color | Kind::Font, [id, value]) if brace(id) && brace(value) => {
            (id.end, None, value)
        }
        _ => return None,
    };
    let mut row = Row {
        kind,
        indent: &source[start..at],
        line: start..finish,
        head_end,
        option,
        value_start: value.start,
        keys: Vec::new(),
        separators: Vec::new(),
    };
    if matches!(kind, Kind::Color | Kind::Font)
        && !syntax::is_protected(value.start, calls.protected)
    {
        row.read_keys(source, value.start + 1..value.end - 1);
    }
    Some(row)
}

impl<'a> Row<'a> {
    fn read_keys(&mut self, source: &'a str, range: Range<usize>) {
        let body = &source[range.clone()];
        let mut keys = Vec::new();
        let mut separators = Vec::new();
        for entry in packages::keys::definition_entries(body) {
            let raw = &body[entry.clone()];
            let field = raw.trim_start_matches([' ', '\t']);
            let Some((key, value)) = field.trim_end_matches(',').split_once('=') else {
                return;
            };
            let key = key.trim_end_matches([' ', '\t']);
            let known = match self.kind {
                Kind::Color => matches!(key, "use" | "parent" | "fg" | "bg"),
                Kind::Font => matches!(
                    key,
                    "parent"
                        | "size"
                        | "size*"
                        | "family"
                        | "family*"
                        | "series"
                        | "series*"
                        | "shape"
                        | "shape*"
                ),
                _ => false,
            };
            if !known || value.trim().is_empty() || keys.contains(&key) {
                return;
            }
            keys.push(key);
            if entry.start != 0 {
                let from = range.start + entry.start;
                separators.push(from..from + raw.len() - field.len());
            }
        }
        self.keys = keys;
        self.separators = separators;
    }
}

fn align(calls: &PackageCalls<'_, '_>, rows: &[Row<'_>], plan: &mut RuleEdits) {
    if rows.len() < 2 {
        return;
    }
    let source = calls.source;
    let tab = calls.config.config.indent.width.max(1);
    let limit = calls.config.config.layout.columns;
    let width = |span: Range<usize>, column| wrap::display_width(&source[span], column, tab);
    let head = |row: &Row<'_>| width(row.line.start..row.head_end, 0);
    let option_column = rows.iter().map(head).max().unwrap_or_default() + 1;
    let value_column = rows
        .iter()
        .filter_map(|row| row.option.clone())
        .map(|opt| option_column + width(opt, option_column) + 1)
        .max()
        .unwrap_or(option_column);
    let mut edits = Vec::new();
    for row in rows {
        let mut end = row.head_end;
        let mut column = head(row);
        if let Some(opt) = &row.option {
            edits.push((end..opt.start, option_column - column));
            end = opt.end;
            column = option_column + width(opt.clone(), option_column);
        }
        edits.push((end..row.value_start, value_column - column));
    }
    for run in rows.chunk_by(|left, right| left.keys == right.keys) {
        let checkpoint = edits.len();
        let mut column = value_column;
        let mut starts: Vec<_> = run.iter().map(|row| row.value_start).collect();
        if run.len() > 1 {
            for index in 0..run[0].separators.len() {
                let ends: Vec<_> = run
                    .iter()
                    .zip(&mut starts)
                    .map(|(row, start)| {
                        let gap = &row.separators[index];
                        let end = column + width(*start..gap.start, column);
                        *start = gap.end;
                        end
                    })
                    .collect();
                column = ends.iter().max().copied().unwrap_or_default() + 1;
                for (row, end) in run.iter().zip(ends) {
                    edits.push((row.separators[index].clone(), column - end));
                }
            }
        }
        if run
            .iter()
            .zip(starts)
            .any(|(row, start)| column + width(start..row.line.end, column) > limit)
        {
            edits.truncate(checkpoint);
            if run.iter().any(|row| {
                value_column + width(row.value_start..row.line.end, value_column) > limit
            }) {
                return;
            }
        }
    }
    for (gap, spaces) in edits {
        if gap.len() != spaces || source[gap.clone()].contains('\t') {
            plan.edits
                .replace_from(EditOrigin::ConsecutiveArguments, gap, " ".repeat(spaces));
        }
    }
}
