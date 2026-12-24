use crate::{CompiledConfig, source_analysis::SourceAnalysis, syntax};
use std::ops::Range;

pub struct CommandList {
    pub name: String,
    pub begin: Range<usize>,
    pub body: Range<usize>,
    pub end: Range<usize>,
    pub boundaries: Vec<usize>,
}

pub fn environment_item_boundaries(
    source: &str,
    tokens: &[syntax::LayoutToken],
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
    protected: &[Range<usize>],
) -> Vec<usize> {
    if !config.config.breaks.enabled
        || config.config.breaks.categories.contains_key("command")
        || config.config.breaks.rules.contains_key("item")
        || config.config.breaks.rules.contains_key("subitem")
    {
        return Vec::new();
    }
    let mut result = Vec::new();
    for token in tokens {
        if token.kind != syntax::TokenKind::Command
            || syntax::is_protected(token.span.start, protected)
        {
            continue;
        }
        let Some((name, _)) = syntax::command_at(source, token.span.start) else {
            continue;
        };
        if !matches!(name, "item" | "subitem")
            || analysis.declared_commands().contains(name)
            || config.config.syntax.commands.contains_key(name)
        {
            continue;
        }
        let context = analysis.model().invocation_context_at(token.span.start);
        if context.has_package("tablists")
            && matches!(
                context.environment(),
                Some("tabenum" | "subtabenum" | "rtabenum")
            )
        {
            result.push(token.span.start);
        }
    }
    result
}

#[expect(
    clippy::too_many_lines,
    reason = "List block detection tracks command boundaries in source order."
)]
pub fn blocks(
    source: &str,
    tokens: &[syntax::LayoutToken],
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
    protected: &[Range<usize>],
) -> Vec<CommandList> {
    let settings = &config.config;
    if !settings.breaks.enabled
        || settings.breaks.categories.contains_key("command")
        || settings.breaks.categories.contains_key("environment")
    {
        return Vec::new();
    }
    let mut result = Vec::new();
    let mut pending = Vec::new();
    let mut stack: Vec<CommandList> = Vec::new();
    let mut depth = 0usize;
    let mut invalid = false;
    for token in tokens {
        let at = token.span.start;
        match token.kind {
            syntax::TokenKind::OpenBrace => {
                depth += 1;
                continue;
            }
            syntax::TokenKind::CloseBrace => {
                depth = depth.saturating_sub(1);
                continue;
            }
            syntax::TokenKind::Command => (),
            _ => continue,
        }
        if depth != 0 {
            continue;
        }
        let Some((name, end)) = syntax::command_at(source, at) else {
            continue;
        };
        if analysis.declared_commands().contains(name)
            || settings.syntax.commands.contains_key(name)
            || settings.breaks.rules.contains_key(name)
            || settings.protect.commands.iter().any(|value| value == name)
        {
            continue;
        }
        let context = analysis.model().invocation_context_at(at);
        let tablists = context.has_package("tablists");
        let gb4e = context.has_package("gb4e");
        let opening = tablists && matches!(name, "tabenum" | "subtabenum") || gb4e && name == "ea";
        if opening {
            if !matches!(context.environment(), None | Some("document"))
                || syntax::is_protected(at, protected)
                || stack.len() >= 32
            {
                invalid = true;
                continue;
            }
            if stack.is_empty() {
                invalid = false;
                pending.clear();
            }
            let mut finish = end;
            if name != "ea" {
                let count = if name == "tabenum" { 2 } else { 1 };
                for _ in 0..count {
                    let next = crate::trivia::skip(source, finish);
                    if source.as_bytes().get(next) != Some(&b'[') {
                        break;
                    }
                    let Some(close) = syntax::balanced_end(source, next, b'[', b']') else {
                        invalid = true;
                        break;
                    };
                    finish = close;
                }
            }
            stack.push(CommandList {
                name: name.into(),
                begin: at..finish,
                body: finish..finish,
                end: finish..finish,
                boundaries: vec![at],
            });
        } else if let Some(current) = stack.last_mut() {
            let closing = matches!(
                (current.name.as_str(), name),
                ("ea", "z") | ("tabenum", "endtabenum") | ("subtabenum", "endsubtabenum")
            );
            if closing {
                let mut block = stack.pop().expect("nonempty stack");
                block.body.end = at;
                block.end = at..end;
                block.boundaries.push(at);
                invalid |= syntax::overlaps(&(block.begin.start..end), protected);
                pending.push(block);
                if stack.is_empty() {
                    if !invalid {
                        result.append(&mut pending);
                    }
                    pending.clear();
                }
            } else if matches!(name, "endtabenum" | "endsubtabenum" | "z") {
                invalid = true;
            } else if matches!(name, "item" | "subitem") && current.name != "ea" {
                current.boundaries.push(at);
            }
        }
    }
    result
}
