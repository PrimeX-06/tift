//! Documented TeX source and installation-script layout.

use std::ops::Range;

use crate::code_layout::{self, Opaque};
use crate::config::{FinalNewline, SpecialRule};
use crate::source_model::SourceModel;
use crate::wrap::{self, Stage};
use crate::{CompiledConfig, FileKind, FormatError, FormatOutput, Severity};

pub fn format_docstrip(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
) -> Result<FormatOutput, FormatError> {
    let mut protection = config.config.clone();
    if config.config.code.expl3 {
        protection.protect.expl3 = false;
    }
    let (mut ranges, diagnostics) = crate::syntax::protected_ranges_with_diagnostics(
        source,
        &protection,
        Some(&config.syntax),
    )?;
    let class = if kind == FileKind::Dtx {
        SourceModel::with_ranges(source, &config.config, &ranges)
            .document_class()
            .map(str::to_owned)
    } else {
        None
    };
    if kind == FileKind::Ins {
        ranges.extend(preamble_ranges(source, &ranges));
    }
    let opaque = Opaque::new(source, ranges);
    let mut settings = protection;
    // Documentation, macrocode and guard lines are parts of one physical
    // file. Only the enclosing document can apply its final-newline policy.
    settings.output.final_newline = FinalNewline::Preserve;
    settings.code.algorithm2e = false;
    settings.code.expl3 = false;
    settings.math.enabled = false;
    settings.wrap.mode = "preserve".into();
    settings.wrap.collapse_spaces = false;
    settings.sentences.enabled = false;
    settings.protect.expl3 = true;
    settings.replacements.clear();
    settings
        .syntax
        .commands
        .entry("generate".into())
        .or_default()
        .arguments = Some(1);
    let structural = CompiledConfig::try_new(settings)
        .map_err(|error| FormatError::Syntax(error.to_string()))?;
    let input = opaque.source();
    let formatted = if kind == FileKind::Dtx {
        let documentation = documentation_config(class.as_deref(), &structural)?;
        let mut code = config.config.clone();
        code.output.final_newline = FinalNewline::Preserve;
        code.replacements.clear();
        let code = CompiledConfig::try_new(code)
            .map_err(|error| FormatError::Syntax(error.to_string()))?;
        format_dtx_structure(input, documentation.as_ref().unwrap_or(&structural), &code)?
    } else {
        crate::format(input, FileKind::Style, &structural)?.text
    };
    let restored = opaque.restore(&formatted).ok_or_else(|| {
        FormatError::Syntax("docstrip layout could not retain an opaque source region".into())
    })?;
    let mut output = match restored {
        std::borrow::Cow::Owned(restored) => restored,
        std::borrow::Cow::Borrowed(_) => formatted,
    };
    if kind != FileKind::Dtx
        && let std::borrow::Cow::Owned(formatted) =
            code_layout::format_code(&output, kind, config)?.text
    {
        output = formatted;
    }
    if !source.ends_with('\n') {
        output.truncate(output.trim_end_matches(['\r', '\n']).len());
    }
    Ok(FormatOutput {
        text: output,
        diagnostics,
    })
}

pub fn documentation_config(
    class: Option<&str>,
    config: &CompiledConfig,
) -> Result<Option<CompiledConfig>, FormatError> {
    let Some(delimiter) = crate::packages::documents::documentation_short_verbatim(class) else {
        return Ok(None);
    };
    if config
        .config
        .syntax
        .special
        .iter()
        .any(|rule| rule.begin == delimiter)
    {
        return Ok(None);
    }
    let mut settings = config.config.clone();
    settings.syntax.special.push(SpecialRule {
        name: "ltxdocShortVerb".into(),
        begin: delimiter.into(),
        end: delimiter.into(),
        verbatim: true,
        ..Default::default()
    });
    CompiledConfig::try_new(settings)
        .map(Some)
        .map_err(|error| FormatError::Syntax(error.to_string()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MacrocodeBoundary {
    Begin,
    End,
}

pub fn macrocode_boundary(line: &str) -> Option<MacrocodeBoundary> {
    let body = line
        .trim_start_matches([' ', '\t'])
        .strip_prefix('%')?
        .trim_start();
    if body.starts_with("\\begin{macrocode}") || body.starts_with("\\begin{macrocode*}") {
        Some(MacrocodeBoundary::Begin)
    } else if body.starts_with("\\end{macrocode}") || body.starts_with("\\end{macrocode*}") {
        Some(MacrocodeBoundary::End)
    } else {
        None
    }
}

fn format_dtx_structure(
    source: &str,
    documentation_config: &CompiledConfig,
    code_config: &CompiledConfig,
) -> Result<String, FormatError> {
    let mut output = String::new();
    let mut code = String::new();
    let mut documentation = String::new();
    let flush_code = |output: &mut String, code: &mut String| -> Result<(), FormatError> {
        if code.is_empty() {
            return Ok(());
        }
        match crate::format(code, FileKind::Style, code_config) {
            Ok(formatted) => output.push_str(&formatted.text),
            Err(FormatError::Syntax(_)) => output.push_str(code),
            Err(error) => return Err(error),
        }
        code.clear();
        Ok(())
    };
    let flush_documentation =
        |output: &mut String, documentation: &mut String| -> Result<(), FormatError> {
            if documentation.is_empty() {
                return Ok(());
            }
            let stripped: String = documentation
                .split_inclusive('\n')
                .map(|line| {
                    let body = &line[1..];
                    body.strip_prefix(' ').unwrap_or(body)
                })
                .collect();
            match crate::format(&stripped, FileKind::Tex, documentation_config) {
                Ok(formatted)
                    if !formatted
                        .diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.severity == Severity::Error) =>
                {
                    for line in formatted.text.split_inclusive('\n') {
                        output.push('%');
                        if !line.trim_matches(['\r', '\n']).is_empty() {
                            output.push(' ');
                        }
                        output.push_str(line);
                    }
                }
                Ok(_) | Err(FormatError::Syntax(_)) => output.push_str(documentation),
                Err(error) => return Err(error),
            }
            documentation.clear();
            Ok(())
        };
    let mut macrocode = false;
    for line in source.split_inclusive('\n') {
        if let Some(boundary) = macrocode_boundary(line) {
            flush_documentation(&mut output, &mut documentation)?;
            flush_code(&mut output, &mut code)?;
            output.push_str(line);
            macrocode = boundary == MacrocodeBoundary::Begin;
            continue;
        }
        if macrocode {
            if line.starts_with("%<") {
                flush_code(&mut output, &mut code)?;
                output.push_str(line);
            } else {
                code.push_str(line);
            }
            continue;
        }
        if let Some(body) = line.strip_prefix('%') {
            flush_code(&mut output, &mut code)?;
            if body.starts_with(['%', '<']) {
                flush_documentation(&mut output, &mut documentation)?;
                output.push_str(line);
            } else {
                documentation.push_str(line);
            }
        } else {
            flush_documentation(&mut output, &mut documentation)?;
            code.push_str(line);
        }
    }
    flush_code(&mut output, &mut code)?;
    flush_documentation(&mut output, &mut documentation)?;
    Ok(output)
}

pub fn preamble_ranges(source: &str, protected: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut open = None;
    let mut cursor = 0;
    let mut protected = protected.iter().peekable();
    while cursor < source.len() {
        while protected.next_if(|range| range.end <= cursor).is_some() {}
        if let Some(range) = protected.next_if(|range| range.contains(&cursor)) {
            cursor = range.end;
        } else if source.as_bytes()[cursor] == b'%' {
            cursor = source[cursor..]
                .find('\n')
                .map_or(source.len(), |offset| cursor + offset + 1);
        } else if let Some((name, end)) = crate::syntax::command_at(source, cursor) {
            match name {
                "preamble" | "postamble" if open.is_none() => open = Some((cursor, name)),
                "endpreamble" | "endpostamble" => {
                    if let Some((start, _)) =
                        open.take_if(|(_, begin)| name.strip_prefix("end") == Some(*begin))
                    {
                        ranges.push(start..end);
                    }
                }
                _ => (),
            }
            cursor = end;
        } else {
            cursor += source[cursor..]
                .chars()
                .next()
                .expect("the cursor is before the end of the source")
                .len_utf8();
        }
    }
    if let Some((start, _)) = open {
        ranges.push(start..source.len());
    }
    ranges
}

pub fn documentation_is_active(config: &CompiledConfig) -> bool {
    config.config.wrap.mode != "preserve" || config.config.sentences.enabled
}

pub fn format_documentation(source: &str, config: &CompiledConfig) -> Result<String, FormatError> {
    if !documentation_is_active(config) {
        return Ok(source.to_owned());
    }
    let merged = code_layout::merged(code_layout::protected_ranges(source, config, false)?);
    let mut prose_config = config.config.clone();
    prose_config.wrap.columns = prose_config.wrap.columns.saturating_sub(2).max(1);
    // Only the display-column budget differs; validated patterns remain shared.
    let prose_config = CompiledConfig {
        config: prose_config,
        replacements: config.replacements.clone(),
        alignment: config.alignment.clone(),
        text: config.text.clone(),
        syntax: config.syntax.clone(),
    };
    let mut protected = merged.iter().peekable();
    let mut output = String::with_capacity(source.len());
    let mut prose = String::new();
    let mut group_start = 0;
    let mut offset = 0;
    let mut macrocode = false;
    for line in source.split_inclusive('\n') {
        let end = offset + line.len();
        while protected.next_if(|range| range.end <= offset).is_some() {}
        let boundary = macrocode_boundary(line);
        if !macrocode
            && boundary.is_none()
            && protected.peek().is_none_or(|range| range.start >= end)
            && let Some(body) = line.strip_prefix('%')
            && !body.starts_with(['%', '<'])
        {
            prose.push_str(body.strip_prefix(' ').unwrap_or(body));
        } else {
            append_prose_group(
                &mut output,
                &source[group_start..offset],
                &prose,
                &prose_config,
            )?;
            prose.clear();
            output.push_str(line);
            group_start = end;
            if let Some(boundary) = boundary {
                macrocode = boundary == MacrocodeBoundary::Begin;
            }
        }
        offset = end;
    }
    append_prose_group(&mut output, &source[group_start..], &prose, &prose_config)?;
    Ok(output)
}

fn append_prose_group(
    output: &mut String,
    original: &str,
    prose: &str,
    config: &CompiledConfig,
) -> Result<(), FormatError> {
    if original.is_empty() {
        return Ok(());
    }
    // A nested table is not a standalone prose root.
    if prose.contains("\\begin{") || prose.contains("\\end{") {
        output.push_str(original);
        return Ok(());
    }
    let formatted = wrap::format_text(prose, config, Stage::Before)
        .and_then(|text| wrap::format_text(&text, config, Stage::After));
    match formatted {
        Ok(text) => {
            for line in text.split_inclusive('\n') {
                output.push('%');
                if !line.trim_matches(['\r', '\n']).is_empty() {
                    output.push(' ');
                }
                output.push_str(line);
            }
        }
        // An environment may continue beyond an intervening guard or macrocode block.
        Err(FormatError::Syntax(_)) => output.push_str(original),
        Err(error) => return Err(error),
    }
    Ok(())
}
