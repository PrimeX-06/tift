//! Conservative layouts for literal bracket trees.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::edit_plan::RuleEdits;
use crate::{CompiledConfig, FormatError, syntax};

/// Controls when bracket trees are expanded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TreeMode {
    /// Expand literal branches and over-width single-child chains.
    #[default]
    Branches,
    /// Expand every supported bracket tree regardless of its current width.
    Expand,
}

/// Selects bracket-tree layout and independently enables directory-tree formatting.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct TreeConfig {
    /// Expansion policy shared by enabled forest and qtree bracket trees.
    pub mode: TreeMode,
    /// Apply the bracket-tree policy to literal roots in `forest` environments.
    pub forest: bool,
    /// Apply the bracket-tree policy to literal `\Tree` command arguments.
    pub qtree: bool,
    /// Format `\dirtree` entries independently of the bracket-tree expansion mode.
    pub dirtree: bool,
}

impl Default for TreeConfig {
    fn default() -> Self {
        Self {
            mode: TreeMode::Branches,
            forest: true,
            qtree: true,
            dirtree: true,
        }
    }
}

pub(crate) fn tree_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut crate::parse_context::ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let settings = &config.config.trees;
    let forest = settings.forest && source.contains("forest");
    let qtree = settings.qtree && source.contains("\\Tree");
    let directory = settings.dirtree && source.contains(r"\dirtree");
    if !(forest || qtree || directory) {
        return Ok(RuleEdits::default());
    }
    let parsed = parsing.snapshot(source, true, false)?;
    let tokens = parsed.tokens.as_deref().expect("tree tokens");
    let analysis = parsed.analysis(&config.config);
    let mut roots = Vec::new();
    let mut plan = RuleEdits::default();
    if forest
        && !analysis.declared_environments().contains("forest")
        && !config
            .config
            .syntax
            .environment_arguments
            .contains_key("forest")
    {
        for env in parsed.environment_ranges(&config.config)? {
            if env.name != "forest" || syntax::is_protected(env.begin.start, &parsed.protected) {
                continue;
            }
            let header = crate::layout::environment_header_end(
                source,
                env.body.clone(),
                "forest",
                &config.config,
                &analysis,
            );
            let line = source[..env.begin.start].rfind('\n').map_or(0, |at| at + 1);
            plan.reads.push(line..env.body.end);
            // Forest options preceding the root stay opaque.
            if let Some(root) = forest_root(tokens, header..env.body.end)
                && !syntax::overlaps(&root, &parsed.protected)
            {
                let context = analysis.model().invocation_context_at(env.begin.start);
                let options_certain = context.has_package("forest")
                    && !analysis.model().conditionals().iter().any(|region| {
                        region.span.start < env.end.end && env.begin.start < region.span.end
                    });
                roots.push((root, false, options_certain));
            }
        }
    }
    if qtree
        && !analysis.declared_commands().contains("Tree")
        && !config.config.syntax.commands.contains_key("Tree")
    {
        roots.extend(
            tokens
                .iter()
                .filter_map(|token| {
                    qtree_root(source, token, &analysis, &parsed.protected, &mut plan.reads)
                })
                .map(|root| (root, true, false)),
        );
    }
    roots.sort_by_key(|(range, _, _)| range.start);
    if directory
        && !config.config.syntax.commands.contains_key("dirtree")
        && !analysis.declared_commands().contains("dirtree")
    {
        collect_directory_edits(source, tokens, &parsed.protected, config, &mut plan);
    }
    let mut last_end = 0;
    for (root, qtree, options_certain) in roots {
        if root.start < last_end {
            continue;
        }
        last_end = root.end;
        let line = source[..root.start].rfind('\n').map_or(0, |at| at + 1);
        let prefix = &source[line..root.start];
        let indent = &prefix[..prefix.len() - prefix.trim_start_matches([' ', '\t']).len()];
        if let Some(text) = render(source, root.clone(), qtree, options_certain, indent, config) {
            plan.edits.replace(root, text);
        }
    }
    Ok(plan)
}

fn qtree_root(
    source: &str,
    token: &syntax::LayoutToken,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    protected: &[Range<usize>],
    reads: &mut Vec<Range<usize>>,
) -> Option<Range<usize>> {
    if token.kind != syntax::TokenKind::Command || syntax::is_protected(token.span.start, protected)
    {
        return None;
    }
    let ("Tree", end) = analysis
        .model()
        .control_at(token.span.start)
        .or_else(|| syntax::command_at(source, token.span.start))?
    else {
        return None;
    };
    let start = crate::trivia::skip(source, end);
    let end = syntax::balanced_end(source, start, b'[', b']')?;
    let line = source[..token.span.start]
        .rfind('\n')
        .map_or(0, |at| at + 1);
    reads.push(line..end);
    let literal =
        crate::packages::tikz_diagrams::literal_data_range(source, token.span.end, "Tree", false)?;
    (literal.end >= end
        && !protected
            .iter()
            .any(|range| range.start < end && start < range.end && *range != literal))
    .then_some(start..end)
}

fn collect_directory_edits(
    source: &str,
    tokens: &[syntax::LayoutToken],
    protected: &[Range<usize>],
    config: &CompiledConfig,
    plan: &mut RuleEdits,
) {
    for token in tokens {
        if token.kind == syntax::TokenKind::Command && &source[token.span.clone()] == r"\dirtree" {
            let line = source[..token.span.start]
                .rfind('\n')
                .map_or(0, |at| at + 1);
            let open = crate::trivia::skip(source, token.span.end);
            let Some(end) = syntax::balanced_end(source, open, b'{', b'}') else {
                continue;
            };
            let tail = source[end..].find('\n').map_or(source.len(), |at| end + at);
            plan.reads.push(line..tail);
            if let Some((span, text)) =
                directory_tree(source, token.span.start, open..end, protected, config)
            {
                plan.edits.replace(span, text);
            }
        }
    }
}

fn directory_tree(
    source: &str,
    command: usize,
    argument: Range<usize>,
    protected: &[Range<usize>],
    config: &CompiledConfig,
) -> Option<(Range<usize>, String)> {
    let base = source[..command].rsplit('\n').next()?;
    if !base.trim_matches([' ', '\t']).is_empty() {
        return None;
    }
    let open = argument.start;
    let end = argument.end;
    let tail = source[end..].split('\n').next()?.trim();
    if (!tail.is_empty() && !tail.starts_with('%')) || syntax::overlaps(&(command..end), protected)
    {
        return None;
    }
    let body = open + 1..end - 1;
    let (header, nodes) = source[body.clone()].split_once('\n')?;
    if !header.trim().is_empty() && !header.trim_start().starts_with('%') {
        return None;
    }
    let unit = config.config.indent.unit("environment", "dirtree");
    let mut edits = crate::edit_plan::EditPlan::new();
    let mut previous = 0usize;
    let mut offset = header.len() + 1;
    for line in nodes.split_inclusive('\n') {
        let text = line.trim_start_matches([' ', '\t']);
        if text.trim().is_empty() || text.starts_with('%') {
            offset += line.len();
            continue;
        }
        let mut code = text;
        if let Some((comment, _)) = text
            .match_indices('%')
            .find(|(at, _)| !syntax::is_escaped(text, *at))
        {
            code = &text[..comment];
            if !code.ends_with([' ', '\t']) {
                return None;
            }
        }
        let record = code
            .trim_end_matches(['\r', '\n', ' ', '\t'])
            .strip_prefix('.')?;
        let (digits, name) = record.split_once([' ', '\t'])?;
        if !digits.bytes().all(|b| b.is_ascii_digit()) || !literal_directory_name(name) {
            return None;
        }
        let depth = digits.parse::<usize>().ok()?;
        if depth == 0 || depth > previous + 1 {
            return None;
        }
        previous = depth;
        let levels = config.config.indent.maximum.map_or(depth, |max| {
            let width = |s| crate::wrap::display_width(s, 0, config.config.indent.width.max(1));
            depth.min(max.saturating_sub(width(base)) / width(&unit).max(1))
        });
        let leading = line.len() - text.len();
        let mut indentation = base.to_owned();
        indentation.push_str(&unit.repeat(levels));
        if indentation != line[..leading] {
            edits.replace(offset..offset + leading, indentation);
        }
        offset += line.len();
    }
    let output = edits.apply_ordered(&source[body.clone()]).ok()?;
    (previous > 0 && output != source[body.clone()]).then_some((body, output))
}

fn literal_directory_name(name: &str) -> bool {
    let Some(label) = name.strip_suffix('.') else {
        return false;
    };
    let mut pos = 0;
    while pos < label.len() {
        match label.as_bytes()[pos] {
            b'{' => {
                let Some(end) = syntax::balanced_end(label, pos, b'{', b'}') else {
                    return false;
                };
                pos = end;
            }
            b'\\' => {
                let Some((_, end)) = syntax::command_at(label, pos) else {
                    return false;
                };
                pos = end;
            }
            b'%' | b'}' => return false,
            b'.' if label
                .as_bytes()
                .get(pos + 1)
                .is_some_and(u8::is_ascii_whitespace) =>
            {
                return false;
            }
            _ => pos = label.ceil_char_boundary(pos + 1),
        }
    }
    true
}

fn forest_root(tokens: &[syntax::LayoutToken], body: Range<usize>) -> Option<Range<usize>> {
    use syntax::TokenKind;

    let first = tokens.partition_point(|token| token.span.start < body.start);
    let mut start = None;
    let mut braces = 0usize;
    let mut nodes = 0usize;
    for token in tokens[first..]
        .iter()
        .take_while(|t| t.span.start < body.end)
    {
        match token.kind {
            TokenKind::OpenBrace => braces += 1,
            TokenKind::CloseBrace => braces = braces.checked_sub(1)?,
            TokenKind::OpenBracket if braces == 0 => {
                start.get_or_insert(token.span.start);
                nodes += 1;
            }
            TokenKind::CloseBracket if braces == 0 => {
                nodes = nodes.checked_sub(1)?;
                if nodes == 0 {
                    return Some(start?..token.span.end);
                }
            }
            _ => (),
        }
    }
    None
}

pub(crate) enum ForestGroup<'s> {
    Node,
    KeyValue(&'s str),
    LiteralBracket,
}

/// Braces shield node content and PGF values from Forest's bracket parser.
/// Paired brackets inside a brace may still be ordinary TeX command options.
pub(crate) fn forest_groups<'s>(
    source: &'s str,
    body: Range<usize>,
    tokens: &[syntax::LayoutToken],
    groups: &mut std::collections::HashMap<usize, ForestGroup<'s>>,
) {
    use syntax::TokenKind;

    let Some(root) = forest_root(tokens, body.clone()) else {
        return;
    };
    let first = tokens.partition_point(|token| token.span.start < body.start);
    let mut braces: Vec<(Option<&str>, usize)> = Vec::new();
    let mut inner_brackets = Vec::new();
    let mut key = None;
    for token in tokens[first..]
        .iter()
        .take_while(|t| t.span.start < root.end)
    {
        match token.kind {
            TokenKind::OpenBracket if braces.is_empty() && token.span.start >= root.start => {
                groups.insert(token.span.start, ForestGroup::Node);
                key = None;
            }
            TokenKind::OpenBracket if !braces.is_empty() => {
                inner_brackets.push(token.span.start);
                key = None;
            }
            TokenKind::CloseBracket => {
                if braces
                    .last()
                    .is_some_and(|&(_, base)| inner_brackets.len() > base)
                {
                    inner_brackets.pop();
                }
                key = None;
            }
            TokenKind::Text if braces.last().is_none_or(|(owner, _)| owner.is_some()) => {
                // A PGF key may take adjacent arguments, e.g. if level=1{...}{...}.
                let text = &source[token.span.clone()];
                let entry = if let Some((_, last)) = text.rsplit_once(',') {
                    key = None;
                    last
                } else {
                    text
                };
                if let Some((name, _)) = entry.split_once('=') {
                    key = Some(name.trim()).filter(|name| !name.is_empty());
                }
            }
            TokenKind::OpenBrace => {
                if let Some(name) = key {
                    groups.insert(token.span.start, ForestGroup::KeyValue(name));
                }
                braces.push((key.take(), inner_brackets.len()));
            }
            TokenKind::CloseBrace => {
                if let Some((owner, base)) = braces.pop() {
                    key = owner;
                    for at in inner_brackets.drain(base..) {
                        groups.insert(at, ForestGroup::LiteralBracket);
                    }
                }
            }
            TokenKind::Comment | TokenKind::Space | TokenKind::Newline => (),
            _ => key = None,
        }
    }
}

fn forest_option_edits(
    source: &str,
    root: &Range<usize>,
    prefix: &str,
    unit: &str,
    config: &CompiledConfig,
) -> Option<Vec<(Range<usize>, String)>> {
    let mut at = root.start + 1;
    let mut first_comma = None;
    let mut child = None;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    while at < root.end {
        match source.as_bytes()[at] {
            b'%' | b'\\' | b'$' | b'#' | b'^' => return None,
            b'{' => {
                brace += 1;
                if brace > 1 {
                    return None;
                }
            }
            b'}' => brace = brace.checked_sub(1)?,
            b'[' if brace == 0 => {
                if bracket == 0 {
                    child = Some(at);
                    break;
                }
                bracket += 1;
            }
            b']' if brace == 0 => {
                if bracket == 0 {
                    break;
                }
                bracket = bracket.checked_sub(1)?;
            }
            b',' if brace == 0 && bracket == 0 => {
                first_comma.get_or_insert(at);
            }
            _ => (),
        }
        at += source[at..].chars().next()?.len_utf8();
    }
    let comma = first_comma?;
    let child = child?;
    let content = source[root.start + 1..comma].trim();
    if content.is_empty()
        || !content
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b" _-.:".contains(&byte))
    {
        return None;
    }
    let raw_options = &source[comma + 1..child];
    let options_end = raw_options.trim_end_matches([' ', '\t', '\r', '\n']).len();
    let options = &raw_options[..options_end];
    let header_width = crate::wrap::display_width(prefix, 0, config.config.indent.width)
        + crate::wrap::display_width(
            &source[root.start..comma + 1 + options_end],
            crate::wrap::display_width(prefix, 0, config.config.indent.width),
            config.config.indent.width,
        );
    if options.is_empty()
        || options.contains(['\n', '\r', '%'])
        || header_width <= config.config.wrap.columns
    {
        return None;
    }
    if config.config.wrap.mode == crate::wrap::WrapMode::Preserve {
        return None;
    }
    let spans = literal_forest_options(options)?;
    if spans.is_empty()
        || spans
            .iter()
            .any(|span| span.is_empty() || !safe_forest_option(&options[span.clone()]))
    {
        return None;
    }
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let continuation_indent = capped_indent(prefix, unit, config);
    let continuation = format!("{newline}{continuation_indent}");
    let mut edits = Vec::new();
    let first = &spans[0];
    if first.start == 0
        || !options[..first.start]
            .bytes()
            .all(|byte| byte.is_ascii_whitespace())
    {
        return None;
    }
    edits.push((comma + 1..comma + 1 + first.start, continuation.clone()));
    for span in spans.iter().skip(1) {
        let previous_comma = options[..span.start].rfind(',')?;
        let gap = &options[previous_comma + 1..span.start];
        if gap.is_empty() || !gap.bytes().all(|byte| byte.is_ascii_whitespace()) {
            return None;
        }
        edits.push((
            comma + 1 + previous_comma + 1..comma + 1 + span.start,
            continuation.clone(),
        ));
    }
    Some(edits)
}

fn capped_indent(prefix: &str, unit: &str, config: &CompiledConfig) -> String {
    let mut indent = format!("{prefix}{unit}");
    if let Some(maximum) = config.config.indent.maximum {
        let mut width = 0;
        let mut length = 0;
        for character in indent.chars() {
            let next = if character == '\t' {
                config.config.indent.width
            } else {
                1
            };
            if width + next > maximum {
                break;
            }
            width += next;
            length += character.len_utf8();
        }
        indent.truncate(length);
    }
    indent
}

fn literal_forest_options(options: &str) -> Option<Vec<Range<usize>>> {
    let mut result = Vec::new();
    let mut start = 0usize;
    let mut brace = 0usize;
    for (at, byte) in options.bytes().enumerate() {
        match byte {
            b'{' => {
                brace += 1;
                if brace > 1 {
                    return None;
                }
            }
            b'}' => brace = brace.checked_sub(1)?,
            b',' if brace == 0 => {
                let previous = &options[start..at];
                let left = previous.len() - previous.trim_start_matches([' ', '\t']).len();
                let right = previous.trim_end_matches([' ', '\t']).len();
                if left >= right {
                    return None;
                }
                result.push(start + left..start + right);
                start = at + 1;
            }
            b'%' | b'\\' | b'$' | b'#' | b'^' => return None,
            _ => (),
        }
    }
    if brace != 0 {
        return None;
    }
    let tail = &options[start..];
    let left = tail.len() - tail.trim_start_matches([' ', '\t']).len();
    let right = tail.trim_end_matches([' ', '\t']).len();
    if left >= right {
        return None;
    }
    result.push(start + left..start + right);
    Some(result)
}

fn safe_forest_option(option: &str) -> bool {
    let option = option.trim();
    if option.contains(['{', '}', '[', ']', '(', ')', '%', '\\', '$', '#', '^']) {
        return false;
    }
    let (key, value) = option.split_once('=').unwrap_or((option, ""));
    let key = key.trim();
    matches!(
        key,
        "draw" | "rounded corners" | "minimum width" | "minimum height"
    ) && value
        .trim()
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b".-/".contains(&byte))
}

fn tree_boundaries(
    source: &str,
    root: &Range<usize>,
    branch_width: Option<(usize, usize, usize)>,
) -> Option<Vec<(usize, usize)>> {
    use unicode_width::UnicodeWidthStr;
    // A frame owns the opening offsets of its immediate children only.
    let mut stack = Vec::<(usize, Vec<usize>)>::new();
    let mut boundaries = Vec::new();
    let mut at = root.start;
    while at < root.end {
        match source.as_bytes()[at] {
            b'{' => at = syntax::balanced_end(source, at, b'{', b'}')?,
            b'%' => {
                let end = source[at..root.end]
                    .find('\n')
                    .map_or(root.end, |n| at + n + 1);
                if matches!(
                    source[at + 1..end].trim(),
                    "tift: off" | "tift: on" | "tex-fmt: off" | "tex-fmt: on"
                ) {
                    return None;
                }
                at = end;
            }
            b'$' => {
                let delimiter = if source[at..].starts_with("$$") {
                    "$$"
                } else {
                    "$"
                };
                let mut end = at + delimiter.len();
                while end < root.end
                    && (!source[end..].starts_with(delimiter) || syntax::is_escaped(source, end))
                {
                    end += source[end..].chars().next()?.len_utf8();
                }
                if end >= root.end {
                    return None;
                }
                at = end + delimiter.len();
            }
            b'\\' => {
                let (name, end) = syntax::command_at(source, at)?;
                if branch_width.is_some()
                    || matches!(
                        name,
                        "node" | "edge" | "verb" | "verb*" | "catcode" | "scantokens"
                    )
                    || source.as_bytes().get(end) == Some(&b'[')
                {
                    return None;
                }
                if matches!(name, "(" | "[") {
                    let close = if name == "(" { "\\)" } else { "\\]" };
                    at = end + source[end..root.end].find(close)? + close.len();
                } else {
                    at = end;
                }
            }
            b'[' => {
                if stack.len() >= 128 {
                    return None;
                }
                if let Some(parent) = stack.last_mut() {
                    parent.1.push(at);
                }
                stack.push((at, Vec::new()));
                at += 1;
            }
            b']' => {
                let (open, children) = stack.pop()?;
                let expand = branch_width.is_none_or(|(width, prefix, indent)| {
                    children.len() >= 2
                        || children.len() == 1 && {
                            let node = &source[open..=at];
                            !node.contains('\n')
                                && prefix + indent * stack.len() + node.width() > width
                        }
                });
                if !children.is_empty() && expand {
                    boundaries.extend(children.into_iter().map(|pos| (pos, stack.len() + 1)));
                    boundaries.push((at, stack.len()));
                }
                at += 1;
            }
            _ => at += source[at..].chars().next()?.len_utf8(),
        }
    }
    boundaries.sort_unstable();
    stack.is_empty().then_some(boundaries)
}

fn render(
    source: &str,
    root: Range<usize>,
    qtree: bool,
    options_certain: bool,
    prefix: &str,
    config: &CompiledConfig,
) -> Option<String> {
    let unit = config
        .config
        .indent
        .unit("environment", if qtree { "Tree" } else { "forest" });
    let branches = config.config.trees.mode == TreeMode::Branches;
    let indent_width = |s: &str| {
        s.chars()
            .map(|ch| {
                if ch == '\t' {
                    config.config.indent.width
                } else {
                    1
                }
            })
            .sum::<usize>()
    };
    let boundaries = tree_boundaries(
        source,
        &root,
        branches.then(|| {
            (
                config.config.wrap.columns,
                indent_width(prefix),
                indent_width(&unit),
            )
        }),
    )?;
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut edits = if qtree || !options_certain {
        Vec::new()
    } else {
        forest_option_edits(source, &root, prefix, &unit, config).unwrap_or_default()
    };
    for (position, depth) in boundaries {
        let mut start = position;
        while start > root.start && source.as_bytes()[start - 1].is_ascii_whitespace() {
            start -= 1;
        }
        let gap = &source[start..position];
        if gap.bytes().filter(|b| *b == b'\n').count() > 1 {
            continue;
        }
        // qtree uses whitespace to delimit labels; a tight seam is ambiguous.
        if qtree && gap.is_empty() {
            continue;
        }
        let mut text = String::new();
        if gap.is_empty() && !branches {
            text.push('%');
        }
        text.push_str(newline);
        text.push_str(prefix);
        text.push_str(&unit.repeat(depth));
        edits.push((start..position, text));
    }
    let mut plan = crate::edit_plan::EditPlan::new();
    for (range, text) in edits {
        plan.replace(range.start - root.start..range.end - root.start, text);
    }
    plan.apply_ordered(&source[root]).ok()
}
