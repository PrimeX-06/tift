use super::Block;
use crate::CompiledConfig;
use crate::parse_context::ParsedText;
use crate::syntax::{self, BlockKind};
use std::collections::BTreeMap;

/// Package-specific continuation columns keyed by the first byte of each line.
pub(super) fn line_prefixes(
    source: &str,
    config: &CompiledConfig,
    parsed: &ParsedText,
    blocks: &[Block],
    spaces: &str,
    splits: &mut Vec<(std::ops::Range<usize>, String)>,
    relative: &mut BTreeMap<usize, (usize, usize)>,
) -> BTreeMap<usize, String> {
    let mut prefixes = BTreeMap::new();
    if !source.contains(r"\addplot") && !source.contains(r"\alt") {
        return prefixes;
    }
    let analysis = parsed.analysis(&config.config);
    let pgfplots = PgfplotsContext {
        source,
        config,
        blocks,
        spaces,
        analysis: &analysis,
        parsed,
    };
    pgfplots_continuations(&pgfplots, splits, relative);
    grammar_alternatives(
        source,
        config,
        blocks,
        spaces,
        &analysis,
        parsed,
        &mut prefixes,
    );
    prefixes
}

struct PgfplotsContext<'a> {
    source: &'a str,
    config: &'a CompiledConfig,
    blocks: &'a [Block],
    spaces: &'a str,
    analysis: &'a crate::source_analysis::SourceAnalysis<'a>,
    parsed: &'a ParsedText,
}

fn pgfplots_continuations(
    context: &PgfplotsContext<'_>,
    splits: &mut Vec<(std::ops::Range<usize>, String)>,
    relative: &mut BTreeMap<usize, (usize, usize)>,
) {
    let source = context.source;
    let config = context.config;
    let blocks = context.blocks;
    let analysis = context.analysis;
    let commands = analysis.declared_commands();
    if !source.contains(r"\addplot")
        || commands.contains("addplot")
        || commands.contains("addlegendentry")
        || config.config.syntax.commands.contains_key("addplot")
        || config.config.syntax.commands.contains_key("addlegendentry")
    {
        return;
    }
    let environments = analysis.declared_environments();
    let commands: Vec<_> = blocks
        .iter()
        .filter(|block| {
            block.kind == BlockKind::Command
                && matches!(block.name.as_str(), "addplot" | "addlegendentry")
        })
        .collect();
    if commands.len() < 2 {
        return;
    }
    // Projected commands can be appended out of source order.
    let ordered = commands.is_sorted_by_key(|block| block.begin.start);
    for axis in blocks.iter().filter(|block| {
        block.kind == BlockKind::Environment
            && matches!(
                block.name.as_str(),
                "axis"
                    | "semilogxaxis"
                    | "semilogyaxis"
                    | "loglogaxis"
                    | "polaraxis"
                    | "ternaryaxis"
                    | "smithchartaxis"
                    | "smithchart"
            )
            && !environments.contains(block.name.as_str())
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key(block.name.as_str())
            && analysis
                .model()
                .invocation_context_at(block.begin.start)
                .has_package("pgfplots")
    }) {
        let candidates = if ordered {
            let first = commands.partition_point(|block| block.begin.start < axis.body.start);
            let last = commands.partition_point(|block| block.begin.start <= axis.body.end);
            &commands[first..last]
        } else {
            &commands[..]
        };
        align_axis_candidates(context, axis, candidates, splits, relative);
    }
}

fn align_axis_candidates(
    context: &PgfplotsContext<'_>,
    axis: &Block,
    commands: &[&Block],
    splits: &mut Vec<(std::ops::Range<usize>, String)>,
    relative: &mut BTreeMap<usize, (usize, usize)>,
) {
    let source = context.source;
    let analysis = context.analysis;
    let parsed = context.parsed;
    let indent = &context.config.config.indent;
    let candidates = commands
        .iter()
        .copied()
        .filter(|block| block.begin.start >= axis.body.start && block.end.end <= axis.body.end);
    let mut previous = None;
    for legend in candidates {
        let Some(plot) = previous.replace(legend) else {
            continue;
        };
        if plot.name != "addplot" || legend.name != "addlegendentry" {
            continue;
        }
        let Some(plot_at) = source[plot.begin.start..plot.end.end]
            .find(r"\addplot")
            .map(|offset| plot.begin.start + offset)
        else {
            continue;
        };
        let Some(legend_at) = source[legend.begin.start..legend.end.end]
            .find(r"\addlegendentry")
            .map(|offset| legend.begin.start + offset)
        else {
            continue;
        };
        let plot_context = analysis.model().invocation_context_at(plot_at);
        let legend_context = analysis.model().invocation_context_at(legend_at);
        if !plot_context.has_package("pgfplots")
            || !legend_context.has_package("pgfplots")
            || syntax::overlaps(&(legend_at..legend.end.end), &parsed.protected)
        {
            continue;
        }
        let Some(semicolon) = source[plot.end.end..legend_at]
            .find(';')
            .map(|at| plot.end.end + at)
        else {
            continue;
        };
        let separator = &source[semicolon + 1..legend_at];
        if separator.contains('%') || has_blank_line(separator) || !separator.trim().is_empty() {
            continue;
        }
        let plot_line = source[..plot_at].rfind('\n').map_or(0, |at| at + 1);
        let column = source[plot_line..plot_at].chars().count();
        let unit = indent
            .unit_with_spaces("environment", "axis", context.spaces)
            .chars()
            .count();
        let target = (column + unit).min(indent.maximum.unwrap_or(usize::MAX));
        let legend_line = source[..legend_at].rfind('\n').map_or(0, |at| at + 1);
        if legend_line == plot_line {
            splits.push((
                semicolon + 1..legend_at,
                format!("\n{}", " ".repeat(target)),
            ));
        } else {
            relative.insert(legend_line, (plot_line, unit));
        }
    }
}

fn grammar_alternatives(
    source: &str,
    config: &CompiledConfig,
    blocks: &[Block],
    spaces: &str,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    parsed: &ParsedText,
    prefixes: &mut BTreeMap<usize, String>,
) {
    let commands = analysis.declared_commands();
    let environments = analysis.declared_environments();
    if !source.contains(r"\alt")
        || commands.contains("alt")
        || config.config.syntax.commands.contains_key("alt")
        || environments.contains("grammar")
        || config
            .config
            .syntax
            .environment_arguments
            .contains_key("grammar")
    {
        return;
    }
    let indent = &config.config.indent;
    let unit = indent.unit_with_spaces("environment", "grammar", spaces);
    let lines: Vec<_> = parsed.document.lines().collect();
    for grammar in blocks.iter().filter(|block| {
        block.kind == BlockKind::Environment
            && block.name == "grammar"
            && analysis
                .model()
                .invocation_context_at(block.begin.start)
                .has_package("syntax")
    }) {
        let mut production_column = None;
        let first_line = lines.partition_point(|(offset, _)| *offset < grammar.body.start);
        for &(offset, line) in &lines[first_line..] {
            if offset >= grammar.body.end {
                break;
            }
            let first = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
            let body = line.trim_end_matches(['\r', '\n']);
            if body.trim().is_empty() {
                production_column = None;
                continue;
            }
            if body.trim_start().starts_with('%') {
                production_column = None;
                continue;
            }
            if syntax::overlaps(&(offset..offset + line.len()), &parsed.protected) {
                production_column = None;
                continue;
            }
            if let Some(("alt", _)) = syntax::command_at(source, first) {
                if let Some(column) = production_column {
                    prefixes.insert(offset, " ".repeat(column));
                }
                continue;
            }
            if let Some(rhs) = body.find("::=") {
                let rhs_start = offset + rhs + 3;
                let rhs_start = rhs_start + source[rhs_start..offset + body.len()].len()
                    - source[rhs_start..offset + body.len()]
                        .trim_start_matches([' ', '\t'])
                        .len();
                let structural_column = unit.chars().count();
                let column = structural_column + source[first..rhs_start].chars().count();
                production_column =
                    Some(if indent.maximum.is_some_and(|maximum| column > maximum) {
                        structural_column
                    } else {
                        column
                    });
            } else {
                production_column = None;
            }
        }
    }
}

fn has_blank_line(text: &str) -> bool {
    text.match_indices('\n').any(|(at, _)| {
        text[at + 1..]
            .trim_start_matches([' ', '\t', '\r'])
            .starts_with('\n')
    })
}
