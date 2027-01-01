//! Reuse structural parsing while a pipeline stage keeps the same text.
mod comment;
mod prose;
mod views;
mod whitespace;

use prose::TextCheckpoint;
use std::cell::OnceCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, Weak};
pub use views::Control;

use crate::source::dependencies::SourceRevision;
use crate::source_analysis::{AnalysisMemo, SourceAnalysis};
use crate::source_document::{SourceChange, SourceDocument};
use crate::syntax::{self, Environment, LayoutToken as Token, SharedBlock as Block};
use crate::{CompiledConfig, FormatError};

pub fn position_independent_grammar(config: &CompiledConfig) -> bool {
    let grammar = &config.config.syntax;
    !(!grammar.special.is_empty()
        || grammar.has_character_imports()
        || grammar.command_pattern.is_some()
        || grammar.environment_pattern.is_some()
        || grammar.item_pattern.is_some()
        || grammar.condition_pattern.is_some()
        || grammar.argument_between.is_some()
        || grammar
            .column_import_events
            .iter()
            .any(|e| e.at != 0 && e.loader.is_none())
        || grammar
            .verbatim_environment_events
            .iter()
            .any(|e| e.at != 0 && e.loader.is_none())
        || grammar
            .package_load_events
            .iter()
            .any(|e| e.at != 0 && e.loader.is_none())
        || grammar
            .command_import_events
            .iter()
            .any(|e| e.at != 0 && e.loader.is_none())
        || grammar
            .environment_alias_events
            .iter()
            .any(|e| e.at != 0 && e.loader.is_none())
        || grammar
            .environment_argument_events
            .iter()
            .any(|e| e.at != 0 && e.loader.is_none()))
}

fn valid_margin_edits(
    before: &str,
    after: &str,
    mappings: &[(Range<usize>, Range<usize>)],
    protected: &[Range<usize>],
    tokens: &[Token],
    windows: &[syntax::ReaderWindow],
) -> bool {
    let mut before_end = 0;
    let mut after_end = 0;
    for (range, output) in mappings {
        let horizontal = |s: &str| s.bytes().all(|b| matches!(b, b' ' | b'\t'));
        let blank = output.is_empty()
            && before.get(range.clone()) == Some("\n")
            && before[..range.start].ends_with("\n\n")
            && after
                .get(..output.start)
                .is_some_and(|prefix| prefix.ends_with("\n\n"))
            && windows
                .get(windows.partition_point(|window| window.span.end < range.end))
                .is_some_and(|window| window.span.start <= range.start - 2 && window.accepts("\n"));
        if !(blank || before.get(range.clone()).is_some_and(horizontal))
            || !after.get(output.clone()).is_some_and(horizontal)
            || range.start < before_end
            || output.start < after_end
            || before[before_end..range.start] != after[after_end..output.start]
        {
            return false;
        }
        before_end = range.end;
        after_end = output.end;
        let leading = before[..range.start]
            .trim_end_matches([' ', '\t'])
            .as_bytes()
            .last()
            .is_none_or(|&b| b == b'\n');
        let tail = before[range.end..].trim_start_matches([' ', '\t']);
        if !(leading || tail.is_empty() || tail.starts_with('\n') || tail.starts_with("\r\n")) {
            return false;
        }
        // Starts and ends at a line's final command move in different
        // directions when new space is inserted just after the command.
        if range.is_empty() && !leading {
            return false;
        }
        // Whole-line protection can absorb a new indent at either boundary.
        let first = protected
            .partition_point(|r| r.end < range.start || !range.is_empty() && r.end == range.start);
        if protected.get(first).is_some_and(|r| {
            r.start < range.end
                || range.is_empty()
                    && r.start == range.start
                    && (r.end == before.len() || before[r.clone()].contains('\n'))
        }) {
            return false;
        }
        let first = tokens.partition_point(|token| token.span.end <= range.start);
        let allowed = |token: &Token| {
            matches!(
                token.kind,
                syntax::TokenKind::Space | syntax::TokenKind::Text
            ) || blank && token.kind == syntax::TokenKind::Newline
                || token.kind == syntax::TokenKind::Comment
                    && output.is_empty()
                    && range.start == token.span.start + 1
                    && range.end == token.span.end
                    && before[token.span.clone()].starts_with('%')
        };
        if tokens[first..]
            .iter()
            .take_while(|token| token.span.start < range.end)
            .any(|token| !allowed(token))
            || range.is_empty()
                && tokens
                    .get(first)
                    .is_some_and(|t| t.span.start < range.start && !allowed(t))
            || range.is_empty() && range.start > 0 && syntax::is_escaped(before, range.start)
            || range.is_empty()
                && first.checked_sub(1).is_some_and(|i| {
                    let previous = &tokens[i];
                    previous.span.end == range.start
                        && previous.kind == syntax::TokenKind::Command
                        && before[previous.span.clone()].ends_with('\n')
                })
        {
            return false;
        }
    }
    before[before_end..] == after[after_end..]
}

/// Keeps reusable parse state across formatting stages under a single configuration.
pub struct ParseContext<'a> {
    config: &'a CompiledConfig,
    parsed: Option<ParsedText>,
    stage_text: Option<Weak<String>>,
    batch_change: Option<BatchChange>,
}

struct BatchChange {
    before: SourceRevision,
    after: SourceRevision,
    output: SourceDocument,
    change: SourceChange,
}

#[derive(Clone, Copy)]
enum Projection {
    StableTokenOrder,
    SplicedTokens,
    RemappedBlocks,
}

/// Holds one source snapshot and the token, block and metadata caches derived from it.
pub struct ParsedText {
    pub(crate) document: SourceDocument,
    pub(crate) protected: Vec<Range<usize>>,
    pub(crate) tokens: Option<Vec<Token>>,
    pub(crate) blocks: Option<Vec<Block>>,
    pub(crate) metadata: Rc<AnalysisMemo>,
    environment_ranges: OnceCell<Vec<Environment>>,
    command_indices: OnceCell<views::CommandIndex>,
    views: views::SyntaxFacts,
    text_readers: OnceCell<Vec<TextCheckpoint>>,
    expl3_protected: Option<Vec<Range<usize>>>,
}

impl ParsedText {
    fn publish_model(
        &mut self,
        document: SourceDocument,
        model: crate::source_model::SourceModel,
        projection: Projection,
    ) {
        self.protected.clear();
        self.protected.extend_from_slice(model.protected_ranges());
        self.publish(document, AnalysisMemo::with_model(model), projection);
    }

    fn publish(
        &mut self,
        document: SourceDocument,
        metadata: AnalysisMemo,
        projection: Projection,
    ) {
        let (tokens, command_indices, text_readers) = match projection {
            Projection::StableTokenOrder => (
                self.tokens.take(),
                std::mem::take(&mut self.command_indices),
                std::mem::take(&mut self.text_readers),
            ),
            Projection::SplicedTokens => (self.tokens.take(), OnceCell::new(), OnceCell::new()),
            Projection::RemappedBlocks => (None, OnceCell::new(), OnceCell::new()),
        };
        *self = Self {
            document,
            protected: std::mem::take(&mut self.protected),
            tokens,
            blocks: self.blocks.take(),
            metadata: Rc::new(metadata),
            environment_ranges: OnceCell::new(),
            command_indices,
            views: views::SyntaxFacts::default(),
            text_readers,
            expl3_protected: None,
        };
    }

    fn from_analysis(metadata: Rc<AnalysisMemo>) -> Self {
        let model = metadata.existing_model().expect("semantic snapshot");
        Self {
            document: model.document().clone(),
            protected: model.protected_ranges().to_vec(),
            tokens: None,
            blocks: None,
            metadata,
            environment_ranges: OnceCell::new(),
            command_indices: OnceCell::new(),
            views: views::SyntaxFacts::default(),
            text_readers: OnceCell::new(),
            expl3_protected: None,
        }
    }

    pub(crate) fn analysis<'a>(&'a self, config: &'a crate::Config) -> SourceAnalysis<'a> {
        SourceAnalysis::with_memo(
            self.document.as_str(),
            config,
            &self.protected,
            Rc::clone(&self.metadata),
        )
    }

    pub(crate) fn environment_ranges(
        &self,
        config: &crate::Config,
    ) -> Result<&[Environment], FormatError> {
        if let Some(ranges) = self.environment_ranges.get() {
            return Ok(ranges);
        }
        let ranges = syntax::environment_ranges_with_tokens(
            self.document.as_str(),
            self.tokens.as_deref().expect("environment tokens"),
            &self.protected,
            config,
        )?;
        Ok(self.environment_ranges.get_or_init(|| ranges))
    }
}

impl<'a> ParseContext<'a> {
    pub(crate) const fn config(&self) -> &'a CompiledConfig {
        self.config
    }

    pub(crate) fn with_model(
        config: &'a CompiledConfig,
        model: Option<crate::source_model::SourceModel>,
    ) -> Self {
        let parsed = model.map(|mut model| {
            let structure = model.structure.take();
            let mut parsed = ParsedText::from_analysis(Rc::new(AnalysisMemo::with_model(model)));
            if let Some((tokens, blocks)) = structure {
                parsed.tokens = Some(tokens);
                parsed.blocks = Some(blocks);
            }
            parsed
        });
        Self {
            config,
            parsed,
            stage_text: None,
            batch_change: None,
        }
    }
    pub(crate) const fn new(config: &'a CompiledConfig) -> Self {
        Self {
            config,
            parsed: None,
            stage_text: None,
            batch_change: None,
        }
    }

    pub(crate) fn bind_stage_text(&mut self, text: Option<&Arc<String>>) {
        self.stage_text = text.map(Arc::downgrade);
    }

    pub(crate) fn bind_batch_change(
        &mut self,
        before: &str,
        after: &Arc<String>,
        change: crate::source_document::SourceChange,
    ) {
        self.batch_change = self
            .parsed
            .as_ref()
            .filter(|parsed| parsed.document.matches(before))
            .map(|parsed| {
                let output = SourceDocument::from_shared(Arc::clone(after));
                BatchChange {
                    before: parsed.document.revision(),
                    after: output.revision(),
                    output,
                    change,
                }
            });
        self.bind_stage_text(Some(after));
    }

    fn source_document(&self, source: &str) -> SourceDocument {
        self.stage_text
            .as_ref()
            .and_then(Weak::upgrade)
            .filter(|text| std::ptr::eq(text.as_str(), source))
            .map_or_else(|| SourceDocument::new(source), SourceDocument::from_shared)
    }

    /// Project structural spans through line-margin edits from this snapshot's edit
    /// plan.
    /// Edits that touch TeX tokens, custom grammar, or newlines need a fresh parse.
    pub(crate) fn reuse_whitespace_snapshot(
        &mut self,
        before: &str,
        after: &str,
        mappings: &[(Range<usize>, Range<usize>)],
    ) -> bool {
        if mappings.is_empty() {
            return before == after;
        }
        if !position_independent_grammar(self.config) {
            return false;
        }
        let Some(parsed) = self
            .parsed
            .as_ref()
            .filter(|parsed| parsed.document.matches(before))
        else {
            return false;
        };
        let Some(tokens) = parsed.tokens.as_deref() else {
            return false;
        };
        let Some(model) = parsed.metadata.existing_model() else {
            return false;
        };
        if !valid_margin_edits(
            before,
            after,
            mappings,
            &parsed.protected,
            tokens,
            model.reader_windows(),
        ) {
            return false;
        }
        // These feed lexical analysis. The public protection includes ranges
        // discovered by semantic analysis, such as ignored command arguments.
        let mut cursor = 0;
        let mut position = |at| {
            cursor = crate::source_document::completed_edits(mappings, cursor, at);
            let i = cursor;
            if mappings.get(i).is_some_and(|(range, _)| range.start < at) {
                return None;
            }
            match i.checked_sub(1).map(|i| &mappings[i]) {
                Some((range, output)) => output.end.checked_add(at - range.end),
                None => Some(at),
            }
        };
        let mut lexical_protection = model.lexical_protection().to_vec();
        let mut windows = model.reader_windows().to_vec();
        for span in lexical_protection
            .iter_mut()
            .chain(windows.iter_mut().map(|window| &mut window.span))
        {
            let (Some(start), Some(end)) = (position(span.start), position(span.end)) else {
                return false;
            };
            *span = start..end;
        }
        // Check every boundary before taking ownership. A refused reuse keeps
        // the old snapshot, which a later whitespace projection can carry.
        let block_spans = parsed.blocks.iter().flatten().flat_map(|block| {
            [&block.begin, &block.body, &block.end]
                .into_iter()
                .chain(block.branches.iter().map(|(_, span)| span))
        });
        if !parsed
            .protected
            .iter()
            .chain(block_spans)
            .all(|span| position(span.start).is_some() && position(span.end).is_some())
        {
            return false;
        }
        let mut parsed = self.parsed.take().expect("validated whitespace snapshot");
        let spans = parsed
            .protected
            .iter_mut()
            .chain(parsed.blocks.iter_mut().flatten().flat_map(|block| {
                [&mut block.begin, &mut block.body, &mut block.end]
                    .into_iter()
                    .chain(block.branches.iter_mut().map(|(_, span)| span))
            }));
        for span in spans {
            *span = position(span.start).expect("validated boundary")
                ..position(span.end).expect("validated boundary");
        }
        let document = self.source_document(after);
        let metadata = AnalysisMemo::with_document(document.clone(), lexical_protection, windows);
        parsed.publish(document, metadata, Projection::RemappedBlocks);
        self.parsed = Some(parsed);
        true
    }

    pub(crate) fn snapshot(
        &mut self,
        source: &str,
        tokens: bool,
        blocks: bool,
    ) -> Result<&ParsedText, FormatError> {
        if self
            .parsed
            .as_ref()
            .is_none_or(|parsed| !parsed.document.matches(source))
        {
            let document = match &self.batch_change {
                Some(batch) if std::ptr::eq(batch.output.as_str(), source) => batch.output.clone(),
                _ => self.source_document(source),
            };
            let change = self
                .batch_change
                .take()
                .filter(|batch| {
                    self.parsed
                        .as_ref()
                        .is_some_and(|parsed| parsed.document.revision() == batch.before)
                        && document.revision() == batch.after
                })
                .map(|batch| batch.change);
            let projected = match change.as_ref() {
                Some(change) => {
                    self.project_whitespace_change(&document, Some(change))
                        || self.project_plain_change(&document, change)
                }
                None => self.project_whitespace(&document) || self.project_plain_text(&document),
            };
            if !projected {
                let model = crate::source_model::SourceModel::rescan_snapshot(
                    document.clone(),
                    self.config,
                    self.parsed.as_mut().map(|parsed| &mut parsed.metadata),
                    change.as_ref(),
                )?;
                let mut parsed =
                    ParsedText::from_analysis(Rc::new(AnalysisMemo::with_model(model)));
                parsed.document = document;
                self.parsed = Some(parsed);
            }
        }
        let parsed = self.parsed.as_mut().expect("current source snapshot");
        if (tokens || blocks) && parsed.tokens.is_none() {
            let analysis = parsed.analysis(&self.config.config);
            parsed.tokens = Some(syntax::lex_with_analysis(
                source,
                &self.config.config,
                &self.config.syntax,
                &parsed.protected,
                &analysis,
            )?);
        }
        if blocks && parsed.blocks.is_none() {
            let analysis = parsed.analysis(&self.config.config);
            parsed.blocks = Some(syntax::blocks_from_tokens(
                source,
                self.config,
                &parsed.protected,
                &analysis,
                parsed.tokens.as_deref().expect("tokens before structure"),
            )?);
        }
        Ok(parsed)
    }

    pub(crate) fn expl3_protected_ranges(
        &mut self,
        source: &str,
    ) -> Result<Vec<Range<usize>>, FormatError> {
        let parsed = self.snapshot(source, false, false)?;
        if let Some(ranges) = &parsed.expl3_protected {
            return Ok(ranges.clone());
        }
        let ranges = crate::code_layout::protected_ranges(source, self.config, true)?;
        self.parsed
            .as_mut()
            .expect("current source snapshot")
            .expl3_protected = Some(ranges.clone());
        Ok(ranges)
    }
}
