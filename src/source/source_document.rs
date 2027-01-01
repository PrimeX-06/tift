//! Immutable source text and source coordinates shared by analysis layers.

use super::character_reader::{CARETS, CharacterMap, CharacterScopes, Endline, read_sequence};
use crate::config::EngineProfile;
use crate::source::dependencies::SourceRevision;
use std::cell::Cell;
use std::ops::{Deref, Range};
use std::sync::{Arc, OnceLock};

/// Immutable UTF-8 source with shared, lazily computed line and translation indexes.
#[derive(Debug, Clone)]
pub struct SourceDocument {
    snapshot: Arc<SourceSnapshot>,
    engine: EngineProfile,
    characters: Option<Arc<CharacterMap>>,
    translated: Arc<OnceLock<Option<TranslatedSource>>>,
}

#[derive(Debug)]
struct SourceSnapshot {
    text: Arc<String>,
    caret: OnceLock<Option<usize>>,
    custom: OnceLock<bool>,
    revision: OnceLock<SourceRevision>,
    newlines: OnceLock<Vec<usize>>,
}

#[derive(Debug)]
struct TranslatedSource {
    text: OnceLock<Arc<String>>,
    events: Arc<[Translation]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Translation {
    pub(crate) source: Range<usize>,
    pub(crate) start: usize,
    pub(crate) value: char,
}

impl Translation {
    pub(crate) const fn analysis(&self) -> Range<usize> {
        self.start..self.start + self.value.len_utf8()
    }
}

/// One changed interval between byte-identical prefixes and suffixes.
#[derive(Debug, Clone)]
pub struct SourceChange {
    pub(crate) old: Range<usize>,
    pub(crate) new: Range<usize>,
}

fn common_prefix(left: &[u8], right: &[u8]) -> usize {
    let mut matched = 0;
    while left.len().min(right.len()) - matched >= 32
        && left[matched..matched + 32] == right[matched..matched + 32]
    {
        matched += 32;
    }
    matched
        + left[matched..]
            .iter()
            .zip(&right[matched..])
            .take_while(|(a, b)| a == b)
            .count()
}

fn common_suffix(left: &[u8], right: &[u8]) -> usize {
    let mut matched = 0;
    while left.len().min(right.len()) - matched >= 32 {
        let old_end = left.len() - matched;
        let new_end = right.len() - matched;
        if left[old_end - 32..old_end] != right[new_end - 32..new_end] {
            break;
        }
        matched += 32;
    }
    matched
        + left[..left.len() - matched]
            .iter()
            .rev()
            .zip(right[..right.len() - matched].iter().rev())
            .take_while(|(a, b)| a == b)
            .count()
}

impl SourceChange {
    pub(crate) fn between(old: &str, new: &str) -> Self {
        let common = common_prefix(old.as_bytes(), new.as_bytes());
        let first = old.floor_char_boundary(common);
        let suffix = common_suffix(&old.as_bytes()[first..], &new.as_bytes()[first..]);
        let end = old.ceil_char_boundary(old.len() - suffix);
        Self {
            old: first..end,
            new: first..new.len() - (old.len() - end),
        }
    }

    /// Caller has established that no stored boundary lies inside this text edit.
    pub(crate) const fn position(&self, at: usize) -> usize {
        if at < self.old.end {
            at
        } else {
            self.new.end + (at - self.old.end)
        }
    }

    pub(crate) const fn project(&self, range: &mut Range<usize>) {
        *range = self.position(range.start)..self.position(range.end);
    }
}

const fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn space_end(text: &[u8], mut at: usize) -> usize {
    while text.get(at).copied().is_some_and(is_space) {
        at += 1;
    }
    at
}

const fn line_end(byte: Option<&u8>) -> bool {
    matches!(byte, Some(b'\n' | b'\r'))
}

/// Whitespace runs that differ between two texts whose remaining bytes agree
/// in order. A run is maximal on both sides and may be empty on one, so a
/// boundary at either end of a run has one image unless a line end borders
/// the run on one side only (the end of a run may also be the start of a
/// line, and its start the end of a line) or the old run is empty (new space
/// separates the end and the start that met there). Such a boundary, or one
/// strictly inside a changed run, marks the projection ambiguous.
#[derive(Debug)]
pub struct WhitespaceEdits {
    pub(crate) runs: Vec<(Range<usize>, Range<usize>)>,
    /// Whether the line role of each run's start and end differs.
    edges: Vec<(bool, bool)>,
    ambiguous: Cell<bool>,
    cursor: Cell<usize>,
}

pub fn completed_edits(
    edits: &[(Range<usize>, Range<usize>)],
    mut cursor: usize,
    at: usize,
) -> usize {
    if cursor > 0 && edits[cursor - 1].0.end > at {
        return edits[..cursor].partition_point(|(old, _)| old.end <= at);
    }
    if edits.get(cursor).is_some_and(|(old, _)| old.end <= at) {
        cursor += 1;
        if edits.get(cursor).is_some_and(|(old, _)| old.end <= at) {
            cursor += edits[cursor..].partition_point(|(old, _)| old.end <= at);
        }
    }
    cursor
}

impl WhitespaceEdits {
    pub(crate) fn between(old: &str, new: &str) -> Option<Self> {
        Self::for_change(old, new, None)
    }

    pub(crate) fn for_change(old: &str, new: &str, known: Option<&SourceChange>) -> Option<Self> {
        let (old, new) = (old.as_bytes(), new.as_bytes());
        let mut start = known.map_or_else(|| common_prefix(old, new), |change| change.old.start);
        while start > 0 && is_space(old[start - 1]) {
            start -= 1;
        }
        let suffix = known.map_or_else(
            || common_suffix(&old[start..], &new[start..]),
            |change| old.len() - change.old.end,
        );
        let old_end = space_end(old, old.len() - suffix);
        let new_end = new.len() - (old.len() - old_end);
        let (mut i, mut j) = (start, start);
        let mut runs = Vec::new();
        let mut edges = Vec::new();
        loop {
            let (a, b) = (space_end(old, i), space_end(new, j));
            if old[i..a] != new[j..b] {
                runs.push((i..a, j..b));
                edges.push((
                    line_end(old.get(i).filter(|_| i < a))
                        != line_end(new.get(j).filter(|_| j < b)),
                    line_end(old[i..a].last()) != line_end(new[j..b].last()),
                ));
            }
            (i, j) = (a, b);
            if i >= old_end && j >= new_end {
                break;
            }
            let mut same = common_prefix(&old[i..old_end], &new[j..new_end]);
            while same > 0 && is_space(old[i + same - 1]) {
                same -= 1;
            }
            if same == 0 {
                return None;
            }
            (i, j) = (i + same, j + same);
        }
        // Both cursors are inside the common suffix at the same distance from
        // its end, so the remaining bytes agree.
        (old.len() - i == new.len() - j).then_some(Self {
            runs,
            edges,
            ambiguous: Cell::new(false),
            cursor: Cell::new(0),
        })
    }

    pub(crate) const fn ambiguous(&self) -> bool {
        self.ambiguous.get()
    }

    pub(crate) fn position(&self, at: usize) -> usize {
        self.locate(at, true, false)
    }

    pub(crate) fn project(&self, range: &mut Range<usize>) {
        *range = self.position(range.start)..self.position(range.end);
    }

    /// Map a span whose ends a token start or end fixes, so neither end can
    /// stand for the start or end of a line.
    pub(crate) fn project_tokens(&self, range: &mut Range<usize>) {
        *range = self.locate(range.start, false, false)..self.locate(range.end, false, false);
    }

    pub(crate) fn project_drawing_window(&self, range: &mut Range<usize>) {
        *range = self.position(range.start)..self.locate(range.end, true, true);
    }

    fn locate(&self, at: usize, lines: bool, include_insertions: bool) -> usize {
        let i = completed_edits(&self.runs, self.cursor.get(), at);
        self.cursor.set(i);
        if let Some((old, new)) = self.runs.get(i)
            && (old.start < at || old.start == at && lines && self.edges[i].0)
        {
            self.ambiguous.set(true);
            return new.start;
        }
        // New space between two characters separates an end from a start
        // that shared this position.
        if i > 0
            && self.runs[i - 1].0.end == at
            && (lines && self.edges[i - 1].1
                || !include_insertions && self.runs[i - 1].0.is_empty())
        {
            self.ambiguous.set(true);
        }
        match i.checked_sub(1).map(|i| &self.runs[i]) {
            Some((old, new)) => new.end + (at - old.end),
            None => at,
        }
    }
}

impl SourceDocument {
    pub(crate) fn new(source: &str) -> Self {
        Self::from_shared(Arc::new(source.to_owned()))
    }

    pub(crate) fn from_shared(text: Arc<String>) -> Self {
        Self {
            snapshot: Arc::new(SourceSnapshot {
                text,
                caret: OnceLock::new(),
                custom: OnceLock::new(),
                revision: OnceLock::new(),
                newlines: OnceLock::new(),
            }),
            engine: EngineProfile::Auto,
            characters: None,
            translated: Arc::new(OnceLock::new()),
        }
    }

    pub(crate) fn with_engine(mut self, engine: EngineProfile) -> Self {
        if self.engine != engine {
            self.engine = engine;
            if self.translated.get().is_some() || Arc::strong_count(&self.translated) > 1 {
                self.translated = Arc::new(OnceLock::new());
            }
        }
        self
    }

    pub(crate) const fn engine(&self) -> EngineProfile {
        self.engine
    }

    pub(crate) fn with_reader(self, config: &crate::Config) -> Self {
        let syntax = &config.syntax;
        let mut document = self.with_engine(config.project.engine);
        if document.characters.is_some() || !syntax.verb_reader_events.is_empty() {
            let next = CharacterMap::resolve(&document, syntax);
            if next.is_some() || document.characters.is_some() {
                document.characters = next.map(Arc::new);
                document.translated = Arc::new(OnceLock::new());
            }
        }
        document
    }

    pub(crate) const fn has_inherited_characters(&self) -> bool {
        self.characters.is_some()
    }

    pub(crate) fn uncertain_lines(&self) -> &[Range<usize>] {
        self.characters
            .as_ref()
            .map_or(&[], |map| map.unresolved.as_slice())
    }

    fn first_caret(&self) -> Option<usize> {
        *self
            .snapshot
            .caret
            .get_or_init(|| CARETS.find(self.as_bytes()))
    }

    pub(crate) fn has_carets(&self) -> bool {
        self.first_caret().is_some()
    }

    pub(crate) fn custom_superscript(&self) -> bool {
        *self
            .snapshot
            .custom
            .get_or_init(|| crate::syntax::has_custom_superscript(self))
            || self
                .characters
                .as_ref()
                .is_some_and(|map| !map.markers.is_empty() || !map.unresolved.is_empty())
    }

    pub(crate) fn revision(&self) -> SourceRevision {
        *self
            .snapshot
            .revision
            .get_or_init(|| SourceRevision::new(self.as_str()))
    }

    pub(crate) fn shared_text(&self) -> &Arc<String> {
        &self.snapshot.text
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.snapshot.text
    }

    pub(crate) fn analysis_text(&self) -> &str {
        self.analysis_buffer().as_str()
    }

    pub(crate) fn analysis_buffer(&self) -> &Arc<String> {
        let Some(translated) = self.translated_source() else {
            return self.shared_text();
        };
        translated.text.get_or_init(|| {
            let size = translated.events.last().map_or(self.len(), |last| {
                last.analysis().end + (self.len() - last.source.end)
            });
            let mut text = String::with_capacity(size);
            let mut cursor = 0;
            for event in translated.events.iter() {
                text.push_str(&self[cursor..event.source.start]);
                text.push(event.value);
                cursor = event.source.end;
            }
            text.push_str(&self[cursor..]);
            Arc::new(text)
        })
    }

    pub(crate) fn translation_in(&self, span: Range<usize>) -> bool {
        let Some(fragment) = self.get(span.clone()) else {
            return true;
        };
        if self.has_carets() && CARETS.find(fragment.as_bytes()).is_some() {
            return true;
        }
        if !self.custom_superscript() {
            return false;
        }
        let events = self.translated_ranges();
        let index = events.partition_point(|event| event.source.end <= span.start);
        events
            .get(index)
            .is_some_and(|event| event.source.start < span.end)
            || crate::syntax::overlaps(&span, self.uncertain_lines())
            || self.characters.as_ref().is_some_and(|map| {
                let index = map
                    .markers
                    .partition_point(|marker| marker.start + 2 <= span.start);
                map.markers
                    .get(index)
                    .is_some_and(|marker| marker.start < span.end)
            })
    }

    pub(crate) fn with_literal_sequences(mut self, literals: &[Range<usize>]) -> Self {
        if literals.is_empty() {
            return self;
        }
        let events = self.translated_ranges();
        let mut skip = literals.iter().peekable();
        let mut kept = Vec::with_capacity(events.len().saturating_sub(literals.len()));
        let mut restored = 0;
        for event in events {
            if skip.next_if(|span| *span == &event.source).is_some() {
                restored += event.source.len() - event.value.len_utf8();
            } else {
                kept.push(Translation {
                    start: event.start + restored,
                    ..event.clone()
                });
            }
        }
        if skip.next().is_some() {
            return self.with_reader_sequences(literals, &[]);
        }
        self.translated = Arc::new(OnceLock::from(TranslatedSource::from_events(kept)));
        self
    }

    pub(crate) fn with_reader_sequences(
        mut self,
        literals: &[Range<usize>],
        markers: &[Range<usize>],
    ) -> Self {
        if !literals.is_empty() || !markers.is_empty() {
            self.translated = Arc::new(OnceLock::from(self.translate(literals, markers)));
        }
        self
    }

    pub(crate) fn translated_ranges(&self) -> &[Translation] {
        self.translated_source()
            .map_or(&[], |translated| &translated.events)
    }

    pub(crate) fn shared_translations(&self) -> Arc<[Translation]> {
        self.translated_source()
            .map_or_else(Arc::default, |translated| Arc::clone(&translated.events))
    }

    pub(crate) fn project_whitespace(
        &self,
        mut next: Self,
        edits: &WhitespaceEdits,
        protected: &[Range<usize>],
    ) -> Option<Self> {
        if self.has_inherited_characters() || self.custom_superscript() || next.custom_superscript()
        {
            return None;
        }
        next = next.with_engine(self.engine);
        if !self.has_carets() {
            return (!next.has_carets()).then_some(next);
        }
        if self.engine.resolve(self) != self.engine.resolve(&next)
            || CharacterScopes::has_assignment(self)
            || CharacterScopes::has_assignment(&next)
            || edits.runs.iter().any(|(_, new)| {
                new.is_empty()
                    && new.start > 0
                    && next.as_bytes().get(new.start - 1..=new.start) == Some(b"^^")
            })
        {
            return None;
        }
        let events = self.translated_ranges();
        if events.is_empty() {
            if crate::syntax::has_exposed_carets(self, protected) {
                return None;
            }
            next.translated = Arc::new(OnceLock::from(None));
            return Some(next);
        }
        let mut candidates = CARETS.find_iter(self.as_bytes()).peekable();
        let mut relocated = Vec::with_capacity(events.len());
        let mut checked = 0;
        let mut changes = edits.runs.iter().peekable();
        for event in events {
            if !event.value.is_ascii_alphanumeric() || candidates.next()? != event.source.start {
                return None;
            }
            while candidates.next_if(|&at| at < event.source.end).is_some() {}
            if event.source.start >= checked {
                let begin = crate::syntax::line_start(self, event.source.start);
                checked = crate::syntax::line_end(self, event.source.start);
                while changes.next_if(|(range, _)| range.end < begin).is_some() {}
                if changes
                    .peek()
                    .is_some_and(|(range, _)| range.start <= checked)
                    || self[begin..checked].contains(['\\', '%', '{', '}', '$'])
                {
                    return None;
                }
            }
            let start = edits.position(event.source.start);
            let source = start..start + event.source.len();
            if next.get(source.clone())? != &self[event.source.clone()] {
                return None;
            }
            relocated.push(Translation {
                source,
                start: start.checked_sub(event.source.start - event.start)?,
                value: event.value,
            });
        }
        if candidates.next().is_some() || edits.ambiguous() {
            return None;
        }
        next.translated = Arc::new(OnceLock::from(Some(TranslatedSource {
            events: relocated.into(),
            text: OnceLock::new(),
        })));
        Some(next)
    }

    pub(crate) fn to_source_range(&self, range: Range<usize>) -> Option<Range<usize>> {
        if range.start > range.end {
            return None;
        }
        Some(self.to_source_offset(range.start)?..self.to_source_offset(range.end)?)
    }

    /// Map a raw source range outward so no source bytes are omitted.
    pub(crate) fn to_analysis_range(&self, range: Range<usize>) -> Option<Range<usize>> {
        if range.start > range.end
            || range.end > self.snapshot.text.len()
            || !self.snapshot.text.is_char_boundary(range.start)
            || !self.snapshot.text.is_char_boundary(range.end)
        {
            return None;
        }
        let events = self.translated_ranges();
        let map = |offset, round_up| {
            let last = events.partition_point(|event| event.source.start < offset);
            let Some(event) = events[..last].last() else {
                return offset;
            };
            if offset >= event.source.end {
                event.analysis().end + (offset - event.source.end)
            } else if round_up {
                event.analysis().end
            } else {
                event.start
            }
        };
        Some(map(range.start, false)..map(range.end, true))
    }

    pub(crate) fn to_source_offset(&self, offset: usize) -> Option<usize> {
        if offset > self.len() {
            return None;
        }
        let events = self.translated_ranges();
        let last = events.partition_point(|event| event.start < offset);
        let mapped = if let Some(event) = events[..last].last() {
            event
                .source
                .end
                .checked_add(offset.checked_sub(event.analysis().end)?)?
        } else {
            offset
        };
        self.is_char_boundary(mapped).then_some(mapped)
    }

    pub(crate) fn matches(&self, source: &str) -> bool {
        if self.snapshot.text.as_ptr() == source.as_ptr()
            && self.snapshot.text.len() == source.len()
        {
            return true;
        }
        self.snapshot.text.as_str() == source
    }

    pub(crate) fn newlines(&self) -> &[usize] {
        self.snapshot
            .newlines
            .get_or_init(|| memchr::memchr_iter(b'\n', self.snapshot.text.as_bytes()).collect())
    }

    pub(crate) fn line_range(&self, line: usize) -> Option<Range<usize>> {
        let newlines = self.newlines();
        let start = match line.checked_sub(1) {
            Some(previous) => newlines.get(previous)? + 1,
            None => 0,
        };
        (start < self.snapshot.text.len()).then(|| {
            start
                ..newlines
                    .get(line)
                    .map_or(self.snapshot.text.len(), |at| at + 1)
        })
    }

    pub(crate) fn lines(&self) -> impl Iterator<Item = (usize, &str)> {
        (0..).map_while(|line| {
            self.line_range(line)
                .map(|range| (range.start, &self.snapshot.text[range]))
        })
    }

    fn translated_source(&self) -> Option<&TranslatedSource> {
        self.translated
            .get_or_init(|| self.translate(&[], &[]))
            .as_ref()
    }

    fn translate(
        &self,
        literals: &[Range<usize>],
        markers: &[Range<usize>],
    ) -> Option<TranslatedSource> {
        let source = self.as_str();
        let mut caret = self.first_caret().unwrap_or(source.len());
        let mut combined;
        let markers = if let Some(map) = &self.characters
            && !map.markers.is_empty()
        {
            if markers.is_empty() {
                map.markers.as_slice()
            } else {
                combined = map.markers.clone();
                combined.extend_from_slice(markers);
                combined.sort_unstable_by_key(|span| span.start);
                &combined
            }
        } else {
            markers
        };
        if caret == source.len() && markers.is_empty() {
            return None;
        }
        let next_pair = |at: usize| {
            CARETS
                .find(&source.as_bytes()[at..])
                .map_or(source.len(), |offset| at + offset)
        };
        let mut custom = markers.iter().peekable();
        let mut disabled = self
            .characters
            .iter()
            .flat_map(|map| &map.literals)
            .peekable();
        let mut cursor = 0;
        let engine = self.engine.resolve(source);
        let endlines = std::cell::OnceCell::new();
        let mut events = Vec::new();
        let mut removed = 0;
        let mut literal = literals.iter().peekable();
        loop {
            while custom.peek().is_some_and(|range| range.start < cursor) {
                custom.next();
            }
            if caret < cursor {
                caret = next_pair(cursor);
            }
            let boundary = if let Some(range) = custom.peek().filter(|range| range.start < caret) {
                cursor = range.start;
                range.end
            } else if caret < source.len() {
                cursor = caret;
                while disabled.next_if(|span| span.end <= cursor).is_some() {}
                if let Some(span) = disabled.peek().filter(|span| span.start <= cursor) {
                    caret = next_pair(span.end);
                    continue;
                }
                disabled.peek().map_or(source.len(), |span| span.start)
            } else {
                break;
            };
            while literal.peek().is_some_and(|range| range.end <= cursor) {
                literal.next();
            }
            let limit = literal
                .peek()
                .map_or(boundary, |range| range.start.min(boundary));
            if cursor >= limit {
                cursor = literal.next()?.end;
            } else if cursor + 2 > limit {
                cursor = limit;
            } else {
                let endline = || {
                    self.characters.as_ref().map_or_else(
                        || endlines.get_or_init(|| Endline::new(source)).at(cursor),
                        |map| map.endline(cursor),
                    )
                };
                match read_sequence(source, cursor, limit, engine, endline) {
                    Ok((value, end)) => {
                        events.push(Translation {
                            source: cursor..end,
                            start: cursor - removed,
                            value,
                        });
                        removed += end - cursor - value.len_utf8();
                        cursor = end;
                    }
                    Err(end) => cursor = end,
                }
            }
        }
        TranslatedSource::from_events(events)
    }
}

impl TranslatedSource {
    fn from_events(events: Vec<Translation>) -> Option<Self> {
        (!events.is_empty()).then(|| Self {
            events: events.into(),
            text: OnceLock::new(),
        })
    }
}

impl Deref for SourceDocument {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}
