//! Literal Beamer overlay specifications and adjacent presentation rows.

use super::{beamer_records, column, command_rules::PackageCalls};
use crate::alignment::BeamerLayout;
use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, FormatError, syntax};
use std::ops::Range;

fn has_overlay(source: &str) -> bool {
    source.contains("{beamer}")
        || [
            r"\item",
            r"\only",
            r"\onslide",
            r"\visible",
            r"\invisible",
            r"\uncover",
            r"\alt",
            r"\temporal",
            r"\alert",
            r"\action",
            r"\note",
            r"\trans",
        ]
        .iter()
        .any(|cmd| source.contains(cmd))
}

fn possible_class(source: &str) -> bool {
    source.contains("beamer")
}

pub fn has_spacing(source: &str) -> bool {
    source.contains('<') && possible_class(source) && has_overlay(source)
}

pub fn has_rows(source: &str) -> bool {
    possible_class(source)
        && (source.contains('<') && has_overlay(source) || beamer_records::active(source))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Item,
    Content,
    Slide,
    Note,
    Transition,
    Specification,
}

fn kind(name: &str) -> Option<Kind> {
    Some(match name {
        "item" => Kind::Item,
        "only" | "visible" | "uncover" | "invisible" | "alert" | "action" => Kind::Content,
        "onslide" | "onslide*" => Kind::Slide,
        "note" => Kind::Note,
        "alt" | "temporal" | "againframe" | "hyperlink" | "hypertarget" => Kind::Specification,
        _ if beamer_records::is_transition(name) => Kind::Transition,
        _ => return None,
    })
}

// Generic same-command alignment must not narrow part of a mixed group.
pub(super) fn owns_content(config: &CompiledConfig, name: &str, tail: &str) -> bool {
    config.config.alignment.enabled
        && config.config.beamer.alignment_for(name) != BeamerLayout::Preserve
        && !config.config.syntax.commands.contains_key(name)
        && match kind(name) {
            Some(Kind::Content | Kind::Slide) => tail.trim_start().starts_with('<'),
            Some(Kind::Note | Kind::Transition) => true,
            _ => false,
        }
}

fn horizontal(text: &str, at: usize) -> usize {
    text.len() - text[at..].trim_start_matches([' ', '\t']).len()
}

fn spec(text: &str, start: usize) -> Option<Range<usize>> {
    let rest = text[start..].strip_prefix('<')?;
    let end = rest
        .bytes()
        .position(|b| !b.is_ascii_alphanumeric() && !b" \t-+.,|:@()".contains(&b))?;
    if rest.as_bytes()[end] != b'>' || rest[..end].trim().is_empty() {
        return None;
    }
    Some(start..start + end + 2)
}

fn normalized(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for ch in text.chars().filter(|ch| !ch.is_ascii_whitespace()) {
        result.push(ch);
        if matches!(ch, ',' | '|') {
            result.push(' ');
        }
    }
    result
}

fn eligible(calls: &PackageCalls<'_, '_>, at: usize, control: &str) -> bool {
    let name = control.trim_end_matches('*');
    calls.config.config.beamer.alignment_for(name) != BeamerLayout::Preserve
        && !calls.config.config.arguments.rules.contains_key(name)
        && !calls.config.config.breaks.rules.contains_key(name)
        && calls.builtin(at, name, "beamer")
        && !calls.conditional(at)
        && !syntax::is_protected(at, calls.protected)
}

pub fn spacing(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let mut plan = RuleEdits::default();
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    if analysis.model().document_class() != Some("beamer") || analysis.has_translation_risk() {
        return Ok(plan);
    }
    let calls = PackageCalls {
        source,
        config,
        analysis: &analysis,
        protected: &parsed.protected,
    };
    for control in parsed.controls(&analysis) {
        let Some(kind) = kind(control.name) else {
            continue;
        };
        let at = control.token.span.start;
        let start = horizontal(source, control.end);
        let start = if kind == Kind::Slide && source[start..].starts_with(['+', '*']) {
            start + 1
        } else {
            start
        };
        let Some(range) = spec(source, start) else {
            continue;
        };
        if !eligible(&calls, at, control.name) || syntax::overlaps(&range, calls.protected) {
            continue;
        }
        let end = syntax::line_end(source, range.end);
        let tail = source[range.end..end].trim_start();
        if kind == Kind::Slide && tail.starts_with('%') {
            continue;
        }
        plan.reads.push(at..end);
        let original = &source[range.clone()];
        let formatted = normalized(original);
        if formatted != original {
            plan.edits.replace(range, formatted);
        }
    }
    Ok(plan)
}

struct Row<'a> {
    kind: Kind,
    indent: &'a str,
    command: &'a str,
    overlay: &'a str,
    label: &'a str,
    has_body: bool,
    prefix: Range<usize>,
    end: usize,
    continuations: Vec<Range<usize>>,
}

fn parse_row<'a>(calls: &PackageCalls<'_, 'a>, line: &'a str, offset: usize) -> Option<Row<'a>> {
    let at = horizontal(line, 0);
    let (name, mut end) = syntax::command_at(line, at)?;
    let mut kind = kind(name)?;
    if kind == Kind::Specification || !eligible(calls, offset + at, name) {
        return None;
    }
    if kind == Kind::Slide && line[end..].starts_with('+') {
        end += 1;
    }
    let start = horizontal(line, end);
    if kind == Kind::Slide && line[..end].ends_with(['+', '*']) && start != end {
        return None;
    }
    let overlay = match spec(line, start) {
        Some(range) => &line[range],
        None if matches!(kind, Kind::Item | Kind::Note | Kind::Transition)
            && !line[start..].starts_with('<') =>
        {
            ""
        }
        _ => return None,
    };
    let mut body = horizontal(line, start + overlay.len());
    let mut label = "";
    if matches!(kind, Kind::Item | Kind::Note) && line[body..].starts_with('[') {
        let after = syntax::balanced_end(line, body, b'[', b']')?;
        label = &line[body..after];
        body = horizontal(line, after);
        if line[body..].starts_with('<') {
            return None;
        }
    }
    if kind == Kind::Slide && line[body..].starts_with('{') {
        kind = Kind::Content;
    }
    let effect = kind == Kind::Transition && name != "transduration";
    let has_body = !line[body..].is_empty() && !line[body..].starts_with('%');
    if !has_body {
        if !effect || overlay.is_empty() {
            return None;
        }
        // Keep any gap before a trailing comment outside the editable prefix.
        body = start + overlay.len();
    } else if matches!(kind, Kind::Content | Kind::Note | Kind::Transition) {
        let (open, close) = if effect { (b'[', b']') } else { (b'{', b'}') };
        let after = syntax::balanced_end(line, body, open, close)?;
        let tail = line[after..].trim_start();
        if !tail.is_empty() && !tail.starts_with('%') {
            return None;
        }
    }
    let prefix = offset + at..offset + body;
    if syntax::overlaps(&prefix, calls.protected) {
        return None;
    }
    Some(Row {
        kind,
        indent: &line[..at],
        command: &line[at..end],
        overlay,
        label,
        has_body,
        prefix,
        end: offset + line.len(),
        continuations: Vec::new(),
    })
}

fn align(source: &str, config: &CompiledConfig, rows: &[Row<'_>], plan: &mut RuleEdits) {
    if rows.len() < 2 {
        return;
    }
    // Plain item labels belong to the list layout, even in a Beamer document.
    let first = &rows[0];
    if rows.iter().all(|r| r.overlay.is_empty())
        && (first.kind == Kind::Item
            || first.kind == Kind::Note && rows.iter().all(|r| r.label == first.label))
    {
        return;
    }
    let settings = &config.config;
    let tab = settings.indent.width.max(1);
    let columns = settings.beamer.alignment_for(&first.command[1..]) == BeamerLayout::Columns;
    let separate = columns && matches!(first.kind, Kind::Content | Kind::Transition);
    let command_width = rows.iter().map(|r| r.command.len()).max().unwrap_or(0);
    let mut heads: Vec<String> = rows
        .iter()
        .map(|row| {
            // The zero-argument reader after onslide+ requires an adjacent '<'.
            if separate && !row.overlay.is_empty() && !row.command.ends_with(['+', '*']) {
                format!("{:<command_width$} {}", row.command, row.overlay)
            } else {
                format!("{}{}", row.command, row.overlay)
            }
        })
        .collect();
    if columns {
        align_actions(&mut heads, settings.layout.columns);
    }
    let head_width = heads.iter().map(String::len).max().unwrap_or(0);
    let label_start = column(rows[0].indent, tab) + head_width + 1;
    let label_width = rows
        .iter()
        .map(|r| crate::wrap::display_width(r.label, label_start, tab))
        .max()
        .unwrap_or(0);
    let body_column = head_width + 1 + if label_width > 0 { label_width + 1 } else { 0 };
    let target = column(rows[0].indent, tab) + body_column;
    if rows.iter().zip(&heads).any(|(row, head)| {
        let target = if row.has_body {
            target
        } else {
            column(row.indent, tab) + head.len()
        };
        let exceeds = |body: &str| {
            target + crate::wrap::display_width(body, target, tab) > settings.layout.columns
        };
        exceeds(&source[row.prefix.end..row.end])
            || row.continuations.iter().any(|span| {
                exceeds(source[span.end..syntax::line_end(source, span.end)].trim_end())
            })
            || !row.continuations.is_empty()
                && settings.indent.maximum.is_some_and(|limit| target > limit)
    }) {
        return;
    }
    for (row, mut head) in rows.iter().zip(heads) {
        if !row.label.is_empty() {
            head.push_str(&" ".repeat(head_width + 1 - head.len()));
            head.push_str(row.label);
        }
        if row.has_body {
            let end = crate::wrap::display_width(&head, column(row.indent, tab), tab);
            head.push_str(&" ".repeat(body_column - end));
        }
        if source[row.prefix.clone()] != head {
            plan.edits.replace(row.prefix.clone(), head);
        }
        for span in &row.continuations {
            let indent = format!("{}{}", row.indent, " ".repeat(body_column));
            if source[span.clone()] != indent {
                plan.edits.replace(span.clone(), indent);
            }
        }
    }
}

// A missing action ends its column; do not insert empty overlay clauses.
fn align_actions(heads: &mut [String], limit: usize) {
    let mut start = 0;
    loop {
        let mut positions = heads
            .iter()
            .filter_map(|s| s.get(start..)?.find('|').map(|i| start + i));
        let Some(first) = positions.next() else {
            return;
        };
        let Some(rest) = positions.max() else { return };
        let target = first.max(rest) + 1;
        if target > limit {
            return;
        }
        for head in &mut *heads {
            if let Some(i) = head.get(start..).and_then(|tail| tail.find('|')) {
                head.insert_str(start + i, &" ".repeat(target - start - i));
            }
        }
        start = target + 1;
    }
}

pub fn collect_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    if analysis.model().document_class() != Some("beamer") || analysis.has_translation_risk() {
        return Ok(RuleEdits::default());
    }
    let mut plan = RuleEdits::default();
    let calls = PackageCalls {
        source,
        config,
        analysis: &analysis,
        protected: &parsed.protected,
    };
    beamer_records::collect(&calls, parsed.controls(&analysis), &mut plan);
    let mut rows: Vec<Row<'_>> = Vec::new();
    let mut offset = 0;
    for physical in source.split_inclusive('\n') {
        let start = offset;
        offset += physical.len();
        let line = physical.trim_end_matches(['\r', '\n']);
        let text = line.trim_start_matches([' ', '\t']);
        if let Some(last) = rows.last_mut()
            && last.kind == Kind::Item
            && !text.is_empty()
            && !text.starts_with(['\\', '%', '{', '}', '$', '&'])
            && !syntax::overlaps(&(start..offset), calls.protected)
        {
            last.continuations
                .push(start..start + line.len() - text.len());
            plan.reads.push(start..offset);
            continue;
        }
        let next = parse_row(&calls, line, start);
        if !rows.last().zip(next.as_ref()).is_some_and(|(last, next)| {
            last.kind == next.kind
                && last.indent == next.indent
                && config.config.beamer.alignment_for(&last.command[1..])
                    == config.config.beamer.alignment_for(&next.command[1..])
        }) {
            align(source, config, &rows, &mut plan);
            rows.clear();
        }
        if let Some(row) = next {
            plan.reads.push(start.saturating_sub(1)..offset);
            rows.push(row);
        }
    }
    align(source, config, &rows, &mut plan);
    Ok(plan)
}
