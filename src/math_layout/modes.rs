//! Mathematical regions and argument domains from tift's structural scanner.

use super::InsertionSide;
use crate::block_storage::SharedBlock;
use crate::packages::math;
use crate::parse_context::ParseContext;
use crate::source_analysis::SourceAnalysis;
use crate::source_model::{RuleOrigin, SourceModel};
use crate::syntax::{self, BlockKind, TokenKind};
use crate::{CompiledConfig, FormatError};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[derive(Debug, Clone, Copy)]
pub(super) struct DisplayOpening {
    pub(super) start: usize,
    pub(super) name: &'static str,
}

#[derive(Debug, Clone)]
pub struct MathRegion {
    pub body: Range<usize>,
    pub(super) display: Option<DisplayOpening>,
    pub environment: Option<Range<usize>>,
    pub text_cases: bool,
    pub align_annotations: bool,
    pub(super) continuation_signs: bool,
}

struct MathInvocation {
    signature: math::Signature,
    arguments: Range<usize>,
}

#[derive(Default)]
pub struct MathModes {
    pub regions: Vec<MathRegion>,
    pub(super) beamer: bool,
    pub declared: HashSet<String>,
    source_overrides: HashSet<usize>,
    pub(super) relation_joins: HashSet<usize>,
    invocations: HashMap<usize, MathInvocation>,
    arguments: Vec<MathArgument>,
    environments: HashMap<usize, usize>,
    literal_environments: HashMap<usize, Range<usize>>,
}

impl MathModes {
    pub(super) fn remap(&mut self, positions: &super::PositionMap) -> Option<()> {
        for region in &mut self.regions {
            positions.remap_range(&mut region.body)?;
            if let Some(opening) = &mut region.display {
                opening.start = positions.position(opening.start, InsertionSide::After)?;
            }
            if let Some(range) = &mut region.environment {
                positions.remap_range(range)?;
            }
        }
        self.environments = self
            .environments
            .drain()
            .map(|(at, index)| Some((positions.position(at, InsertionSide::After)?, index)))
            .collect::<Option<_>>()?;
        self.literal_environments = self
            .literal_environments
            .drain()
            .map(|(at, mut range)| {
                positions.remap_range(&mut range)?;
                Some((positions.position(at, InsertionSide::After)?, range))
            })
            .collect::<Option<_>>()?;
        self.source_overrides = self
            .source_overrides
            .iter()
            .map(|&at| positions.position(at, InsertionSide::After))
            .collect::<Option<_>>()?;
        self.relation_joins = self
            .relation_joins
            .drain()
            .map(|at| positions.position(at, InsertionSide::After))
            .collect::<Option<_>>()?;
        for argument in &mut self.arguments {
            positions.remap_range(&mut argument.range)?;
            positions.remap_range(&mut argument.body)?;
        }
        self.invocations = self
            .invocations
            .drain()
            .map(|(start, invocation)| {
                Some((positions.position(start, InsertionSide::After)?, invocation))
            })
            .collect::<Option<_>>()?;
        Some(())
    }

    pub(super) fn environment_at(&self, at: usize, limit: usize) -> Option<(&MathRegion, usize)> {
        let region = &self.regions[*self.environments.get(&at)?];
        region
            .environment
            .as_ref()
            .filter(|range| range.end <= limit)
            .map(|range| (region, range.end))
    }

    pub(super) fn literal_environment_end(&self, at: usize, limit: usize) -> Option<usize> {
        self.literal_environments
            .get(&at)
            .filter(|range| range.end <= limit)
            .map(|range| range.end)
    }

    pub(crate) fn signature_at(&self, name: &str, at: usize) -> Option<math::Signature> {
        if self.source_overrides.contains(&at) {
            return None;
        }
        self.invocations
            .get(&at)
            .map(|invocation| invocation.signature)
            .or_else(|| command_signature(name))
    }

    pub(crate) fn is_overridden(&self, name: &str, at: usize) -> bool {
        self.source_overrides.contains(&at)
            || self.declared.contains(name) && !self.invocations.contains_key(&at)
    }

    pub(crate) fn arguments_at(
        &self,
        source: &str,
        at: usize,
        end: usize,
        limit: usize,
        signature: math::Signature,
    ) -> Cow<'_, [MathArgument]> {
        if let Some(invocation) = self.invocations.get(&at) {
            let arguments = &self.arguments[invocation.arguments.clone()];
            let count = arguments.partition_point(|argument| argument.range.end <= limit);
            return Cow::Borrowed(&arguments[..count]);
        }
        Cow::Owned(argument_ranges(
            source,
            invocation_cursor(source, end, signature),
            limit,
            signature,
        ))
    }
    pub(crate) fn build(
        source: &str,
        config: &CompiledConfig,
        protected: &[Range<usize>],
        parsing: &mut ParseContext<'_>,
    ) -> Result<Self, FormatError> {
        let same_protection = parsing.snapshot(source, false, false)?.protected == protected;
        let parsed = parsing.snapshot(source, same_protection, same_protection)?;
        let exposed_model = (!same_protection).then(|| {
            parsed
                .metadata
                .exposed_model(source, &config.config, protected)
        });
        let analysis = exposed_model.as_ref().map_or_else(
            || parsed.analysis(&config.config),
            |model| {
                SourceAnalysis::for_model(source, &config.config, model.protected_ranges(), model)
            },
        );
        let adjusted;
        let (tokens, blocks) = if same_protection {
            (
                parsed.tokens.as_deref().expect("math tokens"),
                parsed.blocks.as_deref().expect("math blocks"),
            )
        } else {
            let ranges = exposed_model
                .as_ref()
                .map_or(protected, |model| model.protected_ranges());
            adjusted = syntax::shared_blocks_with_analysis(source, config, ranges, &analysis)?;
            (adjusted.0.as_slice(), adjusted.1.as_slice())
        };
        let mut result = Self {
            declared: analysis.declared_commands().clone(),
            beamer: analysis.model().document_class() == Some("beamer")
                || analysis
                    .model()
                    .invocation_context_at(source.len())
                    .has_package("beamerarticle"),
            ..Self::default()
        };
        result.collect_blocks(
            source,
            config,
            blocks,
            protected,
            analysis.declared_environments(),
        );
        result.collect_invocations(source, config, analysis.model(), tokens);
        result.index_environments();
        Ok(result)
    }
    #[expect(
        clippy::too_many_lines,
        reason = "Math block classification and mode transitions are handled in one ordered traversal."
    )]
    fn collect_blocks(
        &mut self,
        source: &str,
        config: &CompiledConfig,
        blocks: &[SharedBlock],
        protected: &[Range<usize>],
        declared_environments: &HashSet<String>,
    ) {
        let mut calc_openings = HashSet::new();
        for path in blocks.iter().filter(|block| {
            block.kind == BlockKind::TikzPath
                && (crate::tikz_scan::path_command(&block.name) || block.name == "tikz-inline")
        }) {
            crate::tikz_scan::calc_openings(
                source,
                path.body.clone(),
                protected,
                &mut calc_openings,
            );
        }
        for block in blocks {
            // A surrounding formula must also skip the path of an inline picture.
            // Math in its node text still has independently collected regions.
            if block.kind == BlockKind::TikzPath
                && !block.begin.is_empty()
                && matches!(block.name.as_str(), "tikz-inline" | "tikz-scope")
            {
                self.literal_environments
                    .insert(block.begin.start, block.begin.start..block.end.end);
                continue;
            }
            // Tabular cells start in text mode even inside a display. Their
            // explicit inner math shifts are independent regions below.
            if block.kind == BlockKind::Environment
                && (block.name == "tikzcd"
                    || crate::tikz_scan::environment(&block.name)
                    || matches!(
                        block.name.as_str(),
                        "CD" | "tabular" | "tabular*" | "tabularx" | "tabulary" | "longtable"
                    ) && !config
                        .config
                        .syntax
                        .environment_arguments
                        .contains_key(&*block.name))
            {
                self.literal_environments
                    .insert(block.begin.start, block.begin.start..block.end.end);
                continue;
            }
            let special = block.kind == BlockKind::Special
                && !calc_openings.contains(&block.begin.start)
                // Coordinate arguments forwarded by macros may sit outside any
                // visible path. Keep their projection operator as one token pair.
                && !(block.name == "inlineMath"
                    && source[..block.begin.start].ends_with("{(")
                    && source[block.end.end..].starts_with(")}")
                    && source[block.body.clone()].trim_start().starts_with('(')
                    && (source[block.body.clone()].contains("-|")
                        || source[block.body.clone()].contains("|-")
                        || source[block.body.clone()].split_once(')').is_some_and(|(_, rest)| {
                            rest.trim_start().strip_prefix(['+', '-']).and_then(|offset| offset.trim().strip_prefix('(')).and_then(|offset| offset.strip_suffix(')')).is_some_and(|coordinate| coordinate.contains(','))
                        })))
                // Recovery can terminate several open math shifts at the
                // same protected boundary. Only a paired shift owns a formula.
                && !block.end.is_empty()
                && matches!(
                    block.name.as_str(),
                    "inlineMath" | "displayMath" | "displayMathTeX"
                );
            let environment = block.kind == BlockKind::Environment
                && !config
                    .config
                    .syntax
                    .environment_arguments
                    .contains_key(block.name.as_str())
                && is_math_environment(&block.name)
                && !declared_environments.contains(block.name.as_str())
                && block.name != "tikzcd";
            if special || environment {
                let mut body = block.body.clone();
                if environment {
                    let signature = crate::packages::equation_floats::header_signature(&block.name)
                        .or_else(|| math::header_signature(&block.name))
                        .or_else(|| match block.name.trim_end_matches('*') {
                            "array" | "subarray" | "alignedat" => Some("om"),
                            _ if math::alignat_environment(&block.name) => Some("m"),
                            "aligned" | "gathered" => Some("a"),
                            _ => None,
                        });
                    if let Some(signature) = signature {
                        let arguments = crate::layout::signature_argument_ranges(
                            source,
                            body.clone(),
                            signature.bytes(),
                        );
                        if let Some(last) = arguments.last() {
                            body.start = last.end;
                        }
                    }
                    // An opening label belongs to the authored environment header,
                    // whether it shares the begin line or occupies its own line.
                    // Keep it outside formula joining and display wrapping.
                    let start = crate::trivia::skip_until(source, body.start, body.end);
                    if let Some(("label", after)) = syntax::command_at(source, start)
                        && let Some(end) =
                            syntax::arguments::signature_end(&source[..body.end], after, "m")
                    {
                        body.start = end;
                    }
                }
                let display = match (block.kind, block.name.as_str()) {
                    (BlockKind::Environment, "equation") => Some("equation"),
                    (BlockKind::Environment, "equation*") => Some("equation*"),
                    (BlockKind::Environment, "displaymath") => Some("displaymath"),
                    (BlockKind::Special, "displayMathTeX") => Some("$$"),
                    (BlockKind::Special, "displayMath") => Some("displayMath"),
                    _ => None,
                }
                .map(|name| DisplayOpening {
                    start: block.begin.start,
                    name,
                });
                self.regions.push(MathRegion {
                    continuation_signs: environment
                        && matches!(block.name.as_str(), "align" | "align*"),
                    align_annotations: environment
                        && crate::alignment::aligns_annotations(
                            config,
                            &block.name,
                            &source[block.body.start..body.start],
                        ),
                    body,
                    display,
                    environment: environment.then_some(block.begin.start..block.end.end),
                    text_cases: environment && math::text_case_column(&block.name),
                });
            }
        }
    }
    fn collect_invocations(
        &mut self,
        source: &str,
        config: &CompiledConfig,
        model: &SourceModel,
        tokens: &[syntax::LayoutToken],
    ) {
        for token in tokens {
            if token.kind != TokenKind::Command {
                continue;
            }
            let Some((name, end)) = model
                .control_at(token.span.start)
                .or_else(|| syntax::command_at(source, token.span.start))
            else {
                continue;
            };
            let name = name.trim_end_matches('*');
            let inferred_signature = model.inferred_math_signature_at(token.span.start);
            let source_override = model
                .invocation_rule(token.span.start)
                .is_some_and(|rule| rule.origin != RuleOrigin::Builtin);
            if config.config.syntax.commands.contains_key(name)
                || source_override && inferred_signature.is_none()
            {
                self.source_overrides.insert(token.span.start);
                continue;
            }
            if name == "Join" && !source_override {
                let context = model.invocation_context_at(token.span.start);
                if !context.has_package("unicode-math")
                    && ["latexsym", "amsfonts", "amssymb"]
                        .iter()
                        .any(|pkg| context.has_package(pkg))
                {
                    self.relation_joins.insert(token.span.start);
                }
            }
            let signature = inferred_signature.or_else(|| {
                crate::packages::context_math_signature(
                    name,
                    &model.invocation_context_at(token.span.start),
                )
                .or_else(|| command_signature(name))
            });
            let Some(signature) = signature else {
                continue;
            };
            let end = invocation_cursor(source, end, signature);
            let start = self.arguments.len();
            if let Some(slots) = model.invocation_argument_ranges_at(token.span.start) {
                self.arguments.extend(slots.iter().filter_map(|slot| {
                    Some(MathArgument {
                        range: slot.range.clone(),
                        body: slot.body.clone(),
                        domain: *signature.domains.as_bytes().get(slot.slot)?,
                    })
                }));
            } else {
                append_arguments(source, end, source.len(), signature, &mut self.arguments);
            }
            let invocation_arguments = start..self.arguments.len();
            for argument in &self.arguments[invocation_arguments.clone()] {
                if argument.domain == b'M' {
                    self.regions.push(MathRegion {
                        body: argument.body.clone(),
                        display: None,
                        environment: None,
                        text_cases: false,
                        align_annotations: false,
                        continuation_signs: false,
                    });
                }
            }
            self.invocations.insert(
                token.span.start,
                MathInvocation {
                    signature,
                    arguments: invocation_arguments,
                },
            );
        }
    }
    fn index_environments(&mut self) {
        self.regions
            .sort_by_key(|region| (region.body.start, Reverse(region.body.end)));
        self.regions.dedup_by(|left, right| left.body == right.body);
        for (index, region) in self.regions.iter().enumerate() {
            if let Some(range) = &region.environment {
                self.environments.entry(range.start).or_insert(index);
            }
        }
    }
}

pub fn is_math_environment(name: &str) -> bool {
    math::core_environment(name)
        || math::is_math_environment(name)
        || matches!(name, "empheq" | "numcases" | "subnumcases")
}

pub fn command_signature(name: &str) -> Option<math::Signature> {
    math::command(name).or_else(|| core_command_signature(name))
}

pub(super) fn core_command_signature(name: &str) -> Option<math::Signature> {
    let (shape, domains) = match name.trim_end_matches('*') {
        "frac" | "dfrac" | "tfrac" | "binom" | "dbinom" | "tbinom" | "overset" | "underset"
        | "stackrel" => ("mm", "MM"),
        "mathchoice" => ("mmmm", "MMMM"),
        "sqrt" => ("om", "MM"),
        "ensuremath" | "boxed" | "substack" | "mathbin" | "mathrel" | "mathop" | "mathord"
        | "mathopen" | "mathclose" | "mathpunct" | "mathinner" => ("m", "M"),
        "mathrm" | "mathit" | "mathbf" | "mathsf" | "mathtt" | "mathnormal" | "mathcal"
        | "mathbb" | "mathfrak" | "mathscr" | "boldsymbol" | "bm" | "pmb" | "hat" | "widehat"
        | "check" | "breve" | "acute" | "grave" | "tilde" | "widetilde" | "bar" | "vec" | "dot"
        | "ddot" | "dddot" | "ddddot" | "overline" | "underline" | "overbrace" | "underbrace"
        | "overrightarrow" | "overleftarrow" | "overleftrightarrow" | "underrightarrow"
        | "underleftarrow" | "vphantom" | "hphantom" | "phantom" | "smash" => ("m", "I"),
        "text" | "textrm" | "textsf" | "texttt" | "textnormal" | "textbf" | "textit" | "textmd"
        | "textup" | "textsl" | "emph" | "mbox" | "hbox" | "operatorname" | "label" | "tag"
        | "ref" | "eqref" | "hspace" | "mspace" | "vspace" | "kern" | "mkern" => ("m", "U"),
        "qopname" => ("mmm", "UUU"),
        "sideset" => ("mmm", "MMM"),
        _ => return None,
    };
    Some(math::Signature { shape, domains })
}

#[derive(Clone)]
pub struct MathArgument {
    pub range: Range<usize>,
    pub body: Range<usize>,
    pub domain: u8,
}

pub fn invocation_cursor(source: &str, end: usize, signature: math::Signature) -> usize {
    syntax::arguments::invocation_cursor(source, end, signature.shape)
}

/// Locate all argument kinds through the shared signature parser.
pub fn argument_ranges(
    source: &str,
    cursor: usize,
    limit: usize,
    signature: math::Signature,
) -> Vec<MathArgument> {
    let mut arguments = Vec::new();
    append_arguments(source, cursor, limit, signature, &mut arguments);
    arguments
}

fn append_arguments(
    source: &str,
    cursor: usize,
    limit: usize,
    signature: math::Signature,
    arguments: &mut Vec<MathArgument>,
) {
    let Some(shape) = syntax::xparse::Signature::parse(signature.shape) else {
        return;
    };
    let checkpoint = arguments.len();
    let end = shape.scan(source, cursor..limit, |slot, _| {
        if let Some(&domain) = signature.domains.as_bytes().get(slot.slot) {
            arguments.push(MathArgument {
                range: slot.range,
                body: slot.body,
                domain,
            });
        }
    });
    if end.is_none() {
        arguments.truncate(checkpoint);
    }
}
