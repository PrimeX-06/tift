//! Lossless source snapshots and source-ordered semantic events.
//!
//! Every byte belongs to exactly one lexical token. Semantic rules annotate
//! those tokens; they never replace the original spelling or discard recovery
//! text. Definitions, scope, conditional branches and environment boundaries
//! share this index, including the project loader's exported bindings.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use crate::config::{EnvironmentAlias, EnvironmentArguments};
use crate::lexical_index::{
    AppendProtectedTokens, LexicalIndex, PrefixGroupPairs, RawTokenStream, SourceTokens, TokenView,
};
use crate::semantic_index::{InvocationRules, PositionMap, SemanticIndex};
use crate::source::dependencies::{ReaderSettings, SourceRevision, SourceUpdate};
use crate::source_document::SourceDocument;
use crate::{CompiledConfig, Config, Diagnostic, Severity, syntax};

pub use crate::lexical_index::{MappedToken, SourceToken, SourceTokenKind};

mod expansion;
mod latex;
mod named_wrapper;

use expansion::Forwarding;
pub use expansion::{BindingSite, Expansion, ExpansionStep, Resolution};
pub use latex::{ArgumentRole, LatexNode, LatexTree, NodeKind};
use named_wrapper::NamedWrapper;

pub(crate) fn printed_command(name: &str) -> bool {
    matches!(
        name,
        "emph"
            | "textbf"
            | "textit"
            | "textmd"
            | "textnormal"
            | "textrm"
            | "textsc"
            | "textsf"
            | "textsl"
            | "texttt"
            | "textup"
    )
}

pub(crate) fn paragraph_environment(name: &str) -> bool {
    matches!(
        name,
        "quote" | "quotation" | "center" | "flushleft" | "flushright"
    )
}

pub(crate) type LoaderPositions = HashMap<(String, usize), Range<usize>>;

/// Identifies the source of a command meaning in the rule registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleOrigin {
    /// Supplied by the formatter's built-in TeX or package knowledge.
    Builtin,
    /// Supplied by syntax settings, such as a configured command signature or alias.
    Configuration,
    /// Derived from a binding or declaration in the source being analyzed or imported.
    Source,
}

/// Extension meanings are independent of their declaration syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleMeaning {
    /// Acts as the opening or closing boundary of the named environment.
    Environment(EnvironmentAlias),
    /// Reads operands according to the recorded argument specification.
    Arguments(EnvironmentArguments),
    /// Opens a TeX conditional; its truth value need not be known.
    Condition,
    /// A declaration shadows a package rule whose meaning is unavailable.
    Unknown,
}

/// A resolved command meaning with its origin and optional declaration span.
#[derive(Debug, Clone)]
pub struct SyntaxRule {
    /// Control-sequence name used for registry lookup, without the leading backslash.
    pub name: String,
    /// How the reader interprets this name at the recorded binding or invocation.
    pub meaning: RuleMeaning,
    /// Where that interpretation came from.
    pub origin: RuleOrigin,
    /// Byte range of the declaration or use, when tied to a location in this source.
    pub span: Option<Range<usize>>,
}

/// The rule at a particular command occurrence.
#[derive(Debug, Clone)]
pub struct InvocationRule {
    pub(crate) rule: Arc<ResolvedRule>,
    /// Declaration and forwarding evidence captured at invocation time.
    pub expansion: Option<Box<Expansion>>,
    /// Byte range of the invocation in this source.
    pub span: Range<usize>,
}

/// Interpretation shared by occurrences with the same resolved meaning.
#[derive(Debug)]
pub struct ResolvedRule {
    /// Control-sequence name used for lookup, without the leading backslash.
    pub name: String,
    /// How the reader interprets the control sequence.
    pub meaning: RuleMeaning,
    /// Where that interpretation came from.
    pub origin: RuleOrigin,
}

impl std::ops::Deref for InvocationRule {
    type Target = ResolvedRule;

    fn deref(&self) -> &Self::Target {
        &self.rule
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MeaningRef<'a> {
    Environment(&'a EnvironmentAlias),
    Arguments(usize, bool, Option<&'a str>),
    Condition,
    Unknown,
}

impl<'a> From<&'a RuleMeaning> for MeaningRef<'a> {
    fn from(meaning: &'a RuleMeaning) -> Self {
        match meaning {
            RuleMeaning::Environment(alias) => Self::Environment(alias),
            RuleMeaning::Arguments(arguments) => arguments.into(),
            RuleMeaning::Condition => Self::Condition,
            RuleMeaning::Unknown => Self::Unknown,
        }
    }
}

impl<'a> From<&'a EnvironmentArguments> for MeaningRef<'a> {
    fn from(arguments: &'a EnvironmentArguments) -> Self {
        Self::Arguments(
            arguments.arguments,
            arguments.optional_arguments,
            arguments.signature.as_deref(),
        )
    }
}

impl From<MeaningRef<'_>> for RuleMeaning {
    fn from(meaning: MeaningRef<'_>) -> Self {
        match meaning {
            MeaningRef::Environment(alias) => Self::Environment(alias.clone()),
            MeaningRef::Arguments(arguments, optional_arguments, signature) => {
                Self::Arguments(EnvironmentArguments {
                    arguments,
                    optional_arguments,
                    signature: signature.map(str::to_owned),
                })
            }
            MeaningRef::Condition => Self::Condition,
            MeaningRef::Unknown => Self::Unknown,
        }
    }
}

/// A command declaration with its source span, replacement body and inferred arguments.
#[derive(Debug, Clone)]
pub struct Declaration {
    /// Defined control-sequence name without its leading backslash.
    pub name: String,
    /// Byte range covering the declaration, including its replacement group.
    pub span: Range<usize>,
    /// Replacement text inside the outer delimiters.
    pub body: Range<usize>,
    /// Argument specification inferred for calls, if the declaration grammar is understood.
    pub signature: Option<EnvironmentArguments>,
}

/// A source environment declaration and the spans of its replacement bodies.
#[derive(Debug, Clone)]
pub struct EnvironmentDeclaration {
    /// Environment name used by the opening and closing commands.
    pub name: String,
    /// Byte range of the entire environment declaration in the source.
    pub span: Range<usize>,
    /// Replacement texts in source order, excluding delimiters; empty for bodyless factories.
    pub bodies: Vec<Range<usize>>,
    /// Arguments read at the opening boundary, when their shape is known.
    pub signature: Option<EnvironmentArguments>,
    /// Whether this declaration only installs a meaning if none already exists.
    pub provide: bool,
}

/// A conditional interval and its branch ranges in original source bytes.
#[derive(Debug, Clone)]
pub struct Conditional {
    /// Byte range from the opening test through its closing conditional token.
    pub span: Range<usize>,
    /// Branch contents in source order, excluding separators and the closing token.
    pub branches: Vec<Range<usize>>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Replacement {
    BussproofsAbbreviation(&'static str),
    Boundary(EnvironmentAlias),
    SpacedEnd(EnvironmentAlias),
    LabeledEquation,
    Column(String),
    VerbatimEnvironment(crate::config::VerbatimTerminator),
    VerbatimStart,
    WrappedEnvironment(String),
    StandardTheorem,
    RestartEnvironment(String),
    RestartArgument,
    RestartVia {
        environment: String,
        opener: String,
    },
    GroupBegin,
    InlineMathShift,
    /// A single expansion produces only ordinary characters.
    LiteralText,
    LengthRegister,
    ConstructedWrapper {
        body: String,
        default: Option<String>,
    },
    NamedWrapper(NamedWrapper),
    EnvironmentTemplate(Box<syntax::EnvironmentTemplate>),
    CommandFactory(&'static str),
    Forward(String),
    /// Literal boundaries balance, provided the supplied arguments do too.
    NeutralWrapper,
    FlatWrapper,
    UnboundCopy,
    DeclaredCondition,
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
struct Binding {
    site: BindingSite,
    replacement: Replacement,
    candidate: bool,
    signature: Option<EnvironmentArguments>,
    condition: Option<String>,
    literal_arguments: bool,
    literal_slots: u16,
    stored_slots: u16,
    math_signature: Option<(&'static str, &'static str)>,
    global: bool,
}

#[derive(Clone, Default)]
struct BindingScope {
    start: usize,
    environment: Option<String>,
    previous: HashMap<String, Option<Binding>>,
}

impl BindingScope {
    fn environment(name: &str, start: usize) -> Self {
        Self {
            start,
            environment: Some(name.into()),
            ..Self::default()
        }
    }
}

#[derive(Clone)]
struct BranchWrite {
    signature: Option<EnvironmentArguments>,
    stored_slots: u16,
    literal: bool,
    candidate: bool,
    site: usize,
}

type ConditionalProofs = HashMap<usize, HashMap<String, Vec<BranchWrite>>>;

fn record_branch_write(
    proofs: &mut ConditionalProofs,
    at: usize,
    branch: usize,
    name: &str,
    write: impl FnOnce() -> BranchWrite,
) {
    let names = proofs.entry(at).or_default();
    let variants = if branch == 0 {
        names
            .entry(name.to_owned())
            .or_insert_with(|| Vec::with_capacity(1))
    } else if let Some(variants) = names.get_mut(name)
        && variants.len() >= branch
    {
        variants
    } else {
        return;
    };
    variants.truncate(branch);
    if branch == 1 {
        variants.reserve_exact(1);
    }
    variants.push(write());
}

fn join_conditional_data(
    source: &str,
    at: usize,
    branches: &[Range<usize>],
    proofs: &mut ConditionalProofs,
    bindings: &mut HashMap<String, Binding>,
    track_sites: bool,
) {
    let Some(names) = proofs.remove(&at) else {
        return;
    };
    if !branches.last().is_some_and(|range| {
        syntax::command_at(source, range.end).is_some_and(|(name, _)| name == "else")
    }) {
        return;
    }
    for (name, variants) in names {
        if variants.len() != branches.len() + 1 {
            continue;
        }
        if track_sites
            && let Some(binding) = bindings.get_mut(&name)
            && matches!(binding.site, BindingSite::Uncertain)
        {
            binding.site = BindingSite::Branches(variants.iter().map(|write| write.site).collect());
        }
        let Some(signature) = variants.first().and_then(|write| write.signature.as_ref()) else {
            continue;
        };
        if variants
            .iter()
            .any(|write| write.candidate || write.signature.as_ref() != Some(signature))
        {
            continue;
        }
        if let Some(binding) = bindings.get_mut(&name) {
            binding.signature = Some(signature.clone());
            binding.literal_arguments = variants.iter().all(|write| write.literal);
            binding.literal_slots = variants
                .iter()
                .fold(u16::MAX, |mask, write| mask & write.stored_slots);
            binding.stored_slots = binding.literal_slots;
        }
    }
}

#[derive(Default)]
struct SourceImportEvent<'a> {
    line_readers: BTreeMap<&'a str, bool>,
    aliases: BTreeMap<&'a str, &'a Option<EnvironmentAlias>>,
    arguments: BTreeMap<&'a str, &'a Option<EnvironmentArguments>>,
    commands: BTreeMap<&'a str, &'a crate::config::ImportedCommand>,
}

impl SourceImportEvent<'_> {
    fn apply(
        &self,
        config: &Config,
        bindings: &mut HashMap<String, Binding>,
        scopes: &mut [BindingScope],
    ) {
        for (&name, &alias) in &self.aliases {
            if !config.syntax.environment_aliases.contains_key(name) {
                let command = self.commands.get(name);
                let replacement = match alias {
                    Some(alias) => Replacement::Boundary(alias.clone()),
                    None if self.line_readers.get(name) == Some(&true) => {
                        Replacement::VerbatimStart
                    }
                    None if command.is_some_and(|c| c.composable_environment_wrapper) => {
                        Replacement::NeutralWrapper
                    }
                    None if command.is_some_and(|c| c.neutral_environment_wrapper) => {
                        Replacement::FlatWrapper
                    }
                    None => Replacement::Unknown,
                };
                assign(
                    bindings,
                    scopes,
                    name,
                    Binding {
                        site: BindingSite::Import,
                        replacement,
                        candidate: true,
                        signature: command.and_then(|command| command.arguments.clone()),
                        condition: None,
                        literal_arguments: command.is_some_and(|command| command.literal_arguments),
                        stored_slots: 0,
                        literal_slots: command.map_or(0, |command| command.literal_slots),
                        math_signature: None,
                        global: false,
                    },
                    command.is_some_and(|command| command.global),
                );
            }
        }
        for (&name, &signature) in &self.arguments {
            assign(
                bindings,
                scopes,
                &format!("environment:{name}"),
                Binding {
                    site: BindingSite::Import,
                    replacement: Replacement::Unknown,
                    candidate: false,
                    signature: signature.clone(),
                    condition: None,
                    literal_arguments: false,
                    literal_slots: 0,
                    stored_slots: 0,
                    math_signature: None,
                    global: false,
                },
                false,
            );
        }
        for (&name, &command) in &self.commands {
            if !config.syntax.commands.contains_key(name) && !self.aliases.contains_key(name) {
                assign(
                    bindings,
                    scopes,
                    name,
                    Binding {
                        site: BindingSite::Import,
                        replacement: if self.line_readers.get(name) == Some(&true) {
                            Replacement::VerbatimStart
                        } else if command.composable_environment_wrapper {
                            Replacement::NeutralWrapper
                        } else if command.neutral_environment_wrapper {
                            Replacement::FlatWrapper
                        } else {
                            Replacement::Unknown
                        },
                        candidate: command.neutral_environment_wrapper,
                        signature: command.arguments.clone(),
                        condition: None,
                        literal_arguments: command.literal_arguments,
                        stored_slots: 0,
                        literal_slots: command.literal_slots,
                        math_signature: None,
                        global: false,
                    },
                    command.global,
                );
            }
        }
    }
}

/// Owned, immutable text with a complete lexical partition and semantic index.
#[derive(Debug, Clone)]
pub struct SourceModel {
    source: SourceDocument,
    tree: std::cell::OnceCell<std::rc::Rc<LatexTree>>,
    tokens: LexicalIndex,
    reader_windows: Vec<syntax::ReaderWindow>,
    diagnostics: Vec<Diagnostic>,
    /// Trailing diagnostics reported by the protection scan.
    protection_diagnostics: usize,
    pub(crate) mismatch: Option<Range<usize>>,
    semantic: SemanticIndex,
    pub(crate) structure: Option<(Vec<syntax::LayoutToken>, Vec<syntax::SharedBlock>)>,
}

/// Protected ranges, warnings and reader windows from the protection scan.
type Protection = (
    Vec<Range<usize>>,
    Vec<Diagnostic>,
    Vec<syntax::ReaderWindow>,
    Option<SourceDocument>,
);

pub(crate) struct DocumentProbe<'a> {
    document: SourceDocument,
    compiled: &'a CompiledConfig,
    protection: Protection,
}

impl<'a> DocumentProbe<'a> {
    pub(crate) fn new(
        source: &str,
        compiled: &'a CompiledConfig,
    ) -> Result<Self, crate::FormatError> {
        let config = &compiled.config;
        debug_assert!(!SourceModel::has_anchored_loader_events(config));
        let document = SourceDocument::new(source).with_reader(config);
        let _scan = syntax::DeclarationScan::new(&document);
        let protection = SourceModel::read_document_protection(
            syntax::TranslationPass::capture(&document),
            document.as_str(),
            config,
            Some(compiled.compiled_syntax()),
            true,
            None,
        )?;
        Ok(Self {
            document,
            compiled,
            protection,
        })
    }

    pub(crate) fn ranges(&self) -> &[Range<usize>] {
        &self.protection.0
    }

    pub(crate) fn analyze(self) -> SourceModel {
        let config = &self.compiled.config;
        let _scan = syntax::DeclarationScan::new(&self.document);
        let model = SourceModel::scan_with_protection(
            self.document.clone(),
            config,
            ScanBase::Shared(None),
            IndexPurpose::Formatting,
            |_, _| Ok(self.protection),
        );
        SourceModel::finish_active(
            self.document,
            config,
            Some(self.compiled),
            IndexPurpose::Formatting,
            model,
        )
    }
}

enum ScanBase<'a> {
    Shared(Option<&'a SourceModel>),
    Session(
        &'a mut std::rc::Rc<crate::source_analysis::AnalysisMemo>,
        Option<&'a crate::source_document::SourceChange>,
    ),
}

impl ScanBase<'_> {
    fn model(&self) -> Option<&SourceModel> {
        match self {
            Self::Shared(model) => *model,
            Self::Session(memo, _) => memo.existing_model(),
        }
    }

    fn partition(self, source: &str, ranges: &[Range<usize>]) -> LexicalIndex {
        let previous = match self {
            Self::Shared(model) => model,
            Self::Session(memo, change) => {
                if let Some(model) = std::rc::Rc::get_mut(memo)
                    .and_then(crate::source_analysis::AnalysisMemo::take_model)
                {
                    let mut tokens = model.tokens;
                    tokens.advance(model.source.as_str(), source, ranges.to_vec(), change);
                    return tokens;
                }
                memo.existing_model()
            }
        };
        previous.map_or_else(
            || LexicalIndex::new(source, ranges),
            |model| model.tokens.relex(model.source(), source, ranges),
        )
    }
}

pub(crate) struct SegmentScopes {
    pub(crate) constructed: PositionMap<(String, usize)>,
    pub(crate) boundaries: PositionMap<EnvironmentAlias>,
    pub(crate) explicit_wrapper_ends: PositionMap<usize>,
    pub(crate) inline_math_shifts: PositionMap<()>,
    pub(crate) opaque: Vec<Range<usize>>,
}

#[derive(Clone, Copy)]
pub(crate) struct ScopeView<'a> {
    pub(crate) constructed: &'a PositionMap<(String, usize)>,
    pub(crate) boundaries: &'a PositionMap<EnvironmentAlias>,
    pub(crate) explicit_wrapper_ends: &'a PositionMap<usize>,
    pub(crate) inline_math_shifts: &'a PositionMap<()>,
    pub(crate) opaque: &'a [Range<usize>],
}

impl SegmentScopes {
    pub(crate) fn view(&self) -> ScopeView<'_> {
        ScopeView {
            constructed: &self.constructed,
            boundaries: &self.boundaries,
            explicit_wrapper_ends: &self.explicit_wrapper_ends,
            inline_math_shifts: &self.inline_math_shifts,
            opaque: &self.opaque,
        }
    }
}

#[derive(Clone, Copy)]
struct ExportFacts<'a> {
    transparent: &'a HashSet<usize>,
    constructed: Option<&'a HashMap<usize, (String, usize)>>,
}

impl ExportFacts<'_> {
    fn command(&self, at: usize) -> Option<&(String, usize)> {
        self.constructed?.get(&at)
    }
}

#[derive(Clone, Copy)]
enum IndexPurpose<'a> {
    Document,
    Formatting,
    TranslationPrefix(usize),
    SegmentScopes,
    Definitions {
        sites: Option<&'a [u32]>,
    },
    Exports,
    IndexedExports {
        readers: &'a [usize],
        facts: ExportFacts<'a>,
        closing_group: &'a dyn Fn(usize) -> Option<usize>,
    },
}

mod export_checkpoint;
mod export_reuse;
use export_checkpoint::{ExportJournal, ExportProgress, PrefixProof};
mod export_effects;
use export_effects::Lookup;
mod project_exports;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) use project_exports::ExportDecision;
pub(crate) use project_exports::ProjectEvents;
pub use project_exports::ProjectExportIndex;
pub(crate) use project_exports::ProjectReadIndex;

type ExportCondition = (usize, Vec<Range<usize>>, usize);

struct ExportCheckpoint {
    proof: PrefixProof,
    end: usize,
    execution: ExportExecution,
    semantic_settings: Arc<ReaderSettings>,
}

enum ReaderJournal<'a> {
    Disabled,
    Exports(ExportJournal<'a>),
    Definitions(&'a mut Option<DefinitionCheckpoint>),
}

pub(crate) struct DefinitionCheckpoint {
    pub(crate) end: usize,
    ranges: Box<[Range<usize>]>,
    execution: Box<ExportExecution>,
}

impl DefinitionCheckpoint {
    pub(crate) fn estimated_bytes(&self) -> usize {
        self.execution
            .estimated_bytes()
            .saturating_add(std::mem::size_of_val(self.ranges.as_ref()))
    }

    fn accepts(&self, ranges: &[Range<usize>], tokens: &[SourceToken]) -> bool {
        let count = ranges.partition_point(|range| range.start < self.end);
        let index = tokens.partition_point(|token| token.span.end < self.end);
        self.ranges.as_ref() == &ranges[..count]
            && tokens
                .get(index)
                .is_some_and(|token| token.span.end == self.end)
    }
}

#[derive(Clone)]
struct ExportExecution {
    bindings: HashMap<String, Binding>,
    scopes: Vec<BindingScope>,
    conditions: Vec<ExportCondition>,
    conditional_proofs: ConditionalProofs,
    unconditional_document: bool,
    context: crate::packages::context::ContextIndex,
    document_class: Option<String>,
}

#[derive(Default)]
struct ExportReaderPositions {
    readers: Vec<usize>,
    transparent: Vec<usize>,
    groups: PrefixGroupPairs,
    passive: export_checkpoint::PassiveBlocks,
}

fn literal_group_end(tokens: TokenView<'_>, open: usize, limit: usize) -> Option<usize> {
    let mut depth = 1;
    let end = limit.min(tokens.len()).min(open + 17);
    for index in open + 1..end {
        let token = tokens.at(index);
        match token.kind {
            SourceTokenKind::OpenGroup => depth += 1,
            SourceTokenKind::CloseGroup => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            SourceTokenKind::Control | SourceTokenKind::Opaque => return None,
            _ => (),
        }
    }
    None
}

fn opaque_verbatim_declarations(
    source: &str,
    token: &SourceToken,
) -> Option<Vec<crate::packages::environments::VerbatimDeclaration>> {
    if token.kind != SourceTokenKind::Opaque {
        return None;
    }
    let mut cursor = token.span.start;
    let mut declarations = Vec::new();
    while cursor < token.span.end {
        let (command, end) = syntax::command_at(source, cursor)?;
        let declaration =
            crate::packages::environments::verbatim_declaration(source, command, end)?;
        if declaration.end > token.span.end {
            return None;
        }
        cursor = declaration.end;
        declarations.push(declaration);
    }
    Some(declarations)
}

impl ExportReaderPositions {
    fn last_reader(&self, source: &str, tokens: TokenView<'_>) -> usize {
        self.readers
            .iter()
            .rev()
            .copied()
            .find(|&index| export_reader(source, &tokens.at(index), false))
            .map_or(0, |last| last + 1)
    }

    fn update(&mut self, source: &str, tokens: TokenView<'_>, keep: usize) {
        self.truncate(keep);
        tokens.reader_candidates(keep, |index, token| self.observe(source, index, token));
    }

    fn observe(&mut self, source: &str, index: usize, token: &SourceToken) {
        if opaque_verbatim_declarations(source, token).is_some() {
            self.readers.push(index);
            return;
        }
        let Some((name, _)) = token.control(source) else {
            return;
        };
        let name = name.trim_end_matches('*');
        if syntax::project_export_reader(name)
            || name.starts_with("csname")
            || crate::expl3_semantics::definition_variant(name).is_some()
        {
            self.readers.push(index);
        }
        if matches!(
            name,
            "uppercase" | "lowercase" | "expanded" | "precattl_exec:n"
        ) {
            self.transparent.push(index);
        }
    }

    fn truncate(&mut self, keep: usize) {
        self.passive.truncate(keep);
        self.groups.retain_prefix(keep);
        self.readers
            .truncate(self.readers.partition_point(|&index| index < keep));
        self.transparent
            .truncate(self.transparent.partition_point(|&index| index < keep));
    }

    fn analyze(
        &mut self,
        source: &str,
        config: &Config,
        tokens: TokenView<'_>,
        loaders: Option<&LoaderPositions>,
        facts: ExportFacts<'_>,
        checkpoint: Option<ExportJournal<'_>>,
    ) -> (SemanticIndex, ExportProgress) {
        let mut semantic = SemanticIndex::for_source(config, loaders);
        let groups = std::cell::RefCell::new(&mut self.groups);
        let end = SemanticReader {
            source,
            tokens,
            semantic: &mut semantic,
            diagnostics: &mut Vec::new(),
        }
        .index_from(
            config,
            loaders,
            IndexPurpose::IndexedExports {
                readers: &self.readers,
                facts,
                closing_group: &|open| groups.borrow_mut().closing_group(tokens, open),
            },
            checkpoint.map_or(ReaderJournal::Disabled, ReaderJournal::Exports),
            &mut self.passive,
        );
        (semantic, end)
    }
}

#[doc(hidden)]
pub type ProjectExports = (
    BTreeMap<String, Option<EnvironmentAlias>>,
    BTreeMap<String, Option<EnvironmentArguments>>,
    BTreeMap<String, bool>,
    BTreeMap<String, crate::config::ImportedCommand>,
    BTreeMap<String, Option<crate::config::VerbatimTerminator>>,
    BTreeMap<String, Option<String>>,
);

/// Alias snapshots with validated reuse of unchanged source prefixes.
#[doc(hidden)]
#[derive(Default)]
pub struct ProjectAliasIndex {
    revision: Option<SourceRevision>,
    lexical: AppendProtectedTokens,
    state: Box<project_exports::ExportState>,
    constructed: bool,
    last_lexed_bytes: usize,
    total_lexed_bytes: usize,
}

impl ProjectAliasIndex {
    /// Ranges must be the original-byte protection for this complete prefix.
    pub fn aliases(
        &mut self,
        source: &str,
        config: &Config,
        ranges: &[Range<usize>],
    ) -> BTreeMap<String, EnvironmentAlias> {
        if !crate::source::dependencies::valid_protection(source, ranges) {
            self.last_lexed_bytes = 0;
            return match syntax::declaration_export_protection(source, config, None) {
                Ok(computed) => SourceModel::aliases_with_ranges(source, config, &computed),
                Err(error) => {
                    SourceModel::failed_document(SourceDocument::new(source), config, &error)
                        .semantic
                        .exported
                }
            };
        }
        let prior_end = self.revision.map_or(0, |previous| previous.end);
        let previous_len =
            if SourceRevision::advance(&mut self.revision, source) == SourceUpdate::Replaced {
                self.reset_input();
                0
            } else {
                prior_end
            };
        self.project_aliases(source, config, ranges, previous_len)
    }

    fn reset_input(&mut self) {
        self.lexical = AppendProtectedTokens::default();
        self.state.invalidate_projection();
        self.constructed = false;
    }

    /// Bytes submitted to the protected partition lexer and any raw loader scan
    /// by the last call. Excludes protection computation and semantic analysis.
    #[must_use]
    pub const fn last_lexed_bytes(&self) -> usize {
        self.last_lexed_bytes
    }

    /// Cumulative last-call byte counts, saturating at `usize::MAX`.
    #[must_use]
    pub const fn total_lexed_bytes(&self) -> usize {
        self.total_lexed_bytes
    }
}

impl SourceModel {
    /// Builds a source model with default settings; inspect [`Self::diagnostics`] for errors.
    #[must_use]
    pub fn parse(source: &str) -> Self {
        let config = Config::default();
        Self::from_config(source, &config)
    }

    /// Builds a model using the configuration and its precompiled syntax matchers.
    #[must_use]
    pub fn analyze(source: &str, config: &CompiledConfig) -> Self {
        Self::build(
            SourceDocument::new(source),
            &config.config,
            Some(config),
            IndexPurpose::Document,
        )
    }

    pub(crate) fn for_formatting(document: SourceDocument, config: &CompiledConfig) -> Self {
        Self::build(
            document,
            &config.config,
            Some(config),
            IndexPurpose::Formatting,
        )
    }

    /// Builds a model for UTF-8 source with the supplied settings.
    #[must_use]
    pub fn from_config(source: &str, config: &Config) -> Self {
        Self::build(
            SourceDocument::new(source),
            config,
            None,
            IndexPurpose::Document,
        )
    }

    /// Source metadata for the project loader without formatting validation.
    #[doc(hidden)]
    #[must_use]
    pub fn from_declaration_source(source: &str, config: &Config) -> Self {
        let document = SourceDocument::new(source);
        let _scan = syntax::DeclarationScan::new(&document);
        match Self::scan_document(
            document.clone(),
            config,
            None,
            ScanBase::Shared(None),
            false,
            IndexPurpose::Document,
        ) {
            Ok(model) => model,
            Err(error) => Self::failed_document(document, config, &error),
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn project_exports(source: &str, config: &Config) -> ProjectExports {
        let document = SourceDocument::new(source);
        let model = Self::scan_document(
            document.clone(),
            config,
            None,
            ScanBase::Shared(None),
            false,
            IndexPurpose::Exports,
        )
        .unwrap_or_else(|error| Self::failed_document(document, config, &error));
        model.semantic.into_exports()
    }

    fn failed_document(
        document: SourceDocument,
        config: &Config,
        error: &crate::FormatError,
    ) -> Self {
        Self::failed_with_purpose(document, config, error, IndexPurpose::Document)
    }

    fn failed_with_purpose(
        document: SourceDocument,
        config: &Config,
        error: &crate::FormatError,
        purpose: IndexPurpose<'_>,
    ) -> Self {
        let range = 0..document.len();
        let mut model = Self::index_ranges(document, config, std::slice::from_ref(&range), purpose);
        model.record_error(error);
        model
    }

    fn scan_document(
        document: SourceDocument,
        config: &Config,
        compiled: Option<&syntax::CompiledSyntax>,
        previous: ScanBase<'_>,
        collect_readers: bool,
        purpose: IndexPurpose<'_>,
    ) -> Result<Self, crate::FormatError> {
        let document = document.with_reader(config);
        let translation = syntax::TranslationPass::capture(&document);
        Self::scan_with_protection(document, config, previous, purpose, |source, raw| {
            Self::read_document_protection(
                translation,
                source,
                config,
                compiled,
                collect_readers,
                raw,
            )
        })
    }

    fn read_document_protection(
        mut translation: syntax::TranslationPass,
        source: &str,
        config: &Config,
        compiled: Option<&syntax::CompiledSyntax>,
        collect_readers: bool,
        raw: Option<syntax::RawReaderFacts<'_, '_>>,
    ) -> Result<Protection, crate::FormatError> {
        let mut windows = Vec::new();
        let (ranges, diagnostics) = syntax::protection_snapshot_with_reader(
            source,
            config,
            compiled,
            collect_readers.then_some(&mut windows),
            raw,
            Some(&mut translation),
        )?;
        Ok((ranges, diagnostics, windows, Some(translation.finish())))
    }

    /// Build the lexical and semantic layers on a protection scan supplied
    /// by the caller, which may read raw tokens and loader positions.
    fn scan_with_protection(
        document: SourceDocument,
        config: &Config,
        previous: ScanBase<'_>,
        purpose: IndexPurpose<'_>,
        protect: impl FnOnce(
            &str,
            Option<syntax::RawReaderFacts<'_, '_>>,
        ) -> Result<Protection, crate::FormatError>,
    ) -> Result<Self, crate::FormatError> {
        let source = document.as_str();
        let mut raw = Self::has_anchored_loader_events(config).then(|| {
            let tokens = previous
                .model()
                .map(|model| model.tokens.relex(model.source(), source, &[]));
            std::cell::RefCell::new(RawTokenStream::new(source, tokens))
        });
        let loaders = raw
            .as_mut()
            .map(|tokens| Self::loader_positions_from_tokens(source, tokens.get_mut().complete()));
        let facts = raw.as_ref().map(|tokens| syntax::RawReaderFacts {
            tokens,
            loaders: loaders.as_ref(),
        });
        let (ranges, diagnostics, windows, projection) = protect(source, facts)?;
        let tokens = raw.map_or_else(
            || previous.partition(source, &ranges),
            |tokens| {
                tokens
                    .into_inner()
                    .finish()
                    .with_protection(source, &ranges)
            },
        );
        let document = projection.unwrap_or_else(|| document.with_engine(config.project.engine));
        let mut model =
            Self::with_lexical_index(document, config, ranges, tokens, loaders.as_ref(), purpose);
        model.reader_windows = windows;
        model.protection_diagnostics = diagnostics.len();
        model.diagnostics.extend(diagnostics);
        Ok(model)
    }

    fn build(
        document: SourceDocument,
        config: &Config,
        compiled: Option<&CompiledConfig>,
        purpose: IndexPurpose<'_>,
    ) -> Self {
        let mut model = Self::build_active(document, config, compiled, purpose);
        let source = model.source();
        // Preserve the full index of package code following a document driver.
        // Recover a verified root only when strict structure analysis failed.
        if matches!(purpose, IndexPurpose::Document)
            && model.structure.is_none()
            && let Some(end) = crate::layout::inactive_tail(source, config, compiled)
        {
            model.structure = Self::build_active(
                SourceDocument::new(&source[..end]),
                config,
                compiled,
                purpose,
            )
            .structure;
        }
        model
    }

    fn build_active(
        document: SourceDocument,
        config: &Config,
        compiled: Option<&CompiledConfig>,
        purpose: IndexPurpose<'_>,
    ) -> Self {
        let _scan = syntax::DeclarationScan::new(&document);
        let model = Self::scan_document(
            document.clone(),
            config,
            compiled.map(CompiledConfig::compiled_syntax),
            ScanBase::Shared(None),
            true,
            purpose,
        );
        Self::finish_active(document, config, compiled, purpose, model)
    }

    fn finish_active(
        document: SourceDocument,
        config: &Config,
        compiled: Option<&CompiledConfig>,
        purpose: IndexPurpose<'_>,
        model: Result<Self, crate::FormatError>,
    ) -> Self {
        let source = document.as_str();
        match model {
            Ok(mut model) => {
                let owned = compiled
                    .is_none()
                    .then(|| CompiledConfig::new(config.clone()).ok())
                    .flatten();
                if let Some(compiled) = compiled.or(owned.as_ref()) {
                    let structure = {
                        let ranges = model.protected_ranges();
                        let analysis = crate::source_analysis::SourceAnalysis::for_model(
                            source, config, ranges, &model,
                        );
                        syntax::shared_blocks_with_analysis(source, compiled, ranges, &analysis)
                    };
                    match structure {
                        Ok(structure) => {
                            // Use the structural groups: literal operands and
                            // groups paired across arguments are already resolved.
                            for block in &structure.1 {
                                if block.kind == syntax::BlockKind::Group && block.end.is_empty() {
                                    model.diagnostics.push(Diagnostic {
                                        severity: Severity::Error,
                                        message: "Unclosed group before an opaque region; \
                                            source retained"
                                            .into(),
                                        span: block.begin.clone(),
                                    });
                                }
                            }
                            model.structure = Some(structure);
                        }
                        Err(error) => {
                            model.record_error(&error);
                        }
                    }
                }
                model
            }
            Err(error) => Self::failed_with_purpose(document, config, &error, purpose),
        }
    }

    fn record_error(&mut self, error: &crate::FormatError) {
        if let crate::FormatError::StructuralMismatch { opener, closer, .. } = error {
            self.mismatch = Some(*opener..closer.end);
        }
        self.diagnostics
            .push(located_error(self.source.as_str(), error));
    }

    /// Tokenizes arbitrary bytes, retaining invalid UTF-8 sequences and their diagnostics.
    #[must_use]
    pub fn parse_bytes(source: &[u8]) -> ByteSourceModel {
        ByteSourceModel::parse(source)
    }

    /// Literal group ends from the common lexical partition. Consumers that
    /// need scoped lookahead build this once instead of rescanning nested bodies.
    pub(crate) fn literal_group_ends(
        tokens: impl IntoIterator<Item = SourceToken>,
    ) -> HashMap<usize, usize> {
        let mut groups = Vec::new();
        let mut ends = HashMap::new();
        for token in tokens {
            match token.kind {
                SourceTokenKind::OpenGroup => groups.push(token.span.start),
                SourceTokenKind::CloseGroup => {
                    if let Some(start) = groups.pop() {
                        ends.insert(start, token.span.end);
                    }
                }
                _ => (),
            }
        }
        ends
    }

    #[doc(hidden)]
    #[must_use]
    pub fn loader_occurrences(source: &str) -> HashMap<usize, (String, usize)> {
        Self::loaders(source)
            .map(|(span, name, occurrence)| (span.start, (name.to_owned(), occurrence)))
            .collect()
    }

    fn loaders(source: &str) -> impl Iterator<Item = (Range<usize>, &str, usize)> {
        let mut counts = HashMap::new();
        SourceTokens::new(source, &[]).filter_map(move |token| {
            let (name, _) = token.control(source)?;
            syntax::project_loader(name).then(|| {
                let occurrence = counts.entry(name).or_insert(0);
                let loader = (token.span.clone(), name, *occurrence);
                *occurrence += 1;
                loader
            })
        })
    }

    fn loader_positions_from_tokens<'a>(
        source: &str,
        tokens: impl IntoIterator<Item = &'a SourceToken>,
    ) -> LoaderPositions {
        let mut counts = HashMap::<&str, usize>::new();
        let mut positions = HashMap::new();
        for token in tokens {
            let Some((name, _)) = token.control(source) else {
                continue;
            };
            if !syntax::project_loader(name) {
                continue;
            }
            let occurrence = counts.entry(name).or_insert(0);
            positions.insert((name.to_owned(), *occurrence), token.span.clone());
            *occurrence += 1;
        }
        positions
    }

    pub(crate) fn has_anchored_loader_events(config: &Config) -> bool {
        if config
            .syntax
            .verb_reader_events
            .iter()
            .any(|event| event.loader.is_some())
        {
            return true;
        }
        if config
            .syntax
            .verbatim_environment_events
            .iter()
            .any(|event| event.loader.is_some())
        {
            return true;
        }
        config
            .syntax
            .package_load_events
            .iter()
            .any(|event| event.loader.is_some())
            || config
                .syntax
                .command_import_events
                .iter()
                .any(|event| event.loader.is_some())
            || config
                .syntax
                .environment_alias_events
                .iter()
                .any(|event| event.loader.is_some())
            || config
                .syntax
                .environment_argument_events
                .iter()
                .any(|event| event.loader.is_some())
    }

    pub(crate) fn loader_positions(
        source: &str,
        tokens: Option<&[SourceToken]>,
    ) -> LoaderPositions {
        tokens.map_or_else(
            || {
                Self::loaders(source)
                    .map(|(span, name, occurrence)| ((name.to_owned(), occurrence), span))
                    .collect()
            },
            |tokens| Self::loader_positions_from_tokens(source, tokens),
        )
    }

    fn import_events<'a>(
        source: &str,
        config: &'a Config,
        loader_positions: Option<&LoaderPositions>,
    ) -> Vec<(usize, SourceImportEvent<'a>)> {
        if config.syntax.environment_alias_events.is_empty()
            && config.syntax.environment_argument_events.is_empty()
            && config.syntax.command_import_events.is_empty()
            && config.syntax.verbatim_environment_events.is_empty()
        {
            return Vec::new();
        }
        let offset = |at: usize, loader: &Option<(String, usize)>| -> Option<usize> {
            let Some(loader) = loader else {
                return Some(at.min(source.len()));
            };
            if loader.0 == "InputIfFileExists" {
                return Self::import_offset(source, at, Some(loader), loader_positions);
            }
            let loader = loader_positions?.get(loader)?;
            let end = loader.end;
            let mut start = skip(source, end);
            if source.as_bytes().get(start) == Some(&b'[') {
                start = syntax::balanced_end(source, start, b'[', b']')
                    .map_or(source.len(), |end| skip(source, end));
            }
            Some(if source.as_bytes().get(start) == Some(&b'{') {
                syntax::balanced_end(source, start, b'{', b'}').unwrap_or(source.len())
            } else {
                source[start..]
                    .find(|c: char| c.is_whitespace() || "%{}".contains(c))
                    .map_or(source.len(), |n| start + n)
            })
        };
        let mut groups = BTreeMap::<usize, SourceImportEvent<'_>>::new();
        for event in &config.syntax.verbatim_environment_events {
            if let Some(at) = offset(event.at, &event.loader) {
                for (key, reader) in &event.environments {
                    if let Some(name) = key.strip_prefix('\\') {
                        groups
                            .entry(at)
                            .or_default()
                            .line_readers
                            .insert(name, reader.is_some());
                    }
                }
            }
        }
        for event in &config.syntax.environment_alias_events {
            if let Some(at) = offset(event.at, &event.loader) {
                groups.entry(at).or_default().aliases.extend(
                    event
                        .aliases
                        .iter()
                        .map(|(name, alias)| (name.as_str(), alias)),
                );
            }
        }
        for event in &config.syntax.environment_argument_events {
            if let Some(at) = offset(event.at, &event.loader) {
                groups.entry(at).or_default().arguments.extend(
                    event
                        .arguments
                        .iter()
                        .map(|(name, args)| (name.as_str(), args)),
                );
            }
        }
        for event in &config.syntax.command_import_events {
            if let Some(at) = offset(event.at, &event.loader) {
                groups.entry(at).or_default().commands.extend(
                    event
                        .commands
                        .iter()
                        .map(|(name, command)| (name.as_str(), command)),
                );
            }
        }
        groups.into_iter().collect()
    }

    pub(crate) fn command_imports<'a>(
        source: &'a str,
        config: &'a Config,
        loader_positions: Option<&'a LoaderPositions>,
    ) -> impl Iterator<Item = (usize, &'a crate::config::CommandImportEvent)> {
        config
            .syntax
            .command_import_events
            .iter()
            .filter_map(move |event| {
                let at =
                    Self::import_offset(source, event.at, event.loader.as_ref(), loader_positions)?;
                Some((at, event))
            })
    }

    pub(crate) fn import_offset(
        source: &str,
        at: usize,
        loader: Option<&(String, usize)>,
        positions: Option<&LoaderPositions>,
    ) -> Option<usize> {
        let Some(loader) = loader else {
            return Some(at);
        };
        let end = positions?.get(loader)?.end;
        if loader.0 == "InputIfFileExists" {
            return syntax::arguments::braced_reader_end(source, end, "mmm");
        }
        let mut cursor = skip(source, end);
        if source.as_bytes().get(cursor) == Some(&b'[') {
            cursor = skip(source, syntax::balanced_end(source, cursor, b'[', b']')?);
        }
        if source.as_bytes().get(cursor) == Some(&b'{') {
            syntax::balanced_end(source, cursor, b'{', b'}')
        } else {
            Some(
                source[cursor..]
                    .find(|c: char| c.is_whitespace() || "%{}".contains(c))
                    .map_or(source.len(), |n| cursor + n),
            )
        }
    }

    pub(crate) fn with_ranges(source: &str, config: &Config, ranges: &[Range<usize>]) -> Self {
        Self::with_document(SourceDocument::new(source), config, ranges)
    }

    pub(crate) fn with_document(
        source: SourceDocument,
        config: &Config,
        ranges: &[Range<usize>],
    ) -> Self {
        Self::index_ranges(source, config, ranges, IndexPurpose::Formatting)
    }

    pub(crate) fn translated_layout_prefix(
        document: &SourceDocument,
        config: &Config,
        ranges: &[Range<usize>],
        limit: usize,
    ) -> Self {
        let source = SourceDocument::from_shared(Arc::clone(document.analysis_buffer()));
        Self::index_ranges(
            source,
            config,
            ranges,
            IndexPurpose::TranslationPrefix(limit),
        )
    }

    pub(crate) fn layout_semantics(&self) -> ScopeView<'_> {
        ScopeView {
            constructed: &self.semantic.constructed,
            boundaries: &self.semantic.boundaries,
            explicit_wrapper_ends: &self.semantic.explicit_wrapper_ends,
            inline_math_shifts: &self.semantic.inline_math_shifts,
            opaque: &self.semantic.opaque,
        }
    }

    pub(crate) fn segment_semantics(
        source: &str,
        config: &Config,
        ranges: &[Range<usize>],
        tokens: &[SourceToken],
    ) -> SemanticIndex {
        Self::borrowed_semantics(
            source,
            config,
            ranges,
            tokens,
            IndexPurpose::SegmentScopes,
            None,
            ReaderJournal::Disabled,
        )
        .0
    }

    pub(crate) fn segment_scopes_from_tokens(
        source: &str,
        config: &Config,
        ranges: &[Range<usize>],
        tokens: &[SourceToken],
    ) -> SegmentScopes {
        let semantic = Self::segment_semantics(source, config, ranges, tokens);
        SegmentScopes {
            constructed: semantic.constructed,
            boundaries: semantic.boundaries,
            explicit_wrapper_ends: semantic.explicit_wrapper_ends,
            inline_math_shifts: semantic.inline_math_shifts,
            opaque: semantic.opaque,
        }
    }

    pub(crate) fn definition_facts(
        source: &str,
        config: &Config,
        ranges: &[Range<usize>],
        tokens: crate::lexical_index::DefinitionTokens<'_>,
        reader: Option<syntax::ProjectReader<'_, '_>>,
        checkpoint: &mut Option<DefinitionCheckpoint>,
    ) -> (SemanticIndex, usize) {
        let resumable = reader
            .is_some_and(|input| !input.signals.constructed && !input.signals.translation)
            && !config.syntax.has_character_imports()
            && !Self::has_anchored_loader_events(config)
            && config.syntax.inferred_environment_aliases.is_empty()
            && config.syntax.command_import_events.is_empty()
            && config.syntax.environment_argument_events.is_empty()
            && config.syntax.environment_alias_events.is_empty()
            && config.syntax.package_load_events.is_empty();
        if !resumable
            || checkpoint
                .as_ref()
                .is_some_and(|saved| !saved.accepts(ranges, tokens.tokens))
        {
            *checkpoint = None;
        }
        let start = checkpoint.as_ref().map_or(0, |saved| saved.end);
        let (semantic, progress) = Self::borrowed_semantics(
            source,
            config,
            ranges,
            tokens.tokens,
            IndexPurpose::Definitions {
                sites: tokens.sites,
            },
            reader,
            if resumable {
                ReaderJournal::Definitions(checkpoint)
            } else {
                ReaderJournal::Disabled
            },
        );
        if let Some(reader) = reader {
            reader.measure(|work| {
                work.definition_resume += start;
                work.definition_steps += progress.steps;
            });
        }
        if let Some(execution) = progress.execution {
            let end = progress.end;
            let count = ranges.partition_point(|range| range.start < end);
            let prefix = &ranges[..count];
            if prefix.last().is_none_or(|range| range.end <= end)
                && execution.bindings.capacity() <= 4096
                && execution.scopes.len() <= 64
                && count <= 8192
            {
                *checkpoint = Some(DefinitionCheckpoint {
                    end,
                    ranges: prefix.into(),
                    execution,
                });
            }
        }
        (semantic, start)
    }

    fn borrowed_semantics(
        source: &str,
        config: &Config,
        ranges: &[Range<usize>],
        tokens: &[SourceToken],
        purpose: IndexPurpose<'_>,
        reader: Option<syntax::ProjectReader<'_, '_>>,
        journal: ReaderJournal<'_>,
    ) -> (SemanticIndex, ExportProgress) {
        let existing = reader.and_then(|input| input.raw.loaders);
        let owned = (existing.is_none() && Self::has_anchored_loader_events(config))
            .then(|| Self::loader_positions(source, None));
        let loaders = existing.or(owned.as_ref());
        let mut semantic = SemanticIndex::for_source(config, loaders);
        if reader.is_none_or(|input| input.signals.constructed) {
            semantic.constructed = syntax::constant_constructed_commands(source, config, ranges);
        }
        let progress = SemanticReader {
            source,
            tokens: TokenView::Slice(tokens),
            semantic: &mut semantic,
            diagnostics: &mut Vec::new(),
        }
        .index_from(
            config,
            loaders,
            purpose,
            journal,
            &mut export_checkpoint::PassiveBlocks::default(),
        );
        (semantic, progress)
    }

    pub(crate) fn aliases_with_ranges(
        source: &str,
        config: &Config,
        ranges: &[Range<usize>],
    ) -> BTreeMap<String, EnvironmentAlias> {
        Self::index_ranges(
            SourceDocument::new(source),
            config,
            ranges,
            IndexPurpose::Exports,
        )
        .semantic
        .exported
    }

    fn index_ranges(
        source: SourceDocument,
        config: &Config,
        ranges: &[Range<usize>],
        purpose: IndexPurpose<'_>,
    ) -> Self {
        let tokens = LexicalIndex::new(source.as_str(), ranges);
        let loaders = Self::has_anchored_loader_events(config)
            .then(|| Self::loader_positions(source.as_str(), None));
        Self::with_lexical_index(
            syntax::preserve_literal_translations(source.with_reader(config), ranges),
            config,
            ranges.to_vec(),
            tokens,
            loaders.as_ref(),
            purpose,
        )
    }

    fn with_lexical_index(
        source: SourceDocument,
        config: &Config,
        ranges: Vec<Range<usize>>,
        tokens: LexicalIndex,
        loader_positions: Option<&LoaderPositions>,
        purpose: IndexPurpose<'_>,
    ) -> Self {
        let (semantic, diagnostics) = SemanticIndex::read_projected(
            &source,
            config,
            ranges,
            &tokens,
            loader_positions,
            purpose,
        );
        let mut model = Self {
            source,
            tokens,
            reader_windows: Vec::new(),
            diagnostics,
            protection_diagnostics: 0,
            mismatch: None,
            semantic,
            structure: None,
            tree: std::cell::OnceCell::new(),
        };
        model
            .semantic
            .protected
            .extend(model.semantic.opaque.iter().cloned());
        crate::ranges::merge_ranges(&mut model.semantic.protected);
        model
    }

    /// Borrows the original UTF-8 text, including protected and unparsed regions.
    #[must_use]
    pub fn source(&self) -> &str {
        self.source.as_str()
    }
    /// Borrows the input bytes unchanged.
    #[must_use]
    pub fn source_bytes(&self) -> &[u8] {
        self.source.as_bytes()
    }
    pub(crate) const fn document(&self) -> &SourceDocument {
        &self.source
    }

    pub(crate) fn reader_windows(&self) -> &[syntax::ReaderWindow] {
        &self.reader_windows
    }

    pub(crate) fn set_reader_windows(&mut self, windows: Vec<syntax::ReaderWindow>) {
        self.reader_windows = windows;
    }

    pub(crate) fn rescan_document(
        document: SourceDocument,
        config: &CompiledConfig,
        previous: Option<&Self>,
    ) -> Result<Self, crate::FormatError> {
        Self::scan_document(
            document,
            &config.config,
            Some(config.compiled_syntax()),
            ScanBase::Shared(previous),
            true,
            IndexPurpose::Formatting,
        )
    }

    pub(crate) fn rescan_snapshot(
        document: SourceDocument,
        config: &CompiledConfig,
        previous: Option<&mut std::rc::Rc<crate::source_analysis::AnalysisMemo>>,
        change: Option<&crate::source_document::SourceChange>,
    ) -> Result<Self, crate::FormatError> {
        let base = previous.map_or(ScanBase::Shared(None), |memo| {
            ScanBase::Session(memo, change)
        });
        Self::scan_document(
            document,
            &config.config,
            Some(config.compiled_syntax()),
            base,
            true,
            IndexPurpose::Formatting,
        )
    }

    /// Returns the lexical partition in source order, with half-open byte spans.
    #[must_use]
    pub fn tokens(&self) -> &[SourceToken] {
        self.tokens.as_slice()
    }

    /// TeX character-translated tokens before syntax-specific protection.
    pub fn analysis_tokens(&self) -> impl Iterator<Item = MappedToken> + '_ {
        SourceTokens::mapped(&self.source, &[])
    }

    /// Rescan through whitespace edits that leave the protection scan in
    /// place. Its ranges, warnings and reader windows move with the edits;
    /// the lexical and semantic layers are rebuilt from them as in a rescan.
    /// Returns `None` when a moved boundary has no single image.
    pub(crate) fn project_whitespace(
        &self,
        document: SourceDocument,
        config: &CompiledConfig,
        edits: &crate::source_document::WhitespaceEdits,
    ) -> Option<Self> {
        let moved = |mut range: Range<usize>| {
            edits.project(&mut range);
            range
        };
        let ranges: Vec<_> = self
            .lexical_protection()
            .iter()
            .cloned()
            .map(moved)
            .collect();
        let first = self.diagnostics.len() - self.protection_diagnostics;
        let diagnostics: Vec<_> = self.diagnostics[first..]
            .iter()
            .cloned()
            .map(|mut diagnostic| {
                diagnostic.span = moved(diagnostic.span);
                diagnostic
            })
            .collect();
        let windows = self
            .reader_windows
            .iter()
            .cloned()
            .map(|mut window| {
                if window.drawing {
                    edits.project_drawing_window(&mut window.span);
                } else {
                    edits.project(&mut window.span);
                }
                window
            })
            .collect();
        if edits.ambiguous() {
            return None;
        }
        let document =
            self.source
                .project_whitespace(document, edits, self.lexical_protection())?;
        if edits.runs.len() > 1 && !Self::has_anchored_loader_events(&config.config) {
            let tokens =
                self.tokens
                    .relex_whitespace(self.source(), document.as_str(), &ranges, edits);
            let mut model = Self::with_lexical_index(
                document,
                &config.config,
                ranges,
                tokens,
                None,
                IndexPurpose::Formatting,
            );
            model.reader_windows = windows;
            model.protection_diagnostics = diagnostics.len();
            model.diagnostics.extend(diagnostics);
            return Some(model);
        }
        Self::scan_with_protection(
            document,
            &config.config,
            ScanBase::Shared(Some(self)),
            IndexPurpose::Formatting,
            |_, _| Ok((ranges, diagnostics, windows, None)),
        )
        .ok()
    }

    pub(crate) fn project_text(
        &self,
        document: SourceDocument,
        change: &crate::source_document::SourceChange,
    ) -> Self {
        self.project_semantics(document, change, |_| {})
    }

    pub(crate) fn advance_text(
        &mut self,
        document: SourceDocument,
        change: &crate::source_document::SourceChange,
    ) {
        let (document, ranges) = self.projected_protection(document, change);
        self.tokens.advance(
            self.source.as_str(),
            document.as_str(),
            ranges,
            Some(change),
        );
        self.source = document;
        self.relocate_semantics(change);
    }

    /// Everything a whitespace projection carries, in comparable form.
    #[cfg(debug_assertions)]
    pub(crate) fn projection_fingerprint(&self) -> Vec<String> {
        let windows: Vec<_> = self.reader_windows.iter().map(|w| &w.span).collect();
        let mut facts = vec![
            format!("lexical protection: {:?}", self.lexical_protection()),
            format!("tokens: {:?}", self.tokens.as_slice()),
            format!("diagnostics: {:?}", self.diagnostics),
            format!("mismatch: {:?}", self.mismatch),
            format!("reader windows: {windows:?}"),
        ];
        facts.extend(self.semantic.fingerprint());
        facts
    }

    fn project_semantics(
        &self,
        document: SourceDocument,
        change: &crate::source_document::SourceChange,
        remove_local: impl FnOnce(&mut SemanticIndex),
    ) -> Self {
        let (document, ranges) = self.projected_protection(document, change);
        let tokens =
            self.tokens
                .relex_with_change(self.source(), document.as_str(), &ranges, Some(change));
        let mut updated = Self {
            source: document,
            tokens,
            reader_windows: self.reader_windows.clone(),
            semantic: self.semantic.clone(),
            diagnostics: self.diagnostics.clone(),
            protection_diagnostics: self.protection_diagnostics,
            mismatch: self.mismatch.clone(),
            structure: None,
            tree: std::cell::OnceCell::new(),
        };
        remove_local(&mut updated.semantic);
        updated.relocate_semantics(change);
        updated
    }

    fn projected_protection(
        &self,
        document: SourceDocument,
        change: &crate::source_document::SourceChange,
    ) -> (SourceDocument, Vec<Range<usize>>) {
        let mut ranges = self.lexical_protection().to_vec();
        for range in &mut ranges {
            change.project(range);
        }
        let document = syntax::preserve_literal_translations(
            document.with_engine(self.source.engine()),
            &ranges,
        );
        (document, ranges)
    }

    fn relocate_semantics(&mut self, change: &crate::source_document::SourceChange) {
        self.semantic.project_text(change);
        for diagnostic in &mut self.diagnostics {
            change.project(&mut diagnostic.span);
        }
        for window in &mut self.reader_windows {
            change.project(&mut window.span);
        }
        if let Some(mismatch) = &mut self.mismatch {
            change.project(mismatch);
        }
        self.structure = None;
        self.tree.take();
    }

    fn printed_edit_context(
        &self,
        at: usize,
        old: &Self,
        new: &Self,
    ) -> Option<crate::packages::context::InvocationContext<'_>> {
        let outside = self.invocation_context_at(at);
        if self
            .tokens
            .iter()
            .filter_map(|t| t.control(self.source()))
            .any(|(name, _)| {
                !matches!(
                    name,
                    "documentclass"
                        | "usepackage"
                        | "RequirePackage"
                        | "begin"
                        | "end"
                        | "section"
                        | "subsection"
                ) && !printed_command(name)
            })
        {
            // Declarations, including scoped assignments and constructed names,
            // can replace the meaning of a formatting command at this offset.
            return None;
        }
        for local in [old, new] {
            if !local.protected_ranges().is_empty()
                || !local.diagnostics().is_empty()
                || !local.semantic.invocation_arguments.is_empty()
                || !local.stored_argument_ranges().is_empty()
                || local
                    .invocation_context_at(local.source.len())
                    .environment()
                    .is_some() || local.rules().iter().any(|rule| {
                rule.span.is_some()
                    && !matches!(
                        &rule.meaning,
                        RuleMeaning::Environment(alias) if paragraph_environment(&alias.environment)
                            && rule.origin == RuleOrigin::Builtin
                    )
            }) {
                return None;
            }
            for token in local.tokens.iter() {
                let Some((name, end)) = token.control(local.source()) else {
                    continue;
                };
                if matches!(name, "begin" | "end") {
                    let (environment, _, _) = syntax::env_after_command(local.source(), name, end)?;
                    if !paragraph_environment(environment)
                        || self.has_environment_declaration(environment)
                        || self
                            .resolved_rule(name)
                            .is_some_and(|r| r.origin != RuleOrigin::Builtin)
                        || crate::packages::context_ambiguous(environment, &outside).is_some()
                        || crate::packages::context_header_signature(environment, &outside)
                            .is_some()
                        || local.environment_arguments_at(token.span.start).is_some()
                    {
                        return None;
                    }
                    continue;
                }
                if !printed_command(name)
                    || self
                        .resolved_rule(name)
                        .is_some_and(|r| r.origin != RuleOrigin::Builtin)
                    || crate::packages::context_ambiguous(name, &outside).is_some()
                    || crate::packages::command_signature_in_context(
                        local.source(),
                        name,
                        end,
                        &outside,
                    ) != Some("m")
                    || crate::packages::context_invocation_ranges(
                        local.source(),
                        name,
                        end,
                        &outside,
                    )
                    .is_some()
                    || local
                        .invocation_rule(token.span.start)
                        .is_none_or(|r| r.origin != RuleOrigin::Builtin)
                {
                    return None;
                }
            }
        }
        Some(outside)
    }

    fn splice_reader_windows(
        &self,
        body: &Range<usize>,
        change: &crate::source_document::SourceChange,
        new: &Self,
    ) -> Vec<syntax::ReaderWindow> {
        let mut windows: Vec<syntax::ReaderWindow> = Vec::new();
        let mut add = |window: &syntax::ReaderWindow, span: Range<usize>| {
            if span.is_empty() {
                return;
            }
            if let Some(last) = windows.last_mut()
                && last.span.end == span.start
                && last.same_state(window)
            {
                last.span.end = span.end;
            } else {
                let mut entry = window.clone();
                entry.span = span;
                windows.push(entry);
            }
        };
        for w in self
            .reader_windows
            .iter()
            .take_while(|w| w.span.start < body.start)
        {
            add(w, w.span.start..w.span.end.min(body.start));
        }
        for w in &new.reader_windows {
            add(w, body.start + w.span.start..body.start + w.span.end);
        }
        for w in self.reader_windows.iter().filter(|w| w.span.end > body.end) {
            add(
                w,
                change.position(w.span.start.max(body.end))..change.position(w.span.end),
            );
        }
        windows
    }

    /// A closed paragraph of builtin printed arguments emits invocation rules
    /// and ordinary reader windows. Neither escapes into the next paragraph.
    #[expect(
        clippy::too_many_lines,
        reason = "Printed command projection tracks reader windows in source order."
    )]
    pub(crate) fn project_printed_commands(
        &self,
        document: SourceDocument,
        change: &crate::source_document::SourceChange,
        body: Range<usize>,
        old: &Self,
        new: &Self,
    ) -> Option<Self> {
        let outside = self.printed_edit_context(body.start, old, new)?;
        let intersecting = self
            .reader_windows
            .iter()
            .filter(|w| w.span.start < body.end && body.start < w.span.end);
        let mut local = old.reader_windows.iter();
        for window in intersecting {
            let entry = local.next()?;
            let clipped = window.span.start.max(body.start) - body.start
                ..window.span.end.min(body.end) - body.start;
            if entry.span != clipped || !entry.same_state(window) {
                return None;
            }
        }
        if local.next().is_some() || old.reader_windows.is_empty() {
            return None;
        }
        let mut updated = self.project_semantics(document, change, |semantic| {
            semantic
                .invocations
                .retain(|rule| !body.contains(&rule.span.start));
            semantic
                .rules
                .retain(|r| r.span.as_ref().is_none_or(|r| !body.contains(&r.start)));
            semantic.context.remove_inner_environments(&body);
        });
        updated.semantic.context.insert_inner_environments(
            body.start,
            &new.semantic.context,
            outside.environment(),
        );
        for r in new.rules().iter().filter(|r| r.span.is_some()) {
            let mut rule = r.clone();
            let span = rule.span.as_mut().expect("source rule");
            *span = body.start + span.start..body.start + span.end;
            updated.semantic.rules.push(rule);
        }
        let at = updated
            .semantic
            .invocations
            .partition_point(|rule| rule.span.start < body.start);
        updated.semantic.invocations.splice(
            at..at,
            new.semantic.invocations.iter().map(|rule| InvocationRule {
                rule: Arc::clone(&rule.rule),
                expansion: rule.expansion.clone(),
                span: body.start + rule.span.start..body.start + rule.span.end,
            }),
        );
        let affected: HashSet<_> = old
            .semantic
            .builtin_first
            .keys()
            .chain(new.semantic.builtin_first.keys())
            .collect();
        for name in affected {
            let rule = old
                .rules()
                .iter()
                .chain(new.rules())
                .find(|r| &r.name == name)?
                .clone();
            updated
                .semantic
                .rules
                .retain(|r| r.name != *name || r.span.is_some());
            updated.semantic.builtin_first.remove(name);
            updated.semantic.registry.remove(name);
            if let Some(first) = updated
                .semantic
                .invocations
                .iter()
                .filter_map(|rule| (rule.name == *name).then_some(rule.span.start))
                .min()
            {
                updated.semantic.builtin_first.insert(name.clone(), first);
                updated.semantic.rules.push(rule.clone());
                register(&mut updated.semantic.registry, rule);
            }
        }
        updated.semantic.rules.sort_by_key(|r| {
            r.span
                .as_ref()
                .map(|span| span.start)
                .or_else(|| updated.semantic.builtin_first.get(&r.name).copied())
                .unwrap_or(0)
        });
        if [old, new].iter().any(|m| {
            m.rules()
                .iter()
                .any(|r| matches!(r.meaning, RuleMeaning::Environment(_)))
        }) {
            for name in ["begin", "end"] {
                updated.semantic.registry.remove(name);
                for rule in updated.semantic.rules.iter().filter(|r| r.name == name) {
                    register(&mut updated.semantic.registry, rule.clone());
                }
            }
        }
        updated.reader_windows = self.splice_reader_windows(&body, change, new);
        Some(updated)
    }
    pub(crate) fn lexical_protection(&self) -> &[Range<usize>] {
        self.tokens.protected_ranges()
    }
    pub(crate) fn control_at(&self, at: usize) -> Option<(&str, usize)> {
        let index = self.tokens.partition_point(|token| token.span.end <= at);
        self.tokens
            .get(index)
            .filter(|token| token.span.start == at)
            .and_then(|token| token.control(self.source.as_str()))
    }
    /// Returns the command declarations recorded by the semantic scan.
    #[must_use]
    pub fn declarations(&self) -> &[Declaration] {
        &self.semantic.declarations
    }
    /// Returns the environment declarations recorded by the semantic scan.
    #[must_use]
    pub fn environment_declarations(&self) -> &[EnvironmentDeclaration] {
        &self.semantic.environment_declarations
    }
    /// Header signatures resolved where an environment begins. A begin offset
    /// takes priority when adjacent begin tokens share a boundary.
    #[must_use]
    pub fn environment_arguments_at(&self, at: usize) -> Option<&EnvironmentArguments> {
        self.environment_arguments_at_begin(at)
            .or_else(|| self.environment_arguments_after(at))
    }

    pub(crate) fn environment_arguments_at_begin(
        &self,
        at: usize,
    ) -> Option<&EnvironmentArguments> {
        self.semantic
            .environment_arguments
            .get(at)
            .map(|(args, _)| args)
    }

    pub(crate) fn environment_arguments_after(&self, at: usize) -> Option<&EnvironmentArguments> {
        self.environment_arguments_at_begin(*self.semantic.environment_header_starts.get(at)?)
    }

    pub(crate) fn standard_theorem_at(&self, at: usize) -> bool {
        self.semantic
            .environment_arguments
            .get(at)
            .is_some_and(|(_, theorem)| *theorem)
    }
    pub(crate) const fn invocation_context_at(
        &self,
        at: usize,
    ) -> crate::packages::context::InvocationContext<'_> {
        self.semantic.context.at(at)
    }
    /// Returns the conditional regions recognized in this snapshot.
    #[must_use]
    pub fn conditionals(&self) -> &[Conditional] {
        &self.semantic.conditionals
    }
    /// Returns the rule history; use [`Self::resolved_rule`] for a name lookup.
    #[must_use]
    pub fn rules(&self) -> &[SyntaxRule] {
        &self.semantic.rules
    }
    /// Returns the diagnostics recorded while building this snapshot.
    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
    /// Returns the document class recognized by the source reader, if any.
    #[must_use]
    pub fn document_class(&self) -> Option<&str> {
        self.semantic.document_class.as_deref()
    }
    /// Reports whether the snapshot contains an error diagnostic.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }
    /// Concatenates the original spelling of each token in source order.
    #[must_use]
    pub fn reconstruct(&self) -> String {
        let mut result = String::with_capacity(self.source.len());
        for token in self.tokens.iter() {
            result.push_str(&self.source[token.span.clone()]);
        }
        result
    }
    /// Looks up an environment boundary resolved at this exact byte offset.
    #[must_use]
    pub fn boundary_at(&self, at: usize) -> Option<&EnvironmentAlias> {
        self.semantic.boundaries.get(at)
    }
    pub(crate) fn list_has_spaced_end(&self, at: usize) -> bool {
        self.semantic.spaced_list_openers.contains_key(at)
    }
    pub(crate) fn opens_group_at(&self, at: usize) -> bool {
        self.semantic.group_openers.contains_key(at)
    }
    pub(crate) fn closes_group_at(&self, at: usize) -> bool {
        self.semantic.group_closers.contains_key(at)
    }
    pub(crate) fn inline_math_shift_at(&self, at: usize) -> bool {
        self.semantic.inline_math_shifts.contains_key(at)
    }
    /// Looks up a command's argument specification in the final rule registry.
    #[must_use]
    pub fn command_arguments(&self, name: &str) -> Option<&EnvironmentArguments> {
        match &self.semantic.registry.get(name)?.meaning {
            RuleMeaning::Arguments(arguments) => Some(arguments),
            _ => None,
        }
    }
    /// Looks up the final registered rule for a command name.
    #[must_use]
    pub fn resolved_rule(&self, name: &str) -> Option<&SyntaxRule> {
        self.semantic.registry.get(name)
    }
    /// Looks up the rule recorded for an invocation at this exact byte offset.
    #[must_use]
    pub fn invocation_rule(&self, at: usize) -> Option<&InvocationRule> {
        let index = self
            .semantic
            .invocations
            .binary_search_by_key(&at, |rule| rule.span.start)
            .ok()?;
        Some(&self.semantic.invocations[index])
    }
    pub(crate) fn invocation_argument_ranges_at(
        &self,
        at: usize,
    ) -> Option<&[syntax::xparse::ArgumentSlot]> {
        self.semantic
            .invocation_arguments
            .get(at)
            .map(Vec::as_slice)
    }
    /// Operands proven to be stored or ignored by their source definition.
    /// Delimiters remain part of the range so printers can preserve their
    /// contents while retaining the surrounding argument structure.
    pub(crate) fn stored_argument_ranges(&self) -> &[Range<usize>] {
        &self.semantic.stored_arguments
    }
    pub(crate) fn inferred_math_signature_at(
        &self,
        at: usize,
    ) -> Option<crate::packages::math::Signature> {
        self.semantic
            .inferred_math_signatures
            .get(at)
            .map(|&(shape, domains)| crate::packages::math::Signature { shape, domains })
    }
    pub(crate) const fn constructed_commands(&self) -> &PositionMap<(String, usize)> {
        &self.semantic.constructed
    }
    /// Returns the known environment aliases available to an importing source.
    #[must_use]
    pub const fn exported_aliases(&self) -> &BTreeMap<String, EnvironmentAlias> {
        &self.semantic.exported
    }
    /// Returns exported names whose environment alias meaning could not be resolved.
    #[must_use]
    pub const fn exported_unknown_aliases(&self) -> &HashSet<String> {
        &self.semantic.exported_unknown
    }
    /// Returns exported environment signatures, including names with no known signature.
    #[must_use]
    pub const fn exported_environment_arguments(
        &self,
    ) -> &BTreeMap<String, Option<EnvironmentArguments>> {
        &self.semantic.exported_environments
    }
    pub(crate) fn has_environment_declaration(&self, name: &str) -> bool {
        self.semantic.environment_declaration_names.contains(name)
    }
    #[doc(hidden)]
    #[must_use]
    pub fn exported_packages(&self) -> BTreeMap<String, bool> {
        self.semantic.context.export_packages()
    }
    #[doc(hidden)]
    #[must_use]
    pub const fn exported_commands(&self) -> &BTreeMap<String, crate::config::ImportedCommand> {
        &self.semantic.exported_commands
    }
    /// Returns spans the semantic reader treated as opaque.
    #[must_use]
    pub fn opaque_ranges(&self) -> &[Range<usize>] {
        &self.semantic.opaque
    }
    /// Returns the byte ranges excluded from ordinary formatting.
    #[must_use]
    pub fn protected_ranges(&self) -> &[Range<usize>] {
        &self.semantic.protected
    }
}

impl SemanticIndex {
    fn read_projected(
        source: &str,
        config: &Config,
        ranges: Vec<Range<usize>>,
        tokens: &[SourceToken],
        loaders: Option<&LoaderPositions>,
        purpose: IndexPurpose<'_>,
    ) -> (Self, Vec<Diagnostic>) {
        let mut semantic = Self::for_source(config, loaders);
        semantic.constructed = syntax::constant_constructed_commands(source, config, &ranges);
        semantic.protected = ranges;
        let mut diagnostics = Vec::new();
        SemanticReader {
            source,
            tokens: TokenView::Slice(tokens),
            semantic: &mut semantic,
            diagnostics: &mut diagnostics,
        }
        .index(config, loaders, purpose);
        (semantic, diagnostics)
    }

    fn into_exports(self) -> ProjectExports {
        (
            self.exported
                .into_iter()
                .map(|(name, alias)| (name, Some(alias)))
                .chain(self.exported_unknown.into_iter().map(|name| (name, None)))
                .collect(),
            self.exported_environments,
            self.context.export_packages(),
            self.exported_commands,
            self.exported_verbatim,
            self.exported_columns,
        )
    }

    fn for_source(config: &Config, loaders: Option<&LoaderPositions>) -> Self {
        Self {
            declarations: Vec::new(),
            environment_declarations: Vec::new(),
            environment_declaration_names: HashSet::new(),
            environment_arguments: PositionMap::default(),
            environment_header_starts: PositionMap::default(),
            explicit_wrapper_ends: PositionMap::default(),
            context: crate::packages::context::ContextIndex::with_config(config, loaders),
            conditionals: Vec::new(),
            rules: Vec::new(),
            builtin_first: HashMap::new(),
            boundaries: PositionMap::default(),
            spaced_list_openers: PositionMap::default(),
            group_openers: PositionMap::default(),
            group_closers: PositionMap::default(),
            inline_math_shifts: PositionMap::default(),
            exported: BTreeMap::new(),
            exported_unknown: HashSet::new(),
            exported_environments: BTreeMap::new(),
            exported_verbatim: BTreeMap::new(),
            exported_columns: BTreeMap::new(),
            exported_commands: BTreeMap::new(),
            registry: HashMap::new(),
            invocations: Vec::new(),
            invocation_arguments: PositionMap::default(),
            stored_arguments: Vec::new(),
            inferred_math_signatures: PositionMap::default(),
            constructed: PositionMap::default(),
            opaque: Vec::new(),
            protected: Vec::new(),
            document_class: None,
        }
    }
}

struct SemanticReader<'a> {
    source: &'a str,
    tokens: TokenView<'a>,
    semantic: &'a mut SemanticIndex,
    diagnostics: &'a mut Vec<Diagnostic>,
}

fn export_reader(source: &str, token: &SourceToken, constructed: bool) -> bool {
    opaque_verbatim_declarations(source, token).is_some()
        || token.control(source).is_some_and(|(name, end)| {
            let name = name.trim_end_matches('*');
            constructed
                || match name {
                    "include" => false,
                    "input" => crate::packages::context::input_package_at(source, end).is_some(),
                    _ => syntax::project_export_reader(name),
                }
        })
}

impl SemanticReader<'_> {
    fn reader_limit(&self, config: &Config, purpose: IndexPurpose<'_>, first: usize) -> usize {
        if let IndexPurpose::TranslationPrefix(limit) = purpose {
            return self
                .tokens
                .partition_point(|token| token.span.start < limit);
        }
        let export_reader = |token: &SourceToken| {
            export_reader(
                self.source,
                token,
                match purpose {
                    IndexPurpose::IndexedExports { facts, .. } => {
                        facts.command(token.span.start).is_some()
                    }
                    _ => self.semantic.constructed.contains_key(token.span.start),
                },
            )
        };
        if matches!(
            purpose,
            IndexPurpose::Document | IndexPurpose::Formatting | IndexPurpose::SegmentScopes
        ) || !config.syntax.command_import_events.is_empty()
            || !config.syntax.environment_alias_events.is_empty()
            || !config.syntax.environment_argument_events.is_empty()
            || !config.syntax.package_load_events.is_empty()
        {
            self.tokens.len()
        } else if let IndexPurpose::Definitions { sites: Some(sites) } = purpose {
            sites
                .iter()
                .rev()
                .map(|&index| index as usize)
                .take_while(|&index| index >= first)
                .find(|&index| export_reader(&self.tokens.at(index)))
                .map_or(first, |last| last + 1)
        } else if let IndexPurpose::IndexedExports { readers, .. } = purpose {
            readers
                .iter()
                .rev()
                .copied()
                .find(|&index| export_reader(&self.tokens.at(index)))
                .map_or(0, |last| last + 1)
        } else {
            self.tokens
                .iter_from(first)
                .rposition(|token| export_reader(&token))
                .map_or(first, |last| first + last + 1)
        }
    }

    fn transparent_groups(
        &self,
        purpose: IndexPurpose<'_>,
        start: usize,
    ) -> (HashSet<usize>, usize) {
        let sites = match purpose {
            IndexPurpose::Definitions { sites } => sites,
            _ => None,
        };
        let TokenView::Slice(tokens) = self.tokens else {
            unreachable!("indexed exports use reader-site facts");
        };
        let partition = crate::lexical_index::DefinitionTokens { tokens, sites };
        let mut groups = HashSet::new();
        let mut barrier = usize::MAX;
        for token in partition.events_from(start) {
            let Some((name, end)) = token.control(self.source) else {
                continue;
            };
            let Some(open) = syntax::token_list_argument_start(self.source, name, end) else {
                continue;
            };
            barrier = barrier.min(token.span.start);
            if let Some(finish) = syntax::balanced_end(self.source, open, b'{', b'}') {
                groups.extend([open, finish - 1]);
            }
        }
        (groups, barrier)
    }

    fn initial_bindings(
        &mut self,
        config: &Config,
        purpose: IndexPurpose<'_>,
        closing_group: &impl Fn(usize) -> Option<usize>,
    ) -> HashMap<String, Binding> {
        let mut bindings = HashMap::<String, Binding>::new();
        if config.syntax.environment_argument_events.is_empty() {
            for (name, signature) in &config.syntax.inferred_environment_arguments {
                bindings.insert(
                    format!("environment:{name}"),
                    Binding {
                        site: BindingSite::Unknown,
                        replacement: Replacement::Unknown,
                        candidate: false,
                        signature: Some(signature.clone()),
                        condition: None,
                        literal_arguments: false,
                        literal_slots: 0,
                        stored_slots: 0,
                        math_signature: None,
                        global: false,
                    },
                );
            }
        }
        let local_targets: HashSet<_> = if config.syntax.inferred_environment_aliases.is_empty() {
            HashSet::new()
        } else {
            let target = |at: usize| {
                let token = self.tokens.at(at);
                (token.kind == SourceTokenKind::Control)
                    .then(|| definition(self.source, self.tokens, closing_group, at, config))
                    .flatten()
                    .map(|(d, _, _, _)| d.name)
            };
            if let IndexPurpose::IndexedExports { readers, .. } = purpose {
                readers.iter().copied().filter_map(target).collect()
            } else {
                (0..self.tokens.len()).filter_map(target).collect()
            }
        };
        for (name, alias) in &config.syntax.inferred_environment_aliases {
            // Definitions within this file use their exact source lifetime.
            // A final project snapshot cannot move them before their declaration.
            if !local_targets.contains(name) {
                bindings.insert(
                    name.clone(),
                    Binding {
                        site: BindingSite::Unknown,
                        replacement: Replacement::Boundary(alias.clone()),
                        candidate: true,
                        signature: None,
                        condition: None,
                        literal_arguments: false,
                        literal_slots: 0,
                        stored_slots: 0,
                        math_signature: None,
                        global: false,
                    },
                );
            }
        }
        for (name, alias) in &config.syntax.environment_aliases {
            bindings.insert(
                name.clone(),
                Binding {
                    site: BindingSite::Unknown,
                    replacement: Replacement::Boundary(alias.clone()),
                    candidate: true,
                    signature: None,
                    condition: None,
                    literal_arguments: false,
                    literal_slots: 0,
                    stored_slots: 0,
                    math_signature: None,
                    global: false,
                },
            );
            if !matches!(purpose, IndexPurpose::Definitions { .. }) {
                self.semantic.rules.push(SyntaxRule {
                    name: name.clone(),
                    meaning: RuleMeaning::Environment(alias.clone()),
                    origin: RuleOrigin::Configuration,
                    span: None,
                });
            }
        }
        if matches!(purpose, IndexPurpose::Definitions { .. }) {
            return bindings;
        }
        for (name, rule) in &config.syntax.commands {
            self.semantic.rules.push(SyntaxRule {
                name: name.clone(),
                meaning: RuleMeaning::Arguments(EnvironmentArguments {
                    arguments: rule.arguments.unwrap_or(0),
                    optional_arguments: rule.optional_arguments,
                    signature: rule.signature.clone(),
                }),
                origin: RuleOrigin::Configuration,
                span: None,
            });
        }
        bindings
    }

    fn builtin_invocation<'a>(
        &self,
        config: &Config,
        control: &'a str,
        binding: Option<&Binding>,
        span: Range<usize>,
    ) -> Option<(&'a str, MeaningRef<'a>)> {
        let name = control.trim_end_matches('*');
        let signature_name = match binding.map(|binding| &binding.replacement) {
            Some(Replacement::BussproofsAbbreviation(full)) => *full,
            _ => control,
        };
        let (name, arguments) = if let Some(signature) =
            crate::packages::command_signature_in_context(
                self.source,
                signature_name,
                span.end,
                &self.semantic.context.at(span.start),
            ) {
            (
                if signature_name == control {
                    name
                } else {
                    signature_name
                },
                MeaningRef::Arguments(0, false, Some(signature)),
            )
        } else {
            if config.alignment.consecutive == crate::alignment::Consecutive::Preserve {
                return None;
            }
            let arguments = if let Some(signature) =
                crate::packages::commands::declaration_signature(self.source, control, span.end)
            {
                MeaningRef::Arguments(0, false, Some(signature))
            } else {
                let rule = crate::packages::commands::builtin_command_rule(name)?;
                MeaningRef::Arguments(
                    rule.arguments?,
                    rule.optional_arguments,
                    rule.signature.as_deref(),
                )
            };
            (name, arguments)
        };
        Some((name, arguments))
    }

    fn index(
        &mut self,
        config: &Config,
        loader_positions: Option<&LoaderPositions>,
        purpose: IndexPurpose<'_>,
    ) {
        self.index_from(
            config,
            loader_positions,
            purpose,
            ReaderJournal::Disabled,
            &mut export_checkpoint::PassiveBlocks::default(),
        );
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Source-ordered reader effects must settle before advancing to the next token."
    )]
    fn index_from(
        &mut self,
        config: &Config,
        loader_positions: Option<&LoaderPositions>,
        purpose: IndexPurpose<'_>,
        journal: ReaderJournal<'_>,
        passive: &mut export_checkpoint::PassiveBlocks,
    ) -> ExportProgress {
        let mut progress = ExportProgress::default();
        let record_invocations = matches!(
            purpose,
            IndexPurpose::Document
                | IndexPurpose::Formatting
                | IndexPurpose::TranslationPrefix(_)
                | IndexPurpose::SegmentScopes
                | IndexPurpose::Exports
        );
        let indexed = matches!(purpose, IndexPurpose::IndexedExports { .. });
        let definitions_only = matches!(purpose, IndexPurpose::Definitions { .. });
        let skip_math = indexed && config.syntax.package_load_events.is_empty();
        let mut passive_commands = HashMap::new();
        let mut invocation_rules = InvocationRules::default();
        let mut arguments_reader = syntax::xparse::ArgumentReader::new(self.source);
        let mut forwarding = Vec::new();
        let track_sites = matches!(
            purpose,
            IndexPurpose::Document
                | IndexPurpose::Formatting
                | IndexPurpose::TranslationPrefix(_)
                | IndexPurpose::SegmentScopes
        );
        let (mut continuation, definition_slot) = match journal {
            ReaderJournal::Disabled => (None, None),
            ReaderJournal::Exports(exports) => (Some(exports), None),
            ReaderJournal::Definitions(slot) => (None, Some(slot)),
        };
        let capture_definitions = definition_slot.is_some();
        let definition_start = definition_slot
            .as_deref()
            .and_then(Option::as_ref)
            .map_or(0, |saved| saved.end);
        let first = if definition_start == 0 {
            0
        } else {
            self.tokens
                .partition_point(|token| token.span.end <= definition_start)
        };
        let mut stop_after = self.reader_limit(config, purpose, first);
        progress.stop_after = stop_after;
        let local_groups;
        let (transparent, definition_barrier) =
            if let IndexPurpose::IndexedExports { facts, .. } = purpose {
                (facts.transparent, usize::MAX)
            } else {
                local_groups = self.transparent_groups(purpose, definition_start);
                (&local_groups.0, local_groups.1)
            };
        // Only foreach lookahead and grouped primitive definition targets need
        // matching token indices. Ordinary argument groups need no lookup table.
        let tokens = self.tokens;
        let pairs = std::cell::LazyCell::new(|| {
            let mut pairs = HashMap::new();
            let mut groups = Vec::new();
            for index in first..tokens.len() {
                let token = tokens.at(index);
                match token.kind {
                    SourceTokenKind::OpenGroup => groups.push(index),
                    SourceTokenKind::CloseGroup => {
                        if let Some(open) = groups.pop() {
                            pairs.insert(open, index);
                        }
                    }
                    _ => (),
                }
            }
            pairs
        });
        let closing_group = |index| match purpose {
            IndexPurpose::IndexedExports { closing_group, .. } => closing_group(index),
            _ => pairs.get(&index).copied(),
        };
        let capture = continuation.as_ref().is_some_and(|journal| journal.capture);
        let barrier = continuation.as_ref().and_then(|journal| journal.barrier);
        let resume = continuation
            .as_mut()
            .and_then(|journal| journal.resume.take());
        let proof_through = resume.as_ref().and_then(|entry| entry.proof_through);
        progress.checkpointing = capture_definitions
            || continuation.is_some() && (resume.is_none() || proof_through.is_some());
        let entry = definition_slot.and_then(|slot| {
            let saved = slot.as_ref()?;
            let unfinished = stop_after > first
                && tokens
                    .at(stop_after - 1)
                    .control(self.source)
                    .is_some_and(|(name, end)| {
                        let name = name.trim_end_matches('*');
                        if name.ends_with("environment") || name.ends_with("DocumentEnvironment") {
                            syntax::source_environment_declaration(
                                self.source,
                                tokens.at(stop_after - 1).span.start,
                                name,
                                end,
                            )
                            .is_none()
                        } else {
                            (syntax::classic_command_definition(name)
                                || matches!(name, "def" | "gdef" | "edef" | "xdef"))
                                && !self.source[end..].trim_end().ends_with('}')
                        }
                    });
            if unfinished {
                Some(saved.execution.clone())
            } else {
                slot.take().map(|checkpoint| checkpoint.execution)
            }
        });
        let (start, prior) = match (entry, resume) {
            (Some(saved), _) => (definition_start, Some(*saved)),
            (None, Some(saved)) => (saved.end, Some(*saved.execution)),
            (None, None) => continuation
                .as_ref()
                .and_then(|journal| journal.checkpoints.as_ref())
                .map_or((0, None), |saved| {
                    (saved.end, Some(saved.execution.clone()))
                }),
        };
        let mut frontier = start;
        let validated_end = proof_through.unwrap_or(start);
        let mut required_end = start;
        let mut unconditional_document = prior
            .as_ref()
            .is_some_and(|saved| saved.unconditional_document);
        let (mut bindings, mut scopes, mut conditions, mut conditional_proofs) =
            if let Some(saved) = prior {
                self.semantic.context = saved.context;
                self.semantic.document_class = saved.document_class;
                (
                    saved.bindings,
                    saved.scopes,
                    saved.conditions,
                    saved.conditional_proofs,
                )
            } else {
                (
                    self.initial_bindings(config, purpose, &closing_group),
                    vec![BindingScope::default()],
                    Vec::new(),
                    ConditionalProofs::new(),
                )
            };
        let mut unresolved_alias_suffix: Option<usize> = None;
        let mut warned_aliases = HashSet::new();
        let mut branch_windows = crate::source::dependencies::BranchWindows::default();
        let mut pending_operands = BTreeMap::<usize, usize>::new();
        let mut seen_builtins = HashSet::new();
        let mut foreach_variables = HashMap::<String, usize>::new();
        let mut global_prefix = false;
        let imports = SourceModel::import_events(self.source, config, loader_positions);
        let mut import_index = 0;
        let mut restore_depth = None;
        let mut pos = if start == definition_start {
            first
        } else {
            self.tokens.partition_point(|token| token.span.end <= start)
        };
        let mut schedule = passive.schedule(pos);
        let mut definition_sites = match purpose {
            IndexPurpose::Definitions { sites } => {
                sites.map(|sites| &sites[sites.partition_point(|&index| (index as usize) < pos)..])
            }
            _ => None,
        };
        let source = self.source;
        let passive_name = |index: usize| {
            tokens
                .at(index)
                .control(source)
                .map_or("", |(name, _)| name.trim_end_matches('*'))
        };
        'tokens: while pos < self.tokens.len() {
            if pos >= stop_after
                && match purpose {
                    IndexPurpose::Document
                    | IndexPurpose::Formatting
                    | IndexPurpose::SegmentScopes => false,
                    IndexPurpose::TranslationPrefix(_) => {
                        scopes.len() == 1
                            && unresolved_alias_suffix.is_none()
                            && conditions.is_empty()
                            && conditional_proofs.is_empty()
                    }
                    IndexPurpose::Definitions { .. } => conditions.is_empty(),
                    IndexPurpose::Exports | IndexPurpose::IndexedExports { .. } => {
                        let depth = restore_depth.get_or_insert_with(|| {
                            scopes
                                .iter()
                                .enumerate()
                                .skip(1)
                                .find(|(_, scope)| !scope.previous.is_empty())
                                .map_or(usize::MAX, |(depth, _)| depth)
                        });
                        conditional_proofs.is_empty() && scopes.len() <= *depth
                    }
                }
            {
                progress.stopped = true;
                break;
            }
            if let Some(sites) = &mut definition_sites
                && barrier.is_none()
                && pending_operands.is_empty()
                && import_index == imports.len()
                && branch_windows.drained()
            {
                while sites.first().is_some_and(|&index| (index as usize) < pos) {
                    *sites = &sites[1..];
                }
                let limit = if conditions.is_empty() {
                    stop_after
                } else {
                    tokens.len()
                };
                let next = sites
                    .first()
                    .map_or(limit, |&index| limit.min(index as usize));
                if next > pos {
                    pos = next;
                    continue;
                }
            }
            progress.steps += 1;
            let token = &self.tokens.at(pos);
            let start = token.span.start;
            if let Some((at, reason)) = barrier
                && start >= at
            {
                progress.reject(at, reason);
            }
            while let Some(entry) = pending_operands
                .first_entry()
                .filter(|entry| *entry.key() <= start)
            {
                let end = entry.remove();
                if start < end {
                    pos = token_after_read(self.tokens, pos, end);
                    continue 'tokens;
                }
            }
            let in_branch = branch_windows.advance(start);
            let certain = conditions.is_empty() && !in_branch;
            while imports
                .get(import_index)
                .is_some_and(|(at, _)| *at <= start)
            {
                imports[import_index]
                    .1
                    .apply(config, &mut bindings, &mut scopes);
                import_index += 1;
            }
            let reusable = skip_math
                && pos < stop_after
                && !progress.can_checkpoint()
                && (progress.pending.is_some() || progress.rejected.is_some() || capture)
                && transparent.is_empty()
                && import_index == imports.len()
                && pending_operands.is_empty()
                && branch_windows.settled_at(start)
                && foreach_variables.is_empty()
                && !global_prefix
                && matches!(purpose, IndexPurpose::IndexedExports {facts, ..} if facts.constructed.is_none());
            if reusable
                && let Some(next) = schedule.replay(pos, stop_after, |index| {
                    let name = passive_name(index);
                    !bindings.contains_key(name)
                        && !config.syntax.commands.contains_key(name)
                        && !config.syntax.conditions.iter().any(|item| item == name)
                })
            {
                progress.reused_bytes += tokens.at(next - 1).span.end - start;
                progress.reused_blocks += 1;
                pos = next;
                continue;
            }
            if token.kind == SourceTokenKind::OpenGroup {
                if (indexed || definitions_only)
                    && pos < stop_after
                    && transparent.is_empty()
                    && import_index == imports.len()
                    && pending_operands.is_empty()
                    && branch_windows.settled_at(start)
                    && let Some(next) = literal_group_end(tokens, pos, stop_after)
                {
                    if reusable {
                        schedule.observe(pos, next, token.kind, passive_name);
                    }
                    pos = next;
                    continue;
                }
                if transparent.contains(&token.span.start) {
                    pos += 1;
                    continue;
                }
                if reusable {
                    schedule.observe(pos, pos + 1, token.kind, passive_name);
                }
                scopes.push(BindingScope {
                    start,
                    ..Default::default()
                });
                pos += 1;
                continue;
            }
            if token.kind == SourceTokenKind::CloseGroup {
                if transparent.contains(&token.span.start) {
                    pos += 1;
                    continue;
                }
                if reusable {
                    schedule.observe(pos, pos + 1, token.kind, passive_name);
                }
                restore_scope(&mut bindings, &mut scopes);
                pos += 1;
                continue;
            }
            let Some((control, end)) = token.control(self.source) else {
                if reusable
                    && matches!(
                        token.kind,
                        SourceTokenKind::Text
                            | SourceTokenKind::Space
                            | SourceTokenKind::Newline
                            | SourceTokenKind::Comment
                    )
                {
                    schedule.observe(pos, pos + 1, token.kind, passive_name);
                }
                if progress.can_checkpoint()
                    && token.kind == SourceTokenKind::Opaque
                    && (token.span.end <= required_end
                        || self.source[token.span.clone()].starts_with('\\')
                            && scopes.len() == 1
                            && certain)
                {
                    ExportCheckpoint::advance(
                        self.source,
                        &mut frontier,
                        &token.span,
                        &mut progress,
                    );
                }
                if let Some(declarations) = opaque_verbatim_declarations(self.source, token) {
                    for declaration in declarations {
                        for name in declaration.names {
                            assign(
                                &mut bindings,
                                &mut scopes,
                                &format!("environment:{name}"),
                                Binding {
                                    site: BindingSite::Unknown,
                                    replacement: if certain {
                                        Replacement::VerbatimEnvironment(declaration.terminator)
                                    } else {
                                        Replacement::Unknown
                                    },
                                    candidate: false,
                                    signature: None,
                                    condition: None,
                                    literal_arguments: false,
                                    literal_slots: 0,
                                    stored_slots: 0,
                                    math_signature: None,
                                    global: false,
                                },
                                global_prefix,
                            );
                        }
                    }
                    global_prefix = false;
                }
                pos += 1;
                continue;
            };
            let constructed = match &purpose {
                IndexPurpose::IndexedExports { facts, .. } => facts.command(start),
                _ => self.semantic.constructed.get(start),
            };
            let end = constructed.map_or(end, |(_, finish)| *finish);
            let control = constructed.map_or(control, |(name, _)| name.as_str());
            let name = control.trim_end_matches('*');
            if foreach_variables
                .get(name)
                .is_some_and(|&finish| start < finish)
            {
                if record_invocations {
                    self.semantic.invocations.push(InvocationRule {
                        expansion: None,
                        rule: invocation_rules.resolve(
                            name,
                            MeaningRef::Unknown,
                            RuleOrigin::Source,
                        ),
                        span: start..end,
                    });
                }
                pos += 1;
                continue;
            }
            let configured_rule = config.syntax.commands.get(name);
            let declared_condition = progress.can_checkpoint()
                && !global_prefix
                && name.starts_with("if")
                && control == name
                && bindings.get(name).is_some_and(|binding| {
                    matches!(binding.replacement, Replacement::DeclaredCondition)
                        && binding.condition.as_deref() == Some("iftrue")
                        && !binding.candidate
                })
                && syntax::command_at(self.source, start) == Some((control, end));
            if progress.can_checkpoint() || capture && progress.pending.is_none() {
                if configured_rule.is_some()
                    || constructed.is_some()
                    || config.syntax.conditions.iter().any(|item| item == name)
                {
                    progress.reject(start, "dynamic-binding");
                } else if !declared_condition && let Some(binding) = bindings.get(name) {
                    let signature = binding.signature.as_ref().filter(|_| {
                        !binding.candidate
                            && binding.condition.is_none()
                            && !binding.replacement.is_restart()
                            && !syntax::project_export_reader(name)
                            && !syntax::builtin_condition_command(name)
                            && !matches!(name, "begin" | "end" | "else" | "fi" | "or")
                    });
                    if let Some((finish, _)) = signature.and_then(|arguments| {
                        latex::read_arguments(&mut arguments_reader, end, arguments)
                    }) {
                        required_end = required_end.max(finish);
                    } else if signature.is_some() {
                        progress.suspend(start, "signature-operand");
                    } else {
                        progress.reject(start, "dynamic-binding");
                    }
                }
            }
            if skip_math
                && configured_rule.is_none()
                && constructed.is_none()
                && *passive_commands.entry(name).or_insert_with(|| {
                    crate::math_layout::passive_math_command(name)
                        && !syntax::project_export_reader(name)
                        && !syntax::builtin_condition_command(name)
                        && crate::packages::scoped_environment_for_command(name).is_none()
                })
                && !config.syntax.conditions.iter().any(|item| item == name)
                && !bindings.contains_key(name)
            {
                if reusable {
                    schedule.observe(pos, pos + 1, token.kind, passive_name);
                }
                if progress.can_checkpoint()
                    && (token.span.end <= required_end || scopes.len() == 1 && certain)
                {
                    ExportCheckpoint::advance(
                        self.source,
                        &mut frontier,
                        &token.span,
                        &mut progress,
                    );
                }
                pos += 1;
                continue;
            }
            if name == "EnableBpAbbreviations"
                && configured_rule.is_none()
                && !bindings.contains_key(name)
                && certain
                && self.semantic.context.at(start).has_package("bussproofs")
            {
                for &(short, full) in crate::packages::scientific::BUSSPROOFS_ABBREVIATIONS {
                    let meaning = if !bindings.contains_key(full)
                        && !config.syntax.commands.contains_key(full)
                    {
                        Replacement::BussproofsAbbreviation(full)
                    } else {
                        Replacement::Unknown
                    };
                    assign(
                        &mut bindings,
                        &mut scopes,
                        short,
                        Binding {
                            site: BindingSite::Unknown,
                            replacement: meaning,
                            candidate: false,
                            signature: None,
                            condition: None,
                            literal_arguments: false,
                            literal_slots: 0,
                            stored_slots: 0,
                            math_signature: None,
                            global: false,
                        },
                        false,
                    );
                }
            }
            let current_binding = bindings.get(name);
            let unshadowed = current_binding.is_none() && configured_rule.is_none();
            // A parameterless expanded definition may immediately replay its
            // replacement to close a local group before applying the payload.
            if unshadowed
                && certain
                && matches!(name, "protected@edef" | "protected@xdef")
                && let Some((target, after)) =
                    syntax::command_at(self.source, skip(self.source, end))
                && let body = skip(self.source, after)
                && let Some(finish) = syntax::balanced_end(self.source, body, b'{', b'}')
                && syntax::command_at(self.source, skip(self.source, body + 1))
                    .is_some_and(|(n, _)| n == "endgroup")
                && !bindings.contains_key("endgroup")
                && let call = skip(self.source, finish)
                && let Some((called, after_call)) = syntax::command_at(self.source, call)
                && called == target
            {
                if !definitions_only {
                    self.semantic.protected.push(start..finish);
                    self.semantic.group_closers.insert(call, ());
                }
                restore_scope(&mut bindings, &mut scopes);
                pos = token_after_read(self.tokens, pos, after_call);
                continue;
            }
            if matches!(name, "newcolumntype" | "renewcolumntype")
                && let Some((letter, body)) = crate::alignment::column_declaration(self.source, end)
            {
                let replacement = if certain && unshadowed {
                    Replacement::Column(self.source[body.clone()].to_owned())
                } else {
                    Replacement::Unknown
                };
                assign(
                    &mut bindings,
                    &mut scopes,
                    &format!("column:{letter}"),
                    Binding {
                        site: BindingSite::Unknown,
                        replacement,
                        candidate: false,
                        signature: None,
                        condition: None,
                        literal_arguments: false,
                        literal_slots: 0,
                        stored_slots: 0,
                        math_signature: None,
                        global: false,
                    },
                    global_prefix,
                );
                global_prefix = false;
                if progress.can_checkpoint() && unshadowed {
                    ExportCheckpoint::advance(
                        self.source,
                        &mut frontier,
                        &(start..body.end),
                        &mut progress,
                    );
                }
                pos = token_after_read(self.tokens, pos, body.end);
                continue;
            }
            if name == "foreach" && unshadowed {
                let binding = syntax::arguments::foreach_read(self.source, end, |at| {
                    let index = token_after_read(self.tokens, pos, at);
                    closing_group(index).map(|close| self.tokens.at(close).span.end)
                });
                if let Some(syntax::arguments::ForeachRead::Braced(binding)) = binding {
                    for variable in binding.names {
                        foreach_variables
                            .entry(variable.to_owned())
                            .and_modify(|finish| *finish = (*finish).max(binding.end))
                            .or_insert(binding.end);
                    }
                } else if binding.is_none()
                    && self.source[skip(self.source, end)..].starts_with('\\')
                {
                    progress.suspend(start, "foreach");
                }
            }
            if unshadowed
                && let Some(environment) = crate::packages::scoped_environment_for_command(control)
            {
                self.semantic.context.observe_environment(
                    environment,
                    control.strip_prefix("end") != Some(environment),
                    end,
                );
            }
            if unshadowed
                && let Some(branches) =
                    crate::packages::command_branch_ranges(self.source, control, end)
            {
                if branches.is_empty() {
                    progress.suspend(start, "branch");
                }
                branch_windows.schedule(branches);
            } else if unshadowed
                && matches!(
                    control,
                    "IfTranslation"
                        | "ifcurrentlanguage"
                        | "ifcurrentbaselanguage"
                        | "ifcurrentlang"
                        | "ifcurrentbaselang"
                )
            {
                progress.suspend(start, "branch");
            }
            // A terminal branch never reaches its \fi. The continuing branch
            // keeps the same document open, including its package context.
            if name == "end"
                && unconditional_document
                && !conditions.is_empty()
                && !bindings.contains_key("end")
                && !bindings.contains_key("fi")
                && self.semantic.context.at(start).environment() == Some("document")
                && let Some(("document", false, finish)) =
                    syntax::env_after_command(self.source, name, end)
                && syntax::command_at(self.source, skip(self.source, finish))
                    .is_some_and(|(command, _)| command == "fi")
            {
                if !definitions_only {
                    self.semantic.protected.push(start..finish);
                }
                pos = token_after_read(self.tokens, pos, finish);
                continue;
            }
            self.semantic
                .context
                .observe(self.source, control, start, end, certain);
            if unshadowed
                && let Some((alias, finish)) =
                    crate::packages::documents::branch_environment_boundary(self.source, name, end)
            {
                self.semantic
                    .context
                    .observe_environment(&alias.environment, true, finish);
                scopes.push(BindingScope::environment(&alias.environment, start));
                if !definitions_only {
                    self.semantic.boundaries.insert(start, alias);
                    self.semantic.protected.push(end..finish);
                }
                pos = token_after_read(self.tokens, pos, finish);
                continue;
            } else if unshadowed && name == "iffree" {
                progress.suspend(start, "branch-environment");
            }
            if name == "documentclass" && self.semantic.document_class.is_none() {
                let arguments = crate::layout::signature_argument_ranges(
                    self.source,
                    end..self.source.len(),
                    "om".bytes(),
                );
                if let Some(argument) = arguments.last()
                    && self.source.as_bytes()[argument.start] == b'{'
                {
                    let class = self.source[argument.start + 1..argument.end - 1].trim();
                    if !class.is_empty() && !class.contains(['\\', '#', '{', '}']) {
                        self.semantic.document_class = Some(class.into());
                    }
                }
            }
            if progress.can_checkpoint()
                && unshadowed
                && control == name
                && matches!(
                    name,
                    "begingroup"
                        | "endgroup"
                        | "bgroup"
                        | "egroup"
                        | "global"
                        | "long"
                        | "outer"
                        | "protected"
                )
            {
                ExportCheckpoint::advance(self.source, &mut frontier, &token.span, &mut progress);
            }
            if name == "global" && current_binding.is_none() {
                global_prefix = true;
                pos += 1;
                continue;
            }
            if matches!(name, "long" | "outer" | "protected") && current_binding.is_none() {
                pos += 1;
                continue;
            }
            if matches!(name, "begingroup" | "bgroup") {
                if capture_definitions
                    && progress.can_checkpoint()
                    && name == "begingroup"
                    && !matches!(
                        syntax::primitive_data(self.source, name, end),
                        syntax::PrimitiveData::Ordinary
                    )
                {
                    progress.suspend(start, "expanded-group");
                }
                scopes.push(BindingScope {
                    start,
                    ..Default::default()
                });
                pos += 1;
                continue;
            }
            if matches!(name, "endgroup" | "egroup") {
                restore_scope(&mut bindings, &mut scopes);
                pos += 1;
                continue;
            }
            if unshadowed
                && let Some(reason) =
                    crate::packages::context_ambiguous(control, &self.semantic.context.at(start))
            {
                let finish = adjacent_arguments_end(self.source, end);
                self.semantic.opaque.push(start..finish);
                self.diagnostics.push(Diagnostic {
                    severity: Severity::Warning,
                    message: format!(
                        "Cannot choose the grammar of \\{control}: {reason}; this \
                        invocation is preserved"
                    ),
                    span: start..end,
                });
                pos = token_after_read(self.tokens, pos, finish);
                continue;
            }
            let invocation = if !record_invocations {
                None
            } else if let Some(rule) = configured_rule {
                Some(invocation_rules.resolve(
                    name,
                    MeaningRef::Arguments(
                        rule.arguments.unwrap_or(0),
                        rule.optional_arguments,
                        rule.signature.as_deref(),
                    ),
                    RuleOrigin::Configuration,
                ))
            } else if let Some(binding) = current_binding.filter(|binding| {
                !matches!(binding.replacement, Replacement::BussproofsAbbreviation(_))
            }) {
                Some(invocation_rules.resolve(
                    name,
                    binding_meaning(name, binding, &bindings),
                    RuleOrigin::Source,
                ))
            } else {
                self.builtin_invocation(config, control, current_binding, start..end)
                    .map(|(name, meaning)| {
                        invocation_rules.resolve(name, meaning, RuleOrigin::Builtin)
                    })
            };
            if let Some(rule) = invocation {
                if rule.origin == RuleOrigin::Source
                    && let Some(signature) = bindings
                        .get(name)
                        .and_then(|binding| binding.math_signature)
                {
                    self.semantic
                        .inferred_math_signatures
                        .insert(start, signature);
                }
                if rule.origin == RuleOrigin::Builtin
                    && let Some(ranges) = crate::packages::context_invocation_ranges(
                        self.source,
                        control,
                        end,
                        &self.semantic.context.at(start),
                    )
                {
                    match ranges {
                        Ok(ranges) => {
                            self.semantic.invocation_arguments.insert(start, ranges);
                        }
                        Err(span) => {
                            progress.suspend(start, "unclosed-invocation");
                            self.semantic.opaque.push(start..span.end);
                            self.diagnostics.push(Diagnostic {
                                severity: Severity::Error,
                                message: format!(
                                    "Unclosed argument of \\{control}; source retained"
                                ),
                                span,
                            });
                        }
                    }
                }
                if track_sites
                    && rule.origin == RuleOrigin::Source
                    && let RuleMeaning::Arguments(args) = &rule.meaning
                {
                    let cursor = end
                        - usize::from(
                            constructed.is_none() && control.len() > 1 && control.ends_with('*'),
                        );
                    if let Some((_, slots)) =
                        latex::read_arguments(&mut arguments_reader, cursor, args)
                        && !slots.is_empty()
                    {
                        self.semantic.invocation_arguments.insert(start, slots);
                    }
                }
                if let RuleMeaning::Arguments(arguments) = &rule.meaning
                    && !self.semantic.invocation_arguments.contains_key(start)
                    && let Some(signature) = arguments.signature.as_deref()
                    && let Some(span) = syntax::arguments::unclosed_argument(
                        self.source,
                        end,
                        signature,
                        rule.origin == RuleOrigin::Builtin && control == "item",
                        |at| {
                            let index = token_after_read(self.tokens, pos, at);
                            self.tokens.get(index).filter(|token| {
                                token.span.start == at && token.kind == SourceTokenKind::OpenGroup
                            })?;
                            closing_group(index).map(|close| self.tokens.at(close).span.end)
                        },
                    )
                    && !(rule.origin == RuleOrigin::Builtin
                        && crate::packages::command_data_end(self.source, control, end).is_some())
                {
                    self.diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        message: format!("Unclosed argument of \\{control}; source retained"),
                        span,
                    });
                }
                let expansion = if track_sites && rule.origin == RuleOrigin::Source {
                    current_binding.map(|binding| {
                        let evidence = Expansion::resolve(binding, &bindings, &forwarding, config);
                        if let Some(signature) = evidence.math_signature() {
                            self.semantic
                                .inferred_math_signatures
                                .insert(start, signature);
                        }
                        Box::new(evidence)
                    })
                } else {
                    None
                };
                self.semantic.invocations.push(InvocationRule {
                    expansion,
                    rule,
                    span: start..end,
                });
            }
            if matches!(name, "begin" | "end") {
                let argument = skip(self.source, end);
                if let Some(finish) = syntax::balanced_end(self.source, argument, b'{', b'}') {
                    let mut alias = EnvironmentAlias {
                        environment: self.source[argument + 1..finish - 1].trim().into(),
                        begin: name == "begin",
                    };
                    let mut finish = finish;
                    if alias.begin && alias.environment == "document" {
                        unconditional_document = certain;
                    }
                    // The lexical index skips quoted commands, comments and
                    // delayed bodies. Keep a final executable document closer
                    // visible after an opaque environment wrapper.
                    if !alias.begin
                        && alias.environment == "document"
                        && certain
                        && !bindings.contains_key("end")
                        && skip(self.source, finish) == self.source.len()
                        && let Some(index) = unresolved_alias_suffix
                        && self
                            .semantic
                            .context
                            .at(self.semantic.opaque[index].start.saturating_sub(1))
                            .environment()
                            == Some("document")
                        && self.semantic.rules.iter().any(|rule| {
                            let opaque_start = self.semantic.opaque[index].start;
                            rule.span
                                .as_ref()
                                .is_some_and(|span| span.end <= opaque_start)
                                && matches!(&rule.meaning, RuleMeaning::Environment(alias)
                                    if alias.begin && alias.environment == "document")
                        })
                    {
                        self.semantic.opaque[index].end = start;
                        unresolved_alias_suffix = None;
                        warned_aliases.clear();
                    }
                    if !alias.begin
                        && let Some(outer) = self.semantic.context.at(start).environment()
                        && outer != alias.environment
                        && let Some(binding) = bindings.get(&format!("environment:{outer}"))
                        && let Replacement::WrappedEnvironment(inner) = &binding.replacement
                        && *inner == alias.environment
                        && let Some(("endgroup", after)) =
                            syntax::command_at(self.source, skip(self.source, finish))
                        && !bindings.contains_key("endgroup")
                    {
                        outer.clone_into(&mut alias.environment);
                        self.semantic
                            .context
                            .skip_environment(&alias.environment, after);
                        if !definitions_only {
                            self.semantic.boundaries.insert(start, alias.clone());
                            self.semantic.explicit_wrapper_ends.insert(start, after);
                        }
                        finish = after;
                    }
                    if alias.begin
                        && !config
                            .syntax
                            .environment_arguments
                            .contains_key(&alias.environment)
                        && !bindings.contains_key(&format!("environment:{}", alias.environment))
                        && let Some(reason) = crate::packages::context_ambiguous(
                            &alias.environment,
                            &self.semantic.context.at(start),
                        )
                    {
                        self.diagnostics.push(Diagnostic {
                            severity: Severity::Warning,
                            message: format!(
                                "Cannot choose the header grammar of environment {:?}: {reason}",
                                alias.environment
                            ),
                            span: start..finish,
                        });
                    }
                    if alias.begin {
                        let key = format!("environment:{}", alias.environment);
                        let arguments = config
                            .syntax
                            .environment_arguments
                            .get(&alias.environment)
                            .filter(|_| {
                                !config
                                    .syntax
                                    .inferred_environment_arguments
                                    .contains_key(&alias.environment)
                            })
                            .or_else(|| {
                                bindings
                                    .get(&key)
                                    .and_then(|binding| binding.signature.as_ref())
                            });
                        if let Some(arguments) = arguments.filter(|_| !definitions_only) {
                            let theorem = bindings.get(&key).is_some_and(|binding| {
                                matches!(binding.replacement, Replacement::StandardTheorem)
                            }) && !bindings.contains_key(&alias.environment)
                                && !bindings.contains_key(&format!("end{}", alias.environment));
                            self.semantic
                                .environment_arguments
                                .insert(start, (arguments.clone(), theorem));
                            self.semantic
                                .environment_header_starts
                                .insert(finish, start);
                        } else if arguments.is_none() && bindings.contains_key(&key) {
                            let invocation_end = syntax::inferred_environment_end(
                                self.source,
                                finish,
                                &alias.environment,
                                config,
                            );
                            self.semantic.opaque.push(start..invocation_end);
                            self.diagnostics.push(Diagnostic {
                                severity: Severity::Warning,
                                message: format!(
                                    "Cannot safely infer the \
                                    header of environment {:?}; this \
                                    invocation is preserved",
                                    alias.environment
                                ),
                                span: start..finish,
                            });
                            pos = token_after_read(self.tokens, pos, invocation_end);
                            continue;
                        }
                    }
                    // Environment invocation groups have the same lifetime as
                    // brace groups; the document wrapper supplies file context.
                    if unshadowed
                        && progress.can_checkpoint()
                        && control == name
                        && finish <= self.source.len()
                        && (alias.environment == "document"
                            && self.source[argument..finish] == *"{document}"
                            || certain
                                && !alias.environment.is_empty()
                                && !alias.environment.contains(['\\', '#', '%', '{', '}'])
                                && self.source[argument + 1..finish - 1].trim()
                                    == alias.environment
                                && (capture_definitions
                                    || indexed
                                        && ExportCheckpoint::plain_environment(
                                            &alias, &scopes, &bindings, config,
                                        )))
                    {
                        ExportCheckpoint::advance(
                            self.source,
                            &mut frontier,
                            &(start..finish),
                            &mut progress,
                        );
                    }
                    if alias.environment != "document" {
                        if alias.begin {
                            scopes.push(BindingScope::environment(&alias.environment, start));
                        } else {
                            restore_scope(&mut bindings, &mut scopes);
                        }
                    }
                    if !definitions_only {
                        self.semantic.rules.push(SyntaxRule {
                            name: name.to_owned(),
                            meaning: RuleMeaning::Environment(alias),
                            origin: RuleOrigin::Builtin,
                            span: Some(start..finish),
                        });
                    }
                    pos = token_after_read(self.tokens, pos, finish);
                    continue;
                }
            }
            let environment = match current_binding.map(|binding| &binding.replacement) {
                None => syntax::source_environment_declaration(self.source, start, control, end),
                Some(Replacement::EnvironmentTemplate(template))
                    if configured_rule.is_none()
                        && control == name
                        && !bindings.contains_key(template.reader)
                        && !config.syntax.commands.contains_key(template.reader) =>
                {
                    template.instantiate(self.source, start, end)
                }
                _ => None,
            };
            if let Some(declaration) = environment {
                let key = format!("environment:{}", declaration.name);
                let provided_builtin = declaration.provide
                    && !bindings.contains_key(&key)
                    && crate::packages::header_signature(&declaration.name).is_some();
                if !declaration.provide || !bindings.contains_key(&key) && !provided_builtin {
                    let signature = if certain {
                        declaration.signature.clone()
                    } else {
                        bindings
                            .get(&key)
                            .and_then(|binding| binding.signature.as_ref())
                            .filter(|prior| Some(*prior) == declaration.signature.as_ref())
                            .cloned()
                    };
                    let line_reader = certain
                        && !matches!(name, "NewEnviron" | "RenewEnviron")
                        && declaration.bodies.len() == 2
                        && syntax::starts_verbatim(
                            &self.source[declaration.bodies[0].clone()],
                            |target| starts_verbatim(target, &bindings),
                        );
                    assign(
                        &mut bindings,
                        &mut scopes,
                        &key,
                        Binding {
                            site: BindingSite::Unknown,
                            replacement: if certain
                                && name == "newtheorem"
                                && unshadowed
                                && (self.semantic.context.at(start).has_package("amsthm")
                                    || matches!(
                                        self.semantic.document_class.as_deref(),
                                        Some(
                                            "amsart"
                                                | "amsbook"
                                                | "amsproc"
                                                | "article"
                                                | "book"
                                                | "report"
                                        )
                                    )) {
                                Replacement::StandardTheorem
                            } else if line_reader {
                                Replacement::VerbatimEnvironment(
                                    crate::config::VerbatimTerminator::AnyPosition,
                                )
                            } else if certain {
                                wrapped_environment(self.source, &declaration)
                                    .map_or(Replacement::Unknown, Replacement::WrappedEnvironment)
                            } else {
                                Replacement::Unknown
                            },
                            candidate: false,
                            signature,
                            condition: None,
                            literal_arguments: false,
                            literal_slots: 0,
                            stored_slots: 0,
                            math_signature: None,
                            global: false,
                        },
                        global_prefix,
                    );
                }
                let finish = declaration.span.end;
                if progress.can_checkpoint()
                    && self.source.as_bytes().get(finish.saturating_sub(1)) == Some(&b'}')
                    && matches!(
                        name,
                        "newenvironment"
                            | "renewenvironment"
                            | "provideenvironment"
                            | "NewDocumentEnvironment"
                            | "RenewDocumentEnvironment"
                            | "ProvideDocumentEnvironment"
                            | "DeclareDocumentEnvironment"
                    )
                {
                    ExportCheckpoint::advance(
                        self.source,
                        &mut frontier,
                        &declaration.span,
                        &mut progress,
                    );
                } else if unshadowed && progress.can_checkpoint() && declaration.bodies.is_empty() {
                    if let Some(limit) = ExportCheckpoint::environment_limit(self.source, finish) {
                        required_end = required_end.max(limit);
                        ExportCheckpoint::advance(
                            self.source,
                            &mut frontier,
                            &declaration.span,
                            &mut progress,
                        );
                    } else {
                        progress.suspend(start, "environment-option");
                    }
                }
                if !indexed && !provided_builtin {
                    if !definitions_only {
                        self.semantic
                            .environment_declaration_names
                            .insert(declaration.name.clone());
                    }
                    self.semantic.environment_declarations.push(declaration);
                }
                global_prefix = false;
                pos = token_after_read(self.tokens, pos, finish);
                continue;
            }
            if current_binding.is_none()
                && (name.ends_with("environment")
                    || name.ends_with("DocumentEnvironment")
                    || matches!(name, "NewEnviron" | "RenewEnviron"))
                && let Some(finish) = syntax::delayed_data_end(self.source, control, end)
            {
                self.semantic.opaque.push(start..finish);
                self.diagnostics.push(Diagnostic {
                    severity: Severity::Warning,
                    message: "Cannot infer a literal environment name from this \
                        declaration; the declaration is preserved"
                        .into(),
                    span: start..finish,
                });
                pos = token_after_read(self.tokens, pos, finish);
                continue;
            }
            let factory = match current_binding.map(|binding| &binding.replacement) {
                Some(Replacement::CommandFactory(target))
                    if configured_rule.is_none()
                        && !bindings.contains_key(*target)
                        && !config.syntax.commands.contains_key(*target) =>
                {
                    Some(*target)
                }
                _ => None,
            };
            let parsed = if let Some(target) = factory {
                syntax::source_command_declaration(self.source, start, target, end).map(|decl| {
                    let finish = token_after_read(self.tokens, pos, decl.span.end);
                    (decl, finish, false, target == "providecommand")
                })
            } else if current_binding.is_none()
                && (name != "@namedef"
                    || syntax::NAMED_DEFINITION_READERS
                        .iter()
                        .all(|key| !bindings.contains_key(*key)))
            {
                definition(self.source, self.tokens, &closing_group, pos, config)
            } else {
                None
            };
            if let Some(definition) = parsed {
                let name = factory.unwrap_or(name);
                let (mut declaration, finish, global, provide) = definition;
                if factory.is_some() && !definitions_only {
                    self.semantic.opaque.push(declaration.span.clone());
                }
                // Expl3 definitions share the delayed-body semantics of
                // classic declarations. The code printer can expose their
                // body separately; ordinary structural/math passes must not
                // execute stored begin/end tokens within that replacement.
                if !definitions_only
                    && config.code.macro_bodies.protected()
                    && name.starts_with("cs_")
                {
                    self.semantic.protected.push(declaration.body.clone());
                }
                let body = &self.source[declaration.body.clone()];
                let site = if track_sites {
                    let index = self.semantic.declarations.len();
                    forwarding.push(Forwarding::parse(
                        body,
                        name,
                        declaration.signature.as_ref(),
                    ));
                    BindingSite::Declaration(index)
                } else {
                    BindingSite::Unknown
                };
                let closed = (continuation.is_some() || capture_definitions)
                    && ExportCheckpoint::closed(&declaration, control, self.source);
                let assignable = !config
                    .syntax
                    .environment_aliases
                    .contains_key(&declaration.name)
                    && !(provide
                        && (bindings.contains_key(&declaration.name)
                            || syntax::context_builtin_command(&declaration.name)));
                let key = if capture
                    && closed
                    && certain
                    && !provide
                    && assignable
                    && scopes.len() == 1
                {
                    export_effects::Effects::key(self.source, name, &declaration)
                } else {
                    None
                };
                let cached = key.and_then(|key| {
                    continuation.as_ref()?.effects.replay(
                        key,
                        &declaration,
                        body,
                        &self.semantic.context.at(start),
                        &bindings,
                        &mut progress,
                    )
                });
                let write = if let Some(binding) = cached {
                    progress.declaration_replays += 1;
                    declaration.signature.clone_from(&binding.signature);
                    binding
                } else {
                    let input = key.and_then(|_| declaration.signature.clone());
                    let reads = export_effects::Reads::new(&bindings, key.is_some());
                    let bindings = &reads;
                    let zero = declaration.signature.as_ref().is_some_and(|s| {
                        s.arguments == 0
                            && !s.optional_arguments
                            && s.signature.as_deref().is_none_or(str::is_empty)
                    });
                    let forwarded_data = if zero
                        && let Some(signature) = forwarded_literal_signature(body, bindings)
                    {
                        declaration.signature = Some(signature);
                        true
                    } else {
                        false
                    };
                    let previous_candidate =
                        !certain && bindings.get(&declaration.name).is_some_and(|b| b.candidate);
                    // Declaration bodies may be opaque in the document partition.
                    // Read their lexical children with the same scanner before
                    // interpreting complete command names.
                    let contains_boundary = body_has_environment_effect(body, config, false, false);
                    let neutral_composition = !contains_boundary
                        && zero
                        && SourceTokens::new(body, &[]).all(|token| {
                            if token.kind != SourceTokenKind::Control {
                                return true;
                            }
                            let Some((name, end)) = token.control(body) else {
                                return false;
                            };
                            bindings.get(name).is_none_or(|binding| {
                                !binding.candidate
                                    || matches!(
                                        binding.replacement,
                                        Replacement::NeutralWrapper | Replacement::FlatWrapper
                                    ) && binding.signature.as_ref().is_some_and(|signature| {
                                        flat_wrapper_arguments(
                                            body, end, signature, config, bindings, 0,
                                        )
                                    })
                            })
                        });
                    let parameterized = body.contains('#');
                    let references_candidate = !contains_boundary
                        && (parameterized || !previous_candidate && !neutral_composition)
                        && references_environment_candidate(body, bindings);
                    let parameterized_wrapper = parameterized
                        && if contains_boundary {
                            !body_has_environment_effect(body, config, true, false)
                        } else {
                            references_candidate
                        }
                        && SourceTokens::new(body, &[]).all(|token| {
                            token.control(body).is_none_or(|(control, _)| {
                                let name = control.trim_end_matches('*');
                                (contains_boundary
                                    || !matches!(
                                        name,
                                        "csname" | "endcsname" | "expandafter" | "scantokens"
                                    ))
                                    && bindings.get(name).is_none_or(|binding| {
                                        !binding.candidate
                                            || matches!(
                                                binding.replacement,
                                                Replacement::NeutralWrapper
                                                    | Replacement::FlatWrapper
                                            )
                                    })
                            })
                        });
                    // A definite redefinition replaces the old grammar. Only
                    // uncertain assignments retain the previous boundary candidate.
                    let candidate = previous_candidate
                        || contains_boundary
                        || !neutral_composition && references_candidate;
                    let cs_definition = name.starts_with("cs_");
                    let usage = if parameterized {
                        parameter_usage(body, bindings, Some(&self.semantic.context.at(start)))
                    } else {
                        ParameterUsage::default()
                    };
                    let stored_slots = usage.stored_slots();
                    let literal_arguments = certain
                        && !candidate
                        && (forwarded_data
                            || usage.only_in_data()
                            || cs_definition && !parameterized);
                    let mut replacement = if certain
                        && parameterized
                        && !zero
                        && !matches!(name, "edef" | "xdef")
                        && !config.syntax.commands.contains_key(name)
                        && let Some(arguments) = declaration.signature.as_ref()
                        && let Some(template) = syntax::EnvironmentTemplate::parse(body, arguments)
                    {
                        Replacement::EnvironmentTemplate(Box::new(template))
                    } else if certain
                        && contains_boundary
                        && declaration
                            .signature
                            .as_ref()
                            .and_then(|s| s.signature.as_deref())
                            == Some("m")
                        && (syntax::classic_command_definition(name)
                            || matches!(
                                name,
                                "def"
                                    | "gdef"
                                    | "NewDocumentCommand"
                                    | "RenewDocumentCommand"
                                    | "ProvideDocumentCommand"
                                    | "DeclareDocumentCommand"
                            ))
                        && !config.syntax.commands.contains_key(name)
                        && parameter_restart_body(body)
                    {
                        Replacement::RestartArgument
                    } else if certain
                        && !zero
                        && contains_boundary
                        && !config.syntax.commands.contains_key(name)
                        && let Some(proof) = NamedWrapper::classify(
                            name,
                            body,
                            declaration.signature.as_ref(),
                            classic_wrapper_default(self.source, name, &declaration).as_deref(),
                        )
                    {
                        Replacement::NamedWrapper(proof)
                    } else if certain && parameterized_wrapper {
                        if composable_wrapper_definition(self.source, &declaration, config) {
                            Replacement::NeutralWrapper
                        } else {
                            Replacement::FlatWrapper
                        }
                    } else if certain
                        && zero
                        && (body.bytes().all(|b| {
                            b.is_ascii_alphanumeric()
                                || matches!(b, b' ' | b',' | b'=' | b'.' | b'-')
                        }) || matches!(name, "edef" | "xdef")
                            && !bindings.contains_key("arabic")
                            && body
                                .trim()
                                .strip_prefix(r"\arabic{")
                                .and_then(|s| s.strip_suffix('}'))
                                .is_some_and(|s| {
                                    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic())
                                }))
                    {
                        Replacement::LiteralText
                    } else if certain
                        && zero
                        && !matches!(name, "edef" | "xdef")
                        && syntax::starts_verbatim(body, |target| starts_verbatim(target, bindings))
                    {
                        Replacement::VerbatimStart
                    } else if certain
                        && zero
                        && matches!(name, "def" | "gdef" | "newcommand" | "renewcommand")
                        && !config.syntax.commands.contains_key(name)
                        && body.trim() == r"\begin{equation}\label"
                    {
                        Replacement::LabeledEquation
                    } else if certain
                        && zero
                        && !matches!(name, "edef" | "xdef")
                        && let Some(factory) = ["newcommand", "renewcommand", "providecommand"]
                            .into_iter()
                            .find(|target| body.strip_prefix('\\') == Some(*target))
                    {
                        Replacement::CommandFactory(factory)
                    } else if certain && zero {
                        replacement(body)
                    } else {
                        Replacement::Unknown
                    };
                    if matches!(name, "edef" | "xdef")
                        && let Replacement::Forward(target) = &replacement
                    {
                        replacement = resolve(target, bindings)
                            .map_or(Replacement::Unknown, Replacement::Boundary);
                    }
                    if certain
                        && candidate
                        && matches!(replacement, Replacement::Unknown)
                        && body.contains("\\csname")
                    {
                        replacement = Replacement::ConstructedWrapper {
                            body: body.to_owned(),
                            default: classic_wrapper_default(self.source, name, &declaration),
                        };
                    }
                    if !in_branch && let Some((at, branches, _)) = conditions.last() {
                        record_branch_write(
                            &mut conditional_proofs,
                            *at,
                            branches.len(),
                            &declaration.name,
                            || BranchWrite {
                                signature: declaration.signature.clone(),
                                stored_slots: if forwarded_data {
                                    u16::MAX
                                } else {
                                    stored_slots
                                },
                                literal: forwarded_data || literal_arguments,
                                candidate,
                                site: self.semantic.declarations.len(),
                            },
                        );
                    }
                    let write = Binding {
                        site: if certain {
                            site
                        } else {
                            BindingSite::Uncertain
                        },
                        replacement,
                        candidate,
                        signature: if certain {
                            declaration.signature.clone()
                        } else {
                            None
                        },
                        condition: syntax::opens_final_condition(body).then(|| "iftrue".into()),
                        literal_arguments,
                        stored_slots,
                        literal_slots: stored_slots
                            | if certain && !forwarded_data {
                                discarded_slots(
                                    name,
                                    declaration
                                        .signature
                                        .as_ref()
                                        .and_then(|args| args.signature.as_deref()),
                                    body,
                                    || usage.referenced,
                                )
                            } else {
                                0
                            },
                        math_signature: certain
                            .then(|| crate::packages::scientific::factory_math_signature(name))
                            .flatten()
                            .map(|signature| (signature.shape, signature.domains)),
                        global: false,
                    };
                    if let (Some(journal), Some(key)) = (&mut continuation, key) {
                        journal
                            .effects
                            .publish(key, input, reads, &write, &mut progress);
                    }
                    write
                };
                if assignable {
                    if matches!(write.replacement, Replacement::EnvironmentTemplate(_))
                        && !matches!(purpose, IndexPurpose::TranslationPrefix(_))
                    {
                        stop_after = tokens.len();
                        progress.stop_after = stop_after;
                        progress.reject(start, "environment-template");
                    }
                    assign(
                        &mut bindings,
                        &mut scopes,
                        &declaration.name,
                        write,
                        global || global_prefix,
                    );
                    if capture && certain && (scopes.len() == 1 || global || global_prefix) {
                        progress.binding_writes += 1;
                    }
                }
                if let Some(signature) = &declaration.signature {
                    if !indexed && !definitions_only {
                        self.semantic.rules.push(SyntaxRule {
                            name: declaration.name.clone(),
                            meaning: RuleMeaning::Arguments(signature.clone()),
                            origin: RuleOrigin::Source,
                            span: Some(declaration.span.clone()),
                        });
                    }
                } else {
                    self.diagnostics.push(Diagnostic {
                        severity: Severity::Warning,
                        message: format!(
                            "Cannot \
                        infer the argument \
                        signature of \\{}; \
                        its definition is \
                        preserved",
                            declaration.name
                        ),
                        span: declaration.span.clone(),
                    });
                }
                if progress.can_checkpoint() {
                    if closed {
                        ExportCheckpoint::advance(
                            self.source,
                            &mut frontier,
                            &declaration.span,
                            &mut progress,
                        );
                    } else {
                        progress.reject(start, "declaration-shape");
                    }
                }
                if capture && closed && unshadowed && constructed.is_none() && finish >= stop_after
                {
                    progress.closed_declaration = Some(declaration.span.end);
                }
                if progress.can_checkpoint()
                    && let Some(journal) = &mut continuation
                    && frontier >= required_end.max(validated_end)
                    && barrier.is_none_or(|(at, _)| frontier <= at)
                    && journal.checkpoints.as_ref().is_none_or(|saved| {
                        finish >= stop_after
                            || frontier.saturating_sub(saved.end) >= saved.end.clamp(512, 32768)
                    })
                    && branch_windows.settled_at(start)
                    && pending_operands.is_empty()
                    && foreach_variables.is_empty()
                    && unresolved_alias_suffix.is_none()
                    && self.diagnostics.is_empty()
                    && finish
                        .checked_sub(1)
                        .and_then(|last| tokens.get(last))
                        .is_some_and(|token| token.span.end == frontier)
                    && journal
                        .ranges
                        .get(
                            journal
                                .ranges
                                .partition_point(|range| range.end <= frontier),
                        )
                        .is_none_or(|range| range.start >= frontier)
                {
                    let proof = journal.proof(self.source, frontier);
                    let context = self.semantic.context.forward_snapshot();
                    let document_class = self.semantic.document_class.clone();
                    let publish = |bindings, scopes, conditions, conditional_proofs| {
                        journal.checkpoints.publish(ExportCheckpoint {
                            proof,
                            end: frontier,
                            execution: ExportExecution {
                                bindings,
                                scopes,
                                conditions,
                                conditional_proofs,
                                unconditional_document,
                                context,
                                document_class,
                            },
                            semantic_settings: Arc::clone(&journal.settings),
                        });
                    };
                    if finish == tokens.len()
                        || finish >= stop_after
                            && scopes.len() == 1
                            && conditional_proofs.is_empty()
                    {
                        self.export_bindings(&bindings);
                        publish(bindings, scopes, conditions, conditional_proofs);
                        progress.stopped = finish < tokens.len();
                        progress.read_through = required_end.max(validated_end);
                        progress.end = frontier;
                        return progress;
                    }
                    publish(
                        bindings.clone(),
                        scopes.clone(),
                        conditions.clone(),
                        conditional_proofs.clone(),
                    );
                }
                if !indexed {
                    self.semantic.declarations.push(declaration);
                }
                global_prefix = false;
                pos = finish;
                continue;
            }
            if let Some((target, value, finish, global)) =
                syntax::command_copy(self.source, name, end)
            {
                let mut binding = bindings.get(value).cloned().unwrap_or_else(|| Binding {
                    site: BindingSite::Unknown,
                    replacement: if value == "verbatim@start" {
                        Replacement::VerbatimStart
                    } else {
                        Replacement::Forward(value.to_owned())
                    },
                    candidate: resolve(value, &bindings).is_some(),
                    signature: None,
                    condition: (syntax::is_condition_command(value, config)
                        || matches!(value, "fi" | "else" | "or"))
                    .then(|| value.to_owned()),
                    literal_arguments: false,
                    literal_slots: 0,
                    stored_slots: 0,
                    math_signature: None,
                    global: false,
                });
                if !certain {
                    binding.site = BindingSite::Uncertain;
                    binding.replacement = Replacement::Unknown;
                    binding.signature = None;
                    binding.literal_arguments = false;
                    binding.stored_slots = 0;
                    binding.literal_slots = 0;
                    binding.math_signature = None;
                }
                assign(
                    &mut bindings,
                    &mut scopes,
                    target,
                    binding,
                    global || global_prefix,
                );
                global_prefix = false;
                if progress.can_checkpoint() && unshadowed {
                    ExportCheckpoint::advance(
                        self.source,
                        &mut frontier,
                        &(start..finish),
                        &mut progress,
                    );
                }
                pos = token_after_read(self.tokens, pos, finish);
                continue;
            }
            if matches!(name, "let" | "futurelet") {
                let target = next(self.tokens, pos + 1);
                if let Some(target_token) = self.tokens.get(target)
                    && let Some((target_name, _)) =
                        syntax::command_at(self.source, target_token.span.start)
                {
                    let mut rhs = next(self.tokens, target + 1);
                    if self
                        .tokens
                        .get(rhs)
                        .is_some_and(|t| self.source[t.span] == *"=")
                    {
                        rhs = next(self.tokens, rhs + 1);
                    }
                    if let Some(rhs_token) = self.tokens.get(rhs)
                        && (rhs_token.kind == SourceTokenKind::Control
                            || bindings.contains_key(target_name)
                            || matches!(target_name, "newpage" | "Vbreak" | "verse" | "endverse")
                            || named_wrapper::dependency(target_name))
                    {
                        let rhs_control = rhs_token.control(self.source).map(|(name, _)| name);
                        let original = rhs_control.and_then(|value| bindings.get(value));
                        let proven_copy = progress.can_checkpoint()
                            && unshadowed
                            && control == "let"
                            && certain
                            && target_token.span.start == skip(self.source, end)
                            && target_token.control(self.source)
                                == Some((target_name, target_token.span.end))
                            && rhs_control.is_some_and(|value| {
                                syntax::command_at(self.source, rhs_token.span.start)
                                    == Some((value, rhs_token.span.end))
                                    && !config.syntax.commands.contains_key(value)
                                    && !syntax::is_condition_command(value, config)
                                    && !matches!(value, "fi" | "else" | "or")
                                    && original.is_none_or(|binding| {
                                        matches!(binding.replacement, Replacement::UnboundCopy)
                                            && binding.condition.is_none()
                                            && !binding.candidate
                                    })
                            })
                            && syntax::let_declaration_end(self.source, name, end)
                                == Some(rhs_token.span.end);
                        if proven_copy {
                            ExportCheckpoint::advance(
                                self.source,
                                &mut frontier,
                                &(start..rhs_token.span.end),
                                &mut progress,
                            );
                        }
                        let mut binding = original.cloned().unwrap_or_else(|| {
                            let plain = proven_copy
                                && rhs_control.is_some_and(|value| {
                                    !syntax::project_export_reader(value)
                                        && !matches!(
                                            value,
                                            "begin" | "end" | "csname" | "expandafter"
                                        )
                                        && !config.protect.commands.iter().any(|item| item == value)
                                });
                            Binding {
                                site: BindingSite::Unknown,
                                replacement: if rhs_control == Some("verbatim@start") {
                                    Replacement::VerbatimStart
                                } else if plain {
                                    Replacement::UnboundCopy
                                } else {
                                    Replacement::Unknown
                                },
                                candidate: false,
                                signature: None,
                                condition: rhs_control
                                    .filter(|name| {
                                        syntax::is_condition_command(name, config)
                                            || matches!(*name, "fi" | "else" | "or")
                                    })
                                    .map(str::to_owned),
                                literal_arguments: false,
                                literal_slots: 0,
                                stored_slots: 0,
                                math_signature: None,
                                global: false,
                            }
                        });
                        if !certain || name == "futurelet" {
                            binding.site = BindingSite::Uncertain;
                            binding.replacement = Replacement::Unknown;
                            binding.signature = None;
                            binding.literal_arguments = false;
                            binding.stored_slots = 0;
                            binding.literal_slots = 0;
                            binding.math_signature = None;
                            if name == "futurelet" {
                                binding.condition = None;
                            }
                        }
                        if !config.syntax.environment_aliases.contains_key(target_name) {
                            assign(
                                &mut bindings,
                                &mut scopes,
                                target_name,
                                binding,
                                global_prefix,
                            );
                        }
                        global_prefix = false;
                        pos = if name == "futurelet" {
                            target + 1
                        } else {
                            rhs + 1
                        };
                        continue;
                    }
                }
            }
            let register = if name == "newlength" && current_binding.is_none() {
                let first = skip(self.source, end);
                let braced = self.source.as_bytes().get(first) == Some(&b'{');
                let operand = if braced {
                    skip(self.source, first + 1)
                } else {
                    first
                };
                syntax::command_at(self.source, operand).and_then(|(target, after)| {
                    if !braced {
                        return Some((target, after));
                    }
                    let close = skip(self.source, after);
                    (self.source.as_bytes().get(close) == Some(&b'}'))
                        .then_some((target, close + 1))
                })
            } else {
                None
            };
            if let Some((target, finish)) = register
                && certain
                && !bindings.contains_key(target)
            {
                assign(
                    &mut bindings,
                    &mut scopes,
                    target,
                    Binding {
                        site: BindingSite::Unknown,
                        replacement: Replacement::LengthRegister,
                        candidate: false,
                        signature: None,
                        condition: None,
                        literal_arguments: false,
                        literal_slots: 0,
                        stored_slots: 0,
                        math_signature: None,
                        global: false,
                    },
                    true,
                );
                global_prefix = false;
                if progress.can_checkpoint() {
                    ExportCheckpoint::advance(
                        self.source,
                        &mut frontier,
                        &(start..finish),
                        &mut progress,
                    );
                }
                pos = token_after_read(self.tokens, pos, finish);
                continue;
            }
            if matches!(name, "newif" | "ltx@newif" | "newife") {
                let target = next(self.tokens, pos + 1);
                if let Some(token) = self.tokens.get(target)
                    && let Some((name, _)) = syntax::command_at(self.source, token.span.start)
                {
                    let verified = progress.can_checkpoint()
                        && unshadowed
                        && certain
                        && !global_prefix
                        && control == "newif"
                        && token.span.start == skip(self.source, end)
                        && token.control(self.source) == Some((name, token.span.end))
                        && syntax::command_at(self.source, token.span.start)
                            == Some((name, token.span.end))
                        && syntax::switch_name(name)
                        && !bindings.contains_key(name)
                        && !syntax::is_condition_command(name, config)
                        && !config.syntax.commands.contains_key(name)
                        && !config.syntax.environment_aliases.contains_key(name)
                        && !config
                            .protect
                            .commands
                            .iter()
                            .any(|entry| entry == name || entry == control);
                    assign(
                        &mut bindings,
                        &mut scopes,
                        name,
                        Binding {
                            site: BindingSite::Unknown,
                            replacement: if verified {
                                Replacement::DeclaredCondition
                            } else {
                                Replacement::Unknown
                            },
                            candidate: false,
                            signature: None,
                            condition: Some("iftrue".into()),
                            literal_arguments: false,
                            literal_slots: 0,
                            stored_slots: 0,
                            math_signature: None,
                            global: false,
                        },
                        false,
                    );
                    if progress.can_checkpoint() {
                        ExportCheckpoint::advance(
                            self.source,
                            &mut frontier,
                            &(start..token.span.end),
                            &mut progress,
                        );
                    }
                    pos = target + 1;
                    continue;
                }
            }
            let configured_condition = config
                .syntax
                .conditions
                .iter()
                .any(|condition| condition == name);
            if let Some(reader) = current_binding.and_then(|binding| binding.condition.as_deref()) {
                if matches!(reader, "else" | "or") {
                    if let Some((_, branches, branch_start)) = conditions.last_mut() {
                        branches.push(*branch_start..start);
                        *branch_start = end;
                    }
                    pos += 1;
                    continue;
                }
                if reader == "fi" {
                    if let Some((at, mut branches, branch_start)) = conditions.pop() {
                        join_conditional_data(
                            self.source,
                            at,
                            &branches,
                            &mut conditional_proofs,
                            &mut bindings,
                            track_sites,
                        );
                        if !indexed {
                            branches.push(branch_start..start);
                            self.semantic.conditionals.push(Conditional {
                                span: at..end,
                                branches,
                            });
                        }
                    }
                    pos += 1;
                    continue;
                }
            }
            let operand_slots = current_binding.map_or(0, |binding| {
                if binding.literal_arguments {
                    u16::MAX
                } else if configured_rule.is_some() {
                    binding.stored_slots
                } else {
                    binding.literal_slots
                }
            });
            if operand_slots != 0
                && let Some(arguments) =
                    current_binding.and_then(|binding| binding.signature.as_ref())
            {
                let cursor = end
                    - usize::from(
                        control.len() > 1 && control.ends_with('*') && constructed.is_none(),
                    );
                let ranges = if let Some(shape) = &arguments.signature {
                    syntax::xparse::Signature::parse(shape).and_then(|signature| {
                        signature.masked_ranges(self.source, cursor, operand_slots)
                    })
                } else if operand_slots == u16::MAX {
                    invocation_arguments(self.source, cursor, arguments)
                } else {
                    None
                };
                if let Some(ranges) = ranges {
                    for range in ranges {
                        pending_operands.insert(range.start, range.end);
                        if !definitions_only {
                            self.semantic.stored_arguments.push(range.clone());
                            self.semantic.protected.push(range);
                        }
                    }
                } else {
                    if progress.can_checkpoint() {
                        progress.reject(start, "pending-operand");
                    }
                    progress.suspend(start, "operand");
                }
            }
            if configured_condition
                || current_binding.map_or_else(
                    || syntax::is_condition_command(name, config),
                    |binding| binding.condition.is_some(),
                )
            {
                let reader = current_binding
                    .and_then(|binding| binding.condition.as_deref())
                    .unwrap_or(control);
                let operand_end = syntax::test_operand_end(self.source, reader, end)
                    .unwrap_or_else(|| {
                        if matches!(
                            reader,
                            "ifx"
                                | "ifdefined"
                                | "ifcsname"
                                | "ifprimitive"
                                | "ifnum"
                                | "ifdim"
                                | "ifodd"
                                | "ifcase"
                                | "ifcat"
                                | "if"
                        ) || reader.starts_with("if_")
                        {
                            progress.suspend(start, "condition");
                        }
                        end
                    });
                if progress.can_checkpoint()
                    && (declared_condition
                        || unshadowed
                            && (operand_end > end
                                || control == name
                                    && (matches!(name, "iftrue" | "iffalse")
                                        || syntax::builtin_condition_command(name)
                                            && !syntax::context_builtin_command(name))))
                {
                    ExportCheckpoint::advance(
                        self.source,
                        &mut frontier,
                        &(start..operand_end),
                        &mut progress,
                    );
                }
                if !definitions_only && reader != control && operand_end > end {
                    self.semantic.protected.push(end..operand_end);
                }
                conditions.push((start, Vec::new(), operand_end));
                if !definitions_only {
                    let origin = if configured_condition {
                        RuleOrigin::Configuration
                    } else if current_binding.is_some() {
                        RuleOrigin::Source
                    } else {
                        RuleOrigin::Builtin
                    };
                    self.semantic.rules.push(SyntaxRule {
                        name: name.to_owned(),
                        meaning: RuleMeaning::Condition,
                        origin,
                        span: Some(start..end),
                    });
                }
                pos = token_after_read(self.tokens, pos, operand_end);
                continue;
            }
            if progress.can_checkpoint()
                && unshadowed
                && control == name
                && matches!(name, "else" | "or" | "fi")
            {
                ExportCheckpoint::advance(self.source, &mut frontier, &token.span, &mut progress);
            }
            if matches!(name, "else" | "or") {
                if let Some((_, branches, branch_start)) = conditions.last_mut() {
                    branches.push(*branch_start..start);
                    *branch_start = end;
                }
                pos += 1;
                continue;
            }
            if name == "fi" {
                if let Some((at, mut branches, branch_start)) = conditions.pop() {
                    join_conditional_data(
                        self.source,
                        at,
                        &branches,
                        &mut conditional_proofs,
                        &mut bindings,
                        track_sites,
                    );
                    if !indexed {
                        branches.push(branch_start..start);
                        self.semantic.conditionals.push(Conditional {
                            span: at..end,
                            branches,
                        });
                    }
                }
                pos += 1;
                continue;
            }
            let replacement = current_binding
                .map(|binding| &binding.replacement)
                .or_else(|| {
                    (name == "Vbreak" && self.semantic.context.at(start).has_package("altverse"))
                        .then_some(&Replacement::RestartArgument)
                });
            if replacement.is_some_and(Replacement::is_restart) {
                progress.suspend(start, "restart");
            }
            let labeled_end = if matches!(replacement, Some(Replacement::LabeledEquation))
                && certain
                && control == name
                && constructed.is_none()
                && configured_rule.is_none()
            {
                labeled_equation_end(self.source, end, name, config, &bindings)
            } else {
                None
            };
            if matches!(replacement, Some(Replacement::GroupBegin)) {
                if !definitions_only {
                    self.semantic.group_openers.insert(start, ());
                }
                scopes.push(BindingScope {
                    start,
                    ..Default::default()
                });
            } else if matches!(replacement, Some(Replacement::InlineMathShift)) {
                if !definitions_only {
                    self.semantic.inline_math_shifts.insert(start, ());
                }
            } else if let Some(restart) = replacement.filter(|r| r.is_restart())
                && certain
                && control == name
                && configured_rule.is_none()
                && !config.protect.commands.iter().any(|entry| entry == name)
                && let Some(scope) = scopes.last()
                && let Some(top) = scope.environment.as_deref()
                && self.semantic.context.at(start).environment() == Some(top)
                && let Some(finish) =
                    restart.restart_end(self.source, end, top, config, |key, outer| {
                        if outer && let Some(saved) = scope.previous.get(key) {
                            return saved.as_ref().map(|b| &b.replacement);
                        }
                        bindings.get(key).map(|b| &b.replacement)
                    })
            {
                let fresh = BindingScope::environment(top, scope.start);
                restore_scope(&mut bindings, &mut scopes);
                scopes.push(fresh);
                pos = token_after_read(self.tokens, pos, finish);
                continue;
            } else if current_binding.is_some()
                && let Some(alias) = labeled_end
                    .map(|_| EnvironmentAlias {
                        environment: "equation".into(),
                        begin: true,
                    })
                    .or_else(|| resolve(name, &bindings))
            {
                let end = labeled_end.unwrap_or(end);
                if labeled_end.is_some() && !definitions_only {
                    self.semantic.explicit_wrapper_ends.insert(start, end);
                }
                if alias.begin
                    && !definitions_only
                    && certain
                    && matches!(replacement, Some(Replacement::Boundary(_)))
                    && let Some(binding) =
                        bindings.get(&format!("environment:{}", alias.environment))
                    && matches!(binding.replacement, Replacement::StandardTheorem)
                    && let Some(signature) = &binding.signature
                    && !bindings.contains_key(&alias.environment)
                    && !bindings.contains_key(&format!("end{}", alias.environment))
                {
                    self.semantic
                        .environment_arguments
                        .insert(start, (signature.clone(), true));
                    self.semantic.environment_header_starts.insert(end, start);
                }
                self.semantic
                    .context
                    .observe_environment(&alias.environment, alias.begin, end);
                if alias.begin {
                    scopes.push(BindingScope::environment(&alias.environment, start));
                } else {
                    if !definitions_only
                        && matches!(replacement, Some(Replacement::SpacedEnd(_)))
                        && config.syntax.list_environments.contains(&alias.environment)
                        && let Some(scope) = scopes.last()
                        && scope.environment.as_ref() == Some(&alias.environment)
                    {
                        self.semantic.spaced_list_openers.insert(scope.start, ());
                    }
                    restore_scope(&mut bindings, &mut scopes);
                }
                if !definitions_only {
                    self.semantic.boundaries.insert(start, alias.clone());
                    self.semantic.rules.push(SyntaxRule {
                        name: name.to_owned(),
                        meaning: RuleMeaning::Environment(alias),
                        origin: RuleOrigin::Source,
                        span: Some(start..end),
                    });
                }
            } else if record_invocations
                && (replacement.is_some_and(Replacement::is_restart)
                    || current_binding.is_some_and(|binding| {
                        if !binding.candidate {
                            return false;
                        }
                        let resolved = match &binding.replacement {
                            Replacement::NeutralWrapper | Replacement::FlatWrapper => {
                                binding.signature.as_ref().is_some_and(|signature| {
                                    let expanded = pos.checked_sub(1).is_some_and(|index| {
                                        self.tokens.at(index).control(self.source)
                                            == Some(("expandafter", start))
                                    }) && !bindings.contains_key("expandafter");
                                    let argument_start = if expanded {
                                        expanded_text_group(self.source, end, &bindings)
                                            .unwrap_or(end)
                                    } else {
                                        end
                                    };
                                    neutral_wrapper_arguments(
                                        self.source,
                                        argument_start,
                                        signature,
                                        config,
                                        &bindings,
                                        binding,
                                    )
                                })
                            }
                            Replacement::NamedWrapper(proof) => {
                                control == name
                                    && constructed.is_none()
                                    && proof.accepts(
                                        self.source,
                                        end,
                                        config,
                                        &bindings,
                                        &self.semantic.context.at(start),
                                    )
                            }
                            Replacement::ConstructedWrapper { body, default } => {
                                neutral_constructed_wrapper(
                                    body,
                                    default.as_deref(),
                                    self.source,
                                    end,
                                    binding.signature.as_ref(),
                                    config,
                                    &bindings,
                                )
                            }
                            _ => false,
                        };
                        !resolved
                    }))
            {
                if warned_aliases.insert(name) {
                    self.diagnostics.push(Diagnostic {
                        severity: Severity::Warning,
                        message: format!(
                            "Cannot safely resolve environment alias \\{name}; \
                            the following source is preserved"
                        ),
                        span: start..end,
                    });
                }
                if self.semantic.opaque.is_empty()
                    || replacement.is_some_and(Replacement::is_restart)
                        && unresolved_alias_suffix.is_none()
                {
                    unresolved_alias_suffix = Some(self.semantic.opaque.len());
                    // A retained suffix also contains the closing tokens of
                    // its enclosing scopes. Keep their openers with them.
                    let from = scopes.get(1).map_or(start, |scope| scope.start);
                    self.semantic.opaque.push(from..self.source.len());
                }
            } else if record_invocations
                && seen_builtins.insert(name)
                && let Some(rule) = crate::packages::commands::builtin_command_rule(name)
            {
                self.semantic.builtin_first.insert(name.to_owned(), start);
                self.semantic.rules.push(SyntaxRule {
                    name: name.to_owned(),
                    meaning: RuleMeaning::Arguments(EnvironmentArguments {
                        arguments: rule.arguments.unwrap_or(0),
                        optional_arguments: rule.optional_arguments,
                        signature: rule.signature.clone(),
                    }),
                    origin: RuleOrigin::Builtin,
                    span: None,
                });
            }
            let available = |key: &str| {
                !bindings.contains_key(key)
                    && !config.syntax.commands.contains_key(key)
                    && !config.syntax.conditions.iter().any(|item| item == key)
                    && !config.protect.commands.iter().any(|item| item == key)
            };
            let literal_prefix = indexed
                && control == "expandafter"
                && constructed.is_none()
                && !in_branch
                && !global_prefix
                && progress.can_checkpoint()
                && available(control);
            let operand_limit = std::cell::LazyCell::new(|| {
                if literal_prefix {
                    return ExportCheckpoint::literal_definition_limit(
                        self.source,
                        end,
                        tokens,
                        pos + 1,
                        available,
                    );
                }
                register
                    .filter(|_| unshadowed)
                    .map(|(_, finish)| finish)
                    .or_else(|| ExportCheckpoint::operand_limit(self.source, name, end))
            });
            if (indexed || capture_definitions && progress.can_checkpoint())
                && (syntax::project_export_reader(name)
                    || matches!(
                        name,
                        "begin" | "end" | "newlength" | "protected@edef" | "protected@xdef"
                    )
                    || syntax::fixed_command_factory_signature(name).is_some()
                    || crate::expl3_semantics::definition_variant(name).is_some())
                && !ExportCheckpoint::settled_read(self.source, start, name, end, || {
                    operand_limit.is_some()
                })
            {
                if indexed
                    && unshadowed
                    && constructed.is_none()
                    && control == name
                    && syntax::classic_command_definition(name)
                    && !config.syntax.conditions.iter().any(|item| item == name)
                    && !config.protect.commands.iter().any(|item| item == name)
                    && let Some(limit) = ExportCheckpoint::unbraced_replacement_end(
                        self.source,
                        end,
                        tokens,
                        pos + 1,
                        available,
                    )
                {
                    required_end = required_end.max(limit);
                    progress.reject(start, "unbraced-replacement");
                } else {
                    progress.suspend(start, "unsettled-reader");
                }
            }
            if capture_definitions && progress.can_checkpoint() {
                match syntax::primitive_data(self.source, name, end) {
                    syntax::PrimitiveData::Pending => progress.suspend(start, "primitive-operand"),
                    syntax::PrimitiveData::Complete(limit) => {
                        required_end = required_end.max(limit);
                    }
                    syntax::PrimitiveData::Ordinary => (),
                }
            }
            if progress.can_checkpoint() || capture && progress.pending.is_none() {
                if let Some(limit) = *operand_limit {
                    required_end = required_end.max(limit);
                    if progress.can_checkpoint() {
                        ExportCheckpoint::advance(
                            self.source,
                            &mut frontier,
                            &token.span,
                            &mut progress,
                        );
                    }
                } else if progress.can_checkpoint() {
                    progress.reject(start, "unsettled-control");
                }
            }
            pos = if constructed.is_some() {
                token_after_read(self.tokens, pos, end)
            } else {
                pos + 1
            };
        }
        schedule.flush();
        let consumed = pos
            .checked_sub(1)
            .and_then(|last| self.tokens.get(last))
            .map_or(start, |token| token.span.end.max(start));
        let already_saved = continuation
            .as_ref()
            .and_then(|journal| journal.checkpoints.as_ref())
            .is_some_and(|saved| saved.end == consumed);
        let definition_boundary = capture_definitions
            && progress.can_checkpoint()
            && frontier == consumed
            && consumed > 0
            && consumed <= definition_barrier
            && conditions.is_empty()
            && self.source.as_bytes().get(consumed - 1) == Some(&b'}');
        if (definition_boundary || capture && !already_saved && progress.stopped)
            && progress.pending.is_none()
            && !global_prefix
            && branch_windows.drained()
            && pending_operands.is_empty()
            && conditional_proofs.is_empty()
            && foreach_variables.values().all(|end| *end <= consumed)
            && unresolved_alias_suffix.is_none()
            && self.diagnostics.is_empty()
            && (consumed >= required_end
                || capture
                    && !capture_definitions
                    && required_end < self.source.len()
                    && tokens
                        .get(pos)
                        .is_some_and(|token| token.span.start >= consumed))
        {
            if !capture_definitions {
                self.export_bindings(&bindings);
            }
            progress.verified_execution = progress.can_checkpoint() && frontier == consumed;
            progress.execution = Some(Box::new(ExportExecution {
                bindings,
                scopes,
                conditions,
                conditional_proofs,
                unconditional_document,
                context: if consumed < required_end.max(validated_end) {
                    self.semantic.context.clone()
                } else if capture_definitions {
                    std::mem::take(&mut self.semantic.context).into_forward_snapshot()
                } else {
                    self.semantic.context.forward_snapshot()
                },
                document_class: self.semantic.document_class.take(),
            }));
        } else {
            self.finish_bindings(&bindings, purpose);
        }
        progress.read_through = required_end.max(validated_end);
        progress.end = consumed;
        progress
    }

    fn finish_bindings(&mut self, bindings: &HashMap<String, Binding>, purpose: IndexPurpose<'_>) {
        if matches!(
            purpose,
            IndexPurpose::Definitions { .. }
                | IndexPurpose::SegmentScopes
                | IndexPurpose::TranslationPrefix(_)
        ) {
            return;
        }

        if matches!(purpose, IndexPurpose::Document | IndexPurpose::Formatting) {
            self.register_bindings(bindings);
        }
        if matches!(purpose, IndexPurpose::Formatting) {
            return;
        }
        self.export_bindings(bindings);
    }

    fn export_bindings(&mut self, bindings: &HashMap<String, Binding>) {
        for (name, binding) in bindings {
            if let Some(letter) = name.strip_prefix("column:") {
                let declaration = match &binding.replacement {
                    Replacement::Column(body) => Some(body.clone()),
                    _ => None,
                };
                self.semantic
                    .exported_columns
                    .insert(letter.to_owned(), declaration);
                continue;
            }
            if let Some(environment) = name.strip_prefix("environment:") {
                if let Replacement::VerbatimEnvironment(terminator) = binding.replacement {
                    self.semantic
                        .exported_verbatim
                        .insert(environment.to_owned(), Some(terminator));
                    continue;
                }
                self.semantic
                    .exported_environments
                    .insert(environment.to_owned(), binding.signature.clone());
                continue;
            }
            // Keep command and environment names distinct in the reader
            // history. A literal environment name cannot contain an escape.
            if matches!(binding.replacement, Replacement::VerbatimStart) {
                self.semantic.exported_verbatim.insert(
                    format!(r"\{name}"),
                    Some(crate::config::VerbatimTerminator::AnyPosition),
                );
            }
            self.semantic.exported_commands.insert(
                name.clone(),
                crate::config::ImportedCommand {
                    arguments: binding.signature.clone(),
                    literal_arguments: binding.literal_arguments,
                    literal_slots: binding.literal_slots & !binding.stored_slots,
                    neutral_environment_wrapper: matches!(
                        binding.replacement,
                        Replacement::NeutralWrapper | Replacement::FlatWrapper
                    ),
                    composable_environment_wrapper: matches!(
                        binding.replacement,
                        Replacement::NeutralWrapper
                    ),
                    global: binding.global,
                },
            );
            if let Replacement::Boundary(alias) | Replacement::SpacedEnd(alias) =
                &binding.replacement
            {
                self.semantic.exported.insert(name.clone(), alias.clone());
            } else if binding.candidate
                || matches!(&binding.replacement,
                Replacement::Forward(target) if resolved_alias(target, bindings).is_some())
            {
                self.semantic.exported_unknown.insert(name.clone());
            }
        }
    }

    fn register_bindings(&mut self, bindings: &HashMap<String, Binding>) {
        // Every provider produces the same rule shape and enters the same
        // precedence resolver. Source scope has settled before export.
        for rule in self
            .semantic
            .rules
            .iter()
            .filter(|r| r.origin != RuleOrigin::Source)
        {
            register(&mut self.semantic.registry, rule.clone());
        }
        for (name, binding) in bindings {
            if name.starts_with("environment:") {
                continue;
            }
            let meaning = binding_meaning(name, binding, bindings).into();
            register(
                &mut self.semantic.registry,
                SyntaxRule {
                    name: name.clone(),
                    meaning,
                    origin: RuleOrigin::Source,
                    span: None,
                },
            );
        }
    }
}

fn starts_verbatim(name: &str, bindings: &impl Lookup) -> bool {
    bindings
        .get(name)
        .map_or(name == "verbatim@start", |binding| {
            matches!(binding.replacement, Replacement::VerbatimStart)
        })
}

fn forwarded_literal_signature(body: &str, bindings: &impl Lookup) -> Option<EnvironmentArguments> {
    let (target, after) = syntax::command_at(body, skip(body, 0))?;
    let signature = if let Some(binding) = bindings.get(target) {
        if !binding.literal_arguments {
            return None;
        }
        binding.signature.as_ref()?.signature.as_deref()?
    } else {
        if !crate::packages::commands::is_metadata_command(target) {
            return None;
        }
        crate::packages::command_signature(body, target, after)?
    };
    if !signature.bytes().all(|slot| slot == b'm') {
        return None;
    }
    let mut cursor = skip(body, after);
    let mut remaining = signature.len();
    while body.as_bytes().get(cursor) == Some(&b'{') {
        remaining = remaining.checked_sub(1)?;
        cursor = skip(body, syntax::balanced_end(body, cursor, b'{', b'}')?);
    }
    (cursor == body.len() && remaining > 0).then(|| EnvironmentArguments {
        arguments: remaining,
        signature: Some("m".repeat(remaining)),
        ..Default::default()
    })
}

fn binding_meaning<'a>(
    name: &str,
    binding: &'a Binding,
    bindings: &'a HashMap<String, Binding>,
) -> MeaningRef<'a> {
    if binding.condition.is_some() {
        MeaningRef::Condition
    } else {
        binding
            .signature
            .as_ref()
            .map(MeaningRef::from)
            .or_else(|| resolved_alias(name, bindings).map(MeaningRef::Environment))
            .unwrap_or(MeaningRef::Unknown)
    }
}

fn invocation_arguments(
    source: &str,
    end: usize,
    arguments: &EnvironmentArguments,
) -> Option<Vec<Range<usize>>> {
    if let Some(shape) = arguments
        .signature
        .as_deref()
        .filter(|s| syntax::xparse::extended(s))
    {
        let signature = syntax::xparse::Signature::parse(shape)?;
        let cursor = signature.invocation_cursor(source, end);
        return signature.ranges(source, cursor..source.len());
    }
    Some(crate::layout::signature_argument_ranges(
        source,
        end..source.len(),
        arguments.slots(),
    ))
}

/// A source wrapper can forward opaque data without making it executable.
/// Prove every parameter occurrence belongs to an established data argument;
/// one use outside such a prefix leaves the invocation available to TeX
/// parsing.
pub(crate) fn parameters_are_stored(body: &str) -> bool {
    parameter_usage(body, &HashMap::new(), None).only_in_data()
}

pub(crate) fn reader_parameter_usage(
    body: &str,
    context: &crate::packages::context::InvocationContext<'_>,
) -> ParameterUsage {
    parameter_usage(body, &HashMap::new(), Some(context))
}

#[derive(Default)]
pub(crate) struct ParameterUsage {
    stored: u16,
    used: u16,
    referenced: u16,
}

impl ParameterUsage {
    pub(crate) const fn only_in_data(&self) -> bool {
        self.stored != 0 && self.used == 0
    }

    pub(crate) fn literal_slots(&self, command: &str, signature: Option<&str>, body: &str) -> u16 {
        self.stored_slots() | discarded_slots(command, signature, body, || self.referenced)
    }

    const fn stored_slots(&self) -> u16 {
        if self.used & UNNUMBERED_PARAMETER != 0 {
            0
        } else {
            self.stored & !self.used & 0x1ff
        }
    }
}

const UNNUMBERED_PARAMETER: u16 = 1 << 9;

fn discarded_slots(
    command: &str,
    signature: Option<&str>,
    body: &str,
    references: impl FnOnce() -> u16,
) -> u16 {
    if !(matches!(command, "def" | "gdef") || syntax::classic_command_definition(command)) {
        return 0;
    }
    let Some(shape) = signature.filter(|shape| {
        !shape.is_empty()
            && shape.len() <= 9
            && shape
                .strip_prefix('o')
                .unwrap_or(shape)
                .bytes()
                .all(|slot| slot == b'm')
    }) else {
        return 0;
    };
    if body.contains("^^") || body.contains("##") {
        return 0;
    }
    let declared = (1 << shape.len()) - 1;
    if !body.contains('#') {
        return declared;
    }
    let used_slots = references();
    if used_slots & !declared == 0 {
        declared & !used_slots
    } else {
        0
    }
}

fn parameter_bits(body: &str, range: Range<usize>) -> u16 {
    let bytes = body.as_bytes();
    memchr::memchr_iter(b'#', &bytes[range.clone()]).fold(0, |mask, at| {
        mask | match bytes.get(range.start + at + 1) {
            Some(digit @ b'1'..=b'9') => 1 << (digit - b'1'),
            _ => UNNUMBERED_PARAMETER,
        }
    })
}

// Keep separate bitsets for uses inside data and uses in executed text.
// All nine argument slots share the same token scan.
fn parameter_usage(
    body: &str,
    bindings: &impl Lookup,
    context: Option<&crate::packages::context::InvocationContext<'_>>,
) -> ParameterUsage {
    if !body.contains('#') {
        return ParameterUsage::default();
    }
    let mut cursor = 0;
    let mut stored = 0;
    let mut used = 0;
    let mut referenced = 0;
    for token in SourceTokens::new(body, &[]) {
        if token.kind == SourceTokenKind::Text {
            let bits = parameter_bits(body, token.span.clone());
            referenced |= bits;
            if token.span.start >= cursor {
                used |= bits;
            }
            continue;
        }
        if token.span.start < cursor || token.kind == SourceTokenKind::Comment {
            continue;
        }
        if let Some((name, end)) = token.control(body) {
            let finish = match name {
                // A wrapper forwards already-tokenized arguments to url.sty's
                // path reader. With TikZ present the binding can change at use.
                "path"
                    if !bindings.contains_key(name)
                        && context.is_some_and(|context| bindings.path_literal(context)) =>
                {
                    syntax::balanced_end(body, skip(body, end), b'{', b'}')
                }
                "scantokens" => syntax::balanced_end(body, skip(body, end), b'{', b'}'),
                // TeX reads this parameter for its character code.
                "catcode" => {
                    let at = skip(body, end);
                    body.as_bytes()
                        .get(at..at + 3)
                        .filter(|operand| matches!(*operand, [b'`', b'#', b'1'..=b'9']))
                        .map(|_| at + 3)
                }
                _ => None,
            }
            .or_else(|| syntax::delayed_data_end(body, name, end))
            .or_else(|| syntax::primitive_data_end(body, name, end))
            .or_else(|| syntax::test_operand_end(body, name, end))
            .or_else(|| syntax::let_declaration_end(body, name, end))
            .or_else(|| context.and_then(|context| bindings.data_end(body, name, end, context)))
            .or_else(|| {
                syntax::message_data_arguments(body, name, end)
                    .and_then(|arguments| arguments.last().map(|argument| argument.end))
            })
            .or_else(|| {
                if let Some(binding) = bindings.get(name) {
                    if !binding.literal_arguments && binding.stored_slots != 0 {
                        let shape = binding.signature.as_ref()?.signature.as_deref()?;
                        let signature = syntax::xparse::Signature::parse(shape)?;
                        let cursor = end - usize::from(name.len() > 1 && name.ends_with('*'));
                        return signature
                            .slot_ranges(body, cursor..body.len())?
                            .iter()
                            .take_while(|argument| binding.stored_slots & (1 << argument.slot) != 0)
                            .last()
                            .map(|argument| argument.range.end);
                    }
                    binding
                        .literal_arguments
                        .then_some(binding.signature.as_ref())
                        .flatten()
                        .and_then(|signature| invocation_arguments(body, end, signature))
                        .and_then(|arguments| arguments.last().map(|argument| argument.end))
                } else {
                    crate::packages::commands::is_recording_command(name)
                        .then(|| crate::packages::command_data_end(body, name, end))
                        .flatten()
                }
            })
            .or_else(|| {
                crate::expl3_semantics::stored_arguments(body, name, end)
                    .map(|argument| argument.end)
            });
            if let Some(finish) = finish {
                stored |= parameter_bits(body, end..finish);
                cursor = finish;
            }
        } else {
            used |= parameter_bits(body, token.span);
        }
    }
    ParameterUsage {
        stored,
        used,
        referenced,
    }
}

fn register(registry: &mut HashMap<String, SyntaxRule>, rule: SyntaxRule) {
    let priority = |origin| match origin {
        RuleOrigin::Builtin => 0,
        RuleOrigin::Source => 1,
        RuleOrigin::Configuration => 2,
    };
    if registry
        .get(&rule.name)
        .is_none_or(|old| priority(old.origin) <= priority(rule.origin))
    {
        registry.insert(rule.name.clone(), rule);
    }
}

fn located_error(source: &str, error: &crate::FormatError) -> Diagnostic {
    let mut at = error.byte_offset().unwrap_or(0).min(source.len());
    let message = match error {
        crate::FormatError::StructuralMismatch { opener, .. } => {
            let opening = crate::format_error::source_location(source, *opener);
            format!("{error}\n  opened at {opening}")
        }
        _ => error.to_string(),
    };
    while !source.is_char_boundary(at) {
        at -= 1;
    }
    let end = source[at..]
        .chars()
        .next()
        .map_or(at, |c| at + c.len_utf8());
    Diagnostic {
        severity: Severity::Error,
        message,
        span: at..end,
    }
}

fn restore_scope(bindings: &mut HashMap<String, Binding>, scopes: &mut Vec<BindingScope>) {
    if scopes.len() > 1
        && let Some(scope) = scopes.pop()
    {
        for (name, previous) in scope.previous {
            if let Some(previous) = previous {
                bindings.insert(name, previous);
            } else {
                bindings.remove(&name);
            }
        }
    }
}

fn assign(
    bindings: &mut HashMap<String, Binding>,
    scopes: &mut [BindingScope],
    name: &str,
    mut binding: Binding,
    global: bool,
) {
    binding.global = global;
    if global {
        for scope in scopes.iter_mut().skip(1) {
            scope.previous.remove(name);
        }
    } else if let [_, .., local] = scopes {
        local
            .previous
            .entry(name.into())
            .or_insert_with(|| bindings.get(name).cloned());
    }
    bindings.insert(name.into(), binding);
}

fn labeled_equation_end(
    source: &str,
    end: usize,
    name: &str,
    config: &Config,
    bindings: &HashMap<String, Binding>,
) -> Option<usize> {
    if ["label", "begin", "equation", "endequation"]
        .into_iter()
        .any(|key| {
            bindings.contains_key(key)
                || config.syntax.commands.contains_key(key)
                || config.syntax.environment_aliases.contains_key(key)
                || config.protect.commands.iter().any(|entry| entry == key)
        })
        || bindings.contains_key("environment:equation")
        || config.syntax.environment_arguments.contains_key("equation")
        || config.protect.commands.iter().any(|entry| entry == name)
        || config
            .protect
            .environments
            .iter()
            .chain(&config.protect.file_contents)
            .any(|env| env == "equation")
    {
        return None;
    }
    let open = source.len() - source[end..].trim_start_matches([' ', '\t']).len();
    let close = syntax::balanced_end(source, open, b'{', b'}')?;
    source[open + 1..close - 1]
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b" .:_+-*".contains(&byte))
        .then_some(close)
}

fn resolve(name: &str, bindings: &impl Lookup) -> Option<EnvironmentAlias> {
    resolved_alias(name, bindings).cloned()
}

fn resolved_alias<'a>(name: &str, bindings: &'a impl Lookup) -> Option<&'a EnvironmentAlias> {
    resolve_with(name, |key| {
        bindings.get(key).map(|binding| &binding.replacement)
    })
}

fn resolve_with<'a>(
    name: &str,
    lookup: impl Fn(&str) -> Option<&'a Replacement>,
) -> Option<&'a EnvironmentAlias> {
    let mut slow = name;
    let mut fast = name;
    loop {
        slow = match lookup(slow)? {
            Replacement::Boundary(alias) | Replacement::SpacedEnd(alias) => return Some(alias),
            Replacement::Forward(target) => target,
            _ => return None,
        };
        // Two cursors detect a cycle in work proportional to the chain length,
        // including short cycles in a file with many unrelated declarations.
        for _ in 0..2 {
            fast = match lookup(fast)? {
                Replacement::Boundary(alias) | Replacement::SpacedEnd(alias) => return Some(alias),
                Replacement::Forward(target) => target,
                _ => return None,
            };
        }
        if slow == fast {
            return None;
        }
    }
}

fn references_environment_candidate(body: &str, bindings: &impl Lookup) -> bool {
    let mut tokens = SourceTokens::new(body, &[]);
    while let Some(token) = tokens.next() {
        let Some((name, end)) = token.control(body) else {
            continue;
        };
        if let Some(finish) = syntax::primitive_data_end(body, name, end)
            .or_else(|| syntax::delayed_data_end(body, name, end))
            .or_else(|| syntax::let_declaration_end(body, name, end))
            .or_else(|| crate::packages::command_data_end(body, name, end))
        {
            tokens.position = finish;
        } else if bindings.get(name).is_some_and(|binding| binding.candidate) {
            return true;
        }
    }
    false
}

fn parameter_restart_body(body: &str) -> bool {
    if !body.contains("{#1}") || !body.contains(r"\newpage") {
        return false;
    }
    let mut cursor = skip(body, 0);
    for control in ["end", "newpage", "begin"] {
        let Some((name, end)) = syntax::command_at(body, cursor) else {
            return false;
        };
        if name != control {
            return false;
        }
        cursor = skip(body, end);
        if control != "newpage" {
            if !body[cursor..].starts_with("{#1}") {
                return false;
            }
            cursor = skip(body, cursor + 4);
        }
    }
    cursor == body.len()
}

impl Replacement {
    pub(crate) fn reader_restart(shape: &str, body: &str) -> Option<Self> {
        if shape == "m" && parameter_restart_body(body) {
            Some(Self::RestartArgument)
        } else if shape.is_empty() {
            let body = body[skip(body, 0)..].trim_end();
            let (first, end) = syntax::command_at(body, 0)?;
            if skip(body, end) == body.len() {
                return Some(Self::Forward(first.into()));
            }
            layout_environment_wrapper(body)
        } else {
            None
        }
    }

    const fn is_restart(&self) -> bool {
        matches!(
            self,
            Self::RestartArgument | Self::RestartEnvironment(_) | Self::RestartVia { .. }
        )
    }

    pub(crate) fn restart_end<'a>(
        &self,
        source: &str,
        end: usize,
        top: &str,
        config: &Config,
        lookup: impl Fn(&str, bool) -> Option<&'a Self>,
    ) -> Option<usize> {
        let (environment, finish) = match self {
            Self::RestartArgument => {
                if !(paragraph_environment(top) || top == "verse") {
                    return None;
                }
                let open = skip(source, end);
                if source[end..open]
                    .lines()
                    .skip(1)
                    .any(|line| line.trim().is_empty())
                {
                    return None;
                }
                let rest = source[open..]
                    .strip_prefix('{')?
                    .strip_prefix(top)?
                    .strip_prefix('}')?;
                let environment_key = format!("environment:{top}");
                if config.syntax.environment_arguments.contains_key(top)
                    || config
                        .syntax
                        .inferred_environment_arguments
                        .contains_key(top)
                    || config
                        .protect
                        .environments
                        .iter()
                        .chain(&config.protect.file_contents)
                        .any(|env| env == top)
                    || lookup(&environment_key, false).is_some()
                    || lookup(&environment_key, true).is_some()
                {
                    return None;
                }
                (top, source.len() - rest.len())
            }
            Self::RestartEnvironment(env)
            | Self::RestartVia {
                environment: env, ..
            } => (env.as_str(), end),
            _ => return None,
        };
        let shadowed = |key: &str, outer| {
            config.syntax.commands.contains_key(key)
                || config.syntax.environment_aliases.contains_key(key)
                || config.protect.commands.iter().any(|entry| entry == key)
                || lookup(key, outer).is_some()
        };
        if environment != top
            || top == "document"
            || shadowed("end", false)
            || shadowed("begin", true)
            || shadowed(&format!("end{top}"), false)
            || shadowed(top, true)
            || matches!(self, Self::RestartArgument) && shadowed("newpage", true)
        {
            return None;
        }
        if let Self::RestartVia { opener, .. } = self {
            let alias = resolve_with(opener, |key| {
                (!config.syntax.commands.contains_key(key))
                    .then(|| lookup(key, true))
                    .flatten()
            })?;
            if !alias.begin || alias.environment != top {
                return None;
            }
        }
        Some(finish)
    }
}

fn replacement(body: &str) -> Replacement {
    let mut body = body[skip(body, 0)..].trim_end();
    if let Some(("noexpand", end)) = syntax::command_at(body, 0) {
        body = &body[skip(body, end)..];
    }
    if let Some(wrapper) = layout_environment_wrapper(body) {
        return wrapper;
    }
    let mut cursor = 0;
    let mut shifts = 0;
    let mut safe_math = true;
    while cursor < body.len() {
        cursor = skip(body, cursor);
        if cursor >= body.len() {
            break;
        }
        if let Some((name, end)) = syntax::command_at(body, cursor) {
            safe_math &= matches!(name, "hfill" | "relax" | "%" | "space" | "quad" | "qquad");
            cursor = end;
        } else {
            let is_shift = body.as_bytes()[cursor] == b'$';
            safe_math &= is_shift;
            shifts += usize::from(is_shift);
            cursor = body.ceil_char_boundary(cursor + 1);
        }
    }
    if safe_math && shifts == 1 {
        return Replacement::InlineMathShift;
    }
    let Some((name, end)) = syntax::command_at(body, 0) else {
        return Replacement::Unknown;
    };
    if matches!(name, "begingroup" | "group_begin:") {
        let mut cursor = end;
        let mut groups = 1usize;
        let mut safe = true;
        while cursor < body.len() {
            cursor = skip(body, cursor);
            if cursor == body.len() {
                break;
            }
            if let Some((name, end)) = syntax::command_at(body, cursor) {
                if let Some(finish) = syntax::primitive_data_end(body, name, end)
                    .or_else(|| syntax::delayed_data_end(body, name, end))
                    .or_else(|| syntax::let_declaration_end(body, name, end))
                {
                    cursor = finish;
                    continue;
                }
                if matches!(name, "begingroup" | "group_begin:") {
                    groups += 1;
                } else if matches!(name, "endgroup" | "group_end:") {
                    groups = groups.saturating_sub(1);
                } else if !matches!(name, "escapechar" | "relax" | "cC" | "cA" | "~") {
                    safe = false;
                }
                cursor = end;
            } else {
                cursor = body.ceil_char_boundary(cursor + 1);
            }
        }
        if safe && groups == 1 {
            return Replacement::GroupBegin;
        }
    }
    if matches!(name, "begin" | "end") {
        let start = skip(body, end);
        if let Some(finish) = syntax::balanced_end(body, start, b'{', b'}')
            && (skip(body, finish) == body.len()
                || name == "begin"
                    && syntax::balanced_end(body, skip(body, finish), b'[', b']')
                        .is_some_and(|end| skip(body, end) == body.len()))
        {
            let environment = body[start + 1..finish - 1].trim();
            if !environment.is_empty() && !environment.contains(['\\', '#', '{', '}', '%']) {
                return Replacement::Boundary(EnvironmentAlias {
                    environment: environment.into(),
                    begin: name == "begin",
                });
            }
        }
    } else if skip(body, end) == body.len() {
        return Replacement::Forward(name.into());
    }
    Replacement::Unknown
}

fn wrapped_environment(source: &str, declaration: &EnvironmentDeclaration) -> Option<String> {
    let [begin, end] = declaration.bodies.as_slice() else {
        return None;
    };
    let close = &source[end.clone()];
    let (inner, false, after) = syntax::env_at(close, skip(close, 0))? else {
        return None;
    };
    if skip(close, after) != close.len()
        || inner.is_empty()
        || inner.contains(['#', '\\', '{', '}', '%'])
    {
        return None;
    }
    let open = &source[begin.clone()];
    let mut tokens = SourceTokens::new(open, &[]);
    let mut found = false;
    while let Some(token) = tokens.next() {
        if token.kind == SourceTokenKind::OpenGroup {
            tokens.position = syntax::balanced_end(open, token.span.start, b'{', b'}')?;
        } else if token.kind == SourceTokenKind::Control {
            let (name, _) = syntax::command_at(open, token.span.start)?;
            if name == "begin" {
                if found || syntax::env_at(open, token.span.start)?.0 != inner {
                    return None;
                }
                found = true;
            } else if matches!(name, "end" | "begingroup" | "endgroup" | "else" | "fi")
                || name.starts_with("if")
            {
                return None;
            }
        }
    }
    found.then(|| inner.to_owned())
}

/// Layout-only commands may surround a literal boundary. A switch between
/// adjacent minipages ends one local scope and opens another at the same depth.
fn layout_environment_wrapper(body: &str) -> Option<Replacement> {
    let mut cursor = 0;
    let mut boundary = None;
    while skip(body, cursor) < body.len() {
        let at = skip(body, cursor);
        let (name, end) = syntax::command_at(body, at)?;
        cursor = end;
        if matches!(
            name,
            "bigskip" | "medskip" | "smallskip" | "noindent" | "par" | "hline"
        ) {
            continue;
        }
        let Some((environment, begin, end)) = syntax::env_after_command(body, name, end) else {
            if let Some(Replacement::Boundary(previous)) = boundary
                && !previous.begin
            {
                if matches!(name, "vspace" | "vspace*") {
                    let argument = skip(body, end);
                    let finish = syntax::balanced_end(body, argument, b'{', b'}')?;
                    let length = &body[argument..finish];
                    return (skip(body, finish) == body.len()
                        && crate::packages::tikz_diagrams::literal_dimension(length))
                    .then_some(Replacement::SpacedEnd(previous));
                }
                boundary = Some(Replacement::RestartVia {
                    environment: previous.environment,
                    opener: name.to_owned(),
                });
                continue;
            }
            return None;
        };
        if environment.is_empty()
            || !environment
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'*')
        {
            return None;
        }
        cursor = end;
        if begin && environment == "tabular" {
            let spec = skip(body, end);
            cursor = syntax::balanced_end(body, spec, b'{', b'}')?;
            let spec = &body[spec + 1..cursor - 1];
            if !SourceTokens::new(spec, &[]).all(|token| match token.control(spec) {
                Some((name, _)) => matches!(
                    name,
                    "tt" | "hangindent" | "linewidth" | "textwidth" | "columnwidth"
                ),
                None => spec[token.span].bytes().all(|b| {
                    b.is_ascii_alphanumeric() || b.is_ascii_whitespace() || b"{}|.".contains(&b)
                }),
            }) {
                return None;
            }
        }
        if begin && environment == "minipage" {
            cursor = syntax::arguments::signature_end(body, end, "ooom")?;
            let mut header = SourceTokens::new(&body[end..cursor], &[]);
            if header.any(|token| {
                token.kind == SourceTokenKind::Control
                    && !matches!(
                        token.control(&body[end..cursor]).map(|(name, _)| name),
                        Some(
                            "linewidth"
                                | "textwidth"
                                | "columnwidth"
                                | "hsize"
                                | "textheight"
                                | "baselineskip"
                        )
                    )
            }) {
                return None;
            }
        }
        boundary = Some(match boundary {
            None => Replacement::Boundary(EnvironmentAlias {
                environment: environment.into(),
                begin,
            }),
            Some(Replacement::Boundary(previous))
                if begin && !previous.begin && previous.environment == environment =>
            {
                Replacement::RestartEnvironment(environment.into())
            }
            _ => return None,
        });
    }
    boundary
}

fn normalize_equivalent_branches(body: &str) -> Option<String> {
    let mut normalized = String::new();
    let mut copied = 0;
    let mut cursor = 0;
    while cursor < body.len() {
        if body.as_bytes()[cursor] == b'%' {
            cursor = skip(body, cursor);
            continue;
        }
        if let Some((name, end)) = syntax::command_at(body, cursor) {
            if matches!(name, "IfBooleanTF" | "IfNoValueTF" | "IfValueTF") {
                let args =
                    crate::layout::signature_argument_ranges(body, end..body.len(), "mmm".bytes());
                if args.len() == 3 && args.iter().all(|arg| body.as_bytes()[arg.start] == b'{') {
                    let boundaries = |range: &Range<usize>| {
                        let mut events = Vec::new();
                        let text = &body[range.start + 1..range.end - 1];
                        for token in SourceTokens::new(text, &[]) {
                            if let Some((name, end)) = token.control(text)
                                && matches!(name, "begin" | "end")
                            {
                                let start = skip(text, end);
                                let finish = syntax::balanced_end(text, start, b'{', b'}')?;
                                let environment = &text[start + 1..finish - 1];
                                if environment.contains(['#', '\\']) {
                                    return None;
                                }
                                events.push((name.to_owned(), environment.to_owned()));
                            }
                        }
                        Some(events)
                    };
                    if let (Some(first), Some(second)) =
                        (boundaries(&args[1]), boundaries(&args[2]))
                        && !first.is_empty()
                        && first == second
                    {
                        normalized.push_str(&body[copied..cursor]);
                        normalized.push_str(&body[args[1].start + 1..args[1].end - 1]);
                        copied = args[2].end;
                        cursor = copied;
                        continue;
                    }
                }
            }
            cursor = end;
        } else {
            cursor = body.ceil_char_boundary(cursor + 1);
        }
    }
    if copied > 0 {
        normalized.push_str(&body[copied..]);
        return Some(normalized);
    }
    None
}

/// A complete static wrapper leaves the caller's environment stack untouched.
/// Conditional branches must each restore their entry stack. Parameters can
/// stand for neutral arguments only after each invocation proves those
/// operands;
/// dynamic names prevent that proof and delayed declarations remain data.
#[expect(
    clippy::too_many_lines,
    reason = "The environment effect follows a single ordered walk over the body."
)]
fn body_has_environment_effect(
    body: &str,
    config: &Config,
    neutral_parameters: bool,
    complete: bool,
) -> bool {
    if let Some(normalized) = normalize_equivalent_branches(body) {
        return body_has_environment_effect(&normalized, config, neutral_parameters, complete);
    }
    if !complete && !body.contains("\\begin") && !body.contains("\\end") {
        return false;
    }
    let mut tokens = SourceTokens::new(body, &[]);
    let mut environments = Vec::new();
    let mut conditions = Vec::new();
    let mut seen_boundary = false;
    let mut uncertain = false;
    let mut invalid_condition = false;
    let mut loops = Vec::new();
    while let Some(token) = tokens.next() {
        if !neutral_parameters
            && token.kind == SourceTokenKind::Text
            && body[token.span.clone()].contains('#')
        {
            uncertain = true;
        }
        let Some((name, end)) = token.control(body) else {
            continue;
        };
        // When testing a wrapper with neutral operands, this idiom expands
        // one parameter inside the token list passed to \detokenize.
        if neutral_parameters
            && name == "detokenize"
            && let Some(("expandafter", after)) = syntax::command_at(body, skip(body, end))
            && let start = skip(body, after)
            && let Some(finish) = syntax::balanced_end(body, start, b'{', b'}')
            && matches!(&body.as_bytes()[start + 1..finish - 1], [b'#', b'1'..=b'9'])
        {
            tokens.position = finish;
            continue;
        }
        if let Some(finish) = syntax::primitive_data_end(body, name, end)
            .or_else(|| syntax::delayed_data_end(body, name, end))
            .or_else(|| syntax::let_declaration_end(body, name, end))
            .or_else(|| crate::packages::command_data_end(body, name, end))
        {
            tokens.position = finish;
            continue;
        }
        // Common one-step expansion into a braced display argument. Keep
        // scanning its contents so literal environment effects remain visible.
        if name == "expandafter"
            && let Some((reader, after)) = syntax::command_at(body, skip(body, end))
            && matches!(reader, "url" | "email" | "path")
            && let Some(("expandafter", brace)) = syntax::command_at(body, skip(body, after))
            && body.as_bytes().get(skip(body, brace)) == Some(&b'{')
        {
            tokens.position = brace;
            continue;
        }
        if let Some(close) = syntax::loop_end(name) {
            loops.push((close, conditions.len()));
        } else if loops.last().is_some_and(|&(close, _)| name == close)
            && let Some((_, depth)) = loops.pop()
        {
            invalid_condition |=
                conditions.len() != depth + 1 || conditions.pop() != Some(environments.len());
        } else if matches!(name, "csname" | "endcsname" | "expandafter" | "scantokens") {
            if complete {
                return true;
            }
            uncertain = true;
        } else if matches!(name, "begin" | "end") {
            let start = skip(body, end);
            let Some(finish) = syntax::balanced_end(body, start, b'{', b'}') else {
                // A bare \end is also used as a delimited macro sentinel.
                // Only complete-argument proofs need to reject that ambiguity.
                if complete {
                    return true;
                }
                continue;
            };
            seen_boundary = true;
            let environment = body[start + 1..finish - 1].trim();
            if environment.is_empty() || environment.contains(['\\', '#', '{', '}', '%']) {
                return true;
            }
            if name == "begin" {
                environments.push(environment);
            } else if conditions
                .last()
                .is_some_and(|&depth| environments.len() <= depth)
                || environments.pop() != Some(environment)
            {
                return true;
            }
            tokens.position = finish;
        } else if syntax::is_condition_command(name, config)
            || syntax::inferred_condition(name, body, end)
        {
            conditions.push(environments.len());
            tokens.position = syntax::test_operand_end(body, name, end).unwrap_or(end);
        } else if matches!(name, "else" | "or") {
            invalid_condition |= conditions.last().copied() != Some(environments.len());
        } else if name == "fi" {
            invalid_condition |= conditions.pop() != Some(environments.len());
        } else if matches!(name, "newif" | "ltx@newif" | "newife") {
            tokens.position = syntax::command_at(body, skip(body, end)).map_or(end, |(_, end)| end);
        } else if let Some(finish) = syntax::test_operand_end(body, name, end) {
            tokens.position = finish;
        }
    }
    (complete || seen_boundary)
        && (uncertain || invalid_condition || !conditions.is_empty() || !loops.is_empty())
        || !environments.is_empty()
}

// The compact `o` signature records presence, but not the replacement tokens
// supplied by a classic declaration when its first argument is absent.
fn classic_wrapper_default(
    source: &str,
    command: &str,
    declaration: &Declaration,
) -> Option<String> {
    if !syntax::classic_command_definition(command) {
        return None;
    }
    let header = &source[declaration.span.start..declaration.body.start - 1];
    let (_, after) = syntax::command_at(header, 0)?;
    let name = skip(header, after);
    let end = syntax::balanced_end(header, name, b'{', b'}')
        .or_else(|| syntax::command_at(header, name).map(|(_, end)| end))?;
    let count = syntax::balanced_end(header, skip(header, end), b'[', b']')?;
    let start = skip(header, count);
    let finish = syntax::balanced_end(header, start, b'[', b']')?;
    (skip(header, finish) == header.len()).then(|| header[start + 1..finish - 1].to_owned())
}

fn literal_option_list(value: &str, bindings: &HashMap<String, Binding>) -> bool {
    let mut tokens = SourceTokens::new(value, &[]);
    while let Some(token) = tokens.next() {
        if let Some((control, end)) = token.control(value) {
            if control == "relax" && !bindings.contains_key(control) {
                continue;
            }
            if control != "the" {
                return false;
            }
            let Some(("dimexpr", after)) = syntax::command_at(value, skip(value, end)) else {
                return false;
            };
            let Some((register, after)) = syntax::command_at(value, skip(value, after)) else {
                return false;
            };
            if !matches!(
                bindings.get(register).map(|b| &b.replacement),
                Some(Replacement::LengthRegister)
            ) {
                return false;
            }
            tokens.position = after;
        } else if !value[token.span]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b',' | b'.' | b'=' | b'-'))
        {
            return false;
        }
    }
    true
}

#[expect(
    clippy::too_many_lines,
    reason = "The opening and closing wrapper checks share the same local binding state."
)]
fn neutral_constructed_wrapper(
    body: &str,
    default: Option<&str>,
    source: &str,
    end: usize,
    signature: Option<&EnvironmentArguments>,
    config: &Config,
    bindings: &HashMap<String, Binding>,
) -> bool {
    // Environment names must already be literal before substituting values.
    for token in SourceTokens::new(body, &[]) {
        if let Some((name, end)) = token.control(body)
            && matches!(name, "begin" | "end")
        {
            let start = skip(body, end);
            let Some(end) = syntax::balanced_end(body, start, b'{', b'}') else {
                return false;
            };
            if body[start + 1..end - 1].contains(['#', '\\']) {
                return false;
            }
        }
    }
    let Some(shape) = signature.and_then(|s| s.signature.as_deref()) else {
        return false;
    };
    if shape.is_empty()
        || shape.len() > 9
        || !shape.trim_start_matches('o').bytes().all(|b| b == b'm')
    {
        return false;
    }
    let Some(arguments) = syntax::xparse::Signature::parse(shape)
        .and_then(|sig| sig.slot_ranges(source, end..source.len()))
    else {
        return false;
    };
    let mut values = [None; 9];
    values[0] = default;
    for arg in arguments {
        if !matches!(source.as_bytes()[arg.range.start], b'{' | b'[') {
            return false;
        }
        values[arg.slot] = Some(&source[arg.body]);
    }
    let mut expanded = body.to_owned();
    for (index, value) in values[..shape.len()].iter().enumerate() {
        let Some(value) = value else { return false };
        if value.contains(['#', '%', '^', '~', '$', '[', ']'])
            || !SourceTokens::new(value, &[]).all(|token| {
                token.control(value).is_none_or(|(name, _)| {
                    printed_command(name)
                        && !bindings.contains_key(name)
                        && !config.syntax.environment_aliases.contains_key(name)
                })
            })
        {
            return false;
        }
        expanded = expanded.replace(&format!("#{}", index + 1), value);
    }
    if expanded.contains('#') {
        return false;
    }
    let mut normalized = String::new();
    let mut cursor = 0;
    while let Some(character) = expanded[cursor..].chars().next() {
        if let Some(("csname", after)) = syntax::command_at(&expanded, cursor) {
            let Some(offset) = expanded[after..].find("\\endcsname") else {
                return false;
            };
            let name: String = expanded[after..after + offset]
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            if !name.chars().all(char::is_alphanumeric)
                || !bindings
                    .get(&name)
                    .is_some_and(|binding| matches!(binding.replacement, Replacement::LiteralText))
            {
                return false;
            }
            normalized.push_str("\\relax ");
            cursor = after + offset + "\\endcsname".len();
        } else {
            normalized.push(character);
            cursor += character.len_utf8();
        }
    }
    // An edef prepares a local option list; the paired expandafters expand
    // that control once before the reader scans its optional argument.
    if !normalized.contains(r"\expandafter") {
        return !body_has_environment_effect(&normalized, config, false, true);
    }
    if [
        "expandafter",
        "includegraphics",
        "edef",
        "the",
        "dimexpr",
        "relax",
        "begin",
        "end",
        "csname",
        "endcsname",
    ]
    .iter()
    .any(|name| {
        bindings.contains_key(*name) || config.syntax.environment_aliases.contains_key(*name)
    }) {
        return false;
    }
    let mut options = HashMap::new();
    let mut depth = 0usize;
    let mut tokens = SourceTokens::new(&normalized, &[]);
    let mut checked = String::new();
    let mut copied = 0;
    while let Some(token) = tokens.next() {
        match token.kind {
            SourceTokenKind::OpenGroup => depth += 1,
            SourceTokenKind::CloseGroup => {
                options.retain(|_, scope| *scope < depth);
                depth = depth.saturating_sub(1);
            }
            _ => (),
        }
        let Some((name, end)) = token.control(&normalized) else {
            continue;
        };
        if syntax::is_condition_command(name, config)
            || matches!(name, "else" | "fi" | "or" | "let" | "def" | "gdef" | "xdef")
            || bindings.get(name).is_some_and(|b| b.candidate)
        {
            return false;
        }
        options.remove(name);
        if name == "edef" {
            if let Some((target, after)) = syntax::command_at(&normalized, skip(&normalized, end)) {
                options.remove(target);
                let start = skip(&normalized, after);
                if let Some(finish) = syntax::balanced_end(&normalized, start, b'{', b'}') {
                    let value = &normalized[start + 1..finish - 1];
                    if literal_option_list(value, bindings) {
                        options.insert(target, depth);
                        tokens.position = finish;
                    }
                }
            }
        } else if name == "expandafter" {
            let Some(("includegraphics", after)) =
                syntax::command_at(&normalized, skip(&normalized, end))
            else {
                return false;
            };
            let Some(("expandafter", after)) =
                syntax::command_at(&normalized, skip(&normalized, after))
            else {
                return false;
            };
            let open = skip(&normalized, after);
            let Some((value, close)) = syntax::command_at(&normalized, open + 1) else {
                return false;
            };
            if normalized.as_bytes().get(open) != Some(&b'[')
                || normalized.as_bytes().get(close) != Some(&b']')
                || options.remove(value).is_none()
                || bindings.contains_key("includegraphics")
            {
                return false;
            }
            checked.push_str(&normalized[copied..token.span.start]);
            copied = close + 1;
            tokens.position = copied;
        }
    }
    checked.push_str(&normalized[copied..]);
    !body_has_environment_effect(&checked, config, false, true)
}

/// In \expandafter\wrapper\expandafter{\value}, the inner expansion
/// takes place before the wrapper scans its first braced argument.
fn expanded_text_group(
    source: &str,
    end: usize,
    bindings: &HashMap<String, Binding>,
) -> Option<usize> {
    let ("expandafter", after) = syntax::command_at(source, skip(source, end))? else {
        return None;
    };
    let open = skip(source, after);
    if source.as_bytes().get(open) != Some(&b'{') {
        return None;
    }
    let (value, _) = syntax::command_at(source, open + 1)?;
    matches!(&bindings.get(value)?.replacement, Replacement::LiteralText).then_some(open)
}

const WRAPPER_CONTROLS: &[&str] = &["begin", "end", "multicolumn", "\\", "hline"];
const WRAPPER_ENVIRONMENTS: &[&str] = &[
    "array",
    "quote",
    "quotation",
    "center",
    "flushleft",
    "flushright",
];

fn composable_wrapper_definition(source: &str, declaration: &Declaration, config: &Config) -> bool {
    let Some(shape) = declaration
        .signature
        .as_ref()
        .and_then(|signature| signature.signature.as_deref())
    else {
        return false;
    };
    if shape.is_empty() || !shape.bytes().all(|slot| slot == b'm') {
        return false;
    }
    let header = &source[declaration.span.start..declaration.body.start - 1];
    if SourceTokens::new(header, &[])
        .filter(|token| token.kind == SourceTokenKind::Control)
        .count()
        != 2
        || header.contains(['~', '^', '$'])
        || header.contains('>')
    {
        return false;
    }
    let body = &source[declaration.body.clone()];
    let mut saw_environment = false;
    let fixed_group = |at, accepted: fn(u8) -> bool| {
        let open = skip(body, at);
        let end = syntax::balanced_end(body, open, b'{', b'}')?;
        let text = &body[open + 1..end - 1];
        (!text.is_empty() && text.bytes().all(accepted)).then_some(end)
    };
    let column = |byte| matches!(byte, b'l' | b'c' | b'r' | b'|');
    for token in SourceTokens::new(body, &[]) {
        let Some((name, end)) = token.control(body) else {
            continue;
        };
        if !WRAPPER_CONTROLS.contains(&name) || declaration.name == name {
            return false;
        }
        if matches!(name, "begin" | "end") {
            let open = skip(body, end);
            let Some(finish) = syntax::balanced_end(body, open, b'{', b'}') else {
                return false;
            };
            let environment = &body[open + 1..finish - 1];
            if !WRAPPER_ENVIRONMENTS.contains(&environment)
                || config
                    .protect
                    .environments
                    .iter()
                    .any(|entry| entry == environment)
            {
                return false;
            }
            if name == "begin" && environment == "array" && fixed_group(finish, column).is_none() {
                return false;
            }
            saw_environment = true;
        } else if name == "multicolumn"
            && fixed_group(end, |byte| byte.is_ascii_digit())
                .and_then(|at| fixed_group(at, column))
                .is_none()
        {
            return false;
        }
    }
    saw_environment && !body.contains(['^', '~', '$'])
}

fn neutral_wrapper_arguments(
    source: &str,
    end: usize,
    signature: &EnvironmentArguments,
    config: &Config,
    bindings: &HashMap<String, Binding>,
    binding: &Binding,
) -> bool {
    if flat_wrapper_arguments(
        source,
        end,
        signature,
        config,
        bindings,
        binding.literal_slots & !binding.stored_slots,
    ) {
        return true;
    }
    matches!(binding.replacement, Replacement::NeutralWrapper)
        && WRAPPER_CONTROLS.iter().all(|name| {
            !bindings.contains_key(*name) && !config.syntax.commands.contains_key(*name)
        })
        && WRAPPER_ENVIRONMENTS.iter().all(|name| {
            !bindings.contains_key(*name)
                && !bindings.contains_key(&format!("end{name}"))
                && !bindings.contains_key(&format!("environment:{name}"))
        })
        && nested_wrapper_end(source, end, signature, bindings, 0, &mut 128).is_some()
}

fn nested_wrapper_end(
    source: &str,
    end: usize,
    signature: &EnvironmentArguments,
    bindings: &HashMap<String, Binding>,
    depth: usize,
    remaining: &mut usize,
) -> Option<usize> {
    if depth >= 16 {
        return None;
    }
    *remaining = remaining.checked_sub(1)?;
    let shape = signature.signature.as_deref()?;
    let parsed = syntax::xparse::Signature::parse(shape)?;
    let cursor = if source[..end].ends_with('*') {
        end - 1
    } else {
        end
    };
    let slots = parsed.slot_ranges(source, cursor..source.len())?;
    let finish = slots.last().map_or(end, |slot| slot.range.end.max(end));
    for slot in slots {
        let operand = &source[slot.range.clone()];
        if operand == "*" || operand.len() == 1 && operand.as_bytes()[0].is_ascii_alphanumeric() {
            continue;
        }
        if slot.body == slot.range || !matches!(operand.as_bytes().first(), Some(b'{' | b'[')) {
            return None;
        }
        let body = &source[slot.body];
        let mut tokens = SourceTokens::new(body, &[]);
        while let Some(token) = tokens.next() {
            if let Some((control, after)) = token.control(body) {
                let binding = bindings.get(control.trim_end_matches('*'))?;
                if !matches!(binding.replacement, Replacement::NeutralWrapper) {
                    return None;
                }
                tokens.position = nested_wrapper_end(
                    body,
                    after,
                    binding.signature.as_ref()?,
                    bindings,
                    depth + 1,
                    remaining,
                )?;
            } else if token.kind == SourceTokenKind::Text
                && body[token.span].contains(['#', '^', '~', '$', '&'])
            {
                return None;
            }
        }
    }
    Some(finish)
}

fn flat_wrapper_arguments(
    source: &str,
    end: usize,
    signature: &EnvironmentArguments,
    config: &Config,
    bindings: &impl Lookup,
    discarded: u16,
) -> bool {
    // An adjacent star is a separate TeX token for a \newcommand with
    // ordinary positional arguments, including after an absent optional slot.
    let end = if signature
        .signature
        .as_ref()
        .is_none_or(|shape| shape.bytes().all(|s| matches!(s, b'o' | b'm')))
        && source[..end]
            .strip_suffix('*')
            .is_some_and(|prefix| prefix.ends_with(|c: char| c.is_ascii_alphabetic() || c == '@'))
    {
        end - 1
    } else {
        end
    };
    let Some(arguments) = invocation_arguments(source, end, signature) else {
        return false;
    };
    if arguments.len() < signature.arguments {
        return false;
    }
    let literal_ranges: HashSet<_> = signature
        .signature
        .as_deref()
        .and_then(syntax::xparse::Signature::parse)
        .and_then(|parsed| {
            let mask = parsed.boolean_slots();
            parsed
                .slot_ranges(source, parsed.invocation_cursor(source, end)..source.len())
                .map(|arguments| {
                    arguments
                        .into_iter()
                        .filter(|arg| {
                            arg.slot < 9 && mask & (1 << arg.slot) != 0
                                || parsed.is_verbatim_slot(arg.slot)
                                || simple_delimited_operand(source, arg)
                        })
                        .map(|arg| (arg.range.start, arg.range.end))
                        .collect()
                })
        })
        .unwrap_or_default();
    let ignored = (discarded != 0)
        .then(|| {
            syntax::xparse::Signature::parse(signature.signature.as_deref()?)?
                .masked_ranges(source, end, discarded)
        })
        .flatten()
        .unwrap_or_default();
    arguments.iter().all(|argument| {
        if literal_ranges.contains(&(argument.start, argument.end)) || ignored.contains(argument) {
            return true;
        }
        let operand = &source[argument.clone()];
        if operand == "*" || operand.len() == 1 && operand.as_bytes()[0].is_ascii_alphanumeric() {
            return true;
        }
        // An unbraced operand can be a single math shift or a grouping token.
        // Require an explicit operand boundary before proving a replacement
        // independently of the wrapper's surrounding text.
        if !matches!(source.as_bytes().get(argument.start), Some(b'{' | b'[')) {
            return false;
        }
        let body = &source[argument.clone()];
        if body_has_environment_effect(body, config, false, true) {
            return false;
        }
        // A parameter containing an alias or a constructed control sequence
        // can cross the wrapper's literal boundaries without spelling begin/end.
        // Keep that call conservative even when its ordinary tokens balance.
        SourceTokens::new(body, &[]).all(|token| {
            token.control(body).is_none_or(|(control, _)| {
                let name = control.trim_end_matches('*');
                !matches!(name, "csname" | "endcsname" | "expandafter" | "scantokens")
                    && !bindings.get(name).is_some_and(|binding| binding.candidate)
            })
        })
    })
}

fn simple_delimited_operand(source: &str, argument: &syntax::xparse::ArgumentSlot) -> bool {
    argument.range.start == argument.body.start
        && argument.body.end < argument.range.end
        && !argument.body.is_empty()
        && source[argument.body.clone()]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric())
}

fn skip(source: &str, mut pos: usize) -> usize {
    loop {
        while source
            .as_bytes()
            .get(pos)
            .is_some_and(u8::is_ascii_whitespace)
        {
            pos += 1;
        }
        if source.as_bytes().get(pos) == Some(&b'%') {
            pos = source[pos..]
                .find('\n')
                .map_or(source.len(), |n| pos + n + 1);
        } else {
            return pos;
        }
    }
}

fn adjacent_arguments_end(source: &str, mut cursor: usize) -> usize {
    loop {
        let mut start = cursor;
        while matches!(source.as_bytes().get(start), Some(b' ' | b'\t')) {
            start += 1;
        }
        let close = match source.as_bytes().get(start) {
            Some(b'{') => b'}',
            Some(b'[') => b']',
            Some(b'(') => b')',
            _ => break,
        };
        let Some(end) = syntax::balanced_end(source, start, source.as_bytes()[start], close) else {
            break;
        };
        cursor = end;
    }
    cursor
}

/// First token starting at or beyond `end`, which is past the current token's
/// start.
/// Each later token owns at least one byte, so at most `end - current.end`
/// later tokens can start before the target (zero for a read inside the current
/// token).
fn token_after_read(tokens: TokenView<'_>, current: usize, end: usize) -> usize {
    let token = tokens.at(current);
    debug_assert!(token.span.start < end);
    let next = current + 1;
    let limit = end.saturating_sub(token.span.end).min(tokens.len() - next);
    tokens.lower_bound(next..next + limit, |token| token.span.start < end)
}

fn next(tokens: TokenView<'_>, mut at: usize) -> usize {
    while tokens.get(at).is_some_and(|t| {
        matches!(
            t.kind,
            SourceTokenKind::Space | SourceTokenKind::Newline | SourceTokenKind::Comment
        )
    }) {
        at += 1;
    }
    at
}

fn factory_declaration(
    source: &str,
    tokens: TokenView<'_>,
    at: usize,
    command: &str,
    end: usize,
) -> Option<Declaration> {
    let start = tokens.at(at).span.start;
    let open = crate::trivia::skip(source, end);
    let after = syntax::declaration_group_end(source, open)?;
    let group = next(tokens, at + 1);
    let first = tokens.get(group)?;
    if first.span.start != open || first.kind != SourceTokenKind::OpenGroup {
        return None;
    }
    let close = token_after_read(tokens, group, after).checked_sub(1)?;
    if tokens.at(close).kind != SourceTokenKind::CloseGroup || tokens.at(close).span.end != after {
        return None;
    }
    if command != "@namedef" {
        let event = syntax::DeclarationEvent::read(source, start, command, end)?;
        let target = next(tokens, group + 1);
        let (name, finish) = tokens.get(target)?.control(source)?;
        if name != event.name
            || next(tokens, target + 1) != close
            || syntax::command_at(source, tokens.at(target).span.start) != Some((name, finish))
            || crate::trivia::skip(source, after) + 1 != event.declaration.body.start
            || !source[event.declaration.body.clone()]
                .chars()
                .all(|ch| ch.is_alphabetic() || ch == ' ')
        {
            return None;
        }
        return Some(event.declaration);
    }
    let declaration = syntax::named_definition(source, start, open..after)?;
    let header_end = token_after_read(tokens, close, declaration.body.start - 1);
    if (group + 1..header_end).any(|index| tokens.at(index).kind == SourceTokenKind::Opaque) {
        return None;
    }
    Some(declaration)
}

fn definition(
    source: &str,
    tokens: TokenView<'_>,
    closing_group: &impl Fn(usize) -> Option<usize>,
    at: usize,
    config: &Config,
) -> Option<(Declaration, usize, bool, bool)> {
    let (command, command_end) = tokens.at(at).control(source)?;
    if matches!(
        command,
        "@namedef" | "DeclareMathOperator" | "DeclareMathOperator*"
    ) {
        let base = command.trim_end_matches('*');
        let available = |key: &str| {
            !config.syntax.commands.contains_key(key)
                && !config.syntax.environment_aliases.contains_key(key)
                && !config
                    .syntax
                    .conditions
                    .iter()
                    .any(|condition| condition == key)
                && !config
                    .protect
                    .commands
                    .iter()
                    .any(|protected| protected == key)
        };
        if !available(base)
            || !available(command)
            || syntax::command_at(source, tokens.at(at).span.start) != Some((command, command_end))
            || command == "@namedef" && !syntax::NAMED_DEFINITION_READERS.into_iter().all(available)
        {
            return None;
        }
        let declaration = factory_declaration(source, tokens, at, command, command_end)?;
        if !available(&declaration.name) {
            return None;
        }
        let finish = token_after_read(tokens, at, declaration.span.end);
        return Some((declaration, finish, false, false));
    }
    let command = command.trim_end_matches('*');
    let primitive = matches!(command, "def" | "gdef" | "edef" | "xdef");
    let classic = syntax::classic_command_definition(command);
    let fixed = syntax::fixed_command_factory_signature(command);
    if let Some(declaration) = crate::expl3_semantics::command_declaration(
        source,
        tokens.at(at).span.start,
        command,
        command_end,
    ) {
        let finish = token_after_read(tokens, at, declaration.span.end);
        return Some((declaration, finish, command.starts_with("cs_gset"), false));
    }
    let xparse = matches!(
        command,
        "NewDocumentCommand"
            | "RenewDocumentCommand"
            | "ProvideDocumentCommand"
            | "DeclareDocumentCommand"
            | "NewAcroCommand"
            | "RenewAcroCommand"
            | "ProvideAcroCommand"
            | "DeclareAcroCommand"
    );
    if !primitive && !classic && !xparse && fixed.is_none() {
        return None;
    }
    if !primitive {
        let declaration = syntax::source_command_declaration(
            source,
            tokens.at(at).span.start,
            command,
            command_end,
        )?;
        let finish = token_after_read(tokens, at, declaration.span.end);
        return Some((
            declaration,
            finish,
            false,
            matches!(
                command,
                "providecommand"
                    | "providerobustcmd"
                    | "ProvideDocumentCommand"
                    | "ProvideAcroCommand"
                    | "ProvideDerivative"
                    | "ProvideDifferential"
            ),
        ));
    }
    primitive_definition(source, tokens, closing_group, at, command)
}

fn primitive_definition(
    source: &str,
    tokens: TokenView<'_>,
    closing_group: &impl Fn(usize) -> Option<usize>,
    at: usize,
    command: &str,
) -> Option<(Declaration, usize, bool, bool)> {
    let mut cursor = next(tokens, at + 1);
    let target = tokens.get(cursor)?;
    let target_group = target.kind == SourceTokenKind::OpenGroup;
    let mut name_at = if target_group {
        next(tokens, cursor + 1)
    } else {
        cursor
    };
    // Paired expandafters hold the primitive and its target while expanding
    // the parameter text. Never register expandafter itself as the target.
    let expanded_parameters = !target_group
        && target
            .control(source)
            .is_some_and(|(name, _)| name == "expandafter")
        && syntax::expansion_precedes(source, tokens.at(at).span.start);
    if expanded_parameters {
        name_at = next(tokens, name_at + 1);
    }
    let (mut name, mut name_end) = syntax::command_at(source, tokens.get(name_at)?.span.start)?;
    if !target_group
        && !expanded_parameters
        && name == "csname"
        && syntax::expansion_precedes(source, tokens.at(at).span.start)
    {
        // The expanded name is the definition target. Registering the
        // primitive itself would shadow every subsequent name construction.
        let finish = syntax::csname_end(source, name_end, syntax::command_at)?;
        let literal = source[name_end..finish]
            .strip_suffix("\\endcsname")?
            .trim_start();
        if literal.is_empty()
            || literal.contains(['\\', '%'])
            || literal.contains(char::is_whitespace)
        {
            return None;
        }
        name = literal;
        name_end = finish;
        cursor = next(tokens, token_after_read(tokens, name_at, finish));
    } else if target_group {
        let finish = closing_group(cursor)?;
        if next(tokens, name_at + 1) != finish {
            return None;
        }
        cursor = next(tokens, finish + 1);
    } else {
        cursor = next(tokens, name_at + 1);
    }
    while source.as_bytes().get(tokens.get(cursor)?.span.start) != Some(&b'{') {
        cursor += 1;
    }
    let parameter_text = &source[name_end..tokens.at(cursor).span.start];
    let arguments = (!expanded_parameters)
        .then(|| syntax::arguments::parameter_signature_and_count(parameter_text))
        .flatten()
        .map(|(signature, arguments)| EnvironmentArguments {
            arguments,
            signature: Some(signature),
            ..Default::default()
        });
    let body_start = tokens.get(cursor)?.span.start;
    let body_end = syntax::declaration_group_end(source, body_start)?;
    let finish = token_after_read(tokens, cursor, body_end);
    Some((
        Declaration {
            name: name.into(),
            span: tokens.at(at).span.start..body_end,
            body: body_start + 1..body_end - 1,
            signature: arguments,
        },
        finish,
        matches!(command, "gdef" | "xdef"),
        false,
    ))
}

/// Byte-oriented recovery also admits invalid UTF-8 without lossy conversion.
#[derive(Debug, Clone)]
pub struct ByteSourceModel {
    source: Vec<u8>,
    tokens: Vec<SourceToken>,
    diagnostics: Vec<Diagnostic>,
}

impl ByteSourceModel {
    /// Tokenizes valid UTF-8 and retains each invalid sequence as an invalid token.
    #[must_use]
    pub fn parse(source: &[u8]) -> Self {
        if let Ok(text) = std::str::from_utf8(source) {
            let model = SourceModel::parse(text);
            return Self {
                source: source.into(),
                tokens: model.tokens.into_tokens(),
                diagnostics: model.diagnostics,
            };
        }
        let mut tokens = Vec::new();
        let mut diagnostics = Vec::new();
        let mut pos = 0;
        for chunk in source.utf8_chunks() {
            tokens.extend(SourceTokens::new(chunk.valid(), &[]).map(|mut token| {
                token.span = token.span.start + pos..token.span.end + pos;
                token
            }));
            pos += chunk.valid().len();
            if !chunk.invalid().is_empty() {
                let end = pos + chunk.invalid().len();
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    message: "Invalid UTF-8 sequence; original bytes retained".into(),
                    span: pos..end,
                });
                tokens.push(SourceToken {
                    kind: SourceTokenKind::Invalid,
                    span: pos..end,
                });
                pos = end;
            }
        }
        Self {
            source: source.into(),
            tokens,
            diagnostics,
        }
    }
    /// Borrows the input bytes unchanged.
    #[must_use]
    pub fn source_bytes(&self) -> &[u8] {
        &self.source
    }
    /// Returns the lexical partition in source order, with half-open byte spans.
    #[must_use]
    pub fn tokens(&self) -> &[SourceToken] {
        &self.tokens
    }
    /// Returns the diagnostics recorded while building this snapshot.
    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }
    /// Reports whether byte-source parsing produced any diagnostics.
    #[must_use]
    pub const fn has_errors(&self) -> bool {
        !self.diagnostics.is_empty()
    }
    /// Concatenates the original spelling of each token in source order.
    #[must_use]
    pub fn reconstruct(&self) -> Vec<u8> {
        self.tokens
            .iter()
            .flat_map(|t| self.source[t.span.clone()].iter().copied())
            .collect()
    }
}
