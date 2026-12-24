//! Persistent declaration state and checkpoint inference for project
//! preparation.

use crate::syntax::{self, CompiledSyntax, ContextDeclaration, DeclarationReuseBoundary};

use crate::config::{CommandRule, EnvironmentArguments, ProtectConfig, SyntaxConfig};
use crate::{Config, FormatError};
use std::collections::{BTreeMap, HashMap, HashSet};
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
    infer_declaration_config_impl(source, config, false, false, None, None)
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
    infer_declaration_config_impl(source, config, true, false, None, None)
        .map(|(config, safe, _)| (config, safe))
}

/// Share protection analysis between declaration inference and its reuse gate.
#[doc(hidden)]
pub fn infer_declaration_config_with_reuse(
    source: &str,
    config: &Config,
) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
    infer_declaration_config_impl(source, config, true, true, None, None)
}

/// Append-only declaration analysis for one immutable base configuration.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct DeclarationIndex {
    compiled: Option<Arc<CompiledSyntax>>,
    protection_config: Option<Arc<ProtectionConfig>>,
    source_len: usize,
    protection: Option<ProtectionSnapshot>,
    supplied: Option<Arc<SuppliedProtection>>,
    markers: Arc<super::protection_tape::MarkerCursor>,
    state: Arc<DeclarationScanState>,
    output: Option<Arc<InferredSettings>>,
    aliases_match_base: bool,
    reusable: bool,
    last_scan_bytes: usize,
    last_incremental: bool,
    last_protection_scan_bytes: usize,
}

#[derive(Clone)]
struct ProtectionSnapshot {
    end: usize,
    ranges: Arc<Vec<Range<usize>>>,
    checkpoint: super::protection_checkpoint::ProtectionCheckpoint,
}

struct SuppliedProtection {
    end: usize,
    digest: blake3::Hash,
    config: Arc<ProtectionConfig>,
    ranges: Arc<Vec<Range<usize>>>,
}

impl ProtectionSnapshot {
    fn reader_prefix_matches(&self, source: &str, ranges: &[Range<usize>]) -> bool {
        let prefix = &ranges[..ranges.partition_point(|range| range.start < self.end)];
        if prefix == self.ranges.as_slice() {
            return true;
        }
        let Some((old_tail, old_prefix)) = self.ranges.split_last() else {
            return false;
        };
        let Some((tail, preceding)) = prefix.split_last() else {
            return false;
        };
        old_tail.end == self.end
            && tail.start == old_tail.start
            && tail.end > self.end
            && preceding == old_prefix
            && !syntax::context_factory_range(&source[..self.end], old_tail)
            && !syntax::token_data_range(&source[..self.end], old_tail)
            && !syntax::context_factory_range(source, tail)
            && !syntax::token_data_range(source, tail)
    }
}

struct InferredSettings {
    commands: BTreeMap<String, CommandRule>,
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
            commands: changed(&base.syntax.commands, &output.syntax.commands),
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

    fn apply(&self, base: &Config) -> Config {
        let mut output = base.clone();
        output.syntax.commands.extend(self.commands.clone());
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
        output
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
        && config.syntax.special.is_empty()
}

const fn has_reader_events(syntax: &SyntaxConfig) -> bool {
    !syntax.verbatim_environment_events.is_empty()
        || !syntax.package_load_events.is_empty()
        || !syntax.command_import_events.is_empty()
        || !syntax.environment_alias_events.is_empty()
        || !syntax.environment_argument_events.is_empty()
}

pub(super) struct ProtectionConfig {
    syntax: SyntaxConfig,
    protect: ProtectConfig,
    switches: ProtectionSwitches,
}

#[derive(PartialEq, Eq)]
struct ProtectionSwitches {
    algorithm2e: bool,
    expl3: bool,
    breaks: BreakProtection,
    align_consecutive: bool,
}

#[derive(PartialEq, Eq)]
struct BreakProtection {
    enabled: bool,
    pgfplots_tables: bool,
    pgfplots_named_tables: bool,
}

impl From<&Config> for ProtectionSwitches {
    fn from(config: &Config) -> Self {
        Self {
            algorithm2e: config.code.algorithm2e,
            expl3: config.code.expl3,
            breaks: BreakProtection {
                enabled: config.breaks.enabled,
                pgfplots_tables: config.breaks.pgfplots_tables,
                pgfplots_named_tables: config.breaks.pgfplots_named_tables,
            },
            align_consecutive: config.arguments.align_consecutive,
        }
    }
}

impl ProtectionConfig {
    pub(super) fn matches(&self, config: &Config) -> bool {
        self.syntax == config.syntax
            && self.protect == config.protect
            && self.switches == ProtectionSwitches::from(config)
    }
}

impl From<&Config> for ProtectionConfig {
    fn from(config: &Config) -> Self {
        Self {
            syntax: config.syntax.clone(),
            protect: config.protect.clone(),
            switches: config.into(),
        }
    }
}

#[derive(Clone, Default)]
struct DeclarationScanState {
    selected: HashMap<(bool, String), ContextDeclaration>,
    ambiguous: HashSet<(bool, String)>,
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
    /// Project loader membership at an exactly validated cut. `None` requires the
    /// full preview.
    #[doc(hidden)]
    #[must_use]
    pub fn literal_loader_shadowed(
        &self,
        source: &str,
        config: &Config,
        loader: &str,
    ) -> Option<bool> {
        let configured = config.syntax.commands.contains_key(loader);
        let previous = self.protection.as_ref().filter(|_| {
            self.protection_config
                .as_ref()
                .is_some_and(|base| base.matches(config))
        });
        let previous_shadow = || {
            configured
                || self
                    .output
                    .as_ref()
                    .is_some_and(|output| output.commands.contains_key(loader))
        };
        if let Some(previous) = previous
            && previous.checkpoint.is_exact(source, config)
        {
            return Some(previous_shadow());
        }
        let offer = self.supplied.as_ref()?;
        if offer.end != source.len()
            || !offer.config.matches(config)
            || offer.digest != blake3::hash(source.as_bytes())
        {
            return None;
        }
        let (text, shadowed) = if let Some(previous) = previous
            && self.reusable
            && self.source_len == previous.end
            && self.can_extend_reader(source, config)
            && self
                .state
                .selected
                .keys()
                .all(|(environment, _)| !environment)
            && previous
                .checkpoint
                .validate_append(source, previous.end, config)
                .is_some()
            && previous.reader_prefix_matches(source, &offer.ranges)
        {
            (&source[previous.end..], previous_shadow())
        } else {
            (source, configured)
        };
        for start in memchr::memchr_iter(b'\\', text.as_bytes()) {
            let Some((command, end)) = syntax::command_at(text, start) else {
                continue;
            };
            if !syntax::context_declaration_command(command) {
                continue;
            }
            let base = super::unstarred(command);
            let mut target = syntax::skip_trivia(text, end);
            if super::classic_command_definition(base) {
                if text.as_bytes().get(target) == Some(&b'{') {
                    target = syntax::skip_trivia(text, target + 1);
                }
            } else if !matches!(base, "def" | "gdef" | "edef" | "xdef" | "let" | "futurelet") {
                return None;
            }
            let (name, _) = syntax::command_at(text, target)?;
            if name == loader || name == "csname" {
                return None;
            }
        }
        Some(shadowed)
    }

    fn begin_scan(&mut self) -> bool {
        self.last_scan_bytes = 0;
        self.last_incremental = false;
        std::mem::take(&mut self.reusable)
    }

    fn can_extend_reader(&self, source: &str, config: &Config) -> bool {
        self.source_len < source.len()
            && syntax::declaration_reuse_config_supported(config)
            && !has_reader_events(&config.syntax)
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
        let config = self
            .protection_config
            .as_ref()
            .filter(|base| base.matches(config))
            .cloned()
            .unwrap_or_else(|| Arc::new(config.into()));
        self.supplied = Some(Arc::new(SuppliedProtection {
            end: source.len(),
            digest: blake3::hash(source.as_bytes()),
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
        infer_declaration_config_impl(
            source,
            config,
            true,
            true,
            Some(self),
            Some(ExportRequest::FileOptions),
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
        *snapshot = None;
        infer_declaration_config_impl(
            source,
            config,
            true,
            true,
            Some(self),
            Some(ExportRequest::All(exports, snapshot)),
        )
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
            true,
            true,
            Some(self),
            Some(ExportRequest::Known(exports)),
        )
    }

    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn infer_with_alias_index(
        &mut self,
        source: &str,
        config: &Config,
        aliases: &mut crate::source_model::ProjectAliasIndex,
    ) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
        infer_declaration_config_impl(
            source,
            config,
            true,
            true,
            Some(self),
            Some(ExportRequest::Aliases(aliases)),
        )
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn reader_settled(&self) -> bool {
        self.reusable
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn scan_work(&self) -> (usize, bool) {
        (self.last_scan_bytes, self.last_incremental)
    }

    /// Bytes submitted to a full protection scan by the most recent call.
    /// Cached protection reuse reports zero.
    #[doc(hidden)]
    #[must_use]
    pub const fn protection_scan_bytes(&self) -> usize {
        self.last_protection_scan_bytes
    }

    /// Borrow original-byte protection for the same append-only source and base
    /// settings.
    #[doc(hidden)]
    #[must_use]
    pub fn protected_prefix(&self, source: &str, config: &Config) -> Option<&[Range<usize>]> {
        let snapshot = self.protection.as_ref()?;
        (snapshot.checkpoint.config.matches(config)
            && snapshot.checkpoint.resumes_whitespace(source))
        .then_some(snapshot.checkpoint.ranges.as_slice())
    }
}

/// The source must retain its existing prefix; changed base settings invalidate
/// cached state.
#[doc(hidden)]
pub fn infer_declaration_config_indexed(
    source: &str,
    config: &Config,
    index: &mut DeclarationIndex,
) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
    infer_declaration_config_impl(source, config, true, true, Some(index), None)
}

enum ExportRequest<'a> {
    FileOptions,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    Known(&'a crate::source_model::ProjectExports),
    All(
        &'a mut crate::source_model::ProjectExportIndex,
        &'a mut Option<crate::source_model::ProjectExports>,
    ),
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    Aliases(&'a mut crate::source_model::ProjectAliasIndex),
}

struct DeclarationProtection<'a> {
    source: &'a str,
    config: &'a Config,
    digest: Option<blake3::Hash>,
    hasher: Option<blake3::Hasher>,
    previous: Option<ProtectionSnapshot>,
    supplied: Option<Arc<SuppliedProtection>>,
    compiled: Option<Arc<CompiledSyntax>>,
    incremental: bool,
    append_plan: Option<super::protection_checkpoint::AppendPlan<'a>>,
}

impl<'a> DeclarationProtection<'a> {
    fn prepare(
        source: &'a str,
        config: &'a Config,
        mut index: Option<&mut DeclarationIndex>,
    ) -> Self {
        let supplied = index.as_mut().and_then(|index| index.supplied.take());
        if let Some(index) = index.as_mut()
            && index
                .protection_config
                .as_ref()
                .is_none_or(|base| !base.matches(config))
        {
            **index = DeclarationIndex {
                protection_config: Some(Arc::new(config.into())),
                ..Default::default()
            };
        }
        let compiled = if let Some(index) = index.as_mut() {
            if index.compiled.is_none() && memchr::memchr2(b'\\', b'%', source.as_bytes()).is_some()
            {
                index.compiled = syntax::compile(&config.syntax).ok().map(Arc::new);
            }
            index.compiled.clone()
        } else {
            None
        };
        let mut previous = index.as_mut().and_then(|index| index.protection.take());
        let mut append_plan = None;
        let mut hasher = None;
        let digest = index.as_ref().map(|_| {
            if let Some(snapshot) = &previous
                && let Some(validated) =
                    snapshot
                        .checkpoint
                        .validate_append(source, snapshot.end, config)
            {
                let digest = validated.digest();
                hasher = Some(validated.hasher());
                append_plan = validated.plan(config);
                digest
            } else {
                previous = None;
                let mut hash = blake3::Hasher::new();
                hash.update(source.as_bytes());
                let digest = hash.finalize();
                hasher = Some(hash);
                digest
            }
        });
        if previous.is_none()
            && let Some(index) = index.as_mut()
        {
            index.markers = Arc::default();
        }
        let protection_incremental = append_plan.is_some();
        let supplied = supplied.filter(|offer| {
            offer.end == source.len()
                && Some(offer.digest) == digest
                && offer.config.matches(config)
        });

        Self {
            source,
            config,
            digest,
            hasher,
            previous,
            supplied,
            compiled,
            incremental: protection_incremental,
            append_plan,
        }
    }

    fn ranges(
        &self,
        index: Option<&mut DeclarationIndex>,
    ) -> Result<Arc<Vec<Range<usize>>>, FormatError> {
        let source = self.source;
        let config = self.config;
        if let Some(offer) = &self.supplied {
            Ok(Arc::clone(&offer.ranges))
        } else if let Some(plan) = &self.append_plan {
            let suffix = plan.suffix();
            let previous = self
                .previous
                .as_ref()
                .expect("append plans require a prior checkpoint");
            if plan.scan_bytes() == 0 {
                return Ok(Arc::clone(&previous.ranges));
            }
            super::protected_ranges_indexed(
                suffix,
                config,
                self.compiled.as_deref(),
                Some(&mut Vec::new()),
                super::ReaderScan::default(),
                None,
            )
            .map(|suffix_ranges| plan.ranges(&previous.ranges, &suffix_ranges))
        } else if let Some(index) = index {
            if source.len() < 32 * 1024 {
                return syntax::declaration_export_protection(
                    source,
                    config,
                    self.compiled.as_deref(),
                )
                .map(Arc::new);
            }
            let markers = Arc::make_mut(&mut index.markers)
                .update(source, self.previous.as_ref().map(|snapshot| snapshot.end));
            super::protected_ranges_indexed(
                source,
                config,
                self.compiled.as_deref(),
                Some(&mut Vec::new()),
                super::ReaderScan::default(),
                markers,
            )
            .map(Arc::new)
        } else {
            syntax::protected_ranges(source, config).map(Arc::new)
        }
    }

    fn snapshot(&mut self, ranges: Arc<Vec<Range<usize>>>) -> ProtectionSnapshot {
        let source = self.source;
        let digest = self.digest.expect("only indexed scans publish protection");
        let settings = self
            .previous
            .as_ref()
            .map(|previous| Arc::clone(&previous.checkpoint.config))
            .filter(|settings| settings.matches(self.config))
            .unwrap_or_else(|| Arc::new(self.config.into()));
        let checkpoint = self.append_plan.take().map_or_else(
            || {
                super::protection_checkpoint::ProtectionCheckpoint::scanned(
                    source,
                    digest,
                    self.config,
                    Arc::clone(&settings),
                    Arc::clone(&ranges),
                    self.hasher
                        .take()
                        .expect("only indexed scans publish protection"),
                )
            },
            |plan| plan.finish(Arc::clone(&settings), Arc::clone(&ranges)),
        );
        ProtectionSnapshot {
            end: source.len(),
            ranges,
            checkpoint,
        }
    }

    fn without_declarations(
        &mut self,
        reuse: bool,
        mut index: Option<&mut DeclarationIndex>,
    ) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
        let source = self.source;
        let config = self.config;
        let validate_protection = syntax::declaration_protection_validation_needed(source, config);
        if let Some(index) = index.as_mut() {
            index.last_protection_scan_bytes =
                if self.supplied.is_some() || !(validate_protection || reuse) {
                    0
                } else if self.incremental {
                    self.append_plan
                        .as_ref()
                        .map_or(0, super::protection_checkpoint::AppendPlan::scan_bytes)
                } else {
                    source.len()
                };
        }
        // The original no-declaration inference only validates protection
        // when requested by its established gate. Conservative false metadata
        // needs no extra reader/protection scan and cannot conceal an error.
        let protected = if validate_protection {
            Some(self.ranges(index.as_deref_mut())?)
        } else if reuse {
            self.ranges(index.as_deref_mut()).ok()
        } else {
            None
        };
        let boundary = protected
            .as_ref()
            .filter(|_| reuse)
            .map_or(DeclarationReuseBoundary::Pending, |ranges| {
                syntax::declaration_reuse_boundary_with_ranges(source, config, ranges)
            });
        if let Some(index) = index {
            index.protection = protected.map(|ranges| self.snapshot(ranges));
            index.output = None;
        }
        Ok((config.clone(), false, boundary))
    }
}

#[derive(Clone, Copy)]
struct DeclarationCommand<'a> {
    source: &'a str,
    command: &'a str,
    cursor: usize,
    end: usize,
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

    fn parsed(
        self,
        state: &DeclarationScanState,
        config: &Config,
        visible: bool,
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
            if let Some(declaration) = syntax::context_macro_declaration_with_config(
                source,
                cursor,
                base,
                end,
                Some(config),
            ) {
                finish = declaration.span.end;
                declarations.push(declaration);
            }
        } else if matches!(base, "def" | "gdef" | "edef" | "xdef" | "let" | "futurelet") {
            if let Some(declaration) =
                syntax::context_primitive_declaration(source, cursor, base, end)
            {
                finish = declaration.span.end;
                if state
                    .selected
                    .contains_key(&(true, declaration.name.clone()))
                {
                    let mut environment = declaration.clone();
                    environment.environment = true;
                    declarations.push(environment);
                }
                if let Some(name) = declaration.name.strip_prefix("end")
                    && state.selected.contains_key(&(true, name.to_owned()))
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
            && !state.selected.contains_key(&(false, base.to_owned()))
            && !state.ambiguous.contains(&(false, base.to_owned()))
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
    complete: bool,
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
        if scope == DeclarationScope::TopLevel {
            let provide = base.starts_with("provide") || base.starts_with("Provide");
            for declaration in declarations {
                let key = (declaration.environment, declaration.name.clone());
                let configured = if declaration.environment {
                    config
                        .syntax
                        .environment_arguments
                        .contains_key(&declaration.name)
                        || config.protect.environments.contains(&declaration.name)
                        || config.syntax.list_environments.contains(&declaration.name)
                        || crate::layout::environment_signature(&declaration.name).is_some()
                } else {
                    config.syntax.commands.contains_key(&declaration.name)
                        || config.syntax.headings.contains_key(&declaration.name)
                        || config.protect.commands.contains(&declaration.name)
                        || syntax::context_builtin_command(&declaration.name)
                };
                if !provide
                    || !configured
                        && !self.state.selected.contains_key(&key)
                        && !self.state.ambiguous.contains(&key)
                {
                    self.state.ambiguous.remove(&key);
                    self.state.selected.insert(key, declaration);
                }
            }
        } else if scope == DeclarationScope::Conditional {
            // An unevaluated branch can replace prior syntax. Dropping that
            // inference keeps later calls conservative without executing TeX.
            for declaration in declarations {
                let key = (declaration.environment, declaration.name);
                self.state.selected.remove(&key);
                self.state.ambiguous.insert(key);
            }
        }
    }

    fn command(&mut self, site: DeclarationCommand<'_>, config: &Config, indexed: bool) -> usize {
        let DeclarationCommand {
            source,
            command,
            cursor,
            end,
        } = site;
        let base = command.trim_end_matches('*');
        let complete = !(indexed || self.state.append_safe)
            || syntax::declaration_reader_complete(source, command, cursor, end);
        if indexed {
            self.complete &= complete
                && !(matches!(base, "string" | "noexpand")
                    && syntax::skip_trivia(source, end) == source.len())
                && !(syntax::inferred_condition(base, source, end)
                    && !syntax::primitive_condition(base)
                    && syntax::skip_trivia(source, end) == source.len());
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
        let (finish, declarations) = site.parsed(&self.state, config, visible);
        if self.state.append_safe && finish == end && syntax::context_declaration_command(command) {
            self.state.append_safe = site.complete_for_append();
        }
        self.changed |= visible && !declarations.is_empty();
        if indexed && finish == end && syntax::context_declaration_command(command) {
            self.complete &=
                declaration_context_reader_complete(source, command, cursor, end, complete);
        }

        self.record(config, base, declarations, scope);
        finish
    }

    fn scan(
        &mut self,
        source: &str,
        config: &Config,
        protected: &[Range<usize>],
        mut cursor: usize,
        indexed: bool,
    ) {
        let reader_start = cursor;
        let mut reader_positions =
            crate::source_model::SourceModel::reader_positions(&source[reader_start..])
                .map(|at| at + reader_start)
                .peekable();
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
                cursor = self.command(
                    DeclarationCommand {
                        source,
                        command,
                        cursor,
                        end,
                    },
                    config,
                    indexed,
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
                    self.complete = false;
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
            while reader_positions.next_if(|&at| at < cursor).is_some() {}
            cursor = reader_positions
                .peek()
                .map_or(next_range, |&at| at.min(next_range));
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Declaration inference applies related syntax rules in precedence order."
)]
fn infer_declaration_config_impl(
    source: &str,
    config: &Config,
    continuation: bool,
    reuse: bool,
    mut index: Option<&mut DeclarationIndex>,
    exports: Option<ExportRequest<'_>>,
) -> Result<(Config, bool, DeclarationReuseBoundary), FormatError> {
    let mut protection = DeclarationProtection::prepare(source, config, index.as_deref_mut());
    let indexed = index.is_some();
    let was_reusable = index
        .as_deref_mut()
        .is_some_and(DeclarationIndex::begin_scan);
    if !syntax::has_context_declaration(source) {
        return protection.without_declarations(reuse, index);
    }
    if let Some(index) = index.as_mut() {
        index.last_protection_scan_bytes = if protection.supplied.is_some() {
            0
        } else if protection.incremental {
            protection
                .append_plan
                .as_ref()
                .map_or(0, super::protection_checkpoint::AppendPlan::scan_bytes)
        } else {
            source.len()
        };
    }
    let protected = protection.ranges(index.as_deref_mut())?;
    let boundary = if reuse {
        syntax::declaration_reuse_boundary_with_ranges(source, config, &protected)
    } else {
        DeclarationReuseBoundary::Pending
    };
    let initial_append_safe = continuation
        && syntax::declaration_reuse_config_supported(config)
        && (source.is_empty() || source.ends_with('\n'));
    let cached_output = if protection.previous.is_some() {
        index.as_mut().and_then(|index| index.output.take())
    } else {
        None
    };
    let resumed = index.as_deref_mut().filter(|index| {
        was_reusable
            && protection.previous.as_ref().is_some_and(|snapshot| {
                index.can_extend_reader(source, config)
                    && (protection.incremental
                        || snapshot.reader_prefix_matches(source, &protected))
            })
    });
    let incremental = resumed.is_some();
    let (cursor, state) = resumed.map_or_else(
        || {
            (
                0,
                DeclarationScanState {
                    append_safe: initial_append_safe,
                    ..Default::default()
                },
            )
        },
        |index| {
            (
                index.source_len,
                Arc::unwrap_or_clone(std::mem::take(&mut index.state)),
            )
        },
    );
    if let Some(index) = index.as_mut() {
        index.reusable = false;
        index.last_scan_bytes = source.len() - cursor;
        index.last_incremental = incremental;
    }
    let mut reader = DeclarationReader {
        state,
        changed: !incremental,
        complete: source.is_empty() || source.ends_with('\n'),
    };
    reader.scan(source, config, &protected, cursor, indexed);
    let state = reader.state;
    let independent_append_safe =
        initial_append_safe && state.accepts_independent_append(source.len(), &protected);
    let cached_output = cached_output.filter(|_| {
        !reader.changed
            || !incremental
                && index.as_ref().is_some_and(|index| {
                    index.state.selected == state.selected
                        && index.state.ambiguous == state.ambiguous
                })
    });
    let mut output = if let Some(cached) = &cached_output {
        cached.apply(config)
    } else {
        declaration_config_from_state(source, config, &state.selected, &state.ambiguous)?
    };
    let file_options = matches!(exports, Some(ExportRequest::FileOptions));
    let reuse_base_aliases = incremental
        && protection.incremental
        && index.as_ref().is_some_and(|index| index.aliases_match_base);
    if !reuse_base_aliases {
        apply_declaration_aliases(source, config, &protected, indexed, exports, &mut output);
    }
    if let Some(index) = index {
        index.source_len = source.len();
        index.protection = Some(protection.snapshot(protected));
        index.state = Arc::new(state);
        index.aliases_match_base = !file_options
            && output.syntax.inferred_environment_aliases
                == config.syntax.inferred_environment_aliases;
        index.output = cached_output;
        index
            .output
            .get_or_insert_with(|| Arc::new(InferredSettings::between(config, &output)));
        index.reusable = reader.complete;
    }
    Ok((output, independent_append_safe, boundary))
}

fn apply_declaration(output: &mut Config, config: &Config, declaration: &ContextDeclaration) {
    if declaration.environment {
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
    } else if declaration.name != "pie" && !output.syntax.commands.contains_key(&declaration.name) {
        // TikZ installs its picture-local pie alias on every picture entry.
        // A source binding outside that scope cannot become a global
        // formatting rule. Explicit user syntax is retained in the clone.
        let rule = declaration
            .arguments
            .as_ref()
            .and_then(|arguments| {
                let signature = arguments.signature.as_deref()?;
                let required = signature.strip_prefix('o').unwrap_or(signature);
                Some(if required.bytes().all(|slot| slot == b'm') {
                    crate::config::CommandRule {
                        arguments: Some(required.len()),
                        optional_arguments: signature.starts_with('o'),
                        ..Default::default()
                    }
                } else {
                    crate::config::CommandRule {
                        signature: Some(signature.to_owned()),
                        ..Default::default()
                    }
                })
            })
            .or_else(|| {
                syntax::context_builtin_command(&declaration.name).then(|| {
                    crate::config::CommandRule {
                        // The original built-in grammar is unavailable. This generic
                        // rule retains ordinary argument grouping and disables package
                        // or project-loader assumptions about the overwritten command.
                        optional_arguments: true,
                        ..Default::default()
                    }
                })
            });
        if let Some(rule) = rule {
            output
                .syntax
                .commands
                .entry(declaration.name.clone())
                .or_insert(rule);
        }
    }
}

fn declaration_config_from_state(
    source: &str,
    config: &Config,
    selected: &HashMap<(bool, String), ContextDeclaration>,
    ambiguous: &HashSet<(bool, String)>,
) -> Result<Config, FormatError> {
    let mut declarations: Vec<_> = selected.values().collect();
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
    let need_declaration_source = infer_lists || infer_raw;
    let mut declaration_source = String::new();
    let mut last_span = None;
    let mut output = config.clone();
    for declaration in &declarations {
        if need_declaration_source && last_span.as_ref() != Some(&declaration.span) {
            declaration_source.push_str(&source[declaration.span.clone()]);
            declaration_source.push('\n');
            last_span = Some(declaration.span.clone());
        }
        apply_declaration(&mut output, config, declaration);
    }
    for (environment, name) in ambiguous {
        if !*environment && syntax::context_builtin_command(name) {
            output
                .syntax
                .commands
                .entry(name.clone())
                .or_insert_with(|| crate::config::CommandRule {
                    optional_arguments: true,
                    ..Default::default()
                });
        }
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
        let declaration_ranges = syntax::protected_ranges(&declaration_source, &output)?;
        for name in syntax::inferred_protected_environments(
            &declaration_source,
            &output,
            &declaration_ranges,
        ) {
            if !output.protect.environments.contains(&name) {
                output.protect.environments.push(name);
            }
        }
    }
    Ok(output)
}

fn apply_declaration_aliases(
    source: &str,
    config: &Config,
    ranges: &[Range<usize>],
    indexed: bool,
    exports: Option<ExportRequest<'_>>,
    output: &mut Config,
) {
    // The same source-ordered binding index supplies aliases to imported files.
    // Explicit configuration wins over source declarations.
    let aliases = match exports {
        Some(ExportRequest::FileOptions) => return,
        Some(ExportRequest::All(index, snapshot)) => {
            let exports = snapshot.insert(index.snapshot(source, config, Some(ranges)));
            apply_exported_aliases(exports, output);
            return;
        }
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        Some(ExportRequest::Known(exports)) => {
            apply_exported_aliases(exports, output);
            return;
        }
        #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
        Some(ExportRequest::Aliases(index)) => index.aliases(source, config, ranges),
        None if indexed => {
            crate::source_model::SourceModel::indexed_aliases_with_ranges(source, config, ranges)
        }
        None => crate::source_model::SourceModel::aliases_with_ranges(source, config, ranges),
    };
    for (name, alias) in aliases {
        output
            .syntax
            .inferred_environment_aliases
            .entry(name)
            .or_insert(alias);
    }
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
