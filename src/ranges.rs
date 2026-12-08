//! Physical-line selections with complete-document formatting context.

use std::fmt;
use std::ops::{Index, Range};
use std::str::FromStr;
use std::time::Instant;

use similar::{Algorithm, DiffTag};

use crate::layout::StageTrace;
use crate::{CompiledConfig, Diagnostic, FileKind, FormatError, FormatOutput, Severity};

pub(crate) fn merge_ranges(ranges: &mut Vec<Range<usize>>) {
    ranges.sort_unstable_by_key(|range| range.start);
    ranges.dedup_by(|next, previous| {
        if next.start > previous.end {
            return false;
        }
        previous.end = previous.end.max(next.end);
        true
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Interval {
    start: usize,
    end: usize,
}

/// A selection of one-based physical source lines.
///
/// Comma-separated single lines and closed ranges are accepted, such as
/// `3,7-12,!9`. An exclusion-only selection addresses every other line.
/// Endpoints past the input's final line are harmless. Adjacent ranges merge;
/// reversed endpoints are normalized. Inserted output lines belong to the
/// preceding source line, or to the first source line at the start of a file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineRanges {
    included: Vec<Interval>,
    excluded: Vec<Interval>,
}

/// An invalid item or endpoint in a physical-line selection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LineRangeError(String);

impl LineRanges {
    /// Parses a one-based physical-line selection.
    ///
    /// # Errors
    /// Returns an error when an endpoint is zero or an item is malformed.
    pub fn parse(value: &str) -> Result<Self, LineRangeError> {
        value.parse()
    }

    /// Select new or replaced physical lines, ignoring checkout LF/CRLF conversion.
    /// Deletion-only edits select no line in the current document.
    #[must_use]
    pub fn changed_since(original: &str, current: &str) -> Self {
        fn lines(text: &str) -> Vec<(&str, bool)> {
            text.split_inclusive('\n')
                .map(|line| {
                    line.strip_suffix('\n').map_or((line, false), |body| {
                        (body.strip_suffix('\r').unwrap_or(body), true)
                    })
                })
                .collect()
        }
        let old = lines(original);
        let new = lines(current);
        let included = similar::capture_diff_slices(Algorithm::Myers, &old, &new)
            .into_iter()
            .filter_map(|op| {
                let (tag, _, range) = op.as_tag_tuple();
                (tag != DiffTag::Equal && !range.is_empty()).then(|| Interval {
                    start: range.start + 1,
                    end: range.end,
                })
            })
            .collect();
        Self {
            included,
            excluded: Vec::new(),
        }
    }

    /// Returns whether this one-based line is selected.
    #[must_use]
    pub fn contains(&self, line: usize) -> bool {
        line != 0
            && (self.included.is_empty() && !self.excluded.is_empty()
                || includes(&self.included, line))
            && !includes(&self.excluded, line)
    }

    fn selected(&self, source: &str) -> Vec<bool> {
        source
            .split_inclusive('\n')
            .enumerate()
            .map(|(index, _)| self.contains(index + 1))
            .collect()
    }
}

impl FromStr for LineRanges {
    type Err = LineRangeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut included = Vec::new();
        let mut excluded = Vec::new();
        for entry in value.split(',') {
            let entry = entry.trim();
            let (negated, range) = entry
                .strip_prefix('!')
                .map_or((false, entry), |range| (true, range.trim()));
            let mut parts = range.split('-');
            let first = endpoint(parts.next().unwrap_or_default(), entry)?;
            let last = parts
                .next()
                .map(|part| endpoint(part, entry))
                .transpose()?
                .unwrap_or(first);
            if parts.next().is_some() {
                return Err(LineRangeError(format!("invalid line range {entry:?}")));
            }
            let interval = Interval {
                start: first.min(last),
                end: first.max(last),
            };
            if negated {
                excluded.push(interval);
            } else {
                included.push(interval);
            }
        }
        normalize(&mut included);
        normalize(&mut excluded);
        Ok(Self { included, excluded })
    }
}

impl fmt::Display for LineRanges {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut first = true;
        for (negated, intervals) in [(false, &self.included), (true, &self.excluded)] {
            for interval in intervals {
                if !first {
                    formatter.write_str(",")?;
                }
                first = false;
                if negated {
                    formatter.write_str("!")?;
                }
                write!(formatter, "{}", interval.start)?;
                if interval.start != interval.end {
                    write!(formatter, "-{}", interval.end)?;
                }
            }
        }
        Ok(())
    }
}

fn endpoint(value: &str, entry: &str) -> Result<usize, LineRangeError> {
    let value = value.trim();
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| value.parse::<usize>().ok())
        .flatten()
        .filter(|line| *line != 0)
        .ok_or_else(|| {
            LineRangeError(format!(
                "invalid line range {entry:?}: endpoints must be positive integers"
            ))
        })
}

fn normalize(intervals: &mut Vec<Interval>) {
    intervals.sort_unstable_by_key(|interval| interval.start);
    let mut merged: Vec<Interval> = Vec::with_capacity(intervals.len());
    for interval in intervals.drain(..) {
        if let Some(previous) = merged.last_mut()
            && interval.start <= previous.end.saturating_add(1)
        {
            previous.end = previous.end.max(interval.end);
            continue;
        }
        merged.push(interval);
    }
    *intervals = merged;
}

fn includes(intervals: &[Interval], line: usize) -> bool {
    intervals
        .get(
            intervals
                .partition_point(|interval| interval.start <= line)
                .wrapping_sub(1),
        )
        .is_some_and(|interval| line <= interval.end)
}

/// Format selected lines using syntax and layout from the entire document.
///
/// Unselected input lines retain every byte. A transformation that joins or
/// redistributes text across the selection boundary is retained in its original
/// form and reported as a warning. Selecting its complete paragraph or block
/// permits that transformation.
///
/// # Errors
/// Returns a formatting error if parsing or applying configured edits fails.
pub fn format_ranges(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
    ranges: &LineRanges,
) -> Result<FormatOutput, FormatError> {
    format_ranges_with(source, kind, config, ranges, || {
        crate::format(source, kind, config)
    })
}

/// Format selected lines, sharing the complete snapshot when full layout is needed.
///
/// # Errors
/// Returns a formatting error if parsing or applying configured edits fails.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn format_ranges_shared(
    source: &std::sync::Arc<String>,
    kind: FileKind,
    config: &CompiledConfig,
    ranges: &LineRanges,
) -> Result<FormatOutput, FormatError> {
    format_ranges_with(source, kind, config, ranges, || {
        crate::layout::format_document_shared(source, kind, config)
    })
}

fn format_ranges_with(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
    ranges: &LineRanges,
    full: impl FnOnce() -> Result<FormatOutput, FormatError>,
) -> Result<FormatOutput, FormatError> {
    crate::format_error::recover(|| {
        let selected = ranges.selected(source);
        if let Some(output) = format_selected_lines(source, kind, config, &selected) {
            return Ok(output);
        }
        let formatted = full()?;
        Ok(restrict_formatted(source, formatted, ranges, kind, config))
    })?
}

/// Try a local edit. A full selection or a selection requiring document layout
/// returns `None`, so callers can reuse a complete-document formatting result.
///
/// # Errors
/// This fast path currently returns `Ok(None)` when a fragment cannot be formatted locally.
pub fn try_format_ranges(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
    ranges: &LineRanges,
) -> Result<Option<FormatOutput>, FormatError> {
    crate::format_error::recover(|| {
        format_selected_lines(source, kind, config, &ranges.selected(source))
    })
}

/// As [`format_ranges`], with full-context stage timing and a final range
/// filter.
///
/// # Errors
/// Returns a formatting error if parsing or applying configured edits fails.
pub fn format_ranges_traced(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
    ranges: &LineRanges,
) -> Result<(FormatOutput, Vec<StageTrace>), FormatError> {
    format_ranges_with_trace(source, kind, config, ranges, || {
        crate::layout::format_document_traced(source, kind, config)
    })
}

/// Trace a line selection over a complete shared snapshot.
///
/// # Errors
/// Returns a formatting error if parsing or applying configured edits fails.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn format_ranges_shared_traced(
    source: &std::sync::Arc<String>,
    kind: FileKind,
    config: &CompiledConfig,
    ranges: &LineRanges,
) -> Result<(FormatOutput, Vec<StageTrace>), FormatError> {
    format_ranges_with_trace(source, kind, config, ranges, || {
        crate::layout::format_document_shared_traced(source, kind, config)
    })
}

fn format_ranges_with_trace(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
    ranges: &LineRanges,
    full: impl FnOnce() -> Result<(FormatOutput, Vec<StageTrace>), FormatError>,
) -> Result<(FormatOutput, Vec<StageTrace>), FormatError> {
    crate::format_error::recover(|| {
        let selected = ranges.selected(source);
        let started = Instant::now();
        if let Some(output) = format_selected_lines(source, kind, config, &selected) {
            if !selected.contains(&true) {
                return Ok((output, Vec::new()));
            }
            let changed = output.text != source;
            let output_bytes = output.text.len();
            return Ok((
                output,
                vec![StageTrace {
                    name: "line-ranges",
                    changed,
                    input_bytes: source.len(),
                    output_bytes,
                    elapsed: started.elapsed(),
                }],
            ));
        }
        let (mut formatted, mut trace) = full()?;
        let started = Instant::now();
        let input_bytes = formatted.text.len();
        let realigned = refine_table_rows(source, &mut formatted, &selected, kind, config);
        let projected = project_selection(source, &mut formatted, ranges, &selected);
        let changed = realigned
            || projected
                .as_ref()
                .is_some_and(|text| text != &formatted.text);
        if let Some(text) = projected {
            formatted.text = text;
        }
        trace.push(StageTrace {
            name: "line-ranges",
            changed,
            input_bytes,
            output_bytes: formatted.text.len(),
            elapsed: started.elapsed(),
        });
        Ok((formatted, trace))
    })?
}

/// Restrict an already-formatted document to a physical-line selection.
///
/// This permits callers with their own tracing to reuse the complete-document
/// pass. Empty selections discard diagnostics. Range-boundary warnings use
/// byte offsets into `source`, including any UTF-8 BOM and CRLF endings.
pub fn restrict_output(source: &str, formatted: FormatOutput, ranges: &LineRanges) -> FormatOutput {
    let selected = ranges.selected(source);
    restrict_output_with_selection(source, formatted, ranges, &selected)
}

/// Project a cached full result with the same table settings as range formatting.
#[doc(hidden)]
pub fn restrict_formatted(
    source: &str,
    mut formatted: FormatOutput,
    ranges: &LineRanges,
    kind: FileKind,
    config: &CompiledConfig,
) -> FormatOutput {
    let selected = ranges.selected(source);
    refine_table_rows(source, &mut formatted, &selected, kind, config);
    restrict_output_with_selection(source, formatted, ranges, &selected)
}

fn refine_table_rows(
    source: &str,
    result: &mut FormatOutput,
    selected: &[bool],
    kind: FileKind,
    config: &CompiledConfig,
) -> bool {
    if kind != FileKind::Tex
        || !config.config.alignment.enabled
        || !source.contains('&')
        || !selected.contains(&true)
        || !selected.contains(&false)
        || !result.diagnostics.is_empty()
    {
        return false;
    }
    // Reapply row layout only when the projection retained physical line ownership.
    let mut checked = String::new();
    if append_selected_rows(&mut checked, source, &result.text, selected)
        && let Ok(std::borrow::Cow::Owned(local)) =
            crate::alignment::selected_table_rows(&result.text, config, selected)
    {
        let changed = local != result.text;
        result.text = local;
        return changed;
    }
    false
}

fn restrict_output_with_selection(
    source: &str,
    mut formatted: FormatOutput,
    ranges: &LineRanges,
    selected: &[bool],
) -> FormatOutput {
    if let Some(text) = project_selection(source, &mut formatted, ranges, selected) {
        formatted.text = text;
    }
    formatted
}

fn project_selection(
    source: &str,
    formatted: &mut FormatOutput,
    ranges: &LineRanges,
    selected: &[bool],
) -> Option<String> {
    if !selected.contains(&true) {
        formatted.diagnostics.clear();
        return (source != formatted.text).then(|| source.to_owned());
    }
    if selected.iter().all(|selected| *selected) || source == formatted.text {
        return None;
    }
    // Whitespace-normalized keys align indentation and cell-spacing edits even
    // when all neighboring source lines also change. Unicode spaces, comments,
    // escapes and control-space tokens retain their non-ASCII/token content.
    let old = LineKeys::new(source, selected.len());
    let output = formatted.text.as_bytes();
    let output_lines = memchr::memchr_iter(b'\n', output).count()
        + usize::from(output.last().is_some_and(|&byte| byte != b'\n'));
    let new = LineKeys::new(&formatted.text, output_lines);
    let mut projection = Projection {
        old: &old,
        new: &new,
        selected,
        selection: ranges,
        text: String::with_capacity(source.len().max(formatted.text.len())),
        diagnostics: &mut formatted.diagnostics,
    };
    for operation in similar::capture_diff(Algorithm::Myers, &old, 0..old.len(), &new, 0..new.len())
    {
        let (tag, old_range, new_range) = operation.as_tag_tuple();
        if tag == DiffTag::Equal {
            for (old_index, new_index) in old_range.zip(new_range) {
                projection.text.push_str(if selected[old_index] {
                    new.source_lines(new_index..new_index + 1)
                } else {
                    old.source_lines(old_index..old_index + 1)
                });
            }
        } else {
            projection.changed(old_range, new_range);
        }
    }
    Some(projection.text)
}

fn supports_local_formatting(source: &str, kind: FileKind, settings: &crate::Config) -> bool {
    kind == FileKind::Tex
        && settings.wrap.mode == "preserve"
        && !settings.whitespace.pangu
        && !settings.whitespace.normalize_punctuation
        && !settings.sentences.enabled
        && settings.replacements.is_empty()
        && settings.breaks.categories.is_empty()
        && settings.breaks.rules.is_empty()
        && settings.wrap.begin_pattern.is_none()
        && settings.wrap.end_before_pattern.is_none()
        && settings.wrap.follow_pattern.is_none()
        && settings.output.line_ending == crate::config::LineEnding::Preserve
        && settings.output.final_newline != crate::config::FinalNewline::Never
        && !source.starts_with('\u{feff}')
}

fn format_selected_lines(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
    selected: &[bool],
) -> Option<FormatOutput> {
    if !selected.contains(&true) {
        return Some(FormatOutput {
            text: source.into(),
            diagnostics: Vec::new(),
        });
    }
    if !selected.contains(&false) {
        return None;
    }
    let settings = &config.config;
    if !supports_local_formatting(source, kind, settings) {
        return None;
    }
    if source.starts_with(r"\documentclass") {
        return format_article_selection(source, config, selected);
    }
    let (window, first_line, crlf) =
        selection_window(source, selected, settings.whitespace.blank_lines.limit())?;
    if window.len() == source.len() {
        return None;
    }
    let prefix = &source[..window.start];
    let suffix = &source[window.end..];
    let blank = |line: &str| line.trim_matches([' ', '\t', '\r', '\n']).is_empty();
    if prefix.lines().next_back().is_some_and(|line| !blank(line))
        || suffix.lines().next().is_some_and(|line| !blank(line))
    {
        return None;
    }
    let fragment = &source[window];
    if crlf == Some(true)
        && !fragment.contains('\n')
        && settings.output.final_newline == crate::config::FinalNewline::Always
    {
        return None;
    }
    if !local_fragment(fragment, config) {
        return None;
    }
    let mut formatted = crate::format(fragment, kind, config).ok()?;
    refine_table_rows(
        fragment,
        &mut formatted,
        &selected[first_line..first_line + fragment.lines().count()],
        kind,
        config,
    );
    if !formatted.diagnostics.is_empty() {
        return None;
    }
    let mut output = String::with_capacity(source.len());
    output.push_str(prefix);
    if !append_selected_rows(
        &mut output,
        fragment,
        &formatted.text,
        &selected[first_line..],
    ) {
        return None;
    }
    output.push_str(suffix);
    Some(FormatOutput {
        text: output,
        diagnostics: Vec::new(),
    })
}

fn selection_window(
    source: &str,
    selected: &[bool],
    blank_limit: Option<usize>,
) -> Option<(Range<usize>, usize, Option<bool>)> {
    let mut window = None::<Range<usize>>;
    let mut first_line = 0;
    let mut offset = 0;
    let mut blanks = 0;
    let mut crlf = None;
    for (index, line) in source.split_inclusive('\n').enumerate() {
        let body = if let Some(body) = line.strip_suffix('\n') {
            let has_cr = body.ends_with('\r');
            if crlf.replace(has_cr).is_some_and(|ending| ending != has_cr) {
                return None;
            }
            body.strip_suffix('\r').unwrap_or(body)
        } else {
            line
        };
        if body.trim_matches([' ', '\t']).is_empty() {
            blanks += 1;
            if blank_limit.is_some_and(|limit| blanks > limit) {
                return None;
            }
        } else {
            blanks = 0;
        }
        let plain = plain_range_line(body);
        if !plain || selected[index] {
            let window = window.get_or_insert_with(|| {
                first_line = index;
                offset..offset
            });
            window.end = offset + line.len();
        }
        offset += line.len();
    }
    let window = window?;
    Some((window, first_line, crlf))
}

fn plain_range_line(line: &str) -> bool {
    line.chars()
        .all(|character| character.is_alphanumeric() || " \t.,!?;:'()-".contains(character))
}

fn append_selected_rows(
    output: &mut String,
    source: &str,
    formatted: &str,
    selected: &[bool],
) -> bool {
    let mut new_lines = formatted.split_inclusive('\n');
    let mut old_normalized = String::new();
    let mut new_normalized = String::new();
    for (old, &apply) in source.split_inclusive('\n').zip(selected) {
        let Some(new) = new_lines.next() else {
            return false;
        };
        if old != new {
            old_normalized.clear();
            new_normalized.clear();
            let old_key = line_key(old, 0, &mut old_normalized);
            let new_key = line_key(new, 0, &mut new_normalized);
            if old_key.text(old, &old_normalized) != new_key.text(new, &new_normalized) {
                return false;
            }
        }
        output.push_str(if apply { new } else { old });
    }
    new_lines.next().is_none()
}

fn format_article_selection(
    source: &str,
    config: &CompiledConfig,
    selected: &[bool],
) -> Option<FormatOutput> {
    let ending = if source.starts_with("\\documentclass{article}\r\n\\begin{document}\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let header = format!("\\documentclass{{article}}{ending}\\begin{{document}}{ending}");
    let rest = source.strip_prefix(&header)?;
    let footer = if rest.ends_with(ending) {
        format!("\\end{{document}}{ending}")
    } else {
        String::from(r"\end{document}")
    };
    let body = rest.strip_suffix(&footer)?;
    if !body.ends_with(ending) || !plain_environment_layout(config, "document") {
        return None;
    }
    let (window, first_line) = article_window(body, ending, selected, config)?;
    if window.len() == body.len() || !local_fragment(&body[window.clone()], config) {
        return None;
    }
    let fragment = &body[window.clone()];
    let reduced = [&header, fragment, &footer].concat();
    let mut formatted = crate::format(&reduced, FileKind::Tex, config).ok()?;
    if fragment.contains('&') {
        let mut reduced_selection = selected[..2].to_vec();
        reduced_selection
            .extend_from_slice(&selected[first_line..first_line + fragment.lines().count()]);
        reduced_selection.push(*selected.last()?);
        refine_table_rows(
            &reduced,
            &mut formatted,
            &reduced_selection,
            FileKind::Tex,
            config,
        );
    }
    if !formatted.diagnostics.is_empty() {
        return None;
    }
    let mut rows = formatted.text.split_inclusive('\n');
    let class_line = rows.next()?;
    let begin_line = rows.next()?;
    let end_line = rows.next_back()?;
    let formatted_body =
        &formatted.text[class_line.len() + begin_line.len()..formatted.text.len() - end_line.len()];
    let mut output = String::with_capacity(source.len());
    if !append_selected_rows(
        &mut output,
        &header,
        &formatted.text[..class_line.len() + begin_line.len()],
        &selected[..2],
    ) {
        return None;
    }
    output.push_str(&body[..window.start]);
    if !append_selected_rows(
        &mut output,
        fragment,
        formatted_body,
        &selected[first_line..],
    ) {
        return None;
    }
    output.push_str(&body[window.end..]);
    if !append_selected_rows(
        &mut output,
        &footer,
        end_line,
        &selected[selected.len() - 1..],
    ) {
        return None;
    }
    Some(FormatOutput {
        text: output,
        diagnostics: Vec::new(),
    })
}

fn plain_article_block(block: &str, config: &CompiledConfig) -> bool {
    let mut lines = block.lines();
    let Some(first) = lines.next() else {
        return true;
    };
    if first == r"\begin{quote}" && lines.next_back() == Some(r"\end{quote}") {
        if !plain_environment_layout(config, "quote") {
            return false;
        }
    } else if !plain_range_line(first) {
        return false;
    }
    lines.all(plain_range_line)
}

fn plain_environment_layout(config: &CompiledConfig, name: &str) -> bool {
    let settings = &config.config;
    !settings
        .alignment
        .environments
        .iter()
        .any(|value| value == name)
        && !settings.alignment.rules.contains_key(name)
        && settings
            .indent
            .unit("environment", name)
            .trim_matches([' ', '\t'])
            .is_empty()
        && settings.arguments.rules.is_empty()
        && !settings.arguments.commands.iter().any(|command| {
            matches!(command.as_str(), "begin" | "end")
                || command
                    .strip_prefix("begin{")
                    .and_then(|rest| rest.strip_suffix('}'))
                    == Some(name)
        })
}

fn local_fragment(fragment: &str, config: &CompiledConfig) -> bool {
    static SYNTAX: std::sync::LazyLock<crate::config::SyntaxConfig> =
        std::sync::LazyLock::new(Default::default);
    static PROTECT: std::sync::LazyLock<crate::config::ProtectConfig> =
        std::sync::LazyLock::new(Default::default);
    if config.config.syntax != *SYNTAX || config.config.protect != *PROTECT {
        return false;
    }
    let mut text = fragment;
    while let Some((plain, command)) = text.split_once('\\') {
        if plain.contains(['%', '^', '\u{feff}', '\0']) {
            return false;
        }
        if let Some(rest) = command.strip_prefix('\\') {
            text = rest;
        } else if let Some(rest) = command
            .strip_prefix("begin{")
            .or_else(|| command.strip_prefix("end{"))
        {
            let Some((name, rest)) = rest.split_once('}') else {
                return false;
            };
            if !matches!(
                name,
                "quote" | "quotation" | "center" | "equation" | "align" | "align*" | "tabular"
            ) {
                return false;
            }
            text = rest;
        } else {
            return false;
        }
    }
    !text.contains(['%', '^', '\u{feff}', '\0'])
}

enum KeyRange {
    Borrowed(Range<usize>),
    Normalized(Range<usize>),
}

impl KeyRange {
    fn text<'text>(&self, source: &'text str, normalized: &'text str) -> &'text str {
        match self {
            Self::Borrowed(range) => &source[range.clone()],
            Self::Normalized(range) => &normalized[range.clone()],
        }
    }
}

struct LineKeys<'source> {
    source: &'source str,
    normalized: String,
    lines: Vec<LineKey>,
}

struct LineKey {
    end: usize,
    key: KeyRange,
}

impl<'source> LineKeys<'source> {
    fn new(source: &'source str, capacity: usize) -> Self {
        let mut lines = Vec::with_capacity(capacity);
        let mut normalized = String::new();
        let mut offset = 0;
        for line in source.split_inclusive('\n') {
            let end = offset + line.len();
            let key = line_key(line, offset, &mut normalized);
            lines.push(LineKey { end, key });
            offset = end;
        }
        Self {
            source,
            normalized,
            lines,
        }
    }

    const fn len(&self) -> usize {
        self.lines.len()
    }

    fn span(&self, lines: Range<usize>) -> Range<usize> {
        let boundary = |index: usize| {
            if index == 0 {
                0
            } else {
                self.lines[index - 1].end
            }
        };
        boundary(lines.start)..boundary(lines.end)
    }

    fn source_lines(&self, lines: Range<usize>) -> &'source str {
        &self.source[self.span(lines)]
    }

    fn segments(&self, lines: Range<usize>) -> impl Iterator<Item = &[u8]> {
        lines
            .map(|index| self[index].as_bytes())
            .filter(|key| !key.is_empty())
    }
}

impl Index<usize> for LineKeys<'_> {
    type Output = str;

    fn index(&self, index: usize) -> &str {
        self.lines[index].key.text(self.source, &self.normalized)
    }
}

fn line_key(line: &str, offset: usize, normalized: &mut String) -> KeyRange {
    let line = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line);
    let mut body = line;
    let mut escaped = false;
    for (index, byte) in line.bytes().enumerate() {
        if byte == b'%' && !escaped {
            // A newly inserted empty end comment keeps a tight TeX boundary.
            // Comment-only lines retain their marker: they differ from blank
            // lines that produce paragraph tokens. Text comments and escaped
            // percent symbols remain part of the key.
            if line[index + 1..].trim_matches([' ', '\t']).is_empty()
                && !line[..index]
                    .chars()
                    .all(|character| matches!(character, ' ' | '\t' | '\u{feff}'))
            {
                body = &line[..index];
            }
            break;
        }
        escaped = byte == b'\\' && !escaped;
    }
    let normalized_start = normalized.len();
    let mut start = 0;
    let mut end = 0;
    escaped = false;
    for (index, character) in body.char_indices() {
        if escaped || !matches!(character, ' ' | '\t' | '\r' | '\n') {
            if index > end {
                normalized.push_str(&body[start..end]);
                start = index;
            }
            end = index + character.len_utf8();
        }
        escaped = character == '\\' && !escaped;
    }
    if normalized.len() == normalized_start {
        KeyRange::Borrowed(offset + start..offset + end)
    } else {
        normalized.push_str(&body[start..end]);
        KeyRange::Normalized(normalized_start..normalized.len())
    }
}

fn equal_segments<'old, 'new>(
    mut old: impl Iterator<Item = &'old [u8]>,
    mut new: impl Iterator<Item = &'new [u8]>,
) -> bool {
    let mut old_segment = old.next().unwrap_or_default();
    let mut new_segment = new.next().unwrap_or_default();
    while !old_segment.is_empty() && !new_segment.is_empty() {
        let length = old_segment.len().min(new_segment.len());
        if old_segment[..length] != new_segment[..length] {
            return false;
        }
        old_segment = &old_segment[length..];
        new_segment = &new_segment[length..];
        if old_segment.is_empty() {
            old_segment = old.next().unwrap_or_default();
        }
        if new_segment.is_empty() {
            new_segment = new.next().unwrap_or_default();
        }
    }
    old_segment.is_empty() && new_segment.is_empty()
}

struct Projection<'lines, 'diagnostics> {
    old: &'lines LineKeys<'lines>,
    new: &'lines LineKeys<'lines>,
    selected: &'lines [bool],
    selection: &'lines LineRanges,
    text: String,
    diagnostics: &'diagnostics mut Vec<Diagnostic>,
}

impl Projection<'_, '_> {
    fn changed(&mut self, old: Range<usize>, new: Range<usize>) {
        if old.is_empty() {
            let owner = old.start.saturating_sub(1);
            if self.selected.get(owner).is_some_and(|selected| *selected) {
                self.append_new(new);
            }
            return;
        }
        if self.selected[old.clone()].iter().all(|selected| *selected) {
            self.append_new(new);
            return;
        }
        if self.selected[old.clone()].iter().all(|selected| !selected) {
            self.append_old(old);
            return;
        }
        if !equal_segments(
            self.old.segments(old.clone()),
            self.new.segments(new.clone()),
        ) {
            self.preserve_boundary(
                old,
                "a transformation whose source and output content cannot be matched line by line",
            );
            return;
        }
        // Shared token boundaries divide a changed hunk into the smallest
        // complete source/output line groups. Split rows can be formatted
        // independently; joins spanning selected and unselected lines stay intact.
        let mut old_start = old.start;
        let mut new_start = new.start;
        while old_start < old.end && new_start < new.end {
            let mut old_end = old_start + 1;
            let mut new_end = new_start + 1;
            let mut old_bytes = self.old[old_start].len();
            let mut new_bytes = self.new[new_start].len();
            while old_bytes != new_bytes {
                if old_bytes < new_bytes && old_end < old.end {
                    old_bytes += self.old[old_end].len();
                    old_end += 1;
                } else if new_bytes < old_bytes && new_end < new.end {
                    new_bytes += self.new[new_end].len();
                    new_end += 1;
                } else {
                    self.preserve_boundary(
                        old_start..old.end,
                        "a transformation with no shared output line boundary",
                    );
                    return;
                }
            }
            self.atomic(old_start..old_end, new_start..new_end);
            old_start = old_end;
            new_start = new_end;
        }
        if old_start < old.end {
            // Equal concatenated contents imply these remaining lines are blank.
            for index in old_start..old.end {
                if !self.selected[index] {
                    self.text.push_str(self.old.source_lines(index..index + 1));
                }
            }
        }
        if new_start < new.end {
            self.changed(old.end..old.end, new_start..new.end);
        }
    }

    fn atomic(&mut self, old: Range<usize>, new: Range<usize>) {
        if self.selected[old.clone()].iter().all(|selected| *selected) {
            self.append_new(new);
        } else if self.selected[old.clone()].iter().all(|selected| !selected) {
            self.append_old(old);
        } else {
            self.preserve_boundary(
                old,
                "a transformation that redistributes content across source lines",
            );
        }
    }

    fn append_old(&mut self, lines: Range<usize>) {
        self.text.push_str(self.old.source_lines(lines));
    }

    fn append_new(&mut self, lines: Range<usize>) {
        self.text.push_str(self.new.source_lines(lines));
    }

    fn preserve_boundary(&mut self, lines: Range<usize>, reason: &str) {
        let span = self.old.span(lines.clone());
        let source_lines = display_line_range(lines.clone());
        let selected_lines =
            display_selected_lines(&self.selected[lines.clone()], lines.start, true);
        let unselected_lines =
            display_selected_lines(&self.selected[lines.clone()], lines.start, false);
        self.append_old(lines);
        self.diagnostics.push(Diagnostic {
            severity: Severity::Warning,
            message: format!(
                "preserved {reason} at the selection boundary across source lines \
                    {source_lines}; selected lines {selected_lines}, unselected lines \
                    {unselected_lines}; selection {selection}; select lines {source_lines} to \
                    apply it",
                selection = self.selection,
            ),
            span,
        });
    }
}

fn display_line_range(lines: Range<usize>) -> String {
    let start = lines.start + 1;
    let end = lines.end;
    if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    }
}

fn display_selected_lines(selected: &[bool], offset: usize, wanted: bool) -> String {
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < selected.len() {
        if selected[index] != wanted {
            index += 1;
            continue;
        }
        let start = index;
        while index < selected.len() && selected[index] == wanted {
            index += 1;
        }
        ranges.push(display_line_range((offset + start)..(offset + index)));
    }
    ranges.join(",")
}

fn article_window(
    body: &str,
    ending: &str,
    selected: &[bool],
    config: &CompiledConfig,
) -> Option<(Range<usize>, usize)> {
    let mut window = None::<Range<usize>>;
    let mut first_line = 2;
    let mut start = 0;
    let mut start_line = 2;
    let mut offset = 0;
    let mut blanks = 0;
    let lines_with_sentinel = body.split_inclusive('\n').chain(std::iter::once(""));
    for (index, line) in lines_with_sentinel.enumerate() {
        let row = if line.is_empty() {
            ""
        } else {
            line.strip_suffix(ending)?
        };
        if row.contains('\r') {
            return None;
        }
        if row.trim_matches([' ', '\t']).is_empty() {
            if start < offset
                && (selected[start_line..index + 2].contains(&true)
                    || !plain_article_block(&body[start..offset], config))
            {
                let window = window.get_or_insert_with(|| {
                    first_line = start_line;
                    start..start
                });
                window.end = offset;
            }
            if !line.is_empty() {
                blanks += 1;
                if selected[index + 2]
                    || config
                        .config
                        .whitespace
                        .blank_lines
                        .limit()
                        .is_some_and(|limit| blanks > limit)
                {
                    return None;
                }
            }
            start = offset + line.len();
            start_line = index + 3;
        } else {
            blanks = 0;
        }
        offset += line.len();
    }
    let window = window.unwrap_or(0..0);
    Some((window, first_line))
}
