//! Pseudocode bodies from alg, algorithms and algorithmicx.

use crate::parse_context::ParseContext;
use crate::source_analysis::SourceAnalysis;
use crate::{CompiledConfig, FormatError, syntax};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

pub const VERBATIM_ENVIRONMENTS: &[&str] = &[
    // algorithms/algorithmic.sty:123 and algorithmicx/algorithmicx.sty:74
    // both define `algorithmic` with one optional line-number frequency.
    // algpseudocode.sty loads algorithmicx and supplies the pseudocode commands
    // used inside this environment (algpseudocode.sty:28--29, 51--81).
    // algorithms/algorithm.sty:80--96 declares the `algorithm` float.
    // That float and algorithm2e environments stay on their own structural
    // paths; algorithm2e formatting remains in code_layout.rs.
    "algorithmic",
];

#[expect(
    clippy::too_many_lines,
    reason = "Statement wrapping keeps package guards and continuation state in one source-order pass."
)]
pub fn wrap_states<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    if !config.config.indent.algpseudocode || !source.contains(r"\State") {
        return Ok(Cow::Borrowed(source));
    }
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let protected = &parsed.protected;
    let mut edits = crate::edit_plan::EditPlan::new();
    for block in syntax::verbatim_blocks_with_ranges(source, protected)
        .into_iter()
        .filter(|block| block.name == "algorithmic")
    {
        let invocation = analysis.model().invocation_context_at(block.begin.start);
        if !invocation.has_package("algpseudocode")
            || invocation.possibly_has_package("algorithmic")
            || invocation.possibly_has_package("algpascal")
            || invocation.possibly_has_package("algc")
            || analysis.declared_environments().contains("algorithmic")
            || config
                .config
                .syntax
                .environment_arguments
                .contains_key("algorithmic")
        {
            continue;
        }
        let body = &source[block.body.clone()];
        let mut offset = 0;
        let mut continuation_width = None;
        for line in body.split_inclusive('\n') {
            let end = offset + line.len();
            let content = line.trim_end_matches(['\r', '\n']);
            let first = content.len() - content.trim_start_matches([' ', '\t']).len();
            let statement = &content[first..];
            let Some((name, command_end)) = syntax::command_at(statement, 0) else {
                if statement.trim().is_empty() || statement.starts_with('%') {
                    continuation_width = None;
                } else if let Some(width) = continuation_width {
                    let rendered = format!("{}{statement}{}", " ".repeat(width), line_ending(line));
                    if rendered != line {
                        edits.replace(block.body.start + offset..block.body.start + end, rendered);
                    }
                }
                offset = end;
                continue;
            };
            continuation_width = None;
            if !matches!(name, "State" | "Statex") {
                offset = end;
                continue;
            }
            let payload = &statement[command_end..];
            if payload.contains(['\\', '{', '}', '$', '%', '#', '^', '~'])
                || payload.trim().is_empty()
            {
                offset = end;
                continue;
            }
            let prefix = format!("{}{} ", &content[..first], &statement[..command_end]);
            let continuation = " ".repeat(crate::wrap::display_width(
                &prefix,
                0,
                config.config.indent.width,
            ));
            let first_column = crate::wrap::display_width(&prefix, 0, config.config.indent.width);
            continuation_width = Some(first_column);
            if crate::wrap::display_width(content, 0, config.config.indent.width)
                <= config.config.layout.columns
                || first_column >= config.config.layout.columns
            {
                offset = end;
                continue;
            }
            let words = payload.split_whitespace().collect::<Vec<_>>();
            if words.len() < 2 {
                offset = end;
                continue;
            }
            let mut rendered = prefix.clone();
            let mut column = first_column;
            for word in words {
                let word_width = crate::wrap::display_width(word, 0, config.config.indent.width);
                if column > first_column && column + 1 + word_width > config.config.layout.columns {
                    rendered.push_str(line_ending(line));
                    rendered.push_str(&continuation);
                    rendered.push_str(word);
                    column = crate::wrap::display_width(word, 0, config.config.indent.width)
                        + continuation.len();
                } else {
                    if column > first_column {
                        rendered.push(' ');
                        column += 1;
                    }
                    rendered.push_str(word);
                    column += word_width;
                }
            }
            if line.ends_with("\r\n") {
                rendered.push_str("\r\n");
            } else if line.ends_with('\n') {
                rendered.push('\n');
            }
            if rendered != content {
                edits.replace(block.body.start + offset..block.body.start + end, rendered);
            }
            offset = end;
        }
    }
    if edits.is_empty() {
        Ok(Cow::Borrowed(source))
    } else {
        edits.apply_borrowing(source)
    }
}

fn line_ending(line: &str) -> &'static str {
    if line.ends_with("\r\n") {
        "\r\n"
    } else if line.ends_with('\n') {
        "\n"
    } else {
        ""
    }
}

pub fn align_comments<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    if !config.config.align_comments() || !source.contains(r"\begin{algorithmic}") {
        return Ok(Cow::Borrowed(source));
    }
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    if config
        .config
        .syntax
        .environment_arguments
        .contains_key("algorithmic")
        || analysis.declared_environments().contains("algorithmic")
    {
        return Ok(Cow::Borrowed(source));
    }
    let mut groups = Vec::new();
    for block in syntax::verbatim_blocks_with_ranges(source, &parsed.protected) {
        if block.name != "algorithmic" {
            continue;
        }
        let context = analysis.model().invocation_context_at(block.begin.start);
        if !context.has_package("algpseudocode")
            || context.possibly_has_package("algorithmic")
            || context.possibly_has_package("algpascal")
            || context.possibly_has_package("algc")
        {
            continue;
        }
        let start =
            crate::layout::signature_argument_ranges(source, block.body.clone(), "o".bytes())
                .last()
                .map_or(block.body.start, |arg| arg.end);
        let body = &source[start..block.body.end];
        let protected = protected_body_ranges(body, config).unwrap_or_default();
        let mut offset = 0;
        for line in body.split_inclusive('\n') {
            let end = offset + line.len();
            let first = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
            let line_content = &body[first..end];
            let Some((statement, cursor)) = syntax::command_at(line_content, 0) else {
                offset = end;
                continue;
            };
            if !matches!(statement, "State" | "Statex") || syntax::is_protected(first, &protected) {
                offset = end;
                continue;
            }
            let comment = trailing_comment(line_content, cursor, first, &protected);
            if let Some(comment) = comment {
                let comment_start = first + comment;
                let code = body[first..comment_start].trim_end_matches([' ', '\t']);
                let gap_start = first + code.len();
                if !code.is_empty() {
                    let indent = &code[..code.len() - code.trim_start_matches([' ', '\t']).len()];
                    let width = crate::wrap::display_width(code, 0, config.config.indent.width);
                    groups.push((
                        start + first,
                        start + end,
                        indent,
                        start + gap_start..start + comment_start,
                        width,
                    ));
                }
            }
            offset = end;
        }
    }
    if groups.is_empty() {
        return Ok(Cow::Borrowed(source));
    }
    let aligned = crate::wrap::align_comment_groups(config, source, &groups)?;
    Ok(Cow::Owned(aligned))
}

fn trailing_comment(
    line_content: &str,
    mut cursor: usize,
    first: usize,
    protected: &[Range<usize>],
) -> Option<usize> {
    let mut brace_depth = 0usize;
    let mut comment = None;
    while cursor < line_content.len() {
        if syntax::is_protected(first + cursor, protected) {
            cursor = protected
                .iter()
                .find(|range| range.start <= first + cursor && first + cursor < range.end)
                .map_or(cursor + 1, |range| range.end - first);
            continue;
        }
        match line_content.as_bytes()[cursor] {
            b'{' => brace_depth += 1,
            b'}' => {
                let Some(depth) = brace_depth.checked_sub(1) else {
                    break;
                };
                brace_depth = depth;
            }
            b'\\' if brace_depth == 0 => {
                let Some((name, after)) = syntax::command_at(line_content, cursor) else {
                    break;
                };
                if name == "Comment" {
                    let arg_start = crate::trivia::skip(line_content, after);
                    let Some(arg_end) = syntax::balanced_end(line_content, arg_start, b'{', b'}')
                    else {
                        break;
                    };
                    if line_content[arg_start..arg_end].starts_with('{')
                        && line_content[arg_end..].trim().is_empty()
                    {
                        comment = Some(cursor);
                    }
                    break;
                }
                cursor = after;
                continue;
            }
            _ => (),
        }
        cursor += line_content[cursor..]
            .chars()
            .next()
            .expect("valid position")
            .len_utf8();
    }
    comment
}

pub fn needs_indentation(source: &str) -> bool {
    source.contains("algorithmic")
        || (source.contains(r"\alg") && (source.contains("algorithm") || source.contains("algtab")))
}

pub fn indent_lines(
    source: &str,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    analysis: &SourceAnalysis<'_>,
    structural_blocks: &[syntax::SharedBlock],
) -> BTreeMap<usize, usize> {
    let mut result = BTreeMap::new();
    if source.contains(r"\alg") {
        for block in structural_blocks.iter().filter(|block| {
            block.kind == syntax::BlockKind::Environment
                && matches!(block.name.as_ref(), "algorithm" | "algtab" | "algtab*")
        }) {
            let context = analysis.model().invocation_context_at(block.begin.start);
            if context.has_package("alg")
                && !context.possibly_has_package("algorithm2e")
                && !context.possibly_has_package("algorithm")
                && !analysis
                    .declared_environments()
                    .contains(block.name.as_ref())
                && !config
                    .config
                    .syntax
                    .environment_arguments
                    .contains_key(block.name.as_ref())
                && config
                    .config
                    .indent
                    .rules
                    .get(block.name.as_ref())
                    .or_else(|| config.config.indent.categories.get("environment"))
                    .is_none_or(|rule| rule.additional)
                && !syntax::overlaps(&block.body, protected)
                && let Some(lines) = alg_lines(source, block.body.clone(), config, analysis)
            {
                result.extend(lines);
            }
        }
    }
    if config
        .config
        .syntax
        .environment_arguments
        .contains_key("algorithmic")
        || analysis.declared_environments().contains("algorithmic")
    {
        return result;
    }
    let blocks = syntax::verbatim_blocks_with_ranges(source, protected);
    for block in &blocks {
        if block.name != "algorithmic" {
            continue;
        }
        let context = analysis.model().invocation_context_at(block.begin.start);
        let classic = context.has_package("algorithmic");
        if context.possibly_has_package("algorithmic") != classic
            || context.possibly_has_package("algpascal")
            || context.possibly_has_package("algc")
        {
            continue;
        }
        let start =
            crate::layout::signature_argument_ranges(source, block.body.clone(), "o".bytes())
                .last()
                .map_or(block.body.start, |arg| arg.end);
        let body = &source[start..block.body.end];
        if let Some(lines) = body_lines(
            body,
            config,
            context.has_package("algpseudocode"),
            classic,
            context.has_package("algpseudocodex"),
            None,
            analysis,
        ) {
            result.extend(lines.into_iter().map(|(at, depth)| (start + at, depth)));
            result.insert(block.begin.start, 0);
            result.insert(block.end.start, 0);
        }
    }
    result.extend(stored_indent_lines(
        source,
        config,
        &blocks,
        structural_blocks,
        analysis,
    ));
    result
}

#[derive(Clone, Copy)]
enum AlgFrame {
    If,
    Switch,
    Repeat,
    Block,
}

// alg.sty:137-191. The enclosing environment already supplies the base indent.
fn alg_lines(
    source: &str,
    body: Range<usize>,
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> Option<Vec<(usize, usize)>> {
    let start = crate::layout::signature_argument_ranges(source, body.clone(), "o".bytes())
        .last()
        .map_or(body.start, |arg| arg.end);
    let text = &source[start..body.end];
    let math = crate::code_layout::merged(crate::code_layout::math_ranges(text, &[]));
    let mut ranges = math.iter().peekable();
    let mut stack = Vec::new();
    let mut lines = Vec::new();
    let mut offset = 0;
    let mut braces = 0usize;
    for line in text.split_inclusive('\n') {
        let first = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
        let end = offset + line.len();
        let editable = offset != 0 && braces == 0 && !line.trim().is_empty();
        let mut depth = stack.len();
        let mut pos = first;
        while pos < end {
            while ranges.next_if(|range| range.end <= pos).is_some() {}
            if let Some(range) = ranges.peek().filter(|range| range.start <= pos) {
                pos = end.min(range.end);
                continue;
            }
            match text.as_bytes()[pos] {
                b'%' => break,
                b'{' => braces += 1,
                b'}' => braces = braces.checked_sub(1)?,
                b'\\' => {
                    let (name, next) = syntax::command_at(text, pos)?;
                    if braces == 0
                        && (interrupts_algorithm(name)
                            || name.starts_with("if")
                            || matches!(
                                name,
                                "def" | "let" | "catcode" | "csname" | "input" | "include"
                            ))
                    {
                        return None;
                    }
                    if braces == 0 && name.starts_with("alg") {
                        if analysis.declared_commands().contains(name)
                            || config.config.syntax.commands.contains_key(name)
                        {
                            return None;
                        }
                        match name {
                            "algif" => stack.push(AlgFrame::If),
                            "algswitch" => stack.push(AlgFrame::Switch),
                            "algrepeat" => stack.push(AlgFrame::Repeat),
                            "algbegin" | "algwhile" | "algforto" | "algforeach" => {
                                stack.push(AlgFrame::Block);
                            }
                            "algend" | "alguntil" => {
                                if matches!(stack.pop()?, AlgFrame::Repeat) != (name == "alguntil")
                                {
                                    return None;
                                }
                                if pos == first {
                                    depth -= 1;
                                }
                            }
                            "algelse" | "algelsif" | "algelseif" | "algcase" | "algdefault" => {
                                let frame = stack.last_mut()?;
                                match (name, *frame) {
                                    ("algelse", AlgFrame::If)
                                    | ("algdefault", AlgFrame::Switch) => *frame = AlgFrame::Block,
                                    ("algelsif" | "algelseif", AlgFrame::If)
                                    | ("algcase", AlgFrame::Switch) => {}
                                    _ => return None,
                                }
                                if pos == first {
                                    depth -= 1;
                                }
                            }
                            _ => {}
                        }
                    }
                    pos = next;
                    continue;
                }
                _ => {}
            }
            pos = text.ceil_char_boundary(pos + 1);
        }
        // A formula opening the statement belongs to this branch. Leave
        // continuation lines inside an existing formula to the math layout.
        if editable && depth > 0 && !syntax::is_protected(first.saturating_sub(1), &math) {
            lines.push((start + first, depth));
        }
        offset = end;
    }
    (stack.is_empty() && braces == 0).then_some(lines)
}

// Stored stacks are a separate, transactional path: ordinary algorithm bodies
// and statement breaking retain the existing single-environment validation.
struct StoredSegment<'a> {
    block: &'a syntax::SharedBlock,
    restore: Option<&'a str>,
    store: Option<&'a str>,
    statements: Vec<(usize, &'a str, Statement)>,
}

fn stored_indent_lines(
    source: &str,
    config: &CompiledConfig,
    blocks: &[syntax::SharedBlock],
    structural_blocks: &[syntax::SharedBlock],
    analysis: &SourceAnalysis<'_>,
) -> BTreeMap<usize, usize> {
    let mut result = BTreeMap::new();
    if !source.contains(r"\algstore")
        || !source.contains(r"\algrestore")
        || stored_context_uncertain(source, config, analysis)
    {
        return result;
    }
    let segments: Vec<_> = blocks
        .iter()
        .filter(|block| block.name == "algorithmic")
        .filter_map(|block| stored_segment(source, block, structural_blocks, config, analysis))
        .collect();
    for first in segments
        .iter()
        .filter(|segment| segment.restore.is_none() && segment.store.is_some())
    {
        let mut chain = Vec::new();
        let mut segment = first;
        let mut stack = Vec::new();
        let valid = loop {
            let Some(lines) = stored_segment_lines(segment, &mut stack) else {
                break false;
            };
            chain.extend(lines);
            chain.push((segment.block.begin.start, 0));
            chain.push((segment.block.end.start, 0));
            let Some(name) = segment.store else {
                break stack.is_empty();
            };
            let (stores, restores) = stored_name_counts(source, name);
            if stores != 1 || restores != 1 {
                break false;
            }
            let mut next = segments.iter().filter(|candidate| {
                candidate.restore == Some(name)
                    && candidate.block.begin.start > segment.block.end.end
            });
            let Some(candidate) = next.next().filter(|_| next.next().is_none()) else {
                break false;
            };
            if crate::trivia::skip_until(source, segment.block.end.end, candidate.block.begin.start)
                != candidate.block.begin.start
            {
                break false;
            }
            segment = candidate;
        };
        if valid {
            result.extend(chain);
        }
    }
    result
}

fn stored_context_uncertain(
    source: &str,
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> bool {
    // Macro expansion, external files, custom algorithm languages and uncertain
    // execution cannot establish a unique same-file save/restore history.
    if analysis.has_translation_risk() || source.contains("tift:") {
        return true;
    }
    let mut pos = 0;
    while pos < source.len() {
        match source.as_bytes()[pos] {
            b'%' => pos = syntax::line_end(source, pos),
            b'\\' => {
                let Some((name, end)) = syntax::command_at(source, pos) else {
                    return true;
                };
                if matches!(name, "algstore*" | "algrestore*")
                    || matches!(name, "algstore" | "algrestore")
                        && stored_name(source, end).is_none()
                    || name.starts_with("algdef")
                    || name.starts_with("algnew")
                    || name.starts_with("algrenew")
                    || name.starts_with("algset")
                    || name == "alglanguage"
                    || matches!(
                        name,
                        "input"
                            | "include"
                            | "subfile"
                            | "import"
                            | "csname"
                            | "catcode"
                            | "scantokens"
                            | "read"
                            | "readline"
                            | "endinput"
                    )
                    || name.starts_with("if")
                    || config
                        .config
                        .syntax
                        .conditions
                        .iter()
                        .any(|condition| condition == name)
                {
                    return true;
                }
                pos = end;
            }
            _ => {
                pos += source[pos..]
                    .chars()
                    .next()
                    .expect("valid position")
                    .len_utf8();
            }
        }
    }
    !analysis.model().conditionals().is_empty()
        || !config.config.syntax.command_import_events.is_empty()
}

fn stored_segment<'a>(
    source: &'a str,
    block: &'a syntax::SharedBlock,
    structural_blocks: &[syntax::SharedBlock],
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> Option<StoredSegment<'a>> {
    let context = analysis.model().invocation_context_at(block.begin.start);
    if !context.has_package("algpseudocode")
        || ["algorithmic", "algpascal", "algc"]
            .iter()
            .any(|package| context.possibly_has_package(package))
        || structural_blocks.iter().any(|owner| {
            owner.begin.start < block.begin.start
                && block.end.end <= owner.end.end
                && !(owner.kind == syntax::BlockKind::Environment
                    && matches!(owner.name.as_str(), "document" | "algorithm" | "algorithm*"))
        })
    {
        return None;
    }
    let start = crate::layout::signature_argument_ranges(source, block.body.clone(), "o".bytes())
        .last()
        .map_or(block.body.start, |argument| argument.end);
    let mut segment = StoredSegment {
        block,
        restore: None,
        store: None,
        statements: Vec::new(),
    };
    let mut offset = start;
    for line in source[start..block.body.end].split_inclusive('\n') {
        let first = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
        offset += line.len();
        let text = source[first..offset].trim_end();
        if text.is_empty() || text.starts_with('%') {
            continue;
        }
        if segment.store.is_some() || first == start {
            return None;
        }
        let (name, end) = syntax::command_at(source, first)?;
        if analysis.declared_commands().contains(name)
            || config.config.syntax.commands.contains_key(name)
            || config
                .config
                .protect
                .commands
                .iter()
                .any(|command| command == name)
        {
            return None;
        }
        let role = match name {
            "algstore" | "algrestore" => {
                let (saved, finish) = stored_name(source, end)?;
                let rest = source.get(finish..offset)?.trim();
                if !(rest.is_empty() || rest.starts_with('%')) {
                    return None;
                }
                if name == "algstore" {
                    segment.store = Some(saved);
                } else {
                    if segment.restore.is_some() || !segment.statements.is_empty() {
                        return None;
                    }
                    segment.restore = Some(saved);
                }
                Statement::Simple
            }
            _ => {
                let role = statement(name);
                if matches!(role, Statement::Unknown)
                    || !stored_statement_tail(source.get(end..offset)?, name, config, analysis)?
                {
                    return None;
                }
                role
            }
        };
        segment.statements.push((first, name, role));
    }
    (segment.store.is_some() || segment.restore.is_some()).then_some(segment)
}

fn stored_statement_tail(
    tail: &str,
    name: &str,
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> Option<bool> {
    if matches!(
        name,
        "Function"
            | "Procedure"
            | "Inputs"
            | "Outputs"
            | "Body"
            | "EndFunction"
            | "EndProcedure"
            | "EndInputs"
            | "EndOutputs"
            | "EndBody"
    ) {
        return Some(false);
    }
    if matches!(
        name,
        "Else" | "EndIf" | "EndFor" | "EndWhile" | "EndLoop" | "Repeat" | "Loop"
    ) {
        return Some(crate::trivia::skip(tail, 0) == tail.len());
    }
    let protected = protected_body_ranges(tail, config)?;
    let math = crate::code_layout::math_ranges(tail, &[]);
    let condition = matches!(name, "If" | "ElsIf" | "For" | "ForAll" | "While" | "Until");
    let argument = condition
        .then(|| syntax::balanced_end(tail, crate::trivia::skip(tail, 0), b'{', b'}'))
        .flatten();
    if condition && argument.is_none() {
        return Some(false);
    }
    let mut braces = 0usize;
    let mut pos = 0;
    while pos < tail.len() {
        if argument.is_some_and(|end| pos >= end)
            && !tail.as_bytes()[pos].is_ascii_whitespace()
            && tail.as_bytes()[pos] != b'%'
        {
            return Some(false);
        }
        if let Some(range) = protected
            .get(protected.partition_point(|range| range.end <= pos))
            .filter(|range| range.start <= pos)
        {
            // Only mathematical atoms are transparent; literal readers and
            // macro definitions can hide additional algorithm control tokens.
            if !math
                .iter()
                .any(|atom| atom.start <= range.start && range.end <= atom.end)
                || !stored_math_safe(&tail[range.clone()], config, analysis)
            {
                return Some(false);
            }
            pos = range.end;
            continue;
        }
        match tail.as_bytes()[pos] {
            b'%' => break,
            b'{' => {
                braces += 1;
                if braces > 1 || argument.is_none_or(|end| pos >= end) {
                    return Some(false);
                }
            }
            b'}' => braces = braces.checked_sub(1)?,
            // Unknown macros may open/close algorithm blocks or change language.
            b'\\' => return Some(false),
            _ => (),
        }
        pos += tail[pos..].chars().next()?.len_utf8();
    }
    Some(braces == 0)
}

fn stored_math_safe(math: &str, config: &CompiledConfig, analysis: &SourceAnalysis<'_>) -> bool {
    let mut pos = 0;
    while pos < math.len() {
        match math.as_bytes()[pos] {
            b'%' => return false,
            b'\\' => {
                let Some((name, end)) = syntax::command_at(math, pos) else {
                    return false;
                };
                if !matches!(
                    name,
                    "gets"
                        | "leftarrow"
                        | "to"
                        | "rightarrow"
                        | "dots"
                        | "ldots"
                        | "cdots"
                        | "times"
                        | "cdot"
                        | "le"
                        | "leq"
                        | "ge"
                        | "geq"
                        | "neq"
                        | "in"
                        | "notin"
                        | "emptyset"
                        | "infty"
                        | "sum"
                        | "prod"
                        | "alpha"
                        | "beta"
                        | "gamma"
                        | "delta"
                        | "epsilon"
                        | "theta"
                        | "lambda"
                        | "mu"
                        | "pi"
                        | "rho"
                        | "sigma"
                        | "tau"
                        | "phi"
                        | "psi"
                        | "omega"
                        | ","
                        | ";"
                        | ":"
                        | "!"
                        | " "
                        | "{"
                        | "}"
                        | "_"
                        | "%"
                ) || analysis.declared_commands().contains(name)
                    || config.config.syntax.commands.contains_key(name)
                    || config
                        .config
                        .protect
                        .commands
                        .iter()
                        .any(|command| command == name)
                {
                    return false;
                }
                pos = end;
            }
            _ => {
                pos += math[pos..]
                    .chars()
                    .next()
                    .expect("valid position")
                    .len_utf8();
            }
        }
    }
    true
}

fn stored_name(source: &str, end: usize) -> Option<(&str, usize)> {
    let start = crate::trivia::skip(source, end);
    let finish = syntax::balanced_end(source, start, b'{', b'}')?;
    let name = &source[start + 1..finish - 1];
    (!name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':')))
    .then_some((name, finish))
}

fn stored_name_counts(source: &str, wanted: &str) -> (usize, usize) {
    let mut counts = (0, 0);
    let mut pos = 0;
    while pos < source.len() {
        match source.as_bytes()[pos] {
            b'%' => pos = syntax::line_end(source, pos),
            b'\\' => {
                let Some((name, end)) = syntax::command_at(source, pos) else {
                    break;
                };
                // Stars deliberately count as ambiguous additional occurrences.
                let base = name.trim_end_matches('*');
                if matches!(base, "algstore" | "algrestore")
                    && stored_name(source, end).is_some_and(|(name, _)| name == wanted)
                {
                    if base == "algstore" {
                        counts.0 += 1;
                    } else {
                        counts.1 += 1;
                    }
                }
                pos = end;
            }
            _ => {
                pos += source[pos..]
                    .chars()
                    .next()
                    .expect("valid position")
                    .len_utf8();
            }
        }
    }
    counts
}

fn stored_segment_lines(
    segment: &StoredSegment<'_>,
    stack: &mut Vec<&'static str>,
) -> Option<Vec<(usize, usize)>> {
    let mut lines = Vec::new();
    for (index, &(first, name, ref role)) in segment.statements.iter().enumerate() {
        let mut depth = stack.len() + 1;
        match role {
            Statement::Open(close) => stack.push(close),
            Statement::Branch if stack.last() == Some(&"EndIf") => depth -= 1,
            Statement::Close => {
                if stack.pop() != Some(name) {
                    return None;
                }
                depth -= 1;
            }
            Statement::Branch | Statement::Unknown => return None,
            Statement::Simple => (),
        }
        if index == 0 && segment.restore.is_some() {
            depth = 1;
        }
        lines.push((first, depth));
    }
    Some(lines)
}

pub fn statement_breaks(
    source: &str,
    block: &syntax::SharedBlock,
    config: &CompiledConfig,
    analysis: &SourceAnalysis<'_>,
) -> Vec<Range<usize>> {
    let context = analysis.model().invocation_context_at(block.begin.start);
    let classic = context.has_package("algorithmic");
    if (!classic && !context.has_package("algpseudocode"))
        || context.possibly_has_package("algpascal")
        || context.possibly_has_package("algc")
        || config
            .config
            .syntax
            .environment_arguments
            .contains_key("algorithmic")
        || analysis.declared_environments().contains("algorithmic")
    {
        return Vec::new();
    }
    let start = crate::layout::signature_argument_ranges(source, block.body.clone(), "o".bytes())
        .last()
        .map_or(block.body.start, |arg| arg.end);
    let body = &source[start..block.body.end];
    let mut cuts = Vec::new();
    if body_lines(
        body,
        config,
        false,
        classic,
        context.has_package("algpseudocodex"),
        Some(&mut cuts),
        analysis,
    )
    .is_none()
    {
        return Vec::new();
    }
    cuts.push(body.len());
    cuts.into_iter()
        .filter_map(|end| {
            let prefix = body[..end].trim_end_matches([' ', '\t']);
            (!prefix.ends_with('\n')).then_some(start + prefix.len()..start + end)
        })
        .collect()
}

#[expect(
    clippy::too_many_lines,
    reason = "Algorithm statements update a shared block stack and line cuts."
)]
fn body_lines(
    body: &str,
    config: &CompiledConfig,
    mut recognized: bool,
    classic: bool,
    algpseudocodex: bool,
    mut cuts: Option<&mut Vec<usize>>,
    analysis: &SourceAnalysis<'_>,
) -> Option<Vec<(usize, usize)>> {
    let protected = protected_body_ranges(body, config)?;
    let mut ranges = protected.iter().peekable();
    let mut lines = Vec::new();
    let mut stack = Vec::new();
    let mut braces = 0usize;
    let mut offset = 0;
    let mut option_end = 0;
    for line in body.split_inclusive('\n') {
        let end = offset + line.len();
        let first = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
        let mut depth = stack.len() + 1;
        let editable = offset != 0
            && braces == 0
            && !line.trim().is_empty()
            && !syntax::is_protected(first, &protected);
        let mut pos = first;
        while pos < end {
            if pos < option_end {
                pos = end.min(option_end);
                continue;
            }
            while ranges.next_if(|r| r.end <= pos).is_some() {}
            if let Some(r) = ranges.peek().filter(|r| r.start <= pos) {
                pos = r.end.min(end);
                continue;
            }
            match body.as_bytes()[pos] {
                b'%' => break,
                b'{' => braces += 1,
                b'}' => braces = braces.checked_sub(1)?,
                b'\\' => {
                    let (name, next) = syntax::command_at(body, pos)?;
                    if let Some(finish) = syntax::primitive_data_end(body, name, next) {
                        pos = finish;
                        continue;
                    }
                    if braces == 0 {
                        if interrupts_algorithm(name) {
                            return None;
                        }
                        let canon = if classic { classic_command(name) } else { name };
                        let role = match canon {
                            "BeginBox" if algpseudocodex => Statement::Open("EndBox"),
                            "EndBox" if algpseudocodex => Statement::Close,
                            _ => statement(canon),
                        };
                        if !matches!(role, Statement::Unknown) {
                            if analysis.declared_commands().contains(name)
                                || config.config.syntax.commands.contains_key(name)
                            {
                                return None;
                            }
                            recognized |= classic || cuts.is_some();
                            if let Some(cuts) = cuts.as_deref_mut() {
                                cuts.push(pos);
                            }
                            if classic || name == "BeginBox" {
                                let after = crate::trivia::skip(body, next);
                                if body.as_bytes().get(after) == Some(&b'[') {
                                    option_end = syntax::balanced_end(body, after, b'[', b']')?;
                                }
                            }
                        }
                        if let Statement::Open(close) = role {
                            stack.push(close);
                            recognized = true;
                        } else if matches!(role, Statement::Branch) {
                            if stack.last() != Some(&"EndIf") {
                                return None;
                            }
                            if pos == first {
                                depth -= 1;
                            }
                        } else if matches!(role, Statement::Close) {
                            if stack.pop() != Some(canon) {
                                return None;
                            }
                            if pos == first {
                                depth -= 1;
                            }
                        } else if classic
                            && canon.is_empty()
                            && name.bytes().all(|b| b.is_ascii_uppercase())
                            && !matches!(name, "COMMENT" | "GLOBALS")
                        {
                            return None;
                        }
                    }
                    pos = next;
                    continue;
                }
                _ => {}
            }
            pos += body[pos..].chars().next()?.len_utf8();
        }
        if editable {
            lines.push((first, depth));
        }
        offset = end;
    }
    (recognized && stack.is_empty() && braces == 0).then_some(lines)
}

fn classic_command(name: &str) -> &'static str {
    match name {
        "IF" => "If",
        "ELSIF" => "ElsIf",
        "ELSE" => "Else",
        "ENDIF" => "EndIf",
        "FOR" => "For",
        "FORALL" => "ForAll",
        "ENDFOR" => "EndFor",
        "WHILE" => "While",
        "ENDWHILE" => "EndWhile",
        "LOOP" => "Loop",
        "ENDLOOP" => "EndLoop",
        "REPEAT" => "Repeat",
        "UNTIL" => "Until",
        "STATE" | "PRINT" | "RETURN" => "State",
        "REQUIRE" => "Require",
        "ENSURE" => "Ensure",
        "INPUTS" => "Inputs",
        "ENDINPUTS" => "EndInputs",
        "OUTPUTS" => "Outputs",
        "ENDOUTPUTS" => "EndOutputs",
        "BODY" => "Body",
        "ENDBODY" => "EndBody",
        _ => "",
    }
}

enum Statement {
    Open(&'static str),
    Branch,
    Close,
    Simple,
    Unknown,
}

fn statement(name: &str) -> Statement {
    match name {
        "If" => Statement::Open("EndIf"),
        "For" | "ForAll" => Statement::Open("EndFor"),
        "While" => Statement::Open("EndWhile"),
        "Loop" => Statement::Open("EndLoop"),
        "Repeat" => Statement::Open("Until"),
        "Function" => Statement::Open("EndFunction"),
        "Procedure" => Statement::Open("EndProcedure"),
        "Inputs" => Statement::Open("EndInputs"),
        "Outputs" => Statement::Open("EndOutputs"),
        "Body" => Statement::Open("EndBody"),
        "Else" | "ElsIf" => Statement::Branch,
        "EndIf" | "EndFor" | "EndWhile" | "EndLoop" | "Until" | "EndFunction" | "EndProcedure"
        | "EndInputs" | "EndOutputs" | "EndBody" => Statement::Close,
        "State" | "Statex" | "Require" | "Ensure" => Statement::Simple,
        _ => Statement::Unknown,
    }
}

fn protected_body_ranges(body: &str, config: &CompiledConfig) -> Option<Vec<Range<usize>>> {
    let mut protected =
        syntax::protected_ranges_with_syntax(body, &config.config, &config.syntax).ok()?;
    protected.extend(crate::code_layout::math_ranges(body, &protected));
    Some(crate::code_layout::merged(protected))
}

fn interrupts_algorithm(name: &str) -> bool {
    matches!(
        name,
        "begin" | "end" | "algstore" | "algrestore" | "alglanguage"
    )
}
