use super::{BlockKind, Boundaries, BreakLayout, BreakMode, EditOrigin, HashSet, syntax};

const BEGIN_QUESTION: &str = r"\begin{question}";
const END_QUESTION: &str = r"\end{question}";

pub(super) fn record(layout: &BreakLayout<'_, '_>, plan: &mut Boundaries<'_>) {
    let analysis = layout.index.analysis;
    let config = &layout.index.config.config;
    let source = layout.source;
    if analysis.model().document_class() != Some("examdesign")
        || !source.contains(r"\choice")
        || analysis.has_translation_risk()
        || !config.syntax.command_import_events.is_empty()
        || config.breaks.categories.contains_key("command")
        || ["question", "multiplechoice"].iter().any(|&name| {
            analysis.declared_environments().contains(name)
                || config.syntax.environment_arguments.contains_key(name)
                || config.protect.environments.iter().any(|env| env == name)
                || !config
                    .breaks
                    .rule("environment", name)
                    .is_some_and(|rule| rule.row == BreakMode::Line)
        })
        || [
            "choice",
            "question",
            "endquestion",
            "multiplechoice",
            "endmultiplechoice",
        ]
        .iter()
        .any(|&name| {
            analysis.declared_commands().contains(name)
                || config.syntax.commands.contains_key(name)
                || config.breaks.rules.contains_key(name)
                || config.protect.commands.iter().any(|cmd| cmd == name)
        })
    {
        return;
    }

    let mut choices = HashSet::new();
    let mut questions = HashSet::new();
    for block in layout.blocks {
        if block.kind != BlockKind::Command || block.name != "choice" {
            continue;
        }
        let Some(q) = block.parent else { continue };
        let question = &layout.blocks[q];
        let Some(m) = question.parent else { continue };
        let section = &layout.blocks[m];
        if question.kind == BlockKind::Environment
            && section.kind == BlockKind::Environment
            && question.name == "question"
            && section.name == "multiplechoice"
            && !layout.index.filecontents_ancestors[q]
            && section.parent.is_none_or(|p| {
                let parent = &layout.blocks[p];
                parent.kind == BlockKind::Environment && parent.name == "document"
            })
            && &source[question.begin.clone()] == BEGIN_QUESTION
            && &source[question.end.clone()] == END_QUESTION
            && &source[section.begin.clone()] == r"\begin{multiplechoice}"
            && &source[section.end.clone()] == r"\end{multiplechoice}"
            && block.begin.start >= layout.index.header(q)
        {
            questions.insert(q);
            choices.insert(block.begin.start);
        }
    }

    let mut positions = Vec::new();
    for q in questions {
        let body = &layout.blocks[q].body;
        let mut offset = body.start;
        for physical in source[body.clone()].split_inclusive('\n') {
            let line = physical.trim_end_matches([' ', '\t', '\r', '\n']);
            positions.clear();
            if let Some(first) = line.find(r"\choice")
                && !syntax::overlaps(&(offset..offset + line.len()), layout.protected)
                && choice_line(line, first, offset, &choices, &mut positions)
            {
                for &at in &positions {
                    plan.record(at, BreakMode::Line, true, EditOrigin::Layout);
                }
            }
            offset += physical.len();
        }
    }
}

// Validate the entire suffix before splitting even the first choice from the stem.
fn choice_line(
    line: &str,
    mut at: usize,
    offset: usize,
    choices: &HashSet<usize>,
    positions: &mut Vec<usize>,
) -> bool {
    loop {
        if !choices.contains(&(offset + at)) || !line[at..].starts_with(r"\choice") {
            return false;
        }
        if !line[..at].trim_start_matches([' ', '\t']).is_empty() {
            if !line[..at].ends_with([' ', '\t']) {
                return false;
            }
            positions.push(offset + at);
        }
        let mut arg = at + r"\choice".len();
        if line[arg..].starts_with("[!]") {
            arg += 3;
        }
        let Some(end) = syntax::balanced_end(line, arg, b'{', b'}') else {
            return false;
        };
        if end == line.len() {
            return true;
        }
        at = line.len() - line[end..].trim_start_matches([' ', '\t']).len();
    }
}
