//! Plan a formula as a sequence of operand groups with operator-leading continuations.
use super::{
    Atom, BreakLayout, BreakPieces, DelimiterRole, MathBreakKind, MathClass, break_kind, flat_piece,
};
use unicode_width::UnicodeWidthStr;

pub(super) fn layout(
    source: &str,
    atoms: &[Atom],
    outer: &[bool],
    layout: &BreakLayout<'_>,
) -> Option<String> {
    if atoms.len() > 8192 || atoms.iter().any(|atom| atom.barrier) {
        return None;
    }
    let mut depth = 0_usize;
    let mut levels = Vec::with_capacity(atoms.len());
    let mut candidates = Vec::with_capacity(atoms.len());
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
    if depth != 0 {
        return None;
    }
    let plan = BreakPieces::plan(source, atoms, &candidates, layout)?;
    let mut pieces = Vec::with_capacity(plan.pieces.len());
    let mut costs = Vec::with_capacity(plan.pieces.len());
    let mut gaps = Vec::with_capacity(plan.pieces.len());
    let default_order = [
        MathBreakKind::Relation,
        MathBreakKind::Additive,
        MathBreakKind::Multiplicative,
        MathBreakKind::Binary,
    ];
    let rank_weight = if layout.priority.is_empty() {
        160
    } else {
        8192
    };
    let mut widths = Vec::with_capacity(plan.pieces.len());
    for (i, r) in plan.pieces.iter().enumerate() {
        let at = atoms.partition_point(|a| a.range.start < r.start);
        let text = flat_piece(source, atoms, r)?;
        let width = UnicodeWidthStr::width(text.as_str());
        let kind = break_kind(source, &atoms[at]);
        let rank = layout
            .priority
            .iter()
            .position(|&k| k == kind)
            .unwrap_or_else(|| {
                layout.priority.len() + default_order.iter().position(|&k| k == kind).unwrap()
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
        gaps.push((gap, UnicodeWidthStr::width(gap)));
        // A short operand adjacent to a break is a poor place to divide a formula.
        let lhs = widths.last().copied().unwrap_or(width);
        let rhs = width.saturating_sub(UnicodeWidthStr::width(&source[atoms[at].range.clone()]));
        let short = 4usize.saturating_sub(lhs.min(rhs));
        costs.push(900 * levels[at] + rank_weight * rank + 20 * short);
        widths.push(width);
        pieces.push(text);
    }
    let n = pieces.len();
    let mut scores = vec![(usize::MAX, 0usize); n + 1];
    scores[n] = (0, 0);
    let mut next = vec![0; n];
    let mut edges = 0;
    let indent = |i| {
        if i == 0 {
            layout.unit_width
        } else {
            plan.indent_at(i, widths[i], plan.rhs_indent)
        }
    };
    for i in (0..n).rev() {
        let mut used = indent(i);
        for j in i..n {
            edges += 1;
            if edges > 131072 {
                return None;
            }
            if j > i {
                used += gaps[j].1;
            }
            used += widths[j];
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
            let cost =
                scores[j + 1].1 + normalized * normalized + costs.get(j + 1).copied().unwrap_or(0);
            let score = (scores[j + 1].0 + 1, cost);
            if score <= scores[i] {
                scores[i] = score;
                next[i] = j + 1;
            }
        }
    }
    if scores[0].0 == usize::MAX {
        return None;
    }
    let mut output = String::new();
    let mut start = 0;
    let mut actual_rhs = plan.rhs_indent;
    while start < n {
        if start > 0 {
            // A break on the left of the first relation can move its RHS anchor.
            // Replan with the streaming alignment path if that changes indentation.
            if plan.indent_at(start, widths[start], actual_rhs) != indent(start) {
                return None;
            }
            output.push_str(layout.ending);
        }
        output.push_str(layout.prefix);
        output.push_str(layout.unit);
        output.push_str(&" ".repeat(indent(start).saturating_sub(layout.unit_width)));
        let mut column = indent(start);
        for j in start..next[start] {
            if j > start {
                output.push_str(gaps[j].0);
                column += gaps[j].1;
            }
            plan.update_rhs(j, column, &pieces[j], &mut actual_rhs);
            column += widths[j];
            output.push_str(&pieces[j]);
        }
        start = next[start];
    }
    Some(output)
}
