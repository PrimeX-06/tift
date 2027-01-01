//! Indent existing argument boundaries without reflowing their contents.

use super::{ArgumentsMode, column};
use crate::wrap::WrapMode;
use crate::{CompiledConfig, layout::environment_argument_range, syntax, trivia};
use std::ops::Range;

/// Measure a split cell relative to its first column, before table padding.
pub fn relative_multirow(text: &mut std::borrow::Cow<'_, str>, config: &CompiledConfig) -> bool {
    if !text.starts_with(r"\multirow")
        || !text.contains('\n')
        || text
            .lines()
            .skip(1)
            .any(|line| line.trim_start().starts_with('%'))
    {
        return false;
    }
    let mut edits = Vec::new();
    if layout(text, 0, config, None, |range, value| {
        edits.push((range, value));
    })
    .is_none()
    {
        return false;
    }
    for (range, value) in edits.into_iter().rev() {
        text.to_mut().replace_range(range, &value);
    }
    true
}

fn continuation_signature(base_name: &str, definition: bool) -> Option<&'static str> {
    Some(match base_name {
        "subcaptionbox" | "captionbox" => "og oog",
        "raisebox" => "g oog",
        "multirow" => "ogogog",
        "newtheoremstyle" => "g g g g g g g g g",
        "newcommand" | "renewcommand" | "providecommand" | "DeclareRobustCommand" if definition => {
            "moo g"
        }
        _ => return None,
    })
}

fn valid_tail(source: &str, cursor: usize, name: &str) -> bool {
    let tail = source[cursor..syntax::line_end(source, cursor)].trim_start();
    let table_tail = name == "multirow" && (tail.starts_with('&') || tail.starts_with(r"\\"));
    tail.is_empty() || tail.starts_with('%') || table_tail
}

/// For a definition, return the indentation of a continued replacement group
/// so the macro printer can nest its own body relative to that opening brace.
pub fn layout(
    source: &str,
    at: usize,
    config: &CompiledConfig,
    macro_body: Option<&Range<usize>>,
    mut replace: impl FnMut(Range<usize>, String),
) -> Option<String> {
    let settings = &config.config;
    let (name, end) = syntax::command_at(source, at)?;
    let base_name = name.trim_end_matches('*');
    let signature = continuation_signature(base_name, macro_body.is_some())?;
    let start = syntax::line_start(source, at);
    let base = &source[start..at];
    if !settings.breaks.enabled
        || settings.arguments.mode == ArgumentsMode::Preserve
        || !base.trim_matches([' ', '\t']).is_empty()
        || [name, base_name].iter().any(|key| {
            settings.arguments.rules.contains_key(*key)
                || settings.breaks.rules.contains_key(*key)
                || settings.syntax.commands.contains_key(*key)
                || settings.protect.commands.iter().any(|cmd| cmd == key)
        })
    {
        return None;
    }
    // A space marks a preferred break before the next present argument.
    // Optional slots may be absent, so carry the break to the next slot.
    let mut cursor = end;
    let mut boundaries = Vec::new();
    let mut preferred = false;
    let mut last = end..end;
    for slot in signature.bytes() {
        if slot == b' ' {
            preferred = true;
            continue;
        }
        let next = trivia::header_trivia_end(source, cursor, source.len())?;
        // Keep comment-terminated box boundaries intact across rescans.
        if matches!(base_name, "captionbox" | "subcaptionbox" | "raisebox")
            && source[cursor..next].contains('%')
        {
            return None;
        }
        if slot == b'o' && source.as_bytes().get(next) != Some(&b'[') {
            continue;
        }
        last = environment_argument_range(source, next, source.len(), slot)?;
        if name == "multirow" && source[last.clone()].contains('\n') {
            return None;
        }
        if slot == b'm' && !matches!(source.as_bytes()[next], b'{' | b'\\') {
            return None;
        }
        boundaries.push((cursor..next, preferred));
        preferred = false;
        cursor = last.end;
    }
    if macro_body.is_some_and(|body| body.start != last.start + 1 || body.end + 1 != cursor) {
        return None;
    }
    if !valid_tail(source, cursor, name) {
        return None;
    }
    let call = &source[start..cursor];
    if call.contains("^^") || settings.syntax.may_translate_fragment(call) {
        return None;
    }
    let indent = &settings.indent;
    let tab = indent.width.max(1);
    let wrap = !call.contains('\n')
        && matches!(
            settings.wrap.mode,
            WrapMode::Wrap | WrapMode::Rewrap | WrapMode::Stable
        )
        && column(call, tab) > settings.layout.columns;
    let newline = if source[start..syntax::line_end(source, at)].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut continued = false;
    let mut prefix = String::new();
    for (gap, split) in boundaries {
        let line = syntax::line_start(source, gap.end);
        let existing = line > gap.start;
        if !(existing || wrap && split) {
            continue;
        }
        if !continued {
            let category = if source.as_bytes()[gap.end] == b'[' {
                "optional-argument"
            } else {
                "mandatory-argument"
            };
            prefix = format!("{base}{}", indent.unit(category, base_name));
            if indent.maximum.is_some_and(|max| column(&prefix, tab) > max) {
                return None;
            }
            continued = true;
        }
        if existing {
            if source[line..gap.end] != prefix {
                replace(line..gap.end, prefix.clone());
            }
        } else {
            replace(gap, format!("{newline}{prefix}"));
        }
    }
    continued.then_some(prefix)
}
