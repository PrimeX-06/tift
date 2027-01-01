//! Literal `TikZ` statement boundaries. TeX node text and option values stay
//! opaque.
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use crate::argument_layout::ArgumentsMode;
use crate::block_storage::{BlockName, StructuralBlock as Block};
use crate::config::BreakMode;
use crate::source_analysis::SourceAnalysis;
use crate::syntax::{self, BlockKind, LayoutToken as Token, TokenKind};
use crate::{CompiledConfig, tikz_scan, trivia};

mod expressions;
mod graphs;
mod spacing;
pub use spacing::DrawingFacts;
pub use spacing::spacing_edits;

pub fn literal_branch(source: &str, case_tail: bool) -> bool {
    if source.contains(['#', '^'])
        || source.lines().any(|line| {
            line.split_once('%')
                .is_some_and(|(_, comment)| !comment.is_empty())
        })
    {
        return false;
    }
    let mut cursor = 0;
    let mut branches = Vec::new();
    let mut drawing = false;
    while cursor < source.len() {
        cursor = trivia::skip(source, cursor);
        if cursor == source.len() {
            break;
        }
        let Some((name, end)) = syntax::command_at(source, cursor) else {
            return false;
        };
        match name {
            "relax" if !drawing => cursor = end,
            "ifnum" => {
                let line = source[end..].lines().next().unwrap_or_default();
                let Some((left, right)) = line.split_once(['=', '<', '>']) else {
                    return false;
                };
                if left.trim().parse::<i32>().is_err()
                    || right
                        .trim()
                        .trim_end_matches(r"\relax")
                        .trim()
                        .parse::<i32>()
                        .is_err()
                {
                    return false;
                }
                branches.push(false);
                cursor = end + line.len();
            }
            "else" if branches.last() == Some(&false) => {
                *branches.last_mut().unwrap() = true;
                cursor = end;
            }
            "fi" if branches.pop().is_some() => cursor = end,
            "or" | "else" if case_tail && branches.is_empty() => cursor = end,
            _ => {
                let Some(finish) = literal_drawing(source, name, end) else {
                    return false;
                };
                drawing = true;
                cursor = finish;
            }
        }
    }
    drawing && branches.is_empty()
}

fn literal_drawing(source: &str, name: &str, end: usize) -> Option<usize> {
    if name == "foreach" {
        let mut group_end = None;
        let (_, list) = crate::packages::foreach::path_header(source, end, source.len(), &[])?;
        let mut body = trivia::skip(source, list.end);
        if source[body..].starts_with('{') {
            group_end = Some(tikz_scan::group_end(source, body, source.len(), &[])?);
            body = trivia::skip(source, body + 1);
        }
        let command = syntax::command_at(source, body)?;
        return literal_path(source, command.0, command.1, end, group_end);
    }
    literal_path(source, name, end, end, None)
}

fn literal_path(
    source: &str,
    name: &str,
    start: usize,
    header: usize,
    group_end: Option<usize>,
) -> Option<usize> {
    if !matches!(
        name,
        "draw" | "fill" | "filldraw" | "path" | "node" | "coordinate" | "clip"
    ) {
        return None;
    }
    let limit = group_end.map_or(source.len(), |end| end - 1);
    if start > limit {
        return None;
    }
    let path = statement(source, name, start, limit, &[], &mut Vec::new(), |_| {})?;
    let body = &source[header..path.end];
    if !body.matches('$').count().is_multiple_of(2)
        || !body.match_indices('\\').all(|(pos, _)| {
            syntax::command_at(body, pos).is_some_and(|(command, _)| {
                command == name
                    || matches!(command, "name" | "frac" | "bm" | "sqrt" | "mathrm")
                    || command.len() == 1 && command.as_bytes()[0].is_ascii_alphabetic()
            })
        })
    {
        return None;
    }
    if let Some(close) = group_end {
        return (trivia::skip_until(source, path.end, limit) == limit).then_some(close);
    }
    Some(path.end)
}

#[expect(
    clippy::too_many_lines,
    reason = "Loop boundaries and path candidates are checked against the same drawing context."
)]
pub fn foreach_path_breaks(
    source: &str,
    blocks: &[syntax::SharedBlock],
    config: &CompiledConfig,
    protected: &[Range<usize>],
    analysis: &SourceAnalysis<'_>,
) -> HashSet<usize> {
    let rules = &config.config.breaks;
    let mut breaks = HashSet::new();
    if !config.config.tikz.enabled
        || !source.contains(r"\foreach")
        || rules.categories.contains_key("loop")
        || rules.categories.contains_key("tikz-path")
        || rules.rules.contains_key("foreach")
        || !blocks.iter().any(|block| block.kind == BlockKind::Loop)
    {
        return breaks;
    }
    let paths: HashMap<_, _> = blocks
        .iter()
        .filter(|block| {
            block.kind == BlockKind::TikzPath
                && !block.begin.is_empty()
                && matches!(
                    block.name.as_str(),
                    "draw" | "fill" | "filldraw" | "path" | "node" | "coordinate" | "clip"
                )
                && !rules.rules.contains_key(block.name.as_str())
        })
        .map(|block| (block.begin.start, block))
        .collect();
    for block in blocks.iter().filter(|block| {
        block.kind == BlockKind::Loop
            && block.name == "foreach"
            && !block.end.is_empty()
            && block.parent.is_some_and(|parent| {
                blocks[parent].kind == BlockKind::Environment
                    && blocks[parent].name == "tikzpicture"
            })
            && !syntax::is_protected(block.begin.start, analysis.model().stored_argument_ranges())
            && !syntax::overlaps(&(block.begin.start..block.end.end), protected)
    }) {
        let Some((_, end)) = syntax::command_at(source, block.begin.start) else {
            continue;
        };
        let Some((at, list)) =
            crate::foreach::path_header(source, end, block.body.start, protected)
        else {
            continue;
        };
        let variables: HashSet<_> = source[end..at]
            .split('/')
            .map(|var| var.trim().trim_start_matches('\\'))
            .collect();
        if variables
            .iter()
            .any(|var| var.is_empty() || !var.bytes().all(|byte| byte.is_ascii_alphabetic()))
            || source[list].contains(['\\', '#', '^', '~'])
        {
            continue;
        }
        let known = |name: &str| {
            variables.contains(name.trim_end_matches(['_', '*']))
                || !analysis.declared_commands().contains(name)
                    && !config.config.syntax.commands.contains_key(name)
                    && !config.config.arguments.rules.contains_key(name)
                    && matches!(
                        name,
                        "normalfont"
                            | "rmfamily"
                            | "sffamily"
                            | "ttfamily"
                            | "bfseries"
                            | "mdseries"
                            | "itshape"
                            | "slshape"
                            | "scshape"
                            | "upshape"
                            | "tiny"
                            | "scriptsize"
                            | "footnotesize"
                            | "small"
                            | "normalsize"
                            | "large"
                            | "Large"
                            | "LARGE"
                            | "huge"
                            | "Huge"
                    )
        };
        let mut cursor = trivia::skip_until(source, block.body.start, block.body.end);
        let mut edges = Vec::new();
        while let Some(path) = paths.get(&cursor) {
            if path.end.end > block.body.end
                || variables.contains(path.name.as_str())
                || !source[path.begin.end..path.end.start]
                    .match_indices('\\')
                    .all(|(index, _)| {
                        syntax::command_at(source, path.begin.end + index)
                            .is_some_and(|(name, _)| known(name))
                    })
            {
                break;
            }
            edges.extend([cursor, path.end.end]);
            cursor = trivia::skip_until(source, path.end.end, block.body.end);
        }
        if cursor == block.body.end && !edges.is_empty() {
            breaks.insert(block.body.start);
            breaks.extend(edges);
        }
    }
    breaks
}

fn math_end(source: &str, start: usize, limit: usize) -> Option<usize> {
    let double = source.as_bytes().get(start + 1) == Some(&b'$');
    let mut cursor = start + 1 + usize::from(double);
    while cursor < limit {
        match source.as_bytes()[cursor] {
            b'%' => cursor = tikz_scan::comment_end(source, cursor, limit),
            b'\\' => cursor = syntax::command_at(source, cursor)?.1,
            b'$' if !double || source.as_bytes().get(cursor + 1) == Some(&b'$') => {
                return Some(cursor + 1 + usize::from(double));
            }
            _ => cursor += 1,
        }
    }
    None
}

struct Statement {
    end: usize,
    children: Vec<(usize, Range<usize>)>,
    matrix: bool,
}

fn child_scope(
    source: &str,
    start: usize,
    limit: usize,
    protected: &[Range<usize>],
) -> Option<Range<usize>> {
    let mut cursor = trivia::skip_until(source, start, limit);
    if source.as_bytes().get(cursor) == Some(&b'[') {
        let end = tikz_scan::group_end(source, cursor, limit, protected)?;
        cursor = trivia::skip_until(source, end, limit);
    }
    if source.as_bytes().get(cursor) != Some(&b'{') {
        return None;
    }
    let end = tikz_scan::group_end(source, cursor, limit, protected)?;
    Some(cursor + 1..end - 1)
}

fn keyword(source: &str, cursor: usize, limit: usize, name: &str) -> bool {
    source[cursor..limit].starts_with(name)
        && (cursor == 0 || !source.as_bytes()[cursor - 1].is_ascii_alphabetic())
        && source
            .as_bytes()
            .get(cursor + name.len())
            .is_some_and(|byte| {
                byte.is_ascii_whitespace() || matches!(byte, b'[' | b'(' | b'{' | b'%' | b';')
            })
}

fn child_details(
    source: &str,
    body: Range<usize>,
    protected: &[Range<usize>],
    text: &mut Vec<Range<usize>>,
    children: &mut Vec<(usize, Range<usize>)>,
    depth: usize,
) {
    if depth > 256 {
        return;
    }
    let mut cursor = body.start;
    while cursor < body.end {
        if let Some(range) = protected
            .get(protected.partition_point(|range| range.end <= cursor))
            .filter(|range| range.start <= cursor)
        {
            cursor = range.end.min(body.end);
            continue;
        }
        match source.as_bytes()[cursor] {
            b'%' => cursor = tikz_scan::comment_end(source, cursor, body.end),
            b'\\' => cursor = syntax::command_at(source, cursor).map_or(cursor + 1, |(_, end)| end),
            b'n' if keyword(source, cursor, body.end, "node") => {
                if let Some(node) = tikz_scan::node_body(source, cursor + 4, body.end, protected) {
                    cursor = node.end + 1;
                    text.push(node);
                } else {
                    cursor += 4;
                }
            }
            b'c' if keyword(source, cursor, body.end, "child") => {
                if let Some(child) = child_scope(source, cursor + 5, body.end, protected) {
                    children.push((cursor, child.clone()));
                    cursor = child.end + 1;
                    child_details(source, child, protected, text, children, depth + 1);
                } else {
                    cursor += 5;
                }
            }
            b'{' | b'[' | b'(' => {
                let Some(end) = tikz_scan::group_end(source, cursor, body.end, protected) else {
                    return;
                };
                cursor = end;
            }
            _ => cursor += 1,
        }
    }
}

fn matrix_option(source: &str, start: usize, limit: usize, protected: &[Range<usize>]) -> bool {
    let cursor = trivia::skip_until(source, start, limit);
    if source.as_bytes().get(cursor) != Some(&b'[') {
        return false;
    }
    let Some(end) = tikz_scan::group_end(source, cursor, limit, protected) else {
        return false;
    };
    let mut cursor = cursor + 1;
    let mut segment = cursor;
    let mut matrix = false;
    while cursor < end {
        match source.as_bytes()[cursor] {
            b'{' | b'[' | b'(' => {
                let Some(next) = tikz_scan::group_end(source, cursor, end, protected) else {
                    return false;
                };
                cursor = next;
            }
            b'%' => cursor = tikz_scan::comment_end(source, cursor, end),
            b'\\' => {
                cursor = syntax::command_at(source, cursor).map_or(cursor + 1, |(_, next)| next);
            }
            b',' | b']' => {
                let mut option = source[segment..cursor].splitn(2, '=');
                let key = option.next().unwrap_or("").trim();
                if matches!(
                    key,
                    "matrix" | "matrix of nodes" | "matrix of math nodes" | "/tikz/matrix"
                ) {
                    matrix = option.next().is_none_or(|value| value.trim() == "true");
                }
                cursor += 1;
                segment = cursor;
            }
            _ => cursor += 1,
        }
    }
    matrix
}

/// `TikZ` restores the outer commands while typesetting node and matrix text.
pub fn node_text_openings(source: &str, name: &str, end: usize) -> Vec<usize> {
    let mut text = Vec::new();
    statement(source, name, end, source.len(), &[], &mut text, |_| {});
    text.into_iter().map(|body| body.start - 1).collect()
}

fn statement(
    source: &str,
    name: &str,
    start: usize,
    limit: usize,
    protected: &[Range<usize>],
    text: &mut Vec<Range<usize>>,
    mut operation: impl FnMut(usize),
) -> Option<Statement> {
    let mut cursor = start;
    let mut children = Vec::new();
    let matrix =
        name == "matrix" || name == "node" && matrix_option(source, start, limit, protected);
    if matches!(name, "node" | "matrix")
        && let Some(body) = tikz_scan::node_body(source, cursor, limit, protected)
    {
        cursor = body.end + 1;
        text.push(body);
    }
    while cursor < limit {
        if let Some(range) = protected
            .get(protected.partition_point(|range| range.end <= cursor))
            .filter(|range| range.start <= cursor)
        {
            if range.end > limit {
                return None;
            }
            cursor = range.end;
            continue;
        }
        match source.as_bytes()[cursor] {
            b'%' => cursor = tikz_scan::comment_end(source, cursor, limit),
            b'-' if source[cursor..limit].starts_with("--") => {
                operation(cursor);
                cursor += 2;
            }
            b't' if keyword(source, cursor, limit, "to") => {
                operation(cursor);
                cursor += 2;
            }
            b'.' if source[cursor..limit].starts_with("..") => {
                let next = trivia::skip_until(source, cursor + 2, limit);
                if keyword(source, next, limit, "controls") {
                    operation(cursor);
                }
                cursor += 2;
            }
            b'{' | b'[' | b'(' => cursor = tikz_scan::group_end(source, cursor, limit, protected)?,
            b'$' => cursor = math_end(source, cursor, limit)?,
            b'\\' => {
                let (command, end) = syntax::command_at(source, cursor)?;
                if matches!(command, "begin" | "end") || tikz_scan::path_command(command) {
                    return None;
                }
                if matches!(command, "(" | "[") {
                    let close = if command == "(" { "\\)" } else { "\\]" };
                    cursor = source[end..limit]
                        .find(close)
                        .map(|offset| end + offset + 2)?;
                } else {
                    cursor = end;
                }
            }
            b'}' => return None,
            b';' => {
                return Some(Statement {
                    end: cursor + 1,
                    children,
                    matrix,
                });
            }
            b'n' if keyword(source, cursor, limit, "node") => {
                operation(cursor);
                if let Some(body) = tikz_scan::node_body(source, cursor + 4, limit, protected) {
                    cursor = body.end + 1;
                    text.push(body);
                } else {
                    cursor += 4;
                }
            }
            b'c' if keyword(source, cursor, limit, "child") => {
                if let Some(child) = child_scope(source, cursor + 5, limit, protected) {
                    children.push((cursor, child.clone()));
                    cursor = child.end + 1;
                    child_details(source, child, protected, text, &mut children, 0);
                } else {
                    cursor += 5;
                }
            }
            _ => cursor += 1,
        }
    }
    None
}

struct Scanner<'a, N: BlockName> {
    source: &'a str,
    tokens: &'a [Token],
    protected: &'a [Range<usize>],
    declared: &'a HashSet<String>,
    config: &'a CompiledConfig,
    starts: Vec<usize>,
    ends: Vec<(usize, usize)>,
    headers: Vec<Range<usize>>,
    output: Vec<Block<N>>,
}

impl<N: BlockName> Scanner<'_, N> {
    fn collect(&mut self, scope: Range<usize>, tikz: bool, depth: usize) {
        if depth > 256 {
            return;
        }
        let first = self
            .tokens
            .partition_point(|token| token.span.start < scope.start);
        let last = self
            .tokens
            .partition_point(|token| token.span.start < scope.end);
        let mut starts = self.starts.partition_point(|&start| start < scope.start);
        let mut ends = self.ends.partition_point(|&(end, _)| end <= scope.start);
        let mut active = 0usize;
        let mut skip = scope.start;
        for index in first..last {
            let token = &self.tokens[index];
            let pos = token.span.start;
            while starts < self.starts.len() && self.starts[starts] <= pos {
                active += 1;
                starts += 1;
            }
            while ends < self.ends.len() && self.ends[ends].0 <= pos {
                if self.ends[ends].1 >= scope.start {
                    active = active.saturating_sub(1);
                }
                ends += 1;
            }
            if pos < skip
                || token.kind != TokenKind::Command
                || syntax::is_protected(pos, &self.headers)
            {
                continue;
            }
            let Some((name, command_end)) = syntax::command_at(self.source, pos) else {
                continue;
            };
            if self.declared.contains(name) || self.config.config.syntax.commands.contains_key(name)
            {
                continue;
            }
            if name == "tikz" {
                skip = self.collect_inline(pos..command_end, scope.end, depth);
            } else if matches!(name, "tikzset" | "pgfkeys" | "pgfqkeys") {
                let mut cursor = trivia::skip_until(self.source, command_end, scope.end);
                let arguments = if name == "pgfqkeys" { 2 } else { 1 };
                for _ in 0..arguments {
                    if self.source.as_bytes().get(cursor) != Some(&b'{') {
                        break;
                    }
                    let Some(end) =
                        tikz_scan::group_end(self.source, cursor, scope.end, self.protected)
                    else {
                        break;
                    };
                    skip = end;
                    if name == "tikzset" && self.config.config.tikz.paths != ArgumentsMode::Preserve
                    {
                        self.collect_pic_values(cursor + 1..end - 1, depth);
                    }
                    cursor = trivia::skip_until(self.source, end, scope.end);
                }
            } else if tikz_scan::path_command(name) && (tikz || active > 0) {
                skip = self.collect_path(name, name, pos..command_end, scope.end, depth);
            }
        }
    }

    fn collect_pic_values(&mut self, keys: Range<usize>, depth: usize) {
        let list = &self.source[keys.clone()];
        for entry in crate::packages::keys::definition_entries(list) {
            let start = trivia::skip_until(list, entry.start, entry.end);
            let value = list[start..entry.end].trim_end_matches(',');
            let Some((key, _)) = value.split_once('=') else {
                continue;
            };
            if !key.trim_end().ends_with("/.pic") || key.contains(['%', '{', '\\']) {
                continue;
            }
            let limit = keys.start + start + value.len();
            let open = trivia::skip_until(self.source, keys.start + start + key.len() + 1, limit);
            if self.source.as_bytes().get(open) == Some(&b'{')
                && let Some(end) = tikz_scan::group_end(self.source, open, limit, self.protected)
                && trivia::skip_until(self.source, end, limit) == limit
            {
                self.collect(open + 1..end - 1, true, depth + 1);
            }
        }
    }

    fn collect_inline(&mut self, command: Range<usize>, limit: usize, depth: usize) -> usize {
        let mut cursor = trivia::skip_until(self.source, command.end, limit);
        if self.source.as_bytes().get(cursor) == Some(&b'[') {
            let Some(end) = tikz_scan::group_end(self.source, cursor, limit, self.protected) else {
                return command.end;
            };
            cursor = trivia::skip_until(self.source, end, limit);
        }
        if self.source.as_bytes().get(cursor) == Some(&b'{') {
            if let Some(end) = tikz_scan::group_end(self.source, cursor, limit, self.protected) {
                self.output.push(Block {
                    kind: BlockKind::TikzPath,
                    name: "tikz-scope".into(),
                    begin: command.start..cursor + 1,
                    body: cursor + 1..end - 1,
                    end: end - 1..end,
                    parent: None,
                    branches: Vec::new(),
                });
                self.collect(cursor + 1..end - 1, true, depth + 1);
                return end;
            }
        } else if let Some((path, path_end)) = syntax::command_at(self.source, cursor)
            && tikz_scan::path_command(path)
            && !self.declared.contains(path)
            && !self.config.config.syntax.commands.contains_key(path)
        {
            return self.collect_path(path, "tikz-inline", command.start..path_end, limit, depth);
        }
        command.end
    }

    fn collect_path(
        &mut self,
        path: &str,
        block_name: &str,
        begin: Range<usize>,
        limit: usize,
        depth: usize,
    ) -> usize {
        let mut text = Vec::new();
        if let Some(statement) = statement(
            self.source,
            path,
            begin.end,
            limit,
            self.protected,
            &mut text,
            |_| {},
        ) {
            let end = statement.end;
            self.push_path(block_name, begin, statement, &text, depth);
            end
        } else {
            self.preserve_text(text, depth)
        }
    }

    fn preserve_text(&mut self, text: Vec<Range<usize>>, depth: usize) -> usize {
        let mut end = 0;
        for text in text {
            end = end.max(text.end + 1);
            self.collect(text, false, depth + 1);
        }
        end
    }

    fn push_path(
        &mut self,
        name: &str,
        begin: Range<usize>,
        statement: Statement,
        text: &[Range<usize>],
        depth: usize,
    ) {
        let mut body_start = begin.end;
        let mut first = true;
        for (index, text) in text
            .iter()
            .map(Some)
            .chain(std::iter::once(None))
            .enumerate()
        {
            let body_end = text.map_or(statement.end - 1, |text| text.start - 1);
            // The coordinate group's braces already indent its records. Resume
            // path indentation for any trailing plot operations after the group.
            let mut indent_end = body_end;
            if first
                && name == "addplot"
                && let Some(open) = crate::packages::circuits_timing::coordinate_list_open(
                    &self.source[..body_end],
                    begin.end,
                )
                && let Some(end) = tikz_scan::group_end(self.source, open, body_end, self.protected)
            {
                indent_end = open;
                if end < body_end {
                    self.output.push(Block {
                        kind: BlockKind::TikzPath,
                        name: name.into(),
                        begin: end..end,
                        body: end..body_end,
                        end: body_end..body_end,
                        parent: None,
                        branches: Vec::new(),
                    });
                }
            }
            self.output.push(Block {
                kind: BlockKind::TikzPath,
                name: name.into(),
                begin: if first {
                    begin.clone()
                } else {
                    body_start..body_start
                },
                body: body_start..indent_end,
                end: if first {
                    statement.end - 1..statement.end
                } else {
                    body_end..body_end
                },
                parent: None,
                branches: Vec::new(),
            });
            if let Some(text) = text {
                // Commands in node text are TeX commands. Explicit nested pictures opt in
                // again.
                let matrix = statement.matrix && index == 0;
                if matrix {
                    self.output.push(Block {
                        kind: BlockKind::TikzPath,
                        name: "tikz-matrix-body".into(),
                        begin: text.start - 1..text.start,
                        body: text.clone(),
                        end: text.end..text.end + 1,
                        parent: None,
                        branches: Vec::new(),
                    });
                }
                self.collect(text.clone(), matrix, depth + 1);
                body_start = text.end + 1;
            }
            first = false;
        }
        for (_, child) in statement.children {
            self.output.push(Block {
                kind: BlockKind::TikzPath,
                name: "tikz-child".into(),
                begin: child.start - 1..child.start,
                body: child.clone(),
                end: child.end..child.end + 1,
                parent: None,
                branches: Vec::new(),
            });
        }
    }
}

pub fn add_blocks<N: BlockName>(
    source: &str,
    tokens: &[Token],
    blocks: &mut Vec<Block<N>>,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    analysis: &SourceAnalysis<'_>,
) {
    if !config.config.tikz.enabled {
        return;
    }
    graphs::add_blocks(source, blocks, config, protected, analysis);
    if !source.contains("\\tikz")
        && !tokens.iter().any(|token| {
            token.kind == TokenKind::Command
                && syntax::command_at(source, token.span.start)
                    .is_some_and(|(name, _)| tikz_scan::path_command(name))
        })
    {
        return;
    }
    let declared = analysis.declared_commands();
    let declared_envs = analysis.declared_environments();
    let mut starts = Vec::new();
    let mut ends = Vec::new();
    for block in blocks.iter().filter(|block| {
        block.kind == BlockKind::Environment
            && tikz_scan::environment(&block.name)
            && !declared_envs.contains(block.name.as_str())
            && !config
                .config
                .syntax
                .environment_arguments
                .contains_key(block.name.as_str())
    }) {
        starts.push(block.body.start);
        ends.push((block.body.end, block.body.start));
    }
    starts.sort_unstable();
    ends.sort_unstable();
    let mut headers: Vec<Range<usize>> = blocks
        .iter()
        .filter_map(|block| {
            if block.kind == BlockKind::Loop {
                Some(block.begin.clone())
            } else if matches!(
                block.kind,
                BlockKind::MandatoryArgument | BlockKind::OptionalArgument
            ) && block
                .parent
                .is_some_and(|parent| blocks[parent].kind == BlockKind::Environment)
            {
                Some(block.begin.start..block.end.end)
            } else {
                None
            }
        })
        .collect();
    crate::ranges::merge_ranges(&mut headers);
    let mut scanner = Scanner {
        source,
        tokens,
        protected,
        declared,
        config,
        starts,
        ends,
        headers,
        output: Vec::new(),
    };
    scanner.collect(0..source.len(), false, 0);
    // Literal `child { ... }` is already a named group in the general parser.
    // Reuse that indentation; bracketed child headers need the specialized scope.
    let existing_children: HashSet<(usize, usize)> = blocks
        .iter()
        .filter(|block| block.kind == BlockKind::NamedGroup && block.name == "child")
        .map(|block| (block.begin.start, block.end.end))
        .collect();
    blocks.extend(scanner.output.into_iter().filter(|block| {
        block.name != "tikz-child"
            || !existing_children.contains(&(block.begin.start, block.end.end))
    }));
}

/// Only commit breaks after the entire list is recognized. Error tuples and
/// point metadata belong to their preceding coordinate. Existing empty lines
/// can mark scanlines in a surface plot and must survive.
fn coordinate_breaks(
    source: &str,
    header_end: usize,
    limit: usize,
    protected: &[Range<usize>],
) -> Option<Vec<usize>> {
    let open =
        crate::packages::circuits_timing::coordinate_list_open(&source[..limit], header_end)?;
    let close = tikz_scan::group_end(source, open, limit, protected)? - 1;
    if syntax::overlaps(&(open..close + 1), protected) {
        return None;
    }
    let skip = |start| trivia::skip_until(source, start, close);
    let mut cursor = skip(open + 1);
    let mut breaks = Vec::new();
    while cursor < close {
        if source.as_bytes()[cursor] != b'(' {
            return None;
        }
        breaks.push(cursor);
        cursor = skip(tikz_scan::group_end(source, cursor, close, protected)?);
        while matches!(
            source.as_bytes().get(cursor..cursor + 2),
            Some(b"+-" | b"+=" | b"-=")
        ) {
            let error = skip(cursor + 2);
            if source.as_bytes().get(error) != Some(&b'(') {
                return None;
            }
            cursor = skip(tikz_scan::group_end(source, error, close, protected)?);
        }
        if source.as_bytes()[cursor] == b'[' {
            cursor = skip(tikz_scan::group_end(source, cursor, close, protected)?);
        }
    }
    if !breaks.is_empty() {
        breaks.push(close);
    }
    Some(breaks)
}

fn series_components(
    source: &str,
    path: Range<usize>,
    protected: &[Range<usize>],
) -> Option<Vec<usize>> {
    let raw = &source[path.clone()];
    if raw.contains(['\\', '%', '#', ';']) || syntax::overlaps(&path, protected) {
        return None;
    }
    let skip = |offset: usize| {
        path.end
            - source[offset..path.end]
                .trim_start_matches([' ', '\t', '\r', '\n'])
                .len()
    };
    let coordinate = |offset: usize| {
        let text = source[offset..path.end].strip_prefix('(')?;
        let (xy, _) = text.split_once(')')?;
        let (x, y) = xy.split_once(',')?;
        if !x.trim().parse::<f64>().ok()?.is_finite() || !y.trim().parse::<f64>().ok()?.is_finite()
        {
            return None;
        }
        Some(offset + xy.len() + 2)
    };
    let mut cursor = coordinate(skip(path.start))?;
    let mut starts = Vec::new();
    while skip(cursor) < path.end {
        let pos = skip(cursor);
        if !source[pos..path.end].starts_with("to[") {
            return None;
        }
        let end = tikz_scan::group_end(source, pos + 2, path.end, protected)?;
        starts.push(pos);
        cursor = coordinate(skip(end))?;
    }
    (starts.len() >= 2).then_some(starts)
}

/// Parse only numeric relative coordinates and literal, static component options.
/// Unlike `series_components`, this grammar is intentionally narrow and is gated
/// on the configured line width by the caller.
fn relative_series_components(
    source: &str,
    path: Range<usize>,
    protected: &[Range<usize>],
) -> Option<Vec<usize>> {
    let raw = source.get(path.clone())?;
    if raw.contains(['\\', '%', '#', ';']) || syntax::overlaps(&path, protected) {
        return None;
    }
    let skip = |mut cursor: usize| {
        while cursor < path.end && source.as_bytes()[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        cursor
    };
    let number = |text: &str| {
        let value = text.trim();
        !value.is_empty() && value.parse::<f64>().is_ok_and(f64::is_finite)
    };
    let coordinate = |cursor: usize| -> Option<usize> {
        let cursor = skip(cursor);
        if source.as_bytes().get(cursor) != Some(&b'(') {
            return None;
        }
        let end = tikz_scan::group_end(source, cursor, path.end, protected)?;
        let inside = &source[cursor + 1..end - 1];
        let (x, y) = inside.split_once(',')?;
        if y.contains(',') || !number(x) || !number(y) || inside.contains(['\\', '$', '#']) {
            return None;
        }
        Some(end)
    };
    let mut cursor = coordinate(path.start)?;
    let mut starts = Vec::new();
    let mut relative_components = 0usize;
    loop {
        cursor = skip(cursor);
        if cursor == path.end {
            break;
        }
        let rest = &source[cursor..path.end];
        if !rest.starts_with("to[") {
            return None;
        }
        let option_start = cursor + 2;
        let option_end = tikz_scan::group_end(source, option_start, path.end, protected)?;
        if option_end <= option_start + 1 {
            return None;
        }
        let options = &source[option_start + 1..option_end - 1];
        // CircuitikZ component options are a comma-separated list of literal
        // keys and simple numeric values. Avoid delayed TeX/key execution.
        if options.contains(['\\', '%', '#', '{', '}', '[', ']', '$', ';'])
            || options.split(',').any(|entry| {
                let entry = entry.trim();
                let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
                let assigned = entry.contains('=');
                let key = key.trim();
                let valid_key = matches!(
                    key,
                    "R" | "C"
                        | "L"
                        | "D"
                        | "v"
                        | "i"
                        | "c"
                        | "l"
                        | "e"
                        | "short"
                        | "open"
                        | "generic"
                        | "name"
                        | "bipoles/length"
                );
                let valid_value = !assigned
                    || !value.is_empty()
                        && value.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric()
                                || matches!(byte, b'+' | b'-' | b'.' | b'_' | b' ')
                        });
                !valid_key || !valid_value || key.is_empty() || value.contains('=')
            })
        {
            return None;
        }
        starts.push(cursor);
        cursor = skip(option_end);
        let mut endpoint = cursor;
        let mut has_prefix = false;
        if source.as_bytes().get(endpoint) == Some(&b'+') {
            has_prefix = true;
            endpoint += 1;
            if source.as_bytes().get(endpoint) == Some(&b'+') {
                endpoint += 1;
            }
        }
        if has_prefix {
            relative_components += 1;
        }
        cursor = coordinate(endpoint)?;
    }
    (starts.len() >= 2 && relative_components == starts.len()).then_some(starts)
}

fn matrix_regions<N: BlockName>(blocks: &[Block<N>]) -> Vec<Range<usize>> {
    let mut matrices: Vec<Range<usize>> = blocks
        .iter()
        .filter(|block| block.kind == BlockKind::TikzPath && block.name == "tikz-matrix-body")
        .map(|block| block.body.clone())
        .collect();
    matrices.sort_unstable_by_key(|range| range.start);
    let mut matrix_regions: Vec<Range<usize>> = Vec::with_capacity(matrices.len());
    for range in matrices {
        if let Some(last) = matrix_regions
            .last_mut()
            .filter(|last| range.start <= last.end)
        {
            last.end = last.end.max(range.end);
        } else {
            matrix_regions.push(range);
        }
    }
    matrix_regions
}

fn matrix_row_breaks(
    source: &str,
    body: Range<usize>,
    protected: &[Range<usize>],
) -> Option<Vec<usize>> {
    if syntax::overlaps(&body, protected) {
        return None;
    }
    let mut breaks = vec![body.start];
    let mut cursor = body.start;
    while cursor < body.end {
        match source.as_bytes()[cursor] {
            b'%' => cursor = tikz_scan::comment_end(source, cursor, body.end),
            b'{' | b'[' | b'(' => {
                cursor = tikz_scan::group_end(source, cursor, body.end, protected)?;
            }
            b'$' => cursor = math_end(source, cursor, body.end)?,
            b'\\' => {
                let (name, end) = syntax::command_at(source, cursor)?;
                cursor = end;
                match name {
                    "begin" | "end" | "matrix" | "verb" | "cr" => return None,
                    "\\" => {
                        let next = trivia::skip_until(source, end, body.end);
                        if source.as_bytes().get(next) == Some(&b'[') {
                            cursor = tikz_scan::group_end(source, next, body.end, protected)?;
                        }
                        breaks.push(cursor);
                    }
                    _ => {}
                }
            }
            _ => cursor += 1,
        }
    }
    // TikZ requires a terminator even on the last row. Keep comments attached.
    if breaks.len() < 2 || trivia::skip_until(source, *breaks.last()?, body.end) != body.end {
        return None;
    }
    breaks.retain(|&pos| !source[pos..body.end].trim_start().starts_with('%'));
    Some(breaks)
}

fn circuit_series_breaks<N: BlockName>(
    source: &str,
    block: &Block<N>,
    blocks: &[Block<N>],
    config: &CompiledConfig,
    protected: &[Range<usize>],
) -> Option<Vec<usize>> {
    if !source[block.body.clone()].contains("to[")
        || !blocks
            .iter()
            .filter(|env| {
                env.kind == BlockKind::Environment && env.body.contains(&block.begin.start)
            })
            .max_by_key(|env| env.body.start)
            .is_some_and(|env| env.name == "circuitikz")
    {
        return None;
    }
    // Preserve the established absolute-coordinate behavior: it has
    // intentionally never been gated by the configured line width.
    series_components(source, block.begin.end..block.end.start, protected).or_else(|| {
        spacing::over_width(source, block, config, protected)
            .then(|| {
                relative_series_components(source, block.begin.end..block.end.start, protected)
            })
            .flatten()
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "TikZ boundary rules share the same block traversal and edit plan."
)]
pub fn boundaries<N: BlockName>(
    source: &str,
    blocks: &[Block<N>],
    config: &CompiledConfig,
    protected: &[Range<usize>],
    interior_only: bool,
) -> Vec<(usize, BreakMode, bool)> {
    let mut result = Vec::new();
    let settings = &config.config;
    if !settings.tikz.enabled || !settings.breaks.enabled {
        return result;
    }
    if !interior_only {
        result.extend(
            graphs::boundaries(source, blocks)
                .into_iter()
                .map(|pos| (pos, BreakMode::Line, true)),
        );
    }
    let matrix_regions = matrix_regions(blocks);
    for block in blocks.iter().filter(|block| {
        block.kind == BlockKind::TikzPath
            && !block.begin.is_empty()
            && !matches!(
                block.name.as_str(),
                "tikz-scope" | "tikz-child" | "tikz-matrix-body" | "graph"
            )
            && !config.config.breaks.rules.contains_key(block.name.as_str())
            && !config.config.breaks.categories.contains_key("tikz-path")
            && !syntax::is_protected(block.begin.start, &matrix_regions)
    }) {
        let inline = block.name == "tikz-inline";
        if !inline && !interior_only {
            let before = if block.begin.start > 0
                && !source.as_bytes()[block.begin.start - 1].is_ascii_whitespace()
            {
                BreakMode::CommentLine
            } else {
                BreakMode::Line
            };
            let after = if source
                .as_bytes()
                .get(block.end.end)
                .is_some_and(|byte| !byte.is_ascii_whitespace())
            {
                BreakMode::CommentLine
            } else {
                BreakMode::Line
            };
            result.push((block.begin.start, before, true));
            result.push((block.end.end, after, false));
        }
        let name = if inline {
            source[block.begin.clone()]
                .rsplit('\\')
                .next()
                .unwrap_or("")
        } else {
            block.name.as_str()
        };
        let expand = |mode| match mode {
            ArgumentsMode::Preserve => false,
            ArgumentsMode::Auto => spacing::over_width(source, block, config, protected),
            ArgumentsMode::Expand => true,
        };
        if settings.tikz_spacing()
            && matches!(name, "matrix" | "node")
            && let Ok(index) =
                matrix_regions.binary_search_by_key(&(block.body.end + 1), |r| r.start)
            && spacing::over_width(source, block, config, protected)
            && let Some(rows) = matrix_row_breaks(source, matrix_regions[index].clone(), protected)
        {
            result.extend(rows.into_iter().map(|pos| (pos, BreakMode::Line, false)));
        }
        if name == "addplot"
            && expand(settings.tikz.pgfplots.coordinates)
            && let Some(points) =
                coordinate_breaks(source, block.begin.end, block.end.start, protected)
        {
            result.extend(points.into_iter().map(|pos| (pos, BreakMode::Line, true)));
        }
        if name == "draw"
            && let Some(points) = circuit_series_breaks(source, block, blocks, config, protected)
        {
            result.extend(points.into_iter().map(|pos| (pos, BreakMode::Line, true)));
        }
        if settings.tikz_spacing()
            && matches!(name, "node" | "draw" | "path")
            && source[block.begin.end..block.end.start].contains("child")
            && spacing::over_width(source, block, config, protected)
            && let Some(tree) = statement(
                source,
                name,
                block.begin.end,
                block.end.end,
                protected,
                &mut Vec::new(),
                |_| {},
            )
        {
            // Children are in preorder. Only branches need a separate closing line.
            for (index, (start, body)) in tree.children.iter().enumerate() {
                result.push((*start, BreakMode::Line, true));
                if tree
                    .children
                    .get(index + 1)
                    .is_some_and(|(next, _)| body.contains(next))
                {
                    result.push((body.end, BreakMode::Line, true));
                }
            }
        }
        if matches!(
            name,
            "draw"
                | "path"
                | "fill"
                | "filldraw"
                | "shade"
                | "shadedraw"
                | "clip"
                | "useasboundingbox"
        ) && expand(settings.tikz.paths)
        {
            statement(
                source,
                name,
                block.begin.end,
                block.end.end,
                protected,
                &mut Vec::new(),
                |pos| {
                    if !source[pos..].starts_with("node")
                        || !source[block.begin.end..pos].trim_end().ends_with("--")
                    {
                        result.push((pos, BreakMode::Line, true));
                    }
                },
            );
        }
    }
    result
}
