//! Paragraph layout, comment wrapping and configurable sentence boundaries.
//!
//! Prose layout keeps argument, mathematics and literal spans atomic.
//! Standard text arguments have a separate whitespace-safe wrap pass.
//! Multi-line atomic spans form paragraph boundaries.

use crate::edit_plan::{EditOrigin, EditPlan, RuleEdits};
use crate::parse_context::ParseContext;
use crate::syntax::{BlockKind, SharedBlock};
use crate::{CompiledConfig, Config, FormatError};
use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;

mod balanced;
mod cjk_newline;
mod command_rules;
mod list_item_text;
mod listing_caption;
mod package_text;
mod theorem_titles;
mod typography;

pub(crate) use package_text::plain_prose_body;

/// Selects how eligible prose breakpoints are chosen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WrapStrategy {
    /// Stream the text, preferring nearby sentence endings on overflow.
    #[default]
    Greedy,
    /// Minimize paragraph-wide line badness and breakpoint penalties.
    Balanced,
}

/// Places prose processing before or after alignment in the TeX pipeline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    /// Process prose before aligning tables and equations.
    #[default]
    Before,
    /// Process prose after aligning tables and equations.
    After,
}

/// Layout of the text following an explicit item label or paragraph heading.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LabelMode {
    /// Keep the label and its text inline without requesting a hanging layout.
    #[default]
    Inline,
    /// Use an indented continuation for the label's body or the heading text.
    Hanging,
    /// Keep short labels or titles inline when they fit the available width.
    Auto,
}

/// Selects how eligible prose lines are joined and wrapped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WrapMode {
    /// Keep prose line breaks unchanged.
    #[default]
    Preserve,
    /// Wrap overflowing lines while keeping existing line boundaries.
    Wrap,
    /// Carry overflow onto following lines while retaining later boundaries.
    Stable,
    /// Join eligible lines without applying a width limit.
    Unwrap,
    /// Join eligible lines and wrap the resulting paragraphs.
    Rewrap,
}

/// Controls whether a word wider than the available line is split.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LongWordsMode {
    /// Keep long words intact, allowing them to overflow.
    #[default]
    Overflow,
    /// Split long plain words at grapheme boundaries.
    Break,
}

/// Controls prose reflow, including which TeX arguments are eligible for wrapping.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "Each switch controls an independently configurable prose behavior."
)]
pub struct WrapConfig {
    /// Layout mode for paragraph and subparagraph titles.
    #[serde(rename = "paragraph-headings")]
    pub paragraph_mode: LabelMode,
    /// `preserve`, `wrap`, `stable`, `unwrap`, or `rewrap` (join then wrap).
    pub mode: WrapMode,
    /// Breakpoint selection in wrap, stable and rewrap modes.
    pub strategy: WrapStrategy,
    /// Prefer nearby sentence endings, then Chinese clause punctuation, on
    /// overflow.
    pub prefer_sentence_ends: bool,
    /// Keep figure and table names with a following literal reference.
    pub keep_reference_names: bool,
    /// Keep a plain number and a recognized unit symbol on the same source line.
    pub keep_number_units: bool,
    /// Keep the last two English words together when they fit on a continuation.
    pub avoid_lone_last_word: bool,
    /// Pipeline stage for prose wrapping, independent of sentence splitting.
    #[serde(rename = "stage")]
    pub when: Stage,
    /// Additional control-word names allowed to begin prose lines.
    pub prose_commands: Vec<String>,
    /// Standard commands whose ordinary text argument may wrap at existing
    /// ASCII whitespace. None selects the safe defaults in wrap mode;
    /// an explicit empty list disables argument wrapping.
    pub text_commands: Option<Vec<String>>,
    /// Additional plain-text characters after which wrapping may break.
    pub break_chars: Vec<char>,
    /// Regex matching the beginning of an eligible prose block.
    pub begin_pattern: Option<String>,
    /// Regex before which a prose block ends; the remaining source line is kept.
    pub end_before_pattern: Option<String>,
    /// Regex matching the end of the source line preceding a new prose block.
    pub follow_pattern: Option<String>,
    /// Inserted wrap separator. Empty chooses the source line ending.
    pub separator: String,
    /// `overflow` keeps words intact; `break` splits plain text at graphemes.
    #[serde(rename = "long-words")]
    pub huge: LongWordsMode,
}

impl Default for WrapConfig {
    fn default() -> Self {
        Self {
            paragraph_mode: LabelMode::Inline,
            mode: WrapMode::Preserve,
            strategy: WrapStrategy::Greedy,
            prefer_sentence_ends: true,
            keep_reference_names: true,
            keep_number_units: true,
            avoid_lone_last_word: false,
            when: Stage::Before,
            prose_commands: Vec::new(),
            text_commands: None,
            break_chars: Vec::new(),
            begin_pattern: None,
            end_before_pattern: None,
            follow_pattern: None,
            separator: String::new(),
            huge: LongWordsMode::Overflow,
        }
    }
}

/// Controls sentence boundaries and continuation indentation independently of wrapping.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct SentenceConfig {
    /// Start each detected sentence in eligible prose on its own line.
    pub enabled: bool,
    /// Keep existing physical line boundaries inside a sentence.
    pub preserve_line_breaks: bool,
    /// Pipeline stage for sentence splitting, independent of prose wrapping.
    #[serde(rename = "stage")]
    pub when: Stage,
    /// Abbreviations such as `Dr.` whose final period should not end a sentence.
    pub abbreviations: Vec<String>,
    /// Optional regex matching the beginning of the following sentence.
    pub begin_pattern: Option<String>,
    /// Optional regex matching a sentence ending, including its punctuation.
    pub end_pattern: Option<String>,
    /// Additional indentation on newly separated sentence lines.
    pub indent: String,
    /// Prose blocks containing this regex are excluded from sentence changes.
    pub exclude_pattern: Option<String>,
}

impl Default for SentenceConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            preserve_line_breaks: true,
            when: Stage::Before,
            abbreviations: [
                "Mr.", "Mrs.", "Ms.", "Dr.", "Prof.", "Sr.", "Jr.", "e.g.", "i.e.", "et al.",
                "vs.", "cf.", "Fig.", "Figs.", "Eq.", "Eqs.", "Sec.", "Secs.", "No.",
            ]
            .map(String::from)
            .into(),
            begin_pattern: None,
            end_pattern: None,
            indent: String::new(),
            exclude_pattern: None,
        }
    }
}

#[derive(Debug)]
enum Pattern {
    Linear(regex::Regex),
    Advanced(fancy_regex::Regex),
}

impl Pattern {
    fn compile(pattern: &str) -> Result<Self, String> {
        regex::Regex::new(pattern).map_or_else(
            |_| {
                fancy_regex::RegexBuilder::new(pattern)
                    .backtrack_limit(1_000_000)
                    .build()
                    .map(Self::Advanced)
                    .map_err(|error| error.to_string())
            },
            |regex| Ok(Self::Linear(regex)),
        )
    }

    fn find(&self, text: &str) -> Result<Option<Range<usize>>, String> {
        match self {
            Self::Linear(regex) => Ok(regex.find(text).map(|m| m.range())),
            Self::Advanced(regex) => regex
                .find(text)
                .map(|m| m.map(|m| m.range()))
                .map_err(|error| error.to_string()),
        }
    }

    fn matches(&self, text: &str) -> Result<Vec<Range<usize>>, String> {
        match self {
            Self::Linear(regex) => Ok(regex.find_iter(text).map(|m| m.range()).collect()),
            Self::Advanced(regex) => regex
                .find_iter(text)
                .map(|m| m.map(|m| m.range()).map_err(|error| error.to_string()))
                .collect(),
        }
    }
}

/// Patterns and command lookups shared by prose passes using the same configuration.
#[derive(Debug)]
pub struct CompiledText {
    sentence_begin: Option<Pattern>,
    sentence_end: Pattern,
    default_ending: bool,
    abbreviations: Vec<String>,
    abbreviation_context: usize,
    block_begin: Option<Pattern>,
    block_end: Option<Pattern>,
    block_follow: Option<Pattern>,
    sentence_exclude: Option<Pattern>,
    prose_commands: HashSet<String>,
    text_commands: HashSet<String>,
    break_chars: HashSet<char>,
}

fn add_text_command(entry: &str, text_commands: &mut HashSet<String>) -> Result<(), String> {
    let name = entry.strip_prefix('\\').unwrap_or(entry);
    if !command_rules::package_command(name) && command_rules::argument_signature(name).is_none() {
        return Err(format!(
            "wrap.text-commands requires a supported ordinary-text command: {entry:?}"
        ));
    }
    text_commands.insert(name.to_owned());
    Ok(())
}

fn compile_wrap_commands(wrap: &WrapConfig) -> Result<(HashSet<String>, HashSet<String>), String> {
    let mut prose_commands = HashSet::new();
    for name in &wrap.prose_commands {
        let name = name.strip_prefix('\\').unwrap_or(name);
        let name = name.strip_suffix('*').unwrap_or(name);
        if name.is_empty()
            || !name
                .chars()
                .all(|character| character.is_ascii_alphabetic() || "@_:".contains(character))
        {
            return Err("wrap.prose-commands must contain control-word names".into());
        }
        prose_commands.insert(name.to_owned());
    }
    let mut text_commands = HashSet::new();
    if let Some(selected) = &wrap.text_commands {
        for entry in selected {
            add_text_command(entry, &mut text_commands)?;
        }
    } else if matches!(
        wrap.mode,
        WrapMode::Wrap | WrapMode::Stable | WrapMode::Rewrap
    ) {
        for &entry in command_rules::ARGUMENT_COMMANDS
            .iter()
            .chain(command_rules::PACKAGE_COMMANDS)
        {
            add_text_command(entry, &mut text_commands)?;
        }
    }
    Ok((prose_commands, text_commands))
}

fn optional_pattern(
    value: Option<&str>,
    name: &str,
    start: bool,
    end: bool,
) -> Result<Option<Pattern>, String> {
    value
        .map(|pattern| {
            let pattern = if start {
                format!(r"\A(?:{pattern})")
            } else if end {
                format!(r"(?:{pattern})\z")
            } else {
                pattern.to_owned()
            };
            Pattern::compile(&pattern).map_err(|error| format!("{name}: {error}"))
        })
        .transpose()
}

/// Compile prose wrapping and sentence-boundary settings.
///
/// # Errors
///
/// Returns an error when a configured pattern or boundary is invalid.
pub fn compile(wrap: &WrapConfig, sentences: &SentenceConfig) -> Result<CompiledText, String> {
    let (prose_commands, text_commands) = compile_wrap_commands(wrap)?;
    if wrap.break_chars.iter().any(|character| {
        character.is_whitespace()
            || character.is_control()
            || "\\{}[]$%~".contains(*character)
            || matches!(*character, '\u{a0}' | '\u{202f}' | '\u{2060}')
    }) {
        return Err("wrap.break-chars must contain plain-text non-whitespace characters".into());
    }
    if !matches!(
        wrap.separator.as_str(),
        "" | "\n" | "\r\n" | "%\n" | "%\r\n"
    ) {
        return Err("wrap.separator must be empty, LF, CRLF, % + LF, or % + CRLF".into());
    }
    if !sentences.indent.chars().all(|c| c == ' ' || c == '\t') {
        return Err("sentences.indent must contain only spaces or tabs".into());
    }
    let (sentence_begin, sentence_end) = compile_sentence_patterns(sentences)?;
    let block_end = optional_pattern(
        wrap.end_before_pattern.as_deref(),
        "wrap.end-before-pattern",
        false,
        false,
    )?;
    if block_end
        .as_ref()
        .map(|pattern| pattern.find(""))
        .transpose()?
        .flatten()
        .is_some()
    {
        return Err("wrap.end-before-pattern must not match empty text".into());
    }
    Ok(CompiledText {
        sentence_begin,
        sentence_end,
        default_ending: sentences.end_pattern.is_none(),
        abbreviation_context: sentences
            .abbreviations
            .iter()
            .map(|entry| entry.chars().count())
            .max()
            .unwrap_or(0)
            + 1,
        abbreviations: sentences
            .abbreviations
            .iter()
            .filter(|entry| !entry.is_empty())
            .map(|entry| entry.to_lowercase())
            .collect(),
        block_begin: optional_pattern(
            wrap.begin_pattern.as_deref(),
            "wrap.begin-pattern",
            true,
            false,
        )?,
        block_end,
        block_follow: optional_pattern(
            wrap.follow_pattern.as_deref(),
            "wrap.follow-pattern",
            false,
            true,
        )?,
        sentence_exclude: optional_pattern(
            sentences.exclude_pattern.as_deref(),
            "sentences.exclude-pattern",
            false,
            false,
        )?,
        prose_commands,
        text_commands,
        break_chars: wrap.break_chars.iter().copied().collect(),
    })
}

fn compile_sentence_patterns(
    sentences: &SentenceConfig,
) -> Result<(Option<Pattern>, Pattern), String> {
    let sentence_end = Pattern::compile(
        sentences
            .end_pattern
            .as_deref()
            .unwrap_or(r"[.!?。！？؟۔।॥။៕។]+"),
    )
    .map_err(|error| format!("sentences.end-pattern: {error}"))?;
    if sentence_end.find("")?.is_some() {
        return Err("sentences.end-pattern must not match empty text".into());
    }
    let sentence_begin = sentences
        .begin_pattern
        .as_deref()
        .map(|pattern| Pattern::compile(&format!(r"\A(?:{pattern})")))
        .transpose()
        .map_err(|error| format!("sentences.begin-pattern: {error}"))?;
    Ok((sentence_begin, sentence_end))
}

#[derive(Debug)]
struct Paragraph {
    span: Range<usize>,
    regions: Vec<Region>,
    prefix: String,
    continuation: String,
    ending: String,
    newline: &'static str,
    comment: bool,
    join_with_space: bool,
}

#[derive(Debug)]
struct Region {
    range: Range<usize>,
    space_before: bool,
    newline_before: Option<Cow<'static, str>>,
}

#[derive(Debug, Default)]
struct Canonical {
    cjk_newlines: bool,
    text: String,
    opaque: Vec<Range<usize>>,
    quantities: Vec<Range<usize>>,
    hard_breaks: Vec<HardBreak>,
}

#[derive(Debug)]
struct HardBreak {
    before: usize,
    after: usize,
    newline: Cow<'static, str>,
}

/// Apply active text transformations at the requested pipeline stage.
pub(crate) fn is_active(config: &CompiledConfig, stage: Stage) -> bool {
    (config.config.wrap.paragraph_mode != LabelMode::Inline
        || config.config.wrap.mode != crate::wrap::WrapMode::Preserve
        || config.config.comments.wrap)
        && config.config.wrap.when == stage
        || config.config.sentences.enabled && config.config.sentences.when == stage
}

#[expect(
    clippy::too_many_lines,
    reason = "The prose spacing pass shares token, protection, and wrapper state across its ordered edits."
)]
pub(crate) fn prose_spacing(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    typography: bool,
    insertions_only: bool,
) -> Result<RuleEdits, FormatError> {
    let grammar = &config.config.syntax;
    if grammar.command_pattern.is_some()
        || grammar.environment_pattern.is_some()
        || grammar.condition_pattern.is_some()
        || grammar.item_pattern.is_some()
        || grammar.argument_between.is_some()
        || !grammar.special.is_empty()
        || !config.config.protect.dynamic_catcodes
    {
        return Ok(RuleEdits::default());
    }

    let needs_environments = source.contains("\\begin") || source.contains("\\end");
    let inline_pictures = config.config.tikz_spacing() && source.contains(r"\tikz");
    let parsed = parsing.snapshot(
        source,
        needs_environments || inline_pictures,
        inline_pictures,
    )?;
    let analysis = parsed.analysis(&config.config);
    let declared_commands = analysis.declared_commands();
    let declared_environments = analysis.declared_environments();
    let mut opaque = parsed.protected.clone();
    if inline_pictures {
        opaque.extend(
            parsed
                .blocks
                .iter()
                .flatten()
                .filter(|block| {
                    block.kind == BlockKind::TikzPath
                        && matches!(block.name.as_str(), "tikz-inline" | "tikz-scope")
                        && !block.begin.is_empty()
                })
                .map(|block| block.begin.start..block.end.end),
        );
    }
    opaque.extend(crate::packages::gb4e::linguex_opaque_ranges(
        source,
        analysis.model(),
        declared_commands,
        config,
    ));
    let mut inline_math = Vec::new();
    let mut body = 0..source.len();
    if needs_environments {
        let Ok(environments) = parsed.environment_ranges(&config.config) else {
            return Ok(RuleEdits::default());
        };
        for environment in environments {
            if typography && environment.name == "math" {
                inline_math.push(environment.begin.start..environment.end.end);
            }
            if environment.name == "exe" && source[environment.body.clone()].contains(r"\gll") {
                let mut start = environment.body.start;
                let mut remaining = 0;
                for line in source[environment.body.clone()].split_inclusive('\n') {
                    if let Some(count) = crate::packages::gb4e::row_count(line) {
                        remaining = count;
                    }
                    if remaining > 0 && line.contains(r"\\") {
                        opaque.push(start..start + line.len());
                        remaining = remaining.saturating_sub(line.matches(r"\\").count());
                    } else {
                        remaining = 0;
                    }
                    start += line.len();
                }
            }
            if environment.name == "document" && !typography {
                body = environment.body.clone();
            }
            if typography && crate::packages::tables::is_box(&environment.name) {
                let header = crate::layout::environment_header_end(
                    source,
                    environment.body.clone(),
                    &environment.name,
                    &config.config,
                    &analysis,
                );
                opaque.push(environment.begin.start..header);
                opaque.push(environment.end.clone());
            } else if is_non_prose_environment(&environment.name, config)
                || crate::packages::tables::is_table(&environment.name)
                || declared_environments.contains(&environment.name)
                || grammar
                    .inferred_environment_arguments
                    .contains_key(&environment.name)
            {
                opaque.push(environment.begin.start..environment.end.end);
            }
        }
    }
    crate::ranges::merge_ranges(&mut opaque);
    if typography {
        if has_deferred_space_setter(source, &parsed.protected) {
            return Ok(RuleEdits::default());
        }
        let mut wrappers = add_inline_atoms_to_merged(
            source,
            &mut opaque,
            &config.config,
            declared_commands,
            true,
        );
        for range in inline_math {
            wrappers.record_math(range);
        }
        return Ok(RuleEdits {
            edits: typography::spacing(
                source,
                body,
                &opaque,
                &config.config.whitespace,
                &wrappers,
                insertions_only,
            ),
            reads: std::iter::once(0..source.len()).collect(),
        });
    }
    let mut candidates = prose_space_candidates(source, body.clone(), &opaque);
    let command_candidates =
        command_text_space_candidates(source, body, &parsed.protected, declared_commands);
    candidates.sort_by_key(|(_, spaces)| spaces.start);
    candidates.dedup_by(|left, right| left.1 == right.1);
    if candidates.is_empty() && command_candidates.is_empty() {
        return Ok(RuleEdits::default());
    }
    add_inline_atoms_to_merged(source, &mut opaque, &config.config, declared_commands, true);

    let mut edits = EditPlan::new();
    let mut replacements = Vec::new();
    for line in candidates.chunk_by(|left, right| left.0 == right.0) {
        let Some((line_start, last_spaces)) = line.last() else {
            continue;
        };
        let end = last_spaces.end;
        let end_prose = comment_start(source, *line_start..end, &opaque).unwrap_or(end);
        for (_, spaces) in line
            .iter()
            .take_while(|(_, spaces)| spaces.end <= end_prose)
        {
            if !intersects(spaces.clone(), &opaque) {
                replacements.push(spaces.clone());
            }
        }
    }
    for (_, spaces) in command_candidates {
        replacements.push(spaces);
    }
    replacements.sort_by_key(|range| range.start);
    replacements.dedup();
    for spaces in replacements {
        edits.replace(spaces.start + 1..spaces.end, "");
    }
    if !edits.is_empty() && has_deferred_space_setter(source, &parsed.protected) {
        return Ok(RuleEdits::default());
    }
    Ok(RuleEdits {
        edits,
        reads: std::iter::once(0..source.len()).collect(),
    })
}

fn has_deferred_space_setter(source: &str, protected: &[Range<usize>]) -> bool {
    // A setter stored in a macro, alias or hook can execute after its source
    // range ends. Only use a setter's existing protection when the scanner
    // identified it as the operation opening that range.
    source.match_indices('\\').any(|(at, _)| {
        crate::syntax::command_at(source, at).is_some_and(|(name, _)| {
            matches!(
                name,
                "catcode" | "obeyspaces" | "obeylines" | "scantokens" | "endlinechar"
            ) || crate::packages::code::catcode_value(name).is_some()
        }) && !crate::syntax::is_escaped(source, at)
            && containing(at, protected).is_none_or(|range| {
                let prefix = source[range.start..at].trim();
                let standalone_group = matches!(prefix, "{" | "\\begingroup" | "\\bgroup")
                    && source[..range.start]
                        .rsplit('\n')
                        .next()
                        .is_some_and(|line| line.trim().is_empty());
                !prefix.is_empty() && !standalone_group
            })
            && {
                let line_start = source[..at].rfind('\n').map_or(0, |index| index + 1);
                comment_start(source, line_start..at, protected).is_none()
            }
    })
}

fn prose_space_candidates(
    source: &str,
    body: Range<usize>,
    opaque: &[Range<usize>],
) -> Vec<(usize, Range<usize>)> {
    let mut candidates = Vec::new();
    let mut start = body.start;
    for line in source[body].split_inclusive('\n') {
        start += line.len();
        let content = line.trim_start_matches([' ', '\t']);
        let start_content = start - content.len();
        let content = content.trim_end_matches([' ', '\t', '\r', '\n']);
        if containing(start_content, opaque)
            .is_some_and(|range| range.end >= start_content + content.len())
        {
            continue;
        }
        let mut spaces = crate::trivia::repeated_spaces(content)
            .map(|range| start_content + range.start..start_content + range.end)
            .filter(|range| !intersects(range.clone(), opaque))
            .peekable();
        if spaces.peek().is_some() && !contains_definition(content) {
            candidates.extend(spaces.map(|range| (start_content, range)));
        }
    }
    candidates
}

fn command_text_space_candidates(
    source: &str,
    body: Range<usize>,
    protected: &[Range<usize>],
    declared_commands: &std::collections::HashSet<String>,
) -> Vec<(usize, Range<usize>)> {
    let mut candidates = Vec::new();
    let mut search = body.start;
    while let Some(relative) = source[search..body.end].find('\\') {
        let command_start = search + relative;
        if let Some(range) = containing(command_start, protected) {
            search = range.end;
            continue;
        }
        let Some((name, command_end)) = crate::syntax::command_at(source, command_start) else {
            search = command_start + 1;
            continue;
        };
        search = command_end;
        if declared_commands.contains(name) || crate::syntax::is_escaped(source, command_start) {
            continue;
        }
        let select_last = match name.trim_end_matches('*') {
            "makecell" | "thead" | "rotcell" | "rothead" | "makecellbox" | "gape" | "multirow"
            | "multirowcell" | "multirowthead" => true,
            "diagbox" | "slashbox" | "backslashbox" => false,
            _ => continue,
        };
        let Some(signature) = crate::packages::command_signature(source, name, command_end) else {
            continue;
        };
        let mut cursor = command_end;
        let mut arguments = Vec::new();
        let mut valid = true;
        for slot in signature.bytes() {
            cursor = crate::trivia::skip(source, cursor);
            match slot {
                b'o' => {
                    if source.as_bytes().get(cursor) == Some(&b'[') {
                        let Some(end) = crate::syntax::balanced_end(source, cursor, b'[', b']')
                        else {
                            valid = false;
                            break;
                        };
                        cursor = end;
                    }
                }
                b'm' => {
                    let Some(end) =
                        crate::syntax::arguments::simple_mandatory_end(source, cursor, &[])
                    else {
                        valid = false;
                        break;
                    };
                    arguments.push(if source.as_bytes().get(cursor) == Some(&b'{') {
                        cursor + 1..end - 1
                    } else {
                        cursor..end
                    });
                    cursor = end;
                }
                _ => {
                    valid = false;
                    break;
                }
            }
        }
        if !valid || arguments.is_empty() {
            continue;
        }
        let selected_indices: Vec<usize> = if select_last {
            vec![arguments.len() - 1]
        } else {
            (0..arguments.len()).collect()
        };
        for index in selected_indices {
            let Some(argument) = arguments.get(index) else {
                continue;
            };
            let text = &source[argument.clone()];
            if contains_definition(text)
                || text.contains('$')
                || text.contains(r"\(")
                || text.contains(r"\[")
            {
                continue;
            }
            let line_start = source[..argument.start]
                .rfind('\n')
                .map_or(0, |newline| newline + 1);
            candidates.extend(
                crate::trivia::repeated_spaces(text)
                    .map(|range| argument.start + range.start..argument.start + range.end)
                    .filter(|range| !intersects(range.clone(), protected))
                    .filter(|range| {
                        comment_start(source, line_start..range.end, protected).is_none()
                    })
                    .map(|range| (line_start, range)),
            );
        }
    }
    candidates
}

/// Format prose and configured text arguments in `source`.
///
/// # Errors
///
/// Returns an error when parsing or text-layout planning fails.
pub fn format_text(
    source: &str,
    config: &CompiledConfig,
    stage: Stage,
) -> Result<String, FormatError> {
    format_text_with_context(source, config, stage, &mut ParseContext::new(config))
        .map(Cow::into_owned)
}

pub(crate) fn format_text_with_context<'s>(
    source: &'s str,
    config: &CompiledConfig,
    stage: Stage,
    parsing: &mut ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    format_text_with_arguments(
        source,
        config,
        stage,
        parsing,
        true,
        &mut ProseScratch::default(),
    )
}

fn format_text_with_arguments<'s>(
    source: &'s str,
    config: &CompiledConfig,
    stage: Stage,
    parsing: &mut ParseContext<'_>,
    arguments: bool,
    scratch: &mut ProseScratch,
) -> Result<Cow<'s, str>, FormatError> {
    let wrap_here = config.config.wrap.mode != crate::wrap::WrapMode::Preserve
        && config.config.wrap.when == stage;
    let comments_here = config.config.comments.wrap && config.config.wrap.when == stage;
    let headings_here =
        config.config.wrap.paragraph_mode != LabelMode::Inline && config.config.wrap.when == stage;
    let sentences_here = config.config.sentences.enabled && config.config.sentences.when == stage;
    if !wrap_here && !comments_here && !sentences_here && !headings_here {
        return Ok(Cow::Borrowed(source));
    }
    let mut output = if headings_here {
        format_heading_arguments(source, config, parsing, scratch)?
            .map_or(Cow::Borrowed(source), Cow::Owned)
    } else {
        Cow::Borrowed(source)
    };
    if !wrap_here && !comments_here && !sentences_here {
        return Ok(output);
    }
    let source = output.as_ref();
    // The final text stage retains the layout requested by the earlier stage.
    let wrap_active = wrap_here
        || (stage == Stage::After
            && sentences_here
            && config.config.wrap.when == Stage::Before
            && config.config.wrap.mode != crate::wrap::WrapMode::Preserve);
    let sentences_active = sentences_here
        || (stage == Stage::After
            && wrap_here
            && config.config.sentences.when == Stage::Before
            && config.config.sentences.enabled);
    let preserve_lines = wrap_active
        && matches!(
            config.config.wrap.mode,
            crate::wrap::WrapMode::Wrap | crate::wrap::WrapMode::Stable
        )
        || sentences_active
            && config.config.sentences.preserve_line_breaks
            && !(wrap_active && config.config.wrap.mode == crate::wrap::WrapMode::Rewrap);
    let opaque = paragraph_opaque(source, config, parsing)?;
    let blocked = opaque
        .iter()
        .filter(|range| source[(*range).clone()].contains('\n'))
        .cloned()
        .collect();
    if let Cow::Owned(formatted) = (ParagraphPass {
        cjk_text: cjk_newline::ordinary_text(source),
        source,
        config,
        opaque,
        blocked,
        wrap_active,
        comments_active: comments_here,
        sentences_active,
        preserve_lines,
        edits: EditPlan::new(),
        paragraph: None,
        scratch,
        blocked_item: None,
    })
    .run()?
    {
        output = Cow::Owned(formatted);
    }
    if arguments
        && wrap_active
        && matches!(
            config.config.wrap.mode,
            crate::wrap::WrapMode::Wrap
                | crate::wrap::WrapMode::Stable
                | crate::wrap::WrapMode::Rewrap
        )
        && (!config.text.text_commands.is_empty() || output.contains(r"\newtheorem"))
    {
        let (formatted, unblocked) = format_text_arguments(&output, config, parsing, scratch)?;
        if let Cow::Owned(formatted) = formatted {
            output = Cow::Owned(formatted);
        }
        if unblocked && config.config.wrap.mode == crate::wrap::WrapMode::Rewrap {
            // A formerly multiline inline atom no longer blocks its paragraph.
            // Reflow that newly available prose with the final argument text;
            // argument layout is already complete for this stage.
            if let Cow::Owned(formatted) =
                format_text_with_arguments(&output, config, stage, parsing, false, scratch)?
            {
                output = Cow::Owned(formatted);
            }
        }
    }
    Ok(output)
}

fn paragraph_opaque(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
) -> Result<Vec<Range<usize>>, FormatError> {
    let needs_environments = config.config.syntax.environment_pattern.is_some()
        || source.contains("\\begin")
        || source.contains("\\end");
    let inline_paths = (config.config.tikz_spacing()
        || config.config.tikz.enabled
            && (config.config.tikz.paths != crate::argument_layout::ArgumentsMode::Preserve
                || config.config.tikz.pgfplots.coordinates
                    != crate::argument_layout::ArgumentsMode::Preserve))
        && source.contains("\\tikz");
    let parsed = parsing.snapshot(source, needs_environments || inline_paths, inline_paths)?;
    let mut opaque = parsed.protected.clone();
    let environments = if needs_environments {
        parsed.environment_ranges(&config.config)?
    } else {
        &[]
    };
    let analysis = parsed.analysis(&config.config);
    let declared_commands = analysis.declared_commands();
    opaque.extend(crate::packages::gb4e::linguex_opaque_ranges(
        source,
        analysis.model(),
        declared_commands,
        config,
    ));
    if inline_paths && let Some(blocks) = &parsed.blocks {
        opaque.extend(
            blocks
                .iter()
                .filter(|block| {
                    block.kind == BlockKind::TikzPath
                        && !block.begin.is_empty()
                        && matches!(block.name.as_str(), "tikz-inline" | "tikz-scope")
                })
                .map(|block| block.begin.start..block.end.end),
        );
    }
    crate::ranges::merge_ranges(&mut opaque);
    add_inline_atoms_to_merged(
        source,
        &mut opaque,
        &config.config,
        declared_commands,
        false,
    );
    for environment in environments {
        if is_non_prose_environment(&environment.name, config) {
            opaque.push(environment.begin.start..environment.end.end);
        }
    }
    crate::ranges::merge_ranges(&mut opaque);
    Ok(opaque)
}

#[derive(Default)]
struct ProseScratch {
    canonical: Canonical,
    balanced: balanced::Scratch,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "Paragraph passes track independent prose, comment, sentence, and line-preservation settings."
)]
struct ParagraphPass<'a, 'scratch> {
    cjk_text: Range<usize>,
    source: &'a str,
    config: &'a CompiledConfig,
    opaque: Vec<Range<usize>>,
    blocked: Vec<Range<usize>>,
    paragraph: Option<Paragraph>,
    scratch: &'scratch mut ProseScratch,
    edits: EditPlan<'static>,
    blocked_item: Option<(usize, String)>,
    wrap_active: bool,
    comments_active: bool,
    sentences_active: bool,
    preserve_lines: bool,
}

struct ProseLine<'a> {
    start: usize,
    body_start: usize,
    content_end: usize,
    end: usize,
    body: &'a str,
    content: &'a str,
    ending: &'a str,
}

impl<'a> ProseLine<'a> {
    fn new(line: &'a str, start: usize) -> Self {
        let content = line.trim_end_matches(['\r', '\n']);
        let body = content.trim_start_matches([' ', '\t']);
        Self {
            start,
            body_start: start + (content.len() - body.len()),
            content_end: start + content.len(),
            end: start + line.len(),
            body,
            content,
            ending: &line[content.len()..],
        }
    }
}

impl<'a> ParagraphPass<'a, '_> {
    fn run(mut self) -> Result<Cow<'a, str>, FormatError> {
        let source = self.source;
        let config = self.config;
        let mut offset = 0;
        let diagrams = if self.comments_active && source.contains("--") {
            comment_diagrams(source)
        } else {
            Vec::new()
        };
        let mut previous_content = "";
        for line in source.split_inclusive('\n') {
            let line = ProseLine::new(line, offset);
            offset = line.end;
            let exterior_continuation = self
                .blocked_item
                .take_if(|(end, _)| *end <= line.start)
                .map(|(_, prefix)| prefix);
            let follows = config
                .text
                .block_follow
                .as_ref()
                .map(|pattern| {
                    pattern
                        .find(previous_content)
                        .map(|matched| matched.is_some())
                })
                .transpose()
                .map_err(FormatError::Syntax)?
                .unwrap_or(true);
            previous_content = line.content;
            if config.text.block_follow.is_some() && follows {
                self.flush()?;
            }
            let blocked_line = intersects(line.start..line.end, &self.blocked)
                || containing(line.start, &self.opaque)
                    .is_some_and(|range| range.end >= line.content_end)
                || line.body.is_empty();
            if containing(line.start, &diagrams).is_some() {
                self.flush()?;
            } else if blocked_line {
                self.blocked_line(&line)?;
            } else if let Some(prefix_len) = comment_prefix(line.body) {
                self.comment_line(&line, prefix_len)?;
            } else {
                self.prose_line(&line, follows, exterior_continuation.as_deref())?;
            }
        }
        self.flush()?;
        self.edits.apply_borrowing(source)
    }

    fn blocked_line(&mut self, line: &ProseLine<'_>) -> Result<(), FormatError> {
        let ProseLine {
            start,
            body_start,
            content_end,
            end: offset,
            body,
            ..
        } = *line;
        let source = self.source;
        let config = self.config;
        let blocked = &self.blocked;
        if self.wrap_active
            && let Some(length) = item_body(body, &config.config.syntax.items)
            && !contains_definition(body)
            && let Some(atom) = blocked
                .get(blocked.partition_point(|range| range.end <= body_start))
                .filter(|range| body_start < range.start && range.start < content_end)
        {
            // The inline atom can span several lines, while the following
            // prose still belongs to the item's hanging paragraph.
            self.blocked_item = Some((
                atom.end,
                item_continuation(
                    &source[start..body_start],
                    &body[..length],
                    config.config.indent.width,
                ),
            ));
        }
        let continuation =
            if let Some(current) = self.paragraph.as_ref().filter(|paragraph| {
                !paragraph.comment && paragraph.prefix != paragraph.continuation
            }) {
                let first = blocked.partition_point(|range| range.start <= body_start);
                let atom = blocked[first..]
                    .iter()
                    .take_while(|range| range.start < content_end)
                    .find(|range| {
                        range.start > body_start
                            && range.start < content_end
                            && range.end >= offset
                            && !has_comment(source, body_start..range.start, &self.opaque)
                    });
                if atom.is_some()
                    && !contains_definition(body)
                    && allows_prose_start(body, &config.text).map_err(FormatError::Syntax)?
                {
                    blocked_continuation(
                        current,
                        source,
                        body_start..content_end,
                        &self.opaque,
                        config,
                        self.sentences_active,
                        &mut self.scratch.canonical,
                    )?
                } else {
                    None
                }
            } else {
                None
            };
        self.flush()?;
        if let Some(prefix) = continuation {
            // Only the indentation before the multiline atom is adjusted;
            // its contents and the blocked-line protection stay intact.
            if prefix != source[start..body_start] {
                self.edits.replace(start..body_start, prefix);
            }
        }
        Ok(())
    }

    fn comment_line(&mut self, line: &ProseLine<'_>, prefix_len: usize) -> Result<(), FormatError> {
        let ProseLine {
            start,
            body_start,
            content_end,
            end: offset,
            content,
            body,
            ending,
        } = *line;
        let indent_len = body_start - start;
        let config = self.config;
        let comment_text = &body[prefix_len..];
        if !self.comments_active
            || comment_text.trim().is_empty()
            || comment_text.starts_with("arara:")
        {
            return self.flush();
        }
        let base_prefix = format!(
            "{}{} ",
            &content[..indent_len],
            body[..prefix_len].trim_end()
        );
        let raw_prefix = &content[..indent_len + prefix_len];
        let list_marker = comment_list_marker(&body[prefix_len..]);
        if self.paragraph.as_ref().is_some_and(|p| {
            !p.comment
                || list_marker.is_some()
                || (p.continuation != base_prefix && p.continuation != raw_prefix)
        }) {
            self.flush()?;
        }
        let paragraph = self.paragraph.get_or_insert_with(|| {
            let (prefix, continuation) = list_marker.map_or_else(
                || (base_prefix.clone(), base_prefix),
                |marker| {
                    (
                        format!("{raw_prefix}{marker}"),
                        comment_item_continuation(raw_prefix, marker, config.config.indent.width),
                    )
                },
            );
            Paragraph {
                span: start..offset,
                regions: Vec::new(),
                continuation,
                prefix,
                ending: String::new(),
                newline: if ending == "\r\n" { "\r\n" } else { "\n" },
                comment: true,
                join_with_space: true,
            }
        });
        paragraph.regions.push(Region {
            range: body_start + prefix_len + list_marker.map_or(0, str::len)..content_end,
            space_before: true,
            newline_before: paragraph_boundary(&paragraph.ending),
        });
        paragraph.span.end = offset;
        paragraph.ending = ending.into();
        Ok(())
    }

    fn trailing_comment(
        &mut self,
        line: &ProseLine<'_>,
        comment_start: usize,
    ) -> Result<bool, FormatError> {
        let ProseLine {
            start,
            body_start,
            content_end,
            end: offset,
            content,
            ending,
            ..
        } = *line;
        let indent_len = body_start - start;
        let source = self.source;
        let config = self.config;
        let prefix_len =
            comment_prefix(&source[comment_start..content_end]).expect("comment marker");
        let text_start = comment_start + prefix_len;
        let marker = source[comment_start..text_start].trim_end_matches([' ', '\t']);
        let next_content = source[offset..]
            .split('\n')
            .next()
            .unwrap_or("")
            .trim_end_matches('\r');
        let next_body = next_content.trim_start_matches([' ', '\t']);
        let continues = comment_prefix(next_body).is_some_and(|prefix_len| {
            !next_body[prefix_len..].trim().is_empty()
                && !next_body[prefix_len..].starts_with("arara:")
                && next_content[..next_content.len() - next_body.len()] == content[..indent_len]
                && next_body[..prefix_len].trim_end_matches([' ', '\t']) == marker
        });
        if !source[text_start..content_end].trim().is_empty()
            && (matches!(
                config.config.wrap.mode,
                crate::wrap::WrapMode::Unwrap | crate::wrap::WrapMode::Rewrap
            ) || continues
                || display_width(content, 0, config.config.indent.width)
                    > config.config.layout.columns)
        {
            self.flush()?;
            let list_marker = comment_list_marker(&source[text_start..content_end]);
            let body_start = text_start + list_marker.map_or(0, str::len);
            let continuation = list_marker.map_or_else(
                || format!("{}{} ", &content[..indent_len], marker),
                |item| {
                    let base = format!(
                        "{}{}",
                        &content[..indent_len],
                        &source[comment_start..text_start]
                    );
                    comment_item_continuation(&base, item, config.config.indent.width)
                },
            );
            self.paragraph = Some(Paragraph {
                span: start..offset,
                regions: vec![Region {
                    range: body_start..content_end,
                    space_before: true,
                    newline_before: None,
                }],
                prefix: source[start..body_start].to_owned(),
                continuation,
                ending: ending.into(),
                newline: if ending == "\r\n" { "\r\n" } else { "\n" },
                comment: true,
                join_with_space: true,
            });
            return Ok(true);
        }
        Ok(false)
    }

    fn generated_break(&self, line: &ProseLine<'_>, marker: usize) -> Option<(usize, bool)> {
        let ProseLine {
            body_start,
            content_end,
            ending,
            ..
        } = *line;
        let source = self.source;
        let config = self.config;
        // Empty trailing comments suppress TeX's newline space. Unwrap can
        // remove that physical boundary while retaining any space before '%'.
        let prefix = &source[body_start..marker];
        let custom_break = prefix
            .chars()
            .next_back()
            .is_some_and(|character| config.text.break_chars.contains(&character));
        if ending.is_empty()
            || !(self.wrap_active
                || self.sentences_active && config.config.sentences.preserve_line_breaks)
            || !source[marker + 1..content_end]
                .trim_matches([' ', '\t'])
                .is_empty()
            || ends_control_word(prefix)
            || !(self.preserve_lines
                || matches!(
                    config.config.wrap.mode,
                    crate::wrap::WrapMode::Unwrap | crate::wrap::WrapMode::Rewrap
                )
                || config.config.wrap.separator.starts_with('%')
                || config.config.wrap.huge == crate::wrap::LongWordsMode::Break
                || custom_break)
            || (!self.preserve_lines
                && !matches!(
                    config.config.wrap.mode,
                    crate::wrap::WrapMode::Unwrap | crate::wrap::WrapMode::Rewrap
                )
                && !prefix.ends_with([' ', '\t'])
                && config.config.wrap.huge != crate::wrap::LongWordsMode::Break
                && !custom_break)
        {
            None
        } else {
            Some((marker, prefix.ends_with([' ', '\t'])))
        }
    }

    fn prose_end_before(
        &self,
        text_start: usize,
        prose_end: usize,
    ) -> Result<Option<usize>, FormatError> {
        let source = self.source;
        let end_before = self
            .config
            .text
            .block_end
            .as_ref()
            .map(|pattern| pattern.matches(&source[text_start..prose_end]))
            .transpose()
            .map_err(FormatError::Syntax)?
            .and_then(|matches| {
                matches.into_iter().find(|range| {
                    !intersects(
                        text_start + range.start..text_start + range.end,
                        &self.opaque,
                    )
                })
            })
            .map(|range| text_start + range.start);
        Ok(end_before)
    }

    fn prose_line(
        &mut self,
        line: &ProseLine<'_>,
        follows: bool,
        exterior_continuation: Option<&str>,
    ) -> Result<(), FormatError> {
        let ProseLine {
            body_start,
            content_end,
            body,
            ..
        } = *line;
        let source = self.source;
        let config = self.config;
        let comment = comment_start(source, body_start..content_end, &self.opaque);
        if self.comments_active
            && let Some(marker) = comment
            && self.trailing_comment(line, marker)?
        {
            return Ok(());
        }
        let item = item_body(body, &config.config.syntax.items);
        let generated_break = comment.and_then(|marker| self.generated_break(line, marker));
        let prose_end = generated_break.map_or(content_end, |(marker, _)| marker);
        let unsafe_line = (comment.is_some() && generated_break.is_none())
            || (body.starts_with('\\')
                && item.is_none()
                && !allows_prose_start(body, &config.text).map_err(FormatError::Syntax)?
                && containing(body_start, &self.opaque).is_none())
            || contains_definition(body);
        if unsafe_line {
            return self.flush();
        }
        if item.is_some() || self.paragraph.as_ref().is_some_and(|p| p.comment) {
            self.flush()?;
        }
        let text_start = body_start + item.unwrap_or(0);
        let begins = config
            .text
            .block_begin
            .as_ref()
            .map(|pattern| {
                pattern
                    .find(&source[text_start..prose_end])
                    .map(|matched| matched.is_some())
            })
            .transpose()
            .map_err(FormatError::Syntax)?
            .unwrap_or(true);
        if self.paragraph.is_none() && (!begins || !follows) {
            return Ok(());
        }
        let end_before = self.prose_end_before(text_start, prose_end)?;
        if end_before == Some(text_start) {
            return self.flush();
        }
        let current = self.paragraph.get_or_insert_with(|| {
            line.new_paragraph(
                source,
                item,
                exterior_continuation,
                config.config.indent.width,
            )
        });
        let tight_newline = self.cjk_text.contains(&text_start)
            && !current.ending.contains('%')
            && current.regions.last().is_some_and(|prev| {
                self.cjk_text.contains(&prev.range.start)
                    && cjk_newline::tight(
                        &source[prev.range.clone()],
                        &source[text_start..prose_end],
                    )
            });
        current.regions.push(Region {
            range: text_start..end_before.unwrap_or(prose_end),
            space_before: current.join_with_space && !tight_newline,
            newline_before: paragraph_boundary(&current.ending),
        });
        current.span.end = line.end;
        current.join_with_space = generated_break.is_none_or(|(_, space)| space);
        current.ending = match generated_break {
            Some((marker, space)) => format!(
                "{}{}",
                if space { " " } else { "" },
                &source[marker..line.end]
            ),
            None => line.ending.into(),
        };
        if let Some(boundary) = end_before {
            // Keep the whitespace at the exclusion boundary and all following
            // source bytes. No synthetic newline is inserted before the suffix.
            let whitespace = &source[text_start..boundary];
            let retained_start =
                boundary - (whitespace.len() - whitespace.trim_end_matches([' ', '\t']).len());
            current.span.end = retained_start;
            current.ending.clear();
            self.flush()?;
        }
        Ok(())
    }
}

impl ProseLine<'_> {
    fn new_paragraph(
        &self,
        source: &str,
        item: Option<usize>,
        exterior: Option<&str>,
        tab_width: usize,
    ) -> Paragraph {
        let exterior = exterior.filter(|_| item.is_none());
        let indent = &source[self.start..self.body_start];
        Paragraph {
            span: self.start..self.end,
            regions: Vec::new(),
            prefix: exterior
                .unwrap_or_else(|| &source[self.start..self.body_start + item.unwrap_or(0)])
                .to_owned(),
            continuation: item.map_or_else(
                || exterior.unwrap_or(indent).to_owned(),
                |length| item_continuation(indent, &self.body[..length], tab_width),
            ),
            ending: String::new(),
            newline: if self.ending == "\r\n" { "\r\n" } else { "\n" },
            comment: false,
            join_with_space: true,
        }
    }
}

fn blocked_continuation(
    paragraph: &Paragraph,
    source: &str,
    range: Range<usize>,
    opaque: &[Range<usize>],
    config: &CompiledConfig,
    sentences_active: bool,
    canonical: &mut Canonical,
) -> Result<Option<String>, FormatError> {
    if item_body(&source[range.clone()], &config.config.syntax.items).is_some() {
        return Ok(None);
    }
    let ends_before = config
        .text
        .block_end
        .as_ref()
        .map(|pattern| pattern.matches(&source[range.clone()]))
        .transpose()
        .map_err(FormatError::Syntax)?
        .is_some_and(|matches| {
            matches.into_iter().any(|boundary| {
                !intersects(
                    range.start + boundary.start..range.start + boundary.end,
                    opaque,
                )
            })
        });
    if ends_before {
        return Ok(None);
    }
    let mut prefix = paragraph.continuation.clone();
    if !sentences_active || config.config.sentences.indent.is_empty() {
        return Ok(Some(prefix));
    }
    let mut regions = Vec::with_capacity(paragraph.regions.len() + 1);
    regions.extend(paragraph.regions.iter().map(|region| Region {
        range: region.range.clone(),
        space_before: region.space_before,
        newline_before: region.newline_before.clone(),
    }));
    regions.push(Region {
        range,
        space_before: paragraph.join_with_space,
        newline_before: paragraph_boundary(&paragraph.ending),
    });
    canonicalize_into(
        canonical,
        source,
        &regions,
        opaque,
        config.config.whitespace.collapse_spaces,
    );
    let excluded = config
        .text
        .sentence_exclude
        .as_ref()
        .map(|pattern| pattern.find(&canonical.text).map(|value| value.is_some()))
        .transpose()
        .map_err(FormatError::Syntax)?
        .unwrap_or(false);
    if !excluded
        && sentence_ranges(canonical, &config.text)
            .map_err(FormatError::Syntax)?
            .len()
            > 1
    {
        prefix.push_str(&config.config.sentences.indent);
    }
    canonical.release_large_buffers();
    Ok(Some(prefix))
}

fn line_ending(text: &str) -> Option<&'static str> {
    if text.ends_with("\r\n") {
        Some("\r\n")
    } else if text.ends_with('\n') {
        Some("\n")
    } else {
        None
    }
}

fn paragraph_boundary(text: &str) -> Option<Cow<'static, str>> {
    line_ending(text).map(|newline| {
        if text.contains('%') {
            Cow::Owned(text.to_owned())
        } else {
            Cow::Borrowed(newline)
        }
    })
}

fn standard_arguments(
    source: &str,
    cursor: usize,
    name: &str,
    protected: &[Range<usize>],
) -> Option<Vec<Range<usize>>> {
    if command_rules::package_command(name) {
        return None;
    }
    text_arguments(
        source,
        cursor,
        command_rules::argument_signature(name)?,
        protected,
        false,
    )
}

fn typography_arguments(
    source: &str,
    cursor: usize,
    name: &str,
    protected: &[Range<usize>],
) -> Option<Vec<Range<usize>>> {
    let segments: &[&str] = match name.trim_end_matches('*') {
        "caption" | "title" | "subtitle" | "institute" | "date" | "section" | "subsection"
        | "subsubsection" | "chapter" | "part" | "paragraph" | "subparagraph" | "frametitle" => {
            &["om"]
        }
        "texttt" | "textmd" | "framesubtitle" | "ensuremath" => &["m"],
        "addcontentsline" => &["mmm"],
        _ => return standard_arguments(source, cursor, name, protected),
    };
    text_arguments(source, cursor, segments, protected, true)
}

fn text_arguments(
    source: &str,
    mut cursor: usize,
    mut segments: &[&str],
    protected: &[Range<usize>],
    printed_options: bool,
) -> Option<Vec<Range<usize>>> {
    if matches!(segments, ["om", "om"]) {
        let star = crate::trivia::skip(source, cursor);
        if source.as_bytes().get(star) == Some(&b'*') {
            cursor = star + 1;
            segments = &["m", "m"];
        }
    }
    let mut bodies = Vec::with_capacity(segments.len());
    for segment in segments {
        let mut start = cursor;
        for slot in segment.bytes() {
            start = crate::trivia::skip(source, cursor);
            let (open, close) = if slot == b'o' {
                (b'[', b']')
            } else {
                (b'{', b'}')
            };
            if slot == b'o' && source.as_bytes().get(start) != Some(&open) {
                continue;
            }
            if source.as_bytes().get(start) != Some(&open) || containing(start, protected).is_some()
            {
                return None;
            }
            cursor = balanced_end(source, start, open, close, protected)?;
            if slot == b'o' && printed_options {
                bodies.push(start + 1..cursor - 1);
            }
        }
        bodies.push(start + 1..cursor - 1);
    }
    Some(bodies)
}

fn safe_text_body(
    source: &str,
    range: Range<usize>,
    declared: &HashSet<String>,
    config: &CompiledConfig,
) -> bool {
    let mut cursor = range.start;
    while cursor < range.end {
        match source.as_bytes()[cursor] {
            b'%' => return false,
            b'\\' => {
                if source[cursor..].starts_with("\\(") {
                    let end = math_end(source, cursor + 2, "\\)", &[]);
                    if end > range.end {
                        return false;
                    }
                    cursor = end;
                    continue;
                }
                let Some((name, end)) = crate::syntax::command_at(source, cursor) else {
                    return false;
                };
                let base = name.trim_end_matches('*');
                if declared.contains(base)
                    || config.config.syntax.commands.contains_key(base)
                    || command_rules::custom_body_command(name)
                {
                    return false;
                }
                if !matches!(
                    name,
                    "LaTeX"
                        | "LaTeXe"
                        | "TeX"
                        | "XeLaTeX"
                        | "XeTeX"
                        | "LuaLaTeX"
                        | "ldots"
                        | "dots"
                        | "textellipsis"
                        | "textbackslash"
                        | "ref"
                        | "eqref"
                        | "pageref"
                        | "autoref"
                        | "cref"
                        | "Cref"
                        | "label"
                        | "cite"
                        | "citep"
                        | "citet"
                        | "parencite"
                        | "textcite"
                        | "url"
                        | "path"
                        | "href"
                        | "hyperlink"
                        | "hypertarget"
                        | "$"
                        | "%"
                        | "{"
                        | "}"
                        | "_"
                        | "&"
                        | "#"
                        | " "
                        | "and"
                ) && command_rules::argument_signature(name).is_none()
                {
                    return false;
                }
                cursor = end;
            }
            b'$' => {
                // Display mathematics has its own layout. Only a complete
                // inline span may be retained as an atom inside prose.
                if source[cursor..].starts_with("$$") {
                    return false;
                }
                let end = math_end(source, cursor + 1, "$", &[]);
                if end > range.end {
                    return false;
                }
                cursor = end;
            }
            _ => {
                cursor += source[cursor..]
                    .chars()
                    .next()
                    .expect("character")
                    .len_utf8();
            }
        }
    }
    true
}

fn can_wrap_text_arguments(source: &str, config: &CompiledConfig) -> bool {
    // Custom grammar can assign these tokens another role or alter the group
    // ownership used for indentation. Preserve text arguments in that case.
    let grammar = &config.config.syntax;
    if grammar.command_pattern.is_some()
        || grammar.environment_pattern.is_some()
        || grammar.condition_pattern.is_some()
        || grammar.item_pattern.is_some()
        || grammar.argument_between.is_some()
        || !grammar.special.is_empty()
        || !config.config.protect.dynamic_catcodes
    {
        return false;
    }
    (source.contains(r"\task")
        || source.contains(r"\bibitem")
        || source.contains(r"\lstinputlisting"))
        || memchr::memchr_iter(b'\\', source.as_bytes()).any(|offset| {
            crate::syntax::command_at(source, offset).is_some_and(|(name, _)| {
                name.trim_end_matches('*') == "newtheorem"
                    || config.text.text_commands.contains(name)
            })
        })
}

fn format_text_arguments<'s>(
    source: &'s str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    scratch: &mut ProseScratch,
) -> Result<(Cow<'s, str>, bool), FormatError> {
    if !can_wrap_text_arguments(source, config) {
        return Ok((Cow::Borrowed(source), false));
    }
    let Ok(parsed) = parsing.snapshot(source, true, true) else {
        return Ok((Cow::Borrowed(source), false));
    };
    let blocks = parsed.blocks.as_deref().expect("text argument structure");
    let declared = parsed.analysis(&config.config).declared_commands().clone();
    let mut arguments = package_text::arguments(source, config, parsed, &declared);
    arguments.extend(list_item_text::arguments(source, config, parsed));
    let mut protected = parsed.protected.clone();
    for block in blocks {
        if block.kind == BlockKind::Environment && is_non_prose_environment(&block.name, config) {
            protected.push(block.begin.start..block.end.end);
        }
    }
    crate::ranges::merge_ranges(&mut protected);
    if source.contains(r"\newtheorem") {
        theorem_titles::collect(source, config, parsed, &protected, &mut arguments);
    }
    collect_standard_text_arguments(source, config, &protected, &declared, &mut arguments);
    arguments.sort_unstable_by_key(|(_, body)| body.start);
    let mut layout = ArgumentEdits::default();
    let context = ArgumentSource {
        source,
        config,
        declared: &declared,
    };
    let mut consumed = 0;
    for (name, body) in arguments {
        if body.start < consumed {
            continue;
        }
        consumed = body.end;
        layout.wrap_body(&context, body, name, blocks, scratch);
    }
    let formatted = layout.edits.apply_borrowing(source)?;
    let output = match formatted {
        Cow::Borrowed(text) => listing_caption::edits(text, config, parsing)?
            .edits
            .resolve_first_wins()
            .apply_borrowing(text)?,
        Cow::Owned(text) => Cow::Owned(
            listing_caption::edits(&text, config, parsing)?
                .edits
                .resolve_first_wins()
                .apply_borrowing(&text)?
                .into_owned(),
        ),
    };
    Ok((output, layout.unblocked))
}

fn collect_standard_text_arguments<'s>(
    source: &'s str,
    config: &CompiledConfig,
    protected: &[Range<usize>],
    declared: &HashSet<String>,
    arguments: &mut Vec<(&'s str, Range<usize>)>,
) {
    let mut cursor = 0;
    while cursor < source.len() {
        if let Some(range) = containing(cursor, protected) {
            cursor = range.end;
            continue;
        }
        match source.as_bytes()[cursor] {
            b'%' => {
                cursor = source[cursor..]
                    .find('\n')
                    .map_or(source.len(), |offset| cursor + offset + 1);
            }
            b'{' | b'[' => {
                let open = source.as_bytes()[cursor];
                cursor = balanced_end(
                    source,
                    cursor,
                    open,
                    if open == b'{' { b'}' } else { b']' },
                    protected,
                )
                .unwrap_or(source.len());
            }
            b'\\' => {
                if source[cursor..].starts_with("\\(") || source[cursor..].starts_with("\\[") {
                    let delimiter = if source[cursor..].starts_with("\\(") {
                        "\\)"
                    } else {
                        "\\]"
                    };
                    cursor = math_end(source, cursor + 2, delimiter, protected);
                    continue;
                }
                let Some((name, end)) = crate::syntax::command_at(source, cursor) else {
                    cursor += 1;
                    continue;
                };
                cursor = end;
                if command_rules::package_command(name) {
                    continue;
                }
                if !is_wrappable_command(name, config, declared) {
                    continue;
                }
                let Some(bodies) = standard_arguments(source, cursor, name, protected) else {
                    continue;
                };
                let numbered_note = name == "footnotetext"
                    && source.as_bytes().get(crate::trivia::skip(source, end)) == Some(&b'[');
                for body in bodies {
                    cursor = body.end + 1;
                    if numbered_note
                        && (!package_text::is_configured_text_command(name, config)
                            || source[end..cursor].contains('\n')
                            || !plain_prose_body(&source[body.clone()]))
                    {
                        continue;
                    }
                    if intersects(body.clone(), protected)
                        || !safe_text_body(source, body.clone(), declared, config)
                    {
                        continue;
                    }
                    arguments.push((name, body));
                }
            }
            b'$' => {
                let delimiter = if source[cursor..].starts_with("$$") {
                    "$$"
                } else {
                    "$"
                };
                cursor = math_end(source, cursor + delimiter.len(), delimiter, protected);
            }
            _ => {
                cursor += source[cursor..]
                    .chars()
                    .next()
                    .expect("character")
                    .len_utf8();
            }
        }
    }
}

fn is_wrappable_command(name: &str, config: &CompiledConfig, declared: &HashSet<String>) -> bool {
    let grammar = &config.config.syntax;
    let base = name.trim_end_matches('*');
    config.text.text_commands.contains(name)
        && !declared.contains(base)
        && !grammar.commands.contains_key(base)
        && !grammar.headings.contains_key(base)
        && !grammar.items.iter().any(|name| name == base)
        && !grammar.conditions.iter().any(|name| name == base)
}

#[derive(Default)]
struct ArgumentEdits {
    previous_line: String,
    copied: usize,
    edits: EditPlan<'static>,
    unblocked: bool,
}

/// Source text, configuration, and command declarations shared by argument-body wrapping.
struct ArgumentSource<'a> {
    source: &'a str,
    config: &'a CompiledConfig,
    declared: &'a HashSet<String>,
}

impl ArgumentEdits {
    fn wrap_body(
        &mut self,
        context: &ArgumentSource<'_>,
        body: Range<usize>,
        name: &str,
        blocks: &[SharedBlock],
        scratch: &mut ProseScratch,
    ) {
        let ArgumentSource { source, config, .. } = *context;
        let original = &source[body.clone()];
        let pending = &source[self.copied..body.start];
        let header = pending.rfind('\n').map_or_else(
            || Cow::Owned(format!("{}{pending}", self.previous_line)),
            |newline| Cow::Borrowed(&pending[newline + 1..]),
        );
        let mut continuation = argument_continuation(source, body.start, blocks, config);
        if name == "task" {
            let line_start = source[..body.start]
                .rfind('\n')
                .map_or(0, |index| index + 1);
            continuation = " ".repeat(display_width(
                &source[line_start..body.start],
                0,
                config.config.indent.width,
            ));
        } else if name == "bibitem" {
            continuation.push_str(&config.config.indent.unit("item", "item"));
        } else if command_rules::overlay_command(name) {
            let line_start = source[..body.start]
                .rfind('\n')
                .map_or(0, |index| index + 1);
            let line = &source[line_start..body.start];
            continuation = format!(
                "{}{}",
                &line[..line.len() - line.trim_start_matches([' ', '\t']).len()],
                config.config.indent.unit("mandatory-argument", "argument")
            );
        }
        let replacement =
            wrap_text_argument(context, body.clone(), &header, &continuation, name, scratch);
        if replacement != original {
            self.unblocked |= original.contains('\n') && !replacement.contains('\n');
            self.previous_line = if let Some((_, line)) = replacement.rsplit_once('\n') {
                line.to_owned()
            } else {
                let mut line = header.into_owned();
                line.push_str(&replacement);
                line
            };
            self.copied = body.end;
            self.edits.replace(body, replacement);
        }
    }
}

fn format_heading_arguments(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    scratch: &mut ProseScratch,
) -> Result<Option<String>, FormatError> {
    let parsed = parsing.snapshot(source, false, true)?;
    let blocks = parsed.blocks.as_deref().expect("heading structure");
    let protected = &parsed.protected;
    let declared_commands = std::cell::OnceCell::new();
    let mut edits = EditPlan::new();
    for block in blocks.iter().filter(|block| {
        block.kind == BlockKind::Heading
            && matches!(
                block.name.trim_end_matches('*'),
                "paragraph" | "subparagraph"
            )
    }) {
        let at = block.begin.start;
        let Some((name, mut cursor)) = crate::syntax::command_at(source, at) else {
            continue;
        };
        let base = name.trim_end_matches('*');
        if !matches!(base, "paragraph" | "subparagraph")
            || config.config.syntax.commands.contains_key(base)
        {
            continue;
        }
        if source.as_bytes().get(cursor) == Some(&b'*') {
            cursor += 1;
        }
        cursor = crate::trivia::skip(source, cursor);
        if source.as_bytes().get(cursor) == Some(&b'[') {
            let Some(end) = balanced_end(source, cursor, b'[', b']', protected) else {
                continue;
            };
            cursor = crate::trivia::skip(source, end);
        }
        if source.as_bytes().get(cursor) != Some(&b'{') || containing(cursor, protected).is_some() {
            continue;
        }
        let Some(end) = balanced_end(source, cursor, b'{', b'}', protected) else {
            continue;
        };
        let body = cursor + 1..end - 1;
        if intersects(body.clone(), protected) {
            continue;
        }
        let line_start = source[..at].rfind('\n').map_or(0, |index| index + 1);
        let header = &source[line_start..body.start];
        let header_width = display_width(header, 0, config.config.indent.width);
        let title_width = display_width(&source[body.clone()], 0, config.config.indent.width);
        if config.config.wrap.paragraph_mode == LabelMode::Auto
            && !source[body.clone()].contains('\n')
            && header_width.saturating_add(title_width) <= config.config.layout.columns
        {
            continue;
        }
        let declared = declared_commands.get_or_init(|| {
            if crate::syntax::has_analysis_declaration_tokens(source) {
                let definitions = crate::syntax::macro_definitions_with_ranges(source, protected);
                crate::syntax::declared_command_names_with_ranges(source, protected, &definitions)
            } else {
                HashSet::new()
            }
        });
        if declared.contains(base) || !safe_text_body(source, body.clone(), declared, config) {
            continue;
        }
        let continuation = " ".repeat(header_width);
        let replacement = wrap_text_argument(
            &ArgumentSource {
                source,
                config,
                declared,
            },
            body.clone(),
            header,
            &continuation,
            name,
            scratch,
        );
        if replacement != source[body.clone()] {
            edits.replace(body, replacement);
        }
    }
    if edits.is_empty() {
        Ok(None)
    } else {
        edits.apply_ordered(source).map(Some)
    }
}

fn argument_continuation(
    source: &str,
    position: usize,
    blocks: &[SharedBlock],
    config: &CompiledConfig,
) -> String {
    let preamble_end = blocks
        .iter()
        .filter(|block| block.kind == BlockKind::Environment && block.name == "document")
        .map(|block| block.begin.start)
        .min();
    let mut prefix = String::new();
    if !config.config.preamble.indent && preamble_end.is_some_and(|end| position < end) {
        let start = source[..position]
            .rfind('\n')
            .map_or(0, |offset| offset + 1);
        let line = &source[start..position];
        prefix.push_str(&line[..line.len() - line.trim_start_matches([' ', '\t']).len()]);
    } else {
        for block in blocks {
            if block.body.start <= position && position < block.body.end {
                if block.kind == BlockKind::Heading
                    && !config
                        .config
                        .syntax
                        .headings
                        .get(block.name.trim_end_matches('*'))
                        .is_some_and(|rule| rule.indent)
                    || block.name == "foreach-body"
                        && matches!(block.kind, BlockKind::Group | BlockKind::MandatoryArgument)
                {
                    continue;
                }
                prefix.push_str(
                    &config
                        .config
                        .indent
                        .unit(block.kind.category(), &block.name),
                );
            }
        }
    }
    if let Some(maximum) = config.config.indent.maximum {
        let mut width = 0;
        if let Some(end) = prefix.char_indices().find_map(|(index, character)| {
            width += if character == '\t' {
                config.config.indent.width
            } else {
                1
            };
            (width > maximum).then_some(index)
        }) {
            prefix.truncate(end);
        }
    }
    prefix
}

fn protect_argument_words(canonical: &mut Canonical) {
    // Argument layout changes existing whitespace only; non-ASCII words
    // remain indivisible even when prose can break at a CJK boundary.
    let mut word_start = 0;
    for (position, character) in canonical
        .text
        .char_indices()
        .chain(std::iter::once((canonical.text.len(), ' ')))
    {
        if matches!(character, ' ' | '\t') {
            if word_start < position && !canonical.text[word_start..position].is_ascii() {
                canonical.opaque.push(word_start..position);
            }
            word_start = position + character.len_utf8();
        }
    }
    crate::ranges::merge_ranges(&mut canonical.opaque);
}

fn protect_short_prepositional_phrases(
    canonical: &mut Canonical,
    continuation: &str,
    config: &CompiledConfig,
) {
    // These package bodies are plain prose. Keep a short English preposition
    // with its following word rather than stranding it at a source-line end.
    // Articles are deliberately not bound: that would join whole noun phrases.
    static PHRASE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\b(?i:of|to|in|on|at|by|for|from|with)[ \t]+[A-Za-z]+\b")
            .expect("built-in prepositional-phrase pattern must compile")
    });
    let tab_width = config.config.indent.width;
    let indent = display_width(continuation, 0, tab_width);
    canonical.opaque.extend(
        PHRASE
            .find_iter(&canonical.text)
            .filter(|phrase| {
                indent + display_width(phrase.as_str(), indent, tab_width)
                    <= config.config.layout.columns
            })
            .map(|phrase| phrase.range()),
    );
    crate::ranges::merge_ranges(&mut canonical.opaque);
}

fn protect_package_phrases(
    canonical: &mut Canonical,
    name: &str,
    continuation: &str,
    config: &CompiledConfig,
) {
    match command_rules::phrase_policy(name) {
        command_rules::PhrasePolicy::Words => {}
        command_rules::PhrasePolicy::Prepositions => {
            protect_short_prepositional_phrases(canonical, continuation, config);
        }
        command_rules::PhrasePolicy::Components => {
            // A comma followed by a space separates affiliation components. Keep
            // each component together, including the comma that terminates it.
            let mut start = 0;
            for (comma, _) in canonical.text.match_indices(", ") {
                canonical.opaque.push(start..comma + 1);
                start = comma + 1;
                start += canonical.text[start..].len()
                    - canonical.text[start..]
                        .trim_start_matches([' ', '\t'])
                        .len();
            }
            if start < canonical.text.len() {
                canonical.opaque.push(start..canonical.text.len());
            }
            crate::ranges::merge_ranges(&mut canonical.opaque);
        }
    }
}

fn argument_closer(name: &str) -> Option<char> {
    if name == theorem_titles::NOTE {
        Some(']')
    } else {
        command_rules::package_prose(name).map(|_| '}')
    }
}

fn retain_argument_suffix(canonical: &mut Canonical, trailing: &str, closer: char) -> usize {
    // Measure trailing whitespace and the closing delimiter with the final
    // word. Keeping this span atomic also prevents an isolated delimiter.
    let last_word = canonical
        .text
        .rfind([' ', '\t'])
        .map_or(0, |space| space + 1);
    canonical.text.push_str(trailing);
    canonical.text.push(closer);
    canonical.opaque.push(last_word..canonical.text.len());
    crate::ranges::merge_ranges(&mut canonical.opaque);
    trailing.len() + 1
}

fn wrap_text_argument(
    context: &ArgumentSource<'_>,
    body: Range<usize>,
    header: &str,
    continuation: &str,
    name: &str,
    scratch: &mut ProseScratch,
) -> String {
    let ArgumentSource {
        source,
        config,
        declared,
    } = *context;
    let original = &source[body.clone()];
    let mut atoms = Vec::new();
    add_inline_atoms_to_merged(original, &mut atoms, &config.config, declared, false);
    if atoms
        .iter()
        .any(|range| original[range.clone()].contains('\n'))
    {
        return original.to_owned();
    }
    let fallback_newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let layout = ArgumentLayout {
        lines: LineLayout {
            prefix: header,
            continuation,
            newline: fallback_newline,
        },
        name,
        config,
    };
    let output = if config.config.wrap.mode == crate::wrap::WrapMode::Rewrap {
        rewrap_text_argument(original, &atoms, &layout, scratch)
    } else {
        wrap_argument_lines(original, &atoms, &layout, scratch)
    };
    if matches!(name, "author" | "thanks") && original.contains(r"\and") {
        let mut protected = Vec::new();
        add_inline_atoms_to_merged(&output, &mut protected, &config.config, declared, false);
        hanging_authors(&output, continuation, fallback_newline, &protected)
    } else if matches!(name, "footnote" | "footnotetext")
        && output.contains('\n')
        && output.lines().count() > original.lines().count()
        && !output.lines().any(|line| line.trim().is_empty())
    {
        let unit = config.config.indent.unit("mandatory-argument", "");
        let closing_indent = if config.config.indent.maximum.is_some() {
            let line_start = source[..body.start].rfind('\n').map_or(0, |at| at + 1);
            let line = &source[line_start..body.start];
            &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
        } else {
            continuation.strip_suffix(&unit).unwrap_or(continuation)
        };
        // Moving the opener to its own line frees its columns on the first
        // body line. Measure reflowable text with the final block indent.
        let output = if config.config.wrap.mode == crate::wrap::WrapMode::Rewrap {
            let block_layout = ArgumentLayout {
                lines: LineLayout {
                    prefix: continuation,
                    ..layout.lines
                },
                ..layout
            };
            rewrap_text_argument(original, &atoms, &block_layout, scratch)
        } else {
            output
        };
        block_indent_argument(&output, continuation, fallback_newline, closing_indent)
    } else {
        output
    }
}

fn block_indent_argument(
    body: &str,
    continuation: &str,
    newline: &str,
    closing_indent: &str,
) -> String {
    let body = body.trim_start_matches([' ', '\t', '\r', '\n']);
    let mut output = String::with_capacity(body.len() + continuation.len() * 2);
    output.push_str(newline);
    for line in body.split_inclusive('\n') {
        let ending = line_ending(line).unwrap_or("");
        output.push_str(continuation);
        output.push_str(line[..line.len() - ending.len()].trim_start_matches([' ', '\t']));
        output.push_str(ending);
        if ending.is_empty() {
            output.push_str(newline);
        }
    }
    if !output.ends_with(newline) {
        output.push_str(newline);
    }
    output.push_str(closing_indent);
    output
}

fn hanging_authors(
    body: &str,
    continuation: &str,
    newline: &str,
    protected: &[Range<usize>],
) -> String {
    let mut output = String::with_capacity(body.len() + continuation.len() * 2);
    let mut copied = 0;
    for (cursor, _) in body.match_indices(r"\and") {
        if containing(cursor, protected).is_some()
            || crate::syntax::command_at(body, cursor).is_none_or(|(name, _)| name != "and")
        {
            continue;
        }
        let preceding = &body[copied..cursor];
        let text = preceding.trim_end_matches([' ', '\t', '\r', '\n']);
        if text.is_empty()
            || preceding[text.len()..]
                .bytes()
                .filter(|&byte| byte == b'\n')
                .count()
                > 1
        {
            continue;
        }
        output.push_str(text);
        output.push_str(newline);
        output.push_str(continuation);
        copied = cursor;
    }
    output.push_str(&body[copied..]);
    output
}

/// First-line prefix, continuation prefix, and newline shared by streaming and balanced wrapping.
#[derive(Clone, Copy)]
struct LineLayout<'a> {
    prefix: &'a str,
    continuation: &'a str,
    newline: &'a str,
}

struct ArgumentLayout<'a> {
    lines: LineLayout<'a>,
    name: &'a str,
    config: &'a CompiledConfig,
}

/// Wrapping policy shared by physical lines of the same sentence, borrowing existing data.
struct ProseLayout<'a> {
    lines: LineLayout<'a>,
    sentence_boundaries: Option<&'a [Range<usize>]>,
    wrap: bool,
    comment: bool,
    config: &'a CompiledConfig,
}

fn wrap_argument_lines(
    original: &str,
    atoms: &[Range<usize>],
    layout: &ArgumentLayout<'_>,
    scratch: &mut ProseScratch,
) -> String {
    let ArgumentLayout {
        lines:
            LineLayout {
                prefix: header,
                continuation,
                newline: fallback_newline,
            },
        name,
        config,
    } = *layout;
    let mut output = String::with_capacity(original.len());
    let mut offset = 0;
    for (index, line) in original.split_inclusive('\n').enumerate() {
        let ending = line_ending(line).unwrap_or("");
        let content = &line[..line.len() - ending.len()];
        let leading = content.len() - content.trim_start_matches([' ', '\t']).len();
        let trailing = content.trim_end_matches([' ', '\t']).len();
        if leading >= trailing {
            output.push_str(line);
            offset += line.len();
            continue;
        }
        let region = Region {
            range: offset + leading..offset + trailing,
            space_before: false,
            newline_before: None,
        };
        let canonical = &mut scratch.canonical;
        canonicalize_into(canonical, original, &[region], atoms, false);
        protect_argument_words(canonical);
        protect_package_phrases(canonical, name, continuation, config);
        let external = if index == 0 { header } else { "" };
        let indent = if index > 0
            && (matches!(
                name.trim_end_matches('*'),
                "paragraph" | "subparagraph" | "task" | "bibitem"
            ) || command_rules::overlay_command(name))
        {
            continuation
        } else {
            &content[..leading]
        };
        let prefix = format!("{external}{indent}");
        let retained_suffix = if let Some(closer) = argument_closer(name)
            && offset + line.len() == original.len()
            && ending.is_empty()
        {
            retain_argument_suffix(canonical, &content[trailing..], closer)
        } else {
            0
        };
        let mut formatted = String::new();
        // The specialized emitter ignores no-space and huge-word break modes.
        emit_argument_layout(
            canonical,
            &LineLayout {
                prefix: &prefix,
                continuation,
                newline: if ending.is_empty() {
                    fallback_newline
                } else {
                    ending
                },
            },
            config,
            &mut formatted,
            &mut scratch.balanced,
        );
        canonical.release_large_buffers();
        scratch.balanced.release_large_buffers();
        output.push_str(&formatted[external.len()..formatted.len() - retained_suffix]);
        output.push_str(&content[trailing..]);
        output.push_str(ending);
        offset += line.len();
    }
    output
}

fn rewrap_text_argument(
    original: &str,
    atoms: &[Range<usize>],
    layout: &ArgumentLayout<'_>,
    scratch: &mut ProseScratch,
) -> String {
    let ArgumentLayout {
        lines:
            LineLayout {
                prefix: header,
                continuation,
                newline,
            },
        name,
        config,
    } = *layout;
    let mut output = String::with_capacity(original.len());
    let mut lines = original.split_inclusive('\n').peekable();
    let mut offset = 0;
    while let Some(line) = lines.next() {
        let content = line.trim_end_matches(['\r', '\n']);
        if content.trim_matches([' ', '\t']).is_empty() {
            output.push_str(line);
            offset += line.len();
            continue;
        }
        let first = offset;
        let leading = content.len() - content.trim_start_matches([' ', '\t']).len();
        let external = if first == 0 { header } else { "" };
        let prefix = format!("{}{}", external, &content[..leading]);
        let mut regions = Vec::new();
        let mut current = line;
        let (trailing, ending) = loop {
            let content = current.trim_end_matches(['\r', '\n']);
            let leading = content.len() - content.trim_start_matches([' ', '\t']).len();
            let end = content.trim_end_matches([' ', '\t']).len();
            regions.push(Region {
                range: offset + leading..offset + end,
                space_before: !regions.is_empty(),
                newline_before: None,
            });
            offset += current.len();
            if let Some(next) =
                lines.next_if(|next| !next.trim_matches([' ', '\t', '\r', '\n']).is_empty())
            {
                current = next;
            } else {
                break (&content[end..], line_ending(current).unwrap_or(""));
            }
        };
        let canonical = &mut scratch.canonical;
        canonicalize_into(
            canonical,
            original,
            &regions,
            atoms,
            config.config.whitespace.collapse_spaces,
        );
        protect_argument_words(canonical);
        protect_package_phrases(canonical, name, continuation, config);
        let retained_suffix = if let Some(closer) = argument_closer(name)
            && offset == original.len()
            && ending.is_empty()
        {
            retain_argument_suffix(canonical, trailing, closer)
        } else {
            0
        };
        let mut formatted = String::new();
        emit_argument_layout(
            canonical,
            &LineLayout {
                prefix: &prefix,
                continuation,
                newline,
            },
            config,
            &mut formatted,
            &mut scratch.balanced,
        );
        canonical.release_large_buffers();
        scratch.balanced.release_large_buffers();
        output.push_str(&formatted[external.len()..formatted.len() - retained_suffix]);
        output.push_str(trailing);
        output.push_str(ending);
    }
    output
}

fn emit_argument_layout(
    text: &Canonical,
    lines: &LineLayout<'_>,
    config: &CompiledConfig,
    output: &mut String,
    balanced: &mut balanced::Scratch,
) {
    let LineLayout {
        prefix,
        continuation,
        newline,
    } = *lines;
    output.push_str(prefix);
    if config.config.wrap.strategy == WrapStrategy::Balanced
        && let Ok(Some(_)) = balanced::emit(
            text,
            0..text.text.len(),
            lines,
            balanced::Domain::Argument,
            config,
            output,
            balanced,
        )
    {
        return;
    }
    let mut width = display_width(prefix, 0, config.config.indent.width);
    let continuation_width = display_width(continuation, 0, config.config.indent.width);
    let mut has_text = false;
    visit_atoms(text, 0..text.text.len(), &HashSet::new(), |atom| {
        let separator = &text.text[atom.separator.clone()];
        let value = &text.text[atom.range];
        let separator_width = display_width(separator, width, config.config.indent.width);
        let mut value_width =
            display_width(value, width + separator_width, config.config.indent.width);
        if has_text
            && !separator.is_empty()
            && width + separator_width + value_width > config.config.layout.columns
        {
            output.push_str(newline);
            output.push_str(continuation);
            width = continuation_width;
            value_width = display_width(value, width, config.config.indent.width);
        } else {
            output.push_str(separator);
            width += separator_width;
        }
        output.push_str(value);
        width += value_width;
        has_text = true;
    });
}

impl ParagraphPass<'_, '_> {
    fn flush(&mut self) -> Result<(), FormatError> {
        let Some(paragraph) = self.paragraph.take() else {
            return Ok(());
        };
        let config = self.config;
        let canonical = &mut self.scratch.canonical;
        canonicalize_into(
            canonical,
            self.source,
            &paragraph.regions,
            &self.opaque,
            config.config.whitespace.collapse_spaces,
        );
        canonical.cjk_newlines = !paragraph.comment
            && self.cjk_text.contains(&paragraph.span.start)
            && paragraph.span.end <= self.cjk_text.end;
        if self.wrap_active
            && !paragraph.comment
            && matches!(
                config.config.wrap.mode,
                crate::wrap::WrapMode::Wrap
                    | crate::wrap::WrapMode::Stable
                    | crate::wrap::WrapMode::Rewrap
            )
        {
            keep_prose_pairs(canonical, &paragraph.continuation, config);
        }
        let output = Self::render_paragraph(
            &paragraph,
            canonical,
            config,
            self.wrap_active,
            self.sentences_active,
            &mut self.scratch.balanced,
        )?;
        canonical.release_large_buffers();
        self.scratch.balanced.release_large_buffers();
        if output != self.source[paragraph.span.clone()] {
            self.edits.replace(paragraph.span, output);
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Paragraph rendering applies ordered wrapping and sentence stages to shared canonical state."
    )]
    fn render_paragraph(
        paragraph: &Paragraph,
        canonical: &Canonical,
        config: &CompiledConfig,
        wrap_active: bool,
        sentences_active: bool,
        balanced: &mut balanced::Scratch,
    ) -> Result<String, FormatError> {
        let sentence_excluded = config
            .text
            .sentence_exclude
            .as_ref()
            .map(|pattern| {
                pattern
                    .find(&canonical.text)
                    .map(|matched| matched.is_some())
            })
            .transpose()
            .map_err(FormatError::Syntax)?
            .unwrap_or(false);
        let split_sentences = sentences_active && !paragraph.comment && !sentence_excluded;
        let prefer_endings = wrap_active
            && config.config.wrap.prefer_sentence_ends
            && matches!(
                config.config.wrap.mode,
                crate::wrap::WrapMode::Wrap
                    | crate::wrap::WrapMode::Rewrap
                    | crate::wrap::WrapMode::Stable
            )
            && !paragraph.comment
            && !sentence_excluded;
        let detected = if split_sentences || prefer_endings {
            sentence_ranges(canonical, &config.text).map_err(FormatError::Syntax)?
        } else {
            Vec::new()
        };
        let paragraph_range = 0..canonical.text.len();
        let sentences = if split_sentences {
            detected.as_slice()
        } else {
            std::slice::from_ref(&paragraph_range)
        };
        let preserve_lines = paragraph.comment
            && config.config.comments.wrap
            && (!wrap_active
                || matches!(
                    config.config.wrap.mode,
                    crate::wrap::WrapMode::Wrap | crate::wrap::WrapMode::Stable
                ))
            || wrap_active
                && matches!(
                    config.config.wrap.mode,
                    crate::wrap::WrapMode::Wrap | crate::wrap::WrapMode::Stable
                )
            || sentences_active
                && !paragraph.comment
                && !sentence_excluded
                && config.config.sentences.preserve_line_breaks
                && !(wrap_active && config.config.wrap.mode == crate::wrap::WrapMode::Rewrap);
        let sentence_prefix = (sentences.len() > 1).then(|| {
            format!(
                "{}{}",
                paragraph.continuation, config.config.sentences.indent
            )
        });
        let mut output = String::with_capacity(paragraph.span.len());
        for (index, sentence) in sentences.iter().enumerate() {
            if index > 0 {
                output.push_str(
                    preserve_lines
                        .then(|| canonical.hard_newline_at(sentence.start))
                        .flatten()
                        .unwrap_or(paragraph.newline),
                );
            }
            let prefix = if index == 0 {
                paragraph.prefix.as_str()
            } else {
                sentence_prefix
                    .as_deref()
                    .expect("sentence continuation prefix")
            };
            let continuation = if index == 0 {
                paragraph.continuation.as_str()
            } else {
                prefix
            };
            emit_lines(
                canonical,
                sentence.clone(),
                &ProseLayout {
                    lines: LineLayout {
                        prefix,
                        continuation,
                        newline: if config.config.wrap.separator.is_empty() {
                            paragraph.newline
                        } else if paragraph.comment {
                            config.config.wrap.separator.trim_start_matches('%')
                        } else {
                            &config.config.wrap.separator
                        },
                    },
                    sentence_boundaries: prefer_endings.then_some(detected.as_slice()),
                    wrap: paragraph.comment && config.config.comments.wrap
                        || wrap_active
                            && matches!(
                                config.config.wrap.mode,
                                crate::wrap::WrapMode::Wrap
                                    | crate::wrap::WrapMode::Stable
                                    | crate::wrap::WrapMode::Rewrap
                            ),
                    comment: paragraph.comment,
                    config,
                },
                preserve_lines,
                &mut output,
                balanced,
            )?;
        }
        output.push_str(&paragraph.ending);
        Ok(output)
    }
}

impl Canonical {
    fn release_large_buffers(&mut self) {
        const LIMIT: usize = 256 * 1024;
        if self.text.capacity() > LIMIT
            || self.opaque.capacity() > LIMIT / size_of::<Range<usize>>()
            || self.quantities.capacity() > LIMIT / size_of::<Range<usize>>()
            || self.hard_breaks.capacity() > LIMIT / size_of::<HardBreak>()
        {
            *self = Self::default();
        }
    }

    fn hard_newline_at(&self, start: usize) -> Option<&str> {
        let index = self
            .hard_breaks
            .partition_point(|boundary| boundary.after < start);
        self.hard_breaks
            .get(index)
            .filter(|boundary| boundary.after == start)
            .map(|boundary| boundary.newline.as_ref())
    }
}

fn keep_prose_pairs(text: &mut Canonical, continuation: &str, config: &CompiledConfig) {
    let wrap = &config.config.wrap;
    let mut pairs = Vec::new();
    if text.text.contains(". ") {
        keep_initial_names(text, continuation, config, &mut pairs);
    }
    if wrap.keep_number_units {
        collect_quantity_ranges(text);
    }
    if wrap.keep_reference_names && text.text.contains("ref") {
        static REFERENCE: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(concat!(
                r"\b(?:",
                r"(?i:figures?|figs?\.|tables?|tabs?\.|sections?|secs?\.|chapters?|chaps?\.|ch\.|",
                r"appendix|appendices|apps?\.|theorems?|thms?\.|lemmas?|lem\.|",
                r"propositions?|props?\.|corollary|corollaries|cor\.|algorithms?|algs?\.|",
                r"listings?|definitions?|defs?\.|examples?)[ \t]+\\ref|",
                r"(?i:equations?|eqs?\.)[ \t]+\\(?:eqref|ref)|(?i:pages?|pp?\.)[ \t]+\\pageref",
                r")\*?\{[^{}\\%\s]+\}",
            ))
            .expect("built-in reference-name pattern must compile")
        });
        let tab_width = config.config.indent.width;
        let indent = display_width(continuation, 0, tab_width);
        for reference in REFERENCE.find_iter(&text.text) {
            if containing(reference.start(), &text.opaque).is_none()
                && !text.text[..reference.start()].ends_with('\\')
                && indent + display_width(reference.as_str(), indent, tab_width)
                    <= config.config.layout.columns
            {
                pairs.push(reference.range());
            }
        }
    }
    if wrap.avoid_lone_last_word {
        let tab_width = config.config.indent.width;
        if let Some((before_last, last)) = text.text.rsplit_once([' ', '\t'])
            && last
                .trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"', ')'])
                .bytes()
                .all(|b| b.is_ascii_alphabetic())
            && last.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && let Some((before_pair, penultimate)) = before_last
                .trim_end_matches([' ', '\t'])
                .rsplit_once([' ', '\t'])
            && !penultimate.is_empty()
            && penultimate.bytes().all(|b| b.is_ascii_alphabetic())
        {
            let pair = before_pair.len() + 1..text.text.len();
            let indent = display_width(continuation, 0, tab_width);
            if !intersects(pair.clone(), &text.opaque)
                && !intersects(pair.clone(), &text.quantities)
                && indent + display_width(&text.text[pair.clone()], indent, tab_width)
                    <= config.config.layout.columns
            {
                pairs.push(pair);
            }
        }
    }
    if !pairs.is_empty() {
        text.opaque.extend(pairs);
        crate::ranges::merge_ranges(&mut text.opaque);
    }
}

fn keep_initial_names(
    text: &Canonical,
    continuation: &str,
    config: &CompiledConfig,
    pairs: &mut Vec<Range<usize>>,
) {
    static NAME: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\b(?:\p{Lu}\p{Ll}+[ \t]+)?((?:\p{Lu}\.[ \t]+)+\p{Lu}\p{Ll}+(?:[-'’]\p{Lu}?\p{Ll}+)*)\b").expect("valid initial-name pattern")
    });
    let tab_width = config.config.indent.width;
    let indent = display_width(continuation, 0, tab_width);
    for captures in NAME.captures_iter(&text.text) {
        for candidate in captures.iter().flatten() {
            let range = candidate.range();
            if !text.text[..range.start].ends_with(['\\', '.'])
                && !intersects(range.clone(), &text.opaque)
                && indent + display_width(candidate.as_str(), indent, tab_width)
                    <= config.config.layout.columns
            {
                pairs.push(range);
                break;
            }
        }
    }
}

fn collect_quantity_ranges(text: &mut Canonical) {
    static QUANTITY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"[+−-]?(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?[ \t]+",
            r"(?:°[CF]|min|mol|[kMGT]i?B|[kMG]?Hz|[kMh]?Pa|[μµnm]s|[μµncmk]m|",
            r"[μµmk]g|[μµm]L|[μµmk][AVW]|kJ|[KshmgLAVWBJ])"
        ))
        .expect("built-in quantity pattern must compile")
    });
    let word_char = |c: char| c == '_' || (c.is_alphanumeric() && !is_cjk(c));
    text.quantities.extend(
        QUANTITY
            .find_iter(&text.text)
            .map(|m| m.range())
            .filter(|r| {
                !intersects(r.clone(), &text.opaque)
                    && !text.text[..r.start]
                        .chars()
                        .next_back()
                        .is_some_and(|c| word_char(c) || matches!(c, '\\' | '.'))
                    && !text.text[r.end..].chars().next().is_some_and(word_char)
            }),
    );
}

fn canonicalize_into(
    result: &mut Canonical,
    source: &str,
    regions: &[Region],
    opaque: &[Range<usize>],
    collapse: bool,
) {
    let capacity = regions
        .iter()
        .map(|region| region.range.len())
        .sum::<usize>();
    result.text.clear();
    result.text.reserve(capacity);
    result.cjk_newlines = false;
    result.opaque.clear();
    result.quantities.clear();
    result.hard_breaks.clear();
    for region in regions {
        let text = &source[region.range.clone()];
        let start = region.range.start + text.len() - text.trim_start_matches([' ', '\t']).len();
        let mut end = region.range.end - text.len() + text.trim_end_matches([' ', '\t']).len();
        if end < region.range.end && crate::syntax::is_escaped(source, end) {
            // The first trailing whitespace belongs to a control-space token.
            end += 1;
        }
        if start >= end {
            continue;
        }
        let before = result.text.len();
        if before > 0 {
            if region.space_before {
                result.text.push(' ');
            }
            if let Some(newline) = &region.newline_before {
                result.hard_breaks.push(HardBreak {
                    before,
                    after: result.text.len(),
                    newline: newline.clone(),
                });
            }
        }
        if !intersects(start..end, opaque) {
            if collapse {
                for (index, word) in source[start..end].split_ascii_whitespace().enumerate() {
                    if index > 0 {
                        result.text.push(' ');
                    }
                    result.text.push_str(word);
                }
            } else {
                result.text.push_str(&source[start..end]);
            }
            continue;
        }
        let mut position = start;
        let mut opaque_index = opaque.partition_point(|range| range.end <= start);
        while position < end {
            while opaque
                .get(opaque_index)
                .is_some_and(|range| range.end <= position)
            {
                opaque_index += 1;
            }
            if let Some(range) = opaque
                .get(opaque_index)
                .filter(|range| range.start <= position)
            {
                let stop = range.end.min(end);
                let destination = result.text.len();
                result.text.push_str(&source[position..stop]);
                result.opaque.push(destination..result.text.len());
                position = stop;
            } else {
                let stop = opaque
                    .get(opaque_index)
                    .map_or(end, |range| range.start.min(end));
                if !collapse {
                    result.text.push_str(&source[position..stop]);
                    position = stop;
                    continue;
                }
                while position < stop {
                    let plain_end =
                        memchr::memchr2(b' ', b'\t', &source.as_bytes()[position..stop])
                            .map_or(stop, |offset| position + offset);
                    result.text.push_str(&source[position..plain_end]);
                    position = plain_end;
                    if position < stop {
                        result.text.push(' ');
                        while position < stop && matches!(source.as_bytes()[position], b' ' | b'\t')
                        {
                            position += 1;
                        }
                    }
                }
            }
        }
    }
}

fn sentence_ranges(text: &Canonical, config: &CompiledText) -> Result<Vec<Range<usize>>, String> {
    let mut result = Vec::new();
    let mut start = 0;
    for boundary in config.sentence_end.matches(&text.text)? {
        if boundary.end <= start
            || intersects(boundary.clone(), &text.opaque)
            || containing(boundary.start, &text.opaque).is_some()
        {
            continue;
        }
        let ending = &text.text[boundary.clone()];
        if config.default_ending {
            let next = text.text[boundary.end..].chars().next();
            if ending.ends_with('.') && next.is_some_and(char::is_alphanumeric) {
                continue;
            }
            let context_start = text.text[..boundary.end]
                .char_indices()
                .rev()
                .nth(config.abbreviation_context)
                .map_or(0, |(index, _)| index);
            let prefix = text.text[context_start..boundary.end].to_lowercase();
            if ending.ends_with('.')
                && config.abbreviations.iter().any(|abbreviation| {
                    prefix.strip_suffix(abbreviation).is_some_and(|before| {
                        before
                            .chars()
                            .next_back()
                            .is_none_or(|c| !c.is_alphanumeric())
                    })
                })
            {
                continue;
            }
        }
        let mut end = boundary.end;
        while let Some(character) = text.text[end..].chars().next() {
            if !matches!(character, '\'' | '"' | '’' | '”' | '»' | ')' | ']') {
                break;
            }
            end += character.len_utf8();
        }
        let rest = &text.text[end..];
        let whitespace = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        let next_start = end + whitespace;
        if next_start >= text.text.len() {
            continue;
        }
        if config.default_ending
            && whitespace == 0
            && !ending.chars().any(|c| {
                is_cjk_punctuation(c) || matches!(c, '।' | '॥' | '။' | '៕' | '។' | '؟' | '۔')
            })
        {
            continue;
        }
        // Every generated line must remain an eligible paragraph continuation
        // on the next pass. Unregistered command starts are preserved in place
        // so structural indentation cannot drop an item hanging prefix later.
        if containing(next_start, &text.opaque).is_none()
            && !allows_prose_start(&text.text[next_start..], config)?
        {
            continue;
        }
        if let Some(begin) = &config.sentence_begin
            && begin
                .find(&text.text[next_start..])?
                .is_none_or(|range| range.start != 0)
        {
            continue;
        }
        result.push(start..end);
        start = next_start;
    }
    if start < text.text.len() {
        result.push(start..text.text.len());
    }
    Ok(result)
}

#[derive(Debug)]
struct Atom {
    range: Range<usize>,
    separator: Range<usize>,
    tight_break_before: bool,
}

fn visit_atoms(
    text: &Canonical,
    sentence: Range<usize>,
    break_chars: &HashSet<char>,
    mut visit: impl FnMut(Atom),
) {
    let mut position = sentence.start;
    let mut previous_end = position;
    let mut opaque_index = text.opaque.partition_point(|range| range.end <= position);
    while position < sentence.end {
        while position < sentence.end && matches!(text.text.as_bytes()[position], b' ' | b'\t') {
            position += 1;
        }
        if position >= sentence.end {
            break;
        }
        let word_start = position;
        let mut atomic = false;
        while position < sentence.end {
            while text
                .opaque
                .get(opaque_index)
                .is_some_and(|range| range.end <= position)
            {
                opaque_index += 1;
            }
            if let Some(range) = text
                .opaque
                .get(opaque_index)
                .filter(|range| range.start <= position)
            {
                atomic = true;
                position = range.end.min(sentence.end);
            } else {
                let stop = text
                    .opaque
                    .get(opaque_index)
                    .map_or(sentence.end, |range| range.start.min(sentence.end));
                if let Some(offset) =
                    memchr::memchr2(b' ', b'\t', &text.text.as_bytes()[position..stop])
                {
                    position += offset;
                    break;
                }
                position = stop;
            }
        }
        if atomic || (text.text[word_start..position].is_ascii() && break_chars.is_empty()) {
            visit(Atom {
                range: word_start..position,
                separator: previous_end..word_start,
                tight_break_before: false,
            });
        } else {
            visit_word_graphemes(
                &text.text,
                word_start..position,
                previous_end,
                break_chars,
                &mut visit,
            );
        }
        previous_end = position;
    }
}

fn visit_word_graphemes(
    text: &str,
    word: Range<usize>,
    previous_end: usize,
    break_chars: &HashSet<char>,
    visit: &mut impl FnMut(Atom),
) {
    let value = &text[word.clone()];
    // UAX #14 delegates complex-context scripts to a language-specific segmenter.
    // Only pay for dictionary segmentation when a run actually needs it.
    if value.chars().any(|c| {
        unicode_linebreak::break_property(c as u32) == unicode_linebreak::BreakClass::ComplexContext
    }) {
        static SEGMENTER: LazyLock<icu_segmenter::LineSegmenterBorrowed<'static>> =
            LazyLock::new(|| {
                icu_segmenter::LineSegmenter::new_dictionary(
                    icu_segmenter::options::LineBreakOptions::default(),
                )
            });
        visit_breaks(
            text,
            word,
            previous_end,
            break_chars,
            SEGMENTER.segment_str(value),
            visit,
        );
    } else {
        visit_breaks(
            text,
            word,
            previous_end,
            break_chars,
            unicode_linebreak::linebreaks(value).map(|(at, _)| at),
            visit,
        );
    }
}

fn visit_breaks(
    text: &str,
    word: Range<usize>,
    mut previous_end: usize,
    break_chars: &HashSet<char>,
    opportunities: impl Iterator<Item = usize>,
    visit: &mut impl FnMut(Atom),
) {
    let value = &text[word.clone()];
    let mut opportunities = opportunities.peekable();
    let mut start = word.start;
    let mut custom = false;
    for (relative, grapheme) in value.grapheme_indices(true) {
        while opportunities.next_if(|&at| at < relative).is_some() {}
        let allowed = opportunities.next_if(|&at| at == relative).is_some();
        // East Asian directional quotation marks attach to the enclosed text.
        // Keep apostrophes in Western words under the standard QU rules.
        let left = &value[..relative];
        let quote_edge = (matches!(grapheme, "“" | "‘")
            && left.chars().next_back().is_some_and(is_cjk))
            || (left.ends_with(['”', '’']) && grapheme.chars().next().is_some_and(is_cjk));
        if relative > 0 && (allowed || custom || quote_edge) {
            let end = word.start + relative;
            visit(Atom {
                range: start..end,
                separator: previous_end..start,
                tight_break_before: start != word.start,
            });
            previous_end = end;
            start = end;
        }
        custom = grapheme
            .chars()
            .next()
            .is_some_and(|c| c.len_utf8() == grapheme.len() && break_chars.contains(&c));
    }
    visit(Atom {
        range: start..word.end,
        separator: previous_end..start,
        tight_break_before: start != word.start,
    });
}

fn visit_prose_atoms(
    text: &Canonical,
    sentence: Range<usize>,
    break_chars: &HashSet<char>,
    mut visit: impl FnMut(Atom),
) {
    // Plan an opening sign, its word and closing punctuation as one unit. A
    // greedy emitter must know their combined width before placing the word.
    let mut pending: Option<Atom> = None;
    let mut group = |atom: Atom| {
        if let Some(left) = pending.as_mut()
            && !atom.separator.is_empty()
            && punctuation_binds(
                &text.text[left.range.clone()],
                &text.text[atom.range.clone()],
            )
        {
            left.range.end = atom.range.end;
        } else if let Some(complete) = pending.replace(atom) {
            visit(complete);
        }
    };
    visit_quantity_atoms(text, sentence, break_chars, &mut group);
    if let Some(last) = pending {
        visit(last);
    }
}

fn visit_quantity_atoms(
    text: &Canonical,
    sentence: Range<usize>,
    break_chars: &HashSet<char>,
    mut visit: impl FnMut(Atom),
) {
    let first = text.quantities.partition_point(|r| r.end <= sentence.start);
    if text
        .quantities
        .get(first)
        .is_none_or(|r| r.start >= sentence.end)
    {
        return visit_atoms(text, sentence, break_chars, visit);
    }
    // Join only atoms crossed by a quantity. Adjacent CJK characters retain
    // their own break points, including in text with no surrounding spaces.
    let mut quantities = text.quantities[first..].iter().peekable();
    let mut held: Option<Atom> = None;
    visit_atoms(text, sentence, break_chars, |atom| {
        let end = atom.range.end;
        let mut group = held.take().unwrap_or(atom);
        group.range.end = end;
        while quantities.next_if(|r| r.end <= end).is_some() {}
        if quantities.peek().is_none_or(|r| r.start >= end) {
            visit(group);
        } else {
            held = Some(group);
        }
    });
    if let Some(group) = held {
        visit(group);
    }
}

fn emit_lines(
    text: &Canonical,
    sentence: Range<usize>,
    layout: &ProseLayout<'_>,
    preserve_lines: bool,
    output: &mut String,
    balanced: &mut balanced::Scratch,
) -> Result<(), FormatError> {
    let ProseLayout {
        lines,
        wrap,
        config,
        ..
    } = *layout;
    let LineLayout {
        prefix,
        continuation,
        ..
    } = lines;
    let mut start = sentence.start;
    let mut current_prefix = prefix;
    if preserve_lines {
        let first = text
            .hard_breaks
            .partition_point(|boundary| boundary.before <= sentence.start);
        for boundary in text.hard_breaks[first..]
            .iter()
            .take_while(|boundary| boundary.after < sentence.end)
        {
            let carry = emit_layout(
                text,
                start..boundary.before,
                &ProseLayout {
                    lines: LineLayout {
                        prefix: current_prefix,
                        ..lines
                    },
                    ..*layout
                },
                output,
                balanced,
            )?;
            if wrap
                && config.config.wrap.mode == crate::wrap::WrapMode::Stable
                && !boundary.newline.contains('%')
                && let Some((source_start, output_start)) = carry
            {
                // Refill only the new continuation with the following source line.
                output.truncate(output_start);
                start = source_start;
                current_prefix = continuation;
                continue;
            }
            if text.cjk_newlines
                && boundary.before == boundary.after
                && boundary.newline.starts_with('%')
                && !config.config.wrap.separator.starts_with('%')
                && cjk_newline::tight(&text.text[..boundary.before], &text.text[boundary.after..])
            {
                output.push_str(boundary.newline.trim_start_matches('%'));
            } else {
                output.push_str(&boundary.newline);
            }
            start = boundary.after;
            current_prefix = continuation;
        }
    }
    emit_layout(
        text,
        start..sentence.end,
        &ProseLayout {
            lines: LineLayout {
                prefix: current_prefix,
                ..lines
            },
            ..*layout
        },
        output,
        balanced,
    )
    .map(|_| ())
}

fn allows_atom_break(
    text: &Canonical,
    atom: &Atom,
    comment: bool,
    config: &CompiledText,
) -> Result<bool, String> {
    let value = &text.text[atom.range.clone()];
    // A generated line must remain eligible prose on the next formatting
    // pass. Keep unfamiliar commands attached to the preceding source word.
    if !comment
        && value.starts_with('\\')
        && containing(atom.range.start, &text.opaque).is_none()
        && !allows_prose_start(value, config)?
    {
        return Ok(false);
    }
    if atom.separator.is_empty() {
        return Ok(atom.tight_break_before);
    }
    Ok(true)
}

fn punctuation_binds(left: &str, right: &str) -> bool {
    if right.as_bytes()[0].is_ascii() && left.as_bytes()[left.len() - 1].is_ascii() {
        return matches!(right.as_bytes()[0], b';' | b':' | b'!' | b'?');
    }
    right.starts_with([';', ':', '!', '?', '»', '،', '؛', '؟', '۔', '।', '॥'])
        || (!right.as_bytes()[0].is_ascii() && right.chars().next().is_some_and(strict_nonstarter))
        || left.chars().next_back().is_some_and(|c| {
            matches!(c, '«' | '¿' | '¡')
                || !c.is_ascii()
                    && unicode_linebreak::break_property(c as u32)
                        == unicode_linebreak::BreakClass::OpenPunctuation
        })
}

struct WrapMargin<'a> {
    cjk_newlines: bool,
    prefix: &'a str,
    newline: &'a str,
    prefix_width: usize,
    columns: usize,
    tab_width: usize,
    comment: bool,
}

impl WrapMargin<'_> {
    fn emit_huge_word(&self, value: &str, width: &mut usize, output: &mut String) -> bool {
        let mut split = false;
        let mut previous_grapheme = None;
        for grapheme in value.graphemes(true) {
            let mut grapheme_width = display_width(grapheme, *width, self.tab_width);
            if previous_grapheme.is_some()
                && !previous_grapheme.is_some_and(|g: &str| {
                    g.ends_with(['“', '‘'])
                        || g.chars().next().is_some_and(|c| {
                            unicode_linebreak::break_property(c as u32)
                                == unicode_linebreak::BreakClass::OpenPunctuation
                        })
                })
                && !grapheme.chars().next().is_some_and(strict_nonstarter)
                && *width + grapheme_width > self.columns
            {
                // A hard break inside a source word suppresses TeX's newline
                // space. Grapheme boundaries preserve combining sequences.
                push_wrap_break(
                    output,
                    "",
                    self.newline,
                    self.comment,
                    self.cjk_newlines && cjk_newline::tight(output, grapheme),
                );
                output.push_str(self.prefix);
                *width = self.prefix_width;
                grapheme_width = display_width(grapheme, *width, self.tab_width);
                split = true;
            }
            output.push_str(grapheme);
            *width += grapheme_width;
            previous_grapheme = Some(grapheme);
        }
        split
    }
}

fn emit_layout(
    text: &Canonical,
    sentence: Range<usize>,
    layout: &ProseLayout<'_>,
    output: &mut String,
    balanced: &mut balanced::Scratch,
) -> Result<Option<(usize, usize)>, FormatError> {
    let ProseLayout {
        lines,
        sentence_boundaries,
        wrap,
        comment,
        config,
    } = *layout;
    let LineLayout {
        prefix,
        continuation,
        newline,
    } = lines;
    output.push_str(prefix);
    if !wrap {
        output.push_str(&text.text[sentence]);
        return Ok(None);
    }
    if config.config.wrap.strategy == WrapStrategy::Balanced
        && let Some(carry) = balanced::emit(
            text,
            sentence.clone(),
            &lines,
            balanced::Domain::Prose {
                comment,
                sentence_boundaries,
            },
            config,
            output,
            balanced,
        )?
    {
        return Ok(carry);
    }
    let columns = config.config.layout.columns;
    let tab_width = config.config.indent.width;
    let width = display_width(prefix, 0, tab_width);
    let source = &text.text[sentence.clone()];
    // Printable ASCII fits by byte count. Command starts still need the
    // configured prose checks, and the atom visitor skips trailing whitespace.
    if source.len() <= columns.saturating_sub(width)
        && !source.ends_with(' ')
        && source.bytes().all(|b| (32..127).contains(&b) && b != b'\\')
    {
        output.push_str(source);
        return Ok(None);
    }
    let continuation_width = display_width(continuation, 0, tab_width);
    let margin = WrapMargin {
        cjk_newlines: text.cjk_newlines,
        prefix: continuation,
        newline,
        prefix_width: continuation_width,
        columns,
        tab_width,
        comment,
    };
    margin.emit_greedy(text, sentence, sentence_boundaries, width, config, output)
}

impl WrapMargin<'_> {
    fn emit_greedy(
        &self,
        text: &Canonical,
        sentence: Range<usize>,
        sentence_boundaries: Option<&[Range<usize>]>,
        mut width: usize,
        config: &CompiledConfig,
        output: &mut String,
    ) -> Result<Option<(usize, usize)>, FormatError> {
        let Self {
            columns,
            tab_width,
            comment,
            prefix: continuation,
            newline,
            prefix_width: continuation_width,
            ..
        } = *self;
        let break_huge = config.config.wrap.huge == crate::wrap::LongWordsMode::Break;
        let mut line_has_text = false;
        let mut carry = None;
        let mut error = None;
        let mut preferred: Option<PreferredBreak> = None;
        visit_prose_atoms(text, sentence, &config.text.break_chars, |atom| {
            if error.is_some() {
                return;
            }
            let value = &text.text[atom.range.clone()];
            let separator = &text.text[atom.separator.clone()];
            let can_break = match allows_atom_break(text, &atom, comment, &config.text) {
                Ok(allowed) => allowed,
                Err(message) => {
                    error = Some(FormatError::Syntax(message));
                    return;
                }
            };
            let mut separator_width = display_width(separator, width, tab_width);
            let mut value_width = display_width(value, width + separator_width, tab_width);
            if let Some(boundaries) = sentence_boundaries
                && line_has_text
                && can_break
                && width <= columns
                && columns - width <= 12.min(columns / 2)
            {
                let sentence_end = boundaries
                    .binary_search_by_key(&atom.range.start, |s| s.start)
                    .is_ok();
                let clause_end =
                    text.text[..atom.separator.start].ends_with(['，', '；', '：', '،', '؛']);
                // Cap how far a sentence preference can pull a nearly full line
                // back. Keep the established latitude for narrow and CJK lines.
                let nearby = columns < 48
                    || columns - width <= 6
                    || sentence_end
                        && text.text[..atom.separator.start].ends_with(is_cjk_punctuation);
                if (sentence_end && nearby)
                    || (clause_end && !preferred.as_ref().is_some_and(|p| p.sentence_end))
                {
                    preferred = Some(PreferredBreak {
                        separator: atom.separator.clone(),
                        output_at: output.len(),
                        sentence_end,
                    });
                }
            }
            if line_has_text
                && can_break
                && width + separator_width + value_width > columns
                && let Some(point) = preferred.take().filter(|p| p.output_at < output.len())
            {
                let (next_width, indent_at) = point.move_suffix(&text.text, self, output);
                width = next_width;
                carry = Some((point.separator.end, indent_at));
                separator_width = display_width(separator, width, tab_width);
                value_width = display_width(value, width + separator_width, tab_width);
            }
            if line_has_text && can_break && width + separator_width + value_width > columns {
                push_wrap_break(
                    output,
                    separator,
                    newline,
                    comment,
                    text.cjk_newlines && cjk_newline::tight(output, value),
                );
                carry = Some((atom.range.start, output.len()));
                output.push_str(continuation);
                width = continuation_width;
                value_width = display_width(value, width, tab_width);
            } else {
                output.push_str(separator);
                width += separator_width;
            }
            if break_huge
                && width + value_width > columns
                && columns > continuation_width
                && !intersects(atom.range.clone(), &text.opaque)
                && !intersects(atom.range, &text.quantities)
                && !value.contains(['\\', '~', '\u{a0}', '\u{202f}', '\u{2060}'])
            {
                if self.emit_huge_word(value, &mut width, output) {
                    carry = None;
                    preferred = None;
                }
            } else {
                output.push_str(value);
                width += value_width;
            }
            line_has_text = true;
        });
        error.map_or(Ok(carry), Err)
    }
}

struct PreferredBreak {
    separator: Range<usize>,
    output_at: usize,
    sentence_end: bool,
}

impl PreferredBreak {
    fn move_suffix(
        &self,
        source: &str,
        margin: &WrapMargin<'_>,
        output: &mut String,
    ) -> (usize, usize) {
        // Move the already emitted start of the next sentence onto its continuation.
        let suffix = output.split_off(self.output_at + self.separator.len());
        output.truncate(self.output_at);
        push_wrap_break(
            output,
            &source[self.separator.clone()],
            margin.newline,
            margin.comment,
            margin.cjk_newlines && cjk_newline::tight(output, &suffix),
        );
        let indent_at = output.len();
        output.push_str(margin.prefix);
        output.push_str(&suffix);
        (
            margin.prefix_width + display_width(&suffix, margin.prefix_width, margin.tab_width),
            indent_at,
        )
    }
}

fn push_wrap_break(
    output: &mut String,
    separator: &str,
    newline: &str,
    comment: bool,
    tight: bool,
) {
    if comment {
        output.push_str(newline.trim_start_matches('%'));
    } else if separator.is_empty() {
        // A tight CJK or custom boundary must not introduce a TeX space.
        if !tight || newline.starts_with('%') {
            output.push('%');
        }
        output.push_str(newline.trim_start_matches('%'));
    } else {
        if newline.starts_with('%') || tight {
            output.push_str(separator);
            if !newline.starts_with('%') {
                output.push('%');
            }
        }
        output.push_str(newline);
    }
}

pub(crate) fn display_width(text: &str, start: usize, tab_width: usize) -> usize {
    use unicode_width::UnicodeWidthStr;

    if text.bytes().all(|byte| (32..127).contains(&byte)) {
        return text.len();
    }
    // A single non-ASCII scalar is already one extended grapheme cluster.
    if text
        .chars()
        .next()
        .is_some_and(|c| !c.is_ascii() && c.len_utf8() == text.len())
    {
        return UnicodeWidthStr::width(text);
    }
    let mut column = start;
    for grapheme in text.graphemes(true) {
        if grapheme == "\t" {
            column += tab_width - column % tab_width;
        } else {
            column += UnicodeWidthStr::width(grapheme);
        }
    }
    column - start
}

const fn is_cjk(character: char) -> bool {
    matches!(
        character as u32,
        0x2e80..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0x20000..=0x3134f
    ) || is_cjk_punctuation(character)
}

const fn is_cjk_punctuation(character: char) -> bool {
    matches!(
        character,
        '。' | '！'
            | '？'
            | '，'
            | '、'
            | '；'
            | '：'
            | '（'
            | '）'
            | '【'
            | '】'
            | '《'
            | '》'
            | '「'
            | '」'
            | '『'
            | '』'
    )
}

fn strict_nonstarter(c: char) -> bool {
    use unicode_linebreak::BreakClass as B;
    matches!(
        unicode_linebreak::break_property(c as u32),
        B::ConditionalJapaneseStarter
            | B::NonStarter
            | B::ClosePunctuation
            | B::CloseParenthesis
            | B::Exclamation
    ) || matches!(c, '，' | '：' | '；' | '”' | '’')
}

// Recognize closed ASCII boxes by matching the complete border and the
// vertical strokes underneath its corners. Surrounding comments remain prose.
fn comment_diagrams(source: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut offset = 0;
    let mut opening: Option<(usize, &str, bool)> = None;
    for line in source.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let content = line.trim_end_matches(['\r', '\n', ' ', '\t']);
        let Some((prefix, payload)) = content.split_once('%').filter(|(p, _)| p.trim().is_empty())
        else {
            opening = None;
            continue;
        };
        let payload = payload.trim_start_matches('%');
        let border = payload.contains("--")
            && payload.matches('+').count() >= 2
            && payload
                .bytes()
                .all(|b| matches!(b, b' ' | b'+' | b'-' | b'=' | b'\t'));
        if let Some((first, header, interior)) = &mut opening {
            if border && *header == content && *interior {
                ranges.push(*first..offset);
                opening = None;
                continue;
            }
            if !border
                && content.is_ascii()
                && header.starts_with(prefix)
                && header
                    .match_indices('+')
                    .all(|(at, _)| content.as_bytes().get(at) == Some(&b'|'))
            {
                *interior = true;
                continue;
            }
        }
        opening = border.then_some((start, content, false));
    }
    ranges
}

fn comment_prefix(body: &str) -> Option<usize> {
    if !body.starts_with('%') {
        return None;
    }
    let marks = body.bytes().take_while(|&byte| byte == b'%').count();
    let spaces = body[marks..].len() - body[marks..].trim_start_matches([' ', '\t']).len();
    Some(marks + spaces)
}

fn comment_list_marker(body: &str) -> Option<&str> {
    let digits = body.bytes().take_while(u8::is_ascii_digit).count();
    let end = match (digits, *body.as_bytes().get(digits)?) {
        (0, b'-' | b'*' | b'+') => 1,
        (1.., b'.' | b')') => digits + 1,
        _ => return None,
    };
    let content = body[end..].trim_start_matches([' ', '\t']);
    (!content.is_empty() && content.len() < body.len() - end)
        .then(|| &body[..body.len() - content.len()])
}

fn comment_item_continuation(prefix: &str, marker: &str, tab_width: usize) -> String {
    let width = display_width(marker, display_width(prefix, 0, tab_width), tab_width);
    format!("{prefix}{}", " ".repeat(width))
}

fn item_continuation(prefix: &str, marker: &str, tab_width: usize) -> String {
    format!(
        "{prefix}{}",
        " ".repeat(display_width(marker, 0, tab_width))
    )
}

fn item_body(body: &str, items: &[String]) -> Option<usize> {
    if !body.starts_with('\\') {
        return None;
    }
    let name_end = 1 + body[1..]
        .bytes()
        .take_while(u8::is_ascii_alphabetic)
        .count();
    if !items.iter().any(|item| item == &body[1..name_end]) {
        return None;
    }
    let mut end = name_end;
    if body.as_bytes().get(end) == Some(&b'*') {
        end += 1;
    }
    end += body[end..].len() - body[end..].trim_start_matches([' ', '\t']).len();
    if body.as_bytes().get(end) == Some(&b'[') {
        let close = balanced_end(body, end, b'[', b']', &[]);
        end = close?;
        end += body[end..].len() - body[end..].trim_start_matches([' ', '\t']).len();
    }
    (end < body.len()).then_some(end)
}

fn contains_definition(body: &str) -> bool {
    if !body.contains('\\') {
        return false;
    }
    [
        "\\def",
        "\\gdef",
        "\\edef",
        "\\xdef",
        "\\newcommand",
        "\\renewcommand",
        "\\providecommand",
        "\\newenvironment",
        "\\renewenvironment",
        "\\Declare",
        "\\let",
        "\\obeyspaces",
        "\\obeylines",
    ]
    .iter()
    .any(|command| body.contains(command))
}

pub(crate) fn allows_prose_start(body: &str, config: &CompiledText) -> Result<bool, String> {
    if !body.starts_with('\\') {
        return Ok(true);
    }
    let Some((name, _)) = crate::syntax::command_at(body, 0) else {
        return Ok(false);
    };
    let name = name.strip_suffix('*').unwrap_or(name);
    if builtin_prose_command(name) || config.prose_commands.contains(name) {
        return Ok(true);
    }
    config
        .block_begin
        .as_ref()
        .map(|pattern| pattern.find(body).map(|matched| matched.is_some()))
        .transpose()
        .map(|matched| matched.unwrap_or(false))
}

fn builtin_prose_command(name: &str) -> bool {
    matches!(
        name,
        "emph"
            | "textbf"
            | "textit"
            | "textsf"
            | "textrm"
            | "texttt"
            | "textsc"
            | "textnormal"
            | "textup"
            | "textsl"
            | "underline"
            | "mbox"
            | "fbox"
            | "textcolor"
            | "label"
            | "ref"
            | "eqref"
            | "pageref"
            | "autoref"
            | "cref"
            | "Cref"
            | "cite"
            | "citep"
            | "citet"
            | "parencite"
            | "textcite"
            | "autocite"
            | "footnote"
            | "url"
            | "path"
            | "href"
            | "hyperlink"
            | "hypertarget"
            | "SI"
            | "si"
            | "SIrange"
            | "SIlist"
            | "num"
            | "numrange"
            | "numlist"
            | "qty"
            | "qtyrange"
            | "qtylist"
            | "unit"
            | "LaTeX"
            | "LaTeXe"
            | "TeX"
            | "XeLaTeX"
            | "LuaLaTeX"
    )
}

fn is_non_prose_environment(name: &str, config: &CompiledConfig) -> bool {
    crate::packages::visual_languages::is_non_prose(name)
        || crate::packages::circuits_timing::is_non_prose(name)
        || crate::packages::tikz_diagrams::is_non_prose(name)
        || crate::tikz_scan::environment(name)
        || crate::packages::math::core_environment(name)
        || matches!(
            name.trim_end_matches('*'),
            "IPA"
                | "tabular"
                | "tabularx"
                | "tabularray"
                | "tblr"
                | "longtable"
                | "tabbing"
                | "tikzpicture"
                | "pgfpicture"
        )
        || config
            .config
            .alignment
            .environments
            .iter()
            .any(|environment| environment == name)
        || config.config.alignment.rules.contains_key(name)
}

fn containing(offset: usize, ranges: &[Range<usize>]) -> Option<&Range<usize>> {
    let index = ranges.partition_point(|range| range.end <= offset);
    ranges.get(index).filter(|range| range.start <= offset)
}

fn intersects(range: Range<usize>, ranges: &[Range<usize>]) -> bool {
    let index = ranges.partition_point(|candidate| candidate.end <= range.start);
    ranges
        .get(index)
        .is_some_and(|candidate| candidate.start < range.end)
}

fn has_comment(source: &str, range: Range<usize>, opaque: &[Range<usize>]) -> bool {
    comment_start(source, range, opaque).is_some()
}

pub(crate) fn comment_edits(
    source: &str,
    config: &CompiledConfig,
    parsing: &mut ParseContext<'_>,
    mut plan: RuleEdits,
) -> Result<RuleEdits, FormatError> {
    if !source.contains('%') {
        return Ok(plan);
    }
    let parsed = parsing.snapshot(source, true, false)?;
    let mut groups = Vec::new();
    for token in parsed.tokens.as_deref().expect("comment tokens") {
        if token.kind != crate::syntax::TokenKind::Comment {
            continue;
        }
        let marker = token.span.start;
        let line = source[..marker].rfind('\n').map_or(0, |at| at + 1);
        let next_line = source[marker..]
            .find('\n')
            .map_or(source.len(), |n| marker + n + 1);
        plan.reads.push(line.saturating_sub(1)..next_line);
        let prefix = &source[line..marker];
        let code = prefix.trim_end_matches([' ', '\t']);
        let gap = line + code.len()..marker;
        if code.is_empty()
            || gap.is_empty()
            || crate::syntax::is_escaped(source, gap.start)
            || crate::syntax::overlaps(&gap, &parsed.protected)
            || source[token.span.clone()]
                .trim_start_matches('%')
                .trim()
                .is_empty()
        {
            continue;
        }
        let indent = &code[..code.len() - code.trim_start_matches([' ', '\t']).len()];
        let projected = plan.edits.projected_span(source, line..gap.start);
        let width = display_width(&projected, 0, config.config.indent.width);
        groups.push((line, next_line, indent, gap, width));
    }
    collect_comment_edits(source, &groups, &mut plan.edits, &config.config.comments);
    Ok(plan)
}

pub(crate) fn align_comment_groups(
    config: &CompiledConfig,
    source: &str,
    groups: &[(usize, usize, &str, Range<usize>, usize)],
) -> Result<String, FormatError> {
    let mut edits = EditPlan::new();
    collect_comment_edits(source, groups, &mut edits, &config.config.comments);
    edits.apply_ordered(source)
}

fn collect_comment_edits(
    source: &str,
    groups: &[(usize, usize, &str, Range<usize>, usize)],
    edits: &mut EditPlan<'_>,
    options: &crate::config::CommentConfig,
) {
    for group in groups.chunk_by(|(_, next_line, indent, ..), (line, _, next_indent, ..)| {
        next_line == line && indent == next_indent
    }) {
        let column = options.alignment == crate::config::CommentAlignment::Column;
        if !column && group.len() < 2 {
            continue;
        }
        let target = if column {
            options.column - 1
        } else {
            group.iter().map(|row| row.4).max().unwrap_or(0) + 1
        };
        for (_, _, _, gap, width) in group {
            let pad = if column {
                target.saturating_sub(*width).max(options.minimum_gap)
            } else {
                target - width
            };
            if gap.len() != pad || source[gap.clone()].contains('\t') {
                edits.replace_from(EditOrigin::TrailingComment, gap.clone(), " ".repeat(pad));
            }
        }
    }
}

fn ends_control_word(text: &str) -> bool {
    let word_start = text.len()
        - text
            .trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '@')
            .len();
    if word_start == 0 {
        return false;
    }
    let prefix = &text[..text.len() - word_start];
    let slashes = prefix
        .bytes()
        .rev()
        .take_while(|byte| *byte == b'\\')
        .count();
    slashes % 2 == 1
}

const fn after_escaped_char(source: &str, backslash: usize) -> usize {
    let escaped_start = backslash + 1;
    source.ceil_char_boundary(escaped_start + 1)
}

fn comment_start(source: &str, range: Range<usize>, opaque: &[Range<usize>]) -> Option<usize> {
    if !source[range.clone()].contains('%') {
        return None;
    }
    let mut position = range.start;
    while position < range.end {
        if let Some(atom) = containing(position, opaque) {
            position = atom.end;
            continue;
        }
        match source.as_bytes()[position] {
            b'\\' => position = after_escaped_char(&source[..range.end], position),
            b'%' => return Some(position),
            _ => {
                position = memchr::memchr2(b'\\', b'%', &source.as_bytes()[position..range.end])
                    .map_or(range.end, |next| position + next);
            }
        }
    }
    None
}

fn balanced_end(
    source: &str,
    start: usize,
    open: u8,
    close: u8,
    protected: &[Range<usize>],
) -> Option<usize> {
    let mut depth = 1usize;
    let mut position = start + 1;
    while position < source.len() {
        if let Some(range) = containing(position, protected) {
            position = range.end;
            continue;
        }
        match source.as_bytes()[position] {
            b'\\' => position = after_escaped_char(source, position),
            b'%' => {
                position = source[position..]
                    .find('\n')
                    .map_or(source.len(), |offset| position + offset + 1);
            }
            b'{' if open == b'[' => {
                position = balanced_end(source, position, b'{', b'}', protected)?;
            }
            byte if byte == open => {
                depth += 1;
                position += 1;
            }
            byte if byte == close => {
                depth -= 1;
                position += 1;
                if depth == 0 {
                    return Some(position);
                }
            }
            _ => position = source.ceil_char_boundary(position + 1),
        }
    }
    None
}

fn math_end(source: &str, start: usize, delimiter: &str, protected: &[Range<usize>]) -> usize {
    let mut position = start;
    while position < source.len() {
        if let Some(range) = containing(position, protected) {
            position = range.end;
            continue;
        }
        if source[position..].starts_with(delimiter) {
            return position + delimiter.len();
        }
        match source.as_bytes()[position] {
            b'\\' => position = after_escaped_char(source, position),
            b'%' => {
                position = source[position..]
                    .find('\n')
                    .map_or(source.len(), |offset| position + offset + 1);
            }
            _ => position = source.ceil_char_boundary(position + 1),
        }
    }
    source.len()
}

fn add_inline_atoms_to_merged(
    source: &str,
    ranges: &mut Vec<Range<usize>>,
    config: &Config,
    declared_commands: &HashSet<String>,
    expose_text_arguments: bool,
) -> typography::Wrappers {
    let protected_count = ranges.len();
    let mut position = 0;
    let mut optional_argument = false;
    let mut commands = InlineCommands {
        config,
        declared_commands,
        expose_text_arguments,
        text_openings: HashSet::new(),
        wrappers: typography::Wrappers::default(),
    };
    while position < source.len() {
        let protected = &ranges[..protected_count];
        if let Some(range) = containing(position, protected) {
            position = range.end;
            optional_argument = false;
            continue;
        }
        let start = position;
        match source.as_bytes()[position] {
            b'%' => {
                position = source[position..]
                    .find('\n')
                    .map_or(source.len(), |offset| position + offset + 1);
            }
            b'\\'
                if source[position..].starts_with("\\(")
                    || source[position..].starts_with("\\[") =>
            {
                let close = if source.as_bytes()[position + 1] == b'(' {
                    "\\)"
                } else {
                    "\\]"
                };
                position = math_end(source, position + 2, close, protected);
                if close == "\\)" && source[start + 2..position].ends_with(close) {
                    commands.wrappers.record_math(start..position);
                }
                ranges.push(start..position);
                optional_argument = false;
            }
            b'\\' => {
                (position, optional_argument) =
                    commands.scan(source, start, protected_count, ranges);
            }
            b'{' if commands.text_openings.remove(&position) => {
                position += 1;
                optional_argument = false;
            }
            b'{' | b'[' if source.as_bytes()[position] == b'{' || optional_argument => {
                let open = source.as_bytes()[position];
                position = balanced_end(
                    source,
                    position,
                    open,
                    if open == b'{' { b'}' } else { b']' },
                    protected,
                )
                .unwrap_or(source.len());
                ranges.push(start..position);
            }
            b'[' => {
                position += 1;
                optional_argument = false;
            }
            b'$' => {
                let delimiter = if source[position..].starts_with("$$") {
                    "$$"
                } else {
                    "$"
                };
                position = math_end(source, position + delimiter.len(), delimiter, protected);
                if delimiter == "$" && source[start + 1..position].ends_with(delimiter) {
                    commands.wrappers.record_math(start..position);
                }
                ranges.push(start..position);
                optional_argument = false;
            }
            _ => {
                let end = position
                    + source.as_bytes()[position..]
                        .iter()
                        .position(|byte| matches!(byte, b'\\' | b'%' | b'{' | b'[' | b'$'))
                        .unwrap_or(source.len() - position);
                if !source[position..end]
                    .trim_matches([' ', '\t', '\r', '\n'])
                    .is_empty()
                {
                    optional_argument = false;
                }
                position = end;
            }
        }
    }
    crate::ranges::merge_ranges(ranges);
    commands.wrappers
}

struct InlineCommands<'a> {
    config: &'a Config,
    declared_commands: &'a HashSet<String>,
    expose_text_arguments: bool,
    text_openings: HashSet<usize>,
    wrappers: typography::Wrappers,
}

impl InlineCommands<'_> {
    fn scan(
        &mut self,
        source: &str,
        start: usize,
        protected_count: usize,
        ranges: &mut Vec<Range<usize>>,
    ) -> (usize, bool) {
        let Some((name, end)) = crate::syntax::command_at(source, start) else {
            return (start + 1, false);
        };
        let base = name.trim_end_matches('*');
        let builtin = !self.declared_commands.contains(base)
            && !self.config.syntax.commands.contains_key(base);
        if self.expose_text_arguments
            && self.config.whitespace.pangu
            && builtin
            && name == "href"
            && let Some((body, command_end)) = package_text::inline_link_body(source, start)
        {
            ranges.push(start..body.start);
            ranges.push(body.end..command_end);
            self.wrappers.record(start, &body);
            self.wrappers
                .record_edges(start, command_end, body.clone(), body.clone());
            return (body.start, false);
        }
        if self.expose_text_arguments
            && name == "ensuremath"
            && builtin
            && let Some(body) = typography_arguments(source, end, name, &ranges[..protected_count])
                .and_then(|bodies| bodies.first().cloned())
        {
            let command_end = body.end + 1;
            ranges.push(start..command_end);
            self.wrappers.record_math(start..command_end);
            return (command_end, false);
        }
        if self.expose_text_arguments
            && !self.declared_commands.contains(base)
            && !self.config.syntax.commands.contains_key(base)
            && let Some(bodies) = (if self.config.whitespace.pangu {
                typography_arguments
            } else {
                standard_arguments
            })(source, end, name, &ranges[..protected_count])
        {
            if self.config.whitespace.pangu
                && (crate::source_model::printed_command(base) || base == "underline")
            {
                self.wrappers.record(start, &bodies[0]);
            }
            if self.config.whitespace.pangu
                && (crate::source_model::printed_command(base)
                    || matches!(base, "underline" | "textcolor"))
                && let (Some(first), Some(last)) = (bodies.first(), bodies.last())
            {
                self.wrappers
                    .record_edges(start, last.end + 1, first.clone(), last.clone());
            }
            let mut prefix = start;
            for body in &bodies {
                ranges.push(prefix..body.start);
                if prefix != start {
                    self.text_openings.insert(body.start - 1);
                }
                prefix = body.end;
            }
            return (bodies[0].start, false);
        }
        if name
            .chars()
            .next()
            .is_some_and(|symbol| symbol.is_ascii_alphabetic() || "@_:".contains(symbol))
        {
            let optional = self
                .config
                .syntax
                .commands
                .get(base)
                .or_else(|| {
                    crate::packages::commands::builtin_command_rule(name)
                        .filter(|_| !self.declared_commands.contains(base))
                })
                .is_none_or(|rule| rule.optional_arguments);
            (end, optional)
        } else {
            ranges.push(start..end);
            (end, false)
        }
    }
}
