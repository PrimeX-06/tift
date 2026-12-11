//! Optional typography edits over unprotected spans of a single prose line.
use super::{EditPlan, Range, comment_start, contains_definition};
use crate::config::WhitespaceConfig;
use unicode_segmentation::UnicodeSegmentation;

const fn han(ch: char) -> bool {
    matches!(ch, '〇' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{2ee5f}' | '\u{30000}'..='\u{3347f}')
}

fn mixed(left: char, right: char) -> bool {
    han(left) && right.is_alphanumeric() && !han(right)
        || left.is_alphanumeric() && !han(left) && han(right)
}

#[derive(Default)]
pub(super) struct Wrappers {
    openings: std::collections::HashMap<usize, usize>,
    commands: std::collections::HashMap<usize, usize>,
    closings: std::collections::HashSet<usize>,
    edges: Vec<(Range<usize>, Range<usize>, Range<usize>)>,
    inline_math: Vec<Range<usize>>,
}

impl Wrappers {
    pub(super) fn record(&mut self, command: usize, body: &Range<usize>) {
        self.openings.insert(command, body.start);
        self.commands.insert(body.start, command);
        self.closings.insert(body.end);
    }

    pub(super) fn record_edges(
        &mut self,
        command: usize,
        end: usize,
        first: Range<usize>,
        last: Range<usize>,
    ) {
        self.edges.push((command..end, first, last));
    }

    pub(super) fn record_math(&mut self, range: Range<usize>) {
        self.inline_math.push(range);
    }

    // The gap between two visible runs must consist entirely of known closing
    // braces followed by known command openings. Place the space between them.
    fn boundary(&self, source: &str, left_end: usize, right: usize, edits: &mut EditPlan<'static>) {
        if left_end >= right
            || !self.closings.contains(&left_end) && !self.openings.contains_key(&left_end)
        {
            return;
        }
        let mut cursor = left_end;
        while cursor < right && self.closings.contains(&cursor) {
            cursor += 1;
        }
        let insertion = cursor;
        while cursor < right
            && let Some(&end) = self.openings.get(&cursor)
        {
            cursor = end;
        }
        if cursor == right
            && source[..left_end]
                .chars()
                .next_back()
                .zip(source[right..].chars().next())
                .is_some_and(|(l, r)| mixed(l, r))
        {
            edits.replace(insertion..insertion, " ");
        }
    }

    fn span(
        &self,
        source: &str,
        range: Range<usize>,
        previous: &mut Option<usize>,
        edits: &mut EditPlan<'static>,
    ) {
        let mut start = range.start;
        for (offset, _) in source[range.clone()].match_indices('}') {
            let at = range.start + offset;
            if self.closings.contains(&at) {
                if start < at {
                    if let Some(left) = *previous {
                        self.boundary(source, left, start, edits);
                    }
                    *previous = Some(at);
                }
                start = at + 1;
            }
        }
        if start < range.end {
            if let Some(left) = *previous {
                self.boundary(source, left, start, edits);
            }
            *previous = Some(range.end);
        }
    }
}

fn plain_span(
    text: &str,
    offset: usize,
    settings: &WhitespaceConfig,
    insertions_only: bool,
    edits: &mut EditPlan<'static>,
) {
    let mut chars = text.grapheme_indices(true).peekable();
    let mut previous = None;
    while let Some((at, grapheme)) = chars.next() {
        let ch = grapheme.chars().next().expect("nonempty grapheme");
        if matches!(ch, ' ' | '\t') {
            continue;
        }
        let mut end = at + grapheme.len();
        if matches!(ch, '-' | '—' | '`' | '\'') {
            while chars.next_if(|(_, next)| *next == grapheme).is_some() {
                end += grapheme.len();
            }
        }
        if let Some((left, left_end)) = previous {
            let gap = offset + left_end..offset + at;
            if settings.pangu && mixed(left, ch) && &text[left_end..at] != " " {
                if insertions_only {
                    if text[left_end..at].is_empty() {
                        edits.replace(gap.start..gap.start, " ");
                    }
                } else {
                    edits.replace(gap, " ");
                }
            } else if settings.normalize_punctuation
                && at > left_end
                && (matches!(left, '“' | '‘' | '「' | '『')
                    || matches!(ch, '”' | '’' | '」' | '』')
                    || text[..left_end].ends_with("``")
                    || &text[at..end] == "''")
            {
                edits.replace(gap, "");
            }
            let hyphen = matches!(&text[at..end], "-" | "‐" | "‑");
            if settings.normalize_punctuation
                && (hyphen || matches!(&text[at..end], "--" | "---" | "–" | "—" | "——"))
                && left.is_alphanumeric()
            {
                let tail = text[end..].trim_start_matches([' ', '\t']);
                let next = text.len() - tail.len();
                if tail.chars().next().is_some_and(char::is_alphanumeric)
                    && (!hyphen || (at > left_end) != (next > end))
                {
                    if at > left_end {
                        edits.replace(offset + left_end..offset + at, "");
                    }
                    if next > end {
                        edits.replace(offset + end..offset + next, "");
                    }
                }
            }
        }
        previous = Some((ch, end));
    }
}

fn visible_edge(source: &str, range: &Range<usize>, first: bool) -> Option<char> {
    let mut chars = source[range.clone()].graphemes(true);
    if first {
        chars.find(|text| !text.trim().is_empty())
    } else {
        chars.rfind(|text| !text.trim().is_empty())
    }
    .and_then(|text| text.chars().next())
}

fn edge_spacing(
    source: &str,
    wrappers: &Wrappers,
    settings: &WhitespaceConfig,
    edits: &mut EditPlan<'static>,
) {
    if !settings.pangu {
        return;
    }
    for (command, first, last) in &wrappers.edges {
        if let Some(shown) = visible_edge(source, first, true)
            && let Some(left) = source[..command.start].chars().next_back()
            && mixed(left, shown)
        {
            edits.replace(command.start..command.start, " ");
        }
        if let Some(shown) = visible_edge(source, last, false)
            && let Some(right) = source[command.end..].chars().next()
            && mixed(shown, right)
        {
            edits.replace(command.end..command.end, " ");
        }
    }
    for math in &wrappers.inline_math {
        let mut before = math.start;
        while let Some(&command) = wrappers.commands.get(&before) {
            before = command;
        }
        let mut left = before;
        while left > 0 && wrappers.closings.contains(&(left - 1)) {
            left -= 1;
        }
        if source[..left].chars().next_back().is_some_and(han) {
            edits.replace(before..before, " ");
        }
        let mut after = math.end;
        while wrappers.closings.contains(&after) {
            after += 1;
        }
        let mut right = after;
        while let Some(&body) = wrappers.openings.get(&right) {
            right = body;
        }
        if source[right..].chars().next().is_some_and(han) {
            edits.replace(after..after, " ");
        }
    }
}

pub(super) fn spacing(
    source: &str,
    body: Range<usize>,
    opaque: &[Range<usize>],
    settings: &WhitespaceConfig,
    wrappers: &Wrappers,
    insertions_only: bool,
) -> EditPlan<'static> {
    let mut edits = EditPlan::new();
    let mut start = body.start;
    for line in source[body].split_inclusive('\n') {
        let line_start = start;
        start += line.len();
        if contains_definition(line) {
            continue;
        }
        let end = comment_start(source, line_start..start, opaque).unwrap_or(start);
        let mut previous = None;
        let mut visit = |range: Range<usize>| {
            plain_span(
                &source[range.clone()],
                range.start,
                settings,
                insertions_only,
                &mut edits,
            );
            if !wrappers.openings.is_empty() {
                wrappers.span(source, range, &mut previous, &mut edits);
            }
        };
        let mut cursor = line_start;
        let mut index = opaque.partition_point(|r| r.end <= cursor);
        while cursor < end {
            let stop = opaque.get(index).map_or(end, |r| r.start.min(end));
            if cursor < stop {
                let mut plain = cursor;
                while let Some(at) = source[plain..stop].find('\\').map(|n| plain + n) {
                    visit(plain..at);
                    let (name, after) =
                        crate::syntax::command_at(source, at).unwrap_or(("", at + 1));
                    if matches!(name, "input" | "include" | "openin" | "openout" | "tikz") {
                        plain = stop;
                        break;
                    }
                    plain = after.min(stop);
                }
                visit(plain..stop);
            }
            let Some(range) = opaque.get(index) else {
                break;
            };
            cursor = range.end;
            index += 1;
        }
    }
    edge_spacing(source, wrappers, settings, &mut edits);
    edits
}
