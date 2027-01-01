//! Persistent declaration state and checkpoint inference for project
//! preparation.

use crate::source_model::{ProjectEvents, ProjectExportIndex, ProjectReadIndex};
use crate::syntax::{self, CompiledSyntax, ContextDeclaration, DeclarationReuseBoundary};

use crate::config::{CommandRule, EnvironmentArguments, SyntaxConfig};
use crate::source::dependencies::{ReaderSettings, SourceRevision};
use crate::{Config, FormatError};
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

/// Augment explicit settings with supported literal declarations from project
/// sources.
///
/// The source is used only as declaration context; formatting and
/// diagnostic offsets continue to refer to the original input file.
///
/// Definitions are read in source order outside groups, conditional branches,
/// comments and protected content. Explicit configuration always wins. Dynamic
/// or unsupported argument specifications do not inherit an earlier signature.
///
/// # Errors
/// Propagates syntax compilation and protection-scanning errors encountered
/// while locating declarations.
pub fn infer_declaration_config(source: &str, config: &Config) -> Result<Config, FormatError> {
    infer_declaration_config_impl(
        source,
        config,
        InferenceMode::Options,
        &mut DeclarationIndex::default(),
        None,
    )
    .map(|(config, _, _)| config)
}

/// Infer project declarations and retain a completed scanner boundary for an
/// independently balanced, declaration-free append. Ordinary open scopes keep
/// their existing lifetime; pending declarations or data operands cannot reuse
/// the result. The public declaration reuse policy remains a separate gate.
#[doc(hidden)]
pub fn infer_declaration_config_with_continuation(
    source: &str,
    config: &Config,
) -> Result<(Config, bool), FormatError> {
    infer_declaration_config_impl(
        source,
        config,
        InferenceMode::Continuation,
        &mut DeclarationIndex::default(),
        None,
    )
    .map(|(config, safe, _)| (config, safe))
}

/// Share protection analysis between declaration inference and its reuse gate.
#[doc(hidden)]
pub fn infer_declaration_config_with_reuse(
    source: &str,
    config: &Config,
) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
    infer_declaration_config_indexed(source, config, &mut DeclarationIndex::default())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InferenceMode {
    Options,
    Continuation,
    Reuse,
}

mod bindings;
mod history;

#[doc(hidden)]
#[derive(Clone, Default)]
pub struct DeclarationIndex {
    offered_prefix: Option<SourceRevision>,
    loader_cut: Option<usize>,
    history: history::ReaderHistory,
    input: Option<Arc<ProjectExportIndex>>,
    supplied: Option<Arc<SuppliedProtection>>,
    work: DeclarationWork,
}

#[derive(Clone, Copy, Default)]
struct DeclarationWork {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    bindings: std::time::Duration,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    materialize: std::time::Duration,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    hashed: usize,
    boundary_input: usize,
    scan_bytes: usize,
    decision: ReaderDecision,
    protection_bytes: usize,
    published: bool,
}

#[derive(Clone, Copy, Default)]
enum ReaderDecision {
    #[default]
    Initial,
    Replaced,
    Settings,
    NoDeclarations,
    Exact,
    Unsettled,
    ReaderEvents,
    ProtectionChanged,
    Resumed,
    ResumedDeclarations,
    ResumedEvent,
    ProtectionError,
    InferenceError,
}

#[derive(Clone, Copy, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Declaration and validation flags are independent for both the settled prefix and open tail."
)]
struct DeclarationProbe {
    restart: usize,
    present: bool,
    validation: bool,
    tail_declaration: bool,
    tail_validation: bool,
}

impl DeclarationProbe {
    fn extend(mut self, source: &str, config: &Config) -> Self {
        if self.present {
            return self;
        }
        let from = self.restart;
        self.restart = source.len();
        self.tail_declaration = false;
        self.tail_validation = false;
        for (offset, _) in source[from..].match_indices('\\') {
            let start = from + offset;
            let Some((command, end)) = syntax::command_at(source, start) else {
                self.restart = self.restart.min(start);
                continue;
            };
            let declaration = syntax::context_declaration_command(command);
            if end == source.len() {
                self.restart = self.restart.min(start);
                self.tail_declaration |= declaration;
                self.tail_validation |=
                    !self.validation && syntax::declaration_protection_control(command, config);
            } else if declaration {
                self.present = true;
                break;
            } else if !self.validation {
                self.validation = syntax::declaration_protection_control(command, config);
            }
        }
        self
    }
}

struct DeclarationCheckpoint {
    parent: Option<SourceRevision>,
    boundary_resume: bool,
    declarations: DeclarationProbe,
    protection: super::protection_checkpoint::ProtectionCheckpoint,
    compiled: Option<Arc<CompiledSyntax>>,
    reader: Option<ReaderCheckpoint>,
    restart: Option<Arc<ReaderRestart>>,
}

struct ReaderRestart {
    offset: usize,
    reader: ReaderCheckpoint,
}

struct ReaderCheckpoint {
    state: DeclarationScanState,
    output: Option<Arc<InferredSettings>>,
    aliases_match_base: bool,
    readiness: Readiness,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Readiness {
    Complete,
    Indented,
    DeclarationsOnly,
    Pending,
}

struct SuppliedProtection {
    revision: SourceRevision,
    config: Arc<ReaderSettings>,
    ranges: Arc<Vec<Range<usize>>>,
}

impl super::protection_checkpoint::ProtectionCheckpoint {
    fn reader_prefix_matches(&self, source: &str, ranges: &[Range<usize>]) -> bool {
        let prefix = &ranges[..ranges.partition_point(|range| range.start < self.end())];
        if prefix == self.ranges.as_slice() {
            return true;
        }
        let Some((old_tail, old_prefix)) = self.ranges.split_last() else {
            return false;
        };
        let Some((tail, preceding)) = prefix.split_last() else {
            return false;
        };
        old_tail.end == self.end()
            && tail.start == old_tail.start
            && tail.end > self.end()
            && preceding == old_prefix
            && !syntax::context_factory_range(&source[..self.end()], old_tail)
            && !syntax::token_data_range(&source[..self.end()], old_tail)
            && !syntax::context_factory_range(source, tail)
            && !syntax::token_data_range(source, tail)
    }
}

struct InferredSettings {
    arguments: BTreeMap<String, EnvironmentArguments>,
    inferred_arguments: BTreeMap<String, EnvironmentArguments>,
    lists: Vec<String>,
    raw: Vec<String>,
}

impl InferredSettings {
    fn between(base: &Config, output: &Config) -> Self {
        fn changed<T: PartialEq + Clone>(
            base: &BTreeMap<String, T>,
            output: &BTreeMap<String, T>,
        ) -> BTreeMap<String, T> {
            output
                .iter()
                .filter(|(name, value)| base.get(*name) != Some(*value))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        }
        Self {
            arguments: changed(
                &base.syntax.environment_arguments,
                &output.syntax.environment_arguments,
            ),
            inferred_arguments: changed(
                &base.syntax.inferred_environment_arguments,
                &output.syntax.inferred_environment_arguments,
            ),
            lists: output.syntax.list_environments[base.syntax.list_environments.len()..].to_vec(),
            raw: output.protect.environments[base.protect.environments.len()..].to_vec(),
        }
    }

    fn apply(&self, output: &mut Config) {
        output
            .syntax
            .environment_arguments
            .extend(self.arguments.clone());
        output
            .syntax
            .inferred_environment_arguments
            .extend(self.inferred_arguments.clone());
        output
            .syntax
            .list_environments
            .extend_from_slice(&self.lists);
        output.protect.environments.extend_from_slice(&self.raw);
    }
}

pub(super) fn checkpoint_config_supported(config: &Config) -> bool {
    syntax::declaration_reuse_config_supported(config)
        && config.syntax.environment_aliases.is_empty()
        && config.syntax.inferred_environment_aliases.is_empty()
        && config.syntax.environment_alias_events.is_empty()
        && config.syntax.environment_argument_events.is_empty()
        && config.syntax.verbatim_environment_events.is_empty()
        && config.syntax.package_load_events.is_empty()
        && config.syntax.command_import_events.is_empty()
        && config.syntax.column_import_events.is_empty()
        && config.syntax.entry_short_verbs.is_empty()
        && config.syntax.verb_reader_events.is_empty()
        && config.syntax.special.is_empty()
}

const fn has_reader_events(syntax: &SyntaxConfig) -> bool {
    !syntax.verbatim_environment_events.is_empty()
        || !syntax.package_load_events.is_empty()
        || !syntax.command_import_events.is_empty()
        || !syntax.verb_reader_events.is_empty()
        || !syntax.environment_alias_events.is_empty()
        || !syntax.environment_argument_events.is_empty()
}

#[derive(Clone, Default)]
struct DeclarationScanState {
    commands: bindings::CommandBindings,
    environments: Arc<BTreeMap<String, Option<ContextDeclaration>>>,
    depth: usize,
    conditional_depth: usize,
    environment_depth: usize,
    readable_factory_end: Option<usize>,
    continuation_conditions: Vec<(bool, bool)>,
    continuation_operand_end: usize,
    continuation_groups: Vec<bool>,
    append_safe: bool,
}

impl DeclarationIndex {
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) const fn mark_loader(&mut self, offset: usize) {
        self.loader_cut = Some(offset);
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn advances_reader(&self, offset: usize) -> bool {
        self.published().is_some_and(|saved| {
            saved.protection.end() > offset
                && (saved
                    .reader
                    .as_ref()
                    .is_some_and(|reader| reader.readiness != Readiness::Pending)
                    || saved
                        .restart
                        .as_ref()
                        .is_some_and(|restart| restart.offset > offset))
        })
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) const fn offer_prefix(&mut self, revision: Option<SourceRevision>) {
        self.offered_prefix = revision;
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn published_revision(&self) -> Option<SourceRevision> {
        self.published().map(|saved| saved.protection.revision())
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn sealed_for_segments(&self, revision: SourceRevision, config: &Config) -> bool {
        let Some(saved) = self.published() else {
            return false;
        };
        if saved.protection.revision() != revision
            || !saved.protection.config.matches(config)
            || !saved.boundary_resume
        {
            return false;
        }
        let Some(reader) = &saved.reader else {
            return !saved.declarations.present && !saved.declarations.tail_declaration;
        };
        let state = &reader.state;
        reader.readiness == Readiness::Complete
            && state.depth == 0
            && state.environment_depth == 0
            && state.continuation_groups.is_empty()
            && state.continuation_operand_end <= revision.end
            && state.accepts_independent_append(revision.end, &saved.protection.ranges)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) const fn revision_work(&self) -> (usize, usize) {
        (self.work.hashed, self.work.boundary_input)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) const fn reader_times(&self) -> (std::time::Duration, std::time::Duration) {
        (self.work.bindings, self.work.materialize)
    }

    fn published(&self) -> Option<&DeclarationCheckpoint> {
        self.history
            .as_ref()
            .map(Arc::as_ref)
            .filter(|_| self.work.published)
    }

    /// Offer the successful declaration protection for these exact source bytes and
    /// settings.
    /// Each clone can consume the offer on its next inference, independently of its
    /// reader state.
    #[doc(hidden)]
    pub fn supply_protection(
        &mut self,
        source: &str,
        config: &Config,
        ranges: Arc<Vec<Range<usize>>>,
    ) {
        if !crate::source::dependencies::valid_protection(source, &ranges) {
            self.supplied = None;
            return;
        }
        self.supply_revision(SourceRevision::new(source), config, ranges);
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn has_offer(&self, revision: SourceRevision, config: &Config) -> bool {
        self.supplied
            .as_ref()
            .is_some_and(|offer| offer.revision == revision && offer.config.matches(config))
    }

    pub(crate) fn supply_revision(
        &mut self,
        revision: SourceRevision,
        config: &Config,
        ranges: Arc<Vec<Range<usize>>>,
    ) {
        let config = self
            .history
            .as_ref()
            .map(|saved| &saved.protection.config)
            .filter(|base| base.matches(config))
            .cloned()
            .unwrap_or_else(|| Arc::new(config.into()));
        self.supplied = Some(Arc::new(SuppliedProtection {
            revision,
            config,
            ranges,
        }));
    }

    #[doc(hidden)]
    pub fn infer_without_exported_aliases(
        &mut self,
        source: &str,
        config: &Config,
    ) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
        self.infer_file_options(source, config, None)
    }

    pub(crate) fn infer_file_options(
        &mut self,
        source: &str,
        config: &Config,
        reader: Option<&mut crate::source_model::ProjectExportIndex>,
    ) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
        infer_declaration_config_impl(
            source,
            config,
            InferenceMode::Reuse,
            self,
            Some(ExportRequest::FileOptions(reader)),
        )
    }

    #[doc(hidden)]
    pub fn infer_with_export_index(
        &mut self,
        source: &str,
        config: &Config,
        exports: &mut crate::source_model::ProjectExportIndex,
        snapshot: &mut Option<crate::source_model::ProjectExports>,
    ) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
        let mut staged = None;
        let result = infer_declaration_config_impl(
            source,
            config,
            InferenceMode::Reuse,
            self,
            Some(ExportRequest::All(exports, &mut staged)),
        )?;
        *snapshot = staged;
        Ok(result)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn execute_snapshot(
        &mut self,
        source: &str,
        config: &Config,
        exports: &mut crate::source_model::ProjectExportIndex,
        versions: (Option<SourceRevision>, SourceRevision),
        ranges: Option<&[Range<usize>]>,
    ) -> (crate::source_model::ProjectExports, Option<Config>) {
        let (prefix, revision) = versions;
        if let Some(ranges) = ranges {
            let events = exports
                .input
                .prepare_validated_events(source, config, prefix, revision);
            return (
                exports.project_events(source, config, events.protected(ranges)),
                None,
            );
        }
        let mut snapshot = None;
        let result = infer_declaration_config_impl(
            source,
            config,
            InferenceMode::Reuse,
            self,
            Some(ExportRequest::All(exports, &mut snapshot)),
        );
        debug_assert!(
            result.is_err()
                || self
                    .published_revision()
                    .is_none_or(|current| current == revision)
        );
        let exports =
            snapshot.expect("a project read publishes either exports or a failed document");
        let options = result.ok().and_then(|(options, _, boundary)| {
            (boundary == DeclarationReuseBoundary::Safe).then_some(options)
        });
        (exports, options)
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn infer_with_known_exports(
        &mut self,
        source: &str,
        config: &Config,
        exports: &crate::source_model::ProjectExports,
    ) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
        infer_declaration_config_impl(
            source,
            config,
            InferenceMode::Reuse,
            self,
            Some(ExportRequest::Known(exports)),
        )
    }

    #[doc(hidden)]
    #[must_use]
    pub fn reader_settled(&self) -> bool {
        self.published()
            .and_then(|saved| saved.reader.as_ref())
            .is_some_and(|reader| reader.readiness == Readiness::Complete)
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn scan_work(&self) -> (usize, bool) {
        (
            self.work.scan_bytes,
            matches!(
                self.work.decision,
                ReaderDecision::Resumed
                    | ReaderDecision::ResumedDeclarations
                    | ReaderDecision::ResumedEvent
            ),
        )
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn replay_reason(&self) -> &'static str {
        match self.work.decision {
            ReaderDecision::Initial => "initial",
            ReaderDecision::Replaced => "source-replaced",
            ReaderDecision::Settings => "settings-changed",
            ReaderDecision::NoDeclarations => "no-declarations",
            ReaderDecision::Exact => "exact",
            ReaderDecision::Unsettled => "unsettled",
            ReaderDecision::ReaderEvents => "reader-events",
            ReaderDecision::ProtectionChanged => "protection-changed",
            ReaderDecision::Resumed => "resumed",
            ReaderDecision::ResumedDeclarations => "resumed-declarations",
            ReaderDecision::ResumedEvent => "resumed-event",
            ReaderDecision::ProtectionError => "protection-error",
            ReaderDecision::InferenceError => "inference-error",
        }
    }

    /// Bytes submitted to a full protection scan by the most recent call.
    /// Cached protection reuse reports zero.
    #[doc(hidden)]
    #[must_use]
    pub const fn protection_scan_bytes(&self) -> usize {
        self.work.protection_bytes
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn protected_revision(
        &self,
        revision: SourceRevision,
        config: &Config,
    ) -> Option<Arc<Vec<Range<usize>>>> {
        let snapshot = &self.published()?.protection;
        (snapshot.revision() == revision && snapshot.config.matches(config))
            .then(|| Arc::clone(&snapshot.ranges))
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn allows_whitespace_append(&self) -> bool {
        self.published()
            .is_some_and(|snapshot| snapshot.protection.accepts_whitespace())
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn preview_literal_commands(
        &self,
        source: &str,
        options: &Config,
        expected: usize,
        is_target: impl Fn(&str) -> bool,
    ) -> Option<Config> {
        let saved = self.published()?;
        if !saved.protection.accepts_whitespace() {
            return None;
        }
        let events = literal_bindings(source, 0, options, |name| {
            !is_target(name)
                || saved.reader.as_ref().is_some_and(|reader| {
                    reader.state.commands.contains(name) || !reader.state.environments.is_empty()
                })
        })?;
        if events.len() != expected || events.is_empty() {
            return None;
        }
        let mut reader = DeclarationReader {
            state: DeclarationScanState::default(),
            changed: false,
            readiness: Readiness::Complete,
        };
        for event in events {
            let cursor = event.span.start;
            let finish = event.span.end;
            let (command, end) = syntax::command_at(source, cursor)?;
            let site = DeclarationCommand {
                source,
                command,
                cursor,
                end,
            };
            if reader.command(site, options, Some(event)) != finish
                || reader.readiness != Readiness::Complete
                || reader.state.scope() != DeclarationScope::TopLevel
            {
                return None;
            }
        }
        let mut output = options.clone();
        reader.state.commands.apply(&mut output.syntax.commands);
        Some(output)
    }

    /// Borrow original-byte protection for the same append-only source and base
    /// settings.
    #[doc(hidden)]
    #[must_use]
    pub fn protected_prefix(&self, source: &str, config: &Config) -> Option<&[Range<usize>]> {
        let snapshot = &self.published()?.protection;
        (snapshot.config.matches(config) && snapshot.resumes_whitespace(source))
            .then_some(snapshot.ranges.as_slice())
    }
}

#[doc(hidden)]
pub fn infer_declaration_config_indexed(
    source: &str,
    config: &Config,
    index: &mut DeclarationIndex,
) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
    infer_declaration_config_impl(source, config, InferenceMode::Reuse, index, None)
}

enum ExportRequest<'a> {
    FileOptions(Option<&'a mut crate::source_model::ProjectExportIndex>),
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    Known(&'a crate::source_model::ProjectExports),
    All(
        &'a mut crate::source_model::ProjectExportIndex,
        &'a mut Option<crate::source_model::ProjectExports>,
    ),
}

impl DeclarationCheckpoint {
    fn guarded_restart(&self, ranges: &[Range<usize>]) -> Option<&ReaderRestart> {
        let restart = self.restart.as_deref()?;
        let prefix = |range: &Range<usize>| range.start < restart.offset;
        let prior = &self.protection.ranges;
        let old = &prior[..prior.partition_point(prefix)];
        let new = &ranges[..ranges.partition_point(prefix)];
        (old == new && old.last().is_none_or(|range| range.end <= restart.offset))
            .then_some(restart)
    }

    fn resumable(
        &self,
        source: &str,
        config: &Config,
    ) -> Result<&ReaderCheckpoint, ReaderDecision> {
        if self.protection.end() == source.len() {
            return Err(ReaderDecision::Exact);
        }
        if self.protection.end() > source.len() {
            return Err(ReaderDecision::Replaced);
        }
        if !syntax::declaration_reuse_config_supported(config) || has_reader_events(&config.syntax)
        {
            return Err(ReaderDecision::ReaderEvents);
        }
        self.reader
            .as_ref()
            .filter(|reader| reader.readiness != Readiness::Pending)
            .ok_or(ReaderDecision::Unsettled)
    }
}

struct DeclarationUpdate<'a> {
    loader_cut: Option<usize>,
    restart: Option<Arc<ReaderRestart>>,
    boundary_resume: bool,
    declarations: DeclarationProbe,
    previous: Option<Arc<DeclarationCheckpoint>>,
    settings: Arc<ReaderSettings>,
    compiled: Option<Arc<CompiledSyntax>>,
    input: Option<Arc<ProjectExportIndex>>,
    events: Option<ProjectEvents>,
    protection: super::protection_checkpoint::ProtectionUpdate<'a>,
    supplied: Option<Arc<Vec<Range<usize>>>>,
    reader: Option<ReaderCheckpoint>,
    work: DeclarationWork,
}

impl<'a> DeclarationUpdate<'a> {
    fn reader_input<'borrow>(
        &'borrow self,
        exports: Option<&'borrow ExportRequest<'_>>,
    ) -> Option<&'borrow ProjectReadIndex> {
        match exports {
            Some(ExportRequest::All(index, _) | ExportRequest::FileOptions(Some(index))) => {
                Some(&index.input)
            }
            _ => self.input.as_deref().map(|index| &index.input),
        }
    }

    fn local_index(slot: &mut Option<Arc<ProjectExportIndex>>) -> &mut ProjectExportIndex {
        let index = slot.get_or_insert_default();
        if Arc::get_mut(index).is_none() {
            *index = Arc::default();
        }
        Arc::get_mut(index).expect("private declaration transaction")
    }

    fn prepare(source: &'a str, config: &Config, index: &mut DeclarationIndex) -> Self {
        let mut hashed = 0;
        let (previous, prefix_hash) =
            index
                .history
                .select(source, config, index.offered_prefix.take(), &mut hashed);
        let decision = match index.history.as_ref() {
            None => ReaderDecision::Initial,
            Some(saved) if !saved.protection.config.matches(config) => ReaderDecision::Settings,
            Some(_) => ReaderDecision::Replaced,
        };
        let compatible = previous.as_ref().or_else(|| {
            index
                .history
                .as_ref()
                .filter(|entry| entry.protection.config.matches(config))
        });
        let settings = compatible.map_or_else(
            || Arc::new(config.into()),
            |saved| Arc::clone(&saved.protection.config),
        );
        let compiled = compatible
            .and_then(|saved| saved.compiled.clone())
            .or_else(|| {
                memchr::memchr2(b'\\', b'%', source.as_bytes())?;
                syntax::compile(&config.syntax).ok().map(Arc::new)
            });
        let offer = index
            .supplied
            .take()
            .filter(|offer| offer.config.matches(config));
        let commands = previous
            .as_ref()
            .and_then(|saved| saved.reader.as_ref())
            .map(|reader| &reader.state.commands);
        let protection = super::protection_checkpoint::ProtectionUpdate::prepare(
            source,
            previous.as_ref().map(|entry| &entry.protection),
            prefix_hash,
            config,
            |name| commands.is_some_and(|table| table.contains(name)),
            |revision| {
                offer
                    .as_ref()
                    .is_none_or(|candidate| candidate.revision != revision)
                    && previous
                        .as_ref()
                        .is_none_or(|saved| saved.protection.end() != source.len())
            },
        );
        let input = index.input.take().filter(|_| {
            previous
                .as_ref()
                .zip(index.history.as_ref())
                .is_some_and(|(saved, committed)| Arc::ptr_eq(saved, committed))
        });
        let supplied = offer
            .filter(|candidate| candidate.revision == protection.revision)
            .map(|candidate| Arc::clone(&candidate.ranges))
            .or_else(|| {
                let saved = &previous.as_ref()?.protection;
                (saved.end() == source.len()).then(|| Arc::clone(&saved.ranges))
            });
        let declarations = previous
            .as_ref()
            .map_or_else(DeclarationProbe::default, |saved| saved.declarations)
            .extend(source, config);
        Self {
            loader_cut: index.loader_cut.take(),
            restart: None,
            declarations,
            boundary_resume: false,
            previous,
            settings,
            compiled,
            input,
            events: None,
            protection,
            supplied,
            reader: None,
            work: DeclarationWork {
                #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
                hashed,
                decision,
                ..Default::default()
            },
        }
    }

    fn export_events<'cursor>(
        &'cursor mut self,
        source: &str,
        config: &Config,
        external: Option<&'cursor mut ProjectExportIndex>,
    ) -> (&'cursor mut ProjectExportIndex, ProjectEvents) {
        let cursor = external.unwrap_or_else(|| Self::local_index(&mut self.input));
        let events = self.events.take().unwrap_or_else(|| {
            let prefix = self
                .previous
                .as_ref()
                .map(|saved| saved.protection.revision());
            cursor
                .input
                .prepare_validated_events(source, config, prefix, self.protection.revision)
        });
        (cursor, events)
    }

    fn ranges(
        &mut self,
        source: &str,
        config: &Config,
        exports: &mut Option<ExportRequest<'_>>,
    ) -> Result<Arc<Vec<Range<usize>>>, FormatError> {
        if let Some(offer) = &self.supplied {
            return Ok(Arc::clone(offer));
        }
        if let Some(plan) = &self.protection.append {
            self.work.protection_bytes = plan.scan_bytes();
            let previous = &self.previous.as_ref().expect("verified prefix").protection;
            return plan.scan(&previous.ranges, config, self.compiled.as_deref());
        }
        self.work.protection_bytes = source.len();
        let compiled = self.compiled.as_deref();
        let prefix = self
            .previous
            .as_ref()
            .map(|saved| saved.protection.revision());
        let revision = self.protection.revision;
        let cursor = match exports {
            Some(ExportRequest::All(index, _) | ExportRequest::FileOptions(Some(index))) => {
                &mut **index
            }
            _ => Self::local_index(&mut self.input),
        };
        let input = &mut cursor.input;
        let events = self
            .events
            .insert(input.prepare_validated_events(source, config, prefix, revision));
        input.read_protection(source, events, config, compiled)
    }

    fn finish(
        self,
        source: &str,
        config: &Config,
        ranges: Arc<Vec<Range<usize>>>,
        prefix: Option<&DeclarationCheckpoint>,
    ) -> DeclarationCheckpoint {
        debug_assert!(self.settings.matches(config));
        let count = self
            .reader
            .as_ref()
            .map_or(0, |reader| reader.state.commands.len());
        let protection = self.protection.finish(source, self.settings, ranges, count);
        let parent = prefix.or(self.previous.as_deref()).and_then(|saved| {
            if saved.protection.end() == protection.end() {
                saved.parent
            } else {
                Some(saved.protection.revision())
            }
        });
        DeclarationCheckpoint {
            parent,
            declarations: self.declarations,
            boundary_resume: self.boundary_resume,
            protection,
            compiled: self.compiled,
            reader: self.reader,
            restart: self.restart,
        }
    }
}

#[derive(Clone, Copy)]
struct DeclarationCommand<'a> {
    source: &'a str,
    command: &'a str,
    cursor: usize,
    end: usize,
}

pub(super) fn literal_bindings(
    source: &str,
    mut cursor: usize,
    config: &Config,
    is_bound: impl Fn(&str) -> bool,
) -> Option<Vec<ContextDeclaration>> {
    if !checkpoint_config_supported(config) {
        return None;
    }

    let mut added = HashSet::new();
    let mut events = Vec::new();
    while cursor < source.len() {
        if source.as_bytes()[cursor] == b'\\' {
            let (command, command_end) = syntax::command_at(source, cursor)?;
            let base = command.trim_end_matches('*');
            if !matches!(
                base,
                "newcommand" | "renewcommand" | "providecommand" | "def" | "gdef" | "edef" | "xdef"
            ) {
                return None;
            }
            if config.syntax.commands.contains_key(base)
                || config.protect.commands.iter().any(|name| name == base)
            {
                return None;
            }
            let event = syntax::DeclarationEvent::read(source, cursor, base, command_end)?;
            let primitive = matches!(base, "def" | "gdef" | "edef" | "xdef");
            let parsed = event.declaration;
            let body = parsed.body;
            let declaration = ContextDeclaration {
                name: parsed.name,
                environment: false,
                span: parsed.span,
                arguments: if primitive { None } else { parsed.signature },
                raw: false,
            };
            if declaration.name.is_empty()
                || !declaration
                    .name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphabetic())
                || !syntax::declaration_ordinary_binding_name(&declaration.name)
                || is_bound(&declaration.name)
                || !added.insert(event.name)
                || config.syntax.commands.contains_key(&declaration.name)
                || config
                    .protect
                    .commands
                    .iter()
                    .any(|name| name == &declaration.name)
            {
                return None;
            }
            let finish = declaration.span.end;
            if finish <= cursor
                || finish > source.len()
                || body.end.checked_add(1)? != finish
                || !literal_macro_body(source.get(body)?)
                || !definition_spelling_is_literal(
                    source,
                    cursor,
                    finish,
                    command_end,
                    &declaration.name,
                )
            {
                return None;
            }
            events.push(declaration);
            cursor = finish;
            continue;
        }

        let character = source[cursor..].chars().next()?;
        if !is_inert_text(character) {
            return None;
        }
        cursor += character.len_utf8();
    }
    Some(events)
}

fn definition_spelling_is_literal(
    source: &str,
    start: usize,
    end: usize,
    command_end: usize,
    target: &str,
) -> bool {
    let definition = &source[start..end];
    if definition.contains(['%', '^', '$', '&', '~', '_', '`']) {
        return false;
    }
    let mut slashes = memchr::memchr_iter(b'\\', definition.as_bytes());
    if slashes.next() != Some(0) {
        return false;
    }
    let Some(target_start) = slashes.next().map(|offset| start + offset) else {
        return false;
    };
    if target_start < command_end || slashes.next().is_some() {
        return false;
    }
    syntax::command_at(source, target_start)
        .is_some_and(|(name, finish)| name == target && finish <= end)
}

fn is_inert_text(character: char) -> bool {
    character.is_alphanumeric()
        || character.is_whitespace()
        || matches!(character, '.' | ',' | ';' | ':' | '-' | '(' | ')' | '/')
}

fn literal_macro_body(source: &str) -> bool {
    let mut cursor = 0;
    while cursor < source.len() {
        let character = source[cursor..].chars().next().unwrap();
        if character == '#' {
            let Some(next) = source.as_bytes().get(cursor + 1) else {
                return false;
            };
            if !matches!(next, b'#' | b'1'..=b'9') {
                return false;
            }
            cursor += 2;
        } else if is_inert_text(character) {
            cursor += character.len_utf8();
        } else {
            return false;
        }
    }
    true
}

impl DeclarationCommand<'_> {
    fn list_environment(self) -> Option<ContextDeclaration> {
        let mut after = self.end;
        let mut argument = || {
            syntax::context_argument(self.source, &mut after, b'{', b'}')
                .map(|span| &self.source[span])
        };
        let name = syntax::context_literal_name(argument()?)?;
        syntax::context_literal_name(argument()?)?;
        argument()?.trim().parse::<usize>().ok()?;
        Some(ContextDeclaration {
            name,
            environment: true,
            span: self.cursor..after,
            arguments: Some(EnvironmentArguments {
                signature: Some("o".into()),
                ..Default::default()
            }),
            raw: false,
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Declaration forms update visibility and binding state in source order."
    )]
    fn parsed(
        self,
        state: &DeclarationScanState,
        config: &Config,
        visible: bool,
        event: Option<ContextDeclaration>,
    ) -> (usize, Vec<ContextDeclaration>) {
        let Self {
            source,
            command,
            cursor,
            end,
        } = self;
        let base = command.trim_end_matches('*');
        let mut declarations = Vec::new();
        let mut finish = end;
        if let Some(declaration) =
            syntax::source_environment_declaration(source, cursor, command, end)
        {
            finish = declaration.span.end;
            declarations.push(ContextDeclaration {
                name: declaration.name,
                environment: true,
                span: declaration.span,
                arguments: declaration.signature,
                raw: false,
            });
        } else if syntax::latex_macro_definition(base) {
            if let Some(declaration) = event.or_else(|| {
                syntax::context_macro_declaration_with_config(
                    source,
                    cursor,
                    base,
                    end,
                    Some(config),
                )
            }) {
                finish = declaration.span.end;
                declarations.push(declaration);
            }
        } else if matches!(base, "def" | "gdef" | "edef" | "xdef" | "let" | "futurelet") {
            if let Some(declaration) = event
                .or_else(|| syntax::context_primitive_declaration(source, cursor, base, end, None))
            {
                finish = declaration.span.end;
                if state
                    .environments
                    .get(&declaration.name)
                    .is_some_and(Option::is_some)
                {
                    let mut environment = declaration.clone();
                    environment.environment = true;
                    declarations.push(environment);
                }
                if let Some(name) = declaration.name.strip_prefix("end")
                    && state.environments.get(name).is_some_and(Option::is_some)
                {
                    let mut environment = declaration.clone();
                    environment.environment = true;
                    name.clone_into(&mut environment.name);
                    declarations.push(environment);
                }
                declarations.push(declaration);
            }
        } else if visible
            && syntax::context_declaration_command(base)
            && !config.syntax.commands.contains_key(base)
            && !state.commands.contains(base)
        {
            if base == "newtheorem" {
                if let Some(declaration) =
                    syntax::context_theorem_declaration(source, cursor, command, end)
                {
                    finish = declaration.span.end;
                    declarations.push(declaration);
                }
            } else if let Some(declaration) =
                syntax::context_box_declaration(source, cursor, base, end)
            {
                finish = declaration.span.end;
                declarations.push(declaration);
            } else if let Some(declaration) =
                crate::packages::environments::verbatim_declaration(source, base, end)
            {
                finish = declaration.end;
                if declaration.terminator
                    == crate::packages::environments::VerbatimTerminator::AnyPosition
                    || matches!(
                        base,
                        "DefineVerbatimEnvironment"
                            | "CustomVerbatimEnvironment"
                            | "RecustomVerbatimEnvironment"
                    )
                {
                    for name in declaration.names {
                        declarations.push(ContextDeclaration {
                            name,
                            environment: true,
                            span: cursor..finish,
                            arguments: None,
                            raw: true,
                        });
                    }
                }
            } else if base == "newlist"
                && let Some(declaration) = self.list_environment()
            {
                finish = declaration.span.end;
                declarations.push(declaration);
            }
        }

        (finish, declarations)
    }

    fn fixed_operand_failure(self) -> bool {
        let Self {
            source,
            command,
            end,
            ..
        } = self;
        let source = &source[..source.floor_char_boundary(end.saturating_add(256))];
        let base = command.trim_end_matches('*');
        let start = syntax::skip_trivia(source, end);
        let parameter = |at: usize| {
            source.as_bytes().get(at) == Some(&b'#')
                && matches!(source.as_bytes().get(at + 1), Some(b'1'..=b'9'))
        };
        match base {
            "ifcase" | "ifvoid" | "ifhbox" | "ifvbox" | "ifeof" => {
                parameter(start) || syntax::command_at(source, start).is_some()
            }
            "ifnum" | "ifdim" | "ifabsnum" | "ifabsdim" | "ifpdfabsnum" | "ifpdfabsdim"
            | "ifodd" => {
                if parameter(start) {
                    return true;
                }
                let Some(left) =
                    syntax::conditions::numeric_operand_end(source, start, base.contains("dim"))
                else {
                    return false;
                };
                let relation = syntax::skip_trivia(source, left);
                match source.as_bytes().get(relation) {
                    Some(b'<' | b'=' | b'>') => {
                        parameter(syntax::skip_trivia(source, relation + 1))
                    }
                    Some(_) => true,
                    None => false,
                }
            }
            "csname" | "ifcsname" => syntax::csname_end(source, end, syntax::command_at)
                .is_some_and(|finish| finish < source.len()),
            _ => false,
        }
    }

    fn complete_for_append(self) -> bool {
        let Self {
            source,
            command,
            cursor,
            end,
        } = self;
        let base = command.trim_end_matches('*');
        if syntax::latex_macro_definition(base) || matches!(base, "def" | "gdef" | "edef" | "xdef")
        {
            syntax::macro_body(source, base, end).is_some()
        } else if matches!(base, "let" | "futurelet") {
            syntax::let_declaration_end(source, base, end).is_some()
        } else if base == "newtheorem" {
            syntax::context_theorem_declaration(source, cursor, command, end).is_some()
        } else if base == "newlist" {
            let mut after = end;
            (0..3).all(|_| syntax::context_argument(source, &mut after, b'{', b'}').is_some())
        } else {
            syntax::context_box_declaration(source, cursor, base, end).is_some()
                || crate::packages::environments::verbatim_declaration(source, base, end).is_some()
        }
    }
}

struct DeclarationReader {
    state: DeclarationScanState,
    changed: bool,
    readiness: Readiness,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeclarationScope {
    TopLevel,
    Conditional,
    Local,
}

impl DeclarationScanState {
    const fn scope(&self) -> DeclarationScope {
        if self.depth != 0 || self.environment_depth != 0 {
            DeclarationScope::Local
        } else if self.conditional_depth == 0 {
            DeclarationScope::TopLevel
        } else {
            DeclarationScope::Conditional
        }
    }

    fn accepts_independent_append(&self, source_len: usize, protected: &[Range<usize>]) -> bool {
        self.append_safe
            && protected.last().is_none_or(|range| range.end != source_len)
            && self.conditional_depth == 0
            && self.continuation_conditions.is_empty()
            && !self.continuation_groups.contains(&true)
    }
}

impl DeclarationReader {
    fn update_continuation(&mut self, site: DeclarationCommand<'_>) {
        let DeclarationCommand {
            source,
            command,
            cursor,
            end,
        } = site;
        let base = command.trim_end_matches('*');
        let constructed = (base == "csname")
            .then(|| syntax::literal_csname(source, cursor))
            .flatten();
        let (executed, executed_end) = constructed
            .as_ref()
            .map_or((base, end), |(name, finish)| (name.as_str(), *finish));
        if base == "newif" {
            self.state.continuation_operand_end =
                syntax::command_at(source, syntax::skip_trivia(source, end))
                    .map_or(end, |(_, finish)| finish);
        } else if syntax::inferred_condition(executed, source, executed_end) {
            self.state
                .continuation_conditions
                .push((executed == "ifcase", false));
            self.state.continuation_operand_end = syntax::primitive_test_end(source, command, end)
                .or_else(|| syntax::next_character_test_end(source, command, end))
                .unwrap_or(executed_end);
        } else if executed == "fi" {
            if self.state.continuation_conditions.pop().is_none() {
                if let Some(unknown_branch) = self.state.continuation_groups.last_mut() {
                    // Library-specific condition names can occur in
                    // delayed argument data. Require their surrounding
                    // ordinary brace group to close in this scan.
                    *unknown_branch = true;
                } else {
                    self.state.append_safe = false;
                }
            }
        } else if matches!(executed, "else" | "or") {
            if let Some((case, had_else)) = self.state.continuation_conditions.last_mut() {
                self.state.append_safe = !*had_else && (executed != "or" || *case);
                *had_else = executed == "else";
            } else if let Some(unknown_branch) = self.state.continuation_groups.last_mut() {
                *unknown_branch = true;
            } else {
                self.state.append_safe = false;
            }
        } else if let Some(finish) = syntax::next_character_test_end(source, command, end) {
            self.state.continuation_operand_end = finish;
        }
    }

    fn record(
        &mut self,
        config: &Config,
        base: &str,
        declarations: Vec<ContextDeclaration>,
        scope: DeclarationScope,
    ) {
        if scope == DeclarationScope::Local {
            return;
        }
        let conditional = scope == DeclarationScope::Conditional;
        let provide = !conditional && (base.starts_with("provide") || base.starts_with("Provide"));
        for declaration in declarations {
            let name = &declaration.name;
            if declaration.environment {
                if provide
                    && (self.state.environments.contains_key(name)
                        || config.syntax.environment_arguments.contains_key(name)
                        || config.protect.environments.contains(name)
                        || config.syntax.list_environments.contains(name)
                        || crate::layout::environment_signature(name).is_some())
                {
                    continue;
                }
                Arc::make_mut(&mut self.state.environments)
                    .insert(name.clone(), (!conditional).then_some(declaration));
            } else {
                if provide
                    && (self.state.commands.contains(name)
                        || config.syntax.commands.contains_key(name)
                        || config.syntax.headings.contains_key(name)
                        || config.protect.commands.contains(name)
                        || syntax::context_builtin_command(name))
                {
                    continue;
                }
                self.state.commands.record(declaration, conditional, config);
            }
            self.changed = true;
        }
    }

    fn command(
        &mut self,
        site: DeclarationCommand<'_>,
        config: &Config,
        event: Option<ContextDeclaration>,
    ) -> usize {
        let DeclarationCommand {
            source,
            command,
            cursor,
            end,
        } = site;
        let base = command.trim_end_matches('*');
        let complete = syntax::declaration_reader_complete(source, command, cursor, end);
        if self.readiness != Readiness::Pending {
            if !complete {
                self.readiness = if site.fixed_operand_failure() {
                    Readiness::DeclarationsOnly
                } else {
                    Readiness::Pending
                };
            } else if (matches!(base, "string" | "noexpand")
                || syntax::inferred_condition(base, source, end)
                    && !syntax::primitive_condition(base))
                && syntax::skip_trivia(source, end) == source.len()
            {
                self.readiness = Readiness::Pending;
            }
        }
        self.state.append_safe &= complete;
        if self.state.append_safe && cursor >= self.state.continuation_operand_end {
            self.update_continuation(site);
        }
        if let Some(finish) = syntax::primitive_data_end(source, command, end) {
            return finish;
        }
        if matches!(base, "begingroup" | "bgroup") {
            self.state.depth += 1;
        } else if matches!(base, "endgroup" | "egroup") {
            self.state.depth = self.state.depth.saturating_sub(1);
        }
        if syntax::is_condition_command(base, config) {
            self.state.conditional_depth += 1;
        } else if base == "fi" {
            self.state.conditional_depth = self.state.conditional_depth.saturating_sub(1);
        }
        if let Some((name, begin, finish)) = syntax::env_at(source, cursor) {
            if name != "document" {
                if begin {
                    self.state.environment_depth += 1;
                } else {
                    self.state.environment_depth = self.state.environment_depth.saturating_sub(1);
                }
            }
            return finish;
        }
        if base == "string" || base == "noexpand" {
            let next = syntax::skip_trivia(source, end);
            return syntax::command_at(source, next).map_or_else(
                || next + source[next..].chars().next().map_or(0, char::len_utf8),
                |(_, end)| end,
            );
        }
        let scope = self.state.scope();
        let visible = scope != DeclarationScope::Local;
        let (finish, declarations) = site.parsed(&self.state, config, visible, event);
        if self.state.append_safe && finish == end && syntax::context_declaration_command(command) {
            self.state.append_safe = site.complete_for_append();
        }
        if finish == end
            && syntax::context_declaration_command(command)
            && !declaration_context_reader_complete(source, command, cursor, end, complete)
        {
            self.readiness = Readiness::Pending;
        }

        self.record(config, base, declarations, scope);
        finish
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The ordered declaration scan advances the token, protection and loader cursors together."
    )]
    fn scan(
        &mut self,
        source: &str,
        config: &Config,
        protected: &[Range<usize>],
        (mut cursor, loader_cut): (usize, Option<usize>),
        events: Vec<ContextDeclaration>,
        input: Option<(&ProjectReadIndex, SourceRevision)>,
    ) -> Option<Arc<ReaderRestart>> {
        let mut restart = None;
        let mut target = loader_cut
            .and_then(|cut| source.get(cursor..cut))
            .and_then(|chunk| chunk.rfind('\n'))
            .map_or(usize::MAX, |newline| cursor + newline + 1);
        let raw = input.and_then(|(index, revision)| index.raw_for(revision));
        let bodies = input.and_then(|(index, revision)| {
            index
                .protection_reader()
                .declaration_bodies(revision, config)
        });
        let mut events = events.into_iter().peekable();
        let mut reader_positions = crate::lexical_index::ReaderPositions::new(source, cursor, raw);
        let mut protected_index = if cursor > 0 {
            protected.partition_point(|range| range.end <= cursor)
        } else {
            0
        };
        while cursor < source.len() {
            while protected
                .get(protected_index)
                .is_some_and(|range| range.end <= cursor)
            {
                protected_index += 1;
            }
            let range = protected
                .get(protected_index)
                .filter(|range| range.start <= cursor);
            if cursor >= target {
                target = usize::MAX;
                if self.readiness != Readiness::Pending
                    && range.is_none_or(|range| range.start == cursor)
                    && self.state.continuation_operand_end <= cursor
                {
                    restart = Some(Arc::new(ReaderRestart {
                        offset: cursor,
                        reader: ReaderCheckpoint {
                            state: self.state.clone(),
                            output: None,
                            aliases_match_base: false,
                            readiness: self.readiness,
                        },
                    }));
                }
            }
            if let Some(range) = range.filter(|range| range.start == cursor)
                && (syntax::context_factory_range(source, range)
                    || syntax::token_data_range(source, range))
            {
                self.state.readable_factory_end = Some(range.end);
            }
            if let Some(range) =
                range.filter(|range| self.state.readable_factory_end != Some(range.end))
            {
                cursor = range.end;
                continue;
            }
            if source.as_bytes()[cursor] == b'%' {
                cursor = syntax::line_end(source, cursor);
                continue;
            }
            if let Some((command, end)) = syntax::command_at(source, cursor) {
                while events.next_if(|event| event.span.start < cursor).is_some() {}
                let event = events
                    .next_if(|event| event.span.start == cursor)
                    .or_else(|| {
                        let body = bodies?.get(cursor, end)?;
                        let base = command.trim_end_matches('*');
                        if matches!(base, "def" | "gdef" | "edef" | "xdef") {
                            syntax::context_primitive_declaration(
                                source,
                                cursor,
                                base,
                                end,
                                Some(body),
                            )
                        } else {
                            syntax::context_macro_declaration_with_body(
                                source,
                                cursor,
                                base,
                                end,
                                Some(config),
                                body,
                            )
                        }
                    });
                cursor = self.command(
                    DeclarationCommand {
                        source,
                        command,
                        cursor,
                        end,
                    },
                    config,
                    event,
                );
                continue;
            }
            match source.as_bytes()[cursor] {
                b'{' => {
                    self.state.depth += 1;
                    if self.state.append_safe {
                        self.state.continuation_groups.push(false);
                    }
                }
                b'}' => {
                    self.state.depth = self.state.depth.saturating_sub(1);
                    if self.state.append_safe {
                        self.state.continuation_groups.pop();
                    }
                }
                b'\\' => {
                    self.state.append_safe = false;
                    self.readiness = Readiness::Pending;
                }
                _ => (),
            }
            cursor += source[cursor..]
                .chars()
                .next()
                .expect("valid position")
                .len_utf8();
            // Declaration state changes only at these delimiters. A forward range
            // cursor bounds the byte search so protected text still participates
            // in exactly the same declaration/reader decisions.
            let next_range = protected[protected_index..]
                .iter()
                .find(|range| range.start >= cursor)
                .map_or(source.len(), |range| range.start);
            cursor = reader_positions
                .next_before(cursor, next_range)
                .unwrap_or(next_range);
        }
        restart
    }
}

fn infer_declaration_config_impl(
    source: &str,
    config: &Config,
    mode: InferenceMode,
    index: &mut DeclarationIndex,
    mut exports: Option<ExportRequest<'_>>,
) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
    let mut pending = DeclarationUpdate::prepare(source, config, index);
    let probe = pending.declarations;
    let declarations = probe.present || probe.tail_declaration;
    let required = declarations
        || probe.validation
        || probe.tail_validation
        || config.syntax.special.iter().any(|rule| rule.verbatim);
    if mode != InferenceMode::Reuse && !required {
        return Ok((config.clone(), false, DeclarationReuseBoundary::Pending));
    }
    let result = pending.ranges(source, config, &mut exports);
    if let Some(ExportRequest::All(cursor, snapshot)) = &mut exports {
        let (cursor, events) = pending.export_events(source, config, Some(cursor));
        **snapshot = Some(cursor.project_events(source, config, events.finish(&result)));
    }
    let protected = match result {
        Ok(ranges) => ranges,
        Err(error) => {
            index.work = pending.work;
            index.work.decision = ReaderDecision::ProtectionError;
            return if required {
                Err(error)
            } else {
                Ok((config.clone(), false, DeclarationReuseBoundary::Pending))
            };
        }
    };
    let prior = pending.previous.clone();
    let prefix = prior.as_deref().and_then(|saved| {
        if pending.protection.append.is_some()
            || Arc::ptr_eq(&saved.protection.ranges, &protected)
            || pending
                .reader_input(exports.as_ref())
                .is_some_and(|cursor| {
                    cursor.extends_protection(
                        saved.protection.end(),
                        &saved.protection.ranges,
                        &protected,
                    )
                })
            || saved.protection.reader_prefix_matches(source, &protected)
        {
            Some(saved)
        } else {
            pending.work.decision = ReaderDecision::ProtectionChanged;
            index.history.recover(saved, source, config, &protected)
        }
    });
    let boundary = if mode == InferenceMode::Reuse {
        let resume = prefix
            .filter(|saved| saved.boundary_resume)
            .map_or(0, |saved| saved.protection.end());
        pending.work.boundary_input = source.len() - resume;
        let bodies = pending.reader_input(exports.as_ref()).and_then(|input| {
            input
                .protection_reader()
                .declaration_bodies(pending.protection.revision, config)
        });
        let (boundary, reusable) =
            syntax::declaration_boundary_with_bodies(source, config, &protected, resume, bodies);
        pending.boundary_resume = reusable;
        boundary
    } else {
        DeclarationReuseBoundary::Pending
    };
    let result = if declarations {
        infer_reader(
            source,
            config,
            mode,
            &protected,
            prefix,
            &mut pending,
            exports,
        )
    } else {
        Ok((config.clone(), false))
    };

    index.work = pending.work;
    if result.is_ok() {
        index.input = pending.input.take();
        let checkpoint = pending.finish(source, config, protected, prefix);
        if let (Some(saved), Some(resumed)) = (prior.as_ref(), prefix)
            && resumed.protection.end() < saved.protection.end()
            && index
                .history
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(saved, active))
        {
            index.history.rewind();
        }
        index.history.publish(checkpoint);
        index.work.published = true;
        if !declarations {
            index.work.decision = ReaderDecision::NoDeclarations;
        }
    } else {
        index.work.decision = ReaderDecision::InferenceError;
    }
    result.map(|(options, independent)| (options, independent, boundary))
}

fn resume_reader<'a>(
    prefix: Option<&'a DeclarationCheckpoint>,
    source: &str,
    config: &Config,
    decision: &mut ReaderDecision,
) -> Option<(usize, &'a ReaderCheckpoint)> {
    prefix
        .map(|saved| {
            if saved.protection.end() == source.len() {
                return saved
                    .reader
                    .as_ref()
                    .map(|reader| (source.len(), reader))
                    .ok_or(ReaderDecision::ProtectionChanged);
            }
            let reader = saved.resumable(source, config)?;
            Ok((saved.protection.end(), reader))
        })
        .and_then(|resume| match resume {
            Ok(checkpoint) => {
                *decision = if checkpoint.0 == source.len() {
                    ReaderDecision::Exact
                } else if checkpoint.1.readiness == Readiness::DeclarationsOnly {
                    ReaderDecision::ResumedDeclarations
                } else {
                    ReaderDecision::Resumed
                };
                Some(checkpoint)
            }
            Err(reason) => {
                *decision = reason;
                None
            }
        })
}

#[expect(
    clippy::too_many_lines,
    reason = "Reader recovery, inference and checkpoint publication form one declaration transaction."
)]
fn infer_reader(
    source: &str,
    config: &Config,
    mode: InferenceMode,
    protected: &[Range<usize>],
    prefix: Option<&DeclarationCheckpoint>,
    pending: &mut DeclarationUpdate<'_>,
    exports: Option<ExportRequest<'_>>,
) -> Result<(Config, bool), FormatError> {
    let events = std::mem::take(&mut pending.protection.events);
    let line_boundary = source.is_empty() || source.ends_with('\n');
    let indented = !line_boundary && {
        let head = source.trim_end_matches([' ', '\t']);
        head.ends_with('\n') && protected.last().is_none_or(|range| range.end < head.len())
    };
    let supported =
        mode != InferenceMode::Options && syntax::declaration_reuse_config_supported(config);
    let guarded = supported && !has_reader_events(&config.syntax);
    let track_append = supported && (line_boundary || indented || pending.loader_cut.is_some());
    let mut decision = pending.work.decision;
    let mut resumed = resume_reader(prefix, source, config, &mut decision);
    if guarded && let Some(previous) = &pending.previous {
        let start = resumed.map_or(0, |(cursor, _)| cursor);
        if start == source.len() {
            pending.restart.clone_from(&previous.restart);
        } else if previous
            .restart
            .as_ref()
            .is_some_and(|point| point.offset > start)
            && let Some(point) = previous.guarded_restart(protected)
        {
            resumed = Some((point.offset, &point.reader));
            decision = ReaderDecision::ResumedEvent;
        }
    }
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    let started = std::time::Instant::now();
    let (cursor, state) = resumed.map_or_else(
        || {
            (
                0,
                DeclarationScanState {
                    append_safe: track_append,
                    ..Default::default()
                },
            )
        },
        |(start, reader)| (start, reader.state.clone()),
    );
    let mut reader = DeclarationReader {
        state,
        changed: resumed.is_none(),
        readiness: if line_boundary || indented || pending.loader_cut.is_some() {
            resumed.map_or(Readiness::Complete, |(_, saved)| match saved.readiness {
                Readiness::Indented => Readiness::Complete,
                readiness => readiness,
            })
        } else {
            Readiness::Pending
        },
    };
    if cursor < source.len() {
        let input = pending.reader_input(exports.as_ref());
        pending.restart = reader.scan(
            source,
            config,
            protected,
            (cursor, pending.loader_cut.filter(|_| guarded)),
            events,
            input.map(|index| (index, pending.protection.revision)),
        );
    }
    let state = reader.state;
    let independent =
        line_boundary && track_append && state.accepts_independent_append(source.len(), protected);
    let cached = resumed
        .filter(|_| !reader.changed)
        .and_then(|(_, saved)| saved.output.clone())
        .or_else(|| {
            let saved = pending.previous.as_ref()?.reader.as_ref()?;
            let output = saved.output.as_ref()?;
            (state.environments == saved.state.environments
                && state.commands == saved.state.commands)
                .then(|| Arc::clone(output))
        });
    let reuse_base_aliases = pending.protection.append.is_some()
        && resumed.is_some_and(|(_, saved)| saved.aliases_match_base);
    pending.work.scan_bytes = source.len() - cursor;
    pending.work.decision = decision;
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    let materialize = {
        let now = std::time::Instant::now();
        pending.work.bindings = now.duration_since(started);
        now
    };
    let mut output = config.clone();
    state.commands.apply(&mut output.syntax.commands);
    if let Some(cached) = &cached {
        cached.apply(&mut output);
    } else if !state.environments.is_empty() {
        apply_environments(source, config, &state, &mut output)?;
    }
    let file_options = matches!(exports, Some(ExportRequest::FileOptions(_)));
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    {
        pending.work.materialize = materialize.elapsed();
    }
    if !reuse_base_aliases {
        apply_declaration_aliases(source, config, protected, exports, pending, &mut output);
    }

    let inferred = cached.or_else(|| {
        (!state.environments.is_empty())
            .then(|| Arc::new(InferredSettings::between(config, &output)))
    });
    pending.reader = Some(ReaderCheckpoint {
        state,
        output: inferred,
        aliases_match_base: !file_options
            && output.syntax.inferred_environment_aliases
                == config.syntax.inferred_environment_aliases,
        readiness: if !line_boundary && !indented {
            Readiness::Pending
        } else if indented {
            match reader.readiness {
                Readiness::Complete => Readiness::Indented,
                _ => Readiness::Pending,
            }
        } else {
            reader.readiness
        },
    });
    Ok((output, independent))
}

fn apply_environment(output: &mut Config, config: &Config, declaration: &ContextDeclaration) {
    if declaration.raw && !output.protect.environments.contains(&declaration.name) {
        output.protect.environments.push(declaration.name.clone());
    }
    if let Some(arguments) = &declaration.arguments {
        if !config
            .syntax
            .environment_arguments
            .contains_key(&declaration.name)
            || config
                .syntax
                .inferred_environment_arguments
                .contains_key(&declaration.name)
        {
            output
                .syntax
                .inferred_environment_arguments
                .insert(declaration.name.clone(), arguments.clone());
        }
        output
            .syntax
            .environment_arguments
            .entry(declaration.name.clone())
            .or_insert_with(|| arguments.clone());
    }
}

fn apply_environments(
    source: &str,
    config: &Config,
    state: &DeclarationScanState,
    output: &mut Config,
) -> Result<(), FormatError> {
    let mut declarations: Vec<_> = state.environments.values().flatten().collect();
    declarations.sort_by(|left, right| {
        (left.span.start, left.environment, &left.name).cmp(&(
            right.span.start,
            right.environment,
            &right.name,
        ))
    });
    // Signature configuration does not imply list membership or raw safety.
    // Keep declaration bodies when either property still needs inference, and
    // avoid copying/reparsing a command-only context or fully covered targets.
    let infer_lists = config.syntax.infer_list_environments
        && declarations.iter().any(|declaration| {
            declaration.environment && !config.syntax.list_environments.contains(&declaration.name)
        });
    let infer_raw = declarations.iter().any(|declaration| {
        declaration.environment
            && !declaration.raw
            && !config.protect.environments.contains(&declaration.name)
    });
    let mut declaration_source = String::new();
    if infer_lists || infer_raw {
        let mut spans: Vec<_> = state
            .commands
            .spans()
            .chain(
                declarations
                    .iter()
                    .map(|declaration| (&declaration.span, true, declaration.name.as_str())),
            )
            .collect();
        spans.sort_unstable_by_key(|(span, environment, name)| (span.start, *environment, *name));
        spans.dedup_by(|left, right| left.0 == right.0);
        for (span, _, _) in spans {
            declaration_source.push_str(&source[span.clone()]);
            declaration_source.push('\n');
        }
    }
    for declaration in declarations {
        apply_environment(output, config, declaration);
    }
    if infer_lists {
        output
            .syntax
            .list_environments
            .extend(syntax::infer_list_environments_with_config(
                &declaration_source,
                &config.syntax.list_environments,
                config,
            ));
    }
    if infer_raw {
        let mut index = ProjectReadIndex::default();
        let batch = index.read_literal(
            &declaration_source,
            output,
            None,
            None,
            SourceRevision::new(&declaration_source),
        )?;
        for name in syntax::inferred_protected_environments(
            &declaration_source,
            output,
            &batch.output.ranges,
        ) {
            if !output.protect.environments.contains(&name) {
                output.protect.environments.push(name);
            }
        }
    }
    Ok(())
}

fn apply_declaration_aliases(
    source: &str,
    config: &Config,
    ranges: &[Range<usize>],
    exports: Option<ExportRequest<'_>>,
    pending: &mut DeclarationUpdate<'_>,
    output: &mut Config,
) {
    let local;
    let snapshot = match exports {
        Some(ExportRequest::FileOptions(_)) => return,
        Some(ExportRequest::All(_, snapshot)) => snapshot
            .as_ref()
            .expect("project events already dispatched"),
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        Some(ExportRequest::Known(exports)) => exports,
        None => {
            let (cursor, events) = pending.export_events(source, config, None);
            local = cursor.project_events(source, config, events.protected(ranges));
            &local
        }
    };
    apply_exported_aliases(snapshot, output);
}

fn apply_exported_aliases(exports: &crate::source_model::ProjectExports, output: &mut Config) {
    for (name, alias) in &exports.0 {
        if let Some(alias) = alias {
            output
                .syntax
                .inferred_environment_aliases
                .entry(name.clone())
                .or_insert_with(|| alias.clone());
        }
    }
}

fn declaration_context_reader_complete(
    source: &str,
    command: &str,
    cursor: usize,
    end: usize,
    complete: bool,
) -> bool {
    if syntax::source_environment_declaration(source, cursor, command, end).is_some() {
        return true;
    }
    let base = command.trim_end_matches('*');
    if syntax::latex_macro_definition(base) || matches!(base, "def" | "gdef" | "edef" | "xdef") {
        syntax::macro_body(source, base, end).is_some()
            || unsupported_macro_reader_settled(source, base, end)
    } else if matches!(base, "let" | "futurelet") {
        complete
    } else if base == "newtheorem" {
        syntax::context_theorem_declaration(source, cursor, command, end).is_some()
            || unsupported_braced_reader_settled(source, end, 2)
    } else if base == "newlist" {
        let mut after = end;
        (0..3).all(|_| syntax::context_argument(source, &mut after, b'{', b'}').is_some())
    } else {
        syntax::context_box_declaration(source, cursor, base, end).is_some()
            || crate::packages::environments::verbatim_declaration(source, base, end).is_some()
    }
}

// Optional brackets may occur between the required groups. A closed but
// unsupported slot is stable; a missing or unclosed slot needs more source.
fn unsupported_braced_reader_settled(source: &str, end: usize, groups: usize) -> bool {
    let mut cursor = syntax::skip_trivia(source, end);
    for _ in 0..groups {
        while source.as_bytes().get(cursor) == Some(&b'[') {
            let Some(end) = syntax::balanced_end(source, cursor, b'[', b']') else {
                return false;
            };
            cursor = syntax::skip_trivia(source, end);
        }
        let Some(&token) = source.as_bytes().get(cursor) else {
            return false;
        };
        if token != b'{' {
            return true;
        }
        let Some(end) = syntax::balanced_end(source, cursor, b'{', b'}') else {
            return false;
        };
        cursor = syntax::skip_trivia(source, end);
    }
    while source.as_bytes().get(cursor) == Some(&b'[') {
        let Some(end) = syntax::balanced_end(source, cursor, b'[', b']') else {
            return false;
        };
        cursor = syntax::skip_trivia(source, end);
    }
    true
}

// A non-group token in a required braced slot makes the curated declaration
// permanently unsupported. Appending later text cannot repair that slot.
// Missing or unclosed operands retain complete-history fallback.
fn unsupported_macro_reader_settled(source: &str, name: &str, end: usize) -> bool {
    if matches!(name, "def" | "gdef" | "edef" | "xdef") {
        return false;
    }
    let mut cursor = syntax::skip_trivia(source, end);
    let Some(&token) = source.as_bytes().get(cursor) else {
        return false;
    };
    cursor = if token == b'{' {
        let Some(end) = syntax::balanced_end(source, cursor, b'{', b'}') else {
            return false;
        };
        end
    } else if token == b'\\' {
        let Some((_, end)) = syntax::command_at(source, cursor) else {
            return false;
        };
        end
    } else {
        return true;
    };
    cursor = syntax::skip_trivia(source, cursor);
    while source.as_bytes().get(cursor) == Some(&b'[') {
        let Some(end) = syntax::balanced_end(source, cursor, b'[', b']') else {
            return false;
        };
        cursor = syntax::skip_trivia(source, end);
    }
    let groups = 1
        + usize::from(name.contains("Document"))
        + usize::from(name.to_ascii_lowercase().contains("environment"));
    for _ in 0..groups {
        let Some(&token) = source.as_bytes().get(cursor) else {
            return false;
        };
        if token != b'{' {
            return true;
        }
        let Some(end) = syntax::balanced_end(source, cursor, b'{', b'}') else {
            return false;
        };
        cursor = syntax::skip_trivia(source, end);
    }
    true
}
