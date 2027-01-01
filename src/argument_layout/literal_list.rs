//! Layout of literal, one-line key lists. Each row keeps the original spelling
//! and its prospective line boundaries until the width of the common axis is known.

use super::{Settings, boundary, column};
use crate::CompiledConfig;
use std::ops::Range;

#[derive(Clone, Copy)]
pub(super) enum Layout<'a> {
    Argument(&'a Settings),
    Declaration { listings: bool },
}

struct Entry<'a> {
    spelling: &'a str,
    key: &'a str,
    value: &'a str,
    equal: usize,
    separated: bool,
    break_value: bool,
}

impl Entry<'_> {
    const fn value_has_space(&self) -> bool {
        self.spelling.len() - self.value.len() > self.equal + 1
    }

    fn write_head(&self, output: &mut String, target: Option<usize>, tab: usize) {
        if let Some(target) = target {
            output.push_str(self.key);
            output.extend(std::iter::repeat_n(' ', target - column(self.key, tab) + 1));
            output.push('=');
            if !self.break_value {
                output.push(' ');
            }
        } else if self.break_value {
            output.push_str(&self.spelling[..=self.equal]);
        } else {
            output.push_str(self.spelling);
            return;
        }
        if !self.break_value {
            output.push_str(self.value);
        }
    }
}

/// Ordinary literal braces shield nested commas and equals. Reject other
/// readers before publishing a layout, so their generated text still goes
/// through the full protection and alignment passes.
fn entries(body: &str) -> Option<Vec<Entry<'_>>> {
    let mut entries = Vec::new();
    let mut start = 0;
    let mut equal = None;
    let mut depth = 0usize;
    for (at, byte) in body
        .bytes()
        .enumerate()
        .chain(std::iter::once((body.len(), b',')))
    {
        match byte {
            b'{' => depth += 1,
            b'}' => depth = depth.checked_sub(1)?,
            b'=' if depth == 0 && equal.is_none() => equal = Some(at),
            b',' if depth == 0 => {
                let equal = equal.take()?;
                let end = at + usize::from(at < body.len());
                let raw = &body[start..end];
                let spelling = raw.trim_matches([' ', '\t']);
                let key_start = start + raw.len() - raw.trim_start_matches([' ', '\t']).len();
                let key = body[key_start..equal].trim_end_matches([' ', '\t']);
                let value = spelling[equal - key_start + 1..].trim_start_matches([' ', '\t']);
                if key.is_empty() || key.contains(['{', '}']) || value.is_empty() || value == "," {
                    return None;
                }
                entries.push(Entry {
                    spelling,
                    key,
                    value,
                    equal: equal - key_start,
                    separated: key_start != start,
                    break_value: false,
                });
                start = end;
            }
            b'=' | b',' | b' ' | b'\t' | b'/' | b'.' | b':' | b'_' | b'-' | b'+' | b'*' => (),
            b if b.is_ascii_alphanumeric() => (),
            _ => return None,
        }
    }
    (depth == 0 && entries.len() >= 2).then_some(entries)
}

pub(super) fn render(
    source: &str,
    group: &Range<usize>,
    config: &CompiledConfig,
    newline: &str,
    layout: Layout<'_>,
) -> Option<String> {
    if !config.config.syntax.entry_short_verbs.is_empty()
        || config
            .config
            .syntax
            .special
            .iter()
            .any(|rule| rule.verbatim)
    {
        return None;
    }
    let body = &source[group.start + 1..group.end - 1];
    let mut rows = entries(body)?;
    let before = &source[crate::syntax::line_start(source, group.start)..group.start];
    let base = &before[..before.len() - before.trim_start_matches([' ', '\t']).len()];
    let bracket = source.as_bytes()[group.start] == b'[';
    let unit = config.config.indent.unit(
        if bracket {
            "optional-argument"
        } else {
            "mandatory-argument"
        },
        "argument",
    );
    if !unit.bytes().all(|b| matches!(b, b' ' | b'\t')) {
        return None;
    }
    let inner = format!("{base}{unit}");
    let tab = config.config.indent.width;
    let mut line = String::new();
    let (width, close_space) = match layout {
        Layout::Argument(settings) => {
            if settings.equals {
                for row in &mut rows {
                    row.break_value = settings.mode
                        == crate::argument_layout::ArgumentsMode::Expand
                        || settings.width.is_some_and(|width| {
                            line.clear();
                            line.push_str(&inner);
                            line.push_str(row.spelling);
                            column(&line, tab) > width
                        });
                }
            }
            (settings.width, body.ends_with([' ', '\t']))
        }
        Layout::Declaration { listings } => {
            for row in &mut rows {
                if !row.key.bytes().all(|b| b.is_ascii_alphabetic())
                    || listings && !super::declaration_lists::simple_listing_option(row.key)
                {
                    return None;
                }
                row.separated = true;
            }
            (Some(config.config.layout.columns), true)
        }
    };
    let target = rows
        .iter()
        .map(|row| column(row.key, tab))
        .max()
        .filter(|&target| {
            target <= 4096
                && width.is_none_or(|width| {
                    rows.iter().enumerate().all(|(index, row)| {
                        line.clear();
                        line.push_str(&inner);
                        row.write_head(&mut line, Some(target), tab);
                        let space = if row.break_value {
                            row.value_has_space()
                        } else {
                            rows.get(index + 1)
                                .map_or(close_space, |next| next.separated)
                        };
                        column(&line, tab) + usize::from(!space) <= width
                    })
                })
        });
    let mut output = String::with_capacity(group.len());
    output.push(if bracket { '[' } else { '{' });
    for row in rows {
        boundary(&mut output, row.separated, newline, &inner);
        row.write_head(&mut output, target, tab);
        if row.break_value {
            boundary(&mut output, row.value_has_space(), newline, &inner);
            output.push_str(row.value);
        }
    }
    boundary(&mut output, close_space, newline, base);
    output.push(if bracket { ']' } else { '}' });
    Some(output)
}
