use super::{
    CompiledConfig, Environment, FormatError, ParseContext, ParsedText, SourceAnalysis, Token,
    syntax,
};
use crate::lexical_index::{SourceToken, SourceTokenKind};
use std::cell::OnceCell;
use std::ops::Range;

#[derive(Default)]
pub(super) struct SyntaxFacts {
    arguments: OnceCell<ArgumentFacts>,
    drawings: OnceCell<crate::tikz::DrawingFacts>,
}

struct ControlSite {
    index: usize,
    depth: usize,
}

struct ArgumentFacts {
    controls: Vec<ControlSite>,
    literals: OnceCell<Vec<Range<usize>>>,
}

impl ArgumentFacts {
    fn collect(tokens: &[SourceToken]) -> Self {
        let mut controls = Vec::new();
        let mut depth = 0usize;
        for (index, token) in tokens.iter().enumerate() {
            match token.kind {
                SourceTokenKind::OpenGroup => depth += 1,
                SourceTokenKind::CloseGroup => depth = depth.saturating_sub(1),
                SourceTokenKind::Control if token.span.len() > 1 => {
                    controls.push(ControlSite { index, depth });
                }
                _ => {}
            }
        }
        Self {
            controls,
            literals: OnceCell::new(),
        }
    }
}

#[derive(Default)]
pub(super) struct CommandIndex {
    commands: Vec<usize>,
    protected: Vec<usize>,
}

pub struct Control<'a> {
    pub(crate) token: &'a SourceToken,
    pub(crate) index: usize,
    pub(crate) depth: usize,
    pub(crate) name: &'a str,
    pub(crate) end: usize,
}

pub struct AlignmentView<'a> {
    pub(crate) parsed: &'a ParsedText,
    pub(crate) environments: &'a [Environment],
}

impl ParseContext<'_> {
    pub(crate) fn alignment_view(
        &mut self,
        source: &str,
        structure: bool,
    ) -> Result<AlignmentView<'_>, FormatError> {
        let config = self.config;
        let parsed = self.snapshot(source, true, structure)?;
        let environments = parsed.environment_ranges(&config.config)?;
        Ok(AlignmentView {
            parsed,
            environments,
        })
    }
}

impl ParsedText {
    fn command_index(&self) -> (&[Token], &CommandIndex) {
        let tokens = self.tokens.as_deref().expect("layout tokens");
        let sites = self.command_indices.get_or_init(|| {
            let mut sites = CommandIndex::default();
            for (index, token) in tokens.iter().enumerate() {
                match token.kind {
                    syntax::TokenKind::Command => sites.commands.push(index),
                    syntax::TokenKind::Protected => sites.protected.push(index),
                    _ => {}
                }
            }
            sites
        });
        (tokens, sites)
    }

    pub(crate) fn commands(&self) -> impl Iterator<Item = &Token> {
        let (tokens, sites) = self.command_index();
        sites.commands.iter().map(|&index| &tokens[index])
    }

    pub(crate) fn protected_tokens(&self) -> impl Iterator<Item = &Token> {
        let (tokens, sites) = self.command_index();
        sites.protected.iter().map(|&index| &tokens[index])
    }

    fn arguments(&self, analysis: &SourceAnalysis<'_>) -> &ArgumentFacts {
        self.views
            .arguments
            .get_or_init(|| ArgumentFacts::collect(analysis.model().tokens()))
    }

    pub(crate) fn controls<'a>(
        &'a self,
        analysis: &'a SourceAnalysis<'_>,
    ) -> impl Iterator<Item = Control<'a>> {
        let source = self.document.as_str();
        let tokens = analysis.model().tokens();
        self.arguments(analysis).controls.iter().map(move |site| {
            let token = &tokens[site.index];
            let (name, end) = token.control(source).expect("indexed control");
            Control {
                token,
                name,
                end,
                index: site.index,
                depth: site.depth,
            }
        })
    }

    pub(crate) fn literal_arguments(&self, config: &CompiledConfig) -> &[Range<usize>] {
        let analysis = self.analysis(&config.config);
        self.arguments(&analysis).literals.get_or_init(|| {
            crate::argument_layout::literal_argument_ranges(
                self.document.as_str(),
                config,
                &self.protected,
                analysis.declared_commands(),
                self.controls(&analysis),
            )
        })
    }

    pub(crate) fn drawings(&self, config: &CompiledConfig) -> &crate::tikz::DrawingFacts {
        self.views.drawings.get_or_init(|| {
            let blocks = self.blocks.as_deref().expect("drawing structure");
            crate::tikz::DrawingFacts::collect(
                self.document.as_str(),
                blocks,
                config,
                &self.analysis(&config.config),
            )
        })
    }
}
