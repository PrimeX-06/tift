//! `MakeIndex` style attribute layout and protection of quoted text.

use std::ops::Range;

use crate::edit_plan::EditPlan;
use crate::syntax::{self, FormatDirectiveState};
use crate::{CompiledConfig, Diagnostic, FormatError, FormatOutput, Severity};

#[derive(Default)]
struct Style {
    quoted: Vec<Range<usize>>,
    comments: Vec<Range<usize>>,
    directives: Vec<Range<usize>>,
    incomplete: Option<usize>,
}

fn quoted_end(source: &str, start: usize) -> Option<usize> {
    let mut chars = source[start + 1..].char_indices();
    if source.as_bytes()[start] == b'\'' {
        let (_, character) = chars.next()?;
        if character == '\\' {
            let mut escaped = chars.clone();
            escaped.next()?;
            if let Some((offset, '\'')) = escaped.next() {
                return Some(start + offset + 2);
            }
        }
        let (offset, close) = chars.next()?;
        return (close == '\'' && !matches!(character, '\r' | '\n')).then_some(start + offset + 2);
    }
    while let Some((offset, character)) = chars.next() {
        match character {
            '"' => return Some(start + offset + 2),
            '\\' => {
                chars.next()?;
            }
            _ => (),
        }
    }
    None
}

impl Style {
    fn scan(source: &str) -> Self {
        let mut style = Self::default();
        let mut state = FormatDirectiveState::default();
        let mut cursor = 0;
        let mut skip_directives = 0;
        while let Some(offset) = source[cursor..]
            .bytes()
            .position(|byte| !byte.is_ascii_whitespace())
        {
            let start = cursor + offset;
            if source.as_bytes()[start] == b'%' {
                cursor = syntax::line_end(source, start);
                let body = source[start..cursor].trim_end_matches(['\r', '\n']);
                style.comments.push(start..start + body.len());
                if start >= skip_directives {
                    skip_directives = state.observe(source, start, cursor, &mut style.directives);
                }
            } else if !matches!(source.as_bytes()[start], b'"' | b'\'') {
                cursor = source[start..]
                    .bytes()
                    .position(|byte| byte.is_ascii_whitespace() || byte == b'%')
                    .map_or(source.len(), |offset| start + offset);
            } else if let Some(end) = quoted_end(source, start) {
                style.quoted.push(start..end);
                cursor = end;
            } else if state.is_disabled() || start < skip_directives {
                cursor = syntax::line_end(source, start);
            } else {
                style.quoted.push(start..source.len());
                style.incomplete = Some(start);
                break;
            }
        }
        state.finish(source.len(), &mut style.directives);
        style.directives = crate::code_layout::merged(style.directives);
        style
    }

    fn field<'a>(&self, source: &'a str, line: &'a str, start: usize) -> Option<Field<'a>> {
        let body = line.trim_end_matches(['\r', '\n']);
        let trimmed = body.trim_start_matches([' ', '\t']);
        let margin = &body[..body.len() - trimmed.len()];
        let key = &trimmed[..trimmed.find([' ', '\t'])?];
        if key.len() > 256
            || !key.as_bytes().first()?.is_ascii_alphabetic()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || syntax::is_protected(start + margin.len(), &self.quoted)
            || syntax::overlaps(&(start..start + line.len()), &self.directives)
        {
            return None;
        }
        let value = trimmed[key.len()..].trim_start_matches([' ', '\t']);
        let at = start + body.len() - value.len();
        let tail = if value.starts_with(['"', '\'']) {
            let quote = self
                .quoted
                .get(self.quoted.partition_point(|span| span.start < at))?;
            if quote.start != at {
                return None;
            }
            source.get(quote.end..start + body.len())?
        } else {
            let digits = value.strip_prefix(['-', '+']).unwrap_or(value);
            let end = digits.bytes().take_while(u8::is_ascii_digit).count();
            if end == 0 {
                return None;
            }
            &digits[end..]
        }
        .trim_start_matches([' ', '\t']);
        if !tail.is_empty() && !tail.starts_with('%') {
            return None;
        }
        Some(Field {
            margin,
            key,
            gap: start + margin.len() + key.len()..at,
        })
    }
}

/// Locate directive-protected bytes. Multiline and unfinished quoted attributes
/// also need protection even when ordinary literals and comments are excluded.
#[must_use]
pub fn protected_ranges(source: &str, include_literals: bool) -> Vec<Range<usize>> {
    let style = Style::scan(source);
    let mut ranges = style.directives;
    if include_literals {
        ranges.extend(style.quoted);
        ranges.extend(style.comments);
    } else {
        for span in style.quoted {
            let end = if style.incomplete == Some(span.start) {
                span.end
            } else {
                span.end - 1
            };
            if source[span.clone()].contains('\n') || style.incomplete == Some(span.start) {
                ranges.push(span.start..end);
            }
        }
    }
    crate::code_layout::merged(ranges)
}

struct Field<'source> {
    margin: &'source str,
    key: &'source str,
    gap: Range<usize>,
}

/// Align adjacent attributes with the same margin, preserving incomplete input
/// with a diagnostic at the opening quote.
///
/// # Errors
/// Returns an error if attribute alignment edits cannot be applied.
pub fn format_style(source: &str, config: &CompiledConfig) -> Result<FormatOutput, FormatError> {
    let style = Style::scan(source);
    if let Some(start) = style.incomplete {
        return Ok(FormatOutput {
            text: source.to_owned(),
            diagnostics: vec![Diagnostic {
                severity: Severity::Error,
                span: start..start + 1,
                message: "MakeIndex style: incomplete quoted attribute".into(),
            }],
        });
    }
    let mut edits = EditPlan::new();
    if config.config.alignment.enabled {
        let mut group: Vec<Field<'_>> = Vec::new();
        let mut align = |fields: &mut Vec<Field<'_>>| {
            let width = fields
                .iter()
                .map(|field| field.key.len())
                .max()
                .unwrap_or(0);
            for field in fields.drain(..) {
                let padding = " ".repeat(width + 1 - field.key.len());
                if source[field.gap.clone()] != padding {
                    edits.replace(field.gap, padding);
                }
            }
        };
        let mut start = 0;
        for line in source.split_inclusive('\n') {
            let field = style.field(source, line, start);
            if group
                .last()
                .is_some_and(|last| Some(last.margin) != field.as_ref().map(|next| next.margin))
            {
                align(&mut group);
            }
            group.extend(field);
            start += line.len();
        }
        align(&mut group);
    }
    Ok(FormatOutput {
        text: edits.apply_ordered(source)?,
        diagnostics: Vec::new(),
    })
}
