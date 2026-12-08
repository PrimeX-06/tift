//! Plan formula line breaks between operand groups.
use super::{Atom, BreakLayout, BreakPieces, DelimiterRole, MathBreakKind, MathClass};
use unicode_width::UnicodeWidthStr;

const MAX_DP_ATOMS: usize = 8192;
const MAX_DP_EDGES: usize = 131_072;

#[derive(Default)]
pub(super) struct Scratch {
    levels: Vec<usize>,
    candidates: Vec<bool>,
    ranges: Vec<std::ops::Range<usize>>,
    scores: Vec<(usize, u64)>,
    next: Vec<usize>,
}

struct Piece<'a> {
    text: std::borrow::Cow<'a, str>,
    width: usize,
    gap: &'a str,
    gap_width: usize,
    break_cost: usize,
}

// Keep authored bytes within each group, including line endings around opaque atoms.
fn conservative(
    source: &str,
    atoms: &[Atom],
    outer: &[bool],
    layout: &BreakLayout<'_>,
) -> Option<String> {
    let first = atoms.first()?;
    let mut output = format!("{}{}", layout.prefix, layout.unit);
    let mut column = layout.unit_width;
    let mut previous_end = first.range.start;
    let mut group = 0;
    for end in 1..=atoms.len() {
        if end < atoms.len() {
            let atom = &atoms[end];
            let operator = outer[end] || (atom.class == MathClass::Bin && !atom.unary);
            if !operator
                || end + 1 == atoms.len()
                || atoms[end - 1].barrier
                || atom.barrier
                || !super::can_break_after(source, &atoms[end - 1])
            {
                continue;
            }
        }
        let start = atoms[group].range.start;
        let gap = &source[previous_end..start];
        let text = &source[start..atoms[end - 1].range.end];
        let limit = if end == atoms.len() {
            layout.final_width
        } else {
            layout.line_width
        };
        let first_line = text.split(['\r', '\n']).next().unwrap_or_default();
        if group > 0
            && !gap.contains(['\r', '\n'])
            && column + gap.width() + first_line.width() > limit
        {
            output.push_str(layout.ending);
            output.push_str(layout.prefix);
            output.push_str(layout.unit);
            column = layout.unit_width;
        } else {
            output.push_str(gap);
            column = gap
                .rsplit_once('\n')
                .map_or_else(|| column + gap.width(), |(_, tail)| tail.width());
        }
        output.push_str(text);
        column = text
            .rsplit_once('\n')
            .map_or_else(|| column + text.width(), |(_, tail)| tail.width());
        previous_end = atoms[end - 1].range.end;
        group = end;
    }
    Some(output)
}

pub(super) fn layout(
    source: &str,
    atoms: &[Atom],
    outer: &[bool],
    layout: &BreakLayout<'_>,
    scratch: &mut Scratch,
) -> Option<String> {
    if atoms.len() > MAX_DP_ATOMS || atoms.iter().any(|atom| atom.barrier) {
        return conservative(source, atoms, outer, layout);
    }
    let Scratch {
        levels,
        candidates,
        ranges,
        scores,
        next,
    } = scratch;
    let mut planned = || {
        break_candidates(source, atoms, outer, levels, candidates)?;
        let plan = BreakPieces::plan(source, atoms, candidates, layout, ranges)?;
        let pieces = measure_pieces(&plan, levels)?;
        Some(render_lines(&plan, &pieces, scores, next))
    };
    planned().or_else(|| conservative(source, atoms, outer, layout))
}

fn break_candidates(
    source: &str,
    atoms: &[Atom],
    outer: &[bool],
    levels: &mut Vec<usize>,
    candidates: &mut Vec<bool>,
) -> Option<()> {
    let mut depth = 0_usize;
    levels.clear();
    candidates.clear();
    levels.reserve(atoms.len());
    candidates.reserve(atoms.len());
    let mut conditional = None;
    for (i, atom) in atoms.iter().enumerate() {
        let text = &source[atom.range.clone()];
        let binary = atom.class == MathClass::Bin && !atom.unary;
        let slash = text == "/"
            && i > 0
            && i + 1 < atoms.len()
            && atoms[i - 1].delimiter != Some(DelimiterRole::Open)
            && matches!(
                atoms[i - 1].class,
                MathClass::Ord | MathClass::Inner | MathClass::Close
            );
        let relation = atom.class == MathClass::Rel && conditional.is_none() && text != "\\mid";
        let eligible = outer[i]
            || slash
            || (binary && (depth > 0 || text == "\\cdot"))
            || (depth > 0 && relation);
        candidates.push(eligible && i + 1 < atoms.len());
        levels.push(depth);
        if text == "\\mid" && conditional.is_none() {
            conditional = Some(depth);
        }
        match atom.delimiter {
            Some(DelimiterRole::Open) => depth += 1,
            Some(DelimiterRole::Close) => {
                depth = depth.checked_sub(1)?;
                if conditional.is_some_and(|d| d > depth) {
                    conditional = None;
                }
            }
            None => (),
        }
    }
    (depth == 0).then_some(())
}

fn measure_pieces<'a>(plan: &'a BreakPieces<'_>, levels: &[usize]) -> Option<Vec<Piece<'a>>> {
    let (source, atoms, layout) = (plan.source, plan.atoms, plan.layout);
    let mut pieces: Vec<Piece> = Vec::with_capacity(plan.pieces.len());
    let rank_weight = if layout.priority.is_empty() {
        160
    } else {
        8192
    };
    for (i, r) in plan.pieces.iter().enumerate() {
        let at = atoms.partition_point(|a| a.range.start < r.start);
        let text = super::flat_piece(source, atoms, r)?;
        let width = UnicodeWidthStr::width(text.as_ref());
        let kind = super::break_kind(source, &atoms[at]);
        let rank = layout
            .priority
            .iter()
            .position(|&k| k == kind)
            .unwrap_or_else(|| {
                layout.priority.len()
                    + match kind {
                        MathBreakKind::Relation => 0,
                        MathBreakKind::Additive => 1,
                        MathBreakKind::Multiplicative => 2,
                        MathBreakKind::Binary => 3,
                    }
            });
        let gap = if i == 0 {
            ""
        } else if &source[atoms[at].range.clone()] == "/" {
            let authored = &source[plan.pieces[i - 1].end..r.start];
            if authored.contains(['\r', '\n']) {
                ""
            } else {
                authored
            }
        } else {
            plan.gap_before(i)
        };
        // A short operand adjacent to a break is a poor place to divide a formula.
        let lhs = pieces.last().map_or(width, |piece| piece.width);
        let rhs = width.saturating_sub(UnicodeWidthStr::width(&source[atoms[at].range.clone()]));
        let short = 4usize.saturating_sub(lhs.min(rhs));
        pieces.push(Piece {
            text,
            width,
            gap,
            gap_width: gap.width(),
            break_cost: 900 * levels[at] + rank_weight * rank + 20 * short,
        });
    }
    Some(pieces)
}

fn optimal_breaks(
    plan: &BreakPieces<'_>,
    pieces: &[Piece<'_>],
    scores: &mut Vec<(usize, u64)>,
    next: &mut Vec<usize>,
) -> Option<()> {
    let n = pieces.len();
    let layout = plan.layout;
    scores.clear();
    scores.resize(n + 1, (usize::MAX, 0));
    scores[n] = (0, 0);
    next.resize(n, 0);
    let mut edges = 0;
    for i in (0..n).rev() {
        let mut used = line_indent(plan, pieces, i, plan.rhs_indent);
        for j in i..n {
            edges += 1;
            if edges > MAX_DP_EDGES {
                return None;
            }
            if j > i {
                used += pieces[j].gap_width;
            }
            used += pieces[j].width;
            let limit = if j + 1 == n {
                layout.final_width
            } else {
                layout.line_width
            };
            if used > limit {
                break;
            }
            if scores[j + 1].0 == usize::MAX {
                continue;
            }
            let slack = if j + 1 == n {
                (limit / 3).saturating_sub(used)
            } else {
                limit - used
            };
            let normalized = slack * 64 / limit.max(1);
            let cost = scores[j + 1].1
                + (normalized * normalized) as u64
                + pieces.get(j + 1).map_or(0, |piece| piece.break_cost as u64);
            let score = (scores[j + 1].0 + 1, cost);
            if score <= scores[i] {
                scores[i] = score;
                next[i] = j + 1;
            }
        }
    }
    (scores[0].0 != usize::MAX).then_some(())
}

fn line_indent(plan: &BreakPieces<'_>, pieces: &[Piece<'_>], i: usize, rhs: usize) -> usize {
    if i == 0 {
        plan.layout.unit_width
    } else {
        plan.indent_at(i, pieces[i].width, rhs)
    }
}

fn render_lines(
    plan: &BreakPieces<'_>,
    pieces: &[Piece<'_>],
    scores: &mut Vec<(usize, u64)>,
    next: &mut Vec<usize>,
) -> String {
    let n = pieces.len();
    let layout = plan.layout;
    let mut output = String::new();
    let mut start = 0;
    let mut actual_rhs = plan.rhs_indent;
    let optimal = optimal_breaks(plan, pieces, scores, next).is_some();
    while start < n {
        if start > 0 {
            output.push_str(layout.ending);
        }
        output.push_str(layout.prefix);
        output.push_str(layout.unit);
        let mut column = line_indent(plan, pieces, start, actual_rhs);
        output.extend(std::iter::repeat_n(
            ' ',
            column.saturating_sub(layout.unit_width),
        ));
        // After discovering the actual RHS column, fit each remaining line once.
        let end = if optimal && actual_rhs == plan.rhs_indent {
            next[start]
        } else {
            let mut end = start + 1;
            let mut used = column + pieces[start].width;
            while end < n {
                used += pieces[end].gap_width + pieces[end].width;
                let limit = if end + 1 == n {
                    layout.final_width
                } else {
                    layout.line_width
                };
                if used > limit {
                    break;
                }
                end += 1;
            }
            end
        };
        for (j, piece) in pieces.iter().enumerate().take(end).skip(start) {
            if j > start {
                output.push_str(piece.gap);
                column += piece.gap_width;
            }
            plan.update_rhs(j, column, &piece.text, &mut actual_rhs);
            column += piece.width;
            output.push_str(&piece.text);
        }
        start = end;
    }
    output
}
