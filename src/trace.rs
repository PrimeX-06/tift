//! Detailed, opt-in records of actual edits made by each formatting stage.
//!
//! Line and byte ranges address the input and output of the named stage. The
//! context and rule fields describe the enclosing structure and applicable
//! configuration; they do not claim a token-by-token execution history.

use std::fmt;
use std::ops::Range;

use similar::{Algorithm, DiffTag, TextDiff};

use crate::CompiledConfig;
use crate::edit_plan::EditHistory;
use crate::syntax::{self, Block, BlockKind};

/// The formatter operation responsible for a recorded edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceAction {
    /// Break lines at structural boundaries, including tree nodes.
    Structure,
    /// Set the leading whitespace of a source line.
    Indentation,
    /// Align columns or lay out a column specification.
    Alignment,
    /// Lay out command arguments or list entries.
    Arguments,
    /// Reflow prose or documented-source comments.
    Text,
    /// Adjust the indentation inside a macro definition.
    MacroBody,
    /// Apply a configured literal or regular-expression substitution.
    Replacement,
    /// Clean up whitespace or lay out a `MakeIndex` style file.
    Whitespace,
    /// Apply newline and other file-boundary policies.
    FileBoundary,
    /// Lay out bibliography entries or a bibliography style file.
    Bibtex,
    /// Adjust spacing or line breaks in mathematics.
    Math,
    /// Project a formatted document onto selected input lines.
    Selection,
    /// Record a change from a stage without a more specific classification.
    Other,
}

impl fmt::Display for TraceAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Structure => "structural line breaks",
            Self::Indentation => "indentation",
            Self::Alignment => "column alignment",
            Self::Arguments => "argument layout",
            Self::Text => "text layout",
            Self::MacroBody => "macro body indentation",
            Self::Replacement => "replacement",
            Self::Whitespace => "whitespace cleanup",
            Self::FileBoundary => "file boundaries",
            Self::Bibtex => "BibTeX layout",
            Self::Math => "math layout",
            Self::Selection => "selected line edits",
            Self::Other => "source edit",
        })
    }
}

/// The text and coordinates of a change made by one formatting stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailTrace {
    /// Name of the pipeline stage whose output contains the edit.
    pub stage: &'static str,
    /// Category shared by related stages, suitable for grouping edits.
    pub action: TraceAction,
    /// One-based, end-exclusive physical line range in this stage's input.
    /// An insertion has an empty range at the insertion point.
    pub input_lines: Range<usize>,
    /// One-based, end-exclusive physical line range in this stage's output.
    pub output_lines: Range<usize>,
    /// Zero-based, end-exclusive UTF-8 byte range in the stage input.
    pub input_bytes: Range<usize>,
    /// Zero-based, end-exclusive UTF-8 byte range in the stage output.
    pub output_bytes: Range<usize>,
    /// The input region traced back to the original file. A region created
    /// by a configuration replacement points to the original match.
    pub original_bytes: Range<usize>,
    /// Exact removed/replaced text, including original line endings.
    pub before: String,
    /// Exact inserted/replacement text, including new line endings.
    pub after: String,
    /// Kind and, when available, name of the enclosing source construct.
    pub context: Option<String>,
    /// Configuration associated with this stage and enclosing structure.
    pub rule: Option<String>,
}

fn action(stage: &str) -> TraceAction {
    match stage {
        "structure" | "trees" => TraceAction::Structure,
        "indentation" => TraceAction::Indentation,
        "alignment"
        | "column-specs"
        | "trailing-comments"
        | "consecutive-arguments"
        | "fill-fields"
        | "flush-fields"
        | "plot-rows"
        | "beamer-rows"
        | "pgfplots-coordinate-columns"
        | "pgfplots-tables" => TraceAction::Alignment,
        "arguments" | "foreach-lists" => TraceAction::Arguments,
        "text-before" | "text-after" | "docstrip-text" => TraceAction::Text,
        "math" | "math-final" => TraceAction::Math,
        "macro-bodies" => TraceAction::MacroBody,
        "replacements-before" | "replacements-after" => TraceAction::Replacement,
        "whitespace-before" | "whitespace-after" | "ist" => TraceAction::Whitespace,
        "file-boundaries" => TraceAction::FileBoundary,
        "bibtex" | "bst" => TraceAction::Bibtex,
        "selection" => TraceAction::Selection,
        _ => TraceAction::Other,
    }
}

fn line_offsets(text: &str) -> Vec<usize> {
    let mut offsets = vec![0];
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        offset += line.len();
        offsets.push(offset);
    }
    offsets
}

fn structure<'a>(blocks: &'a [Block], range: &Range<usize>) -> Option<&'a Block> {
    blocks
        .iter()
        .filter(|block| {
            !matches!(
                block.kind,
                BlockKind::MandatoryArgument | BlockKind::OptionalArgument
            ) && block.begin.start <= range.start
                && range.start < block.end.end
        })
        .min_by_key(|block| block.end.end - block.begin.start)
}

fn context(block: &Block) -> String {
    let kind = match block.kind {
        BlockKind::Loop => "loop",
        BlockKind::Environment => "environment",
        BlockKind::Verbatim => "verbatim",
        BlockKind::Command | BlockKind::Heading => "command",
        BlockKind::Condition => "condition",
        BlockKind::Item => "item",
        BlockKind::Special => "special",
        BlockKind::NamedGroup => "named group",
        BlockKind::KeyValue => "key/value",
        _ => "group",
    };
    if block.name.is_empty() {
        kind.into()
    } else {
        format!("{kind} {}", block.name)
    }
}

fn rule(stage: &str, block: Option<&Block>, config: &CompiledConfig) -> Option<String> {
    let name = block.map(|block| block.name.trim_end_matches('*'));
    match stage {
        "math" | "math-final" => Some(
            "math.spacing / math.wrap / math.break-priority / math.columns / layout.columns".into(),
        ),
        "trees" => Some("trees.mode / trees.forest / trees.qtree / layout.columns".into()),
        "column-specs" => Some("alignment.column-spec / alignment.rules / layout.columns".into()),
        "foreach-lists" => Some("tikz.foreach-lists / tikz.columns / layout.columns".into()),
        "trailing-comments" => Some("comments.alignment".into()),
        "consecutive-arguments" => {
            Some("alignment.consecutive / alignment.declaration-groups".into())
        }
        "fill-fields" | "flush-fields" => Some("alignment.fills / alignment.fill-commands".into()),
        "description" => Some("lists.labels / lists.rules".into()),
        "beamer-rows" | "beamer-overlay-spacing" => Some("beamer.alignment / beamer.rules".into()),
        "plot-rows" | "pgfplots-coordinate-columns" => Some("tikz.alignment".into()),
        "pgfplots-tables" => Some("tikz.pgfplots.tables".into()),
        "tikz-whitespace" => Some("tikz.spacing / tikz.alignment".into()),
        "structure" => Some(name.map_or_else(
            || "breaks".into(),
            |name| {
                if config.config.breaks.rules.contains_key(name) {
                    format!("breaks.rules.{name}")
                } else {
                    "breaks defaults/categories".into()
                }
            },
        )),
        "indentation" => Some(name.map_or_else(
            || "indent".into(),
            |name| {
                if config.config.indent.rules.contains_key(name) {
                    format!("indent.rules.{name}")
                } else {
                    "indent defaults/categories".into()
                }
            },
        )),
        "alignment" => Some(name.map_or_else(
            || "alignment".into(),
            |name| {
                if config.config.alignment.rules.contains_key(name) {
                    format!("alignment.rules.{name}")
                } else {
                    "alignment defaults".into()
                }
            },
        )),
        "arguments" => Some(name.map_or_else(
            || "arguments".into(),
            |name| {
                if config.config.arguments.rules.contains_key(name) {
                    format!("arguments.rules.{name}")
                } else {
                    "arguments defaults".into()
                }
            },
        )),
        "text-before" | "text-after" => Some(
            if config.config.sentences.enabled {
                "wrap/sentences"
            } else {
                "wrap"
            }
            .into(),
        ),
        "macro-bodies" => Some("code.macro-bodies".into()),
        "replacements-before" | "replacements-after" => Some("replacements".into()),
        "whitespace-before" | "whitespace-after" => Some("whitespace".into()),
        "file-boundaries" => Some("output.line-ending / output.final-newline".into()),
        "bibtex" => Some("indent/whitespace".into()),
        "bst" => Some("indent/whitespace/comments".into()),
        "ist" => Some("alignment.enabled".into()),
        _ => None,
    }
}

/// Describe each contiguous changed region in the named stage.
///
/// The caller opts into the cost of computing a diff and structure context by
/// invoking this function. Equal text returns immediately without parsing.
/// Failed context analysis never changes formatting success or diagnostics.
#[must_use]
pub fn stage_changes(
    stage: &'static str,
    before: &str,
    after: &str,
    config: &CompiledConfig,
) -> Vec<DetailTrace> {
    if before == after {
        return Vec::new();
    }
    let old_offsets = line_offsets(before);
    let new_offsets = line_offsets(after);
    let blocks = if matches!(
        action(stage),
        TraceAction::Structure
            | TraceAction::Indentation
            | TraceAction::Alignment
            | TraceAction::Arguments
            | TraceAction::MacroBody
    ) {
        syntax::blocks(before, config).map_or_else(|_| Vec::new(), |(_, blocks)| blocks)
    } else {
        Vec::new()
    };
    let diff = TextDiff::configure()
        .algorithm(Algorithm::RawMyers)
        .diff_lines(before, after);
    let mut result = Vec::new();
    for group in diff.grouped_ops(0) {
        let Some((first, rest)) = group.split_first() else {
            continue;
        };
        let last = rest.last().unwrap_or(first);
        let old_lines = first.old_range().start..last.old_range().end;
        let new_lines = first.new_range().start..last.new_range().end;
        let input_bytes = old_offsets[old_lines.start]..old_offsets[old_lines.end];
        let output_bytes = new_offsets[new_lines.start]..new_offsets[new_lines.end];
        let block = structure(&blocks, &input_bytes);
        result.push(DetailTrace {
            stage,
            action: action(stage),
            input_lines: old_lines.start + 1..old_lines.end + 1,
            output_lines: new_lines.start + 1..new_lines.end + 1,
            before: before[input_bytes.clone()].into(),
            after: after[output_bytes.clone()].into(),
            original_bytes: input_bytes.clone(),
            input_bytes,
            output_bytes,
            context: block.map(context),
            rule: rule(stage, block, config),
        });
    }
    result
}

#[derive(Default)]
pub(crate) struct DetailJournal {
    pub(crate) records: Vec<DetailTrace>,
    pub(crate) history: EditHistory,
}

fn character_offsets(text: &str) -> Vec<usize> {
    text.char_indices()
        .map(|(offset, _)| offset)
        .chain([text.len()])
        .collect()
}

impl DetailJournal {
    pub(crate) fn record(
        &mut self,
        name: &'static str,
        before: &str,
        after: &str,
        config: &CompiledConfig,
        exact: Option<EditHistory>,
    ) {
        let mut changes = stage_changes(name, before, after, config);
        let mut mappings = Vec::new();
        for change in &mut changes {
            change.original_bytes = self.history.original_range(change.input_bytes.clone());
            if exact.is_none() {
                // Refine changed lines only. Equal islands keep their original
                // coordinates when a later reader addresses one of them.
                let old = character_offsets(&change.before);
                let new = character_offsets(&change.after);
                let diff = TextDiff::configure()
                    .algorithm(Algorithm::RawMyers)
                    .diff_chars(&change.before, &change.after);
                for op in diff.ops() {
                    if op.tag() == DiffTag::Equal {
                        continue;
                    }
                    let removed = op.old_range();
                    let inserted = op.new_range();
                    mappings.push((
                        change.input_bytes.start + old[removed.start]
                            ..change.input_bytes.start + old[removed.end],
                        change.output_bytes.start + new[inserted.start]
                            ..change.output_bytes.start + new[inserted.end],
                    ));
                }
            }
        }
        if let Some(history) = exact {
            self.history.append(history);
        } else {
            self.history.record(mappings);
        }
        self.records.extend(changes);
    }
}
