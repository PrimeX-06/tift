use super::passive_runs::PassiveRuns;

use super::reader_state::BindingPages;
use super::{
    CompiledSyntax, Config, FormatError, RawReaderEvidence, conditional_candidate_at,
    conditional_environment_spellings, environment_definition_spellings, is_protected,
    raw_reader_evidence,
};
use crate::code_layout::{Expl3Mode, MacroMode};
use crate::config::ProtectConfig;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use crate::lexical_index::SourceTokens;
use crate::lexical_index::{DefinitionTokens, SourceToken, SourceTokenKind};
use crate::source::dependencies::SourceRevision;
use std::ops::Range;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum EnvironmentReader {
    #[default]
    Ordinary,
    Data(u16),
    Verbatim,
}

/// Sparse overrides for locally declared environment readers. Depth follows
/// the same groups as the scanner's signature bindings.
#[derive(Clone, Default)]
pub(super) struct EnvironmentReaders {
    scopes: Vec<(usize, BindingPages<EnvironmentReader>)>,
}

impl EnvironmentReaders {
    pub(super) fn get(&self, name: &str) -> EnvironmentReader {
        self.scopes
            .iter()
            .rev()
            .find_map(|(_, readers)| readers.get(name))
            .copied()
            .unwrap_or_default()
    }

    pub(super) fn assign(&mut self, depth: usize, name: &str, reader: EnvironmentReader) {
        if depth == 0 {
            for (_, readers) in &mut self.scopes {
                readers.remove(name);
            }
            if reader == EnvironmentReader::Ordinary {
                return;
            }
        } else if self.get(name) == reader {
            return;
        }
        let index = self.scopes.partition_point(|(level, _)| *level < depth);
        if self
            .scopes
            .get(index)
            .is_none_or(|(level, _)| *level != depth)
        {
            self.scopes.insert(index, (depth, BindingPages::default()));
        }
        *self.scopes[index].1.get_or_insert(name, reader) = reader;
    }

    pub(super) fn leave(&mut self, depth: usize) {
        self.scopes
            .pop_if(|(level, _)| *level == depth && depth != 0);
    }
}

#[derive(Clone, Default)]
pub(super) struct RedefinedCommands {
    names: BindingPages<()>,
    filter: crate::name_filter::NameFilter,
}

#[derive(Default)]
pub(super) struct ScopedEnvironments<'source> {
    slots: Vec<Option<(&'source str, Option<&'source str>)>>,
}

impl<'source> ScopedEnvironments<'source> {
    pub(super) fn get(&mut self, name: &'source str) -> Option<&'source str> {
        if self.slots.is_empty() {
            self.slots.resize(256, None);
        }
        let bytes = name.as_bytes();
        let index = (bytes.len().wrapping_mul(31)
            ^ usize::from(bytes.first().copied().unwrap_or(0))
            ^ (usize::from(bytes.last().copied().unwrap_or(0)) * 7))
            & 255;
        let slot = &mut self.slots[index];
        if let Some((key, environment)) = *slot
            && key == name
        {
            return environment;
        }
        let environment = crate::packages::scoped_environment_for_command(name);
        *slot = Some((name, environment));
        environment
    }
}

impl RedefinedCommands {
    pub(super) fn contains(&self, name: &str) -> bool {
        self.filter.may_contain(name) && self.names.get(name).is_some()
    }

    pub(super) fn insert(&mut self, name: &str) {
        self.filter.insert(name);
        if self.names.get(name).is_none() {
            self.names.get_or_insert(name, ());
        }
    }

    pub(super) fn remove(&mut self, name: &str) {
        self.names.remove(name);
    }
}

/// Shares reader indexes across protection scans of exact prefixes of one string.
pub struct ProtectionTape {
    text: Arc<String>,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    raw: OnceLock<Arc<Vec<SourceToken>>>,
    reader: Mutex<Option<Box<TapeReader>>>,
}

#[derive(Default)]
struct TapeReader {
    index: crate::source_model::ProjectReadIndex,
    hasher: blake3::Hasher,
}

impl ProtectionTape {
    /// Take ownership of the source text for repeated prefix scans.
    #[must_use]
    pub fn new(text: String) -> Self {
        Self {
            text: Arc::new(text),
            #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
            raw: OnceLock::new(),
            reader: Mutex::default(),
        }
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn storage(&self) -> Arc<String> {
        Arc::clone(&self.text)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn owns(&self, text: &Arc<String>) -> bool {
        Arc::ptr_eq(text, &self.text)
    }

    /// Return the prefix ending at byte offset `end`.
    /// Return `None` if `end` is out of bounds or splits a UTF-8 character.
    pub fn prefix(&self, end: usize) -> Option<&str> {
        self.text.get(..end)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    fn raw(&self) -> Option<&Arc<Vec<SourceToken>>> {
        (self.text.len() < crate::lexical_index::AppendLexicalIndex::WINDOW_BYTES).then(|| {
            self.raw
                .get_or_init(|| Arc::new(SourceTokens::new(&self.text, &[]).collect()))
        })
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn export_index(&self) -> crate::source_model::ProjectExportIndex {
        self.raw.get().map_or_else(Default::default, |raw| {
            crate::source_model::ProjectExportIndex::from_tape(Arc::clone(raw))
        })
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn share_tokens(&self, index: &mut crate::source_model::ProjectExportIndex) {
        if let Some(tokens) = self.raw() {
            index.share_prefix(tokens);
        }
    }

    /// Scans an exact prefix, returning `None` for an invalid end or `Some(Err(_))` on a reader failure.
    pub fn ranges(
        &self,
        end: usize,
        config: &Config,
        compiled: Option<&CompiledSyntax>,
    ) -> Option<Result<Vec<Range<usize>>, FormatError>> {
        let source = self.prefix(end)?;
        let mut guard = self
            .reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut isolated = None;
        let slot = if guard
            .as_ref()
            .is_some_and(|reader| reader.index.indexed_end() > end)
        {
            &mut isolated
        } else {
            &mut *guard
        };
        let TapeReader {
            index: reader,
            hasher,
        } = slot.get_or_insert_default().as_mut();
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        if end >= 32 * 1024
            && let Some(tokens) = self.raw()
        {
            reader.share_prefix(tokens);
        }
        let previous = reader.revision();
        hasher.update(&source.as_bytes()[reader.indexed_end()..]);
        let revision = SourceRevision {
            end,
            digest: hasher.finalize(),
        };
        let events = reader.prepare_validated_events(source, config, previous, revision);
        Some(
            reader
                .read_protection(source, &events, config, compiled)
                .map(Arc::unwrap_or_clone),
        )
    }
}

const MAX_MARKER: usize = r"\ProvideDocumentEnvironment".len();

#[derive(Clone, Default)]
pub(super) struct Candidates {
    pub(super) closing: super::protection_branch::ClosingIndex,
    pub(super) passive: Option<(usize, Arc<PassiveRuns>)>,
    definitions: Vec<Range<usize>>,
    branches: Vec<Range<usize>>,
    expl3_end: Option<usize>,
    openings: Vec<usize>,
    first_terminator: Option<usize>,
    first_environment_end: Option<usize>,
    last_condition: usize,
}

#[derive(Clone, Copy)]
pub(super) enum BodyRead {
    Environment,
    Command,
    Invocation,
}

struct BodyEffects {
    direct: bool,
    reads: Box<[(BodyRead, Box<str>)]>,
}

#[derive(Default)]
pub(super) struct DefinitionBodies {
    pub(super) graph: super::DefinitionGraph,
    settings: std::sync::Weak<crate::source::dependencies::ReaderSettings>,
    entries: std::collections::HashMap<Box<str>, BodyEffects>,
    retained: usize,
}

impl DefinitionBodies {
    pub(super) fn bind(&mut self, settings: &Arc<crate::source::dependencies::ReaderSettings>) {
        if self.settings.as_ptr() != Arc::as_ptr(settings) {
            *self = Self {
                settings: Arc::downgrade(settings),
                ..Self::default()
            };
        }
    }

    pub(super) fn resolve(
        &mut self,
        body: &str,
        config: &Config,
        body_config: &mut Option<Config>,
        mut observe: impl FnMut(BodyRead, &str),
    ) -> (bool, bool) {
        if let Some(saved) = self.entries.get(body) {
            for (kind, name) in &saved.reads {
                observe(*kind, name);
            }
            return (saved.direct, true);
        }
        let mut cost = body.len() + size_of::<(Box<str>, BodyEffects)>();
        let remaining = (1024usize * 1024).saturating_sub(self.retained);
        let mut reads = Vec::new();
        let direct =
            super::definition_reader_dependencies(body, config, body_config, |kind, name| {
                observe(kind, name);
                cost += size_of::<(BodyRead, Box<str>)>() + name.len();
                if cost <= remaining {
                    reads.push((kind, Box::<str>::from(name)));
                }
            });
        if cost <= remaining {
            self.entries.insert(
                body.into(),
                BodyEffects {
                    direct,
                    reads: reads.into_boxed_slice(),
                },
            );
            self.retained += cost;
        }
        (direct, false)
    }
}

#[derive(Default)]
pub(super) struct RawReaderPrefix {
    proof: Option<Box<RawReaderProof>>,
    projection: Option<Box<DefinitionProjection>>,
}

struct RawReaderProof {
    protect: ProtectConfig,
    expl3: Expl3Mode,
    macro_bodies: MacroMode,
    end: usize,
    present: bool,
}

#[derive(Default)]
struct DefinitionProjection {
    through: usize,
    partition: crate::lexical_index::AppendProtectedTokens,
    borrowed_len: Option<usize>,
    indexed: bool,
    sites: Vec<u32>,
}

impl RawReaderPrefix {
    pub(super) fn retain_prefix(&mut self, previous: usize) {
        if self
            .proof
            .as_ref()
            .is_some_and(|saved| saved.end > previous)
        {
            self.proof = None;
        }
        if self
            .projection
            .as_ref()
            .is_some_and(|saved| saved.through > previous)
        {
            self.projection = None;
        }
    }

    pub(super) fn project<'a>(
        &'a mut self,
        source: &str,
        previous: usize,
        protected: &[Range<usize>],
        raw: &'a [SourceToken],
    ) -> (DefinitionTokens<'a>, usize) {
        let borrow = protected.is_empty()
            && raw.first().is_some_and(|token| token.span.start == 0)
            && raw
                .last()
                .is_some_and(|token| token.span.end == source.len());
        let projection = self.projection.get_or_insert_default();
        if projection.through > previous
            || projection.through > source.len()
            || projection.borrowed_len.is_some() != borrow
        {
            **projection = DefinitionProjection::default();
        }
        projection.through = source.len();
        let (tokens, keep, bytes) = if borrow {
            let old = projection
                .borrowed_len
                .replace(raw.len())
                .unwrap_or_default();
            (raw, old.saturating_sub(1).min(raw.len()), 0)
        } else {
            projection.partition.update(source, protected, raw)
        };
        let sites = &mut projection.sites;
        if tokens.len() < 256 || u32::try_from(tokens.len()).is_err() {
            sites.clear();
            projection.indexed = false;
            return (DefinitionTokens::full(tokens), bytes);
        }
        let keep = if projection.indexed { keep } else { 0 };
        projection.indexed = true;
        sites.truncate(sites.partition_point(|&index| (index as usize) < keep));
        sites.extend(
            tokens
                .iter()
                .enumerate()
                .skip(keep)
                .filter_map(|(index, token)| {
                    matches!(
                        token.kind,
                        SourceTokenKind::Control
                            | SourceTokenKind::Opaque
                            | SourceTokenKind::OpenGroup
                            | SourceTokenKind::CloseGroup
                    )
                    .then_some(u32::try_from(index).expect("token count fits u32"))
                }),
        );
        (
            DefinitionTokens {
                tokens,
                sites: Some(sites),
            },
            bytes,
        )
    }

    pub(super) fn release_oversized(&mut self) {
        if self.projection.as_ref().is_some_and(|saved| {
            saved.partition.reserved_bytes() + saved.sites.capacity() * size_of::<u32>()
                > 4 * 1024 * 1024
        }) {
            self.projection = None;
        }
    }

    pub(super) fn probe(
        &mut self,
        source: &str,
        previous: usize,
        config: &Config,
    ) -> (bool, usize) {
        let mut start = 0;
        if let Some(proof) = self.proof.as_deref() {
            if proof.end <= previous
                && proof.end <= source.len()
                && proof.protect == config.protect
                && proof.expl3 == config.code.expl3
                && proof.macro_bodies == config.code.macro_bodies
            {
                if proof.present {
                    return (true, 0);
                }
                start = proof.end;
            } else {
                self.proof = None;
            }
        }
        let evidence = raw_reader_evidence(&source[start..], config);
        if source.ends_with('\n') && !matches!(evidence, RawReaderEvidence::Pending) {
            let proof = self.proof.get_or_insert_with(|| {
                Box::new(RawReaderProof {
                    protect: config.protect.clone(),
                    expl3: config.code.expl3,
                    macro_bodies: config.code.macro_bodies,
                    end: 0,
                    present: false,
                })
            });
            proof.end = source.len();
            proof.present = matches!(evidence, RawReaderEvidence::Present);
        }
        (
            !matches!(evidence, RawReaderEvidence::Absent),
            source.len() - start,
        )
    }
}

impl Candidates {
    fn scan(text: &str) -> Option<Self> {
        let mut candidates = Self::default();
        candidates.extend(text, 0)?;
        Some(candidates)
    }

    fn extend(&mut self, text: &str, previous: usize) -> Option<()> {
        static CONTROLS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"\\(?:end|csname|if|MH_if|newif|ltx@newif)")
                .expect("branch controls")
        });
        let restart = text.floor_char_boundary(previous.saturating_sub(MAX_MARKER - 1));
        let tail = &text[restart..];
        self.closing.extend(text, restart);
        if self.openings.len() <= 2048 {
            let from = text.floor_char_boundary(previous.saturating_sub(r"\begin".len() - 1));
            for (at, marker) in text[from..].match_indices(r"\begin") {
                if from + at + marker.len() > previous {
                    self.openings.push(from + at);
                    if self.openings.len() > 2048 {
                        break;
                    }
                }
            }
        }
        for marker in CONTROLS.find_iter(tail) {
            let end = restart + marker.end();
            if matches!(marker.as_str(), r"\end" | r"\csname") {
                self.first_terminator.get_or_insert(end);
            }
            if marker.as_str() == r"\end" {
                if self.first_environment_end.is_none()
                    && text[end..]
                        .chars()
                        .next()
                        .is_some_and(|next| matches!(next, '{' | '%') || next.is_whitespace())
                {
                    self.first_environment_end = Some(end);
                }
            } else {
                self.last_condition = self.last_condition.max(end);
            }
        }
        for (pattern, ranges) in [
            (environment_definition_spellings(), &mut self.definitions),
            (conditional_environment_spellings(), &mut self.branches),
        ] {
            for marker in pattern.find_iter(tail) {
                if restart + marker.end() <= previous {
                    continue;
                }
                if ranges.len() == 2048 {
                    return None;
                }
                ranges.push(restart + marker.start()..restart + marker.end());
            }
        }
        if self.expl3_end.is_none() {
            self.expl3_end = tail
                .find(r"\ExplSyntaxOn")
                .map(|at| restart + at + r"\ExplSyntaxOn".len());
        }
        Some(())
    }

    pub(super) fn can_open(&self, source: &str) -> bool {
        self.openings
            .first()
            .is_some_and(|start| *start + r"\begin".len() <= source.len())
    }

    pub(super) fn openings(&self) -> Option<&[usize]> {
        (self.openings.len() <= 2048).then_some(&self.openings)
    }

    pub(super) fn definition_sites(&self) -> impl Iterator<Item = usize> + '_ {
        self.definitions.iter().map(|marker| marker.start)
    }

    pub(super) fn has_definition(
        &self,
        source: &str,
        config: &Config,
        ranges: &[Range<usize>],
    ) -> bool {
        let mut implicit = None;
        self.definitions
            .iter()
            .take_while(|marker| marker.end <= source.len())
            .any(|marker| {
                !is_protected(marker.start, ranges)
                    || config.code.expl3.protected()
                        && self.expl3_end.is_some_and(|end| end <= source.len())
                    || config.code.expl3 == Expl3Mode::Preserve
                        && *implicit.get_or_insert_with(|| source.contains(r"\ProvidesExpl"))
            })
    }

    pub(super) fn has_branch(&self, source: &str, ranges: &[Range<usize>]) -> bool {
        self.branches
            .iter()
            .take_while(|marker| marker.end <= source.len())
            .any(|marker| conditional_candidate_at(source, ranges, marker.clone()))
    }

    pub(super) fn branch_window(
        &self,
        source: &str,
        grammar: &CompiledSyntax,
        may_construct: bool,
    ) -> super::protection_branch::Window {
        let mut window = super::protection_branch::Window::new(
            self.branch_limit(source, grammar),
            may_construct,
        );
        if grammar.specials.is_empty() && !source.ends_with('\\') {
            if !self.can_open(source)
                && self
                    .first_environment_end
                    .is_none_or(|end| end >= source.len())
            {
                window.limit = 0;
            } else if grammar.condition.is_none() {
                window.last_condition = self.last_condition;
            }
        }
        window
    }

    pub(super) fn branch_limit(&self, source: &str, grammar: &CompiledSyntax) -> usize {
        if self.first_terminator.is_some_and(|end| end <= source.len()) {
            return source.len();
        }
        let limit = self.closing_limit(source, grammar);
        if grammar.specials.is_empty()
            && !source.ends_with('\\')
            && self.openings.first().is_none_or(|&start| start >= limit)
        {
            return 0;
        }
        limit
    }

    fn closing_limit(&self, source: &str, grammar: &CompiledSyntax) -> usize {
        if source.ends_with('\n') {
            return self.closing.token_start_limit(source, grammar);
        }
        if source.ends_with('\\') {
            return source.len();
        }
        let Some(line) = memchr::memrchr(b'\n', source.as_bytes()).map(|at| at + 1) else {
            return source.len();
        };
        let limit = self.closing.token_start_limit(&source[..line], grammar);
        let tail = &source[line..];
        if limit == line
            || tail.contains(r"\fi")
            || tail.contains(r"\MH_fi:")
            || tail.contains(r"\csname")
        {
            return source.len();
        }
        limit
    }
}

#[derive(Clone, Default)]
pub(super) struct MarkerCursor {
    end: usize,
    positions: Option<Candidates>,
}

impl MarkerCursor {
    pub(super) fn update(
        &mut self,
        source: &str,
        verified_prefix: Option<usize>,
    ) -> Option<&Candidates> {
        if self.end == 0 || verified_prefix.is_none_or(|verified| self.end > verified) {
            self.positions = Candidates::scan(source);
        } else if source.len() != self.end
            && let Some(positions) = &mut self.positions
            && positions.extend(source, self.end).is_none()
        {
            self.positions = None;
        }
        self.end = source.len();
        if (32 * 1024..=4 * 1024 * 1024).contains(&source.len())
            && let Some(positions) = &mut self.positions
            && positions
                .passive
                .as_ref()
                .is_none_or(|(old, _)| source.len() >= old + 8192)
            && let Some(end) = memchr::memrchr(b'\n', source.as_bytes()).map(|at| at + 1)
            && end >= 32 * 1024
            && positions
                .passive
                .as_ref()
                .is_none_or(|(old, _)| end >= old + 8192)
        {
            let (covered, runs) = positions.passive.get_or_insert_with(Default::default);
            Arc::make_mut(runs).extend(&source[..end]);
            *covered = end;
        }
        self.positions.as_ref()
    }
}
