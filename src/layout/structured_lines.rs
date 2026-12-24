//! Line-oriented layout for index entries, postfix proof trees and tabbing stops.
use crate::edit_plan::RuleEdits;
use crate::source_analysis::SourceAnalysis;
use crate::{CompiledConfig, FormatError, syntax};
use std::ops::Range;

pub(super) fn depths(
    source: &str,
    body: Range<usize>,
    environment: &str,
    analysis: &SourceAnalysis<'_>,
    config: &CompiledConfig,
) -> Vec<(usize, usize)> {
    if environment == "tabbing" {
        return tabbing_depths(source, body);
    }
    let mut index_depth = 0;
    let mut index_continuation = false;
    let mut result = Vec::new();
    let mut statements = Vec::new();
    let mut offset = body.start;
    for line in source[body].split_inclusive('\n') {
        let start = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
        offset += line.len();
        let text = source[start..offset].trim_end();
        if text.is_empty() || text.starts_with('%') {
            index_continuation = false;
            continue;
        }
        let command = syntax::command_at(text, 0);
        if environment == "theindex" {
            let name = command.map_or("", |(name, _)| name);
            if matches!(name, "item" | "subitem" | "subsubitem" | "indexspace")
                && (analysis.declared_commands().contains(name)
                    || config.config.syntax.commands.contains_key(name))
            {
                return Vec::new();
            }
            if matches!(name, "begin" | "end") {
                return Vec::new();
            }
            index_depth = match name {
                "item" | "indexspace" => 0,
                "subitem" => 1,
                "subsubitem" => 2,
                _ => index_depth,
            };
            let page_list = index_continuation && text.split(',').all(page_reference);
            index_continuation = page_list || matches!(name, "item" | "subitem" | "subsubitem");
            if page_list {
                result.push((start, index_depth + 1));
                continue;
            }
            if index_depth > 0 {
                result.push((start, index_depth));
            }
            continue;
        }
        let Some((name, end)) = command else {
            return Vec::new();
        };
        let context = analysis.model().invocation_context_at(start);
        if context.possibly_has_package("proof") || config.config.syntax.commands.contains_key(name)
        {
            return Vec::new();
        }
        let resolved = analysis
            .model()
            .invocation_rule(start)
            .filter(|r| r.origin == crate::source_model::RuleOrigin::Builtin && r.name != name);
        if resolved.is_none() && analysis.declared_commands().contains(name) {
            return Vec::new();
        }
        let name = resolved.map_or(name, |r| r.name.as_str());
        let ebproof = context.has_package("ebproof") && !context.possibly_has_package("bussproofs");
        if !ebproof && context.possibly_has_package("ebproof") {
            return Vec::new();
        }
        let Some(arity) = proof_arity(name, &text[end..], ebproof) else {
            return Vec::new();
        };
        statements.push((start, arity));
    }
    if environment == "theindex" {
        return result;
    }
    // Read postfix notation from the conclusion back to its premises.
    let mut required = vec![0];
    let mut label_depth = None;
    for (start, arity) in statements.into_iter().rev() {
        let depth = if let ProofStep::Inference(count) = arity {
            let Some(depth) = required.pop() else {
                return Vec::new();
            };
            required.extend(std::iter::repeat_n(depth + 1, count));
            label_depth = Some(depth);
            depth
        } else if let Some(depth) = label_depth {
            depth
        } else {
            return Vec::new();
        };
        if depth > 0 {
            result.push((start, depth));
        }
    }
    if required.is_empty() {
        result
    } else {
        Vec::new()
    }
}

enum ProofStep {
    Inference(usize),
    Annotation,
}

fn proof_arity(name: &str, arg: &str, ebproof: bool) -> Option<ProofStep> {
    let mut arg = arg.trim_start();
    let optional = |s: &str| {
        if s.starts_with('[') {
            syntax::balanced_end(s, 0, b'[', b']')
        } else {
            Some(0)
        }
    };
    if ebproof {
        arg = arg[optional(arg)?..].trim_start();
    }
    let arity = match (ebproof, name) {
        (true, "infer" | "ebproofinfer") => {
            let (n, end) = if arg.starts_with('{') {
                let end = syntax::literal_group_end(arg, 0)?;
                (&arg[1..end - 1], end)
            } else {
                (arg.get(..1)?, 1)
            };
            let count = n.parse::<usize>().ok().filter(|n| *n <= 1024)?;
            arg = arg[end..].trim_start();
            arg = arg[optional(arg)?..].trim_start();
            Some(count)
        }
        (true, "hypo" | "ebproofhypo") | (false, "AxiomC" | "Axiom") => Some(0),
        (false, "UnaryInfC" | "UnaryInf") => Some(1),
        (false, "BinaryInfC" | "BinaryInf") => Some(2),
        (false, "TrinaryInfC" | "TrinaryInf") => Some(3),
        (false, "QuaternaryInfC" | "QuaternaryInf") => Some(4),
        (false, "QuinaryInfC" | "QuinaryInf") => Some(5),
        (false, "LeftLabel" | "RightLabel") | (true, "set" | "ebproofset") => None,
        (
            false,
            "singleLine" | "doubleLine" | "noLine" | "solidLine" | "dottedLine" | "dashedLine"
            | "alwaysSingleLine" | "alwaysDoubleLine" | "alwaysNoLine" | "alwaysSolidLine"
            | "alwaysDottedLine" | "alwaysDashedLine" | "rootAtTop" | "rootAtBottom"
            | "alwaysRootAtTop" | "alwaysRootAtBottom",
        ) if arg.is_empty() || arg.starts_with('%') => return Some(ProofStep::Annotation),
        _ => return None,
    };
    let end = if !ebproof && arity.is_some() && !name.ends_with('C') {
        let tail = arg.strip_prefix('$')?;
        let close = tail.find('$')?;
        let (left, right) = tail[..close].split_once(r"\fCenter")?;
        if left.contains(['%', '{', '}'])
            || right.contains(['%', '{', '}'])
            || right.starts_with(|c: char| c.is_ascii_alphabetic())
        {
            return None;
        }
        close + 2
    } else {
        syntax::literal_group_end(arg, 0)?
    };
    let tail = arg[end..].trim_start();
    (tail.is_empty() || tail.starts_with('%'))
        .then(|| arity.map_or(ProofStep::Annotation, ProofStep::Inference))
}

// Margin changes take effect on the next complete tabbing row. An uncertain
// boundary or an explicit tab-stop stack makes the inferred depths ambiguous.
fn tabbing_depths(source: &str, body: Range<usize>) -> Vec<(usize, usize)> {
    let mut result = Vec::new();
    let mut depth = 0usize;
    let mut offset = body.start;
    let mut last_row_ended = true;
    let mut comments = Vec::new();
    for line in source[body].split_inclusive('\n') {
        let text = line.trim_start_matches([' ', '\t']);
        let start = offset + line.len() - text.len();
        offset += line.len();
        let text = text.trim_end();
        if text.is_empty() {
            comments.clear();
            continue;
        }
        if text.starts_with('%') {
            if depth > 0 {
                comments.push((start, depth));
            }
            continue;
        }
        result.append(&mut comments);
        if !last_row_ended {
            return Vec::new();
        }
        if depth > 0 {
            result.push((start, depth));
        }
        last_row_ended = false;
        let mut cursor = 0;
        while cursor < text.len() {
            match text.as_bytes()[cursor] {
                b'%' => break,
                b'{' => {
                    let Some(end) = syntax::literal_group_end(text, cursor) else {
                        return Vec::new();
                    };
                    cursor = end;
                }
                b'\\' => {
                    let Some((name, end)) = syntax::command_at(text, cursor) else {
                        return Vec::new();
                    };
                    match name {
                        "+" => depth += 1,
                        "-" => {
                            let Some(next) = depth.checked_sub(1) else {
                                return Vec::new();
                            };
                            depth = next;
                        }
                        "=" | ">" | "<" | "`" | "'" => (),
                        "\\" | "kill" => {
                            let tail = text[end..].trim_start();
                            let tail = if name == "\\" && tail.starts_with('[') {
                                let Some(close) = syntax::balanced_end(tail, 0, b'[', b']') else {
                                    return Vec::new();
                                };
                                if !crate::packages::tikz_diagrams::literal_dimension(
                                    &tail[1..close - 1],
                                ) {
                                    return Vec::new();
                                }
                                tail[close..].trim_start()
                            } else {
                                tail
                            };
                            if !(tail.is_empty() || tail.starts_with('%')) {
                                return Vec::new();
                            }
                            last_row_ended = true;
                            break;
                        }
                        _ => return Vec::new(),
                    }
                    cursor = end;
                }
                b'}' | b'$' | b'#' => return Vec::new(),
                _ => cursor = text.ceil_char_boundary(cursor + 1),
            }
        }
    }
    result
}

// Pad existing horizontal gaps only. Introducing the first space before \\=
// changes the width of the typeset field and therefore the physical tab stop.
fn fields(line: &str) -> Option<(Vec<Range<usize>>, bool)> {
    let mut gaps = Vec::new();
    let mut sets = false;
    let mut cursor = 0;
    while cursor < line.len() {
        match line.as_bytes()[cursor] {
            b'%' => break,
            b'{' => cursor = syntax::literal_group_end(line, cursor)?,
            b'}' | b'$' | b'#' => return None,
            b'\\' => {
                let (name, end) = syntax::command_at(line, cursor)?;
                match name {
                    "=" | ">" => {
                        let start = line[..cursor].trim_end_matches([' ', '\t']).len();
                        gaps.push(start..cursor);
                        sets |= name == "=";
                    }
                    "+" | "-" if line[end..].trim_start().starts_with(r"\\") => (),
                    "kill" | "\\" => {
                        let mut tail = line[end..].trim();
                        if name == "\\" && tail.starts_with('[') {
                            let close = syntax::balanced_end(tail, 0, b'[', b']')?;
                            if !crate::packages::tikz_diagrams::literal_dimension(
                                &tail[1..close - 1],
                            ) {
                                return None;
                            }
                            tail = tail[close..].trim_start();
                        }
                        if !tail.is_empty() && !tail.starts_with('%') {
                            return None;
                        }
                        break;
                    }
                    _ => return None,
                }
                cursor = end;
            }
            _ => cursor = line.ceil_char_boundary(cursor + 1),
        }
    }
    (!gaps.is_empty()).then_some((gaps, sets))
}

fn align_rows(
    rows: &mut Vec<(usize, Vec<Range<usize>>)>,
    source: &str,
    tab_width: usize,
    edits: &mut RuleEdits,
) {
    let mut widths = Vec::<usize>::new();
    for (start, gaps) in rows.iter() {
        let mut previous = 0;
        for (i, gap) in gaps.iter().enumerate() {
            let width = crate::wrap::display_width(
                &source[start + previous..start + gap.start],
                0,
                tab_width,
            );
            if i == widths.len() {
                widths.push(width);
            } else {
                widths[i] = widths[i].max(width);
            }
            previous = gap.end;
        }
    }
    for (start, gaps) in rows.drain(..) {
        let mut previous = 0;
        for (i, gap) in gaps.into_iter().enumerate() {
            if !gap.is_empty() {
                let width = crate::wrap::display_width(
                    &source[start + previous..start + gap.start],
                    0,
                    tab_width,
                );
                let padding = " ".repeat(widths[i] - width + 1);
                let span = start + gap.start..start + gap.end;
                if source[span.clone()] != padding {
                    edits.edits.replace(span, padding);
                }
            }
            previous = gap.end;
        }
    }
}

pub(super) fn tabbing(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut crate::parse_context::ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let mut edits = RuleEdits::default();
    if analysis.declared_environments().contains("tabbing")
        || config
            .config
            .syntax
            .environment_arguments
            .contains_key("tabbing")
        || config
            .config
            .alignment
            .rules
            .get("tabbing")
            .is_some_and(|rule| rule.enabled == Some(false))
    {
        return Ok(edits);
    }
    for env in parsed
        .environment_ranges(&config.config)?
        .iter()
        .filter(|env| env.name == "tabbing")
    {
        if syntax::overlaps(&env.body, &parsed.protected) {
            continue;
        }
        let mut offset = env.body.start;
        let mut rows = Vec::new();
        edits.reads.push(env.body.clone());
        let tab_width = config.config.indent.width;
        for line in source[env.body.clone()].split_inclusive('\n') {
            let parsed = fields(line);
            if parsed.as_ref().is_none_or(|(_, sets)| *sets) {
                align_rows(&mut rows, source, tab_width, &mut edits);
            }
            if let Some((gaps, _)) = parsed {
                rows.push((offset, gaps));
            }
            offset += line.len();
        }
        align_rows(&mut rows, source, tab_width, &mut edits);
    }
    Ok(edits)
}

fn bitboxes(line: &str) -> Option<(Vec<&str>, Vec<Range<usize>>)> {
    let line = line.trim_end();
    let line = line.strip_suffix(r"\\").unwrap_or(line).trim_end();
    let mut cursor = line.len() - line.trim_start_matches([' ', '\t']).len();
    let mut widths = Vec::new();
    let mut gaps = Vec::new();
    loop {
        let rest = line[cursor..].strip_prefix(r"\bitbox")?;
        let width_arg = if let Some(border) = rest.strip_prefix('[') {
            let (s, tail) = border.split_once(']')?;
            if !s.bytes().all(|b| b"lrtb".contains(&b)) {
                return None;
            }
            tail
        } else {
            rest
        };
        let (width, tail) = width_arg.strip_prefix('{')?.split_once('}')?;
        if width.is_empty() || !width.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        widths.push(&rest[..rest.len() - tail.len()]);
        let end = syntax::literal_group_end(tail, 0)?;
        if tail[..end].contains(['\\', '%', '#', '$', '&', '^', '~', '_']) {
            return None;
        }
        let rest = &tail[end..];
        if rest.is_empty() {
            break;
        }
        let start = line.len() - rest.len();
        cursor = line.len() - rest.trim_start_matches([' ', '\t']).len();
        if cursor == start {
            return None;
        }
        gaps.push(start..cursor);
    }
    (widths.len() > 1).then_some((widths, gaps))
}

pub(super) fn bytefield(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut crate::parse_context::ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let mut edits = RuleEdits::default();
    let analysis = parsed.analysis(&config.config);
    if analysis.declared_commands().contains("bitbox")
        || analysis.declared_environments().contains("bytefield")
        || config.config.syntax.commands.contains_key("bitbox")
        || config
            .config
            .alignment
            .rules
            .get("bytefield")
            .is_some_and(|r| r.enabled == Some(false))
    {
        return Ok(edits);
    }
    for env in parsed
        .environment_ranges(&config.config)?
        .iter()
        .filter(|e| e.name == "bytefield")
    {
        let mut rows = Vec::new();
        let mut widths = Vec::new();
        let mut offset = env.body.start;
        let mut previous_ended = true;
        edits.reads.push(env.body.clone());
        for line in source[env.body.clone()].split_inclusive('\n') {
            let range = offset..offset + line.len();
            let complete = line.trim_end().ends_with(r"\\")
                || source[range.end..env.body.end].trim().is_empty();
            let fields = bitboxes(line).filter(|_| {
                previous_ended && complete && !syntax::overlaps(&range, &parsed.protected)
            });
            if fields.as_ref().is_none_or(|(w, _)| *w != widths) {
                if rows.len() > 1 {
                    align_rows(&mut rows, source, config.config.indent.width, &mut edits);
                } else {
                    rows.clear();
                }
            }
            if let Some((w, gaps)) = fields {
                widths = w;
                rows.push((offset, gaps));
            }
            let code = line.split('%').next().unwrap_or("").trim_end();
            if !code.is_empty() {
                previous_ended = offset == env.body.start || code.ends_with(r"\\");
            }
            offset += line.len();
        }
        if rows.len() > 1 {
            align_rows(&mut rows, source, config.config.indent.width, &mut edits);
        }
    }
    Ok(edits)
}

fn page_reference(page: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let page = page.trim_matches([' ', '\t']);
    page.split_once("--")
        .map_or_else(|| digits(page), |(a, b)| digits(a) && digits(b))
}
pub(super) fn index_pages(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut crate::parse_context::ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let mut edits = RuleEdits::default();
    if analysis.declared_environments().contains("theindex")
        || config
            .config
            .syntax
            .environment_arguments
            .contains_key("theindex")
    {
        return Ok(edits);
    }
    for env in parsed
        .environment_ranges(&config.config)?
        .iter()
        .filter(|e| e.name == "theindex")
    {
        let mut continuation = false;
        let mut offset = env.body.start;
        edits.reads.push(env.body.clone());
        for physical in source[env.body.clone()].split_inclusive('\n') {
            let start = offset;
            offset += physical.len();
            let line = physical.trim_end();
            let text = line.trim_start();
            let follows = continuation;
            continuation = false;
            if syntax::overlaps(&(start..offset), &parsed.protected) {
                continue;
            }
            if follows && text.split(',').all(page_reference) {
                continuation = true;
                let replacement = text
                    .split(',')
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join(", ");
                if text != replacement {
                    edits.edits.replace(
                        start + line.len() - text.len()..start + line.len(),
                        replacement,
                    );
                }
                continue;
            }
            let Some((name, end)) = syntax::command_at(text, 0) else {
                continue;
            };
            if !matches!(name, "item" | "subitem" | "subsubitem")
                || analysis.declared_commands().contains(name)
                || config.config.syntax.commands.contains_key(name)
                || syntax::overlaps(&(start..offset), &parsed.protected)
            {
                continue;
            }
            let body = &text[end..];
            if body.contains(['%', '{', '}', '\\']) {
                continue;
            }
            continuation = true;
            let mut first = line.len();
            let mut count = 0;
            for (comma, _) in line.rmatch_indices(',') {
                let page = line[comma + 1..first].trim_matches([' ', '\t']);
                if !page_reference(page) {
                    break;
                }
                first = comma;
                count += 1;
            }
            // Require a plain term before the numeric suffix. Page ranges and
            // macro-based page references are left as a single untouched list.
            if count < 2
                || line[..first]
                    .trim_end()
                    .ends_with(|c: char| c.is_ascii_digit())
            {
                continue;
            }
            let span = start + first..start + line.len();
            let replacement = line[first..]
                .split(',')
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(", ");
            if source[span.clone()] != replacement {
                edits.edits.replace(span, replacement);
            }
        }
    }
    Ok(edits)
}
