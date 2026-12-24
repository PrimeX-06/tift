//! TeX tokenization, protected source ranges and structural blocks for layout.

pub(crate) mod arguments;
mod context_verbatim;
mod declarations;
mod passive_runs;
mod protection_branch;
mod protection_checkpoint;
mod protection_tape;
#[doc(hidden)]
pub use protection_tape::ProtectionTape;
pub(crate) mod recovery;
pub(crate) mod xparse;
pub use declarations::{
    DeclarationIndex, infer_declaration_config, infer_declaration_config_indexed,
    infer_declaration_config_with_continuation, infer_declaration_config_with_reuse,
};
mod conditions;
use conditions::{
    ActiveCondition, ConditionalBindings, ConditionalMeaning, dead_branch_needs_protection,
    inactive_branch_marker, literal_case_number, literal_integer, literal_numeric_condition,
    numeric_test_end,
};
use protection_branch::EnvironmentBranch;
use protection_tape::{EnvironmentReader, EnvironmentReaders};

pub(crate) use crate::block_storage::SharedBlock;
use crate::block_storage::{BlockName, NamePool, NameStore, OwnedNames, StructuralBlock};
use crate::config::SyntaxConfig;
use crate::lexical_index::{RawTokenStream, SourceTokenKind, SourceTokens};
use crate::semantic_index::PositionMap;
use crate::source_document::SourceDocument;
use crate::{Config, FormatError};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ops::ControlFlow::{self, Break, Continue};
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug)]
pub(crate) enum CompiledRegex {
    Fast(Arc<regex::Regex>),
    Backtrack(Arc<fancy_regex::Regex>),
}

/// Compiled command, environment, conditional, item and special-delimiter matchers.
#[derive(Debug)]
pub struct CompiledSyntax {
    pub(crate) command: Option<Arc<CompiledRegex>>,
    pub(crate) environment: Option<Arc<CompiledRegex>>,
    pub(crate) condition: Option<Arc<CompiledRegex>>,
    pub(crate) item: Option<Arc<CompiledRegex>>,
    pub(crate) between: Option<Arc<CompiledRegex>>,
    specials: Vec<(Matcher, Matcher, Vec<Matcher>)>,
}

#[derive(Debug)]
enum Matcher {
    Literal(String),
    Regex(Arc<CompiledRegex>),
}

static REGEX_CACHE: OnceLock<Mutex<HashMap<String, Arc<CompiledRegex>>>> = OnceLock::new();

fn compile_regex(pattern: &str) -> Result<Arc<CompiledRegex>, String> {
    if let Ok(regex) = regex::Regex::new(pattern) {
        return Ok(Arc::new(CompiledRegex::Fast(Arc::new(regex))));
    }
    fancy_regex::RegexBuilder::new(pattern)
        .backtrack_limit(1_000_000)
        .build()
        .map(|re| Arc::new(CompiledRegex::Backtrack(Arc::new(re))))
        .map_err(|e| e.to_string())
}

fn cached_regex(pattern: &str, enabled: bool) -> Result<Arc<CompiledRegex>, String> {
    if !enabled {
        return compile_regex(pattern);
    }
    let cache = REGEX_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(entries) = cache.lock()
        && let Some(regex) = entries.get(pattern)
    {
        return Ok(Arc::clone(regex));
    }
    let regex = compile_regex(pattern)?;
    if let Ok(mut entries) = cache.lock() {
        if let Some(existing) = entries.get(pattern) {
            return Ok(Arc::clone(existing));
        }
        if entries.len() >= 256 {
            entries.clear();
        }
        entries.insert(pattern.into(), Arc::clone(&regex));
    }
    Ok(regex)
}

/// Compiles the configured syntax patterns using the shared regex cache.
///
/// # Errors
/// Returns a pattern or delimiter error as described in [`compile_with_cache`].
pub fn compile(config: &SyntaxConfig) -> Result<CompiledSyntax, String> {
    compile_with_cache(config, true)
}

/// Compiles syntax patterns, optionally reusing previously compiled regexes.
///
/// # Errors
/// Returns an error for invalid patterns, missing special-rule names or delimiters,
/// a special regex matching the empty input, or a middle delimiter equal to an endpoint.
pub fn compile_with_cache(config: &SyntaxConfig, enabled: bool) -> Result<CompiledSyntax, String> {
    let optional = |s: &Option<String>| {
        s.as_deref()
            .map(|pattern| cached_regex(pattern, enabled))
            .transpose()
    };
    let mut specials = Vec::new();
    for rule in &config.special {
        if rule.name.is_empty() || rule.begin.is_empty() || rule.end.is_empty() {
            return Err("special rules require nonempty name, begin and end".into());
        }
        let make = |pattern: &str| -> Result<Matcher, String> {
            if rule.regex {
                let regex = cached_regex(pattern, enabled)?;
                let zero_width = match regex.as_ref() {
                    CompiledRegex::Fast(re) => re.find("").is_some(),
                    CompiledRegex::Backtrack(re) => {
                        re.find("").map_err(|e| e.to_string())?.is_some()
                    }
                };
                if zero_width {
                    return Err("special delimiters must consume characters".into());
                }
                Ok(Matcher::Regex(regex))
            } else {
                Ok(Matcher::Literal(pattern.into()))
            }
        };
        if rule
            .middle
            .iter()
            .any(|pattern| pattern.is_empty() || pattern == &rule.begin || pattern == &rule.end)
        {
            return Err(
                "special middle delimiters must be nonempty and differ from begin and end".into(),
            );
        }
        let mut middle = Vec::new();
        for pattern in &rule.middle {
            middle.push(make(pattern)?);
        }
        specials.push((make(&rule.begin)?, make(&rule.end)?, middle));
    }
    Ok(CompiledSyntax {
        command: optional(&config.command_pattern)?,
        environment: optional(&config.environment_pattern)?,
        condition: optional(&config.condition_pattern)?,
        item: optional(&config.item_pattern)?,
        between: optional(&config.argument_between)?,
        specials,
    })
}

impl Matcher {
    fn matches(&self, source: &str) -> Result<Vec<Range<usize>>, FormatError> {
        match self {
            Self::Literal(s) => Ok(source
                .match_indices(s)
                .map(|(start, text)| start..start + text.len())
                .collect()),
            Self::Regex(re) => match re.as_ref() {
                CompiledRegex::Fast(regex) => regex
                    .find_iter(source)
                    .map(|matched| {
                        if matched.is_empty() {
                            return Err(FormatError::Syntax("zero-width special delimiter".into()));
                        }
                        Ok(matched.range())
                    })
                    .collect(),
                CompiledRegex::Backtrack(regex) => regex
                    .find_iter(source)
                    .map(|matched| {
                        let matched = matched.map_err(|e| FormatError::Syntax(e.to_string()))?;
                        if matched.start() == matched.end() {
                            return Err(FormatError::Syntax("zero-width special delimiter".into()));
                        }
                        Ok(matched.start()..matched.end())
                    })
                    .collect(),
            },
        }
    }
}

#[derive(Default)]
struct SpecialMatches {
    begin: Vec<Range<usize>>,
    end: Vec<Range<usize>>,
    middle: Vec<Range<usize>>,
}
fn at_match(ranges: &[Range<usize>], pos: usize) -> Option<usize> {
    ranges
        .binary_search_by_key(&pos, |r| r.start)
        .ok()
        .map(|i| ranges[i].end)
}
fn next_match(ranges: &[Range<usize>], pos: usize) -> Option<&Range<usize>> {
    ranges.get(ranges.partition_point(|r| r.start < pos))
}
fn special_matches(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
    protected_only: bool,
) -> Result<Vec<SpecialMatches>, FormatError> {
    compiled
        .specials
        .iter()
        .enumerate()
        .map(|(i, (begin, end, middle))| {
            if config.syntax.special[i].verbatim != protected_only {
                return Ok(SpecialMatches::default());
            }
            let mut middle_ranges = Vec::new();
            for matcher in middle {
                middle_ranges.extend(matcher.matches(source)?);
            }
            middle_ranges.sort_by_key(|range| (range.start, std::cmp::Reverse(range.end)));
            middle_ranges.dedup_by_key(|range| range.start);
            Ok(SpecialMatches {
                begin: begin.matches(source)?,
                end: end.matches(source)?,
                middle: middle_ranges,
            })
        })
        .collect()
}

fn special_match_starts(matches: &[SpecialMatches]) -> Vec<usize> {
    let mut starts = matches
        .iter()
        .flat_map(|matched| [&matched.begin, &matched.middle, &matched.end])
        .flat_map(|ranges| ranges.iter().map(|range| range.start))
        .collect::<Vec<_>>();
    starts.sort_unstable();
    starts.dedup();
    starts
}

/// Tests a byte offset against sorted, non-overlapping protected ranges.
#[must_use]
pub fn is_protected(offset: usize, ranges: &[Range<usize>]) -> bool {
    let index = ranges.partition_point(|range| range.end <= offset);
    ranges.get(index).is_some_and(|range| range.start <= offset)
}

/// Tests a nonempty span against sorted, non-overlapping protected ranges.
#[must_use]
pub fn overlaps(range: &Range<usize>, ranges: &[Range<usize>]) -> bool {
    let index = ranges.partition_point(|r| r.end <= range.start);
    ranges.get(index).is_some_and(|r| r.start < range.end)
}

/// Returns whether an odd number of backslashes immediately precedes `offset`.
///
/// # Panics
/// Panics if `offset` exceeds the byte length of `source`.
#[must_use]
pub const fn is_escaped(source: &str, offset: usize) -> bool {
    let bytes = source.as_bytes();
    let mut count = 0;
    let mut pos = offset;
    while pos > 0 && bytes[pos - 1] == b'\\' {
        count += 1;
        pos -= 1;
    }
    count % 2 == 1
}

/// Reads a control sequence at a backslash, returning its name and exclusive byte end.
#[must_use]
pub fn command_at(source: &str, start: usize) -> Option<(&str, usize)> {
    if source.as_bytes().get(start) != Some(&b'\\') {
        return None;
    }
    control_after_escape(source, start + 1)
}

#[inline]
pub(crate) fn unstarred(mut name: &str) -> &str {
    while let Some(base) = name.strip_suffix('*') {
        name = base;
    }
    name
}

pub(crate) fn expansion_precedes(source: &str, start: usize) -> bool {
    let prefix = source[..start].trim_end_matches(char::is_whitespace);
    prefix
        .rfind('\\')
        .and_then(|at| command_at(prefix, at))
        .is_some_and(|(name, end)| {
            end == prefix.len() && matches!(name, "expandafter" | "exp_after:wN")
        })
}

fn control_after_escape(source: &str, name_start: usize) -> Option<(&str, usize)> {
    let bytes = source.as_bytes();
    let mut end = name_start;
    while let Some(&byte) = bytes.get(end) {
        if byte.is_ascii_alphabetic() || matches!(byte, b'@' | b'_' | b':') {
            end += 1;
        } else if !byte.is_ascii() {
            let ch = source[end..].chars().next()?;
            if !ch.is_alphabetic() {
                break;
            }
            end += ch.len_utf8();
        } else {
            break;
        }
    }
    if end == name_start {
        end += source[name_start..].chars().next()?.len_utf8();
    } else if bytes.get(end) == Some(&b'*') {
        end += 1;
    }
    Some((&source[name_start..end], end))
}

fn skip_space(source: &str, mut pos: usize) -> usize {
    while let Some(&byte) = source.as_bytes().get(pos) {
        if byte.is_ascii_whitespace() || byte == b'\x0b' {
            pos += 1;
        } else if !byte.is_ascii() {
            let character = source[pos..].chars().next().expect("UTF-8 boundary");
            if !character.is_whitespace() {
                break;
            }
            pos += character.len_utf8();
        } else {
            break;
        }
    }
    pos
}

fn skip_trivia(source: &str, mut pos: usize) -> usize {
    loop {
        pos = skip_space(source, pos);
        if source.as_bytes().get(pos) != Some(&b'%') {
            return pos;
        }
        pos = line_end(source, pos);
    }
}

// These kernel commands take a test token before their two branch arguments.
// A bracket, math shift or conditional control sequence in that position is
// data, so it must not open a structural block in either scanner.
fn next_character_test_end(source: &str, name: &str, end: usize) -> Option<usize> {
    if !matches!(unstarred(name), "@ifnextchar" | "kernel@ifnextchar") {
        return None;
    }
    // command_at includes a trailing star; here that star already is the test.
    if name.ends_with('*') {
        return Some(end);
    }
    let start = skip_trivia(source, end);
    match source.as_bytes().get(start)? {
        b'{' => balanced_end(source, start, b'{', b'}'),
        b'\\' => {
            let (token, mut finish) = command_at(source, start)?;
            // A star after a control word is a separate TeX token.
            if token.len() > 1 && token.ends_with('*') {
                finish -= 1;
            }
            Some(finish)
        }
        _ => Some(start + source[start..].chars().next()?.len_utf8()),
    }
}

// These primitives read one TeX token as data. In particular, \string{ does
// not start a group. A trailing star belongs to that token, not the primitive.
pub(crate) fn primitive_data_end(source: &str, name: &str, end: usize) -> Option<usize> {
    let base = unstarred(name);
    if matches!(base, "plIncludeInRelease" | "IncludeInRelease") {
        return arguments::signature_end(source, end, "momm");
    }
    if matches!(base, "sseq@checkdef" | "sseq@checkprotecteddef") {
        let target = tex_token_end(source, end)?;
        let body = parameter_text_end(source, target)?;
        return balanced_end(source, body, b'{', b'}');
    }
    if let Some(argument) = crate::expl3_semantics::stored_arguments(source, base, end) {
        return Some(argument.end);
    }
    if let Some(finish) = crate::expl3_semantics::generation_data_end(source, base, end) {
        return Some(finish);
    }
    if base == "use:c" {
        return constructed_factory_end(source, end);
    }
    if base == "MakeSetupCommand" {
        return delayed_data_end(source, base, end);
    }
    if base == "begingroup" {
        return expanded_group_call_end(source, end);
    }
    // Expansion suppression and token comparisons read tokens as data. A
    // literal \verb, conditional or incomplete command in these operands
    // must not invoke its ordinary reader.
    if matches!(base, "exp_not:n" | "tl_to_str:n") {
        return balanced_end(source, skip_trivia(source, end), b'{', b'}');
    }
    if base.starts_with("tl_if_")
        && let Some((family, signature)) = base.split_once(':')
        && matches!(family, "tl_if_in" | "tl_if_eq")
        && let Some(prefix) = signature
            .strip_suffix("TF")
            .or_else(|| signature.strip_suffix('T'))
            .or_else(|| signature.strip_suffix('F'))
        && prefix.len() == 2
        && let Some(call) =
            crate::code_layout::expl3::parse_call(source, &format!("{family}:{prefix}"), end)
    {
        return Some(call.end);
    }
    if base.starts_with("exp_args:N")
        && let Some(call) = crate::code_layout::expl3::parse_call(source, base, end)
        && let Some((target, _)) = command_at(source, call.arguments.first()?.range.start)
        && crate::expl3_semantics::definition_variant(target)
            .is_some_and(|variant| variant.contains('p'))
    {
        // The expansion wrapper supplies the definition's input. Its target
        // need not have parameter text or a replacement group in the source.
        return Some(call.end);
    }
    if matches!(base, "halign" | "valign" | "ialign" | "oalign" | "ooalign") {
        let mut start = skip_trivia(source, end);
        if source[start..].starts_with("to") || source[start..].starts_with("spread") {
            while source.as_bytes().get(start) != Some(&b'{') {
                match source.as_bytes().get(start)? {
                    b'%' => start = line_end(source, start),
                    b'\\' => start = command_at(source, start)?.1,
                    _ => start += source[start..].chars().next()?.len_utf8(),
                }
            }
        }
        return balanced_end(source, start, b'{', b'}');
    }
    if matches!(
        base,
        "char" | "mathchar" | "number" | "romannumeral" | "numexpr" | "xspcode" | "inhibitxspcode"
    ) {
        return literal_integer(source, end).map(|(_, finish)| finish);
    }
    if let Some(start) = token_list_start(source, base, end) {
        return balanced_end(source, start, b'{', b'}');
    }
    if !matches!(
        base,
        "string" | "meaning" | "show" | "noexpand" | "token_to_str:N"
    ) {
        return None;
    }
    let start = if name.ends_with('*') {
        end - 1
    } else {
        skip_trivia(source, end)
    };
    if source.as_bytes().get(start) == Some(&b'\\') {
        let (token, finish) = command_at(source, start)?;
        Some(if token.len() > 1 && token.ends_with('*') {
            finish - 1
        } else {
            finish
        })
    } else if base != "noexpand" {
        Some(start + source[start..].chars().next()?.len_utf8())
    } else {
        None
    }
}

fn constructed_factory_end(source: &str, end: usize) -> Option<usize> {
    let start = skip_trivia(source, end);
    if let Some(finish) = balanced_end(source, start, b'{', b'}') {
        let factory = source[start + 1..finish - 1]
            .split_whitespace()
            .collect::<String>();
        if matches!(
            factory.as_str(),
            "#1DocumentEnvironment" | "#1DocumentCommand"
        ) {
            return arguments::signature_end(
                source,
                finish,
                if factory.ends_with("Environment") {
                    "mmmm"
                } else {
                    "mmm"
                },
            );
        }
    }
    None
}

fn token_list_start(source: &str, base: &str, end: usize) -> Option<usize> {
    match base {
        "message" | "errmessage" | "special" | "mark" | "unexpanded" | "expanded" => {
            Some(skip_trivia(source, end))
        }
        "write" | "marks" => {
            literal_integer(source, end).map(|(_, after)| skip_trivia(source, after))
        }
        "toks" => literal_integer(source, end).map(|(_, after)| {
            let next = skip_trivia(source, after);
            skip_trivia(
                source,
                next + usize::from(source.as_bytes().get(next) == Some(&b'=')),
            )
        }),
        "everyjob" | "everypar" | "everymath" | "everydisplay" | "everyhbox" | "everyvbox"
        | "everycr" | "everyeof" | "output" | "errhelp" => {
            let start = skip_trivia(source, end);
            Some(skip_trivia(
                source,
                start + usize::from(source.as_bytes().get(start) == Some(&b'=')),
            ))
        }
        _ => None,
    }
}

fn expanded_group_call_end(source: &str, end: usize) -> Option<usize> {
    // Common expansion idiom: the generated replacement closes the local
    // group before executing its expanded payload. Keep the unit intact.
    let mut start = skip_trivia(source, end);
    while let Some(("catcode", after)) = command_at(source, start) {
        let Some((character, code, finish)) = literal_catcode_assignment(source, after, true)
        else {
            break;
        };
        if matches!(character, 37 | 92 | 123 | 125) || matches!(code, 0 | 1 | 2 | 14) {
            break;
        }
        start = skip_trivia(source, finish);
    }
    if let Some((kind @ ("def" | "edef" | "xdef"), after)) = command_at(source, start)
        && let Some((target, after_target)) = command_at(source, skip_trivia(source, after))
        && let Some(body) = parameter_text_end(source, after_target)
        && let Some(finish) = balanced_end(source, body, b'{', b'}')
        && let Some(("endgroup", payload)) = command_at(source, skip_trivia(source, body + 1))
        && let Some((called, after_call)) = command_at(source, skip_trivia(source, finish))
        && target == called
    {
        let parameters = source[after_target..body].trim();
        if parameters.is_empty() {
            return Some(after_call);
        }
        // An expanded identity macro replays its delimited argument with
        // the delimiter converted to a character by \string.
        if kind != "def"
            && let Some(delimiter) = parameters.strip_prefix("#1")
            && delimiter.len() == 1
            && delimiter.as_bytes()[0].is_ascii_alphabetic()
            && let Some(rest) = source[payload..finish - 1].trim().strip_prefix("#1")
            && let rest = rest.trim_start()
            && let Some(("string", end)) = command_at(rest, 0)
            && rest[end..].trim() == delimiter
            && xparse::until_end(source, after_call, source.len(), delimiter).is_some()
        {
            return Some(after_call);
        }
    }
    None
}

fn tex_token_end(source: &str, start: usize) -> Option<usize> {
    let start = skip_trivia(source, start);
    if source.as_bytes().get(start) == Some(&b'\\') {
        let (name, end) = command_at(source, start)?;
        Some(if name.len() > 1 && name.ends_with('*') {
            end - 1
        } else {
            end
        })
    } else {
        Some(start + source[start..].chars().next()?.len_utf8())
    }
}

/// Backtick control-symbol operands are character data, including math
/// delimiters.
fn character_code_end(source: &str, start: usize) -> Option<usize> {
    if source.as_bytes().get(start) != Some(&b'`')
        || source.as_bytes().get(start + 1) != Some(&b'\\')
    {
        return None;
    }
    let (name, end) = command_at(source, start + 1)?;
    (name.chars().count() == 1).then_some(end)
}

fn follows_numeric_operator(source: &str, mut end: usize) -> bool {
    loop {
        let prefix = source[..end].trim_end_matches([' ', '\t', '\r', '\n']);
        let mut cursor = prefix.rfind('\n').map_or(0, |position| position + 1);
        while cursor < prefix.len() {
            if prefix.as_bytes()[cursor] == b'%' {
                break;
            }
            cursor = command_at(prefix, cursor).map_or_else(
                || {
                    cursor
                        + prefix[cursor..]
                            .chars()
                            .next()
                            .expect("source character")
                            .len_utf8()
                },
                |(_, finish)| finish,
            );
        }
        if cursor == prefix.len() {
            return prefix.ends_with(['=', '<', '>', '+', '-']);
        }
        end = cursor;
    }
}

fn has_single_expandafter_prefix(source: &str, command_end: usize, command: &str) -> bool {
    let Some(raw_command) = source[..command_end].strip_suffix(command) else {
        return false;
    };
    let Some(prefix) = raw_command.strip_suffix('\\') else {
        return false;
    };
    let prefix = prefix.trim_end_matches([' ', '\t', '\r', '\n']);
    let Some(before) = prefix.strip_suffix("\\expandafter") else {
        return false;
    };
    // A commented or escaped control sequence cannot expand the operand.
    let line_start = before.rfind('\n').map_or(0, |position| position + 1);
    !is_escaped(source, before.len())
        && !before[line_start..]
            .match_indices('%')
            .any(|(offset, _)| !is_escaped(source, line_start + offset))
        && !before
            .trim_end_matches([' ', '\t', '\r', '\n'])
            .ends_with("\\expandafter")
}

pub(crate) fn dimension_operand_end(source: &str, start: usize) -> Option<usize> {
    let end = conditions::numeric_operand_end(source, start, true)?;
    Some(end - usize::from(source[..end].ends_with('*')))
}

fn primitive_test_end(source: &str, name: &str, end: usize) -> Option<usize> {
    if !name.starts_with("if") {
        return None;
    }
    let base = name.trim_end_matches('*');
    let start = if name.ends_with('*') { end - 1 } else { end };
    match base {
        "if_true:"
        | "if_false:"
        | "if_inner:"
        | "if_mode_horizontal:"
        | "if_mode_inner:"
        | "if_mode_math:"
        | "if_mode_vertical:" => Some(start),
        "if_bool:N" | "if_box_empty:N" | "if_eof:w" | "if_hbox:N" | "if_vbox:N"
        | "if_cs_exist:N" | "ifdefined" | "ifprimitive" => tex_token_end(source, start),
        "if:w" | "if_catcode:w" | "if_charcode:w" | "if_meaning:w" => {
            tex_token_end(source, tex_token_end(source, start)?)
        }
        "if_case:w" => literal_integer(source, start).map(|(_, finish)| finish),
        "if_cs_exist:w" => constructed_csname_body(source, start).map(|(_, finish)| finish),
        "if_dim:w" => conditions::numeric_test_end(source, "ifdim", start),
        "if_int_compare:w" => conditions::numeric_test_end(source, "ifnum", start),
        "if_int_odd:w" | "if_predicate:w" => conditions::numeric_test_end(source, "ifodd", start),
        "ifcase" => literal_integer(source, start)
            .filter(|(_, finish)| source[start..*finish].contains('`'))
            .map(|(_, finish)| finish),
        "ifx" => {
            let operand_start = skip_trivia(source, start);
            // \expandafter\ifx\csname...\endcsname compares one constructed
            // control sequence and one unexpanded token.
            let first_end = if source[operand_start..].starts_with("\\csname")
                && has_single_expandafter_prefix(source, start, base)
            {
                literal_csname(source, operand_start).map(|(_, finish)| finish)
            } else {
                None
            };
            tex_token_end(source, first_end.or_else(|| tex_token_end(source, start))?)
        }
        "if" | "ifcat" => {
            // Expanded operands require macro execution to determine. Direct
            // character operands can be read precisely without expansion.
            let first = skip_trivia(source, start);
            if source.as_bytes().get(first) == Some(&b'\\') {
                return None;
            }
            let next = tex_token_end(source, first)?;
            let second = skip_trivia(source, next);
            (source.as_bytes().get(second) != Some(&b'\\'))
                .then(|| tex_token_end(source, second))
                .flatten()
        }
        "ifcsname" => constructed_csname_body(source, start).map(|(_, finish)| finish),
        "ifnum" | "ifdim" | "ifabsnum" | "ifabsdim" | "ifpdfabsnum" | "ifpdfabsdim" | "ifodd" => {
            numeric_test_end(source, base, start)
        }
        _ => None,
    }
}

/// The structural and semantic readers consume identical conditional operands.
pub(crate) fn test_operand_end(source: &str, name: &str, end: usize) -> Option<usize> {
    primitive_test_end(source, name, end).or_else(|| next_character_test_end(source, name, end))
}

/// Delayed replacement text and literal arguments do not execute while their
/// enclosing declaration is read. Reuse the grammar used by protection
/// analysis.
pub(crate) fn delayed_data_end(source: &str, name: &str, end: usize) -> Option<usize> {
    if matches!(
        name.trim_end_matches('*'),
        "newcommand" | "renewcommand" | "providecommand"
    ) && let Some(finish) = constructed_definition_end(source, end)
    {
        return Some(finish);
    }
    if name == "MakeSetupCommand" {
        return arguments::signature_end(source, end, "mmoom");
    }
    if matches!(name, "dofor" | "dofornoempty") {
        let list_end = balanced_end(source, skip_trivia(source, end), b'{', b'}')?;
        let body = parameter_text_end(source, skip_trivia(source, list_end))?;
        let body_end = balanced_end(source, body, b'{', b'}')?;
        return balanced_end(source, skip_trivia(source, body_end), b'{', b'}');
    }
    if let Some(body) = crate::expl3_semantics::definition_body(source, name, end) {
        return Some(body.end);
    }
    if latex_macro_definition(name)
        || matches!(name.trim_end_matches('*'), "def" | "gdef" | "edef" | "xdef")
    {
        macro_body(source, name, end).map(|range| range.end)
    } else if crate::packages::code::INLINE_CODE_COMMANDS.contains(&name.trim_end_matches('*'))
        || crate::packages::code_environments::INLINE_VERBATIM_COMMANDS
            .contains(&name.trim_end_matches('*'))
    {
        inline_end(source, name, end)
    } else {
        primitive_literal_argument_end(source, name, end)
    }
}

pub(crate) fn let_declaration_end(source: &str, name: &str, end: usize) -> Option<usize> {
    let name = conditions::canonical_condition_control(name);
    if let Some((_, _, finish, _)) = command_copy(source, name, end) {
        return Some(finish);
    }
    if name.starts_with("cs_")
        && let Some((family, signature)) = name.split_once(':')
        && matches!(family, "cs_new_eq" | "cs_set_eq" | "cs_gset_eq")
        && matches!(signature, "NN" | "Nc" | "cN" | "cc")
    {
        return arguments::signature_end(source, end, "mm");
    }
    if matches!(
        name,
        "NewCommandCopy" | "RenewCommandCopy" | "DeclareCommandCopy"
    ) {
        // Altered letter catcodes can extend a control sequence beyond the
        // ordinary name grammar. Its braced operands still have a known extent.
        let mut cursor = end;
        for _ in 0..2 {
            cursor = skip_trivia(source, cursor);
            cursor = if command_at(source, cursor).is_some_and(|(name, _)| name == "csname") {
                constructed_operand_end(source, cursor)?
            } else if source.as_bytes().get(cursor) == Some(&b'{') {
                balanced_end(source, cursor, b'{', b'}')?
            } else {
                tex_token_end(source, cursor)?
            };
        }
        return Some(cursor);
    }
    if !matches!(name, "let" | "futurelet") {
        return None;
    }
    let target_start = skip_trivia(source, end);
    let target = if command_at(source, target_start).is_some_and(|(name, _)| name == "csname") {
        constructed_operand_end(source, target_start)?
    } else {
        tex_token_end(source, target_start)?
    };
    let mut operand = skip_trivia(source, target);
    if name == "futurelet" {
        // Its two lookahead tokens return to the input stream for execution.
        return Some(target);
    }
    if source.as_bytes().get(operand) == Some(&b'=') {
        operand += 1;
        // TeX skips one optional space after the optional equals sign.
        if source.as_bytes().get(operand) == Some(&b' ') {
            operand += 1;
        }
    }
    if command_at(source, operand).is_some_and(|(name, _)| name == "csname") {
        constructed_operand_end(source, operand)
    } else {
        tex_token_end(source, operand)
    }
}

fn constructed_definition_end(source: &str, mut cursor: usize) -> Option<usize> {
    cursor = skip_trivia(source, cursor);
    if let Some((name, end)) = command_at(source, cursor)
        && name.trim_end_matches('*') == "expandafter"
    {
        cursor = skip_trivia(source, end);
    }
    if source.as_bytes().get(cursor) == Some(&b'*') {
        cursor = skip_trivia(source, cursor + 1);
    }
    let ("csname", after) = command_at(source, cursor)? else {
        return None;
    };
    cursor = after;
    while cursor < source.len() {
        cursor = skip_trivia(source, cursor);
        if let Some((name, end)) = command_at(source, cursor) {
            if name == "IfNoValueTF" {
                let args = crate::layout::signature_argument_ranges(
                    source,
                    end..source.len(),
                    "mmm".bytes(),
                );
                if args.len() != 3 || args.iter().any(|arg| source.as_bytes()[arg.start] != b'{') {
                    return None;
                }
                for branch in &args[1..] {
                    let start = skip_trivia(source, branch.start + 1);
                    let ("endcsname", mut end) = command_at(source, start)? else {
                        return None;
                    };
                    end = skip_trivia(source, end);
                    while source.as_bytes().get(end) == Some(&b'[') {
                        end = skip_trivia(source, balanced_end(source, end, b'[', b']')?);
                    }
                    if end != branch.end - 1 {
                        return None;
                    }
                }
                let default_branch = args.last()?;
                return balanced_end(source, skip_trivia(source, default_branch.end), b'{', b'}');
            }
            if name == "endcsname" {
                return None;
            }
            cursor = end;
        } else {
            if matches!(source.as_bytes()[cursor], b'{' | b'}') {
                return None;
            }
            cursor += source[cursor..].chars().next()?.len_utf8();
        }
    }
    None
}

/// Read control-sequence copies without interpreting either operand as code.
/// Constructed names are resolved only when their spelling is literal.
pub(crate) fn command_copy<'a>(
    source: &'a str,
    name: &str,
    end: usize,
) -> Option<(&'a str, &'a str, usize, bool)> {
    let (signature, global) = match name {
        "NewCommandCopy" | "RenewCommandCopy" | "DeclareCommandCopy" => ("NN", false),
        _ if name.starts_with("cs_") => {
            let (family, signature) = name.split_once(':')?;
            if !matches!(family, "cs_new_eq" | "cs_set_eq" | "cs_gset_eq")
                || !matches!(signature, "NN" | "Nc" | "cN" | "cc")
            {
                return None;
            }
            (signature, family == "cs_gset_eq")
        }
        _ => return None,
    };
    let mut cursor = end;
    let mut operand = |kind| {
        cursor = skip_trivia(source, cursor);
        if source.as_bytes().get(cursor) == Some(&b'{') {
            let finish = balanced_end(source, cursor, b'{', b'}')?;
            let text = source[cursor + 1..finish - 1].trim();
            let value = if kind == b'c' {
                (!text.is_empty() && !text.contains(['\\', '#', '{', '}', '%'])).then_some(text)?
            } else {
                let (value, finish) = command_at(text, 0)?;
                (finish == text.len()).then_some(value)?
            };
            cursor = finish;
            Some(value)
        } else if kind == b'N' {
            let (value, finish) = command_at(source, cursor)?;
            if value == "csname" {
                return None;
            }
            cursor = finish;
            Some(value)
        } else {
            None
        }
    };
    let target = operand(signature.as_bytes()[0])?;
    let value = operand(signature.as_bytes()[1])?;
    Some((target, value, cursor, global))
}

fn primitive_literal_argument_end(source: &str, name: &str, end: usize) -> Option<usize> {
    if !matches!(name, "detokenize" | "showtokens") {
        return None;
    }
    balanced_end(source, skip_trivia(source, end), b'{', b'}')
}

fn definition_header_end(source: &str, name: &str, end: usize) -> Option<usize> {
    definition_header_with_body(source, name, end, || macro_body(source, name, end))
}

fn definition_header_with_body(
    source: &str,
    name: &str,
    end: usize,
    body: impl FnOnce() -> Option<Range<usize>>,
) -> Option<usize> {
    if let Some(body) = crate::expl3_semantics::definition_body(source, name, end) {
        return Some(body.start);
    }
    (latex_macro_definition(name) || matches!(name, "def" | "gdef" | "edef" | "xdef"))
        .then(body)
        .flatten()
        .map(|body| body.start)
}

fn literal_csname(source: &str, start: usize) -> Option<(String, usize)> {
    if !source.as_bytes().get(start..)?.starts_with(b"\\csname") {
        return None;
    }
    if command_at(source, start)?.0 != "csname" {
        return None;
    }
    constructed_csname(source, start)
}

fn constructed_operand_end(source: &str, start: usize) -> Option<usize> {
    let ("csname", cursor) = command_at(source, start)? else {
        return None;
    };
    csname_end(source, cursor, command_at)
}

pub(crate) fn csname_end(
    source: &str,
    mut cursor: usize,
    read_control: fn(&str, usize) -> Option<(&str, usize)>,
) -> Option<usize> {
    let mut depth = 1usize;
    while cursor < source.len() {
        cursor = skip_trivia(source, cursor);
        if let Some((name, end)) = read_control(source, cursor) {
            if matches!(name.trim_end_matches('*'), "csname" | "ifcsname") {
                depth += 1;
            }
            if name.trim_end_matches('*') == "endcsname" {
                depth -= 1;
                if depth == 0 {
                    return Some(end - usize::from(name.ends_with('*')));
                }
            }
            cursor = end;
        } else {
            cursor += source.get(cursor..)?.chars().next()?.len_utf8();
        }
    }
    None
}

fn constructed_csname(source: &str, start: usize) -> Option<(String, usize)> {
    let (name, pos) = command_at(source, start)?;
    if name != "csname" && name != "ifcsname" {
        return None;
    }
    constructed_csname_body(source, pos)
}

fn constructed_csname_body(source: &str, mut pos: usize) -> Option<(String, usize)> {
    let mut constructed = String::new();
    while pos < source.len() {
        match source.as_bytes()[pos] {
            b'\\' => {
                let (name, end) = command_at(source, pos)?;
                return matches!(name, "endcsname" | "cs_end:").then_some((constructed, end));
            }
            b'%' => pos = line_end(source, pos),
            _ => {
                let character = source[pos..].chars().next()?;
                if !character.is_whitespace() {
                    constructed.push(character);
                }
                pos += character.len_utf8();
            }
        }
    }
    None
}

/// Return the outer token-list argument consumed by the case conversion
/// primitives. TeX removes this wrapper before putting the tokens back on the
/// input stream, so the wrapper delimiters do not create an execution group.
pub(crate) fn token_list_argument_range(
    source: &str,
    name: &str,
    end: usize,
) -> Option<Range<usize>> {
    matches!(
        name.trim_end_matches('*'),
        "uppercase" | "lowercase" | "expanded" | "precattl_exec:n"
    )
    .then(|| {
        let start = skip_trivia(source, end);
        (source.as_bytes().get(start) == Some(&b'{'))
            .then(|| balanced_end(source, start, b'{', b'}'))
            .flatten()
            .map(|finish| start..finish)
    })
    .flatten()
}

/// Messages are token-list readers. Their arguments may contain arbitrary
/// structural-looking commands, which must remain data while the message is
/// read.
pub(crate) fn message_data_arguments(
    source: &str,
    name: &str,
    end: usize,
) -> Option<Vec<Range<usize>>> {
    let slots = match name.trim_end_matches('*') {
        "typeout" | "wlog" => 1,
        "PackageWarning"
        | "PackageWarningNoLine"
        | "PackageInfo"
        | "ClassWarning"
        | "ClassWarningNoLine"
        | "ClassInfo"
        | "GenericInfo"
        | "GenericWarning"
        | "GenericWarningNoLine" => 2,
        "PackageError" | "ClassError" => 3,
        "GenericError" => 4,
        base if base.starts_with("msg_") => {
            let (family, signature) = base.split_once(':')?;
            if !matches!(
                family,
                "msg_new"
                    | "msg_set"
                    | "msg_gset"
                    | "msg_info"
                    | "msg_note"
                    | "msg_warning"
                    | "msg_error"
                    | "msg_fatal"
                    | "msg_critical"
                    | "msg_expandable_error"
                    | "msg_term"
                    | "msg_log"
                    | "msg_redirect_name"
                    | "msg_redirect_module"
                    | "msg_redirect_class"
            ) || signature.is_empty()
                || !signature
                    .bytes()
                    .all(|slot| matches!(slot, b'n' | b'x' | b'f' | b'o' | b'e' | b'v'))
            {
                return None;
            }
            signature.len()
        }
        _ => return None,
    };
    let mut cursor = end;
    let mut arguments = Vec::with_capacity(slots);
    for _ in 0..slots {
        let start = skip_trivia(source, cursor);
        // A stored message invocation may be partially applied: its caller
        // supplies the remaining arguments after expanding the wrapper.
        // An enclosing group's terminator remains structural source.
        if matches!(source.as_bytes().get(start), None | Some(b'}' | b']'))
            || command_at(source, start)
                .is_some_and(|(name, _)| matches!(name, "fi" | "else" | "or"))
        {
            break;
        }
        cursor = if source.as_bytes().get(start) == Some(&b'{') {
            balanced_end(source, start, b'{', b'}')?
        } else {
            tex_token_end(source, start)?
        };
        arguments.push(start..cursor);
    }
    (!arguments.is_empty()).then_some(arguments)
}

// Resolve only zero-argument literal replacements, with ordinary TeX scope and
// source-order semantics. Parameterized, conditional and executable replacement
// text remains unknown; formatting never runs that text to discover a name.
pub(crate) fn constant_constructed_commands(
    source: &str,
    config: &Config,
    protected: &[Range<usize>],
) -> PositionMap<(String, usize)> {
    if !source.match_indices("\\csname").any(|(start, _)| {
        !is_protected(start, protected)
            && command_at(source, start).is_some_and(|(name, _)| name == "csname")
            && literal_csname(source, start).is_none()
    }) {
        return PositionMap::default();
    }
    crate::literal_expansion::LiteralExpansionIndex::build(source, config, protected)
        .into_constructed_commands()
        .into()
}

// Different declaration readers can visit the same unfinished groups. Keep
// their failed lookups local to a single model build, including on unwind.
struct UnclosedGroups {
    text: Arc<String>,
    starts: Vec<usize>,
    bracket_limit: std::cell::OnceCell<usize>,
}

thread_local! {
    static UNCLOSED: RefCell<Option<UnclosedGroups>> = const { RefCell::new(None) };
}

pub(crate) struct DeclarationScan(Option<UnclosedGroups>);

impl DeclarationScan {
    pub(crate) fn new(document: &SourceDocument) -> Self {
        Self(UNCLOSED.replace(Some(UnclosedGroups {
            text: Arc::clone(document.shared_text()),
            starts: Vec::new(),
            bracket_limit: std::cell::OnceCell::new(),
        })))
    }
}

impl Drop for DeclarationScan {
    fn drop(&mut self) {
        UNCLOSED.set(self.0.take());
    }
}

// A literal closer is necessary even when comments and groups hide other brackets.
fn no_closing_bracket(source: &str, start: usize) -> bool {
    UNCLOSED.with_borrow(|current| {
        current.as_ref().is_some_and(|groups| {
            if !std::ptr::eq(groups.text.as_str(), source) {
                return false;
            }
            let limit = groups
                .bracket_limit
                .get_or_init(|| source.rfind(']').map_or(0, |i| i + 1));
            start >= *limit
        })
    })
}

pub(crate) fn declaration_group_end(source: &str, start: usize) -> Option<usize> {
    if source.len().saturating_sub(start) < 256 {
        return balanced_end(source, start, b'{', b'}');
    }
    UNCLOSED.with_borrow_mut(|current| {
        let Some(groups) = current
            .as_mut()
            .filter(|g| std::ptr::eq(g.text.as_str(), source))
        else {
            return balanced_end(source, start, b'{', b'}');
        };
        if groups.starts.binary_search(&start).is_ok() {
            return None;
        }
        let end = balanced_end(source, start, b'{', b'}');
        if end.is_none() && groups.starts.is_empty() && source.as_bytes()[start] == b'{' {
            // Reuse the exact reader so escaped braces and comments never
            // introduce false negatives for later lookups.
            groups.starts.push(start);
            scan_braces(source.as_bytes(), start, true, |at, opening| {
                if opening {
                    groups.starts.push(at);
                } else {
                    groups.starts.pop();
                }
            });
        }
        end
    })
}

fn scan_braces(
    bytes: &[u8],
    start: usize,
    comments: bool,
    mut observe: impl FnMut(usize, bool),
) -> Option<usize> {
    let mut depth = 1usize;
    let mut cursor = start + 1;
    while let Some(&byte) = bytes.get(cursor) {
        cursor += 1;
        match byte {
            b'}' => {
                observe(cursor - 1, false);
                depth -= 1;
                if depth == 0 {
                    return Some(cursor);
                }
            }
            b'{' => {
                observe(cursor - 1, true);
                depth += 1;
            }
            b'\\' => {
                bytes.get(cursor)?;
                cursor += 1;
            }
            b'%' if comments => {
                cursor += memchr::memchr(b'\n', &bytes[cursor..])? + 1;
            }
            _ => (),
        }
    }
    None
}

/// Returns the byte after the matching closer, skipping comments and control sequences.
#[must_use]
pub fn balanced_end(source: &str, start: usize, open: u8, close: u8) -> Option<usize> {
    balanced_end_with_comments(source, start, open, close, true)
}

/// URL readers change percent into a literal character while retaining brace
/// grouping and control-symbol ownership.
pub(crate) fn literal_group_end(source: &str, start: usize) -> Option<usize> {
    balanced_end_with_comments(source, start, b'{', b'}', false)
}

fn balanced_end_with_comments(
    source: &str,
    start: usize,
    open: u8,
    close: u8,
    comments: bool,
) -> Option<usize> {
    if source.as_bytes().get(start) != Some(&open) {
        return None;
    }
    if open == b'{' && close == b'}' {
        return scan_braces(source.as_bytes(), start, comments, |_, _| {});
    }
    if open == b'[' && close == b']' && no_closing_bracket(source, start) {
        return None;
    }
    let mut depth = 1usize;
    let mut braces = 0usize;
    let mut pos = start + 1;
    while pos < source.len() {
        match source.as_bytes()[pos] {
            b'\\' => {
                pos = command_at(source, pos)?.1;
                continue;
            }
            b'%' if comments => {
                pos = source[pos..]
                    .find('\n')
                    .map_or(source.len(), |i| pos + i + 1);
                continue;
            }
            b'{' if open != b'{' => braces += 1,
            b'}' if open != b'{' => braces = braces.saturating_sub(1),
            c if c == open && braces == 0 => depth += 1,
            c if c == close && braces == 0 => {
                depth -= 1;
                if depth == 0 {
                    return Some(pos + 1);
                }
            }
            _ => (),
        }
        pos += source[pos..].chars().next()?.len_utf8();
    }
    None
}

pub(crate) fn env_at(source: &str, start: usize) -> Option<(&str, bool, usize)> {
    let (command, end) = command_at(source, start)?;
    env_after_command(source, command, end)
}

pub(crate) fn env_after_command<'a>(
    source: &'a str,
    command: &str,
    end: usize,
) -> Option<(&'a str, bool, usize)> {
    if command != "begin" && command != "end" {
        return None;
    }
    let brace = skip_trivia(source, end);
    let close = balanced_end(source, brace, b'{', b'}')?;
    Some((
        source[brace + 1..close - 1].trim(),
        command == "begin",
        close,
    ))
}

pub(crate) fn line_start(source: &str, pos: usize) -> usize {
    source[..pos].rfind('\n').map_or(0, |i| i + 1)
}
pub(crate) fn line_end(source: &str, pos: usize) -> usize {
    source[pos..]
        .find('\n')
        .map_or(source.len(), |i| pos + i + 1)
}

fn untranslated_character_sequence_at(source: &str, start: usize) -> Option<Range<usize>> {
    let sequence = source.get(start..)?.strip_prefix("^^")?;
    if sequence.starts_with('I') || sequence.starts_with("09") {
        return None;
    }
    let bytes = sequence.as_bytes();
    let first = *bytes.first()?;
    if bytes
        .get(1)
        .is_some_and(|second| first.is_ascii_hexdigit() && second.is_ascii_hexdigit())
    {
        Some(start..start + 4)
    } else {
        first.is_ascii().then_some(start..start + 3)
    }
}

/// Shared physical-line controls for TeX and BibTeX comment scanners.
/// Call only for actual comments outside literal bodies and verbatim content.
#[derive(Default)]
pub(crate) struct FormatDirectiveState {
    off: Option<(usize, usize)>,
}

impl FormatDirectiveState {
    pub(crate) const fn is_disabled(&self) -> bool {
        self.off.is_some()
    }

    pub(crate) fn observe(
        &mut self,
        source: &str,
        comment_start: usize,
        finish: usize,
        ranges: &mut Vec<Range<usize>>,
    ) -> usize {
        let comment = &source[comment_start + 1..finish];
        if !comment.starts_with(' ') {
            return finish;
        }
        let Some((namespace, action)) = comment.trim_start_matches(' ').split_once(':') else {
            return finish;
        };
        if namespace != "tift" || !action.starts_with(' ') {
            return finish;
        }
        match action
            .trim_start_matches(' ')
            .trim_end_matches([' ', '\t', '\r', '\n'])
        {
            "off" => {
                if let Some((_, depth)) = &mut self.off {
                    *depth += 1;
                } else {
                    self.off = Some((line_start(source, comment_start), 1));
                }
            }
            "on" => {
                if let Some((start, depth)) = &mut self.off {
                    *depth -= 1;
                    if *depth == 0 {
                        ranges.push(*start..finish);
                        self.off = None;
                    }
                }
            }
            "skip" if self.off.is_none() => {
                let start = line_start(source, comment_start);
                let standalone = source[start..comment_start]
                    .trim_matches([' ', '\t'])
                    .is_empty();
                let end = if standalone && finish < source.len() {
                    line_end(source, finish)
                } else {
                    finish
                };
                ranges.push(start..end);
                return end;
            }
            _ => (),
        }
        finish
    }

    pub(crate) fn finish(self, source_len: usize, ranges: &mut Vec<Range<usize>>) {
        if let Some((start, _)) = self.off {
            ranges.push(start..source_len);
        }
    }
}

pub(crate) fn inline_end(source: &str, name: &str, mut pos: usize) -> Option<usize> {
    if crate::packages::code::INLINE_CODE_COMMANDS.contains(&name.trim_end_matches('*')) {
        return crate::packages::code::inline_code_end(source, name, pos);
    }
    if name.trim_end_matches('*') == "verb"
        || crate::packages::code_environments::INLINE_VERBATIM_COMMANDS
            .contains(&name.trim_end_matches('*'))
    {
        if name.trim_end_matches('*') == "verb" {
            // LaTeX's \@sverb skips blank tokens before selecting the delimiter.
            pos = source.len() - source[pos..].trim_start_matches([' ', '\t']).len();
        }
        let delimiter = source[pos..].chars().next()?;
        return crate::packages::code::delimited_end(source, pos + delimiter.len_utf8(), delimiter);
    }
    pos = skip_space(source, pos);
    if source.as_bytes().get(pos) == Some(&b'[') {
        pos = balanced_end(source, pos, b'[', b']')?;
        pos = skip_space(source, pos);
    }
    if matches!(name.trim_end_matches('*'), "mintinline" | "mint") {
        pos = balanced_end(source, pos, b'{', b'}')?;
        pos = skip_space(source, pos);
        if source.as_bytes().get(pos) == Some(&b'{') {
            return crate::packages::code::raw_group_end(source, pos);
        }
    }
    if source.as_bytes().get(pos) == Some(&b'{') {
        return balanced_end(source, pos, b'{', b'}');
    }
    let delimiter = source[pos..].chars().next()?;
    crate::packages::code::delimited_end(source, pos + delimiter.len_utf8(), delimiter)
}

/// Find the first begin-group token after a TeX parameter text.
pub(crate) fn parameter_text_end(source: &str, mut pos: usize) -> Option<usize> {
    loop {
        match *source.as_bytes().get(pos)? {
            b'{' => return Some(pos),
            b'}' => return None,
            b'%' => pos = line_end(source, pos),
            b'\\' => pos = command_at(source, pos)?.1,
            _ => pos += source[pos..].chars().next()?.len_utf8(),
        }
    }
}

fn macro_body(source: &str, name: &str, end: usize) -> Option<Range<usize>> {
    macro_body_parts(source, name, end).map(|(span, _)| span)
}

fn macro_body_parts(source: &str, name: &str, end: usize) -> Option<(Range<usize>, usize)> {
    let name = name.trim_end_matches('*');
    let pos = macro_body_start(source, name, end)?;
    let first_end = declaration_group_end(source, pos)?;
    let mut finish = first_end;
    if fixed_command_factory_signature(name).is_some() {
        let options = skip_trivia(source, finish);
        if source.as_bytes().get(options) == Some(&b'[') {
            finish = balanced_end(source, options, b'[', b']')?;
        }
    }
    if name.to_ascii_lowercase().contains("environment") {
        finish = balanced_end(source, skip_trivia(source, finish), b'{', b'}')?;
    } else if matches!(name, "NewEnviron" | "RenewEnviron") {
        let final_code = skip_trivia(source, finish);
        if source.as_bytes().get(final_code) == Some(&b'[') {
            finish = balanced_end(source, final_code, b'[', b']')?;
        }
    }
    Some((pos..finish, first_end))
}

fn macro_body_start(source: &str, name: &str, end: usize) -> Option<usize> {
    let mut pos = skip_trivia(source, end);
    if matches!(name, "@namedef" | "csdef" | "csgdef" | "csedef" | "csxdef") {
        pos = declaration_group_end(source, pos)?;
        pos = parameter_text_end(source, pos)?;
    } else if matches!(name, "def" | "gdef" | "edef" | "xdef") {
        if source.as_bytes().get(pos) == Some(&b'\\') {
            pos = command_at(source, pos)?.1;
        }
        pos = parameter_text_end(source, pos)?;
    } else {
        if source.as_bytes().get(pos) == Some(&b'{') {
            pos = declaration_group_end(source, pos)?;
        } else if source.as_bytes().get(pos) == Some(&b'\\') {
            pos = command_at(source, pos)?.1;
        } else {
            return None;
        }
        pos = skip_trivia(source, pos);
        while source.as_bytes().get(pos) == Some(&b'[') {
            pos = skip_trivia(source, balanced_end(source, pos, b'[', b']')?);
        }
        if name.contains("Document") || name.ends_with("AcroCommand") {
            pos = skip_trivia(source, declaration_group_end(source, pos)?);
        }
    }
    Some(pos)
}

fn raw_command_body(source: &str, end: usize, count: Option<usize>) -> Option<Range<usize>> {
    let mut pos = skip_trivia(source, end);
    while source.as_bytes().get(pos) == Some(&b'[') {
        pos = skip_trivia(source, balanced_end(source, pos, b'[', b']')?);
    }
    let mut body = None;
    for _ in 0..count.unwrap_or(1) {
        let finish = balanced_end(source, pos, b'{', b'}')?;
        body = Some(pos..finish);
        pos = skip_trivia(source, finish);
    }
    body
}

/// Lua chunks use TeX-balanced arguments, but their whitespace belongs to Lua.
fn embedded_lua_end(source: &str, name: &str, end: usize) -> Option<usize> {
    let native = matches!(name, "directlua" | "latelua");
    if !native && !crate::packages::lua::LUA_CODE_COMMANDS.contains(&name) {
        return None;
    }
    let mut start = skip_trivia(source, end);
    if native && source.as_bytes().get(start) != Some(&b'{') {
        start = skip_trivia(source, literal_integer(source, start)?.1);
    }
    balanced_end(source, start, b'{', b'}')
}

/// Scan complete raw lines once, avoiding repeated prefix scans for fake ends.
fn line_delimited_environment_end(
    source: &str,
    begin_end: usize,
    terminator: &str,
) -> Option<usize> {
    let mut offset = line_end(source, begin_end);
    for line in source[offset..].split_inclusive('\n') {
        let content = line.trim_start_matches([' ', '\t', '\r']);
        if content
            .strip_prefix(terminator)
            .is_some_and(|tail| tail.trim_matches([' ', '\t', '\r', '\n']).is_empty())
        {
            return Some(offset + line.len() - content.len() + terminator.len());
        }
        offset += line.len();
    }
    None
}

/// Collected TeX bodies retain groups and comments. In alltt and semiverbatim
/// a percent character is display text.
fn tokenized_environment_end(
    source: &str,
    mut cursor: usize,
    name: &str,
    comments: bool,
) -> Option<usize> {
    let mut brace_depth = 0usize;
    let mut environment_depth = 1usize;
    while let Some(offset) = {
        let rest = &source.as_bytes()[cursor..];
        let structural = memchr::memchr3(b'\\', b'{', b'}', rest);
        if comments {
            memchr::memchr(b'%', &rest[..structural.unwrap_or(rest.len())]).or(structural)
        } else {
            structural
        }
    } {
        cursor += offset;
        match source.as_bytes()[cursor] {
            b'%' if comments => {
                cursor = line_end(source, cursor);
                continue;
            }
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'\\' => {
                let (command, finish) = command_at(source, cursor)?;
                if brace_depth == 0
                    && let Some((other, begin, end)) = env_at(source, cursor)
                    && other == name
                {
                    if begin {
                        environment_depth += 1;
                    } else {
                        environment_depth -= 1;
                        if environment_depth == 0 {
                            return Some(end);
                        }
                    }
                    cursor = end;
                    continue;
                }
                cursor = match command {
                    "string" | "meaning" | "noexpand" => {
                        let mut next = finish;
                        while source.as_bytes().get(next) == Some(&b' ') {
                            next += 1;
                        }
                        command_at(source, next).map_or(finish, |(_, end)| end)
                    }
                    _ => finish,
                };
                continue;
            }
            _ => {}
        }
        cursor += 1;
    }
    None
}

fn primitive_condition(name: &str) -> bool {
    name.starts_with("if")
        && matches!(
            name,
            "if" | "if:w"
                | "ifcat"
                | "ifnum"
                | "ifdim"
                | "ifodd"
                | "ifvmode"
                | "ifhmode"
                | "ifmmode"
                | "ifinner"
                | "ifvoid"
                | "ifhbox"
                | "ifvbox"
                | "ifx"
                | "ifeof"
                | "iftrue"
                | "iffalse"
                | "ifcase"
                | "ifdefined"
                | "ifcsname"
                | "ifincsname"
                | "iffontchar"
                | "ifprimitive"
                | "ifabsnum"
                | "ifabsdim"
                | "ifpdfabsnum"
                | "ifpdfabsdim"
                | "if_bool:N"
                | "if_case:w"
                | "if_box_empty:N"
                | "if_catcode:w"
                | "if_charcode:w"
                | "if_cs_exist:N"
                | "if_cs_exist:w"
                | "if_dim:w"
                | "if_eof:w"
                | "if_false:"
                | "if_hbox:N"
                | "if_inner:"
                | "if_int_compare:w"
                | "if_int_odd:w"
                | "if_meaning:w"
                | "if_mode_horizontal:"
                | "if_mode_inner:"
                | "if_mode_math:"
                | "if_mode_vertical:"
                | "if_predicate:w"
                | "if_true:"
                | "if_vbox:N"
        )
}

fn case_condition(name: &str) -> bool {
    matches!(
        conditions::canonical_condition_control(name),
        "ifcase" | "if_case:w"
    )
}

pub(crate) fn loop_end(name: &str) -> Option<&'static str> {
    match name {
        "loop" => Some("repeat"),
        "pgfutil@loop" => Some("pgfutil@repeat"),
        "pgfmathloop" => Some("repeatpgfmathloop"),
        _ => None,
    }
}

/// Whether a command opens a primitive, known package, or configured condition.
#[must_use]
pub fn is_condition_command(name: &str, config: &Config) -> bool {
    primitive_condition(name)
        || conditions::package_condition(name)
        || crate::packages::code::is_condition(name)
        || config
            .syntax
            .conditions
            .iter()
            .any(|condition| condition == name)
}

pub(crate) fn math_environment(name: &str) -> bool {
    crate::packages::math::is_math_environment(name)
        || crate::packages::visual_languages::is_display_math(name)
        || crate::packages::environments::is_math(name)
        || matches!(
            name,
            "xalignat" | "xalignat*" | "xxalignat" | "algomathdisplay" | "tikzcd"
        )
        || matches!(
            name.trim_end_matches('*'),
            "equation"
                | "align"
                | "alignat"
                | "flalign"
                | "gather"
                | "multline"
                | "displaymath"
                | "math"
                | "eqnarray"
                | "array"
                | "matrix"
                | "pmatrix"
                | "bmatrix"
                | "Bmatrix"
                | "vmatrix"
                | "Vmatrix"
                | "smallmatrix"
                | "cases"
                | "aligned"
                | "alignedat"
                | "gathered"
                | "split"
        )
}

fn math_delimiter_command(name: &str) -> bool {
    matches!(
        name.trim_end_matches('*'),
        "left"
            | "right"
            | "middle"
            | "big"
            | "Big"
            | "bigg"
            | "Bigg"
            | "bigl"
            | "bigr"
            | "Bigl"
            | "Bigr"
            | "biggl"
            | "biggr"
            | "Biggl"
            | "Biggr"
            | "in"
            | "notin"
            | "ni"
            | "notni"
            | "subset"
            | "supset"
            | "subseteq"
            | "supseteq"
            | "cup"
            | "cap"
            | "setminus"
            | "smallsetminus"
            | "backslash"
    )
}

// In a formula, a literal interval can follow a control word. An optional
// argument must close before the enclosing formula's own terminator.
pub(crate) fn math_optional_argument_end(source: &str, start: usize) -> Option<usize> {
    let mut pos = start + 1;
    let mut brackets = 1usize;
    let mut braces = 0usize;
    while pos < source.len() {
        match source.as_bytes()[pos] {
            b'\\' => {
                let (name, end) = command_at(source, pos)?;
                if braces == 0 && matches!(name, "]" | ")") {
                    return None;
                }
                if braces == 0
                    && name == "end"
                    && env_at(source, pos).is_some_and(|(name, _, _)| math_environment(name))
                {
                    return None;
                }
                pos = end;
                continue;
            }
            b'%' => {
                pos = line_end(source, pos);
                continue;
            }
            b'{' => braces += 1,
            b'}' => {
                if braces == 0 {
                    return None;
                }
                braces -= 1;
            }
            b'$' if braces == 0 => return None,
            b'[' if braces == 0 => brackets += 1,
            b']' if braces == 0 => {
                brackets -= 1;
                if brackets == 0 {
                    return Some(pos + 1);
                }
            }
            _ => (),
        }
        pos += source[pos..].chars().next()?.len_utf8();
    }
    None
}

pub(crate) fn column_specification(source: &str, name: &str, end: usize) -> Option<Range<usize>> {
    if matches!(name, "tabu" | "longtabu") {
        return crate::packages::tables::tabu_column_spec(source, end..source.len());
    }
    let signature = crate::packages::header_signature(name)?;
    let target = crate::packages::column_spec_slot(name)?;
    let mut cursor = end;
    for (index, slot) in signature.bytes().enumerate() {
        let start = skip_trivia(source, cursor);
        let (open, close) = if slot == b'm' {
            (b'{', b'}')
        } else {
            (b'[', b']')
        };
        if source.as_bytes().get(start) != Some(&open) {
            if slot == b'm' {
                return None;
            }
            continue;
        }
        cursor = balanced_end(source, start, open, close)?;
        if index == target {
            return Some(start..cursor);
        }
    }
    None
}

fn opaque_suffix<'a>(
    source: &str,
    protected: &'a [Range<usize>],
    config: &Config,
) -> Option<&'a Range<usize>> {
    protected.last().filter(|range| {
        range.end == source.len()
            && (command_at(source, range.start).is_some_and(|(name, end)| {
                matches!(
                    name,
                    "catcode" | "obeyspaces" | "obeylines" | "scantokens" | "endlinechar"
                ) || name == "ExplSyntaxOn" && !source[end..].contains("\\ExplSyntaxOff")
            }) || (source.as_bytes().get(range.start) == Some(&b'{')
                || command_at(source, range.start)
                    .is_some_and(|(name, _)| matches!(name, "begingroup" | "bgroup")))
                && (source[(*range).clone()].contains("\\catcode")
                    || source[(*range).clone()].contains("\\endlinechar"))
                || env_at(source, range.start).is_some_and(|(name, begin, _)| {
                    begin
                        && inferred_protected_environments(source, config, protected)
                            .iter()
                            .any(|environment| environment == name)
                }))
    })
}

#[derive(Debug, Clone)]
pub(crate) struct MacroDefinition {
    name: String,
    start: usize,
    end: usize,
    bodies: Vec<Range<usize>>,
    environment: Option<String>,
    command: Option<String>,
}

pub(crate) fn classic_command_definition(name: &str) -> bool {
    matches!(
        unstarred(name),
        "newcommand"
            | "renewcommand"
            | "providecommand"
            | "newcommandx"
            | "renewcommandx"
            | "providecommandx"
            | "DeclareRobustCommand"
            | "newrobustcmd"
            | "renewrobustcmd"
            | "providerobustcmd"
    )
}

/// Fixed public signatures generated by declaration factories. The factory's
/// symbol argument is delayed data and does not participate in alias proof.
pub(crate) fn fixed_command_factory_signature(name: &str) -> Option<&'static str> {
    Some(match name {
        "NewDerivative" | "RenewDerivative" | "DeclareDerivative" | "ProvideDerivative" => {
            "s o m t/ t! m !e{_^}"
        }
        "NewDifferential" | "RenewDifferential" | "DeclareDifferential" | "ProvideDifferential" => {
            "s o m"
        }
        _ => return None,
    })
}

fn latex_macro_definition(name: &str) -> bool {
    if name.len() < 5
        || !matches!(
            name.as_bytes()[0],
            b'@' | b'c' | b'n' | b'r' | b'p' | b'l' | b'N' | b'R' | b'P' | b'D'
        )
    {
        return false;
    }
    if name == "@namedef" {
        return true;
    }
    classic_command_definition(name)
        || fixed_command_factory_signature(name).is_some()
        || matches!(
            unstarred(name),
            "DeclareMathOperator"
                | "csdef"
                | "csgdef"
                | "csedef"
                | "csxdef"
                | "newenvironment"
                | "renewenvironment"
                | "provideenvironment"
                | "newenvironmentx"
                | "renewenvironmentx"
                | "lynewenvironment"
                | "NewEnviron"
                | "RenewEnviron"
                | "NewDocumentCommand"
                | "RenewDocumentCommand"
                | "ProvideDocumentCommand"
                | "DeclareDocumentCommand"
                | "NewDocumentEnvironment"
                | "RenewDocumentEnvironment"
                | "ProvideDocumentEnvironment"
                | "DeclareDocumentEnvironment"
                | "NewAcroCommand"
                | "RenewAcroCommand"
                | "ProvideAcroCommand"
                | "DeclareAcroCommand"
        )
}

fn macro_definitions(source: &str, config: &Config) -> Result<Vec<MacroDefinition>, FormatError> {
    let protected = protected_ranges(source, config)?;
    Ok(macro_definitions_with_ranges(source, &protected))
}

pub(crate) fn macro_definitions_with_ranges(
    source: &str,
    protected: &[Range<usize>],
) -> Vec<MacroDefinition> {
    let model =
        crate::source_model::SourceModel::with_ranges(source, &Config::default(), protected);
    macro_definitions_from_model(source, &model)
}

pub(crate) fn macro_definitions_from_model(
    source: &str,
    model: &crate::source_model::SourceModel,
) -> Vec<MacroDefinition> {
    let mut output = Vec::with_capacity(model.declarations().len());
    let mut declarations = model.declarations().iter().peekable();
    let mut environments = model.environment_declarations().iter().peekable();
    let mut pos = 0usize;
    for token in model.tokens() {
        if token.span.start < pos || token.kind != crate::source_model::SourceTokenKind::Control {
            continue;
        }
        pos = token.span.start;
        let Some((name, end)) = token.control(source) else {
            break;
        };
        while declarations.peek().is_some_and(|d| d.span.start < pos) {
            declarations.next();
        }
        while environments.peek().is_some_and(|d| d.span.start < pos) {
            environments.next();
        }
        if let Some(declaration) = environments.peek().filter(|d| d.span.start == pos) {
            output.push(MacroDefinition {
                name: name.into(),
                start: pos,
                end: declaration.span.end,
                bodies: declaration.bodies.clone(),
                environment: Some(declaration.name.clone()),
                command: None,
            });
            pos = declaration.span.end;
            environments.next();
            continue;
        }
        if let Some(declaration) = declarations.peek().filter(|d| d.span.start == pos) {
            output.push(MacroDefinition {
                name: name.into(),
                start: pos,
                end: declaration.span.end,
                bodies: vec![declaration.body.clone()],
                environment: None,
                command: Some(declaration.name.clone()),
            });
            pos = declaration.span.end;
            declarations.next();
            continue;
        }
        if name.trim_end_matches('*') == "newtheorem"
            && let Some(declaration) = context_theorem_declaration(source, pos, name, end)
        {
            output.push(MacroDefinition {
                name: name.into(),
                start: pos,
                end: declaration.span.end,
                bodies: Vec::new(),
                environment: Some(declaration.name),
                command: None,
            });
            pos = declaration.span.end;
            continue;
        }
        if (latex_macro_definition(name) || matches!(name, "def" | "gdef" | "edef" | "xdef"))
            && let Some(range) = macro_body(source, name, end)
        {
            let first_end =
                balanced_end(source, range.start, b'{', b'}').expect("macro body was balanced");
            let mut bodies: Vec<Range<usize>> =
                std::iter::once(range.start + 1..first_end - 1).collect();
            let environment = if name.to_ascii_lowercase().contains("environment") {
                let next = skip_trivia(source, first_end);
                bodies.push(next + 1..range.end - 1);
                let name_start = skip_trivia(source, end);
                balanced_end(source, name_start, b'{', b'}')
                    .map(|finish| source[name_start + 1..finish - 1].trim().to_owned())
            } else {
                None
            };
            let command = if environment.is_none() {
                let mut start = skip_trivia(source, end);
                if source.as_bytes().get(start) == Some(&b'{') {
                    start = skip_trivia(source, start + 1);
                }
                command_at(source, start).map(|(name, _)| name.to_owned())
            } else {
                None
            };
            output.push(MacroDefinition {
                name: name.into(),
                start: pos,
                end: range.end,
                bodies,
                environment,
                command,
            });
            pos = range.end;
            continue;
        }
        pos = end;
    }
    output
}

fn next_declaration_token(source: &str, start: usize, limit: usize) -> usize {
    memchr::memchr2(b'\\', b'%', &source.as_bytes()[start..limit])
        .map_or(limit, |offset| start + offset)
}

#[derive(Clone, PartialEq)]
struct ContextDeclaration {
    name: String,
    environment: bool,
    span: Range<usize>,
    arguments: Option<crate::config::EnvironmentArguments>,
    raw: bool,
}

fn context_literal_name(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()
        && !value
            .chars()
            .any(|c| c.is_whitespace() || "\\{}[]%#,".contains(c)))
    .then(|| value.to_owned())
}

fn context_argument(source: &str, cursor: &mut usize, open: u8, close: u8) -> Option<Range<usize>> {
    let start = skip_trivia(source, *cursor);
    let finish = balanced_end(source, start, open, close)?;
    *cursor = finish;
    Some(start + 1..finish - 1)
}

fn context_signature(
    source: &str,
    specification: Range<usize>,
    environment: bool,
) -> Option<String> {
    let text = &source[specification];
    let signature = xparse::Signature::parse(text)?;
    if signature.has_verbatim_body() && !environment {
        return None;
    }
    Some(signature.compact().unwrap_or_else(|| text.to_owned()))
}

fn xargs_command_signature(source: &str, cursor: &mut usize) -> Option<String> {
    let arity = context_argument(source, cursor, b'[', b']')?;
    let &[digit @ b'1'..=b'9'] = source[arity].trim().as_bytes() else {
        return None;
    };
    let mut slots = vec!['m'; usize::from(digit - b'0')];
    if let Some(options) = context_argument(source, cursor, b'[', b']') {
        for option in source[options].split(',') {
            let (position, default) = option.split_once('=')?;
            let &[position @ b'1'..=b'9'] = position.trim().as_bytes() else {
                return None;
            };
            let slot = slots.get_mut(usize::from(position - b'1'))?;
            let default = default.trim();
            let literal =
                default == r"\empty" || default.bytes().all(|byte| byte.is_ascii_alphanumeric());
            if *slot == 'o' || !literal {
                return None;
            }
            *slot = 'o';
        }
    }
    Some(slots.into_iter().collect())
}

fn context_macro_declaration(
    source: &str,
    start: usize,
    command: &str,
    end: usize,
) -> Option<ContextDeclaration> {
    context_macro_declaration_with_config(source, start, command, end, None)
}

fn context_macro_declaration_with_config(
    source: &str,
    start: usize,
    command: &str,
    end: usize,
    config: Option<&Config>,
) -> Option<ContextDeclaration> {
    let body = macro_body(source, command, end)?;
    context_macro_declaration_with_body(source, start, command, end, config, body)
}

fn context_macro_declaration_with_body(
    source: &str,
    start: usize,
    command: &str,
    end: usize,
    config: Option<&Config>,
    body: Range<usize>,
) -> Option<ContextDeclaration> {
    let mut cursor = end;
    let environment = command.to_ascii_lowercase().contains("environment")
        || matches!(command, "NewEnviron" | "RenewEnviron");
    let name = if environment {
        context_literal_name(&source[context_argument(source, &mut cursor, b'{', b'}')?])?
    } else {
        cursor = skip_trivia(source, cursor);
        if source.as_bytes().get(cursor) == Some(&b'{') {
            let name_range = context_argument(source, &mut cursor, b'{', b'}')?;
            let name_start = skip_trivia(source, name_range.start);
            let (name, finish) = command_at(source, name_start)?;
            if skip_trivia(source, finish) != name_range.end {
                return None;
            }
            name.to_owned()
        } else {
            let (name, finish) = command_at(source, cursor)?;
            cursor = finish;
            name.to_owned()
        }
    };
    let configured_signature = config.is_some_and(|config| {
        if environment {
            config.syntax.environment_arguments.contains_key(&name)
                && !config
                    .syntax
                    .inferred_environment_arguments
                    .contains_key(&name)
        } else {
            config.syntax.commands.contains_key(&name)
        }
    });
    // The balanced body establishes completion even when explicit syntax makes
    // interpreting this declaration's argument specification unnecessary.
    let specification = if configured_signature {
        None
    } else if matches!(
        unstarred(command),
        "newcommandx"
            | "renewcommandx"
            | "providecommandx"
            | "newenvironmentx"
            | "renewenvironmentx"
    ) {
        xargs_command_signature(source, &mut cursor)
    } else if unstarred(command).ends_with('x') {
        None
    } else if let Some(signature) = fixed_command_factory_signature(command) {
        Some(signature.to_owned())
    } else if command.contains("Document") || command.ends_with("AcroCommand") {
        context_argument(source, &mut cursor, b'{', b'}').and_then(|range| {
            let signature = context_signature(source, range, environment)?;
            Some(if command.ends_with("AcroCommand") {
                format!("s o {signature}")
            } else {
                signature
            })
        })
    } else {
        let count = context_argument(source, &mut cursor, b'[', b']');
        let total = count.as_ref().map_or(Some(0), |range| {
            source[range.clone()].trim().parse::<usize>().ok()
        });
        let optional_default =
            count.is_some() && context_argument(source, &mut cursor, b'[', b']').is_some();
        // ly@newenv@a supplies [] when the default is omitted, then lyenv
        // supplies the corresponding missing optional invocation argument.
        let optional = optional_default
            || command == "lynewenvironment" && total.is_some_and(|total| total > 0);
        total.filter(|total| *total <= 9).and_then(|total| {
            let required = total.checked_sub(usize::from(optional))?;
            Some(format!(
                "{}{}",
                if optional { "o" } else { "" },
                "m".repeat(required)
            ))
        })
    };
    let arguments = specification
        .filter(|_| skip_trivia(source, cursor) == body.start)
        .map(|signature| crate::config::EnvironmentArguments {
            signature: Some(signature),
            ..Default::default()
        });
    Some(ContextDeclaration {
        name,
        environment,
        span: start..body.end,
        arguments,
        raw: false,
    })
}

fn context_theorem_declaration(
    source: &str,
    start: usize,
    command: &str,
    end: usize,
) -> Option<ContextDeclaration> {
    let mut cursor = skip_trivia(source, end);
    let starred = command.ends_with('*') || source.as_bytes().get(cursor) == Some(&b'*');
    if !command.ends_with('*') && starred {
        cursor += 1;
    }
    let name = context_literal_name(&source[context_argument(source, &mut cursor, b'{', b'}')?])?;
    let shared = !starred && context_argument(source, &mut cursor, b'[', b']').is_some();
    context_argument(source, &mut cursor, b'{', b'}')?;
    if !starred && !shared {
        context_argument(source, &mut cursor, b'[', b']');
    }
    Some(ContextDeclaration {
        name,
        environment: true,
        span: start..cursor,
        arguments: Some(crate::config::EnvironmentArguments {
            signature: Some("o".into()),
            ..Default::default()
        }),
        raw: false,
    })
}

pub(crate) fn source_command_declaration(
    source: &str,
    start: usize,
    command: &str,
    end: usize,
) -> Option<crate::source_model::Declaration> {
    if let Some(declaration) =
        crate::expl3_semantics::command_declaration(source, start, command, end)
    {
        return Some(declaration);
    }
    // The body reader assumes a declaration. An ordinary command followed
    // by a macro invocation must not rebind the invoked macro.
    if !matches!(command, "def" | "gdef" | "edef" | "xdef") && !latex_macro_definition(command) {
        return None;
    }
    let (body, first_end) = macro_body_parts(source, command, end)?;
    let parsed =
        context_macro_declaration_with_body(source, start, command, end, None, body.clone())?;
    if parsed.environment {
        return None;
    }
    Some(crate::source_model::Declaration {
        name: parsed.name,
        span: parsed.span,
        body: body.start + 1..first_end - 1,
        signature: parsed.arguments,
    })
}

/// Environment factories share one grammar across source snapshots, project
/// imports and formatting. Replacement bodies remain delayed source ranges.
pub(crate) fn source_environment_declaration(
    source: &str,
    start: usize,
    command: &str,
    end: usize,
) -> Option<crate::source_model::EnvironmentDeclaration> {
    let base = command.trim_end_matches('*');
    let collected = matches!(base, "NewEnviron" | "RenewEnviron");
    if latex_macro_definition(base)
        && (base.to_ascii_lowercase().contains("environment") || collected)
    {
        let (body, first_end) = macro_body_parts(source, base, end)?;
        let parsed =
            context_macro_declaration_with_body(source, start, base, end, None, body.clone())?;
        let mut bodies: Vec<_> = std::iter::once(body.start + 1..first_end - 1).collect();
        if collected {
            let final_start = skip_trivia(source, first_end);
            if source.as_bytes().get(final_start) == Some(&b'[') {
                bodies.push(final_start + 1..body.end - 1);
            }
        } else {
            let last_start = skip_trivia(source, first_end);
            bodies.push(last_start + 1..body.end - 1);
        }
        return Some(crate::source_model::EnvironmentDeclaration {
            name: parsed.name,
            span: parsed.span,
            bodies,
            signature: parsed.arguments,
            provide: matches!(base, "provideenvironment" | "ProvideDocumentEnvironment"),
        });
    }
    let parsed = if base == "declaretheorem" {
        let mut cursor = end;
        context_argument(source, &mut cursor, b'[', b']');
        let name =
            context_literal_name(&source[context_argument(source, &mut cursor, b'{', b'}')?])?;
        context_argument(source, &mut cursor, b'[', b']');
        ContextDeclaration {
            name,
            environment: true,
            span: start..cursor,
            arguments: Some(crate::config::EnvironmentArguments {
                signature: Some("o".into()),
                ..Default::default()
            }),
            raw: false,
        }
    } else if matches!(
        base,
        "newboxtheorem" | "newtheorem" | "renewtheorem" | "newshadedtheorem" | "newframedtheorem"
    ) {
        // thmbox adds a leading key list before the ordinary theorem grammar.
        let mut cursor = end;
        if base == "newboxtheorem" {
            context_argument(source, &mut cursor, b'[', b']');
        }
        context_theorem_declaration(source, start, command, cursor)?
    } else {
        return None;
    };
    Some(crate::source_model::EnvironmentDeclaration {
        name: parsed.name,
        span: parsed.span,
        bodies: Vec::new(),
        signature: parsed.arguments,
        provide: false,
    })
}

/// Reuse parsed definitions to collect ordinary environment header signatures.
/// The surrounding scan tracks scopes without reparsing definition bodies.
pub(crate) fn environment_argument_map_with_definitions(
    source: &str,
    config: &Config,
    protected: &[Range<usize>],
    definitions: &[MacroDefinition],
) -> HashMap<String, crate::config::EnvironmentArguments> {
    if !definitions
        .iter()
        .any(|definition| definition.environment.is_some())
    {
        return HashMap::new();
    }
    let mut selected = HashMap::new();
    let mut cursor = 0;
    let mut definitions = definitions.iter().peekable();
    let mut depth = 0usize;
    let mut conditions = 0usize;
    let mut environments = 0usize;
    let mut known_conditions = HashSet::new();
    while cursor < source.len() {
        let index = protected.partition_point(|range| range.end <= cursor);
        if let Some(range) = protected.get(index).filter(|range| range.start <= cursor) {
            cursor = range.end;
            continue;
        }
        while definitions
            .next_if(|definition| definition.start < cursor)
            .is_some()
        {}
        if let Some(definition) = definitions.next_if(|definition| definition.start == cursor) {
            if depth == 0 && environments == 0 {
                select_environment_arguments(
                    source,
                    config,
                    definition,
                    conditions > 0,
                    &mut selected,
                );
            }
            cursor = definition.end;
            continue;
        }
        if source.as_bytes()[cursor] == b'%' {
            cursor = line_end(source, cursor);
            continue;
        }
        if let Some((command, end)) = command_at(source, cursor) {
            let base = command.trim_end_matches('*');
            if base == "newif"
                && let Some((name, finish)) = command_at(source, skip_trivia(source, end))
            {
                known_conditions.insert(name.to_owned());
                cursor = finish;
                continue;
            }
            if matches!(base, "let" | "futurelet")
                && let Some(declaration) = context_primitive_declaration(source, cursor, base, end)
            {
                if depth == 0 && environments == 0 {
                    invalidate_environment_arguments(&declaration.name, &mut selected);
                }
                cursor = let_declaration_end(source, base, end).unwrap_or(declaration.span.end);
                continue;
            }
            if let Some(finish) = primitive_data_end(source, command, end) {
                cursor = finish;
                continue;
            }
            if let Some((name, begin, finish)) = env_at(source, cursor) {
                if name != "document" {
                    if begin {
                        environments += 1;
                    } else {
                        environments = environments.saturating_sub(1);
                    }
                }
                cursor = finish;
                continue;
            }
            match base {
                "begingroup" | "bgroup" => depth += 1,
                "endgroup" | "egroup" => depth = depth.saturating_sub(1),
                "fi" => conditions = conditions.saturating_sub(1),
                _ if is_condition_command(base, config) || known_conditions.contains(base) => {
                    conditions += 1;
                }
                _ => (),
            }
            cursor = end;
            continue;
        }
        match source.as_bytes()[cursor] {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            _ => (),
        }
        cursor += source[cursor..]
            .chars()
            .next()
            .expect("source character")
            .len_utf8();
    }
    selected
        .into_iter()
        .filter_map(|(name, arguments)| arguments.map(|arguments| (name, arguments)))
        .collect()
}

fn select_environment_arguments(
    source: &str,
    config: &Config,
    definition: &MacroDefinition,
    conditional: bool,
    selected: &mut HashMap<String, Option<crate::config::EnvironmentArguments>>,
) {
    if let Some(name) = &definition.environment {
        let base = definition.name.trim_end_matches('*');
        if conditional {
            selected.insert(name.clone(), None);
        } else if !base.starts_with("Provide")
            || !selected.contains_key(name)
                && !config.syntax.environment_arguments.contains_key(name)
                && crate::layout::environment_signature(name).is_none()
        {
            let (_, end) = command_at(source, definition.start).expect("parsed definition command");
            let arguments =
                source_environment_declaration(source, definition.start, &definition.name, end)
                    .and_then(|declaration| declaration.signature);
            selected.insert(name.clone(), arguments);
        }
    } else if let Some(name) = &definition.command {
        invalidate_environment_arguments(name, selected);
    }
}

fn invalidate_environment_arguments(
    name: &str,
    selected: &mut HashMap<String, Option<crate::config::EnvironmentArguments>>,
) {
    for target in [Some(name), name.strip_prefix("end")].into_iter().flatten() {
        if let Some(arguments) = selected.get_mut(target) {
            *arguments = None;
        }
    }
}

fn context_factory_range(source: &str, range: &Range<usize>) -> bool {
    let mut cursor = range.start;
    while cursor < range.end {
        let Some((command, end)) = command_at(source, cursor) else {
            return false;
        };
        let finish = crate::packages::environments::literal_box_declaration(source, command, end)
            .map(|declaration| declaration.end)
            .or_else(|| {
                crate::packages::environments::verbatim_declaration(source, command, end)
                    .map(|declaration| declaration.end)
            })
            .or_else(|| {
                crate::packages::code::source_inline_declaration(source, command, end)
                    .map(|(_, end)| end)
            });
        let Some(finish) = finish.filter(|finish| *finish <= range.end) else {
            return false;
        };
        cursor = finish;
    }
    cursor == range.end
}

pub(crate) fn token_data_range(source: &str, range: &Range<usize>) -> bool {
    let mut cursor = range.start;
    while cursor < range.end {
        let Some((name, end)) = command_at(source, cursor) else {
            return false;
        };
        let finish = primitive_data_end(source, name, end);
        let Some(finish) = finish.filter(|finish| *finish <= range.end) else {
            return false;
        };
        cursor = finish;
    }
    cursor == range.end
}

fn context_box_declaration(
    source: &str,
    start: usize,
    command: &str,
    end: usize,
) -> Option<ContextDeclaration> {
    if let Some(declaration) =
        crate::packages::environments::literal_box_declaration(source, command, end)
    {
        return Some(ContextDeclaration {
            name: declaration.name,
            environment: true,
            span: start..declaration.end,
            arguments: Some(declaration.arguments),
            raw: false,
        });
    }
    if !matches!(
        command,
        "newtcolorbox"
            | "renewtcolorbox"
            | "NewTColorBox"
            | "RenewTColorBox"
            | "DeclareTColorBox"
            | "ProvideTColorBox"
    ) {
        return None;
    }
    let mut cursor = end;
    context_argument(source, &mut cursor, b'[', b']');
    let name = context_literal_name(&source[context_argument(source, &mut cursor, b'{', b'}')?])?;
    if matches!(command, "newtcolorbox" | "renewtcolorbox") {
        if context_argument(source, &mut cursor, b'[', b']').is_some() {
            context_argument(source, &mut cursor, b'[', b']');
        }
    } else {
        context_argument(source, &mut cursor, b'{', b'}')?;
    }
    context_argument(source, &mut cursor, b'{', b'}')?;
    Some(ContextDeclaration {
        name,
        environment: true,
        span: start..cursor,
        arguments: None,
        raw: false,
    })
}

fn context_primitive_declaration(
    source: &str,
    start: usize,
    command: &str,
    end: usize,
) -> Option<ContextDeclaration> {
    let target_start = skip_trivia(source, end);
    let (name, target_end) = command_at(source, target_start)?;
    let finish = if matches!(command, "def" | "gdef" | "edef" | "xdef") {
        macro_body(source, command, end)?.end
    } else if command == "futurelet" {
        target_end
    } else {
        let mut after = skip_trivia(source, target_end);
        if source.as_bytes().get(after) == Some(&b'=') {
            after = skip_trivia(source, after + 1);
        }
        command_at(source, after).map_or_else(
            || after + source[after..].chars().next().map_or(0, char::len_utf8),
            |(_, end)| end,
        )
    };
    Some(ContextDeclaration {
        name: name.to_owned(),
        environment: false,
        span: start..finish,
        arguments: None,
        raw: false,
    })
}

pub(crate) fn context_builtin_command(name: &str) -> bool {
    latex_macro_definition(name)
        || crate::packages::scoped_environment_for_command(name).is_some()
        || primitive_condition(name)
        || crate::packages::commands::builtin_command_rule(name).is_some()
        || crate::packages::math::command(name).is_some()
        || matches!(
            name,
            "input"
                | "include"
                | "begin"
                | "end"
                | "string"
                | "noexpand"
                | "def"
                | "gdef"
                | "edef"
                | "xdef"
                | "let"
                | "newtheorem"
                | "newlist"
                | "newtcolorbox"
                | "renewtcolorbox"
                | "NewTColorBox"
                | "RenewTColorBox"
                | "DeclareTColorBox"
                | "ProvideTColorBox"
                | "newminted"
                | "lstnewenvironment"
                | "newtcbexternalizetcolorbox"
                | "renewtcbexternalizetcolorbox"
                | "newtcbexternalizeenvironment"
                | "renewtcbexternalizeenvironment"
                | "newtcblisting"
                | "renewtcblisting"
                | "NewTCBListing"
                | "RenewTCBListing"
                | "DeclareTCBListing"
                | "ProvideTCBListing"
                | "excludecomment"
                | "includecomment"
                | "specialcomment"
                | "processcomment"
        )
}

fn declaration_reader_complete(source: &str, name: &str, start: usize, end: usize) -> bool {
    let base = name.trim_end_matches('*');
    match base {
        "string" | "meaning" | "show" | "noexpand" => {
            tex_token_end(source, if name.ends_with('*') { end - 1 } else { end }).is_some()
        }
        "let" => let_declaration_end(source, base, end).is_some(),
        "futurelet" => tex_token_end(source, end)
            .and_then(|target| tex_token_end(source, target))
            .and_then(|first| tex_token_end(source, first))
            .is_some(),
        "expandafter" => tex_token_end(source, end)
            .and_then(|first| tex_token_end(source, first))
            .is_some(),
        "detokenize" | "showtokens" => primitive_literal_argument_end(source, base, end).is_some(),
        "newcolumntype" => macro_body(source, base, end).is_some(),
        "@ifnextchar" | "kernel@ifnextchar" => next_character_test_end(source, name, end).is_some(),
        "begin" | "end" => env_at(source, start).is_some(),
        "newif" => command_at(source, skip_trivia(source, end)).is_some(),
        "unless" => command_at(source, skip_trivia(source, end))
            .is_some_and(|(next, _)| primitive_condition(next)),
        "csname" => constructed_csname(source, start).is_some(),
        "ifx" | "ifdefined" | "ifprimitive" | "if" | "ifcat" | "ifcsname" | "ifnum" | "ifdim"
        | "ifabsnum" | "ifabsdim" | "ifpdfabsnum" | "ifpdfabsdim" | "ifodd" => {
            primitive_test_end(source, name, end).is_some()
        }
        "ifcase" | "ifvoid" | "ifhbox" | "ifvbox" | "ifeof" => {
            literal_integer(source, end).is_some()
        }
        _ => true,
    }
}

fn declaration_protection_validation_needed(source: &str, config: &Config) -> bool {
    config.syntax.special.iter().any(|rule| rule.verbatim)
        || source.match_indices('\\').any(|(start, _)| {
            command_at(source, start).is_some_and(|(name, _)| {
                let base = name.trim_end_matches('*');
                matches!(base, "begin" | "else" | "or")
                    || config
                        .protect
                        .commands
                        .iter()
                        .any(|command| command == base || command == name)
                    || config
                        .syntax
                        .commands
                        .get(base)
                        .is_some_and(|rule| rule.verbatim)
                    || config.protect.dynamic_catcodes
                        && matches!(
                            base,
                            "catcode" | "obeyspaces" | "obeylines" | "scantokens" | "endlinechar"
                        )
                    || config.protect.expl3 && !config.code.expl3 && base == "ExplSyntaxOn"
            })
        })
}

fn context_declaration_command(command: &str) -> bool {
    let command = command.trim_end_matches('*');
    latex_macro_definition(command)
        || crate::packages::code::is_inline_factory(command)
        || matches!(
            command,
            "def"
                | "gdef"
                | "edef"
                | "xdef"
                | "let"
                | "futurelet"
                | "newtheorem"
                | "declaretheorem"
                | "newboxtheorem"
                | "renewtheorem"
                | "newshadedtheorem"
                | "newframedtheorem"
                | "newlist"
                | "newtcolorbox"
                | "renewtcolorbox"
                | "NewTColorBox"
                | "RenewTColorBox"
                | "DeclareTColorBox"
                | "ProvideTColorBox"
                | "newminted"
                | "DefineVerbatimEnvironment"
                | "CustomVerbatimEnvironment"
                | "RecustomVerbatimEnvironment"
                | "lstnewenvironment"
                | "newtcbexternalizetcolorbox"
                | "renewtcbexternalizetcolorbox"
                | "newtcbexternalizeenvironment"
                | "renewtcbexternalizeenvironment"
                | "newtcblisting"
                | "renewtcblisting"
                | "NewTCBListing"
                | "RenewTCBListing"
                | "DeclareTCBListing"
                | "ProvideTCBListing"
                | "excludecomment"
                | "includecomment"
                | "specialcomment"
                | "processcomment"
        )
}

#[must_use]
pub(crate) fn input_package(operand: &str) -> Option<&'static str> {
    match operand {
        "webquiz-doc.code"
        | "webquiz-doc.code.tex"
        | "{webquiz-doc.code}"
        | "{webquiz-doc.code.tex}" => Some("webquiz-doc"),
        "pitex" | "pitex.tex" | "{pitex}" | "{pitex.tex}" => Some("pitex"),
        "pdfToolbox" | "pdfToolbox.tex" | "{pdfToolbox}" | "{pdfToolbox.tex}" => Some("pdfToolbox"),
        "beamerug-macros"
        | "beamerug-macros.tex"
        | "{beamerug-macros}"
        | "{beamerug-macros.tex}" => Some("beamerug-macros"),
        _ if matches!(
            operand.trim_matches(['{', '}']),
            "pgfmanual-en-macros" | "pgfmanual-en-macros.tex"
        ) =>
        {
            Some("pgfmanual-en-macros")
        }
        _ => None,
    }
}

#[must_use]
pub(crate) fn project_loader(name: &str) -> bool {
    matches!(
        name,
        "input"
            | "include"
            | "documentclass"
            | "LoadClass"
            | "LoadClassWithOptions"
            | "usepackage"
            | "RequirePackage"
            | "RequirePackageWithOptions"
            | "LoadLetterOption"
            | "LoadLetterOptions"
    )
}

#[must_use]
pub(crate) fn project_export_reader(name: &str) -> bool {
    context_declaration_command(name)
        || project_loader(name)
        || matches!(name, "newcolumntype" | "renewcolumntype")
        || name.starts_with("cs_")
        || matches!(
            name,
            "NewCommandCopy"
                | "RenewCommandCopy"
                | "DeclareCommandCopy"
                | "ltx@newif"
                | "newife"
                | "global"
                | "long"
                | "outer"
                | "protected"
        )
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[must_use]
pub(crate) fn project_export_boundary(source: &str) -> bool {
    source.match_indices('\\').all(|(start, _)| {
        let Some((name, end)) = command_at(source, start) else {
            return false;
        };
        let name = name.trim_end_matches('*');
        if matches!(name, "newcolumntype" | "renewcolumntype") {
            return crate::alignment::column_declaration(source, end).is_some();
        }
        if matches!(
            name,
            "NewCommandCopy" | "RenewCommandCopy" | "DeclareCommandCopy"
        ) || name.starts_with("cs_")
            && name.split_once(':').is_some_and(|(family, _)| {
                matches!(family, "cs_new_eq" | "cs_set_eq" | "cs_gset_eq")
            })
        {
            return command_copy(source, name, end).is_some();
        }
        if crate::expl3_semantics::definition_variant(name).is_some() {
            return crate::expl3_semantics::definition_body(source, name, end).is_some();
        }
        if matches!(name, "newif" | "ltx@newif" | "newife") {
            return command_at(source, skip_trivia(source, end)).is_some();
        }
        if matches!(name, "LoadLetterOption" | "LoadLetterOptions") {
            let mut cursor = end;
            return context_argument(source, &mut cursor, b'{', b'}').is_some();
        }
        if matches!(
            name,
            "documentclass"
                | "LoadClass"
                | "LoadClassWithOptions"
                | "usepackage"
                | "RequirePackage"
                | "RequirePackageWithOptions"
        ) {
            let mut cursor = end;
            context_argument(source, &mut cursor, b'[', b']');
            return context_argument(source, &mut cursor, b'{', b'}').is_some();
        }
        true
    })
}

fn has_context_declaration(source: &str) -> bool {
    source.match_indices('\\').any(|(start, _)| {
        command_at(source, start).is_some_and(|(command, _)| context_declaration_command(command))
    })
}

pub(crate) fn has_analysis_declaration_tokens(source: &str) -> bool {
    source.match_indices('\\').any(|(start, _)| {
        command_at(source, start).is_some_and(|(command, _)| {
            context_declaration_command(command)
                || matches!(
                    command.trim_end_matches('*'),
                    "newcolumntype"
                        | "renewcolumntype"
                        | "NewEnviron"
                        | "RenewEnviron"
                        | "ProvideEnviron"
                        | "DeclareEnviron"
                )
        })
    })
}

pub(crate) fn declared_environment_names_with_definitions(
    definitions: &[MacroDefinition],
) -> HashSet<String> {
    definitions
        .iter()
        .filter(|definition| {
            !(definition.name == "ProvideDocumentEnvironment"
                && definition
                    .environment
                    .as_deref()
                    .is_some_and(|name| crate::packages::scoped_header_signature(name).is_some()))
        })
        .filter_map(|definition| definition.environment.clone())
        .collect()
}

pub(crate) fn declared_command_names_with_ranges(
    source: &str,
    protected: &[Range<usize>],
    definitions: &[MacroDefinition],
) -> HashSet<String> {
    let mut names: HashSet<_> = definitions
        .iter()
        .filter(|definition| {
            !(matches!(
                definition.name.as_str(),
                "providecommand" | "ProvideDocumentCommand"
            ) && definition.command.as_deref().is_some_and(|name| {
                crate::packages::scoped_environment_for_command(name).is_some()
            }))
        })
        .filter_map(|definition| definition.command.clone())
        .collect();
    // A replacement body may redefine a command when its wrapper is called.
    // Conservatively record literal targets without executing the wrapper.
    for body in definitions.iter().flat_map(|definition| &definition.bodies) {
        let mut cursor = body.start;
        while cursor < body.end {
            if source.as_bytes()[cursor] == b'%' {
                cursor = line_end(source, cursor).min(body.end);
                continue;
            }
            if let Some((name, end)) = command_at(source, cursor) {
                if matches!(name, "def" | "gdef" | "edef" | "xdef" | "let" | "futurelet")
                    || latex_macro_definition(name)
                        && !name.contains("environment")
                        && !name.contains("Environment")
                {
                    let mut target = skip_trivia(source, end);
                    if source.as_bytes().get(target) == Some(&b'{') {
                        target = skip_trivia(source, target + 1);
                    }
                    if target < body.end
                        && let Some((target, finish)) = command_at(source, target)
                        && finish <= body.end
                    {
                        names.insert(target.into());
                    }
                }
                cursor = end;
            } else {
                let next = cursor
                    + source[cursor..]
                        .chars()
                        .next()
                        .expect("valid position")
                        .len_utf8();
                cursor = next_declaration_token(source, next, body.end);
            }
        }
    }
    let mut pos = 0;
    while pos < source.len() {
        let index = protected.partition_point(|range| range.end <= pos);
        let range = protected.get(index).filter(|range| range.start <= pos);
        // Literal primitive declarations may themselves be protected. Read
        // their target at the range start, then skip their replacement body.
        if range.is_none_or(|range| range.start == pos)
            && let Some((name, end)) = command_at(source, pos)
        {
            if matches!(name, "def" | "gdef" | "edef" | "xdef" | "let" | "futurelet")
                && let Some((target, _)) = command_at(source, skip_trivia(source, end))
            {
                names.insert(target.into());
            }
            if let Some(range) = range {
                pos = range.end;
            } else {
                pos = end;
            }
            continue;
        }
        if let Some(range) = range {
            pos = range.end;
        } else if source.as_bytes()[pos] == b'%' {
            pos = line_end(source, pos);
        } else {
            let next = pos
                + source[pos..]
                    .chars()
                    .next()
                    .expect("valid position")
                    .len_utf8();
            let limit = protected
                .get(index)
                .map_or(source.len(), |range| range.start);
            pos = next_declaration_token(source, next, limit);
        }
    }
    names
}

/// Infer literal list wrappers, including transitive wrappers and enumitem
/// lists.
/// The returned names exclude those already present in `known`.
#[must_use]
pub fn infer_list_environments(source: &str, known: &[String]) -> Vec<String> {
    infer_list_environments_with_config(source, known, &Config::default())
}

/// Infers additional list environments using the supplied protection and syntax settings.
#[must_use]
pub fn infer_list_environments_with_config(
    source: &str,
    known: &[String],
    config: &Config,
) -> Vec<String> {
    if ![
        "newenvironment",
        "renewenvironment",
        "DocumentEnvironment",
        "newlist",
    ]
    .iter()
    .any(|name| source.contains(name))
    {
        return Vec::new();
    }
    let Ok(definitions) = macro_definitions(source, config) else {
        return Vec::new();
    };
    let Ok(compiled) = compile(&config.syntax) else {
        return Vec::new();
    };
    infer_list_environments_with_definitions(source, known, config, &definitions, &compiled)
}

pub(crate) fn infer_list_environments_with_definitions(
    source: &str,
    known: &[String],
    config: &Config,
    definitions: &[MacroDefinition],
    compiled: &CompiledSyntax,
) -> Vec<String> {
    ListEnvironmentDependencies::from_definitions(source, config, definitions, compiled)
        .resolve(known)
}

/// List-wrapper dependencies that can be resolved against different sets of known lists.
#[doc(hidden)]
#[derive(Default)]
pub struct ListEnvironmentDependencies {
    names: Vec<String>,
    dependents: HashMap<String, Vec<usize>>,
}

impl ListEnvironmentDependencies {
    /// Checks whether list inference needs a dependency scan for this source.
    #[must_use]
    pub fn needed_for_source(source: &str, rules: &crate::config::SyntaxConfig) -> bool {
        if !rules.infer_list_environments {
            return false;
        }
        if rules.environment_pattern.is_some()
            || !rules.special.is_empty()
            || source.contains(r"\csname")
        {
            return true;
        }
        let mut begins = source.match_indices(r"\begin");
        let Some(first_begin) = begins.next() else {
            return false;
        };
        if rules.item_pattern.is_some()
            || rules.command_pattern.is_some()
            || !rules.environment_aliases.is_empty()
            || !rules.inferred_environment_aliases.is_empty()
            || !rules.environment_alias_events.is_empty()
            || source.contains("^^")
        {
            return true;
        }
        let mut environments = Vec::new();
        for (pos, _) in std::iter::once(first_begin).chain(begins) {
            let tail = source[pos + r"\begin".len()..].trim_start_matches([' ', '\t', '\r', '\n']);
            let Some(group) = tail.strip_prefix('{') else {
                return true;
            };
            let Some(end) = group.find(['}', '\\', '{', '%']) else {
                return true;
            };
            if group.as_bytes()[end] != b'}' {
                return true;
            }
            let name = group[..end].trim();
            if !environments.contains(&name)
                && !rules.list_environments.iter().any(|known| known == name)
            {
                environments.push(name);
                if environments.len() > 8 {
                    return true;
                }
            }
        }
        !environments.is_empty()
            && memchr::memchr_iter(b'\\', source.as_bytes()).any(|pos| {
                command_at(source, pos).is_some_and(|(command, _)| {
                    let name = command.trim_end_matches('*');
                    rules.items.iter().any(|item| item == name)
                        || environments.iter().any(|env| {
                            crate::packages::environments::is_package_item(name, env)
                                || crate::packages::is_package_item(name, env)
                        })
                })
            })
    }

    #[must_use]
    pub fn from_source(source: &str, config: &crate::CompiledConfig) -> Self {
        let rules = &config.config.syntax;
        if (!source.contains(r"\end") || !environment_definition_spellings().is_match(source))
            && !source.contains(r"\newlist")
            && !source.contains(r"\csname")
            && !source.contains("^^")
            && rules.environment_pattern.is_none()
            && rules.special.is_empty()
            && rules.environment_aliases.is_empty()
            && rules.inferred_environment_aliases.is_empty()
            && rules.environment_alias_events.is_empty()
        {
            return Self::default();
        }
        macro_definitions(source, &config.config).map_or_else(
            |_| Self::default(),
            |definitions| {
                Self::from_definitions(
                    source,
                    &config.config,
                    &definitions,
                    config.compiled_syntax(),
                )
            },
        )
    }

    fn definition_bases(body: &str, boundary: usize, tokens: Vec<Token>) -> Vec<String> {
        let mut bases = Vec::new();
        let mut depth = 0usize;
        let mut environments: Vec<(String, usize, usize)> = Vec::new();
        let mut direct: Vec<(String, usize)> = Vec::new();
        let mut valid = true;
        for token in tokens {
            match token.kind {
                TokenKind::OpenBrace | TokenKind::OpenBracket => depth += 1,
                TokenKind::CloseBrace | TokenKind::CloseBracket => {
                    depth = depth.saturating_sub(1);
                }
                TokenKind::BeginEnvironment => {
                    if let Some((base, _, _)) = env_at(body, token.span.start) {
                        environments.push((base.to_owned(), token.span.start, depth));
                    }
                }
                TokenKind::EndEnvironment => {
                    let Some((base, _, _)) = env_at(body, token.span.start) else {
                        continue;
                    };
                    let Some((open, start, group)) = environments.pop() else {
                        valid = false;
                        break;
                    };
                    if open != base {
                        valid = false;
                        break;
                    }
                    if group == 0 && start < boundary && token.span.start >= boundary {
                        bases.push(open);
                    }
                }
                TokenKind::Command if depth == 0 => {
                    if let Some((base, _)) = command_at(body, token.span.start) {
                        if matches!(base, "list" | "trivlist") {
                            direct.push((base.into(), token.span.start));
                        } else if matches!(base, "endlist" | "endtrivlist")
                            && let Some((open, start)) = direct.pop()
                            && base.strip_prefix("end") == Some(open.as_str())
                            && start < boundary
                            && token.span.start >= boundary
                        {
                            bases.push(open);
                        }
                    }
                }
                _ => (),
            }
        }
        if !valid || !environments.is_empty() || !direct.is_empty() {
            bases.clear();
        }
        bases
    }

    fn from_definitions(
        source: &str,
        config: &Config,
        definitions: &[MacroDefinition],
        compiled: &CompiledSyntax,
    ) -> Self {
        let mut declarations: Vec<(usize, String, Vec<String>)> = Vec::new();
        for definition in definitions {
            let Some(name) = definition.environment.clone() else {
                continue;
            };
            if definition.bodies.len() < 2 {
                continue;
            }
            let first = &source[definition.bodies[0].clone()];
            let body = format!("{first}\n{}", &source[definition.bodies[1].clone()]);
            let boundary = first.len() + 1;
            let Ok(tokens) = lex(&body, config, compiled) else {
                continue;
            };
            let bases = Self::definition_bases(&body, boundary, tokens);
            declarations.push((definition.start, name, bases));
        }
        // Read literal enumitem declarations outside comments and protected regions.
        if source.contains("\\newlist")
            && let Ok(tokens) = lex(source, config, compiled)
        {
            for token in tokens {
                if token.kind != TokenKind::Command {
                    continue;
                }
                let Some(("newlist", end)) = command_at(source, token.span.start) else {
                    continue;
                };
                let name_start = skip_trivia(source, end);
                let Some(name_end) = balanced_end(source, name_start, b'{', b'}') else {
                    continue;
                };
                let base_start = skip_trivia(source, name_end);
                let Some(base_end) = balanced_end(source, base_start, b'{', b'}') else {
                    continue;
                };
                declarations.push((
                    token.span.start,
                    source[name_start + 1..name_end - 1].trim().to_owned(),
                    vec![source[base_start + 1..base_end - 1].trim().to_owned()],
                ));
            }
        }
        declarations.sort_by_key(|(start, _, _)| *start);
        let mut dependencies = std::collections::BTreeMap::new();
        for (_, name, bases) in declarations {
            dependencies.insert(name, bases);
        }
        let mut graph = Self::default();
        for (name, bases) in dependencies {
            if !name.is_empty() {
                for base in bases {
                    graph
                        .dependents
                        .entry(base)
                        .or_default()
                        .push(graph.names.len());
                }
            }
            graph.names.push(name);
        }
        graph
    }

    /// Returns inferred wrapper names in declaration order, excluding names already known.
    pub fn resolve(&self, known: &[String]) -> Vec<String> {
        if self.names.is_empty() {
            return Vec::new();
        }
        let original: HashSet<_> = known.iter().map(String::as_str).collect();
        let mut inferred = original.clone();
        inferred.insert("trivlist");
        let mut pending: Vec<_> = inferred.iter().copied().collect();
        while let Some(base) = pending.pop() {
            if let Some(indices) = self.dependents.get(base) {
                for &index in indices {
                    let name = self.names[index].as_str();
                    if inferred.insert(name) {
                        pending.push(name);
                    }
                }
            }
        }
        self.names
            .iter()
            .filter(|name| inferred.contains(name.as_str()) && !original.contains(name.as_str()))
            .cloned()
            .collect()
    }
}

/// Lay out structurally safe LaTeX definitions. Their
/// bodies remain protected from the ordinary alignment, wrapping and
/// replacement
/// pipeline; ambiguous definitions retain their original source.
pub(crate) fn macro_layout_active(source: &str, config: &crate::CompiledConfig) -> bool {
    config.config.protect.macro_bodies
        && config.config.protect.format_macro_bodies
        && source.match_indices('\\').any(|(start, _)| {
            command_at(source, start).is_some_and(|(name, _)| {
                latex_macro_definition(name) || matches!(name, "def" | "gdef" | "edef" | "xdef")
            })
        })
}

/// Formats eligible macro bodies in their declaration context.
///
/// # Errors
/// Returns an error if protection scanning fails or the indentation configuration
/// for macro bodies cannot be compiled, or an edit has invalid byte boundaries.
/// Bodies that cannot be parsed or indented
/// with that configuration keep their original text.
pub fn format_macro_definitions(
    source: &str,
    config: &crate::CompiledConfig,
) -> Result<String, FormatError> {
    if !macro_layout_active(source, config) {
        return Ok(source.into());
    }
    let definitions = macro_definitions(source, &config.config)?;
    format_macro_definitions_parsed(source, config, definitions).map(Cow::into_owned)
}

pub(crate) fn format_macro_definitions_with_context<'s>(
    source: &'s str,
    config: &crate::CompiledConfig,
    parsing: &mut crate::parse_context::ParseContext<'_>,
) -> Result<Cow<'s, str>, FormatError> {
    if !macro_layout_active(source, config) {
        return Ok(Cow::Borrowed(source));
    }
    let parsed = parsing.snapshot(source, false, false)?;
    let analysis = parsed.analysis(&config.config);
    let definitions = macro_definitions_from_model(source, analysis.model());
    format_macro_definitions_parsed(source, config, definitions)
}

type MacroBodyMarker = (String, String, Range<usize>);

fn macro_indent_config(
    config: &crate::CompiledConfig,
) -> Result<crate::CompiledConfig, FormatError> {
    let mut options = config.config.fragment_settings(Vec::new());
    options.protect.format_macro_bodies = false;
    options.syntax.infer_list_environments = false;
    options.wrap.mode = crate::wrap::WrapMode::Preserve;
    options.wrap.collapse_spaces = false;
    options.sentences.enabled = false;
    options.alignment.enabled = false;
    options.breaks.enabled = false;
    options.whitespace.remove_trailing = false;
    options.whitespace.before_processing = false;
    options.whitespace.blank_lines = crate::config::BlankLines::Unlimited;
    options.output.line_ending = crate::config::LineEnding::Preserve;
    options.output.final_newline = crate::config::FinalNewline::Preserve;
    options.indent.preamble = true;
    config
        .fragment(crate::config::FragmentPolicy::MacroBody, options)
        .map_err(|error| FormatError::Syntax(error.to_string()))
}

fn macro_body_fragment(
    source: &str,
    definition: &MacroDefinition,
) -> (String, Vec<MacroBodyMarker>) {
    let wrapper = if matches!(definition.name.as_str(), "def" | "gdef" | "edef" | "xdef") {
        "tiftdefinition"
    } else {
        &definition.name
    };
    let mut synthetic = format!("\\{wrapper}{{\n");
    let mut markers = Vec::new();
    for (index, body) in definition.bodies.iter().enumerate() {
        let begin = format!("%\u{1}tift-macro-body-{index}-begin");
        let end = format!("%\u{1}tift-macro-body-{index}-end");
        synthetic.push_str(&begin);
        synthetic.push('\n');
        let start = synthetic.len();
        synthetic.push_str(&source[body.clone()]);
        let finish = synthetic.len();
        synthetic.push('\n');
        synthetic.push_str(&end);
        synthetic.push('\n');
        markers.push((begin, end, start..finish));
    }
    synthetic.push_str("}\n");
    (synthetic, markers)
}

fn macro_opaque_lines(
    synthetic: &str,
    markers: &[MacroBodyMarker],
    parsed: &crate::parse_context::ParsedText,
) -> Option<Vec<Range<usize>>> {
    let tokens = parsed.tokens.as_deref().expect("requested macro tokens");
    let blocks = parsed.blocks.as_deref().expect("requested macro blocks");
    let mut opaque_lines = Vec::new();
    let risky = tokens
        .iter()
        .filter(|token| token.kind == TokenKind::Command)
        .any(|token| {
            command_at(synthetic, token.span.start).is_some_and(|(name, end)| {
                let name = name.trim_end_matches('*');
                let delayed = if name == "let" {
                    let_declaration_end(synthetic, name, end)
                } else if token.span.start != 0
                    && crate::expl3_semantics::definition_variant(name).is_some()
                {
                    crate::expl3_semantics::definition_body(synthetic, name, end)
                        .map(|body| body.end)
                } else if token.span.start != 0
                    && (latex_macro_definition(name)
                        || matches!(name, "def" | "gdef" | "edef" | "xdef" | "newcolumntype"))
                {
                    macro_body(synthetic, name, end).map(|body| body.end)
                } else {
                    None
                };
                if let Some(finish) = delayed {
                    opaque_lines.push(token.span.start..finish);
                    return false;
                }
                matches!(
                    name,
                    "def"
                        | "gdef"
                        | "edef"
                        | "xdef"
                        | "let"
                        | "futurelet"
                        | "expandafter"
                        | "afterassignment"
                        | "aftergroup"
                        | "csname"
                        | "endcsname"
                        | "newif"
                        | "newcolumntype"
                ) || latex_macro_definition(name) && token.span.start != 0
            })
        })
        || parsed.protected.iter().any(|range| {
            command_at(synthetic, range.start).is_some_and(|(name, _)| {
                matches!(
                    name,
                    "catcode"
                        | "obeyspaces"
                        | "obeylines"
                        | "scantokens"
                        | "endlinechar"
                        | "ExplSyntaxOn"
                )
            })
        })
        || blocks
            .iter()
            .filter(|block| block.kind == BlockKind::Condition)
            .any(|block| {
                markers
                    .iter()
                    .any(|(_, _, body)| block.begin.start < body.end && block.end.end > body.end)
            });
    (!risky).then(|| crate::code_layout::merged(opaque_lines))
}

fn collect_macro_indent_edits(
    source: &str,
    definition: &MacroDefinition,
    markers: Vec<MacroBodyMarker>,
    formatted: &str,
    protected: &[Range<usize>],
    opaque_lines: &[Range<usize>],
    edits: &mut Vec<(Range<usize>, String)>,
) {
    let declaration_line = &source[line_start(source, definition.start)..definition.start];
    let base = &declaration_line
        [..declaration_line.len() - declaration_line.trim_start_matches([' ', '\t']).len()];
    for (body_index, (body, (begin_marker, end_marker, synthetic_body))) in
        definition.bodies.iter().zip(markers).enumerate()
    {
        let Some(begin_at) = formatted
            .find(&begin_marker)
            .map(|pos| pos + begin_marker.len() + 1)
        else {
            continue;
        };
        let Some(end_at) = formatted
            .find(&end_marker)
            .map(|pos| line_start(formatted, pos).saturating_sub(1))
        else {
            continue;
        };
        if begin_at > end_at {
            continue;
        }
        let original = &source[body.clone()];
        let replacement = &formatted[begin_at..end_at];
        let old_lines: Vec<_> = original.split_inclusive('\n').collect();
        let mut new_lines: Vec<_> = replacement.split_inclusive('\n').collect();
        if old_lines
            .last()
            .is_some_and(|line| !line.ends_with('\n') && line.trim_matches([' ', '\t']).is_empty())
            && new_lines.len() + 1 == old_lines.len()
        {
            new_lines.push("");
        }
        if old_lines.len() != new_lines.len() {
            continue;
        }
        let mut text = String::with_capacity(replacement.len() + base.len() * new_lines.len());
        let mut offset = synthetic_body.start;
        for (index, (&old, &new)) in old_lines.iter().zip(&new_lines).enumerate() {
            let inline_start = index == 0 && !original.starts_with('\n');
            let leading = old.len() - old.trim_start_matches([' ', '\t']).len();
            let raw = overlaps(&(offset..offset + old.len()), opaque_lines)
                || is_protected(offset + leading, protected);
            let content = new.trim_start_matches([' ', '\t']);
            if inline_start || raw || old.trim_start_matches([' ', '\t']) != content {
                text.push_str(old);
            } else if content.trim_matches(['\r', '\n']).is_empty() {
                if index + 1 == old_lines.len() && !old.ends_with('\n') {
                    text.push_str(base);
                } else {
                    text.push_str(content);
                }
            } else {
                text.push_str(base);
                text.push_str(new);
            }
            offset += old.len();
        }
        if body_index > 0 {
            // The protected definition includes the gap between its bodies.
            // Reindent a standalone opening brace only after validating the
            // definition; the body and any gap comments remain untouched.
            let opening = body.start - 1;
            let prefix = line_start(source, opening)..opening;
            if source[prefix.clone()].trim_matches([' ', '\t']).is_empty()
                && source[prefix.clone()] != *base
            {
                edits.push((prefix, base.to_owned()));
            }
        }
        edits.push((body.clone(), text));
    }
}

fn structural_list_command<'a>(body: &'a str, expected: &str) -> Option<(&'a str, usize)> {
    let pos = body.len() - body.trim_start_matches([' ', '\t']).len();
    let (name, end) = command_at(body, pos)?;
    if name != expected {
        return None;
    }
    let group = skip_space(body, end);
    let group_end = balanced_end(body, group, b'{', b'}')?;
    let environment = &body[group + 1..group_end - 1];
    if !matches!(
        environment,
        "itemize" | "enumerate" | "description" | "trivlist"
    ) {
        return None;
    }
    Some((environment, group_end))
}

fn plain_list_prose(text: &str, require_content: bool) -> bool {
    !text.contains(['\\', '%', '{', '}', '$', '#', '&', '~', '^', '_', '[', ']'])
        && !text.chars().any(|ch| ch.is_control() && ch != '\t')
        && (!require_content || !text.trim().is_empty())
}

/// Select comment-terminated line breaks in simple paired environment bodies.
/// Only literal list structure and plain prose are eligible, so every original
/// replacement token stays in its original body and retains its byte order.
#[expect(
    clippy::too_many_lines,
    reason = "Eligibility checks and insertion offsets share one ordered scan of paired environment bodies."
)]
fn structural_environment_breaks(
    source: &str,
    definition: &MacroDefinition,
    config: &crate::CompiledConfig,
) -> Vec<(Range<usize>, String)> {
    if !config.config.breaks.enabled
        || !matches!(
            definition.name.as_str(),
            "newenvironment" | "renewenvironment" | "NewDocumentEnvironment"
        )
        || definition.environment.is_none()
        || definition.bodies.len() != 2
        || !source[line_start(source, definition.start)..definition.start]
            .trim_matches([' ', '\t'])
            .is_empty()
        || ["begin", "end", "item", definition.name.as_str()]
            .iter()
            .any(|name| {
                config
                    .config
                    .protect
                    .commands
                    .iter()
                    .any(|entry| entry == name)
                    || config.config.syntax.commands.contains_key(*name)
            })
        || !config.config.syntax.special.is_empty()
        || config.config.syntax.command_pattern.is_some()
        || config.config.syntax.environment_pattern.is_some()
        || config.config.syntax.item_pattern.is_some()
        || !config.config.syntax.items.iter().any(|name| name == "item")
        || config
            .config
            .protect
            .environments
            .iter()
            .chain(&config.config.protect.file_contents)
            .any(|name| Some(name) == definition.environment.as_ref())
    {
        return Vec::new();
    }
    let begin_range = &definition.bodies[0];
    let end_range = &definition.bodies[1];
    let begin = &source[begin_range.clone()];
    let end = &source[end_range.clone()];
    if begin.contains(['\n', '\r']) || end.contains(['\n', '\r']) {
        return Vec::new();
    }

    let Some((environment, after_begin)) = structural_list_command(begin, "begin") else {
        return Vec::new();
    };
    if config
        .config
        .protect
        .environments
        .iter()
        .chain(&config.config.protect.file_contents)
        .any(|name| name == environment)
        || config
            .config
            .syntax
            .environment_arguments
            .contains_key(environment)
        || config
            .config
            .syntax
            .environment_aliases
            .contains_key(environment)
        || environment != "trivlist"
            && !config
                .config
                .syntax
                .list_environments
                .iter()
                .any(|name| name == environment)
    {
        return Vec::new();
    }
    let mut cursor = after_begin;
    let begin_command_start = begin.len() - begin.trim_start_matches([' ', '\t']).len();
    let mut insertions = vec![begin_range.start + begin_command_start];
    let mut item_count = 0usize;
    loop {
        let Some(next) = begin[cursor..].find('\\').map(|offset| cursor + offset) else {
            if !plain_list_prose(&begin[cursor..], item_count > 0) {
                return Vec::new();
            }
            break;
        };
        if !plain_list_prose(&begin[cursor..next], item_count > 0) {
            return Vec::new();
        }
        if item_count == 0 && !begin[cursor..next].trim_matches([' ', '\t']).is_empty() {
            return Vec::new();
        }
        let Some((item, item_end)) = command_at(begin, next) else {
            return Vec::new();
        };
        if item != "item" {
            return Vec::new();
        }
        insertions.push(begin_range.start + next);
        item_count += 1;
        cursor = item_end;
    }
    if item_count == 0 {
        return Vec::new();
    }

    let Some((end_environment, after_end)) = structural_list_command(end, "end") else {
        return Vec::new();
    };
    if end_environment != environment || !end[after_end..].trim_matches([' ', '\t']).is_empty() {
        return Vec::new();
    }
    let end_command_start = skip_space(end, 0);
    if !plain_list_prose(&end[..end_command_start], false) {
        return Vec::new();
    }

    insertions.extend([
        begin_range.end,
        end_range.start + end_command_start,
        end_range.end,
    ]);
    let newline = if source.contains("\r\n") {
        "%\r\n"
    } else {
        "%\n"
    };
    insertions
        .into_iter()
        .map(|offset| (offset..offset, newline.to_owned()))
        .collect()
}

fn strip_structural_newlines(body: &str) -> Option<(String, usize)> {
    let bytes = body.as_bytes();
    let mut output = String::with_capacity(body.len());
    let mut markers = 0usize;
    let mut pos = 0usize;
    while pos < bytes.len() {
        if bytes[pos] == b'\r' || bytes[pos] == b'\n' {
            let crlf = bytes[pos] == b'\r' && bytes.get(pos + 1) == Some(&b'\n');
            if pos == 0 || bytes[pos - 1] != b'%' {
                return None;
            }
            output.pop();
            markers += 1;
            pos += if crlf { 2 } else { 1 };
        } else {
            let ch = body[pos..].chars().next()?;
            output.push(ch);
            pos += ch.len_utf8();
        }
    }
    (markers > 0).then_some((output, markers))
}

fn structural_environment_is_formatted(
    source: &str,
    definition: &MacroDefinition,
    config: &crate::CompiledConfig,
) -> bool {
    if definition.bodies.len() != 2 {
        return false;
    }
    let first = &definition.bodies[0];
    let second = &definition.bodies[1];
    let Some((begin, begin_markers)) = strip_structural_newlines(&source[first.clone()]) else {
        return false;
    };
    let Some((end, end_markers)) = strip_structural_newlines(&source[second.clone()]) else {
        return false;
    };
    let prefix = &source[..first.start];
    let gap = &source[first.end..second.start];
    let normalized = format!("{prefix}{begin}{gap}{end}");
    let normalized_first = first.start..first.start + begin.len();
    let normalized_second_start = normalized_first.end + gap.len();
    let normalized_definition = MacroDefinition {
        bodies: vec![
            normalized_first,
            normalized_second_start..normalized_second_start + end.len(),
        ],
        ..definition.clone()
    };
    let selected = structural_environment_breaks(&normalized, &normalized_definition, config);
    !selected.is_empty() && selected.len() == begin_markers + end_markers
}

fn format_macro_definitions_parsed<'s>(
    source: &'s str,
    config: &crate::CompiledConfig,
    definitions: Vec<MacroDefinition>,
) -> Result<Cow<'s, str>, FormatError> {
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    let mut structural_definitions = HashSet::new();
    for definition in &definitions {
        let selected = structural_environment_breaks(source, definition, config);
        if !selected.is_empty() {
            structural_definitions.insert(definition.start);
            edits.extend(selected);
        } else if structural_environment_is_formatted(source, definition, config) {
            structural_definitions.insert(definition.start);
        }
    }
    if !definitions.iter().any(|definition| {
        definition
            .bodies
            .iter()
            .any(|body| source[body.clone()].contains('\n'))
    }) && structural_definitions.is_empty()
    {
        return Ok(Cow::Borrowed(source));
    }
    let needs_indentation = definitions.iter().any(|definition| {
        !structural_definitions.contains(&definition.start)
            && definition
                .bodies
                .iter()
                .any(|body| source[body.clone()].contains('\n'))
    });
    let inner = needs_indentation
        .then(|| macro_indent_config(config))
        .transpose()?;
    let mut pending: Vec<_> = definitions.into_iter().rev().collect();
    while let Some(definition) = pending.pop() {
        if structural_definitions.contains(&definition.start) {
            continue;
        }
        // An inline declaration shares its line's indentation with preceding
        // executable text. Reindenting its closing line would move the next
        // declaration's apparent base and cause cascading changes on later
        // passes. Leave these bodies to the enclosing code printer.
        if !source[line_start(source, definition.start)..definition.start]
            .trim_matches([' ', '\t'])
            .is_empty()
        {
            continue;
        }
        if !definition
            .bodies
            .iter()
            .any(|body| source[body.clone()].contains('\n'))
        {
            continue;
        }
        let (synthetic, markers) = macro_body_fragment(source, &definition);
        let mut parsing = crate::parse_context::ParseContext::new(
            inner.as_ref().expect("multiline macro indentation config"),
        );
        let Ok(parsed) = parsing.snapshot(&synthetic, true, true) else {
            if definition.bodies.len() > 1 && definition.environment.is_some() {
                for body in &definition.bodies {
                    if source[body.clone()].contains('\n') {
                        pending.push(MacroDefinition {
                            bodies: vec![body.clone()],
                            ..definition.clone()
                        });
                    }
                }
            }
            continue;
        };
        let protected = parsed.protected.clone();
        let Some(opaque_lines) = macro_opaque_lines(&synthetic, &markers, parsed) else {
            continue;
        };
        let Ok(formatted) = crate::layout::indent_after_arguments(
            &synthetic,
            inner.as_ref().expect("multiline macro indentation config"),
            crate::FileKind::Tex,
            &mut parsing,
            &[],
        ) else {
            continue;
        };
        collect_macro_indent_edits(
            source,
            &definition,
            markers,
            &formatted,
            &protected,
            &opaque_lines,
            &mut edits,
        );
    }
    let mut plan = crate::edit_plan::EditPlan::new();
    for (range, text) in edits {
        plan.replace(range, text);
    }
    plan.apply_borrowing_with_last_start_wins(source)
}

fn protected_special_end(
    pos: usize,
    config: &Config,
    matches: &[SpecialMatches],
) -> Result<Option<usize>, FormatError> {
    for (index, rule) in config
        .syntax
        .special
        .iter()
        .enumerate()
        .filter(|(_, r)| r.verbatim)
    {
        if let Some(begin_end) = at_match(&matches[index].begin, pos) {
            let mut cursor = begin_end;
            let mut depth = 1usize;
            loop {
                let end = next_match(&matches[index].end, cursor).ok_or_else(|| {
                    FormatError::Syntax(format!("unclosed protected special block {:?}", rule.name))
                })?;
                let begin = if rule.nested {
                    next_match(&matches[index].begin, cursor)
                        .filter(|begin| begin.start < end.start)
                } else {
                    None
                };
                if let Some(begin) = begin {
                    depth += 1;
                    cursor = begin.end;
                } else {
                    depth -= 1;
                    cursor = end.end;
                    if depth == 0 {
                        break;
                    }
                }
            }
            return Ok(Some(cursor));
        }
    }
    Ok(None)
}

fn inferred_protected_environments(
    source: &str,
    config: &Config,
    protected: &[Range<usize>],
) -> Vec<String> {
    let mut names: Vec<_> = inferred_environment_protection(source, config, protected)
        .into_iter()
        .filter(|rule| rule.active.end == source.len())
        .map(|rule| rule.name)
        .collect();
    names.sort();
    names.dedup();
    names
}

#[derive(Clone)]
struct InferredEnvironmentProtection {
    name: String,
    active: Range<usize>,
}

fn may_reference_raw_reader(source: &str, config: &Config) -> bool {
    if source.contains("^^") {
        return true;
    }
    let environments: HashSet<_> = config
        .protect
        .environments
        .iter()
        .map(String::as_str)
        .collect();
    let commands: HashSet<_> = config
        .protect
        .commands
        .iter()
        .map(|name| name.trim_end_matches('*'))
        .collect();
    source.match_indices('\\').any(|(at, _)| {
        let Some((control, end)) = command_at(source, at) else {
            return true;
        };
        let name = control.trim_end_matches('*');
        commands.contains(name)
            || environments.contains(name)
            || matches!(name, "cprotect" | "icprotect")
            || name
                .strip_prefix("end")
                .is_some_and(|inner| environments.contains(inner))
            || config.protect.dynamic_catcodes
                && matches!(
                    name,
                    "catcode" | "obeyspaces" | "obeylines" | "scantokens" | "endlinechar"
                )
            || config.protect.expl3 && name == "ExplSyntaxOn"
            || name == "begin"
                && env_after_command(source, name, end)
                    .is_none_or(|(env, _, _)| environments.contains(env))
    })
}

fn inferred_environment_protection(
    source: &str,
    config: &Config,
    protected: &[Range<usize>],
) -> Vec<InferredEnvironmentProtection> {
    if !may_reference_raw_reader(source, config) || !possible_environment_effects(source) {
        return Vec::new();
    }
    // Expl3 changes the treatment of spaces and control names while retaining
    // ordinary declaration grammar. Expose those declarations, keeping raw
    // readers, disabled regions and independent catcode changes protected.
    let exposed;
    let protected = if config.protect.expl3
        && protected.iter().any(|range| {
            command_at(source, range.start).is_some_and(|(name, _)| name == "ExplSyntaxOn")
        }) {
        let mut declaration_config = config.clone();
        declaration_config.protect.expl3 = false;
        exposed = protected_ranges_basic(source, &declaration_config)
            .unwrap_or_else(|_| protected.to_vec());
        &exposed
    } else {
        protected
    };
    let model = crate::source_model::SourceModel::for_definition_scan(source, config, protected);
    let definitions = macro_definitions_from_model(source, &model);
    let environments: HashSet<_> = definitions
        .iter()
        .filter_map(|definition| definition.environment.as_deref())
        .collect();
    if environments.is_empty() {
        return Vec::new();
    }
    let mut body_config = config.clone();
    // Inspect syntax-changing commands themselves without treating their
    // definition bodies as a dynamic document suffix. Literal text and nested
    // definitions retain the usual protection.
    body_config.protect.dynamic_catcodes = false;
    body_config.protect.expl3 = false;
    let mut dependencies: HashMap<String, HashSet<String>> = HashMap::new();
    let mut dangerous = HashSet::new();
    let mut effects = HashMap::new();
    for name in &config.protect.environments {
        dangerous.insert(format!("environment:{name}"));
        dangerous.insert(format!("command:{name}"));
        dangerous.insert(format!("command:end{name}"));
    }
    for name in &config.protect.commands {
        dangerous.insert(format!("command:{}", name.trim_end_matches('*')));
    }
    let mut pending_definitions = Vec::new();
    let mut commands = HashMap::<&str, Vec<&MacroDefinition>>::new();
    for definition in &definitions {
        if definition.environment.is_some() {
            pending_definitions.push(definition);
        } else if let Some(command) = definition.command.as_deref() {
            commands.entry(command).or_default().push(definition);
        }
    }
    while let Some(definition) = pending_definitions.pop() {
        let target = if let Some(name) = &definition.environment {
            format!("environment:{name}")
        } else if let Some(name) = &definition.command {
            format!("command:{name}")
        } else {
            continue;
        };
        let (direct, bases) =
            definition_reader_dependencies(source, definition, config, &body_config, &environments);
        if direct {
            dangerous.insert(target.clone());
        }
        for base in &bases {
            if let Some(more) = base
                .strip_prefix("command:")
                .and_then(|name| commands.remove(name))
            {
                pending_definitions.extend(more);
            }
        }
        dependencies
            .entry(target)
            .or_default()
            .extend(bases.iter().cloned());
        if definition.environment.is_some() {
            effects.insert(definition.start, (direct, bases));
        }
    }
    let mut dependents = HashMap::<&str, Vec<&str>>::new();
    for (name, bases) in &dependencies {
        for base in bases {
            dependents.entry(base).or_default().push(name);
        }
    }
    // Propagate each sensitivity fact along its outgoing edges once. A long
    // reversed chain must not require another full map scan per definition.
    let mut pending: std::collections::VecDeque<_> = dangerous.iter().cloned().collect();
    while let Some(base) = pending.pop_front() {
        if let Some(names) = dependents.get(base.as_str()) {
            for &name in names {
                if dangerous.insert(name.to_owned()) {
                    pending.push_back(name.to_owned());
                }
            }
        }
    }
    if !environments
        .iter()
        .any(|name| dangerous.contains(&format!("environment:{name}")))
    {
        return Vec::new();
    }
    scoped_environment_protection(source, &model, &definitions, &effects, &dangerous)
}

fn definition_reader_dependencies(
    source: &str,
    definition: &MacroDefinition,
    config: &Config,
    body_config: &Config,
    environments: &HashSet<&str>,
) -> (bool, HashSet<String>) {
    let mut body = String::new();
    for range in &definition.bodies {
        body.push_str(&source[range.clone()]);
        body.push('\n');
    }
    let literal = protected_ranges_basic(&body, body_config).unwrap_or_default();
    let mut bases = HashSet::new();
    let mut direct = false;
    let mut pos = 0usize;
    while pos < body.len() {
        let index = literal.partition_point(|range| range.end <= pos);
        if let Some(range) = literal.get(index).filter(|range| range.start <= pos) {
            if let Some((name, begin, _)) = env_at(&body, range.start) {
                if begin {
                    bases.insert(format!("environment:{name}"));
                }
            } else if let Some((name, _)) = command_at(&body, range.start) {
                bases.insert(format!("command:{}", name.trim_end_matches('*')));
            }
            pos = range.end;
            continue;
        }
        match body.as_bytes()[pos] {
            b'%' => pos = line_end(&body, pos),
            b'\\' => {
                let Some((name, end)) = command_at(&body, pos) else {
                    break;
                };
                let name = name.trim_end_matches('*');
                if config.protect.dynamic_catcodes
                    && matches!(
                        name,
                        "catcode" | "obeyspaces" | "obeylines" | "scantokens" | "endlinechar"
                    )
                    || config.protect.expl3 && name == "ExplSyntaxOn"
                {
                    direct = true;
                }
                if let Some((name, begin, finish)) = env_at(&body, pos) {
                    if begin {
                        bases.insert(format!("environment:{name}"));
                    }
                    pos = finish;
                    continue;
                }
                bases.insert(format!("command:{name}"));
                if environments.contains(name) {
                    bases.insert(format!("environment:{name}"));
                }
                if let Some(name) = name.strip_prefix("end")
                    && environments.contains(name)
                {
                    bases.insert(format!("environment:{name}"));
                }
                pos = end;
            }
            _ => {
                pos += body[pos..]
                    .chars()
                    .next()
                    .expect("valid position")
                    .len_utf8();
            }
        }
    }
    (direct, bases)
}

enum ProtectionScope {
    Enter(String),
    Leave(String),
}

fn environment_protection_scope(
    source: &str,
    token: &crate::source_model::SourceToken,
    cursor: &mut usize,
) -> Option<ProtectionScope> {
    match token.kind {
        crate::source_model::SourceTokenKind::OpenGroup => {
            Some(ProtectionScope::Enter("}".to_owned()))
        }
        crate::source_model::SourceTokenKind::CloseGroup => {
            Some(ProtectionScope::Leave("}".to_owned()))
        }
        crate::source_model::SourceTokenKind::Control => {
            let (name, end) = token.control(source)?;
            *cursor = end;
            if let Some(finish) = primitive_data_end(source, name, end)
                .or_else(|| test_operand_end(source, name, end))
                .or_else(|| let_declaration_end(source, name, end))
            {
                *cursor = finish;
                return None;
            }
            if let Some((environment, begin, finish)) = env_at(source, token.span.start) {
                *cursor = finish;
                if begin {
                    Some(ProtectionScope::Enter(format!("environment:{environment}")))
                } else {
                    Some(ProtectionScope::Leave(format!("environment:{environment}")))
                }
            } else {
                match name {
                    "bgroup" => Some(ProtectionScope::Enter("}".to_owned())),
                    "egroup" => Some(ProtectionScope::Leave("}".to_owned())),
                    "begingroup" | "group_begin:" => {
                        Some(ProtectionScope::Enter("endgroup".to_owned()))
                    }
                    "endgroup" | "group_end:" => {
                        Some(ProtectionScope::Leave("endgroup".to_owned()))
                    }
                    _ => None,
                }
            }
        }
        _ => None,
    }
}

fn scoped_environment_protection(
    source: &str,
    model: &crate::source_model::SourceModel,
    definitions: &[MacroDefinition],
    effects: &HashMap<usize, (bool, HashSet<String>)>,
    dangerous: &HashSet<String>,
) -> Vec<InferredEnvironmentProtection> {
    let mut bindings = HashMap::new();
    let mut rules: Vec<InferredEnvironmentProtection> = Vec::new();
    let mut active = HashMap::new();
    let mut scopes: Vec<(String, HashMap<String, Option<bool>>)> = Vec::new();
    let mut definitions = definitions.iter().peekable();
    let mut conditions: Vec<_> = model
        .conditionals()
        .iter()
        .map(|c| c.span.clone())
        .collect();
    conditions.sort_by_key(|span| span.start);
    let mut conditions = conditions.iter().peekable();
    let mut condition_ends = std::collections::BinaryHeap::new();
    let mut cursor = 0;
    for token in model.tokens() {
        if token.span.start < cursor {
            continue;
        }
        let at = token.span.start;
        while condition_ends
            .peek()
            .is_some_and(|&std::cmp::Reverse(end)| end <= at)
        {
            condition_ends.pop();
        }
        while conditions.peek().is_some_and(|span| span.start <= at) {
            condition_ends.push(std::cmp::Reverse(
                conditions.next().expect("conditional span").end,
            ));
        }
        while definitions
            .peek()
            .is_some_and(|definition| definition.start < at)
        {
            definitions.next();
        }
        if let Some(definition) = definitions
            .peek()
            .filter(|definition| definition.start == at)
        {
            if let Some(name) = &definition.environment {
                let provide = matches!(
                    definition.name.as_str(),
                    "provideenvironment" | "ProvideDocumentEnvironment"
                );
                if !provide || !bindings.contains_key(name) {
                    if let Some((_, changes)) = scopes.last_mut() {
                        changes
                            .entry(name.clone())
                            .or_insert_with(|| bindings.get(name).copied());
                    }
                    let sensitive = effects.get(&at).is_some_and(|(direct, bases)| {
                        *direct || bases.iter().any(|base| dangerous.contains(base))
                    }) || !condition_ends.is_empty()
                        && bindings.get(name) == Some(&true);
                    set_environment_protection(
                        name,
                        sensitive,
                        definition.end,
                        source.len(),
                        &mut bindings,
                        &mut active,
                        &mut rules,
                    );
                }
            }
            cursor = definition.end;
            definitions.next();
            continue;
        }
        let boundary = environment_protection_scope(source, token, &mut cursor);
        if let Some(ProtectionScope::Leave(close)) = &boundary
            && scopes.last().is_some_and(|(expected, _)| expected == close)
        {
            for (name, previous) in scopes.pop().expect("matching scope").1 {
                set_environment_protection(
                    &name,
                    previous.unwrap_or(false),
                    token.span.end,
                    source.len(),
                    &mut bindings,
                    &mut active,
                    &mut rules,
                );
                if previous.is_none() {
                    bindings.remove(&name);
                }
            }
        }
        if let Some(ProtectionScope::Enter(open)) = boundary {
            scopes.push((open, HashMap::new()));
        }
    }
    rules.retain(|rule| !rule.active.is_empty());
    rules
}

fn possible_environment_effects(source: &str) -> bool {
    if source.contains("^^") {
        return true;
    }
    if environment_definition_spellings()
        .find_iter(source)
        .any(|found| {
            let Some((name, end)) = command_at(source, found.start()) else {
                return true;
            };
            macro_body(source, name, end).is_none_or(|body| source[body].contains('\\'))
        })
    {
        return true;
    }
    source.match_indices(r"\csname").any(|(at, _)| {
        command_at(source, at).is_some_and(|(name, _)| name == "csname")
            && literal_csname(source, at).is_none()
    })
}

fn set_environment_protection(
    name: &str,
    sensitive: bool,
    at: usize,
    end: usize,
    bindings: &mut HashMap<String, bool>,
    active: &mut HashMap<String, usize>,
    rules: &mut Vec<InferredEnvironmentProtection>,
) {
    if let Some(index) = active.remove(name) {
        rules[index].active.end = at;
    }
    bindings.insert(name.to_owned(), sensitive);
    if sensitive {
        active.insert(name.to_owned(), rules.len());
        rules.push(InferredEnvironmentProtection {
            name: name.to_owned(),
            active: at..end,
        });
    }
}

/// An interval traversed by the protection scanner in its ordinary reader.
#[derive(Clone, Debug)]
pub(crate) struct ReaderWindow {
    pub(crate) span: Range<usize>,
    active: Vec<char>,
    code_punctuation: bool,
}

impl ReaderWindow {
    pub(crate) fn same_state(&self, other: &Self) -> bool {
        self.code_punctuation == other.code_punctuation
            && self.active.len() == other.active.len()
            && self.active.iter().all(|c| other.active.contains(c))
    }

    pub(crate) fn accepts(&self, text: &str) -> bool {
        !text.contains(|c| {
            matches!(c, '\\' | '%' | '^' | '`')
                || (self.code_punctuation && c == '!')
                || self.active.contains(&c)
        })
    }

    fn record(windows: &mut Vec<Self>, span: Range<usize>, active: &HashSet<char>, code: bool) {
        if let Some(last) = windows.last_mut()
            && last.span.end == span.start
            && last.code_punctuation == code
            && last.active.len() == active.len()
            && last.active.iter().all(|c| active.contains(c))
        {
            last.span.end = span.end;
        } else {
            windows.push(Self {
                span,
                active: active.iter().copied().collect(),
                code_punctuation: code,
            });
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RawReaderFacts<'a, 's> {
    pub(crate) tokens: &'a std::cell::RefCell<RawTokenStream<'s>>,
    pub(crate) loaders: Option<&'a crate::source_model::LoaderPositions>,
}

#[derive(Default)]
struct ReaderScan<'a, 's> {
    raw: Option<RawReaderFacts<'a, 's>>,
    tape: Option<&'a protection_tape::TapeFacts>,
    passive: Option<&'a passive_runs::PassiveRuns>,
    final_short_verbs: Option<&'a Cell<Vec<char>>>,
    file_endinput: Option<&'a Cell<Option<usize>>>,
    expl3: bool,
    windows: Option<&'a mut Vec<ReaderWindow>>,
}

/// Source regions whose original bytes must survive all formatting passes.
///
/// # Errors
/// Returns an error if syntax patterns cannot be compiled or the protection reader
/// cannot determine a required boundary, such as the end of a verbatim environment.
pub fn protected_ranges(source: &str, config: &Config) -> Result<Vec<Range<usize>>, FormatError> {
    protected_ranges_impl(source, config, None, None, ReaderScan::default())
}

/// Scans protected ranges using precompiled syntax matchers.
///
/// # Errors
/// Returns a reader or matcher error if a protected boundary cannot be determined.
pub(crate) fn protected_ranges_with_syntax(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
) -> Result<Vec<Range<usize>>, FormatError> {
    protected_ranges_impl(source, config, Some(compiled), None, ReaderScan::default())
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn final_short_verbs(source: &str, config: &Config) -> Option<Vec<char>> {
    let active = Cell::new(config.syntax.entry_short_verbs.clone());
    protected_ranges_impl(
        source,
        config,
        None,
        None,
        ReaderScan {
            final_short_verbs: Some(&active),
            ..Default::default()
        },
    )
    .ok()?;
    Some(active.into_inner())
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) fn file_endinput(source: &str, config: &Config) -> Result<Option<usize>, FormatError> {
    if !source.contains(r"\endinput") && !source.contains("^^") {
        return Ok(None);
    }
    let endinput = Cell::new(None);
    protected_ranges_impl(
        source,
        config,
        None,
        None,
        ReaderScan {
            file_endinput: Some(&endinput),
            ..Default::default()
        },
    )?;
    Ok(endinput.get())
}

pub(crate) fn protected_ranges_with_diagnostics(
    source: &str,
    config: &Config,
    compiled: Option<&CompiledSyntax>,
) -> Result<(Vec<Range<usize>>, Vec<crate::Diagnostic>), FormatError> {
    protection_snapshot(source, config, compiled, None, None)
}

/// Returns the protection ranges used for declaration export, discarding warnings.
///
/// # Errors
/// Propagates syntax compilation and protection reader failures.
#[doc(hidden)]
pub fn declaration_export_protection(
    source: &str,
    config: &Config,
    compiled: Option<&CompiledSyntax>,
) -> Result<Vec<Range<usize>>, FormatError> {
    protected_ranges_with_diagnostics(source, config, compiled).map(|(ranges, _)| ranges)
}

#[derive(Default)]
pub(crate) struct ExportProtectionCursor {
    markers: protection_tape::MarkerCursor,
    settled: Option<protection_checkpoint::ProtectionCheckpoint>,
    /// Settings of the last scan, kept while they keep matching so that a
    /// rescan under the same settings does not copy them again.
    config: Option<Arc<declarations::ProtectionConfig>>,
}

impl ExportProtectionCursor {
    pub(crate) fn ranges(
        &mut self,
        source: &str,
        previous_len: usize,
        config: &Config,
        raw: Option<RawReaderFacts<'_, '_>>,
    ) -> Result<Arc<Vec<Range<usize>>>, FormatError> {
        let candidates = self.markers.update(source, Some(previous_len));
        if raw.is_none()
            && let Some(prior) = self.settled.as_ref()
            && let Some(plan) = prior
                .validate_append(source, previous_len, config)
                .and_then(|append| append.plan(config))
        {
            let suffix = plan.suffix();
            let suffix_ranges = if plan.scan_bytes() == 0 {
                Vec::new()
            } else {
                protected_ranges_indexed(
                    suffix,
                    config,
                    None,
                    Some(&mut Vec::new()),
                    ReaderScan::default(),
                    None,
                )?
            };
            let ranges = plan.ranges(&prior.ranges, &suffix_ranges);
            #[cfg(debug_assertions)]
            debug_assert_eq!(
                &*ranges,
                &declaration_export_protection(source, config, None)?
            );
            let settings = self
                .config
                .as_ref()
                .filter(|settings| settings.matches(config))
                .cloned()
                .unwrap_or_else(|| Arc::new(config.into()));
            self.config = Some(Arc::clone(&settings));
            self.settled = Some(plan.finish(settings, Arc::clone(&ranges)));
            return Ok(ranges);
        }
        let scanned = protected_ranges_indexed(
            source,
            config,
            None,
            Some(&mut Vec::new()),
            ReaderScan {
                raw,
                ..Default::default()
            },
            candidates,
        );
        match scanned {
            Ok(ranges) => {
                let ranges = Arc::new(ranges);
                let settings = match &self.config {
                    Some(settings) if settings.matches(config) => Arc::clone(settings),
                    _ => Arc::new(config.into()),
                };
                self.config = Some(Arc::clone(&settings));
                let mut hasher = blake3::Hasher::new();
                hasher.update(source.as_bytes());
                let digest = hasher.finalize();
                self.settled = Some(protection_checkpoint::ProtectionCheckpoint::scanned(
                    source,
                    digest,
                    config,
                    settings,
                    Arc::clone(&ranges),
                    hasher,
                ));
                Ok(ranges)
            }
            Err(error) => {
                self.settled = None;
                Err(error)
            }
        }
    }

    /// The last successful scan, when it covers exactly these bytes and settings.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) fn settled(&self, source: &str, config: &Config) -> Option<Arc<Vec<Range<usize>>>> {
        let settled = self.settled.as_ref()?;
        settled
            .is_exact(source, config)
            .then(|| Arc::clone(&settled.ranges))
    }
}

pub(crate) fn protection_snapshot(
    source: &str,
    config: &Config,
    compiled: Option<&CompiledSyntax>,
    windows: Option<&mut Vec<ReaderWindow>>,
    raw: Option<RawReaderFacts<'_, '_>>,
) -> Result<(Vec<Range<usize>>, Vec<crate::Diagnostic>), FormatError> {
    let mut diagnostics = Vec::new();
    let ranges = protected_ranges_impl(
        source,
        config,
        compiled,
        Some(&mut diagnostics),
        ReaderScan {
            raw,
            expl3: false,
            tape: None,
            passive: None,
            final_short_verbs: None,
            file_endinput: None,
            windows,
        },
    )?;
    diagnostics.sort_by_key(|diagnostic| (diagnostic.span.start, diagnostic.span.end));
    diagnostics.dedup_by(|a, b| a.span == b.span && a.message == b.message);
    Ok((ranges, diagnostics))
}

pub(crate) fn protected_ranges_for_expl3_outer(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
) -> Result<Vec<Range<usize>>, FormatError> {
    protected_ranges_impl(
        source,
        config,
        Some(compiled),
        None,
        ReaderScan {
            raw: None,
            expl3: true,
            tape: None,
            passive: None,
            final_short_verbs: None,
            file_endinput: None,
            windows: None,
        },
    )
}

fn protected_ranges_impl(
    source: &str,
    config: &Config,
    compiled: Option<&CompiledSyntax>,
    diagnostics: Option<&mut Vec<crate::Diagnostic>>,
    scan: ReaderScan<'_, '_>,
) -> Result<Vec<Range<usize>>, FormatError> {
    protected_ranges_indexed(source, config, compiled, diagnostics, scan, None)
}

fn protected_ranges_indexed(
    source: &str,
    config: &Config,
    compiled: Option<&CompiledSyntax>,
    mut diagnostics: Option<&mut Vec<crate::Diagnostic>>,
    mut scan: ReaderScan<'_, '_>,
    candidates: Option<&protection_tape::Candidates>,
) -> Result<Vec<Range<usize>>, FormatError> {
    if let Some(open) = unclosed_leading_body(source, config) {
        return Err(FormatError::Syntax(format!(
            "unclosed declaration body at byte {open}"
        )));
    }
    let owned;
    let compiled = if let Some(compiled) = compiled {
        Some(compiled)
    } else if memchr::memchr2(b'\\', b'%', source.as_bytes()).is_some()
        || config.syntax.special.iter().any(|rule| rule.verbatim)
    {
        owned = compile(&config.syntax).map_err(FormatError::Syntax)?;
        Some(&owned)
    } else {
        None
    };
    let passive = candidates.and_then(|markers| markers.passive.as_ref().map(|(_, runs)| &**runs));
    let mut ranges = protected_ranges_with_inferred_environments(
        source,
        config,
        &[],
        None,
        compiled,
        diagnostics.as_deref_mut(),
        ReaderScan {
            raw: scan.raw,
            expl3: scan.expl3,
            tape: scan.tape,
            passive,
            final_short_verbs: scan.final_short_verbs,
            file_endinput: scan.file_endinput,
            windows: scan.windows.as_deref_mut(),
        },
    )?;
    // Only environment definitions with bodies can start an inferred raw
    // reader. Manuals often mention "environment" in ordinary prose.
    if candidates.map_or_else(
        || has_environment_definition_candidate(source, config, &ranges),
        |index| index.has_definition(source, config, &ranges),
    ) {
        let names = inferred_environment_protection(source, config, &ranges);
        if inferred_environment_opened(source, &names) {
            ranges = protected_ranges_with_inferred_environments(
                source,
                config,
                &names,
                None,
                compiled,
                diagnostics,
                scan,
            )?;
        }
    }
    if candidates.map_or_else(
        || has_conditional_environment_candidate(source, &ranges),
        |index| index.has_branch(source, &ranges),
    ) {
        if let (Some(grammar), Some(markers)) = (compiled, candidates) {
            let limit = markers.branch_limit(source, grammar);
            if limit == 0 {
                return Ok(ranges);
            }
            add_conditional_environment_protection_until(
                source,
                config,
                &mut ranges,
                grammar,
                limit,
            )?;
        } else {
            add_conditional_environment_protection(source, config, &mut ranges, compiled)?;
        }
    }
    Ok(ranges)
}

/// The reader consults inferred environments only at `\begin{name}` inside
/// the rule's active range. A document that never opens one there reads the
/// same way again, so the first pass stands. Translated input is analysed
/// through a mapped copy and is always read again.
fn inferred_environment_opened(source: &str, names: &[InferredEnvironmentProtection]) -> bool {
    !names.is_empty()
        && (source.contains("^^")
            || source.match_indices(r"\begin").any(|(at, opener)| {
                names.iter().any(|rule| rule.active.contains(&at))
                    && env_after_command(source, "begin", at + opener.len()).is_none_or(
                        |(name, _, _)| {
                            names
                                .iter()
                                .any(|rule| rule.name == name && rule.active.contains(&at))
                        },
                    )
            }))
}

fn environment_definition_spellings() -> &'static regex::Regex {
    static DEFINITIONS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"\\(?:(?:new|renew|lynew|provide)environment|",
            r"(?:New|Renew|Provide|Declare)DocumentEnvironment|(?:New|Renew)Environ)"
        ))
        .expect("environment definition spellings")
    });
    &DEFINITIONS
}

fn unclosed_leading_body(source: &str, config: &Config) -> Option<usize> {
    let start = source.len() - source.trim_start_matches([' ', '\t', '\n', '\r']).len();
    let (command, end) = command_at(source, start)?;
    let command = command.trim_end_matches('*');
    let body = if latex_macro_definition(command) {
        macro_body_start(source, command, end)?
    } else {
        crate::expl3_semantics::definition_body(source, command, end)?.start
    };
    (source.as_bytes().get(body) == Some(&b'{')
        && balanced_end(source, body, b'{', b'}').is_none()
        && !source.contains(['%', '^'])
        && config.syntax.special.is_empty()
        && config.syntax.command_pattern.is_none()
        && !config.syntax.commands.contains_key(command)
        && !config.syntax.environment_aliases.contains_key(command)
        && !config
            .syntax
            .inferred_environment_aliases
            .contains_key(command)
        && config.syntax.command_import_events.is_empty()
        && !config.protect.commands.iter().any(|name| name == command))
    .then_some(body)
}

fn has_environment_definition_candidate(
    source: &str,
    config: &Config,
    ranges: &[Range<usize>],
) -> bool {
    let mut expl3 = None;
    environment_definition_spellings()
        .find_iter(source)
        .any(|candidate| {
            !is_protected(candidate.start(), ranges)
                || config.protect.expl3
                    && *expl3.get_or_insert_with(|| source.contains(r"\ExplSyntaxOn"))
        })
}

fn protected_ranges_basic(source: &str, config: &Config) -> Result<Vec<Range<usize>>, FormatError> {
    protected_ranges_with_inferred_environments(
        source,
        config,
        &[],
        None,
        None,
        None,
        ReaderScan::default(),
    )
}

pub(crate) fn visual_header_bindings(
    source: &str,
    config: &Config,
    protected: &[Range<usize>],
) -> Result<HashMap<usize, bool>, FormatError> {
    let names = inferred_environment_protection(source, config, protected);
    let mut bindings = HashMap::new();
    protected_ranges_with_inferred_environments(
        source,
        config,
        &names,
        Some(&mut bindings),
        None,
        None,
        ReaderScan::default(),
    )?;
    Ok(bindings)
}

pub(crate) fn inferred_condition(name: &str, source: &str, end: usize) -> bool {
    let name = conditions::canonical_condition_control(name);
    primitive_condition(name)
        || name.starts_with("if")
            && ![
                "iff",
                "ifthenelse",
                "ifpatchable",
                "iftoggle",
                "ifboolexpr",
                "ifstrequal",
                "ifdef",
                "ifblank",
                "ifstrempty",
                "ifcsdef",
                "ifnumcomp",
                "ifdimcomp",
            ]
            .contains(&name)
            && source.as_bytes().get(skip_trivia(source, end)) != Some(&b'{')
            && crate::packages::command_signature(source, name, end).is_none()
}

pub(crate) fn short_verbatim_declaration(
    source: &str,
    name: &str,
    end: usize,
) -> Option<(char, bool, usize)> {
    let name = name.trim_end_matches('*');
    if !matches!(
        name,
        "MakeShortVerb"
            | "MakeSpecialShortVerb"
            | "DeleteShortVerb"
            | "DefineShortVerb"
            | "UndefineShortVerb"
            | "lstMakeShortInline"
            | "lstDeleteShortInline"
    ) {
        return None;
    }
    let mut start = skip_trivia(source, end);
    if name == "MakeSpecialShortVerb" {
        // newverbs takes the verbatim command itself before its delimiter.
        let after = if source.as_bytes().get(start) == Some(&b'{') {
            balanced_end(source, start, b'{', b'}')?
        } else {
            command_at(source, start)?.1
        };
        start = skip_trivia(source, after);
    }
    if source.as_bytes().get(start) == Some(&b'[')
        && matches!(
            name,
            "DefineShortVerb" | "UndefineShortVerb" | "lstMakeShortInline"
        )
    {
        start = skip_trivia(source, balanced_end(source, start, b'[', b']')?);
    }
    let (text, finish) = if source.as_bytes().get(start) == Some(&b'{') {
        let finish = balanced_end(source, start, b'{', b'}')?;
        (source[start + 1..finish - 1].trim(), finish)
    } else {
        let finish = if source.as_bytes().get(start) == Some(&b'\\') {
            command_at(source, start)?.1
        } else {
            start + source[start..].chars().next()?.len_utf8()
        };
        (&source[start..finish], finish)
    };
    let text = text.strip_prefix('\\').unwrap_or(text);
    let mut chars = text.chars();
    let delimiter = chars.next()?;
    (chars.next().is_none() && !delimiter.is_whitespace() && !"\\{}%".contains(delimiter))
        .then_some((
            delimiter,
            matches!(
                name,
                "MakeShortVerb" | "MakeSpecialShortVerb" | "DefineShortVerb" | "lstMakeShortInline"
            ),
            finish,
        ))
}

// Some branch-selecting macros return an opening primitive conditional. Keep
// the complete resulting conditional together; either branch has the same
// source extent even though its truth value requires macro expansion.
fn conditional_choice_end(source: &str, name: &str, end: usize) -> Option<usize> {
    let args = if name == "markdownIfOption" {
        crate::layout::signature_argument_ranges(source, end..source.len(), "mmm".bytes())
    } else {
        if !name.ends_with("TF") {
            return None;
        }
        let call = crate::code_layout::expl3::parse_call(source, name, end)?;
        call.arguments.into_iter().map(|arg| arg.range).collect()
    };
    if args.len() < 2 {
        return None;
    }
    for arg in &args[args.len() - 2..] {
        let mut text = source[arg.clone()].trim();
        if text.starts_with('{') && text.ends_with('}') {
            text = text[1..text.len() - 1].trim();
        }
        let (condition, finish) = command_at(text, 0)?;
        if finish != text.len()
            || !matches!(condition, "iftrue" | "iffalse" | "if_true:" | "if_false:")
        {
            return None;
        }
    }
    let mut cursor = args.last()?.end;
    let mut depth = 1usize;
    while cursor < source.len() {
        if source.as_bytes()[cursor] == b'%' {
            cursor = line_end(source, cursor);
            continue;
        }
        let Some((command, finish)) = command_at(source, cursor) else {
            cursor += source[cursor..].chars().next()?.len_utf8();
            continue;
        };
        if let Some(next) = primitive_data_end(source, command, finish)
            .or_else(|| delayed_data_end(source, command, finish))
            .or_else(|| let_declaration_end(source, command, finish))
        {
            cursor = next;
            continue;
        }
        let command = conditions::canonical_condition_control(command);
        if primitive_condition(command) {
            depth += 1;
        } else if command == "fi" {
            depth -= 1;
            if depth == 0 {
                return Some(finish);
            }
        }
        cursor = test_operand_end(source, command, finish).unwrap_or(finish);
    }
    None
}

fn terminal_branch(source: &str, start: usize, limit: usize) -> bool {
    let mut cursor = start;
    let mut terminal = false;
    while cursor < limit {
        cursor = skip_trivia(source, cursor);
        if cursor >= limit {
            break;
        }
        terminal = false;
        if let Some((name, end)) = command_at(source, cursor) {
            terminal = matches!(name, "endinput" | "stop" | "@@end" | "bye");
            cursor = delayed_data_end(source, name, end)
                .or_else(|| {
                    message_data_arguments(source, name, end)
                        .and_then(|args| args.last().map(|arg| arg.end))
                })
                .unwrap_or(end);
        } else {
            cursor = source.ceil_char_boundary(cursor + 1);
        }
    }
    terminal && cursor <= limit
}

fn terminal_argument_branches(source: &str, name: &str, end: usize) -> Vec<Range<usize>> {
    let shape = match name {
        "IfPackageLoadedTF" | "IfClassLoadedTF" | "IfFormatAtLeastTF" => "mmm",
        "IfPackageAtLeastTF" | "IfClassAtLeastTF" => "mmmm",
        _ => return Vec::new(),
    };
    let args = crate::layout::signature_argument_ranges(source, end..source.len(), shape.bytes());
    if args.len() != shape.len() {
        return Vec::new();
    }
    args[args.len() - 2..]
        .iter()
        .filter_map(|arg| {
            (source.as_bytes()[arg.start] == b'{'
                && terminal_branch(source, arg.start + 1, arg.end - 1))
            .then_some(arg.start + 1..arg.end - 1)
        })
        .collect()
}

fn terminal_else_branch(source: &str, start: usize) -> Option<usize> {
    let mut cursor = start;
    let mut depth = 0usize;
    while cursor < source.len() {
        cursor = skip_trivia(source, cursor);
        let Some((name, end)) = command_at(source, cursor) else {
            cursor += source.get(cursor..)?.chars().next()?.len_utf8();
            continue;
        };
        if let Some(finish) = delayed_data_end(source, name, end) {
            cursor = finish;
            continue;
        }
        if primitive_condition(name) || inferred_condition(name, source, end) {
            depth += 1;
        } else if name == "fi" {
            if depth == 0 {
                return terminal_branch(source, start, cursor).then_some(cursor);
            }
            depth -= 1;
        } else if matches!(name, "else" | "or") && depth == 0 {
            return None;
        }
        cursor = test_operand_end(source, name, end).unwrap_or(end);
    }
    None
}

pub(crate) fn opens_final_condition(body: &str) -> bool {
    let mut cursor = 0;
    let mut depth = 0usize;
    let mut final_open = false;
    let mut constructed_open = false;
    while cursor < body.len() {
        cursor = skip_trivia(body, cursor);
        if cursor == body.len() {
            break;
        }
        let Some((name, end)) = command_at(body, cursor) else {
            final_open = false;
            cursor = body.ceil_char_boundary(cursor + 1);
            continue;
        };
        if let Some(finish) = primitive_data_end(body, name, end)
            .or_else(|| delayed_data_end(body, name, end))
            .or_else(|| let_declaration_end(body, name, end))
        {
            cursor = finish;
            final_open = false;
            continue;
        }
        if matches!(name, "newif" | "ltx@newif" | "newife") {
            let target = skip_trivia(body, end);
            cursor = if command_at(body, target).is_some_and(|(name, _)| name == "csname") {
                constructed_operand_end(body, target).unwrap_or(end)
            } else {
                tex_token_end(body, target).unwrap_or(end)
            };
            final_open = false;
            continue;
        }
        if name == "csname"
            && let Some((target, finish)) = constructed_csname(body, cursor)
            && target.starts_with("if")
            && target.contains('#')
        {
            depth += 1;
            constructed_open = true;
            cursor = finish;
            continue;
        }
        let base = conditions::canonical_condition_control(name);
        final_open = primitive_condition(base) || inferred_condition(base, body, end);
        if final_open {
            depth += 1;
        } else if base == "fi" {
            let Some(next) = depth.checked_sub(1) else {
                return false;
            };
            depth = next;
        } else if matches!(base, "else" | "or") && depth == 0 {
            return false;
        }
        cursor = test_operand_end(body, name, end).unwrap_or(end);
    }
    (final_open || constructed_open) && depth == 1
}

fn conditional_environment_spellings() -> &'static regex::Regex {
    static MARKERS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\\(?:csname|else|or)").expect("conditional environment spellings")
    });
    &MARKERS
}

fn has_conditional_environment_candidate(source: &str, ranges: &[Range<usize>]) -> bool {
    conditional_environment_spellings()
        .find_iter(source)
        .any(|candidate| conditional_candidate_at(source, ranges, candidate.range()))
}

fn conditional_candidate_at(source: &str, ranges: &[Range<usize>], marker: Range<usize>) -> bool {
    let start = marker.start;
    &source[marker] == r"\csname"
        || !is_escaped(source, start)
            && !is_protected(start, ranges)
            && command_at(source, start).is_some_and(|(name, _)| matches!(name, "else" | "or"))
}

// A conditional can choose an environment which is closed in a later
// conditional. Track branch outcomes until the possible stacks agree again,
// then preserve that bounded interval. Ordinary balanced branches remain
// visible to the formatter, and errors outside an interval remain strict.
fn add_conditional_environment_protection(
    source: &str,
    config: &Config,
    ranges: &mut Vec<Range<usize>>,
    compiled: Option<&CompiledSyntax>,
) -> Result<(), FormatError> {
    let owned;
    let compiled = if let Some(compiled) = compiled {
        compiled
    } else {
        owned = compile(&config.syntax).map_err(FormatError::Syntax)?;
        &owned
    };
    add_conditional_environment_protection_until(source, config, ranges, compiled, source.len())
}

fn balanced_conditional_interval(
    source: &str,
    tokens: &[LayoutToken],
    start: usize,
    end: usize,
) -> bool {
    let mut groups = Vec::new();
    let mut math = Vec::new();
    let mut specials = Vec::new();
    let mut balanced = true;
    // Completed uncertain intervals are bounded in the
    // ordered token stream. Restrict validation to that
    // interval instead of visiting every file token again.
    let first = tokens.partition_point(|token| token.span.start < start);
    let last = tokens.partition_point(|token| token.span.end <= end);
    for candidate in &tokens[first..last] {
        match candidate.kind {
            TokenKind::OpenBrace => groups.push(false),
            TokenKind::CloseBrace => {
                balanced &= groups.pop() == Some(false);
            }
            TokenKind::Command => {
                match command_at(source, candidate.span.start)
                    .expect("command token")
                    .0
                {
                    "bgroup" => groups.push(false),
                    "begingroup" => groups.push(true),
                    "egroup" => balanced &= groups.pop() == Some(false),
                    "endgroup" => balanced &= groups.pop() == Some(true),
                    "[" => math.push("displayMath"),
                    "(" => math.push("inlineMath"),
                    "]" => balanced &= math.pop() == Some("displayMath"),
                    ")" => balanced &= math.pop() == Some("inlineMath"),
                    _ => (),
                }
            }
            TokenKind::Math => {
                let delimiter = if candidate.span.len() == 2 { "$$" } else { "$" };
                if math.last() == Some(&delimiter) {
                    math.pop();
                } else {
                    math.push(delimiter);
                }
            }
            TokenKind::SpecialBegin(rule) => specials.push(rule),
            TokenKind::SpecialEnd(rule) => {
                balanced &= specials.pop() == Some(rule);
            }
            _ => (),
        }
    }
    balanced && groups.is_empty() && math.is_empty() && specials.is_empty()
}

#[expect(
    clippy::too_many_lines,
    reason = "Conditional branches and environment stacks must advance together across the token stream."
)]
fn add_conditional_environment_protection_until(
    source: &str,
    config: &Config,
    ranges: &mut Vec<Range<usize>>,
    compiled: &CompiledSyntax,
    limit: usize,
) -> Result<(), FormatError> {
    let constructed_commands = constant_constructed_commands(source, config, ranges);
    let tokens = lex_with_constructed_commands::<LayoutToken>(
        source,
        config,
        compiled,
        ranges,
        &constructed_commands,
        None,
        limit,
    )?;
    let mut states = vec![Vec::<String>::new()];
    let mut branches: Vec<EnvironmentBranch> = Vec::new();
    let mut ambiguous = None;
    let mut additions = Vec::new();
    let mut known: HashSet<String> = config.syntax.conditions.iter().cloned().collect();
    let mut new_if = false;
    for token in &tokens {
        match token.kind {
            TokenKind::BeginEnvironment => {
                let (name, _, _) = token.environment_at(source).expect("environment token");
                for state in &mut states {
                    state.push(name.into());
                }
            }
            TokenKind::EndEnvironment => {
                let (name, _, _) = token.environment_at(source).expect("environment token");
                if !protection_branch::close_environment(&mut states, name, !branches.is_empty()) {
                    if !branches.is_empty() {
                        return Err(FormatError::Syntax(format!(
                            "unexpected \\end{{{name}}} in conditional branch at byte {}",
                            token.span.start
                        )));
                    }
                    break;
                }
            }
            TokenKind::Command => {
                let cached_constructed = constructed_commands.get(token.span.start);
                let literal_constructed = cached_constructed
                    .is_none()
                    .then(|| literal_csname(source, token.span.start))
                    .flatten();
                let constructed = cached_constructed.or(literal_constructed.as_ref());
                let name = constructed.map_or_else(
                    || {
                        command_at(source, token.span.start)
                            .expect("command token")
                            .0
                    },
                    |(name, _)| name.as_str(),
                );
                let base = conditions::canonical_condition_control(name.trim_end_matches('*'));
                if new_if {
                    known.insert(base.into());
                    new_if = false;
                } else if base == "newif" {
                    new_if = true;
                } else if base == "else" || base == "or" {
                    let Some(branch) = branches.last_mut() else {
                        break;
                    };
                    if !branch.switch(base, &mut states) {
                        break;
                    }
                } else if base == "fi" {
                    let Some(branch) = branches.pop() else {
                        break;
                    };
                    let start = branch.start;
                    states = branch.finish(states);
                    if states.len() > 32 {
                        break;
                    }
                    if states.len() > 1 {
                        ambiguous.get_or_insert_with(|| {
                            branches.first().map_or(start, |outer| outer.start)
                        });
                    } else if ambiguous
                        .is_some_and(|start| !branches.iter().any(|outer| outer.start >= start))
                    {
                        let start = ambiguous.take().expect("ambiguous environment interval");
                        let end = token.span.end;
                        if balanced_conditional_interval(source, &tokens, start, end) {
                            additions.push(start..end);
                        }
                    }
                } else if known.contains(base)
                    || inferred_condition(base, source, token.span.end)
                    || compiled
                        .condition
                        .as_ref()
                        .is_some_and(|regex| match regex.as_ref() {
                            CompiledRegex::Fast(re) => re.is_match(base),
                            CompiledRegex::Backtrack(re) => re.is_match(base).unwrap_or(false),
                        })
                {
                    branches.push(EnvironmentBranch::new(token.span.start, base, &states));
                }
            }
            _ => (),
        }
    }
    ranges.extend(additions);
    crate::ranges::merge_ranges(ranges);
    Ok(())
}

pub(crate) fn inferred_environment_end(
    source: &str,
    mut pos: usize,
    environment: &str,
    config: &Config,
) -> usize {
    let mut depth = 1usize;
    while pos < source.len() {
        match source.as_bytes()[pos] {
            b'%' => pos = line_end(source, pos),
            b'\\' => {
                let Some((command, end)) = command_at(source, pos) else {
                    break;
                };
                if let Some((name, begin, finish)) = env_at(source, pos) {
                    if name == environment {
                        if begin {
                            depth += 1;
                        } else {
                            depth -= 1;
                            if depth == 0 {
                                return finish;
                            }
                        }
                    }
                    pos = finish;
                } else if config
                    .protect
                    .commands
                    .iter()
                    .any(|name| name == command || name == command.trim_end_matches('*'))
                    || config
                        .syntax
                        .commands
                        .get(command.trim_end_matches('*'))
                        .is_some_and(|rule| rule.verbatim)
                {
                    pos = inline_end(source, command, end).unwrap_or(source.len());
                } else if command == "string" {
                    let next = skip_space(source, end);
                    pos = command_at(source, next).map_or_else(
                        || {
                            source[next..]
                                .chars()
                                .next()
                                .map_or(source.len(), |token| next + token.len_utf8())
                        },
                        |(_, finish)| finish,
                    );
                } else {
                    pos = end;
                }
            }
            _ => {
                pos += source[pos..]
                    .chars()
                    .next()
                    .expect("valid position")
                    .len_utf8();
            }
        }
    }
    // Changed catcodes can make normal comment or delimiter scanning
    // ambiguous. Preserve the remaining source when an end cannot be located.
    source.len()
}

pub(crate) const fn default_catcode(character: u32) -> u8 {
    match char::from_u32(character) {
        Some('\\') => 0,
        Some('{') => 1,
        Some('}') => 2,
        Some('$') => 3,
        Some('&') => 4,
        Some('\n' | '\r') => 5,
        Some('#') => 6,
        Some('^') => 7,
        Some('_') => 8,
        Some('\0') => 9,
        Some(' ' | '\t') => 10,
        Some('~') => 13,
        Some('%') => 14,
        Some('\u{7f}') => 15,
        Some(c) if c.is_ascii_alphabetic() => 11,
        _ => 12,
    }
}

// A previous use can assign to this dimension. In that case keep the
// conservative dynamic-catcode path instead of assuming its current value.
fn kernel_zero_dimension(prefix: &str) -> bool {
    let mut latex = false;
    let mut internal_names = false;
    for token in SourceTokens::new(prefix, &[]) {
        match token.control(prefix).map(|(name, _)| name) {
            Some("documentclass") => latex = true,
            Some("makeatletter") => internal_names = true,
            Some("makeatother") => internal_names = false,
            Some("z@") => return false,
            _ => {}
        }
    }
    latex && internal_names
}

fn literal_catcode_assignment(
    source: &str,
    end: usize,
    kernel_active: bool,
) -> Option<(u32, u8, usize)> {
    let (character, mut cursor) = literal_integer(source, end)?;
    let character = u32::try_from(character)
        .ok()
        .filter(|&c| char::from_u32(c).is_some())?;
    cursor = skip_trivia(source, cursor);
    if source.as_bytes().get(cursor) == Some(&b'=') {
        cursor += 1;
    }
    let (code, mut finish, complete) = if kernel_active
        && let Some(("active", finish)) = command_at(source, skip_trivia(source, cursor))
    {
        (13, finish, true)
    } else if let Some(("z@", finish)) = command_at(source, skip_trivia(source, cursor))
        && kernel_zero_dimension(&source[..end])
    {
        // LaTeX defines this dimension to be zero; a prior use could have assigned to it.
        (0, finish, true)
    } else {
        let (value, finish) = literal_integer(source, cursor).or_else(|| {
            // A comment immediately after the decimal code is the usual
            // end-of-line spelling in catcode setup blocks.
            let start = skip_trivia(source, cursor);
            let mut finish = start;
            while source
                .as_bytes()
                .get(finish)
                .is_some_and(u8::is_ascii_digit)
            {
                finish += 1;
            }
            (finish > start && source.as_bytes().get(finish) == Some(&b'%')).then(|| {
                source[start..finish]
                    .parse::<i64>()
                    .ok()
                    .map(|value| (value, finish))
            })?
        })?;
        (value, finish, false)
    };
    let code = u8::try_from(code).ok().filter(|&c| c <= 15)?;
    if !complete
        && source.as_bytes().get(finish) == Some(&b'\\')
        && !matches!(command_at(source, finish)?.0, "relax" | "catcode")
    {
        return None;
    }
    if source
        .as_bytes()
        .get(finish)
        .is_some_and(u8::is_ascii_whitespace)
    {
        finish += 1;
    }
    Some((character, code, finish))
}

pub(crate) fn catcode_assignment(
    source: &str,
    name: &str,
    end: usize,
    kernel_active: bool,
) -> Option<(u32, u8, usize)> {
    if name == "catcode" {
        return literal_catcode_assignment(source, end, kernel_active);
    }
    let value = crate::packages::code::catcode_value(name)?;
    let start = skip_trivia(source, end);
    let (character, finish) = if let Some((operand, finish)) = command_at(source, start) {
        let mut characters = operand.chars();
        let character = characters.next()?;
        if characters.next().is_some() {
            return None;
        }
        (character, finish)
    } else {
        let character = source.get(start..)?.chars().next()?;
        (character, start + character.len_utf8())
    };
    Some((character as u32, value, finish))
}

// Keep only the interval with altered tokenization. Explicit assignments are
// tracked individually; a local group restores its incoming catcodes. If the
// escape/group delimiters change or an assignment is dynamic, retain the
// suffix.
#[derive(Default)]
struct CatcodeScan<'a> {
    verbatim: Vec<crate::packages::environments::VerbatimDeclaration>,
    closed_scope: bool,
    literal_carets: Option<&'a mut Vec<usize>>,
}

struct CatcodeState {
    changed: HashMap<u32, u8>,
    nested: Vec<(String, HashMap<u32, u8>)>,
    can_restore_scope: bool,
    pending_global: bool,
    pending_conditions: Vec<usize>,
}

fn initial_catcodes(
    source: &str,
    name: &str,
    end: usize,
    kernel_active: bool,
) -> ControlFlow<usize, (HashMap<u32, u8>, usize)> {
    let mut changed = HashMap::new();
    let mut cursor = end;
    match name {
        _ if name == "catcode" || crate::packages::code::catcode_value(name).is_some() => {
            let Some((character, code, finish)) =
                catcode_assignment(source, name, end, kernel_active)
            else {
                return Break(source.len());
            };
            cursor = finish;
            if code == default_catcode(character) {
                return Break(finish);
            }
            if character == '\\' as u32
                || character == '{' as u32
                || character == '}' as u32
                || char::from_u32(character).is_some_and(|c| c.is_ascii_alphabetic())
            {
                return Break(source.len());
            }
            changed.insert(character, code);
        }
        "obeyspaces" => {
            changed.insert(' ' as u32, 13);
        }
        "obeylines" => {
            changed.insert('\n' as u32, 13);
            changed.insert('\r' as u32, 13);
        }
        "ExplSyntaxOn" => {
            changed.insert('_' as u32, 11);
            changed.insert(':' as u32, 11);
            changed.insert(' ' as u32, 9);
            changed.insert('\n' as u32, 9);
        }
        _ => return Break(source.len()),
    }
    Continue((changed, cursor))
}

fn catcode_definition_end(
    source: &str,
    finish: usize,
    changed: &HashMap<u32, u8>,
) -> Option<usize> {
    let mut next = finish;
    while next < source.len() {
        let token = source[next..].chars().next().expect("catcode token");
        let code = changed
            .get(&(token as u32))
            .copied()
            .unwrap_or_else(|| default_catcode(token as u32));
        if code == 1 {
            break;
        }
        if code == 0 {
            let (_, end) = control_after_escape(source, next + token.len_utf8())?;
            next = end;
        } else if code == 14 {
            next = line_end(source, next);
        } else {
            next += token.len_utf8();
        }
    }
    catcode_group_end(source, next, changed)
}

fn catcode_data_end(source: &str, command: &str, finish: usize) -> Option<usize> {
    primitive_data_end(source, command, finish)
        .or_else(|| let_declaration_end(source, command, finish))
        .or_else(|| primitive_literal_argument_end(source, command, finish))
        .or_else(|| {
            crate::expl3_semantics::definition_body(source, command, finish).map(|body| body.end)
        })
        .or_else(|| {
            inline_end(source, command, finish).filter(|_| matches!(command, "verb" | "verb*"))
        })
        .or_else(|| {
            macro_body(source, command, finish)
                .map(|body| body.end)
                .filter(|_| {
                    latex_macro_definition(command)
                        || matches!(command, "def" | "gdef" | "edef" | "xdef")
                })
        })
}

impl CatcodeState {
    fn assignment(
        &mut self,
        source: &str,
        c: char,
        command: &str,
        finish: usize,
        kernel_active: bool,
    ) -> ControlFlow<usize, usize> {
        if !self.pending_conditions.is_empty() {
            return Break(source.len());
        }
        let translated;
        let (assignment_source, assignment_end, base_offset) = if c != '\\' && c.is_ascii() {
            translated = source[finish..].replace(&format!("`{c}"), "`\\");
            (translated.as_str(), 0, finish)
        } else {
            (source, finish, 0)
        };
        let Some((character, value, relative_next)) =
            catcode_assignment(assignment_source, command, assignment_end, kernel_active)
        else {
            return Break(source.len());
        };
        let next = base_offset + relative_next;
        if self.pending_global {
            self.can_restore_scope = false;
            for (_, snapshot) in &mut self.nested {
                if value == default_catcode(character) {
                    snapshot.remove(&character);
                } else {
                    snapshot.insert(character, value);
                }
            }
        }
        self.pending_global = false;
        if value != default_catcode(character)
            && (character == '\\' as u32
                && !self
                    .changed
                    .iter()
                    .any(|(&character, &code)| character != '\\' as u32 && code == 0)
                || character == '{' as u32 && !self.changed.values().any(|&code| code == 1)
                || character == '}' as u32 && !self.changed.values().any(|&code| code == 2)
                || char::from_u32(character).is_some_and(|c| c.is_ascii_alphabetic()))
        {
            return Break(source.len());
        }
        if value == default_catcode(character) {
            self.changed.remove(&character);
        } else {
            self.changed.insert(character, value);
        }
        if self.changed.is_empty() && self.nested.is_empty() {
            return Break(next);
        }
        Continue(next)
    }

    fn group_command(
        &mut self,
        source: &str,
        command_range: Range<usize>,
        command: &str,
        c: char,
        scope: Option<&str>,
        scan: &mut CatcodeScan<'_>,
    ) -> ControlFlow<usize, usize> {
        let cursor = command_range.start;
        let finish = command_range.end;
        if let Some((environment, begin, next)) = env_at(source, cursor) {
            let terminator = format!("\\end{{{environment}}}");
            if begin {
                self.nested.push((terminator, self.changed.clone()));
            } else if self.pending_conditions.last() == Some(&self.nested.len()) {
                return Break(source.len());
            } else if self
                .nested
                .last()
                .is_some_and(|(end, _)| end == &terminator)
            {
                self.changed = self.nested.pop().expect("catcode scope").1;
            } else if self.nested.is_empty()
                && self.can_restore_scope
                && scope == Some(terminator.as_str())
            {
                return Break(cursor);
            } else {
                return Break(source.len());
            }
            return Continue(next);
        }
        if matches!(command, "begingroup" | "bgroup" | "group_begin:") {
            self.nested.push((
                if command == "group_begin:" {
                    "\\group_end:"
                } else if command == "begingroup" {
                    "\\endgroup"
                } else {
                    "\\egroup"
                }
                .into(),
                self.changed.clone(),
            ));
        } else if matches!(command, "endgroup" | "egroup" | "group_end:") {
            if self.pending_conditions.last() == Some(&self.nested.len()) {
                return Break(source.len());
            }
            let terminator = format!("\\{command}");
            if self
                .nested
                .last()
                .is_some_and(|(end, _)| end == &terminator)
            {
                self.changed = self.nested.pop().expect("catcode scope").1;
            } else if self.nested.is_empty()
                && self.can_restore_scope
                && scope == Some(terminator.as_str())
            {
                if c != '\\' {
                    scan.closed_scope = true;
                    return Break(finish);
                }
                return Break(cursor);
            } else {
                return Break(source.len());
            }
        }
        Continue(finish)
    }

    fn control(
        &mut self,
        source: &str,
        cursor: usize,
        c: char,
        context: &CatcodeContext<'_>,
        scan: &mut CatcodeScan<'_>,
    ) -> ControlFlow<usize, usize> {
        let Some((command, finish)) = control_after_escape(source, cursor + c.len_utf8()) else {
            return Break(source.len());
        };
        if command == "global" {
            self.pending_global = true;
            return Continue(finish);
        }
        if matches!(command, "long" | "outer" | "protected") {
            return Continue(finish);
        }
        if command == "catcode" || crate::packages::code::catcode_value(command).is_some() {
            return self.assignment(source, c, command, finish, context.kernel_active);
        }
        self.pending_global = false;
        // A kernel constant remains usable only while its source binding
        // is unchanged. Do not execute replacement text to recover a value.
        if context.kernel_active
            && (matches!(
                command,
                "def" | "gdef" | "edef" | "xdef" | "let" | "futurelet" | "chardef" | "mathchardef"
            ) && command_at(source, skip_trivia(source, finish))
                .is_some_and(|(target, _)| target == "active")
                || latex_macro_definition(command)
                    && context_macro_declaration(source, cursor, command, finish).is_some_and(
                        |declaration| !declaration.environment && declaration.name == "active",
                    ))
        {
            return Break(source.len());
        }
        if (c != '\\' || self.changed.values().any(|code| matches!(code, 1 | 2)))
            && matches!(command, "def" | "gdef" | "edef" | "xdef")
        {
            return catcode_definition_end(source, finish, &self.changed)
                .map_or(Break(source.len()), Continue);
        }
        if matches!(
            command,
            "obeylines" | "obeyspaces" | "scantokens" | "endlinechar" | "globaldefs"
        ) {
            return Break(source.len());
        }
        if command == "ExplSyntaxOn" {
            if context.name != "ExplSyntaxOn" || !self.pending_conditions.is_empty() {
                return Break(source.len());
            }
            return Continue(finish);
        }
        if command == "ExplSyntaxOff" {
            if context.name != "ExplSyntaxOn" || !self.pending_conditions.is_empty() {
                return Break(source.len());
            }
            if self.nested.is_empty() {
                return Break(finish);
            }
            for character in ['_', ':', ' ', '\n'] {
                self.changed.remove(&(character as u32));
            }
            return Continue(finish);
        }
        // Each possible branch must return to its entry scope. Balanced
        // argument groups and local groups do not delay catcode recovery.
        if primitive_condition(command) || inferred_condition(command, source, finish) {
            self.pending_conditions.push(self.nested.len());
            return Continue(primitive_test_end(source, command, finish).unwrap_or(finish));
        }
        // A temporary active punctuation character does not hide a top-level
        // FancyVerb declaration used after normal catcodes are restored.
        if self.nested.is_empty()
            && self.pending_conditions.is_empty()
            && matches!(
                command,
                "DefineVerbatimEnvironment"
                    | "CustomVerbatimEnvironment"
                    | "RecustomVerbatimEnvironment"
            )
            && self
                .changed
                .iter()
                .all(|(&ch, &code)| code == 13 && default_catcode(ch) == 12)
            && let Some(declaration) =
                crate::packages::code::source_declaration(source, command, finish)
        {
            scan.verbatim.push(declaration);
        }
        if let Some(next) = catcode_data_end(source, command, finish) {
            return Continue(next);
        }
        if matches!(command, "else" | "or" | "fi") {
            if self.pending_conditions.last() != Some(&self.nested.len()) {
                return Break(source.len());
            }
            if command == "fi" {
                self.pending_conditions.pop();
            }
            return Continue(finish);
        }
        self.group_command(source, cursor..finish, command, c, context.scope, scan)
    }
}

struct CatcodeContext<'a> {
    name: &'a str,
    scope: Option<&'a str>,
    kernel_active: bool,
}

fn dynamic_catcode_end(
    source: &str,
    name: &str,
    end: usize,
    scope: Option<&str>,
    global: bool,
    kernel_active: bool,
    scan: &mut CatcodeScan<'_>,
) -> usize {
    let (changed, mut cursor) = match initial_catcodes(source, name, end, kernel_active) {
        Continue(initial) => initial,
        Break(end) => return end,
    };
    let context = CatcodeContext {
        name,
        scope,
        kernel_active,
    };
    let mut state = CatcodeState {
        changed,
        nested: Vec::new(),
        can_restore_scope: !global,
        pending_global: false,
        pending_conditions: Vec::new(),
    };
    while cursor < source.len() {
        let c = source[cursor..].chars().next().expect("catcode token");
        let code = state
            .changed
            .get(&(c as u32))
            .copied()
            .unwrap_or_else(|| default_catcode(c as u32));
        if c == '^'
            && code != 7
            && source[cursor..].starts_with("^^")
            && let Some(carets) = &mut scan.literal_carets
        {
            carets.push(cursor);
        }
        if code == 14 {
            cursor = line_end(source, cursor);
            continue;
        }
        if code == 0 {
            match state.control(source, cursor, c, &context, scan) {
                Continue(next) => {
                    cursor = next;
                    continue;
                }
                Break(end) => return end,
            }
        }
        if code == 1 {
            state.nested.push(("}".into(), state.changed.clone()));
        } else if code == 2 {
            if state.pending_conditions.last() == Some(&state.nested.len()) {
                return source.len();
            }
            if state.nested.last().is_some_and(|(end, _)| end == "}") {
                state.changed = state.nested.pop().expect("catcode scope").1;
            } else if state.nested.is_empty() && state.can_restore_scope && scope == Some("}") {
                if c != '}' {
                    scan.closed_scope = true;
                    return cursor + c.len_utf8();
                }
                return cursor;
            } else {
                return source.len();
            }
        }
        cursor += c.len_utf8();
    }
    source.len()
}

/// Find a delayed definition body while its escape character differs from the
/// ordinary source grammar. The interval is preserved, including all spelling.
fn catcode_group_end(source: &str, start: usize, codes: &HashMap<u32, u8>) -> Option<usize> {
    let mut depth = 0usize;
    let mut cursor = start;
    while cursor < source.len() {
        let character = source[cursor..].chars().next()?;
        let code = codes
            .get(&(character as u32))
            .copied()
            .unwrap_or_else(|| default_catcode(character as u32));
        match code {
            0 => {
                cursor = control_after_escape(source, cursor + character.len_utf8())?.1;
                continue;
            }
            14 => {
                cursor = line_end(source, cursor);
                continue;
            }
            1 => depth += 1,
            2 => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(cursor + character.len_utf8());
                }
            }
            _ => (),
        }
        cursor += character.len_utf8();
    }
    None
}

// Read the argument under the temporary catcodes, before @firstofone
// executes its leading endgroup and restores ordinary tokenization.
fn retokenized_firstofone_end(source: &str, after_begin: usize) -> Option<usize> {
    let mut cursor = skip_trivia(source, after_begin);
    let mut codes = HashMap::new();
    while let Some(("@makeother", end)) = command_at(source, cursor) {
        let operand = skip_space(source, end);
        let symbol = source[operand..].strip_prefix('\\')?;
        let (character, width) = if let Some(rest) = symbol.strip_prefix("^^") {
            let byte = *rest.as_bytes().first()?;
            if !byte.is_ascii_uppercase() {
                return None;
            }
            (char::from(byte - 64), 3)
        } else {
            let ch = symbol.chars().next()?;
            if ch.is_alphabetic() {
                return None;
            }
            (ch, ch.len_utf8())
        };
        codes.insert(character as u32, 12);
        cursor = operand + 1 + width;
        cursor = if codes.contains_key(&u32::from('%')) {
            skip_space(source, cursor)
        } else {
            skip_trivia(source, cursor)
        };
    }
    if codes.is_empty() {
        return None;
    }
    let ("@firstofone", end) = command_at(source, cursor)? else {
        return None;
    };
    let open = skip_space(source, end);
    if source.as_bytes().get(open) != Some(&b'{') {
        return None;
    }
    let first = if codes.contains_key(&u32::from('%')) {
        skip_space(source, open + 1)
    } else {
        skip_trivia(source, open + 1)
    };
    let ("endgroup", _) = command_at(source, first)? else {
        return None;
    };
    catcode_group_end(source, open, &codes)
}

fn protected_ranges_with_inferred_environments(
    source: &str,
    config: &Config,
    inferred_environments: &[InferredEnvironmentProtection],
    mut visual_headers: Option<&mut HashMap<usize, bool>>,
    compiled: Option<&CompiledSyntax>,
    mut diagnostics: Option<&mut Vec<crate::Diagnostic>>,
    mut scan: ReaderScan<'_, '_>,
) -> Result<Vec<Range<usize>>, FormatError> {
    if source.contains("^^")
        && let Some(ranges) = translated_protected_ranges(
            source,
            config,
            inferred_environments,
            visual_headers.as_deref_mut(),
            compiled,
            diagnostics.as_deref_mut(),
            &mut scan,
        )?
    {
        return Ok(ranges);
    }
    protected_ranges_with_inferred_environments_inner(
        source,
        config,
        inferred_environments,
        visual_headers,
        compiled,
        diagnostics,
        scan,
    )
}

fn translated_line_protection(
    document: &SourceDocument,
    ranges: &[Range<usize>],
    dynamic_catcodes: bool,
    source_ranges: &mut Vec<Range<usize>>,
    diagnostics: &mut Vec<crate::Diagnostic>,
) -> Option<Vec<Range<usize>>> {
    let source = document.as_str();
    let analysis = document.analysis_text();
    let mut translated_tokens = SourceTokens::mapped(document, ranges);
    let literal_blocks = verbatim_blocks_with_ranges(analysis, ranges);
    let mut translated_token = translated_tokens.next();
    let mut translated_lines = Vec::new();
    for translated in document.translated_ranges() {
        while translated_token
            .as_ref()
            .is_some_and(|token| token.analysis.end <= translated.start)
        {
            translated_token = translated_tokens.next();
        }
        let Some(token) = translated_token.as_ref().filter(|token| {
            token.analysis.start <= translated.start && translated.start < token.analysis.end
        }) else {
            continue;
        };
        let value = analysis.as_bytes()[translated.start];
        if value == b'%'
            && token.kind == SourceTokenKind::Comment
            && token.analysis.start == translated.start
        {
            let mut comment = token.source.clone();
            if source[comment.end..].starts_with("\r\n") {
                comment.end += 2;
            } else if source[comment.end..].starts_with('\n') {
                comment.end += 1;
            }
            source_ranges.push(comment);
            if dynamic_catcodes {
                let sequence = document.to_source_range(translated.clone())?;
                diagnostics.push(crate::Diagnostic {
                    severity: crate::Severity::Warning,
                    message: "TeX character translation line preserved for safe analysis".into(),
                    span: sequence,
                });
            }
            continue;
        }
        if token.kind == SourceTokenKind::Comment || value == b'\t' || !dynamic_catcodes {
            continue;
        }
        if token.kind == SourceTokenKind::Opaque
            && translation_is_in_literal(analysis, translated.start, ranges, &literal_blocks)
        {
            continue;
        }

        let sequence = document.to_source_range(translated.clone())?;
        let line = line_start(source, sequence.start)..line_end(source, sequence.end);
        if translated_lines.last() != Some(&line) {
            translated_lines.push(line);
        }
        diagnostics.push(crate::Diagnostic {
            severity: crate::Severity::Warning,
            message: "TeX character translation line preserved for safe analysis".into(),
            span: sequence,
        });
    }

    Some(translated_lines)
}

fn protection_document(
    source: &str,
    config: &Config,
    inferred_environments: &[InferredEnvironmentProtection],
    compiled: Option<&CompiledSyntax>,
    scan: &ReaderScan<'_, '_>,
) -> SourceDocument {
    let document = SourceDocument::new(source);
    // Classify literal payloads using their original delimiters. Translating
    // the payload first could consume the closing character of a verbatim
    // command, causing the virtual reader to reject otherwise valid input.
    if document.translated_ranges().is_empty() {
        document
    } else {
        let protected = protected_ranges_with_inferred_environments_inner(
            source,
            config,
            inferred_environments,
            None,
            compiled,
            None,
            ReaderScan {
                raw: scan.raw,
                expl3: scan.expl3,
                tape: scan.tape,
                passive: scan.passive,
                final_short_verbs: scan.final_short_verbs,
                file_endinput: scan.file_endinput,
                windows: None,
            },
        )
        .unwrap_or_default();
        preserve_literal_translations(document, &protected)
    }
}

fn translated_environment_scopes(
    document: &SourceDocument,
    inferred_environments: &[InferredEnvironmentProtection],
) -> Option<Vec<InferredEnvironmentProtection>> {
    inferred_environments
        .iter()
        .map(|inferred| {
            Some(InferredEnvironmentProtection {
                name: inferred.name.clone(),
                active: document.to_analysis_range(inferred.active.clone())?,
            })
        })
        .collect()
}

fn translated_protected_ranges(
    source: &str,
    config: &Config,
    inferred_environments: &[InferredEnvironmentProtection],
    mut visual_headers: Option<&mut HashMap<usize, bool>>,
    compiled: Option<&CompiledSyntax>,
    mut diagnostics: Option<&mut Vec<crate::Diagnostic>>,
    scan: &mut ReaderScan<'_, '_>,
) -> Result<Option<Vec<Range<usize>>>, FormatError> {
    let document = protection_document(source, config, inferred_environments, compiled, scan);
    let analysis = document.analysis_text();
    if analysis == source {
        return Ok(None);
    }

    let Some(analysis_inferred_environments) =
        translated_environment_scopes(&document, inferred_environments)
    else {
        return Ok(None);
    };

    let mut analysis_headers = HashMap::new();
    let mut analysis_diagnostics = Vec::new();
    let mut analysis_windows = Vec::new();
    let source_endinput = scan.file_endinput.map(Cell::get);
    if let Some(file_endinput) = scan.file_endinput {
        file_endinput.set(None);
    }
    let ranges = protected_ranges_with_inferred_environments_inner(
        analysis,
        config,
        &analysis_inferred_environments,
        visual_headers.is_some().then_some(&mut analysis_headers),
        compiled,
        diagnostics.is_some().then_some(&mut analysis_diagnostics),
        ReaderScan {
            raw: None,
            expl3: scan.expl3,
            tape: None,
            passive: None,
            final_short_verbs: scan.final_short_verbs,
            file_endinput: scan.file_endinput,
            windows: scan.windows.is_some().then_some(&mut analysis_windows),
        },
    )
    .map_err(|error| translated_syntax_error(&document, error))?;
    if let Some(file_endinput) = scan.file_endinput {
        let translated_endinput = file_endinput
            .get()
            .and_then(|offset| document.to_source_offset(offset));
        file_endinput.set(translated_endinput.or_else(|| source_endinput.flatten()));
    }

    let Some(mut source_ranges) = ranges
        .iter()
        .cloned()
        .map(|range| document.to_source_range(range))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };

    let mut translation_diagnostics = Vec::new();
    let Some(translated_lines) = translated_line_protection(
        &document,
        &ranges,
        config.protect.dynamic_catcodes,
        &mut source_ranges,
        &mut translation_diagnostics,
    ) else {
        return Ok(None);
    };
    if !translated_lines.is_empty() {
        protect_translated_structure(
            &document,
            config,
            &ranges,
            &translated_lines,
            &mut source_ranges,
        )?;
        source_ranges.extend(translated_lines);
    }

    let Some(mapped_headers) = analysis_headers
        .into_iter()
        .map(|(offset, value)| Some((document.to_source_offset(offset)?, value)))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };

    let Some(mapped_diagnostics) = analysis_diagnostics
        .into_iter()
        .map(|mut diagnostic| {
            diagnostic.span = document.to_source_range(diagnostic.span.clone())?;
            Some(diagnostic)
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };

    if let Some(headers) = visual_headers.as_mut() {
        headers.extend(mapped_headers);
    }
    if let Some(windows) = scan.windows.as_deref_mut() {
        remap_reader_windows(&document, analysis_windows, windows);
    }
    if let Some(diagnostics) = diagnostics.as_mut() {
        diagnostics.extend(mapped_diagnostics);
        diagnostics.extend(translation_diagnostics);
    }

    crate::ranges::merge_ranges(&mut source_ranges);
    Ok(Some(source_ranges))
}

fn remap_reader_windows(
    document: &SourceDocument,
    analysis_windows: Vec<ReaderWindow>,
    windows: &mut Vec<ReaderWindow>,
) {
    // An encoded delimiter may change the grammar inside its physical
    // line. Keep the next wholly unchanged reader interval as a checkpoint.
    windows.clear();
    let translated = document.translated_ranges();
    for mut window in analysis_windows {
        let i = translated.partition_point(|r| r.end <= window.span.start);
        if translated.get(i).is_none_or(|r| r.start >= window.span.end)
            && let Some(raw) = document.to_source_range(window.span.clone())
        {
            window.span = raw;
            windows.push(window);
        }
    }
}

/// Error messages can identify both the failing token and its opener.
fn translated_syntax_error(document: &SourceDocument, error: FormatError) -> FormatError {
    error.map_byte_offsets(|at| document.to_source_offset(at))
}

/// A raw line hidden for a TeX character translation may contain one end of
/// a group, environment, conditional, or math block. Preserve its virtual
/// partner as well, up to the byte where the outer parser regains its state.
fn protect_translated_structure(
    document: &SourceDocument,
    config: &Config,
    protected: &[Range<usize>],
    source_lines: &[Range<usize>],
    output: &mut Vec<Range<usize>>,
) -> Result<(), FormatError> {
    let translated = document.analysis_text();
    let lines: Vec<_> = source_lines
        .iter()
        .filter_map(|line| document.to_analysis_range(line.clone()))
        .collect();
    let Ok(config) = crate::CompiledConfig::new(config.clone()) else {
        return Ok(());
    };
    let analysis =
        crate::source_analysis::SourceAnalysis::new(translated, &config.config, protected);
    let tokens = lex_with_analysis(
        translated,
        &config.config,
        &config.syntax,
        protected,
        &analysis,
    )
    .map_err(|error| translated_syntax_error(document, error))?;
    let blocks = match blocks_from_tokens(translated, &config, protected, &analysis, &tokens) {
        Ok(blocks) => blocks,
        Err(error) => {
            // An escaped character or a printed example can require preserving
            // its line without introducing a virtual structural boundary.
            let structural_translation = document.translated_ranges().iter().any(|range| {
                if !overlaps(range, &lines) {
                    return false;
                }
                let i = tokens.partition_point(|token| token.span.end <= range.start);
                tokens.get(i).is_some_and(|token| match token.kind {
                    TokenKind::BeginEnvironment
                    | TokenKind::EndEnvironment
                    | TokenKind::OpenBrace
                    | TokenKind::CloseBrace
                    | TokenKind::Math
                    | TokenKind::SpecialBegin(_)
                    | TokenKind::SpecialMiddle(_)
                    | TokenKind::SpecialEnd(_) => true,
                    TokenKind::Command => {
                        command_at(translated, token.span.start).is_some_and(|(name, _)| {
                            is_condition_command(name, &config.config)
                                || matches!(
                                    name,
                                    "else"
                                        | "or"
                                        | "fi"
                                        | "begingroup"
                                        | "endgroup"
                                        | "bgroup"
                                        | "egroup"
                                        | "loop"
                                        | "repeat"
                                )
                        })
                    }
                    _ => false,
                })
            });
            return if structural_translation {
                Err(translated_syntax_error(document, error))
            } else {
                Ok(())
            };
        }
    };
    extend_hidden_boundaries(&blocks, &lines, |span| {
        if let Some(raw) = document.to_source_range(span) {
            output.push(raw);
        }
    });
    Ok(())
}

fn extend_hidden_boundaries(
    blocks: &[SharedBlock],
    lines: &[Range<usize>],
    mut preserve: impl FnMut(Range<usize>),
) {
    for block in blocks {
        if block.begin.is_empty() || block.end.is_empty() {
            continue;
        }
        let span = block.begin.start..block.end.end;
        // A pair already contained in a single hidden line needs no extension.
        let first = lines.partition_point(|line| line.end <= span.start);
        let Some(line) = lines.get(first).filter(|line| line.start < span.end) else {
            continue;
        };
        if line.start <= span.start && span.end <= line.end {
            continue;
        }
        if overlaps(&block.begin, lines)
            || overlaps(&block.end, lines)
            || block
                .branches
                .iter()
                .any(|(_, branch)| overlaps(branch, lines))
        {
            preserve(span);
        }
    }
}

pub(crate) fn preserve_literal_translations(
    document: SourceDocument,
    protected: &[Range<usize>],
) -> SourceDocument {
    if !document.as_str().contains("^^") || document.translated_ranges().is_empty() {
        return document;
    }
    let blocks = verbatim_blocks_with_ranges(document.as_str(), protected);
    let source = document.as_str();
    let mut caret_literals = Vec::new();
    for range in protected {
        let Some(("catcode", end)) = command_at(source, range.start) else {
            continue;
        };
        if !source[range.clone()].contains("^^") {
            continue;
        }
        // An executed, isolated assignment starts this lexical protection
        // range. A locally redefined \active cannot supply the kernel constant.
        let prefix = &source[..range.start];
        let kernel_active = !prefix.contains(r"\active")
            || !SourceTokens::new(prefix, &[]).any(|token| {
                token
                    .control(prefix)
                    .is_some_and(|(name, _)| name == "active")
            });
        if let Some((character, code, _)) = literal_catcode_assignment(source, end, kernel_active)
            && character == '^' as u32
            && code != 7
        {
            dynamic_catcode_end(
                &source[..range.end],
                "catcode",
                end,
                None,
                false,
                kernel_active,
                &mut CatcodeScan {
                    literal_carets: Some(&mut caret_literals),
                    ..Default::default()
                },
            );
        }
    }
    // A control word itself may acquire its escape or letters through ^^.
    // Its verbatim reader then consumes the delimiter in the raw input.
    let analysis = document.analysis_text();
    let mut inline = Vec::new();
    if document
        .translated_ranges()
        .iter()
        .any(|r| b"\\verb*".contains(&analysis.as_bytes()[r.start]))
        && analysis.contains("\\verb")
    {
        for token in SourceTokens::new(analysis, &[]) {
            if let Some((name, end)) = token.control(analysis)
                && name.trim_end_matches('*') == "verb"
                && let Some(raw) = document.to_source_range(token.span.clone())
                && raw.len() != token.span.len()
                && let Some(at) = document.to_source_offset(end)
                && let Some(end) = inline_end(document.as_str(), name, at)
            {
                inline.push(at..end);
            }
        }
    }
    let sequences: Vec<_> = document
        .translated_ranges()
        .iter()
        .filter_map(|range| document.to_source_range(range.clone()))
        .filter(|r| {
            caret_literals.binary_search(&r.start).is_ok()
                || overlaps(r, &inline)
                || translation_is_in_literal(document.as_str(), r.start, protected, &blocks)
        })
        .collect();
    document.with_literal_sequences(&sequences)
}

fn translation_is_in_literal(
    source: &str,
    position: usize,
    protected: &[Range<usize>],
    literal_blocks: &[SharedBlock],
) -> bool {
    if literal_blocks
        .iter()
        .any(|block| block.begin.start <= position && position < block.end.end)
    {
        return true;
    }
    let range_index = protected.partition_point(|range| range.end <= position);
    let Some(range) = protected
        .get(range_index)
        .filter(|range| range.start <= position)
    else {
        return false;
    };
    let mut cursor = range.start;
    let literal = &source[range.clone()];
    if let Some((name, end)) = command_at(source, range.start)
        && (name.starts_with("start") || matches!(name, "type" | "typ"))
        && context_verbatim::document(source)
        && context_verbatim::literal_reader_end(source, name, end)
            .is_some_and(|finish| end <= position && position < finish && finish <= range.end)
    {
        return true;
    }
    if let Some(delimiter) = literal.chars().next()
        && !delimiter.is_alphanumeric()
        && !delimiter.is_whitespace()
        && !matches!(delimiter, '\\' | '%' | '^' | '{' | '}')
        && let Some(body) = literal
            .strip_prefix(delimiter)
            .and_then(|tail| tail.strip_suffix(delimiter))
        && !body.contains(['\r', '\n'])
        && !body.contains(delimiter)
        && position >= range.start + delimiter.len_utf8()
    {
        return true;
    }
    while cursor < position {
        let Some(relative) = source[cursor..position].find('\\') else {
            break;
        };
        let command_start = cursor + relative;
        if let Some((name, end)) = command_at(source, command_start) {
            let base = name.trim_end_matches('*');
            if (base == "verb"
                || crate::packages::code::INLINE_CODE_COMMANDS.contains(&base)
                || crate::packages::code_environments::INLINE_VERBATIM_COMMANDS.contains(&base))
                && inline_end(source, name, end).is_some_and(|finish| position < finish)
            {
                return true;
            }
            cursor = end.max(command_start + 1);
        } else {
            cursor = command_start + 1;
        }
    }
    false
}

#[derive(Default)]
struct ForeachGroups {
    raw_boundary: usize,
    all: Option<HashMap<usize, usize>>,
}

impl ForeachGroups {
    fn end(
        &mut self,
        source: &str,
        start: usize,
        raw: Option<&mut RawTokenStream<'_>>,
    ) -> Option<usize> {
        if self.all.is_none() && start >= self.raw_boundary {
            let mut cursor = self.raw_boundary;
            while let Some(offset) = memchr::memchr(b'%', &source.as_bytes()[cursor..start]) {
                let percent = cursor + offset;
                if is_escaped(source, percent) {
                    cursor = percent + 1;
                } else {
                    cursor = line_end(source, percent);
                    if cursor > start {
                        break;
                    }
                }
            }
            if cursor <= start
                && !is_escaped(source, start)
                && let Some(end) = balanced_end(source, start, b'{', b'}')
            {
                self.raw_boundary = end;
                return Some(end);
            }
        }
        self.all
            .get_or_insert_with(|| {
                raw.map_or_else(
                    || {
                        crate::source_model::SourceModel::literal_group_ends(SourceTokens::new(
                            source,
                            &[],
                        ))
                    },
                    |raw| {
                        crate::source_model::SourceModel::literal_group_ends(
                            raw.complete().iter().cloned(),
                        )
                    },
                )
            })
            .get(&start)
            .copied()
    }
}

#[derive(Clone, Copy)]
enum CatcodeTerminator<'a> {
    Fixed(&'static str),
    Environment(&'a str),
}

impl CatcodeTerminator<'_> {
    fn spelling(self) -> Cow<'static, str> {
        match self {
            Self::Fixed(text) => Cow::Borrowed(text),
            Self::Environment(name) => Cow::Owned(format!("\\end{{{name}}}")),
        }
    }
}

fn reader_restart_end(
    source: &str,
    name: &str,
    end: usize,
    config: &Config,
    bindings: &arguments::SignatureBindings,
    environment: &str,
    context: &crate::packages::context::InvocationContext<'_>,
) -> Option<usize> {
    use crate::source_model::Replacement;
    let restart = bindings.restart_meaning(name, false).or_else(|| {
        (name == "Vbreak" && context.has_package("altverse"))
            .then_some(&Replacement::RestartArgument)
    })?;
    if context.environment() != Some(environment)
        || config.syntax.commands.contains_key(name)
        || config.syntax.environment_aliases.contains_key(name)
        || config.protect.commands.iter().any(|entry| entry == name)
    {
        return None;
    }
    restart.restart_end(source, end, environment, config, |key, outer| {
        bindings.restart_meaning(key, outer)
    })
}

fn inline_reader_end(
    source: &str,
    name: &str,
    end: usize,
    bindings: &arguments::SignatureBindings,
    package_context: &crate::packages::ContextIndex,
    pos: usize,
) -> Option<usize> {
    let base = unstarred(name);
    if let Some(kind) = bindings.inline_code(base) {
        let position = end - usize::from(kind.accepts_star_delimiter() && name.ends_with('*'));
        // A reader passed as a single token (e.g. \link{\sample}) does
        // not take its enclosing argument's closing brace as a delimiter.
        if source.as_bytes().get(skip_space(source, position)) == Some(&b'}')
            && let Some(prefix) = source[..pos].trim_end().strip_suffix('{')
            && !is_escaped(source, prefix.len())
        {
            return None;
        }
        return crate::packages::code::generated_inline_end(source, kind, position);
    }
    if crate::packages::code::is_pythontex_inline(base)
        && !bindings.contains(false, base)
        && package_context.at(pos).has_package("pythontex")
    {
        // The lexer includes a trailing * in the name. Here * can
        // itself be the PythonTeX literal delimiter.
        crate::packages::code::pythontex_inline_end(
            source,
            base,
            end - usize::from(name.ends_with('*') && !base.is_empty()),
        )
    } else if matches!(base, "VerbatimCopy" | "setOutputDir")
        && !bindings.contains(false, base)
        && package_context.at(pos).has_package("verbatimcopy")
    {
        crate::packages::code::verbatim_copy_end(
            source,
            base,
            end - usize::from(name.ends_with('*')),
        )
    } else if matches!(
        base,
        "hll"
            | "pyth"
            | "KKverb"
            | "LatexCode"
            | "BashCode"
            | "PythonCode"
            | "HTMLCode"
            | "PDInline"
            | "tdoclatexin"
            | "tdoccodein"
    ) && !bindings.contains(false, base)
    {
        crate::packages::listing_wrappers::inline_end(
            source,
            base,
            end - usize::from(name.ends_with('*')),
            &package_context.at(pos),
        )
    } else {
        None
    }
}

fn verbatim_environment_end(
    source: &str,
    name: &str,
    opening: Range<usize>,
    listing_header: Option<&str>,
    terminator_kind: Option<crate::packages::environments::VerbatimTerminator>,
    context: &crate::packages::context::InvocationContext<'_>,
) -> Result<usize, FormatError> {
    use crate::packages::environments::VerbatimTerminator;
    let pos = opening.start;
    let finish = opening.end;
    let finish = listing_header
        .or_else(|| crate::packages::listing_wrappers::header_signature(name))
        .and_then(|signature| {
            // A leading bracket on the first code line of a
            // listings wrapper can be part of the payload.
            let limit = if signature == "o" {
                line_end(source, finish)
            } else {
                source.len()
            };
            crate::layout::signature_argument_ranges(source, finish..limit, signature.bytes())
                .last()
                .map(|range| range.end)
        })
        .unwrap_or(finish);
    let terminator = format!("\\end{{{name}}}");
    let comment_reader = name == "comment" && terminator_kind.is_none();
    let strict_comment = comment_reader && {
        let strict = context.package_position("comment");
        strict.is_some() && strict >= context.package_position("verbatim")
    };
    let line_delimited =
        strict_comment || terminator_kind == Some(VerbatimTerminator::UnindentedLine);
    let indented_line_delimited = listing_header.is_some()
        && crate::packages::listing_wrappers::is_terminal_listing(name)
        || crate::packages::lua::is_line_delimited_environment(name)
        || crate::packages::code_environments::is_line_delimited_environment(name)
        || crate::packages::code::is_line_delimited_environment(name)
        || terminator_kind == Some(VerbatimTerminator::IndentedLine);
    let end = if name == "ebnf" && listing_header.is_some()
        || name == "xy" && context.has_package("xy")
    {
        // Both DSLs read TeX tokens, including comments and balanced groups.
        tokenized_environment_end(source, finish, name, true)
    } else if crate::packages::code::obeys_tex_command_boundaries(name) {
        tokenized_environment_end(source, finish, name, false)
    } else if crate::packages::visual_languages::has_exact_line_end(name) {
        crate::packages::visual_languages::exact_line_end(source, finish, name)
    } else if indented_line_delimited || comment_reader && !strict_comment {
        line_delimited_environment_end(source, finish, &terminator)
    } else {
        source[finish..]
            .match_indices(&terminator)
            .find(|(offset, _)| {
                let start = finish + offset;
                !line_delimited
                    || ((start == 0 || source.as_bytes().get(start - 1) == Some(&b'\n'))
                        && source[start + terminator.len()..line_end(source, start)]
                            .trim_end_matches(['\r', '\n', ' '])
                            .is_empty())
            })
            .map(|(i, _)| finish + i + terminator.len())
    }
    .ok_or_else(|| {
        if name == "comment"
            && line_delimited
            && let Some(end) = line_delimited_environment_end(source, finish, &terminator)
        {
            let start = end - terminator.len();
            if line_start(source, start) != start {
                return FormatError::Syntax(format!(
                    "comment.sty requires \\end{{comment}} at column 1; indented \
                        terminator at byte {start}"
                ));
            }
        }
        FormatError::Syntax(format!(
            "unclosed verbatim environment {name:?} at byte {pos}"
        ))
    })?;
    let end = if crate::packages::code_environments::ignores_end_line_tail(name)
        || crate::packages::visual_languages::ignores_end_line_tail(name)
    {
        line_end(source, end)
    } else {
        end
    };
    Ok(end)
}

fn extend_skipped_environments(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
    skipped_environments: Vec<(usize, Range<usize>)>,
    ranges: &mut Vec<Range<usize>>,
) -> Result<(), FormatError> {
    if skipped_environments.is_empty() {
        return Ok(());
    }
    crate::ranges::merge_ranges(ranges);
    let tokens = lex_ranges::<LayoutToken>(source, config, compiled, ranges)?;
    let mut pending = skipped_environments.into_iter().peekable();
    let mut opens = Vec::new();
    for token in &tokens {
        let skip = pending.next_if(|(at, _)| *at == token.span.start);
        match token.kind {
            TokenKind::BeginEnvironment => opens.push(skip),
            TokenKind::EndEnvironment => {
                if let Some(Some((opening, skipped))) = opens.pop()
                    && env_at(source, opening).map(|env| env.0)
                        == token.environment_at(source).map(|env| env.0)
                {
                    ranges.push(skipped.start..token.span.end.max(skipped.end));
                }
            }
            TokenKind::Protected => {
                if let Some((_, skipped)) = skip {
                    ranges.push(skipped.start..skipped.end.max(token.span.end));
                }
            }
            _ => (),
        }
    }
    Ok(())
}

fn extend_legacy_line_protection(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
    mut legacy_lines: Vec<Range<usize>>,
    ranges: &mut Vec<Range<usize>>,
) -> Result<(), FormatError> {
    if legacy_lines.is_empty() {
        return Ok(());
    }
    crate::ranges::merge_ranges(ranges);
    let options = crate::CompiledConfig::new(config.clone())
        .map_err(|error| FormatError::Syntax(error.to_string()))?;
    let analysis = crate::source_analysis::SourceAnalysis::new(source, config, ranges);
    let tokens = lex_with_analysis(source, config, compiled, ranges, &analysis)?;
    match blocks_from_tokens(source, &options, ranges, &analysis, &tokens) {
        Ok(blocks) => {
            let mut boundaries = Vec::new();
            extend_hidden_boundaries(&blocks, &legacy_lines, |span| boundaries.push(span));
            legacy_lines.extend(boundaries);
        }
        Err(error) => {
            // Leave a diagnosed structural token visible to the ordinary
            // recovery pass, including a stray brace on an encoded line.
            if let Some(at) = error.byte_offset() {
                legacy_lines.retain(|line| !line.contains(&at));
            }
        }
    }
    ranges.extend(legacy_lines);
    Ok(())
}

fn environment_reader(
    signature: Option<&str>,
    body: &str,
    context: &crate::packages::context::InvocationContext<'_>,
) -> EnvironmentReader {
    let Some(shape) = signature.filter(|shape| !shape.is_empty() && !shape.contains('>')) else {
        return EnvironmentReader::Ordinary;
    };
    // Examine both actions: the end code can execute a slot stored by the
    // begin code. Plain m/o slots have the same discard rules as a macro.
    let mask = crate::source_model::stored_parameter_mask(body, context)
        | crate::source_model::discarded_parameter_mask("def", Some(shape), body);
    if mask == 0 {
        EnvironmentReader::Ordinary
    } else {
        EnvironmentReader::Data(mask)
    }
}

fn apply_short_verbatim_declarations(pending: &mut Vec<(char, bool)>, active: &mut HashSet<char>) {
    for (delimiter, enable) in pending.drain(..) {
        if enable {
            active.insert(delimiter);
        } else {
            active.remove(&delimiter);
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Reader, catcode, directive, and inferred-environment state is coordinated in one source-order protection scan."
)]
fn protected_ranges_with_inferred_environments_inner(
    source: &str,
    config: &Config,
    inferred_environments: &[InferredEnvironmentProtection],
    mut visual_headers: Option<&mut HashMap<usize, bool>>,
    compiled: Option<&CompiledSyntax>,
    mut diagnostics: Option<&mut Vec<crate::Diagnostic>>,
    mut scan: ReaderScan<'_, '_>,
) -> Result<Vec<Range<usize>>, FormatError> {
    use crate::packages::environments::VerbatimTerminator;

    let protect_expl3_bodies = scan.expl3;
    if let Some(windows) = &mut scan.windows {
        windows.clear();
    }
    if memchr::memchr2(b'\\', b'%', source.as_bytes()).is_none()
        && config.syntax.entry_short_verbs.is_empty()
        && !source.contains("^^")
        && !config.syntax.special.iter().any(|r| r.verbatim)
    {
        if let Some(windows) = &mut scan.windows
            && !source.is_empty()
        {
            windows.push(ReaderWindow {
                span: 0..source.len(),
                active: Vec::new(),
                code_punctuation: false,
            });
        }
        return Ok(Vec::new());
    }
    let owned;
    let compiled = if let Some(compiled) = compiled {
        compiled
    } else {
        owned = compile(&config.syntax).map_err(FormatError::Syntax)?;
        &owned
    };
    let special_matches = special_matches(source, config, compiled, true)?;
    let translation_sequences = if config.protect.dynamic_catcodes && source.contains("^^") {
        source
            .match_indices("^^")
            .filter_map(|(start, _)| untranslated_character_sequence_at(source, start))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut ranges = Vec::new();
    let mut pos = 0usize;
    let mut translation_index = 0usize;
    let mut legacy_lines = Vec::new();
    let mut skipped_environments = Vec::new();
    let mut directives = FormatDirectiveState::default();
    let mut noindent: Vec<(&str, usize)> = Vec::new();
    let noindent_markers: Vec<_> = config
        .protect
        .no_indent_blocks
        .iter()
        .map(|name| {
            (
                name.as_str(),
                format!("\\begin{{{name}}}"),
                format!("\\end{{{name}}}"),
            )
        })
        .collect();
    let mut macro_ranges = Vec::new();
    let mut short_verbatim: HashSet<char> =
        config.syntax.entry_short_verbs.iter().copied().collect();
    let mut document_short_verbatim = Vec::new();
    let mut first_branch_class = None;
    let mut delayed_key_ranges = std::collections::BTreeMap::new();
    let owned_positions = (scan.raw.is_none()
        && crate::source_model::SourceModel::has_anchored_loader_events(config))
    .then(|| crate::source_model::SourceModel::loader_positions(source, None));
    let loader_positions = scan
        .raw
        .and_then(|raw| raw.loaders)
        .or(owned_positions.as_ref());
    let mut package_context = crate::packages::ContextIndex::with_config(config, loader_positions);
    if [
        "ltxdoc",
        "l3doc",
        "ltxguide",
        "pgfmanual-en-macros",
        "compsci-shortverb",
    ]
    .iter()
    .any(|name| package_context.at(0).has_package(name))
    {
        short_verbatim.insert('|');
    }
    let mut pending_branches = std::collections::BTreeMap::new();
    let mut branch_ends = std::collections::BinaryHeap::new();
    let mut xparse_bindings = arguments::SignatureBindings::default();
    let mut environment_readers = EnvironmentReaders::default();
    let mut command_imports =
        crate::source_model::SourceModel::command_imports(source, config, loader_positions)
            .peekable();
    let mut environment_imports = config
        .syntax
        .environment_argument_events
        .iter()
        .filter(|event| !event.arguments.is_empty())
        .filter_map(|event| {
            let at = crate::source_model::SourceModel::import_offset(
                source,
                event.at,
                event.loader.as_ref(),
                loader_positions,
            )?;
            Some((at, &event.arguments))
        })
        .peekable();
    let mut package_verbatim = HashMap::new();
    let mut verbatim_imports = config
        .syntax
        .verbatim_environment_events
        .iter()
        .filter_map(|event| {
            let at = crate::source_model::SourceModel::import_offset(
                source,
                event.at,
                event.loader.as_ref(),
                loader_positions,
            )?;
            Some((at, &event.environments))
        })
        .peekable();
    let mut package_commands_redefined = protection_tape::RedefinedCommands::default();
    let mut scoped_environments = protection_tape::ScopedEnvironments::default();
    let mut visual_overrides = crate::packages::visual_languages::Overrides::default();
    let mut conditional_bindings = ConditionalBindings::default();
    let mut catcode_scopes: Vec<(CatcodeTerminator<'_>, bool, usize)> = Vec::new();
    let has_double_shift = source.contains("$$");
    let mut inline_tikz_start = None;
    let mut tikz_text_openings = HashSet::new();
    let has_path_command = source.contains(r"\path");
    let mut pitex_verbatim = HashSet::new();
    let context_document = context_verbatim::document(source);
    let mut kkverb_delimiters = ("|".to_owned(), "|".to_owned());
    let mut knowledge_variants: HashMap<String, Vec<Vec<String>>> = HashMap::new();
    let mut knowledge_literal_styles = HashSet::<String>::new();
    let mut active_conditions: Vec<ActiveCondition> = Vec::new();
    let mut conditional_loops = Vec::new();
    let mut case_list_delimiters = HashSet::new();
    let mut foreach_variables = HashMap::<&str, usize>::new();
    let mut foreach_groups = ForeachGroups::default();
    let mut pending_unless = false;
    let mut input_end = source.len();
    let mut raw_tokens = scan.raw.map(|raw| raw.tokens.borrow_mut());
    let mut raw_cursor = 0;
    let mut at_delimits_verb = false;
    let mut short_verb_line_end = 0;
    let passive = scan
        .tape
        .map(|facts| &facts.passive)
        .or(scan.passive)
        .filter(|_| scan.windows.is_none() && config.syntax.special.is_empty());
    while pos < input_end {
        while let Some((_, arguments)) = environment_imports.next_if(|(at, _)| *at <= pos) {
            for (name, rule) in arguments {
                let signature = rule
                    .as_ref()
                    .and_then(|rule| rule.signature.as_deref())
                    .and_then(xparse::Signature::parse);
                xparse_bindings.assign(true, name.clone(), signature, None, false);
                environment_readers.assign(catcode_scopes.len(), name, EnvironmentReader::Ordinary);
            }
        }
        while let Some((_, environments)) = verbatim_imports.next_if(|(at, _)| *at <= pos) {
            for (name, terminator) in environments {
                if let Some(terminator) = terminator {
                    package_verbatim.insert(name.clone(), *terminator);
                } else {
                    package_verbatim.remove(name);
                }
            }
        }
        while let Some((_, event)) = command_imports.next_if(|(at, _)| *at <= pos) {
            for (name, command) in &event.commands {
                if !config.syntax.commands.contains_key(name) {
                    xparse_bindings.import(name, command);
                }
            }
        }
        while pending_branches
            .first_key_value()
            .is_some_and(|(&start, _)| start <= pos)
        {
            if let Some((_, end)) = pending_branches.pop_first() {
                branch_ends.push(std::cmp::Reverse(end));
            }
        }
        while branch_ends
            .peek()
            .is_some_and(|&std::cmp::Reverse(end)| end <= pos)
        {
            branch_ends.pop();
        }
        if let Some(end) = delayed_key_ranges.remove(&pos) {
            ranges.push(pos..end);
            pos = end;
            continue;
        }
        if inline_tikz_start.is_some_and(|start| start < pos) {
            inline_tikz_start = None;
        }
        if let Some(range) = macro_ranges
            .last()
            .filter(|r: &&Range<usize>| r.start == pos)
        {
            ranges.push((*range).clone());
            pos = range.end;
            continue;
        }
        if case_list_delimiters.remove(&pos) {
            pos += 1;
            continue;
        }
        let c = source.as_bytes()[pos];
        let scan_drawing_math =
            has_double_shift && catcode_scopes.last().is_some_and(|scope| scope.1);
        if c == b'$'
            && scan_drawing_math
            && crate::packages::circuits_timing::empty_option_math(source, pos)
        {
            ranges.push(pos..pos + 2);
            pos += 2;
            continue;
        }
        if c != b'\\'
            && !scan_drawing_math
            && let Some(finish) = passive.and_then(|runs| runs.end(pos, input_end))
            && short_verbatim.is_empty()
            && !pending_unless
            && inline_tikz_start.is_none()
            && noindent.is_empty()
            && !directives.is_disabled()
            && case_list_delimiters.is_empty()
            && delayed_key_ranges.range(pos..finish).next().is_none()
            && macro_ranges
                .last()
                .is_none_or(|range| range.start < pos || range.start >= finish)
            && command_imports.peek().is_none_or(|(at, _)| *at >= finish)
            && verbatim_imports.peek().is_none_or(|(at, _)| *at >= finish)
            && environment_imports
                .peek()
                .is_none_or(|(at, _)| *at >= finish)
        {
            pos = finish;
            continue;
        }
        let character = source[pos..].chars().next().expect("source character");
        if c == b'!'
            && package_context.at(pos).has_package("codedescribe")
            && let Some(finish) = crate::packages::code::punctuation_code_end(source, pos)
        {
            ranges.push(pos..finish);
            pos = finish;
            continue;
        }
        if short_verbatim.contains(&character) && !directives.is_disabled() && noindent.is_empty() {
            let body = pos + character.len_utf8();
            if body >= short_verb_line_end {
                short_verb_line_end = line_end(source, body);
            }
            let mut limit = short_verb_line_end;
            if character == '|'
                && package_context.at(pos).has_package("compsci-shortverb")
                && package_context.at(pos).environment() == Some("command")
            {
                // In a collected manual entry the inline example can span
                // physical lines. Its continuation indentation is visible.
                while !source[body..limit].contains(character) && limit < source.len() {
                    let next = line_end(source, limit + 1);
                    if source[limit..next].trim().is_empty() {
                        break;
                    }
                    limit = next;
                }
            }
            if let Some(relative) = source[body..limit].find(character) {
                let finish = body + relative + character.len_utf8();
                ranges.push(pos..finish);
                pos = finish;
                continue;
            }
        }
        if let Some(end) =
            character_code_end(source, pos).filter(|_| follows_numeric_operator(source, pos))
        {
            ranges.push(pos..end);
            pos = end;
            continue;
        }
        if pending_unless && c != b'\\' && c != b'%' && !c.is_ascii_whitespace() {
            pending_unless = false;
        }
        // Disabled regions can contain arbitrary literal text, including incomplete
        // control sequences. Only their comment markers participate in scanning.
        if (directives.is_disabled() || !noindent.is_empty()) && c != b'%' {
            pos = memchr::memchr(b'%', &source.as_bytes()[pos..]).map_or(source.len(), |i| pos + i);
            continue;
        }
        if c == b'%' {
            if is_escaped(source, pos) {
                pos += 1;
                continue;
            }
            let finish = line_end(source, pos);
            let comment = source[pos + 1..finish].trim();
            let mut resume = directives.observe(source, pos, finish, &mut ranges);
            if resume > finish {
                let line = &source[finish..resume];
                let opening = finish + line.len() - line.trim_start_matches([' ', '\t']).len();
                if env_at(source, opening).is_some_and(|(_, begin, _)| begin) {
                    let skipped = ranges.pop().expect("standalone skip range");
                    skipped_environments.push((opening, skipped));
                    resume = finish;
                }
            }
            for (name, begin_marker, end_marker) in &noindent_markers {
                if comment.starts_with(begin_marker) {
                    noindent.push((name, line_start(source, pos)));
                }
                if comment.starts_with(end_marker)
                    && let Some(index) = noindent.iter().rposition(|(n, _)| n == name)
                {
                    let (_, start) = noindent.remove(index);
                    ranges.push(start..finish);
                }
            }
            pos = resume;
            continue;
        }
        if let Some(end) = protected_special_end(pos, config, &special_matches)? {
            ranges.push(pos..end);
            pos = end;
            continue;
        }
        if config.protect.dynamic_catcodes {
            let sequence_start = if source[pos..].starts_with("\\^^") {
                pos + 1
            } else {
                pos
            };
            if let Some(sequence) = untranslated_character_sequence_at(source, sequence_start) {
                let start = line_start(source, pos);
                let end = line_end(source, sequence.end);
                // Keep an 8-bit spelling opaque without assuming its encoding.
                // Scan the rest of its physical line so structural tokens can
                // be paired before the line itself becomes protected.
                let legacy =
                    source.as_bytes().get(sequence.start + 2).is_some_and(
                        |byte| matches!(byte, b'8'..=b'9' | b'a'..=b'f' | b'A'..=b'F'),
                    ) && sequence.len() == 4;
                if legacy {
                    if legacy_lines.last() != Some(&(start..end)) {
                        legacy_lines.push(start..end);
                    }
                    ranges.push(pos..sequence.end);
                    pos = sequence.end;
                } else {
                    ranges.push(start..end);
                    pos = end;
                }
                if let Some(diagnostics) = diagnostics.as_deref_mut() {
                    diagnostics.push(crate::Diagnostic {
                        severity: crate::Severity::Warning,
                        message: "TeX character translation line preserved for safe analysis"
                            .into(),
                        span: sequence,
                    });
                }
                continue;
            }
        }
        if c == b'\\' {
            // Reader jumps are monotone. A literal such as \verb|%| may end
            // inside a raw comment, in which case only the uncovered command
            // spelling needs to be read from the source again.
            let command = raw_tokens
                .as_deref_mut()
                .and_then(|raw| raw.control_at(pos, &mut raw_cursor))
                .or_else(|| command_at(source, pos))
                .map(|(name, end)| {
                    if let Some(suffix) = name.strip_prefix("verb")
                        && (suffix.starts_with(':') || at_delimits_verb && suffix.starts_with('@'))
                        && !xparse_bindings.contains(false, name)
                        && !config.syntax.commands.contains_key(name)
                    {
                        ("verb", pos + 5)
                    } else {
                        (name, end)
                    }
                });
            if let Some((name, end)) = command {
                if name == "begingroup"
                    && config.protect.dynamic_catcodes
                    && let Some(finish) = retokenized_firstofone_end(source, end)
                {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if matches!(name, "(" | "[")
                    && package_context.at(pos).has_package("axessibility")
                    && !config.syntax.commands.contains_key(name)
                    && !xparse_bindings.contains(false, name)
                    && let Some(finish) = xparse::until_end(
                        source,
                        end,
                        source.len(),
                        if name == "(" { r"\)" } else { r"\]" },
                    )
                {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                match name {
                    "makeatletter" => at_delimits_verb = false,
                    "makeatother" | "documentclass" => {
                        at_delimits_verb = catcode_scopes.is_empty()
                            && active_conditions.is_empty()
                            && branch_ends.is_empty()
                            && !xparse_bindings.contains(false, name);
                    }
                    _ => {}
                }
                let base = unstarred(name);
                // The worldflags manual redefines \show to take a country and
                // a flag code. Its groups are ordinary TeX arguments.
                if base == "show"
                    && package_context.at(pos).has_package("worldflags")
                    && !config.syntax.commands.contains_key(base)
                    && xparse_bindings.get(false, base).is_some()
                {
                    let finish = pos + 1 + base.len();
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if let Some(shape) = crate::packages::circuits_timing::manual_signature(base)
                    && package_context.at(pos).has_package("ctikzmanutils")
                    && !config.syntax.commands.contains_key(base)
                    && !package_commands_redefined.contains(base)
                    && let Some(finish) = xparse::Signature::parse(shape).and_then(|signature| {
                        signature.end(source, pos + 1 + base.len()..source.len())
                    })
                {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if context_document
                    && !config.syntax.commands.contains_key(name)
                    && !package_commands_redefined.contains(name)
                    && !xparse_bindings.contains(false, name)
                    && let Some(finish) = context_verbatim::reader_end(source, name, end)
                {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if matches!(name, "cprotect" | "icprotect")
                    && package_context.at(pos).has_package("cprotect")
                    && !config.syntax.commands.contains_key(name)
                    && !package_commands_redefined.contains(name)
                    && !xparse_bindings.contains(false, name)
                    && let Some(finish) = crate::packages::code::cprotect_end(source, end)
                {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if name == "Ver"
                    && source[end..].starts_with('>')
                    && let Some(offset) = source[end + 1..].find("<Rev")
                {
                    let finish = end + 1 + offset + 4;
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if name == "ver"
                    && source[end..].starts_with('>')
                    && let Some(offset) = source[end + 1..line_end(source, end)].find('>')
                {
                    let finish = end + offset + 2;
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if matches!(name, "KKverb" | "KKvSetDelims")
                    && (package_context.at(pos).has_package("KKluaverb")
                        || package_context.at(pos).has_package("kkluaverb"))
                {
                    if name == "KKvSetDelims" {
                        let args = crate::layout::signature_argument_ranges(
                            source,
                            end..source.len(),
                            "mm".bytes(),
                        );
                        if args.len() == 2
                            && args.iter().all(|arg| source.as_bytes()[arg.start] == b'{')
                        {
                            let opening = &source[args[0].start + 1..args[0].end - 1];
                            let closing = &source[args[1].start + 1..args[1].end - 1];
                            if !opening.is_empty()
                                && !closing.is_empty()
                                && !opening.contains('\\')
                                && !closing.contains('\\')
                            {
                                kkverb_delimiters = (opening.into(), closing.into());
                                pos = args[1].end;
                                ranges.push(end..pos);
                                continue;
                            }
                        }
                    } else if source[end..].starts_with(&kkverb_delimiters.0) {
                        let body = end + kkverb_delimiters.0.len();
                        if let Some(offset) = source[body..].find(&kkverb_delimiters.1) {
                            let finish = body + offset + kkverb_delimiters.1.len();
                            ranges.push(pos..finish);
                            pos = finish;
                            continue;
                        }
                    }
                }
                if (name == "newverbatim" || !pitex_verbatim.is_empty())
                    && package_context.at(pos).has_package("pitex")
                {
                    if name == "newverbatim"
                        && let Some((target, after)) = command_at(source, skip_trivia(source, end))
                        && let Some(finish) = arguments::signature_end(source, after, "omm")
                    {
                        pitex_verbatim.insert(target.to_owned());
                        ranges.push(pos..finish);
                        pos = finish;
                        continue;
                    }
                    if pitex_verbatim.contains(name) && !package_commands_redefined.contains(name) {
                        let terminator = format!("\\{name}/");
                        if let Some(offset) = source[end..].find(&terminator) {
                            let finish = end + offset + terminator.len();
                            ranges.push(pos..finish);
                            pos = finish;
                            continue;
                        }
                    }
                }
                if name == "startluacode"
                    && let Some(offset) = source[end..].find("\\stopluacode")
                {
                    let finish = end + offset + "\\stopluacode".len();
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if let Some(finish) =
                    crate::packages::code::literate_fragment_end(source, name, end)
                {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if let Some((delimiter, enable, finish)) =
                    short_verbatim_declaration(source, name, end)
                {
                    if enable {
                        short_verbatim.insert(delimiter);
                    } else {
                        short_verbatim.remove(&delimiter);
                    }
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if name == "AtBeginDocument"
                    && let Some(finish) = arguments::signature_end(source, end, "m")
                {
                    let mut cursor = skip_trivia(source, end) + 1;
                    while cursor < finish - 1 {
                        if source.as_bytes()[cursor] == b'%' {
                            cursor = line_end(source, cursor);
                        } else if let Some((nested, next)) = command_at(source, cursor) {
                            if let Some((delimiter, enable, after)) =
                                short_verbatim_declaration(source, nested, next)
                            {
                                document_short_verbatim.push((delimiter, enable));
                                cursor = after;
                            } else {
                                cursor = next;
                            }
                        } else {
                            cursor = source.ceil_char_boundary(cursor + 1);
                        }
                    }
                }
                let mut common_class = false;
                if name == "documentclass" {
                    let mut start = skip_trivia(source, end);
                    if source.as_bytes().get(start) == Some(&b'[')
                        && let Some(finish) = balanced_end(source, start, b'[', b']')
                    {
                        start = skip_trivia(source, finish);
                    }
                    if let Some(finish) = balanced_end(source, start, b'{', b'}') {
                        let class = source[start + 1..finish - 1].trim();
                        if matches!(class, "ltxdoc" | "l3doc" | "ltxguide") {
                            short_verbatim.insert('|');
                        }
                        // Both arms may choose the same class with different options.
                        if let [condition] = active_conditions.as_slice()
                            && condition.meaning == ConditionalMeaning::Other
                            && condition.branch == 0
                            && branch_ends.is_empty()
                            && catcode_scopes.is_empty()
                            && !class.contains(',')
                        {
                            if condition.had_else {
                                common_class = first_branch_class == Some((condition.start, class));
                            } else {
                                first_branch_class = Some((condition.start, class));
                            }
                        }
                    }
                }
                if foreach_variables
                    .get(name)
                    .is_some_and(|&finish| pos < finish)
                {
                    pos = end;
                    continue;
                }
                if name == "foreach"
                    && !config.syntax.commands.contains_key(name)
                    && !package_commands_redefined.contains(name)
                    && let Some(binding) = arguments::foreach_binding(source, end, |at| {
                        scan.tape
                            .and_then(|facts| facts.group_end(at, source.len()))
                            .or_else(|| foreach_groups.end(source, at, raw_tokens.as_deref_mut()))
                    })
                {
                    for variable in binding.names {
                        foreach_variables
                            .entry(variable)
                            .and_modify(|finish| *finish = (*finish).max(binding.end))
                            .or_insert(binding.end);
                    }
                }
                let base = unstarred(name);
                if !config.syntax.commands.contains_key(base)
                    && !package_commands_redefined.contains(base)
                    && let Some(environment) = scoped_environments.get(name)
                {
                    package_context.observe_environment(
                        environment,
                        name.strip_prefix("end") != Some(environment),
                        end,
                    );
                }
                let original_binding = || {
                    !config.syntax.commands.contains_key(name)
                        && !xparse_bindings.contains(false, name)
                        && !conditional_bindings.assigned(name)
                        && !visual_overrides.contains(name)
                        && !expansion_precedes(source, pos)
                };
                if matches!(name, "ifdraft" | "ifoptiondraft" | "ifoptionfinal")
                    && config.protect.inactive_branches
                    && original_binding()
                    && !config
                        .syntax
                        .conditions
                        .iter()
                        .any(|condition| condition == name)
                    && !config.syntax.environment_aliases.contains_key(name)
                    && let Some((selected, finish)) =
                        package_context.ifdraft_branch(source, name, pos..end)
                {
                    ranges.push(pos..selected.start);
                    if selected.end < finish {
                        delayed_key_ranges.insert(selected.end, finish);
                    }
                    pos = selected.start;
                    continue;
                }
                let had_compsci_reader = package_context.at(pos).has_package("compsci-shortverb");
                if let Some(finish) = package_context.observe_reader(
                    source,
                    name,
                    pos..end,
                    common_class || active_conditions.is_empty() && branch_ends.is_empty(),
                    catcode_scopes.is_empty() && config.protect.macro_bodies,
                    original_binding,
                ) {
                    ranges.push(end..finish);
                    pos = finish;
                    continue;
                }
                if name == "documentclass" && package_context.at(source.len()).has_package("letgut")
                {
                    short_verbatim.insert('™');
                }
                if matches!(name, "usepackage" | "RequirePackage")
                    && (package_context.at(source.len()).has_package("tex-live")
                        || (!had_compsci_reader
                            && package_context
                                .at(source.len())
                                .has_package("compsci-shortverb")))
                {
                    short_verbatim.insert('|');
                }
            }
            if let Some((name, begin, finish)) =
                command.and_then(|(name, end)| env_after_command(source, name, end))
            {
                // amsldoc.cls makes backslash an ordinary character while
                // errora reads the message. Braces and comments stay active.
                if begin
                    && name == "error"
                    && package_context.at(pos).has_package("amsldoc")
                    && !config.syntax.environment_arguments.contains_key(name)
                    && !xparse_bindings.contains(true, name)
                    && !xparse_bindings.contains(false, name)
                    && !xparse_bindings.contains(false, "errora")
                {
                    let start = skip_trivia(source, finish);
                    if source.as_bytes().get(start) == Some(&b'{') {
                        let codes = HashMap::from([(u32::from(b'\\'), 12)]);
                        let end = catcode_group_end(source, start, &codes).ok_or_else(|| {
                            FormatError::Syntax(format!("unclosed error message at byte {start}"))
                        })?;
                        delayed_key_ranges.insert(start, end);
                    }
                }
                if begin
                    && (package_context.at(pos).has_package("pgfmanual-en-macros")
                        || (name == "command"
                            && package_context.at(pos).has_package("beamerug-macros")))
                {
                    if name == "document" {
                        short_verbatim.insert('|');
                    }
                    // These headers display command spellings and register lists.
                    let signature = match name {
                        "command" | "commandlist" => Some("m"),
                        "internallist" => Some("om"),
                        _ => None,
                    };
                    if let Some(header) = signature.and_then(xparse::Signature::parse)
                        && !config.syntax.environment_arguments.contains_key(name)
                        && let Some(end) = header.end(source, finish..source.len())
                    {
                        delayed_key_ranges.insert(finish, end);
                    }
                }
                if begin && name == "document" {
                    if package_context.at(pos).has_package("amsldoc") {
                        short_verbatim.insert('|');
                    }
                    if package_context.at(pos).has_package("longmath-doc") {
                        short_verbatim.insert('"');
                    }
                    apply_short_verbatim_declarations(
                        &mut document_short_verbatim,
                        &mut short_verbatim,
                    );
                }
                if begin {
                    let configured = config.syntax.environment_arguments.get(name).filter(|_| {
                        !config
                            .syntax
                            .inferred_environment_arguments
                            .contains_key(name)
                    });
                    let explicit = configured
                        .and_then(|rule| rule.signature.as_deref())
                        .filter(|shape| shape.trim_end().ends_with('c'))
                        .and_then(xparse::Signature::parse);
                    if let Some(signature) = explicit
                        .as_ref()
                        .or_else(|| {
                            configured
                                .is_none()
                                .then(|| xparse_bindings.get(true, name))
                                .flatten()
                        })
                        .filter(|signature| signature.has_verbatim_body())
                    {
                        let end = signature
                            .verbatim_body_end(source, finish, name)
                            .ok_or_else(|| {
                                FormatError::Syntax(format!(
                                    "unclosed verbatim environment {name:?} at byte {pos}"
                                ))
                            })?;
                        ranges.push(pos..end);
                        package_context.skip_environment(name, end);
                        pos = end;
                        continue;
                    }
                }
                if begin
                    && let Some(headers) = visual_headers.as_deref_mut()
                    && crate::packages::scoped_header_signature(name).is_some()
                {
                    headers.insert(
                        finish,
                        !config.syntax.environment_arguments.contains_key(name)
                            && !visual_overrides.contains(name),
                    );
                }
                // autobreak scans physical source lines inside align. Treat
                // the collected formula as a literal reader, retaining all
                // candidate break lines, including leading and trailing ones.
                if begin
                    && name == "autobreak"
                    && package_context.at(pos).has_package("autobreak")
                    && !config.syntax.environment_arguments.contains_key(name)
                    && !xparse_bindings.contains(true, name)
                {
                    let end = inferred_environment_end(source, finish, name, config);
                    ranges.push(pos..end);
                    package_context.skip_environment(name, end);
                    pos = end;
                    continue;
                }
                if begin
                    && matches!(
                        name.trim_end_matches('*'),
                        "equation"
                            | "align"
                            | "alignat"
                            | "xalignat"
                            | "xxalignat"
                            | "flalign"
                            | "gather"
                            | "multline"
                    )
                    && package_context.at(pos).has_package("axessibility")
                    && !config.syntax.environment_arguments.contains_key(name)
                    && !xparse_bindings.contains(true, name)
                {
                    let end = inferred_environment_end(source, finish, name, config);
                    ranges.push(pos..end);
                    package_context.skip_environment(name, end);
                    pos = end;
                    continue;
                }
                if begin
                    && inferred_environments
                        .iter()
                        .any(|rule| rule.name == name && rule.active.contains(&pos))
                {
                    let end = inferred_environment_end(source, finish, name, config);
                    if let Some(diagnostics) = diagnostics.as_deref_mut() {
                        diagnostics.push(crate::Diagnostic {
                            severity: crate::Severity::Warning,
                            message: format!(
                                "Environment {name:?} has syntax-changing setup; \
                                its invocation is preserved"
                            ),
                            span: pos..finish,
                        });
                    }
                    ranges.push(pos..end);
                    package_context.skip_environment(name, end);
                    pos = end;
                    continue;
                }
                let listing_header = if begin {
                    crate::packages::listing_wrappers::context_header_signature(
                        name,
                        &package_context.at(pos),
                    )
                    .filter(|_| {
                        !config.syntax.environment_arguments.contains_key(name)
                            && !xparse_bindings.contains(true, name)
                            && !xparse_bindings.contains(false, name)
                    })
                } else {
                    None
                };
                // doc.sty changes the catcodes of percent, spaces and braces.
                // Its delimiter includes the percent and four literal spaces.
                if begin
                    && matches!(name, "macrocode" | "macrocode*")
                    && !config.syntax.environment_arguments.contains_key(name)
                    && !xparse_bindings.contains(true, name)
                    && ["doc", "ltxdoc", "xdoc2"]
                        .iter()
                        .any(|p| package_context.at(pos).has_package(p))
                {
                    let delimiter = format!("%    \\end{{{name}}}");
                    let end = source[finish..]
                        .find(&delimiter)
                        .map(|offset| finish + offset + delimiter.len())
                        .ok_or_else(|| {
                            FormatError::Syntax(format!(
                                "unclosed verbatim environment {name:?} at byte {pos}"
                            ))
                        })?;
                    ranges.push(pos..end);
                    package_context.skip_environment(name, end);
                    pos = end;
                    continue;
                }
                if begin
                    && (config.protect.environments.iter().any(|n| n == name)
                        || config.protect.file_contents.iter().any(|n| n == name)
                        || package_verbatim.contains_key(name)
                        || !config.syntax.environment_arguments.contains_key(name)
                            && environment_readers.get(name) == EnvironmentReader::Verbatim
                        || listing_header.is_some()
                        || crate::packages::code::context_verbatim(name, &package_context.at(pos))
                        || crate::packages::environments::is_source_verbatim_environment_outside(
                            &source[..pos],
                            name,
                            &ranges,
                        )
                        || (crate::packages::visual_languages::is_verbatim(name)
                            || name == "xy" && package_context.at(pos).has_package("xy"))
                            && !config.syntax.environment_arguments.contains_key(name)
                            && !visual_overrides.contains(name))
                {
                    if name == "scontents" || name == "codestore" && listing_header.is_some() {
                        let end = crate::packages::code_environments::nested_environment_end(
                            source, finish, name,
                        )
                        .ok_or_else(|| {
                            FormatError::Syntax(format!(
                                "unclosed verbatim environment {name:?} at byte {pos}"
                            ))
                        })?;
                        ranges.push(pos..end);
                        package_context.skip_environment(name, end);
                        pos = end;
                        continue;
                    }
                    let end = verbatim_environment_end(
                        source,
                        name,
                        pos..finish,
                        listing_header,
                        package_verbatim.get(name).copied(),
                        &package_context.at(pos),
                    )?;
                    package_context.skip_environment(name, end);
                    ranges.push(pos..end);
                    pos = end;
                    continue;
                }
                if begin {
                    let signature = config
                        .syntax
                        .environment_arguments
                        .get(name)
                        .and_then(|rule| rule.signature.as_deref())
                        .filter(|signature| xparse::extended(signature))
                        .and_then(xparse::Signature::parse);
                    let signature = signature
                        .as_ref()
                        .or_else(|| xparse_bindings.get(true, name));
                    if let Some(signature) = signature {
                        let arguments = signature.literal_ranges(source, finish..source.len());
                        delayed_key_ranges
                            .extend(arguments.into_iter().map(|range| (range.start, range.end)));
                        if let EnvironmentReader::Data(mask) = environment_readers.get(name)
                            && (!config.syntax.environment_arguments.contains_key(name)
                                || config
                                    .syntax
                                    .inferred_environment_arguments
                                    .contains_key(name))
                            && let Some(arguments) = signature.masked_ranges(source, finish, mask)
                        {
                            for range in arguments {
                                // Keep header delimiters visible for argument ownership.
                                let content = match source.as_bytes()[range.start] {
                                    b'{' | b'[' if range.len() >= 2 => {
                                        range.start + 1..range.end - 1
                                    }
                                    _ => range,
                                };
                                // Plain header text needs no shielding. Keeping it visible
                                // lets layout preserve line breaks between arguments.
                                if source[content.clone()]
                                    .contains(['\\', '$', '%', '&', '#', '{', '}', '^', '_', '~'])
                                {
                                    delayed_key_ranges.insert(content.start, content.end);
                                }
                            }
                        }
                    }
                }
                if begin
                    && !config.syntax.environment_arguments.contains_key(name)
                    && !visual_overrides.contains(name)
                    && let Some(range) = column_specification(source, name, finish)
                {
                    macro_ranges.push(range);
                }
                if begin {
                    conditional_bindings.enter();
                    xparse_bindings.enter();
                    visual_overrides.enter();
                    if crate::packages::tikz_diagrams::reinstall_picture_commands(name)
                        && (name != "ganttchart"
                            || !catcode_scopes.last().is_some_and(|scope| scope.1))
                        && !visual_overrides.contains(name)
                        && !config.syntax.environment_arguments.contains_key(name)
                    {
                        visual_overrides.restore_default("pie");
                    }
                    let drawing = catcode_scopes.last().is_some_and(|scope| scope.1)
                        || crate::tikz_scan::environment(name)
                            && !visual_overrides.contains(name)
                            && !config.syntax.environment_arguments.contains_key(name);
                    catcode_scopes.push((CatcodeTerminator::Environment(name), drawing, pos));
                } else {
                    conditional_bindings.leave();
                    xparse_bindings.leave();
                    environment_readers.leave(catcode_scopes.len());
                    visual_overrides.leave();
                    catcode_scopes.pop();
                }
                if begin
                    && let Some(signature) =
                        crate::packages::scoped_invocation_signature(source, finish, name)
                    && !config.syntax.environment_arguments.contains_key(name)
                    && !visual_overrides.contains(name)
                {
                    // Graphics/animation settings contain delayed environments,
                    // declarations and catcode tokens. Keep this header data out
                    // of body parsing and project declaration inference.
                    let header = crate::layout::signature_argument_ranges(
                        source,
                        finish..source.len(),
                        signature.bytes(),
                    );
                    if let Some(last) = header.last() {
                        // Leave the enclosing delimiters visible to the block
                        // parser so they retain their header-argument ownership.
                        for argument in &header {
                            let delimited = matches!(
                                source.as_bytes()[argument.start],
                                b'{' | b'[' | b'(' | b'<'
                            );
                            let content = if delimited {
                                argument.start + 1..argument.end - 1
                            } else {
                                argument.clone()
                            };
                            if !content.is_empty() {
                                ranges.push(content);
                            }
                        }
                        pos = last.end;
                        continue;
                    }
                }
            }
            if let Some((name, end)) = command {
                let base = conditions::canonical_condition_control(unstarred(name));
                let mut body = None;
                let mut declaration_body = || {
                    body.get_or_insert_with(|| {
                        scan.tape.map_or_else(
                            || macro_body(source, name, end),
                            |facts| facts.body(source, name, end),
                        )
                    })
                    .clone()
                };
                let global_catcode = conditional_bindings.has_global_prefix();
                if matches!(base, "knowledgenewvariant" | "knowledgestyle")
                    && package_context.at(pos).has_package("knowledge")
                    && !package_commands_redefined.contains(base)
                    && !config.syntax.commands.contains_key(base)
                {
                    let args = crate::layout::signature_argument_ranges(
                        source,
                        end..source.len(),
                        "mm".bytes(),
                    );
                    if args.len() == 2 && source.as_bytes()[args[1].start] == b'{' {
                        let text = &source[args[1].start + 1..args[1].end - 1];
                        if base == "knowledgenewvariant" {
                            let target = source[args[0].clone()]
                                .trim()
                                .trim_start_matches('{')
                                .trim_end_matches('}')
                                .trim();
                            if let Some((target, finish)) = command_at(target, 0)
                                && finish
                                    == source[args[0].clone()]
                                        .trim()
                                        .trim_start_matches('{')
                                        .trim_end_matches('}')
                                        .trim()
                                        .len()
                            {
                                let mut groups = Vec::new();
                                for entry in crate::packages::keys::definition_entries(text) {
                                    if let Some((key, value)) = text[entry].split_once('=')
                                        && matches!(
                                            key.trim(),
                                            "default style"
                                                | "unknown style"
                                                | "unknown style cont"
                                        )
                                    {
                                        groups.push(
                                            value
                                                .trim()
                                                .trim_start_matches('{')
                                                .trim_end_matches('}')
                                                .split(',')
                                                .map(|value| value.trim().to_owned())
                                                .collect(),
                                        );
                                    }
                                }
                                if groups.len() == 3 {
                                    xparse_bindings.assign(
                                        false,
                                        target.to_owned(),
                                        xparse::Signature::parse("sd()od()m"),
                                        None,
                                        global_catcode,
                                    );
                                    knowledge_variants.insert(target.to_owned(), groups);
                                }
                            }
                        } else if source.as_bytes()[args[0].start] == b'{' {
                            let style =
                                source[args[0].start + 1..args[0].end - 1].trim().to_owned();
                            let literal = crate::packages::keys::definition_entries(text)
                                .iter()
                                .any(|entry| {
                                    text[entry.clone()].split_once('=').is_some_and(
                                        |(key, value)| {
                                            key.trim() == "wrap" && value.trim() == "\\detokenize"
                                        },
                                    )
                                });
                            if literal {
                                knowledge_literal_styles.insert(style);
                            } else {
                                knowledge_literal_styles.remove(&style);
                            }
                        }
                        for (target, groups) in &knowledge_variants {
                            xparse_bindings.set_literal(
                                target,
                                groups.iter().all(|group| {
                                    group
                                        .iter()
                                        .any(|style| knowledge_literal_styles.contains(style))
                                }),
                            );
                        }
                        ranges.push(pos..args[1].end);
                        pos = args[1].end;
                        continue;
                    }
                }
                if matches!(base, "newcommand" | "renewcommand" | "providecommand")
                    && let Some(finish) = constructed_definition_end(source, end)
                {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                let uncertain = !branch_ends.is_empty()
                    || active_conditions.iter().any(|condition| {
                        condition.meaning == ConditionalMeaning::Other
                            || condition.meaning == ConditionalMeaning::Case
                                && condition.selected.is_none()
                    });
                if active_conditions.is_empty()
                    && branch_ends.is_empty()
                    && let Some(scope) = catcode_scopes.last_mut()
                    && let CatcodeTerminator::Environment(environment) = scope.0
                    && let Some(finish) = reader_restart_end(
                        source,
                        name,
                        end,
                        config,
                        &xparse_bindings,
                        environment,
                        &package_context.at(pos),
                    )
                {
                    scope.2 = pos;
                    xparse_bindings.leave();
                    environment_readers.leave(catcode_scopes.len());
                    conditional_bindings.leave();
                    visual_overrides.leave();
                    xparse_bindings.enter();
                    conditional_bindings.enter();
                    visual_overrides.enter();
                    pos = finish;
                    continue;
                }
                if let Some(argument) = token_list_argument_range(source, name, end) {
                    case_list_delimiters.insert(argument.start);
                    case_list_delimiters.insert(argument.end - 1);
                }
                if latex_macro_definition(name) {
                    if let Some(declaration) = declaration_body().and_then(|body| {
                        context_macro_declaration_with_body(source, pos, name, end, None, body)
                    }) {
                        let provide = base.starts_with("provide") || base.starts_with("Provide");
                        let exists = xparse_bindings
                            .contains(declaration.environment, &declaration.name)
                            || !declaration.environment
                                && (context_builtin_command(&declaration.name)
                                    || crate::packages::code::is_pythontex_inline(
                                        &declaration.name,
                                    ) && package_context.at(pos).has_package("pythontex")
                                    || crate::packages::code::INLINE_CODE_COMMANDS
                                        .contains(&declaration.name.as_str()));
                        let signature = declaration
                            .arguments
                            .as_ref()
                            .and_then(|arguments| arguments.signature.as_deref())
                            .filter(|_| !uncertain);
                        if !provide || !exists {
                            let math = (!uncertain)
                                .then(|| crate::packages::scientific::factory_math_signature(base))
                                .flatten();
                            xparse_bindings.assign(
                                declaration.environment,
                                declaration.name.clone(),
                                signature.and_then(xparse::Signature::parse),
                                math,
                                global_catcode,
                            );
                            let reader = if declaration.environment
                                && let Some(body) = declaration_body()
                            {
                                environment_reader(
                                    signature,
                                    &source[body.start + 1..body.end - 1],
                                    &package_context.at(pos),
                                )
                            } else {
                                EnvironmentReader::Ordinary
                            };
                            let depth = if global_catcode {
                                0
                            } else {
                                catcode_scopes.len()
                            };
                            environment_readers.assign(depth, &declaration.name, reader);
                            if !uncertain
                                && !declaration.environment
                                && let Some(body) = declaration_body()
                                && let Some(kind) = crate::packages::code::forwarded_inline_kind(
                                    &source[body.start + 1..body.end - 1],
                                )
                            {
                                xparse_bindings.assign_inline_code(
                                    &declaration.name,
                                    kind,
                                    global_catcode,
                                );
                            }
                            if !uncertain
                                && !declaration.environment
                                && let Some(body) = declaration_body()
                            {
                                let body = &source[body.start + 1..body.end - 1];
                                xparse_bindings.observe_reader(&declaration.name, body);
                                if crate::source_model::parameters_are_stored_in_context(
                                    body,
                                    &package_context.at(pos),
                                ) {
                                    xparse_bindings.mark_literal(&declaration.name);
                                } else {
                                    xparse_bindings.mark_literal_slots(
                                        &declaration.name,
                                        crate::source_model::stored_parameter_mask(
                                            body,
                                            &package_context.at(pos),
                                        ) | crate::source_model::discarded_parameter_mask(
                                            base, signature, body,
                                        ),
                                    );
                                }
                            }
                        }
                    }
                } else if let Some((target, value, _, global)) = command_copy(source, base, end)
                    && (xparse_bindings.contains(false, target)
                        || xparse_bindings.contains(true, target)
                        || xparse_bindings.contains(false, value))
                {
                    environment_readers.assign(
                        if global || global_catcode {
                            0
                        } else {
                            catcode_scopes.len()
                        },
                        target,
                        EnvironmentReader::Ordinary,
                    );
                    let known = !uncertain && !config.syntax.commands.contains_key(value);
                    let restart = known.then(|| xparse_bindings.copy_restart(value)).flatten();
                    let signature = known
                        .then(|| xparse_bindings.get(false, value).cloned())
                        .flatten();
                    let literal = known && xparse_bindings.literal(value);
                    let slots = if known {
                        xparse_bindings.literal_slots(value)
                    } else {
                        0
                    };
                    xparse_bindings.assign(
                        false,
                        target.to_owned(),
                        signature,
                        None,
                        global || global_catcode,
                    );
                    xparse_bindings.set_literal(target, literal);
                    xparse_bindings.set_copied_restart(target, restart);
                    xparse_bindings.mark_literal_slots(target, slots);
                } else if matches!(
                    base,
                    "def"
                        | "gdef"
                        | "edef"
                        | "xdef"
                        | "let"
                        | "futurelet"
                        | "chardef"
                        | "mathchardef"
                ) && let Some((target, target_end)) =
                    command_at(source, skip_trivia(source, end))
                {
                    let copied = (!uncertain && base == "let")
                        .then(|| {
                            let mut at = skip_trivia(source, target_end);
                            if source.as_bytes().get(at) == Some(&b'=') {
                                at = skip_trivia(source, at + 1);
                            }
                            command_at(source, at).map(|(name, _)| name)
                        })
                        .flatten();
                    let copied_verb = copied.is_some_and(|name| {
                        !config.syntax.commands.contains_key(name)
                            && xparse_bindings.copied_verb(name)
                    });
                    let restart = copied
                        .filter(|key| !config.syntax.commands.contains_key(*key))
                        .and_then(|key| xparse_bindings.copy_restart(key));
                    let signature = if uncertain {
                        None
                    } else if matches!(base, "def" | "gdef" | "edef" | "xdef") {
                        declaration_body()
                            .and_then(|body| {
                                arguments::parameter_signature(&source[target_end..body.start])
                            })
                            .and_then(|signature| xparse::Signature::parse(&signature))
                    } else {
                        copied.and_then(|name| {
                            config
                                .syntax
                                .commands
                                .get(name)
                                .and_then(arguments::configured_signature)
                                .or_else(|| xparse_bindings.get(false, name).cloned())
                        })
                    };
                    let math = copied.and_then(|name| {
                        (!config.syntax.commands.contains_key(name))
                            .then(|| xparse_bindings.math_signature(name))
                            .flatten()
                    });
                    let copied_data = copied
                        .filter(|name| !config.syntax.commands.contains_key(*name))
                        .map(|name| {
                            (
                                xparse_bindings.literal(name),
                                xparse_bindings.literal_slots(name),
                            )
                        });
                    let global = global_catcode || matches!(base, "gdef" | "xdef");
                    // A traditional verbatim environment installs a command
                    // that finishes with its own delimited @x<name> reader.
                    let mut reader = EnvironmentReader::Ordinary;
                    if !uncertain
                        && matches!(base, "def" | "gdef")
                        && let Some(body) = declaration_body()
                        && skip_trivia(source, target_end) == body.start
                    {
                        let code = source[body.start + 1..body.end - 1].trim();
                        if let Some(("@verbatim", _)) = command_at(code, 0)
                            && !code.contains('%')
                            && code
                                .strip_suffix(target)
                                .is_some_and(|prefix| prefix.ends_with(r"\@x"))
                        {
                            reader = EnvironmentReader::Verbatim;
                        }
                    }
                    environment_readers.assign(
                        if global { 0 } else { catcode_scopes.len() },
                        target,
                        reader,
                    );
                    xparse_bindings.assign(false, target.to_owned(), signature, math, global);
                    if copied_verb {
                        xparse_bindings.mark_copied_verb(target);
                    }
                    xparse_bindings.set_copied_restart(target, restart);
                    if let Some((literal, slots)) = copied_data {
                        xparse_bindings.set_literal(target, literal);
                        xparse_bindings.mark_literal_slots(target, slots);
                    }
                    if !uncertain
                        && matches!(base, "def" | "gdef" | "edef" | "xdef")
                        && let Some(body) = declaration_body()
                    {
                        let body = &source[body.start + 1..body.end - 1];
                        if matches!(base, "def" | "gdef") {
                            xparse_bindings.observe_reader(target, body);
                        }
                        if crate::source_model::parameters_are_stored(body) {
                            xparse_bindings.mark_literal(target);
                        } else {
                            let shape = xparse_bindings
                                .get(false, target)
                                .and_then(xparse::Signature::compact);
                            let mask = crate::source_model::stored_parameter_mask(
                                body,
                                &package_context.at(pos),
                            ) | crate::source_model::discarded_parameter_mask(
                                base,
                                shape.as_deref(),
                                body,
                            );
                            xparse_bindings.mark_literal_slots(target, mask);
                        }
                    }
                }
                let configured = config.syntax.commands.get(base);
                let protected_command = config
                    .protect
                    .commands
                    .iter()
                    .any(|command| command == base || command == name)
                    && !(matches!(base, "mint" | "mintinline")
                        && xparse_bindings.contains(false, base));
                if configured.is_none()
                    && let Some(finish) = xparse_bindings.delimited_end(source, end, base, || {
                        package_context.at(pos).has_package("tokcycle")
                    })
                {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                // TikZ installs its path command locally in pictures and in the
                // body of the inline form. Loading TikZ alone leaves url's reader active.
                let in_drawing = catcode_scopes.last().is_some_and(|scope| scope.1)
                    || inline_tikz_start == Some(pos);
                if has_path_command
                    && in_drawing
                    && crate::tikz_scan::path_command(base)
                    && configured.is_none()
                    && !xparse_bindings.contains(false, base)
                    && (package_context.at(pos).has_package("url")
                        || package_context.at(pos).has_package("hyperref"))
                {
                    tikz_text_openings.extend(crate::tikz::node_text_openings(source, base, end));
                }
                let url_path = base == "path"
                    && !(in_drawing
                        || (source.as_bytes().get(skip_space(source, end)) == Some(&b'}')
                            && source[..pos].trim_end().ends_with('{'))
                        || crate::tikz_scan::path_option_operand(source, end))
                    && (package_context.at(pos).has_package("url")
                        || package_context.at(pos).has_package("hyperref"));
                if (matches!(base, "url" | "nolinkurl") || url_path)
                    && configured.is_none()
                    && !xparse_bindings.contains(false, base)
                {
                    // url's catcode reader consumes percent signs as URL
                    // characters. A subsequent source definition must only
                    // shadow this reader after its own declaration/import.
                    let start = skip_space(source, pos + 1 + base.len());
                    let finish = if source.as_bytes().get(start) == Some(&b'{') {
                        crate::packages::code::raw_group_end(source, start)
                    } else {
                        source[start..]
                            .chars()
                            .next()
                            .filter(|c| !c.is_whitespace())
                            .and_then(|delimiter| {
                                source[start + delimiter.len_utf8()..]
                                    .find(delimiter)
                                    .map(|offset| start + offset + 2 * delimiter.len_utf8())
                            })
                    };
                    if let Some(finish) = finish {
                        ranges.push(pos..finish);
                        pos = finish;
                        continue;
                    }
                }
                if configured.is_none() && !protected_command {
                    let finish = inline_reader_end(
                        source,
                        name,
                        end,
                        &xparse_bindings,
                        &package_context,
                        pos,
                    );
                    if let Some(finish) = finish {
                        ranges.push(pos..finish);
                        pos = finish;
                        continue;
                    }
                    if !uncertain
                        && !xparse_bindings.contains(false, base)
                        && !package_commands_redefined.contains(base)
                        && let Some((declarations, finish)) =
                            crate::packages::code::source_inline_declaration(source, base, end)
                    {
                        for (target, kind) in declarations {
                            if base != "provideverbcommand"
                                || !(xparse_bindings.contains(false, &target)
                                    || context_builtin_command(&target)
                                    || crate::packages::code::INLINE_CODE_COMMANDS
                                        .contains(&target.as_str()))
                            {
                                xparse_bindings.assign_inline_code(&target, kind, global_catcode);
                            }
                        }
                        if let Some(declaration) =
                            crate::packages::code::source_declaration(source, base, end)
                        {
                            for name in declaration.names {
                                package_verbatim.insert(name, declaration.terminator);
                            }
                        }
                        ranges.push(pos..finish);
                        pos = finish;
                        continue;
                    }
                }
                let signature = configured.and_then(arguments::configured_signature);
                let signature = signature.as_ref().or_else(|| {
                    configured
                        .is_none()
                        .then(|| xparse_bindings.get(false, base))
                        .flatten()
                });
                if let Some(signature) = signature {
                    let start = end - usize::from(name.len() > 1 && name.ends_with('*'));
                    if configured.is_none() {
                        let slots = xparse_bindings.literal_slots(base);
                        if slots != 0
                            && let Some(arguments) = signature.masked_ranges(source, start, slots)
                        {
                            for range in arguments {
                                if range.start < end {
                                    ranges.push(range);
                                } else {
                                    delayed_key_ranges.insert(range.start, range.end);
                                }
                            }
                        }
                    }
                    if configured.is_none()
                        && xparse_bindings.literal(base)
                        && let Some(arguments) = signature.ranges(source, start..source.len())
                        && let Some(last) = arguments.last()
                    {
                        pos = last.end;
                        ranges.extend(arguments);
                        continue;
                    }
                    let math = configured
                        .is_none()
                        .then(|| xparse_bindings.math_signature(base))
                        .flatten();
                    let arguments = math.map_or_else(
                        || signature.literal_ranges(source, start..source.len()),
                        |math| {
                            arguments::domain_ranges(source, end, math.shape, math.domains)
                                .unwrap_or_default()
                        },
                    );
                    delayed_key_ranges.extend(
                        arguments
                            .into_iter()
                            .filter(|range| {
                                range.start >= end
                                    && !(configured.is_some_and(|rule| rule.signature.is_none())
                                        && command_at(source, range.start).is_some_and(
                                            |(name, _)| matches!(name, "begin" | "end"),
                                        ))
                            })
                            .map(|range| (range.start, range.end)),
                    );
                }

                conditional_bindings.observe_with_body(
                    source,
                    name,
                    end,
                    config,
                    uncertain,
                    &mut declaration_body,
                );
                if matches!(base, "endinput" | "bye")
                    && active_conditions.is_empty()
                    && catcode_scopes.is_empty()
                    && !xparse_bindings.contains(false, base)
                    && !config.syntax.commands.contains_key(base)
                {
                    if base == "endinput"
                        && let Some(file_endinput) = scan.file_endinput
                    {
                        file_endinput.set(Some(pos));
                    }
                    let suffix = if base == "endinput" {
                        line_end(source, end)
                    } else {
                        end
                    };
                    if suffix < source.len() {
                        ranges.push(suffix..source.len());
                    }
                    input_end = suffix;
                    pos = end;
                    continue;
                }
                if let Some(arguments) = message_data_arguments(source, name, end) {
                    pos = arguments.last().expect("message arguments").end;
                    for argument in arguments {
                        let content = if source.as_bytes()[argument.start] == b'{' {
                            argument.start + 1..argument.end - 1
                        } else {
                            argument
                        };
                        if !content.is_empty() {
                            ranges.push(content);
                        }
                    }
                    continue;
                }
                if let Some(finish) = primitive_data_end(source, name, end) {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if let Some(data) = crate::expl3_semantics::case_test_data(source, name, end) {
                    delayed_key_ranges
                        .extend(data.into_iter().map(|range| (range.start, range.end)));
                }
                delayed_key_ranges.extend(
                    terminal_argument_branches(source, name, end)
                        .into_iter()
                        .map(|range| (range.start, range.end)),
                );
                if name == "else"
                    && !active_conditions.is_empty()
                    && let Some(finish) = terminal_else_branch(source, end)
                {
                    delayed_key_ranges.insert(end, finish);
                }
                if let Some(finish) = conditional_choice_end(source, name, end) {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                if latex_macro_definition(base)
                    || matches!(base, "def" | "gdef" | "edef" | "xdef" | "let" | "futurelet")
                {
                    let mut target = skip_trivia(source, end);
                    if source.as_bytes().get(target) == Some(&b'{') {
                        target = skip_trivia(source, target + 1);
                    }
                    if base.contains("environment") || base.contains("Environment") {
                        let start = skip_trivia(source, end);
                        if let Some(finish) = balanced_end(source, start, b'{', b'}') {
                            let environment = source[start + 1..finish - 1].trim();
                            package_verbatim.remove(environment);
                            if !matches!(base, "provideenvironment" | "ProvideDocumentEnvironment")
                                && crate::packages::scoped_header_signature(environment).is_some()
                            {
                                visual_overrides.assign(environment, global_catcode);
                            }
                        }
                    } else if let Some((target, after_target)) = command_at(source, target) {
                        // PGF defines its public setter by partially applying
                        // the key reader. This definition retains its handlers.
                        let forwards_tikz_keys = target == "tikzset"
                            && matches!(base, "def" | "gdef")
                            && source[skip_trivia(source, after_target)..]
                                .starts_with(r"{\pgfqkeys{/tikz}}");
                        let environment = crate::packages::scoped_environment_for_command(target)
                            .or_else(|| {
                                (crate::packages::has_scoped_command_data(target)
                                    && (target != "pie"
                                        || catcode_scopes.last().is_some_and(|scope| scope.1)))
                                .then_some(target)
                            });
                        let provide = matches!(base, "providecommand" | "ProvideDocumentCommand");
                        if forwards_tikz_keys {
                            package_commands_redefined.remove(target);
                            visual_overrides.restore_default(target);
                        } else if !provide || environment.is_none() {
                            package_commands_redefined.insert(target.to_owned());
                            if let Some(environment) = environment {
                                visual_overrides.assign(
                                    environment,
                                    global_catcode || matches!(base, "gdef" | "xdef"),
                                );
                            }
                        }
                    }
                }
                if let Some(finish) = let_declaration_end(source, name, end) {
                    pos = finish;
                    continue;
                }
                if let Some(finish) = primitive_literal_argument_end(source, name, end) {
                    ranges.push(end..finish);
                    pos = finish;
                    continue;
                }
                if !config.syntax.commands.contains_key(base)
                    && !package_commands_redefined.contains(base)
                    && let Some(declaration) =
                        crate::packages::environments::verbatim_declaration(source, base, end)
                {
                    for name in declaration.names {
                        package_verbatim.insert(name, declaration.terminator);
                    }
                    ranges.push(pos..declaration.end);
                    pos = declaration.end;
                    continue;
                }
                if configured.is_none()
                    && match (
                        visual_overrides.contains(base),
                        package_commands_redefined.contains(base),
                    ) {
                        (false, false) => true,
                        (true, true) => false,
                        (true, false) => !crate::packages::has_scoped_command_data(base),
                        (false, true) => crate::packages::has_scoped_command_data(base),
                    }
                {
                    if base == "tikz" {
                        let start = skip_trivia(source, end);
                        let body = if source.as_bytes().get(start) == Some(&b'[') {
                            balanced_end(source, start, b'[', b']')
                                .map(|end| skip_trivia(source, end))
                        } else {
                            Some(start)
                        };
                        inline_tikz_start = body;
                    }
                    if crate::packages::code::INLINE_CODE_COMMANDS.contains(&base)
                        || crate::packages::code_environments::INLINE_VERBATIM_COMMANDS
                            .contains(&base)
                    {
                        let finish = inline_end(source, name, end).ok_or_else(|| {
                            FormatError::Syntax(format!(
                                "unclosed verbatim command \\{name} at byte {pos}"
                            ))
                        })?;
                        ranges.push(pos..finish);
                        pos = finish;
                        continue;
                    }
                    if let Some(finish) = embedded_lua_end(source, name, end) {
                        ranges.push(pos..finish);
                        pos = finish;
                        continue;
                    }
                    if let Some(declaration) =
                        crate::packages::environments::literal_box_declaration(source, base, end)
                    {
                        let mut cursor = pos;
                        while cursor < declaration.end {
                            if source.as_bytes()[cursor] == b'%' {
                                cursor = line_end(source, cursor);
                                continue;
                            }
                            if let Some((command, finish)) = command_at(source, cursor) {
                                if config.protect.dynamic_catcodes
                                    && matches!(
                                        command,
                                        "catcode"
                                            | "obeyspaces"
                                            | "obeylines"
                                            | "scantokens"
                                            | "endlinechar"
                                    )
                                    || config.protect.expl3 && command == "ExplSyntaxOn"
                                {
                                    package_verbatim.insert(
                                        declaration.name.clone(),
                                        VerbatimTerminator::AnyPosition,
                                    );
                                    break;
                                }
                                cursor = finish;
                            } else {
                                cursor = source.ceil_char_boundary(cursor + 1);
                            }
                        }
                        ranges.push(pos..declaration.end);
                        pos = declaration.end;
                        continue;
                    }
                    if let Some(finish) =
                        crate::packages::commands::physics_matrix_end(source, name, end)
                    {
                        ranges.push(pos..finish);
                        pos = finish;
                        continue;
                    }
                    if crate::packages::math::tabstack_matrix(name)
                        && package_context.at(pos).has_package("tabstackengine")
                        && let Some(arg) = crate::layout::signature_argument_ranges(
                            source,
                            end..source.len(),
                            b"om".iter().copied(),
                        )
                        .last()
                        && source.as_bytes()[arg.start] == b'{'
                    {
                        ranges.push(pos..arg.end);
                        pos = arg.end;
                        continue;
                    }
                    delayed_key_ranges.extend(
                        crate::packages::keys::delayed_ranges(source, name, end)
                            .into_iter()
                            .map(|range| (range.start, range.end)),
                    );
                    if let Some(branches) =
                        crate::packages::command_branch_ranges(source, name, end)
                    {
                        pending_branches
                            .extend(branches.into_iter().map(|range| (range.start, range.end)));
                    }
                    let package_data = crate::packages::command_data_ranges_in_context(
                        source,
                        name,
                        end,
                        &package_context.at(pos),
                    );
                    let handled_package_data = package_data.is_some();
                    if let Some(data) = package_data {
                        delayed_key_ranges.extend(
                            data.into_iter()
                                .filter(|range| range.start >= end)
                                .map(|range| (range.start, range.end)),
                        );
                    }
                    if let Some(finish) = (!handled_package_data && !protected_command)
                        .then(|| crate::packages::command_data_end(source, name, end))
                        .flatten()
                    {
                        ranges.push(end..finish);
                        pos = finish;
                        continue;
                    }
                    let plot_table_layout =
                        name == "addplot" && config.breaks.enabled && config.breaks.pgfplots_tables;
                    if let Some(range) = (if name == "pgfplotstableread"
                        && config.breaks.enabled
                        && config.breaks.pgfplots_named_tables
                    {
                        crate::packages::circuits_timing::table_arguments(source, end)
                            .map(|(options, data)| options.start..data.end)
                    } else if plot_table_layout {
                        // The row separator in the table options is data too.
                        crate::packages::circuits_timing::plot_table(source, end)
                            .map(|(options, data)| options.start..data.end)
                    } else {
                        crate::packages::circuits_timing::literal_data_range(source, end, name)
                    })
                    .or_else(|| {
                        crate::packages::tikz_diagrams::literal_data_range(
                            source,
                            end,
                            name,
                            catcode_scopes.last().is_some_and(|scope| scope.1),
                        )
                    })
                    .filter(|_| !protected_command)
                    {
                        pos = range.end;
                        ranges.push(range);
                        continue;
                    }
                }
                if base == "newif" {
                    let target = skip_trivia(source, end);
                    if let Some((target_name, target_end)) = command_at(source, target) {
                        conditional_bindings.assign(target_name, ConditionalMeaning::Other, false);
                        pos = target_end;
                        continue;
                    }
                }
                if matches!(base, "bgroup" | "begingroup" | "group_begin:") {
                    conditional_bindings.enter();
                    xparse_bindings.enter();
                    visual_overrides.enter();
                    catcode_scopes.push((
                        CatcodeTerminator::Fixed(if base == "group_begin:" {
                            "\\group_end:"
                        } else if base == "begingroup" {
                            "\\endgroup"
                        } else {
                            "\\egroup"
                        }),
                        catcode_scopes.last().is_some_and(|scope| scope.1),
                        pos,
                    ));
                }
                if matches!(base, "egroup" | "endgroup" | "group_end:") {
                    conditional_bindings.leave();
                    xparse_bindings.leave();
                    environment_readers.leave(catcode_scopes.len());
                    visual_overrides.leave();
                    catcode_scopes.pop();
                }
                if let Some(close) = loop_end(base)
                    && !conditional_bindings.assigned(base)
                {
                    conditional_loops.push((close, active_conditions.len()));
                } else if conditional_loops
                    .last()
                    .is_some_and(|&(close, _)| close == base)
                    && !conditional_bindings.assigned(base)
                    && let Some((_, before)) = conditional_loops.pop()
                    && active_conditions.len() == before + 1
                {
                    active_conditions.pop();
                }
                let constructed = literal_csname(source, pos);
                let (executed_name, executed_end) = constructed
                    .as_ref()
                    .map_or((base, end), |(value, finish)| (value.as_str(), *finish));
                // Unknown branches may skip this construction without expanding
                // it. Resolving a constructed terminator as unconditional would
                // close the branch early and misdiagnose its physical \fi.
                if constructed.is_some()
                    && executed_name == "fi"
                    && active_conditions.last().is_some_and(|condition| {
                        condition.meaning == ConditionalMeaning::Other
                            || condition.meaning == ConditionalMeaning::Case
                                && condition.selected.is_none()
                    })
                    && let Some((_, marker)) = inactive_branch_marker(
                        source,
                        executed_end,
                        config,
                        &conditional_bindings,
                        false,
                        false,
                    )
                {
                    let condition = active_conditions.pop().expect("active unknown condition");
                    let range = condition.start..marker.end;
                    if let Some(diagnostics) = diagnostics.as_deref_mut() {
                        diagnostics.push(crate::Diagnostic {
                            severity: crate::Severity::Warning,
                            message: "A conditional branch constructs a control-flow \
                                token; the conditional is preserved because its expansion \
                                depends on the selected branch"
                                .into(),
                            span: range.clone(),
                        });
                    }
                    ranges.push(range);
                    pos = marker.end;
                    continue;
                }
                let numeric = literal_numeric_condition(
                    source,
                    executed_name,
                    executed_end,
                    &conditional_bindings,
                );
                let mut meaning = numeric.map_or_else(
                    || conditional_bindings.meaning(executed_name, config),
                    |(meaning, _)| meaning,
                );
                if meaning == ConditionalMeaning::Ordinary
                    && !conditional_bindings.assigned(executed_name)
                    && inferred_condition(executed_name, source, executed_end)
                    && !(executed_name == "iffdef"
                        && package_context.at(pos).has_package("rec-thy"))
                {
                    meaning = ConditionalMeaning::Other;
                }
                if meaning == ConditionalMeaning::Unless {
                    pending_unless = true;
                    pos = executed_end;
                    continue;
                }
                if pending_unless {
                    meaning = match meaning {
                        ConditionalMeaning::True => ConditionalMeaning::False,
                        ConditionalMeaning::False => ConditionalMeaning::True,
                        ConditionalMeaning::Case => ConditionalMeaning::Other,
                        other => other,
                    };
                    pending_unless = false;
                }
                let mut skip_to = None;
                let mut preserve_dead = false;
                let mut case_tail = meaning == ConditionalMeaning::Case;
                let mut drawing_branch = numeric.is_some() || case_tail;
                match meaning {
                    ConditionalMeaning::True
                    | ConditionalMeaning::False
                    | ConditionalMeaning::Case
                    | ConditionalMeaning::Other => {
                        let case_number = (meaning == ConditionalMeaning::Case)
                            .then(|| {
                                literal_case_number(source, executed_end, &conditional_bindings)
                            })
                            .flatten();
                        let selected = case_number.map(|(number, _)| number);
                        active_conditions.push(ActiveCondition {
                            start: pos,
                            meaning,
                            selected,
                            branch: 0,
                            had_else: false,
                        });
                        if config.protect.inactive_branches
                            && (meaning == ConditionalMeaning::False
                                || meaning == ConditionalMeaning::Case
                                    && selected.is_some_and(|number| number != 0))
                        {
                            preserve_dead = meaning == ConditionalMeaning::False;
                            let start = case_number
                                .or_else(|| numeric.map(|(_, finish)| (0, finish)))
                                .map_or(executed_end, |(_, finish)| finish);
                            skip_to = inactive_branch_marker(
                                source,
                                start,
                                config,
                                &conditional_bindings,
                                true,
                                meaning == ConditionalMeaning::Case,
                            )
                            .map(|(_, marker)| (start, marker.start));
                        }
                    }
                    ConditionalMeaning::Else | ConditionalMeaning::Or => {
                        if let Some(condition) = active_conditions
                            .last_mut()
                            .filter(|condition| !condition.had_else)
                        {
                            let was_selected = condition.selected == Some(condition.branch);
                            if meaning == ConditionalMeaning::Else {
                                condition.had_else = true;
                            } else {
                                condition.branch += 1;
                            }
                            if config.protect.inactive_branches {
                                let skip_tail = meaning == ConditionalMeaning::Else
                                    && condition.meaning == ConditionalMeaning::True
                                    || condition.meaning == ConditionalMeaning::Case
                                        && condition.selected.is_some()
                                        && was_selected;
                                let skip_case_branch = meaning == ConditionalMeaning::Or
                                    && condition.meaning == ConditionalMeaning::Case
                                    && condition
                                        .selected
                                        .is_some_and(|number| number != condition.branch);
                                case_tail = condition.meaning == ConditionalMeaning::Case;
                                drawing_branch =
                                    case_tail || source[condition.start..].starts_with(r"\ifnum");
                                if skip_tail || skip_case_branch {
                                    skip_to = inactive_branch_marker(
                                        source,
                                        executed_end,
                                        config,
                                        &conditional_bindings,
                                        !skip_tail,
                                        !skip_tail,
                                    )
                                    .map(|(_, marker)| (executed_end, marker.start));
                                }
                            }
                        }
                    }
                    ConditionalMeaning::Fi => {
                        active_conditions.pop();
                    }
                    _ => (),
                }
                if let Some((start, finish)) = skip_to
                    && !(in_drawing
                        && config.whitespace.tikz
                        && drawing_branch
                        && crate::tikz::literal_branch(&source[start..finish], case_tail))
                {
                    if finish > start
                        && (preserve_dead
                            || dead_branch_needs_protection(
                                source,
                                start..finish,
                                config,
                                compiled,
                                &conditional_bindings,
                            ))
                    {
                        ranges.push(start..finish);
                    }
                    pos = finish;
                    continue;
                }
                if !config.syntax.commands.contains_key(base)
                    && !xparse_bindings.contains(false, base)
                    && let Some(finish) =
                        crate::packages::references::preprocessed_reference_end(source, base, end)
                {
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                // A local definition can give LaTeX's \verb an ordinary
                // parameter list. Its original delimiter reader resumes when
                // that definition goes out of scope.
                if (base != "verb" || xparse_bindings.get(false, base).is_none())
                    && protected_command
                    || configured.is_some_and(|r| r.verbatim)
                {
                    let finish = inline_end(source, name, end).ok_or_else(|| {
                        FormatError::Syntax(format!(
                            "unclosed verbatim command \\{name} at byte {pos}"
                        ))
                    })?;
                    ranges.push(pos..finish);
                    pos = finish;
                    continue;
                }
                // With the native printer on, keep enclosing branches visible
                // when an expl3 switch can cross their boundaries.
                if config.protect.expl3
                    && executed_name == "ExplSyntaxOn"
                    && (!config.code.expl3 || active_conditions.is_empty())
                    || config.protect.dynamic_catcodes
                        && (matches!(
                            executed_name,
                            "catcode" | "obeyspaces" | "obeylines" | "scantokens" | "endlinechar"
                        ) || crate::packages::code::catcode_value(executed_name).is_some())
                {
                    let mut catcodes = CatcodeScan::default();
                    let finish = dynamic_catcode_end(
                        source,
                        executed_name,
                        executed_end,
                        catcode_scopes
                            .last()
                            .map(|scope| scope.0.spelling())
                            .as_deref(),
                        global_catcode,
                        !xparse_bindings.contains(false, "active"),
                        &mut catcodes,
                    );
                    for declaration in catcodes.verbatim {
                        if declaration.end <= finish {
                            for name in declaration.names {
                                package_verbatim.insert(name, declaration.terminator);
                            }
                        }
                    }
                    if executed_name == "ExplSyntaxOn" {
                        // Literal factories in a preserved expl3 preamble still
                        // establish readers used by the following document.
                        let mut cursor = executed_end;
                        while cursor < finish {
                            if source.as_bytes()[cursor] == b'%' {
                                cursor = line_end(source, cursor);
                            } else if let Some((command, after)) = command_at(source, cursor) {
                                if matches!(
                                    command,
                                    "NewDocumentEnvironment"
                                        | "RenewDocumentEnvironment"
                                        | "DeclareDocumentEnvironment"
                                        | "ProvideDocumentEnvironment"
                                        | "newenvironment"
                                        | "renewenvironment"
                                        | "provideenvironment"
                                ) && let Some(declaration) =
                                    context_macro_declaration(source, cursor, command, after)
                                    && declaration.span.end <= finish
                                {
                                    if !command.starts_with("Provide")
                                        && !command.starts_with("provide")
                                        || !xparse_bindings.contains(true, &declaration.name)
                                    {
                                        let signature = declaration
                                            .arguments
                                            .as_ref()
                                            .and_then(|args| args.signature.as_deref())
                                            .and_then(xparse::Signature::parse);
                                        xparse_bindings.assign(
                                            true,
                                            declaration.name.clone(),
                                            signature,
                                            None,
                                            global_catcode,
                                        );
                                        environment_readers.assign(
                                            if global_catcode {
                                                0
                                            } else {
                                                catcode_scopes.len()
                                            },
                                            &declaration.name,
                                            EnvironmentReader::Ordinary,
                                        );
                                    }
                                    cursor = declaration.span.end;
                                } else if !package_commands_redefined.contains(command)
                                    && let Some(declaration) =
                                        crate::packages::environments::verbatim_declaration(
                                            source, command, after,
                                        )
                                    && declaration.end <= finish
                                {
                                    for name in declaration.names {
                                        package_verbatim.insert(name, declaration.terminator);
                                    }
                                    cursor = declaration.end;
                                } else if let Some((delimiter, enable, next)) =
                                    short_verbatim_declaration(source, command, after)
                                {
                                    if enable {
                                        short_verbatim.insert(delimiter);
                                    } else {
                                        short_verbatim.remove(&delimiter);
                                    }
                                    cursor = next;
                                } else {
                                    cursor = primitive_data_end(source, command, after)
                                        .or_else(|| delayed_data_end(source, command, after))
                                        .unwrap_or(after);
                                }
                            } else {
                                cursor = source.ceil_char_boundary(cursor + 1);
                            }
                        }
                    }
                    let message = match executed_name {
                        "ExplSyntaxOn" if !config.code.expl3 => Some("expl3 source preserved"),
                        "ExplSyntaxOn" => None,
                        "obeyspaces" => Some("space-sensitive region preserved"),
                        "obeylines" | "endlinechar" => Some("line-sensitive region preserved"),
                        _ => Some("dynamic catcode region preserved"),
                    };
                    if let Some(message) = message
                        && let Some(diagnostics) = diagnostics.as_deref_mut()
                    {
                        diagnostics.push(crate::Diagnostic {
                            severity: crate::Severity::Warning,
                            message: message.into(),
                            span: pos..end,
                        });
                    }
                    let start = if finish == source.len()
                        && !global_catcode
                        && catcode_scopes.first().is_some_and(|scope| {
                            if matches!(scope.0, CatcodeTerminator::Fixed("}")) {
                                balanced_end(source, scope.2, b'{', b'}').is_some()
                            } else {
                                source[scope.2..].contains(scope.0.spelling().as_ref())
                            }
                        }) {
                        // Unknown catcodes can hide closing braces of outer scopes.
                        catcode_scopes.first().map_or(pos, |scope| scope.2)
                    } else if catcodes.closed_scope {
                        conditional_bindings.leave();
                        visual_overrides.leave();
                        xparse_bindings.leave();
                        environment_readers.leave(catcode_scopes.len());
                        catcode_scopes.pop().map_or(pos, |scope| scope.2)
                    } else {
                        pos
                    };
                    ranges.push(start..finish);
                    pos = finish;
                    continue;
                }
                if config.protect.macro_bodies
                    && (config.protect.expl3 || protect_expl3_bodies)
                    && let Some(body) = crate::expl3_semantics::definition_body(source, name, end)
                {
                    macro_ranges.push(body);
                } else if config.protect.macro_bodies
                    && (latex_macro_definition(base)
                        || matches!(base, "def" | "gdef" | "edef" | "xdef" | "newcolumntype"))
                {
                    if let Some(range) = declaration_body() {
                        macro_ranges.push(range);
                    }
                } else if let Some(rule) =
                    config.syntax.commands.get(base).filter(|r| r.preserve_body)
                    && let Some(range) = raw_command_body(source, end, rule.arguments)
                {
                    macro_ranges.push(range);
                }
                pos = primitive_test_end(source, name, end)
                    .or_else(|| next_character_test_end(source, name, end))
                    .or_else(|| definition_header_with_body(source, name, end, declaration_body))
                    .unwrap_or(end);
                continue;
            }
        }
        {
            if c == b'{' {
                conditional_bindings.enter();
                xparse_bindings.enter();
                visual_overrides.enter();
                let drawing = !tikz_text_openings.remove(&pos)
                    && (catcode_scopes.last().is_some_and(|scope| scope.1)
                        || inline_tikz_start == Some(pos));
                if inline_tikz_start == Some(pos) {
                    visual_overrides.restore_default("pie");
                }
                catcode_scopes.push((CatcodeTerminator::Fixed("}"), drawing, pos));
            }
            if c == b'}' {
                conditional_bindings.leave();
                xparse_bindings.leave();
                environment_readers.leave(catcode_scopes.len());
                visual_overrides.leave();
                catcode_scopes.pop();
            }
            let reader_start = pos;
            pos += character.len_utf8();
            if config.syntax.special.is_empty() {
                let limit = delayed_key_ranges
                    .range(pos..)
                    .next()
                    .map_or(input_end, |(&start, _)| start.min(input_end));
                let limit = macro_ranges
                    .last()
                    .filter(|r| r.start >= pos)
                    .map_or(limit, |r| limit.min(r.start));
                let text = &source[pos..limit];
                let code_punctuation = package_context.at(pos).has_package("codedescribe");
                let structural = |byte| {
                    matches!(byte, b'\\' | b'%' | b'{' | b'}' | b'`')
                        || byte == b'$' && scan_drawing_math
                        || byte == b'!' && code_punctuation
                };
                // Stop at the first active delimiter in a single forward scan.
                // Short-verbatim delimiters can be non-ASCII source characters.
                let structural_offset = if short_verbatim.is_empty() {
                    text.bytes().position(structural)
                } else {
                    text.char_indices().find_map(|(offset, ch)| {
                        (ch.is_ascii() && structural(ch as u8) || short_verbatim.contains(&ch))
                            .then_some(offset)
                    })
                };
                while translation_sequences
                    .get(translation_index)
                    .is_some_and(|sequence| sequence.start < pos)
                {
                    translation_index += 1;
                }
                let translation_offset = translation_sequences
                    .get(translation_index)
                    .filter(|sequence| sequence.start < pos + text.len())
                    .map(|sequence| sequence.start - pos);
                let offset = match (structural_offset, translation_offset) {
                    (Some(structural), Some(translation)) => Some(structural.min(translation)),
                    (Some(structural), None) => Some(structural),
                    (None, Some(translation)) => Some(translation),
                    (None, None) => None,
                };
                pos += offset.unwrap_or(text.len());
                if let Some(windows) = &mut scan.windows
                    && !directives.is_disabled()
                    && noindent.is_empty()
                    && active_conditions.is_empty()
                    && branch_ends.is_empty()
                    && !catcode_scopes.last().is_some_and(|scope| scope.1)
                {
                    ReaderWindow::record(
                        windows,
                        reader_start..pos,
                        &short_verbatim,
                        code_punctuation,
                    );
                }
            }
        }
    }
    if let Some(result) = scan.final_short_verbs {
        let mut active: Vec<_> = short_verbatim.into_iter().collect();
        active.sort_unstable();
        result.set(active);
    }
    directives.finish(source.len(), &mut ranges);
    for (_, start) in noindent {
        ranges.push(start..source.len());
    }
    extend_skipped_environments(source, config, compiled, skipped_environments, &mut ranges)?;
    extend_legacy_line_protection(source, config, compiled, legacy_lines, &mut ranges)?;
    crate::ranges::merge_ranges(&mut ranges);
    Ok(ranges)
}

/// The syntactic role of a token in the layout lexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    /// A control sequence, possibly including operands consumed by its reader.
    Command,
    /// An environment opener, either spelled directly or resolved through an alias.
    BeginEnvironment,
    /// An environment closer, either spelled directly or resolved through an alias.
    EndEnvironment,
    /// A literal opening brace available to the structural parser.
    OpenBrace,
    /// A literal closing brace available to the structural parser.
    CloseBrace,
    /// A left square bracket; the structural parser decides whether it opens an argument.
    OpenBracket,
    /// A right square bracket, which may be ordinary text or close an argument.
    CloseBracket,
    /// A math shift such as `$`, `$$`, or a resolved inline shift alias.
    Math,
    /// A percent comment up to, but excluding, the next LF.
    Comment,
    /// Whitespace read separately from text and not recognized as a line ending.
    Space,
    /// An LF or CRLF read as a separate layout token.
    Newline,
    /// Ordinary text between structural boundaries; its span can include whitespace.
    Text,
    /// An opaque interval whose contents are skipped by the layout lexer.
    Protected,
    /// Opens a configured special region; the index selects its syntax rule.
    SpecialBegin(usize),
    /// Marks an interior delimiter of the indexed special region.
    SpecialMiddle(usize),
    /// Closes the special region identified by the rule index.
    SpecialEnd(usize),
}

/// A layout token spanning the original spelling, including any resolved environment alias.
#[derive(Debug, Clone)]
pub struct Token {
    /// The role assigned by the layout lexer.
    pub kind: TokenKind,
    /// Half-open byte range in the string passed to the lexer.
    pub span: Range<usize>,
    /// Resolved meaning while `span` retains the literal alias spelling.
    pub environment: Option<crate::config::EnvironmentAlias>,
}

impl Token {
    /// Returns the environment name, whether it opens, and its exclusive byte end.
    #[must_use]
    pub fn environment_at<'a>(&'a self, source: &'a str) -> Option<(&'a str, bool, usize)> {
        self.environment
            .as_ref()
            .map(|alias| (alias.environment.as_str(), alias.begin, self.span.end))
            .or_else(|| env_at(source, self.span.start))
    }
}

/// Compact record retained by internal layout snapshots. Alias handles stay
/// valid when token spans are rebased onto a new snapshot.
#[derive(Debug, Clone)]
pub(crate) struct LayoutToken {
    pub(crate) kind: TokenKind,
    pub(crate) span: Range<usize>,
    alias: Option<Arc<crate::config::EnvironmentAlias>>,
}

impl LayoutToken {
    pub(crate) fn environment_at<'a>(&'a self, source: &'a str) -> Option<(&'a str, bool, usize)> {
        self.alias.as_ref().map_or_else(
            || env_at(source, self.span.start),
            |alias| Some((alias.environment.as_str(), alias.begin, self.span.end)),
        )
    }
}

impl From<LayoutToken> for Token {
    fn from(token: LayoutToken) -> Self {
        Self {
            kind: token.kind,
            span: token.span,
            environment: token.alias.map(Arc::unwrap_or_clone),
        }
    }
}

trait LexRecord {
    type Pool: Default;
    fn record(
        kind: TokenKind,
        span: Range<usize>,
        alias: Option<&crate::config::EnvironmentAlias>,
        pool: &mut Self::Pool,
    ) -> Self;
}

impl LexRecord for LayoutToken {
    type Pool = HashSet<Arc<crate::config::EnvironmentAlias>>;
    fn record(
        kind: TokenKind,
        span: Range<usize>,
        alias: Option<&crate::config::EnvironmentAlias>,
        pool: &mut Self::Pool,
    ) -> Self {
        let alias = alias.map(|alias| {
            if let Some(shared) = pool.get(alias) {
                return Arc::clone(shared);
            }
            let shared = Arc::new(alias.clone());
            pool.insert(Arc::clone(&shared));
            shared
        });
        Self { kind, span, alias }
    }
}

impl LexRecord for Token {
    type Pool = ();
    fn record(
        kind: TokenKind,
        span: Range<usize>,
        alias: Option<&crate::config::EnvironmentAlias>,
        (): &mut (),
    ) -> Self {
        Self {
            kind,
            span,
            environment: alias.cloned(),
        }
    }
}

/// Tokenizes source using its configured protection rules.
///
/// # Errors
/// Propagates errors from protection scanning and [`lex_with_ranges`].
pub fn lex(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
) -> Result<Vec<Token>, FormatError> {
    let ranges = protected_ranges(source, config)?;
    lex_with_ranges(source, config, compiled, &ranges)
}

/// Tokenizes source with the supplied protected byte ranges.
///
/// # Errors
/// Returns an error if a configured special delimiter matches zero bytes or its
/// regex fails during matching, or if a control sequence is incomplete.
pub fn lex_with_ranges(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
    ranges: &[Range<usize>],
) -> Result<Vec<Token>, FormatError> {
    lex_ranges(source, config, compiled, ranges)
}

pub(crate) fn lex_layout_ranges(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
    ranges: &[Range<usize>],
) -> Result<Vec<LayoutToken>, FormatError> {
    lex_ranges(source, config, compiled, ranges)
}

fn lex_ranges<T: LexRecord>(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
    ranges: &[Range<usize>],
) -> Result<Vec<T>, FormatError> {
    let model = crate::source_model::SourceModel::with_ranges(source, config, ranges);
    lex_with_constructed_commands(
        source,
        config,
        compiled,
        ranges,
        model.constructed_commands(),
        Some(&model),
        source.len(),
    )
}

pub(crate) fn lex_with_analysis(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
    ranges: &[Range<usize>],
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> Result<Vec<LayoutToken>, FormatError> {
    let constructed_commands = analysis.constructed_commands(ranges);
    lex_with_constructed_commands(
        source,
        config,
        compiled,
        ranges,
        &constructed_commands,
        Some(analysis.model()),
        source.len(),
    )
}

fn special_delimiter_at(
    pos: usize,
    brace_depth: usize,
    rules: &[crate::config::SpecialRule],
    matches: &[SpecialMatches],
    stack: &mut Vec<(usize, usize)>,
) -> Option<(TokenKind, usize)> {
    if let Some(&(index, depth)) = stack.last() {
        if let Some(end) = at_match(&matches[index].end, pos) {
            stack.pop();
            return Some((TokenKind::SpecialEnd(index), end));
        }
        if depth == brace_depth
            && let Some(end) = at_match(&matches[index].middle, pos)
        {
            return Some((TokenKind::SpecialMiddle(index), end));
        }
    }
    for (index, rule) in rules.iter().enumerate() {
        if rule.verbatim || !rule.nested && stack.last().is_some_and(|&(open, _)| open == index) {
            continue;
        }
        if let Some(end) = at_match(&matches[index].begin, pos) {
            stack.push((index, brace_depth));
            return Some((TokenKind::SpecialBegin(index), end));
        }
    }
    None
}

#[derive(Default)]
struct LexMathState {
    brace_depth: usize,
    dollar_mode: Option<usize>,
    restricted_text: bool,
    pending_text_mode: bool,
    math_groups: Vec<Option<(Option<usize>, bool)>>,
}

impl LexMathState {
    fn open_group(&mut self) {
        self.math_groups.push(
            self.pending_text_mode
                .then_some((self.dollar_mode, self.restricted_text)),
        );
        if self.pending_text_mode {
            self.dollar_mode = None;
            self.restricted_text = true;
        }
    }

    fn close_group(&mut self) {
        if let Some(Some((saved_mode, saved_text))) = self.math_groups.pop() {
            self.dollar_mode = saved_mode;
            self.restricted_text = saved_text;
        }
    }

    fn shift_width(&mut self, tail: &str) -> usize {
        if self.dollar_mode == Some(1) {
            // Closing inline math consumes one shift, including the
            // first shift between adjacent formulas such as $a$$b$.
            self.dollar_mode = None;
            1
        } else if tail.starts_with("$$") && !self.restricted_text {
            self.dollar_mode = if self.dollar_mode == Some(2) {
                None
            } else {
                Some(2)
            };
            2
        } else {
            if self.dollar_mode.is_none() {
                self.dollar_mode = Some(1);
            }
            1
        }
    }

    fn control_token(
        &mut self,
        source: &str,
        mut pos: usize,
        control: Option<(&str, usize)>,
        model: Option<&crate::source_model::SourceModel>,
        constructed_commands: &PositionMap<(String, usize)>,
    ) -> Result<(TokenKind, usize), FormatError> {
        let kind = if let Some(alias) = model.and_then(|model| model.boundary_at(pos)) {
            pos = model
                .and_then(|model| {
                    model
                        .explicit_wrapper_end(pos)
                        .or_else(|| model.constructed_commands().get(pos).map(|(_, end)| *end))
                })
                .unwrap_or_else(|| control.expect("resolved alias token").1);
            self.pending_text_mode = false;
            if alias.begin {
                TokenKind::BeginEnvironment
            } else {
                TokenKind::EndEnvironment
            }
        } else if model.is_some_and(|model| model.inline_math_shift_at(pos)) {
            pos = control.expect("math shift alias").1;
            self.dollar_mode = if self.dollar_mode == Some(1) {
                None
            } else {
                Some(1)
            };
            self.pending_text_mode = false;
            TokenKind::Math
        } else if let Some((_, begin, end)) =
            control.and_then(|(name, end)| env_after_command(source, name, end))
        {
            pos = end;
            self.pending_text_mode = false;
            if begin {
                TokenKind::BeginEnvironment
            } else {
                TokenKind::EndEnvironment
            }
        } else {
            let (name, end) = control.ok_or_else(|| {
                FormatError::Syntax(format!("incomplete control sequence at byte {pos}"))
            })?;
            if matches!(name, "bgroup" | "begingroup") {
                self.open_group();
            } else if matches!(name, "egroup" | "endgroup") {
                self.close_group();
            }
            self.pending_text_mode = matches!(
                name.trim_end_matches('*'),
                "text"
                    | "textrm"
                    | "textsf"
                    | "texttt"
                    | "textnormal"
                    | "textup"
                    | "textit"
                    | "textsl"
                    | "textsc"
                    | "textmd"
                    | "textbf"
                    | "mbox"
                    | "hbox"
            );
            if let Some(finish) = primitive_data_end(source, name, end) {
                pos = finish;
                TokenKind::Protected
            } else if let Some(finish) = let_declaration_end(source, name, end) {
                pos = finish;
                TokenKind::Command
            } else {
                pos = constructed_commands
                    .get(pos)
                    .map(|(_, finish)| *finish)
                    .or_else(|| literal_csname(source, pos).map(|(_, finish)| finish))
                    .unwrap_or_else(|| {
                        primitive_test_end(source, name, end)
                            .or_else(|| next_character_test_end(source, name, end))
                            .or_else(|| definition_header_end(source, name, end))
                            .unwrap_or(end)
                    });
                TokenKind::Command
            }
        };
        Ok((kind, pos))
    }

    fn plain_token(
        &mut self,
        source: &str,
        mut pos: usize,
        next_protected: Option<&Range<usize>>,
        special_matches: &[SpecialMatches],
        special_starts: Option<&[usize]>,
    ) -> (TokenKind, usize) {
        let kind = match source.as_bytes()[pos] {
            b'%' => {
                pos = source[pos..].find('\n').map_or(source.len(), |i| pos + i);
                TokenKind::Comment
            }
            b'{' => {
                pos += 1;
                self.brace_depth += 1;
                self.open_group();
                self.pending_text_mode = false;
                TokenKind::OpenBrace
            }
            b'}' => {
                pos += 1;
                self.brace_depth = self.brace_depth.saturating_sub(1);
                self.close_group();
                self.pending_text_mode = false;
                TokenKind::CloseBrace
            }
            b'[' => {
                pos += 1;
                TokenKind::OpenBracket
            }
            b']' => {
                pos += 1;
                TokenKind::CloseBracket
            }
            b'$' => {
                pos += self.shift_width(&source[pos..]);
                TokenKind::Math
            }
            b'\r' if source.as_bytes().get(pos + 1) == Some(&b'\n') => {
                pos += 2;
                TokenKind::Newline
            }
            b'\n' => {
                pos += 1;
                TokenKind::Newline
            }
            b' ' | b'\t' | b'\r' => {
                pos += 1;
                while matches!(source.as_bytes().get(pos), Some(b' ' | b'\t')) {
                    pos += 1;
                }
                TokenKind::Space
            }
            _ => {
                pos += source[pos..]
                    .chars()
                    .next()
                    .expect("valid position")
                    .len_utf8();
                let special_limit = special_starts.map_or_else(
                    || {
                        special_matches
                            .iter()
                            .flat_map(|m| {
                                [
                                    next_match(&m.begin, pos),
                                    next_match(&m.middle, pos),
                                    next_match(&m.end, pos),
                                ]
                            })
                            .flatten()
                            .map(|m| m.start)
                            .min()
                            .unwrap_or(source.len())
                    },
                    |starts| {
                        starts
                            .get(starts.partition_point(|&start| start < pos))
                            .copied()
                            .unwrap_or(source.len())
                    },
                );
                while pos < source.len()
                    && !matches!(
                        source.as_bytes()[pos],
                        b'\\' | b'%' | b'{' | b'}' | b'[' | b']' | b'$'
                    )
                    && next_protected.is_none_or(|r| r.start != pos)
                    && pos < special_limit
                {
                    // Delimiters are ASCII; scanning bytes lands at a UTF-8 boundary.
                    pos += 1;
                }
                TokenKind::Text
            }
        };
        (kind, pos)
    }
}

fn lex_with_constructed_commands<T: LexRecord>(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
    ranges: &[Range<usize>],
    constructed_commands: &PositionMap<(String, usize)>,
    model: Option<&crate::source_model::SourceModel>,
    token_start_limit: usize,
) -> Result<Vec<T>, FormatError> {
    let mut pool = T::Pool::default();
    let special_matches = special_matches(source, config, compiled, false)?;
    // The lookup table pays for itself on long inputs with many special
    // ranges. Keep the original linear search for small documents where the
    // allocation and sort are a fixed cost.
    let special_starts = (source.len() >= 64 * 1024 && special_matches.len() > 1)
        .then(|| special_match_starts(&special_matches));
    let mut output = Vec::with_capacity((token_start_limit / 32).min(65_536));
    let mut pos = 0usize;
    let mut protected_index = 0usize;
    let source_tokens = model.map(crate::source_model::SourceModel::tokens);
    let mut source_token_index = 0usize;
    let opaque = model.map_or(&[][..], |model| model.opaque_ranges());
    let mut opaque_index = 0usize;
    let mut special_stack = Vec::new();
    let mut math = LexMathState::default();
    while pos < token_start_limit {
        // Both the semantic walk and this lexer advance in source order.
        // Each opaque interval is visited once, including overlapping spans.
        while opaque_index < opaque.len() && opaque[opaque_index].end <= pos {
            opaque_index += 1;
        }
        if let Some(range) = opaque.get(opaque_index).filter(|range| range.start <= pos) {
            output.push(T::record(
                TokenKind::Protected,
                pos..range.end,
                None,
                &mut pool,
            ));
            pos = range.end;
            continue;
        }
        while protected_index < ranges.len() && ranges[protected_index].end <= pos {
            protected_index += 1;
        }
        if let Some(range) = ranges.get(protected_index).filter(|r| r.start == pos) {
            output.push(T::record(
                TokenKind::Protected,
                range.clone(),
                None,
                &mut pool,
            ));
            pos = range.end;
            continue;
        }
        let start = pos;
        if let Some((kind, end)) = special_delimiter_at(
            pos,
            math.brace_depth,
            &config.syntax.special,
            &special_matches,
            &mut special_stack,
        ) {
            output.push(T::record(kind, start..end, None, &mut pool));
            pos = end;
            continue;
        }
        let (kind, end) = if source.as_bytes()[pos] == b'\\' {
            while source_tokens
                .and_then(|tokens| tokens.get(source_token_index))
                .is_some_and(|token| token.span.end <= pos)
            {
                source_token_index += 1;
            }
            let control = source_tokens
                .and_then(|tokens| tokens.get(source_token_index))
                .filter(|token| token.span.start == pos)
                .and_then(|token| token.control(source))
                .or_else(|| command_at(source, pos));
            math.control_token(source, pos, control, model, constructed_commands)?
        } else {
            math.plain_token(
                source,
                pos,
                ranges.get(protected_index),
                &special_matches,
                special_starts.as_deref(),
            )
        };
        pos = end;
        if !matches!(
            kind,
            TokenKind::Space | TokenKind::Newline | TokenKind::Comment | TokenKind::Command
        ) {
            math.pending_text_mode = false;
        }
        let alias = if matches!(
            kind,
            TokenKind::BeginEnvironment | TokenKind::EndEnvironment
        ) {
            model.and_then(|model| model.boundary_at(start))
        } else {
            None
        };
        output.push(T::record(kind, start..pos, alias, &mut pool));
    }
    Ok(output)
}

/// Opening, body and closing byte ranges of a matched environment.
#[derive(Debug, Clone)]
pub struct Environment {
    /// Resolved environment name shared by both boundaries.
    pub name: String,
    /// Byte span of the opening token, including the name in a literal opener.
    pub begin: Range<usize>,
    /// Bytes between the end of the opener and the start of the closer.
    pub body: Range<usize>,
    /// Closing token span, or an empty range where an opaque suffix begins.
    pub end: Range<usize>,
}

/// Finds the opening, body and closing spans of environments.
///
/// # Errors
/// Propagates syntax and tokenization errors and reports unmatched or mismatched
/// environment boundaries.
pub fn environment_ranges(source: &str, config: &Config) -> Result<Vec<Environment>, FormatError> {
    let compiled = compile(&config.syntax).map_err(FormatError::Syntax)?;
    let protected = protected_ranges(source, config)?;
    let tokens = lex_ranges(source, config, &compiled, &protected)?;
    environment_ranges_with_tokens(source, &tokens, &protected, config)
}

pub(crate) fn environment_ranges_with_tokens(
    source: &str,
    tokens: &[LayoutToken],
    protected: &[Range<usize>],
    config: &Config,
) -> Result<Vec<Environment>, FormatError> {
    let mut stack: Vec<(String, Range<usize>)> = Vec::new();
    let mut output = Vec::new();
    for token in tokens {
        match token.kind {
            TokenKind::BeginEnvironment => {
                let (name, _, _) = token.environment_at(source).expect("environment token");
                stack.push((name.into(), token.span.clone()));
            }
            TokenKind::EndEnvironment => {
                let (name, _, _) = token.environment_at(source).expect("environment token");
                if stack.is_empty()
                    && name == "document"
                    && matches!(
                        config.syntax.project_document_end,
                        Some(crate::config::ProjectDocumentEnd::Child(_))
                    )
                {
                    continue;
                }
                let (open, begin) = stack.pop().ok_or_else(|| {
                    FormatError::Syntax(format!(
                        "unexpected \\end{{{name}}} at byte {}",
                        token.span.start
                    ))
                })?;
                if open != name {
                    return Err(FormatError::Syntax(format!(
                        "environment {open:?} ended by {name:?} at byte {}",
                        token.span.start
                    )));
                }
                output.push(Environment {
                    name: open,
                    body: begin.end..token.span.start,
                    begin,
                    end: token.span.clone(),
                });
            }
            _ => (),
        }
    }
    if let Some((name, begin)) = stack.last() {
        if stack.len() == 1
            && name == "document"
            && matches!(
                config.syntax.project_document_end,
                Some(crate::config::ProjectDocumentEnd::Root(_))
            )
        {
            output.push(Environment {
                name: name.clone(),
                begin: begin.clone(),
                body: begin.end..source.len(),
                end: source.len()..source.len(),
            });
        } else if let Some(suffix) = opaque_suffix(source, protected, config) {
            for (name, begin) in stack {
                output.push(Environment {
                    name,
                    body: begin.end..suffix.start,
                    begin,
                    end: suffix.start..suffix.start,
                });
            }
        } else {
            return Err(FormatError::Syntax(format!(
                "unclosed environment {name:?} at byte {}",
                begin.start
            )));
        }
    }
    Ok(output)
}

/// The layout role of a structural block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    /// A recognized loop and its repeated body.
    Loop,
    /// A path or related drawing construct recognized by the `TikZ` reader.
    TikzPath,
    /// An environment whose interior is available to structural layout.
    Environment,
    /// An environment whose body is preserved as literal input.
    Verbatim,
    /// A command invocation that can own argument blocks.
    Command,
    /// An operand bound to a required argument slot.
    MandatoryArgument,
    /// An operand bound to an optional argument slot.
    OptionalArgument,
    /// A grouping construct without a more specific argument or key role.
    Group,
    /// A conditional from its opening test to its explicit or inferred end.
    Condition,
    /// A list item extending to its next sibling or the end of the enclosing list.
    Item,
    /// A heading and the content governed by its level within the enclosing block.
    Heading,
    /// A region delimited by a configured special rule or a recognized math delimiter.
    Special,
    /// A grouped value associated with a key, with the key stored as the block name.
    KeyValue,
    /// A group identified by a preceding name or a recognized package construct.
    NamedGroup,
}
impl BlockKind {
    /// Returns the category label used in structural diagnostics.
    #[must_use]
    pub const fn category(self) -> &'static str {
        match self {
            Self::Loop => "loop",
            Self::TikzPath => "tikz-path",
            Self::Environment => "environment",
            Self::Verbatim => "verbatim",
            Self::Command => "command",
            Self::MandatoryArgument => "mandatory-argument",
            Self::OptionalArgument => "optional-argument",
            Self::Group => "group",
            Self::Condition => "condition",
            Self::Item => "item",
            Self::Heading => "heading",
            Self::Special => "special",
            Self::KeyValue => "key-value",
            Self::NamedGroup => "named-group",
        }
    }
}
/// A structural region with byte spans and an optional parent index in the same block list.
#[derive(Debug, Clone)]
pub struct Block {
    /// Structural role used to select layout behavior.
    pub kind: BlockKind,
    /// Command, environment, key, or other identifying name; empty for unnamed blocks.
    pub name: String,
    /// Half-open byte range identifying the opener in the parsed text.
    pub begin: Range<usize>,
    /// Half-open byte range of the content governed by this block.
    pub body: Range<usize>,
    /// Closing byte span; an inferred end can be a zero-width boundary.
    pub end: Range<usize>,
    /// Index of the enclosing block in the same result, or `None` at the top level.
    pub parent: Option<usize>,
    /// Interior marker spans paired with `true` for `\or`, `false` for `\else` or a special middle.
    pub branches: Vec<(bool, Range<usize>)>,
}

/// Finds complete verbatim environment blocks among the protected regions.
///
/// # Errors
/// Propagates errors from [`protected_ranges`].
pub fn verbatim_blocks(source: &str, config: &Config) -> Result<Vec<Block>, FormatError> {
    let protected = protected_ranges(source, config)?;
    Ok(
        parse_verbatim_blocks_with_ranges(source, &protected, &mut OwnedNames)
            .into_iter()
            .map(Block::from)
            .collect(),
    )
}

pub(crate) fn verbatim_blocks_with_ranges(
    source: &str,
    protected: &[Range<usize>],
) -> Vec<SharedBlock> {
    parse_verbatim_blocks_with_ranges(source, protected, &mut NamePool::default())
}

fn parse_verbatim_blocks_with_ranges<S: NameStore>(
    source: &str,
    protected: &[Range<usize>],
    names: &mut S,
) -> Vec<StructuralBlock<S::Name>> {
    let mut output = Vec::new();
    for range in protected {
        if let Some((name, true, begin_end)) = env_at(source, range.start) {
            let closing = format!("\\end{{{name}}}");
            if !source[range.clone()].ends_with(&closing) {
                continue;
            }
            let end_start = range.end - closing.len();
            output.push(StructuralBlock {
                kind: BlockKind::Verbatim,
                name: names.make(name),
                begin: range.start..begin_end,
                body: begin_end..end_start,
                end: end_start..range.end,
                parent: None,
                branches: Vec::new(),
            });
        }
    }
    output
}

/// Collects structural tokens and their nested blocks.
///
/// # Errors
/// Returns an error if protection scanning, tokenization, or matching block
/// openers and closers fails.
pub fn blocks(
    source: &str,
    config: &crate::CompiledConfig,
) -> Result<(Vec<Token>, Vec<Block>), FormatError> {
    let protected = protected_ranges(source, &config.config)?;
    let analysis = crate::source_analysis::SourceAnalysis::new(source, &config.config, &protected);
    blocks_with_analysis(source, config, &protected, &analysis)
}

/// Collects tokens and blocks with the given source regions protected.
///
/// # Errors
/// Returns an error if tokenization fails or structural delimiters cannot be paired.
pub fn blocks_with_ranges(
    source: &str,
    config: &crate::CompiledConfig,
    protected: &[Range<usize>],
) -> Result<(Vec<Token>, Vec<Block>), FormatError> {
    // Configuration protection supplies declaration context when it is valid.
    // Explicit raw ranges also admit otherwise incomplete source fragments.
    let metadata_protected = config
        .config
        .syntax
        .infer_list_environments
        .then(|| protected_ranges(source, &config.config).ok())
        .flatten();
    let analysis = crate::source_analysis::SourceAnalysis::new(
        source,
        &config.config,
        metadata_protected.as_deref().unwrap_or(protected),
    );
    blocks_with_analysis(source, config, protected, &analysis)
}

pub(crate) fn shared_blocks_with_ranges(
    source: &str,
    config: &crate::CompiledConfig,
    protected: &[Range<usize>],
) -> Result<(Vec<LayoutToken>, Vec<SharedBlock>), FormatError> {
    // Configuration protection supplies declaration context when it is valid.
    // Explicit raw ranges also admit otherwise incomplete source fragments.
    let metadata_protected = config
        .config
        .syntax
        .infer_list_environments
        .then(|| protected_ranges(source, &config.config).ok())
        .flatten();
    let analysis = crate::source_analysis::SourceAnalysis::new(
        source,
        &config.config,
        metadata_protected.as_deref().unwrap_or(protected),
    );
    shared_blocks_with_analysis(source, config, protected, &analysis)
}

pub(crate) fn shared_blocks_with_analysis(
    source: &str,
    config: &crate::CompiledConfig,
    protected: &[Range<usize>],
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> Result<(Vec<LayoutToken>, Vec<SharedBlock>), FormatError> {
    let tokens = lex_with_analysis(source, &config.config, &config.syntax, protected, analysis)?;
    let blocks = blocks_from_tokens(source, config, protected, analysis, &tokens)?;
    Ok((tokens, blocks))
}

pub(crate) fn blocks_with_analysis(
    source: &str,
    config: &crate::CompiledConfig,
    protected: &[Range<usize>],
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
) -> Result<(Vec<Token>, Vec<Block>), FormatError> {
    let tokens = lex_with_analysis(source, &config.config, &config.syntax, protected, analysis)?;
    let blocks = parse_blocks_from_tokens(
        source,
        config,
        protected,
        analysis,
        &tokens,
        &mut OwnedNames,
    )?;
    Ok((
        tokens.into_iter().map(Token::from).collect(),
        blocks.into_iter().map(Block::from).collect(),
    ))
}

pub(crate) fn blocks_from_tokens(
    source: &str,
    config: &crate::CompiledConfig,
    protected: &[Range<usize>],
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    tokens: &[LayoutToken],
) -> Result<Vec<SharedBlock>, FormatError> {
    parse_blocks_from_tokens(
        source,
        config,
        protected,
        analysis,
        tokens,
        &mut NamePool::default(),
    )
}

type BoundaryPairs = Vec<(usize, usize)>;

fn scoped_pairs(events: &[(usize, bool, Option<usize>)]) -> (BoundaryPairs, BoundaryPairs) {
    let mut local_pairs = Vec::new();
    let mut unmatched_open = Vec::new();
    let mut unmatched_close = Vec::new();
    let mut stacks = HashMap::<Option<usize>, Vec<usize>>::new();

    for &(position, is_open, owner) in events {
        if is_open {
            stacks.entry(owner).or_default().push(position);
        } else if let Some(open) = stacks.get_mut(&owner).and_then(Vec::pop) {
            local_pairs.push((open, position));
        } else {
            unmatched_close.push((position, owner));
        }
    }

    for (owner, opens) in stacks {
        unmatched_open.extend(opens.into_iter().map(|position| (position, owner)));
    }
    unmatched_open.sort_by_key(|(position, _)| *position);
    unmatched_close.sort_by_key(|(position, _)| *position);

    let mut cross_pairs = Vec::new();
    // Only infer fragments inside braced source. Top-level errors must still
    // be diagnosed, even if a stored argument contains the opposite delimiter.
    let has_owned_open = unmatched_open.iter().any(|(_, owner)| owner.is_some());
    let has_owned_close = unmatched_close.iter().any(|(_, owner)| owner.is_some());
    if has_owned_open && has_owned_close {
        let mut closes_by_owner = HashMap::<usize, Vec<usize>>::new();
        for (index, (_, owner)) in unmatched_close.iter().enumerate() {
            if let Some(owner) = owner {
                closes_by_owner.entry(*owner).or_default().push(index);
            }
        }

        let mut close_offsets = HashMap::<usize, usize>::with_capacity(closes_by_owner.len());
        let mut earliest_closes =
            BinaryHeap::<Reverse<(usize, usize)>>::with_capacity(closes_by_owner.len());
        for (&owner, closes) in &closes_by_owner {
            earliest_closes.push(Reverse((closes[0], owner)));
        }

        for &(open, open_owner) in &unmatched_open {
            let Some(open_owner) = open_owner else {
                continue;
            };
            let Some(Reverse(first)) = earliest_closes.pop() else {
                break;
            };
            let selected = if first.1 != open_owner {
                first
            } else if let Some(Reverse(second)) = earliest_closes.pop() {
                earliest_closes.push(Reverse(first));
                second
            } else {
                earliest_closes.push(Reverse(first));
                continue;
            };

            let (close_index, close_owner) = selected;
            cross_pairs.push((open, unmatched_close[close_index].0));
            let offset = close_offsets.entry(close_owner).or_default();
            *offset += 1;
            if let Some(&next_close) = closes_by_owner[&close_owner].get(*offset) {
                earliest_closes.push(Reverse((next_close, close_owner)));
            }
        }
    }

    (local_pairs, cross_pairs)
}

fn finish_block_spans<N: BlockName>(
    source_len: usize,
    config: &Config,
    blocks: &mut [StructuralBlock<N>],
) {
    // TeX conditionals and groups have independent lifetimes. Crossing scopes
    // share their enclosing parent so indentation only uses containing scopes.
    for i in 0..blocks.len() {
        if matches!(blocks[i].kind, BlockKind::Item | BlockKind::Heading) {
            continue;
        }
        while let Some(parent) = blocks[i].parent {
            if blocks[parent].begin.start <= blocks[i].begin.start
                && blocks[i].end.end <= blocks[parent].end.end
            {
                break;
            }
            blocks[i].parent = blocks[parent].parent;
        }
    }
    // Items and headings span following content until a sibling or enclosing end.
    let mut next_item: HashMap<Option<usize>, usize> = HashMap::new();
    let mut next_headings: HashMap<Option<usize>, Vec<(usize, usize)>> = HashMap::new();
    for i in (0..blocks.len()).rev() {
        if blocks[i].kind == BlockKind::Item {
            let parent = blocks[i].parent;
            let end = next_item
                .get(&parent)
                .copied()
                .unwrap_or_else(|| parent.map_or(source_len, |p| blocks[p].body.end));
            blocks[i].body.end = end;
            blocks[i].end = end..end;
            next_item.insert(parent, blocks[i].begin.start);
        } else if blocks[i].kind == BlockKind::Heading {
            let base = blocks[i].name.trim_end_matches('*');
            let level = config.syntax.headings.get(base).map_or(1, |h| h.level);
            let headings = next_headings.entry(blocks[i].parent).or_default();
            while headings
                .last()
                .is_some_and(|&(next_level, _)| next_level > level)
            {
                headings.pop();
            }
            let end = headings.last().map_or_else(
                || blocks[i].parent.map_or(source_len, |p| blocks[p].body.end),
                |&(_, start)| start,
            );
            // In [heading=\section] a signature reader can take the enclosing
            // ']' as an unbraced title. The reference has no body past it.
            blocks[i].body.start = blocks[i].body.end.min(end);
            blocks[i].body.end = end;
            blocks[i].end = end..end;
            headings.push((level, blocks[i].begin.start));
        }
    }
}

type BoundaryEvents = Vec<(usize, bool, Option<usize>)>;

#[derive(Default)]
struct BlockBoundaryPairs {
    environment_ends: HashMap<usize, usize>,
    paired_brackets: HashSet<usize>,
    cross_argument_environments: HashSet<usize>,
    cross_argument_control_groups: HashSet<usize>,
    cross_argument_math: HashSet<usize>,
}

#[derive(Default)]
struct BlockBoundaryScan {
    pairs: BlockBoundaryPairs,
    environment_headers: Vec<(usize, usize)>,
    brace_groups: Vec<usize>,
    enclosing_environments: Vec<usize>,
    simple_group_environments: HashMap<usize, Option<usize>>,
    open_brackets: Vec<usize>,
    bracket_scopes: Vec<usize>,
    environment_events: HashMap<String, BoundaryEvents>,
    control_group_events: HashMap<&'static str, BoundaryEvents>,
    math_events: HashMap<usize, BoundaryEvents>,
    math_next_is_open: HashMap<usize, bool>,
}

impl BlockBoundaryScan {
    fn observe_bracket(&mut self, token: &LayoutToken) {
        // Square brackets in prose are printable characters. Infer an
        // unowned bracket group only when it closes in the same TeX scope.
        match token.kind {
            TokenKind::BeginEnvironment | TokenKind::OpenBrace => {
                self.bracket_scopes.push(self.open_brackets.len());
            }
            TokenKind::EndEnvironment | TokenKind::CloseBrace => {
                self.open_brackets
                    .truncate(self.bracket_scopes.pop().unwrap_or(0));
            }
            TokenKind::OpenBracket => self.open_brackets.push(token.span.start),
            TokenKind::CloseBracket
                if self.open_brackets.len() > self.bracket_scopes.last().copied().unwrap_or(0) =>
            {
                self.pairs.paired_brackets.insert(
                    self.open_brackets
                        .pop()
                        .expect("open bracket in this scope"),
                );
            }
            _ => {}
        }
    }

    fn observe(
        &mut self,
        source: &str,
        token: &LayoutToken,
        model: &crate::source_model::SourceModel,
    ) {
        while self
            .environment_headers
            .last()
            .is_some_and(|&(end, _)| token.span.start >= end)
        {
            self.environment_headers.pop();
        }
        let brace_owner = self.brace_groups.last().copied();
        self.observe_bracket(token);
        match token.kind {
            TokenKind::BeginEnvironment => {
                let (name, _, _) = token.environment_at(source).expect("environment token");
                self.enclosing_environments.push(token.span.start);
                self.environment_events
                    .entry(name.to_owned())
                    .or_default()
                    .push((token.span.start, true, brace_owner));
                let start = skip_trivia(source, token.span.end);
                if source.as_bytes().get(start) == Some(&b'[')
                    && let Some(end) = balanced_end(source, start, b'[', b']')
                    && crate::packages::header_signature(name)
                        .is_some_and(|shape| shape.starts_with('o'))
                {
                    self.environment_headers
                        .push((end, self.enclosing_environments.len()));
                }
            }
            TokenKind::EndEnvironment => {
                let (name, _, _) = token.environment_at(source).expect("environment token");
                if self
                    .environment_headers
                    .last()
                    .is_some_and(|&(_, depth)| self.enclosing_environments.len() == depth)
                {
                    self.pairs
                        .cross_argument_environments
                        .insert(token.span.start);
                    return;
                }
                self.enclosing_environments.pop();
                self.environment_events
                    .entry(name.to_owned())
                    .or_default()
                    .push((token.span.start, false, brace_owner));
            }
            TokenKind::OpenBrace => self.brace_groups.push(token.span.start),
            TokenKind::CloseBrace => {
                self.brace_groups.pop();
            }
            TokenKind::Math => {
                let width = token.span.len();
                let is_open = *self.math_next_is_open.entry(width).or_insert(true);
                self.math_next_is_open.insert(width, !is_open);
                self.math_events.entry(width).or_default().push((
                    token.span.start,
                    is_open,
                    brace_owner,
                ));
            }
            TokenKind::Command => {
                if let Some((name, _)) = command_at(source, token.span.start) {
                    match if model.opens_group_at(token.span.start) {
                        "begingroup"
                    } else if model.closes_group_at(token.span.start) {
                        "endgroup"
                    } else {
                        conditions::canonical_condition_control(name.trim_end_matches('*'))
                    } {
                        name @ ("begingroup" | "endgroup") => {
                            self.simple_group_environments.insert(
                                token.span.start,
                                self.enclosing_environments.last().copied(),
                            );
                            self.control_group_events.entry("group").or_default().push((
                                token.span.start,
                                name == "begingroup",
                                brace_owner,
                            ));
                        }
                        "bgroup" => self.control_group_events.entry("brace").or_default().push((
                            token.span.start,
                            true,
                            brace_owner,
                        )),
                        "egroup" => self.control_group_events.entry("brace").or_default().push((
                            token.span.start,
                            false,
                            brace_owner,
                        )),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn finish(mut self) -> BlockBoundaryPairs {
        for events in self.environment_events.values() {
            let (local_pairs, cross_pairs) = scoped_pairs(events);
            for (start, end) in local_pairs {
                self.pairs.environment_ends.insert(start, end);
            }
            for (start, end) in cross_pairs {
                self.pairs.cross_argument_environments.insert(start);
                self.pairs.cross_argument_environments.insert(end);
            }
        }
        for (kind, events) in &self.control_group_events {
            let (local_pairs, cross_pairs) = scoped_pairs(events);
            if *kind == "group" {
                // An environment's implicit endgroup can close a simple group
                // opened in its body, leaving the explicit endgroup for later.
                // Keep the named environment tree intact for indentation.
                for (start, end) in local_pairs {
                    let Some(inner) = self.simple_group_environments[&start] else {
                        continue;
                    };
                    if self
                        .pairs
                        .environment_ends
                        .get(&inner)
                        .is_some_and(|&close| close < end)
                        && self.simple_group_environments[&end].is_none_or(|outer| {
                            outer < inner
                                && self
                                    .pairs
                                    .environment_ends
                                    .get(&outer)
                                    .is_some_and(|&close| end < close)
                        })
                    {
                        self.pairs
                            .cross_argument_control_groups
                            .extend([start, end]);
                    }
                }
            }
            for (start, end) in cross_pairs {
                self.pairs.cross_argument_control_groups.insert(start);
                self.pairs.cross_argument_control_groups.insert(end);
            }
        }
        for events in self.math_events.values() {
            let (_, cross_pairs) = scoped_pairs(events);
            for (start, end) in cross_pairs {
                self.pairs.cross_argument_math.insert(start);
                self.pairs.cross_argument_math.insert(end);
            }
        }
        self.pairs
    }
}

struct BlockArgumentRanges {
    deferred_ranges: Vec<Range<usize>>,
    literal_ranges: Vec<Range<usize>>,
    reverse_if_condition_arguments: HashMap<usize, Range<usize>>,
}

fn block_argument_ranges(
    source: &str,
    config: &Config,
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    tokens: &[LayoutToken],
) -> BlockArgumentRanges {
    let mut deferred_ranges: Vec<Range<usize>> = analysis
        .model()
        .declarations()
        .iter()
        .map(|declaration| declaration.body.clone())
        .collect();
    let mut literal_ranges = Vec::new();
    let mut prior_literals = std::collections::BTreeMap::<usize, usize>::new();
    let mut expl_syntax = false;
    let mut reverse_if_condition_arguments = HashMap::<usize, Range<usize>>::new();
    for token in tokens
        .iter()
        .filter(|token| token.kind == TokenKind::Command)
    {
        if prior_literals
            .range(..=token.span.start)
            .next_back()
            .is_some_and(|(_, &end)| token.span.start < end)
        {
            continue;
        }
        let Some((name, end)) = command_at(source, token.span.start) else {
            continue;
        };
        if matches!(name, "ExplSyntaxOn" | "ExplSyntaxOff") {
            expl_syntax = name == "ExplSyntaxOn";
            continue;
        }
        // In ordinary TeX a relation such as \rho_p:p is a math symbol,
        // a subscript and a colon. Its p cannot introduce parameter text.
        if name.contains(':')
            && (expl_syntax
                || !crate::math_layout::known_math_command(
                    name.split(['_', ':']).next().unwrap_or(name),
                ))
            && !expansion_precedes(source, token.span.start)
            && let Some(call) = crate::code_layout::expl3::parse_call(source, name, end)
        {
            for (slot, argument) in call.arguments.iter().enumerate() {
                if crate::code_layout::expl3::is_code_argument(&call, slot) {
                    deferred_ranges.push(argument.range.clone());
                    if call.base == "reverse_if"
                        && slot == 0
                        && call.signature.as_bytes()[slot] == b'N'
                        && let Some((condition, _)) = command_at(source, argument.range.start)
                        && is_condition_command(condition, config)
                    {
                        reverse_if_condition_arguments
                            .insert(argument.range.start, argument.range.clone());
                    }
                } else if !(call.signature.as_bytes()[slot] == b'N'
                    && argument.range.len() == 1
                    && matches!(
                        source.as_bytes().get(argument.range.start),
                        Some(b'{' | b'}')
                    ))
                {
                    prior_literals.insert(argument.range.start, argument.range.end);
                    literal_ranges.push(argument.range.clone());
                }
            }
        }
    }
    deferred_ranges.sort_by_key(|range| (range.start, std::cmp::Reverse(range.end)));
    deferred_ranges.dedup();
    literal_ranges.sort_by_key(|range| (range.start, std::cmp::Reverse(range.end)));
    literal_ranges.dedup();
    BlockArgumentRanges {
        deferred_ranges,
        literal_ranges,
        reverse_if_condition_arguments,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Block nesting, conditional scopes, and argument boundaries are paired in one ordered token pass."
)]
fn parse_blocks_from_tokens<S: NameStore>(
    source: &str,
    config: &crate::CompiledConfig,
    protected: &[Range<usize>],
    analysis: &crate::source_analysis::SourceAnalysis<'_>,
    tokens: &[LayoutToken],
    names: &mut S,
) -> Result<Vec<StructuralBlock<S::Name>>, FormatError> {
    let mut blocks: Vec<StructuralBlock<S::Name>> = Vec::new();
    let constructed_commands = analysis.constructed_commands(protected);
    let mut stack: Vec<usize> = Vec::new();
    let mut pending: Option<usize> = None;
    let mut new_if = false;
    let mut known_conditions: HashSet<String> =
        config.config.syntax.conditions.iter().cloned().collect();
    let mut case_list_delimiters = HashSet::new();
    let mut conditional_bindings = ConditionalBindings::default();
    let mut condition_meanings = HashMap::new();
    let mut condition_scopes = HashMap::<usize, Option<usize>>::new();
    let BlockArgumentRanges {
        deferred_ranges,
        literal_ranges,
        reverse_if_condition_arguments,
    } = block_argument_ranges(source, &config.config, analysis, tokens);
    let mut active_deferred = Vec::new();
    let mut next_deferred = 0;
    let mut active_literal = Vec::new();
    let mut next_literal = 0;
    let mut list_environments: HashSet<String> = config
        .config
        .syntax
        .list_environments
        .iter()
        .cloned()
        .collect();
    if config.config.syntax.infer_list_environments {
        list_environments.extend(analysis.inferred_lists(&config.syntax).iter().cloned());
        for name in crate::packages::implicit_list_environments() {
            if analysis.implicit_list(name) {
                list_environments.insert(name.into());
            }
        }
    }
    let mut argument_counts: HashMap<usize, usize> = HashMap::new();
    let mut command_headers: HashMap<usize, Vec<Range<usize>>> = HashMap::new();
    let mut loop_conditions: HashMap<usize, usize> = HashMap::new();
    let mut configured_headers: HashMap<usize, Vec<Range<usize>>> = HashMap::new();
    let mut forest_groups = HashMap::new();
    let mut boundaries = BlockBoundaryScan::default();
    for token in tokens {
        boundaries.observe(source, token, analysis.model());
    }
    let BlockBoundaryPairs {
        environment_ends,
        paired_brackets,
        cross_argument_environments,
        cross_argument_control_groups,
        cross_argument_math,
    } = boundaries.finish();
    for token in tokens {
        while next_literal < literal_ranges.len()
            && literal_ranges[next_literal].start <= token.span.start
        {
            if literal_ranges[next_literal].end > token.span.start {
                active_literal.push(next_literal);
            }
            next_literal += 1;
        }
        active_literal.retain(|&region| literal_ranges[region].end > token.span.start);
        if !active_literal.is_empty() {
            pending = None;
            continue;
        }
        while next_deferred < deferred_ranges.len()
            && deferred_ranges[next_deferred].start <= token.span.start
        {
            if deferred_ranges[next_deferred].end > token.span.start {
                active_deferred.push(next_deferred);
            }
            next_deferred += 1;
        }
        active_deferred.retain(|&region| deferred_ranges[region].end > token.span.start);
        let deferred_scope = active_deferred.last().copied();
        let expired: Vec<usize> = condition_scopes
            .iter()
            .filter_map(|(&condition, scope)| {
                scope
                    .filter(|&scope| deferred_ranges[scope].end <= token.span.start)
                    .map(|_| condition)
            })
            .collect();
        for condition in expired {
            let scope = condition_scopes
                .remove(&condition)
                .flatten()
                .expect("expired deferred condition");
            let end = deferred_ranges[scope].end;
            stack.retain(|&open| open != condition);
            blocks[condition].body.end = end;
            blocks[condition].end = end..end;
        }
        let parent = stack.last().copied();
        macro_rules! add {
            ($kind:expr, $name:expr, $parent:expr) => {{
                let index = blocks.len();
                blocks.push(StructuralBlock {
                    kind: $kind,
                    name: $name,
                    begin: token.span.clone(),
                    body: token.span.end..source.len(),
                    end: source.len()..source.len(),
                    parent: $parent,
                    branches: Vec::new(),
                });
                index
            }};
        }
        match token.kind {
            TokenKind::BeginEnvironment => {
                let (name, _, _) = token.environment_at(source).expect("environment token");
                if cross_argument_environments.contains(&token.span.start) {
                    pending = None;
                    continue;
                }
                if dynamic_environment_name(name) {
                    pending = None;
                    continue;
                }
                let i = add!(BlockKind::Environment, names.make(name), parent);
                if name == "forest"
                    && config.config.trees.forest
                    && !config
                        .config
                        .syntax
                        .environment_arguments
                        .contains_key(name)
                    && !analysis.declared_environments().contains(name)
                    && let Some(&end) = environment_ends.get(&token.span.start)
                {
                    let body = token.span.end..end;
                    let header = crate::layout::environment_header_end(
                        source,
                        body,
                        name,
                        &config.config,
                        analysis,
                    );
                    crate::tree_layout::forest_groups(
                        source,
                        header..end,
                        tokens,
                        &mut forest_groups,
                    );
                }
                if let Some(rule) = config
                    .config
                    .syntax
                    .environment_arguments
                    .get(name)
                    .filter(|_| {
                        !config
                            .config
                            .syntax
                            .inferred_environment_arguments
                            .contains_key(name)
                    })
                    .or_else(|| {
                        analysis
                            .model()
                            .environment_arguments_at_begin(token.span.start)
                    })
                {
                    let limit = environment_ends
                        .get(&token.span.start)
                        .copied()
                        .unwrap_or(source.len());
                    configured_headers.insert(
                        i,
                        crate::layout::configured_environment_argument_ranges(
                            source,
                            token.span.end..limit,
                            rule,
                        ),
                    );
                } else if let Some(signature) = crate::packages::header_signature(name)
                    .filter(|signature| xparse::extended(signature))
                    .filter(|_| !analysis.declared_environments().contains(name))
                {
                    let limit = environment_ends
                        .get(&token.span.start)
                        .copied()
                        .unwrap_or(source.len());
                    let rule = crate::config::EnvironmentArguments {
                        signature: Some(signature.to_owned()),
                        ..Default::default()
                    };
                    configured_headers.insert(
                        i,
                        crate::layout::configured_environment_argument_ranges(
                            source,
                            token.span.end..limit,
                            &rule,
                        ),
                    );
                } else if crate::packages::scoped_header_signature(name).is_some() {
                    let limit = environment_ends
                        .get(&token.span.start)
                        .copied()
                        .unwrap_or(source.len());
                    let body = token.span.end..limit;
                    if let Some(rule) = analysis.box_arguments_at(name, token.span.end) {
                        configured_headers.insert(
                            i,
                            crate::layout::configured_environment_argument_ranges(
                                source, body, &rule,
                            ),
                        );
                    } else if analysis.visual_header_active(name, token.span.end) {
                        let signature =
                            crate::packages::scoped_invocation_signature(source, body.start, name)
                                .expect("known visual/science header");
                        configured_headers.insert(
                            i,
                            crate::layout::signature_argument_ranges(
                                source,
                                body,
                                signature.bytes(),
                            ),
                        );
                    }
                }
                stack.push(i);
                conditional_bindings.enter();
                pending = Some(i);
            }
            TokenKind::EndEnvironment => {
                let (name, _, _) = token.environment_at(source).expect("environment token");
                if cross_argument_environments.contains(&token.span.start) {
                    pending = None;
                    continue;
                }
                if dynamic_environment_name(name) {
                    pending = None;
                    continue;
                }
                if stack.is_empty()
                    && name == "document"
                    && matches!(
                        config.config.syntax.project_document_end,
                        Some(crate::config::ProjectDocumentEnd::Child(_))
                    )
                {
                    continue;
                }
                let position = stack
                    .iter()
                    .rposition(|&i| blocks[i].kind != BlockKind::Condition)
                    .ok_or_else(|| {
                        FormatError::Syntax(format!(
                            "unexpected \\end{{{name}}} at byte {}",
                            token.span.start
                        ))
                    })?;
                let i = stack.remove(position);
                if blocks[i].kind != BlockKind::Environment || blocks[i].name != name {
                    return Err(FormatError::StructuralMismatch {
                        closing: format!("mismatched \\end{{{name}}}"),
                        opening: format!(
                            "innermost open {} {:?} starts",
                            blocks[i].kind.category(),
                            blocks[i].name
                        ),
                        opener: blocks[i].begin.start,
                        closer: token.span.clone(),
                    });
                }
                blocks[i].body.end = token.span.start;
                blocks[i].end = token.span.clone();
                conditional_bindings.leave();
                pending = None;
            }
            TokenKind::OpenBrace | TokenKind::OpenBracket => {
                if case_list_delimiters.remove(&token.span.start) {
                    continue;
                }
                if token.kind == TokenKind::OpenBrace {
                    conditional_bindings.enter();
                }
                if let Some(group) = forest_groups.get(&token.span.start) {
                    use crate::tree_layout::ForestGroup;
                    let block = match group {
                        ForestGroup::Node => Some((BlockKind::NamedGroup, "forest")),
                        ForestGroup::KeyValue(key) => Some((BlockKind::KeyValue, *key)),
                        ForestGroup::LiteralBracket => None,
                    };
                    if let Some((kind, name)) = block {
                        let i = add!(kind, names.make(name), parent);
                        stack.push(i);
                    }
                    pending = None;
                    continue;
                }
                let in_math = stack.iter().rev().any(|&i| match blocks[i].kind {
                    BlockKind::Special => matches!(
                        blocks[i].name.as_str(),
                        "displayMath" | "displayMathTeX" | "inlineMath"
                    ),
                    BlockKind::Environment => math_environment(&blocks[i].name),
                    _ => false,
                });
                if token.kind == TokenKind::OpenBracket
                    && in_math
                    && math_optional_argument_end(source, token.span.start).is_none()
                {
                    pending = None;
                    continue;
                }
                let header = parent.and_then(|i| configured_headers.get(&i));
                let explicit_owner = parent.filter(|_| {
                    header.is_some_and(|ranges| {
                        ranges.iter().any(|range| range.start == token.span.start)
                    })
                });
                let owner = explicit_owner.or_else(|| {
                    pending.filter(|&i| {
                        if let Some(ranges) = header {
                            let header_end = ranges.last().map_or_else(
                                || blocks[parent.expect("configured environment")].begin.end,
                                |range| range.end,
                            );
                            if blocks[i].begin.start < header_end
                                || blocks[i].kind == BlockKind::Environment
                            {
                                return false;
                            }
                        }
                        if in_math
                            && token.kind == TokenKind::OpenBracket
                            && math_delimiter_command(&blocks[i].name)
                            && !config
                                .config
                                .syntax
                                .commands
                                .contains_key(blocks[i].name.trim_end_matches('*'))
                        {
                            return false;
                        }
                        if let Some(ranges) = command_headers.get(&i) {
                            return ranges.iter().any(|range| range.start == token.span.start);
                        }
                        if blocks[i].kind != BlockKind::Command {
                            return true;
                        }
                        // The general lexer accepts underscores in control words for expl3.
                        // In ordinary math the trailing underscore starts a subscript group.
                        let name = blocks[i].name.as_str();
                        if in_math
                            && name
                                .strip_suffix('_')
                                .is_some_and(crate::math_layout::known_math_command)
                            && !config.config.syntax.commands.contains_key(name)
                            && !analysis.declared_commands().contains(name)
                            && source[blocks[i].begin.clone()].ends_with('_')
                        {
                            return false;
                        }
                        let Some(rule) = config
                            .config
                            .syntax
                            .commands
                            .get(blocks[i].name.trim_end_matches('*'))
                            .or_else(|| {
                                crate::packages::commands::builtin_command_rule(&blocks[i].name)
                                    .filter(|_| {
                                        !analysis
                                            .declared_commands()
                                            .contains(blocks[i].name.trim_end_matches('*'))
                                    })
                            })
                        else {
                            // Infer a balanced option for an unknown command
                            // without consuming tokens beyond its TeX group.
                            return token.kind == TokenKind::OpenBrace
                                || math_optional_argument_end(source, token.span.start).is_some();
                        };
                        if token.kind == TokenKind::OpenBracket {
                            rule.optional_arguments
                        } else {
                            rule.arguments.is_none_or(|limit| {
                                argument_counts.get(&i).copied().unwrap_or(0) < limit
                            })
                        }
                    })
                });
                let preceding =
                    source[..token.span.start].trim_end_matches([' ', '\t', '\r', '\n']);
                let key = preceding
                    .strip_suffix('=')
                    .map(str::trim_end)
                    .and_then(|s| {
                        s.rsplit(|c: char| c.is_whitespace() || "{}[]\\,".contains(c))
                            .next()
                    })
                    .filter(|s| !(s.is_empty() || in_math && token.kind == TokenKind::OpenBracket));
                let word = preceding
                    .rsplit(|c: char| c.is_whitespace() || "{}[]\\,".contains(c))
                    .next()
                    .unwrap_or("");
                let has_group_name = !word.is_empty()
                    && word
                        .chars()
                        .all(|c| c.is_alphanumeric() || ".*@><".contains(c))
                    && preceding
                        .as_bytes()
                        .get(preceding.len().saturating_sub(word.len() + 1))
                        != Some(&b'\\')
                    && !(in_math
                        && (token.kind == TokenKind::OpenBracket
                            || word.bytes().all(|byte| {
                                byte.is_ascii_digit() || matches!(byte, b'.' | b'<' | b'>')
                            })));
                let inside_bracket =
                    parent.is_some_and(|i| source.as_bytes()[blocks[i].begin.start] == b'[');
                if token.kind == TokenKind::OpenBracket
                    && owner.is_none()
                    && (key.is_none() && !has_group_name && !inside_bracket
                        || !paired_brackets.contains(&token.span.start))
                {
                    pending = None;
                    continue;
                }
                let (kind, name, group_parent) = match (owner, key) {
                    (Some(i), _) => {
                        if token.kind == TokenKind::OpenBrace
                            && blocks[i].kind == BlockKind::Command
                            && config
                                .config
                                .syntax
                                .commands
                                .get(blocks[i].name.trim_end_matches('*'))
                                .or_else(|| {
                                    crate::packages::commands::builtin_command_rule(&blocks[i].name)
                                        .filter(|_| {
                                            !analysis
                                                .declared_commands()
                                                .contains(blocks[i].name.trim_end_matches('*'))
                                        })
                                })
                                .is_some_and(|r| r.arguments.is_some())
                        {
                            *argument_counts.entry(i).or_default() += 1;
                        }
                        (
                            if token.kind == TokenKind::OpenBracket {
                                BlockKind::OptionalArgument
                            } else {
                                BlockKind::MandatoryArgument
                            },
                            blocks[i].name.clone(),
                            Some(i),
                        )
                    }
                    (None, Some(key)) => (BlockKind::KeyValue, names.make(key), parent),
                    (None, None) if has_group_name => {
                        (BlockKind::NamedGroup, names.make(word), parent)
                    }
                    _ => (BlockKind::Group, S::Name::default(), parent),
                };
                let i = add!(kind, name, group_parent);
                stack.push(i);
                pending = None;
            }
            TokenKind::CloseBrace | TokenKind::CloseBracket => {
                if case_list_delimiters.remove(&token.span.start) {
                    continue;
                }
                let structural_position = stack
                    .iter()
                    .rposition(|&i| blocks[i].kind != BlockKind::Condition);
                let structural_parent = structural_position.map(|position| stack[position]);
                if token.kind == TokenKind::CloseBracket
                    && structural_parent
                        .is_none_or(|i| source.as_bytes()[blocks[i].begin.start] != b'[')
                {
                    continue;
                }
                let position = structural_position.ok_or_else(|| {
                    FormatError::Syntax(format!(
                        "unexpected closing delimiter at byte {}",
                        token.span.start
                    ))
                })?;
                let i = stack.remove(position);
                let correct = if token.kind == TokenKind::CloseBracket {
                    source.as_bytes()[blocks[i].begin.start] == b'['
                } else {
                    source.as_bytes()[blocks[i].begin.start] == b'{'
                        || blocks[i].kind == BlockKind::Group && blocks[i].name == "bgroup"
                };
                if !correct {
                    let opening = source.as_bytes()[blocks[i].begin.start] as char;
                    return Err(FormatError::StructuralMismatch {
                        closing: "mismatched closing delimiter".into(),
                        opening: format!(
                            "innermost open {} block starts with {:?}",
                            blocks[i].kind.category(),
                            opening
                        ),
                        opener: blocks[i].begin.start,
                        closer: token.span.clone(),
                    });
                }
                blocks[i].body.end = token.span.start;
                blocks[i].end = token.span.clone();
                if token.kind == TokenKind::CloseBrace {
                    conditional_bindings.leave();
                }
                pending = blocks[i].parent.filter(|&p| {
                    matches!(
                        blocks[p].kind,
                        BlockKind::Command
                            | BlockKind::Item
                            | BlockKind::Environment
                            | BlockKind::Heading
                    )
                });
                if let Some(p) = pending.filter(|&p| {
                    blocks[p].kind == BlockKind::Command || blocks[p].kind == BlockKind::Heading
                }) {
                    blocks[p].body.end = blocks[p].body.end.max(token.span.end);
                    blocks[p].end = blocks[p].body.end..blocks[p].body.end;
                }
            }
            TokenKind::Command => {
                let cached_constructed = constructed_commands.get(token.span.start);
                let literal_constructed = cached_constructed
                    .is_none()
                    .then(|| literal_csname(source, token.span.start))
                    .flatten();
                let constructed = cached_constructed.or(literal_constructed.as_ref());
                let (raw_name, raw_end) =
                    command_at(source, token.span.start).expect("command token");
                if let Some(argument) = token_list_argument_range(source, raw_name, raw_end) {
                    case_list_delimiters.insert(argument.start);
                    case_list_delimiters.insert(argument.end - 1);
                }
                let name = constructed.map_or(raw_name, |(name, _)| name.as_str());
                let base = if analysis.model().opens_group_at(token.span.start) {
                    "begingroup"
                } else if analysis.model().closes_group_at(token.span.start) {
                    "endgroup"
                } else {
                    conditions::canonical_condition_control(name.trim_end_matches('*'))
                };
                if cross_argument_control_groups.contains(&token.span.start) {
                    pending = None;
                    continue;
                }
                if deferred_scope.is_none() {
                    conditional_bindings.observe(
                        source,
                        name,
                        constructed.map_or(raw_end, |(_, finish)| *finish),
                        &config.config,
                    );
                }
                let meaning = conditional_bindings.meaning(base, &config.config);
                if new_if && deferred_scope.is_none() {
                    known_conditions.insert(base.into());
                    conditional_bindings.assign(base, ConditionalMeaning::Other, false);
                    new_if = false;
                    pending = None;
                    continue;
                }
                if base == "newif" && deferred_scope.is_none() {
                    new_if = true;
                    pending = None;
                    continue;
                }
                if matches!(base, "bgroup" | "begingroup") {
                    conditional_bindings.enter();
                    let i = add!(BlockKind::Group, names.make(base), parent);
                    stack.push(i);
                    pending = None;
                    continue;
                }
                if matches!(base, "egroup" | "endgroup") {
                    let position = stack
                        .iter()
                        .rposition(|&i| blocks[i].kind != BlockKind::Condition)
                        .ok_or_else(|| {
                            FormatError::Syntax(format!(
                                "unexpected \\{base} at byte {}",
                                token.span.start
                            ))
                        })?;
                    let i = stack[position];
                    let correct = if base == "endgroup" {
                        blocks[i].kind == BlockKind::Group && blocks[i].name == "begingroup"
                    } else {
                        source.as_bytes()[blocks[i].begin.start] == b'{'
                            || blocks[i].kind == BlockKind::Group && blocks[i].name == "bgroup"
                    };
                    if !correct {
                        return Err(FormatError::Syntax(format!(
                            "mismatched \\{base} at byte {}",
                            token.span.start
                        )));
                    }
                    stack.remove(position);
                    conditional_bindings.leave();
                    blocks[i].body.end = token.span.start;
                    blocks[i].end = token.span.clone();
                    pending = None;
                    continue;
                }
                if loop_end(base).is_some() {
                    let i = add!(BlockKind::Loop, names.make(base), parent);
                    loop_conditions.insert(
                        i,
                        stack
                            .iter()
                            .filter(|&&i| blocks[i].kind == BlockKind::Condition)
                            .count(),
                    );
                    stack.push(i);
                    pending = None;
                    continue;
                }
                if matches!(base, "repeat" | "pgfutil@repeat" | "repeatpgfmathloop") {
                    let position = stack
                        .iter()
                        .rposition(|&i| blocks[i].kind != BlockKind::Condition)
                        .ok_or_else(|| {
                            FormatError::Syntax(format!(
                                "unexpected \\{base} at byte {}",
                                token.span.start
                            ))
                        })?;
                    let i = stack[position];
                    let conditions: Vec<usize> = stack
                        .iter()
                        .copied()
                        .filter(|&open| {
                            blocks[open].kind == BlockKind::Condition
                                && blocks[open].begin.start > blocks[i].begin.start
                                && condition_scopes.get(&open).copied().flatten() == deferred_scope
                        })
                        .collect();
                    let expected = loop_conditions.get(&i).copied().unwrap_or(0) + 1;
                    if blocks[i].kind != BlockKind::Loop
                        || loop_end(&blocks[i].name) != Some(base)
                        || conditions.len() != 1
                        || stack
                            .iter()
                            .filter(|&&open| blocks[open].kind == BlockKind::Condition)
                            .count()
                            != expected
                    {
                        return Err(FormatError::Syntax(format!(
                            "\\{base} requires one unfinished loop condition at byte {}",
                            token.span.start
                        )));
                    }
                    let condition = conditions[0];
                    condition_scopes.remove(&condition);
                    stack.retain(|&open| open != i && open != condition);
                    blocks[condition].body.end = token.span.start;
                    blocks[condition].end = token.span.start..token.span.start;
                    blocks[i].body.end = token.span.start;
                    blocks[i].end = token.span.clone();
                    pending = None;
                    continue;
                }
                if matches!(
                    meaning,
                    ConditionalMeaning::Else | ConditionalMeaning::Or | ConditionalMeaning::Fi
                ) {
                    let operation = match meaning {
                        ConditionalMeaning::Else => "else",
                        ConditionalMeaning::Or => "or",
                        _ => "fi",
                    };
                    let position = stack.iter().rposition(|&i| {
                        blocks[i].kind == BlockKind::Condition
                            && condition_scopes.get(&i).copied().flatten() == deferred_scope
                    });
                    let Some(position) = position else {
                        if deferred_scope.is_some() {
                            pending = None;
                            continue;
                        }
                        return Err(FormatError::Syntax(format!(
                            "unexpected \\{base} at byte {}",
                            token.span.start
                        )));
                    };
                    let i = stack[position];
                    if operation == "fi" {
                        stack.remove(position);
                        condition_scopes.remove(&i);
                        blocks[i].body.end = token.span.start;
                        blocks[i].end = token.span.clone();
                    } else if operation == "or"
                        && primitive_condition(&blocks[i].name)
                        && condition_meanings.get(&i) != Some(&ConditionalMeaning::Case)
                    {
                        return Err(FormatError::Syntax(format!(
                            "unexpected \\or for \\{} at byte {}",
                            blocks[i].name, token.span.start
                        )));
                    } else if blocks[i].branches.iter().any(|(is_or, _)| !is_or) {
                        return Err(FormatError::Syntax(format!(
                            "unexpected \\{base} after \\else at byte {}",
                            token.span.start
                        )));
                    } else {
                        blocks[i]
                            .branches
                            .push((operation == "or", token.span.clone()));
                    }
                    pending = None;
                    continue;
                }
                let matched = |regex: &Option<Arc<CompiledRegex>>| -> Result<bool, FormatError> {
                    regex.as_ref().map_or(Ok(false), |re| match re.as_ref() {
                        CompiledRegex::Fast(re) => Ok(re.is_match(name)),
                        CompiledRegex::Backtrack(re) => re
                            .is_match(name)
                            .map_err(|e| FormatError::Syntax(e.to_string())),
                    })
                };
                let primitive = !conditional_bindings.assigned(base)
                    && inferred_condition(base, source, token.span.end)
                    && match base {
                        "iffdef" => !analysis
                            .model()
                            .invocation_context_at(token.span.start)
                            .has_package("rec-thy"),
                        "ifend" => {
                            let context = analysis.model().invocation_context_at(token.span.start);
                            context.environment() != Some("struktogramm")
                                || !context.has_package("struktex")
                        }
                        _ => true,
                    };
                // Both datenumber tests leave a primitive \ifnum open for the caller.
                let date_test = matches!(base, "ifleapyear" | "ifvaliddate")
                    && !conditional_bindings.assigned(base)
                    && analysis
                        .model()
                        .invocation_context_at(token.span.start)
                        .has_package("datenumber");
                if matches!(
                    meaning,
                    ConditionalMeaning::True
                        | ConditionalMeaning::False
                        | ConditionalMeaning::Case
                        | ConditionalMeaning::Other
                ) || known_conditions.contains(base) && !conditional_bindings.assigned(base)
                    || primitive
                    || date_test
                    || matched(&config.syntax.condition)?
                {
                    let i = add!(BlockKind::Condition, names.make(name), parent);
                    condition_meanings.insert(i, meaning);
                    let condition_scope = reverse_if_condition_arguments
                        .get(&token.span.start)
                        .map_or(deferred_scope, |argument| {
                            active_deferred
                                .iter()
                                .rev()
                                .find(|&&scope| deferred_ranges[scope] != *argument)
                                .copied()
                        });
                    condition_scopes.insert(i, condition_scope);
                    stack.push(i);
                    pending = None;
                } else if base == "[" || base == "(" {
                    let i = add!(
                        BlockKind::Special,
                        names.make(if base == "[" {
                            "displayMath"
                        } else {
                            "inlineMath"
                        }),
                        parent
                    );
                    stack.push(i);
                    pending = None;
                } else if base == "]" || base == ")" {
                    let position = stack
                        .iter()
                        .rposition(|&i| blocks[i].kind != BlockKind::Condition)
                        .ok_or_else(|| {
                            FormatError::Syntax(format!(
                                "unexpected math terminator at byte {}",
                                token.span.start
                            ))
                        })?;
                    let i = stack.remove(position);
                    let expected = if base == "]" {
                        "displayMath"
                    } else {
                        "inlineMath"
                    };
                    if blocks[i].kind != BlockKind::Special || blocks[i].name != expected {
                        return Err(FormatError::Syntax(format!(
                            "mismatched math terminator at byte {}",
                            token.span.start
                        )));
                    }
                    blocks[i].body.end = token.span.start;
                    blocks[i].end = token.span.clone();
                    conditional_bindings.leave();
                    pending = None;
                } else {
                    let explicit_item = config.config.syntax.items.iter().any(|n| n == base)
                        || matched(&config.syntax.item)?;
                    let environment = stack
                        .iter()
                        .rev()
                        .find(|&&i| blocks[i].kind == BlockKind::Environment)
                        .map(|&i| blocks[i].name.as_str());
                    let package_item = !explicit_item
                        && environment.is_some_and(|environment| {
                            crate::packages::environments::is_package_item(base, environment)
                                || crate::packages::is_package_item(base, environment)
                        })
                        && !config.config.syntax.commands.contains_key(base)
                        && !analysis.declared_commands().contains(base);
                    let in_list = (explicit_item || package_item)
                        && environment.is_some_and(|name| list_environments.contains(name));
                    let kind = if in_list {
                        BlockKind::Item
                    } else if config.config.syntax.headings.contains_key(base) {
                        BlockKind::Heading
                    } else {
                        BlockKind::Command
                    };
                    let i = add!(kind, names.make(name), parent);
                    if kind == BlockKind::Command || kind == BlockKind::Heading {
                        blocks[i].body.end = token.span.end;
                        blocks[i].end = token.span.end..token.span.end;
                    }
                    let invocation = analysis.model().invocation_rule(token.span.start);
                    let signature = invocation.and_then(|rule| match &rule.meaning {
                        crate::source_model::RuleMeaning::Arguments(arguments) => {
                            arguments.signature.as_deref()
                        }
                        _ => None,
                    });
                    let user_signature = invocation.is_some_and(|rule| {
                        rule.origin != crate::source_model::RuleOrigin::Builtin
                    });
                    if let Some(signature) = signature {
                        let limit = stack
                            .iter()
                            .rev()
                            .find_map(|&parent| {
                                (blocks[parent].kind == BlockKind::Environment)
                                    .then(|| {
                                        environment_ends.get(&blocks[parent].begin.start).copied()
                                    })
                                    .flatten()
                            })
                            .unwrap_or(source.len());
                        let start =
                            token.span.end - usize::from(user_signature && name.ends_with('*'));
                        let ranges = match analysis
                            .model()
                            .invocation_argument_ranges_at(token.span.start)
                        {
                            Some(arguments) => arguments
                                .iter()
                                .map(|argument| argument.range.clone())
                                .collect(),
                            None if xparse::extended(signature) => {
                                let cursor = arguments::invocation_cursor(source, start, signature);
                                xparse::Signature::parse(signature)
                                    .and_then(|signature| signature.ranges(source, cursor..limit))
                                    .unwrap_or_default()
                            }
                            None => crate::layout::signature_argument_ranges(
                                source,
                                start..limit,
                                signature.bytes(),
                            ),
                        };
                        if let Some(last) = ranges.last() {
                            blocks[i].body.end = last.end;
                            blocks[i].end = last.end..last.end;
                        }
                        command_headers.insert(i, ranges);
                    }
                    pending = if config.syntax.command.as_ref().map_or(Ok(true), |re| {
                        match re.as_ref() {
                            CompiledRegex::Fast(re) => Ok(re.is_match(name)),
                            CompiledRegex::Backtrack(re) => re
                                .is_match(name)
                                .map_err(|e| FormatError::Syntax(e.to_string())),
                        }
                    })? {
                        Some(i)
                    } else {
                        None
                    };
                }
            }
            TokenKind::Math => {
                if cross_argument_math.contains(&token.span.start) {
                    pending = None;
                    continue;
                }
                let name = if source[token.span.clone()].len() == 2
                    && !analysis.model().inline_math_shift_at(token.span.start)
                {
                    "displayMathTeX"
                } else {
                    "inlineMath"
                };
                let structural_position = stack
                    .iter()
                    .rposition(|&i| blocks[i].kind != BlockKind::Condition);
                let structural_parent = structural_position.map(|position| stack[position]);
                if structural_parent
                    .is_some_and(|i| blocks[i].kind == BlockKind::Special && blocks[i].name == name)
                {
                    let i = stack.remove(structural_position.expect("math stack"));
                    conditional_bindings.leave();
                    blocks[i].body.end = token.span.start;
                    blocks[i].end = token.span.clone();
                } else {
                    let i = add!(BlockKind::Special, names.make(name), parent);
                    stack.push(i);
                    conditional_bindings.enter();
                }
                pending = None;
            }
            TokenKind::SpecialBegin(rule) => {
                let i = add!(
                    BlockKind::Special,
                    names.make(config.config.syntax.special[rule].name.as_str()),
                    parent
                );
                stack.push(i);
                pending = None;
            }
            TokenKind::SpecialEnd(rule) => {
                let i = stack
                    .pop()
                    .ok_or_else(|| FormatError::Syntax("unexpected special block end".into()))?;
                if blocks[i].kind != BlockKind::Special
                    || blocks[i].name != config.config.syntax.special[rule].name.as_str()
                {
                    return Err(FormatError::Syntax("mismatched special block end".into()));
                }
                blocks[i].body.end = token.span.start;
                blocks[i].end = token.span.clone();
                pending = None;
            }
            TokenKind::SpecialMiddle(rule) => {
                let i = stack
                    .last()
                    .copied()
                    .ok_or_else(|| FormatError::Syntax("unexpected special block middle".into()))?;
                if blocks[i].kind != BlockKind::Special
                    || blocks[i].name != config.config.syntax.special[rule].name.as_str()
                {
                    // A matching marker inside an ordinary argument, math or
                    // child environment belongs to that nested scope.
                    pending = None;
                    continue;
                }
                blocks[i].branches.push((false, token.span.clone()));
                pending = None;
            }
            TokenKind::Text => {
                let mut keep = pending.is_some_and(|i| {
                    command_headers
                        .get(&i)
                        .and_then(|ranges| ranges.last())
                        .is_some_and(|last| {
                            token.span.start < last.end
                                && (token.span.end <= last.end
                                    || source[last.end..token.span.end].trim().is_empty())
                        })
                });
                if pending.is_some()
                    && let Some(re) = &config.syntax.between
                {
                    let text = &source[token.span.clone()];
                    let mut pos = 0usize;
                    loop {
                        pos = skip_space(text, pos);
                        if pos == text.len() {
                            keep = true;
                            break;
                        }
                        let matched: Option<(usize, usize)> = match re.as_ref() {
                            CompiledRegex::Fast(re) => {
                                re.find_at(text, pos).map(|m| (m.start(), m.end()))
                            }
                            CompiledRegex::Backtrack(re) => re
                                .find_from_pos(text, pos)
                                .map_err(|e| FormatError::Syntax(e.to_string()))?
                                .map(|m| (m.start(), m.end())),
                        };
                        if let Some((_, end)) =
                            matched.filter(|(start, end)| *start == pos && *end > pos)
                        {
                            pos = end;
                        } else {
                            break;
                        }
                    }
                }
                if !keep {
                    pending = None;
                }
            }
            TokenKind::Protected => {
                if token_data_range(source, &token.span) {
                    let mut cursor = token.span.start;
                    while cursor < token.span.end {
                        let (name, end) = command_at(source, cursor).expect("token-data command");
                        conditional_bindings.observe(source, name, end, &config.config);
                        cursor = primitive_data_end(source, name, end)
                            .or_else(|| let_declaration_end(source, name, end))
                            .expect("token-data end");
                    }
                }
                // Keep complete opaque arguments in the public structure while
                // their contents retain the package reader's literal grammar.
                if let Some(owner) = pending
                    && token.span.start >= blocks[owner].begin.end
                    && let Some(arguments) = command_headers.get(&owner)
                {
                    for range in arguments.iter().filter(|range| {
                        token.span.start <= range.start && range.end <= token.span.end
                    }) {
                        let kind = match source.as_bytes().get(range.start) {
                            Some(b'{') if source.as_bytes().get(range.end - 1) == Some(&b'}') => {
                                BlockKind::MandatoryArgument
                            }
                            Some(b'[') if source.as_bytes().get(range.end - 1) == Some(&b']') => {
                                BlockKind::OptionalArgument
                            }
                            _ => continue,
                        };
                        blocks.push(StructuralBlock {
                            kind,
                            name: blocks[owner].name.clone(),
                            begin: range.start..range.start + 1,
                            body: range.start + 1..range.end - 1,
                            end: range.end - 1..range.end,
                            parent: Some(owner),
                            branches: Vec::new(),
                        });
                    }
                }
                // Package metadata can cover complete leading arguments in a
                // single opaque token. The invocation's fixed ranges still
                // identify a later printable argument; retain its command
                // owner until that argument opens. Exact range matching in
                // OpenBrace/OpenBracket keeps following free groups separate.
                pending = pending.filter(|&i| {
                    token.span.start >= blocks[i].begin.end
                        && command_headers.get(&i).is_some_and(|ranges| {
                            ranges.iter().any(|range| range.start >= token.span.end)
                        })
                });
            }
            _ => (),
        }
    }
    let deferred_conditions: Vec<usize> = condition_scopes
        .iter()
        .filter_map(|(&condition, scope)| scope.map(|_| condition))
        .collect();
    for condition in deferred_conditions {
        let scope = condition_scopes
            .remove(&condition)
            .flatten()
            .expect("deferred condition scope");
        let end = deferred_ranges[scope].end;
        stack.retain(|&open| open != condition);
        blocks[condition].body.end = end;
        blocks[condition].end = end..end;
    }
    if let Some(&i) = stack.last() {
        if stack.len() == 1
            && blocks[i].kind == BlockKind::Environment
            && blocks[i].name == "document"
            && matches!(
                config.config.syntax.project_document_end,
                Some(crate::config::ProjectDocumentEnd::Root(_))
            )
        {
            blocks[i].body.end = source.len();
            blocks[i].end = source.len()..source.len();
        } else if let Some(suffix) = opaque_suffix(source, protected, &config.config) {
            // An opaque suffix can contain the closing tokens of the already
            // parsed prefix. Stop its formatting scopes at the protected boundary.
            for &open in &stack {
                blocks[open].body.end = suffix.start;
                blocks[open].end = suffix.start..suffix.start;
            }
        } else {
            return Err(FormatError::Syntax(format!(
                "unclosed {} {:?} at byte {}",
                blocks[i].kind.category(),
                blocks[i].name,
                blocks[i].begin.start
            )));
        }
    }
    finish_block_spans(source.len(), &config.config, &mut blocks);
    crate::foreach::add_blocks(source, tokens, &mut blocks, config, protected, analysis);
    crate::tikz::add_blocks(source, tokens, &mut blocks, config, protected, analysis);
    Ok(blocks)
}

fn declaration_reuse_config_supported(config: &Config) -> bool {
    let syntax = &config.syntax;
    syntax.command_pattern.is_none()
        && syntax.environment_pattern.is_none()
        && syntax.condition_pattern.is_none()
        && syntax.item_pattern.is_none()
        && syntax.argument_between.is_none()
        && syntax.special.is_empty()
        && syntax.conditions.is_empty()
        && !syntax
            .commands
            .values()
            .any(|rule| rule.preserve_body || rule.verbatim)
}

fn dynamic_environment_name(name: &str) -> bool {
    name.contains('\\') || name.contains('#')
}

fn declaration_cross_segment_command(command: &str) -> bool {
    command != "iff" && command.starts_with("if")
        || loop_end(command).is_some()
        || matches!(
            command,
            "pgfutil@repeat" | "repeatpgfmathloop" | "pgfutil@ifluatex"
        )
        || command.starts_with("@if")
        || matches!(
            command,
            "fi" | "else"
                | "or"
                | "unless"
                | "newif"
                | "loop"
                | "repeat"
                | "csname"
                | "endcsname"
                | "catcode"
                | "obeyspaces"
                | "obeylines"
                | "endlinechar"
                | "scantokens"
                | "ExplSyntaxOn"
                | "ExplSyntaxOff"
        )
}

fn declaration_ordinary_binding_name(name: &str) -> bool {
    !name.ends_with('*')
        && !declaration_cross_segment_command(name)
        && !context_builtin_command(name)
        && !matches!(
            name,
            "futurelet"
                | "global"
                | "long"
                | "outer"
                | "protected"
                | "loop"
                | "repeat"
                | "bgroup"
                | "egroup"
                | "begingroup"
                | "endgroup"
                | "documentclass"
                | "usepackage"
                | "RequirePackage"
                | "LoadClass"
                | "LoadClassWithOptions"
                | "RequirePackageWithOptions"
                | "LoadLetterOption"
                | "LoadLetterOptions"
                | "meaning"
                | "show"
                | "detokenize"
                | "showtokens"
        )
}

fn declaration_stable_let_end(source: &str, end: usize) -> Option<usize> {
    let (target, target_end) = command_at(source, skip_trivia(source, end))?;
    if !declaration_ordinary_binding_name(target) {
        return None;
    }
    let mut operand = skip_trivia(source, target_end);
    if source.as_bytes().get(operand) == Some(&b'=') {
        operand = skip_trivia(source, operand + 1);
    }
    let (value, finish) = command_at(source, operand)?;
    declaration_ordinary_binding_name(value).then_some(finish)
}

/// Whether an already inferred project prefix has a stable declaration
/// boundary.
///
/// Open ordinary groups and environments retain their scope; token
/// operands, declarations and protected content must be complete. This is a
/// conservative cache predicate and never changes formatter parsing.
#[must_use]
pub fn declaration_reuse_boundary(source: &str, config: &Config) -> bool {
    declaration_reuse_boundary_status(source, config) == DeclarationReuseBoundary::Safe
}

/// Internal project-cache distinction; a refused policy never reuses options.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclarationReuseBoundary {
    Safe,
    Pending,
    PolicyRefused,
}

#[doc(hidden)]
#[must_use]
pub fn declaration_reuse_boundary_status(
    source: &str,
    config: &Config,
) -> DeclarationReuseBoundary {
    use DeclarationReuseBoundary::Pending;
    if !declaration_reuse_config_supported(config) || !source.is_empty() && !source.ends_with('\n')
    {
        return Pending;
    }
    let Ok(ranges) = protected_ranges(source, config) else {
        return Pending;
    };
    declaration_reuse_boundary_with_ranges(source, config, &ranges)
}

fn declaration_operand_end(
    source: &str,
    cursor: usize,
    name: &str,
    base: &str,
    end: usize,
) -> Result<usize, DeclarationReuseBoundary> {
    use DeclarationReuseBoundary::{Pending, PolicyRefused};
    let finish = if latex_macro_definition(base)
        || matches!(base, "def" | "gdef" | "edef" | "xdef" | "newcolumntype")
    {
        let mut target = skip_trivia(source, end);
        if source.as_bytes().get(target) == Some(&b'{') {
            target = skip_trivia(source, target + 1);
        }
        if command_at(source, target)
            .is_some_and(|(name, _)| !declaration_ordinary_binding_name(name))
        {
            return Err(if macro_body(source, base, end).is_some() {
                PolicyRefused
            } else {
                Pending
            });
        }
        macro_body(source, base, end).map(|body| body.end)
    } else if base == "let" {
        declaration_stable_let_end(source, end)
    } else if base == "futurelet" {
        None
    } else if matches!(base, "string" | "meaning" | "show" | "noexpand") {
        primitive_data_end(source, name, end).or_else(|| {
            // A character after noexpand still executes structurally.
            (base == "noexpand" && tex_token_end(source, end).is_some()).then_some(end)
        })
    } else if matches!(base, "detokenize" | "showtokens") {
        primitive_literal_argument_end(source, name, end)
    } else if matches!(base, "begin" | "end") {
        env_at(source, cursor).map(|(_, _, finish)| finish)
    } else if base == "newlist" {
        let mut finish = end;
        (0..3)
            .all(|_| context_argument(source, &mut finish, b'{', b'}').is_some())
            .then_some(finish)
    } else if has_context_declaration(&source[cursor..end]) {
        context_box_declaration(source, cursor, base, end)
            .map(|declaration| declaration.span.end)
            .or_else(|| {
                crate::packages::environments::verbatim_declaration(source, base, end)
                    .map(|declaration| declaration.end)
            })
            .or_else(|| {
                crate::packages::code::source_inline_declaration(source, base, end)
                    .map(|(_, end)| end)
            })
    } else {
        Some(end)
    };
    finish.ok_or(Pending)
}

fn declaration_reuse_boundary_with_ranges(
    source: &str,
    config: &Config,
    ranges: &[Range<usize>],
) -> DeclarationReuseBoundary {
    use DeclarationReuseBoundary::{Pending, PolicyRefused, Safe};
    if !declaration_reuse_config_supported(config) || !source.is_empty() && !source.ends_with('\n')
    {
        return Pending;
    }
    // EOF protection may contain a pending raw environment, catcode region,
    // formatter-off block or macro body completed by a later file.
    if ranges.last().is_some_and(|range| range.end == source.len()) {
        return Pending;
    }
    let mut cursor = 0;
    let mut conditions: Vec<(bool, bool)> = Vec::new();
    let mut remaining = ranges;
    while cursor < source.len() {
        while remaining.first().is_some_and(|range| range.end <= cursor) {
            remaining = &remaining[1..];
        }
        if let Some(range) = remaining.first().filter(|range| range.start <= cursor) {
            if range.start == cursor
                && let Some((name, end)) = command_at(source, cursor)
                && (name == "futurelet"
                    || name == "let" && declaration_stable_let_end(source, end).is_none())
            {
                let complete = declaration_reader_complete(source, name, cursor, end);
                return if complete { PolicyRefused } else { Pending };
            }
            cursor = range.end;
            continue;
        }
        if source.as_bytes()[cursor] == b'%' {
            cursor = line_end(source, cursor);
            continue;
        }
        if source.as_bytes()[cursor] != b'\\' {
            let limit = remaining.first().map_or(source.len(), |range| range.start);
            cursor = memchr::memchr2(b'\\', b'%', &source.as_bytes()[cursor..limit])
                .map_or(limit, |offset| cursor + offset);
            continue;
        }
        let Some((name, end)) = command_at(source, cursor) else {
            return Pending;
        };
        let base = conditions::canonical_condition_control(name.trim_end_matches('*'));
        if base == "newif" {
            if config.syntax.commands.contains_key(base) {
                return PolicyRefused;
            }
            let Some((target, finish)) = command_at(source, skip_trivia(source, end)) else {
                return Pending;
            };
            if !inferred_condition(target, "", 0)
                || target.ends_with('*')
                || primitive_condition(target)
            {
                return PolicyRefused;
            }
            cursor = finish;
            continue;
        }
        if inferred_condition(base, source, end) {
            conditions.push((base == "ifcase", false));
            cursor = primitive_test_end(source, base, end)
                .or_else(|| next_character_test_end(source, base, end))
                .unwrap_or(end);
            continue;
        }
        if base == "fi" {
            if conditions.pop().is_none() {
                return Pending;
            }
            cursor = end;
            continue;
        }
        if matches!(base, "else" | "or") {
            let Some((case, had_else)) = conditions.last_mut() else {
                return Pending;
            };
            if *had_else || base == "or" && !*case {
                return Pending;
            }
            *had_else = base == "else";
            cursor = end;
            continue;
        }
        if declaration_cross_segment_command(base) {
            return if base == "csname" && constructed_csname(source, cursor).is_none() {
                Pending
            } else {
                PolicyRefused
            };
        }
        let finish = match declaration_operand_end(source, cursor, name, base, end) {
            Ok(finish) => finish,
            Err(boundary) => return boundary,
        };
        cursor = finish;
    }
    if conditions.is_empty() { Safe } else { Pending }
}

/// Whether a complete independent project segment preserves every inferred
/// declaration and enclosing scope.
///
/// Uncertain custom syntax and any declaration
/// or token-reading state use the complete project scanner instead.
#[must_use]
pub fn declaration_neutral_segment(source: &str, config: &Config) -> bool {
    let Ok(compiled) = compile(&config.syntax) else {
        return false;
    };
    declaration_neutral_segment_with_syntax(source, config, &compiled)
}

/// Check a project segment using syntax already compiled for its configuration.
#[must_use]
pub fn declaration_neutral_segment_with_syntax(
    source: &str,
    config: &Config,
    compiled: &CompiledSyntax,
) -> bool {
    if !declaration_reuse_config_supported(config) {
        return false;
    }
    if source.contains("tift:") {
        return false;
    }
    if source.trim().is_empty() {
        return true;
    }
    // Reject an early declaration before allocating a full protection scan.
    // Once a possible literal opener is seen, its body needs the range-aware
    // check below because documentation examples can contain declarations.
    for (start, _) in source.match_indices('\\') {
        let Some((name, _)) = command_at(source, start) else {
            return false;
        };
        let base = name.trim_end_matches('*');
        if base == "begin"
            || config
                .protect
                .commands
                .iter()
                .any(|command| command == base || command == name)
            || config
                .syntax
                .commands
                .get(base)
                .is_some_and(|rule| rule.verbatim || rule.preserve_body)
        {
            break;
        }
        if context_declaration_command(base) {
            return false;
        }
    }
    let Ok(ranges) = protected_ranges_with_syntax(source, config, compiled) else {
        return false;
    };
    if ranges.last().is_some_and(|range| range.end == source.len()) {
        return false;
    }
    let mut protected_index = 0;
    for (start, _) in source.match_indices('\\') {
        // Literal examples can contain declaration and reader tokens. Their
        // bodies cannot change the state inherited by the following file.
        // Keep checking the opener itself: a protected macro declaration or
        // catcode command still changes that state.
        while ranges
            .get(protected_index)
            .is_some_and(|range| range.end <= start)
        {
            protected_index += 1;
        }
        if ranges
            .get(protected_index)
            .is_some_and(|range| range.start < start)
        {
            continue;
        }
        let Some((name, end)) = command_at(source, start) else {
            return false;
        };
        let base = conditions::canonical_condition_control(name.trim_end_matches('*'));
        let conditional =
            inferred_condition(base, source, end) || matches!(base, "fi" | "else" | "or");
        if context_declaration_command(base)
            || declaration_cross_segment_command(base) && !conditional
            || matches!(
                base,
                "string"
                    | "meaning"
                    | "show"
                    | "noexpand"
                    | "detokenize"
                    | "showtokens"
                    | "newcolumntype"
            )
        {
            return false;
        }
    }
    let Ok(tokens) = lex_ranges(source, config, compiled, &ranges) else {
        return false;
    };
    neutral_segment_scopes(source, &tokens)
}

fn neutral_segment_scopes(source: &str, tokens: &[LayoutToken]) -> bool {
    struct NeutralCondition<'a> {
        case: bool,
        had_else: bool,
        groups: usize,
        brackets: usize,
        environments: Vec<&'a str>,
    }
    let mut groups = 0usize;
    let mut brackets = 0usize;
    let mut environments = Vec::new();
    let mut conditions: Vec<NeutralCondition<'_>> = Vec::new();
    for token in tokens {
        match token.kind {
            TokenKind::OpenBrace => groups += 1,
            TokenKind::CloseBrace => {
                let Some(depth) = groups.checked_sub(1) else {
                    return false;
                };
                groups = depth;
            }
            TokenKind::OpenBracket => brackets += 1,
            TokenKind::CloseBracket => {
                let Some(depth) = brackets.checked_sub(1) else {
                    return false;
                };
                brackets = depth;
            }
            TokenKind::BeginEnvironment | TokenKind::EndEnvironment => {
                let Some((name, begin, _)) = token.environment_at(source) else {
                    return false;
                };
                if begin {
                    environments.push(name);
                } else if environments.pop() != Some(name) {
                    return false;
                }
            }
            TokenKind::Command => {
                let Some((name, end)) = command_at(source, token.span.start) else {
                    return false;
                };
                let base = conditions::canonical_condition_control(name.trim_end_matches('*'));
                // The project declaration graph expands loaders only outside
                // groups, conditions and ordinary environments. Scoped loaders
                // remain literal source in that graph; they need not invalidate
                // an otherwise independent, declaration-free segment. Document
                // wrappers retain top-level loader behavior.
                if project_loader(base)
                    && groups == 0
                    && brackets == 0
                    && conditions.is_empty()
                    && environments.iter().all(|name| *name == "document")
                {
                    return false;
                }
                if inferred_condition(base, source, end) {
                    conditions.push(NeutralCondition {
                        case: case_condition(base),
                        had_else: false,
                        groups,
                        brackets,
                        environments: environments.clone(),
                    });
                    continue;
                }
                if matches!(base, "fi" | "else" | "or") {
                    let Some(condition) = conditions.last_mut() else {
                        return false;
                    };
                    if groups != condition.groups
                        || brackets != condition.brackets
                        || environments != condition.environments
                    {
                        return false;
                    }
                    if base == "fi" {
                        conditions.pop();
                    } else {
                        if condition.had_else || base == "or" && !condition.case {
                            return false;
                        }
                        condition.had_else = base == "else";
                    }
                    continue;
                }
                match base {
                    "begingroup" | "bgroup" => groups += 1,
                    "endgroup" | "egroup" => {
                        let Some(depth) = groups.checked_sub(1) else {
                            return false;
                        };
                        groups = depth;
                    }
                    "begin" | "end" => return false,
                    _ => (),
                }
            }
            _ => (),
        }
    }
    groups == 0 && brackets == 0 && environments.is_empty() && conditions.is_empty()
}
