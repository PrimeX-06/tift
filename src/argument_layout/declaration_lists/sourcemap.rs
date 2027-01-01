//! Lay out biblatex's three-level source maps, leaving each option list opaque.

use crate::{CompiledConfig, source_analysis::SourceAnalysis, syntax};
use std::ops::Range;

pub(super) fn format(
    source: &str,
    token: &syntax::LayoutToken,
    base: &str,
    group: &Range<usize>,
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> Option<String> {
    let settings = &config.config;
    let at = token.span.start;
    let model = analysis.model();
    let call = &source[at..group.end];
    if call.contains(['%', '#'])
        || model.document().translation_in(at..group.end)
        || !source[token.span.end..group.start]
            .trim_matches([' ', '\t'])
            .is_empty()
        || model.conditionals().iter().any(|r| r.span.contains(&at))
        || model
            .invocation_rule(at)
            .is_some_and(|r| r.origin != crate::source_model::RuleOrigin::Builtin)
        || ["maps", "map", "step"].iter().any(|&name| {
            analysis.declared_commands().contains(name)
                || settings.syntax.commands.contains_key(name)
                || settings.arguments.rules.contains_key(name)
                || settings.protect.commands.iter().any(|n| n == name)
        })
    {
        return None;
    }
    let column = |line: &str| super::super::column(line, settings.indent.width);
    if settings.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
        && (settings.wrap.mode == crate::wrap::WrapMode::Preserve
            || !call.contains('\n')
                && column(&source[at - base.len()..group.end]) <= settings.layout.columns)
    {
        return None;
    }
    let newline = if source[at..syntax::line_end(source, at)].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let unit = settings.indent.unit("mandatory-argument", "argument");
    let lines: [String; 4] =
        std::array::from_fn(|depth| format!("{newline}{base}{}", unit.repeat(depth)));
    if settings
        .indent
        .maximum
        .is_some_and(|n| column(&lines[3][newline.len()..]) > n)
    {
        return None;
    }
    let original = &source[group.clone()];
    let mut output = String::with_capacity(original.len());
    render_group(original, 0, &lines, &mut output)?;
    (output != original).then_some(output)
}

fn render_group(group: &str, depth: usize, lines: &[String; 4], out: &mut String) -> Option<()> {
    let name = ["maps", "map", "step"][depth];
    let mut rest = &group[1..group.len() - 1];
    out.push('{');
    let mut any = false;
    loop {
        let next = rest.trim_start_matches([' ', '\t', '\r', '\n']);
        if rest[..rest.len() - next.len()]
            .bytes()
            .filter(|&b| b == b'\n')
            .count()
            > 1
        {
            return None;
        }
        if next.is_empty() {
            break;
        }
        let (command, mut end) = syntax::command_at(next, 0)?;
        if command != name {
            return None;
        }
        if next[end..].starts_with('[') {
            end = option_end(next, end)?;
        } else if name == "step" {
            return None;
        }
        out.push_str(&lines[depth + 1]);
        out.push_str(&next[..end]);
        if name != "step" {
            let close = syntax::balanced_end(next, end, b'{', b'}')?;
            render_group(&next[end..close], depth + 1, lines, out)?;
            end = close;
        }
        rest = &next[end..];
        any = true;
    }
    out.push_str(&lines[depth]);
    out.push('}');
    any.then_some(())
}

// LaTeX ends an optional argument at the first unbraced closing bracket.
// A bracket inside a braced regular expression has no structural meaning.
fn option_end(text: &str, start: usize) -> Option<usize> {
    let mut pos = start + 1;
    while let Some(&byte) = text.as_bytes().get(pos) {
        match byte {
            b']' => return Some(pos + 1),
            b'{' => pos = syntax::balanced_end(text, pos, b'{', b'}')?,
            b'\\' => pos = syntax::command_at(text, pos)?.1,
            b'[' | b'}' | b'\n' | b'\r' => return None,
            _ => pos += 1,
        }
    }
    None
}
