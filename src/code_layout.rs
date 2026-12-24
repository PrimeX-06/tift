//! Dedicated layout for algorithm2e and expl3 source.

use std::collections::HashMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use self::scanner::Command;
use crate::edit_plan::EditPlan;
use crate::{CompiledConfig, FileKind, FormatError, syntax};

pub(crate) mod expl3;
mod printer;
mod scanner;

#[derive(Clone, Copy)]
pub(crate) struct Activity {
    algorithm2e: bool,
    expl3: bool,
    algpseudocode: bool,
}

impl Activity {
    pub(crate) const fn active(self) -> bool {
        self.algorithm2e || self.expl3 || self.algpseudocode
    }
}

/// Enables the dedicated printers for algorithm2e environments and expl3 regions independently.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct CodeConfig {
    /// Apply the algorithm2e printer to recognized algorithm environments.
    pub algorithm2e: bool,
    /// Apply the expl3 printer to recognized `LaTeX3` code regions.
    pub expl3: bool,
    /// Layout style for recognized structured code bodies.
    pub body_style: CodeBodyStyle,
}

/// Controls whether a structured code body's opening brace stays on its call line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CodeBodyStyle {
    /// Keep short bodies on the call line and move long bodies to the next line.
    #[default]
    Latex3,
    /// Keep the opening brace on the call line.
    Inline,
    /// Put the opening brace on the next line.
    Newline,
    /// Keep the input's choice of line for the opening brace.
    Preserve,
}

impl Default for CodeConfig {
    fn default() -> Self {
        Self {
            algorithm2e: true,
            expl3: true,
            body_style: CodeBodyStyle::Latex3,
        }
    }
}

pub(crate) fn activity(source: &str, config: &CompiledConfig) -> Activity {
    Activity {
        algorithm2e: config.config.code.algorithm2e && has_algorithm_environment(source),
        expl3: config.config.code.expl3 && has_expl3_marker(source),
        algpseudocode: config.config.indent.algpseudocode
            && source.contains(r"\begin")
            && source.contains("algorithmic")
            && source.contains(r"\State"),
    }
}

fn has_algorithm_environment(source: &str) -> bool {
    let mut cursor = 0;
    while let Some(relative) = source[cursor..].find("\\begin") {
        let start = cursor + relative;
        if syntax::env_at(source, start)
            .is_some_and(|(name, is_begin, _)| is_begin && algorithm_environment(name))
        {
            return true;
        }
        cursor = start + "\\begin".len();
    }
    false
}

pub(crate) fn has_expl3_marker(source: &str) -> bool {
    if ![
        "\\ExplSyntaxOn",
        "\\ProvidesExplPackage",
        "\\ProvidesExplClass",
        "\\ProvidesExplFile",
    ]
    .iter()
    .any(|marker| source.contains(marker))
    {
        return false;
    }
    scanner::commands(source, &[]).any(|command| {
        matches!(
            command.name,
            "ExplSyntaxOn" | "ProvidesExplPackage" | "ProvidesExplClass" | "ProvidesExplFile"
        )
    })
}

const fn overlap(left: &Range<usize>, right: &Range<usize>) -> bool {
    left.start < right.end && right.start < left.end
}

fn overlapping_ranges<'a>(ranges: &'a [Range<usize>], range: &Range<usize>) -> &'a [Range<usize>] {
    let first = ranges.partition_point(|entry| entry.end <= range.start);
    let count = ranges[first..].partition_point(|entry| entry.start < range.end);
    &ranges[first..first + count]
}

pub(crate) fn merged(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.retain(|range| !range.is_empty());
    crate::ranges::merge_ranges(&mut ranges);
    ranges
}

/// Capture complete formulas and curated math-domain commands as opaque source.
pub(crate) fn math_ranges(source: &str, protected: &[Range<usize>]) -> Vec<Range<usize>> {
    scanner::math_ranges(source, protected)
}

fn mathematical_command(name: &str) -> bool {
    crate::packages::math::command(name).is_some_and(|signature| signature.domains.contains('M'))
        || matches!(
            name,
            "ensuremath"
                | "frac"
                | "dfrac"
                | "tfrac"
                | "binom"
                | "dbinom"
                | "tbinom"
                | "overset"
                | "underset"
                | "stackrel"
                | "sqrt"
                | "mathchoice"
                | "boxed"
                | "prescript"
                | "tensor"
                | "sideset"
                | "mathrel"
                | "mathbin"
                | "mathord"
                | "mathop"
                | "mathopen"
                | "mathclose"
                | "mathpunct"
                | "mathinner"
                | "smash"
                | "vphantom"
                | "hphantom"
                | "phantom"
        )
}

fn algorithm_environment(name: &str) -> bool {
    matches!(
        name.trim_end_matches('*'),
        "algorithm" | "algorithm2e" | "algocf"
    )
}

fn math_environment(name: &str) -> bool {
    crate::packages::math::is_math_environment(name)
        || matches!(
            name.trim_end_matches('*'),
            "math"
                | "displaymath"
                | "equation"
                | "align"
                | "alignat"
                | "aligned"
                | "alignedat"
                | "flalign"
                | "gather"
                | "gathered"
                | "multline"
                | "multlined"
                | "split"
                | "eqnarray"
                | "array"
                | "subarray"
                | "cases"
                | "dcases"
                | "rcases"
                | "drcases"
                | "matrix"
                | "pmatrix"
                | "bmatrix"
                | "Bmatrix"
                | "vmatrix"
                | "Vmatrix"
                | "smallmatrix"
                | "NiceMatrix"
                | "pNiceMatrix"
                | "bNiceMatrix"
                | "BNiceMatrix"
                | "vNiceMatrix"
                | "VNiceMatrix"
                | "NiceArray"
                | "pNiceArray"
                | "bNiceArray"
                | "BNiceArray"
                | "vNiceArray"
                | "VNiceArray"
                | "subequations"
                | "empheq"
                | "IEEEeqnarray"
                | "IEEEeqnarraybox"
        )
}

pub(crate) struct Opaque<'s> {
    source: std::borrow::Cow<'s, str>,
    marker_prefix: String,
    entries: Vec<(String, &'s str, bool, bool)>,
    offsets: Vec<(Range<usize>, usize)>,
}

impl<'s> Opaque<'s> {
    pub(crate) fn new(source: &'s str, ranges: Vec<Range<usize>>) -> Self {
        if ranges.is_empty() {
            return Self {
                source: std::borrow::Cow::Borrowed(source),
                marker_prefix: String::new(),
                entries: Vec::new(),
                offsets: Vec::new(),
            };
        }
        let mut prefix = "TiftOpaque".to_owned();
        while source.contains(&prefix) {
            prefix.push('X');
        }
        let marker_prefix = format!("\\{prefix}");
        let mut output = String::with_capacity(source.len());
        let mut entries = Vec::new();
        let mut offsets = Vec::new();
        let mut cursor = 0;
        for (index, range) in merged(ranges).into_iter().enumerate() {
            output.push_str(&source[cursor..range.start]);
            // A control word and empty group form one indivisible, collision-free atom.
            let mut number = index;
            let mut suffix = String::new();
            loop {
                suffix.push(char::from(b"ABCDEFGHIJKLMNOPQRSTUVWXYZ"[number % 26]));
                number /= 26;
                if number == 0 {
                    break;
                }
            }
            let full = &source[range.clone()];
            let external_indent = syntax::command_at(full, 0)
                .is_some_and(|(name, _)| mathematical_command(name) || name == "directlua");
            let starts_line =
                !external_indent && (range.start == 0 || source[..range.start].ends_with('\n'));
            let inside_group =
                range.start > 0 && matches!(source.as_bytes()[range.start - 1], b'{' | b'[');
            let line_start = source[..range.start]
                .rfind('\n')
                .map_or(0, |position| position + 1);
            let line_prefix = &source[line_start..range.start];
            let at_line_indent = line_prefix.bytes().all(|byte| matches!(byte, b' ' | b'\t'));
            let in_comment = line_prefix
                .rfind('%')
                .is_some_and(|position| !syntax::is_escaped(line_prefix, position));
            let leading_space = if starts_line || inside_group || at_line_indent || in_comment {
                0
            } else {
                full.bytes()
                    .take_while(|byte| matches!(byte, b' ' | b'\t'))
                    .count()
            };
            output.push_str(&full[..leading_space]);
            let original = &full[leading_space..];
            let display = if original.starts_with(r"\[") || original.starts_with("$$") {
                "DISPLAY"
            } else {
                ""
            };
            let marker = format!("{marker_prefix}{display}{suffix}{{}}");
            output.push_str(&marker);
            let line_tail = original.trim_end_matches([' ', '\t']);
            if line_tail.ends_with("\r\n") {
                output.push_str("\r\n");
            } else if line_tail.ends_with('\n') {
                output.push('\n');
            }
            let newline_before = source[..range.start].ends_with('\n');
            entries.push((marker, original, starts_line, newline_before));
            offsets.push((range.start + leading_space..range.end, output.len()));
            cursor = range.end;
        }
        output.push_str(&source[cursor..]);
        Self {
            source: std::borrow::Cow::Owned(output),
            marker_prefix,
            entries,
            offsets,
        }
    }

    pub(crate) fn source(&self) -> &str {
        &self.source
    }

    fn projected(&self, at: usize) -> Option<usize> {
        let i = self.offsets.partition_point(|(range, _)| range.end <= at);
        if self
            .offsets
            .get(i)
            .is_some_and(|(range, _)| range.start < at)
        {
            return None;
        }
        Some(if i == 0 {
            at
        } else {
            let (range, next) = &self.offsets[i - 1];
            next + (at - range.end)
        })
    }

    pub(crate) fn restore<'f>(&self, formatted: &'f str) -> Option<std::borrow::Cow<'f, str>> {
        if self.entries.is_empty() {
            return Some(std::borrow::Cow::Borrowed(formatted));
        }
        let positions = self.marker_positions(formatted)?;
        // A printer normally preserves marker order. Retain the original
        // restoration order for a reordered result, whose inserted line ends
        // can affect another marker's indentation boundary.
        if positions.windows(2).any(|pair| pair[0].2 >= pair[1].2) {
            let mut edits = EditPlan::new();
            for &(start, end, index) in &positions {
                edits.replace(start..end, self.entries[index].0.as_str());
            }
            let normalized = edits.apply_ordered(formatted).ok()?;
            return self
                .restore_reordered(&normalized)
                .map(std::borrow::Cow::Owned);
        }
        let mut edits = EditPlan::new();
        let mut replacement = String::new();
        let mut edit_start = 0;
        let mut cursor = 0;
        let mut line_start = 0;
        for (position, mut end, index) in positions {
            let (_, original, starts_line, newline_before) = &self.entries[index];
            let gap = &formatted[cursor..position];
            // A printer newline in the gap ends any dependency on previously
            // restored indentation. Earlier edits can now be applied independently.
            if let Some(newline) = gap.rfind('\n') {
                if cursor != 0 {
                    edits.replace(edit_start..cursor, std::mem::take(&mut replacement));
                }
                edit_start = cursor + newline + 1;
                line_start = 0;
                replacement.push_str(&formatted[edit_start..position]);
            } else {
                replacement.push_str(gap);
            }
            end = opaque_marker_end(formatted, end, original);
            let mut original = *original;
            if replacement[line_start..]
                .bytes()
                .all(|b| matches!(b, b' ' | b'\t'))
            {
                // The printer and a restored range can supply the same line
                // ending. Keep the printer's ending, including its CRLF spelling.
                let after_newline = edit_start > 0 || line_start > 0;
                if !newline_before
                    && after_newline
                    && let Some(body) = original
                        .strip_prefix("\r\n")
                        .or_else(|| original.strip_prefix('\n'))
                {
                    replacement.truncate(line_start);
                    original = body;
                } else if *starts_line {
                    replacement.truncate(line_start);
                }
            }
            if let Some(newline) = original.rfind('\n') {
                line_start = replacement.len() + newline + 1;
            }
            replacement.push_str(original);
            cursor = end;
        }
        edits.replace(edit_start..cursor, replacement);
        edits.apply_borrowing(formatted).ok()
    }

    fn marker_positions(&self, formatted: &str) -> Option<Vec<(usize, usize, usize)>> {
        let mut seen = vec![false; self.entries.len()];
        let mut positions = Vec::with_capacity(self.entries.len());
        for (position, _) in formatted.match_indices(&self.marker_prefix) {
            let mut end = position + self.marker_prefix.len();
            while formatted
                .as_bytes()
                .get(end)
                .is_some_and(u8::is_ascii_uppercase)
            {
                end += 1;
            }
            let word_end = end;
            while formatted
                .as_bytes()
                .get(end)
                .is_some_and(u8::is_ascii_whitespace)
            {
                end += 1;
            }
            if formatted.as_bytes().get(end) != Some(&b'{') {
                continue;
            }
            end += 1;
            while formatted
                .as_bytes()
                .get(end)
                .is_some_and(u8::is_ascii_whitespace)
            {
                end += 1;
            }
            if formatted.as_bytes().get(end) != Some(&b'}') {
                continue;
            }
            end += 1;
            let marker_name = &formatted[position..word_end];
            let Some(suffix) = marker_name.strip_prefix(&self.marker_prefix) else {
                continue;
            };
            let index = opaque_marker_index(suffix, self.entries.len())
                .filter(|&index| self.entries[index].0.strip_suffix("{}") == Some(marker_name))
                .or_else(|| {
                    let suffix = suffix.strip_prefix("DISPLAY")?;
                    opaque_marker_index(suffix, self.entries.len()).filter(|&index| {
                        self.entries[index].0.strip_suffix("{}") == Some(marker_name)
                    })
                });
            let Some(index) = index else {
                continue;
            };
            if std::mem::replace(&mut seen[index], true) {
                return None;
            }
            positions.push((position, end, index));
        }
        if seen.contains(&false) {
            return None;
        }
        Some(positions)
    }

    fn restore_reordered(&self, formatted: &str) -> Option<String> {
        let mut output = formatted.to_owned();
        for (marker, original, starts_line, _) in &self.entries {
            let position = output.find(marker)?;
            let mut start = position;
            if *starts_line {
                let line_start = output[..position]
                    .rfind('\n')
                    .map_or(0, |position| position + 1);
                if output[line_start..position]
                    .bytes()
                    .all(|byte| matches!(byte, b' ' | b'\t'))
                {
                    start = line_start;
                }
            }
            let end = opaque_marker_end(&output, position + marker.len(), original);
            output.replace_range(start..end, original);
        }
        Some(output)
    }
}

fn opaque_marker_index(suffix: &str, count: usize) -> Option<usize> {
    if suffix.is_empty() {
        return None;
    }

    let mut index = 0usize;
    let mut place = 1usize;
    for byte in suffix.bytes() {
        let digit = usize::from(byte.checked_sub(b'A')?);
        if digit >= 26 {
            return None;
        }
        index = index.checked_add(digit.checked_mul(place)?)?;
        place = place.checked_mul(26)?;
    }
    (index < count).then_some(index)
}

fn opaque_marker_end(formatted: &str, mut end: usize, original: &str) -> usize {
    if original.trim_end_matches([' ', '\t']).ends_with('\n') {
        if formatted[end..].starts_with("\r\n") {
            end += 2;
        } else if formatted[end..].starts_with('\n') {
            end += 1;
        }
        if !original.ends_with('\n') {
            while matches!(formatted.as_bytes().get(end), Some(b' ' | b'\t')) {
                end += 1;
            }
        }
    }
    end
}

pub(crate) fn protected_ranges(
    source: &str,
    config: &CompiledConfig,
    allow_expl3: bool,
) -> Result<Vec<Range<usize>>, FormatError> {
    let overridden;
    let protection = if allow_expl3 && config.config.protect.expl3 {
        let mut settings = config.config.fragment_settings(Vec::new());
        settings.protect.expl3 = false;
        overridden = settings;
        &overridden
    } else {
        &config.config
    };
    protected_ranges_inner(source, config, allow_expl3, protection)
}

fn protected_ranges_inner(
    source: &str,
    config: &CompiledConfig,
    allow_expl3: bool,
    protection: &crate::Config,
) -> Result<Vec<Range<usize>>, FormatError> {
    if allow_expl3 && protection.protect.macro_bodies {
        let mut bodies = Vec::new();
        let mut cursor = 0;
        while cursor < source.len() {
            if source.as_bytes()[cursor] == b'%' {
                cursor += source[cursor..]
                    .find('\n')
                    .map_or(source.len() - cursor, |offset| offset + 1);
            } else if let Some((name, end)) = syntax::command_at(source, cursor) {
                if let Some((environment, true, after)) =
                    syntax::env_after_command(source, name, end)
                    && (config
                        .config
                        .protect
                        .environments
                        .iter()
                        .any(|name| name == environment)
                        || config
                            .config
                            .protect
                            .file_contents
                            .iter()
                            .any(|name| name == environment))
                {
                    let terminator = format!("\\end{{{environment}}}");
                    cursor = source[after..]
                        .find(&terminator)
                        .map_or(source.len(), |offset| after + offset + terminator.len());
                } else if let Some(body) =
                    crate::expl3_semantics::definition_body(source, name, end)
                {
                    cursor = body.end;
                    bodies.push(body);
                } else {
                    cursor = syntax::primitive_data_end(source, name, end)
                        .or_else(|| syntax::delayed_data_end(source, name, end))
                        .unwrap_or(end);
                }
            } else {
                cursor = source.ceil_char_boundary(cursor + 1);
            }
        }
        if !bodies.is_empty() {
            let mut ranges =
                syntax::protected_ranges_for_expl3_outer(source, protection, &config.syntax)?;
            ranges.retain(|range| !bodies.contains(range));
            for body in bodies {
                let interior = body.start + 1..body.end - 1;
                match protected_ranges_inner(&source[interior.clone()], config, true, protection) {
                    Ok(local) => {
                        ranges.extend(
                            local.into_iter().map(|range| {
                                interior.start + range.start..interior.start + range.end
                            }),
                        );
                    }
                    Err(_) => ranges.push(body),
                }
            }
            return Ok(merged(ranges));
        }
    }
    syntax::protected_ranges_with_syntax(source, protection, &config.syntax)
}

fn matching_ending(formatted: &str, original: &str) -> String {
    let mut formatted = formatted.trim_end_matches(['\r', '\n']).to_owned();
    let tail = original.trim_end_matches([' ', '\t']);
    if tail.ends_with("\r\n") {
        formatted.push_str("\r\n");
    } else if tail.ends_with('\n') {
        formatted.push('\n');
    }
    formatted
}

fn indent_fragment(formatted: &str, original: &str, prefix: &str) -> String {
    let formatted = matching_ending(formatted, original);
    let mut output = String::with_capacity(formatted.len());
    for (index, line) in formatted.split_inclusive('\n').enumerate() {
        if index != 0 && !line.trim_matches(['\r', '\n']).is_empty() {
            output.push_str(prefix);
        }
        output.push_str(line);
    }
    output
}

pub(crate) struct CodeOutput<'s> {
    pub text: std::borrow::Cow<'s, str>,
    pub math_recheck: bool,
}

pub(crate) fn format_code<'s>(
    source: &'s str,
    kind: FileKind,
    config: &CompiledConfig,
) -> Result<CodeOutput<'s>, FormatError> {
    let activity = activity(source, config);
    format_code_with_context(
        source,
        kind,
        config,
        &mut crate::parse_context::ParseContext::new(config),
        activity,
    )
}

pub(crate) fn format_code_with_context<'s>(
    source: &'s str,
    _kind: FileKind,
    config: &CompiledConfig,
    parsing: &mut crate::parse_context::ParseContext<'_>,
    activity: Activity,
) -> Result<CodeOutput<'s>, FormatError> {
    if !activity.active() {
        return Ok(CodeOutput {
            text: source.into(),
            math_recheck: false,
        });
    }
    let expl3_active = activity.expl3;
    let expl3_ranges = if expl3_active && config.config.protect.expl3 {
        Some(parsing.expl3_protected_ranges(source)?)
    } else {
        None
    };
    let parsed = parsing.snapshot(source, false, false)?;
    let mut protected = expl3_ranges.unwrap_or_else(|| parsed.protected.clone());
    if expl3_active {
        extend_expl3_protection(source, config, parsed, &mut protected);
        protected = merged(protected);
    }
    let declaration_protection = if expl3_active && !config.config.protect.expl3 {
        let mut scope_config = config.config.clone();
        scope_config.protect.expl3 = true;
        Some(syntax::protected_ranges_with_syntax(
            source,
            &scope_config,
            &config.syntax,
        )?)
    } else {
        None
    };
    let fragments = code_fragments(
        source,
        config,
        parsed,
        &protected,
        declaration_protection.as_deref(),
        expl3_active,
    );
    if fragments.is_empty() {
        if activity.algpseudocode {
            let text = crate::packages::code_algorithms::wrap_states(source, config, parsing)?;
            return Ok(CodeOutput {
                text,
                math_recheck: false,
            });
        }
        return Ok(CodeOutput {
            text: source.into(),
            math_recheck: false,
        });
    }
    let program = if expl3_active {
        let analysis = parsed.analysis(&config.config);
        let program = expl3::Program::parse(
            source,
            false,
            &protected,
            Some((&config.config, analysis.model())),
        );
        let nested_data = nested_expl3_data(source, &fragments, &protected, &program);
        protected.extend(nested_data);
        protected = merged(protected);
        program
    } else {
        expl3::Program::default()
    };
    let mut output = render_fragments(source, config, parsed, &protected, fragments, &program)?;
    if activity.algpseudocode {
        let formatted =
            crate::packages::code_algorithms::wrap_states(&output.text, config, parsing)?;
        output.text = std::borrow::Cow::Owned(formatted.into_owned());
    }
    Ok(output)
}

fn extend_expl3_protection(
    source: &str,
    config: &CompiledConfig,
    parsed: &crate::parse_context::ParsedText,
    protected: &mut Vec<Range<usize>>,
) {
    let exposed_model = (*protected != parsed.protected).then(|| {
        parsed
            .metadata
            .exposed_model(source, &config.config, protected)
    });
    let analysis = parsed.analysis(&config.config);
    let model = exposed_model.as_deref().unwrap_or_else(|| analysis.model());
    let stored = model.stored_argument_ranges().iter().map(|range| {
        // Keep delimiters visible to the expl3 argument printer. Replacing
        // only their contents also preserves leading and trailing spaces.
        match source.as_bytes().get(range.start) {
            Some(b'{' | b'[') if range.end > range.start + 1 => range.start + 1..range.end - 1,
            _ => range.clone(),
        }
    });
    // Keep module names opaque while exposing the key-definition command
    // to the code printer. Explicit whole-invocation protection stays intact.
    let prefixes: HashMap<_, _> = scanner::commands(source, &[])
        .filter(|command| command.name == "keys_define:nn")
        .filter_map(|command| {
            let arguments = crate::layout::signature_argument_ranges(
                source,
                command.end..source.len(),
                "mm".bytes(),
            );
            arguments
                .into_iter()
                .next()
                .map(|argument| (argument.end, argument))
        })
        .collect();
    for range in &mut *protected {
        if let Some(argument) = prefixes
            .get(&range.end)
            .filter(|argument| range.start <= argument.start)
        {
            // Leave the argument delimiters available to the expl3
            // printer while preserving the module name byte for byte.
            range.start = argument.start + 1;
            range.end = argument.end - 1;
        }
    }
    protected.extend(stored);
    if config.config.protect.macro_bodies && !config.config.protect.format_macro_bodies {
        protected.extend(model.declarations().iter().filter_map(|declaration| {
            syntax::command_at(source, declaration.span.start)
                .filter(|(name, _)| crate::expl3_semantics::definition_variant(name).is_some())
                .map(|_| declaration.span.clone())
        }));
    }
}

fn code_fragments(
    source: &str,
    config: &CompiledConfig,
    parsed: &crate::parse_context::ParsedText,
    protected: &[Range<usize>],
    scope_protection: Option<&[Range<usize>]>,
    expl3_active: bool,
) -> Vec<(Range<usize>, bool)> {
    let mut fragments = Vec::new();
    if config.config.code.algorithm2e {
        fragments.extend(
            scanner::environments(source, protected)
                .into_iter()
                .filter(|(name, range)| {
                    algorithm_environment(name)
                        && !(name.trim_end_matches('*') == "algorithm"
                            && overlapping_ranges(protected, range).iter().any(|child| {
                                syntax::env_at(source, child.start)
                                    .is_some_and(|(name, begin, _)| begin && name == "algorithmic")
                            }))
                })
                .map(|(_, range)| (range, false)),
        );
        if !fragments.is_empty() {
            let analysis = scope_protection.map_or_else(
                || parsed.analysis(&config.config),
                |ranges| {
                    crate::source_analysis::SourceAnalysis::new(source, &config.config, ranges)
                },
            );
            let declared = analysis.declared_commands();
            fragments.retain(|(range, _)| {
                !syntax::env_at(source, range.start).is_some_and(|(name, _, _)| {
                    name == "algorithm"
                        && analysis
                            .model()
                            .invocation_context_at(range.start)
                            .possibly_has_package("alg")
                })
            });
            if [
                "For", "ForEach", "ForAll", "While", "If", "ElseIf", "Else", "eIf", "Repeat",
                "KwIn", "KwOut",
            ]
            .iter()
            .any(|name| declared.contains(*name))
            {
                fragments.clear();
            }
        }
    }
    if expl3_active {
        let declaration_protection = scope_protection.unwrap_or(&parsed.protected);
        fragments.extend(
            scanner::expl3_regions(source, protected)
                .into_iter()
                .map(|mut range| {
                    // Executed expl3 boundaries include local catcode restoration.
                    if let Some(scope) = declaration_protection
                        .get(
                            declaration_protection
                                .partition_point(|scope| scope.end <= range.start),
                        )
                        .filter(|scope| scope.start <= range.start)
                    {
                        range.end = range.end.min(scope.end);
                        if source.as_bytes().get(scope.start) == Some(&b'{')
                            && source.as_bytes().get(range.end.saturating_sub(1)) == Some(&b'}')
                        {
                            range.end -= 1;
                        }
                        // A scope terminator can have indentation after the
                        // fragment's last newline. Retain that newline so the
                        // printer does not attach the terminator to its last
                        // argument and change the next pass's boundary.
                        while range.end > range.start
                            && matches!(source.as_bytes()[range.end - 1], b' ' | b'\t')
                        {
                            range.end -= 1;
                        }
                    }
                    (range, true)
                }),
        );
    }
    fragments.sort_by_key(|(range, _)| (range.start, std::cmp::Reverse(range.end)));
    fragments
}

fn literal_call_ranges(
    data: &str,
    commands: &[Command<'_>],
    program: &expl3::Program<'_>,
) -> Vec<Range<usize>> {
    let mut literal_calls = Vec::new();
    for &Command { start, name, .. } in commands {
        let setting = crate::packages::keys::setting_command(name);
        let has_expanded_argument = name
            .rsplit_once(':')
            .is_some_and(|(_, signature)| signature.as_bytes().contains(&b'e'));
        if !setting && !has_expanded_argument {
            continue;
        }
        let Some(call) = program.call(start) else {
            continue;
        };
        if setting
            && !call
                .arguments
                .iter()
                .enumerate()
                .any(|(slot, _)| expl3::is_code_argument(call, slot))
        {
            literal_calls.push(start..call.end);
            continue;
        }
        for (slot, argument) in call.arguments.iter().enumerate() {
            if call.signature.as_bytes().get(slot) != Some(&b'e')
                || expl3::is_code_argument(call, slot)
            {
                continue;
            }
            let range = match data.as_bytes().get(argument.range.start) {
                Some(b'{' | b'[') if argument.range.len() > 1 => {
                    argument.range.start + 1..argument.range.end - 1
                }
                _ => argument.range.clone(),
            };
            if !range.is_empty() {
                literal_calls.push(range);
            }
        }
    }
    merged(literal_calls)
}

fn nested_expl3_data(
    source: &str,
    fragments: &[(Range<usize>, bool)],
    protected: &[Range<usize>],
    program: &expl3::Program<'_>,
) -> Vec<Range<usize>> {
    let mut nested_data = Vec::new();
    for (fragment, expl3) in fragments {
        if !expl3 {
            continue;
        }
        let mut end_of_data = fragment.start;
        // Commands in a replacement body do not enter the top-level
        // declaration model. Keep their literal arguments opaque here
        // so enclosing indentation cannot alter the stored bytes either.
        let data = &source[fragment.clone()];
        let excluded = overlapping_ranges(protected, fragment)
            .iter()
            .map(|range| {
                range.start.saturating_sub(fragment.start)
                    ..range.end.min(fragment.end) - fragment.start
            })
            .collect::<Vec<_>>();
        let commands: Vec<_> = scanner::commands(data, &excluded).collect();
        let local = program.project(fragment, Some);
        let literal_calls = literal_call_ranges(data, &commands, &local);
        nested_data.extend(
            literal_calls
                .iter()
                .map(|range| fragment.start + range.start..fragment.start + range.end),
        );
        let mut literal_call_index = 0;
        for Command { start, name, end } in commands {
            while literal_calls
                .get(literal_call_index)
                .is_some_and(|range| range.end <= start)
            {
                literal_call_index += 1;
            }
            if literal_calls
                .get(literal_call_index)
                .is_some_and(|range| range.start <= start)
            {
                continue;
            }
            if fragment.start + start < end_of_data {
                continue;
            }
            let call = local.call(start);
            let argument = call
                .as_ref()
                .and_then(|call| {
                    let slots = crate::expl3_semantics::stored_slots(call.base, call.signature)?;
                    let first = call.arguments.get(slots.start)?;
                    let last = call.arguments.get(slots.end.checked_sub(1)?)?;
                    Some(first.range.start..last.range.end)
                })
                .or_else(|| crate::expl3_semantics::stored_arguments(data, name, end));
            if let Some(argument) = argument {
                let literal_call = call.filter(|call| {
                    !call
                        .arguments
                        .iter()
                        .enumerate()
                        .any(|(slot, _)| expl3::is_code_argument(call, slot))
                });
                if let Some(call) = literal_call {
                    end_of_data = fragment.start + call.end;
                    nested_data.push(fragment.start + start..fragment.start + call.end);
                } else {
                    end_of_data = fragment.start + argument.end;
                    if data.as_bytes().get(argument.start) == Some(&b'{')
                        && argument.end > argument.start + 2
                    {
                        nested_data.push(
                            fragment.start + argument.start + 1..fragment.start + argument.end - 1,
                        );
                    }
                }
            }
        }
    }
    nested_data
}

fn math_recheck_ranges(
    source: &str,
    protected: &[Range<usize>],
    mathematics: &[Range<usize>],
) -> Vec<Range<usize>> {
    let mut ranges = mathematics
        .iter()
        .filter(|range| {
            let body = &source[(*range).clone()];
            body.starts_with("\\[") || body.starts_with("$$") || body.starts_with("\\begin")
        })
        .cloned()
        .chain(
            scanner::commands(source, protected)
                .filter(|command| {
                    matches!(
                        command.name,
                        "mathbb"
                            | "mathcal"
                            | "mathfrak"
                            | "mathrm"
                            | "mathbf"
                            | "mathit"
                            | "mathsf"
                            | "mathtt"
                    )
                })
                .map(|command| command.start..command.end),
        )
        .collect::<Vec<_>>();
    crate::ranges::merge_ranges(&mut ranges);
    ranges
}

fn render_fragments<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsed: &crate::parse_context::ParsedText,
    protected: &[Range<usize>],
    fragments: Vec<(Range<usize>, bool)>,
    program: &expl3::Program<'_>,
) -> Result<CodeOutput<'s>, FormatError> {
    let mathematics = math_ranges(source, protected);
    let recheck_ranges = if config.config.math.enabled {
        math_recheck_ranges(source, protected, &mathematics)
    } else {
        Vec::new()
    };
    let mut math_recheck = false;
    let mut edits = EditPlan::new();
    let mut cursor = 0;
    for (fragment, expl3) in fragments {
        let fragment_protection = overlapping_ranges(protected, &fragment);
        if fragment.start < cursor
            || fragment_protection.iter().any(|range| {
                overlap(range, &fragment)
                    && !(fragment.start <= range.start && range.end <= fragment.end)
            })
            || fragment_protection
                .iter()
                .any(|range| range.start <= fragment.start && fragment.end <= range.end)
        {
            continue;
        }
        let original = &source[fragment.clone()];
        let mut opaque = fragment_protection
            .iter()
            .chain(overlapping_ranges(&mathematics, &fragment))
            .filter(|range| fragment.start <= range.start && range.end <= fragment.end)
            .map(|range| range.start - fragment.start..range.end - fragment.start)
            .collect::<Vec<_>>();
        // A conditional or catcode region is kept together with all of its bytes.
        opaque.retain(|range| !range.is_empty());
        let opaque = Opaque::new(original, opaque);
        let algorithm_statements = !expl3
            && parsed
                .analysis(&config.config)
                .model()
                .invocation_context_at(fragment.start)
                .has_package("algorithm2e");
        let formatted = printer::format(
            &opaque,
            &program.project(&fragment, |at| opaque.projected(at)),
            expl3,
            config.config.indent.width,
            config.config.wrap.columns,
            config.config.code.body_style,
            algorithm_statements,
        );
        let line_start = source[..fragment.start]
            .rfind('\n')
            .map_or(0, |position| position + 1);
        let prefix = &source[line_start..fragment.start];
        let prefix = if prefix
            .chars()
            .all(|character| matches!(character, ' ' | '\t'))
        {
            prefix
        } else {
            ""
        };
        let formatted = indent_fragment(&formatted, original, prefix);
        // Restore only after adding enclosing indentation so multiline literal
        // and mathematical regions retain their original internal bytes.
        let formatted = match opaque.restore(&formatted) {
            Some(std::borrow::Cow::Owned(restored)) => restored,
            Some(std::borrow::Cow::Borrowed(_)) => formatted,
            None => continue,
        };
        // A successfully printed enclosing fragment owns its nested fragments
        // even when its bytes already match the printer's output.
        cursor = fragment.end;
        if formatted != original {
            math_recheck |= !overlapping_ranges(&recheck_ranges, &fragment).is_empty();
            edits.replace(fragment, formatted);
        }
    }
    Ok(CodeOutput {
        text: edits.apply_borrowing(source)?,
        math_recheck,
    })
}
