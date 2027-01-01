//! Locate trailing equation annotations and align them across a section.

use super::{AlignmentConfig, MeasuredRow, Width};
use crate::syntax;
use std::borrow::Cow;
use std::ops::Range;

pub(super) const ADDITIONAL_ENVIRONMENTS: &[&str] =
    &["gather", "gather*", "IEEEeqnarray", "IEEEeqnarray*"];

pub(super) fn environment(name: &str) -> bool {
    matches!(
        name.trim_end_matches('*'),
        "align" | "alignat" | "xalignat" | "flalign" | "gather" | "eqnarray" | "IEEEeqnarray"
    )
}

pub(super) fn supports_header(name: &str, header: &str) -> bool {
    if name == "empheq" {
        return super::column_spec::empheq_environment(header).is_some_and(|s| {
            matches!(
                s.trim_end_matches('*'),
                "align" | "alignat" | "gather" | "flalign"
            )
        });
    }
    if name.trim_end_matches('*') == "IEEEeqnarray" {
        // IEEE also permits text columns and arbitrary user-defined templates.
        // Only its standard math columns discard inserted source spaces.
        return super::column_spec::equation_header_argument(header)
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b"lcrLCR".contains(&b)));
    }
    environment(name)
}

pub fn flush_markers_enabled(
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    config: &crate::CompiledConfig,
    at: usize,
) -> bool {
    let settings = &config.config;
    analysis
        .model()
        .invocation_context_at(at)
        .has_package("mathtools")
        && !analysis.has_translation_risk()
        && !analysis
            .model()
            .conditionals()
            .iter()
            .any(|branch| branch.span.contains(&at))
        && ["MTFlushSpaceAbove", "MTFlushSpaceBelow", "vdotswithin"]
            .iter()
            .all(|&name| {
                !analysis.declared_commands().contains(name)
                    && !settings.syntax.commands.contains_key(name)
                    && !settings.breaks.rules.contains_key(name)
                    && !settings.protect.commands.iter().any(|cmd| cmd == name)
            })
}

// Both markers supply a row break. Recognize only a literal dotted row between them.
fn flush_pair(source: &str, name: &str, after: usize) -> Option<usize> {
    let above = r"\MTFlushSpaceAbove";
    let start = if name == "MTFlushSpaceAbove" {
        after
    } else {
        let opening = source[..after].rfind(above)?;
        if source[syntax::line_start(source, opening)..opening].contains('%') {
            return None;
        }
        opening + above.len()
    };
    let mut rest = source[start..].trim_start();
    let mut dotted = false;
    loop {
        if let Some(tail) = rest.strip_prefix('&') {
            rest = tail.trim_start();
            continue;
        }
        let (command, end) = syntax::command_at(rest, 0)?;
        if command == "MTFlushSpaceBelow" && dotted {
            return (name == "MTFlushSpaceAbove" || source.len() - rest.len() + end == after)
                .then_some(after);
        }
        if command != "vdotswithin" {
            return None;
        }
        let arg = rest[end..].trim_start();
        let close = syntax::balanced_end(arg, 0, b'{', b'}')?;
        if arg[..close].contains(['%', '#', '\\']) {
            return None;
        }
        dotted = true;
        rest = arg[close..].trim_start();
    }
}

pub fn equation_separator_end(source: &str, name: &str, after: usize) -> Option<usize> {
    match name {
        "MTFlushSpaceAbove" | "MTFlushSpaceBelow" => flush_pair(source, name, after),
        "ArrowBetweenLines" | "ArrowBetweenLines*" => {
            syntax::arguments::signature_end(source, after, "o")
        }
        "intertext" | "shortintertext" | "shortvdotswithin" | "shortvdotswithin*" => {
            let group = crate::trivia::skip(source, after);
            syntax::balanced_end(source, group, b'{', b'}')
        }
        _ => None,
    }
}

pub(super) fn separator_line_end(
    source: &str,
    start: usize,
    end: usize,
    enabled: impl Fn(&str) -> bool,
) -> Option<usize> {
    let (name, after) = syntax::command_at(source, start)?;
    if !enabled(syntax::unstarred(name)) {
        return None;
    }
    let close = equation_separator_end(&source[..end], name, after)?;
    let line_end = super::line_end(source, close, end);
    let tail = source[close..line_end].trim();
    (tail.is_empty() || tail.starts_with('%')).then_some(line_end)
}

#[derive(Clone, Copy)]
pub(super) struct Layout<'opaque> {
    limit: usize,
    opaque: &'opaque [Range<usize>],
    enabled: [bool; 5],
}

const COMMANDS: [&str; 5] = ["label", "tag", "tag*", "notag", "nonumber"];

#[derive(Clone, Copy)]
pub(super) struct Annotation<'source> {
    pub(super) text: &'source str,
    second: Option<usize>,
}

pub fn annotation_name(text: &str) -> Option<&str> {
    syntax::command_at(text, 0)
        .map(|(name, _)| name)
        .filter(|name| COMMANDS.contains(name))
}

fn may_contain_annotation(text: &str) -> bool {
    [r"\label", r"\tag", r"\notag", r"\nonumber"]
        .iter()
        .any(|&prefix| text.contains(prefix))
}

impl<'opaque> Layout<'opaque> {
    pub(super) fn new(
        body: &str,
        limit: usize,
        opaque: &'opaque [Range<usize>],
        overridden: impl Fn(&str) -> bool,
    ) -> Option<Self> {
        if !may_contain_annotation(body) {
            return None;
        }
        let enabled =
            COMMANDS.map(|name| !overridden(name) && (name != "tag*" || !overridden("tag")));
        enabled.iter().any(|&allowed| allowed).then_some(Self {
            limit,
            opaque,
            enabled,
        })
    }

    pub(super) fn extract<'a>(
        self,
        rows: &mut [MeasuredRow<'a, '_>],
        source: &'a str,
        width: Width,
    ) -> Option<Labels<'a>> {
        let mut found = false;
        for row in rows
            .iter_mut()
            .filter(|r| r.eligible() && r.starts_physical_line && !r.folded)
        {
            if row.cells.iter().any(|c| c.text.contains('\n')) {
                continue;
            }
            let Some(cell) = row.cells.last_mut() else {
                continue;
            };
            let text = cell.text.as_ref();
            if !may_contain_annotation(text) {
                continue;
            }
            let raw = &source[cell.source.clone()];
            if matches!(cell.text, Cow::Owned(_)) && syntax::overlaps(&cell.source, self.opaque) {
                continue;
            }
            let offset = cell.source.start + raw.len()
                - raw.trim_start_matches([' ', '\t', '\r', '\n']).len();
            if let Some((start, second)) =
                trailing_annotations(text, offset, self.opaque, self.enabled)
            {
                let formula = super::trim_cell_end(&text[..start]);
                if formula.is_empty() && row.delimiters.is_empty() {
                    continue;
                }
                let label = raw
                    .trim_end()
                    .strip_suffix(&text[start..])
                    .map(|prefix| &raw[prefix.len()..raw.trim_end().len()]);
                let Some(label) = label else { continue };
                row.equation_label = Some(Annotation {
                    text: label,
                    second: second.map(|pos| pos - start),
                });
                cell.width = super::measure_width(formula, width);
                let end = formula.len();
                match &mut cell.text {
                    Cow::Borrowed(value) => *value = &value[..end],
                    Cow::Owned(value) => value.truncate(end),
                }
                found = true;
            }
        }
        found.then_some(Labels {
            lines: Vec::new(),
            limit: self.limit,
        })
    }
}

// Consume whole control sequences and groups so a label in an argument or an
// escaped backslash cannot be mistaken for the outer equation label.
fn trailing_annotations(
    text: &str,
    offset: usize,
    opaque: &[Range<usize>],
    enabled: [bool; 5],
) -> Option<(usize, Option<usize>)> {
    let mut pos = 0;
    let mut start = None;
    let mut second = None;
    let mut numbered = false;
    let mut labeled = false;
    let mut spans = opaque[opaque.partition_point(|r| r.end <= offset)..]
        .iter()
        .peekable();
    while pos < text.len() {
        while spans.next_if(|r| r.end <= offset + pos).is_some() {}
        if let Some(span) = spans.next_if(|r| r.start <= offset + pos) {
            if start.is_some() {
                return None;
            }
            pos = span.end - offset;
            continue;
        }
        match text.as_bytes()[pos] {
            b'{' if start.is_none() => pos = syntax::balanced_end(text, pos, b'{', b'}')?,
            b'\\' => {
                let (name, end) = syntax::command_at(text, pos)?;
                if let Some(index) = COMMANDS.iter().position(|&command| command == name) {
                    let seen = if name == "label" {
                        &mut labeled
                    } else {
                        &mut numbered
                    };
                    if !enabled[index] || *seen {
                        return None;
                    }
                    *seen = true;
                    if start.is_some() {
                        second = Some(pos);
                    } else {
                        start = Some(pos);
                    }
                    pos = if matches!(name, "label" | "tag" | "tag*") {
                        let group = crate::trivia::skip(text, end);
                        syntax::balanced_end(text, group, b'{', b'}')?
                    } else {
                        end
                    };
                } else if start.is_some() {
                    return None;
                } else {
                    pos = end;
                }
            }
            b' ' | b'\t' => pos += 1,
            b'%' | b'}' => return None,
            _ if start.is_some() => return None,
            _ => pos += text[pos..].chars().next()?.len_utf8(),
        }
    }
    Some((start?, second))
}

struct Line<'source> {
    indent: usize,
    gap: Range<usize>,
    column: usize,
    label: Option<Annotation<'source>>,
    padding: usize,
    label_width: usize,
    align_break: bool,
    has_break: bool,
    break_width: usize,
}

pub(super) struct Labels<'source> {
    lines: Vec<Line<'source>>,
    limit: usize,
}

impl<'source> Labels<'source> {
    pub(super) fn record(
        &mut self,
        output: &str,
        end: usize,
        row: &MeasuredRow<'source, '_>,
        align_break: bool,
        settings: &AlignmentConfig,
        tab_width: usize,
    ) {
        if !row.starts_physical_line || (row.equation_label.is_none() && !align_break) {
            return;
        }
        let line = output[..end].rsplit('\n').next().unwrap_or("");
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        let column = super::trailing_indent_width(&line[..indent], tab_width)
            + super::measure_width(&line[indent..], settings.width);
        self.lines.push(Line {
            indent: super::trailing_indent_width(&row.prefix, tab_width),
            gap: end..output.len(),
            column,
            label: row.equation_label,
            padding: 0,
            label_width: row
                .equation_label
                .map_or(0, |s| super::measure_width(s.text, settings.width)),
            align_break,
            has_break: row.has_row_break(),
            break_width: super::measure_width(&row.suffix[..row.terminator_length], settings.width),
        });
    }

    // Opposite command orders have separate targets. A lone pair keeps its original gap.
    fn align_pairs(&mut self, settings: &AlignmentConfig) {
        let mut targets = [(0, 0); 2];
        let mut pairs = Vec::new();
        for line in &mut self.lines {
            let Some(Annotation {
                text,
                second: Some(at),
            }) = line.label
            else {
                continue;
            };
            let first = super::measure_width(text[..at].trim_end(), settings.width);
            let second = super::measure_width(&text[at..], settings.width);
            let tail = if line.has_break {
                settings.spaces_before_row_break + line.break_width
            } else {
                0
            };
            let fixed = line.column + 1 + second + tail;
            if fixed + first + 1 > self.limit {
                continue;
            }
            let order = usize::from(text.starts_with(r"\label"));
            let (count, target) = &mut targets[order];
            *count += 1;
            *target = (*target).max(first + 1);
            pairs.push((line, order, first, second, fixed));
        }
        for (line, order, first, second, fixed) in pairs {
            let (count, target) = targets[order];
            if count >= 2 && fixed + target <= self.limit {
                line.padding = target - first;
                line.label_width = target + second;
            }
        }
    }

    pub(super) fn write(
        mut self,
        output: &mut String,
        settings: &AlignmentConfig,
        newline: Option<&str>,
    ) {
        self.align_pairs(settings);
        let tail_width = |line: &Line<'_>| {
            line.label_width
                + if line.has_break {
                    settings.spaces_before_row_break + line.break_width
                } else {
                    0
                }
        };
        let label_column = self
            .lines
            .iter()
            .filter(|r| r.label.is_some() && r.column + 1 + tail_width(r) <= self.limit)
            .map(|r| r.column + 1)
            .max()
            .unwrap_or(0);
        let label_start = |r: &Line<'_>| {
            if label_column + tail_width(r) <= self.limit {
                label_column.max(r.column + 1)
            } else {
                r.column + 1
            }
        };
        let content_end = |r: &Line<'_>| {
            if r.label.is_some() {
                label_start(r) + r.label_width
            } else {
                r.column
            }
        };
        let natural_break = |r: &Line<'_>| content_end(r) + settings.spaces_before_row_break;
        let break_column = self
            .lines
            .iter()
            .filter(|r| r.align_break && natural_break(r) + r.break_width <= self.limit)
            .map(natural_break)
            .max()
            .unwrap_or(0);

        // Copy each piece of the rendered section once, including every
        // original terminator, modifier, comment and physical line ending.
        let Some(first) = self.lines.first() else {
            return;
        };
        let start = first.gap.start;
        let mut tail = String::with_capacity(output.len() - start);
        let mut pos = start;
        for line in &self.lines {
            tail.push_str(&output[pos..line.gap.start]);
            if let Some(label) = line.label {
                tail.extend(std::iter::repeat_n(' ', label_start(line) - line.column));
                if let Some(at) = label.second.filter(|_| line.padding > 0) {
                    tail.push_str(label.text[..at].trim_end());
                    tail.extend(std::iter::repeat_n(' ', line.padding));
                    tail.push_str(&label.text[at..]);
                } else {
                    tail.push_str(label.text);
                }
            }
            if line.has_break {
                let natural = natural_break(line);
                let target = if line.align_break && break_column + line.break_width <= self.limit {
                    break_column.max(natural)
                } else {
                    natural
                };
                if let Some(newline) = newline.filter(|_| {
                    content_end(line) <= self.limit && target + line.break_width > self.limit
                }) {
                    tail.push_str(newline);
                    tail.extend(std::iter::repeat_n(' ', line.indent));
                } else {
                    tail.extend(std::iter::repeat_n(' ', target - content_end(line)));
                }
            }
            pos = line.gap.end;
        }
        tail.push_str(&output[pos..]);
        output.truncate(start);
        output.push_str(&tail);
    }
}
