use super::{Block, BlockKind, Boundaries, BreakLayout, BreakMode, EditOrigin, LineEnding, syntax};
use crate::layout::environment_argument_range;
use std::collections::HashMap;

fn overlay_parent<'a>(blocks: &'a [Block], owner: usize, name: &str) -> &'a Block {
    let mut parent = &blocks[owner];
    if name == "pause" {
        while parent.kind == BlockKind::Item
            || parent.kind == BlockKind::Environment
                && matches!(
                    parent.name.as_str(),
                    "itemize"
                        | "enumerate"
                        | "description"
                        | "block"
                        | "exampleblock"
                        | "alertblock"
                        | "column"
                        | "columns"
                )
        {
            let Some(outer) = parent.parent else { break };
            parent = &blocks[outer];
        }
    }
    parent
}

pub(super) fn record(layout: &BreakLayout<'_, '_>, plan: &mut Boundaries<'_>, ending: &str) {
    let source = layout.source;
    let analysis = layout.index.analysis;
    let config = &layout.index.config.config;
    if !(source.contains(r"\pause") || source.contains(r"\onslide"))
        || analysis.model().document_class() != Some("beamer")
        || config.breaks.categories.contains_key("command")
        || analysis.has_translation_risk()
    {
        return;
    }

    let mut previous = HashMap::new();
    for command in layout.blocks {
        if command.kind != BlockKind::Command {
            continue;
        }
        let name = command.name.as_str();
        if !config.beamer.breaks_for(name) {
            continue;
        }
        let environment = match name {
            "pause" => "frame",
            "onslide" => "overprint",
            _ => continue,
        };
        let Some(owner) = command.parent else {
            continue;
        };
        let parent = overlay_parent(layout.blocks, owner, name);
        let start = command.begin.start;
        if parent.kind != BlockKind::Environment
            || parent.name != environment
            || layout.index.filecontents_ancestors[owner]
            || start < layout.index.header(owner)
            || analysis.declared_environments().contains(environment)
            || config
                .syntax
                .environment_arguments
                .contains_key(environment)
            || config
                .protect
                .environments
                .iter()
                .any(|env| env == environment)
            || analysis.declared_commands().contains(name)
            || config.syntax.commands.contains_key(name)
            || config.protect.commands.iter().any(|cmd| cmd == name)
            || config.breaks.rules.contains_key(name)
            || config
                .breaks
                .rule("environment", environment)
                .is_none_or(|rule| rule.row != BreakMode::Line)
            || !analysis
                .model()
                .invocation_context_at(start)
                .has_package("beamer")
        {
            continue;
        }
        let input = &source[..parent.body.end];
        if name == "pause" {
            pause(input, command, layout.protected, plan);
            continue;
        }

        let cursor = command.begin.end + usize::from(input[command.begin.end..].starts_with('+'));
        let Some(spec) = environment_argument_range(input, cursor, input.len(), b'd') else {
            previous.remove(&owner);
            continue;
        };
        let body = crate::trivia::skip(input, spec.end);
        // A braced argument can follow on a later line and belongs to the current group.
        if input[body..].starts_with('{') {
            continue;
        }
        let last = previous.remove(&owner);
        if !input[spec.end..body].contains('\n')
            || body == input.len()
            || syntax::overlaps(&(start..body), layout.protected)
        {
            continue;
        }
        if let Some(last_body) = last
            && last_body < start
            && !syntax::overlaps(&(last_body..body), layout.protected)
        {
            let local = if config.output.line_ending == LineEnding::Preserve {
                if source[..syntax::line_end(source, start)].ends_with("\r\n") {
                    "\r\n"
                } else {
                    "\n"
                }
            } else {
                ending
            };
            separate(source, start, plan, local);
        }
        previous.insert(owner, body);
    }
}

fn pause(
    input: &str,
    command: &Block,
    protected: &[std::ops::Range<usize>],
    plan: &mut Boundaries<'_>,
) {
    let start = command.begin.start;
    let Some(end) = syntax::arguments::signature_end(input, command.begin.end, "o") else {
        return;
    };
    if syntax::overlaps(&(start..end), protected) {
        return;
    }
    // Preserve adjacency on the left and after an explicit option. A bare
    // control word already consumes the whitespace following its name.
    let before = if input.as_bytes()[start - 1].is_ascii_whitespace() {
        BreakMode::Line
    } else {
        BreakMode::CommentLine
    };
    plan.record(start, before, true, EditOrigin::Layout);
    if end < input.len() {
        let after = if end == command.begin.end || input.as_bytes()[end].is_ascii_whitespace() {
            BreakMode::Line
        } else {
            BreakMode::CommentLine
        };
        plan.record(end, after, false, EditOrigin::Layout);
    }
}

fn separate(source: &str, start: usize, plan: &mut Boundaries<'_>, ending: &str) {
    let line = syntax::line_start(source, start);
    let prefix = &source[line..start];
    if prefix.trim_ascii().is_empty() {
        let previous = source[..line]
            .lines()
            .next_back()
            .unwrap_or("")
            .trim_ascii();
        if previous.is_empty() || previous.starts_with('%') {
            return;
        }
        plan.edits.replace(line..line, format!("{prefix}%{ending}"));
    } else if plan
        .entries
        .get(&start)
        .is_some_and(|entry| entry.before.mode == BreakMode::Line)
    {
        // Include the pending row break so a second pass sees the separator.
        let gap = source[..start].trim_end_matches([' ', '\t']).len();
        plan.edits.replace(gap..start, format!("{ending}%{ending}"));
    }
}
