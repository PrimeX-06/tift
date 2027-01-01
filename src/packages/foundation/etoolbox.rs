//! Layout of statically parsed etoolbox boolean expressions.

use crate::edit_plan::RuleEdits;
use crate::parse_context::ParseContext;
use crate::source_model::RuleOrigin;
use crate::{CompiledConfig, FormatError, syntax};
use unicode_width::UnicodeWidthStr;

#[expect(
    clippy::too_many_lines,
    reason = "The etoolbox expression scanner preserves nested boolean operands while rewriting only literal top-level separators."
)]
pub fn expression_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<RuleEdits, FormatError> {
    let mut edits = RuleEdits::default();
    if !config.config.breaks.enabled
        || config.config.arguments.mode == crate::argument_layout::ArgumentsMode::Preserve
    {
        return Ok(edits);
    }
    if !config.config.syntax.entry_short_verbs.is_empty()
        || config
            .config
            .syntax
            .special
            .iter()
            .any(|rule| rule.verbatim)
    {
        return Ok(edits);
    }
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    if analysis.has_translation_risk() {
        return Ok(edits);
    }
    for token in parsed.tokens.as_deref().expect("etoolbox tokens") {
        if token.kind != syntax::TokenKind::Command {
            continue;
        }
        let Some((name, end)) = syntax::command_at(source, token.span.start) else {
            continue;
        };
        if name != "ifboolexpr"
            || syntax::is_protected(token.span.start, &parsed.protected)
            || analysis.declared_commands().contains(name)
            || config.config.syntax.commands.contains_key(name)
            || config.config.arguments.rules.contains_key(name)
            || config.config.breaks.rules.contains_key(name)
            || config
                .config
                .protect
                .commands
                .iter()
                .any(|command| command == name)
            || !analysis
                .model()
                .invocation_context_at(token.span.start)
                .has_package("etoolbox")
            || analysis
                .model()
                .invocation_rule(token.span.start)
                .is_some_and(|rule| rule.origin != RuleOrigin::Builtin)
        {
            continue;
        }
        let arguments = crate::layout::signature_argument_ranges(
            source,
            end..source.len(),
            std::iter::repeat_n(b'm', 3),
        );
        if arguments.len() != 3
            || arguments
                .iter()
                .any(|arg| source.as_bytes()[arg.start] != b'{')
        {
            continue;
        }
        let expression = &arguments[0];
        let body = &source[expression.start + 1..expression.end - 1];
        let base = &source[syntax::line_start(source, token.span.start)..token.span.start];
        let call = token.span.start..arguments[2].end;
        if !base.trim_matches([' ', '\t']).is_empty()
            || parsed.protected.iter().any(|range| {
                range.start < call.end
                    && call.start < range.end
                    && !(range.start >= end && range.end <= expression.end)
            })
            || body.contains(['%', '#', '^'])
        {
            continue;
        }
        let mut parser = BooleanExpression {
            text: body,
            cursor: 0,
            breaks: Vec::new(),
        };
        if parser.expression(0).is_none() || parser.cursor != body.len() || parser.breaks.is_empty()
        {
            continue;
        }
        edits
            .reads
            .push(syntax::line_start(source, token.span.start)..call.end);
        if config.config.arguments.mode != crate::argument_layout::ArgumentsMode::Expand
            && source[syntax::line_start(source, token.span.start)..call.end]
                .lines()
                .all(|line| {
                    display_width(line, config.config.indent.width) <= config.config.layout.columns
                })
        {
            continue;
        }
        let newline = if source.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let unit = config.config.indent.unit("mandatory-argument", name);
        if config.config.indent.maximum.is_some_and(|maximum| {
            display_width(&format!("{base}{unit}"), config.config.indent.width) > maximum
        }) {
            continue;
        }
        let mut rendered = String::new();
        let operators: Vec<_> = parser
            .breaks
            .iter()
            .map(|gap| {
                let mut start = gap.start;
                while start > 0 && body.as_bytes()[start - 1].is_ascii_alphabetic() {
                    start -= 1;
                }
                (start, gap.start, gap.end)
            })
            .collect();
        rendered.push_str(newline);
        rendered.push_str(base);
        rendered.push_str(&unit);
        rendered.push_str(body[..operators[0].0].trim());
        for (index, &(start, end, next)) in operators.iter().enumerate() {
            let atom_end = operators.get(index + 1).map_or(body.len(), |op| op.0);
            let atom = body[next..atom_end].trim();
            rendered.push_str(newline);
            rendered.push_str(base);
            rendered.push_str(&unit);
            rendered.push_str(&body[start..end]);
            if atom.starts_with("not ") || atom.starts_with("not\n") {
                rendered.push(' ');
            } else {
                rendered.push_str(newline);
                rendered.push_str(base);
                rendered.push_str(&unit);
            }
            rendered.push_str(atom);
        }
        rendered.push_str(newline);
        rendered.push_str(base);
        if rendered != body {
            edits
                .edits
                .replace(expression.start + 1..expression.end - 1, rendered);
        }
    }
    Ok(edits)
}

fn display_width(line: &str, tab_width: usize) -> usize {
    line.split('\t')
        .enumerate()
        .fold(0, |column, (index, part)| {
            let column = if index == 0 {
                column
            } else {
                column + tab_width - column % tab_width
            };
            column + UnicodeWidthStr::width(part)
        })
}

struct BooleanExpression<'a> {
    text: &'a str,
    cursor: usize,
    breaks: Vec<std::ops::Range<usize>>,
}

impl BooleanExpression<'_> {
    fn spaces(&mut self) {
        while self
            .text
            .as_bytes()
            .get(self.cursor)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.cursor += 1;
        }
    }

    fn word(&mut self) -> &str {
        let start = self.cursor;
        while self
            .text
            .as_bytes()
            .get(self.cursor)
            .is_some_and(u8::is_ascii_alphabetic)
        {
            self.cursor += 1;
        }
        &self.text[start..self.cursor]
    }

    fn expression(&mut self, depth: usize) -> Option<()> {
        if depth > 64 {
            return None;
        }
        self.atom(depth)?;
        loop {
            self.spaces();
            if self.cursor == self.text.len() || self.text.as_bytes()[self.cursor] == b')' {
                return Some(());
            }
            if !matches!(self.word(), "and" | "or") {
                return None;
            }
            let gap = self.cursor;
            self.spaces();
            if gap == self.cursor {
                return None;
            }
            if depth == 0 {
                self.breaks.push(gap..self.cursor);
            }
            self.atom(depth)?;
        }
    }

    fn atom(&mut self, depth: usize) -> Option<()> {
        self.spaces();
        loop {
            if self.text.as_bytes().get(self.cursor) == Some(&b'(') {
                self.cursor += 1;
                self.expression(depth + 1)?;
                if self.text.as_bytes().get(self.cursor) != Some(&b')') {
                    return None;
                }
                self.cursor += 1;
                return Some(());
            }
            let kind = self.word();
            let name = matches!(kind, "bool" | "togl");
            let negative = kind == "not";
            if !negative && !name && kind != "test" {
                return None;
            }
            let after_word = self.cursor;
            self.spaces();
            if negative {
                if self.cursor == after_word {
                    return None;
                }
                continue;
            }
            let start = self.cursor;
            let end = syntax::balanced_end(self.text, start, b'{', b'}')?;
            let value = &self.text[start + 1..end - 1];
            if value.is_empty()
                || (name
                    && !value.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'@')
                    }))
            {
                return None;
            }
            self.cursor = end;
            return Some(());
        }
    }
}
