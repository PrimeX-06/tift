//! Lossless token partitions over an immutable source snapshot.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::{Deref, Range};
use std::sync::Arc;

use crate::source_document::SourceDocument;
use crate::syntax;

/// The lexical category of an original source span, including opaque and invalid input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceTokenKind {
    /// A backslash and its control word or symbol, or a lone trailing backslash.
    Control,
    /// A literal `{` outside a control sequence or protected interval.
    OpenGroup,
    /// A literal `}` outside a control sequence or protected interval.
    CloseGroup,
    /// A run of ASCII spaces and tabs.
    Space,
    /// A CR, LF, or CRLF line ending; CRLF occupies one token.
    Newline,
    /// A percent sign and the following bytes up to, but excluding, the next LF.
    Comment,
    /// Ordinary source bytes; an equals sign forms a text token of its own.
    Text,
    /// Bytes covered by a protection range and preserved without tokenizing its contents.
    Opaque,
    /// An invalid UTF-8 byte sequence retained by the byte-source parser.
    Invalid,
}

/// A lexical token located by a half-open range in the original bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceToken {
    /// The lexical category assigned to this span.
    pub kind: SourceTokenKind,
    /// Half-open byte range of the token's original spelling.
    pub span: Range<usize>,
}

const PAGE: usize = 1024;

#[derive(Clone, Copy)]
struct LocalToken {
    start: u16,
    len: u8,
    kind: SourceTokenKind,
}

impl LocalToken {
    fn expand(self, origin: usize) -> SourceToken {
        let start = origin + usize::from(self.start);
        SourceToken {
            kind: self.kind,
            span: start..start + usize::from(self.len),
        }
    }
}

enum TokenPage {
    Local {
        origin: usize,
        entries: Vec<LocalToken>,
    },
    Wide(Vec<SourceToken>),
}

impl TokenPage {
    const fn bytes(&self) -> usize {
        match self {
            Self::Local { entries, .. } => entries.capacity() * size_of::<LocalToken>(),
            Self::Wide(entries) => entries.capacity() * size_of::<SourceToken>(),
        }
    }

    fn at(&self, index: usize) -> SourceToken {
        match self {
            Self::Local { origin, entries } => entries[index].expand(*origin),
            Self::Wide(entries) => entries[index].clone(),
        }
    }
}

#[derive(Default)]
pub struct TokenPages {
    pages: std::collections::VecDeque<TokenPage>,
    head: usize,
    len: usize,
    bytes: usize,
    pub(crate) work: TokenStorageWork,
}

impl TokenPages {
    pub(crate) const fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn capacity_bytes(&self) -> usize {
        self.bytes + self.pages.capacity() * size_of::<TokenPage>()
    }

    fn at(&self, index: usize) -> SourceToken {
        let position = self.head + index;
        self.pages[position / PAGE].at(position % PAGE)
    }

    pub(crate) fn push(&mut self, token: &SourceToken) {
        if self.head + self.len == self.pages.len() * PAGE {
            let page = TokenPage::Local {
                origin: token.span.start,
                entries: Vec::with_capacity(PAGE),
            };
            self.bytes += page.bytes();
            self.pages.push_back(page);
            self.work.resizes += 1;
            self.work.resize_bound = self.work.resize_bound.max(self.capacity_bytes());
        }
        let page = self.pages.back_mut().expect("allocated token page");
        self.len += 1;
        match page {
            TokenPage::Wide(entries) => entries.push(token.clone()),
            TokenPage::Local { origin, entries } => {
                if let Some(start) = token
                    .span
                    .start
                    .checked_sub(*origin)
                    .and_then(|offset| u16::try_from(offset).ok())
                    && let Ok(len) = u8::try_from(token.span.len())
                {
                    entries.push(LocalToken {
                        start,
                        len,
                        kind: token.kind,
                    });
                    return;
                }
                let mut wide = Vec::with_capacity(PAGE);
                wide.extend(entries.iter().map(|entry| entry.expand(*origin)));
                wide.push(token.clone());
                let old_bytes = entries.capacity() * size_of::<LocalToken>();
                self.work.resizes += 1;
                self.work.relocations += usize::from(!entries.is_empty());
                self.work.copied_bytes += entries.len() * size_of::<SourceToken>();
                *page = TokenPage::Wide(wide);
                self.bytes = self.bytes - old_bytes + page.bytes();
                self.work.resize_bound = self
                    .work
                    .resize_bound
                    .max(self.capacity_bytes() + old_bytes);
            }
        }
    }

    pub(crate) fn retire(&mut self, count: usize) {
        self.len -= count;
        self.head += count;
        for page in self.pages.drain(..self.head / PAGE) {
            self.bytes -= page.bytes();
            self.work.retired_bytes += page.bytes();
        }
        self.head %= PAGE;
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.len = len;
        let end = self.head + len;
        for page in self.pages.drain(end.div_ceil(PAGE)..) {
            self.bytes -= page.bytes();
        }
        let remain = end % PAGE;
        if remain != 0 {
            match self.pages.back_mut().expect("retained token page") {
                TokenPage::Local { entries, .. } => entries.truncate(remain),
                TokenPage::Wide(entries) => entries.truncate(remain),
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum TokenView<'a> {
    Slice(&'a [SourceToken]),
    Pages(&'a TokenPages),
}

impl TokenView<'_> {
    pub(crate) const fn len(self) -> usize {
        match self {
            Self::Slice(tokens) => tokens.len(),
            Self::Pages(pages) => pages.len(),
        }
    }

    pub(crate) fn at(self, index: usize) -> SourceToken {
        match self {
            Self::Slice(tokens) => tokens[index].clone(),
            Self::Pages(pages) => pages.at(index),
        }
    }

    pub(crate) fn get(self, index: usize) -> Option<SourceToken> {
        (index < self.len()).then(|| self.at(index))
    }

    pub(crate) fn last(self) -> Option<SourceToken> {
        Some(self.at(self.len().checked_sub(1)?))
    }

    pub(crate) fn iter_from(
        self,
        first: usize,
    ) -> impl DoubleEndedIterator<Item = SourceToken> + ExactSizeIterator {
        (first..self.len()).map(move |index| self.at(index))
    }

    pub(crate) fn reader_candidates(
        self,
        first: usize,
        mut visit: impl FnMut(usize, &SourceToken),
    ) {
        let candidate = |kind| matches!(kind, SourceTokenKind::Control | SourceTokenKind::Opaque);
        match self {
            Self::Slice(tokens) => {
                for (index, token) in tokens.iter().enumerate().skip(first) {
                    if candidate(token.kind) {
                        visit(index, token);
                    }
                }
            }
            Self::Pages(store) => {
                let position = store.head + first;
                let mut skip = position % PAGE;
                let mut index = first;
                for page in store.pages.range(position / PAGE..) {
                    match page {
                        TokenPage::Local { origin, entries } => {
                            for entry in &entries[skip..] {
                                if candidate(entry.kind) {
                                    visit(index, &entry.expand(*origin));
                                }
                                index += 1;
                            }
                        }
                        TokenPage::Wide(entries) => {
                            for token in &entries[skip..] {
                                if candidate(token.kind) {
                                    visit(index, token);
                                }
                                index += 1;
                            }
                        }
                    }
                    skip = 0;
                }
            }
        }
    }

    pub(crate) fn partition_point(self, before: impl Fn(&SourceToken) -> bool) -> usize {
        match self {
            Self::Slice(tokens) => tokens.partition_point(before),
            Self::Pages(_) => self.lower_bound(0..self.len(), before),
        }
    }

    pub(crate) fn lower_bound(
        self,
        range: Range<usize>,
        before: impl Fn(&SourceToken) -> bool,
    ) -> usize {
        let mut left = range.start;
        let mut right = range.end;
        while left < right {
            let mid = left + (right - left) / 2;
            if before(&self.at(mid)) {
                left = mid + 1;
            } else {
                right = mid;
            }
        }
        left
    }
}

/// Caches matched brace pairs as the indexed token prefix grows.
#[derive(Default)]
pub struct PrefixGroupPairs {
    scanned: usize,
    open: Vec<usize>,
    pairs: HashMap<usize, usize>,
}

fn short_group_close(tokens: TokenView<'_>, start: usize) -> Option<usize> {
    if tokens.get(start)?.kind != SourceTokenKind::OpenGroup {
        return None;
    }
    let mut depth = 1;
    for (offset, token) in tokens.iter_from(start + 1).take(64).enumerate() {
        match token.kind {
            SourceTokenKind::OpenGroup => depth += 1,
            SourceTokenKind::CloseGroup => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + 1 + offset);
                }
            }
            _ => (),
        }
    }
    None
}

impl PrefixGroupPairs {
    pub(crate) fn retain_prefix(&mut self, keep: usize) {
        if self.scanned > keep {
            self.scanned = 0;
            self.open.clear();
            self.pairs.clear();
        }
    }

    pub(crate) fn closing_group(&mut self, tokens: TokenView<'_>, start: usize) -> Option<usize> {
        if tokens.get(start)?.kind != SourceTokenKind::OpenGroup {
            return None;
        }
        if start < self.scanned
            && let Some(&end) = self.pairs.get(&start)
        {
            return Some(end);
        }
        if let Some(end) = short_group_close(tokens, start) {
            return Some(end);
        }
        for index in self.scanned..tokens.len() {
            let token = tokens.at(index);
            match token.kind {
                SourceTokenKind::OpenGroup => self.open.push(index),
                SourceTokenKind::CloseGroup => {
                    if let Some(open) = self.open.pop() {
                        self.pairs.insert(open, index);
                        if open == start {
                            self.scanned = index + 1;
                            return Some(index);
                        }
                    }
                }
                _ => (),
            }
        }
        self.scanned = tokens.len();
        None
    }
}

/// One token in TeX's character-translated input, with its exact raw spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedToken {
    /// The category recognized in the translated analysis text.
    pub kind: SourceTokenKind,
    /// Half-open byte range in the text seen by the analysis reader.
    pub analysis: Range<usize>,
    /// Corresponding byte range in the original input, including any encoded spelling.
    pub source: Range<usize>,
}

impl SourceToken {
    pub(crate) fn control<'a>(&self, source: &'a str) -> Option<(&'a str, usize)> {
        (self.kind == SourceTokenKind::Control && self.span.len() > 1)
            .then(|| (&source[self.span.start + 1..self.span.end], self.span.end))
    }
}

/// The protection reader drives raw tokenization up to its current source
/// position. Later passes can rewind their cursor over the buffered prefix.
pub struct RawTokenStream<'a> {
    reader: SourceTokens<'a>,
    tokens: Cow<'a, [SourceToken]>,
}

impl<'a> RawTokenStream<'a> {
    pub(crate) fn new(source: &'a str, previous: Option<LexicalIndex>) -> Self {
        let mut reader = SourceTokens::new(source, &[]);
        let tokens = previous.map_or_else(Vec::new, |index| {
            reader.position = source.len();
            index.into_tokens()
        });
        Self {
            reader,
            tokens: Cow::Owned(tokens),
        }
    }

    pub(crate) const fn buffered(source: &'a str, tokens: &'a [SourceToken]) -> Self {
        let mut reader = SourceTokens::new(source, &[]);
        reader.position = source.len();
        Self {
            reader,
            tokens: Cow::Borrowed(tokens),
        }
    }

    pub(crate) fn cursor_at(&self, at: usize) -> usize {
        self.tokens.partition_point(|token| token.span.end <= at)
    }

    pub(crate) fn control_at(&mut self, at: usize, cursor: &mut usize) -> Option<(&'a str, usize)> {
        while self.reader.position <= at {
            let token = self.reader.next()?;
            self.tokens.to_mut().push(token);
        }
        while self
            .tokens
            .get(*cursor)
            .is_some_and(|token| token.span.end <= at)
        {
            *cursor += 1;
        }
        self.tokens
            .get(*cursor)
            .filter(|token| token.span.start == at)
            .and_then(|token| token.control(self.reader.source))
    }

    pub(crate) fn partition(&self) -> &[SourceToken] {
        &self.tokens
    }

    pub(crate) fn complete(&mut self) -> &[SourceToken] {
        if self
            .tokens
            .first()
            .is_some_and(|token| token.span.start != 0)
        {
            self.tokens = Cow::Owned(SourceTokens::new(self.reader.source, &[]).collect());
            self.reader.position = self.reader.source.len();
        }
        if self.reader.position < self.reader.source.len() {
            self.tokens.to_mut().extend(self.reader.by_ref());
        }
        &self.tokens
    }

    pub(crate) fn finish(mut self) -> LexicalIndex {
        self.complete();
        LexicalIndex {
            tokens: self.tokens.into_owned(),
            protected: Box::default(),
        }
    }
}

/// Reusable token partition consumed by the source model and parsing readers.
#[derive(Debug, Clone)]
pub struct LexicalIndex {
    tokens: Vec<SourceToken>,
    protected: Box<[Range<usize>]>,
}

impl LexicalIndex {
    pub(crate) fn new(source: &str, protected: &[Range<usize>]) -> Self {
        Self {
            tokens: SourceTokens::new(source, protected).collect(),
            protected: protected.into(),
        }
    }

    /// Apply reader protection to the existing raw partition. A boundary
    /// inside a raw token (for example a verb delimiter inside a raw comment)
    /// restarts the ordinary lexer until its start agrees with the partition.
    pub(crate) fn with_protection(self, source: &str, ranges: &[Range<usize>]) -> Self {
        if ranges.is_empty() {
            return self;
        }
        let mut tokens = Vec::with_capacity(self.tokens.len());
        project_tail(source, ranges, &self.tokens, 0, |slice| {
            tokens.extend_from_slice(slice);
        });
        Self {
            tokens,
            protected: ranges.into(),
        }
    }

    /// Copy complete tokens on each side of the edit. Restart from the token
    /// touching the first changed byte, since a command, comment, space run or
    /// CRLF can consume text appended at its end.
    pub(crate) fn relex(&self, old: &str, new: &str, protected: &[Range<usize>]) -> Self {
        self.relex_with_change(old, new, protected, None)
    }

    pub(crate) fn relex_with_change(
        &self,
        old: &str,
        new: &str,
        protected: &[Range<usize>],
        change: Option<&crate::source_document::SourceChange>,
    ) -> Self {
        let (prefix, suffix) = self.reusable_bytes_for_change(old, new, protected, change);
        if prefix == 0 && suffix == 0 {
            return Self::new(new, protected);
        }
        let first = self.tokens.partition_point(|token| token.span.end < prefix);
        let mut tokens = Vec::with_capacity(self.tokens.len().min(new.len()));
        tokens.extend_from_slice(&self.tokens[..first]);
        let last = self.relex_run(
            new,
            protected,
            first,
            old.len() - suffix,
            new.len() - suffix,
            &mut tokens,
        );
        tokens.extend(self.tokens[last..].iter().cloned());
        Self::relocate_tail(
            &mut tokens,
            self.tokens.len() - last,
            old.len() - suffix,
            new.len() - suffix,
        );
        Self {
            tokens,
            protected: protected.into(),
        }
    }

    pub(crate) fn advance(
        &mut self,
        old: &str,
        new: &str,
        protected: Vec<Range<usize>>,
        change: Option<&crate::source_document::SourceChange>,
    ) {
        let (prefix, suffix) = self.reusable_bytes_for_change(old, new, &protected, change);
        if prefix == 0 && suffix == 0 {
            self.tokens.clear();
            self.tokens.extend(SourceTokens::new(new, &protected));
        } else {
            let first = self.tokens.partition_point(|token| token.span.end < prefix);
            let mut replacement = Vec::new();
            let old_tail = old.len() - suffix;
            let new_tail = new.len() - suffix;
            let last = self.relex_run(new, &protected, first, old_tail, new_tail, &mut replacement);
            let tail_len = self.tokens.len() - last;
            self.tokens.splice(first..last, replacement);
            Self::relocate_tail(&mut self.tokens, tail_len, old_tail, new_tail);
        }
        self.protected = protected.into_boxed_slice();
    }

    fn reusable_bytes_for_change(
        &self,
        old: &str,
        new: &str,
        protected: &[Range<usize>],
        change: Option<&crate::source_document::SourceChange>,
    ) -> (usize, usize) {
        let mut prefix = change.map_or_else(
            || {
                old.bytes()
                    .zip(new.bytes())
                    .position(|(a, b)| a != b)
                    .unwrap_or_else(|| old.len().min(new.len()))
            },
            |change| change.old.start,
        );
        let same_ranges = self
            .protected
            .iter()
            .zip(protected)
            .take_while(|(a, b)| a == b)
            .count();
        for next in [self.protected.get(same_ranges), protected.get(same_ranges)]
            .into_iter()
            .flatten()
        {
            prefix = prefix.min(next.start);
        }
        // Two Unicode scalars can start with the same byte while only one
        // continues a control word. Restart before that whole scalar.
        prefix = old.floor_char_boundary(prefix);
        let mut suffix = change.map_or_else(
            || {
                old.as_bytes()[prefix..]
                    .iter()
                    .rev()
                    .zip(new.as_bytes()[prefix..].iter().rev())
                    .take_while(|(a, b)| a == b)
                    .count()
            },
            |change| old.len() - change.old.end,
        );
        // A shifted protection interval agrees only when both boundaries
        // have the same distance from the end of their respective source.
        let old_ranges = &self.protected;
        let aligned_ranges = old_ranges
            .iter()
            .rev()
            .zip(protected.iter().rev())
            .take_while(|(a, b)| {
                old.len() - a.end == new.len() - b.end && old.len() - a.start == new.len() - b.start
            })
            .count();
        if let Some(range) = old_ranges.iter().rev().nth(aligned_ranges) {
            suffix = suffix.min(old.len() - range.end);
        }
        if let Some(range) = protected.iter().rev().nth(aligned_ranges) {
            suffix = suffix.min(new.len() - range.end);
        }
        (prefix, suffix)
    }

    fn relex_run(
        &self,
        new: &str,
        protected: &[Range<usize>],
        first: usize,
        old_tail: usize,
        new_tail: usize,
        tokens: &mut Vec<SourceToken>,
    ) -> usize {
        let restart = self.tokens.get(first).map_or(0, |token| token.span.start);
        let mut reader = SourceTokens {
            source: new,
            ranges: protected,
            position: restart,
            protected_index: protected.partition_point(|range| range.end <= restart),
        };
        let mut next_old = self
            .tokens
            .partition_point(|token| token.span.start < old_tail);
        while reader.position < new.len() {
            if reader.position >= new_tail {
                let aligned = old_tail + (reader.position - new_tail);
                while self
                    .tokens
                    .get(next_old)
                    .is_some_and(|t| t.span.start < aligned)
                {
                    next_old += 1;
                }
                if self
                    .tokens
                    .get(next_old)
                    .is_some_and(|t| t.span.start == aligned)
                {
                    return next_old;
                }
            }
            tokens.push(reader.next().expect("remaining source"));
        }
        self.tokens.len()
    }

    fn relocate_tail(
        tokens: &mut [SourceToken],
        tail_len: usize,
        old_tail: usize,
        new_tail: usize,
    ) {
        if old_tail != new_tail {
            let first = tokens.len() - tail_len;
            for token in &mut tokens[first..] {
                token.span = new_tail + (token.span.start - old_tail)
                    ..new_tail + (token.span.end - old_tail);
            }
        }
    }

    pub(crate) fn as_slice(&self) -> &[SourceToken] {
        &self.tokens
    }

    pub(crate) fn relex_whitespace(
        &self,
        old: &str,
        new: &str,
        protected: &[Range<usize>],
        edits: &crate::source_document::WhitespaceEdits,
    ) -> Self {
        let mut reader = SourceTokens::new(new, protected);
        let mut tokens = Vec::with_capacity(self.tokens.len());
        let (mut old_base, mut new_base) = (0, 0);
        let mut first = 0;
        let tail = (old.len()..old.len(), new.len()..new.len());
        for (before, after) in edits.runs.iter().chain(std::iter::once(&tail)) {
            while reader.position < after.start {
                if reader.position >= new_base {
                    let aligned = old_base + (reader.position - new_base);
                    first += covered_tokens(&self.tokens[first..], aligned);
                    if self
                        .tokens
                        .get(first)
                        .is_some_and(|token| token.span.start == aligned)
                    {
                        let count =
                            covered_tokens(&self.tokens[first..], before.start.saturating_sub(1));
                        let retained = &self.tokens[first..first + count];
                        if let Some(last) = retained.last() {
                            first += count;
                            if old_base == new_base {
                                tokens.extend_from_slice(retained);
                            } else {
                                tokens.extend(retained.iter().map(|token| SourceToken {
                                    kind: token.kind,
                                    span: new_base + (token.span.start - old_base)
                                        ..new_base + (token.span.end - old_base),
                                }));
                            }
                            reader.position = new_base + (last.span.end - old_base);
                            continue;
                        }
                    }
                }
                tokens.push(reader.next().expect("remaining whitespace edit window"));
            }
            old_base = before.end;
            new_base = after.end;
        }
        debug_assert_eq!(
            tokens,
            SourceTokens::new(new, protected).collect::<Vec<_>>()
        );
        Self {
            tokens,
            protected: protected.into(),
        }
    }

    pub(crate) fn protected_ranges(&self) -> &[Range<usize>] {
        &self.protected
    }

    pub(crate) fn into_tokens(self) -> Vec<SourceToken> {
        self.tokens
    }
}

fn covered_tokens(tokens: &[SourceToken], through: usize) -> usize {
    if tokens.first().is_none_or(|token| token.span.end > through) {
        return 0;
    }
    if tokens.last().is_some_and(|token| token.span.end <= through) {
        return tokens.len();
    }
    let mut bound = 1;
    while bound < tokens.len() && tokens[bound].span.end <= through {
        bound = bound.saturating_mul(2);
    }
    let start = bound / 2 + 1;
    start
        + tokens[start..bound.min(tokens.len())].partition_point(|token| token.span.end <= through)
}

pub fn project_tail(
    source: &str,
    ranges: &[Range<usize>],
    raw: &[SourceToken],
    position: usize,
    mut emit: impl FnMut(&[SourceToken]),
) {
    let mut reader = SourceTokens {
        source,
        ranges,
        position,
        protected_index: ranges.partition_point(|range| range.end <= position),
    };
    let mut raw_index = raw.partition_point(|token| token.span.end <= position);
    let buffered = raw
        .get(raw_index)
        .map_or(source.len(), |token| token.span.start);
    if buffered.saturating_sub(position) >= 4096 {
        let mut batch = Vec::with_capacity(512);
        while reader.position < buffered {
            batch.push(reader.next().expect("remaining source"));
            if batch.len() == 512 {
                emit(&batch);
                batch.clear();
            }
        }
        if !batch.is_empty() {
            emit(&batch);
        }
    }
    while reader.position < source.len() {
        let pos = reader.position;
        raw_index += covered_tokens(&raw[raw_index..], pos);
        while ranges
            .get(reader.protected_index)
            .is_some_and(|range| range.end <= pos)
        {
            reader.protected_index += 1;
        }
        let limit = ranges
            .get(reader.protected_index)
            .map_or(source.len(), |range| range.start);
        let count = if raw
            .get(raw_index)
            .is_some_and(|token| token.span.start == pos)
        {
            covered_tokens(&raw[raw_index..], limit)
        } else {
            0
        };
        if count > 0 {
            emit(&raw[raw_index..raw_index + count]);
            raw_index += count;
            reader.position = raw[raw_index - 1].span.end;
        } else {
            emit(&[reader.next().expect("remaining source")]);
        }
    }
}

#[derive(Clone, Copy)]
pub struct DefinitionTokens<'a> {
    pub(crate) tokens: &'a [SourceToken],
    pub(crate) sites: Option<&'a [u32]>,
}

impl<'a> DefinitionTokens<'a> {
    pub(crate) const fn full(tokens: &'a [SourceToken]) -> Self {
        Self {
            tokens,
            sites: None,
        }
    }

    pub(crate) fn events_from(
        self,
        start: usize,
    ) -> impl DoubleEndedIterator<Item = &'a SourceToken> {
        let count = self.sites.map_or(self.tokens.len(), <[u32]>::len);
        let first = if start == 0 {
            0
        } else if let Some(sites) = self.sites {
            sites.partition_point(|&index| self.tokens[index as usize].span.start < start)
        } else {
            self.tokens
                .partition_point(|token| token.span.start < start)
        };
        (first..count).map(move |index| {
            let position = self.sites.map_or(index, |sites| sites[index] as usize);
            &self.tokens[position]
        })
    }
}

/// Reuses the token partition of a growing source while accounting for protection changes.
#[derive(Default)]
pub struct AppendProtectedTokens {
    tokens: Vec<SourceToken>,
    ranges: Vec<Range<usize>>,
}

impl AppendProtectedTokens {
    pub(crate) const fn reserved_bytes(&self) -> usize {
        self.tokens.capacity() * size_of::<SourceToken>()
            + self.ranges.capacity() * size_of::<Range<usize>>()
    }

    pub(crate) fn update(
        &mut self,
        source: &str,
        ranges: &[Range<usize>],
        raw: &[SourceToken],
    ) -> (&[SourceToken], usize, usize) {
        let end = self.tokens.last().map_or(0, |token| token.span.end);
        assert!(
            source.len() >= end,
            "project alias source must retain its prefix"
        );
        let common = self
            .ranges
            .iter()
            .zip(ranges)
            .take_while(|(old, new)| old == new)
            .count();
        let old = self.ranges.get(common);
        let new = ranges.get(common);
        if source.len() == end && old.is_none() && new.is_none() {
            return (&self.tokens, self.tokens.len(), 0);
        }
        let change = old
            .into_iter()
            .chain(new)
            .fold(end, |at, range| at.min(range.start));
        let mut keep = self
            .tokens
            .partition_point(|token| token.span.end <= change);
        if let Some(token) = self.tokens[..keep]
            .last()
            .filter(|token| token.span.end == change)
            && let Some(&next) = source.as_bytes().get(change)
            && match token.kind {
                SourceTokenKind::Control => token.span.len() == 1 || !text_delimiter(next),
                SourceTokenKind::Comment => next != b'\n',
                SourceTokenKind::Space => matches!(next, b' ' | b'\t'),
                SourceTokenKind::Text => {
                    source.as_bytes()[token.span.start] != b'=' && !text_delimiter(next)
                }
                SourceTokenKind::Newline => next == b'\n' && source.as_bytes()[change - 1] == b'\r',
                _ => false,
            }
        {
            keep -= 1;
        }
        self.tokens.truncate(keep);
        let position = self.tokens.last().map_or(0, |token| token.span.end);
        project_tail(source, ranges, raw, position, |part| {
            self.tokens.extend_from_slice(part);
        });
        self.ranges.truncate(common);
        self.ranges.extend_from_slice(&ranges[common..]);
        (&self.tokens, keep, source.len() - position)
    }
}

#[derive(Default)]
pub struct TokenStorageWork {
    pub(crate) resizes: usize,
    pub(crate) relocations: usize,
    pub(crate) copied_bytes: usize,
    pub(crate) retired_bytes: usize,
    pub(crate) resize_bound: usize,
}

impl TokenStorageWork {
    pub(crate) fn resize(&mut self, tokens: &mut Vec<SourceToken>, target: usize) {
        let capacity = tokens.capacity();
        let address = tokens.as_ptr();
        if target < capacity {
            tokens.shrink_to(target);
        } else {
            tokens.reserve_exact(target - tokens.len());
        }
        if tokens.capacity() == capacity {
            return;
        }
        self.resizes += 1;
        let relocated = capacity != 0 && address != tokens.as_ptr();
        if relocated {
            self.relocations += 1;
            self.copied_bytes += tokens.len() * size_of::<SourceToken>();
        }
        let bound = if relocated {
            capacity + tokens.capacity()
        } else {
            capacity.max(tokens.capacity())
        };
        self.resize_bound = self.resize_bound.max(bound * size_of::<SourceToken>());
    }

    pub(crate) fn retire(&mut self, tokens: &mut Vec<SourceToken>, count: usize) {
        tokens.drain(..count);
        self.retired_bytes += count * size_of::<SourceToken>();
        self.copied_bytes += tokens.len() * size_of::<SourceToken>();
    }
}

/// Tracks raw and projected tokens for append-only project export scans.
#[derive(Default)]
pub struct AppendLexicalIndex {
    raw: Vec<SourceToken>,
    shared: Option<(Arc<Vec<SourceToken>>, usize)>,
    pub(crate) storage_work: TokenStorageWork,
}

pub enum ReaderPositions<'a> {
    Indexed(&'a [SourceToken]),
    Streaming(SourceTokens<'a>),
}

impl<'a> ReaderPositions<'a> {
    pub(crate) fn new(source: &'a str, start: usize, raw: Option<&'a [SourceToken]>) -> Self {
        if let Some(all) = raw {
            let tail = &all[all.partition_point(|token| token.span.end <= start)..];
            if tail.first().is_some_and(|token| token.span.start == start)
                && tail
                    .last()
                    .is_some_and(|token| token.span.end == source.len())
            {
                return Self::Indexed(tail);
            }
        }
        let mut stream = SourceTokens::new(source, &[]);
        stream.position = start;
        Self::Streaming(stream)
    }

    pub(crate) fn next_before(&mut self, start: usize, limit: usize) -> Option<usize> {
        let candidate = |token: &SourceToken| {
            matches!(
                token.kind,
                SourceTokenKind::Control
                    | SourceTokenKind::Comment
                    | SourceTokenKind::OpenGroup
                    | SourceTokenKind::CloseGroup
            )
        };
        match self {
            Self::Indexed(tokens) => {
                if tokens.get(8).is_some_and(|token| token.span.start < start) {
                    *tokens = &tokens[tokens.partition_point(|token| token.span.start < start)..];
                }
                while let Some((token, rest)) = tokens.split_first() {
                    if token.span.start >= limit {
                        break;
                    }
                    *tokens = rest;
                    if token.span.start >= start && candidate(token) {
                        return Some(token.span.start);
                    }
                }
            }
            Self::Streaming(stream) => {
                while stream.position < limit {
                    let token = stream.next()?;
                    if token.span.start >= start && candidate(&token) {
                        return Some(token.span.start);
                    }
                }
            }
        }
        None
    }
}

impl AppendLexicalIndex {
    pub(crate) const WINDOW_BYTES: usize = 768 * 1024;
    const WINDOW_TOKENS: usize = 512 * 1024;

    fn retire_prefix(&mut self) -> usize {
        let retired = self.raw.len() - 1024;
        self.storage_work.retire(&mut self.raw, retired);
        if self.raw.capacity() > Self::WINDOW_TOKENS {
            self.storage_work.resize(&mut self.raw, Self::WINDOW_TOKENS);
        }
        retired
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn reserved_bytes(&self) -> usize {
        let capacity = self
            .shared
            .as_ref()
            .map_or_else(|| self.raw.capacity(), |(tokens, _)| tokens.capacity());
        capacity * size_of::<SourceToken>()
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn from_tape(tokens: Arc<Vec<SourceToken>>) -> Self {
        Self {
            shared: Some((tokens, 0)),
            ..Self::default()
        }
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn share_prefix(&mut self, tokens: &Arc<Vec<SourceToken>>) {
        if self.shared.is_none() && tokens.starts_with(&self.raw) {
            self.shared = Some((Arc::clone(tokens), self.raw.len()));
            self.raw = Vec::new();
        }
    }

    pub(crate) fn raw(&self) -> &[SourceToken] {
        self.shared
            .as_ref()
            .map_or(&self.raw, |(tokens, count)| &tokens[..*count])
    }

    fn extend_shared(&mut self, end: usize, length: usize) -> Option<usize> {
        let (tokens, count) = self.shared.as_mut()?;
        let next = tokens.partition_point(|token| token.span.end <= length);
        if next > *count && tokens[next - 1].span.end == length {
            let restart = tokens[..*count]
                .last()
                .filter(|token| token.kind == SourceTokenKind::Control)
                .map_or(end, |token| token.span.start);
            *count = next;
            return Some(restart);
        }
        self.raw.extend_from_slice(&tokens[..*count]);
        self.shared = None;
        None
    }

    pub(crate) fn append_raw(&mut self, source: &str, windowed: bool) -> (usize, usize, usize) {
        let end = self.raw().last().map_or(0, |token| token.span.end);
        if source.len() == end {
            return (end, 0, 0);
        }
        assert!(
            source.len() > end,
            "project export source must retain its prefix"
        );
        if let Some(restart) = self.extend_shared(end, source.len()) {
            return (restart, 0, 0);
        }
        let mut retired = if windowed && self.raw.len() >= Self::WINDOW_TOKENS {
            self.retire_prefix()
        } else {
            0
        };
        let mut reader = SourceTokens::new(source, &[]);
        reader.position = end;
        let mut restart = end;
        let mut scanned_from = end;
        if let Some(last) = self.raw.last_mut() {
            let next = source.as_bytes()[end];
            match last.kind {
                SourceTokenKind::Comment if next != b'\n' => {
                    restart = last.span.start;
                    reader.position = source[end..].find('\n').map_or(source.len(), |at| end + at);
                    last.span.end = reader.position;
                }
                SourceTokenKind::Space if matches!(next, b' ' | b'\t') => {
                    restart = last.span.start;
                    last.span.end = reader.next().expect("appended whitespace token").span.end;
                }
                SourceTokenKind::Text
                    if source.as_bytes()[last.span.start] != b'=' && !text_delimiter(next) =>
                {
                    restart = last.span.start;
                    last.span.end = reader.next().expect("appended text token").span.end;
                }
                SourceTokenKind::Control => {
                    restart = last.span.start;
                    scanned_from = restart;
                    reader.position = restart;
                    self.raw.pop();
                }
                SourceTokenKind::Newline
                    if next == b'\n' && source.as_bytes()[end - 1] == b'\r' =>
                {
                    restart = last.span.start;
                    reader.position += 1;
                    last.span.end = reader.position;
                }
                _ => (),
            }
        }
        if windowed && source.len() - reader.position >= Self::WINDOW_BYTES {
            let tail = source.len() - 16 * 1024;
            retired += self.raw.len();
            let discard = self.raw.len();
            self.storage_work.retire(&mut self.raw, discard);
            if !(16 * 1024..=32 * 1024).contains(&self.raw.capacity()) {
                self.storage_work.resize(&mut self.raw, 16 * 1024);
            }
            while reader.position < tail {
                let token = reader.next().expect("remaining raw input");
                if token.span.end >= tail {
                    self.raw.push(token);
                    break;
                }
                retired += 1;
            }
        }
        if windowed
            && self
                .raw
                .capacity()
                .min(Self::WINDOW_TOKENS)
                .saturating_sub(self.raw.len())
                < source.len() - reader.position
        {
            while reader.position < source.len() {
                if self.raw.len() >= Self::WINDOW_TOKENS {
                    retired += self.retire_prefix();
                }
                let available = self.raw.capacity() - self.raw.len();
                if available == 0 {
                    let remaining = source.len() - reader.position;
                    let growth = self.raw.len().max((remaining / 4).clamp(4, 32 * 1024));
                    let target = (self.raw.len() + growth).min(Self::WINDOW_TOKENS);
                    self.storage_work.resize(&mut self.raw, target);
                }
                let count = self.raw.capacity().min(Self::WINDOW_TOKENS) - self.raw.len();
                self.raw.extend(reader.by_ref().take(count));
            }
        } else {
            self.raw.extend(reader);
        }
        (restart, source.len() - scanned_from, retired)
    }
}

impl Deref for LexicalIndex {
    type Target = [SourceToken];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

/// Streaming partition shared by stored indexes and filtered readers.
pub struct SourceTokens<'a> {
    source: &'a str,
    ranges: &'a [Range<usize>],
    pub(crate) position: usize,
    protected_index: usize,
}

const fn text_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'\\' | b'%' | b'{' | b'}' | b'\r' | b'\n' | b' ' | b'\t' | b'='
    )
}

impl<'a> SourceTokens<'a> {
    pub(crate) fn mapped<'s>(
        document: &'s SourceDocument,
        protection: &'s [Range<usize>],
    ) -> impl Iterator<Item = MappedToken> + 's {
        SourceTokens::new(document.analysis_text(), protection).map(|token| {
            let source = document
                .to_source_range(token.span.clone())
                .expect("lexical byte boundary");
            MappedToken {
                kind: token.kind,
                analysis: token.span,
                source,
            }
        })
    }
    pub(crate) const fn new(source: &'a str, ranges: &'a [Range<usize>]) -> Self {
        Self {
            source,
            ranges,
            position: 0,
            protected_index: 0,
        }
    }
}

impl Iterator for SourceTokens<'_> {
    type Item = SourceToken;

    fn next(&mut self) -> Option<Self::Item> {
        let source = self.source;
        let start = self.position;
        if start == source.len() {
            return None;
        }
        while self
            .ranges
            .get(self.protected_index)
            .is_some_and(|range| range.end <= start)
        {
            self.protected_index += 1;
        }
        let protected = self.ranges.get(self.protected_index);
        let limit = protected.map_or(source.len(), |range| range.start.max(start));
        let mut pos = start;
        let kind = if let Some(range) = protected.filter(|range| range.start <= start) {
            pos = range.end.min(source.len());
            SourceTokenKind::Opaque
        } else {
            match source.as_bytes()[pos] {
                b'\\' => {
                    pos = syntax::command_at(source, pos).map_or(pos + 1, |(_, end)| end);
                    SourceTokenKind::Control
                }
                b'%' => {
                    pos = source[pos..].find('\n').map_or(source.len(), |n| pos + n);
                    SourceTokenKind::Comment
                }
                b'{' => {
                    pos += 1;
                    SourceTokenKind::OpenGroup
                }
                b'}' => {
                    pos += 1;
                    SourceTokenKind::CloseGroup
                }
                b'\r' | b'\n' => {
                    pos += if source[pos..].starts_with("\r\n") {
                        2
                    } else {
                        1
                    };
                    SourceTokenKind::Newline
                }
                b' ' | b'\t' => {
                    pos += 1;
                    while pos < limit && matches!(source.as_bytes()[pos], b' ' | b'\t') {
                        pos += 1;
                    }
                    SourceTokenKind::Space
                }
                b'=' => {
                    pos += 1;
                    SourceTokenKind::Text
                }
                _ => {
                    pos += 1;
                    while pos < limit && !text_delimiter(source.as_bytes()[pos]) {
                        pos += 1;
                    }
                    SourceTokenKind::Text
                }
            }
        };
        self.position = pos;
        Some(SourceToken {
            kind,
            span: start..pos,
        })
    }
}
