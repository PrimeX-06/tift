//! Paragraph-wide source wrapping with a bounded dynamic program.
use super::{
    Atom, Canonical, CompiledConfig, FormatError, LineLayout, allows_atom_break, display_width,
    push_wrap_break, sentence_ranges, visit_atoms, visit_prose_atoms,
};
use std::{collections::HashSet, ops::Range};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy)]
pub(super) enum Domain<'a> {
    Prose {
        comment: bool,
        sentence_boundaries: Option<&'a [Range<usize>]>,
    },
    Argument,
}

struct Boundary {
    gap: Range<usize>,
    // Display offsets in the unbroken paragraph, before and after the gap.
    before: usize,
    after: usize,
    suffix_width: usize,
    bonus: i64,
}

const MAX_BREAKS: usize = 8192;
const MAX_EDGES: usize = 131_072;

#[derive(Default)]
pub(super) struct Scratch {
    breaks: Vec<Boundary>,
    costs: Vec<i64>,
    next: Vec<usize>,
}

impl Scratch {
    pub(super) fn release_large_buffers(&mut self) {
        // Scores and back-pointers already have a small hard limit (MAX_BREAKS).
        if self.breaks.capacity() > 256 * 1024 / size_of::<Boundary>() {
            self.breaks = Vec::new();
        }
    }
}

type Carry = Option<(usize, usize)>;

/// The caller has emitted the first prefix. Return None to use streaming layout;
/// all fallbacks occur before appending anything to the output.
pub(super) fn emit(
    text: &Canonical,
    range: Range<usize>,
    lines: &LineLayout<'_>,
    domain: Domain<'_>,
    config: &CompiledConfig,
    output: &mut String,
    scratch: &mut Scratch,
) -> Result<Option<Carry>, FormatError> {
    let LineLayout {
        prefix,
        continuation,
        newline,
    } = *lines;
    let columns = config.config.layout.columns;
    let tab = config.config.indent.width;
    let first_width = display_width(prefix, 0, tab);
    let source = &text.text[range.clone()];
    if fits_first_line(source, first_width, columns, tab) {
        output.push_str(source);
        return Ok(Some(None));
    }
    // Tabs have position-dependent widths. Grapheme splitting inside long words
    // is handled by the streaming emitter, which tracks the actual start column.
    if source.contains('\t')
        || (config.config.wrap.huge == crate::wrap::LongWordsMode::Break
            && matches!(domain, Domain::Prose { .. }))
    {
        return Ok(None);
    }
    let Scratch {
        breaks,
        costs,
        next,
    } = scratch;
    if !paragraph_boundaries(text, range.clone(), domain, config, newline, breaks)? {
        return Ok(None);
    }
    let comment = matches!(domain, Domain::Prose { comment: true, .. });
    let continuation_width = display_width(continuation, 0, tab);
    if plan(
        breaks,
        first_width,
        continuation_width,
        columns,
        costs,
        next,
    )
    .is_none()
    {
        return Ok(None);
    }
    let mut start = range.start;
    let mut i = 0;
    let mut carry = None;
    loop {
        let end = next[i];
        let point = &breaks[end];
        output.push_str(&text.text[start..point.gap.start]);
        if end + 1 == breaks.len() {
            break;
        }
        push_wrap_break(
            output,
            &text.text[point.gap.clone()],
            newline,
            comment,
            text.cjk_newlines && super::cjk_newline::tight(output, &text.text[point.gap.end..]),
        );
        start = point.gap.end;
        carry = Some((start, output.len()));
        output.push_str(continuation);
        i = end + 1;
    }
    Ok(Some(carry))
}

fn paragraph_boundaries(
    text: &Canonical,
    range: Range<usize>,
    domain: Domain,
    config: &CompiledConfig,
    newline: &str,
    breaks: &mut Vec<Boundary>,
) -> Result<bool, FormatError> {
    let wrap = &config.config.wrap;
    let tab = config.config.indent.width;
    let argument_sentences;
    let boundaries = match domain {
        Domain::Prose {
            sentence_boundaries,
            ..
        } => sentence_boundaries,
        Domain::Argument if wrap.prefer_sentence_ends => {
            argument_sentences =
                sentence_ranges(text, &config.text).map_err(FormatError::Syntax)?;
            Some(argument_sentences.as_slice())
        }
        Domain::Argument => None,
    };
    let comment = matches!(domain, Domain::Prose { comment: true, .. });
    let mut sentence_starts = boundaries.map(|sentences| {
        let first = sentences.partition_point(|s| s.start < range.start);
        sentences[first..].iter().map(|s| s.start).peekable()
    });
    breaks.clear();
    let mut offset = range.start;
    let mut column = 0;
    let mut first = true;
    let mut error = None;
    let mut collect = |atom: Atom| {
        if breaks.len() > MAX_BREAKS || error.is_some() {
            return;
        }
        let gap = atom.separator.clone();
        if !first {
            let allowed = match domain {
                Domain::Argument => !gap.is_empty(),
                Domain::Prose { .. } => {
                    match allows_atom_break(text, &atom, comment, &config.text) {
                        Ok(value) => value,
                        Err(message) => {
                            error = Some(FormatError::Syntax(message));
                            return;
                        }
                    }
                }
            };
            if allowed {
                column += display_width(&text.text[offset..gap.start], column, tab);
                let gap_width = display_width(&text.text[gap.clone()], column, tab);
                let tight = text.cjk_newlines
                    && super::cjk_newline::tight(&text.text[..gap.start], &text.text[gap.end..]);
                let suffix_width =
                    if !comment && (newline.starts_with('%') || tight && !gap.is_empty()) {
                        gap_width + 1
                    } else {
                        usize::from(!comment && gap.is_empty() && !tight)
                    };
                let bonus = sentence_starts.as_mut().map_or(0, |starts| {
                    while starts.next_if(|&start| start < atom.range.start).is_some() {}
                    let sentence = starts.peek() == Some(&atom.range.start);
                    match (sentence, text.text[..gap.start].chars().next_back()) {
                        (true, Some('。' | '！' | '？')) => 72,
                        (true, _) => 18,
                        (false, Some('，' | '；' | '：' | '、')) => 32,
                        (false, Some(',' | ';' | ':' | '،' | '؛')) => 8,
                        _ => 0,
                    }
                });
                breaks.push(Boundary {
                    gap: gap.clone(),
                    before: column,
                    after: column + gap_width,
                    suffix_width,
                    bonus,
                });
                offset = gap.end;
                column += gap_width;
            }
        }
        first = false;
    };
    match domain {
        Domain::Argument => visit_atoms(text, range.clone(), &HashSet::new(), &mut collect),
        Domain::Prose { .. } => {
            visit_prose_atoms(text, range.clone(), &config.text.break_chars, &mut collect);
        }
    }
    if let Some(error) = error {
        return Err(error);
    }
    if breaks.len() > MAX_BREAKS || breaks.is_empty() {
        return Ok(false);
    }
    column += display_width(&text.text[offset..range.end], column, tab);
    breaks.push(Boundary {
        gap: range.end..range.end,
        before: column,
        after: column,
        suffix_width: 0,
        bonus: 0,
    });
    Ok(true)
}

fn fits_first_line(source: &str, mut column: usize, columns: usize, tab: usize) -> bool {
    if source.len() <= columns.saturating_sub(column) {
        return column + display_width(source, column, tab) <= columns;
    }
    if source.bytes().all(|b| (32..127).contains(&b)) {
        return false;
    }
    for grapheme in source.graphemes(true) {
        column += if grapheme == "\t" {
            tab - column % tab
        } else {
            UnicodeWidthStr::width(grapheme)
        };
        if column > columns {
            return false;
        }
    }
    column <= columns
}

fn slack_percent(gap: usize, capacity: usize) -> usize {
    let stretch = capacity.max(1);
    (100 * gap + stretch / 2) / stretch
}

fn plan(
    breaks: &[Boundary],
    first: usize,
    continuation: usize,
    columns: usize,
    costs: &mut Vec<i64>,
    next: &mut Vec<usize>,
) -> Option<()> {
    let n = breaks.len();
    // Continuation lines share one capacity. Cache their ordinary edge costs
    // for common line widths, keeping storage bounded for arbitrary settings.
    let common = columns.saturating_sub(continuation);
    let mut penalties = [0; 257];
    let cached = common < penalties.len() && n > common / 2;
    if cached {
        for (gap, penalty) in penalties[..=common].iter_mut().enumerate() {
            *penalty = DEMERITS[slack_percent(gap, common)];
        }
    }
    costs.clear();
    costs.resize(n + 1, i64::MAX);
    next.resize(n, 0);
    costs[n] = 0;
    let mut edges = 0;
    for i in (0..n).rev() {
        let (indent, start) = if i == 0 {
            (first, 0)
        } else {
            (continuation, breaks[i - 1].after)
        };
        let capacity = columns.checked_sub(indent)?;
        let mut best = i64::MAX;
        let mut best_end = i;
        for (j, point) in breaks.iter().enumerate().skip(i) {
            edges += 1;
            if edges > MAX_EDGES {
                return None;
            }
            let body = point.before - start;
            if body > capacity {
                break;
            }
            let used = body + point.suffix_width;
            if used > capacity || costs[j + 1] == i64::MAX {
                continue;
            }
            // Fixed word spacing, with finite stretch at the right margin. As
            // in TeX, cube the adjustment ratio and square the resulting badness
            // plus the line penalty. A modest terminal cost discourages a stub.
            let penalty = if j + 1 == n {
                let percent = slack_percent((capacity / 4).saturating_sub(used), capacity);
                let percent_i64 = i64::try_from(percent).ok()?;
                DEMERITS[percent] + 8 * percent_i64 * percent_i64
            } else if cached && capacity == common {
                penalties[capacity - used]
            } else {
                DEMERITS[slack_percent(capacity - used, capacity)]
            };
            let score = costs[j + 1] + penalty - point.bonus;
            if score <= best {
                best = score;
                best_end = j;
            }
        }
        costs[i] = best;
        next[i] = best_end;
    }
    (costs[0] != i64::MAX).then_some(())
}

// With rightskip stretch of 1/5 line, 100 * (slack/stretch)^3 is p^3/80
// for p percent of unused capacity. Integer lookup keeps the inner loop small.
const DEMERITS: [i64; 101] = {
    let mut table = [0; 101];
    let mut p = 0_i64;
    let mut index = 0;
    while p <= 100 {
        let badness = (p * p * p + 40) / 80;
        let total = 10 + if badness > 10000 { 10000 } else { badness };
        table[index] = total * total;
        index += 1;
        p += 1;
    }
    table
};
