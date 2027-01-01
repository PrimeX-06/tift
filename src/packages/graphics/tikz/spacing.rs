//! Horizontal spacing and continuation columns for literal `TikZ` paths.
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

use super::{Block, BlockName, expressions, statement};
use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::syntax::{self, BlockKind};
use crate::{CompiledConfig, FileKind, FormatError, tikz_scan, trivia};

struct Drawing<'a> {
    command: usize,
    end: usize,
    name: &'a str,
    fields: Vec<(&'a str, Range<usize>)>,
}

impl Drawing<'_> {
    fn operation(&self) -> Option<&str> {
        match self.fields.get(1)?.0 {
            "--" | "-|" | "|-" | "to" | "grid" | "rectangle" => Some("line"),
            kind => Some(kind),
        }
    }
}

struct Layout<'a> {
    source: &'a str,
    protected: &'a [Range<usize>],
    tab: usize,
    changes: BTreeMap<usize, (usize, String)>,
    previous_curve: Option<(usize, usize, usize)>,
    drawings: Vec<Drawing<'a>>,
    spacing: bool,
    align: bool,
    wrap_width: Option<usize>,
    newline: &'static str,
}

impl<'a> Layout<'a> {
    fn new(source: &'a str, protected: &'a [Range<usize>], config: &CompiledConfig) -> Self {
        let spacing = config.config.tikz_spacing();
        Self {
            source,
            protected,
            tab: config.config.indent.width.max(1),
            changes: BTreeMap::new(),
            previous_curve: None,
            drawings: Vec::new(),
            spacing,
            align: config.config.tikz_alignment(),
            wrap_width: (spacing
                && matches!(
                    config.config.wrap.mode,
                    crate::wrap::WrapMode::Wrap
                        | crate::wrap::WrapMode::Stable
                        | crate::wrap::WrapMode::Rewrap
                ))
            .then_some(config.config.tikz_columns()),
            newline: crate::layout::preferred_ending(source, config),
        }
    }

    fn replace(&mut self, span: Range<usize>, value: String) {
        if self.source[span.clone()] == value {
            self.changes.remove(&span.start);
        } else {
            self.changes.insert(span.start, (span.end, value));
        }
    }

    // Include earlier edits, including a space inserted right at the anchor.
    fn column(&self, pos: usize) -> usize {
        let mut start = self.source[..pos].rfind('\n').map_or(0, |i| i + 1);
        let mut col = 0;
        for (&at, (end, text)) in self.changes.range(start..=pos) {
            col += crate::wrap::display_width(&self.source[start..at], col, self.tab);
            if let Some((_, tail)) = text.rsplit_once('\n') {
                col = tail.len();
            } else {
                col += crate::wrap::display_width(text, col, self.tab);
            }
            start = *end;
        }
        col + crate::wrap::display_width(&self.source[start..pos], col, self.tab)
    }

    fn gap(&mut self, start: usize, pos: usize, anchor: Option<usize>) {
        let gap = &self.source[start..pos];
        if self.align
            && let Some(column) = anchor
            && let Some(nl) = gap.rfind('\n')
        {
            self.replace(start + nl + 1..pos, " ".repeat(column));
        } else if self.spacing && gap != " " && !gap.contains(['\n', '\r']) {
            self.replace(start..pos, " ".into());
        }
    }

    fn expression(&mut self, body: Range<usize>, calc: bool) {
        if self.spacing
            && !syntax::overlaps(&body, self.protected)
            && let Some(text) = expressions::format_expression(&self.source[body.clone()], calc)
        {
            self.replace(body, text);
        }
    }

    fn key_spaces(&mut self, body: Range<usize>) {
        let list = &self.source[body.clone()];
        if !self.spacing || !list.contains("  ") && !list.contains('\t') {
            return;
        }
        for entry in crate::packages::keys::definition_entries(list) {
            let raw = list[entry.clone()].trim_end_matches(',');
            let key = raw.split_once('=').map_or(raw, |(name, _)| name).trim();
            if key.is_empty()
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b" \t/-_.".contains(&byte))
                || !(key.contains("  ") || key.contains('\t'))
            {
                continue;
            }
            let start = body.start + entry.start + raw.len() - raw.trim_start().len();
            let span = start..start + key.len();
            if !syntax::overlaps(&span, self.protected) {
                self.replace(
                    span,
                    key.split_ascii_whitespace().collect::<Vec<_>>().join(" "),
                );
            }
        }
    }

    fn plot_keys(&mut self, name: &str, end: usize) {
        let mut open = trivia::skip(self.source, end);
        if name == "addplot" {
            for suffix in b"3+" {
                if self.source.as_bytes().get(open) == Some(suffix) {
                    open = trivia::skip(self.source, open + 1);
                }
            }
        }
        let (left, right) = if name == "pgfplotsset" {
            (b'{', b'}')
        } else {
            (b'[', b']')
        };
        if self.source.as_bytes().get(open) == Some(&left)
            && !syntax::is_protected(open, self.protected)
            && let Some(close) = syntax::balanced_end(self.source, open, left, right)
        {
            self.key_spaces(open + 1..close - 1);
        }
    }

    fn options(&mut self, body: Range<usize>, depth: usize) {
        let list = &self.source[body.clone()];
        if depth == 0 && !list.contains(['"', '%']) {
            self.key_spaces(body.clone());
        }
        if depth >= 32 || list.contains(['"', '%']) || !list.contains(',') {
            return;
        }
        let mut first = None;
        for entry in crate::packages::keys::definition_entries(list) {
            let raw = &list[entry.clone()];
            let content = raw.strip_suffix(',').unwrap_or(raw);
            let field = content.trim_start_matches([' ', '\t', '\r', '\n']);
            if field.is_empty() {
                continue;
            }
            let start = body.start + entry.start;
            let pos = start + content.len() - field.len();
            if entry.start == 0 {
                if !self.source[start..pos].contains('\n')
                    && (self.align && list.contains('\n') || self.wrap_width.is_some())
                {
                    first = Some(if self.align {
                        self.column(pos)
                    } else {
                        let line = &self.source[syntax::line_start(self.source, pos)..pos];
                        let indent = &line[..line.len() - line.trim_start().len()];
                        crate::wrap::display_width(indent, 0, self.tab) + self.tab
                    });
                }
            } else if depth > 0 || !syntax::is_protected(pos, self.protected) {
                self.gap(start, pos, first);
                if depth == 0
                    && let (Some(width), Some(anchor)) = (self.wrap_width, first)
                    && !self.source[start..pos].contains('\n')
                    && !field.contains('\n')
                    && !syntax::overlaps(&body, self.protected)
                    && self.column(pos)
                        + crate::wrap::display_width(
                            &list[pos - body.start..entry.end],
                            0,
                            self.tab,
                        )
                        + usize::from(entry.end == list.len())
                        > width
                {
                    self.replace(
                        start..pos,
                        format!("{}{}", self.newline, " ".repeat(anchor)),
                    );
                }
            }
            let Some((key, value)) = field.split_once('=') else {
                continue;
            };
            if !["/.style", "/.append style", "/.prefix style"]
                .iter()
                .any(|suffix| key.trim_end().ends_with(suffix))
            {
                continue;
            }
            let open = pos + key.len() + 1 + value.len() - value.trim_start().len();
            let value = value.trim();
            // The general parser protects delayed style bodies. Only descend
            // into balanced literal lists, never into executable handlers.
            if !value.starts_with('{') || value.contains(['#', '\\', '$']) {
                continue;
            }
            if syntax::balanced_end(self.source, open, b'{', b'}') == Some(open + value.len()) {
                self.options(open + 1..open + value.len() - 1, depth + 1);
            }
        }
    }

    fn command(&mut self, name: &str, end: usize, config: &CompiledConfig) {
        let mut open = trivia::skip(self.source, end);
        let expected = match name {
            "tikz" | "scope" | "tikzpicture" => b'[',
            "tikzset" | "pgfmathparse" => b'{',
            "pgfmathsetmacro" | "pgfmathtruncatemacro" | "pgfmathsetlengthmacro" => {
                if self.source.as_bytes().get(open) != Some(&b'{') {
                    return;
                }
                let Some(next) = syntax::balanced_end(self.source, open, b'{', b'}') else {
                    return;
                };
                open = trivia::skip(self.source, next);
                b'{'
            }
            _ => return,
        };
        if self.source.as_bytes().get(open) != Some(&expected)
            || syntax::is_protected(open, self.protected)
        {
            return;
        }
        let Some(close) =
            tikz_scan::group_end(self.source, open, self.source.len(), self.protected)
        else {
            return;
        };
        let body = open + 1..close - 1;
        if name == "tikzset" {
            // Leave the original comma seams to the argument expander. It
            // distinguishes a tight comma from one followed by a space.
            let line_start = self.source[..open].rfind('\n').map_or(0, |i| i + 1);
            let line = self.source[line_start..].lines().next().unwrap_or_default();
            let arguments = &config.config.arguments;
            let expand = match arguments.mode {
                crate::argument_layout::ArgumentsMode::Expand => true,
                crate::argument_layout::ArgumentsMode::Auto => {
                    crate::wrap::display_width(line, 0, self.tab) > config.config.tikz_columns()
                }
                crate::argument_layout::ArgumentsMode::Preserve => false,
            };
            if arguments.rules.contains_key(name) || arguments.split_commas && expand {
                return;
            }
        }
        if name.starts_with("pgfmath") {
            self.expression(body, false);
        } else {
            self.options(body, 0);
        }
    }

    // Alignment without spacing must keep the existing gap, including tabs.
    fn pad(&mut self, gap: Range<usize>, extra: usize) {
        if self.spacing {
            self.replace(gap, " ".repeat(extra + 1));
        } else if extra > 0 {
            let mut text = self.source[gap.clone()].to_owned();
            text.extend(std::iter::repeat_n(' ', extra));
            self.replace(gap, text);
        }
    }

    // Pad the same field only on consecutive rows of the same path.
    fn align_rows(&mut self, fields: &[Range<usize>]) {
        for rows in fields.chunk_by(|a, b| self.source[a.end..b.start].matches('\n').count() == 1) {
            if rows.len() < 2 {
                continue;
            }
            let target = rows.iter().map(|gap| self.column(gap.end)).max().unwrap();
            for gap in rows {
                self.pad(gap.clone(), target - self.column(gap.end));
            }
        }
    }

    // Read complete assignments before touching any gaps. Register values can
    // contain nested commas, equal signs and arbitrary PGF math expressions.
    fn let_clause(&mut self, start: usize, keyword: usize, limit: usize) -> Option<(usize, usize)> {
        let source = &self.source[..limit];
        let mut cursor = keyword + 3;
        let mut assignments = Vec::new();
        let in_start = loop {
            let register = trivia::skip(source, cursor);
            let (name, index) = syntax::command_at(source, register)?;
            let open = match name {
                "p" => b'(',
                "n" => b'{',
                _ => return None,
            };
            let end = match source.as_bytes().get(index)? {
                b'0'..=b'9' => index + 1,
                b'{' => tikz_scan::group_end(source, index, limit, self.protected)?,
                _ => return None,
            };
            let equals = trivia::skip(source, end);
            if source.as_bytes().get(equals) != Some(&b'=') {
                return None;
            }
            let value = trivia::skip(source, equals + 1);
            if source.as_bytes().get(value) != Some(&open) {
                return None;
            }
            assignments.push((cursor..register, end..equals, equals + 1..value));
            cursor = tikz_scan::group_end(source, value, limit, self.protected)?;
            let next = trivia::skip(source, cursor);
            if super::keyword(source, next, limit, "in") {
                break next;
            }
            if source.as_bytes().get(next) != Some(&b',') {
                return None;
            }
            cursor = next + 1;
        };
        if source[start..in_start].contains('%')
            || syntax::overlaps(&(start..in_start + 2), self.protected)
        {
            return None;
        }
        self.gap(start, keyword, None);
        let column = self.column(keyword);
        for (register, before, after) in assignments {
            self.gap(register.start, register.end, Some(column + 4));
            self.gap(before.start, before.end, None);
            self.gap(after.start, after.end, None);
        }
        self.gap(cursor, in_start, Some(column));
        Some((in_start + 2, column + 2))
    }

    // Only pad a literal chain with one segment per line. A coordinate name
    // belongs to the preceding point and does not start a new segment.
    fn line_chain(&self, mut cursor: usize, limit: usize) -> bool {
        let source = &self.source[..limit];
        let mut segments = 0;
        loop {
            let mut next = trivia::skip(source, cursor);
            if super::keyword(source, next, limit, "coordinate") {
                let name = trivia::skip(source, next + "coordinate".len());
                if source.as_bytes().get(name) != Some(&b'(') {
                    return false;
                }
                let Some(end) = tikz_scan::group_end(source, name, limit, self.protected) else {
                    return false;
                };
                cursor = end;
                next = trivia::skip(source, cursor);
            }
            if next == limit {
                return segments > 0;
            }
            if source[cursor..next].matches('\n').count() != 1
                || source[cursor..next].contains('%')
                || !matches!(source.get(next..next + 2), Some("--" | "-|" | "|-"))
            {
                return false;
            }
            let point = trivia::skip(source, next + 2);
            if source[next + 2..point].contains(['%', '\n']) {
                return false;
            }
            if source[point..].trim_end() == "cycle" {
                return segments > 0;
            }
            if source.as_bytes().get(point) != Some(&b'(') {
                return false;
            }
            let Some(end) = tikz_scan::group_end(source, point, limit, self.protected) else {
                return false;
            };
            cursor = end;
            segments += 1;
        }
    }

    fn align_drawings(&mut self, loop_ends: &HashSet<usize>) {
        let drawings = std::mem::take(&mut self.drawings);
        let source = self.source;
        for group in drawings.chunk_by(|first, next| {
            first.name == next.name
                && first.operation() == next.operation()
                && !loop_ends.contains(&first.end)
                && source
                    .get(first.end..next.command)
                    .is_some_and(|gap| gap.trim().is_empty() && gap.matches('\n').count() == 1)
        }) {
            self.align_fields(group, 0);
        }
    }

    fn align_fields(&mut self, rows: &[Drawing<'a>], index: usize) {
        if rows.len() < 2 || index >= 32 {
            return;
        }
        let kind = |row: &Drawing<'a>| row.fields.get(index).map(|field| field.0);
        for group in rows.chunk_by(|left, right| kind(left) == kind(right)) {
            if group.len() < 2 || kind(&group[0]).is_none() {
                continue;
            }
            let columns: Vec<_> = group
                .iter()
                .map(|row| self.column(row.fields[index].1.end))
                .collect();
            let target = *columns.iter().max().unwrap();
            if target - columns.iter().min().unwrap() > 24 {
                continue;
            }
            for (row, column) in group.iter().zip(columns) {
                self.pad(row.fields[index].1.clone(), target - column);
            }
            self.align_fields(group, index + 1);
        }
    }

    fn coordinate(&mut self, body: Range<usize>) {
        let text = &self.source[body.clone()];
        if !self.spacing || !text.contains(',') || syntax::overlaps(&body, self.protected) {
            return;
        }
        let mut components = text.split(',');
        if !(2..=3).contains(&components.clone().count())
            || !components.all(|part| {
                let value = part.trim_matches([' ', '\t']);
                let inner = value
                    .strip_prefix('{')
                    .and_then(|rest| rest.strip_suffix('}'))
                    .unwrap_or(value);
                !inner.is_empty()
                    && inner
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b".+-*/\\".contains(&byte))
            })
        {
            return;
        }
        for (offset, _) in text.match_indices(',') {
            let start = body.start + offset + 1;
            self.gap(
                start,
                trivia::skip_until(self.source, start, body.end),
                None,
            );
        }
    }

    fn loop_list(&mut self, list: Range<usize>) {
        let source = self.source;
        if !self.spacing
            || !source[list.clone()].starts_with('{')
            || source[list.clone()].contains(['%', '#'])
            || syntax::overlaps(&list, self.protected)
        {
            return;
        }
        let Some(items) = crate::packages::foreach::list_items(
            source,
            list.start + 1..list.end - 1,
            self.protected,
        ) else {
            return;
        };
        for item in items.into_iter().skip(1) {
            let value = trivia::skip_until(source, item.start, item.end);
            if value < item.end && source.as_bytes()[value] != b',' {
                self.gap(item.start, value, None);
            }
        }
    }

    fn path_loop(
        &mut self,
        start: usize,
        keyword: usize,
        header: usize,
        limit: usize,
        depth: usize,
    ) -> Option<usize> {
        let source = &self.source[..limit];
        let (in_start, list) =
            crate::packages::foreach::path_header(source, header, limit, self.protected)?;
        let open = trivia::skip(source, list.end);
        if depth >= 16
            || source.as_bytes().get(open) != Some(&b'{')
            || source.as_bytes().get(list.start) != Some(&b'{')
        {
            return None;
        }
        let close = tikz_scan::group_end(source, open, limit, self.protected)? - 1;
        if source[start..close].contains('%')
            || syntax::overlaps(&(start..close + 1), self.protected)
        {
            return None;
        }
        let variables = trivia::skip(source, header);
        let end = source[..in_start]
            .trim_end_matches([' ', '\t', '\r', '\n'])
            .len();
        self.gap(start, keyword, None);
        self.gap(header, variables, None);
        self.gap(end, in_start, None);
        self.gap(in_start + 2, list.start, None);
        self.loop_list(list.clone());
        self.gap(list.end, open, None);
        if !source[open + 1..close].trim().is_empty() {
            let paired = self.previous_curve.take();
            self.path(open + 1..close, depth + 1);
            self.previous_curve = paired;
        }
        Some(close + 1)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Path operators share cursor and continuation state throughout the scan."
    )]
    fn path(&mut self, body: Range<usize>, depth: usize) {
        let mut after_in = None;
        let mut line_operator = None;
        let source = self.source;
        // The paths chapter compares adjacent drawings with a second command
        // header on its own line. Keep their points and curve starts together.
        let paired = self.previous_curve.take().filter(|&(end, _, _)| {
            end <= body.start
                && source[end..body.start].trim() == r"\draw"
                && source[end..body.start].matches('\n').count() == 1
        });
        let mut cursor = body.start;
        let mut previous = "command";
        let mut curve = None;
        let mut control = None;
        let mut origin = None;
        let mut edge = None;
        let mut pictures = Vec::new();
        let mut pic_start = None;
        let mut nodes = Vec::new();
        let mut labels = Vec::new();
        let mut conjunctions = Vec::new();
        let mut endings = Vec::new();
        let mut in_node = false;
        let mut naming = source[..body.start].ends_with(r"\node")
            || source[..body.start].ends_with(r"\coordinate");
        let mut second_control = false;
        let multiline = source[body.clone()].contains('\n');
        let track_origin = multiline || source[body.clone()].contains("..");
        let drawing =
            (self.align && depth == 0 && !multiline && !source[body.clone()].contains('%'))
                .then(|| source[..body.start].rsplit_once('\\'))
                .flatten()
                .filter(|(prefix, name)| {
                    matches!(
                        *name,
                        "draw"
                            | "fill"
                            | "filldraw"
                            | "path"
                            | "shade"
                            | "shadedraw"
                            | "clip"
                            | "node"
                            | "coordinate"
                    ) && prefix
                        .rsplit('\n')
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
                });
        let mut fields = Vec::new();
        while cursor < body.end {
            let start = cursor;
            cursor = trivia::skip_until(source, cursor, body.end);
            if cursor >= body.end {
                if depth > 0 {
                    self.gap(start, cursor, None);
                }
                break;
            }
            if syntax::is_protected(cursor, self.protected) {
                break;
            }
            let rest = &source[cursor..body.end];
            if rest.starts_with("foreach") || rest.starts_with(r"\foreach") {
                let header = cursor + "foreach".len() + usize::from(rest.starts_with('\\'));
                let Some(end) = self.path_loop(start, cursor, header, body.end, depth) else {
                    break;
                };
                previous = "foreach";
                cursor = end;
                continue;
            }
            if super::keyword(source, cursor, body.end, "let") {
                let Some((end, anchor)) = self.let_clause(start, cursor, body.end) else {
                    break;
                };
                after_in = Some(anchor);
                previous = "in";
                cursor = end;
                continue;
            }
            let (kind, end) = match source.as_bytes()[cursor] {
                b'(' | b'+' | b'[' | b'{' => {
                    let open = cursor
                        + if rest.starts_with("++(") {
                            2
                        } else {
                            usize::from(rest.starts_with("+("))
                        };
                    let Some(end) = tikz_scan::group_end(source, open, body.end, self.protected)
                    else {
                        break;
                    };
                    let kind = match source.as_bytes()[open] {
                        b'[' => "options",
                        b'{' => "text",
                        _ => "point",
                    };
                    (kind, end)
                }
                b'-' | b'.' | b'|' if matches!(rest.get(..2), Some("--" | "-|" | "|-" | "..")) => {
                    (&rest[..2], cursor + 2)
                }
                byte if byte.is_ascii_alphabetic() => {
                    let word = &rest[..rest
                        .find(|c: char| !c.is_ascii_alphabetic())
                        .unwrap_or(rest.len())];
                    if !matches!(
                        word,
                        "to" | "controls"
                            | "and"
                            | "cycle"
                            | "rectangle"
                            | "circle"
                            | "ellipse"
                            | "grid"
                            | "parabola"
                            | "bend"
                            | "sin"
                            | "cos"
                            | "arc"
                            | "plot"
                            | "coordinates"
                            | "edge"
                            | "node"
                            | "child"
                            | "coordinate"
                            | "at"
                            | "pic"
                            | "from"
                            | "parent"
                    ) {
                        break;
                    }
                    (word, cursor + word.len())
                }
                _ => break,
            };
            let gap = &source[start..cursor];
            if kind != "options" && kind != "point" {
                naming = matches!(kind, "node" | "coordinate");
            }
            if drawing.is_some() && kind != "options" && fields.len() < 32 {
                fields.push((kind, start..cursor));
            }
            if kind == "pic" && multiline && self.align && gap.contains('\n') {
                pic_start = Some(cursor);
            } else if let Some(pic) = pic_start
                && kind != "options"
            {
                if kind == "text"
                    && !source[pic..end].contains(['%', '\n'])
                    && !self
                        .changes
                        .range(pic..cursor)
                        .any(|(_, (_, value))| value.contains('\n'))
                {
                    pictures.push((pic, start..cursor, end));
                }
                pic_start = None;
            }
            let anchor = match kind {
                _ if previous == "in" => after_in,
                "--" | "-|" | "|-" => line_operator,
                ".." => curve,
                "point" if previous == "and" => control,
                "point" if previous == "options" && origin.is_none() => {
                    paired.map(|(_, point, _)| point)
                }
                "point" if matches!(previous, "text" | "point") => origin,
                "edge" | "to" => edge,
                _ => None,
            };
            if self.align && multiline && !gap.contains(['%', '\n']) {
                match kind {
                    "node" => nodes.push(start..cursor),
                    "text" if in_node => labels.push(start..cursor),
                    "and" if curve.is_some() => conjunctions.push(start..cursor),
                    ".." if second_control => endings.push(start..cursor),
                    _ => (),
                }
            }
            if self.align
                && multiline
                && kind == "point"
                && origin.is_none()
                && matches!(previous, "command" | "options")
                && !gap.contains(['%', '\n'])
                && rest.starts_with('(')
                && self.line_chain(end, body.end)
            {
                self.replace(start..cursor, "    ".into());
                line_operator = Some(self.column(cursor) - 3);
            } else if !(gap.contains('%')
                || (kind == "options" && gap.is_empty() && !matches!(previous, "point" | "text")))
            {
                self.gap(start, cursor, anchor);
            }
            if kind == ".."
                && curve.is_none()
                && previous == "point"
                && gap.len() > 1
                && gap.bytes().all(|b| b == b' ')
                && let Some((_, point, target)) = paired
                && origin == Some(point)
                && self.column(cursor) < target
            {
                self.pad(start..cursor, target - self.column(cursor));
            }
            match kind {
                "node" => in_node = true,
                "text" => in_node = false,
                "and" => second_control = true,
                "options" => self.options(cursor + 1..end - 1, 0),
                "point" => {
                    if !naming && !rest.starts_with("($") {
                        let open = cursor + rest.bytes().take_while(|&byte| byte == b'+').count();
                        self.coordinate(open + 1..end - 1);
                    }
                    naming = false;
                    if multiline && previous == "controls" {
                        control = Some(self.column(cursor));
                    }
                    if track_origin && origin.is_none() {
                        origin = Some(self.column(cursor));
                    }
                    if rest.starts_with("($")
                        && end >= cursor + 4
                        && source[cursor..end].ends_with("$)")
                    {
                        self.expression(cursor + 2..end - 2, true);
                    }
                }
                ".." if curve.is_none()
                    && source[end..body.end].trim_start().starts_with("controls") =>
                {
                    curve = Some(self.column(cursor));
                }
                "edge" | "to" if multiline && edge.is_none() => edge = Some(self.column(cursor)),
                _ => (),
            }
            if kind == ".." {
                second_control = false;
            }
            previous = kind;
            cursor = end;
        }
        if cursor == body.end
            && let Some((prefix, name)) = drawing
            && !fields.is_empty()
            && !self
                .changes
                .range(body.clone())
                .any(|(_, (_, value))| value.contains('\n'))
        {
            self.drawings.push(Drawing {
                command: prefix.len(),
                end: body.end + 1,
                name,
                fields,
            });
        }
        if depth > 0 && cursor == body.end && !source[body.clone()].ends_with(char::is_whitespace) {
            self.gap(cursor, cursor, None);
        }
        for group in pictures.chunk_by(|a, b| {
            let between = &source[a.2..b.0];
            between.trim().is_empty() && between.matches('\n').count() == 1
        }) {
            if group.len() > 1 {
                let gaps: Vec<_> = group.iter().map(|(_, gap, _)| gap.clone()).collect();
                self.align_rows(&gaps);
            }
        }
        self.align_rows(&nodes);
        self.align_rows(&labels);
        self.align_rows(&conjunctions);
        self.align_rows(&endings);
        if self.align
            && let (Some(point), Some(dots)) = (origin, curve)
        {
            self.previous_curve = Some((body.end + 1, point, dots));
        }
    }
}

// Structural breaks run before spacing. Measure the same normalized path on
// both passes so a new space cannot trigger an extra break on the next run.
pub(super) fn over_width<N: BlockName>(
    source: &str,
    block: &Block<N>,
    config: &CompiledConfig,
    protected: &[Range<usize>],
) -> bool {
    let columns = config.config.tikz_columns();
    let exceeds = |text: &str| {
        text.lines().any(|line| {
            crate::wrap::display_width(line.trim_start(), 0, config.config.indent.width) > columns
        })
    };
    let original = &source[block.begin.start..block.end.end];
    if block.name == "addplot" || !config.config.tikz_spacing() && !config.config.tikz_alignment() {
        return exceeds(original);
    }
    let mut layout = Layout::new(source, protected, config);
    layout.wrap_width = None;
    layout.path(block.begin.end..block.end.start, 0);
    if layout.changes.is_empty() {
        return exceeds(original);
    }
    let mut text = String::new();
    let mut cursor = block.begin.start;
    for (pos, (end, value)) in layout.changes {
        text.push_str(&source[cursor..pos]);
        text.push_str(&value);
        cursor = end;
    }
    text.push_str(&source[cursor..block.end.end]);
    exceeds(&text)
}

enum DrawingHeader {
    Loop(usize),
    Environment(usize, usize),
}

#[derive(Default)]
pub struct DrawingFacts {
    headers: Vec<DrawingHeader>,
    pictures: Vec<Range<usize>>,
    paths: Vec<(usize, Range<usize>)>,
    loop_ends: HashSet<usize>,
}

impl DrawingFacts {
    pub(crate) fn collect(
        source: &str,
        blocks: &[syntax::SharedBlock],
        config: &CompiledConfig,
        analysis: &crate::source_analysis::SourceAnalysis<'_>,
    ) -> Self {
        let mut facts = Self::default();
        let envs = analysis.declared_environments();
        let declared = analysis.declared_commands();
        for (index, block) in blocks.iter().enumerate() {
            let name = block.name.as_str();
            match block.kind {
                BlockKind::Environment
                    if !envs.contains(name)
                        && !config
                            .config
                            .syntax
                            .environment_arguments
                            .contains_key(name) =>
                {
                    if tikz_scan::environment(name) {
                        facts.pictures.push(block.body.clone());
                    }
                    if (matches!(name, "tikzpicture" | "scope")
                        || crate::packages::pgfplots_options::plot_environment(name)
                            && analysis
                                .model()
                                .invocation_context_at(block.begin.start)
                                .has_package("pgfplots"))
                        && let Some(offset) = source[block.begin.clone()].find('}')
                    {
                        facts.headers.push(DrawingHeader::Environment(
                            index,
                            block.begin.start + offset + 1,
                        ));
                    }
                }
                BlockKind::Command if name == "tikz" && !declared.contains(name) => {
                    facts.pictures.push(block.body.clone());
                }
                BlockKind::Loop if name == "foreach" => {
                    facts.headers.push(DrawingHeader::Loop(index));
                    if block.end.is_empty() {
                        facts.loop_ends.insert(block.body.end);
                    }
                }
                BlockKind::TikzPath
                    if !block.begin.is_empty()
                        && (tikz_scan::path_command(name) || name == "tikz-inline")
                        && name != "addplot" =>
                {
                    facts
                        .paths
                        .push((block.begin.start, block.begin.end..block.end.start));
                }
                _ => {}
            }
        }
        crate::ranges::merge_ranges(&mut facts.pictures);
        facts.paths.sort_unstable_by_key(|(pos, _)| *pos);
        facts
    }
}

pub fn spacing_edits(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    if !config.config.tikz_spacing() && !config.config.tikz_alignment() {
        return Ok(RuleEdits::default());
    }
    let parsed = parsing.snapshot(source, true, true)?;
    let analysis = parsed.analysis(&config.config);
    let declared = analysis.declared_commands();
    let facts = parsed.drawings(config);
    let blocks = parsed.blocks.as_deref().expect("drawing structure");
    let mut graph = super::graphs::GraphReader::new(source, config, &analysis, &parsed.protected);
    let mut layout = Layout::new(source, &parsed.protected, config);
    for header in &facts.headers {
        let block = match *header {
            DrawingHeader::Loop(index) => &blocks[index],
            DrawingHeader::Environment(index, end) => {
                let name = blocks[index].name.as_str();
                if crate::packages::pgfplots_options::plot_environment(name) {
                    layout.plot_keys(name, end);
                } else {
                    layout.command(name, end, config);
                }
                continue;
            }
        };
        if (kind == FileKind::Tikz || syntax::is_protected(block.begin.start, &facts.pictures))
            && let Some((_, list)) = crate::packages::foreach::path_header(
                source,
                block.begin.start + r"\foreach".len(),
                block.begin.end,
                &parsed.protected,
            )
        {
            layout.loop_list(list.clone());
            if !block.end.is_empty() && !source[list.end..block.body.start - 1].contains('%') {
                layout.gap(list.end, block.body.start - 1, None);
            }
        }
    }
    let mut through = 0;
    let mut paths = facts.paths.iter().cloned().peekable();
    for token in parsed.commands() {
        let pos = token.span.start;
        let Some((name, end)) = syntax::command_at(source, pos) else {
            continue;
        };
        if declared.contains(name)
            || config.config.syntax.commands.contains_key(name)
            || syntax::is_protected(pos, &parsed.protected)
        {
            continue;
        }
        graph.observe(pos, name, end);
        if matches!(name, "addplot" | "pgfplotsset")
            && analysis
                .model()
                .invocation_context_at(pos)
                .has_package("pgfplots")
        {
            layout.plot_keys(name, end);
        }
        if name == "tikz" || name == "tikzset" || name.starts_with("pgfmath") {
            layout.command(name, end, config);
        }
        while paths.peek().is_some_and(|(start, _)| *start <= pos) {
            let (_, body) = paths.next().unwrap();
            through = through.max(body.end + 1);
            layout.path(body, 0);
        }
        if kind == FileKind::Tikz
            && pos >= through
            && tikz_scan::path_command(name)
            && name != "addplot"
            && let Some(path) = statement(
                source,
                name,
                end,
                source.len(),
                &parsed.protected,
                &mut Vec::new(),
                |_| {},
            )
        {
            through = path.end;
            layout.path(end..through - 1, 0);
        }
    }
    layout.align_drawings(&facts.loop_ends);
    let mut plan = graph.plan;
    for (start, (end, value)) in layout.changes {
        plan.edits.replace(start..end, value);
    }
    Ok(plan)
}
