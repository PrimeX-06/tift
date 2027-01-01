//! Closed literal subset of the `TikZ` graphs reader. Loading evidence and layout
//! are derived from the same immutable source/model pair.

use std::ops::Range;

use crate::block_storage::{BlockName, StructuralBlock as Block};
use crate::edit_plan::RuleEdits;
use crate::source_analysis::SourceAnalysis;
use crate::source_model::{RuleOrigin, SourceModel};
use crate::syntax::{self, BlockKind};
use crate::{CompiledConfig, tikz_scan};

struct Graph {
    begin: Range<usize>,
    body: Range<usize>,
    end: Range<usize>,
    load: Range<usize>,
}

fn space(source: &str, mut at: usize) -> usize {
    while source
        .as_bytes()
        .get(at)
        .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    {
        at += 1;
    }
    at
}

fn literal(source: &str, at: &mut usize, value: &str) -> Option<usize> {
    *at = space(source, *at);
    let start = *at;
    if !source.get(start..)?.starts_with(value) {
        return None;
    }
    *at += value.len();
    Some(start)
}

fn operand(source: &str, at: &mut usize, command: &str, value: &str) -> Option<Range<usize>> {
    *at = space(source, *at);
    let start = *at;
    let (name, end) = syntax::command_at(source, start)?;
    if name != command {
        return None;
    }
    *at = end;
    literal(source, at, value)?;
    Some(start..*at)
}

/// Prove an entire small document, not the presence of a loader substring.
/// Unknown commands anywhere, local groups, class/package options, settings,
/// imports, conditionals and later redefinitions all fail this grammar.
fn document(source: &str) -> Option<Graph> {
    let mut at = space(source, 0);
    let has_document_class =
        syntax::command_at(source, at).is_some_and(|(name, _)| name == "documentclass");
    if has_document_class {
        operand(source, &mut at, "documentclass", "{article}")?;
    }
    let load = operand(source, &mut at, "usepackage", "{tikz}")?;
    operand(source, &mut at, "usetikzlibrary", "{graphs}")?;
    if has_document_class {
        operand(source, &mut at, "begin", "{document}")?;
    }
    operand(source, &mut at, "begin", "{tikzpicture}")?;
    at = space(source, at);
    let start = at;
    let (name, command_end) = syntax::command_at(source, at)?;
    if name != "graph" {
        return None;
    }
    at = command_end;
    let open = literal(source, &mut at, "{")?;
    let close = source.get(at..)?.find('}')? + at;
    statement_starts(source, at..close)?;
    at = close + 1;
    literal(source, &mut at, ";")?;
    let finish = at;
    operand(source, &mut at, "end", "{tikzpicture}")?;
    if has_document_class {
        operand(source, &mut at, "end", "{document}")?;
    }
    if space(source, at) != source.len() {
        return None;
    }
    Some(Graph {
        begin: start..open + 1,
        body: open + 1..close,
        end: close..finish,
        load,
    })
}

/// ASCII identifiers and optional literal -> chains, each terminated by its
/// original semicolon. At least two statements and existing boundary whitespace
/// are required. Options, labels, macros, comments and nested graphs fail closed.
fn statement_starts(source: &str, body: Range<usize>) -> Option<Vec<usize>> {
    let mut at = body.start;
    let mut starts = Vec::new();
    loop {
        let next = space(source, at);
        if next == at || next > body.end {
            return None;
        }
        at = next;
        if at == body.end {
            return (starts.len() >= 2).then_some(starts);
        }
        starts.push(at);
        loop {
            if !source.as_bytes().get(at)?.is_ascii_alphabetic() {
                return None;
            }
            at += 1;
            while at < body.end && source.as_bytes()[at].is_ascii_alphanumeric() {
                at += 1;
            }
            at = space(source, at);
            if at >= body.end {
                return None;
            }
            if source.as_bytes()[at] == b';' {
                at += 1;
                break;
            }
            if !source[at..body.end].starts_with("->") {
                return None;
            }
            at = space(source, at + 2);
        }
    }
}

fn source_regions_clear(source: &str, protected: &[Range<usize>], model: &SourceModel) -> bool {
    let all = 0..source.len();
    !syntax::overlaps(&all, protected)
        && !syntax::overlaps(&all, model.lexical_protection())
        && !syntax::overlaps(&all, model.protected_ranges())
        && !syntax::overlaps(&all, model.opaque_ranges())
        && !syntax::overlaps(&all, model.stored_argument_ranges())
        && model.declarations().is_empty()
        && model.environment_declarations().is_empty()
        && model.conditionals().is_empty()
}

fn configured_context(config: &CompiledConfig) -> bool {
    let syntax = &config.config.syntax;
    !syntax.package_load_events.is_empty()
        || !syntax.command_import_events.is_empty()
        || !syntax.environment_alias_events.is_empty()
        || !syntax.environment_argument_events.is_empty()
        || !syntax.verbatim_environment_events.is_empty()
        || !syntax.inferred_environment_aliases.is_empty()
        || !syntax.inferred_environment_arguments.is_empty()
        || !syntax.environment_aliases.is_empty()
        || !syntax.entry_short_verbs.is_empty()
        || syntax.command_pattern.is_some()
        || syntax.environment_pattern.is_some()
        || syntax.condition_pattern.is_some()
        || syntax.argument_between.is_some()
}

fn option_end(source: &str, at: usize) -> Option<usize> {
    if source.as_bytes().get(at) == Some(&b'[') {
        tikz_scan::group_end(source, at, source.len(), &[])
    } else {
        Some(at)
    }
}

fn gap(source: &str, start: usize, edits: &mut RuleEdits) -> usize {
    let end = space(source, start);
    let old = &source[start..end];
    if old != " " && !old.contains(['\r', '\n']) {
        edits.edits.replace(start..end, " ");
    }
    end
}

// Read a literal set as a sequence of nodes and connectors. Only braces in
// node position introduce sets. Options and quoted labels have their own grammar.
fn node_set(source: &str, open: usize, depth: usize, edits: &mut RuleEdits) -> Option<usize> {
    if depth >= 32 || source.as_bytes().get(open) != Some(&b'{') {
        return None;
    }
    let bytes = source.as_bytes();
    let mut at = space(source, open + 1);
    loop {
        let mut end = match bytes.get(at)? {
            b'{' => node_set(source, at, depth + 1, edits)?,
            b'"' => {
                let label = source[at + 1..].split_once('"')?.0;
                if label.contains(['\\', '{', '}', '%']) {
                    return None;
                }
                at + label.len() + 2
            }
            _ => {
                if source[at..].starts_with("subgraph ") {
                    at = space(source, at + "subgraph".len());
                }
                let end = source[at..].find(|c: char| !c.is_alphanumeric() && c != '_')? + at;
                if end == at {
                    return None;
                }
                end
            }
        };
        at = space(source, end);
        if bytes.get(at) == Some(&b'[') {
            gap(source, end, edits);
            end = option_end(source, at)?;
            at = space(source, end);
        }
        match bytes.get(at)? {
            b'}' => return Some(at + 1),
            b',' | b';' => {
                let next = space(source, at + 1);
                if bytes.get(next) == Some(&b'}') {
                    return Some(next + 1);
                }
                if bytes[at] == b',' {
                    gap(source, at + 1, edits);
                }
                at = next;
            }
            _ => {
                let edge = ["<->", "->", "<-", "--"]
                    .into_iter()
                    .find(|edge| source[at..].starts_with(edge))?;
                gap(source, end, edits);
                // Edge options attach directly to the operator, as in ->[red] b.
                let end = at + edge.len();
                let options = space(source, end);
                let after = if bytes.get(options) == Some(&b'[') {
                    option_end(source, options)?
                } else {
                    end
                };
                at = gap(source, after, edits);
            }
        }
    }
}

#[derive(Default)]
struct LibraryView {
    graphs_from: Option<usize>,
}

impl LibraryView {
    fn observe(&mut self, source: &str, model: &SourceModel, pos: usize, start: usize) {
        if self.graphs_from.is_some() || !model.invocation_context_at(pos).has_package("tikz") {
            return;
        }
        let Some((names, _)) = source[start..]
            .strip_prefix('{')
            .and_then(|rest| rest.split_once('}'))
        else {
            return;
        };
        if !names.contains(['{', '%', '\\'])
            && names
                .split(',')
                .any(|name| matches!(name.trim(), "graphs" | "graphs.standard"))
            && !syntax::is_protected(pos, model.stored_argument_ranges())
            && !syntax::is_protected(pos, model.opaque_ranges())
            && !syntax::is_protected(pos, model.protected_ranges())
            && !model
                .declarations()
                .iter()
                .any(|declaration| declaration.span.contains(&pos))
            && !model
                .environment_declarations()
                .iter()
                .any(|declaration| declaration.span.contains(&pos))
            && !model
                .conditionals()
                .iter()
                .any(|branch| branch.span.contains(&pos))
        {
            self.graphs_from = Some(start + names.len() + 2);
        }
    }

    fn graphs_at(&self, pos: usize) -> bool {
        self.graphs_from.is_some_and(|start| start <= pos)
    }
}

pub(super) struct GraphReader<'a> {
    source: &'a str,
    protected: &'a [Range<usize>],
    model: Option<&'a SourceModel>,
    libraries: LibraryView,
    inline: Option<usize>,
    through: usize,
    pub(super) plan: RuleEdits,
}

impl<'a> GraphReader<'a> {
    pub(super) fn new(
        source: &'a str,
        config: &CompiledConfig,
        analysis: &'a SourceAnalysis<'_>,
        protected: &'a [Range<usize>],
    ) -> Self {
        let declared = analysis.declared_commands();
        let active = config.config.tikz_spacing()
            && source.contains(r"\graph")
            && !configured_context(config)
            && !["graph", "tikz", "usetikzlibrary"].iter().any(|name| {
                declared.contains(*name) || config.config.syntax.commands.contains_key(*name)
            });
        Self {
            source,
            protected,
            model: active.then(|| analysis.model()),
            libraries: LibraryView::default(),
            inline: None,
            through: 0,
            plan: RuleEdits::default(),
        }
    }

    pub(super) fn observe(&mut self, pos: usize, name: &str, end: usize) {
        let Some(model) = self.model else {
            return;
        };
        if pos < self.through || !matches!(name, "graph" | "tikz" | "usetikzlibrary") {
            return;
        }
        let source = self.source;
        let start = space(source, end);
        match name {
            "usetikzlibrary" => self.libraries.observe(source, model, pos, start),
            "tikz" => self.inline = option_end(source, start).map(|after| space(source, after)),
            "graph"
                if self.libraries.graphs_at(pos)
                    && (self.inline == Some(pos)
                        || matches!(
                            model.invocation_context_at(pos).environment(),
                            Some("tikzpicture" | "scope")
                        )) =>
            {
                let Some(after) = option_end(source, start) else {
                    return;
                };
                let open = space(source, after);
                let checkpoint = self.plan.edits.len();
                if let Some(close) = node_set(source, open, 0, &mut self.plan)
                    && source.as_bytes().get(space(source, close)) == Some(&b';')
                    && !syntax::overlaps(&(pos..close), self.protected)
                    && !syntax::overlaps(&(pos..close), model.stored_argument_ranges())
                {
                    self.through = close;
                    self.plan.reads.push(pos..close);
                } else {
                    self.plan.edits.truncate(checkpoint);
                }
            }
            _ => {}
        }
    }
}

pub(super) fn add_blocks<N: BlockName>(
    source: &str,
    blocks: &mut Vec<Block<N>>,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    analysis: &SourceAnalysis<'_>,
) {
    if !config.config.breaks.enabled
        || configured_context(config)
        || ["graph", "tikzpicture", "document", "tikz-path"]
            .iter()
            .any(|name| config.config.breaks.rules.contains_key(*name))
        || [
            "tikz-path",
            "group",
            "mandatory-argument",
            "command",
            "environment",
        ]
        .iter()
        .any(|name| config.config.breaks.categories.contains_key(*name))
        || ["tikzpicture", "document"].iter().any(|name| {
            config
                .config
                .syntax
                .environment_arguments
                .contains_key(*name)
        })
    {
        return;
    }
    let Some(graph) = document(source) else {
        return;
    };
    let model = analysis.model();
    let context = model.invocation_context_at(graph.begin.start);
    if context.package_position("tikz") != Some(graph.load.end)
        || context.environment() != Some("tikzpicture")
        || model
            .invocation_context_at(graph.load.start)
            .possibly_has_package("tikz")
        || !source_regions_clear(source, protected, model)
        || model.rules().iter().any(|rule| {
            rule.origin != RuleOrigin::Builtin
                && matches!(
                    rule.name.as_str(),
                    "graph"
                        | "usepackage"
                        | "usetikzlibrary"
                        | "begin"
                        | "end"
                        | "documentclass"
                        | "tikzpicture"
                        | "endtikzpicture"
                        | "document"
                        | "enddocument"
                )
        })
        || [
            "graph",
            "usepackage",
            "usetikzlibrary",
            "begin",
            "end",
            "documentclass",
        ]
        .iter()
        .any(|name| config.config.syntax.commands.contains_key(*name))
    {
        return;
    }
    // Reuse the existing brace scope; adding a second one would double-indent.
    if let Some(block) = blocks.iter_mut().find(|block| {
        block.body == graph.body
            && block.end.start == graph.end.start
            && matches!(
                block.kind,
                BlockKind::Group | BlockKind::MandatoryArgument | BlockKind::NamedGroup
            )
    }) {
        block.kind = BlockKind::TikzPath;
        block.name = "graph".into();
        block.begin = graph.begin;
        block.end = graph.end;
    } else {
        blocks.push(Block {
            kind: BlockKind::TikzPath,
            name: "graph".into(),
            begin: graph.begin,
            body: graph.body,
            end: graph.end,
            parent: None,
            branches: Vec::new(),
        });
    }
}

pub(super) fn boundaries<N: BlockName>(source: &str, blocks: &[Block<N>]) -> Vec<usize> {
    let mut points = Vec::new();
    for block in blocks
        .iter()
        .filter(|block| block.kind == BlockKind::TikzPath && block.name == "graph")
    {
        if let Some(starts) = statement_starts(source, block.body.clone()) {
            points.extend(starts);
            points.push(block.body.end);
        }
    }
    points
}
