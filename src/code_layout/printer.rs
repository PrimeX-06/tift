//! Bounded printers for braced algorithm statements and expl3 calls.

use super::expl3::{self, ArgumentKind, Call};
use super::{CodeBodyStyle, Opaque, scanner};
use crate::syntax;
use unicode_width::UnicodeWidthStr;

const MAX_DEPTH: usize = 256;

// Track whitespace within this fragment, independently of the preceding output.
fn compact(source: &str, mut write: impl FnMut(&str)) {
    let mut previous = None;
    let mut cursor = 0;
    let mut space = false;
    while cursor < source.len() {
        if source.as_bytes()[cursor] == b'%' {
            let end = source[cursor..]
                .find('\n')
                .map_or(source.len(), |offset| cursor + offset + 1);
            if space && previous.is_some() && previous != Some(b'\n') {
                write(" ");
            }
            write(&source[cursor..end]);
            previous = Some(source.as_bytes()[end - 1]);
            cursor = end;
            space = false;
        } else if let Some((_, end)) = syntax::command_at(source, cursor) {
            if space && previous.is_some() && previous != Some(b'\n') {
                write(" ");
            }
            write(&source[cursor..end]);
            previous = Some(source.as_bytes()[end - 1]);
            cursor = end;
            space = false;
        } else {
            let character = source[cursor..].chars().next().expect("source character");
            cursor += character.len_utf8();
            if character.is_ascii_whitespace() {
                space = true;
            } else {
                if space && !matches!(previous, None | Some(b'{' | b'\n')) && character != '}' {
                    write(" ");
                }
                write(&source[cursor - character.len_utf8()..cursor]);
                previous = Some(source.as_bytes()[cursor - 1]);
                space = false;
            }
        }
    }
}

struct Printer<'a> {
    program: &'a expl3::Program<'a>,
    root: &'a str,
    output: String,
    width: usize,
    line_width: usize,
    body_style: CodeBodyStyle,
    level: usize,
    expl3_scope_depth: usize,
    marker_prefix: &'a str,
    algorithm_statements: bool,
    line_ending: &'static str,
}

impl Printer<'_> {
    fn append_compact(&mut self, source: &str) {
        let mut first = true;
        compact(source, |chunk| {
            if first {
                self.append(chunk);
                first = false;
            } else {
                self.output.push_str(chunk);
            }
        });
    }

    // Unrecognized TeX commands and opaque readers can depend on a physical
    // line ending (for example, \endinput or a verbatim environment's end).
    // Keep their existing line boundaries while formatting the surrounding
    // expl3 statements. Argument compaction remains a separate operation.
    fn text(&mut self, source: &str, expl3: bool) {
        if expl3 {
            for line in source.split_inclusive('\n') {
                self.append_compact(line);
                if line.ends_with('\n') {
                    self.newline();
                }
            }
        } else {
            self.append_compact(source);
        }
    }

    // Trivia between actual arguments may contain comments. Keep their bytes
    // and the distinction between an inline comment and a standalone one.
    fn argument_comments(&mut self, gap: &str) {
        if let Some(comment) = gap.find('%') {
            if gap[..comment].contains('\n') {
                self.newline();
            } else if !self.output.ends_with([' ', '\n']) {
                self.append(" ");
            }
            let tail = gap[comment..].trim_end_matches([' ', '\t']);
            self.append(tail);
        }
    }

    fn argument_space(&mut self) {
        while self.output.ends_with([' ', '\t']) {
            self.output.pop();
        }
        if !self.output.is_empty() && !self.output.ends_with('\n') {
            self.append(" ");
        }
    }

    fn append(&mut self, source: &str) {
        if source.is_empty() {
            return;
        }
        if self.output.is_empty() || self.output.ends_with('\n') {
            self.output
                .extend(std::iter::repeat_n(' ', self.level * self.width));
        }
        self.output.push_str(source);
    }

    fn newline(&mut self) {
        while self.output.ends_with([' ', '\t']) {
            self.output.pop();
        }
        if self.output.ends_with('\r') {
            self.output.push('\n');
        } else if !self.output.is_empty() && !self.output.ends_with('\n') {
            self.output.push_str(self.line_ending);
        }
    }

    fn body_opens_inline(
        &self,
        body: &str,
        input_gap: &str,
        expl3: bool,
        statements: bool,
        depth: usize,
    ) -> bool {
        match self.body_style {
            CodeBodyStyle::Inline => true,
            CodeBodyStyle::Newline => false,
            CodeBodyStyle::Preserve => !input_gap.contains(['\n', '\r']),
            CodeBodyStyle::Latex3 => {
                let mut preview = Printer {
                    program: self.program,
                    root: self.root,
                    output: String::new(),
                    width: self.width,
                    line_width: self.line_width,
                    body_style: CodeBodyStyle::Inline,
                    level: self.level + 1,
                    expl3_scope_depth: self.expl3_scope_depth,
                    marker_prefix: self.marker_prefix,
                    algorithm_statements: self.algorithm_statements,
                    line_ending: self.line_ending,
                };
                preview.body(body, expl3, statements, depth + 1);
                let mut compact_body = String::new();
                compact(&preview.output, |chunk| compact_body.push_str(chunk));
                if compact_body.contains(['\n', '\r']) {
                    return false;
                }
                let current = self.output.rsplit('\n').next().unwrap_or_default();
                let current_columns = UnicodeWidthStr::width(current);
                let spacer = usize::from(!current.ends_with([' ', '\t']));
                current_columns + spacer + UnicodeWidthStr::width(compact_body.as_str()) + 2
                    <= self.line_width
            }
        }
    }

    fn group(
        &mut self,
        body: &str,
        expl3: bool,
        statements: bool,
        depth: usize,
        inline_open: bool,
    ) {
        if !inline_open {
            self.newline();
        }
        self.append("{");
        self.newline();
        self.level += 1;
        self.body(body, expl3, statements, depth + 1);
        self.newline();
        self.level -= 1;
        self.append("}");
    }

    fn keys_group(&mut self, source: &str) {
        self.append("{");
        self.newline();
        self.level += 1;
        for entry in crate::packages::keys::definition_entries(source) {
            compact(&source[entry], |chunk| {
                for line in chunk.split_inclusive('\n') {
                    self.append(line);
                }
            });
            self.newline();
        }
        self.level -= 1;
        self.append("}");
    }

    fn algorithm_environment(
        &mut self,
        source: &str,
        pending: &str,
        cursor: usize,
        end: usize,
        expl3: bool,
        depth: usize,
    ) -> Option<usize> {
        if let Some((environment, header)) = scanner::environment(source, "begin", end)
            && super::algorithm_environment(environment)
            && let Some((_, range)) = scanner::environments(&source[cursor..], &[])
                .into_iter()
                .find(|(candidate, range)| *candidate == environment && range.start == 0)
            && let fragment_end = cursor + range.end
            && let header = scanner::algorithm_header_end(source, header)
            && let Some(body_and_close) = source.get(header..fragment_end)
            && let Some(close) = scanner::commands(body_and_close, &[]).last()
            && close.name == "end"
            && scanner::environment(body_and_close, close.name, close.end)
                == Some((environment, body_and_close.len()))
        {
            let closing = header + close.start;
            self.text(pending, expl3);
            self.newline();
            self.append_compact(&source[cursor..header]);
            self.newline();
            self.level += 1;
            self.body(
                &source[header..closing],
                false,
                self.algorithm_statements || environment.trim_end_matches('*') != "algorithm",
                depth + 1,
            );
            self.newline();
            self.level -= 1;
            self.append(&source[closing..fragment_end]);
            self.newline();
            return Some(fragment_end);
        }
        None
    }

    fn algorithm_statement(
        &mut self,
        source: &str,
        pending: &str,
        name: &str,
        end: usize,
        statements: bool,
        depth: usize,
    ) -> Option<usize> {
        let shape = match name.trim_end_matches('*') {
            "For" | "ForEach" | "ForAll" | "While" | "If" | "ElseIf" | "Repeat" => Some((2, 1)),
            "eIf" => Some((3, 1)),
            "Else" => Some((1, 0)),
            _ => None,
        };
        if statements && matches!(name, "KwIn" | "KwOut" | "KwData" | "KwResult" | "caption") {
            let signature = if name == "caption" { "om" } else { "m" };
            let args = crate::layout::signature_argument_ranges(
                source,
                end..source.len(),
                signature.bytes(),
            );
            if let Some(last) = args
                .last()
                .filter(|arg| source.as_bytes()[arg.start] == b'{')
            {
                self.text(pending, false);
                self.newline();
                self.append_compact(&source[..last.end]);
                if !source[last.end..]
                    .trim_start_matches([' ', '\t'])
                    .starts_with('%')
                {
                    self.newline();
                }
                return Some(last.end);
            }
        }
        if let Some((count, first_body)) = shape {
            let arguments = crate::layout::signature_argument_ranges(
                source,
                end..source.len(),
                std::iter::repeat_n(b'm', count),
            );
            if arguments.len() == count {
                self.text(pending, false);
                self.newline();
                self.append(&source[..end]);
                for (index, argument) in arguments.iter().enumerate() {
                    if index < first_body {
                        self.append_compact(&source[argument.clone()]);
                    } else {
                        let body = &source[argument.start + 1..argument.end - 1];
                        let input_gap = if index == 0 {
                            &source[end..argument.start]
                        } else {
                            &source[arguments[index - 1].end..argument.start]
                        };
                        let inline_open =
                            self.body_opens_inline(body, input_gap, false, true, depth);
                        self.group(body, false, true, depth, inline_open);
                    }
                }
                self.newline();
                return arguments.last().map(|argument| argument.end);
            }
        }
        None
    }

    fn keep_definition_body(&self, body: &str) -> bool {
        if self.body_style != CodeBodyStyle::Latex3 {
            return false;
        }
        let expression = body.trim_ascii();
        let start = expression.as_ptr() as usize - self.root.as_ptr() as usize;
        let end = start + expression.len();
        if let Some((&position, node)) = self.program.nodes.range(start..end).next() {
            if position != start || node.end < end {
                return false;
            }
            if matches!(node.role, expl3::Role::Unknown | expl3::Role::Error) {
                return true;
            }
            if node.role != expl3::Role::Expansion {
                return false;
            }
        }
        let current = self.output.rsplit('\n').next().unwrap_or_default();
        !body.contains(['\n', '\r'])
            && UnicodeWidthStr::width(current) + UnicodeWidthStr::width(body) + 3 <= self.line_width
    }

    fn expl3_arguments(
        &mut self,
        source: &str,
        call: &Call<'_>,
        end: usize,
        depth: usize,
    ) -> usize {
        let mut finish = end;
        for (slot, argument) in call.arguments.iter().enumerate() {
            let range = &argument.range;
            if argument.kind == ArgumentKind::Projected {
                if slot == 0 {
                    self.argument_comments(&source[finish..range.start]);
                    self.argument_space();
                    self.append(&source[range.clone()]);
                    finish = range.end;
                }
                continue;
            }
            self.argument_comments(&source[finish..range.start]);
            if argument.kind == ArgumentKind::ParameterText {
                let parameters = &source[range.clone()];
                if !parameters.is_empty() {
                    self.argument_space();
                    if parameters.contains('%') {
                        self.append(parameters.trim_end_matches([' ', '\t']));
                    } else {
                        self.append_compact(parameters);
                    }
                }
            } else if argument.kind == ArgumentKind::Delimited {
                self.argument_space();
                self.append(&source[range.clone()]);
            } else if source.as_bytes().get(range.start) == Some(&b'{') {
                let body = &source[range.start + 1..range.end - 1];
                if call.base == "keys_define" && slot == 1 {
                    self.newline();
                    self.level += 1;
                    self.keys_group(body);
                    self.level -= 1;
                } else if call.base.starts_with("cs_")
                    && expl3::is_code_argument(call, slot)
                    && !source[finish..range.start].contains(['\n', '\r'])
                    && self.keep_definition_body(body)
                {
                    self.argument_space();
                    self.append(&source[range.clone()]);
                } else if expl3::is_code_argument(call, slot) {
                    self.level += 1;
                    let inline_open = self.body_opens_inline(
                        body,
                        &source[finish..range.start],
                        true,
                        false,
                        depth,
                    );
                    if inline_open {
                        self.argument_space();
                    }
                    self.group(body, true, false, depth, inline_open);
                    self.level -= 1;
                } else {
                    self.argument_space();
                    self.append_compact(&source[range.clone()]);
                }
            } else {
                self.argument_space();
                self.append(&source[range.clone()]);
            }
            finish = range.end;
        }
        // Keep a source-line comment attached to its statement. Moving
        // it to column zero would turn code comments into DTX prose on
        // the next pass and change their prefix again.
        let mut comment = finish;
        while matches!(source.as_bytes().get(comment), Some(b' ' | b'\t')) {
            comment += 1;
        }
        if source.as_bytes().get(comment) == Some(&b'%') {
            let end = source[comment..]
                .find('\n')
                .map_or(source.len(), |n| comment + n);
            self.append(" ");
            self.append(&source[comment..end]);
            finish = end + usize::from(end < source.len());
        }
        self.newline();
        call.end.max(finish)
    }

    fn expl3_group(&mut self, pending: &str, command: &str, opening: bool) {
        self.text(pending, true);
        if !opening && self.expl3_scope_depth > 0 {
            self.level = self.level.saturating_sub(1);
            self.expl3_scope_depth -= 1;
        }
        self.newline();
        self.append(command);
        self.newline();
        if opening {
            self.level += 1;
            self.expl3_scope_depth += 1;
        }
    }

    fn line_comment(&mut self, source: &str) -> usize {
        if !self.output.is_empty() && !self.output.ends_with(['\n', ' ']) {
            self.append(" ");
        }
        let end = source.find('\n').unwrap_or(source.len());
        self.append(&source[..end]);
        self.newline();
        end + usize::from(end < source.len())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The printer carries spacing and statement state through one body scan."
    )]
    fn body(&mut self, source: &str, expl3: bool, statements: bool, depth: usize) {
        if depth >= MAX_DEPTH {
            self.append(source);
            return;
        }
        // Every recursive body is a subslice of the same projected fragment.
        let offset = source.as_ptr() as usize - self.root.as_ptr() as usize;
        let mut cursor = 0;
        let mut text = 0;
        while cursor < source.len() {
            if !expl3 && statements && source.as_bytes()[cursor] == b'{' {
                cursor = syntax::balanced_end(source, cursor, b'{', b'}').unwrap_or(source.len());
                continue;
            }
            if source.as_bytes()[cursor] == b'%' {
                self.text(&source[text..cursor], expl3);
                cursor += self.line_comment(&source[cursor..]);
                text = cursor;
                continue;
            }
            let Some((name, end)) = syntax::command_at(source, cursor) else {
                cursor = source.ceil_char_boundary(cursor + 1);
                continue;
            };
            if expl3 && let Some((_, _, finish)) = expl3::document_header(source, name, end) {
                // The declaration target is a name, not an invocation.
                cursor = finish;
                continue;
            }
            let pending = &source[text..cursor];
            cursor = if !self.marker_prefix.is_empty()
                && name
                    .strip_prefix(self.marker_prefix)
                    .is_some_and(|suffix| suffix.starts_with("DISPLAY"))
            {
                self.text(pending, expl3);
                self.newline();
                let end = end + usize::from(source[end..].starts_with("{}")) * 2;
                self.append(&source[cursor..end]);
                self.newline();
                end
            } else if name == "begin"
                && let Some(next) =
                    self.algorithm_environment(source, pending, cursor, end, expl3, depth)
            {
                next
            } else if expl3
                && matches!(name, "group_begin:" | "group_end:")
                && self
                    .program
                    .nodes
                    .get(&(offset + cursor))
                    .is_some_and(|node| {
                        matches!(node.role, expl3::Role::GroupBegin | expl3::Role::GroupEnd)
                    })
            {
                self.expl3_group(pending, &source[cursor..end], name == "group_begin:");
                end
            } else if !expl3
                && let Some(consumed) = self.algorithm_statement(
                    &source[cursor..],
                    pending,
                    name,
                    end - cursor,
                    statements,
                    depth,
                )
            {
                cursor + consumed
            } else if expl3 && expl3::is_expl3_name(syntax::unstarred(name)) {
                let Some(node) = self.program.nodes.get(&(offset + cursor)) else {
                    cursor = end;
                    continue;
                };
                let end = end - (name.len() - syntax::unstarred(name).len());
                if node.end > offset + source.len() || node.end < offset + end {
                    cursor = end;
                    continue;
                }
                let Some(mut call) = node.call.clone() else {
                    if matches!(
                        node.role,
                        expl3::Role::Unknown | expl3::Role::Error | expl3::Role::Prefix
                    ) {
                        self.text(pending, true);
                        cursor = node.end - offset;
                        self.append(&source[text + pending.len()..cursor]);
                        text = cursor;
                    } else {
                        cursor = end;
                    }
                    continue;
                };
                call.end -= offset;
                for arg in &mut call.arguments {
                    arg.range = arg.range.start - offset..arg.range.end - offset;
                }
                self.text(pending, true);
                self.newline();
                self.append(&source[cursor..end]);
                if call.fixed_spelling
                    || call
                        .arguments
                        .iter()
                        .any(|a| a.kind == ArgumentKind::Delimited)
                    || node.meaning.issue.is_some()
                {
                    self.append(&source[end..call.end]);
                    if !source[call.end..]
                        .trim_start_matches([' ', '\t'])
                        .starts_with('%')
                    {
                        self.newline();
                    }
                    call.end
                } else {
                    self.expl3_arguments(source, &call, end, depth)
                }
            } else if name == ";" && statements {
                self.text(&source[text..end], expl3);
                let next = end
                    + source[end..]
                        .bytes()
                        .take_while(|byte| matches!(byte, b' ' | b'\t'))
                        .count();
                if source.as_bytes().get(next) != Some(&b'%') {
                    self.newline();
                }
                end
            } else {
                cursor = end;
                continue;
            };
            text = cursor;
        }
        self.text(&source[text..], expl3);
    }
}

pub(super) fn format(
    opaque: &Opaque,
    program: &expl3::Program<'_>,
    expl3: bool,
    width: usize,
    line_width: usize,
    body_style: CodeBodyStyle,
    algorithm_statements: bool,
) -> String {
    let mut printer = Printer {
        program,
        root: opaque.source(),
        output: String::new(),
        width,
        line_width,
        body_style,
        level: 0,
        expl3_scope_depth: 0,
        marker_prefix: opaque.marker_prefix.trim_start_matches('\\'),
        algorithm_statements,
        line_ending: if (expl3 || algorithm_statements) && opaque.source().contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        },
    };
    printer.body(opaque.source(), expl3, false, 0);
    printer.newline();
    printer.output
}
