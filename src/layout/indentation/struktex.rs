use super::{Block, BlockKind, CompiledConfig, ParsedText};
use crate::layout::environment_argument_range;
use crate::source_analysis::SourceAnalysis;
use crate::syntax;
use std::ops::Range;

fn delimiter_arguments(name: &str) -> Option<usize> {
    Some(match name {
        "while" | "until" | "switch" => 1,
        "case" => 4,
        "ifthenelse" => 5,
        "forever" | "dfr" | "foreverend" | "dfrend" | "whileend" | "untilend" | "caseend"
        | "change" | "ifend" => 0,
        _ => return None,
    })
}

fn conditional_ranges(source: &str, analysis: &SourceAnalysis<'_>) -> Vec<Range<usize>> {
    let mut ranges: Vec<_> = analysis
        .model()
        .conditionals()
        .iter()
        .map(|c| c.span.clone())
        .collect();
    let mut opens = Vec::new();
    for token in analysis.model().tokens() {
        if token.kind != crate::lexical_index::SourceTokenKind::Control {
            continue;
        }
        let name = &source[token.span.clone()];
        // Unknown document-local tests can enclose a package loader too.
        if name.starts_with(r"\if") && !matches!(name, r"\ifthenelse" | r"\ifend") {
            opens.push(token.span.start);
        } else if name == r"\fi"
            && let Some(start) = opens.pop()
        {
            ranges.push(start..token.span.end);
        }
    }
    ranges.extend(opens.into_iter().map(|start| start..source.len()));
    crate::ranges::merge_ranges(&mut ranges);
    ranges
}

fn overridden(
    name: &str,
    at: usize,
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> bool {
    super::numbered::custom_command(name, config, analysis)
        || analysis
            .model()
            .invocation_rule(at)
            .is_some_and(|rule| rule.origin != crate::source_model::RuleOrigin::Builtin)
}

struct Frame<'a> {
    opener: &'a Block,
    start: usize,
    branches: Vec<Range<usize>>,
}

fn header_end(source: &str, mut at: usize, limit: usize, count: usize) -> Option<usize> {
    if let Some(option) = environment_argument_range(source, at, limit, b'o') {
        at = option.end;
    }
    for _ in 0..count {
        at = environment_argument_range(source, at, limit, b'g')?.end;
    }
    Some(at)
}

#[expect(
    clippy::too_many_lines,
    reason = "Structure commands update the same indentation stack in source order."
)]
pub(super) fn project(
    source: &str,
    config: &CompiledConfig,
    parsed: &ParsedText,
    blocks: &[Block],
    projected: &mut Option<Vec<Block>>,
) {
    if !source.contains("struktogramm") {
        return;
    }
    let analysis = parsed.analysis(&config.config);
    if analysis.declared_environments().contains("struktogramm")
        || config
            .config
            .syntax
            .environment_arguments
            .contains_key("struktogramm")
        || config
            .config
            .indent
            .unit("environment", "struktogramm")
            .is_empty()
    {
        return;
    }
    let conditional = conditional_ranges(source, &analysis);
    let mut stack = Vec::<Frame<'_>>::new();
    let mut diagram = None;
    let mut header = 0;
    for (index, block) in blocks.iter().enumerate() {
        if block.kind == BlockKind::Environment && block.name == "struktogramm" {
            stack.clear();
            let definite = analysis
                .model()
                .invocation_context_at(block.begin.start)
                .package_position("struktex")
                .is_some_and(|load| !syntax::is_protected(load, &conditional));
            // A hidden or overridden delimiter can change nesting. Reject the
            // whole diagram before committing any of its paired bodies.
            let tokens = analysis.model().tokens();
            let first = tokens.partition_point(|token| token.span.start < block.body.start);
            let last = tokens.partition_point(|token| token.span.start < block.body.end);
            let guarded = syntax::is_protected(block.begin.start, &conditional)
                || tokens[first..last].iter().any(|token| {
                    if token.kind == crate::lexical_index::SourceTokenKind::Opaque {
                        return source[token.span.clone()].split('\\').skip(1).any(|part| {
                            let name = part
                                .split(|c: char| !c.is_ascii_alphabetic())
                                .next()
                                .unwrap_or_default();
                            delimiter_arguments(name).is_some()
                        });
                    }
                    token.kind == crate::lexical_index::SourceTokenKind::Control
                        && source[token.span.clone()]
                            .strip_prefix('\\')
                            .is_some_and(|name| {
                                delimiter_arguments(name).is_some()
                                    && overridden(name, token.span.start, config, &analysis)
                            })
                });
            diagram = (definite && !guarded).then_some(index);
            header = super::super::environment_header_end(
                source,
                block.body.clone(),
                &block.name,
                &config.config,
                &analysis,
            );
            continue;
        }
        let Some(owner) = diagram else { continue };
        let at = block.begin.start;
        if block.kind != BlockKind::Command || block.parent != Some(owner) || at < header {
            continue;
        }
        let name = block.name.as_str();
        let Some(count) = delimiter_arguments(name) else {
            continue;
        };
        if count > 0 || matches!(name, "forever" | "dfr") {
            let Some(end) = header_end(source, block.begin.end, blocks[owner].body.end, count)
            else {
                continue;
            };
            header = end;
            if name != "switch" {
                stack.push(Frame {
                    opener: block,
                    start: block.begin.end,
                    branches: Vec::new(),
                });
                continue;
            }
        }
        let Some(frame) = stack.last_mut() else {
            continue;
        };
        match (frame.opener.name.as_str(), name) {
            ("case", "switch") | ("ifthenelse", "change") => {
                frame.branches.push(frame.start..at);
                frame.start = block.begin.end;
            }
            ("while", "whileend")
            | ("until", "untilend")
            | ("forever", "foreverend")
            | ("dfr", "dfrend")
            | ("case", "caseend")
            | ("ifthenelse", "ifend") => {
                // Commit only paired bodies, including any continued header arguments.
                let mut closed = stack.pop().expect("matched frame");
                closed.branches.push(closed.start..at);
                let output = projected.get_or_insert_with(|| blocks.to_vec());
                for body in closed.branches {
                    output.push(Block {
                        kind: BlockKind::Special,
                        name: closed.opener.name.clone(),
                        begin: closed.opener.begin.clone(),
                        end: body.end..body.end,
                        body,
                        parent: Some(owner),
                        branches: Vec::new(),
                    });
                }
            }
            _ => (),
        }
    }
}
