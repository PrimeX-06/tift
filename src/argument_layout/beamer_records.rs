//! Align standalone Beamer records without rewriting argument bodies.

use super::command_rules::{PackageCalls, operand_protection, package_rules};
use crate::edit_plan::{EditOrigin, RuleEdits};
use crate::parse_context::Control;
use crate::{CompiledConfig, syntax, wrap};
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Branches,
    Zoom,
    Animation,
    Replay,
    Navigation,
}

package_rules! {
    record, has_record, Kind;
    "alt" => ("beamer", "r<>mm", Kind::Branches),
    "temporal" => ("beamer", "r<>mmm", Kind::Branches),
    "framezoom" => ("beamer", "d<>d<>od()d()", Kind::Zoom),
    "animatevalue" => ("beamer", "d<>mmm", Kind::Animation),
    "againframe" => ("beamer", "d<>oom", Kind::Replay),
    "hyperlink" => ("beamer", "d<>mm", Kind::Navigation),
    "hypertarget" => ("beamer", "d<>mm", Kind::Navigation),
}

struct Gap {
    span: Range<usize>,
    // Align the next argument's start, or a literal coordinate's end.
    anchor: usize,
    minimum: usize,
}

struct Row {
    line: Range<usize>,
    indent: Range<usize>,
    kind: Kind,
    slots: Vec<usize>,
    gaps: Vec<Gap>,
}

pub(super) fn active(source: &str) -> bool {
    has_record(source) || source.contains(r"\trans") || source.contains(r"\note")
}

pub(super) fn is_transition(name: &str) -> bool {
    matches!(
        name,
        "transblindshorizontal"
            | "transblindsvertical"
            | "transboxin"
            | "transboxout"
            | "transcover"
            | "transdissolve"
            | "transduration"
            | "transfade"
            | "transfly"
            | "transglitter"
            | "transpush"
            | "transreplace"
            | "transsplithorizontalin"
            | "transsplithorizontalout"
            | "transsplitverticalin"
            | "transsplitverticalout"
            | "transuncover"
            | "transwipe"
    )
}

pub(super) fn collect<'a>(
    calls: &PackageCalls<'_, '_>,
    controls: impl Iterator<Item = Control<'a>>,
    plan: &mut RuleEdits,
) {
    let source = calls.source;
    let config = calls.config;
    let mut group: Vec<Row> = Vec::new();
    for control in controls {
        let Some(rule) = record(control.name) else {
            continue;
        };
        let at = control.token.span.start;
        if config.config.beamer.alignment_for(rule.command)
            == crate::alignment::BeamerLayout::Preserve
            || control.depth != 0
            || config.config.arguments.rules.contains_key(rule.command)
            || config.config.breaks.rules.contains_key(rule.command)
            || !calls.standalone(at, rule.command, rule.package)
        {
            continue;
        }
        let start = syntax::line_start(source, at);
        let end = syntax::line_end(source, at);
        plan.reads.push(start.saturating_sub(1)..end);
        let finish = start + source[start..end].trim_end_matches(['\r', '\n']).len();
        let Some(row) = parse_row(calls, start..at, control.end..finish, rule) else {
            continue;
        };
        if group.last().is_some_and(|prev| {
            prev.kind != row.kind
                || prev.slots != row.slots
                || source[prev.indent.clone()] != source[row.indent.clone()]
                || !matches!(&source[prev.line.end..start], "\n" | "\r\n")
        }) {
            align(source, &group, config, plan);
            group.clear();
        }
        group.push(row);
    }
    align(source, &group, config, plan);
}

fn parse_row(
    calls: &PackageCalls<'_, '_>,
    indent: Range<usize>,
    body: Range<usize>,
    rule: &super::command_rules::PackageRule<Kind>,
) -> Option<Row> {
    let source = calls.source;
    let grammar = syntax::xparse::Signature::parse(rule.signature)?;
    let args = grammar.slot_ranges(source, body.clone())?;
    let end = args.last()?.range.end;
    let tail = source[end..body.end].trim_start_matches([' ', '\t']);
    if !(tail.is_empty() || tail.starts_with('%')) || source[body.start..end].contains(['%', '#']) {
        return None;
    }
    let groups: Vec<_> = args.iter().map(|arg| arg.range.clone()).collect();
    if !operand_protection(calls.protected, &groups, indent.end..end) {
        return None;
    }
    let slots: Vec<_> = args.iter().map(|arg| arg.slot).collect();
    let mut gaps = Vec::new();
    let mut prev = body.start;
    for arg in &args {
        let gap = prev..arg.range.start;
        if arg.range == arg.body
            || !source[gap.clone()]
                .bytes()
                .all(|b| matches!(b, b' ' | b'\t'))
        {
            return None;
        }
        if rule.kind != Kind::Zoom && prev != body.start {
            gaps.push(Gap {
                span: gap,
                anchor: arg.range.start,
                minimum: 1,
            });
        }
        prev = arg.range.end;
    }
    match rule.kind {
        Kind::Branches => {
            if source[args.first()?.body.clone()].trim_ascii().is_empty() {
                return None;
            }
        }
        Kind::Zoom => {
            if !matches!(slots.as_slice(), [0, 1, 3, 4] | [0, 1, 2, 3, 4])
                || args
                    .windows(2)
                    .any(|pair| pair[0].range.end != pair[1].range.start)
                || syntax::is_protected(args[args.len() - 2].range.start, calls.protected)
                || syntax::is_protected(args.last()?.range.start, calls.protected)
            {
                return None;
            }
            for arg in &args[args.len() - 2..] {
                let comma = arg.body.start + source[arg.body.clone()].find(',')?;
                for part in [arg.body.start..comma, comma + 1..arg.body.end] {
                    let value = source[part.clone()].trim_start_matches([' ', '\t']);
                    if value.contains(['\\', '{', '}', '\t'])
                        || !crate::packages::tikz_diagrams::literal_dimension(value)
                    {
                        return None;
                    }
                    let span = part.start..part.end - value.len();
                    gaps.push(Gap {
                        span,
                        anchor: part.end,
                        minimum: usize::from(arg.slot == 4 || part.start > comma),
                    });
                }
            }
        }
        Kind::Animation => {
            let bounds = source[args.first()?.body.clone()].split_once('-')?;
            if slots.first() != Some(&0)
                || <[_; 2]>::from(bounds)
                    .iter()
                    .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
            {
                return None;
            }
        }
        Kind::Replay => {
            if slots.contains(&2) && !source[args[args.len() - 3].body.clone()].starts_with('<') {
                return None;
            }
        }
        Kind::Navigation => {
            // The generic mm rule already owns plain links when enabled.
            if slots.first() != Some(&0) && calls.config.config.consecutive() {
                return None;
            }
        }
    }
    (!gaps.is_empty()).then_some(Row {
        line: indent.start..body.end,
        indent,
        kind: rule.kind,
        slots,
        gaps,
    })
}

fn align(source: &str, rows: &[Row], config: &CompiledConfig, plan: &mut RuleEdits) {
    let Some(first) = rows.first() else { return };
    if rows.len() < 2 && first.kind != Kind::Zoom {
        return;
    }
    let tab = config.config.indent.width.max(1);
    let limit = config.config.layout.columns;
    let mut column = 0;
    let mut starts: Vec<_> = rows.iter().map(|row| row.line.start).collect();
    let mut edits = Vec::new();
    for i in 0..first.gaps.len() {
        // XeTeX embeds both size arguments verbatim in a PDF special.
        // Only expand existing space tokens in the second coordinate pair.
        if first.kind == Kind::Zoom && i >= 2 && rows.iter().any(|row| row.gaps[i].span.is_empty())
        {
            continue;
        }
        let mut target = 0;
        let mut widths = Vec::new();
        for (row, start) in rows.iter().zip(&mut starts) {
            let gap = &row.gaps[i];
            let width = wrap::display_width(&source[*start..gap.span.start], column, tab)
                + (gap.anchor - gap.span.end);
            *start = gap.anchor;
            target = target.max(width + gap.minimum);
            widths.push(width);
        }
        column += target;
        for (row, width) in rows.iter().zip(widths) {
            let span = &row.gaps[i].span;
            let spaces = target - width;
            if span.len() != spaces || source[span.clone()].contains('\t') {
                edits.push((span.clone(), spaces));
            }
        }
    }
    if rows.iter().zip(starts).any(|(row, start)| {
        column + wrap::display_width(&source[start..row.line.end], column, tab) > limit
    }) {
        return;
    }
    for (span, spaces) in edits {
        plan.edits
            .replace_from(EditOrigin::ConsecutiveArguments, span, " ".repeat(spaces));
    }
}
