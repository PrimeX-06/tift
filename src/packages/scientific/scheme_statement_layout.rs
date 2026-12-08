use crate::CompiledConfig;
use crate::config::BreakMode;
use crate::source_analysis::SourceAnalysis;
use crate::syntax::{self, LayoutToken as Token, TokenKind};

pub fn indent_bodies(
    blocks: &[syntax::SharedBlock],
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
    mut add: impl FnMut(&syntax::SharedBlock, std::ops::Range<usize>),
) {
    if ["schemestart", "schemestop"].iter().any(|&name| {
        analysis.declared_commands().contains(name)
            || config.config.syntax.commands.contains_key(name)
            || config
                .config
                .protect
                .commands
                .iter()
                .any(|command| command == name)
    }) {
        return;
    }
    let mut starts = std::collections::BTreeMap::<_, Vec<&syntax::SharedBlock>>::new();
    for block in blocks
        .iter()
        .filter(|b| b.kind == syntax::BlockKind::Command)
    {
        match block.name.as_str() {
            "schemestart"
                if analysis
                    .model()
                    .invocation_context_at(block.begin.start)
                    .has_package("chemfig") =>
            {
                starts.entry(block.parent).or_default().push(block);
            }
            "schemestop" => {
                if let Some(start) = starts.get_mut(&block.parent).and_then(Vec::pop) {
                    add(start, start.begin.end..block.begin.start);
                }
            }
            _ => (),
        }
    }
}

fn simple_boundaries(source: &str, mut cursor: usize) -> Option<Vec<usize>> {
    let mut breaks = Vec::new();
    let mut require_product = true;
    let mut has_arrow = false;
    loop {
        let next = cursor
            + source[cursor..]
                .bytes()
                .take_while(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
                .count();
        if next == cursor || source[cursor..next].matches('\n').count() > 1 {
            return None;
        }
        let (name, end) = syntax::command_at(source, next)?;
        match (require_product, name) {
            (true, "chemfig") => {
                if !has_arrow {
                    breaks.push(next);
                }
                require_product = false;
            }
            (false, "arrow") => {
                has_arrow = true;
                require_product = true;
                breaks.push(next);
            }
            (false, "schemestop") if has_arrow => {
                breaks.push(next);
                return Some(breaks);
            }
            _ => return None,
        }
        let after_options = if name == "chemfig" {
            syntax::arguments::signature_end(source, end, "o")?
        } else {
            end
        };
        cursor = syntax::balanced_end(
            source,
            crate::trivia::skip(source, after_options),
            b'{',
            b'}',
        )?;
        if name == "arrow" && source.as_bytes().get(cursor) == Some(&b'[') {
            cursor = syntax::balanced_end(source, cursor, b'[', b']')?;
        }
    }
}

pub fn boundaries(
    source: &str,
    tokens: &[Token],
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> Vec<(usize, BreakMode, bool)> {
    let mut result = Vec::new();
    if !config.config.breaks.enabled
        || ["schemestart", "chemfig", "arrow", "schemestop"]
            .iter()
            .any(|&name| {
                analysis.declared_commands().contains(name)
                    || config.config.syntax.commands.contains_key(name)
                    || config.config.breaks.rules.contains_key(name)
                    || config
                        .config
                        .protect
                        .commands
                        .iter()
                        .any(|command| command == name)
            })
    {
        return result;
    }
    let mut depth = 0usize;
    for token in tokens {
        if token.kind != TokenKind::Command {
            continue;
        }
        match &source[token.span.clone()] {
            r"\schemestart" => {
                if depth == 0
                    && analysis
                        .model()
                        .invocation_context_at(token.span.start)
                        .has_package("chemfig")
                    && let Some(breaks) = simple_boundaries(source, token.span.end)
                {
                    result.extend(breaks.into_iter().map(|pos| (pos, BreakMode::Line, true)));
                }
                depth += 1;
            }
            r"\schemestop" => depth = depth.saturating_sub(1),
            _ => (),
        }
    }
    result
}
