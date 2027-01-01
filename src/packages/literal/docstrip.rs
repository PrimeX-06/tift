//! Documented TeX source and installation-script layout.

use std::ops::Range;

use crate::code_layout::{self, Expl3Mode, Opaque};
use crate::config::{FinalNewline, SpecialRule};
use crate::source_model::SourceModel;
use crate::wrap::{self, Stage};
use crate::{CompiledConfig, FileKind, FormatError, FormatOutput, Severity};

pub fn format_docstrip(
    source: &str,
    kind: FileKind,
    config: &CompiledConfig,
) -> Result<FormatOutput, FormatError> {
    let mut protection = config.config.fragment_settings(Vec::new());
    if config.config.code.expl3 == Expl3Mode::Format {
        protection.code.expl3 = Expl3Mode::Normal;
    }
    let (mut ranges, diagnostics) = if kind == FileKind::Dtx {
        dtx_protection(source, &protection, config)?
    } else {
        crate::syntax::protected_ranges_with_diagnostics(source, &protection, Some(&config.syntax))?
    };
    let class = (kind == FileKind::Dtx)
        .then(|| {
            SourceModel::with_ranges(source, &config.config, &ranges)
                .document_class()
                .map(str::to_owned)
        })
        .flatten();
    ranges.extend(preamble_ranges(source, &ranges));
    let opaque = Opaque::new(source, ranges);
    let mut settings = protection;
    // Documentation, macrocode and guard lines are parts of one physical
    // file. Only the enclosing document can apply its final-newline policy.
    settings.output.final_newline = FinalNewline::Preserve;
    settings.code.algorithm2e = false;
    if config.config.code.expl3.protected() {
        settings.code.expl3 = Expl3Mode::Preserve;
    }
    // Size documentation alignment columns after applying the requested math spacing.
    settings.math.enabled = kind == FileKind::Dtx && config.config.math.enabled;
    settings.math.wrap = crate::math_layout::MathWrap::Preserve;
    settings.wrap.mode = crate::wrap::WrapMode::Preserve;
    settings.whitespace.collapse_spaces = false;
    settings.sentences.enabled = false;
    settings.replacements.clear();
    settings
        .syntax
        .commands
        .entry("generate".into())
        .or_default()
        .arguments = Some(1);
    let structural = config
        .fragment(crate::config::FragmentPolicy::DocstripStructure, settings)
        .map_err(|error| FormatError::Syntax(error.to_string()))?;
    let input = opaque.source();
    let formatted = if kind == FileKind::Dtx {
        let documentation = documentation_config(class.as_deref(), &structural)?;
        let mut code = config.config.fragment_settings(Vec::new());
        code.output.final_newline = FinalNewline::Preserve;
        let code = config
            .fragment(crate::config::FragmentPolicy::DocstripCode, code)
            .map_err(|error| FormatError::Syntax(error.to_string()))?;
        format_dtx_structure(input, documentation.as_ref().unwrap_or(&structural), &code)?
    } else {
        crate::format_input(
            crate::DocumentInput::Borrowed(input),
            FileKind::Style,
            &structural,
            crate::TraceLevel::Off,
        )?
        .output
        .text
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

impl CompiledConfig {
    /// Apply a literal sibling `DocInput` relationship to the selected DTX input.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    #[must_use]
    pub(crate) fn with_docinput_driver(
        &self,
        path: &std::path::Path,
        source: &str,
    ) -> Option<Self> {
        let filename = path.file_name()?.to_str()?;
        if !source.contains("{macrocode") {
            return None;
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let referenced = std::fs::read_dir(parent).ok()?.flatten().any(|entry| {
            let sibling = entry.path();
            if sibling.file_name() == path.file_name()
                || FileKind::from_path(&sibling) != Some(FileKind::Dtx)
                || !entry.file_type().is_ok_and(|kind| kind.is_file())
            {
                return false;
            }
            // Targets and driver delimiters are ASCII even in legacy encodings.
            std::fs::read(sibling)
                .is_ok_and(|data| driver_inputs(&String::from_utf8_lossy(&data), filename))
        });
        if !referenced {
            return None;
        }
        let mut config = self.config.clone();
        config.docinput_listing = true;
        Some(Self {
            config,
            replacements: self.replacements.clone(),
            alignment: self.alignment.clone(),
            text: self.text.clone(),
            syntax: self.syntax.clone(),
        })
    }
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn driver_inputs(source: &str, filename: &str) -> bool {
    // Only top-level document lines in the driver guard are evidence. A
    // command in a documented example or a saved macro body is not a caller.
    let mut driver = false;
    let mut document = false;
    let mut depth = 0usize;
    for line in source.lines() {
        match line.trim() {
            "%<*driver>" => {
                driver = true;
                document = false;
                depth = 0;
                continue;
            }
            "%</driver>" => {
                driver = false;
                continue;
            }
            _ if !driver => continue,
            _ => (),
        }
        let line = line.trim();
        if depth == 0 {
            match line {
                r"\begin{document}" => document = true,
                r"\end{document}" => document = false,
                _ => (),
            }
            if document
                && let Some(tail) = line.strip_prefix(r"\DocInput")
                && let Some((target, tail)) = tail
                    .trim_start()
                    .strip_prefix('{')
                    .and_then(|s| s.split_once('}'))
                && (tail.trim().is_empty() || tail.trim_start().starts_with('%'))
                && target.strip_prefix("./").unwrap_or(target) == filename
            {
                return true;
            }
        }
        for token in crate::lexical_index::SourceTokens::new(line, &[]) {
            match token.kind {
                crate::source_model::SourceTokenKind::OpenGroup => depth += 1,
                crate::source_model::SourceTokenKind::CloseGroup => depth = depth.saturating_sub(1),
                _ => (),
            }
        }
    }
    false
}

fn listing_environment_names(source: &str) -> std::collections::HashSet<&str> {
    let mut listing_names =
        std::collections::HashSet::from(["verbatim", "verbatim*", "lstlisting"]);
    for line in source.lines() {
        if let Some((name, _)) = line
            .trim_start()
            .strip_prefix(r"\lstnewenvironment{")
            .and_then(|tail| tail.split_once('}'))
        {
            listing_names.insert(name);
        }
    }
    listing_names
}

/// A `DocInput` driver prints macrocode as a literal listing. Keep the physical
/// offsets in the scan buffer so protection diagnostics address the original.
pub fn literal_regions(
    source: &str,
    external_driver: bool,
) -> Result<Vec<Range<usize>>, FormatError> {
    let mut verbatim = None;
    let mut extracts = Vec::new();
    let mut ranges = Vec::new();
    let mut start = None;
    let mut printed_end = None;
    let mut plain_ends = source.match_indices(r"%    \end{macrocode}");
    let mut starred_ends = source.match_indices(r"%    \end{macrocode*}");
    let mut example: Option<(usize, &str)> = None;
    let listing_names = listing_environment_names(source);
    let mut offset = 0;
    let mut driver = external_driver;
    for line in source.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n', ' ']);
        let documentation = content.strip_prefix('%').map(str::trim_start);
        if let Some((begin, name)) = example {
            if documentation.is_some_and(|line| {
                line.match_indices(r"\end{").any(|(at, token)| {
                    line[at + token.len()..]
                        .split_once('}')
                        .is_some_and(|(end, _)| end == name)
                })
            }) {
                extracts.push(begin..offset + line.len());
                example = None;
            }
            offset += line.len();
            continue;
        }
        if start.is_none()
            && verbatim.is_none()
            && let Some((name, tail)) = documentation
                .and_then(|line| line.strip_prefix(r"\begin{"))
                .and_then(|tail| tail.split_once('}'))
            && listing_names.contains(name)
        {
            if tail.contains(&format!(r"\end{{{name}}}")) {
                extracts.push(offset..offset + line.len());
            } else {
                example = Some((offset, name));
            }
            offset += line.len();
            continue;
        }
        driver |= line
            .trim_start()
            .strip_prefix(r"\DocInput")
            .is_some_and(|tail| tail.trim_start().starts_with('{'));
        if let Some((begin, tag)) = verbatim {
            if content.strip_prefix('%') == Some(tag) {
                extracts.push(begin..offset + line.len());
                verbatim = None;
            }
        } else if let Some(tag) = content
            .strip_prefix("%<<")
            .filter(|tag| !tag.ends_with(">>"))
        {
            verbatim = Some((offset, tag));
        } else {
            match macrocode_boundary(line) {
                Some(MacrocodeBoundary::Begin) => {
                    if start.is_none() {
                        start = Some(offset);
                        // doc.sty reads through a literal percent and four spaces.
                        // A shorter apparent end marker is printed as source.
                        let ends = if line.contains("{macrocode*}") {
                            &mut starred_ends
                        } else {
                            &mut plain_ends
                        };
                        printed_end = ends.find(|&(at, _)| at >= offset).map(|(at, _)| at);
                    }
                }
                Some(MacrocodeBoundary::End) => {
                    if printed_end.is_some_and(|end| end >= offset + line.len()) {
                        offset += line.len();
                        continue;
                    }
                    if let Some(begin) = start.take() {
                        ranges.push(begin..offset + line.len());
                    }
                    printed_end = None;
                }
                None => (),
            }
        }
        offset += line.len();
    }
    if let Some(begin) = start {
        ranges.push(begin..source.len());
    }
    if let Some((begin, tag)) = verbatim {
        return Err(FormatError::Syntax(format!(
            "unclosed docstrip verbatim block {tag:?} at byte {begin}"
        )));
    }
    if driver {
        extracts.extend(ranges);
    }
    Ok(code_layout::merged(extracts))
}

pub fn dtx_protection(
    source: &str,
    settings: &crate::Config,
    config: &CompiledConfig,
) -> Result<(Vec<Range<usize>>, Vec<crate::Diagnostic>), FormatError> {
    let listings = literal_regions(source, settings.docinput_listing)?;
    if listings.is_empty() {
        return crate::syntax::protected_ranges_with_diagnostics(
            source,
            settings,
            Some(&config.syntax),
        );
    }
    let mut bytes = source.as_bytes().to_vec();
    for range in &listings {
        for byte in &mut bytes[range.clone()] {
            if !matches!(*byte, b'\r' | b'\n') {
                *byte = b' ';
            }
        }
    }
    let masked = String::from_utf8(bytes).expect("complete listing lines replaced by spaces");
    let (mut ranges, diagnostics) =
        crate::syntax::protected_ranges_with_diagnostics(&masked, settings, Some(&config.syntax))?;
    ranges.extend(listings);
    Ok((code_layout::merged(ranges), diagnostics))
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
    let mut syntax = config.config.syntax.clone();
    syntax.special.push(SpecialRule {
        name: "ltxdocShortVerb".into(),
        begin: delimiter.into(),
        end: delimiter.into(),
        verbatim: true,
        ..Default::default()
    });
    config
        .with_project_syntax(syntax, config.config.protect.clone())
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
        match crate::format_input(
            crate::DocumentInput::Borrowed(code),
            FileKind::Style,
            code_config,
            crate::TraceLevel::Off,
        )
        .map(|report| report.output)
        {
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
            match crate::format_input(
                crate::DocumentInput::Borrowed(&stripped),
                FileKind::Tex,
                documentation_config,
                crate::TraceLevel::Off,
            )
            .map(|report| report.output)
            {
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
        if line.starts_with([' ', '\t']) && line.trim_start().starts_with('%') {
            flush_documentation(&mut output, &mut documentation)?;
            flush_code(&mut output, &mut code)?;
            output.push_str(line);
        } else if let Some(body) = line.strip_prefix('%') {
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
    config.config.wrap.mode != crate::wrap::WrapMode::Preserve || config.config.sentences.enabled
}

pub fn format_documentation(source: &str, config: &CompiledConfig) -> Result<String, FormatError> {
    if !documentation_is_active(config) {
        return Ok(source.to_owned());
    }
    let (merged, _) = dtx_protection(source, &config.config, config)?;
    let mut prose_config = config.config.clone();
    prose_config.layout.columns = prose_config.layout.columns.saturating_sub(2).max(1);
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
