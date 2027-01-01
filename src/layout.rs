//! Coordinates document formatting stages and the TeX layout rules they share.

use crate::config::{BreakMode, FinalNewline, LineEnding};
use crate::edit_plan::{EditHistory, EditOrigin};
use crate::parse_context::ParseContext;
use crate::source_analysis::SourceAnalysis;
use crate::syntax::{self, BlockKind, SharedBlock as Block};
use crate::{CompiledConfig, Diagnostic, FileKind, FormatError, FormatOutput, Severity};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod breaks;
mod document_stages;
pub(crate) mod document_trace;
mod flush_layout;
mod indentation;
mod opening_line;
mod structured_lines;
mod table_breaks;
mod tex_rules;
pub(crate) use tex_rules::format_math_and_stacks;

use document_trace::DocumentEndWork;

/// Borrowed or shared-owned representation of an input document.
#[derive(Clone)]
pub enum DocumentInput<'s> {
    /// Borrows text directly from the caller.
    Borrowed(&'s str),
    /// Shared ownership of document text, suitable for retaining input across stages.
    Shared(Arc<String>),
}

impl<'s> From<Cow<'s, str>> for DocumentInput<'s> {
    fn from(text: Cow<'s, str>) -> Self {
        match text {
            Cow::Borrowed(text) => Self::Borrowed(text),
            Cow::Owned(text) => Self::owned(text),
        }
    }
}

impl AsRef<str> for DocumentInput<'_> {
    fn as_ref(&self) -> &str {
        self
    }
}

impl std::ops::Deref for DocumentInput<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Borrowed(text) => text,
            Self::Shared(text) => text.as_str(),
        }
    }
}

impl DocumentInput<'_> {
    fn analyze(&self, source: &str, config: &CompiledConfig) -> crate::source_model::SourceModel {
        use crate::source_document::SourceDocument;
        let document = match self {
            Self::Shared(text) if std::ptr::eq(text.as_str(), source) => {
                SourceDocument::from_shared(Arc::clone(text))
            }
            _ => SourceDocument::new(source),
        };
        crate::source_model::SourceModel::for_formatting(document, config)
    }

    fn owned(text: String) -> Self {
        Self::Shared(Arc::new(text))
    }

    fn bind(&self, parsing: &mut ParseContext<'_>) {
        parsing.bind_stage_text(match self {
            Self::Borrowed(_) => None,
            Self::Shared(text) => Some(text),
        });
    }

    fn into_owned(self) -> String {
        match self {
            Self::Borrowed(text) => text.to_owned(),
            Self::Shared(text) => Arc::unwrap_or_clone(text),
        }
    }
}

impl<'s> DocumentInput<'s> {
    fn after_whitespace(
        before: &str,
        output: Cow<'s, str>,
        parsing: &mut ParseContext<'_>,
        mappings: &[(Range<usize>, Range<usize>)],
    ) -> Self {
        let text = Self::from(output);
        if let Self::Shared(_) = &text {
            text.bind(parsing);
            parsing.reuse_whitespace_snapshot(before, &text, mappings);
        }
        text
    }
}

/// One pipeline stage, including its input and output byte lengths.
/// Skipped optional stages report zero elapsed time and unchanged text.
#[derive(Debug, Clone)]
pub struct StageTrace {
    /// Pipeline stage identifier shown in trace output, such as `text-before`.
    pub name: &'static str,
    /// Whether the stage changed the text, even if its byte length stayed the same.
    pub changed: bool,
    /// UTF-8 byte length of the text passed to the stage.
    pub input_bytes: usize,
    /// UTF-8 byte length of the text returned by the stage.
    pub output_bytes: usize,
    /// Wall-clock time spent in the stage; zero for a skipped stage.
    pub elapsed: Duration,
}

fn stage<T: AsRef<str>>(
    name: &'static str,
    source: &str,
    trace: &mut Option<&mut Vec<StageTrace>>,
    details: &mut Option<&mut crate::trace::DetailJournal>,
    config: &CompiledConfig,
    operation: impl FnOnce() -> Result<T, FormatError>,
) -> Result<T, FormatError> {
    stage_recording(name, source, trace, details, config, || {
        Ok((operation()?, None))
    })
}

fn stage_recording<T: AsRef<str>>(
    name: &'static str,
    source: &str,
    trace: &mut Option<&mut Vec<StageTrace>>,
    details: &mut Option<&mut crate::trace::DetailJournal>,
    config: &CompiledConfig,
    operation: impl FnOnce() -> Result<(T, Option<EditHistory>), FormatError>,
) -> Result<T, FormatError> {
    let started = trace.is_some().then(Instant::now);
    let (text, exact) = operation()?;
    let elapsed = started.map(|started| started.elapsed());
    if let Some(details) = details.as_deref_mut() {
        details.record(name, source, text.as_ref(), config, exact);
    }
    if let Some((trace, elapsed)) = trace.as_deref_mut().zip(elapsed) {
        trace.push(StageTrace {
            name,
            changed: text.as_ref() != source,
            input_bytes: source.len(),
            output_bytes: text.as_ref().len(),
            elapsed,
        });
    }
    Ok(text)
}

fn planned_stage(
    name: &'static str,
    text: &mut DocumentInput<'_>,
    trace: &mut Option<&mut Vec<StageTrace>>,
    details: &mut Option<&mut crate::trace::DetailJournal>,
    config: &CompiledConfig,
    operation: impl for<'s> FnOnce(
        &'s str,
        Option<&mut EditHistory>,
    ) -> Result<DocumentInput<'s>, FormatError>,
) -> Result<(), FormatError> {
    let detailed = details.is_some();
    let output = stage_recording(name, text, trace, details, config, || {
        let mut history = detailed.then(crate::edit_plan::EditHistory::default);
        let output = operation(text, history.as_mut())?;
        Ok((output, history))
    })?;
    if let DocumentInput::Shared(output) = output {
        *text = DocumentInput::Shared(output);
    }
    Ok(())
}

fn optional_stage(
    name: &'static str,
    text: &mut DocumentInput<'_>,
    trace: &mut Option<&mut Vec<StageTrace>>,
    details: &mut Option<&mut crate::trace::DetailJournal>,
    config: &CompiledConfig,
    enabled: bool,
    operation: impl for<'s> FnOnce(&'s str) -> Result<DocumentInput<'s>, FormatError>,
) -> Result<bool, FormatError> {
    if !enabled {
        if let Some(trace) = trace.as_deref_mut() {
            trace.push(StageTrace {
                name,
                changed: false,
                input_bytes: text.len(),
                output_bytes: text.len(),
                elapsed: Duration::ZERO,
            });
        }
        return Ok(false);
    }
    let processed = stage(name, text, trace, details, config, || operation(text))?;
    if let DocumentInput::Shared(processed) = processed
        && processed.as_str() != text.as_ref()
    {
        *text = DocumentInput::Shared(processed);
        return Ok(true);
    }
    Ok(false)
}

fn root_document(model: &crate::source_model::SourceModel) -> Option<&syntax::SharedBlock> {
    model.document_class()?;
    if model.has_errors() {
        return None;
    }
    model
        .structure
        .as_ref()?
        .1
        .iter()
        .find(|b| b.kind == BlockKind::Environment && b.name == "document" && b.parent.is_none())
}

fn document_ends(source: &str, start: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
    source
        .get(start..)
        .unwrap_or_default()
        .match_indices(r"\end")
        .map(move |(at, _)| start + at)
        .filter_map(|at| {
            let ("document", false, end) = syntax::env_after_command(source, "end", at + 4)? else {
                return None;
            };
            Some((at, end))
        })
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
/// File-local literal document terminators and the input bytes scanned to build the index.
pub(crate) struct DocumentEndIndex {
    candidates: Vec<(usize, usize)>,
    scan_bytes: usize,
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
impl DocumentEndIndex {
    pub(crate) fn candidates(&self) -> &[(usize, usize)] {
        &self.candidates
    }

    pub(crate) const fn candidate_count(&self) -> usize {
        self.candidates.len()
    }

    pub(crate) const fn scan_bytes(&self) -> usize {
        self.scan_bytes
    }

    pub(crate) const fn storage_bytes(&self) -> usize {
        self.candidates.capacity() * std::mem::size_of::<(usize, usize)>()
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
/// Index literal document terminators once for reuse across project prefixes.
pub(crate) fn document_end_candidates(source: &str) -> DocumentEndIndex {
    DocumentEndIndex {
        candidates: document_ends(source, 0).collect(),
        scan_bytes: source.len(),
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
/// Validate only new candidates, using the entire expanded prefix for reader context.
#[must_use]
pub(crate) fn project_document_close_in(
    source: &str,
    opener: usize,
    start: usize,
    close_limit: usize,
    config: &CompiledConfig,
    work: Option<&mut DocumentEndWork>,
) -> Option<usize> {
    let mut work = work;
    let started = work.as_ref().map(|_| Instant::now());
    let candidates = document_end_candidates(source);
    if let Some(work) = work.as_deref_mut() {
        work.record_candidate_rescan(
            candidates.scan_bytes(),
            candidates.candidate_count(),
            started.map(|started| started.elapsed()),
        );
    }
    project_document_close_in_indexed(
        source,
        opener,
        start,
        candidates.candidates(),
        close_limit,
        config,
        work,
    )
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
/// Validate indexed candidates against the expanded project prefix.
#[must_use]
pub(crate) fn project_document_close_in_indexed(
    source: &str,
    opener: usize,
    start: usize,
    candidates: &[(usize, usize)],
    close_limit: usize,
    config: &CompiledConfig,
    work: Option<&mut DocumentEndWork>,
) -> Option<usize> {
    let (_, model) = document_prefix(
        source,
        &DocumentInput::Borrowed(source),
        config,
        start,
        Some(candidates),
        work,
    )?;
    let block = root_document(&model)?;
    (block.begin.start == opener && !block.end.is_empty() && block.end.end <= close_limit)
        .then_some(block.end.end)
}

/// Locate trailing material using the same executable boundary as layout.
/// A normal single document ending at EOF needs no extra analysis.
pub(crate) fn inactive_tail(
    source: &str,
    config: &crate::Config,
    compiled: Option<&CompiledConfig>,
) -> Option<usize> {
    if !source.contains(r"\documentclass") {
        return None;
    }
    let (_, first) = document_ends(source, 0).next()?;
    if source[first..].trim().is_empty() {
        return None;
    }
    let owned = compiled
        .is_none()
        .then(|| CompiledConfig::new(config.clone()).ok())
        .flatten();
    let config = compiled.or(owned.as_ref())?;
    let (end, _) = document_prefix(
        source,
        &DocumentInput::Borrowed(source),
        config,
        0,
        None,
        None,
    )?;
    (end < source.len()).then_some(end)
}

/// A document terminator inside a macro, example or verbatim block cannot
/// close the root environment. Validate the candidate with the normal parser.
#[expect(
    clippy::too_many_lines,
    reason = "Prefix validation preserves candidate order and parser fallback state."
)]
fn document_prefix(
    source: &str,
    input: &DocumentInput<'_>,
    config: &CompiledConfig,
    start: usize,
    candidates: Option<&[(usize, usize)]>,
    work: Option<&mut DocumentEndWork>,
) -> Option<(usize, crate::source_model::SourceModel)> {
    let mut work = work;
    if !source.contains(r"\documentclass") {
        return None;
    }
    let content_end = source.trim_end().len();
    let prefix_end = |end: usize| {
        end + if source[end..].starts_with("\r\n") {
            2
        } else {
            usize::from(source[end..].starts_with('\n'))
        }
    };
    let indexed_candidates = candidates.is_some();
    let discovered;
    let candidates = if let Some(candidates) = candidates {
        candidates
    } else {
        // The ordinary single-document path only needs the final candidate
        // for its fast validation. Materialize all candidates only if the
        // parser later needs to inspect unparseable trailing input.
        discovered = vec![document_ends(source, start).last()?];
        discovered.as_slice()
    };
    let first = candidates.partition_point(|(at, _)| *at < start);
    let candidates = &candidates[first..];
    let (_, last) = candidates.last().copied()?;
    // Include the remainder of the last candidate's physical line. A short
    // verbatim reader can close immediately after the apparent terminator.
    let limit = if last >= content_end {
        source.len()
    } else {
        syntax::line_end(source, last)
    };
    let mut prepared = None;
    if start > 0 {
        let started = work.as_ref().map(|_| Instant::now());
        let single_prefix = indexed_candidates
            && candidates.len() == 1
            && (last >= content_end || prefix_end(last) == limit)
            && !config.config.syntax.has_character_imports()
            && !crate::source_model::SourceModel::has_anchored_loader_events(&config.config);
        let hidden = if single_prefix {
            prepared = crate::source_model::DocumentProbe::new(&source[..limit], config).ok();
            prepared
                .as_ref()
                .is_some_and(|probe| syntax::is_protected(candidates[0].0, probe.ranges()))
        } else {
            syntax::declaration_export_protection(
                &source[..limit],
                &config.config,
                Some(config.compiled_syntax()),
            )
            .is_ok_and(|ranges| {
                candidates
                    .iter()
                    .all(|(at, _)| syntax::is_protected(*at, &ranges))
            })
        };
        if let Some(work) = work.as_deref_mut() {
            work.record_protection_scan(limit, started.map(|started| started.elapsed()));
        }
        if single_prefix && prepared.is_none() {
            return None;
        }
        if hidden {
            if let Some(work) = work.as_deref_mut() {
                work.record_local_skip(candidates.len());
            }
            return None;
        }
    }
    if let Some(work) = work.as_deref_mut() {
        work.record_project_fallback();
    }
    let started = work.as_ref().map(|_| Instant::now());
    let model = prepared.map_or_else(
        || input.analyze(&source[..limit], config),
        crate::source_model::DocumentProbe::analyze,
    );
    if let Some(work) = work.as_deref_mut() {
        work.record_model_scan(limit, started.map(|started| started.elapsed()));
    }
    if let Some(close) = root_document(&model).map(|block| &block.end)
        && source[close.clone()].starts_with(r"\end")
        && matches!(syntax::env_after_command(source, "end", close.start + 4),
            Some(("document", false, end)) if end == close.end)
    {
        let tail = if close.end >= content_end {
            source.len()
        } else {
            prefix_end(close.end)
        };
        if tail == limit {
            return Some((limit, model));
        }
        let started = work.as_ref().map(|_| Instant::now());
        let prefix = input.analyze(&source[..tail], config);
        if let Some(work) = work.as_deref_mut() {
            work.record_model_scan(tail, started.map(|started| started.elapsed()));
        }
        if root_document(&prefix).map(|block| &block.end) == Some(close) {
            return Some((tail, prefix));
        }
    }

    // A real document may be followed by unparseable material. Validate its
    // prefix independently, keeping reader spans from the untruncated line.
    let protected = model.lexical_protection();
    let fallback_candidates;
    let candidates = if indexed_candidates {
        candidates
    } else {
        fallback_candidates = document_ends(source, start).collect::<Vec<_>>();
        &fallback_candidates
    };
    for &(at, end) in candidates.iter().filter(|(_, end)| *end < content_end) {
        let i = protected.partition_point(|r| r.end <= at);
        if protected
            .get(i)
            .is_some_and(|r| r.contains(&at) && r.len() < limit)
        {
            continue;
        }
        let tail = prefix_end(end);
        if tail == limit {
            if root_document(&model).is_some_and(|block| block.end == (at..end)) {
                return Some((tail, model));
            }
            continue;
        }
        let started = work.as_ref().map(|_| Instant::now());
        let prefix = input.analyze(&source[..tail], config);
        if let Some(work) = work.as_deref_mut() {
            work.record_model_scan(tail, started.map(|started| started.elapsed()));
        }
        if root_document(&prefix).map(|block| &block.end) == Some(&(at..end)) {
            return Some((tail, prefix));
        }
    }
    (limit == source.len()).then_some((limit, model))
}

/// Detail level for formatting trace information.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TraceLevel {
    /// Collects no stage trace information.
    Off,
    /// Collects stage-level trace information.
    Stages,
    /// Collects stage- and detail-level trace information.
    Detailed,
}

/// Formatting result with optional trace information.
pub struct FormatReport {
    /// Formatted document output.
    pub output: FormatOutput,
    /// Trace records for each formatting stage.
    pub stages: Vec<StageTrace>,
    /// Fine-grained formatting trace records.
    pub details: Vec<crate::trace::DetailTrace>,
}

/// Format borrowed or shared input with the requested trace level.
///
/// # Errors
/// Returns an error when parsing or formatting fails.
pub fn format_input(
    input: DocumentInput<'_>,
    kind: FileKind,
    config: &CompiledConfig,
    level: TraceLevel,
) -> Result<FormatReport, FormatError> {
    let mut stages = Vec::new();
    let mut details = crate::trace::DetailJournal::default();
    let output = crate::format_error::recover(|| {
        format_document_impl(
            input,
            kind,
            config,
            (level != TraceLevel::Off).then_some(&mut stages),
            (level == TraceLevel::Detailed).then_some(&mut details),
        )
    })??;
    Ok(FormatReport {
        output,
        stages,
        details: details.records,
    })
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn apply_pangu_only(
    source: &str,
    config: &CompiledConfig,
) -> Result<FormatOutput, FormatError> {
    let mut settings = config.config.clone();
    settings.whitespace.pangu = true;
    settings.whitespace.normalize_punctuation = false;
    let pangu =
        CompiledConfig::new(settings).map_err(|error| FormatError::Syntax(error.to_string()))?;
    let input = DocumentInput::Borrowed(source);
    let end =
        document_prefix(source, &input, &pangu, 0, None, None).map_or(source.len(), |(end, _)| end);
    let mut parsing = ParseContext::new(&pangu);
    let mut edits =
        crate::wrap::prose_spacing(&source[..end], &pangu, &mut parsing, true, true)?.edits;
    edits.keep_insertions_only();
    let mut text = edits.apply_first_wins(&source[..end])?;
    text.push_str(&source[end..]);
    Ok(FormatOutput {
        text,
        diagnostics: Vec::new(),
    })
}

fn input_line_reader(model: &crate::source_model::SourceModel) -> Option<Range<usize>> {
    let source = model.source();
    source.match_indices(r"\inputlineno").find_map(|(at, _)| {
        let ("inputlineno", end) = model.control_at(at)? else {
            return None;
        };
        if syntax::is_protected(at, model.opaque_ranges())
            || syntax::is_protected(at, model.stored_argument_ranges())
            || model
                .invocation_rule(at)
                .is_some_and(|rule| rule.origin != crate::source_model::RuleOrigin::Builtin)
            || model.declarations().iter().any(|declaration| {
                declaration.name == "inputlineno" && declaration.span.contains(&at)
            })
        {
            return None;
        }
        Some(at..end)
    })
}

fn physical_layout(text: &str) -> impl Iterator<Item = u8> + '_ {
    text.strip_suffix('\n')
        .unwrap_or(text)
        .bytes()
        .filter(|byte| !matches!(byte, b' ' | b'\t' | b'\r'))
}

fn format_document_impl(
    input: DocumentInput<'_>,
    kind: FileKind,
    config: &CompiledConfig,
    mut trace: Option<&mut Vec<StageTrace>>,
    mut details: Option<&mut crate::trace::DetailJournal>,
) -> Result<FormatOutput, FormatError> {
    let source = input.as_ref();
    let (end, model) = if !config.config.replacement_only
        && matches!(
            kind,
            FileKind::Tex | FileKind::Tikz | FileKind::Style | FileKind::Class
        ) {
        use crate::config::ProjectDocumentEnd::{Child, Loader, Root};
        let source = match config.config.syntax.project_document_end {
            Some(Child(end) | Loader(end) | Root(end)) if kind == FileKind::Tex => {
                let suffix = source.get(end..).ok_or_else(|| {
                    FormatError::Syntax("invalid project document boundary".into())
                })?;
                let newline = if suffix.starts_with("\r\n") {
                    2
                } else {
                    usize::from(suffix.starts_with('\n'))
                };
                &source[..end + newline]
            }
            _ => source,
        };
        let (end, model) = (kind == FileKind::Tex)
            .then(|| document_prefix(source, &input, config, 0, None, None))
            .flatten()
            .unwrap_or_else(|| (source.len(), input.analyze(source, config)));
        (end, Some(model))
    } else {
        (source.len(), None)
    };
    // A prefix ends at an internal source boundary. Apply the user's
    // final-newline policy only when formatting the physical end of the file.
    let final_newline = if end == source.len() {
        config.config.output.final_newline
    } else {
        FinalNewline::Preserve
    };
    let line_reader = model.as_ref().and_then(input_line_reader);
    let result = document_stages::format_document_stages(
        &source[..end],
        kind,
        config,
        model,
        final_newline,
        trace.as_deref_mut(),
        details.as_deref_mut(),
    );
    let retain = |input: DocumentInput<'_>, diagnostics| {
        if let Some(trace) = trace {
            trace.clear();
        }
        if let Some(details) = details {
            details.records.clear();
        }
        Ok(FormatOutput {
            text: input.into_owned(),
            diagnostics,
        })
    };
    match (result, line_reader) {
        (Err(message @ (FormatError::Syntax(_) | FormatError::StructuralMismatch { .. })), _) => {
            retain(
                input,
                vec![Diagnostic {
                    severity: Severity::Error,
                    message: format!(
                        "Source retained because a formatting stage could not safely analyze an \
                            intermediate snapshot: {message}"
                    ),
                    span: 0..end,
                }],
            )
        }
        (Ok(mut output), Some(span))
            if !physical_layout(&source[..end]).eq(physical_layout(&output.text)) =>
        {
            output.diagnostics.push(Diagnostic {
                severity: Severity::Warning,
                message: r"Source retained because line changes could affect \inputlineno".into(),
                span,
            });
            retain(input, output.diagnostics)
        }
        (Ok(mut output), _) if end < source.len() => {
            if output
                .diagnostics
                .iter()
                .any(|d| d.severity == Severity::Error)
            {
                output.text = input.into_owned();
            } else {
                output.text.push_str(&source[end..]);
                output.diagnostics.push(Diagnostic {
                    severity: Severity::Warning,
                    message: "Nonexecuted source after \\end{document} retained unchanged".into(),
                    span: end..source.len(),
                });
            }
            Ok(output)
        }
        (result, _) => result,
    }
}

pub(crate) fn preferred_ending(source: &str, config: &CompiledConfig) -> &'static str {
    match config.config.output.line_ending {
        LineEnding::Lf => "\n",
        LineEnding::Crlf => "\r\n",
        LineEnding::Preserve => {
            if source.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            }
        }
    }
}

fn clean_whitespace<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    history: Option<&mut crate::edit_plan::EditHistory>,
) -> Result<DocumentInput<'s>, FormatError> {
    // Most layout stages leave trailing whitespace and blank-line runs clean.
    // Check the bytes before rebuilding semantic protection for a new snapshot.
    // Protected text can trigger this conservative check, but cannot hide work.
    if !whitespace_cleanup_needed(source, config) {
        return Ok(DocumentInput::Borrowed(source));
    }
    clean_whitespace_parsed(source, config, parsing, history)
}

fn whitespace_cleanup_needed(source: &str, config: &CompiledConfig) -> bool {
    whitespace_cleanup_in(std::iter::once(source), config)
}

fn whitespace_cleanup_in<'s>(
    pieces: impl Iterator<Item = &'s str>,
    config: &CompiledConfig,
) -> bool {
    let options = &config.config.whitespace;
    let maximum = options.blank_lines.limit();
    if !options.remove_trailing && maximum.is_none() {
        return false;
    }
    let mut blanks = 0usize;
    let mut blank = true;
    let mut trailing = false;
    let mut carriage_return = false;
    let mut has_content = false;
    for part in pieces.flat_map(|piece| piece.split_inclusive('\n')) {
        let body = part.strip_suffix('\n').unwrap_or(part);
        if !body.is_empty() {
            has_content = true;
            if carriage_return {
                blank = false;
                trailing = false;
            }
            carriage_return = body.ends_with('\r');
            let body = body.strip_suffix('\r').unwrap_or(body);
            if !body.is_empty() {
                trailing = body.ends_with([' ', '\t']);
                blank &= maximum.is_some() && trailing && body.trim_matches([' ', '\t']).is_empty();
            }
        }
        if part.ends_with('\n') {
            blanks = if blank { blanks + 1 } else { 0 };
            if options.remove_trailing && trailing || maximum.is_some_and(|limit| blanks > limit) {
                return true;
            }
            blank = true;
            trailing = false;
            carriage_return = false;
            has_content = false;
        }
    }
    has_content
        && (options.remove_trailing && trailing
            || blank && maximum.is_some_and(|limit| blanks >= limit))
}

fn clean_whitespace_parsed<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    history: Option<&mut crate::edit_plan::EditHistory>,
) -> Result<DocumentInput<'s>, FormatError> {
    let protected = &parsing.snapshot(source, false, false)?.protected;
    let mut edits = crate::edit_plan::EditPlan::new();
    let mut offset = 0usize;
    let mut blanks = 0usize;
    let maximum = config.config.whitespace.blank_lines.limit();
    for line in source.split_inclusive('\n') {
        let ending = if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        };
        let body = &line[..line.len() - ending.len()];
        let protected_line = syntax::overlaps(&(offset..offset + line.len()), protected);
        if body.trim_matches([' ', '\t']).is_empty() && !protected_line {
            blanks += 1;
            if maximum.is_some_and(|maximum| blanks > maximum) {
                edits.replace(offset..offset + line.len(), "");
                offset += line.len();
                continue;
            }
        } else {
            blanks = 0;
        }
        let trimmed = trailing_content_end(body);
        if config.config.whitespace.remove_trailing
            && trimmed < body.len()
            && !syntax::overlaps(&(offset + trimmed..offset + body.len()), protected)
        {
            edits.replace(offset + trimmed..offset + body.len(), "");
        }
        offset += line.len();
    }
    let (output, mappings) = edits.apply_borrowing_mapped(source)?;
    let output = DocumentInput::after_whitespace(source, output, parsing, &mappings);
    if let Some(history) = history {
        history.record(mappings);
    }
    Ok(output)
}

// The first whitespace character in a trailing control-space token is source
// content. TeX consumes the remaining ordinary spaces without affecting it.
fn trailing_content_end(body: &str) -> usize {
    let trimmed = body.trim_end_matches([' ', '\t']).len();
    if trimmed < body.len() && syntax::is_escaped(body, trimmed) {
        trimmed + 1
    } else {
        trimmed
    }
}

#[derive(Debug)]
struct Event<'a> {
    pos: usize,
    block: usize,
    start: bool,
    unit: &'a str,
}

struct IndentMarker {
    command: &'static str,
    environment: &'static str,
    signature: &'static [u8],
    unit_category: &'static str,
}

fn marker_indent_events<'a>(
    source: &str,
    blocks: &[Block],
    marker: &IndentMarker,
    unit: &'a str,
    events: &mut Vec<Event<'a>>,
) {
    marker_indent_events_in(source, blocks, marker, unit, events, |_| true);
}

fn previous_marker_end(source: &str, marker: &IndentMarker, mut pos: usize) -> usize {
    if marker.environment == "overprint" {
        let line = syntax::line_start(source, pos);
        if let Some(separator) = source[..line].lines().next_back()
            && separator.trim_ascii() == "%"
        {
            pos = syntax::line_start(source, line - 1);
        }
    }
    pos
}

fn marker_indent_events_in<'a>(
    source: &str,
    blocks: &[Block],
    marker: &IndentMarker,
    unit: &'a str,
    events: &mut Vec<Event<'a>>,
    eligible: impl Fn(usize) -> bool,
) {
    let mut active = BTreeMap::new();
    for (i, block) in blocks.iter().enumerate() {
        if block.name != marker.command
            || !(block.kind == BlockKind::Command
                || marker.command == "column" && block.kind == BlockKind::Environment)
        {
            continue;
        }
        let Some(parent) = block.parent.filter(|&p| {
            blocks[p].kind == BlockKind::Environment && blocks[p].name == marker.environment
        }) else {
            continue;
        };
        if !eligible(parent) {
            continue;
        }
        let limit = blocks[parent].body.end;
        let mut after = block.begin.end;
        if marker.command == "onslide" {
            after += usize::from(source.as_bytes().get(after) == Some(&b'+'));
            let Some(spec) = environment_argument_range(source, after, limit, b'd') else {
                continue;
            };
            after = spec.end;
            // A braced onslide, even on the following line, owns only its argument.
            if source
                .as_bytes()
                .get(crate::trivia::skip_until(source, after, limit))
                == Some(&b'{')
            {
                continue;
            }
        }
        if let Some(previous) = active.remove(&parent) {
            let pos = previous_marker_end(source, marker, block.begin.start);
            events.push(Event {
                pos,
                block: previous,
                start: false,
                unit: "",
            });
        }
        if block.kind != BlockKind::Command
            || !source[..block.begin.start]
                .rsplit('\n')
                .next()
                .unwrap_or("")
                .trim_matches([' ', '\t'])
                .is_empty()
        {
            continue;
        }
        // A Beamer column header is recognized on one physical line. Plot
        // options and bibliography labels may themselves span several lines.
        let header_limit = if marker.command == "column" {
            source[block.begin.end..limit]
                .find('\n')
                .map_or(limit, |n| block.begin.end + n)
        } else {
            limit
        };
        let args = signature_argument_ranges(
            source,
            after..header_limit,
            marker.signature.iter().copied(),
        );
        if marker.signature.ends_with(b"g")
            && args
                .last()
                .is_none_or(|a| source.as_bytes()[a.start] != b'{')
        {
            continue;
        }
        let header_end = args.last().map_or(after, |a| a.end);
        let Some(end) = source[header_end..limit].find('\n').map(|n| header_end + n) else {
            continue;
        };
        let rest = source[header_end..end].trim_start_matches([' ', '\t', '\r']);
        if rest.is_empty() || rest.starts_with('%') {
            events.push(Event {
                pos: end,
                block: i,
                start: true,
                unit,
            });
            active.insert(parent, i);
        }
    }
    for (parent, last) in active {
        events.push(Event {
            pos: blocks[parent].body.end,
            block: last,
            start: false,
            unit: "",
        });
    }
}

fn indentation_unit<'a>(
    block: &Block,
    config: &'a CompiledConfig,
    spaces: &'a str,
) -> Result<&'a str, FormatError> {
    if block.name == "foreach-body"
        && matches!(block.kind, BlockKind::Group | BlockKind::MandatoryArgument)
    {
        return Ok("");
    }
    if block.kind == BlockKind::Heading
        && !config
            .config
            .syntax
            .headings
            .get(block.name.trim_end_matches('*'))
            .is_some_and(|h| h.indent)
    {
        return Ok("");
    }
    if block.kind == BlockKind::Environment
        && let Some(pattern) = &config.syntax.environment
        && !match pattern.as_ref() {
            crate::syntax::CompiledRegex::Fast(re) => Ok(re.is_match(&block.name)),
            crate::syntax::CompiledRegex::Backtrack(re) => re
                .is_match(block.name.as_str())
                .map_err(|e| FormatError::Syntax(e.to_string())),
        }?
    {
        return Ok("");
    }
    Ok(config
        .config
        .indent
        .unit_with_spaces(block.kind.category(), &block.name, spaces))
}

pub(crate) fn indent_after_arguments(
    source: &str,
    config: &CompiledConfig,
    kind: FileKind,
    parsing: &mut ParseContext<'_>,
    arguments: &[Range<usize>],
) -> Result<String, FormatError> {
    indentation::indent_with_argument_ranges(source, kind, config, parsing, arguments, None)
        .map(DocumentInput::into_owned)
}

fn has_filecontents_ancestor(block: &Block, blocks: &[Block], config: &CompiledConfig) -> bool {
    let mut parent = block.parent;
    while let Some(i) = parent {
        if blocks[i].kind == BlockKind::Environment
            && config
                .config
                .protect
                .file_contents
                .iter()
                .any(|name| name == blocks[i].name.as_str())
        {
            return true;
        }
        parent = blocks[i].parent;
    }
    false
}

// `o` is a bracketed option, `O` is an option that must be token-adjacent,
// `m` is a mandatory TeX argument, and `p` is a picture dimension pair. Known
// signatures avoid confusing first-cell groups or brackets with arguments.
pub(crate) fn environment_signature(name: &str) -> Option<&'static str> {
    if let Some(signature) = crate::packages::header_signature(name) {
        return Some(signature);
    }
    if crate::config::matrix_environment(name) {
        return Some(if name.ends_with('*') { "o" } else { "" });
    }
    if let Some(signature) = paragraph_environment_signature(name) {
        return Some(signature);
    }
    Some(match name {
        "minipage" => "ooom",
        "thebibliography" => "m",
        "filecontents" | "filecontents*" | "alignedat" | "IEEEeqnarray" | "IEEEeqnarray*" => "om",
        "list" => "mm",
        "picture" => "pp",
        "math" | "split" | "cases" | "cases*" | "dcases" | "dcases*" | "rcases" | "rcases*"
        | "drcases" | "drcases*" | "document" | "abstract" | "theindex" => "",
        "table" | "table*" | "figure" | "figure*" | "enumerate*" | "itemize*" | "compactenum"
        | "compactitem" | "compactdesc" | "tikzpicture" | "scope" | "axis" | "groupplot" => "o",
        "aligned" | "gathered" => "a",
        _ => return None,
    })
}

// Standard block openings at which an inserted end-of-line space is discarded.
// Share the header grammar here so inline variants keep their own boundary rules.
fn paragraph_environment_signature(name: &str) -> Option<&'static str> {
    match name {
        "itemize" | "enumerate" | "description" => Some("o"),
        "quote" | "quotation" | "verse" | "center" | "flushleft" | "flushright" | "displaymath" => {
            Some("")
        }
        _ => match name.strip_suffix('*').unwrap_or(name) {
            "alignat" => Some("m"),
            "align" | "gather" | "multline" | "flalign" | "equation" | "eqnarray" => Some(""),
            _ => None,
        },
    }
}

fn source_environment_signature(
    name: &str,
    analysis: &SourceAnalysis<'_>,
    begin_end: usize,
) -> Option<&'static str> {
    if crate::packages::scoped_header_signature(name).is_some() {
        return analysis
            .visual_header_active(name, begin_end)
            .then(|| environment_signature(name))
            .flatten();
    }
    if analysis.declared_environments().contains(name) {
        return None;
    }
    if name == "struktogramm"
        && analysis
            .model()
            .invocation_context_at(begin_end)
            .has_package("struktex")
    {
        return Some("po");
    }
    if name == "frame" && analysis.model().document_class() == Some("beamer") {
        return Some("doogg");
    }
    environment_signature(name)
}

fn inline_math_environment(name: &str) -> bool {
    crate::packages::environments::is_math(name)
        || crate::config::matrix_environment(name)
        || matches!(
            name,
            "array"
                | "math"
                | "split"
                | "aligned"
                | "alignedat"
                | "gathered"
                | "cases"
                | "cases*"
                | "dcases"
                | "dcases*"
                | "rcases"
                | "rcases*"
                | "drcases"
                | "drcases*"
        )
}

fn environment_can_split_outer_boundaries(
    analysis: &SourceAnalysis<'_>,
    block: &Block,
    blocks: &[Block],
    config: &CompiledConfig,
    declared_environments: &std::collections::HashSet<String>,
) -> bool {
    if source_environment_signature(&block.name, analysis, block.begin.end).is_none()
        && analysis
            .box_arguments_at(&block.name, block.body.start)
            .is_none()
        || declared_environments.contains(block.name.as_str())
        || inline_math_environment(&block.name)
    {
        return false;
    }
    let mut container = false;
    let mut parent = block.parent;
    while let Some(i) = parent {
        let ancestor = &blocks[i];
        if matches!(
            ancestor.kind,
            BlockKind::Group
                | BlockKind::MandatoryArgument
                | BlockKind::OptionalArgument
                | BlockKind::NamedGroup
                | BlockKind::KeyValue
        ) || ancestor.kind == BlockKind::Special
            && matches!(
                ancestor.name.as_str(),
                "inlineMath" | "displayMath" | "displayMathTeX"
            )
            || ancestor.kind == BlockKind::Environment
                && (inline_math_environment(&ancestor.name)
                    || crate::packages::tables::is_table(&ancestor.name)
                    || matches!(
                        ancestor.name.as_str(),
                        "align"
                            | "align*"
                            | "gather"
                            | "gather*"
                            | "alignat"
                            | "alignat*"
                            | "flalign"
                            | "flalign*"
                            | "eqnarray"
                            | "eqnarray*"
                    )
                    || config
                        .config
                        .alignment
                        .rules
                        .get(ancestor.name.as_str())
                        .is_some_and(|rule| rule.enabled != Some(false)))
        {
            return false;
        }
        if ancestor.kind == BlockKind::Environment
            && (crate::packages::environments::is_block(&ancestor.name)
                || analysis
                    .box_arguments_at(&ancestor.name, ancestor.body.start)
                    .is_some()
                || matches!(
                    ancestor.name.as_str(),
                    "table"
                        | "table*"
                        | "figure"
                        | "figure*"
                        | "center"
                        | "flushleft"
                        | "flushright"
                        | "quote"
                        | "quotation"
                        | "minipage"
                        | "tcolorbox"
                        | "tikzpicture"
                        | "scope"
                ))
        {
            container = true;
        }
        parent = ancestor.parent;
    }
    !crate::packages::environments::is_box(&block.name) || container
}

fn automatic_environment_begin(
    source: &str,
    block: &Block,
    tokens: &[syntax::LayoutToken],
    paragraph_ends: &std::collections::HashSet<usize>,
    split_outer: bool,
) -> BreakMode {
    if !split_outer {
        return BreakMode::Preserve;
    }
    let pos = block.begin.start;
    if pos == 0 || source.as_bytes()[pos - 1].is_ascii_whitespace() {
        return BreakMode::Line;
    }
    let previous = tokens.get(
        tokens
            .partition_point(|token| token.span.end <= pos)
            .wrapping_sub(1),
    );
    if previous.is_some_and(|token| {
        token.kind == syntax::TokenKind::Command
            && token.span.end == pos
            && source[token.span.start + 1..token.span.end]
                .chars()
                .all(|c| c.is_ascii_alphabetic())
    }) {
        // TeX discards a control word's following line ending even if the
        // command expands to visible text. No macro meaning is assumed here.
        return BreakMode::Line;
    }
    if paragraph_ends.contains(&pos) || paragraph_environment_signature(&block.name).is_some() {
        BreakMode::Line
    } else {
        BreakMode::CommentLine
    }
}

fn automatic_environment_after(
    source: &str,
    block: &Block,
    tokens: &[syntax::LayoutToken],
    config: &CompiledConfig,
    declared_commands: &std::collections::HashSet<String>,
    split_outer: bool,
) -> BreakMode {
    if !split_outer {
        return BreakMode::Preserve;
    }
    let mut next = block.end.end;
    loop {
        while source
            .as_bytes()
            .get(next)
            .is_some_and(u8::is_ascii_whitespace)
        {
            next += 1;
        }
        if source.as_bytes().get(next) != Some(&b'%') {
            break;
        }
        next = source[next..]
            .find('\n')
            .map_or(source.len(), |offset| next + offset + 1);
    }
    let Some(token) = tokens.get(tokens.partition_point(|token| token.span.start < next)) else {
        return BreakMode::Preserve;
    };
    if token.span.start != next || token.kind != syntax::TokenKind::Command {
        return BreakMode::Preserve;
    }
    let Some((name, _)) = syntax::command_at(source, next) else {
        return BreakMode::Preserve;
    };
    let name = name.trim_end_matches('*');
    if !is_paragraph_caption(name) {
        return BreakMode::Preserve;
    }
    // Standard caption commands end the paragraph and discard trailing glue.
    // A locally redefined caption may print text in the current paragraph.
    let tight = next == block.end.end;
    if tight
        && (declared_commands.contains(name) || config.config.syntax.commands.contains_key(name))
    {
        BreakMode::CommentLine
    } else {
        BreakMode::Line
    }
}

fn is_paragraph_caption(name: &str) -> bool {
    matches!(name, "caption" | "subcaption" | "captionof")
        || crate::packages::equation_floats::bilingual_caption_signature(name).is_some()
}

fn paragraph_command_end(source: &str, block: &Block) -> Option<usize> {
    let signature = match block.name.trim_end_matches('*') {
        "caption" | "subcaption" => "om",
        "captionof" => "mom",
        _ => crate::packages::equation_floats::command_signature(
            source,
            &block.name,
            block.begin.end,
        )?,
    };
    syntax::arguments::signature_end(source, block.begin.end, signature)
}

pub(crate) fn environment_argument_range(
    source: &str,
    cursor: usize,
    limit: usize,
    slot: u8,
) -> Option<Range<usize>> {
    let mut start = cursor;
    if slot == b'O' {
        // A comment removes its line ending. TeX also discards indentation
        // on the next line, so it does not separate a tight option token.
        // Initial spaces and ordinary line endings remain real separators.
        while start < limit && source.as_bytes().get(start) == Some(&b'%') {
            start = source[start..limit]
                .find('\n')
                .map_or(limit, |offset| start + offset + 1);
            while start < limit && matches!(source.as_bytes()[start], b' ' | b'\t') {
                start += 1;
            }
        }
    } else {
        start = crate::trivia::skip_until(source, cursor, limit);
    }
    if start >= limit {
        return None;
    }
    let end = match slot {
        b'a' => syntax::balanced_end(source, start, b'[', b']')
            .filter(|&end| !bracketed_formula(source, cursor, start, end, limit)),
        b'o' | b'O' => syntax::balanced_end(source, start, b'[', b']'),
        b'p' => syntax::balanced_end(source, start, b'(', b')'),
        b'd' => syntax::balanced_end(source, start, b'<', b'>'),
        b'm' | b'g' if source.as_bytes()[start] == b'{' => {
            syntax::balanced_end(source, start, b'{', b'}')
        }
        b'l' => syntax::command_at(source, start)
            .filter(|(command, _)| *command == "label")
            .map(|(_, end)| end),
        b'm' if source.as_bytes()[start] == b'\\' => {
            syntax::command_at(source, start).map(|(token, mut end)| {
                // A control word is one mandatory argument token; a
                // following star is a separate token in TeX.
                if token.len() > 1 && token.ends_with('*') {
                    end -= 1;
                }
                end
            })
        }
        b'm' if source.as_bytes()[start] != b'}' => {
            Some(start + source[start..].chars().next()?.len_utf8())
        }
        _ => None,
    };
    end.filter(|end| *end <= limit).map(|end| start..end)
}

pub(crate) fn configured_environment_argument_ranges(
    source: &str,
    body: Range<usize>,
    rule: &crate::config::EnvironmentArguments,
) -> Vec<Range<usize>> {
    if let Some(signature) = rule
        .signature
        .as_deref()
        .filter(|signature| crate::syntax::xparse::extended(signature))
    {
        return crate::syntax::xparse::Signature::parse(signature)
            .and_then(|signature| signature.ranges(source, body))
            .unwrap_or_default();
    }
    signature_argument_ranges(source, body, rule.slots())
}

pub(crate) fn signature_argument_ranges(
    source: &str,
    body: Range<usize>,
    slots: impl Iterator<Item = u8>,
) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut cursor = body.start;
    for slot in slots {
        match environment_argument_range(source, cursor, body.end, slot) {
            Some(range) => {
                cursor = range.end;
                ranges.push(range);
            }
            None if slot == b'm' => break,
            None => (),
        }
    }
    ranges
}

pub(crate) fn environment_header_end(
    source: &str,
    body: Range<usize>,
    name: &str,
    config: &crate::Config,
    analysis: &SourceAnalysis<'_>,
) -> usize {
    let next_argument = |cursor: usize, slot: u8| {
        environment_argument_range(source, cursor, body.end, slot).map(|range| range.end)
    };
    let mut cursor = body.start;
    let configured_rule = config.syntax.environment_arguments.get(name).filter(|_| {
        !config
            .syntax
            .inferred_environment_arguments
            .contains_key(name)
    });
    let source_rule = if configured_rule.is_some() {
        None
    } else {
        analysis.box_arguments_at(name, body.start)
    };
    if let Some(rule) = configured_rule.or(source_rule.as_deref()) {
        if rule
            .signature
            .as_deref()
            .is_some_and(crate::syntax::xparse::extended)
        {
            return configured_environment_argument_ranges(source, body, rule)
                .last()
                .map_or(cursor, |range| range.end);
        }
        for slot in rule.slots() {
            match next_argument(cursor, slot) {
                Some(end) => cursor = end,
                None if slot == b'm' => break,
                None => (),
            }
        }
    } else {
        // Unknown environments may have a leading option. Their mandatory
        // parameters require a configured signature to avoid consuming body.
        let signature =
            source_environment_signature(name, analysis, body.start).and_then(|signature| {
                crate::packages::scoped_invocation_signature(source, body.start, name)
                    .or_else(|| {
                        crate::packages::links_color_columns::invocation_signature(
                            source, body.start, name,
                        )
                    })
                    .or_else(|| {
                        crate::packages::classes::invocation_signature(source, body.clone(), name)
                    })
                    .or(Some(signature))
            });
        if signature.is_some() && matches!(name, "tabu" | "longtabu") {
            return crate::packages::tables::tabu_column_spec(source, body.clone())
                .map_or(body.start, |range| range.end);
        }
        for slot in signature.unwrap_or("o").bytes() {
            match next_argument(cursor, slot) {
                Some(end) => cursor = end,
                None if slot == b'm' => break,
                None => (),
            }
        }
    }
    cursor
}

// Row modifiers use TeX's whitespace-skipping lookahead. Consume them before
// adding a boundary, including options written after a comment or line ending.
pub(crate) fn row_terminator_end(
    source: &str,
    start: usize,
    limit: usize,
    allow_star: bool,
) -> usize {
    let trivia_end = |mut pos: usize| {
        let mut line_start = false;
        loop {
            while pos < limit {
                match source.as_bytes()[pos] {
                    b' ' | b'\t' | b'\r' => pos += 1,
                    b'\n' if line_start => return pos,
                    b'\n' => {
                        line_start = true;
                        pos += 1;
                    }
                    _ => break,
                }
            }
            if pos >= limit || source.as_bytes()[pos] != b'%' {
                return pos;
            }
            pos = source[pos..limit]
                .find('\n')
                .map_or(limit, |offset| pos + offset + 1);
            line_start = true;
        }
    };
    let mut end = start;
    let next = trivia_end(end);
    if allow_star && next < limit && source.as_bytes()[next] == b'*' {
        end = next + 1;
    }
    let next = trivia_end(end);
    if next < limit
        && source.as_bytes()[next] == b'['
        && let Some(option_end) = syntax::balanced_end(source, next, b'[', b']')
        && option_end <= limit
        && !bracketed_formula(source, end, next, option_end, limit)
    {
        end = option_end;
    }
    end
}

pub(crate) fn bracketed_formula(
    source: &str,
    cursor: usize,
    start: usize,
    end: usize,
    limit: usize,
) -> bool {
    if end > limit || end <= start + 1 || !source[cursor..start].contains('\n') {
        return false;
    }
    let tail = &source[end..limit];
    let contents = source[start + 1..end - 1].trim_start();
    follows_with_script(tail)
        || contents.contains(',')
            && contents.starts_with(|ch: char| ch.is_alphabetic() || ch == '[')
            && tail.trim_start().starts_with(['&', '+', '-', '='])
}

pub(crate) fn follows_with_script(tail: &str) -> bool {
    tail.trim_start_matches([' ', '\t']).starts_with(['_', '^'])
}

fn structural_bracket_events(source: &str, blocks: &[Block]) -> BTreeMap<usize, bool> {
    // Synthetic loop parents can follow their children. Resolve each role
    // once with an iterative ancestor walk, keeping deep inputs linear.
    // 0 = unknown, 1 = visiting, 2 = ordinary, 3 = command option.
    let mut option_scopes = vec![0u8; blocks.len()];
    let mut pending = Vec::new();
    for index in 0..blocks.len() {
        if option_scopes[index] >= 2 {
            continue;
        }
        let mut current = Some(index);
        let actual_option = loop {
            let Some(index) = current.filter(|&index| index < blocks.len()) else {
                break false;
            };
            match option_scopes[index] {
                1 | 2 => break false,
                3 => break true,
                _ => (),
            }
            option_scopes[index] = 1;
            pending.push(index);
            let block = &blocks[index];
            if block.kind == BlockKind::OptionalArgument {
                break block
                    .parent
                    .and_then(|parent| blocks.get(parent))
                    .is_some_and(|parent| {
                        matches!(parent.kind, BlockKind::Command | BlockKind::Heading)
                    });
            }
            current = block.parent;
        };
        while let Some(index) = pending.pop() {
            option_scopes[index] = if actual_option { 3 } else { 2 };
        }
    }
    let mut events = BTreeMap::new();
    for (index, block) in blocks.iter().enumerate() {
        if option_scopes[index] == 3
            && source.as_bytes().get(block.begin.start) == Some(&b'[')
            && source.as_bytes().get(block.end.start) == Some(&b']')
        {
            events.insert(block.begin.start, true);
            events.insert(block.end.start, false);
        }
    }
    events
}

struct BoundaryIndex<'a, 's> {
    config: &'a CompiledConfig,
    analysis: &'a SourceAnalysis<'s>,
    environments: BTreeMap<usize, usize>,
    brackets: BTreeMap<usize, bool>,
    headers: Vec<usize>,
    filecontents_ancestors: Vec<bool>,
}

impl<'a, 's> BoundaryIndex<'a, 's> {
    fn new(
        source: &str,
        blocks: &[Block],
        config: &'a CompiledConfig,
        analysis: &'a SourceAnalysis<'s>,
    ) -> Self {
        Self {
            config,
            analysis,
            environments: environment_index(blocks),
            brackets: structural_bracket_events(source, blocks),
            filecontents_ancestors: filecontents_ancestry(blocks, config),
            headers: blocks
                .iter()
                .map(|block| {
                    if block.kind == BlockKind::Environment {
                        let parsed = environment_header_end(
                            source,
                            block.body.clone(),
                            &block.name,
                            &config.config,
                            analysis,
                        );
                        opening_line::titled_header(source, block, parsed, &config.config)
                            .unwrap_or(parsed)
                    } else {
                        block.begin.end
                    }
                })
                .collect(),
        }
    }

    const fn environments(&self) -> &BTreeMap<usize, usize> {
        &self.environments
    }

    const fn brackets(&self) -> &BTreeMap<usize, bool> {
        &self.brackets
    }

    fn header(&self, index: usize) -> usize {
        self.headers[index]
    }
}

// Resolve each parent link once, including trees whose parents appear later in
// the block array. Boundary decisions then use constant-time ancestry queries.
fn filecontents_ancestry(blocks: &[Block], config: &CompiledConfig) -> Vec<bool> {
    let mut known: Vec<Option<bool>> = blocks
        .iter()
        .map(|block| {
            (block.kind == BlockKind::Environment
                && config
                    .config
                    .protect
                    .file_contents
                    .iter()
                    .any(|name| name == block.name.as_str()))
            .then_some(true)
        })
        .collect();
    if known.iter().all(Option::is_none) {
        return vec![false; blocks.len()];
    }
    let mut path = Vec::new();
    for index in 0..blocks.len() {
        let mut current = Some(index);
        let inside = loop {
            let Some(next) = current else { break false };
            if let Some(inside) = known[next] {
                break inside;
            }
            path.push(next);
            current = blocks[next].parent;
        };
        while let Some(next) = path.pop() {
            known[next] = Some(inside);
        }
    }
    blocks
        .iter()
        .map(|block| {
            block
                .parent
                .is_some_and(|parent| known[parent] == Some(true))
        })
        .collect()
}

fn environment_index(blocks: &[Block]) -> BTreeMap<usize, usize> {
    blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| block.kind == BlockKind::Environment)
        .map(|(index, block)| (block.begin.start, index))
        .collect()
}

pub(crate) fn next_plain_row_break(source: &str, end: usize, limit: usize) -> Option<usize> {
    let rest = source.get(end..limit)?.trim_start_matches([' ', '\t']);
    let rest = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
        .unwrap_or(rest)
        .trim_start_matches([' ', '\t']);
    let next = limit - rest.len();
    if !rest.starts_with(r"\\") || row_terminator_end(source, next + 2, limit, true) != next + 2 {
        return None;
    }
    Some(next)
}

#[expect(
    clippy::too_many_lines,
    reason = "Row separators and surrounding trivia share a boundary cursor."
)]
fn row_boundaries(
    source: &str,
    tokens: &[syntax::LayoutToken],
    blocks: &[Block],
    declared_environments: &std::collections::HashSet<String>,
    index: &BoundaryIndex<'_, '_>,
    protected: &[Range<usize>],
    edits: &mut crate::edit_plan::EditPlan<'_>,
) -> Vec<(usize, BreakMode, EditOrigin)> {
    use syntax::TokenKind;
    let config = index.config;
    let analysis = index.analysis;
    let environments = index.environments();
    let mut stack = Vec::new();
    let brackets = index.brackets();
    let mut depth = 0usize;
    let mut skip_until = 0usize;
    let mut output = Vec::new();
    let mut previous_colchunk: Option<(usize, usize)> = None;
    for token in tokens {
        if token.span.start < skip_until {
            continue;
        }
        match token.kind {
            TokenKind::BeginEnvironment => {
                if let Some(&i) = environments.get(&token.span.start) {
                    let header = index.header(i);
                    stack.push((i, depth));
                    skip_until = header;
                }
            }
            TokenKind::EndEnvironment => {
                if stack
                    .last()
                    .is_some_and(|&(i, _)| blocks[i].end.start == token.span.start)
                {
                    stack.pop();
                }
            }
            TokenKind::OpenBrace
            | TokenKind::CloseBrace
            | TokenKind::OpenBracket
            | TokenKind::CloseBracket => {
                update_delimiter_depth(&mut depth, token, brackets);
            }
            TokenKind::Command if &source[token.span.clone()] == r"\colchunk" => {
                let at = token.span.start;
                if let Some(("colchunk", end)) = syntax::command_at(source, at) {
                    let context = analysis.model().invocation_context_at(at);
                    if context.has_package("parcolumns")
                        && context.environment() == Some("parcolumns")
                        && stack.last().is_some_and(|(index, baseline)| {
                            blocks[*index].name == "parcolumns" && depth == *baseline
                        })
                        && !analysis.declared_commands().contains("colchunk")
                        && !config.config.syntax.commands.contains_key("colchunk")
                        && !syntax::is_protected(at, protected)
                    {
                        let args =
                            signature_argument_ranges(source, end..source.len(), "om".bytes());
                        let option_count = args
                            .iter()
                            .filter(|arg| source.as_bytes()[arg.start] == b'[')
                            .count();
                        let body = args.iter().find(|arg| source.as_bytes()[arg.start] == b'{');
                        if option_count <= 1
                            && let Some(body) = body
                        {
                            let (env_index, previous_end) = previous_colchunk
                                .filter(|(env_index, _)| {
                                    blocks[*env_index].body.start <= at
                                        && at < blocks[*env_index].body.end
                                })
                                .unwrap_or((usize::MAX, 0));
                            let env_index = stack.last().map_or(env_index, |(index, _)| *index);
                            if previous_end > 0 && env_index != usize::MAX && previous_end <= at {
                                let gap = &source[previous_end..at];
                                if gap.bytes().all(|byte| byte.is_ascii_whitespace()) {
                                    let mode = if gap.is_empty() {
                                        BreakMode::CommentLine
                                    } else {
                                        BreakMode::Line
                                    };
                                    output.push((at, mode, EditOrigin::Layout));
                                }
                            }
                            previous_colchunk = Some((env_index, body.end));
                        }
                    } else if context.environment() != Some("parcolumns") {
                        previous_colchunk = None;
                    }
                }
            }
            TokenKind::Command
                if matches!(
                    &source[token.span.clone()],
                    "\\\\" | "\\tabularnewline" | "\\tabularnewline*"
                ) =>
            {
                let Some(&(i, baseline)) = stack.last() else {
                    continue;
                };
                if depth != baseline {
                    continue;
                }
                let block = &blocks[i];
                let origin = row_break_origin(config, &block.name);
                let explicit = origin.priority() > 0;
                if !explicit
                    && (block.name == "exe"
                        || crate::packages::gb4e::sublist(&block.name)
                            && stack.iter().any(|&(j, _)| blocks[j].name == "exe"))
                    && let Some(should_break) = gloss_row_break(source, token)
                {
                    if should_break {
                        output.push((token.span.end, BreakMode::Line, origin));
                    }
                    continue;
                }

                if !explicit && index.filecontents_ancestors[i] {
                    continue;
                }
                let Some(rule) = config.config.breaks.rule("environment", &block.name) else {
                    continue;
                };
                let end = row_terminator_end(
                    source,
                    token.span.end,
                    block.body.end,
                    !source[token.span.clone()].ends_with('*'),
                );
                skip_until = end;
                if !explicit
                    && rule.row == BreakMode::Line
                    && crate::alignment::is_tabular_environment(&block.name)
                    && end == token.span.end
                    && &source[token.span.clone()] == r"\\"
                    && let Some(next) = next_plain_row_break(source, end, block.body.end)
                    && !syntax::is_protected(next, protected)
                    && !syntax::is_protected(token.span.start, protected)
                {
                    if &source[end..next] != " " {
                        edits.replace_from(origin, end..next, " ");
                    }
                    continue;
                }
                let adjacency = !explicit
                    && (source_environment_signature(&block.name, analysis, block.begin.end)
                        .is_none()
                        || declared_environments.contains(block.name.as_str()));
                let mode = if adjacency
                    && rule.row == BreakMode::Line
                    && source
                        .as_bytes()
                        .get(end)
                        .is_some_and(|b| !b.is_ascii_whitespace())
                {
                    BreakMode::CommentLine
                } else {
                    rule.row
                };
                output.push((end, mode, origin));
            }
            _ => (),
        }
    }
    output
}

fn row_break_origin(config: &CompiledConfig, name: &str) -> EditOrigin {
    if config.config.breaks.rules.contains_key(name) {
        EditOrigin::Named
    } else if config.config.breaks.categories.contains_key("environment") {
        EditOrigin::Category
    } else {
        EditOrigin::TableRow
    }
}

fn gloss_row_break(source: &str, token: &syntax::LayoutToken) -> Option<bool> {
    let start = syntax::line_start(source, token.span.start);
    let line = source[start..].split('\n').next()?;
    crate::packages::gb4e::row_count(line)?;
    let end = token.span.end - start;
    Some(
        crate::packages::gb4e::compact_breaks(line).is_some_and(|ends| ends.contains(&end))
            && !line[end..].trim_start().starts_with('%'),
    )
}

pub(crate) fn comment_position(line: &str) -> Option<usize> {
    let mut pos = 0usize;
    while pos < line.len() {
        match line.as_bytes()[pos] {
            b'\\' => pos = syntax::command_at(line, pos).map_or(pos + 1, |(_, end)| end),
            b'%' => return Some(pos),
            _ => {
                pos += line[pos..]
                    .chars()
                    .next()
                    .expect("valid position")
                    .len_utf8();
            }
        }
    }
    None
}

fn update_delimiter_depth(
    depth: &mut usize,
    token: &syntax::LayoutToken,
    brackets: &BTreeMap<usize, bool>,
) {
    use syntax::TokenKind;
    match token.kind {
        TokenKind::OpenBrace => *depth += 1,
        TokenKind::CloseBrace => *depth = depth.saturating_sub(1),
        TokenKind::OpenBracket | TokenKind::CloseBracket => match brackets.get(&token.span.start) {
            Some(true) => *depth += 1,
            Some(false) => *depth = depth.saturating_sub(1),
            None => (),
        },
        _ => (),
    }
}
