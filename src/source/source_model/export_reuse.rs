use super::{Config, SourceToken, SourceTokenKind};
use crate::lexical_index::{TokenPages, TokenView, project_tail};
use std::ops::Range;
use std::sync::Arc;

const BLOCK: usize = 64;

const WINDOW: usize = 256 * 1024;

pub(super) enum ProjectionRanges<'a> {
    Borrowed(&'a [Range<usize>]),
    Shared(Arc<Vec<Range<usize>>>, bool),
}

#[derive(Default)]
pub(super) struct ExportProjection {
    tokens: TokenPages,
    rebuilt: Vec<SourceToken>,
    blocks: Vec<(usize, usize)>,
    pub(super) protected: Arc<Vec<Range<usize>>>,

    active: bool,
}

impl ExportProjection {
    pub(super) fn resumable(config: &Config) -> bool {
        Self::compact(config)
            && config.syntax.inferred_environment_aliases.is_empty()
            && config.syntax.column_import_events.is_empty()
    }

    pub(super) const fn compact(config: &Config) -> bool {
        let syntax = &config.syntax;
        syntax.command_import_events.is_empty()
            && syntax.verb_reader_events.is_empty()
            && syntax.environment_alias_events.is_empty()
            && syntax.environment_argument_events.is_empty()
            && syntax.verbatim_environment_events.is_empty()
            && syntax.package_load_events.is_empty()
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(super) fn capacities(&self) -> [usize; 4] {
        [
            self.tokens.capacity_bytes(),
            self.rebuilt.capacity() * size_of::<SourceToken>(),
            self.blocks.capacity() * size_of::<(usize, usize)>(),
            self.protected.capacity() * size_of::<Range<usize>>(),
        ]
    }

    pub(super) fn tokens<'a>(&'a self, raw: &'a [SourceToken]) -> TokenView<'a> {
        if !self.active && self.protected.is_empty() {
            TokenView::Slice(raw)
        } else {
            TokenView::Pages(&self.tokens)
        }
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(super) const fn storage_work(&self) -> &crate::lexical_index::TokenStorageWork {
        &self.tokens.work
    }

    pub(super) fn start(&self) -> usize {
        self.blocks.first().map_or(0, |block| block.0)
    }

    pub(super) fn needs_window(&self) -> bool {
        self.start() != 0 || self.active && self.tokens.len() >= WINDOW
    }

    pub(super) fn retire(&mut self, before: usize) -> bool {
        if self.tokens.len() < WINDOW {
            return false;
        }
        let block = self
            .blocks
            .partition_point(|&(at, _)| at < before)
            .saturating_sub(2);
        let removed = self.blocks[block].1;
        if removed < self.tokens.len().div_ceil(3) {
            return false;
        }
        self.tokens.retire(removed);
        self.blocks.drain(..block);
        for (_, index) in &mut self.blocks {
            *index -= removed;
        }

        true
    }

    pub(super) fn update(
        &mut self,
        source: &str,
        config: &Config,
        raw: &[SourceToken],
        protection: &ProjectionRanges<'_>,
        restart: usize,
        work: &mut crate::syntax::ProtectionWork,
    ) -> (usize, usize) {
        let (ranges, shared, extends) = match protection {
            ProjectionRanges::Borrowed(ranges) => (*ranges, None, false),
            ProjectionRanges::Shared(current, extends) => {
                (current.as_slice(), Some(current), *extends)
            }
        };
        let active = Self::compact(config);
        let reset =
            self.active != active || !active && ranges.is_empty() != self.protected.is_empty();
        self.active = active;
        if !active && ranges.is_empty() {
            *self = Self::default();
            let stable = if reset { 0 } else { restart };
            return (
                raw.partition_point(|token| token.span.end <= stable),
                stable,
            );
        }
        let common = if extends
            || shared.is_some_and(|current| Arc::ptr_eq(current, &self.protected))
        {
            work.projection_reused += self.protected.len();
            self.protected.len()
        } else {
            let common = self
                .protected
                .iter()
                .zip(ranges)
                .take_while(|(old, new)| old == new)
                .count();
            work.projection_compared += (common + 1).min(self.protected.len()).min(ranges.len());
            common
        };
        if !reset
            && restart == source.len()
            && common == ranges.len()
            && common == self.protected.len()
        {
            if let Some(current) = shared {
                self.protected = Arc::clone(current);
            }
            return (self.tokens.len(), source.len());
        }
        let change = self
            .protected
            .get(common)
            .into_iter()
            .chain(ranges.get(common))
            .fold(if reset { 0 } else { restart }, |at, range| {
                at.min(range.start)
            });
        if let Some(current) = shared {
            self.protected = Arc::clone(current);
        } else if common != ranges.len() || common != self.protected.len() {
            if let Some(protected) = Arc::get_mut(&mut self.protected) {
                protected.truncate(common);
                protected.extend_from_slice(&ranges[common..]);
                work.projection_copied += ranges.len() - common;
            } else {
                self.protected = Arc::new(ranges.to_vec());
                work.projection_copied += ranges.len();
            }
        }
        if self.start() > change {
            self.tokens.truncate(0);
            self.blocks.clear();
        }
        self.rebuild_tail(source, ranges, raw, change)
    }

    fn rebuild_tail(
        &mut self,
        source: &str,
        ranges: &[Range<usize>],
        raw: &[SourceToken],
        change: usize,
    ) -> (usize, usize) {
        let block = self
            .blocks
            .partition_point(|&(start, _)| start < change)
            .saturating_sub(1);
        let (start, retained) = self.blocks.get(block).copied().unwrap_or_default();
        self.blocks.truncate(block);
        self.rebuilt.clear();
        self.rebuilt.extend(
            TokenView::Pages(&self.tokens)
                .iter_from(retained)
                .take(BLOCK),
        );
        self.tokens.work.copied_bytes += self.rebuilt.len() * size_of::<SourceToken>();
        self.tokens.truncate(retained);
        let mut stable = None;
        let mut partial = Vec::new();
        project_tail(source, ranges, raw, start, |mut slice| {
            if stable.is_none() {
                let keep = slice.partition_point(|token| {
                    token.span.end < change || ranges.is_empty() && token.span.end == change
                });
                stable = slice.get(keep).map(|token| token.span.start);
            }
            if !partial.is_empty() {
                let take = slice.len().min(BLOCK - partial.len());
                partial.extend_from_slice(&slice[..take]);
                slice = &slice[take..];
                if partial.len() == BLOCK {
                    self.render(source, &partial);
                    partial.clear();
                }
            }
            let (chunks, remainder) = slice.as_chunks::<BLOCK>();
            for chunk in chunks {
                self.render(source, chunk);
            }
            partial.extend_from_slice(remainder);
        });
        if !partial.is_empty() {
            self.render(source, &partial);
        }
        let stable = stable.unwrap_or(change).min(change);
        let unchanged = self
            .rebuilt
            .iter()
            .zip(TokenView::Pages(&self.tokens).iter_from(retained))
            .take_while(|(old, new)| old.span.end <= stable && *old == new)
            .count();
        (retained + unchanged, stable)
    }

    fn render(&mut self, source: &str, block: &[SourceToken]) {
        self.blocks.push((block[0].span.start, self.tokens.len()));
        if !self.active {
            for token in block {
                self.tokens.push(token);
            }
            return;
        }
        let mut first_text = None;
        let mut last_text = None;
        let mut last_passive = None;
        for token in block {
            match token.kind {
                SourceTokenKind::Space | SourceTokenKind::Newline | SourceTokenKind::Comment => {
                    last_passive = Some(token);
                }
                SourceTokenKind::Text if &source[token.span.clone()] != "=" => {
                    first_text.get_or_insert(token);
                    last_text = Some(token);
                    last_passive = Some(token);
                }
                _ => {
                    self.finish_run(first_text.take(), last_text.take(), last_passive.take());
                    self.tokens.push(token);
                }
            }
        }
        self.finish_run(first_text, last_text, last_passive);
    }

    fn finish_run(
        &mut self,
        first_text: Option<&SourceToken>,
        last_text: Option<&SourceToken>,
        last_passive: Option<&SourceToken>,
    ) {
        let mut previous = None;
        for token in [first_text, last_text, last_passive].into_iter().flatten() {
            if previous != Some(token.span.start) {
                self.tokens.push(token);
                previous = Some(token.span.start);
            }
        }
    }
}
