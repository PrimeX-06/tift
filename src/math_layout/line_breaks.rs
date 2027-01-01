//! Plan formula line breaks between operand groups.
use super::{Atom, BreakLayout, DelimiterRole, MathBreakKind, MathClass};
use std::borrow::Cow;
use std::collections::BTreeMap;
use unicode_width::UnicodeWidthStr;

const MAX_DP_ATOMS: usize = 8192;
const MAX_DP_EDGES: usize = 131_072;
const MU_SCALE: i32 = 65_536;
const BREAK_SKIP: i64 = 9 * MU_SCALE as i64;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MathSkip {
    None,
    Unknown,
    Width(i32),
}

impl MathSkip {
    pub(super) fn wide(self) -> bool {
        matches!(self, Self::Width(width) if i64::from(width) >= BREAK_SKIP)
    }

    pub(super) fn command(name: &str, argument: &str) -> Self {
        let mu = match name {
            "hspace" | "mspace" => {
                return literal_skip(name, argument).map_or(Self::Unknown, Self::Width);
            }
            _ if !argument.is_empty() => return Self::None,
            "," | "thinspace" => 3,
            ":" | ">" | "medspace" => 4,
            ";" | "thickspace" => 5,
            "!" | "negthinspace" => -3,
            "negmedspace" => -4,
            "negthickspace" => -5,
            "enspace" | "enskip" => 9,
            "quad" => 18,
            "qquad" => 36,
            _ => return Self::None,
        };
        Self::Width(mu * MU_SCALE)
    }
}

fn literal_skip(name: &str, argument: &str) -> Option<i32> {
    const NOMINAL_PT_PER_EM: f64 = 10.0;
    let length = argument.trim().strip_prefix('{')?.strip_suffix('}')?.trim();
    let (number, unit) = length.split_at_checked(length.len().checked_sub(2)?)?;
    let number = number.trim_end();
    if !number
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'+' | b'-'))
    {
        return None;
    }
    let amount = number.parse::<f64>().ok()?;
    let mu = match (name, unit) {
        ("mspace", "mu") => amount,
        ("mspace", _) => return None,
        (_, "em") => amount * 18.0,
        _ => {
            let points = match unit {
                "pt" => 1.0,
                "pc" => 12.0,
                "in" => 72.27,
                "bp" => 72.27 / 72.0,
                "cm" => 72.27 / 2.54,
                "mm" => 72.27 / 25.4,
                "dd" => 1238.0 / 1157.0,
                "cc" => 12.0 * 1238.0 / 1157.0,
                "sp" => 1.0 / 65_536.0,
                _ => return None,
            };
            amount * points * 18.0 / NOMINAL_PT_PER_EM
        }
    };
    let scaled = (mu * f64::from(MU_SCALE)).round();
    if scaled.abs() > f64::from(i32::MAX) {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "The value is rounded and range-checked above."
    )]
    let fixed = scaled as i32;
    Some(fixed)
}

#[derive(Default)]
pub(super) struct Scratch {
    boundaries: Vec<(usize, (usize, usize))>,
    stack: Vec<usize>,
}

struct Piece<'a> {
    text: Cow<'a, str>,
    gap: &'a str,
    // Columns in the flattened formula, excluding the gap before this piece.
    start: usize,
    end: usize,
    tier: (usize, usize),
    rhs_offset: Option<usize>,
    // Exclusive end of the minimum complete line, or zero for a protected boundary.
    min_end: usize,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Anchors {
    relation: Option<usize>,
    rhs: usize,
}

// Compare the least desirable cuts first. A shorter layout cannot buy a split
// inside a complete product or group by saving a higher-priority line break.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Score {
    nested: usize,
    breaks: [usize; 5],
    detached: usize,
    raggedness: u64,
}

#[derive(Clone, Copy, Default)]
struct Line {
    start: usize,
    end: usize,
    indent: usize,
}

#[derive(Clone, Copy, Default)]
struct Path {
    score: Score,
    previous: Anchors,
    line: Line,
}

// Keep authored bytes within each group, including line endings around opaque atoms.
pub(super) fn conservative(
    source: &str,
    atoms: &[Atom],
    outer: &[bool],
    layout: &BreakLayout<'_>,
    join: bool,
) -> Option<String> {
    let first = atoms.first()?;
    let mut output = format!("{}{}", layout.prefix, layout.unit);
    let mut continuation = "";
    let mut column = layout.unit_width;
    let mut previous_end = first.range.start;
    let mut group = 0;
    for end in 1..=atoms.len() {
        if end < atoms.len() {
            let atom = &atoms[end];
            let operator = outer[end] || atom.class == MathClass::Bin && !atom.unary;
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
        let joined = (join && text.contains('\n'))
            .then(|| crate::math_join::flatten(text, !layout.spacing))
            .flatten()
            .filter(|value| value.width() + layout.unit_width <= limit);
        let text = joined.as_deref().unwrap_or(text);
        let first_line = text.split(['\r', '\n']).next().unwrap_or_default();
        if group > 0
            && !gap.contains(['\r', '\n'])
            && column + gap.width() + first_line.width() > limit
        {
            output.push_str(layout.ending);
            output.push_str(layout.prefix);
            output.push_str(layout.unit);
            output.push_str(continuation);
            column = layout.unit_width + continuation.width();
        } else {
            output.push_str(gap);
            column = gap
                .rsplit_once('\n')
                .map_or_else(|| column + gap.width(), |(_, tail)| tail.width());
        }
        output.push_str(text);
        for atom in &atoms[group..end] {
            let outer_gap = &source[previous_end..atom.range.start];
            if let Some((_, indent)) = outer_gap.rsplit_once('\n') {
                continuation = indent
                    .strip_prefix(layout.prefix)
                    .and_then(|suffix| suffix.strip_prefix(layout.unit))
                    .unwrap_or_default();
            }
            previous_end = atom.range.end;
        }
        column = text
            .rsplit_once('\n')
            .map_or_else(|| column + text.width(), |(_, tail)| tail.width());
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
    let Some(mut pieces) = measure(source, atoms, outer, layout, &mut scratch.boundaries) else {
        return conservative(source, atoms, outer, layout, true);
    };
    select_boundaries(&mut pieces, layout, &mut scratch.stack);
    let lines = if atoms.len() <= MAX_DP_ATOMS {
        optimal_breaks(&pieces, layout)
    } else {
        None
    }
    .unwrap_or_else(|| greedy_breaks(&pieces, layout));
    let mut output = String::new();
    for line in lines {
        if line.start > 0 {
            output.push_str(layout.ending);
        }
        output.push_str(layout.prefix);
        output.push_str(layout.unit);
        output.extend(std::iter::repeat_n(' ', line.indent - layout.unit_width));
        output.push_str(&pieces[line.start].text);
        for piece in &pieces[line.start + 1..line.end] {
            output.push_str(piece.gap);
            output.push_str(&piece.text);
        }
    }
    Some(output)
}

fn rank(kind: MathBreakKind, priority: &[MathBreakKind]) -> usize {
    let defaults = [
        MathBreakKind::Relation,
        MathBreakKind::Additive,
        MathBreakKind::Multiplicative,
        MathBreakKind::Binary,
    ];
    priority
        .iter()
        .chain(defaults.iter().filter(|k| !priority.contains(k)))
        .position(|&k| k == kind)
        .expect("all operator classes have a rank")
}

fn find_boundaries(
    source: &str,
    atoms: &[Atom],
    outer: &[bool],
    layout: &BreakLayout<'_>,
    boundaries: &mut Vec<(usize, (usize, usize))>,
) -> Option<()> {
    atoms.first()?;
    boundaries.clear();
    boundaries.push((0, (0, 0)));
    let mut depth = 0usize;
    let mut conditional = None;
    let mut clause = 0;
    let mut run = None;
    for (i, atom) in atoms.iter().enumerate() {
        if atom.barrier {
            return None;
        }
        let text = &source[atom.range.clone()];
        if depth == 0 && atom.spacing != MathSkip::None {
            let (_, width) = run.get_or_insert((i, Some(0i64)));
            *width = match (*width, atom.spacing) {
                (Some(total), MathSkip::Width(skip)) => total.checked_add(i64::from(skip)),
                _ => None,
            };
            continue;
        }
        let separated = run
            .take()
            .filter(|&(start, width)| start > clause && width.is_some_and(|mu| mu >= BREAK_SKIP));
        if let Some((start, _)) = separated {
            let preceding = &source[atoms[clause].range.start..atoms[i - 1].range.end];
            let before = preceding.width() + layout.unit_width > layout.line_width
                && super::can_break_after(source, &atoms[start - 1]);
            clause = if before { start } else { i };
            boundaries.push((clause, (0, 0)));
            conditional = None;
        }
        if separated.is_none()
            && i > 0
            && i + 1 < atoms.len()
            && super::can_break_after(source, &atoms[i - 1])
        {
            let left = &atoms[i - 1];
            let slash = text == "/"
                && left.delimiter != Some(DelimiterRole::Open)
                && matches!(
                    left.class,
                    MathClass::Ord | MathClass::Inner | MathClass::Close
                );
            let binary = atom.class == MathClass::Bin && !atom.unary;
            let relation = atom.class == MathClass::Rel
                && conditional.is_none()
                && text != "\\mid"
                && !super::compound_operator(source, left, atom);
            if outer[i]
                || slash
                || binary && (depth > 0 || text == "\\cdot")
                || depth > 0 && relation
            {
                // longmath explicitly marks this operator as a continuation point.
                let marked = slash && &source[left.range.clone()] == "\\mmbin";
                let rank = 1 + rank(super::break_kind(source, atom), layout.priority);
                boundaries.push((i, (if marked { 0 } else { depth }, rank)));
            }
        }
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
    boundaries.push((atoms.len(), (0, 0)));
    Some(())
}

fn measure<'a>(
    source: &'a str,
    atoms: &[Atom],
    outer: &[bool],
    layout: &BreakLayout<'_>,
    boundaries: &mut Vec<(usize, (usize, usize))>,
) -> Option<Vec<Piece<'a>>> {
    find_boundaries(source, atoms, outer, layout, boundaries)?;
    let mut pieces = Vec::with_capacity(boundaries.len() - 1);
    let mut column = 0;
    for pair in boundaries.windows(2) {
        let (i, tier) = pair[0];
        let atom = &atoms[i];
        let range = atom.range.start..atoms[pair[1].0 - 1].range.end;
        let text = super::flat_piece(source, atoms, &range, layout)?;
        let gap = if i == 0 {
            ""
        } else {
            let authored = &source[atoms[i - 1].range.end..range.start];
            if layout.spacing && tier.1 != 0 && &source[atom.range.clone()] != "/" {
                " "
            } else if authored.contains(['\r', '\n']) {
                if super::compact_continuation(&text) {
                    ""
                } else {
                    " "
                }
            } else {
                authored
            }
        };
        let start = column + gap.width();
        column = start + UnicodeWidthStr::width(text.as_ref());
        let kind = super::break_kind(source, atom);
        let rhs_offset = (outer[i] && kind == MathBreakKind::Relation).then(|| {
            let rest = text[atom.range.len()..].trim_start();
            UnicodeWidthStr::width(&text[..text.len() - rest.len()])
        });
        pieces.push(Piece {
            text,
            gap,
            start,
            end: column,
            tier,
            rhs_offset,
            min_end: 0,
        });
    }
    Some(pieces)
}

const fn limit(layout: &BreakLayout<'_>, end: usize, count: usize) -> usize {
    if end == count {
        layout.final_width
    } else {
        layout.line_width
    }
}

// A boundary may open only if its enclosing term cannot fit at base indent.
// Nearest strictly stronger boundaries delimit that term. Equal tiers share
// the same enclosing term, even in a long chain of nested additions.
fn select_boundaries(pieces: &mut [Piece<'_>], layout: &BreakLayout<'_>, stack: &mut Vec<usize>) {
    let n = pieces.len();
    // Keep a short assignment head with its first operand when they fit.
    if layout.priority.is_empty()
        && n > 2
        && pieces[0].rhs_offset.is_none()
        && pieces[1].rhs_offset.is_some()
        && pieces[0].end <= (layout.line_width.saturating_sub(layout.unit_width) / 4)
        && let Some(next) = (2..n).find(|&i| pieces[i].tier.0 == 0)
        && pieces[next].tier.1 != 0
        && pieces[next].rhs_offset.is_none()
        && pieces[next - 1].end + layout.unit_width <= layout.line_width
    {
        // Let the planner choose a detached relation when the resulting
        // smaller RHS indent saves repeated breaks in a long sum.
        pieces[1].tier.1 = pieces[next].tier.1;
    }
    stack.clear();
    for i in 1..n {
        while stack
            .last()
            .is_some_and(|&j| pieces[j].tier >= pieces[i].tier)
        {
            stack.pop();
        }
        pieces[i].min_end = stack.last().copied().unwrap_or(0);
        stack.push(i);
    }
    stack.clear();
    let mut next = n;
    for i in (1..n).rev() {
        while stack
            .last()
            .is_some_and(|&j| pieces[j].tier >= pieces[i].tier)
        {
            stack.pop();
        }
        let left = pieces[i].min_end;
        let right = stack.last().copied().unwrap_or(n);
        let width = pieces[right - 1].end - pieces[left].start;
        if width + layout.unit_width > limit(layout, right, n) {
            pieces[i].min_end = next;
            next = i;
        } else {
            pieces[i].min_end = 0;
        }
        stack.push(i);
    }
    pieces[0].min_end = next;
}

// Carry the actual printed columns into the next line. Only top-level
// relations establish alignment, including those inside a protected term.
fn lines_from<'a>(
    pieces: &'a [Piece<'_>],
    layout: &'a BreakLayout<'_>,
    start: usize,
    mut anchors: Anchors,
) -> impl Iterator<Item = (Line, Anchors, usize)> + 'a {
    let first = &pieces[start];
    let preferred = if first.tier.1 == 0 {
        layout.unit_width
    } else if first.rhs_offset.is_some() {
        anchors.relation.unwrap_or(layout.unit_width)
    } else {
        anchors.rhs
    };
    let minimum = pieces[first.min_end - 1].end - first.start;
    let budget = (layout.line_width.saturating_sub(layout.unit_width) / 3).clamp(12, 24);
    let deep = preferred.saturating_sub(layout.unit_width) > budget;
    let indent = if !deep && preferred + minimum <= limit(layout, first.min_end, pieces.len()) {
        preferred
    } else {
        layout.unit_width
    };
    if deep && first.rhs_offset.is_some() {
        anchors.relation = Some(indent);
    }
    let mut at = start;
    std::iter::from_fn(move || {
        let end = pieces.get(at)?.min_end;
        let used = indent + (pieces[end - 1].end - first.start);
        let width = limit(layout, end, pieces.len());
        if used > width && at > start {
            return None;
        }
        for piece in &pieces[at..end] {
            if piece.tier.1 == 0 {
                anchors.relation = None;
                anchors.rhs = layout.unit_width;
            }
            if let Some(offset) = piece.rhs_offset {
                let column = indent + (piece.start - first.start);
                anchors.relation.get_or_insert(column);
                anchors.rhs = column + offset;
            }
        }
        at = end;
        Some((Line { start, end, indent }, anchors, used))
    })
}

fn optimal_breaks(pieces: &[Piece<'_>], layout: &BreakLayout<'_>) -> Option<Vec<Line>> {
    let n = pieces.len();
    let mut paths = vec![BTreeMap::new(); n + 1];
    paths[0].insert(
        Anchors {
            relation: None,
            rhs: layout.unit_width,
        },
        Path::default(),
    );
    let mut edges = 0;
    for start in 0..n {
        let (prefix, suffix) = paths.split_at_mut(start + 1);
        for (&previous, path) in &prefix[start] {
            for (line, anchors, used) in lines_from(pieces, layout, start, previous) {
                let width = limit(layout, line.end, n);
                let mut slack = width.checked_sub(used)?;
                edges += 1;
                if edges > MAX_DP_EDGES {
                    return None;
                }
                let mut score = path.score;
                if pieces[start].rhs_offset.is_some()
                    && previous
                        .relation
                        .is_some_and(|column| column != line.indent)
                {
                    score.detached += 1;
                }
                if line.end < n {
                    let (depth, rank) = pieces[line.end].tier;
                    score.nested += depth;
                    score.breaks[4 - rank] += 1;
                } else if layout.final_width < layout.line_width {
                    // A row terminator shares the final cell line. Fill the
                    // earlier lines first, while discouraging tiny tails.
                    slack = (width / 3).saturating_sub(used);
                }
                score.raggedness += (slack as u64).pow(2);
                let entry = suffix[line.end - start - 1].entry(anchors);
                let candidate = Path {
                    score,
                    previous,
                    line,
                };
                entry
                    .and_modify(|old| {
                        if score < old.score {
                            *old = candidate;
                        }
                    })
                    .or_insert(candidate);
            }
        }
    }
    let mut path = paths[n].values().min_by_key(|path| path.score)?;
    let mut lines = Vec::new();
    while path.line.end != 0 {
        lines.push(path.line);
        path = &paths[path.line.start][&path.previous];
    }
    lines.reverse();
    Some(lines)
}

// Exhausting a planning budget must not reopen protected parentheses.
fn greedy_breaks(pieces: &[Piece<'_>], layout: &BreakLayout<'_>) -> Vec<Line> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut anchors = Anchors {
        relation: None,
        rhs: layout.unit_width,
    };
    while start < pieces.len() {
        let (line, next, _) = lines_from(pieces, layout, start, anchors)
            .last()
            .expect("each term can occupy a line on its own");
        lines.push(line);
        start = line.end;
        anchors = next;
    }
    lines
}
