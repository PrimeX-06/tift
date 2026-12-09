//! Numbered outlines and critical-edition paragraphs share the structural indent pass.
use crate::CompiledConfig;
use crate::parse_context::ParsedText;
use crate::source_analysis::SourceAnalysis;
use crate::syntax::{self, BlockKind, SharedBlock as Block};
use std::ops::Range;

fn custom_command(name: &str, config: &CompiledConfig, analysis: &SourceAnalysis<'_>) -> bool {
    analysis.declared_commands().contains(name)
        || config.config.syntax.commands.contains_key(name)
        || config
            .config
            .protect
            .commands
            .iter()
            .any(|entry| entry == name)
        || config
            .config
            .syntax
            .command_import_events
            .iter()
            .any(|event| event.commands.contains_key(name))
}

// An undeclared document-local conditional can surround a loader even though
// the semantic index cannot assign a meaning to its opening control sequence.
fn conditional_ranges(source: &str, analysis: &SourceAnalysis<'_>) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    if source.contains(r"\fi") {
        let mut opens = Vec::new();
        for token in analysis.model().tokens() {
            if token.kind != crate::lexical_index::SourceTokenKind::Control {
                continue;
            }
            let name = &source[token.span.clone()];
            if name.starts_with(r"\if") {
                opens.push(token.span.start);
            } else if name == r"\fi"
                && let Some(start) = opens.pop()
            {
                ranges.push(start..token.span.end);
            }
        }
    }
    ranges.extend(
        analysis
            .model()
            .conditionals()
            .iter()
            .map(|c| c.span.clone()),
    );
    crate::ranges::merge_ranges(&mut ranges);
    ranges
}

fn definite_package(
    analysis: &SourceAnalysis<'_>,
    at: usize,
    name: &str,
    conditional: &[Range<usize>],
) -> bool {
    analysis
        .model()
        .invocation_context_at(at)
        .package_position(name)
        .is_some_and(|load| {
            !syntax::is_protected(load, conditional) && !syntax::is_protected(at, conditional)
        })
}

fn starts_line(source: &str, at: usize) -> bool {
    source[syntax::line_start(source, at)..at]
        .bytes()
        .all(|b| matches!(b, b' ' | b'\t'))
}

// Ignore command operands, groups, math and conditionals, where the spelling
// of a marker need not describe a running paragraph or list item.
const fn text_scope(mut parent: Option<usize>, blocks: &[Block]) -> bool {
    while let Some(index) = parent {
        let owner = &blocks[index];
        if !matches!(
            owner.kind,
            BlockKind::Environment | BlockKind::Heading | BlockKind::Item
        ) {
            return false;
        }
        parent = owner.parent;
    }
    true
}

pub(super) fn outline_depths(
    source: &str,
    blocks: &[Block],
    parsed: &ParsedText,
    config: &CompiledConfig,
    mut add: impl FnMut(usize, usize),
) {
    let analysis = parsed.analysis(&config.config);
    if analysis.declared_environments().contains("outline")
        || config
            .config
            .syntax
            .environment_arguments
            .contains_key("outline")
        || ["outline", "endoutline", "1", "2", "3", "4"]
            .iter()
            .any(|name| custom_command(name, config, &analysis))
    {
        return;
    }
    let conditional = conditional_ranges(source, &analysis);
    for block in blocks {
        let depth = match block.name.as_str() {
            "2" => 1,
            "3" => 2,
            "4" => 3,
            _ => continue,
        };
        let Some(owner) = block.parent.map(|i| &blocks[i]) else {
            continue;
        };
        if block.kind == BlockKind::Command
            && owner.kind == BlockKind::Environment
            && owner.name == "outline"
            && starts_line(source, block.begin.start)
            && text_scope(owner.parent, blocks)
            && !syntax::overlaps(&block.begin, &parsed.protected)
            && !syntax::is_protected(block.begin.start, &conditional)
            && definite_package(&analysis, owner.begin.start, "outlines", &conditional)
        {
            add(block.begin.start, depth);
        }
    }
}

pub(super) fn reledmac_bodies(
    source: &str,
    blocks: &[Block],
    protected: &[Range<usize>],
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
    mut add: impl FnMut(&Block, Range<usize>),
) {
    if ["beginnumbering", "endnumbering", "pstart", "pend"]
        .iter()
        .any(|name| custom_command(name, config, analysis))
    {
        return;
    }
    let conditional = conditional_ranges(source, analysis);
    let mut section: Option<&Block> = None;
    let mut paragraph: Option<&Block> = None;
    let mut completed: Vec<(&Block, Range<usize>)> = Vec::new();
    let mut nested = 0usize;
    let mut valid = false;
    for block in blocks
        .iter()
        .filter(|block| block.kind == BlockKind::Command)
    {
        let name = block.name.as_str();
        if !matches!(
            name,
            "beginnumbering"
                | "endnumbering"
                | "pstart"
                | "pend"
                | "pausenumbering"
                | "resumenumbering"
                | "autopar"
        ) {
            continue;
        }
        if !text_scope(block.parent, blocks) {
            continue;
        }
        let tail = source[block.begin.end..syntax::line_end(source, block.begin.end)].trim();
        let standalone =
            starts_line(source, block.begin.start) && (tail.is_empty() || tail.starts_with('%'));
        if name == "beginnumbering" {
            if section.is_some() {
                nested += 1;
                valid = false;
            } else {
                section = Some(block);
                valid = standalone
                    && definite_package(analysis, block.begin.start, "reledmac", &conditional);
            }
            continue;
        }
        let Some(start) = section else { continue };
        valid &= standalone && block.parent == start.parent;
        match name {
            "endnumbering" if nested > 0 => nested -= 1,
            "endnumbering" => {
                let span = start.begin.start..block.begin.end;
                if valid
                    && paragraph.is_none()
                    && !syntax::overlaps(&span, protected)
                    && !syntax::overlaps(&span, &conditional)
                {
                    add(start, start.begin.end..block.begin.start);
                    for (open, body) in &completed {
                        add(open, body.clone());
                    }
                }
                section = None;
                paragraph = None;
                completed.clear();
            }
            "pstart" => {
                valid &= paragraph.is_none();
                paragraph = Some(block);
            }
            "pend" => {
                if let Some(open) = paragraph.take() {
                    completed.push((open, open.begin.end..block.begin.start));
                } else {
                    valid = false;
                }
            }
            _ => valid = false,
        }
    }
}
