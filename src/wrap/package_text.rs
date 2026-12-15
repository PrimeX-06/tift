//! Package-owned prose that needs stricter eligibility than ordinary arguments.

use super::{intersects, is_non_prose_environment, is_wrappable_command, safe_text_body};
use crate::parse_context::ParsedText;
use crate::source_analysis::SourceAnalysis;
use crate::source_model::{RuleMeaning, RuleOrigin};
use crate::syntax::{self, BlockKind, SharedBlock};
use crate::{CompiledConfig, layout, trivia};
use std::collections::HashSet;
use std::ops::Range;

pub(super) fn command(name: &str) -> bool {
    legacy_command(name) || prose_package(name).is_some()
}

pub(super) fn prose_package(name: &str) -> Option<&'static str> {
    Some(match name {
        "foreignlanguage" => "babel",
        "only" | "onslide" | "uncover" | "visible" | "invisible" => "beamer",
        "href" => "hyperref",
        "blockquote" | "foreignquote" => "csquotes",
        "todo" => "todonotes",
        "affil" => "authblk",
        "added" | "deleted" | "highlight" | "replaced" => "changes",
        "endnote" | "endnotetext" => "endnotes",
        "pdfcomment" => "pdfcomment",
        "ParallelLText" | "ParallelRText" => "parallel",
        "colchunk" => "parcolumns",
        "pagenote" => "pagenote",
        _ => return None,
    })
}

pub(super) fn legacy_command(name: &str) -> bool {
    matches!(
        name,
        "intertext" | "shortintertext" | "longnewglossaryentry"
    )
}

pub(super) fn inline_link_body(source: &str, start: usize) -> Option<(Range<usize>, usize)> {
    let ("href", mut cursor) = crate::syntax::command_at(source, start)? else {
        return None;
    };
    cursor = crate::trivia::skip(source, cursor);
    if source.as_bytes().get(cursor) == Some(&b'[') {
        cursor = super::balanced_end(source, cursor, b'[', b']', &[])?;
        cursor = crate::trivia::skip(source, cursor);
    }
    if source.as_bytes().get(cursor) != Some(&b'{') {
        return None;
    }
    let target_end = super::balanced_end(source, cursor, b'{', b'}', &[])?;
    let display_start = crate::trivia::skip(source, target_end);
    if source.as_bytes().get(display_start) != Some(&b'{') {
        return None;
    }
    let display_end = super::balanced_end(source, display_start, b'{', b'}', &[])?;
    Some((display_start + 1..display_end - 1, display_end))
}

pub(super) fn arguments<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsed: &ParsedText,
    declared: &HashSet<String>,
) -> Vec<(&'s str, Range<usize>)> {
    let Some(blocks) = &parsed.blocks else {
        return Vec::new();
    };
    let analysis = parsed.analysis(&config.config);
    let mut arguments = Vec::new();
    for block in blocks
        .iter()
        .filter(|block| block.kind == BlockKind::Command)
    {
        let Some((name, end)) = syntax::command_at(source, block.begin.start) else {
            continue;
        };
        let package_owned = !legacy_command(name);
        if !command(name)
            || (!package_owned && !is_wrappable_command(name, config, declared))
            || (package_owned && !is_configured_text_command(name, config))
            || !builtin_binding(block.begin.start, name, config, &analysis)
        {
            continue;
        }
        if package_owned {
            if let Some(bodies) = prose_bodies(source, end, block, blocks, config, &analysis) {
                arguments.extend(
                    bodies
                        .into_iter()
                        .filter(|body| {
                            !intersects(body.clone(), &parsed.protected)
                                && plain_prose_body(&source[body.clone()])
                        })
                        .map(|body| (name, body)),
                );
            }
            continue;
        }
        let body = if name == "longnewglossaryentry" {
            glossary_body(source, end, block, blocks, config, parsed, &analysis)
        } else {
            intertext_body(source, end, block, blocks, config, parsed, &analysis)
        };
        if let Some(body) = body
            && !intersects(body.clone(), &parsed.protected)
            && safe_text_body(source, body.clone(), declared, config)
        {
            arguments.push((name, body));
        }
    }
    arguments
}

fn prose_bodies(
    source: &str,
    end: usize,
    block: &SharedBlock,
    blocks: &[SharedBlock],
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> Option<Vec<Range<usize>>> {
    let name = block.name.as_str();
    let model = analysis.model();
    if end < block.begin.end || end > source.len() {
        return None;
    }
    let (invocation_name, _) = syntax::command_at(source, block.begin.start)?;
    if invocation_name != name {
        return None;
    }
    let context = model.invocation_context_at(block.begin.start);
    let package = prose_package(name)?;
    let overlay = matches!(
        name,
        "only" | "onslide" | "uncover" | "visible" | "invisible"
    );
    let foreign_language = name == "foreignlanguage";
    let overlay_class = matches!(model.document_class(), Some("beamer" | "ltx-talk"));
    if (overlay && !overlay_class)
        || (overlay && !safe_overlay_frame(block, blocks, source))
        || (foreign_language && !context.has_package("babel"))
        || (!overlay && !foreign_language && !context.has_package(package))
        || !ordinary_ancestors(block, blocks, config, analysis)
        || model
            .opaque_ranges()
            .iter()
            .any(|range| range.start < block.begin.end && block.begin.start < range.end)
    {
        return None;
    }

    let mut inline_todo = false;
    let (body, call_end) = if overlay {
        overlay_body(source, end)?
    } else if foreign_language {
        foreignlanguage_body(source, end)?
    } else if name == "href" {
        href_body(source, end, analysis)?
    } else {
        let mut cursor = trivia::skip(source, end);
        if matches!(
            package,
            "changes" | "endnotes" | "pdfcomment" | "parcolumns" | "todonotes" | "authblk"
        ) && source.as_bytes().get(cursor) == Some(&b'[')
        {
            let option_end = syntax::balanced_end(source, cursor, b'[', b']')?;
            inline_todo = name == "todo" && source[cursor + 1..option_end - 1].trim() == "inline";
            cursor = trivia::skip(source, option_end);
        }
        if name == "foreignquote" {
            let language_end = syntax::literal_group_end(source, cursor)?;
            let language = &source[cursor + 1..language_end - 1];
            if language.is_empty()
                || !language
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return None;
            }
            cursor = trivia::skip(source, language_end);
        }
        if source.as_bytes().get(cursor) != Some(&b'{') {
            return None;
        }
        let group = syntax::balanced_end(source, cursor, b'{', b'}')?;
        (cursor + 1..group - 1, group)
    };
    let mut bodies = vec![body];
    let call_end = if name == "replaced" {
        let start = trivia::skip(source, call_end);
        let end = syntax::balanced_end(source, start, b'{', b'}')?;
        bodies.push(start + 1..end - 1);
        end
    } else {
        call_end
    };
    let call = block.begin.start..call_end;
    if !matches!(name, "href" | "blockquote") {
        let line = syntax::line_start(source, call.start)..syntax::line_end(source, call.end);
        let multiline = if matches!(
            name,
            "todo" | "only" | "onslide" | "uncover" | "visible" | "invisible" | "foreignlanguage"
        ) {
            source[bodies[0].clone()].contains('\n')
        } else {
            source[call.clone()].contains('\n')
        };
        if (multiline
            && !matches!(
                name,
                "only" | "onslide" | "uncover" | "visible" | "invisible" | "foreignlanguage"
            ))
            || !source[call.end..line.end].trim().is_empty()
            || (!multiline
                && super::display_width(
                    source[line].trim_end_matches(['\r', '\n']),
                    0,
                    config.config.indent.width,
                ) <= config.config.wrap.columns)
            || (name == "affil" && !source[bodies[0].clone()].contains(", "))
        {
            return None;
        }
    }
    let prefix = &source[syntax::line_start(source, call.start)..call.start];
    if !(standalone_call(source, call.clone()) || inline_todo && plain_prose_body(prefix))
        || (matches!(name, "href" | "blockquote" | "foreignquote" | "added")
            && !standalone_predecessor(source, call.clone()))
        || bodies
            .iter()
            .any(|body| intersects(body.clone(), model.lexical_protection()))
        || intersects(call.clone(), model.stored_argument_ranges())
        || intersects(call, model.opaque_ranges())
    {
        return None;
    }
    Some(bodies)
}

fn overlay_body(source: &str, end: usize) -> Option<(Range<usize>, usize)> {
    let mut cursor = trivia::skip(source, end);
    if source.as_bytes().get(cursor) == Some(&b'+') {
        cursor += 1;
    }
    if source.as_bytes().get(cursor) != Some(&b'<') {
        return None;
    }
    let spec_end = syntax::balanced_end(source, cursor, b'<', b'>')?;
    if source[cursor + 1..spec_end - 1].trim().is_empty() {
        return None;
    }
    cursor = trivia::skip(source, spec_end);
    if source.as_bytes().get(cursor) != Some(&b'{') {
        // In particular, keep unbraced onslide declarations available to
        // Beamer's existing declaration indentation rules.
        return None;
    }
    let group_end = syntax::balanced_end(source, cursor, b'{', b'}')?;
    Some((cursor + 1..group_end - 1, group_end))
}

fn foreignlanguage_body(source: &str, end: usize) -> Option<(Range<usize>, usize)> {
    let groups =
        layout::signature_argument_ranges(source, end..source.len(), b"omm".iter().copied());
    let (language, text) = match groups.as_slice() {
        [language, text] => (language, text),
        [option, language, text] if source.as_bytes().get(option.start) == Some(&b'[') => {
            (language, text)
        }
        _ => return None,
    };
    if source.as_bytes().get(language.start) != Some(&b'{')
        || source.as_bytes().get(text.start) != Some(&b'{')
        || source[language.start + 1..language.end - 1]
            .trim()
            .is_empty()
        || !source[language.start + 1..language.end - 1]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    Some((text.start + 1..text.end - 1, text.end))
}

fn safe_overlay_frame(block: &SharedBlock, blocks: &[SharedBlock], source: &str) -> bool {
    let mut parent = block.parent;
    let mut frame = None;
    while let Some(index) = parent {
        let ancestor = &blocks[index];
        if ancestor.kind == BlockKind::Environment && ancestor.name == "frame" {
            frame = Some((index, ancestor));
            break;
        }
        parent = ancestor.parent;
    }
    let Some((frame_index, frame)) = frame else {
        return false;
    };
    let option_start = trivia::skip(source, frame.begin.end);
    if source.as_bytes().get(option_start) == Some(&b'[')
        && let Some(option_end) = syntax::balanced_end(source, option_start, b'[', b']')
        && source[option_start + 1..option_end - 1]
            .split(',')
            .any(|option| option.trim().split('=').next() == Some("fragile"))
    {
        return false;
    }
    !blocks.iter().any(|candidate| {
        candidate.kind == BlockKind::Environment
            && matches!(
                candidate.name.as_str(),
                "verbatim"
                    | "verbatim*"
                    | "Verbatim"
                    | "BVerbatim"
                    | "LVerbatim"
                    | "lstlisting"
                    | "minted"
            )
            && is_descendant(candidate, frame_index, blocks)
    })
}

fn is_descendant(block: &SharedBlock, ancestor: usize, blocks: &[SharedBlock]) -> bool {
    let mut parent = block.parent;
    while let Some(index) = parent {
        if index == ancestor {
            return true;
        }
        parent = blocks[index].parent;
    }
    false
}

fn href_body(
    source: &str,
    end: usize,
    analysis: &SourceAnalysis<'_>,
) -> Option<(Range<usize>, usize)> {
    let argument_start = trivia::skip(source, end);
    let groups = layout::signature_argument_ranges(
        source,
        argument_start..source.len(),
        b"omm".iter().copied(),
    );
    let (url, visible) = match groups.as_slice() {
        [url, visible]
            if source.as_bytes().get(url.start) == Some(&b'{')
                && source.as_bytes().get(visible.start) == Some(&b'{') =>
        {
            (url, visible)
        }
        [option, url, visible]
            if source.as_bytes().get(option.start) == Some(&b'[')
                && source.as_bytes().get(url.start) == Some(&b'{')
                && source.as_bytes().get(visible.start) == Some(&b'{') =>
        {
            (url, visible)
        }
        _ => return None,
    };
    if intersects(
        url.start + 1..url.end - 1,
        analysis.model().stored_argument_ranges(),
    ) || intersects(url.start + 1..url.end - 1, analysis.model().opaque_ranges())
    {
        return None;
    }
    Some((visible.start + 1..visible.end - 1, visible.end))
}

fn standalone_call(source: &str, call: Range<usize>) -> bool {
    let line_start = source[..call.start].rfind('\n').map_or(0, |at| at + 1);
    let line_end = source[call.end..]
        .find('\n')
        .map_or(source.len(), |at| call.end + at);
    let before = &source[line_start..call.start];
    let after = source[call.end..line_end].trim_start_matches([' ', '\t', '\r']);
    before.trim().is_empty() && (after.trim().is_empty() || after.starts_with('%'))
}

fn standalone_predecessor(source: &str, call: Range<usize>) -> bool {
    let prefix = &source[..call.start];
    let Some(newline) = prefix.rfind('\n') else {
        return true;
    };
    let previous = prefix[..newline].trim_end_matches([' ', '\t', '\r', '\n']);
    if previous.is_empty() {
        return true;
    }
    previous.ends_with('}')
        || previous.ends_with(']')
        || previous.ends_with(';')
        || previous.starts_with('\\') && previous.ends_with('}')
}

pub fn plain_prose_body(body: &str) -> bool {
    !body.trim().is_empty()
        && !body.chars().any(|character| {
            character.is_control() && !matches!(character, '\n' | '\r' | '\t')
                || "\\{}[]$%#&_~^".contains(character)
                || matches!(character, '\u{00a0}' | '\u{202f}' | '\u{2060}')
        })
}

pub(super) fn is_configured_text_command(name: &str, config: &CompiledConfig) -> bool {
    config.text.text_commands.contains(name)
        && !config
            .config
            .protect
            .commands
            .iter()
            .any(|entry| entry == name)
        && !config.config.arguments.rules.contains_key(name)
        && !config.config.syntax.commands.contains_key(name)
        && !config
            .config
            .syntax
            .command_import_events
            .iter()
            .flat_map(|event| event.commands.keys())
            .any(|command| command == name)
        && !config
            .config
            .syntax
            .headings
            .contains_key(name.trim_end_matches('*'))
        && !config.config.syntax.items.iter().any(|entry| entry == name)
        && !config
            .config
            .syntax
            .conditions
            .iter()
            .any(|entry| entry == name)
}

fn builtin_binding(
    at: usize,
    name: &str,
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> bool {
    let model = analysis.model();
    !config
        .config
        .protect
        .commands
        .iter()
        .any(|entry| entry == name)
        && !config.config.arguments.rules.contains_key(name)
        && model
            .invocation_rule(at)
            .map(|rule| (&rule.name, rule.origin, &rule.meaning))
            .or_else(|| {
                model
                    .resolved_rule(name)
                    .map(|rule| (&rule.name, rule.origin, &rule.meaning))
            })
            .is_some_and(|(rule_name, origin, meaning)| {
                rule_name == name
                    && origin == RuleOrigin::Builtin
                    && matches!(meaning, RuleMeaning::Arguments(_))
            })
        && !model
            .conditionals()
            .iter()
            .any(|condition| condition.span.contains(&at))
        && !model
            .declarations()
            .iter()
            .any(|declaration| declaration.span.contains(&at))
        && !model
            .environment_declarations()
            .iter()
            .any(|declaration| declaration.span.contains(&at))
        && !model
            .rules()
            .iter()
            .any(|rule| rule.name == name && rule.origin != RuleOrigin::Builtin)
}

fn ordinary_ancestors(
    block: &SharedBlock,
    blocks: &[SharedBlock],
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> bool {
    let mut parent = block.parent;
    while let Some(index) = parent {
        let ancestor = &blocks[index];
        if ancestor.kind != BlockKind::Environment
            || is_non_prose_environment(&ancestor.name, config)
            || analysis
                .declared_environments()
                .contains(ancestor.name.as_str())
            || config
                .config
                .syntax
                .environment_arguments
                .contains_key(ancestor.name.as_str())
        {
            return false;
        }
        parent = ancestor.parent;
    }
    true
}

fn intertext_body(
    source: &str,
    end: usize,
    block: &SharedBlock,
    blocks: &[SharedBlock],
    config: &CompiledConfig,
    parsed: &ParsedText,
    analysis: &SourceAnalysis<'_>,
) -> Option<Range<usize>> {
    let host = &blocks[block.parent?];
    let context = analysis.model().invocation_context_at(block.begin.start);
    let package = if block.name == "shortintertext" {
        context.has_package("mathtools")
    } else {
        context.has_package("amsmath") || context.has_package("mathtools")
    };
    if !package
        || host.kind != BlockKind::Environment
        || !matches!(
            host.name.trim_end_matches('*'),
            "align" | "alignat" | "flalign" | "xalignat" | "xxalignat" | "gather"
        )
        || analysis
            .declared_environments()
            .contains(host.name.as_str())
        || analysis.declared_commands().contains(host.name.as_str())
        || analysis
            .declared_commands()
            .contains(&format!("end{}", host.name))
        || config
            .config
            .syntax
            .commands
            .contains_key(&format!("end{}", host.name))
        || config
            .config
            .syntax
            .environment_arguments
            .contains_key(host.name.as_str())
        || config
            .config
            .syntax
            .commands
            .contains_key(host.name.as_str())
        || config
            .config
            .alignment
            .rules
            .contains_key(host.name.as_str())
        || !ordinary_ancestors(host, blocks, config, analysis)
    {
        return None;
    }
    let header_end = layout::environment_header_end(
        source,
        host.body.clone(),
        &host.name,
        &config.config,
        analysis,
    );
    if matches!(
        host.name.trim_end_matches('*'),
        "alignat" | "xalignat" | "xxalignat"
    ) {
        let header = source[host.body.start..header_end].trim();
        let count = header
            .strip_prefix('{')
            .and_then(|header| header.strip_suffix('}'))?;
        if count.trim().is_empty() || !count.trim().bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
    }
    let start = trivia::skip(source, end);
    let close = syntax::literal_group_end(source, start)?;
    if close > host.body.end
        || !follows_row_break(source, block, blocks, &parsed.protected)
        || intersects(block.begin.start..close, &parsed.protected)
        || !source[syntax::line_start(source, block.begin.start)..block.begin.start]
            .trim()
            .is_empty()
        || !source[close..syntax::line_end(source, close)]
            .trim()
            .is_empty()
    {
        return None;
    }
    Some(start + 1..close - 1)
}

fn follows_row_break(
    source: &str,
    block: &SharedBlock,
    blocks: &[SharedBlock],
    protected: &[Range<usize>],
) -> bool {
    blocks.iter().rev().any(|previous| {
        previous.kind == BlockKind::Command
            && previous.parent == block.parent
            && previous.begin.start < block.begin.start
            && matches!(previous.name.as_str(), "\\" | "\\*")
            && {
                let mut after = previous.begin.end;
                if source.as_bytes().get(after) == Some(&b'[') {
                    let Some(end) = super::balanced_end(source, after, b'[', b']', protected)
                    else {
                        return false;
                    };
                    after = end;
                }
                after <= block.begin.start && source[after..block.begin.start].trim().is_empty()
            }
    })
}

fn glossary_body(
    source: &str,
    end: usize,
    block: &SharedBlock,
    blocks: &[SharedBlock],
    config: &CompiledConfig,
    parsed: &ParsedText,
    analysis: &SourceAnalysis<'_>,
) -> Option<Range<usize>> {
    let model = analysis.model();
    let context = model.invocation_context_at(block.begin.start);
    if !context.has_package("glossaries")
        || context.possibly_has_package("glossaries-extra")
        || block.parent.is_some()
        || blocks.iter().any(|candidate| {
            candidate.kind == BlockKind::Environment
                && candidate.name == "document"
                && candidate.begin.start <= block.begin.start
        })
    {
        return None;
    }
    let groups =
        layout::signature_argument_ranges(source, end..source.len(), b"mmm".iter().copied());
    let [label, fields, description] = groups.as_slice() else {
        return None;
    };
    if groups
        .iter()
        .any(|group| source.as_bytes().get(group.start) != Some(&b'{'))
    {
        return None;
    }
    let call = block.begin.start..description.end;
    // Only the first two built-in data arguments may cross semantic protection.
    // Lexical/user protection and stored source-defined operands always win.
    let combined_data = label.start..fields.end;
    let only_builtin_data = |ranges: &[Range<usize>]| {
        ranges
            .iter()
            .filter(|range| range.start < call.end && call.start < range.end)
            .all(|range| {
                if range == label || range == fields {
                    return true;
                }
                range == &combined_data && label.end == fields.start
            })
    };
    if !only_builtin_data(model.lexical_protection())
        || intersects(call.clone(), model.opaque_ranges())
        || intersects(call.clone(), model.stored_argument_ranges())
        || !only_builtin_data(&parsed.protected)
        || !ordinary_ancestors(block, blocks, config, analysis)
    {
        return None;
    }
    Some(description.start + 1..description.end - 1)
}
