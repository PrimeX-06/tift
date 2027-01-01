//! Carry a settled snapshot through edits that only resize whitespace runs.
#[cfg(debug_assertions)]
use super::{AnalysisMemo, Block, CompiledConfig, SourceAnalysis};
use super::{ParseContext, ParsedText, SourceDocument, position_independent_grammar, syntax};
use crate::lexical_index::SourceTokenKind;
use crate::source_document::WhitespaceEdits;
use std::ops::Range;
#[cfg(debug_assertions)]
use std::rc::Rc;

/// Line ends in a whitespace run. Two or more end a paragraph.
fn line_ends(run: &[u8]) -> usize {
    run.iter()
        .enumerate()
        .filter(|&(i, &b)| b == b'\n' || b == b'\r' && run.get(i + 1) != Some(&b'\n'))
        .count()
}

/// Sorted intervals answering whether any of them overlaps a query range.
struct Intervals {
    starts: Vec<usize>,
    /// Largest end among the intervals up to and including each start.
    ends: Vec<usize>,
}

impl Intervals {
    fn new<'r>(ranges: impl IntoIterator<Item = &'r Range<usize>>) -> Self {
        let mut ranges: Vec<_> = ranges.into_iter().filter(|r| !r.is_empty()).collect();
        ranges.sort_unstable_by_key(|r| r.start);
        let mut end = 0;
        let ends = ranges
            .iter()
            .map(|r| {
                end = end.max(r.end);
                end
            })
            .collect();
        Self {
            starts: ranges.iter().map(|r| r.start).collect(),
            ends,
        }
    }

    fn overlaps(&self, range: &Range<usize>) -> bool {
        let before = self.starts.partition_point(|&start| start < range.end);
        before > 0 && self.ends[before - 1] > range.start
    }
}

enum WhitespaceReuse {
    Rescan,
    Readers,
    ReadersAndBlocks,
}

fn same_line_structure(before: &[u8], after: &[u8]) -> bool {
    // Reader windows follow the line structure beyond the edited run,
    // so a run keeps its role: inline space, line break or paragraph.
    // Inserted or deleted runs are therefore horizontal.
    if line_ends(before).min(2) != line_ends(after).min(2) {
        return false;
    }
    // A comment consumes its line ending. Adding or removing horizontal
    // space after that ending can create or drop a reader window.
    if before
        .iter()
        .rposition(|&b| b == b'\n' || b == b'\r')
        .map(|i| i + 1 == before.len())
        != after
            .iter()
            .rposition(|&b| b == b'\n' || b == b'\r')
            .map(|i| i + 1 == after.len())
    {
        return false;
    }
    true
}

fn whitespace_reuse(
    parsed: &ParsedText,
    model: &crate::source_model::SourceModel,
    old: &str,
    new: &str,
    edits: &WhitespaceEdits,
) -> WhitespaceReuse {
    let mut reuse = WhitespaceReuse::ReadersAndBlocks;
    let tokens = model.tokens();
    let lexical = Intervals::new(model.lexical_protection());
    let protected = Intervals::new(&parsed.protected);
    let windows = model.reader_windows();
    for (from, to) in &edits.runs {
        let (before, after) = (&old.as_bytes()[from.clone()], &new.as_bytes()[to.clone()]);
        if !same_line_structure(before, after) {
            return WhitespaceReuse::Rescan;
        }
        // Space directly after a backslash spells a control space.
        if syntax::is_escaped(old, from.start) {
            return WhitespaceReuse::Rescan;
        }
        // Whitespace inside reader-protected text is literal, and an
        // environment name may contain it. Text that only a semantic reader
        // protects, such as a definition body, is lexed as usual, but an
        // inserted or deleted run stays clear of every protected edge.
        let joins = before.is_empty() || after.is_empty();
        if after.is_empty()
            && new.as_bytes().get(to.start) == Some(&b'^')
            && new[..to.start].ends_with('^')
        {
            return WhitespaceReuse::Rescan;
        }
        let reach = if joins {
            from.start.saturating_sub(1)..from.end + 1
        } else {
            from.clone()
        };
        if lexical.overlaps(&reach) || joins && protected.overlaps(&reach) {
            return WhitespaceReuse::Rescan;
        }
        // A run lies between tokens. New space may split ordinary text,
        // but not a control word. A comment may only end in the run, at
        // its first line end.
        let first = tokens.partition_point(|token| token.span.end <= from.start);
        if tokens[first..]
            .iter()
            .take_while(|token| token.span.start < from.end)
            .any(|token| match token.kind {
                SourceTokenKind::Space | SourceTokenKind::Newline => false,
                SourceTokenKind::Text => !before.is_empty(),
                SourceTokenKind::Comment => line_ends(before) == 0,
                _ => true,
            })
        {
            return WhitespaceReuse::Rescan;
        }
        // Space before an argument, a star or a script decides whether the
        // reader attaches it to the preceding token. Removing space can
        // also extend a control word.
        if joins {
            let next = old[from.end..].chars().next();
            let after_control = after.is_empty()
                && first
                    .checked_sub(1)
                    .is_some_and(|i| tokens[i].kind == SourceTokenKind::Control);
            if next.is_none_or(|c| {
                matches!(c, '{' | '[' | '(' | '<' | '*' | '_' | '^')
                    || after_control
                        && (c == '@' || !c.is_ascii_punctuation() && !c.is_ascii_digit())
            }) {
                return WhitespaceReuse::Rescan;
            }
            let i = windows.partition_point(|w| w.span.end < from.start);
            let Some(window) = windows
                .get(i)
                .filter(|window| window.span.start < from.start)
            else {
                return WhitespaceReuse::Rescan;
            };
            if window.drawing {
                reuse = WhitespaceReuse::Readers;
                if !before.is_empty()
                    || old.as_bytes()[from.start - 1] != b','
                    || from.end == window.span.end && next != Some('\\')
                {
                    return WhitespaceReuse::Rescan;
                }
            } else if from.end >= window.span.end {
                return WhitespaceReuse::Rescan;
            }
        }
        let window = windows.partition_point(|w| w.span.end < from.start);
        let text = |bytes| std::str::from_utf8(bytes).expect("ASCII whitespace");
        if windows[window..]
            .iter()
            .take_while(|w| w.span.start <= from.end)
            .any(|w| !w.accepts(text(before)) || !w.accepts(text(after)))
        {
            return WhitespaceReuse::Rescan;
        }
    }
    check_block_delimiters(parsed, model, edits, reuse)
}

fn check_block_delimiters(
    parsed: &ParsedText,
    model: &crate::source_model::SourceModel,
    edits: &WhitespaceEdits,
    reuse: WhitespaceReuse,
) -> WhitespaceReuse {
    let windows = model.reader_windows();
    for delimiter in parsed
        .blocks
        .iter()
        .flatten()
        .flat_map(|block| [&block.begin, &block.end])
        .filter(|delimiter| !delimiter.is_empty())
    {
        let first = edits
            .runs
            .partition_point(|(from, _)| from.end <= delimiter.start);
        for (from, _) in edits.runs[first..]
            .iter()
            .take_while(|(from, _)| from.start < delimiter.end)
        {
            if !from.is_empty() || !matches!(reuse, WhitespaceReuse::Readers) {
                return WhitespaceReuse::Rescan;
            }
            let index = windows.partition_point(|window| window.span.end < from.start);
            if !windows[index].drawing {
                return WhitespaceReuse::Rescan;
            }
        }
    }
    reuse
}

impl ParseContext<'_> {
    /// Edits that only resize whitespace between unchanged tokens leave the
    /// protection scan and the structural blocks in place, so they move with
    /// the edits while the lexical and semantic layers are rebuilt. A run must
    /// keep its line role and lie outside reader-protected text, comments,
    /// control words and symbols, environment delimiters and readers for which
    /// a space is active. Inserted or deleted space must not join or split a
    /// control word, an argument or a moved boundary.
    pub(super) fn project_whitespace(&mut self, document: &SourceDocument) -> bool {
        self.project_whitespace_change(document, None)
    }

    pub(super) fn project_whitespace_change(
        &mut self,
        document: &SourceDocument,
        known: Option<&crate::source_document::SourceChange>,
    ) -> bool {
        if !position_independent_grammar(self.config) {
            return false;
        }
        let Some(parsed) = self.parsed.as_ref() else {
            return false;
        };
        let Some(model) = parsed.metadata.existing_model() else {
            return false;
        };
        let old = parsed.document.as_str();
        let new = document.as_str();
        if model.has_errors() {
            return false;
        }
        let Some(edits) = known.map_or_else(
            || WhitespaceEdits::between(old, new),
            |change| WhitespaceEdits::for_change(old, new, Some(change)),
        ) else {
            return false;
        };
        if edits.runs.is_empty() {
            return false;
        }
        let mut blocks = match whitespace_reuse(parsed, model, old, new, &edits) {
            WhitespaceReuse::Rescan => return false,
            WhitespaceReuse::Readers => None,
            WhitespaceReuse::ReadersAndBlocks => parsed.blocks.clone(),
        };
        for block in blocks.iter_mut().flatten() {
            for range in [&mut block.begin, &mut block.body, &mut block.end] {
                edits.project_tokens(range);
            }
            for (_, range) in &mut block.branches {
                edits.project_tokens(range);
            }
        }
        if edits.ambiguous() {
            return false;
        }
        let Some(updated) = model.project_whitespace(document.clone(), self.config, &edits) else {
            return false;
        };
        #[cfg(debug_assertions)]
        verify_projection(self.config, old, document, blocks.is_some());
        let parsed = self.parsed.as_mut().expect("validated whitespace snapshot");
        parsed.blocks = blocks;
        parsed.publish_model(document.clone(), updated, super::Projection::RemappedBlocks);
        true
    }
}

/// Debug builds check the projection rule itself: projecting a fresh analysis
/// of the old text must reproduce a fresh analysis of the new text. The
/// carried snapshot is not compared directly, since an earlier line-margin
/// reuse may already have moved a window edge or dropped a scan warning.
#[cfg(debug_assertions)]
fn verify_projection(config: &CompiledConfig, old: &str, document: &SourceDocument, blocks: bool) {
    use crate::source_model::SourceModel;
    let rescan = |text: SourceDocument| {
        SourceModel::rescan_document(text, config, None).expect("a projected snapshot rescans")
    };
    let edits = WhitespaceEdits::between(old, document.as_str()).expect("whitespace edits");
    let fail = |what: &str, expected: &str, actual: &str| -> ! {
        let context = |text: &str, range: &Range<usize>| {
            let start = text.floor_char_boundary(range.start.saturating_sub(24));
            let end = text.ceil_char_boundary((range.end + 24).min(text.len()));
            format!("{:?}", &text[start..end])
        };
        let runs: Vec<_> = edits
            .runs
            .iter()
            .map(|(from, to)| {
                let (before, after) = (context(old, from), context(document.as_str(), to));
                format!("{from:?}->{to:?} {before} => {after}")
            })
            .collect();
        panic!(
            "whitespace projection {what}\nexpected: {expected}\nactual:   {actual}\nruns:\n{}",
            runs.join("\n")
        );
    };
    let before = rescan(SourceDocument::new(old));
    let after = rescan(document.clone());
    let Some(projected) = before.project_whitespace(document.clone(), config, &edits) else {
        fail("crossed a boundary of a rescan", "", "");
    };
    let expected = after.projection_fingerprint();
    let actual = projected.projection_fingerprint();
    for (expected, actual) in expected.iter().zip(&actual) {
        if expected != actual {
            fail("differs from a rescan", expected, actual);
        }
    }
    assert_eq!(expected.len(), actual.len(), "whitespace projection facts");
    if !after
        .reader_windows()
        .iter()
        .zip(projected.reader_windows())
        .all(|(after, projected)| after.same_state(projected))
    {
        fail("changed a reader state", "", "");
    }
    if blocks {
        let describe = |blocks: &[Block]| -> Vec<String> {
            blocks
                .iter()
                .map(|b| {
                    let (kind, name) = (b.kind, &b.name);
                    let (begin, body, end) = (&b.begin, &b.body, &b.end);
                    format!(
                        "{kind:?} {name} {begin:?} {body:?} {end:?} {:?} {:?}",
                        b.parent, b.branches
                    )
                })
                .collect()
        };
        let mut moved = structure(config, before);
        for block in &mut moved {
            for range in [&mut block.begin, &mut block.body, &mut block.end] {
                edits.project_tokens(range);
            }
            for (_, range) in &mut block.branches {
                edits.project_tokens(range);
            }
        }
        let (expected, actual) = (describe(&structure(config, after)), describe(&moved));
        for (expected, actual) in expected.iter().zip(&actual) {
            if expected != actual {
                fail("moved a block", expected, actual);
            }
        }
        assert_eq!(expected.len(), actual.len(), "whitespace projection blocks");
    }
    if edits.ambiguous() {
        fail("crossed a boundary of a rescan", "", "");
    }
}

#[cfg(debug_assertions)]
fn structure(config: &CompiledConfig, model: crate::source_model::SourceModel) -> Vec<Block> {
    let document = model.document().clone();
    let source = document.as_str();
    let protected = model.protected_ranges().to_vec();
    let memo = Rc::new(AnalysisMemo::with_model(model));
    let analysis = SourceAnalysis::with_memo(source, &config.config, &protected, memo);
    let tokens = syntax::lex_with_analysis(
        source,
        &config.config,
        &config.syntax,
        &protected,
        &analysis,
    )
    .expect("a projected snapshot lexes");
    syntax::blocks_from_tokens(source, config, &protected, &analysis, &tokens)
        .expect("a projected snapshot has structure")
}
