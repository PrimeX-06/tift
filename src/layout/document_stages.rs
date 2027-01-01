use super::{DocumentInput, StageTrace, breaks, indentation, tex_rules};
use crate::config::{FinalNewline, LineEnding};
use crate::edit_plan::EditHistory;
use crate::parse_context::ParseContext;
use crate::{CompiledConfig, Diagnostic, FileKind, FormatError, FormatOutput, Severity, syntax};
use std::borrow::Cow;
use std::ops::Range;
use std::time::{Duration, Instant};

struct FormatterSession<'a, 't, 'd> {
    kind: FileKind,
    parsing: ParseContext<'a>,
    bom: bool,
    record_positions: bool,
    history: EditHistory,
    diagnostics: Vec<Diagnostic>,
    trace: Option<&'t mut Vec<StageTrace>>,
    details: Option<&'d mut crate::trace::DetailJournal>,
}

pub(super) fn format_document_stages(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
    model: Option<crate::source_model::SourceModel>,
    final_newline: FinalNewline,
    trace: Option<&mut Vec<StageTrace>>,
    mut details: Option<&mut crate::trace::DetailJournal>,
) -> Result<FormatOutput, FormatError> {
    let original_source = source;
    if let Some(model) = &model
        && model.has_errors()
    {
        return recover_document(source, kind, config, model, final_newline, trace, details);
    }
    let bom = source.starts_with('\u{feff}');
    if bom && let Some(journal) = details.as_deref_mut() {
        journal.history.record(vec![(0..3, 0..0)]);
    }
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let diagnostics = model
        .as_ref()
        .map_or_else(Vec::new, |model| model.diagnostics().to_vec());
    let initial_text = model.as_ref().and_then(|model| {
        let document = model.document();
        document
            .matches(source)
            .then(|| document.shared_text().clone())
    });
    let mut text = initial_text.map_or(DocumentInput::Borrowed(source), DocumentInput::Shared);
    let parsing = ParseContext::with_model(config, model);
    let record_positions = !config.config.replacement_only
        && matches!(
            kind,
            FileKind::Bibtex | FileKind::Bst | FileKind::Ist | FileKind::Dtx | FileKind::Ins
        );
    let mut stages = FormatterSession {
        kind,
        parsing,
        bom,
        record_positions,
        history: EditHistory::default(),
        diagnostics,
        trace,
        details,
    };
    text.bind(&mut stages.parsing);
    if let Cow::Owned(embedded) = stages.format_embedded_filecontents(&text)? {
        if stages.has_errors() {
            return Ok(FormatOutput {
                text: original_source.into(),
                diagnostics: stages.diagnostics,
            });
        }
        text = DocumentInput::owned(embedded);
    }
    if let Cow::Owned(replaced) = stages.replacements_before(&text)? {
        text = DocumentInput::owned(replaced);
    }
    // Completing a trailing CR creates a CRLF. Let layout see that physical
    // line ending on its first pass so blank-line limits and trimming apply.
    if final_newline == FinalNewline::Always
        && text.ends_with('\r')
        && !config.config.replacement_only
    {
        text.bind(&mut stages.parsing);
        if !syntax::is_protected(text.len() - 1, &stages.boundary_protection(&text)?) {
            let mut completed = text.to_string();
            completed.push('\n');
            text = DocumentInput::owned(completed);
        }
    }
    if !config.config.replacement_only {
        if let Some((name, formatter)) = independent_formatter(kind) {
            text = DocumentInput::owned(stages.independent_style(&text, name, formatter)?);
            if stages.has_errors() {
                return Ok(FormatOutput {
                    text: original_source.into(),
                    diagnostics: stages.diagnostics,
                });
            }
        } else if matches!(kind, FileKind::Dtx | FileKind::Ins) {
            let Some(formatted) = stages.docstrip(&text)? else {
                return Ok(FormatOutput {
                    text: original_source.into(),
                    diagnostics: stages.diagnostics,
                });
            };
            text = DocumentInput::owned(formatted);
        } else {
            text = stages.tex(text)?;
        }
    }
    text = stages.replacements_after(text)?;
    let text = stages.file_boundaries(text, source, final_newline)?;
    Ok(FormatOutput {
        text,
        diagnostics: stages.diagnostics,
    })
}

fn recover_document(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
    model: &crate::source_model::SourceModel,
    final_newline: FinalNewline,
    mut trace: Option<&mut Vec<StageTrace>>,
    mut details: Option<&mut crate::trace::DetailJournal>,
) -> Result<FormatOutput, FormatError> {
    let mut diagnostics = Vec::new();
    let text = super::stage(
        "syntax-recovery",
        source,
        &mut trace,
        &mut details,
        config,
        || {
            if let Some(output) =
                syntax::recovery::Recovery::format(source, kind, config, model, |masked, model| {
                    format_document_stages(
                        masked,
                        kind,
                        config,
                        Some(model),
                        final_newline,
                        None,
                        None,
                    )
                })
            {
                diagnostics = output.diagnostics;
                Ok(output.text)
            } else {
                diagnostics.extend_from_slice(model.diagnostics());
                Ok(model.reconstruct())
            }
        },
    )?;
    Ok(FormatOutput { text, diagnostics })
}

impl FormatterSession<'_, '_, '_> {
    fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }

    fn format_embedded_filecontents<'s>(
        &mut self,
        source: &'s str,
    ) -> Result<Cow<'s, str>, FormatError> {
        let kind = self.kind;
        let config = self.parsing.config();
        let detailed = self.details.is_some();
        if config.config.embedded.filecontents != crate::config::EmbeddedFilecontents::Preserve
            && !config.config.replacement_only
            && matches!(
                kind,
                FileKind::Tex
                    | FileKind::Tikz
                    | FileKind::Class
                    | FileKind::Style
                    | FileKind::Dtx
                    | FileKind::Ins
            )
            && source.contains("filecontents")
        {
            let embedded = super::stage_recording(
                "embedded-filecontents",
                source,
                &mut self.trace,
                &mut self.details,
                config,
                || {
                    let mut dtx_parsing;
                    let parsing = if kind == FileKind::Dtx {
                        let (ranges, _) =
                            crate::docstrip::dtx_protection(source, &config.config, config)?;
                        let model = crate::source_model::SourceModel::with_ranges(
                            source,
                            &config.config,
                            &ranges,
                        );
                        dtx_parsing = ParseContext::with_model(config, Some(model));
                        &mut dtx_parsing
                    } else {
                        &mut self.parsing
                    };
                    let text = crate::bibtex::format_embedded_filecontents(
                        source,
                        config,
                        parsing,
                        usize::from(self.bom) * 3,
                        config.config.embedded.filecontents,
                        &mut self.diagnostics,
                        (self.record_positions || detailed).then_some(&mut self.history),
                    )?;
                    Ok((text, detailed.then(|| self.history.clone())))
                },
            )?;
            Ok(Cow::Owned(embedded))
        } else {
            Ok(Cow::Borrowed(source))
        }
    }

    fn replacements_before<'s>(&mut self, source: &'s str) -> Result<Cow<'s, str>, FormatError> {
        let kind = self.kind;
        let config = self.parsing.config();
        let detailed = self.details.is_some();
        super::stage_recording(
            "replacements-before",
            source,
            &mut self.trace,
            &mut self.details,
            config,
            || {
                let mut replacements = EditHistory::default();
                let text = crate::replacements::apply_recording(
                    source,
                    kind,
                    config,
                    crate::replacements::When::Before,
                    (self.record_positions || detailed).then_some(&mut replacements),
                )?;
                if !self.record_positions {
                    return Ok((text, detailed.then_some(replacements)));
                }
                let trace_history = detailed.then(|| replacements.clone());
                self.history.append(replacements);
                Ok((text, trace_history))
            },
        )
    }

    fn independent_style(
        &mut self,
        text: &str,
        name: &'static str,
        formatter: StyleFormatter,
    ) -> Result<String, FormatError> {
        let config = self.parsing.config();
        super::stage(
            name,
            text,
            &mut self.trace,
            &mut self.details,
            config,
            || {
                let output = formatter(text, config)?;
                self.diagnostics.extend(
                    output
                        .diagnostics
                        .into_iter()
                        .map(|diagnostic| original_diagnostic(&self.history, self.bom, diagnostic)),
                );
                Ok(output.text)
            },
        )
    }

    fn docstrip(&mut self, text: &str) -> Result<Option<String>, FormatError> {
        let kind = self.kind;
        let config = self.parsing.config();
        let mut syntax_error = false;
        let formatted = super::stage(
            "docstrip",
            text,
            &mut self.trace,
            &mut self.details,
            config,
            || {
                let output = match crate::docstrip::format_docstrip(text, kind, config) {
                    Ok(output) => output,
                    Err(error) => {
                        let Some(at) = error.byte_offset().filter(|&at| text.is_char_boundary(at))
                        else {
                            return Err(error);
                        };
                        let end = at + text[at..].chars().next().map_or(0, char::len_utf8);
                        let source_start = |at| {
                            text.is_char_boundary(at).then(|| {
                                self.history.original_range(at..at).start
                                    + usize::from(self.bom) * '\u{feff}'.len_utf8()
                            })
                        };
                        self.diagnostics.push(original_diagnostic(
                            &self.history,
                            self.bom,
                            Diagnostic {
                                severity: Severity::Error,
                                span: at..end,
                                message: error.map_byte_offsets(source_start).to_string(),
                            },
                        ));
                        syntax_error = true;
                        return Ok(Cow::Borrowed(text));
                    }
                };
                self.diagnostics.extend(
                    output
                        .diagnostics
                        .into_iter()
                        .map(|diagnostic| original_diagnostic(&self.history, self.bom, diagnostic)),
                );
                Ok(Cow::Owned(output.text))
            },
        )?;
        if syntax_error {
            return Ok(None);
        }
        let mut text = DocumentInput::from(formatted);
        text.bind(&mut self.parsing);
        let math_active = crate::math_layout::is_active(&text, config);
        super::optional_stage(
            "math",
            &mut text,
            &mut self.trace,
            &mut self.details,
            config,
            math_active,
            |text| {
                crate::math_layout::format_math_with_context(text, kind, config, &mut self.parsing)
                    .map(DocumentInput::from)
            },
        )?;
        super::optional_stage(
            "docstrip-text",
            &mut text,
            &mut self.trace,
            &mut self.details,
            config,
            kind == FileKind::Dtx && crate::docstrip::documentation_is_active(config),
            |text| crate::docstrip::format_documentation(text, config).map(DocumentInput::owned),
        )?;
        Ok(Some(text.into_owned()))
    }

    fn tex<'s>(&mut self, mut text: DocumentInput<'s>) -> Result<DocumentInput<'s>, FormatError> {
        let kind = self.kind;
        let config = self.parsing.config();
        if config.config.whitespace.cleanup_stage == crate::config::CleanupStage::Both {
            text.bind(&mut self.parsing);
            super::planned_stage(
                "whitespace-before",
                &mut text,
                &mut self.trace,
                &mut self.details,
                config,
                |source, history| {
                    super::clean_whitespace(source, config, &mut self.parsing, history)
                },
            )?;
        }
        if config.config.breaks.enabled {
            text.bind(&mut self.parsing);
            super::planned_stage(
                "structure",
                &mut text,
                &mut self.trace,
                &mut self.details,
                config,
                |source, history| {
                    breaks::apply_breaks(source, kind, config, &mut self.parsing, history)
                        .map(DocumentInput::from)
                },
            )?;
        }
        text.bind(&mut self.parsing);
        super::planned_stage(
            "indentation",
            &mut text,
            &mut self.trace,
            &mut self.details,
            config,
            |source, history| {
                indentation::indent_with_argument_ranges(
                    source,
                    kind,
                    config,
                    &mut self.parsing,
                    &[],
                    history,
                )
            },
        )?;
        tex_rules::format_tex_rules(
            &mut text,
            kind,
            config,
            &mut self.parsing,
            &mut self.trace,
            &mut self.details,
        )?;
        Ok(text)
    }

    fn replacements_after<'s>(
        &mut self,
        mut text: DocumentInput<'s>,
    ) -> Result<DocumentInput<'s>, FormatError> {
        let kind = self.kind;
        let config = self.parsing.config();
        if crate::replacements::is_active(config, crate::replacements::When::After) {
            text.bind(&mut self.parsing);
            super::planned_stage(
                "replacements-after",
                &mut text,
                &mut self.trace,
                &mut self.details,
                config,
                |source, history| {
                    crate::replacements::apply_recording(
                        source,
                        kind,
                        config,
                        crate::replacements::When::After,
                        history,
                    )
                    .map(DocumentInput::from)
                },
            )?;
        } else if let Some(trace) = self.trace.as_deref_mut() {
            trace.push(StageTrace {
                name: "replacements-after",
                changed: false,
                input_bytes: text.len(),
                output_bytes: text.len(),
                elapsed: Duration::ZERO,
            });
        }
        Ok(text)
    }

    fn boundary_protection<'a>(
        &'a mut self,
        text: &str,
    ) -> Result<Cow<'a, [Range<usize>]>, FormatError> {
        let config = self.parsing.config();
        Ok(match self.kind {
            FileKind::Dtx => {
                Cow::Owned(crate::docstrip::dtx_protection(text, &config.config, config)?.0)
            }
            FileKind::Ist => Cow::Owned(crate::ist::protected_ranges(text, false)),
            FileKind::Bst => Cow::Owned(crate::bst::protected_ranges(text, false)),
            FileKind::Bibtex => Cow::Owned(crate::bibtex::protected_ranges(text)),
            _ => Cow::Borrowed(&self.parsing.snapshot(text, false, false)?.protected),
        })
    }

    fn file_boundaries(
        &mut self,
        mut text: DocumentInput<'_>,
        source: &str,
        final_newline: FinalNewline,
    ) -> Result<String, FormatError> {
        let config = self.parsing.config();
        let detailed = self.details.is_some();
        let final_started = self.trace.is_some().then(Instant::now);
        let before_final = self.details.is_some().then(|| text.clone());
        let input_bytes = text.len();
        let ending = super::preferred_ending(source, config);
        text.bind(&mut self.parsing);
        let needs_boundary_protection = config.config.output.line_ending != LineEnding::Preserve
            || final_newline == FinalNewline::Never && text.ends_with('\n')
            || final_newline == FinalNewline::Always && !text.is_empty() && !text.ends_with('\n');
        let bom = self.bom;
        let protected: Cow<'_, [Range<usize>]> = if needs_boundary_protection {
            self.boundary_protection(&text)?
        } else {
            Cow::Borrowed(&[])
        };
        let edits = boundary_edits(
            &text,
            ending,
            &protected,
            final_newline,
            config.config.output.line_ending,
            bom,
        );
        let changed = !edits.is_empty();
        let mut boundaries = crate::edit_plan::EditHistory::default();
        if changed {
            text = DocumentInput::owned(
                edits.apply_recording(&text, detailed.then_some(&mut boundaries))?,
            );
        }
        if let Some((trace, started)) = self.trace.as_deref_mut().zip(final_started) {
            if let Some((details, before)) =
                self.details.as_deref_mut().zip(before_final.as_deref())
            {
                details.record("file-boundaries", before, &text, config, Some(boundaries));
            }
            trace.push(StageTrace {
                name: "file-boundaries",
                changed,
                input_bytes,
                output_bytes: text.len(),
                elapsed: started.elapsed(),
            });
        }
        drop(before_final);
        self.parsing = ParseContext::new(config);
        Ok(text.into_owned())
    }
}

type StyleFormatter = fn(&str, &CompiledConfig) -> Result<FormatOutput, FormatError>;

const fn independent_formatter(kind: FileKind) -> Option<(&'static str, StyleFormatter)> {
    match kind {
        FileKind::Bibtex => Some(("bibtex", crate::bibtex::format_bibtex_detailed)),
        FileKind::Bst => Some(("bst", crate::bst::format_style)),
        FileKind::Ist => Some(("ist", crate::ist::format_style)),
        _ => None,
    }
}

fn boundary_edits<'e>(
    text: &str,
    ending: &'e str,
    protected: &[Range<usize>],
    final_newline: FinalNewline,
    line_ending: LineEnding,
    bom: bool,
) -> crate::edit_plan::EditPlan<'e> {
    let mut edits = crate::edit_plan::EditPlan::new();
    if bom {
        edits.replace(0..0, "\u{feff}");
    }
    let remove_trailing_endings = if final_newline == FinalNewline::Never {
        let mut start = text.len();
        while start > 0 && text.as_bytes()[start - 1] == b'\n' {
            let newline = start - 1;
            if syntax::is_protected(newline, protected) {
                break;
            }
            start -= usize::from(start >= 2 && text.as_bytes()[start - 2] == b'\r') + 1;
        }
        (start < text.len()).then_some(start..text.len())
    } else {
        None
    };
    if line_ending != LineEnding::Preserve {
        let retained_end = remove_trailing_endings
            .as_ref()
            .map_or(text.len(), |range| range.start);
        let mut offset = 0;
        for line in text.split_inclusive('\n') {
            if line.ends_with('\n') {
                let newline = offset + line.len() - 1;
                if newline < retained_end && !syntax::is_protected(newline, protected) {
                    let start = if line.ends_with("\r\n") {
                        newline - 1
                    } else {
                        newline
                    };
                    let line_end = newline + 1;
                    if &text[start..line_end] != ending {
                        edits.replace(start..line_end, ending);
                    }
                }
            }
            offset += line.len();
        }
    }
    match final_newline {
        FinalNewline::Always
            if !text.is_empty()
                && !text.ends_with('\n')
                && !syntax::is_protected(text.len() - 1, protected) =>
        {
            edits.replace(text.len()..text.len(), ending);
        }
        FinalNewline::Never => {
            if let Some(range) = remove_trailing_endings {
                edits.replace(range, "");
            }
        }
        _ => (),
    }
    edits
}

fn original_diagnostic(history: &EditHistory, bom: bool, mut diagnostic: Diagnostic) -> Diagnostic {
    let span = history.original_range(diagnostic.span);
    let start = usize::from(bom) * '\u{feff}'.len_utf8();
    diagnostic.span = span.start + start..span.end + start;
    diagnostic
}
