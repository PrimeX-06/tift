use super::passive_runs::PassiveRuns;

use super::{
    CompiledSyntax, Config, FormatError, ReaderScan, conditional_candidate_at,
    conditional_environment_spellings, environment_definition_spellings, is_protected,
    may_reference_raw_reader, protected_ranges_indexed,
};
use crate::config::ProtectConfig;
use crate::lexical_index::{RawTokenStream, SourceToken, SourceTokenKind, SourceTokens};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum EnvironmentReader {
    #[default]
    Ordinary,
    Data(u16),
    Verbatim,
}

/// Sparse overrides for locally declared environment readers. Depth follows
/// the same groups as the scanner's signature bindings.
#[derive(Default)]
pub(super) struct EnvironmentReaders {
    scopes: Vec<(usize, HashMap<String, EnvironmentReader>)>,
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
            self.scopes.insert(index, (depth, HashMap::new()));
        }
        self.scopes[index].1.insert(name.to_owned(), reader);
    }

    pub(super) fn leave(&mut self, depth: usize) {
        self.scopes
            .pop_if(|(level, _)| *level == depth && depth != 0);
    }
}

#[derive(Default)]
pub(super) struct RedefinedCommands {
    names: HashSet<String>,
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
        self.filter.may_contain(name) && self.names.contains(name)
    }

    pub(super) fn insert(&mut self, name: String) {
        self.filter.insert(&name);
        self.names.insert(name);
    }

    pub(super) fn remove(&mut self, name: &str) {
        self.names.remove(name);
    }
}

/// Shares reader indexes across protection scans of exact prefixes of one string.
pub struct ProtectionTape {
    text: String,
    candidates: OnceLock<Option<Candidates>>,
    facts: OnceLock<TapeFacts>,
}

impl ProtectionTape {
    /// Owns the source; reader indexes are built on first use.
    #[must_use]
    pub const fn new(text: String) -> Self {
        Self {
            text,
            candidates: OnceLock::new(),
            facts: OnceLock::new(),
        }
    }

    /// Borrows a prefix ending at a UTF-8 boundary, or returns `None` for an invalid end.
    pub fn prefix(&self, end: usize) -> Option<&str> {
        self.text.get(..end)
    }

    /// Scans an exact prefix, returning `None` for an invalid end or `Some(Err(_))` on a reader failure.
    pub fn ranges(
        &self,
        end: usize,
        config: &Config,
        compiled: Option<&CompiledSyntax>,
    ) -> Option<Result<Vec<Range<usize>>, FormatError>> {
        let source = self.prefix(end)?;
        let candidates = self.candidates.get_or_init(|| Candidates::scan(&self.text));
        let facts =
            (end >= 32 * 1024).then(|| self.facts.get_or_init(|| TapeFacts::new(&self.text)));
        let tokens = facts
            .filter(|_| !crate::source_model::SourceModel::has_anchored_loader_events(config))
            .map(|facts| {
                let count = facts.raw.partition_point(|token| token.span.end <= end);
                RefCell::new(RawTokenStream::buffered(source, &facts.raw[..count]))
            });
        Some(protected_ranges_indexed(
            source,
            config,
            compiled,
            Some(&mut Vec::new()),
            ReaderScan {
                raw: tokens.as_ref().map(|tokens| super::RawReaderFacts {
                    tokens,
                    loaders: None,
                }),
                tape: facts,
                ..Default::default()
            },
            candidates.as_ref(),
        ))
    }
}

pub(super) struct TapeFacts {
    pub(super) passive: PassiveRuns,
    raw: Vec<SourceToken>,
    bodies: HashMap<usize, OnceLock<Range<usize>>>,
    groups: OnceLock<HashMap<usize, usize>>,
}

impl TapeFacts {
    fn new(text: &str) -> Self {
        let mut raw = Vec::new();
        let mut bodies = HashMap::new();
        for token in SourceTokens::new(text, &[]) {
            if let Some((name, end)) = token.control(text)
                && matches!(
                    super::unstarred(name),
                    "def"
                        | "gdef"
                        | "edef"
                        | "xdef"
                        | "newcommand"
                        | "renewcommand"
                        | "providecommand"
                )
            {
                bodies.insert(end, OnceLock::new());
            }
            if matches!(
                token.kind,
                SourceTokenKind::Control | SourceTokenKind::OpenGroup | SourceTokenKind::CloseGroup
            ) {
                raw.push(token);
            }
        }
        Self {
            passive: PassiveRuns::new(text),
            raw,
            bodies,
            groups: OnceLock::new(),
        }
    }

    pub(super) fn body(&self, source: &str, name: &str, end: usize) -> Option<Range<usize>> {
        let Some(slot) = self.bodies.get(&end) else {
            return super::macro_body(source, name, end);
        };
        if let Some(range) = slot.get() {
            return (range.end <= source.len()).then(|| range.clone());
        }
        let range = super::macro_body(source, name, end)?;
        let _ = slot.set(range.clone());
        Some(range)
    }

    pub(super) fn group_end(&self, start: usize, limit: usize) -> Option<usize> {
        self.groups
            .get_or_init(|| {
                crate::source_model::SourceModel::literal_group_ends(self.raw.iter().cloned())
            })
            .get(&start)
            .copied()
            .filter(|&end| end <= limit)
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
    first_begin: Option<usize>,
    raw_reader: RawReaderPrefix,
}

#[derive(Default)]
struct RawReaderPrefix(Mutex<Option<(ProtectConfig, Option<usize>)>>);

impl Clone for RawReaderPrefix {
    fn clone(&self) -> Self {
        Self(Mutex::new(
            self.0.lock().expect("raw reader prefix poisoned").clone(),
        ))
    }
}

impl RawReaderPrefix {
    fn may_reference(&self, source: &str, config: &Config) -> bool {
        if source.len() < 32 * 1024 || !source.ends_with('\n') {
            return true;
        }
        let mut prefix = self.0.lock().expect("raw reader prefix poisoned");
        Self::check_suffix(&mut prefix, source, config)
    }

    fn check_suffix(
        memo: &mut Option<(ProtectConfig, Option<usize>)>,
        source: &str,
        config: &Config,
    ) -> bool {
        let (protect, end) = memo.get_or_insert_with(|| (config.protect.clone(), Some(0)));
        if *protect != config.protect {
            return true;
        }
        let Some(suffix) = end.and_then(|end| source.get(end..)) else {
            return true;
        };
        if may_reference_raw_reader(suffix, config) {
            *end = None;
            return true;
        }
        *end = Some(source.len());
        false
    }
}

impl Candidates {
    fn scan(text: &str) -> Option<Self> {
        let mut candidates = Self::default();
        candidates.extend(text, 0)?;
        Some(candidates)
    }

    fn extend(&mut self, text: &str, previous: usize) -> Option<()> {
        let restart = text.floor_char_boundary(previous.saturating_sub(MAX_MARKER - 1));
        let tail = &text[restart..];
        self.closing.extend(text, restart);
        if self.first_begin.is_none() {
            self.first_begin = tail.find(r"\begin").map(|at| restart + at);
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

    pub(super) fn has_definition(
        &self,
        source: &str,
        config: &Config,
        ranges: &[Range<usize>],
    ) -> bool {
        self.definitions
            .iter()
            .take_while(|marker| marker.end <= source.len())
            .any(|marker| {
                !is_protected(marker.start, ranges)
                    || config.protect.expl3 && self.expl3_end.is_some_and(|end| end <= source.len())
            })
            && self.raw_reader.may_reference(source, config)
    }

    pub(super) fn has_branch(&self, source: &str, ranges: &[Range<usize>]) -> bool {
        self.branches
            .iter()
            .take_while(|marker| marker.end <= source.len())
            .any(|marker| conditional_candidate_at(source, ranges, marker.clone()))
    }

    pub(super) fn branch_limit(&self, source: &str, grammar: &CompiledSyntax) -> usize {
        let limit = self.closing_limit(source, grammar);
        if grammar.specials.is_empty()
            && !source.ends_with('\\')
            && self.first_begin.is_none_or(|start| start >= limit)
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
        if (32 * 1024..=1024 * 1024).contains(&source.len())
            && let Some(positions) = &mut self.positions
            && positions
                .passive
                .as_ref()
                .is_none_or(|(old, _)| source.len() >= old + old / 2)
            && let Some(end) = memchr::memrchr(b'\n', source.as_bytes()).map(|at| at + 1)
            && end >= 32 * 1024
            && positions
                .passive
                .as_ref()
                .is_none_or(|(old, _)| end >= old + old / 2)
        {
            positions.passive = Some((end, Arc::new(PassiveRuns::new(&source[..end]))));
        }
        self.positions.as_ref()
    }
}
