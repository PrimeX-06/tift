//! Printable optional notes of environments created by amsthm's theorem factory.

use super::{display_width, intersects, package_text::plain_prose_body};
use crate::parse_context::ParsedText;
use crate::syntax::{self, BlockKind};
use crate::{CompiledConfig, layout};
use std::ops::Range;

pub(super) const NOTE: &str = "amsthm theorem note";

pub(super) fn collect<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsed: &ParsedText,
    protected: &[Range<usize>],
    arguments: &mut Vec<(&'s str, Range<usize>)>,
) {
    let Some(blocks) = &parsed.blocks else { return };
    let analysis = parsed.analysis(&config.config);
    let model = analysis.model();
    for env in blocks.iter().filter(|b| b.kind == BlockKind::Environment) {
        let at = env.begin.start;
        let name = env.name.as_str();
        if !model.standard_theorem_at(at)
            || !model.invocation_context_at(at).has_package("amsthm")
            || (config
                .config
                .syntax
                .environment_arguments
                .contains_key(name)
                && !config
                    .config
                    .syntax
                    .inferred_environment_arguments
                    .contains_key(name))
            || config.config.syntax.commands.contains_key(name)
            || config.config.syntax.commands.contains_key("newtheorem")
            || syntax::command_at(source, at).is_none_or(|(command, _)| command != "begin")
            || config
                .config
                .arguments
                .rules
                .contains_key(&format!("begin{{{name}}}"))
        {
            continue;
        }
        let open = env.body.start
            + source[env.body.clone()]
                .bytes()
                .take_while(|b| matches!(b, b' ' | b'\t'))
                .count();
        let close = layout::environment_header_end(
            source,
            env.body.clone(),
            name,
            &config.config,
            &analysis,
        );
        if source.as_bytes().get(open) != Some(&b'[')
            || close <= open + 1
            || source.as_bytes()[close - 1] != b']'
            || !plain_prose_body(&source[open + 1..close - 1])
            || intersects(at..close, protected)
            || intersects(at..close, model.stored_argument_ranges())
            || intersects(at..close, model.opaque_ranges())
        {
            continue;
        }
        let header = &source[syntax::line_start(source, at)..close];
        if header.lines().any(|line| {
            display_width(line, 0, config.config.indent.width) > config.config.layout.columns
        }) {
            arguments.push((NOTE, open + 1..close - 1));
        }
    }
}
