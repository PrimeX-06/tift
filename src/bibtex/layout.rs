//! Bibliography layout and the shared scanners for entries and values.

use super::{BibtexConfig, cleanup, compact_strings, normalization};
use crate::config::FinalNewline;
use crate::edit_plan::{EditHistory, EditPlan};
use crate::parse_context::ParseContext;
use crate::replacements::Scope;
use crate::syntax::{self, FormatDirectiveState};
use crate::{CompiledConfig, Diagnostic, FileKind, FormatError, FormatOutput, Severity};
use std::borrow::Cow;
use std::ops::Range;
use std::path::Path;

/// Resolve a supported payload type from the declared filename and locate its
/// contents, including when the environment itself is indented.
fn embedded_body(
    region: &str,
    name: &str,
    header: usize,
) -> Option<(String, FileKind, Range<usize>)> {
    let mut open = crate::trivia::skip(region, header);
    if region.as_bytes().get(open) == Some(&b'[') {
        open = crate::trivia::skip(region, syntax::balanced_end(region, open, b'[', b']')?);
    }
    let end = syntax::balanced_end(region, open, b'{', b'}')?;
    let file = region[open + 1..end - 1].trim();
    let filename = file
        .strip_prefix(r"\jobname")
        .filter(|tail| !tail.as_bytes().first().is_some_and(u8::is_ascii_alphabetic))
        .map_or_else(|| file.to_owned(), |tail| format!("jobname{tail}"));
    if filename.contains(['\\', '{', '}', '%', '#', '~', '^']) {
        return None;
    }
    let kind = FileKind::from_path(Path::new(&filename))?;
    let first = end + region[end..].find('\n')? + 1;
    let close = region.strip_suffix(&format!("\\end{{{name}}}"))?;
    let last = close.rfind('\n')? + 1;
    (first <= last && close[last..].trim_matches([' ', '\t']).is_empty()).then_some((
        filename,
        kind,
        first..last,
    ))
}

pub fn format_embedded_filecontents(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    bom_bytes: usize,
    filecontents: crate::config::EmbeddedFilecontents,
    diagnostics: &mut Vec<Diagnostic>,
    history: Option<&mut EditHistory>,
) -> Result<String, FormatError> {
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let declared = analysis.declared_environments();
    // The closing delimiter occupies its own physical line. Replacements over
    // the whole host already include this payload and must run only once.
    let local_config = if config.config.output.final_newline == FinalNewline::Never
        || config
            .config
            .replacements
            .iter()
            .any(|rule| rule.enabled && rule.scope == Scope::All)
    {
        let replacements = config
            .config
            .replacements
            .iter()
            .filter(|rule| rule.scope != Scope::All)
            .cloned()
            .collect();
        let mut settings = config.config.fragment_settings(replacements);
        if settings.output.final_newline == FinalNewline::Never {
            settings.output.final_newline = FinalNewline::Preserve;
        }
        Some(
            config
                .fragment(crate::config::FragmentPolicy::EmbeddedFile, settings)
                .map_err(|err| FormatError::Syntax(err.to_string()))?,
        )
    } else {
        None
    };
    let payload_config = local_config.as_ref().unwrap_or(config);
    let mut edits = EditPlan::new();
    let printed = std::cell::OnceCell::new();
    let has_tudoc = std::cell::OnceCell::new();
    for span in &parsed.protected {
        let region = &source[span.clone()];
        let Some(("begin", command_end)) = syntax::command_at(region, 0) else {
            continue;
        };
        let Some((name @ ("filecontents" | "filecontents*"), true, header)) =
            syntax::env_after_command(region, "begin", command_end)
        else {
            continue;
        };
        if declared.contains(name)
            || config
                .config
                .syntax
                .environment_arguments
                .contains_key(name)
        {
            continue;
        }
        let Some((filename, kind, body)) = embedded_body(region, name, header) else {
            continue;
        };
        if filecontents == crate::config::EmbeddedFilecontents::Bibtex && kind != FileKind::Bibtex {
            continue;
        }
        if *has_tudoc.get_or_init(|| source.contains(r"\tdoc"))
            && printed
                .get_or_init(|| {
                    crate::packages::listing_wrappers::tutodoc_printed_files(
                        source,
                        analysis.model(),
                    )
                })
                .iter()
                .any(|pattern| {
                    crate::packages::listing_wrappers::matches_printed_file(pattern, &filename)
                })
        {
            continue;
        }
        let body = span.start + body.start..span.start + body.end;
        let result = crate::format_input(
            crate::DocumentInput::Borrowed(&source[body.clone()]),
            kind,
            payload_config,
            crate::TraceLevel::Off,
        )?
        .output;
        for mut diagnostic in result.diagnostics {
            diagnostic.span.start += body.start + bom_bytes;
            diagnostic.span.end += body.start + bom_bytes;
            diagnostics.push(diagnostic);
        }
        if result.text != source[body.clone()] {
            edits.replace(body, result.text);
        }
    }
    edits.apply_recording(source, history)
}

/// Format bibliography data, discarding nonfatal diagnostics.
///
/// # Errors
/// Returns an error for malformed bibliography syntax or an invalid layout edit.
pub fn format_bibtex(source: &str, config: &CompiledConfig) -> Result<String, FormatError> {
    format_bibtex_inner(source, config).map(|output| output.text)
}

/// Format bibliography data and report source offsets for unsafe or malformed
/// constructs. Syntax errors preserve the complete original input.
///
/// # Errors
/// Returns an error if layout edits cannot be applied. Bibliography syntax
/// errors are returned as diagnostics in the successful output.
pub fn format_bibtex_detailed(
    source: &str,
    config: &CompiledConfig,
) -> Result<FormatOutput, FormatError> {
    match format_bibtex_inner(source, config) {
        Ok(output) => Ok(output),
        Err(FormatError::Syntax(message)) => {
            // A failed transformed document must still refer to the caller's
            // original offsets. Recheck only this error path without cleanup.
            let message = if config.config.bibtex.cleanup.is_active() {
                match format_bibtex_layout(source, config) {
                    Err(FormatError::Syntax(original)) => original,
                    _ => message,
                }
            } else {
                message
            };
            let (offset, description) = message
                .strip_prefix("BibTeX at byte ")
                .and_then(|rest| rest.split_once(": "))
                .and_then(|(offset, description)| {
                    offset
                        .parse::<usize>()
                        .ok()
                        .map(|offset| (offset, description))
                })
                .unwrap_or((0, message.as_str()));
            let mut start = offset.min(source.len());
            while !source.is_char_boundary(start) {
                start -= 1;
            }
            let end = source[start..]
                .chars()
                .next()
                .map_or(start, |character| start + character.len_utf8());
            Ok(FormatOutput {
                text: source.to_owned(),
                diagnostics: vec![Diagnostic {
                    severity: Severity::Error,
                    message: description.to_owned(),
                    span: start..end,
                }],
            })
        }
        Err(error) => Err(error),
    }
}

fn format_bibtex_inner(source: &str, config: &CompiledConfig) -> Result<FormatOutput, FormatError> {
    let prepared = cleanup::prepare(source, &config.config.bibtex.cleanup)?;
    let (entries, mut diagnostics, protected) = prepared.map_or_else(
        || (Vec::new(), Vec::new(), None),
        |prepared| {
            (
                prepared.entries,
                prepared.diagnostics,
                Some(prepared.protected),
            )
        },
    );
    let text = format_bibtex_prepared(source, config, entries, protected, &mut diagnostics)?;
    Ok(FormatOutput { text, diagnostics })
}

fn format_bibtex_layout(source: &str, config: &CompiledConfig) -> Result<String, FormatError> {
    format_bibtex_prepared(source, config, Vec::new(), None, &mut Vec::new())
}

fn format_bibtex_prepared(
    source: &str,
    config: &CompiledConfig,
    prepared: Vec<cleanup::Entry<'_>>,
    protected: Option<Vec<Range<usize>>>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<String, FormatError> {
    let mut prepared = prepared.into_iter().peekable();
    let protected = protected.unwrap_or_else(|| protected_ranges(source));
    let mut layout = PrintedBibliography {
        output: String::with_capacity(source.len()),
        sort: config
            .config
            .bibtex
            .sort
            .then(|| normalization::SortIndex::new(&config.config.bibtex)),
        strings: Vec::new(),
    };
    let mut outside_blanks = 0;
    let mut previous_entry_end = None;
    let maximum_blank_lines = config.config.whitespace.blank_lines.limit();
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut cursor = 0;
    let mut copy_start = 0;
    let bytes = source.as_bytes();
    while cursor < source.len() {
        let index = protected.partition_point(|range| range.end <= cursor);
        if let Some(range) = protected.get(index).filter(|range| range.start <= cursor) {
            previous_entry_end = None;
            cursor = range.end;
            continue;
        }
        if bytes[cursor] == b'%' {
            cursor = line_end(source, cursor, source.len());
            continue;
        }
        if bytes[cursor] != b'@' {
            cursor = memchr::memchr2(b'@', b'%', &bytes[cursor + 1..])
                .map_or(source.len(), |offset| cursor + 1 + offset);
            continue;
        }
        let entry_start = cursor;
        let Some((kind, type_end)) = entry_type(source, cursor) else {
            cursor += 1;
            continue;
        };
        let prepared_entry = prepared.next_if(|entry| entry.span.start == entry_start);
        let entry =
            EntryLocation::read(source, kind, entry_start, type_end, prepared_entry.as_ref())?;
        cursor = entry.end;
        write_outside_protected(
            &mut layout.output,
            source,
            copy_start..entry_start,
            maximum_blank_lines,
            &protected,
            &mut outside_blanks,
        );
        copy_start = cursor;
        if kind.eq_ignore_ascii_case("comment") {
            previous_entry_end = None;
            layout.output.push('@');
            layout.output.push_str(&config.config.bibtex.name(kind));
            layout.output.push_str(&source[type_end..cursor]);
            outside_blanks = 0;
            continue;
        }
        if prepared_entry.as_ref().is_some_and(|entry| entry.removed) {
            continue;
        }
        let regular =
            !kind.eq_ignore_ascii_case("string") && !kind.eq_ignore_ascii_case("preamble");
        if regular
            && config.config.bibtex.separate_entries
            && maximum_blank_lines != Some(0)
            && let Some(start) = previous_entry_end
        {
            separate_entries(&mut layout.output, start, newline);
        }
        layout.write_entry(source, config, &entry, prepared_entry, newline)?;
        outside_blanks = 0;
        previous_entry_end = regular.then_some(layout.output.len());
    }
    write_outside_protected(
        &mut layout.output,
        source,
        copy_start..source.len(),
        maximum_blank_lines,
        &protected,
        &mut outside_blanks,
    );
    layout.finish(config, diagnostics)
}

struct EntryLocation<'source> {
    kind: &'source str,
    start: usize,
    open: usize,
    end: usize,
}

impl<'source> EntryLocation<'source> {
    fn read(
        source: &str,
        kind: &'source str,
        start: usize,
        type_end: usize,
        prepared: Option<&cleanup::Entry<'_>>,
    ) -> Result<Self, FormatError> {
        let open = skip_whitespace(source, type_end, source.len());
        let comment = kind.eq_ignore_ascii_case("comment");
        let end = if matches!(source.as_bytes().get(open), Some(b'{' | b'(')) {
            if let Some(entry) = prepared {
                entry.span.end
            } else if comment {
                find_comment_end(source, open)? + 1
            } else {
                find_entry_end(source, open)? + 1
            }
        } else if comment {
            line_end(source, type_end, source.len())
        } else {
            return Err(syntax_error(
                open,
                "expected '{' or '(' after BibTeX entry type",
            ));
        };
        Ok(Self {
            kind,
            start,
            open,
            end,
        })
    }
}

struct PrintedBibliography {
    output: String,
    strings: Vec<compact_strings::Candidate>,
    sort: Option<normalization::SortIndex>,
}

impl PrintedBibliography {
    fn write_entry(
        &mut self,
        source: &str,
        config: &CompiledConfig,
        entry: &EntryLocation<'_>,
        prepared_entry: Option<cleanup::Entry<'_>>,
        newline: &str,
    ) -> Result<(), FormatError> {
        let kind = entry.kind;
        let entry_start = entry.start;
        let body_start = entry.open + 1;
        let close = entry.end - 1;
        let base = entry_indent_prefix(source, entry_start);
        let mut indent = config.config.indent.unit("bibtex", kind);
        indent.insert_str(0, base);
        let printed_kind = config.config.bibtex.name(kind);
        let opening = if entry.open == entry_start + 1 + kind.len() && printed_kind == kind {
            Cow::Borrowed(&source[entry_start..=entry.open])
        } else {
            Cow::Owned(format!(
                "@{printed_kind}{}",
                char::from(source.as_bytes()[entry.open])
            ))
        };
        let closing = &source[close..=close];
        let layout = EntryLayout {
            opening: &opening,
            closing,
            base,
            indent: &indent,
            newline,
            config: &config.config.bibtex,
            columns: config.config.wrap.columns,
        };
        let output = &mut self.output;
        let printed_start = output.len();
        let first_field = self
            .sort
            .as_ref()
            .map_or(0, normalization::SortIndex::field_count);
        let string_definition = kind.eq_ignore_ascii_case("string");
        let preamble = kind.eq_ignore_ascii_case("preamble");
        if let Some(entry) = prepared_entry {
            entry.format(output, source, &layout, self.sort.as_mut());
        } else if preamble {
            output.push_str(&format_preamble(source, body_start, close, &layout)?);
        } else {
            format_fields(
                output,
                source,
                body_start,
                close,
                &layout,
                string_definition,
                self.sort.as_mut(),
            )?;
        }
        if !preamble && let Some(sort) = &mut self.sort {
            sort.entry(
                output,
                printed_start,
                opening.len(),
                first_field,
                string_definition,
            );
        }
        if config.config.bibtex.compact_strings
            && kind.eq_ignore_ascii_case("string")
            && source[entry.end..]
                .split('\n')
                .next()
                .unwrap_or("")
                .trim()
                .is_empty()
            && source[physical_line_start(source, entry_start)..entry_start]
                .trim_matches([' ', '\t'])
                .is_empty()
            && let Some(candidate) = compact_strings::Candidate::parse(
                output,
                printed_start..output.len(),
                opening.len(),
                base,
                config,
            )
        {
            self.strings.push(candidate);
        }
        Ok(())
    }

    fn finish(
        self,
        config: &CompiledConfig,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<String, FormatError> {
        let Self {
            output,
            sort,
            strings,
        } = self;
        let text = sort.and_then(|sort| sort.render(&output, &config.config.bibtex, diagnostics));
        // Sorting only permutes runs of regular entries; every string declaration
        // still occupies its measured range. Resolve diagnostics before shrinking it.
        compact_strings::render(text.unwrap_or(output), &strings, config.config.wrap.columns)
    }
}

fn separate_entries(output: &mut String, start: usize, newline: &str) {
    let gap = &output[start..];
    if !gap.lines().all(|line| {
        let line = line.trim_matches([' ', '\t', '\r']);
        line.is_empty() || line.starts_with('%')
    }) {
        return;
    }
    // A comment on the closing brace belongs to the preceding record.
    let first = gap.split('\n').next().unwrap_or("").trim_end_matches('\r');
    let prefix = if first.trim_start().starts_with('%') {
        first.len()
    } else {
        0
    };
    let rest = &gap[prefix..];
    let indent = rest.rsplit('\n').next().unwrap_or("");
    let leading = rest.find('%').map_or_else(
        || rest.len() - indent.len(),
        |percent| rest[..percent].rfind('\n').map_or(0, |i| i + 1),
    );
    let split = start + prefix;
    let separator = if newline == "\r\n" {
        "\r\n\r\n"
    } else {
        "\n\n"
    };
    if &output[split..split + leading] != separator {
        output.replace_range(split..split + leading, separator);
    }
}

fn write_outside_protected(
    output: &mut String,
    source: &str,
    span: Range<usize>,
    maximum_blank_lines: Option<usize>,
    protected: &[Range<usize>],
    blanks: &mut usize,
) {
    let mut cursor = span.start;
    let overlapping = protected[protected.partition_point(|range| range.end <= span.start)..]
        .iter()
        .take_while(|range| range.start < span.end);
    for range in overlapping {
        let start = range.start.max(span.start);
        let end = range.end.min(span.end);
        write_outside(output, &source[cursor..start], maximum_blank_lines, blanks);
        output.push_str(&source[start..end]);
        *blanks = 0;
        cursor = end;
    }
    write_outside(
        output,
        &source[cursor..span.end],
        maximum_blank_lines,
        blanks,
    );
}

/// Entry layout context shared by cleanup results, fields, and prefix expressions.
pub(super) struct EntryLayout<'a> {
    pub(super) opening: &'a str,
    pub(super) closing: &'a str,
    pub(super) base: &'a str,
    pub(super) indent: &'a str,
    pub(super) newline: &'a str,
    pub(super) config: &'a BibtexConfig,
    pub(super) columns: usize,
}

pub(super) fn physical_line_start(source: &str, cursor: usize) -> usize {
    source[..cursor].rfind('\n').map_or(0, |n| n + 1)
}

fn append_protected_range(
    ranges: &mut Vec<Range<usize>>,
    protected_end: &mut usize,
    range: Range<usize>,
) {
    *protected_end = (*protected_end).max(range.end);
    ranges.push(range);
}

fn observe_directive(
    state: &mut FormatDirectiveState,
    source: &str,
    comment_start: usize,
    finish: usize,
    ranges: &mut Vec<Range<usize>>,
    protected_end: &mut usize,
) -> usize {
    let previous_len = ranges.len();
    let next = state.observe(source, comment_start, finish, ranges);
    for range in &ranges[previous_len..] {
        *protected_end = (*protected_end).max(range.end);
    }
    next
}

/// Actual BibTeX comment directives, excluding braced/quoted values and
/// @comment bodies. A directive touching an entry preserves that whole entry.
#[expect(
    clippy::too_many_lines,
    reason = "Directive and entry protection are derived together to preserve source-order semantics."
)]
pub fn protected_ranges(source: &str) -> Vec<Range<usize>> {
    if !source.contains('%') || !source.contains("tift") {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut entries = Vec::new();
    let mut directives = FormatDirectiveState::default();
    let mut protected_end = 0;
    let mut cursor = 0;
    let bytes = source.as_bytes();
    while cursor < bytes.len() {
        if bytes[cursor] == b'%' {
            let finish = line_end(source, cursor, source.len());
            // A standalone skip suppresses instructions on its skipped row.
            if !ranges
                .last()
                .is_some_and(|range: &Range<usize>| range.start <= cursor && cursor < range.end)
            {
                observe_directive(
                    &mut directives,
                    source,
                    cursor,
                    finish,
                    &mut ranges,
                    &mut protected_end,
                );
            }
            cursor = finish;
            continue;
        }
        if bytes[cursor] != b'@' {
            cursor = source.ceil_char_boundary(cursor + 1);
            continue;
        }
        let entry_start = cursor;
        let Some((kind, type_end)) = entry_type(source, cursor) else {
            cursor += 1;
            continue;
        };
        cursor = type_end;
        let open = skip_whitespace(source, cursor, source.len());
        if kind.eq_ignore_ascii_case("comment") {
            cursor = if matches!(bytes.get(open), Some(b'{' | b'(')) {
                find_comment_end(source, open).map_or(source.len(), |close| close + 1)
            } else {
                line_end(source, cursor, source.len())
            };
            entries.push(entry_start..cursor);
            continue;
        }
        if directives.is_disabled() {
            continue;
        }
        if !matches!(bytes.get(open), Some(b'{' | b'(')) {
            // Formatting validates active entries; range analysis can also run
            // before a replacement repairs an otherwise malformed entry.
            continue;
        }
        // Every accumulated range starts at or before this source-order cursor.
        let initial_protection = entry_start < protected_end;
        let mut touched = initial_protection;
        let close = scan_entry_end(
            source,
            open,
            Some(EntryDirectives {
                state: &mut directives,
                ranges: &mut ranges,
                protected_end: &mut protected_end,
                touched: &mut touched,
            }),
        );
        match close {
            Ok(close) => {
                let end = close + 1;
                if touched {
                    append_protected_range(
                        &mut ranges,
                        &mut protected_end,
                        physical_line_start(source, entry_start)
                            ..line_end(source, close, source.len()),
                    );
                }
                entries.push(entry_start..end);
                cursor = end;
            }
            Err(_) if touched || directives.is_disabled() => {
                append_protected_range(
                    &mut ranges,
                    &mut protected_end,
                    physical_line_start(source, entry_start)..source.len(),
                );
                break;
            }
            Err(_) => break,
        }
    }
    directives.finish(source.len(), &mut ranges);
    crate::ranges::merge_ranges(&mut ranges);
    // A trailing skip can be encountered after its entry was already scanned.
    let additions: Vec<_> = entries
        .into_iter()
        .filter(|entry| syntax::overlaps(entry, &ranges))
        .map(|entry| {
            physical_line_start(source, entry.start)
                ..line_end(source, entry.end.saturating_sub(1), source.len())
        })
        .collect();
    ranges.extend(additions);
    crate::ranges::merge_ranges(&mut ranges);
    ranges
}

fn write_outside(
    output: &mut String,
    text: &str,
    maximum_blank_lines: Option<usize>,
    blanks: &mut usize,
) {
    let Some(maximum) = maximum_blank_lines else {
        output.push_str(text);
        return;
    };
    let mut line_start = output.is_empty() || output.ends_with('\n');
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        if line_start && line.ends_with('\n') && body.trim_matches([' ', '\t']).is_empty() {
            *blanks = blanks.saturating_add(1);
            if *blanks <= maximum {
                output.push_str(line);
            }
        } else {
            *blanks = 0;
            output.push_str(line);
        }
        line_start = line.ends_with('\n');
    }
}

pub(super) fn syntax_error(offset: usize, message: &str) -> FormatError {
    FormatError::Syntax(format!("BibTeX at byte {offset}: {message}"))
}

pub(super) fn entry_indent_prefix(source: &str, offset: usize) -> &str {
    let before = source[..offset].trim_end_matches([' ', '\t']);
    if before.is_empty() || before.ends_with('\n') {
        &source[before.len()..offset]
    } else {
        ""
    }
}

pub(super) const fn skip_whitespace(source: &str, mut cursor: usize, end: usize) -> usize {
    while cursor < end && source.as_bytes()[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    cursor
}

pub(super) fn line_end(source: &str, cursor: usize, end: usize) -> usize {
    source[cursor..end]
        .find('\n')
        .map_or(end, |n| cursor + n + 1)
}

pub(super) fn skip_trivia(source: &str, cursor: usize, end: usize) -> (usize, Vec<&str>) {
    let mut comments = Vec::new();
    let cursor = read_trivia(source, cursor, end, |comment| comments.push(comment));
    (cursor, comments)
}

pub(super) fn read_trivia<'source>(
    source: &'source str,
    mut cursor: usize,
    end: usize,
    mut observe: impl FnMut(&'source str),
) -> usize {
    loop {
        cursor = skip_whitespace(source, cursor, end);
        if cursor < end && source.as_bytes()[cursor] == b'%' {
            let next = line_end(source, cursor, end);
            observe(source[cursor..next].trim_end_matches(['\r', '\n']));
            cursor = next;
        } else {
            return cursor;
        }
    }
}

/// Entry types use BibTeX identifiers, including package-defined names such
/// as ABNT-options. All passes must agree on where the type ends.
pub(super) fn entry_type(source: &str, at: usize) -> Option<(&str, usize)> {
    let start = at + 1;
    let bytes = source.as_bytes();
    if !bytes
        .get(start)
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
    {
        return None;
    }
    let mut end = start + 1;
    while bytes.get(end).is_some_and(|byte| {
        byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'-' | b'.' | b':')
    }) {
        end += 1;
    }
    Some((&source[start..end], end))
}

pub(super) fn valid_citation_key(key: &str, brace_entry: bool) -> bool {
    // BibTeX reads the key up to its comma. Punctuation used by custom
    // bibliography styles (e.g. option=value keys) is part of the key.
    !key.chars()
        .any(|c| c.is_whitespace() || matches!(c, '{' | '}' | '"') || !brace_entry && c == ')')
}

pub(super) fn find_entry_end(source: &str, open: usize) -> Result<usize, FormatError> {
    scan_entry_end(source, open, None)
}

struct EntryDirectives<'scan> {
    state: &'scan mut FormatDirectiveState,
    ranges: &'scan mut Vec<Range<usize>>,
    protected_end: &'scan mut usize,
    touched: &'scan mut bool,
}

#[expect(
    clippy::too_many_lines,
    reason = "Entry scanning tracks nested BibTeX and TeX syntax in one stateful pass."
)]
fn scan_entry_end(
    source: &str,
    open: usize,
    mut directives: Option<EntryDirectives<'_>>,
) -> Result<usize, FormatError> {
    let bytes = source.as_bytes();
    let brace_entry = bytes[open] == b'{';
    let mut braces = usize::from(brace_entry);
    let outer_depth = braces;
    let mut quoted = false;
    let mut quote_braces = 0usize;
    let mut cursor = open + 1;
    while cursor < bytes.len() {
        if let Some(context) = &mut directives
            && context.state.is_disabled()
        {
            if bytes[cursor] == b'%' {
                let finish = line_end(source, cursor, bytes.len());
                observe_directive(
                    context.state,
                    source,
                    cursor,
                    finish,
                    context.ranges,
                    context.protected_end,
                );
                *context.touched = true;
                cursor = finish;
                continue;
            }
            if bytes[cursor] == b'@' {
                if let Some((kind, finish)) = entry_type(source, cursor)
                    && kind.eq_ignore_ascii_case("comment")
                {
                    let open = skip_whitespace(source, finish, source.len());
                    cursor = if matches!(bytes.get(open), Some(b'{' | b'(')) {
                        find_comment_end(source, open).map_or(source.len(), |close| close + 1)
                    } else {
                        line_end(source, finish, source.len())
                    };
                    continue;
                }
                cursor += 1;
            }
            cursor =
                memchr::memchr2(b'%', b'@', &bytes[cursor..]).map_or(bytes.len(), |n| cursor + n);
            continue;
        }
        match bytes[cursor] {
            b'\\' => {
                cursor += 1;
                if cursor < bytes.len() {
                    cursor = source.ceil_char_boundary(cursor + 1);
                }
            }
            b'"' if braces == outer_depth && quote_braces == 0 => {
                quoted = !quoted;
                cursor += 1;
            }
            b'{' if quoted => {
                quote_braces += 1;
                cursor += 1;
            }
            b'}' if quoted => {
                quote_braces = quote_braces.saturating_sub(1);
                cursor += 1;
            }
            b'{' => {
                braces += 1;
                cursor += 1;
            }
            b'}' => {
                if braces == 0 {
                    return Err(syntax_error(cursor, "unmatched '}'"));
                }
                braces -= 1;
                if brace_entry && braces == 0 {
                    return Ok(cursor);
                }
                cursor += 1;
            }
            b')' if !brace_entry && braces == 0 && !quoted => return Ok(cursor),
            b'%' if braces == outer_depth && !quoted => {
                let finish = line_end(source, cursor, bytes.len());
                if let Some(context) = &mut directives
                    && !context
                        .ranges
                        .last()
                        .is_some_and(|range| range.start <= cursor && cursor < range.end)
                {
                    let previous = context.ranges.len();
                    observe_directive(
                        context.state,
                        source,
                        cursor,
                        finish,
                        context.ranges,
                        context.protected_end,
                    );
                    *context.touched |=
                        context.ranges.len() != previous || context.state.is_disabled();
                }
                cursor = finish;
            }
            _ => {
                let start = cursor + 1;
                let structural = memchr::memchr3(b'\\', b'{', b'}', &bytes[start..])
                    .map_or(bytes.len(), |offset| start + offset);
                cursor = memchr::memchr3(b'"', b'%', b')', &bytes[start..structural])
                    .map_or(structural, |offset| start + offset);
            }
        }
    }
    Err(syntax_error(open, "unterminated entry or quoted value"))
}

pub(super) fn find_comment_end(source: &str, open: usize) -> Result<usize, FormatError> {
    let opening = source.as_bytes()[open];
    let closing = if opening == b'{' { b'}' } else { b')' };
    let mut depth = 1usize;
    let body = source.as_bytes().iter().enumerate().skip(open + 1);
    for (index, byte) in body {
        if *byte == opening {
            depth += 1;
        } else if *byte == closing {
            depth -= 1;
            if depth == 0 {
                return Ok(index);
            }
        }
    }
    Err(syntax_error(open, "unterminated comment entry"))
}

pub(super) fn read_field_name(
    source: &str,
    start: usize,
    end: usize,
) -> Result<(&str, usize), FormatError> {
    let mut cursor = start;
    while cursor < end
        && !source.as_bytes()[cursor].is_ascii_whitespace()
        && !matches!(
            source.as_bytes()[cursor],
            b'=' | b',' | b'{' | b'}' | b'"' | b'%' | b'(' | b')' | b'#'
        )
    {
        cursor = source.ceil_char_boundary(cursor + 1);
    }
    if cursor == start {
        return Err(syntax_error(start, "invalid field name"));
    }
    Ok((&source[start..cursor], cursor))
}

pub(super) struct FieldLocation<'source> {
    pub(super) name: &'source str,
    pub(super) value: Range<usize>,
    pub(super) comma: bool,
}

pub(super) fn next_field<'source>(
    source: &'source str,
    cursor: &mut usize,
    end: usize,
    mut comment: impl FnMut(&'source str, bool),
) -> Result<Option<FieldLocation<'source>>, FormatError> {
    *cursor = read_trivia(source, *cursor, end, |text| comment(text, false));
    if *cursor == end {
        return Ok(None);
    }
    let start = *cursor;
    let (name, name_end) = read_field_name(source, start, end)?;
    *cursor = read_trivia(source, name_end, end, |text| comment(text, false));
    if *cursor == end || source.as_bytes()[*cursor] != b'=' {
        return Err(syntax_error(start, "expected field assignment"));
    }
    *cursor = read_trivia(source, *cursor + 1, end, |text| comment(text, false));
    let (value, next) = read_expression(source, *cursor, end)?;
    *cursor = read_trivia(source, next, end, |text| comment(text, true));
    let comma = *cursor < end;
    if comma {
        if source.as_bytes()[*cursor] != b',' {
            return Err(syntax_error(*cursor, "expected comma between fields"));
        }
        *cursor += 1;
    }
    Ok(Some(FieldLocation { name, value, comma }))
}

fn format_fields(
    output: &mut String,
    source: &str,
    start: usize,
    end: usize,
    layout: &EntryLayout<'_>,
    string_definition: bool,
    mut sort: Option<&mut normalization::SortIndex>,
) -> Result<(), FormatError> {
    let EntryLayout {
        opening,
        closing,
        base,
        indent,
        newline,
        config,
        columns,
    } = *layout;
    if !string_definition
        && (config.normalize
            || config.wrap_name_lists
            || config.wrap_keyword_lists
            || config.wrap_related_lists
            || config.name_case != crate::bibtex::NameCase::Preserve
            || !config.field_order.is_empty()
            || config.value_delimiters != crate::bibtex::ValueDelimiters::Preserve)
    {
        return normalization::format_fields(output, source, start, end, layout, sort);
    }
    output.push_str(opening);
    let mut cursor = start;
    let mut initial_comments = Vec::new();
    if !string_definition {
        let (next, comments) = skip_trivia(source, cursor, end);
        initial_comments = comments;
        cursor = next;
        let comma = source[cursor..end].find(',').map(|n| cursor + n);
        let Some(comma) = comma else {
            let key = source[cursor..end].trim();
            if key.is_empty() {
                output.push_str(closing);
                return Ok(());
            }
            if !valid_citation_key(key, opening.ends_with('{')) {
                return Err(syntax_error(
                    cursor,
                    "invalid citation key or missing key comma",
                ));
            }
            output.push_str(key);
            output.push_str(closing);
            return Ok(());
        };
        let key = source[cursor..comma].trim();
        if !valid_citation_key(key, opening.ends_with('{')) {
            return Err(syntax_error(cursor, "invalid citation key"));
        }
        output.push_str(key);
        output.push(',');
        cursor = comma + 1;
    }
    output.push_str(newline);
    write_comments(output, &initial_comments, indent, newline);
    let mut trailing_comments = Vec::new();
    while let Some(FieldLocation { name, value, comma }) =
        next_field(source, &mut cursor, end, |comment, trailing| {
            if trailing {
                trailing_comments.push(comment);
            } else {
                write_comments(output, &[comment], indent, newline);
            }
        })?
    {
        output.push_str(indent);
        let printed_name = output.len()..output.len() + name.len();
        output.push_str(name);
        output.push_str(" = ");
        let printed_start = output.len();
        if string_definition {
            output.push_str(&source[value.clone()]);
        } else {
            normalization::write_value(output, &source[value.clone()], name, config);
        }
        let comma = !string_definition || comma;
        if config.wrap_values {
            normalization::wrap_concat(output, printed_start, indent, newline, columns, comma);
        }
        if let Some(sort) = &mut sort {
            sort.field(
                output,
                printed_name,
                printed_start..output.len(),
                value,
                string_definition,
            );
        }
        // BibTeX string commands accept no automatically added trailing comma.
        // Preserve an authored comma, including separators between assignments.
        if comma {
            output.push(',');
        }
        output.push_str(newline);
        write_comments(output, &trailing_comments, indent, newline);
        trailing_comments.clear();
    }
    output.push_str(base);
    output.push_str(closing);
    Ok(())
}

pub(super) fn write_comments(output: &mut String, comments: &[&str], indent: &str, newline: &str) {
    for comment in comments {
        output.push_str(indent);
        output.push_str(comment);
        output.push_str(newline);
    }
}

fn format_preamble(
    source: &str,
    start: usize,
    end: usize,
    layout: &EntryLayout<'_>,
) -> Result<String, FormatError> {
    let EntryLayout {
        opening,
        closing,
        base,
        indent,
        newline,
        config,
        columns,
    } = *layout;
    let (cursor, comments) = skip_trivia(source, start, end);
    let (value, next) = read_expression(source, cursor, end)?;
    let (cursor, trailing_comments) = skip_trivia(source, next, end);
    let comma = source.as_bytes().get(cursor) == Some(&b',');
    let (cursor, after_comma) = if comma {
        skip_trivia(source, cursor + 1, end)
    } else {
        (cursor, Vec::new())
    };
    if cursor != end {
        return Err(syntax_error(cursor, "unexpected text after preamble"));
    }
    let mut output = opening.to_string();
    output.push_str(newline);
    write_comments(&mut output, &comments, indent, newline);
    output.push_str(indent);
    let printed_start = output.len();
    output.push_str(&source[value]);
    if config.wrap_values {
        normalization::wrap_concat(&mut output, printed_start, indent, newline, columns, comma);
    }
    if comma {
        output.push(',');
    }
    output.push_str(newline);
    write_comments(&mut output, &trailing_comments, indent, newline);
    write_comments(&mut output, &after_comma, indent, newline);
    output.push_str(base);
    output.push_str(closing);
    Ok(output)
}

pub(super) fn read_expression(
    source: &str,
    start: usize,
    end: usize,
) -> Result<(Range<usize>, usize), FormatError> {
    let mut cursor = start;
    let mut last_token_end;
    loop {
        cursor = read_trivia(source, cursor, end, |_| {});
        if cursor == end {
            return Err(syntax_error(cursor, "missing value"));
        }
        cursor = value_token_end(source, cursor, end)?;
        last_token_end = cursor;
        let next = read_trivia(source, cursor, end, |_| {});
        if next < end && source.as_bytes()[next] == b'#' {
            cursor = next + 1;
            continue;
        }
        return Ok((start..last_token_end, last_token_end));
    }
}

pub(super) fn value_token_end(
    source: &str,
    start: usize,
    end: usize,
) -> Result<usize, FormatError> {
    match source.as_bytes()[start] {
        b'{' => braced_value_end(source, start, end),
        b'"' => quoted_value_end(source, start, end),
        b'#' | b',' | b'}' | b')' | b'=' | b'%' => Err(syntax_error(start, "expected value token")),
        _ => {
            let length = source.as_bytes()[start..end]
                .iter()
                .take_while(|&&byte| {
                    !byte.is_ascii_whitespace()
                        && !matches!(
                            byte,
                            b'#' | b',' | b'{' | b'}' | b'(' | b')' | b'"' | b'=' | b'%'
                        )
                })
                .count();
            if length == 0 {
                Err(syntax_error(start, "invalid value token"))
            } else {
                Ok(start + length)
            }
        }
    }
}

pub(super) fn braced_value_end(
    source: &str,
    start: usize,
    end: usize,
) -> Result<usize, FormatError> {
    let mut depth = 1usize;
    let mut cursor = start + 1;
    while cursor < end {
        match source.as_bytes()[cursor] {
            b'\\' => {
                cursor += 1;
                if cursor < end {
                    cursor = source.ceil_char_boundary(cursor + 1);
                }
            }
            b'{' => {
                depth += 1;
                cursor += 1;
            }
            b'}' => {
                depth -= 1;
                cursor += 1;
                if depth == 0 {
                    return Ok(cursor);
                }
            }
            _ => {
                cursor = memchr::memchr3(b'\\', b'{', b'}', &source.as_bytes()[cursor + 1..end])
                    .map_or(end, |offset| cursor + 1 + offset);
            }
        }
    }
    Err(syntax_error(start, "unterminated braced value"))
}

pub(super) fn quoted_value_end(
    source: &str,
    start: usize,
    end: usize,
) -> Result<usize, FormatError> {
    let mut braces = 0usize;
    let mut cursor = start + 1;
    while cursor < end {
        match source.as_bytes()[cursor] {
            b'\\' => {
                cursor += 1;
                if cursor < end {
                    cursor = source.ceil_char_boundary(cursor + 1);
                }
            }
            b'{' => {
                braces += 1;
                cursor += 1;
            }
            b'}' if braces > 0 => {
                braces -= 1;
                cursor += 1;
            }
            b'}' => return Err(syntax_error(cursor, "unmatched '}' in quoted value")),
            b'"' if braces == 0 => return Ok(cursor + 1),
            _ => {
                let start = cursor + 1;
                let structural = memchr::memchr3(b'\\', b'{', b'}', &source.as_bytes()[start..end])
                    .map_or(end, |offset| start + offset);
                cursor = memchr::memchr(b'"', &source.as_bytes()[start..structural])
                    .map_or(structural, |offset| start + offset);
            }
        }
    }
    Err(syntax_error(start, "unterminated quoted value"))
}
