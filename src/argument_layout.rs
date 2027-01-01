//! Width-selected layouts for explicitly selected command argument groups.

use crate::edit_plan::EditPlan;
use crate::lexical_index::{SourceToken, SourceTokenKind};
use crate::parse_context::ParseContext;
use crate::source_analysis::SourceAnalysis;
use crate::source_model::RuleOrigin;
use crate::{CompiledConfig, FileKind, FormatError, packages, syntax, trivia};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

pub(crate) mod beamer;
pub(crate) mod beamer_records;
mod box_and_language_options;
mod command_rules;
pub(crate) mod consecutive;
pub(crate) mod continuations;
mod csvsimple_reader;
mod declaration_lists;
mod declaration_records;
pub(crate) mod enumitem_keys;
mod environment_columns;
mod institute_epigraph;
mod listing_header;
mod literal_list;
pub(crate) mod namespace;
mod nicematrix;
mod package_calls;
mod package_key_lists;
mod package_records;
pub(crate) mod plot_rows;
mod repeated;
mod style_declarations;
pub(crate) mod tcb_items;
mod tcolorbox_factory;
mod titlesec_spacing;

/// Controls whether selected argument lists are preserved, expanded by width, or always split.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArgumentsMode {
    /// Expand selected lists when they exceed the configured width.
    #[default]
    Auto,
    /// Preserve selected lists in their current layout.
    Preserve,
    /// Expand selected lists regardless of width.
    Expand,
}

/// Controls which command arguments may be split and how their entries are aligned.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ArgumentLayoutConfig {
    /// `preserve`, `auto` (width-sensitive), or `expand`.
    pub mode: ArgumentsMode,
    /// Selectors may name a command or use `begin{name}` for an environment header.
    pub commands: Vec<String>,
    /// Start a new entry after each top-level comma when expanding the selected argument.
    pub split_commas: bool,
    /// In expanded entries, break after the first top-level `=` if the entry is too wide
    /// or the mode is `expand`.
    pub split_equals: bool,
    /// Layout of literal path groups in a standalone `\graphicspath` declaration.
    pub graphics_paths: ForeachListMode,
    /// Reflow literal `literate` mappings in `\lstset` and `\lstdefinestyle` declarations.
    pub listings_literate: bool,
    /// Select commands and override their argument settings. An exact starred name takes
    /// precedence over its unstarred rule.
    pub rules: BTreeMap<String, ArgumentLayoutRule>,
}

impl Default for ArgumentLayoutConfig {
    fn default() -> Self {
        Self {
            mode: ArgumentsMode::Auto,
            commands: [
                "pgfkeys",
                "tikzset",
                "tikzstyle",
                "ctexset",
                "pgfplotsset",
                "usetikzlibrary",
                "usepgflibrary",
                "usepgfplotslibrary",
                "documentclass",
                "usepackage",
                "begin{tblr}",
                "begin{longtblr}",
                "begin{talltblr}",
                "begin{tcolorbox}",
                "tcbset",
                "hypersetup",
                "lstset",
                "geometry",
                "newgeometry",
                "setlist",
                "KOMAoptions",
                "SetupKeyvalOptions",
                "DeclareKeys",
                "ExecuteBibliographyOptions",
                "setkeys",
                "keys_define:nn",
                "keys_set:nn",
            ]
            .map(String::from)
            .into(),
            split_commas: true,
            split_equals: false,
            graphics_paths: ForeachListMode::Auto,
            listings_literate: true,
            rules: BTreeMap::new(),
        }
    }
}

/// Controls when literal list entries are expanded onto separate lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ForeachListMode {
    /// Leave list line breaks unchanged by the dedicated list formatter.
    #[default]
    Preserve,
    /// Expand an over-width list. Graphics paths also expand when already multiline.
    Auto,
    /// Expand eligible lists regardless of width. Compact `\foreach` ranges remain intact.
    Expand,
}

/// Selects an argument and overrides the default layout for one command.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ArgumentLayoutRule {
    /// Inherit the global layout mode when omitted.
    pub mode: Option<ArgumentsMode>,
    /// Select a zero-based mandatory brace argument. Inherits the command's built-in selector.
    pub mandatory_argument: Option<usize>,
    /// Select a zero-based optional bracket argument instead of a mandatory argument.
    /// A known signature or explicit optional-argument syntax is required.
    pub optional_argument: Option<usize>,
    /// Override whether top-level commas separate lines when this argument is expanded.
    pub split_commas: Option<bool>,
    /// Override whether a wide or forcibly expanded assignment may break after its first `=`.
    pub split_equals: Option<bool>,
    /// Override whether eligible keys on separate lines are padded to align their `=` signs.
    pub align_equals: Option<bool>,
}

/// Validate argument-layout settings.
///
/// # Errors
///
/// Returns an error for empty command names or argument indices above 255.
pub fn validate(config: &ArgumentLayoutConfig) -> Result<(), String> {
    for (name, rule) in &config.rules {
        if name.is_empty()
            || rule.mandatory_argument.is_some_and(|i| i > 255)
            || rule.optional_argument.is_some_and(|i| i > 255)
        {
            return Err(
                "argument rules require a command name and an argument index below 256".into(),
            );
        }
        if rule.mandatory_argument.is_some() && rule.optional_argument.is_some() {
            return Err(format!(
                "argument rule {name:?} cannot set both mandatory-argument and optional-argument"
            ));
        }
    }
    if config.commands.iter().any(String::is_empty) {
        return Err("arguments.commands must contain nonempty command names".into());
    }
    Ok(())
}

struct Settings {
    mode: ArgumentsMode,
    width: Option<usize>,
    argument: usize,
    optional_argument: Option<usize>,
    commas: bool,
    equals: bool,
    align_equals: bool,
}

fn argument_width(unstarred: &str, config: &CompiledConfig, tikz: bool) -> Option<usize> {
    (matches!(
        unstarred,
        "documentclass"
            | "usepackage"
            | "RequirePackage"
            | "LoadClass"
            | "usetikzlibrary"
            | "usepgflibrary"
            | "usepgfplotslibrary"
            | "pgfkeys"
            | "tikzset"
            | "tikzstyle"
            | "ctexset"
            | "pgfplotsset"
            | "setlist"
            | "hypersetup"
            | "geometry"
            | "begin{tblr}"
            | "begin{longtblr}"
            | "begin{talltblr}"
            | "begin{tcolorbox}"
    ) || matches!(
        config.config.wrap.mode,
        crate::wrap::WrapMode::Wrap | crate::wrap::WrapMode::Stable | crate::wrap::WrapMode::Rewrap
    ))
    .then_some(if tikz {
        config.config.tikz_columns()
    } else {
        config.config.layout.columns
    })
}

fn settings(name: &str, config: &CompiledConfig) -> Option<Settings> {
    let base = &config.config.arguments;
    let unstarred = name.trim_end_matches('*');
    let tikz = matches!(
        unstarred,
        "tikzset"
            | "tikzstyle"
            | "pgfkeys"
            | "pgfplotsset"
            | "usepgfplotslibrary"
            | "usetikzlibrary"
            | "usepgflibrary"
    );
    if tikz && !config.config.tikz.enabled {
        return None;
    }
    let rule = base.rules.get(name).or_else(|| base.rules.get(unstarred));
    let builtin_optional = matches!(
        unstarred,
        "documentclass"
            | "usepackage"
            | "RequirePackage"
            | "LoadClass"
            | "includegraphics"
            | "begin{tcolorbox}"
    )
    .then_some(0);
    let builtin_mandatory =
        matches!(unstarred, "setkeys" | "keys_define:nn" | "keys_set:nn").then_some(1);
    let implicitly_selected_optional = matches!(unstarred, "documentclass" | "usepackage")
        || unstarred == "includegraphics"
            && matches!(
                config.config.wrap.mode,
                crate::wrap::WrapMode::Wrap
                    | crate::wrap::WrapMode::Stable
                    | crate::wrap::WrapMode::Rewrap
            );
    if rule.is_none()
        && !implicitly_selected_optional
        && !base
            .commands
            .iter()
            .any(|command| command == name || command == unstarred)
    {
        return None;
    }
    let mode = rule.and_then(|r| r.mode).unwrap_or(base.mode);
    let width = argument_width(unstarred, config, tikz);
    let optional_argument = rule.and_then(|r| r.optional_argument).or_else(|| {
        rule.and_then(|r| r.mandatory_argument)
            .is_none()
            .then_some(builtin_optional)
            .flatten()
    });
    // Loader options can be reparsed as a comma list. Padding after `=` can
    // expose commas inside a braced value during option processing.
    let loader_options = optional_argument == Some(0)
        && matches!(
            unstarred,
            "usepackage" | "RequirePackage" | "documentclass" | "LoadClass"
        );
    let align_equals = config.config.alignment.enabled
        && (!tikz || config.config.tikz_alignment())
        && !loader_options
        && rule
            .and_then(|r| r.align_equals)
            .unwrap_or(config.config.alignment.equals);
    (mode != ArgumentsMode::Preserve
        && (mode == ArgumentsMode::Expand || width.is_some() || align_equals))
        .then_some(Settings {
            mode,
            width,
            argument: rule
                .and_then(|r| r.mandatory_argument)
                .or_else(|| {
                    rule.and_then(|r| r.optional_argument)
                        .is_none()
                        .then_some(builtin_mandatory)
                        .flatten()
                })
                .unwrap_or(0),
            optional_argument,
            commas: rule
                .and_then(|r| r.split_commas)
                .unwrap_or(base.split_commas),
            equals: rule
                .and_then(|r| r.split_equals)
                .unwrap_or(base.split_equals),
            align_equals,
        })
}

fn protected_at(cursor: usize, protected: &[Range<usize>]) -> Option<&Range<usize>> {
    protected
        .get(protected.partition_point(|range| range.end <= cursor))
        .filter(|range| range.start <= cursor)
}

fn comment_end(source: &str, cursor: usize, limit: usize) -> usize {
    source[cursor..limit]
        .find('\n')
        .map_or(limit, |end| cursor + end + 1)
}

fn group_end(source: &str, start: usize, protected: &[Range<usize>]) -> Option<usize> {
    let open = *source.as_bytes().get(start)?;
    let close = match open {
        b'{' => b'}',
        b'[' => b']',
        b'<' => b'>',
        b'(' => b')',
        _ => return None,
    };
    if let Some(range) = protected_at(start, protected) {
        return (range.start == start
            && source.as_bytes().get(range.end.checked_sub(1)?) == Some(&close))
        .then_some(range.end);
    }
    let mut cursor = start + 1;
    let mut depth = 1usize;
    while cursor < source.len() {
        if let Some(range) = protected_at(cursor, protected) {
            cursor = range.end;
            continue;
        }
        match source.as_bytes()[cursor] {
            b'\\' => cursor = syntax::command_at(source, cursor)?.1,
            b'%' => cursor = comment_end(source, cursor, source.len()),
            b'{' if open != b'{' => cursor = group_end(source, cursor, protected)?,
            byte if byte == open => {
                depth += 1;
                cursor += 1;
            }
            byte if byte == close => {
                depth -= 1;
                cursor += 1;
                if depth == 0 {
                    return Some(cursor);
                }
            }
            _ => cursor += source[cursor..].chars().next()?.len_utf8(),
        }
    }
    None
}

fn argument_group(
    source: &str,
    mut cursor: usize,
    index: usize,
    optional: bool,
    protected: &[Range<usize>],
) -> Option<Range<usize>> {
    let mut argument = 0;
    loop {
        cursor = trivia::skip(source, cursor);
        if protected_at(cursor, protected).is_some() {
            return None;
        }
        match source.as_bytes().get(cursor)? {
            b'[' if optional => cursor = group_end(source, cursor, protected)?,
            b'{' => {
                let end = group_end(source, cursor, protected)?;
                if argument == index {
                    return Some(cursor..end);
                }
                argument += 1;
                cursor = end;
            }
            _ => return None,
        }
    }
}

fn optional_group(
    source: &str,
    name: &str,
    cursor: usize,
    index: usize,
    config: &CompiledConfig,
    declared: &HashSet<String>,
    protected: &[Range<usize>],
) -> Option<(Range<usize>, usize)> {
    let base = name.trim_end_matches('*');
    if let Some(environment) = base
        .strip_prefix("begin{")
        .and_then(|name| name.strip_suffix('}'))
    {
        let signature = crate::packages::environments::header_signature(environment)?;
        if !signature.starts_with('o') {
            return None;
        }
        return signature_bracket(source, cursor, signature, protected, index);
    }
    // Local declarations can change both the bracket's role and its grammar.
    // Keep these invocations intact rather than applying a package signature.
    if declared.contains(base) {
        return None;
    }
    if matches!(
        base,
        "documentclass" | "usepackage" | "RequirePackage" | "LoadClass"
    ) && !config.config.syntax.commands.contains_key(base)
    {
        return (index == 0)
            .then(|| signature_bracket(source, cursor, "om", protected, 0))
            .flatten();
    }
    if let Some(rule) = config.config.syntax.commands.get(base) {
        if !rule.optional_arguments || rule.verbatim || rule.preserve_body {
            return None;
        }
    } else if let Some(signature) = packages::command_signature(source, name, cursor) {
        return signature_bracket(source, cursor, signature, protected, index);
    } else if !crate::packages::commands::builtin_command_rule(base)
        .is_some_and(|rule| rule.optional_arguments && !rule.verbatim && !rule.preserve_body)
    {
        // An explicit layout selection does not imply an unknown macro reads
        // brackets. Require explicit syntax for custom commands.
        return None;
    }
    let mut cursor = cursor;
    for optional in 0..=index {
        cursor = trivia::skip(source, cursor);
        if protected_at(cursor, protected).is_some() || source.as_bytes().get(cursor) != Some(&b'[')
        {
            return None;
        }
        let end = group_end(source, cursor, protected)?;
        if optional == index {
            let rule = config
                .config
                .syntax
                .commands
                .get(base)
                .or_else(|| crate::packages::commands::builtin_command_rule(base));
            let mut finish = end;
            // Explicit generic syntax describes leading optional arguments
            // followed by a fixed number of mandatory argument tokens.
            while source.as_bytes().get(trivia::skip(source, finish)) == Some(&b'[') {
                finish = group_end(source, trivia::skip(source, finish), protected)?;
            }
            if let Some(count) = rule.and_then(|rule| rule.arguments) {
                for _ in 0..count {
                    finish = mandatory_end(source, trivia::skip(source, finish), protected)?;
                }
            }
            return Some((cursor..end, finish));
        }
        cursor = end;
    }
    None
}

fn mandatory_end(source: &str, start: usize, protected: &[Range<usize>]) -> Option<usize> {
    syntax::arguments::mandatory_argument_end(source, start, b"]", || {
        group_end(source, start, protected)
    })
}

fn signature_bracket(
    source: &str,
    cursor: usize,
    signature: &str,
    protected: &[Range<usize>],
    mut index: usize,
) -> Option<(Range<usize>, usize)> {
    let mut selected = None;
    let end = visit_signature_groups(source, cursor, signature, protected, |range| {
        if selected.is_none() && source.as_bytes()[range.start] == b'[' {
            if index == 0 {
                selected = Some(range);
            } else {
                index -= 1;
            }
        }
    })?;
    Some((selected?, end))
}

fn visit_signature_groups(
    source: &str,
    mut cursor: usize,
    signature: &str,
    protected: &[Range<usize>],
    mut visit: impl FnMut(Range<usize>),
) -> Option<usize> {
    for slot in signature.bytes() {
        let start = trivia::skip(source, cursor);
        if protected_at(start, protected).is_some_and(|range| range.start < start) {
            return None;
        }
        let end = match slot {
            b's' if source.as_bytes().get(start) == Some(&b'*') => start + 1,
            b'o' if source.as_bytes().get(start) == Some(&b'[') => {
                group_end(source, start, protected)?
            }
            b'd' if source.as_bytes().get(start) == Some(&b'<') => {
                group_end(source, start, protected)?
            }
            b'p' if source.as_bytes().get(start) == Some(&b'(') => {
                group_end(source, start, protected)?
            }
            b's' | b'o' | b'd' | b'p' => continue,
            b'm' => mandatory_end(source, start, protected)?,
            _ => return None,
        };
        visit(start..end);
        cursor = end;
    }
    Some(cursor)
}

pub(crate) fn literal_argument_ranges<'a>(
    source: &str,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    declared: &HashSet<String>,
    controls: impl Iterator<Item = crate::parse_context::Control<'a>>,
) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    for crate::parse_context::Control {
        token, name, end, ..
    } in controls
    {
        let base = name.trim_end_matches('*');
        let signature = match base {
            "url" | "nolinkurl" | "path" | "hyperbaseurl" | "input" | "include" | "includeonly"
            | "bibliography" => "m",
            "href" => "omm",
            "hyperimage" => "mm",
            "includegraphics" => crate::packages::documents::command_signature(base)
                .expect("includegraphics signature"),
            "addbibresource" | "addglobalbib" => "om",
            _ => continue,
        };
        if declared.contains(base)
            || config.config.syntax.commands.contains_key(base)
            || protected_at(token.span.start, protected).is_some()
            || protected_at(token.span.start, &ranges).is_some()
        {
            continue;
        }
        let mut first_braced = None;
        let complete = visit_signature_groups(source, end, signature, protected, |range| {
            if first_braced.is_none() && source.as_bytes()[range.start] == b'{' {
                first_braced = Some(range);
            }
        });
        if complete.is_some()
            && let Some(group) = first_braced
        {
            // Nested commands in optional metadata can precede a previously
            // recorded literal argument.
            let index = ranges.partition_point(|range| range.start < group.start);
            ranges.insert(index, group);
        }
    }
    ranges
}

fn math_end(source: &str, start: usize, limit: usize, protected: &[Range<usize>]) -> Option<usize> {
    let (opening, closing) = if source[start..].starts_with("$$") {
        ("$$", "$$")
    } else if source.as_bytes()[start] == b'$' {
        ("$", "$")
    } else if source[start..].starts_with("\\(") {
        ("\\(", "\\)")
    } else if source[start..].starts_with("\\[") {
        ("\\[", "\\]")
    } else {
        return None;
    };
    let mut cursor = start + opening.len();
    while cursor < limit {
        cursor += memchr::memchr2(
            closing.as_bytes()[0],
            b'%',
            &source.as_bytes()[cursor..limit],
        )?;
        if let Some(range) = protected_at(cursor, protected) {
            cursor = range.end.min(limit);
            continue;
        }
        if source[cursor..limit].starts_with(closing) && !syntax::is_escaped(source, cursor) {
            return Some(cursor + closing.len());
        }
        if source.as_bytes()[cursor] == b'%' && !syntax::is_escaped(source, cursor) {
            cursor = comment_end(source, cursor, limit);
        } else {
            cursor += 1;
        }
    }
    None
}

pub(crate) fn inline_option_candidates(source: &str, pending: bool) -> bool {
    if !source.contains(',') {
        return false;
    }
    if source.contains(r"\setlist") {
        return true;
    }
    let mut checked = 0;
    for (start, command) in source.match_indices(r"\includegraphics") {
        if pending {
            return true;
        }
        let tail = source[start + command.len()..]
            .trim_start_matches(|ch: char| ch == '*' || ch.is_ascii_whitespace());
        if tail.starts_with('%') {
            return true;
        }
        let open = source.len() - tail.len();
        if open < checked || !tail.starts_with('[') {
            continue;
        }
        let Some(stop) = memchr::memchr3(b',', b'\r', b'\n', tail.as_bytes()) else {
            break;
        };
        if tail.as_bytes()[stop] == b',' {
            return true;
        }
        checked = open + stop + 1;
    }
    false
}

/// Separate literal keys in short graphicx and enumitem arguments.
pub(crate) fn inline_options(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<crate::edit_plan::RuleEdits, FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let mut plan = crate::edit_plan::RuleEdits::default();
    for token in parsed.commands() {
        let Some((name, end)) = syntax::command_at(source, token.span.start) else {
            continue;
        };
        let base = name.trim_end_matches('*');
        let (package, signature, open) = match base {
            "includegraphics" => ("graphicx", "som", b'['),
            "setlist" => ("enumitem", "oom", b'{'),
            _ => continue,
        };
        if analysis.declared_commands().contains(base)
            || config.config.syntax.commands.contains_key(base)
            || config.config.arguments.rules.contains_key(base)
            || config.config.arguments.rules.contains_key(name)
            || !analysis
                .model()
                .invocation_context_at(token.span.start)
                .has_package(package)
        {
            continue;
        }
        let mut group = None;
        let Some(finish) =
            visit_signature_groups(source, end, signature, &parsed.protected, |range| {
                if source.as_bytes()[range.start] == open {
                    group = Some(range);
                }
            })
        else {
            continue;
        };
        let Some(group) = group else { continue };
        if source[group.clone()].contains(['\n', '\r', '%'])
            || syntax::overlaps(&group, &parsed.protected)
        {
            continue;
        }
        let body = group.start + 1..group.end - 1;
        let Some(parts) = punctuation(source, body.clone(), &[]) else {
            continue;
        };
        plan.reads.push(token.span.start..finish);
        for (pos, byte) in parts.points {
            if byte == b','
                && pos + 1 < body.end
                && !source.as_bytes()[pos + 1].is_ascii_whitespace()
            {
                plan.edits.replace(pos + 1..pos + 1, " ");
            }
        }
    }
    Ok(plan)
}

/// Return punctuation owned by this brace body, excluding nested syntax.
struct Punctuation {
    points: Vec<(usize, u8)>,
    empty_comments: Vec<Range<usize>>,
}

fn punctuation(
    source: &str,
    body: Range<usize>,
    protected: &[Range<usize>],
) -> Option<Punctuation> {
    scan_punctuation(source, body, protected, false)
}

fn empty_comment_end(source: &str, cursor: usize, end: usize, limit: usize) -> Option<usize> {
    // Empty comments suppress the newline and the following
    // indentation. Preserve comments containing actual text.
    if !source[cursor + 1..end]
        .trim_matches([' ', '\t', '\r', '\n'])
        .is_empty()
    {
        return None;
    }
    let mut removed_end = end;
    while removed_end < limit && matches!(source.as_bytes()[removed_end], b' ' | b'\t') {
        removed_end += 1;
    }
    if source.as_bytes().get(removed_end) == Some(&b'\n')
        || source[removed_end..limit].starts_with("\r\n")
    {
        return None;
    }
    Some(removed_end)
}

fn scan_punctuation(
    source: &str,
    body: Range<usize>,
    protected: &[Range<usize>],
    keep_comments: bool,
) -> Option<Punctuation> {
    let mut result = Vec::new();
    let mut empty_comments = Vec::new();
    let mut comment_run = 0..0;
    let mut cursor = body.start;
    while cursor < body.end {
        if let Some(range) = protected_at(cursor, protected) {
            if range.end > body.end {
                return None;
            }
            cursor = range.end;
            continue;
        }
        match source.as_bytes()[cursor] {
            b'%' => {
                let end = comment_end(source, cursor, body.end);
                if keep_comments {
                    cursor = end;
                    continue;
                }
                let removed_end = empty_comment_end(source, cursor, end, body.end)?;
                // Removing a comment between a control word and a letter
                // would merge them into a different command token.
                if comment_run.end != cursor {
                    comment_run.start = cursor;
                }
                comment_run.end = removed_end;
                if source
                    .as_bytes()
                    .get(removed_end)
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || b"@_:".contains(byte))
                    && source[body.start..cursor]
                        .rfind('\\')
                        .is_some_and(|offset| {
                            syntax::command_at(source, body.start + offset).is_some_and(
                                |(name, end)| {
                                    end == comment_run.start
                                        && name.bytes().next().is_some_and(|byte| {
                                            byte.is_ascii_alphabetic() || b"@_:".contains(&byte)
                                        })
                                },
                            )
                        })
                {
                    return None;
                }
                empty_comments.push(cursor..removed_end);
                cursor = removed_end;
            }
            b' ' | b'\t' | b'\r' | b'\n' => {
                let start = cursor;
                while cursor < body.end
                    && matches!(source.as_bytes()[cursor], b' ' | b'\t' | b'\r' | b'\n')
                {
                    cursor += 1;
                }
                // A blank physical line produces a TeX paragraph token.
                if !keep_comments
                    && source[start..cursor]
                        .bytes()
                        .filter(|byte| *byte == b'\n')
                        .count()
                        > 1
                {
                    return None;
                }
            }
            b'{' | b'[' => {
                cursor = group_end(source, cursor, protected).filter(|end| *end <= body.end)?;
            }
            b'$' => cursor = math_end(source, cursor, body.end, protected)?,
            b'\\' => {
                cursor =
                    if source[cursor..].starts_with("\\(") || source[cursor..].starts_with("\\[") {
                        math_end(source, cursor, body.end, protected)?
                    } else {
                        syntax::command_at(source, cursor)?.1
                    };
            }
            byte @ (b',' | b'=') => {
                result.push((cursor, byte));
                cursor += 1;
            }
            _ => cursor += source[cursor..].chars().next()?.len_utf8(),
        }
    }
    Some(Punctuation {
        points: result,
        empty_comments,
    })
}

fn column(text: &str, tab_width: usize) -> usize {
    use unicode_segmentation::UnicodeSegmentation;
    if text.bytes().all(|byte| (32..127).contains(&byte)) {
        return text.len();
    }
    let mut column = 0;
    for grapheme in text.graphemes(true) {
        if grapheme == "\t" {
            column += tab_width - column % tab_width;
        } else {
            column += UnicodeWidthStr::width(grapheme);
        }
    }
    column
}

fn trim_region(source: &str, range: Range<usize>) -> Range<usize> {
    let text = &source[range.clone()];
    let start = range.start + text.len() - text.trim_start_matches([' ', '\t', '\r', '\n']).len();
    let mut end = range.start + text.trim_end_matches([' ', '\t', '\r', '\n']).len();
    if end < range.end && syntax::is_escaped(source, end) {
        end += source[end..]
            .chars()
            .next()
            .expect("trailing whitespace")
            .len_utf8();
    }
    start.min(end)..end
}

fn boundary(output: &mut String, had_space: bool, newline: &str, indent: &str) {
    if !had_space {
        output.push('%');
    }
    output.push_str(newline);
    output.push_str(indent);
}

struct Replacement<'rendered> {
    group: Range<usize>,
    text: &'rendered str,
}

/// Copy an original span with its already-rendered direct children. Every
/// punctuation boundary belongs to the current group, so children never cross
/// the span boundaries used by expansion.
fn copy_children(
    output: &mut String,
    source: &str,
    range: Range<usize>,
    children: &[Replacement<'_>],
) {
    let mut copied = range.start;
    let first = children.partition_point(|child| child.group.end <= range.start);
    for child in children[first..]
        .iter()
        .take_while(|child| child.group.start < range.end)
    {
        if child.group.start >= range.start && child.group.end <= range.end {
            output.push_str(&source[copied..child.group.start]);
            output.push_str(child.text);
            copied = child.group.end;
        }
    }
    output.push_str(&source[copied..range.end]);
}

fn format_key_entries(
    source: &str,
    group: Range<usize>,
    config: &CompiledConfig,
    newline: &str,
) -> Option<String> {
    let body = &source[group.start + 1..group.end - 1];
    let entries = packages::keys::definition_entries(body);
    let before = source[..group.start].rsplit('\n').next()?;
    let base = &before[..before.len() - before.trim_start_matches([' ', '\t']).len()];
    let optional = source.as_bytes()[group.start] == b'[';
    let kind = if optional {
        "optional-argument"
    } else {
        "mandatory-argument"
    };
    let unit = config.config.indent.unit(kind, "argument");
    let mut output = String::from(if optional { "[" } else { "{" });
    let mut keys = 0;
    for entry in entries {
        let start = trivia::skip_until(body, entry.start, entry.end);
        let leading = &body[entry.start..start];
        if leading.contains('%') {
            output.push_str(&leading[..=leading.rfind('\n')?]);
        } else if start < entry.end {
            output.push_str(newline);
        }
        if start < entry.end {
            let trimmed = trim_region(body, start..entry.end);
            output.push_str(base);
            output.push_str(&unit);
            output.push_str(&body[trimmed]);
            keys += 1;
        }
    }
    if keys == 0 {
        return None;
    }
    if !output.ends_with('\n') {
        output.push_str(newline);
    }
    output.push_str(base);
    output.push(if optional { ']' } else { '}' });
    Some(output)
}

fn trims_option_spaces(
    name: &str,
    suffix: &str,
    body: &str,
    settings: &Settings,
    context: packages::context::InvocationContext<'_>,
) -> bool {
    const CLASS_OPTIONS: &[&str] = &[
        "10pt",
        "11pt",
        "12pt",
        "a4paper",
        "a5paper",
        "b5paper",
        "letterpaper",
        "legalpaper",
        "executivepaper",
        "landscape",
        "oneside",
        "twoside",
        "onecolumn",
        "twocolumn",
        "titlepage",
        "notitlepage",
        "openright",
        "openany",
        "leqno",
        "fleqn",
        "draft",
        "final",
        "openbib",
    ];
    if settings.equals
        || !settings.commas
        || !body.contains(',')
        || body.contains(['%', '#', '^', '$', '&', '~'])
        || body.lines().skip(1).any(|line| line.trim().is_empty())
    {
        return false;
    }
    let first = settings.argument == 0 && settings.optional_argument.is_none();
    let tikz = matches!(name, "tikzstyle" | "tikzset" | "usetikzlibrary")
        && first
        && context.has_package("tikz");
    let class = match name {
        "documentclass" | "LoadClass" => {
            if matches!(suffix, "{revtex4}" | "{revtex4-1}" | "{revtex4-2}") {
                return body.split(',').all(|option| {
                    let option = option.trim();
                    !option.is_empty() && option.bytes().all(|byte| byte.is_ascii_alphanumeric())
                });
            }
            if !matches!(suffix, "{article}" | "{book}" | "{report}") {
                return false;
            }
            true
        }
        "usepackage" | "RequirePackage"
            if matches!(
                suffix,
                "{geometry}" | "{hyperref}" | "{caption}" | "{subcaption}"
            ) =>
        {
            false
        }
        "geometry" | "hypersetup" if first => false,
        "usetikzlibrary" if tikz => {
            return body.split(',').all(|item| {
                let item = item.trim();
                !item.is_empty()
                    && item.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')
                    })
            });
        }
        "tikzstyle" | "tikzset" if tikz => false,
        _ => return false,
    };
    let entries = packages::keys::definition_entries(body);
    entries.len() >= 2
        && entries.into_iter().all(|range| {
            let entry = body[range].trim_end_matches(',').trim();
            if class {
                return CLASS_OPTIONS.contains(&entry);
            }
            let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
            let key = key.trim_end();
            let value = value.trim();
            if value.contains('\\')
                && !(matches!(key, "pdfauthor" | "pdftitle" | "pdfsubject" | "pdfkeywords")
                    && value.starts_with('{')
                    && syntax::balanced_end(value, 0, b'{', b'}') == Some(value.len())
                    && value
                        .split('\\')
                        .skip(1)
                        .all(|part| part.starts_with(['\'', '"', '`'])))
            {
                return false;
            }
            !key.is_empty()
                && key.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || byte == b'-' || tikz && byte == b' '
                })
        })
}

#[expect(
    clippy::too_many_lines,
    reason = "Layout alternatives share the measured line and nested replacement boundaries."
)]
fn format_group(
    source: &str,
    candidate: &Candidate,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    children: &[Replacement<'_>],
    newline: &str,
    measured_line: &mut Option<(Range<usize>, usize)>,
) -> Option<String> {
    let group = candidate.group.clone();
    let settings = &candidate.settings;
    let expand = settings.mode != ArgumentsMode::Auto
        || matches!(candidate.keys, KeyLayout::Ctex | KeyLayout::TikzStyle)
            && source[group.clone()].contains('\n')
        || settings.width.is_some_and(|width| {
            // Sibling or nested arguments on a line share its original width,
            // even when the commands have different expansion thresholds.
            if let Some((line, columns)) = measured_line.as_ref()
                && line.start <= group.start
                && group.end <= line.end
            {
                return *columns > width;
            }
            let line_start = source[..group.start].rfind('\n').map_or(0, |pos| pos + 1);
            let after = source[group.end..]
                .split('\n')
                .next()
                .unwrap_or("")
                .trim_end_matches('\r');
            let lines = line_start..group.end + after.len();
            let tab = config.config.indent.width;
            if source[group.clone()].contains('\n') {
                return source[lines].lines().any(|line| column(line, tab) > width);
            }
            let columns = column(&source[lines.clone()], tab);
            *measured_line = Some((lines, columns));
            columns > width
        });
    if candidate.keys == KeyLayout::Ctex {
        return (expand && settings.commas)
            .then(|| format_key_entries(source, group, config, newline))
            .flatten();
    }
    if expand
        && children.is_empty()
        && candidate.trim_options
        && !syntax::overlaps(&group, protected)
    {
        let text = format_key_entries(source, group, config, newline);
        return align_group_result(source, candidate, text, children, config);
    }
    if expand
        && settings.commas
        && settings.align_equals
        && children.is_empty()
        && (!candidate.namespaces || !source[group.clone()].contains("/.cd"))
        && !syntax::overlaps(&group, protected)
        && let Some(text) = literal_list::render(
            source,
            &group,
            config,
            newline,
            literal_list::Layout::Argument(settings),
        )
    {
        return Some(text);
    }
    let mut expanded = expand
        .then(|| {
            expand_group(
                source,
                group.clone(),
                candidate,
                config,
                protected,
                newline,
                children,
            )
        })
        .flatten()
        .or_else(|| {
            if !candidate.hyper_options || !settings.commas || !source[group.clone()].contains('\n')
            {
                return None;
            }
            let body = group.start + 1..group.end - 1;
            let punctuation = scan_punctuation(source, body.clone(), protected, true)?;
            let mut output = String::new();
            let mut start = group.start;
            for (comma, byte) in punctuation.points {
                if byte != b',' {
                    continue;
                }
                let rest = source[comma + 1..body.end].trim_start_matches([' ', '\t']);
                if rest.is_empty() || rest.starts_with(['%', '\r', '\n']) {
                    continue;
                }
                copy_children(&mut output, source, start..comma + 1, children);
                output.push_str(newline);
                start = body.end - rest.len();
            }
            if output.is_empty() {
                return None;
            }
            copy_children(&mut output, source, start..group.end, children);
            Some(output)
        });
    if candidate.namespaces {
        let text = expanded.unwrap_or_else(|| {
            let mut text = String::new();
            copy_children(&mut text, source, group.clone(), children);
            text
        });
        expanded = namespace::render_indent(source, &group, Some(text), true, config);
    }
    align_group_result(source, candidate, expanded, children, config)
}

fn align_group_result(
    source: &str,
    candidate: &Candidate,
    expanded: Option<String>,
    children: &[Replacement<'_>],
    config: &CompiledConfig,
) -> Option<String> {
    let group = &candidate.group;
    if candidate.settings.align_equals {
        if expanded.is_none() && children.is_empty() {
            return align_namespace_group_equals(
                &source[group.clone()],
                config,
                candidate.settings.width,
                Some(0),
                candidate.namespaces,
            );
        }
        let mut text = expanded.unwrap_or_else(|| {
            let mut text = String::new();
            copy_children(&mut text, source, group.clone(), children);
            text
        });
        text = align_namespace_group_equals(
            &text,
            config,
            candidate.settings.width,
            Some(0),
            candidate.namespaces,
        )
        .unwrap_or(text);
        Some(text)
    } else {
        expanded
    }
}

/// Align only literal keys at their list's own level. Nested PGF styles are
/// key-value lists; ordinary braced values (titles, code, formulas) stay
/// opaque.
fn align_group_equals(
    source: &str,
    config: &CompiledConfig,
    width: Option<usize>,
    pgf_style_depth: Option<usize>,
) -> Option<String> {
    align_namespace_group_equals(source, config, width, pgf_style_depth, false)
}

#[expect(
    clippy::too_many_lines,
    reason = "Namespace transitions and assignment widths use the same ordered entries."
)]
fn align_namespace_group_equals(
    source: &str,
    config: &CompiledConfig,
    width: Option<usize>,
    pgf_style_depth: Option<usize>,
    namespaces: bool,
) -> Option<String> {
    if pgf_style_depth.is_some_and(|depth| depth >= 64)
        || !source.contains('\n')
        || !source.contains('=')
    {
        return None;
    }
    let protected =
        syntax::protected_ranges_with_syntax(source, &config.config, &config.syntax).ok()?;
    let body = 1..source.len() - 1;
    let parsed = scan_punctuation(source, body.clone(), &protected, true)?;
    let mut entries = Vec::new();
    let mut start = body.start;
    for &(position, byte) in &parsed.points {
        if byte == b',' {
            entries.push(start..position);
            start = position + 1;
        }
    }
    entries.push(start..body.end);
    let mut edits = EditPlan::new();
    let mut assignments = BTreeMap::<usize, Vec<Assignment>>::new();
    let namespace_entries = namespaces.then(|| namespace::entries(source)).flatten();
    let tab = config.config.indent.width;
    for entry in entries {
        let key_start = trivia::skip(source, entry.start);
        let first = parsed
            .points
            .partition_point(|&(position, _)| position < key_start);
        let Some(&(equal, _)) = parsed.points[first..]
            .iter()
            .take_while(|&&(position, _)| position < entry.end)
            .find(|&&(_, byte)| byte == b'=')
        else {
            continue;
        };
        let key = source[key_start..equal].trim_end_matches([' ', '\t']);
        if key.is_empty()
            || key.contains(['\\', '{', '}', '[', ']', '$', '%', '\r', '\n'])
            || pgf_style_depth.is_none() && !declaration_records::literal_glossary_key(key)
        {
            continue;
        }
        let key_end = key_start + key.len();
        let value_start = trivia::skip(source, equal + 1);
        if config.config.tikz.enabled
            && key.ends_with("/.pic")
            && source.as_bytes().get(value_start) == Some(&b'{')
            && source[value_start..entry.end].contains('\n')
        {
            continue;
        }
        if let Some(depth) = pgf_style_depth
            && ["/.style", "/.append style", "/.prefix style"]
                .iter()
                .any(|suffix| key.ends_with(suffix))
            && source.as_bytes().get(value_start) == Some(&b'{')
            && let Some(end) = group_end(source, value_start, &protected)
            && end <= entry.end
            && trivia::skip(source, end) >= entry.end
            && let Some(value) =
                align_group_equals(&source[value_start..end], config, width, Some(depth + 1))
            && value != source[value_start..end]
        {
            edits.replace(value_start..end, value);
        }
        // The preceding comma or opening delimiter already occupies the line
        // unless the trivia before this key contains a newline.
        let Some((_, indent)) = source[entry.start..key_start].rsplit_once('\n') else {
            continue;
        };
        if !indent.chars().all(|c| c == ' ' || c == '\t') {
            continue;
        }
        // Several entries on one physical line have no vertical assignment axis.
        if source[equal..entry.end].contains('\n')
            || entry.end == body.end
            || source[entry.end..].starts_with(",\n")
            || source[entry.end..].starts_with(",\r\n")
            || source[entry.end + 1..]
                .trim_start_matches([' ', '\t'])
                .starts_with(['%', '\r', '\n'])
        {
            let after = equal
                + 1
                + source[equal + 1..entry.end]
                    .bytes()
                    .take_while(|byte| matches!(byte, b' ' | b'\t'))
                    .count();
            let axis = namespace::axis(namespace_entries.as_deref(), key_start);
            assignments.entry(axis).or_default().push(Assignment {
                key_end,
                equal,
                after,
                key_width: column(key, tab),
            });
        }
    }
    for assignments in assignments.into_values() {
        apply_assignment_padding(source, assignments, tab, width, &mut edits);
    }
    if edits.is_empty() {
        return None;
    }
    edits.apply_first_wins(source).ok()
}

struct Assignment {
    key_end: usize,
    equal: usize,
    after: usize,
    key_width: usize,
}

fn apply_assignment_padding(
    source: &str,
    assignments: Vec<Assignment>,
    tab: usize,
    width: Option<usize>,
    edits: &mut EditPlan,
) {
    if assignments.len() >= 2
        && let Some(target) = assignments.iter().map(|entry| entry.key_width).max()
    {
        let mut padding = Vec::new();
        let mut fits = target <= 4096;
        for Assignment {
            key_end,
            equal,
            after,
            key_width,
        } in assignments
        {
            let before = " ".repeat(target.saturating_sub(key_width).min(4096) + 1);
            let after_value = if source
                .as_bytes()
                .get(after)
                .is_some_and(|c| matches!(c, b'\r' | b'\n' | b'%'))
            {
                &source[equal + 1..after]
            } else {
                " "
            };
            if let Some(width) = width {
                let line_start = source[..equal].rfind('\n').map_or(0, |offset| offset + 1);
                let line_end = source[equal..]
                    .find('\n')
                    .map_or(source.len(), |offset| equal + offset);
                let mut line = source[line_start..key_end].to_owned();
                line.push_str(&before);
                line.push('=');
                line.push_str(after_value);
                line.push_str(&source[after..line_end]);
                fits &= column(line.trim_end_matches('\r'), tab) <= width;
            }
            padding.push((key_end..equal, before));
            padding.push((equal + 1..after, after_value.to_owned()));
        }
        if fits {
            for (range, text) in padding {
                edits.replace(range, text);
            }
        }
    }
}
struct NormalizedGroup<'replacement> {
    source: String,
    group: Range<usize>,
    protected: Vec<Range<usize>>,
    children: Vec<Replacement<'replacement>>,
}

fn normalize_commented_group<'a>(
    source: &str,
    group: &Range<usize>,
    removed: &[Range<usize>],
    protected: &[Range<usize>],
    children: &[Replacement<'a>],
) -> NormalizedGroup<'a> {
    let prefix_start = source[..group.start].rfind('\n').map_or(0, |pos| pos + 1);
    let suffix_end = source[group.end..]
        .find('\n')
        .map_or(source.len(), |pos| group.end + pos);
    let mut normalized = String::new();
    let mut copied = prefix_start;
    let mut removed_lengths = Vec::with_capacity(removed.len() + 1);
    let mut removed_bytes = 0;
    removed_lengths.push(removed_bytes);
    for removed in removed {
        normalized.push_str(&source[copied..removed.start]);
        copied = removed.end;
        removed_bytes += removed.len();
        removed_lengths.push(removed_bytes);
    }
    normalized.push_str(&source[copied..suffix_end]);
    let remap = |offset: usize| {
        let removed = removed.partition_point(|removed| removed.end <= offset);
        offset - prefix_start - removed_lengths[removed]
    };
    let local_protected: Vec<_> = protected
        .iter()
        .filter(|range| range.start >= group.start && range.end <= group.end)
        .map(|range| remap(range.start)..remap(range.end))
        .collect();
    let local_children: Vec<_> = children
        .iter()
        .map(|child| Replacement {
            group: remap(child.group.start)..remap(child.group.end),
            text: child.text,
        })
        .collect();
    let local_group = remap(group.start)..remap(group.end);
    NormalizedGroup {
        source: normalized,
        group: local_group,
        protected: local_protected,
        children: local_children,
    }
}
#[expect(
    clippy::too_many_lines,
    reason = "Group expansion interleaves source gaps with replacements for nested arguments."
)]
fn expand_group(
    source: &str,
    group: Range<usize>,
    candidate: &Candidate,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    newline: &str,
    children: &[Replacement<'_>],
) -> Option<String> {
    let settings = &candidate.settings;
    let body = group.start + 1..group.end - 1;
    let parsed = punctuation(source, body.clone(), protected)?;
    if !parsed.empty_comments.is_empty() {
        // Work on this source line and group only. This also lets a narrower
        // width relayout an argument formatted during a previous pass.
        let normalized =
            normalize_commented_group(source, &group, &parsed.empty_comments, protected, children);
        return expand_group(
            &normalized.source,
            normalized.group,
            candidate,
            config,
            &normalized.protected,
            newline,
            &normalized.children,
        );
    }
    let points = parsed.points;
    let tab = config.config.indent.width;
    let before = source[..group.start].rsplit('\n').next().unwrap_or("");
    let commas: Vec<_> = points
        .iter()
        .filter(|(_, byte)| *byte == b',')
        .map(|(pos, _)| *pos)
        .collect();
    if (!settings.commas || commas.is_empty())
        && (!settings.equals || !points.iter().any(|(_, byte)| *byte == b'='))
    {
        return None;
    }
    let base: String = before
        .chars()
        .take_while(|character| matches!(character, ' ' | '\t'))
        .collect();
    let bracket = source.as_bytes()[group.start] == b'[';
    let unit = config.config.indent.unit(
        if bracket {
            "optional-argument"
        } else {
            "mandatory-argument"
        },
        "argument",
    );
    let inner = format!("{base}{unit}");
    // Both key and value remain in the same mandatory-argument scope. Use
    // that structural indentation so a later indent pass retains the layout.
    let value_indent = &inner;
    let mut pieces = Vec::new();
    let mut start = body.start;
    if settings.commas {
        for comma in commas {
            pieces.push(start..comma + 1);
            start = comma + 1;
        }
    }
    pieces.push(start..body.end);
    let mut output = String::from(if bracket { "[" } else { "{" });
    let mut previous_end = body.start;
    let mut point_index = 0;
    for piece in pieces {
        let trimmed = trim_region(source, piece);
        if trimmed.is_empty() {
            continue;
        }
        let whitespace = &source[previous_end..trimmed.start];
        boundary(&mut output, !whitespace.is_empty(), newline, &inner);
        let text = &source[trimmed.clone()];
        while point_index < points.len() && points[point_index].0 < trimmed.start {
            point_index += 1;
        }
        let equal = settings
            .equals
            .then(|| {
                points[point_index..]
                    .iter()
                    .take_while(|(pos, _)| *pos < trimmed.end)
                    .find(|(_, byte)| *byte == b'=')
            })
            .flatten();
        let expand_equal = equal.is_some()
            && (settings.mode == ArgumentsMode::Expand
                || settings
                    .width
                    .is_some_and(|width| column(&format!("{inner}{text}"), tab) > width));
        if let Some((equal, _)) = equal.filter(|_| expand_equal) {
            copy_children(&mut output, source, trimmed.start..equal + 1, children);
            let value = trim_region(source, equal + 1..trimmed.end);
            if !value.is_empty() {
                boundary(&mut output, value.start > equal + 1, newline, value_indent);
                copy_children(&mut output, source, value, children);
            }
        } else if candidate.keys == KeyLayout::TikzSet
            && let Some((key, value)) = text.split_once('=')
            && key.trim_end().ends_with("/.pic")
            && !key.contains(['%', '{', '\\', '\n'])
            && value.trim_start().starts_with("{\\")
            && value.contains('\n')
            && let start = trimmed.end - value.trim_start().len() + 1
            && protected_at(start, protected).is_none()
        {
            copy_children(&mut output, source, trimmed.start..start, children);
            boundary(&mut output, false, newline, &inner);
            output.push_str(&unit);
            copy_children(&mut output, source, start..trimmed.end, children);
        } else {
            copy_children(&mut output, source, trimmed.clone(), children);
        }
        previous_end = trimmed.end;
    }
    boundary(&mut output, previous_end < body.end, newline, &base);
    output.push(if bracket { ']' } else { '}' });
    Some(output)
}

pub(crate) fn is_active(source: &str, config: &CompiledConfig) -> bool {
    width_layout_is_active(config)
        || load_arguments_present(source, config)
        || declaration_lists::is_active(source, config)
        || institute_epigraph::is_active(source, config)
        || environment_columns::active(source, config)
        || listing_header::active(source, config)
        || package_calls::active(source, config)
        || csvsimple_reader::active(source, config)
        || package_records::active(source, config)
        || nicematrix::active(source, config)
        || package_key_lists::is_active(source, config)
        || tcolorbox_factory::is_active(source, config)
        || repeated::is_active(source, config)
        || package_argument_candidates(source, config)
        || bibliographic_list_candidates(source, config)
}

fn package_argument_candidates(source: &str, config: &CompiledConfig) -> bool {
    config.config.breaks.enabled
        && config.config.arguments.mode != ArgumentsMode::Preserve
        && [
            r"\adjustbox",
            r"\babelprovide",
            r"\DeclareQuoteStyle",
            r"\SetProtrusion",
        ]
        .iter()
        .any(|name| source.contains(name))
}

fn bibliographic_list_candidates(source: &str, config: &CompiledConfig) -> bool {
    config.config.arguments.mode != crate::argument_layout::ArgumentsMode::Preserve
        && source.contains(',')
        && (source.contains("cite")
            || source.contains("Cite")
            || source.contains(r"\bibliography")
            || source.contains(r"\addtocategory"))
}

fn is_bibliographic_list_command(name: &str) -> bool {
    matches!(
        name,
        "bibliography"
            | "addtocategory"
            | "cite"
            | "nocite"
            | "Cite"
            | "citet"
            | "citep"
            | "citealp"
            | "citealt"
            | "citeauthor"
            | "citeyear"
            | "citeyearpar"
            | "parencite"
            | "Parencite"
            | "autocite"
            | "Autocite"
            | "textcite"
            | "Textcite"
            | "footcite"
            | "smartcite"
            | "Smartcite"
            | "supercite"
            | "fullcite"
            | "footfullcite"
    )
}

fn bibliographic_list_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<EditPlan<'static>, FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let mut edits = EditPlan::new();
    for token in parsed.commands() {
        let Some((raw, end)) = syntax::command_at(source, token.span.start) else {
            continue;
        };
        let name = raw.trim_end_matches('*');
        if !is_bibliographic_list_command(name)
            || analysis.declared_commands().contains(name)
            || config.config.syntax.commands.contains_key(name)
            || config.config.protect.commands.iter().any(|s| s == name)
            || config.config.arguments.rules.contains_key(name)
        {
            continue;
        }
        let slots: &[u8] = if name == "bibliography" {
            let context = analysis.model().invocation_context_at(token.span.start);
            if raw != name
                || context.possibly_has_package("biblatex")
                || context.possibly_has_package("multibbl")
            {
                continue;
            }
            b"g"
        } else if name == "addtocategory" {
            if raw != name
                || !analysis
                    .model()
                    .invocation_context_at(token.span.start)
                    .has_package("biblatex")
            {
                continue;
            }
            b"gg"
        } else {
            b"oom"
        };
        let groups = crate::layout::signature_argument_ranges(
            source,
            end..source.len(),
            slots.iter().copied(),
        );
        if name == "addtocategory" && groups.len() != 2 {
            continue;
        }
        let Some(group) = groups.last().filter(|r| source.as_bytes()[r.start] == b'{') else {
            continue;
        };
        let inner = &source[group.start + 1..group.end - 1];
        if !inner.contains(',')
            || !inner.contains([' ', '\t'])
            || inner.split(',').any(|key| {
                let key = key.trim_matches([' ', '\t']);
                key.is_empty()
                    || !key
                        .chars()
                        .all(|c| c.is_alphanumeric() || "-_:./+".contains(c))
            })
        {
            continue;
        }
        for (comma, _) in inner.match_indices(',') {
            let left = inner[..comma].trim_end_matches([' ', '\t']).len();
            let right = comma + 1 + inner[comma + 1..].len()
                - inner[comma + 1..].trim_start_matches([' ', '\t']).len();
            let base = group.start + 1;
            if left < comma {
                edits.replace(base + left..base + comma, "");
            }
            if right > comma + 1 {
                edits.replace(base + comma + 1..base + right, "");
            }
        }
    }
    Ok(edits)
}

fn width_layout_is_active(config: &CompiledConfig) -> bool {
    settings("includegraphics", config).is_some()
        || config
            .config
            .arguments
            .commands
            .iter()
            .chain(config.config.arguments.rules.keys())
            .any(|name| settings(name, config).is_some())
}

/// Format configured command arguments in `source`.
///
/// # Errors
///
/// Returns an error when parsing or argument-layout planning fails.
pub fn format_arguments(source: &str, config: &CompiledConfig) -> Result<String, FormatError> {
    format_arguments_for_kind(source, config, FileKind::Tex)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyLayout {
    Default,
    Ctex,
    TikzSet,
    TikzStyle,
}

struct Candidate {
    trim_options: bool,
    group: Range<usize>,
    keys: KeyLayout,
    hyper_options: bool,
    namespaces: bool,
    settings: Settings,
    children: Vec<usize>,
    resume: usize,
}

pub(crate) fn format_arguments_for_kind(
    source: &str,
    config: &CompiledConfig,
    kind: FileKind,
) -> Result<String, FormatError> {
    format_arguments_with_context(source, config, kind, &mut ParseContext::new(config))
        .map(std::borrow::Cow::into_owned)
}

pub(crate) fn format_arguments_with_context<'s>(
    source: &'s str,
    config: &CompiledConfig,
    kind: FileKind,
    parsing: &mut ParseContext<'_>,
) -> Result<std::borrow::Cow<'s, str>, FormatError> {
    let text = format_special_arguments(source, config, parsing)?;
    format_width_arguments(text, config, kind, parsing)
}

fn format_special_arguments<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<std::borrow::Cow<'s, str>, FormatError> {
    use std::borrow::Cow;

    let mut text = if load_arguments_present(source, config) {
        normalize_load_arguments(source, config, parsing)?
    } else {
        Cow::Borrowed(source)
    };
    if bibliographic_list_candidates(&text, config)
        && let Cow::Owned(updated) =
            bibliographic_list_edits(&text, config, parsing)?.apply_borrowing(&text)?
    {
        text = Cow::Owned(updated);
    }
    if declaration_lists::is_active(&text, config)
        && let Cow::Owned(updated) = declaration_lists::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if institute_epigraph::is_active(&text, config)
        && let Cow::Owned(updated) = institute_epigraph::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if package_calls::active(&text, config)
        && let Cow::Owned(updated) = package_calls::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if csvsimple_reader::active(&text, config)
        && let Cow::Owned(updated) = csvsimple_reader::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if nicematrix::active(&text, config)
        && let Cow::Owned(updated) = nicematrix::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if environment_columns::active(&text, config)
        && let Cow::Owned(updated) = environment_columns::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if listing_header::active(&text, config)
        && let Cow::Owned(updated) = listing_header::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if package_key_lists::is_active(&text, config)
        && let Cow::Owned(updated) = package_key_lists::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if let Cow::Owned(updated) = titlesec_spacing::format(&text, config, parsing)? {
        text = Cow::Owned(updated);
    }
    if tcolorbox_factory::is_active(&text, config)
        && let Cow::Owned(updated) = tcolorbox_factory::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if package_records::active(&text, config)
        && let Cow::Owned(updated) = package_records::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if repeated::is_active(&text, config)
        && let Cow::Owned(updated) = repeated::format(&text, config, parsing)?
    {
        text = Cow::Owned(updated);
    }
    if package_argument_candidates(&text, config) {
        for collect in [
            style_declarations::collect_edits,
            box_and_language_options::collect_edits,
        ] {
            let edits = collect(&text, config, parsing)?.edits;
            if let Cow::Owned(updated) = edits.resolve_first_wins().apply_borrowing(&text)? {
                text = Cow::Owned(updated);
            }
        }
    }
    Ok(text)
}

fn format_width_arguments<'s>(
    text: std::borrow::Cow<'s, str>,
    config: &CompiledConfig,
    kind: FileKind,
    parsing: &mut ParseContext<'_>,
) -> Result<std::borrow::Cow<'s, str>, FormatError> {
    use std::borrow::Cow;

    if !width_layout_is_active(config) {
        return Ok(text);
    }
    let source = text.as_ref();
    // Raw command candidates are a superset of executable invocations. A name
    // inside a comment or literal may request extra work, but cannot hide one.
    let selected: HashSet<&str> = config
        .config
        .arguments
        .commands
        .iter()
        .chain(config.config.arguments.rules.keys())
        .map(String::as_str)
        .chain(std::iter::once("includegraphics"))
        .collect();
    let mut initials = [false; 256];
    let mut empty_prefix = false;
    for name in &selected {
        if let Some(&first) = name.trim_end_matches('*').as_bytes().first() {
            initials[usize::from(first)] = true;
        } else {
            empty_prefix = true;
        }
    }
    if !memchr::memchr_iter(b'\\', source.as_bytes()).any(|at| {
        empty_prefix
            || source
                .as_bytes()
                .get(at + 1)
                .is_some_and(|&first| initials[usize::from(first)])
                && selected
                    .iter()
                    .any(|name| source[at + 1..].starts_with(name.trim_end_matches('*')))
    }) {
        return Ok(text);
    }
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let literals = parsed.literal_arguments(config);
    let mut combined;
    let protected = if literals.is_empty() {
        parsed.protected.as_slice()
    } else {
        combined = Vec::with_capacity(parsed.protected.len() + literals.len());
        combined.extend_from_slice(&parsed.protected);
        combined.extend_from_slice(literals);
        crate::ranges::merge_ranges(&mut combined);
        combined.as_slice()
    };
    let (candidates, roots) = scan_candidates(source, config, &analysis, protected, |name| {
        (empty_prefix
            || name
                .as_bytes()
                .first()
                .is_some_and(|&byte| initials[usize::from(byte)]))
            && (selected.contains(name)
                || name.ends_with('*') && selected.contains(name.trim_end_matches('*')))
    });
    if candidates.is_empty() {
        return Ok(text);
    }
    let (output, changed_groups) =
        render_candidate_tree(source, config, protected, &candidates, roots)?;
    match output {
        Cow::Borrowed(_) => Ok(text),
        Cow::Owned(output) => {
            crate::layout::indent_after_arguments(&output, config, kind, parsing, &changed_groups)
                .map(Cow::Owned)
        }
    }
}

fn environment_selector<'a>(
    source: &str,
    name: &'a str,
    command_end: usize,
    analysis: &SourceAnalysis,
    config: &CompiledConfig,
) -> (&'a str, usize) {
    if name == "begin"
        && let Some((env, true, end)) = syntax::env_after_command(source, name, command_end)
    {
        let selector = match env {
            "tblr" => "begin{tblr}",
            "longtblr" => "begin{longtblr}",
            "talltblr" => "begin{talltblr}",
            "tcolorbox" => "begin{tcolorbox}",
            _ => "",
        };
        if !selector.is_empty()
            && !analysis.declared_environments().contains(env)
            && !config.config.syntax.environment_arguments.contains_key(env)
        {
            (selector, end)
        } else {
            (name, command_end)
        }
    } else {
        (name, command_end)
    }
}

pub(crate) fn tikz_style_arguments(
    source: &str,
    command_end: usize,
    protected: &[Range<usize>],
) -> Option<[Range<usize>; 2]> {
    let skip = |cursor| trivia::header_trivia_end(source, cursor, source.len());
    let start = skip(command_end)?;
    if source.as_bytes().get(start) != Some(&b'{') || protected_at(start, protected).is_some() {
        return None;
    }
    let name_end = group_end(source, start, protected)?;
    let separator = skip(name_end)?;
    if source.as_bytes().get(separator) != Some(&b'=') {
        return None;
    }
    let open = skip(separator + 1)?;
    if source.as_bytes().get(open) != Some(&b'[') || protected_at(open, protected).is_some() {
        return None;
    }
    Some([start..name_end, open..group_end(source, open, protected)?])
}

#[expect(
    clippy::too_many_lines,
    reason = "Argument selection handles syntax forms while preserving one precedence order."
)]
fn selected_argument(
    source: &str,
    name: &str,
    command_end: usize,
    settings: &Settings,
    config: &CompiledConfig,
    declared: &HashSet<String>,
    protected: &[Range<usize>],
) -> Option<(Range<usize>, usize)> {
    let base = name.trim_end_matches('*');
    if matches!(
        base,
        "usetikzlibrary"
            | "hypersetup"
            | "geometry"
            | "usepgflibrary"
            | "usepgfplotslibrary"
            | "documentclass"
            | "usepackage"
            | "setlist"
            | "lstset"
            | "pgfkeys"
            | "pgfplotsset"
            | "tikzset"
            | "tikzstyle"
    ) && declared.contains(base)
        && !config.config.arguments.rules.contains_key(name)
    {
        return None;
    }
    let syntax_rule = config.config.syntax.commands.get(base).or_else(|| {
        crate::packages::commands::builtin_command_rule(base).filter(|_| !declared.contains(base))
    });
    if settings.optional_argument.is_none()
        && syntax_rule
            .and_then(|rule| rule.arguments)
            .is_some_and(|count| settings.argument >= count)
    {
        return None;
    }
    let optional = syntax_rule.is_none_or(|rule| rule.optional_arguments);
    if name == "tikzstyle"
        && !config.config.arguments.rules.get(name).is_some_and(|rule| {
            rule.mandatory_argument.is_some() || rule.optional_argument.is_some()
        })
    {
        if syntax_rule.is_some() {
            return None;
        }
        let [_, options] = tikz_style_arguments(source, command_end, protected)?;
        Some((options.clone(), options.end))
    } else if name == "ctexset" {
        let start = trivia::skip(source, command_end);
        protected_at(start, protected)
            .filter(|span| {
                settings.argument == 0
                    && settings.optional_argument.is_none()
                    && !config.config.syntax.commands.contains_key(name)
                    && span.start == command_end
                    && source.as_bytes().get(start) == Some(&b'{')
                    && syntax::balanced_end(source, start, b'{', b'}') == Some(span.end)
            })
            .map(|span| (start..span.end, span.end))
    } else if let Some(env) = base
        .strip_prefix("begin{")
        .and_then(|s| s.strip_suffix('}'))
        && settings.argument == 0
        && settings.optional_argument.is_none()
    {
        syntax::column_specification(source, env, command_end)
            .filter(|group| protected_at(group.start, protected) == Some(group))
            .map(|group| {
                let end = group.end;
                (group, end)
            })
    } else if library_loader(base)
        && !config
            .config
            .arguments
            .rules
            .get(name)
            .or_else(|| config.config.arguments.rules.get(base))
            .is_some_and(|rule| {
                rule.mandatory_argument.is_some() || rule.optional_argument.is_some()
            })
        && !config.config.syntax.commands.contains_key(name)
    {
        let start = trivia::skip(source, command_end);
        matches!(source.as_bytes().get(start), Some(b'{' | b'['))
            .then(|| group_end(source, start, protected))
            .flatten()
            .filter(|_| protected_at(start, protected).is_none())
            .map(|end| (start..end, end))
    } else if base == "setlist"
        && settings.optional_argument.is_none()
        && settings.argument == 0
        && !config.config.syntax.commands.contains_key(base)
    {
        let mut last = None;
        let end = visit_signature_groups(source, command_end, "oom", protected, |group| {
            last = Some(group);
        })?;
        let group = last?;
        (source.as_bytes()[group.start] == b'{' && protected_at(group.start, protected).is_none())
            .then_some((group, end))
    } else if let Some(index) = settings.optional_argument {
        optional_group(
            source,
            name,
            command_end,
            index,
            config,
            declared,
            protected,
        )
    } else {
        argument_group(source, command_end, settings.argument, optional, protected).map(|group| {
            let resume = group.end;
            (group, resume)
        })
    }
}

fn skip_text_math(
    source: &str,
    cursor: usize,
    text_end: usize,
    protected: &[Range<usize>],
) -> usize {
    let Some(relative) = source[cursor..text_end].find('$') else {
        return text_end;
    };
    let math_start = cursor + relative;
    math_end(source, math_start, source.len(), protected).unwrap_or(math_start + 1)
}

#[derive(Default)]
struct CandidateTree {
    candidates: Vec<Candidate>,
    parents: Vec<usize>,
    roots: Vec<usize>,
}
impl CandidateTree {
    fn resume_after_groups(&mut self, mut cursor: usize) -> Option<usize> {
        let depth = self.parents.len();
        while let Some(parent) = self
            .parents
            .pop_if(|parent| cursor >= self.candidates[*parent].group.end - 1)
        {
            cursor = cursor.max(self.candidates[parent].resume);
        }
        (depth != self.parents.len()).then_some(cursor)
    }
    fn insert(&mut self, candidate: Candidate) -> Option<usize> {
        let resume = candidate.resume;
        if self
            .parents
            .last()
            .is_some_and(|&parent| resume > self.candidates[parent].group.end - 1)
        {
            return None;
        }
        // The tree is traversed iteratively. Extremely deep
        // selected invocations retain their deeper body instead
        // of building unbounded intermediate formatted strings.
        if self.parents.len() >= 128 {
            return Some(candidate.group.end);
        }
        let index = self.candidates.len();
        if let Some(&parent) = self.parents.last() {
            self.candidates[parent].children.push(index);
        } else {
            self.roots.push(index);
        }
        let cursor = candidate.group.start + 1;
        self.candidates.push(candidate);
        self.parents.push(index);
        Some(cursor)
    }
}
fn has_literate_setting(source: &str, group: &Range<usize>) -> bool {
    let body = &source[group.start + 1..group.end - 1];
    body.contains("literate")
        && packages::keys::definition_entries(body)
            .iter()
            .any(|entry| {
                body[entry.clone()]
                    .split_once('=')
                    .is_some_and(|(key, _)| key.trim() == "literate")
            })
}
fn next_protected_end(ranges: &mut &[Range<usize>], cursor: usize) -> Option<usize> {
    while ranges.first().is_some_and(|range| range.end <= cursor) {
        *ranges = &ranges[1..];
    }
    ranges
        .first()
        .filter(|range| range.start <= cursor)
        .map(|range| range.end)
}

#[expect(
    clippy::too_many_lines,
    reason = "The scanner tracks protected ranges and candidate positions in a single traversal."
)]
fn scan_candidates(
    source: &str,
    config: &CompiledConfig,
    analysis: &SourceAnalysis,
    protected: &[Range<usize>],
    selected_name: impl Fn(&str) -> bool,
) -> (Vec<Candidate>, Vec<usize>) {
    let declared = analysis.declared_commands();
    let lexical_tokens = analysis.model().tokens();
    let mut remaining_protected = protected;
    let mut tree = CandidateTree::default();
    let mut cursor = 0;
    let mut token_index = 0;
    while token_index < lexical_tokens.len() {
        if let Some(next) = tree.resume_after_groups(cursor) {
            cursor = next;
            token_index = lexical_tokens.partition_point(|token| token.span.end <= cursor);
            if token_index >= lexical_tokens.len() {
                break;
            }
        }
        let token = &lexical_tokens[token_index];
        cursor = cursor.max(token.span.start);
        if let Some(end) = next_protected_end(&mut remaining_protected, cursor) {
            cursor = end;
            token_index = lexical_tokens.partition_point(|token| token.span.end <= cursor);
            continue;
        }
        if token.kind == SourceTokenKind::Opaque || token.kind == SourceTokenKind::Comment {
            cursor = token.span.end;
            token_index += 1;
            continue;
        }
        if token.kind == SourceTokenKind::Text {
            cursor = skip_text_math(source, cursor, token.span.end, protected);
            match cursor.cmp(&token.span.end) {
                Ordering::Less => {}
                Ordering::Equal => token_index += 1,
                Ordering::Greater => {
                    token_index = lexical_tokens.partition_point(|token| token.span.end <= cursor);
                }
            }
            continue;
        }
        if token.kind == SourceTokenKind::Control
            && let Some((name, command_end)) = token.control(source)
        {
            if matches!(name, "(" | "[")
                && let Some(math_end) = math_end(source, cursor, source.len(), protected)
            {
                cursor = math_end;
                token_index = lexical_tokens.partition_point(|token| token.span.end <= cursor);
                continue;
            }
            let (name, command_end) =
                environment_selector(source, name, command_end, analysis, config);
            if let Some(settings) = selected_name(name)
                .then(|| settings(name, config))
                .flatten()
            {
                let base = name.trim_end_matches('*');
                let selected = selected_argument(
                    source,
                    name,
                    command_end,
                    &settings,
                    config,
                    declared,
                    protected,
                );
                if let Some((group, resume)) = selected {
                    if base == "lstset"
                        && !config.config.arguments.rules.contains_key(name)
                        && has_literate_setting(source, &group)
                    {
                        cursor = resume;
                    } else if let Some(next) = tree.insert(Candidate {
                        trim_options: trims_option_spaces(
                            name,
                            source[group.end..resume].trim(),
                            &source[group.start + 1..group.end - 1],
                            &settings,
                            analysis.model().invocation_context_at(token.span.start),
                        ) && !config.config.syntax.commands.contains_key(name)
                            && !declared.contains(name)
                            && !analysis.has_translation_risk()
                            && analysis
                                .model()
                                .invocation_rule(token.span.start)
                                .is_none_or(|rule| rule.origin == RuleOrigin::Builtin),
                        group,
                        keys: match name {
                            "ctexset" => KeyLayout::Ctex,
                            "tikzset" => KeyLayout::TikzSet,
                            "tikzstyle" => KeyLayout::TikzStyle,
                            _ => KeyLayout::Default,
                        },
                        hyper_options: name == "hypersetup"
                            && settings.argument == 0
                            && settings.optional_argument.is_none(),
                        namespaces: namespace::eligible(token, name, &settings, config, analysis),
                        settings,
                        children: Vec::new(),
                        resume,
                    }) {
                        cursor = next;
                    } else {
                        cursor = command_end;
                        token_index += 1;
                        continue;
                    }
                    token_index = lexical_tokens.partition_point(|token| token.span.end <= cursor);
                    continue;
                }
            }
            cursor = command_end;
        } else {
            cursor = token.span.end;
        }
        token_index += 1;
    }
    (tree.candidates, tree.roots)
}
fn render_candidate_tree<'s>(
    source: &'s str,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    candidates: &[Candidate],
    roots: Vec<usize>,
) -> Result<(std::borrow::Cow<'s, str>, Vec<Range<usize>>), FormatError> {
    let mut rendered: Vec<Option<String>> = (0..candidates.len()).map(|_| None).collect();
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut measured_line = None;
    for index in (0..candidates.len()).rev() {
        let candidate = &candidates[index];
        let children: Vec<_> = candidate
            .children
            .iter()
            .filter_map(|&child| {
                rendered[child].as_deref().map(|text| Replacement {
                    group: candidates[child].group.clone(),
                    text,
                })
            })
            .collect();
        let inner_protection;
        let group_protection = if candidate.keys != KeyLayout::Ctex
            && protected_at(candidate.group.start, protected) == Some(&candidate.group)
        {
            let local = &source[candidate.group.clone()];
            let Ok(ranges) = syntax::protected_ranges(local, &config.config) else {
                continue;
            };
            inner_protection = ranges
                .into_iter()
                .map(|range| candidate.group.start + range.start..candidate.group.start + range.end)
                .collect::<Vec<_>>();
            &inner_protection
        } else {
            protected
        };
        let mut result = format_group(
            source,
            candidate,
            config,
            group_protection,
            &children,
            newline,
            &mut measured_line,
        );
        if result.is_none() && !children.is_empty() {
            let mut text = String::new();
            copy_children(&mut text, source, candidate.group.clone(), &children);
            result = Some(text);
        }
        rendered[index] = result.filter(|text| text != &source[candidate.group.clone()]);
        for &child in &candidate.children {
            rendered[child] = None;
        }
    }
    let mut edits = EditPlan::new();
    for index in roots {
        if let Some(text) = rendered[index].take() {
            let group = &candidates[index].group;
            edits.replace(group.clone(), text);
        }
    }
    edits.apply_ordered_with_ranges(source)
}
const LOADERS: &[&str] = &[
    "usepackage",
    "RequirePackage",
    "RequirePackageWithOptions",
    "documentclass",
    "LoadClass",
    "LoadClassWithOptions",
    "usetikzlibrary",
    "usepgflibrary",
    "usepgfplotslibrary",
];

fn library_loader(name: &str) -> bool {
    matches!(
        name,
        "usetikzlibrary" | "usepgflibrary" | "usepgfplotslibrary"
    )
}

fn load_arguments_present(source: &str, config: &CompiledConfig) -> bool {
    config.config.arguments.mode != crate::argument_layout::ArgumentsMode::Preserve
        && LOADERS.iter().any(|name| source.contains(name))
}

/// Loader names and outer option separators have a literal grammar. Keep
/// nested option values and commented arguments byte-for-byte intact.
fn normalize_load_arguments<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<std::borrow::Cow<'s, str>, FormatError> {
    let parsed = parsing.snapshot(source, true, false)?;
    let analysis = parsed.analysis(&config.config);
    let mut edits = EditPlan::new();
    for token in parsed.commands() {
        let suffix = &source.as_bytes()[token.span.start + 1..];
        if !matches!(suffix.first(), Some(b'u' | b'R' | b'd' | b'L'))
            || !LOADERS
                .iter()
                .any(|name| suffix.starts_with(name.as_bytes()))
        {
            continue;
        }
        let Some((name, after)) = analysis
            .model()
            .control_at(token.span.start)
            .or_else(|| syntax::command_at(source, token.span.start))
        else {
            continue;
        };
        if !LOADERS.contains(&name)
            || config.config.syntax.commands.contains_key(name)
            || config.config.arguments.rules.get(name).is_some_and(|rule| {
                rule.mode.unwrap_or(config.config.arguments.mode) == ArgumentsMode::Preserve
                    || rule.mandatory_argument.is_some()
                    || rule.optional_argument.is_some()
            })
            || analysis
                .model()
                .invocation_rule(token.span.start)
                .is_some_and(|rule| rule.origin != RuleOrigin::Builtin)
        {
            continue;
        }
        let library = library_loader(name);
        if library
            && (!config
                .config
                .arguments
                .commands
                .iter()
                .any(|entry| entry == name)
                || analysis.declared_commands().contains(name))
        {
            continue;
        }
        let signature =
            if library && source.as_bytes().get(trivia::skip(source, after)) == Some(&b'[') {
                "o"
            } else if library || name.ends_with("WithOptions") {
                "m"
            } else {
                "om"
            };
        for argument in
            crate::layout::signature_argument_ranges(source, after..source.len(), signature.bytes())
        {
            // Loader arguments can be unbraced token arguments. They are
            // already in their TeX form and have no key-list body to edit.
            // Restrict normalization to the delimiters understood by the
            // loader grammar so a one-token argument cannot underflow here.
            let Some((&open, &close)) = source
                .as_bytes()
                .get(argument.start)
                .zip(source.as_bytes().get(argument.end.saturating_sub(1)))
            else {
                continue;
            };
            if !matches!((open, close), (b'{', b'}') | (b'[', b']'))
                || argument.end <= argument.start + 1
            {
                continue;
            }
            let body = argument.start + 1..argument.end - 1;
            let text = &source[body.clone()];
            if !text.contains([' ', '\t']) || text.contains(['%', '\\', '\r', '\n']) {
                continue;
            }
            let mut normalized = String::with_capacity(text.len());
            for entry in packages::keys::definition_entries(text) {
                let entry = &text[entry];
                let (value, comma) = entry.strip_suffix(',').map_or((entry, ""), |s| (s, ","));
                normalized.push_str(value.trim_matches([' ', '\t']));
                normalized.push_str(comma);
            }
            if normalized != text {
                edits.replace(body, normalized);
            }
        }
    }
    edits.resolve_first_wins().apply_borrowing(source)
}
