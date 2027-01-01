use super::{Arc, Config, DeclarationCheckpoint, Readiness, SourceRevision};
use crate::source::dependencies::RevisionScan;
use crate::source::dependencies::{Checkpoints, HISTORY_LIMIT, HistoricalCheckpoint};

pub(super) type ReaderHistory = Checkpoints<DeclarationCheckpoint>;

impl HistoricalCheckpoint for DeclarationCheckpoint {
    fn same_input(&self, other: &Self) -> bool {
        self.protection.same_input(&other.protection)
    }

    fn resumable_history(&self) -> bool {
        self.reader
            .as_ref()
            .is_some_and(|reader| reader.readiness != Readiness::Pending)
    }

    fn estimated_bytes(&self) -> usize {
        let ranges = self.protection.ranges.capacity() * size_of::<std::ops::Range<usize>>();
        let mut bytes = size_of::<Self>().saturating_add(ranges);
        if self.restart.is_some() {
            bytes = bytes.saturating_add(size_of::<super::ReaderRestart>());
        }
        for reader in self
            .reader
            .iter()
            .chain(self.restart.iter().map(|point| &point.reader))
        {
            let state = &reader.state;
            let environments = state
                .environments
                .len()
                .saturating_mul(size_of::<(String, Option<super::ContextDeclaration>)>());
            bytes = bytes
                .saturating_add(state.commands.estimated_bytes())
                .saturating_add(environments)
                .saturating_add(
                    state.continuation_conditions.capacity() * size_of::<(bool, bool)>(),
                )
                .saturating_add(state.continuation_groups.capacity());
        }
        bytes
    }
}

impl Checkpoints<DeclarationCheckpoint> {
    pub(super) fn recover(
        &self,
        saved: &DeclarationCheckpoint,
        source: &str,
        config: &Config,
        ranges: &[std::ops::Range<usize>],
    ) -> Option<&DeclarationCheckpoint> {
        let mut revision = saved.parent?;
        loop {
            let previous = self
                .as_ref()
                .into_iter()
                .chain(self.earlier().iter().map(|(entry, _)| entry))
                .find(|entry| {
                    entry.protection.revision() == revision
                        && entry.protection.config.matches(config)
                })?;
            if previous.resumable(source, config).is_ok()
                && previous.protection.reader_prefix_matches(
                    &source[..saved.protection.end()],
                    &saved.protection.ranges,
                )
                && previous.protection.reader_prefix_matches(source, ranges)
            {
                return Some(previous);
            }
            revision = previous.parent?;
        }
    }

    pub(super) fn select(
        &self,
        source: &str,
        config: &Config,
        prefix: Option<SourceRevision>,
        hashed: &mut usize,
    ) -> (Option<Arc<DeclarationCheckpoint>>, blake3::Hasher) {
        let active = self
            .as_ref()
            .filter(|saved| saved.protection.config.matches(config));
        let eligible = |saved: &DeclarationCheckpoint| {
            saved.protection.end() == source.len() || saved.resumable(source, config).is_ok()
        };
        let earlier = self.earlier();
        if let Some(saved) = active
            && prefix == Some(saved.protection.revision())
            && source.is_char_boundary(saved.protection.end())
            && (earlier.is_empty()
                || (eligible(saved) || saved.restart.is_some())
                    && earlier
                        .iter()
                        .all(|(entry, _)| entry.protection.end() <= saved.protection.end()))
        {
            let scan = RevisionScan::new(source, Some(saved.protection.hasher()));
            return (Some(Arc::clone(saved)), scan.finish(hashed));
        }
        let mut candidates = [None; HISTORY_LIMIT + 1];
        let mut count = 0;
        for (saved, _) in earlier {
            if eligible(saved) && saved.protection.config.matches(config) {
                candidates[count] = Some(saved);
                count += 1;
            }
        }
        if let Some(saved) = active {
            candidates[count] = Some(saved);
            count += 1;
        }
        let ordered = &mut candidates[..count];
        ordered.sort_by_key(|entry| entry.expect("registered checkpoint").protection.end());
        if let Some(saved) = active
            && prefix == Some(saved.protection.revision())
            && source.is_char_boundary(saved.protection.end())
            && !eligible(saved)
        {
            let longest = ordered
                .iter()
                .flatten()
                .copied()
                .rev()
                .find(|entry| eligible(entry));
            if longest.is_none_or(|entry| saved.parent == Some(entry.protection.revision())) {
                let scan = RevisionScan::new(source, Some(saved.protection.hasher()));
                let reader = Arc::clone(longest.unwrap_or(saved));
                return (Some(reader), scan.finish(hashed));
            }
        }
        let trusted = ordered.iter().flatten().copied().find(|saved| {
            prefix == Some(saved.protection.revision())
                && source.is_char_boundary(saved.protection.end())
                && eligible(saved)
        });
        let mut scan = RevisionScan::new(source, trusted.map(|saved| saved.protection.hasher()));
        let mut selected = None;
        let mut fallback = None;
        for saved in ordered.iter().flatten().copied() {
            if !scan.matches(saved.protection.revision(), hashed) {
                continue;
            }
            if eligible(saved) {
                selected = Some(saved);
            } else {
                fallback = Some(saved);
            }
        }
        (selected.or(fallback).cloned(), scan.finish(hashed))
    }
}
