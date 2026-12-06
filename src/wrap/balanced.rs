//! Paragraph-wide source wrapping with a bounded dynamic program.
use super::{
    Atom, Canonical, CompiledConfig, FormatError, allows_atom_break, display_width,
    push_wrap_break, sentence_ranges, visit_atoms, visit_prose_atoms,
};
use std::{collections::HashSet, ops::Range};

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
const MAX_EDGES: usize = 131072;

type Carry = Option<(usize, usize)>;

/// The caller has emitted the first prefix. Return None to use streaming layout;
/// all fallbacks occur before appending anything to the output.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit(
    text: &Canonical,
    range: Range<usize>,
    prefix: &str,
    continuation: &str,
    newline: &str,
    domain: Domain<'_>,
    config: &CompiledConfig,
    output: &mut String,
) -> Result<Option<Carry>, FormatError> {
    let wrap = &config.config.wrap;
    let tab = config.config.indent.width;
    let first_width = display_width(prefix, 0, tab);
    let source = &text.text[range.clone()];
    if first_width + display_width(source, first_width, tab) <= wrap.columns {
        output.push_str(source);
        return Ok(Some(None));
    }
    // Tabs have position-dependent widths. Grapheme splitting inside long words
    // is handled by the streaming emitter, which tracks the actual start column.
    if source.contains('\t') || (wrap.huge == "break" && matches!(domain, Domain::Prose { .. })) {
        return Ok(None);
    }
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
    let mut breaks = Vec::new();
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
                let bonus = boundaries.map_or(0, |sentences| {
                    let previous_text = &text.text[..gap.start];
                    if sentences
                        .binary_search_by_key(&atom.range.start, |s| s.start)
                        .is_ok()
                    {
                        if previous_text.ends_with(['。', '！', '？']) {
                            576
                        } else {
                            144
                        }
                    } else if previous_text.ends_with(['，', '；', '：', '、']) {
                        256
                    } else if previous_text.ends_with([',', ';', ':', '،', '؛']) {
                        64
                    } else {
                        0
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
            visit_prose_atoms(text, range.clone(), &config.text.break_chars, &mut collect)
        }
    }
    if let Some(error) = error {
        return Err(error);
    }
    if breaks.len() > MAX_BREAKS || breaks.is_empty() {
        return Ok(None);
    }
    column += display_width(&text.text[offset..range.end], column, tab);
    breaks.push(Boundary {
        gap: range.end..range.end,
        before: column,
        after: column,
        suffix_width: 0,
        bonus: 0,
    });
    let continuation_width = display_width(continuation, 0, tab);
    let Some(next) = plan(&breaks, first_width, continuation_width, wrap.columns) else {
        return Ok(None);
    };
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

fn plan(
    breaks: &[Boundary],
    first: usize,
    continuation: usize,
    columns: usize,
) -> Option<Vec<usize>> {
    let n = breaks.len();
    let mut costs = vec![(usize::MAX, 0_i64); n + 1];
    let mut next = vec![0; n];
    costs[n] = (0, 0);
    let mut edges = 0;
    for i in (0..n).rev() {
        let (indent, start) = if i == 0 {
            (first, 0)
        } else {
            (continuation, breaks[i - 1].after)
        };
        let capacity = columns.checked_sub(indent)?;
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
            if used > capacity || costs[j + 1].0 == usize::MAX {
                continue;
            }
            let gap = if j + 1 == n {
                (capacity / 3).saturating_sub(used)
            } else {
                capacity - used
            };
            // Normalize to the 88-column reference width. Fixed-point scores
            // keep ties reproducible and bound accumulated costs on wide lines.
            let scaled = (gap as i64 * 880) / capacity.max(1) as i64;
            let score = (
                costs[j + 1].0 + 1,
                costs[j + 1].1 + scaled * scaled - 100 * point.bonus,
            );
            if score <= costs[i] {
                costs[i] = score;
                next[i] = j;
            }
        }
    }
    (costs[0].0 != usize::MAX).then_some(next)
}
