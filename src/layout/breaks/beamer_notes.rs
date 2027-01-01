use super::{BlockKind, Boundaries, BreakLayout, BreakMode, EditOrigin, HashSet, syntax};

const FRAME_BEGIN: &str = r"\begin{frame}";
const FRAME_END: &str = r"\end{frame}";

pub(super) fn record(layout: &BreakLayout<'_, '_>, plan: &mut Boundaries<'_>) {
    let source = layout.source;
    if !source.contains(r"\note[item]") {
        return;
    }
    let config = &layout.index.config.config;
    let analysis = layout.index.analysis;
    if analysis.model().document_class() != Some("beamer")
        || analysis.declared_environments().contains("frame")
        || config.syntax.environment_arguments.contains_key("frame")
        || !config.syntax.command_import_events.is_empty()
        || config.protect.environments.iter().any(|env| env == "frame")
        || analysis.has_translation_risk()
        || ["note", "frame", "endframe"].iter().any(|&name| {
            analysis.declared_commands().contains(name)
                || config.syntax.commands.contains_key(name)
                || config.breaks.rules.contains_key(name)
                || config.protect.commands.iter().any(|cmd| cmd == name)
        })
        || config.breaks.categories.contains_key("command")
        || !config
            .breaks
            .rule("environment", "frame")
            .is_some_and(|rule| rule.row == BreakMode::Line)
    {
        return;
    }
    let mut frames = HashSet::new();
    for (i, frame) in layout.blocks.iter().enumerate() {
        if frame.kind != BlockKind::Environment
            || frame.name != "frame"
            || layout.index.filecontents_ancestors[i]
            || frame.parent.is_some_and(|p| {
                let parent = &layout.blocks[p];
                parent.kind != BlockKind::Environment || parent.name != "document"
            })
            || &source[frame.begin.clone()] != FRAME_BEGIN
            || &source[frame.end.clone()] != FRAME_END
        {
            continue;
        }
        let first = crate::trivia::skip_until(source, frame.body.start, frame.body.end);
        if !matches!(source.as_bytes().get(first), Some(b'[' | b'<'))
            && analysis
                .model()
                .invocation_context_at(first)
                .has_package("beamer")
            && !has_overlays(layout, &frame.body)
        {
            frames.insert(i);
        }
    }
    let notes: HashSet<_> = layout
        .blocks
        .iter()
        .filter(|block| {
            block.kind == BlockKind::Command
                && block.name == "note"
                && block.parent.is_some_and(|p| {
                    frames.contains(&p) && block.begin.start >= layout.index.header(p)
                })
        })
        .map(|block| block.begin.start)
        .collect();
    if notes.len() < 2 {
        return;
    }
    let mut offset = 0;
    let mut breaks = Vec::new();
    for physical in source.split_inclusive('\n') {
        let line = physical.trim_end_matches(['\n', '\r', ' ', '\t']);
        let first = line.len() - line.trim_start_matches([' ', '\t']).len();
        if notes.contains(&(offset + first))
            && !syntax::overlaps(&(offset + first..offset + line.len()), layout.protected)
        {
            breaks.clear();
            if note_line(line, first, offset, &notes, &mut breaks) {
                for &at in &breaks {
                    plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
                }
            }
        }
        offset += physical.len();
    }
}

fn has_overlays(layout: &BreakLayout<'_, '_>, body: &std::ops::Range<usize>) -> bool {
    let source = layout.source;
    let start = layout
        .tokens
        .partition_point(|token| token.span.start < body.start);
    layout.tokens[start..]
        .iter()
        .take_while(|token| token.span.start < body.end)
        .any(|token| {
            matches!(
                token.kind,
                syntax::TokenKind::Command | syntax::TokenKind::BeginEnvironment
            ) && (matches!(
                &source[token.span.clone()],
                r"\onslide"
                    | r"\pause"
                    | r"\only"
                    | r"\alt"
                    | r"\temporal"
                    | r"\uncover"
                    | r"\visible"
                    | r"\invisible"
                    | r"\action"
                    | r"\overlay"
                    | r"\begin{overprint}"
                    | r"\begin{overlayarea}"
            ) || source[token.span.end..]
                .trim_start_matches([' ', '\t'])
                .starts_with('<'))
        })
}

// Validate the full physical line before committing any boundaries. A mixed
// option, overlay, comment, or adjoining command invalidates the entire run.
fn note_line(
    line: &str,
    mut at: usize,
    offset: usize,
    notes: &HashSet<usize>,
    breaks: &mut Vec<usize>,
) -> bool {
    const ITEM: &str = r"\note[item]";
    loop {
        if !notes.contains(&(offset + at)) || !line[at..].starts_with(ITEM) {
            return false;
        }
        let Some(end) = syntax::balanced_end(line, at + ITEM.len(), b'{', b'}') else {
            return false;
        };
        if end == line.len() {
            return true;
        }
        at = line.len() - line[end..].trim_start_matches([' ', '\t']).len();
        if at == end {
            return false;
        }
        breaks.push(offset + at);
    }
}
