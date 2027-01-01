//! Align adjacent `PGFPlots` table sources and matching `TikZ` style fields.

use super::command_rules::{PackageCalls, operand_protection};
use crate::edit_plan::{EditOrigin, RuleEdits};
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, packages, syntax, trivia, wrap};
use std::ops::Range;

struct Row<'a> {
    line: Range<usize>,
    indent: &'a str,
    keys: Vec<&'a str>,
    fields: Vec<String>,
    tail: usize,
}

pub fn collect_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let settings = &config.config;
    let mut plan = RuleEdits::default();
    if !settings.tikz_alignment() {
        return Ok(plan);
    }
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(settings);
    let calls = PackageCalls {
        source,
        config,
        analysis: &analysis,
        protected: &parsed.protected,
    };
    let mut plots = Vec::new();
    for control in parsed.controls(&analysis) {
        let name = control.name;
        let package = match name {
            "addplot" if settings.plot_tables().inline() => "pgfplots",
            "tikzset" => "tikz",
            _ => continue,
        };
        let at = control.token.span.start;
        if control.depth != 0
            || settings.arguments.rules.contains_key(name)
            || settings.breaks.rules.contains_key(name)
            || !calls.standalone(at, name, package)
        {
            continue;
        }
        if name == "tikzset" {
            styles(&calls, control.end, &mut plan);
        } else if analysis
            .model()
            .invocation_context_at(at)
            .environment()
            .is_some_and(packages::pgfplots_options::plot_environment)
        {
            let start = syntax::line_start(source, at);
            let end = syntax::line_end(source, at);
            plan.reads.push(start.saturating_sub(1)..end);
            if let Some(row) = plot(&calls, start..at, control.end..end) {
                plots.push(row);
            }
        }
    }
    align(&calls, &plots, &mut plan);
    Ok(plan)
}

fn options(raw: &str, spacing: bool) -> Option<String> {
    if raw.is_empty() {
        return Some(String::new());
    }
    if super::group_end(raw, 0, &[])? != raw.len() {
        return None;
    }
    let body = raw.strip_prefix('[')?.strip_suffix(']')?;
    if !spacing {
        return Some(raw.to_owned());
    }
    let mut result = String::from("[");
    for entry in packages::keys::definition_entries(body) {
        let raw = &body[entry.clone()];
        if entry.start == 0 {
            result.push_str(raw);
        } else {
            result.push(' ');
            result.push_str(raw.trim_start_matches([' ', '\t']));
        }
    }
    result.push(']');
    Some(result)
}

fn plot<'a>(
    calls: &PackageCalls<'_, 'a>,
    indent: Range<usize>,
    rest: Range<usize>,
) -> Option<Row<'a>> {
    let source = calls.source;
    let finish = source[..rest.end].trim_end_matches(['\r', '\n']).len();
    let line = &source[..finish];
    let (table_options, data) = packages::circuits_timing::plot_table(line, rest.start)?;
    // The table reader may shield its options and data as one span.
    if line[rest.start..data.start].contains(['%', '#', '"', ';'])
        || !operand_protection(
            calls.protected,
            &[table_options.clone(), data.clone()],
            indent.end..data.end,
        )
    {
        return None;
    }
    let tail = line[data.end..]
        .trim_start()
        .strip_prefix(';')?
        .trim_start();
    if !tail.is_empty() && !tail.starts_with('%') {
        return None;
    }
    let prefix = line[indent.start..table_options.start]
        .trim_end()
        .strip_suffix("table")?
        .trim_end();
    let spacing = calls.config.config.tikz_spacing();
    let mut head = prefix.to_owned();
    if let Some(open) = prefix.find('[') {
        head.truncate(open);
        head.push_str(&options(&prefix[open..], spacing)?);
    }
    let table = format!("table{}", options(&line[table_options], spacing)?);
    Some(Row {
        line: indent.start..finish,
        indent: &line[indent],
        keys: Vec::new(),
        fields: vec![head, table],
        tail: data.start,
    })
}

fn styles(calls: &PackageCalls<'_, '_>, end: usize, plan: &mut RuleEdits) {
    let source = calls.source;
    let open = trivia::skip(source, end);
    if source.as_bytes().get(open) != Some(&b'{') {
        return;
    }
    let Some(close) = super::group_end(source, open, calls.protected) else {
        return;
    };
    plan.reads.push(syntax::line_start(source, end)..close);
    let body = &source[open + 1..close - 1];
    let mut rows = Vec::new();
    for entry in packages::keys::definition_entries(body) {
        let start = open + 1 + entry.start;
        let finish = open + 1 + entry.end;
        let at = finish - source[start..finish].trim_start().len();
        if at == finish {
            continue;
        }
        let line = syntax::line_start(source, at);
        let stop = syntax::line_end(source, at);
        let last = line + source[line..stop].trim_end_matches(['\r', '\n']).len();
        if line >= start
            && source[at..finish].trim_end() == source[at..last].trim_end()
            && let Some(row) = style(calls, line..at, last)
        {
            rows.push(row);
        }
    }
    align(calls, &rows, plan);
}

fn style<'a>(calls: &PackageCalls<'_, 'a>, indent: Range<usize>, finish: usize) -> Option<Row<'a>> {
    let source = calls.source;
    let raw = source[indent.end..finish]
        .trim_end()
        .trim_end_matches(',')
        .trim_end();
    let (name, value) = raw.split_once('=')?;
    let name = name.trim_end().strip_suffix("/.style")?;
    let value = value.trim();
    if name.is_empty()
        || name.contains(['\\', '%', '#', '{', '}'])
        || value.contains(['%', '#', '"', ';', '\\'])
    {
        return None;
    }
    let body = value.strip_prefix('{')?.strip_suffix('}')?;
    let open = indent.end + raw.len() - value.len();
    let group = open..open + value.len();
    // The built-in delayed reader can protect the entire style operand.
    if syntax::balanced_end(value, 0, b'{', b'}')? != value.len()
        || !operand_protection(
            calls.protected,
            std::slice::from_ref(&group),
            indent.start..finish,
        )
    {
        return None;
    }
    let mut keys = Vec::new();
    let mut fields = Vec::new();
    let mut tail = open + 1;
    for entry in packages::keys::definition_entries(body) {
        let raw = &body[entry.clone()];
        let field = raw.trim_start_matches([' ', '\t']);
        let option = field.trim_end_matches(',');
        let key = option.split_once('=').map_or(option, |(key, _)| key).trim();
        if key.is_empty() || key.contains(['/', '{', '}', '[', ']']) {
            return None;
        }
        keys.push(match key {
            "rectangle" | "circle" | "ellipse" | "diamond" | "coordinate" => "shape",
            _ => key,
        });
        if entry.start == 0 {
            fields.push(source[indent.start..open + 1 + entry.end].to_owned());
        } else {
            tail = open + 1 + entry.end - field.len();
            fields.push(field.to_owned());
        }
    }
    if keys.len() < 2 {
        return None;
    }
    fields.pop();
    Some(Row {
        line: indent.start..finish,
        indent: &source[indent],
        keys,
        fields,
        tail,
    })
}

fn align(calls: &PackageCalls<'_, '_>, rows: &[Row<'_>], plan: &mut RuleEdits) {
    let source = calls.source;
    let tab = calls.config.config.indent.width.max(1);
    let limit = calls.config.config.tikz_columns();
    'groups: for group in rows.chunk_by(|left, right| {
        left.indent == right.indent
            && left.keys == right.keys
            && matches!(&source[left.line.end..right.line.start], "\n" | "\r\n")
    }) {
        if group.len() < 2 {
            continue;
        }
        let mut output = vec![String::new(); group.len()];
        let mut column = 0;
        for index in 0..group[0].fields.len() {
            let width = |row: &Row<'_>| wrap::display_width(&row.fields[index], column, tab);
            let next = group.iter().map(width).max().unwrap_or_default() + 1;
            if column + next > limit {
                continue 'groups;
            }
            for (row, text) in group.iter().zip(&mut output) {
                text.push_str(&row.fields[index]);
                text.extend(std::iter::repeat_n(' ', next - width(row)));
            }
            column += next;
        }
        if group.iter().any(|row| {
            column + wrap::display_width(&source[row.tail..row.line.end], column, tab) > limit
        }) {
            continue;
        }
        for (row, text) in group.iter().zip(output) {
            let range = row.line.start..row.tail;
            if source[range.clone()] != text {
                plan.edits
                    .replace_from(EditOrigin::ConsecutiveArguments, range, text);
            }
        }
    }
}
