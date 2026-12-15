use crate::CompiledConfig;
use crate::parse_context::ParsedText;
use crate::syntax::{self, BlockKind};
use std::ops::Range;

#[expect(
    clippy::too_many_lines,
    reason = "List-item text discovery shares item bounds and syntax-protection checks in one traversal."
)]
pub(super) fn arguments<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsed: &ParsedText,
) -> Vec<(&'s str, Range<usize>)> {
    let Some(blocks) = &parsed.blocks else {
        return Vec::new();
    };
    let analysis = parsed.analysis(&config.config);
    let mut result = Vec::new();
    for block in blocks {
        let name = block.name.as_str();
        let item = block.kind == BlockKind::Item && name == "task";
        let bibliography_item = block.kind == BlockKind::Command && name == "bibitem";
        if !item && !bibliography_item {
            continue;
        }
        let Some(parent_index) = block.parent else {
            continue;
        };
        let parent = &blocks[parent_index];
        let Some((command, end)) = syntax::command_at(source, block.begin.start) else {
            continue;
        };
        let package = match (command, parent.name.as_str()) {
            ("task", "tasks") => "tasks",
            ("bibitem", "thebibliography") => "",
            _ => continue,
        };
        let context = analysis.model().invocation_context_at(block.begin.start);
        if !package.is_empty() && !context.has_package(package) {
            continue;
        }
        if analysis.declared_commands().contains(command)
            || analysis
                .declared_environments()
                .contains(parent.name.as_str())
            || config
                .config
                .syntax
                .environment_arguments
                .contains_key(parent.name.as_str())
            || config.config.syntax.commands.contains_key(command)
            || config.config.arguments.rules.contains_key(command)
            || config
                .config
                .protect
                .environments
                .iter()
                .any(|environment| environment == parent.name.as_str())
            || config
                .config
                .protect
                .commands
                .iter()
                .any(|protected| protected == command)
        {
            continue;
        }
        let signature = if item { "o" } else { "om" };
        let Some(arguments_end) = syntax::arguments::signature_end(source, end, signature) else {
            continue;
        };
        let start = arguments_end
            + source[arguments_end..].len().saturating_sub(
                source[arguments_end..]
                    .trim_start_matches([' ', '\t'])
                    .len(),
            );
        let mut finish = if bibliography_item {
            blocks
                .iter()
                .find(|next| {
                    next.kind == BlockKind::Command
                        && next.name == "bibitem"
                        && next.parent == Some(parent_index)
                        && next.begin.start > block.begin.start
                })
                .map_or(parent.body.end, |next| next.begin.start)
        } else {
            block.body.end
        };
        while finish > start && source.as_bytes()[finish - 1].is_ascii_whitespace() {
            finish -= 1;
        }
        if finish <= start {
            continue;
        }
        let body = &source[start..finish];
        if !plain_prose(body)
            || body.lines().any(|line| line.trim().is_empty())
            || intersects(start..finish, &parsed.protected)
            || analysis
                .model()
                .stored_argument_ranges()
                .iter()
                .any(|span| span.start < finish && span.end > start)
        {
            continue;
        }
        result.push((command, start..finish));
    }
    if config.config.wrap.mode == crate::wrap::WrapMode::Preserve {
        result.clear();
    }
    result
}

fn intersects(range: Range<usize>, protected: &[Range<usize>]) -> bool {
    let index = protected.partition_point(|span| span.end <= range.start);
    protected
        .get(index)
        .is_some_and(|span| span.start < range.end)
}

fn plain_prose(text: &str) -> bool {
    !text.trim().is_empty()
        && !text.chars().any(|character| {
            "\\{}[]$%#&_~^".contains(character)
                || character.is_control() && !matches!(character, '\t' | '\r' | '\n')
                || matches!(character, '\u{00a0}' | '\u{202f}' | '\u{2060}')
        })
}
