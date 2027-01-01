use super::export_checkpoint::ExportResume;
use super::{
    Arc, Config, ExportCheckpoint, ExportExecution, ExportFacts, ExportJournal, ExportProgress,
    ExportReaderPositions, LoaderPositions, ProjectExports, Range, RawTokenStream, ReaderSettings,
    SourceDocument, SourceModel, SourceRevision, SourceToken, SourceTokenKind, SourceTokens,
    SourceUpdate, export_effects, export_reuse, syntax,
};
use crate::lexical_index::{AppendLexicalIndex, TokenPages, TokenView};
use crate::source::dependencies::Checkpoints;

#[derive(Default)]
pub struct ProjectReadIndex {
    protection: syntax::ProjectReaderCursor,
    protection_work: syntax::ProtectionWork,
    controls: syntax::ControlRuns,
    controls_restart: usize,
    revision: Option<SourceRevision>,
    lexical: AppendLexicalIndex,
    retired: usize,
    raw_loaders: Option<Vec<usize>>,
    last_lexed_bytes: usize,
    signals: syntax::ReaderSignals,
    indexed_end: usize,
    pending_restart: Option<usize>,
    replaced: bool,
}

pub struct LiteralBatch<'a> {
    source: &'a str,
    raw: &'a [SourceToken],
    pub(crate) output: &'a syntax::ReaderOutput,
}

impl LiteralBatch<'_> {
    pub(crate) fn tokens(&self) -> std::borrow::Cow<'_, [SourceToken]> {
        self.tokens_since(0)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn raw_since(&self, start: usize) -> Option<&[SourceToken]> {
        let tail = &self.raw[self.raw.partition_point(|token| token.span.end <= start)..];
        (tail
            .first()
            .map_or(self.source.len(), |token| token.span.start)
            == start)
            .then_some(tail)
    }

    pub(crate) fn tokens_since(&self, start: usize) -> std::borrow::Cow<'_, [SourceToken]> {
        let ranges = &self.output.ranges;
        if start == 0
            && ranges.is_empty()
            && self.raw.first().is_none_or(|token| token.span.start == 0)
        {
            return std::borrow::Cow::Borrowed(self.raw);
        }
        let first = self.raw.partition_point(|token| token.span.end <= start);
        let tail = &self.raw[first..];
        let capacity = tail.len().min(self.source.len().saturating_sub(start) / 2);
        let mut tokens = Vec::with_capacity(capacity);
        crate::lexical_index::project_tail(self.source, ranges, tail, start, |part| {
            tokens.extend(part.iter().map(|token| SourceToken {
                kind: token.kind,
                span: token.span.start - start..token.span.end - start,
            }));
        });
        std::borrow::Cow::Owned(tokens)
    }
}

impl ProjectReadIndex {
    pub(crate) const fn revision(&self) -> Option<SourceRevision> {
        self.revision
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn share_prefix(&mut self, tokens: &Arc<Vec<SourceToken>>) {
        self.lexical.share_prefix(tokens);
    }

    pub(crate) const fn indexed_end(&self) -> usize {
        self.indexed_end
    }

    pub(crate) const fn protection_reader(&self) -> &syntax::ProjectReaderCursor {
        &self.protection
    }

    pub(crate) fn raw_for(&self, revision: SourceRevision) -> Option<&[SourceToken]> {
        (self.revision == Some(revision)).then(|| self.lexical.raw())
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn literal_protection(
        &self,
        source: &str,
        revision: SourceRevision,
        config: &Config,
    ) -> Option<Arc<Vec<Range<usize>>>> {
        if revision.end != source.len()
            || self.revision != Some(revision)
            || self.indexed_end != revision.end
        {
            return None;
        }
        if let Some(output) = self.protection.literal_output(revision, config) {
            return Some(Arc::clone(&output.ranges));
        }
        if self.signals.translation || config.syntax.has_character_imports() {
            return None;
        }
        self.protection.settled(revision, config)
    }

    pub(crate) fn literal_batch<'a>(
        &'a self,
        source: &'a str,
        revision: SourceRevision,
        config: &Config,
    ) -> Option<LiteralBatch<'a>> {
        if revision.end != source.len() {
            return None;
        }
        Some(LiteralBatch {
            source,
            raw: self.raw_for(revision)?,
            output: self.protection.literal_output(revision, config)?,
        })
    }

    fn update_raw_loaders(&mut self, source: &str, restart: usize) -> LoaderPositions {
        let raw = self.lexical.raw();
        let keep = if self.raw_loaders.is_some() {
            raw.partition_point(|token| token.span.end <= restart)
        } else {
            0
        };
        let loaders = self.raw_loaders.get_or_insert_default();
        loaders.truncate(loaders.partition_point(|&index| index < keep));
        loaders.extend(
            raw.iter()
                .enumerate()
                .skip(keep)
                .filter_map(|(index, token)| {
                    token
                        .control(source)
                        .filter(|(name, _)| syntax::project_loader(name))
                        .map(|_| index)
                }),
        );
        SourceModel::loader_positions_from_tokens(source, loaders.iter().map(|&index| &raw[index]))
    }

    fn prepare(&mut self, source: &str, config: &Config, replaced: bool) -> ProjectEvents {
        if replaced {
            let mut protection = std::mem::take(&mut self.protection);
            protection.reset_markers();
            *self = Self {
                protection,
                revision: self.revision,
                protection_work: self.protection_work,
                replaced: true,
                ..Self::default()
            };
        }
        let anchored = SourceModel::has_anchored_loader_events(config);
        let compact = export_reuse::ExportProjection::compact(config);
        if !compact && self.retired != 0 {
            self.lexical = AppendLexicalIndex::default();
            self.retired = 0;
            self.controls = syntax::ControlRuns::default();
        }
        let previous_len = self.lexical.raw().last().map_or(0, |token| token.span.end);
        let (restart, scanned_bytes, retired) = self.lexical.append_raw(source, compact);
        if retired != 0 {
            self.retired += retired;
            self.controls = syntax::ControlRuns::default();
            self.controls_restart = 0;
        }
        self.controls_restart = self.controls_restart.min(restart);
        self.last_lexed_bytes = scanned_bytes;
        let loaders = if anchored {
            Some(self.update_raw_loaders(source, restart))
        } else {
            self.raw_loaders = None;
            None
        };
        let restart = self
            .pending_restart
            .map_or(restart, |pending| pending.min(restart));
        self.signals.append(source, self.indexed_end);
        self.indexed_end = source.len();
        self.pending_restart = Some(restart);
        ProjectEvents {
            hashed: 0,
            previous_len,
            restart,
            loaders,
        }
    }
}

#[derive(Default)]
pub(super) struct ExportState {
    effects: export_effects::Effects,
    memo: Option<EndMemo>,
    positions: ExportReaderPositions,
    sites: ReaderSites,
    names: syntax::NameProbe,
    expansion: Option<Box<NameExpansion>>,
    checkpoint: Checkpoints<ExportCheckpoint>,
    requires_validation: bool,
}

struct NameExpansion {
    lineage: Arc<()>,
    revision: SourceRevision,
    ranges: Arc<Vec<Range<usize>>>,
    settings: Arc<ReaderSettings>,
    index: crate::literal_expansion::LiteralExpansionIndex,
}

impl NameExpansion {
    fn update<'a>(
        slot: &'a mut Option<Box<Self>>,
        source: &str,
        revision: SourceRevision,
        config: &Config,
        ranges: &[Range<usize>],
        shared: Option<&Arc<Vec<Range<usize>>>>,
        accepts: impl FnOnce(&Self) -> bool,
    ) -> (
        &'a crate::literal_expansion::LiteralExpansionIndex,
        Option<usize>,
    ) {
        let previous = slot.as_deref_mut().filter(|saved| {
            saved.revision.end <= revision.end && saved.settings.matches(config) && accepts(saved)
        });
        let start = previous.and_then(|saved| saved.index.extend_project(source, config, ranges));
        let protection = || shared.cloned().unwrap_or_else(|| Arc::new(ranges.to_vec()));
        if let Some(from) = start {
            let saved = slot.as_mut().expect("resumed expansion");
            if from < saved.revision.end {
                saved.lineage = Arc::new(());
            }
            if let Some(current) = shared {
                saved.ranges = Arc::clone(current);
            } else if from < saved.revision.end || saved.ranges.len() != ranges.len() {
                let prefix = saved.ranges.partition_point(|range| range.start < from);
                let updated = Arc::make_mut(&mut saved.ranges);
                updated.truncate(prefix);
                updated.extend_from_slice(&ranges[prefix..]);
            }
            saved.revision = revision;
        } else {
            let settings = slot
                .take()
                .filter(|saved| saved.settings.matches(config))
                .map_or_else(|| Arc::new(config.into()), |saved| saved.settings);
            *slot = Some(Box::new(Self {
                revision,
                lineage: Arc::new(()),
                ranges: protection(),
                settings,
                index: crate::literal_expansion::LiteralExpansionIndex::build(
                    source, config, ranges,
                ),
            }));
        }
        (&slot.as_ref().expect("published expansion").index, start)
    }

    fn accepts_protection(&self, ranges: &[Range<usize>], end: usize) -> bool {
        let through = if end > self.revision.end {
            self.index.unsettled_start().unwrap_or(self.revision.end)
        } else {
            self.revision.end
        };
        let count = self.ranges.partition_point(|range| range.start < through);
        ranges.get(..count) == Some(&self.ranges[..count])
            && ranges.get(count).is_none_or(|next| next.start >= through)
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
impl ProjectExportIndex {
    pub(crate) fn literal_execution(
        &mut self,
        source: &str,
        revision: SourceRevision,
        previous: Option<SourceRevision>,
        config: &Config,
        ranges: &Arc<Vec<Range<usize>>>,
    ) -> (
        &crate::literal_expansion::LiteralExpansionIndex,
        Option<usize>,
    ) {
        let input = &self.input;
        NameExpansion::update(
            &mut self.published.expansion,
            source,
            revision,
            config,
            ranges,
            Some(ranges),
            |saved| {
                (saved.revision == revision || Some(saved.revision) == previous)
                    && (Arc::ptr_eq(&saved.ranges, ranges)
                        || input.extends_protection(saved.revision.end, &saved.ranges, ranges)
                        || saved.accepts_protection(ranges, revision.end))
            },
        )
    }
}

impl ExportCheckpoint {
    fn aligned(&self, tokens: TokenView<'_>) -> bool {
        tokens
            .get(tokens.partition_point(|token| token.span.end <= self.end))
            .is_none_or(|token| token.span.start >= self.end)
    }
}

impl ExportState {
    fn reset_token_positions(&mut self) {
        self.positions = ExportReaderPositions::default();
        self.sites = ReaderSites::default();
        self.memo = None;
    }

    fn retention_boundary(
        &self,
        config: &Config,
        stable: usize,
        start: usize,
        tokens: TokenView<'_>,
    ) -> Option<usize> {
        let saved = self.checkpoint.as_ref()?;
        if self.requires_validation
            || !self.positions.transparent.is_empty()
            || self.sites.through != 0
            || self.sites.wrapper.is_some()
            || !export_reuse::ExportProjection::resumable(config)
            || !saved.semantic_settings.matches(config)
            || saved.end > stable
            || saved.end <= start
            || !saved.aligned(tokens)
        {
            return None;
        }
        Some(saved.end)
    }

    pub(super) fn invalidate_projection(&mut self) {
        self.reset_token_positions();
        self.names = syntax::NameProbe::default();
        self.requires_validation = true;
        self.expansion = None;
    }

    fn prepare_names(
        &mut self,
        source: &str,
        config: &Config,
        ranges: &[Range<usize>],
        stable: usize,
        revision: SourceRevision,
        shared: Option<&Arc<Vec<Range<usize>>>>,
    ) -> bool {
        if self.names.update(source, ranges, stable) {
            NameExpansion::update(
                &mut self.expansion,
                source,
                revision,
                config,
                ranges,
                shared,
                |saved| {
                    (saved.revision == revision || saved.revision.end <= stable)
                        && (shared.is_some_and(|current| Arc::ptr_eq(current, &saved.ranges))
                            || saved.accepts_protection(ranges, revision.end))
                },
            );
            return true;
        }
        false
    }
}

struct EndMemo {
    revision: SourceRevision,
    suffix: Option<ExportSuffix>,
    end: usize,
    execution: Option<Box<ExportExecution>>,
    verified_execution: bool,
    stop_after: usize,
    read_through: usize,
    dynamic: DynamicNames,
    settings: Arc<ReaderSettings>,
    exports: ProjectExports,
}

#[derive(PartialEq)]
struct ExportSuffix {
    entry: usize,
    bytes: usize,
    digest: blake3::Hash,
}

impl ExportSuffix {
    fn capture(
        entry: &ExportCheckpoint,
        source: &str,
        ranges: &[Range<usize>],
        proof_bytes: &mut usize,
    ) -> Option<Self> {
        let execution = &entry.execution;
        if execution.scopes.len() != 1
            || !execution.conditions.is_empty()
            || !execution.conditional_proofs.is_empty()
        {
            return None;
        }
        let rest = source.get(entry.end..)?;
        let (gap, suffix) = rest.split_at(rest.find('\\')?);
        if !gap.starts_with(['\r', '\n'])
            || !gap.ends_with('\n')
            || !gap
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '\t' | '\r' | '\n'))
        {
            return None;
        }
        let offset = entry.end + gap.len();
        let tail = &ranges[ranges.partition_point(|range| range.end <= entry.end)..];
        if tail.first().is_some_and(|range| range.start < offset) {
            return None;
        }
        let mut hasher = blake3::Hasher::new();
        let mut text = false;
        for token in SourceTokens::new(gap, &[]) {
            let kind = match token.kind {
                SourceTokenKind::Space => 0,
                SourceTokenKind::Newline => 1,
                SourceTokenKind::Text => {
                    text = true;
                    2
                }
                _ => return None,
            };
            hasher.update(&[kind]);
        }
        if !text {
            return None;
        }
        hasher.update(&[3]);
        for range in tail {
            hasher.update(&(range.start - offset).to_le_bytes());
            hasher.update(&(range.end - offset).to_le_bytes());
        }
        hasher.update(suffix.as_bytes());
        *proof_bytes += rest.len();
        Some(Self {
            entry: entry.end,
            bytes: suffix.len(),
            digest: hasher.finalize(),
        })
    }
}

impl EndMemo {
    fn rebase_suffix(
        mut self,
        entry: &ExportCheckpoint,
        source: &str,
        revision: SourceRevision,
        ranges: &[Range<usize>],
        proof_bytes: &mut usize,
    ) -> Option<Self> {
        let suffix = self.suffix.as_ref()?;
        if suffix.entry != entry.end
            || *suffix != ExportSuffix::capture(entry, source, ranges, proof_bytes)?
        {
            return None;
        }
        self.end = revision
            .end
            .checked_sub(self.revision.end.checked_sub(self.end)?)?;
        self.read_through = revision
            .end
            .checked_sub(self.revision.end.checked_sub(self.read_through)?)?;
        self.revision = revision;
        self.execution = None;
        Some(self)
    }

    fn projection_restart(
        &self,
        source: &str,
        revision: Option<SourceRevision>,
        config: &Config,
        proof_bytes: &mut usize,
    ) -> Option<usize> {
        let end = self.revision.end;
        if end <= self.read_through
            || source.as_bytes().get(end - 1) != Some(&b'\n')
            || !self.settings.matches(config)
        {
            return None;
        }
        if revision != Some(self.revision) {
            *proof_bytes += end;
            self.revision.suffix(source)?;
        }
        Some(end - 1)
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[derive(Clone, Default)]
pub struct ExportSeed(Checkpoints<ExportCheckpoint>);

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExportDecision {
    #[default]
    Initial,
    Resumed,
    Revalidated,
    Unsettled,
    Replaced,
    Settings,
    Projection,
    ImportedEvents,
    IncompleteReader,
    InvalidRanges,
    ProtectionError,
    SameEnd,
    Continued,
}

/// Project exports with independent source and reader dependencies.
#[derive(Default)]
pub struct ProjectExportIndex {
    memo_status: &'static str,
    pub(crate) input: ProjectReadIndex,
    projection: export_reuse::ExportProjection,
    published: ExportState,
    decision: ExportDecision,
    last_semantic_start: usize,
    pub(crate) progress: ExportProgress,
    proof_bytes: usize,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) last_export_elapsed: std::time::Duration,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    sealed: Option<SourceRevision>,
}

pub struct ProjectEvents {
    hashed: usize,
    previous_len: usize,
    restart: usize,
    loaders: Option<LoaderPositions>,
}

pub struct ReadEvents<'a> {
    input: ProjectEvents,
    protection: Result<&'a [Range<usize>], &'a crate::FormatError>,
    external: bool,
}

impl ProjectEvents {
    pub(crate) const fn protected(self, ranges: &[Range<usize>]) -> ReadEvents<'_> {
        ReadEvents {
            input: self,
            protection: Ok(ranges),
            external: false,
        }
    }

    pub(crate) fn finish(
        self,
        result: &Result<Arc<Vec<Range<usize>>>, crate::FormatError>,
    ) -> ReadEvents<'_> {
        ReadEvents {
            input: self,
            protection: result.as_ref().map(|ranges| ranges.as_slice()),
            external: false,
        }
    }
}

impl ProjectReadIndex {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn trace_reader(&mut self) {
        self.protection_work.phases = Some(syntax::ReaderPhases::default());
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) const fn protection_work(&self) -> syntax::ProtectionWork {
        self.protection_work
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) const fn last_lexed_bytes(&self) -> usize {
        self.last_lexed_bytes
    }

    pub(crate) fn extends_protection(
        &self,
        end: usize,
        previous: &Arc<Vec<Range<usize>>>,
        current: &Arc<Vec<Range<usize>>>,
    ) -> bool {
        self.protection.extends_protection(end, previous, current)
    }
}

impl ProjectExportIndex {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn verb_state(
        &self,
        source: &str,
        config: &Config,
        verified: Option<SourceRevision>,
    ) -> Option<&syntax::VerbState> {
        self.input.protection.verb_state(source, config, verified)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) const fn end_memo_status(&self) -> &'static str {
        self.memo_status
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn protection_at_frontier(&self) -> bool {
        self.input.protection.resume_point().is_some_and(|end| {
            self.input
                .revision
                .is_some_and(|revision| revision.end == end)
        })
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn token_storage(&self) -> (usize, [usize; 4], usize, usize) {
        (
            self.input.lexical.reserved_bytes(),
            self.projection.capacities(),
            self.input.retired,
            self.projection.start(),
        )
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) const fn storage_work(&self) -> [&crate::lexical_index::TokenStorageWork; 2] {
        [
            &self.input.lexical.storage_work,
            self.projection.storage_work(),
        ]
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) const fn protection_work(&self) -> syntax::ProtectionWork {
        self.input.protection_work()
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn share_prefix(&mut self, tokens: &Arc<Vec<SourceToken>>) {
        self.input.share_prefix(tokens);
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn seed(&self) -> ExportSeed {
        ExportSeed(self.published.checkpoint.clone())
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn with_seed(mut self, mut seed: ExportSeed, end: usize) -> Self {
        while seed.0.as_ref().is_some_and(|entry| entry.end > end) {
            seed.0.rewind();
        }
        self.sealed = None;
        self.published.checkpoint = seed.0;
        self.published.requires_validation = true;
        self
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn from_tape(tokens: std::sync::Arc<Vec<SourceToken>>) -> Self {
        Self {
            input: ProjectReadIndex {
                lexical: AppendLexicalIndex::from_tape(tokens),
                ..ProjectReadIndex::default()
            },
            ..Self::default()
        }
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn replay_work(&self) -> (ExportDecision, usize, usize) {
        (
            self.decision,
            self.input.retired + self.input.lexical.raw().len(),
            self.proof_bytes,
        )
    }

    /// Raw source bytes submitted to the append lexer by the last snapshot,
    /// including its restarted tail token. Excludes protection and semantic
    /// projection.
    #[must_use]
    pub const fn last_lexed_bytes(&self) -> usize {
        self.input.last_lexed_bytes
    }

    /// Byte boundary from which the most recent export interpretation resumed.
    /// Zero indicates a full replay or a protection failure.
    #[must_use]
    pub const fn last_semantic_start(&self) -> usize {
        self.last_semantic_start
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) const fn last_semantic_span(&self) -> usize {
        self.progress
            .end
            .saturating_sub(self.last_semantic_start)
            .saturating_sub(self.progress.reused_bytes)
    }

    /// Protection from this index's last scan, when it covers exactly these
    /// bytes under these protection settings.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn settled_protection(
        &self,
        revision: SourceRevision,
        config: &Config,
    ) -> Option<std::sync::Arc<Vec<Range<usize>>>> {
        self.input.protection.settled(revision, config)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn sealed_for_segments<'text>(
        &self,
        revision: SourceRevision,
        config: &Config,
        slice: impl FnOnce(Range<usize>) -> Option<std::borrow::Cow<'text, str>>,
    ) -> bool {
        self.sealed == Some(revision)
            && self.input.revision == Some(revision)
            && self.input.pending_restart.is_none()
            && !self.input.replaced
            && !self.published.requires_validation
            && self.decision != ExportDecision::InvalidRanges
            && self.input.protection.sealed_for_segments(revision, config)
            && (self.progress.end == revision.end
                || slice(self.progress.end..revision.end)
                    .is_some_and(|tail| self.closed_tail(&tail, config)))
    }

    /// Supplied ranges must be
    /// the successful declaration protection for this exact source and
    /// configuration.
    pub fn snapshot(
        &mut self,
        source: &str,
        config: &Config,
        protection: Option<&[Range<usize>]>,
    ) -> ProjectExports {
        let events = self.input.prepare_events(source, config);
        let valid = protection
            .filter(|ranges| crate::source::dependencies::valid_protection(source, ranges));
        let scanned;
        let batch = if let Some(ranges) = valid {
            ReadEvents {
                external: true,
                ..events.protected(ranges)
            }
        } else {
            scanned = self.input.read_protection(source, &events, config, None);
            events.finish(&scanned)
        };
        let exports = self.project_events(source, config, batch);
        if protection.is_some()
            && valid.is_none()
            && self.decision != ExportDecision::ProtectionError
        {
            self.decision = ExportDecision::InvalidRanges;
        }
        exports
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn literal_state(
        &self,
        revision: SourceRevision,
        config: &Config,
    ) -> Option<&syntax::VerbState> {
        Some(
            &self
                .input
                .protection
                .literal_output(revision, config)?
                .active,
        )
    }
}

impl ProjectReadIndex {
    pub(crate) fn prepare_events(&mut self, source: &str, config: &Config) -> ProjectEvents {
        let change = SourceRevision::advance(&mut self.revision, source);
        let mut events = self.prepare_input(source, config, change == SourceUpdate::Replaced);
        events.hashed = source.len();
        events
    }

    pub(crate) fn prepare_validated_events(
        &mut self,
        source: &str,
        config: &Config,
        prefix: Option<SourceRevision>,
        revision: SourceRevision,
    ) -> ProjectEvents {
        if revision.end != source.len() {
            return self.prepare_events(source, config);
        }
        let mut hashed = 0;
        let replaced = match self.revision.replace(revision) {
            None => self.indexed_end != 0,
            Some(old) if old.end != self.indexed_end => true,
            Some(old) if old == revision => false,
            Some(old) if old.end >= revision.end || !source.is_char_boundary(old.end) => true,
            Some(old) if Some(old) == prefix => false,
            Some(old) => {
                hashed = old.end;
                old.suffix(source).is_none()
            }
        };
        let mut events = self.prepare_input(source, config, replaced);
        events.hashed = hashed;
        events
    }

    fn prepare_input(&mut self, source: &str, config: &Config, replaced: bool) -> ProjectEvents {
        let start = if replaced { 0 } else { self.indexed_end };
        self.protection_work.signal_input += source.len() - start;
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        let started = std::time::Instant::now();
        let events = self.prepare(source, config, replaced);
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            self.protection_work.input_time += started.elapsed();
        }
        events
    }

    pub(crate) fn read_protection(
        &mut self,
        source: &str,
        events: &ProjectEvents,
        config: &Config,
        compiled: Option<&syntax::CompiledSyntax>,
    ) -> Result<Arc<Vec<Range<usize>>>, crate::FormatError> {
        self.scan_input(source, events, config, |reader, raw| {
            reader.scan(source, events.previous_len, config, compiled, raw)
        })
    }

    pub(crate) fn read_literal<'a>(
        &'a mut self,
        source: &'a str,
        config: &Config,
        compiled: Option<&syntax::CompiledSyntax>,
        previous: Option<SourceRevision>,
        revision: SourceRevision,
    ) -> Result<LiteralBatch<'a>, crate::FormatError> {
        let events = self.prepare_validated_events(source, config, previous, revision);
        self.scan_input(source, &events, config, |reader, raw| {
            reader.scan_literal(source, events.previous_len, config, compiled, raw)
        })
        .inspect_err(|_| self.protection = syntax::ProjectReaderCursor::default())?;
        Ok(self
            .literal_batch(source, revision, config)
            .expect("literal transaction published"))
    }

    fn scan_input(
        &mut self,
        source: &str,
        events: &ProjectEvents,
        config: &Config,
        scan: impl FnOnce(
            &mut syntax::ProjectReaderCursor,
            syntax::ProjectReader<'_, '_>,
        ) -> Result<Arc<Vec<Range<usize>>>, crate::FormatError>,
    ) -> Result<Arc<Vec<Range<usize>>>, crate::FormatError> {
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        let started = std::time::Instant::now();
        let tokens = self.lexical.raw();
        let mut signals = self.signals;
        signals.translation |= config.syntax.has_character_imports();
        let controls = if source.len() >= 32 * 1024
            && tokens
                .first()
                .is_some_and(|token| token.span.start <= events.restart)
        {
            self.controls.extend(source, tokens, self.controls_restart);
            self.controls_restart = source.len();
            Some(self.controls.view(tokens))
        } else {
            None
        };
        let tokens = std::cell::RefCell::new(RawTokenStream::buffered(source, tokens));
        let raw = syntax::ProjectReader {
            signals,
            revision: self.revision.expect("prepared export source"),
            work: std::cell::Cell::from_mut(&mut self.protection_work),
            controls,
            raw: syntax::RawReaderFacts {
                tokens: &tokens,
                loaders: events.loaders.as_ref(),
            },
        };
        let result = scan(&mut self.protection, raw);
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            self.protection_work.protection_time += started.elapsed();
        }
        result
    }
}

impl ProjectExportIndex {
    pub(crate) fn project_events(
        &mut self,
        source: &str,
        config: &Config,
        batch: ReadEvents<'_>,
    ) -> ProjectExports {
        let ReadEvents {
            input: events,
            protection,
            external,
        } = batch;
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        let started = std::time::Instant::now();
        self.progress = ExportProgress::default();
        self.proof_bytes = events.hashed;
        self.memo_status = "protection-error";
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            self.sealed = None;
        }
        let result = match protection {
            Ok(ranges) => self.project_ranges(source, config, events, ranges, external),
            Err(error) => {
                self.decision = ExportDecision::ProtectionError;
                self.last_semantic_start = 0;
                SourceModel::failed_document(SourceDocument::new(source), config, error)
                    .semantic
                    .into_exports()
            }
        };
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            self.last_export_elapsed = started.elapsed();
        }
        result
    }

    fn update_projection_window(
        &mut self,
        source: &str,
        config: &Config,
        projection_ranges: &export_reuse::ProjectionRanges<'_>,
        restart: usize,
        previous_len: usize,
        replaced: bool,
    ) -> (usize, usize) {
        let state = &mut self.published;
        let raw = self.input.lexical.raw();
        let retired_before_append = !replaced
            && !self.input.signals.constructed
            && source.len() > previous_len
            && self.projection.needs_window()
            && state
                .retention_boundary(
                    config,
                    restart,
                    self.projection.start(),
                    self.projection.tokens(raw),
                )
                .is_some_and(|before| self.projection.retire(before));
        if retired_before_append {
            state.reset_token_positions();
        }
        let windowed = self.projection.start() != 0;
        let (mut keep, stable_bytes) = self.projection.update(
            source,
            config,
            raw,
            projection_ranges,
            restart,
            &mut self.input.protection_work,
        );
        let mut stable = stable_bytes.min(
            self.projection
                .tokens(raw)
                .get(keep)
                .map_or(source.len(), |token| token.span.start),
        );
        if retired_before_append {
            keep = 0;
        }
        if windowed || self.projection.needs_window() {
            let start = self.projection.start();
            let boundary = if replaced || self.input.signals.constructed || windowed && start == 0 {
                None
            } else {
                state.retention_boundary(config, stable, start, self.projection.tokens(raw))
            };
            if let Some(before) = boundary {
                if self.projection.retire(before) {
                    state.reset_token_positions();
                    keep = 0;
                }
            } else if windowed {
                state.invalidate_projection();
                if self.projection.start() != 0 {
                    self.projection = export_reuse::ExportProjection::default();
                    self.projection.update(
                        source,
                        config,
                        raw,
                        projection_ranges,
                        0,
                        &mut self.input.protection_work,
                    );
                }
                keep = 0;
                stable = 0;
            }
        }
        (keep, stable)
    }

    fn project_ranges(
        &mut self,
        source: &str,
        config: &Config,
        events: ProjectEvents,
        ranges: &[Range<usize>],
        supplied: bool,
    ) -> ProjectExports {
        let ProjectEvents {
            hashed: _,
            previous_len,
            restart,
            loaders,
        } = events;
        let replaced = self.input.replaced;
        self.input.pending_restart = None;
        self.input.replaced = false;
        let (restart, displaced) = if replaced {
            self.restart_projection(source, config, restart)
        } else {
            (restart, None)
        };
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        let started = std::time::Instant::now();
        let projection_ranges = match self
            .input
            .protection
            .projection_ranges(ranges, &self.projection.protected)
        {
            Some((current, extends)) => export_reuse::ProjectionRanges::Shared(current, extends),
            None => export_reuse::ProjectionRanges::Borrowed(ranges),
        };
        let unchanged_input = match &projection_ranges {
            export_reuse::ProjectionRanges::Shared(current, true) => current
                .get(self.projection.protected.len())
                .map_or(restart, |first| restart.min(first.start)),
            _ if self.projection.protected.is_empty() => ranges
                .first()
                .map_or(restart, |first| restart.min(first.start)),
            _ => 0,
        };
        let (keep, stable) = self.update_projection_window(
            source,
            config,
            &projection_ranges,
            restart,
            previous_len,
            replaced,
        );
        let raw = self.input.lexical.raw();
        let tokens = self.projection.tokens(raw);
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        {
            self.input.protection_work.projection_time += started.elapsed();
        }
        let (run, result) = ExportBatch {
            source,
            config,
            ranges,
            tokens,
            keep,
            unchanged_input,
            replaced,
            previous_len,
            supplied,
            raw,
            stable,
            revision: self.input.revision.expect("prepared export source"),
            has_names: self.input.signals.constructed,
            shared: match &projection_ranges {
                export_reuse::ProjectionRanges::Shared(current, _) => Some(current),
                export_reuse::ProjectionRanges::Borrowed(_) => None,
            },
            loaders: loaders.as_ref(),
        }
        .execute(&mut self.published, displaced, self.proof_bytes);
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        if !supplied
            && !self.input.signals.constructed
            && matches!(
                &projection_ranges,
                export_reuse::ProjectionRanges::Shared(..)
            )
            && self
                .input
                .protection
                .sealed_for_segments(run.revision, config)
            && run.segment_closed()
        {
            self.sealed = Some(run.revision);
        }
        self.progress = run.progress;
        self.proof_bytes = run.proof_bytes;
        self.decision = run.decision;
        self.last_semantic_start = run.last_semantic_start;
        self.memo_status = run.memo_status;
        result
    }

    fn restart_projection(
        &mut self,
        source: &str,
        config: &Config,
        restart: usize,
    ) -> (usize, Option<EndMemo>) {
        if let Some(end) = self.published.memo.as_ref().and_then(|memo| {
            memo.projection_restart(source, self.input.revision, config, &mut self.proof_bytes)
        }) {
            return (end, None);
        }
        let displaced = self.published.memo.take();
        self.published.invalidate_projection();
        self.projection = export_reuse::ExportProjection::default();
        (restart, displaced)
    }
}

impl super::ProjectAliasIndex {
    pub(super) fn project_aliases(
        &mut self,
        source: &str,
        config: &Config,
        ranges: &[Range<usize>],
        previous_len: usize,
    ) -> super::BTreeMap<String, super::EnvironmentAlias> {
        let revision = self.revision.expect("prepared alias source");
        let (tokens, keep, scanned) = self.lexical.update(source, ranges, &[]);
        let mut loader_bytes = 0;
        let loaders = SourceModel::has_anchored_loader_events(config).then(|| {
            if ranges.is_empty() {
                SourceModel::loader_positions(source, Some(tokens))
            } else {
                loader_bytes = source.len();
                SourceModel::loader_positions(source, None)
            }
        });
        self.last_lexed_bytes = scanned.saturating_add(loader_bytes);
        self.total_lexed_bytes = self.total_lexed_bytes.saturating_add(self.last_lexed_bytes);
        let start = source.floor_char_boundary(previous_len.saturating_sub(6));
        self.constructed |= source[start..].contains(r"\csname");
        let (_, exports) = ExportBatch {
            source,
            config,
            ranges,
            tokens: TokenView::Slice(tokens),
            keep,
            revision,
            previous_len,
            raw: &[],
            stable: source.len() - scanned,
            unchanged_input: 0,
            replaced: false,
            has_names: self.constructed,
            shared: None,
            loaders: loaders.as_ref(),
            supplied: false,
        }
        .execute(&mut self.state, None, 0);
        exports
            .0
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?)))
            .collect()
    }
}

struct ExportBatch<'a> {
    raw: &'a [SourceToken],
    source: &'a str,
    config: &'a Config,
    ranges: &'a [Range<usize>],
    tokens: TokenView<'a>,
    keep: usize,
    stable: usize,
    unchanged_input: usize,
    revision: SourceRevision,
    replaced: bool,
    has_names: bool,
    shared: Option<&'a Arc<Vec<Range<usize>>>>,
    previous_len: usize,
    loaders: Option<&'a LoaderPositions>,
    supplied: bool,
}

impl<'a> ExportBatch<'a> {
    fn incomplete_projection(&self, run: &mut ExportRun<'_>, at: usize) -> Option<ProjectExports> {
        let Self {
            source,
            config,
            ranges,
            raw,
            ..
        } = *self;
        let (extra, _) = match syntax::protection_snapshot(source, config, None, None, None) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                run.state.checkpoint = Checkpoints::default();
                let failed =
                    SourceModel::failed_document(SourceDocument::new(source), config, &error);
                return Some(failed.semantic.into_exports());
            }
        };
        if extra.iter().all(|range| {
            ranges
                .get(ranges.partition_point(|known| known.end <= range.start))
                .is_some_and(|known| known.start <= range.start && known.end >= range.end)
        }) {
            return None;
        }
        let mut effective = ranges.to_vec();
        effective.extend(extra);
        crate::ranges::merge_ranges(&mut effective);
        let mut projected = TokenPages::default();
        crate::lexical_index::project_tail(source, &effective, raw, 0, |block| {
            for token in block {
                projected.push(token);
            }
        });
        let mut corrected = ExportState {
            checkpoint: std::mem::take(&mut run.state.checkpoint),
            requires_validation: true,
            ..ExportState::default()
        };
        let (verified, exports) = ExportBatch {
            ranges: &effective,
            tokens: TokenView::Pages(&projected),
            keep: 0,
            stable: 0,
            unchanged_input: 0,
            shared: None,
            supplied: false,
            ..*self
        }
        .execute(&mut corrected, None, run.proof_bytes);
        run.last_semantic_start = verified.last_semantic_start;
        run.proof_bytes = verified.proof_bytes;
        run.progress = verified.progress;
        while corrected
            .checkpoint
            .as_ref()
            .is_some_and(|saved| saved.end > at)
        {
            corrected.checkpoint.rewind();
        }
        run.state.checkpoint = corrected.checkpoint;
        Some(exports)
    }

    fn execute(
        self,
        state: &'a mut ExportState,
        displaced: Option<EndMemo>,
        proof_bytes: usize,
    ) -> (ExportRun<'a>, ProjectExports) {
        let Self {
            source,
            config,
            ranges,
            tokens,
            keep,
            stable,
            unchanged_input,
            revision,
            replaced,
            has_names,
            shared,
            previous_len,
            loaders,
            supplied,
            ..
        } = self;
        state.positions.update(source, tokens, keep);
        let mut run = ExportRun {
            state,
            source,
            config,
            ranges,
            tokens,
            stable,
            revision,
            replaced,
            proof_bytes,
            reads: ReaderFootprint::default(),
            decision: ExportDecision::Initial,
            last_semantic_start: 0,
            memo_status: "cold",
            progress: ExportProgress::default(),
        };
        if replaced {
            run.state.sites.pending_name = None;
            run.state.sites.pending_group = None;
        }
        let incomplete = run
            .state
            .sites
            .extend(
                source,
                tokens,
                &run.state.positions,
                keep,
                stable,
                has_names,
            )
            .or_else(|| {
                let token = tokens.last()?;
                (token.kind == SourceTokenKind::Control && token.span.len() == 1)
                    .then_some((token.span.start, "open-control"))
            });
        if let Some((at, reason)) = incomplete
            && supplied
            && let Some(result) = self.incomplete_projection(&mut run, at)
        {
            run.state.memo = None;
            run.memo_status = "incomplete-projection";
            run.state.requires_validation = true;
            run.progress.suspend(at, reason);
            run.progress.reject(at, "projection-changed");
            run.progress.end = source.len();
            run.decision = ExportDecision::IncompleteReader;
            return (run, result);
        }
        let has_names = has_names
            && run
                .state
                .sites
                .pending_name
                .as_ref()
                .is_none_or(|pending| pending.no_terminator.is_none());
        let constructed = has_names
            && run.state.prepare_names(
                source,
                config,
                ranges,
                if run.state.requires_validation || replaced {
                    0
                } else {
                    stable.max(unchanged_input)
                },
                revision,
                shared,
            );
        let expansion = run.state.expansion.as_deref().filter(|_| constructed);
        run.reads = run.state.sites.resolve(source, tokens, expansion);
        if let Some((at, reason)) = incomplete {
            run.reads.unfinished = true;
            run.reads.block(at, reason);
        }
        let result = run.execute(previous_len, displaced, loaders, constructed);
        if incomplete.is_some() {
            run.decision = ExportDecision::IncompleteReader;
            run.memo_status = "incomplete";
        }
        (run, result)
    }
}

struct ExportRun<'a> {
    state: &'a mut ExportState,
    source: &'a str,
    config: &'a Config,
    ranges: &'a [Range<usize>],
    tokens: TokenView<'a>,
    stable: usize,
    revision: SourceRevision,
    replaced: bool,
    reads: ReaderFootprint,
    decision: ExportDecision,
    last_semantic_start: usize,
    memo_status: &'static str,
    proof_bytes: usize,
    progress: ExportProgress,
}

impl ExportProgress {
    fn memo_guard(&self, tokens: TokenView<'_>, source_len: usize) -> Option<usize> {
        let after = tokens.partition_point(|token| token.span.start < self.end);
        let mut guards = tokens.iter_from(after).filter(|token| {
            token.span.end < source_len
                && !matches!(
                    token.kind,
                    SourceTokenKind::Space | SourceTokenKind::Newline | SourceTokenKind::Comment
                )
        });
        let guard = if self.closed_declaration == Some(self.end) && self.pending_at.is_none() {
            guards.next()
        } else {
            guards.next_back()
        }?;
        Some(guard.span.end)
    }
}

impl ExportRun<'_> {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    fn segment_closed(&self) -> bool {
        if self.progress.pending_at.is_some()
            || self.progress.rejected.is_some()
            || self.reads.blocked.is_some()
            || self.reads.unfinished
            || self.state.requires_validation
            || !self.progress.checkpointing
            || self.progress.read_through > self.progress.end
            || self
                .ranges
                .last()
                .is_some_and(|range| range.end > self.progress.end)
        {
            return false;
        }
        let saved = self.state.checkpoint.as_ref();
        if let Some(saved) = saved {
            if saved.end != self.progress.end
                || !saved.semantic_settings.matches(self.config)
                || saved.execution.scopes.len() != 1
                || !saved.execution.conditions.is_empty()
                || !saved.execution.conditional_proofs.is_empty()
                || saved
                    .execution
                    .context
                    .at(saved.end)
                    .environment()
                    .is_some()
            {
                return false;
            }
        } else if self.progress.end != 0 || self.progress.stop_after != 0 {
            return false;
        }
        true
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
impl ProjectExportIndex {
    fn closed_tail(&self, mut tail: &str, config: &Config) -> bool {
        let saved = self.published.checkpoint.as_ref();
        loop {
            tail = tail.trim_start_matches(|ch: char| {
                ch.is_alphanumeric()
                    || ch.is_ascii_whitespace()
                    || matches!(ch, '.' | ',' | '!' | '?')
            });
            if tail.is_empty() {
                return true;
            }
            let Some((name @ ("input" | "include"), end)) = syntax::command_at(tail, 0) else {
                return false;
            };
            if config.syntax.commands.contains_key(name)
                || config.syntax.conditions.iter().any(|entry| entry == name)
                || saved.is_some_and(|checkpoint| checkpoint.execution.bindings.contains_key(name))
            {
                return false;
            }
            let Some(limit) = syntax::arguments::braced_reader_end(tail, end, "m") else {
                return false;
            };
            let Some(operand) = tail[end..limit - 1].trim_ascii_start().strip_prefix('{') else {
                return false;
            };
            if operand.is_empty()
                || syntax::input_package(operand).is_some()
                || !operand
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || "./_-".contains(ch))
            {
                return false;
            }
            tail = &tail[limit..];
        }
    }
}

impl ExportRun<'_> {
    fn select_checkpoint(&mut self, resumable: bool, previous_len: usize) {
        let state = &mut *self.state;
        let Self {
            source,
            config,
            ranges,
            tokens,
            stable,
            replaced,
            ..
        } = *self;
        self.decision = if !resumable {
            ExportDecision::ImportedEvents
        } else if replaced {
            ExportDecision::Replaced
        } else if previous_len == 0 {
            ExportDecision::Initial
        } else {
            ExportDecision::Unsettled
        };
        let mut verified = None;
        let revision = self.revision;
        let proof_bytes = &mut self.proof_bytes;
        while let Some(saved) = state.checkpoint.as_ref() {
            let aligned = saved.aligned(tokens);
            if !resumable || !saved.semantic_settings.matches(config) {
                if resumable {
                    self.decision = ExportDecision::Settings;
                }
                state.checkpoint = Checkpoints::default();
                break;
            }
            if self.reads.blocked.is_some_and(|(at, _)| saved.end > at) {
                state.checkpoint.rewind();
                continue;
            }
            if aligned
                && !state.requires_validation
                && saved.end <= stable
                && (!replaced || state.memo.is_some())
            {
                self.decision = if replaced {
                    ExportDecision::Revalidated
                } else {
                    ExportDecision::Resumed
                };
                break;
            }
            if aligned && saved.end <= revision.end && saved.proof.matches_ranges(ranges) {
                let matches = if saved.end == revision.end {
                    saved.proof.matches_revision(revision)
                } else {
                    let mask = *verified.get_or_insert_with(|| {
                        state
                            .checkpoint
                            .verified_prefixes(source, revision, proof_bytes)
                    });
                    mask & (1 << state.checkpoint.earlier().len()) != 0
                };
                if matches {
                    self.decision = ExportDecision::Revalidated;
                    break;
                }
            }
            self.decision = if replaced {
                ExportDecision::Replaced
            } else {
                ExportDecision::Projection
            };
            state.checkpoint.rewind();
        }
        state.requires_validation = false;
        self.last_semantic_start = state.checkpoint.as_ref().map_or(0, |saved| saved.end);
    }

    fn restore_suffix(&mut self, displaced: Option<EndMemo>, eligible: bool) -> bool {
        let state = &mut *self.state;
        let before_suffix = self.proof_bytes;
        let suffix_hit = if eligible
            && self.reads.through == 0
            && let Some(memo) = displaced
            && let Some(entry) = state.checkpoint.as_ref()
            && memo.settings.matches(self.config)
            && let Some(rebased) = memo.rebase_suffix(
                entry,
                self.source,
                self.revision,
                self.ranges,
                &mut self.proof_bytes,
            ) {
            state.memo = Some(rebased);
            true
        } else {
            false
        };
        self.progress.suffix_bytes = self.proof_bytes - before_suffix;
        suffix_hit
    }

    fn execute(
        &mut self,
        previous_len: usize,
        displaced: Option<EndMemo>,
        loaders: Option<&LoaderPositions>,
        constructed: bool,
    ) -> ProjectExports {
        let Self {
            source,
            config,
            tokens,
            stable,
            replaced,
            ..
        } = *self;
        let resumable = export_reuse::ExportProjection::resumable(config);
        self.select_checkpoint(resumable, previous_len);
        let eligible = resumable && !self.reads.unfinished;
        let suffix_hit = self.restore_suffix(displaced, eligible);
        let state = &mut *self.state;
        let prior = state.memo.take();
        let mut resume = None;
        let mut validated_through = 0;
        self.memo_status = if !resumable {
            "imports"
        } else if self.reads.unfinished {
            "unfinished-operand"
        } else if let Some(mut saved) = prior {
            let last_reader = state
                .positions
                .last_reader(source, tokens)
                .max(self.reads.dynamic_stop);
            if !saved.settings.matches(config) {
                "settings"
            } else if !suffix_hit && saved.read_through > stable {
                "projection"
            } else if !self.reads.agrees(&saved.dynamic, saved.end) {
                "construction-changed"
            } else if saved.stop_after != last_reader {
                let next = tokens.partition_point(|token| token.span.end <= saved.end);
                if !replaced
                    && self.reads.blocked.is_none()
                    && saved.end > self.last_semantic_start
                    && next < last_reader
                    && tokens
                        .get(next)
                        .is_some_and(|token| token.span.start >= saved.end)
                    && let Some(execution) = saved.execution
                {
                    validated_through = saved.read_through;
                    self.last_semantic_start = saved.end;
                    self.decision = ExportDecision::Continued;
                    resume = Some(ExportResume {
                        end: saved.end,
                        execution,
                        proof_through: saved.verified_execution.then_some(validated_through),
                    });
                    "continued"
                } else {
                    "new-reader"
                }
            } else {
                self.memo_status = if suffix_hit { "suffix" } else { "hit" };
                self.decision = ExportDecision::SameEnd;
                self.progress.end = self.last_semantic_start;
                self.progress.stop_after = saved.stop_after;
                self.progress.checkpointing = !suffix_hit
                    && saved.end == self.last_semantic_start
                    && saved.execution.is_none()
                    && self.reads.blocked.is_none();
                self.progress.stopped = true;
                if let Some((at, reason)) = self.reads.blocked {
                    self.progress.pending_at = Some(at);
                    self.progress.reject(at, reason);
                    saved.execution = None;
                }
                let result = saved.exports.clone();
                state.memo = Some(saved);
                return result;
            }
        } else if replaced {
            "replaced"
        } else {
            "cold"
        };
        self.interpret(
            constructed,
            loaders,
            resumable,
            eligible,
            resume,
            validated_through,
        )
    }

    fn interpret(
        &mut self,
        constructed: bool,
        loaders: Option<&LoaderPositions>,
        resumable: bool,
        eligible: bool,
        resume: Option<ExportResume>,
        validated_through: usize,
    ) -> ProjectExports {
        let Self {
            source,
            config,
            ranges,
            tokens,
            revision,
            ..
        } = *self;
        let state = &mut *self.state;
        let settings = resumable.then(|| state.effects.prepare(config));
        let journal = settings.as_ref().map(|settings| ExportJournal {
            resume,
            capture: eligible && self.reads.blocked.is_none(),
            barrier: self.reads.blocked,
            settings: Arc::clone(settings),
            effects: &mut state.effects,
            checkpoints: &mut state.checkpoint,
            proof_bytes: &mut self.proof_bytes,
            ranges,
        });
        let (semantic, mut end) = state.positions.analyze(
            source,
            config,
            tokens,
            loaders,
            state.sites.facts(state.expansion.as_deref(), constructed),
            journal,
        );
        end.suffix_bytes = self.progress.suffix_bytes;
        if let Some((at, reason)) = self.reads.blocked {
            if self.reads.unfinished {
                end.suspend(at, reason);
            } else {
                end.pending_at = Some(end.pending_at.map_or(at, |prior| prior.min(at)));
            }
            if end.rejected.is_none_or(|(offset, _)| at < offset) {
                end.rejected = Some((at, reason));
            }
        }
        self.progress = end;
        let result = semantic.into_exports();
        if eligible {
            if let Some(reason) = self.progress.pending {
                self.memo_status = reason;
            } else if !self.progress.stopped {
                self.memo_status = "eof";
            } else if let Some(guard) = self.progress.memo_guard(tokens, source.len()) {
                let suffix = state
                    .checkpoint
                    .as_ref()
                    .filter(|last| {
                        last.end == self.progress.end
                            && self.reads.through == 0
                            && self.progress.read_through <= last.end
                    })
                    .and_then(|_| state.checkpoint.earlier().last())
                    .and_then(|(entry, _)| {
                        ExportSuffix::capture(entry, source, ranges, &mut self.proof_bytes)
                    });

                state.memo = Some(EndMemo {
                    revision,
                    suffix,
                    end: self.progress.end,
                    execution: self.progress.execution.take(),
                    verified_execution: self.progress.verified_execution
                        && self.reads.dynamic.is_none()
                        && self.reads.blocked.is_none()
                        && self.reads.through == 0,
                    stop_after: self.progress.stop_after,
                    read_through: validated_through
                        .max(guard)
                        .max(self.progress.read_through)
                        .max(self.reads.through),
                    dynamic: std::mem::take(&mut self.reads.dynamic),
                    settings: settings.expect("eligible export journal"),
                    exports: result.clone(),
                });
            } else {
                self.memo_status = "lookahead";
            }
        }
        self.progress.execution = None;
        result
    }
}

#[derive(Default)]
struct ReaderSites {
    next: usize,
    through: usize,
    wrapper: Option<usize>,
    names: Vec<Construction>,
    pending_name: Option<PendingName>,
    pending_group: Option<syntax::BraceCursor>,
    resolved: Option<Box<ResolvedPrefix>>,
    transparent_next: usize,
    transparent: std::collections::HashSet<usize>,
}

struct PendingName {
    end: usize,
    cursor: syntax::NameCursor,
    no_terminator: Option<usize>,
}

impl PendingName {
    fn advance(&mut self, source: &str) -> Option<usize> {
        let finish = self.cursor.advance(source, syntax::command_at);
        if finish.is_none()
            && let Some(through) = self.no_terminator
        {
            let needle = r"\endcsname";
            let start = source.floor_char_boundary(through.saturating_sub(needle.len() - 1));
            self.no_terminator = (!source[start..].contains(needle)).then_some(source.len());
        }
        finish
    }
}

struct ResolvedPrefix {
    lineage: Option<Arc<()>>,
    count: usize,
    reads: ReaderFootprint,
}

struct Construction {
    index: usize,
    finish: usize,
    literal: bool,
}

impl ReaderSites {
    fn extend(
        &mut self,
        source: &str,
        tokens: TokenView<'_>,
        positions: &ExportReaderPositions,
        keep: usize,
        stable: usize,
        has_names: bool,
    ) -> Option<(usize, &'static str)> {
        let pending = self.pending_name.take();
        let mut group_cursor = self.pending_group.take();
        if self.through != 0 && self.through >= stable {
            *self = Self::default();
        }
        let next = keep.min(self.next);
        let transparent = keep.min(self.transparent_next);
        self.transparent_next = tokens.len();
        self.wrapper = None;
        let begin = positions
            .transparent
            .partition_point(|&index| index < transparent);
        for &index in &positions.transparent[begin..] {
            let token = tokens.at(index);
            let group = token.control(source).and_then(|(name, end)| {
                let start = syntax::token_list_argument_start(source, name, end)?;
                syntax::BraceCursor::read(&mut group_cursor, source, start)
            });
            if let Some(group) = group {
                self.through = self.through.max(group.end);
                self.transparent.extend([group.start, group.end - 1]);
            } else if self.wrapper.is_none() {
                self.wrapper = Some(token.span.start);
                self.transparent_next = index;
            }
        }
        if self.wrapper.is_some() {
            self.pending_group = group_cursor;
        }
        if has_names {
            let begin = positions.readers.partition_point(|&index| index < next);
            let mut pending = pending;
            let mut outer_end = 0;
            for &index in &positions.readers[begin..] {
                let token = tokens.at(index);
                let Some((name, end)) = token.control(source) else {
                    continue;
                };
                if name.trim_end_matches('*') != "csname" {
                    continue;
                }
                if name != "csname" {
                    self.names.push(Construction {
                        index,
                        finish: end,
                        literal: false,
                    });
                    self.through = self.through.max(end);
                    continue;
                }
                if token.span.start < outer_end {
                    self.names.push(Construction {
                        index,
                        finish: outer_end,
                        literal: false,
                    });
                    continue;
                }
                let mut open = pending
                    .take()
                    .filter(|saved| saved.end == end)
                    .unwrap_or_else(|| PendingName {
                        end,
                        cursor: syntax::NameCursor::new(end),
                        no_terminator: Some(0),
                    });
                let Some(finish) = open.advance(source) else {
                    self.pending_name = Some(open);
                    self.next = index;
                    return Some((token.span.start, "open-construction"));
                };
                outer_end = finish;
                self.through = self.through.max(finish);
                let literal = source[end..finish]
                    .strip_suffix(r"\endcsname")
                    .is_some_and(|name| !name.contains(['\\', '%', '#', '{', '}']));
                self.names.push(Construction {
                    index,
                    finish,
                    literal,
                });
            }
        }
        self.next = tokens.len();
        None
    }

    fn facts<'a>(&'a self, expansion: Option<&'a NameExpansion>, active: bool) -> ExportFacts<'a> {
        ExportFacts {
            transparent: &self.transparent,
            constructed: expansion
                .filter(|_| active)
                .map(|state| state.index.constructed_commands()),
        }
    }

    fn resolve(
        &mut self,
        source: &str,
        tokens: TokenView<'_>,
        expansion: Option<&NameExpansion>,
    ) -> ReaderFootprint {
        let mut prefix = self
            .resolved
            .take()
            .filter(|saved| match (&saved.lineage, expansion) {
                (Some(old), Some(current)) => Arc::ptr_eq(old, &current.lineage),
                (None, None) => true,
                _ => false,
            });
        let mut reads = prefix
            .as_mut()
            .map_or_else(ReaderFootprint::default, |saved| {
                std::mem::take(&mut saved.reads)
            });
        let first = prefix.as_ref().map_or(0, |saved| saved.count);
        let facts = self.facts(expansion, true);
        for site in &self.names[first..] {
            let start = tokens.at(site.index).span.start;
            if site.finish == source.len() {
                reads.unfinished = true;
                reads.block(start, "extendible-name");
            }
            if let Some((name, finish)) = facts.command(start) {
                if *finish != site.finish {
                    reads.unfinished = true;
                    reads.block(start, "construction-extent");
                }
                Arc::make_mut(reads.dynamic.get_or_insert_with(Arc::default)).push((
                    start,
                    name.clone(),
                    *finish,
                ));
                reads.dynamic_stop = site.index + 1;
            } else if !site.literal {
                reads.block(start, "unresolved-name");
            }
        }
        if !reads.unfinished && !self.names.is_empty() {
            let saved = prefix.get_or_insert_with(|| {
                Box::new(ResolvedPrefix {
                    lineage: expansion.map(|state| Arc::clone(&state.lineage)),
                    count: 0,
                    reads: ReaderFootprint::default(),
                })
            });
            saved.count = self.names.len();
            saved.reads = reads.clone();
            self.resolved = prefix;
        }
        reads.through = self.through;
        if let Some(start) = self.wrapper {
            reads.unfinished = true;
            reads.block(start, "open-token-list");
        }
        reads
    }
}

type DynamicNames = Option<Arc<Vec<(usize, String, usize)>>>;

#[derive(Clone, Default)]
struct ReaderFootprint {
    dynamic: DynamicNames,
    dynamic_stop: usize,
    through: usize,
    blocked: Option<(usize, &'static str)>,
    unfinished: bool,
}

impl ReaderFootprint {
    fn block(&mut self, start: usize, reason: &'static str) {
        if self.blocked.is_none_or(|(offset, _)| start < offset) {
            self.blocked = Some((start, reason));
        }
    }

    fn agrees(&self, saved: &DynamicNames, end: usize) -> bool {
        fn before(names: &DynamicNames, end: usize) -> &[(usize, String, usize)] {
            let entries = names.as_deref().map_or(&[][..], Vec::as_slice);
            &entries[..entries.partition_point(|&(start, _, _)| start < end)]
        }
        matches!((&self.dynamic, saved), (Some(left), Some(right)) if Arc::ptr_eq(left, right))
            || before(&self.dynamic, end) == before(saved, end)
    }
}
