use super::{CompiledSyntax, Config, FormatError};
use crate::source::dependencies::{ReaderSettings, SourceRevision};

use std::ops::Range;
use std::sync::Arc;

/// An exact protection result plus proof that its source has no open scanner state.
#[derive(Clone)]
pub(super) struct ProtectionCheckpoint {
    revision: SourceRevision,
    pub(super) config: Arc<ReaderSettings>,
    pub(super) ranges: Arc<Vec<Range<usize>>>,
    hasher: blake3::Hasher,
    literal_count: Option<usize>,
}

pub(super) struct ProtectionUpdate<'a> {
    pub(super) revision: SourceRevision,
    hasher: blake3::Hasher,
    pub(super) append: Option<AppendPlan<'a>>,
    literal_count: Option<usize>,
    pub(super) events: Vec<super::ContextDeclaration>,
}

impl<'a> ProtectionUpdate<'a> {
    pub(super) fn prepare(
        source: &'a str,
        previous: Option<&ProtectionCheckpoint>,
        hasher: blake3::Hasher,
        config: &Config,
        is_bound: impl Fn(&str) -> bool,
        allow_append: impl FnOnce(SourceRevision) -> bool,
    ) -> Self {
        let suffix = previous.map(|saved| &source[saved.end()..]);
        let prior = previous.map_or(Some(0), |saved| saved.literal_count);
        let revision = SourceRevision {
            end: source.len(),
            digest: hasher.finalize(),
        };
        let start = suffix.map_or(0, |text| source.len() - text.len());
        let mut events = Vec::new();
        let literal_count = prior.and_then(|count| {
            events = super::declarations::literal_bindings(source, start, config, is_bound)?;
            count.checked_add(events.len())
        });
        let append = suffix
            .filter(|_| literal_count.is_some() && allow_append(revision))
            .map(|suffix| AppendPlan {
                suffix_start: start,
                suffix,
                scan_bytes: if events.is_empty() { 0 } else { suffix.len() },
            });
        Self {
            revision,
            hasher,
            append,
            literal_count,
            events,
        }
    }

    pub(super) fn finish(
        self,
        source: &str,
        settings: Arc<ReaderSettings>,
        ranges: Arc<Vec<Range<usize>>>,
        published: usize,
    ) -> ProtectionCheckpoint {
        debug_assert_eq!(self.revision.end, source.len());

        ProtectionCheckpoint {
            revision: self.revision,
            config: settings,
            ranges,
            hasher: self.hasher,
            literal_count: self.literal_count.filter(|&count| count == published),
        }
    }
}

pub(super) struct AppendPlan<'a> {
    suffix_start: usize,
    suffix: &'a str,
    scan_bytes: usize,
}

impl ProtectionCheckpoint {
    pub(super) const fn revision(&self) -> SourceRevision {
        self.revision
    }

    pub(super) fn same_input(&self, other: &Self) -> bool {
        self.revision == other.revision && self.config == other.config
    }

    pub(super) const fn end(&self) -> usize {
        self.revision.end
    }

    pub(super) const fn hasher(&self) -> &blake3::Hasher {
        &self.hasher
    }

    pub(super) const fn accepts_whitespace(&self) -> bool {
        self.literal_count.is_some()
    }

    pub(super) fn resumes_whitespace(&self, source: &str) -> bool {
        self.revision.suffix(source).is_some_and(|suffix| {
            suffix.is_empty()
                || self.accepts_whitespace()
                    && suffix.bytes().all(|byte| byte.is_ascii_whitespace())
        })
    }
}

impl AppendPlan<'_> {
    pub(super) const fn scan_bytes(&self) -> usize {
        self.scan_bytes
    }

    pub(super) fn scan(
        &self,
        prefix: &Arc<Vec<Range<usize>>>,
        config: &Config,
        compiled: Option<&CompiledSyntax>,
    ) -> Result<Arc<Vec<Range<usize>>>, FormatError> {
        if self.scan_bytes == 0 {
            return Ok(Arc::clone(prefix));
        }
        let mut ranges = super::scan_ranges_indexed(
            self.suffix,
            config,
            compiled,
            Some(&mut Vec::new()),
            super::ReaderScan::default(),
            None,
        )?
        .into_owned();
        for range in &mut ranges {
            range.start += self.suffix_start;
            range.end += self.suffix_start;
        }
        Ok(
            super::reader_state::ScanRanges::finish(Some(prefix), self.suffix_start, ranges)
                .into_shared()
                .0,
        )
    }
}
