//! Source-coordinate edits and conflict resolution against one immutable
//! snapshot.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

use crate::FormatError;

type EditMapping = (Range<usize>, Range<usize>);
type AppliedMappings = Result<(String, Vec<EditMapping>), FormatError>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Endpoint {
    Start,
    End,
}

/// Local layout rules register the source spans they inspect, including
/// candidates that currently fit on a line and therefore produce no edit.
#[derive(Default)]
pub struct RuleEdits {
    pub(crate) edits: EditPlan<'static>,
    pub(crate) reads: Vec<Range<usize>>,
}

/// Edits in this batch all address the same immutable snapshot. A later
/// reader can share it while its inputs are independent of pending writes.
#[derive(Default)]
pub struct LayoutBatch {
    edits: EditPlan<'static>,
    requires_snapshot: bool,
}

impl LayoutBatch {
    pub(crate) const fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    pub(crate) fn fragments<'a>(&'a self, source: &'a str) -> impl Iterator<Item = &'a str> {
        let mut offset = 0;
        let unchanged_tail = self.edits.edits.last().map_or(0, |edit| edit.range.end);
        self.edits
            .edits
            .iter()
            .flat_map(move |edit| {
                let before = &source[offset..edit.range.start];
                offset = edit.range.end;
                [before, edit.replacement.as_ref()]
            })
            .chain(std::iter::once(&source[unchanged_tail..]))
    }

    pub(crate) const fn requires_snapshot(&self) -> bool {
        self.requires_snapshot
    }

    pub(crate) fn may_form_word(&self, source: &str) -> bool {
        self.edits.edits.iter().any(|edit| {
            if edit.replacement.is_empty() {
                !source
                    .as_bytes()
                    .get(edit.range.start.wrapping_sub(1))
                    .is_some_and(u8::is_ascii_whitespace)
            } else {
                !edit.replacement.trim_ascii().is_empty()
            }
        })
    }

    pub(crate) fn observe_declarations(&mut self, model: &crate::source_model::SourceModel) {
        self.requires_snapshot |= model
            .declarations()
            .iter()
            .map(|declaration| &declaration.span)
            .chain(
                model
                    .environment_declarations()
                    .iter()
                    .map(|declaration| &declaration.span),
            )
            .any(|range| self.affects(std::slice::from_ref(range)));
    }

    pub(crate) fn affects(&self, reads: &[Range<usize>]) -> bool {
        reads.iter().any(|read| {
            let edits = &self.edits.edits;
            let start = edits.partition_point(|edit| edit.range.end < read.start);
            edits
                .get(start)
                .is_some_and(|edit| edit.range.start <= read.end)
        })
    }

    pub(crate) fn conflicts(&self, rule: &RuleEdits) -> bool {
        self.affects(&rule.reads)
            || rule
                .edits
                .edits
                .iter()
                .any(|write| self.affects(std::slice::from_ref(&write.range)))
    }

    pub(crate) fn queue(&mut self, source: &str, rule: RuleEdits) -> bool {
        let mut next = rule.edits.resolve_first_wins();
        next.edits
            .retain(|edit| source[edit.range.clone()] != *edit.replacement);
        if next.is_empty() {
            return false;
        }
        // Reordering a control sequence or changing the global newline
        // preference may affect readers even outside the edited construct.
        let structural_byte = |byte: &u8| matches!(byte, b'{' | b'}' | b'[' | b']' | b'$');
        let mut check_newlines = false;
        self.requires_snapshot |= next.edits.iter().any(|edit| {
            let old = &source[edit.range.clone()];
            let new = edit.replacement.as_ref();
            let previous = source.as_bytes().get(edit.range.start.wrapping_sub(1));
            check_newlines |= old.contains('\r') || new.contains('\r') || previous == Some(&b'\r');
            old.contains(['\\', '^', '%'])
                || new.contains(['\\', '^', '%'])
                || previous == Some(&b'\\')
                || old
                    .bytes()
                    .filter(structural_byte)
                    .ne(new.bytes().filter(structural_byte))
                || previous.is_some_and(u8::is_ascii_alphabetic)
                    && source[..edit.range.start]
                        .trim_end_matches(|ch: char| ch.is_ascii_alphabetic() || ch == '@')
                        .ends_with('\\')
                    && [old, new].into_iter().any(|fragment| {
                        fragment
                            .chars()
                            .next()
                            .or_else(|| source[edit.range.end..].chars().next())
                            .is_some_and(|ch| ch.is_alphabetic() || ch == '@')
                    })
        });
        self.edits.edits.extend(next.edits);
        self.edits
            .edits
            .sort_by_key(|edit| (edit.range.start, edit.range.end));
        if check_newlines && !self.requires_snapshot {
            let mut previous_cr = false;
            let projected_crlf = self
                .fragments(source)
                .filter(|piece| !piece.is_empty())
                .any(|piece| {
                    let contains = previous_cr && piece.starts_with('\n') || piece.contains("\r\n");
                    previous_cr = piece.ends_with('\r');
                    contains
                });
            self.requires_snapshot = projected_crlf != source.contains("\r\n");
        }
        true
    }

    pub(crate) fn flush(&mut self, text: &str) -> Result<Option<String>, FormatError> {
        let batch = std::mem::take(self);
        if batch.edits.is_empty() {
            return Ok(None);
        }
        batch.edits.apply_ordered(text).map(Some)
    }

    pub(crate) fn flush_with_change(
        &mut self,
        text: &str,
    ) -> Result<Option<(String, crate::source_document::SourceChange)>, FormatError> {
        let Some(first) = self.edits.edits.first() else {
            return Ok(None);
        };
        let start = first.range.start;
        let end = self.edits.edits.last().expect("nonempty batch").range.end;
        let output = self.flush(text)?.expect("nonempty batch");
        let change = crate::source_document::SourceChange {
            old: start..end,
            new: start..output.len() - (text.len() - end),
        };
        Ok(Some((output, change)))
    }
}

/// Maps diagnostics back through consecutive edit plans, each relative to
/// the previous output. A diagnostic within generated text covers its input.
#[derive(Clone, Default)]
pub struct EditHistory(Vec<Vec<EditMapping>>);

impl EditHistory {
    pub(crate) fn append(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    pub(crate) fn record(&mut self, edits: Vec<EditMapping>) {
        if !edits.is_empty() {
            self.0.push(edits);
        }
    }

    pub(crate) fn original_range(&self, mut range: Range<usize>) -> Range<usize> {
        for edits in self.0.iter().rev() {
            let map = |at: usize, endpoint: Endpoint| {
                let next_edit = edits.partition_point(|(_, out)| {
                    out.end < at || endpoint == Endpoint::Start && out.end == at
                });
                match edits.get(next_edit) {
                    Some((input, out)) if at <= out.start => input.start - (out.start - at),
                    Some((input, _)) if endpoint == Endpoint::Start => input.start,
                    Some((input, _)) => input.end,
                    None => {
                        let (input, out) = edits
                            .last()
                            .expect("only nonempty stages are recorded in the edit history");
                        input.end + (at - out.end)
                    }
                }
            };
            let start = map(range.start, Endpoint::Start);
            range = start..map(range.end, Endpoint::End).max(start);
        }
        range
    }
}

#[derive(Debug, Clone)]
struct TextEdit<'replacement> {
    range: Range<usize>,
    replacement: Cow<'replacement, str>,
    origin: EditOrigin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditOrigin {
    Layout,
    TableRow,
    TableRule,
    TikzPath,
    ConsecutiveArguments,
    TrailingComment,
    Category,
    Named,
}

impl EditOrigin {
    pub(crate) const fn priority(self) -> u8 {
        match self {
            Self::Layout
            | Self::TableRow
            | Self::TableRule
            | Self::TikzPath
            | Self::ConsecutiveArguments
            | Self::TrailingComment => 0,
            Self::Category => 1,
            Self::Named => 2,
        }
    }
}

#[derive(Debug, Default)]
pub struct EditPlan<'replacement> {
    edits: Vec<TextEdit<'replacement>>,
}

impl<'replacement> EditPlan<'replacement> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) const fn len(&self) -> usize {
        self.edits.len()
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.edits.truncate(len);
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn keep_insertions_only(&mut self) {
        self.edits.retain(|edit| edit.range.is_empty());
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    pub(crate) fn last_replacement(&self) -> Option<(&Range<usize>, &str)> {
        self.edits
            .last()
            .map(|edit| (&edit.range, edit.replacement.as_ref()))
    }

    /// Render a local span using ordered edits contained in it. A reader can
    /// measure a line after earlier proposals without materializing the document.
    pub(crate) fn projected_span<'s>(&self, source: &'s str, span: Range<usize>) -> Cow<'s, str> {
        let start = self
            .edits
            .partition_point(|edit| edit.range.end <= span.start);
        let edits = &self.edits[start..];
        let count = edits.partition_point(|edit| edit.range.start < span.end);
        if count == 0 {
            return Cow::Borrowed(&source[span]);
        }
        let mut text = String::with_capacity(span.len());
        let mut cursor = span.start;
        for edit in &edits[..count] {
            debug_assert!(cursor <= edit.range.start && edit.range.end <= span.end);
            text.push_str(&source[cursor..edit.range.start]);
            text.push_str(&edit.replacement);
            cursor = edit.range.end;
        }
        text.push_str(&source[cursor..span.end]);
        Cow::Owned(text)
    }

    pub(crate) fn replace(
        &mut self,
        range: Range<usize>,
        replacement: impl Into<Cow<'replacement, str>>,
    ) {
        self.replace_from(EditOrigin::Layout, range, replacement);
    }

    pub(crate) fn replace_from(
        &mut self,
        origin: EditOrigin,
        range: Range<usize>,
        replacement: impl Into<Cow<'replacement, str>>,
    ) {
        self.edits.push(TextEdit {
            range,
            replacement: replacement.into(),
            origin,
        });
    }

    /// Higher-priority rules own their intervals. Equal-priority proposals
    /// use source order with stable ties, as in `apply_first_wins`.
    pub(crate) fn resolve_priorities(mut self) -> Self {
        if self.edits.iter().all(|edit| edit.origin.priority() == 0) {
            return self.resolve_first_wins();
        }
        self.edits.sort_by_key(|edit| {
            (
                std::cmp::Reverse(edit.origin.priority()),
                edit.range.start,
                edit.range.end,
            )
        });
        let mut accepted = BTreeMap::new();
        for edit in self.edits {
            let start = edit.range.start;
            let end = edit.range.end;
            let key = (start, end);
            if accepted
                .range(..key)
                .next_back()
                .is_some_and(|(&(_, prev_end), _)| prev_end > start)
                || accepted
                    .range(key..)
                    .next()
                    .is_some_and(|(&next, _)| next.0 < end || next == key)
            {
                continue;
            }
            accepted.insert(key, edit);
        }
        Self {
            edits: accepted.into_values().collect(),
        }
    }

    /// Prefer the first edit in source order, including one insertion before a
    /// replacement at the same coordinate. Stable sorting resolves exact ties.
    pub(crate) fn apply_first_wins(self, source: &str) -> Result<String, FormatError> {
        self.resolve_first_wins().apply_ordered(source)
    }

    pub(crate) fn resolve_first_wins(mut self) -> Self {
        self.edits
            .sort_by_key(|edit| (edit.range.start, edit.range.end));
        let mut cursor = 0;
        let mut last_insertion = None;
        self.edits.retain(|edit| {
            let range = &edit.range;
            if range.start < cursor || range.is_empty() && last_insertion == Some(range.start) {
                return false;
            }
            cursor = range.end;
            last_insertion = range.is_empty().then_some(range.start);
            true
        });
        self
    }

    pub(crate) fn apply_ordered(self, source: &str) -> Result<String, FormatError> {
        self.apply_borrowing(source).map(Cow::into_owned)
    }

    pub(crate) fn apply_borrowing(self, source: &str) -> Result<Cow<'_, str>, FormatError> {
        self.apply_ordered_inner::<false>(source)
            .map(|(output, _)| output)
    }

    pub(crate) fn apply_ordered_with_ranges(
        self,
        source: &str,
    ) -> Result<(Cow<'_, str>, Vec<Range<usize>>), FormatError> {
        self.apply_borrowing_mapped(source)
            .map(|(output, mappings)| {
                (
                    output,
                    mappings
                        .into_iter()
                        .map(|(_, output_range)| output_range)
                        .collect(),
                )
            })
    }

    /// Keep the last edit at each start, then skip edits overlapping earlier
    /// ranges.
    /// The accepted edits retain source order for one-pass application.
    pub(crate) fn apply_borrowing_with_last_start_wins(
        self,
        source: &str,
    ) -> Result<Cow<'_, str>, FormatError> {
        self.resolve_last_start_wins().apply_borrowing(source)
    }

    pub(crate) fn apply_with_last_start_wins_and_mappings(self, source: &str) -> AppliedMappings {
        self.resolve_last_start_wins()
            .apply_ordered_with_mappings(source)
    }

    fn resolve_last_start_wins(self) -> Self {
        let mut edits = self.edits;
        edits.sort_by_key(|edit| edit.range.start);
        let mut selected = Vec::with_capacity(edits.len());
        let mut cursor = 0;
        let mut edits = edits.into_iter().peekable();
        while let Some(edit) = edits.next() {
            if edits
                .peek()
                .is_some_and(|next| next.range.start == edit.range.start)
            {
                continue;
            }
            if edit.range.start < cursor {
                continue;
            }
            cursor = edit.range.end;
            selected.push(edit);
        }
        Self { edits: selected }
    }

    pub(crate) fn apply_ordered_with_mappings(self, source: &str) -> AppliedMappings {
        self.apply_borrowing_mapped(source)
            .map(|(output, mappings)| (output.into_owned(), mappings))
    }

    pub(crate) fn apply_borrowing_mapped(
        self,
        source: &str,
    ) -> Result<(Cow<'_, str>, Vec<EditMapping>), FormatError> {
        self.apply_ordered_inner::<true>(source)
    }

    pub(crate) fn apply_recording(
        self,
        source: &str,
        history: Option<&mut EditHistory>,
    ) -> Result<String, FormatError> {
        self.apply_borrowing_recorded(source, history)
            .map(Cow::into_owned)
    }

    pub(crate) fn apply_borrowing_recorded<'s>(
        mut self,
        source: &'s str,
        history: Option<&mut EditHistory>,
    ) -> Result<Cow<'s, str>, FormatError> {
        self.edits
            .sort_by_key(|edit| (edit.range.start, edit.range.end));
        let Some(history) = history else {
            return self.apply_borrowing(source);
        };
        let (output, edits) = self.apply_borrowing_mapped(source)?;
        history.record(edits);
        Ok(output)
    }

    fn apply_ordered_inner<const MAPPED: bool>(
        self,
        source: &str,
    ) -> Result<(Cow<'_, str>, Vec<EditMapping>), FormatError> {
        if self.edits.is_empty() {
            return Ok((Cow::Borrowed(source), Vec::new()));
        }
        let mut capacity = source.len();
        let mut previous_end = 0;
        let mut previous_was_insertion = false;
        for edit in &self.edits {
            if edit.range.start > edit.range.end
                || edit.range.end > source.len()
                || !source.is_char_boundary(edit.range.start)
                || !source.is_char_boundary(edit.range.end)
                || edit.range.start < previous_end
                || edit.range.is_empty()
                    && previous_was_insertion
                    && edit.range.start == previous_end
            {
                return Err(FormatError::Replacement(format!(
                    "overlapping or invalid edits near byte {}",
                    edit.range.start
                )));
            }
            capacity = capacity
                .saturating_sub(edit.range.len())
                .saturating_add(edit.replacement.len());
            previous_end = edit.range.end;
            previous_was_insertion = edit.range.is_empty();
        }

        let mut output = String::with_capacity(capacity);
        let mut changed_ranges = Vec::with_capacity(if MAPPED { self.edits.len() } else { 0 });
        let mut cursor = 0;
        for edit in self.edits {
            output.push_str(&source[cursor..edit.range.start]);
            let start = output.len();
            output.push_str(edit.replacement.as_ref());
            if MAPPED {
                changed_ranges.push((edit.range.clone(), start..output.len()));
            }
            cursor = edit.range.end;
        }
        output.push_str(&source[cursor..]);
        Ok((Cow::Owned(output), changed_ranges))
    }
}
