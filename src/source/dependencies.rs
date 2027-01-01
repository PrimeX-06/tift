use crate::code_layout::{Expl3Mode, MacroMode};
use crate::config::{Config, ProtectConfig, SyntaxConfig};
use std::sync::Arc;

#[derive(Default)]
pub struct BranchWindows {
    pending: std::collections::BTreeMap<usize, usize>,
    until: usize,
}

impl BranchWindows {
    pub(crate) fn schedule(&mut self, ranges: Vec<std::ops::Range<usize>>) {
        for range in ranges {
            let end = self.pending.entry(range.start).or_default();
            *end = (*end).max(range.end);
        }
    }

    pub(crate) fn advance(&mut self, at: usize) -> bool {
        while let Some(entry) = self
            .pending
            .first_entry()
            .filter(|entry| *entry.key() <= at)
        {
            self.until = self.until.max(entry.remove());
        }
        if self.until <= at {
            self.until = 0;
        }
        self.until != 0
    }

    pub(crate) fn drained(&self) -> bool {
        self.pending.is_empty() && self.until == 0
    }

    pub(crate) fn settled_at(&self, at: usize) -> bool {
        self.pending.is_empty() && self.until <= at
    }
}

pub const HISTORY_LIMIT: usize = 3;
const HISTORY_BYTES: usize = 4 * 1024 * 1024;

pub trait HistoricalCheckpoint {
    fn same_input(&self, other: &Self) -> bool;
    fn estimated_bytes(&self) -> usize;
    fn resumable_history(&self) -> bool {
        true
    }
}

pub struct Checkpoints<State> {
    active: Option<Arc<State>>,
    earlier: Vec<(Arc<State>, usize)>,
}

impl<State> Default for Checkpoints<State> {
    fn default() -> Self {
        Self {
            active: None,
            earlier: Vec::new(),
        }
    }
}

impl<State> Clone for Checkpoints<State> {
    fn clone(&self) -> Self {
        Self {
            active: self.active.clone(),
            earlier: self.earlier.clone(),
        }
    }
}

impl<State: HistoricalCheckpoint> Checkpoints<State> {
    pub(crate) const fn as_ref(&self) -> Option<&Arc<State>> {
        self.active.as_ref()
    }

    pub(crate) fn earlier(&self) -> &[(Arc<State>, usize)] {
        &self.earlier
    }

    pub(crate) fn rewind(&mut self) {
        self.active = self.earlier.pop().map(|(state, _)| state);
    }

    pub(crate) fn publish(&mut self, next: State) {
        let next = Arc::new(next);
        let previous = self.active.take();
        self.earlier.retain(|(entry, _)| !entry.same_input(&next));
        if let Some(previous) = previous
            && !previous.same_input(&next)
            && previous.resumable_history()
        {
            self.retain(previous);
        }
        self.active = Some(next);
    }

    fn retain(&mut self, previous: Arc<State>) {
        let weight = previous.estimated_bytes();
        let Some(mut remaining) = HISTORY_BYTES.checked_sub(weight) else {
            return;
        };
        for index in (0..self.earlier.len()).rev() {
            if let Some(rest) = remaining.checked_sub(self.earlier[index].1) {
                remaining = rest;
            } else {
                self.earlier.remove(index);
            }
        }
        if self.earlier.len() == HISTORY_LIMIT {
            self.earlier.remove(0);
        }
        self.earlier.push((previous, weight));
    }
}

pub fn valid_protection(source: &str, ranges: &[std::ops::Range<usize>]) -> bool {
    ranges
        .iter()
        .all(|range| range.start < range.end && source.get(range.clone()).is_some())
        && ranges.windows(2).all(|pair| pair[0].end <= pair[1].start)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceRevision {
    pub(crate) end: usize,
    pub(crate) digest: blake3::Hash,
}

#[derive(PartialEq, Eq)]
pub enum SourceUpdate {
    Initial,
    Exact,
    Append,
    Replaced,
}

pub struct RevisionScan<'source> {
    source: &'source str,
    hash: blake3::Hasher,
}

impl<'source> RevisionScan<'source> {
    pub(crate) fn new(source: &'source str, prefix: Option<&blake3::Hasher>) -> Self {
        Self {
            source,
            hash: prefix.cloned().unwrap_or_default(),
        }
    }

    pub(crate) fn matches(&mut self, revision: SourceRevision, hashed: &mut usize) -> bool {
        let Ok(start) = usize::try_from(self.hash.count()) else {
            return false;
        };
        let Some(part) = self.source.get(start..revision.end) else {
            return false;
        };
        self.hash.update(part.as_bytes());
        *hashed += part.len();
        self.hash.finalize() == revision.digest
    }

    pub(crate) fn finish(mut self, hashed: &mut usize) -> blake3::Hasher {
        let start = usize::try_from(self.hash.count()).expect("hashed prefix fits the source");
        let rest = &self.source.as_bytes()[start..];
        self.hash.update(rest);
        *hashed += rest.len();
        self.hash
    }
}

impl SourceRevision {
    pub(crate) fn new(source: &str) -> Self {
        Self {
            end: source.len(),
            digest: blake3::hash(source.as_bytes()),
        }
    }

    pub(crate) fn suffix(self, source: &str) -> Option<&str> {
        let (prefix, suffix) = source.split_at_checked(self.end)?;
        (blake3::hash(prefix.as_bytes()) == self.digest).then_some(suffix)
    }

    pub(crate) fn advance(slot: &mut Option<Self>, source: &str) -> SourceUpdate {
        let Some(previous) = *slot else {
            *slot = Some(Self::new(source));
            return SourceUpdate::Initial;
        };
        let bytes = source.as_bytes();
        let (prefix, suffix) = bytes.split_at(previous.end.min(bytes.len()));
        let mut hasher = blake3::Hasher::new();
        hasher.update(prefix);
        let unchanged =
            source.is_char_boundary(previous.end) && hasher.finalize() == previous.digest;
        if unchanged && suffix.is_empty() {
            return SourceUpdate::Exact;
        }
        hasher.update(suffix);
        *slot = Some(Self {
            end: bytes.len(),
            digest: hasher.finalize(),
        });
        if unchanged {
            SourceUpdate::Append
        } else {
            SourceUpdate::Replaced
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ReaderSettings {
    syntax: SyntaxConfig,
    protect: ProtectConfig,
    switches: ProtectionSwitches,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
struct ProtectionSwitches {
    engine: crate::config::EngineProfile,
    tikz: bool,
    code: CodeProtection,
    breaks: BreakProtection,
    align_consecutive: bool,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
struct CodeProtection {
    algorithm2e: bool,
    expl3: Expl3Mode,
    macro_bodies: MacroMode,
}

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
struct BreakProtection {
    enabled: bool,
    pgfplots_tables: bool,
    pgfplots_named_tables: bool,
}

impl From<&Config> for ProtectionSwitches {
    fn from(config: &Config) -> Self {
        Self {
            engine: config.project.engine,
            tikz: config.tikz_spacing(),
            code: CodeProtection {
                algorithm2e: config.code.algorithm2e,
                expl3: config.code.expl3,
                macro_bodies: config.code.macro_bodies,
            },
            breaks: BreakProtection {
                enabled: config.breaks.enabled,
                pgfplots_tables: config.tikz.pgfplots.tables.inline(),
                pgfplots_named_tables: config.tikz.pgfplots.tables.named(),
            },
            align_consecutive: config.alignment.consecutive
                != crate::alignment::Consecutive::Preserve,
        }
    }
}

impl ReaderSettings {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn same_loader_context(previous: &Config, current: &Config) -> bool {
        macro_rules! unchanged {
            ($($field:ident),+ $(,)?) => {{
                let SyntaxConfig { commands: _, $($field: _),+ } = &previous.syntax;
                $(previous.syntax.$field == current.syntax.$field)&&+
            }};
        }
        previous.protect == current.protect
            && ProtectionSwitches::from(previous) == ProtectionSwitches::from(current)
            && unchanged!(
                foreach,
                items,
                list_environments,
                infer_list_environments,
                input_ignore_extensions,
                conditions,
                headings,
                environment_arguments,
                environment_aliases,
                inferred_environment_aliases,
                environment_alias_events,
                inferred_environment_arguments,
                environment_argument_events,
                verbatim_environment_events,
                package_load_events,
                project_document_end,
                entry_short_verbs,
                verb_reader_events,
                command_import_events,
                column_import_events,
                special,
                command_pattern,
                environment_pattern,
                condition_pattern,
                item_pattern,
                argument_between,
            )
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn cache_key(config: &Config) -> impl serde::Serialize + '_ {
        let SyntaxConfig {
            foreach: _,
            items: _,
            list_environments: _,
            infer_list_environments: _,
            input_ignore_extensions: _,
            conditions: _,
            headings: _,
            commands: _,
            environment_arguments: _,
            environment_aliases: _,
            inferred_environment_aliases,
            environment_alias_events,
            inferred_environment_arguments,
            environment_argument_events,
            verbatim_environment_events,
            package_load_events,
            project_document_end,
            entry_short_verbs,
            verb_reader_events,
            command_import_events,
            column_import_events,
            special: _,
            command_pattern: _,
            environment_pattern: _,
            condition_pattern: _,
            item_pattern: _,
            argument_between: _,
        } = &config.syntax;
        (
            &config.syntax,
            &config.protect,
            ProtectionSwitches::from(config),
            (
                inferred_environment_aliases,
                environment_alias_events,
                inferred_environment_arguments,
                environment_argument_events,
                verbatim_environment_events,
                package_load_events,
                project_document_end,
                entry_short_verbs,
                verb_reader_events,
                command_import_events,
                column_import_events,
            ),
        )
    }

    pub(crate) fn matches(&self, config: &Config) -> bool {
        self.syntax == config.syntax
            && self.protect == config.protect
            && self.switches == ProtectionSwitches::from(config)
    }
}

impl From<&Config> for ReaderSettings {
    fn from(config: &Config) -> Self {
        Self {
            syntax: config.syntax.clone(),
            protect: config.protect.clone(),
            switches: config.into(),
        }
    }
}
